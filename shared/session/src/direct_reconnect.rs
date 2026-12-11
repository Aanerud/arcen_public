// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Pure direct-transport reconnect lifecycle and single-slot replay contract.

use std::error::Error;
use std::fmt::{Debug, Display, Formatter};
use subtle::ConstantTimeEq;

/// Maximum supported reconnect window.
pub const MAX_RECONNECT_WINDOW_SECONDS: u32 = 7_200;
/// Default reconnect window.
///
/// The window exists so a client that loses its network for a moment can pick
/// the same session back up without signing in again. It is not a reservation:
/// a host holds its display authority for the whole window, so until it expires
/// nobody else can start a session, and they are told to "retry after it
/// disconnects" with no indication of how long that is.
///
/// It used to be 20 minutes, which is far longer than any recovery it enables
/// and long enough that a machine several people share reads as broken after
/// one of them closes a laptop lid. Three minutes still covers a Wi-Fi
/// handover, a VPN reconnect or a suspended laptop, and bounds how long a host
/// can be unavailable to everyone else. Administrators who genuinely want the
/// old behaviour can set `auth.reconnect_window_secs` back up to 7200.
pub const DEFAULT_RECONNECT_WINDOW_SECONDS: u32 = 180;

/// Exact monotonic millisecond timestamp supplied by the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MonotonicMillis(u128);

impl MonotonicMillis {
    /// Wraps a host monotonic timestamp measured in milliseconds.
    #[must_use]
    pub const fn new(value: u128) -> Self {
        Self(value)
    }

    /// Returns the exact millisecond value.
    #[must_use]
    pub const fn get(self) -> u128 {
        self.0
    }

    const fn add_seconds(self, seconds: u32) -> Self {
        Self(self.0.saturating_add((seconds as u128) * 1_000))
    }
}

/// Validated reconnect policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectPolicy {
    window_secs: u32,
}

impl ReconnectPolicy {
    /// Creates a policy in the inclusive range `0..=7200`.
    ///
    /// # Errors
    ///
    /// Returns an error when the reconnect window exceeds two hours.
    pub const fn new(window_secs: u32) -> Result<Self, ReconnectPolicyError> {
        if window_secs > MAX_RECONNECT_WINDOW_SECONDS {
            return Err(ReconnectPolicyError);
        }
        Ok(Self { window_secs })
    }

    /// Returns the reconnect window in seconds.
    #[must_use]
    pub const fn window_secs(self) -> u32 {
        self.window_secs
    }

    /// Returns whether reconnect is disabled.
    #[must_use]
    pub const fn is_disabled(self) -> bool {
        self.window_secs == 0
    }
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            window_secs: DEFAULT_RECONNECT_WINDOW_SECONDS,
        }
    }
}

/// Reconnect policy validation failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectPolicyError;

impl Display for ReconnectPolicyError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("reconnect window exceeds 7200 seconds")
    }
}

impl Error for ReconnectPolicyError {}

/// Fresh credential authentication decision while a direct reconnect slot exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreshAuthenticatedReconnectDecision {
    /// No detached session occupies the host; start an ordinary new session.
    StartNewSession,
    /// The same native OS principal authenticated again; drain the detached
    /// owner now instead of reserving the display until the resume deadline.
    TakeOverDetached,
    /// A different native OS principal authenticated while the detached owner
    /// still has a resume window. Keep the reservation for the original owner.
    RefuseDifferentPrincipal,
}

/// Shared policy for a fresh credential authentication that encounters a
/// detached direct-session owner. True resume-token authentication continues to
/// use [`DirectReconnect`] and [`DirectResumeSlot`]; this rule is only for a
/// newly authenticated connection without a resume token.
#[must_use]
pub fn decide_fresh_authenticated_reconnect<Principal: Eq>(
    detached_owner: Option<&Principal>,
    authenticated: &Principal,
) -> FreshAuthenticatedReconnectDecision {
    match detached_owner {
        None => FreshAuthenticatedReconnectDecision::StartNewSession,
        Some(owner) if owner == authenticated => {
            FreshAuthenticatedReconnectDecision::TakeOverDetached
        }
        Some(_) => FreshAuthenticatedReconnectDecision::RefuseDifferentPrincipal,
    }
}

/// What a Pier's `auth_request` does with its configured sign-in disclaimer.
///
/// A held session is resumed with a grant bound to the disclaimer its Deck
/// acknowledged when it signed in, and a returning Deck refuses a resume
/// challenge that carries a disclaimer. While a Deck can still resume the
/// held session, the request therefore carries it only as
/// `sign_in_disclaimer`, which a resuming Deck ignores and a signing-in
/// Deck shows and acknowledges (#625). A sign-in that did not acknowledge
/// it (a Deck too old to read the field) is refused; one that did is
/// checked against the current disclaimer like any other.
///
/// Which field carries the disclaimer still tells a client that has not
/// signed in that some resumable session exists (not whose): older Decks
/// read only `disclaimer`, so it cannot be sent there during a hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeDisclaimer {
    /// No disclaimer is configured.
    NotConfigured,
    /// The request carries the current disclaimer; a sign-in acknowledges it.
    Shown,
    /// A Deck may resume the held session: the request carries the
    /// disclaimer for a sign-in only, and a sign-in continues only if it
    /// acknowledged it.
    WithheldForResume,
}

