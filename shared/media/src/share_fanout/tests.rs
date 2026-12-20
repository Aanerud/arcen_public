// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
use std::sync::atomic::AtomicU32;
use std::thread;

use super::*;

fn id() -> ShareId {
    ShareId::from_bytes(&[3; 16])
}

fn small() -> ShareQueueConfig {
    ShareQueueConfig::new(4, 1 << 20)
}

fn video(fanout: &ShareFanout, key: bool, tag: u8) {
    fanout.offer(ShareRecordKind::Video, key, &[tag; 8]);
}

fn drain(receiver: &ShareReceiver) -> Vec<(ShareRecordKind, bool, u8)> {
    std::iter::from_fn(|| receiver.try_next())
        .map(|record| (record.kind, record.key_frame, record.bytes[0]))
        .collect()
}

#[test]
fn a_new_share_joins_at_a_key_frame() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    video(&fanout, false, 1);
    video(&fanout, false, 2);
    assert!(drain(&receiver).is_empty());
    video(&fanout, true, 3);
    video(&fanout, false, 4);
    assert_eq!(
        drain(&receiver),
        vec![
            (ShareRecordKind::Video, true, 3),
            (ShareRecordKind::Video, false, 4)
        ]
    );
    assert!(!receiver.stats().skipping);
}

#[test]
fn a_share_that_falls_behind_drops_to_the_next_key_frame() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    video(&fanout, true, 1);
    for tag in 2..=4 {
        video(&fanout, false, tag);
    }
    assert_eq!(receiver.stats().queue_depth, 4);
    // The fifth does not fit: everything queued is dropped, the share skips.
    video(&fanout, false, 5);
    let stats = receiver.stats();
    assert!(stats.skipping);
    assert_eq!(stats.queue_depth, 0);
    assert_eq!(stats.dropped_to_key_frame, 1);
    assert_eq!(stats.dropped_records, 5);
    // Frames that depend on a dropped picture are not queued.
    video(&fanout, false, 6);
    fanout.offer(ShareRecordKind::Refinement, false, &[7; 8]);
    assert_eq!(receiver.stats().queue_depth, 0);
    // The next key frame resumes it, and a second fall counts again.
    video(&fanout, true, 8);
    video(&fanout, false, 9);
    assert_eq!(
        drain(&receiver),
        vec![
            (ShareRecordKind::Video, true, 8),
            (ShareRecordKind::Video, false, 9)
        ]
    );
    assert!(!receiver.stats().skipping);
}

#[test]
fn a_key_frame_that_overflows_the_queue_starts_the_share_afresh() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    video(&fanout, true, 1);
    for tag in 2..=4 {
        video(&fanout, false, tag);
    }
    video(&fanout, true, 5);
    assert_eq!(drain(&receiver), vec![(ShareRecordKind::Video, true, 5)]);
    let stats = receiver.stats();
    assert!(!stats.skipping);
    assert_eq!(stats.dropped_to_key_frame, 1);
    assert_eq!(stats.dropped_records, 4);
}

#[test]
fn a_record_larger_than_the_queue_is_dropped_not_queued() {
    let fanout = ShareFanout::new(ShareQueueConfig::new(8, 16));
    let receiver = fanout.add_share(&id());
    fanout.offer(ShareRecordKind::Video, true, &[1; 17]);
    let stats = receiver.stats();
    assert!(stats.skipping);
    assert_eq!(stats.queue_depth, 0);
    assert_eq!(stats.dropped_records, 1);
    // A queue limited by bytes holds at most that many.
    fanout.offer(ShareRecordKind::Video, true, &[1; 10]);
    fanout.offer(ShareRecordKind::Video, false, &[2; 10]);
    assert!(receiver.stats().skipping);
    assert_eq!(receiver.stats().queue_depth, 0);
    assert_eq!(receiver.stats().dropped_to_key_frame, 1);
}

#[test]
fn pointer_and_audio_do_not_wait_for_a_key_frame() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    fanout.offer(ShareRecordKind::Audio, false, &[1; 4]);
    fanout.offer(ShareRecordKind::Pointer, false, &[2; 4]);
    video(&fanout, true, 3);
    assert_eq!(
        drain(&receiver)
            .into_iter()
            .map(|(kind, ..)| kind)
            .collect::<Vec<_>>(),
        vec![
            ShareRecordKind::Audio,
            ShareRecordKind::Pointer,
            ShareRecordKind::Video
        ]
    );
}

