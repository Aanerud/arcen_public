// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Shared Pier admission: the pre-sign-in limits and deadlines every Pier
//! applies, capacity-one session admission and the bounded reconnect hold.

use std::collections::HashMap;
use std::fmt::{Debug, Display, Formatter};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Maximum reconnect hold retained by one local session admission.
pub const MAX_RECONNECT_HOLD_SECONDS: u64 = 2 * 60 * 60;

/// Connections a Pier holds at once before they have signed in.
///
/// Each costs a socket, a TLS or QUIC handshake and a bounded inbound message
/// buffer; a connection past this is refused before any of that is spent.
pub const PREAUTH_CAPACITY: usize = 16;

/// How long a Deck has to answer the sign-in prompt (`auth_request`).
///
/// A Deck shows its sign-in sheet only when the prompt arrives, so this is a
/// person's time to type a user name and password, or fetch them from a
/// password manager. Sixty seconds is what the macOS Pier was qualified with
/// against real Decks (Linux and Windows allowed thirty), and it is the same
/// for every Pier because typing a password does not depend on the host's
/// operating system. The cost is that an idle connection holds one of
/// [`PREAUTH_CAPACITY`] places for up to this long.
pub const AUTH_RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);

/// [`AUTH_RESPONSE_TIMEOUT`] when the Pier shows an operator disclaimer that
/// must be read and accepted before signing in.
pub const INTERACTIVE_AUTH_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Connections one source may hold at once before they have signed in, so
/// one machine cannot take every one of the [`PREAUTH_CAPACITY`] places.
///
/// Two, not one: a Deck that reconnects while its previous connection is
/// still timing out needs a second place. A source is an address, and an
/// IPv6 address counts as its /64 ([`source_network`]).
pub const PREAUTH_PER_SOURCE: usize = 2;

/// How long a Deck has to send each message of the handshake that is not a
/// person's answer: the `client_hello` and the quality settings. The Deck
/// sends them at once, so this bounds a peer that connects and says nothing.
pub const HANDSHAKE_MESSAGE_TIMEOUT: Duration = Duration::from_secs(15);

/// The whole application handshake, for a Pier that bounds it as one wait:
/// the sign-in prompt plus a [`HANDSHAKE_MESSAGE_TIMEOUT`] for the messages
/// on either side of it.
pub const APPLICATION_HANDSHAKE_TIMEOUT: Duration = AUTH_RESPONSE_TIMEOUT
    .saturating_add(HANDSHAKE_MESSAGE_TIMEOUT)
    .saturating_add(HANDSHAKE_MESSAGE_TIMEOUT);

/// How long a Pier waits for the operating system to check a password.
///
/// The check may consult a directory server on every Pier (PAM through
/// `sssd` or `pam_krb5`, `LogonUserW`, Open Directory), and a directory that
/// does not answer is the slow case on each: Windows' Kerberos client waits
/// `KdcWaitTime` (10 s) for each of `KdcSendRetries` (3) attempts before it
/// falls back to cached credentials, while `sssd` gives up on a KDC after
/// `krb5_auth_timeout` (6 s) and goes offline. One bound covers both; a
/// check that outlives it is answered as a failure without being counted
/// against the person asking.
pub const CREDENTIAL_CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// The network a connection comes from, as admission and the sign-in
/// throttle count it: an IPv4-mapped IPv6 address is its IPv4 address, and
/// any other IPv6 address is its /64, because one host is normally given a
/// whole /64 and could otherwise take a fresh place with every address.
#[must_use]
pub fn source_network(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(v6) if v6.to_ipv4_mapped().is_none() => {
            let mut segments = v6.segments();
            segments[4..].fill(0);
            IpAddr::V6(Ipv6Addr::from(segments))
        }
        address => address.to_canonical(),
    }
}

/// Why a connection was refused a pre-sign-in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreauthRefusal {
    /// Every place is held.
    Full,
    /// This source already holds its [`PREAUTH_PER_SOURCE`] places.
    SourceBusy,
    /// The connection must prove its address first (a QUIC Retry), see
    /// [`PreauthAdmission::try_enter_unproved`].
    AddressUnproved,
}

impl PreauthRefusal {
    /// Stable code for logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "preauth_full",
            Self::SourceBusy => "preauth_source_busy",
            Self::AddressUnproved => "preauth_address_unproved",
        }
    }
}

impl Display for PreauthRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Full => "pre-authentication capacity exhausted",
            Self::SourceBusy => "too many connections from this address are signing in",
            Self::AddressUnproved => "the connection has not proved its address",
        })
    }
}

impl std::error::Error for PreauthRefusal {}

/// The places connections hold between arriving and signing in: at most
/// `capacity` in all and `per_source` from one [`source_network`].
#[derive(Debug)]
pub struct PreauthAdmission {
    capacity: usize,
    per_source: usize,
    held: Mutex<HashMap<IpAddr, usize>>,
}

impl Default for PreauthAdmission {
    /// [`PREAUTH_CAPACITY`] places, [`PREAUTH_PER_SOURCE`] per source.
    fn default() -> Self {
        Self::new(PREAUTH_CAPACITY, PREAUTH_PER_SOURCE)
    }
}

impl PreauthAdmission {
    /// Places for `capacity` connections, `per_source` from one source.
    #[must_use]
    pub fn new(capacity: usize, per_source: usize) -> Self {
        Self {
            capacity,
            per_source,
            held: Mutex::new(HashMap::new()),
        }
    }

    /// Takes a place for a connection from `peer`, held until the returned
    /// place is dropped.
    ///
    /// # Errors
    ///
    /// Returns [`PreauthRefusal::Full`] when every place is held and
    /// [`PreauthRefusal::SourceBusy`] when `peer`'s source holds its share.
    pub fn try_enter(self: &Arc<Self>, peer: IpAddr) -> Result<PreauthPlace, PreauthRefusal> {
        self.enter(peer, true)
    }

    /// [`Self::try_enter`] for a connection whose source address may be
    /// forged: a QUIC Initial that `address_validated` says carries no Retry
    /// token.
    ///
    /// Such a connection must prove its address first when its source
    /// already holds a place or half the places are held. Without this, a
    /// forger could hold another machine's places, or every place, with
    /// handshakes it never completes. With it, a forged source holds at most
    /// one place and forged sources at most half; a real Deck answers the
    /// Retry and takes the place left for it. A Deck's first connection to an
    /// idle Pier costs no extra round trip. The check and the place are taken
    /// under one lock, so a burst of connections cannot all pass the check.
    ///
    /// # Errors
    ///
    /// Returns [`PreauthRefusal::AddressUnproved`] when the caller must send a
    /// stateless Retry instead, otherwise as [`Self::try_enter`].
    pub fn try_enter_unproved(
        self: &Arc<Self>,
        peer: IpAddr,
        address_validated: bool,
    ) -> Result<PreauthPlace, PreauthRefusal> {
        self.enter(peer, address_validated)
    }

