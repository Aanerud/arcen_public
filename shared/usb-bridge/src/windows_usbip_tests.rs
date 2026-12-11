// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use super::*;

fn facts(version: Option<&str>) -> UsbipWin2Facts {
    UsbipWin2Facts {
        client_present: true,
        client_version: version.map(str::to_owned),
        client_signed: true,
        controller_installed: true,
    }
}

#[test]
fn only_a_complete_signed_install_of_a_qualified_release_is_offered() {
    assert_eq!(
        facts(Some("0.9.8.1")).qualify(),
        Ok(UsbipWin2Version([0, 9, 8, 1]))
    );
    assert_eq!(
        facts(Some("v.0.9.9")).qualify(),
        Ok(UsbipWin2Version([0, 9, 9, 0]))
    );
    assert_eq!(
        facts(Some("0.9.8.0")).qualify(),
        Err(UsbipWin2Unavailable::Unqualified(UsbipWin2Version([
            0, 9, 8, 0
        ])))
    );
    assert_eq!(
        facts(Some("garbled")).qualify(),
        Err(UsbipWin2Unavailable::VersionUnreadable)
    );
    assert_eq!(
        UsbipWin2Facts::default().qualify(),
        Err(UsbipWin2Unavailable::NotInstalled)
    );
    let mut unsigned = facts(Some("0.9.8.1"));
    unsigned.client_signed = false;
    assert_eq!(unsigned.qualify(), Err(UsbipWin2Unavailable::Unsigned));
    let mut no_driver = facts(Some("0.9.8.1"));
    no_driver.controller_installed = false;
    assert_eq!(
        no_driver.qualify(),
        Err(UsbipWin2Unavailable::ControllerMissing)
    );
    assert!(
        UsbipWin2Unavailable::NotInstalled
            .to_string()
            .contains("not installed")
    );
    assert_eq!(UsbipWin2Version::parse("1.2.3.4.5"), None);
}

#[test]
fn the_command_lines_attach_once_to_loopback_and_stop_reconnects() {
    let busid = UsbipBusId::new("41-7").unwrap();
    assert_eq!(
        attach_args(49_746, &busid),
        [
            "--tcp-port",
            "49746",
            "attach",
            "-r",
            "127.0.0.1",
            "-b",
            "41-7",
            "--once",
            "--terse"
        ]
    );
    assert_eq!(
        stop_reattach_args(49_746, &busid),
        [
            "--tcp-port",
            "49746",
            "attach",
            "-r",
            "127.0.0.1",
            "-b",
            "41-7",
            "-x"
        ]
    );
    assert_eq!(detach_args(3), ["detach", "-p", "3"]);
    assert_eq!(port_list_args(), ["port"]);
    assert_eq!(parse_attached_port("1\r\n"), Some(1));
    assert_eq!(parse_attached_port("\r\n12\r\n"), Some(12));
    assert_eq!(parse_attached_port("usbip: error: refused"), None);
    assert_eq!(parse_attached_port("0"), None);
}

/// `usbip port` as usbip-win2 0.9.8.1 prints it (one loopback import and
/// one from another server).
const PORT_LIST: &str = "Imported USB devices\r\n\
====================\r\n\
Port 01: device in use at Full Speed(12Mbps)\r\n\
         unknown vendor : unknown product (ffff:a2d0)\r\n\
           -> usbip://127.0.0.1:49746/41-7\r\n\
           -> remote bus/dev: 001/002\r\n\
           -> serial: \r\n\
           -> mode: zero-copy\r\n\
Port 02: device in use at High Speed(480Mbps)\r\n\
         unknown vendor : unknown product (1234:5678)\r\n\
           -> usbip://203.0.113.7:3240/1-1\r\n\
           -> remote bus/dev: 001/003\r\n";