impl HandshakeDisclaimer {
    /// Whether the `auth_request` carries the configured disclaimer.
    #[must_use]
    pub const fn carries_disclaimer(self) -> bool {
        matches!(self, Self::Shown)
    }

    /// Whether the `auth_request` carries the configured disclaimer as
    /// `sign_in_disclaimer`, for a sign-in only.
    #[must_use]
    pub const fn carries_sign_in_disclaimer(self) -> bool {
        matches!(self, Self::WithheldForResume)
    }

    /// Whether a credential sign-in (not a resume) may continue on this
    /// connection, given whether its response `acknowledged` a disclaimer.
    /// After the disclaimer was sent for a sign-in only, a sign-in that
    /// acknowledged none never saw it; the acknowledgement itself is then
    /// checked against the current disclaimer as for any sign-in.
    #[must_use]
    pub const fn admits_fresh_sign_in(self, acknowledged: bool) -> bool {
        acknowledged || !matches!(self, Self::WithheldForResume)
    }
}

/// Decides what this connection's `auth_request` does with the disclaimer.
///
/// `resume_available` is whether a Deck can still resume the held session
/// with a grant it holds; a Pier that cannot tell answers `false`, which
/// shows the disclaimer (a returning Deck then refuses it, and no sign-in
/// skips it).
#[must_use]
pub const fn handshake_disclaimer(configured: bool, resume_available: bool) -> HandshakeDisclaimer {
    match (configured, resume_available) {
        (false, _) => HandshakeDisclaimer::NotConfigured,
        (true, false) => HandshakeDisclaimer::Shown,
        (true, true) => HandshakeDisclaimer::WithheldForResume,
    }
}

/// The refusal a Pier sends a credential sign-in that did not acknowledge
/// the disclaimer sent for a sign-in only, on a connection that withheld it
/// for a resume: a Deck too old to read `sign_in_disclaimer`
/// ([`HandshakeDisclaimer::admits_fresh_sign_in`]).
pub const FRESH_SIGN_IN_WITHOUT_DISCLAIMER_REFUSAL: &str =
    "active session requires resume authentication";

/// Direct-session reconnect phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconnectState {
    /// Reconnect is disabled while the current transport remains attached.
    Disabled,
    /// Session has an authenticated attached transport.
    Attached,
    /// Transport is absent while the deadline timer remains authoritative.
    Detached {
        /// Exact monotonic deadline in milliseconds.
        deadline: MonotonicMillis,
        /// Generation identifying the authoritative timer.
        timer_generation: u64,
    },
    /// A replacement transport is authenticating before the same deadline.
    Resuming {
        /// Exact monotonic deadline in milliseconds.
        deadline: MonotonicMillis,
        /// Generation identifying the authoritative timer.
        timer_generation: u64,
    },
    /// Terminal cleanup is in progress.
    Draining,
    /// Cleanup completed.
    Closed,
}

/// Event applied to the pure reconnect model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconnectEvent {
    /// Attached transport was lost unexpectedly.
    UnexpectedLoss,
    /// User or peer explicitly disconnected.
    ExplicitDisconnect,
    /// A replacement transport began resume authentication.
    BeginResume,
    /// Resume authentication and slot rotation succeeded.
    ResumeAccepted,
    /// Resume authentication failed.
    ResumeFailed,
    /// A previously armed timer fired.
    DeadlineReached {
        /// Timer generation carried by the callback.
        timer_generation: u64,
    },
    /// Native desktop/session ended.
    NativeSessionEnded,
    /// Owning host process or worker crashed.
    OwnerCrashed,
    /// All drain actions completed.
    DrainComplete,
}

/// Bounded timer directive emitted by one transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReconnectTimerAction {
    /// No timer work.
    #[default]
    None,
    /// Arm one exact monotonic deadline.
    Arm {
        /// Deadline in monotonic milliseconds.
        deadline: MonotonicMillis,
        /// New timer generation.
        timer_generation: u64,
    },
    /// Cancel the current timer.
    Cancel {
        /// Timer generation to cancel.
        timer_generation: u64,
    },
}

/// Bounded pure side-effect directives for a reconnect transition.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReconnectActions {
    /// Keep existing restore leases active through detachment.
    pub hold_restore_leases: bool,
    /// Execute existing restore leases during terminal drain.
    pub restore_leases: bool,
    /// Stop media production/transmission.
    pub stop_media: bool,
    /// Start media after accepted resume.
    pub start_media: bool,
    /// Clear all input ownership and pressed state.
    pub reset_input: bool,
    /// Rotate and issue the next direct-resume grant.
    pub rotate_grant: bool,
    /// Revoke the current direct-resume slot.
    pub revoke_grant: bool,
    /// Close the current or attempted transport.
    pub close_transport: bool,
    /// Arm or cancel the one authoritative deadline timer.
    pub timer: ReconnectTimerAction,
}

/// Pure direct reconnect state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectReconnect {
    policy: ReconnectPolicy,
    state: ReconnectState,
    next_timer_generation: u64,
}

impl DirectReconnect {
    /// Creates an attached model, or a disabled model for a zero window.
    #[must_use]
    pub const fn new(policy: ReconnectPolicy) -> Self {
        Self {
            policy,
            state: if policy.is_disabled() {
                ReconnectState::Disabled
            } else {
                ReconnectState::Attached
            },
            next_timer_generation: 1,
        }
    }

