// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Ordered outbox for the input/cursor lane (ADR 0014).
//!
//! The lane writer's queue is bounded and reports a full queue instead of
//! dropping. An input owner holds what did not fit here, in order, and
//! retries. Edges (keys, buttons, scroll, pen, gestures, enter/leave,
//! held-state resets, text) are never dropped, merged or reordered. Pointer
//! motion waiting directly behind motion of the same kind is coalesced:
//!
//! - an absolute position (`mouse_move`) or a region position
//!   (`region_pointer_motion`) replaces the previous position of the same
//!   kind, because only the latest position matters;
//! - relative motion (`mouse_move_relative`) is summed into the previous
//!   relative record, keeping the newest sequence and timestamp, because
//!   every delta moves the pointer.
//!
//! Motion of different kinds is never merged: a relative delta never
//! replaces an absolute warp, and an absolute position never swallows a
//! delta.
//!
//! Pen samples (`pen_event`, `region_pen_event`) follow the shared pen
//! forwarding policy ([`crate::PenForwardingDispatcher`]):
//!
//! - a pen edge (proximity, tool, contact or button change, or anything the
//!   sender marked not coalescable) is an [`InputRecordClass::Edge`];
//! - a hovering sample (in proximity, tip up) replaces a hovering sample of
//!   the same tool, buttons and region directly ahead of it, like a pointer
//!   position;
//! - a sample taken while the tip is down is ink: its pressure and position
//!   are kept. Only when more than [`PEN_CONTACT_BACKLOG_CAP`] of them are
//!   waiting behind a stalled lane is the oldest adjacent pair of the same
//!   stroke folded (newer wins), and every fold is counted in
//!   [`InputLaneOutbox::pen_contact_decimated`].
//!
//! The backlog itself is bounded. When more than [`INPUT_BACKLOG_CAP`]
//! records wait, or the oldest has waited [`INPUT_BACKLOG_MAX_AGE`], what
//! waits is obsolete: replaying it when the lane recovers would act on a
//! desktop the user has long stopped looking at. It is discarded whole and
//! replaced by one release of everything held (`key_reset_modifiers` with
//! [`RELEASE_ALL_HELD_INPUT_REASON`]), so no key or button stays down on the
//! host for an edge that was never sent. Every reset is counted.
//!
//! A Pier's release of everything held also ends its region pointer focus,
//! which the sender's [`crate::RegionInputEmitter`] does not see: it would
//! keep sending region motion the Pier refuses as unfocused. So the outbox
//! follows the sender's region focus through what it is given and, when the
//! sender is focused at a reset, enters the Pier again at the sender's
//! latest position: right after the release, numbered with the newest
//! discarded region record's sequence (which the Pier never saw, and which
//! is below every later one); or, when the reset discarded no region record,
//! at the sender's next region pointer record: a motion is sent as an enter
//! at the same position and sequence, and a button or scroll (sent without
//! motion when the pointer has not moved) is preceded by an enter numbered
//! with the sequence the emitter leaves unused below it.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use arcen_protocol::messages::{
    KeyResetModifiersMsg, MOUSE_MOVE_RELATIVE, MouseMoveRelativeMsg, REGION_PEN_EVENT,
    REGION_POINTER_BUTTON, REGION_POINTER_ENTER, REGION_POINTER_LEAVE, REGION_POINTER_MOTION,
    REGION_POINTER_SCROLL, RELEASE_ALL_HELD_INPUT_REASON,
};
use serde_json::Value;

use crate::region_state::{RegionInputEvent, RegionLogicalPosition};
use crate::region_wire::RegionInputWireMessage;

