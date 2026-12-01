// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use super::*;
use arcen_protocol::FrameType;
use arcen_protocol::messages::UsbHidReportDescriptorMsg;
use arcen_usb_bridge::descriptor_fixtures::GAMEPAD;
use arcen_usb_bridge::{
    ControlDispatch, ControlResponse, EmulatedUsbFunction, GenericPenTablet, TransferKind, UrbId,
    UrbStatus, control_dispatch,
};
use std::num::NonZeroU64;

/// The Deck side for a plain game pad (the emulated generic tablet with a
/// game pad's report descriptor), without a network: control transfers are
/// answered at once, interrupt transfers are held until a test reports.
struct Deck {
    pad: GenericPenTablet,
    held: Vec<(AttachmentGeneration, UrbId)>,
}

impl Deck {
    fn new() -> Self {
        Self {
            pad: GenericPenTablet::with_descriptor(GAMEPAD),
            held: Vec::new(),
        }
    }

    fn claim(&self) -> AuthorizedForward {
        let facts = self.pad.captured_facts().unwrap();
        AuthorizedForward::new(&UsbHardDeviceMsg {
            vendor_id: facts.snapshot.id.vendor_id,
            product_id: facts.snapshot.id.product_id,
            bcd_device: facts.snapshot.id.bcd_device,
            device_class: facts.snapshot.device_class,
            speed: facts.speed,
            hid_report_descriptors: facts
                .report_descriptors
                .iter()
                .map(|r| UsbHidReportDescriptorMsg::new(r.interface, &r.descriptor))
                .collect(),
            serial_number: None,
        })
        .unwrap()
    }

    fn complete(
        generation: AttachmentGeneration,
        urb: UrbId,
        status: UrbStatus,
        data: &[u8],
    ) -> Vec<u8> {
        arcen_protocol::encode_usb_urb_complete(
            arcen_protocol::UsbUrbCompletionHeader {
                generation,
                urb_id: urb,
                status,
                actual_length: u32::try_from(data.len()).unwrap(),
            },
            data,
        )
        .unwrap()
    }

    /// Answers `frames` (and what they lead to) until only held transfers
    /// remain; returns the publish plan and device reports seen.
    fn run(
        &mut self,
        session: &mut ForwardedHidSession,
        frames: Vec<Vec<u8>>,
    ) -> (Option<Vec<BridgedHidDevice>>, Vec<(u8, Vec<u8>)>) {
        let mut pending = frames;
        let mut publish = None;
        let mut reports = Vec::new();
        while !pending.is_empty() {
            for frame in std::mem::take(&mut pending) {
                if frame.first() != Some(&(FrameType::UsbBridgeUrbSubmit as u8)) {
                    continue;
                }
                let (header, payload) = arcen_protocol::decode_usb_urb_submit(&frame).unwrap();
                if header.transfer_kind != TransferKind::Control {
                    self.held.push((header.generation, header.urb_id));
                    continue;
                }
                let setup = header.setup.unwrap();
                let response = match control_dispatch(setup, 1) {
                    ControlDispatch::Ack => ControlResponse::Ack,
                    ControlDispatch::Stall => ControlResponse::Stall,
                    _ => self.pad.control(setup, payload),
                };
                let (status, data) = match response {
                    ControlResponse::Ack => (UrbStatus::Success, Vec::new()),
                    ControlResponse::Data(mut data) => {
                        data.truncate(usize::from(setup.length));
                        (UrbStatus::Success, data)
                    }
                    ControlResponse::Stall => (UrbStatus::Stall, Vec::new()),
                };
                let done = Self::complete(header.generation, header.urb_id, status, &data);
                let step = session.on_deck_frame(&done, Instant::now()).unwrap();
                pending.extend(step.frames);
                publish = publish.or(step.publish);
                reports.extend(step.device_reports);
            }
        }
        (publish, reports)
    }

