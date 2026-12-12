// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! One budget for a host session's setup, shared by a Pier's broker and the
//! per-session agent it launches.
//!
//! The broker waits [`AGENT_READY_TIMEOUT`] after sending the agent its start
//! packet, then terminates the agent. Any wait inside the agent's setup must
//! therefore end — and leave time to roll back what it changed and send a
//! refusal — before that. [`AGENT_SETUP_BUDGET`] is that limit, kept
//! [`REFUSAL_MARGIN`] short of the broker's, and [`SetupDeadline`] turns it
//! into an absolute deadline from the moment the start packet arrived, so the
//! time spent before a wait (display provisioning, topology) counts too. A
//! wait that reaches it ends with a typed refusal instead of a terminated
//! agent the Deck only sees as "connection timed out".
//!
//! Setup that has to do real work twice may claim one bounded
//! [`SetupExtension`]: the agent ([`SetupDeadline::extend`]) and the broker
//! ([`ReadinessWait::grant`]) lengthen their limits by the same amount, so the
//! agent keeps its [`REFUSAL_MARGIN`], and neither ever waits past
//! [`AGENT_READY_CEILING`].
//!
//! A session whose own plan needs longer gets a longer budget, decided once
//! from facts the broker and the agent both have before the agent starts
//! ([`SetupBudget::for_plan`]): three NVIDIA headless displays, which
//! measured 38 to 43 s to set up, and four, which measured 33 to 65 s
//! (#968). Nothing else changes: every other
//! session keeps [`AGENT_READY_TIMEOUT`], and no budget exceeds
//! [`AGENT_READY_HARD_CAP`]. A step that runs out of it is refused by name
//! ([`SetupOverrun`]) before the broker gives up.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

const AGENT_READY_SECS: u64 = 30;
const REFUSAL_MARGIN_SECS: u64 = 5;
const REPLAN_EXTENSION_SECS: u64 = 15;
const HEADLESS_MULTI_READY_SECS: u64 = 60;
const HEADLESS_FOUR_READY_SECS: u64 = 90;
const HARD_CAP_SECS: u64 = 105;

/// How long a broker waits for its agent's readiness (or refusal) after it
/// sends the start packet.
pub const AGENT_READY_TIMEOUT: Duration = Duration::from_secs(AGENT_READY_SECS);
/// Kept back from the broker's wait for the agent to roll back and refuse.
pub const REFUSAL_MARGIN: Duration = Duration::from_secs(REFUSAL_MARGIN_SECS);
/// What an abandoned step leaves of the broker's wait for the agent's
/// refusal to reach it over the local channel.
pub const REFUSAL_SEND_MARGIN: Duration = Duration::from_secs(1);
/// The longest any agent setup step may run, counted from the start packet.
pub const AGENT_SETUP_BUDGET: Duration =
    Duration::from_secs(AGENT_READY_SECS - REFUSAL_MARGIN_SECS);
/// What a re-plan adds to both limits: reading the displays again, applying
/// and verifying the second plan. Measured on a GRID vGPU Pier with two
/// virtual displays (#609): about 3 s to read and plan, and 6 to 9 s to apply
/// and verify, the longer when the display adapter had just restarted.
pub const REPLAN_EXTENSION: Duration = Duration::from_secs(REPLAN_EXTENSION_SECS);
/// The longest a broker ever waits for its agent, every extension included.
pub const AGENT_READY_CEILING: Duration =
    Duration::from_secs(AGENT_READY_SECS + REPLAN_EXTENSION_SECS);
/// The longest any setup budget, its extensions included, may ever be.
pub const AGENT_READY_HARD_CAP: Duration = Duration::from_secs(HARD_CAP_SECS);
/// From how many NVIDIA headless displays a session's setup needs the longer
/// budget. Two measured 25.8 to 28.2 s, inside [`AGENT_READY_TIMEOUT`]; three
/// measured 30 to 34 s to apply the layout and about 11 s more to start
/// capture (#968).
pub const HEADLESS_MULTI_MONITORS: usize = 3;
/// From how many NVIDIA headless displays the four-display budget applies.
/// Four measured 33 to 35 s (four landscape) and 59 to 65 s (two of them
/// portrait) on a V100D-16Q guest (#968); 90 s keeps the same share of
/// headroom three screens have under 60 s.
pub const HEADLESS_FOUR_MONITORS: usize = 4;

