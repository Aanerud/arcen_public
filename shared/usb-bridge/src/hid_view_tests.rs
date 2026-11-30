// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use super::*;
use crate::descriptor_fixtures::{
    AUDIO_GAMEPAD_CONFIGURATION_DESCRIPTOR, COLOUR_PANEL_CONFIGURATION_DESCRIPTOR,
    COLOUR_PANEL_DEVICE_DESCRIPTOR, COLOUR_PANEL_REPORT_DESCRIPTOR, GAMEPAD,
    GAMEPAD_DEVICE_DESCRIPTOR,
};
use crate::validate_configuration_descriptor;
use std::collections::BTreeMap;

fn keep(numbers: &[u8]) -> BTreeSet<u8> {
    numbers.iter().copied().collect()
}

fn panel(numbering: InterfaceNumbering) -> HidView {
    HidView::build(
        COLOUR_PANEL_DEVICE_DESCRIPTOR,
        COLOUR_PANEL_CONFIGURATION_DESCRIPTOR,
        &keep(&[2]),
        numbering,
    )
    .unwrap()
}

const fn setup(request_type: u8, request: u8, value: u16, index: u16, length: u16) -> SetupPacket {
    SetupPacket {
        request_type,
        request,
        value,
        index,
        length,
    }
}

#[test]
fn the_panel_shows_only_its_hid_interface_with_its_own_number() {
    let view = panel(InterfaceNumbering::Keep);
    let configuration = view.configuration_descriptor();
    // Header, the HID interface (9), its HID descriptor (9), two endpoints (7 each).
    assert_eq!(configuration.len(), 9 + 9 + 9 + 7 + 7);
    assert_eq!(
        usize::from(u16::from_le_bytes([configuration[2], configuration[3]])),
        configuration.len()
    );
    assert_eq!(configuration[4], 1, "bNumInterfaces");
    assert_eq!(&configuration[9..18], &[9, 4, 2, 0, 2, 3, 0, 0, 0]);
    assert_eq!(
        &configuration[18..27],
        &COLOUR_PANEL_CONFIGURATION_DESCRIPTOR[63..72]
    );
    // No association and no DFU or vendor descriptor survives; the device
    // class that announced the association is gone.
    assert!(!configuration.windows(2).any(|pair| pair == [8, 0x0B]));
    assert_eq!(&view.device_descriptor()[4..7], &[0, 0, 0]);
    assert_eq!(
        &view.device_descriptor()[8..12],
        &COLOUR_PANEL_DEVICE_DESCRIPTOR[8..12]
    );
    assert_eq!(
        view.hidden_interfaces()
            .iter()
            .map(|raw| (raw.number, raw.class))
            .collect::<Vec<_>>(),
        [(0, 0xFF), (1, 0xFE)]
    );
    // The Pier's guard accepts the view for the claimed report descriptor.
    let authorized = BTreeMap::from([(2_u8, COLOUR_PANEL_REPORT_DESCRIPTOR.len())]);
    assert_eq!(
        validate_configuration_descriptor(configuration, 0x02, &authorized),
        Ok(())
    );
}

#[test]
fn renumbering_starts_at_zero_and_translates_requests() {
    let view = panel(InterfaceNumbering::Renumber);
    let configuration = view.configuration_descriptor();
    assert_eq!(configuration.len(), 41);
    assert_eq!(configuration[11], 0, "bInterfaceNumber");
    assert_eq!(view.host_interface(2), Some(0));
    assert_eq!(view.device_interface(0), Some(2));
    // HID GET_REPORT(Feature 1) to host interface 0 reaches device
    // interface 2; the high byte of wIndex is untouched.
    let get_report = setup(0xA1, 0x01, 0x0301, 0x0100, 8);
    assert_eq!(
        view.route_control(get_report),
        ViewRequest::Forward(SetupPacket {
            index: 0x0102,
            ..get_report
        })
    );
    let authorized = BTreeMap::from([(0_u8, COLOUR_PANEL_REPORT_DESCRIPTOR.len())]);
    assert_eq!(
        validate_configuration_descriptor(configuration, 0x02, &authorized),
        Ok(())
    );
    let claims = view
        .host_claims(&[InterfaceReportDescriptor {
            interface: 2,
            descriptor: COLOUR_PANEL_REPORT_DESCRIPTOR.to_vec(),
        }])
        .unwrap();
    assert_eq!(claims[0].interface, 0);
}

