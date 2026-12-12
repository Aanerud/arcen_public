// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Deck's lane adapter (ADR 0014): the control lane as the session's
//! message `Sink`/`Stream`, and one worker per other lane.
//!
//! - Video: its own reader feeding the video inbox only.
//! - Audio output: its own reader feeding the audio worker's queue only.
//! - Input/cursor: opened by the Deck; input records go out here with
//!   `try_send` (an ordered outbox keeps every edge, replaces only a
//!   trailing position of the same kind and sums trailing relative deltas),
//!   cursor messages come back here.
//! - Bulk: opened by the Deck; clipboard, HID and USB in both directions.
//! - Microphone: opened by the Deck when capture starts.
//!
//! None of these workers waits on another lane, and none runs inside the
//! session's main loop.

#![allow(
    missing_debug_implementations,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::disallowed_methods,
    clippy::expect_used,
    clippy::large_enum_variant,
    clippy::large_futures,
    clippy::manual_let_else,
    clippy::match_same_arms,
    clippy::match_wildcard_for_single_variants,
    clippy::missing_errors_doc,
    clippy::missing_fields_in_debug,
    clippy::needless_pass_by_value,
    clippy::redundant_else,
    clippy::result_large_err,
    clippy::struct_excessive_bools,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::trivially_copy_pass_by_ref,
    clippy::type_complexity,
    clippy::unnecessary_wraps,
    clippy::unwrap_used,
    clippy::assigning_clones,
    clippy::needless_continue,
    reason = "the session engine moved verbatim from the macOS Deck (ADR 0024 step 4); \
              these lints are tightened in follow-ups, never by changing behaviour in the move"
)]

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use arcen_protocol::lanes::{
    LANE_ATTACHMENT_MSG_TYPE, LaneAttachmentMsg, LaneRole, SessionClose, SessionRecord,
    lane_for_binary_message,
};
use arcen_transport::lanes::LaneFailure;
use arcen_transport::quic::{
    LaneConnection, LaneRecoveryStep, LaneSendError, LaneTerminal, LaneWriteOutcome,
    LocalLaneWriter, PeerLaneEvent, PeerLaneReader, SessionLane, SessionLaneSocket,
    accept_attachment, follow_lane_exit, lane_terminal, session_record_bytes,
};
use bytes::Bytes;
use futures_util::{Sink, Stream};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WebSocketError, Message};

use super::session::SessionEvent;
use super::session_events::{PeerEventSender, PeerSource};
use crate::runtime::frame_queue::IncomingMediaSender;

/// Bulk messages waiting for the bulk lane worker, in either direction.
const BULK_CHANNEL: usize = 64;
/// How often a full input lane is retried.
const INPUT_RETRY: Duration = Duration::from_millis(5);

/// Converts a session message to its lane record. `None` for raw frames.
#[must_use]
pub fn message_to_record(message: Message) -> Option<SessionRecord> {
    Some(match message {
        Message::Text(text) => SessionRecord::Text(text),
        Message::Binary(bytes) => SessionRecord::Binary(bytes),
        Message::Ping(bytes) => SessionRecord::Ping(bytes),
        Message::Pong(bytes) => SessionRecord::Pong(bytes),
        Message::Close(frame) => SessionRecord::Close(frame.map(|frame| SessionClose {
            code: u16::from(frame.code),
            reason: frame.reason.into_owned(),
        })),
        Message::Frame(_) => return None,
    })
}

/// Converts a received lane record to the session message it carries.
#[must_use]
pub fn record_to_message(record: SessionRecord) -> Message {
    match record {
        SessionRecord::Text(text) => Message::Text(text),
        SessionRecord::Binary(bytes) => Message::Binary(bytes),
        SessionRecord::Ping(bytes) => Message::Ping(bytes),
        SessionRecord::Pong(bytes) => Message::Pong(bytes),
        SessionRecord::Close(close) => Message::Close(close.map(|close| CloseFrame {
            code: CloseCode::from(close.code),
            reason: close.reason.into(),
        })),
    }
}

/// The lane a session message belongs on; `None` for ping, pong and close,
/// which belong to whichever lane carries them.
#[must_use]
pub fn message_lane(message: &Message) -> Option<LaneRole> {
    match message {
        Message::Text(text) => Some(arcen_protocol::lanes::lane_for_session_text(text)),
        Message::Binary(bytes) => Some(lane_for_binary_message(bytes).unwrap_or(LaneRole::Control)),
        Message::Ping(_) | Message::Pong(_) | Message::Close(_) | Message::Frame(_) => None,
    }
}

fn lane_io_error(kind: std::io::ErrorKind, detail: String) -> WebSocketError {
    WebSocketError::Io(std::io::Error::new(kind, detail))
}

/// A peer that speaks another transport layout, as the error the session
/// reports to the user.
fn exit_error(exit: &arcen_transport::quic::LaneExit) -> WebSocketError {
    match exit {
        arcen_transport::quic::LaneExit::ConnectionLost {
            mismatch: Some(mismatch),
        } => lane_io_error(std::io::ErrorKind::Unsupported, mismatch.message()),
        other => lane_io_error(
            std::io::ErrorKind::ConnectionAborted,
            format!("control lane ended: {other:?}"),
        ),
    }
}

/// The control lane of a Deck connection. Receiving `lane_attachment`
/// authorizes the attachment's lanes; it is consumed here and never reaches
/// the session code.
pub struct DeckLaneSocket {
    socket: SessionLaneSocket,
    // Keeps the client endpoint (and its UDP socket) alive with the session.
    _endpoint: quinn::Endpoint,
}

impl DeckLaneSocket {
    #[must_use]
    pub fn new(socket: SessionLaneSocket, endpoint: quinn::Endpoint) -> Self {
        Self {
            socket,
            _endpoint: endpoint,
        }
    }

    #[must_use]
    pub fn lanes(&self) -> &LaneConnection {
        self.socket.lanes()
    }

    fn authorize(&self, text: &str) -> Result<(), WebSocketError> {
        let message: LaneAttachmentMsg = serde_json::from_str(text).map_err(|error| {
            lane_io_error(
                std::io::ErrorKind::InvalidData,
                format!("invalid lane_attachment: {error}"),
            )
        })?;
        accept_attachment(self.socket.lanes(), &message).map_err(|error| {
            lane_io_error(
                std::io::ErrorKind::InvalidData,
                format!("lane_attachment refused: {error}"),
            )
        })?;
        tracing::info!(
            target: crate::log_target::TRANSPORT,
            roles = ?message.roles,
            "lane attachment authorized"
        );
        Ok(())
    }
}

