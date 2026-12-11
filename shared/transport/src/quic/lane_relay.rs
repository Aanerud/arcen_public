// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Lane relay for a Pier whose session runs in another process (ADR 0014).
//!
//! The Windows Pier's broker and the macOS Pier's service own the network
//! connection; the session itself (capture, encode, injection, audio) runs in
//! a desktop agent behind one local message socket. [`PierLaneRelay`] is the
//! network half of that split: it takes every session message the agent
//! produces and puts it on its own lane, and turns every lane the Deck opens
//! back into session messages for the agent.
//!
//! - Video and audio frames go to their own writer tasks. Routing never
//!   waits: a full video backlog drops the frame, holds that monitor's
//!   video until its next keyframe and asks the agent for one
//!   (`request_full_frame`); a full audio backlog drops the frame. Neither
//!   ever falls back onto another lane, so a blocked video lane cannot hold
//!   audio, input or control behind it.
//! - Cursor messages go on the input/cursor lane, newest first: a shape the
//!   lane has no room for is replaced by the next one, never queued. Cursor
//!   image records (`CursorUpdate`, which the agent always sends with its
//!   image inline) pass through [`arcen_protocol::cursor::CursorRecordRelay`],
//!   which keeps the lane's image cache contract with the Deck: an image
//!   crosses the link once per lane, and a reopened lane gets the current
//!   cursor again.
//!   Host pointer positions (`CursorPosition`) pass through
//!   [`arcen_protocol::cursor_position::CursorPositionRelay`]: newest wins,
//!   renumbered from 1 on each lane.
//! - Clipboard, HID and USB messages go on the bulk lane through a bounded
//!   backlog; a full backlog (or a bulk lane that stays unavailable) drops
//!   and counts the message. A dropped clipboard transfer is abandoned
//!   visibly: the rest of it is dropped too and the Deck gets
//!   `clipboard_transfer_failed` on the control lane.
//! - Control messages are handed back to the caller, which sends them on the
//!   control lane exactly as before ([`RelayRoute::Control`]).
//! - Input from the Deck is forwarded in order and never dropped; the input
//!   lane's own back-pressure (and the Deck's motion coalescing) bounds it.
//!   A superseded, failed or ended input lane is followed at once by
//!   `key_reset_modifiers` (reason [`RELAY_INPUT_RELEASE_REASON`], a full
//!   release) on the same ordered channel, so the agent releases held input
//!   before anything a replacement lane carries.
//! - Microphone frames are forwarded with a bounded backlog; the agent keeps
//!   its own consent and generation, which no lane recovery touches.
//! - Exact still image (ADR 0016), only when started with
//!   [`PierLaneRelay::start_with`] for an attachment whose grant included the `refine` role: fences and
//!   barriers ride with the next video frame the relay actually sends,
//!   merged through [`RefineVideoCarry`] when frames were dropped, so a
//!   dropped frame never loses an invalidation; tiles and digests go on the
//!   refine lane through a bounded backlog. A full backlog asks the agent to
//!   start a new generation (`refine_reset`), a refine lane that cannot be
//!   opened or ends turns refinement off (`refine_control`), and neither
//!   ever ends the attachment. Without it, refinement records are dropped.
//!
//! Everything the relay needs from the caller arrives through
//! [`PierLaneRelay::route_to_deck`] and [`PierLaneRelay::next_event`]; both
//! are cancel-safe, so the caller keeps one `select!` loop over its agent
//! socket, its control lane and the relay.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use arcen_protocol::cursor::{CursorRecordRelay, PreparedRelayRecord};
use arcen_protocol::cursor_position::CursorPositionRelay;
use arcen_protocol::lanes::{
    LaneRole, SessionRecord, clipboard_transfer_sequence, is_usb_bridge_session_text,
    lane_for_binary_message, lane_for_session_text, session_text_record,
};
use arcen_protocol::messages::{
    AudioStreamReason, AudioStreamResultMsg, ClipboardTransferFailedMsg, ClipboardTransferFailure,
    KeyResetModifiersMsg, PierMicrophoneStop, RequestFullFrameMsg,
};
use arcen_protocol::refine::RefineControlMsg;
use arcen_protocol::refine::carry::RefineVideoCarry;
use arcen_protocol::wire::{FrameType, decode_microphone_frame, decode_video_header};
use bytes::Bytes;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::session_lanes::{
    LaneSenderSlot, LaneTerminal, LaneWriteOutcome, LocalLaneWriter, PeerLaneEvent, PeerLaneReader,
    session_record_bytes,
};
use super::{LaneConnection, LaneSendError};
use crate::lanes::LaneFailure;

/// Video frames waiting for the video lane beyond the lane's own queue.
/// With the lane queue this is about a third of a second at 60 fps; past
/// it the relay drops and resynchronises rather than stalling the agent.
pub const RELAY_VIDEO_BACKLOG: usize = 16;
/// Audio frames waiting for the audio lane writer.
pub const RELAY_AUDIO_BACKLOG: usize = 8;
/// Bulk messages waiting for the bulk lane.
pub const RELAY_BULK_BACKLOG: usize = 64;
/// USB bridge records (URB submits and cancels) waiting for the bulk lane,
/// in a queue of their own: a clipboard transfer can fill
/// [`RELAY_BULK_BACKLOG`], and a dropped interrupt-IN submit would leave a
/// bridged interface silent. Far more than a USB host adapter keeps
/// outstanding (one control and one interrupt transfer per interface, with
/// their cancellations).
pub const RELAY_USB_BACKLOG: usize = 256;
/// Refine-lane records (tiles, digests) waiting for the refine lane. A
/// still desktop's first pass fits; beyond it the relay drops and asks the
/// agent to start a new generation.
pub const RELAY_REFINE_BACKLOG: usize = 256;
/// Minimum spacing of the relay's own `refine_reset` requests.
const REFINE_RESET_SPACING: Duration = Duration::from_secs(1);
/// The one monitor a split Pier refines (the first slice refines a single
/// display, `arcen_media::refine::PRIMARY_MONITOR`).
const REFINED_MONITOR: u16 = 1;
/// Reason token of a relay-requested refinement restart.
pub const RELAY_REFINE_RESET_REASON: &str = "relay_refine_backlog";
/// Reason token of the restart the relay asks for when its fence carry
/// refused a record or could not keep its bound.
pub const RELAY_REFINE_CARRY_RESET_REASON: &str = "relay_refine_carry";
/// Deck input records waiting for the agent.
pub const RELAY_INPUT_BACKLOG: usize = 256;
/// Deck microphone frames waiting for the agent.
pub const RELAY_MICROPHONE_BACKLOG: usize = 16;
/// Deck bulk records waiting for the agent.
pub const RELAY_BULK_INBOUND_BACKLOG: usize = 64;
/// How long one bulk message may wait for the Deck's bulk lane.
pub const RELAY_BULK_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Minimum spacing of keyframe requests while video resynchronises.
const KEYFRAME_REQUEST_SPACING: Duration = Duration::from_millis(250);
/// How often a cursor shape waiting for input-lane room is retried.
const CURSOR_RETRY: Duration = Duration::from_millis(20);
/// Reason carried by the relay's held-input release: release everything.
pub const RELAY_INPUT_RELEASE_REASON: &str =
    arcen_protocol::messages::RELEASE_ALL_HELD_INPUT_REASON;

/// Where [`PierLaneRelay::route_to_deck`] put a session message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayRoute {
    /// A control-lane message: the caller sends it on the control lane.
    Control(SessionRecord),
    /// Queued for the named lane's writer.
    Queued(LaneRole),
    /// Dropped under the named lane's policy (full backlog, video waiting
    /// for a keyframe, disabled role, or a message no lane accepts from the
    /// Pier). Counted in [`LaneRelayStats`].
    Dropped(LaneRole),
}

/// What the relay asks of its caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneRelayEvent {
    /// Deliver to the agent, in order: Deck input, microphone and bulk
    /// records, and the relay's own `request_full_frame` and
    /// `key_reset_modifiers`.
    ToSession(SessionRecord),
    /// Send to the Deck on the control lane (audio disabled visibly,
    /// microphone stopped).
    ToDeckControl(SessionRecord),
    /// The attachment cannot continue on lanes (video or input exhausted
    /// its recovery, the attachment ended, the connection was lost). The
    /// caller ends the attachment into its reconnect policy.
    Ended(LaneTerminal),
}

