// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
use super::*;
use crate::{
    AdmittedHidClass, AttachmentGeneration, CaptureRefusal, DeviceAdmission, SyntheticDevice,
    SyntheticOp, TransferKind, UrbId, UrbStatus, UrbSubmission, UsbExporter,
    classify_claimed_device,
};
use std::num::{NonZeroU32, NonZeroU64};
use std::time::Duration;

fn generation() -> AttachmentGeneration {
    AttachmentGeneration::new(NonZeroU64::new(3).unwrap())
}

fn control(
    urb: u32,
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
) -> UrbSubmission {
    UrbSubmission {
        generation: generation(),
        urb_id: UrbId::new(NonZeroU32::new(urb).unwrap()),
        endpoint: EndpointAddress(0x80),
        transfer_kind: TransferKind::Control,
        timeout_ms: 500,
        declared_length: u32::from(length),
        setup: Some(SetupPacket {
            request_type,
            request,
            value,
            index,
            length,
        }),
    }
}

fn interrupt_in(urb: u32, endpoint: u8, length: u32) -> UrbSubmission {
    UrbSubmission {
        generation: generation(),
        urb_id: UrbId::new(NonZeroU32::new(urb).unwrap()),
        endpoint: EndpointAddress(endpoint),
        transfer_kind: TransferKind::Interrupt,
        timeout_ms: 0,
        declared_length: length,
        setup: None,
    }
}

fn next(exporter: &UsbExporter) -> (UrbStatus, Vec<u8>) {
    let completion = exporter
        .next_completion_within(Duration::from_secs(2))
        .unwrap()
        .expect("a completion");
    (completion.status, completion.data)
}

#[test]
fn the_emulated_gamepad_is_forwarded_as_a_game_controller_with_its_serial() {
    let (device, _handle) = SyntheticDevice::emulate(EmulatedHidDevice::gamepad()).unwrap();
    let exporter = UsbExporter::forwarded(Box::new(device)).expect("admitted");
    assert_eq!(
        exporter.forwarded_device().unwrap().classes(),
        [AdmittedHidClass::GameController]
    );
    assert!(exporter.profile().is_none());
    let facts = exporter.facts();
    assert_eq!(
        (facts.snapshot.id.vendor_id, facts.snapshot.id.product_id),
        (crate::ARCEN_LAB_VENDOR_ID, EMULATED_GAMEPAD_PRODUCT_ID)
    );
    assert_eq!(facts.report_descriptors.len(), 1);
    assert!(matches!(
        classify_claimed_device(facts.snapshot.device_class, &facts.report_descriptors),
        DeviceAdmission::AdmittedHid(_)
    ));
    // The serial number string is the device's own (index 3).
    exporter
        .submit(control(1, 0x80, 0x06, 0x0303, 0x0409, 255), &[])
        .unwrap();
    let (status, data) = next(&exporter);
    assert_eq!(status, UrbStatus::Success);
    let serial: String = char::decode_utf16(
        data[2..]
            .chunks(2)
            .map(|unit| u16::from_le_bytes([unit[0], unit[1]])),
    )
    .map(Result::unwrap)
    .collect();
    assert_eq!(serial, EMULATED_GAMEPAD_SERIAL);
}

#[test]
fn the_scripted_gamepad_reports_reach_the_host_in_order() {
    let (device, handle) = SyntheticDevice::emulate(EmulatedHidDevice::gamepad()).unwrap();
    let exporter = UsbExporter::forwarded(Box::new(device)).expect("admitted");
    let script = gamepad_scripted_sequence();
    assert!(script.len() > 10);
    assert!(
        script
            .iter()
            .any(|step| step.report[6] != GAMEPAD_HAT_NULL && step.phase.starts_with("hat"))
    );
    for (index, step) in script.iter().enumerate() {
        let urb = u32::try_from(index).unwrap() + 1;
        exporter.submit(interrupt_in(urb, 0x81, 8), &[]).unwrap();
        assert!(handle.deliver_when_polled(
            EMULATED_GAMEPAD_IN,
            step.report.clone(),
            Duration::from_secs(1)
        ));
        assert_eq!(next(&exporter), (UrbStatus::Success, step.report.clone()));
    }
    // An endpoint the device does not show is stalled before it reaches it.
    exporter.submit(interrupt_in(900, 0x82, 8), &[]).unwrap();
    assert_eq!(next(&exporter).0, UrbStatus::Stall);
}

