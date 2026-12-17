// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Shared client-side region input emitter: ordered state, derived focus
//! transitions, sequence allocation, and encoding in one place.

use arcen_input::{
    PenTool, RegionInputEmitError, RegionInputEmitter, RegionInputEvent, RegionInputPipeline,
    RegionInputStateError, RegionInputWireMessage, RegionLogicalPosition, RegionPenSample,
    RegionPointMapper,
};
use arcen_media::{
    AppliedPoint, AppliedRect, AppliedRegionDescriptor, AppliedRegionSet, AppliedSize,
    LogicalPoint, LogicalRect, LogicalSize, OutputIdentity, OutputTransform, PhysicalSize,
    RegionDescriptor, RegionGeneration, RegionId, Scale120,
};
use arcen_protocol::messages::{
    REGION_PEN_EVENT, REGION_POINTER_BUTTON, REGION_POINTER_ENTER, REGION_POINTER_LEAVE,
    REGION_POINTER_MOTION, REGION_POINTER_SCROLL,
};

#[derive(Debug, Clone, Copy, Default)]
struct IdentityMapper;

impl RegionPointMapper for IdentityMapper {
    type Point = AppliedPoint;
    type Error = std::convert::Infallible;

    fn map_applied(&self, point: AppliedPoint) -> Result<AppliedPoint, Self::Error> {
        Ok(point)
    }
}

fn descriptor(
    id: u32,
    output: &str,
    origin_px: (i64, i64),
    size_px: (u64, u64),
) -> RegionDescriptor {
    RegionDescriptor::new(
        RegionId::new(id).unwrap(),
        OutputIdentity::new(output).unwrap(),
        LogicalRect::new(
            LogicalPoint::from_pixels(origin_px.0, origin_px.1).unwrap(),
            LogicalSize::from_pixels(size_px.0, size_px.1).unwrap(),
        )
        .unwrap(),
        PhysicalSize::new(
            u32::try_from(size_px.0).unwrap(),
            u32::try_from(size_px.1).unwrap(),
        )
        .unwrap(),
        Scale120::new(120).unwrap(),
        OutputTransform::Normal,
        id == 1,
    )
}

fn applied(descriptor: RegionDescriptor, origin: (i64, i64)) -> AppliedRegionDescriptor {
    let size = AppliedSize::new(
        u32::try_from(descriptor.logical_rect().size().width() / 120).unwrap(),
        u32::try_from(descriptor.logical_rect().size().height() / 120).unwrap(),
    )
    .unwrap();
    AppliedRegionDescriptor::new(
        descriptor,
        AppliedRect::new(AppliedPoint::new(origin.0, origin.1), size).unwrap(),
    )
    .unwrap()
}

fn regions() -> AppliedRegionSet {
    AppliedRegionSet::new(
        RegionGeneration::new(7).unwrap(),
        vec![
            applied(descriptor(1, "left", (0, 0), (1_920, 1_080)), (0, 0)),
            applied(descriptor(2, "right", (1_920, 0), (1_280, 720)), (1_920, 0)),
        ],
    )
    .unwrap()
}

fn position(region: u32, x: i64, y: i64) -> RegionLogicalPosition {
    RegionLogicalPosition {
        region_id: RegionId::new(region).unwrap(),
        point: LogicalPoint::new(x, y),
    }
}

fn pen_sample(position: RegionLogicalPosition) -> RegionPenSample {
    RegionPenSample {
        position,
        pressure: 0.5,
        tilt_x_degrees: 4.0,
        tilt_y_degrees: -4.0,
        rotation_degrees: 12.0,
        tool: PenTool::Tip,
        in_proximity: true,
        touching: true,
        buttons: 0,
    }
}

fn shape(messages: &[RegionInputWireMessage]) -> Vec<(&'static str, u64, bool)> {
    messages
        .iter()
        .map(|message| {
            (
                message.input_type(),
                message.metadata().sequence,
                message.metadata().coalescable,
            )
        })
        .collect()
}

