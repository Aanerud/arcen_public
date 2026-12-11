// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The records of the shared HID admission (`arcen_usb_bridge`
//! `hid_admission`, `hid_view`): what the classifier made of a device and
//! why, the view a composite device is shown with, the interfaces a host's
//! publish policy withholds, the requests the view stalls locally, a
//! forwarding refusal, a guard violation and a refused `usb.hid_devices`.
//!
//! Every typed value is written as a stable token (`refusal=`, `outcome=`,
//! `target=`…) beside its words (`reason="…"`), so a log can be filtered
//! without parsing prose. Nothing here carries a payload below Level 3, and
//! nothing is formatted when its level is off.

use super::{ForwardRoute, Line, UsbForwardLog, level_3_on, optional};
use arcen_telemetry::OperationalProfile;
use arcen_telemetry::usb_forward::{TARGET, UsbForwardEvent, field};
use arcen_usb_bridge::forward_trace::ForwardSide;
use arcen_usb_bridge::{
    BridgedDeviceViolation, DeviceAdmission, ForwardRefusal, HidDescriptorError, HidForwardPolicy,
    HidRefusal, HidView, HidViewError, HiddenTarget, InputPathKind, InterfaceReportDescriptor,
    PositionAxisDefect, PublishRefusal, SetupPacket, UnsafeReport, UsbDeviceId,
    parse_configuration_descriptor,
};

/// Whether a record of `event` reaches any log right now.
fn on(event: UsbForwardEvent) -> bool {
    match event.profile() {
        OperationalProfile::Critical => tracing::enabled!(target: TARGET, tracing::Level::ERROR),
        OperationalProfile::Error => tracing::enabled!(target: TARGET, tracing::Level::WARN),
        OperationalProfile::Info => tracing::enabled!(target: TARGET, tracing::Level::INFO),
        OperationalProfile::Debug => level_3_on(),
    }
}

/// The token of the session input a device would duplicate.
#[must_use]
pub const fn input_path_token(kind: InputPathKind) -> &'static str {
    match kind {
        InputPathKind::Pen => "pen",
        InputPathKind::Keyboard => "keyboard",
        InputPathKind::SystemControl => "system_control",
        InputPathKind::Pointer => "pointer",
    }
}

/// The token of a report descriptor the parser refused.
#[must_use]
pub const fn descriptor_error_token(error: HidDescriptorError) -> &'static str {
    match error {
        HidDescriptorError::Empty => "empty",
        HidDescriptorError::TooLarge { .. } => "too_large",
        HidDescriptorError::Truncated { .. } => "truncated",
        HidDescriptorError::UnbalancedCollection { .. } => "unbalanced_collection",
        HidDescriptorError::UnterminatedCollection => "unterminated_collection",
        HidDescriptorError::CollectionTooDeep => "collection_too_deep",
        HidDescriptorError::TooManyCollections => "too_many_collections",
        HidDescriptorError::TooManyUsages => "too_many_usages",
        HidDescriptorError::GlobalStack => "global_stack",
        HidDescriptorError::AmbiguousUsagePage { .. } => "ambiguous_usage_page",
        HidDescriptorError::UnpairedUsageRange { .. } => "unpaired_usage_range",
    }
}

/// The token of a device whose descriptors cannot be given a HID view.
#[must_use]
pub const fn view_error_token(error: &HidViewError) -> &'static str {
    match error {
        HidViewError::DeviceDescriptor => "device_descriptor",
        HidViewError::ConfigurationCount(_) => "configuration_count",
        HidViewError::TooLarge(_) => "too_large",
        HidViewError::Malformed { .. } => "malformed",
        HidViewError::TooManyInterfaces => "too_many_interfaces",
        HidViewError::KeptInterfaces => "kept_interfaces",
        HidViewError::Unparseable(_) => "unparseable",
        HidViewError::Claims => "claims",
        HidViewError::SuperSpeed(_) => "super_speed",
    }
}