#[test]
fn the_pad_with_dualsense_ids_is_a_game_controller_macos_publishes_and_its_reports_arrive() {
    let (device, handle) = SyntheticDevice::emulate(EmulatedHidDevice::dualsense_ids()).unwrap();
    let exporter = UsbExporter::forwarded(Box::new(device)).expect("admitted");
    assert_eq!(
        exporter.forwarded_device().unwrap().classes(),
        [AdmittedHidClass::GameController]
    );
    let facts = exporter.facts();
    assert_eq!(
        (facts.snapshot.id.vendor_id, facts.snapshot.id.product_id),
        (EMULATED_DUALSENSE_VENDOR_ID, EMULATED_DUALSENSE_PRODUCT_ID)
    );
    // The macOS Pier publishes it: a Gamepad collection with the lab
    // vendor page's data inside it, no Apple-assigned vendor collection.
    assert_eq!(
        crate::publishable(
            crate::HidPublishPolicy::GameAndVendorOnly,
            EMULATED_DUALSENSE_REPORT_DESCRIPTOR
        ),
        Ok(())
    );
    let script = dualsense_ids_scripted_sequence();
    assert_eq!(script.len(), gamepad_scripted_sequence().len());
    for (index, step) in script.iter().enumerate() {
        assert_eq!(step.report.len(), EMULATED_DUALSENSE_REPORT_LEN);
        assert_eq!(step.report[0], 1, "report id");
        assert_eq!(
            usize::from(u16::from_le_bytes([step.report[10], step.report[11]])),
            index,
            "sequence"
        );
        assert!(step.report[12..].iter().all(|byte| *byte == 0), "padding");
        let urb = u32::try_from(index).unwrap() + 1;
        exporter.submit(interrupt_in(urb, 0x81, 64), &[]).unwrap();
        assert!(handle.deliver_when_polled(
            EMULATED_DUALSENSE_IN,
            step.report.clone(),
            Duration::from_secs(1)
        ));
        assert_eq!(next(&exporter), (UrbStatus::Success, step.report.clone()));
    }
    // The game pad's own fields, where this descriptor puts them.
    for (pad, lab) in gamepad_scripted_sequence().iter().zip(&script) {
        assert_eq!(lab.report[1..3], pad.report[..2], "buttons");
        assert_eq!(lab.report[3], pad.report[6], "hat");
        assert_eq!(lab.report[4..6], pad.report[2..4], "x, y");
        assert_eq!(lab.report[6..8], [0x80, 0x80], "rx, ry");
        assert_eq!(lab.report[8..10], pad.report[4..6], "z, rz");
    }
}

