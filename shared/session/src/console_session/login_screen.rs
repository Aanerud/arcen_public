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
//!
//! A login screen can also be stranded on its own terminal (#616). A
//! desktop that shares that terminal (an Arcen dedicated desktop runs on
//! virtual terminal 1, GDM's login screen terminal) is made active by
//! logind, which pauses the login screen's input, and its X server takes
//! the terminal over from the login screen's own X server and leaves it in
//! text mode when it ends. logind makes a session active only when the
//! terminal in front changes, and the terminal never left 1, so the login
//! screen stays `online`, never `active`, its input paused, and its X
//! server, which no longer owns the terminal, never takes the console
//! back: making it active again (a switch away and back) resumes its input
//! devices in logind but not in its X server. The desk sees no login
//! screen and its keyboard and mouse do nothing. [`StrandedLoginScreens`]
//! finds such a login screen and [`LoginScreenReplacement`] replaces it:
//! its session is ended, and the console is switched to a spare terminal
//! and back; GDM then puts a new login screen on its initial terminal
//! (GDM 40 `on_vt_changed`, `ensure_display_for_seat`), active and with
//! its input, exactly as when the person at the desk presses
//! Ctrl+Alt+F2 and Ctrl+Alt+F1.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{CONSOLE_SEAT, ConsoleSessionFact, LoginScreen};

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
    /// The virtual terminal in front when the login screen was first seen
    /// in need of help: one the person at the desk switched to since (a
    /// text console's login prompt) is never pulled away from.
    foreground_vt: u32,
}

/// The Pier's memory of login screens in need of help between its looks
/// at the console: each is helped once it has needed it for
/// [`STALL_GRACE`], again after [`RETRY_AFTER`], at most [`MAX_ATTEMPTS`]
/// times, and never once the terminal in front changed.
#[derive(Debug, Clone, Default)]
struct Watch {
    seen: Vec<Seen>,
}

impl Watch {
    fn observe(&mut self, needing: &[&str], foreground_vt: u32, now: Instant) -> Option<String> {
        self.seen.retain(|seen| needing.contains(&seen.id.as_str()));
        for id in needing {
            if !self.seen.iter().any(|seen| seen.id == *id) {
                self.seen.push(Seen {
                    id: (*id).to_owned(),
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

    fn attempts(&self, id: &str) -> u32 {
        self.seen
            .iter()
            .find(|seen| seen.id == id)
            .map_or(0, |seen| seen.attempts)
    }
}

/// Watches the console for a login screen left waiting for its terminal
/// while no Deck asks for it, so the person at the desk gets the login
/// screen back after a session ends.
#[derive(Debug, Clone, Default)]
pub struct StalledLoginScreens {
    watch: Watch,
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
        let waiting: Vec<&str> = sessions
            .iter()
            .filter(|s| {
                s.is_console_greeter()
                    && without_shell.contains(&s.id)
                    && waiting_for_terminal(sessions, s)
            })
            .map(|s| s.id.as_str())
            .collect();
        self.watch.observe(&waiting, foreground_vt, now)
    }

    /// How many times the login screen `id` has been brought to its
    /// terminal while it kept waiting.
    #[must_use]
    pub fn attempts(&self, id: &str) -> u32 {
        self.watch.attempts(id)
    }
}

/// The PAM service GDM opens its own login screen sessions with. Only
/// such a session is ever ended to be replaced: another display manager's
/// login screen (another product's, on a host where it is the display
/// manager) is never touched.
pub const GDM_LOGIN_SCREEN_SERVICE: &str = "gdm-launch-environment";

/// Whether `session` is GDM's own login screen on the console seat.
#[must_use]
pub fn is_gdm_login_screen(session: &ConsoleSessionFact) -> bool {
    session.is_console_greeter() && session.service == GDM_LOGIN_SCREEN_SERVICE
}

/// Whether `other` keeps the console from the login screen on terminal
/// `vt`: it is on the console seat and in front, or it shares that
/// terminal while it runs. A session that is closing on that terminal (the
/// desktop that took it, ended) is not: logind keeps it `active` until its
/// last process has gone, and with `KillUserProcesses=no` a process that
/// left its process group can keep it closing for as long as it runs.
fn holds_console(other: &ConsoleSessionFact, vt: u32) -> bool {
    in_front(other, vt)
        || (other.seat == CONSOLE_SEAT && other.vtnr == vt && other.state != "closing")
}

/// Whether `other` is in front of the console seat, a session closing on
/// terminal `vt` aside ([`holds_console`]).
fn in_front(other: &ConsoleSessionFact, vt: u32) -> bool {
    let closing_on_terminal = other.state == "closing" && other.vtnr == vt;
    other.seat == CONSOLE_SEAT && other.active && !closing_on_terminal
}

/// Whether the login screen `greeter` is stranded on its own terminal
/// (#616): GDM's own login screen, its terminal in front, but logind does
/// not count it active (`online`, its input paused) while no other session
/// holds the console ([`holds_console`]: in front of the seat, or running
/// on its terminal; a desktop closing on its terminal does not). The
/// caller knows its own processes (its X server, its shell) run; a
/// terminal number of 0 is an unread value and never matches.
#[must_use]
pub fn stranded_on_own_terminal(
    sessions: &[ConsoleSessionFact],
    greeter: &ConsoleSessionFact,
    foreground_vt: u32,
) -> bool {
    is_gdm_login_screen(greeter)
        && greeter.state == "online"
        && !greeter.active
        && greeter.vtnr != 0
        && greeter.vtnr == foreground_vt
        && !sessions
            .iter()
            .any(|s| s.id != greeter.id && holds_console(s, greeter.vtnr))
}

/// The terminal the console is switched through to give GDM its login
/// screen back: the kernel's last virtual terminal. It is above the text
/// logins logind starts by itself on a switch (`NAutoVTs`, `ReserveVT`,
/// 6 by default) and the terminals display managers and X servers take
/// (the lowest free one), so the switch starts nothing and shows a blank
/// text console for a moment.
pub const SPARE_TERMINAL: u32 = 63;

/// [`SPARE_TERMINAL`], unless it is the login screen's own or any session
/// holds it.
#[must_use]
pub fn spare_terminal(sessions: &[ConsoleSessionFact], vt: u32) -> Option<u32> {
    (vt != SPARE_TERMINAL && !sessions.iter().any(|s| s.vtnr == SPARE_TERMINAL))
        .then_some(SPARE_TERMINAL)
}

/// Watches the console for a login screen stranded on its own terminal
/// ([`stranded_on_own_terminal`]) while no Deck asks for it, so the person
/// at the desk gets a working login screen back after a desktop that
/// shared its terminal ends.
///
/// It is also the Pier's circuit breaker for replacements, for as long as
/// the Pier runs: GDM is asked for a login screen at most once, and
/// replacements stop after [`MAX_FAILED_REPLACEMENTS`] in a row failed,
/// until somebody signs in on the console seat ([`signed_in`]: a user's
/// session in front, an Arcen dedicated desktop or a text console login
/// included). A GDM login screen in front never closes the breaker: the
/// Pier may have caused it (a login screen GDM was asked for that arrives
/// late, one the stalled-login-screen watch brought to its terminal). A
/// contended console, on which every new login screen comes up stranded,
/// therefore costs a bounded number of replacements and at most one request
/// to GDM per sign-in, not one a minute.
#[derive(Debug, Clone, Default)]
pub struct StrandedLoginScreens {
    watch: Watch,
    failures: u32,
    ask_spent: bool,
    /// The sessions there were when GDM was last asked for a login screen:
    /// a GDM login screen first seen after it is the Pier's own.
    request_baseline: Option<Vec<String>>,
    /// The login screens the Pier caused (the last few): one a request
    /// brought, or one the stalled-login-screen watch activated. A
    /// replacement that ends on one of them is not a recovery.
    produced: Vec<String>,
}

/// Whether somebody signed in on the console seat: a user's session there
/// is in front and not closing (a desktop at the desk, an Arcen dedicated
/// desktop, a text console login). Only this closes the Pier's circuit
/// breaker.
#[must_use]
pub fn signed_in(sessions: &[ConsoleSessionFact]) -> bool {
    sessions
        .iter()
        .any(|s| s.seat == CONSOLE_SEAT && s.class == "user" && s.active && s.state != "closing")
}

/// What the Pier does about a stranded login screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StrandedAction {
    /// Replace it.
    Replace(LoginScreenReplacement),
    /// Leave it: it may not be replaced on this host.
    Leave {
        /// The stranded login screen's session.
        greeter: String,
        /// Why.
        reason: StrandedLeave,
    },
}

/// Why a stranded login screen is left as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrandedLeave {
    /// GDM's login screen is not the console's sign-in surface (another
    /// product is the display manager, ADR 0025 §8): GDM is never asked
    /// for a login screen there, so none is ended either.
    LoginScreenNotShown(LoginScreen),
}

impl StrandedLeave {
    /// A stable label for logs.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::LoginScreenNotShown(login_screen) => login_screen.token(),
        }
    }
}