/// Counters of one relay, for health snapshots and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LaneRelayStats {
    /// Video frames queued for the video lane.
    pub video_frames: u64,
    /// Video frames dropped (full backlog or waiting for a keyframe).
    pub video_dropped: u64,
    /// `request_full_frame` messages the relay sent to the agent.
    pub keyframe_requests: u64,
    /// Audio frames queued on the audio lane.
    pub audio_frames: u64,
    /// Audio frames dropped (full backlog or lane queue, disabled lane).
    pub audio_dropped: u64,
    /// Cursor shapes replaced by a newer one before the lane had room.
    pub cursor_replaced: u64,
    /// Cursor image records the lane accepted.
    pub cursor_records: u64,
    /// Cursor image records from the agent dropped as malformed.
    pub cursor_records_refused: u64,
    /// Bulk messages dropped (full backlog, lane unavailable).
    pub bulk_dropped: u64,
    /// Clipboard transfers abandoned (the Deck was told).
    pub clipboard_failed: u64,
    /// USB bridge records queued for the bulk lane.
    pub usb_records: u64,
    /// USB bridge records dropped (their own backlog full, or no bulk lane
    /// within the write timeout).
    pub usb_dropped: u64,
    /// Dropped URB submits the relay settled itself: a transport-failure
    /// completion went back to the agent, so the URB's owner answers its
    /// host instead of waiting for a completion that cannot come.
    pub usb_submits_failed: u64,
    /// Deck input records forwarded to the agent.
    pub input_records: u64,
    /// Deck microphone frames forwarded to the agent.
    pub microphone_frames: u64,
    /// Deck microphone frames dropped (full backlog).
    pub microphone_dropped: u64,
    /// Refinement records queued (fences and barriers carried with video,
    /// tiles and digests on the refine lane).
    pub refine_records: u64,
    /// Refinement records dropped (refine backlog full, or the attachment
    /// does not carry refinement).
    pub refine_dropped: u64,
}

#[derive(Default)]
struct Counters {
    video_frames: AtomicU64,
    video_dropped: AtomicU64,
    keyframe_requests: AtomicU64,
    audio_frames: AtomicU64,
    audio_dropped: AtomicU64,
    cursor_replaced: AtomicU64,
    cursor_records: AtomicU64,
    cursor_records_refused: AtomicU64,
    bulk_dropped: AtomicU64,
    clipboard_failed: AtomicU64,
    usb_records: AtomicU64,
    usb_dropped: AtomicU64,
    usb_submits_failed: AtomicU64,
    input_records: AtomicU64,
    microphone_frames: AtomicU64,
    microphone_dropped: AtomicU64,
    refine_records: AtomicU64,
    refine_dropped: AtomicU64,
}

fn bump(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

impl Counters {
    fn snapshot(&self) -> LaneRelayStats {
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        LaneRelayStats {
            video_frames: read(&self.video_frames),
            video_dropped: read(&self.video_dropped),
            keyframe_requests: read(&self.keyframe_requests),
            audio_frames: read(&self.audio_frames),
            audio_dropped: read(&self.audio_dropped),
            cursor_replaced: read(&self.cursor_replaced),
            cursor_records: read(&self.cursor_records),
            cursor_records_refused: read(&self.cursor_records_refused),
            bulk_dropped: read(&self.bulk_dropped),
            clipboard_failed: read(&self.clipboard_failed),
            usb_records: read(&self.usb_records),
            usb_dropped: read(&self.usb_dropped),
            usb_submits_failed: read(&self.usb_submits_failed),
            input_records: read(&self.input_records),
            microphone_frames: read(&self.microphone_frames),
            microphone_dropped: read(&self.microphone_dropped),
            refine_records: read(&self.refine_records),
            refine_dropped: read(&self.refine_dropped),
        }
    }
}

/// Per-monitor prediction chains the relay broke by dropping a frame.
/// A monitor in the set passes no frame until its next keyframe.
#[derive(Debug, Default)]
struct VideoResync {
    seen: HashSet<u16>,
    waiting: HashSet<u16>,
    last_request: Option<Instant>,
}

impl VideoResync {
    /// Whether a frame of `monitor` may be queued; a keyframe ends the wait.
    fn admits(&mut self, monitor: u16, keyframe: bool) -> bool {
        self.seen.insert(monitor);
        if keyframe {
            self.waiting.remove(&monitor);
            return true;
        }
        !self.waiting.contains(&monitor)
    }

    /// A frame was dropped: every chain this relay carries is broken, since
    /// the agent's keyframe request is not per monitor. Returns whether a
    /// new keyframe request is due.
    fn broke(&mut self, monitor: u16, now: Instant) -> bool {
        self.seen.insert(monitor);
        self.waiting.extend(self.seen.iter().copied());
        self.request_due(now)
    }

    /// Whether a keyframe request is due now; records it when it is.
    fn request_due(&mut self, now: Instant) -> bool {
        let due = self
            .last_request
            .is_none_or(|last| now.duration_since(last) >= KEYFRAME_REQUEST_SPACING);
        if due {
            self.last_request = Some(now);
        }
        due
    }

    /// A replacement lane starts every chain again.
    fn restart(&mut self) {
        self.waiting.extend(self.seen.iter().copied());
        self.last_request = Some(Instant::now());
    }

    #[cfg(test)]
    fn is_waiting(&self) -> bool {
        !self.waiting.is_empty()
    }
}

fn keyframe_request() -> Option<SessionRecord> {
    session_text_record(&RequestFullFrameMsg::default())
}

fn refine_control(command: &RefineControlMsg) -> Option<SessionRecord> {
    session_text_record(command)
}

/// One video frame and the refinement records that go immediately before
/// it on the video lane.
#[derive(Debug)]
struct VideoItem {
    refine: Vec<Bytes>,
    frame: Bytes,
}

/// The relay's refinement state for an attachment that carries it.
struct RelayRefine {
    lane: mpsc::Sender<Bytes>,
    carry: RefineVideoCarry,
    /// Sequence number the next video frame gets.
    next_seq: u64,
    last_reset: Option<Instant>,
}

/// Whether a desktop agent's handshake passes over a record of
/// `message_type` that this relay sends to the session on its own: a lane
/// that ends or is replaced is followed by `key_reset_modifiers`, and a
/// reopened video lane by `request_full_frame`. Either can reach the agent
/// before the Deck's `client_hello` has (the Deck left during the agent's
/// setup), and neither means anything before the agent streams: no input is
/// held yet, and the first frame is a keyframe. A handshake that refused
/// them ended the whole session.
#[must_use]
pub fn moot_before_streaming(message_type: &str) -> bool {
    message_type == arcen_protocol::messages::KEY_RESET_MODIFIERS
        || message_type == arcen_protocol::messages::REQUEST_FULL_FRAME
}

fn input_release() -> Option<SessionRecord> {
    session_text_record(&KeyResetModifiersMsg {
        reason: RELAY_INPUT_RELEASE_REASON.to_owned(),
        ..KeyResetModifiersMsg::default()
    })
}

/// The network half of a Pier whose session runs behind a local socket.
/// Dropping it aborts every lane task it started.
pub struct PierLaneRelay {
    video: mpsc::Sender<VideoItem>,
    video_released: Arc<watch::Sender<u64>>,
    audio: mpsc::Sender<Bytes>,
    bulk: mpsc::Sender<BulkRecord>,
    usb: mpsc::Sender<UsbRecord>,
    failed_clipboard: Option<u64>,
    input_slot: LaneSenderSlot,
    pending_cursor: Option<Bytes>,
    cursor_records: CursorRecordRelay,
    /// A cursor record the full lane refused, framed, kept for the retry
    /// while [`CursorRecordRelay::is_current`] holds.
    framed_cursor_record: Option<(PreparedRelayRecord, Bytes)>,
    cursor_positions: CursorPositionRelay,
    cursor_retry: tokio::time::Interval,
    resync: VideoResync,
    owed: VecDeque<LaneRelayEvent>,
    /// Answers to URB submits the full USB backlog refused, held until the
    /// backlog has room again ([`PierLaneRelay::next_event`]).
    refused_usb: VecDeque<SessionRecord>,
    events: mpsc::Receiver<TaskEvent>,
    input: mpsc::Receiver<SessionRecord>,
    microphone: mpsc::Receiver<SessionRecord>,
    bulk_in: mpsc::Receiver<SessionRecord>,
    counters: Arc<Counters>,
    tasks: Vec<JoinHandle<()>>,
    refine: Option<RelayRefine>,
    refine_meter: Arc<crate::RefineLaneMeter>,
}

impl std::fmt::Debug for PierLaneRelay {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PierLaneRelay")
            .field("stats", &self.counters.snapshot())
            .finish_non_exhaustive()
    }
}

impl Drop for PierLaneRelay {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl PierLaneRelay {
    /// Starts the relay's lane tasks. Call it after the attachment was
    /// granted ([`super::grant_attachment`]) and its `lane_attachment` sent:
    /// the video and audio lanes open as soon as their first frame arrives.
    #[must_use]
    pub fn start(lanes: &LaneConnection) -> Self {
        Self::start_with(lanes, false)
    }