    fn enter(
        self: &Arc<Self>,
        peer: IpAddr,
        address_validated: bool,
    ) -> Result<PreauthPlace, PreauthRefusal> {
        let source = source_network(peer);
        let mut held = self
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let total = held.values().sum::<usize>();
        let from_source = held.get(&source).copied().unwrap_or(0);
        if !address_validated && (from_source > 0 || total * 2 >= self.capacity) {
            return Err(PreauthRefusal::AddressUnproved);
        }
        if total >= self.capacity {
            return Err(PreauthRefusal::Full);
        }
        if from_source >= self.per_source {
            return Err(PreauthRefusal::SourceBusy);
        }
        *held.entry(source).or_insert(0) += 1;
        Ok(PreauthPlace {
            admission: Arc::clone(self),
            source,
        })
    }

    /// Places held now.
    #[must_use]
    pub fn held(&self) -> usize {
        self.held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .sum()
    }

    fn release(&self, source: IpAddr) {
        let mut held = self
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(count) = held.get_mut(&source) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                held.remove(&source);
            }
        }
    }
}

/// One connection's pre-sign-in place, given back when dropped.
pub struct PreauthPlace {
    admission: Arc<PreauthAdmission>,
    source: IpAddr,
}

impl Debug for PreauthPlace {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreauthPlace")
            .finish_non_exhaustive()
    }
}

impl Drop for PreauthPlace {
    fn drop(&mut self) {
        self.admission.release(self.source);
    }
}

/// Validated reconnect-hold policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectHoldPolicy {
    max_hold_seconds: u64,
}

impl ReconnectHoldPolicy {
    /// Creates a policy no longer than the supported two-hour maximum.
    ///
    /// # Errors
    ///
    /// Returns [`SessionAdmissionError::ReconnectHoldOutOfRange`] when the
    /// requested hold exceeds two hours.
    pub const fn new(max_hold_seconds: u64) -> Result<Self, SessionAdmissionError> {
        if max_hold_seconds > MAX_RECONNECT_HOLD_SECONDS {
            return Err(SessionAdmissionError::ReconnectHoldOutOfRange);
        }
        Ok(Self { max_hold_seconds })
    }
}

/// Exclusive capacity-one admission lease.
pub struct SessionAdmissionLease {
    token: u64,
    reconnect_until: Option<u64>,
}

impl Debug for SessionAdmissionLease {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionAdmissionLease")
            .field("token", &"<redacted>")
            .field("reconnect_hold", &self.reconnect_until.is_some())
            .finish()
    }
}

impl SessionAdmissionLease {
    /// Returns whether this lease currently retains a reconnect hold.
    #[must_use]
    pub const fn is_reconnect_hold(&self) -> bool {
        self.reconnect_until.is_some()
    }
}

/// Failure while admitting, resuming, or releasing a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAdmissionError {
    SessionAlreadyActive,
    ForeignLease,
    ReconnectHoldExpired,
    ReconnectHoldOutOfRange,
    LockPoisoned,
}

impl Display for SessionAdmissionError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::SessionAlreadyActive => "a session is already active",
            Self::ForeignLease => "session admission lease does not belong to this gate",
            Self::ReconnectHoldExpired => "direct reconnect hold expired",
            Self::ReconnectHoldOutOfRange => "direct reconnect hold exceeds 7200 seconds",
            Self::LockPoisoned => "session admission gate lock poisoned",
        })
    }
}

impl std::error::Error for SessionAdmissionError {}

/// How long an authenticated Deck waits for a session that is only waiting
/// for its lock screen to give the slot up
/// ([`SessionAdmissionRuntime::request_yield`]): the holder notices within a
/// fraction of a second, but may be inside one lock attempt (bounded at five
/// seconds) and then hands its displays and sound back.
pub const YIELD_WAIT: Duration = Duration::from_secs(15);

/// How long an authenticated Deck waits for a session whose Deck has left to
/// finish its teardown (hand the displays, sound and desk back, lock) and
/// give the slot up, before it is told the host is still finishing its last
/// connection. Counted from when the newcomer learnt the Deck has gone.
pub const DEPARTURE_WAIT: Duration = Duration::from_secs(5);

/// How often a waiting newcomer looks at the slot again.
pub const CLAIM_POLL: Duration = Duration::from_millis(100);

/// What a Pier's transport proved about the Deck of the session that holds
/// the slot ([`ClaimStep::Prove`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncumbentProof {
    /// It was heard within the proof window: a Deck is attached.
    Alive,
    /// Its connection is closed: it closed, or it was proven silent and
    /// closed as lost. The session is tearing down.
    Gone,
    /// It could not be proven either way (no carrier, an older service, no
    /// answer in time). Never read as gone.
    Unknown,
}

impl IncumbentProof {
    /// Stable log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Alive => "alive",
            Self::Gone => "gone",
            Self::Unknown => "unknown",
        }
    }
}

/// Why an authenticated newcomer did not get the slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimRefusal {
    /// A Deck is attached: another account's, or one of this account that
    /// was heard (or could not be proven gone). One remote session per host;
    /// an attached Deck is never taken over.
    Busy,
    /// The holder's private desk waits for a lock its session refuses
    /// ([`SessionAdmissionRuntime::set_lock_refused`]).
    LockRefused,
    /// The holder's Deck has left, but the session did not finish its
    /// teardown within [`DEPARTURE_WAIT`] (or [`YIELD_WAIT`] for a holder
    /// that offered its slot). Not busy: nobody is using the host.
    StillEnding,
    /// The gate itself failed.
    Gate(SessionAdmissionError),
}

impl ClaimRefusal {
    /// Stable log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::LockRefused => "lock_refused",
            Self::StillEnding => "still_ending",
            Self::Gate(_) => "gate_error",
        }
    }
}

/// Whether a session holds the Pier, as a paired peer may be told
/// ([`SessionAdmissionRuntime::observe_use`], ADR 0033).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PierUse {
    /// A stranger's claim would get the slot, or would only wait for a
    /// session that is ending or that offers its slot.
    Free,
    /// A stranger's claim would be refused as busy, or its private desk is
    /// held: the Pier is in use. Never says by whom.
    InUse,
}

/// What a newcomer does next ([`SessionAdmissionRuntime::claim`]).
#[derive(Debug)]
pub enum ClaimStep {
    /// The slot is this newcomer's.
    Admitted(SessionAdmissionLease),
    /// The holder is giving the slot up: look again after [`CLAIM_POLL`].
    Wait,
    /// The holder serves a Deck of the newcomer's own account: ask the
    /// transport whether that Deck is still there (`carrier` is the id the
    /// holder reported, [`SessionAdmissionRuntime::record_holder`]), then
    /// report it with [`SlotClaim::proved`] and claim again. A Deck proven
    /// silent is closed as lost by the transport, never a live one.
    Prove {
        /// The holder's carrier.
        carrier: u64,
    },
    /// The newcomer does not get the slot.
    Refused(ClaimRefusal),
}