#[test]
fn hidden_interfaces_and_their_endpoints_are_stalled_locally() {
    let view = panel(InterfaceNumbering::Keep);
    // DFU_DETACH to interface 1, a vendor request to interface 0.
    for interface in [0_u16, 1] {
        assert_eq!(
            view.route_control(setup(0x21, 0x00, 1000, interface, 0)),
            ViewRequest::Stall(HiddenTarget::Interface(u8::try_from(interface).unwrap()))
        );
    }
    assert_eq!(
        view.route_control(setup(0x01, 0x0B, 1, 1, 0)),
        ViewRequest::Stall(HiddenTarget::Interface(1)),
        "SET_INTERFACE to a hidden interface"
    );
    // CLEAR_FEATURE(HALT) to an endpoint the view does not show.
    assert_eq!(
        view.route_control(setup(0x02, 0x01, 0, 0x82, 0)),
        ViewRequest::Stall(HiddenTarget::Endpoint(0x82))
    );
    assert!(matches!(
        view.route_control(setup(0x02, 0x01, 0, 0x81, 0)),
        ViewRequest::Forward(_)
    ));
    assert!(view.shows_endpoint(EndpointAddress(0x01)));
    assert!(!view.shows_endpoint(EndpointAddress(0x83)));
    assert!(view.shows_endpoint(EndpointAddress(0x80)));
    // Another configuration and the other-speed one would show the rest.
    assert_eq!(
        view.route_control(setup(0x80, 0x06, 0x0201, 0, 255)),
        ViewRequest::Stall(HiddenTarget::Configuration)
    );
    assert_eq!(
        view.route_control(setup(0x80, 0x06, 0x0700, 0, 255)),
        ViewRequest::Stall(HiddenTarget::Configuration)
    );
}

#[test]
fn descriptors_are_answered_from_the_view_truncated_to_the_request() {
    let view = panel(InterfaceNumbering::Keep);
    assert_eq!(
        view.route_control(setup(0x80, 0x06, 0x0200, 0, 9)),
        ViewRequest::Answer(view.configuration_descriptor()[..9].to_vec())
    );
    assert_eq!(
        view.route_control(setup(0x80, 0x06, 0x0200, 0, 255)),
        ViewRequest::Answer(view.configuration_descriptor().to_vec())
    );
    assert_eq!(
        view.route_control(setup(0x80, 0x06, 0x0100, 0, 64)),
        ViewRequest::Answer(view.device_descriptor().to_vec())
    );
    // Strings and SET_CONFIGURATION go to the device (or the exporter).
    assert!(matches!(
        view.route_control(setup(0x80, 0x06, 0x0302, 0x0409, 255)),
        ViewRequest::Forward(_)
    ));
    assert!(matches!(
        view.route_control(setup(0x00, 0x09, 1, 0, 0)),
        ViewRequest::Forward(_)
    ));
}

#[test]
fn audio_with_isochronous_endpoints_is_hidden_and_its_alternates_go_with_it() {
    let view = HidView::build(
        GAMEPAD_DEVICE_DESCRIPTOR,
        AUDIO_GAMEPAD_CONFIGURATION_DESCRIPTOR,
        &keep(&[2]),
        InterfaceNumbering::Renumber,
    )
    .unwrap();
    assert_eq!(view.configuration_descriptor().len(), 9 + 9 + 9 + 7);
    assert_eq!(
        view.hidden_interfaces()
            .iter()
            .map(|raw| (raw.number, raw.alternate_setting))
            .collect::<Vec<_>>(),
        [(0, 0), (1, 0), (1, 1)]
    );
    let authorized = BTreeMap::from([(0_u8, GAMEPAD.len())]);
    assert_eq!(
        validate_configuration_descriptor(view.configuration_descriptor(), 0x02, &authorized),
        Ok(())
    );
    // Keeping the audio interface would carry an isochronous endpoint.
    assert_eq!(
        HidView::build(
            GAMEPAD_DEVICE_DESCRIPTOR,
            AUDIO_GAMEPAD_CONFIGURATION_DESCRIPTOR,
            &keep(&[1, 2]),
            InterfaceNumbering::Keep,
        ),
        Err(HidViewError::Unparseable(
            DescriptorError::UnsupportedTransferType(1)
        ))
    );
}

