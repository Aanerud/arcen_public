// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use super::*;
use crate::descriptor_fixtures::{
    AUDIO_CONFIGURATION_DESCRIPTOR, AUDIO_GAMEPAD_CONFIGURATION_DESCRIPTOR, BOOT_KEYBOARD,
    COLOUR_PANEL_CONFIGURATION_DESCRIPTOR, COLOUR_PANEL_DEVICE_DESCRIPTOR,
    COLOUR_PANEL_REPORT_DESCRIPTOR, CONSUMER_CONTROL, GAMEPAD, GAMEPAD_CONFIGURATION_DESCRIPTOR,
    GAMEPAD_DEVICE_DESCRIPTOR, GENERIC_PEN_FIXTURES, GIP_GAMEPAD_CONFIGURATION_DESCRIPTOR,
    INTUOS5_STYLE_MOUSE_INTERFACE, INTUOS5_STYLE_PEN_INTERFACE,
    INTUOS5_STYLE_VENDOR_CONTROL_INTERFACE, MULTI_AXIS_CONTROLLER, PEN_WITH_EMPTY_PHYSICAL_EXTENT,
    PEN_WITHOUT_PHYSICAL_EXTENT, POINTER_WITH_EMPTY_LOGICAL_RANGE,
    STORAGE_CONFIGURATION_DESCRIPTOR, TOUCH_PAD_ONLY, VIDEO_CONFIGURATION_DESCRIPTOR,
};
use crate::{
    BridgedDeviceGuard, BridgedDeviceViolation, INTUOS5_MOUSE_REPORT_DESCRIPTOR,
    INTUOS5_PEN_REPORT_DESCRIPTOR, INTUOS5_TOUCH_REPORT_DESCRIPTOR,
    MAX_HID_REPORT_DESCRIPTOR_BYTES, SYNTHETIC_TABLET_REPORT_DESCRIPTOR, SetupPacket, UnsafeReport,
    UrbId, UsbDeviceId,
};

fn urb(id: u32) -> UrbId {
    UrbId::new(std::num::NonZeroU32::new(id).unwrap())
}

fn claim(interface: u8, descriptor: &[u8]) -> InterfaceReportDescriptor {
    InterfaceReportDescriptor {
        interface,
        descriptor: descriptor.to_vec(),
    }
}

fn claims(descriptors: &[&[u8]]) -> Vec<InterfaceReportDescriptor> {
    descriptors
        .iter()
        .zip(0_u8..)
        .map(|(descriptor, interface)| claim(interface, descriptor))
        .collect()
}

fn admitted(classes: &[AdmittedHidClass]) -> DeviceAdmission {
    DeviceAdmission::AdmittedHid(AdmittedHidDevice {
        classes: classes.to_vec(),
    })
}

fn policy(allow: &[&str], deny: &[&str], max_devices: Option<u64>) -> HidForwardPolicy {
    HidForwardPolicy::try_from(HidForwardPolicyFile {
        enabled: None,
        allow: Some(allow.iter().map(|entry| (*entry).to_owned()).collect()),
        deny: deny.iter().map(|entry| (*entry).to_owned()).collect(),
        max_devices,
    })
    .unwrap()
}

/// Every claim set the Native tablet tests decide, tablets and refusals.
fn tablet_cases() -> Vec<(u8, Vec<InterfaceReportDescriptor>)> {
    let mut combined = SYNTHETIC_TABLET_REPORT_DESCRIPTOR.to_vec();
    combined.extend_from_slice(BOOT_KEYBOARD);
    let mut with_gamepad = SYNTHETIC_TABLET_REPORT_DESCRIPTOR.to_vec();
    with_gamepad.extend_from_slice(GAMEPAD);
    let mut nested =
        SYNTHETIC_TABLET_REPORT_DESCRIPTOR[..SYNTHETIC_TABLET_REPORT_DESCRIPTOR.len() - 1].to_vec();
    nested.extend_from_slice(GAMEPAD);
    nested.push(0xC0);
    let mut cases: Vec<(u8, Vec<InterfaceReportDescriptor>)> = vec![
        (0x00, claims(&[SYNTHETIC_TABLET_REPORT_DESCRIPTOR])),
        (0x03, claims(&[SYNTHETIC_TABLET_REPORT_DESCRIPTOR])),
        (0xEF, claims(&[SYNTHETIC_TABLET_REPORT_DESCRIPTOR])),
        (0x00, Vec::new()),
        (
            0x00,
            claims(&[SYNTHETIC_TABLET_REPORT_DESCRIPTOR, BOOT_KEYBOARD]),
        ),
        (0x00, claims(&[&combined])),
        (0x00, claims(&[&with_gamepad])),
        (0x00, claims(&[&nested])),
        (0x00, claims(&[SYNTHETIC_TABLET_REPORT_DESCRIPTOR, GAMEPAD])),
        (
            0x00,
            claims(&[
                SYNTHETIC_TABLET_REPORT_DESCRIPTOR,
                INTUOS5_STYLE_MOUSE_INTERFACE,
            ]),
        ),
        (0x00, claims(&[BOOT_KEYBOARD])),
        (0x00, claims(&[BOOT_KEYBOARD, TOUCH_PAD_ONLY])),
        (
            0x00,
            claims(&[
                INTUOS5_STYLE_PEN_INTERFACE,
                INTUOS5_STYLE_VENDOR_CONTROL_INTERFACE,
                INTUOS5_STYLE_MOUSE_INTERFACE,
            ]),
        ),
        (0x00, claims(&[INTUOS5_STYLE_PEN_INTERFACE, GAMEPAD])),
        (0x00, claims(&[INTUOS5_STYLE_VENDOR_CONTROL_INTERFACE])),
        (
            0x00,
            claims(&[
                INTUOS5_PEN_REPORT_DESCRIPTOR,
                INTUOS5_TOUCH_REPORT_DESCRIPTOR,
                INTUOS5_MOUSE_REPORT_DESCRIPTOR,
            ]),
        ),
        (0x00, claims(&[PEN_WITHOUT_PHYSICAL_EXTENT])),
        (0x00, claims(&[GAMEPAD])),
        (0x00, claims(&[COLOUR_PANEL_REPORT_DESCRIPTOR])),
    ];
    for (_, descriptor) in GENERIC_PEN_FIXTURES {
        cases.push((0x00, claims(&[descriptor])));
        cases.push((0x00, claims(&[descriptor, BOOT_KEYBOARD])));
    }
    cases
}