/// How a queued input record may be treated under back-pressure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputRecordClass {
    /// Must be delivered, in order.
    Edge,
    /// Absolute desktop position: replaces an absolute position directly
    /// ahead of it.
    AbsoluteMotion,
    /// Region position: replaces a region position directly ahead of it.
    RegionMotion,
    /// Relative delta: summed into a relative delta directly ahead of it.
    RelativeMotion,
    /// Hovering pen sample: replaces a hovering sample of the same stroke
    /// state directly ahead of it.
    PenHoverMotion,
    /// Pen sample with the tip down: kept, folded only above
    /// [`PEN_CONTACT_BACKLOG_CAP`].
    PenContactMotion,
}

/// Contact pen samples allowed to wait in the outbox before the oldest
/// adjacent pair of the same stroke is folded. About 1.3 s of a 200 Hz
/// digitizer: long enough that a short lane stall loses no ink, bounded so
/// a stalled lane cannot grow memory without limit.
pub const PEN_CONTACT_BACKLOG_CAP: usize = 256;

/// Records the outbox holds after coalescing (twice the pen contact backlog,
/// so a stalled pen stroke is folded before the backlog is reset).
pub const INPUT_BACKLOG_CAP: usize = 2 * PEN_CONTACT_BACKLOG_CAP;

/// How long the oldest waiting record may wait before the backlog is
/// obsolete and reset.
pub const INPUT_BACKLOG_MAX_AGE: Duration = Duration::from_secs(2);

const PEN_EVENT: &str = "pen_event";

/// Where the sender's region pointer is focused, as its records leave it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RegionFocus {
    generation: arcen_media::RegionGeneration,
    position: RegionLogicalPosition,
    timestamp_ns: u64,
}

/// The sender's region pointer focus after `event`: `None` after a leave,
/// its position after any other pointer record, unchanged by pen samples.
fn region_focus_after(
    focus: Option<RegionFocus>,
    event: RegionInputEvent,
    timestamp_ns: u64,
) -> Option<RegionFocus> {
    let at = |generation, position| {
        Some(RegionFocus {
            generation,
            position,
            timestamp_ns,
        })
    };
    match event {
        RegionInputEvent::PointerLeave { .. } => None,
        RegionInputEvent::PointerEnter {
            generation,
            position,
            ..
        }
        | RegionInputEvent::PointerMotion {
            generation,
            position,
            ..
        }
        | RegionInputEvent::PointerButton {
            generation,
            position,
            ..
        }
        | RegionInputEvent::PointerScroll {
            generation,
            position,
            ..
        } => at(generation, position),
        RegionInputEvent::Pen { .. } => focus,
    }
}

/// Whether `message` is a region input record (pointer or pen).
fn is_region_record(message: &Value) -> bool {
    message
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| {
            matches!(
                kind,
                REGION_POINTER_ENTER
                    | REGION_POINTER_LEAVE
                    | REGION_POINTER_MOTION
                    | REGION_POINTER_BUTTON
                    | REGION_POINTER_SCROLL
                    | REGION_PEN_EVENT
            )
        })
}

/// A region pointer enter at `focus`, numbered `sequence`.
fn region_enter(focus: RegionFocus, sequence: u64) -> Option<Value> {
    RegionInputWireMessage::encode(
        RegionInputEvent::PointerEnter {
            generation: focus.generation,
            position: focus.position,
            sequence,
        },
        focus.timestamp_ns,
        false,
    )
    .to_json_value()
    .ok()
}

impl InputRecordClass {
    /// Class of a session input message type.
    #[must_use]
    pub fn of_message_type(msg_type: &str) -> Self {
        match msg_type {
            "mouse_move" => Self::AbsoluteMotion,
            REGION_POINTER_MOTION => Self::RegionMotion,
            MOUSE_MOVE_RELATIVE => Self::RelativeMotion,
            _ => Self::Edge,
        }
    }

    /// Class of a session input message.
    #[must_use]
    pub fn of_message(message: &Value) -> Self {
        let Some(msg_type) = message.get("type").and_then(Value::as_str) else {
            return Self::Edge;
        };
        if msg_type == PEN_EVENT || msg_type == REGION_PEN_EVENT {
            return Self::of_pen_message(message);
        }
        Self::of_message_type(msg_type)
    }