/// Who makes the displays a session is set up on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupDisplays {
    /// Displays the host already has (attached outputs, the console).
    Existing,
    /// NVIDIA headless displays the Pier writes an EDID for and activates.
    NvidiaHeadless,
    /// Displays an indirect display driver creates (Arcen's `IddCx`).
    IndirectDisplay,
}

/// The facts a session's setup budget is decided from: who makes its
/// displays and how many the Deck may be served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetupPlan {
    pub displays: SetupDisplays,
    pub monitors: usize,
}

/// How long one session's setup may take: the broker's readiness wait, and
/// the agent's own budget [`REFUSAL_MARGIN`] inside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetupBudget {
    ready: Duration,
}

impl SetupBudget {
    /// Every session's budget unless its plan earns a longer one.
    pub const BASE: Self = Self {
        ready: AGENT_READY_TIMEOUT,
    };

    /// The budget for `plan`: [`Self::BASE`], 60 s for three NVIDIA
    /// headless displays, 90 s for [`HEADLESS_FOUR_MONITORS`] or more.
    #[must_use]
    pub const fn for_plan(plan: SetupPlan) -> Self {
        match plan.displays {
            SetupDisplays::NvidiaHeadless if plan.monitors >= HEADLESS_FOUR_MONITORS => Self {
                ready: Duration::from_secs(HEADLESS_FOUR_READY_SECS),
            },
            SetupDisplays::NvidiaHeadless if plan.monitors >= HEADLESS_MULTI_MONITORS => Self {
                ready: Duration::from_secs(HEADLESS_MULTI_READY_SECS),
            },
            SetupDisplays::NvidiaHeadless
            | SetupDisplays::Existing
            | SetupDisplays::IndirectDisplay => Self::BASE,
        }
    }

    /// How long the broker waits for its agent's readiness.
    #[must_use]
    pub const fn ready_timeout(self) -> Duration {
        self.ready
    }

    /// How long the agent's setup may take, [`REFUSAL_MARGIN`] short of the
    /// broker's wait.
    #[must_use]
    pub const fn agent_budget(self) -> Duration {
        self.ready.saturating_sub(REFUSAL_MARGIN)
    }

    /// The longest the broker waits, every extension included.
    #[must_use]
    pub fn ceiling(self) -> Duration {
        (self.ready + REPLAN_EXTENSION).min(AGENT_READY_HARD_CAP)
    }
}

/// A step of a session's setup, named in the refusal when it runs out of
/// the budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupStep {
    /// Writing and activating the displays a provider makes.
    DisplayProvisioning,
    /// Waiting for the operating system to list the session's displays.
    DisplaySettle,
    /// Naming which display was made for which Deck screen.
    DisplayPairing,
    /// Applying and verifying the session's display layout.
    TopologyApply,
    /// Starting capture and encoding.
    CaptureStart,
}

impl SetupStep {
    /// The step as the Deck reads it.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::DisplayProvisioning => "display provisioning",
            Self::DisplaySettle => "waiting for the displays to settle",
            Self::DisplayPairing => "pairing each screen with its display",
            Self::TopologyApply => "applying the display layout",
            Self::CaptureStart => "starting capture",
        }
    }
}

/// A setup step that did not finish inside the session's budget. The
/// session is refused with it and its displays rolled back; it is not tried
/// again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetupOverrun {
    pub step: SetupStep,
    pub budget: SetupBudget,
}

impl SetupOverrun {
    /// The refusal the Deck is shown (`multi_monitor_refused`).
    #[must_use]
    pub fn refusal(self) -> crate::session_setup::SetupRefusal {
        crate::session_setup::SetupRefusal::multi_monitor(self)
    }
}

impl std::fmt::Display for SetupOverrun {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} did not finish within this host's {} s setup budget",
            self.step.label(),
            self.budget.agent_budget().as_secs()
        )
    }
}

/// Work that may lengthen a session's setup, each at most once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupExtension {
    /// The displays did not take the session's plan and it is planned again
    /// (`arcen_outputs::windows_served_outputs::replan_after`).
    Replan,
}