#[test]
fn todays_tablet_decisions_are_unchanged() {
    for (device_class, case) in tablet_cases() {
        let today = authorize_hard_usb_tablet(device_class, &case);
        let now = classify_claimed_device(device_class, &case);
        match today {
            Ok(profile) => assert_eq!(now, DeviceAdmission::Tablet(Box::new(profile)), "{case:?}"),
            Err(_) => assert!(!matches!(now, DeviceAdmission::Tablet(_)), "{case:?}"),
        }
    }
}

#[test]
fn the_colour_panel_is_admitted_with_its_dfu_and_vendor_interfaces_hidden() {
    let captured = classify_captured_device(
        COLOUR_PANEL_DEVICE_DESCRIPTOR,
        COLOUR_PANEL_CONFIGURATION_DESCRIPTOR,
        &[claim(2, COLOUR_PANEL_REPORT_DESCRIPTOR)],
        InterfaceNumbering::Keep,
    );
    assert_eq!(captured.admission, admitted(&[AdmittedHidClass::Vendor]));
    let view = captured.view.unwrap();
    assert_eq!(
        view.hidden_interfaces()
            .iter()
            .map(|raw| (raw.number, raw.class, raw.subclass))
            .collect::<Vec<_>>(),
        [(0, 0xFF, 0x03), (1, 0xFE, 0x01)]
    );
    assert_eq!(
        captured.host_claims,
        [claim(2, COLOUR_PANEL_REPORT_DESCRIPTOR)]
    );
    // What the Pier receives classifies the same way, and an older Pier,
    // which only knows tablets, refuses it.
    assert_eq!(
        classify_claimed_device(view.device_class(), &captured.host_claims),
        captured.admission
    );
    assert!(authorize_hard_usb_tablet(view.device_class(), &captured.host_claims).is_err());
    assert!(authorize_hard_usb_tablet(0xEF, &captured.host_claims).is_err());
}

#[test]
fn a_game_pad_is_admitted_with_or_without_its_audio() {
    let pad = admitted(&[AdmittedHidClass::GameController]);
    assert_eq!(classify_claimed_device(0x00, &claims(&[GAMEPAD])), pad);
    let plain = classify_captured_device(
        GAMEPAD_DEVICE_DESCRIPTOR,
        GAMEPAD_CONFIGURATION_DESCRIPTOR,
        &claims(&[GAMEPAD]),
        InterfaceNumbering::Keep,
    );
    assert_eq!(plain.admission, pad);
    assert!(plain.view.unwrap().hidden_interfaces().is_empty());
    let with_audio = classify_captured_device(
        GAMEPAD_DEVICE_DESCRIPTOR,
        AUDIO_GAMEPAD_CONFIGURATION_DESCRIPTOR,
        &[claim(2, GAMEPAD)],
        InterfaceNumbering::Renumber,
    );
    assert_eq!(with_audio.admission, pad);
    assert_eq!(with_audio.host_claims, [claim(0, GAMEPAD)]);
    assert_eq!(with_audio.view.unwrap().hidden_interfaces().len(), 3);
}

#[test]
fn other_admitted_classes_are_named_for_the_policy() {
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[MULTI_AXIS_CONTROLLER])),
        admitted(&[AdmittedHidClass::MultiAxis])
    );
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[CONSUMER_CONTROL])),
        admitted(&[AdmittedHidClass::Consumer])
    );
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[GAMEPAD, COLOUR_PANEL_REPORT_DESCRIPTOR])),
        admitted(&[AdmittedHidClass::GameController, AdmittedHidClass::Vendor])
    );
}

#[test]
fn keyboards_mice_and_pens_stay_on_their_own_paths() {
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[BOOT_KEYBOARD])),
        DeviceAdmission::InputPath(InputPathKind::Keyboard)
    );
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[INTUOS5_STYLE_MOUSE_INTERFACE])),
        DeviceAdmission::InputPath(InputPathKind::Pointer)
    );
    // A pad that also enumerates a keyboard is the keyboard's.
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[GAMEPAD, BOOT_KEYBOARD])),
        DeviceAdmission::InputPath(InputPathKind::Keyboard)
    );
    // A pen that is not a Native tablet (it sits beside a pad) is still a pen.
    assert_eq!(
        classify_claimed_device(
            0x00,
            &claims(&[SYNTHETIC_TABLET_REPORT_DESCRIPTOR, GAMEPAD])
        ),
        DeviceAdmission::InputPath(InputPathKind::Pen)
    );
    // Keys and system controls hidden inside a vendor collection.
    let keys_in_vendor = [
        0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x75, 0x01,
        0x95, 0x08, 0x81, 0x02, 0xC0,
    ];
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[&keys_in_vendor])),
        DeviceAdmission::InputPath(InputPathKind::Keyboard)
    );
    let sleep_in_vendor = [
        0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x05, 0x01, 0x09, 0x82, 0x75, 0x01, 0x95, 0x01,
        0x81, 0x02, 0xC0,
    ];
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[&sleep_in_vendor])),
        DeviceAdmission::InputPath(InputPathKind::SystemControl)
    );
}

#[test]
fn digitizer_axes_a_host_may_divide_by_zero_on_are_refused_on_every_route() {
    let fault = |descriptor: &[u8]| position_axis_fault(0, descriptor, false).unwrap();
    assert_eq!(
        fault(PEN_WITH_EMPTY_PHYSICAL_EXTENT).map(|fault| (fault.axis, fault.defect)),
        Some((0x30, PositionAxisDefect::EmptyPhysicalExtent))
    );
    assert_eq!(
        fault(POINTER_WITH_EMPTY_LOGICAL_RANGE).map(|fault| fault.defect),
        Some(PositionAxisDefect::EmptyLogicalRange)
    );
    let unit_without_extent = [
        0x05, 0x01, 0x09, 0x01, 0xA1, 0x01, 0x65, 0x11, 0x09, 0x30, 0x09, 0x31, 0x26, 0xFF, 0x7F,
        0x75, 0x10, 0x95, 0x02, 0x81, 0x02, 0xC0,
    ];
    assert_eq!(
        fault(&unit_without_extent).map(|fault| fault.defect),
        Some(PositionAxisDefect::UnitWithoutExtent)
    );
    // A pen tablet that would divide by zero is refused, not bridged.
    assert!(authorize_hard_usb_tablet(0x00, &claims(&[PEN_WITH_EMPTY_PHYSICAL_EXTENT])).is_ok());
    assert!(matches!(
        classify_claimed_device(0x00, &claims(&[PEN_WITH_EMPTY_PHYSICAL_EXTENT])),
        DeviceAdmission::Refused(HidRefusal::PositionAxis(PositionAxisFault {
            usage_page: 0x0D,
            usage: 0x02,
            ..
        }))
    ));
    // Relative motion and game-pad axes are never divided by an extent.
    assert_eq!(fault(INTUOS5_STYLE_MOUSE_INTERFACE), None);
    assert_eq!(fault(GAMEPAD), None);
    for (label, descriptor) in GENERIC_PEN_FIXTURES {
        assert_eq!(fault(descriptor), None, "{label}");
    }
}