    fn of_pen_message(message: &Value) -> Self {
        let flag = |name: &str| message.get(name).and_then(Value::as_bool);
        // A sample is motion only if its sender said so; an absent flag is
        // treated as an edge so nothing ambiguous is ever folded.
        if flag("coalescable") != Some(true) || flag("in_proximity") != Some(true) {
            return Self::Edge;
        }
        if flag("touching") == Some(true) {
            Self::PenContactMotion
        } else {
            Self::PenHoverMotion
        }
    }
}

/// Input messages waiting for room on the input lane, in send order.
#[derive(Debug, Clone, Default)]
pub struct InputLaneOutbox {
    /// Each message with its class and when it was queued.
    pending: VecDeque<(Value, InputRecordClass, Instant)>,
    coalesced: u64,
    pen_contact_pending: usize,
    pen_contact_decimated: u64,
    backlog_resets: u64,
    backlog_discarded: u64,
    /// The sender's region pointer focus after everything it pushed.
    region_focus: Option<RegionFocus>,
    /// A reset ended the Pier's region focus and no enter followed yet: the
    /// sender's next region pointer record enters again.
    region_reenter_pending: bool,
    /// The highest region sequence the sender pushed before its latest
    /// region record, and with it: an enter numbered above the first and
    /// below a record's own is in order.
    region_sequence_floor: u64,
    region_sequence: u64,
}

impl InputLaneOutbox {
    /// Queues a message behind everything already waiting, coalescing it
    /// with motion of the same kind that is last in line.
    pub fn push(&mut self, message: Value) {
        self.push_at(message, Instant::now());
    }

    /// [`Self::push`] at `now`. An obsolete or over-long backlog is reset
    /// first or after (see the module docs); `message` itself is kept.
    pub fn push_at(&mut self, message: Value, now: Instant) {
        self.expire_at(now);
        self.queue(message, now);
        if self.pending.len() > INPUT_BACKLOG_CAP {
            if let Some((newest, class, queued)) = self.pending.pop_back() {
                self.reset_backlog(now);
                if class == InputRecordClass::PenContactMotion {
                    self.pen_contact_pending += 1;
                }
                let (enter, newest) = self.reenter_before(newest, self.region_sequence_floor);
                if let Some(enter) = enter {
                    self.pending
                        .push_back((enter, InputRecordClass::Edge, queued));
                }
                let class = InputRecordClass::of_message(&newest);
                self.pending.push_back((newest, class, queued));
            }
        }
    }

    /// Resets the backlog when its oldest record has waited longer than
    /// [`INPUT_BACKLOG_MAX_AGE`]. The input owner calls it before sending.
    pub fn expire(&mut self) {
        self.expire_at(Instant::now());
    }

    /// [`Self::expire`] at `now`.
    pub fn expire_at(&mut self, now: Instant) {
        let obsolete = self.pending.front().is_some_and(|(_, _, queued)| {
            now.saturating_duration_since(*queued) > INPUT_BACKLOG_MAX_AGE
        });
        if obsolete {
            self.reset_backlog(now);
        }
    }

    /// Discards everything waiting and puts one release of everything held
    /// in its place, followed by a region enter when the sender is focused
    /// (see the module docs).
    fn reset_backlog(&mut self, now: Instant) {
        let discarded = self.pending.len();
        let newest_region_sequence = self
            .pending
            .iter()
            .rev()
            .find(|(message, _, _)| is_region_record(message))
            .and_then(|(message, _, _)| message.get("sequence").and_then(Value::as_u64));
        self.pending.clear();
        self.pen_contact_pending = 0;
        self.backlog_resets = self.backlog_resets.saturating_add(1);
        self.backlog_discarded = self
            .backlog_discarded
            .saturating_add(u64::try_from(discarded).unwrap_or(u64::MAX));
        let release = KeyResetModifiersMsg {
            reason: RELEASE_ALL_HELD_INPUT_REASON.to_owned(),
            ..KeyResetModifiersMsg::default()
        };
        if let Ok(release) = serde_json::to_value(release) {
            self.pending
                .push_back((release, InputRecordClass::Edge, now));
        }
        self.region_reenter_pending = false;
        if let Some(focus) = self.region_focus {
            match newest_region_sequence.and_then(|sequence| region_enter(focus, sequence)) {
                Some(enter) => self.pending.push_back((enter, InputRecordClass::Edge, now)),
                None => self.region_reenter_pending = true,
            }
        }
    }

