// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Linux Pier's display share (ADR 0037) over the portable driver: the
//! real operator lanes and lane writers, the production share connection over
//! real QUIC with the loopback broker double, and what only this Pier does
//! (its policy and pairing snapshot, the desktop's lock, the encoder's key
//! frames, the end of an attachment).

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use arcen_deck_core::runtime::loopback_broker::{LoopbackBroker, ShareConnection};
use arcen_protocol::broker_pairing::{ViaBrokerMsg, BROKER_PAIR_BEGIN};
use arcen_protocol::lanes::{
    session_text_type, LaneEndpoint, LanePurpose, LaneRole, LaneRoleSet, SessionRecord,
};
use arcen_protocol::share::{
    ShareAvailableMsg, ShareEndedMsg, ShareId, ShareRefusedMsg, ShareStartMsg, ShareStartedMsg,
    ShareStatsMsg, ShareStopMsg, SHARE_AVAILABLE, SHARE_ENDED, SHARE_REFUSED, SHARE_STARTED,
    SHARE_STATS,
};
use arcen_protocol::wire::{BitDepth, ColorMatrix, ColorRange};
use arcen_protocol::{encode_video_header, ChromaSubsampling, FrameType, VideoCodec, VideoHeader};
use arcen_session::paired_status::epoch_secs;
use arcen_transport::quic::{
    accept_session_lanes, grant_attachment, lane_transport_config_arc, LaneRuntimeConfig,
    LocalLaneWriter, PeerLaneReader, SessionLaneSocket, DIRECT_QUIC_ALPN_PROTOCOL,
};
use arcen_transport::tls::{PinKind, TlsPin};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::sync::mpsc;

use super::super::lane_workers::tests::{audio_packet, next_frame, pair_with, start_writers, Pair};
use super::super::SessionEndReason;
use super::*;

const SOURCE: &str = "127.0.0.1";

/// A document the Pier's own loader accepts, with `sharing` set (the shipped
/// sample configuration): `sharing` is `None` to leave the key out.
fn config_with(sharing: Option<&str>) -> String {
    let mut document: serde_json::Value =
        serde_json::from_str(include_str!("../../../../packaging/linux/arcen-pier.json")).unwrap();
    let object = document.as_object_mut().unwrap();
    match sharing {
        Some(token) => {
            object.insert("sharing".to_owned(), token.into());
        }
        None => {
            object.remove("sharing");
        }
    }
    serde_json::to_string_pretty(&document).unwrap()
}
const STEP: Duration = Duration::from_secs(10);

fn video(monitor: u16, key: bool, frame: u32, size: usize) -> Vec<u8> {
    let regional = monitor != 0;
    let mut bytes = encode_video_header(VideoHeader {
        frame_type: if regional {
            FrameType::RegionVideoH265
        } else {
            FrameType::VideoH265
        },
        codec: VideoCodec::H265,
        chroma: ChromaSubsampling::Yuv420,
        flags: VideoHeader::encode_flags(
            key,
            BitDepth::Ten,
            ColorRange::Limited,
            ColorMatrix::Bt709,
        ),
        timestamp_ms: frame * 16,
        monitor_id: monitor,
        topology_generation: u64::from(regional),
        stream_epoch: u64::from(regional),
    });
    bytes.extend((0..size).map(|index| (frame as usize * 31 + index) as u8));
    bytes
}

fn address(text: &str) -> IpAddr {
    text.parse().unwrap()
}

struct Identity {
    der: Vec<u8>,
    pkcs8: Vec<u8>,
}

impl Identity {
    fn new() -> Self {
        let key_pair = rcgen::KeyPair::generate().unwrap();
        let certificate =
            rcgen::CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
                .unwrap()
                .self_signed(&key_pair)
                .unwrap();
        Self {
            der: certificate.der().to_vec(),
            pkcs8: key_pair.serialize_der(),
        }
    }

    fn pin(&self) -> TlsPin {
        TlsPin::new(
            PinKind::CertificateSha256,
            arcen_transport::key_proof::certificate_sha256(&self.der),
        )
    }

    fn endpoint(&self) -> quinn::Endpoint {
        arcen_transport::tls::install_default_provider();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.pkcs8.clone()));
        let mut config = arcen_transport::tls::server_config_builder()
            .expect("tls13 builder")
            .with_no_client_auth()
            .with_single_cert(vec![self.der.clone().into()], key)
            .unwrap();
        config.alpn_protocols = vec![DIRECT_QUIC_ALPN_PROTOCOL.to_vec()];
        let crypto = arcen_transport::quic::server_crypto(config).unwrap();
        let mut server = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        server.transport_config(lane_transport_config_arc(
            &arcen_transport::BoundedTransportPolicy::default(),
            LaneEndpoint::Pier,
        ));
        arcen_transport::quic::apply_direct_server_limits(&mut server);
        quinn::Endpoint::server(server, "127.0.0.1:0".parse().unwrap()).unwrap()
    }
}

/// Pairs a broker on a Pier connection as ADR 0036 does.
async fn pair_broker(
    socket: &mut SessionLaneSocket,
    book: &PairedBook,
    remote: IpAddr,
) -> Option<()> {
    let grant = grant_attachment(
        socket.lanes(),
        std::num::NonZeroU64::new(1)?,
        LaneRoleSet::all(),
    )
    .ok()?;
    socket
        .send(SessionRecord::Text(serde_json::to_string(&grant).ok()?))
        .await
        .ok()?;
    let Some(Ok(SessionRecord::Text(first))) = socket.next().await else {
        return None;
    };
    assert_eq!(
        session_text_type(&first).as_deref(),
        Some(BROKER_PAIR_BEGIN)
    );
    let challenge = book.begin_broker_pairing(&first, remote, epoch_secs())?;
    socket
        .send(SessionRecord::Text(challenge.text()))
        .await
        .ok()?;
    let Some(Ok(SessionRecord::Text(proof))) = socket.next().await else {
        return None;
    };
    let reply = book.finish_broker_pairing(&challenge, &proof, epoch_secs())?;
    socket
        .send(SessionRecord::Text(String::clone(&reply)))
        .await
        .ok()?;
    Some(())
}

/// A Pier: the production share runtime and share connection over QUIC.
struct Pier {
    identity: Identity,
    port: u16,
    book: Arc<PairedBook>,
    hub: ShareHub,
    _runtime: ShareRuntime,
    directory: PathBuf,
    /// The Pier's `pier.json`, whose `sharing` key the snapshot reads again.
    config: PathBuf,
    /// The address a share connection is believed to come from, instead of
    /// the real one (loopback is the only address a test has).
    source: Arc<std::sync::Mutex<Option<IpAddr>>>,
    admitted: Arc<AtomicUsize>,
    /// A Pier with no paired book at all.
    without_book: Arc<AtomicBool>,
}

impl Drop for Pier {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

impl Pier {
    fn start() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let directory = std::env::temp_dir().join(format!(
            "arcen-share-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let identity = Identity::new();
        let endpoint = identity.endpoint();
        let port = endpoint.local_addr().unwrap().port();
        let book = Arc::new(PairedBook::in_directory(
            &directory,
            &arcen_transport::key_proof::spki_identity(&identity.der).unwrap(),
        ));
        let config = directory.join("pier.json");
        std::fs::write(&config, config_with(Some("allowed"))).unwrap();
        let runtime = runtime(
            Duration::from_millis(100),
            Some(config.clone()),
            SharingPolicy::Allowed,
            {
                let book = Arc::clone(&book);
                move || Some(Arc::clone(&book))
            },
        );
        let pier = Self {
            identity,
            port,
            book,
            hub: runtime.hub(),
            _runtime: runtime,
            directory,
            config,
            source: Arc::default(),
            admitted: Arc::default(),
            without_book: Arc::default(),
        };
        let (book, hub, source, admitted, without_book) = (
            Arc::clone(&pier.book),
            pier.hub.clone(),
            Arc::clone(&pier.source),
            Arc::clone(&pier.admitted),
            Arc::clone(&pier.without_book),
        );
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let (book, hub, source, admitted, without_book) = (
                    Arc::clone(&book),
                    hub.clone(),
                    Arc::clone(&source),
                    Arc::clone(&admitted),
                    Arc::clone(&without_book),
                );
                tokio::spawn(async move {
                    let connection = incoming.await.ok()?;
                    let remote = connection.remote_address().ip();
                    let (lanes, control) = accept_session_lanes(
                        connection,
                        LaneRuntimeConfig::new(LaneEndpoint::Pier),
                        Duration::from_secs(5),
                    )
                    .await
                    .ok()?;
                    let purpose = lanes.peer_purpose().unwrap_or_default();
                    let mut socket = SessionLaneSocket::new(lanes, control);
                    match purpose {
                        LanePurpose::BrokerPair => {
                            let _ = pair_broker(&mut socket, &book, remote).await;
                        }
                        LanePurpose::Share => {
                            let from = source.lock().unwrap().unwrap_or(remote);
                            let held = if without_book.load(Ordering::Relaxed) {
                                None
                            } else {
                                Some(book.as_ref())
                            };
                            serve_share_connection(&hub, socket, held, from, || {
                                admitted.fetch_add(1, Ordering::Relaxed);
                            })
                            .await;
                        }
                        _ => {}
                    }
                    Some(())
                });
            }
        });
        pier
    }

    /// Pairs a fresh broker from loopback (ADR 0036).
    async fn paired_broker(&self) -> LoopbackBroker {
        let mut broker = LoopbackBroker::new();
        let via = serde_json::to_string(&ViaBrokerMsg::new(broker.fingerprint())).unwrap();
        self.book
            .note_via_broker(&via, address(SOURCE), epoch_secs());
        broker
            .pair(SOURCE, self.port, self.identity.pin())
            .await
            .expect("the broker pairs");
        // The Pier reads its pairing again every 100 ms in these tests.
        tokio::time::sleep(Duration::from_millis(350)).await;
        broker
    }

    /// The administrator edits `sharing` in `pier.json`; nothing restarts.
    fn write_policy(&self, token: &str) {
        std::fs::write(&self.config, config_with(Some(token))).unwrap();
    }

    /// One operator attachment of a Deck that came through `broker`, serving
    /// monitors 1 and 2, on real operator lanes.
    async fn operator(&self, broker: Option<&LoopbackBroker>) -> Op {
        self.operator_with(broker, None).await
    }

    async fn operator_with(
        &self,
        broker: Option<&LoopbackBroker>,
        lock_probe: Option<LockProbe>,
    ) -> Op {
        self.operator_following(broker, lock_probe, None).await
    }

    /// An operator attachment whose bound desktop's lock is also followed
    /// through logind's events (`lock_events`).
    async fn operator_following(
        &self,
        broker: Option<&LoopbackBroker>,
        lock_probe: Option<LockProbe>,
        lock_events: Option<LockFollow>,
    ) -> Op {
        self.operator_leased(broker, lock_probe, lock_events, true)
            .await
    }

    /// As [`Self::operator_following`], for an attachment with (`leased`) or
    /// without a session lease.
    async fn operator_leased(
        &self,
        broker: Option<&LoopbackBroker>,
        lock_probe: Option<LockProbe>,
        lock_events: Option<LockFollow>,
        leased: bool,
    ) -> Op {
        let pair = pair_with(LaneRoleSet::for_grant(true)).await;
        let note = via_broker_note(Some(Arc::clone(&self.book)), Some(address(SOURCE)), leased);
        if let Some(broker) = broker {
            let via = serde_json::to_string(&ViaBrokerMsg::new(broker.fingerprint())).unwrap();
            // The dispatcher's own use of the note.
            assert_eq!(note.as_deref().is_some_and(|note| note.offer(&via)), leased);
        }
        let (notices, notices_rx) = mpsc::unbounded_channel();
        let requested = Arc::new(std::sync::Mutex::new(Vec::new()));
        let asked = Arc::clone(&requested);
        let owner = self
            .hub
            .open_session(next_session_key(), &pair.pier, address(SOURCE));
        let session = owner.handle();
        // The control lane's mailbox: full while the test says so.
        let full = Arc::new(AtomicBool::new(false));
        let refusing = Arc::clone(&full);
        let feed = ShareFeed::start(FeedInit {
            owner,
            via: note,
            monitors: vec![1, 2],
            send: Arc::new(move |text: &str| {
                !refusing.load(Ordering::Relaxed) && notices.send(text.to_owned()).is_ok()
            }),
            request_key_frame: Arc::new(move |monitor| {
                asked.lock().unwrap().push(monitor);
                true
            }),
            lock_probe,
            lock_events,
        });
        Op {
            pair,
            shares: feed.handle(),
            feed,
            session,
            notices: notices_rx,
            requested,
            full,
            video: None,
            audio: None,
        }
    }

    async fn attach(&self, broker: &LoopbackBroker, share: &ShareId) -> ShareConnection {
        broker
            .attach(SOURCE, self.port, self.identity.pin(), share)
            .await
            .expect("the broker reaches the Pier")
    }

    async fn wait_attached(&self, op: &Op, monitor: u16) {
        for _ in 0..500 {
            if op.session.attached_shares(monitor) == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the share never attached");
    }
}

