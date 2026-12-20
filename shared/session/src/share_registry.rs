// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The share registry: every rule of sharing one display through a paired
//! broker (ADR 0037) that is not a socket or a queue.
//!
//! A Pier or a Deck-side test adds only its sockets. The calls, in the order a
//! Pier makes them:
//!
//! 1. **Offer.** After the session is set up, [`decide_share_availability`]
//!    (inputs: the paired broker from
//!    [`PairedPeerBook::paired_broker`](crate::paired_status::PairedPeerBook::paired_broker),
//!    the fingerprint the Deck named,
//!    [`ViaBrokerNote::via_fingerprint`](crate::paired_status::ViaBrokerNote::via_fingerprint),
//!    the session's source address and the administrator's
//!    [`SharingPolicy`]) says what the Deck shows; send
//!    [`ShareAvailability::message`]. Decide again when the policy or the
//!    pairing changes.
//! 2. **Start.** A `share_start` is answered by [`ShareRegistry::start`]:
//!    [`StartedShare::message`] or [`ShareRefusal::message`].
//! 3. **Attach.** A connection that stated `LanePurpose::Share` is read for
//!    its first record only, then handed to [`ShareRegistry::attach`]. A
//!    refusal is silent: close without a word after
//!    [`ShareAttachRefusal::remaining_hold`]. An [`ShareAttachment`] is held
//!    for as long as the connection serves the share.
//! 4. **End.** Every end condition is one call that returns the
//!    [`ShareEnded`] shares: the Pier closes each one's share connection,
//!    removes it from its fan-out and sends [`ShareEnded::message`] to the Deck.
//!    [`ShareRegistry::stop`] (Stop sharing), [`ShareRegistry::end_session`]
//!    (sign-out, lock, disconnect, the session ending),
//!    [`ShareRegistry::retain_monitors`] and [`ShareRegistry::end_monitor`]
//!    (a monitor left), [`ShareRegistry::apply_policy`] (the administrator
//!    blocked sharing) and [`ShareRegistry::reconcile_broker`] (the broker is
//!    no longer the paired one).
//!
//! The registry is in memory and per process: a Pier that restarts forgets
//! its shares, which is the right end of a share. It never logs a token or a
//! whole share id; log [`ShareId::log_token`].

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use arcen_protocol::share::{
    SHARE_ID_BYTES, SHARE_REFUSED, ShareAttachMsg, ShareAvailableMsg, ShareEndReason,
    ShareEndedMsg, ShareId, ShareRefusedMsg, ShareStartedMsg,
};

use crate::paired_status::{ANSWER_FLOOR, PairedBrokerRef, PairedPeerBook, PairedPeerStore};
pub use crate::pier_config::SharingPolicy;

/// Shares one Pier keeps live at once, across sessions and monitors.
pub const MAX_LIVE_SHARES: usize = 16;

/// What a Deck is told when the administrator has blocked sharing.
pub const BLOCKED_REASON: &str = "This computer's administrator has turned sharing off.";

/// The least time a Pier spends on a share connection before it closes it
/// without a word: the ADR 0033 floor, so a refusal and a success are not
/// told apart by timing.
pub const ATTACH_REFUSAL_FLOOR: Duration = ANSWER_FLOOR;

/// The longest a Pier waits for the first record of a share connection.
pub const ATTACH_RECORD_WAIT: Duration = Duration::from_secs(5);

/// Whatever the Pier calls one session: a generation or a counter, unique for
/// as long as the Pier runs. Shares are bound to it.
pub type SessionKey = u64;

/// What the Share button does (ADR 0037 item 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareAvailability {
    /// Offered: a broker is paired, this session came through it, sharing is allowed.
    Offered,
    /// Shown disabled with [`BLOCKED_REASON`]: the conditions hold but the
    /// administrator has blocked sharing.
    Blocked,
    /// Hidden: no broker is paired, or this session did not come through it.
    Hidden,
}

impl ShareAvailability {
    /// The `share_available` message to send.
    #[must_use]
    pub fn message(self) -> ShareAvailableMsg {
        match self {
            Self::Offered => ShareAvailableMsg::offered(),
            Self::Blocked => ShareAvailableMsg::unavailable(Some(BLOCKED_REASON.to_owned())),
            Self::Hidden => ShareAvailableMsg::unavailable(None),
        }
    }
}