#[test]
fn malformed_and_out_of_bounds_descriptors_are_refused() {
    let build = |device: &[u8], configuration: &[u8], keep_set: &[u8]| {
        HidView::build(
            device,
            configuration,
            &keep(keep_set),
            InterfaceNumbering::Keep,
        )
    };
    let config = COLOUR_PANEL_CONFIGURATION_DESCRIPTOR;
    let device = COLOUR_PANEL_DEVICE_DESCRIPTOR;
    assert_eq!(
        build(&device[..17], config, &[2]),
        Err(HidViewError::DeviceDescriptor)
    );
    let mut two_configurations = device.to_vec();
    two_configurations[17] = 2;
    assert_eq!(
        build(&two_configurations, config, &[2]),
        Err(HidViewError::ConfigurationCount(2))
    );
    // wTotalLength beyond the bytes read.
    assert_eq!(
        build(device, &config[..80], &[2]),
        Err(HidViewError::Malformed { offset: 2 })
    );
    // A descriptor whose length runs past wTotalLength.
    let mut overrun = config.to_vec();
    overrun[79] = 9;
    assert_eq!(
        build(device, &overrun, &[2]),
        Err(HidViewError::Malformed { offset: 79 })
    );
    let mut zero_length = config.to_vec();
    zero_length[17] = 0;
    assert_eq!(
        build(device, &zero_length, &[2]),
        Err(HidViewError::Malformed { offset: 17 })
    );
    assert_eq!(
        build(
            device,
            &vec![0_u8; MAX_CONFIGURATION_DESCRIPTOR_BYTES + 1],
            &[2]
        ),
        Err(HidViewError::TooLarge(
            MAX_CONFIGURATION_DESCRIPTOR_BYTES + 1
        ))
    );
    assert_eq!(
        build(device, config, &[]),
        Err(HidViewError::KeptInterfaces)
    );
    assert_eq!(
        build(device, config, &[3]),
        Err(HidViewError::KeptInterfaces)
    );
    // More interface descriptors than are ever read.
    let mut many = vec![9, 2, 0, 0, 1, 1, 0, 0x80, 50];
    for _ in 0..=MAX_RAW_INTERFACE_DESCRIPTORS {
        many.extend_from_slice(&[9, 4, 0, 0, 0, 0xFF, 0, 0, 0]);
    }
    let total = u16::try_from(many.len()).unwrap().to_le_bytes();
    many[2..4].copy_from_slice(&total);
    assert_eq!(
        build(device, &many, &[0]),
        Err(HidViewError::TooManyInterfaces)
    );
}

#[test]
fn claims_must_cover_exactly_the_kept_interfaces() {
    let view = panel(InterfaceNumbering::Keep);
    let claim = |interface| InterfaceReportDescriptor {
        interface,
        descriptor: COLOUR_PANEL_REPORT_DESCRIPTOR.to_vec(),
    };
    assert_eq!(view.host_claims(&[]), Err(HidViewError::Claims));
    assert_eq!(view.host_claims(&[claim(1)]), Err(HidViewError::Claims));
    assert_eq!(
        view.host_claims(&[claim(2), claim(2)]),
        Err(HidViewError::Claims)
    );
    assert_eq!(view.host_claims(&[claim(2)]).unwrap(), [claim(2)]);
}

