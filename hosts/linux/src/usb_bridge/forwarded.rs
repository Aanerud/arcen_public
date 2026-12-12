// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Device forwarding on the Linux Pier (ADR 0030): a Deck's admitted HID
//! devices (colour panels, game pads, 3D mice) played to the in-tree
//! `vhci-hcd`, each on its own port, helper and seat rule, for as long as
//! the Deck keeps it here.
//!
//! The decisions are shared: the classifier and the administrator's
//! policy (`arcen_usb_bridge::admit_forwarded_device`, on by default), the
//! session decision (`arcen_usb_bridge::admit_forwarded_session`, the
//! joined console included), the seat rule and its proofs
//! (`arcen_usb_bridge::bridge_seat::BridgeSeat::Forwarded`). This module
//! reads the facts, starts the helpers and reports every decision at Level
//! 2. Tablets keep their own route (`super::attach_x11_desktop`,
//! `super::attach_native_seat`).

use arcen_observability::usb_forward;
use arcen_protocol::messages::UsbHardDeviceMsg;
use arcen_usb_bridge::forward_trace::ForwardSide;
use arcen_usb_bridge::{HardUsbSessionSeat, HidForwardPolicy};

/// The administrator's effective forwarding policy, fixed at Pier start
/// ([`configure`]).
static POLICY: std::sync::OnceLock<HidForwardPolicy> = std::sync::OnceLock::new();

/// Fixes the forwarding policy from the USB passthrough decision (on unless
/// the administrator disabled it) and writes it at Level 2. Called once by
/// [`super::configure_usb_passthrough`].
pub(super) fn configure(
    passthrough: arcen_session::pier_config::UsbPassthroughPolicy,
) -> HidForwardPolicy {
    let policy = POLICY
        .get_or_init(|| passthrough.hid_forward_policy())
        .clone();
    usb_forward::policy(
        policy.enabled(),
        passthrough.source != arcen_session::pier_config::UsbPassthroughSource::Default,
        policy.allow().map(<[_]>::len),
        policy.deny().len(),
        policy.max_devices(),
    );
    policy
}

/// The effective policy; unconfigured processes (tests, helpers) see the
/// default, which is on.
#[must_use]
pub fn policy() -> HidForwardPolicy {
    POLICY.get_or_init(HidForwardPolicy::default).clone()
}

/// The most devices this Pier holds for one connection at once.
#[must_use]
pub fn max_devices() -> u8 {
    policy().max_devices()
}

/// Why this Pier forwards no device now, whatever the session: the build
/// lacks the bridge, the administrator disabled USB passthrough, or no virtual
/// host controller is usable. `None`: it forwards.
#[must_use]
pub fn unavailable_reason() -> Option<String> {
    if !cfg!(feature = "native-tablet") {
        return Some("this Pier build does not contain the USB bridge".to_owned());
    }
    if let Some(reason) = super::usb_passthrough().disabled_reason() {
        return Some(reason.to_owned());
    }
    if !policy().enabled() {
        return Some(arcen_usb_bridge::ForwardRefusal::Disabled.to_string());
    }
    #[cfg(feature = "native-tablet")]
    {
        super::backend::available_backend().err()
    }
    #[cfg(not(feature = "native-tablet"))]
    {
        None
    }
}

/// Whether a Deck's offered device is a forwarded HID device (the shared
/// classifier admits it as one), not a tablet or anything else.
#[must_use]
pub fn is_forwardable(device: &UsbHardDeviceMsg) -> bool {
    device.report_descriptors().is_ok_and(|claims| {
        matches!(
            arcen_usb_bridge::classify_claimed_device(device.device_class, &claims),
            arcen_usb_bridge::DeviceAdmission::AdmittedHid(_)
        )
    })
}

/// One operator line about device forwarding, for `validate-config` and
/// Pier start.
#[must_use]
pub fn status_line() -> String {
    match unavailable_reason() {
        None => format!(
            "USB device forwarding: on, every device the shared classifier admits, up to {} \
             devices at once",
            policy().max_devices()
        ),
        Some(reason) => format!("USB device forwarding: off: {reason}"),
    }
}