#[test]
fn the_first_pointer_sample_in_a_region_derives_exactly_one_enter() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::new();
    let messages = emitter
        .pointer_motion(&regions, position(1, 60, 60), 9_000)
        .unwrap();
    assert_eq!(shape(&messages), vec![(REGION_POINTER_ENTER, 1, false)]);
    assert_eq!(
        emitter.state().active_pointer_region(),
        Some(RegionId::new(1).unwrap())
    );
    assert_eq!(emitter.sequence(), 1);
}

#[test]
fn a_new_position_in_the_same_region_derives_motion_and_an_unchanged_one_derives_nothing() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::new();
    emitter
        .pointer_motion(&regions, position(1, 60, 60), 9_000)
        .unwrap();

    let moved = emitter
        .pointer_motion(&regions, position(1, 120, 60), 9_001)
        .unwrap();
    assert_eq!(shape(&moved), vec![(REGION_POINTER_MOTION, 2, true)]);

    let unchanged = emitter
        .pointer_motion(&regions, position(1, 120, 60), 9_002)
        .unwrap();
    assert!(unchanged.is_empty());
    assert_eq!(emitter.sequence(), 2);
    assert_eq!(emitter.state().last_sequence(), 2);
}

#[test]
fn crossing_into_another_region_derives_leave_then_enter_in_order() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::new();
    emitter
        .pointer_motion(&regions, position(1, 60, 60), 9_000)
        .unwrap();

    let crossed = emitter
        .pointer_motion(&regions, position(2, 240, 240), 9_001)
        .unwrap();
    assert_eq!(
        shape(&crossed),
        vec![
            (REGION_POINTER_LEAVE, 2, false),
            (REGION_POINTER_ENTER, 3, false),
        ]
    );
    assert_eq!(crossed[0].position().region_id, 1);
    assert_eq!(crossed[1].position().region_id, 2);
    assert_eq!(
        emitter.state().active_pointer_region(),
        Some(RegionId::new(2).unwrap())
    );
}

#[test]
fn a_button_edge_is_emitted_once_and_only_when_the_held_state_changes() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::new();
    let pressed = emitter
        .pointer_button(&regions, position(1, 60, 60), 1, true, 9_000)
        .unwrap();
    assert_eq!(
        shape(&pressed),
        vec![
            (REGION_POINTER_ENTER, 1, false),
            (REGION_POINTER_BUTTON, 3, false),
        ]
    );
    assert_eq!(pressed[1].button_state(), Some((1, true)));

    let repeated = emitter
        .pointer_button(&regions, position(1, 60, 60), 1, true, 9_001)
        .unwrap();
    assert!(repeated.is_empty());

    let released = emitter
        .pointer_button(&regions, position(1, 60, 60), 1, false, 9_002)
        .unwrap();
    assert_eq!(shape(&released), vec![(REGION_POINTER_BUTTON, 5, false)]);
    assert_eq!(emitter.state().held_buttons().count(), 0);
}

#[test]
fn a_pointer_sample_emits_one_edge_per_changed_button_after_placing_the_pointer() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::new();
    let messages = emitter
        .pointer_sample(
            &regions,
            position(1, 60, 60),
            &[(1, true), (2, false), (3, true)],
            9_000,
        )
        .unwrap();
    assert_eq!(
        shape(&messages),
        vec![
            (REGION_POINTER_ENTER, 1, false),
            (REGION_POINTER_BUTTON, 3, false),
            (REGION_POINTER_BUTTON, 5, false),
        ]
    );
    assert_eq!(messages[1].button_state(), Some((1, true)));
    assert_eq!(messages[2].button_state(), Some((3, true)));
    assert_eq!(
        emitter.state().held_buttons().collect::<Vec<_>>(),
        vec![1, 3]
    );

    let idle = emitter
        .pointer_sample(
            &regions,
            position(1, 60, 60),
            &[(1, true), (3, true)],
            9_001,
        )
        .unwrap();
    assert!(idle.is_empty());
}

