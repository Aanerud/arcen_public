// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Persistent single-user graphical desktop lifecycle.

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use crate::display::nvctrl::MetaModeGuard;
use crate::display::topology::LinuxTopologyPlan;

use arcen_media::video::{retired_display_write, RetiredCapture, RetiredDisplayWrite};
use arcen_protocol::messages::MultiMonitorCarrierMsg;
#[cfg(test)]
use arcen_session::restore_lease::RestorePhase;
use arcen_session::restore_lease::{
    IanaTimeZone, LeaseOwnerId, RestoreEvent, RestoreLease, RestoreResource, StateFingerprint,
};
use arcen_session::session_handover::displays::{
    reattach_displays, AttachmentKind, HeldDesktop, ReattachDisplays,
};
use arcen_telemetry::CorrelationId;
use thiserror::Error;
use tokio::sync::{watch, OwnedSemaphorePermit};
use tokio::task::JoinHandle;

use super::identity::UserExecution;
use super::launcher::{
    validate_active_logind_session, AuthenticatedLauncher, ConsoleCommand, LauncherError,
    SessionLauncher,
};
use super::resume::{ResumeRegistry, ResumeRegistryError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMetadata {
    pub username: String,
    pub uid: u32,
    pub session_id: String,
    pub session_type: String,
    pub desktop: String,
    pub display: String,
    pub agent_pid: u32,
    pub generation: u64,
    pub reconnected: bool,
    pub timezone: Option<IanaTimeZone>,
    /// The `multi_monitor_v1` topology committed for this persistent desktop
    /// at `Create` time, or `None` for every session that never requested
    /// (or was never admitted for) multi-monitor — including every session
    /// while the operator's own `--multi-monitor` gate stays off, which
    /// remains this host's default and the sole production safety switch
    /// (`media::multi_capenc::MULTI_MONITOR_CARRIER_READY` is `true`).
    ///
    /// Fixed for the lifetime of the desktop: a `Reconnect` always carries
    /// forward the *original* `Create`'s plan (see
    /// [`SessionRegistry::acquire`]) rather than whatever topology the
    /// reconnecting attempt itself just computed, matching this tranche's
    /// fixed-topology/no-live-renegotiation contract.
    pub multi_monitor_plan: Option<LinuxTopologyPlan>,
    /// The carrier committed alongside [`Self::multi_monitor_plan`], or
    /// `None` exactly when `multi_monitor_plan` is `None`.
    pub multi_monitor_carrier: Option<MultiMonitorCarrierMsg>,
    /// The headless Wayland session's outputs, streams and input socket, as
    /// its agent reported them at start; `None` for dedicated Xorg.
    pub wayland: Option<super::wayland::WaylandAgentReady>,
    /// The session's audio, as its agent established it.
    pub audio: Option<super::agent::SessionAudioReady>,
    /// The outputs the sign-in that created or last reattached to this
    /// headless Wayland desktop asked for (primary first): a reconfigurable
    /// desktop is moved to them before the attachment's first capture
    /// epoch. `None` for dedicated Xorg or when the sign-in named none.
    pub requested_outputs: Option<Vec<arcen_session::wayland_outputs::PlacedOutput>>,
    /// The depth this dedicated Xorg desktop was created at, as its server
    /// reported it. Fixed for the desktop's whole life: a reattachment is
    /// served from it and never replaces the desktop to change it. `None`
    /// for a headless Wayland desktop.
    pub x11_desktop_depth: Option<arcen_media::video::DesktopDepth>,
    /// The desktop's own logind seat (`seat-arcen-pen-<id>`) when its
    /// compositor runs natively on it (ADR 0015); `None` for headless Wayland
    /// and dedicated Xorg.
    pub native_seat: Option<String>,
    /// A joined console session (ADR 0025): the user's own, which the Pier
    /// never starts or ends.
    pub console: bool,
    /// A joined console another remote-desktop product owns, shown as it is
    /// (ADR 0025 §8): its outputs are never changed, and its own client
    /// connecting ends the attachment.
    pub console_guest: bool,
    /// Why a joined console is shown as it is instead of as the Deck's
    /// layout; the Deck is told (`host_layout_kept`).
    pub console_layout_kept: Option<String>,
    /// The RandR outputs such a console's monitors are captured from, in
    /// the committed plan's order; `None` when outputs follow the plan.
    pub console_shown_outputs: Option<Vec<String>>,
    /// What a joined console's desk shows while the Deck is attached, as
    /// its sign-in settled it (ADR 0025 §5); `None` for a desktop Arcen
    /// created.
    pub console_desk_privacy:
        Option<arcen_session::console_session::desk_privacy::DeskPrivacyStatus>,
}

#[derive(Debug, Error)]
pub enum LifecycleError {
    #[error("desktop session is busy")]
    Busy,
    #[error("session launcher failed: {0}")]
    Launcher(#[from] LauncherError),
    #[error("timezone restore lease could not be constructed or transitioned")]
    TimezoneLease,
    #[error("direct resume authority could not be initialized")]
    ResumeAuthority,
    #[error("authenticated native session changed")]
    NativeSessionChanged,
    #[error("display ownership is unavailable")]
    DisplayOwnership,
}

/// Durable, monotonic latch tracking whether *this* persistent desktop's
/// currently committed multi-monitor plan has ever reached a usable
/// attachment (see `AttachmentEnd::reached_usable` in `net::server`),
/// across any number of past attachments/reconnects since the plan was
/// last (re)committed at `Create`.
///
/// Lives on [`DesktopSession`] — a brand-new instance (`false`) is
/// constructed exactly once per fresh `Create` (never on `Reconnect`,
/// which reuses the existing `DesktopSession` untouched), and the whole
/// value is dropped with the `DesktopSession` when the desktop is
/// terminated/removed. So "reset on new desktop/plan" and "session
/// removal resets" both fall out of construction alone: there is no
/// explicit reset path, only ever constructing a fresh, unproven `false`
/// instance for a fresh plan.
///
/// Deliberately just a plain monotonic OR-latch: [`Self::mark`] can only
/// ever move `false` -> `true`, never back. Combined with
/// [`SessionRegistry::mark_multi_monitor_ever_usable`]'s
/// generation/username match guard (which makes a stale/late-arriving
/// mark for an already-replaced desktop a no-op rather than mutating the
/// wrong generation's state), concurrent attachments and cleanup can
/// never regress an already-proven-usable desktop back to unproven.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct MultiMonitorEverUsable(bool);

impl MultiMonitorEverUsable {
    const fn new() -> Self {
        Self(false)
    }

    fn mark(&mut self) {
        self.0 = true;
    }

    const fn get(self) -> bool {
        self.0
    }
}

/// The request an attachment to a held desktop was made for, as
/// [`reattach_displays`] compares it: the committed plan (by
/// [`LinuxTopologyPlan::same_desktop`]) and, for a joined console, its one
/// display ([`super::launcher::ConsoleDisplayRequest`]).
struct AttachRequest<'a> {
    plan: Option<&'a LinuxTopologyPlan>,
    console: Option<super::launcher::ConsoleDisplayRequest>,
}

impl PartialEq for AttachRequest<'_> {
    fn eq(&self, other: &Self) -> bool {
        let plans = match (self.plan, other.plan) {
            (Some(held), Some(current)) => held.same_desktop(current),
            (held, current) => held.is_none() && current.is_none(),
        };
        plans && self.console == other.console
    }
}

/// Before a Wayland-creating launcher creates a desktop: the refusal, or
/// `None` to go on, having switched `pending` to join the account's own
/// proven Wayland session when it holds one (S4b).
async fn before_creating(
    pending: &mut AuthenticatedLauncher,
) -> Option<arcen_session::console_session::ConsoleNotice> {
    use super::console_wayland::BeforeCreatingOutcome;
    match super::console_wayland::before_creating(pending.identity.uid, pending.identity.gid).await
    {
        BeforeCreatingOutcome::Create => None,
        BeforeCreatingOutcome::JoinConsole => {
            pending.join_wayland_console();
            None
        }
        BeforeCreatingOutcome::Refuse(notice) => Some(notice),
    }
}

/// The console pre-check's answer for the account's own identified Wayland
/// session: none when the shared decision joins it (locked or not), so
/// the console launcher reaches its join (S4b, `run_wayland_join`); the
/// refusal when it is refused or this Pier has no adapter.
fn wayland_console_refusal(
    join: &arcen_session::console_session::wayland_join::WaylandJoin,
) -> Option<arcen_session::console_session::ConsoleRefusal> {
    join.refusal()
}

/// Whether a disconnected persistent desktop has exceeded the operator
/// configured idle lifetime and should be torn down before serving a new
/// connection.
///
/// The clock starts only when the desktop becomes disconnected, not when it
/// is created: connected desktops are always kept, and an absent configured
/// limit preserves the historical persistent-desktop behaviour exactly. At
/// the exact boundary the desktop is still retained; reaping starts only
/// once the disconnected age is greater than the limit.
///
/// Extracted to exactly the state this policy depends on so it is directly
/// unit-testable without a live registry, Xorg, systemd, or launcher process.
fn disconnected_idle_lifetime_expired(
    connected: bool,
    disconnected_for: Option<Duration>,
    configured_limit: Option<Duration>,
) -> bool {
    if connected {
        return false;
    }
    match (disconnected_for, configured_limit) {
        (Some(disconnected_for), Some(configured_limit)) => disconnected_for > configured_limit,
        _ => false,
    }
}

struct DesktopSession {
    launcher: SessionLauncher,
    connected: bool,
    disconnected_since: Option<SystemTime>,
    generation: u64,
    created_at: SystemTime,
    timezone: Option<IanaTimeZone>,
    timezone_lease: Option<RestoreLease>,
    held_display: Option<HeldDisplayResources>,
    /// See [`SessionMetadata::multi_monitor_plan`]. Committed at `Create`;
    /// replaced only when a reattach moves a reconfigurable headless Wayland
    /// desktop to another topology in place.
    multi_monitor_plan: Option<LinuxTopologyPlan>,
    multi_monitor_carrier: Option<MultiMonitorCarrierMsg>,
    /// The Deck's own plan when [`Self::multi_monitor_plan`] serves it as
    /// another product's desktop shows it (a joined guest console): a
    /// reattach is the same topology when it asks for this one.
    requested_multi_monitor_plan: Option<LinuxTopologyPlan>,
    /// See [`MultiMonitorEverUsable`]. Always starts `false` for a fresh
    /// `Create` (matching a freshly committed `multi_monitor_plan`), and
    /// is otherwise only ever latched to `true` via
    /// [`SessionRegistry::mark_multi_monitor_ever_usable`].
    multi_monitor_ever_usable: MultiMonitorEverUsable,
    /// See [`SessionMetadata::requested_outputs`].
    requested_outputs: Option<Vec<arcen_session::wayland_outputs::PlacedOutput>>,
    /// A joined console's one-display request it was attached for; `None`
    /// for a desktop of the Pier's own, which resizes its one display at
    /// every attachment.
    console_display: Option<super::launcher::ConsoleDisplayRequest>,
    /// logind removed this desktop's session while an attachment held it:
    /// the desktop is torn down when that attachment ends, never retained.
    logind_session_removed: bool,
    /// Watches logind for this desktop's session ending outside Arcen;
    /// stopped with the desktop.
    _removal_watch: Option<RemovalWatch>,
}