impl SetupExtension {
    pub const ALL: [Self; 1] = [Self::Replan];

    /// How much longer both limits become.
    #[must_use]
    pub const fn grant(self) -> Duration {
        match self {
            Self::Replan => REPLAN_EXTENSION,
        }
    }

    /// The token the agent names it by to its broker and in logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Replan => "replan",
        }
    }

    #[must_use]
    pub fn from_token(token: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|extension| extension.token() == token)
    }

    const fn bit(self) -> u8 {
        match self {
            Self::Replan => 1,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Setup {
    deadline: Instant,
    granted: u8,
    budget: SetupBudget,
}

/// The agent's setup deadline while it is setting up, and nothing after.
#[derive(Debug, Default)]
pub struct SetupDeadline(Mutex<Option<Setup>>);

impl SetupDeadline {
    #[must_use]
    pub const fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn setup(&self) -> Option<Setup> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The agent received its start packet at `started`.
    pub fn begin(&self, started: Instant) {
        self.begin_with(started, SetupBudget::BASE);
    }

    /// The agent received its start packet at `started` for a session whose
    /// plan has `budget` ([`SetupBudget::for_plan`], as its broker decided).
    pub fn begin_with(&self, started: Instant, budget: SetupBudget) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(Setup {
            deadline: started + budget.agent_budget(),
            granted: 0,
            budget,
        });
    }

    /// `step` ran out of the budget when it ended at `now`; `None` while
    /// time is left or outside setup.
    #[must_use]
    pub fn overrun(&self, step: SetupStep, now: Instant) -> Option<SetupOverrun> {
        self.setup()
            .filter(|setup| now >= setup.deadline)
            .map(|setup| SetupOverrun {
                step,
                budget: setup.budget,
            })
    }

    /// This setup's budget; `None` outside setup.
    #[must_use]
    pub fn budget(&self) -> Option<SetupBudget> {
        self.setup().map(|setup| setup.budget)
    }

    /// When a step still running is given up and the session refused:
    /// [`REFUSAL_SEND_MARGIN`] before the broker's wait ends, so a step that
    /// finishes inside the broker's wait is never refused (two screens keep
    /// all of their 30 s, #968) and the refusal still reaches the broker
    /// first. `None` outside setup.
    #[must_use]
    pub fn abandon_at(&self) -> Option<Instant> {
        self.setup()
            .map(|setup| setup.deadline + REFUSAL_MARGIN.saturating_sub(REFUSAL_SEND_MARGIN))
    }

    /// The agent answered the broker; later waits (re-attachments) keep only
    /// their own limit.
    pub fn end(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// When a wait starting `now` that would take at most `longest` must
    /// give up.
    #[must_use]
    pub fn wait_deadline(&self, now: Instant, longest: Duration) -> Instant {
        bounded_deadline(now, longest, self.setup().map(|setup| setup.deadline))
    }

    /// [`Self::wait_deadline`] as it would be once `extension` is claimed:
    /// what a step that needs the extension has left.
    #[must_use]
    pub fn wait_deadline_extended(
        &self,
        now: Instant,
        longest: Duration,
        extension: SetupExtension,
    ) -> Instant {
        let setup = self.setup().map(|setup| {
            if setup.granted & extension.bit() == 0 {
                setup.deadline + extension.grant()
            } else {
                setup.deadline
            }
        });
        bounded_deadline(now, longest, setup)
    }

    /// Claims `extension` for this setup: the new setup deadline, or `None`
    /// when it was claimed already or the agent is not setting up. The agent
    /// tells its broker, which grants the same through [`ReadinessWait`].
    pub fn extend(&self, extension: SetupExtension) -> Option<Instant> {
        let mut setup = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let setup = setup.as_mut()?;
        if setup.granted & extension.bit() != 0 {
            return None;
        }
        setup.granted |= extension.bit();
        setup.deadline += extension.grant();
        Some(setup.deadline)
    }
}

/// The earlier of a wait's own limit and the setup deadline, if any.
#[must_use]
pub fn bounded_deadline(now: Instant, longest: Duration, setup: Option<Instant>) -> Instant {
    let own = now + longest;
    setup.map_or(own, |setup| setup.min(own))
}

/// The broker's wait for its agent's readiness: [`AGENT_READY_TIMEOUT`] from
/// the start packet, lengthened once per [`SetupExtension`] the agent claims,
/// and never past [`AGENT_READY_CEILING`].
#[derive(Clone, Copy, Debug)]
pub struct ReadinessWait {
    sent: Instant,
    deadline: Instant,
    granted: u8,
    budget: SetupBudget,
}

impl ReadinessWait {
    /// The broker sent the start packet at `sent`.
    #[must_use]
    pub fn new(sent: Instant) -> Self {
        Self::with_budget(sent, SetupBudget::BASE)
    }

    /// The broker sent the start packet at `sent` for a session whose plan
    /// has `budget` ([`SetupBudget::for_plan`], as its agent decides it).
    #[must_use]
    pub fn with_budget(sent: Instant, budget: SetupBudget) -> Self {
        Self {
            sent,
            deadline: sent + budget.ready_timeout(),
            granted: 0,
            budget,
        }
    }

    #[must_use]
    pub const fn deadline(&self) -> Instant {
        self.deadline
    }

    /// How long the broker has waited at `now`.
    #[must_use]
    pub fn waited(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.sent)
    }

    /// What the agent's claims added to the wait.
    #[must_use]
    pub fn extended_by(&self) -> Duration {
        self.deadline
            .saturating_duration_since(self.sent + self.budget.ready_timeout())
    }

    /// Grants the agent's claim of `extension`: the new deadline, or `None`
    /// when it was granted already (the wait is unchanged).
    pub fn grant(&mut self, extension: SetupExtension) -> Option<Instant> {
        if self.granted & extension.bit() != 0 {
            return None;
        }
        self.granted |= extension.bit();
        self.deadline = (self.deadline + extension.grant()).min(self.sent + self.budget.ceiling());
        Some(self.deadline)
    }

    /// Why the session was not set up, for the Deck and the log, when the
    /// wait ended at `now` without an answer from the agent.
    #[must_use]
    pub fn timed_out_reason(&self, now: Instant) -> String {
        let waited = self.waited(now).as_secs();
        let extended = self.extended_by().as_secs();
        if extended == 0 {
            format!(
                "the host did not finish setting up the session's displays and capture within \
                 {waited} s"
            )
        } else {
            format!(
                "the host did not finish setting up the session's displays and capture within \
                 {waited} s, {extended} s of them allowed because the displays were planned again"
            )
        }
    }
}

/// Why a host session refused HDR while it was being set up. The code leads
/// the message the Deck shows and the agent failure the Pier logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdrSetupRefusal {
    /// The operating system did not activate HDR on the session display
    /// within the setup budget; the display and its HDR state were restored.
    NotActivated,
    /// The requested display size cannot carry ten-bit HDR10 at or above the
    /// HDR stream rate over the virtual display's link.
    LinkExceeded,
}

