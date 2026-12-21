// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
use std::sync::mpsc;

use arcen_protocol::cursor::{
    CursorAppearance, CursorImageId, CursorImageRef, CursorUpdate, decode_cursor_update,
    encode_cursor_update,
};
use arcen_protocol::share::{
    ShareAvailableMsg, ShareEndedMsg, ShareKeyframeRequestMsg, ShareStartMsg, ShareStartedMsg,
    ShareStatsMsg, ShareStopMsg,
};
use arcen_protocol::wire::{
    ChromaSubsampling, VIDEO_KEYFRAME_FLAG, VideoCodec, VideoHeader, encode_video_header,
};

use super::*;

const SOURCE: &str = "198.51.100.7";
const PNG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn paired() -> PairedBrokerRef {
    PairedBrokerRef {
        fingerprint: "ab".repeat(32),
        source: SOURCE.parse().unwrap(),
    }
}

fn offered() -> ShareSnapshot {
    ShareSnapshot {
        paired: Some(paired()),
        policy: SharingPolicy::Allowed,
    }
}

fn blocked() -> ShareSnapshot {
    ShareSnapshot {
        paired: Some(paired()),
        policy: SharingPolicy::Blocked,
    }
}

fn open(snapshot: ShareSnapshot) -> (ShareHub, Arc<ShareSnapshotCell>, Arc<ShareSession>) {
    let cell = ShareSnapshotCell::new();
    cell.store(snapshot);
    let hub = ShareHub::new(Arc::clone(&cell));
    let session = hub.open_inner(7, None, SOURCE.parse().unwrap());
    session.note_via_fingerprint(Some("ab".repeat(32)));
    session.set_served_monitors(&[1, 2]);
    (hub, cell, session)
}

/// Everything the session would send the Deck, if the sink took all of it.
fn texts(session: &ShareSession) -> Vec<String> {
    let mut out = Vec::new();
    session.deliver(|text| {
        out.push(text.to_owned());
        true
    });
    out
}

fn video(key: bool, monitor: u16, tag: u8) -> Vec<u8> {
    let mut bytes = encode_video_header(VideoHeader {
        frame_type: FrameType::RegionVideoH265,
        codec: VideoCodec::H265,
        chroma: ChromaSubsampling::Yuv420,
        flags: if key { VIDEO_KEYFRAME_FLAG } else { 0 },
        timestamp_ms: 1,
        monitor_id: monitor,
        topology_generation: 1,
        stream_epoch: 1,
    });
    bytes.extend_from_slice(&[0, 0, 0, 1, tag]);
    bytes
}

fn start(session: &ShareSession, monitor: u16) -> ShareId {
    assert!(session.on_deck_text(&ShareStartMsg::new(monitor).to_text()));
    texts(session)
        .iter()
        .find_map(|text| ShareStartedMsg::read(text))
        .expect("share_started")
        .share_id
}

fn start_without_delivery(session: &ShareSession, monitor: u16) -> ShareId {
    assert!(session.on_deck_text(&ShareStartMsg::new(monitor).to_text()));
    locked(&session.state)
        .shares
        .iter()
        .find(|(_, share)| share.monitor == monitor)
        .map(|(id, _)| id.clone())
        .unwrap()
}

fn tap(session: &ShareSession) -> SessionTap {
    SessionTap(Arc::clone(&session.tap))
}

fn attach(session: &ShareSession, share_id: &ShareId) -> arcen_media::share_fanout::ShareReceiver {
    let (_, _, fanout) = session.live_share(share_id).unwrap();
    session.tap.attached.fetch_add(1, Ordering::AcqRel);
    fanout.add_share_since(share_id, session.tap.seq.load(Ordering::Acquire), || {})
}

fn cursor(id: u32, inline: bool, sequence: u64) -> Vec<u8> {
    encode_cursor_update(&CursorUpdate {
        sequence,
        output: 0,
        generation: 1,
        fallback: arcen_protocol::messages::CursorShapeKind::Default,
        appearance: CursorAppearance::Image(CursorImageRef {
            id: CursorImageId::new(id).unwrap(),
            width: 8,
            height: 8,
            hotspot_x: 1,
            hotspot_y: 1,
            inline_png: inline.then(|| PNG.to_vec()),
        }),
    })
    .unwrap()
}

fn on_cursor_lane(tap: &SessionTap, payload: Vec<u8>) {
    tap.enqueued(
        LaneRole::InputCursor,
        &Bytes::from(SessionRecord::Binary(payload).encode()),
    );
}

#[test]
fn the_first_delivery_never_says_hidden_but_a_withdrawal_does() {
    let cell = ShareSnapshotCell::new();
    let hub = ShareHub::new(Arc::clone(&cell));
    let session = hub.open_inner(1, None, SOURCE.parse().unwrap());
    assert!(texts(&session).is_empty());
    assert!(texts(&session).is_empty());
    session.note_via_fingerprint(Some("ab".repeat(32)));
    cell.store(offered());
    let sent = texts(&session);
    assert!(ShareAvailableMsg::read(&sent[0]).is_some_and(|message| message.available));
    cell.store(ShareSnapshot::default());
    let withdrawn = ShareAvailableMsg::read(&texts(&session)[0]).unwrap();
    assert!(!withdrawn.available && withdrawn.reason.is_none());
}