/// What a newcomer is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaimWait {
    /// The holder's Deck has left (reported, or proven): its teardown.
    Departure,
    /// The holder offered its slot and was asked for it.
    Yield,
}

/// One authenticated newcomer's claim on a held session slot: whether it
/// waits, asks the transport about the holder's Deck, or is refused, decided
/// the same way on every Pier ([`SessionAdmissionRuntime::claim`]).
///
/// A Deck that has left never blocks a new authenticated connection: the
/// newcomer waits, bounded, for its session's teardown. One that may still be
/// attached is proven alive or silent first, and only for the same account
/// (ADR 0025 §13: another account's attached Deck is never probed or taken
/// over). A live Deck keeps the host.
#[derive(Debug)]
pub struct SlotClaim {
    claimant: String,
    /// The holder this claim's state is about (a new holder starts over).
    holder: Option<u64>,
    waiting: Option<(ClaimWait, Duration)>,
    /// The holder's Deck was asked about and not proven gone.
    proven_present: bool,
}

impl SlotClaim {
    /// A claim by the authenticated account `claimant` (the canonical
    /// principal the Pier recorded for its holders, never a typed alias).
    #[must_use]
    pub fn new(claimant: impl Into<String>) -> Self {
        Self {
            claimant: claimant.into(),
            holder: None,
            waiting: None,
            proven_present: false,
        }
    }

    /// Reports what the transport proved after [`ClaimStep::Prove`], at the
    /// claim's monotonic time `now`.
    pub fn proved(&mut self, proof: IncumbentProof, now: Duration) {
        match proof {
            IncumbentProof::Gone => {
                self.waiting = Some((ClaimWait::Departure, now.saturating_add(DEPARTURE_WAIT)));
            }
            IncumbentProof::Alive | IncumbentProof::Unknown => self.proven_present = true,
        }
    }

    fn wait_for(&mut self, wait: ClaimWait, bound: Duration, now: Duration) -> ClaimStep {
        let until = match self.waiting {
            Some((current, until)) if current == wait => until,
            _ => {
                let until = now.saturating_add(bound);
                self.waiting = Some((wait, until));
                until
            }
        };
        if now < until {
            ClaimStep::Wait
        } else {
            ClaimStep::Refused(ClaimRefusal::StillEnding)
        }
    }
}

/// Whether the session holding the slot will give it up to a newcomer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Yield {
    /// No: it is serving, or a private desk waits for its lock.
    Holding,
    /// A desk that was not private waits for its lock and gives the slot up
    /// to an authenticated Deck.
    Offered,
    /// A Deck asked for the slot.
    Requested,
    /// No: a private desk under `privacy.desk = "required"` is held because
    /// its session refuses to lock
    /// (`console_session::lock_wait::LockWaitVerdict::HoldPrivate`); a Deck
    /// that finds the slot taken is told so.
    LockRefused,
}

/// What the holder of the slot reported about itself.
#[derive(Debug, Default, Clone)]
struct HolderFacts {
    /// The account its Deck authenticated as.
    account: Option<String>,
    /// The transport's id for its Deck's connection, when a newcomer may ask
    /// the transport about it.
    carrier: Option<u64>,
    /// Its Deck has left; the session is tearing down.
    departed: bool,
}

#[derive(Debug, Clone)]
struct SessionAdmissionGate {
    active_token: Option<u64>,
    next_token: u64,
    yielding: Yield,
    holder: HolderFacts,
}

impl SessionAdmissionGate {
    const fn new() -> Self {
        Self {
            active_token: None,
            next_token: 1,
            yielding: Yield::Holding,
            holder: HolderFacts {
                account: None,
                carrier: None,
                departed: false,
            },
        }
    }

    fn claim(&mut self, claim: &mut SlotClaim, now: Duration) -> ClaimStep {
        let token = match self.admit_new() {
            Ok(lease) => return ClaimStep::Admitted(lease),
            Err(SessionAdmissionError::SessionAlreadyActive) => self.active_token,
            Err(error) => return ClaimStep::Refused(ClaimRefusal::Gate(error)),
        };
        if claim.holder != token {
            claim.holder = token;
            claim.waiting = None;
            claim.proven_present = false;
        }
        match self.yielding {
            Yield::LockRefused => return ClaimStep::Refused(ClaimRefusal::LockRefused),
            Yield::Offered | Yield::Requested => {
                self.yielding = Yield::Requested;
                return claim.wait_for(ClaimWait::Yield, YIELD_WAIT, now);
            }
            Yield::Holding => {}
        }
        if self.holder.departed {
            return claim.wait_for(ClaimWait::Departure, DEPARTURE_WAIT, now);
        }
        // Proven gone, and the holder has not noticed yet.
        if claim.waiting.is_some() {
            return claim.wait_for(ClaimWait::Departure, DEPARTURE_WAIT, now);
        }
        if claim.proven_present {
            return ClaimStep::Refused(ClaimRefusal::Busy);
        }
        match (&self.holder.account, self.holder.carrier) {
            (Some(account), Some(carrier)) if *account == claim.claimant => {
                // Asked once per holder: an answer that is not "gone" is busy.
                claim.proven_present = true;
                ClaimStep::Prove { carrier }
            }
            _ => ClaimStep::Refused(ClaimRefusal::Busy),
        }
    }

    fn record_holder(
        &mut self,
        lease: &SessionAdmissionLease,
        account: &str,
        carrier: Option<u64>,
    ) -> Result<(), SessionAdmissionError> {
        self.validate_lease(lease)?;
        self.holder.account = Some(account.to_owned());
        self.holder.carrier = carrier;
        Ok(())
    }

    fn mark_departed(
        &mut self,
        lease: &SessionAdmissionLease,
    ) -> Result<(), SessionAdmissionError> {
        self.validate_lease(lease)?;
        self.holder.departed = true;
        Ok(())
    }

    fn admit_new(&mut self) -> Result<SessionAdmissionLease, SessionAdmissionError> {
        if self.active_token.is_some() {
            return Err(SessionAdmissionError::SessionAlreadyActive);
        }
        let token = self.next_token;
        self.next_token = self.next_token.saturating_add(1);
        self.active_token = Some(token);
        self.yielding = Yield::Holding;
        self.holder = HolderFacts::default();
        Ok(SessionAdmissionLease {
            token,
            reconnect_until: None,
        })
    }

    fn validate_lease(&self, lease: &SessionAdmissionLease) -> Result<(), SessionAdmissionError> {
        if self.active_token == Some(lease.token) {
            Ok(())
        } else {
            Err(SessionAdmissionError::ForeignLease)
        }
    }

