// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

#![allow(
    clippy::expect_used,
    clippy::missing_panics_doc,
    clippy::missing_errors_doc,
    reason = "a poisoned media inbox lock is unrecoverable; moved verbatim from the macOS Deck"
)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arcen_protocol::messages::{MAX_MULTI_MONITOR_COUNT, ServedStreamPipeline, ServerHelloMsg};
use arcen_protocol::{
    AUDIO_HEADER_SIZE, AudioHeader, FrameType, ProtocolError, VideoHeader, decode_audio_header,
    decode_video_header,
};
use bytes::Bytes;

/// Matches the shared pipeline contract (`arcen_media::video::pipeline::
/// DECK_BURST_ABSORB`): ~500 ms at 60 fps, so the burst a Wi-Fi stall
/// releases is decoded rather than discarded. The decoder drains far faster
/// than real time, so a deep inbox holds frames only across such a burst.
pub const VIDEO_PACKET_LIMIT: usize = 30;
pub const VIDEO_BYTE_LIMIT: usize = 64 * 1024 * 1024;
pub const HDR_VIDEO_PACKET_LIMIT: usize = 30;
pub const HDR_VIDEO_BYTE_LIMIT: usize = 128 * 1024 * 1024;
pub const AUDIO_PACKET_LIMIT: usize = 8;
pub const AUDIO_BYTE_LIMIT: usize = 32 * 1024;
/// Canvas record bytes the inbox holds across monitors (four records of
/// the largest size). Canvas records are never dropped on their own: past
/// this the monitor's queued records are discarded and its canvas waits
/// for the next reset (ADR 0028 §5).
pub const CANVAS_BYTE_LIMIT: usize = 4 * arcen_protocol::canvas::MAX_CANVAS_FRAME_BYTES;

const MEDIA_BURST_GAP: Duration = Duration::from_millis(2);

/// Which wire video routes (monitor ids) one connection's inbox accepts.
/// A packet on any other route is refused before it is queued, before it is
/// charged to any route's budget and before it can supersede anything
/// queued, so a Pier cannot make the Deck hold video for monitors it never
/// negotiated.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum VideoRouteAdmission {
    /// Before the Pier's hello has been read: route 0 and, first come, at
    /// most [`MAX_MULTI_MONITOR_COUNT`] other routes.
    #[default]
    Unverified,
    /// A session without an applied multi-monitor topology: route 0 only.
    Legacy,
    /// A session with an applied multi-monitor topology: route 0 and each
    /// applied monitor, at the topology's generation and that monitor's own
    /// stream epoch (the media worker's router applies the same fence).
    Applied {
        generation: u64,
        epochs: BTreeMap<u16, u64>,
    },
}

impl VideoRouteAdmission {
    /// The routes the Pier's hello negotiated. A hello whose multi-monitor
    /// capability does not decode admits route 0 only.
    #[must_use]
    pub fn from_server_hello(hello: &ServerHelloMsg) -> Self {
        let Ok(Some(capability)) = hello.multi_monitor_v1() else {
            return Self::Legacy;
        };
        capability
            .applied_topology()
            .map_or(Self::Legacy, |applied| Self::Applied {
                generation: applied.topology_generation(),
                epochs: applied
                    .monitors()
                    .iter()
                    .map(|monitor| (monitor.session_monitor_id, monitor.media_plan.stream_epoch))
                    .collect(),
            })
    }

    /// Whether `monitor_id` may be one of this connection's routes at all.
    fn names(&self, monitor_id: u16) -> bool {
        monitor_id == 0
            || match self {
                Self::Unverified => true,
                Self::Legacy => false,
                Self::Applied { epochs, .. } => epochs.contains_key(&monitor_id),
            }
    }

    fn admits(&self, header: &VideoHeader, seen_routes: &BTreeSet<u16>) -> bool {
        let monitor_id = header.monitor_id;
        if monitor_id == 0 {
            return true;
        }
        match self {
            Self::Unverified => {
                seen_routes.contains(&monitor_id)
                    || seen_routes.iter().filter(|route| **route != 0).count()
                        < MAX_MULTI_MONITOR_COUNT
            }
            Self::Legacy => false,
            Self::Applied { generation, epochs } => {
                header.topology_generation == *generation
                    && epochs.get(&monitor_id) == Some(&header.stream_epoch)
            }
        }
    }
}

/// One media record, sharing the lane's buffer: a payload is a view of the
/// received frame after its header, never a copy of it (R2-15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaPacket {
    Video {
        header: VideoHeader,
        payload: Bytes,
    },
    Audio {
        header: AudioHeader,
        payload: Bytes,
    },
    /// A canvas record (ADR 0028), whole; decoded by the media worker.
    Canvas {
        monitor_id: u16,
        bytes: Bytes,
    },
}

impl MediaPacket {
    #[must_use]
    pub fn timestamp_ms(&self) -> u32 {
        match self {
            Self::Video { header, .. } => header.timestamp_ms,
            Self::Audio { header, .. } => header.timestamp_ms,
            Self::Canvas { .. } => 0,
        }
    }

    #[must_use]
    pub fn payload_len(&self) -> usize {
        match self {
            Self::Video { payload, .. } | Self::Audio { payload, .. } => payload.len(),
            Self::Canvas { bytes, .. } => bytes.len(),
        }
    }

    #[must_use]
    pub fn payload(&self) -> &[u8] {
        match self {
            Self::Video { payload, .. } | Self::Audio { payload, .. } => &payload[..],
            Self::Canvas { bytes, .. } => &bytes[..],
        }
    }
}

/// [`parse_media_frame`] of a borrowed record, which it copies once.
pub fn parse_media_packet(data: &[u8]) -> Result<Option<MediaPacket>, ProtocolError> {
    parse_media_frame(Bytes::copy_from_slice(data))
}

/// `data` from `offset` on, sharing its buffer; empty past its end.
fn tail(data: &Bytes, offset: usize) -> Bytes {
    if offset <= data.len() {
        data.slice(offset..)
    } else {
        Bytes::new()
    }
}