/// What [`decide_share_availability`] reads.
#[derive(Debug, Clone, Copy)]
pub struct ShareAvailabilityInput<'a> {
    /// The paired broker (`PairedPeerBook::paired_broker`).
    pub paired: Option<&'a PairedBrokerRef>,
    /// The fingerprint this session's Deck named (`ViaBrokerNote::via_fingerprint`).
    pub via_fingerprint: Option<&'a str>,
    /// The address the session came from.
    pub session_source: IpAddr,
    /// The administrator's `sharing` key.
    pub policy: SharingPolicy,
}

/// Whether the Deck shows the Share button (ADR 0037 item 1): a broker is
/// paired, this session came through that broker and from the address the
/// pairing came from, and the administrator has not blocked sharing.
#[must_use]
pub fn decide_share_availability(input: &ShareAvailabilityInput<'_>) -> ShareAvailability {
    let through_paired_broker = input.paired.is_some_and(|paired| {
        input.via_fingerprint == Some(paired.fingerprint.as_str())
            && same_address(paired.source, input.session_source)
    });
    match (through_paired_broker, input.policy) {
        (false, _) => ShareAvailability::Hidden,
        (true, SharingPolicy::Blocked) => ShareAvailability::Blocked,
        (true, SharingPolicy::Allowed) => ShareAvailability::Offered,
    }
}

fn same_address(left: IpAddr, right: IpAddr) -> bool {
    left.to_canonical() == right.to_canonical()
}

/// Why a `share_start` was refused. The words go to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareRefusal {
    /// Sharing is not offered to this session.
    Unavailable,
    /// The administrator has blocked sharing.
    Blocked,
    /// The monitor is not served in this session.
    MonitorNotServed,
    /// The monitor is already shared.
    AlreadyShared,
    /// The Pier holds [`MAX_LIVE_SHARES`].
    TooMany,
    /// The Pier could not make an id.
    NoEntropy,
}

impl ShareRefusal {
    /// The reason in words.
    #[must_use]
    pub const fn words(self) -> &'static str {
        match self {
            Self::Unavailable => "Sharing is not available in this session.",
            Self::Blocked => BLOCKED_REASON,
            Self::MonitorNotServed => "That display is not part of this session.",
            Self::AlreadyShared => "That display is already being shared.",
            Self::TooMany => "This computer is already sharing as many displays as it can.",
            Self::NoEntropy => "Sharing could not be started. Try again.",
        }
    }

    /// Stable log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::Blocked => "blocked",
            Self::MonitorNotServed => "monitor_not_served",
            Self::AlreadyShared => "already_shared",
            Self::TooMany => "too_many",
            Self::NoEntropy => "no_entropy",
        }
    }

    /// The `share_refused` message to send.
    #[must_use]
    pub fn message(self) -> ShareRefusedMsg {
        ShareRefusedMsg {
            msg_type: SHARE_REFUSED.to_owned(),
            reason: self.words().to_owned(),
            session_monitor_id: None,
        }
    }
}

/// A share the registry made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedShare {
    pub share_id: ShareId,
    pub session_monitor_id: u16,
}

impl StartedShare {
    /// The `share_started` message to send.
    #[must_use]
    pub fn message(&self) -> ShareStartedMsg {
        ShareStartedMsg::new(self.share_id.clone(), self.session_monitor_id)
    }
}

/// A share that ended. The Pier closes its share connection, removes it from
/// its fan-out and sends [`Self::message`] to the Deck.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareEnded {
    pub share_id: ShareId,
    pub session: SessionKey,
    pub session_monitor_id: u16,
    pub reason: ShareEndReason,
    /// Whether a connection was attached when it ended.
    pub was_attached: bool,
}

impl ShareEnded {
    /// The `share_ended` message to send.
    #[must_use]
    pub fn message(&self) -> ShareEndedMsg {
        ShareEndedMsg::new(self.share_id.clone(), self.reason)
    }
}

