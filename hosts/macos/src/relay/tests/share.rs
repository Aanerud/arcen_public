// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A display share through the service, over real QUIC lanes: the Deck's
//! messages, the share connection and the operator's own stream (ADR 0037).
use super::*;
use arcen_protocol::lanes::{LanePurpose, LaneRole, SessionRecord};
use arcen_protocol::share::{
    ShareAttachMsg, ShareAvailableMsg, ShareEndReason, ShareEndedMsg, ShareId, ShareStartMsg,
    ShareStartedMsg, ShareStopMsg,
};
use arcen_transport::quic::{PeerLaneEvent, PeerLaneReader};
use futures_util::{SinkExt as _, StreamExt as _};
use std::sync::Mutex;
use std::time::Instant;
use tokio_tungstenite::tungstenite::Message;

const SESSION: u64 = 1;
const UID: u32 = 501;

/// What the agent's `LockWatch` reports: the shared native state, never signed
/// out (the service reads that from the console).
fn native(locked: bool, lock_epoch: u64, initial: bool) -> String {
    arcen_session::native_state::NativeStateReport::new(locked, false, initial, lock_epoch)
        .to_text()
}

fn source() -> std::net::IpAddr {
    "127.0.0.1".parse().expect("address")
}

/// Pairs a test broker with the Pier's own book, as a broker proves its key,
/// and returns its fingerprint and status token.
fn pair_broker(peers: &PairedPeers) -> (String, String) {
    let broker = TestBroker::new();
    let identity = peers
        .tls
        .material()
        .host_identity()
        .expect("identity")
        .as_str()
        .to_owned();
    let book = peers.book().expect("book");
    let now = arcen_session::paired_status::epoch_secs();
    let via = serde_json::to_string(&arcen_protocol::broker_pairing::ViaBrokerMsg::new(
        broker.fingerprint(),
    ))
    .expect("via");
    book.note_via_broker(&via, source(), now);
    let begin = serde_json::to_string(&arcen_protocol::broker_pairing::BrokerPairBeginMsg::new(
        broker.fingerprint(),
    ))
    .expect("begin");
    let challenge = book
        .begin_broker_pairing(&begin, source(), now)
        .expect("a pending broker is challenged");
    let nonce = arcen_protocol::broker_pairing::BrokerPairChallengeMsg::read(&challenge.text())
        .and_then(|message| message.nonce_bytes())
        .expect("nonce");
    let (scheme, signature) = arcen_transport::key_proof::sign_with_pkcs8(
        &broker.pkcs8,
        &arcen_protocol::broker_pairing::proof_message(&nonce, &identity),
    )
    .expect("signed");
    let proof = serde_json::to_string(&arcen_protocol::broker_pairing::BrokerPairProofMsg::new(
        &broker.der,
        scheme,
        &signature,
    ))
    .expect("proof");
    let paired = book
        .finish_broker_pairing(&challenge, &proof, now)
        .expect("a good proof pairs");
    let token = arcen_protocol::broker_pairing::BrokerPairedMsg::read(&paired)
        .expect("paired")
        .status_token
        .token
        .to_string();
    (broker.fingerprint(), token)
}

/// A session of an account's agent, relayed through the service to a Deck
/// that came through a paired broker and shares monitor 1.
struct Live {
    rig: LaneRig,
    peers: Arc<PairedPeers>,
    token: String,
    share_id: ShareId,
    directory: PathBuf,
}

async fn session(name: &str, share: bool) -> Live {
    session_with(name, share, None).await
}

async fn session_with(name: &str, share: bool, policy: Option<crate::share::PolicySource>) -> Live {
    session_opts(
        name,
        SessionOpts {
            share,
            policy,
            report_lock: true,
            console: None,
            agent_uid: Some(UID),
        },
    )
    .await
}

struct SessionOpts {
    share: bool,
    policy: Option<crate::share::PolicySource>,
    /// The agent reports its screen as unlocked before the hello.
    report_lock: bool,
    /// The console the service reads for a sign-out.
    console: Option<crate::share::ConsoleProbe>,
    /// The serving agent's account; `None` is the login window's agent.
    agent_uid: Option<u32>,
}

