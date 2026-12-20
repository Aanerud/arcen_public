// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The direct-resume authority every Pier uses (#625): one process key, the
//! immutable bindings of the session a Deck may resume, and the one-slot
//! registry that decides who may consume or rotate its grant.
//!
//! The registry owns the authority to replace an attachment, nothing more.
//! It does not own the desktop, a socket or permission to unlock the
//! operating system: a successful [`ResumeRegistry::prepare_resume`] only
//! reserves the slot for one attachment attempt, which the Pier's owner of
//! the session then accepts or refuses. The owner is reached through an
//! [`OwnerRoute`] the Pier supplies; the registry never awaits and never
//! performs I/O under its lock, except the non-blocking enqueue a Pier
//! passes to [`ResumeRegistry::deliver`] or
//! [`ResumeRegistry::with_detached_owner`].
//!
//! The key is process-local: a restarted Pier refuses every earlier grant.
//! Grants, holder nonces, native principals and key bytes are never
//! formatted.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use arcen_identity::{
    ActiveHostSessionId, DeckHolderNonce, DirectResumeBindingContext, DirectResumeError,
    DirectResumeGrantClaims, DirectResumeGrantSigner, DirectResumeGrantToken,
    DirectResumeGrantVerifier, DirectResumeNonce, DirectResumeValidationError, DisclaimerDigest,
    DisclaimerVersion, HostIdentity, NativePrincipal, PreparedDisclaimer, sign_direct_resume_grant,
    validate_direct_resume_grant_candidate,
};
use arcen_protocol::messages::{AUTH_METHOD_RESUME, AuthResponse, ResumeErrorCode};
use arcen_telemetry::CorrelationId;
use arcen_transport::{ConnectionId, DirectResumeTransportBinding};
use aws_lc_rs::hmac;
use zeroize::Zeroize;

use crate::console_session::desk_privacy::DeckDeskPrivacy;
use crate::direct_reconnect::{
    DirectResumeSlot, DirectResumeSlotResult, MonotonicMillis, ReconnectPolicy,
};

#[cfg(test)]
mod tests;

const NO_DISCLAIMER_SHA256: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const NO_DISCLAIMER_VERSION: &str = "none-v1";

/// What the Deck of a grant a hand-over retired is told
/// ([`ResumeRegistry::retire_for_successor`]).
pub const TAKEN_OVER_REASON: &str =
    "this session was taken over by a newer sign-in of the same user";

/// The registry's clocks: a monotonic one for the owner's deadlines and the
/// epoch for grant lifetimes.
pub trait ResumeClock: Send + Sync {
    /// Milliseconds since an arbitrary process-local origin.
    fn monotonic_millis(&self) -> MonotonicMillis;

    /// Seconds since the Unix epoch.
    ///
    /// # Errors
    ///
    /// [`ResumeRegistryError::Clock`] when the clock is before the epoch.
    fn epoch_seconds(&self) -> Result<u64, ResumeRegistryError>;
}

/// The system clocks.
#[derive(Debug)]
pub struct SystemResumeClock {
    origin: Instant,
}

impl Default for SystemResumeClock {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl ResumeClock for SystemResumeClock {
    fn monotonic_millis(&self) -> MonotonicMillis {
        MonotonicMillis::new(self.origin.elapsed().as_millis())
    }

    fn epoch_seconds(&self) -> Result<u64, ResumeRegistryError> {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .map_err(|_| ResumeRegistryError::Clock)
    }
}

/// How the registry reaches the Pier's owner of the registered session.
///
/// Both calls enqueue and return at once: they are made while the registry
/// is not locked, and must never block or await.
pub trait OwnerRoute: Clone + Send {
    /// The registered attachment can no longer continue: end it (its grant
    /// was revoked by a terminal resume refusal).
    fn terminal(&self);

    /// The Pier is stopping.
    fn host_stopping(&self);
}

/// A process-lifetime HMAC key. The raw bytes are never formatted and are
/// scrubbed when the registry is dropped.
struct RingResumeKey {
    bytes: [u8; 32],
}

impl RingResumeKey {
    fn generate() -> Result<Self, ResumeRegistryError> {
        let mut bytes = [0_u8; 32];
        getrandom::getrandom(&mut bytes).map_err(|_| ResumeRegistryError::Randomness)?;
        Ok(Self { bytes })
    }
}

impl Drop for RingResumeKey {
    fn drop(&mut self) {
        self.bytes.zeroize();
    }
}

impl DirectResumeGrantSigner for RingResumeKey {
    type Error = ResumeRegistryError;

    fn sign(&self, canonical_signing_bytes: &[u8]) -> Result<[u8; 32], Self::Error> {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &self.bytes);
        let tag = hmac::sign(&key, canonical_signing_bytes);
        tag.as_ref()
            .try_into()
            .map_err(|_| ResumeRegistryError::Crypto)
    }
}

impl DirectResumeGrantVerifier for RingResumeKey {
    type Error = ResumeRegistryError;

    fn verify(
        &self,
        canonical_signing_bytes: &[u8],
        signature: &[u8; 32],
    ) -> Result<(), Self::Error> {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &self.bytes);
        hmac::verify(&key, canonical_signing_bytes, signature)
            .map_err(|_| ResumeRegistryError::Crypto)
    }
}

/// The whole desktop request a grant is bound to (shared
/// `arcen_protocol::served_layout::resume_request_digest`).
#[derive(Clone, PartialEq, Eq)]
pub struct TopologyBinding([u8; 32]);

impl fmt::Debug for TopologyBinding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("TopologyBinding(<redacted>)")
    }
}

/// Whether a grant bound to `bound` authorizes `current` (shared
/// `session_handover::displays::resume_grant_authority`): only the exact
/// request it was issued for. Any other takes `topology_changed`, and the
/// Deck signs in afresh into the same session.
fn grant_covers(bound: &TopologyBinding, current: &TopologyBinding) -> bool {
    crate::session_handover::displays::resume_grant_authority(current, Some(bound)).is_some()
}

impl TopologyBinding {
    /// The whole request a grant is bound to: every monitor of a Match My
    /// Layout request too.
    ///
    /// # Errors
    ///
    /// [`ResumeRegistryError::Topology`] when the request cannot be hashed.
    pub fn from_response(response: &AuthResponse) -> Result<Self, ResumeRegistryError> {
        arcen_protocol::served_layout::resume_request_digest(response)
            .map(Self)
            .map_err(|_| ResumeRegistryError::Topology)
    }

    /// A binding from a digest already computed by
    /// `resume_request_digest`.
    #[must_use]
    pub const fn from_digest(digest: [u8; 32]) -> Self {
        Self(digest)
    }
}

/// What a grant is bound to: fixed when the session first signs in.
#[derive(Clone)]
pub struct ResumeBindings {
    /// The Pier's TLS identity.
    pub host_identity: HostIdentity,
    /// The native session the Deck joined.
    pub active_session_id: ActiveHostSessionId,
    /// The account and native session that signed in.
    pub native_principal: NativePrincipal,
    /// The Deck's memory-only holder nonce.
    pub holder_nonce: DeckHolderNonce,
    /// The disclaimer acknowledged at sign-in.
    pub disclaimer_digest: DisclaimerDigest,
    /// Its version.
    pub disclaimer_version: DisclaimerVersion,
    /// The desktop request.
    pub topology: TopologyBinding,
}

