// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! USB forwarding records (Native tablet, growing into HID device
//! forwarding): one vocabulary and one level for each record, the same on
//! every Deck and Pier.
//!
//! Every record is emitted on [`TARGET`] with a message that starts with the
//! event name and carries its facts as `key=value` tokens, so it reads the
//! same in a text log, a JSON Lines log and a support bundle, and
//! `scripts/usb-forward-trace-diff.py` can compare a Deck's log with a
//! Pier's. Values never contain spaces; free text comes last as
//! `reason="..."`.
//!
//! | Level | What |
//! | --- | --- |
//! | 0 Critical | A forwarding failure that ends the device or the bridge; a descriptor that contradicts what was admitted; a USB/IP protocol error |
//! | 1 Error | An attach, detach or capture failure; a completion with an unexpected status; a USB/IP op or URB refusal (first of each kind per attachment); a refused `usb.hid_devices` |
//! | 2 Info | A Pier's forwarding policy at start; device seen, classifier outcome, the session decision (which route, the joined console included), admitted or refused, a device's attach or detach request with its reason, attached, the HID view (interfaces kept and hidden)\*, interfaces withheld from the host, detached, the detach summary with the counters, a USB/IP import or port reset |
//! | 3 Debug | Every URB frame, its payload in hex (bounded), every pen button edge, and every request the HID view stalled locally\* |
//!
//! \* Not written yet: [`UsbForwardEvent::HidView`], [`UsbForwardEvent::HiddenStall`]
//! and the `refusal` token on [`UsbForwardEvent::Refused`] are emitted once a
//! product forwards non-tablet devices (Phase 2).
//!
//! Level 3 records every report a forwarded device sends and every pen
//! button: it is off by default and should be lowered after a test.

use crate::OperationalProfile;
use crate::names::target;

/// The tracing target of every USB forwarding record.
pub const TARGET: &str = target::HID;

/// Every USB forwarding record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UsbForwardEvent {
    /// A device was offered for forwarding (`vid`, `pid`, `interfaces`).
    DeviceSeen,
    /// What the shared classifier made of it (`outcome`, `reason`).
    Classified,
    /// Admission let it through (`route`).
    Admitted,
    /// Admission refused it (`reason`; `refusal` once a product forwards
    /// non-tablet devices, Phase 2).
    Refused,
    /// The bridge is up (`vid`, `pid`, `gen`, `route`, `kept`, `hidden`).
    Attached,
    /// The bridge ended (`reason`).
    Detached,
    /// The detach summary: every counter of the attachment.
    Summary,
    /// A device could not be attached.
    AttachFailed,
    /// A device could not be detached cleanly.
    DetachFailed,
    /// A Deck could not capture the device.
    CaptureFailed,
    /// A completion with an unexpected status.
    UnexpectedStatus,
    /// A descriptor the device served contradicts what was admitted.
    GuardViolation,
    /// A forwarding failure that ended the device or the bridge.
    ForwardFailed,
    /// One URB frame.
    Urb,
    /// One pen button edge (Tablet support and Native tablet).
    PenButton,
    /// A USB/IP client imported the device (`busid`, `devid`).
    UsbipImported,
    /// The USB/IP server refused a client's op request (`refusal`).
    UsbipOpRefused,
    /// The USB/IP server refused one URB, the connection goes on
    /// (`refusal`; first of each kind per attachment).
    UsbipSubmitRefused,
    /// A USB/IP client reset the port; the server answered it.
    UsbipPortReset,
    /// A USB/IP protocol error that ends the connection.
    UsbipError,
    /// The HID view a composite device is shown with: the interfaces kept
    /// and hidden (`kept`, `hidden`, `rewritten`). Emitted once a product
    /// forwards non-tablet devices (Phase 2).
    HidView,
    /// An interface the host's publish policy does not present
    /// (`iface`, `refusal`).
    Withheld,
    /// A request the HID view answered with a stall without the device
    /// (`target`, `setup`). Emitted once a product forwards non-tablet
    /// devices (Phase 2).
    HiddenStall,
    /// `usb.hid_devices` in the Pier configuration was refused (`reason`).
    ConfigRefused,
    /// A Pier's effective device-forwarding policy at start (`enabled`,
    /// `source`, `allow`, `deny`, `max`).
    Policy,
    /// Whether this session may take the device, and by which route
    /// (`seat`, `path`, `decision`, `reason`).
    Session,
    /// A device's attach or detach was asked for (`action`, `handle`,
    /// `by`, `reason`).
    Request,
}

