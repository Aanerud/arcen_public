// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Sharing a display through the Windows Pier's real broker relay (ADR 0037):
//! the operator's Deck on one QUIC connection, a loopback broker on another,
//! the shared driver between them. The portable rules are pinned in
//! `arcen-session`; these tests pin what this Pier adds: the tap on the
//! operator's own lanes (the operator's bytes are identical whatever a share
//! does, audio included), the canvas reset request's monitor, the Deck told
//! why on every end, the pre-sign-in place given back, and the policy.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use arcen_deck_core::runtime::loopback_broker::{LoopbackBroker, ShareConnection};
use arcen_protocol::broker_pairing::{
    proof_message, to_hex, BrokerPairBeginMsg, BrokerPairChallengeMsg, BrokerPairProofMsg,
    BrokerPairedMsg, ViaBrokerMsg,
};
use arcen_protocol::lanes::{LaneEndpoint, LanePurpose, LaneRole, SessionRecord};
use arcen_protocol::share::{ShareId, ShareStartMsg, ShareStartedMsg, ShareStatsMsg};
use arcen_session::paired_status::{epoch_secs, FileStore, PairedPeerBook};
use arcen_session::share_driver::{ShareHub, ShareSnapshot, ShareSnapshotCell};
use arcen_session::share_registry::SharingPolicy;
use arcen_transport::quic::{
    accept_attachment, accept_session_lanes, connect_session_lanes, DirectQuicDialParams,
    LaneConnection, LaneRuntimeConfig, PeerLaneEvent, PeerLaneReader, SessionLane,
    SessionLaneSocket,
};
use arcen_transport::tls::{PinKind, TlsPin};

use super::lane_relay_tests::{deck_text, send_control, STEP};
use super::*;

const HELLO: &str = r#"{"type":"server_hello"}"#;
const FRAMES: usize = 40;

fn loopback() -> IpAddr {
    "127.0.0.1".parse().unwrap()
}

/// A broker that can pair with the Pier's book, from the loopback address.
struct Lab {
    book: Arc<PairedPeerBook<FileStore>>,
    token: String,
    dir: PathBuf,
    der: Vec<u8>,
    pkcs8: Vec<u8>,
}

impl Lab {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("arcen-share-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let certificate = rcgen::CertificateParams::new(vec!["broker.example.internal".to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let mut lab = Self {
            book: Arc::new(PairedPeerBook::new(
                FileStore::new(dir.join("paired-peers.json")),
                "spki-sha256:pier",
            )),
            token: String::new(),
            dir,
            der: certificate.der().to_vec(),
            pkcs8: key.serialize_der(),
        };
        lab.pair();
        lab
    }

    fn fingerprint(&self) -> String {
        to_hex(&arcen_transport::key_proof::certificate_sha256(&self.der))
    }

    fn via(&self) -> String {
        serde_json::to_string(&ViaBrokerMsg::new(self.fingerprint())).unwrap()
    }

    fn pair(&mut self) {
        let now = epoch_secs();
        self.book.note_via_broker(&self.via(), loopback(), now);
        let begin = serde_json::to_string(&BrokerPairBeginMsg::new(self.fingerprint())).unwrap();
        let challenge = self
            .book
            .begin_broker_pairing(&begin, loopback(), now)
            .expect("the Pier challenges");
        let nonce = serde_json::from_str::<BrokerPairChallengeMsg>(&challenge.text())
            .unwrap()
            .nonce_bytes()
            .unwrap();
        let (scheme, signature) = arcen_transport::key_proof::sign_with_pkcs8(
            &self.pkcs8,
            &proof_message(&nonce, "spki-sha256:pier"),
        )
        .unwrap();
        let proof =
            serde_json::to_string(&BrokerPairProofMsg::new(&self.der, scheme, &signature)).unwrap();
        let reply = self
            .book
            .finish_broker_pairing(&challenge, &proof, now)
            .expect("the broker pairs");
        self.token = BrokerPairedMsg::read(&reply)
            .unwrap()
            .status_token
            .token
            .to_string();
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// TLS configurations for a loopback Pier, and the pin of its certificate.
fn configs() -> (quinn::ServerConfig, quinn::ClientConfig, TlsPin) {
    let provider = arcen_transport::tls::crypto_provider();
    let key = rcgen::KeyPair::generate().unwrap();
    let certificate = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let mut server = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
        )
        .unwrap();
    server.alpn_protocols = vec![arcen_transport::quic::DIRECT_QUIC_ALPN_PROTOCOL.to_vec()];
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(
        arcen_transport::quic::server_crypto(server).unwrap(),
    ));
    server.transport_config(arcen_transport::quic::lane_transport_config_arc(
        &arcen_transport::BoundedTransportPolicy::default(),
        LaneEndpoint::Pier,
    ));
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate.der().clone()).unwrap();
    let mut client = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client.alpn_protocols = vec![arcen_transport::quic::DIRECT_QUIC_ALPN_PROTOCOL.to_vec()];
    let mut client = quinn::ClientConfig::new(Arc::new(
        arcen_transport::quic::client_crypto(client).unwrap(),
    ));
    client.transport_config(arcen_transport::quic::lane_transport_config_arc(
        &arcen_transport::BoundedTransportPolicy::default(),
        LaneEndpoint::Deck,
    ));
    let digest: [u8; 32] = {
        use sha2::{Digest, Sha256};
        Sha256::digest(certificate.der().as_ref()).into()
    };
    (
        server,
        client,
        TlsPin::new(PinKind::CertificateSha256, digest),
    )
}

/// A Pier: its book, the shared hub with a snapshot cell the test controls,
/// and the endpoint broker share connections arrive on.
struct Rig {
    lab: Lab,
    hub: &'static ShareHub,
    cell: Arc<ShareSnapshotCell>,
    share_port: u16,
    share_pin: TlsPin,
    /// Pre-sign-in places: one, taken by each share connection and given back
    /// when its attach is accepted.
    places: Arc<arcen_session::session_admission::PreauthAdmission>,
    admitted: Arc<AtomicUsize>,
    _endpoint: quinn::Endpoint,
}