    /// [`Self::start`], also carrying exact still image (ADR 0016) when
    /// `refine` is set — only for an attachment whose grant included
    /// [`LaneRole::Refine`]. The refine lane opens with the first tile.
    #[must_use]
    pub fn start_with(lanes: &LaneConnection, refine: bool) -> Self {
        let counters = Arc::new(Counters::default());
        let (video_tx, video_rx) = mpsc::channel(RELAY_VIDEO_BACKLOG);
        let video_released = Arc::new(watch::Sender::new(0));
        let (audio_tx, audio_rx) = mpsc::channel(RELAY_AUDIO_BACKLOG);
        let (bulk_tx, bulk_rx) = mpsc::channel(RELAY_BULK_BACKLOG);
        let (usb_tx, usb_rx) = mpsc::channel(RELAY_USB_BACKLOG);
        let (events_tx, events_rx) = mpsc::channel(16);
        let (input_tx, input_rx) = mpsc::channel(RELAY_INPUT_BACKLOG);
        let (microphone_tx, microphone_rx) = mpsc::channel(RELAY_MICROPHONE_BACKLOG);
        let (bulk_in_tx, bulk_in_rx) = mpsc::channel(RELAY_BULK_INBOUND_BACKLOG);
        let input_slot = LaneSenderSlot::new(LaneRole::InputCursor);
        let bulk_slot = LaneSenderSlot::new(LaneRole::BulkAux);
        let refine_meter = Arc::new(crate::RefineLaneMeter::default());
        let tasks: Vec<JoinHandle<()>> = vec![
            tokio::spawn(video_writer(
                lanes.clone(),
                video_rx,
                events_tx.clone(),
                Arc::clone(&video_released),
                Arc::clone(&refine_meter),
            )),
            tokio::spawn(audio_writer(
                lanes.clone(),
                audio_rx,
                events_tx.clone(),
                Arc::clone(&counters),
            )),
            tokio::spawn(bulk_writer(
                bulk_rx,
                usb_rx,
                bulk_slot.clone(),
                events_tx.clone(),
                Arc::clone(&counters),
            )),
            tokio::spawn(input_reader(
                lanes.clone(),
                input_slot.clone(),
                input_tx,
                events_tx.clone(),
                Arc::clone(&counters),
            )),
            tokio::spawn(microphone_reader(
                lanes.clone(),
                microphone_tx,
                events_tx.clone(),
                Arc::clone(&counters),
            )),
            tokio::spawn(bulk_reader(
                lanes.clone(),
                bulk_slot,
                bulk_in_tx,
                events_tx.clone(),
            )),
        ];
        let mut tasks = tasks;
        let refine = refine.then(|| {
            let (lane_tx, lane_rx) = mpsc::channel(RELAY_REFINE_BACKLOG);
            tasks.push(tokio::spawn(refine_writer(
                lanes.clone(),
                lane_rx,
                events_tx,
                Arc::clone(&refine_meter),
            )));
            RelayRefine {
                lane: lane_tx,
                carry: RefineVideoCarry::new(),
                next_seq: 0,
                last_reset: None,
            }
        });
        let mut cursor_retry = tokio::time::interval(CURSOR_RETRY);
        cursor_retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        Self {
            video: video_tx,
            video_released,
            audio: audio_tx,
            bulk: bulk_tx,
            usb: usb_tx,
            failed_clipboard: None,
            input_slot,
            pending_cursor: None,
            cursor_records: CursorRecordRelay::default(),
            framed_cursor_record: None,
            cursor_positions: CursorPositionRelay::default(),
            cursor_retry,
            resync: VideoResync::default(),
            owed: VecDeque::new(),
            refused_usb: VecDeque::new(),
            events: events_rx,
            input: input_rx,
            microphone: microphone_rx,
            bulk_in: bulk_in_rx,
            counters,
            tasks,
            refine,
            refine_meter,
        }
    }

    /// This attachment's refine-lane meter: the bytes refinement handed to
    /// its lane and the link budget's hold (ADR 0016 R6). The refine writer
    /// waits while it is held or video is queued.
    #[must_use]
    pub fn refine_meter(&self) -> Arc<crate::RefineLaneMeter> {
        Arc::clone(&self.refine_meter)
    }

    /// Whether this relay carries exact still image.
    #[must_use]
    pub const fn carries_refinement(&self) -> bool {
        self.refine.is_some()
    }

    /// Counters so far.
    #[must_use]
    pub fn stats(&self) -> LaneRelayStats {
        self.counters.snapshot()
    }

    /// The running count of video frames the relay is done with: sent into
    /// the video lane's queue, or dropped by the relay's own policy. A split
    /// Pier reports its growth to the agent, which keeps
    /// `arcen_media::video::RELAYED_VIDEO_FRAMES_IN_FLIGHT` frames
    /// unreleased at most, so a slow path holds video in the agent's
    /// budgeted queue rather than in [`RELAY_VIDEO_BACKLOG`].
    #[must_use]
    pub fn video_released(&self) -> watch::Receiver<u64> {
        self.video_released.subscribe()
    }

    fn release_video(&self) {
        release(&self.video_released);
    }

    /// Puts one message from the agent on its lane, without waiting.
    ///
    /// Control messages (and ping, pong and close) come back as
    /// [`RelayRoute::Control`] for the caller's control-lane socket.
    pub fn route_to_deck(&mut self, record: SessionRecord) -> RelayRoute {
        match record {
            SessionRecord::Text(text) => match lane_for_session_text(&text) {
                LaneRole::InputCursor => self.route_cursor(text),
                LaneRole::BulkAux => self.route_bulk(&SessionRecord::Text(text)),
                _ => RelayRoute::Control(SessionRecord::Text(text)),
            },
            SessionRecord::Binary(bytes) => match lane_for_binary_message(&bytes) {
                Some(LaneRole::InputCursor)
                    if bytes.first() == Some(&(FrameType::CursorUpdate as u8)) =>
                {
                    self.route_cursor_record(&bytes)
                }
                // Host pointer positions: newest wins, renumbered for the
                // lane (`CursorPositionRelay`), like cursor images.
                Some(LaneRole::InputCursor)
                    if bytes.first() == Some(&(FrameType::CursorPosition as u8)) =>
                {
                    self.route_cursor_position(&bytes)
                }
                // Fences and barriers ride with the next video frame sent.
                Some(LaneRole::Video)
                    if bytes.first() == Some(&(FrameType::RefineFence as u8))
                        || bytes.first() == Some(&(FrameType::RefineBarrier as u8)) =>
                {
                    self.route_refine_video(bytes)
                }
                // Canvas records (ADR 0028) change Deck state that later
                // records build on: a reset is their recovery point, so
                // once one is dropped its monitor passes nothing until the
                // next reset, which the agent's keyframe request starts.
                Some(LaneRole::Video) if bytes.first() == Some(&(FrameType::Canvas as u8)) => {
                    self.route_canvas(bytes)
                }
                Some(LaneRole::Video) => self.route_video(bytes),
                Some(LaneRole::AudioOutput) => self.route_audio(bytes),
                Some(LaneRole::BulkAux) => self.route_bulk(&SessionRecord::Binary(bytes)),
                // Microphone frames flow Deck to Pier only.
                Some(LaneRole::Microphone) => RelayRoute::Dropped(LaneRole::Microphone),
                // Tiles and digests, only for an attachment that carries
                // refinement (its grant included the refine role).
                Some(LaneRole::Refine) => self.route_refine_lane(bytes),
                _ => RelayRoute::Control(SessionRecord::Binary(bytes)),
            },
            other => RelayRoute::Control(other),
        }
    }

    fn route_video(&mut self, frame: Vec<u8>) -> RelayRoute {
        let Ok(header) = decode_video_header(&frame) else {
            bump(&self.counters.video_dropped);
            self.release_video();
            return RelayRoute::Dropped(LaneRole::Video);
        };
        self.queue_video(frame, header.monitor_id, header.is_keyframe())
    }

    /// A canvas record: queued like video, its reset as the keyframe. A
    /// record without a canvas prefix is dropped without breaking a chain.
    fn route_canvas(&mut self, record: Vec<u8>) -> RelayRoute {
        use arcen_protocol::canvas::{
            CANVAS_PREFIX_BYTES, CANVAS_RECORD_VERSION, CanvasRecordKind,
        };
        let kind = (record.len() >= CANVAS_PREFIX_BYTES && record[1] == CANVAS_RECORD_VERSION)
            .then(|| CanvasRecordKind::from_wire(record[2]))
            .flatten();
        let Some(kind) = kind else {
            bump(&self.counters.video_dropped);
            self.release_video();
            return RelayRoute::Dropped(LaneRole::Video);
        };
        let monitor = u16::from_be_bytes([record[4], record[5]]);
        self.queue_video(record, monitor, kind == CanvasRecordKind::Reset)
    }

