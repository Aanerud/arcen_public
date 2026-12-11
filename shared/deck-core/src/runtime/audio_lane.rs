// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Host audio from its own lane to its own playout worker (ADR 0014).
//!
//! The audio-output lane reader pushes frames here and returns at once; the
//! audio worker thread drains them. Nothing here is shared with the video
//! inbox or decoder, so a slow video decode or a stalled video lane cannot
//! delay the next audio frame. The queue is bounded by audio policy (about
//! 320 ms of 20 ms frames): on overflow the oldest frame is dropped and
//! counted, and the jitter buffer conceals it.
//!
//! The host's stream decisions wait in order with the frames and are bounded
//! too: a decision that follows another with no audio between replaces it,
//! and past [`AUDIO_LANE_STREAM_RESULTS`] decisions the oldest generation (a
//! decision and the frames that follow it) is dropped whole, so a frame is
//! never played under another generation's codec.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use arcen_protocol::messages::AudioStreamResultMsg;

use arcen_protocol::{AUDIO_HEADER_SIZE, AudioHeader, ProtocolError, decode_audio_header};
use bytes::{Buf, Bytes};

/// Frames the audio queue holds.
pub const AUDIO_LANE_FRAMES: usize = 16;
/// Bytes the audio queue holds.
pub const AUDIO_LANE_BYTES: usize = 128 * 1024;
/// Stream decisions the audio queue holds.
pub const AUDIO_LANE_STREAM_RESULTS: usize = 4;

/// One item for the audio worker.
#[derive(Debug)]
pub enum AudioLaneItem {
    /// A received audio frame.
    Frame {
        header: AudioHeader,
        /// The frame after its header, sharing the lane's buffer.
        payload: Bytes,
        received_at: Instant,
    },
    /// The host's audio stream decision (codec, enabled, reason).
    StreamResult(AudioStreamResultMsg),
}

/// Counters of the audio queue.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioLaneCounters {
    pub received: u64,
    pub dropped_overflow: u64,
    pub malformed: u64,
    /// Stream decisions replaced or dropped with their generation before
    /// the worker saw them.
    pub superseded_stream_results: u64,
    pub high_water: usize,
}

#[derive(Default)]
struct State {
    items: VecDeque<AudioLaneItem>,
    frames: usize,
    bytes: usize,
    stream_results: usize,
    closed: bool,
    counters: AudioLaneCounters,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    ready: Condvar,
}

impl State {
    /// Drops the oldest queued decision with the frames that follow it, up
    /// to the next decision: they would have played under that decision's
    /// codec, which a newer one supersedes before the worker sees either.
    fn drop_oldest_generation(&mut self) {
        let Some(start) = self
            .items
            .iter()
            .position(|item| matches!(item, AudioLaneItem::StreamResult(_)))
        else {
            return;
        };
        let end = self
            .items
            .iter()
            .skip(start + 1)
            .position(|item| matches!(item, AudioLaneItem::StreamResult(_)))
            .map_or(self.items.len(), |offset| start + 1 + offset);
        for item in self.items.drain(start..end) {
            match item {
                AudioLaneItem::StreamResult(_) => {
                    self.stream_results -= 1;
                    self.counters.superseded_stream_results += 1;
                }
                AudioLaneItem::Frame { payload, .. } => {
                    self.frames -= 1;
                    self.bytes -= payload.len();
                    self.counters.dropped_overflow += 1;
                }
            }
        }
    }
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Producer side: the audio lane reader and the session's control handling.
#[derive(Clone)]
pub struct AudioLaneSender {
    shared: Arc<Shared>,
}

/// Consumer side: the audio worker.
#[derive(Clone)]
pub struct AudioLaneReceiver {
    shared: Arc<Shared>,
}

/// A new, empty audio queue.
#[must_use]
pub fn audio_lane_queue() -> (AudioLaneSender, AudioLaneReceiver) {
    let shared = Arc::new(Shared::default());
    (
        AudioLaneSender {
            shared: Arc::clone(&shared),
        },
        AudioLaneReceiver { shared },
    )
}

impl AudioLaneSender {
    /// Queues one audio frame (the bytes a host audio frame carries),
    /// copying it once; [`Self::push_owned_frame`] takes the lane's buffer.
    ///
    /// # Errors
    ///
    /// The frame does not decode as an audio frame; it is counted.
    pub fn push_frame(&self, bytes: &[u8]) -> Result<(), ProtocolError> {
        self.push_owned_frame(Bytes::copy_from_slice(bytes))
    }