/// Aborts a desktop's logind removal watch when the desktop goes.
#[cfg_attr(
    not(all(target_os = "linux", feature = "wayland-provider")),
    allow(dead_code)
)]
struct RemovalWatch(tokio::task::AbortHandle);

impl Drop for RemovalWatch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// What a desktop whose logind session ended outside Arcen becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndedDesktop {
    /// Nobody is attached: torn down now (a native seat is released).
    TearDownNow,
    /// An attachment still holds it: torn down when that ends.
    TearDownAtDetach,
}

fn ended_desktop(connected: bool) -> EndedDesktop {
    if connected {
        EndedDesktop::TearDownAtDetach
    } else {
        EndedDesktop::TearDownNow
    }
}

impl DesktopSession {
    /// How a headless Wayland desktop's compositor provides outputs, when
    /// the agent serves its output socket; `None` for dedicated Xorg.
    fn wayland_output_mode(&self) -> Option<arcen_session::wayland_outputs::VirtualOutputMode> {
        self.launcher
            .wayland
            .as_ref()
            .filter(|ready| ready.output_socket.is_some())
            .map(|ready| ready.output_mode)
    }

    #[cfg(target_os = "linux")]
    fn native_seat(&self) -> Option<String> {
        self.launcher
            .seat_pen
            .as_ref()
            .filter(|pen| pen.is_native())
            .map(|pen| pen.seat())
    }

    #[cfg(not(target_os = "linux"))]
    fn native_seat(&self) -> Option<String> {
        None
    }

    fn metadata(&self, reconnected: bool) -> SessionMetadata {
        SessionMetadata {
            username: self.launcher.identity.username.clone(),
            uid: self.launcher.identity.uid,
            session_id: self
                .launcher
                .environment
                .session_id()
                .unwrap_or_default()
                .to_string(),
            session_type: self.launcher.environment.session_type().to_string(),
            desktop: self.launcher.environment.desktop().to_string(),
            display: self.launcher.environment.display().to_string(),
            agent_pid: self.launcher.agent_pid,
            generation: self.generation,
            reconnected,
            timezone: self.timezone.clone(),
            multi_monitor_plan: self.multi_monitor_plan.clone(),
            multi_monitor_carrier: self.multi_monitor_carrier,
            wayland: self.launcher.wayland.clone(),
            audio: self.launcher.audio.clone(),
            requested_outputs: self.requested_outputs.clone(),
            x11_desktop_depth: self.launcher.x11_desktop_depth,
            native_seat: self.native_seat(),
            console: self.launcher.is_console(),
            console_guest: self.launcher.is_console_guest(),
            console_layout_kept: self.launcher.console_layout_kept(),
            console_shown_outputs: self.launcher.console_shown_outputs(),
            console_desk_privacy: self.launcher.console_desk_privacy(),
        }
    }

    fn execution(&self) -> UserExecution {
        self.launcher.execution()
    }

    async fn shutdown(mut self) {
        let age_seconds = self
            .created_at
            .elapsed()
            .map_or(0, |elapsed| elapsed.as_secs());
        let mut timezone_lease = self.timezone_lease.take();
        if let Some(mut held_display) = self.held_display.take() {
            held_display.restore().await;
        }
        let agent_exit_confirmed = self.launcher.shutdown().await;
        if complete_timezone_restore_after_shutdown(&mut timezone_lease, agent_exit_confirmed)
            .is_err()
        {
            tracing::warn!(
                target: crate::logging::target::SESSION,
                agent_exit_confirmed,
                "process timezone restore lease was not completed after desktop teardown"
            );
        }
        tracing::info!(
            target: crate::logging::target::SESSION,
            age_seconds,
            "persistent authenticated desktop launcher stopped"
        );
    }
}

pub struct SessionRegistry {
    inner: Mutex<RegistryState>,
    cleanup: Mutex<Option<CleanupTask>>,
    resume: Arc<ResumeRegistry>,
    disconnected_idle_lifetime: Option<Duration>,
    handover: Mutex<HandoverState>,
}

/// The desktop's change-of-account state (ADR 0025 §13), in Pier memory
/// only: a restart forgets every offer.
#[derive(Debug, Default)]
pub(crate) struct HandoverState {
    /// The shared transaction ledger.
    pub(crate) ledger: arcen_session::session_handover::consent::SwitchLedger,
    /// Advanced on every attach and detach of an Arcen client, and on
    /// every change of what another product's client shows.
    epoch: u64,
    next_connection: u64,
    /// What another product's client showed when last read
    /// (`remote_access::ForeignEvidence::fingerprint`).
    foreign: Option<String>,
}

#[derive(Default)]
struct RegistryState {
    session: Option<DesktopSession>,
    draining: bool,
}

struct CleanupTask {
    handle: JoinHandle<()>,
    completed: watch::Receiver<bool>,
}

struct CleanupCompletion {
    registry: Weak<SessionRegistry>,
    completed: Option<watch::Sender<bool>>,
}

impl Drop for CleanupCompletion {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            registry.inner.lock().unwrap().draining = false;
        }
        if let Some(completed) = self.completed.take() {
            let _ = completed.send(true);
        }
    }
}

impl SessionRegistry {
    pub(crate) fn new(
        disconnected_idle_lifetime: Option<Duration>,
    ) -> Result<Arc<Self>, ResumeRegistryError> {
        Ok(Arc::new(Self {
            inner: Mutex::new(RegistryState::default()),
            cleanup: Mutex::new(None),
            resume: ResumeRegistry::new()?,
            disconnected_idle_lifetime,
            handover: Mutex::new(HandoverState::default()),
        }))
    }

    pub(crate) fn resume(&self) -> &Arc<ResumeRegistry> {
        &self.resume
    }

