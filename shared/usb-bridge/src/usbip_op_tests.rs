// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use super::*;
use crate::{
    INTUOS5_CONFIGURATION_DESCRIPTOR, INTUOS5_DEVICE_DESCRIPTOR, UsbipCommand, decode_command,
    parse_configuration_descriptor,
};

fn device(busid: &str) -> UsbipExportedDevice {
    let configuration = parse_configuration_descriptor(INTUOS5_CONFIGURATION_DESCRIPTOR).unwrap();
    UsbipExportedDevice::from_descriptors(
        UsbipBusId::new(busid).unwrap(),
        1,
        2,
        UsbSpeed::Full,
        INTUOS5_DEVICE_DESCRIPTOR,
        &configuration,
    )
    .unwrap()
}

fn request(code: u16) -> Vec<u8> {
    let mut out = USBIP_VERSION.to_be_bytes().to_vec();
    out.extend_from_slice(&code.to_be_bytes());
    out.extend_from_slice(&[0; 4]);
    out
}

fn busid_field(text: &[u8]) -> [u8; USBIP_BUSID_BYTES] {
    let mut field = [0_u8; USBIP_BUSID_BYTES];
    field[..text.len()].copy_from_slice(text);
    field
}

fn be16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
}

fn be32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// Runs a whole op phase on `input`, feeding what the endpoint asks for.
fn run(endpoint: &mut UsbipOpEndpoint, input: &[u8]) -> UsbipOpStep {
    let mut at = 0;
    loop {
        let wanted = endpoint.wanted();
        let step = endpoint.feed(&input[at..at + wanted]).unwrap();
        at += wanted;
        if !matches!(step, UsbipOpStep::Read) {
            assert_eq!(at, input.len(), "the op phase read exactly its request");
            return step;
        }
    }
}

fn closed(step: UsbipOpStep) -> (Option<Vec<u8>>, UsbipOpOutcome) {
    match step {
        UsbipOpStep::Close { reply, outcome } => (reply, outcome),
        other => panic!("expected a close, got {other:?}"),
    }
}

#[test]
fn an_import_of_the_exported_busid_replies_with_the_documented_layout_and_enters_the_urb_phase() {
    let mut endpoint = UsbipOpEndpoint::new(device("3-14"), UsbipDevlistPolicy::Hidden);
    let mut input = request(0x8003);
    input.extend_from_slice(&busid_field(b"3-14"));
    let UsbipOpStep::Imported { reply, mut state } = run(&mut endpoint, &input) else {
        panic!("expected an import");
    };
    assert_eq!(reply.len(), USBIP_OP_COMMON_BYTES + USBIP_USB_DEVICE_BYTES);
    assert_eq!(USBIP_USB_DEVICE_BYTES, 312);
    assert_eq!(&reply[..8], &[0x01, 0x11, 0x00, 0x03, 0, 0, 0, 0]);
    let device = &reply[8..];
    assert!(device[..USBIP_PATH_BYTES].starts_with(b"/arcen/usbip/3-14\0"));
    assert!(device[18..USBIP_PATH_BYTES].iter().all(|byte| *byte == 0));
    // Offsets from usbip_protocol.rst's OP_REP_IMPORT table, less op_common.
    assert_eq!(&device[0x100..0x105], b"3-14\0");
    assert!(device[0x105..0x120].iter().all(|byte| *byte == 0));
    assert_eq!(be32(device, 0x120), 1, "busnum");
    assert_eq!(be32(device, 0x124), 2, "devnum");
    assert_eq!(be32(device, 0x128), 2, "speed: full");
    let descriptor = INTUOS5_DEVICE_DESCRIPTOR;
    let le = |offset: usize| u16::from_le_bytes([descriptor[offset], descriptor[offset + 1]]);
    assert_eq!(be16(device, 0x12C), le(8), "idVendor");
    assert_eq!(be16(device, 0x12E), le(10), "idProduct");
    assert_eq!(be16(device, 0x130), le(12), "bcdDevice");
    assert_eq!(&device[0x132..0x135], &descriptor[4..7]);
    assert_eq!(device[0x135], 1, "bConfigurationValue");
    assert_eq!(device[0x136], descriptor[17], "bNumConfigurations");
    assert_eq!(device[0x137], 3, "bNumInterfaces");
    assert_eq!(endpoint.device().devid(), 0x0001_0002);

    // The op phase is over; the same bytes now carry URBs.
    assert_eq!(endpoint.wanted(), 0);
    assert_eq!(endpoint.feed(&[0; 8]).unwrap_err(), UsbipOpError::Finished);
    let mut submit = [0_u8; 48];
    submit[3] = 1;
    submit[7] = 1;
    submit[15] = 1;
    submit[27] = 18;
    submit[32..36].copy_from_slice(&[0xFF; 4]);
    submit[40..48].copy_from_slice(&[0x80, 6, 0, 1, 0, 0, 18, 0]);
    let Ok(UsbipCommand::Submit(urb)) = decode_command(&submit) else {
        panic!("expected a submit");
    };
    state.submit(&urb).unwrap();
}