/// One operator attachment: its lanes, its share feed and what the Deck is told.
struct Op {
    pair: Pair,
    /// The only holder of the session's owner (the operator's scope).
    feed: ShareFeed,
    /// What a task that only uses the session holds.
    shares: ShareFeedHandle,
    session: Arc<ShareSession>,
    notices: mpsc::UnboundedReceiver<String>,
    requested: Arc<std::sync::Mutex<Vec<u16>>>,
    /// While set, the Deck's control lane accepts no text.
    full: Arc<AtomicBool>,
    video: Option<LocalLaneWriter>,
    audio: Option<LocalLaneWriter>,
}

impl Op {
    async fn notice(&mut self) -> String {
        tokio::time::timeout(STEP, self.notices.recv())
            .await
            .expect("a notice in time")
            .expect("the notice channel is open")
    }

    async fn notice_of(&mut self, kind: &str) -> String {
        loop {
            let text = self.notice().await;
            // The Deck is sent each live share's stats once a second, and what
            // the Share button does when that changed.
            let seen = session_text_type(&text);
            if matches!(seen.as_deref(), Some(SHARE_STATS | SHARE_AVAILABLE))
                && seen.as_deref() != Some(kind)
            {
                continue;
            }
            assert_eq!(session_text_type(&text).as_deref(), Some(kind), "{text}");
            return text;
        }
    }

    /// Nothing is sent to the Deck over two outbox periods.
    async fn quiet(&mut self) {
        tokio::time::sleep(Duration::from_millis(2300)).await;
        assert!(self.notices.try_recv().is_err(), "no notice was due");
    }

    /// Starts a share of `monitor` as a Deck does and returns its id.
    async fn start(&mut self, monitor: u16) -> ShareId {
        assert!(self
            .shares
            .on_deck_text(&ShareStartMsg::new(monitor).to_text()));
        let text = self.notice_of(SHARE_STARTED).await;
        ShareStartedMsg::read(&text).unwrap().share_id
    }

