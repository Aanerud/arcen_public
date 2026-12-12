// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! One writer of a session's display topology at a time (#553).
//!
//! A Pier session's displays can have several writers in several
//! processes: the session's own apply and restore, a crash watchdog that
//! replays the display journal once the session's process is gone, and a
//! privileged replay the service starts when the session could not restore
//! (behind the lock screen, on a secure desktop). Each orders itself against
//! the display journal, but nothing ordered the processes: a watchdog still
//! replaying an ended session's journal, or a privileged replay, could
//! change the displays while the next session applied its own, or replay
//! that next session's journal under it. Windows' shell composed the whole
//! desktop black once after exactly such a quick quit and reconnect.
//!
//! Every writer therefore takes the one authority before it changes the
//! displays and keeps it until the change is proved, so a restore always
//! finishes before the next apply starts. A rollback is a change too, and so
//! is a replay that outlives the wait for it: the authority is held until
//! the native work itself ends. The journal path is shared by successive
//! sessions, so a watchdog replays only the journal of the session it
//! watches ([`WatchedJournal`]). The platform adapter holds it in
//! an operating-system object a dead holder releases ([`Acquired::HolderDied`]).
//! A writer never waits for it without end: past [`Writer::longest_wait`] it
//! goes on without it and says so ([`Acquired::TimedOut`]), because a
//! refused session or a restore never attempted is worse than the race. A
//! crash watchdog is the exception ([`WatchedJournal::may_change`]): it
//! changes or removes a journal only under the authority, judged its own
//! there, and otherwise leaves it to the next session's replay or the
//! service's, which change the displays only under the authority too.

use std::time::Duration;

/// A wait shorter than this found the authority free.
pub const CONTENDED_AFTER: Duration = Duration::from_millis(20);

/// Who changes the displays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Writer {
    /// A session replaying an earlier journal and applying its own displays,
    /// until the result is proved.
    Apply,
    /// A session giving the displays back as it ends.
    Restore,
    /// A crash watchdog replaying the journal of a session process that is
    /// gone.
    Watchdog,
    /// The service's privileged replay of a journal the session left.
    ServiceReplay,
}

impl Writer {
    /// Stable token for logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Apply => "apply",
            Self::Restore => "restore",
            Self::Watchdog => "watchdog",
            Self::ServiceReplay => "service_replay",
        }
    }

    /// The longest this writer waits for the authority before it goes on
    /// without it. An apply waits for a restore and its proof (a topology
    /// settle of a few seconds, attempted more than once), and its own
    /// setup budget bounds it further. A restore runs while its process is
    /// leaving and is given little. The replays have no session waiting on
    /// them and outwait a session's restore.
    #[must_use]
    pub const fn longest_wait(self) -> Duration {
        match self {
            Self::Apply => Duration::from_secs(15),
            Self::Restore => Duration::from_secs(5),
            Self::Watchdog | Self::ServiceReplay => Duration::from_secs(20),
        }
    }
}

/// How a writer came by the authority, or why it goes on without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acquired {
    /// Nobody held it.
    Free,
    /// Another writer held it; this one waited for it to finish.
    AfterWait,
    /// Its holder ended without releasing it (a process that was killed or
    /// crashed mid-change); the operating system handed it over. Whatever
    /// that holder changed may be half done, which the journal replay that
    /// follows is for.
    HolderDied,
    /// This process already holds it: the outer holder orders this change.
    AlreadyHeld,
    /// It stayed held past [`Writer::longest_wait`]; the writer goes on
    /// without it.
    TimedOut,
    /// The platform object could not be opened; the writer goes on without
    /// it.
    Unavailable,
}

impl Acquired {
    /// What a completed wait of `waited` gives.
    #[must_use]
    pub fn after_wait(waited: Duration, holder_died: bool) -> Self {
        if holder_died {
            Self::HolderDied
        } else if waited < CONTENDED_AFTER {
            Self::Free
        } else {
            Self::AfterWait
        }
    }

    /// Stable token for logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::AfterWait => "after_wait",
            Self::HolderDied => "holder_died",
            Self::AlreadyHeld => "already_held",
            Self::TimedOut => "timed_out",
            Self::Unavailable => "unavailable",
        }
    }

    /// Whether the writer's change is ordered against every other writer.
    #[must_use]
    pub const fn ordered(self) -> bool {
        !matches!(self, Self::TimedOut | Self::Unavailable)
    }

    /// Whether the field log should keep it: a writer that goes on
    /// unordered, or one that took over from a holder that died.
    #[must_use]
    pub const fn worth_warning(self) -> bool {
        matches!(self, Self::HolderDied | Self::TimedOut | Self::Unavailable)
    }
}