const fn axis_defect_token(defect: PositionAxisDefect) -> &'static str {
    match defect {
        PositionAxisDefect::EmptyLogicalRange => "empty_logical_range",
        PositionAxisDefect::EmptyPhysicalExtent => "empty_physical_extent",
        PositionAxisDefect::UnitWithoutExtent => "unit_without_extent",
        PositionAxisDefect::UndeclaredPhysicalExtent => "undeclared_physical_extent",
    }
}

/// The token of the classifier's refusal.
#[must_use]
pub const fn hid_refusal_token(refusal: &HidRefusal) -> &'static str {
    match refusal {
        HidRefusal::DeviceClass(_) => "device_class",
        HidRefusal::Interface(_) => "interface_class",
        HidRefusal::XboxController { .. } => "xbox_controller",
        HidRefusal::NoHidInterface => "no_hid_interface",
        HidRefusal::Bounds(_) => "bounds",
        HidRefusal::Malformed { .. } => "malformed",
        HidRefusal::Configuration(_) => "configuration",
        HidRefusal::PositionAxis(_) => "position_axis",
        HidRefusal::Digitizer { .. } => "digitizer",
        HidRefusal::PowerDevice { .. } => "power_device",
        HidRefusal::Unrecognised { .. } => "unrecognised",
        HidRefusal::NoCollection { .. } => "no_collection",
    }
}

/// The token of an interface a publish policy withholds.
#[must_use]
pub const fn publish_refusal_token(refusal: &PublishRefusal) -> &'static str {
    match refusal {
        PublishRefusal::Malformed => "malformed",
        PublishRefusal::Collection { .. } => "collection",
        PublishRefusal::Input { .. } => "input",
        PublishRefusal::ApplePage { .. } => "apple_page",
        PublishRefusal::HostPublishesNone => "host_publishes_none",
        PublishRefusal::Pointer { .. } => "pointer",
        PublishRefusal::MultiAxis { .. } => "multi_axis",
    }
}

/// The token of a Pier's forwarding refusal.
#[must_use]
pub const fn forward_refusal_token(refusal: &ForwardRefusal) -> &'static str {
    match refusal {
        ForwardRefusal::Tablet => "tablet",
        ForwardRefusal::InputPath(_) => "input_path",
        ForwardRefusal::Refused(_) => "classifier",
        ForwardRefusal::DeckWithoutForwarding => "deck_without_forwarding",
        ForwardRefusal::Disabled => "disabled",
        ForwardRefusal::Denied(_) => "denied",
        ForwardRefusal::NotAllowed => "not_allowed",
        ForwardRefusal::TooManyDevices { .. } => "too_many_devices",
        ForwardRefusal::Route { .. } => "route",
    }
}

/// The token of a guard violation.
#[must_use]
pub const fn guard_violation_token(violation: &BridgedDeviceViolation) -> &'static str {
    match violation {
        BridgedDeviceViolation::TooManyPending => "too_many_pending",
        BridgedDeviceViolation::ReportUnclaimed { .. } => "report_unclaimed",
        BridgedDeviceViolation::ReportMismatch { .. } => "report_mismatch",
        BridgedDeviceViolation::ReportTruncated { .. } => "report_truncated",
        BridgedDeviceViolation::ReportUnsafe { .. } => "report_unsafe",
        BridgedDeviceViolation::Device(_) => "device_descriptor",
        BridgedDeviceViolation::Configuration(_) => "configuration",
    }
}

/// The token of what a locally stalled request addressed.
#[must_use]
pub const fn hidden_target_token(target: HiddenTarget) -> &'static str {
    match target {
        HiddenTarget::Interface(_) => "interface",
        HiddenTarget::Endpoint(_) => "endpoint",
        HiddenTarget::Configuration => "configuration",
        HiddenTarget::DeviceQualifier => "device_qualifier",
        HiddenTarget::Request { .. } => "request",
    }
}

