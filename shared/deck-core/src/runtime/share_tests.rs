// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Sharing a display end to end over real QUIC (ADR 0037): a Pier stack made of
//! the shared driver (the hub, the lane tap, the share connection server), the
//! paired book, a real operator Deck session on real lanes, and the loopback
//! broker double. The operator's records travel the operator's own lane
//! writers; the tap sees what those lanes accepted. Nothing here is a product.

use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arcen_protocol::FrameType as WireFrameType;
use arcen_protocol::broker_pairing::BROKER_PAIR_BEGIN;
use arcen_protocol::lanes::{
    LaneEndpoint, LanePurpose, LaneRole, LaneRoleSet, SessionRecord, session_text_type,
};
use arcen_protocol::share::{
    ShareEndReason, ShareEndedMsg, ShareId, ShareStartMsg, ShareStartedMsg, ShareStopMsg,
};
use arcen_session::paired_status::{PairedPeerBook, epoch_secs};
use arcen_session::share_driver::{
    ShareHub, ShareServeEnd, ShareSession, ShareSnapshot, ShareSnapshotCell,
};
use arcen_session::share_registry::SharingPolicy;
use arcen_transport::quic::{
    LaneConnection, LaneRuntimeConfig, LaneWriteOutcome, LocalLaneWriter, PeerLaneEvent,
    PeerLaneReader, SessionLaneSocket, accept_session_lanes, grant_attachment,
};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;

use crate::runtime::broker_pairing_tests::{Identity, Memory};
use crate::runtime::loopback_broker::LoopbackBroker;
use crate::runtime::paired_status::open;

const SESSION: u64 = 11;
const MONITOR: u16 = 2;

type OperatorSession = (LaneConnection, Arc<ShareSession>);

struct Pier {
    identity: Identity,
    port: u16,
    book: Arc<PairedPeerBook<Memory>>,
    hub: ShareHub,
    snapshots: Arc<ShareSnapshotCell>,
    /// The fingerprint the operator's Deck names as its broker.
    via: Arc<Mutex<Option<String>>>,
    /// The operator session's lanes and shares, once a Deck signed in.
    operator: Arc<Mutex<Option<OperatorSession>>>,
    /// The address a share connection is judged to come from, instead of the
    /// real one (loopback is the only address a test has).
    source_override: Arc<Mutex<Option<IpAddr>>>,
    ends: Arc<Mutex<Vec<ShareServeEnd>>>,
}

impl Pier {
    fn start() -> Self {
        Self::start_with(arcen_media::share_fanout::ShareQueueConfig::default())
    }

