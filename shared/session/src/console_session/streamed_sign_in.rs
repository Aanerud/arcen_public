// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A sign-in typed through a streamed sign-in screen is a hand-over too
//! (ADR 0025 §15).
//!
//! A Deck attached to the operating system's sign-in screen can sign an
//! account in. The sign-in screen's session ends with that, and the
//! account's desktop is another session, served by another desktop agent
//! that knows nothing of the Deck. The Deck follows the close into the
//! desktop (`login_window_handover`) and takes the session over; one that
//! never comes back (closed, crashed, or lost its network right after the
//! password) would leave a signed-in, unlocked desktop with nobody
//! attached, which a Pier must not do (ADR 0025 §4: disconnect locks).
//!
//! So the host that relays the Deck follows the sign-in ([`StreamedSignIn`]):
//! the console's move to an account within [`SIGN_IN_ATTRIBUTION`] of the
//! attachment's end is that Deck's sign-in, and the account's desktop agent
//! is handed the hand-over as soon as it is there
//! ([`SignInStep::Hold`]), with what is left of
//! [`HANDOVER_GUARD`] counted from the sign-in screen's end. From then on it
//! is the lock screen's hand-over (`lock_screen_sign_in::HandoverHold`): a
//! Deck of the account that attaches takes it over, and the session is
//! locked when the guard runs out. An agent already serving a Deck keeps
//! the session: that attachment's own end locks it.
//!
//! The host cannot tell a sign-in typed through the Deck from one typed at
//! the desk in that window, as it cannot at the lock screen (§15.4). It
//! fails closed: a desktop locked by mistake costs its owner a password; one
//! left unlocked by mistake gives the desk away. Pure: the caller passes its
//! own monotonic time and its reading of the console.

use std::time::Duration;

use crate::agent_relay::ConsoleHolder;
use crate::console_session::lock_screen_sign_in::HANDOVER_GUARD;

/// How long after a Deck's attachment to the sign-in screen ends the
/// console's move to an account is that Deck's sign-in: the password check
/// and the sign-in screen's own hand-over, with room.
pub const SIGN_IN_ATTRIBUTION: Duration = Duration::from_secs(30);

/// How long the host keeps trying to hand the hand-over to the signed-in
/// account's desktop agent. A first sign-in of a new account starts its
/// agent late: measured on a macOS lab host, about 90 s after the sign-in
/// screen closed.
pub const HOLD_DELIVERY: Duration = Duration::from_secs(300);

/// How often the console is read, and the account's desktop agent looked
/// for, while the sign-in is followed.
pub const SIGN_IN_POLL: Duration = Duration::from_millis(250);

/// What the host does next about a sign-in it follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInStep {
    /// Read the console again after this long.
    Wait(Duration),
    /// The sign-in was account `uid`'s: hand its desktop agent the
    /// hand-over, which it locks after `time_left` (at once when nothing is
    /// left) unless a Deck of the account attaches first. Asked again until
    /// [`StreamedSignIn::handed_over`].
    Hold {
        /// The signed-in account.
        uid: u32,
        /// What is left of [`HANDOVER_GUARD`].
        time_left: Duration,
    },
    /// Nothing more to do: nobody signed in within [`SIGN_IN_ATTRIBUTION`],
    /// or the hand-over was handed on.
    Done,
    /// Account `uid`'s desktop agent never came within [`HOLD_DELIVERY`]:
    /// nothing on this host can lock that session; report it as an error.
    Undelivered {
        /// The signed-in account.
        uid: u32,
    },
}

/// A Deck's attachment to the sign-in screen ended; the host follows what
/// became of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamedSignIn {
    ended: Duration,
    account: Option<u32>,
    over: bool,
}

impl StreamedSignIn {
    /// An attachment to the sign-in screen, its lanes granted (the Deck had
    /// proved an account), that ended at `now`.
    #[must_use]
    pub const fn ended(now: Duration) -> Self {
        Self {
            ended: now,
            account: None,
            over: false,
        }
    }

    /// The account the sign-in was attributed to, once the console showed
    /// one.
    #[must_use]
    pub const fn account(&self) -> Option<u32> {
        self.account
    }