#[test]
fn requests_to_the_device_reach_only_enumeration_when_anything_is_hidden() {
    let view = panel(InterfaceNumbering::Keep);
    assert!(view.rewrites_device());
    let stalled = |request_type: u8, request: u8, value: u16, index: u16| {
        matches!(
            view.route_control(setup(request_type, request, value, index, 64)),
            ViewRequest::Stall(HiddenTarget::Request { .. })
        )
    };
    // DFU_DETACH and DFU_DNLOAD as class requests to the device, with the
    // hidden DFU interface in wIndex, and DFU_UPLOAD.
    assert!(stalled(0x20, 0x00, 1000, 1), "DFU_DETACH, device recipient");
    assert!(stalled(0x20, 0x01, 0, 1), "DFU_DNLOAD, device recipient");
    assert!(stalled(0xA0, 0x02, 0, 1), "DFU_UPLOAD, device recipient");
    assert!(stalled(0xA0, 0x03, 0, 1), "DFU_GETSTATUS, device recipient");
    // Vendor requests to the device, both directions.
    assert!(stalled(0xC0, 0x01, 0, 0), "vendor IN");
    assert!(stalled(0x40, 0x01, 0, 0), "vendor OUT");
    assert!(
        stalled(0x40, 0x01, 0, 1),
        "vendor OUT naming the hidden interface"
    );
    // The Other recipient and the reserved ones.
    for recipient in [0x03_u8, 0x04, 0x1F] {
        assert!(stalled(0x80 | recipient, 0x06, 0x0100, 0), "{recipient:#x}");
        assert!(stalled(0x40 | recipient, 0x01, 0, 1), "{recipient:#x}");
    }
    // BOS, the vendor string and device features.
    assert!(stalled(0x80, 0x06, 0x0F00, 0), "BOS of a USB 2.0 device");
    assert!(stalled(0x80, 0x06, 0x03EE, 0), "MS OS string descriptor");
    assert!(stalled(0x00, 0x03, 1, 0), "SET_FEATURE(remote wakeup)");
    assert!(
        stalled(0x00, 0x09, 2, 0),
        "SET_CONFIGURATION of another configuration"
    );
    assert!(stalled(0x80, 0x00, 0, 1), "GET_STATUS with a wIndex");
    assert!(
        stalled(0x80, 0x06, 0x0300, 0x0409),
        "language list with a language"
    );
}

#[test]
fn the_panel_view_still_enumerates() {
    let view = panel(InterfaceNumbering::Keep);
    let forwarded = |request_type: u8, request: u8, value: u16, index: u16, length: u16| {
        matches!(
            view.route_control(setup(request_type, request, value, index, length)),
            ViewRequest::Forward(_)
        )
    };
    let answered = |value: u16, length: u16| {
        matches!(
            view.route_control(setup(0x80, 0x06, value, 0, length)),
            ViewRequest::Answer(_)
        )
    };
    assert!(
        answered(0x0100, 64) && answered(0x0100, 18),
        "device descriptor"
    );
    assert!(
        answered(0x0200, 9) && answered(0x0200, 255),
        "configuration"
    );
    assert!(forwarded(0x80, 0x06, 0x0300, 0, 255), "language list");
    for index in 1..=3 {
        assert!(
            forwarded(0x80, 0x06, 0x0300 | index, 0x0409, 255),
            "string {index}"
        );
    }
    assert!(forwarded(0x00, 0x09, 1, 0, 0), "SET_CONFIGURATION(1)");
    assert!(forwarded(0x80, 0x08, 0, 0, 1), "GET_CONFIGURATION");
    assert!(forwarded(0x80, 0x00, 0, 0, 2), "GET_STATUS");
    assert!(forwarded(0x21, 0x0A, 0, 2, 0), "HID SET_IDLE");
    assert!(
        forwarded(0x81, 0x06, 0x2200, 2, 297),
        "GET_DESCRIPTOR(Report)"
    );
    assert!(forwarded(0xA1, 0x01, 0x0301, 2, 8), "GET_REPORT(Feature 1)");
    assert!(forwarded(0x21, 0x09, 0x0303, 2, 3), "SET_REPORT(Feature 3)");
    assert!(
        forwarded(0x02, 0x01, 0, 0x81, 0),
        "CLEAR_FEATURE(HALT) on 0x81"
    );
}

