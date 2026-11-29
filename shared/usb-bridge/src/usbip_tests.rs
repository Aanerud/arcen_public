// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use super::*;

fn submit_header(
    seqnum: u32,
    direction: u32,
    endpoint: u32,
    length: u32,
    packets: u32,
    setup: [u8; 8],
) -> [u8; USBIP_HEADER_BYTES] {
    let mut header = [0_u8; USBIP_HEADER_BYTES];
    put_be(&mut header, 0, CMD_SUBMIT);
    put_be(&mut header, 4, seqnum);
    put_be(&mut header, 8, 0x0001_0002);
    put_be(&mut header, 12, direction);
    put_be(&mut header, 16, endpoint);
    put_be(&mut header, 24, length);
    put_be(&mut header, 32, packets);
    put_be(&mut header, 36, 4);
    header[40..48].copy_from_slice(&setup);
    header
}

#[test]
fn a_get_descriptor_submit_decodes_with_its_setup_packet() {
    let header = submit_header(
        7,
        DIRECTION_IN,
        0,
        18,
        0,
        [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 0x12, 0x00],
    );
    let UsbipCommand::Submit(submit) = decode_command(&header).unwrap() else {
        panic!("not a submit");
    };
    assert_eq!(submit.seqnum, 7);
    assert_eq!(submit.endpoint_address, 0x80);
    assert_eq!(submit.direction, TransferDirection::In);
    assert_eq!(submit.transfer_kind(), TransferKind::Control);
    assert_eq!(submit.length, 18);
    assert_eq!(submit.out_payload_len(), 0);
    assert_eq!(submit.interval, 4);
    assert_eq!(
        submit.setup,
        SetupPacket {
            request_type: 0x80,
            request: 0x06,
            value: 0x0100,
            index: 0,
            length: 18,
        }
    );
}

#[test]
fn an_interrupt_out_submit_announces_its_payload() {
    let header = submit_header(9, DIRECTION_OUT, 2, 64, u32::MAX, [0; 8]);
    let UsbipCommand::Submit(submit) = decode_command(&header).unwrap() else {
        panic!("not a submit");
    };
    assert_eq!(submit.endpoint_address, 0x02);
    assert_eq!(submit.transfer_kind(), TransferKind::Interrupt);
    assert_eq!(submit.out_payload_len(), 64);
}

#[test]
fn malformed_headers_are_refused_before_any_payload_is_read() {
    let mut unknown = submit_header(1, DIRECTION_IN, 1, 8, 0, [0; 8]);
    put_be(&mut unknown, 0, RET_SUBMIT);
    assert_eq!(
        decode_command(&unknown),
        Err(UsbipError::UnknownCommand(RET_SUBMIT))
    );
    assert_eq!(
        decode_command(&submit_header(1, 2, 1, 8, 0, [0; 8])),
        Err(UsbipError::InvalidDirection(2))
    );
    assert_eq!(
        decode_command(&submit_header(1, DIRECTION_IN, 16, 8, 0, [0; 8])),
        Err(UsbipError::InvalidEndpoint(16))
    );
    let too_large = u32::try_from(MAX_TRANSFER_BYTES + 1).unwrap();
    assert_eq!(
        decode_command(&submit_header(1, DIRECTION_OUT, 1, too_large, 0, [0; 8])),
        Err(UsbipError::TransferTooLarge(too_large))
    );
    assert_eq!(
        decode_command(&submit_header(1, DIRECTION_OUT, 1, u32::MAX, 0, [0; 8])),
        Err(UsbipError::TransferTooLarge(u32::MAX))
    );
    assert_eq!(
        decode_command(&submit_header(
            1,
            DIRECTION_IN,
            1,
            8,
            MAX_ISO_PACKETS + 1,
            [0; 8]
        )),
        Err(UsbipError::TooManyIsoPackets(MAX_ISO_PACKETS + 1))
    );
}

#[test]
fn an_unlink_names_its_target() {
    let mut header = [0_u8; USBIP_HEADER_BYTES];
    put_be(&mut header, 0, CMD_UNLINK);
    put_be(&mut header, 4, 12);
    put_be(&mut header, 20, 11);
    assert_eq!(
        decode_command(&header),
        Ok(UsbipCommand::Unlink {
            seqnum: 12,
            target: 11
        })
    );
}