    /// What to do at `now`, with the console read as `console`. A console
    /// read as the sign-in screen may be a failed read: once an account was
    /// seen, it no longer counts, and the account's agent decides from its
    /// own reading when it locks.
    pub fn step(&mut self, now: Duration, console: ConsoleHolder) -> SignInStep {
        if self.over {
            return SignInStep::Done;
        }
        let since = now.saturating_sub(self.ended);
        let uid = match (self.account, console) {
            (Some(uid), _) => uid,
            (None, ConsoleHolder::User(uid)) if since < SIGN_IN_ATTRIBUTION => {
                self.account = Some(uid);
                uid
            }
            (None, _) => {
                return match SIGN_IN_ATTRIBUTION.checked_sub(since) {
                    Some(left) if !left.is_zero() => SignInStep::Wait(left.min(SIGN_IN_POLL)),
                    _ => {
                        self.over = true;
                        SignInStep::Done
                    }
                };
            }
        };
        if since >= HOLD_DELIVERY {
            self.over = true;
            return SignInStep::Undelivered { uid };
        }
        SignInStep::Hold {
            uid,
            time_left: HANDOVER_GUARD.saturating_sub(since),
        }
    }

    /// The account's desktop agent took the hand-over: nothing more to do.
    pub fn handed_over(&mut self) {
        self.over = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn at(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn a_sign_in_typed_through_the_stream_is_handed_to_the_accounts_agent() {
        let mut sign_in = StreamedSignIn::ended(at(10_000));
        // The sign-in screen is still on the console for a moment.
        assert_eq!(
            sign_in.step(at(10_000), ConsoleHolder::LoginWindow),
            SignInStep::Wait(SIGN_IN_POLL)
        );
        assert_eq!(
            sign_in.step(at(12_000), ConsoleHolder::User(863)),
            SignInStep::Hold {
                uid: 863,
                time_left: HANDOVER_GUARD.saturating_sub(at(2_000)),
            }
        );
        assert_eq!(sign_in.account(), Some(863));
        // No agent of the account yet: asked again, the time left running
        // down; a reading that looks like the sign-in screen (a failed read)
        // no longer matters.
        assert_eq!(
            sign_in.step(at(15_000), ConsoleHolder::LoginWindow),
            SignInStep::Hold {
                uid: 863,
                time_left: HANDOVER_GUARD.saturating_sub(at(5_000)),
            }
        );
        sign_in.handed_over();
        assert_eq!(
            sign_in.step(at(16_000), ConsoleHolder::User(863)),
            SignInStep::Done
        );
    }

    #[test]
    fn an_agent_that_comes_after_the_guard_locks_at_once() {
        let mut sign_in = StreamedSignIn::ended(at(0));
        assert!(matches!(
            sign_in.step(at(1_000), ConsoleHolder::User(863)),
            SignInStep::Hold { .. }
        ));
        // A new account's first sign-in: its agent parks about 90 s later.
        assert_eq!(
            sign_in.step(at(90_000), ConsoleHolder::User(863)),
            SignInStep::Hold {
                uid: 863,
                time_left: Duration::ZERO,
            }
        );
    }

    #[test]
    fn a_deck_that_left_the_sign_in_screen_with_nobody_signed_in_leaves_nothing() {
        let mut sign_in = StreamedSignIn::ended(at(0));
        assert_eq!(
            sign_in.step(at(29_900), ConsoleHolder::LoginWindow),
            SignInStep::Wait(at(100))
        );
        assert_eq!(
            sign_in.step(at(30_000), ConsoleHolder::LoginWindow),
            SignInStep::Done
        );
        // A sign-in at the desk later is not the Deck's.
        assert_eq!(
            sign_in.step(at(31_000), ConsoleHolder::User(863)),
            SignInStep::Done
        );
        assert_eq!(sign_in.account(), None);
    }

    #[test]
    fn an_agent_that_never_comes_is_reported_once() {
        let mut sign_in = StreamedSignIn::ended(at(0));
        assert!(matches!(
            sign_in.step(at(5_000), ConsoleHolder::User(863)),
            SignInStep::Hold { .. }
        ));
        assert_eq!(
            sign_in.step(HOLD_DELIVERY, ConsoleHolder::User(863)),
            SignInStep::Undelivered { uid: 863 }
        );
        assert_eq!(
            sign_in.step(HOLD_DELIVERY + at(1), ConsoleHolder::User(863)),
            SignInStep::Done
        );
    }
}