/// Why a share connection was refused. Never sent: the Pier closes without a
/// word after [`Self::remaining_hold`]. The token is for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareAttachRefusal {
    /// The first record is not a `share_attach`, or its token is not the
    /// paired broker's valid token (or the broker is not this share's).
    Token,
    /// The connection is not from the address the session came from.
    Address,
    /// The share is not live.
    NotLive,
    /// Another connection is attached to the share.
    AlreadyAttached,
}

impl ShareAttachRefusal {
    /// Stable log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Token => "token",
            Self::Address => "address",
            Self::NotLive => "not_live",
            Self::AlreadyAttached => "already_attached",
        }
    }

    /// How much longer a Pier waits before it closes, `elapsed` after it read
    /// the first record ([`ATTACH_REFUSAL_FLOOR`]).
    #[must_use]
    pub fn remaining_hold(elapsed: Duration) -> Duration {
        ATTACH_REFUSAL_FLOOR.saturating_sub(elapsed)
    }
}

#[derive(Debug)]
struct Share {
    session: SessionKey,
    monitor: u16,
    /// The broker the share is bound to (its certificate fingerprint).
    broker: String,
    /// The address the session came from, the only one served.
    source: IpAddr,
    /// The generation of the attachment holding the share, if any.
    attached: Option<u64>,
    ended: Arc<EndFlag>,
}

#[derive(Debug, Default)]
struct EndFlag(Mutex<Option<ShareEndReason>>);

#[derive(Debug, Default)]
struct Inner {
    shares: HashMap<ShareId, Share>,
    next_attachment: u64,
}

/// The shares a Pier holds live. Cheap to clone: clones share one registry.
#[derive(Debug, Clone, Default)]
pub struct ShareRegistry {
    inner: Arc<Mutex<Inner>>,
}