    /// Starts a share of `monitor` once the Pier has read the bound desktop
    /// (the first native-state report): a start before that is refused, and is
    /// tried again. Never a sleep: it waits for the answer.
    async fn start_when_ready(&mut self, monitor: u16) -> ShareId {
        for _ in 0..100 {
            self.shares
                .on_deck_text(&ShareStartMsg::new(monitor).to_text());
            loop {
                let text = self.notice().await;
                match session_text_type(&text).as_deref() {
                    Some(SHARE_STARTED) => return ShareStartedMsg::read(&text).unwrap().share_id,
                    Some(SHARE_REFUSED) => break,
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the Pier never read the desktop's lock");
    }

    async fn ended(&mut self) -> ShareEndedMsg {
        loop {
            let text = self.notice().await;
            if matches!(
                session_text_type(&text).as_deref(),
                Some(SHARE_STATS | SHARE_AVAILABLE)
            ) {
                continue;
            }
            assert_eq!(
                session_text_type(&text).as_deref(),
                Some(SHARE_ENDED),
                "{text}"
            );
            return ShareEndedMsg::read(&text).unwrap();
        }
    }

    /// A record of the operator's video lane, as the lane writers send it.
    async fn video(&mut self, bytes: &[u8]) {
        if self.video.is_none() {
            self.video = Some(
                LocalLaneWriter::open(&self.pair.pier, LaneRole::Video)
                    .await
                    .expect("the video lane opens"),
            );
        }
        self.video
            .as_mut()
            .unwrap()
            .send(Bytes::copy_from_slice(bytes))
            .await
            .expect("the video lane takes it");
    }

    /// A frame of the operator's audio lane.
    async fn audio(&mut self, bytes: &[u8]) {
        if self.audio.is_none() {
            self.audio = Some(
                LocalLaneWriter::open(&self.pair.pier, LaneRole::AudioOutput)
                    .await
                    .expect("the audio lane opens"),
            );
        }
        self.audio
            .as_mut()
            .unwrap()
            .try_send(Bytes::copy_from_slice(bytes))
            .await
            .expect("the audio lane takes it");
    }
}

async fn closed(connection: &ShareConnection) {
    assert!(
        connection.wait_closed(STEP).await.is_some(),
        "the Pier closes the share connection"
    );
}

fn typed(frame: FrameType, filler: u8, len: usize) -> Vec<u8> {
    let mut bytes = vec![filler; len];
    bytes[0] = frame as u8;
    bytes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_share_button_follows_the_pairing_the_policy_and_how_the_session_came() {
    let pier = Pier::start();
    // Nothing is paired: hidden, and nothing is said.
    let mut direct = pier.operator(None).await;
    direct.quiet().await;

    let broker = pier.paired_broker().await;
    // A session through the paired broker is offered a share, said once.
    let mut through = pier.operator(Some(&broker)).await;
    let offered = ShareAvailableMsg::read(&through.notice_of(SHARE_AVAILABLE).await).unwrap();
    assert!(offered.available);
    through.quiet().await;
    // A direct session stays hidden although a broker is paired; so does one
    // that named another broker.
    direct.quiet().await;
    let stranger = LoopbackBroker::new();
    let mut other = pier.operator(Some(&stranger)).await;
    other.quiet().await;

    // Blocked by the administrator, edited in `pier.json`: shown disabled
    // with the reason, to the session through the paired broker only.
    pier.write_policy("blocked");
    let blocked = ShareAvailableMsg::read(&through.notice_of(SHARE_AVAILABLE).await).unwrap();
    assert!(!blocked.available);
    assert_eq!(
        blocked.reason.as_deref(),
        Some(arcen_session::share_registry::BLOCKED_REASON)
    );
    direct.quiet().await;

    // The broker unpaired: hidden again, and the Deck is told.
    assert!(pier.book.revoke_all().unwrap() > 0);
    let hidden = ShareAvailableMsg::read(&through.notice_of(SHARE_AVAILABLE).await).unwrap();
    assert!(!hidden.available && hidden.reason.is_none());
}

/// #1077: an attachment with no session lease (the no-auth lab build) is never
/// offered a share, whatever broker is paired and named, and records no pending
/// claim; a start is refused. The same attachment with a lease is offered one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attachment_without_a_session_lease_is_not_offered_a_share() {
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let unknown = LoopbackBroker::new();
    let mut op = pier.operator_leased(Some(&broker), None, None, false).await;
    // A late announcement of another broker, as the dispatcher reads it: there
    // is no note, so no pending claim is recorded.
    let late = serde_json::to_string(&ViaBrokerMsg::new(unknown.fingerprint())).unwrap();
    let note = via_broker_note(Some(Arc::clone(&pier.book)), Some(address(SOURCE)), false);
    assert!(!note.as_deref().is_some_and(|note| note.offer(&late)));
    assert!(pier
        .book
        .list_brokers(epoch_secs())
        .unwrap()
        .pending
        .is_empty());
    op.shares.via_changed();
    op.shares.on_deck_text(&ShareStartMsg::new(1).to_text());
    // The raw wire, over two outbox periods: a refusal, never an offer.
    tokio::time::sleep(Duration::from_millis(2300)).await;
    let mut wire = Vec::new();
    while let Ok(text) = op.notices.try_recv() {
        wire.push(session_text_type(&text).map(std::borrow::Cow::into_owned));
    }
    assert!(wire.contains(&Some(SHARE_REFUSED.to_owned())), "{wire:?}");
    assert!(
        !wire.contains(&Some(SHARE_AVAILABLE.to_owned())),
        "{wire:?}"
    );
    assert_eq!(pier.hub.registry().live_count(), 0);

    let mut leased = pier.operator(Some(&broker)).await;
    assert!(
        ShareAvailableMsg::read(&leased.notice_of(SHARE_AVAILABLE).await)
            .unwrap()
            .available
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_share_start_that_cannot_be_served_is_refused_in_words() {
    let pier = Pier::start();
    let reason_of = |text: &str| ShareRefusedMsg::read(text).unwrap().reason;

    // No broker is paired.
    let mut direct = pier.operator(None).await;
    assert!(direct.shares.on_deck_text(&ShareStartMsg::new(1).to_text()));
    let unavailable = direct.notice_of(SHARE_REFUSED).await;
    assert!(!reason_of(&unavailable).is_empty());

    let broker = pier.paired_broker().await;
    let mut op = pier.operator(Some(&broker)).await;
    // A monitor this session is not served.
    op.shares.on_deck_text(&ShareStartMsg::new(3).to_text());
    let not_served = op.notice_of(SHARE_REFUSED).await;
    assert_ne!(reason_of(&not_served), reason_of(&unavailable));
    // One live share per monitor; another monitor is its own share.
    let first = op.start(1).await;
    op.shares.on_deck_text(&ShareStartMsg::new(1).to_text());
    op.notice_of(SHARE_REFUSED).await;
    assert!(pier.hub.registry().is_live(&first));
    let second = op.start(2).await;
    assert_ne!(first, second);
    // Administrator blocked: refused with the administrator's reason (and the
    // live shares end).
    pier.write_policy("blocked");
    for _ in 0..2 {
        op.ended().await;
    }
    op.shares.on_deck_text(&ShareStartMsg::new(1).to_text());
    let words = reason_of(&op.notice_of(SHARE_REFUSED).await);
    assert!(words.contains("administrator"), "{words}");
    // A message that is not this module's is left to the others.
    assert!(!op.shares.on_deck_text(r#"{"type":"health_ping"}"#));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attached_share_receives_the_operators_records_byte_for_byte_per_monitor() {
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let mut op = pier.operator(Some(&broker)).await;
    let share = op.start(2).await;
    let connection = pier.attach(&broker, &share).await;
    pier.wait_attached(&op, 2).await;
    assert_eq!(pier.admitted.load(Ordering::Relaxed), 1);

    // The share joins at a key frame: the Pier asks monitor 2's encoder for
    // one (through its request arbitration), and no other monitor's.
    for _ in 0..200 {
        if !op.requested.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(op.requested.lock().unwrap().first(), Some(&2));
    assert!(!op.requested.lock().unwrap().contains(&1));

    // What the operator's lanes carried for both monitors, and audio.
    let mut operator = Vec::new();
    for frame in 0..6_u32 {
        let key = frame == 0;
        op.video(&video(1, key, frame, 4096)).await;
        let second = video(2, key, frame, 4096);
        op.video(&second).await;
        operator.push(second);
    }
    let audio = typed(FrameType::Audio, 9, 80);
    op.audio(&audio).await;

    assert!(
        connection
            .wait_until(STEP, |recording| recording.binaries.len() > 6)
            .await,
        "{:?}",
        connection.recording().binaries.len()
    );
    let recording = connection.recording();
    let of = |frame: FrameType| -> Vec<Vec<u8>> {
        recording
            .frames_of_type(frame as u8)
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect()
    };
    assert_eq!(of(FrameType::RegionVideoH265), operator, "monitor 2 only");
    assert_eq!(of(FrameType::Audio), vec![audio]);
    // The Deck is sent the share's stats, with its id, once a second.
    let stats = ShareStatsMsg::read(&op.notice_of(SHARE_STATS).await).unwrap();
    assert_eq!(stats.share_id, Some(share));
}

/// X3, on the Linux Pier's own lane writers: what the operator's Deck
/// receives is byte-identical with no share, a live share and a stalled one,
/// and the share's records are the operator's, after every drop the lane made.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_operators_lanes_are_bit_identical_with_no_share_a_live_share_and_a_stalled_share() {
    #[derive(Clone, Copy, PartialEq)]
    enum Beside {
        Nothing,
        Live,
        Stalled,
    }
    async fn run(beside: Beside) -> (Vec<Vec<u8>>, Vec<Vec<u8>>, Duration, Vec<Vec<u8>>) {
        let pier = Pier::start();
        let broker = pier.paired_broker().await;
        let mut op = pier.operator(Some(&broker)).await;
        let connection = if beside == Beside::Nothing {
            None
        } else {
            let share = op.start(1).await;
            let connection = pier.attach(&broker, &share).await;
            pier.wait_attached(&op, 1).await;
            if beside == Beside::Stalled {
                connection.stall();
            }
            Some(connection)
        };
        let running = start_writers(&op.pair);
        let mut deck_video = PeerLaneReader::new(&op.pair.deck, LaneRole::Video);
        let mut deck_audio = PeerLaneReader::new(&op.pair.deck, LaneRole::AudioOutput);
        let (mut videos, mut audios) = (Vec::new(), Vec::new());
        let mut worst = Duration::ZERO;
        for frame in 0..30_u32 {
            let key = frame % 10 == 0;
            let started = Instant::now();
            running.video.enqueue(video(0, key, frame, 40 * 1024), key);
            videos.push(next_frame(&mut deck_video).await.to_vec());
            worst = worst.max(started.elapsed());
            if frame % 5 == 0 {
                running.audio.enqueue(audio_packet(frame));
                audios.push(next_frame(&mut deck_audio).await.to_vec());
            }
        }
        let shared = if let Some(connection) = &connection {
            if beside == Beside::Live {
                connection
                    .wait_until(STEP, |recording| {
                        recording.frames_of_type(FrameType::VideoH265 as u8).len() >= 30
                    })
                    .await;
            }
            connection
                .recording()
                .frames_of_type(FrameType::VideoH265 as u8)
                .into_iter()
                .map(<[u8]>::to_vec)
                .collect()
        } else {
            Vec::new()
        };
        running.writers.abort();
        (videos, audios, worst, shared)
    }
    let (alone_video, alone_audio, _, _) = run(Beside::Nothing).await;
    let (live_video, live_audio, _, shared) = run(Beside::Live).await;
    let (stalled_video, stalled_audio, stalled_worst, _) = run(Beside::Stalled).await;
    assert_eq!(alone_video.len(), 30);
    assert_eq!(live_video, alone_video, "a live share changes nothing");
    assert_eq!(live_audio, alone_audio);
    assert_eq!(
        stalled_video, alone_video,
        "a stalled share changes nothing"
    );
    assert_eq!(stalled_audio, alone_audio);
    assert!(
        stalled_worst < Duration::from_millis(250),
        "{stalled_worst:?}"
    );
    // The share carries the operator's access units, byte for byte.
    assert_eq!(shared, alone_video);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_refusal_is_silent_attaches_nothing_and_waits_out_the_floor() {
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let mut op = pier.operator(Some(&broker)).await;
    let share = op.start(1).await;
    let token = broker.status_token().unwrap().to_owned();
    let attach = |token: String, share: ShareId| {
        let (pin, port) = (pier.identity.pin(), pier.port);
        async move {
            LoopbackBroker::attach_with_token(SOURCE, port, pin, &token, &share)
                .await
                .unwrap()
        }
    };
    let other_peer = pier.book.issue(epoch_secs()).unwrap().token.to_string();
    let mut refused = vec![
        // A token that is no peer's, and one that is another peer's.
        attach("0".repeat(64), share.clone()).await,
        attach(other_peer, share.clone()).await,
        // A share that is not live.
        attach(token.clone(), ShareId::from_bytes(&[3; 16])).await,
    ];
    // From another address than the session's.
    *pier.source.lock().unwrap() = Some(address("203.0.113.9"));
    let elsewhere = attach(token.clone(), share.clone()).await;
    elsewhere.wait_closed(STEP).await.expect("the Pier closes");
    *pier.source.lock().unwrap() = None;
    refused.push(elsewhere);
    for connection in &refused {
        let after = connection.wait_closed(STEP).await.expect("the Pier closes");
        assert!(after >= Duration::from_millis(240), "{after:?}");
        assert!(!connection.recording().received_anything());
    }
    assert_eq!(pier.admitted.load(Ordering::Relaxed), 0);
    assert_eq!(op.session.attached_shares(1), 0);

    // A single attachment: a second connection is refused while the first serves.
    let first = attach(token.clone(), share.clone()).await;
    pier.wait_attached(&op, 1).await;
    let second = attach(token, share).await;
    let after = second.wait_closed(STEP).await.expect("the Pier closes");
    assert!(after >= Duration::from_millis(240));
    assert!(!second.recording().received_anything());
    assert!(first.recording().closed_after.is_none());
    assert_eq!(pier.admitted.load(Ordering::Relaxed), 1);
    assert_eq!(pier.hub.registry().live_count(), 1);

    // A Pier with no paired book refuses the same way.
    pier.without_book.store(true, Ordering::Relaxed);
    let none = attach(
        broker.status_token().unwrap().to_owned(),
        ShareId::from_bytes(&[4; 16]),
    )
    .await;
    let after = none.wait_closed(STEP).await.expect("the Pier closes");
    assert!(after >= Duration::from_millis(240));
    assert!(!none.recording().received_anything());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_share_connection_is_read_only_and_a_detach_ends_the_share() {
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let mut op = pier.operator(Some(&broker)).await;
    let share = op.start(1).await;
    let connection = pier.attach(&broker, &share).await;
    pier.wait_attached(&op, 1).await;
    // Input, or any record but a key-frame request and a detach, closes it.
    connection
        .send_text(r#"{"type":"key_event","scan_code":4,"pressed":true,"sequence":1}"#.to_owned());
    closed(&connection).await;
    // The share itself lives: the broker may attach again.
    assert!(pier.hub.registry().is_live(&share));
    for _ in 0..200 {
        if op.session.attached_shares(1) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let again = pier.attach(&broker, &share).await;
    pier.wait_attached(&op, 1).await;
    again.request_keyframe();
    again.detach();
    let ended = op.ended().await;
    assert_eq!(ended.share_id, share);
    assert_eq!(ended.reason, ShareEndReason::BrokerDetached);
    closed(&again).await;
}

/// Every condition a share ends on: the Deck is told with the reason, the
/// share connection is closed, the share is forgotten and the fan-out is empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_end_condition_ends_the_share_closes_its_connection_and_tells_the_deck() {
    type End = fn(&Pier, &Op, &ShareId);
    fn cond(
        name: &'static str,
        reason: ShareEndReason,
        end: End,
    ) -> (&'static str, ShareEndReason, End) {
        (name, reason, end)
    }
    let conditions = vec![
        cond("stop sharing", ShareEndReason::Stopped, |_, op, share| {
            assert!(op
                .shares
                .on_deck_text(&ShareStopMsg::new(share.clone()).to_text()));
        }),
        cond("sign-out", ShareEndReason::SignedOut, |_, op, _| {
            op.feed.finish(end_reason_of(SessionEndReason::SignedOut));
        }),
        cond("lock", ShareEndReason::Locked, |_, op, _| {
            op.feed
                .finish(end_reason_of(SessionEndReason::DeskPrivacyLost));
        }),
        cond("disconnect", ShareEndReason::Disconnected, |_, op, _| {
            op.feed
                .finish(end_reason_of(SessionEndReason::ClientClosed));
        }),
        cond(
            "transport loss",
            ShareEndReason::Disconnected,
            |_, op, _| {
                op.feed
                    .finish(end_reason_of(SessionEndReason::TransportError));
            },
        ),
        cond("session end", ShareEndReason::SessionEnded, |_, op, _| {
            op.feed
                .finish(end_reason_of(SessionEndReason::HostShutdown));
        }),
        cond(
            "whole session failed",
            ShareEndReason::SessionEnded,
            |_, op, _| {
                op.feed.finish(end_reason_of(SessionEndReason::MediaEnded));
            },
        ),
        // Read by the Pier's own refresher from the file, not called by the test.
        cond("policy", ShareEndReason::Blocked, |pier, _, _| {
            pier.write_policy("blocked");
        }),
        cond(
            "broker unpaired",
            ShareEndReason::BrokerUnpaired,
            |pier, _, _| {
                assert!(pier.book.revoke_all().unwrap() > 0);
            },
        ),
    ];
    for (name, reason, end) in conditions {
        let pier = Pier::start();
        let broker = pier.paired_broker().await;
        let mut op = pier.operator(Some(&broker)).await;
        op.notice_of(SHARE_AVAILABLE).await;
        let share = op.start(1).await;
        let connection = pier.attach(&broker, &share).await;
        pier.wait_attached(&op, 1).await;
        end(&pier, &op, &share);
        let ended = op.ended().await;
        assert_eq!(ended.share_id, share, "{name}");
        assert_eq!(ended.reason, reason, "{name}");
        closed(&connection).await;
        assert!(!pier.hub.registry().is_live(&share), "{name}");
        assert_eq!(pier.hub.registry().live_count(), 0, "{name}");
        for _ in 0..200 {
            if op.session.attached_shares(1) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(op.session.attached_shares(1), 0, "{name}");
        // The broker cannot attach to what ended: silent, after the floor.
        let late = pier.attach(&broker, &share).await;
        let after = late.wait_closed(STEP).await.expect("refused");
        assert!(after >= Duration::from_millis(240), "{name}");
        assert!(!late.recording().received_anything(), "{name}");
    }
}

#[test]
fn an_attachment_ends_its_shares_for_the_reason_it_ended() {
    use SessionEndReason as Ended;
    for (ended, share) in [
        (Ended::ClientClosed, ShareEndReason::Disconnected),
        (Ended::ReadLivenessTimeout, ShareEndReason::Disconnected),
        (Ended::TransportError, ShareEndReason::Disconnected),
        (Ended::WriterEnded, ShareEndReason::Disconnected),
        (Ended::SignedOut, ShareEndReason::SignedOut),
        (Ended::MediaEnded, ShareEndReason::SessionEnded),
        (Ended::DeskPrivacyLost, ShareEndReason::Locked),
        (Ended::HostShutdown, ShareEndReason::SessionEnded),
        (Ended::ServiceStopped, ShareEndReason::SessionEnded),
        (Ended::ProtocolError, ShareEndReason::SessionEnded),
        (Ended::ConsoleTakenOver, ShareEndReason::SessionEnded),
        (Ended::OwnerRetired, ShareEndReason::SessionEnded),
    ] {
        assert_eq!(end_reason_of(ended), share, "{ended:?}");
    }
}

/// L1: the administrator edits `sharing` in `pier.json` while a Deck is
/// served; the Pier is not restarted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changed_sharing_key_is_followed_in_both_directions_without_a_restart() {
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let mut op = pier.operator(Some(&broker)).await;
    assert!(
        ShareAvailableMsg::read(&op.notice_of(SHARE_AVAILABLE).await)
            .unwrap()
            .available
    );
    let share = op.start(1).await;
    let connection = pier.attach(&broker, &share).await;
    pier.wait_attached(&op, 1).await;

    // Allowed -> blocked: the share ends with its reason, the button is shown
    // disabled, a start is refused.
    pier.write_policy("blocked");
    let disabled = ShareAvailableMsg::read(&op.notice_of(SHARE_AVAILABLE).await).unwrap();
    assert!(!disabled.available && disabled.reason.is_some());
    let ended = op.ended().await;
    assert_eq!(
        (ended.share_id.clone(), ended.reason),
        (share.clone(), ShareEndReason::Blocked)
    );
    closed(&connection).await;
    op.shares.on_deck_text(&ShareStartMsg::new(1).to_text());
    op.notice_of(SHARE_REFUSED).await;

    // A document the Pier's loader would refuse keeps the last valid policy:
    // not JSON, an unknown token, valid JSON that is not a Pier configuration,
    // a Pier configuration with an unknown key (and `allowed` in it).
    for refused in [
        "{ not json".to_owned(),
        config_with(Some("sometimes")),
        r#"{"sharing":"allowed"}"#.to_owned(),
        config_with(Some("allowed")).replacen('{', r#"{"bogus_key": 1,"#, 1),
    ] {
        std::fs::write(&pier.config, refused).unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    std::fs::remove_file(&pier.config).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    op.shares.on_deck_text(&ShareStartMsg::new(1).to_text());
    op.notice_of(SHARE_REFUSED).await;

    // Blocked -> allowed: offered again, and a share can be started.
    pier.write_policy("allowed");
    let offered = ShareAvailableMsg::read(&op.notice_of(SHARE_AVAILABLE).await).unwrap();
    assert!(offered.available);
    op.start(1).await;
}

#[test]
fn the_last_valid_sharing_policy_is_kept_when_the_file_cannot_be_read() {
    let directory = std::env::temp_dir().join(format!("arcen-policy-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("pier.json");
    let mut reader = PolicyReader::new(Some(file.clone()), SharingPolicy::Allowed);
    // Nothing to read yet: what the Pier loaded.
    assert_eq!(reader.read(), SharingPolicy::Allowed);
    std::fs::write(&file, config_with(Some("blocked"))).unwrap();
    assert_eq!(reader.read(), SharingPolicy::Blocked);
    let schema_invalid = config_with(Some("allowed")).replacen('{', r#"{"bogus_key": 1,"#, 1);
    for unreadable in [
        "{ not json".to_owned(),
        config_with(Some("sometimes")),
        // Valid JSON that the Pier's schema refuses changes nothing, whatever
        // it says of `sharing`.
        r#"{"sharing":"allowed"}"#.to_owned(),
        schema_invalid,
        String::new(),
    ] {
        std::fs::write(&file, &unreadable).unwrap();
        assert_eq!(reader.read(), SharingPolicy::Blocked, "{unreadable}");
    }
    std::fs::remove_file(&file).unwrap();
    assert_eq!(reader.read(), SharingPolicy::Blocked);
    // A valid configuration without the key is allowed, as the Pier reads it.
    std::fs::write(&file, config_with(None)).unwrap();
    assert_eq!(reader.read(), SharingPolicy::Allowed);
    let _ = std::fs::remove_dir_all(&directory);
}

/// L2: the joined desktop locks while the Deck is still attached and the
/// session goes on; the share ends with `locked`, and nothing is started
/// while it is locked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_native_desktop_lock_ends_the_share_while_the_session_goes_on() {
    let locked = Arc::new(AtomicBool::new(false));
    let probe: LockProbe = {
        let locked = Arc::clone(&locked);
        Arc::new(move || {
            let locked = Arc::clone(&locked);
            Box::pin(async move { Some(locked.load(Ordering::Relaxed)) })
        })
    };
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let mut op = pier.operator_with(Some(&broker), Some(probe)).await;
    // Not before the Pier has read the desktop once.
    let share = op.start_when_ready(1).await;
    let connection = pier.attach(&broker, &share).await;
    pier.wait_attached(&op, 1).await;
    locked.store(true, Ordering::Relaxed);
    let ended = op.ended().await;
    assert_eq!(
        (ended.share_id, ended.reason),
        (share, ShareEndReason::Locked)
    );
    closed(&connection).await;
    op.shares.on_deck_text(&ShareStartMsg::new(1).to_text());
    op.notice_of(SHARE_REFUSED).await;
    // Unlocked: the same session may share again.
    locked.store(false, Ordering::Relaxed);
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        op.shares.on_deck_text(&ShareStartMsg::new(1).to_text());
        let text = op.notice().await;
        if session_text_type(&text).as_deref() == Some(SHARE_STARTED) {
            return;
        }
    }
    panic!("a share was never started after the unlock");
}

/// What logind reports for a locked X11 and a locked Wayland desktop is what
/// the probe reads (`LockedHint`).
#[test]
fn logind_locked_hint_is_read_for_x11_and_wayland_desktops() {
    for session_type in ["x11", "wayland"] {
        let properties = format!(
            "Id=7\nUser=1001\nName=artist\nSeat=seat0\nVTNr=2\nTTY=tty2\nClass=user\n\
             Type={session_type}\nState=active\nActive=yes\nRemote=no\nService=gdm-password\n\
             LockedHint=yes\nLeader=4242\nDesktop=gnome\n"
        );
        let fact = arcen_session::console_session::ConsoleSessionFact::from_properties(&properties)
            .expect("a session");
        assert!(fact.locked, "{session_type}");
    }
}

/// L3: a start can never be left in the process-wide registry by an
/// attachment that is ending (the driver serializes them now).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_racing_the_end_of_the_attachment_is_never_left_in_the_registry() {
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    for round in 0..40 {
        let op = pier.operator(Some(&broker)).await;
        let start = ShareStartMsg::new(1 + (round % 2)).to_text();
        let (shares, session) = (op.shares.clone(), Arc::clone(&op.session));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..50 {
                    shares.on_deck_text(&start);
                }
            });
            scope.spawn(|| session.close());
        });
        // Whatever the interleaving, nothing of the attachment is left, and a
        // start after the end is refused without a trace.
        assert_eq!(pier.hub.registry().live_count(), 0, "round {round}");
        shares.on_deck_text(&start);
        assert_eq!(pier.hub.registry().live_count(), 0, "round {round}");
    }
}

/// L4: the send queue's own key frame clears what a share's need waits for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_frame_in_the_send_queue_answers_the_request_a_share_waits_for() {
    use crate::media::capenc::test_support::fake_idr;
    let (idr, mut asked) = fake_idr();
    let queue = crate::session::client::FrameQueue::new(idr.clone());
    let now = Instant::now();
    let stale = arcen_media::share_fanout::KEY_FRAME_INTERVAL;
    assert!(idr.request_for_share(now, stale));
    assert!(!idr.request_for_share(now, stale));
    queue.enqueue(vec![FrameType::VideoH264 as u8; 32], true);
    assert!(
        idr.request_for_share(now, stale),
        "a key frame was produced"
    );
    assert!(asked.try_recv().is_ok() && asked.try_recv().is_ok());
}

/// A scripted logind: what it answers now, and how often it was asked.
#[derive(Clone)]
struct Logind {
    answer: Arc<std::sync::Mutex<Option<bool>>>,
    /// While set, a probe never answers (a hung `loginctl`).
    hung: Arc<AtomicBool>,
}

impl Logind {
    fn new(answer: Option<bool>, hung: bool) -> Self {
        Self {
            answer: Arc::new(std::sync::Mutex::new(answer)),
            hung: Arc::new(AtomicBool::new(hung)),
        }
    }

    fn probe(&self) -> LockProbe {
        let logind = self.clone();
        Arc::new(move || {
            let logind = logind.clone();
            Box::pin(async move {
                if logind.hung.load(Ordering::Relaxed) {
                    std::future::pending::<()>().await;
                }
                *logind.answer.lock().unwrap()
            })
        })
    }
}

/// L2: the operator's lanes never wait for the lock probe, an unanswered probe
/// is unknown (never "unlocked"), and once logind answers, a real locked and
/// then unlocked reading closes and reopens the share gate.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unanswered_lock_probe_never_delays_the_operator_and_never_means_unlocked() {
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let logind = Logind::new(None, true);
    let started = Instant::now();
    let mut op = pier
        .operator_with(Some(&broker), Some(logind.probe()))
        .await;
    // Direct traffic begins at once on the real lane writers: nothing waited.
    let running = start_writers(&op.pair);
    let mut deck_video = PeerLaneReader::new(&op.pair.deck, LaneRole::Video);
    running.video.enqueue(video(0, true, 0, 4096), true);
    let frame = next_frame(&mut deck_video).await;
    assert!(!frame.is_empty());
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "the operator waited {:?}",
        started.elapsed()
    );
    // The probe has not answered: a start is refused, not admitted.
    op.shares.on_deck_text(&ShareStartMsg::new(1).to_text());
    op.notice_of(SHARE_REFUSED).await;
    // logind answers "locked": still refused. Then "unlocked": admitted.
    logind.hung.store(false, Ordering::Relaxed);
    *logind.answer.lock().unwrap() = Some(true);
    tokio::time::sleep(Duration::from_millis(2600)).await;
    op.shares.on_deck_text(&ShareStartMsg::new(1).to_text());
    op.notice_of(SHARE_REFUSED).await;
    *logind.answer.lock().unwrap() = Some(false);
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        op.shares.on_deck_text(&ShareStartMsg::new(1).to_text());
        let text = op.notice().await;
        if session_text_type(&text).as_deref() == Some(SHARE_STARTED) {
            running.writers.abort();
            return;
        }
    }
    panic!("a share was never started after the unlock");
}

/// L2/R2-01: a lock transition and a start are serialized; whichever came
/// first, no share survives the lock, and none starts while it holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_racing_a_desktop_lock_never_leaves_a_share_behind() {
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    for round in 0..40 {
        let op = pier.operator(Some(&broker)).await;
        let start = ShareStartMsg::new(1 + (round % 2)).to_text();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..50 {
                    op.shares.on_deck_text(&start);
                }
            });
            scope.spawn(|| {
                op.session
                    .apply_native_state(&NativeStateReport::new(true, false, false, 1))
            });
        });
        assert_eq!(pier.hub.registry().live_count(), 0, "round {round}");
        op.shares.on_deck_text(&start);
        assert_eq!(pier.hub.registry().live_count(), 0, "round {round}");
    }
}

