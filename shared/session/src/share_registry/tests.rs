// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
use std::cell::RefCell;
use std::io;
use std::net::IpAddr;

use arcen_protocol::broker_pairing::{
    BrokerPairBeginMsg, BrokerPairProofMsg, BrokerPairedMsg, ViaBrokerMsg, proof_message, to_hex,
};

use super::*;
use crate::paired_status::{PairedPeerBook, PairedPeerStore, ViaBrokerNote};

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
const BROKER_ADDRESS: &str = "198.51.100.7";
const SESSION: SessionKey = 7;

struct Broker {
    der: Vec<u8>,
    pkcs8: Vec<u8>,
}

impl Broker {
    fn new() -> Self {
        let key_pair = rcgen::KeyPair::generate().unwrap();
        let certificate = rcgen::CertificateParams::new(vec!["broker.example.internal".to_owned()])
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
}

fn ip(text: &str) -> IpAddr {
    text.parse().unwrap()
}

/// Pairs `broker` with `book` from `source` and returns its status token.
fn pair(book: &PairedPeerBook<Memory>, broker: &Broker, source: &str) -> String {
    let via = serde_json::to_string(&ViaBrokerMsg::new(broker.fingerprint())).unwrap();
    book.note_via_broker(&via, ip(source), NOW);
    let begin = serde_json::to_string(&BrokerPairBeginMsg::new(broker.fingerprint())).unwrap();
    let challenge = book
        .begin_broker_pairing(&begin, ip(source), NOW)
        .expect("a pending fingerprint from this address is admitted");
    let nonce = arcen_protocol::broker_pairing::BrokerPairChallengeMsg::read(&challenge.text())
        .and_then(|message| message.nonce_bytes())
        .unwrap();
    let message = proof_message(&nonce, IDENTITY);
    let (scheme, signature) =
        arcen_transport::key_proof::sign_with_pkcs8(&broker.pkcs8, &message).unwrap();
    let proof =
        serde_json::to_string(&BrokerPairProofMsg::new(&broker.der, scheme, &signature)).unwrap();
    let paired = book
        .finish_broker_pairing(&challenge, &proof, NOW)
        .expect("a good proof pairs");
    BrokerPairedMsg::read(&paired)
        .unwrap()
        .status_token
        .token
        .to_string()
}

struct Rig {
    book: PairedPeerBook<Memory>,
    broker: Broker,
    token: String,
    registry: ShareRegistry,
}

impl Rig {
    fn new() -> Self {
        let book = PairedPeerBook::new(Memory::default(), IDENTITY);
        let broker = Broker::new();
        let token = pair(&book, &broker, BROKER_ADDRESS);
        Self {
            book,
            broker,
            token,
            registry: ShareRegistry::new(),
        }
    }

    fn input(paired: &PairedBrokerRef, policy: SharingPolicy) -> ShareAvailabilityInput<'_> {
        ShareAvailabilityInput {
            paired: Some(paired),
            via_fingerprint: Some(paired.fingerprint.as_str()),
            session_source: ip(BROKER_ADDRESS),
            policy,
        }
    }

    fn start(&self, monitor: u16) -> Result<StartedShare, ShareRefusal> {
        let paired = self.book.paired_broker().unwrap();
        self.registry.start(
            SESSION,
            &Self::input(&paired, SharingPolicy::Allowed),
            monitor,
            &[1, 2, 3],
        )
    }

    fn attach_text(token: &str, share_id: &ShareId) -> String {
        ShareAttachMsg::new(token, share_id.clone())
            .to_text()
            .to_string()
    }

    fn attach(&self, share_id: &ShareId) -> Result<ShareAttachment, ShareAttachRefusal> {
        self.registry.attach(
            &Self::attach_text(&self.token, share_id),
            ip(BROKER_ADDRESS),
            &self.book,
            NOW,
        )
    }
}