    fn queue_video(&mut self, frame: Vec<u8>, monitor_id: u16, keyframe: bool) -> RelayRoute {
        // Every frame the agent sends takes a sequence number, sent or not:
        // the fences that preceded a dropped frame go with the next one.
        let seq = self.refine.as_mut().map(|refine| {
            let seq = refine.next_seq;
            refine.next_seq = refine.next_seq.wrapping_add(1);
            seq
        });
        if !self.resync.admits(monitor_id, keyframe) {
            bump(&self.counters.video_dropped);
            self.release_video();
            self.request_keyframe_if_due();
            return RelayRoute::Dropped(LaneRole::Video);
        }
        if let Ok(permit) = self.video.try_reserve() {
            let refine = match (self.refine.as_mut(), seq) {
                (Some(refine), Some(seq)) => refine
                    .carry
                    .take_through(seq)
                    .into_iter()
                    .map(Bytes::from)
                    .collect(),
                _ => Vec::new(),
            };
            // Counted before the writer can take it, so the count never
            // trails the writer.
            self.refine_meter.note_video_queued();
            permit.send(VideoItem {
                refine,
                frame: Bytes::from(frame),
            });
            bump(&self.counters.video_frames);
            RelayRoute::Queued(LaneRole::Video)
        } else {
            bump(&self.counters.video_dropped);
            self.release_video();
            self.break_video_chain(monitor_id);
            RelayRoute::Dropped(LaneRole::Video)
        }
    }

    /// A fence or barrier from the agent: kept for the next video frame
    /// (ADR 0016 R2), never dropped while the attachment carries
    /// refinement. A record that does not decode is dropped, and the agent
    /// is asked for a new generation.
    fn route_refine_video(&mut self, record: Vec<u8>) -> RelayRoute {
        let Some(refine) = self.refine.as_mut() else {
            bump(&self.counters.refine_dropped);
            return RelayRoute::Dropped(LaneRole::Refine);
        };
        let rejected = refine.carry.rejected_records();
        refine.carry.push(refine.next_seq, [record]);
        // A record the carry refused, or a bound it could not keep, cost the
        // generation: the agent starts a new one (once per loss; nothing
        // passes until its barrier).
        if refine.carry.take_reset_request()
            && let Some(reset) = refine_control(&RefineControlMsg::RefineReset {
                monitor_id: REFINED_MONITOR,
                stream_epoch: 0,
                reason: RELAY_REFINE_CARRY_RESET_REASON.to_owned(),
            })
        {
            self.owed.push_back(LaneRelayEvent::ToSession(reset));
        }
        if refine.carry.rejected_records() > rejected {
            bump(&self.counters.refine_dropped);
            return RelayRoute::Dropped(LaneRole::Refine);
        }
        bump(&self.counters.refine_records);
        RelayRoute::Queued(LaneRole::Video)
    }

    /// A tile or digest from the agent, for the refine lane. A full
    /// backlog drops it and asks the agent to start over (the Deck could
    /// never verify a generation with a missing tile), at most once a
    /// second.
    fn route_refine_lane(&mut self, record: Vec<u8>) -> RelayRoute {
        let Some(refine) = self.refine.as_mut() else {
            bump(&self.counters.refine_dropped);
            return RelayRoute::Dropped(LaneRole::Refine);
        };
        if refine.lane.try_send(Bytes::from(record)).is_ok() {
            bump(&self.counters.refine_records);
            return RelayRoute::Queued(LaneRole::Refine);
        }
        bump(&self.counters.refine_dropped);
        let now = Instant::now();
        let due = refine
            .last_reset
            .is_none_or(|last| now.duration_since(last) >= REFINE_RESET_SPACING);
        if due {
            refine.last_reset = Some(now);
            if let Some(reset) = refine_control(&RefineControlMsg::RefineReset {
                monitor_id: REFINED_MONITOR,
                stream_epoch: 0,
                reason: RELAY_REFINE_RESET_REASON.to_owned(),
            }) {
                self.owed.push_back(LaneRelayEvent::ToSession(reset));
            }
        }
        RelayRoute::Dropped(LaneRole::Refine)
    }

    fn break_video_chain(&mut self, monitor: u16) {
        if self.resync.broke(monitor, Instant::now()) {
            self.owe_keyframe_request();
        }
    }

    /// A frame was held back while its monitor waits: ask again if the
    /// last request is old enough (the agent may have missed it).
    fn request_keyframe_if_due(&mut self) {
        if self.resync.request_due(Instant::now()) {
            self.owe_keyframe_request();
        }
    }

    fn owe_keyframe_request(&mut self) {
        if let Some(request) = keyframe_request() {
            bump(&self.counters.keyframe_requests);
            self.owed.push_back(LaneRelayEvent::ToSession(request));
        }
    }

    fn route_audio(&mut self, frame: Vec<u8>) -> RelayRoute {
        if self.audio.try_send(Bytes::from(frame)).is_ok() {
            RelayRoute::Queued(LaneRole::AudioOutput)
        } else {
            bump(&self.counters.audio_dropped);
            RelayRoute::Dropped(LaneRole::AudioOutput)
        }
    }

    fn route_cursor(&mut self, text: String) -> RelayRoute {
        if self.pending_cursor.is_some() {
            bump(&self.counters.cursor_replaced);
        }
        self.pending_cursor = Some(session_record_bytes(&SessionRecord::Text(text)));
        self.flush_cursor();
        RelayRoute::Queued(LaneRole::InputCursor)
    }

    fn flush_cursor(&mut self) {
        let (Some(record), Some(sender)) = (self.pending_cursor.take(), self.input_slot.current())
        else {
            return;
        };
        if let Err(error) = sender.try_send(record) {
            self.pending_cursor = error.into_record();
        }
    }

    fn route_cursor_record(&mut self, bytes: &[u8]) -> RelayRoute {
        if self.cursor_records.offer(bytes).is_err() {
            bump(&self.counters.cursor_records_refused);
            return RelayRoute::Dropped(LaneRole::InputCursor);
        }
        self.flush_cursor_record();
        RelayRoute::Queued(LaneRole::InputCursor)
    }

    fn route_cursor_position(&mut self, bytes: &[u8]) -> RelayRoute {
        if self.cursor_positions.offer(bytes).is_err() {
            bump(&self.counters.cursor_records_refused);
            return RelayRoute::Dropped(LaneRole::InputCursor);
        }
        self.flush_cursor_position();
        RelayRoute::Queued(LaneRole::InputCursor)
    }

    /// Writes the newest host pointer position when the input lane has
    /// room; a full lane keeps it for the retry tick.
    fn flush_cursor_position(&mut self) {
        let Some(sender) = self.input_slot.current() else {
            return;
        };
        let Some(prepared) = self
            .cursor_positions
            .prepare(u64::from(sender.lane_generation().get()))
        else {
            return;
        };
        let record = session_record_bytes(&SessionRecord::Binary(prepared.bytes.to_vec()));
        if sender.try_send(record).is_ok() {
            self.cursor_positions.commit(&prepared);
        }
    }

    /// Writes the newest cursor image state when the input lane has room,
    /// and the current one again on a reopened lane. A record the full lane
    /// refused is sent again as framed until a newer state, a commit or a
    /// reopened lane makes it obsolete.
    fn flush_cursor_record(&mut self) {
        let Some(sender) = self.input_slot.current() else {
            return;
        };
        let lane = u64::from(sender.lane_generation().get());
        let cached = self
            .framed_cursor_record
            .take()
            .filter(|(prepared, _)| self.cursor_records.is_current(prepared, lane));
        let (prepared, record) = if let Some(cached) = cached {
            cached
        } else {
            let Some(mut prepared) = self.cursor_records.prepare(lane) else {
                return;
            };
            let bytes = std::mem::take(&mut prepared.bytes);
            (
                prepared,
                session_record_bytes(&SessionRecord::Binary(bytes)),
            )
        };
        match sender.try_send(record) {
            Ok(()) => {
                bump(&self.counters.cursor_records);
                self.cursor_records.commit(prepared);
            }
            Err(error) => {
                self.framed_cursor_record = error.into_record().map(|record| (prepared, record));
            }
        }
    }

    fn route_bulk(&mut self, record: &SessionRecord) -> RelayRoute {
        if is_usb_bridge_record(record) {
            let usb = UsbRecord {
                bytes: session_record_bytes(record),
                undelivered: undelivered_usb_answer(record),
            };
            match self.usb.try_send(usb) {
                Ok(()) => {
                    bump(&self.counters.usb_records);
                    return RelayRoute::Queued(LaneRole::BulkAux);
                }
                Err(
                    mpsc::error::TrySendError::Full(usb) | mpsc::error::TrySendError::Closed(usb),
                ) => {
                    bump(&self.counters.usb_dropped);
                    if let Some(answer) = usb.undelivered {
                        bump(&self.counters.usb_submits_failed);
                        // Not at once: an owner that resubmits on the answer
                        // would find the backlog still full and spin.
                        if self.refused_usb.len() < RELAY_USB_BACKLOG {
                            self.refused_usb.push_back(answer);
                        }
                    }
                    return RelayRoute::Dropped(LaneRole::BulkAux);
                }
            }
        }
        let clipboard = clipboard_transfer_sequence(record);
        if clipboard.is_some() && clipboard == self.failed_clipboard {
            // The rest of an abandoned transfer.
            bump(&self.counters.bulk_dropped);
            return RelayRoute::Dropped(LaneRole::BulkAux);
        }
        let queued = self.bulk.try_send(BulkRecord {
            bytes: session_record_bytes(record),
            clipboard,
        });
        if queued.is_ok() {
            return RelayRoute::Queued(LaneRole::BulkAux);
        }
        bump(&self.counters.bulk_dropped);
        if let Some(sequence) = clipboard {
            self.clipboard_failed(sequence, ClipboardTransferFailure::BulkLaneFull);
        }
        RelayRoute::Dropped(LaneRole::BulkAux)
    }