/// Parses one owned media record without copying its payload.
pub fn parse_media_frame(data: Bytes) -> Result<Option<MediaPacket>, ProtocolError> {
    let Some(frame_type) = data.first().copied() else {
        return Err(ProtocolError::ShortHeader);
    };
    match FrameType::try_from(frame_type)? {
        FrameType::Audio => {
            let header = decode_audio_header(&data)?;
            Ok(Some(MediaPacket::Audio {
                header,
                payload: tail(&data, AUDIO_HEADER_SIZE),
            }))
        }
        FrameType::VideoFull
        | FrameType::VideoH264
        | FrameType::VideoH265
        | FrameType::VideoAv1
        | FrameType::RegionVideoFull
        | FrameType::RegionVideoH264
        | FrameType::RegionVideoH265
        | FrameType::RegionVideoAv1 => {
            let header = decode_video_header(&data)?;
            Ok(Some(MediaPacket::Video {
                header,
                payload: tail(&data, header.encoded_len()),
            }))
        }
        FrameType::Clipboard
        | FrameType::HidDeviceAdded
        | FrameType::HidDeviceRemoved
        | FrameType::HidReport
        | FrameType::UsbBridgeUrbSubmit
        | FrameType::UsbBridgeUrbCancel
        | FrameType::UsbBridgeUrbComplete
        | FrameType::CursorUpdate
        | FrameType::CursorPosition
        // Refinement records are consumed before the frame queue (ADR 0016
        // R2) and are never granted to this Deck yet.
        | FrameType::RefineFence
        | FrameType::RefineTiles
        | FrameType::RefineDigest
        | FrameType::RefineBarrier
        | FrameType::AudioUpstream => Err(ProtocolError::UnknownFrameType(frame_type)),
        // Canvas records (ADR 0028) are queued whole; the inbox refuses
        // them for a connection that did not send `canvas_v1`.
        FrameType::Canvas => crate::canvas::record_monitor(&data)
            .map(|monitor_id| {
                Some(MediaPacket::Canvas {
                    monitor_id,
                    bytes: data,
                })
            })
            .ok_or(ProtocolError::ShortHeader),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IncomingMediaTelemetry {
    pub video_received: u64,
    pub audio_received: u64,
    pub video_dropped_packets: u64,
    pub video_dropped_bytes: u64,
    pub video_superseded_packets: u64,
    pub video_superseded_bytes: u64,
    pub audio_dropped_packets: u64,
    pub audio_dropped_bytes: u64,
    pub malformed_packets: u64,
    pub malformed_video_packets: u64,
    pub malformed_audio_packets: u64,
    /// Video packets refused because their route was not negotiated
    /// ([`VideoRouteAdmission`]); also counted in `video_dropped_*`.
    pub video_unrouted_packets: u64,
    /// Canvas records queued (ADR 0028).
    pub canvas_received: u64,
    /// Canvas records discarded before the media worker: superseded by a
    /// reset of their monitor, discarded by an overflow, or arriving while
    /// their monitor waits for a reset.
    pub canvas_dropped: u64,
    /// Times the canvas queue overflowed and a monitor's canvas was lost.
    pub canvas_overflow_events: u64,
    /// Canvas record bytes queued now.
    pub canvas_bytes: usize,
    pub video_loss_epochs: u64,
    pub video_queue_overflow_events: u64,
    pub video_overflow_last_oldest_age_ms: u64,
    pub video_overflow_max_oldest_age_ms: u64,
    pub video_overflow_last_burst_packets: usize,
    pub video_enqueue_burst_high_water: usize,
    pub audio_enqueue_burst_high_water: usize,
    pub video_depth: usize,
    pub video_bytes: usize,
    pub audio_depth: usize,
    pub audio_bytes: usize,
    pub video_high_water_depth: usize,
    pub video_high_water_bytes: usize,
    pub audio_high_water_depth: usize,
    pub audio_high_water_bytes: usize,
}

#[derive(Debug)]
pub struct IncomingMediaBatch {
    pub video: Vec<(VideoHeader, Bytes)>,
    /// Canvas records `(monitor, record)`, in lane order.
    pub canvas: Vec<(u16, Bytes)>,
    /// Monitors whose queued canvas records were discarded since the last
    /// batch: their canvas is lost until a reset.
    pub canvas_lost_monitor_ids: Vec<u16>,
    pub audio: Vec<(AudioHeader, Bytes)>,
    pub video_discontinuity: bool,
    pub video_discontinuity_monitor_ids: Vec<u16>,
    pub idr_needed: bool,
    pub idr_needed_monitor_ids: Vec<u16>,
    pub malformed_error: Option<String>,
    pub telemetry: IncomingMediaTelemetry,
    /// How long the oldest video packet of the batch waited in the inbox:
    /// how far the decoder is behind the stream (`None` without video).
    pub oldest_video_wait: Option<Duration>,
    /// The largest root stream this Deck asked for since the last batch
    /// (each side; [`IncomingMediaSender::note_display_request`]), to raise
    /// the root bound before any video of this batch is decoded.
    pub display_request: Option<(u32, u32)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IncomingMediaEnqueue {
    pub accepted: bool,
    pub notify: bool,
}

#[derive(Clone)]
pub struct IncomingMediaSender {
    shared: Arc<SharedInbox>,
    audio_lane: crate::runtime::audio_lane::AudioLaneSender,
}

pub struct IncomingMediaReceiver {
    shared: Arc<SharedInbox>,
    audio_lane: crate::runtime::audio_lane::AudioLaneReceiver,
}

struct SharedInbox {
    inner: Mutex<InboxInner>,
    /// Exact still image (lossless refinement, ADR 0016) for this
    /// connection: one state owner shared by the lane readers, the decode
    /// worker, the presenter and the session.
    refine: arcen_media::refine::hub::DeckRefineHub,
    /// What this connection advertised for the canvas (ADR 0028); canvas
    /// records are queued only when it was requested.
    canvas: Mutex<crate::canvas::CanvasRequest>,
}

struct InboxInner {
    limits: IncomingMediaLimits,
    /// Each packet with the instant it was queued.
    video: VecDeque<(VideoHeader, Bytes, Instant)>,
    audio: VecDeque<(AudioHeader, Bytes)>,
    canvas: VecDeque<(u16, Bytes)>,
    canvas_accepting: bool,
    /// Monitors whose canvas records are discarded until their next reset.
    canvas_awaiting_reset: BTreeSet<u16>,
    pending_canvas_lost: BTreeSet<u16>,
    video_bytes: usize,
    audio_bytes: usize,
    canvas_bytes: usize,
    telemetry: IncomingMediaTelemetry,
    routes: VideoRouteAdmission,
    seen_video_routes: BTreeSet<u16>,
    awaiting_keyframes: BTreeSet<u16>,
    pending_video_discontinuities: BTreeSet<u16>,
    pending_idr_routes: BTreeSet<u16>,
    malformed_error: Option<String>,
    telemetry_dirty: bool,
    notified: bool,
    video_first_enqueued_at: Option<Instant>,
    last_video_enqueued_at: Option<Instant>,
    current_video_burst_packets: usize,
    last_audio_enqueued_at: Option<Instant>,
    current_audio_burst_packets: usize,
    display_request: Option<(u32, u32)>,
}

#[derive(Debug, Clone, Copy)]
pub struct IncomingMediaLimits {
    pub video_packets: usize,
    pub video_bytes: usize,
    pub audio_packets: usize,
    pub audio_bytes: usize,
}

impl IncomingMediaLimits {
    #[must_use]
    pub const fn new(
        video_packets: usize,
        video_bytes: usize,
        audio_packets: usize,
        audio_bytes: usize,
    ) -> Self {
        Self {
            video_packets,
            video_bytes,
            audio_packets,
            audio_bytes,
        }
    }

    pub fn for_pipeline(pipeline: Option<&ServedStreamPipeline>) -> Self {
        pipeline
            .and_then(arcen_media::video::PipelineId::from_served_wire)
            .map_or_else(Self::default, |pipeline| {
                let queue = arcen_media::video::pipeline_contract(pipeline).queue;
                Self::new(
                    queue.deck_video_packets,
                    queue.deck_video_bytes,
                    AUDIO_PACKET_LIMIT,
                    AUDIO_BYTE_LIMIT,
                )
            })
    }
}

impl Default for IncomingMediaLimits {
    fn default() -> Self {
        Self::new(
            VIDEO_PACKET_LIMIT,
            VIDEO_BYTE_LIMIT,
            AUDIO_PACKET_LIMIT,
            AUDIO_BYTE_LIMIT,
        )
    }
}

#[must_use]
pub fn incoming_media_inbox() -> (IncomingMediaSender, IncomingMediaReceiver) {
    incoming_media_inbox_with_limits(IncomingMediaLimits::default())
}

#[must_use]
pub fn incoming_media_inbox_with_limits(
    limits: IncomingMediaLimits,
) -> (IncomingMediaSender, IncomingMediaReceiver) {
    let shared = Arc::new(SharedInbox {
        inner: Mutex::new(InboxInner {
            limits: IncomingMediaLimits {
                video_packets: limits.video_packets.max(1),
                video_bytes: limits.video_bytes.max(1),
                audio_packets: limits.audio_packets.max(1),
                audio_bytes: limits.audio_bytes.max(1),
            },
            video: VecDeque::with_capacity(limits.video_packets.max(1)),
            audio: VecDeque::with_capacity(limits.audio_packets.max(1)),
            canvas: VecDeque::new(),
            canvas_accepting: false,
            canvas_awaiting_reset: BTreeSet::new(),
            pending_canvas_lost: BTreeSet::new(),
            video_bytes: 0,
            audio_bytes: 0,
            canvas_bytes: 0,
            telemetry: IncomingMediaTelemetry::default(),
            routes: VideoRouteAdmission::default(),
            seen_video_routes: BTreeSet::new(),
            awaiting_keyframes: BTreeSet::from([0]),
            pending_video_discontinuities: BTreeSet::new(),
            pending_idr_routes: BTreeSet::new(),
            malformed_error: None,
            telemetry_dirty: false,
            notified: false,
            video_first_enqueued_at: None,
            last_video_enqueued_at: None,
            current_video_burst_packets: 0,
            last_audio_enqueued_at: None,
            current_audio_burst_packets: 0,
            display_request: None,
        }),
        refine: arcen_media::refine::hub::DeckRefineHub::new(),
        canvas: Mutex::new(crate::canvas::CanvasRequest::default()),
    });
    let (audio_sender, audio_receiver) = crate::runtime::audio_lane::audio_lane_queue();
    (
        IncomingMediaSender {
            shared: Arc::clone(&shared),
            audio_lane: audio_sender,
        },
        IncomingMediaReceiver {
            shared,
            audio_lane: audio_receiver,
        },
    )
}

impl IncomingMediaReceiver {
    /// This connection's exact-still-image hub.
    #[must_use]
    pub fn refine(&self) -> &arcen_media::refine::hub::DeckRefineHub {
        &self.shared.refine
    }

    /// What this connection advertised for the canvas.
    #[must_use]
    pub fn canvas_request(&self) -> crate::canvas::CanvasRequest {
        self.shared
            .canvas
            .lock()
            .expect("media inbox poisoned")
            .clone()
    }

    /// Canvas record bytes queued for `monitor_id` and not yet taken.
    #[must_use]
    pub fn canvas_queued_bytes(&self, monitor_id: u16) -> u64 {
        let inner = self.shared.inner.lock().expect("media inbox poisoned");
        inner
            .canvas
            .iter()
            .filter(|(monitor, _)| *monitor == monitor_id)
            .map(|(_, bytes)| bytes.len() as u64)
            .sum()
    }
}

impl IncomingMediaSender {
    /// This connection's exact-still-image hub.
    #[must_use]
    pub fn refine(&self) -> &arcen_media::refine::hub::DeckRefineHub {
        &self.shared.refine
    }

    /// The audio-output lane's own queue, drained by the audio worker, never
    /// by the video decoder (ADR 0014).
    #[must_use]
    pub fn audio_lane(&self) -> &crate::runtime::audio_lane::AudioLaneSender {
        &self.audio_lane
    }

    /// Records what this connection advertised for the canvas (ADR 0028),
    /// before any record can arrive. Canvas records are queued only when it
    /// was requested; otherwise they are malformed media, as before.
    pub fn set_canvas_request(&self, request: crate::canvas::CanvasRequest) {
        let accepting = request.capability().is_some();
        *self.shared.canvas.lock().expect("media inbox poisoned") = request;
        self.shared
            .inner
            .lock()
            .expect("media inbox poisoned")
            .canvas_accepting = accepting;
    }

    /// This Deck is about to ask the Pier for a `width` x `height` root
    /// stream (`display_update`). Noted before the request leaves, so the
    /// batch that holds the first picture at the new size carries it too
    /// (`crate::decode::RootStreamBound`). A size with a zero side is no
    /// request.
    pub fn note_display_request(&self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let mut inner = self.shared.inner.lock().expect("media inbox poisoned");
        inner.display_request = Some(
            inner
                .display_request
                .map_or((width, height), |(w, h)| (w.max(width), h.max(height))),
        );
    }

    pub fn set_limits(&self, limits: IncomingMediaLimits) {
        let mut inner = self.shared.inner.lock().expect("media inbox poisoned");
        inner.limits = IncomingMediaLimits {
            video_packets: limits.video_packets.max(1),
            video_bytes: limits.video_bytes.max(1),
            audio_packets: limits.audio_packets.max(1),
            audio_bytes: limits.audio_bytes.max(1),
        };
    }

    /// Fixes the routes this connection admits, from the Pier's hello,
    /// before any video lane is read. Anything already queued on a route it
    /// does not admit is dropped, with its route state.
    pub fn set_video_routes(&self, routes: VideoRouteAdmission) {
        let mut inner = self.shared.inner.lock().expect("media inbox poisoned");
        let refused: Vec<u16> = inner
            .seen_video_routes
            .iter()
            .copied()
            .filter(|&monitor_id| !routes.names(monitor_id))
            .collect();
        inner.routes = routes;
        for monitor_id in refused {
            let (packets, bytes) = inner.clear_video_route(monitor_id);
            inner.telemetry.video_dropped_packets += packets as u64;
            inner.telemetry.video_dropped_bytes += bytes as u64;
            inner.seen_video_routes.remove(&monitor_id);
            inner.awaiting_keyframes.remove(&monitor_id);
            inner.pending_video_discontinuities.remove(&monitor_id);
            inner.pending_idr_routes.remove(&monitor_id);
            inner.telemetry_dirty = true;
        }
    }

    /// [`Self::enqueue_frame`] of a borrowed record, which it copies once.
    pub fn enqueue_bytes(&self, bytes: &[u8]) -> Result<IncomingMediaEnqueue, ProtocolError> {
        self.enqueue_frame(Bytes::copy_from_slice(bytes))
    }

    /// Queues one owned lane record; its payload keeps the lane's buffer.
    pub fn enqueue_frame(&self, frame: Bytes) -> Result<IncomingMediaEnqueue, ProtocolError> {
        match parse_media_frame(frame)? {
            Some(MediaPacket::Canvas { .. })
                if !self
                    .shared
                    .inner
                    .lock()
                    .expect("media inbox poisoned")
                    .canvas_accepting =>
            {
                Err(ProtocolError::UnknownFrameType(FrameType::Canvas as u8))
            }
            Some(packet) => Ok(self.enqueue(packet)),
            None => Ok(IncomingMediaEnqueue::default()),
        }
    }

    #[must_use]
    pub fn enqueue(&self, packet: MediaPacket) -> IncomingMediaEnqueue {
        self.enqueue_at(packet, Instant::now())
    }

    fn enqueue_at(&self, packet: MediaPacket, now: Instant) -> IncomingMediaEnqueue {
        let mut inner = self.shared.inner.lock().expect("media inbox poisoned");
        let accepted = match packet {
            MediaPacket::Video { header, payload } => inner.enqueue_video(header, payload, now),
            MediaPacket::Audio { header, payload } => inner.enqueue_audio(header, payload, now),
            MediaPacket::Canvas { monitor_id, bytes } => inner.enqueue_canvas(monitor_id, bytes),
        };
        let notify = !inner.notified && inner.has_work();
        if notify {
            inner.notified = true;
        }
        IncomingMediaEnqueue { accepted, notify }
    }

    #[must_use]
    pub fn snapshot(&self) -> IncomingMediaTelemetry {
        self.shared
            .inner
            .lock()
            .expect("media inbox poisoned")
            .current_telemetry()
    }

    #[must_use]
    pub fn record_malformed(&self, bytes: &[u8], error: String) -> IncomingMediaEnqueue {
        let mut inner = self.shared.inner.lock().expect("media inbox poisoned");
        inner.telemetry.malformed_packets += 1;
        inner.malformed_error = Some(error);
        inner.telemetry_dirty = true;
        if bytes.first().copied() == Some(FrameType::Audio as u8) {
            inner.telemetry.malformed_audio_packets += 1;
            inner.telemetry.audio_dropped_packets += 1;
            inner.telemetry.audio_dropped_bytes += bytes.len() as u64;
        } else {
            inner.telemetry.malformed_video_packets += 1;
            inner.telemetry.video_dropped_packets += inner.video.len() as u64 + 1;
            inner.telemetry.video_dropped_bytes += inner.video_bytes as u64 + bytes.len() as u64;
            inner.video.clear();
            inner.video_bytes = 0;
            inner.video_first_enqueued_at = None;
            let routes = if inner.seen_video_routes.is_empty() {
                vec![0]
            } else {
                inner.seen_video_routes.iter().copied().collect()
            };
            for monitor_id in routes {
                inner.mark_video_loss(monitor_id);
            }
        }
        let notify = !inner.notified;
        if notify {
            inner.notified = true;
        }
        IncomingMediaEnqueue {
            accepted: false,
            notify,
        }
    }
}

impl IncomingMediaReceiver {
    /// The audio worker's side of the audio-output lane queue.
    #[must_use]
    pub fn audio_lane(&self) -> &crate::runtime::audio_lane::AudioLaneReceiver {
        &self.audio_lane
    }

    #[must_use]
    pub fn take_batch(&self) -> IncomingMediaBatch {
        self.take_batch_at(Instant::now())
    }

    /// The decoder fell behind the stream ([`crate::runtime::decode_lag`]):
    /// each route in `monitor_ids` drops what it has queued, and every
    /// packet until its next keyframe on arrival. `skipped` counts the
    /// packets and bytes the worker dropped from the batch it took.
    pub fn skip_to_keyframe(&self, monitor_ids: &[u16], skipped: (u64, u64)) {
        let mut inner = self.shared.inner.lock().expect("media inbox poisoned");
        let (mut packets, mut bytes) = skipped;
        for &monitor_id in monitor_ids {
            let keyframe_queued = inner
                .video
                .iter()
                .any(|(header, _, _)| header.monitor_id == monitor_id && header.is_keyframe());
            if keyframe_queued {
                // The next batch starts at it.
                continue;
            }
            let (cleared, cleared_bytes) = inner.clear_video_route(monitor_id);
            packets += cleared as u64;
            bytes += cleared_bytes as u64;
            inner.awaiting_keyframes.insert(monitor_id);
        }
        inner.telemetry.video_dropped_packets += packets;
        inner.telemetry.video_dropped_bytes += bytes;
        inner.telemetry_dirty = true;
    }

    fn take_batch_at(&self, now: Instant) -> IncomingMediaBatch {
        let mut inner = self.shared.inner.lock().expect("media inbox poisoned");
        let oldest_video_wait = inner
            .video
            .iter()
            .map(|(_, _, queued)| *queued)
            .min()
            .map(|queued| now.saturating_duration_since(queued));
        let video = inner
            .video
            .drain(..)
            .map(|(header, payload, _)| (header, payload))
            .collect();
        let audio = inner.audio.drain(..).collect();
        let canvas = inner.canvas.drain(..).collect();
        inner.canvas_bytes = 0;
        let canvas_lost_monitor_ids = std::mem::take(&mut inner.pending_canvas_lost)
            .into_iter()
            .collect();
        let video_discontinuity_monitor_ids = inner
            .pending_video_discontinuities
            .iter()
            .copied()
            .collect::<Vec<_>>();
        let video_discontinuity = !video_discontinuity_monitor_ids.is_empty();
        inner.pending_video_discontinuities.clear();
        let idr_needed_monitor_ids = inner.pending_idr_routes.iter().copied().collect::<Vec<_>>();
        let idr_needed = !idr_needed_monitor_ids.is_empty();
        let malformed_error = inner.malformed_error.take();
        inner.video_bytes = 0;
        inner.audio_bytes = 0;
        inner.video_first_enqueued_at = None;
        inner.telemetry_dirty = false;
        inner.notified = false;
        IncomingMediaBatch {
            video,
            canvas,
            canvas_lost_monitor_ids,
            audio,
            video_discontinuity,
            video_discontinuity_monitor_ids,
            idr_needed,
            idr_needed_monitor_ids,
            malformed_error,
            telemetry: inner.current_telemetry(),
            oldest_video_wait,
            display_request: inner.display_request.take(),
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> IncomingMediaTelemetry {
        self.shared
            .inner
            .lock()
            .expect("media inbox poisoned")
            .current_telemetry()
    }
}

impl InboxInner {
    fn enqueue_video(&mut self, header: VideoHeader, payload: Bytes, now: Instant) -> bool {
        self.telemetry.video_received += 1;
        self.observe_video_arrival(now);
        let monitor_id = header.monitor_id;
        if !self.routes.admits(&header, &self.seen_video_routes) {
            self.telemetry.video_unrouted_packets += 1;
            self.telemetry.video_dropped_packets += 1;
            self.telemetry.video_dropped_bytes += payload.len() as u64;
            self.telemetry_dirty = true;
            return false;
        }
        let first_for_route = self.seen_video_routes.insert(monitor_id);
        if first_for_route {
            self.awaiting_keyframes.insert(monitor_id);
        }
        let packet_bytes = payload.len();
        let is_keyframe = header.is_keyframe();

        if !is_keyframe && self.awaiting_keyframes.contains(&monitor_id) {
            self.telemetry.video_dropped_packets += 1;
            self.telemetry.video_dropped_bytes += packet_bytes as u64;
            return false;
        }

        if packet_bytes > self.limits.video_bytes {
            let (cleared, cleared_bytes) = self.clear_video_route(monitor_id);
            self.telemetry.video_dropped_packets += cleared as u64 + 1;
            self.telemetry.video_dropped_bytes += cleared_bytes as u64 + packet_bytes as u64;
            self.mark_video_loss(monitor_id);
            return false;
        }

        if is_keyframe {
            let (cleared, cleared_bytes) = self.clear_video_route(monitor_id);
            self.telemetry.video_superseded_packets += cleared as u64;
            self.telemetry.video_superseded_bytes += cleared_bytes as u64;
            self.awaiting_keyframes.remove(&monitor_id);
            self.pending_idr_routes.remove(&monitor_id);
            // Its own route is empty now; room comes from other routes.
            self.make_attachment_room(monitor_id, packet_bytes, now);
            if self.video.is_empty() {
                self.video_first_enqueued_at = Some(now);
            }
            self.video_bytes += packet_bytes;
            self.video.push_back((header, payload, now));
            self.update_high_water();
            return true;
        }

        let (route_packets, route_bytes) = self.video_route_usage(monitor_id);
        let exceeds_packets = route_packets >= self.limits.video_packets;
        let exceeds_bytes = route_bytes
            .checked_add(packet_bytes)
            .is_none_or(|bytes| bytes > self.limits.video_bytes);
        if exceeds_packets || exceeds_bytes {
            self.record_video_overflow(now);
            let (cleared, cleared_bytes) = self.clear_video_route(monitor_id);
            self.telemetry.video_dropped_packets += cleared as u64 + 1;
            self.telemetry.video_dropped_bytes += cleared_bytes as u64 + packet_bytes as u64;
            self.mark_video_loss(monitor_id);
            return false;
        }

        if !self.make_attachment_room(monitor_id, packet_bytes, now) {
            // This route held the most and lost its chain: the delta
            // cannot be decoded without it.
            self.telemetry.video_dropped_packets += 1;
            self.telemetry.video_dropped_bytes += packet_bytes as u64;
            return false;
        }
        if self.video.is_empty() {
            self.video_first_enqueued_at = Some(now);
        }
        self.video_bytes += packet_bytes;
        self.video.push_back((header, payload, now));
        self.update_high_water();
        true
    }

    /// Video packets the inbox holds across every route: one route's
    /// limit for each monitor a session may negotiate.
    const fn attachment_video_packets(&self) -> usize {
        self.limits
            .video_packets
            .saturating_mul(MAX_MULTI_MONITOR_COUNT)
    }

    /// Keeps the whole inbox within the attachment-wide budget (the
    /// pipeline's video bytes, [`Self::attachment_video_packets`]) before
    /// `packet_bytes` more are queued, by discarding whole prediction
    /// chains, the route holding the most bytes first, each with its own
    /// loss and keyframe request. Returns `false` when `monitor_id`'s own
    /// chain was discarded.
    fn make_attachment_room(&mut self, monitor_id: u16, packet_bytes: usize, now: Instant) -> bool {
        let mut kept_own_chain = true;
        while self.video.len() >= self.attachment_video_packets()
            || self
                .video_bytes
                .checked_add(packet_bytes)
                .is_none_or(|bytes| bytes > self.limits.video_bytes)
        {
            let Some(largest) = self.largest_video_route() else {
                break;
            };
            self.record_video_overflow(now);
            let (cleared, cleared_bytes) = self.clear_video_route(largest);
            self.telemetry.video_dropped_packets += cleared as u64;
            self.telemetry.video_dropped_bytes += cleared_bytes as u64;
            self.mark_video_loss(largest);
            kept_own_chain &= largest != monitor_id;
        }
        kept_own_chain
    }

    /// The route holding the most queued bytes (the lowest id on a tie).
    fn largest_video_route(&self) -> Option<u16> {
        let mut usage: BTreeMap<u16, usize> = BTreeMap::new();
        for (header, payload, _) in &self.video {
            let bytes = usage.entry(header.monitor_id).or_default();
            *bytes = bytes.saturating_add(payload.len());
        }
        usage
            .into_iter()
            .max_by(|(left_id, left), (right_id, right)| {
                left.cmp(right).then_with(|| right_id.cmp(left_id))
            })
            .map(|(monitor_id, _)| monitor_id)
    }

    /// Queues one canvas record. A reset supersedes what its monitor has
    /// queued (it starts the canvas over) and ends a wait for one; past
    /// [`CANVAS_BYTE_LIMIT`] the monitor's queued records are discarded and
    /// its canvas is lost until the next reset.
    fn enqueue_canvas(&mut self, monitor_id: u16, bytes: Bytes) -> bool {
        self.telemetry.canvas_received += 1;
        self.telemetry_dirty = true;
        let reset = crate::canvas::record_is_reset(&bytes);
        if reset {
            let (cleared, _) = self.clear_canvas_monitor(monitor_id);
            self.telemetry.canvas_dropped += cleared;
            self.canvas_awaiting_reset.remove(&monitor_id);
        } else if self.canvas_awaiting_reset.contains(&monitor_id) {
            self.telemetry.canvas_dropped += 1;
            return false;
        }
        if self
            .canvas_bytes
            .checked_add(bytes.len())
            .is_none_or(|total| total > CANVAS_BYTE_LIMIT)
        {
            let (cleared, _) = self.clear_canvas_monitor(monitor_id);
            self.telemetry.canvas_dropped += cleared + 1;
            self.telemetry.canvas_overflow_events += 1;
            self.canvas_awaiting_reset.insert(monitor_id);
            self.pending_canvas_lost.insert(monitor_id);
            return false;
        }
        self.canvas_bytes += bytes.len();
        self.canvas.push_back((monitor_id, bytes));
        true
    }

    fn clear_canvas_monitor(&mut self, monitor_id: u16) -> (u64, usize) {
        let mut records = 0_u64;
        let mut bytes = 0_usize;
        self.canvas.retain(|(monitor, record)| {
            if *monitor == monitor_id {
                records += 1;
                bytes += record.len();
                false
            } else {
                true
            }
        });
        self.canvas_bytes = self.canvas_bytes.saturating_sub(bytes);
        (records, bytes)
    }

    fn enqueue_audio(&mut self, header: AudioHeader, payload: Bytes, now: Instant) -> bool {
        self.telemetry.audio_received += 1;
        self.observe_audio_arrival(now);
        let packet_bytes = payload.len();
        if packet_bytes > self.limits.audio_bytes {
            self.telemetry.audio_dropped_packets += 1;
            self.telemetry.audio_dropped_bytes += packet_bytes as u64;
            self.telemetry_dirty = true;
            return false;
        }
        while self.audio.len() >= self.limits.audio_packets
            || self
                .audio_bytes
                .checked_add(packet_bytes)
                .is_none_or(|bytes| bytes > self.limits.audio_bytes)
        {
            if let Some((_, dropped_payload)) = self.audio.pop_front() {
                self.audio_bytes = self.audio_bytes.saturating_sub(dropped_payload.len());
                self.telemetry.audio_dropped_packets += 1;
                self.telemetry.audio_dropped_bytes += dropped_payload.len() as u64;
                self.telemetry_dirty = true;
            } else {
                break;
            }
        }

        self.audio_bytes += packet_bytes;
        self.audio.push_back((header, payload));
        self.update_high_water();
        true
    }

    fn observe_video_arrival(&mut self, now: Instant) {
        self.current_video_burst_packets = if self
            .last_video_enqueued_at
            .is_some_and(|last| now.duration_since(last) <= MEDIA_BURST_GAP)
        {
            self.current_video_burst_packets.saturating_add(1)
        } else {
            1
        };
        self.last_video_enqueued_at = Some(now);
        self.telemetry.video_enqueue_burst_high_water = self
            .telemetry
            .video_enqueue_burst_high_water
            .max(self.current_video_burst_packets);
    }

    fn observe_audio_arrival(&mut self, now: Instant) {
        self.current_audio_burst_packets = if self
            .last_audio_enqueued_at
            .is_some_and(|last| now.duration_since(last) <= MEDIA_BURST_GAP)
        {
            self.current_audio_burst_packets.saturating_add(1)
        } else {
            1
        };
        self.last_audio_enqueued_at = Some(now);
        self.telemetry.audio_enqueue_burst_high_water = self
            .telemetry
            .audio_enqueue_burst_high_water
            .max(self.current_audio_burst_packets);
    }

    fn record_video_overflow(&mut self, now: Instant) {
        let oldest_age_ms = self.video_first_enqueued_at.map_or(0, |first| {
            u64::try_from(now.duration_since(first).as_millis()).unwrap_or(u64::MAX)
        });
        self.telemetry.video_queue_overflow_events =
            self.telemetry.video_queue_overflow_events.saturating_add(1);
        self.telemetry.video_overflow_last_oldest_age_ms = oldest_age_ms;
        self.telemetry.video_overflow_max_oldest_age_ms = self
            .telemetry
            .video_overflow_max_oldest_age_ms
            .max(oldest_age_ms);
        self.telemetry.video_overflow_last_burst_packets = self.current_video_burst_packets;
    }

    fn video_route_usage(&self, monitor_id: u16) -> (usize, usize) {
        self.video
            .iter()
            .filter(|(header, _, _)| header.monitor_id == monitor_id)
            .fold((0usize, 0usize), |(packets, bytes), (_, payload, _)| {
                (packets + 1, bytes.saturating_add(payload.len()))
            })
    }

    fn clear_video_route(&mut self, monitor_id: u16) -> (usize, usize) {
        let mut packets = 0usize;
        let mut bytes = 0usize;
        self.video.retain(|(header, payload, _)| {
            if header.monitor_id == monitor_id {
                packets += 1;
                bytes = bytes.saturating_add(payload.len());
                false
            } else {
                true
            }
        });
        self.video_bytes = self.video_bytes.saturating_sub(bytes);
        if self.video.is_empty() {
            self.video_first_enqueued_at = None;
        }
        (packets, bytes)
    }

    fn mark_video_loss(&mut self, monitor_id: u16) {
        self.telemetry.video_loss_epochs += 1;
        self.awaiting_keyframes.insert(monitor_id);
        self.pending_video_discontinuities.insert(monitor_id);
        self.pending_idr_routes.insert(monitor_id);
        self.telemetry_dirty = true;
    }

    fn update_high_water(&mut self) {
        self.telemetry.video_high_water_depth =
            self.telemetry.video_high_water_depth.max(self.video.len());
        self.telemetry.video_high_water_bytes =
            self.telemetry.video_high_water_bytes.max(self.video_bytes);
        self.telemetry.audio_high_water_depth =
            self.telemetry.audio_high_water_depth.max(self.audio.len());
        self.telemetry.audio_high_water_bytes =
            self.telemetry.audio_high_water_bytes.max(self.audio_bytes);
    }

    fn has_work(&self) -> bool {
        !self.video.is_empty()
            || !self.audio.is_empty()
            || !self.canvas.is_empty()
            || !self.pending_canvas_lost.is_empty()
            || !self.pending_video_discontinuities.is_empty()
            || self.telemetry_dirty
    }

    fn current_telemetry(&self) -> IncomingMediaTelemetry {
        IncomingMediaTelemetry {
            video_depth: self.video.len(),
            video_bytes: self.video_bytes,
            audio_depth: self.audio.len(),
            audio_bytes: self.audio_bytes,
            canvas_bytes: self.canvas_bytes,
            ..self.telemetry
        }
    }
}

impl std::fmt::Debug for IncomingMediaSender {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IncomingMediaSender")
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for IncomingMediaReceiver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IncomingMediaReceiver")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[allow(
    unused_must_use,
    clippy::implicit_clone,
    clippy::match_wildcard_for_single_variants
)]
mod tests {
    use std::sync::{Arc, Barrier};

    use super::*;
    use arcen_protocol::{
        AudioCodec, ChromaSubsampling, VIDEO_KEYFRAME_FLAG, VideoCodec, encode_audio_header,
        encode_video_header,
    };

    fn limits(
        video_packets: usize,
        video_bytes: usize,
        audio_packets: usize,
    ) -> IncomingMediaLimits {
        IncomingMediaLimits::new(video_packets, video_bytes, audio_packets, 32)
    }

    fn video(timestamp_ms: u32, keyframe: bool, payload_len: usize) -> MediaPacket {
        video_for_monitor(0, timestamp_ms, keyframe, payload_len)
    }

    fn video_for_monitor(
        monitor_id: u16,
        timestamp_ms: u32,
        keyframe: bool,
        payload_len: usize,
    ) -> MediaPacket {
        MediaPacket::Video {
            header: VideoHeader {
                frame_type: if monitor_id == 0 {
                    FrameType::VideoH264
                } else {
                    FrameType::RegionVideoH264
                },
                codec: VideoCodec::H264,
                chroma: ChromaSubsampling::Yuv420,
                flags: u8::from(keyframe),
                timestamp_ms,
                monitor_id,
                topology_generation: u64::from(monitor_id != 0),
                stream_epoch: u64::from(monitor_id != 0),
            },
            payload: vec![timestamp_ms as u8; payload_len].into(),
        }
    }

    fn audio(timestamp_ms: u32, payload_len: usize) -> MediaPacket {
        MediaPacket::Audio {
            header: AudioHeader {
                codec: AudioCodec::Pcm,
                timestamp_ms,
            },
            payload: vec![timestamp_ms as u8; payload_len].into(),
        }
    }

    fn video_timestamps(batch: &IncomingMediaBatch) -> Vec<u32> {
        batch
            .video
            .iter()
            .map(|(header, _)| header.timestamp_ms)
            .collect()
    }

    #[test]
    fn parses_h264_video_packet() {
        let mut bytes = encode_video_header(VideoHeader {
            frame_type: FrameType::VideoH264,
            codec: VideoCodec::H264,
            chroma: ChromaSubsampling::Yuv444,
            flags: VIDEO_KEYFRAME_FLAG,
            timestamp_ms: 42,
            monitor_id: 0,
            topology_generation: 0,
            stream_epoch: 0,
        })
        .to_vec();
        bytes.extend_from_slice(&[1, 2, 3]);

        let packet = parse_media_packet(&bytes).unwrap().unwrap();
        match packet {
            MediaPacket::Video { header, payload } => {
                assert_eq!(header.timestamp_ms, 42);
                assert_eq!(payload, vec![1, 2, 3]);
            }
            other => panic!("unexpected packet: {other:?}"),
        }
    }

    #[test]
    fn rejects_legacy_region_video_before_queueing() {
        let bytes = encode_video_header(VideoHeader {
            frame_type: FrameType::VideoH264,
            codec: VideoCodec::H264,
            chroma: ChromaSubsampling::Yuv420,
            flags: VIDEO_KEYFRAME_FLAG,
            timestamp_ms: 42,
            monitor_id: 2,
            topology_generation: 0,
            stream_epoch: 0,
        });
        assert_eq!(
            parse_media_packet(&bytes),
            Err(ProtocolError::LegacyVideoMonitorId)
        );
    }

    #[test]
    fn region_video_payload_starts_after_the_v1_header() {
        let mut bytes = encode_video_header(VideoHeader {
            frame_type: FrameType::RegionVideoH265,
            codec: VideoCodec::H265,
            chroma: ChromaSubsampling::Yuv420,
            flags: VIDEO_KEYFRAME_FLAG,
            timestamp_ms: 42,
            monitor_id: 2,
            topology_generation: 7,
            stream_epoch: 11,
        });
        bytes.extend_from_slice(&[0xAA, 0xBB]);

        let packet = parse_media_packet(&bytes).unwrap().unwrap();
        match packet {
            MediaPacket::Video { header, payload } => {
                assert_eq!(header.topology_generation, 7);
                assert_eq!(header.stream_epoch, 11);
                assert_eq!(payload, vec![0xAA, 0xBB]);
            }
            other => panic!("unexpected packet: {other:?}"),
        }
    }

    #[test]
    fn parses_audio_packet() {
        let mut bytes = encode_audio_header(AudioHeader {
            codec: AudioCodec::Opus,
            timestamp_ms: 7,
        })
        .to_vec();
        bytes.extend_from_slice(&[9, 8]);

        let packet = parse_media_packet(&bytes).unwrap().unwrap();
        assert_eq!(packet.timestamp_ms(), 7);
        assert_eq!(packet.payload_len(), 2);
    }

    #[test]
    fn under_limit_video_drains_fifo() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(4, 16, 2));
        assert!(tx.enqueue(video(1, true, 1)).notify);
        assert!(!tx.enqueue(video(2, false, 1)).notify);
        assert!(!tx.enqueue(video(3, false, 1)).notify);

        let batch = rx.take_batch();
        assert_eq!(video_timestamps(&batch), vec![1, 2, 3]);
        assert!(!batch.video_discontinuity);
        assert!(!batch.idr_needed);
    }

    #[test]
    fn a_display_request_rides_with_the_video_that_follows_it() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(4, 16, 2));
        tx.note_display_request(3840, 1080);
        tx.note_display_request(0, 4000);
        tx.note_display_request(1920, 2160);
        tx.enqueue(video(1, true, 1));
        let batch = rx.take_batch();
        assert_eq!(batch.display_request, Some((3840, 2160)));
        assert_eq!(video_timestamps(&batch), vec![1]);
        assert_eq!(rx.take_batch().display_request, None, "taken once");
    }

    #[test]
    fn video_overflow_clears_full_chain_and_latches_one_idr() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(2, 8, 2));
        assert!(tx.enqueue(video(1, true, 1)).notify);
        assert!(!tx.enqueue(video(2, false, 2)).notify);
        assert!(!tx.enqueue(video(3, false, 3)).notify);
        assert!(!tx.enqueue(video(4, false, 1)).notify);

        let batch = rx.take_batch();
        assert!(batch.video_discontinuity);
        assert_eq!(batch.video_discontinuity_monitor_ids, vec![0]);
        assert!(batch.idr_needed);
        assert_eq!(batch.idr_needed_monitor_ids, vec![0]);
        assert!(batch.video.is_empty());
        assert_eq!(batch.telemetry.video_dropped_packets, 4);
        assert_eq!(batch.telemetry.video_loss_epochs, 1);
        assert!(!tx.enqueue(video(5, false, 1)).notify);
        assert!(rx.take_batch().idr_needed);
        tx.enqueue(video(10, true, 1));
        assert!(!rx.take_batch().idr_needed);
    }

    #[test]
    fn a_batch_says_how_long_its_oldest_video_waited_and_skipping_ahead_keeps_a_queued_keyframe() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(8, 64, 2));
        let start = Instant::now();
        assert!(
            tx.enqueue_at(video_for_monitor(1, 1, true, 1), start)
                .accepted
        );
        tx.enqueue_at(video_for_monitor(2, 10, true, 1), start);
        tx.enqueue_at(
            video_for_monitor(1, 2, false, 1),
            start + Duration::from_millis(30),
        );
        let batch = rx.take_batch_at(start + Duration::from_millis(120));
        assert_eq!(batch.oldest_video_wait, Some(Duration::from_millis(120)));
        assert_eq!(rx.take_batch().oldest_video_wait, None);

        // The decoder fell behind on both monitors; monitor 2's keyframe is
        // already queued and stays, monitor 1 drops its queue and every
        // delta until its next keyframe.
        tx.enqueue(video_for_monitor(1, 3, false, 4));
        tx.enqueue(video_for_monitor(2, 11, true, 1));
        rx.skip_to_keyframe(&[1, 2], (5, 50));
        assert!(!tx.enqueue(video_for_monitor(1, 4, false, 1)).accepted);
        let batch = rx.take_batch();
        assert_eq!(
            batch
                .video
                .iter()
                .map(|(header, _)| (header.monitor_id, header.timestamp_ms))
                .collect::<Vec<_>>(),
            vec![(2, 11)]
        );
        assert_eq!(batch.telemetry.video_dropped_packets, 5 + 1 + 1);
        assert!(tx.enqueue(video_for_monitor(1, 5, true, 1)).accepted);
    }

    #[test]
    fn keyframe_supersedes_stale_prediction_chain() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(4, 16, 2));
        tx.enqueue(video(1, true, 1));
        tx.enqueue(video(2, false, 2));
        tx.enqueue(video(3, true, 3));
        tx.enqueue(video(4, false, 1));

        let batch = rx.take_batch();
        assert_eq!(video_timestamps(&batch), vec![3, 4]);
        assert!(!batch.idr_needed);
        assert_eq!(batch.telemetry.video_superseded_packets, 2);
        assert_eq!(batch.telemetry.video_superseded_bytes, 3);
    }

    #[test]
    fn one_monitors_keyframe_never_supersedes_another_monitors_chain() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(4, 16, 2));
        tx.enqueue(video_for_monitor(1, 1, true, 1));
        tx.enqueue(video_for_monitor(1, 2, false, 1));
        tx.enqueue(video_for_monitor(2, 10, true, 1));
        tx.enqueue(video_for_monitor(2, 11, false, 1));

        let batch = rx.take_batch();
        assert_eq!(
            batch
                .video
                .iter()
                .map(|(header, _)| (header.monitor_id, header.timestamp_ms))
                .collect::<Vec<_>>(),
            vec![(1, 1), (1, 2), (2, 10), (2, 11)]
        );
        assert!(!batch.video_discontinuity);
        assert!(!batch.idr_needed);
    }

    #[test]
    fn overflow_is_fenced_to_only_the_affected_monitor() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(1, 8, 2));
        tx.enqueue(video_for_monitor(1, 1, true, 1));
        tx.enqueue(video_for_monitor(2, 10, true, 1));
        tx.enqueue(video_for_monitor(1, 2, false, 1));

        let batch = rx.take_batch();
        assert_eq!(
            batch
                .video
                .iter()
                .map(|(header, _)| (header.monitor_id, header.timestamp_ms))
                .collect::<Vec<_>>(),
            vec![(2, 10)]
        );
        assert!(batch.video_discontinuity);
        assert_eq!(batch.video_discontinuity_monitor_ids, vec![1]);
        assert!(batch.idr_needed);
        assert_eq!(batch.idr_needed_monitor_ids, vec![1]);

        tx.enqueue(video_for_monitor(1, 3, true, 1));
        let recovered = rx.take_batch();
        assert_eq!(recovered.video[0].0.monitor_id, 1);
        assert!(!recovered.idr_needed);
    }

    fn routes_and_timestamps(batch: &IncomingMediaBatch) -> Vec<(u16, u32)> {
        batch
            .video
            .iter()
            .map(|(header, _)| (header.monitor_id, header.timestamp_ms))
            .collect()
    }

    #[test]
    fn every_route_together_stays_within_the_attachment_budget() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(30, 100, 2));
        for monitor in 1..=4_u16 {
            assert!(
                tx.enqueue(video_for_monitor(monitor, u32::from(monitor), true, 60))
                    .accepted
            );
            assert!(rx.snapshot().video_bytes <= 100);
        }

        let batch = rx.take_batch();
        assert_eq!(routes_and_timestamps(&batch), vec![(4, 4)]);
        assert_eq!(batch.idr_needed_monitor_ids, vec![1, 2, 3]);
        assert_eq!(batch.video_discontinuity_monitor_ids, vec![1, 2, 3]);
    }

    #[test]
    fn the_route_holding_the_most_pays_for_an_attachment_overflow() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(30, 100, 2));
        tx.enqueue(video_for_monitor(1, 1, true, 50));
        tx.enqueue(video_for_monitor(1, 2, false, 40));
        tx.enqueue(video_for_monitor(2, 10, true, 5));
        assert!(tx.enqueue(video_for_monitor(2, 11, false, 10)).accepted);

        let batch = rx.take_batch();
        assert_eq!(routes_and_timestamps(&batch), vec![(2, 10), (2, 11)]);
        assert_eq!(batch.idr_needed_monitor_ids, vec![1]);
        assert!(batch.telemetry.video_bytes <= 100);
    }

    #[test]
    fn before_the_hello_only_as_many_monitors_as_a_session_may_have_are_held() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(30, 1000, 2));
        for monitor in 1..=6_u16 {
            tx.enqueue(video_for_monitor(monitor, u32::from(monitor), true, 1));
        }
        assert!(tx.enqueue(video(0, true, 1)).accepted);

        let batch = rx.take_batch();
        assert_eq!(
            routes_and_timestamps(&batch),
            vec![(1, 1), (2, 2), (3, 3), (4, 4), (0, 0)]
        );
        assert_eq!(batch.telemetry.video_unrouted_packets, 2);
    }

    #[test]
    fn a_negotiated_session_refuses_other_monitors_and_stale_epochs_before_queueing() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(30, 1000, 2));
        tx.enqueue(video_for_monitor(5, 1, true, 1));
        tx.set_video_routes(VideoRouteAdmission::Applied {
            generation: 1,
            epochs: BTreeMap::from([(1, 1), (2, 1)]),
        });
        tx.enqueue(video_for_monitor(1, 2, true, 1));
        tx.enqueue(video_for_monitor(1, 3, false, 1));
        let mut stale = video_for_monitor(1, 4, true, 1);
        if let MediaPacket::Video { header, .. } = &mut stale {
            header.stream_epoch = 9;
        }
        assert!(!tx.enqueue(stale).accepted);
        let mut old_topology = video_for_monitor(2, 5, true, 1);
        if let MediaPacket::Video { header, .. } = &mut old_topology {
            header.topology_generation = 2;
        }
        assert!(!tx.enqueue(old_topology).accepted);
        assert!(!tx.enqueue(video_for_monitor(3, 6, true, 1)).accepted);

        let batch = rx.take_batch();
        // The stale keyframe superseded nothing; monitor 5, queued before
        // the hello, was dropped with its route.
        assert_eq!(routes_and_timestamps(&batch), vec![(1, 2), (1, 3)]);
        assert!(!batch.video_discontinuity);
        assert!(!batch.idr_needed);
        assert_eq!(batch.telemetry.video_unrouted_packets, 3);
    }

    #[test]
    fn a_session_without_negotiated_monitors_admits_only_route_zero() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(30, 1000, 2));
        tx.set_video_routes(VideoRouteAdmission::Legacy);
        assert!(!tx.enqueue(video_for_monitor(1, 1, true, 1)).accepted);
        assert!(tx.enqueue(video(2, true, 1)).accepted);

        let batch = rx.take_batch();
        assert_eq!(routes_and_timestamps(&batch), vec![(0, 2)]);
        assert_eq!(batch.telemetry.video_unrouted_packets, 1);
    }

    #[test]
    fn replacement_keyframe_resumes_without_pre_loss_survivors() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(2, 8, 2));
        tx.enqueue(video(1, true, 1));
        tx.enqueue(video(2, false, 1));
        tx.enqueue(video(3, false, 1));
        assert!(rx.take_batch().video.is_empty());

        assert!(tx.enqueue(video(10, true, 1)).notify);
        tx.enqueue(video(11, false, 1));
        assert_eq!(video_timestamps(&rx.take_batch()), vec![10, 11]);
    }

    #[test]
    fn replacement_before_loss_observation_suppresses_pending_idr() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(1, 8, 2));
        tx.enqueue(video(1, true, 1));
        tx.enqueue(video(2, false, 1));
        tx.enqueue(video(10, true, 1));

        let batch = rx.take_batch();
        assert!(batch.video_discontinuity);
        assert!(!batch.idr_needed);
        assert_eq!(video_timestamps(&batch), vec![10]);
        assert_eq!(batch.telemetry.video_loss_epochs, 1);
    }

    #[test]
    fn waiting_p_frames_never_relatch_recovery_even_when_oversized() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(1, 8, 2));
        tx.enqueue(video(1, true, 1));
        tx.enqueue(video(2, false, 1));
        let loss = rx.take_batch();
        assert!(loss.idr_needed);
        assert_eq!(loss.telemetry.video_loss_epochs, 1);

        let outcome = tx.enqueue(video(3, false, 9));
        assert!(!outcome.accepted);
        assert!(!outcome.notify);
        assert_eq!(rx.snapshot().video_loss_epochs, 1);
        assert!(rx.take_batch().idr_needed);
    }

    #[test]
    fn oversized_keyframe_drops_the_queued_chain_instead_of_superseding_it() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(4, 5, 2));
        tx.enqueue(video(1, true, 2));
        tx.enqueue(video(2, false, 2));
        tx.enqueue(video(10, true, 6));

        let batch = rx.take_batch();
        assert!(batch.video.is_empty());
        assert!(batch.video_discontinuity);
        assert!(batch.idr_needed);
        assert_eq!(batch.telemetry.video_dropped_packets, 3);
        assert_eq!(batch.telemetry.video_dropped_bytes, 10);
        assert_eq!(batch.telemetry.video_superseded_packets, 0);
    }

    #[test]
    fn byte_overflow_clears_chain_and_default_admits_50_mib_idr() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(4, 5, 2));
        tx.enqueue(video(1, true, 4));
        tx.enqueue(video(2, false, 2));
        let batch = rx.take_batch();
        assert!(batch.video.is_empty());
        assert!(batch.video_discontinuity);
        assert_eq!(batch.telemetry.video_dropped_bytes, 6);

        let (tx, rx) = incoming_media_inbox();
        let payload_len = 50 * 1024 * 1024;
        assert!(tx.enqueue(video(10, true, payload_len)).accepted);
        assert_eq!(tx.snapshot().video_bytes, payload_len);
        assert_eq!(rx.take_batch().video.len(), 1);
    }

    #[test]
    fn audio_overflow_drops_oldest_to_keep_fresh_audio() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(2, 8, 2));
        tx.enqueue(audio(1, 4));
        tx.enqueue(audio(2, 4));
        assert!(tx.enqueue(audio(3, 4)).accepted);

        let batch = rx.take_batch();
        assert_eq!(
            batch
                .audio
                .iter()
                .map(|(header, _)| header.timestamp_ms)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert_eq!(batch.telemetry.audio_dropped_packets, 1);
        assert_eq!(batch.telemetry.audio_dropped_bytes, 4);
    }

    #[test]
    fn video_and_audio_limits_are_independent() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(1, 8, 1));
        tx.enqueue(video(1, true, 1));
        tx.enqueue(audio(1, 1));
        tx.enqueue(video(2, false, 2));

        let batch = rx.take_batch();
        assert!(batch.video.is_empty());
        assert_eq!(batch.audio.len(), 1);
        assert_eq!(batch.telemetry.video_dropped_packets, 2);
        assert_eq!(batch.telemetry.audio_dropped_packets, 0);
    }

    #[test]
    fn readiness_is_coalesced_and_drain_enqueue_race_loses_no_wake() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(2, 8, 2));
        assert!(tx.enqueue(video(1, true, 1)).notify);
        assert!(!tx.enqueue(audio(1, 1)).notify);
        let _ = rx.take_batch();
        assert!(tx.enqueue(audio(2, 1)).notify);
        let _ = rx.take_batch();

        for _ in 0..100 {
            let (tx, rx) = incoming_media_inbox_with_limits(limits(2, 8, 2));
            assert!(tx.enqueue(video(1, true, 1)).notify);
            let barrier = Arc::new(Barrier::new(2));
            let producer = {
                let tx = tx.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    tx.enqueue(video(2, false, 1))
                })
            };
            barrier.wait();
            let first = rx.take_batch();
            let outcome = producer.join().unwrap();
            assert!(
                video_timestamps(&first).contains(&2) || outcome.notify,
                "racing packet was neither drained nor accompanied by a wake"
            );
            if outcome.notify {
                assert_eq!(video_timestamps(&rx.take_batch()), vec![2]);
            }
        }
    }

    #[test]
    fn oversized_video_is_rejected_and_wakes_recovery() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(2, 2, 2));
        let MediaPacket::Video { header, .. } = video(1, true, 1) else {
            unreachable!()
        };
        let outcome = tx.enqueue(MediaPacket::Video {
            header,
            payload: vec![0; 3].into(),
        });
        assert!(outcome.notify);

        let batch = rx.take_batch();
        assert!(batch.video.is_empty());
        assert!(batch.video_discontinuity);
        assert!(batch.idr_needed);
        assert_eq!(batch.telemetry.video_dropped_packets, 1);
    }

    #[test]
    fn telemetry_counters_and_high_water_are_exact() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(2, 10, 1));
        tx.enqueue(video(1, true, 2));
        tx.enqueue(video(2, false, 3));
        tx.enqueue(video(10, true, 4));
        tx.enqueue(audio(1, 3));
        tx.enqueue(audio(2, 1));

        let telemetry = rx.take_batch().telemetry;
        assert_eq!(telemetry.video_received, 3);
        assert_eq!(telemetry.video_superseded_packets, 2);
        assert_eq!(telemetry.video_superseded_bytes, 5);
        assert_eq!(telemetry.video_dropped_packets, 0);
        assert_eq!(telemetry.video_high_water_depth, 2);
        assert_eq!(telemetry.video_high_water_bytes, 5);
        assert_eq!(telemetry.audio_received, 2);
        assert_eq!(telemetry.audio_dropped_packets, 1);
        assert_eq!(telemetry.audio_dropped_bytes, 3);
        assert_eq!(telemetry.audio_high_water_depth, 1);
        assert_eq!(telemetry.audio_high_water_bytes, 3);
        assert!(telemetry.video_enqueue_burst_high_water >= 1);
        assert!(telemetry.audio_enqueue_burst_high_water >= 1);
        assert_eq!(telemetry.video_depth, 0);
        assert_eq!(telemetry.video_bytes, 0);
        assert_eq!(telemetry.audio_depth, 0);
        assert_eq!(telemetry.audio_bytes, 0);
    }

    #[test]
    fn overflow_telemetry_distinguishes_burst_from_slow_consumer_pressure() {
        let start = Instant::now();
        let (tx, rx) = incoming_media_inbox_with_limits(limits(2, 8, 2));
        tx.enqueue_at(video(1, true, 1), start);
        tx.enqueue_at(video(2, false, 1), start + Duration::from_millis(1));
        tx.enqueue_at(video(3, false, 1), start + Duration::from_millis(2));

        let burst = rx.take_batch().telemetry;
        assert_eq!(burst.video_queue_overflow_events, 1);
        assert_eq!(burst.video_overflow_last_oldest_age_ms, 2);
        assert_eq!(burst.video_overflow_last_burst_packets, 3);
        assert_eq!(burst.video_enqueue_burst_high_water, 3);

        let (tx, rx) = incoming_media_inbox_with_limits(limits(2, 8, 2));
        tx.enqueue_at(video(1, true, 1), start);
        tx.enqueue_at(video(2, false, 1), start + Duration::from_millis(20));
        tx.enqueue_at(video(3, false, 1), start + Duration::from_millis(40));

        let slow = rx.take_batch().telemetry;
        assert_eq!(slow.video_queue_overflow_events, 1);
        assert_eq!(slow.video_overflow_last_oldest_age_ms, 40);
        assert_eq!(slow.video_overflow_last_burst_packets, 1);
        assert_eq!(slow.video_enqueue_burst_high_water, 1);
    }

    #[test]
    fn malformed_media_telemetry_is_coalesced_through_the_bounded_inbox() {
        let (tx, rx) = incoming_media_inbox();
        assert!(
            tx.record_malformed(&[FrameType::Audio as u8], "first".to_string())
                .notify
        );
        assert!(
            !tx.record_malformed(&[FrameType::Audio as u8], "latest".to_string())
                .notify
        );

        let batch = rx.take_batch();
        assert_eq!(batch.telemetry.malformed_packets, 2);
        assert_eq!(batch.telemetry.malformed_audio_packets, 2);
        assert_eq!(batch.telemetry.malformed_video_packets, 0);
        assert_eq!(batch.malformed_error.as_deref(), Some("latest"));
        assert!(!rx.take_batch().idr_needed);
    }

    #[test]
    fn malformed_audio_drops_only_audio_and_preserves_video_chain() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(4, 16, 2));
        tx.enqueue(video(1, true, 1));
        tx.enqueue(video(2, false, 1));

        let bytes = [FrameType::Audio as u8];
        assert_eq!(
            tx.enqueue_bytes(&bytes).unwrap_err(),
            ProtocolError::ShortHeader
        );
        tx.record_malformed(&bytes, "short audio header".to_string());

        let batch = rx.take_batch();
        assert_eq!(video_timestamps(&batch), vec![1, 2]);
        assert!(!batch.video_discontinuity);
        assert!(!batch.idr_needed);
        assert_eq!(batch.telemetry.malformed_audio_packets, 1);
        assert_eq!(batch.telemetry.malformed_video_packets, 0);
        assert_eq!(batch.telemetry.audio_dropped_packets, 1);
    }

    #[test]
    fn malformed_video_invalidates_chain_and_suppresses_later_p_frames() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(4, 16, 2));
        tx.enqueue(video(1, true, 1));
        tx.enqueue(video(2, false, 1));

        let bytes = [FrameType::VideoH264 as u8];
        assert_eq!(
            tx.enqueue_bytes(&bytes).unwrap_err(),
            ProtocolError::ShortHeader
        );
        tx.record_malformed(&bytes, "short video header".to_string());
        assert!(!tx.enqueue(video(3, false, 1)).accepted);

        let batch = rx.take_batch();
        assert!(batch.video.is_empty());
        assert!(batch.video_discontinuity);
        assert!(batch.idr_needed);
        assert_eq!(batch.telemetry.malformed_video_packets, 1);
        assert_eq!(batch.telemetry.video_loss_epochs, 1);
        assert_eq!(batch.telemetry.video_dropped_packets, 4);
    }

    #[test]
    fn unknown_binary_invalidates_video_until_keyframe() {
        let (tx, rx) = incoming_media_inbox_with_limits(limits(4, 16, 2));
        tx.enqueue(video(1, true, 1));
        let bytes = [0xff, 1, 2];
        assert_eq!(
            tx.enqueue_bytes(&bytes).unwrap_err(),
            ProtocolError::UnknownFrameType(0xff)
        );
        tx.record_malformed(&bytes, "unknown frame type".to_string());
        assert!(!tx.enqueue(video(2, false, 1)).accepted);
        assert!(rx.take_batch().idr_needed);

        tx.enqueue(video(10, true, 1));
        let recovery = rx.take_batch();
        assert_eq!(video_timestamps(&recovery), vec![10]);
        assert!(!recovery.idr_needed);
    }

    #[test]
    fn a_wifi_stall_burst_is_decoded_not_discarded() {
        // 2026-10-06 RTX session: 250-300 ms stalls released 14-17 frames at
        // once; an eight-packet inbox turned each into a keyframe request.
        let (tx, rx) = incoming_media_inbox();
        tx.enqueue(video(0, true, 64 * 1024));
        for sequence in 1..18_u32 {
            tx.enqueue(video(sequence, false, 16 * 1024));
        }

        let batch = rx.take_batch();
        assert_eq!(batch.video.len(), 18);
        assert!(!batch.video_discontinuity);
        assert!(!batch.idr_needed);
        assert_eq!(rx.snapshot().video_loss_epochs, 0);
    }

    /// A canvas record of `len` bytes: a valid prefix, then zeros (the
    /// inbox reads only the prefix).
    fn canvas_record(monitor_id: u16, reset: bool, len: usize) -> Vec<u8> {
        let mut bytes = vec![0_u8; len.max(arcen_protocol::canvas::CANVAS_PREFIX_BYTES)];
        bytes[0] = FrameType::Canvas as u8;
        bytes[1] = arcen_protocol::canvas::CANVAS_RECORD_VERSION;
        bytes[2] = if reset { 1 } else { 2 };
        bytes[4..6].copy_from_slice(&monitor_id.to_be_bytes());
        bytes
    }

    fn requested() -> crate::canvas::CanvasRequest {
        crate::canvas::CanvasRequest::for_executor(
            Some(crate::present::CanvasExecutorFacts {
                max_canvas_px: 16_384,
            }),
            true,
            true,
            crate::canvas::DEFAULT_CACHE_MIB,
        )
    }

    #[test]
    fn canvas_records_are_refused_unless_this_connection_asked_for_them() {
        let (tx, rx) = incoming_media_inbox();
        let record = canvas_record(0, true, 64);
        assert_eq!(
            tx.enqueue_bytes(&record),
            Err(ProtocolError::UnknownFrameType(FrameType::Canvas as u8))
        );
        tx.set_canvas_request(requested());
        assert!(tx.enqueue_bytes(&record).unwrap().accepted);
        assert_eq!(rx.canvas_queued_bytes(0), 64);
        let batch = rx.take_batch();
        assert_eq!(batch.canvas, [(0, Bytes::from(record))]);
        assert_eq!(rx.canvas_queued_bytes(0), 0);
    }

    #[test]
    fn canvas_records_stay_in_order_and_a_reset_supersedes_its_monitors_queue() {
        let (tx, rx) = incoming_media_inbox();
        tx.set_canvas_request(requested());
        let first = canvas_record(1, false, 40);
        let other = canvas_record(2, false, 41);
        let reset = canvas_record(1, true, 42);
        let after = canvas_record(1, false, 43);
        for record in [&first, &other, &reset, &after] {
            assert!(tx.enqueue_bytes(record).unwrap().accepted);
        }
        let batch = rx.take_batch();
        assert_eq!(
            batch.canvas,
            [
                (2, Bytes::from(other)),
                (1, Bytes::from(reset)),
                (1, Bytes::from(after))
            ]
        );
        assert_eq!(batch.telemetry.canvas_dropped, 1);
        assert!(batch.canvas_lost_monitor_ids.is_empty());
    }

    #[test]
    fn a_canvas_overflow_loses_only_that_monitor_until_its_reset() {
        let (tx, rx) = incoming_media_inbox();
        tx.set_canvas_request(requested());
        let big = arcen_protocol::canvas::MAX_CANVAS_FRAME_BYTES;
        assert!(
            tx.enqueue_bytes(&canvas_record(2, false, 64))
                .unwrap()
                .accepted
        );
        for _ in 0..4 {
            assert!(
                tx.enqueue_bytes(&canvas_record(1, false, big - 64))
                    .unwrap()
                    .accepted
            );
        }
        assert!(
            !tx.enqueue_bytes(&canvas_record(1, false, big))
                .unwrap()
                .accepted
        );
        // Frames of the lost canvas are discarded until its reset.
        assert!(
            !tx.enqueue_bytes(&canvas_record(1, false, 64))
                .unwrap()
                .accepted
        );
        assert!(
            tx.enqueue_bytes(&canvas_record(1, true, 64))
                .unwrap()
                .accepted
        );
        let batch = rx.take_batch();
        assert_eq!(batch.canvas_lost_monitor_ids, [1]);
        assert_eq!(
            batch
                .canvas
                .iter()
                .map(|(monitor, record)| (*monitor, record.len()))
                .collect::<Vec<_>>(),
            [(2, 64), (1, 64)]
        );
        assert_eq!(batch.telemetry.canvas_overflow_events, 1);
        assert_eq!(batch.telemetry.canvas_dropped, 6);
    }

    #[test]
    fn slow_consumer_soak_never_exceeds_lane_bounds() {
        let (tx, rx) = incoming_media_inbox();
        for sequence in 0..50_000_u32 {
            tx.enqueue(video(sequence, sequence % 120 == 0, 1024));
            tx.enqueue(audio(sequence, 1024));
        }

        let snapshot = rx.snapshot();
        assert!(snapshot.video_depth <= VIDEO_PACKET_LIMIT);
        assert!(snapshot.video_bytes <= VIDEO_BYTE_LIMIT);
        assert!(snapshot.audio_depth <= AUDIO_PACKET_LIMIT);
        assert!(snapshot.audio_bytes <= AUDIO_BYTE_LIMIT);
        assert!(snapshot.video_loss_epochs > 0);
        assert!(snapshot.audio_dropped_packets > 0);
    }
}
