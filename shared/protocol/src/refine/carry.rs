// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Pier's forwarding rule for video-lane refinement records (ADR 0016
//! R2: "the Pier's video queue never loses a fence"). Wire-level, so every
//! queue that may drop access units uses it: the Linux Pier's send queue,
//! the Windows agent's frame queue and the split Piers' lane relay
//! (`arcen-transport`, which does not depend on `arcen-media`).
//!
//! capenc writes a `RefineBarrier`/`RefineFence` immediately before the
//! access unit it describes. The Pier's send queue may drop or suppress
//! access units under pressure; their records must not be dropped with
//! them, or the Deck would keep showing refined blocks over content that
//! changed. A [`RefineVideoCarry`] keeps every record tagged with the
//! sequence number of its access unit; the video writer takes, before the
//! access unit `s` it actually sends, every record up to `s`, merged:
//!
//! - a barrier supersedes everything before it (the Deck starts over on
//!   it), so only the newest barrier and the fences after it survive;
//! - the fences after it collapse into one per identity (scope and grid),
//!   carrying the **union** of their invalidations and the newest fence
//!   number.
//!
//! Clearing a block early is the safe side (the Deck shows the lossy video
//! of the same content for a frame); clearing late never happens.
//!
//! The carry is bounded by count ([`MAX_CARRIED_RECORDS`]) and by bytes
//! ([`MAX_CARRIED_BYTES`]), and keeps only records that decode as a barrier
//! or a fence. When a record does not decode, or merging cannot meet a
//! bound, an invalidation would be lost. The carry then passes no fence
//! until the next barrier and owes the producer a refinement reset
//! ([`RefineVideoCarry::take_reset_request`]), so the Deck starts a new
//! generation instead of trusting one with a hole in it.

use super::{BlockRuns, RefineBarrier, RefineFence, RefineScope};
use crate::wire::FrameType;
use std::collections::{HashMap, VecDeque};

/// Records held at most. Beyond it the oldest half is merged into one
/// set filed under the **newest** of those access units, with the newest
/// fence number: the older access units then go out without a fence, and a
/// frame without a fence never shows refined tiles on the Deck, while every
/// invalidation keeps a fence number at least as new as its change (a lower
/// one would let a tile captured before the change pass the Deck's check).
/// If that is not enough, everything held is merged, and if the records
/// still cannot fit (more identities than records allowed), the carry gives
/// up and asks for a reset.
pub const MAX_CARRIED_RECORDS: usize = 512;

/// Bytes held at most. One valid fence may name every block of the largest
/// grid as its own run (about 8 MiB); merged, touching runs join, so a
/// fence for one grid is at most about 4 MiB. Beyond this bound, after
/// merging, each fence invalidates its whole grid instead, which is the
/// safe side.
pub const MAX_CARRIED_BYTES: usize = 16 * 1024 * 1024;

/// Video-lane refinement records waiting for their access unit.
#[derive(Debug, Default)]
pub struct RefineVideoCarry {
    entries: VecDeque<(u64, Vec<u8>)>,
    bytes: usize,
    merges: u64,
    rejected: u64,
    resets: u64,
    /// An invalidation was lost: no fence passes until a barrier.
    awaiting_barrier: bool,
    reset_owed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordKind {
    Barrier,
    Fence,
}

/// What `record` is, if it decodes as a video-lane refinement record.
fn classify(record: &[u8]) -> Option<RecordKind> {
    match record.first().copied() {
        Some(kind) if kind == FrameType::RefineBarrier as u8 => RefineBarrier::decode(record)
            .is_ok()
            .then_some(RecordKind::Barrier),
        Some(kind) if kind == FrameType::RefineFence as u8 => RefineFence::decode(record)
            .is_ok()
            .then_some(RecordKind::Fence),
        _ => None,
    }
}

impl RefineVideoCarry {
    /// An empty carry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that precede access unit `seq`, in capenc's order. Sequence
    /// numbers never decrease. A record that does not decode as a barrier or
    /// a fence is refused and costs the generation (see the module notes).
    pub fn push(&mut self, seq: u64, records: impl IntoIterator<Item = Vec<u8>>) {
        for record in records {
            match classify(&record) {
                Some(RecordKind::Barrier) => {
                    // A new generation: a reset not yet delivered is moot.
                    self.awaiting_barrier = false;
                    self.reset_owed = false;
                    self.keep(seq, record);
                }
                Some(RecordKind::Fence) if !self.awaiting_barrier => self.keep(seq, record),
                Some(RecordKind::Fence) => {}
                None => {
                    self.rejected += 1;
                    self.give_up_generation();
                }
            }
        }
        if self.over_bound() {
            self.compact();
        }
    }