fn is_lane_attachment(text: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct Typed<'a> {
        #[serde(rename = "type", borrow)]
        msg_type: Option<std::borrow::Cow<'a, str>>,
    }
    serde_json::from_str::<Typed<'_>>(text)
        .ok()
        .and_then(|typed| typed.msg_type)
        .is_some_and(|msg_type| msg_type == LANE_ATTACHMENT_MSG_TYPE)
}

impl Stream for DeckLaneSocket {
    type Item = Result<Message, WebSocketError>;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match std::task::ready!(Pin::new(&mut this.socket).poll_next(context)) {
                None => return Poll::Ready(None),
                Some(Err(exit)) => return Poll::Ready(Some(Err(exit_error(&exit)))),
                Some(Ok(SessionRecord::Text(text))) if is_lane_attachment(&text) => {
                    if let Err(error) = this.authorize(&text) {
                        return Poll::Ready(Some(Err(error)));
                    }
                }
                Some(Ok(record)) => return Poll::Ready(Some(Ok(record_to_message(record)))),
            }
        }
    }
}

fn send_error(error: LaneSendError) -> WebSocketError {
    lane_io_error(
        std::io::ErrorKind::BrokenPipe,
        format!("control lane: {error}"),
    )
}

impl Sink<Message> for DeckLaneSocket {
    type Error = WebSocketError;

    fn poll_ready(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.get_mut().socket)
            .poll_ready(context)
            .map_err(send_error)
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        match message_to_record(item) {
            Some(record) => Pin::new(&mut self.get_mut().socket)
                .start_send(record)
                .map_err(send_error),
            None => Ok(()),
        }
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.get_mut().socket)
            .poll_flush(context)
            .map_err(send_error)
    }

    fn poll_close(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.get_mut().socket)
            .poll_close(context)
            .map_err(send_error)
    }
}

/// Milliseconds since `epoch` of the newest media-lane arrival, for the
/// session's stall detector.
#[derive(Clone)]
pub struct LaneActivity {
    epoch: Instant,
    last_ms: Arc<AtomicU64>,
}

impl Default for LaneActivity {
    fn default() -> Self {
        Self::new()
    }
}

impl LaneActivity {
    #[must_use]
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
            last_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    fn touch(&self) {
        let now = u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_ms.fetch_max(now, Ordering::Relaxed);
    }

    /// When a media lane last delivered a frame.
    #[must_use]
    pub fn last(&self) -> Instant {
        self.epoch + Duration::from_millis(self.last_ms.load(Ordering::Relaxed))
    }
}

/// The attachment's lane workers. Dropping it aborts every worker.
pub struct DeckLaneWorkers {
    tasks: Vec<JoinHandle<()>>,
    /// Clipboard, HID and USB messages to send on the bulk lane.
    pub bulk_out: mpsc::Sender<Message>,
    /// Clipboard and USB messages the Pier sent on the bulk lane.
    pub bulk_in: mpsc::Receiver<Message>,
    /// Newest media-lane arrival.
    pub activity: LaneActivity,
    /// Why a worker ended the attachment, when one did.
    pub ended: mpsc::Receiver<LaneTerminal>,
}