    fn hold_for_reconnect(
        &self,
        lease: &mut SessionAdmissionLease,
        now_epoch_seconds: u64,
        reconnect_until: u64,
        policy: ReconnectHoldPolicy,
    ) -> Result<(), SessionAdmissionError> {
        self.validate_lease(lease)?;
        let Some(hold_seconds) = reconnect_until.checked_sub(now_epoch_seconds) else {
            return Err(SessionAdmissionError::ReconnectHoldExpired);
        };
        if hold_seconds > policy.max_hold_seconds {
            return Err(SessionAdmissionError::ReconnectHoldOutOfRange);
        }
        lease.reconnect_until = Some(reconnect_until);
        Ok(())
    }

    fn resume(
        &self,
        lease: &mut SessionAdmissionLease,
        now_epoch_seconds: u64,
    ) -> Result<(), SessionAdmissionError> {
        self.validate_lease(lease)?;
        match lease.reconnect_until {
            Some(until) if now_epoch_seconds <= until => {
                lease.reconnect_until = None;
                Ok(())
            }
            Some(_) | None => Err(SessionAdmissionError::ReconnectHoldExpired),
        }
    }

    fn complete(&mut self, lease: &SessionAdmissionLease) -> Result<(), SessionAdmissionError> {
        if self.active_token == Some(lease.token) {
            self.active_token = None;
            self.yielding = Yield::Holding;
            self.holder = HolderFacts::default();
            Ok(())
        } else {
            Err(SessionAdmissionError::ForeignLease)
        }
    }

    fn set_yield(
        &mut self,
        lease: &SessionAdmissionLease,
        offered: bool,
    ) -> Result<(), SessionAdmissionError> {
        self.validate_lease(lease)?;
        self.yielding = if offered {
            Yield::Offered
        } else {
            Yield::Holding
        };
        Ok(())
    }

    fn set_lock_refused(
        &mut self,
        lease: &SessionAdmissionLease,
        refused: bool,
    ) -> Result<(), SessionAdmissionError> {
        self.validate_lease(lease)?;
        self.yielding = if refused {
            Yield::LockRefused
        } else {
            Yield::Holding
        };
        Ok(())
    }

    fn request_yield(&mut self) -> bool {
        match self.yielding {
            Yield::Holding | Yield::LockRefused => false,
            Yield::Offered | Yield::Requested => {
                self.yielding = Yield::Requested;
                true
            }
        }
    }

    fn yield_requested(&self, lease: &SessionAdmissionLease) -> bool {
        self.active_token == Some(lease.token) && self.yielding == Yield::Requested
    }
}

/// Thread-safe shared capacity-one admission gate.
#[derive(Debug)]
pub struct SessionAdmissionRuntime {
    gate: Mutex<SessionAdmissionGate>,
}