#[test]
fn availability_needs_the_paired_broker_the_session_came_through_and_no_block() {
    let rig = Rig::new();
    let paired = rig.book.paired_broker().unwrap();
    assert_eq!(paired.fingerprint, rig.broker.fingerprint());
    let decide = |paired: Option<&PairedBrokerRef>,
                  via: Option<&str>,
                  source: &str,
                  policy: SharingPolicy| {
        decide_share_availability(&ShareAvailabilityInput {
            paired,
            via_fingerprint: via,
            session_source: ip(source),
            policy,
        })
    };
    let fp = paired.fingerprint.as_str();
    let allowed = SharingPolicy::Allowed;
    assert_eq!(
        decide(Some(&paired), Some(fp), BROKER_ADDRESS, allowed),
        ShareAvailability::Offered
    );
    // An IPv4-mapped IPv6 address is the same address.
    assert_eq!(
        decide(Some(&paired), Some(fp), "::ffff:198.51.100.7", allowed),
        ShareAvailability::Offered
    );
    // No paired broker, a direct session, another broker, another address.
    assert_eq!(
        decide(None, Some(fp), BROKER_ADDRESS, allowed),
        ShareAvailability::Hidden
    );
    assert_eq!(
        decide(Some(&paired), None, BROKER_ADDRESS, allowed),
        ShareAvailability::Hidden
    );
    assert_eq!(
        decide(
            Some(&paired),
            Some(&"0".repeat(64)),
            BROKER_ADDRESS,
            allowed
        ),
        ShareAvailability::Hidden
    );
    assert_eq!(
        decide(Some(&paired), Some(fp), "198.51.100.8", allowed),
        ShareAvailability::Hidden
    );
    // Blocked is shown, with words, only where it would otherwise be offered.
    let blocked = SharingPolicy::Blocked;
    assert_eq!(
        decide(Some(&paired), Some(fp), BROKER_ADDRESS, blocked),
        ShareAvailability::Blocked
    );
    assert_eq!(
        decide(None, None, BROKER_ADDRESS, blocked),
        ShareAvailability::Hidden
    );
    let blocked_message = ShareAvailability::Blocked.message();
    assert!(!blocked_message.available);
    assert_eq!(blocked_message.reason.as_deref(), Some(BLOCKED_REASON));
    assert_eq!(ShareAvailability::Hidden.message().reason, None);
    assert!(ShareAvailability::Offered.message().available);
}