#[test]
fn a_digitizer_without_a_physical_extent_never_reaches_a_windows_host() {
    // Linux and macOS take an undeclared extent as the logical one (HID 1.11
    // §6.2.2.7), so the tablet keeps today's route there.
    let pen = claims(&[PEN_WITHOUT_PHYSICAL_EXTENT]);
    assert!(matches!(
        classify_claimed_device(0x00, &pen),
        DeviceAdmission::Tablet(_)
    ));
    assert_eq!(
        position_axis_fault(0, PEN_WITHOUT_PHYSICAL_EXTENT, true)
            .unwrap()
            .map(|fault| fault.defect),
        Some(PositionAxisDefect::UndeclaredPhysicalExtent)
    );
    // The Windows forwarding route presents no digitizer or pointer at all.
    assert_eq!(
        publishable(HidPublishPolicy::NoPointers, PEN_WITHOUT_PHYSICAL_EXTENT),
        Err(PublishRefusal::Pointer {
            usage_page: 0x0D,
            usage: 0x02
        })
    );
    assert_eq!(
        publishable(HidPublishPolicy::NoPointers, INTUOS5_STYLE_MOUSE_INTERFACE),
        Err(PublishRefusal::Pointer {
            usage_page: 0x01,
            usage: 0x02
        })
    );
    assert_eq!(publishable(HidPublishPolicy::NoPointers, GAMEPAD), Ok(()));
    assert_eq!(
        publishable(HidPublishPolicy::NoPointers, COLOUR_PANEL_REPORT_DESCRIPTOR),
        Ok(())
    );
    // A pad that smuggles a nested pointer application is refused there too.
    let mut pad_with_pointer = GAMEPAD[..GAMEPAD.len() - 1].to_vec();
    pad_with_pointer.extend_from_slice(INTUOS5_STYLE_MOUSE_INTERFACE);
    pad_with_pointer.push(0xC0);
    assert!(matches!(
        publishable(HidPublishPolicy::NoPointers, &pad_with_pointer),
        Err(PublishRefusal::Pointer { .. })
    ));
    // And tablets never take a forwarding route.
    let tablet = classify_claimed_device(0x00, &pen);
    let request = ForwardRequest {
        vendor_id: 0xFFFF,
        product_id: 0xA2CE,
        admission: &tablet,
        claims: &pen,
        deck_forwards: true,
        policy: &policy(&["vendor"], &[], None),
        route: ForwardRoute::WindowsUsbip,
        attached: 0,
    };
    assert_eq!(
        admit_forwarded_device(&request),
        Err(ForwardRefusal::Tablet)
    );
}

#[test]
fn the_guard_rechecks_every_report_descriptor_read() {
    let identity = UsbDeviceId {
        vendor_id: 0xFFFF,
        product_id: 0xA2CE,
        bcd_device: 0x0100,
    };
    let read = |interface: u8, length: u16| SetupPacket {
        request_type: 0x81,
        request: 0x06,
        value: 0x2200,
        index: u16::from(interface),
        length,
    };
    let unsafe_claims = claims(&[
        SYNTHETIC_TABLET_REPORT_DESCRIPTOR,
        POINTER_WITH_EMPTY_LOGICAL_RANGE,
    ]);
    let mut guard = BridgedDeviceGuard::new(identity, unsafe_claims.clone());
    for (id, interface) in [(1_u32, 0_u8), (2, 1), (3, 1)] {
        let descriptor = &unsafe_claims[usize::from(interface)].descriptor;
        guard
            .observe_submit(urb(id), Some(read(interface, 255)))
            .unwrap();
        let result = guard.check_completion(urb(id), true, descriptor);
        if interface == 0 {
            assert_eq!(result, Ok(()));
        } else {
            assert!(matches!(
                result,
                Err(BridgedDeviceViolation::ReportUnsafe {
                    interface: 1,
                    reason: UnsafeReport::PositionAxis(_)
                })
            ));
        }
    }
    // An oversized claim is refused when it is served, whatever admitted it.
    let oversized = vec![0_u8; MAX_HID_REPORT_DESCRIPTOR_BYTES + 1];
    let mut guard = BridgedDeviceGuard::new(identity, vec![claim(0, &oversized)]);
    guard
        .observe_submit(urb(9), Some(read(0, u16::MAX)))
        .unwrap();
    assert_eq!(
        guard.check_completion(urb(9), true, &oversized),
        Err(BridgedDeviceViolation::ReportUnsafe {
            interface: 0,
            reason: UnsafeReport::TooLarge(MAX_HID_REPORT_DESCRIPTOR_BYTES + 1)
        })
    );
}

#[test]
fn storage_audio_video_and_xbox_pads_are_refused() {
    let refused = |configuration: &[u8], claims: &[InterfaceReportDescriptor]| {
        classify_captured_device(
            GAMEPAD_DEVICE_DESCRIPTOR,
            configuration,
            claims,
            InterfaceNumbering::Keep,
        )
        .admission
    };
    assert!(matches!(
        refused(STORAGE_CONFIGURATION_DESCRIPTOR, &[]),
        DeviceAdmission::Refused(HidRefusal::Interface(RawInterface { class: 0x08, .. }))
    ));
    assert_eq!(
        refused(AUDIO_CONFIGURATION_DESCRIPTOR, &[]),
        DeviceAdmission::Refused(HidRefusal::NoHidInterface)
    );
    // A camera's HID button does not carry the camera with it.
    assert!(matches!(
        refused(
            VIDEO_CONFIGURATION_DESCRIPTOR,
            &[claim(2, CONSUMER_CONTROL)]
        ),
        DeviceAdmission::Refused(HidRefusal::Interface(RawInterface { class: 0x0E, .. }))
    ));
    assert_eq!(
        refused(GIP_GAMEPAD_CONFIGURATION_DESCRIPTOR, &[]),
        DeviceAdmission::Refused(HidRefusal::XboxController { interface: 0 })
    );
    // Device-level classes, on the Deck and on the Pier.
    let mut storage_device = GAMEPAD_DEVICE_DESCRIPTOR.to_vec();
    storage_device[4] = 0x08;
    assert_eq!(
        classify_captured_device(
            &storage_device,
            GAMEPAD_CONFIGURATION_DESCRIPTOR,
            &claims(&[GAMEPAD]),
            InterfaceNumbering::Keep,
        )
        .admission,
        DeviceAdmission::Refused(HidRefusal::DeviceClass(0x08))
    );
    for class in [0x01_u8, 0x08, 0x0E, 0xEF, 0xFF] {
        assert_eq!(
            classify_claimed_device(class, &claims(&[GAMEPAD])),
            DeviceAdmission::Refused(HidRefusal::DeviceClass(class))
        );
    }
}