impl fmt::Debug for ResumeBindings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResumeBindings")
            .field("host_identity", &self.host_identity)
            .field("active_session_id", &self.active_session_id)
            .field("native_principal", &"<redacted>")
            .field("holder_nonce", &"<redacted>")
            .field("disclaimer_digest", &self.disclaimer_digest)
            .field("disclaimer_version", &self.disclaimer_version)
            .field("topology", &self.topology)
            .finish()
    }
}

/// A grant rotated for an attached session.
pub struct GrantRefresh {
    /// The successor grant.
    pub grant: DirectResumeGrantToken,
    /// Its reconnect window.
    pub window_secs: u32,
}

impl fmt::Debug for GrantRefresh {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GrantRefresh")
            .field("grant", &"<redacted>")
            .field("window_secs", &self.window_secs)
            .finish()
    }
}

/// One reserved resume: the slot has rotated and the entry is `Resuming`.
/// Hand it to [`ResumeRegistry::deliver`].
///
/// A permit that is not delivered ([`Self::abandon`], or dropped on any
/// other way out) settles its own reservation: the entry it reserved goes
/// back to detached, kept for a password sign-in, because the successor
/// grant left with the permit and no Deck can resume it any more (#625). It
/// settles only that reservation: never a later state or registration.
#[must_use]
pub struct ResumePermit<O: OwnerRoute> {
    reserved: Option<(Reserved<O>, Reservation<O>)>,
}

struct Reserved<O> {
    owner: O,
    registration: Registration,
    previous_session_log_id: String,
    successor_grant: DirectResumeGrantToken,
    window_secs: u32,
}

/// Which reservation a permit holds: the registration and the state
/// revision it left the entry in.
struct Reservation<O: OwnerRoute> {
    registry: Weak<ResumeRegistry<O>>,
    incarnation: u64,
    revision: u64,
}

impl<O: OwnerRoute> ResumePermit<O> {
    /// Gives the reservation up without delivering it (the Pier refuses the
    /// resume after all): the entry is kept detached for a password
    /// sign-in. Dropping the permit does the same.
    pub fn abandon(self) {}
}

impl<O: OwnerRoute> Drop for ResumePermit<O> {
    fn drop(&mut self) {
        if let Some((_, reservation)) = self.reserved.take() {
            if let Some(registry) = reservation.registry.upgrade() {
                registry.settle_abandoned(reservation.incarnation, reservation.revision);
            }
        }
    }
}

impl<O: OwnerRoute> fmt::Debug for ResumePermit<O> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("ResumePermit");
        if let Some((reserved, _)) = &self.reserved {
            debug
                .field("registration", &reserved.registration)
                .field("previous_session_log_id", &reserved.previous_session_log_id)
                .field("successor_grant", &"<redacted>")
                .field("window_secs", &reserved.window_secs);
        }
        debug.finish_non_exhaustive()
    }
}

/// What the owner receives with a delivered resume.
pub struct HandoffEnvelope {
    /// The diagnostic ID of the attachment this resume replaces.
    pub previous_session_log_id: String,
    /// The grant the resumed Deck gets once the owner accepts it.
    pub successor_grant: DirectResumeGrantToken,
    /// Its reconnect window.
    pub window_secs: u32,
}

impl fmt::Debug for HandoffEnvelope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HandoffEnvelope")
            .field("previous_session_log_id", &self.previous_session_log_id)
            .field("successor_grant", &"<redacted>")
            .field("window_secs", &self.window_secs)
            .finish()
    }
}

/// A resume handed to the session's owner ([`ResumeRegistry::hand_off`]):
/// the returning Deck's connection (`S`, the Pier's socket) and what it
/// asked, with the successor grant the Pier already signed.
pub struct ResumeHandoff<S> {
    /// The returning Deck's connection.
    pub socket: S,
    /// The resumed attachment's diagnostic ID.
    pub session_log_id: CorrelationId,
    /// The diagnostic ID of the attachment this resume replaces.
    pub previous_session_log_id: String,
    /// The grant the resumed Deck gets once the owner accepts it.
    pub successor_grant: DirectResumeGrantToken,
    /// Its reconnect window.
    pub window_secs: u32,
    /// The returning Deck's own desk privacy choice (its resume response's
    /// `desk_privacy_request`), never replaced by the held one.
    pub deck_desk_privacy: DeckDeskPrivacy,
}

impl<S> fmt::Debug for ResumeHandoff<S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResumeHandoff")
            .field("socket", &"<socket>")
            .field("session_log_id", &self.session_log_id)
            .field("previous_session_log_id", &self.previous_session_log_id)
            .field("successor_grant", &"<redacted>")
            .field("window_secs", &self.window_secs)
            .field("deck_desk_privacy", &self.deck_desk_privacy)
            .finish()
    }
}

/// An owner that takes a [`ResumeHandoff`] over its own channel.
pub trait HandoffRoute<S>: OwnerRoute {
    /// Enqueues `handoff` for the owner without blocking; gives it back
    /// when the owner is gone.
    ///
    /// # Errors
    ///
    /// The handoff, when the owner can no longer take it.
    fn send_resume(&self, handoff: Box<ResumeHandoff<S>>) -> Result<(), Box<ResumeHandoff<S>>>;
}

/// A resume the owner could not be given: the entry is draining, and the
/// Deck is told the session is gone on the same connection.
pub struct UndeliveredResume<P, O> {
    /// What the Pier tried to deliver (its socket), handed back.
    pub payload: P,
    /// The answer for the Deck.
    pub rejection: ResumeRejection<O>,
    /// Set when starting the drain failed too.
    pub drain_error: Option<ResumeRegistryError>,
}

impl<P, O> fmt::Debug for UndeliveredResume<P, O> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UndeliveredResume")
            .field("rejection", &self.rejection)
            .field("drain_error", &self.drain_error)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryState {
    Attached,
    Detached,
    Resuming,
    Draining,
}

struct RegistryEntry<O> {
    bindings: ResumeBindings,
    policy: ReconnectPolicy,
    slot: DirectResumeSlot,
    state: EntryState,
    /// Detached for the password sign-in a refused resume asked for
    /// ([`ResumeRegistry::keep_for_fresh_sign_in`]): the refused resume rotated
    /// the slot and its successor was never delivered, so no Deck holds a
    /// grant that can resume this entry.
    awaiting_sign_in: bool,
    /// Which registration this is: a [`DetachedSnapshot`] of an earlier one
    /// never retires a later one of the same desktop.
    incarnation: u64,
    /// Advances with every state change, so a snapshot taken before one is
    /// stale.
    revision: u64,
    owner: O,
    previous_session_log_id: String,
}

impl<O> RegistryEntry<O> {
    fn is(&self, registration: &Registration) -> bool {
        self.incarnation == registration.incarnation
            && self.bindings.active_session_id == registration.active_session_id
    }