    /// Returns current phase.
    #[must_use]
    pub const fn state(self) -> ReconnectState {
        self.state
    }

    /// Applies one event at an injected exact monotonic millisecond.
    ///
    /// Repeated, stale, early, or inapplicable events are explicit no-ops.
    #[must_use]
    pub fn apply(&mut self, event: ReconnectEvent, now: MonotonicMillis) -> ReconnectActions {
        match (self.state, event) {
            (ReconnectState::Attached, ReconnectEvent::UnexpectedLoss) => self.detach(now),
            (ReconnectState::Disabled, ReconnectEvent::UnexpectedLoss) => self.begin_drain(None),
            (
                ReconnectState::Attached
                | ReconnectState::Disabled
                | ReconnectState::Detached { .. }
                | ReconnectState::Resuming { .. },
                ReconnectEvent::ExplicitDisconnect
                | ReconnectEvent::NativeSessionEnded
                | ReconnectEvent::OwnerCrashed,
            ) => self.begin_drain(self.active_timer_generation()),
            (
                ReconnectState::Detached {
                    deadline,
                    timer_generation,
                },
                ReconnectEvent::BeginResume,
            ) if now < deadline => {
                self.state = ReconnectState::Resuming {
                    deadline,
                    timer_generation,
                };
                ReconnectActions::default()
            }
            (
                ReconnectState::Detached {
                    deadline,
                    timer_generation,
                }
                | ReconnectState::Resuming {
                    deadline,
                    timer_generation,
                },
                ReconnectEvent::BeginResume
                | ReconnectEvent::ResumeAccepted
                | ReconnectEvent::ResumeFailed,
            ) if now >= deadline => self.begin_drain(Some(timer_generation)),
            (
                ReconnectState::Resuming {
                    timer_generation, ..
                },
                ReconnectEvent::ResumeAccepted,
            ) => {
                self.state = ReconnectState::Attached;
                ReconnectActions {
                    start_media: true,
                    reset_input: true,
                    rotate_grant: true,
                    timer: ReconnectTimerAction::Cancel { timer_generation },
                    ..ReconnectActions::default()
                }
            }
            (
                ReconnectState::Resuming {
                    deadline,
                    timer_generation,
                },
                ReconnectEvent::ResumeFailed,
            ) => {
                self.state = ReconnectState::Detached {
                    deadline,
                    timer_generation,
                };
                ReconnectActions {
                    reset_input: true,
                    close_transport: true,
                    ..ReconnectActions::default()
                }
            }
            (
                ReconnectState::Detached {
                    deadline,
                    timer_generation: active,
                }
                | ReconnectState::Resuming {
                    deadline,
                    timer_generation: active,
                },
                ReconnectEvent::DeadlineReached { timer_generation },
            ) if timer_generation == active && now >= deadline => self.begin_drain(Some(active)),
            (ReconnectState::Draining, ReconnectEvent::DrainComplete) => {
                self.state = ReconnectState::Closed;
                ReconnectActions::default()
            }
            _ => ReconnectActions::default(),
        }
    }

    fn detach(&mut self, now: MonotonicMillis) -> ReconnectActions {
        let timer_generation = self.next_timer_generation;
        self.next_timer_generation = self.next_timer_generation.saturating_add(1);
        let deadline = now.add_seconds(self.policy.window_secs());
        self.state = ReconnectState::Detached {
            deadline,
            timer_generation,
        };
        ReconnectActions {
            hold_restore_leases: true,
            stop_media: true,
            reset_input: true,
            close_transport: true,
            timer: ReconnectTimerAction::Arm {
                deadline,
                timer_generation,
            },
            ..ReconnectActions::default()
        }
    }

    fn begin_drain(&mut self, timer_generation: Option<u64>) -> ReconnectActions {
        self.state = ReconnectState::Draining;
        ReconnectActions {
            restore_leases: true,
            stop_media: true,
            reset_input: true,
            revoke_grant: true,
            close_transport: true,
            timer: timer_generation.map_or(ReconnectTimerAction::None, |timer_generation| {
                ReconnectTimerAction::Cancel { timer_generation }
            }),
            ..ReconnectActions::default()
        }
    }

    const fn active_timer_generation(self) -> Option<u64> {
        match self.state {
            ReconnectState::Detached {
                timer_generation, ..
            }
            | ReconnectState::Resuming {
                timer_generation, ..
            } => Some(timer_generation),
            ReconnectState::Disabled
            | ReconnectState::Attached
            | ReconnectState::Draining
            | ReconnectState::Closed => None,
        }
    }
}

/// Current direct-resume grant slot protected by a host synchronization primitive.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DirectResumeSlot {
    generation: u64,
    nonce: [u8; 32],
    active: bool,
}

impl Debug for DirectResumeSlot {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DirectResumeSlot")
            .field("generation", &self.generation)
            .field("nonce", &"<redacted>")
            .field("active", &self.active)
            .finish()
    }
}

impl DirectResumeSlot {
    /// Creates an active current slot.
    #[must_use]
    pub const fn new(generation: u64, nonce: [u8; 32]) -> Self {
        Self {
            generation,
            nonce,
            active: true,
        }
    }

    /// Returns the current generation and nonce when active.
    #[must_use]
    pub const fn current(self) -> Option<(u64, [u8; 32])> {
        if self.active {
            Some((self.generation, self.nonce))
        } else {
            None
        }
    }

