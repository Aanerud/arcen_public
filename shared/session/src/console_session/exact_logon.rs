// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Acting on a login session by its number (ADR 0025 §4).
//!
//! Some operating-system actions name a login session only by its number:
//! Windows' `WTSDisconnectSession`, for instance, takes a WTS session id. A
//! number identifies a session only while that session lasts; once it ends,
//! a later logon can be given the same number. A Pier that decided to act
//! on a session and then waited (for a lock screen, for a helper) may no
//! longer be looking at the logon it decided about.
//!
//! So the Pier pins the logon it decided about (the account **and** the
//! operating system's identifier of that one logon, such as a Windows
//! authentication LUID) and reads the session's owner again immediately
//! before each action by number ([`LogonReading::of`]). Only the same logon
//! may be acted on ([`LogonReading::may_act`]); another logon, a session
//! with nobody signed in, or a reading that failed is refused. An action
//! bound to the logon itself (a helper started with that logon's own token)
//! needs no re-read.

/// What a fresh read of a session's owner says about the logon an action
/// was decided for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogonReading {
    /// The same account in the same logon.
    Same,
    /// Another logon holds the number now, or nobody is signed in to it:
    /// the session decided about is not there to act on.
    Other,
    /// The owner could not be read: it is not proved, so it is refused.
    Unreadable,
}

impl LogonReading {
    /// The reading of `read`, the session's owner now (`None`: nobody is
    /// signed in to the session, or it is gone), against `pinned`, the
    /// owner the action was decided for. An owner names its account and
    /// its logon; two owners are the same logon only when both match.
    #[must_use]
    pub fn of<Owner: PartialEq, Error>(pinned: &Owner, read: Result<Option<Owner>, Error>) -> Self {
        match read {
            Ok(Some(owner)) if owner == *pinned => Self::Same,
            Ok(_) => Self::Other,
            Err(_) => Self::Unreadable,
        }
    }

    /// Whether an action naming the session only by its number may run.
    #[must_use]
    pub const fn may_act(self) -> bool {
        matches!(self, Self::Same)
    }
}

#[cfg(test)]
mod tests {
    use super::LogonReading;

    #[derive(Debug, PartialEq)]
    struct Owner {
        account: &'static str,
        logon: u64,
    }

    const PINNED: Owner = Owner {
        account: "S-1-5-21-1-2-3-1001",
        logon: 0x3e7_0001,
    };

    #[test]
    fn only_the_logon_decided_about_may_be_acted_on_by_number() {
        let same = LogonReading::of(
            &PINNED,
            Ok::<_, ()>(Some(Owner {
                account: "S-1-5-21-1-2-3-1001",
                logon: 0x3e7_0001,
            })),
        );
        assert_eq!(same, LogonReading::Same);
        assert!(same.may_act());

        // The same account signed in again under the same number is another
        // logon.
        let relogon = LogonReading::of(
            &PINNED,
            Ok::<_, ()>(Some(Owner {
                account: "S-1-5-21-1-2-3-1001",
                logon: 0x3e7_0002,
            })),
        );
        assert_eq!(relogon, LogonReading::Other);
        assert!(!relogon.may_act());

        let other_account = LogonReading::of(
            &PINNED,
            Ok::<_, ()>(Some(Owner {
                account: "S-1-5-21-1-2-3-1002",
                logon: 0x3e7_0001,
            })),
        );
        assert_eq!(other_account, LogonReading::Other);

        let gone = LogonReading::of(&PINNED, Ok::<_, ()>(None));
        assert_eq!(gone, LogonReading::Other);
        assert!(!gone.may_act());

        let unreadable = LogonReading::of(&PINNED, Err::<Option<Owner>, _>("access denied"));
        assert_eq!(unreadable, LogonReading::Unreadable);
        assert!(!unreadable.may_act());
    }
}