    /// The change-of-account ledger, locked. Never held across an await.
    pub(crate) fn handover(&self) -> std::sync::MutexGuard<'_, HandoverState> {
        self.handover.lock().unwrap()
    }

    /// A connection's own id in the ledger.
    pub(crate) fn next_handover_connection(
        &self,
    ) -> arcen_session::session_handover::consent::ConnectionId {
        let mut handover = self.handover();
        handover.next_connection += 1;
        arcen_session::session_handover::consent::ConnectionId::new(handover.next_connection)
    }

    /// The attachment epoch now.
    pub(crate) fn attachment_epoch(&self) -> arcen_session::session_handover::AttachmentEpoch {
        arcen_session::session_handover::AttachmentEpoch::new(self.handover().epoch)
    }

    /// A client attached or detached: an offer made before is stale.
    pub(crate) fn note_attachment(&self) {
        let mut handover = self.handover();
        handover.epoch = handover.epoch.wrapping_add(1);
    }

    /// What another product's client shows now: any change since the last
    /// reading (a client that came, went or was replaced) advances the
    /// epoch, so an offer made before it is stale.
    pub(crate) fn observe_foreign(&self, fingerprint: &str) {
        let mut handover = self.handover();
        if handover.foreign.as_deref() != Some(fingerprint) {
            if handover.foreign.is_some() {
                handover.epoch = handover.epoch.wrapping_add(1);
            }
            handover.foreign = Some(fingerprint.to_owned());
        }
    }

    /// Whether an Arcen Deck is attached to the desktop of `uid` now.
    pub(crate) fn arcen_attached(&self, uid: u32) -> bool {
        self.inner
            .lock()
            .unwrap()
            .session
            .as_ref()
            .is_some_and(|session| session.connected && session.launcher.identity.uid == uid)
    }

    pub async fn acquire(
        self: &Arc<Self>,
        mut pending: AuthenticatedLauncher,
        multi_monitor: Option<(LinuxTopologyPlan, MultiMonitorCarrierMsg)>,
        _replace_incompatible_desktop: bool,
    ) -> Result<SessionLease, LifecycleError> {
        // Attached unconditionally, before this connection's fate (Create /
        // Reconnect / Busy / Dead-then-retry) is decided below: harmless
        // no-op whenever `pending` ends up discarded without `.open()`
        // (Reconnect/Busy/Dead), and the only source of truth this
        // connection has for what to persist on an actual `Create`.
        pending.set_multi_monitor_plan(multi_monitor.as_ref().map(|(plan, _carrier)| plan));
        // The console is decided afresh for every sign-in, a reattachment
        // too: while the Deck was away another account may have taken the
        // workstation (ADR 0025).
        if pending.joins_console() {
            use arcen_session::console_session::{decide_on_read, ConsoleDecision};
            // An unreadable logind refuses here: it never reads as "nobody
            // is signed in", which would let the launcher start a second
            // login session for an account that may hold one.
            let sessions = super::console::read_sessions().await;
            let refusal = match decide_on_read(
                &sessions,
                pending.identity.uid,
                super::login_session::console_host_for_sign_in(),
            ) {
                ConsoleDecision::Refuse(refusal) => Some(refusal),
                ConsoleDecision::JoinWayland(target) => wayland_console_refusal(
                    &super::console_wayland::identify(&target, pending.identity.gid).await,
                ),
                ConsoleDecision::Attach { .. }
                | ConsoleDecision::SignInThroughGreeter { .. }
                | ConsoleDecision::StartLoginSession { .. } => None,
            };
            if let Some(refusal) = refusal {
                tracing::warn!(
                    target: crate::logging::target::SESSION,
                    username = %pending.identity.username,
                    reason_class = refusal.token(),
                    "the console sign-in is refused before any desktop is joined"
                );
                return Err(LifecycleError::Launcher(LauncherError::Console(
                    super::console::notice_for(refusal, &sessions, pending.identity.uid),
                )));
            }
        }
        // A Pier that creates its own Wayland desktops never builds one for
        // an account that holds a session at the workstation, nor when
        // logind cannot say whether it does (ADR 0025). Asked before any
        // desktop is torn down for a replacement; a reconnect to the
        // account's own Arcen desktop creates nothing and is not refused.
        // The account's own proven Wayland session is joined instead (S4b).
        let creation_refusal = if pending.creates_wayland_desktop() {
            before_creating(&mut pending).await
        } else {
            None
        };
        // A sign-in switched to join the account's Wayland session creates
        // no desktop: a replacement would tear the account's Arcen desktop
        // down for nothing, so it is kept and the sign-in refused.
        let replacement_refusal = creation_refusal.clone().or_else(|| {
            pending
                .joins_wayland_console()
                .then(|| arcen_session::console_session::ConsoleRefusal::SessionChanged.into())
        });
        // A teardown or a wait before the creation: the answer is asked
        // again just before the desktop is created.
        let mut waited = false;
        let mut pending = Some(pending);
        loop {
            let decision = {
                let mut guard = self.inner.lock().unwrap();
                if guard.draining {
                    ExistingDecision::Draining
                } else {
                    let dead = guard
                        .session
                        .as_mut()
                        .is_some_and(|existing| !existing.launcher.is_running());
                    if dead {
                        guard.draining = true;
                        ExistingDecision::Dead(Box::new(
                            guard.session.take().expect("existing session"),
                        ))
                    } else if let Some((disconnected_for, configured_limit)) =
                        guard.session.as_ref().and_then(|existing| {
                            let disconnected_for = existing
                                .disconnected_since
                                .and_then(|since| since.elapsed().ok());
                            disconnected_idle_lifetime_expired(
                                existing.connected,
                                disconnected_for,
                                self.disconnected_idle_lifetime,
                            )
                            .then_some((disconnected_for?, self.disconnected_idle_lifetime?))
                        })
                    {
                        guard.draining = true;
                        ExistingDecision::IdleExpired(
                            Box::new(guard.session.take().expect("existing session")),
                            disconnected_for,
                            configured_limit,
                        )
                    } else {
                        match guard.session.as_mut() {
                            Some(existing) => match decide_existing(
                                &existing.launcher.identity.username,
                                existing.connected,
                                &pending
                                    .as_ref()
                                    .expect("pending launcher")
                                    .identity
                                    .username,
                            ) {
                                Arbitration::Reconnect => {
                                    let requested_plan =
                                        multi_monitor.as_ref().map(|(plan, _carrier)| plan);
                                    let topology_matches = match (
                                        existing
                                            .requested_multi_monitor_plan
                                            .as_ref()
                                            .or(existing.multi_monitor_plan.as_ref()),
                                        requested_plan,
                                    ) {
                                        (Some(existing), Some(requested)) => {
                                            existing.same_desktop(requested)
                                        }
                                        (existing, requested) => {
                                            existing.is_none() && requested.is_none()
                                        }
                                    };
                                    // A reconfigurable headless Wayland
                                    // desktop moves to the requested
                                    // topology in place (before the
                                    // attachment's first capture epoch)
                                    // instead of being replaced: its
                                    // applications stay.
                                    let requested_virtual = requested_plan.is_none_or(|plan| {
                                        plan.backend
                                            == crate::display::topology::LinuxTopologyBackend::VirtualOutputs
                                    });
                                    let pending_launcher =
                                        pending.as_ref().expect("pending launcher");
                                    // A joined Wayland session serves its own
                                    // monitors whatever is asked (it is not
                                    // laid out for a Deck yet): only its
                                    // committed plan is compared, as before.
                                    let xorg_console = existing.launcher.is_console()
                                        && existing.launcher.wayland.is_none();
                                    let held = if xorg_console {
                                        HeldDesktop::JoinedConsole
                                    } else if requested_virtual
                                        && existing
                                            .wayland_output_mode()
                                            .is_some_and(|mode| mode.reconfigurable())
                                    {
                                        HeldDesktop::OwnReconfigurable
                                    } else {
                                        HeldDesktop::OwnFixed
                                    };
                                    let held_request = AttachRequest {
                                        plan: existing
                                            .requested_multi_monitor_plan
                                            .as_ref()
                                            .or(existing.multi_monitor_plan.as_ref()),
                                        console: existing.console_display,
                                    };
                                    let current_request = AttachRequest {
                                        plan: requested_plan,
                                        console: (pending_launcher.joins_console()
                                            && !pending_launcher.joins_wayland_console())
                                        .then(|| pending_launcher.console_display_request()),
                                    };
                                    let displays = reattach_displays(
                                        held,
                                        &held_request,
                                        &current_request,
                                        replacement_refusal.is_some(),
                                    );
                                    tracing::info!(
                                        target: crate::logging::target::SESSION,
                                        attachment = AttachmentKind::Connect.token(),
                                        action = displays.token(),
                                        topology_matches,
                                        "the account's held desktop takes this Deck's current display request"
                                    );
                                    let in_place = displays == ReattachDisplays::ReconfigureInPlace;
                                    if in_place {
                                        tracing::info!(
                                            target: crate::logging::target::SESSION,
                                            action = arcen_session::wayland_outputs::TopologyReattach::ReconfigureInPlace.token(),
                                            from_monitors = existing.multi_monitor_plan.as_ref().map_or(1, |plan| plan.monitors.len()),
                                            to_monitors = requested_plan.map_or(1, |plan| plan.monitors.len()),
                                            "reattach moves the headless Wayland desktop to the requested topology in place"
                                        );
                                        existing.multi_monitor_plan = multi_monitor
                                            .as_ref()
                                            .map(|(plan, _carrier)| plan.clone());
                                        existing.multi_monitor_carrier =
                                            multi_monitor.as_ref().map(|(_plan, carrier)| *carrier);
                                        existing.multi_monitor_ever_usable =
                                            MultiMonitorEverUsable::new();
                                    }
                                    let previous_outputs = existing.requested_outputs.clone();
                                    if existing.launcher.wayland.is_some() {
                                        existing.requested_outputs = pending
                                            .as_ref()
                                            .expect("pending launcher")
                                            .requested_wayland_outputs();
                                    }
                                    // The current client layout is
                                    // authoritative, never served from an
                                    // earlier attachment: a joined console is
                                    // attached afresh in the same session; a
                                    // desktop of the Pier's own that cannot
                                    // take it in place is replaced.
                                    if displays == ReattachDisplays::KeepAndRefuse {
                                        existing.requested_outputs = previous_outputs;
                                        tracing::warn!(
                                            target: crate::logging::target::SESSION,
                                            username = %existing.launcher.identity.username,
                                            reason_class = replacement_refusal
                                                .as_ref()
                                                .map_or("", |notice| notice.token()),
                                            "the account's desktop cannot serve the requested layout, and a new one may not be created; the desktop is kept and the sign-in refused"
                                        );
                                        ExistingDecision::Busy(replacement_refusal.clone())
                                    } else if matches!(
                                        displays,
                                        ReattachDisplays::FreshAttachment
                                            | ReattachDisplays::ReplaceDesktop
                                    ) {
                                        guard.draining = true;
                                        ExistingDecision::Replace(Box::new(
                                            guard.session.take().expect("existing session"),
                                        ))
                                    } else {
                                        let requested_timezone =
                                            pending.as_ref().expect("pending launcher").timezone();
                                        if timezone_mismatch(
                                            existing.timezone.as_ref(),
                                            requested_timezone,
                                        ) {
                                            tracing::warn!(
                                                target: crate::logging::target::SESSION,
                                                active_timezone = existing
                                                    .timezone
                                                    .as_ref()
                                                    .map_or("<none>", IanaTimeZone::as_str),
                                                requested_timezone = requested_timezone
                                                    .map_or("<none>", IanaTimeZone::as_str),
                                                "reconnect timezone differs from persistent desktop; retaining active timezone"
                                            );
                                        }
                                        existing.connected = true;
                                        existing.disconnected_since = None;
                                        // A joined console was handed back
                                        // locked when the Deck left: make it
                                        // private again (as this sign-in's
                                        // Deck chose) before it is shown,
                                        // and hear how far it could be.
                                        let attach = existing.launcher.console_attach(
                                            pending
                                                .as_ref()
                                                .expect("pending launcher")
                                                .deck_desk_privacy(),
                                        );
                                        let replacement = pending
                                            .as_ref()
                                            .expect("pending launcher")
                                            .session_log_id();
                                        let previous = existing
                                            .launcher
                                            .replace_session_log_id(replacement.clone());
                                        ExistingDecision::Reconnect(Box::new((
                                            existing.metadata(true),
                                            existing.execution(),
                                            replacement,
                                            previous,
                                            attach,
                                        )))
                                    }
                                }
                                Arbitration::Busy => ExistingDecision::Busy(
                                    existing.launcher.console_refusal_for_another_user(),
                                ),
                            },
                            None => ExistingDecision::Create,
                        }
                    }
                }
            };

            match decision {
                ExistingDecision::Dead(session) => {
                    waited = true;
                    tracing::warn!(
                        target: crate::logging::target::SESSION,
                        username = %session.launcher.identity.username,
                        "session launcher died; tearing down stale desktop state"
                    );
                    let completion = self.spawn_cleanup(async move {
                        (*session).shutdown().await;
                    });
                    wait_for_cleanup_completion(completion).await;
                }
                ExistingDecision::Replace(session) => {
                    waited = true;
                    tracing::warn!(
                        target: crate::logging::target::SESSION,
                        username = %session.launcher.identity.username,
                        "client authorised replacing a persistent desktop whose committed topology cannot serve the requested layout; tearing it down for a fresh create"
                    );
                    let completion = self.spawn_cleanup(async move {
                        (*session).shutdown().await;
                    });
                    wait_for_cleanup_completion(completion).await;
                }
                ExistingDecision::IdleExpired(session, disconnected_for, configured_limit) => {
                    waited = true;
                    tracing::info!(
                        target: crate::logging::target::SESSION,
                        username = %session.launcher.identity.username,
                        disconnected_age_seconds = disconnected_for.as_secs(),
                        configured_limit_seconds = configured_limit.as_secs(),
                        "disconnected persistent desktop exceeded configured idle lifetime; tearing it down for a fresh create"
                    );
                    let completion = self.spawn_cleanup(async move {
                        (*session).shutdown().await;
                    });
                    wait_for_cleanup_completion(completion).await;
                }
                ExistingDecision::Draining => {
                    waited = true;
                    self.wait_for_cleanup().await;
                }
                ExistingDecision::Reconnect(reconnect) => {
                    let (mut metadata, execution, session_log_id, previous_session_log_id, attach) =
                        *reconnect;
                    pending.take().expect("pending launcher").discard().await;
                    if let Some(answer) = attach {
                        let outcome = answer.await.unwrap_or_else(|_| {
                            Err(
                                arcen_session::console_session::ConsoleRefusal::SessionUnreachable
                                    .into(),
                            )
                        });
                        // This Deck's hello says what its own attachment
                        // kept private, and whether it changed the desktop.
                        if let Ok(attached) = &outcome {
                            metadata.console_desk_privacy = Some(attached.desk);
                            metadata
                                .console_layout_kept
                                .clone_from(&attached.layout_kept);
                        }
                        if let Err(notice) = outcome {
                            tracing::warn!(
                                target: crate::logging::target::SESSION,
                                username = %metadata.username,
                                session_id = %metadata.session_id,
                                reason_class = notice.token(),
                                "the returning Deck is not attached to the console session; it is released"
                            );
                            self.release_refused_console(metadata.generation, &metadata.username)
                                .await;
                            return Err(LifecycleError::Launcher(LauncherError::Console(notice)));
                        }
                    }
                    tracing::info!(
                        target: crate::logging::target::SESSION,
                        sid = %session_log_id,
                        previous_sid = %previous_session_log_id,
                        username = %metadata.username,
                        uid = metadata.uid,
                        session_id = %metadata.session_id,
                        generation = metadata.generation,
                        "reattached to persistent authenticated desktop"
                    );
                    self.note_attachment();
                    return Ok(SessionLease::new(Arc::downgrade(self), metadata, execution));
                }
                ExistingDecision::Busy(console) => {
                    pending.take().expect("pending launcher").discard().await;
                    // Another account's joined console session: the same
                    // typed refusal the launcher gives when it finds it.
                    return Err(console.map_or(LifecycleError::Busy, |refusal| {
                        LifecycleError::Launcher(LauncherError::Console(refusal))
                    }));
                }
                ExistingDecision::Create => break,
            }
        }

        let mut pending = pending.take().expect("pending launcher");
        if pending.creates_wayland_desktop() {
            let refusal = if waited {
                before_creating(&mut pending).await
            } else {
                creation_refusal
            };
            if let Some(notice) = refusal {
                pending.discard().await;
                return Err(LifecycleError::Launcher(LauncherError::Console(notice)));
            }
        }
        // A joined console session keeps the user's own time zone.
        let mut timezone = if pending.joins_console() {
            None
        } else {
            pending.timezone().cloned()
        };
        let original_timezone = std::env::var("TZ").ok();
        let mut timezone_lease = prepare_timezone_for_open(
            &pending.identity,
            &pending.session_log_id(),
            &mut timezone,
            original_timezone.as_deref(),
        );
        pending.set_timezone(timezone.clone());
        let requested_outputs = pending.requested_wayland_outputs();
        let console_display = pending
            .joins_console()
            .then(|| pending.console_display_request());
        let launcher = match pending.open().await {
            Ok(launcher) => launcher,
            Err(error) => {
                if complete_timezone_restore_after_shutdown(&mut timezone_lease, true).is_err() {
                    tracing::warn!(
                        target: crate::logging::target::SESSION,
                        "timezone lease transition failed after awaited launcher open cleanup"
                    );
                }
                return Err(error.into());
            }
        };
        if mark_timezone_applied(&mut timezone_lease).is_err() {
            let agent_exit_confirmed = launcher.shutdown().await;
            let _ =
                complete_timezone_restore_after_shutdown(&mut timezone_lease, agent_exit_confirmed);
            return Err(LifecycleError::TimezoneLease);
        }
        let launcher_is_wayland = launcher.wayland.is_some();
        let launcher_is_console = launcher.is_console();
        // A joined console that could not take the plan's layout commits no
        // plan; the Pier then ends the sign-in with the reason (ADR 0025 §6).
        let multi_monitor = multi_monitor.filter(|_| launcher.serves_committed_monitors());
        // Another product's desktop is never laid out for the Deck: the plan
        // is served as that desktop shows it, and the Deck's own plan is kept
        // to recognise the same Deck when it resumes.
        let requested_multi_monitor_plan = multi_monitor
            .as_ref()
            .filter(|_| launcher.is_console_guest())
            .map(|(plan, _carrier)| plan.clone());
        let multi_monitor = multi_monitor.and_then(|(plan, carrier)| {
            launcher
                .fit_committed_plan(plan)
                .map(|plan| (plan, carrier))
        });
        let requested_multi_monitor_plan =
            requested_multi_monitor_plan.filter(|_| multi_monitor.is_some());
        let desktop = DesktopSession {
            launcher,
            connected: true,
            disconnected_since: None,
            generation: 1,
            created_at: SystemTime::now(),
            timezone,
            timezone_lease,
            held_display: None,
            multi_monitor_plan: multi_monitor.as_ref().map(|(plan, _carrier)| plan.clone()),
            multi_monitor_carrier: multi_monitor.map(|(_plan, carrier)| carrier),
            requested_multi_monitor_plan,
            multi_monitor_ever_usable: MultiMonitorEverUsable::new(),
            requested_outputs: if launcher_is_wayland {
                requested_outputs
            } else {
                None
            },
            console_display: console_display
                .filter(|_| launcher_is_console && !launcher_is_wayland),
            logind_session_removed: false,
            _removal_watch: None,
        };
        let metadata = desktop.metadata(false);
        let execution = desktop.execution();
        {
            let mut guard = self.inner.lock().unwrap();
            debug_assert!(
                guard.session.is_none() && !guard.draining,
                "connection permit serializes session creation"
            );
            guard.session = Some(desktop);
        }
        #[cfg(all(target_os = "linux", feature = "wayland-provider"))]
        self.watch_logind_removal(&metadata.session_id);
        tracing::info!(
            target: crate::logging::target::SESSION,
            username = %metadata.username,
            uid = metadata.uid,
            session_id = %metadata.session_id,
            session_type = %metadata.session_type,
            desktop = %metadata.desktop,
            display = %metadata.display,
            agent_pid = metadata.agent_pid,
            "persistent authenticated graphical session created"
        );
        self.note_attachment();
        Ok(SessionLease::new(Arc::downgrade(self), metadata, execution))
    }

    pub fn request_shutdown(&self) {
        if let Err(error) = self.resume.shutdown() {
            tracing::error!(
                target: crate::logging::target::SESSION,
                ?error,
                "resume authority shutdown request failed closed"
            );
        }
    }

    pub async fn shutdown(self: &Arc<Self>) {
        if let Err(error) = self.resume.shutdown() {
            tracing::error!(
                target: crate::logging::target::SESSION,
                ?error,
                "resume authority shutdown failed closed"
            );
        }
        let session = {
            let mut guard = self.inner.lock().unwrap();
            if guard.draining {
                None
            } else {
                let session = guard.session.take();
                guard.draining = session.is_some();
                session
            }
        };
        if let Some(session) = session {
            self.spawn_cleanup(async move {
                session.shutdown().await;
            });
        }
        self.join_cleanup().await;
        if let Err(error) = self.resume.complete_shutdown() {
            tracing::error!(
                target: crate::logging::target::SESSION,
                ?error,
                "resume authority shutdown completion failed closed"
            );
        }
    }

    pub fn hold_display(
        &self,
        generation: u64,
        username: &str,
        resources: HeldDisplayResources,
    ) -> Result<(), LifecycleError> {
        let mut guard = self.inner.lock().unwrap();
        let session = guard
            .session
            .as_mut()
            .ok_or(LifecycleError::DisplayOwnership)?;
        if session.generation != generation
            || session.launcher.identity.username != username
            || session.held_display.is_some()
        {
            return Err(LifecycleError::DisplayOwnership);
        }
        session.held_display = Some(resources);
        Ok(())
    }

    pub fn take_held_display(
        &self,
        generation: u64,
        username: &str,
    ) -> Result<HeldDisplayResources, LifecycleError> {
        let mut guard = self.inner.lock().unwrap();
        let session = guard
            .session
            .as_mut()
            .ok_or(LifecycleError::DisplayOwnership)?;
        if session.generation != generation || session.launcher.identity.username != username {
            return Err(LifecycleError::DisplayOwnership);
        }
        session
            .held_display
            .take()
            .ok_or(LifecycleError::DisplayOwnership)
    }

    /// Atomically latches that the persistent desktop identified by
    /// `(generation, username)` has reached a usable multi-monitor
    /// attachment at least once. A no-op if the desktop has since been
    /// replaced/removed or `generation`/`username` no longer match the
    /// live desktop (a stale attachment can never mutate a different
    /// generation's state), and a no-op (not a regression) if already
    /// latched `true`. See [`MultiMonitorEverUsable`].
    pub fn mark_multi_monitor_ever_usable(&self, generation: u64, username: &str) {
        let mut guard = self.inner.lock().unwrap();
        if let Some(session) = guard.session.as_mut() {
            if session.generation == generation && session.launcher.identity.username == username {
                session.multi_monitor_ever_usable.mark();
            }
        }
    }

    /// Whether the persistent desktop identified by `(generation,
    /// username)` has ever reached a usable multi-monitor attachment,
    /// across any past attachment (including reconnects) since its
    /// currently committed plan was last (re)committed. Returns `false`
    /// if the desktop no longer exists or `generation`/`username` no
    /// longer match — the same safe default a freshly created desktop
    /// starts at. See [`MultiMonitorEverUsable`].
    pub fn multi_monitor_ever_usable(&self, generation: u64, username: &str) -> bool {
        let guard = self.inner.lock().unwrap();
        guard.session.as_ref().is_some_and(|session| {
            session.generation == generation
                && session.launcher.identity.username == username
                && session.multi_monitor_ever_usable.get()
        })
    }

    /// Lab (`wayland.lab_seat_pen`): the pen of the desktop `generation` of
    /// `username`, and only that desktop's.
    #[cfg(target_os = "linux")]
    pub fn seat_pen(
        &self,
        generation: u64,
        username: &str,
    ) -> Option<Arc<crate::input::seat_pen::SeatPen>> {
        let guard = self.inner.lock().unwrap();
        guard
            .session
            .as_ref()
            .filter(|session| {
                session.generation == generation && session.launcher.identity.username == username
            })
            .and_then(|session| session.launcher.seat_pen.clone())
    }

    pub async fn validate_native_session(
        &self,
        metadata: &SessionMetadata,
    ) -> Result<(), LifecycleError> {
        let (session_id, uid) = {
            let mut guard = self.inner.lock().unwrap();
            let session = guard
                .session
                .as_mut()
                .ok_or(LifecycleError::NativeSessionChanged)?;
            if session.generation != metadata.generation
                || session.launcher.identity.username != metadata.username
                || session.launcher.identity.uid != metadata.uid
                || !native_processes_healthy(
                    session.launcher.is_running(),
                    session.launcher.agent_is_running(),
                )
            {
                return Err(LifecycleError::NativeSessionChanged);
            }
            (
                session
                    .launcher
                    .environment
                    .session_id()
                    .unwrap_or_default()
                    .to_string(),
                session.launcher.identity.uid,
            )
        };
        validate_active_logind_session(&session_id, uid)
            .await
            .map_err(|_| LifecycleError::NativeSessionChanged)
    }

    /// The Deck of a joined console session left with its transport (held
    /// for its resume) or came back: hand the console back locked, or make
    /// it private again and unlock it. A no-op for a created desktop.
    pub(crate) fn console_command(&self, metadata: &SessionMetadata, command: ConsoleCommand) {
        let guard = self.inner.lock().unwrap();
        if let Some(session) = guard.session.as_ref().filter(|session| {
            session.generation == metadata.generation
                && session.launcher.identity.username == metadata.username
        }) {
            session.launcher.console_command(command);
        }
    }

    /// A returning Deck of a joined console session: the launcher makes the
    /// console private again and unlocks it; the receiver answers whether
    /// it could, with the typed reason if not. `None` for a created
    /// desktop (or another generation).
    pub(crate) fn console_attach(
        &self,
        metadata: &SessionMetadata,
        deck: arcen_session::console_session::desk_privacy::DeckDeskPrivacy,
    ) -> Option<tokio::sync::oneshot::Receiver<super::launcher::ConsoleAttachOutcome>> {
        let guard = self.inner.lock().unwrap();
        guard
            .session
            .as_ref()
            .filter(|session| {
                session.generation == metadata.generation
                    && session.launcher.identity.username == metadata.username
            })
            .and_then(|session| session.launcher.console_attach(deck))
    }

    /// Every change of a joined console's desk privacy while its Deck is
    /// attached; `None` for a created desktop (or another generation).
    fn console_desk_updates(
        &self,
        metadata: &SessionMetadata,
    ) -> Option<super::launcher::ConsoleDeskUpdates> {
        let guard = self.inner.lock().unwrap();
        guard
            .session
            .as_ref()
            .filter(|session| {
                session.generation == metadata.generation
                    && session.launcher.identity.username == metadata.username
            })
            .and_then(|session| session.launcher.console_desk_updates())
    }

    /// Ends Arcen's hold on a joined console session whose returning Deck
    /// was refused (the launcher handed the console back and is leaving);
    /// the user's session itself goes on.
    pub(crate) async fn release_refused_console(self: &Arc<Self>, generation: u64, username: &str) {
        if let Some(completed) = self.start_termination(generation, username) {
            wait_for_cleanup_completion(completed).await;
        }
    }

    pub fn replace_session_log_id(
        &self,
        metadata: &SessionMetadata,
        replacement: CorrelationId,
    ) -> Result<CorrelationId, LifecycleError> {
        let guard = self.inner.lock().unwrap();
        let session = guard
            .session
            .as_ref()
            .ok_or(LifecycleError::NativeSessionChanged)?;
        if session.generation != metadata.generation
            || session.launcher.identity.username != metadata.username
        {
            return Err(LifecycleError::NativeSessionChanged);
        }
        Ok(session.launcher.replace_session_log_id(replacement))
    }

    fn start_termination(
        self: &Arc<Self>,
        generation: u64,
        username: &str,
    ) -> Option<watch::Receiver<bool>> {
        let session = {
            let mut guard = self.inner.lock().unwrap();
            if !guard.draining
                && guard.session.as_ref().is_some_and(|session| {
                    session.generation == generation
                        && session.launcher.identity.username == username
                })
            {
                guard.draining = true;
                guard.session.take()
            } else {
                None
            }
        };
        if let Some(session) = session {
            Some(self.spawn_cleanup(async move {
                session.shutdown().await;
            }))
        } else {
            self.cleanup
                .lock()
                .unwrap()
                .as_ref()
                .map(|task| task.completed.clone())
        }
    }

    fn disconnect(self: &Arc<Self>, generation: u64, username: &str) {
        self.note_attachment();
        let mut guard = self.inner.lock().unwrap();
        let state = &mut *guard;
        let Some(session) = state.session.as_mut().filter(|session| {
            session.generation == generation && session.launcher.identity.username == username
        }) else {
            return;
        };
        if session.logind_session_removed && !state.draining {
            state.draining = true;
            let session = state.session.take().expect("existing session");
            drop(guard);
            tracing::info!(
                target: crate::logging::target::SESSION,
                username,
                generation,
                "client detached from a desktop whose logind session ended outside Arcen; tearing it down"
            );
            self.spawn_cleanup(async move {
                session.shutdown().await;
            });
            return;
        }
        // A joined console is the desk's again once its Deck left without a
        // resume hold (ADR 0025 §4): the launcher hands it back (locked,
        // with its sound) and exits; the session continues. A resume hold
        // never comes here (it holds the display instead).
        if !state.draining
            && arcen_session::console_session::detached_hold::after_deck_left(
                session.launcher.is_console(),
                false,
            ) == arcen_session::console_session::detached_hold::AfterDeckLeft::LeaveConsole
        {
            state.draining = true;
            let session = state.session.take().expect("existing session");
            drop(guard);
            tracing::info!(
                target: crate::logging::target::SESSION,
                username,
                generation,
                "client detached from a joined console; it is handed back and Arcen leaves it (the session continues)"
            );
            self.spawn_cleanup(async move {
                session.shutdown().await;
            });
            return;
        }
        if session.connected {
            session.connected = false;
            session.disconnected_since = Some(SystemTime::now());
        }
        session.launcher.console_command(ConsoleCommand::Detach);
        tracing::info!(
            target: crate::logging::target::SESSION,
            username,
            generation,
            console = session.launcher.is_console(),
            "client detached; graphical session persists for reconnect"
        );
    }

    /// Watches logind for the desktop's session ending outside Arcen
    /// (`loginctl terminate-session`, an administrator's kill) and tears the
    /// desktop down, with a native desktop's seat, instead of keeping it
    /// until the next sign-in finds it dead.
    #[cfg(all(target_os = "linux", feature = "wayland-provider"))]
    fn watch_logind_removal(self: &Arc<Self>, session_id: &str) {
        if session_id.is_empty() {
            return;
        }
        let registry = Arc::downgrade(self);
        let session_id = session_id.to_string();
        let watched = session_id.clone();
        let task = tokio::spawn(async move {
            match crate::session::logind_watch::session_removed(&watched).await {
                Ok(()) => {
                    if let Some(registry) = registry.upgrade() {
                        registry.logind_session_removed(&watched);
                    }
                }
                Err(error) => tracing::warn!(
                    target: crate::logging::target::SESSION,
                    session_id = %watched,
                    %error,
                    "cannot watch logind for this desktop's session ending; an externally ended desktop is noticed at the next sign-in"
                ),
            }
        });
        let mut guard = self.inner.lock().unwrap();
        match guard.session.as_mut().filter(|session| {
            session.launcher.environment.session_id() == Some(session_id.as_str())
        }) {
            Some(session) => session._removal_watch = Some(RemovalWatch(task.abort_handle())),
            None => task.abort(),
        }
    }

    /// logind removed session `session_id`: if it is the retained desktop's,
    /// the desktop is torn down now, or when its attachment ends.
    #[cfg_attr(
        not(all(target_os = "linux", feature = "wayland-provider")),
        allow(dead_code)
    )]
    fn logind_session_removed(self: &Arc<Self>, session_id: &str) {
        let mut guard = self.inner.lock().unwrap();
        let state = &mut *guard;
        if state.draining {
            return;
        }
        let Some(session) = state
            .session
            .as_mut()
            .filter(|session| session.launcher.environment.session_id() == Some(session_id))
        else {
            return;
        };
        let username = session.launcher.identity.username.clone();
        let native_seat = session.launcher.has_native_seat();
        match ended_desktop(session.connected) {
            EndedDesktop::TearDownAtDetach => {
                session.logind_session_removed = true;
                tracing::warn!(
                    target: crate::logging::target::SESSION,
                    %username,
                    session_id,
                    native_seat,
                    "the desktop's logind session ended outside Arcen; it is torn down when the attached client goes"
                );
            }
            EndedDesktop::TearDownNow => {
                state.draining = true;
                let session = state.session.take().expect("existing session");
                drop(guard);
                tracing::warn!(
                    target: crate::logging::target::SESSION,
                    %username,
                    session_id,
                    native_seat,
                    "the retained desktop's logind session ended outside Arcen; tearing it down now"
                );
                self.spawn_cleanup(async move {
                    session.shutdown().await;
                });
            }
        }
    }

    fn spawn_cleanup<F>(self: &Arc<Self>, cleanup: F) -> watch::Receiver<bool>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let (completed_tx, completed_rx) = watch::channel(false);
        let registry = Arc::downgrade(self);
        let handle = tokio::spawn(async move {
            let _completion = CleanupCompletion {
                registry,
                completed: Some(completed_tx),
            };
            cleanup.await;
        });
        let mut slot = self.cleanup.lock().unwrap();
        debug_assert!(
            slot.as_ref().is_none_or(|task| task.handle.is_finished()),
            "only one desktop cleanup may run"
        );
        *slot = Some(CleanupTask {
            handle,
            completed: completed_rx.clone(),
        });
        completed_rx
    }

    async fn wait_for_cleanup(&self) {
        loop {
            if !self.inner.lock().unwrap().draining {
                return;
            }
            let completion = self
                .cleanup
                .lock()
                .unwrap()
                .as_ref()
                .map(|task| task.completed.clone());
            if let Some(completion) = completion {
                wait_for_cleanup_completion(completion).await;
            } else {
                tokio::task::yield_now().await;
            }
        }
    }

    async fn join_cleanup(&self) {
        self.wait_for_cleanup().await;
        let task = self.cleanup.lock().unwrap().take();
        if let Some(task) = task {
            if let Err(error) = task.handle.await {
                tracing::error!(
                    target: crate::logging::target::SESSION,
                    %error,
                    "registry-owned desktop cleanup task failed"
                );
            }
        }
    }
}