impl Rig {
    fn new(name: &str) -> Self {
        let lab = Lab::new(name);
        let cell = ShareSnapshotCell::new();
        let hub: &'static ShareHub = Box::leak(Box::new(ShareHub::new(Arc::clone(&cell))));
        let (server_config, _client, share_pin) = configs();
        let endpoint =
            quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let share_port = endpoint.local_addr().unwrap().port();
        let places = Arc::new(arcen_session::session_admission::PreauthAdmission::new(
            1, 1,
        ));
        let admitted = Arc::new(AtomicUsize::new(0));
        let rig = Self {
            lab,
            hub,
            cell,
            share_port,
            share_pin,
            places: Arc::clone(&places),
            admitted: Arc::clone(&admitted),
            _endpoint: endpoint.clone(),
        };
        rig.snapshot(SharingPolicy::Allowed);
        let book = Arc::clone(&rig.lab.book);
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let (book, places, admitted) = (
                    Arc::clone(&book),
                    Arc::clone(&places),
                    Arc::clone(&admitted),
                );
                tokio::spawn(async move {
                    let connection = incoming.await.ok()?;
                    let ip = connection.remote_address().ip();
                    let (lanes, control) = accept_session_lanes(
                        connection,
                        LaneRuntimeConfig::new(LaneEndpoint::Pier),
                        STEP,
                    )
                    .await
                    .ok()?;
                    if lanes.peer_purpose() == Some(LanePurpose::Share) {
                        let mut place = places.try_enter(ip).ok();
                        hub.serve_share_connection(
                            SessionLaneSocket::new(lanes, control),
                            &*book,
                            ip,
                            || {
                                admitted.fetch_add(1, Ordering::SeqCst);
                                drop(place.take());
                            },
                        )
                        .await;
                    }
                    Some(())
                });
            }
        });
        rig
    }

    /// What the relay reads, refreshed as the Pier's refresher would.
    fn snapshot(&self, policy: SharingPolicy) {
        self.cell.store(ShareSnapshot {
            paired: self.lab.book.paired_broker(),
            policy,
        });
    }

    async fn attach(&self, share_id: &ShareId) -> ShareConnection {
        LoopbackBroker::attach_with_token(
            "127.0.0.1",
            self.share_port,
            self.share_pin,
            &self.lab.token,
            share_id,
        )
        .await
        .expect("the Pier is reachable")
    }
}

/// An operator's attachment through the real relay.
struct Operator {
    deck: LaneConnection,
    control: SessionLane,
    agent: Option<WebSocketStream<tokio::io::DuplexStream>>,
    relay: tokio::task::JoinHandle<String>,
    /// The fake Windows session id this attachment is bound to; its native
    /// observation answers as the test says (`test_probe`).
    session_id: u32,
}

/// Each attachment gets a Windows session id of its own, so a test's native
/// observation never races another's.
static NEXT_SESSION_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1000);