    /// Follows the sender's region focus through `message`, and sends the
    /// first region motion after a reset that could not enter at once as an
    /// enter.
    /// Follows the sender's region focus through `message` and, when a
    /// reset is waiting for an enter, enters with it ([`Self::reenter_before`]).
    /// Returns the enter to send first, if any, and the record.
    fn follow_region_focus(&mut self, message: Value) -> (Option<Value>, Value) {
        if !is_region_record(&message) {
            return (None, message);
        }
        let Ok(wire) = RegionInputWireMessage::from_json_value(&message) else {
            return (None, message);
        };
        let Ok(event) = wire.decode() else {
            return (None, message);
        };
        let timestamp_ns = wire.metadata().timestamp_ns;
        self.region_focus = region_focus_after(self.region_focus, event, timestamp_ns);
        self.region_sequence_floor = self.region_sequence;
        self.region_sequence = self.region_sequence.max(event.sequence());
        if matches!(
            event,
            RegionInputEvent::PointerEnter { .. } | RegionInputEvent::PointerLeave { .. }
        ) {
            self.region_reenter_pending = false;
        }
        self.reenter_before(message, self.region_sequence_floor)
    }

    /// Enters the sender's region again for `record` (a region record whose
    /// focus is already followed), when a reset is waiting for an enter:
    /// - a motion is sent as an enter at the same position and sequence;
    /// - a button or scroll at sequence `s` is preceded by an enter at
    ///   `s - 1`, when that is above `floor` (every region sequence pushed
    ///   before it; the emitter leaves it unused, [`crate::RegionInputEmitter`]).
    ///
    /// Anything else, or no room for the enter, leaves `record` unchanged and
    /// the enter waiting.
    fn reenter_before(&mut self, record: Value, floor: u64) -> (Option<Value>, Value) {
        if !self.region_reenter_pending {
            return (None, record);
        }
        let (Some(focus), Some(sequence)) = (
            self.region_focus,
            record.get("sequence").and_then(Value::as_u64),
        ) else {
            return (None, record);
        };
        match record.get("type").and_then(Value::as_str) {
            Some(REGION_POINTER_MOTION) => {
                if let Some(enter) = region_enter(focus, sequence) {
                    self.region_reenter_pending = false;
                    return (None, enter);
                }
            }
            Some(REGION_POINTER_BUTTON | REGION_POINTER_SCROLL) => {
                let below = sequence.checked_sub(1).filter(|below| *below > floor);
                if let Some(enter) = below.and_then(|below| region_enter(focus, below)) {
                    self.region_reenter_pending = false;
                    return (Some(enter), record);
                }
            }
            _ => {}
        }
        (None, record)
    }