#[test]
fn all_five_buttons_hold_and_release_without_repeating_an_edge() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::new();
    let held = emitter
        .pointer_sample(
            &regions,
            position(1, 60, 60),
            &[
                (1, true),
                (2, true),
                (3, true),
                (4, true),
                (5, true),
                (5, true),
            ],
            9_000,
        )
        .unwrap();
    assert_eq!(held.len(), 6, "enter plus five distinct presses");
    assert_eq!(
        emitter.state().held_buttons().collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5]
    );
    let released = emitter.release_all();
    assert_eq!(released.buttons, vec![1, 2, 3, 4, 5]);
    assert_eq!(emitter.state().held_buttons().count(), 0);
}

#[test]
fn a_button_at_the_latest_position_never_moves_the_pointer() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::new();
    assert_eq!(
        emitter.pointer_button_at_latest(&regions, 1, true, 9_000),
        Err(RegionInputEmitError::MissingPointerPosition)
    );

    emitter
        .pointer_motion(&regions, position(1, 60, 60), 9_000)
        .unwrap();
    let pressed = emitter
        .pointer_button_at_latest(&regions, 1, true, 9_001)
        .unwrap()
        .unwrap();
    assert_eq!(pressed.input_type(), REGION_POINTER_BUTTON);
    assert_eq!(pressed.metadata().sequence, 3);
    assert_eq!(pressed.position().logical_x, 60);
    assert!(
        emitter
            .pointer_button_at_latest(&regions, 1, true, 9_002)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_scroll_is_suppressed_when_both_deltas_are_zero() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::new();
    let scrolled = emitter
        .pointer_scroll(&regions, position(1, 60, 60), 0, -240, 9_000)
        .unwrap();
    assert_eq!(
        shape(&scrolled),
        vec![
            (REGION_POINTER_ENTER, 1, false),
            (REGION_POINTER_SCROLL, 3, false),
        ]
    );

    let idle = emitter
        .pointer_scroll(&regions, position(1, 60, 60), 0, 0, 9_001)
        .unwrap();
    assert!(idle.is_empty());
    assert_eq!(emitter.sequence(), 3);
}

#[test]
fn pen_samples_allocate_or_adopt_a_sequence_and_stay_monotonic() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::new();
    let sample = pen_sample(position(1, 600, 900));
    let allocated = emitter.pen(&regions, sample, 9_000, true).unwrap();
    assert_eq!(allocated.input_type(), REGION_PEN_EVENT);
    assert_eq!(allocated.metadata().sequence, 1);
    assert!(allocated.metadata().coalescable);

    let adopted = emitter
        .pen_with_sequence(&regions, sample, 40, 9_001, false)
        .unwrap();
    assert_eq!(adopted.metadata().sequence, 40);
    assert_eq!(emitter.sequence(), 40);

    let after = emitter
        .pointer_motion(&regions, position(1, 60, 60), 9_002)
        .unwrap();
    assert_eq!(shape(&after), vec![(REGION_POINTER_ENTER, 41, false)]);
}

#[test]
fn an_invalid_transition_is_rejected_without_consuming_client_state() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::new();
    assert_eq!(
        emitter.pointer_motion(&regions, position(1, 1_920 * 120, 0), 9_000),
        Err(RegionInputEmitError::State(
            RegionInputStateError::PositionOutsideRegion(position(1, 1_920 * 120, 0))
        ))
    );
    assert!(!emitter.state().is_focused());
    assert_eq!(emitter.state().last_sequence(), 0);

    let mut invalid_pen = pen_sample(position(1, 600, 900));
    invalid_pen.pressure = 4.0;
    assert_eq!(
        emitter.pen(&regions, invalid_pen, 9_001, false),
        Err(RegionInputEmitError::State(
            RegionInputStateError::PenFieldOutOfRange("pressure")
        ))
    );
    assert_eq!(emitter.state().pen(), None);
}