    /// Atomically compares and rotates when called under host synchronization.
    ///
    /// Only the exact current generation and nonce can win. Every stale,
    /// duplicated, or revoked attempt reports [`DirectResumeSlotResult::Replayed`].
    pub fn compare_and_rotate(
        &mut self,
        expected_generation: u64,
        expected_nonce: &[u8; 32],
        next_nonce: [u8; 32],
    ) -> DirectResumeSlotResult {
        if !self.active
            || self.generation != expected_generation
            || !bool::from(self.nonce.ct_eq(expected_nonce))
        {
            return DirectResumeSlotResult::Replayed;
        }
        let Some(next_generation) = self.generation.checked_add(1) else {
            self.active = false;
            return DirectResumeSlotResult::GenerationExhausted;
        };
        self.generation = next_generation;
        self.nonce = next_nonce;
        DirectResumeSlotResult::Rotated {
            generation: next_generation,
            nonce: next_nonce,
        }
    }

    /// Revokes the current slot. Repeated revocation is a no-op.
    pub fn revoke(&mut self) {
        self.active = false;
        self.nonce.fill(0);
    }
}

/// Compare-and-rotate result.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DirectResumeSlotResult {
    /// The exact current slot won and was replaced.
    Rotated {
        /// New generation.
        generation: u64,
        /// New random nonce.
        nonce: [u8; 32],
    },
    /// Attempt was stale, duplicated, mismatched, or revoked.
    Replayed,
    /// The generation counter could not safely advance and the slot was revoked.
    GenerationExhausted,
}

impl Debug for DirectResumeSlotResult {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rotated { generation, .. } => formatter
                .debug_struct("Rotated")
                .field("generation", generation)
                .field("nonce", &"<redacted>")
                .finish(),
            Self::Replayed => formatter.write_str("Replayed"),
            Self::GenerationExhausted => formatter.write_str("GenerationExhausted"),
        }
    }
}

/// Whether a desktop session is attached to a Deck or detached and waiting
/// for one to resume it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAttachment {
    /// A Deck is attached.
    Attached,
    /// No Deck is attached; the session waits within its reconnect window.
    Detached,
}

/// What a fresh sign-in that passed full authentication may do to the
/// desktop session that holds a capacity-one host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreshSignIn {
    /// The session's own user, the session detached: take it over now.
    /// The newcomer reattaches to the same desktop; the old Deck's resume
    /// grant is invalidated.
    TakeOverDetached,
    /// The session's own user, a Deck attached: the attached Deck keeps the
    /// session unless its peer is proven silent.
    ProveIncumbentSilent,
    /// Another user: refused; the session is untouched.
    Refuse,
}

/// An account as the operating system resolved it after authentication:
/// its canonical name and numeric id (a Linux `pw_name` and uid), never a
/// name as the Deck typed it, which may be an alias (`Alice`,
/// `alice@corp.example`, `CORP\alice`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountPrincipal<'a> {
    /// Canonical account name.
    pub name: &'a str,
    /// Numeric account id.
    pub id: u64,
}

/// Decides what a fresh, fully authenticated sign-in as `signed_in` does to
/// a session owned by `owner` in state `attachment`. Only the same account
/// — canonical name and numeric id both equal — may ever affect the
/// session; an attached session is never taken over by a sign-in alone.
#[must_use]
pub fn fresh_sign_in(
    owner: AccountPrincipal<'_>,
    signed_in: AccountPrincipal<'_>,
    attachment: SessionAttachment,
) -> FreshSignIn {
    if owner.name.is_empty() || owner != signed_in {
        return FreshSignIn::Refuse;
    }
    match attachment {
        SessionAttachment::Detached => FreshSignIn::TakeOverDetached,
        SessionAttachment::Attached => FreshSignIn::ProveIncumbentSilent,
    }
}

/// Why a Pier let go of a desktop it held for its Deck's resume without the
/// Deck resuming it: the `reason_class` of `RESUME_HOLD_ENDED`, the same on
/// every Pier that holds one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeHoldEnd {
    /// The resume window ran out.
    WindowExpired,
    /// A Deck asked to resume and was refused (its grant expired meanwhile,
    /// the desktop's identity or topology changed, or the console could not
    /// be attached again).
    ResumeRefused,
    /// The desktop session itself ended.
    NativeSessionEnded,
    /// The same user reattached, and the desktop was handed to that Deck.
    SameUserReattached,
    /// A fresh sign-in of the same user took the desktop over.
    FreshSignIn,
    /// The Pier is stopping.
    PierStopping,
    /// The process holding the desktop failed.
    OwnerFailed,
    /// A joined console became someone else's again (ADR 0025 §4).
    Console(crate::console_session::detached_hold::HoldEnd),
}

impl ResumeHoldEnd {
    /// The reason class logged.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::WindowExpired => "resume_window_expired",
            Self::ResumeRefused => "resume_refused",
            Self::NativeSessionEnded => "native_session_ended",
            Self::SameUserReattached => "same_user_reattached",
            Self::FreshSignIn => "fresh_sign_in",
            Self::PierStopping => "pier_stopping",
            Self::OwnerFailed => "owner_failed",
            Self::Console(end) => end.token(),
        }
    }

    /// The fields of `RESUME_HOLD_ENDED` for a hold that lasted `held`.
    #[must_use]
    pub fn fields(self, held: std::time::Duration) -> Option<arcen_telemetry::StructuredFields> {
        arcen_telemetry::lifecycle_fields::resume_hold_ended(
            self.token(),
            u64::try_from(held.as_millis()).unwrap_or(u64::MAX),
        )
    }
}