/// Whether a hello offers device forwarding for `session`: forwarding is
/// available on this Pier and the session has a user to give a device to.
#[must_use]
pub fn offered(session: Option<&crate::session::lifecycle::SessionMetadata>) -> bool {
    unavailable_reason().is_none()
        && arcen_usb_bridge::admit_forwarded_session(super::session_seat(session)).is_ok()
}

/// Whether `session` may take a forwarded device, written at Level 2 with
/// the session's kind (the joined console is admitted like every session
/// with a user).
///
/// # Errors
///
/// The reason shown to the Deck.
pub fn session_decision(
    session: Option<&crate::session::lifecycle::SessionMetadata>,
    handle: u16,
    device: &UsbHardDeviceMsg,
) -> Result<(), String> {
    let seat = super::session_seat(session);
    let decision = unavailable_reason().map_or_else(
        || {
            arcen_usb_bridge::admit_forwarded_session(seat)
                .map_err(|denial| denial.reason().to_owned())
        },
        Err,
    );
    usb_forward::session(
        ForwardSide::Pier,
        Some(usb_forward::offered_identity(device)),
        Some(handle),
        seat.token(),
        "forwarded",
        decision.as_ref().copied().map_err(String::as_str),
    );
    decision
}

/// Writes, at Level 2, why a joined console's tablet takes the host-decoded
/// route and not the raw bridge: its X server is not one Arcen starts, so it
/// ignores every bridged device (the system-wide ignore class), and a
/// device tagged for it alone would never be admitted. A forwarded device
/// there needs no display server and is admitted.
pub fn log_joined_console_tablet(
    session: Option<&crate::session::lifecycle::SessionMetadata>,
    device: Option<&UsbHardDeviceMsg>,
) {
    let seat = super::session_seat(session);
    if seat != HardUsbSessionSeat::JoinedConsole {
        return;
    }
    let raw = arcen_usb_bridge::admit_hard_usb_session(seat).map_err(|denial| denial.reason());
    usb_forward::session(
        ForwardSide::Pier,
        device.map(usb_forward::offered_identity),
        None,
        seat.token(),
        "tablet_bridge",
        raw,
    );
}

pub use bridges::*;

/// Without the bridge (`native-tablet`) nothing is ever forwarded; the
/// types stay so the dispatcher reads the same.
#[cfg(not(feature = "native-tablet"))]
mod bridges {
    use arcen_protocol::messages::UsbHardDeviceMsg;
    use arcen_usb_bridge::AttachmentGeneration;

    /// Never built.
    #[derive(Debug, Clone)]
    pub struct AuthorizedForward {
        never: std::convert::Infallible,
    }

    /// Refuses every device.
    ///
    /// # Errors
    ///
    /// Always.
    pub fn authorize(
        _device: &UsbHardDeviceMsg,
        _deck_forwards: bool,
        _attached: usize,
    ) -> Result<AuthorizedForward, String> {
        Err("this Pier build does not contain the USB bridge".to_owned())
    }

    /// Never built.
    #[derive(Debug)]
    pub struct ForwardedBridge {
        pub handle: u16,
        pub device: UsbHardDeviceMsg,
        pub gate: arcen_usb_bridge::device_lifecycle::InputGate,
        never: std::convert::Infallible,
    }

    impl ForwardedBridge {
        pub async fn send_frame(&mut self, _frame: &[u8]) -> std::io::Result<()> {
            match self.never {}
        }

        pub const fn generation(&self) -> AttachmentGeneration {
            match self.never {}
        }

        pub async fn shutdown_because(self, _reason: &str) {
            match self.never {}
        }
    }

    /// Never attaches.
    ///
    /// # Errors
    ///
    /// Always.
    pub async fn attach(
        _binary: &std::path::Path,
        _session: Option<&crate::session::lifecycle::SessionMetadata>,
        _handle: u16,
        authorized: AuthorizedForward,
        _taken: &[AttachmentGeneration],
    ) -> Result<ForwardedBridge, String> {
        match authorized.never {}
    }

    /// Nothing a device does.
    #[derive(Debug)]
    pub enum ForwardedEvent {
        Frame {
            handle: u16,
            frame: Vec<u8>,
        },
        Failed {
            handle: u16,
            error: std::io::Error,
        },
        Verdict {
            handle: u16,
            result: Result<(), String>,
        },
    }