impl ShareRegistry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Live shares.
    #[must_use]
    pub fn live_count(&self) -> usize {
        self.lock().shares.len()
    }

    /// Whether `share_id` is live.
    #[must_use]
    pub fn is_live(&self, share_id: &ShareId) -> bool {
        self.lock().shares.contains_key(share_id)
    }

    /// The live share of `session`'s monitor, if any.
    #[must_use]
    pub fn share_of(&self, session: SessionKey, session_monitor_id: u16) -> Option<ShareId> {
        self.lock()
            .shares
            .iter()
            .find(|(_, share)| share.session == session && share.monitor == session_monitor_id)
            .map(|(id, _)| id.clone())
    }

    /// Answers a `share_start` of `session_monitor_id` in `session`.
    /// `served_monitors` are the session monitors the Pier is serving now.
    /// The share is bound to the session, the monitor and the paired broker
    /// (and the address the session came from) in `availability`.
    ///
    /// # Errors
    ///
    /// [`ShareRefusal`]: send its [`ShareRefusal::message`].
    pub fn start(
        &self,
        session: SessionKey,
        availability: &ShareAvailabilityInput<'_>,
        session_monitor_id: u16,
        served_monitors: &[u16],
    ) -> Result<StartedShare, ShareRefusal> {
        let paired = match decide_share_availability(availability) {
            ShareAvailability::Offered => availability.paired.ok_or(ShareRefusal::Unavailable)?,
            ShareAvailability::Blocked => return Err(ShareRefusal::Blocked),
            ShareAvailability::Hidden => return Err(ShareRefusal::Unavailable),
        };
        if !served_monitors.contains(&session_monitor_id) {
            return Err(ShareRefusal::MonitorNotServed);
        }
        let mut inner = self.lock();
        if inner
            .shares
            .values()
            .any(|share| share.session == session && share.monitor == session_monitor_id)
        {
            return Err(ShareRefusal::AlreadyShared);
        }
        if inner.shares.len() >= MAX_LIVE_SHARES {
            return Err(ShareRefusal::TooMany);
        }
        let mut bytes = [0u8; SHARE_ID_BYTES];
        getrandom::getrandom(&mut bytes).map_err(|_| ShareRefusal::NoEntropy)?;
        let share_id = ShareId::from_bytes(&bytes);
        if inner.shares.contains_key(&share_id) {
            return Err(ShareRefusal::NoEntropy);
        }
        inner.shares.insert(
            share_id.clone(),
            Share {
                session,
                monitor: session_monitor_id,
                broker: paired.fingerprint.clone(),
                source: availability.session_source,
                attached: None,
                ended: Arc::default(),
            },
        );
        Ok(StartedShare {
            share_id,
            session_monitor_id,
        })
    }

    /// Admits a share connection: `first_record` is the text it opened with,
    /// `source` the address it came from. Checked in this order, and refused
    /// at the first that fails: the token is the paired broker's valid ADR 0033
    /// token (constant time, hashed, unexpired, unrevoked), the address is the
    /// one the session came from, the share is live, no other connection is
    /// attached to it.
    ///
    /// # Errors
    ///
    /// [`ShareAttachRefusal`]: close without a word after
    /// [`ShareAttachRefusal::remaining_hold`].
    pub fn attach<S: PairedPeerStore>(
        &self,
        first_record: &str,
        source: IpAddr,
        book: &PairedPeerBook<S>,
        now: u64,
    ) -> Result<ShareAttachment, ShareAttachRefusal> {
        let attach = ShareAttachMsg::read(first_record).ok_or(ShareAttachRefusal::Token)?;
        // Both reads of the book are made before either is looked at, so the
        // work does not say which failed.
        let token_valid = book.is_paired_broker_token(&attach.status_token, now);
        let paired = book.paired_broker();
        // 1. The token is the paired broker's own.
        if !token_valid {
            return Err(ShareAttachRefusal::Token);
        }
        // 2. The connection comes from the address the broker paired from
        // (every share is offered only to a session from that address).
        if paired
            .as_ref()
            .is_none_or(|paired| !same_address(paired.source, source))
        {
            return Err(ShareAttachRefusal::Address);
        }
        let mut inner = self.lock();
        let generation = inner.next_attachment.wrapping_add(1);
        // 3. The share is live.
        let Some(share) = inner.shares.get_mut(&attach.share_id) else {
            return Err(ShareAttachRefusal::NotLive);
        };
        // The binding the share was made with still holds.
        if paired.is_none_or(|paired| paired.fingerprint != share.broker) {
            return Err(ShareAttachRefusal::Token);
        }
        if !same_address(share.source, source) {
            return Err(ShareAttachRefusal::Address);
        }
        // 4. A single attachment.
        if share.attached.is_some() {
            return Err(ShareAttachRefusal::AlreadyAttached);
        }
        share.attached = Some(generation);
        let attachment = ShareAttachment {
            registry: self.clone(),
            share_id: attach.share_id.clone(),
            session: share.session,
            session_monitor_id: share.monitor,
            generation,
            ended: Arc::clone(&share.ended),
        };
        inner.next_attachment = generation;
        Ok(attachment)
    }

    /// The user's Stop sharing in `session`.
    #[must_use = "close each ended share\'s connection and tell the Deck"]
    pub fn stop(&self, session: SessionKey, share_id: &ShareId) -> Option<ShareEnded> {
        let mut inner = self.lock();
        if inner.shares.get(share_id)?.session != session {
            return None;
        }
        Self::remove(&mut inner, share_id, ShareEndReason::Stopped)
    }

    /// Ends one share for `reason`. `None` when it is not live.
    #[must_use = "close each ended share\'s connection and tell the Deck"]
    pub fn end(&self, share_id: &ShareId, reason: ShareEndReason) -> Option<ShareEnded> {
        Self::remove(&mut self.lock(), share_id, reason)
    }

    /// The session ended: sign-out ([`ShareEndReason::SignedOut`]), lock
    /// (`Locked`), disconnect (`Disconnected`) or any other end
    /// (`SessionEnded`). Ends every share of `session`.
    #[must_use = "close each ended share\'s connection and tell the Deck"]
    pub fn end_session(&self, session: SessionKey, reason: ShareEndReason) -> Vec<ShareEnded> {
        self.end_where(reason, |share| share.session == session)
    }

    /// A monitor left `session`: ends its share, if it had one.
    #[must_use = "close each ended share\'s connection and tell the Deck"]
    pub fn end_monitor(&self, session: SessionKey, session_monitor_id: u16) -> Option<ShareEnded> {
        self.end_where(ShareEndReason::MonitorLeft, |share| {
            share.session == session && share.monitor == session_monitor_id
        })
        .pop()
    }

    /// `session` is now served `served_monitors`: ends the shares of every
    /// other monitor.
    #[must_use = "close each ended share\'s connection and tell the Deck"]
    pub fn retain_monitors(&self, session: SessionKey, served_monitors: &[u16]) -> Vec<ShareEnded> {
        self.end_where(ShareEndReason::MonitorLeft, |share| {
            share.session == session && !served_monitors.contains(&share.monitor)
        })
    }

    /// The administrator's `sharing` key is now `policy`: `blocked` ends every
    /// share.
    #[must_use = "close each ended share\'s connection and tell the Deck"]
    pub fn apply_policy(&self, policy: SharingPolicy) -> Vec<ShareEnded> {
        match policy {
            SharingPolicy::Allowed => Vec::new(),
            SharingPolicy::Blocked => self.end_where(ShareEndReason::Blocked, |_| true),
        }
    }

    /// The paired broker is now `paired` (`PairedPeerBook::paired_broker`):
    /// ends every share bound to another broker or another address, or all of
    /// them when none is paired.
    #[must_use = "close each ended share\'s connection and tell the Deck"]
    pub fn reconcile_broker(&self, paired: Option<&PairedBrokerRef>) -> Vec<ShareEnded> {
        self.end_where(ShareEndReason::BrokerUnpaired, |share| {
            paired.is_none_or(|paired| {
                paired.fingerprint != share.broker || !same_address(paired.source, share.source)
            })
        })
    }

    fn end_where(
        &self,
        reason: ShareEndReason,
        mut matches: impl FnMut(&Share) -> bool,
    ) -> Vec<ShareEnded> {
        let mut inner = self.lock();
        let mut ids: Vec<ShareId> = inner
            .shares
            .iter()
            .filter(|(_, share)| matches(share))
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        ids.iter()
            .filter_map(|id| Self::remove(&mut inner, id, reason))
            .collect()
    }

    fn remove(inner: &mut Inner, share_id: &ShareId, reason: ShareEndReason) -> Option<ShareEnded> {
        let share = inner.shares.remove(share_id)?;
        *share.ended.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(reason);
        Some(ShareEnded {
            share_id: share_id.clone(),
            session: share.session,
            session_monitor_id: share.monitor,
            reason,
            was_attached: share.attached.is_some(),
        })
    }
}

