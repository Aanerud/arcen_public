// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use super::*;
use crate::{USBIP_HEADER_BYTES, decode_command};

fn cmd_submit(seqnum: u32, direction: u32, ep: u32, length: u32, setup: [u8; 8]) -> Vec<u8> {
    let mut pdu = vec![0_u8; USBIP_HEADER_BYTES];
    pdu[0..4].copy_from_slice(&1_u32.to_be_bytes());
    pdu[4..8].copy_from_slice(&seqnum.to_be_bytes());
    pdu[12..16].copy_from_slice(&direction.to_be_bytes());
    pdu[16..20].copy_from_slice(&ep.to_be_bytes());
    pdu[24..28].copy_from_slice(&length.to_be_bytes());
    pdu[40..48].copy_from_slice(&setup);
    pdu
}

fn cmd_unlink(seqnum: u32, target: u32) -> Vec<u8> {
    let mut pdu = vec![0_u8; USBIP_HEADER_BYTES];
    pdu[0..4].copy_from_slice(&2_u32.to_be_bytes());
    pdu[4..8].copy_from_slice(&seqnum.to_be_bytes());
    pdu[20..24].copy_from_slice(&target.to_be_bytes());
    pdu
}

/// Feeds one PDU (header plus trailing bytes) the way an adapter reads it.
fn feed(bridge: &mut UsbipUrbBridge, pdu: &[u8]) -> Vec<UsbipBridgeStep> {
    let header: [u8; USBIP_HEADER_BYTES] = pdu[..USBIP_HEADER_BYTES].try_into().unwrap();
    let command = decode_command(&header).unwrap();
    let trailing = &pdu[USBIP_HEADER_BYTES..];
    assert_eq!(UsbipUrbBridge::trailing_bytes(&command), trailing.len());
    bridge.command(command, trailing).unwrap()
}

fn submitted(steps: &[UsbipBridgeStep]) -> BridgedSubmit {
    match steps {
        [UsbipBridgeStep::ToDeck(submit)] => submit.clone(),
        other => panic!("expected one submit, got {other:?}"),
    }
}

fn word(pdu: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(pdu[offset..offset + 4].try_into().unwrap())
}

#[allow(clippy::cast_possible_wrap)]
fn status(pdu: &[u8]) -> i32 {
    word(pdu, 20) as i32
}

#[test]
fn a_control_in_goes_to_the_deck_and_its_answer_back_once() {
    let mut bridge = UsbipUrbBridge::new(UsbipServerState::default());
    let get_device = [0x80, 6, 0, 1, 0, 0, 18, 0];
    let submit = submitted(&feed(&mut bridge, &cmd_submit(7, 1, 0, 18, get_device)));
    assert_eq!(submit.kind, TransferKind::Control);
    assert_eq!(submit.endpoint, EndpointAddress(0x80));
    assert_eq!(submit.declared_length, 18);
    assert_eq!(submit.setup.map(|setup| setup.request), Some(6));
    assert_eq!(bridge.in_flight(), 1);

    let pdu = bridge
        .completion(submit.urb_id, UrbStatus::Success, 0, &[0x12, 0x01])
        .unwrap()
        .expect("a reply");
    assert_eq!((word(&pdu, 0), word(&pdu, 4), status(&pdu)), (3, 7, 0));
    assert_eq!(&pdu[USBIP_HEADER_BYTES..], &[0x12, 0x01]);
    assert_eq!(bridge.in_flight(), 0);
    // A second answer would reach the host twice: it ends the device.
    assert_eq!(
        bridge.completion(submit.urb_id, UrbStatus::Success, 0, &[]),
        Err(UsbipBridgeError::UnknownCompletion(submit.urb_id))
    );
}