#[test]
fn a_canvas_share_resumes_at_a_full_repaint() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    fanout.offer(ShareRecordKind::Canvas, false, &[1; 4]);
    assert_eq!(receiver.stats().queue_depth, 0);
    fanout.offer(ShareRecordKind::Canvas, true, &[2; 4]);
    fanout.offer(ShareRecordKind::Canvas, false, &[3; 4]);
    assert_eq!(receiver.stats().queue_depth, 2);
}

#[test]
fn every_share_gets_the_same_bytes_and_one_copy() {
    let fanout = ShareFanout::new(small());
    let (one, two) = (fanout.add_share(&id()), fanout.add_share(&id()));
    let source = vec![9u8; 64];
    fanout.offer(ShareRecordKind::Video, true, &source);
    let (first, second) = (one.try_next().unwrap(), two.try_next().unwrap());
    assert_eq!(&*first.bytes, source.as_slice());
    assert_eq!(&*second.bytes, source.as_slice());
    assert!(first.bytes.ptr_eq(&second.bytes));
}

#[test]
fn a_new_share_asks_for_one_key_frame_and_the_operators_own_satisfies_it() {
    let fanout = ShareFanout::new(small());
    let now = Instant::now();
    assert!(!fanout.key_frame_due(false, now));
    let receiver = fanout.add_share(&id());
    assert!(fanout.key_frame_due(false, now));
    // Not again within the interval, though the share still waits.
    assert!(!fanout.key_frame_due(false, now + Duration::from_millis(500)));
    assert!(fanout.key_frame_due(false, now + KEY_FRAME_INTERVAL));
    // The operator asks: that key frame is the share's, and is coalesced.
    let later = now + KEY_FRAME_INTERVAL * 2;
    assert!(fanout.key_frame_due(true, later));
    assert!(!fanout.key_frame_due(false, later + Duration::from_millis(1)));
    video(&fanout, true, 1);
    assert!(!fanout.key_frame_due(false, later + KEY_FRAME_INTERVAL * 5));
    assert!(!receiver.stats().skipping);
}

#[test]
fn the_operators_wish_is_never_swallowed() {
    let fanout = ShareFanout::new(small());
    let now = Instant::now();
    assert!(fanout.key_frame_due(true, now));
    let _receiver = fanout.add_share(&id());
    assert!(fanout.key_frame_due(true, now));
    assert!(!fanout.key_frame_due(false, now + Duration::from_millis(1)));
}

#[test]
fn a_brokers_requests_are_coalesced_and_paced_at_one_every_two_seconds() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    let start = Instant::now();
    assert!(fanout.key_frame_due(false, start));
    video(&fanout, true, 1);
    let mut forced = 0;
    for millis in (0..10_000).step_by(10) {
        receiver.request_keyframe();
        receiver.request_keyframe();
        let now = start + Duration::from_millis(millis);
        if fanout.key_frame_due(false, now) {
            forced += 1;
            video(&fanout, true, 2);
        }
    }
    // The first grant was at 0 ms; then at most one every 2 s.
    assert!(forced <= 5, "{forced}");
    assert!(forced >= 4, "{forced}");
}

#[test]
fn a_stalled_share_cannot_make_the_encoder_force_key_frames() {
    let fanout = ShareFanout::new(small());
    let _stalled = fanout.add_share(&id());
    let start = Instant::now();
    assert!(fanout.key_frame_due(false, start));
    for tag in 0..100 {
        video(&fanout, tag == 0, tag);
    }
    for seconds in 1..60 {
        assert!(!fanout.key_frame_due(false, start + Duration::from_secs(seconds)));
    }
}

#[test]
fn a_share_that_drains_after_falling_behind_asks_again() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    let start = Instant::now();
    assert!(fanout.key_frame_due(false, start));
    for tag in 0..10 {
        video(&fanout, tag == 0, tag);
    }
    assert!(receiver.stats().skipping);
    let later = start + KEY_FRAME_INTERVAL;
    // It has taken nothing since it fell behind: it asks for nothing.
    assert!(!fanout.key_frame_due(false, later));
    // Audio queues while the picture is skipped; taking it shows the share lives.
    fanout.offer(ShareRecordKind::Audio, false, &[1; 4]);
    assert!(receiver.try_next().is_some());
    assert!(fanout.key_frame_due(false, later));
}

#[test]
fn dropping_a_receiver_removes_the_share() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    assert_eq!(fanout.share_count(), 1);
    drop(receiver);
    assert_eq!(fanout.share_count(), 0);
    video(&fanout, true, 1);
    assert!(!fanout.key_frame_due(false, Instant::now()));
    let again = fanout.add_share(&id());
    assert_eq!(fanout.share_count(), 1);
    drop(again);
}