#[test]
fn release_all_clears_client_state_but_keeps_the_sequence_monotonic() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::new();
    emitter
        .pointer_button(&regions, position(1, 60, 60), 1, true, 9_000)
        .unwrap();
    emitter
        .pen(&regions, pen_sample(position(1, 600, 900)), 9_001, false)
        .unwrap();

    let released = emitter.release_all();
    assert_eq!(released.buttons, vec![1]);
    assert!(released.pen.is_some());
    assert!(released.had_focus);
    assert_eq!(emitter.state().last_sequence(), 4);

    let resumed = emitter
        .pointer_motion(&regions, position(1, 60, 60), 9_002)
        .unwrap();
    assert_eq!(shape(&resumed), vec![(REGION_POINTER_ENTER, 5, false)]);
}

/// #462: a Deck that let go of everything (`release_all`, on a window focus
/// change) enters again where the pointer is now, while the host still
/// holds its focus at the old position. The host takes the re-enter, so the
/// click that follows is pressed and released there instead of being
/// refused as "not the latest pointer position" and then "not held".
#[test]
fn a_click_after_the_deck_let_go_reaches_a_host_that_kept_its_focus() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::new();
    let mut host = RegionInputPipeline::new(regions.clone(), IdentityMapper);
    let send = |messages: Vec<RegionInputWireMessage>,
                host: &mut RegionInputPipeline<IdentityMapper>| {
        for message in &messages {
            host.apply(message.as_ref()).unwrap();
        }
    };

    send(
        emitter
            .pointer_motion(&regions, position(1, 60, 60), 9_000)
            .unwrap(),
        &mut host,
    );
    send(
        vec![
            emitter
                .pen(&regions, pen_sample(position(1, 60, 60)), 9_001, false)
                .unwrap(),
        ],
        &mut host,
    );
    let _ = emitter.release_all();

    let click = [
        emitter
            .pointer_button(&regions, position(1, 61, 62), 1, true, 9_002)
            .unwrap(),
        emitter
            .pointer_button(&regions, position(1, 61, 62), 1, false, 9_003)
            .unwrap(),
    ]
    .concat();
    assert_eq!(
        shape(&click),
        vec![
            (REGION_POINTER_ENTER, 3, false),
            (REGION_POINTER_BUTTON, 5, false),
            (REGION_POINTER_BUTTON, 7, false),
        ]
    );
    send(click, &mut host);
    assert_eq!(host.state().held_buttons().count(), 0);
    assert_eq!(
        host.state().latest_pointer_position(),
        Some(position(1, 61, 62))
    );
    assert_eq!(host.state().last_sequence(), 7);

    // Into the other region: still a re-enter, and the host follows.
    let crossed = emitter.release_all();
    assert!(crossed.had_focus);
    send(
        emitter
            .pointer_button(&regions, position(2, 240, 240), 1, true, 9_004)
            .unwrap(),
        &mut host,
    );
    assert_eq!(
        host.state().active_pointer_region(),
        Some(RegionId::new(2).unwrap())
    );
    assert_eq!(host.state().held_buttons().collect::<Vec<_>>(), vec![1]);
}

