// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A locked session's lock screen, served as a sign-in surface (ADR 0025
//! amendment 2026-11-30).
//!
//! A Deck that attaches to a signed-in user's session while it is locked is
//! looking at a password field, not at a desktop. The Pier serves it the
//! way it serves an operating system's sign-in screen: the display the
//! session already has (a requested layout as its primary monitor alone), no
//! displays of its own, and a hello that says `login_window`. When the session is unlocked the attachment ends without
//! locking it, and the Deck follows that close into the desktop with a
//! fresh request for its whole layout (`login_window_handover`), exactly as
//! it follows a sign-in screen.
//!
//! The reason is a platform fact (`scripts/ci/platform-differences.toml`):
//! on macOS a virtual display created while the session is locked cannot be
//! removed while that lock lasts. The window server answers its removal
//! with "not found", the display outlives the process that made it, and it
//! is reaped only at the next unlock or sign-out. Displays made while the
//! session is unlocked are removed normally, even after it is locked again.
//!
//! The hand-over leaves the session unlocked for the seconds the Deck takes
//! to come back. The host keeps the desk as private as the attachment had
//! it, and locks the session if no Deck of the account attaches within
//! [`HANDOVER_GUARD`] ([`HandoverHold`]). Only the session's own account can
//! attach there: a host agent serves its own account alone.

use std::time::Duration;

use crate::login_window_handover::{FIRST_RECONNECT_DELAY, MAX_ATTEMPTS, RETRY_DELAY};

/// How often an attachment served at the lock screen reads whether the
/// session was unlocked.
pub const UNLOCK_POLL: Duration = Duration::from_millis(250);

/// Consecutive readings of "unlocked" that end the attachment. A reading
/// that fails or says locked starts the count again: only a session proven
/// unlocked is handed over without a lock.
pub const UNLOCK_READINGS: u8 = 2;

/// How long the host waits, after the hand-over, for a Deck of the account
/// to attach before it locks the session. Longer than the whole
/// [`login_window_handover`](crate::login_window_handover) schedule of
/// attempts ([`handover_schedule_span`]), with room for one sign-in. A Deck
/// that waits longer for a desktop still starting
/// (`login_window_handover::DESKTOP_START_DEADLINE`) finds it locked, and
/// signs in at its lock screen: a desktop is never left unlocked to wait.
pub const HANDOVER_GUARD: Duration = Duration::from_secs(20);

/// The span of the Decks' hand-over schedule: the first reconnect and every
/// retry after it.
#[must_use]
pub const fn handover_schedule_span() -> Duration {
    let retries = MAX_ATTEMPTS.saturating_sub(1) as u32;
    FIRST_RECONNECT_DELAY.saturating_add(RETRY_DELAY.saturating_mul(retries))
}

/// How many times a host reads whether the session is locked before it
/// decides an attachment ([`serves_lock_screen`]), [`LOCK_READING_RETRY`]
/// apart: a reading that fails once is asked again.
pub const LOCK_READING_ATTEMPTS: u8 = 3;

/// The wait between two of the [`LOCK_READING_ATTEMPTS`].
pub const LOCK_READING_RETRY: Duration = Duration::from_millis(50);

/// Whether an attachment is served at the lock screen: a signed-in user's
/// session (`signed_in_user`; not the login window, not a hand run) that is
/// not read as unlocked. A reading that failed every attempt (`None`) is
/// served there too: the session may be locked, and a display made while
/// it is locked outlives the attachment, so none is made until the session
/// is proved unlocked. The lock screen's [`UnlockWatch`] then reads again
/// and hands an unlocked session over to its desktop (#712 R5-23).
#[must_use]
pub const fn serves_lock_screen(signed_in_user: bool, locked: Option<bool>) -> bool {
    signed_in_user && !matches!(locked, Some(false))
}

/// Watches an attachment served at the lock screen for the unlock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnlockWatch {
    unlocked_readings: u8,
}

impl UnlockWatch {
    /// A watch that has seen nothing yet.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            unlocked_readings: 0,
        }
    }

    /// Takes one reading of whether the session is locked (`None`: the
    /// window server did not say). Returns `true` once the session has read
    /// unlocked [`UNLOCK_READINGS`] times in a row.
    pub fn reading(&mut self, locked: Option<bool>) -> bool {
        if locked == Some(false) {
            self.unlocked_readings = self.unlocked_readings.saturating_add(1);
        } else {
            self.unlocked_readings = 0;
        }
        self.unlocked_readings >= UNLOCK_READINGS
    }
}

/// What the host does about a hand-over it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoverVerdict {
    /// Keep the desk as it is; ask again after this long.
    Wait(Duration),
    /// No Deck came back in time: lock the session, then give the desk back.
    Lock,
    /// The hand-over is over (a Deck attached, or it was locked already).
    Done,
}