#[test]
fn the_wake_runs_when_a_record_is_queued_and_a_blocking_receiver_gets_it() {
    let fanout = Arc::new(ShareFanout::new(small()));
    let woken = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&woken);
    let receiver = fanout.add_share_with_wake(&id(), move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    let producer = {
        let fanout = Arc::clone(&fanout);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            video(&fanout, true, 7);
        })
    };
    let record = receiver
        .next_blocking(Duration::from_secs(5))
        .expect("the record arrives");
    assert_eq!(record.bytes[0], 7);
    producer.join().unwrap();
    assert_eq!(woken.load(Ordering::SeqCst), 1);
    assert!(receiver.next_blocking(Duration::from_millis(10)).is_none());
}

#[test]
fn the_stats_message_carries_the_queue_numbers() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    video(&fanout, true, 1);
    let taken = receiver.try_next().unwrap();
    receiver.note_sent(&taken);
    let stats = receiver.stats();
    let message = stats.message();
    assert_eq!(message.sent_records, 1);
    assert_eq!(message.sent_bytes, 8);
    assert_eq!(message.queue_depth, 0);
    assert!(!message.skipping);
}

// The operator's output, pinned. A deterministic encoder stands in for a
// Pier's: it emits a key frame on the first frame, every `GOP` frames and
// whenever the fan-out and the operator's own wish force one. The records it
// sends the operator are what must not change.

const GOP: u32 = 30;
const FRAMES: u32 = 600;
const FRAME_TIME: Duration = Duration::from_millis(16);

fn encode(frame: u32, forced: bool) -> (bool, Vec<u8>) {
    let key = forced || frame % GOP == 0;
    let size = if key {
        4096
    } else {
        700 + (frame as usize % 5) * 37
    };
    let seed = frame.wrapping_mul(2_654_435_761);
    let bytes = (0..size)
        .map(|index| (seed.wrapping_add(index as u32).wrapping_mul(31) >> 8) as u8)
        .collect();
    (key, bytes)
}

#[derive(Debug, PartialEq, Eq)]
struct OperatorRecord {
    frame: u32,
    key: bool,
    bytes: Vec<u8>,
    audio: Vec<u8>,
}

/// What the operator's Deck receives over `FRAMES` frames, with `fanout` fed
/// the way a Pier feeds it. `between` runs each frame, after the records are
/// offered: a share's sender, or nothing.
fn run_operator(
    fanout: Option<&ShareFanout>,
    mut between: impl FnMut(u32, Instant),
) -> Vec<OperatorRecord> {
    let start = Instant::now();
    let mut sent = Vec::new();
    for frame in 0..FRAMES {
        let now = start + FRAME_TIME * frame;
        let forced = fanout.is_some_and(|fanout| fanout.key_frame_due(false, now));
        let (key, bytes) = encode(frame, forced);
        let audio = vec![frame as u8; 96];
        sent.push(OperatorRecord {
            frame,
            key,
            bytes: bytes.clone(),
            audio: audio.clone(),
        });
        if let Some(fanout) = fanout {
            fanout.offer(ShareRecordKind::Video, key, &bytes);
            fanout.offer(ShareRecordKind::Audio, false, &audio);
            fanout.offer(ShareRecordKind::Pointer, false, &[frame as u8; 20]);
        }
        between(frame, now);
    }
    sent
}

#[test]
fn the_operators_output_is_bit_identical_with_no_share_a_live_share_and_a_stalled_share() {
    let baseline = run_operator(None, |_, _| {});
    assert_eq!(baseline.len(), FRAMES as usize);

    // A share attached from the first frame, drained as it goes.
    let fanout = ShareFanout::default();
    let receiver = fanout.add_share(&id());
    let mut received = Vec::new();
    let live = run_operator(Some(&fanout), |_, _| {
        received.extend(std::iter::from_fn(|| receiver.try_next()));
    });
    assert_eq!(live, baseline);
    // And the share got the operator's video, byte for byte.
    let video_received: Vec<_> = received
        .iter()
        .filter(|record| record.kind == ShareRecordKind::Video)
        .collect();
    assert_eq!(video_received.len(), FRAMES as usize);
    for (record, operator) in video_received.iter().zip(&baseline) {
        assert_eq!(&*record.bytes, operator.bytes.as_slice());
        assert_eq!(record.key_frame, operator.key);
    }
    assert!(received[0].key_frame, "the share starts at a key frame");
    assert_eq!(receiver.stats().dropped_to_key_frame, 0);

    // A share that never reads a byte, with a small queue.
    let fanout = ShareFanout::new(ShareQueueConfig::new(16, 64 * 1024));
    let stalled = fanout.add_share(&id());
    let during = run_operator(Some(&fanout), |_, _| {});
    assert_eq!(during, baseline);
    let stats = stalled.stats();
    assert_eq!(stats.sent_records, 0);
    assert!(stats.queue_depth <= 16);
    assert!(stats.dropped_to_key_frame >= 1);
}