/// How many replacements in a row may fail before the Pier stops
/// replacing stranded login screens (until the console is seen healthy).
pub const MAX_FAILED_REPLACEMENTS: u32 = 3;

/// How many login screens the Pier caused are remembered.
const PRODUCED_REMEMBERED: usize = 8;

/// How one replacement ended, as the Pier's circuit breaker counts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplacementOutcome {
    /// A new GDM login screen is in front: its session.
    Replaced(String),
    /// Left as it was because somebody acted (a session in front, another
    /// terminal chosen) or it was not GDM's: not a failure.
    Left,
    /// No login screen came back.
    Failed(ReplacementFailure),
}

/// Why a replacement failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplacementFailure {
    /// No login screen came to the front ([`ReplacementAbandon::NoLoginScreen`]).
    NoLoginScreen,
    /// The console could not be switched back to the login screen's
    /// terminal.
    SwitchBack,
    /// [`REPLACEMENT_BUDGET`] ran out.
    TimedOut,
}

impl ReplacementFailure {
    /// A stable label for logs.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::NoLoginScreen => "no_login_screen",
            Self::SwitchBack => "switch_back_failed",
            Self::TimedOut => "timed_out",
        }
    }
}

impl StrandedLoginScreens {
    /// Records one look at the console (`without_shell`: the login screen
    /// sessions whose own processes do not run; `foreground_vt`: the
    /// virtual terminal in front; `login_screen`: whether GDM's login
    /// screen is the console's, asked only for a login screen that is due)
    /// and returns what to do now, if anything: after [`STALL_GRACE`], at
    /// most [`MAX_ATTEMPTS`] times per login screen, never once the
    /// terminal in front changed, never without a spare terminal to switch
    /// through, never while the circuit breaker is open, and a replacement
    /// only where GDM's login screen is [`LoginScreen::Shown`].
    pub fn observe(
        &mut self,
        sessions: &[ConsoleSessionFact],
        without_shell: &[String],
        foreground_vt: u32,
        login_screen: impl FnOnce() -> LoginScreen,
        now: Instant,
    ) -> Option<StrandedAction> {
        if signed_in(sessions) {
            self.failures = 0;
            self.ask_spent = false;
            self.request_baseline = None;
            self.produced.clear();
        } else if let Some(baseline) = &self.request_baseline {
            let late: Vec<String> = sessions
                .iter()
                .filter(|s| is_gdm_login_screen(s) && !baseline.contains(&s.id))
                .map(|s| s.id.clone())
                .collect();
            for id in late {
                self.caused(&id);
            }
        }
        let stranded: Vec<&ConsoleSessionFact> = if self.open() {
            Vec::new()
        } else {
            sessions
                .iter()
                .filter(|s| {
                    !without_shell.contains(&s.id)
                        && stranded_on_own_terminal(sessions, s, foreground_vt)
                        && spare_terminal(sessions, s.vtnr).is_some()
                })
                .collect()
        };
        let ids: Vec<&str> = stranded.iter().map(|s| s.id.as_str()).collect();
        let id = self.watch.observe(&ids, foreground_vt, now)?;
        let greeter = stranded.iter().find(|s| s.id == id)?;
        let login_screen = login_screen();
        if !login_screen.may_ask_for_login_screen() {
            return Some(StrandedAction::Leave {
                greeter: id,
                reason: StrandedLeave::LoginScreenNotShown(login_screen),
            });
        }
        Some(StrandedAction::Replace(LoginScreenReplacement {
            greeter: id,
            vt: greeter.vtnr,
            spare: spare_terminal(sessions, greeter.vtnr)?,
            may_ask: !self.ask_spent,
            stranded: Stranded::Present,
            parked: false,
            resumes: 0,
            switches: 0,
            requested_with: None,
            last_switch: None,
        }))
    }

    /// Records how a replacement ended (`request`: the sessions there were
    /// when it asked GDM for a login screen, if it did,
    /// [`LoginScreenReplacement::request`]). Returns the failure that
    /// opened the circuit breaker now, once, so it is reported.
    pub fn finished(
        &mut self,
        outcome: &ReplacementOutcome,
        request: Option<Vec<String>>,
    ) -> Option<ReplacementFailure> {
        if let Some(baseline) = request {
            self.ask_spent = true;
            self.request_baseline = Some(baseline);
        }
        match outcome {
            ReplacementOutcome::Replaced(greeter) => {
                // A login screen the Pier caused is not a recovery.
                if !self.pier_caused(greeter) {
                    self.failures = 0;
                }
                None
            }
            ReplacementOutcome::Left => None,
            ReplacementOutcome::Failed(failure) => {
                self.failures = self.failures.saturating_add(1);
                (self.failures == MAX_FAILED_REPLACEMENTS).then_some(*failure)
            }
        }
    }

    /// Whether replacements are stopped (the circuit breaker is open).
    #[must_use]
    pub const fn open(&self) -> bool {
        self.failures >= MAX_FAILED_REPLACEMENTS
    }

    /// Records that the Pier brought the login screen `id` to the front
    /// itself (the stalled-login-screen watch activated it).
    pub fn activated(&mut self, id: &str) {
        self.caused(id);
    }