    fn enter(&mut self, state: EntryState) {
        self.state = state;
        self.revision = self.revision.wrapping_add(1);
    }
}

/// What a Pier is shown of a detached session for a fresh sign-in of its
/// own account ([`ResumeRegistry::detached_owner`]): the account and
/// native session it is bound to, and its owner. It names one registration
/// in one state; [`ResumeRegistry::retire_detached`] refuses it once the
/// entry has moved on.
pub struct DetachedSnapshot<O> {
    owner: O,
    native_principal: NativePrincipal,
    incarnation: u64,
    revision: u64,
}

impl<O> DetachedSnapshot<O> {
    /// The account and native session the detached session is bound to.
    #[must_use]
    pub const fn native_principal(&self) -> &NativePrincipal {
        &self.native_principal
    }

    /// The detached session's owner.
    #[must_use]
    pub const fn owner(&self) -> &O {
        &self.owner
    }
}

impl<O> fmt::Debug for DetachedSnapshot<O> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DetachedSnapshot")
            .field("native_principal", &"<redacted>")
            .field("incarnation", &self.incarnation)
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

/// One registration of a session ([`ResumeRegistry::issue_initial`]): its
/// native session and which registration of it this is. Every later
/// operation of the session's owner names it, so the cleanup of an ended
/// registration never touches a later one of the same desktop (#625).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    active_session_id: ActiveHostSessionId,
    incarnation: u64,
}

impl Registration {
    /// The native session this registration holds.
    #[must_use]
    pub const fn active_session_id(&self) -> &ActiveHostSessionId {
        &self.active_session_id
    }
}

/// A session's registration and its generation-1 grant.
pub struct IssuedGrant {
    /// What the owner names in every later operation.
    pub registration: Registration,
    /// The grant for the Deck.
    pub grant: DirectResumeGrantToken,
}

impl fmt::Debug for IssuedGrant {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IssuedGrant")
            .field("registration", &self.registration)
            .field("grant", &"<redacted>")
            .finish()
    }
}

/// Whether a retirement remembers the retired holder, so its Deck is told
/// it was taken over ([`TAKEN_OVER_REASON`]) instead of the generic answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetiredHolder {
    /// The Deck gets the generic answers (`replayed`, then `session_gone`).
    Forget,
    /// The Deck is told it was taken over.
    Remember,
}

/// Held by the task that owns a registration
/// ([`ResumeRegistry::owner_guard`]) for as long as that task runs.
///
/// Only the owner completes its registration's drain. When the owner ends
/// without doing so (a panic, an aborted task, an early return), dropping
/// this guard removes the registration, so a dead owner never leaves its
/// desktop `Draining` and refusing every later grant until the Pier
/// restarts. Dropping it after the owner completed, or once a later
/// registration of the desktop took the slot, changes nothing.
#[must_use = "hold the guard for as long as its task runs"]
pub struct OwnerGuard<O: OwnerRoute> {
    registry: Arc<ResumeRegistry<O>>,
    registration: Registration,
}

impl<O: OwnerRoute> Drop for OwnerGuard<O> {
    fn drop(&mut self) {
        self.registry.release_ended_owner(&self.registration);
    }
}

impl<O: OwnerRoute> fmt::Debug for OwnerGuard<O> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OwnerGuard")
            .field("registration", &self.registration)
            .finish_non_exhaustive()
    }
}

/// The one-slot resume authority of a Pier process.
pub struct ResumeRegistry<O> {
    key: RingResumeKey,
    clock: Arc<dyn ResumeClock>,
    incarnations: std::sync::atomic::AtomicU64,
    entry: Mutex<Option<RegistryEntry<O>>>,
    /// Holder of the last grant invalidated by a hand-over, so its Deck is
    /// told why its resume is refused.
    superseded: Mutex<Option<DeckHolderNonce>>,
}

impl<O> fmt::Debug for ResumeRegistry<O> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResumeRegistry")
            .field("key", &"<redacted>")
            .field("entry", &"<one-slot>")
            .finish()
    }
}

impl<O: OwnerRoute> ResumeRegistry<O> {
    /// A registry with a fresh process key and the system clocks.
    ///
    /// # Errors
    ///
    /// [`ResumeRegistryError::Randomness`] when no key can be drawn.
    pub fn new() -> Result<Arc<Self>, ResumeRegistryError> {
        Self::with_clock(Arc::new(SystemResumeClock::default()))
    }

    /// A registry with a fresh process key and the given clocks.
    ///
    /// # Errors
    ///
    /// [`ResumeRegistryError::Randomness`] when no key can be drawn.
    pub fn with_clock(clock: Arc<dyn ResumeClock>) -> Result<Arc<Self>, ResumeRegistryError> {
        Ok(Arc::new(Self {
            key: RingResumeKey::generate()?,
            clock,
            incarnations: std::sync::atomic::AtomicU64::new(0),
            entry: Mutex::new(None),
            superseded: Mutex::new(None),
        }))
    }

    /// The registry's monotonic clock.
    pub fn monotonic_now(&self) -> MonotonicMillis {
        self.clock.monotonic_millis()
    }

    /// Whether a connection's handshake offers a credential-free resume: the
    /// entry is detached (and not kept for a password sign-in) or a resume
    /// is being validated.
    ///
    /// # Errors
    ///
    /// [`ResumeRegistryError::Lock`] when the registry lock is poisoned.
    pub fn resume_handshake_available(&self) -> Result<bool, ResumeRegistryError> {
        Ok(self
            .lock_entry()?
            .as_ref()
            .is_some_and(|entry| match entry.state {
                EntryState::Detached => !entry.awaiting_sign_in,
                EntryState::Resuming => true,
                EntryState::Attached | EntryState::Draining => false,
            }))
    }

    /// Registers a freshly signed-in, attached session and issues its
    /// generation-1 grant.
    ///
    /// # Errors
    ///
    /// [`ResumeRegistryError::Disabled`] for a zero window, `Busy` when a
    /// session is registered, or a key, clock or claim failure.
    pub fn issue_initial(
        &self,
        bindings: ResumeBindings,
        policy: ReconnectPolicy,
        owner: O,
        session_log_id: &CorrelationId,
    ) -> Result<IssuedGrant, ResumeRegistryError> {
        if policy.is_disabled() {
            return Err(ResumeRegistryError::Disabled);
        }
        let nonce = fresh_nonce()?;
        let now = self.clock.epoch_seconds()?;
        let token = self.sign_claims(&bindings, 1, nonce, policy, now)?;
        let mut entry = self.lock_entry()?;
        if entry.is_some() {
            return Err(ResumeRegistryError::Busy);
        }
        let registration = Registration {
            active_session_id: bindings.active_session_id.clone(),
            incarnation: self
                .incarnations
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        };
        *entry = Some(RegistryEntry {
            bindings,
            policy,
            slot: DirectResumeSlot::new(1, nonce),
            state: EntryState::Attached,
            awaiting_sign_in: false,
            incarnation: registration.incarnation,
            revision: 0,
            owner,
            previous_session_log_id: session_log_id.to_string(),
        });
        Ok(IssuedGrant {
            registration,
            grant: token,
        })
    }