/// The finer tokens of a classifier refusal: the parser's or the view's
/// own reason, the axis defect, the USB version of a USB 3 device.
fn refusal_details(line: Line, refusal: &HidRefusal) -> Line {
    match refusal {
        HidRefusal::Malformed {
            interface,
            error: Some(error),
        } => line
            .kv(field::INTERFACE, interface)
            .kv("descriptor_error", descriptor_error_token(*error)),
        HidRefusal::Malformed {
            interface,
            error: None,
        }
        | HidRefusal::XboxController { interface }
        | HidRefusal::NoCollection { interface }
        | HidRefusal::Digitizer { interface, .. }
        | HidRefusal::PowerDevice { interface, .. }
        | HidRefusal::Unrecognised { interface, .. } => line.kv(field::INTERFACE, interface),
        HidRefusal::Interface(raw) => line.kv(field::INTERFACE, raw.number).kv(
            "class",
            format_args!(
                "{:02x}/{:02x}/{:02x}",
                raw.class, raw.subclass, raw.protocol
            ),
        ),
        HidRefusal::Configuration(error) => {
            let line = line.kv("view_error", view_error_token(error));
            match error {
                HidViewError::SuperSpeed(bcd) => line.kv("bcd_usb", format_args!("{bcd:04x}")),
                _ => line,
            }
        }
        HidRefusal::PositionAxis(fault) => line
            .kv(field::INTERFACE, fault.interface)
            .kv("axis_defect", axis_defect_token(fault.defect)),
        HidRefusal::DeviceClass(_) | HidRefusal::NoHidInterface | HidRefusal::Bounds(_) => line,
    }
}

/// Level 2: what the shared classifier made of a device, as a typed
/// outcome with its reason.
pub fn classified_device(side: ForwardSide, device: UsbDeviceId, admission: &DeviceAdmission) {
    if !on(UsbForwardEvent::Classified) {
        return;
    }
    let line = Line::new(UsbForwardEvent::Classified)
        .kv(field::SIDE, side.token())
        .device(device);
    match admission {
        DeviceAdmission::Tablet(_) => line.kv(field::OUTCOME, "tablet"),
        DeviceAdmission::InputPath(kind) => line
            .kv(field::OUTCOME, "input_path")
            .kv("kind", input_path_token(*kind))
            .reason(&format!(
                "it is {kind}, which reaches the host through Arcen already"
            )),
        DeviceAdmission::AdmittedHid(admitted) => line.kv(field::OUTCOME, "admitted_hid").kv(
            "classes",
            admitted
                .classes()
                .iter()
                .map(|class| class.token())
                .collect::<Vec<_>>()
                .join(","),
        ),
        DeviceAdmission::Refused(refusal) => refusal_details(
            line.kv(field::OUTCOME, "refused")
                .kv(field::REFUSAL, hid_refusal_token(refusal)),
            refusal,
        )
        .reason(&refusal.to_string()),
    }
    .emit(UsbForwardEvent::Classified);
}

/// [`classified_device`] for the claims a Deck offered, classified with
/// the shared classifier (`arcen_usb_bridge::classify_claimed_device`);
/// claims that cannot be read are a refusal. `claims` decodes them, and is
/// called only when Level 2 is on: below it nothing is decoded or
/// classified.
pub fn classified_claims<E: std::fmt::Display>(
    side: ForwardSide,
    device: UsbDeviceId,
    device_class: u8,
    claims: impl FnOnce() -> Result<Vec<InterfaceReportDescriptor>, E>,
) {
    if !on(UsbForwardEvent::Classified) {
        return;
    }
    match claims() {
        Ok(claims) => classified_device(
            side,
            device,
            &arcen_usb_bridge::classify_claimed_device(device_class, &claims),
        ),
        Err(reason) => Line::new(UsbForwardEvent::Classified)
            .kv(field::SIDE, side.token())
            .device(device)
            .kv(field::OUTCOME, "refused")
            .kv(field::REFUSAL, "claims")
            .reason(&reason.to_string())
            .emit(UsbForwardEvent::Classified),
    }
}