    pub async fn next_event(
        _devices: &mut arcen_usb_bridge::device_lifecycle::PierDevices<ForwardedBridge>,
    ) -> ForwardedEvent {
        std::future::pending().await
    }

    pub fn handle_of(
        _devices: &arcen_usb_bridge::device_lifecycle::PierDevices<ForwardedBridge>,
        _generation: AttachmentGeneration,
    ) -> Option<u16> {
        None
    }

    pub fn generations(
        _devices: &arcen_usb_bridge::device_lifecycle::PierDevices<ForwardedBridge>,
    ) -> Vec<AttachmentGeneration> {
        Vec::new()
    }
}

#[cfg(feature = "native-tablet")]
mod bridges {
    use super::{policy, session_decision};
    use crate::usb_bridge::{seat, BridgeAttachment, BridgedDevice, DISCOVERY_TIMEOUT};
    use arcen_observability::usb_forward;
    use arcen_protocol::messages::UsbHardDeviceMsg;
    use arcen_usb_bridge::device_lifecycle::PierDevices;
    use arcen_usb_bridge::forward_trace::{ForwardRoute as TraceRoute, ForwardSide};
    use arcen_usb_bridge::{AttachmentGeneration, BridgeSeat, ForwardRequest, ForwardRoute};
    use std::path::Path;
    use std::task::Poll;

    /// A forwarded device this Pier may attach: its claims, classified and
    /// admitted.
    #[derive(Debug, Clone)]
    pub struct AuthorizedForward {
        pub device: UsbHardDeviceMsg,
        pub report_descriptors: Vec<arcen_usb_bridge::InterfaceReportDescriptor>,
    }

    /// Classifies `device` and decides it with the administrator's policy
    /// for the Linux route, with `attached` devices on this connection
    /// already; every step is written at Level 2.
    ///
    /// # Errors
    ///
    /// The reason shown to the Deck.
    pub fn authorize(
        device: &UsbHardDeviceMsg,
        deck_forwards: bool,
        attached: usize,
    ) -> Result<AuthorizedForward, String> {
        let identity = usb_forward::offered_identity(device);
        let claims = device
            .report_descriptors()
            .map_err(|error| format!("the Deck's HID report descriptors are malformed: {error}"));
        let interface_numbers: Vec<u8> = device
            .hid_report_descriptors
            .iter()
            .map(|claim| claim.interface)
            .collect();
        usb_forward::device_seen(ForwardSide::Pier, identity, &interface_numbers);
        let claims = match claims {
            Ok(claims) => claims,
            Err(reason) => {
                usb_forward::refused(ForwardSide::Pier, Some(identity), &reason);
                return Err(reason);
            }
        };
        let admission = arcen_usb_bridge::classify_claimed_device(device.device_class, &claims);
        usb_forward::classified_device(ForwardSide::Pier, identity, &admission);
        let policy = policy();
        let decision = arcen_usb_bridge::admit_forwarded_device(&ForwardRequest {
            vendor_id: device.vendor_id,
            product_id: device.product_id,
            admission: &admission,
            claims: &claims,
            deck_forwards,
            policy: &policy,
            route: ForwardRoute::LinuxVhci,
            attached,
        });
        match decision {
            Ok(()) => {
                usb_forward::admitted(ForwardSide::Pier, TraceRoute::Vhci, identity);
                Ok(AuthorizedForward {
                    device: device.clone(),
                    report_descriptors: claims,
                })
            }
            Err(refusal) => {
                usb_forward::forward_refused(
                    ForwardSide::Pier,
                    TraceRoute::Vhci,
                    identity,
                    &refusal,
                );
                Err(refusal.to_string())
            }
        }
    }

    /// One forwarded device on its own port, helper and seat rule.
    pub struct ForwardedBridge {
        pub handle: u16,
        pub device: UsbHardDeviceMsg,
        bridge: BridgeAttachment,
        verdict: Option<tokio::sync::mpsc::Receiver<Result<(), String>>>,
        /// Holds the device's input reports until its nodes are proved.
        pub gate: arcen_usb_bridge::device_lifecycle::InputGate,
    }