/// L2: every bound desktop that has a logind session is followed (a joined
/// console, and a desktop Arcen created through logind), and one that has none
/// is not.
#[test]
fn the_lock_of_every_bound_logind_desktop_is_followed() {
    use crate::session::lifecycle::SessionMetadata;
    let metadata = |session_id: &str, console: bool| SessionMetadata {
        username: "artist".into(),
        uid: 1001,
        session_id: session_id.into(),
        session_type: "x11".into(),
        desktop: "gnome".into(),
        display: String::new(),
        agent_pid: 4242,
        generation: 1,
        reconnected: false,
        timezone: None,
        multi_monitor_plan: None,
        multi_monitor_carrier: None,
        audio: None,
        wayland: None,
        requested_outputs: None,
        x11_desktop_depth: None,
        native_seat: None,
        console,
        console_guest: false,
        console_layout_kept: None,
        console_shown_outputs: None,
        console_desk_privacy: None,
    };
    assert_eq!(lock_session_id(&metadata("4", true)), Some("4"));
    assert_eq!(lock_session_id(&metadata("c9", false)), Some("c9"));
    assert_eq!(lock_session_id(&metadata("", false)), None);
}

/// R2-02 on this Pier: a control lane that is full for a while loses no text;
/// it is delivered when the lane has room again, with no other state change.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_control_lane_loses_no_share_text() {
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let mut op = pier.operator(Some(&broker)).await;
    op.notice_of(SHARE_AVAILABLE).await;
    op.full.store(true, Ordering::Relaxed);
    op.shares.on_deck_text(&ShareStartMsg::new(1).to_text());
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(op.notices.try_recv().is_err(), "the lane accepted nothing");
    op.full.store(false, Ordering::Relaxed);
    let started = ShareStartedMsg::read(&op.notice_of(SHARE_STARTED).await).unwrap();
    assert!(pier.hub.registry().is_live(&started.share_id));
}