/// The hold a share connection has on its share. While it lives no other
/// connection may attach; dropping it (the connection ended) frees the share
/// for the broker to attach again. The Pier checks [`Self::ended`] each time
/// it sends, so a share that ended closes its connection at once.
#[derive(Debug)]
pub struct ShareAttachment {
    registry: ShareRegistry,
    share_id: ShareId,
    session: SessionKey,
    session_monitor_id: u16,
    generation: u64,
    ended: Arc<EndFlag>,
}

impl ShareAttachment {
    /// The share.
    #[must_use]
    pub fn share_id(&self) -> &ShareId {
        &self.share_id
    }

    /// The session the share belongs to.
    #[must_use]
    pub fn session(&self) -> SessionKey {
        self.session
    }

    /// The monitor shared: what the Pier's fan-out for that monitor feeds.
    #[must_use]
    pub fn session_monitor_id(&self) -> u16 {
        self.session_monitor_id
    }

    /// Why the share ended, or `None` while it is live.
    #[must_use]
    pub fn ended(&self) -> Option<ShareEndReason> {
        *self.ended.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The broker sent `share_detach`: the share ends
    /// ([`ShareEndReason::BrokerDetached`]).
    #[must_use = "tell the Deck the share ended"]
    pub fn detach(&self) -> Option<ShareEnded> {
        self.registry
            .end(&self.share_id, ShareEndReason::BrokerDetached)
    }
}

impl Drop for ShareAttachment {
    fn drop(&mut self) {
        let mut inner = self.registry.lock();
        if let Some(share) = inner.shares.get_mut(&self.share_id)
            && share.attached == Some(self.generation)
        {
            share.attached = None;
        }
    }
}

#[cfg(test)]
mod tests;