    /// Runs `ask` with the owner of a detached entry, under the registry
    /// lock: a Pier asks that owner to hand its desktop over to a fresh
    /// sign-in. `None` when there is no detached entry (an attached or
    /// resuming session is never taken over this way), the lock is
    /// poisoned, or `ask` gives `None`. `ask` must only enqueue.
    pub fn with_detached_owner<R>(&self, ask: impl FnOnce(&O) -> Option<R>) -> Option<R> {
        let guard = self.lock_entry().ok()?;
        let entry = guard.as_ref()?;
        if entry.state != EntryState::Detached {
            return None;
        }
        ask(&entry.owner)
    }

    /// Whether a resume is being validated: the owner is moving the session
    /// to a resumed connection, so its old connection must not be judged.
    pub fn resuming(&self) -> bool {
        self.lock_entry()
            .ok()
            .and_then(|entry| {
                entry
                    .as_ref()
                    .map(|entry| entry.state == EntryState::Resuming)
            })
            .unwrap_or(false)
    }

    /// The detached session, for a fresh sign-in of its own account to take
    /// over. `None` when no session is detached (an attached or resuming
    /// session is never taken over this way).
    ///
    /// # Errors
    ///
    /// `Lock`.
    pub fn detached_owner(&self) -> Result<Option<DetachedSnapshot<O>>, ResumeRegistryError> {
        Ok(self.lock_entry()?.as_ref().and_then(|entry| {
            (entry.state == EntryState::Detached).then(|| DetachedSnapshot {
                owner: entry.owner.clone(),
                native_principal: entry.bindings.native_principal.clone(),
                incarnation: entry.incarnation,
                revision: entry.revision,
            })
        }))
    }

    /// Retires the detached session `snapshot` names, in one step under the
    /// lock: when it is still that registration, unchanged and detached, its
    /// slot is revoked and it starts draining, and its owner is returned for
    /// the Pier to tell. A resume reserved meanwhile wins: the snapshot is
    /// stale and nothing changes. `holder` says whether the retired Deck is
    /// told it was taken over.
    ///
    /// # Errors
    ///
    /// `SessionUnavailable` for a stale snapshot, or `Lock`.
    pub fn retire_detached(
        &self,
        snapshot: &DetachedSnapshot<O>,
        holder: RetiredHolder,
    ) -> Result<O, ResumeRegistryError> {
        let mut guard = self.lock_entry()?;
        let entry = guard
            .as_mut()
            .filter(|entry| {
                entry.incarnation == snapshot.incarnation
                    && entry.revision == snapshot.revision
                    && entry.state == EntryState::Detached
            })
            .ok_or(ResumeRegistryError::SessionUnavailable)?;
        if holder == RetiredHolder::Remember {
            *self
                .superseded
                .lock()
                .map_err(|_| ResumeRegistryError::Lock)? = Some(entry.bindings.holder_nonce);
        }
        entry.slot.revoke();
        entry.enter(EntryState::Draining);
        Ok(entry.owner.clone())
    }

    /// Invalidates the session's resume grant for a successor: records its
    /// holder so a later resume is told it was taken over
    /// ([`TAKEN_OVER_REASON`]), and starts the drain.
    ///
    /// # Errors
    ///
    /// [`ResumeRegistryError::Lock`] or `SessionMismatch`.
    pub fn retire_for_successor(
        &self,
        registration: &Registration,
    ) -> Result<(), ResumeRegistryError> {
        let holder = self
            .lock_entry()?
            .as_ref()
            .filter(|entry| entry.is(registration))
            .map(|entry| entry.bindings.holder_nonce);
        if let Some(holder) = holder {
            *self
                .superseded
                .lock()
                .map_err(|_| ResumeRegistryError::Lock)? = Some(holder);
        }
        self.begin_drain(registration)
    }

    /// The rejection for a resume presented by a holder whose grant a
    /// hand-over invalidated.
    pub fn superseded_rejection(&self, holder: &DeckHolderNonce) -> Option<ResumeRejection<O>> {
        let superseded = *self.superseded.lock().ok()?;
        (superseded == Some(*holder))
            .then(|| ResumeRejection::new(ResumeErrorCode::SessionGone, TAKEN_OVER_REASON, false))
    }

    /// The registered session lost its Deck; it is held for a resume.
    ///
    /// # Errors
    ///
    /// `SessionUnavailable`, `SessionMismatch`, `SlotUnavailable` while
    /// draining, or `Lock`.
    pub fn mark_detached(&self, registration: &Registration) -> Result<(), ResumeRegistryError> {
        self.set_state(registration, EntryState::Detached, false)
    }

    /// Detaches the entry for the password sign-in a refused resume asked
    /// for (a held session only its owner's password unlocks): a fresh
    /// sign-in of the same account still finds it detached, and the
    /// handshake no longer offers resume, so that sign-in is shown the
    /// disclaimer.
    ///
    /// # Errors
    ///
    /// `SessionUnavailable`, `SessionMismatch`, `SlotUnavailable` while
    /// draining, or `Lock`.
    pub fn keep_for_fresh_sign_in(
        &self,
        registration: &Registration,
    ) -> Result<(), ResumeRegistryError> {
        self.set_state(registration, EntryState::Detached, true)
    }

    /// A Deck is attached to the registered session again.
    ///
    /// # Errors
    ///
    /// `SessionUnavailable`, `SessionMismatch`, `SlotUnavailable` while
    /// draining, or `Lock`.
    pub fn mark_attached(&self, registration: &Registration) -> Result<(), ResumeRegistryError> {
        self.set_state(registration, EntryState::Attached, false)
    }

    fn set_state(
        &self,
        registration: &Registration,
        state: EntryState,
        awaiting_sign_in: bool,
    ) -> Result<(), ResumeRegistryError> {
        let mut guard = self.lock_entry()?;
        let entry = guard
            .as_mut()
            .ok_or(ResumeRegistryError::SessionUnavailable)?;
        if !entry.is(registration) {
            return Err(ResumeRegistryError::SessionMismatch);
        }
        if entry.state == EntryState::Draining {
            return Err(ResumeRegistryError::SlotUnavailable);
        }
        entry.enter(state);
        entry.awaiting_sign_in = awaiting_sign_in;
        Ok(())
    }