/// R2-04 on this Pier: an attachment cancelled before it could clean up
/// (dropped, never finished) still ends its shares and closes their
/// connections.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attachment_dropped_without_finishing_ends_its_shares() {
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let mut op = pier.operator(Some(&broker)).await;
    let share = op.start(1).await;
    let connection = pier.attach(&broker, &share).await;
    pier.wait_attached(&op, 1).await;
    drop(op);
    closed(&connection).await;
    assert_eq!(pier.hub.registry().live_count(), 0);
}

/// R2-04: the owner of the shares lives in the operator's scope alone. A scope
/// that is cancelled (aborted) before it could clean up still closes the shares,
/// whatever handle a spawned task still holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_operator_scope_ends_the_shares_whatever_a_task_still_holds() {
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let mut op = pier.operator(Some(&broker)).await;
    let share = op.start(1).await;
    let connection = pier.attach(&broker, &share).await;
    pier.wait_attached(&op, 1).await;
    // The dispatcher's handle, kept alive outside the scope that is aborted.
    let dispatcher_handle = op.shares.clone();
    let Op { feed, pair, .. } = op;
    let scope = tokio::spawn(async move {
        let _owned = (feed, pair);
        std::future::pending::<()>().await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    scope.abort();
    closed(&connection).await;
    assert_eq!(pier.hub.registry().live_count(), 0);
    // The surviving handle starts nothing.
    dispatcher_handle.on_deck_text(&ShareStartMsg::new(1).to_text());
    assert_eq!(pier.hub.registry().live_count(), 0);
}

/// R3-07: on a native end that sends the terminal Close (the desk lost its
/// privacy; the joined session was signed out), a connected Deck reads every
/// `share_ended` before the Close, in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_final_share_texts_reach_the_control_lane_before_the_terminal_close() {
    use super::super::{close_with_reason, ControlSender, WriterControl};
    use tokio_tungstenite::tungstenite::Message;
    for (reason, expected) in [
        (
            end_reason_of(SessionEndReason::DeskPrivacyLost),
            ShareEndReason::Locked,
        ),
        (
            end_reason_of(SessionEndReason::SignedOut),
            ShareEndReason::SignedOut,
        ),
    ] {
        let pier = Pier::start();
        let broker = pier.paired_broker().await;
        let pair = pair_with(LaneRoleSet::for_grant(true)).await;
        let (control, mut writer) = ControlSender::channel(8);
        let note = Arc::new(ViaBrokerNote::new(Arc::clone(&pier.book), address(SOURCE)));
        let via = serde_json::to_string(&ViaBrokerMsg::new(broker.fingerprint())).unwrap();
        assert!(note.offer(&via));
        let sender = control.clone();
        let feed = ShareFeed::start(FeedInit {
            owner: pier
                .hub
                .open_session(next_session_key(), &pair.pier, address(SOURCE)),
            via: Some(note),
            monitors: vec![1, 2],
            send: Arc::new(move |text: &str| {
                sender.send_best_effort(Message::Text(text.to_owned()), "share")
            }),
            request_key_frame: Arc::new(|_| true),
            lock_probe: None,
            lock_events: None,
        });
        let shares = feed.handle();
        // Two live shares; the Deck has not read the control lane yet.
        for monitor in [1, 2] {
            shares.on_deck_text(&ShareStartMsg::new(monitor).to_text());
        }
        let mut started = 0;
        while started < 2 {
            let Some(WriterControl::Message(Message::Text(text))) = writer.recv().await else {
                panic!("a control message");
            };
            if session_text_type(&text).as_deref() == Some(SHARE_STARTED) {
                started += 1;
            }
        }
        assert_eq!(pier.hub.registry().live_count(), 2);
        // The Deck's side of the control lane: what it reads, in order, until
        // the Close; it also answers the barrier the Close is followed by.
        let reader = tokio::spawn(async move {
            let mut ended = Vec::new();
            while let Some(message) = writer.recv().await {
                match message {
                    WriterControl::Message(Message::Text(text))
                        if session_text_type(&text).as_deref() == Some(SHARE_ENDED) =>
                    {
                        ended.push(ShareEndedMsg::read(&text).unwrap().reason);
                    }
                    WriterControl::Message(Message::Close(_)) => return (ended, true),
                    WriterControl::Barrier(done) => {
                        let _ = done.send(());
                    }
                    WriterControl::Message(_) => {}
                }
            }
            (ended, false)
        });
        // The terminal decision: end the shares, then Close.
        super::super::close_after_shares(
            &feed,
            &control,
            reason,
            close_with_reason("the desk is no longer private"),
            "test_close",
        )
        .await;
        let (ended, closed) = tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .expect("the Close reached the control lane")
            .unwrap();
        assert!(closed, "the Close was sent");
        // Both `share_ended` were read before the Close.
        assert_eq!(ended, vec![expected, expected]);
    }
}