#[test]
fn a_share_that_stops_reading_midway_changes_nothing_the_operator_sees() {
    let baseline = run_operator(None, |_, _| {});
    let fanout = ShareFanout::new(ShareQueueConfig::new(16, 64 * 1024));
    let receiver = fanout.add_share(&id());
    let during = run_operator(Some(&fanout), |frame, _| {
        if frame < 100 {
            while receiver.try_next().is_some() {}
        }
    });
    assert_eq!(during, baseline);
    assert!(receiver.stats().dropped_to_key_frame >= 1);
}

#[test]
fn a_share_that_joins_midway_costs_the_operator_one_key_frame_and_no_more() {
    let baseline = run_operator(None, |_, _| {});
    let fanout = ShareFanout::default();
    let mut receiver = None;
    let mut received = Vec::new();
    let during = run_operator(Some(&fanout), |frame, _| {
        if frame == 100 {
            // 100 is not a key frame of the baseline (GOP 30).
            receiver = Some(fanout.add_share(&id()));
        }
        if let Some(receiver) = &receiver {
            received.extend(std::iter::from_fn(|| receiver.try_next()));
        }
    });
    let changed: Vec<u32> = during
        .iter()
        .zip(&baseline)
        .filter(|(left, right)| left != right)
        .map(|(left, _)| left.frame)
        .collect();
    // Frame 101 is the one forced key frame; later frames are the encoder's
    // own (a forced key frame here does not shift the simulated GOP).
    assert_eq!(changed, vec![101]);
    assert!(during[101].key);
    let first_video = received
        .iter()
        .find(|record| record.kind == ShareRecordKind::Video)
        .unwrap();
    assert!(first_video.key_frame);
    assert_eq!(&*first_video.bytes, during[101].bytes.as_slice());
}

#[test]
fn offering_never_waits_for_a_share_however_slow_or_stuck_it_is() {
    let fanout = Arc::new(ShareFanout::new(ShareQueueConfig::new(8, 1 << 16)));
    // One share parked in a blocking read, one that never reads at all.
    let parked = fanout.add_share(&id());
    let parked_reader = thread::spawn(move || {
        let waited = parked.next_blocking(Duration::from_millis(300));
        drop(waited);
        parked
    });
    let _stalled = fanout.add_share(&id());
    let started = Instant::now();
    for frame in 0..200_000u32 {
        fanout.offer(
            ShareRecordKind::Video,
            frame % 30 == 0,
            &frame.to_le_bytes(),
        );
    }
    // 200 000 offers against two stuck shares: a lock held across a wait
    // would take seconds. The bound is generous for a loaded machine.
    assert!(started.elapsed() < Duration::from_secs(5));
    let parked = parked_reader.join().unwrap();
    assert!(parked.stats().queue_depth <= 8);
}

#[test]
fn memory_is_bounded_by_the_queue_whatever_the_producer_sends() {
    let fanout = ShareFanout::new(ShareQueueConfig::new(64, 10_000));
    let receiver = fanout.add_share(&id());
    for frame in 0..5_000u32 {
        fanout.offer(ShareRecordKind::Video, frame % 7 == 0, &[1; 900]);
        fanout.offer(ShareRecordKind::Audio, false, &[2; 300]);
    }
    let held: usize = std::iter::from_fn(|| receiver.try_next())
        .map(|record| record.bytes.len())
        .sum();
    assert!(held <= 10_000, "{held}");
}

#[test]
fn a_joining_share_gets_the_latest_cursor_image_before_any_position() {
    let fanout = ShareFanout::new(small());
    // The image arrives before anyone shares, and a newer one replaces it.
    fanout.offer(ShareRecordKind::CursorImage, false, &[1; 6]);
    fanout.offer(ShareRecordKind::CursorImage, false, &[2; 6]);
    let receiver = fanout.add_share(&id());
    fanout.offer(ShareRecordKind::Pointer, false, &[9; 4]);
    video(&fanout, true, 3);
    let kinds: Vec<_> = drain(&receiver)
        .into_iter()
        .map(|(kind, _, first)| (kind, first))
        .collect();
    assert_eq!(
        kinds,
        vec![
            (ShareRecordKind::CursorImage, 2),
            (ShareRecordKind::Pointer, 9),
            (ShareRecordKind::Video, 3)
        ]
    );
}

