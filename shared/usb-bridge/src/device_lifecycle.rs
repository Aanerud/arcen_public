// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! One connection's forwarded devices on a Pier, each with its own
//! lifecycle (ADR 0030, design §5.1): attached at any time after the hello,
//! given back by the Deck, or stopped by the Pier, while every other device
//! goes on. Sans-I/O: a Pier adapter holds its platform's bridge in `B`,
//! starts and ends bridges, and sends the records; this decides which
//! handle is in use, what a give-back during an attach means, how many
//! devices count against the administrator's bound, which devices were
//! refused on this connection, and when a device's input may reach the
//! host kernel ([`InputGate`]).

use std::collections::BTreeSet;
use std::fmt::{Display, Formatter};

use crate::{
    AttachmentGeneration, EndpointAddress, HostCompletion, HostUrbLedger, LedgerError,
    MAX_IN_FLIGHT_URBS, TransferDirection, TransferKind, UrbId,
};

/// Why an attach is refused before any bridge is started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachRefusal {
    /// The handle is attached, or attaching, on this connection already.
    HandleInUse(u16),
    /// A device with these ids was refused on this connection after it
    /// attached (its nodes did not prove, or it contradicted what was
    /// admitted): it is not attached again until the next connection.
    RefusedEarlier { vendor_id: u16, product_id: u16 },
}

impl Display for AttachRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HandleInUse(handle) => write!(
                formatter,
                "device {handle} is attached already on this connection"
            ),
            Self::RefusedEarlier {
                vendor_id,
                product_id,
            } => write!(
                formatter,
                "device {vendor_id:04x}:{product_id:04x} was refused on this connection already; \
                 reconnect to try it again"
            ),
        }
    }
}

impl std::error::Error for AttachRefusal {}

/// What a finished attach comes to.
#[derive(Debug, PartialEq, Eq)]
pub enum AttachFinish<B> {
    /// Keep it: answer `attached`, then [`PierDevices::insert`] it, so the
    /// answer precedes its first URB.
    Keep(B),
    /// The Deck gave it back while it was attaching: end it and answer
    /// that it was given back.
    GivenBack(B),
    /// It did not attach: answer the refusal.
    Failed(String),
}

/// What a give-back comes to.
#[derive(Debug, PartialEq, Eq)]
pub enum DetachOutcome<B> {
    /// End it and answer that it was given back.
    Detached(B),
    /// It is still attaching; it is ended the moment it finishes.
    WhenAttached,
    /// No such device on this connection: nothing to do.
    Unknown,
}

/// One connection's forwarded devices.
#[derive(Debug)]
pub struct PierDevices<B> {
    attached: Vec<(u16, B)>,
    attaching: BTreeSet<u16>,
    given_back: BTreeSet<u16>,
    /// Devices on the connection that are not forwarded ones (the hello's
    /// tablet), counted against the administrator's bound.
    others: usize,
    /// Ids refused after they attached, remembered for the connection.
    refused: BTreeSet<(u16, u16)>,
}

impl<B> PierDevices<B> {
    /// A connection already carrying `others` devices that are not
    /// forwarded ones.
    #[must_use]
    pub const fn new(others: usize) -> Self {
        Self {
            attached: Vec::new(),
            attaching: BTreeSet::new(),
            given_back: BTreeSet::new(),
            others,
            refused: BTreeSet::new(),
        }
    }

    /// Whether any device is attached or attaching.
    #[must_use]
    pub fn active(&self) -> bool {
        !self.attached.is_empty() || !self.attaching.is_empty()
    }

    /// How many devices count against the bound now (attached, attaching
    /// and the others): the `attached` of
    /// [`crate::ForwardRequest`].
    #[must_use]
    pub fn counted(&self) -> usize {
        self.attached.len() + self.attaching.len() + self.others
    }

    /// The hello's tablet stopped: it no longer counts.
    pub fn other_ended(&mut self) {
        self.others = self.others.saturating_sub(1);
    }