    /// Rotates the grant of an attached session (at `W/2`). Every failure
    /// after the session was found revokes the slot and drains the entry.
    ///
    /// # Errors
    ///
    /// `SessionUnavailable`, `SessionMismatch`, `NotAttached`, a clock, key
    /// or claim failure, `SlotUnavailable` or `GenerationExhausted`.
    pub fn refresh_grant(
        &self,
        registration: &Registration,
    ) -> Result<GrantRefresh, ResumeRegistryError> {
        let mut guard = self.lock_entry()?;
        let entry = guard
            .as_mut()
            .ok_or(ResumeRegistryError::SessionUnavailable)?;
        if !entry.is(registration) {
            return Err(ResumeRegistryError::SessionMismatch);
        }
        if entry.state != EntryState::Attached {
            return Err(ResumeRegistryError::NotAttached);
        }
        let now = match self.clock.epoch_seconds() {
            Ok(now) => now,
            Err(error) => {
                entry.slot.revoke();
                entry.enter(EntryState::Draining);
                return Err(error);
            }
        };
        let Some((generation, nonce)) = entry.slot.current() else {
            entry.enter(EntryState::Draining);
            return Err(ResumeRegistryError::SlotUnavailable);
        };
        let next_nonce = match fresh_nonce() {
            Ok(nonce) => nonce,
            Err(error) => {
                entry.slot.revoke();
                entry.enter(EntryState::Draining);
                return Err(error);
            }
        };
        let (next_generation, next_nonce) = match entry
            .slot
            .compare_and_rotate(generation, &nonce, next_nonce)
        {
            DirectResumeSlotResult::Rotated { generation, nonce } => (generation, nonce),
            DirectResumeSlotResult::Replayed => {
                entry.slot.revoke();
                entry.enter(EntryState::Draining);
                return Err(ResumeRegistryError::SlotUnavailable);
            }
            DirectResumeSlotResult::GenerationExhausted => {
                entry.slot.revoke();
                entry.enter(EntryState::Draining);
                return Err(ResumeRegistryError::GenerationExhausted);
            }
        };
        let grant = match self.sign_claims(
            &entry.bindings,
            next_generation,
            next_nonce,
            entry.policy,
            now,
        ) {
            Ok(grant) => grant,
            Err(error) => {
                entry.slot.revoke();
                entry.enter(EntryState::Draining);
                return Err(error);
            }
        };
        Ok(GrantRefresh {
            grant,
            window_secs: entry.policy.window_secs(),
        })
    }

    /// Revokes the slot and starts draining the registered session.
    ///
    /// # Errors
    ///
    /// `SessionMismatch` for another session, or `Lock`.
    pub fn begin_drain(&self, registration: &Registration) -> Result<(), ResumeRegistryError> {
        let mut guard = self.lock_entry()?;
        if let Some(entry) = guard.as_mut() {
            if !entry.is(registration) {
                return Err(ResumeRegistryError::SessionMismatch);
            }
            entry.slot.revoke();
            entry.enter(EntryState::Draining);
        }
        Ok(())
    }

    /// Removes the registration once its cleanup finished. A completion
    /// for an ended registration never removes a later one of the same
    /// desktop (#625).
    ///
    /// # Errors
    ///
    /// `SessionMismatch` for another session or registration, or `Lock`.
    pub fn complete_drain(&self, registration: &Registration) -> Result<(), ResumeRegistryError> {
        let mut entry = self.lock_entry()?;
        if entry.as_ref().is_some_and(|entry| !entry.is(registration)) {
            return Err(ResumeRegistryError::SessionMismatch);
        }
        *entry = None;
        Ok(())
    }

    /// The guard the task that owns `registration` holds for as long as it
    /// runs ([`OwnerGuard`]).
    pub fn owner_guard(self: &Arc<Self>, registration: &Registration) -> OwnerGuard<O> {
        OwnerGuard {
            registry: Arc::clone(self),
            registration: registration.clone(),
        }
    }

    /// Removes `registration` if it is still the registered one, whatever
    /// its state: its owner has ended, so nothing else will.
    fn release_ended_owner(&self, registration: &Registration) {
        let Ok(mut guard) = self.lock_entry() else {
            return;
        };
        if let Some(entry) = guard.as_mut().filter(|entry| entry.is(registration)) {
            entry.slot.revoke();
            *guard = None;
        }
    }

    /// The Pier stops: revokes the slot, drains the entry and tells its
    /// owner ([`OwnerRoute::host_stopping`]).
    ///
    /// # Errors
    ///
    /// `Lock`.
    pub fn shutdown(&self) -> Result<(), ResumeRegistryError> {
        let owner = self.lock_entry()?.as_mut().map(|entry| {
            entry.slot.revoke();
            entry.enter(EntryState::Draining);
            entry.owner.clone()
        });
        if let Some(owner) = owner {
            owner.host_stopping();
        }
        Ok(())
    }

    /// After a stop's cleanup: removes a draining entry.
    ///
    /// # Errors
    ///
    /// `Lock`.
    pub fn complete_shutdown(&self) -> Result<(), ResumeRegistryError> {
        let mut entry = self.lock_entry()?;
        if entry
            .as_ref()
            .is_some_and(|entry| entry.state == EntryState::Draining)
        {
            *entry = None;
        }
        Ok(())
    }

    /// Validates a credential-free resume against the registered session
    /// and, when it is the current grant of a detached session presented on
    /// the bound TLS identity for the bound request, rotates the slot,
    /// signs the successor and reserves the entry (`Resuming`).
    ///
    /// The exact predecessor of a detached session proves its successor was
    /// lost or copied: the slot is revoked and the owner is to be told
    /// ([`ResumeRejection::notify_terminal_owner`]).
    ///
    /// # Errors
    ///
    /// A [`ResumeRejection`] for the Deck.
    pub fn prepare_resume(
        self: &Arc<Self>,
        response: &AuthResponse,
        current_host_identity: &HostIdentity,
        session_log_id: &CorrelationId,
    ) -> Result<ResumePermit<O>, ResumeRejection<O>> {
        let (holder_nonce, token) = read_candidate(response)?;
        let now = self.clock.epoch_seconds().map_err(|_| {
            ResumeRejection::new(
                ResumeErrorCode::InternalFailure,
                "resume validation failed",
                false,
            )
        })?;
        // The cheap gates first, under a short lock: a Deck with no session
        // to resume, a spent slot or another holder's nonce costs no work
        // sized by its request. The Deck's topology digest is then computed
        // outside the registry lock, and every gate is checked again below.
        {
            let guard = self.lock_entry().map_err(|_| internal_rejection())?;
            self.entry_gates(guard.as_ref(), &holder_nonce)?;
        }
        let topology = read_topology(response)?;

        let mut guard = self.lock_entry().map_err(|_| internal_rejection())?;
        let (generation, nonce) = self.entry_gates(guard.as_ref(), &holder_nonce)?;
        let Some(entry) = guard.as_mut() else {
            return Err(session_gone_rejection());
        };
        let exact_predecessor =
            self.authenticate(entry, &token, (generation, nonce), now, session_log_id)?;
        if entry.state != EntryState::Detached {
            return Err(ResumeRejection::new(
                ResumeErrorCode::Replayed,
                "resume grant was already used",
                false,
            ));
        }
        // Kept for a password sign-in (an abandoned reservation, or a resume
        // the owner refused for its locked session): the successor never
        // reached a Deck, so the returning Deck's grant is the predecessor
        // without anything having been lost or copied. Refuse it quietly and
        // keep the hold.
        if exact_predecessor && entry.awaiting_sign_in {
            return Err(ResumeRejection::new(
                ResumeErrorCode::Replayed,
                "resume grant was already used",
                false,
            ));
        }
        if exact_predecessor {
            if entry.bindings.host_identity != *current_host_identity
                || !grant_covers(&entry.bindings.topology, &topology)
            {
                return Err(ResumeRejection::new(
                    ResumeErrorCode::TopologyChanged,
                    "resume topology changed",
                    false,
                ));
            }
            entry.slot.revoke();
            entry.enter(EntryState::Draining);
            let owner = entry.owner.clone();
            return Err(ResumeRejection::with_owner(
                ResumeErrorCode::Replayed,
                "resume grant was already used",
                owner,
            ));
        }
        if entry.bindings.host_identity != *current_host_identity
            || !grant_covers(&entry.bindings.topology, &topology)
        {
            entry.slot.revoke();
            entry.enter(EntryState::Draining);
            let owner = entry.owner.clone();
            return Err(ResumeRejection::with_owner(
                ResumeErrorCode::TopologyChanged,
                "resume topology changed",
                owner,
            ));
        }
        self.reserve(entry, (generation, nonce), now, session_log_id)
    }