#[test]
fn a_session_note_keeps_the_fingerprint_its_deck_named() {
    #[allow(clippy::arc_with_non_send_sync)]
    let book = std::sync::Arc::new(PairedPeerBook::new(Memory::default(), IDENTITY));
    let note = ViaBrokerNote::new(book, ip("203.0.113.9"));
    assert_eq!(note.via_fingerprint(), None);
    let fingerprint = "ab".repeat(32);
    let text = serde_json::to_string(&ViaBrokerMsg::new(fingerprint.clone())).unwrap();
    assert!(note.offer(&text));
    assert_eq!(note.via_fingerprint(), Some(fingerprint));
    assert!(!note.offer(r#"{"type":"key_event"}"#));
}

#[test]
fn only_the_paired_brokers_own_token_is_its_token() {
    let rig = Rig::new();
    let now = NOW;
    assert!(rig.book.is_paired_broker_token(&rig.token, now));
    // Another paired peer's token (a Deck's, ADR 0033) is not the broker's.
    let other = rig.book.issue(now).unwrap().token.to_string();
    assert!(!rig.book.is_paired_broker_token(&other, now));
    assert!(!rig.book.is_paired_broker_token(&"0".repeat(64), now));
    assert!(!rig.book.is_paired_broker_token("short", now));
    // Expired.
    assert!(!rig.book.is_paired_broker_token(
        &rig.token,
        now + crate::paired_status::STATUS_TOKEN_LIFETIME.as_secs() + 1
    ));
    // Revoked.
    rig.book.revoke_all().unwrap();
    assert!(!rig.book.is_paired_broker_token(&rig.token, now));
    assert!(rig.book.paired_broker().is_none());
}

#[test]
fn a_share_has_a_random_id_and_one_per_monitor() {
    let rig = Rig::new();
    let first = rig.start(2).unwrap();
    assert_eq!(first.session_monitor_id, 2);
    assert_eq!(first.share_id.as_str().len(), 32);
    let started = first.message();
    assert_eq!(started.share_id, first.share_id);
    assert_eq!(
        rig.registry.share_of(SESSION, 2),
        Some(first.share_id.clone())
    );
    // One live share per monitor; another monitor is its own share.
    assert_eq!(rig.start(2), Err(ShareRefusal::AlreadyShared));
    let second = rig.start(3).unwrap();
    assert_ne!(first.share_id, second.share_id);
    assert_eq!(rig.registry.live_count(), 2);
}

#[test]
fn a_start_is_refused_in_words() {
    let rig = Rig::new();
    let paired = rig.book.paired_broker().unwrap();
    let start = |input: ShareAvailabilityInput<'_>, monitor: u16, served: &[u16]| {
        rig.registry.start(SESSION, &input, monitor, served)
    };
    assert_eq!(
        start(Rig::input(&paired, SharingPolicy::Blocked), 2, &[2]),
        Err(ShareRefusal::Blocked)
    );
    let mut direct = Rig::input(&paired, SharingPolicy::Allowed);
    direct.via_fingerprint = None;
    assert_eq!(start(direct, 2, &[2]), Err(ShareRefusal::Unavailable));
    assert_eq!(
        start(Rig::input(&paired, SharingPolicy::Allowed), 9, &[1, 2]),
        Err(ShareRefusal::MonitorNotServed)
    );
    assert_eq!(rig.registry.live_count(), 0);
    for refusal in [
        ShareRefusal::Unavailable,
        ShareRefusal::Blocked,
        ShareRefusal::MonitorNotServed,
        ShareRefusal::AlreadyShared,
        ShareRefusal::TooMany,
        ShareRefusal::NoEntropy,
    ] {
        assert_eq!(refusal.message().reason, refusal.words());
    }
}

#[test]
fn the_pier_holds_a_bounded_number_of_shares() {
    let rig = Rig::new();
    let paired = rig.book.paired_broker().unwrap();
    for session in 0..MAX_LIVE_SHARES as u64 {
        rig.registry
            .start(
                session,
                &Rig::input(&paired, SharingPolicy::Allowed),
                1,
                &[1],
            )
            .unwrap();
    }
    assert_eq!(
        rig.registry
            .start(99, &Rig::input(&paired, SharingPolicy::Allowed), 1, &[1]),
        Err(ShareRefusal::TooMany)
    );
}

#[test]
fn the_broker_attaches_with_its_token_from_the_sessions_address() {
    let rig = Rig::new();
    let share = rig.start(2).unwrap();
    let attachment = rig.attach(&share.share_id).unwrap();
    assert_eq!(attachment.share_id(), &share.share_id);
    assert_eq!(attachment.session(), SESSION);
    assert_eq!(attachment.session_monitor_id(), 2);
    assert_eq!(attachment.ended(), None);
}

#[test]
fn every_refusal_is_the_first_failing_check_in_order() {
    let rig = Rig::new();
    let share = rig.start(2).unwrap();
    let from = |token: &str, text: Option<String>, source: &str| {
        let text = text.unwrap_or_else(|| Rig::attach_text(token, &share.share_id));
        rig.registry.attach(&text, ip(source), &rig.book, NOW)
    };
    // 1. The token comes first, whatever else is wrong.
    let other_peer = rig.book.issue(NOW).unwrap().token.to_string();
    let stranger = "0".repeat(64);
    let unknown_share = ShareId::from_bytes(&[9; 16]);
    for token in [other_peer.as_str(), stranger.as_str()] {
        assert!(matches!(
            from(token, None, "203.0.113.50"),
            Err(ShareAttachRefusal::Token)
        ));
        let unknown = Rig::attach_text(token, &unknown_share);
        assert!(matches!(
            from(token, Some(unknown), "203.0.113.50"),
            Err(ShareAttachRefusal::Token)
        ));
    }
    for malformed in [
        "not json",
        r#"{"type":"status_query","token":"x"}"#,
        r#"{"type":"share_attach","status_token":"abc","share_id":"def"}"#,
        "",
    ] {
        assert_eq!(
            from(&rig.token, Some(malformed.to_owned()), BROKER_ADDRESS).err(),
            Some(ShareAttachRefusal::Token)
        );
    }
    // 2. The address, with a good token and a live share.
    assert_eq!(
        from(&rig.token, None, "203.0.113.50").err(),
        Some(ShareAttachRefusal::Address)
    );
    // The address comes before the share: a stranger's address with an
    // unknown id is the address, not "not live".
    let unknown_text = Rig::attach_text(&rig.token, &unknown_share);
    assert_eq!(
        from(&rig.token, Some(unknown_text), "203.0.113.50").err(),
        Some(ShareAttachRefusal::Address)
    );
    // 3. A live share.
    let unknown = Rig::attach_text(&rig.token, &unknown_share);
    assert_eq!(
        from(&rig.token, Some(unknown), BROKER_ADDRESS).err(),
        Some(ShareAttachRefusal::NotLive)
    );
    // 4. A single attachment.
    let held = from(&rig.token, None, BROKER_ADDRESS).unwrap();
    assert_eq!(
        from(&rig.token, None, BROKER_ADDRESS).err(),
        Some(ShareAttachRefusal::AlreadyAttached)
    );
    // A refusal does not disturb the attachment that holds the share.
    assert_eq!(held.ended(), None);
    for refusal in [
        ShareAttachRefusal::Token,
        ShareAttachRefusal::Address,
        ShareAttachRefusal::NotLive,
        ShareAttachRefusal::AlreadyAttached,
    ] {
        assert!(!refusal.token().is_empty());
    }
}

#[test]
fn a_refusal_waits_out_the_floor_so_it_looks_like_every_other() {
    assert_eq!(ATTACH_REFUSAL_FLOOR, Duration::from_millis(250));
    assert_eq!(
        ShareAttachRefusal::remaining_hold(Duration::from_millis(40)),
        Duration::from_millis(210)
    );
    assert_eq!(
        ShareAttachRefusal::remaining_hold(Duration::from_secs(1)),
        Duration::ZERO
    );
}

#[test]
fn a_share_is_bound_to_the_broker_that_was_paired_when_it_started() {
    let rig = Rig::new();
    let share = rig.start(2).unwrap();
    // The administrator revoked the broker, and another paired: the old
    // token is gone and the new broker's token is no key to this share.
    rig.book.revoke_all().unwrap();
    let newcomer = Broker::new();
    let token = pair(&rig.book, &newcomer, BROKER_ADDRESS);
    let text = ShareAttachMsg::new(token, share.share_id.clone())
        .to_text()
        .to_string();
    assert_eq!(
        rig.registry
            .attach(&text, ip(BROKER_ADDRESS), &rig.book, NOW)
            .err(),
        Some(ShareAttachRefusal::Token)
    );
    let ended = rig
        .registry
        .reconcile_broker(rig.book.paired_broker().as_ref());
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].reason, ShareEndReason::BrokerUnpaired);
}

