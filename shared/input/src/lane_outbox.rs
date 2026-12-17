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
//! The backlog itself is bounded by [`INPUT_BACKLOG_CAP`] records and
//! [`INPUT_BACKLOG_MAX_BYTES`] serialized bytes. If either budget would be
//! exceeded in the checked producer path, admission is refused and the
//! attachment owner handles the failed delivery obligation. The checked path
//! also refuses to admit behind an aged record; the owner must end that
//! attachment rather than silently lose an accepted edge. The older `push`
//! path keeps its existing count and age-reset behaviour. When the oldest
//! has waited [`INPUT_BACKLOG_MAX_AGE`], what waits is obsolete: replaying it would act on a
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
use std::io::{self, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arcen_protocol::messages::{
    KeyResetModifiersMsg, MOUSE_MOVE_RELATIVE, MouseMoveRelativeMsg, REGION_PEN_EVENT,
    REGION_POINTER_BUTTON, REGION_POINTER_ENTER, REGION_POINTER_LEAVE, REGION_POINTER_MOTION,
    REGION_POINTER_SCROLL, RELEASE_ALL_HELD_INPUT_REASON, RegionPenEventMsg,
    RegionPointerButtonMsg, RegionPointerEnterMsg, RegionPointerLeaveMsg, RegionPointerMotionMsg,
    RegionPointerScrollMsg,
};
use serde::Deserialize;
use serde_json::Value;

use crate::region_state::{RegionInputEvent, RegionLogicalPosition};
use crate::region_wire::{RegionInputWireMessage, RegionInputWireRef};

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

/// Maximum size of one input text frame, including the five-byte session
/// record prefix. Matches the default input lane's 64 KiB frame limit.
pub const INPUT_RECORD_MAX_BYTES: usize = 64 * 1024;
/// Maximum serialized input retained before the lane writer accepts it.
/// Eight maximum-size input frames or 512 ordinary edges, whichever fills first.
pub const INPUT_BACKLOG_MAX_BYTES: usize = 8 * INPUT_RECORD_MAX_BYTES;

const SESSION_TEXT_OVERHEAD: usize = 5;
const PEN_EVENT: &str = "pen_event";

/// The result of admitting one input record into the bounded outbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputAdmission {
    /// Appended without changing earlier records.
    Queued,
    /// Folded with the trailing motion; its original enqueue time survives.
    Coalesced,
}

/// An input record that was not admitted. A rejected edge must never be
/// retried behind newer input: end the attachment through its cleanup path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputRejection {
    /// The record cannot fit in one transport input frame. `bytes` is at least
    /// `max + 1`; counting stops at that bound without buffering the rest.
    Oversize { bytes: usize, max: usize },
    /// Retaining it would exceed the producer's record or byte budget.
    Capacity { records: usize, bytes: usize },
    /// An accepted record has aged out. End its attachment without replaying it.
    Stale { age: Duration },
    /// The input could not be encoded as JSON or its region DTO is invalid.
    Malformed,
}

struct FrameSize {
    bytes: usize,
}

impl Write for FrameSize {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > INPUT_RECORD_MAX_BYTES.saturating_sub(self.bytes) {
            self.bytes = INPUT_RECORD_MAX_BYTES + 1;
            return Err(io::Error::other("input frame exceeds maximum size"));
        }
        self.bytes += data.len();
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Checks a JSON input record against the transport frame limit without
/// allocating an encoded copy; includes the session record's framing bytes.
///
/// # Errors
///
/// Oversize or malformed JSON is refused before it can enter any queue.
pub fn checked_input_frame_bytes(message: &Value) -> Result<usize, InputRejection> {
    let mut counter = FrameSize {
        bytes: SESSION_TEXT_OVERHEAD,
    };
    match serde_json::to_writer(&mut counter, message) {
        Ok(()) => Ok(counter.bytes),
        Err(_) if counter.bytes > INPUT_RECORD_MAX_BYTES => Err(InputRejection::Oversize {
            bytes: counter.bytes,
            max: INPUT_RECORD_MAX_BYTES,
        }),
        Err(_) => Err(InputRejection::Malformed),
    }
}

fn record_bytes(message: &Value) -> Result<usize, InputRejection> {
    checked_input_frame_bytes(message)
}

/// One immutable, already-checked input record and its exact original frame
/// charge. The private charge cannot be paired with another caller's value.
pub struct CheckedInputMessage {
    message: Arc<Value>,
    bytes: usize,
}

impl std::fmt::Debug for CheckedInputMessage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CheckedInputMessage")
            .field("bytes", &self.bytes)
            .finish_non_exhaustive()
    }
}