    fn queue(&mut self, message: Value, now: Instant) {
        let (enter, message) = self.follow_region_focus(message);
        if let Some(enter) = enter {
            self.pending.push_back((enter, InputRecordClass::Edge, now));
        }
        let class = InputRecordClass::of_message(&message);
        if let Some((last, last_class, _)) = self.pending.back_mut() {
            if *last_class == class {
                match class {
                    InputRecordClass::AbsoluteMotion | InputRecordClass::RegionMotion => {
                        *last = message;
                        self.coalesced = self.coalesced.saturating_add(1);
                        return;
                    }
                    InputRecordClass::RelativeMotion => {
                        if let Some(summed) = sum_relative(last, &message) {
                            *last = summed;
                            self.coalesced = self.coalesced.saturating_add(1);
                            return;
                        }
                    }
                    InputRecordClass::PenHoverMotion => {
                        if same_pen_stroke(last, &message) {
                            *last = message;
                            self.coalesced = self.coalesced.saturating_add(1);
                            return;
                        }
                    }
                    InputRecordClass::PenContactMotion | InputRecordClass::Edge => {}
                }
            }
        }
        self.pending.push_back((message, class, now));
        if class == InputRecordClass::PenContactMotion {
            self.pen_contact_pending += 1;
            if self.pen_contact_pending > PEN_CONTACT_BACKLOG_CAP {
                self.fold_oldest_contact_pair();
            }
        }
    }

    /// Folds the oldest adjacent pair of contact samples from the same
    /// stroke, keeping the newer one.
    fn fold_oldest_contact_pair(&mut self) {
        let pair = (1..self.pending.len()).find(|&index| {
            let (older, older_class, _) = &self.pending[index - 1];
            let (newer, newer_class, _) = &self.pending[index];
            *older_class == InputRecordClass::PenContactMotion
                && *newer_class == InputRecordClass::PenContactMotion
                && same_pen_stroke(older, newer)
        });
        if let Some(index) = pair {
            self.pending.remove(index - 1);
            self.pen_contact_pending -= 1;
            self.pen_contact_decimated = self.pen_contact_decimated.saturating_add(1);
        }
    }

    /// The next message to send.
    #[must_use]
    pub fn front(&self) -> Option<&Value> {
        self.pending.front().map(|(message, _, _)| message)
    }

    /// Removes the message just sent.
    pub fn pop_front(&mut self) -> Option<Value> {
        let (message, class, _) = self.pending.pop_front()?;
        if class == InputRecordClass::PenContactMotion {
            self.pen_contact_pending -= 1;
        }
        Some(message)
    }

    /// Messages waiting.
    #[must_use]
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// Whether nothing is waiting.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Motion messages folded into an earlier one so far.
    #[must_use]
    pub const fn coalesced(&self) -> u64 {
        self.coalesced
    }

    /// Contact pen samples folded because the backlog exceeded
    /// [`PEN_CONTACT_BACKLOG_CAP`].
    #[must_use]
    pub const fn pen_contact_decimated(&self) -> u64 {
        self.pen_contact_decimated
    }

    /// Times the backlog was reset because it grew past
    /// [`INPUT_BACKLOG_CAP`] or aged past [`INPUT_BACKLOG_MAX_AGE`].
    #[must_use]
    pub const fn backlog_resets(&self) -> u64 {
        self.backlog_resets
    }

    /// Records discarded by those resets.
    #[must_use]
    pub const fn backlog_discarded(&self) -> u64 {
        self.backlog_discarded
    }
}

/// Whether two pen samples belong to the same unchanged stroke state: same
/// message type, tool, buttons, contact, proximity and region.
fn same_pen_stroke(older: &Value, newer: &Value) -> bool {
    const KEYS: [&str; 7] = [
        "type",
        "tool",
        "buttons",
        "touching",
        "in_proximity",
        "region_id",
        "region_generation",
    ];
    KEYS.iter().all(|key| older.get(key) == newer.get(key))
}