#[test]
fn dropping_the_attachment_frees_the_share_for_the_broker_to_attach_again() {
    let rig = Rig::new();
    let share = rig.start(2).unwrap();
    let first = rig.attach(&share.share_id).unwrap();
    drop(first);
    let second = rig.attach(&share.share_id).unwrap();
    // A stale hold's drop never frees a newer one.
    assert_eq!(
        rig.attach(&share.share_id).err(),
        Some(ShareAttachRefusal::AlreadyAttached)
    );
    assert!(rig.registry.is_live(&share.share_id));
    drop(second);
}

fn assert_ended(
    rig: &Rig,
    share: &StartedShare,
    attachment: &ShareAttachment,
    ended: &[ShareEnded],
    reason: ShareEndReason,
) {
    assert_eq!(ended.len(), 1, "{reason:?}");
    assert_eq!(ended[0].share_id, share.share_id);
    assert_eq!(ended[0].reason, reason);
    assert_eq!(ended[0].session, SESSION);
    assert_eq!(ended[0].session_monitor_id, share.session_monitor_id);
    assert!(ended[0].was_attached);
    let message = ended[0].message();
    assert_eq!(message.reason, reason);
    assert_eq!(message.share_id, share.share_id);
    assert!(!rig.registry.is_live(&share.share_id));
    assert_eq!(attachment.ended(), Some(reason));
    // The id is forgotten: it cannot attach again.
    assert!(rig.attach(&share.share_id).is_err());
}

fn live_share(rig: &Rig) -> (StartedShare, ShareAttachment) {
    let share = rig.start(2).unwrap();
    let attachment = rig.attach(&share.share_id).unwrap();
    (share, attachment)
}

