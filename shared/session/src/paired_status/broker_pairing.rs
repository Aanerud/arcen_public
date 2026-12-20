// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Pairing a Pier with a broker on the first sign-in through that broker
//! (ADR 0036): every rule of the pending entry, the proof and the
//! one-broker rule. A Pier adds only its source addresses and its sockets.
//!
//! A Deck says which broker it came through ([`PairedPeerBook::note_via_broker`]);
//! the Pier holds the fingerprint as **pending** and trusts nothing. The broker
//! then connects from the same source address and proves it holds the key of
//! that certificate ([`PairedPeerBook::begin_broker_pairing`],
//! [`PairedPeerBook::finish_broker_pairing`]); only then does it get a status
//! token (ADR 0033) and become the Pier's one broker.

use std::io;
use std::net::IpAddr;
use std::time::Duration;

use arcen_protocol::broker_pairing::{
    BROKER_FINGERPRINT_CHARS, BrokerPairBeginMsg, BrokerPairChallengeMsg, BrokerPairProofMsg,
    BrokerPairedMsg, CHALLENGE_BYTES, MAX_BROKER_CERTIFICATE_BYTES, MAX_BROKER_SIGNATURE_BYTES,
    ViaBrokerMsg, from_hex, is_broker_fingerprint_shape, proof_message, to_hex,
};
use arcen_protocol::paired_status::STATUS_TOKEN_BYTES;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use super::{
    ID_CHARS, PairedPeerBook, PairedPeerStore, PairedPeers, STATUS_TOKEN_LIFETIME, decode_hash,
    hash_token, hex,
};

/// How long a pending fingerprint waits for its proof: 10 minutes.
pub const PENDING_BROKER_LIFETIME: Duration = Duration::from_secs(10 * 60);

/// Pending fingerprints one Pier holds. A new one drops the oldest.
pub const MAX_PENDING_BROKERS: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct PairedBroker {
    /// The SHA-256 of the broker's certificate, hexadecimal.
    fingerprint: String,
    /// The id of the status token last issued to it. The reservation does
    /// not depend on it: a revoked or expired token leaves the broker
    /// reserved until `revoke-all`.
    token_id: String,
    paired_at: u64,
    /// The address the pairing connection came from, without its port. A
    /// file written before ADR 0037 has none: that broker serves no share
    /// until it pairs again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<String>,
}

/// The paired broker as a share decision needs it (ADR 0037).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedBrokerRef {
    /// The SHA-256 of the broker's certificate, hexadecimal.
    pub fingerprint: String,
    /// The address the pairing came from: the only address a share of this
    /// broker is offered to and served at.
    pub source: IpAddr,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct PendingBroker {
    fingerprint: String,
    /// The address the Deck's session came from, without its port.
    source: String,
    recorded_at: u64,
}

/// What a `via_broker` message did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViaBrokerOutcome {
    /// The fingerprint is held as pending; nothing is trusted.
    Recorded,
    /// Not recorded: not a `via_broker`, a fingerprint of the wrong shape, a
    /// broker already paired, or a store that could not be used.
    Ignored,
}

/// The paired broker as an administrator sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedBrokerSummary {
    /// The SHA-256 of the broker's certificate, hexadecimal.
    pub fingerprint: String,
    /// The id of its last status token ([`super::PairedPeerSummary::id`]).
    pub token_id: String,
    /// Epoch seconds of the pairing.
    pub paired_at: u64,
}

/// A pending fingerprint as an administrator sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingBrokerSummary {
    pub fingerprint: String,
    /// The address the naming session came from.
    pub source: String,
    pub recorded_at: u64,
    pub expires_at: u64,
}

/// The paired broker and the pending ones.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrokerListing {
    pub paired: Option<PairedBrokerSummary>,
    pub pending: Vec<PendingBrokerSummary>,
}