    /// Queues one owned audio frame; its payload is a view of `frame`, not
    /// a copy.
    ///
    /// # Errors
    ///
    /// The frame does not decode as an audio frame; it is counted.
    pub fn push_owned_frame(&self, frame: Bytes) -> Result<(), ProtocolError> {
        let header = match decode_audio_header(&frame) {
            Ok(header) => header,
            Err(error) => {
                self.shared.lock().counters.malformed += 1;
                return Err(error);
            }
        };
        let payload = if frame.len() >= AUDIO_HEADER_SIZE {
            let mut frame = frame;
            frame.advance(AUDIO_HEADER_SIZE);
            frame
        } else {
            Bytes::new()
        };
        let mut state = self.shared.lock();
        if state.closed {
            return Ok(());
        }
        state.counters.received += 1;
        state.frames += 1;
        state.bytes += payload.len();
        state.items.push_back(AudioLaneItem::Frame {
            header,
            payload,
            received_at: Instant::now(),
        });
        while state.frames > AUDIO_LANE_FRAMES || state.bytes > AUDIO_LANE_BYTES {
            let Some(index) = state
                .items
                .iter()
                .position(|item| matches!(item, AudioLaneItem::Frame { .. }))
            else {
                break;
            };
            if let Some(AudioLaneItem::Frame { payload, .. }) = state.items.remove(index) {
                state.frames -= 1;
                state.bytes -= payload.len();
                state.counters.dropped_overflow += 1;
            }
        }
        state.counters.high_water = state.counters.high_water.max(state.frames);
        drop(state);
        self.shared.ready.notify_one();
        Ok(())
    }

    /// Queues the host's audio stream decision, in order with the frames.
    /// One that follows another with no frame between replaces it; past
    /// [`AUDIO_LANE_STREAM_RESULTS`] the oldest queued generation is dropped.
    pub fn push_stream_result(&self, result: AudioStreamResultMsg) {
        let mut state = self.shared.lock();
        if state.closed {
            return;
        }
        if let Some(AudioLaneItem::StreamResult(last)) = state.items.back_mut() {
            *last = result;
            state.counters.superseded_stream_results += 1;
        } else {
            state.items.push_back(AudioLaneItem::StreamResult(result));
            state.stream_results += 1;
        }
        while state.stream_results > AUDIO_LANE_STREAM_RESULTS {
            state.drop_oldest_generation();
        }
        drop(state);
        self.shared.ready.notify_one();
    }

    /// Ends the queue; the worker drains and exits.
    pub fn close(&self) {
        self.shared.lock().closed = true;
        self.shared.ready.notify_all();
    }
}

impl AudioLaneReceiver {
    /// Takes everything queued, waiting up to `timeout` for the first item.
    /// `None` once the queue is closed and empty.
    #[must_use]
    pub fn recv_batch(&self, timeout: Duration) -> Option<Vec<AudioLaneItem>> {
        let mut state = self.shared.lock();
        if state.items.is_empty() && !state.closed {
            state = self
                .shared
                .ready
                .wait_timeout_while(state, timeout, |state| {
                    state.items.is_empty() && !state.closed
                })
                .map_or_else(|poisoned| poisoned.into_inner().0, |(state, _)| state);
        }
        if state.items.is_empty() && state.closed {
            return None;
        }
        state.frames = 0;
        state.bytes = 0;
        state.stream_results = 0;
        Some(state.items.drain(..).collect())
    }

    /// Counters so far.
    #[must_use]
    pub fn counters(&self) -> AudioLaneCounters {
        self.shared.lock().counters
    }

    /// Ends the queue from the consumer side.
    pub fn close(&self) {
        self.shared.lock().closed = true;
        self.shared.ready.notify_all();
    }