    fn start_with(queue: arcen_media::share_fanout::ShareQueueConfig) -> Self {
        let identity = Identity::new();
        let endpoint = identity.endpoint();
        let port = endpoint.local_addr().unwrap().port();
        let book = Arc::new(PairedPeerBook::new(
            Memory::default(),
            arcen_transport::key_proof::spki_identity(&identity.der).unwrap(),
        ));
        let snapshots = ShareSnapshotCell::new();
        let pier = Self {
            identity,
            port,
            book,
            hub: ShareHub::with_queue(Arc::clone(&snapshots), queue),
            snapshots,
            via: Arc::default(),
            operator: Arc::default(),
            source_override: Arc::default(),
            ends: Arc::default(),
        };
        let shared = (
            Arc::clone(&pier.book),
            pier.hub.clone(),
            Arc::clone(&pier.via),
            Arc::clone(&pier.operator),
            Arc::clone(&pier.source_override),
            Arc::clone(&pier.ends),
            Arc::clone(&pier.snapshots),
        );
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let (book, hub, via, operator, source_override, ends, snapshots) = (
                    Arc::clone(&shared.0),
                    shared.1.clone(),
                    Arc::clone(&shared.2),
                    Arc::clone(&shared.3),
                    Arc::clone(&shared.4),
                    Arc::clone(&shared.5),
                    Arc::clone(&shared.6),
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
                    let mut socket = SessionLaneSocket::new(lanes.clone(), control);
                    match purpose {
                        LanePurpose::BrokerPair => {
                            let _ = pair_broker(&mut socket, &book, remote).await;
                            snapshots.store(ShareSnapshot {
                                paired: book.paired_broker(),
                                policy: SharingPolicy::Allowed,
                            });
                        }
                        LanePurpose::Share => {
                            let source = source_override.lock().unwrap().unwrap_or(remote);
                            let end = hub
                                .serve_share_connection(socket, &book, source, || {})
                                .await;
                            ends.lock().unwrap().push(end);
                        }
                        LanePurpose::Session => {
                            operator_session(socket, lanes, remote, &hub, &via, &operator).await;
                        }
                        _ => {}
                    }
                    Some(())
                });
            }
        });
        pier
    }

    fn pin(&self) -> arcen_transport::tls::TlsPin {
        self.identity.pin()
    }

    /// Pairs a fresh broker as ADR 0036 does, from loopback.
    async fn paired_broker(&self) -> LoopbackBroker {
        let mut broker = LoopbackBroker::new();
        let via = serde_json::to_string(&arcen_protocol::broker_pairing::ViaBrokerMsg::new(
            broker.fingerprint(),
        ))
        .unwrap();
        self.book
            .note_via_broker(&via, "127.0.0.1".parse().unwrap(), epoch_secs());
        broker
            .pair("127.0.0.1", self.port, self.pin())
            .await
            .expect("the broker pairs");
        *self.via.lock().unwrap() = Some(broker.fingerprint());
        broker
    }

    fn shares(&self) -> Arc<ShareSession> {
        Arc::clone(
            &self
                .operator
                .lock()
                .unwrap()
                .as_ref()
                .expect("a Deck signed in")
                .1,
        )
    }

    fn operator_lanes(&self) -> LaneConnection {
        self.operator
            .lock()
            .unwrap()
            .as_ref()
            .expect("a Deck signed in")
            .0
            .clone()
    }

    async fn wait_attached(&self) {
        let shares = self.shares();
        for _ in 0..500 {
            if shares.attached_shares(MONITOR) == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the share never attached");
    }

    async fn wait_end(&self, count: usize) -> ShareServeEnd {
        for _ in 0..600 {
            if let Some(end) = self.ends.lock().unwrap().get(count) {
                return *end;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the share connection never ended");
    }
}

async fn pair_broker(
    socket: &mut SessionLaneSocket,
    book: &PairedPeerBook<Memory>,
    remote: IpAddr,
) -> Option<()> {
    let grant = grant_attachment(
        socket.lanes(),
        std::num::NonZeroU64::new(1).unwrap(),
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

/// A Pier's operator session as the driver wants it wired: lanes granted, the
/// tap installed, every Deck text offered to the shares, the outbox sent once
/// every 50 ms.
async fn operator_session(
    mut socket: SessionLaneSocket,
    lanes: LaneConnection,
    remote: IpAddr,
    hub: &ShareHub,
    via: &Mutex<Option<String>>,
    operator: &Mutex<Option<OperatorSession>>,
) {
    let Ok(grant) = grant_attachment(
        &lanes,
        std::num::NonZeroU64::new(1).unwrap(),
        LaneRoleSet::all(),
    ) else {
        return;
    };
    if socket
        .send(SessionRecord::Text(serde_json::to_string(&grant).unwrap()))
        .await
        .is_err()
    {
        return;
    }
    // The owner closes the session when this task ends, however it ends.
    let shares = hub.open_session(SESSION, &lanes, remote);
    shares.note_via_fingerprint(via.lock().unwrap().clone());
    shares.set_served_monitors(&[1, MONITOR]);
    *operator.lock().unwrap() = Some((lanes, shares.handle()));
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    loop {
        tokio::select! {
            incoming = socket.next() => match incoming {
                Some(Ok(SessionRecord::Text(text))) => {
                    let _ = shares.on_deck_text(&text);
                }
                Some(Ok(_)) => {}
                _ => break,
            },
            _ = tick.tick() => {
                let mut out = Vec::new();
                shares.deliver(|text| {
                    out.push(text.to_owned());
                    true
                });
                for text in out {
                    if socket.send(SessionRecord::Text(text)).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

/// The operator's Deck: signs in, sends control texts, records what the Pier
/// says and every video and audio record it receives on its lanes.
struct TestDeck {
    texts: Arc<Mutex<Vec<String>>>,
    commands: mpsc::UnboundedSender<String>,
    video: Arc<Mutex<Vec<Vec<u8>>>>,
    audio: Arc<Mutex<Vec<Vec<u8>>>>,
    stall: tokio::sync::watch::Sender<bool>,
}

impl TestDeck {
    async fn connect(pier: &Pier) -> Self {
        let mut socket = open("127.0.0.1", pier.port, pier.pin(), LanePurpose::Session)
            .await
            .expect("the Deck connects");
        let texts = Arc::new(Mutex::new(Vec::new()));
        let video = Arc::new(Mutex::new(Vec::new()));
        let audio = Arc::new(Mutex::new(Vec::new()));
        let (stall, stalled) = tokio::sync::watch::channel(false);
        for (role, sink) in [
            (LaneRole::Video, Arc::clone(&video)),
            (LaneRole::AudioOutput, Arc::clone(&audio)),
        ] {
            let lanes = socket.lanes().clone();
            let mut stalled = stalled.clone();
            tokio::spawn(async move {
                let mut reader = PeerLaneReader::new(&lanes, role);
                loop {
                    if stalled.wait_for(|stalled| !*stalled).await.is_err() {
                        return;
                    }
                    match reader.next().await {
                        Ok(PeerLaneEvent::Frame(frame)) => {
                            sink.lock().unwrap().push(frame.to_vec());
                        }
                        Ok(_) => {}
                        Err(_) => return,
                    }
                }
            });
        }
        let (commands, mut receiver) = mpsc::unbounded_channel::<String>();
        let log = Arc::clone(&texts);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    command = receiver.recv() => match command {
                        Some(text) => {
                            if socket.send(tokio_tungstenite::tungstenite::Message::Text(text)).await.is_err() {
                                return;
                            }
                        }
                        None => return,
                    },
                    item = socket.next() => match item {
                        Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                            log.lock().unwrap().push(text);
                        }
                        Some(Ok(_)) => {}
                        _ => return,
                    },
                }
            }
        });
        Self {
            texts,
            commands,
            video,
            audio,
            stall,
        }
    }

    fn send(&self, text: String) {
        let _ = self.commands.send(text);
    }

    async fn wait_text<T>(&self, find: impl Fn(&str) -> Option<T>) -> T {
        for _ in 0..800 {
            if let Some(found) = self
                .texts
                .lock()
                .unwrap()
                .iter()
                .find_map(|text| find(text))
            {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the Pier never said it: {:?}", self.texts.lock().unwrap());
    }

    async fn start_share(&self, monitor: u16) -> ShareId {
        let before = self
            .texts
            .lock()
            .unwrap()
            .iter()
            .filter(|text| ShareStartedMsg::read(text).is_some())
            .count();
        self.send(ShareStartMsg::new(monitor).to_text());
        for _ in 0..800 {
            let started: Vec<_> = self
                .texts
                .lock()
                .unwrap()
                .iter()
                .filter_map(|text| ShareStartedMsg::read(text))
                .collect();
            if started.len() > before {
                return started[before].share_id.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no share_started: {:?}", self.texts.lock().unwrap());
    }
}

/// A deterministic video record: frame type, a key flag, the frame number and
/// filler. Only the type byte matters to the lanes; the classifier reads the
/// real header, so this is a real region video header.
fn video_record(frame: u32, key: bool, monitor: u16, size: usize) -> Vec<u8> {
    use arcen_protocol::wire::{
        ChromaSubsampling, VIDEO_KEYFRAME_FLAG, VideoCodec, VideoHeader, encode_video_header,
    };
    let mut bytes = encode_video_header(VideoHeader {
        frame_type: WireFrameType::RegionVideoH265,
        codec: VideoCodec::H265,
        chroma: ChromaSubsampling::Yuv420,
        flags: if key { VIDEO_KEYFRAME_FLAG } else { 0 },
        timestamp_ms: frame,
        monitor_id: monitor,
        topology_generation: 1,
        stream_epoch: 1,
    });
    bytes.extend((0..size).map(|index| (frame as usize * 31 + index) as u8));
    bytes
}

fn frame_number(record: &[u8]) -> u32 {
    u32::from_be_bytes(record[4..8].try_into().unwrap())
}

fn is_key(record: &[u8]) -> bool {
    record[3] & arcen_protocol::wire::VIDEO_KEYFRAME_FLAG != 0
}

fn audio_record(frame: u32) -> Vec<u8> {
    let mut bytes = arcen_protocol::wire::encode_audio_header(arcen_protocol::wire::AudioHeader {
        codec: arcen_protocol::wire::AudioCodec::Opus,
        timestamp_ms: frame,
    })
    .to_vec();
    bytes.extend_from_slice(&[frame as u8; 64]);
    bytes
}

/// The operator's lane writers, as a Pier's relay holds them.
struct OperatorWriters {
    video: LocalLaneWriter,
    audio: LocalLaneWriter,
}

impl OperatorWriters {
    async fn open(lanes: &LaneConnection) -> Self {
        Self {
            video: LocalLaneWriter::open(lanes, LaneRole::Video).await.unwrap(),
            audio: LocalLaneWriter::open(lanes, LaneRole::AudioOutput)
                .await
                .unwrap(),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_broker_receives_the_operators_records_byte_for_byte() {
    let pier = Pier::start();
    let mut broker = pier.paired_broker().await;
    let deck = TestDeck::connect(&pier).await;
    let share_id = deck.start_share(MONITOR).await;
    let offer = arcen_protocol::share::BrokerShareOfferMsg::new(
        "pier-a.example.internal",
        share_id.clone(),
        arcen_protocol::share::ShareDisplay {
            session_monitor_id: MONITOR,
            name: "Display B".to_owned(),
            width_px: 1920,
            height_px: 1080,
            codec: "hevc".to_owned(),
            chroma: "420".to_owned(),
            bit_depth: 8,
            transfer: String::new(),
            primaries: String::new(),
            range: String::new(),
        },
    );
    assert_eq!(broker.receive_offer(&offer.to_text()), Some(&offer));
    let connection = broker
        .attach("127.0.0.1", pier.port, pier.pin(), &share_id)
        .await
        .unwrap();
    pier.wait_attached().await;

    let shares = pier.shares();
    let mut writers = OperatorWriters::open(&pier.operator_lanes()).await;
    let mut sent = Vec::new();
    let mut audio = Vec::new();
    for frame in 0..90u32 {
        let forced = shares.key_frame_due(MONITOR, false);
        let record = video_record(frame, forced || frame % 10 == 0, MONITOR, 3000);
        writers
            .video
            .send(Bytes::from(record.clone()))
            .await
            .unwrap();
        // Another monitor's frames are the operator's, but not this share's.
        writers
            .video
            .send(Bytes::from(video_record(1000 + frame, true, 1, 100)))
            .await
            .unwrap();
        sent.push(record);
        let sound = audio_record(frame);
        writers
            .audio
            .send(Bytes::from(sound.clone()))
            .await
            .unwrap();
        audio.push(sound);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }

    // The share's video is the operator's monitor-2 video from the key frame it
    // joined at, byte for byte and in order; nothing of monitor 1.
    assert!(
        connection
            .wait_until(Duration::from_secs(20), |recording| {
                recording
                    .frames_of_type(WireFrameType::RegionVideoH265 as u8)
                    .last()
                    .is_some_and(|last| frame_number(last) == 89)
                    && recording.last_stats().is_some()
            })
            .await,
        "{connection:?}"
    );
    let recording = connection.recording();
    let video = recording.frames_of_type(WireFrameType::RegionVideoH265 as u8);
    assert!(is_key(video[0]));
    let first = frame_number(video[0]) as usize;
    assert_eq!(video.len(), 90 - first);
    for (received, expected) in video.iter().zip(&sent[first..]) {
        assert_eq!(*received, expected.as_slice());
    }
    for _ in 0..200 {
        if deck.audio.lock().unwrap().len() >= audio.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(*deck.audio.lock().unwrap(), audio);
    let received_audio = recording.frames_of_type(WireFrameType::Audio as u8);
    assert!(!received_audio.is_empty());
    for received in received_audio {
        assert!(audio.iter().any(|sound| sound.as_slice() == received));
    }
    // The Deck was told and the stats name the share.
    let stats = deck
        .wait_text(|text| {
            arcen_protocol::share::ShareStatsMsg::read(text)
                .filter(|stats| stats.share_id.is_some())
        })
        .await;
    assert_eq!(stats.share_id, Some(share_id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_key_frame_and_its_deltas_reach_the_broker_intact() {
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let deck = TestDeck::connect(&pier).await;
    let share_id = deck.start_share(MONITOR).await;
    let connection = broker
        .attach("127.0.0.1", pier.port, pier.pin(), &share_id)
        .await
        .unwrap();
    pier.wait_attached().await;
    let mut writers = OperatorWriters::open(&pier.operator_lanes()).await;
    let shares = pier.shares();
    // The largest legal record (64 MiB) is past the 1 MiB control frame bound
    // and the old 8 MiB queue: it must ride a media lane and be admitted.
    assert!(shares.key_frame_due(MONITOR, false));
    let key = video_record(
        0,
        true,
        MONITOR,
        arcen_media::share_fanout::MAX_SHARE_RECORD_BYTES
            - arcen_protocol::wire::REGION_VIDEO_HEADER_SIZE,
    );
    assert_eq!(key.len(), arcen_media::share_fanout::MAX_SHARE_RECORD_BYTES);
    writers.video.send(Bytes::from(key.clone())).await.unwrap();
    let mut deltas = Vec::new();
    for frame in 1..=20u32 {
        let delta = video_record(frame, false, MONITOR, 50_000);
        writers
            .video
            .send(Bytes::from(delta.clone()))
            .await
            .unwrap();
        deltas.push(delta);
    }
    assert!(
        connection
            .wait_until(Duration::from_secs(60), |recording| {
                recording
                    .frames_of_type(WireFrameType::RegionVideoH265 as u8)
                    .len()
                    >= 21
            })
            .await,
        "{connection:?}"
    );
    let recording = connection.recording();
    let video = recording.frames_of_type(WireFrameType::RegionVideoH265 as u8);
    assert_eq!(video[0], key.as_slice());
    for (received, expected) in video[1..].iter().zip(&deltas) {
        assert_eq!(*received, expected.as_slice());
    }
    assert_eq!(
        recording
            .last_stats()
            .map_or(0, |stats| stats.dropped_to_key_frame),
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_refusal_is_silent_and_waits_out_the_floor() {
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let deck = TestDeck::connect(&pier).await;
    let share_id = deck.start_share(MONITOR).await;
    let other_peer = pier.book.issue(epoch_secs()).unwrap().token.to_string();
    let stranger = "0".repeat(64);
    let unknown = ShareId::from_bytes(&[3; 16]);
    let attach = |token: String, share: ShareId| {
        let pin = pier.pin();
        let port = pier.port;
        async move {
            LoopbackBroker::attach_with_token("127.0.0.1", port, pin, &token, &share)
                .await
                .unwrap()
        }
    };
    let good = broker.status_token().unwrap().to_owned();
    let mut refused = vec![
        attach(stranger, share_id.clone()).await,
        attach(other_peer, share_id.clone()).await,
        attach(good.clone(), unknown).await,
    ];
    for index in 0..3 {
        pier.wait_end(index).await;
    }
    *pier.source_override.lock().unwrap() = Some("203.0.113.9".parse().unwrap());
    refused.push(attach(good.clone(), share_id.clone()).await);
    for connection in &refused {
        let closed = connection
            .wait_closed(Duration::from_secs(10))
            .await
            .expect("the Pier closes");
        assert!(closed >= Duration::from_millis(240), "{closed:?}");
        assert!(!connection.recording().received_anything());
    }
    let mut tokens = Vec::new();
    for index in 0..4 {
        match pier.wait_end(index).await {
            ShareServeEnd::Refused(token) => tokens.push(token),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(tokens, ["token", "token", "not_live", "address"]);
    *pier.source_override.lock().unwrap() = None;

    // A single attachment: the second connection is refused, the first serves.
    let first = attach(good.clone(), share_id.clone()).await;
    pier.wait_attached().await;
    let second = attach(good, share_id).await;
    let closed = second.wait_closed(Duration::from_secs(10)).await.unwrap();
    assert!(closed >= Duration::from_millis(240));
    assert!(!second.recording().received_anything());
    assert_eq!(
        pier.wait_end(4).await,
        ShareServeEnd::Refused("already_attached")
    );
    assert!(first.recording().closed_after.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_broker_never_slows_or_changes_what_the_operator_receives() {
    let pier = Pier::start_with(arcen_media::share_fanout::ShareQueueConfig::new(
        32,
        2 * 1024 * 1024,
    ));
    let broker = pier.paired_broker().await;
    let deck = TestDeck::connect(&pier).await;
    let share_id = deck.start_share(MONITOR).await;
    let connection = broker
        .attach("127.0.0.1", pier.port, pier.pin(), &share_id)
        .await
        .unwrap();
    pier.wait_attached().await;
    connection.stall();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let shares = pier.shares();
    let mut writers = OperatorWriters::open(&pier.operator_lanes()).await;
    let mut sent = Vec::new();
    let started = Instant::now();
    let mut slowest = Duration::ZERO;
    // 40 MB in 200 KB frames, a key frame every ten, to a broker that reads
    // nothing: far more than the share's queue and QUIC's windows hold.
    for frame in 0..200u32 {
        let forced = shares.key_frame_due(MONITOR, false);
        let record = video_record(frame, forced || frame % 10 == 0, MONITOR, 200_000);
        let write = Instant::now();
        writers
            .video
            .send(Bytes::from(record.clone()))
            .await
            .unwrap();
        slowest = slowest.max(write.elapsed());
        sent.push(record);
    }
    let took = started.elapsed();
    assert!(took < Duration::from_secs(20), "{took:?}");

    // The operator's Deck got every record, bit for bit.
    for _ in 0..600 {
        if deck.video.lock().unwrap().len() >= sent.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(*deck.video.lock().unwrap(), sent);

    // The broker reads again: it fell behind, so it dropped to a key frame, and
    // every gap in what it received ends at one.
    connection.resume();
    for frame in 200..260u32 {
        let forced = shares.key_frame_due(MONITOR, false);
        let record = video_record(frame, forced || frame % 10 == 0, MONITOR, 2000);
        writers.video.send(Bytes::from(record)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        connection
            .wait_until(Duration::from_secs(30), |recording| {
                recording
                    .last_stats()
                    .is_some_and(|stats| stats.dropped_to_key_frame >= 1)
                    && recording
                        .frames_of_type(WireFrameType::RegionVideoH265 as u8)
                        .last()
                        .is_some_and(|last| frame_number(last) == 259)
            })
            .await,
        "{connection:?}"
    );
    let recording = connection.recording();
    let received = recording.frames_of_type(WireFrameType::RegionVideoH265 as u8);
    let mut previous: Option<u32> = None;
    for record in &received {
        let number = frame_number(record);
        if previous.is_some_and(|previous| number != previous + 1) {
            assert!(
                is_key(record),
                "frame {number} follows a gap but is not a key frame"
            );
        }
        previous = Some(number);
    }
    assert!(received.len() < 260, "the stalled share kept every frame");
    let _ = slowest;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_share_sees_only_what_the_operators_lane_accepted() {
    let pier = Pier::start();
    let broker = pier.paired_broker().await;
    let deck = TestDeck::connect(&pier).await;
    let share_id = deck.start_share(MONITOR).await;
    let connection = broker
        .attach("127.0.0.1", pier.port, pier.pin(), &share_id)
        .await
        .unwrap();
    pier.wait_attached().await;
    let shares = pier.shares();
    let mut writers = OperatorWriters::open(&pier.operator_lanes()).await;
    // The operator's own Deck stops reading its video lane, so the lane's
    // queue fills and the relay's policy drops frames (`try_send`).
    deck.stall.send_replace(true);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut accepted = Vec::new();
    let mut refused = 0usize;
    for frame in 0..120u32 {
        let forced = shares.key_frame_due(MONITOR, false);
        let record = video_record(frame, forced || frame % 10 == 0, MONITOR, 400_000);
        match writers
            .video
            .try_send(Bytes::from(record.clone()))
            .await
            .unwrap()
        {
            LaneWriteOutcome::Queued | LaneWriteOutcome::Reopened { .. } => accepted.push(record),
            LaneWriteOutcome::DroppedFull => refused += 1,
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(refused > 0, "the operator's lane never overflowed");
    deck.stall.send_replace(false);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let recording = connection.recording();
    // Whatever the share got, the operator's lane accepted it: a record the
    // lane dropped is not in the share, even though it was offered to the lane.
    for received in recording.frames_of_type(WireFrameType::RegionVideoH265 as u8) {
        assert!(
            accepted.iter().any(|record| record.as_slice() == received),
            "the share holds frame {} which the operator's lane refused",
            frame_number(received)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)]
async fn stop_detach_and_every_native_end_cut_a_connection_that_is_mid_write() {
    let pier = Pier::start();
    let mut broker = pier.paired_broker().await;
    let deck = TestDeck::connect(&pier).await;
    let _ = &mut broker;
    let shares_of = || pier.shares();
    let mut ends = 0usize;

    // Stop sharing, from the Deck, while the broker is stalled mid-write and
    // the operator keeps producing.
    let share_id = deck.start_share(MONITOR).await;
    let connection = broker
        .attach("127.0.0.1", pier.port, pier.pin(), &share_id)
        .await
        .unwrap();
    pier.wait_attached().await;
    connection.stall();
    let mut writers = OperatorWriters::open(&pier.operator_lanes()).await;
    let shares = shares_of();
    for frame in 0..40u32 {
        let key = shares.key_frame_due(MONITOR, false) || frame % 10 == 0;
        writers
            .video
            .send(Bytes::from(video_record(frame, key, MONITOR, 300_000)))
            .await
            .unwrap();
    }
    let stopped = Instant::now();
    deck.send(ShareStopMsg::new(share_id.clone()).to_text());
    // Keep the traffic continuous while the end is serviced.
    let producer = tokio::spawn(async move {
        for frame in 40..400u32 {
            let key = frame % 10 == 0;
            if writers
                .video
                .send(Bytes::from(video_record(frame, key, MONITOR, 100_000)))
                .await
                .is_err()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    assert_eq!(
        pier.wait_end(ends).await,
        ShareServeEnd::Ended(ShareEndReason::Stopped)
    );
    assert!(
        stopped.elapsed() < Duration::from_secs(3),
        "{:?}",
        stopped.elapsed()
    );
    ends += 1;
    let ended = deck
        .wait_text(|text| ShareEndedMsg::read(text).filter(|ended| ended.share_id == share_id))
        .await;
    assert_eq!(ended.reason, ShareEndReason::Stopped);
    assert!(!pier.hub.registry().is_live(&share_id));
    producer.abort();

    // A broker's detach.
    let share_id = deck.start_share(MONITOR).await;
    let connection = broker
        .attach("127.0.0.1", pier.port, pier.pin(), &share_id)
        .await
        .unwrap();
    for _ in 0..500 {
        if shares.attached_shares(MONITOR) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    connection.detach();
    assert_eq!(pier.wait_end(ends).await, ShareServeEnd::Detached);
    ends += 1;
    assert!(!pier.hub.registry().is_live(&share_id));

    // A record a broker may not send ends the connection and frees the share.
    let share_id = deck.start_share(MONITOR).await;
    let connection = broker
        .attach("127.0.0.1", pier.port, pier.pin(), &share_id)
        .await
        .unwrap();
    for _ in 0..500 {
        if shares.attached_shares(MONITOR) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    connection.send_text(r#"{"type":"mouse_move","x":1,"y":1}"#.to_owned());
    assert_eq!(pier.wait_end(ends).await, ShareServeEnd::BrokerGone);
    ends += 1;
    assert!(pier.hub.registry().is_live(&share_id));

    // A native end (the desktop locked) with the broker attached again: the
    // connection is cut, the Deck is told why.
    let connection = broker
        .attach("127.0.0.1", pier.port, pier.pin(), &share_id)
        .await
        .unwrap();
    for _ in 0..500 {
        if shares.attached_shares(MONITOR) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    shares.end(ShareEndReason::Locked);
    assert_eq!(
        pier.wait_end(ends).await,
        ShareServeEnd::Ended(ShareEndReason::Locked)
    );
    assert!(
        connection
            .wait_closed(Duration::from_secs(10))
            .await
            .is_some()
    );
    let ended = deck
        .wait_text(|text| {
            ShareEndedMsg::read(text).filter(|ended| {
                ended.share_id == share_id && ended.reason == ShareEndReason::Locked
            })
        })
        .await;
    assert_eq!(ended.reason, ShareEndReason::Locked);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn detach_and_stats_are_serviced_while_a_write_is_pending() {
    let pier = Pier::start_with(arcen_media::share_fanout::ShareQueueConfig::new(
        32,
        2 * 1024 * 1024,
    ));
    let broker = pier.paired_broker().await;
    let deck = TestDeck::connect(&pier).await;
    let share_id = deck.start_share(MONITOR).await;
    let connection = broker
        .attach("127.0.0.1", pier.port, pier.pin(), &share_id)
        .await
        .unwrap();
    pier.wait_attached().await;
    connection.stall();
    let shares = pier.shares();
    let mut writers = OperatorWriters::open(&pier.operator_lanes()).await;
    // Enough to leave the share's writer blocked in a write, for good.
    for frame in 0..60u32 {
        let key = shares.key_frame_due(MONITOR, false) || frame % 10 == 0;
        writers
            .video
            .send(Bytes::from(video_record(frame, key, MONITOR, 400_000)))
            .await
            .unwrap();
    }
    // Without ever unstalling: the Deck keeps getting the share's stats (a
    // sample is taken while the write is pending) ...
    let stats = deck
        .wait_text(|text| {
            arcen_protocol::share::ShareStatsMsg::read(text)
                .filter(|stats| stats.share_id.is_some() && stats.sent_records > 0)
        })
        .await;
    assert!(stats.queue_depth > 0 || stats.dropped_to_key_frame > 0);
    // ... and a detach is read and ends the share rather than timing out.
    let started = Instant::now();
    connection.detach();
    assert_eq!(pier.wait_end(0).await, ShareServeEnd::Detached);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert!(!pier.hub.registry().is_live(&share_id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_share_with_only_delta_video_recovers_at_a_forced_key_frame_after_a_stall() {
    let pier = Pier::start_with(arcen_media::share_fanout::ShareQueueConfig::new(
        8,
        2 * 1024 * 1024,
    ));
    let broker = pier.paired_broker().await;
    let deck = TestDeck::connect(&pier).await;
    let share_id = deck.start_share(MONITOR).await;
    let connection = broker
        .attach("127.0.0.1", pier.port, pier.pin(), &share_id)
        .await
        .unwrap();
    pier.wait_attached().await;
    let shares = pier.shares();
    let mut writers = OperatorWriters::open(&pier.operator_lanes()).await;
    // No audio, no cursor image, no periodic key frame: the only key frames are
    // the ones the share itself asks the encoder for.
    let mut frame = 0u32;
    for _ in 0..3 {
        send_frame(&mut writers, &shares, frame, 2000).await;
        frame += 1;
    }
    connection.stall();
    for _ in 0..60 {
        send_frame(&mut writers, &shares, frame, 300_000).await;
        frame += 1;
    }
    connection.resume();
    // Keep producing deltas; the recovered share must ask for, and get, a key
    // frame, then follow the stream.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut recovered = false;
    while Instant::now() < deadline && !recovered {
        for _ in 0..5 {
            send_frame(&mut writers, &shares, frame, 2000).await;
            frame += 1;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let recording = connection.recording();
        let received = recording.frames_of_type(WireFrameType::RegionVideoH265 as u8);
        let mut previous: Option<u32> = None;
        for record in received {
            let number = frame_number(record);
            if previous.is_some_and(|previous| number != previous + 1) && is_key(record) {
                recovered = true;
            }
            previous = Some(number);
        }
    }
    assert!(recovered, "the share never recovered: {connection:?}");
}

/// One frame as the operator's encoder makes it: a key frame only when the
/// shares (or the operator) ask for one.
async fn send_frame(
    writers: &mut OperatorWriters,
    shares: &ShareSession,
    number: u32,
    size: usize,
) {
    let key = shares.key_frame_due(MONITOR, false);
    writers
        .video
        .send(Bytes::from(video_record(number, key, MONITOR, size)))
        .await
        .unwrap();
}