#[test]
fn touch_power_and_unknown_collections_are_refused() {
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[TOUCH_PAD_ONLY])),
        DeviceAdmission::Refused(HidRefusal::Digitizer {
            interface: 0,
            usage: 0x05
        })
    );
    let ups = [
        0x05, 0x84, 0x09, 0x04, 0xA1, 0x01, 0x09, 0x30, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02, 0xC0,
    ];
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[&ups])),
        DeviceAdmission::Refused(HidRefusal::PowerDevice {
            interface: 0,
            usage_page: 0x84
        })
    );
    // A security key's page (0xF1D0) is not vendor-defined.
    let security_key = [
        0x06, 0xD0, 0xF1, 0x09, 0x01, 0xA1, 0x01, 0x09, 0x20, 0x75, 0x08, 0x95, 0x40, 0x81, 0x02,
        0xC0,
    ];
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[&security_key])),
        DeviceAdmission::Refused(HidRefusal::Unrecognised {
            interface: 0,
            usage_page: 0xF1D0,
            usage: 0x01
        })
    );
    // Items but no collection.
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[&[0x05, 0x01]])),
        DeviceAdmission::Refused(HidRefusal::NoCollection { interface: 0 })
    );
}

#[test]
fn malformed_and_oversized_descriptors_are_refused() {
    assert!(matches!(
        classify_claimed_device(0x00, &[claim(3, &GAMEPAD[..GAMEPAD.len() - 1])]),
        DeviceAdmission::Refused(HidRefusal::Malformed {
            interface: 3,
            error: Some(HidDescriptorError::UnterminatedCollection)
        })
    ));
    assert!(matches!(
        classify_claimed_device(0x00, &[claim(1, &[0x26, 0xFF])]),
        DeviceAdmission::Refused(HidRefusal::Malformed { interface: 1, .. })
    ));
    let oversized = vec![0_u8; MAX_HID_REPORT_DESCRIPTOR_BYTES + 1];
    assert_eq!(
        classify_claimed_device(0x00, &[claim(0, &oversized)]),
        DeviceAdmission::Refused(HidRefusal::Bounds(HardUsbTabletDenial::DescriptorTooLarge(
            0
        )))
    );
    assert_eq!(
        classify_claimed_device(0x00, &[]),
        DeviceAdmission::Refused(HidRefusal::Bounds(HardUsbTabletDenial::NoDescriptors))
    );
    assert_eq!(
        classify_claimed_device(0x00, &[claim(0, GAMEPAD), claim(0, GAMEPAD)]),
        DeviceAdmission::Refused(HidRefusal::Bounds(HardUsbTabletDenial::DuplicateInterface(
            0
        )))
    );
    let captured = |device: &[u8], configuration: &[u8], claims: &[InterfaceReportDescriptor]| {
        classify_captured_device(device, configuration, claims, InterfaceNumbering::Keep).admission
    };
    assert_eq!(
        captured(
            &GAMEPAD_DEVICE_DESCRIPTOR[..12],
            GAMEPAD_CONFIGURATION_DESCRIPTOR,
            &[]
        ),
        DeviceAdmission::Refused(HidRefusal::Configuration(HidViewError::DeviceDescriptor))
    );
    assert!(matches!(
        captured(
            GAMEPAD_DEVICE_DESCRIPTOR,
            &GAMEPAD_CONFIGURATION_DESCRIPTOR[..20],
            &[]
        ),
        DeviceAdmission::Refused(HidRefusal::Configuration(HidViewError::Malformed { .. }))
    ));
    // Claims that do not match the HID interfaces the device has.
    assert_eq!(
        captured(
            COLOUR_PANEL_DEVICE_DESCRIPTOR,
            COLOUR_PANEL_CONFIGURATION_DESCRIPTOR,
            &[claim(1, COLOUR_PANEL_REPORT_DESCRIPTOR)]
        ),
        DeviceAdmission::Refused(HidRefusal::Configuration(HidViewError::Claims))
    );
}

#[test]
fn policy_entries_parse_and_bad_ones_are_named() {
    let parsed = policy(
        &["1EDB:DA0F", "054c:*", "game_controller"],
        &["vendor"],
        Some(2),
    );
    assert_eq!(
        parsed.allow().unwrap(),
        [
            HidForwardRule::Device {
                vendor_id: 0x1EDB,
                product_id: Some(0xDA0F)
            },
            HidForwardRule::Device {
                vendor_id: 0x054C,
                product_id: None
            },
            HidForwardRule::Class(AdmittedHidClass::GameController),
        ]
    );
    assert_eq!(
        parsed.deny(),
        [HidForwardRule::Class(AdmittedHidClass::Vendor)]
    );
    assert_eq!(parsed.max_devices(), 2);
    assert_eq!(
        policy(&["vendor"], &[], None).max_devices(),
        MAX_HID_FORWARD_DEVICES
    );
    let error = |allow: &[&str], deny: &[&str], max_devices: Option<u64>| {
        HidForwardPolicy::try_from(HidForwardPolicyFile {
            enabled: None,
            allow: Some(allow.iter().map(|entry| (*entry).to_owned()).collect()),
            deny: deny.iter().map(|entry| (*entry).to_owned()).collect(),
            max_devices,
        })
        .unwrap_err()
    };
    assert_eq!(error(&[], &[], None), HidForwardPolicyError::EmptyAllow);
    for entry in [
        "keyboard",
        "1edb",
        "1edb:",
        "1edb:da0",
        "*:da0f",
        "1edb:da0f0",
        "g",
    ] {
        assert_eq!(
            error(&[entry], &[], None),
            HidForwardPolicyError::Entry {
                list: "allow",
                entry: entry.to_owned()
            },
            "{entry}"
        );
    }
    assert!(matches!(
        error(&["vendor"], &["mouse"], None),
        HidForwardPolicyError::Entry { list: "deny", .. }
    ));
    assert_eq!(
        error(&["vendor"], &[], Some(0)),
        HidForwardPolicyError::MaxDevices(0)
    );
    assert_eq!(
        error(
            &["vendor"],
            &[],
            Some(u64::from(MAX_HID_FORWARD_DEVICES) + 1)
        ),
        HidForwardPolicyError::MaxDevices(u64::from(MAX_HID_FORWARD_DEVICES) + 1)
    );
    let many = vec!["vendor"; MAX_HID_FORWARD_RULES + 1];
    assert_eq!(
        error(&many, &[], None),
        HidForwardPolicyError::TooManyRules("allow")
    );
}