#[test]
fn the_emulated_panel_shows_only_its_hid_interface() {
    let (device, handle) = SyntheticDevice::emulate(EmulatedHidDevice::resolve_panel()).unwrap();
    let exporter = UsbExporter::forwarded(Box::new(device)).expect("admitted");
    let view = exporter.view().expect("a view");
    assert_eq!(
        view.hidden_interfaces()
            .iter()
            .map(|raw| raw.number)
            .collect::<Vec<_>>(),
        [0, 1]
    );
    let facts = exporter.facts();
    assert_eq!(facts.snapshot.device_class, 0x00, "EF/02/01 rewritten");
    assert_eq!(
        facts
            .report_descriptors
            .iter()
            .map(|claim| claim.interface)
            .collect::<Vec<_>>(),
        [2]
    );
    assert_eq!(
        exporter.forwarded_device().unwrap().classes(),
        [AdmittedHidClass::Vendor]
    );
    // The configuration comes from the view: one interface, the HID one.
    exporter
        .submit(control(1, 0x80, 0x06, 0x0200, 0, 255), &[])
        .unwrap();
    let (status, configuration) = next(&exporter);
    assert_eq!(status, UrbStatus::Success);
    assert_eq!(configuration, view.configuration_descriptor());
    assert_eq!(configuration[4], 1);
    // A DFU detach addressed to the hidden interface 1 never reaches it.
    exporter
        .submit(control(2, 0x21, 0x00, 1000, 1, 0), &[])
        .unwrap();
    assert_eq!(next(&exporter).0, UrbStatus::Stall);
    // The HID interface's report descriptor does.
    exporter
        .submit(control(3, 0x81, 0x06, 0x2200, 2, 512), &[])
        .unwrap();
    assert_eq!(
        next(&exporter),
        (UrbStatus::Success, COLOUR_PANEL_REPORT_ITEMS.to_vec())
    );
    let reached: Vec<_> = handle
        .ops()
        .into_iter()
        .filter_map(|op| match op {
            SyntheticOp::Control(setup) => Some(setup.index),
            _ => None,
        })
        .collect();
    assert_eq!(reached, [2], "only the HID interface's request reached it");
    // Scripted input and an output report.
    let step = &panel_scripted_sequence()[1];
    exporter.submit(interrupt_in(4, 0x81, 64), &[]).unwrap();
    assert!(handle.deliver_when_polled(
        EMULATED_PANEL_IN,
        step.report.clone(),
        Duration::from_secs(1)
    ));
    assert_eq!(next(&exporter), (UrbStatus::Success, step.report.clone()));
    let out = UrbSubmission {
        endpoint: EMULATED_PANEL_OUT,
        ..interrupt_in(5, 0x01, 9)
    };
    exporter.submit(out, &[2, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
    assert_eq!(next(&exporter).0, UrbStatus::Success);
    assert_eq!(handle.inspect(EmulatedHidDevice::outputs), 1);
}

#[test]
fn the_tablet_route_and_the_forwarded_route_never_take_each_others_devices() {
    let (gamepad, handle) = SyntheticDevice::emulate(EmulatedHidDevice::gamepad()).unwrap();
    let (refusal, _) = UsbExporter::new(Box::new(gamepad)).expect_err("not a tablet");
    assert!(matches!(refusal, CaptureRefusal::NotPenTablet(_)));
    assert_eq!(handle.releases(), 1, "released at once");
    let (tablet, handle) = SyntheticDevice::capture().unwrap();
    let (refusal, _) = UsbExporter::forwarded(Box::new(tablet)).expect_err("no raw descriptors");
    assert!(
        matches!(refusal, CaptureRefusal::Inadmissible(_)),
        "{refusal}"
    );
    assert_eq!(handle.releases(), 1);
    // A tablet whose backend reads its raw descriptors is still a tablet:
    // the forwarded route refuses it as one, and releases it.
    let (tablet, handle) = SyntheticDevice::emulate(crate::GenericPenTablet::default()).unwrap();
    let (refusal, _) = UsbExporter::forwarded(Box::new(tablet)).expect_err("a tablet");
    assert!(
        matches!(
            &refusal,
            CaptureRefusal::NotForwardable(admission)
                if matches!(admission.as_ref(), DeviceAdmission::Tablet(_))
        ),
        "{refusal:?}"
    );
    assert_eq!(handle.releases(), 1);
    let (tablet, _handle) = SyntheticDevice::emulate(crate::GenericPenTablet::default()).unwrap();
    assert!(UsbExporter::new(Box::new(tablet)).is_ok());
}

#[test]
fn a_forwarded_device_whose_descriptors_name_another_device_is_refused() {
    let mut facts = EmulatedHidDevice::gamepad().captured_facts().unwrap();
    let raw = EmulatedHidDevice::gamepad().raw_descriptors();
    facts.snapshot.id.product_id ^= 1;
    let refusal = crate::verify_forwarded_device(&facts, raw.as_ref()).unwrap_err();
    assert!(
        refusal.to_string().contains("not the captured"),
        "{refusal}"
    );
}

#[test]
fn the_names_and_identities_round_trip() {
    for kind in EmulatedHidKind::ALL {
        assert_eq!(EmulatedHidKind::parse(kind.name()), Some(kind));
        assert_eq!(kind.device().kind(), kind);
        assert!(!kind.script().is_empty());
    }
    assert_eq!(EmulatedHidKind::parse("wacom-intuos5"), None);
    assert_eq!(EmulatedHidKind::ResolvePanel.identity().vendor_id, 0x1EDB);
    assert_eq!(
        EmulatedHidKind::DualSenseIds.identity().product_id,
        EMULATED_DUALSENSE_PRODUCT_ID
    );
}

#[test]
fn a_rearmed_device_waits_for_the_next_attachment_with_nothing_in_flight() {
    let (device, handle) = SyntheticDevice::emulate(EmulatedHidDevice::gamepad()).unwrap();
    let exporter = UsbExporter::forwarded(Box::new(device)).expect("admitted");
    exporter.submit(interrupt_in(1, 0x81, 8), &[]).unwrap();
    assert_eq!(handle.held(), 1);
    assert!(exporter.rearm(Duration::from_secs(1)));
    assert_eq!(handle.held(), 0, "the transfer in flight was cancelled");
    // Nothing of the first attachment is delivered afterwards.
    assert!(
        exporter
            .next_completion_within(Duration::from_millis(150))
            .unwrap()
            .is_none()
    );
    // The next connection's host names a new generation and reuses ids.
    let next = UrbSubmission {
        generation: AttachmentGeneration::new(NonZeroU64::new(9).unwrap()),
        ..interrupt_in(1, 0x81, 8)
    };
    exporter.submit(next, &[]).unwrap();
    handle.push_report(GamepadState::default().encode().to_vec());
    let completion = exporter
        .next_completion_within(Duration::from_secs(1))
        .unwrap()
        .unwrap();
    assert_eq!(completion.generation, next.generation);
    assert_eq!(completion.status, UrbStatus::Success);
    assert_eq!(handle.releases(), 0, "still captured");
}