impl SessionAdmissionRuntime {
    /// Creates an empty admission gate.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            gate: Mutex::new(SessionAdmissionGate::new()),
        })
    }

    /// Admits a new session when no session or reconnect hold is active.
    ///
    /// # Errors
    ///
    /// Returns [`SessionAdmissionError::SessionAlreadyActive`] when the gate
    /// is occupied, or [`SessionAdmissionError::LockPoisoned`] if its mutex
    /// cannot be acquired.
    pub fn admit_new(&self) -> Result<SessionAdmissionLease, SessionAdmissionError> {
        self.gate
            .lock()
            .map_err(|_| SessionAdmissionError::LockPoisoned)?
            .admit_new()
    }

    /// Whether the Pier is in use, read by running [`Self::claim`]'s own
    /// decision for a claimant no holder can match, on a copy of the gate:
    /// nothing is claimed, asked or changed (no slot, no yield request).
    /// The one reading of "busy" a paired peer is told (ADR 0033). A gate
    /// that cannot be read is in use: a status never invites a sign-in it
    /// cannot vouch for.
    #[must_use]
    pub fn observe_use(&self) -> PierUse {
        let Ok(gate) = self.gate.lock() else {
            return PierUse::InUse;
        };
        let mut copy = gate.clone();
        drop(gate);
        // Holders record a canonical account, never one with a NUL.
        let mut stranger = SlotClaim::new("\0status-query");
        match copy.claim(&mut stranger, Duration::ZERO) {
            ClaimStep::Admitted(_)
            | ClaimStep::Wait
            | ClaimStep::Refused(ClaimRefusal::StillEnding) => PierUse::Free,
            ClaimStep::Prove { .. }
            | ClaimStep::Refused(
                ClaimRefusal::Busy | ClaimRefusal::LockRefused | ClaimRefusal::Gate(_),
            ) => PierUse::InUse,
        }
    }

    /// Retains the lease for a bounded direct reconnect window.
    ///
    /// # Errors
    ///
    /// Returns an admission error when the lease is foreign, the deadline is
    /// expired, or the requested hold exceeds the supported maximum.
    pub fn hold_for_reconnect(
        &self,
        lease: &mut SessionAdmissionLease,
        now_epoch_seconds: u64,
        reconnect_until: u64,
    ) -> Result<(), SessionAdmissionError> {
        let policy = ReconnectHoldPolicy::new(MAX_RECONNECT_HOLD_SECONDS)?;
        self.gate
            .lock()
            .map_err(|_| SessionAdmissionError::LockPoisoned)?
            .hold_for_reconnect(lease, now_epoch_seconds, reconnect_until, policy)
    }

    /// Resumes a held lease before its deadline.
    ///
    /// # Errors
    ///
    /// Returns [`SessionAdmissionError::ReconnectHoldExpired`] when no valid
    /// hold remains, or [`SessionAdmissionError::ForeignLease`] for another
    /// gate's lease.
    pub fn resume(
        &self,
        lease: &mut SessionAdmissionLease,
        now_epoch_seconds: u64,
    ) -> Result<(), SessionAdmissionError> {
        self.gate
            .lock()
            .map_err(|_| SessionAdmissionError::LockPoisoned)?
            .resume(lease, now_epoch_seconds)
    }

    /// Releases the session slot.
    ///
    /// # Errors
    ///
    /// Returns [`SessionAdmissionError::ForeignLease`] when the lease belongs
    /// to another gate, or [`SessionAdmissionError::LockPoisoned`] if the
    /// gate mutex cannot be acquired.
    pub fn complete(&self, lease: &SessionAdmissionLease) -> Result<(), SessionAdmissionError> {
        self.gate
            .lock()
            .map_err(|_| SessionAdmissionError::LockPoisoned)?
            .complete(lease)
    }

    /// The session holding `lease` has ended and only waits for its lock
    /// screen on a desk that was not private (`offered`), so it gives the
    /// slot up to an authenticated Deck that asks
    /// ([`Self::request_yield`]); `false` withdraws the offer.
    ///
    /// # Errors
    ///
    /// [`SessionAdmissionError::ForeignLease`] for a lease that does not
    /// hold the slot, or [`SessionAdmissionError::LockPoisoned`].
    pub fn offer_yield(
        &self,
        lease: &SessionAdmissionLease,
        offered: bool,
    ) -> Result<(), SessionAdmissionError> {
        self.gate
            .lock()
            .map_err(|_| SessionAdmissionError::LockPoisoned)?
            .set_yield(lease, offered)
    }

    /// An authenticated Deck that found the slot taken asks the holder to
    /// give it up. `true` when the holder offered to: the Deck then waits up
    /// to [`YIELD_WAIT`] for [`Self::admit_new`] to succeed. `false` (a
    /// session is being served, or a private desk waits for its lock): the
    /// host is busy.
    #[must_use]
    pub fn request_yield(&self) -> bool {
        self.gate.lock().is_ok_and(|mut gate| gate.request_yield())
    }

    /// Whether a Deck asked the holder of `lease` for the slot.
    #[must_use]
    pub fn yield_requested(&self, lease: &SessionAdmissionLease) -> bool {
        self.gate
            .lock()
            .is_ok_and(|gate| gate.yield_requested(lease))
    }

    /// The session holding `lease` has ended, and its private desk is held
    /// because the session refuses to lock under `privacy.desk =
    /// "required"` (`refused`); it never gives the slot up for it. `false`
    /// clears it. A Deck that finds the slot taken reads it with
    /// [`Self::holder_lock_refused`] to say why the host is busy.
    ///
    /// # Errors
    ///
    /// [`SessionAdmissionError::ForeignLease`] for a lease that does not
    /// hold the slot, or [`SessionAdmissionError::LockPoisoned`].
    pub fn set_lock_refused(
        &self,
        lease: &SessionAdmissionLease,
        refused: bool,
    ) -> Result<(), SessionAdmissionError> {
        self.gate
            .lock()
            .map_err(|_| SessionAdmissionError::LockPoisoned)?
            .set_lock_refused(lease, refused)
    }

    /// Whether the slot is held by a session whose private desk waits for a
    /// lock it refuses ([`Self::set_lock_refused`]).
    #[must_use]
    pub fn holder_lock_refused(&self) -> bool {
        self.gate
            .lock()
            .is_ok_and(|gate| gate.active_token.is_some() && gate.yielding == Yield::LockRefused)
    }

    /// The session holding `lease` serves a Deck authenticated as `account`
    /// (the canonical principal), over the transport's `carrier` when a
    /// newcomer may ask the transport about that Deck ([`ClaimStep::Prove`]).
    ///
    /// # Errors
    ///
    /// [`SessionAdmissionError::ForeignLease`] for a lease that does not
    /// hold the slot, or [`SessionAdmissionError::LockPoisoned`].
    pub fn record_holder(
        &self,
        lease: &SessionAdmissionLease,
        account: &str,
        carrier: Option<u64>,
    ) -> Result<(), SessionAdmissionError> {
        self.gate
            .lock()
            .map_err(|_| SessionAdmissionError::LockPoisoned)?
            .record_holder(lease, account, carrier)
    }

    /// The Deck of the session holding `lease` has left, however its stream
    /// ended; the session is tearing down and gives the slot up when it
    /// completes. A newcomer waits for that ([`DEPARTURE_WAIT`]) rather
    /// than being told the host is busy.
    ///
    /// # Errors
    ///
    /// [`SessionAdmissionError::ForeignLease`] for a lease that does not
    /// hold the slot, or [`SessionAdmissionError::LockPoisoned`].
    pub fn mark_departed(
        &self,
        lease: &SessionAdmissionLease,
    ) -> Result<(), SessionAdmissionError> {
        self.gate
            .lock()
            .map_err(|_| SessionAdmissionError::LockPoisoned)?
            .mark_departed(lease)
    }

    /// One step of an authenticated newcomer's `claim` at its monotonic
    /// time `now` (any origin, the same for every step of one claim): the
    /// slot when it is free; otherwise wait for a holder whose Deck has
    /// left or that offered its slot (asking it for the slot), ask the
    /// transport about a holder's Deck of the same account, or refuse.
    /// A Pier repeats it after [`CLAIM_POLL`] while it says
    /// [`ClaimStep::Wait`].
    #[must_use]
    pub fn claim(&self, claim: &mut SlotClaim, now: Duration) -> ClaimStep {
        match self.gate.lock() {
            Ok(mut gate) => gate.claim(claim, now),
            Err(_) => ClaimStep::Refused(ClaimRefusal::Gate(SessionAdmissionError::LockPoisoned)),
        }
    }
}

/// Why a fresh sign-in that authenticated could not take over the desktop a
/// disconnected Deck left waiting for its resume. The Deck is told why in
/// words that neither blame the password nor name the desktop's owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachedTakeoverRefusal {
    /// The waiting desktop belongs to another user.
    AnotherUsersDesktop,
    /// The waiting desktop did not answer the hand-over in time.
    OwnerDidNotAnswer,
}

impl DetachedTakeoverRefusal {
    /// What the Deck shows (a close reason: at most 120 bytes).
    #[must_use]
    pub const fn deck_reason(self) -> &'static str {
        match self {
            Self::AnotherUsersDesktop => {
                "Another user's remote desktop is waiting for its owner to reconnect; try again later."
            }
            Self::OwnerDidNotAnswer => {
                "The remote desktop on this host is still finishing its last connection; try again in a moment."
            }
        }
    }

    /// Stable token for logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::AnotherUsersDesktop => "another_users_desktop",
            Self::OwnerDidNotAnswer => "owner_did_not_answer",
        }
    }
}

/// Why a Pier refused an authenticated newcomer because another session
/// holds its desktop: the host is busy, the credentials were fine.
///
/// A Deck reads these words back ([`Self::from_reason`]) to say "Another
/// session is already using ‹host›" rather than a closed connection or a
/// failed sign-in, so a Pier sends [`Self::deck_reason`] as it is. The words
/// are the ones each Pier sent before they were shared, so a Deck recognises
/// those Piers too; never reword one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopBusyRefusal {
    /// Another Deck holds the Linux Pier's capacity-one session slot.
    AnotherDeckAttached,
    /// Another session owns the account's persistent Linux desktop.
    PersistentSessionOwned,
    /// Another authenticated session owns the Windows display until it
    /// disconnects and its resume window expires.
    WindowsDisplayOwned,
    /// A live Deck signed in as the same user holds the Windows display.
    WindowsSameUserAttached,
}

impl DesktopBusyRefusal {
    /// Every busy refusal.
    pub const ALL: [Self; 4] = [
        Self::AnotherDeckAttached,
        Self::PersistentSessionOwned,
        Self::WindowsDisplayOwned,
        Self::WindowsSameUserAttached,
    ];