impl BrokerListing {
    /// The lines the administrator command prints.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(broker) = &self.paired {
            lines.push(format!(
                "broker {}  paired {} (epoch seconds), reserved until revoke-all",
                broker.fingerprint, broker.paired_at
            ));
        }
        lines.extend(self.pending.iter().map(|entry| {
            format!(
                "pending broker {}  from {}  recorded {}  expires {} (epoch seconds)",
                entry.fingerprint, entry.source, entry.recorded_at, entry.expires_at
            )
        }));
        lines
    }
}

/// A broker's proof the Pier waits for on one connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerPairingChallenge {
    fingerprint: String,
    source: String,
    nonce: [u8; CHALLENGE_BYTES],
}

impl BrokerPairingChallenge {
    /// The `broker_pair_challenge` the Pier sends.
    #[must_use]
    pub fn text(&self) -> String {
        serde_json::to_string(&BrokerPairChallengeMsg::new(&self.nonce)).unwrap_or_default()
    }
}

fn source_text(source: IpAddr) -> String {
    source.to_canonical().to_string()
}

/// What one session needs to record the broker its Deck names: the Pier's
/// book and the address the session came from. A Pier builds one per session
/// and offers it every control message.
#[derive(Debug)]
pub struct ViaBrokerNote<S> {
    book: std::sync::Arc<PairedPeerBook<S>>,
    source: IpAddr,
    via: std::sync::Mutex<Option<String>>,
}

impl<S: PairedPeerStore> ViaBrokerNote<S> {
    #[must_use]
    pub const fn new(book: std::sync::Arc<PairedPeerBook<S>>, source: IpAddr) -> Self {
        Self {
            book,
            source,
            via: std::sync::Mutex::new(None),
        }
    }