/// What the size a session's apply sets comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyBasis {
    /// The size the Deck asked for.
    DeckRequest,
    /// The host's own desktop, read before the apply: a Deck that
    /// enumerated no display is served the host's size.
    HostDesktop,
}

impl ApplyBasis {
    /// Whether the apply may go on holding the authority as `acquired`
    /// says: only ordered against every other writer, whatever its basis.
    /// One built on the host's desktop would plan on a size another writer
    /// may change or restore under it. One that sets the Deck's size would
    /// let a writer still running past its wait (an earlier session's
    /// rollback worker, a watchdog) restore over the new layout (#969). A
    /// session that cannot take the authority is refused before it reads,
    /// replays or changes a display.
    #[must_use]
    pub const fn may_go_on(self, acquired: Acquired) -> bool {
        match self {
            Self::DeckRequest | Self::HostDesktop => acquired.ordered(),
        }
    }
}

/// What a crash watchdog finds at the journal's path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalFound<'a> {
    /// No journal.
    Nothing,
    /// A journal that could not be read: whose it is cannot be told.
    Unreadable,
    /// A journal stamped with this generation (`None`: it carries none,
    /// which no stamping session wrote).
    Stamped(Option<&'a str>),
}

/// Whose display journal a crash watchdog finds at the journal's path.
///
/// Each session process stamps the journals it writes with a generation of
/// its own and hands that generation to its watchdog. The path is shared:
/// the next session replays a dead session's journal and arms its own
/// there. A watchdog that woke late, or waited for the authority while the
/// next session applied, must never replay or remove that next session's
/// journal, which would undo the live session's displays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchedJournal {
    /// No journal: its session restored it, or a later session replayed it.
    Gone,
    /// The journal of the session this watchdog watches.
    Watched,
    /// Another session's journal: left alone.
    Successor,
    /// A journal whose generation could not be read: it may be this
    /// session's or a later one's. Watched for, never changed or removed.
    Unproven,
}

impl WatchedJournal {
    /// Judges the journal found at the path. `watching` is the generation
    /// the watchdog was given. A watchdog given none can prove no journal
    /// its own, whatever it carries: every journal it finds is
    /// [`Self::Unproven`], left for the next session's or the service's
    /// replay.
    #[must_use]
    pub fn judge(watching: Option<&str>, found: JournalFound<'_>) -> Self {
        match (watching, found) {
            (_, JournalFound::Nothing) => Self::Gone,
            (None, _) | (Some(_), JournalFound::Unreadable) => Self::Unproven,
            (Some(watching), JournalFound::Stamped(Some(found))) if watching == found => {
                Self::Watched
            }
            (Some(_), JournalFound::Stamped(_)) => Self::Successor,
        }
    }

    /// Whether it is the journal of the session this watchdog watches.
    #[must_use]
    pub const fn is_watched(self) -> bool {
        matches!(self, Self::Watched)
    }

    /// Whether the watchdog keeps waiting for its session to end: a
    /// journal that may still be its own keeps it watching.
    #[must_use]
    pub const fn keeps_watching(self) -> bool {
        matches!(self, Self::Watched | Self::Unproven)
    }