    /// The gates every resume passes before its grant or topology is
    /// examined: the holder was not taken over, a session is registered, its
    /// slot holds a current grant, and the holder nonce is the one bound to
    /// it. Returns the slot's current generation and nonce.
    fn entry_gates(
        &self,
        entry: Option<&RegistryEntry<O>>,
        holder_nonce: &DeckHolderNonce,
    ) -> Result<(u64, [u8; 32]), ResumeRejection<O>> {
        if let Some(rejection) = self.superseded_rejection(holder_nonce) {
            return Err(rejection);
        }
        let Some(entry) = entry else {
            return Err(session_gone_rejection());
        };
        let Some(current) = entry.slot.current() else {
            return Err(ResumeRejection::new(
                ResumeErrorCode::Replayed,
                "resume grant was already used",
                false,
            ));
        };
        if *holder_nonce != entry.bindings.holder_nonce {
            return Err(ResumeRejection::new(
                ResumeErrorCode::Replayed,
                "resume grant was already used",
                false,
            ));
        }
        Ok(current)
    }

    /// Authenticates a grant for the registered entry: signature, bindings,
    /// time and transport, then its place in the slot. `Ok(true)` for the
    /// exact predecessor of the current generation, `Ok(false)` for the
    /// current grant.
    fn authenticate(
        &self,
        entry: &RegistryEntry<O>,
        token: &DirectResumeGrantToken,
        (generation, nonce): (u64, [u8; 32]),
        now: u64,
        session_log_id: &CorrelationId,
    ) -> Result<bool, ResumeRejection<O>> {
        let context = DirectResumeBindingContext {
            expected_host_identity: &entry.bindings.host_identity,
            expected_active_session_id: &entry.bindings.active_session_id,
            expected_native_principal: &entry.bindings.native_principal,
            expected_holder_nonce: entry.bindings.holder_nonce,
            expected_disclaimer_digest: entry.bindings.disclaimer_digest,
            expected_disclaimer_version: &entry.bindings.disclaimer_version,
            now_epoch_seconds: now,
        };
        let validated = validate_direct_resume_grant_candidate(&self.key, token, context)
            .map_err(|error| map_validation_rejection(&error))?;
        DirectResumeTransportBinding::from_validated_grant(
            ConnectionId::new(session_log_id.to_string()),
            &validated,
        )
        .and_then(|binding| binding.validate_grant(&validated))
        .map_err(|_| {
            ResumeRejection::new(
                ResumeErrorCode::TopologyChanged,
                "resume topology changed",
                true,
            )
        })?;
        let candidate = validated.claims();
        let exact_predecessor = candidate.generation().checked_add(1) == Some(generation);
        if !exact_predecessor && candidate.generation() != generation {
            return Err(map_validation_rejection(
                &DirectResumeValidationError::Claims(DirectResumeError::GenerationMismatch),
            ));
        }
        if !exact_predecessor && candidate.nonce() != DirectResumeNonce::new(nonce) {
            return Err(map_validation_rejection(
                &DirectResumeValidationError::Claims(DirectResumeError::NonceMismatch),
            ));
        }
        Ok(exact_predecessor)
    }

    /// Rotates the detached entry's slot for a validated current grant,
    /// signs the successor and reserves the entry for its delivery.
    fn reserve(
        self: &Arc<Self>,
        entry: &mut RegistryEntry<O>,
        (generation, nonce): (u64, [u8; 32]),
        now: u64,
        session_log_id: &CorrelationId,
    ) -> Result<ResumePermit<O>, ResumeRejection<O>> {
        let next_nonce = fresh_nonce().map_err(|_| {
            ResumeRejection::new(
                ResumeErrorCode::InternalFailure,
                "resume validation failed",
                false,
            )
        })?;
        let (next_generation, next_nonce) = match entry
            .slot
            .compare_and_rotate(generation, &nonce, next_nonce)
        {
            DirectResumeSlotResult::Rotated { generation, nonce } => (generation, nonce),
            DirectResumeSlotResult::Replayed => {
                return Err(ResumeRejection::new(
                    ResumeErrorCode::Replayed,
                    "resume grant was already used",
                    false,
                ));
            }
            DirectResumeSlotResult::GenerationExhausted => {
                // The slot can never rotate again: the session ends, and
                // its owner is told so, once (#625).
                entry.slot.revoke();
                entry.enter(EntryState::Draining);
                return Err(ResumeRejection::with_owner(
                    ResumeErrorCode::InternalFailure,
                    "resume validation failed",
                    entry.owner.clone(),
                ));
            }
        };
        let Ok(successor) = self.sign_claims(
            &entry.bindings,
            next_generation,
            next_nonce,
            entry.policy,
            now,
        ) else {
            entry.slot.revoke();
            entry.enter(EntryState::Draining);
            let owner = entry.owner.clone();
            return Err(ResumeRejection::with_owner(
                ResumeErrorCode::InternalFailure,
                "resume validation failed",
                owner,
            ));
        };
        entry.enter(EntryState::Resuming);
        let previous_session_log_id = std::mem::replace(
            &mut entry.previous_session_log_id,
            session_log_id.to_string(),
        );
        Ok(ResumePermit {
            reserved: Some((
                Reserved {
                    owner: entry.owner.clone(),
                    registration: Registration {
                        active_session_id: entry.bindings.active_session_id.clone(),
                        incarnation: entry.incarnation,
                    },
                    previous_session_log_id,
                    successor_grant: successor,
                    window_secs: entry.policy.window_secs(),
                },
                Reservation {
                    registry: Arc::downgrade(self),
                    incarnation: entry.incarnation,
                    revision: entry.revision,
                },
            )),
        })
    }

    /// Settles a reservation its permit gave up: only while the entry is
    /// still that registration in the state the reservation left it in.
    fn settle_abandoned(&self, incarnation: u64, revision: u64) {
        let Ok(mut guard) = self.lock_entry() else {
            return;
        };
        if let Some(entry) = guard.as_mut().filter(|entry| {
            entry.incarnation == incarnation
                && entry.revision == revision
                && entry.state == EntryState::Resuming
        }) {
            entry.enter(EntryState::Detached);
            entry.awaiting_sign_in = true;
        }
    }