async fn session_opts(name: &str, opts: SessionOpts) -> Live {
    let SessionOpts {
        share,
        policy,
        report_lock,
        console,
        agent_uid,
    } = opts;
    let (peers, directory) = paired_peers(name);
    let peers = match policy {
        Some(source) => Arc::new(Arc::try_unwrap(peers).expect("one owner").with_sharing(
            arcen_session::pier_config::SharingPolicy::Allowed,
            Some(source),
        )),
        None => peers,
    };
    peers.set_console_probe(
        console.unwrap_or_else(|| Arc::new(|_| crate::share::ConsoleState::Open)),
    );
    let (fingerprint, token) = pair_broker(&peers);
    // The paired broker is read now, not at the refresher's next turn.
    peers.refresh_shares_now();
    let registry = AgentRegistry::new(None, None);
    let gate = SignInGate::new(leaked_throttle(), Some(source())).paired(Arc::clone(&peers), false);
    let mut rig = lane_rig_handover(
        name,
        false,
        Some((
            SESSION,
            HandoverRelay {
                registry: Arc::clone(&registry),
                agent_uid,
                connection: SESSION,
                peer: "127.0.0.1:50000".to_owned(),
                replay: None,
            },
        )),
        Some(gate),
    )
    .await;
    deck_answers(&mut rig).await;
    rig.agent
        .send(Message::Text(
            r#"{"type":"auth_result","success":true}"#.into(),
        ))
        .await
        .expect("auth_result");
    if report_lock {
        rig.agent
            .send(Message::Text(native(false, 0, true)))
            .await
            .expect("lock report");
    }
    rig.agent
        .send(Message::Text(crate::share::tests::hello_with_monitors()))
        .await
        .expect("server_hello");
    assert!(deck_text(&mut rig).await.contains("auth_result"));
    let grant = deck_text(&mut rig).await;
    arcen_transport::quic::accept_attachment(
        &rig.deck,
        &serde_json::from_str(&grant).expect("grant"),
    )
    .expect("accepted");
    assert!(deck_text(&mut rig).await.contains("server_hello"));

    // The Deck names the broker it came through; the service answers, the
    // agent never hears of it.
    let via = serde_json::to_string(&arcen_protocol::broker_pairing::ViaBrokerMsg::new(
        fingerprint,
    ))
    .expect("via");
    send_text(&rig.deck_control, via).await;
    if agent_uid.is_none() {
        // The login window's agent serves no signed-in desktop: nothing is
        // offered, not even a withdrawal.
        while let Some(text) = next_text(&mut rig.deck_control, Duration::from_secs(1)).await {
            assert!(ShareAvailableMsg::read(&text).is_none(), "{text}");
        }
        return Live {
            rig,
            peers,
            token,
            share_id: ShareId::from_bytes(&[0; 16]),
            directory,
        };
    }
    let offered = ShareAvailableMsg::read(&deck_text(&mut rig).await).expect("share_available");
    assert!(offered.available);
    let share_id = if share {
        send_text(&rig.deck_control, ShareStartMsg::new(1).to_text()).await;
        ShareStartedMsg::read(&deck_text(&mut rig).await)
            .expect("share_started")
            .share_id
    } else {
        ShareId::from_bytes(&[0; 16])
    };
    Live {
        rig,
        peers,
        token,
        share_id,
        directory,
    }
}

/// A broker's connection to the Pier, served by the service.
struct BrokerConnection {
    control: arcen_transport::quic::SessionLane,
    served: tokio::task::JoinHandle<Duration>,
    _keep: (
        arcen_transport::quic::LaneConnection,
        (crate::net::Listener, quinn::Endpoint),
    ),
    dir: PathBuf,
}

/// Connects as a broker would, states the share purpose, sends `first` and
/// has the service serve it, as from `from`.
async fn broker_connects(
    live: &Live,
    name: &str,
    first: Option<String>,
    from: std::net::IpAddr,
) -> BrokerConnection {
    connect_broker(live, name, first.map(SessionRecord::Text), from, None).await
}

/// [`broker_connects`] with any first record, and through the service's
/// admission as `serve_decks` does: the connection holds one of `admission`'s
/// places until its share is attached.
async fn connect_broker(
    live: &Live,
    name: &str,
    first: Option<SessionRecord>,
    from: std::net::IpAddr,
    admission: Option<&Arc<arcen_session::session_admission::PreauthAdmission>>,
) -> BrokerConnection {
    let (mut pier, deck, control, endpoints, dir, _silence) =
        lane_rig_connected_for(name, None, false, LanePurpose::Share).await;
    assert_eq!(pier.lanes().peer_purpose(), Some(LanePurpose::Share));
    if let Some(first) = first {
        control
            .sender
            .send(arcen_transport::quic::session_record_bytes(&first))
            .await
            .expect("send");
    }
    let peers = Arc::clone(&live.peers);
    let place = admission.map(|admission| admission.try_enter(from).expect("a place"));
    let served = tokio::spawn(async move {
        let started = Instant::now();
        serve_share_admitted(pier, &peers, from, place).await;
        started.elapsed()
    });
    BrokerConnection {
        control,
        served,
        _keep: (deck, endpoints),
        dir,
    }
}

fn attach_text(token: &str, share_id: &ShareId) -> String {
    ShareAttachMsg::new(token, share_id.clone())
        .to_text()
        .to_string()
}

async fn next_record(
    control: &mut arcen_transport::quic::SessionLane,
    wait: Duration,
) -> Option<SessionRecord> {
    tokio::time::timeout(wait, control.reader.next_record())
        .await
        .ok()?
        .ok()
}

async fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The Deck's next `share_ended`, after the per-share `share_stats` rows the
/// service sends it once a second, each of which must name `share_id`.
async fn deck_share_ended(
    control: &mut arcen_transport::quic::SessionLane,
    share_id: &ShareId,
) -> ShareEndedMsg {
    loop {
        let Some(SessionRecord::Text(text)) = next_record(control, Duration::from_secs(5)).await
        else {
            panic!("the Deck was told nothing");
        };
        if let Some(stats) = arcen_protocol::share::ShareStatsMsg::read(&text) {
            assert_eq!(stats.share_id.as_ref(), Some(share_id), "one row per share");
        } else if ShareAvailableMsg::read(&text).is_some() {
            // The offer changing is told on the same lane.
        } else {
            let ended = ShareEndedMsg::read(&text).expect("share_ended");
            return ended;
        }
    }
}