    /// Checks `handle` may be attached as the device with these ids
    /// (`hello` says whether it is the hello's device, which may not be when
    /// a tablet holds it).
    ///
    /// # Errors
    ///
    /// [`AttachRefusal::HandleInUse`], or [`AttachRefusal::RefusedEarlier`]
    /// for ids refused on this connection.
    pub fn check(
        &self,
        handle: u16,
        hello: bool,
        vendor_id: u16,
        product_id: u16,
    ) -> Result<(), AttachRefusal> {
        if self.attached.iter().any(|(held, _)| *held == handle)
            || self.attaching.contains(&handle)
            || (hello && self.others > 0)
        {
            return Err(AttachRefusal::HandleInUse(handle));
        }
        if self.refused.contains(&(vendor_id, product_id)) {
            return Err(AttachRefusal::RefusedEarlier {
                vendor_id,
                product_id,
            });
        }
        Ok(())
    }

    /// Remembers that the device with these ids was refused after it
    /// attached. The ids, not the serial number: the Deck chooses the
    /// serial number, so a refused device is not attached again under
    /// another one.
    pub fn remember_refusal(&mut self, vendor_id: u16, product_id: u16) {
        self.refused.insert((vendor_id, product_id));
    }

    /// Marks `handle` attaching (after [`Self::check`] and admission).
    pub fn begin(&mut self, handle: u16) {
        self.attaching.insert(handle);
    }

    /// An attach of `handle` finished with `result`.
    pub fn finish(&mut self, handle: u16, result: Result<B, String>) -> AttachFinish<B> {
        self.attaching.remove(&handle);
        let given_back = self.given_back.remove(&handle);
        match result {
            Ok(bridge) if given_back => AttachFinish::GivenBack(bridge),
            Ok(bridge) => AttachFinish::Keep(bridge),
            Err(reason) => AttachFinish::Failed(reason),
        }
    }

    /// Adds an attached device (after its answer went out).
    pub fn insert(&mut self, handle: u16, bridge: B) {
        self.attached.push((handle, bridge));
    }

    /// The Deck gives `handle` back.
    pub fn detach(&mut self, handle: u16) -> DetachOutcome<B> {
        if self.attaching.contains(&handle) {
            self.given_back.insert(handle);
            return DetachOutcome::WhenAttached;
        }
        self.remove(handle)
            .map_or(DetachOutcome::Unknown, DetachOutcome::Detached)
    }

    /// Takes `handle` out (the Pier stops it).
    pub fn remove(&mut self, handle: u16) -> Option<B> {
        let index = self.attached.iter().position(|(held, _)| *held == handle)?;
        Some(self.attached.remove(index).1)
    }

    /// The attached device of `handle`.
    pub fn get_mut(&mut self, handle: u16) -> Option<&mut B> {
        self.attached
            .iter_mut()
            .find(|(held, _)| *held == handle)
            .map(|(_, bridge)| bridge)
    }

    /// Every attached device, with its handle.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (u16, &mut B)> {
        self.attached
            .iter_mut()
            .map(|(handle, bridge)| (*handle, bridge))
    }

    /// Every attached device, with its handle.
    pub fn iter(&self) -> impl Iterator<Item = (u16, &B)> {
        self.attached
            .iter()
            .map(|(handle, bridge)| (*handle, bridge))
    }

    /// Every attached device, out of the set; attaches still running are
    /// forgotten (their bridges end with their tasks).
    pub fn drain(&mut self) -> Vec<(u16, B)> {
        self.attaching.clear();
        self.given_back.clear();
        std::mem::take(&mut self.attached)
    }
}

/// What a completion from the Deck comes to at a device's [`InputGate`].
#[derive(Debug, PartialEq, Eq)]
pub enum GateStep {
    /// Pass it to the host now.
    Pass(Vec<u8>),
    /// Held: an input report, kept from the host until the proof passes.
    Held,
    /// The device stops: it broke the transfer rules, or held too much.
    Refused(GateRefusal),
}