#[test]
fn a_share_that_dropped_to_a_key_frame_gets_the_cursor_image_again() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    fanout.offer(ShareRecordKind::CursorImage, false, &[7; 6]);
    video(&fanout, true, 1);
    drop(drain(&receiver));
    for tag in 2..=6 {
        video(&fanout, false, tag);
    }
    assert!(receiver.stats().skipping);
    video(&fanout, true, 8);
    let kinds: Vec<_> = drain(&receiver)
        .into_iter()
        .map(|(kind, ..)| kind)
        .collect();
    assert_eq!(
        kinds,
        vec![ShareRecordKind::CursorImage, ShareRecordKind::Video]
    );
}

#[test]
fn with_no_cursor_image_nothing_is_seeded_and_no_share_means_no_copy_of_other_records() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    assert!(receiver.try_next().is_none());
}

#[test]
fn the_stats_for_the_deck_name_the_share() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    let share_id = ShareId::from_bytes(&[5; 16]);
    let message = receiver.stats().message_for(&share_id);
    assert_eq!(message.share_id, Some(share_id));
    assert!(receiver.stats().message().share_id.is_none());
    assert!(!message.to_text().is_empty());
}

#[test]
fn a_consumer_pinned_in_its_critical_section_never_stops_the_producer() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    video(&fanout, true, 1);
    drop(drain(&receiver));
    let pinned = receiver.pin();
    let started = Instant::now();
    // Far more than the queue holds, and cursor images, with the consumer's
    // lock held the whole time: the producer neither waits nor fails.
    for tag in 0..10_000u32 {
        fanout.offer(ShareRecordKind::Video, tag % 30 == 0, &tag.to_le_bytes());
        fanout.offer(ShareRecordKind::CursorImage, false, &[1; 8]);
        assert!(!fanout.key_frame_due(false, Instant::now()) || tag < 2);
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    drop(pinned);
    // The share missed records, so it resynchronises at the next key frame.
    video(&fanout, false, 7);
    assert!(receiver.stats().skipping);
    video(&fanout, true, 8);
    assert!(!receiver.stats().skipping);
    assert!(receiver.stats().dropped_to_key_frame >= 1);
}

#[test]
fn an_image_that_overflows_the_queue_is_kept_ahead_of_any_position() {
    let fanout = ShareFanout::new(ShareQueueConfig::new(1, 1 << 20));
    let receiver = fanout.add_share(&id());
    fanout.offer(ShareRecordKind::CursorImage, false, &[1; 4]);
    // The queue holds the first image; the second does not fit beside it.
    fanout.offer(ShareRecordKind::CursorImage, false, &[2; 4]);
    fanout.offer(ShareRecordKind::Pointer, false, &[9; 4]);
    let kinds: Vec<_> = drain(&receiver);
    assert_eq!(kinds[0], (ShareRecordKind::CursorImage, false, 2));
    assert!(kinds.len() <= 1, "{kinds:?}");
}

#[test]
fn a_key_frame_and_the_image_never_exceed_either_cap() {
    // One record: the key frame wins and the image is owed, so no position
    // is queued ahead of it.
    let fanout = ShareFanout::new(ShareQueueConfig::new(1, 1 << 20));
    let receiver = fanout.add_share(&id());
    fanout.offer(ShareRecordKind::CursorImage, false, &[7; 4]);
    drop(drain(&receiver));
    video(&fanout, true, 1);
    video(&fanout, false, 2);
    video(&fanout, true, 3);
    assert_eq!(receiver.stats().queue_depth, 1);
    fanout.offer(ShareRecordKind::Pointer, false, &[9; 4]);
    assert_eq!(receiver.stats().queue_depth, 1);
    // By bytes: the image beside the frame would exceed the budget.
    let fanout = ShareFanout::new(ShareQueueConfig::new(8, 20));
    let receiver = fanout.add_share(&id());
    fanout.offer(ShareRecordKind::CursorImage, false, &[7; 10]);
    drop(drain(&receiver));
    fanout.offer(ShareRecordKind::Video, true, &[1; 15]);
    fanout.offer(ShareRecordKind::Video, true, &[2; 15]);
    let queued: usize = drain(&receiver).len();
    assert_eq!(queued, 1);
}