impl BrokerConnection {
    /// Reads the lane grant the service sends an attached share, accepts it
    /// as the broker would, and returns a reader of the video lane the
    /// display's records ride (the driver's media lanes, X1).
    async fn attached(&mut self) -> PeerLaneReader {
        let Some(SessionRecord::Text(grant)) =
            next_record(&mut self.control, Duration::from_secs(5)).await
        else {
            panic!("the share was not attached");
        };
        assert!(grant.contains("lane_attachment"), "{grant}");
        arcen_transport::quic::accept_attachment(
            &self._keep.0,
            &serde_json::from_str(&grant).expect("grant"),
        )
        .expect("accepted");
        PeerLaneReader::new(&self._keep.0, LaneRole::Video)
    }
}

/// The next video-lane frame, within `wait`.
async fn next_frame(reader: &mut PeerLaneReader, wait: Duration) -> Option<Vec<u8>> {
    let deadline = Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, reader.next()).await.ok()?.ok()? {
            PeerLaneEvent::Frame(bytes) => return Some(bytes.to_vec()),
            PeerLaneEvent::Opened { .. } | PeerLaneEvent::Lost { .. } => {}
        }
    }
}

fn region_video(key: bool, number: u32, size: usize) -> Vec<u8> {
    use arcen_protocol::wire::{
        ChromaSubsampling, FrameType, VIDEO_KEYFRAME_FLAG, VideoCodec, VideoHeader,
        encode_video_header,
    };
    let mut frame = encode_video_header(VideoHeader {
        frame_type: FrameType::RegionVideoH265,
        codec: VideoCodec::H265,
        chroma: ChromaSubsampling::Yuv420,
        flags: if key { VIDEO_KEYFRAME_FLAG } else { 0 },
        timestamp_ms: number,
        monitor_id: 1,
        topology_generation: 1,
        stream_epoch: 1,
    });
    frame.extend((0..size).map(|index| (number as usize * 31 + index) as u8));
    frame
}

/// Every refusal on a share connection is the ADR 0033 one: no message, a
/// close after the same floor, whichever check failed first.
#[tokio::test]
async fn every_refusal_on_a_share_connection_is_silent_and_held_for_the_floor() {
    let live = session("share-refuse", true).await;
    let elsewhere: std::net::IpAddr = "203.0.113.9".parse().expect("address");
    let unknown = ShareId::from_bytes(&[7; 16]);
    let cases = [
        (
            "token",
            attach_text(&"ab".repeat(32), &live.share_id),
            source(),
        ),
        (
            "address",
            attach_text(&live.token, &live.share_id),
            elsewhere,
        ),
        ("not live", attach_text(&live.token, &unknown), source()),
        (
            "not a share_attach",
            r#"{"type":"status_query"}"#.to_owned(),
            source(),
        ),
    ];
    for (name, first, from) in cases {
        let mut connection =
            broker_connects(&live, &format!("refuse-{name}"), Some(first), from).await;
        let held = connection.served.await.expect("served");
        assert!(
            held >= Duration::from_millis(240),
            "{name}: closed after {held:?}"
        );
        let next = next_record(&mut connection.control, Duration::from_millis(500)).await;
        assert!(
            !matches!(
                next,
                Some(SessionRecord::Text(_) | SessionRecord::Binary(_))
            ),
            "{name}: the refusal said something: {next:?}"
        );
        let _ = std::fs::remove_dir_all(&connection.dir);
    }
    // Nothing a refused broker did touched the share.
    assert_eq!(live.peers.shares().registry().live_count(), 1);

    // One attachment at a time: a second valid connection is refused like
    // any other while the first holds the share, and may attach when the
    // first has gone.
    let mut first = broker_connects(
        &live,
        "refuse-first",
        Some(attach_text(&live.token, &live.share_id)),
        source(),
    )
    .await;
    let _video = first.attached().await;
    let mut second = broker_connects(
        &live,
        "refuse-second",
        Some(attach_text(&live.token, &live.share_id)),
        source(),
    )
    .await;
    assert!(second.served.await.expect("served") >= Duration::from_millis(240));
    assert!(
        !matches!(
            next_record(&mut second.control, Duration::from_millis(500)).await,
            Some(SessionRecord::Text(_) | SessionRecord::Binary(_))
        ),
        "the second attachment was told something"
    );
    drop(first);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut third = broker_connects(
            &live,
            "refuse-third",
            Some(attach_text(&live.token, &live.share_id)),
            source(),
        )
        .await;
        if let Some(SessionRecord::Text(text)) =
            next_record(&mut third.control, Duration::from_secs(3)).await
            && text.contains("lane_attachment")
        {
            break;
        }
        assert!(Instant::now() < deadline, "the share never freed");
    }
    let _ = std::fs::remove_dir_all(&live.directory);
}