/// L2: a lock and an unlock that both happen between two polls are still seen,
/// through logind's own events, in order: the share ends with `locked` although
/// every poll read "unlocked".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lock_and_unlock_between_two_polls_still_end_the_share() {
    // Every poll finds the desktop unlocked.
    let logind = Logind::new(Some(false), false);
    // logind's event source: the sender is kept for the test to use.
    let sender: Arc<std::sync::Mutex<Option<mpsc::UnboundedSender<bool>>>> = Arc::default();
    let follow: LockFollow = {
        let sender = Arc::clone(&sender);
        Arc::new(move |events| {
            // The first reading, as the real follower sends it.
            events.send(false).unwrap();
            *sender.lock().unwrap() = Some(events);
            Box::pin(std::future::pending::<()>())
        })
    };
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let mut op = pier
        .operator_following(Some(&broker), Some(logind.probe()), Some(follow))
        .await;
    let share = op.start_when_ready(1).await;
    let connection = pier.attach(&broker, &share).await;
    pier.wait_attached(&op, 1).await;
    let events = loop {
        if let Some(events) = sender.lock().unwrap().clone() {
            break events;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    // Locked and unlocked again, back to back: no poll could see the lock.
    events.send(true).unwrap();
    events.send(false).unwrap();
    let ended = op.ended().await;
    assert_eq!(
        (ended.share_id, ended.reason),
        (share, ShareEndReason::Locked)
    );
    closed(&connection).await;
    // The desktop is unlocked again: the same session may share again.
    op.start_when_ready(1).await;
}

/// L2: a poll that is still waiting when a lock event arrives neither delays
/// the event nor, answering "unlocked" afterwards, undoes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pending_poll_never_delays_or_overwrites_a_lock_event() {
    let asked = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    // A poll that waits to be released, then reads "unlocked": older than the event.
    let probe: LockProbe = {
        let (asked, release) = (Arc::clone(&asked), Arc::clone(&release));
        Arc::new(move || {
            let (asked, release) = (Arc::clone(&asked), Arc::clone(&release));
            Box::pin(async move {
                asked.notify_one();
                release.notified().await;
                Some(false)
            })
        })
    };
    let sender: Arc<std::sync::Mutex<Option<mpsc::UnboundedSender<bool>>>> = Arc::default();
    let follow: LockFollow = {
        let sender = Arc::clone(&sender);
        Arc::new(move |events| {
            // The first reading, as the real follower sends it.
            events.send(false).unwrap();
            *sender.lock().unwrap() = Some(events);
            Box::pin(std::future::pending::<()>())
        })
    };
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let mut op = pier
        .operator_following(Some(&broker), Some(probe), Some(follow))
        .await;
    // The event source alone opened the gate: the poll has not answered.
    let share = op.start_when_ready(1).await;
    let connection = pier.attach(&broker, &share).await;
    pier.wait_attached(&op, 1).await;
    asked.notified().await;
    let events = sender.lock().unwrap().clone().unwrap();
    events.send(true).unwrap();
    let ended = op.ended().await;
    assert_eq!(
        (ended.share_id, ended.reason),
        (share, ShareEndReason::Locked)
    );
    closed(&connection).await;
    // The old poll answers "unlocked" now: it must not reopen the gate.
    release.notify_one();
    tokio::time::sleep(Duration::from_millis(300)).await;
    op.shares.on_deck_text(&ShareStartMsg::new(1).to_text());
    op.notice_of(SHARE_REFUSED).await;
}

/// A follower whose subscription the test controls: it sends nothing until told,
/// and its attempt ends when `stop` is notified.
struct HeldFollower {
    sender: Arc<std::sync::Mutex<Option<mpsc::UnboundedSender<bool>>>>,
    stop: Arc<tokio::sync::Notify>,
    follow: LockFollow,
}

impl HeldFollower {
    fn new() -> Self {
        let sender: Arc<std::sync::Mutex<Option<mpsc::UnboundedSender<bool>>>> = Arc::default();
        let stop = Arc::new(tokio::sync::Notify::new());
        let follow: LockFollow = {
            let (sender, stop) = (Arc::clone(&sender), Arc::clone(&stop));
            Arc::new(move |events| {
                *sender.lock().unwrap() = Some(events);
                let stop = Arc::clone(&stop);
                Box::pin(async move { stop.notified().await })
            })
        };
        Self {
            sender,
            stop,
            follow,
        }
    }

    /// The current attempt's sender, once the Pier has started following.
    async fn subscribed(&self) -> mpsc::UnboundedSender<bool> {
        loop {
            if let Some(events) = self.sender.lock().unwrap().take() {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// L2: with a follower, a successful poll alone never opens the gate; only the
/// follower's first reading after subscribing does. Then a lock and an unlock
/// queued behind it still end the share.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_poll_never_opens_the_gate_before_the_follower_has_subscribed() {
    let logind = Logind::new(Some(false), false);
    let held = HeldFollower::new();
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let mut op = pier
        .operator_following(
            Some(&broker),
            Some(logind.probe()),
            Some(held.follow.clone()),
        )
        .await;
    // Polls have answered "unlocked" by now; the follower has said nothing.
    tokio::time::sleep(Duration::from_millis(500)).await;
    op.shares.on_deck_text(&ShareStartMsg::new(1).to_text());
    op.notice_of(SHARE_REFUSED).await;
    let events = held.subscribed().await;
    events.send(false).unwrap();
    let share = op.start_when_ready(1).await;
    let connection = pier.attach(&broker, &share).await;
    pier.wait_attached(&op, 1).await;
    events.send(true).unwrap();
    events.send(false).unwrap();
    let ended = op.ended().await;
    assert_eq!(
        (ended.share_id, ended.reason),
        (share, ShareEndReason::Locked)
    );
    closed(&connection).await;
}

/// L2: losing the follower's subscription ends the shares and suspends starts,
/// although every poll says "unlocked"; a fresh reading after the next
/// subscription re-arms.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn losing_event_coverage_ends_the_share_until_a_fresh_reading() {
    let logind = Logind::new(Some(false), false);
    let held = HeldFollower::new();
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let mut op = pier
        .operator_following(
            Some(&broker),
            Some(logind.probe()),
            Some(held.follow.clone()),
        )
        .await;
    // Kept alive: dropping the sender would itself end the coverage.
    let first = held.subscribed().await;
    first.send(false).unwrap();
    let share = op.start_when_ready(1).await;
    let connection = pier.attach(&broker, &share).await;
    pier.wait_attached(&op, 1).await;
    held.stop.notify_one();
    let ended = op.ended().await;
    assert_eq!(
        (ended.share_id, ended.reason),
        (share, ShareEndReason::Locked)
    );
    closed(&connection).await;
    // Polls still answer "unlocked", yet nothing starts without events.
    op.shares.on_deck_text(&ShareStartMsg::new(1).to_text());
    op.notice_of(SHARE_REFUSED).await;
    // The follower subscribes again (after its pause): a fresh reading re-arms.
    let second = held.subscribed().await;
    second.send(false).unwrap();
    op.start_when_ready(1).await;
    drop((first, second));
}

/// A feed with two live shares and a Deck's control lane reading in order:
/// runs `end` (the attachment's terminal decision, then the Close) and
/// returns every `share_ended` reason the Deck read before the Close, and
/// whether the Close was read at all.
async fn ended_before_close<F, Fut>(end: F) -> (Vec<ShareEndReason>, bool)
where
    F: FnOnce(Arc<ShareFeed>, super::super::ControlSender) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    ended_with_shares(&[1, 2], end).await
}

/// [`ended_before_close`] with shares started on `starts` (of monitors 1..=3).
async fn ended_with_shares<F, Fut>(starts: &[u16], end: F) -> (Vec<ShareEndReason>, bool)
where
    F: FnOnce(Arc<ShareFeed>, super::super::ControlSender) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    use super::super::{close_with_reason, ControlSender, WriterControl};
    use tokio_tungstenite::tungstenite::Message;
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let pair = pair_with(LaneRoleSet::for_grant(true)).await;
    let (control, mut writer) = ControlSender::channel(8);
    let note = Arc::new(ViaBrokerNote::new(Arc::clone(&pier.book), address(SOURCE)));
    let via = serde_json::to_string(&ViaBrokerMsg::new(broker.fingerprint())).unwrap();
    assert!(note.offer(&via));
    let sender = control.clone();
    let feed = Arc::new(ShareFeed::start(FeedInit {
        owner: pier
            .hub
            .open_session(next_session_key(), &pair.pier, address(SOURCE)),
        via: Some(note),
        monitors: vec![1, 2, 3],
        send: Arc::new(move |text: &str| {
            sender.send_best_effort(Message::Text(text.to_owned()), "share")
        }),
        request_key_frame: Arc::new(|_| true),
        lock_probe: None,
        lock_events: None,
    }));
    for &monitor in starts {
        feed.handle()
            .on_deck_text(&ShareStartMsg::new(monitor).to_text());
    }
    let mut started = 0;
    while started < starts.len() {
        let Some(WriterControl::Message(Message::Text(text))) = writer.recv().await else {
            panic!("a control message");
        };
        if session_text_type(&text).as_deref() == Some(SHARE_STARTED) {
            started += 1;
        }
    }
    let reader = tokio::spawn(async move {
        let mut ended = Vec::new();
        while let Some(message) = writer.recv().await {
            match message {
                WriterControl::Message(Message::Text(text))
                    if session_text_type(&text).as_deref() == Some(SHARE_ENDED) =>
                {
                    ended.push(ShareEndedMsg::read(&text).unwrap().reason);
                }
                WriterControl::Message(Message::Close(_)) => return (ended, true),
                WriterControl::Barrier(done) => {
                    let _ = done.send(());
                }
                WriterControl::Message(_) => {}
            }
        }
        (ended, false)
    });
    end(Arc::clone(&feed), control.clone()).await;
    if control
        .send_required(close_with_reason("the desktop ended"), "test_close")
        .await
    {
        let _ = control.barrier().await;
    }
    tokio::time::timeout(Duration::from_secs(10), reader)
        .await
        .expect("the Close reached the control lane")
        .unwrap()
}

fn desk_updates(
    ended: bool,
) -> (
    tokio::sync::watch::Sender<crate::session::launcher::ConsoleDeskNow>,
    crate::session::launcher::ConsoleDeskUpdates,
) {
    tokio::sync::watch::channel(crate::session::launcher::ConsoleDeskNow {
        session_ended: ended,
        ..Default::default()
    })
}

