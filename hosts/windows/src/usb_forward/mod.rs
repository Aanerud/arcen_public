// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! USB HID device forwarding on the Windows Pier (ADR 0030 decision 5,
//! design §10): a Deck's admitted HID devices played with the shared USB/IP
//! server to usbip-win2, which the Pier installer installs.
//!
//! Every decision is shared (`arcen_usb_bridge`): admission
//! (`admit_forwarded_device` with `ForwardRoute::WindowsUsbip`, so its
//! `NoPointers` publish policy, and `windows_usbip::check_before_attach`),
//! the per-device lifecycle and refusals (`device_lifecycle::PierDevices`),
//! the input gate (`device_lifecycle::InputGate`), the descriptor guard
//! (`BridgedDeviceGuard`), the import exchange (`UsbipOpEndpoint`), the URB
//! phase (`UsbipUrbBridge`), the `usbip.exe` command lines and the proof of
//! the nodes Windows made (`windows_usbip`). This module reads facts and
//! moves bytes:
//!
//! - The session agent ([`forwarding::DeviceForwarding`]) serves each
//!   device on its own loopback endpoint (`127.0.0.1`, a random port and bus
//!   ID, one connection, the System process as its only peer, closed after
//!   the import) and holds its input until Windows' nodes are proved.
//! - usbip-win2's controller is administrators-only (the installer sets its
//!   security descriptor), so the LocalSystem service runs every `usbip.exe`
//!   command for the agent ([`broker`]), keeps a lease of each attach, and
//!   detaches every device and stops the driver's reconnects when the
//!   attachment ends, whatever ended it.
//! - A device is attached only while the agent's session is the console
//!   session and unlocked; it is detached at once otherwise.

pub(crate) mod broker;
mod client;
mod device;
pub(crate) mod forwarding;
#[cfg(feature = "usb-forward-lab")]
pub(crate) mod lab;
mod nodes;
mod peer;

use arcen_protocol::messages::UsbHardDeviceMsg;
use arcen_usb_bridge::HidForwardPolicy;
use serde::{Deserialize, Serialize};

/// The agent asks the service to run one `usbip.exe` command.
pub(crate) const USBIP_REQUEST: &str = "arcen_usbip_request";
/// The service's answer to [`USBIP_REQUEST`].
pub(crate) const USBIP_REPLY: &str = "arcen_usbip_reply";

/// One `usbip.exe` command the agent needs, by meaning; the service builds
/// the command line from the shared `windows_usbip` builders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum UsbipAction {
    /// Import `busid` from the agent's endpoint on `tcp_port`, once.
    Attach { tcp_port: u16, busid: String },
    /// Detach the device the service attached for this endpoint (its hub
    /// port is the service's own record, never the agent's), stop the
    /// reconnects to the endpoint, and check that `usbip port` no longer
    /// lists it.
    Release { tcp_port: u16, busid: String },
}

/// [`USBIP_REQUEST`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UsbipRequest {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub id: u64,
    #[serde(flatten)]
    pub action: UsbipAction,
}

/// [`USBIP_REPLY`]: the hub port of an attach, or why it failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UsbipReply {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub id: u64,
    pub port: Option<u16>,
    pub error: Option<String>,
}

impl UsbipRequest {
    pub(crate) fn new(id: u64, action: UsbipAction) -> Self {
        Self {
            msg_type: USBIP_REQUEST.to_owned(),
            id,
            action,
        }
    }

    /// A request in `text`, if it is one.
    pub(crate) fn decode(text: &str) -> Option<Self> {
        is_type(text, USBIP_REQUEST)
            .then(|| serde_json::from_str(text).ok())
            .flatten()
    }
}

impl UsbipReply {
    pub(crate) fn new(id: u64, result: Result<Option<u16>, String>) -> Self {
        let (port, error) = match result {
            Ok(port) => (port, None),
            Err(error) => (None, Some(error)),
        };
        Self {
            msg_type: USBIP_REPLY.to_owned(),
            id,
            port,
            error,
        }
    }