/// #462 follow-up: a client that lets go of its state leaves first, at the
/// latest position, so a host that refuses an enter while focused (Piers
/// from before the re-enter rule) takes the next enter and its click.
#[test]
fn a_leave_at_the_latest_position_ends_the_hosts_focus_before_letting_go() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::new();
    assert_eq!(
        emitter.pointer_leave_at_latest(&regions, 9_000).unwrap(),
        None,
        "nothing to leave before the pointer entered"
    );
    let mut host = RegionInputPipeline::new(regions.clone(), IdentityMapper);
    let mut sent = emitter
        .pointer_button(&regions, position(1, 60, 60), 1, true, 9_001)
        .unwrap();
    sent.extend(
        emitter
            .pointer_button_at_latest(&regions, 1, false, 9_002)
            .unwrap(),
    );
    let leave = emitter
        .pointer_leave_at_latest(&regions, 9_003)
        .unwrap()
        .expect("a focused pointer leaves");
    assert_eq!(
        shape(&[leave.clone()]),
        vec![(REGION_POINTER_LEAVE, 6, false)]
    );
    assert_eq!(
        leave.decode().unwrap().position(),
        position(1, 60, 60),
        "the leave is where the host's pointer is"
    );
    sent.push(leave);
    assert!(!emitter.state().is_focused());
    let _ = emitter.release_all();
    assert_eq!(
        emitter.pointer_leave_at_latest(&regions, 9_004).unwrap(),
        None
    );
    sent.extend(
        emitter
            .pointer_button(&regions, position(2, 240, 240), 1, true, 9_005)
            .unwrap(),
    );
    assert_eq!(
        shape(&sent[sent.len() - 2..]),
        vec![
            (REGION_POINTER_ENTER, 7, false),
            (REGION_POINTER_BUTTON, 9, false)
        ]
    );
    for message in &sent {
        if matches!(message, RegionInputWireMessage::PointerEnter(_)) {
            assert!(!host.state().is_focused(), "an enter while focused");
        }
        host.apply(message.as_ref()).unwrap();
    }
    assert_eq!(host.state(), emitter.state());
}

#[test]
fn an_emitter_continues_an_existing_session_sequence() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::with_sequence(99);
    let messages = emitter
        .pointer_motion(&regions, position(1, 60, 60), 9_000)
        .unwrap();
    assert_eq!(shape(&messages), vec![(REGION_POINTER_ENTER, 100, false)]);
}

#[test]
fn a_session_global_counter_can_raise_but_never_lower_the_emitter_floor() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::new();

    // A client whose keyboard/pen paths allocated 40 sequences already
    // continues that one counter instead of restarting at 1.
    emitter.advance_sequence_to(40);
    let entered = emitter
        .pointer_motion(&regions, position(1, 60, 60), 9_000)
        .unwrap();
    assert_eq!(shape(&entered), vec![(REGION_POINTER_ENTER, 41, false)]);
    assert_eq!(emitter.sequence(), 41);

    // A stale floor never rewinds an already accepted region sequence.
    emitter.advance_sequence_to(7);
    assert_eq!(emitter.sequence(), 41);
    let moved = emitter
        .pointer_motion(&regions, position(1, 61, 60), 9_001)
        .unwrap();
    assert_eq!(shape(&moved), vec![(REGION_POINTER_MOTION, 42, true)]);
}

#[test]
fn everything_the_emitter_produces_is_accepted_by_the_host_pipeline_unchanged() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::new();
    let mut emitted = Vec::new();

    emitted.extend(
        emitter
            .pointer_motion(&regions, position(1, 60, 60), 9_000)
            .unwrap(),
    );
    emitted.extend(
        emitter
            .pointer_button(&regions, position(1, 120, 120), 1, true, 9_001)
            .unwrap(),
    );
    emitted.extend(
        emitter
            .pointer_scroll(&regions, position(1, 120, 120), 120, -240, 9_002)
            .unwrap(),
    );
    emitted.push(
        emitter
            .pen(&regions, pen_sample(position(1, 600, 900)), 9_003, true)
            .unwrap(),
    );
    emitted.extend(
        emitter
            .pointer_button(&regions, position(1, 120, 120), 1, false, 9_004)
            .unwrap(),
    );
    emitted.extend(
        emitter
            .pointer_motion(&regions, position(2, 240, 240), 9_005)
            .unwrap(),
    );

    assert_eq!(
        shape(&emitted),
        vec![
            (REGION_POINTER_ENTER, 1, false),
            (REGION_POINTER_MOTION, 2, true),
            (REGION_POINTER_BUTTON, 4, false),
            (REGION_POINTER_SCROLL, 6, false),
            (REGION_PEN_EVENT, 7, true),
            (REGION_POINTER_BUTTON, 9, false),
            (REGION_POINTER_LEAVE, 10, false),
            (REGION_POINTER_ENTER, 11, false),
        ]
    );

    let mut pipeline = RegionInputPipeline::new(regions, IdentityMapper);
    for message in &emitted {
        pipeline.apply(message.as_ref()).unwrap();
    }
    assert_eq!(pipeline.state(), emitter.state());
}