#[test]
fn a_share_with_only_delta_video_and_no_image_recovers_once_its_writer_is_ready() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    let start = Instant::now();
    assert!(fanout.key_frame_due(false, start));
    video(&fanout, true, 0);
    drop(drain(&receiver));
    for tag in 1..=10 {
        video(&fanout, false, tag);
    }
    assert!(receiver.stats().skipping);
    assert_eq!(receiver.stats().queue_depth, 0);
    let later = start + KEY_FRAME_INTERVAL;
    assert!(!fanout.key_frame_due(false, later));
    // Nothing to pop, but the writer says it is taking records again.
    receiver.writer_ready();
    assert!(fanout.key_frame_due(false, later));
}

#[test]
fn pacing_belongs_to_the_live_share_not_to_a_receiver() {
    let fanout = ShareFanout::new(small());
    let start = Instant::now();
    let first = fanout.add_share(&id());
    assert!(fanout.key_frame_due(false, start));
    drop(first);
    // The broker reconnects inside the interval: no second forced key frame.
    let _second = fanout.add_share(&id());
    assert!(!fanout.key_frame_due(false, start + Duration::from_millis(500)));
    assert!(fanout.key_frame_due(false, start + KEY_FRAME_INTERVAL));
    // A share that ended is forgotten: its next join is not held back.
    fanout.forget_share(&id());
    let _third = fanout.add_share(&ShareId::from_bytes(&[4; 16]));
    assert!(fanout.key_frame_due(false, start + KEY_FRAME_INTERVAL + Duration::from_millis(1)));
}

#[test]
fn the_largest_legal_record_is_admitted_by_the_default_queue() {
    let fanout = ShareFanout::default();
    let receiver = fanout.add_share(&id());
    let key = vec![5u8; MAX_SHARE_RECORD_BYTES];
    fanout.offer(ShareRecordKind::Video, true, &key);
    fanout.offer(ShareRecordKind::Video, false, &[6; 1024]);
    let first = receiver.try_next().unwrap();
    assert_eq!(first.bytes.len(), MAX_SHARE_RECORD_BYTES);
    assert_eq!(receiver.try_next().unwrap().bytes.len(), 1024);
}

#[test]
fn a_reset_with_nothing_to_queue_wakes_the_writer_and_it_recovers_with_no_audio_image_or_idr() {
    let woken = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&woken);
    let fanout = ShareFanout::new(ShareQueueConfig::new(2, 1 << 20));
    let receiver = fanout.add_share_with_wake(&id(), move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    let start = Instant::now();
    assert!(fanout.key_frame_due(false, start));
    video(&fanout, true, 0);
    drop(drain(&receiver));
    let before = woken.load(Ordering::SeqCst);
    // Delta video only: the queue overflows and is cleared with nothing to
    // put in it.
    for tag in 1..=5 {
        video(&fanout, false, tag);
    }
    assert!(receiver.stats().skipping && receiver.stats().queue_depth == 0);
    assert!(
        woken.load(Ordering::SeqCst) > before,
        "the reset woke the writer"
    );
    // The writer, idle and healthy, says so: no record needed.
    receiver.writer_ready();
    assert!(fanout.key_frame_due(false, start + KEY_FRAME_INTERVAL));
}

#[test]
fn losing_records_before_the_fanout_resets_every_share_and_restores_the_image() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    fanout.offer(ShareRecordKind::CursorImage, false, &[7; 6]);
    video(&fanout, true, 1);
    drop(drain(&receiver));
    video(&fanout, false, 2);
    fanout.mark_lost();
    let stats = receiver.stats();
    assert!(stats.skipping && stats.dropped_to_key_frame >= 1);
    // The cursor image is back first, before any position.
    fanout.offer(ShareRecordKind::Pointer, false, &[9; 4]);
    let kinds: Vec<_> = drain(&receiver)
        .into_iter()
        .map(|(kind, ..)| kind)
        .collect();
    assert_eq!(
        kinds,
        vec![ShareRecordKind::CursorImage, ShareRecordKind::Pointer]
    );
}

