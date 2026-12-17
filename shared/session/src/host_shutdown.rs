// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The host's operating system shutting down or restarting under a live
//! session: what a Pier records, and how long it may take.
//!
//! The operating system signs its users out before it stops services, so
//! the session a Deck was in is ended by the operating system, never by
//! Arcen (ADR 0025: a Pier locks a session and never ends one). What a
//! Pier owes is the record, written before the operating system terminates
//! its processes:
//!
//! - the session's end (`SESSION_END`), written when the operating system
//!   says it is ending the session ([`SessionEndedBy`]), before anything
//!   else is waited for, and exactly once ([`SessionTally`]); and
//! - the service's stop (`SERVICE_STOP`, reason
//!   [`StopCause::service_stop_reason`]), written after a departure bounded
//!   by [`DEPARTURE_BUDGET`], inside the time the Pier asks the operating
//!   system for ([`SHUTDOWN_GRANT`]).
//!
//! A departure on shutdown waits for nothing that would outlast that: a
//! display journal left behind is replayed when the Pier next starts, and
//! the session is already ending.
//!
//! A Pier whose process gets only a stop request, which it cannot tell from
//! a shutdown or a sign-out, records its streaming attachments' ends once
//! through [`StreamingAttachments`], and claims no operating-system cause.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const SHUTDOWN_GRANT_SECS: u64 = 10;
const STOP_RECORD_RESERVE_SECS: u64 = 2;

/// How long a Pier asks its operating system to wait for it after a
/// shutdown notice (Windows: the service's preshutdown timeout, which the
/// installer sets).
pub const SHUTDOWN_GRANT: Duration = Duration::from_secs(SHUTDOWN_GRANT_SECS);
/// Kept back from [`SHUTDOWN_GRANT`] to write the stop record and flush the
/// log.
pub const STOP_RECORD_RESERVE: Duration = Duration::from_secs(STOP_RECORD_RESERVE_SECS);
/// The longest the sessions' departures may take once the host is shutting
/// down.
pub const DEPARTURE_BUDGET: Duration =
    Duration::from_secs(SHUTDOWN_GRANT_SECS - STOP_RECORD_RESERVE_SECS);

/// Why the Pier's service is stopping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCause {
    /// An administrator, an installer or the service manager asked it to.
    Requested,
    /// The operating system is shutting down or restarting.
    HostShutdown,
}

impl StopCause {
    /// `SERVICE_STOP`'s `reason_class`.
    #[must_use]
    pub const fn service_stop_reason(self) -> &'static str {
        match self {
            Self::Requested => "clean_shutdown",
            Self::HostShutdown => "host_shutdown",
        }
    }

    /// Stable log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::HostShutdown => "host_shutdown",
        }
    }

    /// How long the sessions may take to depart, given the Pier's own limit
    /// for a requested stop.
    #[must_use]
    pub fn drain_limit(self, requested_limit: Duration) -> Duration {
        match self {
            Self::Requested => requested_limit,
            Self::HostShutdown => requested_limit.min(DEPARTURE_BUDGET),
        }
    }

    /// Whether a departing session waits for its displays to be restored
    /// before it is locked. Not on shutdown: the journal is replayed when
    /// the Pier next starts, and the session is ending anyway.
    #[must_use]
    pub const fn awaits_display_restore(self) -> bool {
        matches!(self, Self::Requested)
    }
}

/// When the sessions' departures must be over, from the moment the Pier was
/// asked to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrainDeadline(Instant);

impl DrainDeadline {
    #[must_use]
    pub fn new(stopping_since: Instant, cause: StopCause, requested_limit: Duration) -> Self {
        Self(stopping_since + cause.drain_limit(requested_limit))
    }

    #[must_use]
    pub const fn at(self) -> Instant {
        self.0
    }

    /// The part of a wait of at most `wait`, starting `now`, that fits.
    #[must_use]
    pub fn bound(self, now: Instant, wait: Duration) -> Duration {
        wait.min(self.0.saturating_duration_since(now))
    }
}

/// How the operating system ended a session a Deck was attached to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEndedBy {
    /// Its user signed out.
    SignOut,
    /// The host is shutting down or restarting.
    HostShutdown,
}

impl SessionEndedBy {
    /// `SESSION_END`'s `reason_class`.
    #[must_use]
    pub const fn reason_class(self) -> &'static str {
        match self {
            Self::SignOut => "signed_out",
            Self::HostShutdown => "host_shutdown",
        }
    }
}

/// A session's frames, as its `SESSION_END` reports them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SessionTotals {
    pub frames_sent: u64,
    pub frames_dropped: u64,
}