/// `older` and `newer` as one relative delta, or `None` when either cannot
/// be merged (malformed, or marked not coalescable by the sender).
fn sum_relative(older: &Value, newer: &Value) -> Option<Value> {
    let older: MouseMoveRelativeMsg = serde_json::from_value(older.clone()).ok()?;
    let newer: MouseMoveRelativeMsg = serde_json::from_value(newer.clone()).ok()?;
    if !older.coalescable || !newer.coalescable {
        return None;
    }
    let summed = MouseMoveRelativeMsg {
        dx: older.dx.checked_add(newer.dx)?,
        dy: older.dy.checked_add(newer.dy)?,
        ..newer
    };
    serde_json::to_value(summed).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn drain(outbox: &mut InputLaneOutbox) -> Vec<Value> {
        let mut sent = Vec::new();
        while let Some(message) = outbox.pop_front() {
            sent.push(message);
        }
        sent
    }

    fn relative(dx: i32, dy: i32, sequence: u64) -> Value {
        json!({"type": "mouse_move_relative", "dx": dx, "dy": dy, "sequence": sequence})
    }

    fn key(code: u32, pressed: bool) -> Value {
        json!({"type": "key_event", "scan_code": code, "pressed": pressed})
    }

    /// The reset as every Pier reads it: a `key_reset_modifiers` that
    /// releases everything held, not only keys.
    fn is_release_all(message: &Value) -> bool {
        message["type"] == "key_reset_modifiers"
            && serde_json::from_value::<KeyResetModifiersMsg>(message.clone())
                .is_ok_and(|reset| reset.releases_all_held_input())
    }

    #[test]
    fn a_stalled_lane_never_holds_more_than_the_cap_and_releases_what_it_dropped() {
        let mut outbox = InputLaneOutbox::default();
        let now = Instant::now();
        // Keys, never coalesced, far past the cap.
        for index in 0..10_000_u32 {
            outbox.push_at(key(index % 100, index % 2 == 0), now);
            assert!(outbox.len() <= INPUT_BACKLOG_CAP);
        }
        assert!(outbox.backlog_resets() > 0);
        let sent = drain(&mut outbox);
        // What waits starts with the release of everything held, and the
        // newest input is still there, in order.
        assert!(is_release_all(&sent[0]), "{:?}", sent[0]);
        assert_eq!(sent.last(), Some(&key(9_999 % 100, false)));
        assert_eq!(
            outbox.backlog_discarded() + u64::try_from(sent.len()).unwrap(),
            10_000 + outbox.backlog_resets()
        );
    }

    #[test]
    fn an_obsolete_backlog_is_released_not_replayed() {
        let mut outbox = InputLaneOutbox::default();
        let start = Instant::now();
        outbox.push_at(key(30, true), start);
        outbox.push_at(json!({"type": "mouse_button", "down": true}), start);
        // The lane stays stalled past the age bound.
        outbox.expire_at(start + INPUT_BACKLOG_MAX_AGE + Duration::from_millis(1));
        let sent = drain(&mut outbox);
        assert_eq!(sent.len(), 1);
        assert!(is_release_all(&sent[0]));
        assert_eq!(outbox.backlog_discarded(), 2);
    }

    #[test]
    fn a_short_stall_keeps_every_edge_in_order() {
        let mut outbox = InputLaneOutbox::default();
        let start = Instant::now();
        for index in 0..100_u32 {
            outbox.push_at(key(index, true), start);
            outbox.push_at(key(index, false), start);
        }
        outbox.expire_at(start + INPUT_BACKLOG_MAX_AGE);
        let sent = drain(&mut outbox);
        assert_eq!(sent.len(), 200);
        assert_eq!(outbox.backlog_resets(), 0);
        assert_eq!(sent[1], key(0, false));
    }

    #[test]
    fn edges_are_kept_in_order_and_only_trailing_positions_coalesce() {
        let mut outbox = InputLaneOutbox::default();
        outbox.push(json!({"type": "mouse_move", "x": 1}));
        outbox.push(json!({"type": "mouse_move", "x": 2}));
        outbox.push(json!({"type": "mouse_button", "down": true}));
        outbox.push(json!({"type": "mouse_move", "x": 3}));
        outbox.push(json!({"type": "mouse_move", "x": 4}));
        outbox.push(json!({"type": "mouse_button", "down": false}));
        let sent = drain(&mut outbox);
        assert_eq!(
            sent,
            [
                json!({"type": "mouse_move", "x": 2}),
                json!({"type": "mouse_button", "down": true}),
                json!({"type": "mouse_move", "x": 4}),
                json!({"type": "mouse_button", "down": false}),
            ]
        );
        assert_eq!(outbox.coalesced(), 2);
    }

    #[test]
    fn relative_deltas_are_summed_not_replaced() {
        let mut outbox = InputLaneOutbox::default();
        outbox.push(relative(3, -1, 10));
        outbox.push(relative(4, 2, 11));
        outbox.push(relative(-2, 5, 12));
        let sent = drain(&mut outbox);
        assert_eq!(sent.len(), 1);
        let summed: MouseMoveRelativeMsg = serde_json::from_value(sent[0].clone()).unwrap();
        assert_eq!((summed.dx, summed.dy), (5, 6));
        assert_eq!(summed.sequence, 12);
    }

    #[test]
    fn relative_and_absolute_motion_are_never_merged() {
        let mut outbox = InputLaneOutbox::default();
        outbox.push(json!({"type": "mouse_move", "x": 100, "y": 100}));
        outbox.push(relative(5, 5, 1));
        outbox.push(json!({"type": "mouse_move", "x": 7, "y": 7}));
        outbox.push(json!({"type": "region_pointer_motion", "logical_x": 1}));
        outbox.push(relative(1, 1, 2));
        assert_eq!(outbox.len(), 5);
        assert_eq!(outbox.coalesced(), 0);
    }

    #[test]
    fn a_delta_marked_not_coalescable_is_kept_whole() {
        let mut outbox = InputLaneOutbox::default();
        outbox.push(relative(1, 1, 1));
        let mut exact = relative(2, 2, 2);
        exact["coalescable"] = json!(false);
        outbox.push(exact);
        assert_eq!(outbox.len(), 2);
    }

    #[test]
    fn classes_of_message_types() {
        assert_eq!(
            InputRecordClass::of_message_type("mouse_move"),
            InputRecordClass::AbsoluteMotion
        );
        assert_eq!(
            InputRecordClass::of_message_type("region_pointer_motion"),
            InputRecordClass::RegionMotion
        );
        assert_eq!(
            InputRecordClass::of_message_type("mouse_move_relative"),
            InputRecordClass::RelativeMotion
        );
        for edge in [
            "key_event",
            "mouse_button",
            "mouse_scroll",
            "region_pointer_enter",
            "gesture_swipe",
            "key_reset_modifiers",
            "text_commit",
        ] {
            assert_eq!(
                InputRecordClass::of_message_type(edge),
                InputRecordClass::Edge
            );
        }
    }

    const CAP: i64 = 256;

    #[test]
    fn test_cap_matches_the_policy_cap() {
        assert_eq!(usize::try_from(CAP).unwrap(), PEN_CONTACT_BACKLOG_CAP);
    }

    fn pen(x: i64, touching: bool, coalescable: bool) -> Value {
        json!({
            "type": "region_pen_event",
            "region_generation": 3,
            "region_id": 1,
            "logical_x": x,
            "logical_y": 0,
            "pressure": 0.5,
            "tool": "tip",
            "in_proximity": true,
            "touching": touching,
            "buttons": 0,
            "sequence": x,
            "coalescable": coalescable,
        })
    }

    #[test]
    fn pen_messages_are_classed_by_contact_and_coalescable() {
        assert_eq!(
            InputRecordClass::of_message(&pen(1, false, true)),
            InputRecordClass::PenHoverMotion
        );
        assert_eq!(
            InputRecordClass::of_message(&pen(1, true, true)),
            InputRecordClass::PenContactMotion
        );
        assert_eq!(
            InputRecordClass::of_message(&pen(1, true, false)),
            InputRecordClass::Edge
        );
        let mut out_of_proximity = pen(1, false, true);
        out_of_proximity["in_proximity"] = json!(false);
        assert_eq!(
            InputRecordClass::of_message(&out_of_proximity),
            InputRecordClass::Edge
        );
        assert_eq!(
            InputRecordClass::of_message(&json!({"type": "pen_event", "touching": true})),
            InputRecordClass::Edge
        );
        assert_eq!(
            InputRecordClass::of_message(&json!({
                "type": "pen_event", "in_proximity": true, "touching": false, "coalescable": true
            })),
            InputRecordClass::PenHoverMotion
        );
    }

    #[test]
    fn hovering_pen_samples_coalesce_only_behind_the_same_stroke_state() {
        let mut outbox = InputLaneOutbox::default();
        outbox.push(pen(1, false, false));
        outbox.push(pen(2, false, true));
        outbox.push(pen(3, false, true));
        let mut pressed_button = pen(4, false, true);
        pressed_button["buttons"] = json!(1);
        outbox.push(pressed_button);
        let mut other_region = pen(5, false, true);
        other_region["region_id"] = json!(2);
        outbox.push(other_region);
        let sent = drain(&mut outbox);
        let xs: Vec<i64> = sent
            .iter()
            .map(|m| m["logical_x"].as_i64().unwrap())
            .collect();
        assert_eq!(xs, vec![1, 3, 4, 5]);
        assert_eq!(outbox.coalesced(), 1);
    }

    #[test]
    fn contact_pen_samples_are_never_coalesced_below_the_cap() {
        let mut outbox = InputLaneOutbox::default();
        outbox.push(pen(0, true, false));
        for x in 1..=CAP {
            outbox.push(pen(x, true, true));
        }
        assert_eq!(outbox.len(), PEN_CONTACT_BACKLOG_CAP + 1);
        assert_eq!(outbox.coalesced(), 0);
        assert_eq!(outbox.pen_contact_decimated(), 0);
        let sent = drain(&mut outbox);
        let xs: Vec<i64> = sent
            .iter()
            .map(|m| m["logical_x"].as_i64().unwrap())
            .collect();
        assert_eq!(xs, (0..=CAP).collect::<Vec<_>>());
    }

    #[test]
    fn a_contact_backlog_above_the_cap_folds_the_oldest_pair_and_counts_it() {
        let mut outbox = InputLaneOutbox::default();
        outbox.push(pen(0, true, false));
        let extra = 10i64;
        for x in 1..=CAP + extra {
            outbox.push(pen(x, true, true));
        }
        outbox.push(json!({"type": "key_event", "pressed": true}));
        assert_eq!(outbox.pen_contact_decimated(), 10);
        let sent = drain(&mut outbox);
        // The touch-down edge and the key edge are intact; the newest ink
        // survives; only the oldest contact samples were folded.
        assert_eq!(sent.first().unwrap()["logical_x"], json!(0));
        assert_eq!(sent.last().unwrap()["type"], json!("key_event"));
        let xs: Vec<i64> = sent[1..sent.len() - 1]
            .iter()
            .map(|m| m["logical_x"].as_i64().unwrap())
            .collect();
        assert_eq!(xs.len(), PEN_CONTACT_BACKLOG_CAP);
        assert_eq!(*xs.first().unwrap(), extra + 1);
        assert_eq!(*xs.last().unwrap(), CAP + extra);
    }

    #[test]
    fn draining_releases_contact_backlog_room() {
        let mut outbox = InputLaneOutbox::default();
        for round in 0..4i64 {
            for x in 0..CAP {
                outbox.push(pen(round * 1000 + x, true, true));
            }
            drain(&mut outbox);
        }
        assert_eq!(outbox.pen_contact_decimated(), 0);
    }

    #[test]
    fn pen_and_pointer_records_keep_their_relative_order() {
        let mut outbox = InputLaneOutbox::default();
        outbox.push(json!({"type": "mouse_move", "x": 1}));
        outbox.push(pen(1, false, true));
        outbox.push(json!({"type": "mouse_move", "x": 2}));
        outbox.push(pen(2, false, true));
        assert_eq!(outbox.len(), 4);
        assert_eq!(outbox.coalesced(), 0);
    }
}