impl CheckedInputMessage {
    /// Validates the value once at producer admission without an encoded copy.
    ///
    /// # Errors
    ///
    /// The frame is oversized or its JSON cannot be encoded.
    pub fn new(message: Arc<Value>) -> Result<Self, InputRejection> {
        let bytes = checked_input_frame_bytes(&message)?;
        Ok(Self { message, bytes })
    }

    #[must_use]
    pub const fn bytes(&self) -> usize {
        self.bytes
    }

    /// The immutable value's input class, for admission and recovery policy.
    #[must_use]
    pub fn class(&self) -> InputRecordClass {
        InputRecordClass::of_message(&self.message)
    }

    fn into_value(self) -> Value {
        Arc::try_unwrap(self.message).unwrap_or_else(|message| (*message).clone())
    }
}

#[derive(Debug, Clone)]
struct PendingInput {
    message: Value,
    class: InputRecordClass,
    queued: Instant,
    bytes: usize,
}

impl PendingInput {
    fn new(message: Value, bytes: usize, queued: Instant) -> Self {
        let class = InputRecordClass::of_message(&message);
        Self {
            message,
            class,
            queued,
            bytes,
        }
    }
}

enum MotionMerge {
    Replace,
    Relative(Value, usize),
}

struct PreparedInput {
    record: PendingInput,
    enter: Option<PendingInput>,
    merge: Option<MotionMerge>,
}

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