#[test]
fn replies_are_big_endian_and_carry_the_payload() {
    let pdu = encode_ret_submit(7, -32, &[1, 2, 3]).unwrap();
    assert_eq!(pdu.len(), USBIP_HEADER_BYTES + 3);
    assert_eq!(&pdu[0..4], &[0, 0, 0, 3]);
    assert_eq!(&pdu[4..8], &[0, 0, 0, 7]);
    assert_eq!(&pdu[8..20], &[0; 12]);
    assert_eq!(&pdu[20..24], &(-32_i32).to_be_bytes());
    assert_eq!(&pdu[24..28], &[0, 0, 0, 3]);
    assert_eq!(&pdu[48..], &[1, 2, 3]);
    assert!(encode_ret_submit(1, 0, &vec![0; MAX_TRANSFER_BYTES + 1]).is_err());

    let unlink = encode_ret_unlink(12, -104);
    assert_eq!(&unlink[0..4], &[0, 0, 0, 4]);
    assert_eq!(&unlink[4..8], &[0, 0, 0, 12]);
    assert_eq!(&unlink[20..24], &(-104_i32).to_be_bytes());
    assert_eq!(&unlink[24..], &[0; 24]);
}

fn submit(seqnum: u32) -> UsbipSubmit {
    UsbipSubmit {
        seqnum,
        endpoint_address: 0x81,
        direction: TransferDirection::In,
        length: 8,
        interval: 1,
        setup: SetupPacket {
            request_type: 0,
            request: 0,
            value: 0,
            index: 0,
            length: 0,
        },
        transfer_flags: UsbipTransferFlags::default(),
    }
}

#[test]
fn a_reused_in_flight_seqnum_is_refused() {
    let mut state = UsbipServerState::default();
    state.submit(&submit(1)).unwrap();
    assert_eq!(
        state.submit(&submit(1)),
        Err(UsbipError::DuplicateSeqnum(1))
    );
    assert!(state.reply(1, 0, 0, &[1]).unwrap().is_some());
    assert!(state.reply(1, 0, 0, &[1]).unwrap().is_none());
    state.submit(&submit(1)).unwrap();
}

#[test]
fn an_unlinked_urb_is_never_answered_and_a_late_unlink_is_acknowledged() {
    let mut state = UsbipServerState::default();
    state.submit(&submit(5)).unwrap();
    assert_eq!(state.unlink(5), UnlinkAction::Cancel);
    // The Deck's completion races the unlink: it must be dropped.
    assert_eq!(state.reply(5, 0, 0, &[1, 2]), Ok(None));
    state.submit(&submit(6)).unwrap();
    assert!(state.reply(6, 0, 0, &[1, 2]).unwrap().is_some());
    // Unlink after completion: status 0, nothing else.
    assert_eq!(state.unlink(6), UnlinkAction::AlreadyDone);
    assert_eq!(state.unlink(99), UnlinkAction::AlreadyDone);
    assert_eq!(state.in_flight(), 0);
}

#[test]
fn a_reply_never_exceeds_the_kernels_buffer() {
    let mut state = UsbipServerState::default();
    state.submit(&submit(3)).unwrap();
    assert_eq!(
        state.reply(3, 0, 0, &[0; 9]),
        Err(UsbipError::ReplyTooLong {
            requested: 8,
            actual: 9
        })
    );
    // Still in flight: the caller fails it instead.
    let pdu = state.reply(3, -71, 0, &[]).unwrap().unwrap();
    assert_eq!(&pdu[24..28], &[0; 4]);

    let mut out = submit(4);
    out.direction = TransferDirection::Out;
    out.endpoint_address = 0x02;
    state.submit(&out).unwrap();
    // OUT: the actual length is reported, no payload follows.
    let pdu = state.reply(4, 0, 8, &[0xAA; 8]).unwrap().unwrap();
    assert_eq!(pdu.len(), USBIP_HEADER_BYTES);
    assert_eq!(&pdu[24..28], &[0, 0, 0, 8]);
    state
        .submit(&{
            let mut again = out;
            again.seqnum = 5;
            again
        })
        .unwrap();
    assert!(state.reply(5, 0, 9, &[]).is_err());
}