    /// Reads `text` as a control message of the session. A `via_broker` is
    /// noted (as pending) and consumed, so `true`; any other message is not
    /// this module's and is `false`.
    #[must_use]
    pub fn offer(&self, text: &str) -> bool {
        if arcen_protocol::lanes::session_text_type(text).as_deref()
            != Some(arcen_protocol::broker_pairing::VIA_BROKER)
        {
            return false;
        }
        self.book
            .note_via_broker(text, self.source, super::epoch_secs());
        if let Some(message) = ViaBrokerMsg::read(text)
            && is_broker_fingerprint_shape(&message.fingerprint)
        {
            *self
                .via
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message.fingerprint);
        }
        true
    }

    /// The fingerprint this session's Deck named (the last `via_broker`), a
    /// claim and nothing more: a share decision compares it with the paired
    /// broker's.
    #[must_use]
    pub fn via_fingerprint(&self) -> Option<String> {
        self.via
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl PairedPeers {
    /// Drops pending entries past their lifetime. The paired broker is not
    /// touched: it stays reserved whatever becomes of its token.
    pub(super) fn settle_broker(&mut self, now: u64) {
        let lifetime = PENDING_BROKER_LIFETIME.as_secs();
        self.pending
            .retain(|entry| entry.recorded_at.saturating_add(lifetime) > now);
    }

    /// Whether a broker of `fingerprint` may pair: none is reserved, or it is
    /// the reserved one, renewing.
    fn admits_broker(&self, fingerprint: &str) -> bool {
        self.broker
            .as_ref()
            .is_none_or(|broker| broker.fingerprint == fingerprint)
    }

    /// Whether `token` is the unexpired token of the paired broker.
    fn holds_broker_token(&self, token: &str, now: u64) -> bool {
        let Some(broker) = &self.broker else {
            return false;
        };
        let candidate = hash_token(token);
        let mut found = 0u8;
        for peer in &self.peers {
            let same = decode_hash(&peer.token_sha256).ct_eq(&candidate);
            let live = u8::from(peer.expires_at > now);
            let its = u8::from(peer.id == broker.token_id);
            found |= same.unwrap_u8() & live & its;
        }
        found == 1
    }

    fn pending_matches(&self, fingerprint: &str, source: &str) -> bool {
        self.pending
            .iter()
            .any(|entry| entry.fingerprint == fingerprint && entry.source == source)
    }
}

impl<S: PairedPeerStore> PairedPeerBook<S> {
    /// Reads a Deck's `via_broker` (from the session that came from
    /// `source`) and holds its fingerprint as pending. Nothing is trusted: a
    /// Deck can say anything. A Pier with a reserved broker records only that
    /// broker's own fingerprint (to renew), so a stranger cannot even queue
    /// behind it.
    pub fn note_via_broker(&self, text: &str, source: IpAddr, now: u64) -> ViaBrokerOutcome {
        let Some(message) = ViaBrokerMsg::read(text) else {
            return ViaBrokerOutcome::Ignored;
        };
        if !is_broker_fingerprint_shape(&message.fingerprint) {
            return ViaBrokerOutcome::Ignored;
        }
        let Ok(_guard) = self.lock_writing() else {
            return ViaBrokerOutcome::Ignored;
        };
        let Ok(mut peers) = self.load() else {
            return ViaBrokerOutcome::Ignored;
        };
        peers.purge_expired(now);
        if !peers.admits_broker(&message.fingerprint) {
            return ViaBrokerOutcome::Ignored;
        }
        let source = source_text(source);
        peers
            .pending
            .retain(|entry| !(entry.fingerprint == message.fingerprint && entry.source == source));
        peers.pending.push(PendingBroker {
            fingerprint: message.fingerprint,
            source,
            recorded_at: now,
        });
        while peers.pending.len() > MAX_PENDING_BROKERS {
            peers.pending.remove(0);
        }
        match self.store.write(&peers.to_text(&self.identity)) {
            Ok(()) => ViaBrokerOutcome::Recorded,
            Err(_) => ViaBrokerOutcome::Ignored,
        }
    }

    /// Reads a broker's `broker_pair_begin`, sent from `source`, and returns
    /// the challenge to send, or `None`: not a begin, no pending entry for
    /// that fingerprint from that address, or a broker already paired. The
    /// caller closes without a word on `None`, after the shared floor time.
    pub fn begin_broker_pairing(
        &self,
        text: &str,
        source: IpAddr,
        now: u64,
    ) -> Option<BrokerPairingChallenge> {
        let mut nonce = [0u8; CHALLENGE_BYTES];
        getrandom::getrandom(&mut nonce).ok()?;
        self.begin_broker_pairing_with(text, source, now, nonce)
    }

    fn begin_broker_pairing_with(
        &self,
        text: &str,
        source: IpAddr,
        now: u64,
        nonce: [u8; CHALLENGE_BYTES],
    ) -> Option<BrokerPairingChallenge> {
        let begin = BrokerPairBeginMsg::read(text)?;
        let source = source_text(source);
        let _guard = self.lock();
        let mut peers = self.load().ok()?;
        peers.purge_expired(now);
        (peers.admits_broker(&begin.fingerprint)
            && peers.pending_matches(&begin.fingerprint, &source))
        .then_some(BrokerPairingChallenge {
            fingerprint: begin.fingerprint,
            source,
            nonce,
        })
    }

    /// Reads the broker's `broker_pair_proof` for `challenge`. If the
    /// certificate is the pending fingerprint's and its key signed this
    /// challenge for this Pier, the broker is paired and the
    /// `broker_paired` text to send is returned. `None` for everything else,
    /// whatever the reason.
    pub fn finish_broker_pairing(
        &self,
        challenge: &BrokerPairingChallenge,
        text: &str,
        now: u64,
    ) -> Option<Zeroizing<String>> {
        let mut entropy = [0u8; STATUS_TOKEN_BYTES];
        getrandom::getrandom(&mut entropy).ok()?;
        let paired = self.finish_broker_pairing_with(challenge, text, now, entropy);
        entropy.zeroize();
        paired
    }

    fn finish_broker_pairing_with(
        &self,
        challenge: &BrokerPairingChallenge,
        text: &str,
        now: u64,
        entropy: [u8; STATUS_TOKEN_BYTES],
    ) -> Option<Zeroizing<String>> {
        let proof = BrokerPairProofMsg::read(text)?;
        let certificate = from_hex(&proof.certificate, MAX_BROKER_CERTIFICATE_BYTES)?;
        let signature = from_hex(&proof.signature, MAX_BROKER_SIGNATURE_BYTES)?;
        let fingerprint = to_hex(&arcen_transport::key_proof::certificate_sha256(
            &certificate,
        ));
        debug_assert_eq!(fingerprint.len(), BROKER_FINGERPRINT_CHARS);
        let same = fingerprint
            .as_bytes()
            .ct_eq(challenge.fingerprint.as_bytes());
        let signed = arcen_transport::key_proof::verify_possession(
            &certificate,
            proof.scheme,
            &proof_message(&challenge.nonce, &self.identity),
            &signature,
        );
        if !(bool::from(same) & signed) {
            return None;
        }
        let _guard = self.lock_writing().ok()?;
        let mut peers = self.load().ok()?;
        peers.purge_expired(now);
        // Another broker may have won while this one was proving; and the
        // entry may have expired, or been dropped for newer ones.
        if !peers.admits_broker(&challenge.fingerprint)
            || !peers.pending_matches(&challenge.fingerprint, &challenge.source)
        {
            return None;
        }
        // The reserved broker renewing: its earlier token is retired first,
        // so it holds one.
        let previous = peers.broker.take();
        if let Some(previous) = &previous {
            peers.peers.retain(|peer| peer.id != previous.token_id);
        }
        let token = peers.issue(now, entropy).ok()?;
        peers.broker = Some(PairedBroker {
            fingerprint: challenge.fingerprint.clone(),
            token_id: hex(&hash_token(&token))[..ID_CHARS].to_owned(),
            paired_at: previous.map_or(now, |previous| previous.paired_at),
            source: Some(challenge.source.clone()),
        });
        peers
            .pending
            .retain(|entry| entry.fingerprint != challenge.fingerprint);
        self.store.write(&peers.to_text(&self.identity)).ok()?;
        serde_json::to_string(&BrokerPairedMsg::new(
            arcen_protocol::paired_status::IssuedStatusToken {
                token,
                valid_secs: STATUS_TOKEN_LIFETIME.as_secs(),
            },
        ))
        .ok()
        .map(Zeroizing::new)
    }

    /// The paired broker and the address it paired from, or `None`: no broker
    /// is paired, the store cannot be read, or the pairing predates ADR 0037
    /// and has no address.
    #[must_use]
    pub fn paired_broker(&self) -> Option<PairedBrokerRef> {
        let _guard = self.lock();
        let peers = self.load().ok()?;
        let broker = peers.broker?;
        Some(PairedBrokerRef {
            fingerprint: broker.fingerprint,
            source: broker.source?.parse().ok()?,
        })
    }

    /// Whether `token` is the paired broker's own valid status token (hashed,
    /// constant time, unexpired, unrevoked). A token of another paired peer,
    /// of the wrong shape, or any token while no broker is paired is `false`.
    #[must_use]
    pub fn is_paired_broker_token(&self, token: &str, now: u64) -> bool {
        let shaped = arcen_protocol::paired_status::is_status_token_shape(token);
        let _guard = self.lock();
        let held = self
            .load()
            .is_ok_and(|peers| peers.holds_broker_token(token, now));
        shaped & held
    }

    /// The paired broker and the pending fingerprints.
    ///
    /// # Errors
    ///
    /// The store cannot be read.
    pub fn list_brokers(&self, now: u64) -> io::Result<BrokerListing> {
        let _guard = self.lock();
        let mut peers = self.load()?;
        peers.purge_expired(now);
        let lifetime = PENDING_BROKER_LIFETIME.as_secs();
        Ok(BrokerListing {
            paired: peers.broker.as_ref().map(|broker| PairedBrokerSummary {
                fingerprint: broker.fingerprint.clone(),
                token_id: broker.token_id.clone(),
                paired_at: broker.paired_at,
            }),
            pending: peers
                .pending
                .iter()
                .map(|entry| PendingBrokerSummary {
                    fingerprint: entry.fingerprint.clone(),
                    source: entry.source.clone(),
                    recorded_at: entry.recorded_at,
                    expires_at: entry.recorded_at.saturating_add(lifetime),
                })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use arcen_protocol::paired_status::StatusQueryMsg;
    use rcgen::{CertificateParams, KeyPair};

    use super::*;
    use crate::paired_status::STATUS_TOKEN_LIFETIME;
    use crate::session_admission::PierUse;

    #[derive(Default)]
    struct Memory(RefCell<Option<String>>);

    impl PairedPeerStore for Memory {
        fn read(&self) -> io::Result<Option<String>> {
            Ok(self.0.borrow().clone())
        }
        fn write(&self, text: &str) -> io::Result<()> {
            *self.0.borrow_mut() = Some(text.to_owned());
            Ok(())
        }
    }

    const NOW: u64 = 1_000_000;
    const IDENTITY: &str = "spki-sha256:pier";

    /// A broker's certificate and key, and what it says and proves.
    struct Broker {
        der: Vec<u8>,
        pkcs8: Vec<u8>,
    }

    impl Broker {
        fn new() -> Self {
            let key_pair = KeyPair::generate().unwrap();
            let certificate = CertificateParams::new(vec!["broker.example.internal".to_owned()])
                .unwrap()
                .self_signed(&key_pair)
                .unwrap();
            Self {
                der: certificate.der().to_vec(),
                pkcs8: key_pair.serialize_der(),
            }
        }

        fn fingerprint(&self) -> String {
            to_hex(&arcen_transport::key_proof::certificate_sha256(&self.der))
        }

        fn begin(&self) -> String {
            serde_json::to_string(&BrokerPairBeginMsg::new(self.fingerprint())).unwrap()
        }

        /// The proof over `challenge`, bound to `identity`, signed by `key`
        /// (this broker's, or another's), with this broker's certificate.
        fn proof(
            &self,
            key: &Broker,
            challenge: &BrokerPairingChallenge,
            identity: &str,
        ) -> String {
            let message = proof_message(&challenge.nonce, identity);
            let (scheme, signature) =
                arcen_transport::key_proof::sign_with_pkcs8(&key.pkcs8, &message).unwrap();
            serde_json::to_string(&BrokerPairProofMsg::new(&self.der, scheme, &signature)).unwrap()
        }
    }

    fn via(broker: &Broker) -> String {
        serde_json::to_string(&ViaBrokerMsg::new(broker.fingerprint())).unwrap()
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn book() -> PairedPeerBook<Memory> {
        PairedPeerBook::new(Memory::default(), IDENTITY)
    }

    /// The Pier's side of a whole pairing from `source`: begin, challenge,
    /// proof made by `prover`.
    fn pair(
        book: &PairedPeerBook<Memory>,
        broker: &Broker,
        prover: &Broker,
        source: &str,
        now: u64,
    ) -> Option<Zeroizing<String>> {
        let challenge = book.begin_broker_pairing(&broker.begin(), ip(source), now)?;
        book.finish_broker_pairing(&challenge, &broker.proof(prover, &challenge, IDENTITY), now)
    }

    fn token_of(paired: &str) -> String {
        BrokerPairedMsg::read(paired)
            .unwrap()
            .status_token
            .token
            .to_string()
    }

    #[test]
    fn a_pending_entry_is_trusted_with_nothing_until_proven() {
        let (book, broker) = (book(), Broker::new());
        assert_eq!(
            book.note_via_broker(&via(&broker), ip("203.0.113.7"), NOW),
            ViaBrokerOutcome::Recorded
        );
        // Naming a broker issues no token and answers no status question.
        assert!(book.list(NOW).unwrap().is_empty());
        assert!(book.list_brokers(NOW).unwrap().paired.is_none());
        let query = serde_json::to_string(&StatusQueryMsg::new("ab".repeat(32))).unwrap();
        assert!(book.answer(&query, NOW, || PierUse::Free).reply.is_none());
        // A begin from the right address gets a challenge, and that is all.
        let challenge = book.begin_broker_pairing(&broker.begin(), ip("203.0.113.7"), NOW);
        assert!(challenge.is_some());
        assert!(book.list(NOW).unwrap().is_empty());
    }

    #[test]
    fn the_proof_pairs_the_broker_and_the_token_works() {
        let (book, broker) = (book(), Broker::new());
        book.note_via_broker(&via(&broker), ip("203.0.113.7"), NOW);
        let paired = pair(&book, &broker, &broker, "203.0.113.7", NOW + 1).unwrap();
        let token = token_of(&paired);
        let query = serde_json::to_string(&StatusQueryMsg::new(token)).unwrap();
        assert!(
            book.answer(&query, NOW + 2, || PierUse::Free)
                .reply
                .is_some()
        );
        let listing = book.list_brokers(NOW + 2).unwrap();
        assert_eq!(listing.paired.unwrap().fingerprint, broker.fingerprint());
        assert!(listing.pending.is_empty());
    }

    #[test]
    fn a_proof_from_another_address_key_pier_or_challenge_is_refused() {
        let (book, broker, thief) = (book(), Broker::new(), Broker::new());
        book.note_via_broker(&via(&broker), ip("203.0.113.7"), NOW);
        // Another source address never gets a challenge.
        assert!(
            book.begin_broker_pairing(&broker.begin(), ip("203.0.113.8"), NOW)
                .is_none()
        );
        // The right certificate signed by another key.
        assert!(pair(&book, &broker, &thief, "203.0.113.7", NOW).is_none());
        // Another certificate under the same claim: its hash is not the pending one.
        let challenge = book
            .begin_broker_pairing(&broker.begin(), ip("203.0.113.7"), NOW)
            .unwrap();
        assert!(
            book.finish_broker_pairing(&challenge, &thief.proof(&thief, &challenge, IDENTITY), NOW)
                .is_none()
        );
        // A proof bound to another Pier, or made for another challenge.
        assert!(
            book.finish_broker_pairing(
                &challenge,
                &broker.proof(&broker, &challenge, "spki-sha256:other"),
                NOW
            )
            .is_none()
        );
        let other = book
            .begin_broker_pairing(&broker.begin(), ip("203.0.113.7"), NOW)
            .unwrap();
        assert!(
            book.finish_broker_pairing(&challenge, &broker.proof(&broker, &other, IDENTITY), NOW)
                .is_none()
        );
        assert!(book.list_brokers(NOW).unwrap().paired.is_none());
        assert!(book.list(NOW).unwrap().is_empty());
        // A fingerprint nobody named is never challenged.
        assert!(
            book.begin_broker_pairing(&thief.begin(), ip("203.0.113.7"), NOW)
                .is_none()
        );
    }

    #[test]
    fn the_first_broker_wins_and_a_second_is_refused() {
        let (book, first, second) = (book(), Broker::new(), Broker::new());
        book.note_via_broker(&via(&first), ip("203.0.113.7"), NOW);
        book.note_via_broker(&via(&second), ip("203.0.113.9"), NOW);
        // Both are pending; the second finishes its begin while the first proves.
        let late = book
            .begin_broker_pairing(&second.begin(), ip("203.0.113.9"), NOW)
            .unwrap();
        assert!(pair(&book, &first, &first, "203.0.113.7", NOW).is_some());
        assert!(
            book.finish_broker_pairing(&late, &second.proof(&second, &late, IDENTITY), NOW)
                .is_none()
        );
        assert!(
            book.begin_broker_pairing(&second.begin(), ip("203.0.113.9"), NOW)
                .is_none()
        );
        // A paired Pier records no further pending entry.
        assert_eq!(
            book.note_via_broker(&via(&second), ip("203.0.113.9"), NOW),
            ViaBrokerOutcome::Ignored
        );
        assert_eq!(
            book.list_brokers(NOW).unwrap().paired.unwrap().fingerprint,
            first.fingerprint()
        );
    }

    #[test]
    fn only_revoke_all_frees_the_pier_for_another_broker() {
        let (book, first, second) = (book(), Broker::new(), Broker::new());
        book.note_via_broker(&via(&first), ip("203.0.113.7"), NOW);
        pair(&book, &first, &first, "203.0.113.7", NOW).unwrap();

        // Revoking the broker's own token leaves it reserved: another broker
        // is refused, the same one renews, and the old token is dead.
        let id = book.list(NOW).unwrap()[0].id.clone();
        assert!(book.revoke(&id).unwrap());
        assert_eq!(
            book.list_brokers(NOW).unwrap().paired.unwrap().fingerprint,
            first.fingerprint()
        );
        assert_eq!(
            book.note_via_broker(&via(&second), ip("203.0.113.9"), NOW),
            ViaBrokerOutcome::Ignored
        );
        assert!(pair(&book, &second, &second, "203.0.113.9", NOW).is_none());
        book.note_via_broker(&via(&first), ip("203.0.113.7"), NOW);
        let renewed = pair(&book, &first, &first, "203.0.113.7", NOW).unwrap();
        assert_eq!(book.list(NOW).unwrap().len(), 1, "one token for the broker");
        let query = serde_json::to_string(&StatusQueryMsg::new(token_of(&renewed))).unwrap();
        assert!(book.answer(&query, NOW, || PierUse::Free).reply.is_some());

        // Only the administrator's revoke-all frees the Pier.
        book.revoke_all().unwrap();
        assert_eq!(book.list_brokers(NOW).unwrap(), BrokerListing::default());
        book.note_via_broker(&via(&second), ip("203.0.113.9"), NOW);
        assert!(pair(&book, &second, &second, "203.0.113.9", NOW).is_some());
    }

    #[test]
    fn an_expired_token_reserves_the_broker_but_never_answers_status() {
        let (book, first, second) = (book(), Broker::new(), Broker::new());
        book.note_via_broker(&via(&first), ip("203.0.113.7"), NOW);
        let paired = pair(&book, &first, &first, "203.0.113.7", NOW).unwrap();
        let later = NOW + STATUS_TOKEN_LIFETIME.as_secs() + 1;
        let query = serde_json::to_string(&StatusQueryMsg::new(token_of(&paired))).unwrap();
        assert!(book.answer(&query, later, || PierUse::Free).reply.is_none());
        assert!(book.list(later).unwrap().is_empty());
        assert_eq!(
            book.list_brokers(later)
                .unwrap()
                .paired
                .unwrap()
                .fingerprint,
            first.fingerprint()
        );
        // Another broker is refused; the same one renews.
        book.note_via_broker(&via(&second), ip("203.0.113.9"), later);
        assert!(pair(&book, &second, &second, "203.0.113.9", later).is_none());
        book.note_via_broker(&via(&first), ip("203.0.113.7"), later);
        assert!(pair(&book, &first, &first, "203.0.113.7", later).is_some());
    }

    #[test]
    fn the_reservation_survives_a_restart() {
        let directory = std::env::temp_dir().join(format!("arcen-broker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let (first, second) = (Broker::new(), Broker::new());
        {
            let book = PairedPeerBook::in_directory(&directory, IDENTITY);
            book.note_via_broker(&via(&first), ip("203.0.113.7"), NOW);
            let challenge = book
                .begin_broker_pairing(&first.begin(), ip("203.0.113.7"), NOW)
                .unwrap();
            let proof = first.proof(&first, &challenge, IDENTITY);
            assert!(
                book.finish_broker_pairing(&challenge, &proof, NOW)
                    .is_some()
            );
        }
        // A new process reads the same file.
        let restarted = PairedPeerBook::in_directory(&directory, IDENTITY);
        assert_eq!(
            restarted.note_via_broker(&via(&second), ip("203.0.113.9"), NOW),
            ViaBrokerOutcome::Ignored
        );
        assert_eq!(
            restarted
                .list_brokers(NOW)
                .unwrap()
                .paired
                .unwrap()
                .fingerprint,
            first.fingerprint()
        );
        // A rotated key is another Pier: nothing is reserved.
        let rotated = PairedPeerBook::in_directory(&directory, "spki-sha256:other");
        assert_eq!(rotated.list_brokers(NOW).unwrap(), BrokerListing::default());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn pending_entries_expire_and_only_a_few_are_kept() {
        let (book, broker) = (book(), Broker::new());
        book.note_via_broker(&via(&broker), ip("203.0.113.7"), NOW);
        let expires = NOW + PENDING_BROKER_LIFETIME.as_secs();
        assert!(
            book.begin_broker_pairing(&broker.begin(), ip("203.0.113.7"), expires - 1)
                .is_some()
        );
        assert!(
            book.begin_broker_pairing(&broker.begin(), ip("203.0.113.7"), expires)
                .is_none()
        );
        assert!(book.list_brokers(expires).unwrap().pending.is_empty());

        let brokers: Vec<Broker> = (0..=MAX_PENDING_BROKERS).map(|_| Broker::new()).collect();
        for (offset, broker) in (0u64..).zip(&brokers) {
            book.note_via_broker(&via(broker), ip("203.0.113.7"), NOW + offset);
        }
        let pending = book.list_brokers(NOW + 10).unwrap().pending;
        assert_eq!(pending.len(), MAX_PENDING_BROKERS);
        // The oldest was dropped first.
        assert!(
            pending
                .iter()
                .all(|entry| entry.fingerprint != brokers[0].fingerprint())
        );
        // The same fingerprint from the same address is one entry.
        book.note_via_broker(&via(&brokers[4]), ip("203.0.113.7"), NOW + 11);
        assert_eq!(
            book.list_brokers(NOW + 12).unwrap().pending.len(),
            MAX_PENDING_BROKERS
        );
    }

    #[test]
    fn a_via_broker_that_is_not_one_is_ignored_and_the_file_stays_the_piers() {
        let book = book();
        for text in [
            r#"{"type":"via_broker","fingerprint":"short"}"#,
            r#"{"type":"status_query","fingerprint":"x"}"#,
            "not json",
        ] {
            assert_eq!(
                book.note_via_broker(text, ip("203.0.113.7"), NOW),
                ViaBrokerOutcome::Ignored
            );
        }
        assert!(book.store.read().unwrap().is_none());
        // A direct Pier with no broker lists exactly what it listed before.
        let text = run_admin_list(&book);
        assert_eq!(text, "no paired peers");
    }

    fn run_admin_list(book: &PairedPeerBook<Memory>) -> String {
        crate::paired_status::run_admin(book, &["list".to_owned()], NOW).unwrap()
    }

    #[test]
    fn the_administrator_list_shows_the_paired_broker_and_the_pending_ones() {
        let (book, paired, pending) = (book(), Broker::new(), Broker::new());
        book.note_via_broker(&via(&paired), ip("203.0.113.7"), NOW);
        pair(&book, &paired, &paired, "203.0.113.7", NOW).unwrap();
        let listing = run_admin_list(&book);
        assert!(listing.contains(&format!("broker {}", paired.fingerprint())));
        // A paired Pier takes no more pending entries; after a revoke it does.
        book.revoke_all().unwrap();
        book.note_via_broker(&via(&pending), ip("203.0.113.9"), NOW);
        let listing = run_admin_list(&book);
        assert!(listing.contains(&format!("pending broker {}", pending.fingerprint())));
        assert!(listing.contains("from 203.0.113.9"));
    }
}