    /// Abandons a clipboard transfer and tells the Deck, once per transfer.
    fn clipboard_failed(&mut self, sequence: u64, reason: ClipboardTransferFailure) {
        if self.failed_clipboard == Some(sequence) {
            return;
        }
        self.failed_clipboard = Some(sequence);
        bump(&self.counters.clipboard_failed);
        if let Some(notice) =
            session_text_record(&ClipboardTransferFailedMsg::new(sequence, reason))
        {
            self.owed.push_back(LaneRelayEvent::ToDeckControl(notice));
        }
    }

    /// The next thing the caller must do. Cancel-safe.
    ///
    /// Input is served first, then the relay's own events, microphone and
    /// bulk; none waits for another. The answer to a URB submit the full
    /// USB backlog refused comes only once the backlog has room again, one
    /// answer per call, so an owner that resubmits on it is paced by the
    /// bulk writer instead of looping against a full queue.
    pub async fn next_event(&mut self) -> LaneRelayEvent {
        loop {
            if let Some(owed) = self.owed.pop_front() {
                return owed;
            }
            // A sender of its own: the wait for room must not hold `self`.
            let refused_room = (!self.refused_usb.is_empty()).then(|| self.usb.clone());
            tokio::select! {
                biased;
                Some(record) = self.input.recv() => return LaneRelayEvent::ToSession(record),
                Some(event) = self.events.recv() => {
                    if let Some(event) = self.apply(event) {
                        return event;
                    }
                }
                Some(record) = self.microphone.recv() => return LaneRelayEvent::ToSession(record),
                Some(record) = self.bulk_in.recv() => return LaneRelayEvent::ToSession(record),
                room = async { refused_room.as_ref()?.reserve().await.ok().map(drop) },
                    if refused_room.is_some() =>
                {
                    if room.is_none() {
                        // The writer has stopped: no answer could pace a
                        // resubmit any more, so owners keep their own
                        // timeouts, as for a record lost with the lane.
                        self.refused_usb.clear();
                    } else if let Some(answer) = self.refused_usb.pop_front() {
                        return LaneRelayEvent::ToSession(answer);
                    }
                }
                // An active cursor image relay also follows lane reopens.
                _ = self.cursor_retry.tick(),
                    if self.pending_cursor.is_some()
                        || self.cursor_records.is_active()
                        || self.cursor_positions.is_pending() =>
                {
                    self.flush_cursor();
                    self.flush_cursor_record();
                    self.flush_cursor_position();
                }
                // Every lane task has stopped: nothing can arrive any more.
                else => return LaneRelayEvent::Ended(LaneTerminal::ConnectionLost(None)),
            }
        }
    }