fn region_event(message: &Value) -> Option<(RegionInputEvent, u64)> {
    macro_rules! decode {
        ($ty:ty, $variant:ident) => {{
            let wire = <$ty>::deserialize(message).ok()?;
            let borrowed = RegionInputWireRef::$variant(&wire);
            Some((borrowed.decode().ok()?, borrowed.metadata().timestamp_ns))
        }};
    }
    match message.get("type").and_then(Value::as_str) {
        Some(REGION_POINTER_ENTER) => decode!(RegionPointerEnterMsg, PointerEnter),
        Some(REGION_POINTER_LEAVE) => decode!(RegionPointerLeaveMsg, PointerLeave),
        Some(REGION_POINTER_MOTION) => decode!(RegionPointerMotionMsg, PointerMotion),
        Some(REGION_POINTER_BUTTON) => decode!(RegionPointerButtonMsg, PointerButton),
        Some(REGION_POINTER_SCROLL) => decode!(RegionPointerScrollMsg, PointerScroll),
        Some(REGION_PEN_EVENT) => decode!(RegionPenEventMsg, Pen),
        _ => None,
    }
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
    pending: VecDeque<PendingInput>,
    pending_bytes: usize,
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
    /// first or after (see the module docs); an admissible newest message
    /// survives the reset. New producers must use [`Self::try_push_at`] or
    /// [`Self::try_push_checked_at`] so overload cannot look like delivery.
    pub fn push_at(&mut self, message: Value, now: Instant) {
        let resets_before = self.backlog_resets;
        self.expire_at(now);
        let Ok(prepared) = self.prepare(message, now, false, None) else {
            if self.backlog_resets == resets_before {
                self.reset_backlog(now);
            }
            return;
        };
        self.commit(prepared);
        if self.pending.len() > INPUT_BACKLOG_CAP || self.pending_bytes > INPUT_BACKLOG_MAX_BYTES {
            if let Some(newest) = self.pending.pop_back() {
                self.pending_bytes -= newest.bytes;
                self.reset_backlog(now);
                let (enter, message) =
                    self.reenter_before(newest.message, self.region_sequence_floor);
                if let Some(enter) = enter
                    && let Ok(bytes) = record_bytes(&enter)
                {
                    self.append(PendingInput::new(enter, bytes, newest.queued));
                }
                let charge = if newest.class == InputRecordClass::RegionMotion
                    && message.get("type").and_then(Value::as_str) == Some(REGION_POINTER_ENTER)
                {
                    record_bytes(&message)
                } else {
                    Ok(newest.bytes)
                };
                if let Ok(bytes) = charge {
                    self.append(PendingInput::new(message, bytes, newest.queued));
                }
            }
        }
    }

    /// Admits from the producer, before any unbounded channel or lane-opening
    /// wait. Never awaits or silently drops a record. Share this one outbox
    /// between the input producer and lane worker; the worker uses `front`
    /// and `pop_front` only after a successful transport `try_send`.
    ///
    /// # Errors
    ///
    /// Oversize or malformed region records, records that exceed the remaining
    /// byte or count budget, and records behind an aged accepted record are
    /// rejected without enqueueing. In particular, a full queue does not
    /// claim that a release or other edge was accepted.
    pub fn try_push(&mut self, message: Value) -> Result<InputAdmission, InputRejection> {
        self.try_push_at(message, Instant::now())
    }

    /// [`Self::try_push`] with a caller-supplied admission time for testing.
    ///
    /// # Errors
    ///
    /// Returns [`InputRejection`] for a record that exceeds the frame size,
    /// cannot fit the currently retained record/byte budget, has malformed
    /// region fields, or would follow an accepted record older than
    /// [`INPUT_BACKLOG_MAX_AGE`].
    pub fn try_push_at(
        &mut self,
        message: Value,
        now: Instant,
    ) -> Result<InputAdmission, InputRejection> {
        self.try_push_with_charge_at(message, now, None)
    }

    /// Consumes the value already checked at callback admission. Its opaque
    /// charge is reused unless region focus transforms the record.
    ///
    /// # Errors
    ///
    /// The record no longer fits, is stale, or fails region validation.
    pub fn try_push_checked_at(
        &mut self,
        message: CheckedInputMessage,
        now: Instant,
    ) -> Result<InputAdmission, InputRejection> {
        let bytes = message.bytes;
        self.try_push_with_charge_at(message.into_value(), now, Some(bytes))
    }

    fn try_push_with_charge_at(
        &mut self,
        message: Value,
        now: Instant,
        validated_bytes: Option<usize>,
    ) -> Result<InputAdmission, InputRejection> {
        if let Some(age) = self
            .oldest_age_at(now)
            .filter(|age| *age > INPUT_BACKLOG_MAX_AGE)
        {
            return Err(InputRejection::Stale { age });
        }
        let old_focus = (
            self.region_focus,
            self.region_reenter_pending,
            self.region_sequence_floor,
            self.region_sequence,
        );
        let prepared = self.prepare(message, now, true, validated_bytes)?;
        let (next_records, next_bytes) = self.proposed_charge(&prepared);
        if next_records > INPUT_BACKLOG_CAP || next_bytes > INPUT_BACKLOG_MAX_BYTES {
            self.restore_focus(old_focus);
            return Err(InputRejection::Capacity {
                records: next_records,
                bytes: next_bytes,
            });
        }
        Ok(self.commit(prepared))
    }

    fn prepare(
        &mut self,
        message: Value,
        now: Instant,
        checked: bool,
        validated_bytes: Option<usize>,
    ) -> Result<PreparedInput, InputRejection> {
        let old_focus = (
            self.region_focus,
            self.region_reenter_pending,
            self.region_sequence_floor,
            self.region_sequence,
        );
        let was_region_motion =
            message.get("type").and_then(Value::as_str) == Some(REGION_POINTER_MOTION);
        let (enter, message) = self.follow_region_focus(message, checked)?;
        let result = (|| {
            let rewritten_as_enter = was_region_motion
                && message.get("type").and_then(Value::as_str) == Some(REGION_POINTER_ENTER);
            let bytes = if rewritten_as_enter {
                record_bytes(&message)?
            } else {
                validated_bytes.map_or_else(|| record_bytes(&message), Ok)?
            };
            let record = PendingInput::new(message, bytes, now);
            let enter = enter
                .map(|value| record_bytes(&value).map(|bytes| PendingInput::new(value, bytes, now)))
                .transpose()?;
            let merge = if enter.is_none() {
                self.pending
                    .back()
                    .filter(|last| last.class == record.class)
                    .map(|last| plan_motion_merge(&last.message, &record.message, record.class))
                    .transpose()?
                    .flatten()
            } else {
                None
            };
            Ok(PreparedInput {
                record,
                enter,
                merge,
            })
        })();
        if result.is_err() {
            self.restore_focus(old_focus);
        }
        result
    }

    fn proposed_charge(&self, prepared: &PreparedInput) -> (usize, usize) {
        let mut records = self.pending.len() + 1 + usize::from(prepared.enter.is_some());
        let mut bytes = self.pending_bytes
            + prepared.record.bytes
            + prepared.enter.as_ref().map_or(0, |enter| enter.bytes);
        if let (Some(merge), Some(last)) = (&prepared.merge, self.pending.back()) {
            records -= 1;
            bytes = bytes - last.bytes - prepared.record.bytes
                + match merge {
                    MotionMerge::Replace => prepared.record.bytes,
                    MotionMerge::Relative(_, size) => *size,
                };
        }
        (records, bytes)
    }

    fn commit(&mut self, prepared: PreparedInput) -> InputAdmission {
        if let Some(enter) = prepared.enter {
            self.append(enter);
        }
        let record = prepared.record;
        if let (Some(merge), Some(last)) = (prepared.merge, self.pending.back_mut()) {
            let (message, bytes) = match merge {
                MotionMerge::Replace => (record.message, record.bytes),
                MotionMerge::Relative(message, bytes) => (message, bytes),
            };
            self.pending_bytes = self.pending_bytes - last.bytes + bytes;
            last.message = message;
            last.bytes = bytes;
            self.coalesced = self.coalesced.saturating_add(1);
            InputAdmission::Coalesced
        } else {
            self.append(record);
            InputAdmission::Queued
        }
    }

    fn append(&mut self, record: PendingInput) {
        self.pending_bytes += record.bytes;
        let contact = record.class == InputRecordClass::PenContactMotion;
        self.pending.push_back(record);
        if contact {
            self.pen_contact_pending += 1;
            if self.pen_contact_pending > PEN_CONTACT_BACKLOG_CAP {
                self.fold_oldest_contact_pair();
            }
        }
    }

    /// Age of the oldest record retained by the producer. The worker must
    /// check this before handing accepted records to transport, even when
    /// no new input arrives; stale records require an attachment failure.
    #[must_use]
    pub fn oldest_age_at(&self, now: Instant) -> Option<Duration> {
        self.pending
            .front()
            .map(|record| now.saturating_duration_since(record.queued))
    }

    /// Resets the backlog when its oldest record has waited longer than
    /// [`INPUT_BACKLOG_MAX_AGE`]. The input owner calls it before sending.
    pub fn expire(&mut self) {
        self.expire_at(Instant::now());
    }

    /// [`Self::expire`] at `now`.
    pub fn expire_at(&mut self, now: Instant) {
        let obsolete = self.pending.front().is_some_and(|record| {
            now.saturating_duration_since(record.queued) > INPUT_BACKLOG_MAX_AGE
        });
        if obsolete {
            self.reset_backlog(now);
        }
    }

    /// Replaces queued records with a host held-state release after an
    /// attachment failure. Calling this while keeping the attachment alive
    /// would break the checked producer's accepted-edge guarantee.
    pub fn reset_at(&mut self, now: Instant) {
        self.reset_backlog(now);
    }

    fn restore_focus(&mut self, state: (Option<RegionFocus>, bool, u64, u64)) {
        (
            self.region_focus,
            self.region_reenter_pending,
            self.region_sequence_floor,
            self.region_sequence,
        ) = state;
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
            .find(|record| is_region_record(&record.message))
            .and_then(|record| record.message.get("sequence").and_then(Value::as_u64));
        self.pending.clear();
        self.pending_bytes = 0;
        self.pen_contact_pending = 0;
        self.backlog_resets = self.backlog_resets.saturating_add(1);
        self.backlog_discarded = self
            .backlog_discarded
            .saturating_add(u64::try_from(discarded).unwrap_or(u64::MAX));
        let release = KeyResetModifiersMsg {
            reason: RELEASE_ALL_HELD_INPUT_REASON.to_owned(),
            ..KeyResetModifiersMsg::default()
        };
        if let Ok(release) = serde_json::to_value(release)
            && let Ok(bytes) = record_bytes(&release)
        {
            self.append(PendingInput::new(release, bytes, now));
        }
        self.region_reenter_pending = false;
        if let Some(focus) = self.region_focus {
            match newest_region_sequence.and_then(|sequence| region_enter(focus, sequence)) {
                Some(enter) => {
                    if let Ok(bytes) = record_bytes(&enter) {
                        self.append(PendingInput::new(enter, bytes, now));
                    }
                }
                None => self.region_reenter_pending = true,
            }
        }
    }

    /// Follows the sender's region focus through `message` and, when a
    /// reset is waiting for an enter, enters with it ([`Self::reenter_before`]).
    /// Returns the enter to send first, if any, and the record.
    fn follow_region_focus(
        &mut self,
        message: Value,
        checked: bool,
    ) -> Result<(Option<Value>, Value), InputRejection> {
        if !is_region_record(&message) {
            return Ok((None, message));
        }
        let Some((event, timestamp_ns)) = region_event(&message) else {
            return if checked {
                Err(InputRejection::Malformed)
            } else {
                Ok((None, message))
            };
        };
        self.region_focus = region_focus_after(self.region_focus, event, timestamp_ns);
        self.region_sequence_floor = self.region_sequence;
        self.region_sequence = self.region_sequence.max(event.sequence());
        if matches!(
            event,
            RegionInputEvent::PointerEnter { .. } | RegionInputEvent::PointerLeave { .. }
        ) {
            self.region_reenter_pending = false;
        }
        Ok(self.reenter_before(message, self.region_sequence_floor))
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

    /// Folds the oldest adjacent pair of contact samples from the same
    /// stroke, keeping the newer one.
    fn fold_oldest_contact_pair(&mut self) {
        let pair = (1..self.pending.len()).find(|&index| {
            let older = &self.pending[index - 1];
            let newer = &self.pending[index];
            older.class == InputRecordClass::PenContactMotion
                && newer.class == InputRecordClass::PenContactMotion
                && same_pen_stroke(&older.message, &newer.message)
        });
        if let Some(index) = pair {
            if let Some(older) = self.pending.remove(index - 1) {
                self.pending_bytes -= older.bytes;
                self.pending[index - 1].queued = older.queued;
            }
            self.pen_contact_pending -= 1;
            self.pen_contact_decimated = self.pen_contact_decimated.saturating_add(1);
        }
    }

    /// The next message to send.
    #[must_use]
    pub fn front(&self) -> Option<&Value> {
        self.pending.front().map(|record| &record.message)
    }

    /// Removes the message just sent.
    pub fn pop_front(&mut self) -> Option<Value> {
        let record = self.pending.pop_front()?;
        self.pending_bytes -= record.bytes;
        if record.class == InputRecordClass::PenContactMotion {
            self.pen_contact_pending -= 1;
        }
        Some(record.message)
    }

    /// Messages waiting.
    #[must_use]
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// Bytes retained as session text frames, including their framing.
    #[must_use]
    pub const fn bytes(&self) -> usize {
        self.pending_bytes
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

fn plan_motion_merge(
    older: &Value,
    newer: &Value,
    class: InputRecordClass,
) -> Result<Option<MotionMerge>, InputRejection> {
    match class {
        InputRecordClass::AbsoluteMotion | InputRecordClass::RegionMotion => {
            Ok(Some(MotionMerge::Replace))
        }
        InputRecordClass::RelativeMotion => sum_relative(older, newer)
            .map(|message| record_bytes(&message).map(|size| MotionMerge::Relative(message, size)))
            .transpose(),
        InputRecordClass::PenHoverMotion if same_pen_stroke(older, newer) => {
            Ok(Some(MotionMerge::Replace))
        }
        InputRecordClass::PenHoverMotion
        | InputRecordClass::PenContactMotion
        | InputRecordClass::Edge => Ok(None),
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
    let older = MouseMoveRelativeMsg::deserialize(older).ok()?;
    let newer = MouseMoveRelativeMsg::deserialize(newer).ok()?;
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
    use crate::PenTool;
    use crate::region_state::RegionPenSample;
    use arcen_media::{LogicalPoint, RegionGeneration, RegionId};
    use arcen_protocol::lanes::SessionRecord;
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

    fn region_enter_record(sequence: u64) -> Value {
        RegionInputWireMessage::encode(
            RegionInputEvent::PointerEnter {
                generation: RegionGeneration::new(1).unwrap(),
                position: RegionLogicalPosition {
                    region_id: RegionId::new(1).unwrap(),
                    point: LogicalPoint::new(120, 240),
                },
                sequence,
            },
            1,
            false,
        )
        .to_json_value()
        .unwrap()
    }

    fn region_motion_record(sequence: u64) -> Value {
        RegionInputWireMessage::encode(
            RegionInputEvent::PointerMotion {
                generation: RegionGeneration::new(1).unwrap(),
                position: RegionLogicalPosition {
                    region_id: RegionId::new(1).unwrap(),
                    point: LogicalPoint::new(120, 240),
                },
                sequence,
            },
            1,
            false,
        )
        .to_json_value()
        .unwrap()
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
    fn checked_admission_preserves_edges_and_rejects_full_without_claiming_delivery() {
        let mut outbox = InputLaneOutbox::default();
        let now = Instant::now();
        for index in 0..INPUT_BACKLOG_CAP {
            assert_eq!(
                outbox.try_push_at(key(u32::try_from(index).unwrap(), true), now),
                Ok(InputAdmission::Queued)
            );
        }
        let before = outbox.bytes();
        assert!(matches!(
            outbox.try_push_at(key(900, false), now),
            Err(InputRejection::Capacity { records, .. }) if records == INPUT_BACKLOG_CAP + 1
        ));
        assert_eq!(outbox.len(), INPUT_BACKLOG_CAP);
        assert_eq!(outbox.bytes(), before);
        assert_eq!(outbox.backlog_resets(), 0);
        assert_eq!(outbox.pop_front(), Some(key(0, true)));
        assert_eq!(
            outbox.try_push_at(key(900, false), now),
            Ok(InputAdmission::Queued)
        );
        let sent = drain(&mut outbox);
        assert_eq!(sent.first(), Some(&key(1, true)));
        assert_eq!(sent.last(), Some(&key(900, false)));
    }

    #[test]
    fn checked_admission_charges_bytes_and_releases_capacity_on_dequeue() {
        let mut outbox = InputLaneOutbox::default();
        let now = Instant::now();
        let payload = json!({"type": "text_commit", "text": "x".repeat(12 * 1024)});
        let size = record_bytes(&payload).unwrap();
        while outbox.bytes() + size <= INPUT_BACKLOG_MAX_BYTES {
            assert_eq!(
                outbox.try_push_at(payload.clone(), now),
                Ok(InputAdmission::Queued)
            );
        }
        let before = (outbox.len(), outbox.bytes());
        assert!(before.0 < INPUT_BACKLOG_CAP);
        assert!(matches!(
            outbox.try_push_at(payload.clone(), now),
            Err(InputRejection::Capacity { bytes, .. }) if bytes > INPUT_BACKLOG_MAX_BYTES
        ));
        assert_eq!((outbox.len(), outbox.bytes()), before);
        outbox.pop_front();
        assert_eq!(outbox.bytes(), before.1 - size);
        assert_eq!(outbox.try_push_at(payload, now), Ok(InputAdmission::Queued));
    }

    #[test]
    fn a_full_byte_budget_can_coalesce_motion_then_admit_an_edge() {
        let mut outbox = InputLaneOutbox::default();
        let now = Instant::now();
        let text_overhead = record_bytes(&json!({"type": "text_commit", "text": ""})).unwrap();
        let text = json!({
            "type": "text_commit", "text": "x".repeat(INPUT_RECORD_MAX_BYTES - text_overhead)
        });
        for _ in 0..7 {
            outbox.try_push_at(text.clone(), now).unwrap();
        }
        let room = INPUT_BACKLOG_MAX_BYTES - outbox.bytes();
        let motion_overhead = record_bytes(&json!({"type": "mouse_move", "x": ""})).unwrap();
        let large_motion = json!({"type": "mouse_move", "x": "x".repeat(room - motion_overhead)});
        assert_eq!(record_bytes(&large_motion), Ok(room));
        outbox.try_push_at(large_motion, now).unwrap();
        assert_eq!(outbox.bytes(), INPUT_BACKLOG_MAX_BYTES);
        assert!(matches!(
            outbox.try_push_at(key(1, true), now),
            Err(InputRejection::Capacity { .. })
        ));
        assert_eq!(
            outbox.try_push_at(json!({"type": "mouse_move", "x": 1}), now),
            Ok(InputAdmission::Coalesced)
        );
        assert!(outbox.bytes() < INPUT_BACKLOG_MAX_BYTES);
        assert_eq!(
            outbox.try_push_at(key(1, true), now),
            Ok(InputAdmission::Queued)
        );
        let sent = drain(&mut outbox);
        assert_eq!(sent.len(), 9);
        assert_eq!(sent[7]["x"], 1);
        assert_eq!(sent[8], key(1, true));
    }

    #[test]
    fn oversize_is_refused_even_when_the_outbox_is_empty() {
        let mut outbox = InputLaneOutbox::default();
        let message = json!({"type": "text_commit", "text": "x".repeat(INPUT_RECORD_MAX_BYTES)});
        assert!(matches!(
            outbox.try_push(message),
            Err(InputRejection::Oversize { bytes, max })
                if bytes > max && max == INPUT_RECORD_MAX_BYTES
        ));
        assert_eq!((outbox.len(), outbox.bytes()), (0, 0));
    }

    #[test]
    fn escaped_json_is_charged_as_the_exact_wire_record_and_stops_at_the_frame_bound() {
        let mut outbox = InputLaneOutbox::default();
        let message = json!({"type": "text_commit", "text": "\"\\\u{0001}".repeat(200)});
        let expected = SessionRecord::Text(message.to_string()).encode().len();
        assert_eq!(outbox.try_push(message), Ok(InputAdmission::Queued));
        assert_eq!(outbox.bytes(), expected);
        let oversized = json!({"type": "text_commit", "text": "\"".repeat(INPUT_RECORD_MAX_BYTES)});
        assert_eq!(
            outbox.try_push(oversized),
            Err(InputRejection::Oversize {
                bytes: INPUT_RECORD_MAX_BYTES + 1,
                max: INPUT_RECORD_MAX_BYTES,
            })
        );
        assert_eq!(outbox.bytes(), expected);
    }

    #[test]
    fn malformed_and_oversize_region_input_leave_focus_and_pending_edges_untouched() {
        let mut outbox = InputLaneOutbox::default();
        let now = Instant::now();
        assert_eq!(
            outbox.try_push_at(key(7, true), now),
            Ok(InputAdmission::Queued)
        );
        let before = outbox.bytes();
        let mut malformed = region_enter_record(1);
        malformed["logical_x"] = json!("invalid");
        assert_eq!(
            outbox.try_push_at(malformed, now),
            Err(InputRejection::Malformed)
        );
        let mut oversized = region_enter_record(2);
        oversized["extra"] = json!("x".repeat(INPUT_RECORD_MAX_BYTES));
        assert!(matches!(
            outbox.try_push_at(oversized, now),
            Err(InputRejection::Oversize { .. })
        ));
        assert_eq!(outbox.bytes(), before);
        assert_eq!(outbox.front(), Some(&key(7, true)));
        outbox.reset_at(now);
        assert_eq!(drain(&mut outbox).len(), 1);
    }

    #[test]
    fn relative_coalescing_charges_the_replacement_and_pop_releases_exact_bytes() {
        let mut outbox = InputLaneOutbox::default();
        let mut older = relative(3, -1, 1);
        older["ignored"] = json!("x".repeat(300));
        outbox.try_push(older).unwrap();
        let first_charge = outbox.bytes();
        assert_eq!(
            outbox.try_push(relative(4, 2, 2)),
            Ok(InputAdmission::Coalesced)
        );
        let merged = outbox.front().unwrap();
        let expected = SessionRecord::Text(merged.to_string()).encode().len();
        assert!(expected < first_charge);
        assert_eq!(outbox.bytes(), expected);
        outbox.pop_front();
        assert_eq!(outbox.bytes(), 0);
    }

    #[test]
    fn replacing_motion_keeps_its_original_age_and_exact_charge() {
        let mut outbox = InputLaneOutbox::default();
        let start = Instant::now();
        assert_eq!(
            outbox.try_push_at(json!({"type": "mouse_move", "x": "x".repeat(100)}), start),
            Ok(InputAdmission::Queued)
        );
        let old_charge = outbox.bytes();
        let newer = json!({"type": "mouse_move", "x": 1});
        assert_eq!(
            outbox.try_push_at(newer, start + Duration::from_secs(1)),
            Ok(InputAdmission::Coalesced)
        );
        assert!(outbox.bytes() < old_charge);
        assert_eq!(
            outbox.bytes(),
            record_bytes(outbox.front().unwrap()).unwrap()
        );
        assert!(matches!(
            outbox.try_push_at(
                key(5, true),
                start + INPUT_BACKLOG_MAX_AGE + Duration::from_millis(1)
            ),
            Err(InputRejection::Stale { .. })
        ));
        assert_eq!(outbox.backlog_resets(), 0);
        assert_eq!(outbox.len(), 1);
    }

    #[test]
    fn checked_expiry_refuses_new_input_without_discarding_an_accepted_edge() {
        let mut outbox = InputLaneOutbox::default();
        let start = Instant::now();
        assert_eq!(
            outbox.try_push_at(key(30, true), start),
            Ok(InputAdmission::Queued)
        );
        let overdue = start + INPUT_BACKLOG_MAX_AGE + Duration::from_nanos(1);
        assert!(matches!(
            outbox.try_push_at(
                key(31, false),
                overdue
            ),
            Err(InputRejection::Stale { age }) if age > INPUT_BACKLOG_MAX_AGE
        ));
        assert_eq!(
            outbox.oldest_age_at(overdue),
            Some(INPUT_BACKLOG_MAX_AGE + Duration::from_nanos(1))
        );
        assert_eq!(outbox.front(), Some(&key(30, true)));
        assert_eq!(outbox.backlog_resets(), 0);
        // Only an explicit failure/teardown may now replace the obligation
        // with a release; the rejected key release was never accepted.
        outbox.reset_at(overdue);
        let sent = drain(&mut outbox);
        assert_eq!(sent.len(), 1);
        assert!(is_release_all(&sent[0]));
        assert_eq!(outbox.bytes(), 0);
    }

    #[test]
    fn checked_relative_overflow_is_not_mislabeled_as_coalesced() {
        let mut outbox = InputLaneOutbox::default();
        let now = Instant::now();
        outbox.try_push_at(relative(i32::MAX, 1, 1), now).unwrap();
        assert_eq!(
            outbox.try_push_at(relative(1, 2, 2), now),
            Ok(InputAdmission::Queued)
        );
        assert_eq!(
            drain(&mut outbox),
            vec![relative(i32::MAX, 1, 1), relative(1, 2, 2)]
        );
    }

    #[test]
    fn explicit_reset_on_lane_replacement_forgets_stale_input() {
        let mut outbox = InputLaneOutbox::default();
        let now = Instant::now();
        outbox.try_push_at(key(30, true), now).unwrap();
        outbox.reset_at(now + Duration::from_millis(1));
        assert_eq!(outbox.backlog_discarded(), 1);
        assert_eq!(drain(&mut outbox).len(), 1);
        assert_eq!((outbox.len(), outbox.bytes()), (0, 0));
    }

    #[test]
    fn rejected_region_enter_does_not_change_reset_focus() {
        let mut outbox = InputLaneOutbox::default();
        let now = Instant::now();
        for index in 0..INPUT_BACKLOG_CAP {
            outbox
                .try_push_at(key(u32::try_from(index).unwrap(), true), now)
                .unwrap();
        }
        assert!(matches!(
            outbox.try_push_at(region_enter_record(1), now),
            Err(InputRejection::Capacity { .. })
        ));
        outbox.reset_at(now);
        assert_eq!(drain(&mut outbox).len(), 1);
    }

    #[test]
    fn accepted_region_focus_is_reentered_after_lane_reset_in_order() {
        let mut outbox = InputLaneOutbox::default();
        let now = Instant::now();
        assert_eq!(
            outbox.try_push_at(region_enter_record(1), now),
            Ok(InputAdmission::Queued)
        );
        outbox.reset_at(now);
        let sent = drain(&mut outbox);
        assert_eq!(sent.len(), 2);
        assert!(is_release_all(&sent[0]));
        assert_eq!(sent[1]["type"], REGION_POINTER_ENTER);
        assert_eq!(sent[1]["sequence"], 1);
    }

    #[test]
    fn a_validated_record_reuses_its_charge_unless_focus_rewrites_it() {
        let mut outbox = InputLaneOutbox::default();
        let now = Instant::now();
        let position = json!({"type": "mouse_move", "x": 1});
        let charge = checked_input_frame_bytes(&position).unwrap();
        let checked = CheckedInputMessage::new(Arc::new(position)).unwrap();
        assert_eq!(checked.bytes(), charge);
        outbox.try_push_checked_at(checked, now).unwrap();
        assert_eq!(outbox.bytes(), charge);
        drain(&mut outbox);

        outbox.try_push_at(region_enter_record(1), now).unwrap();
        drain(&mut outbox);
        outbox.reset_at(now);
        drain(&mut outbox);
        let motion = region_motion_record(2);
        let original_charge = checked_input_frame_bytes(&motion).unwrap();
        outbox
            .try_push_checked_at(CheckedInputMessage::new(Arc::new(motion)).unwrap(), now)
            .unwrap();
        let rewritten = outbox.front().unwrap();
        assert_eq!(rewritten["type"], REGION_POINTER_ENTER);
        assert_eq!(
            outbox.bytes(),
            checked_input_frame_bytes(rewritten).unwrap()
        );
        assert_ne!(outbox.bytes(), original_charge);
    }

    #[test]
    fn decimated_contact_retains_the_older_samples_age() {
        let mut outbox = InputLaneOutbox::default();
        let start = Instant::now();
        for x in 0..=CAP {
            outbox
                .try_push_at(
                    pen(x, true, true),
                    start + Duration::from_millis(u64::try_from(x).unwrap()),
                )
                .unwrap();
        }
        assert_eq!(outbox.pen_contact_decimated(), 1);
        assert!(matches!(
            outbox.try_push_at(
                key(4, true),
                start + INPUT_BACKLOG_MAX_AGE + Duration::from_nanos(1)
            ),
            Err(InputRejection::Stale { .. })
        ));
        assert_eq!(outbox.backlog_resets(), 0);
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
        RegionInputWireMessage::encode(
            RegionInputEvent::Pen {
                generation: RegionGeneration::new(3).unwrap(),
                sample: RegionPenSample {
                    position: RegionLogicalPosition {
                        region_id: RegionId::new(1).unwrap(),
                        point: LogicalPoint::new(x, 0),
                    },
                    pressure: 0.5,
                    tilt_x_degrees: 0.0,
                    tilt_y_degrees: 0.0,
                    rotation_degrees: 0.0,
                    tool: PenTool::Tip,
                    in_proximity: true,
                    touching,
                    buttons: 0,
                },
                sequence: u64::try_from(x).unwrap() + 1,
            },
            0,
            coalescable,
        )
        .to_json_value()
        .unwrap()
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