impl Drop for DeckLaneWorkers {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Starts the attachment's lane workers once the control lane authorized it.
#[must_use]
pub fn spawn_deck_lane_workers(
    lanes: &LaneConnection,
    media: IncomingMediaSender,
    events: mpsc::UnboundedSender<SessionEvent>,
    peer_events: PeerEventSender,
    input: mpsc::UnboundedReceiver<Value>,
) -> DeckLaneWorkers {
    let activity = LaneActivity::new();
    let (bulk_out_tx, bulk_out_rx) = mpsc::channel(BULK_CHANNEL);
    let (bulk_in_tx, bulk_in_rx) = mpsc::channel(BULK_CHANNEL);
    let (ended_tx, ended_rx) = mpsc::channel(4);
    let tasks = vec![
        tokio::spawn(video_lane_reader(
            lanes.clone(),
            media.clone(),
            events.clone(),
            peer_events.clone(),
            activity.clone(),
            ended_tx.clone(),
        )),
        tokio::spawn(refine_lane_reader(
            lanes.clone(),
            media.refine().clone(),
            activity.clone(),
        )),
        tokio::spawn(audio_lane_reader(
            lanes.clone(),
            media,
            activity.clone(),
            ended_tx.clone(),
        )),
        tokio::spawn(input_lane_worker(
            lanes.clone(),
            input,
            peer_events,
            ended_tx.clone(),
        )),
        tokio::spawn(bulk_lane_worker(
            lanes.clone(),
            bulk_out_rx,
            bulk_in_tx,
            ended_tx,
        )),
    ];
    DeckLaneWorkers {
        tasks,
        bulk_out: bulk_out_tx,
        bulk_in: bulk_in_rx,
        activity,
        ended: ended_rx,
    }
}

/// Tells the session loop how a lane worker stopped. A disabled role is
/// reported too: the loop turns that feature off for the session (bulk:
/// clipboard and Hard USB) instead of ending it.
async fn report_end(ended: &mpsc::Sender<LaneTerminal>, role: LaneRole, terminal: LaneTerminal) {
    match terminal {
        LaneTerminal::Disabled(_) => {
            tracing::warn!(
                target: crate::log_target::TRANSPORT,
                lane = %role,
                "lane exhausted its recovery; this feature is off for the session"
            );
        }
        other => {
            tracing::info!(
                target: crate::log_target::TRANSPORT,
                lane = %role,
                reason = %other,
                "lane ended"
            );
        }
    }
    let _ = ended.send(terminal).await;
}

/// After the bulk lane is disabled, bulk messages are refused here, visibly
/// and without failing their sender: the session goes on without clipboard
/// and Hard USB.
async fn refuse_bulk(mut outgoing: mpsc::Receiver<Message>) {
    let mut refused = 0_u64;
    while outgoing.recv().await.is_some() {
        refused += 1;
        if refused == 1 || refused.is_power_of_two() {
            tracing::warn!(
                target: crate::log_target::TRANSPORT,
                refused,
                "bulk lane disabled; clipboard/USB message not sent"
            );
        }
    }
}

/// Video frames into the video inbox, nothing else. A replacement lane
/// starts a new prediction chain, so presentation recovery is requested.
async fn video_lane_reader(
    lanes: LaneConnection,
    media: IncomingMediaSender,
    events: mpsc::UnboundedSender<SessionEvent>,
    peer_events: PeerEventSender,
    activity: LaneActivity,
    ended: mpsc::Sender<LaneTerminal>,
) {
    let mut reader = PeerLaneReader::new(&lanes, LaneRole::Video);
    let refine = media.refine().clone();
    // The fence the next access unit carries (exact still image).
    let mut fence_for_next: Option<(u16, u64)> = None;
    loop {
        match reader.next().await {
            Ok(PeerLaneEvent::Opened {
                lane_generation,
                request_keyframe,
                ..
            }) => {
                tracing::debug!(
                    target: crate::log_target::TRANSPORT,
                    lane_generation,
                    "video lane opened"
                );
                if request_keyframe {
                    peer_events.request_presentation_recovery();
                }
            }
            Ok(PeerLaneEvent::Lost {
                request_keyframe, ..
            }) => {
                // Fences on the lost lane may be lost with it: nothing
                // refined may outlive them (ADR 0016 R3).
                refine.decoder_reset(arcen_media::refine::PRIMARY_MONITOR, "video_lane_lost");
                fence_for_next = None;
                if request_keyframe {
                    peer_events.request_presentation_recovery();
                }
            }
            Ok(PeerLaneEvent::Frame(frame)) => {
                activity.touch();
                // Refinement fences and barriers are applied here, in lane
                // order, before the access unit behind them can be queued,
                // coalesced or dropped (ADR 0016 R2).
                if matches!(
                    frame.first().copied(),
                    Some(byte) if byte == arcen_protocol::wire::FrameType::RefineFence as u8
                        || byte == arcen_protocol::wire::FrameType::RefineBarrier as u8
                ) {
                    match refine.on_video_record(&frame) {
                        Ok(Some(tag)) => fence_for_next = Some(tag),
                        Ok(None) => {}
                        Err(drop) => {
                            fence_for_next = None;
                            tracing::debug!(
                                target: crate::log_target::VIDEO,
                                ?drop,
                                "refinement video record refused"
                            );
                        }
                    }
                    continue;
                }
                if let Some((monitor_id, fence)) = fence_for_next.take()
                    && let Ok(header) = arcen_protocol::wire::decode_video_header(&frame)
                {
                    refine.note_frame(header.timestamp_ms, monitor_id, fence);
                }
                if lane_for_binary_message(&frame) != Some(LaneRole::Video) {
                    tracing::warn!(
                        target: crate::log_target::TRANSPORT,
                        "non-video frame on the video lane"
                    );
                    reader.fail(LaneFailure::MalformedFrame);
                    continue;
                }
                let outcome = match media.enqueue_frame(frame.clone()) {
                    Ok(outcome) => outcome,
                    Err(error) => media.record_malformed(&frame, format!("{error:?}")),
                };
                if outcome.notify {
                    let _ = events.send(SessionEvent::MediaReady);
                }
            }
            Err(terminal) => {
                report_end(&ended, LaneRole::Video, terminal).await;
                return;
            }
        }
    }
}

/// Exact still image (ADR 0016): tiles and digests into the refinement hub,
/// which decodes tiles on its own worker. The lane opens only after the
/// Pier granted it; a refine lane that is lost or disabled ends refinement
/// for the session (the hub clears its monitor) and nothing else.
async fn refine_lane_reader(
    lanes: LaneConnection,
    refine: arcen_media::refine::hub::DeckRefineHub,
    activity: LaneActivity,
) {
    let mut reader = PeerLaneReader::new(&lanes, LaneRole::Refine);
    loop {
        match reader.next().await {
            Ok(PeerLaneEvent::Opened { .. }) => {
                tracing::info!(
                    target: crate::log_target::VIDEO,
                    "exact still image arrives on its own lane"
                );
            }
            Ok(PeerLaneEvent::Lost { .. }) => {
                refine.decoder_reset(arcen_media::refine::PRIMARY_MONITOR, "refine_lane_lost");
            }
            Ok(PeerLaneEvent::Frame(frame)) => {
                activity.touch();
                if lane_for_binary_message(&frame) != Some(LaneRole::Refine) {
                    reader.fail(LaneFailure::MalformedFrame);
                    continue;
                }
                // Read no faster than tiles are decoded: a full backlog would
                // otherwise drop tiles and leave the picture incomplete. The
                // wait is bounded by the backlog's own age limit.
                let waited = Instant::now();
                while refine.backlog_full() && waited.elapsed() < Duration::from_secs(2) {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                let _ = refine.on_refine_record(&frame);
            }
            Err(terminal) => {
                tracing::debug!(
                    target: crate::log_target::VIDEO,
                    reason = %terminal,
                    "refine lane ended"
                );
                refine.decoder_reset(arcen_media::refine::PRIMARY_MONITOR, "refine_lane_ended");
                return;
            }
        }
    }
}

/// Audio frames into the audio worker's queue, nothing else: never waits on
/// video, the video inbox or the session loop.
async fn audio_lane_reader(
    lanes: LaneConnection,
    media: IncomingMediaSender,
    activity: LaneActivity,
    ended: mpsc::Sender<LaneTerminal>,
) {
    let mut reader = PeerLaneReader::new(&lanes, LaneRole::AudioOutput);
    let audio = media.audio_lane().clone();
    loop {
        match reader.next().await {
            Ok(PeerLaneEvent::Opened { .. }) => {
                tracing::info!(
                    target: crate::log_target::AUDIO,
                    "audio arrives on its own lane"
                );
            }
            Ok(PeerLaneEvent::Lost { .. }) => {}
            Ok(PeerLaneEvent::Frame(frame)) => {
                activity.touch();
                if audio.push_owned_frame(frame).is_err() {
                    tracing::debug!(
                        target: crate::log_target::AUDIO,
                        "malformed audio frame dropped"
                    );
                }
            }
            Err(terminal) => {
                report_end(&ended, LaneRole::AudioOutput, terminal).await;
                return;
            }
        }
    }
}

async fn open_session_lane(
    lanes: &LaneConnection,
    role: LaneRole,
) -> Result<SessionLane, LaneTerminal> {
    let lane = match lanes.open_lane(role).await {
        Ok(lane) => lane,
        Err(arcen_transport::quic::LaneOpenFailure::Stream { action, .. }) => {
            let exit = arcen_transport::quic::LaneExit::Failed {
                failure: LaneFailure::WriteFailed,
                action,
            };
            match follow_lane_exit(lanes, &exit).await {
                LaneRecoveryStep::Reopened { lane, .. } => lane,
                step => return Err(lane_terminal(lanes, role, &step)),
            }
        }
        Err(arcen_transport::quic::LaneOpenFailure::Registry(_)) => {
            return Err(lanes
                .ended()
                .map_or(LaneTerminal::Disabled(role), LaneTerminal::Ended));
        }
    };
    SessionLane::split(lane).map_err(|_| LaneTerminal::Disabled(role))
}

/// Follows a Deck-opened session lane's exit: the replacement lane, or why
/// the role stopped.
async fn reopen_session_lane(
    lanes: &LaneConnection,
    role: LaneRole,
    exit: &arcen_transport::quic::LaneExit,
) -> Result<SessionLane, LaneTerminal> {
    match follow_lane_exit(lanes, exit).await {
        LaneRecoveryStep::Reopened { lane, .. } => {
            SessionLane::split(lane).map_err(|_| LaneTerminal::Disabled(role))
        }
        // A cancelled lane of a role this Deck opens is reopened by it.
        LaneRecoveryStep::Superseded if lanes.ended().is_none() => {
            open_session_lane(lanes, role).await
        }
        step => Err(lane_terminal(lanes, role, &step)),
    }
}

/// Logs a reset of the input backlog since `resets_before`.
fn note_backlog_reset(outbox: &arcen_input::InputLaneOutbox, resets_before: u64) {
    if outbox.backlog_resets() != resets_before {
        tracing::warn!(
            target: crate::log_target::INPUT,
            discarded = outbox.backlog_discarded(),
            resets = outbox.backlog_resets(),
            "input lane stalled: waiting input discarded and every held key and button released"
        );
    }
}

/// Sends what the input lane has room for, in order. A backlog that grew
/// obsolete behind a stalled lane is released rather than replayed
/// ([`arcen_input::InputLaneOutbox`]).
fn flush_input(
    sender: &arcen_transport::quic::LaneSender,
    outbox: &mut arcen_input::InputLaneOutbox,
) {
    let resets = outbox.backlog_resets();
    outbox.expire();
    note_backlog_reset(outbox, resets);
    while let Some(message) = outbox.front() {
        let record = session_record_bytes(&SessionRecord::Text(message.to_string()));
        match sender.try_send(record) {
            Ok(()) => {
                outbox.pop_front();
            }
            Err(LaneSendError::Oversize { len, .. }) => {
                tracing::warn!(
                    target: crate::log_target::INPUT,
                    len,
                    "oversize input record dropped"
                );
                outbox.pop_front();
            }
            Err(LaneSendError::Full(_) | LaneSendError::Closed(_)) => return,
        }
    }
}

/// Deck input out, host cursor messages in, on the input/cursor lane.
///
/// Host messages and cursor images wait for the media worker within the
/// bounds of [`PeerEventSender`]; when they are reached this lane is not
/// read until the worker has taken one, so the Pier is held back by the
/// lane's flow control instead of the Deck queuing without limit. Deck
/// input keeps flowing meanwhile.
async fn input_lane_worker(
    lanes: LaneConnection,
    mut input: mpsc::UnboundedReceiver<Value>,
    events: PeerEventSender,
    ended: mpsc::Sender<LaneTerminal>,
) {
    let mut lane = match open_session_lane(&lanes, LaneRole::InputCursor).await {
        Ok(lane) => lane,
        Err(terminal) => {
            report_end(&ended, LaneRole::InputCursor, terminal).await;
            return;
        }
    };
    let mut outbox = arcen_input::InputLaneOutbox::default();
    let mut retry = tokio::time::interval(INPUT_RETRY);
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // A host message or cursor image the worker had no room for yet.
    let mut held: Option<(SessionEvent, usize)> = None;
    loop {
        tokio::select! {
            biased;
            value = input.recv() => {
                let Some(value) = value else {
                    lane.sender.finish();
                    return;
                };
                let resets = outbox.backlog_resets();
                outbox.push(value);
                note_backlog_reset(&outbox, resets);
                flush_input(&lane.sender, &mut outbox);
            }
            () = events.room(), if held.is_some() => {
                if let Some((event, bytes)) = held.take() {
                    held = events
                        .try_send(PeerSource::InputLane, event, bytes)
                        .err()
                        .map(|event| (event, bytes));
                }
            }
            record = lane.reader.next_record(), if held.is_none() => match record {
                Ok(SessionRecord::Text(text)) => {
                    if let Ok(value) = serde_json::from_str::<Value>(&text) {
                        held = events
                            .try_send(PeerSource::InputLane, SessionEvent::Json(value), text.len())
                            .err()
                            .map(|event| (event, text.len()));
                    }
                }
                Ok(SessionRecord::Binary(bytes))
                    if bytes.first() == Some(&(arcen_protocol::FrameType::CursorUpdate as u8)) =>
                {
                    let len = bytes.len();
                    held = events
                        .try_send(PeerSource::InputLane, SessionEvent::CursorUpdate(bytes), len)
                        .err()
                        .map(|event| (event, len));
                }
                Ok(SessionRecord::Binary(bytes))
                    if bytes.first() == Some(&(arcen_protocol::FrameType::CursorPosition as u8)) =>
                {
                    events.send_cursor_position(bytes);
                }
                Ok(_) => {}
                Err(exit) => match reopen_session_lane(&lanes, LaneRole::InputCursor, &exit).await {
                    Ok(replacement) => {
                        tracing::info!(
                            target: crate::log_target::INPUT,
                            "input lane reopened"
                        );
                        // The host forgets which cursor images this Deck
                        // holds when the lane is replaced; so does the Deck.
                        events.send_cursor_lane_reset();
                        lane = replacement;
                        flush_input(&lane.sender, &mut outbox);
                    }
                    Err(terminal) => {
                        report_end(&ended, LaneRole::InputCursor, terminal).await;
                        return;
                    }
                },
            },
            _ = retry.tick(), if !outbox.is_empty() => flush_input(&lane.sender, &mut outbox),
        }
    }
}

/// Clipboard, HID and USB out and in on the bulk lane.
async fn bulk_lane_worker(
    lanes: LaneConnection,
    mut outgoing: mpsc::Receiver<Message>,
    incoming: mpsc::Sender<Message>,
    ended: mpsc::Sender<LaneTerminal>,
) {
    let mut lane = match open_session_lane(&lanes, LaneRole::BulkAux).await {
        Ok(lane) => lane,
        Err(terminal) => {
            let disabled = matches!(terminal, LaneTerminal::Disabled(_));
            report_end(&ended, LaneRole::BulkAux, terminal).await;
            if disabled {
                refuse_bulk(outgoing).await;
            }
            return;
        }
    };
    let mut pending: Option<Bytes> = None;
    loop {
        let sender = &lane.sender;
        let reader = &mut lane.reader;
        let exit = tokio::select! {
            sent = async {
                match pending.clone() {
                    Some(record) => sender.send(record).await,
                    None => std::future::pending().await,
                }
            } => match sent {
                Ok(()) => {
                    pending = None;
                    continue;
                }
                Err(LaneSendError::Oversize { len, max }) => {
                    tracing::warn!(
                        target: crate::log_target::TRANSPORT,
                        len,
                        max,
                        "bulk record larger than the bulk lane carries; dropped"
                    );
                    pending = None;
                    continue;
                }
                // The reader sees the lane's exit next.
                Err(_) => continue,
            },
            message = outgoing.recv(), if pending.is_none() => {
                let Some(message) = message else {
                    lane.sender.finish();
                    return;
                };
                pending = message_to_record(message).map(|record| session_record_bytes(&record));
                continue;
            }
            record = reader.next_record() => match record {
                Ok(record @ (SessionRecord::Text(_) | SessionRecord::Binary(_))) => {
                    if record.lane() != LaneRole::BulkAux {
                        tracing::warn!(
                            target: crate::log_target::TRANSPORT,
                            "non-bulk message on the bulk lane"
                        );
                        let _ = reader.fail(LaneFailure::MalformedFrame);
                        continue;
                    }
                    if incoming.send(record_to_message(record)).await.is_err() {
                        return;
                    }
                    continue;
                }
                Ok(_) => continue,
                Err(exit) => exit,
            },
        };
        match reopen_session_lane(&lanes, LaneRole::BulkAux, &exit).await {
            Ok(replacement) => lane = replacement,
            Err(terminal) => {
                let disabled = matches!(terminal, LaneTerminal::Disabled(_));
                report_end(&ended, LaneRole::BulkAux, terminal).await;
                if disabled {
                    refuse_bulk(outgoing).await;
                }
                return;
            }
        }
    }
}

/// The microphone lane, opened when capture starts. Frames are queued with
/// `try_send`: a full queue drops the frame (the Pier conceals it); the
/// session loop never waits on this lane.
#[derive(Default)]
pub struct MicrophoneLane {
    writer: Option<LocalLaneWriter>,
}

impl MicrophoneLane {
    /// Queues one microphone frame.
    ///
    /// # Errors
    ///
    /// [`LaneTerminal`] once the microphone lane cannot continue.
    pub async fn send(
        &mut self,
        lanes: &LaneConnection,
        frame: Bytes,
    ) -> Result<LaneWriteOutcome, LaneTerminal> {
        if self.writer.is_none() {
            self.writer = Some(LocalLaneWriter::open(lanes, LaneRole::Microphone).await?);
        }
        match self.writer.as_mut() {
            Some(writer) => writer.try_send(frame).await,
            None => Err(LaneTerminal::Disabled(LaneRole::Microphone)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_messages_round_trip_through_lane_records() {
        let messages = [
            Message::Text("{\"type\":\"health_ping\"}".to_owned()),
            Message::Binary(vec![0x20, 1]),
            Message::Ping(vec![1]),
            Message::Pong(vec![]),
            Message::Close(None),
            Message::Close(Some(CloseFrame {
                code: CloseCode::Normal,
                reason: "bye".into(),
            })),
        ];
        for message in messages {
            let record = message_to_record(message.clone()).expect("record");
            assert_eq!(record_to_message(record), message);
        }
    }

    #[test]
    fn lane_attachment_is_recognised_by_type_only() {
        assert!(is_lane_attachment(
            "{\"type\":\"lane_attachment\",\"lane_protocol_version\":1}"
        ));
        assert!(!is_lane_attachment("{\"type\":\"server_hello\"}"));
        assert!(!is_lane_attachment("not json"));
    }

    #[test]
    fn input_and_media_messages_route_off_the_control_lane() {
        assert_eq!(
            message_lane(&Message::Text(
                "{\"type\":\"key_event\",\"scan_code\":4}".to_owned()
            )),
            Some(LaneRole::InputCursor)
        );
        assert_eq!(
            message_lane(&Message::Binary(vec![FRAME_CLIPBOARD, 0])),
            Some(LaneRole::BulkAux)
        );
        assert_eq!(
            message_lane(&Message::Text("{\"type\":\"health_ping\"}".to_owned())),
            Some(LaneRole::Control)
        );
        assert_eq!(message_lane(&Message::Ping(vec![])), None);
    }

    const FRAME_CLIPBOARD: u8 = arcen_protocol::FrameType::Clipboard as u8;

    mod isolation {
        //! Deck-side lane isolation on a real QUIC loopback against a
        //! Pier-side lane connection.

        use std::net::SocketAddr;
        use std::num::NonZeroU64;

        use arcen_protocol::lanes::{LaneEndpoint, LaneRoleSet};
        use arcen_transport::quic::{
            DirectQuicDialParams, LaneRuntimeConfig, LaneSender, accept_session_lanes,
            connect_session_lanes, grant_attachment, lane_transport_config_arc,
        };
        use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair};
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

        use super::super::*;
        use crate::runtime::frame_queue::incoming_media_inbox;
        use arcen_protocol::{AudioCodec, AudioHeader, encode_audio_header};

        const STEP: Duration = Duration::from_secs(5);

        struct Pair {
            _server: quinn::Endpoint,
            _client: quinn::Endpoint,
            pier: LaneConnection,
            deck: LaneConnection,
            _pier_control: SessionLane,
            _deck_control: SessionLane,
        }

        async fn pair() -> Pair {
            let _ = rustls::crypto::ring::default_provider().install_default();
            let key_pair = KeyPair::generate().unwrap();
            let mut params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
            params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
            let certificate = params.self_signed(&key_pair).unwrap();
            let cert: CertificateDer<'static> = certificate.der().clone();
            let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));
            let policy = arcen_transport::BoundedTransportPolicy::default();
            let mut server_tls = rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(vec![cert.clone()], key)
                .unwrap();
            server_tls.alpn_protocols = vec![b"arcen-lanes-test".to_vec()];
            let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(
                quinn::crypto::rustls::QuicServerConfig::try_from(server_tls).unwrap(),
            ));
            server_config.transport_config(lane_transport_config_arc(&policy, LaneEndpoint::Pier));
            let mut roots = rustls::RootCertStore::empty();
            roots.add(cert).unwrap();
            let mut client_tls = rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            client_tls.alpn_protocols = vec![b"arcen-lanes-test".to_vec()];
            let mut client_config = quinn::ClientConfig::new(Arc::new(
                quinn::crypto::rustls::QuicClientConfig::try_from(client_tls).unwrap(),
            ));
            client_config.transport_config(lane_transport_config_arc(&policy, LaneEndpoint::Deck));
            let server = quinn::Endpoint::server(
                server_config,
                "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
            )
            .unwrap();
            let address = server.local_addr().unwrap();
            let client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            let accepting = server.clone();
            let accept = tokio::spawn(async move {
                let connection = accepting.accept().await.unwrap().await.unwrap();
                accept_session_lanes(connection, LaneRuntimeConfig::new(LaneEndpoint::Pier), STEP)
                    .await
                    .unwrap()
            });
            let (deck, deck_control) = connect_session_lanes(
                DirectQuicDialParams {
                    endpoint: client.clone(),
                    client_config,
                    remote_addr: address,
                    server_name: "localhost",
                },
                LaneRuntimeConfig::new(LaneEndpoint::Deck),
            )
            .await
            .unwrap();
            let (pier, pier_control) = accept.await.unwrap();
            let grant =
                grant_attachment(&pier, NonZeroU64::new(1).unwrap(), LaneRoleSet::all()).unwrap();
            accept_attachment(&deck, &grant).unwrap();
            Pair {
                _server: server,
                _client: client,
                pier,
                deck,
                _pier_control: pier_control,
                _deck_control: deck_control,
            }
        }

        fn audio_frame(timestamp_ms: u32) -> Bytes {
            let mut bytes = encode_audio_header(AudioHeader {
                codec: AudioCodec::Pcm,
                timestamp_ms,
            })
            .to_vec();
            bytes.extend(std::iter::repeat_n(3_u8, 640));
            Bytes::from(bytes)
        }

        async fn open_writer(pier: &LaneConnection, role: LaneRole) -> LaneSender {
            let lane = tokio::time::timeout(STEP, pier.open_lane(role))
                .await
                .unwrap()
                .unwrap();
            lane.split_default().0.unwrap()
        }

        /// Exact still image (ADR 0016 R2): fences and barriers are applied
        /// on the video lane before the access unit behind them is queued,
        /// never enter the frame queue, and name that access unit's fence;
        /// tiles on the refine lane reach the hub.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn refinement_records_are_routed_before_the_frame_queue() {
            use arcen_protocol::refine::{
                BarrierReason, BlockRuns, CODEC_DELTA_ZSTD1, RefineBarrier, RefineContractBytes,
                RefineDomain, RefineFence, RefineScope, RefineTileHeader,
            };
            use arcen_protocol::wire::{VideoHeader, encode_video_header};
            let pair = pair().await;
            let (media, receiver) = incoming_media_inbox();
            let hub = media.refine().clone();
            hub.set_accepting(true);
            let (events_tx, peer_events, _events) =
                crate::runtime::session_events::session_events();
            let (_input_tx, input_rx) = mpsc::unbounded_channel();
            let _workers =
                spawn_deck_lane_workers(&pair.deck, media, events_tx, peer_events, input_rx);
            let video = open_writer(&pair.pier, LaneRole::Video).await;
            let refine = open_writer(&pair.pier, LaneRole::Refine).await;
            let scope = RefineScope {
                monitor_id: 1,
                topology_generation: 1,
                stream_epoch: 1,
                generation: std::num::NonZeroU32::new(3).unwrap(),
            };
            let barrier = RefineBarrier {
                scope,
                reason: BarrierReason::Start,
                contract: RefineContractBytes {
                    domain: 1,
                    depth: 10,
                    transfer: 1,
                    primaries: 1,
                    matrix: 0,
                    range: 1,
                    chroma: 2,
                },
                source_width: 64,
                source_height: 32,
            };
            let fence = RefineFence {
                scope,
                fence: 1,
                block_count: 8,
                invalidated: BlockRuns::from_sorted_indices([]),
            };
            let mut frame = encode_video_header(VideoHeader {
                frame_type: arcen_protocol::FrameType::VideoH265,
                codec: arcen_protocol::wire::VideoCodec::H265,
                chroma: arcen_protocol::wire::ChromaSubsampling::Yuv444,
                flags: arcen_protocol::wire::VIDEO_KEYFRAME_FLAG,
                timestamp_ms: 4242,
                monitor_id: 0,
                topology_generation: 0,
                stream_epoch: 0,
            });
            frame.extend([0, 0, 0, 1, 0x26, 0x01]);
            for record in [barrier.encode(), fence.encode(), frame] {
                video.send(Bytes::from(record)).await.unwrap();
            }
            // A tile for a generation whose barrier has not arrived is
            // dropped (the lanes are not ordered with each other).
            let deadline = Instant::now() + STEP;
            while hub.stats().fences == 0 && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let tile = RefineTileHeader {
                scope,
                valid_from_fence: 1,
                domain: RefineDomain::Rgb,
                depth: 10,
                codec: CODEC_DELTA_ZSTD1,
                x: 0,
                y: 0,
                width: 16,
                height: 16,
                payload_len: 3,
            }
            .encode_with(&[1, 2, 3]);
            refine.send(Bytes::from(tile)).await.unwrap();
            let deadline = Instant::now() + STEP;
            while hub.stats().tiles_admitted == 0 && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(hub.stats().generations, 1);
            assert_eq!(hub.stats().fences, 1);
            assert_eq!(hub.stats().tiles_admitted, 1);
            assert_eq!(hub.frame_tag(4242), Some((1, 1)));
            let batch = receiver.take_batch();
            assert_eq!(batch.video.len(), 1, "only the access unit is a frame");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn audio_and_input_flow_while_the_video_consumer_is_stalled() {
            let pair = pair().await;
            // The video inbox is never drained: a stalled decoder.
            let (media, receiver) = incoming_media_inbox();
            let audio_queue = receiver.audio_lane().clone();
            let (events_tx, peer_events, mut events) =
                crate::runtime::session_events::session_events();
            let (input_tx, input_rx) = mpsc::unbounded_channel();
            let workers =
                spawn_deck_lane_workers(&pair.deck, media, events_tx, peer_events, input_rx);

            let video = open_writer(&pair.pier, LaneRole::Video).await;
            let audio = open_writer(&pair.pier, LaneRole::AudioOutput).await;
            let mut pier_input = SessionLane::split(
                tokio::time::timeout(STEP, pair.pier.next_peer_lane(LaneRole::InputCursor))
                    .await
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            // A video flood: far more than the inbox keeps.
            let flood = tokio::spawn(async move {
                let frame = Bytes::from(
                    [
                        vec![arcen_protocol::FrameType::VideoH264 as u8],
                        vec![0; 512 * 1024],
                    ]
                    .concat(),
                );
                for _ in 0..200 {
                    if video.send(frame.clone()).await.is_err() {
                        break;
                    }
                }
                video
            });

            let mut worst_audio = Duration::ZERO;
            let mut worst_input = Duration::ZERO;
            let mut worst_cursor = Duration::ZERO;
            for sequence in 0..25_u32 {
                let sent = Instant::now();
                audio.try_send(audio_frame(sequence * 20)).unwrap();
                let batch = tokio::task::spawn_blocking({
                    let audio_queue = audio_queue.clone();
                    move || {
                        let deadline = Instant::now() + STEP;
                        loop {
                            let batch = audio_queue.recv_batch(Duration::from_millis(50));
                            if batch.as_ref().is_some_and(|batch| !batch.is_empty())
                                || Instant::now() > deadline
                            {
                                return batch;
                            }
                        }
                    }
                })
                .await
                .unwrap()
                .unwrap();
                worst_audio = worst_audio.max(sent.elapsed());
                assert!(!batch.is_empty());

                let sent = Instant::now();
                input_tx
                    .send(serde_json::json!({
                        "type": "key_event",
                        "scan_code": 4,
                        "pressed": sequence % 2 == 0,
                        "sequence": sequence + 1,
                    }))
                    .unwrap();
                let record = tokio::time::timeout(STEP, pier_input.reader.next_record())
                    .await
                    .unwrap()
                    .unwrap();
                worst_input = worst_input.max(sent.elapsed());
                assert!(matches!(record, SessionRecord::Text(text) if text.contains("key_event")));

                let sent = Instant::now();
                pier_input
                    .sender
                    .try_send(session_record_bytes(&SessionRecord::Text(
                        "{\"type\":\"cursor_shape\",\"shape\":\"arrow\"}".to_owned(),
                    )))
                    .unwrap();
                loop {
                    let event = tokio::time::timeout(STEP, events.recv())
                        .await
                        .unwrap()
                        .unwrap();
                    if matches!(&event, SessionEvent::Json(value) if arcen_protocol::messages::msg_type(value) == Some("cursor_shape"))
                    {
                        break;
                    }
                }
                worst_cursor = worst_cursor.max(sent.elapsed());
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            println!(
                "video stalled: worst audio {:.1} ms, input {:.1} ms, cursor {:.1} ms",
                worst_audio.as_secs_f64() * 1e3,
                worst_input.as_secs_f64() * 1e3,
                worst_cursor.as_secs_f64() * 1e3
            );
            assert!(worst_audio < Duration::from_millis(250), "{worst_audio:?}");
            assert!(worst_input < Duration::from_millis(250), "{worst_input:?}");
            assert!(
                worst_cursor < Duration::from_millis(250),
                "{worst_cursor:?}"
            );
            // The video inbox overflowed and dropped instead of growing.
            assert!(receiver.snapshot().video_dropped_packets > 0 || !flood.is_finished());
            flood.abort();
            drop(workers);
        }

        /// A media worker that takes nothing in (a stalled decoder) never
        /// makes the Deck hold without limit what the Pier sends on the
        /// input/cursor lane: pointer positions wait latest-wins, and host
        /// messages wait within bounds while the lane is held back, none
        /// dropped and none reordered.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn host_events_wait_for_a_stalled_worker_within_bounds() {
            use crate::runtime::session_events::{PEER_EVENT_LIMIT, session_events};
            let pair = pair().await;
            let (media, _receiver) = incoming_media_inbox();
            let (events_tx, peer_events, mut events) = session_events();
            let (_input_tx, input_rx) = mpsc::unbounded_channel();
            let _workers =
                spawn_deck_lane_workers(&pair.deck, media, events_tx, peer_events, input_rx);
            let pier_input = SessionLane::split(
                tokio::time::timeout(STEP, pair.pier.next_peer_lane(LaneRole::InputCursor))
                    .await
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            let positions = 300_u16;
            let messages = PEER_EVENT_LIMIT + 200;
            let padding = "x".repeat(15 * 1024);
            let writer = tokio::spawn(async move {
                for n in 0..positions {
                    let [low, high] = n.to_le_bytes();
                    let record = SessionRecord::Binary(vec![
                        arcen_protocol::FrameType::CursorPosition as u8,
                        low,
                        high,
                    ]);
                    pier_input
                        .sender
                        .send(session_record_bytes(&record))
                        .await
                        .unwrap();
                }
                for n in 0..messages {
                    let text =
                        format!("{{\"type\":\"cursor_shape\",\"n\":{n},\"pad\":\"{padding}\"}}");
                    pier_input
                        .sender
                        .send(session_record_bytes(&SessionRecord::Text(text)))
                        .await
                        .unwrap();
                }
                pier_input
            });
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(
                !writer.is_finished(),
                "the Deck kept reading the lane past its bound"
            );

            let mut handed_positions = Vec::new();
            let mut handed_messages = Vec::new();
            while handed_messages.len() < messages {
                match tokio::time::timeout(STEP, events.recv())
                    .await
                    .unwrap()
                    .unwrap()
                {
                    SessionEvent::CursorPosition(record) => {
                        handed_positions.push(u16::from_le_bytes([record[1], record[2]]));
                    }
                    SessionEvent::Json(value) => {
                        handed_messages.push(value["n"].as_u64().unwrap());
                    }
                    _ => {}
                }
            }
            assert_eq!(handed_positions, vec![positions - 1]);
            assert_eq!(
                handed_messages,
                (0..messages as u64).collect::<Vec<_>>(),
                "every message, in order"
            );
            tokio::time::timeout(STEP, writer).await.unwrap().unwrap();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_deck_lane_names_how_its_connection_ended() {
            use arcen_transport::lanes::{ConnectionEnd, LaneEndReason};

            let pair = pair().await;
            let mut input = open_session_lane(&pair.deck, LaneRole::InputCursor)
                .await
                .unwrap();
            let _pier_input =
                tokio::time::timeout(STEP, pair.pier.next_peer_lane(LaneRole::InputCursor))
                    .await
                    .unwrap()
                    .unwrap();
            pair.pier
                .connection()
                .close(quinn::VarInt::from_u32(7), b"pier closed");
            let exit = tokio::time::timeout(STEP, input.reader.next_record())
                .await
                .unwrap()
                .unwrap_err();
            let terminal = reopen_session_lane(&pair.deck, LaneRole::InputCursor, &exit)
                .await
                .err();
            assert_eq!(
                terminal,
                Some(LaneTerminal::Ended(LaneEndReason::ConnectionEnded(
                    ConnectionEnd::PeerClosed { code: 7 }
                )))
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_disabled_bulk_lane_turns_bulk_off_without_failing_its_senders() {
            let pair = pair().await;
            let (media, _receiver) = incoming_media_inbox();
            let (events_tx, peer_events, _events) =
                crate::runtime::session_events::session_events();
            let (_input_tx, input_rx) = mpsc::unbounded_channel();
            let mut workers =
                spawn_deck_lane_workers(&pair.deck, media, events_tx, peer_events, input_rx);
            // The Pier fails every bulk lane the Deck opens until the role's
            // recovery budget is spent.
            let mut pier_bulk = PeerLaneReader::new(&pair.pier, LaneRole::BulkAux);
            let failing = tokio::spawn(async move {
                while let Ok(event) = pier_bulk.next().await {
                    if matches!(event, PeerLaneEvent::Opened { .. }) {
                        pier_bulk.fail(LaneFailure::MalformedFrame);
                    }
                }
            });
            let terminal = tokio::time::timeout(STEP, workers.ended.recv())
                .await
                .expect("the bulk lane is disabled in time")
                .expect("a terminal");
            failing.abort();
            assert_eq!(terminal, LaneTerminal::Disabled(LaneRole::BulkAux));
            // Clipboard and USB sends are refused quietly, never as an error
            // that would end the session.
            for _ in 0..(BULK_CHANNEL * 2) {
                tokio::time::timeout(
                    STEP,
                    workers.bulk_out.send(Message::Text(
                        "{\"type\":\"clipboard_data\",\"sequence\":1}".to_owned(),
                    )),
                )
                .await
                .expect("never blocks")
                .expect("never fails");
            }
            assert!(workers.ended.try_recv().is_err());
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_replaced_video_lane_requests_recovery_and_audio_keeps_flowing() {
            let pair = pair().await;
            let (media, receiver) = incoming_media_inbox();
            let audio_queue = receiver.audio_lane().clone();
            let (events_tx, peer_events, mut events) =
                crate::runtime::session_events::session_events();
            let (_input_tx, input_rx) = mpsc::unbounded_channel();
            let _workers =
                spawn_deck_lane_workers(&pair.deck, media, events_tx, peer_events, input_rx);
            let video = open_writer(&pair.pier, LaneRole::Video).await;
            let audio = open_writer(&pair.pier, LaneRole::AudioOutput).await;
            let failed = video.lane_generation();
            // The Deck must hold the first lane before it fails: a lane the
            // Deck never saw replaces nothing and owes no recovery.
            video
                .try_send(Bytes::from(vec![
                    arcen_protocol::FrameType::VideoH264 as u8,
                    0,
                ]))
                .unwrap();
            let deadline = Instant::now() + STEP;
            while pair.deck.lane_state(LaneRole::Video)
                != arcen_transport::lanes::LaneState::Open(failed)
            {
                assert!(
                    Instant::now() < deadline,
                    "the Deck never saw the video lane"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let _ = pair.pier.report_failure(
                LaneRole::Video,
                failed,
                arcen_transport::lanes::LaneFailure::WriteFailed,
            );
            let _replacement = open_writer(&pair.pier, LaneRole::Video).await;
            loop {
                let event = tokio::time::timeout(STEP, events.recv())
                    .await
                    .unwrap()
                    .unwrap();
                if matches!(event, SessionEvent::PresentationRecoveryRequested) {
                    break;
                }
            }
            audio.try_send(audio_frame(0)).unwrap();
            let batch = tokio::task::spawn_blocking(move || {
                let deadline = Instant::now() + STEP;
                loop {
                    let batch = audio_queue.recv_batch(Duration::from_millis(50));
                    if batch.as_ref().is_some_and(|batch| !batch.is_empty())
                        || Instant::now() > deadline
                    {
                        return batch;
                    }
                }
            })
            .await
            .unwrap()
            .unwrap();
            assert_eq!(batch.len(), 1);
            assert_eq!(
                pair.deck.lane_state(LaneRole::AudioOutput),
                arcen_transport::lanes::LaneState::Open(audio.lane_generation())
            );
        }
    }
}
