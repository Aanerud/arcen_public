// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Following a sign-in screen into the desktop that replaces it.
//!
//! A host serving its operating system's sign-in screen says so in its hello
//! (`ServerHelloMsg::login_window`). That session ends the moment somebody
//! signs in: the sign-in screen belongs to nobody and goes away, and the
//! signed-in desktop is a different session that takes a moment to appear.
//! macOS and Windows both behave this way.
//!
//! So a client that sees that session close has not lost anything. It holds
//! the last frame and connects again, a little later, to whatever replaced it.
//! This is the schedule for doing that. It is pure: it holds no credentials and
//! reads no clock. The client passes in its own monotonic time, and it keeps
//! whatever it needs to sign in again.

use std::time::Duration;

/// How long after the sign-in screen closes before the first reconnect.
///
/// Measured on a macOS lab host: the signed-in user's desktop agent was ready
/// within two seconds of the sign-in screen closing.
pub const FIRST_RECONNECT_DELAY: Duration = Duration::from_millis(2_500);

/// How long between later attempts, when the desktop was not ready yet.
pub const RETRY_DELAY: Duration = Duration::from_secs(2);

/// How many ends that say nothing of the desktop ([`HandoverEnd::Other`]:
/// a lost connection, a busy host) are retried before giving up and asking
/// the user.
///
/// Five attempts cover about eleven seconds, well beyond a normal sign-in.
/// After that, something other than a sign-in has happened, and the user
/// should see it.
pub const MAX_ATTEMPTS: u8 = 5;

/// How long, from the sign-in screen's close, a hand-over keeps following a
/// desktop the host says is still starting ([`HandoverEnd::DesktopStarting`])
/// or a sign-in screen that closes again ([`HandoverEnd::SignInScreenClosed`]).
///
/// Measured on a macOS lab host (#965): the signed-in account's desktop
/// agent started 60 s after Dock, because launchd holds a new session's
/// `RunAtLoad` agents until it leaves its on-demand-only mode. Generous so a
/// slow login still lands in its desktop; bounded so a desktop that never
/// starts is reported.
pub const DESKTOP_START_DEADLINE: Duration = Duration::from_secs(180);

/// What ended the session a hand-over follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoverEnd {
    /// The host's sign-in screen closed: somebody signed in.
    SignInScreenClosed,
    /// The host says the signed-in desktop is starting and not served yet.
    DesktopStarting,
    /// Anything else that may still be followed.
    Other,
}

/// When to reconnect after a sign-in screen closes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HandoverSchedule {
    attempts_made: u8,
    other_ends: u8,
    started: Option<Duration>,
    waiting_for_desktop: bool,
    due: Option<Duration>,
}