impl UsbForwardEvent {
    /// Every record, in the order the log reference lists them.
    pub const ALL: [Self; 27] = [
        Self::DeviceSeen,
        Self::Classified,
        Self::Admitted,
        Self::Refused,
        Self::Attached,
        Self::Detached,
        Self::Summary,
        Self::AttachFailed,
        Self::DetachFailed,
        Self::CaptureFailed,
        Self::UnexpectedStatus,
        Self::GuardViolation,
        Self::ForwardFailed,
        Self::Urb,
        Self::PenButton,
        Self::UsbipImported,
        Self::UsbipOpRefused,
        Self::UsbipSubmitRefused,
        Self::UsbipPortReset,
        Self::UsbipError,
        Self::HidView,
        Self::Withheld,
        Self::HiddenStall,
        Self::ConfigRefused,
        Self::Policy,
        Self::Session,
        Self::Request,
    ];

    /// The stable name every message starts with.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::DeviceSeen => "usb.forward.device_seen",
            Self::Classified => "usb.forward.classified",
            Self::Admitted => "usb.forward.admitted",
            Self::Refused => "usb.forward.refused",
            Self::Attached => "usb.forward.attached",
            Self::Detached => "usb.forward.detached",
            Self::Summary => "usb.forward.summary",
            Self::AttachFailed => "usb.forward.attach_failed",
            Self::DetachFailed => "usb.forward.detach_failed",
            Self::CaptureFailed => "usb.forward.capture_failed",
            Self::UnexpectedStatus => "usb.forward.unexpected_status",
            Self::GuardViolation => "usb.forward.guard_violation",
            Self::ForwardFailed => "usb.forward.failed",
            Self::Urb => "usb.forward.urb",
            Self::PenButton => "pen.button",
            Self::UsbipImported => "usb.forward.usbip_imported",
            Self::UsbipOpRefused => "usb.forward.usbip_op_refused",
            Self::UsbipSubmitRefused => "usb.forward.usbip_submit_refused",
            Self::UsbipPortReset => "usb.forward.usbip_port_reset",
            Self::UsbipError => "usb.forward.usbip_error",
            Self::HidView => "usb.forward.hid_view",
            Self::Withheld => "usb.forward.withheld",
            Self::HiddenStall => "usb.forward.hidden_stall",
            Self::ConfigRefused => "usb.forward.config_refused",
            Self::Policy => "usb.forward.policy",
            Self::Session => "usb.forward.session",
            Self::Request => "usb.forward.request",
        }
    }

    /// The lowest `logging.level` (Pier) or **Log level** (Deck) that
    /// records it.
    #[must_use]
    pub const fn profile(self) -> OperationalProfile {
        match self {
            Self::GuardViolation | Self::ForwardFailed | Self::UsbipError => {
                OperationalProfile::Critical
            }
            Self::AttachFailed
            | Self::DetachFailed
            | Self::CaptureFailed
            | Self::UnexpectedStatus
            | Self::UsbipOpRefused
            | Self::UsbipSubmitRefused
            | Self::ConfigRefused => OperationalProfile::Error,
            Self::DeviceSeen
            | Self::Classified
            | Self::Admitted
            | Self::Refused
            | Self::Attached
            | Self::Detached
            | Self::Summary
            | Self::UsbipImported
            | Self::UsbipPortReset
            | Self::HidView
            | Self::Withheld
            | Self::Policy
            | Self::Session
            | Self::Request => OperationalProfile::Info,
            Self::Urb | Self::PenButton | Self::HiddenStall => OperationalProfile::Debug,
        }
    }

    /// The record a message names.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|event| event.name() == name)
    }
}