/// The share gets the display's records on the media lanes (the largest of
/// them too), a broker may only ask for a key frame or detach, and anything
/// else closes it.
#[tokio::test]
async fn an_attached_share_is_fed_read_only_and_ends_for_what_a_broker_may_not_send() {
    let mut live = session("share-attach", true).await;
    let mut broker = broker_connects(
        &live,
        "attach-broker",
        Some(attach_text(&live.token, &live.share_id)),
        source(),
    )
    .await;
    let mut video = broker.attached().await;

    // The relay asks the agent for a key frame for the new share, the way
    // the operator's Deck asks, and tells it nothing of the share.
    let mut asked = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !asked && Instant::now() < deadline {
        if let Ok(Some(Ok(Message::Text(text)))) =
            tokio::time::timeout(Duration::from_millis(500), live.rig.agent.next()).await
        {
            assert!(
                !text.contains("share_start") && !text.contains("via_broker"),
                "the agent was told {text}"
            );
            asked |= is_text_type(
                &SessionRecord::Text(text),
                arcen_protocol::messages::REQUEST_FULL_FRAME,
            );
        }
    }
    assert!(asked, "no key frame was asked of the agent for the share");

    // A key frame well past the old control-lane frame limit (1 MiB), then a
    // delta.
    let key = region_video(true, 1, 3 * 1024 * 1024);
    let delta = region_video(false, 2, 4_096);
    for frame in [&key, &delta] {
        live.rig
            .agent
            .send(Message::Binary(frame.clone()))
            .await
            .expect("video");
    }
    let got = vec![
        next_frame(&mut video, Duration::from_secs(10))
            .await
            .expect("the key frame"),
        next_frame(&mut video, Duration::from_secs(10))
            .await
            .expect("the delta"),
    ];
    assert_eq!(got, vec![key, delta], "byte for byte what the operator got");

    // The Deck gets a `share_stats` row for the share on its control lane.
    let row = loop {
        let Some(SessionRecord::Text(text)) =
            next_record(&mut live.rig.deck_control, Duration::from_secs(5)).await
        else {
            panic!("no share_stats row");
        };
        if let Some(row) = arcen_protocol::share::ShareStatsMsg::read(&text) {
            break row;
        }
    };
    assert_eq!(row.share_id.as_ref(), Some(&live.share_id));

    // Asking for a key frame is allowed; any other record ends the
    // connection, input included, and the share stays live to attach again.
    send_text(
        &broker.control,
        r#"{"type":"share_keyframe_request"}"#.to_owned(),
    )
    .await;
    send_text(
        &broker.control,
        r#"{"type":"mouse_move","x":1.0,"y":1.0}"#.to_owned(),
    )
    .await;
    assert!(broker.served.await.expect("served") < Duration::from_secs(10));
    assert_eq!(live.peers.shares().registry().live_count(), 1);

    // A detach ends the share, and the Deck is told.
    let deadline = Instant::now() + Duration::from_secs(10);
    let again = loop {
        let mut again = broker_connects(
            &live,
            "attach-again",
            Some(attach_text(&live.token, &live.share_id)),
            source(),
        )
        .await;
        if let Some(SessionRecord::Text(text)) =
            next_record(&mut again.control, Duration::from_secs(3)).await
            && text.contains("lane_attachment")
        {
            break again;
        }
        assert!(Instant::now() < deadline, "the share never freed");
    };
    send_text(&again.control, r#"{"type":"share_detach"}"#.to_owned()).await;
    let told = deck_share_ended(&mut live.rig.deck_control, &live.share_id).await;
    assert_eq!(told.reason, ShareEndReason::BrokerDetached);
    assert_eq!(told.share_id, live.share_id);
    assert_eq!(live.peers.shares().registry().live_count(), 0);
    let _ = std::fs::remove_dir_all(&live.directory);
}

/// The Deck's own Stop sharing, a Deck that leaves and an agent that goes
/// away each end the share on the wire, and an attached share connection
/// closes with it.
#[tokio::test]
async fn the_decks_stop_and_the_end_of_the_session_close_the_share_connection() {
    // Stop sharing.
    let mut live = session("share-stop", true).await;
    let mut broker = broker_connects(
        &live,
        "stop-broker",
        Some(attach_text(&live.token, &live.share_id)),
        source(),
    )
    .await;
    let _video = broker.attached().await;
    send_text(
        &live.rig.deck_control,
        ShareStopMsg::new(live.share_id.clone()).to_text(),
    )
    .await;
    let told = deck_share_ended(&mut live.rig.deck_control, &live.share_id).await;
    assert_eq!(told.reason, ShareEndReason::Stopped);
    broker.served.await.expect("the share connection closed");
    assert_eq!(live.peers.shares().registry().live_count(), 0);

    // The agent goes away: the session ends.
    let live = session("share-agent-gone", true).await;
    let mut broker = broker_connects(
        &live,
        "agent-gone-broker",
        Some(attach_text(&live.token, &live.share_id)),
        source(),
    )
    .await;
    let _video = broker.attached().await;
    let mut live = live;
    drop(live.rig.agent);
    // The Deck is told, while its control lane is still open.
    let told = deck_share_ended(&mut live.rig.deck_control, &live.share_id).await;
    assert_eq!(told.reason, ShareEndReason::SessionEnded);
    broker.served.await.expect("the share connection closed");
    assert_eq!(live.peers.shares().registry().live_count(), 0);
    let _ = std::fs::remove_dir_all(&live.directory);

    // The Deck leaves.
    let live = session("share-deck-gone", true).await;
    let mut broker = broker_connects(
        &live,
        "deck-gone-broker",
        Some(attach_text(&live.token, &live.share_id)),
        source(),
    )
    .await;
    let _video = broker.attached().await;
    live.rig.deck.connection().close(0u32.into(), b"left");
    broker.served.await.expect("the share connection closed");
    wait_for("the share to end", || {
        live.peers.shares().registry().live_count() == 0
    })
    .await;
    let _ = std::fs::remove_dir_all(&live.directory);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Share {
    None,
    Live,
    Stalled,
}

/// What the operator's Deck receives for the same frames from the agent,
/// with no share, a live one or a broker that never reads. Returns the
/// frames, the slowest frame and what a live share got.
async fn operator_receives(mode: Share, size: usize) -> (Vec<Vec<u8>>, Duration, Vec<Vec<u8>>) {
    let mut live = session(
        &format!("share-operator-{mode:?}-{size}"),
        mode != Share::None,
    )
    .await;
    let mut broker = if mode == Share::None {
        None
    } else {
        Some(
            broker_connects(
                &live,
                &format!("operator-{mode:?}-{size}"),
                Some(attach_text(&live.token, &live.share_id)),
                source(),
            )
            .await,
        )
    };
    let shared: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let mut reader = None;
    if let Some(broker) = broker.as_mut() {
        let mut video = broker.attached().await;
        if mode == Share::Live {
            let shared = Arc::clone(&shared);
            reader = Some(tokio::spawn(async move {
                while let Some(bytes) = next_frame(&mut video, Duration::from_secs(20)).await {
                    shared.lock().expect("shared").push(bytes);
                }
            }));
        } else {
            // A stalled broker never reads its lanes: the reader is held,
            // unread.
            std::mem::forget(video);
        }
    }
    let mut video_lane = PeerLaneReader::new(&live.rig.deck, LaneRole::Video);
    let frames: Vec<Vec<u8>> = (0..60)
        .map(|number| region_video(number % 15 == 0, number, size))
        .collect();
    let mut received = Vec::new();
    let mut slowest = Duration::ZERO;
    for frame in &frames {
        let sent = Instant::now();
        live.rig
            .agent
            .send(Message::Binary(frame.clone()))
            .await
            .expect("video");
        received.push(
            next_frame(&mut video_lane, Duration::from_secs(10))
                .await
                .expect("the operator's frame in time"),
        );
        slowest = slowest.max(sent.elapsed());
    }
    let share_got = if mode == Share::Live {
        wait_for("the share's frames", || {
            shared.lock().expect("shared").len() >= frames.len()
        })
        .await;
        shared.lock().expect("shared").clone()
    } else {
        Vec::new()
    };
    if let Some(reader) = reader {
        reader.abort();
    }
    let _ = std::fs::remove_dir_all(&live.directory);
    assert_eq!(received, frames, "{mode:?}: the operator's frames");
    (received, slowest, share_got)
}

/// The operator's stream is bit-identical, and never waits, with no share,
/// a live share and a share whose broker stopped reading. The lossless
/// comparison stays under the share's queue so a lagging reader cannot
/// overflow it; saturation is the stalled run's own case.
#[tokio::test]
async fn the_operators_stream_is_bit_identical_with_no_share_a_live_one_and_a_stalled_one() {
    const SMALL: usize = 100 * 1024;
    const LARGE: usize = 200 * 1024;
    let (none, _, _) = operator_receives(Share::None, SMALL).await;
    let (live, _, share) = operator_receives(Share::Live, SMALL).await;
    assert_eq!(live, none);
    // What a live share gets is what the operator got, a second time.
    assert_eq!(share, none);

    let (_, slowest_none, _) = operator_receives(Share::None, LARGE).await;
    let (stalled, slowest_stalled, _) = operator_receives(Share::Stalled, LARGE).await;
    assert_eq!(stalled.len(), 60);
    assert!(
        slowest_stalled < slowest_none + Duration::from_secs(2),
        "operator frame took {slowest_stalled:?} with a stalled share, {slowest_none:?} without"
    );
}

/// The first record of a share connection, whatever kind, is refused like
/// any other: no message, held for the floor.
#[tokio::test]
async fn a_first_record_that_is_not_text_is_refused_through_the_same_floor() {
    let live = session("share-first-kinds", true).await;
    for (name, first) in [
        ("binary", SessionRecord::Binary(vec![1, 2, 3])),
        ("ping", SessionRecord::Ping(vec![1])),
        ("garbage text", SessionRecord::Text("not json".to_owned())),
    ] {
        let mut connection =
            connect_broker(&live, &format!("first-{name}"), Some(first), source(), None).await;
        let held = connection.served.await.expect("served");
        assert!(
            held >= Duration::from_millis(240),
            "{name}: closed after {held:?}"
        );
        assert!(
            !matches!(
                next_record(&mut connection.control, Duration::from_millis(500)).await,
                Some(SessionRecord::Text(_) | SessionRecord::Binary(_))
            ),
            "{name}: the refusal said something"
        );
        let _ = std::fs::remove_dir_all(&connection.dir);
    }
    let _ = std::fs::remove_dir_all(&live.directory);
}

/// A Deck and its first share occupy two places of one source; the second
/// display's share still attaches, because an attached share gives its place
/// back (M1).
#[tokio::test]
async fn a_second_display_attaches_while_the_deck_and_the_first_share_are_live() {
    let mut live = session("share-two-displays", true).await;
    send_text(&live.rig.deck_control, ShareStartMsg::new(2).to_text()).await;
    let second_id = loop {
        let Some(SessionRecord::Text(text)) =
            next_record(&mut live.rig.deck_control, Duration::from_secs(5)).await
        else {
            panic!("no share_started for the second display");
        };
        if let Some(started) = ShareStartedMsg::read(&text) {
            break started.share_id;
        }
    };
    // As `serve_decks` admits: two places for one source, one held by the
    // Deck for its whole relay.
    let relays = Arc::new(arcen_session::session_admission::PreauthAdmission::new(
        4,
        arcen_session::session_admission::PREAUTH_PER_SOURCE,
    ));
    let _deck_place = relays.try_enter(source()).expect("the Deck's place");
    let mut first = connect_broker(
        &live,
        "two-first",
        Some(SessionRecord::Text(attach_text(
            &live.token,
            &live.share_id,
        ))),
        source(),
        Some(&relays),
    )
    .await;
    let _first_video = first.attached().await;
    let mut second = connect_broker(
        &live,
        "two-second",
        Some(SessionRecord::Text(attach_text(&live.token, &second_id))),
        source(),
        Some(&relays),
    )
    .await;
    let _second_video = second.attached().await;
    // Both shares are live and only the Deck's place is held.
    assert_eq!(live.peers.shares().registry().live_count(), 2);
    assert!(relays.try_enter(source()).is_ok());
    let _ = std::fs::remove_dir_all(&live.directory);
}

/// The agent's own lock observation ends the share while the Deck stays
/// connected, never reaches the Deck, and after the unlock a fresh share
/// starts (M2).
#[tokio::test]
async fn the_agents_lock_report_ends_the_share_and_a_fresh_one_follows_the_unlock() {
    let mut live = session("share-lock", true).await;
    let mut broker = broker_connects(
        &live,
        "lock-broker",
        Some(attach_text(&live.token, &live.share_id)),
        source(),
    )
    .await;
    let _video = broker.attached().await;
    live.rig
        .agent
        .send(Message::Text(native(true, 1, false)))
        .await
        .expect("lock report");
    let told = deck_share_ended(&mut live.rig.deck_control, &live.share_id).await;
    assert_eq!(told.reason, ShareEndReason::Locked);
    broker.served.await.expect("the share connection closed");

    // Locked: a start is refused, in words.
    send_text(&live.rig.deck_control, ShareStartMsg::new(1).to_text()).await;
    let refused = loop {
        let text = next_text(&mut live.rig.deck_control, Duration::from_secs(5))
            .await
            .expect("an answer");
        if !text.contains("share_stats") {
            break text;
        }
    };
    assert!(
        arcen_protocol::share::ShareRefusedMsg::read(&refused).is_some(),
        "{refused}"
    );
    live.rig
        .agent
        .send(Message::Text(native(false, 1, false)))
        .await
        .expect("unlock report");
    // The report is the service's alone: wait for it to be applied, then a
    // fresh share starts.
    let deadline = Instant::now() + Duration::from_secs(5);
    let fresh = loop {
        send_text(&live.rig.deck_control, ShareStartMsg::new(1).to_text()).await;
        let answer = loop {
            let text = next_text(&mut live.rig.deck_control, Duration::from_secs(5))
                .await
                .expect("an answer");
            if !text.contains("share_stats") {
                break text;
            }
        };
        if let Some(started) = ShareStartedMsg::read(&answer) {
            break started;
        }
        assert!(Instant::now() < deadline, "no fresh share after the unlock");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_ne!(fresh.share_id, live.share_id);
    let _ = std::fs::remove_dir_all(&live.directory);
}

/// A policy the administrator blocks ends the live share and withdraws the
/// offer, read off the relay by the snapshot refresher (and a source that
/// fails keeps the last good policy).
#[tokio::test]
async fn blocking_the_policy_ends_a_live_share_without_a_restart() {
    let blocked = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let read = Arc::clone(&blocked);
    // 0: allowed, 1: the source cannot be read, 2: blocked.
    let source: crate::share::PolicySource =
        Arc::new(
            move || match read.load(std::sync::atomic::Ordering::Acquire) {
                0 => Some(arcen_session::pier_config::SharingPolicy::Allowed),
                2 => Some(arcen_session::pier_config::SharingPolicy::Blocked),
                _ => None,
            },
        );
    let mut live = session_with("share-blocked", true, Some(source)).await;
    blocked.store(1, std::sync::atomic::Ordering::Release);
    tokio::time::sleep(crate::share::SNAPSHOT_EVERY * 2).await;
    assert_eq!(
        live.peers.shares().registry().live_count(),
        1,
        "unreadable keeps allowed"
    );
    blocked.store(2, std::sync::atomic::Ordering::Release);
    let told = deck_share_ended(&mut live.rig.deck_control, &live.share_id).await;
    assert_eq!(told.reason, ShareEndReason::Blocked);
    assert_eq!(live.peers.shares().registry().live_count(), 0);
    let _ = std::fs::remove_dir_all(&live.directory);
}

/// A share is offered only for a signed-in user's desktop: the login window's
/// agent (no account) is offered nothing, a user's agent is offered one.
#[tokio::test]
async fn only_a_signed_in_users_agent_is_offered_a_share() {
    for (name, agent_uid) in [
        ("share-login-window", None),
        ("share-user-agent", Some(UID)),
    ] {
        let live = session_opts(
            name,
            SessionOpts {
                share: false,
                policy: None,
                report_lock: true,
                console: None,
                agent_uid,
            },
        )
        .await;
        assert_eq!(live.peers.shares().registry().live_count(), 0);
        let _ = std::fs::remove_dir_all(&live.directory);
    }
}

/// No share starts before the agent has said its screen's state; once it
/// has, one does.
#[tokio::test]
async fn no_share_starts_before_the_agent_reports_its_lock_state() {
    let mut live = session_opts(
        "share-lock-unknown",
        SessionOpts {
            share: false,
            policy: None,
            report_lock: false,
            console: None,
            agent_uid: Some(UID),
        },
    )
    .await;
    send_text(&live.rig.deck_control, ShareStartMsg::new(1).to_text()).await;
    let answer = loop {
        let text = next_text(&mut live.rig.deck_control, Duration::from_secs(5))
            .await
            .expect("an answer");
        if !text.contains("share_stats") {
            break text;
        }
    };
    assert!(
        arcen_protocol::share::ShareRefusedMsg::read(&answer).is_some(),
        "{answer}"
    );
    live.rig
        .agent
        .send(Message::Text(native(false, 0, true)))
        .await
        .expect("the first report");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        send_text(&live.rig.deck_control, ShareStartMsg::new(1).to_text()).await;
        let answer = loop {
            let text = next_text(&mut live.rig.deck_control, Duration::from_secs(5))
                .await
                .expect("an answer");
            if !text.contains("share_stats") {
                break text;
            }
        };
        if ShareStartedMsg::read(&answer).is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "no share after the first report");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = std::fs::remove_dir_all(&live.directory);
}

/// A lock that was undone between two reports still ends the share: the
/// report latches it.
#[tokio::test]
async fn a_lock_undone_between_two_reports_still_ends_the_share() {
    let mut live = session("share-lock-latched", true).await;
    live.rig
        .agent
        .send(Message::Text(native(false, 1, false)))
        .await
        .expect("latched report");
    let told = deck_share_ended(&mut live.rig.deck_control, &live.share_id).await;
    assert_eq!(told.reason, ShareEndReason::Locked);
    let _ = std::fs::remove_dir_all(&live.directory);
}

/// The account's sign-out ends the share with `signed_out` while the agent
/// is still running and connected.
#[tokio::test]
async fn a_native_sign_out_ends_the_share_while_the_agent_keeps_running() {
    let out = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let read = Arc::clone(&out);
    let probe: crate::share::ConsoleProbe = Arc::new(move |_| {
        if read.load(std::sync::atomic::Ordering::Acquire) {
            crate::share::ConsoleState::SignedOut
        } else {
            crate::share::ConsoleState::Open
        }
    });
    let mut live = session_opts(
        "share-sign-out",
        SessionOpts {
            share: true,
            policy: None,
            report_lock: true,
            console: Some(probe),
            agent_uid: Some(UID),
        },
    )
    .await;
    let mut broker = broker_connects(
        &live,
        "sign-out-broker",
        Some(attach_text(&live.token, &live.share_id)),
        source(),
    )
    .await;
    let _video = broker.attached().await;
    out.store(true, std::sync::atomic::Ordering::Release);
    let told = deck_share_ended(&mut live.rig.deck_control, &live.share_id).await;
    assert_eq!(told.reason, ShareEndReason::SignedOut);
    broker.served.await.expect("the share connection closed");
    // The agent was never closed: its socket still takes writes, and its
    // next (unlocked, not signed out) report cannot undo the sign-out.
    for _ in 0..2 {
        live.rig
            .agent
            .send(Message::Text(native(false, 1, false)))
            .await
            .expect("the agent is still connected");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    send_text(&live.rig.deck_control, ShareStartMsg::new(1).to_text()).await;
    let answer = loop {
        let text = next_text(&mut live.rig.deck_control, Duration::from_secs(5))
            .await
            .expect("an answer");
        if !text.contains("share_stats") && ShareAvailableMsg::read(&text).is_none() {
            break text;
        }
    };
    assert!(
        arcen_protocol::share::ShareRefusedMsg::read(&answer).is_some(),
        "a share started on a signed-out login: {answer}"
    );
    assert_eq!(live.peers.shares().registry().live_count(), 0);
    let _ = std::fs::remove_dir_all(&live.directory);
}

/// The agent's ordered Close reaches the Deck after the share's end, not
/// before it (EOF is the other test).
#[tokio::test]
async fn an_ordered_close_from_the_agent_follows_the_share_ended_text() {
    let mut live = session("share-ordered-close", true).await;
    let mut broker = broker_connects(
        &live,
        "ordered-close-broker",
        Some(attach_text(&live.token, &live.share_id)),
        source(),
    )
    .await;
    let _video = broker.attached().await;
    live.rig.agent.close(None).await.expect("an ordered close");
    let told = deck_share_ended(&mut live.rig.deck_control, &live.share_id).await;
    assert_eq!(told.reason, ShareEndReason::SessionEnded);
    // Only then the Close itself.
    let next = loop {
        match next_record(&mut live.rig.deck_control, Duration::from_secs(5)).await {
            Some(SessionRecord::Text(text)) if text.contains("share_stats") => {}
            other => break other,
        }
    };
    assert!(
        matches!(next, Some(SessionRecord::Close(_)) | None),
        "{next:?}"
    );
    broker.served.await.expect("the share connection closed");
    let _ = std::fs::remove_dir_all(&live.directory);
}

/// Cancelling a relay with a live share ends its shares (the owner's drop) and
/// takes its sign-out watcher with it, whether or not it was sharing.
#[tokio::test]
async fn cancelling_a_relay_releases_its_shares_and_its_watchers() {
    for share in [true, false] {
        let live = session(&format!("share-cancel-{share}"), share).await;
        let mut broker = if share {
            let mut broker = broker_connects(
                &live,
                "cancel-broker",
                Some(attach_text(&live.token, &live.share_id)),
                source(),
            )
            .await;
            let _video = broker.attached().await;
            Some((broker, _video))
        } else {
            None
        };
        live.rig.relay.abort();
        wait_for("the relay's shares to end", || {
            live.peers.shares().registry().live_count() == 0
        })
        .await;
        if let Some((broker, _)) = broker.take() {
            broker.served.await.expect("the share connection closed");
        }
        let _ = std::fs::remove_dir_all(&live.directory);
    }
}

/// The sign-out watcher holds its session weakly and ends when the session is
/// gone or the relay's receiver is.
#[tokio::test]
async fn the_sign_out_watcher_ends_with_its_session_and_with_its_relay() {
    let live = session("share-watcher-life", false).await;
    let probe: crate::share::ConsoleProbe = Arc::new(|_| crate::share::ConsoleState::Open);
    // The session closing ends it.
    let owner = live
        .peers
        .shares()
        .open_session(99, &live.rig.deck, source());
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(crate::share::watch_sign_out(
        Arc::downgrade(&owner.handle()),
        Arc::clone(&probe),
        UID,
        tx,
    ));
    drop(owner);
    tokio::time::timeout(crate::share::SIGN_OUT_EVERY * 3, task)
        .await
        .expect("the watcher ends when its session is gone")
        .expect("no panic");
    drop(rx);
    // The relay's receiver going away ends it with the session still open.
    let owner = live
        .peers
        .shares()
        .open_session(100, &live.rig.deck, source());
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(crate::share::watch_sign_out(
        Arc::downgrade(&owner.handle()),
        probe,
        UID,
        tx,
    ));
    drop(rx);
    tokio::time::timeout(crate::share::SIGN_OUT_EVERY * 3, task)
        .await
        .expect("the watcher ends when its relay is gone")
        .expect("no panic");
    drop(owner);
    let _ = std::fs::remove_dir_all(&live.directory);
}

/// The agent is asked for a key frame per display: Stop of one display leaves
/// the other's need standing, and once no share is attached nothing is asked.
#[tokio::test]
async fn a_stopped_display_asks_the_agent_for_nothing() {
    async fn asked_within(live: &mut Live, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            if let Ok(Some(Ok(Message::Text(text)))) =
                tokio::time::timeout(Duration::from_millis(200), live.rig.agent.next()).await
                && is_text_type(
                    &SessionRecord::Text(text),
                    arcen_protocol::messages::REQUEST_FULL_FRAME,
                )
            {
                return true;
            }
        }
        false
    }
    let mut live = session("share-per-display", true).await;
    send_text(&live.rig.deck_control, ShareStartMsg::new(2).to_text()).await;
    let second_id = loop {
        let Some(SessionRecord::Text(text)) =
            next_record(&mut live.rig.deck_control, Duration::from_secs(5)).await
        else {
            panic!("no share_started for the second display");
        };
        if let Some(started) = ShareStartedMsg::read(&text) {
            break started.share_id;
        }
    };
    let mut first = broker_connects(
        &live,
        "per-display-first",
        Some(attach_text(&live.token, &live.share_id)),
        source(),
    )
    .await;
    let _first_video = first.attached().await;
    let mut second = broker_connects(
        &live,
        "per-display-second",
        Some(attach_text(&live.token, &second_id)),
        source(),
    )
    .await;
    let _second_video = second.attached().await;
    assert!(asked_within(&mut live, Duration::from_secs(5)).await);
    // Display 1 stops; display 2 still needs a key frame, so it is still asked.
    send_text(
        &live.rig.deck_control,
        ShareStopMsg::new(live.share_id.clone()).to_text(),
    )
    .await;
    first
        .served
        .await
        .expect("the first share connection closed");
    assert!(asked_within(&mut live, Duration::from_secs(5)).await);
    // Display 2 stops too: nothing is asked any more.
    send_text(
        &live.rig.deck_control,
        ShareStopMsg::new(second_id).to_text(),
    )
    .await;
    second
        .served
        .await
        .expect("the second share connection closed");
    // Anything already on its way is drained, then silence.
    let _ = asked_within(&mut live, Duration::from_millis(600)).await;
    assert!(!asked_within(&mut live, Duration::from_secs(3)).await);
    let _ = std::fs::remove_dir_all(&live.directory);
}