#[test]
fn in_flight_urbs_are_bounded() {
    let mut state = UsbipServerState::default();
    for seqnum in 0..u32::try_from(MAX_IN_FLIGHT_URBS).unwrap() {
        state.submit(&submit(seqnum)).unwrap();
    }
    assert_eq!(
        state.submit(&submit(1_000)),
        Err(UsbipError::TooManyInFlight)
    );
}

const EL10_STATUS: &str = "hub port sta spd dev      sockfd local_busid
hs  0000 006 002 00010002 000005 1-1
hs  0001 004 000 00000000 000000 0-0
hs  0002 004 000 00000000 000000 0-0
hs  0003 004 000 00000000 000000 0-0
hs  0004 004 000 00000000 000000 0-0
hs  0005 004 000 00000000 000000 0-0
hs  0006 004 000 00000000 000000 0-0
hs  0007 004 000 00000000 000000 0-0
ss  0008 004 000 00000000 000000 0-0
ss  0009 004 000 00000000 000000 0-0
ss  0010 004 000 00000000 000000 0-0
ss  0011 004 000 00000000 000000 0-0
ss  0012 004 000 00000000 000000 0-0
ss  0013 004 000 00000000 000000 0-0
ss  0014 004 000 00000000 000000 0-0
ss  0015 004 000 00000000 000000 0-0
";

#[test]
fn the_status_table_yields_free_usb2_ports_and_their_root_index() {
    let status = VhciStatus::parse(EL10_STATUS);
    assert_eq!(status.rows().len(), 16);
    assert!(!status.row(0).unwrap().is_free());
    assert_eq!(
        status.free_high_speed_ports().collect::<Vec<_>>(),
        (1..8).collect::<Vec<_>>()
    );
    assert_eq!(status.high_speed_root_index(0), Some(1));
    assert_eq!(status.high_speed_root_index(3), Some(4));
    assert_eq!(status.high_speed_root_index(8), None);
    assert_eq!(status.high_speed_root_index(42), None);
}

#[test]
fn a_full_controller_has_no_free_port_and_garbage_is_skipped() {
    let busy = EL10_STATUS.replace(" 004 ", " 006 ");
    assert_eq!(VhciStatus::parse(&busy).free_high_speed_ports().count(), 0);
    let garbage = "hub port\nxx 0001 004\nhs zz 004\nhs 0001\n";
    assert!(VhciStatus::parse(garbage).rows().is_empty());
    let huge = "hs 0001 004 000 0 0 0-0\n".repeat(1_000);
    assert_eq!(VhciStatus::parse(&huge).rows().len(), MAX_VHCI_STATUS_ROWS);
}

#[test]
fn a_port_prefix_matches_its_own_subtree_only() {
    let prefix = port_devpath_prefix("vhci_hcd.0", 3, 1);
    assert_eq!(prefix, "/devices/platform/vhci_hcd.0/usb3/3-1");
    assert!(devpath_under(
        "/devices/platform/vhci_hcd.0/usb3/3-1",
        &prefix
    ));
    assert!(devpath_under(
        "/devices/platform/vhci_hcd.0/usb3/3-1/3-1:1.0/0003:056A:0317.0001/input/input9/event9",
        &prefix
    ));
    assert!(!devpath_under(
        "/devices/platform/vhci_hcd.0/usb3/3-10/3-10:1.0",
        &prefix
    ));
    assert!(!devpath_under(
        "/devices/platform/vhci_hcd.0/usb3/3-2",
        &prefix
    ));
    assert!(!devpath_under("/devices/pci0000:00/usb1/1-1", &prefix));
}

fn with_flags(mut header: [u8; USBIP_HEADER_BYTES], flags: u32) -> [u8; USBIP_HEADER_BYTES] {
    put_be(&mut header, 20, flags);
    header
}

fn refused(header: &[u8; USBIP_HEADER_BYTES]) -> UsbipRefusedSubmit {
    match decode_command(header) {
        Ok(UsbipCommand::Refused(refused)) => refused,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn wire(status: i32) -> u32 {
    u32::from_be_bytes(status.to_be_bytes())
}

fn word(pdu: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        pdu[offset],
        pdu[offset + 1],
        pdu[offset + 2],
        pdu[offset + 3],
    ])
}