    /// The pad reports `report` on its held interrupt transfer.
    fn report(&mut self, session: &mut ForwardedHidSession, report: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let (generation, urb) = self.held.remove(0);
        let done = Self::complete(generation, urb, UrbStatus::Success, report);
        let step = session.on_deck_frame(&done, Instant::now()).unwrap();
        let (_, later) = self.run(session, step.frames);
        let mut reports = step.device_reports;
        reports.extend(later);
        reports
    }
}

#[test]
fn a_forwarded_pad_reports_to_its_published_device_only_after_the_hosts_check() {
    let mut deck = Deck::new();
    let generation = AttachmentGeneration::new(NonZeroU64::new(0x51).unwrap());
    let (mut session, first) = ForwardedHidSession::start(
        &deck.claim(),
        HidPublishPolicy::GameAndVendorOnly,
        generation,
        Instant::now(),
        None,
    )
    .unwrap();
    let (publish, early) = deck.run(&mut session, first.frames);
    let plan = publish.expect("the pad is published");
    assert_eq!(plan.len(), 1);
    assert_eq!(
        (plan[0].primary_usage_page, plan[0].primary_usage),
        (0x01, 0x05)
    );
    // While the host checks the drivers it bound, no interrupt transfer —
    // the only one that carries input — exists to report on.
    assert!(early.is_empty());
    assert!(deck.held.is_empty(), "no input transfer before the check");
    // The check passed: input starts.
    let step = session.devices_created(Instant::now()).unwrap();
    let (_, none) = deck.run(&mut session, step.frames);
    assert!(none.is_empty());
    assert_eq!(deck.held.len(), 1);
    assert_eq!(deck.report(&mut session, &[0x01; 6]), [(0, vec![0x01; 6])]);
    assert_eq!(deck.report(&mut session, &[0x02; 6]), [(0, vec![0x02; 6])]);
    // Ended by this host with the Deck still there: the outstanding
    // transfer is cancelled, once.
    let cancels = session.end();
    assert_eq!(cancels.len(), 1);
    assert_eq!(
        cancels[0].first(),
        Some(&(FrameType::UsbBridgeUrbCancel as u8))
    );
    assert!(session.end().is_empty());
}

#[test]
fn a_device_the_deck_released_ends_without_a_cancellation() {
    let mut deck = Deck::new();
    let generation = AttachmentGeneration::new(NonZeroU64::new(0x54).unwrap());
    let (mut session, first) = ForwardedHidSession::start(
        &deck.claim(),
        HidPublishPolicy::GameAndVendorOnly,
        generation,
        Instant::now(),
        None,
    )
    .unwrap();
    let (publish, _) = deck.run(&mut session, first.frames);
    assert!(publish.is_some());
    let step = session.devices_created(Instant::now()).unwrap();
    let _ = deck.run(&mut session, step.frames);
    assert_eq!(deck.held.len(), 1, "an input transfer is outstanding");
    // Given back by the Deck: the transfer ended there; nothing goes out
    // now, and nothing is left for a later end to cancel.
    session.released("given back to the Deck");
    assert!(session.end().is_empty());
}

#[test]
fn a_completion_for_another_device_ends_this_one() {
    let generation = AttachmentGeneration::new(NonZeroU64::new(0x52).unwrap());
    let (mut session, _) = ForwardedHidSession::start(
        &Deck::new().claim(),
        HidPublishPolicy::GameAndVendorOnly,
        generation,
        Instant::now(),
        None,
    )
    .unwrap();
    let stray = arcen_protocol::encode_usb_urb_complete(
        arcen_protocol::UsbUrbCompletionHeader {
            generation: AttachmentGeneration::new(NonZeroU64::new(0x53).unwrap()),
            urb_id: UrbId::new(std::num::NonZeroU32::MIN),
            status: UrbStatus::Success,
            actual_length: 0,
        },
        &[],
    )
    .unwrap();
    assert!(session.on_deck_frame(&stray, Instant::now()).is_err());
}