/// Level 2: a Pier does not forward a device, and why. No product calls this yet: it is for the forwarding of non-tablet
/// devices (Phase 2).
pub fn forward_refused(
    side: ForwardSide,
    route: ForwardRoute,
    device: UsbDeviceId,
    refusal: &ForwardRefusal,
) {
    if !on(UsbForwardEvent::Refused) {
        return;
    }
    let line = Line::new(UsbForwardEvent::Refused)
        .kv(field::SIDE, side.token())
        .kv(field::ROUTE, route.token())
        .device(device)
        .kv(field::REFUSAL, forward_refusal_token(refusal));
    let line = match refusal {
        ForwardRefusal::InputPath(kind) => line.kv("kind", input_path_token(*kind)),
        ForwardRefusal::Refused(reason) => refusal_details(
            line.kv("classifier_refusal", hid_refusal_token(reason)),
            reason,
        ),
        ForwardRefusal::TooManyDevices { max } => line.kv("max", max),
        ForwardRefusal::Route { interface, refusal } => line
            .kv(field::INTERFACE, interface)
            .kv("publish_refusal", publish_refusal_token(refusal)),
        _ => line,
    };
    line.reason(&refusal.to_string())
        .emit(UsbForwardEvent::Refused);
}

/// Level 1: `usb.hid_devices` in a Pier configuration `document` is
/// refused. Returns the record's line when it is, whether or not a log is
/// set up: a Pier reads its configuration before its log level, so the
/// caller writes the line to standard error beside its own message.
#[must_use]
pub fn hid_devices_config_refused(document: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(document).ok()?;
    let section = value.get("usb")?.get("hid_devices")?;
    // `null` is a valid `Option`, the same as leaving the setting out.
    let error = serde_json::from_value::<Option<HidForwardPolicy>>(section.clone()).err()?;
    let line = Line::new(UsbForwardEvent::ConfigRefused)
        .kv(field::SIDE, ForwardSide::Pier.token())
        .kv("setting", "usb.hid_devices")
        .reason(&error.to_string());
    let text = line.0.clone();
    line.emit(UsbForwardEvent::ConfigRefused);
    Some(text)
}

/// The host's interface numbers a view keeps, the device's in brackets
/// where they differ.
fn kept_list(view: &HidView) -> String {
    let Ok(parsed) = parse_configuration_descriptor(view.configuration_descriptor()) else {
        return "-".to_owned();
    };
    let mut kept: Vec<String> = parsed
        .interfaces
        .iter()
        .map(|interface| {
            let host = interface.number.0;
            match view.device_interface(host) {
                Some(device) if device != host => format!("{host}({device})"),
                _ => host.to_string(),
            }
        })
        .collect();
    kept.dedup();
    if kept.is_empty() {
        "-".to_owned()
    } else {
        kept.join(",")
    }
}

impl UsbForwardLog {
    /// Level 2: the HID view the host is shown. `kept` lists the host's
    /// interface numbers (the device's in brackets when they differ),
    /// `hidden` each hidden interface with its class. No product calls this yet: it is for the forwarding of non-tablet
    /// devices (Phase 2).
    pub fn view(&self, view: &HidView) {
        if !on(UsbForwardEvent::HidView) {
            return;
        }
        let hidden: Vec<String> = view
            .hidden_interfaces()
            .iter()
            .map(|raw| {
                format!(
                    "{}:{:02x}/{:02x}/{:02x}",
                    raw.number, raw.class, raw.subclass, raw.protocol
                )
            })
            .collect();
        let generation = self.generation_value();
        self.line(UsbForwardEvent::HidView)
            .generation(generation)
            .device(self.device)
            .kv("kept", kept_list(view))
            .kv(
                "hidden",
                if hidden.is_empty() {
                    "-".to_owned()
                } else {
                    hidden.join(",")
                },
            )
            .kv("rewritten", u8::from(view.rewrites_device()))
            .kv("bcd_usb", format_args!("{:04x}", view.bcd_usb()))
            .emit(UsbForwardEvent::HidView);
    }