#[test]
fn a_record_handed_over_by_handle_is_not_copied() {
    let fanout = ShareFanout::new(small());
    let (one, two) = (
        fanout.add_share(&id()),
        fanout.add_share(&ShareId::from_bytes(&[8; 16])),
    );
    let frame = ShareBytes::new(vec![5u8; 4096]);
    fanout.offer_shared(ShareRecordKind::Video, true, frame.clone());
    let (first, second) = (one.try_next().unwrap(), two.try_next().unwrap());
    assert!(first.bytes.ptr_eq(&frame) && second.bytes.ptr_eq(&frame));
    assert_eq!(
        first.bytes.downcast_ref::<Vec<u8>>().map(Vec::len),
        Some(4096)
    );
}

#[test]
fn a_reference_only_cursor_update_never_goes_ahead_of_the_self_contained_image() {
    // One record of room: after a reset the image is owed; a later reference
    // update is replaced by the image, not queued bare.
    let fanout = ShareFanout::new(ShareQueueConfig::new(1, 1 << 20));
    let receiver = fanout.add_share(&id());
    let image = ShareBytes::from_slice(&[1; 8]);
    fanout.set_sticky(Some(image.clone()));
    drop(drain(&receiver));
    video(&fanout, true, 1);
    video(&fanout, true, 2);
    drop(drain(&receiver));
    fanout.offer_shared(
        ShareRecordKind::CursorImage,
        false,
        ShareBytes::from_slice(&[2; 3]),
    );
    let first = receiver.try_next().expect("the image");
    assert_eq!(first.kind, ShareRecordKind::CursorImage);
    assert!(first.bytes.ptr_eq(&image));
}

#[test]
fn a_missed_final_record_wakes_the_writer_and_the_loss_is_applied_without_another_offer() {
    let woken = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&woken);
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share_with_wake(&id(), move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    fanout.offer(ShareRecordKind::CursorImage, false, &[7; 6]);
    let start = Instant::now();
    assert!(fanout.key_frame_due(false, start));
    video(&fanout, true, 1);
    drop(drain(&receiver));
    let before = woken.load(Ordering::SeqCst);
    // The consumer holds the share's lock when the last changed frame comes.
    let pinned = receiver.pin();
    video(&fanout, false, 2);
    drop(pinned);
    assert!(
        woken.load(Ordering::SeqCst) > before,
        "the miss woke the writer"
    );
    // No further frame ever comes. The writer settles the loss: the share
    // skips to a key frame, the cursor image is restored once, and the share
    // asks for the key frame.
    receiver.writer_ready();
    assert!(receiver.stats().skipping);
    assert!(fanout.key_frame_due(false, start + KEY_FRAME_INTERVAL));
    let kinds: Vec<_> = drain(&receiver)
        .into_iter()
        .map(|(kind, ..)| kind)
        .collect();
    assert_eq!(kinds, vec![ShareRecordKind::CursorImage]);
    receiver.writer_ready();
    assert!(drain(&receiver).is_empty(), "applied exactly once");
}

#[test]
fn a_share_takes_only_records_after_its_cutoff_so_a_stale_key_frame_never_seeds_it() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share_since(&id(), 5, || {});
    fanout.offer_sequenced(
        ShareRecordKind::Video,
        true,
        ShareBytes::from_slice(&[1; 8]),
        3,
    );
    fanout.offer_sequenced(
        ShareRecordKind::Video,
        true,
        ShareBytes::from_slice(&[2; 8]),
        5,
    );
    assert!(drain(&receiver).is_empty());
    assert!(receiver.stats().skipping);
    fanout.offer_sequenced(
        ShareRecordKind::Video,
        true,
        ShareBytes::from_slice(&[3; 8]),
        6,
    );
    assert_eq!(drain(&receiver), vec![(ShareRecordKind::Video, true, 3)]);
}

#[test]
fn only_a_record_the_lane_accepted_counts_as_sent() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    video(&fanout, true, 1);
    let record = receiver.try_next().unwrap();
    assert_eq!(
        receiver.stats().sent_records,
        0,
        "taken, but not yet written"
    );
    receiver.note_sent(&record);
    assert_eq!(
        (receiver.stats().sent_records, receiver.stats().sent_bytes),
        (1, 8)
    );
}

#[test]
fn a_ticket_that_is_not_committed_is_asked_again_and_a_committed_one_is_paced() {
    let fanout = ShareFanout::new(small());
    let _receiver = fanout.add_share(&id());
    let now = Instant::now();
    let ticket = fanout.key_frame_ticket(false, now);
    assert!(ticket.is_due());
    // The request was refused: nothing was paced, so it is due again at once.
    drop(ticket);
    let ticket = fanout.key_frame_ticket(false, now);
    assert!(ticket.is_due());
    fanout.commit_key_frame(ticket, now);
    assert!(
        !fanout
            .key_frame_ticket(false, now + Duration::from_millis(500))
            .is_due()
    );
    assert!(
        fanout
            .key_frame_ticket(false, now + KEY_FRAME_INTERVAL)
            .is_due()
    );
}