/// Why an [`InputGate`] stops a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateRefusal {
    /// More input reports than are held before the proof.
    Overflow,
    /// A second completion for a held input report.
    DuplicateHeld(UrbId),
    /// A completion for a transfer the host never sent, or one answered
    /// already.
    Unknown(UrbId),
    /// The host's transfers broke the ledger's bounds.
    Ledger(LedgerError),
}

impl Display for GateRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Overflow => formatter
                .write_str("it sent more input reports than are held before its nodes were proved"),
            Self::DuplicateHeld(id) => write!(
                formatter,
                "it answered held input report {} twice before its nodes were proved",
                id.get()
            ),
            Self::Unknown(id) => write!(
                formatter,
                "it answered transfer {}, which the host has not sent or was answered already",
                id.get()
            ),
            Self::Ledger(error) => write!(formatter, "its transfers broke a bound: {error}"),
        }
    }
}

/// What a transfer in flight carries, for the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Carries {
    /// Interrupt IN: the device's input reports.
    Input,
    Other,
}

/// Keeps a forwarded device's input from the host kernel until its nodes are
/// proved (`arcen_usb_bridge::bridge_seat::prove_forwarded`): while the
/// proof runs, the completion of every interrupt IN transfer (the device's
/// input reports) is held, not passed with no data; control and
/// enumeration traffic passes, so the host's drivers bind and its nodes
/// appear. Once proved, the held completions go to the host in order; when
/// refused, they are dropped and never reach it. A device whose drivers make
/// a keyboard of its reports therefore never types one key.
///
/// Every transfer is followed from the host's submit to its one answer
/// ([`HostUrbLedger`], the helper's own rules): a second answer to a held
/// report, or an answer to a transfer the host never sent or that was
/// answered already, stops the device, so no copy of a held report slips
/// past the gate.
#[derive(Debug, Default)]
pub struct InputGate {
    proved: bool,
    ledger: HostUrbLedger<Carries>,
    /// Held input reports, in order, each with whether the host cancelled
    /// it since (its helper then drops it when released).
    held: Vec<(UrbId, Vec<u8>, bool)>,
}

impl InputGate {
    /// A gate for a device not proved yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the device's nodes are proved.
    #[must_use]
    pub const fn proved(&self) -> bool {
        self.proved
    }

    /// The host submitted `urb_id` to `endpoint` as a `kind` transfer.
    ///
    /// # Errors
    ///
    /// [`GateRefusal::Ledger`] for a duplicate id or past the bound.
    pub fn submitted(
        &mut self,
        urb_id: UrbId,
        endpoint: EndpointAddress,
        kind: TransferKind,
    ) -> Result<(), GateRefusal> {
        let carries =
            if kind == TransferKind::Interrupt && endpoint.direction() == TransferDirection::In {
                Carries::Input
            } else {
                Carries::Other
            };
        self.ledger
            .submit(urb_id, carries)
            .map_err(GateRefusal::Ledger)
    }

    /// The host cancelled `urb_id`: its late answers are owed, never given
    /// back (the helper drops them as well), as many as the helper's ledger
    /// owes and for no longer than it remembers them.
    pub fn cancelled(&mut self, urb_id: UrbId) {
        if self.ledger.cancel(urb_id).is_some() {
            return;
        }
        // Answered here before the cancel was seen (held, or passed to the
        // helper, which cancelled it first): one more answer is owed.
        if let Some(held) = self.held.iter_mut().find(|(held, ..)| *held == urb_id) {
            held.2 = true;
        }
        self.ledger.owe(urb_id, 1);
    }

    /// The Deck completed `urb_id` with `frame`.
    pub fn completed(&mut self, urb_id: UrbId, frame: Vec<u8>) -> GateStep {
        // A held report's only further answer is the one its cancel owes.
        if self
            .held
            .iter()
            .any(|(held, _, cancelled)| *held == urb_id && !cancelled)
        {
            return GateStep::Refused(GateRefusal::DuplicateHeld(urb_id));
        }
        match self.ledger.complete(urb_id) {
            Err(_) => GateStep::Refused(GateRefusal::Unknown(urb_id)),
            Ok(HostCompletion::AfterCancel) => GateStep::Pass(frame),
            Ok(HostCompletion::Live(carries)) => {
                if self.proved || carries == Carries::Other {
                    return GateStep::Pass(frame);
                }
                if self.held.len() >= MAX_IN_FLIGHT_URBS {
                    return GateStep::Refused(GateRefusal::Overflow);
                }
                self.held.push((urb_id, frame, false));
                GateStep::Held
            }
        }
    }