#[test]
fn stop_sharing_ends_the_share() {
    let rig = Rig::new();
    let (share, attachment) = live_share(&rig);
    // Another session cannot stop it.
    assert_eq!(rig.registry.stop(SESSION + 1, &share.share_id), None);
    let ended = rig
        .registry
        .stop(SESSION, &share.share_id)
        .into_iter()
        .collect::<Vec<_>>();
    assert_ended(&rig, &share, &attachment, &ended, ShareEndReason::Stopped);
    assert_eq!(rig.registry.stop(SESSION, &share.share_id), None);
}

#[test]
fn sign_out_lock_disconnect_and_the_session_ending_end_every_share_of_the_session() {
    for reason in [
        ShareEndReason::SignedOut,
        ShareEndReason::Locked,
        ShareEndReason::Disconnected,
        ShareEndReason::SessionEnded,
    ] {
        let rig = Rig::new();
        let (share, attachment) = live_share(&rig);
        let paired = rig.book.paired_broker().unwrap();
        // Another session's share is not touched.
        let other = rig
            .registry
            .start(
                SESSION + 1,
                &Rig::input(&paired, SharingPolicy::Allowed),
                1,
                &[1],
            )
            .unwrap();
        let ended = rig.registry.end_session(SESSION, reason);
        assert_ended(&rig, &share, &attachment, &ended, reason);
        assert!(rig.registry.is_live(&other.share_id));
    }
}

#[test]
fn a_monitor_leaving_the_session_ends_its_share() {
    let rig = Rig::new();
    let (share, attachment) = live_share(&rig);
    let kept = rig.start(3).unwrap();
    assert!(rig.registry.retain_monitors(SESSION, &[2, 3]).is_empty());
    let ended = rig.registry.retain_monitors(SESSION, &[3]);
    assert_ended(
        &rig,
        &share,
        &attachment,
        &ended,
        ShareEndReason::MonitorLeft,
    );
    assert!(rig.registry.is_live(&kept.share_id));
    assert_eq!(
        rig.registry.end_monitor(SESSION, 3).unwrap().share_id,
        kept.share_id
    );
    assert_eq!(rig.registry.end_monitor(SESSION, 3), None);
}

#[test]
fn the_administrator_blocking_sharing_ends_every_share() {
    let rig = Rig::new();
    let (share, attachment) = live_share(&rig);
    assert!(rig.registry.apply_policy(SharingPolicy::Allowed).is_empty());
    assert!(rig.registry.is_live(&share.share_id));
    let ended = rig.registry.apply_policy(SharingPolicy::Blocked);
    assert_ended(&rig, &share, &attachment, &ended, ShareEndReason::Blocked);
}

#[test]
fn the_broker_no_longer_being_paired_ends_every_share() {
    let rig = Rig::new();
    let (share, attachment) = live_share(&rig);
    let paired = rig.book.paired_broker().unwrap();
    assert!(rig.registry.reconcile_broker(Some(&paired)).is_empty());
    rig.book.revoke_all().unwrap();
    let ended = rig
        .registry
        .reconcile_broker(rig.book.paired_broker().as_ref());
    assert_ended(
        &rig,
        &share,
        &attachment,
        &ended,
        ShareEndReason::BrokerUnpaired,
    );
}

#[test]
fn the_broker_detaching_ends_the_share() {
    let rig = Rig::new();
    let (share, attachment) = live_share(&rig);
    let ended = attachment.detach().into_iter().collect::<Vec<_>>();
    assert_ended(
        &rig,
        &share,
        &attachment,
        &ended,
        ShareEndReason::BrokerDetached,
    );
}

#[test]
fn a_share_that_was_never_attached_ends_without_a_connection_to_close() {
    let rig = Rig::new();
    let share = rig.start(2).unwrap();
    let ended = rig
        .registry
        .end_session(SESSION, ShareEndReason::Disconnected);
    assert_eq!(ended.len(), 1);
    assert!(!ended[0].was_attached);
    assert!(!rig.registry.is_live(&share.share_id));
}

#[test]
fn a_share_connection_never_logs_what_authorizes_it() {
    let rig = Rig::new();
    let share = rig.start(2).unwrap();
    let message = ShareAttachMsg::new(rig.token.clone(), share.share_id.clone());
    let shown = format!("{message:?} {:?} {:?}", share.share_id, rig.registry);
    assert!(!shown.contains(&rig.token));
    assert!(!shown.contains(share.share_id.as_str()));
}
