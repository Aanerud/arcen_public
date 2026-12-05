// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A display manager's login screen that never reached its virtual terminal.
//!
//! When a console session ends, GDM 40 opens a new login screen session on
//! virtual terminal 1 and, before it starts the X server, switches the
//! console to that terminal and waits for the switch (`VT_ACTIVATE`, then
//! `VT_WAITACTIVE`). The switch is asked of the ending session's terminal,
//! which logind still holds in process mode. When the login screen opens
//! quickly — the display manager's account still has a running user
//! manager, kept alive by a login screen that is still closing (an
//! `ibus-daemon` a crashed greeter shell left behind, or the one that just
//! took a sign-in) — logind restores that terminal to automatic mode
//! before it answers the request, and restoring the mode drops the pending
//! switch. GDM then waits forever: its login screen session is `online`,
//! never `active`, with no X server and no shell; the console shows an
//! empty text terminal; and every remote-first sign-in finds no login
//! screen to hand to.
//!
//! Switching the console to that terminal ends the wait: GDM starts the X
//! server and the shell as it always does. This module decides when the
//! Pier does that ([`step`], [`StalledLoginScreens`]): only for a login
//! screen on the console seat that is not in front and has none of its own
//! processes running (the display manager's worker, which runs as root,
//! is all there is), and only while no other session is in front of the
//! seat — Arcen never switches anybody away. The Linux Pier gathers the
//! facts (logind sessions, the login screen session's processes) and asks
//! logind to activate the session.
//!
//! A login screen GDM has finished can also be kept by a process that
//! outlived its X server (an `ibus-daemon`): logind keeps a finished
//! session's processes while it is not told to kill them, so the session
//! stays `closing` and the display manager's account manager runs on. GDM
//! leaves it so after a sign-in at the desk as after Arcen's (#569).
//! [`lingering_login_screens`] finds those login screens, and the Pier
//! signals each one's own scope ([`LEFTOVER_SIGNALS`]); logind ignores
//! `TerminateSession` for a session that is already closing.

use std::time::{Duration, Instant};

use super::{CONSOLE_SEAT, ConsoleSessionFact};

/// What a remote-first sign-in does next with the login screen it chose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginScreenStep {
    /// Its shell runs: hand it the sign-in.
    Ready,
    /// Waiting for its virtual terminal with nothing in front of the seat:
    /// activate this session (its own id).
    BringToTerminal(String),
    /// Starting, or behind another session: wait.
    Wait,
    /// The session is gone or no longer a login screen.
    Gone,
}

/// Decides the next step for the login screen session `greeter`, from
/// every logind session and whether the login screen's own processes
/// (its display server, its shell) run in it.
#[must_use]
pub fn step(
    sessions: &[ConsoleSessionFact],
    greeter: &str,
    shell_running: bool,
) -> LoginScreenStep {
    let Some(fact) = sessions.iter().find(|s| s.id == greeter) else {
        return LoginScreenStep::Gone;
    };
    if !fact.is_console_greeter() {
        return LoginScreenStep::Gone;
    }
    if shell_running {
        return LoginScreenStep::Ready;
    }
    if waiting_for_terminal(sessions, fact) {
        LoginScreenStep::BringToTerminal(fact.id.clone())
    } else {
        LoginScreenStep::Wait
    }
}

/// A login screen that is not in front while nothing else on the console
/// seat is (no active session at all). The caller knows its own processes
/// do not run.
fn waiting_for_terminal(sessions: &[ConsoleSessionFact], greeter: &ConsoleSessionFact) -> bool {
    greeter.state == "online"
        && !greeter.active
        && !sessions
            .iter()
            .any(|s| s.seat == CONSOLE_SEAT && s.active && s.id != greeter.id)
}

/// How long a login screen must have been waiting for its terminal before
/// the Pier brings it there without a sign-in: GDM itself needs well under
/// a second between opening the session and the switch.
pub const STALL_GRACE: Duration = Duration::from_secs(5);

/// How many times the Pier brings one stalled login screen to its terminal
/// before it leaves it to the display manager.
pub const MAX_ATTEMPTS: u32 = 3;