#[test]
fn a_pier_forwards_only_what_its_administrator_allows() {
    let panel = admitted(&[AdmittedHidClass::Vendor]);
    let panel_claims = [claim(2, COLOUR_PANEL_REPORT_DESCRIPTOR)];
    let allow_panel = policy(&["1edb:da0f"], &[], None);
    let request = |policy: &HidForwardPolicy, deck_forwards: bool, attached: usize| {
        admit_forwarded_device(&ForwardRequest {
            vendor_id: 0x1EDB,
            product_id: 0xDA0F,
            admission: &panel,
            claims: &panel_claims,
            deck_forwards,
            policy,
            route: ForwardRoute::LinuxVhci,
            attached,
        })
    };
    assert_eq!(request(&allow_panel, true, 0), Ok(()));
    assert_eq!(
        request(&allow_panel, false, 0),
        Err(ForwardRefusal::DeckWithoutForwarding)
    );
    assert_eq!(
        request(&policy(&["1edb:da0f"], &[], Some(1)), true, 1),
        Err(ForwardRefusal::TooManyDevices { max: 1 })
    );
    assert_eq!(
        request(&policy(&["game_controller"], &[], None), true, 0),
        Err(ForwardRefusal::NotAllowed)
    );
    assert_eq!(request(&policy(&["vendor"], &[], None), true, 0), Ok(()));
    assert_eq!(
        request(&policy(&["1edb:*"], &["1edb:da0f"], None), true, 0),
        Err(ForwardRefusal::Denied(HidForwardRule::Device {
            vendor_id: 0x1EDB,
            product_id: Some(0xDA0F)
        }))
    );
    // A device with two classes needs both allowed, or its id.
    let two = admitted(&[AdmittedHidClass::GameController, AdmittedHidClass::Vendor]);
    let pad_only = policy(&["game_controller"], &[], None);
    assert_eq!(
        pad_only.decide(0x054C, 0x0CE6, two.forwardable().unwrap()),
        Err(ForwardRefusal::NotAllowed)
    );
    assert_eq!(
        policy(&["game_controller", "vendor"], &[], None).decide(
            0x054C,
            0x0CE6,
            two.forwardable().unwrap()
        ),
        Ok(())
    );
    // Keyboards and refused devices cannot be allowed by any entry.
    let everything = policy(
        &[
            "game_controller",
            "multi_axis",
            "consumer",
            "vendor",
            "1edb:*",
        ],
        &[],
        Some(8),
    );
    for admission in [
        DeviceAdmission::InputPath(InputPathKind::Keyboard),
        DeviceAdmission::Refused(HidRefusal::NoHidInterface),
    ] {
        assert!(
            admit_forwarded_device(&ForwardRequest {
                vendor_id: 0x1EDB,
                product_id: 0xDA0F,
                admission: &admission,
                claims: &panel_claims,
                deck_forwards: true,
                policy: &everything,
                route: ForwardRoute::LinuxVhci,
                attached: 0,
            })
            .is_err()
        );
    }
}

#[test]
fn the_windows_route_refuses_any_pointer_interface_of_an_admitted_device() {
    let pad = admitted(&[AdmittedHidClass::GameController]);
    let allow = policy(&["game_controller"], &[], None);
    let route = |claims: &[InterfaceReportDescriptor], route| {
        admit_forwarded_device(&ForwardRequest {
            vendor_id: 0xFFFF,
            product_id: 0xA2D0,
            admission: &pad,
            claims,
            deck_forwards: true,
            policy: &allow,
            route,
            attached: 0,
        })
    };
    assert_eq!(
        route(&claims(&[GAMEPAD]), ForwardRoute::WindowsUsbip),
        Ok(())
    );
    // A claim set the classifier would never admit still meets the route's
    // own rule.
    assert!(matches!(
        route(
            &claims(&[GAMEPAD, INTUOS5_STYLE_MOUSE_INTERFACE]),
            ForwardRoute::WindowsUsbip
        ),
        Err(ForwardRefusal::Route {
            interface: 1,
            refusal: PublishRefusal::Pointer { .. }
        })
    ));
    assert_eq!(
        ForwardRoute::LinuxVhci.publish_policy(),
        HidPublishPolicy::AllAuthorized
    );
}