    /// What the Pier tells the Deck. The Linux reasons travel as a close
    /// reason (at most 120 bytes); the Windows ones in an `auth_result`.
    #[must_use]
    pub const fn deck_reason(self) -> &'static str {
        match self {
            Self::AnotherDeckAttached => {
                "shared display is busy: another Deck is attached to this desktop"
            }
            Self::PersistentSessionOwned => {
                "another session owns this desktop; retry after it disconnects"
            }
            Self::WindowsDisplayOwned => {
                "The Windows display is already owned by another authenticated session. It is \
                 released when that session disconnects and its resume window \
                 (auth.reconnect_window_secs) expires."
            }
            Self::WindowsSameUserAttached => {
                "The Windows display is in use by another Deck signed in as this user. \
                 Disconnect it first."
            }
        }
    }

    /// The stable reason class the Pier records the refusal with
    /// (`SESSION_AUTH_FAIL`, stage `desktop`): the credentials were right,
    /// and the sign-in got no desktop because it was busy (ADR 0025 §11).
    #[must_use]
    pub const fn reason_class(self) -> &'static str {
        match self {
            Self::AnotherDeckAttached => "session_busy",
            Self::PersistentSessionOwned => "desktop_busy",
            Self::WindowsDisplayOwned => "display_owned",
            Self::WindowsSameUserAttached => "same_user_attached",
        }
    }

    /// The busy refusal a host's reason states, wherever a Deck's transport
    /// placed it in the text. `None` for any other reason.
    #[must_use]
    pub fn from_reason(reason: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|refusal| reason.contains(refusal.deck_reason()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(text: &str) -> IpAddr {
        text.parse().expect("address")
    }

    #[test]
    fn only_a_holder_that_offered_gives_its_slot_to_an_authenticated_deck() {
        let runtime = SessionAdmissionRuntime::new();
        let lease = runtime.admit_new().expect("first session");
        // A session being served, or a private desk waiting for its lock:
        // busy.
        assert!(!runtime.request_yield());
        assert!(!runtime.yield_requested(&lease));

        runtime.offer_yield(&lease, true).expect("offered");
        assert!(!runtime.yield_requested(&lease));
        assert!(runtime.request_yield());
        assert!(runtime.yield_requested(&lease));
        // The slot is given up only when the holder completes.
        assert_eq!(
            runtime.admit_new().err(),
            Some(SessionAdmissionError::SessionAlreadyActive)
        );
        runtime.complete(&lease).expect("completed");
        let next = runtime.admit_new().expect("the waiting Deck");
        assert!(!runtime.request_yield());
        assert!(!runtime.yield_requested(&lease));

        // A withdrawn offer is busy again.
        runtime.offer_yield(&next, true).expect("offered");
        runtime.offer_yield(&next, false).expect("withdrawn");
        assert!(!runtime.request_yield());
        assert_eq!(
            runtime.offer_yield(&lease, true).err(),
            Some(SessionAdmissionError::ForeignLease)
        );
    }

    #[test]
    fn a_slot_held_for_a_refused_lock_is_never_given_up_and_says_why() {
        let runtime = SessionAdmissionRuntime::new();
        let lease = runtime.admit_new().expect("first session");
        assert!(!runtime.holder_lock_refused());
        runtime.set_lock_refused(&lease, true).expect("held");
        assert!(runtime.holder_lock_refused());
        assert!(!runtime.request_yield());
        assert!(!runtime.yield_requested(&lease));
        assert_eq!(
            runtime.admit_new().err(),
            Some(SessionAdmissionError::SessionAlreadyActive)
        );
        // It locked: busy for the ordinary reason until the slot is free.
        runtime.set_lock_refused(&lease, false).expect("cleared");
        assert!(!runtime.holder_lock_refused());
        runtime.set_lock_refused(&lease, true).expect("held again");
        runtime.complete(&lease).expect("completed");
        assert!(!runtime.holder_lock_refused());
        let _next = runtime.admit_new().expect("the next Deck");
        assert!(!runtime.holder_lock_refused());
        assert_eq!(
            runtime.set_lock_refused(&lease, true).err(),
            Some(SessionAdmissionError::ForeignLease)
        );
    }

    #[test]
    fn a_deck_that_left_never_blocks_a_newcomer_it_waits_for_the_teardown() {
        let runtime = SessionAdmissionRuntime::new();
        let lease = runtime.admit_new().expect("first session");
        runtime
            .record_holder(&lease, "uid:501", Some(7))
            .expect("holder");
        runtime.mark_departed(&lease).expect("departed");
        // Any account: nobody is using the host, so nothing is proven.
        let mut claim = SlotClaim::new("uid:502");
        let at = Duration::from_millis;
        assert!(matches!(runtime.claim(&mut claim, at(0)), ClaimStep::Wait));
        assert!(matches!(
            runtime.claim(&mut claim, at(4_900)),
            ClaimStep::Wait
        ));
        runtime.complete(&lease).expect("teardown done");
        assert!(matches!(
            runtime.claim(&mut claim, at(4_950)),
            ClaimStep::Admitted(_)
        ));

        // A teardown that outlasts the bound is said as it is: not busy.
        let runtime = SessionAdmissionRuntime::new();
        let lease = runtime.admit_new().expect("first session");
        runtime.mark_departed(&lease).expect("departed");
        let mut claim = SlotClaim::new("uid:501");
        assert!(matches!(
            runtime.claim(&mut claim, at(100)),
            ClaimStep::Wait
        ));
        assert!(matches!(
            runtime.claim(&mut claim, at(100) + DEPARTURE_WAIT),
            ClaimStep::Refused(ClaimRefusal::StillEnding)
        ));
    }

    #[test]
    fn only_the_same_accounts_deck_is_proven_and_only_a_gone_one_is_waited_for() {
        let at = Duration::from_millis;
        let runtime = SessionAdmissionRuntime::new();
        let lease = runtime.admit_new().expect("first session");
        runtime
            .record_holder(&lease, "uid:501", Some(7))
            .expect("holder");

        // Another account's attached Deck is never probed or taken over.
        let mut other = SlotClaim::new("uid:502");
        assert!(matches!(
            runtime.claim(&mut other, at(0)),
            ClaimStep::Refused(ClaimRefusal::Busy)
        ));

        // The same account: its Deck is proven first. A live one keeps the
        // host, and is asked about once.
        let mut alive = SlotClaim::new("uid:501");
        assert!(matches!(
            runtime.claim(&mut alive, at(0)),
            ClaimStep::Prove { carrier: 7 }
        ));
        alive.proved(IncumbentProof::Alive, at(3_000));
        assert!(matches!(
            runtime.claim(&mut alive, at(3_000)),
            ClaimStep::Refused(ClaimRefusal::Busy)
        ));
        let mut unknown = SlotClaim::new("uid:501");
        assert!(matches!(
            runtime.claim(&mut unknown, at(0)),
            ClaimStep::Prove { .. }
        ));
        unknown.proved(IncumbentProof::Unknown, at(3_000));
        assert!(matches!(
            runtime.claim(&mut unknown, at(3_000)),
            ClaimStep::Refused(ClaimRefusal::Busy)
        ));

        // A gone one: wait for the teardown, even before the holder noticed.
        let mut gone = SlotClaim::new("uid:501");
        assert!(matches!(
            runtime.claim(&mut gone, at(0)),
            ClaimStep::Prove { .. }
        ));
        gone.proved(IncumbentProof::Gone, at(3_000));
        assert!(matches!(
            runtime.claim(&mut gone, at(3_100)),
            ClaimStep::Wait
        ));
        runtime.mark_departed(&lease).expect("noticed");
        assert!(matches!(
            runtime.claim(&mut gone, at(7_900)),
            ClaimStep::Wait
        ));
        assert!(matches!(
            runtime.claim(&mut gone, at(8_000)),
            ClaimStep::Refused(ClaimRefusal::StillEnding)
        ));
        runtime.complete(&lease).expect("done");
        assert!(matches!(
            runtime.claim(&mut gone, at(8_100)),
            ClaimStep::Admitted(_)
        ));
    }

    #[test]
    fn a_holder_without_a_carrier_or_account_is_busy_and_a_new_holder_starts_over() {
        let at = Duration::from_millis;
        let runtime = SessionAdmissionRuntime::new();
        let lease = runtime.admit_new().expect("first session");
        let mut claim = SlotClaim::new("uid:501");
        assert!(matches!(
            runtime.claim(&mut claim, at(0)),
            ClaimStep::Refused(ClaimRefusal::Busy)
        ));
        runtime
            .record_holder(&lease, "uid:501", None)
            .expect("holder");
        assert!(matches!(
            runtime.claim(&mut SlotClaim::new("uid:501"), at(0)),
            ClaimStep::Refused(ClaimRefusal::Busy)
        ));

        // Proven gone, then the slot went to somebody else: that holder is
        // judged afresh, not waited for.
        runtime
            .record_holder(&lease, "uid:501", Some(9))
            .expect("holder");
        let mut claim = SlotClaim::new("uid:501");
        assert!(matches!(
            runtime.claim(&mut claim, at(0)),
            ClaimStep::Prove { carrier: 9 }
        ));
        claim.proved(IncumbentProof::Gone, at(3_000));
        runtime.complete(&lease).expect("done");
        let next = runtime.admit_new().expect("another Deck was quicker");
        runtime
            .record_holder(&next, "uid:502", Some(10))
            .expect("holder");
        assert!(matches!(
            runtime.claim(&mut claim, at(3_200)),
            ClaimStep::Refused(ClaimRefusal::Busy)
        ));
        assert_eq!(
            runtime.record_holder(&lease, "uid:501", None).err(),
            Some(SessionAdmissionError::ForeignLease)
        );
        assert_eq!(
            runtime.mark_departed(&lease).err(),
            Some(SessionAdmissionError::ForeignLease)
        );
    }

    #[test]
    fn a_claim_asks_a_holder_that_offered_its_slot_and_honours_a_refused_lock() {
        let at = Duration::from_millis;
        let runtime = SessionAdmissionRuntime::new();
        let lease = runtime.admit_new().expect("first session");
        runtime.mark_departed(&lease).expect("departed");
        runtime.offer_yield(&lease, true).expect("offered");
        let mut claim = SlotClaim::new("uid:502");
        assert!(matches!(runtime.claim(&mut claim, at(0)), ClaimStep::Wait));
        assert!(runtime.yield_requested(&lease));
        assert!(matches!(
            runtime.claim(&mut claim, YIELD_WAIT.saturating_sub(at(1))),
            ClaimStep::Wait
        ));
        assert!(matches!(
            runtime.claim(&mut claim, at(0) + YIELD_WAIT),
            ClaimStep::Refused(ClaimRefusal::StillEnding)
        ));

        runtime.set_lock_refused(&lease, true).expect("held");
        assert!(matches!(
            runtime.claim(&mut SlotClaim::new("uid:501"), at(0)),
            ClaimStep::Refused(ClaimRefusal::LockRefused)
        ));
    }

    #[test]
    fn a_proof_travels_as_snake_case_words() {
        for (proof, word) in [
            (IncumbentProof::Alive, "\"alive\""),
            (IncumbentProof::Gone, "\"gone\""),
            (IncumbentProof::Unknown, "\"unknown\""),
        ] {
            assert_eq!(serde_json::to_string(&proof).expect("encode"), word);
            assert_eq!(proof.token(), word.trim_matches('"'));
        }
    }

    #[test]
    fn a_third_connection_from_one_source_is_refused_and_others_still_enter() {
        let admission = Arc::new(PreauthAdmission::default());
        let first = admission.try_enter(address("203.0.113.7")).expect("first");
        let _second = admission.try_enter(address("203.0.113.7")).expect("second");
        assert_eq!(
            admission.try_enter(address("203.0.113.7")).err(),
            Some(PreauthRefusal::SourceBusy)
        );
        let _other = admission
            .try_enter(address("203.0.113.8"))
            .expect("another source");
        drop(first);
        let _again = admission
            .try_enter(address("203.0.113.7"))
            .expect("place given back");
        assert_eq!(admission.held(), 3);
    }

    #[test]
    fn an_ipv6_64_is_one_source_and_a_mapped_ipv4_is_its_ipv4() {
        let admission = Arc::new(PreauthAdmission::default());
        let _a = admission.try_enter(address("2001:db8:1:2::1")).expect("a");
        let _b = admission
            .try_enter(address("2001:db8:1:2:ffff:ffff:ffff:ffff"))
            .expect("b");
        assert_eq!(
            admission.try_enter(address("2001:db8:1:2::99")).err(),
            Some(PreauthRefusal::SourceBusy)
        );
        let _neighbour = admission
            .try_enter(address("2001:db8:1:3::1"))
            .expect("next /64");

        let _v4 = admission.try_enter(address("198.51.100.4")).expect("v4");
        let _mapped = admission
            .try_enter(address("::ffff:198.51.100.4"))
            .expect("mapped");
        assert_eq!(
            admission.try_enter(address("198.51.100.4")).err(),
            Some(PreauthRefusal::SourceBusy)
        );
    }

    #[test]
    fn the_capacity_holds_across_sources() {
        let admission = Arc::new(PreauthAdmission::default());
        let held = (0..PREAUTH_CAPACITY)
            .map(|index| {
                admission
                    .try_enter(IpAddr::from([
                        198,
                        51,
                        100,
                        u8::try_from(index).expect("index"),
                    ]))
                    .expect("place")
            })
            .collect::<Vec<_>>();
        assert_eq!(
            admission.try_enter(address("203.0.113.200")).err(),
            Some(PreauthRefusal::Full)
        );
        drop(held);
        assert_eq!(admission.held(), 0);
    }

    #[test]
    fn unproved_addresses_prove_themselves_once_a_source_or_half_the_pier_is_busy() {
        let admission = Arc::new(PreauthAdmission::default());
        let victim = address("203.0.113.7");
        let forged = admission
            .try_enter_unproved(victim, false)
            .expect("an idle Pier costs no round trip");
        for same_source in [victim, address("::ffff:203.0.113.7")] {
            assert_eq!(
                admission.try_enter_unproved(same_source, false).err(),
                Some(PreauthRefusal::AddressUnproved)
            );
        }
        let proved = admission
            .try_enter_unproved(victim, true)
            .expect("a Deck that answered the Retry takes its second place");
        drop(proved);

        let held = (2..=PREAUTH_CAPACITY / 2)
            .map(|index| {
                admission
                    .try_enter_unproved(
                        IpAddr::from([198, 51, 100, u8::try_from(index).expect("index")]),
                        false,
                    )
                    .expect("place")
            })
            .collect::<Vec<_>>();
        assert_eq!(admission.held(), PREAUTH_CAPACITY / 2);
        assert_eq!(
            admission
                .try_enter_unproved(address("203.0.113.8"), false)
                .err(),
            Some(PreauthRefusal::AddressUnproved),
            "forged sources hold at most half the places"
        );
        assert!(
            admission
                .try_enter_unproved(address("203.0.113.8"), true)
                .is_ok()
        );
        drop((forged, held));
        assert_eq!(admission.held(), 0);
    }

    #[test]
    fn handshake_bounds_are_derived_from_one_another() {
        assert_eq!(APPLICATION_HANDSHAKE_TIMEOUT, Duration::from_secs(90));
        assert!(CREDENTIAL_CHECK_TIMEOUT < AUTH_RESPONSE_TIMEOUT);
    }

    #[test]
    fn enforces_capacity_one_until_completion() {
        let runtime = SessionAdmissionRuntime::new();
        let lease = runtime.admit_new().expect("first lease");

        assert_eq!(
            runtime.admit_new().expect_err("second lease"),
            SessionAdmissionError::SessionAlreadyActive
        );
        runtime.complete(&lease).expect("release first lease");
        assert!(runtime.admit_new().is_ok());
    }

    #[test]
    fn reconnect_hold_is_bounded_and_resumable_at_deadline() {
        let runtime = SessionAdmissionRuntime::new();
        let mut lease = runtime.admit_new().expect("lease");

        runtime
            .hold_for_reconnect(&mut lease, 100, 100 + MAX_RECONNECT_HOLD_SECONDS)
            .expect("maximum hold");
        assert!(lease.is_reconnect_hold());
        runtime
            .resume(&mut lease, 100 + MAX_RECONNECT_HOLD_SECONDS)
            .expect("deadline is inclusive");
        assert!(!lease.is_reconnect_hold());
    }

    #[test]
    fn rejects_expired_and_overlong_holds() {
        let runtime = SessionAdmissionRuntime::new();
        let mut lease = runtime.admit_new().expect("lease");

        assert_eq!(
            runtime.hold_for_reconnect(&mut lease, 10, 9),
            Err(SessionAdmissionError::ReconnectHoldExpired)
        );
        assert_eq!(
            runtime.hold_for_reconnect(&mut lease, 10, 10 + MAX_RECONNECT_HOLD_SECONDS + 1),
            Err(SessionAdmissionError::ReconnectHoldOutOfRange)
        );
    }

    #[test]
    fn foreign_lease_cannot_release_or_resume_another_gate() {
        let first = SessionAdmissionRuntime::new();
        let second = SessionAdmissionRuntime::new();
        let mut lease = first.admit_new().expect("first lease");

        assert_eq!(
            second.resume(&mut lease, 0),
            Err(SessionAdmissionError::ForeignLease)
        );
        assert_eq!(
            second.complete(&lease),
            Err(SessionAdmissionError::ForeignLease)
        );
    }

    #[test]
    fn a_refused_takeover_is_explained_without_blaming_the_password() {
        for refusal in [
            DetachedTakeoverRefusal::AnotherUsersDesktop,
            DetachedTakeoverRefusal::OwnerDidNotAnswer,
        ] {
            let reason = refusal.deck_reason();
            assert!(reason.len() <= 120, "{reason}");
            let lower = reason.to_ascii_lowercase();
            assert!(
                !lower.contains("auth") && !lower.contains("password"),
                "{reason}"
            );
        }
        assert!(
            DetachedTakeoverRefusal::AnotherUsersDesktop
                .deck_reason()
                .contains("Another user's remote desktop is waiting")
        );
    }

    #[test]
    fn a_paired_peer_reads_the_claim_decision_without_changing_the_gate() {
        let runtime = SessionAdmissionRuntime::new();
        assert_eq!(runtime.observe_use(), PierUse::Free);
        // Reading is not claiming: the slot is still there to take.
        let lease = runtime.admit_new().expect("still free after the reading");
        runtime
            .record_holder(&lease, "uid:501", Some(7))
            .expect("recorded");
        // An attached Deck: the stranger's claim is `Busy`, so in use, and
        // asking again changes nothing (no proof was asked, no slot yielded).
        for _ in 0..3 {
            assert_eq!(runtime.observe_use(), PierUse::InUse);
        }
        // A desk waiting for its lock that offered the slot is not in use,
        // and the reading is not a request for it.
        runtime.offer_yield(&lease, true).expect("offered");
        assert_eq!(runtime.observe_use(), PierUse::Free);
        assert!(!runtime.yield_requested(&lease));
        runtime.offer_yield(&lease, false).expect("withdrawn");
        runtime.set_lock_refused(&lease, true).expect("held");
        assert_eq!(runtime.observe_use(), PierUse::InUse);
        runtime.set_lock_refused(&lease, false).expect("released");
        // A Deck that has left: the session is ending, nobody uses it.
        runtime.mark_departed(&lease).expect("left");
        assert_eq!(runtime.observe_use(), PierUse::Free);
        runtime.complete(&lease).expect("done");
        assert_eq!(runtime.observe_use(), PierUse::Free);
    }

    #[test]
    fn a_busy_refusal_is_read_back_from_where_a_deck_finds_it() {
        for refusal in DesktopBusyRefusal::ALL {
            let reason = refusal.deck_reason();
            // A Linux close reason, as a Deck's transport words it.
            let closed = format!("host closed the connection during setup: {reason}");
            assert_eq!(
                DesktopBusyRefusal::from_reason(&closed),
                Some(refusal),
                "{reason}"
            );
            assert!(
                !reason.to_ascii_lowercase().contains("password"),
                "{reason}"
            );
        }
        for refusal in [
            DesktopBusyRefusal::AnotherDeckAttached,
            DesktopBusyRefusal::PersistentSessionOwned,
        ] {
            assert!(refusal.deck_reason().len() <= 120, "{refusal:?}");
        }
        for other in [
            "",
            "Authentication failed",
            DetachedTakeoverRefusal::OwnerDidNotAnswer.deck_reason(),
            "shared display is busy",
        ] {
            assert_eq!(DesktopBusyRefusal::from_reason(other), None, "{other}");
        }
    }
}
