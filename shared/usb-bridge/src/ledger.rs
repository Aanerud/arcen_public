// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use crate::{AttachmentGeneration, EndpointAddress, MAX_IN_FLIGHT_URBS, TransferKind, UrbId};
use std::collections::{BTreeMap, VecDeque};
use std::fmt::{Display, Formatter};

/// Metadata retained for one in-flight URB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UrbRecord {
    pub generation: AttachmentGeneration,
    pub endpoint: EndpointAddress,
    pub transfer_kind: TransferKind,
    pub declared_length: usize,
    pub deadline_millis: u32,
}

/// Bounded in-flight request ledger.
#[derive(Debug, Default)]
pub struct InFlightLedger {
    requests: BTreeMap<UrbId, UrbRecord>,
}

impl InFlightLedger {
    #[must_use]
    pub fn len(&self) -> usize {
        self.requests.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.requests.is_empty()
    }

    /// Whether `id` is in flight.
    #[must_use]
    pub fn contains(&self, id: UrbId) -> bool {
        self.requests.contains_key(&id)
    }

    /// Registers one unique bounded in-flight request.
    ///
    /// # Errors
    ///
    /// Returns [`LedgerError`] when the ledger is full or the ID exists.
    pub fn submit(&mut self, id: UrbId, record: UrbRecord) -> Result<(), LedgerError> {
        if self.requests.len() >= MAX_IN_FLIGHT_URBS {
            return Err(LedgerError::Capacity);
        }
        if self.requests.contains_key(&id) {
            return Err(LedgerError::Duplicate(id));
        }
        self.requests.insert(id, record);
        Ok(())
    }

    /// Removes one request in response to cancellation.
    ///
    /// # Errors
    ///
    /// Returns [`LedgerError`] for an unknown ID or stale generation.
    pub fn cancel(
        &mut self,
        generation: AttachmentGeneration,
        id: UrbId,
    ) -> Result<UrbRecord, LedgerError> {
        self.take_matching(generation, id)
    }

    /// Removes one completed request.
    ///
    /// # Errors
    ///
    /// Returns [`LedgerError`] for an unknown ID or stale generation.
    pub fn complete(
        &mut self,
        generation: AttachmentGeneration,
        id: UrbId,
    ) -> Result<UrbRecord, LedgerError> {
        self.take_matching(generation, id)
    }

    pub fn drain_generation(&mut self, generation: AttachmentGeneration) -> Vec<UrbRecord> {
        let ids: Vec<_> = self
            .requests
            .iter()
            .filter_map(|(id, record)| (record.generation == generation).then_some(*id))
            .collect();
        ids.into_iter()
            .filter_map(|id| self.requests.remove(&id))
            .collect()
    }

    fn take_matching(
        &mut self,
        generation: AttachmentGeneration,
        id: UrbId,
    ) -> Result<UrbRecord, LedgerError> {
        let Some(record) = self.requests.get(&id).copied() else {
            return Err(LedgerError::Unknown(id));
        };
        if record.generation != generation {
            return Err(LedgerError::StaleGeneration {
                expected: record.generation,
                actual: generation,
            });
        }
        self.requests.remove(&id).ok_or(LedgerError::Unknown(id))
    }
}

/// In-flight ledger rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerError {
    Capacity,
    Duplicate(UrbId),
    Unknown(UrbId),
    StaleGeneration {
        expected: AttachmentGeneration,
        actual: AttachmentGeneration,
    },
}

impl Display for LedgerError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capacity => formatter.write_str("in-flight URB limit reached"),
            Self::Duplicate(id) => write!(formatter, "duplicate URB id {}", id.get()),
            Self::Unknown(id) => write!(formatter, "unknown URB id {}", id.get()),
            Self::StaleGeneration { expected, actual } => write!(
                formatter,
                "stale attachment generation {actual}; expected {expected}"
            ),
        }
    }
}

impl std::error::Error for LedgerError {}

/// The completions a cancelled URB may still be answered with: the Deck's
/// answer to the submit and its answer to the cancel can cross.
pub const ANSWERS_AFTER_CANCEL: u8 = 2;

/// How many cancelled URBs a [`HostUrbLedger`] remembers answers for. A
/// Deck's exporter answers a cancel exactly once and drops the transfer's own
/// late answer, so most cancelled URBs never use their second answer; past
/// this many the oldest is forgotten, never failed on.
pub const MAX_CANCELLED_URBS: usize = MAX_IN_FLIGHT_URBS;