#[test]
fn a_devlist_is_empty_unless_the_device_is_listed() {
    let mut hidden = UsbipOpEndpoint::new(device("1-1"), UsbipDevlistPolicy::Hidden);
    let (reply, outcome) = closed(run(&mut hidden, &request(0x8005)));
    assert_eq!(outcome, UsbipOpOutcome::Listed);
    assert_eq!(reply.unwrap(), [1, 0x11, 0, 5, 0, 0, 0, 0, 0, 0, 0, 0]);

    let mut listed = UsbipOpEndpoint::new(device("1-1"), UsbipDevlistPolicy::Listed);
    let (reply, outcome) = closed(run(&mut listed, &request(0x8005)));
    assert_eq!(outcome, UsbipOpOutcome::Listed);
    let reply = reply.unwrap();
    assert_eq!(reply.len(), 8 + 4 + USBIP_USB_DEVICE_BYTES + 3 * 4);
    assert_eq!(&reply[..8], &[1, 0x11, 0, 5, 0, 0, 0, 0]);
    assert_eq!(be32(&reply, 8), 1);
    // OP_REP_DEVLIST offsets: busid at 0x10C, bNumInterfaces at 0x143.
    assert_eq!(&reply[0x10C..0x110], b"1-1\0");
    assert_eq!(reply[0x143], 3);
    let configuration = parse_configuration_descriptor(INTUOS5_CONFIGURATION_DESCRIPTOR).unwrap();
    for (listed, interface) in reply[0x144..]
        .chunks_exact(4)
        .zip(&configuration.interfaces)
    {
        let expected = [interface.class, interface.subclass, interface.protocol, 0];
        assert_eq!(listed, &expected, "class, subclass, protocol, zero padding");
    }
    assert_eq!(reply[0x144], 3, "HID");
}

#[test]
fn an_unknown_or_malformed_busid_gets_an_error_status_and_closes() {
    for (busid, refusal) in [
        (
            busid_field(b"1-1"),
            UsbipOpRefusal::UnknownBusId("1-1".to_owned()),
        ),
        (
            busid_field(b"3-1"),
            UsbipOpRefusal::UnknownBusId("3-1".to_owned()),
        ),
        (busid_field(b"3-14 "), UsbipOpRefusal::MalformedBusId),
        (busid_field(b""), UsbipOpRefusal::MalformedBusId),
        (busid_field(&[0xC3, 0x28]), UsbipOpRefusal::MalformedBusId),
        ([b'3'; USBIP_BUSID_BYTES], UsbipOpRefusal::MalformedBusId),
    ] {
        let mut endpoint = UsbipOpEndpoint::new(device("3-14"), UsbipDevlistPolicy::Listed);
        let mut input = request(0x8003);
        input.extend_from_slice(&busid);
        let (reply, outcome) = closed(run(&mut endpoint, &input));
        assert_eq!(outcome, UsbipOpOutcome::Refused(refusal));
        assert_eq!(reply.unwrap(), [1, 0x11, 0, 3, 0, 0, 0, 1], "header only");
        assert_eq!(endpoint.wanted(), 0);
    }
}