    fn caused(&mut self, id: &str) {
        if !self.produced.iter().any(|known| known == id) {
            self.produced.push(id.to_owned());
            if self.produced.len() > PRODUCED_REMEMBERED {
                self.produced.remove(0);
            }
        }
    }

    /// Whether the Pier caused the login screen `id`: one it activated, or
    /// one first seen after it asked GDM for a login screen.
    fn pier_caused(&self, id: &str) -> bool {
        self.produced.iter().any(|known| known == id)
            || self
                .request_baseline
                .as_ref()
                .is_some_and(|baseline| !baseline.iter().any(|known| known == id))
    }

    /// How many times the login screen `id` has been replaced while it
    /// stayed stranded.
    #[must_use]
    pub fn attempts(&self, id: &str) -> u32 {
        self.watch.attempts(id)
    }
}

/// How many times one replacement switches the console through the spare
/// terminal before it asks the display manager for a login screen itself.
pub const MAX_SWITCHES: u32 = 3;

/// How long after a switch, or after asking the display manager, it is
/// given to put its new login screen in front (GDM 40 needs about a
/// second).
pub const SWITCH_SETTLE: Duration = Duration::from_secs(5);

/// The shortest time the console stays on the spare terminal. GDM learns
/// of a switch when its main loop reads the terminal in front, and ignores
/// a change back to the terminal it last read: a switch back before it
/// read the spare one would go unseen.
pub const SPARE_MIN_DWELL: Duration = Duration::from_millis(500);

/// The longest time the console stays on the spare terminal.
pub const SPARE_MAX_DWELL: Duration = Duration::from_secs(3);

/// The longest one replacement runs, the new login screen's shell
/// included; the Pier holds off console sign-ins meanwhile.
pub const REPLACEMENT_BUDGET: Duration = Duration::from_secs(60);

/// Whether the console has stayed on the spare terminal long enough to be
/// switched back: at least [`SPARE_MIN_DWELL`], and logind has seen the
/// switch (no session is in front of the seat, or another one than before
/// it); at most [`SPARE_MAX_DWELL`]. `active_before` is the seat's active
/// session before the switch (empty: none), `active_now` the one now
/// (`None`: unread, never taken for a seen switch).
#[must_use]
pub fn spare_dwell_over(elapsed: Duration, active_before: &str, active_now: Option<&str>) -> bool {
    if elapsed >= SPARE_MAX_DWELL {
        return true;
    }
    elapsed >= SPARE_MIN_DWELL
        && active_now.is_some_and(|now| now.is_empty() || now != active_before)
}

/// What a replacement does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplacementStep {
    /// End the stranded login screen's session (logind
    /// `TerminateSession`): its X server can no longer take its terminal
    /// back.
    End(String),
    /// Wait and look again.
    Wait,
    /// Switch the console to `spare` and back to `back` once the spare
    /// terminal's dwell is over ([`spare_dwell_over`]): GDM puts a new
    /// login screen on its initial terminal when the console comes back to
    /// it with none there.
    SwitchThrough {
        /// The terminal switched to for a moment.
        spare: u32,
        /// The login screen's terminal, switched back to.
        back: u32,
    },
    /// The console is still on the spare terminal a replacement the Pier's
    /// stop interrupted left it on: switch it back to `back` (only while
    /// `spare` is still in front); GDM puts a new login screen there when
    /// none is.
    Return {
        /// The spare terminal in front.
        spare: u32,
        /// The login screen's terminal.
        back: u32,
    },
    /// The switches put no login screen up: ask the display manager for
    /// one (GDM's `CreateTransientDisplay`), once, so the desk is never
    /// left without a login screen after the stranded one was ended.
    AskDisplayManager,
    /// A new login screen is in front of the console seat: its session.
    Done(String),
    /// The console is left as it is.
    Abandon(ReplacementAbandon),
}

/// Why a replacement leaves the console as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplacementAbandon {
    /// Another terminal is in front: somebody at the desk chose it.
    TerminalMoved,
    /// Another session came in front of the seat: never switched away.
    SessionInFront,
    /// The session is no longer GDM's login screen (another display
    /// manager's, or another session under its id): never ended.
    NotGdmLoginScreen,
    /// The display manager put no login screen in front after
    /// [`MAX_SWITCHES`] switches and being asked for one.
    NoLoginScreen,
}

impl ReplacementAbandon {
    /// A stable label for logs.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::TerminalMoved => "terminal_moved",
            Self::SessionInFront => "session_in_front",
            Self::NotGdmLoginScreen => "not_gdm_login_screen",
            Self::NoLoginScreen => "no_login_screen",
        }
    }
}

/// What became of the stranded login screen during its replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stranded {
    /// Still there.
    Present,
    /// This replacement ended it.
    EndedHere,
    /// It went away by itself.
    Vanished,
}

/// One replacement of a login screen stranded on its own terminal: end
/// it, then switch the console through a spare terminal until the display
/// manager's new login screen is in front, and ask the display manager
/// for one when the switches do not, only when it ended the login screen
/// itself and the circuit breaker still allows one. Never switches the
/// console while another session holds it or another terminal was chosen,
/// and never ends a session that is not GDM's login screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginScreenReplacement {
    greeter: String,
    vt: u32,
    spare: u32,
    /// GDM may be asked for a login screen by this replacement.
    may_ask: bool,
    stranded: Stranded,
    /// Resumed with the console on the spare terminal: the first step
    /// returns it.
    parked: bool,
    /// How many times a Pier that started resumed this replacement.
    resumes: u32,
    switches: u32,
    /// The sessions there were when this replacement asked GDM for a login
    /// screen, if it did.
    requested_with: Option<Vec<String>>,
    last_switch: Option<Instant>,
}

impl LoginScreenReplacement {
    /// The stranded login screen's session.
    #[must_use]
    pub fn greeter(&self) -> &str {
        &self.greeter
    }

    /// Its terminal.
    #[must_use]
    pub const fn vt(&self) -> u32 {
        self.vt
    }

    /// Whether this replacement ended the stranded login screen (an
    /// abandoned replacement that ended it left the desk without its
    /// login screen).
    #[must_use]
    pub const fn ended(&self) -> bool {
        matches!(self.stranded, Stranded::EndedHere)
    }

    /// Whether this replacement asked GDM for a login screen.
    #[must_use]
    pub const fn asked(&self) -> bool {
        self.requested_with.is_some()
    }

    /// The sessions there were when this replacement asked GDM for a login
    /// screen, if it did: for [`StrandedLoginScreens::finished`].
    #[must_use]
    pub fn request(&self) -> Option<Vec<String>> {
        self.requested_with.clone()
    }

    /// What a starting Pier needs to finish this replacement if the Pier
    /// stops before it does ([`after_interruption`]); journalled before the
    /// stranded login screen is ended.
    #[must_use]
    pub fn record(&self) -> ReplacementRecord {
        ReplacementRecord {
            greeter: self.greeter.clone(),
            vt: self.vt,
            spare: self.spare,
            resumes: self.resumes,
        }
    }