#[test]
fn the_wire_status_is_linux_errno_on_every_host() {
    // The Linux Pier's values before the mapping moved here (`nix::libc`),
    // and the kernel's asm-generic errno numbers.
    for (status, wire) in [
        (UrbStatus::Success, 0),
        (UrbStatus::Cancelled, -104),
        (UrbStatus::TimedOut, -110),
        (UrbStatus::Stall, -32),
        (UrbStatus::Disconnected, -19),
        (UrbStatus::Protocol, -71),
        (UrbStatus::Io, -5),
    ] {
        assert_eq!(linux_urb_status(status), wire, "{status:?}");
    }
    assert_eq!(linux_errno::EINVAL, 22);
    assert_eq!(linux_errno::EOVERFLOW, 75);
    assert_eq!(linux_errno::EREMOTEIO, 121);
}

#[test]
fn an_isochronous_in_is_answered_with_an_error_per_packet_and_the_connection_stays() {
    let header = submit_header(40, DIRECTION_IN, 3, 192, 2, [0; 8]);
    let iso = refused(&header);
    assert_eq!(iso.seqnum, 40);
    assert_eq!(iso.reason, UsbipSubmitRefusal::Isochronous { packets: 2 });
    assert_eq!(iso.trailing_bytes(), 2 * USBIP_ISO_DESCRIPTOR_BYTES);
    let mut descriptors = Vec::new();
    for (offset, length) in [(0_u32, 96_u32), (96, 96)] {
        descriptors.extend_from_slice(&offset.to_be_bytes());
        descriptors.extend_from_slice(&length.to_be_bytes());
        descriptors.extend_from_slice(&[0xEE; 8]);
    }
    let mut state = UsbipServerState::default();
    let pdu = state.refuse(&iso, &descriptors).unwrap();
    assert_eq!(
        pdu.len(),
        USBIP_HEADER_BYTES + 2 * USBIP_ISO_DESCRIPTOR_BYTES
    );
    assert_eq!(word(&pdu, 0), RET_SUBMIT);
    assert_eq!(word(&pdu, 4), 40);
    assert_eq!(word(&pdu, 20), wire(-22));
    assert_eq!(word(&pdu, 24), 0, "actual_length");
    assert_eq!(word(&pdu, 32), 2, "number_of_packets");
    assert_eq!(word(&pdu, 36), 2, "error_count");
    let first = &pdu[USBIP_HEADER_BYTES..];
    assert_eq!(word(first, 0), 0);
    assert_eq!(word(first, 4), 96);
    assert_eq!(word(first, 8), 0, "packet actual_length");
    assert_eq!(word(first, 12), wire(-22));
    assert_eq!(word(first, 16), 96, "second packet offset");
    // Never in flight: a later unlink is already done, and the stream goes on.
    assert_eq!(state.in_flight(), 0);
    assert_eq!(state.unlink(40), UnlinkAction::AlreadyDone);
    state.submit(&submit(41)).unwrap();
}

#[test]
fn an_isochronous_out_announces_its_payload_then_its_descriptors() {
    let iso = refused(&submit_header(7, DIRECTION_OUT, 3, 100, 1, [0; 8]));
    assert_eq!(iso.trailing_bytes(), 100 + USBIP_ISO_DESCRIPTOR_BYTES);
    let mut trailing = vec![0x55; 100];
    trailing.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 100, 0, 0, 0, 0, 0, 0, 0, 0]);
    let mut state = UsbipServerState::default();
    assert_eq!(
        state.refuse(&iso, &trailing[..99]),
        Err(UsbipError::TrailingLength {
            expected: 116,
            actual: 99
        })
    );
    let pdu = state.refuse(&iso, &trailing).unwrap();
    assert_eq!(pdu.len(), USBIP_HEADER_BYTES + USBIP_ISO_DESCRIPTOR_BYTES);
    assert_eq!(word(&pdu, USBIP_HEADER_BYTES + 4), 100);
}

#[test]
fn a_refusal_never_answers_an_urb_still_in_flight() {
    let mut state = UsbipServerState::default();
    state.submit(&submit(9)).unwrap();
    let iso = refused(&submit_header(9, DIRECTION_IN, 3, 8, 1, [0; 8]));
    assert_eq!(
        state.refuse(&iso, &[0; USBIP_ISO_DESCRIPTOR_BYTES]),
        Err(UsbipError::DuplicateSeqnum(9))
    );
    assert_eq!(
        state.answer_port_reset(9),
        Err(UsbipError::DuplicateSeqnum(9))
    );
}