/// How an attachment that negotiated resume ended when it is not held for
/// the Deck's resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalAttachmentEnd {
    /// The Deck closed the connection (an explicit disconnect: the user
    /// quit the Deck).
    ClientClosed,
    /// The host's capture or encode could not continue (a failed capture
    /// replacement, a resize that could not be served): nothing the user
    /// chose, and no evidence the desktop itself is gone.
    HostMediaFailure,
    /// The Pier is stopping; its desktops end with it.
    PierStopping,
    /// Anything else: a protocol violation, a resume authority failure,
    /// lost input, another product taking a console, a lost transport the
    /// Pier could not hold for the resume.
    Other,
}

/// What becomes of a desktop the Pier created for the account when such an
/// attachment, or the hold for its resume, ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreatedDesktopAfterEnd {
    /// The desktop ends with the attachment.
    End,
    /// The desktop is kept, locked and disconnected, for the account's next
    /// sign-in (ADR 0025 §4: a Deck's departure locks the session and never
    /// ends it).
    KeepForSignIn,
}

/// The fate of a created desktop after a terminal attachment end.
///
/// A Deck's departure never ends the desktop, however it left: opting into
/// resume only adds a hold for the same Deck, so a Deck that did and then
/// quits leaves the desktop exactly as one that did not (#594). Only the Pier
/// stopping ends it.
#[must_use]
pub const fn created_desktop_after_end(end: TerminalAttachmentEnd) -> CreatedDesktopAfterEnd {
    match end {
        TerminalAttachmentEnd::PierStopping => CreatedDesktopAfterEnd::End,
        TerminalAttachmentEnd::ClientClosed
        | TerminalAttachmentEnd::HostMediaFailure
        | TerminalAttachmentEnd::Other => CreatedDesktopAfterEnd::KeepForSignIn,
    }
}

/// The fate of a created desktop whose hold for its Deck's resume ended
/// without a resume.
///
/// The hold only ever adds time for the same Deck to come back: when it ends
/// (the window ran out, the resume was refused, a fresh sign-in or another
/// Deck of the account took over) the desktop stays, locked, for the next
/// sign-in, as it would have without the hold (#594). It ends only when its
/// session already has, or the Pier stops.
#[must_use]
pub const fn created_desktop_after_hold(end: ResumeHoldEnd) -> CreatedDesktopAfterEnd {
    match end {
        ResumeHoldEnd::NativeSessionEnded | ResumeHoldEnd::PierStopping => {
            CreatedDesktopAfterEnd::End
        }
        ResumeHoldEnd::WindowExpired
        | ResumeHoldEnd::ResumeRefused
        | ResumeHoldEnd::SameUserReattached
        | ResumeHoldEnd::FreshSignIn
        | ResumeHoldEnd::OwnerFailed
        | ResumeHoldEnd::Console(_) => CreatedDesktopAfterEnd::KeepForSignIn,
    }
}

/// How a resumable attachment over a created desktop finally let go of it:
/// its last attachment ended without a hold, or the hold for its resume
/// ended without one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreatedDesktopDeparture {
    /// The last attachment ended and was not held.
    Attachment(TerminalAttachmentEnd),
    /// The hold for the Deck's resume ended unresumed.
    Hold(ResumeHoldEnd),
}