    /// Hands a reserved resume to the session's owner: `enqueue` gets the
    /// owner, the [`HandoffEnvelope`] and the Pier's `payload` (its socket)
    /// and must only enqueue, giving the payload back when the owner is
    /// gone. Then the entry is drained and the payload is returned with a
    /// `session_gone` answer for the Deck.
    ///
    /// # Errors
    ///
    /// An [`UndeliveredResume`] when the owner could not be given it.
    pub fn deliver<P>(
        &self,
        mut permit: ResumePermit<O>,
        payload: P,
        enqueue: impl FnOnce(&O, HandoffEnvelope, P) -> Result<(), P>,
    ) -> Result<(), UndeliveredResume<P, O>> {
        // Delivered or drained here: the permit no longer settles anything.
        let Some((
            Reserved {
                owner,
                registration,
                previous_session_log_id,
                successor_grant,
                window_secs,
            },
            _,
        )) = permit.reserved.take()
        else {
            return Ok(());
        };
        let envelope = HandoffEnvelope {
            previous_session_log_id,
            successor_grant,
            window_secs,
        };
        enqueue(&owner, envelope, payload).map_err(|payload| UndeliveredResume {
            payload,
            rejection: ResumeRejection::new(
                ResumeErrorCode::SessionGone,
                "resumable session is unavailable",
                true,
            ),
            drain_error: self.begin_drain(&registration).err(),
        })
    }

    /// Hands a reserved resume to the session's owner as a
    /// [`ResumeHandoff`] ([`Self::deliver`] with the Pier's socket, the
    /// resumed attachment's ID and the returning Deck's desk privacy).
    ///
    /// # Errors
    ///
    /// An [`UndeliveredResume`] with the socket when the owner is gone.
    pub fn hand_off<S>(
        &self,
        permit: ResumePermit<O>,
        socket: S,
        session_log_id: CorrelationId,
        deck_desk_privacy: DeckDeskPrivacy,
    ) -> Result<(), UndeliveredResume<S, O>>
    where
        O: HandoffRoute<S>,
    {
        self.deliver(
            permit,
            (socket, session_log_id, deck_desk_privacy),
            |owner, envelope, (socket, session_log_id, deck_desk_privacy)| {
                owner
                    .send_resume(Box::new(ResumeHandoff {
                        socket,
                        session_log_id,
                        previous_session_log_id: envelope.previous_session_log_id,
                        successor_grant: envelope.successor_grant,
                        window_secs: envelope.window_secs,
                        deck_desk_privacy,
                    }))
                    .map_err(|handoff| {
                        (
                            handoff.socket,
                            handoff.session_log_id,
                            handoff.deck_desk_privacy,
                        )
                    })
            },
        )
        .map_err(|undelivered| UndeliveredResume {
            payload: undelivered.payload.0,
            rejection: undelivered.rejection,
            drain_error: undelivered.drain_error,
        })
    }

    fn sign_claims(
        &self,
        bindings: &ResumeBindings,
        generation: u64,
        nonce: [u8; 32],
        policy: ReconnectPolicy,
        now: u64,
    ) -> Result<DirectResumeGrantToken, ResumeRegistryError> {
        let lifetime = u64::from(policy.window_secs())
            .checked_mul(2)
            .ok_or(ResumeRegistryError::Clock)?;
        let expires_at = now
            .checked_add(lifetime)
            .ok_or(ResumeRegistryError::Clock)?;
        let claims = DirectResumeGrantClaims::new(
            bindings.host_identity.clone(),
            bindings.active_session_id.clone(),
            bindings.native_principal.clone(),
            bindings.holder_nonce,
            generation,
            DirectResumeNonce::new(nonce),
            bindings.disclaimer_digest,
            bindings.disclaimer_version.clone(),
            now,
            expires_at,
        )
        .map_err(|_| ResumeRegistryError::Claims)?;
        sign_direct_resume_grant(&self.key, claims, now).map_err(|_| ResumeRegistryError::Crypto)
    }

    fn lock_entry(&self) -> Result<MutexGuard<'_, Option<RegistryEntry<O>>>, ResumeRegistryError> {
        self.entry.lock().map_err(|_| ResumeRegistryError::Lock)
    }
}

/// The Deck's holder nonce, grant and desktop request, from a response
/// shaped as a credential-free resume.
fn internal_rejection<O>() -> ResumeRejection<O> {
    ResumeRejection::new(
        ResumeErrorCode::InternalFailure,
        "resume validation failed",
        false,
    )
}

fn session_gone_rejection<O>() -> ResumeRejection<O> {
    ResumeRejection::new(
        ResumeErrorCode::SessionGone,
        "resumable session is unavailable",
        false,
    )
}

/// The resume's shape, holder nonce and grant token: the cheap reads.
fn read_candidate<O>(
    response: &AuthResponse,
) -> Result<(DeckHolderNonce, DirectResumeGrantToken), ResumeRejection<O>> {
    if response.method != AUTH_METHOD_RESUME
        || !response.username.is_empty()
        || !response.credential.is_empty()
        || response.resume_requested
    {
        return Err(ResumeRejection::new(
            ResumeErrorCode::Unsupported,
            "resume authentication shape is invalid",
            false,
        ));
    }
    let rejected = || {
        ResumeRejection::new(
            ResumeErrorCode::Replayed,
            "resume grant was rejected",
            false,
        )
    };
    let holder_nonce = response
        .resume_holder_nonce
        .as_deref()
        .and_then(decode_nonce)
        .map(DeckHolderNonce::new)
        .ok_or_else(rejected)?;
    let token = DirectResumeGrantToken::parse(response.resume_grant.clone().unwrap_or_default())
        .map_err(|_| rejected())?;
    Ok((holder_nonce, token))
}

/// The digest of the desktop the resume asks for, which the grant binds.
fn read_topology<O>(response: &AuthResponse) -> Result<TopologyBinding, ResumeRejection<O>> {
    TopologyBinding::from_response(response).map_err(|_| {
        ResumeRejection::new(
            ResumeErrorCode::TopologyChanged,
            "resume topology changed",
            true,
        )
    })
}