#[test]
fn transfer_flags_are_honoured_or_refused_never_dropped() {
    let interrupt_in = submit_header(1, DIRECTION_IN, 1, 8, 0, [0; 8]);
    let interrupt_out = submit_header(1, DIRECTION_OUT, 2, 8, 0, [0; 8]);
    let control_out = submit_header(1, DIRECTION_OUT, 0, 8, 0, [0x21, 0x09, 0, 2, 0, 0, 8, 0]);
    // What Linux sends (DIR_IN, DMA state) and what usbip-win2 sends
    // (SHORT_NOT_OK without DIR_IN) decode as submits with their flags.
    for (header, flags) in [
        (interrupt_in, UsbipTransferFlags::DIR_IN | 0x0001_0000),
        (interrupt_in, UsbipTransferFlags::SHORT_NOT_OK),
        (interrupt_in, UsbipTransferFlags::ZERO_PACKET),
        (interrupt_out, UsbipTransferFlags::SHORT_NOT_OK),
        (
            interrupt_out,
            UsbipTransferFlags::NO_INTERRUPT | 0x0080_0000,
        ),
        (control_out, UsbipTransferFlags::ZERO_PACKET),
        (interrupt_in, UsbipTransferFlags::ISO_ASAP),
    ] {
        let Ok(UsbipCommand::Submit(submit)) = decode_command(&with_flags(header, flags)) else {
            panic!("{flags:#x} should be carried");
        };
        assert_eq!(submit.transfer_flags.bits(), flags);
    }
    // A zero-length interrupt OUT is its own zero-length packet.
    let empty_out = with_flags(
        submit_header(1, DIRECTION_OUT, 2, 0, 0, [0; 8]),
        UsbipTransferFlags::ZERO_PACKET,
    );
    assert!(matches!(
        decode_command(&empty_out),
        Ok(UsbipCommand::Submit(_))
    ));

    for (header, flags, reason) in [
        (
            interrupt_in,
            0x0000_0008,
            UsbipSubmitRefusal::UnknownTransferFlags(0x8),
        ),
        (
            interrupt_in,
            0x8000_0001,
            UsbipSubmitRefusal::UnknownTransferFlags(0x8000_0000),
        ),
        (
            interrupt_out,
            UsbipTransferFlags::DIR_IN,
            UsbipSubmitRefusal::DirectionFlagMismatch,
        ),
        (
            interrupt_out,
            UsbipTransferFlags::ZERO_PACKET,
            UsbipSubmitRefusal::ZeroPacket,
        ),
    ] {
        let refusal = refused(&with_flags(header, flags));
        assert_eq!(refusal.reason, reason, "{flags:#x}");
        assert_eq!(refusal.reason.status(), -linux_errno::EINVAL);
        let mut state = UsbipServerState::default();
        let trailing = vec![0; refusal.trailing_bytes()];
        let pdu = state.refuse(&refusal, &trailing).unwrap();
        assert_eq!(pdu.len(), USBIP_HEADER_BYTES);
        assert_eq!(word(&pdu, 20), wire(-22));
        assert_eq!(word(&pdu, 32), 0, "not isochronous");
    }
    // A refused OUT still announces its payload, so the stream stays framed.
    let refusal = refused(&with_flags(interrupt_out, UsbipTransferFlags::ZERO_PACKET));
    assert_eq!(refusal.trailing_bytes(), 8);
}