/// Between two attempts for the same login screen.
pub const RETRY_AFTER: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
struct Seen {
    id: String,
    since: Instant,
    attempts: u32,
    last_attempt: Option<Instant>,
    /// The virtual terminal in front when the stall was first seen (the
    /// ended session's): one the person at the desk switched to since (a
    /// text console's login prompt) is never pulled away from.
    foreground_vt: u32,
}

/// Watches the console for a login screen left waiting for its terminal
/// while no Deck asks for it, so the person at the desk gets the login
/// screen back after a session ends.
#[derive(Debug, Clone, Default)]
pub struct StalledLoginScreens {
    seen: Vec<Seen>,
}

impl StalledLoginScreens {
    /// Records one look at the console (`without_shell`: the login screen
    /// sessions whose own processes do not run; `foreground_vt`: the
    /// virtual terminal in front) and returns the login screen to bring to
    /// its terminal now, if any. Once the terminal in front changes while a
    /// login screen waits, somebody at the desk chose it: that login screen
    /// is left to the next sign-in.
    pub fn observe(
        &mut self,
        sessions: &[ConsoleSessionFact],
        without_shell: &[String],
        foreground_vt: u32,
        now: Instant,
    ) -> Option<String> {
        let waiting: Vec<&ConsoleSessionFact> = sessions
            .iter()
            .filter(|s| {
                s.is_console_greeter()
                    && without_shell.contains(&s.id)
                    && waiting_for_terminal(sessions, s)
            })
            .collect();
        self.seen
            .retain(|seen| waiting.iter().any(|fact| fact.id == seen.id));
        for fact in &waiting {
            if !self.seen.iter().any(|seen| seen.id == fact.id) {
                self.seen.push(Seen {
                    id: fact.id.clone(),
                    since: now,
                    attempts: 0,
                    last_attempt: None,
                    foreground_vt,
                });
            }
        }
        for seen in &mut self.seen {
            if seen.foreground_vt != foreground_vt {
                seen.attempts = MAX_ATTEMPTS;
            }
        }
        let due = self.seen.iter_mut().find(|seen| {
            seen.attempts < MAX_ATTEMPTS
                && now.saturating_duration_since(seen.since) >= STALL_GRACE
                && seen
                    .last_attempt
                    .is_none_or(|last| now.saturating_duration_since(last) >= RETRY_AFTER)
        })?;
        due.attempts += 1;
        due.last_attempt = Some(now);
        Some(due.id.clone())
    }

    /// How many times the login screen `id` has been brought to its
    /// terminal while it kept waiting.
    #[must_use]
    pub fn attempts(&self, id: &str) -> u32 {
        self.seen
            .iter()
            .find(|seen| seen.id == id)
            .map_or(0, |seen| seen.attempts)
    }
}

/// Whether the login screen session `greeter`, which took a remote-first
/// sign-in, is finished but kept by processes it left behind: closing, its
/// leader (the display manager's worker) gone. Ending it removes the
/// leftovers that would keep the display manager's account manager running
/// and let the next login screen lose its terminal switch.
#[must_use]
pub fn finished_but_lingering(fact: &ConsoleSessionFact, leader_alive: bool) -> bool {
    fact.seat == CONSOLE_SEAT && fact.class == "greeter" && fact.state == "closing" && !leader_alive
}

/// The login screens on the console seat that are finished but kept by
/// processes they left behind ([`finished_but_lingering`]), whichever
/// sign-in finished them: GDM finishes a login screen the same way after a
/// sign-in at the desk as after Arcen's, and logind keeps any process that
/// outlives the login screen's X server in its scope while it does not
/// kill a finished session's processes (`KillUserProcesses=no`, the
/// default) (#569). `leader_running` says whether a session's leader
/// process still runs (a zombie does not).
#[must_use]
pub fn lingering_login_screens(
    sessions: &[ConsoleSessionFact],
    leader_running: impl Fn(u32) -> bool,
) -> Vec<String> {
    sessions
        .iter()
        .filter(|fact| {
            finished_but_lingering(fact, fact.leader != 0 && leader_running(fact.leader))
        })
        .map(|fact| fact.id.clone())
        .collect()
}