    /// Applies a task event; returns what the caller must see of it.
    fn apply(&mut self, event: TaskEvent) -> Option<LaneRelayEvent> {
        match event {
            TaskEvent::Relay(event) => Some(event),
            TaskEvent::VideoReopened => {
                self.resync.restart();
                self.owe_keyframe_request();
                None
            }
            TaskEvent::ClipboardUndelivered(sequence) => {
                self.clipboard_failed(sequence, ClipboardTransferFailure::BulkLaneUnavailable);
                None
            }
            TaskEvent::Refine(command) => refine_control(&command).map(LaneRelayEvent::ToSession),
        }
    }
}

/// What a lane task tells the relay.
#[derive(Debug)]
enum TaskEvent {
    Relay(LaneRelayEvent),
    /// The video lane was replaced: every chain starts again.
    VideoReopened,
    /// The bulk writer could not deliver part of this clipboard transfer.
    ClipboardUndelivered(u64),
    /// The refine lane asks the agent to start over or to stop.
    Refine(RefineControlMsg),
}

/// One USB bridge record for the bulk lane, and the answer its owner gets
/// if it cannot be delivered ([`undelivered_usb_answer`]).
#[derive(Debug)]
struct UsbRecord {
    bytes: Bytes,
    undelivered: Option<SessionRecord>,
}

/// What the agent is owed for a USB bridge record the relay could not hand
/// to the Deck (#718 R1-06): a URB submit is settled with a transport
/// failure of the same URB (`usb_urb_undelivered_completion`), so its owner
/// answers its host (a lost interrupt-IN is resubmitted, not left silent).
/// A cancel, a completion or a USB session text is owed nothing: a
/// cancelled URB is still answered by the Deck, and the device session's
/// own messages are renewed by its attachment.
fn undelivered_usb_answer(record: &SessionRecord) -> Option<SessionRecord> {
    let SessionRecord::Binary(frame) = record else {
        return None;
    };
    arcen_protocol::wire::usb_urb_undelivered_completion(frame).map(SessionRecord::Binary)
}

/// One bulk record and the clipboard transfer it belongs to, if any.
#[derive(Debug)]
struct BulkRecord {
    bytes: Bytes,
    clipboard: Option<u64>,
}

async fn report(events: &mpsc::Sender<TaskEvent>, event: LaneRelayEvent) {
    let _ = events.send(TaskEvent::Relay(event)).await;
}

fn release(released: &watch::Sender<u64>) {
    released.send_modify(|count| *count = count.wrapping_add(1));
}

async fn video_writer(
    lanes: LaneConnection,
    mut frames: mpsc::Receiver<VideoItem>,
    events: mpsc::Sender<TaskEvent>,
    released: Arc<watch::Sender<u64>>,
    meter: Arc<crate::RefineLaneMeter>,
) {
    let mut writer: Option<LocalLaneWriter> = None;
    while let Some(VideoItem { refine, frame }) = frames.recv().await {
        meter.note_video_taken();
        if writer.is_none() {
            match LocalLaneWriter::open(&lanes, LaneRole::Video).await {
                Ok(opened) => writer = Some(opened),
                Err(terminal) => return report(&events, LaneRelayEvent::Ended(terminal)).await,
            }
        }
        let Some(lane) = writer.as_mut() else {
            continue;
        };
        // A fence immediately precedes its frame (ADR 0016 R2). Whichever
        // record finds the lane replaced reports it: the new lane needs a
        // keyframe whether a fence or the frame reopened it (the Deck clears
        // its overlay on the lost lane).
        let mut reopened = false;
        let mut failed = None;
        for record in refine.into_iter().chain(std::iter::once(frame)) {
            match lane.send(record).await {
                Ok(LaneWriteOutcome::Reopened { request_keyframe }) => {
                    reopened |= request_keyframe;
                }
                Ok(_) => {}
                Err(terminal) => {
                    failed = Some(terminal);
                    break;
                }
            }
        }
        release(&released);
        if let Some(terminal) = failed {
            return report(&events, LaneRelayEvent::Ended(terminal)).await;
        }
        if reopened {
            let _ = events.send(TaskEvent::VideoReopened).await;
        }
    }
    if let Some(writer) = writer {
        writer.finish();
    }
}

/// Exact still image (ADR 0016): tiles and digests on the refine lane, the
/// lowest-priority lane, opened with the first record. Waits only for its
/// own lane. A lane that cannot be opened or ends turns refinement off for
/// the attachment (`refine_control`) and never ends it; a replaced lane
/// lost what was queued on it, so the agent starts over (`refine_reset`).
async fn refine_writer(
    lanes: LaneConnection,
    mut records: mpsc::Receiver<Bytes>,
    events: mpsc::Sender<TaskEvent>,
    meter: Arc<crate::RefineLaneMeter>,
) {
    let off = || {
        TaskEvent::Refine(RefineControlMsg::RefineControl {
            monitor_id: REFINED_MONITOR,
            enabled: false,
        })
    };
    let mut writer: Option<LocalLaneWriter> = None;
    while let Some(record) = records.recv().await {
        if writer.is_none() {
            if let Ok(opened) = LocalLaneWriter::open(&lanes, LaneRole::Refine).await {
                writer = Some(opened);
            } else {
                let _ = events.send(off()).await;
                break;
            }
        }
        let Some(lane) = writer.as_mut() else {
            continue;
        };
        wait_for_refine_turn(&meter, || false).await;
        let bytes = record.len() as u64;
        let sent = lane.send(record).await;
        if sent.is_ok() {
            meter.note_written(bytes);
        }
        match sent {
            Ok(LaneWriteOutcome::Reopened { .. }) => {
                while records.try_recv().is_ok() {}
                let _ = events
                    .send(TaskEvent::Refine(RefineControlMsg::RefineReset {
                        monitor_id: REFINED_MONITOR,
                        stream_epoch: 0,
                        reason: "refine_lane_reopened".to_owned(),
                    }))
                    .await;
            }
            Ok(_) => {}
            Err(_) => {
                let _ = events.send(off()).await;
                break;
            }
        }
    }
    // Drain without sending: refinement never ends the attachment, and a
    // full channel must not hold the relay. The relay's events no longer
    // need this task.
    drop(events);
    while records.recv().await.is_some() {}
}

/// How often a held refine writer looks again.
const REFINE_TURN_POLL: Duration = Duration::from_millis(5);

/// Waits until refinement may hand its next record to the refine lane:
/// the link budget does not hold it, and no video frame is waiting for its
/// writer (`video_backlog` covers a Pier whose video queue is not counted
/// in the meter). Motion always goes first (ADR 0016 R6).
pub async fn wait_for_refine_turn(
    meter: &crate::RefineLaneMeter,
    video_backlog: impl Fn() -> bool,
) {
    while !meter.may_send() || video_backlog() {
        tokio::time::sleep(REFINE_TURN_POLL).await;
    }
}

async fn audio_writer(
    lanes: LaneConnection,
    mut frames: mpsc::Receiver<Bytes>,
    events: mpsc::Sender<TaskEvent>,
    counters: Arc<Counters>,
) {
    let mut writer: Option<LocalLaneWriter> = None;
    let mut disabled = false;
    while let Some(frame) = frames.recv().await {
        if disabled {
            bump(&counters.audio_dropped);
            continue;
        }
        if writer.is_none() {
            match LocalLaneWriter::open(&lanes, LaneRole::AudioOutput).await {
                Ok(opened) => writer = Some(opened),
                Err(terminal) => {
                    disabled = audio_stopped(terminal, &events).await;
                    if !disabled {
                        return;
                    }
                    continue;
                }
            }
        }
        let Some(lane) = writer.as_mut() else {
            continue;
        };
        match lane.try_send(frame).await {
            Ok(LaneWriteOutcome::Queued | LaneWriteOutcome::Reopened { .. }) => {
                bump(&counters.audio_frames);
            }
            Ok(LaneWriteOutcome::DroppedFull) => bump(&counters.audio_dropped),
            Err(terminal) => {
                writer = None;
                disabled = audio_stopped(terminal, &events).await;
                if !disabled {
                    return;
                }
            }
        }
    }
    if let Some(writer) = writer {
        writer.finish();
    }
}

/// Reports an audio lane that stopped. A disabled lane disables audio
/// visibly and keeps the attachment; returns whether that was the case.
async fn audio_stopped(terminal: LaneTerminal, events: &mpsc::Sender<TaskEvent>) -> bool {
    match terminal {
        LaneTerminal::Disabled(_) => {
            if let Some(result) = session_text_record(&AudioStreamResultMsg::disabled(
                AudioStreamReason::LaneUnavailable,
            )) {
                report(events, LaneRelayEvent::ToDeckControl(result)).await;
            }
            true
        }
        other => {
            report(events, LaneRelayEvent::Ended(other)).await;
            false
        }
    }
}

async fn bulk_writer(
    mut records: mpsc::Receiver<BulkRecord>,
    mut usb: mpsc::Receiver<UsbRecord>,
    slot: LaneSenderSlot,
    events: mpsc::Sender<TaskEvent>,
    counters: Arc<Counters>,
) {
    let mut failed: Option<u64> = None;
    loop {
        // USB bridge records first: they are small, and a bridged device's
        // polling must not wait behind a multi-megabyte clipboard transfer.
        let record = tokio::select! {
            biased;
            Some(record) = usb.recv() => {
                if !send_on_slot(&slot, record.bytes, RELAY_BULK_WRITE_TIMEOUT).await {
                    bump(&counters.usb_dropped);
                    if let Some(answer) = record.undelivered {
                        bump(&counters.usb_submits_failed);
                        let _ = events
                            .send(TaskEvent::Relay(LaneRelayEvent::ToSession(answer)))
                            .await;
                    }
                }
                continue;
            }
            Some(record) = records.recv() => record,
            else => return,
        };
        if record.clipboard.is_some() && record.clipboard == failed {
            bump(&counters.bulk_dropped);
            continue;
        }
        if send_on_slot(&slot, record.bytes, RELAY_BULK_WRITE_TIMEOUT).await {
            continue;
        }
        bump(&counters.bulk_dropped);
        if let Some(sequence) = record.clipboard {
            failed = Some(sequence);
            let _ = events.send(TaskEvent::ClipboardUndelivered(sequence)).await;
        }
    }
}

/// Queues one record on the newest lane in `slot`, waiting for a lane and
/// for room in its queue up to `timeout`. Returns whether it was queued.
async fn send_on_slot(slot: &LaneSenderSlot, record: Bytes, timeout: Duration) -> bool {
    tokio::time::timeout(timeout, async {
        loop {
            let sender = slot.wait().await;
            match sender.send(record.clone()).await {
                Ok(()) => return true,
                Err(LaneSendError::Closed(_)) => {
                    // The reader installs the replacement; drop the stale one.
                    tokio::task::yield_now().await;
                    if slot.current().is_some_and(|current| {
                        current.lane_generation() == sender.lane_generation()
                    }) {
                        slot.clear();
                    }
                }
                Err(_) => return false,
            }
        }
    })
    .await
    .unwrap_or(false)
}

/// Deck input to the agent, in order and never dropped; held input is
/// released whenever the lane is replaced, fails or ends.
async fn input_reader(
    lanes: LaneConnection,
    slot: LaneSenderSlot,
    input: mpsc::Sender<SessionRecord>,
    events: mpsc::Sender<TaskEvent>,
    counters: Arc<Counters>,
) {
    let mut reader = PeerLaneReader::new(&lanes, LaneRole::InputCursor);
    // The release travels on the same ordered channel as the input itself,
    // so it always reaches the agent before anything the replacement lane
    // carries.
    let release = || async {
        match input_release() {
            Some(record) => input.send(record).await.is_ok(),
            None => true,
        }
    };
    loop {
        match reader.next().await {
            Ok(PeerLaneEvent::Opened {
                release_held_input,
                sender,
                ..
            }) => {
                if release_held_input && !release().await {
                    return;
                }
                if let Some(sender) = sender {
                    slot.install(sender);
                }
            }
            Ok(PeerLaneEvent::Lost {
                release_held_input, ..
            }) => {
                slot.clear();
                if release_held_input && !release().await {
                    return;
                }
            }
            Ok(PeerLaneEvent::Frame(body)) => match SessionRecord::decode_body(&body) {
                Ok(SessionRecord::Text(text))
                    if lane_for_session_text(&text) == LaneRole::InputCursor =>
                {
                    bump(&counters.input_records);
                    if input.send(SessionRecord::Text(text)).await.is_err() {
                        return;
                    }
                }
                Ok(SessionRecord::Ping(_) | SessionRecord::Pong(_)) => {}
                Ok(_) | Err(_) => reader.fail(LaneFailure::MalformedFrame),
            },
            Err(terminal) => {
                slot.clear();
                if !release().await {
                    return;
                }
                if terminal != LaneTerminal::Finished {
                    report(&events, LaneRelayEvent::Ended(terminal)).await;
                }
                return;
            }
        }
    }
}

/// What tells the Deck its microphone stopped when the relay's microphone
/// lane exhausted its recovery: the disabled result every Deck honours,
/// once the Deck has sent a microphone frame.
fn microphone_lane_disabled_notice(frames_seen: bool) -> Option<SessionRecord> {
    frames_seen
        .then(|| session_text_record(&PierMicrophoneStop::LaneUnavailable.deck_message()))
        .flatten()
}

/// Deck microphone frames to the agent. A full backlog drops the frame (the
/// agent's jitter buffer conceals it); a disabled lane stops capture
/// visibly.
async fn microphone_reader(
    lanes: LaneConnection,
    microphone: mpsc::Sender<SessionRecord>,
    events: mpsc::Sender<TaskEvent>,
    counters: Arc<Counters>,
) {
    let mut reader = PeerLaneReader::new(&lanes, LaneRole::Microphone);
    let mut frames_seen = false;
    loop {
        match reader.next().await {
            Ok(PeerLaneEvent::Opened { .. } | PeerLaneEvent::Lost { .. }) => {}
            Ok(PeerLaneEvent::Frame(frame)) => {
                if frame.first().copied() != Some(FrameType::AudioUpstream as u8) {
                    reader.fail(LaneFailure::MalformedFrame);
                    continue;
                }
                if let Ok((header, _)) = decode_microphone_frame(&frame) {
                    frames_seen |= header.generation != 0;
                }
                match microphone.try_send(SessionRecord::Binary(frame.to_vec())) {
                    Ok(()) => bump(&counters.microphone_frames),
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        bump(&counters.microphone_dropped);
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => return,
                }
            }
            Err(LaneTerminal::Disabled(_)) => {
                if let Some(notice) = microphone_lane_disabled_notice(frames_seen) {
                    report(&events, LaneRelayEvent::ToDeckControl(notice)).await;
                }
                return;
            }
            Err(LaneTerminal::Finished) => return,
            Err(terminal) => return report(&events, LaneRelayEvent::Ended(terminal)).await,
        }
    }
}

/// Deck clipboard, HID and USB records to the agent; installs each bulk
/// lane's write half for [`bulk_writer`]. A disabled bulk lane turns those
/// features off for the attachment and nothing else.
async fn bulk_reader(
    lanes: LaneConnection,
    slot: LaneSenderSlot,
    bulk_in: mpsc::Sender<SessionRecord>,
    events: mpsc::Sender<TaskEvent>,
) {
    let mut reader = PeerLaneReader::new(&lanes, LaneRole::BulkAux);
    loop {
        match reader.next().await {
            Ok(PeerLaneEvent::Opened { sender, .. }) => {
                if let Some(sender) = sender {
                    slot.install(sender);
                }
            }
            Ok(PeerLaneEvent::Lost { .. }) => slot.clear(),
            Ok(PeerLaneEvent::Frame(body)) => match SessionRecord::decode_body(&body) {
                Ok(record) if is_bulk_record(&record) => {
                    if bulk_in.send(record).await.is_err() {
                        return;
                    }
                }
                Ok(SessionRecord::Ping(_) | SessionRecord::Pong(_)) => {}
                Ok(_) | Err(_) => reader.fail(LaneFailure::MalformedFrame),
            },
            Err(terminal) => {
                slot.clear();
                match terminal {
                    LaneTerminal::Disabled(_) | LaneTerminal::Finished => {}
                    other => report(&events, LaneRelayEvent::Ended(other)).await,
                }
                return;
            }
        }
    }
}

/// A URB frame, or a per-device record that must stay in order with them
/// (`arcen_protocol::lanes::USB_BRIDGE_MESSAGE_TYPES`): both take the USB
/// queue, which the bulk writer serves first, so a device's
/// `usb_device_result` is never overtaken by its first URB.
fn is_usb_bridge_record(record: &SessionRecord) -> bool {
    match record {
        SessionRecord::Binary(bytes) => matches!(
            bytes
                .first()
                .and_then(|first| FrameType::try_from(*first).ok()),
            Some(
                FrameType::UsbBridgeUrbSubmit
                    | FrameType::UsbBridgeUrbCancel
                    | FrameType::UsbBridgeUrbComplete
            )
        ),
        SessionRecord::Text(text) => is_usb_bridge_session_text(text),
        _ => false,
    }
}

fn is_bulk_record(record: &SessionRecord) -> bool {
    match record {
        SessionRecord::Text(text) => lane_for_session_text(text) == LaneRole::BulkAux,
        SessionRecord::Binary(bytes) => lane_for_binary_message(bytes) == Some(LaneRole::BulkAux),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::VideoResync;
    use std::time::{Duration, Instant};

    #[test]
    fn the_relays_own_session_records_are_moot_before_the_agent_streams() {
        use super::{SessionRecord, input_release, keyframe_request, moot_before_streaming};
        for record in [input_release(), keyframe_request()] {
            let Some(SessionRecord::Text(text)) = record else {
                panic!("the relay's own records are text");
            };
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            let kind = value["type"].as_str().unwrap();
            assert!(moot_before_streaming(kind), "{kind}");
        }
        assert!(!moot_before_streaming(
            arcen_protocol::messages::CLIENT_HELLO
        ));
        assert!(!moot_before_streaming("refine_control"));
    }

    #[test]
    fn a_disabled_microphone_lane_stops_the_deck_with_the_result_every_deck_honours() {
        use super::{SessionRecord, microphone_lane_disabled_notice};
        assert!(microphone_lane_disabled_notice(false).is_none());
        let Some(SessionRecord::Text(text)) = microphone_lane_disabled_notice(true) else {
            panic!("the notice is a control text record");
        };
        let result: arcen_protocol::messages::MicrophoneStreamResultMsg =
            serde_json::from_str(&text).unwrap();
        assert_eq!(
            result.msg_type,
            arcen_protocol::messages::MICROPHONE_STREAM_RESULT
        );
        assert!(!result.enabled);
        assert_eq!(
            result.reason,
            arcen_protocol::messages::MicrophoneStreamReason::CaptureFailure
        );
    }

    #[test]
    fn a_dropped_frame_holds_every_known_monitor_until_its_keyframe() {
        let mut resync = VideoResync::default();
        let start = Instant::now();
        assert!(resync.admits(1, true));
        assert!(resync.admits(2, false));
        assert!(resync.broke(2, start));
        assert!(!resync.admits(1, false));
        assert!(!resync.admits(2, false));
        assert!(resync.admits(2, true));
        assert!(resync.admits(2, false));
        assert!(!resync.admits(1, false));
        assert!(resync.admits(1, true));
        assert!(!resync.is_waiting());
    }

    /// A relay whose every lane task has already stopped (all their senders
    /// dropped), as at the end of a torn-down connection.
    fn stopped_relay() -> super::PierLaneRelay {
        use super::{Counters, CursorRecordRelay, LaneRole, LaneSenderSlot, mpsc, watch};
        let (video, _) = mpsc::channel(1);
        let (audio, _) = mpsc::channel(1);
        let (bulk, _) = mpsc::channel(1);
        let (usb, _) = mpsc::channel(1);
        let (_, events) = mpsc::channel(1);
        let (_, input) = mpsc::channel(1);
        let (_, microphone) = mpsc::channel(1);
        let (_, bulk_in) = mpsc::channel(1);
        super::PierLaneRelay {
            video,
            video_released: std::sync::Arc::new(watch::Sender::new(0)),
            audio,
            bulk,
            usb,
            failed_clipboard: None,
            input_slot: LaneSenderSlot::new(LaneRole::InputCursor),
            pending_cursor: None,
            cursor_records: CursorRecordRelay::default(),
            framed_cursor_record: None,
            cursor_positions: arcen_protocol::cursor_position::CursorPositionRelay::default(),
            cursor_retry: tokio::time::interval(Duration::from_millis(20)),
            resync: VideoResync::default(),
            owed: std::collections::VecDeque::new(),
            refused_usb: std::collections::VecDeque::new(),
            events,
            input,
            microphone,
            bulk_in,
            counters: std::sync::Arc::new(Counters::default()),
            tasks: Vec::new(),
            refine: None,
            refine_meter: std::sync::Arc::default(),
        }
    }

    #[tokio::test]
    async fn a_relay_whose_tasks_all_stopped_ends_instead_of_panicking() {
        let mut relay = stopped_relay();
        for _ in 0..3 {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(1), relay.next_event())
                    .await
                    .expect("answers at once"),
                super::LaneRelayEvent::Ended(super::LaneTerminal::ConnectionLost(None))
            );
        }
    }