/// A capture leaving the held display, stopped and reaped on a task of its
/// own, as that task reports it: [`RetiredCapture::Stopping`] until its
/// bound elapses ([`RetiredCapture::Overdue`]) or it is seen to exit
/// ([`RetiredCapture::Exited`]). A report that stops without an exit is
/// [`RetiredCapture::Unobserved`] ([`retiring_state`]).
pub type RetiringCapture = watch::Receiver<RetiredCapture>;

/// Where a retiring capture stands now.
pub fn retiring_state(retiring: &RetiringCapture) -> RetiredCapture {
    retiring_state_of(|| retiring.has_changed().is_err(), || *retiring.borrow())
}

/// [`retiring_state`] over its two reads. Whether the report closed is read
/// first: once it is closed its value is final, so an exit reported just
/// before it closed is read as the exit, not as a report that stopped
/// without one.
fn retiring_state_of(
    closed: impl FnOnce() -> bool,
    state: impl FnOnce() -> RetiredCapture,
) -> RetiredCapture {
    let closed = closed();
    let state = state();
    if closed && state != RetiredCapture::Exited {
        RetiredCapture::Unobserved
    } else {
        state
    }
}

/// How long a restore held back by a capture that outlived its bound waits
/// for that capture's exit before it is given up.
const DEFERRED_RESTORE_BOUND: Duration = Duration::from_secs(60);