    /// Whether the watchdog may replay or remove the journal it judged,
    /// holding the authority as `acquired` says: only its own session's,
    /// judged under the authority. Without the authority another writer
    /// may be arming or replaying a journal at the same path, so the
    /// watchdog cannot prove the journal it would change is the one it
    /// judged, and leaves it to the next session's or the service's replay.
    #[must_use]
    pub const fn may_change(self, acquired: Acquired) -> bool {
        matches!(self, Self::Watched) && acquired.ordered()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watchdog_never_takes_a_later_sessions_journal_for_its_own() {
        let mine = Some("generation-a");
        assert_eq!(
            WatchedJournal::judge(mine, JournalFound::Stamped(Some("generation-a"))),
            WatchedJournal::Watched
        );
        // The next session replayed this one's journal and armed its own at
        // the same path.
        assert_eq!(
            WatchedJournal::judge(mine, JournalFound::Stamped(Some("generation-b"))),
            WatchedJournal::Successor
        );
        assert_eq!(
            WatchedJournal::judge(mine, JournalFound::Stamped(None)),
            WatchedJournal::Successor
        );
        assert_eq!(
            WatchedJournal::judge(mine, JournalFound::Nothing),
            WatchedJournal::Gone
        );
        assert!(!WatchedJournal::Successor.is_watched());
        assert!(!WatchedJournal::Gone.is_watched());
    }

    /// A watchdog given no generation cannot tell its session's journal
    /// from a later one's: it changes none, stamped or not, readable or
    /// not, even holding the authority.
    #[test]
    fn a_watchdog_without_a_generation_never_changes_a_journal() {
        for found in [
            JournalFound::Stamped(None),
            JournalFound::Stamped(Some("generation-b")),
            JournalFound::Unreadable,
        ] {
            let judged = WatchedJournal::judge(None, found);
            assert_eq!(judged, WatchedJournal::Unproven);
            assert!(!judged.is_watched());
            for acquired in [Acquired::Free, Acquired::AfterWait, Acquired::HolderDied] {
                assert!(!judged.may_change(acquired));
            }
        }
        assert_eq!(
            WatchedJournal::judge(None, JournalFound::Nothing),
            WatchedJournal::Gone
        );
    }

    #[test]
    fn a_watchdog_changes_only_a_journal_it_proved_its_own_under_the_authority() {
        let mine = Some("generation-a");
        // A journal it cannot read may be a later session's: watched for,
        // never replayed or removed.
        let unreadable = WatchedJournal::judge(mine, JournalFound::Unreadable);
        assert_eq!(unreadable, WatchedJournal::Unproven);
        assert!(unreadable.keeps_watching());
        assert!(!unreadable.may_change(Acquired::Free));
        // Its own journal, but without the authority: another writer may be
        // arming or replaying one at the same path.
        let own = WatchedJournal::judge(mine, JournalFound::Stamped(Some("generation-a")));
        for unordered in [Acquired::TimedOut, Acquired::Unavailable] {
            assert!(!own.may_change(unordered));
        }
        for ordered in [Acquired::Free, Acquired::AfterWait, Acquired::HolderDied] {
            assert!(own.may_change(ordered));
        }
        assert!(!WatchedJournal::Successor.keeps_watching());
        assert!(!WatchedJournal::Gone.keeps_watching());
    }

    #[test]
    fn an_apply_never_goes_on_unordered() {
        for unordered in [Acquired::TimedOut, Acquired::Unavailable] {
            assert!(!ApplyBasis::HostDesktop.may_go_on(unordered));
            assert!(!ApplyBasis::DeckRequest.may_go_on(unordered));
        }
        for ordered in [Acquired::Free, Acquired::AfterWait, Acquired::HolderDied] {
            assert!(ApplyBasis::HostDesktop.may_go_on(ordered));
            assert!(ApplyBasis::DeckRequest.may_go_on(ordered));
        }
    }

    #[test]
    fn an_uncontended_wait_is_free_and_a_contended_one_is_reported() {
        assert_eq!(Acquired::after_wait(Duration::ZERO, false), Acquired::Free);
        assert_eq!(
            Acquired::after_wait(Duration::from_millis(1_800), false),
            Acquired::AfterWait
        );
        assert!(Acquired::AfterWait.ordered());
        assert!(!Acquired::AfterWait.worth_warning());
    }

    #[test]
    fn a_holder_that_died_hands_the_authority_over_with_a_warning() {
        let acquired = Acquired::after_wait(Duration::ZERO, true);
        assert_eq!(acquired, Acquired::HolderDied);
        assert!(acquired.ordered());
        assert!(acquired.worth_warning());
    }

    #[test]
    fn a_writer_that_goes_on_unordered_is_always_a_warning() {
        for acquired in [Acquired::TimedOut, Acquired::Unavailable] {
            assert!(!acquired.ordered());
            assert!(acquired.worth_warning());
        }
        assert!(Acquired::AlreadyHeld.ordered());
    }

    #[test]
    fn a_restore_is_never_kept_waiting_longer_than_an_apply_or_a_replay() {
        // The leaving session's restore must not outwait the replays that
        // follow it, nor the next session's apply, which waits for it.
        assert!(Writer::Restore.longest_wait() < Writer::Apply.longest_wait());
        assert!(Writer::Apply.longest_wait() < Writer::Watchdog.longest_wait());
        assert_eq!(
            Writer::Watchdog.longest_wait(),
            Writer::ServiceReplay.longest_wait()
        );
    }
}