    /// The step to take now, from every logind session and the terminal in
    /// front.
    pub fn next(
        &mut self,
        sessions: &[ConsoleSessionFact],
        foreground_vt: u32,
        now: Instant,
    ) -> ReplacementStep {
        if let Some(new) = sessions
            .iter()
            .find(|s| s.id != self.greeter && is_gdm_login_screen(s) && s.active)
        {
            return ReplacementStep::Done(new.id.clone());
        }
        if self.parked {
            self.parked = false;
            // Only from the spare terminal itself: a console somebody moved
            // since is theirs.
            if foreground_vt == self.spare {
                self.switches += 1;
                self.last_switch = Some(now);
                return ReplacementStep::Return {
                    spare: self.spare,
                    back: self.vt,
                };
            }
        }
        let settling = self
            .last_switch
            .is_some_and(|at| now.saturating_duration_since(at) < SWITCH_SETTLE);
        // A login screen GDM was asked for comes up on a terminal of its own.
        if self.asked() {
            return if settling {
                ReplacementStep::Wait
            } else {
                ReplacementStep::Abandon(ReplacementAbandon::NoLoginScreen)
            };
        }
        if foreground_vt != self.vt {
            return ReplacementStep::Abandon(ReplacementAbandon::TerminalMoved);
        }
        // Only a session in front counts here: GDM's new login screen runs
        // on the terminal before logind makes it active.
        if sessions
            .iter()
            .any(|s| s.id != self.greeter && in_front(s, self.vt))
        {
            return ReplacementStep::Abandon(ReplacementAbandon::SessionInFront);
        }
        if self.stranded == Stranded::Present {
            match sessions.iter().find(|s| s.id == self.greeter) {
                Some(greeter) if !is_gdm_login_screen(greeter) => {
                    return ReplacementStep::Abandon(ReplacementAbandon::NotGdmLoginScreen);
                }
                Some(_) => {
                    self.stranded = Stranded::EndedHere;
                    return ReplacementStep::End(self.greeter.clone());
                }
                // Gone by itself: nothing to end, and nothing this
                // replacement did to make up for with a request to GDM.
                None => self.stranded = Stranded::Vanished,
            }
        }
        // GDM finishes the display when the session ends; a login screen
        // still running would only be brought back by the switch.
        if sessions
            .iter()
            .any(|s| s.id == self.greeter && s.state != "closing")
        {
            return ReplacementStep::Wait;
        }
        if settling {
            return ReplacementStep::Wait;
        }
        if self.switches >= MAX_SWITCHES {
            if !(self.may_ask && self.ended()) {
                return ReplacementStep::Abandon(ReplacementAbandon::NoLoginScreen);
            }
            self.requested_with = Some(sessions.iter().map(|s| s.id.clone()).collect());
            self.last_switch = Some(now);
            return ReplacementStep::AskDisplayManager;
        }
        self.switches += 1;
        self.last_switch = Some(now);
        ReplacementStep::SwitchThrough {
            spare: self.spare,
            back: self.vt,
        }
    }
}

/// The journal of a login screen replacement in progress (#622): written
/// before the stranded login screen is ended and removed when the
/// replacement finishes, so a Pier that was stopped meanwhile (a restart,
/// an upgrade, a crash) finds out at its next start that the console may
/// be left on the spare terminal or without a login screen, and that it is
/// the Pier's doing ([`after_interruption`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplacementRecord {
    /// The ended login screen's session.
    pub greeter: String,
    /// Its terminal.
    pub vt: u32,
    /// The spare terminal the replacement switches through.
    pub spare: u32,
    /// How many starting Piers resumed it already.
    #[serde(default)]
    pub resumes: u32,
}

/// How many times starting Piers resume one interrupted replacement; after
/// that one only gives the console back from the spare terminal. Only the
/// first resume may ask GDM for a login screen, so a Pier that keeps being
/// stopped mid-way cannot keep asking.
pub const MAX_RESUMES: u32 = 2;

impl ReplacementRecord {
    /// A record read back from the journal, or `None` for anything that is
    /// not one Arcen wrote: a session id of letters and digits, a terminal
    /// below the spare one, and the spare terminal.
    #[must_use]
    pub fn validated(self) -> Option<Self> {
        let id_ok = !self.greeter.is_empty()
            && self.greeter.len() <= 32
            && self.greeter.bytes().all(|b| b.is_ascii_alphanumeric());
        (id_ok && (1..SPARE_TERMINAL).contains(&self.vt) && self.spare == SPARE_TERMINAL)
            .then_some(self)
    }
}

/// What a starting Pier does about a replacement a stop interrupted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterruptedReplacement {
    /// Nothing is left to do: the record is forgotten.
    Settled(InterruptionSettled),
    /// Give the console back from the spare terminal and forget the
    /// record; nothing else (GDM's login screen is no longer the console's
    /// sign-in, or the replacement was resumed before).
    ReturnOnly {
        /// The spare terminal in front.
        spare: u32,
        /// The login screen's terminal.
        back: u32,
    },
    /// Finish the replacement.
    Resume(LoginScreenReplacement),
}

/// Why an interrupted replacement needs nothing more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptionSettled {
    /// A GDM login screen is in front of the seat.
    LoginScreenInFront,
    /// Another session is in front of the seat.
    SessionInFront,
    /// The login screen was not ended (the Pier stopped first): the watch
    /// finds it stranded again if it is.
    LoginScreenStillThere,
    /// Somebody switched the console to another terminal.
    TerminalMoved,
    /// The console is on the login screen's terminal, but GDM's login
    /// screen is no longer the console's sign-in, or the replacement was
    /// resumed before.
    NotResumed,
}

impl InterruptionSettled {
    /// A stable label for logs.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::LoginScreenInFront => "login_screen_in_front",
            Self::SessionInFront => "session_in_front",
            Self::LoginScreenStillThere => "login_screen_still_there",
            Self::TerminalMoved => "terminal_moved",
            Self::NotResumed => "not_resumed",
        }
    }
}