#[test]
fn an_interrupt_out_carries_its_payload_and_a_stall_is_linux_epipe() {
    let mut bridge = UsbipUrbBridge::new(UsbipServerState::default());
    let mut out = cmd_submit(2, 0, 2, 4, [0; 8]);
    out.extend_from_slice(&[9, 8, 7, 6]);
    let submit = submitted(&feed(&mut bridge, &out));
    assert_eq!(submit.kind, TransferKind::Interrupt);
    assert_eq!(submit.setup, None);
    assert_eq!(submit.out, vec![9, 8, 7, 6]);
    let pdu = bridge
        .completion(submit.urb_id, UrbStatus::Stall, 0, &[])
        .unwrap()
        .unwrap();
    assert_eq!(status(&pdu), -linux_errno::EPIPE);
}

#[test]
fn an_unlink_cancels_at_the_deck_and_its_late_answers_never_reach_the_client() {
    let mut bridge = UsbipUrbBridge::new(UsbipServerState::default());
    let submit = submitted(&feed(&mut bridge, &cmd_submit(5, 1, 1, 8, [0; 8])));
    let steps = feed(&mut bridge, &cmd_unlink(6, 5));
    let [
        UsbipBridgeStep::CancelToDeck(cancelled),
        UsbipBridgeStep::ToHost(pdu),
    ] = &steps[..]
    else {
        panic!("{steps:?}");
    };
    assert_eq!(*cancelled, submit.urb_id);
    assert_eq!((word(pdu, 0), word(pdu, 4)), (4, 6));
    assert_eq!(status(pdu), -linux_errno::ECONNRESET);
    // The data answer that crossed the cancel, then the cancel's own.
    for _ in 0..2 {
        assert_eq!(
            bridge.completion(submit.urb_id, UrbStatus::Success, 0, &[1; 8]),
            Ok(None)
        );
    }
    assert!(
        bridge
            .completion(submit.urb_id, UrbStatus::Cancelled, 0, &[])
            .is_err()
    );
    // An unlink of an URB already answered gets status 0 by itself.
    let steps = feed(&mut bridge, &cmd_unlink(8, 5));
    let [UsbipBridgeStep::ToHost(pdu)] = &steps[..] else {
        panic!("{steps:?}");
    };
    assert_eq!(status(pdu), 0);
}

#[test]
fn an_isochronous_submit_is_refused_alone_and_the_next_urb_goes_on() {
    let mut bridge = UsbipUrbBridge::new(UsbipServerState::default());
    let mut iso = cmd_submit(1, 1, 1, 8, [0; 8]);
    iso[32..36].copy_from_slice(&1_u32.to_be_bytes());
    iso.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0]);
    let steps = feed(&mut bridge, &iso);
    assert!(matches!(
        &steps[..],
        [UsbipBridgeStep::ToHost(_), UsbipBridgeStep::Refused(_)]
    ));
    assert_eq!(bridge.in_flight(), 0);
    submitted(&feed(&mut bridge, &cmd_submit(2, 1, 1, 8, [0; 8])));
}

#[test]
fn an_answer_longer_than_the_clients_buffer_fails_the_urb_not_the_connection() {
    let mut bridge = UsbipUrbBridge::new(UsbipServerState::default());
    let submit = submitted(&feed(&mut bridge, &cmd_submit(9, 1, 1, 4, [0; 8])));
    let pdu = bridge
        .completion(submit.urb_id, UrbStatus::Success, 0, &[0; 5])
        .unwrap()
        .unwrap();
    assert_eq!(status(&pdu), -linux_errno::EOVERFLOW);
    assert_eq!(word(&pdu, 24), 0);
}

#[test]
fn the_wrong_number_of_trailing_bytes_ends_the_device() {
    let mut bridge = UsbipUrbBridge::new(UsbipServerState::default());
    let header: [u8; USBIP_HEADER_BYTES] = cmd_submit(3, 0, 2, 4, [0; 8]).try_into().unwrap();
    let command = decode_command(&header).unwrap();
    assert_eq!(
        bridge.command(command, &[1, 2]),
        Err(UsbipBridgeError::Trailing {
            expected: 4,
            actual: 2
        })
    );
}