    /// A reply in `text`, if it is one.
    pub(crate) fn decode(text: &str) -> Option<Self> {
        is_type(text, USBIP_REPLY)
            .then(|| serde_json::from_str(text).ok())
            .flatten()
    }
}

fn is_type(text: &str, kind: &str) -> bool {
    // Cheap pre-check before a parse: every session message is JSON.
    text.contains(kind)
        && arcen_protocol::lanes::session_text_type(text).is_some_and(|found| found == kind)
}

/// Whether `text` is one of the service-agent USB/IP messages a Deck may
/// never send.
pub(crate) fn is_reserved(text: &str) -> bool {
    is_type(text, USBIP_REQUEST) || is_type(text, USBIP_REPLY)
}

/// Whether a Deck's offered device is a forwarded HID device (the shared
/// classifier admits it as one), not a tablet or anything else.
pub(crate) fn is_forwardable(device: &UsbHardDeviceMsg) -> bool {
    device.report_descriptors().is_ok_and(|claims| {
        matches!(
            arcen_usb_bridge::classify_claimed_device(device.device_class, &claims),
            arcen_usb_bridge::DeviceAdmission::AdmittedHid(_)
        )
    })
}

/// What an attachment knows about forwarding when its stream starts.
#[derive(Debug, Clone)]
pub(crate) struct ForwardPlan {
    /// The device-forwarding policy `usb.passthrough` gives (none when
    /// disabled).
    pub policy: HidForwardPolicy,
    /// Why this Pier forwards nothing now (`None`: it forwards).
    pub unavailable: Option<String>,
    /// The Deck reads `usb_device_result`.
    pub records: bool,
    /// The Deck offered `usb_hid_forward_v1`.
    pub deck_forwards: bool,
    /// The hello's device, when it is a forwarded one (device 0).
    pub hello_device: Option<UsbHardDeviceMsg>,
    /// Devices already on the connection that are not forwarded ones (the
    /// hello's tablet).
    pub others: usize,
}

/// Why this Pier forwards no device now, for the hello and the Deck: the
/// administrator disabled USB passthrough (the shared reason), or
/// usbip-win2 is missing, unsigned or not a release Arcen qualified.
/// Written at Level 2 once per attachment.
pub(crate) async fn unavailable_reason(
    passthrough: arcen_session::pier_config::UsbPassthroughPolicy,
) -> Option<String> {
    use arcen_observability::usb_forward;
    use arcen_usb_bridge::forward_trace::ForwardSide;
    let reason = match passthrough.disabled_reason() {
        Some(reason) => Some(reason.to_owned()),
        None => client::qualify()
            .await
            .err()
            .map(|unavailable| unavailable.to_string()),
    };
    usb_forward::session(
        ForwardSide::Pier,
        None,
        None,
        "console",
        "usbip-win2",
        reason.as_deref().map_or(Ok(()), Err),
    );
    reason
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_service_messages_round_trip_and_a_deck_may_send_neither() {
        let request = UsbipRequest::new(
            7,
            UsbipAction::Attach {
                tcp_port: 49_746,
                busid: "41-7".to_owned(),
            },
        );
        let text = serde_json::to_string(&request).unwrap();
        assert_eq!(UsbipRequest::decode(&text), Some(request));
        assert!(is_reserved(&text));
        let reply = UsbipReply::new(7, Err("denied".to_owned()));
        let text = serde_json::to_string(&reply).unwrap();
        assert_eq!(UsbipReply::decode(&text), Some(reply));
        assert!(is_reserved(&text));
        assert!(!is_reserved(
            r#"{"type":"usb_device_attach","note":"arcen_usbip_request"}"#
        ));
        assert_eq!(
            UsbipRequest::decode(r#"{"type":"arcen_usbip_request"}"#),
            None
        );
    }
}