/// Starts an attachment of `rig`'s Pier; when `through_broker`, the Deck
/// names the paired broker and a share is offered. Its native session is
/// observed as present until the test says otherwise.
async fn operator(rig: &Rig, through_broker: bool) -> Operator {
    let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::SeqCst);
    crate::windows_session::test_probe::set(session_id, Ok(()));
    let (server_config, client_config, _) = configs();
    let server = quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
    let address = server.local_addr().unwrap();
    let client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let accept = tokio::spawn(async move {
        let connection = server.accept().await.unwrap().await.unwrap();
        accept_session_lanes(connection, LaneRuntimeConfig::new(LaneEndpoint::Pier), STEP)
            .await
            .unwrap()
    });
    let (deck, mut control) = connect_session_lanes(
        DirectQuicDialParams {
            endpoint: client,
            client_config,
            remote_addr: address,
            server_name: "localhost",
        },
        LaneRuntimeConfig::new(LaneEndpoint::Deck),
    )
    .await
    .unwrap();
    let (pier, pier_control) = accept.await.unwrap();
    let mut socket =
        crate::resume::direct_session_socket(SessionLaneSocket::new(pier, pier_control));
    let lanes = Some(socket.lanes().clone());
    let session = Arc::new(crate::share::BrokerSession::new(
        Arc::clone(&rig.lab.book),
        loopback(),
        rig.hub,
    ));
    let (broker_end, agent_end) = tokio::io::duplex(1024 * 1024);
    let agent = WebSocketStream::from_raw_socket(agent_end, Role::Server, None).await;
    let relay = tokio::spawn(async move {
        let mut broker = WebSocketStream::from_raw_socket(broker_end, Role::Client, None).await;
        let (_controls_tx, mut controls) = watch::channel(AgentControl::new(
            1,
            arcen_telemetry::OperationalProfile::Info,
            arcen_telemetry::QosTargets::default(),
            false,
            0,
        ));
        let (_shutdown_tx, mut shutdown) = watch::channel(false);
        let identity = WindowsSessionIdentity {
            session_id,
            user_sid: "S-1-5-21-1000".to_string(),
            user: "artist".to_string(),
            domain: "EXAMPLE".to_string(),
            state: "active".to_string(),
            launch_backend: "wts".to_string(),
        };
        let outcome = relay_one_attachment(
            &mut socket,
            &mut broker,
            &identity,
            "S-1-5-21-1000",
            &mut controls,
            None,
            &mut shutdown,
            lanes,
            None,
            false,
            &arcen_observability::ServiceHealth::new(),
            std::process::id(),
            through_broker.then_some(&*session),
        )
        .await;
        match outcome {
            RelayOutcome::ExplicitClose => "explicit close".to_owned(),
            RelayOutcome::UnexpectedLoss(reason) => format!("loss: {reason}"),
            RelayOutcome::AgentFailure(error) => format!("agent failure: {error}"),
            RelayOutcome::NativeSessionEnded(error) => format!("native: {error}"),
            _ => "another end".to_owned(),
        }
    });
    let mut agent = agent;
    agent.send(Message::Text(HELLO.into())).await.unwrap();
    let grant = deck_text(&mut control).await;
    accept_attachment(&deck, &serde_json::from_str(&grant).unwrap()).unwrap();
    assert!(deck_text(&mut control).await.contains("server_hello"));
    agent
        .send(Message::Text(
            serde_json::to_string(&AgentStreamingReady {
                msg_type: AgentStreamingReady::TYPE.to_string(),
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    if through_broker {
        send_control(&control, rig.lab.via()).await;
    }
    Operator {
        deck,
        control,
        agent: Some(agent),
        relay,
        session_id,
    }
}

impl Operator {
    fn agent(&mut self) -> &mut WebSocketStream<tokio::io::DuplexStream> {
        self.agent.as_mut().expect("the agent is still there")
    }

    /// Reads Deck control texts until one contains `needle`; all of them, in
    /// order, the match last (an earlier message is never lost to the wait).
    async fn collect_until(&mut self, needle: &str) -> Vec<String> {
        let mut seen = Vec::new();
        loop {
            let text = deck_text(&mut self.control).await;
            let done = text.contains(needle);
            seen.push(text);
            if done {
                return seen;
            }
        }
    }

    /// Reads Deck control texts until one contains `needle`.
    async fn text_with(&mut self, needle: &str) -> String {
        self.collect_until(needle).await.pop().unwrap()
    }

    /// Everything the Deck's control lane carries until the Close, in order
    /// (`Some(index)` of the Close among them), or until it ends.
    async fn records_until_close(&mut self) -> (Vec<String>, Option<usize>) {
        let mut texts = Vec::new();
        loop {
            match tokio::time::timeout(STEP, self.control.reader.next_record()).await {
                Ok(Ok(SessionRecord::Text(text))) => texts.push(text),
                Ok(Ok(SessionRecord::Close(_))) => {
                    let at = texts.len();
                    return (texts, Some(at));
                }
                Ok(Ok(_)) => {}
                _ => return (texts, None),
            }
        }
    }

    /// The Deck's Share button, then a share of `monitor`.
    async fn share(&mut self, monitor: u16) -> ShareId {
        self.text_with("\"available\":true").await;
        send_control(&self.control, ShareStartMsg::new(monitor).to_text()).await;
        loop {
            let text = deck_text(&mut self.control).await;
            if let Some(started) = ShareStartedMsg::read(&text) {
                return started.share_id;
            }
            assert!(!text.contains("share_refused"), "{text}");
        }
    }
}

fn video(key: bool, filler: u8) -> Vec<u8> {
    let mut frame = arcen_protocol::encode_video_header(arcen_protocol::VideoHeader {
        frame_type: arcen_protocol::FrameType::VideoH265,
        codec: arcen_protocol::VideoCodec::H265,
        chroma: arcen_protocol::ChromaSubsampling::Yuv420,
        flags: if key {
            arcen_protocol::wire::VIDEO_KEYFRAME_FLAG
        } else {
            0
        },
        timestamp_ms: 0,
        monitor_id: 0,
        topology_generation: 0,
        stream_epoch: 0,
    });
    frame.extend_from_slice(&[filler; 64]);
    frame
}

fn audio(index: u32) -> Vec<u8> {
    let mut frame = encode_audio_header(AudioHeader {
        codec: AudioCodec::Opus,
        timestamp_ms: index,
    })
    .to_vec();
    frame.extend_from_slice(&[7; 60]);
    frame
}

/// Sends the agent's video and audio, and collects what the operator's Deck
/// receives on its video and audio lanes.
async fn stream(op: &mut Operator) -> (Vec<Vec<u8>>, Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut video_lane = PeerLaneReader::new(&op.deck, LaneRole::Video);
    let mut audio_lane = PeerLaneReader::new(&op.deck, LaneRole::AudioOutput);
    let (mut sent_video, mut sent_audio) = (Vec::new(), Vec::new());
    for index in 0..FRAMES {
        let frame = video(index % 10 == 0, index as u8);
        op.agent()
            .send(Message::Binary(frame.clone()))
            .await
            .unwrap();
        sent_video.push(frame);
        if index % 4 == 0 {
            let frame = audio(index as u32);
            op.agent()
                .send(Message::Binary(frame.clone()))
                .await
                .unwrap();
            sent_audio.push(frame);
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let mut got_video = Vec::new();
    while got_video.len() < sent_video.len() {
        match tokio::time::timeout(STEP, video_lane.next())
            .await
            .expect("the operator receives every frame")
            .expect("video lane")
        {
            PeerLaneEvent::Frame(frame) => got_video.push(frame.to_vec()),
            PeerLaneEvent::Opened { .. } | PeerLaneEvent::Lost { .. } => {}
        }
    }
    let mut got_audio = Vec::new();
    while got_audio.len() < sent_audio.len() {
        match tokio::time::timeout(STEP, audio_lane.next())
            .await
            .expect("the operator receives every audio frame")
            .expect("audio lane")
        {
            PeerLaneEvent::Frame(frame) => got_audio.push(frame.to_vec()),
            PeerLaneEvent::Opened { .. } | PeerLaneEvent::Lost { .. } => {}
        }
    }
    assert_eq!(got_video, sent_video, "the operator's video");
    assert_eq!(got_audio, sent_audio, "the operator's audio");
    (got_video, got_audio, sent_video)
}

/// The share records of one frame type.
fn of_type(connection: &ShareConnection, frame_type: u8) -> Vec<Vec<u8>> {
    connection
        .recording()
        .binaries
        .into_iter()
        .filter(|record| record.first() == Some(&frame_type))
        .collect()
}

/// ADR 0037: a share is the operator's own bytes sent a second time and
/// nothing a share does reaches the operator. The same agent output through
/// the real relay gives the operator identical video and audio with no share,
/// a live share and a share whose broker never reads; the live share carries
/// the operator's picture from a key frame and its audio, and the Deck gets a
/// `share_stats` naming the share.
#[tokio::test]
async fn the_operators_stream_is_identical_with_no_share_a_live_share_and_a_stalled_share() {
    let alone = {
        let rig = Rig::new("pin-none");
        let mut op = operator(&rig, false).await;
        let (video, audio, _) = stream(&mut op).await;
        op.control
            .sender
            .send(arcen_transport::quic::session_record_bytes(
                &SessionRecord::Close(None),
            ))
            .await
            .unwrap();
        assert_eq!(op.relay.await.unwrap(), "explicit close");
        (video, audio)
    };
    for stalled in [false, true] {
        let rig = Rig::new(if stalled { "pin-stalled" } else { "pin-live" });
        let mut op = operator(&rig, true).await;
        let share_id = op.share(1).await;
        let connection = rig.attach(&share_id).await;
        if stalled {
            connection.stall();
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (video, audio, sent) = stream(&mut op).await;
        assert_eq!((video, audio), alone, "stalled: {stalled}");
        if !stalled {
            assert!(
                connection
                    .wait_until(STEP, |recording| recording.binaries.len() >= 4)
                    .await,
                "the share receives records"
            );
            let video_records = of_type(&connection, arcen_protocol::FrameType::VideoH265 as u8);
            assert!(video_records.iter().all(|record| sent.contains(record)));
            let first = arcen_protocol::wire::decode_video_header(&video_records[0]).unwrap();
            assert!(first.is_keyframe(), "a share joins at a key frame");
            // The session's audio is the operator's audio, seen by the tap.
            let audio_records = of_type(&connection, arcen_protocol::FrameType::Audio as u8);
            assert!(!audio_records.is_empty(), "the share carries the audio");
            let stats = op.text_with("share_stats").await;
            assert_eq!(
                ShareStatsMsg::read(&stats).unwrap().share_id,
                Some(share_id)
            );
        }
        op.control
            .sender
            .send(arcen_transport::quic::session_record_bytes(
                &SessionRecord::Close(None),
            ))
            .await
            .unwrap();
        assert_eq!(op.relay.await.unwrap(), "explicit close");
    }
}

/// X4: when the agent or the Windows session ends, the Deck is told why its
/// share ended while its control lane is writable, and the share's
/// connection ends.
#[tokio::test]
async fn the_deck_is_told_why_a_share_ended_when_the_agent_or_the_session_ends() {
    // A failed agent, a confirmed lock, and a monitor that merely failed.
    for (name, reason, outcome_starts) in [
        ("end-agent", "\"session_ended\"", "agent failure"),
        ("end-session", "\"locked\"", "native"),
        ("end-monitor", "\"session_ended\"", "native"),
    ] {
        let rig = Rig::new(name);
        let mut op = operator(&rig, true).await;
        let share_id = op.share(1).await;
        let connection = rig.attach(&share_id).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        match name {
            "end-agent" => {
                op.agent().send(Message::Close(None)).await.unwrap();
            }
            "end-session" => {
                crate::windows_session::test_probe::set_locked(op.session_id);
                crate::windows_session::test_probe::set(
                    op.session_id,
                    Err(
                        "Windows session locked; secure-desktop capture and input are unsupported"
                            .to_owned(),
                    ),
                );
            }
            _ => crate::windows_session::test_probe::set(
                op.session_id,
                Err("Windows session monitor task failed".to_owned()),
            ),
        }
        let (texts, close) = op.records_until_close().await;
        let ended = texts
            .iter()
            .position(|text| text.contains("share_ended"))
            .expect("told");
        assert!(texts[ended].contains(reason), "{name}: {texts:?}");
        if name == "end-agent" {
            assert!(close.is_some_and(|at| ended < at), "{name}: {texts:?}");
        }
        assert!(
            connection.wait_closed(STEP).await.is_some(),
            "{name}: the share connection ends"
        );
        let outcome = op.relay.await.unwrap();
        assert!(outcome.starts_with(outcome_starts), "{name}: {outcome}");
    }
}

/// The service hears the sign-out as the agent goes, in either order: inside
/// the grace the Deck is told `signed_out`, then the Close; after it the end
/// stays `session_ended` (a real agent failure).
#[tokio::test]
async fn a_sign_out_is_told_to_the_deck_before_the_close_only_within_the_grace() {
    for (name, reason) in [
        ("signout-first", "\"signed_out\""),
        ("signout-late", "\"signed_out\""),
        ("signout-too-late", "\"session_ended\""),
    ] {
        let rig = Rig::new(name);
        let mut op = operator(&rig, true).await;
        let share_id = op.share(1).await;
        let connection = rig.attach(&share_id).await;
        let session_id = op.session_id;
        if name == "signout-first" {
            crate::windows_session::note_sign_out(session_id);
        }
        op.agent().send(Message::Close(None)).await.unwrap();
        let mut told = Vec::new();
        match name {
            // The share connection is cancelled as the wait begins: the
            // notice comes inside the grace.
            "signout-late" => {
                assert!(connection.wait_closed(STEP).await.is_some(), "{name}");
                crate::windows_session::note_sign_out(session_id);
            }
            // The Deck is told once the grace is over: a notice after that
            // is not one.
            "signout-too-late" => {
                told = tokio::time::timeout(STEP, op.collect_until("share_ended"))
                    .await
                    .expect("told at the deadline");
                crate::windows_session::note_sign_out(session_id);
            }
            _ => {}
        }
        let (mut texts, mut close) = op.records_until_close().await;
        if !told.is_empty() {
            let at = told.len();
            told.append(&mut texts);
            (texts, close) = (told, close.map(|close| close + at));
        }
        let ended = texts
            .iter()
            .position(|text| text.contains("share_ended"))
            .expect("told");
        assert!(texts[ended].contains(reason), "{name}: {texts:?}");
        assert!(close.is_some_and(|at| ended < at), "{name}: {texts:?}");
        assert!(connection.wait_closed(STEP).await.is_some(), "{name}");
        let outcome = op.relay.await.unwrap();
        assert!(outcome.starts_with("agent failure"), "{name}: {outcome}");
    }
}

/// The shares stop the moment the attachment ends, before anyone knows why:
/// the share connection is cancelled with the agent still running and no
/// LOGOFF yet, a broker detaching meanwhile changes nothing, and the one
/// notice is `signed_out` when the proof arrives inside the grace.
#[tokio::test]
async fn shares_stop_at_once_and_a_detach_during_the_wait_still_ends_as_a_sign_out() {
    let rig = Rig::new("stop-at-once");
    let mut op = operator(&rig, true).await;
    let share_id = op.share(1).await;
    let connection = rig.attach(&share_id).await;
    // The agent stays connected: only its Close ends the attachment.
    op.agent().send(Message::Close(None)).await.unwrap();
    assert!(
        connection.wait_closed(STEP).await.is_some(),
        "the share connection is cancelled before the wait is over"
    );
    assert_eq!(rig.hub.registry().live_count(), 0, "the share is retired");
    assert!(!op.relay.is_finished(), "the wait for the notice is on");
    drop(connection);
    crate::windows_session::note_sign_out(op.session_id);
    let (texts, close) = op.records_until_close().await;
    let ended: Vec<_> = texts.iter().filter(|t| t.contains("share_ended")).collect();
    assert_eq!(ended.len(), 1, "{texts:?}");
    assert!(ended[0].contains("\"signed_out\""), "{texts:?}");
    assert!(
        !texts.iter().any(|t| t.contains("broker_detached")),
        "{texts:?}"
    );
    assert!(close.is_some(), "{texts:?}");
}

/// A sign-out heard while the agent and the monitor are both live ends the
/// shares at once: one `signed_out`, the share connection cancelled, and no
/// Close sent first; the later end of the attachment says nothing more.
#[tokio::test]
async fn a_sign_out_heard_while_the_agent_runs_ends_the_shares_at_once() {
    let rig = Rig::new("signout-live");
    let mut op = operator(&rig, true).await;
    let share_id = op.share(1).await;
    let connection = rig.attach(&share_id).await;
    crate::windows_session::note_sign_out(op.session_id);
    // The Deck's `share_stats` keep coming, so an end that never comes must
    // fail the wait, not loop in it.
    let told = tokio::time::timeout(STEP, op.collect_until("share_ended"))
        .await
        .expect("told at once");
    assert!(told.last().unwrap().contains("\"signed_out\""), "{told:?}");
    assert!(
        connection.wait_closed(STEP).await.is_some(),
        "media stopped"
    );
    assert!(!op.relay.is_finished(), "nothing ended the attachment");
    op.agent().send(Message::Close(None)).await.unwrap();
    let (texts, close) = op.records_until_close().await;
    assert!(close.is_some(), "{texts:?}");
    assert!(
        !texts.iter().any(|t| t.contains("share_ended")),
        "{texts:?}"
    );
}

/// The Deck is told on the wire that the Share button is gone.
fn is_withdrawn(text: &str) -> bool {
    text.contains("share_available") && text.contains("\"available\":false")
}

/// Once the session is signing out no share starts, with or without one
/// before it, and the attachment is still running when the start is refused.
#[tokio::test]
async fn after_a_sign_out_no_share_starts_with_or_without_one_before() {
    for (name, shared) in [("refuse-none", false), ("refuse-one", true)] {
        let rig = Rig::new(name);
        let mut op = operator(&rig, true).await;
        if shared {
            op.share(1).await;
        } else {
            op.text_with("\"available\":true").await;
        }
        crate::windows_session::note_sign_out(op.session_id);
        let mut told = Vec::new();
        if shared {
            told = tokio::time::timeout(STEP, op.collect_until("share_ended"))
                .await
                .unwrap_or_else(|_| panic!("{name}: the share ends"));
        }
        send_control(&op.control, ShareStartMsg::new(1).to_text()).await;
        told.extend(
            tokio::time::timeout(STEP, op.collect_until("share_refused"))
                .await
                .expect("the start is refused"),
        );
        if !told.iter().any(|t| is_withdrawn(t)) {
            told.extend(
                tokio::time::timeout(STEP, op.collect_until("\"available\":false"))
                    .await
                    .expect("the Share button is withdrawn"),
            );
        }
        assert!(told.iter().any(|t| is_withdrawn(t)), "{name}: {told:?}");
        assert!(
            !told.iter().any(|t| ShareStartedMsg::read(t).is_some()),
            "{name}: {told:?}"
        );
        assert!(!op.relay.is_finished(), "{name}: the attachment runs on");
    }
}

/// A recorded sign-out and a queued `share_start` both ready when the relay
/// next polls (it was busy in the monitor's held probe): the sign-out goes
/// first, so no share starts, the availability is withdrawn on the wire, and
/// the start is refused.
#[tokio::test]
async fn a_queued_share_start_never_beats_a_recorded_sign_out() {
    let rig = Rig::new("start-vs-signout");
    let mut op = operator(&rig, true).await;
    op.text_with("\"available\":true").await;
    let id = op.session_id;
    crate::windows_session::test_probe::hold(id, true);
    // The monitor's first look is at 2 s; the relay then waits in it.
    crate::windows_session::test_probe::held_entered(id).await;
    crate::windows_session::note_sign_out(id);
    send_control(&op.control, ShareStartMsg::new(1).to_text()).await;
    crate::windows_session::test_probe::hold(id, false);
    let (told, _) = op.records_until_close().await;
    assert!(told.iter().any(|t| t.contains("share_refused")), "{told:?}");
    assert!(told.iter().any(|t| is_withdrawn(t)), "{told:?}");
    assert!(
        !told.iter().any(|t| ShareStartedMsg::read(t).is_some()),
        "{told:?}"
    );
    assert_eq!(rig.hub.registry().live_count(), 0, "no share exists");
}

/// The monitor's probe is held in the relay when the logon's sign-out is
/// recorded, and fails once released: the relay never heard the bell, yet the
/// Deck is told `signed_out` once (not `session_ended`); a native end has no
/// Close of its own to send, so none may come first.
#[tokio::test]
async fn a_sign_out_recorded_during_a_held_probe_is_told_as_one() {
    let rig = Rig::new("held-probe-signout");
    let mut op = operator(&rig, true).await;
    let share_id = op.share(1).await;
    let connection = rig.attach(&share_id).await;
    let id = op.session_id;
    crate::windows_session::test_probe::hold(id, true);
    crate::windows_session::test_probe::held_entered(id).await;
    crate::windows_session::note_sign_out(id);
    crate::windows_session::test_probe::set(id, Err("Windows session is gone".to_owned()));
    crate::windows_session::test_probe::hold(id, false);
    let (texts, close) = op.records_until_close().await;
    let ended: Vec<_> = texts
        .iter()
        .enumerate()
        .filter(|(_, t)| t.contains("share_ended"))
        .collect();
    assert_eq!(ended.len(), 1, "{texts:?}");
    assert!(ended[0].1.contains("\"signed_out\""), "{texts:?}");
    assert!(close.is_none_or(|at| ended[0].0 < at), "{texts:?}");
    assert!(connection.wait_closed(STEP).await.is_some());
    let outcome = op.relay.await.unwrap();
    assert!(outcome.starts_with("native"), "{outcome}");
}

/// A sign-out that comes while the wait is on is heard: the wait is polled
/// once, so it is known to be waiting, and the notice comes then.
#[tokio::test]
async fn a_sign_out_during_the_wait_is_heard_without_waiting_out_the_grace() {
    let id = NEXT_SESSION_ID.fetch_add(1, Ordering::SeqCst);
    let started = Instant::now();
    let mut wait = std::pin::pin!(sign_out_heard((id, started)));
    let waiting = std::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::future::Future::poll(wait.as_mut(), cx).is_pending())
    });
    assert!(waiting.await, "nothing is heard yet");
    crate::windows_session::note_sign_out(id);
    assert!(wait.await);
    assert!(started.elapsed() < SIGN_OUT_GRACE / 2, "not waited out");
}

/// What Windows does on a real sign-out (measured on the lab host): the agent
/// is told first and says so, its pipe closes some 50 ms later, and the
/// service hears nothing for seconds. The agent's word alone ends the share as
/// a sign-out, with the agent gone or still running.
#[tokio::test]
async fn the_agents_own_sign_out_notice_ends_the_share_as_a_sign_out() {
    let notice = || {
        format!(
            "{{\"type\":\"{}\"}}",
            crate::windows_session::AGENT_SESSION_ENDING
        )
    };
    for (name, agent_goes) in [("notice-then-exit", true), ("notice-agent-stays", false)] {
        let rig = Rig::new(name);
        let mut op = operator(&rig, true).await;
        op.share(1).await;
        op.agent()
            .send(Message::Text(notice().into()))
            .await
            .unwrap();
        if agent_goes {
            op.agent.take();
        }
        let told = tokio::time::timeout(STEP, op.collect_until("share_ended"))
            .await
            .expect("told at once");
        assert!(
            told.last().unwrap().contains("\"signed_out\""),
            "{name}: {told:?}"
        );
        if !agent_goes {
            assert!(!op.relay.is_finished(), "{name}: the attachment runs on");
        }
    }
}

/// A Deck may not send the agent's sign-out notice: it is refused as reserved
/// and never reaches the shares as a sign-out.
#[tokio::test]
async fn a_deck_cannot_send_the_agents_sign_out_notice() {
    let rig = Rig::new("deck-notice");
    let mut op = operator(&rig, true).await;
    op.share(1).await;
    let notice = format!(
        "{{\"type\":\"{}\"}}",
        crate::windows_session::AGENT_SESSION_ENDING
    );
    send_control(&op.control, notice).await;
    let outcome = tokio::time::timeout(STEP, &mut op.relay)
        .await
        .expect("refused at once")
        .unwrap();
    assert!(outcome.starts_with("agent failure"), "{outcome}");
}

/// Only a sign-out of this logon counts: not an earlier one (an id the next
/// logon reuses), not another session's, not one that ends nothing.
#[tokio::test]
async fn only_this_logons_sign_out_ends_a_share_as_a_sign_out() {
    use arcen_protocol::share::ShareEndReason as Why;
    let id = NEXT_SESSION_ID.fetch_add(8, Ordering::SeqCst);
    let other = id + 1;
    crate::windows_session::note_sign_out(id);
    std::thread::sleep(Duration::from_millis(5));
    let mark = Instant::now();
    let failed = || RelayOutcome::AgentFailure("session agent closed".to_owned());
    // The earlier logon's sign-out, and an unrelated id's: neither is this one's.
    assert_eq!(
        share_end_reason(&failed(), (id, mark), true).await,
        Why::SessionEnded
    );
    crate::windows_session::note_sign_out(other);
    assert_eq!(
        share_end_reason(&failed(), (id, mark), true).await,
        Why::SessionEnded
    );
    // This logon's sign-out, also when a logon follows at once.
    crate::windows_session::note_sign_out(id);
    assert_eq!(
        share_end_reason(&failed(), (id, mark), true).await,
        Why::SignedOut
    );
    // A sign-out heard while the Deck leaves is the Deck leaving.
    assert_eq!(
        share_end_reason(&RelayOutcome::ExplicitClose, (id, mark), true).await,
        Why::Disconnected
    );
    // A sign-out heard before a failed probe is a sign-out, not the failure.
    let probe_failed = RelayOutcome::NativeSessionEnded("probe failed".to_owned());
    assert_eq!(
        share_end_reason(&probe_failed, (id, mark), true).await,
        Why::SignedOut
    );
    // A failed monitor is not a sign-out; a confirmed lock is a lock.
    let lost = || RelayOutcome::NativeSessionEnded("monitor failed".to_owned());
    assert_eq!(
        share_end_reason(&lost(), (id + 2, mark), true).await,
        Why::SessionEnded
    );
    crate::windows_session::test_probe::set_locked(id + 3);
    assert_eq!(
        share_end_reason(&lost(), (id + 3, mark), true).await,
        Why::Locked
    );
}

/// A late notice does not win after the deadline, and an early one is not
/// waited out. The two sides are well apart: a notice while the wait is
/// known to be on, and one far past the grace.
#[tokio::test]
async fn the_wait_for_a_sign_out_is_strictly_bounded() {
    use arcen_protocol::share::ShareEndReason as Why;
    let failed = RelayOutcome::AgentFailure("session agent closed".to_owned());
    // Early: the wait is polled once (so it is on), then the notice comes.
    let id = NEXT_SESSION_ID.fetch_add(1, Ordering::SeqCst);
    let mark = Instant::now();
    let mut wait = std::pin::pin!(share_end_reason(&failed, (id, mark), true));
    let waiting = std::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::future::Future::poll(wait.as_mut(), cx).is_pending())
    });
    assert!(waiting.await, "the wait is on");
    crate::windows_session::note_sign_out(id);
    assert_eq!(wait.await, Why::SignedOut);
    assert!(mark.elapsed() < SIGN_OUT_GRACE / 2, "not waited out");
    // Late: the notice is due long after the deadline, so the deadline ends
    // the wait first.
    let id = NEXT_SESSION_ID.fetch_add(1, Ordering::SeqCst);
    let mark = Instant::now();
    let late = tokio::spawn(async move {
        tokio::time::sleep(SIGN_OUT_GRACE * 3).await;
        crate::windows_session::note_sign_out(id);
    });
    assert_eq!(
        share_end_reason(&failed, (id, mark), true).await,
        Why::SessionEnded
    );
    assert!(!late.is_finished(), "the notice was still to come");
    assert!(
        mark.elapsed() >= SIGN_OUT_GRACE * 9 / 10,
        "the grace was paid"
    );
    late.abort();
}