pub struct HeldDisplayResources {
    guard: Option<MetaModeGuard>,
    permit: Option<OwnedSemaphorePermit>,
    /// Captures still leaving the display: every write to it (restore,
    /// settle, reassign), its `Drop` restore and every hand-off waits for
    /// them to be seen to exit.
    retiring: Vec<RetiringCapture>,
}

impl Drop for HeldDisplayResources {
    /// Resources dropped without [`Self::restore`] (a rejected ownership
    /// transfer, a dropped attachment) restore the display only once every
    /// capture leaving it was seen to exit, on a task of their own; the
    /// guard's own `Drop` restores at once only when none is leaving.
    fn drop(&mut self) {
        if self.guard.is_none()
            || retired_display_write(self.retiring.iter().map(retiring_state))
                == RetiredDisplayWrite::Write
        {
            return;
        }
        let (guard, permit, retiring) = (
            self.guard.take(),
            self.permit.take(),
            std::mem::take(&mut self.retiring),
        );
        let Some(guard) = guard else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(restore_once_exited(guard, permit, retiring));
            }
            Err(_) => abandon_restore(guard, permit),
        }
    }
}

/// Restores a display whose capture outlived its bound once that capture is
/// seen to exit; gives the restore up when its exit will not be seen, or
/// is not within [`DEFERRED_RESTORE_BOUND`]. The session's slot is held
/// until then: a new session would otherwise take the display's current
/// size as its own to restore.
fn restore_once_exited(
    guard: MetaModeGuard,
    permit: Option<OwnedSemaphorePermit>,
    retiring: Vec<RetiringCapture>,
) -> impl std::future::Future<Output = ()> + Send + 'static {
    // Wrapped before the task exists: a task cancelled with its runtime,
    // even before it first runs, gives the restore up rather than letting
    // the guard's `Drop` restore under the capture.
    let deferred = DeferredRestore {
        guard: Some(guard),
        permit,
    };
    restore_after_exit(deferred, retiring)
}