impl HdrSetupRefusal {
    pub const ALL: [Self; 2] = [Self::NotActivated, Self::LinkExceeded];

    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::NotActivated => "hdr_not_activated",
            Self::LinkExceeded => "hdr_link_exceeded",
        }
    }

    #[must_use]
    pub fn message(self, detail: &str) -> String {
        format!("{}: {detail}", self.code())
    }
}

/// Puts a refusal code back in front of a message that layers of context
/// wrapped (`apply authenticated client display: output verify failed:
/// hdr_not_activated: …`), so the Deck and the log lead with it. A message
/// without a code, or already led by one (an HDR code or a
/// [`crate::session_setup::SetupRefusal`] code), is returned unchanged.
///
/// A code is looked for only where a context layer begins: at the start, or
/// right after a `": "` that is not inside a quoted (`"…"`) value. A value
/// the Deck chose (a display id, which the messages quote) can therefore
/// never move a code to the front, nor replace the code a message already
/// leads with.
#[must_use]
pub fn lead_with_refusal_code(message: &str) -> String {
    let mut leading_codes = HdrSetupRefusal::ALL
        .iter()
        .map(|refusal| refusal.code())
        .chain([
            crate::session_setup::VIDEO_REQUEST_REFUSED,
            crate::session_setup::MULTI_MONITOR_REFUSED,
        ]);
    let led_by = |at: usize, code: &str| {
        message[at..]
            .strip_prefix(code)
            .is_some_and(|rest| rest.starts_with(": "))
    };
    if leading_codes.any(|code| led_by(0, code)) {
        return message.to_string();
    }
    let found = context_boundaries(message).into_iter().find_map(|at| {
        HdrSetupRefusal::ALL
            .iter()
            .map(|refusal| refusal.code())
            .find(|code| led_by(at, code))
            .map(|code| (at, code))
    });
    let Some((at, code)) = found else {
        return message.to_string();
    };
    let context = message[..at].trim_end().trim_end_matches(':');
    let detail = &message[at + code.len() + 2..];
    format!("{code}: {context}: {detail}")
}