/// Each descriptor twice: the usage declared under the page it means, and
/// the same bytes with the Usage Page moved between the usage and its Main
/// item, which Windows and Linux read with the later page.
fn usage_page_orderings() -> [(&'static str, Vec<u8>, Vec<u8>); 3] {
    // A pen whose collection usage is named under the vendor page.
    let pen_tail = &PEN_WITHOUT_PHYSICAL_EXTENT[6..];
    let mut pen_hidden = vec![0x06, 0x00, 0xFF, 0x09, 0x02, 0x05, 0x0D, 0xA1, 0x01];
    pen_hidden.extend_from_slice(pen_tail);
    let mut pen_plain = vec![0x05, 0x0D, 0x09, 0x02, 0xA1, 0x01];
    pen_plain.extend_from_slice(pen_tail);
    // A keyboard whose collection usage and keys are named under a vendor
    // page.
    let keyboard_hidden = vec![
        0x06, 0x00, 0xFF, 0x09, 0x06, 0x05, 0x01, 0xA1, 0x01, // vendor Usage(06), then GD
        0x06, 0x00, 0xFF, 0x19, 0xE0, 0x29, 0xE7, 0x05, 0x07, // vendor range, then keys
        0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0xC0,
    ];
    let keyboard_plain = vec![
        0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00, 0x25,
        0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0xC0,
    ];
    // A pen whose absolute X and Y, without a physical extent, are named
    // under the vendor page.
    let axes_hidden = vec![
        0x05, 0x0D, 0x09, 0x02, 0xA1, 0x01, 0x09, 0x20, 0xA1, 0x00, // Pen, Stylus
        0x09, 0x42, 0x09, 0x32, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x02, 0x81, 0x02, //
        0x95, 0x06, 0x81, 0x03, // padding
        0x06, 0x00, 0xFF, 0x09, 0x30, 0x09, 0x31, 0x05, 0x01, // vendor X, Y, then GD
        0x26, 0xFF, 0x7F, 0x75, 0x10, 0x95, 0x02, 0x81, 0x02, 0xC0, 0xC0,
    ];
    let axes_plain = PEN_WITHOUT_PHYSICAL_EXTENT.to_vec();
    [
        ("pen", pen_hidden, pen_plain),
        ("keyboard", keyboard_hidden, keyboard_plain),
        ("axes", axes_hidden, axes_plain),
    ]
}

#[test]
fn a_usage_page_between_a_usage_and_its_main_item_is_refused_everywhere() {
    let identity = UsbDeviceId {
        vendor_id: 0xFFFF,
        product_id: 0xA2CE,
        bcd_device: 0x0100,
    };
    for (label, hidden, plain) in usage_page_orderings() {
        // The classifier, the Windows route and the guard refuse the
        // reordered bytes.
        assert!(
            matches!(
                classify_claimed_device(0x00, &[claim(0, &hidden)]),
                DeviceAdmission::Refused(HidRefusal::Malformed {
                    error: Some(HidDescriptorError::AmbiguousUsagePage { .. }),
                    ..
                })
            ),
            "{label}"
        );
        assert_eq!(
            publishable(HidPublishPolicy::NoPointers, &hidden),
            Err(PublishRefusal::Malformed),
            "{label}"
        );
        assert_eq!(
            publishable(HidPublishPolicy::PenAndVendorOnly, &hidden),
            Err(PublishRefusal::Malformed),
            "{label}"
        );
        let mut guard = BridgedDeviceGuard::new(identity, vec![claim(0, &hidden)]);
        guard
            .observe_submit(
                urb(1),
                Some(SetupPacket {
                    request_type: 0x81,
                    request: 0x06,
                    value: 0x2200,
                    index: 0,
                    length: 512,
                }),
            )
            .unwrap();
        assert!(
            matches!(
                guard.check_completion(urb(1), true, &hidden),
                Err(BridgedDeviceViolation::ReportUnsafe {
                    reason: UnsafeReport::Malformed(HidDescriptorError::AmbiguousUsagePage { .. }),
                    ..
                })
            ),
            "{label}"
        );
        // Declared plainly, each is what it says: a pen or a keyboard, never
        // forwarded and never presented to a Windows host.
        let admission = classify_claimed_device(0x00, &[claim(0, &plain)]);
        assert!(
            matches!(
                admission,
                DeviceAdmission::Tablet(_) | DeviceAdmission::InputPath(_)
            ),
            "{label}: {admission:?}"
        );
        if label != "keyboard" {
            assert!(
                matches!(
                    publishable(HidPublishPolicy::NoPointers, &plain),
                    Err(PublishRefusal::Pointer { .. })
                ),
                "{label}"
            );
        }
    }
}

#[test]
fn every_tablet_fixture_names_its_usages_under_the_page_it_means() {
    let mut fixtures: Vec<(&str, &[u8])> = vec![
        ("synthetic", SYNTHETIC_TABLET_REPORT_DESCRIPTOR),
        ("intuos5 pen", INTUOS5_PEN_REPORT_DESCRIPTOR),
        ("intuos5 touch", INTUOS5_TOUCH_REPORT_DESCRIPTOR),
        ("intuos5 mouse", INTUOS5_MOUSE_REPORT_DESCRIPTOR),
        ("intuos5-style pen", INTUOS5_STYLE_PEN_INTERFACE),
        (
            "intuos5-style vendor",
            INTUOS5_STYLE_VENDOR_CONTROL_INTERFACE,
        ),
        ("intuos5-style mouse", INTUOS5_STYLE_MOUSE_INTERFACE),
        ("boot keyboard", BOOT_KEYBOARD),
        ("touch pad", TOUCH_PAD_ONLY),
        ("gamepad", GAMEPAD),
    ];
    fixtures.extend(GENERIC_PEN_FIXTURES.iter().copied());
    for (label, descriptor) in fixtures {
        assert!(
            crate::parse_report_descriptor(descriptor).is_ok(),
            "{label}"
        );
    }
}

#[test]
fn pointer_and_keyboard_contents_of_any_collection_stay_on_their_paths() {
    // A vendor application carrying a physical Pointer with buttons and
    // relative X/Y: Linux makes a mouse of it.
    let nested_pointer = [
        0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, // vendor application
        0x05, 0x01, 0x09, 0x01, 0xA1, 0x00, // Pointer, Physical
        0x05, 0x09, 0x19, 0x01, 0x29, 0x03, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x03, 0x81,
        0x02, 0x95, 0x05, 0x81, 0x03, // buttons
        0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x02, 0x81,
        0x06, // relative X, Y
        0xC0, 0xC0,
    ];
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[&nested_pointer])),
        DeviceAdmission::InputPath(InputPathKind::Pointer)
    );
    assert_eq!(
        publishable(HidPublishPolicy::NoPointers, &nested_pointer),
        Err(PublishRefusal::Pointer {
            usage_page: 0xFF00,
            usage: 0x01
        })
    );
    // A physical Keyboard of buttons inside a vendor application.
    let nested_keyboard = [
        0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x05, 0x01, 0x09, 0x06, 0xA1, 0x02, 0x05, 0x09,
        0x19, 0x01, 0x29, 0x08, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0xC0,
        0xC0,
    ];
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[&nested_keyboard])),
        DeviceAdmission::InputPath(InputPathKind::Keyboard)
    );
    // A relative wheel in a vendor application, no pointer named.
    let vendor_wheel = [
        0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x05, 0x01, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7F,
        0x75, 0x08, 0x95, 0x01, 0x81, 0x06, 0xC0,
    ];
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[&vendor_wheel])),
        DeviceAdmission::InputPath(InputPathKind::Pointer)
    );
    // A 3D mouse: relative axes in physical collections of a multi-axis
    // controller, one of them a Pointer, still admitted.
    let three_d_mouse = [
        0x05, 0x01, 0x09, 0x08, 0xA1, 0x01, // Multi-axis Controller
        0xA1, 0x00, 0x85, 0x01, 0x16, 0xA2, 0xFE, 0x26, 0x5E, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09,
        0x32, 0x75, 0x10, 0x95, 0x03, 0x81, 0x06, 0xC0, // translation, relative
        0x09, 0x01, 0xA1, 0x00, 0x85, 0x02, 0x09, 0x33, 0x09, 0x34, 0x09, 0x35, 0x75, 0x10, 0x95,
        0x03, 0x81, 0x06, 0xC0, // rotation in a Pointer, relative
        0xA1, 0x02, 0x85, 0x03, 0x05, 0x09, 0x19, 0x01, 0x29, 0x02, 0x15, 0x00, 0x25, 0x01, 0x75,
        0x01, 0x95, 0x02, 0x81, 0x02, 0x95, 0x0E, 0x81, 0x03, 0xC0, // buttons
        0xC0,
    ];
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[&three_d_mouse])),
        admitted(&[AdmittedHidClass::MultiAxis])
    );
    assert_eq!(
        publishable(HidPublishPolicy::NoPointers, &three_d_mouse),
        Ok(())
    );
    // A joystick in the HID specification's own shape: X and Y in a
    // physical Pointer collection.
    let joystick = [
        0x05, 0x01, 0x09, 0x04, 0xA1, 0x01, 0x09, 0x01, 0xA1, 0x00, 0x09, 0x30, 0x09, 0x31, 0x15,
        0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x02, 0x81, 0x02, 0xC0, 0x05, 0x09, 0x19, 0x01, 0x29,
        0x04, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x04, 0x81, 0x02, 0x95, 0x04, 0x81, 0x03,
        0xC0,
    ];
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[&joystick])),
        admitted(&[AdmittedHidClass::GameController])
    );
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[GAMEPAD])),
        admitted(&[AdmittedHidClass::GameController])
    );
    assert_eq!(
        classify_claimed_device(0x00, &claims(&[MULTI_AXIS_CONTROLLER])),
        admitted(&[AdmittedHidClass::MultiAxis])
    );
}