/// L2 (#1064): the desktop under the attachment ends: the Deck reads one
/// `share_ended` per share, with the reason the evidence supports, before the
/// Close. A genuine crash or vanished agent is `session_ended`, never a guessed
/// sign-out; native proof is `signed_out`; a desktop that stayed locked is `locked`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_desktop_that_ends_tells_each_share_why_before_the_close() {
    use super::super::{
        end_shares_before_close, DESKTOP_ENDED_REASON, DESKTOP_STAYED_LOCKED_REASON,
        MONITOR_KEEPS_FAILING,
    };
    let two = |reason| vec![reason, reason];
    // An agent that vanished with no logind proof available (a created desktop).
    let (ended, closed) = ended_before_close(|feed, _| async move {
        end_shares_before_close(
            &feed,
            None,
            SessionEndReason::MediaEnded,
            DESKTOP_ENDED_REASON,
        )
        .await
    })
    .await;
    assert!(closed);
    assert_eq!(ended, two(ShareEndReason::SessionEnded));
    // Native proof already in hand.
    let (_keep, updates) = desk_updates(true);
    let mut updates = updates;
    let (ended, closed) = ended_before_close(|feed, _| async move {
        end_shares_before_close(
            &feed,
            Some(&mut updates),
            SessionEndReason::MediaEnded,
            DESKTOP_ENDED_REASON,
        )
        .await
    })
    .await;
    assert!(closed);
    assert_eq!(ended, two(ShareEndReason::SignedOut));
    // The capture failed with a still-live joined session: no wait, no sign-out.
    let (_keep, mut updates) = desk_updates(false);
    let started = Instant::now();
    let (ended, _) = ended_before_close(|feed, _| async move {
        end_shares_before_close(
            &feed,
            Some(&mut updates),
            SessionEndReason::MediaEnded,
            MONITOR_KEEPS_FAILING,
        )
        .await
    })
    .await;
    assert_eq!(ended, two(ShareEndReason::SessionEnded));
    assert!(started.elapsed() < Duration::from_secs(2));
    // A desktop that stayed locked while attached.
    let (ended, _) = ended_before_close(|feed, _| async move {
        end_shares_before_close(
            &feed,
            None,
            SessionEndReason::MediaEnded,
            DESKTOP_STAYED_LOCKED_REASON,
        )
        .await
    })
    .await;
    assert_eq!(ended, two(ShareEndReason::Locked));
}

/// L2 (#1064): the compositor can exit before logind proves the sign-out. The
/// proof that arrives within the settle bound wins (`signed_out`); a proof
/// that never arrives loses to the bound (`session_ended`, once, not hanging).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sign_out_proof_racing_the_desktop_loss_wins_only_within_the_settle_bound() {
    use super::super::{end_shares_before_close, DESKTOP_ENDED_REASON};
    let (proof, mut updates) = desk_updates(false);
    let late = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        proof.send_modify(|now| now.session_ended = true);
        proof
    });
    let (ended, closed) = ended_before_close(|feed, _| async move {
        end_shares_before_close(
            &feed,
            Some(&mut updates),
            SessionEndReason::MediaEnded,
            DESKTOP_ENDED_REASON,
        )
        .await
    })
    .await;
    assert!(closed);
    assert_eq!(ended, vec![ShareEndReason::SignedOut; 2]);
    drop(late.await.unwrap());
    // No proof: the wait is bounded and the answer is not a sign-out.
    let (_proof, mut updates) = desk_updates(false);
    let started = Instant::now();
    let (ended, closed) = ended_before_close(|feed, _| async move {
        end_shares_before_close(
            &feed,
            Some(&mut updates),
            SessionEndReason::InputLost,
            "session input could not be restored",
        )
        .await
    })
    .await;
    assert!(closed);
    assert_eq!(ended, vec![ShareEndReason::SessionEnded; 2]);
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(3), "settled: {waited:?}");
    assert!(waited < Duration::from_secs(8), "bounded: {waited:?}");
}

/// L2 (#1064): with nothing shared the sign-out settlement never delays the
/// teardown, whatever the desk receiver says.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unshared_desktop_loss_is_never_delayed_by_the_sign_out_settlement() {
    use super::super::{end_shares_before_close, DESKTOP_ENDED_REASON};
    for (end, reason) in [
        (SessionEndReason::MediaEnded, DESKTOP_ENDED_REASON),
        (
            SessionEndReason::InputLost,
            "session input was taken by another connection",
        ),
    ] {
        let (_proof, mut updates) = desk_updates(false);
        let started = Instant::now();
        let (ended, closed) = ended_with_shares(&[], |feed, _| async move {
            end_shares_before_close(&feed, Some(&mut updates), end, reason).await
        })
        .await;
        assert!(closed);
        assert!(ended.is_empty());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }
}

/// L2 (#1064): while a share's reason is settled, no share may start, the
/// attachment's media and input stop at once, and only the `share_ended` text
/// waits for the proof.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settling_a_reason_stops_admission_media_and_input_and_delays_only_the_text() {
    use super::super::{end_shares_before_close, DESKTOP_ENDED_REASON};
    let (proof, mut updates) = desk_updates(false);
    let (ended, closed) = ended_with_shares(&[1, 2], |feed, _| async move {
        // The real halt, on a real worker task.
        let worker = tokio::spawn(std::future::pending::<()>());
        feed.on_halt({
            let (abort, input) = (
                worker.abort_handle(),
                std::sync::Mutex::new(None::<crate::input::PierInput>),
            );
            move || {
                let _ = super::super::lane_workers::halt_input(&input, &abort);
            }
        });
        let settling = {
            let feed = Arc::clone(&feed);
            tokio::spawn(async move {
                end_shares_before_close(
                    &feed,
                    Some(&mut updates),
                    SessionEndReason::MediaEnded,
                    DESKTOP_ENDED_REASON,
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        // Input stopped and every share cancelled; only their reason waits.
        assert!(worker.await.unwrap_err().is_cancelled(), "halted at once");
        assert_eq!(feed.live_shares(), 0);
        assert!(!settling.is_finished(), "the reason waits for the proof");
        // A start during the settlement is refused: monitor 3 is served.
        feed.handle().on_deck_text(&ShareStartMsg::new(3).to_text());
        assert_eq!(feed.live_shares(), 0);
        proof.send_modify(|now| now.session_ended = true);
        settling.await.unwrap();
    })
    .await;
    assert!(closed);
    assert_eq!(ended, vec![ShareEndReason::SignedOut; 2]);
}

/// L2 (#1064): from `begin_end` on no media reaches a share and its connection
/// is closed; a broker detaching meanwhile changes nothing: the one
/// `share_ended` is the reason that follows, not `broker_detached`, and the
/// broker cannot attach again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_broker_detach_during_the_wait_still_ends_with_the_reason_and_media_stops() {
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let mut op = pier.operator(Some(&broker)).await;
    op.notice_of(SHARE_AVAILABLE).await;
    let share = op.start(1).await;
    let connection = pier.attach(&broker, &share).await;
    pier.wait_attached(&op, 1).await;
    op.video(&video(1, true, 0, 4096)).await;
    assert!(
        connection
            .wait_until(STEP, |recording| !recording.binaries.is_empty())
            .await
    );
    assert_eq!(op.feed.begin_end(), 1);
    closed(&connection).await;
    let seen = connection.recording().binaries.len();
    // Media after the cancellation, and the broker's own detach.
    op.video(&video(1, false, 1, 4096)).await;
    connection.detach();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(connection.recording().binaries.len(), seen);
    let late = pier.attach(&broker, &share).await;
    late.wait_closed(STEP).await.expect("refused");
    assert!(!late.recording().received_anything());
    // The Deck has been told nothing yet.
    while let Ok(text) = op.notices.try_recv() {
        assert_ne!(session_text_type(&text).as_deref(), Some(SHARE_ENDED));
    }
    op.feed.finish_flushing(ShareEndReason::SignedOut).await;
    let ended = op.ended().await;
    assert_eq!(
        (ended.share_id, ended.reason),
        (share, ShareEndReason::SignedOut)
    );
}

/// L2 (#1064): the lock watcher cannot use up a cancelled batch: losing the
/// follower's coverage during the settlement does not end the shares as
/// `locked`; the proof that follows still ends each with `signed_out`, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn losing_lock_coverage_during_the_wait_cannot_take_the_sign_out() {
    let logind = Logind::new(Some(false), false);
    let lose = Arc::new(tokio::sync::Notify::new());
    let follow: LockFollow = {
        let lose = Arc::clone(&lose);
        Arc::new(move |events| {
            // The first reading, as the real follower sends it; the
            // subscription then ends when told to.
            events.send(false).unwrap();
            let lose = Arc::clone(&lose);
            Box::pin(async move {
                lose.notified().await;
                drop(events);
            })
        })
    };
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let mut op = pier
        .operator_following(Some(&broker), Some(logind.probe()), Some(follow))
        .await;
    let share = op.start_when_ready(1).await;
    let connection = pier.attach(&broker, &share).await;
    pier.wait_attached(&op, 1).await;
    assert_eq!(op.feed.begin_end(), 1);
    closed(&connection).await;
    // Coverage is lost while the reason is settled.
    lose.notify_one();
    tokio::time::sleep(Duration::from_millis(500)).await;
    // The proof arrives.
    op.feed.finish_flushing(ShareEndReason::SignedOut).await;
    let ended = op.ended().await;
    assert_eq!(
        (ended.share_id, ended.reason),
        (share, ShareEndReason::SignedOut)
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(text) = op.notices.try_recv() {
        assert_ne!(session_text_type(&text).as_deref(), Some(SHARE_ENDED));
    }
}

/// Waits, within [`STEP`], until `begin_end` has closed the gate.
fn wait_for_gate_closed(gate: &LockGate) {
    let deadline = Instant::now() + STEP;
    while !gate.closed.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "begin_end closed the gate");
        std::thread::yield_now();
    }
}

/// A report of the lock watcher that is already inside the gate (the real
/// `LockGate::report` and `LockState`, on a thread of its own) when
/// `begin_end` is called. It waits, within [`STEP`], for `begin_end` to close
/// the gate, runs `during`, then reports `locked` and leaves. Returns once the
/// report is inside.
fn report_inside_the_gate(
    op: &Op,
    locked: bool,
    during: impl FnOnce() + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let (gate, session) = (Arc::clone(&op.feed.gate), Arc::clone(&op.session));
    let (inside_tx, inside_rx) = std::sync::mpsc::channel();
    let report = std::thread::spawn(move || {
        gate.report(|| {
            inside_tx.send(()).unwrap();
            wait_for_gate_closed(&gate);
            during();
            LockState {
                previous: Some(false),
                epoch: 0,
            }
            .event(&session, LockEvent::Locked(locked), &mut false);
        });
    });
    inside_rx.recv_timeout(STEP).expect("the report is inside");
    report
}