/// Without a live share nothing waits; with one, only the notice does: the
/// devices are released at once, and the Deck is told after the grace, then
/// the Close arrives.
#[tokio::test]
async fn the_wait_never_delays_a_release_and_no_live_share_waits_for_nothing() {
    let rig = Rig::new("no-delay");
    let outcome = RelayOutcome::AgentFailure("session agent closed".to_owned());
    for live in [false, true] {
        let (pier_lanes, _deck, _deck_control, _held) = lane_pair().await;
        let key = 9100 + u64::from(live);
        let mut observer =
            crate::share::ShareObserver::new(rig.hub.open_session(key, &pier_lanes, loopback()));
        observer.note_via(Some(rig.lab.fingerprint()));
        observer.session().set_served_monitors(&[1]);
        if live {
            assert!(observer.on_deck_text(&ShareStartMsg::new(1).to_text()));
        }
        let (deck_end, client_end) = tokio::io::duplex(64 * 1024);
        let mut deck = WebSocketStream::from_raw_socket(deck_end, Role::Client, None).await;
        let mut client = WebSocketStream::from_raw_socket(client_end, Role::Server, None).await;
        let id = NEXT_SESSION_ID.fetch_add(1, Ordering::SeqCst);
        let started = Instant::now();
        let released = std::sync::Mutex::new(None);
        end_attachment(
            &mut client,
            Some(observer),
            &outcome,
            (id, Instant::now()),
            Some(Message::Close(None)),
            async { *released.lock().unwrap() = Some(started.elapsed()) },
        )
        .await;
        let total = started.elapsed();
        let released = released.lock().unwrap().expect("the devices were released");
        assert!(
            released < Duration::from_millis(200),
            "live {live}: {released:?}"
        );
        if live {
            assert!(total >= Duration::from_millis(900), "{total:?}");
            let first = deck.next().await.unwrap().unwrap();
            assert!(
                first.to_text().unwrap().contains("share_started"),
                "{first:?}"
            );
            let ended = deck.next().await.unwrap().unwrap();
            assert!(
                ended.to_text().unwrap().contains("\"session_ended\""),
                "{ended:?}"
            );
        } else {
            assert!(total < Duration::from_millis(500), "{total:?}");
        }
        assert!(
            matches!(deck.next().await, Some(Ok(Message::Close(_)))),
            "live {live}"
        );
    }
}