    /// Level 2: an interface the host's publish policy does not present.
    pub fn withheld(&self, interface: u8, refusal: &PublishRefusal) {
        if !on(UsbForwardEvent::Withheld) {
            return;
        }
        let generation = self.generation_value();
        self.line(UsbForwardEvent::Withheld)
            .generation(generation)
            .device(self.device)
            .kv(field::INTERFACE, interface)
            .kv(field::REFUSAL, publish_refusal_token(refusal))
            .reason(&refusal.to_string())
            .emit(UsbForwardEvent::Withheld);
    }

    /// Level 3: a request the HID view stalled without the device. Costs a
    /// level check when Level 3 is off. No product calls this yet: it is for the forwarding of non-tablet
    /// devices (Phase 2).
    pub fn stalled_locally(&self, setup: SetupPacket, target: HiddenTarget) {
        if !level_3_on() {
            return;
        }
        let number = match target {
            HiddenTarget::Interface(number) | HiddenTarget::Endpoint(number) => Some(number),
            HiddenTarget::Configuration
            | HiddenTarget::DeviceQualifier
            | HiddenTarget::Request { .. } => None,
        };
        let [value_low, value_high] = setup.value.to_le_bytes();
        let [index_low, index_high] = setup.index.to_le_bytes();
        let [length_low, length_high] = setup.length.to_le_bytes();
        let generation = self.generation_value();
        let line = self
            .line(UsbForwardEvent::HiddenStall)
            .generation(generation)
            .device(self.device)
            .kv("target", hidden_target_token(target))
            .kv("number", optional(number))
            .kv(
                field::SETUP,
                format_args!(
                    "{:02x}{:02x}{value_low:02x}{value_high:02x}{index_low:02x}{index_high:02x}\
                     {length_low:02x}{length_high:02x}",
                    setup.request_type, setup.request
                ),
            )
            .0;
        self.queue_line(line);
    }

