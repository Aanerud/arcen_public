// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A host capability read before a peer authenticates, shared by every
//! connection that arrives while it runs, without holding any of them on a
//! lock or past a deadline.
//!
//! What a Pier offers before sign-in (its displays, for example) is read for
//! each connection, but the read may be slow: directory lookups, process
//! scans, a display server. [`PreauthSnapshot`] lets exactly one read run at a
//! time (single flight). A reading younger than the reuse period is served
//! as it is; past it, a connection waits for the running read, within its own
//! deadline (#714 R3-09). Only when that deadline passes does it fall back to
//! the last successful reading, and only one younger than the stale limit; a
//! failed reading is never served stale. Otherwise the Pier offers what it
//! knew at start.
//!
//! The type holds no runtime: the Pier runs the read on its own worker,
//! reports it with [`PreauthSnapshot::complete`] or gives the slot back with
//! [`PreauthSnapshot::abandon`] (a read that failed to finish, or overran its
//! own deadline), and wakes its waiters.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// What a reader gets from [`PreauthSnapshot::read`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotRead<T, E> {
    /// A reading younger than the reuse period, served as it is.
    Fresh(Result<T, E>),
    /// No reading is fresh: the reader waits for the running read within its
    /// own deadline. `start` is `true` when this reader claimed the read and
    /// must start it.
    Refresh { start: bool },
}

#[derive(Debug)]
struct State<T, E> {
    latest: Option<(Instant, Result<T, E>)>,
    /// The last successful reading: what may be served stale.
    good: Option<(Instant, T)>,
    refreshing: bool,
}

/// The readings of a pre-auth host read, and whether its one read is
/// running.
#[derive(Debug)]
pub struct PreauthSnapshot<T, E> {
    reuse: Duration,
    stale_limit: Duration,
    state: Mutex<State<T, E>>,
}

impl<T: Clone, E: Clone> PreauthSnapshot<T, E> {
    /// No reading yet. One is served as it is for `reuse` after it is taken,
    /// and as a stale fallback for at most `stale_limit` after it is taken.
    #[must_use]
    pub const fn new(reuse: Duration, stale_limit: Duration) -> Self {
        Self {
            reuse,
            stale_limit,
            state: Mutex::new(State {
                latest: None,
                good: None,
                refreshing: false,
            }),
        }
    }

    /// What a reader at `now` gets, claiming the read when no reading is
    /// fresh and none runs.
    pub fn read(&self, now: Instant) -> SnapshotRead<T, E> {
        let mut state = self.lock();
        if let Some(fresh) = self.fresh_in(&state, now) {
            return SnapshotRead::Fresh(fresh);
        }
        let start = !state.refreshing;
        state.refreshing = true;
        SnapshotRead::Refresh { start }
    }

    /// The reading a waiting reader takes once woken: the one taken while
    /// it waited, if it is still fresh at `now`.
    pub fn fresh(&self, now: Instant) -> Option<Result<T, E>> {
        let state = self.lock();
        self.fresh_in(&state, now)
    }

    /// The fallback of a reader whose deadline passed: the last successful
    /// reading, when it was taken no more than the stale limit before `now`.
    pub fn stale(&self, now: Instant) -> Option<T> {
        self.lock()
            .good
            .as_ref()
            .filter(|(at, _)| now.saturating_duration_since(*at) <= self.stale_limit)
            .map(|(_, snapshot)| snapshot.clone())
    }

    /// Records the claimed read's `reading`, taken at `now`, and frees the
    /// read slot.
    pub fn complete(&self, now: Instant, reading: Result<T, E>) {
        let mut state = self.lock();
        if let Ok(snapshot) = &reading {
            state.good = Some((now, snapshot.clone()));
        }
        state.latest = Some((now, reading));
        state.refreshing = false;
    }

    /// Frees the read slot without a reading; the next reader claims it
    /// again.
    pub fn abandon(&self) {
        self.lock().refreshing = false;
    }

    /// Whether a read is running.
    pub fn refreshing(&self) -> bool {
        self.lock().refreshing
    }

    fn fresh_in(&self, state: &State<T, E>, now: Instant) -> Option<Result<T, E>> {
        state
            .latest
            .as_ref()
            .filter(|(at, _)| now.saturating_duration_since(*at) < self.reuse)
            .map(|(_, reading)| reading.clone())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State<T, E>> {
        // The state is plain fields set together: a panic elsewhere cannot
        // leave it half written.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REUSE: Duration = Duration::from_secs(5);
    const STALE: Duration = Duration::from_secs(60);

    type Snapshot = PreauthSnapshot<u32, String>;

    #[test]
    fn one_read_runs_and_every_reader_meanwhile_waits_for_it() {
        let cache = Snapshot::new(REUSE, STALE);
        let now = Instant::now();
        assert_eq!(cache.read(now), SnapshotRead::Refresh { start: true });
        for _ in 0..100 {
            assert_eq!(cache.read(now), SnapshotRead::Refresh { start: false });
        }
        assert_eq!(cache.fresh(now), None);
        cache.complete(now, Ok(7));
        assert!(!cache.refreshing());
        assert_eq!(cache.fresh(now), Some(Ok(7)));
        assert_eq!(cache.read(now), SnapshotRead::Fresh(Ok(7)));
    }

    #[test]
    fn past_the_reuse_period_a_reader_waits_for_a_new_reading() {
        let cache = Snapshot::new(REUSE, STALE);
        let start = Instant::now();
        let _ = cache.read(start);
        cache.complete(start, Ok(1));
        assert_eq!(
            cache.read(start + Duration::from_millis(4_999)),
            SnapshotRead::Fresh(Ok(1))
        );
        // The old reading is not served as it is: a new one is read.
        let later = start + REUSE;
        assert_eq!(cache.read(later), SnapshotRead::Refresh { start: true });
        assert_eq!(cache.fresh(later), None);
        cache.complete(later, Ok(2));
        assert_eq!(cache.fresh(later), Some(Ok(2)));
    }

    #[test]
    fn only_a_recent_successful_reading_is_a_stale_fallback() {
        let cache = Snapshot::new(REUSE, STALE);
        let start = Instant::now();
        assert_eq!(cache.stale(start), None, "nothing was ever read");
        let _ = cache.read(start);
        cache.complete(start, Ok(3));
        let _ = cache.read(start + REUSE);
        cache.complete(start + REUSE, Err("no console".to_owned()));
        // A failed reading is fresh as it is, but never a stale fallback:
        // the last good one is, until the stale limit.
        assert_eq!(
            cache.fresh(start + REUSE),
            Some(Err("no console".to_owned()))
        );
        assert_eq!(cache.stale(start + STALE), Some(3));
        assert_eq!(cache.stale(start + STALE + Duration::from_millis(1)), None);
    }

    #[test]
    fn an_abandoned_read_is_claimed_again() {
        let cache = Snapshot::new(REUSE, STALE);
        let now = Instant::now();
        assert_eq!(cache.read(now), SnapshotRead::Refresh { start: true });
        cache.abandon();
        assert!(!cache.refreshing());
        assert_eq!(cache.read(now), SnapshotRead::Refresh { start: true });
    }
}