/// A Deck whose control lane is full costs the end of the attachment no more
/// than the bound: the share has ended, and the end returns.
#[tokio::test]
async fn a_full_control_lane_bounds_the_end_of_a_signed_out_share() {
    let rig = Rig::new("signout-full");
    let (pier_lanes, _deck, _deck_control, _held) = lane_pair().await;
    let mut observer =
        crate::share::ShareObserver::new(rig.hub.open_session(9002, &pier_lanes, loopback()));
    observer.note_via(Some(rig.lab.fingerprint()));
    observer.session().set_served_monitors(&[1]);
    assert!(observer.on_deck_text(&ShareStartMsg::new(1).to_text()));
    let (_deck_end, client_end) = tokio::io::duplex(8);
    let mut client = WebSocketStream::from_raw_socket(client_end, Role::Server, None).await;
    let outcome = RelayOutcome::NativeSessionEnded("monitor failed".to_owned());
    let started = Instant::now();
    let session = (7, Instant::now());
    end_attachment(
        &mut client,
        Some(observer),
        &outcome,
        session,
        None,
        async {},
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(rig.hub.registry().live_count(), 0, "the share ended");
}

/// An administrator's block, applied through the snapshot the refresher
/// keeps, ends a live share on the relay: the Deck is told `blocked` and the
/// connection ends. No file is read on the relay.
#[tokio::test]
async fn blocking_sharing_ends_a_live_share_and_the_deck_is_told() {
    let rig = Rig::new("blocked");
    let mut op = operator(&rig, true).await;
    let share_id = op.share(1).await;
    let connection = rig.attach(&share_id).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    rig.snapshot(SharingPolicy::Blocked);
    // One ordered read: the Share button is withdrawn (disabled with its
    // reason) and the share's end is told, in the order the driver sends them.
    let told = op.collect_until("share_ended").await;
    assert!(told.last().unwrap().contains("\"blocked\""), "{told:?}");
    assert!(
        told.iter().any(|text| text.contains("\"available\":false")),
        "the button is disabled: {told:?}"
    );
    assert!(connection.wait_closed(STEP).await.is_some());
}

/// X4: the agent's explicit Close, and the agent's `HoldsDesk`, reach the Deck
/// only after the shares' notices: an ordered Close is not an EOF.
#[tokio::test]
async fn the_agents_close_and_holds_desk_follow_the_shares_notices() {
    for holds_desk in [false, true] {
        let rig = Rig::new(if holds_desk {
            "holds-desk"
        } else {
            "agent-close"
        });
        let mut op = operator(&rig, true).await;
        let share_id = op.share(1).await;
        let connection = rig.attach(&share_id).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        if holds_desk {
            let status = serde_json::to_string(&AgentAttachmentStatus::holds_desk()).unwrap();
            op.agent().send(Message::Text(status.into())).await.unwrap();
        } else {
            op.agent().close(None).await.unwrap();
        }
        let (texts, close_at) = op.records_until_close().await;
        let close_at = close_at.expect("the Deck gets the terminal Close");
        let ended_at = texts
            .iter()
            .position(|text| text.contains("share_ended"))
            .unwrap_or_else(|| {
                panic!("holds_desk {holds_desk}: no notice before the Close: {texts:?}")
            });
        assert!(ended_at < close_at, "the notice precedes the Close");
        assert!(connection.wait_closed(STEP).await.is_some());
        let outcome = op.relay.await.unwrap();
        assert!(outcome.starts_with("agent failure"), "{outcome}");
    }
}

/// W1: a share of a single stream joins a canvas display with a reset request
/// for the monitor the canvas records carry (0), which is what the encoder
/// answers.
#[tokio::test]
async fn a_share_joining_a_canvas_display_asks_for_a_reset_of_the_records_own_monitor() {
    let rig = Rig::new("canvas");
    let mut op = operator(&rig, true).await;
    let share_id = op.share(1).await;
    let mut record = vec![0_u8; arcen_protocol::canvas::CANVAS_PREFIX_BYTES];
    record[0] = arcen_protocol::FrameType::Canvas as u8;
    record[1] = arcen_protocol::canvas::CANVAS_RECORD_VERSION;
    record[2] = arcen_protocol::canvas::CanvasRecordKind::Frame.wire();
    op.agent().send(Message::Binary(record)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _connection = rig.attach(&share_id).await;
    let request = loop {
        match tokio::time::timeout(STEP, op.agent().next())
            .await
            .expect("the agent is asked for a reset")
        {
            Some(Ok(Message::Text(text))) if text.contains("canvas_reset_request") => break text,
            Some(Ok(_)) => {}
            other => panic!("{other:?}"),
        }
    };
    let request: arcen_protocol::canvas::CanvasControlMsg = serde_json::from_str(&request).unwrap();
    assert!(
        matches!(
            request,
            arcen_protocol::canvas::CanvasControlMsg::CanvasResetRequest { monitor_id: 0, .. }
        ),
        "{request:?}"
    );
}

/// W2: a live share holds no pre-sign-in place: the one place is taken for the
/// negotiation and given back when the attach is accepted, so an ordinary
/// connection is admitted while the share lives.
#[tokio::test]
async fn a_live_share_gives_back_its_pre_sign_in_place_when_it_attaches() {
    let rig = Rig::new("places");
    let mut op = operator(&rig, true).await;
    let share_id = op.share(1).await;
    let _connection = rig.attach(&share_id).await;
    for _ in 0..200 {
        if rig.admitted.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        rig.admitted.load(Ordering::SeqCst),
        1,
        "the attach was accepted"
    );
    assert!(
        rig.places.try_enter(loopback()).is_ok(),
        "the share holds no place; an ordinary connection is admitted"
    );
}

/// A share connection with a token that is not the paired broker's is closed
/// with no word, not before the ADR 0033 floor, and ends nothing.
#[tokio::test]
async fn a_refused_share_connection_gets_no_word_and_ends_nothing() {
    let rig = Rig::new("refused");
    let mut op = operator(&rig, true).await;
    let share_id = op.share(1).await;
    let refused = LoopbackBroker::attach_with_token(
        "127.0.0.1",
        rig.share_port,
        rig.share_pin,
        &"ab".repeat(32),
        &share_id,
    )
    .await
    .expect("reachable");
    let after = refused.wait_closed(STEP).await.expect("closed");
    assert!(after >= Duration::from_millis(240), "{after:?}");
    let recording = refused.recording();
    assert!(recording.texts.is_empty() && recording.binaries.is_empty());
    assert!(
        rig.hub.registry().is_live(&share_id),
        "a refusal ends nothing"
    );
    assert_eq!(rig.admitted.load(Ordering::SeqCst), 0);
}

/// A QUIC connection pair, as an operator's: the Pier's lanes and the Deck's.
async fn lane_pair() -> (
    LaneConnection,
    LaneConnection,
    SessionLane,
    SessionSocketHolder,
) {
    let (server_config, client_config, _) = configs();
    let server = quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
    let address = server.local_addr().unwrap();
    let client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let accept = tokio::spawn(async move {
        let connection = server.accept().await.unwrap().await.unwrap();
        accept_session_lanes(connection, LaneRuntimeConfig::new(LaneEndpoint::Pier), STEP)
            .await
            .unwrap()
    });
    let (deck, deck_control) = connect_session_lanes(
        DirectQuicDialParams {
            endpoint: client,
            client_config,
            remote_addr: address,
            server_name: "localhost",
        },
        LaneRuntimeConfig::new(LaneEndpoint::Deck),
    )
    .await
    .unwrap();
    let (pier, pier_control) = accept.await.unwrap();
    (pier, deck, deck_control, SessionSocketHolder(pier_control))
}

/// Keeps the Pier's control lane alive for a test.
struct SessionSocketHolder(#[allow(dead_code)] SessionLane);

/// R2-10: a USB operation that is still running does not keep a share alive:
/// the share ends, and its connection is cancelled, at the terminal outcome,
/// before the devices are released; the Deck is told, and the terminal Close
/// follows the notice.
#[tokio::test]
async fn a_held_usb_release_does_not_keep_a_share_alive() {
    let rig = Rig::new("usb-held");
    let (pier_lanes, _deck, _deck_control, _held) = lane_pair().await;
    let mut observer =
        crate::share::ShareObserver::new(rig.hub.open_session(9001, &pier_lanes, loopback()));
    observer.note_via(Some(rig.lab.fingerprint()));
    observer.session().set_served_monitors(&[1]);
    assert!(observer.on_deck_text(&ShareStartMsg::new(1).to_text()));
    assert_eq!(rig.hub.registry().live_count(), 1, "the share started");

    let (deck_end, client_end) = tokio::io::duplex(64 * 1024);
    let mut deck = WebSocketStream::from_raw_socket(deck_end, Role::Client, None).await;
    let mut client = WebSocketStream::from_raw_socket(client_end, Role::Server, None).await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let release = {
        let gate = Arc::clone(&gate);
        async move { gate.notified().await }
    };
    let watcher = {
        let hub = rig.hub;
        let gate = Arc::clone(&gate);
        async move {
            let mut ended = false;
            for _ in 0..200 {
                if hub.registry().live_count() == 0 {
                    ended = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Only now is the held release let go.
            gate.notify_one();
            ended
        }
    };
    let outcome = RelayOutcome::NativeSessionEnded("monitor failed".to_owned());
    let session = (7, Instant::now());
    let (_, ended_before_release) = tokio::join!(
        end_attachment(
            &mut client,
            Some(observer),
            &outcome,
            session,
            Some(Message::Close(None)),
            release
        ),
        watcher
    );
    assert!(
        ended_before_release,
        "the share ended while the USB release was still held"
    );
    // The start the harness never delivered, the notice, then the Close.
    let mut texts = Vec::new();
    loop {
        let next = tokio::time::timeout(STEP, deck.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        match next {
            Message::Text(text) => texts.push(text.to_string()),
            Message::Close(_) => break,
            other => panic!("{other:?}"),
        }
    }
    let position = |word: &str| texts.iter().position(|text| text.contains(word));
    let started = position("share_started").expect("the start is owed first");
    let ended = position("share_ended").expect("the end is told");
    assert!(started < ended, "{texts:?}");
    assert!(texts[ended].contains("\"session_ended\""), "{texts:?}");
}

/// R2-02: a sink that fails has not taken the text: it stays owed rather than
/// counting as delivered.
#[test]
fn a_failing_sink_has_not_taken_the_text() {
    struct Failing;
    impl futures_util::Sink<Message> for Failing {
        type Error = ();
        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), ()>> {
            std::task::Poll::Ready(Err(()))
        }
        fn start_send(self: std::pin::Pin<&mut Self>, _: Message) -> Result<(), ()> {
            Err(())
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), ()>> {
            std::task::Poll::Ready(Err(()))
        }
        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), ()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }
    let mut owed = false;
    assert!(!try_send_now(
        &mut Failing,
        Message::Text("x".into()),
        &mut owed
    ));
    assert!(!owed);
}

/// R4 R2-02: a write accepted but not yet flushed is not delivered until the
/// relay has driven the flush to completion with no other traffic.
#[test]
fn a_pending_flush_is_driven_to_completion_by_the_tick() {
    #[derive(Default)]
    struct SlowFlush {
        sent: Vec<Message>,
        flushes_left: u32,
    }
    impl futures_util::Sink<Message> for SlowFlush {
        type Error = ();
        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), ()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn start_send(mut self: std::pin::Pin<&mut Self>, item: Message) -> Result<(), ()> {
            self.sent.push(item);
            self.flushes_left = 2;
            Ok(())
        }
        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), ()>> {
            if self.flushes_left == 0 {
                return std::task::Poll::Ready(Ok(()));
            }
            self.flushes_left -= 1;
            std::task::Poll::Pending
        }
        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), ()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }
    let mut sink = SlowFlush::default();
    let mut owed = false;
    assert!(try_send_now(
        &mut sink,
        Message::Text("end".into()),
        &mut owed
    ));
    assert!(owed, "the write is accepted but not yet delivered");
    drive_flush(&mut sink, &mut owed);
    assert!(owed, "still pending after one tick");
    drive_flush(&mut sink, &mut owed);
    assert!(!owed, "delivered once the flush completed");
    assert_eq!(sink.sent.len(), 1, "never submitted twice");
}

/// R2-09: the paired broker is read for the identity the Pier serves now: a
/// key replacement is seen at once (its book holds no pairing for the new
/// identity), never the first identity forever.
#[test]
fn the_snapshot_follows_the_identity_the_pier_serves_now() {
    let lab = Lab::new("identity");
    let mut policy = crate::share::PolicyReader::new(None, SharingPolicy::Allowed);
    let served = crate::share::read_snapshot(&mut policy, "spki-sha256:pier", &lab.dir);
    assert!(
        served.paired.is_some(),
        "the pairing of the identity served"
    );
    let replaced = crate::share::read_snapshot(&mut policy, "spki-sha256:replaced", &lab.dir);
    assert!(replaced.paired.is_none(), "a replaced key holds no pairing");
    let back = crate::share::read_snapshot(&mut policy, "spki-sha256:pier", &lab.dir);
    assert_eq!(back, served);
}