async fn restore_after_exit(mut deferred: DeferredRestore, mut retiring: Vec<RetiringCapture>) {
    let exited = tokio::time::timeout(DEFERRED_RESTORE_BOUND, async {
        for capture in &mut retiring {
            let _ = capture
                .wait_for(|state| *state == RetiredCapture::Exited)
                .await;
        }
    })
    .await;
    let write = retired_display_write(retiring.iter().map(retiring_state));
    if exited.is_err() || write != RetiredDisplayWrite::Write {
        return;
    }
    let Some(mut guard) = deferred.guard.take() else {
        return;
    };
    tracing::info!(
        target: crate::logging::target::DISPLAY,
        "the capture that outlived its bound has exited; restoring the held NV-CONTROL MetaMode"
    );
    if let Err(error) = guard.restore().await {
        tracing::warn!(
            target: crate::logging::target::DISPLAY,
            %error,
            "failed to restore held NV-CONTROL MetaMode"
        );
    }
}

/// A restore waiting for a capture's exit; dropped before it, the display
/// is left as it is.
struct DeferredRestore {
    guard: Option<MetaModeGuard>,
    permit: Option<OwnedSemaphorePermit>,
}

impl Drop for DeferredRestore {
    fn drop(&mut self) {
        if let Some(guard) = self.guard.take() {
            abandon_restore(guard, self.permit.take());
        }
    }
}

/// Leaves the display as it is: a capture that was never seen to exit may
/// still hold it, and a restore under it is not safe.
fn abandon_restore(mut guard: MetaModeGuard, permit: Option<OwnedSemaphorePermit>) {
    tracing::error!(
        target: crate::logging::target::DISPLAY,
        "the previous capture was not seen to exit; the held NV-CONTROL MetaMode is not restored under it"
    );
    guard.abandon();
    drop(permit);
}

impl HeldDisplayResources {
    pub fn new(guard: Option<MetaModeGuard>, permit: Option<OwnedSemaphorePermit>) -> Self {
        Self {
            guard,
            permit,
            retiring: Vec::new(),
        }
    }

    /// Orders every later write to the display after `retiring` was seen
    /// to exit: a capture cancelled with a resize may still be reaped while
    /// the attachment ends at once.
    pub fn write_after(&mut self, retiring: RetiringCapture) {
        self.retiring
            .retain(|earlier| retiring_state(earlier) != RetiredCapture::Exited);
        self.retiring.push(retiring);
    }

    /// Waits until no capture leaving the display is still within its
    /// bound, and says whether the display may be written. Nothing is
    /// removed while waiting, so a cancelled wait leaves the rest ordered.
    async fn retired(&mut self) -> RetiredDisplayWrite {
        for retiring in &mut self.retiring {
            let _ = retiring
                .wait_for(|state| *state != RetiredCapture::Stopping)
                .await;
        }
        self.retiring
            .retain(|retiring| retiring_state(retiring) != RetiredCapture::Exited);
        retired_display_write(self.retiring.iter().map(retiring_state))
    }

    /// Restores the display once every capture leaving it was seen to
    /// exit. A capture that outlived its bound defers the restore (and the
    /// session's slot) to a task that waits for its exit; one whose exit
    /// will not be seen leaves the display as it is.
    pub async fn restore(&mut self) {
        match self.retired().await {
            RetiredDisplayWrite::Write => {}
            RetiredDisplayWrite::Wait | RetiredDisplayWrite::Defer => {
                if let Some(guard) = self.guard.take() {
                    tokio::spawn(restore_once_exited(
                        guard,
                        self.permit.take(),
                        std::mem::take(&mut self.retiring),
                    ));
                }
                self.permit.take();
                return;
            }
            RetiredDisplayWrite::Never => {
                self.retiring.clear();
                if let Some(guard) = self.guard.take() {
                    abandon_restore(guard, self.permit.take());
                }
                self.permit.take();
                return;
            }
        }
        if let Some(guard) = self.guard.as_mut() {
            if let Err(error) = guard.restore().await {
                tracing::warn!(
                    target: crate::logging::target::DISPLAY,
                    %error,
                    "failed to restore held NV-CONTROL MetaMode"
                );
            }
        }
        self.guard.take();
        self.permit.take();
    }

    /// Physical raster (X11 virtual screen) size from the pre-session MetaMode,
    /// if a display guard is held.  Used to size the uinput ABS range correctly.
    pub fn raster_size(&self) -> Option<(u32, u32)> {
        self.guard.as_ref()?.raster_size()
    }

    /// True when this session actually holds a display guard; the attachment
    /// also gates live resize on the negotiated display mode.
    pub fn can_reassign(&self) -> bool {
        self.guard.is_some()
    }

    pub fn resolution(&self) -> Option<crate::display::nvctrl::Resolution> {
        self.guard.as_ref().map(MetaModeGuard::resolution)
    }

    /// Puts the held display back at the guard's resolution when an earlier
    /// attachment's live resize did not finish its retarget, once any
    /// capture it left behind was seen to exit. When it cannot be put back,
    /// the guard reports the size the screen reads back at instead
    /// (`arcen_media::video::resumed_capture_size`).
    ///
    /// # Errors
    ///
    /// The Deck-facing reason when a capture left behind was not seen to
    /// exit (`arcen_media::video::RETIRING_CAPTURE_REASON`), or when the
    /// screen was not put back and its size could not be read: the
    /// attachment is refused rather than captured at a size the screen may
    /// not show.
    pub async fn settle(&mut self) -> Result<(), &'static str> {
        use arcen_media::video::{resumed_capture_size, HeldSizeSettle};
        if self.retired().await != RetiredDisplayWrite::Write {
            return Err(arcen_media::video::RETIRING_CAPTURE_REASON);
        }
        let Some(guard) = self.guard.as_mut() else {
            return Ok(());
        };
        let held = guard.resolution();
        let settle = match guard.settle().await {
            Ok(()) => return Ok(()),
            Err(error) => {
                tracing::warn!(
                    target: crate::logging::target::DISPLAY,
                    %error,
                    "failed to settle the held NV-CONTROL MetaMode; reading back what the screen shows"
                );
                let shown = match guard.read_back().await {
                    Ok(shown) => Some((shown.width, shown.height)),
                    Err(error) => {
                        tracing::warn!(
                            target: crate::logging::target::DISPLAY,
                            %error,
                            "the held NV-CONTROL MetaMode could not be read back"
                        );
                        None
                    }
                };
                HeldSizeSettle::Unsettled { shown }
            }
        };
        let (width, height) = resumed_capture_size((held.width, held.height), settle)?;
        let shown = crate::display::nvctrl::Resolution::new(width, height)
            .map_err(|_| arcen_media::video::UNSETTLED_SOURCE_REASON)?;
        guard.adopt(shown);
        Ok(())
    }

    /// Re-target the held display to a new resolution mid-session. The
    /// original pre-session restore target is preserved by the guard.
    pub async fn reassign(
        &mut self,
        resolution: crate::display::nvctrl::Resolution,
    ) -> Result<(), crate::display::nvctrl::DisplayError> {
        if self.retired().await != RetiredDisplayWrite::Write {
            return Err(crate::display::nvctrl::DisplayError::Command(
                arcen_media::video::RETIRING_CAPTURE_REASON.to_owned(),
            ));
        }
        match self.guard.as_mut() {
            Some(guard) => guard.reassign(resolution).await,
            None => Err(crate::display::nvctrl::DisplayError::Command(
                "no display guard held for this session".to_string(),
            )),
        }
    }
}

/// A reattachment: the desktop's metadata and execution, the new and the
/// previous log ids, and (for a joined console) the launcher's answer to
/// whether the returning Deck is attached.
type Reconnection = (
    SessionMetadata,
    UserExecution,
    CorrelationId,
    CorrelationId,
    Option<tokio::sync::oneshot::Receiver<super::launcher::ConsoleAttachOutcome>>,
);

enum ExistingDecision {
    Dead(Box<DesktopSession>),
    /// The existing desktop is healthy but cannot serve this connection's
    /// current topology. Torn down exactly like [`Self::Dead`], then the loop
    /// re-runs and takes the [`Self::Create`] arm.
    Replace(Box<DesktopSession>),
    /// The existing desktop is healthy but has remained disconnected longer
    /// than the configured idle lifetime. Torn down through the same cleanup
    /// path as [`Self::Dead`] and [`Self::Replace`], then retried as Create.
    IdleExpired(Box<DesktopSession>, Duration, Duration),
    Reconnect(Box<Reconnection>),
    Draining,
    /// Another user's desktop; for a joined console session, the console
    /// refusal that names it.
    Busy(Option<arcen_session::console_session::ConsoleNotice>),
    Create,
}