    /// The proof passed: the held completions, in order, for the host.
    pub fn prove(&mut self) -> Vec<Vec<u8>> {
        self.proved = true;
        std::mem::take(&mut self.held)
            .into_iter()
            .map(|(_, frame, _)| frame)
            .collect()
    }

    /// The proof failed: the held completions are dropped; how many.
    pub fn refuse(&mut self) -> usize {
        let dropped = self.held.len();
        self.held.clear();
        dropped
    }

    /// Completions held now.
    #[must_use]
    pub fn held(&self) -> usize {
        self.held.len()
    }
}

/// Where a completion from the Deck goes on a Pier that carries the
/// hello's tablet beside forwarded devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionRoute {
    /// The hello tablet's bridge: its generation, or one that does not
    /// decode (an older Deck; the tablet's bridge refuses a malformed one).
    Tablet,
    /// A forwarded device's, or a device's that is gone: never the tablet's
    /// bridge, which would end on a generation it does not own.
    Forwarded(AttachmentGeneration),
    /// No bridge takes it.
    Drop,
}

/// The route of a completion carrying `generation` (`None`: it does not
/// decode) while the hello tablet's bridge has `tablet`.
#[must_use]
pub fn completion_route(
    generation: Option<AttachmentGeneration>,
    tablet: Option<AttachmentGeneration>,
) -> CompletionRoute {
    match (generation, tablet) {
        (Some(generation), Some(tablet)) if generation == tablet => CompletionRoute::Tablet,
        (Some(generation), _) => CompletionRoute::Forwarded(generation),
        (None, Some(_)) => CompletionRoute::Tablet,
        (None, None) => CompletionRoute::Drop,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU32;

    fn urb(id: u32) -> UrbId {
        UrbId::new(NonZeroU32::new(id).unwrap())
    }

    fn input(gate: &mut InputGate, id: u32) {
        gate.submitted(urb(id), EndpointAddress(0x81), TransferKind::Interrupt)
            .unwrap();
    }

    #[test]
    fn input_reports_wait_for_the_proof_and_a_refusal_drops_them() {
        let mut gate = InputGate::new();
        gate.submitted(urb(1), EndpointAddress(0x00), TransferKind::Control)
            .unwrap();
        input(&mut gate, 2);
        gate.submitted(urb(3), EndpointAddress(0x02), TransferKind::Interrupt)
            .unwrap();
        // Enumeration and output reports pass; the input report waits.
        assert_eq!(gate.completed(urb(1), vec![1]), GateStep::Pass(vec![1]));
        assert_eq!(gate.completed(urb(2), vec![2]), GateStep::Held);
        assert_eq!(gate.completed(urb(3), vec![3]), GateStep::Pass(vec![3]));
        assert_eq!(gate.held(), 1);
        // A node set that grew a keyboard: refused, nothing reached the host.
        assert_eq!(gate.refuse(), 1);
        assert_eq!(gate.held(), 0);
        assert!(!gate.proved());

        // A device that proves gets its held reports in order, then live.
        let mut gate = InputGate::new();
        for id in [4, 5] {
            input(&mut gate, id);
            assert_eq!(gate.completed(urb(id), vec![id as u8]), GateStep::Held);
        }
        assert_eq!(gate.prove(), [vec![4], vec![5]]);
        input(&mut gate, 6);
        assert_eq!(gate.completed(urb(6), vec![6]), GateStep::Pass(vec![6]));
    }

    #[test]
    fn a_second_answer_to_a_held_report_or_to_no_transfer_stops_the_device() {
        let mut gate = InputGate::new();
        input(&mut gate, 1);
        assert_eq!(gate.completed(urb(1), vec![1]), GateStep::Held);
        // The same report again: it would reach the host, so it stops.
        assert_eq!(
            gate.completed(urb(1), vec![1]),
            GateStep::Refused(GateRefusal::DuplicateHeld(urb(1)))
        );
        // A transfer the host never sent.
        assert_eq!(
            gate.completed(urb(7), vec![7]),
            GateStep::Refused(GateRefusal::Unknown(urb(7)))
        );
        // Answered already, after the proof.
        let mut gate = InputGate::new();
        gate.prove();
        input(&mut gate, 2);
        assert_eq!(gate.completed(urb(2), vec![2]), GateStep::Pass(vec![2]));
        assert_eq!(
            gate.completed(urb(2), vec![2]),
            GateStep::Refused(GateRefusal::Unknown(urb(2)))
        );
    }

    #[test]
    fn a_cancelled_reports_late_answers_are_owed_not_refused() {
        let mut gate = InputGate::new();
        // Cancelled while in flight: both crossing answers pass to the
        // helper, which gives neither back.
        input(&mut gate, 1);
        gate.cancelled(urb(1));
        assert_eq!(gate.completed(urb(1), vec![1]), GateStep::Pass(vec![1]));
        assert_eq!(gate.completed(urb(1), vec![1]), GateStep::Pass(vec![1]));
        assert!(matches!(
            gate.completed(urb(1), vec![1]),
            GateStep::Refused(GateRefusal::Unknown(_))
        ));
        // Held, then cancelled: the cancel's answer is owed and passes (the
        // helper drops it), the held one is still released to the helper,
        // which drops it too, and a third answer stops the device.
        input(&mut gate, 2);
        assert_eq!(gate.completed(urb(2), vec![2]), GateStep::Held);
        gate.cancelled(urb(2));
        assert_eq!(gate.completed(urb(2), vec![9]), GateStep::Pass(vec![9]));
        assert!(matches!(
            gate.completed(urb(2), vec![9]),
            GateStep::Refused(GateRefusal::Unknown(_))
        ));
        assert_eq!(gate.prove(), [vec![2]]);
    }

    #[test]
    fn a_thousand_cancels_answered_once_each_never_stop_the_gate() {
        let mut gate = InputGate::new();
        for n in 1..=1_000 {
            input(&mut gate, n);
            gate.cancelled(urb(n));
            assert_eq!(gate.completed(urb(n), vec![1]), GateStep::Pass(vec![1]));
        }
        // The oldest is forgotten: a stray answer for it is refused.
        assert_eq!(
            gate.completed(urb(1), Vec::new()),
            GateStep::Refused(GateRefusal::Unknown(urb(1)))
        );
    }

    /// One Deck answer through the gate, then (when it passes) through the
    /// helper's ledger: a cancelled URB is never given back.
    fn deliver(gate: &mut InputGate, helper: &mut HostUrbLedger<u32>, n: u32) {
        match gate.completed(urb(n), Vec::new()) {
            GateStep::Pass(_) => {
                assert_eq!(helper.complete(urb(n)), Ok(HostCompletion::AfterCancel));
            }
            GateStep::Held => {}
            GateStep::Refused(refusal) => panic!("cycle {n}: {refusal}"),
        }
    }

    #[test]
    fn a_thousand_cancel_cycles_through_the_gate_and_the_helpers_ledger_never_stop_either() {
        let mut gate = InputGate::new();
        let mut helper = HostUrbLedger::<u32>::default();
        for n in 1..=1_000_u32 {
            if n == 100 {
                // The proof passes: the held answers go to the helper.
                let _released = gate.prove();
                for held in 1..100 {
                    if held % 3 == 2 {
                        assert_eq!(helper.complete(urb(held)), Ok(HostCompletion::AfterCancel));
                    }
                }
            }
            // The helper sends the submit; the gate sees it on its way.
            helper.submit(urb(n), n).unwrap();
            input(&mut gate, n);
            assert_eq!(helper.cancel(urb(n)), Some(n));
            match n % 3 {
                // The Deck answers the cancel once.
                0 => {
                    gate.cancelled(urb(n));
                    deliver(&mut gate, &mut helper, n);
                }
                // The data answer crossed the cancel, then its answer.
                1 => {
                    gate.cancelled(urb(n));
                    deliver(&mut gate, &mut helper, n);
                    deliver(&mut gate, &mut helper, n);
                }
                // The data answer reached the gate before the helper's cancel
                // did (held before the proof), then the cancel's answer.
                _ => {
                    deliver(&mut gate, &mut helper, n);
                    gate.cancelled(urb(n));
                    deliver(&mut gate, &mut helper, n);
                }
            }
            assert!(helper.is_empty());
            assert!(helper.owed() <= crate::MAX_CANCELLED_URBS);
        }
    }

    #[test]
    fn a_device_that_floods_the_gate_stops() {
        let mut gate = InputGate::new();
        for id in 1..=u32::try_from(MAX_IN_FLIGHT_URBS).unwrap() {
            input(&mut gate, id);
            assert_eq!(gate.completed(urb(id), Vec::new()), GateStep::Held);
        }
        // The host cannot have more in flight than the bound.
        assert_eq!(
            gate.submitted(urb(10_000), EndpointAddress(0x81), TransferKind::Interrupt),
            Ok(())
        );
        assert_eq!(
            gate.completed(urb(10_000), Vec::new()),
            GateStep::Refused(GateRefusal::Overflow)
        );
    }

    #[test]
    fn a_device_refused_after_it_attached_is_not_attached_again_on_the_connection() {
        let mut devices = PierDevices::<()>::new(0);
        devices.check(1, false, 0x046D, 0xC52B).unwrap();
        devices.remember_refusal(0x046D, 0xC52B);
        assert_eq!(
            devices.check(2, false, 0x046D, 0xC52B),
            Err(AttachRefusal::RefusedEarlier {
                vendor_id: 0x046D,
                product_id: 0xC52B
            })
        );
        assert!(devices.check(2, false, 0x046D, 0xC52C).is_ok());
    }

    #[test]
    fn each_device_attaches_and_goes_back_on_its_own() {
        let mut devices = PierDevices::<&str>::new(0);
        assert!(!devices.active());
        devices.check(1, false, 1, 1).unwrap();
        devices.begin(1);
        assert_eq!(
            devices.check(1, false, 1, 1),
            Err(AttachRefusal::HandleInUse(1))
        );
        devices.begin(2);
        assert_eq!(devices.counted(), 2);
        assert_eq!(devices.finish(1, Ok("panel")), AttachFinish::Keep("panel"));
        devices.insert(1, "panel");
        // Given back while it attaches: ended the moment it finishes.
        assert_eq!(devices.detach(2), DetachOutcome::WhenAttached);
        assert_eq!(devices.finish(2, Ok("pad")), AttachFinish::GivenBack("pad"));
        assert_eq!(devices.counted(), 1);
        // The panel stays while another fails to attach.
        devices.begin(3);
        assert_eq!(
            devices.finish(3, Err("denied".to_owned())),
            AttachFinish::Failed("denied".to_owned())
        );
        assert_eq!(
            devices.iter().map(|(handle, _)| handle).collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(devices.detach(1), DetachOutcome::Detached("panel"));
        assert_eq!(devices.detach(1), DetachOutcome::Unknown);
        assert!(!devices.active());
    }

    #[test]
    fn the_hellos_tablet_holds_handle_zero_and_counts_against_the_bound() {
        let mut devices = PierDevices::<()>::new(1);
        assert_eq!(
            devices.check(0, true, 1, 1),
            Err(AttachRefusal::HandleInUse(0))
        );
        assert_eq!(devices.counted(), 1);
        devices.other_ended();
        assert_eq!(devices.check(0, true, 1, 1), Ok(()));
        assert_eq!(devices.counted(), 0);
    }
}