#[test]
fn a_composite_usb_3_device_is_refused_with_its_reason() {
    let mut device = COLOUR_PANEL_DEVICE_DESCRIPTOR.to_vec();
    device[2..4].copy_from_slice(&0x0310_u16.to_le_bytes());
    let classified = |device: &[u8]| {
        classify_captured_device(
            device,
            COLOUR_PANEL_CONFIGURATION_DESCRIPTOR,
            &[claim(2, COLOUR_PANEL_REPORT_DESCRIPTOR)],
            InterfaceNumbering::Keep,
        )
        .admission
    };
    let refused = classified(&device);
    assert_eq!(
        refused,
        DeviceAdmission::Refused(HidRefusal::Configuration(HidViewError::SuperSpeed(0x0310)))
    );
    let DeviceAdmission::Refused(reason) = refused else {
        unreachable!()
    };
    assert!(reason.to_string().contains("USB 3.1"), "{reason}");
    device[2..4].copy_from_slice(&0x0210_u16.to_le_bytes());
    assert_eq!(classified(&device), admitted(&[AdmittedHidClass::Vendor]));
    // A USB 3 composite that is a keyboard is named as one.
    device[2..4].copy_from_slice(&0x0310_u16.to_le_bytes());
    assert_eq!(
        classify_captured_device(
            &device,
            COLOUR_PANEL_CONFIGURATION_DESCRIPTOR,
            &[claim(2, BOOT_KEYBOARD)],
            InterfaceNumbering::Keep,
        )
        .admission,
        DeviceAdmission::InputPath(InputPathKind::Keyboard)
    );
}

/// Usage ranges that Linux expands to usages the descriptor never wrote.
fn unpaired_ranges() -> Vec<(&'static str, Vec<u8>, HidDescriptorError)> {
    let vendor = |items: &[u8]| {
        let mut descriptor = vec![0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01];
        descriptor.extend_from_slice(items);
        descriptor.extend_from_slice(&[0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02]);
        descriptor.push(0xC0);
        descriptor
    };
    let unpaired = |offset| HidDescriptorError::UnpairedUsageRange { offset };
    vec![
        // Keyboard keys 0x04..0xFF from a Minimum on the Keyboard page and
        // a Maximum on the Consumer page: Linux keeps the Minimum's page.
        (
            "keys across pages",
            vec![
                0x05, 0x0C, 0x09, 0x01, 0xA1, 0x01, 0x1B, 0x04, 0x00, 0x07, 0x00, 0x2B, 0xFF, 0x00,
                0x0C, 0x00, 0x15, 0x00, 0x26, 0xFF, 0x00, 0x75, 0x08, 0x95, 0x06, 0x81, 0x00, 0xC0,
            ],
            HidDescriptorError::AmbiguousUsagePage { offset: 25 },
        ),
        // Relative X and Y from a Generic Desktop Minimum and a vendor
        // Maximum.
        (
            "motion across pages",
            vec![
                0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x1B, 0x30, 0x00, 0x01, 0x00, 0x2B, 0x31,
                0x00, 0x00, 0xFF, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x02, 0x81, 0x06, 0xC0,
            ],
            HidDescriptorError::AmbiguousUsagePage { offset: 25 },
        ),
        // A Maximum alone: Linux expands Generic Desktop 0x00..=0x90, power,
        // sleep and the menu arrows included.
        (
            "maximum alone",
            vendor(&[0x05, 0x01, 0x29, 0x90]),
            unpaired(9),
        ),
        ("minimum alone", vendor(&[0x19, 0x01]), unpaired(17)),
        (
            "two minimums",
            vendor(&[0x19, 0x01, 0x19, 0x02, 0x29, 0x03]),
            unpaired(9),
        ),
        (
            "two maximums",
            vendor(&[0x19, 0x01, 0x29, 0x03, 0x29, 0x05]),
            unpaired(11),
        ),
        ("reversed", vendor(&[0x19, 0x05, 0x29, 0x01]), unpaired(19)),
        // A four-byte Generic Desktop Minimum 0x30 and a short Maximum 0x38
        // in a game pad: Linux counts from the raw 32-bit values and
        // expands GD 0x0030..=0x302F, power, sleep and the arrows included.
        (
            "four-byte minimum, short maximum",
            vec![
                0x05, 0x01, 0x09, 0x05, 0xA1, 0x01, 0x05, 0x01, 0x1B, 0x30, 0x00, 0x01, 0x00, 0x29,
                0x38, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x09, 0x81, 0x02, 0xC0,
            ],
            unpaired(23),
        ),
        // A short Button Minimum 0xFFF0 and a four-byte Maximum 0x0009_FFF8:
        // Linux expands four-byte values onto page 0 and Generic Desktop.
        (
            "short minimum, four-byte maximum",
            vec![
                0x05, 0x01, 0x09, 0x05, 0xA1, 0x01, 0x05, 0x09, 0x1A, 0xF0, 0xFF, 0x2B, 0xF8, 0xFF,
                0x09, 0x00, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x09, 0x81, 0x02, 0xC0,
            ],
            unpaired(24),
        ),
    ]
}