#[test]
fn usbip_port_names_each_import_and_its_server() {
    let ports = parse_imported_ports(PORT_LIST);
    assert_eq!(
        ports,
        [
            ImportedPort {
                port: 1,
                host: "127.0.0.1".to_owned(),
                tcp_port: 49_746,
                busid: "41-7".to_owned(),
            },
            ImportedPort {
                port: 2,
                host: "203.0.113.7".to_owned(),
                tcp_port: 3_240,
                busid: "1-1".to_owned(),
            },
        ]
    );
    let busid = UsbipBusId::new("41-7").unwrap();
    assert_eq!(port_of(&ports, 49_746, &busid), Some(1));
    assert_eq!(port_of(&ports, 49_747, &busid), None);
    assert_eq!(
        loopback_imports(&ports)
            .map(|imported| imported.port)
            .collect::<Vec<_>>(),
        [1]
    );
    assert!(parse_imported_ports("Imported USB devices\r\n====\r\n").is_empty());
}

#[test]
fn only_the_system_process_on_loopback_may_import() {
    assert_eq!(admit_peer(true, Some(SYSTEM_PROCESS_ID)), Ok(()));
    assert_eq!(
        admit_peer(true, Some(8200)),
        Err(PeerRefusal::NotSystem(Some(8200)))
    );
    assert_eq!(admit_peer(true, None), Err(PeerRefusal::NotSystem(None)));
    assert_eq!(
        admit_peer(false, Some(SYSTEM_PROCESS_ID)),
        Err(PeerRefusal::NotLoopback)
    );
}

fn usb_device() -> PnpNode {
    PnpNode {
        instance_id: r"USB\VID_FFFF&PID_A2D0\ARCEN0001".to_owned(),
        class: Some("HIDClass".to_owned()),
        service: Some("HidUsb".to_owned()),
        inf: Some("input.inf".to_owned()),
        hardware_ids: vec![r"USB\VID_FFFF&PID_A2D0&REV_0100".to_owned()],
        started: true,
        ..PnpNode::default()
    }
}

fn collection(usage: &str) -> PnpNode {
    PnpNode {
        instance_id: r"HID\VID_FFFF&PID_A2D0\3&2FB3189F&0&0000".to_owned(),
        class: Some("HIDClass".to_owned()),
        service: None,
        inf: Some("input.inf".to_owned()),
        hardware_ids: vec![
            r"HID\VID_FFFF&PID_A2D0".to_owned(),
            format!("HID_DEVICE_UP:{usage}"),
            "HID_DEVICE".to_owned(),
        ],
        started: true,
        ..PnpNode::default()
    }
}

#[test]
fn a_game_controller_on_windows_own_drivers_proves() {
    let nodes = [usb_device(), collection("0001_U:0005")];
    assert_eq!(prove_nodes(&nodes, 1), NodeVerdict::Proved);
    // A vendor collection and a multi-axis controller too.
    let nodes = [
        usb_device(),
        collection("FF00_U:0001"),
        collection("0001_U:0008"),
    ];
    assert_eq!(prove_nodes(&nodes, 2), NodeVerdict::Proved);
    // A composite parent with its HID interface.
    let mut parent = usb_device();
    parent.class = Some("USB".to_owned());
    parent.service = Some("usbccgp".to_owned());
    parent.inf = Some("usb.inf".to_owned());
    let mut interface = usb_device();
    interface.instance_id = r"USB\VID_1EDB&PID_DA0F&MI_02\7&1&0002".to_owned();
    let nodes = [parent, interface, collection("FF00_U:0001")];
    assert_eq!(prove_nodes(&nodes, 1), NodeVerdict::Proved);
}

#[test]
fn a_device_still_enumerating_is_pending() {
    assert!(matches!(prove_nodes(&[], 1), NodeVerdict::Pending(_)));
    let mut bare = usb_device();
    bare.service = None;
    bare.inf = None;
    assert!(matches!(prove_nodes(&[bare], 1), NodeVerdict::Pending(_)));
    // Its driver is on, its collection not listed yet.
    assert!(matches!(
        prove_nodes(&[usb_device()], 1),
        NodeVerdict::Pending(_)
    ));
    // One of two collections.
    assert!(matches!(
        prove_nodes(&[usb_device(), collection("0001_U:0005")], 2),
        NodeVerdict::Pending(_)
    ));
    let mut starting = collection("0001_U:0005");
    starting.started = false;
    assert!(matches!(
        prove_nodes(&[usb_device(), starting], 1),
        NodeVerdict::Pending(_)
    ));
    let mut failing = collection("0001_U:0005");
    failing.problem = Some(10);
    assert!(matches!(
        prove_nodes(&[usb_device(), failing], 1),
        NodeVerdict::Pending(_)
    ));
}