/// Where a context layer may begin in a wrapped message: after each `": "`
/// outside a quoted value (with `\`-escapes, as `{:?}` writes one).
fn context_boundaries(message: &str) -> Vec<usize> {
    let mut boundaries = Vec::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut after_colon = false;
    for (at, ch) in message.char_indices() {
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
            }
            continue;
        }
        if ch == ' ' && after_colon {
            boundaries.push(at + 1);
        }
        after_colon = ch == ':';
        quoted = ch == '"';
    }
    boundaries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_setup_wait_ends_before_the_broker_gives_up_with_margin_to_refuse() {
        assert!(AGENT_SETUP_BUDGET + REFUSAL_MARGIN <= AGENT_READY_TIMEOUT);
        assert!(REFUSAL_MARGIN >= Duration::from_secs(5));
    }

    #[test]
    fn a_wait_started_late_in_setup_ends_at_the_setup_deadline() {
        let started = Instant::now();
        let deadline = SetupDeadline::new();
        deadline.begin(started);
        // Six seconds of provisioning before a 45 s wait: the setup deadline wins.
        let now = started + Duration::from_secs(6);
        assert_eq!(
            deadline.wait_deadline(now, Duration::from_secs(45)),
            started + AGENT_SETUP_BUDGET
        );
        // A short wait keeps its own limit.
        assert_eq!(
            deadline.wait_deadline(now, Duration::from_secs(3)),
            now + Duration::from_secs(3)
        );
        // After the agent answered (re-attachment) only the wait's own limit applies.
        deadline.end();
        assert_eq!(
            deadline.wait_deadline(now, Duration::from_secs(45)),
            now + Duration::from_secs(45)
        );
    }

    #[test]
    fn a_replan_lengthens_both_limits_once_and_the_agent_keeps_its_margin() {
        let sent = Instant::now();
        let mut broker = ReadinessWait::new(sent);
        let agent = SetupDeadline::new();
        agent.begin(sent);
        assert_eq!(broker.deadline(), sent + AGENT_READY_TIMEOUT);

        let now = sent + Duration::from_secs(9);
        // What a re-plan would have left is counted before it is claimed.
        assert_eq!(
            agent.wait_deadline_extended(now, Duration::from_secs(60), SetupExtension::Replan),
            sent + AGENT_SETUP_BUDGET + REPLAN_EXTENSION
        );
        assert_eq!(
            agent.wait_deadline(now, Duration::from_secs(60)),
            sent + AGENT_SETUP_BUDGET
        );

        let agent_deadline = agent.extend(SetupExtension::Replan).expect("first claim");
        let broker_deadline = broker.grant(SetupExtension::Replan).expect("first grant");
        assert_eq!(agent_deadline, sent + AGENT_SETUP_BUDGET + REPLAN_EXTENSION);
        assert!(agent_deadline + REFUSAL_MARGIN <= broker_deadline);
        assert!(broker_deadline <= sent + AGENT_READY_CEILING);
        assert_eq!(broker.extended_by(), REPLAN_EXTENSION);

        // A second claim changes nothing on either side.
        assert_eq!(agent.extend(SetupExtension::Replan), None);
        assert_eq!(broker.grant(SetupExtension::Replan), None);
        assert_eq!(broker.deadline(), broker_deadline);
        assert_eq!(
            agent.wait_deadline_extended(now, Duration::from_secs(60), SetupExtension::Replan),
            agent_deadline
        );

        // Nothing is claimed outside setup.
        agent.end();
        assert_eq!(agent.extend(SetupExtension::Replan), None);
    }

    #[test]
    fn the_broker_never_waits_past_its_ceiling() {
        assert!(AGENT_READY_TIMEOUT < AGENT_READY_CEILING);
        let sent = Instant::now();
        let mut broker = ReadinessWait::new(sent);
        for extension in SetupExtension::ALL {
            let _ = broker.grant(extension);
            let _ = broker.grant(extension);
        }
        assert!(broker.deadline() <= sent + AGENT_READY_CEILING);
        for extension in SetupExtension::ALL {
            assert_eq!(
                SetupExtension::from_token(extension.token()),
                Some(extension)
            );
        }
        assert_eq!(SetupExtension::from_token("forever"), None);
    }

    #[test]
    fn a_readiness_timeout_says_what_ran_out_and_why_it_was_longer() {
        let sent = Instant::now();
        let mut broker = ReadinessWait::new(sent);
        let reason = broker.timed_out_reason(sent + AGENT_READY_TIMEOUT);
        assert!(reason.contains("within 30 s"), "{reason}");
        assert!(!reason.contains("planned again"), "{reason}");
        broker.grant(SetupExtension::Replan);
        let reason = broker.timed_out_reason(broker.deadline());
        assert!(reason.contains("within 45 s"), "{reason}");
        assert!(reason.contains("15 s of them"), "{reason}");
    }

    #[test]
    fn only_three_or_more_nvidia_headless_displays_earn_a_longer_budget() {
        use SetupDisplays::{Existing, IndirectDisplay, NvidiaHeadless};
        let table = [
            (Existing, [30, 30, 30, 30]),
            (IndirectDisplay, [30, 30, 30, 30]),
            (NvidiaHeadless, [30, 30, 60, 90]),
        ];
        for (displays, ready) in table {
            for (monitors, seconds) in (1..=4).zip(ready) {
                let budget = SetupBudget::for_plan(SetupPlan { displays, monitors });
                assert_eq!(
                    budget.ready_timeout(),
                    Duration::from_secs(seconds),
                    "{displays:?} x{monitors}"
                );
                // The agent always refuses a margin before the broker gives up,
                // and no budget, extensions included, passes the hard cap.
                assert_eq!(
                    budget.agent_budget() + REFUSAL_MARGIN,
                    budget.ready_timeout()
                );
                assert!(budget.ready_timeout() <= budget.ceiling());
                assert!(budget.ceiling() <= AGENT_READY_HARD_CAP);
            }
        }
        // What every other session had keeps exactly its old limits.
        assert_eq!(SetupBudget::BASE.ready_timeout(), AGENT_READY_TIMEOUT);
        assert_eq!(SetupBudget::BASE.agent_budget(), AGENT_SETUP_BUDGET);
        assert_eq!(SetupBudget::BASE.ceiling(), AGENT_READY_CEILING);
        assert_eq!(
            ReadinessWait::new(Instant::now()).budget,
            ReadinessWait::with_budget(Instant::now(), SetupBudget::BASE).budget
        );
    }

    #[test]
    fn a_longer_budget_keeps_both_sides_in_step_through_a_replan() {
        let budget = SetupBudget::for_plan(SetupPlan {
            displays: SetupDisplays::NvidiaHeadless,
            monitors: 3,
        });
        let sent = Instant::now();
        let mut broker = ReadinessWait::with_budget(sent, budget);
        let agent = SetupDeadline::new();
        agent.begin_with(sent, budget);
        assert_eq!(broker.deadline(), sent + Duration::from_secs(60));
        assert_eq!(
            agent.wait_deadline(sent, Duration::from_secs(600)),
            sent + Duration::from_secs(55)
        );
        let agent_deadline = agent.extend(SetupExtension::Replan).expect("first claim");
        let broker_deadline = broker.grant(SetupExtension::Replan).expect("first grant");
        assert_eq!(agent_deadline + REFUSAL_MARGIN, broker_deadline);
        assert!(broker_deadline <= sent + AGENT_READY_HARD_CAP);
        assert_eq!(broker.extended_by(), REPLAN_EXTENSION);
    }

    #[test]
    fn a_step_that_runs_out_is_refused_by_name_before_the_broker_gives_up() {
        let budget = SetupBudget::for_plan(SetupPlan {
            displays: SetupDisplays::NvidiaHeadless,
            monitors: 3,
        });
        let sent = Instant::now();
        let agent = SetupDeadline::new();
        assert_eq!(agent.overrun(SetupStep::TopologyApply, sent), None);
        assert_eq!(agent.abandon_at(), None);
        agent.begin_with(sent, budget);
        let deadline = sent + budget.agent_budget();
        assert_eq!(
            agent.overrun(
                SetupStep::TopologyApply,
                sent + budget
                    .agent_budget()
                    .saturating_sub(Duration::from_millis(1))
            ),
            None
        );
        let overrun = agent
            .overrun(SetupStep::TopologyApply, deadline)
            .expect("ran out");
        let abandon = agent.abandon_at().expect("in setup");
        let broker = ReadinessWait::with_budget(sent, budget).deadline();
        assert!(deadline < abandon);
        assert_eq!(abandon + REFUSAL_SEND_MARGIN, broker);
        let refusal = overrun.refusal();
        assert_eq!(
            refusal.message(),
            "multi_monitor_refused: applying the display layout did not finish within this \
             host's 55 s setup budget"
        );
        assert_eq!(
            crate::session_setup::SetupRefusal::from_message(&refusal.message()),
            Some(refusal)
        );
        agent.end();
        assert_eq!(agent.overrun(SetupStep::CaptureStart, deadline), None);
    }

    #[test]
    fn a_wrapped_refusal_is_led_by_its_code_again() {
        let inner = HdrSetupRefusal::NotActivated.message(
            "Windows did not activate HDR on all 1 session display target(s) within 19750ms",
        );
        let wrapped = format!(
            "apply authenticated client display: output verify failed: {inner}; \
             previous display mode was restored"
        );
        assert_eq!(
            lead_with_refusal_code(&wrapped),
            "hdr_not_activated: apply authenticated client display: output verify failed: \
             Windows did not activate HDR on all 1 session display target(s) within 19750ms; \
             previous display mode was restored"
        );
        let led = lead_with_refusal_code(&wrapped);
        assert_eq!(lead_with_refusal_code(&led), led);
        assert_eq!(lead_with_refusal_code("no code here"), "no code here");
    }

    /// A value the Deck chose, quoted in the message, never moves a code to
    /// the front, and a message already led by a setup refusal's code keeps
    /// it.
    #[test]
    fn a_code_inside_a_deck_value_is_never_promoted() {
        let planned = "requested topology could not be planned onto the probed output \
                       inventory: monitor \"a: hdr_not_activated: x\" requests 1920x1080@60hz, \
                       which matches no supported mode on its assigned output";
        assert_eq!(lead_with_refusal_code(planned), planned);
        let refused = format!("multi_monitor_refused: {planned}");
        assert_eq!(lead_with_refusal_code(&refused), refused);
        let refused = "video_request_refused: hdr_not_activated: x";
        assert_eq!(lead_with_refusal_code(refused), refused);
        // An escaped quote does not end the Deck's value.
        let escaped = "monitor \"a\\\" : hdr_link_exceeded: x\" failed";
        assert_eq!(lead_with_refusal_code(escaped), escaped);
        // A code that begins a context layer after a quoted value still leads.
        let wrapped = "monitor \"left\" failed: hdr_link_exceeded: too wide";
        assert_eq!(
            lead_with_refusal_code(wrapped),
            "hdr_link_exceeded: monitor \"left\" failed: too wide"
        );
        // Not at a layer's start: left where it is.
        let inline = "the display said (hdr_not_activated: x)";
        assert_eq!(lead_with_refusal_code(inline), inline);
    }

    #[test]
    fn a_refusal_names_its_code_first() {
        let message = HdrSetupRefusal::NotActivated.message("the display stayed SDR");
        assert!(message.starts_with("hdr_not_activated: "), "{message}");
        assert_eq!(HdrSetupRefusal::LinkExceeded.code(), "hdr_link_exceeded");
    }
}