#[test]
fn another_version_code_or_status_closes_without_a_reply() {
    let mut version = request(0x8003);
    version[..2].copy_from_slice(&0x0106_u16.to_be_bytes());
    let mut status = request(0x8005);
    status[7] = 1;
    for (input, refusal) in [
        (version, UsbipOpRefusal::Version(0x0106)),
        (request(0x8002), UsbipOpRefusal::UnknownCode(0x8002)),
        (request(0x0003), UsbipOpRefusal::UnknownCode(0x0003)),
        (status, UsbipOpRefusal::RequestStatus(1)),
    ] {
        let mut endpoint = UsbipOpEndpoint::new(device("1-1"), UsbipDevlistPolicy::Listed);
        let (reply, outcome) = closed(run(&mut endpoint, &input));
        assert_eq!(outcome, UsbipOpOutcome::Refused(refusal));
        assert!(reply.is_none());
    }
}

#[test]
fn the_endpoint_takes_exactly_what_it_asked_for() {
    let mut endpoint = UsbipOpEndpoint::new(device("1-1"), UsbipDevlistPolicy::Hidden);
    assert_eq!(
        endpoint.feed(&[0; 7]).unwrap_err(),
        UsbipOpError::WrongLength {
            expected: 8,
            actual: 7
        }
    );
    assert!(matches!(
        endpoint.feed(&request(0x8003)).unwrap(),
        UsbipOpStep::Read
    ));
    assert_eq!(
        endpoint.feed(&[0; 64]).unwrap_err(),
        UsbipOpError::WrongLength {
            expected: 32,
            actual: 64
        }
    );
}

#[test]
fn busids_are_bounded_printable_and_fresh_per_nonce() {
    assert!(UsbipBusId::new("1-1").is_ok());
    assert!(UsbipBusId::new(&"9".repeat(31)).is_ok());
    for bad in ["", " ", "1-1\0", "1 1", "é", &"9".repeat(32)] {
        assert_eq!(
            UsbipBusId::new(bad),
            Err(UsbipOpError::InvalidBusId),
            "{bad:?}"
        );
    }
    let mut seen = std::collections::HashSet::new();
    for nonce in [
        0,
        1,
        u64::MAX,
        0x0123_4567_89AB_CDEF,
        1 << 48,
        (1 << 48) + 1,
    ] {
        let busid = UsbipBusId::from_nonce(nonce);
        assert_eq!(UsbipBusId::new(busid.as_str()).as_ref(), Ok(&busid));
        let (bus, port) = busid.as_str().split_once('-').unwrap();
        assert!(bus.parse::<u32>().unwrap() >= 1);
        assert!(port.parse::<u32>().unwrap() >= 1);
        seen.insert(busid);
    }
    assert_eq!(seen.len(), 6);
}

#[test]
fn a_device_needs_a_real_device_descriptor_and_an_interface() {
    let configuration = parse_configuration_descriptor(INTUOS5_CONFIGURATION_DESCRIPTOR).unwrap();
    let busid = UsbipBusId::new("1-1").unwrap();
    let mut wrong_type = INTUOS5_DEVICE_DESCRIPTOR.to_vec();
    wrong_type[1] = 2;
    for descriptor in [
        &INTUOS5_DEVICE_DESCRIPTOR[..17],
        &wrong_type[..],
        &[INTUOS5_DEVICE_DESCRIPTOR, &[0]].concat()[..],
    ] {
        assert_eq!(
            UsbipExportedDevice::from_descriptors(
                busid.clone(),
                1,
                2,
                UsbSpeed::Full,
                descriptor,
                &configuration
            ),
            Err(UsbipOpError::InvalidDeviceDescriptor)
        );
    }
    let empty = ParsedConfiguration {
        configuration_value: 1,
        interfaces: Vec::new(),
    };
    assert_eq!(
        UsbipExportedDevice::from_descriptors(
            busid,
            1,
            2,
            UsbSpeed::High,
            INTUOS5_DEVICE_DESCRIPTOR,
            &empty
        ),
        Err(UsbipOpError::InvalidConfiguration)
    );
    assert_eq!(
        [UsbSpeed::Low, UsbSpeed::Full, UsbSpeed::High].map(usbip_speed),
        [1, 2, 3]
    );
}