impl SessionTotals {
    fn plus(self, other: Self) -> Self {
        Self {
            frames_sent: self.frames_sent.saturating_add(other.frames_sent),
            frames_dropped: self.frames_dropped.saturating_add(other.frames_dropped),
        }
    }
}

/// A session's frame totals across its attachments, and the one end record
/// it gets: whichever of the ordinary end and the operating system's end
/// comes first writes it, the other writes nothing.
#[derive(Debug, Default)]
pub struct SessionTally {
    closed: SessionTotals,
    current: SessionTotals,
    ended: bool,
}

impl SessionTally {
    /// What the current attachment has sent and dropped so far.
    pub fn observe_attachment(&mut self, frames_sent: u64, frames_dropped: u64) {
        self.current = SessionTotals {
            frames_sent,
            frames_dropped,
        };
    }

    /// The current attachment ended having sent and dropped these.
    pub fn close_attachment(&mut self, frames_sent: u64, frames_dropped: u64) {
        self.closed = self.closed.plus(SessionTotals {
            frames_sent,
            frames_dropped,
        });
        self.current = SessionTotals::default();
    }

    #[must_use]
    pub fn totals(&self) -> SessionTotals {
        self.closed.plus(self.current)
    }

    /// The totals to record, once: `None` when the end is already recorded.
    pub fn end(&mut self) -> Option<SessionTotals> {
        if self.ended {
            return None;
        }
        self.ended = true;
        Some(self.totals())
    }
}

/// How long the records of a stop may be made durable for, `now`, given
/// that the Pier was asked to stop at `stopping_since`: what is left of the
/// shutdown budget's record reserve. A stop that cannot be told from a
/// shutdown observes the shutdown budget, the tighter of the two.
#[must_use]
pub fn stop_record_bound(stopping_since: Instant, now: Instant) -> Duration {
    DrainDeadline::new(stopping_since, StopCause::HostShutdown, STOP_RECORD_RESERVE)
        .bound(now, STOP_RECORD_RESERVE)
}

struct StreamingState<R> {
    next: u64,
    stopping: bool,
    entries: BTreeMap<u64, R>,
}

/// The attachments a Pier's process is streaming, each with what its end
/// record needs, so that a stop and the stream's own ending write one
/// record between them.
///
/// Whoever removes an entry writes its record, and removal is decided under
/// one lock that is held for nothing else (no write, no flush, no wait):
///
/// - the stream ends first: [`StreamingSlot::claim_end`] removes it and the
///   stream writes the record;
/// - a stop comes first: [`Self::begin_stop`] removes it, hands it to the
///   stop to write, and the stream's [`StreamingSlot::claim_end`] answers
///   `false`;
/// - a stream that begins after the stop began is never registered
///   ([`Self::register`] answers `None`), so its end is its own to write.
///
/// An attachment is therefore never written twice and never left unwritten
/// by the choice between the two.
#[derive(Debug)]
pub struct StreamingAttachments<R> {
    state: Mutex<StreamingState<R>>,
}

impl<R> std::fmt::Debug for StreamingState<R> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StreamingState")
            .field("stopping", &self.stopping)
            .field("streaming", &self.entries.len())
            .finish_non_exhaustive()
    }
}

impl<R> Default for StreamingAttachments<R> {
    fn default() -> Self {
        Self::new()
    }
}

impl<R> StreamingAttachments<R> {
    /// No attachment is streaming and no stop has begun.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(StreamingState {
                next: 0,
                stopping: false,
                entries: BTreeMap::new(),
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, StreamingState<R>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// An attachment began streaming, with what its end record needs.
    /// `None` once a stop has begun: nothing is registered then, and the
    /// attachment writes its own end.
    pub fn register(&self, record: R) -> Option<StreamingSlot<'_, R>> {
        self.register_with(record, || {})
    }

    /// [`Self::register`], writing the attachment's start record in the same
    /// step: `queue_start` runs only when the attachment is registered, and
    /// before a stop can take it, so a stop's end record always follows the
    /// start. It runs under the registry's lock and so must only queue the
    /// record (never wait, flush or do I/O).
    pub fn register_with(
        &self,
        record: R,
        queue_start: impl FnOnce(),
    ) -> Option<StreamingSlot<'_, R>> {
        let mut state = self.state();
        if state.stopping {
            return None;
        }
        state.next += 1;
        let id = state.next;
        state.entries.insert(id, record);
        queue_start();
        Some(StreamingSlot { owner: self, id })
    }

    /// A stop begins: nothing is registered from now on, and every
    /// streaming attachment is handed over to be written by the stop. Later
    /// calls hand over nothing.
    #[must_use]
    pub fn begin_stop(&self) -> Vec<R> {
        let mut state = self.state();
        state.stopping = true;
        std::mem::take(&mut state.entries).into_values().collect()
    }

    /// Whether a stop has begun.
    #[must_use]
    pub fn is_stopping(&self) -> bool {
        self.state().stopping
    }

    fn take(&self, id: u64) -> Option<R> {
        self.state().entries.remove(&id)
    }
}