    #[tokio::test]
    async fn a_canvas_record_without_a_canvas_prefix_breaks_no_chain() {
        let mut relay = stopped_relay();
        let mut record = vec![arcen_protocol::wire::FrameType::Canvas as u8, 9, 2, 0];
        record.resize(64, 1);
        assert_eq!(
            relay.route_to_deck(super::SessionRecord::Binary(record)),
            super::RelayRoute::Dropped(super::LaneRole::Video)
        );
        assert!(!relay.resync.is_waiting());
        assert!(relay.owed.is_empty());
    }

    #[test]
    fn a_dropped_canvas_record_holds_its_monitor_until_the_next_reset() {
        let mut resync = VideoResync::default();
        // The relay treats a canvas reset as the keyframe of its monitor.
        let start = Instant::now();
        assert!(resync.admits(0, true));
        assert!(resync.broke(0, start));
        assert!(!resync.admits(0, false), "frames of the broken generation");
        assert!(resync.admits(0, true), "the reset");
        assert!(resync.admits(0, false));
    }

    /// A forwarded device's answer names the generation its first URB
    /// carries, and the Deck routes that URB by it: queued together, in
    /// order, ahead of anything else waiting for the bulk lane.
    #[tokio::test]
    async fn a_usb_device_result_keeps_its_place_ahead_of_the_first_urb() {
        use super::{BulkRecord, LaneRole, RelayRoute, SessionRecord, mpsc};
        let mut relay = stopped_relay();
        let (bulk, mut bulk_rx) = mpsc::channel::<BulkRecord>(8);
        let (usb, mut usb_rx) = mpsc::channel(8);
        relay.bulk = bulk;
        relay.usb = usb;
        let clipboard = r#"{"type":"clipboard_data","sequence":1}"#.to_owned();
        let result = r#"{"type":"usb_device_result","device":1,"accepted":true}"#.to_owned();
        let urb = vec![
            arcen_protocol::wire::FrameType::UsbBridgeUrbSubmit as u8,
            1,
            2,
            3,
        ];
        for record in [
            SessionRecord::Text(clipboard),
            SessionRecord::Text(result.clone()),
            SessionRecord::Binary(urb.clone()),
        ] {
            assert_eq!(
                relay.route_to_deck(record),
                RelayRoute::Queued(LaneRole::BulkAux)
            );
        }
        assert_eq!(
            usb_rx.recv().await.unwrap().bytes,
            super::session_record_bytes(&SessionRecord::Text(result))
        );
        assert_eq!(
            usb_rx.recv().await.unwrap().bytes,
            super::session_record_bytes(&SessionRecord::Binary(urb))
        );
        assert!(bulk_rx.recv().await.unwrap().clipboard.is_none());
        assert!(super::is_usb_bridge_record(&SessionRecord::Text(
            r#"{"type":"usb_device_detach","device":1}"#.to_owned()
        )));
        assert!(!super::is_usb_bridge_record(&SessionRecord::Text(
            r#"{"type":"cursor_shape"}"#.to_owned()
        )));
    }