#[test]
fn the_device_qualifier_of_a_rewritten_device_is_stalled_and_the_guard_accepts_that() {
    use crate::{BridgedDeviceGuard, UrbId, UsbDeviceId, validate_device_qualifier};
    let view = panel(InterfaceNumbering::Keep);
    let qualifier = setup(0x80, 0x06, 0x0600, 0, 10);
    assert_eq!(
        view.route_control(qualifier),
        ViewRequest::Stall(HiddenTarget::DeviceQualifier)
    );
    // Forwarded, the device's own qualifier carries the class the view hid.
    let device_qualifier = [10, 6, 0x00, 0x02, 0xEF, 0x02, 0x01, 0x40, 1, 0];
    assert!(validate_device_qualifier(&device_qualifier).is_err());
    // The stall reaches the guard as a failed completion, which passes.
    let identity = UsbDeviceId {
        vendor_id: 0x1EDB,
        product_id: 0xDA0F,
        bcd_device: 0x0100,
    };
    let mut guard = BridgedDeviceGuard::new(
        identity,
        vec![InterfaceReportDescriptor {
            interface: 2,
            descriptor: COLOUR_PANEL_REPORT_DESCRIPTOR.to_vec(),
        }],
    );
    let urb = UrbId::new(std::num::NonZeroU32::new(7).unwrap());
    guard.observe_submit(urb, Some(qualifier)).unwrap();
    assert_eq!(guard.check_completion(urb, false, &[]), Ok(()));
    // The device descriptor the view answers satisfies the guard.
    let ViewRequest::Answer(device) = view.route_control(setup(0x80, 0x06, 0x0100, 0, 18)) else {
        unreachable!()
    };
    assert_eq!(crate::validate_device_descriptor(&device, identity), Ok(()));
}

#[test]
fn a_view_that_hides_nothing_forwards_as_the_device_would() {
    let view = HidView::build(
        GAMEPAD_DEVICE_DESCRIPTOR,
        crate::descriptor_fixtures::GAMEPAD_CONFIGURATION_DESCRIPTOR,
        &keep(&[0]),
        InterfaceNumbering::Renumber,
    )
    .unwrap();
    assert!(!view.rewrites_device());
    for request in [
        setup(0xC0, 0x01, 0, 0, 64),
        setup(0x80, 0x06, 0x0600, 0, 10),
        setup(0x80, 0x06, 0x0F00, 0, 5),
        setup(0xA3, 0x00, 0, 1, 4),
    ] {
        assert_eq!(view.route_control(request), ViewRequest::Forward(request));
    }
}

fn panel_at(bcd_usb: u16) -> Result<HidView, HidViewError> {
    let mut device = COLOUR_PANEL_DEVICE_DESCRIPTOR.to_vec();
    device[2..4].copy_from_slice(&bcd_usb.to_le_bytes());
    HidView::build(
        &device,
        COLOUR_PANEL_CONFIGURATION_DESCRIPTOR,
        &keep(&[2]),
        InterfaceNumbering::Keep,
    )
}