#[test]
fn a_short_in_under_short_not_ok_completes_with_eremoteio_and_its_data() {
    let mut state = UsbipServerState::default();
    let mut strict = submit(1);
    strict.transfer_flags = UsbipTransferFlags::from_bits(UsbipTransferFlags::SHORT_NOT_OK);
    state.submit(&strict).unwrap();
    let pdu = state.reply(1, 0, 0, &[1, 2, 3]).unwrap().unwrap();
    assert_eq!(word(&pdu, 20), wire(-121));
    assert_eq!(word(&pdu, 24), 3);
    assert_eq!(&pdu[USBIP_HEADER_BYTES..], &[1, 2, 3]);

    // A full-length reply, an error reply and the same short reply without
    // the flag keep their status.
    for (seqnum, flags, status, data) in [
        (2, UsbipTransferFlags::SHORT_NOT_OK, 0, &[0_u8; 8][..]),
        (3, UsbipTransferFlags::SHORT_NOT_OK, -32, &[][..]),
        (4, 0, 0, &[1, 2, 3][..]),
    ] {
        let mut urb = submit(seqnum);
        urb.transfer_flags = UsbipTransferFlags::from_bits(flags);
        state.submit(&urb).unwrap();
        let pdu = state.reply(seqnum, status, 0, data).unwrap().unwrap();
        assert_eq!(word(&pdu, 20), wire(status), "seqnum {seqnum}");
    }

    // OUT: the flag governs reads only.
    let mut out = submit(5);
    out.direction = TransferDirection::Out;
    out.endpoint_address = 0x02;
    out.transfer_flags = UsbipTransferFlags::from_bits(UsbipTransferFlags::SHORT_NOT_OK);
    state.submit(&out).unwrap();
    let pdu = state.reply(5, 0, 4, &[]).unwrap().unwrap();
    assert_eq!(word(&pdu, 20), 0);
}

#[test]
fn a_hub_port_reset_is_answered_by_the_server() {
    let reset = [0x23, 0x03, 0x04, 0x00, 0x01, 0x00, 0x00, 0x00];
    let header = submit_header(30, DIRECTION_OUT, 0, 0, 0, reset);
    assert_eq!(
        decode_command(&header),
        Ok(UsbipCommand::PortReset { seqnum: 30 })
    );
    let mut state = UsbipServerState::default();
    let pdu = state.answer_port_reset(30).unwrap();
    assert_eq!(pdu.len(), USBIP_HEADER_BYTES);
    assert_eq!(word(&pdu, 0), RET_SUBMIT);
    assert_eq!(word(&pdu, 4), 30);
    assert_eq!(word(&pdu, 20), 0);
    assert_eq!(state.in_flight(), 0);

    // With a data stage, or as an IN, it is not a port reset.
    let with_data = refused(&submit_header(31, DIRECTION_OUT, 0, 4, 0, reset));
    assert_eq!(with_data.reason, UsbipSubmitRefusal::MalformedPortReset);
    assert_eq!(with_data.trailing_bytes(), 4);
    let as_in = refused(&submit_header(32, DIRECTION_IN, 0, 0, 0, reset));
    assert_eq!(as_in.reason, UsbipSubmitRefusal::MalformedPortReset);

    // Other port features and other recipients reach the device as usual.
    for setup in [
        [0x23, 0x03, 0x08, 0x00, 0x01, 0x00, 0x00, 0x00],
        [0x21, 0x03, 0x04, 0x00, 0x01, 0x00, 0x00, 0x00],
        [0x23, 0x01, 0x04, 0x00, 0x01, 0x00, 0x00, 0x00],
    ] {
        let header = submit_header(33, DIRECTION_OUT, 0, 0, 0, setup);
        assert!(matches!(
            decode_command(&header),
            Ok(UsbipCommand::Submit(_))
        ));
    }
}

/// A deterministic xorshift generator for the fuzz-style tests.
struct Noise(u64);

impl Noise {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn word(&mut self) -> u32 {
        #[allow(clippy::cast_possible_truncation)]
        let word = self.next() as u32;
        word
    }
}