#[test]
fn usage_ranges_that_hosts_expand_differently_are_refused_everywhere() {
    let identity = UsbDeviceId {
        vendor_id: 0xFFFF,
        product_id: 0xA2CE,
        bcd_device: 0x0100,
    };
    for (label, descriptor, error) in unpaired_ranges() {
        assert_eq!(
            crate::parse_report_descriptor(&descriptor),
            Err(error),
            "{label}"
        );
        assert_eq!(
            classify_claimed_device(0x00, &[claim(0, &descriptor)]),
            DeviceAdmission::Refused(HidRefusal::Malformed {
                interface: 0,
                error: Some(error)
            }),
            "{label}"
        );
        assert_eq!(
            publishable(HidPublishPolicy::NoPointers, &descriptor),
            Err(PublishRefusal::Malformed),
            "{label}"
        );
        let mut guard = BridgedDeviceGuard::new(identity, vec![claim(0, &descriptor)]);
        guard
            .observe_submit(
                urb(1),
                Some(SetupPacket {
                    request_type: 0x81,
                    request: 0x06,
                    value: 0x2200,
                    index: 0,
                    length: 512,
                }),
            )
            .unwrap();
        assert_eq!(
            guard.check_completion(urb(1), true, &descriptor),
            Err(BridgedDeviceViolation::ReportUnsafe {
                interface: 0,
                reason: UnsafeReport::Malformed(error)
            }),
            "{label}"
        );
    }
    // Bounds of one width, on one page, in order, still pair: both short,
    // and both four-byte.
    for buttons in [
        &[0x05, 0x09, 0x19, 0x01, 0x29, 0x10][..],
        &[0x1B, 0x01, 0x00, 0x09, 0x00, 0x2B, 0x10, 0x00, 0x09, 0x00][..],
    ] {
        let mut pad = vec![0x05, 0x01, 0x09, 0x05, 0xA1, 0x01];
        pad.extend_from_slice(buttons);
        pad.extend_from_slice(&[
            0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x10, 0x81, 0x02, 0xC0,
        ]);
        assert_eq!(
            classify_claimed_device(0x00, &claims(&[&pad])),
            admitted(&[AdmittedHidClass::GameController]),
            "{buttons:02x?}"
        );
        assert_eq!(publishable(HidPublishPolicy::NoPointers, &pad), Ok(()));
        assert!(!crate::bridge_seat::declares_keyboard(&pad));
    }
    // The Linux X11 seat guard refuses the same ranges.
    for (label, descriptor, _) in unpaired_ranges() {
        if label.contains("four-byte") || label == "reversed" {
            assert!(
                crate::bridge_seat::declares_keyboard(&descriptor),
                "{label}"
            );
        }
    }
}

#[test]
fn an_absent_policy_forwards_every_admitted_device_and_enabled_false_turns_it_off() {
    let panel = admitted(&[AdmittedHidClass::Vendor]);
    let panel_claims = [claim(2, COLOUR_PANEL_REPORT_DESCRIPTOR)];
    let request = |policy: &HidForwardPolicy, attached: usize| {
        admit_forwarded_device(&ForwardRequest {
            vendor_id: 0x1EDB,
            product_id: 0xDA0F,
            admission: &panel,
            claims: &panel_claims,
            deck_forwards: true,
            policy,
            route: ForwardRoute::LinuxVhci,
            attached,
        })
    };
    let absent = HidForwardPolicy::resolve(None);
    assert_eq!(absent, HidForwardPolicy::default());
    assert!(absent.enabled());
    assert_eq!(absent.allow(), None);
    assert_eq!(absent.max_devices(), MAX_HID_FORWARD_DEVICES);
    // No one-device limit: every device up to the resource bound.
    for attached in 0..usize::from(MAX_HID_FORWARD_DEVICES) {
        assert_eq!(request(&absent, attached), Ok(()), "{attached}");
    }
    assert_eq!(
        request(&absent, usize::from(MAX_HID_FORWARD_DEVICES)),
        Err(ForwardRefusal::TooManyDevices {
            max: MAX_HID_FORWARD_DEVICES
        })
    );
    let file = |enabled: Option<bool>, allow: Option<&[&str]>, deny: &[&str]| {
        HidForwardPolicy::try_from(HidForwardPolicyFile {
            enabled,
            allow: allow.map(|entries| entries.iter().map(|entry| (*entry).to_owned()).collect()),
            deny: deny.iter().map(|entry| (*entry).to_owned()).collect(),
            max_devices: None,
        })
    };
    let off = file(Some(false), None, &[]).unwrap();
    assert!(!off.enabled());
    assert_eq!(request(&off, 0), Err(ForwardRefusal::Disabled));
    // A deny list alone keeps every other admitted device.
    let deny_panel = file(None, None, &["1edb:da0f"]).unwrap();
    assert!(matches!(
        request(&deny_panel, 0),
        Err(ForwardRefusal::Denied(_))
    ));
    let deny_pads = file(None, None, &["game_controller"]).unwrap();
    assert_eq!(request(&deny_pads, 0), Ok(()));
    // An earlier file with an allow list keeps restricting.
    let pads_only = file(None, Some(&["game_controller"]), &[]).unwrap();
    assert_eq!(request(&pads_only, 0), Err(ForwardRefusal::NotAllowed));
    let empty = file(None, Some(&[]), &[]).unwrap_err();
    assert_eq!(empty, HidForwardPolicyError::EmptyAllow);
    assert!(empty.to_string().contains("enabled to false"), "{empty}");
    // Input-path devices and tablets stay off this path whatever it says.
    for admission in [
        DeviceAdmission::InputPath(InputPathKind::Keyboard),
        DeviceAdmission::InputPath(InputPathKind::Pointer),
    ] {
        assert!(matches!(
            admit_forwarded_device(&ForwardRequest {
                vendor_id: 0x1EDB,
                product_id: 0xDA0F,
                admission: &admission,
                claims: &panel_claims,
                deck_forwards: true,
                policy: &absent,
                route: ForwardRoute::LinuxVhci,
                attached: 0,
            }),
            Err(ForwardRefusal::InputPath(_))
        ));
    }
}

#[test]
fn a_policy_written_back_reads_as_the_same_policy() {
    for policy in [
        HidForwardPolicy::default(),
        policy(&["game_controller", "1edb:da0f"], &["054c:*"], Some(3)),
        HidForwardPolicy::try_from(HidForwardPolicyFile {
            enabled: Some(false),
            allow: None,
            deny: vec!["vendor".to_owned()],
            max_devices: None,
        })
        .unwrap(),
    ] {
        let written = HidForwardPolicyFile::from(policy.clone());
        assert_eq!(HidForwardPolicy::try_from(written).unwrap(), policy);
    }
}