async fn wait_for_cleanup_completion(mut completed: watch::Receiver<bool>) {
    while !*completed.borrow() {
        if completed.changed().await.is_err() {
            break;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arbitration {
    Reconnect,
    Busy,
}

fn native_processes_healthy(launcher_alive: bool, agent_alive: bool) -> bool {
    launcher_alive && agent_alive
}

fn decide_existing(owner: &str, connected: bool, requested: &str) -> Arbitration {
    if owner == requested && !connected {
        Arbitration::Reconnect
    } else {
        Arbitration::Busy
    }
}

fn timezone_mismatch(active: Option<&IanaTimeZone>, requested: Option<&IanaTimeZone>) -> bool {
    active != requested
}

fn prepare_timezone_lease(
    identity: &super::identity::UserIdentity,
    session_log_id: &CorrelationId,
    timezone: Option<&IanaTimeZone>,
    original_timezone: Option<&str>,
) -> Result<Option<RestoreLease>, LifecycleError> {
    let Some(timezone) = timezone else {
        return Ok(None);
    };
    let owner = LeaseOwnerId::new(format!(
        "linux-desktop:{}:{}:{}",
        identity.username, identity.uid, session_log_id
    ))
    .map_err(|_| LifecycleError::TimezoneLease)?;
    let original =
        original_timezone.map_or_else(|| "TZ=<absent>".to_string(), |value| format!("TZ={value}"));
    let original = StateFingerprint::from_bytes(original.as_bytes())
        .map_err(|_| LifecycleError::TimezoneLease)?;
    let target = format!("TZ={}", timezone.as_str());
    let target = StateFingerprint::from_bytes(target.as_bytes())
        .map_err(|_| LifecycleError::TimezoneLease)?;
    let mut lease = RestoreLease::arm(RestoreResource::Timezone, owner, original, target);
    lease
        .apply(RestoreEvent::BeginApply)
        .map_err(|_| LifecycleError::TimezoneLease)?;
    Ok(Some(lease))
}

fn prepare_timezone_for_open(
    identity: &super::identity::UserIdentity,
    session_log_id: &CorrelationId,
    timezone: &mut Option<IanaTimeZone>,
    original_timezone: Option<&str>,
) -> Option<RestoreLease> {
    match prepare_timezone_lease(
        identity,
        session_log_id,
        timezone.as_ref(),
        original_timezone,
    ) {
        Ok(lease) => lease,
        Err(error) => {
            tracing::warn!(
                target: crate::logging::target::SESSION,
                sid = %session_log_id,
                %error,
                "timezone bookkeeping unavailable; opening authenticated desktop without timezone redirection"
            );
            *timezone = None;
            None
        }
    }
}

fn mark_timezone_applied(lease: &mut Option<RestoreLease>) -> Result<(), LifecycleError> {
    if let Some(lease) = lease {
        lease
            .apply(RestoreEvent::ApplySucceeded)
            .map_err(|_| LifecycleError::TimezoneLease)?;
    }
    Ok(())
}

fn complete_timezone_restore(lease: &mut Option<RestoreLease>) -> Result<(), LifecycleError> {
    if let Some(lease) = lease {
        lease
            .apply(RestoreEvent::BeginRestore)
            .and_then(|_| lease.apply(RestoreEvent::RestoreSucceeded))
            .map_err(|_| LifecycleError::TimezoneLease)?;
    }
    Ok(())
}

fn complete_timezone_restore_after_shutdown(
    lease: &mut Option<RestoreLease>,
    agent_exit_confirmed: bool,
) -> Result<(), LifecycleError> {
    if lease.is_some() && !agent_exit_confirmed {
        return Err(LifecycleError::TimezoneLease);
    }
    complete_timezone_restore(lease)
}

pub struct SessionLease {
    registry: Weak<SessionRegistry>,
    pub metadata: SessionMetadata,
    pub execution: UserExecution,
    released: bool,
}

pub struct SessionTermination {
    completion: Option<watch::Receiver<bool>>,
}

impl SessionTermination {
    pub async fn wait(self) {
        if let Some(completion) = self.completion {
            wait_for_cleanup_completion(completion).await;
        }
    }
}

impl SessionLease {
    fn new(
        registry: Weak<SessionRegistry>,
        metadata: SessionMetadata,
        execution: UserExecution,
    ) -> Self {
        Self {
            registry,
            metadata,
            execution,
            released: false,
        }
    }

    /// A lease no registry hands out, for a test of what runs under one.
    #[cfg(test)]
    pub(crate) fn unregistered(metadata: SessionMetadata, execution: UserExecution) -> Self {
        Self::new(Weak::new(), metadata, execution)
    }

    pub fn disconnect(mut self) {
        self.release();
    }

    /// Tells this joined console's launcher `command`; a no-op for a
    /// created desktop, or once the registry is gone.
    pub(crate) fn console_command(&self, command: ConsoleCommand) {
        if let Some(registry) = self.registry.upgrade() {
            registry.console_command(&self.metadata, command);
        }
    }

    /// Every change of this joined console's desk privacy, for the stream
    /// to tell its Deck (`desk_privacy_update`); `None` for a created
    /// desktop.
    pub(crate) fn console_desk_updates(&self) -> Option<super::launcher::ConsoleDeskUpdates> {
        self.registry
            .upgrade()?
            .console_desk_updates(&self.metadata)
    }

    pub async fn terminate(self) {
        self.start_terminate().wait().await;
    }

    pub fn start_terminate(mut self) -> SessionTermination {
        let completion = self.registry.upgrade().and_then(|registry| {
            registry.start_termination(self.metadata.generation, &self.metadata.username)
        });
        self.released = true;
        SessionTermination { completion }
    }

    pub fn timezone(&self) -> Option<&IanaTimeZone> {
        self.metadata.timezone.as_ref()
    }

    /// See [`SessionRegistry::mark_multi_monitor_ever_usable`].
    pub fn mark_multi_monitor_ever_usable(&self) {
        if let Some(registry) = self.registry.upgrade() {
            registry
                .mark_multi_monitor_ever_usable(self.metadata.generation, &self.metadata.username);
        }
    }

    /// See [`SessionRegistry::multi_monitor_ever_usable`].
    pub fn multi_monitor_ever_usable(&self) -> bool {
        self.registry.upgrade().is_some_and(|registry| {
            registry.multi_monitor_ever_usable(self.metadata.generation, &self.metadata.username)
        })
    }

    /// See [`SessionRegistry::seat_pen`].
    #[cfg(target_os = "linux")]
    pub fn seat_pen(&self) -> Option<Arc<crate::input::seat_pen::SeatPen>> {
        self.registry.upgrade().and_then(|registry| {
            registry.seat_pen(self.metadata.generation, &self.metadata.username)
        })
    }

    fn release(&mut self) {
        if self.released {
            return;
        }
        if let Some(registry) = self.registry.upgrade() {
            registry.disconnect(self.metadata.generation, &self.metadata.username);
        }
        self.released = true;
    }
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
impl SessionRegistry {
    /// A registry holding a joined console session (generation 1, of
    /// `artist`), its lease, and every line the Pier sends its launcher.
    pub(crate) fn joined_console_for_test() -> (
        Arc<Self>,
        SessionLease,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ) {
        let registry = Self::new(None).expect("a registry");
        let (lines, sent) = tokio::sync::mpsc::unbounded_channel();
        let identity = super::identity::UserIdentity {
            username: "artist".into(),
            uid: 1001,
            gid: 1001,
            supplementary_groups: Vec::new(),
            home: "/home/artist".into(),
            shell: "/bin/sh".into(),
        };
        let session = DesktopSession {
            launcher: SessionLauncher::joined_console_for_test(identity, lines),
            connected: true,
            disconnected_since: None,
            generation: 1,
            created_at: SystemTime::now(),
            timezone: None,
            timezone_lease: None,
            held_display: None,
            multi_monitor_plan: None,
            multi_monitor_carrier: None,
            requested_multi_monitor_plan: None,
            multi_monitor_ever_usable: MultiMonitorEverUsable::new(),
            requested_outputs: None,
            console_display: None,
            logind_session_removed: false,
            _removal_watch: None,
        };
        let lease = SessionLease::new(
            Arc::downgrade(&registry),
            session.metadata(false),
            session.execution(),
        );
        registry.inner.lock().unwrap().session = Some(session);
        (registry, lease, sent)
    }

    /// Lets a test's desktop go without its teardown: nothing of it is real.
    pub(crate) fn forget_session_for_test(&self) {
        drop(self.inner.lock().unwrap().session.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R4-02: a deferred restore whose task is dropped before it first runs
    /// (its runtime shut down) gives the restore up: the display is not
    /// written under a capture that was not seen to exit, and the
    /// session's slot is released.
    #[test]
    fn a_deferred_restore_dropped_before_it_first_runs_leaves_the_display() {
        use crate::display::nvctrl::{test_support::scripted_guard, Resolution};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let (assigned, report) = runtime.block_on(async {
            let (guard, assigned) = scripted_guard(
                "DPY-0: 3840x2160 { ViewPortIn=3840x2160, ViewPortOut=3840x2160+0+0 }",
                Resolution::new(1920, 1080).unwrap(),
            )
            .await;
            let mut held = HeldDisplayResources::new(
                Some(guard),
                Some(Arc::clone(&slots).try_acquire_owned().unwrap()),
            );
            let (report, retiring) = watch::channel(RetiredCapture::Overdue);
            held.write_after(retiring);
            // Hands the restore to a task that this runtime never runs.
            drop(held);
            (assigned, report)
        });
        drop(runtime);
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            assigned.lock().unwrap().is_empty(),
            "the display was restored under a capture not seen to exit"
        );
        assert!(Arc::clone(&slots).try_acquire_owned().is_ok());
        drop(report);
    }

    /// R4-04: an exit reported as the report closes is read as the exit,
    /// not as a report that stopped without one.
    #[test]
    fn an_exit_reported_as_the_report_closes_is_an_exit() {
        let (report, retiring) = watch::channel(RetiredCapture::Stopping);
        let state = retiring_state_of(
            // The reporter publishes the exit and closes between the reads.
            || {
                report.send_replace(RetiredCapture::Exited);
                drop(report);
                retiring.has_changed().is_err()
            },
            || *retiring.borrow(),
        );
        assert_eq!(state, RetiredCapture::Exited);

        let (report, retiring) = watch::channel(RetiredCapture::Overdue);
        drop(report);
        assert_eq!(retiring_state(&retiring), RetiredCapture::Unobserved);
        let (report, retiring) = watch::channel(RetiredCapture::Stopping);
        report.send_replace(RetiredCapture::Exited);
        drop(report);
        assert_eq!(retiring_state(&retiring), RetiredCapture::Exited);
    }

    /// R2-06: a settle that fails never leaves the capture configured from
    /// the held size: it takes the size the screen reads back at, and is
    /// refused when that cannot be read.
    #[tokio::test]
    async fn a_failed_settle_reads_back_the_screen_or_refuses() {
        use crate::display::nvctrl::{test_support::unsettled_guard, Resolution};
        let held = Resolution::new(1920, 1080).unwrap();
        let mut shown = HeldDisplayResources::new(
            Some(unsettled_guard(
                "DPY-0: 3840x2160 { ViewPortIn=1280x720, ViewPortOut=3840x2160+0+0 }",
                held,
            )),
            None,
        );
        assert_eq!(shown.settle().await, Ok(()));
        assert_eq!(
            shown.resolution(),
            Some(Resolution::new(1280, 720).unwrap())
        );

        let mut unreadable = HeldDisplayResources::new(
            Some(unsettled_guard("DPY-0: nvidia-auto-select +0+0", held)),
            None,
        );
        assert_eq!(
            unreadable.settle().await,
            Err(arcen_media::video::UNSETTLED_SOURCE_REASON)
        );

        // R3-03: one `ViewPortIn` beside a second active head does not say
        // what the screen (and a capture of it) shows.
        let mut two_heads = HeldDisplayResources::new(
            Some(unsettled_guard(
                "DPY-0: 3840x2160 @1280x720 +0+0 { ViewPortIn=1280x720, ViewPortOut=3840x2160+0+0 }, \
                 DPY-1: 1920x1080 @1920x1080 +1280+0",
                held,
            )),
            None,
        );
        assert_eq!(
            two_heads.settle().await,
            Err(arcen_media::video::UNSETTLED_SOURCE_REASON)
        );
    }

    #[test]
    fn any_change_of_another_products_clients_makes_an_earlier_offer_stale() {
        let registry = SessionRegistry::new(None).unwrap();
        registry.observe_foreign("-|-|-");
        let offered = registry.attachment_epoch();
        registry.observe_foreign("-|-|-");
        assert_eq!(registry.attachment_epoch(), offered);
        registry.observe_foreign("-|x11vnc[42] 9|-");
        let came = registry.attachment_epoch();
        assert_ne!(came, offered);
        registry.observe_foreign("-|-|-");
        assert_ne!(registry.attachment_epoch(), came);
        registry.note_attachment();
        assert!(registry.attachment_epoch() > came);
    }

    #[test]
    fn a_console_pier_lets_a_joinable_wayland_session_through_to_the_join() {
        use arcen_session::console_session::wayland_join::{CompositorProof, WaylandJoin};
        use arcen_session::console_session::ConsoleRefusal;
        // A Pier with the adapter: the console launcher's JoinWayland arm
        // joins the session, locked or not; the pre-check refuses nothing.
        let join = WaylandJoin::Join {
            session: "19662".into(),
            activate: false,
            compositor: 1350556,
        };
        assert_eq!(wayland_console_refusal(&join), None);
        let locked = WaylandJoin::HandleLock {
            session: "19662".into(),
            activate: true,
            compositor: 1350556,
        };
        assert_eq!(wayland_console_refusal(&locked), None);
        // Without the adapter, or with the session refused, it still refuses.
        let unavailable = WaylandJoin::AdapterUnavailable {
            session: "19662".into(),
            proof: CompositorProof::Verified { pid: 1350556 },
            locked: false,
        };
        assert_eq!(
            wayland_console_refusal(&unavailable),
            Some(WaylandJoin::REFUSAL_WITHOUT_ADAPTER)
        );
        assert_eq!(
            wayland_console_refusal(&WaylandJoin::Refuse {
                refusal: ConsoleRefusal::SessionUnreachable,
                proof: CompositorProof::Verified { pid: 1350556 },
            }),
            Some(ConsoleRefusal::SessionUnreachable)
        );
    }
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A joined console held for an earlier Deck's one display is never
    /// reattached for another: the new request is laid out by a fresh
    /// attachment to the same session.
    #[test]
    fn a_console_held_for_another_display_is_attached_afresh() {
        use super::super::launcher::ConsoleDisplayRequest;
        let held = AttachRequest {
            plan: None,
            console: Some(ConsoleDisplayRequest::new(Some((3024, 1964, 120)))),
        };
        let same = AttachRequest {
            plan: None,
            console: Some(ConsoleDisplayRequest::new(Some((3024, 1964, 120)))),
        };
        let other = AttachRequest {
            plan: None,
            console: Some(ConsoleDisplayRequest::new(Some((2560, 1440, 60)))),
        };
        assert_eq!(
            reattach_displays(HeldDesktop::JoinedConsole, &held, &same, true),
            ReattachDisplays::Reattach
        );
        assert_eq!(
            reattach_displays(HeldDesktop::JoinedConsole, &held, &other, true),
            ReattachDisplays::FreshAttachment
        );
        // A desktop of the Pier's own resizes its one display at every
        // attachment: only its committed plan is compared.
        let own = AttachRequest {
            plan: None,
            console: None,
        };
        assert_eq!(
            reattach_displays(HeldDesktop::OwnFixed, &own, &own, false),
            ReattachDisplays::Reattach
        );
    }

    /// A disconnected desktop's idle-lifetime policy is opt-in hygiene, not
    /// a new persistence default: absent configuration keeps the historical
    /// "persist forever for reconnect" behaviour exactly.
    ///
    /// When an operator does set a limit, only the disconnected age matters.
    /// A connected desktop is never eligible, and a desktop exactly at the
    /// configured boundary is retained until it is strictly older than the
    /// limit.
    #[test]
    fn only_over_limit_disconnected_desktops_exceed_idle_lifetime() {
        let limit = Duration::from_secs(60);

        assert!(!disconnected_idle_lifetime_expired(
            false,
            Some(Duration::from_secs(3_600)),
            None
        ));
        assert!(!disconnected_idle_lifetime_expired(
            true,
            Some(Duration::from_secs(3_600)),
            Some(limit)
        ));
        assert!(!disconnected_idle_lifetime_expired(
            false,
            Some(Duration::from_secs(59)),
            Some(limit)
        ));
        assert!(disconnected_idle_lifetime_expired(
            false,
            Some(Duration::from_secs(61)),
            Some(limit)
        ));
        assert!(!disconnected_idle_lifetime_expired(
            false,
            Some(limit),
            Some(limit)
        ));
    }

    #[test]
    fn an_externally_ended_desktop_waits_only_for_its_attached_client() {
        assert_eq!(ended_desktop(false), EndedDesktop::TearDownNow);
        assert_eq!(ended_desktop(true), EndedDesktop::TearDownAtDetach);
    }

    #[test]
    fn disconnected_owner_can_reconnect() {
        assert_eq!(
            decide_existing("artist", false, "artist"),
            Arbitration::Reconnect
        );
    }

    #[test]
    fn connected_or_different_user_is_busy() {
        assert_eq!(decide_existing("artist", true, "artist"), Arbitration::Busy);
        assert_eq!(decide_existing("artist", false, "other"), Arbitration::Busy);
    }

    #[test]
    fn multi_monitor_ever_usable_defaults_false_for_a_fresh_desktop() {
        // A brand-new desktop/plan (constructed at `Create`) always starts
        // unproven — matching both "reset on new desktop/plan" and
        // "session removal resets" (a removed desktop's replacement is
        // always a fresh `Create`, which always constructs a fresh, unproven
        // instance).
        assert!(!MultiMonitorEverUsable::new().get());
        assert!(!MultiMonitorEverUsable::default().get());
    }

    #[test]
    fn multi_monitor_ever_usable_latches_and_never_regresses() {
        let mut flag = MultiMonitorEverUsable::new();
        assert!(!flag.get());
        flag.mark();
        assert!(flag.get());
        // A later mark (e.g. a subsequent attachment also reaching usable,
        // or a late-arriving concurrent mark) must never be observable as
        // a regression back to `false` — the latch is monotonic.
        flag.mark();
        assert!(flag.get());
    }

    #[test]
    fn dead_launcher_or_agent_is_terminal_for_resume() {
        assert!(native_processes_healthy(true, true));
        assert!(!native_processes_healthy(false, true));
        assert!(!native_processes_healthy(true, false));
        assert!(!native_processes_healthy(false, false));
    }

    fn artist() -> super::super::identity::UserIdentity {
        super::super::identity::UserIdentity {
            username: "artist".into(),
            uid: 1001,
            gid: 100,
            supplementary_groups: vec![100],
            home: "/home/artist".into(),
            shell: "/bin/bash".into(),
        }
    }

    #[test]
    fn reconnect_timezone_adjudication_retains_existing_decision() {
        let oslo = IanaTimeZone::parse("Europe/Oslo").unwrap();
        let london = IanaTimeZone::parse("Europe/London").unwrap();
        assert!(!timezone_mismatch(Some(&oslo), Some(&oslo)));
        assert!(timezone_mismatch(Some(&oslo), Some(&london)));
        assert!(timezone_mismatch(Some(&oslo), None));
        assert!(timezone_mismatch(None, Some(&oslo)));
    }

    #[test]
    fn timezone_lease_is_deterministic_and_applied_only_when_marked_ready() {
        let timezone = IanaTimeZone::parse("Europe/Oslo").unwrap();
        let sid = CorrelationId::from_uuid_v4_bytes([7; 16]);
        let mut first = prepare_timezone_lease(&artist(), &sid, Some(&timezone), None).unwrap();
        let second = prepare_timezone_lease(&artist(), &sid, Some(&timezone), None).unwrap();
        assert_eq!(first, second);
        assert_eq!(
            first.as_ref().map(RestoreLease::phase),
            Some(RestorePhase::Applying)
        );
        mark_timezone_applied(&mut first).unwrap();
        assert_eq!(
            first.as_ref().map(RestoreLease::phase),
            Some(RestorePhase::Applied)
        );
    }

    #[test]
    fn overlong_owner_fails_open_and_disables_timezone_before_launcher_open() {
        let mut identity = artist();
        identity.username = "a".repeat(256);
        let timezone = IanaTimeZone::parse("Europe/Oslo").unwrap();
        let sid = CorrelationId::from_uuid_v4_bytes([8; 16]);
        let mut timezone = Some(timezone);

        let lease = prepare_timezone_for_open(&identity, &sid, &mut timezone, None);

        assert!(lease.is_none());
        assert!(timezone.is_none());
    }

    #[test]
    fn shutdown_and_dead_cleanup_complete_timezone_restore_lease() {
        let timezone = IanaTimeZone::parse("Europe/Oslo").unwrap();
        let sid = CorrelationId::from_uuid_v4_bytes([9; 16]);
        let mut lease =
            prepare_timezone_lease(&artist(), &sid, Some(&timezone), Some("UTC")).unwrap();
        mark_timezone_applied(&mut lease).unwrap();
        complete_timezone_restore_after_shutdown(&mut lease, true).unwrap();
        assert_eq!(
            lease.as_ref().map(RestoreLease::phase),
            Some(RestorePhase::Restored)
        );
    }

    #[test]
    fn timezone_lease_waits_for_agent_exit_evidence() {
        let timezone = IanaTimeZone::parse("Europe/Oslo").unwrap();
        let sid = CorrelationId::from_uuid_v4_bytes([10; 16]);
        let mut lease =
            prepare_timezone_lease(&artist(), &sid, Some(&timezone), Some("UTC")).unwrap();
        mark_timezone_applied(&mut lease).unwrap();

        assert!(complete_timezone_restore_after_shutdown(&mut lease, false).is_err());
        assert_eq!(
            lease.as_ref().map(RestoreLease::phase),
            Some(RestorePhase::Applied)
        );
        complete_timezone_restore_after_shutdown(&mut lease, true).unwrap();
        assert_eq!(
            lease.as_ref().map(RestoreLease::phase),
            Some(RestorePhase::Restored)
        );
    }

    #[tokio::test]
    async fn cancelled_terminator_cannot_orphan_registry_owned_cleanup() {
        let registry = SessionRegistry::new(None).unwrap();
        registry.inner.lock().unwrap().draining = true;
        let cleaned = Arc::new(AtomicBool::new(false));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        let terminator_registry = Arc::clone(&registry);
        let terminator_cleaned = Arc::clone(&cleaned);
        let terminator = tokio::spawn(async move {
            let completion = terminator_registry.spawn_cleanup(async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
                terminator_cleaned.store(true, Ordering::Release);
            });
            wait_for_cleanup_completion(completion).await;
        });
        started_rx.await.unwrap();
        terminator.abort();
        let _ = terminator.await;

        let shutdown_registry = Arc::clone(&registry);
        let mut shutdown = tokio::spawn(async move {
            shutdown_registry.shutdown().await;
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut shutdown)
                .await
                .is_err(),
            "shutdown must join the still-running cleanup"
        );
        let _ = release_tx.send(());
        tokio::time::timeout(std::time::Duration::from_secs(1), shutdown)
            .await
            .expect("shutdown joins cleanup")
            .unwrap();
        assert!(cleaned.load(Ordering::Acquire));
        assert!(registry.cleanup.lock().unwrap().is_none());
        assert!(!registry.inner.lock().unwrap().draining);
    }
}