impl HandoverSchedule {
    /// A handover that has not started.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            attempts_made: 0,
            other_ends: 0,
            started: None,
            waiting_for_desktop: false,
            due: None,
        }
    }

    /// The session ended at `now` for a reason that says nothing of the
    /// desktop ([`HandoverEnd::Other`]); see [`Self::session_ended_as`].
    pub fn session_ended(&mut self, now: Duration) -> Option<Duration> {
        self.session_ended_as(now, HandoverEnd::Other)
    }

    /// The session ended at `now` because of `end`. Returns when to
    /// reconnect, or `None` once the hand-over is over: more than
    /// [`MAX_ATTEMPTS`] [`HandoverEnd::Other`] ends, or
    /// [`DESKTOP_START_DEADLINE`] after the first end. The client then
    /// reports the disconnection as it would any other.
    pub fn session_ended_as(&mut self, now: Duration, end: HandoverEnd) -> Option<Duration> {
        let started = *self.started.get_or_insert(now);
        self.waiting_for_desktop = end == HandoverEnd::DesktopStarting;
        if end == HandoverEnd::Other {
            self.other_ends = self.other_ends.saturating_add(1);
        }
        if self.other_ends > MAX_ATTEMPTS || now.saturating_sub(started) >= DESKTOP_START_DEADLINE {
            self.due = None;
            return None;
        }
        let delay = if self.attempts_made == 0 {
            FIRST_RECONNECT_DELAY
        } else {
            RETRY_DELAY
        };
        let due = now.saturating_add(delay);
        self.due = Some(due);
        Some(due)
    }

    /// Whether an attempt is due at `now`. A due attempt is counted and
    /// consumed, so it is started exactly once.
    pub fn take_due(&mut self, now: Duration) -> bool {
        match self.due {
            Some(due) if now >= due => {
                self.due = None;
                self.attempts_made = self.attempts_made.saturating_add(1);
                true
            }
            _ => false,
        }
    }

    /// When the next attempt will start, if one is waiting.
    #[must_use]
    pub const fn pending(&self) -> Option<Duration> {
        self.due
    }

    /// How many attempts have been started.
    #[must_use]
    pub const fn attempts_made(&self) -> u8 {
        self.attempts_made
    }

    /// Whether the last end was the host saying the signed-in desktop is
    /// still starting: the sign-in worked, and the Deck waits for it.
    #[must_use]
    pub const fn waiting_for_desktop(&self) -> bool {
        self.waiting_for_desktop
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn at(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn the_first_reconnect_waits_for_the_desktop_to_appear() {
        let mut schedule = HandoverSchedule::new();
        assert_eq!(schedule.session_ended(at(1_000)), Some(at(3_500)));
        assert!(!schedule.take_due(at(3_499)), "not before it is due");
        assert!(schedule.take_due(at(3_500)));
        assert!(!schedule.take_due(at(9_000)), "started exactly once");
        assert_eq!(schedule.attempts_made(), 1);
        assert_eq!(schedule.pending(), None);
    }

    #[test]
    fn a_desktop_that_is_not_ready_is_retried_sooner_then_given_up_on() {
        let mut schedule = HandoverSchedule::new();
        let mut now = at(0);
        for attempt in 0..MAX_ATTEMPTS {
            let due = schedule.session_ended(now).expect("attempts remain");
            let expected = if attempt == 0 {
                FIRST_RECONNECT_DELAY
            } else {
                RETRY_DELAY
            };
            assert_eq!(due.checked_sub(now), Some(expected));
            assert!(schedule.take_due(due));
            now = due + at(300);
        }
        assert_eq!(schedule.session_ended(now), None, "the handover is over");
        assert_eq!(schedule.pending(), None);
    }

    #[test]
    fn a_desktop_that_is_still_starting_is_followed_until_the_deadline() {
        // #965: the agent came 60 s after sign-in, after five refusals, and a
        // sign-in screen that closed again in between.
        let mut schedule = HandoverSchedule::new();
        let mut now = at(0);
        let mut next = schedule.session_ended_as(now, HandoverEnd::SignInScreenClosed);
        assert!(!schedule.waiting_for_desktop());
        let mut attempts = 0_usize;
        while let Some(due) = next {
            assert!(schedule.take_due(due));
            attempts += 1;
            // The host holds each attempt about 10 s before it refuses.
            now = due + at(10_000);
            let end = if attempts % 7 == 0 {
                HandoverEnd::SignInScreenClosed
            } else {
                HandoverEnd::DesktopStarting
            };
            next = schedule.session_ended_as(now, end);
            assert_eq!(
                schedule.waiting_for_desktop(),
                end == HandoverEnd::DesktopStarting
            );
        }
        assert!(usize::from(MAX_ATTEMPTS) < attempts, "{attempts} attempts");
        assert!(now >= DESKTOP_START_DEADLINE);
        assert!(
            now < DESKTOP_START_DEADLINE + at(13_000),
            "bounded: {now:?}"
        );
        assert_eq!(schedule.pending(), None);
    }

    #[test]
    fn other_ends_while_waiting_for_the_desktop_still_count() {
        let mut schedule = HandoverSchedule::new();
        let mut now = at(0);
        schedule.session_ended_as(now, HandoverEnd::SignInScreenClosed);
        for _ in 0..20 {
            now += at(3_000);
            assert!(
                schedule
                    .session_ended_as(now, HandoverEnd::DesktopStarting)
                    .is_some()
            );
        }
        for _ in 0..MAX_ATTEMPTS {
            now += at(3_000);
            assert!(schedule.session_ended(now).is_some());
        }
        assert_eq!(schedule.session_ended(now + at(3_000)), None);
    }
}