fn refused(nodes: &[PnpNode]) -> String {
    match prove_nodes(nodes, 1) {
        NodeVerdict::Refused(reason) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_keyboard_mouse_pointer_or_any_other_driver_refuses_at_once() {
    // A keyboard node, even before the device's other nodes have started.
    let mut keyboard = collection("0001_U:0006");
    keyboard.class = Some("Keyboard".to_owned());
    keyboard.service = Some("kbdhid".to_owned());
    keyboard.inf = Some("keyboard.inf".to_owned());
    keyboard.started = false;
    assert!(refused(&[usb_device(), keyboard]).contains("Keyboard"));
    let mut mouse = collection("0001_U:0002");
    mouse.class = Some("Mouse".to_owned());
    assert!(refused(&[usb_device(), mouse]).contains("Mouse"));
    // A collection with no driver yet whose usage is a pointer, a
    // digitizer or a consumer control.
    for usage in ["0001_U:0001", "000D_U:0002", "000C_U:0001", "0001_U:0080"] {
        let mut pending = collection(usage);
        pending.class = None;
        pending.inf = None;
        pending.started = false;
        assert!(
            refused(&[usb_device(), pending]).contains("usage"),
            "{usage}"
        );
    }
    // A vendor driver by VID/PID, on the device or as a filter.
    let mut vendor = usb_device();
    vendor.inf = Some("oem12.inf".to_owned());
    vendor.service = Some("vendorhid".to_owned());
    assert!(refused(&[vendor]).contains("oem12.inf"));
    let mut serviced = usb_device();
    serviced.service = Some("xinputhid".to_owned());
    assert!(refused(&[serviced]).contains("xinputhid"));
    let mut filtered = usb_device();
    filtered.upper_filters = vec!["vendorfilter".to_owned()];
    assert!(refused(&[filtered, collection("0001_U:0005")]).contains("vendorfilter"));
    let mut driven = collection("0001_U:0005");
    driven.service = Some("mouhid".to_owned());
    assert!(refused(&[usb_device(), driven]).contains("mouhid"));
    let mut no_usage = collection("0001_U:0005");
    no_usage
        .hardware_ids
        .retain(|id| !id.starts_with("HID_DEVICE_UP"));
    assert!(refused(&[usb_device(), no_usage]).contains("without a usage"));
}

/// Generic Desktop Gamepad: one top-level collection.
const GAMEPAD: &[u8] = &[
    0x05, 0x01, 0x09, 0x05, 0xA1, 0x01, 0x05, 0x09, 0x19, 0x01, 0x29, 0x08, 0x15, 0x00, 0x25, 0x01,
    0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0xC0,
];
/// A vendor collection and a gamepad: two top-level collections.
const VENDOR_AND_GAMEPAD: &[u8] = &[
    0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x85, 0x01, 0x15, 0x00, 0x26, 0xFF, 0x00, 0x75, 0x08,
    0x95, 0x04, 0x09, 0x01, 0x81, 0x02, 0xC0, 0x05, 0x01, 0x09, 0x05, 0xA1, 0x01, 0x85, 0x02, 0x05,
    0x09, 0x19, 0x01, 0x29, 0x08, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0xC0,
];

#[test]
fn windows_makes_one_collection_per_top_level_collection() {
    let claim = |interface, descriptor: &[u8]| InterfaceReportDescriptor {
        interface,
        descriptor: descriptor.to_vec(),
    };
    assert_eq!(expected_collections(&[claim(0, GAMEPAD)]), 1);
    assert_eq!(
        expected_collections(&[claim(0, VENDOR_AND_GAMEPAD), claim(1, GAMEPAD)]),
        3
    );
}

#[test]
fn simulation_and_game_controls_collections_prove_like_game_pads() {
    for usage in ["0002_U:0001", "0002_U:00BB", "0005_U:0001", "0005_U:0039"] {
        assert_eq!(
            prove_nodes(&[usb_device(), collection(usage)], 1),
            NodeVerdict::Proved,
            "{usage}"
        );
    }
}

/// One top-level collection of `page`/`usage` holding eight buttons.
fn top_level(page: u16, usage: u8) -> Vec<u8> {
    let mut descriptor = match page.to_le_bytes() {
        [low, 0] => vec![0x05, low],
        [low, high] => vec![0x06, low, high],
    };
    descriptor.extend_from_slice(&[0x09, usage, 0xA1, 0x01]);
    descriptor.extend_from_slice(&[
        0x05, 0x09, 0x19, 0x01, 0x29, 0x08, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81,
        0x02, 0xC0,
    ]);
    descriptor
}

#[test]
fn a_consumer_control_is_refused_before_attach_with_its_reason() {
    let claim = InterfaceReportDescriptor {
        interface: 2,
        descriptor: top_level(0x0C, 0x01),
    };
    let refusal = check_before_attach(&[claim]).unwrap_err();
    assert_eq!(
        refusal,
        WindowsRouteRefusal::Collection {
            interface: 2,
            usage_page: 0x0C,
            usage: 0x01
        }
    );
    assert!(refusal.to_string().contains("media"));
    let unreadable = InterfaceReportDescriptor {
        interface: 0,
        descriptor: vec![0xA1, 0x01],
    };
    assert_eq!(
        check_before_attach(&[unreadable]),
        Err(WindowsRouteRefusal::Unreadable { interface: 0 })
    );
}

/// Every class the shared classifier admits: the check before attach and the
/// node proof give the same answer for it, so an admitted device is either
/// never attached or kept once Windows lists it, never attached and then
/// refused on every attempt.
#[test]
fn the_check_before_attach_and_the_node_proof_agree_on_every_admitted_class() {
    use crate::{AdmittedHidClass, DeviceAdmission, classify_claimed_device};

    let samples: [(u16, u8, AdmittedHidClass); 8] = [
        (0x01, 0x04, AdmittedHidClass::GameController),
        (0x01, 0x05, AdmittedHidClass::GameController),
        (0x01, 0x08, AdmittedHidClass::MultiAxis),
        (0x02, 0x01, AdmittedHidClass::GameController),
        (0x05, 0x01, AdmittedHidClass::GameController),
        (0x0C, 0x01, AdmittedHidClass::Consumer),
        (0xFF00, 0x01, AdmittedHidClass::Vendor),
        (0xFFA0, 0x7F, AdmittedHidClass::Vendor),
    ];
    let mut classes = std::collections::BTreeSet::new();
    for (page, usage, class) in samples {
        let claims = [InterfaceReportDescriptor {
            interface: 0,
            descriptor: top_level(page, usage),
        }];
        let DeviceAdmission::AdmittedHid(admitted) = classify_claimed_device(0, &claims) else {
            panic!("{page:04X}:{usage:02X} is not admitted");
        };
        assert_eq!(admitted.classes(), [class], "{page:04X}:{usage:02X}");
        classes.insert(class);
        let before = check_before_attach(&claims).is_ok();
        let node = collection(&format!("{page:04X}_U:{usage:04X}"));
        let proved = prove_nodes(&[usb_device(), node], 1) == NodeVerdict::Proved;
        assert_eq!(before, proved, "{page:04X}:{usage:02X}");
        assert_eq!(
            before,
            class != AdmittedHidClass::Consumer,
            "{page:04X}:{usage:02X}"
        );
    }
    assert_eq!(
        classes.into_iter().collect::<Vec<_>>(),
        AdmittedHidClass::ALL,
        "every admitted class is sampled"
    );
}

#[test]
fn the_refusal_half_refuses_what_the_proof_refuses_whatever_was_expected() {
    let keyboard = PnpNode {
        instance_id: "HID\\VID_FFFF&PID_0001\\1".to_owned(),
        class: Some("Keyboard".to_owned()),
        service: Some("kbdhid".to_owned()),
        inf: Some("keyboard.inf".to_owned()),
        ..PnpNode::default()
    };
    let storage = PnpNode {
        instance_id: "USB\\VID_FFFF&PID_0002\\1".to_owned(),
        class: Some("USB".to_owned()),
        service: Some("USBSTOR".to_owned()),
        inf: Some("usbstor.inf".to_owned()),
        started: true,
        ..PnpNode::default()
    };
    let pending = PnpNode {
        instance_id: "USB\\VID_FFFF&PID_0003\\1".to_owned(),
        ..PnpNode::default()
    };
    for refused in [vec![keyboard], vec![storage]] {
        assert!(refuse_nodes(&refused).is_some());
        assert!(matches!(prove_nodes(&refused, 1), NodeVerdict::Refused(_)));
    }
    assert_eq!(
        refuse_nodes(&[pending]),
        None,
        "not yet bound is not refused"
    );
}

#[test]
fn only_system_and_administrators_may_open_the_controller() {
    for admin_only in [
        "D:P(A;;GA;;;SY)(A;;GA;;;BA)",
        "D:P(A;;FA;;;SY)(A;;FA;;;BA)",
        "O:BAD:P(A;;0x1f01ff;;;S-1-5-18)(A;;0x1f01ff;;;S-1-5-32-544)",
        "D:(D;;GA;;;WD)(A;;GA;;;SY)",
        "D:P",
    ] {
        assert!(dacl_admin_only(admin_only), "{admin_only}");
    }
    for open in [
        "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;WD)",
        "D:(A;;FA;;;SY)(A;;0x12019f;;;WD)(A;;0x12019f;;;RC)",
        "D:(A;;GA;;;AU)",
        "D:NO_ACCESS_CONTROL",
        "O:SY",
        "",
    ] {
        assert!(!dacl_admin_only(open), "{open}");
    }
}

#[test]
fn a_device_with_more_nodes_than_read_is_refused_even_if_the_rest_hides_a_keyboard() {
    let vendor = |index: usize| PnpNode {
        instance_id: format!("HID\\VID_FFFF&PID_0001&COL{index:02}\\1"),
        class: Some("HIDClass".to_owned()),
        inf: Some("input.inf".to_owned()),
        hardware_ids: vec!["HID_DEVICE_UP:FF00_U:0001".to_owned()],
        started: true,
        ..PnpNode::default()
    };
    let allowed: Vec<PnpNode> = (0..MAX_PNP_NODES).map(vendor).collect();
    assert_eq!(refuse_nodes(&allowed), None);
    let mut too_many = allowed.clone();
    too_many.push(vendor(MAX_PNP_NODES));
    assert!(refuse_nodes(&too_many).is_some());
    assert!(matches!(prove_nodes(&too_many, 1), NodeVerdict::Refused(_)));
    assert!(unreadable_nodes("CR_FAILURE").contains("CR_FAILURE"));
}

/// #711 R4-07: a `usbip port` that could not be read is not proof the
/// device is gone, so the lease is kept and the release retried.
#[test]
fn a_lease_is_retired_only_when_the_list_was_read_without_it() {
    let busid = UsbipBusId::new("41-7").expect("busid");
    let listed = ImportListing::read(Some(PORT_LIST), 49_746, &busid);
    assert_eq!(listed, ImportListing::Present(1));
    assert_eq!(
        ImportListing::read(Some(PORT_LIST), 49_747, &busid),
        ImportListing::Absent
    );
    let unread = ImportListing::read(None, 49_746, &busid);
    assert_eq!(unread, ImportListing::Unknown);

    assert_eq!(
        release_verdict(Ok::<(), String>(()), ImportListing::Absent),
        Ok(())
    );
    assert_eq!(
        release_verdict(Ok::<(), String>(()), listed),
        Err("usbip port still lists hub port 1 after the detach".to_owned())
    );
    assert!(
        release_verdict(Ok::<(), String>(()), unread)
            .is_err_and(|reason| reason.contains("not known to be gone"))
    );
    assert_eq!(
        release_verdict(Err("access denied"), ImportListing::Absent),
        Err("stopping the reconnects failed: access denied".to_owned())
    );
}