/// The `share_ended` notices the Deck was sent so far; anything that starts or
/// offers a share other than the notices a live share always gets fails.
fn ended_notices(op: &mut Op) -> Vec<ShareEndedMsg> {
    let mut ended = Vec::new();
    while let Ok(text) = op.notices.try_recv() {
        match session_text_type(&text).as_deref() {
            Some(SHARE_ENDED) => ended.push(ShareEndedMsg::read(&text).unwrap()),
            Some(SHARE_STATS | SHARE_AVAILABLE | SHARE_REFUSED) => {}
            other => panic!("unexpected notice {other:?}"),
        }
    }
    ended
}

/// L2 (#1080): a coverage loss the watcher is already reporting when
/// `begin_end` runs cannot finish across it as `locked`: the proof that follows
/// still ends the share with `signed_out`, once. Limit: the test cannot observe
/// whether the watcher reached the gate before the abort, so it can pass
/// without that contention.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_coverage_loss_in_flight_during_begin_end_cannot_take_the_sign_out() {
    let logind = Logind::new(Some(false), false);
    let lose = Arc::new(tokio::sync::Notify::new());
    let (lost_tx, mut lost_rx) = mpsc::unbounded_channel();
    let follow: LockFollow = {
        let lose = Arc::clone(&lose);
        Arc::new(move |events| {
            events.send(false).unwrap();
            let (lose, lost_tx) = (Arc::clone(&lose), lost_tx.clone());
            Box::pin(async move {
                lose.notified().await;
                drop(events);
                // The subscription is over: the follower now reports the loss.
                let _ = lost_tx.send(());
            })
        })
    };
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let mut op = pier
        .operator_following(Some(&broker), Some(logind.probe()), Some(follow))
        .await;
    let share = op.start_when_ready(1).await;
    let connection = pier.attach(&broker, &share).await;
    pier.wait_attached(&op, 1).await;
    // The report is held at the doorway while the coverage is lost.
    let gate = Arc::clone(&op.feed.gate);
    let held = gate.section.lock().unwrap();
    lose.notify_one();
    tokio::time::timeout(STEP, lost_rx.recv())
        .await
        .expect("the subscription ended in time");
    let owed = std::thread::scope(|scope| {
        let ending = scope.spawn(|| op.feed.begin_end());
        wait_for_gate_closed(&gate);
        drop(held);
        ending.join().unwrap()
    });
    assert_eq!(owed, 1);
    closed(&connection).await;
    op.feed.finish_flushing(ShareEndReason::SignedOut).await;
    let ended = op.ended().await;
    assert_eq!(
        (ended.share_id, ended.reason),
        (share, ShareEndReason::SignedOut)
    );
    assert!(ended_notices(&mut op).is_empty(), "one notice only");
}

/// L2 (#1085): a lock report already inside the gate when `begin_end` is called
/// finishes first, as `locked`. `begin_end` then owes nothing for those shares,
/// so the settlement is skipped, and the earlier end is neither duplicated nor
/// overridden by the sign-out that follows: the Deck reads one `share_ended`
/// (`locked`) per share and no `signed_out`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lock_report_already_inside_the_gate_keeps_its_end_and_skips_the_settlement() {
    use super::super::{end_shares_before_close, DESKTOP_ENDED_REASON};
    use arcen_session::console_session::wayland_attach::SIGN_OUT_SETTLE;
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let mut op = pier.operator(Some(&broker)).await;
    let first = op.start(1).await;
    let second = op.start(2).await;
    let report = report_inside_the_gate(&op, true, || {});
    let (proof, mut updates) = desk_updates(false);
    // The settlement would wait for the proof; skipped, it returns at once.
    tokio::time::timeout(
        SIGN_OUT_SETTLE / 2,
        end_shares_before_close(
            &op.feed,
            Some(&mut updates),
            SessionEndReason::MediaEnded,
            DESKTOP_ENDED_REASON,
        ),
    )
    .await
    .expect("nothing to settle: the shares had ended");
    report.join().unwrap();
    assert_eq!(op.feed.begin_end(), 0);
    // The sign-out proof that follows cannot override it either.
    proof.send_modify(|now| now.session_ended = true);
    end_shares_before_close(
        &op.feed,
        Some(&mut updates),
        SessionEndReason::MediaEnded,
        DESKTOP_ENDED_REASON,
    )
    .await;
    let mut ended: Vec<_> = ended_notices(&mut op)
        .into_iter()
        .map(|ended| (ended.share_id, ended.reason))
        .collect();
    ended.sort_by_key(|(id, _)| id.as_str().to_owned());
    let mut expected = vec![
        (first, ShareEndReason::Locked),
        (second, ShareEndReason::Locked),
    ];
    expected.sort_by_key(|(id, _)| id.as_str().to_owned());
    assert_eq!(ended, expected);
}

/// L2 (#1079): a native lock or sign-out event arriving while the attachment
/// settles a sign-out gives each share one notice, `signed_out`, before the
/// Close the caller sends next, and no share starts meanwhile. The notices are
/// read when `end_shares_before_close` returns; this test does not see a wire
/// Close: `the_final_share_texts_reach_the_control_lane_before_the_terminal_close`
/// and `a_desktop_that_ends_tells_each_share_why_before_the_close` cover that.
/// Cases:
/// (a) `InsideBeginEnd`: a report already admitted, with the proof landing
/// while `begin_end` waits for it;
/// (b) `ProofThenLock`: the proof, then the lock, in one poll;
/// (c) `LockThenProof` and `LockCheckedThenProof`: the lock, then the proof, in
/// one poll. They are the same schedule; the second only adds an assertion
/// between the two, so they are not independent interleavings.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_native_event_during_the_settlement_leaves_one_signed_out_notice_and_no_start() {
    use super::super::{end_shares_before_close, DESKTOP_ENDED_REASON};
    #[derive(Clone, Copy, Debug)]
    enum When {
        InsideBeginEnd,
        LockCheckedThenProof,
        ProofThenLock,
        LockThenProof,
    }
    for when in [
        When::InsideBeginEnd,
        When::LockCheckedThenProof,
        When::ProofThenLock,
        When::LockThenProof,
    ] {
        let logind = Logind::new(Some(false), false);
        let held = HeldFollower::new();
        let pier = Pier::start();
        let broker = pier.paired_broker().await;
        let mut op = pier
            .operator_following(
                Some(&broker),
                Some(logind.probe()),
                Some(held.follow.clone()),
            )
            .await;
        let events = tokio::time::timeout(STEP, held.subscribed())
            .await
            .expect("the follower subscribed");
        events.send(false).unwrap();
        let share = op.start_when_ready(1).await;
        let (proof, mut updates) = desk_updates(false);
        let proof = Arc::new(proof);
        // A native lock reading, reported as the watcher does: through the gate.
        let lock = |op: &Op| {
            let (gate, session) = (Arc::clone(&op.feed.gate), Arc::clone(&op.session));
            move || {
                gate.report(|| {
                    LockState {
                        previous: Some(false),
                        epoch: 0,
                    }
                    .event(&session, LockEvent::Locked(true), &mut false);
                });
            }
        };
        let sign_out = {
            let proof = Arc::clone(&proof);
            move || proof.send_modify(|now| now.session_ended = true)
        };
        let report = matches!(when, When::InsideBeginEnd).then(|| {
            // An unlocked reading, admitted before `begin_end`; the proof
            // lands while `begin_end` waits for it.
            report_inside_the_gate(&op, false, sign_out.clone())
        });
        let ending = end_shares_before_close(
            &op.feed,
            Some(&mut updates),
            SessionEndReason::MediaEnded,
            DESKTOP_ENDED_REASON,
        );
        let events_during = async {
            // `begin_end` has run: the shares are cancelled and nothing starts.
            assert_eq!(op.feed.live_shares(), 0, "{when:?}");
            op.shares.on_deck_text(&ShareStartMsg::new(2).to_text());
            assert_eq!(op.feed.live_shares(), 0, "{when:?}");
            let lock = lock(&op);
            match when {
                When::InsideBeginEnd => {}
                When::LockCheckedThenProof => {
                    lock();
                    assert_eq!(op.feed.live_shares(), 0);
                    sign_out();
                }
                When::ProofThenLock => {
                    sign_out();
                    lock();
                }
                When::LockThenProof => {
                    lock();
                    sign_out();
                }
            }
            let _ = events.send(true);
        };
        tokio::join!(ending, events_during);
        if let Some(report) = report {
            report.join().unwrap();
        }
        let ended = ended_notices(&mut op);
        assert_eq!(
            ended.len(),
            1,
            "{when:?}: one notice, before the Close: {ended:?}"
        );
        assert_eq!(
            (ended[0].share_id.clone(), ended[0].reason),
            (share, ShareEndReason::SignedOut),
            "{when:?}"
        );
        assert_eq!(op.feed.live_shares(), 0);
    }
}

/// L2 (#1064): a control lane nobody reads does not hold the teardown past
/// the flush bound, and every share still ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_control_lane_bounds_the_share_flush_before_the_close() {
    use super::super::ControlSender;
    use tokio_tungstenite::tungstenite::Message;
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let pair = pair_with(LaneRoleSet::for_grant(true)).await;
    // One slot, never read.
    let (control, _unread) = ControlSender::channel(1);
    let note = Arc::new(ViaBrokerNote::new(Arc::clone(&pier.book), address(SOURCE)));
    let via = serde_json::to_string(&ViaBrokerMsg::new(broker.fingerprint())).unwrap();
    assert!(note.offer(&via));
    let sender = control.clone();
    let feed = ShareFeed::start(FeedInit {
        owner: pier
            .hub
            .open_session(next_session_key(), &pair.pier, address(SOURCE)),
        via: Some(note),
        monitors: vec![1, 2],
        send: Arc::new(move |text: &str| {
            sender.send_best_effort(Message::Text(text.to_owned()), "share")
        }),
        request_key_frame: Arc::new(|_| true),
        lock_probe: None,
        lock_events: None,
    });
    for monitor in [1, 2] {
        feed.handle()
            .on_deck_text(&ShareStartMsg::new(monitor).to_text());
    }
    assert_eq!(pier.hub.registry().live_count(), 2);
    let started = Instant::now();
    feed.finish_flushing(ShareEndReason::SessionEnded).await;
    let took = started.elapsed();
    assert!(took >= FLUSH_BOUND, "notices still pending: {took:?}");
    assert!(took < FLUSH_BOUND + Duration::from_secs(2), "{took:?}");
    assert_eq!(pier.hub.registry().live_count(), 0);
}