/// A streaming attachment's place in [`StreamingAttachments`]; dropping it
/// leaves without a record (an attachment that went away unstreamed).
#[derive(Debug)]
pub struct StreamingSlot<'a, R> {
    owner: &'a StreamingAttachments<R>,
    id: u64,
}

impl<R> StreamingSlot<'_, R> {
    /// The stream ended: `true` when its end record is still unwritten and
    /// so the stream's to write, `false` when a stop took it and writes it.
    #[must_use]
    pub fn claim_end(self) -> bool {
        self.owner.take(self.id).is_some()
    }

    /// [`Self::claim_end`], queuing the stream's end record in the same step:
    /// `queue_end` runs only when the claim succeeds, and before a stop can
    /// begin, so the record is queued before the stop's flush. It runs under
    /// the registry's lock and so must only queue the record (never wait,
    /// flush or do I/O).
    pub fn claim_end_with(self, queue_end: impl FnOnce()) -> bool {
        let mut state = self.owner.state();
        let claimed = state.entries.remove(&self.id).is_some();
        if claimed {
            queue_end();
        }
        claimed
    }
}

impl<R> Drop for StreamingSlot<'_, R> {
    fn drop(&mut self) {
        self.owner.take(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_takes_each_streaming_attachment_once_and_the_stream_then_writes_nothing() {
        let attachments = StreamingAttachments::new();
        let first = attachments.register("first").expect("not stopping");
        let second = attachments.register("second").expect("not stopping");
        assert_eq!(attachments.begin_stop(), ["first", "second"]);
        assert!(attachments.begin_stop().is_empty());
        assert!(!first.claim_end());
        assert!(!second.claim_end());
    }

    #[test]
    fn a_stream_that_ended_first_writes_its_own_record_and_the_stop_none() {
        let attachments = StreamingAttachments::new();
        let streaming = attachments.register(1_u8).expect("not stopping");
        assert!(streaming.claim_end());
        assert!(attachments.begin_stop().is_empty());
    }

    #[test]
    fn nothing_is_registered_once_a_stop_began() {
        let attachments = StreamingAttachments::new();
        assert!(!attachments.is_stopping());
        assert!(attachments.begin_stop().is_empty());
        assert!(attachments.is_stopping());
        // A stream that begins now is unregistered: its end is its own.
        assert!(attachments.register(1_u8).is_none());
        assert!(attachments.begin_stop().is_empty());
    }

    #[test]
    fn an_attachment_that_leaves_unstreamed_is_forgotten() {
        let attachments = StreamingAttachments::new();
        drop(attachments.register(1_u8).expect("not stopping"));
        assert!(attachments.begin_stop().is_empty());
    }

    #[test]
    fn a_registered_attachment_is_taken_by_exactly_one_of_the_stop_and_its_stream() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};
        for _ in 0..200 {
            let attachments = Arc::new(StreamingAttachments::<u32>::new());
            let streams = 8_u32;
            let barrier = Arc::new(Barrier::new(streams as usize + 1));
            let written_by_streams = Arc::new(AtomicUsize::new(0));
            let unregistered = Arc::new(AtomicUsize::new(0));
            let workers: Vec<_> = (0..streams)
                .map(|id| {
                    let attachments = Arc::clone(&attachments);
                    let barrier = Arc::clone(&barrier);
                    let written = Arc::clone(&written_by_streams);
                    let unregistered = Arc::clone(&unregistered);
                    std::thread::spawn(move || {
                        barrier.wait();
                        // Begins streaming, then ends, while the stop runs:
                        // `false` when the stop took it and writes it. A
                        // stream that began after the stop writes its own.
                        let streamed_end_is_ours = attachments.register(id).map_or_else(
                            || {
                                unregistered.fetch_add(1, Ordering::SeqCst);
                                true
                            },
                            StreamingSlot::claim_end,
                        );
                        if streamed_end_is_ours {
                            written.fetch_add(1, Ordering::SeqCst);
                        }
                    })
                })
                .collect();
            barrier.wait();
            let taken_by_stop = attachments.begin_stop();
            for worker in workers {
                worker.join().expect("a stream ends");
            }
            let mut seen = taken_by_stop.clone();
            seen.sort_unstable();
            seen.dedup();
            assert_eq!(seen.len(), taken_by_stop.len(), "a record taken twice");
            // Every attachment is written by its stream or by the stop,
            // never both and never neither.
            assert_eq!(
                written_by_streams.load(Ordering::SeqCst) + taken_by_stop.len(),
                streams as usize
            );
            assert!(unregistered.load(Ordering::SeqCst) <= streams as usize);
        }
    }

    #[test]
    fn a_stream_never_starts_after_the_stop_began() {
        let attachments = StreamingAttachments::new();
        let queued = Mutex::new(Vec::new());
        let slot = attachments.register_with(1_u8, || queued.lock().expect("lock").push("start"));
        assert!(slot.is_some());
        assert_eq!(attachments.begin_stop(), [1]);
        // A start after the stop is refused and writes nothing.
        let late = attachments.register_with(2_u8, || queued.lock().expect("lock").push("late"));
        assert!(late.is_none());
        assert_eq!(*queued.lock().expect("lock"), ["start"]);
    }

    #[test]
    fn an_end_is_queued_by_the_claim_only_and_a_taken_one_queues_nothing() {
        let attachments = StreamingAttachments::new();
        let queued = Mutex::new(Vec::new());
        let ended = attachments.register(1_u8).expect("not stopping");
        assert!(ended.claim_end_with(|| queued.lock().expect("lock").push("end")));
        assert_eq!(*queued.lock().expect("lock"), ["end"]);
        let taken = attachments.register(2_u8).expect("not stopping");
        assert_eq!(attachments.begin_stop(), [2]);
        assert!(!taken.claim_end_with(|| queued.lock().expect("lock").push("duplicate")));
        assert_eq!(*queued.lock().expect("lock"), ["end"]);
    }

    #[test]
    fn every_started_attachment_queues_one_end_after_its_start_before_the_stop_flushes() {
        use std::sync::{Arc, Barrier};
        for _ in 0..200 {
            let attachments = Arc::new(StreamingAttachments::<u32>::new());
            let log = Arc::new(Mutex::new(Vec::<String>::new()));
            let streams = 6_u32;
            let barrier = Arc::new(Barrier::new(streams as usize + 1));
            let workers: Vec<_> = (0..streams)
                .map(|id| {
                    let attachments = Arc::clone(&attachments);
                    let log = Arc::clone(&log);
                    let barrier = Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        barrier.wait();
                        let queue =
                            |what: &str| log.lock().expect("lock").push(format!("{what}{id}"));
                        // A stream registers (and starts) and then ends, as a
                        // stream does; one refused by the stop never starts.
                        if let Some(slot) = attachments.register_with(id, || queue("start")) {
                            slot.claim_end_with(|| queue("end"));
                        }
                    })
                })
                .collect();
            barrier.wait();
            // The stop: take, queue the taken ends, then flush (a marker).
            for id in attachments.begin_stop() {
                log.lock().expect("lock").push(format!("end{id}"));
            }
            log.lock().expect("lock").push("flush".to_owned());
            for worker in workers {
                worker.join().expect("a stream ends");
            }
            let log = log.lock().expect("lock").clone();
            let flush = log
                .iter()
                .position(|entry| entry == "flush")
                .expect("flushed");
            for id in 0..streams {
                let position = |what: String| log.iter().position(|entry| *entry == what);
                let starts = log
                    .iter()
                    .filter(|entry| **entry == format!("start{id}"))
                    .count();
                let ends = log
                    .iter()
                    .filter(|entry| **entry == format!("end{id}"))
                    .count();
                assert_eq!(
                    starts, ends,
                    "a start has exactly one end, a refused stream neither: {log:?}"
                );
                assert!(ends <= 1, "{log:?}");
                if ends == 1 {
                    let start = position(format!("start{id}")).expect("started");
                    let end = position(format!("end{id}")).expect("ended");
                    assert!(start < end, "an end before its start: {log:?}");
                    // Queued by the stream under the registry's step, or by
                    // the stop after it took the record: either way before
                    // the stop's flush.
                    assert!(end < flush, "an end after the flush: {log:?}");
                }
            }
        }
    }

    #[test]
    fn the_stop_record_is_made_durable_for_what_the_reserve_has_left() {
        let start = Instant::now();
        assert_eq!(stop_record_bound(start, start), STOP_RECORD_RESERVE);
        let half_second = Duration::from_millis(500);
        assert_eq!(
            stop_record_bound(start, start + half_second),
            STOP_RECORD_RESERVE.saturating_sub(half_second)
        );
        assert_eq!(
            stop_record_bound(start, start + Duration::from_secs(60)),
            Duration::ZERO
        );
    }

    #[test]
    fn the_departure_and_the_stop_record_fit_the_grant() {
        assert_eq!(DEPARTURE_BUDGET + STOP_RECORD_RESERVE, SHUTDOWN_GRANT);
        assert!(STOP_RECORD_RESERVE >= Duration::from_secs(1));
    }

    #[test]
    fn a_shutdown_drains_within_the_budget_and_a_requested_stop_keeps_its_limit() {
        let thirty = Duration::from_secs(30);
        assert_eq!(StopCause::Requested.drain_limit(thirty), thirty);
        assert_eq!(
            StopCause::HostShutdown.drain_limit(thirty),
            DEPARTURE_BUDGET
        );
        let short = Duration::from_secs(3);
        assert_eq!(StopCause::HostShutdown.drain_limit(short), short);
    }

    #[test]
    fn only_a_requested_stop_waits_for_the_displays() {
        assert!(StopCause::Requested.awaits_display_restore());
        assert!(!StopCause::HostShutdown.awaits_display_restore());
    }

    #[test]
    fn the_stop_records_say_whether_the_host_shut_down() {
        assert_eq!(StopCause::Requested.service_stop_reason(), "clean_shutdown");
        assert_eq!(
            StopCause::HostShutdown.service_stop_reason(),
            "host_shutdown"
        );
        assert_eq!(SessionEndedBy::SignOut.reason_class(), "signed_out");
        assert_eq!(SessionEndedBy::HostShutdown.reason_class(), "host_shutdown");
    }

    #[test]
    fn a_wait_is_cut_to_what_is_left_of_the_drain() {
        let start = Instant::now();
        let deadline = DrainDeadline::new(start, StopCause::HostShutdown, Duration::from_secs(30));
        assert_eq!(deadline.at(), start + DEPARTURE_BUDGET);
        let fifteen = Duration::from_secs(15);
        assert_eq!(deadline.bound(start, fifteen), DEPARTURE_BUDGET);
        assert_eq!(
            deadline.bound(start + Duration::from_secs(5), Duration::from_secs(1)),
            Duration::from_secs(1)
        );
        assert_eq!(
            deadline.bound(start + Duration::from_secs(60), fifteen),
            Duration::ZERO
        );
    }

    #[test]
    fn the_tally_counts_every_attachment_and_ends_once() {
        let mut tally = SessionTally::default();
        tally.observe_attachment(100, 2);
        tally.close_attachment(120, 3);
        tally.observe_attachment(40, 1);
        assert_eq!(
            tally.totals(),
            SessionTotals {
                frames_sent: 160,
                frames_dropped: 4
            }
        );
        assert_eq!(
            tally.end(),
            Some(SessionTotals {
                frames_sent: 160,
                frames_dropped: 4
            })
        );
        assert_eq!(tally.end(), None);
    }

    #[test]
    fn a_late_host_stop_after_a_network_loss_keeps_one_end_and_a_bounded_record() {
        let started = Instant::now();
        let mut tally = SessionTally::default();
        tally.observe_attachment(7, 1);
        tally.close_attachment(7, 1);
        let streaming = StreamingAttachments::new();
        let returned = streaming.register("returning Deck").expect("still serving");
        tally.observe_attachment(3, 2);

        let deadline =
            DrainDeadline::new(started, StopCause::HostShutdown, Duration::from_secs(30));
        let late = started + Duration::from_secs(7);
        assert_eq!(
            deadline.bound(late, Duration::from_secs(5)),
            Duration::from_secs(1)
        );
        assert_eq!(streaming.begin_stop(), ["returning Deck"]);
        assert!(!returned.claim_end(), "the stop owns the end record now");
        assert_eq!(
            tally.end(),
            Some(SessionTotals {
                frames_sent: 10,
                frames_dropped: 3
            })
        );
        assert_eq!(
            tally.end(),
            None,
            "a late transport end cannot record twice"
        );
        assert!(streaming.begin_stop().is_empty());
        assert_eq!(
            deadline.bound(started + Duration::from_secs(9), Duration::from_secs(5)),
            Duration::ZERO
        );
        assert_eq!(stop_record_bound(started, late), Duration::ZERO);
    }
}