#[test]
fn a_block_is_shown_with_its_reason_and_ends_the_shares() {
    let (_hub, cell, session) = open(offered());
    let share_id = start(&session, 2);
    cell.store(blocked());
    let sent = texts(&session);
    let shown = sent
        .iter()
        .filter_map(|text| ShareAvailableMsg::read(text))
        .next_back()
        .unwrap();
    assert!(!shown.available && shown.reason.is_some());
    let ended = sent
        .iter()
        .find_map(|text| ShareEndedMsg::read(text))
        .unwrap();
    assert_eq!(
        (ended.share_id, ended.reason),
        (share_id, ShareEndReason::Blocked)
    );
    assert_eq!(session.live_shares(), 0);
}

#[test]
fn a_start_is_answered_a_refusal_is_in_words_and_foreign_texts_are_left_alone() {
    let (_hub, _cell, session) = open(offered());
    assert!(session.on_deck_text(&ShareStartMsg::new(9).to_text()));
    assert!(
        texts(&session)
            .iter()
            .any(|text| text.contains("share_refused"))
    );
    assert!(!session.on_deck_text(r#"{"type":"key_event"}"#));
    let _first = start(&session, 1);
    assert!(session.on_deck_text(&ShareStartMsg::new(1).to_text()));
    assert!(
        texts(&session)
            .iter()
            .any(|text| text.contains("already being shared"))
    );
}

#[test]
fn stats_go_out_once_a_second_per_live_share_latest_only_and_zero_before_attach() {
    let (_hub, _cell, session) = open(offered());
    let first = start(&session, 1);
    let second = start(&session, 2);
    assert!(
        !texts(&session)
            .iter()
            .any(|text| text.contains("share_stats"))
    );
    std::thread::sleep(STATS_EVERY);
    let stats: Vec<ShareStatsMsg> = texts(&session)
        .iter()
        .filter_map(|text| ShareStatsMsg::read(text))
        .collect();
    assert_eq!(stats.len(), 2);
    for message in &stats {
        assert_eq!(message.sent_records, 0);
        assert!(
            message.share_id == Some(first.clone()) || message.share_id == Some(second.clone())
        );
    }
    assert!(
        texts(&session)
            .iter()
            .all(|text| !text.contains("share_stats"))
    );
}

#[test]
fn a_stopped_share_is_cancelled_persistently_and_a_retried_stop_is_answered() {
    let (_hub, _cell, session) = open(offered());
    let share_id = start(&session, 1);
    let (mut cancel, ..) = session.live_share(&share_id).unwrap();
    let stop = ShareStopMsg::new(share_id.clone()).to_text();
    assert!(session.on_deck_text(&stop));
    assert_eq!(*cancel.borrow_and_update(), Some(ShareEndReason::Stopped));
    assert!(session.live_share(&share_id).is_none());
    assert!(
        texts(&session)
            .iter()
            .any(|text| ShareEndedMsg::read(text).is_some())
    );
    // The Deck never saw the answer and asks again: the share is gone, and it
    // is told so, with the reason that was.
    assert!(session.on_deck_text(&stop));
    let again = texts(&session)
        .iter()
        .find_map(|text| ShareEndedMsg::read(text))
        .expect("an answer to the retry");
    assert_eq!(
        (again.share_id, again.reason),
        (share_id, ShareEndReason::Stopped)
    );
    // An id never heard of is answered too, not ignored.
    assert!(session.on_deck_text(&ShareStopMsg::new(ShareId::from_bytes(&[9; 16])).to_text()));
    assert!(!texts(&session).is_empty());
}

#[test]
fn every_native_end_reaches_the_deck_and_the_cancellation() {
    for reason in [
        ShareEndReason::SignedOut,
        ShareEndReason::Locked,
        ShareEndReason::Disconnected,
    ] {
        let (_hub, _cell, session) = open(offered());
        let share_id = start(&session, 1);
        let (cancel, ..) = session.live_share(&share_id).unwrap();
        session.end(reason);
        assert_eq!(*cancel.borrow(), Some(reason));
        let ended = texts(&session)
            .iter()
            .find_map(|text| ShareEndedMsg::read(text))
            .unwrap();
        assert_eq!(ended.reason, reason);
    }
    let (hub, _cell, session) = open(offered());
    let one = start(&session, 1);
    let two = start(&session, 2);
    session.set_served_monitors(&[1]);
    assert!(hub.registry().is_live(&one) && !hub.registry().is_live(&two));
    session.close();
    assert_eq!(hub.registry().live_count(), 0);
    assert!(
        texts(&session)
            .iter()
            .any(|text| text.contains("session_ended"))
    );
}

#[test]
fn the_native_report_sets_the_initial_state_and_a_lock_is_never_missed() {
    let (hub, _cell, session) = open(offered());
    session.require_native_state();
    // Nothing starts before the first native state.
    assert!(session.on_deck_text(&ShareStartMsg::new(1).to_text()));
    assert!(
        texts(&session)
            .iter()
            .any(|text| text.contains("share_refused"))
    );
    // An initial unlocked state admits starts and ends nothing.
    session.apply_native_state(&NativeStateReport::new(false, false, true, 0));
    let share_id = start(&session, 1);
    // A lock that was over by the time of the next sample still ends the share.
    session.apply_native_state(&NativeStateReport::new(false, false, false, 1));
    assert!(!hub.registry().is_live(&share_id));
    assert!(texts(&session).iter().any(|text| text.contains("locked")));
    // Locked: no start until the unlock.
    session.apply_native_state(&NativeStateReport::new(true, false, false, 2));
    assert!(session.on_deck_text(&ShareStartMsg::new(1).to_text()));
    assert!(
        texts(&session)
            .iter()
            .any(|text| text.contains("share_refused"))
    );
    session.apply_native_state(&NativeStateReport::new(false, false, false, 2));
    let again = start(&session, 1);
    // A sign-out ends it as such.
    session.apply_native_state(&NativeStateReport::new(false, true, false, 2));
    assert!(!hub.registry().is_live(&again));
    assert!(
        texts(&session)
            .iter()
            .any(|text| text.contains("signed_out"))
    );
}

#[test]
fn the_tap_hands_what_the_operator_lanes_accepted_to_the_monitors_share() {
    let (_hub, _cell, session) = open(offered());
    let share_id = start(&session, 2);
    let receiver = attach(&session, &share_id);
    let tap = tap(&session);
    let key = Bytes::from(video(true, 2, 1));
    let other = Bytes::from(video(true, 1, 2));
    let delta = Bytes::from(video(false, 2, 3));
    for record in [&other, &key, &delta] {
        tap.enqueued(LaneRole::Video, record);
    }
    tap.enqueued(LaneRole::Control, &Bytes::from_static(b"{}"));
    tap.enqueued(LaneRole::BulkAux, &key);
    let first = receiver.next_blocking(Duration::from_secs(2)).unwrap();
    assert_eq!(&*first.bytes, &key[..]);
    assert!(first.key_frame);
    // Handed over by handle: the share holds the lane's own buffer.
    assert!(first.bytes.downcast_ref::<Bytes>().is_some());
    assert_eq!(
        &*receiver
            .next_blocking(Duration::from_secs(2))
            .unwrap()
            .bytes,
        &delta[..]
    );
    assert!(receiver.next_blocking(Duration::from_millis(100)).is_none());
}

#[test]
fn the_tap_does_nothing_with_no_share_and_looks_before_it_allocates() {
    let (_hub, _cell, session) = open(offered());
    let tap = tap(&session);
    for tag in 0..100 {
        tap.enqueued(LaneRole::Video, &Bytes::from(video(true, 1, tag)));
        tap.enqueued(LaneRole::AudioOutput, &Bytes::from(vec![0x10; 64]));
        on_cursor_lane(&tap, vec![0x51; 36]);
    }
    assert_eq!(session.tap.inflight.load(Ordering::Acquire), 0);
    assert_eq!(session.tap.lost_seq.load(Ordering::Acquire), 0);
}

#[test]
fn a_cursor_reference_is_resolved_to_a_self_contained_image_before_a_share_sees_it() {
    let (_hub, _cell, session) = open(offered());
    let tap = tap(&session);
    // A (inline), B (inline), then A again as a bare reference: the operator
    // holds A already.
    on_cursor_lane(&tap, cursor(1, true, 1));
    on_cursor_lane(&tap, cursor(2, true, 2));
    on_cursor_lane(&tap, cursor(1, false, 3));
    std::thread::sleep(Duration::from_millis(200));
    let share_id = start(&session, 1);
    let receiver = attach(&session, &share_id);
    let first = receiver
        .next_blocking(Duration::from_secs(2))
        .expect("the sticky image");
    assert_eq!(first.kind, ShareRecordKind::CursorImage);
    let CursorAppearance::Image(image) = decode_cursor_update(&first.bytes).unwrap().appearance
    else {
        panic!("an image");
    };
    assert_eq!(image.id.get(), 1);
    assert!(
        image.inline_png.is_some(),
        "the sticky image is inline, never a reference"
    );
    // A reference to an image never seen inline is not offered at all.
    on_cursor_lane(&tap, cursor(9, false, 4));
    std::thread::sleep(Duration::from_millis(200));
    let kinds: Vec<_> = std::iter::from_fn(|| receiver.try_next())
        .map(|record| record.kind)
        .collect();
    assert!(
        kinds
            .iter()
            .all(|kind| *kind == ShareRecordKind::CursorImage),
        "{kinds:?}"
    );
}

#[test]
fn a_full_handoff_is_an_explicit_loss_that_never_stops_the_operators_path() {
    let (_hub, _cell, session) = open(offered());
    let share_id = start(&session, 1);
    let receiver = attach(&session, &share_id);
    let tap = tap(&session);
    tap.enqueued(LaneRole::Video, &Bytes::from(video(true, 1, 0)));
    assert!(receiver.next_blocking(Duration::from_secs(2)).is_some());
    // Hold the distributor's map: it stops routing.
    let pinned = locked(&session.distributor.fanouts);
    let started = Instant::now();
    #[allow(clippy::cast_possible_truncation)]
    for tag in 0..(HANDOFF_RECORDS as u32 * 3) {
        tap.enqueued(
            LaneRole::Video,
            &Bytes::from(video(tag % 30 == 0, 1, tag as u8)),
        );
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(session.tap.lost_seq.load(Ordering::Acquire) > 0);
    drop(pinned);
    // The distributor catches up, resets every share and the share recovers at
    // the next key frame.
    for _ in 0..400 {
        if receiver.stats().dropped_to_key_frame >= 1
            && session.tap.inflight.load(Ordering::Acquire) == 0
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(receiver.stats().dropped_to_key_frame >= 1);
    let mut closing = video(true, 1, 0);
    closing.extend_from_slice(&[0xEE; 4]);
    // A key frame that met a busy receiver is lost, as designed: the encoder
    // makes another. Offer one until the share has it.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last = None;
    while Instant::now() < deadline && last.is_none() {
        tap.enqueued(LaneRole::Video, &Bytes::from(closing.clone()));
        while let Some(record) = receiver.next_blocking(Duration::from_millis(200)) {
            if record.key_frame && record.bytes.ends_with(&[0xEE; 4]) {
                last = Some(record);
            }
        }
    }
    assert!(last.is_some(), "the share never recovered at a key frame");
}

#[test]
fn a_share_with_only_delta_video_recovers_with_no_audio_image_or_periodic_idr() {
    let (_hub, _cell, session) = open(offered());
    let share_id = start(&session, 1);
    let receiver = attach(&session, &share_id);
    let tap = tap(&session);
    let fanout = session.distributor.fanout_for(1);
    let now = Instant::now();
    assert!(fanout.key_frame_due(false, now));
    tap.enqueued(LaneRole::Video, &Bytes::from(video(true, 1, 0)));
    assert!(receiver.next_blocking(Duration::from_secs(2)).is_some());
    // Overflow with delta video only.
    for tag in 1..=1200u32 {
        tap.enqueued(LaneRole::Video, &Bytes::from(video(false, 1, tag as u8)));
    }
    // Wait until the distributor has worked through the flood.
    let mut settled = 0;
    let mut previous = u64::MAX;
    for _ in 0..800 {
        let dropped = receiver.stats().dropped_records;
        settled = if dropped == previous { settled + 1 } else { 0 };
        previous = dropped;
        if settled >= 6 && dropped > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(receiver.stats().skipping);
    while receiver.try_next().is_some() {}
    // The driver's writer is idle and healthy: it says so with nothing to send,
    // and the share then asks the encoder for a key frame.
    receiver.writer_ready();
    assert!(fanout.key_frame_due(false, now + Duration::from_secs(3)));
}

#[test]
fn the_snapshot_changing_during_a_start_is_applied_before_the_share_stands() {
    let (hub, cell, session) = open(offered());
    let (reached_tx, reached_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    *locked(&hub.inner.start_hook) = Some(Arc::new(move |phase| {
        if phase == StartPhase::AfterSnapshotRead {
            reached_tx.send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
        }
    }));
    let starter = {
        let session = Arc::clone(&session);
        std::thread::spawn(move || session.on_deck_text(&ShareStartMsg::new(1).to_text()))
    };
    reached_rx.recv().unwrap();
    // The start read the old snapshot; now the administrator blocks sharing and
    // a timer reconciles while the registry is still empty.
    cell.store(blocked());
    hub.reconcile();
    release_tx.send(()).unwrap();
    starter.join().unwrap();
    *locked(&hub.inner.start_hook) = None;
    assert_eq!(
        hub.registry().live_count(),
        0,
        "no share outlives a block it raced"
    );
    assert_eq!(session.live_shares(), 0);
    assert!(texts(&session).iter().any(|text| text.contains("blocked")));
}

#[test]
fn a_native_end_or_a_served_set_change_during_a_start_leaves_registry_and_rows_agree() {
    for racer in 0..2 {
        let (hub, _cell, session) = open(offered());
        let (reached_tx, reached_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        *locked(&hub.inner.start_hook) = Some(Arc::new(move |phase| {
            if phase == StartPhase::AfterRegistry {
                reached_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
            }
        }));
        let starter = {
            let session = Arc::clone(&session);
            std::thread::spawn(move || session.on_deck_text(&ShareStartMsg::new(1).to_text()))
        };
        reached_rx.recv().unwrap();
        // The share is in the registry and not yet published.
        let other = {
            let session = Arc::clone(&session);
            std::thread::spawn(move || {
                if racer == 0 {
                    session.end(ShareEndReason::Locked);
                } else {
                    session.set_served_monitors(&[2]);
                }
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        release_tx.send(()).unwrap();
        starter.join().unwrap();
        other.join().unwrap();
        *locked(&hub.inner.start_hook) = None;
        assert_eq!(hub.registry().live_count(), 0, "racer {racer}");
        assert_eq!(session.live_shares(), 0, "racer {racer}");
        assert!(locked(&session.state).shares.is_empty(), "racer {racer}");
    }
}

#[test]
fn a_start_racing_close_never_leaves_a_share_behind() {
    for round in 0..200 {
        let (hub, _cell, session) = open(offered());
        let starter = {
            let session = Arc::clone(&session);
            std::thread::spawn(move || {
                for _ in 0..3 {
                    let _ = session.on_deck_text(&ShareStartMsg::new(1).to_text());
                    let _ = session.on_deck_text(&ShareStartMsg::new(2).to_text());
                }
            })
        };
        if round % 2 == 0 {
            std::thread::yield_now();
        }
        session.close();
        starter.join().unwrap();
        assert_eq!(hub.registry().live_count(), 0, "round {round}");
        assert_eq!(session.live_shares(), 0, "round {round}");
        assert!(session.on_deck_text(&ShareStartMsg::new(1).to_text()));
        assert_eq!(hub.registry().live_count(), 0);
    }
}

#[test]
fn a_refused_text_stays_queued_and_the_availability_is_announced_until_accepted() {
    let (_hub, _cell, session) = open(offered());
    let share_id = start_without_delivery(&session, 1);
    // A sender that is full: nothing is accepted, nothing is lost.
    let refused = session.deliver(|_| false);
    assert_eq!(
        refused,
        Delivery {
            sent: 0,
            pending: true
        }
    );
    assert!(session.has_pending());
    // It recovers with no further state change: availability first, then the
    // lifecycle text, in order.
    let sent = texts(&session);
    assert!(ShareAvailableMsg::read(&sent[0]).is_some_and(|message| message.available));
    assert_eq!(ShareStartedMsg::read(&sent[1]).unwrap().share_id, share_id);
    assert!(!session.has_pending());
}

#[test]
fn an_overflowed_lifecycle_queue_reconciles_instead_of_losing_what_was_said() {
    let (_hub, _cell, session) = open(offered());
    let live = start_without_delivery(&session, 1);
    let gone = start_without_delivery(&session, 2);
    session.on_deck_text(&ShareStopMsg::new(gone.clone()).to_text());
    for _ in 0..(OUTBOX_LIMIT + 10) {
        session.on_deck_text(&ShareStartMsg::new(9).to_text());
    }
    assert!(session.has_pending());
    let sent = texts(&session);
    assert!(sent.len() < OUTBOX_LIMIT);
    assert!(
        sent.iter()
            .any(|text| ShareAvailableMsg::read(text).is_some())
    );
    assert!(
        sent.iter()
            .filter_map(|text| ShareStartedMsg::read(text))
            .any(|started| started.share_id == live)
    );
    assert!(
        sent.iter()
            .filter_map(|text| ShareEndedMsg::read(text))
            .any(|ended| ended.share_id == gone)
    );
}

#[tokio::test]
async fn cancelling_a_relay_closes_its_session_with_and_without_a_share() {
    let (hub, _cell, session) = open(offered());
    // Without a share.
    let owner = ShareSessionOwner { session };
    let relay = tokio::spawn(async move {
        let _owner = owner;
        std::future::pending::<()>().await;
    });
    tokio::task::yield_now().await;
    relay.abort();
    let _ = relay.await;
    assert!(hub.session(7).is_none(), "the hub forgot the session");

    // With a live share.
    let session = hub.open_inner(8, None, SOURCE.parse().unwrap());
    session.note_via_fingerprint(Some("ab".repeat(32)));
    session.set_served_monitors(&[1]);
    let share_id = start_without_delivery(&session, 1);
    let (cancel, ..) = session.live_share(&share_id).unwrap();
    let owner = ShareSessionOwner { session };
    let relay = tokio::spawn(async move {
        let _owner = owner;
        std::future::pending::<()>().await;
    });
    tokio::task::yield_now().await;
    relay.abort();
    let _ = relay.await;
    assert_eq!(*cancel.borrow(), Some(ShareEndReason::SessionEnded));
    assert_eq!(hub.registry().live_count(), 0);
    assert!(hub.session(8).is_none());
}

#[test]
fn only_the_two_documented_broker_messages_are_accepted_whatever_the_record_kind() {
    let keyframe = ShareKeyframeRequestMsg::default().to_text();
    let detach = arcen_protocol::share::ShareDetachMsg::default().to_text();
    assert_eq!(
        broker_record_of(&SessionRecord::Text(keyframe.clone())),
        Some(ShareBrokerRecord::KeyframeRequest)
    );
    assert_eq!(
        broker_record_of(&SessionRecord::Text(detach.clone())),
        Some(ShareBrokerRecord::Detach)
    );
    for other in [
        SessionRecord::Text(r#"{"type":"mouse_move"}"#.to_owned()),
        SessionRecord::Text("not json".to_owned()),
        SessionRecord::Binary(keyframe.clone().into_bytes()),
        SessionRecord::Binary(detach.into_bytes()),
        SessionRecord::Ping(Vec::new()),
        SessionRecord::Ping(keyframe.into_bytes()),
        SessionRecord::Pong(Vec::new()),
        SessionRecord::Close(None),
        SessionRecord::Close(Some(arcen_protocol::lanes::SessionClose {
            code: 1000,
            reason: "bye".to_owned(),
        })),
    ] {
        assert_eq!(broker_record_of(&other), None, "{other:?}");
    }
}

#[test]
fn events_follow_the_transitions_in_order_and_never_carry_an_id_or_a_token() {
    let (_hub, _cell, session) = open(offered());
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    session
        .hub
        .set_event_sink(move |event| locked(&sink).push(event.clone()));
    assert!(session.on_deck_text(&ShareStartMsg::new(9).to_text()));
    let share_id = start_without_delivery(&session, 1);
    // Never attached: its end is still an event.
    session.end(ShareEndReason::Locked);
    let events = locked(&events).clone();
    assert_eq!(events.len(), 3, "{events:?}");
    assert!(matches!(
        events[0],
        ShareEvent::StartRefused {
            reason: "monitor_not_served"
        }
    ));
    assert!(matches!(&events[1], ShareEvent::Started { monitor: 1, .. }));
    assert!(matches!(
        &events[2],
        ShareEvent::Ended {
            reason: ShareEndReason::Locked,
            attached: false,
            ..
        }
    ));
    let shown = format!("{events:?}");
    assert!(!shown.contains(share_id.as_str()), "{shown}");
    assert!(shown.contains(&share_id.log_token()));
}

#[test]
fn a_refresher_keeps_the_last_good_snapshot_when_a_read_fails() {
    let cell = ShareSnapshotCell::new();
    let reads = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&reads);
    let refresher = cell.spawn_refresher(Duration::from_millis(20), move || {
        match counter.fetch_add(1, Ordering::SeqCst) {
            0 => Some(blocked()),
            _ => None,
        }
    });
    for _ in 0..200 {
        if reads.load(Ordering::SeqCst) >= 3 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(reads.load(Ordering::SeqCst) >= 3);
    assert_eq!(cell.load().policy, SharingPolicy::Blocked);
    assert!(cell.load().paired.is_some());
    drop(refresher);
}

#[test]
fn nothing_but_a_cursor_image_is_kept_while_no_share_is_attached() {
    let (_hub, _cell, session) = open(offered());
    let _id = start(&session, 1);
    let tap = tap(&session);
    tap.enqueued(LaneRole::Video, &Bytes::from(video(true, 1, 0)));
    assert_eq!(session.tap.seq.load(Ordering::Acquire), 0);
    on_cursor_lane(&tap, cursor(1, true, 1));
    assert_eq!(session.tap.seq.load(Ordering::Acquire), 1);
}

#[test]
fn a_share_attached_later_never_sees_a_key_frame_from_before_it() {
    let (_hub, _cell, session) = open(offered());
    let first = start(&session, 1);
    let early = attach(&session, &first);
    let tap = tap(&session);
    tap.enqueued(LaneRole::Video, &Bytes::from(video(true, 1, 7)));
    assert!(early.next_blocking(Duration::from_secs(2)).is_some());
    let (_, _, fanout) = session.live_share(&first).unwrap();
    let second = ShareId::parse("0123456789abcdef0123456789abcdef").unwrap();
    let late = fanout.add_share_since(&second, session.tap.seq.load(Ordering::Acquire), || {});
    assert!(late.next_blocking(Duration::from_millis(200)).is_none());
}

#[test]
fn a_loss_is_applied_before_the_first_record_after_it() {
    let (_hub, _cell, session) = open(offered());
    let share_id = start(&session, 1);
    let receiver = attach(&session, &share_id);
    let tap = tap(&session);
    tap.enqueued(LaneRole::Video, &Bytes::from(video(true, 1, 1)));
    assert!(receiver.next_blocking(Duration::from_secs(2)).is_some());
    // Record 2 is lost; record 3 is a delta that must not be shown as if
    // nothing was missing.
    session.tap.lost_seq.fetch_max(
        session.tap.seq.fetch_add(1, Ordering::AcqRel) + 1,
        Ordering::AcqRel,
    );
    tap.enqueued(LaneRole::Video, &Bytes::from(video(false, 1, 3)));
    std::thread::sleep(Duration::from_millis(300));
    assert!(receiver.next_blocking(Duration::from_millis(100)).is_none());
    assert!(receiver.stats().dropped_to_key_frame >= 1);
}

#[tokio::test]
async fn a_scoped_task_is_aborted_when_its_owner_is_dropped() {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = ScopedTask::spawn(async move {
        let _keep = tx;
        std::future::pending::<()>().await;
    });
    drop(task);
    assert!(rx.await.is_err(), "the task and what it owned are gone");
}

#[test]
fn a_reconciliation_goes_before_what_was_queued_and_replays_say_so() {
    let (_hub, _cell, session) = open(offered());
    let share_id = start(&session, 1);
    for _ in 0..=OUTBOX_LIMIT {
        session.push("{\"type\":\"noise\"}".to_owned());
    }
    session.push("{\"type\":\"newer\"}".to_owned());
    let mut seen = Vec::new();
    session.deliver(|text| {
        seen.push(text.to_owned());
        true
    });
    let started = seen
        .iter()
        .position(|text| text.contains("share_started"))
        .expect("replayed start");
    assert!(
        seen[started].contains("\"replay\":true"),
        "{}",
        seen[started]
    );
    assert!(seen[started].contains(share_id.as_str()));
    let newer = seen.iter().position(|text| text.contains("newer")).unwrap();
    assert!(started < newer);
}

#[test]
fn a_refusal_a_pier_decides_goes_through_the_event_sink() {
    let (hub, _cell, _session) = open(offered());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    hub.set_event_sink(move |event| locked(&sink).push(format!("{event:?}")));
    hub.emit_refusal(ShareRefusalEvent::Attach(ShareAttachRefusal::Token));
    hub.emit_refusal(ShareRefusalEvent::Start(ShareRefusal::Unavailable));
    let seen = locked(&seen);
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen[0].contains("AttachRefused") && seen[1].contains("StartRefused"));
}

#[test]
fn a_delta_after_any_unrecovered_gap_is_never_delivered() {
    let (_hub, _cell, session) = open(offered());
    let share_id = start(&session, 1);
    let receiver = attach(&session, &share_id);
    let tap = tap(&session);
    tap.enqueued(LaneRole::Video, &Bytes::from(video(true, 1, 1)));
    assert!(receiver.next_blocking(Duration::from_secs(2)).is_some());
    // One record is lost, and a later one too (its number is above the delta
    // that follows): the delta still came after a gap.
    session.tap.lane_seq[0].fetch_add(1, Ordering::AcqRel);
    session.tap.lost_seq.store(
        session.tap.seq.load(Ordering::Acquire) + 10,
        Ordering::Release,
    );
    tap.enqueued(LaneRole::Video, &Bytes::from(video(false, 1, 3)));
    std::thread::sleep(Duration::from_millis(300));
    assert!(receiver.next_blocking(Duration::from_millis(100)).is_none());
    assert!(receiver.stats().skipping);
}

#[test]
fn an_image_in_the_handoff_at_attach_follows_the_sticky_one_it_was_seeded_with() {
    let (_hub, _cell, session) = open(offered());
    let tap = tap(&session);
    on_cursor_lane(&tap, cursor(1, true, 1));
    std::thread::sleep(Duration::from_millis(200));
    // The distributor is stuck inside image B while the share attaches.
    let pinned = locked(&session.distributor.cursor_cache);
    on_cursor_lane(&tap, cursor(2, true, 2));
    std::thread::sleep(Duration::from_millis(200));
    let share_id = start(&session, 1);
    let receiver = attach(&session, &share_id);
    drop(pinned);
    let ids: Vec<u32> = (0..2)
        .map(|_| {
            let record = receiver.next_blocking(Duration::from_secs(2)).unwrap();
            let CursorAppearance::Image(image) =
                decode_cursor_update(&record.bytes).unwrap().appearance
            else {
                panic!("an image");
            };
            image.id.get()
        })
        .collect();
    assert_eq!(ids, [1, 2]);
}

#[test]
fn a_refusal_names_the_display_of_the_request_it_answers() {
    let (_hub, _cell, session) = open(blocked());
    assert!(session.on_deck_text(&ShareStartMsg::new(2).to_text()));
    let refused = texts(&session)
        .iter()
        .find_map(|text| arcen_protocol::share::ShareRefusedMsg::read(text))
        .expect("share_refused");
    assert_eq!(refused.session_monitor_id, Some(2));
}

#[test]
fn a_lost_audio_record_does_not_reset_the_pictures() {
    let (_hub, _cell, session) = open(offered());
    let share_id = start(&session, 1);
    let receiver = attach(&session, &share_id);
    let tap = tap(&session);
    tap.enqueued(LaneRole::Video, &Bytes::from(video(true, 1, 1)));
    assert!(receiver.next_blocking(Duration::from_secs(2)).is_some());
    // An audio record is lost on the handoff, and another gap follows it.
    let seq = session.tap.seq.fetch_add(2, Ordering::AcqRel) + 2;
    session.tap.note_loss(AUDIO_LANE, seq);
    session.tap.lane_seq[AUDIO_LANE].fetch_add(1, Ordering::AcqRel);
    tap.enqueued(LaneRole::AudioOutput, &Bytes::from(vec![0x10; 64]));
    std::thread::sleep(Duration::from_millis(300));
    tap.enqueued(LaneRole::Video, &Bytes::from(video(false, 1, 2)));
    let kinds: Vec<_> = std::iter::from_fn(|| receiver.next_blocking(Duration::from_millis(300)))
        .map(|record| record.kind)
        .collect();
    assert!(kinds.contains(&ShareRecordKind::Video), "{kinds:?}");
    assert!(!receiver.stats().skipping);
    assert_eq!(receiver.stats().dropped_to_key_frame, 0);
}

#[test]
fn a_receiver_that_holds_the_image_gets_the_operators_reference_unchanged() {
    let (_hub, _cell, session) = open(offered());
    let tap = tap(&session);
    let share_id = start(&session, 1);
    let holder = attach(&session, &share_id);
    on_cursor_lane(&tap, cursor(1, true, 1));
    let first = holder.next_blocking(Duration::from_secs(2)).unwrap();
    assert_eq!(&*first.bytes, &cursor(1, true, 1)[..]);
    // A later share, without the image, joins and gets it inline.
    // The operator moves on to image 2, which a later share is seeded with.
    on_cursor_lane(&tap, cursor(2, true, 2));
    assert!(holder.next_blocking(Duration::from_secs(2)).is_some());
    std::thread::sleep(Duration::from_millis(200));
    let (_, _, fanout) = session.live_share(&share_id).unwrap();
    let other_id = ShareId::parse("fedcba9876543210fedcba9876543210").unwrap();
    session.tap.attached.fetch_add(1, Ordering::AcqRel);
    let newcomer =
        fanout.add_share_since(&other_id, session.tap.seq.load(Ordering::Acquire), || {});
    let seed = newcomer.next_blocking(Duration::from_secs(2)).unwrap();
    assert_eq!(&*seed.bytes, &cursor(2, true, 2)[..]);
    // A reference to 1: the holder gets the operator's bytes; the newcomer,
    // which holds only 2, gets 1 inline.
    let reference = cursor(1, false, 3);
    on_cursor_lane(&tap, reference.clone());
    let held = holder.next_blocking(Duration::from_secs(2)).unwrap();
    assert_eq!(&*held.bytes, &reference[..], "byte for byte");
    let lacking = newcomer.next_blocking(Duration::from_secs(2)).unwrap();
    let CursorAppearance::Image(image) = decode_cursor_update(&lacking.bytes).unwrap().appearance
    else {
        panic!("an image");
    };
    assert!(image.inline_png.is_some());
}

#[test]
fn an_inline_seed_counts_as_held_so_a_later_reference_keeps_its_bytes() {
    let (_hub, _cell, session) = open(offered());
    let tap = tap(&session);
    on_cursor_lane(&tap, cursor(1, true, 1));
    std::thread::sleep(Duration::from_millis(200));
    let share_id = start(&session, 1);
    let receiver = attach(&session, &share_id);
    let seed = receiver.next_blocking(Duration::from_secs(2)).unwrap();
    assert_eq!(&*seed.bytes, &cursor(1, true, 1)[..]);
    let reference = cursor(1, false, 2);
    on_cursor_lane(&tap, reference.clone());
    let next = receiver.next_blocking(Duration::from_secs(2)).unwrap();
    assert_eq!(&*next.bytes, &reference[..]);
}

fn ended_texts(session: &ShareSession) -> Vec<ShareEndedMsg> {
    texts(session)
        .iter()
        .filter_map(|text| ShareEndedMsg::read(text))
        .collect()
}

#[test]
fn begin_end_cancels_now_and_says_nothing_until_the_reason_is_known() {
    let (hub, _cell, session) = open(offered());
    let one = start(&session, 1);
    let two = start(&session, 2);
    let receiver = attach(&session, &one);
    let (mut cancel, ..) = session.live_share(&one).unwrap();
    assert_eq!(session.begin_end(), 2);
    assert!(cancel.borrow_and_update().is_some());
    assert!(!hub.registry().is_live(&one) && !hub.registry().is_live(&two));
    assert!(session.live_share(&one).is_none());
    assert_eq!(session.live_shares(), 0);
    tap(&session).enqueued(LaneRole::Video, &Bytes::from(video(true, 1, 1)));
    assert!(receiver.next_blocking(Duration::from_millis(100)).is_none());
    assert!(session.on_deck_text(&ShareStartMsg::new(1).to_text()));
    let said = texts(&session);
    assert!(said.iter().any(|text| text.contains("share_refused")));
    assert!(said.iter().all(|text| ShareEndedMsg::read(text).is_none()));
    // A Stop for a share whose end is owed is not answered early.
    assert!(session.on_deck_text(&ShareStopMsg::new(one.clone()).to_text()));
    assert!(ended_texts(&session).is_empty());
    // Again: harmless, still owed.
    assert_eq!(session.begin_end(), 2);
    // A broker detaching meanwhile (`ShareAttachment::detach`) finds nothing.
    let detached = hub.registry().end(&one, ShareEndReason::BrokerDetached);
    assert!(detached.is_none());
    session.handle_ended(detached.into_iter().collect());
    assert!(ended_texts(&session).is_empty());

    session.end(ShareEndReason::SignedOut);
    let mut ended: Vec<(ShareId, ShareEndReason)> = ended_texts(&session)
        .into_iter()
        .map(|msg| (msg.share_id, msg.reason))
        .collect();
    ended.sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
    let mut expected = vec![
        (one, ShareEndReason::SignedOut),
        (two, ShareEndReason::SignedOut),
    ];
    expected.sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
    assert_eq!(ended, expected);
    session.end(ShareEndReason::SignedOut);
    session.close();
    assert!(ended_texts(&session).is_empty());
}

#[test]
fn close_with_ends_owed_says_session_ended_exactly_once() {
    let (_hub, _cell, session) = open(offered());
    let share_id = start(&session, 1);
    assert_eq!(session.begin_end(), 1);
    session.close();
    session.close();
    let ended = ended_texts(&session);
    assert_eq!(ended.len(), 1);
    assert_eq!(
        (&ended[0].share_id, ended[0].reason),
        (&share_id, ShareEndReason::SessionEnded)
    );
    assert_eq!(session.begin_end(), 0);
}

#[test]
fn without_begin_end_a_detach_ends_the_share_as_broker_detached_and_starts_go_on() {
    let (hub, _cell, session) = open(offered());
    let share_id = start(&session, 1);
    session.handle_ended(
        hub.registry()
            .end(&share_id, ShareEndReason::BrokerDetached)
            .into_iter()
            .collect(),
    );
    let ended = ended_texts(&session);
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].reason, ShareEndReason::BrokerDetached);
    let again = start(&session, 1);
    session.end(ShareEndReason::SignedOut);
    session.close();
    let ended = ended_texts(&session);
    assert_eq!(ended.len(), 1);
    assert_eq!(
        (&ended[0].share_id, ended[0].reason),
        (&again, ShareEndReason::SignedOut)
    );
}