    impl ForwardedBridge {
        /// A device on `process` whose nodes are not proved yet, for tests.
        #[cfg(test)]
        pub(crate) fn for_test(
            handle: u16,
            device: UsbHardDeviceMsg,
            process: crate::usb_bridge::BridgeProcess,
        ) -> Self {
            Self {
                handle,
                device,
                bridge: BridgeAttachment::PerAttachment(Box::new(process)),
                verdict: None,
                gate: arcen_usb_bridge::device_lifecycle::InputGate::new(),
            }
        }
    }

    impl std::fmt::Debug for ForwardedBridge {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter
                .debug_struct("ForwardedBridge")
                .field("handle", &self.handle)
                .field("vendor_id", &self.device.vendor_id)
                .field("product_id", &self.device.product_id)
                .finish_non_exhaustive()
        }
    }

    impl ForwardedBridge {
        /// The generation every URB of this device carries.
        #[must_use]
        pub const fn generation(&self) -> AttachmentGeneration {
            self.bridge.generation()
        }

        /// Passes one Deck frame (a completion the gate let through) to the
        /// helper.
        ///
        /// # Errors
        ///
        /// As the bridge's.
        pub async fn send_frame(&mut self, frame: &[u8]) -> std::io::Result<()> {
            self.bridge.send_frame(frame).await
        }

        /// Ends the bridge (bounded), with the reason the detach summary
        /// gives.
        pub async fn shutdown_because(self, reason: &str) {
            self.bridge.shutdown_because(reason).await;
        }
    }

    /// Attaches `device` as `handle` for `session`, with a generation no
    /// other live device has: the session decision, the X servers' proof,
    /// the helper with its seat rule, and the proof of the device's nodes
    /// (`verdict`, read by [`next_event`]).
    ///
    /// # Errors
    ///
    /// The reason shown to the Deck.
    pub async fn attach(
        binary: &Path,
        session: Option<&crate::session::lifecycle::SessionMetadata>,
        handle: u16,
        authorized: AuthorizedForward,
        taken: &[AttachmentGeneration],
    ) -> Result<ForwardedBridge, String> {
        session_decision(session, handle, &authorized.device)?;
        let uid = session
            .map(|session| session.uid)
            .ok_or_else(|| "there is no session to give the device to".to_owned())?;
        if let Err(gap) = seat::x11_forwarded_isolation() {
            let reason = format!(
                "a forwarded device would not be kept from every display server on this host \
                 ({gap:?}); the host's administrator restarts the display manager once after \
                 installing Arcen"
            );
            usb_forward::session(
                ForwardSide::Pier,
                Some(usb_forward::offered_identity(&authorized.device)),
                Some(handle),
                crate::usb_bridge::session_seat(session).token(),
                "forwarded",
                Err(&reason),
            );
            return Err(reason);
        }
        let mut random = [0_u8; 8];
        getrandom::getrandom(&mut random).map_err(|error| error.to_string())?;
        let seat = BridgeSeat::forwarded(uid, random).map_err(|error| error.to_string())?;
        let generation = loop {
            let generation = crate::usb_bridge::fresh_attachment_generation()
                .map_err(|error| error.to_string())?;
            if !taken.contains(&generation) {
                break generation;
            }
        };
        let identity = usb_forward::offered_identity(&authorized.device);
        let (process, prefix) = crate::usb_bridge::spawn_device(
            binary,
            generation,
            BridgedDevice {
                speed: authorized.device.speed,
                identity,
                report_descriptors: &authorized.report_descriptors,
                handle: Some(handle),
            },
            &seat,
        )
        .await?;
        tracing::info!(
            target: "arcen::usb",
            handle,
            bridge = %seat.seat_name(),
            port = %prefix,
            vendor_id = authorized.device.vendor_id,
            product_id = authorized.device.product_id,
            "forwarded device up on seat0 for its user alone (no display server, no console)"
        );
        let (verdict, receiver) = tokio::sync::mpsc::channel(2);
        tokio::spawn(async move {
            // The proof, then a look again every second for as long as the
            // device is attached: a driver that binds late, or a child
            // keyboard, refuses it then.
            let (proof_prefix, proof_seat) = (prefix.clone(), seat.clone());
            #[allow(
                clippy::disallowed_methods,
                reason = "awaited to completion; bounded by DISCOVERY_TIMEOUT plus one udevadm settle"
            )]
            let found = tokio::task::spawn_blocking(move || {
                seat::discover_forwarded_nodes(&proof_prefix, &proof_seat, uid, DISCOVERY_TIMEOUT)
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            let proved = found.is_ok();
            let outcome = found.map(|nodes| {
                tracing::info!(
                    target: "arcen::usb",
                    handle,
                    nodes = ?nodes.iter().map(|node| node.devnode.as_str()).collect::<Vec<_>>(),
                    "forwarded device nodes verified: hid-generic alone, the session user's alone, no keyboard or pointer, ignored by every display server"
                );
            });
            if verdict.send(outcome).await.is_err() || !proved {
                return;
            }
            loop {
                tokio::time::sleep(seat::FORWARDED_RECHECK).await;
                if verdict.is_closed() {
                    return;
                }
                let (look_prefix, look_seat) = (prefix.clone(), seat.clone());
                #[allow(
                    clippy::disallowed_methods,
                    reason = "awaited to completion; one bounded sysfs and udev read"
                )]
                let look = tokio::task::spawn_blocking(move || {
                    seat::recheck_forwarded(&look_prefix, &look_seat, uid)
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
                if let Err(reason) = look {
                    let _ = verdict.send(Err(reason)).await;
                    return;
                }
            }
        });
        Ok(ForwardedBridge {
            handle,
            device: authorized.device,
            bridge: BridgeAttachment::PerAttachment(Box::new(process)),
            verdict: Some(receiver),
            gate: arcen_usb_bridge::device_lifecycle::InputGate::new(),
        })
    }

    /// What one of the devices did.
    #[derive(Debug)]
    pub enum ForwardedEvent {
        /// A frame for the Deck.
        Frame { handle: u16, frame: Vec<u8> },
        /// The device's bridge failed (its helper ended, or a descriptor it
        /// served contradicts its authorization).
        Failed { handle: u16, error: std::io::Error },
        /// The proof of its nodes.
        Verdict {
            handle: u16,
            result: Result<(), String>,
        },
    }

    /// The next thing any of `devices` did (pending forever while there is
    /// none). Cancel-safe.
    pub async fn next_event(devices: &mut PierDevices<ForwardedBridge>) -> ForwardedEvent {
        if !devices.active() {
            return std::future::pending().await;
        }
        std::future::poll_fn(|context| {
            for (handle, bridge) in devices.iter_mut() {
                if let Some(verdict) = bridge.verdict.as_mut() {
                    if let Poll::Ready(result) = verdict.poll_recv(context) {
                        let result = result.unwrap_or_else(|| {
                            Err("the node proof ended without an answer".to_owned())
                        });
                        // A proved device stays watched; the channel ends
                        // with a refusal.
                        if result.is_err() {
                            bridge.verdict = None;
                        }
                        return Poll::Ready(ForwardedEvent::Verdict { handle, result });
                    }
                }
                let BridgeAttachment::PerAttachment(process) = &mut bridge.bridge;
                if let Poll::Ready(frame) = process.poll_frame(context) {
                    return Poll::Ready(match frame {
                        Ok(frame) => ForwardedEvent::Frame { handle, frame },
                        Err(error) => ForwardedEvent::Failed { handle, error },
                    });
                }
            }
            Poll::Pending
        })
        .await
    }

    /// The handle of the device whose URBs carry `generation`.
    #[must_use]
    pub fn handle_of(
        devices: &PierDevices<ForwardedBridge>,
        generation: AttachmentGeneration,
    ) -> Option<u16> {
        devices
            .iter()
            .find(|(_, bridge)| bridge.generation() == generation)
            .map(|(handle, _)| handle)
    }

    /// Every live generation.
    #[must_use]
    pub fn generations(devices: &PierDevices<ForwardedBridge>) -> Vec<AttachmentGeneration> {
        devices
            .iter()
            .map(|(_, bridge)| bridge.generation())
            .collect()
    }
}