/// The hand-over from an unlocked lock screen to the Deck's desktop
/// attachment: started when the attachment ends, over when a Deck of the
/// account attaches ([`Self::reattached`]) or when [`HANDOVER_GUARD`] runs
/// out ([`HandoverVerdict::Lock`], once). Pure: the caller passes its own
/// monotonic time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandoverHold {
    deadline: Duration,
    over: bool,
}

impl HandoverHold {
    /// A hand-over that started at `now`.
    #[must_use]
    pub const fn started(now: Duration) -> Self {
        Self::with_time_left(now, HANDOVER_GUARD)
    }

    /// A hand-over that started earlier, with `left` of its
    /// [`HANDOVER_GUARD`] remaining at `now`: a sign-in typed through the
    /// streamed sign-in screen, handed to the account's desktop agent once
    /// it is there (`streamed_sign_in`). Nothing left locks at the first
    /// poll.
    #[must_use]
    pub const fn with_time_left(now: Duration, left: Duration) -> Self {
        Self {
            deadline: now.saturating_add(left),
            over: false,
        }
    }

    /// A Deck of the account attached. Returns whether this ended the
    /// hand-over (it had not timed out already): the attachment takes the
    /// desk over from it.
    pub fn reattached(&mut self) -> bool {
        !std::mem::replace(&mut self.over, true)
    }

    /// What to do at `now`.
    pub fn poll(&mut self, now: Duration) -> HandoverVerdict {
        if self.over {
            return HandoverVerdict::Done;
        }
        match self.deadline.checked_sub(now) {
            Some(left) if !left.is_zero() => HandoverVerdict::Wait(left),
            _ => {
                self.over = true;
                HandoverVerdict::Lock
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn at(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn only_a_signed_in_session_read_as_locked_is_served_at_its_lock_screen() {
        assert!(serves_lock_screen(true, Some(true)));
        assert!(!serves_lock_screen(true, Some(false)));
        // A failed reading makes no display: the session may be locked.
        assert!(serves_lock_screen(true, None));
        // The login window and a hand run have no lock screen of their own.
        assert!(!serves_lock_screen(false, Some(true)));
        assert!(!serves_lock_screen(false, None));
    }

    #[test]
    fn only_a_session_read_unlocked_twice_in_a_row_is_signed_in() {
        let mut watch = UnlockWatch::new();
        assert!(!watch.reading(Some(true)));
        assert!(!watch.reading(Some(false)));
        // A failed reading in between starts the count again.
        assert!(!watch.reading(None));
        assert!(!watch.reading(Some(false)));
        assert!(!watch.reading(Some(true)));
        assert!(!watch.reading(Some(false)));
        assert!(watch.reading(Some(false)));
    }

    #[test]
    fn the_guard_outlasts_every_hand_over_attempt_of_the_decks() {
        assert!(handover_schedule_span() < HANDOVER_GUARD);
        assert!(handover_schedule_span() >= Duration::from_secs(10));
    }

    #[test]
    fn a_hand_over_nobody_comes_back_to_is_locked_once() {
        let mut hold = HandoverHold::started(at(1_000));
        assert_eq!(hold.poll(at(1_000)), HandoverVerdict::Wait(HANDOVER_GUARD));
        assert_eq!(hold.poll(at(20_999)), HandoverVerdict::Wait(at(1)));
        assert_eq!(hold.poll(at(21_000)), HandoverVerdict::Lock);
        assert_eq!(hold.poll(at(60_000)), HandoverVerdict::Done);
        // A Deck that attaches after the lock takes nothing over.
        assert!(!hold.reattached());
    }

    #[test]
    fn a_hand_over_handed_on_late_keeps_only_the_time_it_has_left() {
        let mut hold = HandoverHold::with_time_left(at(90_000), at(4_000));
        assert_eq!(hold.poll(at(90_000)), HandoverVerdict::Wait(at(4_000)));
        assert_eq!(hold.poll(at(94_000)), HandoverVerdict::Lock);
        // Handed on after its guard ran out: locked at once.
        let mut late = HandoverHold::with_time_left(at(90_000), Duration::ZERO);
        assert_eq!(late.poll(at(90_000)), HandoverVerdict::Lock);
    }

    #[test]
    fn a_deck_that_comes_back_ends_the_hand_over_without_a_lock() {
        let mut hold = HandoverHold::started(at(0));
        assert!(matches!(hold.poll(at(3_000)), HandoverVerdict::Wait(_)));
        assert!(hold.reattached());
        assert!(!hold.reattached(), "taken over once");
        assert_eq!(hold.poll(at(30_000)), HandoverVerdict::Done);
    }
}