    fn keep(&mut self, seq: u64, record: Vec<u8>) {
        self.bytes += record.len();
        self.entries.push_back((seq, record));
    }

    fn over_bound(&self) -> bool {
        self.entries.len() > MAX_CARRIED_RECORDS || self.bytes > MAX_CARRIED_BYTES
    }

    fn compact(&mut self) {
        self.merge_oldest(self.entries.len() / 2);
        if self.over_bound() {
            self.merge_oldest(self.entries.len());
        }
        if self.bytes > MAX_CARRIED_BYTES {
            for (_, record) in &mut self.entries {
                if let Some(whole) = whole_grid(record) {
                    *record = whole;
                }
            }
            self.bytes = self.entries.iter().map(|(_, record)| record.len()).sum();
        }
        if self.over_bound() {
            self.entries.clear();
            self.bytes = 0;
            self.give_up_generation();
        }
    }

    /// Merges the oldest `count` records in place, filed under the newest
    /// of their access units.
    fn merge_oldest(&mut self, count: usize) {
        if count < 2 {
            return;
        }
        let oldest: Vec<(u64, Vec<u8>)> = self.entries.drain(..count).collect();
        let last = oldest.last().map_or(0, |(seq, _)| *seq);
        let merged = merge(oldest.into_iter().map(|(_, record)| record).collect());
        for record in merged.into_iter().rev() {
            self.entries.push_front((last, record));
        }
        self.bytes = self.entries.iter().map(|(_, record)| record.len()).sum();
        self.merges += 1;
    }

    /// An invalidation is lost: the Deck must not trust the current
    /// generation, so nothing passes until the producer's next barrier.
    fn give_up_generation(&mut self) {
        if !self.awaiting_barrier {
            self.awaiting_barrier = true;
            self.reset_owed = true;
            self.resets += 1;
        }
    }

    /// The records to write before access unit `seq`: every record up to
    /// it, including those of access units that were dropped, merged.
    pub fn take_through(&mut self, seq: u64) -> Vec<Vec<u8>> {
        let count = self.entries.iter().take_while(|(at, _)| *at <= seq).count();
        if count == 0 {
            return Vec::new();
        }
        let records: Vec<Vec<u8>> = self
            .entries
            .drain(..count)
            .map(|(_, record)| record)
            .collect();
        self.bytes -= records.iter().map(Vec::len).sum::<usize>();
        if records.len() == 1 {
            return records;
        }
        merge(records)
    }

    /// Forgets everything (the queue was cleared for a new capture epoch).
    /// A reset already owed stays owed.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    /// Whether the producer must be asked for a refinement reset (a
    /// `refine_reset`): true once each time the carry gives a generation
    /// up, until the producer's next barrier.
    #[must_use]
    pub fn take_reset_request(&mut self) -> bool {
        std::mem::take(&mut self.reset_owed)
    }

    /// The reset taken with [`Self::take_reset_request`] could not be
    /// delivered (a full control mailbox): it is owed again, until a
    /// barrier makes it moot.
    pub fn reset_not_delivered(&mut self) {
        self.reset_owed = self.awaiting_barrier;
    }

    /// Records held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Bytes held.
    #[must_use]
    pub const fn carried_bytes(&self) -> usize {
        self.bytes
    }

    /// Whether nothing is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Times the bound forced an in-place merge.
    #[must_use]
    pub const fn overflow_merges(&self) -> u64 {
        self.merges
    }

    /// Records refused because they do not decode.
    #[must_use]
    pub const fn rejected_records(&self) -> u64 {
        self.rejected
    }