#[test]
fn fuzz_random_op_input_never_panics_and_never_imports_by_accident() {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut imports = 0;
    for round in 0..20_000 {
        let mut endpoint = UsbipOpEndpoint::new(device("7-3"), UsbipDevlistPolicy::Listed);
        let mut header = next().to_be_bytes();
        if round % 2 == 0 {
            header[..2].copy_from_slice(&USBIP_VERSION.to_be_bytes());
            header[2..4].copy_from_slice(&[0x80, [3, 5][round % 4 / 2]]);
            header[4..].copy_from_slice(&[0; 4]);
        }
        match endpoint.feed(&header).unwrap() {
            UsbipOpStep::Read => {
                let mut busid = [0_u8; USBIP_BUSID_BYTES];
                for chunk in busid.chunks_exact_mut(8) {
                    chunk.copy_from_slice(&next().to_be_bytes());
                }
                if round % 8 == 0 {
                    busid = busid_field(b"7-3");
                }
                match endpoint.feed(&busid).unwrap() {
                    UsbipOpStep::Imported { reply, .. } => {
                        assert_eq!(&busid[..4], b"7-3\0");
                        assert_eq!(reply.len(), 8 + USBIP_USB_DEVICE_BYTES);
                        imports += 1;
                    }
                    UsbipOpStep::Close { reply, .. } => {
                        assert_eq!(reply.unwrap().len(), USBIP_OP_COMMON_BYTES);
                    }
                    UsbipOpStep::Read => panic!("an import reads one busid"),
                }
            }
            UsbipOpStep::Close { reply, .. } => {
                assert!(reply.is_none_or(|reply| reply.len() <= 8 + 4 + 312 + 3 * 4));
            }
            UsbipOpStep::Imported { .. } => panic!("an import needs its busid"),
        }
        assert_eq!(endpoint.wanted(), 0);
    }
    assert!(imports > 1_000, "{imports}");
}

#[test]
fn a_device_described_from_the_decks_claim_imports_with_its_ids_speed_and_hid_interfaces() {
    let claimed = UsbipExportedDevice::from_claim(
        UsbipBusId::new("41-7").unwrap(),
        1,
        2,
        UsbSpeed::Full,
        0x1EDB,
        0xDA0F,
        0x0100,
        0,
        2,
    )
    .unwrap();
    let mut endpoint = UsbipOpEndpoint::new(claimed, UsbipDevlistPolicy::Hidden);
    let mut input = request(0x8003);
    input.extend_from_slice(&busid_field(b"41-7"));
    let UsbipOpStep::Imported { reply, .. } = run(&mut endpoint, &input) else {
        panic!("expected an import");
    };
    let device = &reply[8..];
    assert_eq!(&device[0x100..0x105], b"41-7\0");
    assert_eq!(be32(device, 0x128), 2, "speed: full");
    assert_eq!(be16(device, 0x12C), 0x1EDB);
    assert_eq!(be16(device, 0x12E), 0xDA0F);
    assert_eq!(be16(device, 0x130), 0x0100);
    assert_eq!(&device[0x132..0x138], &[0, 0, 0, 1, 1, 2]);
    assert!(
        endpoint
            .device()
            .interfaces()
            .iter()
            .all(|interface| interface.class == 3)
    );
    assert_eq!(
        UsbipExportedDevice::from_claim(
            UsbipBusId::new("1-1").unwrap(),
            1,
            2,
            UsbSpeed::Full,
            1,
            1,
            1,
            0,
            0
        ),
        Err(UsbipOpError::InvalidConfiguration)
    );
}