/// How the processes a finished login screen left behind are ended: the
/// login screen session's own scope is signalled (logind's `KillSession`),
/// politely first. Never logind's `TerminateSession`: logind ignores it for
/// a session that is already closing (systemd's `session_stop` returns
/// early while the session is stopping), so the leftovers stayed (#569).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftoverSignal {
    /// Asked to end.
    Terminate,
    /// Still running after [`LEFTOVER_GRACE`]: killed.
    Kill,
}

impl LeftoverSignal {
    /// The signal's name, as `loginctl kill-session --signal=` takes it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Terminate => "SIGTERM",
            Self::Kill => "SIGKILL",
        }
    }
}

/// The signals, in order, that end a finished login screen's leftovers.
pub const LEFTOVER_SIGNALS: [LeftoverSignal; 2] = [LeftoverSignal::Terminate, LeftoverSignal::Kill];

/// How long leftovers asked to end may take before the next signal.
pub const LEFTOVER_GRACE: Duration = Duration::from_secs(2);

/// How long a login screen stays finished with processes left in it before
/// the Pier's watch ends them: GDM's own teardown takes well under a
/// second, so only processes that outlived it are touched.
pub const LINGER_GRACE: Duration = Duration::from_secs(6);

/// How often the Pier's watch tries again to end the leftovers of one
/// finished login screen, and how many times at most.
pub const LINGER_RETRY_AFTER: Duration = Duration::from_secs(30);
const LINGER_ATTEMPTS: u32 = 3;

#[derive(Debug)]
struct Lingering {
    id: String,
    since: Instant,
    attempts: u32,
    last_attempt: Option<Instant>,
}

/// The Pier's memory of finished login screens kept by leftovers, between
/// its looks at the console: each is ended once it has lingered for
/// [`LINGER_GRACE`], and tried again at most a few times.
#[derive(Debug, Default)]
pub struct LingeringLoginScreens {
    seen: Vec<Lingering>,
}