#[test]
fn fuzz_random_headers_never_panic_and_every_trailer_is_bounded() {
    let mut noise = Noise(0x2545_F491_4F6C_DD1D);
    let bound = MAX_TRANSFER_BYTES + MAX_ISO_PACKETS as usize * USBIP_ISO_DESCRIPTOR_BYTES;
    let mut seen = [0_usize; 4];
    for round in 0..50_000_u32 {
        let mut header = [0_u8; USBIP_HEADER_BYTES];
        for chunk in header.chunks_exact_mut(4) {
            chunk.copy_from_slice(&noise.word().to_be_bytes());
        }
        // Steer half the rounds towards plausible submits.
        if round % 2 == 0 {
            put_be(&mut header, 0, CMD_SUBMIT);
            put_be(&mut header, 12, noise.word() % 2);
            put_be(&mut header, 16, noise.word() % 16);
            put_be(&mut header, 24, noise.word() % 256);
            let packets = [0, u32::MAX, noise.word() % 8, noise.word()][round as usize / 2 % 4];
            put_be(&mut header, 32, packets);
            if round % 4 == 0 {
                put_be(&mut header, 20, noise.word() & UsbipTransferFlags::DEFINED);
            }
        } else if round % 4 == 1 {
            put_be(&mut header, 0, CMD_UNLINK);
        }
        let mut state = UsbipServerState::default();
        match decode_command(&header) {
            Ok(UsbipCommand::Submit(submit)) => {
                seen[0] += 1;
                assert!(submit.length <= MAX_TRANSFER_BYTES);
                assert_eq!(
                    submit.transfer_flags.bits() & !UsbipTransferFlags::DEFINED,
                    0
                );
                state.submit(&submit).unwrap();
            }
            Ok(UsbipCommand::Refused(refusal)) => {
                seen[1] += 1;
                assert!(refusal.trailing_bytes() <= bound);
                let trailing = vec![0; refusal.trailing_bytes()];
                let pdu = state.refuse(&refusal, &trailing).unwrap();
                assert!(pdu.len() <= USBIP_HEADER_BYTES + bound);
            }
            Ok(UsbipCommand::PortReset { seqnum }) => {
                state.answer_port_reset(seqnum).unwrap();
            }
            Ok(UsbipCommand::Unlink { .. }) => seen[2] += 1,
            Err(_) => seen[3] += 1,
        }
    }
    assert!(seen.iter().all(|count| *count > 100), "{seen:?}");
}

#[test]
fn an_isochronous_in_is_refused_at_any_length_and_only_its_packet_count_is_fatal() {
    // A high-speed isochronous IN of 96 KiB: no payload follows, only the
    // descriptors, and the reply carries none of it.
    let large = 96 * 1024;
    let iso = refused(&submit_header(50, DIRECTION_IN, 3, large, 32, [0; 8]));
    assert_eq!(iso.reason, UsbipSubmitRefusal::Isochronous { packets: 32 });
    assert_eq!(iso.trailing_bytes(), 32 * USBIP_ISO_DESCRIPTOR_BYTES);
    let mut state = UsbipServerState::default();
    let pdu = state
        .refuse(&iso, &[0; 32 * USBIP_ISO_DESCRIPTOR_BYTES])
        .unwrap();
    assert_eq!(word(&pdu, 24), 0, "actual_length");
    assert_eq!(word(&pdu, 32), 32);
    let refused_any = refused(&submit_header(51, DIRECTION_IN, 3, u32::MAX, 1, [0; 8]));
    assert_eq!(refused_any.trailing_bytes(), USBIP_ISO_DESCRIPTOR_BYTES);
    // The connection goes on.
    state.submit(&submit(52)).unwrap();

    // More than MAX_ISO_PACKETS is fatal whatever the length or direction.
    for direction in [DIRECTION_IN, DIRECTION_OUT] {
        for length in [0, 8, large] {
            assert_eq!(
                decode_command(&submit_header(
                    53,
                    direction,
                    3,
                    length,
                    MAX_ISO_PACKETS + 1,
                    [0; 8]
                )),
                Err(UsbipError::TooManyIsoPackets(MAX_ISO_PACKETS + 1))
            );
        }
    }
    let at_cap = refused(&submit_header(
        54,
        DIRECTION_IN,
        3,
        large,
        MAX_ISO_PACKETS,
        [0; 8],
    ));
    assert_eq!(
        at_cap.trailing_bytes(),
        MAX_ISO_PACKETS as usize * USBIP_ISO_DESCRIPTOR_BYTES
    );
}

#[test]
fn an_isochronous_out_over_the_payload_bound_ends_the_connection() {
    let at_bound = u32::try_from(MAX_TRANSFER_BYTES).unwrap();
    let refused_out = refused(&submit_header(60, DIRECTION_OUT, 3, at_bound, 4, [0; 8]));
    assert_eq!(
        refused_out.trailing_bytes(),
        MAX_TRANSFER_BYTES + 4 * USBIP_ISO_DESCRIPTOR_BYTES
    );
    assert_eq!(
        decode_command(&submit_header(
            61,
            DIRECTION_OUT,
            3,
            at_bound + 1,
            4,
            [0; 8]
        )),
        Err(UsbipError::TransferTooLarge(at_bound + 1))
    );
}