fn map_validation_rejection<O>(
    error: &DirectResumeValidationError<ResumeRegistryError>,
) -> ResumeRejection<O> {
    match error {
        DirectResumeValidationError::Claims(DirectResumeError::Expired) => {
            ResumeRejection::new(ResumeErrorCode::Expired, "resume grant expired", false)
        }
        DirectResumeValidationError::Claims(
            DirectResumeError::GenerationMismatch
            | DirectResumeError::NonceMismatch
            | DirectResumeError::HolderNonceMismatch,
        ) => ResumeRejection::new(
            ResumeErrorCode::Replayed,
            "resume grant was already used",
            false,
        ),
        DirectResumeValidationError::Claims(DirectResumeError::HostIdentityMismatch) => {
            ResumeRejection::new(
                ResumeErrorCode::TopologyChanged,
                "resume topology changed",
                true,
            )
        }
        DirectResumeValidationError::Claims(DirectResumeError::ActiveSessionMismatch) => {
            ResumeRejection::new(
                ResumeErrorCode::SessionGone,
                "resumable session is unavailable",
                true,
            )
        }
        DirectResumeValidationError::Claims(DirectResumeError::NativePrincipalMismatch) => {
            ResumeRejection::new(
                ResumeErrorCode::NativeIdentityChanged,
                "native session identity changed",
                true,
            )
        }
        DirectResumeValidationError::Claims(
            DirectResumeError::DisclaimerDigestMismatch
            | DirectResumeError::DisclaimerVersionMismatch,
        ) => ResumeRejection::new(
            ResumeErrorCode::InternalFailure,
            "resume policy binding changed",
            true,
        ),
        DirectResumeValidationError::Claims(_) | DirectResumeValidationError::Signature(_) => {
            ResumeRejection::new(
                ResumeErrorCode::Replayed,
                "resume grant was rejected",
                false,
            )
        }
    }
}

/// A refused resume: the stable answer for the Deck and, for a refusal that
/// revoked the session's grant, the owner to tell.
pub struct ResumeRejection<O> {
    /// The wire code.
    pub code: ResumeErrorCode,
    /// The Deck's text.
    pub message: &'static str,
    /// Whether the Deck should stop retrying.
    pub terminal: bool,
    owner: Option<O>,
}

impl<O> fmt::Debug for ResumeRejection<O> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResumeRejection")
            .field("code", &self.code)
            .field("message", &self.message)
            .field("terminal", &self.terminal)
            .finish_non_exhaustive()
    }
}

impl<O> ResumeRejection<O> {
    const fn new(code: ResumeErrorCode, message: &'static str, terminal: bool) -> Self {
        Self {
            code,
            message,
            terminal,
            owner: None,
        }
    }

    const fn with_owner(code: ResumeErrorCode, message: &'static str, owner: O) -> Self {
        Self {
            code,
            message,
            terminal: true,
            owner: Some(owner),
        }
    }
}

impl<O: OwnerRoute> ResumeRejection<O> {
    /// Tells the owner its attachment ended, when this refusal revoked the
    /// session's grant. `terminal` alone is not that authority.
    pub fn notify_terminal_owner(&self) {
        if let Some(owner) = &self.owner {
            owner.terminal();
        }
    }
}

/// Why a registry operation failed (internal; never sent to a Deck).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeRegistryError {
    /// No randomness for a key or nonce.
    Randomness,
    /// The clock is unusable.
    Clock,
    /// Signing failed.
    Crypto,
    /// The claims could not be built.
    Claims,
    /// The request could not be hashed.
    Topology,
    /// The registry lock is poisoned.
    Lock,
    /// A session is already registered.
    Busy,
    /// The reconnect window is zero.
    Disabled,
    /// No session is registered.
    SessionUnavailable,
    /// Another session is registered.
    SessionMismatch,
    /// The session is not attached.
    NotAttached,
    /// The slot is revoked or the entry is draining.
    SlotUnavailable,
    /// The grant generation cannot advance.
    GenerationExhausted,
    /// The Pier could not write a successor grant to its Deck (the entry is
    /// draining).
    SuccessorDelivery,
}

fn fresh_nonce() -> Result<[u8; 32], ResumeRegistryError> {
    let mut nonce = [0_u8; 32];
    getrandom::getrandom(&mut nonce).map_err(|_| ResumeRegistryError::Randomness)?;
    Ok(nonce)
}

/// Why a fresh sign-in's resume opt-in is refused. Only a malformed
/// opt-in is: a Deck that did not ask to resume (an older Deck, or resume
/// turned off) signs in without a grant as before (#625).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitialOptInRefusal {
    /// A holder nonce came without the opt-in.
    NonceWithoutOptIn,
    /// The opt-in came without a holder nonce, or with one that is not 64
    /// lowercase hexadecimal characters.
    InvalidHolderNonce,
}

impl InitialOptInRefusal {
    /// What the Pier logs and tells the Deck when it refuses the sign-in.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::NonceWithoutOptIn => "resume holder nonce supplied without opt-in",
            Self::InvalidHolderNonce => "invalid resume holder nonce",
        }
    }
}

/// A fresh sign-in's resume opt-in, checked before authentication on
/// every Pier: the holder nonce when the Deck asked to resume, `None` when
/// it did not. A malformed opt-in refuses the sign-in rather than signing
/// in without a grant, so a Deck never believes it can resume a desktop
/// the Pier will not hold for it.
///
/// # Errors
///
/// [`InitialOptInRefusal`] for a nonce without the opt-in, or an opt-in
/// without a valid nonce.
pub fn initial_resume_opt_in(
    resume_requested: bool,
    holder_nonce: Option<&str>,
) -> Result<Option<DeckHolderNonce>, InitialOptInRefusal> {
    match (resume_requested, holder_nonce) {
        (false, None) => Ok(None),
        (false, Some(_)) => Err(InitialOptInRefusal::NonceWithoutOptIn),
        (true, nonce) => nonce
            .and_then(decode_holder_nonce)
            .map(Some)
            .ok_or(InitialOptInRefusal::InvalidHolderNonce),
    }
}

/// A Deck's holder nonce from its exact 64 lowercase hexadecimal characters.
#[must_use]
pub fn decode_holder_nonce(value: &str) -> Option<DeckHolderNonce> {
    decode_nonce(value).map(DeckHolderNonce::new)
}

fn decode_nonce(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64 {
        return None;
    }
    let mut bytes = [0_u8; 32];
    for (index, pair) in value.as_bytes().chunks_exact(2).enumerate() {
        bytes[index] = (hex_nibble(pair[0])? << 4) | hex_nibble(pair[1])?;
    }
    Some(bytes)
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// The disclaimer binding of a session signed in without a disclaimer.
///
/// # Errors
///
/// [`ResumeRegistryError::Claims`] (never for the fixed values).
pub fn no_disclaimer_binding() -> Result<(DisclaimerDigest, DisclaimerVersion), ResumeRegistryError>
{
    Ok((
        DisclaimerDigest::parse_lower_hex(NO_DISCLAIMER_SHA256)
            .map_err(|_| ResumeRegistryError::Claims)?,
        DisclaimerVersion::new(NO_DISCLAIMER_VERSION).map_err(|_| ResumeRegistryError::Claims)?,
    ))
}

/// The disclaimer binding of a session that acknowledged `disclaimer` (or
/// none).
///
/// # Errors
///
/// [`ResumeRegistryError::Claims`] when the version cannot be formed.
pub fn disclaimer_binding(
    disclaimer: Option<&PreparedDisclaimer>,
) -> Result<(DisclaimerDigest, DisclaimerVersion), ResumeRegistryError> {
    match disclaimer {
        Some(disclaimer) => Ok((
            disclaimer.digest(),
            DisclaimerVersion::new(disclaimer.digest().to_lower_hex())
                .map_err(|_| ResumeRegistryError::Claims)?,
        )),
        None => no_disclaimer_binding(),
    }
}