impl LingeringLoginScreens {
    /// One look, with the ids [`lingering_login_screens`] gave now: the
    /// login screens whose leftovers are to be ended now.
    pub fn observe(&mut self, lingering: &[String], now: Instant) -> Vec<String> {
        self.seen.retain(|seen| lingering.contains(&seen.id));
        for id in lingering {
            if !self.seen.iter().any(|seen| &seen.id == id) {
                self.seen.push(Lingering {
                    id: id.clone(),
                    since: now,
                    attempts: 0,
                    last_attempt: None,
                });
            }
        }
        let mut due = Vec::new();
        for seen in &mut self.seen {
            let ripe = now.saturating_duration_since(seen.since) >= LINGER_GRACE;
            let retry = seen
                .last_attempt
                .is_none_or(|last| now.saturating_duration_since(last) >= LINGER_RETRY_AFTER);
            if ripe && retry && seen.attempts < LINGER_ATTEMPTS {
                seen.attempts += 1;
                seen.last_attempt = Some(now);
                due.push(seen.id.clone());
            }
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, class: &str, state: &str, active: bool) -> ConsoleSessionFact {
        ConsoleSessionFact {
            id: id.into(),
            uid: if class == "greeter" { 42 } else { 1000 },
            user: if class == "greeter" { "gdm" } else { "ana" }.into(),
            seat: CONSOLE_SEAT.into(),
            vtnr: if class == "greeter" { 1 } else { 7 },
            class: class.into(),
            session_type: "x11".into(),
            state: state.into(),
            active,
            service: if class == "greeter" {
                "gdm-launch-environment"
            } else {
                "gdm-password"
            }
            .into(),
            ..ConsoleSessionFact::default()
        }
    }

    fn ssh() -> ConsoleSessionFact {
        ConsoleSessionFact {
            id: "40".into(),
            uid: 0,
            user: "root".into(),
            class: "user".into(),
            session_type: "tty".into(),
            state: "active".into(),
            active: true,
            service: "sshd".into(),
            ..ConsoleSessionFact::default()
        }
    }

    #[test]
    fn a_running_login_screen_takes_the_sign_in() {
        let sessions = [session("c5", "greeter", "active", true)];
        assert_eq!(step(&sessions, "c5", true), LoginScreenStep::Ready);
        // Behind a text terminal the desk switched to, its shell still runs.
        let sessions = [session("c5", "greeter", "online", false)];
        assert_eq!(step(&sessions, "c5", true), LoginScreenStep::Ready);
    }

    #[test]
    fn a_login_screen_that_lost_its_terminal_switch_is_brought_there() {
        // The lab's state after a session ended: the old login screen still
        // closing, the new one online without X, nothing in front; an ssh
        // login elsewhere does not count.
        let sessions = [
            session("c149", "greeter", "closing", false),
            session("c150", "greeter", "online", false),
            ssh(),
        ];
        assert_eq!(
            step(&sessions, "c150", false),
            LoginScreenStep::BringToTerminal("c150".into())
        );
    }

    #[test]
    fn nobody_in_front_of_the_seat_is_switched_away() {
        let sessions = [
            session("c7", "greeter", "online", false),
            session("12", "user", "active", true),
        ];
        assert_eq!(step(&sessions, "c7", false), LoginScreenStep::Wait);
    }

    #[test]
    fn a_starting_login_screen_in_front_is_waited_for() {
        let sessions = [session("c7", "greeter", "active", true)];
        assert_eq!(step(&sessions, "c7", false), LoginScreenStep::Wait);
    }

    #[test]
    fn a_vanished_or_closing_login_screen_is_gone() {
        let sessions = [session("c7", "greeter", "closing", false)];
        assert_eq!(step(&sessions, "c7", false), LoginScreenStep::Gone);
        assert_eq!(step(&sessions, "c8", false), LoginScreenStep::Gone);
        let mut remote = session("c9", "greeter", "online", false);
        remote.seat = String::new();
        assert_eq!(step(&[remote], "c9", false), LoginScreenStep::Gone);
    }

    #[test]
    fn the_desk_gets_its_login_screen_back_after_the_grace_only() {
        let start = Instant::now();
        let sessions = [session("c151", "greeter", "online", false), ssh()];
        let stalled = vec!["c151".to_owned()];
        let mut watch = StalledLoginScreens::default();
        assert_eq!(watch.observe(&sessions, &stalled, 7, start), None);
        assert_eq!(
            watch.observe(&sessions, &stalled, 7, start + Duration::from_secs(2)),
            None
        );
        assert_eq!(
            watch.observe(&sessions, &stalled, 7, start + STALL_GRACE),
            Some("c151".into())
        );
        // Not again at once; again after the retry interval, a bounded
        // number of times.
        assert_eq!(
            watch.observe(
                &sessions,
                &stalled,
                7,
                start + STALL_GRACE + Duration::from_secs(1)
            ),
            None
        );
        let mut at = start + STALL_GRACE;
        for _ in 1..MAX_ATTEMPTS {
            at += RETRY_AFTER;
            assert_eq!(
                watch.observe(&sessions, &stalled, 7, at),
                Some("c151".into())
            );
        }
        at += RETRY_AFTER;
        assert_eq!(watch.observe(&sessions, &stalled, 7, at), None);
        assert_eq!(watch.attempts("c151"), MAX_ATTEMPTS);
    }

    #[test]
    fn a_login_screen_that_starts_or_has_company_is_forgotten() {
        let start = Instant::now();
        let mut watch = StalledLoginScreens::default();
        let waiting = [session("c3", "greeter", "online", false)];
        let stalled = vec!["c3".to_owned()];
        assert_eq!(watch.observe(&waiting, &stalled, 7, start), None);
        // Its shell started: nothing to do, and the clock starts again.
        assert_eq!(
            watch.observe(&waiting, &[], 7, start + Duration::from_secs(3)),
            None
        );
        assert_eq!(
            watch.observe(&waiting, &stalled, 7, start + Duration::from_secs(6)),
            None
        );
        // A session came to the front: never switched away.
        let with_user = [
            session("c3", "greeter", "online", false),
            session("21", "user", "active", true),
        ];
        assert_eq!(
            watch.observe(&with_user, &stalled, 7, start + Duration::from_secs(20)),
            None
        );
        assert_eq!(watch.attempts("c3"), 0);
    }

    #[test]
    fn a_text_console_the_desk_switched_to_is_never_left() {
        let start = Instant::now();
        let mut watch = StalledLoginScreens::default();
        let sessions = [session("c9", "greeter", "online", false)];
        let stalled = vec!["c9".to_owned()];
        assert_eq!(watch.observe(&sessions, &stalled, 7, start), None);
        // Somebody pressed Ctrl+Alt+F3 for a text login prompt.
        assert_eq!(
            watch.observe(&sessions, &stalled, 3, start + STALL_GRACE),
            None
        );
        assert_eq!(
            watch.observe(&sessions, &stalled, 3, start + STALL_GRACE * 10),
            None
        );
    }

    #[test]
    fn only_a_finished_login_screen_without_its_worker_is_ended() {
        let closing = session("c149", "greeter", "closing", false);
        assert!(finished_but_lingering(&closing, false));
        assert!(!finished_but_lingering(&closing, true));
        assert!(!finished_but_lingering(
            &session("c150", "greeter", "online", false),
            false
        ));
        assert!(!finished_but_lingering(
            &session("12", "user", "closing", false),
            false
        ));
    }

    /// #569: whichever sign-in finished it (at the desk or Arcen's), a
    /// closing login screen whose worker has exited is lingering; a user's
    /// closing session, a login screen still running, or one whose worker
    /// still runs (GDM is still finishing it) never is.
    #[test]
    fn every_finished_login_screen_with_leftovers_is_found_and_nothing_else() {
        let mut worker_running = session("c4", "greeter", "closing", false);
        worker_running.leader = 41;
        let mut finished = session("c5", "greeter", "closing", false);
        finished.leader = 51;
        let mut no_leader = session("c6", "greeter", "closing", false);
        no_leader.leader = 0;
        let mut user_closing = session("12", "user", "closing", false);
        user_closing.leader = 61;
        let mut remote = session("c7", "greeter", "closing", false);
        remote.leader = 71;
        remote.seat = String::new();
        let sessions = [
            worker_running,
            finished,
            no_leader,
            user_closing,
            remote,
            session("c8", "greeter", "active", true),
        ];
        assert_eq!(
            lingering_login_screens(&sessions, |pid| pid == 41),
            vec!["c5".to_owned(), "c6".to_owned()]
        );
    }

    #[test]
    fn leftovers_are_asked_to_end_before_they_are_killed() {
        assert_eq!(
            LEFTOVER_SIGNALS.map(LeftoverSignal::name),
            ["SIGTERM", "SIGKILL"]
        );
    }

    #[test]
    fn the_watch_ends_leftovers_only_after_the_grace_and_retries_a_few_times() {
        let start = Instant::now();
        let mut watch = LingeringLoginScreens::default();
        let lingering = vec!["c4".to_owned()];
        // GDM's own teardown is not raced.
        assert!(watch.observe(&lingering, start).is_empty());
        assert!(
            watch
                .observe(&lingering, start + LINGER_GRACE / 2)
                .is_empty()
        );
        assert_eq!(watch.observe(&lingering, start + LINGER_GRACE), lingering);
        assert!(
            watch
                .observe(&lingering, start + LINGER_GRACE * 2)
                .is_empty()
        );
        let mut at = start + LINGER_GRACE;
        for _ in 1..LINGER_ATTEMPTS {
            at += LINGER_RETRY_AFTER;
            assert_eq!(watch.observe(&lingering, at), lingering);
        }
        assert!(
            watch
                .observe(&lingering, at + LINGER_RETRY_AFTER)
                .is_empty()
        );
        // One that finished meanwhile is forgotten; seen again, it starts over.
        assert!(watch.observe(&[], at).is_empty());
        assert!(watch.observe(&lingering, at).is_empty());
        assert_eq!(watch.observe(&lingering, at + LINGER_GRACE), lingering);
    }
}