    /// A producer handle for the same queue.
    #[must_use]
    pub fn sender(&self) -> AudioLaneSender {
        AudioLaneSender {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl std::fmt::Debug for AudioLaneSender {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AudioLaneSender")
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for AudioLaneReceiver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AudioLaneReceiver")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_protocol::{AudioCodec, encode_audio_header};

    fn frame(timestamp_ms: u32, payload: usize) -> Vec<u8> {
        let mut bytes = encode_audio_header(AudioHeader {
            codec: AudioCodec::Pcm,
            timestamp_ms,
        })
        .to_vec();
        bytes.extend(std::iter::repeat_n(1_u8, payload));
        bytes
    }

    #[test]
    fn overflow_drops_the_oldest_frame_and_keeps_stream_results() {
        let (sender, receiver) = audio_lane_queue();
        sender.push_stream_result(AudioStreamResultMsg::disabled(
            arcen_protocol::messages::AudioStreamReason::NotNegotiated,
        ));
        for timestamp in 0..(AUDIO_LANE_FRAMES as u32 + 3) {
            sender.push_frame(&frame(timestamp, 100)).unwrap();
        }
        let batch = receiver.recv_batch(Duration::from_millis(1)).unwrap();
        assert!(matches!(batch[0], AudioLaneItem::StreamResult(_)));
        let first_timestamp = batch.iter().find_map(|item| match item {
            AudioLaneItem::Frame { header, .. } => Some(header.timestamp_ms),
            AudioLaneItem::StreamResult(_) => None,
        });
        assert_eq!(first_timestamp, Some(3));
        assert_eq!(receiver.counters().dropped_overflow, 3);
    }

    fn decision(reason: arcen_protocol::messages::AudioStreamReason) -> AudioStreamResultMsg {
        AudioStreamResultMsg::disabled(reason)
    }

    fn shape(batch: &[AudioLaneItem]) -> Vec<String> {
        batch
            .iter()
            .map(|item| match item {
                AudioLaneItem::Frame { header, .. } => format!("f{}", header.timestamp_ms),
                AudioLaneItem::StreamResult(result) => format!("d{:?}", result.reason),
            })
            .collect()
    }

    #[test]
    fn a_flood_of_stream_decisions_never_grows_the_queue() {
        use arcen_protocol::messages::AudioStreamReason;
        let (sender, receiver) = audio_lane_queue();
        // Decisions with no audio between: only the newest waits.
        for _ in 0..10_000 {
            sender.push_stream_result(decision(AudioStreamReason::NotNegotiated));
        }
        sender.push_stream_result(decision(AudioStreamReason::CaptureUnavailable));
        let batch = receiver.recv_batch(Duration::from_millis(1)).unwrap();
        assert_eq!(
            shape(&batch),
            vec![format!("d{:?}", AudioStreamReason::CaptureUnavailable)]
        );
        // Decisions between frames: at most the bound waits, and what is
        // dropped goes whole with its generation.
        for generation in 0..10_000_u32 {
            sender.push_stream_result(decision(AudioStreamReason::NotNegotiated));
            sender.push_frame(&frame(generation, 10)).unwrap();
        }
        let batch = receiver.recv_batch(Duration::from_millis(1)).unwrap();
        let decisions = batch
            .iter()
            .filter(|item| matches!(item, AudioLaneItem::StreamResult(_)))
            .count();
        assert_eq!(decisions, AUDIO_LANE_STREAM_RESULTS);
        assert!(batch.len() <= AUDIO_LANE_STREAM_RESULTS + AUDIO_LANE_FRAMES);
        // Every frame still follows the decision it was sent after.
        let names = shape(&batch);
        assert!(names[0].starts_with('d'), "{names:?}");
        assert_eq!(names.last().map(String::as_str), Some("f9999"));
        assert!(receiver.counters().superseded_stream_results >= 10_000);
    }

    #[test]
    fn a_frame_is_never_left_behind_another_generations_decision() {
        use arcen_protocol::messages::AudioStreamReason;
        let (sender, receiver) = audio_lane_queue();
        sender.push_frame(&frame(0, 10)).unwrap();
        for generation in 1..=(AUDIO_LANE_STREAM_RESULTS as u32 + 1) {
            sender.push_stream_result(decision(AudioStreamReason::NotNegotiated));
            sender.push_frame(&frame(generation, 10)).unwrap();
        }
        let batch = receiver.recv_batch(Duration::from_millis(1)).unwrap();
        // The oldest decision went with its own frame (1); the frame from
        // before any decision (0) keeps playing under the current codec.
        assert_eq!(
            shape(&batch)
                .into_iter()
                .filter(|name| name.starts_with('f'))
                .collect::<Vec<_>>(),
            vec!["f0", "f2", "f3", "f4", "f5"]
        );
        assert_eq!(shape(&batch)[1].chars().next(), Some('d'));
    }

    #[test]
    fn a_closed_queue_ends_the_worker_after_draining() {
        let (sender, receiver) = audio_lane_queue();
        sender.push_frame(&frame(1, 10)).unwrap();
        sender.close();
        assert_eq!(
            receiver.recv_batch(Duration::from_millis(1)).unwrap().len(),
            1
        );
        assert!(receiver.recv_batch(Duration::from_millis(1)).is_none());
    }

    #[test]
    fn a_malformed_frame_is_counted_not_queued() {
        let (sender, receiver) = audio_lane_queue();
        assert!(sender.push_frame(&[0x10]).is_err());
        assert_eq!(receiver.counters().malformed, 1);
        assert!(
            receiver
                .recv_batch(Duration::from_millis(1))
                .unwrap()
                .is_empty()
        );
    }
}