#[test]
fn a_rewritten_usb_2_1_device_answers_a_minimal_bos_of_its_own() {
    use crate::{BridgedDeviceGuard, UrbId, UsbDeviceId};
    let bos = setup(0x80, 0x06, 0x0F00, 0, 5);
    for bcd_usb in [0x0201_u16, 0x0210] {
        let view = panel_at(bcd_usb).unwrap();
        assert_eq!(view.bcd_usb(), bcd_usb);
        // The header first, then the whole descriptor it announces.
        assert_eq!(
            view.route_control(bos),
            ViewRequest::Answer(MINIMAL_USB2_BOS[..5].to_vec())
        );
        let ViewRequest::Answer(whole) = view.route_control(setup(0x80, 0x06, 0x0F00, 0, 255))
        else {
            unreachable!()
        };
        assert_eq!(whole, MINIMAL_USB2_BOS);
        assert_eq!(
            usize::from(u16::from_le_bytes([whole[2], whole[3]])),
            whole.len()
        );
        assert_eq!(&whole[5..8], &[7, 0x10, 0x02], "USB 2.0 Extension");
        assert_eq!(&whole[8..], &[0, 0, 0, 0], "no LPM");
        // Never the device's own, and only BOS index 0.
        assert!(matches!(
            view.route_control(setup(0x80, 0x06, 0x0F01, 0, 255)),
            ViewRequest::Stall(_)
        ));
        // The guard does not judge BOS; the answer passes.
        let identity = UsbDeviceId {
            vendor_id: 0x1EDB,
            product_id: 0xDA0F,
            bcd_device: 0x0100,
        };
        let mut guard = BridgedDeviceGuard::new(
            identity,
            vec![InterfaceReportDescriptor {
                interface: 2,
                descriptor: COLOUR_PANEL_REPORT_DESCRIPTOR.to_vec(),
            }],
        );
        let urb = UrbId::new(std::num::NonZeroU32::new(3).unwrap());
        guard.observe_submit(urb, Some(bos)).unwrap();
        assert_eq!(
            guard.check_completion(urb, true, &MINIMAL_USB2_BOS[..5]),
            Ok(())
        );
        let ViewRequest::Answer(device) = view.route_control(setup(0x80, 0x06, 0x0100, 0, 18))
        else {
            unreachable!()
        };
        assert_eq!(crate::validate_device_descriptor(&device, identity), Ok(()));
    }
    // A USB 2.0 device has none, and stalls as such a device does.
    assert!(matches!(
        panel_at(0x0200).unwrap().route_control(bos),
        ViewRequest::Stall(HiddenTarget::Request { .. })
    ));
}

#[test]
fn a_rewritten_usb_3_device_is_refused_and_an_unmodified_one_is_not() {
    for bcd_usb in [0x0300_u16, 0x0320] {
        assert_eq!(panel_at(bcd_usb), Err(HidViewError::SuperSpeed(bcd_usb)));
    }
    let mut device = GAMEPAD_DEVICE_DESCRIPTOR.to_vec();
    device[2..4].copy_from_slice(&0x0320_u16.to_le_bytes());
    let view = HidView::build(
        &device,
        crate::descriptor_fixtures::GAMEPAD_CONFIGURATION_DESCRIPTOR,
        &keep(&[0]),
        InterfaceNumbering::Keep,
    )
    .unwrap();
    let bos = setup(0x80, 0x06, 0x0F00, 0, 255);
    assert_eq!(view.route_control(bos), ViewRequest::Forward(bos));
}

#[test]
fn a_rewritten_view_passes_only_hid_requests_to_interfaces_and_standard_ones_to_endpoints() {
    let view = panel(InterfaceNumbering::Keep);
    let request = |request_type: u8, request: u8, index: u16| {
        view.route_control(setup(request_type, request, 0, index, 8))
    };
    let refused = |request_type: u8, request: u8| {
        ViewRequest::Stall(HiddenTarget::Request {
            request_type,
            request,
        })
    };
    // Vendor and non-HID class requests to the kept interface.
    assert_eq!(request(0xC1, 0x01, 2), refused(0xC1, 0x01));
    assert_eq!(request(0x41, 0x01, 2), refused(0x41, 0x01));
    assert_eq!(
        request(0x21, 0x00, 2),
        refused(0x21, 0x00),
        "DFU_DETACH to the HID interface"
    );
    assert_eq!(request(0xA1, 0x05, 2), refused(0xA1, 0x05));
    // Class and vendor requests to an endpoint, EP0 included.
    for endpoint in [0x00_u16, 0x80, 0x81, 0x01] {
        assert_eq!(request(0x22, 0x01, endpoint), refused(0x22, 0x01));
        assert_eq!(request(0xC2, 0x01, endpoint), refused(0xC2, 0x01));
    }
    // Every HID class request and standard requests pass.
    for hid in [0x01_u8, 0x02, 0x03] {
        assert!(matches!(request(0xA1, hid, 2), ViewRequest::Forward(_)));
    }
    for hid in [0x09_u8, 0x0A, 0x0B] {
        assert!(matches!(request(0x21, hid, 2), ViewRequest::Forward(_)));
    }
    assert!(matches!(request(0x81, 0x00, 2), ViewRequest::Forward(_)));
    assert!(matches!(request(0x02, 0x01, 0x81), ViewRequest::Forward(_)));
    assert!(matches!(request(0x82, 0x00, 0x00), ViewRequest::Forward(_)));
    // A view that changes nothing passes them on, as the device would.
    let unmodified = HidView::build(
        GAMEPAD_DEVICE_DESCRIPTOR,
        crate::descriptor_fixtures::GAMEPAD_CONFIGURATION_DESCRIPTOR,
        &keep(&[0]),
        InterfaceNumbering::Keep,
    )
    .unwrap();
    for vendor in [setup(0xC1, 0x01, 0, 0, 8), setup(0x42, 0x01, 0, 0x81, 0)] {
        assert_eq!(
            unmodified.route_control(vendor),
            ViewRequest::Forward(vendor)
        );
    }
}