    /// Level 0: [`Self::guard_violation`] with the violation's tokens.
    pub fn guard_refused(&self, violation: &BridgedDeviceViolation) {
        let unsafe_report = match violation {
            BridgedDeviceViolation::ReportUnsafe { reason, .. } => Some(match reason {
                UnsafeReport::TooLarge(_) => "too_large",
                UnsafeReport::Malformed(_) => "malformed",
                UnsafeReport::PositionAxis(_) => "position_axis",
            }),
            _ => None,
        };
        self.guard_violation_with(
            Some((guard_violation_token(violation), unsafe_report)),
            &violation.to_string(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Captured, DEVICE, subscriber, with_stalled_writer};
    use super::super::{UsbForwardLog, drain_one};
    use super::*;
    use arcen_usb_bridge::descriptor_fixtures::{
        COLOUR_PANEL_CONFIGURATION_DESCRIPTOR, COLOUR_PANEL_DEVICE_DESCRIPTOR,
        COLOUR_PANEL_REPORT_DESCRIPTOR, GAMEPAD, GAMEPAD_DEVICE_DESCRIPTOR,
        GIP_GAMEPAD_CONFIGURATION_DESCRIPTOR,
    };
    use arcen_usb_bridge::{InterfaceNumbering, classify_captured_device};

    fn claim(interface: u8, descriptor: &[u8]) -> InterfaceReportDescriptor {
        InterfaceReportDescriptor {
            interface,
            descriptor: descriptor.to_vec(),
        }
    }

    fn lines_at(level: tracing::Level, body: impl FnOnce()) -> Vec<String> {
        let captured = Captured::default();
        tracing::subscriber::with_default(subscriber(level, &captured), body);
        captured.lines()
    }

    #[test]
    fn each_classifier_outcome_is_one_level_2_record_with_its_tokens() {
        let refused = |refusal| DeviceAdmission::Refused(refusal);
        let lines = lines_at(tracing::Level::INFO, || {
            for admission in [
                refused(HidRefusal::Malformed {
                    interface: 2,
                    error: Some(HidDescriptorError::AmbiguousUsagePage { offset: 25 }),
                }),
                refused(HidRefusal::Malformed {
                    interface: 0,
                    error: Some(HidDescriptorError::UnpairedUsageRange { offset: 9 }),
                }),
                refused(HidRefusal::Configuration(HidViewError::SuperSpeed(0x0310))),
                DeviceAdmission::InputPath(InputPathKind::Keyboard),
            ] {
                classified_device(ForwardSide::Pier, DEVICE, &admission);
            }
            let xbox = classify_captured_device(
                GAMEPAD_DEVICE_DESCRIPTOR,
                GIP_GAMEPAD_CONFIGURATION_DESCRIPTOR,
                &[],
                InterfaceNumbering::Keep,
            );
            classified_device(ForwardSide::Deck, DEVICE, &xbox.admission);
            let panel = classify_captured_device(
                COLOUR_PANEL_DEVICE_DESCRIPTOR,
                COLOUR_PANEL_CONFIGURATION_DESCRIPTOR,
                &[claim(2, COLOUR_PANEL_REPORT_DESCRIPTOR)],
                InterfaceNumbering::Keep,
            );
            classified_device(ForwardSide::Deck, DEVICE, &panel.admission);
        });
        let has = |index: usize, text: &str| {
            assert!(lines[index].contains(text), "{} lacks {text}", lines[index]);
        };
        assert_eq!(lines.len(), 6, "{lines:#?}");
        has(
            0,
            "usb.forward.classified side=pier vid=056a pid=0374 outcome=refused",
        );
        has(
            0,
            "refusal=malformed iface=2 descriptor_error=ambiguous_usage_page reason=",
        );
        has(1, "descriptor_error=unpaired_usage_range");
        has(
            2,
            "refusal=configuration view_error=super_speed bcd_usb=0310",
        );
        has(3, "outcome=input_path kind=keyboard");
        has(4, "outcome=refused refusal=xbox_controller iface=");
        has(5, "outcome=admitted_hid classes=vendor");
    }

    #[test]
    fn offered_claims_are_decoded_only_when_level_2_is_on() {
        let decoded_at = |level| {
            let decoded = std::cell::Cell::new(false);
            let lines = lines_at(level, || {
                classified_claims(ForwardSide::Pier, DEVICE, 0, || {
                    decoded.set(true);
                    Ok::<_, String>(vec![claim(0, GAMEPAD)])
                });
            });
            (decoded.get(), lines)
        };
        let (decoded, lines) = decoded_at(tracing::Level::WARN);
        assert!(!decoded, "nothing is decoded below Level 2");
        assert!(lines.is_empty(), "{lines:#?}");
        let (decoded, lines) = decoded_at(tracing::Level::INFO);
        assert!(decoded);
        assert!(
            lines[0].contains("usb.forward.classified side=pier"),
            "{lines:#?}"
        );
    }

    #[test]
    fn a_view_names_what_it_keeps_and_hides_and_withheld_interfaces_are_level_2() {
        let panel = classify_captured_device(
            COLOUR_PANEL_DEVICE_DESCRIPTOR,
            COLOUR_PANEL_CONFIGURATION_DESCRIPTOR,
            &[claim(2, COLOUR_PANEL_REPORT_DESCRIPTOR)],
            InterfaceNumbering::Keep,
        );
        let view = panel.view.expect("the panel is admitted with a view");
        let lines = lines_at(tracing::Level::INFO, || {
            let (log, _receiver) = logged(|log| {
                log.view(&view);
                log.withheld(1, &PublishRefusal::HostPublishesNone);
            });
            drop(log);
        });
        assert!(
            lines[0].contains("usb.forward.hid_view side=deck route=iousbhost gen=- vid=056a")
                && lines[0].contains("kept=2 hidden=0:ff/03/00,1:fe/01/01 rewritten=1"),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].contains("usb.forward.withheld")
                && lines[1].contains("iface=1 refusal=host_publishes_none")
        );
    }

    /// A log whose Level 3 writer is never drained, kept alive with it.
    fn logged(
        body: impl FnOnce(&UsbForwardLog),
    ) -> (
        UsbForwardLog,
        std::sync::mpsc::Receiver<super::super::Queued>,
    ) {
        let mut kept = None;
        let receiver = with_stalled_writer(16, |queue| {
            let log = UsbForwardLog::with_queue(
                ForwardSide::Deck,
                ForwardRoute::IoUsbHost,
                DEVICE,
                queue,
            );
            body(&log);
            kept = Some(log);
        });
        (kept.expect("log"), receiver)
    }

    #[test]
    fn a_local_stall_is_level_3_only_and_costs_nothing_below() {
        let setup = SetupPacket {
            request_type: 0x21,
            request: 0x00,
            value: 1000,
            index: 1,
            length: 0,
        };
        let queued_at = |level| {
            let mut count = 0;
            let _ = lines_at(level, || {
                let (log, receiver) = logged(|log| {
                    log.stalled_locally(setup, HiddenTarget::Interface(1));
                });
                count = receiver.try_iter().count();
                drop(log);
            });
            count
        };
        assert_eq!(queued_at(tracing::Level::INFO), 0);
        assert_eq!(queued_at(tracing::Level::DEBUG), 1);
        let lines = lines_at(tracing::Level::DEBUG, || {
            let (log, receiver) = logged(|log| {
                log.stalled_locally(setup, HiddenTarget::Interface(1));
            });
            drop(log);
            while drain_one(&receiver) {}
        });
        assert!(
            lines.iter().any(|line| line.contains(
                "usb.forward.hidden_stall side=deck route=iousbhost gen=- vid=056a pid=0374 \
                 target=interface number=1 setup=2100e80301000000"
            )),
            "{lines:#?}"
        );
    }

    #[test]
    fn refusals_guard_violations_and_a_bad_config_carry_their_tokens() {
        let lines = lines_at(tracing::Level::INFO, || {
            forward_refused(
                ForwardSide::Pier,
                ForwardRoute::Vhci,
                DEVICE,
                &ForwardRefusal::Route {
                    interface: 0,
                    refusal: PublishRefusal::Pointer {
                        usage_page: 1,
                        usage: 2,
                    },
                },
            );
            let (log, _receiver) = logged(|log| {
                log.guard_refused(&BridgedDeviceViolation::ReportUnsafe {
                    interface: 0,
                    reason: UnsafeReport::Malformed(HidDescriptorError::Empty),
                });
            });
            drop(log);
        });
        assert!(lines[0].contains("refusal=route iface=0 publish_refusal=pointer"));
        assert!(lines[1].contains("violation=report_unsafe unsafe=malformed reason="));

        let mut written = None;
        let lines = lines_at(tracing::Level::WARN, || {
            written = hid_devices_config_refused(
                br#"{"usb":{"hid_devices":{"allow":["vendor"],"max_devices":99}}}"#,
            );
        });
        let written = written.expect("refused");
        assert!(
            written.starts_with("usb.forward.config_refused side=pier setting=usb.hid_devices")
        );
        assert!(written.contains("max_devices is 99"), "{written}");
        assert_eq!(lines.len(), 1);
        for fine in [
            &br#"{"usb":{"hid_devices":{"allow":["vendor"]}}}"#[..],
            br#"{"usb":{}}"#,
            br#"{"usb":{"hid_devices":null}}"#,
            b"not json",
        ] {
            assert_eq!(hid_devices_config_refused(fine), None);
        }
    }

    #[test]
    fn a_piers_attach_request_is_recorded_checked_and_a_repeat_refusal_named() {
        use super::super::pier_attach_request;
        use arcen_protocol::messages::{HELLO_USB_DEVICE, UsbHardDeviceMsg};
        use arcen_usb_bridge::device_lifecycle::PierDevices;
        let device = UsbHardDeviceMsg {
            vendor_id: 0x056A,
            product_id: 0x0374,
            bcd_device: 1,
            device_class: 0,
            speed: arcen_usb_bridge::UsbSpeed::Full,
            hid_report_descriptors: Vec::new(),
            serial_number: None,
        };
        // One other device holds the session: the hello's handle is taken.
        let mut devices = PierDevices::<()>::new(1);
        let mut results = Vec::new();
        let lines = lines_at(tracing::Level::INFO, || {
            results.push(pier_attach_request(&devices, 4, &device, "deck asked"));
            results.push(pier_attach_request(
                &devices,
                HELLO_USB_DEVICE,
                &device,
                "offered in the hello",
            ));
            devices.remember_refusal(0x056A, 0x0374);
            results.push(pier_attach_request(&devices, 5, &device, "deck asked"));
        });
        assert_eq!(results[0], Ok(()));
        assert_eq!(
            results[1],
            Err(format!(
                "device {HELLO_USB_DEVICE} is attached already on this connection"
            ))
        );
        let earlier = results[2].clone().expect_err("refused earlier");
        assert!(earlier.contains("056a:0374 was refused on this connection already"));
        let text = lines.join("\n");
        assert_eq!(
            text.matches("usb.forward.request side=pier action=attach")
                .count(),
            3
        );
        // Only the repeat of an earlier refusal is a refusal record here; a
        // handle in use is the caller's to answer.
        assert_eq!(text.matches("usb.forward.refused side=pier").count(), 1);
    }

    #[test]
    fn the_policy_session_and_lifecycle_decisions_are_level_2_records() {
        use super::super::{DeviceRequest, policy, request, session};
        use arcen_protocol::messages::UsbHardDeviceMsg;
        let device = UsbHardDeviceMsg {
            vendor_id: 0x054C,
            product_id: 0x0CE6,
            bcd_device: 1,
            device_class: 0,
            speed: arcen_usb_bridge::UsbSpeed::Full,
            hid_report_descriptors: Vec::new(),
            serial_number: Some("SECRET-SERIAL".to_owned()),
        };
        let lines = lines_at(tracing::Level::INFO, || {
            policy(true, false, None, 0, 16);
            session(
                ForwardSide::Pier,
                Some(DEVICE),
                Some(3),
                "joined_console",
                "forwarded",
                Ok(()),
            );
            session(
                ForwardSide::Pier,
                Some(DEVICE),
                None,
                "joined_console",
                "tablet_bridge",
                Err("its X server is not one Arcen starts"),
            );
            request(
                ForwardSide::Pier,
                DeviceRequest::Detach,
                3,
                Some(&device),
                ForwardSide::Deck,
                "given back",
            );
            let log =
                UsbForwardLog::new(ForwardSide::Pier, ForwardRoute::Vhci, DEVICE).with_handle(3);
            log.detached("given back");
        });
        assert!(
            lines[0].ends_with(
                "usb.forward.policy side=pier enabled=1 source=default allow=all deny=0 max=16"
            ),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].contains("handle=3")
                && lines[1].contains("seat=joined_console path=forwarded decision=admitted"),
            "{}",
            lines[1]
        );
        assert!(
            lines[2].contains("path=tablet_bridge decision=refused reason=\"its X server"),
            "{}",
            lines[2]
        );
        assert!(lines[3].contains("usb.forward.request side=pier action=detach handle=3 by=deck vid=054c pid=0ce6 serial=yes reason=\"given back\""), "{}", lines[3]);
        assert!(lines.iter().all(|line| !line.contains("SECRET")));
        assert!(
            lines[4].contains("usb.forward.detached side=pier route=vhci handle=3"),
            "{}",
            lines[4]
        );
        // Below Level 2 none of them is written.
        let quiet = lines_at(tracing::Level::WARN, || {
            policy(false, true, Some(2), 1, 4);
            request(
                ForwardSide::Deck,
                DeviceRequest::Attach,
                1,
                None,
                ForwardSide::Deck,
                "x",
            );
        });
        assert!(quiet.is_empty(), "{quiet:?}");
    }
}