#[test]
fn every_emitted_message_decodes_back_into_the_event_the_client_applied() {
    let regions = regions();
    let mut emitter = RegionInputEmitter::new();
    let messages = emitter
        .pointer_sample(&regions, position(1, 60, 60), &[(1, true)], 9_000)
        .unwrap();

    let decoded = messages
        .iter()
        .map(|message| message.decode().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        decoded,
        vec![
            RegionInputEvent::PointerEnter {
                generation: RegionGeneration::new(7).unwrap(),
                position: position(1, 60, 60),
                sequence: 1,
            },
            RegionInputEvent::PointerButton {
                generation: RegionGeneration::new(7).unwrap(),
                position: position(1, 60, 60),
                button: 1,
                pressed: true,
                sequence: 3,
            },
        ]
    );

    for (message, event) in messages.iter().zip(decoded) {
        assert_eq!(
            &RegionInputWireMessage::encode(
                event,
                message.metadata().timestamp_ns,
                message.metadata().coalescable
            ),
            message
        );
    }
}

/// What a Pier does with what an input outbox sends: a release of
/// everything held ends its region focus (the Linux and Windows Piers'
/// `release_all`), and every region record is applied to its ordered state.
fn pier_applies(
    pier: &mut arcen_input::RegionInputState,
    regions: &AppliedRegionSet,
    outbox: &mut arcen_input::InputLaneOutbox,
) -> Vec<(String, Result<(), RegionInputStateError>)> {
    let mut applied = Vec::new();
    while let Some(message) = outbox.pop_front() {
        let kind = message["type"].as_str().unwrap_or_default().to_owned();
        if kind == "key_reset_modifiers" {
            let _ = pier.release_all();
            continue;
        }
        if kind.starts_with("region_") {
            let event = RegionInputWireMessage::decode_json_value(&message).unwrap();
            applied.push((kind, pier.apply(regions, event)));
        }
    }
    applied
}

fn push_emitted(
    outbox: &mut arcen_input::InputLaneOutbox,
    records: Vec<RegionInputWireMessage>,
    at: std::time::Instant,
) {
    for message in records {
        outbox.push_at(message.to_json_value().unwrap(), at);
    }
}

fn all_accepted(applied: &[(String, Result<(), RegionInputStateError>)]) -> bool {
    !applied.is_empty() && applied.iter().all(|(_, result)| result.is_ok())
}