/// Decides, when the Pier starts and finds the journal of a replacement it
/// did not finish (#622), what it does: nothing when the console is fine,
/// someone is in front, the login screen was never ended, or somebody
/// switched terminals; otherwise it gives the console back from the spare
/// terminal and finishes the replacement, the request to GDM included, as
/// [`StrandedLoginScreens`] would (only where GDM's login screen is
/// [`LoginScreen::Shown`], only once per record: [`MAX_RESUMES`]).
#[must_use]
pub fn after_interruption(
    record: &ReplacementRecord,
    sessions: &[ConsoleSessionFact],
    foreground_vt: u32,
    login_screen: LoginScreen,
) -> InterruptedReplacement {
    if sessions.iter().any(|s| is_gdm_login_screen(s) && s.active) {
        return InterruptedReplacement::Settled(InterruptionSettled::LoginScreenInFront);
    }
    if sessions
        .iter()
        .any(|s| s.id != record.greeter && in_front(s, record.vt))
    {
        return InterruptedReplacement::Settled(InterruptionSettled::SessionInFront);
    }
    if sessions
        .iter()
        .any(|s| s.id == record.greeter && s.state != "closing")
    {
        return InterruptedReplacement::Settled(InterruptionSettled::LoginScreenStillThere);
    }
    let resume = login_screen.may_ask_for_login_screen() && record.resumes < MAX_RESUMES;
    if foreground_vt == record.spare {
        if !resume {
            return InterruptedReplacement::ReturnOnly {
                spare: record.spare,
                back: record.vt,
            };
        }
    } else if foreground_vt == record.vt {
        if !resume {
            return InterruptedReplacement::Settled(InterruptionSettled::NotResumed);
        }
    } else {
        return InterruptedReplacement::Settled(InterruptionSettled::TerminalMoved);
    }
    InterruptedReplacement::Resume(LoginScreenReplacement {
        greeter: record.greeter.clone(),
        vt: record.vt,
        spare: record.spare,
        may_ask: record.resumes == 0,
        // The Pier ended it before it stopped.
        stranded: Stranded::EndedHere,
        parked: foreground_vt == record.spare,
        resumes: record.resumes + 1,
        switches: 0,
        requested_with: None,
        last_switch: None,
    })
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

    /// The lab's state (GDM 40, #616) once an Arcen dedicated desktop on
    /// terminal 1 ended: the login screen on terminal 1, its shell running,
    /// `online` and not active, terminal 1 in front, only an ssh login.
    fn stranded() -> Vec<ConsoleSessionFact> {
        vec![session("c58", "greeter", "online", false), ssh()]
    }

    fn dedicated_desktop(state: &str, active: bool) -> ConsoleSessionFact {
        let mut desktop = session("10676", "user", state, active);
        desktop.vtnr = 1;
        desktop.tty = "arcen".into();
        desktop.service = "login".into();
        desktop
    }

    /// [`StrandedLoginScreens::observe`] on a host where GDM's login
    /// screen is the console's: the replacement, if any.
    trait Look {
        fn look(
            &mut self,
            sessions: &[ConsoleSessionFact],
            without_shell: &[String],
            foreground_vt: u32,
            now: Instant,
        ) -> Option<LoginScreenReplacement>;
    }

    impl Look for StrandedLoginScreens {
        fn look(
            &mut self,
            sessions: &[ConsoleSessionFact],
            without_shell: &[String],
            foreground_vt: u32,
            now: Instant,
        ) -> Option<LoginScreenReplacement> {
            match self.observe(
                sessions,
                without_shell,
                foreground_vt,
                || LoginScreen::Shown,
                now,
            )? {
                StrandedAction::Replace(replacement) => Some(replacement),
                StrandedAction::Leave { .. } => {
                    panic!("left on a host whose login screen is shown")
                }
            }
        }
    }

    #[test]
    fn a_login_screen_a_dedicated_desktop_left_behind_is_replaced_after_the_grace() {
        let start = Instant::now();
        let mut watch = StrandedLoginScreens::default();
        assert_eq!(watch.look(&stranded(), &[], 1, start), None);
        let replacement = watch
            .look(&stranded(), &[], 1, start + STALL_GRACE)
            .expect("the stranded login screen is replaced");
        assert_eq!(replacement.greeter(), "c58");
        assert_eq!(replacement.vt(), 1);
        assert_eq!(watch.attempts("c58"), 1);
        // Not again at once.
        assert_eq!(
            watch.look(&stranded(), &[], 1, start + STALL_GRACE * 2),
            None
        );
    }

    #[test]
    fn a_login_screen_is_stranded_only_once_the_desktop_on_its_terminal_ended() {
        let greeter = session("c58", "greeter", "online", false);
        assert!(stranded_on_own_terminal(&stranded(), &greeter, 1));
        // The dedicated desktop still runs (in front, or held behind it).
        for desktop in [
            dedicated_desktop("active", true),
            dedicated_desktop("online", false),
        ] {
            let sessions = [greeter.clone(), desktop, ssh()];
            assert!(!stranded_on_own_terminal(&sessions, &greeter, 1));
        }
        // Ending: logind keeps it closing and active while a leftover
        // process of it runs (`KillUserProcesses=no`); it holds nothing.
        let sessions = [greeter.clone(), dedicated_desktop("closing", true), ssh()];
        assert!(stranded_on_own_terminal(&sessions, &greeter, 1));
        // A user's session closing on another terminal while in front is
        // still in front of the seat.
        let sessions = [greeter.clone(), session("12", "user", "closing", true)];
        assert!(!stranded_on_own_terminal(&sessions, &greeter, 1));
        // Another session in front of the seat, on any terminal.
        let sessions = [greeter.clone(), session("12", "user", "active", true)];
        assert!(!stranded_on_own_terminal(&sessions, &greeter, 1));
        // Another terminal in front (a user's session, a text console), or
        // an unread one.
        assert!(!stranded_on_own_terminal(&stranded(), &greeter, 7));
        assert!(!stranded_on_own_terminal(&stranded(), &greeter, 0));
        // In front, or not GDM's login screen on the console seat.
        let active = session("c58", "greeter", "active", true);
        assert!(!stranded_on_own_terminal(
            std::slice::from_ref(&active),
            &active,
            1
        ));
        let mut remote = greeter.clone();
        remote.seat = String::new();
        assert!(!stranded_on_own_terminal(
            std::slice::from_ref(&remote),
            &remote,
            1
        ));
    }

    /// Another display manager's login screen (a product that is the
    /// host's display manager) is never replaced, whatever its state.
    #[test]
    fn only_gdms_own_login_screen_is_stranded() {
        let mut foreign = session("c58", "greeter", "online", false);
        foreign.service = "other-dm-greeter".into();
        foreign.user = "otherdm".into();
        let sessions = [foreign.clone(), ssh()];
        assert!(!stranded_on_own_terminal(&sessions, &foreign, 1));
        let start = Instant::now();
        let mut watch = StrandedLoginScreens::default();
        assert_eq!(watch.look(&sessions, &[], 1, start), None);
        assert_eq!(watch.look(&sessions, &[], 1, start + STALL_GRACE), None);
        // A replacement whose session is no longer GDM's login screen when
        // it would end it leaves it.
        let mut replacement = replacement();
        assert_eq!(
            replacement.next(&sessions, 1, start),
            ReplacementStep::Abandon(ReplacementAbandon::NotGdmLoginScreen)
        );
        assert!(!replacement.ended());
    }

    #[test]
    fn a_login_screen_without_its_processes_is_not_stranded_but_waiting() {
        let start = Instant::now();
        let mut watch = StrandedLoginScreens::default();
        let without_shell = vec!["c58".to_owned()];
        assert_eq!(watch.look(&stranded(), &without_shell, 1, start), None);
        assert_eq!(
            watch.look(&stranded(), &without_shell, 1, start + STALL_GRACE),
            None
        );
    }

    #[test]
    fn a_stranded_login_screen_is_left_when_the_desk_chose_another_terminal() {
        let start = Instant::now();
        let mut watch = StrandedLoginScreens::default();
        assert_eq!(watch.look(&stranded(), &[], 1, start), None);
        // Ctrl+Alt+F3 and back: somebody at the desk is acting.
        assert_eq!(
            watch.look(&stranded(), &[], 3, start + Duration::from_secs(1)),
            None
        );
        assert_eq!(
            watch.look(&stranded(), &[], 1, start + STALL_GRACE * 2),
            None
        );
    }

    #[test]
    fn the_console_stays_on_the_spare_terminal_until_logind_saw_the_switch() {
        // Never back at once, even once logind has seen it.
        assert!(!spare_dwell_over(Duration::ZERO, "", Some("")));
        assert!(!spare_dwell_over(
            Duration::from_millis(100),
            "11",
            Some("")
        ));
        // The minimum dwell, and logind shows nobody, or another session,
        // in front.
        assert!(spare_dwell_over(SPARE_MIN_DWELL, "", Some("")));
        assert!(spare_dwell_over(SPARE_MIN_DWELL, "11", Some("")));
        assert!(spare_dwell_over(SPARE_MIN_DWELL, "11", Some("12")));
        // The closing desktop still active, or an unread seat: not yet.
        assert!(!spare_dwell_over(SPARE_MIN_DWELL, "11", Some("11")));
        assert!(!spare_dwell_over(SPARE_MIN_DWELL, "11", None));
        // Bounded.
        assert!(spare_dwell_over(SPARE_MAX_DWELL, "11", None));
    }

    #[test]
    fn the_spare_terminal_is_the_last_unless_somebody_holds_it() {
        assert_eq!(spare_terminal(&stranded(), 1), Some(SPARE_TERMINAL));
        assert_eq!(spare_terminal(&stranded(), SPARE_TERMINAL), None);
        let mut held = session("30", "user", "online", false);
        held.vtnr = SPARE_TERMINAL;
        assert_eq!(spare_terminal(&[held], 1), None);
    }

    fn replacement() -> LoginScreenReplacement {
        let start = Instant::now();
        let mut watch = StrandedLoginScreens::default();
        let _ = watch.look(&stranded(), &[], 1, start);
        watch
            .look(&stranded(), &[], 1, start + STALL_GRACE)
            .expect("a replacement")
    }

    #[test]
    fn a_replacement_ends_the_login_screen_then_switches_until_gdm_puts_a_new_one_in_front() {
        let start = Instant::now();
        let mut replacement = replacement();
        assert_eq!(
            replacement.next(&stranded(), 1, start),
            ReplacementStep::End("c58".into())
        );
        // logind is still ending it.
        assert_eq!(
            replacement.next(&stranded(), 1, start),
            ReplacementStep::Wait
        );
        let closing = [session("c58", "greeter", "closing", false), ssh()];
        assert_eq!(
            replacement.next(&closing, 1, start),
            ReplacementStep::SwitchThrough {
                spare: SPARE_TERMINAL,
                back: 1
            }
        );
        // GDM is given time before another switch.
        assert_eq!(
            replacement.next(&[ssh()], 1, start + Duration::from_secs(1)),
            ReplacementStep::Wait
        );
        let new = [ssh(), session("c59", "greeter", "active", true)];
        assert_eq!(
            replacement.next(&new, 1, start + Duration::from_secs(2)),
            ReplacementStep::Done("c59".into())
        );
    }

    /// The desktop that stranded the login screen is closing and still
    /// active (logind keeps it so while a leftover process runs): the
    /// replacement goes on, and GDM's new login screen, running on the
    /// terminal before logind makes it active, is waited for.
    #[test]
    fn a_desktop_closing_on_the_terminal_does_not_stop_the_replacement() {
        let start = Instant::now();
        let closing_desktop = dedicated_desktop("closing", true);
        let mut replacement = replacement();
        let sessions = [
            session("c58", "greeter", "online", false),
            closing_desktop.clone(),
            ssh(),
        ];
        assert_eq!(
            replacement.next(&sessions, 1, start),
            ReplacementStep::End("c58".into())
        );
        let sessions = [closing_desktop.clone(), ssh()];
        assert_eq!(
            replacement.next(&sessions, 1, start),
            ReplacementStep::SwitchThrough {
                spare: SPARE_TERMINAL,
                back: 1
            }
        );
        let starting = [
            closing_desktop.clone(),
            session("c59", "greeter", "online", false),
            ssh(),
        ];
        assert_eq!(
            replacement.next(&starting, 1, start + Duration::from_secs(1)),
            ReplacementStep::Wait
        );
        let up = [
            closing_desktop,
            session("c59", "greeter", "active", true),
            ssh(),
        ];
        assert_eq!(
            replacement.next(&up, 1, start + Duration::from_secs(2)),
            ReplacementStep::Done("c59".into())
        );
    }

    #[test]
    fn a_replacement_never_switches_anybody_away_and_gives_up_after_its_switches() {
        let start = Instant::now();
        // A session came in front: nothing is ended or switched.
        let mut replacement = replacement();
        let with_user = [
            session("c58", "greeter", "online", false),
            session("12", "user", "active", true),
        ];
        assert_eq!(
            replacement.next(&with_user, 1, start),
            ReplacementStep::Abandon(ReplacementAbandon::SessionInFront)
        );
        // The desk chose another terminal after the login screen ended.
        let mut replacement = self::replacement();
        assert_eq!(
            replacement.next(&stranded(), 1, start),
            ReplacementStep::End("c58".into())
        );
        assert_eq!(
            replacement.next(&[ssh()], 3, start),
            ReplacementStep::Abandon(ReplacementAbandon::TerminalMoved)
        );
        // GDM never puts a login screen up after the switches: it is asked
        // for one, once, then the replacement is bounded.
        let mut replacement = self::replacement();
        let _ = replacement.next(&stranded(), 1, start);
        let mut at = start;
        for _ in 0..MAX_SWITCHES {
            assert!(matches!(
                replacement.next(&[ssh()], 1, at),
                ReplacementStep::SwitchThrough { .. }
            ));
            at += SWITCH_SETTLE;
        }
        assert_eq!(
            replacement.next(&[ssh()], 1, at),
            ReplacementStep::AskDisplayManager
        );
        // GDM's login screen comes up on a terminal of its own: no
        // "terminal moved" for the switch it made.
        assert_eq!(
            replacement.next(&[ssh()], 2, at + Duration::from_secs(1)),
            ReplacementStep::Wait
        );
        let mut asked = replacement.clone();
        let transient = [ssh(), session("c60", "greeter", "active", true)];
        assert_eq!(
            asked.next(&transient, 2, at + Duration::from_secs(2)),
            ReplacementStep::Done("c60".into())
        );
        assert_eq!(
            replacement.next(&[ssh()], 1, at + SWITCH_SETTLE),
            ReplacementStep::Abandon(ReplacementAbandon::NoLoginScreen)
        );
        assert!(replacement.ended());
    }

    fn stranded_as(id: &str) -> Vec<ConsoleSessionFact> {
        vec![session(id, "greeter", "online", false), ssh()]
    }

    /// Drives a replacement through its switches without a login screen
    /// coming back, from `sessions` (the stranded login screen, or none),
    /// and returns the step after the last switch's settle.
    fn without_login_screen_after_switches(
        replacement: &mut LoginScreenReplacement,
        sessions: &[ConsoleSessionFact],
        start: Instant,
    ) -> ReplacementStep {
        let mut at = start;
        let mut switches = 0;
        let mut step = replacement.next(sessions, 1, at);
        loop {
            match step {
                ReplacementStep::End(_) => {}
                ReplacementStep::SwitchThrough { .. } => {
                    switches += 1;
                    at += SWITCH_SETTLE;
                }
                other => {
                    assert_eq!(switches, MAX_SWITCHES);
                    return other;
                }
            }
            step = replacement.next(&[ssh()], 1, at);
        }
    }

    /// ADR 0025 §8: where another product runs the sign-in, GDM is never
    /// asked for a login screen, so a stranded one is left, not ended; the
    /// host's login screen is asked only for one that is due.
    #[test]
    fn a_stranded_login_screen_is_left_where_gdms_login_screen_is_not_shown() {
        for login_screen in [LoginScreen::Withheld, LoginScreen::Unproven] {
            let start = Instant::now();
            let mut watch = StrandedLoginScreens::default();
            let not_due = watch.observe(
                &stranded(),
                &[],
                1,
                || panic!("asked before a login screen was due"),
                start,
            );
            assert_eq!(not_due, None);
            assert_eq!(
                watch.observe(&stranded(), &[], 1, || login_screen, start + STALL_GRACE),
                Some(StrandedAction::Leave {
                    greeter: "c58".into(),
                    reason: StrandedLeave::LoginScreenNotShown(login_screen),
                })
            );
        }
    }

    /// GDM is asked for a login screen only by a replacement that ended the
    /// stranded one itself: one that went away by itself is not made up
    /// for.
    #[test]
    fn gdm_is_asked_only_by_a_replacement_that_ended_the_login_screen() {
        let start = Instant::now();
        let mut ended_here = replacement();
        assert_eq!(
            without_login_screen_after_switches(&mut ended_here, &stranded(), start),
            ReplacementStep::AskDisplayManager
        );
        let mut vanished = replacement();
        assert_eq!(
            without_login_screen_after_switches(&mut vanished, &[ssh()], start),
            ReplacementStep::Abandon(ReplacementAbandon::NoLoginScreen)
        );
        assert!(!vanished.ended());
        assert!(!vanished.asked());
    }

    /// A contended console on which every new login screen comes up
    /// stranded: each is a fresh session id, so the per-login-screen
    /// attempts never bound it. The Pier asks GDM once, and stops after
    /// `MAX_FAILED_REPLACEMENTS` failures in a row, until somebody signs in
    /// or a login screen comes to the front by itself.
    #[test]
    fn the_circuit_breaker_bounds_replacements_across_fresh_login_screens() {
        let mut watch = StrandedLoginScreens::default();
        let mut start = Instant::now();
        let mut tripped = Vec::new();
        for n in 0..MAX_FAILED_REPLACEMENTS {
            let id = format!("c{}", 100 + n);
            let sessions = stranded_as(&id);
            assert_eq!(watch.look(&sessions, &[], 1, start), None);
            let mut replacement = watch
                .look(&sessions, &[], 1, start + STALL_GRACE)
                .expect("a fresh stranded login screen is replaced");
            let last = without_login_screen_after_switches(&mut replacement, &sessions, start);
            // GDM is asked by the first replacement only.
            let expected = if n == 0 {
                ReplacementStep::AskDisplayManager
            } else {
                ReplacementStep::Abandon(ReplacementAbandon::NoLoginScreen)
            };
            assert_eq!(last, expected, "replacement {n}");
            tripped.push(watch.finished(
                &ReplacementOutcome::Failed(ReplacementFailure::NoLoginScreen),
                replacement.request(),
            ));
            start += REPLACEMENT_BUDGET;
        }
        // Reported once, when it opened.
        assert_eq!(
            tripped,
            [None, None, Some(ReplacementFailure::NoLoginScreen)]
        );
        assert!(watch.open());
        let next = stranded_as("c200");
        assert_eq!(watch.look(&next, &[], 1, start), None);
        assert_eq!(watch.look(&next, &[], 1, start + STALL_GRACE * 4), None);
        // A replacement's own login screen in front is not the console
        // recovering by itself.
        let mut produced = StrandedLoginScreens::default();
        let _ = produced.finished(
            &ReplacementOutcome::Replaced("c300".into()),
            Some(vec!["40".into()]),
        );
        let up = [session("c300", "greeter", "active", true), ssh()];
        assert_eq!(produced.look(&up, &[], 1, start), None);
        assert!(produced.ask_spent);
        // Somebody signs in: the breaker closes and GDM may be asked again.
        let signed_in = [session("12", "user", "active", true), ssh()];
        assert_eq!(watch.look(&signed_in, &[], 1, start), None);
        assert!(!watch.open());
        let again = stranded_as("c201");
        start += REPLACEMENT_BUDGET;
        let _ = watch.look(&again, &[], 1, start);
        let mut replacement = watch
            .look(&again, &[], 1, start + STALL_GRACE)
            .expect("replaced again after a sign-in");
        assert_eq!(
            without_login_screen_after_switches(&mut replacement, &again, start),
            ReplacementStep::AskDisplayManager
        );
    }

    /// A login screen GDM was asked for may come up after the replacement
    /// that asked gave up, on a terminal of its own; the stalled-login-screen
    /// watch may bring another one to the front. Both are the Pier's doing:
    /// neither closes the breaker, nor earns a second request. Only a
    /// sign-in does.
    #[test]
    fn a_late_login_screen_after_a_request_never_closes_the_breaker() {
        let mut watch = StrandedLoginScreens::default();
        let start = Instant::now();
        let first = stranded_as("c100");
        let _ = watch.look(&first, &[], 1, start);
        let mut replacement = watch
            .look(&first, &[], 1, start + STALL_GRACE)
            .expect("replaced");
        assert_eq!(
            without_login_screen_after_switches(&mut replacement, &first, start),
            ReplacementStep::AskDisplayManager
        );
        let _ = watch.finished(
            &ReplacementOutcome::Failed(ReplacementFailure::NoLoginScreen),
            replacement.request(),
        );
        // GDM's login screen arrives late, in front on terminal 2.
        let mut late = session("c150", "greeter", "active", true);
        late.vtnr = 2;
        let at = start + REPLACEMENT_BUDGET;
        assert_eq!(watch.look(&[late, ssh()], &[], 2, at), None);
        assert_eq!(watch.failures, 1);
        assert!(watch.ask_spent);
        // A replacement that ends on it, or on one the stalled watch
        // brought to its terminal, is no recovery either.
        let _ = watch.finished(&ReplacementOutcome::Replaced("c150".into()), None);
        watch.activated("c151");
        let _ = watch.finished(&ReplacementOutcome::Replaced("c151".into()), None);
        assert_eq!(watch.failures, 1);
        // The next stranded login screen is replaced without a request.
        let next = stranded_as("c101");
        let at = at + REPLACEMENT_BUDGET;
        let _ = watch.look(&next, &[], 1, at);
        let mut replacement = watch
            .look(&next, &[], 1, at + STALL_GRACE)
            .expect("replaced");
        assert_eq!(
            without_login_screen_after_switches(&mut replacement, &next, at),
            ReplacementStep::Abandon(ReplacementAbandon::NoLoginScreen)
        );
        // A sign-in (here an Arcen dedicated desktop) closes it.
        let signed_in = [dedicated_desktop("active", true), ssh()];
        assert_eq!(watch.look(&signed_in, &[], 1, at), None);
        assert_eq!(watch.failures, 0);
        assert!(!watch.ask_spent);
        let again = stranded_as("c102");
        let at = at + REPLACEMENT_BUDGET;
        let _ = watch.look(&again, &[], 1, at);
        let mut replacement = watch
            .look(&again, &[], 1, at + STALL_GRACE)
            .expect("replaced");
        assert_eq!(
            without_login_screen_after_switches(&mut replacement, &again, at),
            ReplacementStep::AskDisplayManager
        );
    }

    fn record(resumes: u32) -> ReplacementRecord {
        ReplacementRecord {
            greeter: "c109".into(),
            vt: 1,
            spare: SPARE_TERMINAL,
            resumes,
        }
    }

    #[test]
    fn only_a_record_arcen_wrote_is_read_back() {
        let parse = |bytes: &[u8]| {
            serde_json::from_slice::<ReplacementRecord>(bytes)
                .ok()
                .and_then(ReplacementRecord::validated)
        };
        let written = record(0);
        let json = serde_json::to_vec(&written).expect("serialised");
        assert_eq!(parse(&json), Some(written));
        assert_eq!(
            replacement().record(),
            ReplacementRecord {
                greeter: "c58".into(),
                ..record(0)
            }
        );
        for bad in [
            &br#"{"greeter":"c1/../x","vt":1,"spare":63}"#[..],
            br#"{"greeter":"","vt":1,"spare":63}"#,
            br#"{"greeter":"c1","vt":0,"spare":63}"#,
            br#"{"greeter":"c1","vt":63,"spare":63}"#,
            br#"{"greeter":"c1","vt":1,"spare":7}"#,
            b"not json",
        ] {
            assert_eq!(parse(bad), None);
        }
    }

    /// #622: the Pier stopped (killed) while the console was on the spare
    /// terminal, after it ended the stranded login screen. The next Pier
    /// gives the console back to the login screen's terminal and finishes
    /// the replacement.
    #[test]
    fn a_replacement_stopped_on_the_spare_terminal_is_given_back_and_finished() {
        let start = Instant::now();
        let InterruptedReplacement::Resume(mut resumed) =
            after_interruption(&record(0), &[ssh()], SPARE_TERMINAL, LoginScreen::Shown)
        else {
            panic!("resumed");
        };
        assert_eq!(resumed.record().resumes, 1);
        assert!(resumed.ended());
        assert_eq!(
            resumed.next(&[ssh()], SPARE_TERMINAL, start),
            ReplacementStep::Return {
                spare: SPARE_TERMINAL,
                back: 1
            }
        );
        // GDM is given time, then its new login screen is in front.
        assert_eq!(
            resumed.next(&[ssh()], 1, start + Duration::from_secs(1)),
            ReplacementStep::Wait
        );
        let up = [ssh(), session("c110", "greeter", "active", true)];
        assert_eq!(
            resumed.next(&up, 1, start + Duration::from_secs(2)),
            ReplacementStep::Done("c110".into())
        );
        // Stopped after the login screen was ended, before the switch: the
        // console is on its terminal without one; the switch is made.
        let InterruptedReplacement::Resume(mut resumed) =
            after_interruption(&record(0), &[ssh()], 1, LoginScreen::Shown)
        else {
            panic!("resumed");
        };
        assert!(matches!(
            resumed.next(&[ssh()], 1, start),
            ReplacementStep::SwitchThrough { .. }
        ));
        // Resumed, and the desk chose another terminal before the return:
        // never pulled back.
        let InterruptedReplacement::Resume(mut resumed) =
            after_interruption(&record(0), &[ssh()], SPARE_TERMINAL, LoginScreen::Shown)
        else {
            panic!("resumed");
        };
        assert_eq!(
            resumed.next(&[ssh()], 3, start),
            ReplacementStep::Abandon(ReplacementAbandon::TerminalMoved)
        );
    }

    #[test]
    fn an_interrupted_replacement_leaves_a_console_that_needs_nothing() {
        let up = [ssh(), session("c110", "greeter", "active", true)];
        let settled = |sessions: &[ConsoleSessionFact], vt| {
            after_interruption(&record(0), sessions, vt, LoginScreen::Shown)
        };
        // GDM put a login screen up (the stopping Pier gave the console back).
        assert_eq!(
            settled(&up, 1),
            InterruptedReplacement::Settled(InterruptionSettled::LoginScreenInFront)
        );
        assert_eq!(
            settled(&[ssh(), session("12", "user", "active", true)], 7),
            InterruptedReplacement::Settled(InterruptionSettled::SessionInFront)
        );
        // Stopped before it ended the login screen: left to the watch.
        assert_eq!(
            settled(&[ssh(), session("c109", "greeter", "online", false)], 1),
            InterruptedReplacement::Settled(InterruptionSettled::LoginScreenStillThere)
        );
        assert_eq!(
            settled(&[ssh()], 3),
            InterruptedReplacement::Settled(InterruptionSettled::TerminalMoved)
        );
    }

    /// Where GDM's login screen is no longer the console's sign-in, or the
    /// record was resumed as often as it may be, the console is only given
    /// back from the spare terminal; only the first resume may ask GDM.
    #[test]
    fn an_interrupted_replacement_is_resumed_within_bounds() {
        for login_screen in [LoginScreen::Withheld, LoginScreen::Unproven] {
            assert_eq!(
                after_interruption(&record(0), &[ssh()], SPARE_TERMINAL, login_screen),
                InterruptedReplacement::ReturnOnly {
                    spare: SPARE_TERMINAL,
                    back: 1
                }
            );
            assert_eq!(
                after_interruption(&record(0), &[ssh()], 1, login_screen),
                InterruptedReplacement::Settled(InterruptionSettled::NotResumed)
            );
        }
        assert_eq!(
            after_interruption(
                &record(MAX_RESUMES),
                &[ssh()],
                SPARE_TERMINAL,
                LoginScreen::Shown
            ),
            InterruptedReplacement::ReturnOnly {
                spare: SPARE_TERMINAL,
                back: 1
            }
        );
        let InterruptedReplacement::Resume(mut second) =
            after_interruption(&record(1), &[ssh()], 1, LoginScreen::Shown)
        else {
            panic!("resumed a second time");
        };
        assert_eq!(
            without_login_screen_after_switches(&mut second, &[ssh()], Instant::now()),
            ReplacementStep::Abandon(ReplacementAbandon::NoLoginScreen)
        );
        let InterruptedReplacement::Resume(mut first) =
            after_interruption(&record(0), &[ssh()], 1, LoginScreen::Shown)
        else {
            panic!("resumed");
        };
        assert_eq!(
            without_login_screen_after_switches(&mut first, &[ssh()], Instant::now()),
            ReplacementStep::AskDisplayManager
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