    /// An interrupt-IN submit (generation 3, URB 9, endpoint 0x81) as the
    /// agent sends it.
    fn interrupt_submit() -> Vec<u8> {
        let mut frame = vec![arcen_protocol::wire::FrameType::UsbBridgeUrbSubmit as u8];
        frame.extend_from_slice(&3_u64.to_le_bytes());
        frame.extend_from_slice(&9_u32.to_le_bytes());
        frame.extend_from_slice(&[0x81, 1, 0, 0]);
        frame.extend_from_slice(&500_u32.to_le_bytes());
        frame.extend_from_slice(&8_u32.to_le_bytes());
        frame.extend_from_slice(&[0; 8]);
        frame
    }

    /// The completion an undelivered [`interrupt_submit`] is settled with.
    fn failed_interrupt_submit() -> super::SessionRecord {
        let answer =
            arcen_protocol::usb_urb_undelivered_completion(&interrupt_submit()).expect("a submit");
        let (completion, payload) =
            arcen_protocol::decode_usb_urb_complete(&answer).expect("decodes");
        assert_eq!((completion.urb_id.get(), payload.len()), (9, 0));
        super::SessionRecord::Binary(answer)
    }

    /// #718 R1-06: a URB submit that finds the USB backlog full is settled
    /// with an undelivered failure for the agent, so its owner answers its
    /// host; a cancel is owed nothing. Before, both only bumped a counter.
    ///
    /// #784 review: the answer waits for room in the backlog, so an owner
    /// that resubmits on every answer is paced by the bulk writer: while
    /// the backlog stays full it gets nothing back, and each record the
    /// writer drains releases at most one answer.
    #[tokio::test(start_paused = true)]
    async fn a_submit_the_usb_backlog_refuses_is_answered_once_it_has_room() {
        use super::{LaneRelayEvent, LaneRole, RelayRoute, SessionRecord, mpsc};
        let mut relay = stopped_relay();
        let (usb, mut usb_rx) = mpsc::channel(1);
        relay.usb = usb;
        let cancel = vec![
            arcen_protocol::wire::FrameType::UsbBridgeUrbCancel as u8,
            3,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            9,
            0,
            0,
            0,
        ];
        assert_eq!(
            relay.route_to_deck(SessionRecord::Binary(cancel.clone())),
            RelayRoute::Queued(LaneRole::BulkAux),
            "fills the one-record backlog"
        );
        assert_eq!(
            relay.route_to_deck(SessionRecord::Binary(interrupt_submit())),
            RelayRoute::Dropped(LaneRole::BulkAux)
        );
        assert_eq!(
            relay.route_to_deck(SessionRecord::Binary(cancel.clone())),
            RelayRoute::Dropped(LaneRole::BulkAux)
        );
        assert!(
            relay.owed.is_empty(),
            "nothing is answered while it is full"
        );
        assert_eq!(relay.refused_usb.len(), 1, "a cancel is owed nothing");
        assert!(
            tokio::time::timeout(Duration::from_secs(60), relay.next_event())
                .await
                .is_err(),
            "a stall that lasts gets no answer to spin on"
        );

        // A busy forwarded device takes every slot the writer frees, and the
        // owner resubmits on every answer: one answer per drained record.
        let mut answers = 0;
        for _ in 0..100 {
            usb_rx.recv().await.expect("the queued record");
            let event = tokio::time::timeout(Duration::from_secs(1), relay.next_event())
                .await
                .expect("answered once there is room");
            assert_eq!(event, LaneRelayEvent::ToSession(failed_interrupt_submit()));
            answers += 1;
            assert_eq!(
                relay.route_to_deck(SessionRecord::Binary(cancel.clone())),
                RelayRoute::Queued(LaneRole::BulkAux)
            );
            assert_eq!(
                relay.route_to_deck(SessionRecord::Binary(interrupt_submit())),
                RelayRoute::Dropped(LaneRole::BulkAux)
            );
            assert!(
                tokio::time::timeout(Duration::from_secs(1), relay.next_event())
                    .await
                    .is_err()
            );
        }
        assert_eq!(answers, 100);

        // Once the writer catches up, the resubmit is delivered.
        usb_rx.recv().await.expect("the queued record");
        assert_eq!(
            relay.next_event().await,
            LaneRelayEvent::ToSession(failed_interrupt_submit())
        );
        assert_eq!(
            relay.route_to_deck(SessionRecord::Binary(interrupt_submit())),
            RelayRoute::Queued(LaneRole::BulkAux)
        );
        let stats = relay.counters.snapshot();
        assert_eq!((stats.usb_dropped, stats.usb_submits_failed), (102, 101));
    }

    /// A refused answer is not held for a writer that has stopped: nothing
    /// would ever make room, and releasing it at once would let an owner
    /// spin against the closed queue.
    #[tokio::test]
    async fn refused_answers_are_dropped_when_the_writer_has_stopped() {
        use super::{LaneRelayEvent, LaneRole, LaneTerminal, RelayRoute, SessionRecord, mpsc};
        let mut relay = stopped_relay();
        let (usb, usb_rx) = mpsc::channel(1);
        relay.usb = usb;
        drop(usb_rx);
        assert_eq!(
            relay.route_to_deck(SessionRecord::Binary(interrupt_submit())),
            RelayRoute::Dropped(LaneRole::BulkAux)
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), relay.next_event())
                .await
                .expect("answers at once"),
            LaneRelayEvent::Ended(LaneTerminal::ConnectionLost(None))
        );
        assert!(relay.refused_usb.is_empty());
    }

    /// #718 R1-06: a URB submit the bulk lane does not take within the
    /// write timeout is settled the same way, from the writer.
    #[tokio::test(start_paused = true)]
    async fn a_submit_no_bulk_lane_takes_is_failed_back_to_its_owner() {
        use super::{
            Counters, LaneRelayEvent, LaneRole, LaneSenderSlot, SessionRecord, TaskEvent,
            UsbRecord, mpsc,
        };
        let counters = std::sync::Arc::new(Counters::default());
        let (_bulk, bulk_rx) = mpsc::channel(1);
        let (usb, usb_rx) = mpsc::channel(1);
        let (events, mut events_rx) = mpsc::channel(4);
        let writer = tokio::spawn(super::bulk_writer(
            bulk_rx,
            usb_rx,
            LaneSenderSlot::new(LaneRole::BulkAux),
            events,
            std::sync::Arc::clone(&counters),
        ));
        let record = SessionRecord::Binary(interrupt_submit());
        usb.send(UsbRecord {
            bytes: super::session_record_bytes(&record),
            undelivered: super::undelivered_usb_answer(&record),
        })
        .await
        .expect("queued");
        let event = tokio::time::timeout(
            super::RELAY_BULK_WRITE_TIMEOUT + Duration::from_secs(1),
            events_rx.recv(),
        )
        .await
        .expect("answered after the write timeout")
        .expect("an event");
        assert!(
            matches!(
                event,
                TaskEvent::Relay(LaneRelayEvent::ToSession(ref answer))
                    if *answer == failed_interrupt_submit()
            ),
            "{event:?}"
        );
        let stats = counters.snapshot();
        assert_eq!((stats.usb_dropped, stats.usb_submits_failed), (1, 1));
        writer.abort();
    }

    #[test]
    fn keyframe_requests_are_spaced() {
        let mut resync = VideoResync::default();
        let start = Instant::now();
        assert!(resync.broke(1, start));
        assert!(!resync.broke(1, start + Duration::from_millis(10)));
        assert!(resync.broke(1, start + Duration::from_millis(300)));
    }
}