/// HID class requests pass only in their own direction, on every view: a
/// DFU `DNLOAD` (`0x21`/`0x01`) and the HID requests sent the wrong way
/// are stalled on a kept interface, rewritten view or not.
#[test]
fn hid_class_requests_pass_only_in_their_own_direction() {
    let unmodified = HidView::build(
        GAMEPAD_DEVICE_DESCRIPTOR,
        crate::descriptor_fixtures::GAMEPAD_CONFIGURATION_DESCRIPTOR,
        &keep(&[0]),
        InterfaceNumbering::Keep,
    )
    .unwrap();
    for (view, interface) in [(panel(InterfaceNumbering::Keep), 2_u16), (unmodified, 0)] {
        for (request_type, request) in [
            (0x21_u8, 0x01_u8),
            (0x21, 0x02),
            (0x21, 0x03),
            (0xA1, 0x09),
            (0xA1, 0x0A),
            (0xA1, 0x0B),
        ] {
            assert_eq!(
                view.route_control(setup(request_type, request, 0, interface, 8)),
                ViewRequest::Stall(HiddenTarget::Request {
                    request_type,
                    request
                }),
                "{request_type:#04x}/{request:#04x}"
            );
        }
        for (request_type, request) in [
            (0xA1_u8, 0x01_u8),
            (0xA1, 0x02),
            (0xA1, 0x03),
            (0x21, 0x09),
            (0x21, 0x0A),
            (0x21, 0x0B),
        ] {
            assert!(matches!(
                view.route_control(setup(request_type, request, 0, interface, 8)),
                ViewRequest::Forward(_)
            ));
        }
    }
}

/// The MS OS 1.0 string (`0xEE`) is stalled on every forwarded device, as
/// is any view that would show a firmware-update (DFU) interface.
#[test]
fn the_ms_os_string_and_a_dfu_interface_are_never_shown() {
    let unmodified = HidView::build(
        GAMEPAD_DEVICE_DESCRIPTOR,
        crate::descriptor_fixtures::GAMEPAD_CONFIGURATION_DESCRIPTOR,
        &keep(&[0]),
        InterfaceNumbering::Keep,
    )
    .unwrap();
    for view in [panel(InterfaceNumbering::Keep), unmodified] {
        assert_eq!(
            view.route_control(setup(0x80, 0x06, 0x03EE, 0, 18)),
            ViewRequest::Stall(HiddenTarget::Request {
                request_type: 0x80,
                request: 0x06
            })
        );
        assert!(matches!(
            view.route_control(setup(0x80, 0x06, 0x0302, 0x0409, 255)),
            ViewRequest::Forward(_)
        ));
    }
    // The panel's interface 1 is its DFU interface.
    assert_eq!(
        HidView::build(
            COLOUR_PANEL_DEVICE_DESCRIPTOR,
            COLOUR_PANEL_CONFIGURATION_DESCRIPTOR,
            &keep(&[1, 2]),
            InterfaceNumbering::Keep,
        )
        .unwrap_err(),
        HidViewError::KeptInterfaces
    );
}