/// The keys every record uses.
pub mod field {
    /// `deck` or `pier`: which end wrote the record.
    pub const SIDE: &str = "side";
    /// How the device reaches the other side (`vhci`, `usbip-win2`,
    /// `iohiduserdevice`, `host-read`, `iousbhost`, `libusb`, `winusb`,
    /// `synthetic`).
    pub const ROUTE: &str = "route";
    /// The attachment generation.
    pub const GENERATION: &str = "gen";
    /// The URB id on the wire, equal on both sides.
    pub const SEQ: &str = "seq";
    /// `pier_to_deck` or `deck_to_pier`.
    pub const DIRECTION: &str = "dir";
    /// `submit`, `cancel` or `complete`.
    pub const PHASE: &str = "phase";
    /// USB vendor id, four hex digits.
    pub const VENDOR: &str = "vid";
    /// USB product id, four hex digits.
    pub const PRODUCT: &str = "pid";
    /// USB interface number, `-` when unknown.
    pub const INTERFACE: &str = "iface";
    /// Endpoint address in hex, `-` when unknown.
    pub const ENDPOINT: &str = "ep";
    /// `control` or `interrupt`.
    pub const TRANSFER: &str = "xfer";
    /// A control transfer's setup packet, 16 hex digits, `-` otherwise.
    pub const SETUP: &str = "setup";
    /// Completion status.
    pub const STATUS: &str = "status";
    /// Submit: the length asked for; completion: the length returned.
    pub const LENGTH: &str = "len";
    /// The payload in hex, at most 64 bytes, `-` when none.
    pub const DATA: &str = "data";
    /// `1` when `data` holds fewer bytes than `len`.
    pub const TRUNCATED: &str = "trunc";
    /// How long the transfer was outstanding on this side.
    pub const LATENCY_US: &str = "lat_us";
    /// The classifier's outcome (`tablet`, `input_path`, `admitted_hid`,
    /// `refused`).
    pub const OUTCOME: &str = "outcome";
    /// Why something was refused, as a stable token.
    pub const REFUSAL: &str = "refusal";
    /// A device's handle on its connection (`0` for the hello's device).
    pub const HANDLE: &str = "handle";
    /// Free text, always last and quoted.
    pub const REASON: &str = "reason";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_record_has_one_unique_name() {
        for event in UsbForwardEvent::ALL {
            assert_eq!(UsbForwardEvent::from_name(event.name()), Some(event));
            assert!(!event.name().contains(' '));
        }
        let mut names: Vec<_> = UsbForwardEvent::ALL.iter().map(|e| e.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), UsbForwardEvent::ALL.len());
    }

    #[test]
    fn level_mapping_follows_the_four_profiles() {
        use OperationalProfile::{Critical, Debug, Error, Info};
        let at = |profile| {
            UsbForwardEvent::ALL
                .into_iter()
                .filter(move |event| event.profile() == profile)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            at(Critical),
            [
                UsbForwardEvent::GuardViolation,
                UsbForwardEvent::ForwardFailed,
                UsbForwardEvent::UsbipError,
            ]
        );
        assert_eq!(at(Error).len(), 7);
        assert!(at(Info).contains(&UsbForwardEvent::Summary));
        assert_eq!(
            at(Debug),
            [
                UsbForwardEvent::Urb,
                UsbForwardEvent::PenButton,
                UsbForwardEvent::HiddenStall
            ]
        );
        // A Level 2 bundle carries every record a tester compares; Level 3
        // adds only the per-frame and per-edge detail.
        assert!(
            OperationalProfile::Info.includes(UsbForwardEvent::Summary.profile())
                && !OperationalProfile::Info.includes(UsbForwardEvent::Urb.profile())
        );
    }

    #[test]
    fn no_field_is_redacted_by_support_bundles() {
        use crate::{RedactionDecision, SupportBundleRedactionPolicy};
        for name in [
            field::SIDE,
            field::ROUTE,
            field::GENERATION,
            field::SEQ,
            field::DIRECTION,
            field::PHASE,
            field::VENDOR,
            field::PRODUCT,
            field::INTERFACE,
            field::ENDPOINT,
            field::TRANSFER,
            field::SETUP,
            field::STATUS,
            field::LENGTH,
            field::DATA,
            field::TRUNCATED,
            field::LATENCY_US,
            field::OUTCOME,
            field::REFUSAL,
            field::HANDLE,
            field::REASON,
        ] {
            assert_eq!(
                SupportBundleRedactionPolicy::classify_key(name),
                RedactionDecision::Keep,
                "{name}"
            );
        }
    }

    #[test]
    fn a_support_bundle_keeps_a_frame_record_as_written() {
        use crate::{BundlePseudonymKey, BundlePseudonymizer};
        let pseudonymizer = BundlePseudonymizer::new(BundlePseudonymKey::zeroed());
        let line = "usb.forward.urb side=deck route=iousbhost gen=7 seq=3 dir=deck_to_pier \
                    phase=complete vid=056a pid=0374 iface=0 ep=0x81 xfer=interrupt setup=- \
                    status=success len=10 lat_us=812 data=02a0fe80deadbeef0a0b trunc=0";
        assert_eq!(pseudonymizer.pseudonymize_ip_literals(line), None);
        assert_eq!(pseudonymizer.pseudonymize_home_paths(line), None);
    }
}