#[test]
fn the_relay_keeps_asking_for_tickets_while_the_producer_waits_on_a_pinned_slot() {
    let fanout = Arc::new(ShareFanout::new(small()));
    let receiver = fanout.add_share(&id());
    video(&fanout, true, 1);
    drop(drain(&receiver));
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    {
        let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
        *fanout.wait_hook.lock().unwrap() = Some(Arc::new(move || {
            entered.store(true, Ordering::Release);
            let started = Instant::now();
            while !release.load(Ordering::Acquire) && started.elapsed() < Duration::from_secs(5) {
                std::thread::yield_now();
            }
        }));
    }
    let pinned = receiver.pin();
    let producer = {
        let fanout = Arc::clone(&fanout);
        std::thread::spawn(move || video(&fanout, false, 2))
    };
    while !entered.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    // The producer is inside its wait. The relay's calls must not queue
    // behind it.
    let started = Instant::now();
    for _ in 0..100 {
        let ticket = fanout.key_frame_ticket(false, Instant::now());
        fanout.commit_key_frame(ticket, Instant::now());
    }
    let relay_took = started.elapsed();
    release.store(true, Ordering::Release);
    producer.join().unwrap();
    drop(pinned);
    assert!(relay_took < Duration::from_secs(1), "{relay_took:?}");
}

fn cursor_bytes(sequence: u64, inline: bool) -> ShareBytes {
    use arcen_protocol::cursor::{
        CursorAppearance, CursorImageId, CursorImageRef, CursorUpdate, encode_cursor_update,
    };
    ShareBytes::from_slice(
        &encode_cursor_update(&CursorUpdate {
            sequence,
            output: 0,
            generation: 1,
            fallback: arcen_protocol::messages::CursorShapeKind::Default,
            appearance: CursorAppearance::Image(CursorImageRef {
                id: CursorImageId::new(1).unwrap(),
                width: 8,
                height: 8,
                hotspot_x: 1,
                hotspot_y: 1,
                inline_png: inline.then(|| vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            }),
        })
        .unwrap(),
    )
}

#[test]
fn an_overflow_after_unsent_inline_a_reseeds_the_resolved_image_never_the_bare_reference() {
    let fanout = ShareFanout::new(ShareQueueConfig::new(1, 1 << 20));
    let receiver = fanout.add_share(&id());
    let (inline_a, reference, resolved) = (
        cursor_bytes(1, true),
        cursor_bytes(2, false),
        cursor_bytes(2, true),
    );
    let offer = |inline| CursorOffer {
        id: arcen_protocol::cursor::CursorImageId::new(1).unwrap(),
        width: 8,
        height: 8,
        inline,
        resolved: resolved.clone(),
    };
    fanout.set_sticky(Some(inline_a.clone()));
    fanout.offer_cursor_update(
        inline_a,
        &CursorOffer {
            resolved: cursor_bytes(1, true),
            ..offer(true)
        },
    );
    // The writer is paused: A is queued, unsent. A reference to A overflows
    // the one-record queue.
    fanout.set_sticky(Some(resolved.clone()));
    fanout.offer_cursor_update(reference, &offer(false));
    let first = receiver.try_next().expect("a record");
    let arcen_protocol::cursor::CursorAppearance::Image(image) =
        arcen_protocol::cursor::decode_cursor_update(&first.bytes)
            .unwrap()
            .appearance
    else {
        panic!("an image");
    };
    assert!(image.inline_png.is_some(), "the first record carries A");
}

#[test]
fn a_reference_keeps_the_operators_bytes_when_nothing_overflows() {
    let fanout = ShareFanout::new(small());
    let receiver = fanout.add_share(&id());
    let (inline_a, reference) = (cursor_bytes(1, true), cursor_bytes(2, false));
    let offer = |inline| CursorOffer {
        id: arcen_protocol::cursor::CursorImageId::new(1).unwrap(),
        width: 8,
        height: 8,
        inline,
        resolved: cursor_bytes(2, true),
    };
    fanout.offer_cursor_update(inline_a, &offer(true));
    fanout.offer_cursor_update(reference.clone(), &offer(false));
    assert!(receiver.try_next().is_some());
    assert_eq!(&*receiver.try_next().unwrap().bytes, &*reference);
}