/// The fate of a created desktop when its resumable attachment lets go of
/// it: the one decision a Pier acts on.
///
/// `committed_plan_unservable` is the host's proof that the display plan the
/// desktop committed to cannot be served (on Linux, a freshly committed Xorg
/// multi-monitor plan whose only attachments never became usable); such a
/// desktop ends however the attachment left, a hold included, because every
/// later sign-in would rejoin the same plan and fail the same way. Otherwise
/// the departure decides ([`created_desktop_after_end`],
/// [`created_desktop_after_hold`]).
#[must_use]
pub const fn created_desktop_after(
    departure: CreatedDesktopDeparture,
    committed_plan_unservable: bool,
) -> CreatedDesktopAfterEnd {
    if committed_plan_unservable {
        return CreatedDesktopAfterEnd::End;
    }
    match departure {
        CreatedDesktopDeparture::Attachment(end) => created_desktop_after_end(end),
        CreatedDesktopDeparture::Hold(end) => created_desktop_after_hold(end),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: MonotonicMillis = MonotonicMillis::new(10_000);

    #[test]
    fn policy_is_bounded_and_defaults_to_twenty_minutes() {
        assert_eq!(ReconnectPolicy::default().window_secs(), 180);
        assert_eq!(ReconnectPolicy::new(0).expect("zero").window_secs(), 0);
        assert_eq!(
            ReconnectPolicy::new(MAX_RECONNECT_WINDOW_SECONDS)
                .expect("boundary")
                .window_secs(),
            MAX_RECONNECT_WINDOW_SECONDS
        );
        assert_eq!(
            ReconnectPolicy::new(MAX_RECONNECT_WINDOW_SECONDS + 1),
            Err(ReconnectPolicyError)
        );
    }

    #[test]
    fn unexpected_loss_holds_leases_stops_media_and_arms_exact_deadline() {
        let mut model = DirectReconnect::new(ReconnectPolicy::new(20).expect("policy"));
        let actions = model.apply(ReconnectEvent::UnexpectedLoss, T0);
        let deadline = MonotonicMillis::new(30_000);
        assert_eq!(
            model.state(),
            ReconnectState::Detached {
                deadline,
                timer_generation: 1
            }
        );
        assert!(actions.hold_restore_leases);
        assert!(actions.stop_media);
        assert!(actions.reset_input);
        assert!(!actions.rotate_grant);
        assert_eq!(
            actions.timer,
            ReconnectTimerAction::Arm {
                deadline,
                timer_generation: 1
            }
        );
    }

    #[test]
    fn exact_deadline_drains_but_one_millisecond_before_can_resume() {
        let mut before = DirectReconnect::new(ReconnectPolicy::new(1).expect("policy"));
        let _ = before.apply(ReconnectEvent::UnexpectedLoss, T0);
        assert_eq!(
            before.apply(ReconnectEvent::BeginResume, MonotonicMillis::new(10_999)),
            ReconnectActions::default()
        );
        assert!(matches!(before.state(), ReconnectState::Resuming { .. }));

        let mut boundary = DirectReconnect::new(ReconnectPolicy::new(1).expect("policy"));
        let _ = boundary.apply(ReconnectEvent::UnexpectedLoss, T0);
        let actions = boundary.apply(ReconnectEvent::BeginResume, MonotonicMillis::new(11_000));
        assert_eq!(boundary.state(), ReconnectState::Draining);
        assert!(actions.restore_leases);
        assert!(actions.revoke_grant);
        assert!(!actions.rotate_grant);
    }

    #[test]
    fn stale_and_early_timers_are_noops() {
        let mut model = DirectReconnect::new(ReconnectPolicy::new(1).expect("policy"));
        let _ = model.apply(ReconnectEvent::UnexpectedLoss, T0);
        assert_eq!(
            model.apply(
                ReconnectEvent::DeadlineReached {
                    timer_generation: 9
                },
                MonotonicMillis::new(20_000)
            ),
            ReconnectActions::default()
        );
        assert_eq!(
            model.apply(
                ReconnectEvent::DeadlineReached {
                    timer_generation: 1
                },
                MonotonicMillis::new(10_999)
            ),
            ReconnectActions::default()
        );
        assert!(matches!(model.state(), ReconnectState::Detached { .. }));
    }

    #[test]
    fn failed_resume_returns_detached_and_keeps_authoritative_timer() {
        let mut model = DirectReconnect::new(ReconnectPolicy::new(5).expect("policy"));
        let _ = model.apply(ReconnectEvent::UnexpectedLoss, T0);
        let _ = model.apply(ReconnectEvent::BeginResume, MonotonicMillis::new(11_000));
        let actions = model.apply(ReconnectEvent::ResumeFailed, MonotonicMillis::new(12_000));
        assert!(actions.close_transport);
        assert_eq!(actions.timer, ReconnectTimerAction::None);
        assert_eq!(
            model.state(),
            ReconnectState::Detached {
                deadline: MonotonicMillis::new(15_000),
                timer_generation: 1
            }
        );
    }

    #[test]
    fn accepted_resume_restarts_media_resets_input_and_rotates() {
        let mut model = DirectReconnect::new(ReconnectPolicy::new(5).expect("policy"));
        let _ = model.apply(ReconnectEvent::UnexpectedLoss, T0);
        let _ = model.apply(ReconnectEvent::BeginResume, MonotonicMillis::new(11_000));
        let actions = model.apply(ReconnectEvent::ResumeAccepted, MonotonicMillis::new(12_000));
        assert_eq!(model.state(), ReconnectState::Attached);
        assert!(actions.start_media);
        assert!(actions.reset_input);
        assert!(actions.rotate_grant);
        assert_eq!(
            actions.timer,
            ReconnectTimerAction::Cancel {
                timer_generation: 1
            }
        );
    }

    #[test]
    fn zero_window_immediately_drains_and_never_rotates() {
        let mut model = DirectReconnect::new(ReconnectPolicy::new(0).expect("policy"));
        assert_eq!(model.state(), ReconnectState::Disabled);
        let actions = model.apply(ReconnectEvent::UnexpectedLoss, T0);
        assert_eq!(model.state(), ReconnectState::Draining);
        assert!(actions.restore_leases);
        assert!(actions.revoke_grant);
        assert!(!actions.rotate_grant);
        assert_eq!(actions.timer, ReconnectTimerAction::None);
    }

    #[test]
    fn repeated_terminal_events_and_drain_completion_are_idempotent() {
        let mut model = DirectReconnect::new(ReconnectPolicy::default());
        let first = model.apply(ReconnectEvent::ExplicitDisconnect, T0);
        assert!(first.restore_leases);
        assert_eq!(
            model.apply(ReconnectEvent::ExplicitDisconnect, T0),
            ReconnectActions::default()
        );
        assert_eq!(
            model.apply(ReconnectEvent::DrainComplete, T0),
            ReconnectActions::default()
        );
        assert_eq!(model.state(), ReconnectState::Closed);
        assert_eq!(
            model.apply(ReconnectEvent::DrainComplete, T0),
            ReconnectActions::default()
        );
    }

    #[test]
    fn every_terminal_cause_enters_the_same_idempotent_drain() {
        for event in [
            ReconnectEvent::ExplicitDisconnect,
            ReconnectEvent::NativeSessionEnded,
            ReconnectEvent::OwnerCrashed,
        ] {
            let mut model = DirectReconnect::new(ReconnectPolicy::default());
            let actions = model.apply(event, T0);
            assert_eq!(model.state(), ReconnectState::Draining);
            assert!(actions.restore_leases);
            assert!(actions.stop_media);
            assert!(actions.reset_input);
            assert!(actions.revoke_grant);
            assert!(actions.close_transport);
        }
    }

    #[test]
    fn policy_cutoff_drains_detached_or_resuming_state_and_cancels_exact_timer() {
        for begin_resume in [false, true] {
            let mut model = DirectReconnect::new(ReconnectPolicy::new(60).unwrap());
            let detached = model.apply(ReconnectEvent::UnexpectedLoss, T0);
            let ReconnectTimerAction::Arm {
                timer_generation, ..
            } = detached.timer
            else {
                panic!("detach must arm one timer");
            };
            if begin_resume {
                let _ = model.apply(
                    ReconnectEvent::BeginResume,
                    MonotonicMillis::new(T0.get() + 1),
                );
                assert!(matches!(model.state(), ReconnectState::Resuming { .. }));
            } else {
                assert!(matches!(model.state(), ReconnectState::Detached { .. }));
            }

            let cutoff = model.apply(
                ReconnectEvent::ExplicitDisconnect,
                MonotonicMillis::new(T0.get() + 2),
            );
            assert_eq!(model.state(), ReconnectState::Draining);
            assert!(cutoff.restore_leases);
            assert!(cutoff.revoke_grant);
            assert_eq!(
                cutoff.timer,
                ReconnectTimerAction::Cancel { timer_generation }
            );
            assert_eq!(
                model.apply(
                    ReconnectEvent::DeadlineReached { timer_generation },
                    MonotonicMillis::new(T0.get() + 60_000),
                ),
                ReconnectActions::default()
            );
        }
    }

    #[test]
    fn fresh_authenticated_reconnect_policy_only_takes_same_detached_principal() {
        assert_eq!(
            decide_fresh_authenticated_reconnect::<u32>(None, &501),
            FreshAuthenticatedReconnectDecision::StartNewSession
        );
        assert_eq!(
            decide_fresh_authenticated_reconnect(Some(&501), &501),
            FreshAuthenticatedReconnectDecision::TakeOverDetached
        );
        assert_eq!(
            decide_fresh_authenticated_reconnect(Some(&501), &502),
            FreshAuthenticatedReconnectDecision::RefuseDifferentPrincipal
        );
    }

    #[test]
    fn disclaimer_is_withheld_only_while_a_resume_is_possible() {
        let none = handshake_disclaimer(false, true);
        assert_eq!(none, HandshakeDisclaimer::NotConfigured);
        assert!(!none.carries_disclaimer());
        assert!(!none.carries_sign_in_disclaimer());
        assert!(none.admits_fresh_sign_in(false));
        assert_eq!(
            handshake_disclaimer(false, false),
            HandshakeDisclaimer::NotConfigured
        );

        let shown = handshake_disclaimer(true, false);
        assert_eq!(shown, HandshakeDisclaimer::Shown);
        assert!(shown.carries_disclaimer());
        assert!(!shown.carries_sign_in_disclaimer());
        assert!(shown.admits_fresh_sign_in(true));

        let withheld = handshake_disclaimer(true, true);
        assert_eq!(withheld, HandshakeDisclaimer::WithheldForResume);
        assert!(!withheld.carries_disclaimer());
        // Sent for a sign-in only: a sign-in that acknowledged it continues
        // (its acknowledgement is then checked), one that did not, an older
        // Deck's, is refused.
        assert!(withheld.carries_sign_in_disclaimer());
        assert!(withheld.admits_fresh_sign_in(true));
        assert!(!withheld.admits_fresh_sign_in(false));
    }

    #[test]
    fn current_slot_allows_only_one_exact_winner_and_reports_replay() {
        let mut slot = DirectResumeSlot::new(7, [1; 32]);
        assert_eq!(
            slot.compare_and_rotate(7, &[1; 32], [2; 32]),
            DirectResumeSlotResult::Rotated {
                generation: 8,
                nonce: [2; 32]
            }
        );
        assert_eq!(
            slot.compare_and_rotate(7, &[1; 32], [3; 32]),
            DirectResumeSlotResult::Replayed
        );
        assert_eq!(
            slot.compare_and_rotate(8, &[9; 32], [3; 32]),
            DirectResumeSlotResult::Replayed
        );
        slot.revoke();
        slot.revoke();
        assert_eq!(slot.current(), None);
        assert_eq!(
            slot.compare_and_rotate(8, &[2; 32], [3; 32]),
            DirectResumeSlotResult::Replayed
        );
    }

    #[test]
    fn only_the_same_account_takes_over_and_only_a_detached_session() {
        use super::{AccountPrincipal, FreshSignIn, SessionAttachment, fresh_sign_in};
        let alice = AccountPrincipal {
            name: "alice",
            id: 1001,
        };
        assert_eq!(
            fresh_sign_in(alice, alice, SessionAttachment::Detached),
            FreshSignIn::TakeOverDetached
        );
        assert_eq!(
            fresh_sign_in(alice, alice, SessionAttachment::Attached),
            FreshSignIn::ProveIncumbentSilent
        );
        let mallory = AccountPrincipal {
            name: "mallory",
            id: 1002,
        };
        assert_eq!(
            fresh_sign_in(alice, mallory, SessionAttachment::Detached),
            FreshSignIn::Refuse
        );
        // A name alone is not the account: same name, another id.
        assert_eq!(
            fresh_sign_in(
                alice,
                AccountPrincipal {
                    name: "alice",
                    id: 2001
                },
                SessionAttachment::Detached
            ),
            FreshSignIn::Refuse
        );
        let nobody = AccountPrincipal { name: "", id: 0 };
        assert_eq!(
            fresh_sign_in(nobody, nobody, SessionAttachment::Detached),
            FreshSignIn::Refuse
        );
    }

    #[test]
    fn every_resume_hold_end_names_its_reason_in_the_canonical_event() {
        use crate::console_session::detached_hold::HoldEnd;
        let ends = [
            ResumeHoldEnd::WindowExpired,
            ResumeHoldEnd::ResumeRefused,
            ResumeHoldEnd::NativeSessionEnded,
            ResumeHoldEnd::SameUserReattached,
            ResumeHoldEnd::FreshSignIn,
            ResumeHoldEnd::PierStopping,
            ResumeHoldEnd::OwnerFailed,
            ResumeHoldEnd::Console(HoldEnd::OtherProductClient),
            ResumeHoldEnd::Console(HoldEnd::OtherProductStarted),
            ResumeHoldEnd::Console(HoldEnd::DeskTookOver),
        ];
        let mut tokens = std::collections::BTreeSet::new();
        for end in ends {
            assert!(tokens.insert(end.token()), "{} is ambiguous", end.token());
            let fields = end
                .fields(std::time::Duration::from_secs(180))
                .expect("declared fields");
            arcen_telemetry::ValidatedLifecycleEvent::new(
                arcen_telemetry::LifecycleEventKind::ResumeHoldEnded,
                arcen_telemetry::CorrelationId::parse_uuid("01234567-89ab-4def-8123-456789abcdef")
                    .expect("correlation id"),
                fields,
            )
            .expect("RESUME_HOLD_ENDED accepts its fields");
        }
    }

    #[test]
    fn a_host_media_failure_keeps_the_created_desktop() {
        assert_eq!(
            created_desktop_after_end(TerminalAttachmentEnd::HostMediaFailure),
            CreatedDesktopAfterEnd::KeepForSignIn
        );
    }

    #[test]
    fn a_resume_deck_that_quits_keeps_the_created_desktop() {
        // #594: a Deck that opted into resume and then quit ended the
        // desktop it had signed in to; a Deck without the opt-in kept it.
        for end in [
            TerminalAttachmentEnd::ClientClosed,
            TerminalAttachmentEnd::Other,
        ] {
            assert_eq!(
                created_desktop_after_end(end),
                CreatedDesktopAfterEnd::KeepForSignIn,
                "{end:?}"
            );
        }
    }

    #[test]
    fn only_a_stopping_pier_ends_the_created_desktop_after_an_attachment() {
        assert_eq!(
            created_desktop_after_end(TerminalAttachmentEnd::PierStopping),
            CreatedDesktopAfterEnd::End
        );
    }

    #[test]
    fn a_resume_hold_that_ends_without_a_resume_keeps_the_created_desktop() {
        // #594: the end of the hold (the window ran out, the resume was
        // refused) ended the desktop the hold was keeping for the Deck.
        for end in [
            ResumeHoldEnd::WindowExpired,
            ResumeHoldEnd::ResumeRefused,
            ResumeHoldEnd::SameUserReattached,
            ResumeHoldEnd::FreshSignIn,
            ResumeHoldEnd::OwnerFailed,
            ResumeHoldEnd::Console(crate::console_session::detached_hold::HoldEnd::DeskTookOver),
        ] {
            assert_eq!(
                created_desktop_after_hold(end),
                CreatedDesktopAfterEnd::KeepForSignIn,
                "{end:?}"
            );
        }
    }

    #[test]
    fn a_resume_hold_ends_the_created_desktop_only_with_its_session_or_the_pier() {
        for end in [
            ResumeHoldEnd::NativeSessionEnded,
            ResumeHoldEnd::PierStopping,
        ] {
            assert_eq!(
                created_desktop_after_hold(end),
                CreatedDesktopAfterEnd::End,
                "{end:?}"
            );
        }
    }

    #[test]
    fn an_unservable_committed_plan_ends_the_created_desktop_however_it_is_left() {
        // A plan that never served would be rejoined, and fail, on every
        // sign-in; a resume hold that ran out must not keep it either.
        for departure in [
            CreatedDesktopDeparture::Hold(ResumeHoldEnd::WindowExpired),
            CreatedDesktopDeparture::Hold(ResumeHoldEnd::ResumeRefused),
            CreatedDesktopDeparture::Hold(ResumeHoldEnd::OwnerFailed),
            CreatedDesktopDeparture::Attachment(TerminalAttachmentEnd::ClientClosed),
            CreatedDesktopDeparture::Attachment(TerminalAttachmentEnd::HostMediaFailure),
        ] {
            assert_eq!(
                created_desktop_after(departure, true),
                CreatedDesktopAfterEnd::End,
                "{departure:?}"
            );
            assert_eq!(
                created_desktop_after(departure, false),
                CreatedDesktopAfterEnd::KeepForSignIn,
                "{departure:?}"
            );
        }
    }
}