/// What a completion is to a [`HostUrbLedger`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostCompletion<T> {
    /// The answer to an URB in flight: it may go back to the host.
    Live(T),
    /// A late answer to an URB the host cancelled: owed, never given back.
    AfterCancel,
}

/// The host side's URBs sent to a Deck and not yet answered, with what each
/// cancelled one may still be answered with. A completion for an URB that
/// is neither (never submitted, or answered already) fails closed, so one
/// URB reaches the host at most once.
#[derive(Debug)]
pub struct HostUrbLedger<T> {
    live: BTreeMap<UrbId, T>,
    /// Cancelled URBs with the answers each may still get, oldest first.
    cancelled: VecDeque<(UrbId, u8)>,
}

impl<T> Default for HostUrbLedger<T> {
    fn default() -> Self {
        Self {
            live: BTreeMap::new(),
            cancelled: VecDeque::new(),
        }
    }
}

impl<T> HostUrbLedger<T> {
    /// URBs in flight.
    #[must_use]
    pub fn len(&self) -> usize {
        self.live.len()
    }

    /// Whether no URB is in flight.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.live.is_empty()
    }

    /// The first URB in flight whose value satisfies `predicate`.
    pub fn find(&self, mut predicate: impl FnMut(&T) -> bool) -> Option<UrbId> {
        self.live
            .iter()
            .find(|(_, value)| predicate(value))
            .map(|(id, _)| *id)
    }

    /// Registers one URB sent to the Deck.
    ///
    /// # Errors
    ///
    /// [`LedgerError::Duplicate`], or [`LedgerError::Capacity`] past
    /// [`MAX_IN_FLIGHT_URBS`].
    pub fn submit(&mut self, id: UrbId, value: T) -> Result<(), LedgerError> {
        if self.live.contains_key(&id) {
            return Err(LedgerError::Duplicate(id));
        }
        if self.live.len() >= MAX_IN_FLIGHT_URBS {
            return Err(LedgerError::Capacity);
        }
        self.live.insert(id, value);
        Ok(())
    }

    /// The host cancelled `id`: it leaves the flight, and up to
    /// [`ANSWERS_AFTER_CANCEL`] late answers are owed. `None` when it was
    /// not in flight.
    pub fn cancel(&mut self, id: UrbId) -> Option<T> {
        let value = self.live.remove(&id)?;
        self.owe(id, ANSWERS_AFTER_CANCEL);
        Some(value)
    }

    /// Owes `answers` late completions for a cancelled `id` that is no
    /// longer in flight here (an observer that saw its answer before the
    /// cancel). Past [`MAX_CANCELLED_URBS`] the oldest cancelled URB is
    /// forgotten: an answer for it is then refused as unknown, which fails
    /// closed. Nothing forgotten is ever given back, because a cancelled URB
    /// is not in flight and an attachment does not reuse an id.
    pub fn owe(&mut self, id: UrbId, answers: u8) {
        self.cancelled.retain(|(owed, _)| *owed != id);
        if answers == 0 {
            return;
        }
        if self.cancelled.len() >= MAX_CANCELLED_URBS {
            self.cancelled.pop_front();
        }
        self.cancelled.push_back((id, answers));
    }

    /// Cancelled URBs that may still be answered.
    #[must_use]
    pub fn owed(&self) -> usize {
        self.cancelled.len()
    }

    /// One completion for `id`.
    ///
    /// # Errors
    ///
    /// [`LedgerError::Unknown`] for an URB never submitted, answered
    /// already, cancelled and answered as often as it may be, or cancelled
    /// longer ago than the ledger remembers.
    pub fn complete(&mut self, id: UrbId) -> Result<HostCompletion<T>, LedgerError> {
        if let Some(value) = self.live.remove(&id) {
            return Ok(HostCompletion::Live(value));
        }
        let Some(index) = self.cancelled.iter().position(|(owed, _)| *owed == id) else {
            return Err(LedgerError::Unknown(id));
        };
        let remaining = &mut self.cancelled[index].1;
        *remaining = remaining.saturating_sub(1);
        if *remaining == 0 {
            self.cancelled.remove(index);
        }
        Ok(HostCompletion::AfterCancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::{NonZeroU32, NonZeroU64};

    fn generation(value: u64) -> AttachmentGeneration {
        AttachmentGeneration::new(NonZeroU64::new(value).unwrap())
    }

    fn id(value: u32) -> UrbId {
        UrbId::new(NonZeroU32::new(value).unwrap())
    }

    fn record() -> UrbRecord {
        UrbRecord {
            generation: generation(1),
            endpoint: EndpointAddress(0x81),
            transfer_kind: TransferKind::Interrupt,
            declared_length: 10,
            deadline_millis: 1_000,
        }
    }

    #[test]
    fn duplicate_and_stale_completion_fail_closed() {
        let mut ledger = InFlightLedger::default();
        ledger.submit(id(1), record()).unwrap();
        assert_eq!(
            ledger.submit(id(1), record()),
            Err(LedgerError::Duplicate(id(1)))
        );
        assert_eq!(
            ledger.complete(generation(2), id(1)),
            Err(LedgerError::StaleGeneration {
                expected: generation(1),
                actual: generation(2),
            })
        );
        assert_eq!(ledger.complete(generation(1), id(1)), Ok(record()));
        assert!(ledger.is_empty());
    }

    #[test]
    fn a_host_urb_is_answered_once_and_a_cancelled_one_at_most_twice_more() {
        let mut ledger = HostUrbLedger::<u64>::default();
        ledger.submit(id(1), 10).unwrap();
        assert_eq!(ledger.submit(id(1), 11), Err(LedgerError::Duplicate(id(1))));
        assert_eq!(ledger.find(|handle| *handle == 10), Some(id(1)));
        assert_eq!(ledger.complete(id(1)), Ok(HostCompletion::Live(10)));
        // Answered already, or never submitted: refused.
        assert_eq!(ledger.complete(id(1)), Err(LedgerError::Unknown(id(1))));
        assert_eq!(ledger.complete(id(9)), Err(LedgerError::Unknown(id(9))));
        ledger.submit(id(2), 20).unwrap();
        assert_eq!(ledger.cancel(id(2)), Some(20));
        assert_eq!(ledger.cancel(id(2)), None);
        assert_eq!(ledger.complete(id(2)), Ok(HostCompletion::AfterCancel));
        assert_eq!(ledger.complete(id(2)), Ok(HostCompletion::AfterCancel));
        assert_eq!(ledger.complete(id(2)), Err(LedgerError::Unknown(id(2))));
        ledger.owe(id(3), 1);
        assert_eq!(ledger.complete(id(3)), Ok(HostCompletion::AfterCancel));
        assert_eq!(ledger.complete(id(3)), Err(LedgerError::Unknown(id(3))));
        assert!(ledger.is_empty());
    }

    #[test]
    fn a_thousand_cancels_answered_once_each_leave_the_ledger_bounded() {
        // The Deck's exporter answers each cancel exactly once.
        let mut ledger = HostUrbLedger::<u64>::default();
        for n in 1..=1_000 {
            ledger.submit(id(n), u64::from(n)).unwrap();
            assert_eq!(ledger.cancel(id(n)), Some(u64::from(n)));
            assert_eq!(ledger.complete(id(n)), Ok(HostCompletion::AfterCancel));
            assert!(ledger.owed() <= MAX_CANCELLED_URBS);
        }
        assert_eq!(ledger.owed(), MAX_CANCELLED_URBS);
        // A recent one may still get its second answer; the oldest is
        // forgotten, and its answer is refused, never given back.
        assert_eq!(ledger.complete(id(1_000)), Ok(HostCompletion::AfterCancel));
        assert_eq!(ledger.complete(id(1)), Err(LedgerError::Unknown(id(1))));
        assert!(ledger.is_empty());
    }

    #[test]
    fn a_cancel_absorbs_a_late_data_answer_and_its_cancelled_answer_in_either_order() {
        let mut ledger = HostUrbLedger::<u64>::default();
        // The data answer crossed the cancel, then the cancel's answer.
        ledger.submit(id(1), 1).unwrap();
        ledger.cancel(id(1));
        assert_eq!(ledger.complete(id(1)), Ok(HostCompletion::AfterCancel));
        assert_eq!(ledger.complete(id(1)), Ok(HostCompletion::AfterCancel));
        assert_eq!(ledger.complete(id(1)), Err(LedgerError::Unknown(id(1))));
        // The cancel's answer, then a stray late one: absorbed once more,
        // then refused.
        ledger.submit(id(2), 2).unwrap();
        ledger.cancel(id(2));
        assert_eq!(ledger.complete(id(2)), Ok(HostCompletion::AfterCancel));
        assert_eq!(ledger.complete(id(2)), Ok(HostCompletion::AfterCancel));
        assert_eq!(ledger.complete(id(2)), Err(LedgerError::Unknown(id(2))));
        assert_eq!(ledger.owed(), 0);
    }
}