    /// Times the carry gave a generation up and owed a reset.
    #[must_use]
    pub const fn generations_given_up(&self) -> u64 {
        self.resets
    }
}

struct MergedFence {
    scope: RefineScope,
    block_count: u32,
    /// The fences' runs, unexpanded: memory follows the records' own size,
    /// never the grid a (possibly hostile) record claims.
    runs: Vec<(u32, u32)>,
    fence: u64,
}

impl MergedFence {
    fn finish(self) -> Vec<u8> {
        RefineFence {
            scope: self.scope,
            fence: self.fence,
            block_count: self.block_count,
            invalidated: union_runs(self.runs),
        }
        .encode()
    }
}

/// The fence in `record` invalidating its whole grid, if it names more
/// than one run.
fn whole_grid(record: &[u8]) -> Option<Vec<u8>> {
    let fence = RefineFence::decode(record).ok()?;
    if fence.invalidated.runs().len() <= 1 {
        return None;
    }
    Some(
        RefineFence {
            invalidated: BlockRuns::from_runs_unchecked(vec![(0, fence.block_count)]),
            ..fence
        }
        .encode(),
    )
}

/// The union of block runs: sorted, overlapping and touching runs joined.
fn union_runs(mut runs: Vec<(u32, u32)>) -> BlockRuns {
    runs.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::with_capacity(runs.len());
    for (start, len) in runs {
        let end = u64::from(start) + u64::from(len);
        match out.last_mut() {
            Some((last_start, last_len))
                if u64::from(start) <= u64::from(*last_start) + u64::from(*last_len) =>
            {
                let last_end = (u64::from(*last_start) + u64::from(*last_len)).max(end);
                *last_len = u32::try_from(last_end - u64::from(*last_start)).unwrap_or(u32::MAX);
            }
            _ => out.push((start, len)),
        }
    }
    BlockRuns::from_runs_unchecked(out)
}

/// Merges records in lane order: only the newest barrier and the fences
/// after it survive, the fences collapsed into one per identity (scope and
/// grid) with the union of their invalidations and the newest fence
/// number. Fences of different identities are independent on the Deck, so
/// the merge does not need them adjacent.
fn merge(records: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    // A barrier on the ordered lane makes everything before it moot.
    let start = records
        .iter()
        .rposition(|record| {
            record.first() == Some(&(FrameType::RefineBarrier as u8))
                && RefineBarrier::decode(record).is_ok()
        })
        .unwrap_or(0);
    let mut out = Vec::new();
    let mut fences: Vec<MergedFence> = Vec::new();
    let mut by_identity: HashMap<(RefineScope, u32), usize> = HashMap::new();
    for record in records.into_iter().skip(start) {
        let fence = (record.first() == Some(&(FrameType::RefineFence as u8)))
            .then(|| RefineFence::decode(&record).ok())
            .flatten();
        let Some(fence) = fence else {
            out.push(record);
            continue;
        };
        let slot = *by_identity
            .entry((fence.scope, fence.block_count))
            .or_insert_with(|| {
                fences.push(MergedFence {
                    scope: fence.scope,
                    block_count: fence.block_count,
                    runs: Vec::new(),
                    fence: fence.fence,
                });
                fences.len() - 1
            });
        let merged = &mut fences[slot];
        merged.runs.extend_from_slice(fence.invalidated.runs());
        merged.fence = merged.fence.max(fence.fence);
    }
    out.extend(fences.into_iter().map(MergedFence::finish));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refine::{BarrierReason, RefineContractBytes, RefineScope};
    use std::num::NonZeroU32;

    fn scope(generation: u32) -> RefineScope {
        RefineScope {
            monitor_id: 1,
            topology_generation: 1,
            stream_epoch: 1,
            generation: NonZeroU32::new(generation).unwrap(),
        }
    }

    fn fence(generation: u32, number: u64, blocks: &[u32]) -> Vec<u8> {
        RefineFence {
            scope: scope(generation),
            fence: number,
            block_count: 100,
            invalidated: BlockRuns::from_sorted_indices(blocks.iter().copied()),
        }
        .encode()
    }

    fn barrier(generation: u32) -> Vec<u8> {
        RefineBarrier {
            scope: scope(generation),
            reason: BarrierReason::Recovery,
            contract: RefineContractBytes {
                domain: 1,
                depth: 10,
                transfer: 1,
                primaries: 1,
                matrix: 0,
                range: 1,
                chroma: 2,
            },
            source_width: 160,
            source_height: 160,
        }
        .encode()
    }

    #[test]
    fn a_sent_access_unit_takes_only_its_own_records() {
        let mut carry = RefineVideoCarry::new();
        carry.push(1, [fence(2, 1, &[3])]);
        carry.push(2, [fence(2, 2, &[4])]);
        assert_eq!(carry.take_through(1), vec![fence(2, 1, &[3])]);
        assert_eq!(carry.take_through(2), vec![fence(2, 2, &[4])]);
        assert!(carry.is_empty());
    }

    #[test]
    fn dropped_access_units_hand_their_invalidations_to_the_next_one_sent() {
        let mut carry = RefineVideoCarry::new();
        carry.push(1, [fence(2, 1, &[3, 4])]);
        carry.push(2, [fence(2, 2, &[10])]);
        carry.push(3, [fence(2, 3, &[4, 50])]);
        // Access units 1 and 2 were dropped by the send queue.
        let records = carry.take_through(3);
        assert_eq!(records.len(), 1);
        let merged = RefineFence::decode(&records[0]).unwrap();
        assert_eq!(merged.fence, 3, "the fence of the access unit sent");
        assert_eq!(
            merged.invalidated.indices().collect::<Vec<_>>(),
            vec![3, 4, 10, 50]
        );
    }

    #[test]
    fn merging_whole_grid_fences_never_expands_the_grid() {
        // A fence of a few bytes may claim the largest grid covered by one
        // run: merging hundreds of them must cost their bytes, not the grid.
        let huge = |number: u64, start: u32, len: u32| {
            RefineFence {
                scope: scope(2),
                fence: number,
                block_count: 1 << 20,
                invalidated: BlockRuns::new(vec![(start, len)], 1 << 20).unwrap(),
            }
            .encode()
        };
        let mut carry = RefineVideoCarry::new();
        for seq in 1..=400_u64 {
            carry.push(seq, [huge(seq, 0, 1 << 20)]);
        }
        carry.push(401, [huge(401, 10, 5), huge(401, 12, 9)]);
        let records = carry.take_through(401);
        assert_eq!(records.len(), 1);
        let merged = RefineFence::decode(&records[0]).unwrap();
        assert_eq!(merged.invalidated.runs(), &[(0, 1 << 20)]);
        assert_eq!(merged.fence, 401);
        // Overlapping and touching runs join; gaps stay.
        let mut carry = RefineVideoCarry::new();
        carry.push(
            1,
            [
                huge(1, 10, 5),
                huge(1, 12, 9),
                huge(1, 21, 2),
                huge(1, 30, 1),
            ],
        );
        let merged = RefineFence::decode(&carry.take_through(1)[0]).unwrap();
        assert_eq!(merged.invalidated.runs(), &[(10, 13), (30, 1)]);
    }

    #[test]
    fn a_dropped_barrier_survives_and_supersedes_older_fences() {
        let mut carry = RefineVideoCarry::new();
        carry.push(1, [fence(2, 7, &[1])]);
        carry.push(2, [barrier(3), fence(3, 1, &[])]);
        carry.push(3, [fence(3, 2, &[9])]);
        let records = carry.take_through(3);
        assert_eq!(records.len(), 2);
        assert_eq!(RefineBarrier::decode(&records[0]).unwrap().scope, scope(3));
        let merged = RefineFence::decode(&records[1]).unwrap();
        assert_eq!((merged.scope, merged.fence), (scope(3), 2));
        assert_eq!(merged.invalidated.indices().collect::<Vec<_>>(), vec![9]);
    }

    #[test]
    fn the_bound_never_files_an_invalidation_under_an_older_fence() {
        let mut carry = RefineVideoCarry::new();
        let total = MAX_CARRIED_RECORDS as u64 + 1;
        for seq in 1..=total {
            carry.push(seq, [fence(2, seq, &[u32::try_from(seq % 100).unwrap()])]);
        }
        assert!(carry.len() <= MAX_CARRIED_RECORDS);
        assert_eq!(carry.overflow_merges(), 1);
        // The oldest access units go out without a fence (no tiles shown
        // over them); the merged invalidations travel under the newest
        // merged fence, never an older one.
        assert!(carry.take_through(1).is_empty());
        let merged_at = total / 2;
        let records = carry.take_through(merged_at);
        let merged = RefineFence::decode(&records[0]).unwrap();
        assert_eq!(merged.fence, merged_at);
        assert!(merged.invalidated.count() > 1);
    }

    fn scoped_fence(
        monitor_id: u16,
        number: u64,
        block_count: u32,
        runs: Vec<(u32, u32)>,
    ) -> Vec<u8> {
        RefineFence {
            scope: RefineScope {
                monitor_id,
                ..scope(2)
            },
            fence: number,
            block_count,
            invalidated: BlockRuns::new(runs, block_count).unwrap(),
        }
        .encode()
    }

    #[test]
    fn fences_of_interleaved_monitors_merge_back_under_the_bound() {
        let mut carry = RefineVideoCarry::new();
        let total = MAX_CARRIED_RECORDS as u64 + 88;
        for seq in 1..=total {
            let monitor = if seq % 2 == 0 { 1 } else { 2 };
            let block = u32::try_from((seq / 2) % 100).unwrap();
            carry.push(seq, [scoped_fence(monitor, seq, 100, vec![(block, 1)])]);
            assert!(carry.len() <= MAX_CARRIED_RECORDS, "{} held", carry.len());
        }
        assert!(!carry.take_reset_request());
        let records = carry.take_through(total);
        assert_eq!(records.len(), 2, "one fence per monitor");
        for record in records {
            let merged = RefineFence::decode(&record).unwrap();
            assert_eq!(
                merged.invalidated.count(),
                100,
                "every block named survives"
            );
            assert!(total - merged.fence < 2, "the newest fence of its monitor");
        }
    }

    #[test]
    fn identities_beyond_the_bound_give_the_generation_up_until_a_barrier() {
        let mut carry = RefineVideoCarry::new();
        let total = u16::try_from(MAX_CARRIED_RECORDS).unwrap() + 1;
        for monitor in 1..=total {
            carry.push(
                u64::from(monitor),
                [scoped_fence(monitor, 1, 100, vec![(0, 1)])],
            );
        }
        assert_eq!(carry.len(), 0, "{} held", carry.len());
        assert_eq!(carry.carried_bytes(), 0);
        assert_eq!(carry.generations_given_up(), 1);
        assert!(
            carry.take_reset_request(),
            "the producer is asked to start over"
        );
        assert!(!carry.take_reset_request(), "once");
        // No fence of the abandoned generation passes, until a barrier.
        carry.push(600, [fence(2, 9, &[1])]);
        assert!(carry.is_empty());
        carry.push(601, [barrier(3), fence(3, 1, &[2])]);
        assert_eq!(carry.take_through(601).len(), 2);
        assert!(!carry.take_reset_request());
    }

    #[test]
    fn a_record_that_does_not_decode_is_refused_and_costs_the_generation() {
        let mut carry = RefineVideoCarry::new();
        carry.push(1, [fence(2, 1, &[3])]);
        let mut truncated = fence(2, 2, &[4, 9]);
        truncated.truncate(truncated.len() - 3);
        carry.push(2, [truncated, fence(2, 3, &[5])]);
        carry.push(3, [vec![0xEE, 1, 2, 3]]);
        assert_eq!(carry.rejected_records(), 2);
        assert_eq!(carry.generations_given_up(), 1);
        assert!(carry.take_reset_request());
        // What was held before stays (clearing early is safe); nothing
        // after the hole passes.
        assert_eq!(carry.take_through(3), vec![fence(2, 1, &[3])]);
        assert!(carry.is_empty());
    }

    #[test]
    fn a_fence_too_large_to_hold_invalidates_its_whole_grid() {
        // Every other block of the largest grid: the largest a merged
        // fence can be, about 4 MiB. Five monitors cannot merge into fewer.
        let blocks = crate::refine::MAX_GRID_BLOCKS;
        let sparse: Vec<(u32, u32)> = (0..blocks / 2).map(|run| (run * 2, 1)).collect();
        let mut carry = RefineVideoCarry::new();
        for monitor in 1..=5_u16 {
            carry.push(
                u64::from(monitor),
                [scoped_fence(monitor, 1, blocks, sparse.clone())],
            );
            assert!(carry.carried_bytes() <= MAX_CARRIED_BYTES);
        }
        assert!(!carry.take_reset_request());
        let records = carry.take_through(5);
        assert_eq!(records.len(), 5);
        let mut whole = 0;
        for record in records {
            let fence = RefineFence::decode(&record).unwrap();
            // Each still names every block it named, or more.
            if fence.invalidated.runs() == [(0, blocks)] {
                whole += 1;
            } else {
                assert_eq!(fence.invalidated.runs(), sparse.as_slice());
            }
        }
        assert!(whole >= 4, "{whole} coarsened");
        assert_eq!(carry.carried_bytes(), 0);
    }

    #[test]
    fn a_reset_that_was_not_delivered_stays_owed_until_a_barrier() {
        let mut carry = RefineVideoCarry::new();
        carry.push(1, [vec![0xEE]]);
        assert!(carry.take_reset_request());
        carry.reset_not_delivered();
        assert!(carry.take_reset_request(), "owed again");
        carry.reset_not_delivered();
        carry.push(2, [barrier(3)]);
        assert!(!carry.take_reset_request(), "a barrier made it moot");
        carry.reset_not_delivered();
        assert!(!carry.take_reset_request(), "nothing to owe after it");
    }
}