/// A stalled input lane's backlog is released on the Pier, which ends its
/// region focus; the Deck's emitter still believes it is focused. The
/// pointer must keep working: the outbox enters again for it.
#[test]
fn a_region_session_keeps_its_pointer_after_an_input_backlog_reset() {
    use arcen_input::{
        INPUT_BACKLOG_CAP, INPUT_BACKLOG_MAX_AGE, InputLaneOutbox, RegionInputState,
    };
    use std::time::{Duration, Instant};
    let regions = regions();
    let stale = INPUT_BACKLOG_MAX_AGE + Duration::from_millis(1);
    let start = Instant::now();
    let key = |pressed: bool| serde_json::json!({"type": "key_event", "scan_code": 30, "pressed": pressed});

    // Region motion waits behind the stall, then a click without moving.
    let mut emitter = RegionInputEmitter::new();
    let mut outbox = InputLaneOutbox::default();
    let mut pier = RegionInputState::new();
    let records = emitter
        .pointer_motion(&regions, position(1, 100, 100), 1)
        .unwrap();
    push_emitted(&mut outbox, records, start);
    assert!(all_accepted(&pier_applies(
        &mut pier,
        &regions,
        &mut outbox
    )));
    let records = emitter
        .pointer_motion(&regions, position(1, 200, 200), 2)
        .unwrap();
    push_emitted(&mut outbox, records, start);
    outbox.expire_at(start + stale);
    let after_reset = pier_applies(&mut pier, &regions, &mut outbox);
    assert_eq!(after_reset.len(), 1, "{after_reset:?}");
    assert_eq!(after_reset[0].0, REGION_POINTER_ENTER);
    assert!(all_accepted(&after_reset), "{after_reset:?}");
    assert_eq!(pier.latest_pointer_position(), Some(position(1, 200, 200)));
    let click = emitter
        .pointer_button_at_latest(&regions, 1, true, 3)
        .unwrap()
        .unwrap();
    push_emitted(&mut outbox, vec![click], start + stale);
    let records = emitter
        .pointer_motion(&regions, position(1, 300, 300), 4)
        .unwrap();
    push_emitted(&mut outbox, records, start + stale);
    let applied = pier_applies(&mut pier, &regions, &mut outbox);
    assert!(
        all_accepted(&applied),
        "click and move after the reset: {applied:?}"
    );

    // Only keys wait behind the stall: the next region motion enters.
    let mut emitter = RegionInputEmitter::new();
    let mut outbox = InputLaneOutbox::default();
    let mut pier = RegionInputState::new();
    let records = emitter
        .pointer_motion(&regions, position(2, 10, 10), 1)
        .unwrap();
    push_emitted(&mut outbox, records, start);
    assert!(all_accepted(&pier_applies(
        &mut pier,
        &regions,
        &mut outbox
    )));
    outbox.push_at(key(true), start);
    outbox.expire_at(start + stale);
    assert!(pier_applies(&mut pier, &regions, &mut outbox).is_empty());
    assert!(!pier.is_focused(), "the release ended the Pier's focus");
    let records = emitter
        .pointer_motion(&regions, position(2, 20, 20), 2)
        .unwrap();
    push_emitted(&mut outbox, records, start + stale);
    let records = emitter
        .pointer_button(&regions, position(2, 20, 20), 1, true, 3)
        .unwrap();
    push_emitted(&mut outbox, records, start + stale);
    let applied = pier_applies(&mut pier, &regions, &mut outbox);
    assert_eq!(applied[0].0, REGION_POINTER_ENTER, "{applied:?}");
    assert!(
        all_accepted(&applied),
        "move and click after the reset: {applied:?}"
    );

    // The backlog overflows on a region motion behind keys only: that
    // motion, kept, becomes the enter.
    let mut emitter = RegionInputEmitter::new();
    let mut outbox = InputLaneOutbox::default();
    let mut pier = RegionInputState::new();
    let records = emitter
        .pointer_motion(&regions, position(1, 5, 5), 1)
        .unwrap();
    push_emitted(&mut outbox, records, start);
    assert!(all_accepted(&pier_applies(
        &mut pier,
        &regions,
        &mut outbox
    )));
    for index in 0..INPUT_BACKLOG_CAP {
        outbox.push_at(key(index % 2 == 0), start);
    }
    let records = emitter
        .pointer_motion(&regions, position(1, 6, 6), 2)
        .unwrap();
    push_emitted(&mut outbox, records, start);
    assert_eq!(outbox.backlog_resets(), 1);
    let applied = pier_applies(&mut pier, &regions, &mut outbox);
    assert_eq!(applied.len(), 1, "{applied:?}");
    assert_eq!(applied[0].0, REGION_POINTER_ENTER);
    assert!(all_accepted(&applied), "{applied:?}");

    // Only keys wait behind the stall, and the pointer does not move: the
    // click and the wheel notch that follow (sent without motion) are each
    // entered for, with the sequence the emitter leaves below them.
    let mut emitter = RegionInputEmitter::new();
    let mut outbox = InputLaneOutbox::default();
    let mut pier = RegionInputState::new();
    let records = emitter
        .pointer_motion(&regions, position(1, 40, 40), 1)
        .unwrap();
    push_emitted(&mut outbox, records, start);
    assert!(all_accepted(&pier_applies(
        &mut pier,
        &regions,
        &mut outbox
    )));
    outbox.push_at(key(true), start);
    outbox.expire_at(start + stale);
    assert!(pier_applies(&mut pier, &regions, &mut outbox).is_empty());
    let records = emitter
        .pointer_button(&regions, position(1, 40, 40), 1, true, 2)
        .unwrap();
    assert_eq!(records.len(), 1, "no motion before the click");
    push_emitted(&mut outbox, records, start + stale);
    let records = emitter
        .pointer_scroll(&regions, position(1, 40, 40), 0, -120, 3)
        .unwrap();
    push_emitted(&mut outbox, records, start + stale);
    let applied = pier_applies(&mut pier, &regions, &mut outbox);
    let kinds = applied
        .iter()
        .map(|(kind, _)| kind.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        [
            REGION_POINTER_ENTER,
            REGION_POINTER_BUTTON,
            REGION_POINTER_SCROLL
        ]
    );
    assert!(
        all_accepted(&applied),
        "click and scroll in place: {applied:?}"
    );

    // The same, with the wheel notch first.
    let mut emitter = RegionInputEmitter::new();
    let mut outbox = InputLaneOutbox::default();
    let mut pier = RegionInputState::new();
    let records = emitter
        .pointer_motion(&regions, position(2, 40, 40), 1)
        .unwrap();
    push_emitted(&mut outbox, records, start);
    assert!(all_accepted(&pier_applies(
        &mut pier,
        &regions,
        &mut outbox
    )));
    outbox.push_at(key(true), start);
    outbox.expire_at(start + stale);
    let records = emitter
        .pointer_scroll(&regions, position(2, 40, 40), 0, 120, 2)
        .unwrap();
    push_emitted(&mut outbox, records, start + stale);
    let applied = pier_applies(&mut pier, &regions, &mut outbox);
    assert_eq!(applied[0].0, REGION_POINTER_ENTER, "{applied:?}");
    assert!(all_accepted(&applied), "scroll in place: {applied:?}");

    // The backlog overflows on a click in place behind keys only.
    let mut emitter = RegionInputEmitter::new();
    let mut outbox = InputLaneOutbox::default();
    let mut pier = RegionInputState::new();
    let records = emitter
        .pointer_motion(&regions, position(1, 7, 7), 1)
        .unwrap();
    push_emitted(&mut outbox, records, start);
    assert!(all_accepted(&pier_applies(
        &mut pier,
        &regions,
        &mut outbox
    )));
    for index in 0..INPUT_BACKLOG_CAP {
        outbox.push_at(key(index % 2 == 0), start);
    }
    let records = emitter
        .pointer_button(&regions, position(1, 7, 7), 1, true, 2)
        .unwrap();
    push_emitted(&mut outbox, records, start);
    assert_eq!(outbox.backlog_resets(), 1);
    let applied = pier_applies(&mut pier, &regions, &mut outbox);
    let kinds = applied
        .iter()
        .map(|(kind, _)| kind.as_str())
        .collect::<Vec<_>>();
    assert_eq!(kinds, [REGION_POINTER_ENTER, REGION_POINTER_BUTTON]);
    assert!(all_accepted(&applied), "{applied:?}");

    // No focus at the reset: nothing is entered for the sender.
    let mut emitter = RegionInputEmitter::new();
    let mut outbox = InputLaneOutbox::default();
    let records = emitter
        .pointer_motion(&regions, position(1, 5, 5), 1)
        .unwrap();
    push_emitted(&mut outbox, records, start);
    let leave = emitter
        .pointer_leave_at_latest(&regions, 2)
        .unwrap()
        .unwrap();
    push_emitted(&mut outbox, vec![leave], start);
    outbox.expire_at(start + stale);
    let mut pier = RegionInputState::new();
    assert!(pier_applies(&mut pier, &regions, &mut outbox).is_empty());
}
