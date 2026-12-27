// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Streaming encoded frames to a connected Deck.
//!
//! This is the piece that joins capture and encode to the wire. Everything
//! before it produced frames that went nowhere; a Deck could connect and
//! handshake, but its window stayed black.
//!
//! Each access unit is sent as one binary message: the shared video header
//! followed by Annex B bytes. The header is built from the resolved plan
//! rather than from what the encoder happens to have produced, so codec,
//! chroma and bit depth on the wire always describe what a decoder is about to
//! be handed.

use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use serde::Serialize;
use tokio_tungstenite::tungstenite::protocol::Message;

use crate::capture::{
    CaptureConfig, CaptureDynamicRange, CaptureError, CapturePixelFormat, CaptureSession,
    CapturedFrame,
};
use crate::encode::{EncodedAccessUnit, Encoder, EncoderCodec, EncoderConfig};
use crate::net::PierSocket;

/// Authoritative input-mode result messages sent once, before media/input flow starts.
#[derive(Debug, Clone, Default)]
pub struct InputModeResults {
    pub cursor: arcen_protocol::messages::CursorModeResultMsg,
    pub tablet: arcen_protocol::messages::TabletModeResultMsg,
    /// The bridged tablet to present, when Native tablet is active (ADR 0022).
    pub native_tablet: Option<crate::bridged_tablet::AuthorizedTablet>,
    /// What the handshake settled about forwarded HID devices (ADR 0030).
    pub forwarding: crate::forwarded_devices::ForwardingTerms,
}

/// How long to wait for a frame before deciding the display is idle.
const FRAME_TIMEOUT: Duration = Duration::from_secs(2);
const FRAME_TIMEOUT_ENV: &str = "ARCEN_FRAME_TIMEOUT_MS";
/// How long a new capture may go without proving it can produce an image.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const FIRST_FRAME_TIMEOUT_ENV: &str = "ARCEN_FIRST_FRAME_TIMEOUT_MS";
/// How long any post-handshake write may block session progress.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT_ENV: &str = "ARCEN_WRITE_TIMEOUT_MS";
/// How often client recovery requests may force a fresh keyframe.
const FULL_FRAME_KEYFRAME_GUARD: Duration = Duration::from_millis(500);
/// How often the local pasteboard is examined.
///
/// The pasteboard offers no change notification, so it has to be asked. Twice
/// a second is fast enough that a copy feels immediate and slow enough that an
/// idle session costs nothing.
const CLIPBOARD_POLL: Duration = Duration::from_millis(500);
/// What the cursor watcher tells the Deck: the desktop cursor's images when
/// the session promised them (`CursorModeResultMsg::cursor_images`), each
/// drawn at the scale of the output the pointer is on; its names otherwise.
fn cursor_report(
    cursor_images: bool,
    outputs: Vec<arcen_input::cursor::PointerOutput>,
) -> crate::cursor_probe::CursorReport {
    if cursor_images {
        crate::cursor_probe::CursorReport::Images { outputs }
    } else {
        crate::cursor_probe::CursorReport::Shapes
    }
}

/// A captured display as the cursor watcher sees it: its desktop points and
/// its stream's width. `output` is 0 for a session's only display.
fn pointer_output(
    output: u32,
    bounds: (f64, f64, f64, f64),
    stream_width: usize,
) -> arcen_input::cursor::PointerOutput {
    arcen_input::cursor::PointerOutput::new(
        output,
        0,
        bounds,
        u32::try_from(stream_width).unwrap_or(u32::MAX),
    )
}

/// Says so when a session whose Deck draws the pointer cannot read the
/// desktop's cursor: the Deck then draws a plain arrow.
fn warn_unreadable_cursor(unreadable: bool, cursor_mode: arcen_protocol::messages::CursorMode) {
    if unreadable && cursor_mode == arcen_protocol::messages::CursorMode::Local {
        tracing::warn!(
            target: arcen_telemetry::names::target::HID,
            "cannot read the desktop cursor; the Deck will draw a plain arrow"
        );
    }
}

/// How often the session picks up a cursor shape change to forward.
const CURSOR_POLL: Duration = Duration::from_millis(60);
const CLIPBOARD_SEND_TICK: Duration = Duration::from_millis(1);

/// How often captured audio is drained and sent.
///
/// Short enough that a listener does not hear the cadence as chopping, and
/// long enough not to wake the loop for nothing on a silent desktop.
const AUDIO_POLL: Duration = Duration::from_millis(20);
const PRODUCER_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

/// What the stream measured while it ran.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct StreamStats {
    /// Frames delivered by capture.
    pub frames_captured: u64,
    /// Frames `ScreenCaptureKit` produced that this host could not keep up
    /// with, and shed.
    ///
    /// Shedding is the correct back-pressure — blocking the callback stalls
    /// the compositor for every application on the machine — but it was silent,
    /// and a host dropping half its frames reads on the wire exactly like a
    /// still desktop. Both give a low delivered rate; only this tells them
    /// apart.
    pub frames_dropped: u64,
    /// Raw frames replaced before encode by a newer captured frame.
    pub raw_frames_superseded: u64,
    /// Audio packets sent to the client.
    pub audio_packets_sent: u64,
    /// Frames not encoded because the compositor reported no change.
    ///
    /// A still desktop should suppress nearly everything: that is damage
    /// tracking working, not a fault. A session that suppresses nothing while
    /// idle is one that is spending its bandwidth re-sending a still picture.
    pub frames_suppressed: u64,
    /// Captured frames a Detail stream skipped to hold its frame interval:
    /// content that changed and was not sent, so a cap below a busy screen,
    /// or back-pressure, reads as the shortfall it is.
    pub frames_detail_skipped: u64,
    /// Positive evidence the screen did not change: frames Keel skipped as
    /// unchanged, plus image-less buffers `ScreenCaptureKit` marked
    /// `SCFrameStatus::Idle`. Never a capture wait that merely timed out — a
    /// capture falling behind a busy screen waits too. Only a health window
    /// with at least one, or a window in which `ScreenCaptureKit` delivered
    /// nothing after its last buffer said the screen was still
    /// ([`Self::source_reports`]), proves the source set the pace.
    pub frames_unchanged: u64,
    /// Each display's source reports, in display order, with
    /// [`Self::frames_unchanged`] split among them: a window proves the
    /// content rate only when every display showed evidence.
    #[serde(skip)]
    pub source_reports: Vec<arcen_telemetry::DamageSourceReports>,
    /// Frames carrying changed content each display's capture handed over
    /// (captured or shed), in display order; multi-display sessions only.
    #[serde(skip)]
    pub offered_per_display: Vec<u64>,
    /// Frames sent per display, in display order; multi-display sessions
    /// only.
    #[serde(skip)]
    pub sent_per_display: Vec<u64>,
    /// Audio packets dropped because they were too old to play in time.
    ///
    /// Reported rather than silent: a non-zero count says the host could not
    /// keep up with its own capture, which is a different fault from audio
    /// that never arrived.
    pub audio_packets_dropped: u64,
    /// Keyframes the client asked for.
    ///
    /// A Deck asking repeatedly is a Deck that cannot decode what it is being
    /// sent, so the request is counted as well as forwarded to the encoder.
    pub full_frame_requests: u64,
    /// `health_stats` messages sent to the Deck.
    pub health_stats_sent: u64,
    /// Frames the encoder produced bytes for.
    pub frames_encoded: u64,
    /// Frames written to the socket.
    pub frames_sent: u64,
    /// Access units a decoder could start from.
    pub keyframes: u64,
    /// Total payload bytes, headers included.
    pub bytes_sent: u64,
    /// How long the stream ran.
    pub elapsed_ms: u128,
    /// Frames per second actually delivered to the client.
    pub sent_fps: f64,
    /// Mean time from capture to the frame being handed to the socket.
    pub mean_frame_ms: f64,
    /// Worst capture-to-socket time. This is the stutter a viewer notices.
    pub max_frame_ms: f64,
    /// Mean time the producer waited for capture to hand over a frame.
    pub mean_capture_wait_ms: f64,
    /// Mean time spent encoding.
    pub mean_encode_ms: f64,
    /// Mean time spent writing to the socket.
    ///
    /// Measured separately so the limiting stage is a fact rather than a
    /// guess: optimising the wrong one buys nothing.
    pub mean_send_ms: f64,
    /// Mean time a finished frame waited for the writer.
    ///
    /// The Deck reports how old a frame was when it presented it. This is the
    /// part of that age this host is responsible for, so the two can be
    /// subtracted rather than argued about.
    pub mean_queue_ms: f64,
    /// What the client's input did while the stream ran.
    pub input: crate::input_session::InputStats,
    /// What the clipboard did while the stream ran.
    pub clipboard: crate::clipboard_session::ClipboardStats,
    /// Clipboard chunks the host refused or could not reassemble.
    pub clipboard_rejected: u64,
    /// Binary frames naming a capability this host has not built.
    pub unsupported_binary: u64,
    /// The most recent such capability, so the gap has a name.
    pub last_unsupported_binary: Option<UnsupportedBinary>,
    /// Displays the stream served.
    pub monitors_served: u32,
    /// The worst health the session committed, with its cause, for the
    /// session summary on `SESSION_END` (#467).
    #[serde(skip)]
    pub worst_health: Option<(arcen_telemetry::HealthState, Option<&'static str>)>,
}

/// Why a stream stopped.
#[derive(Debug)]
pub enum StreamError {
    /// Capture could not start or failed mid-stream.
    Capture(CaptureError),
    /// The encoder refused the stream.
    Encode(String),
    /// The client went away.
    PeerGone(String),
    /// A post-handshake write made no progress.
    WriteTimeout,
    /// Input could not be injected.
    Input(String),
    /// The clipboard service could not be established or framed.
    Clipboard(String),
    /// A control message could not be encoded or decoded.
    Protocol(String),
}

impl std::fmt::Display for StreamError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capture(error) => write!(formatter, "capture: {error}"),
            Self::Encode(detail) => write!(formatter, "encode: {detail}"),
            Self::PeerGone(detail) => write!(formatter, "client gone: {detail}"),
            Self::WriteTimeout => formatter.write_str("client write timed out"),
            Self::Input(detail) => write!(formatter, "input: {detail}"),
            Self::Clipboard(detail) => write!(formatter, "clipboard: {detail}"),
            Self::Protocol(detail) => write!(formatter, "protocol: {detail}"),
        }
    }
}

impl std::error::Error for StreamError {}

impl StreamError {
    /// Why the stream stopped, in the shared vocabulary the session end is
    /// decided in (`arcen_session::console_session::stream_end`). Which
    /// stop by `ScreenCaptureKit` is a person's Stop Sharing is the shared
    /// `capture_stop_cause`'s decision, from the error's domain and code.
    #[must_use]
    pub fn end_cause(&self) -> arcen_session::console_session::stream_end::StreamEndCause {
        use arcen_session::console_session::stream_end::{StreamEndCause, capture_stop_cause};
        match self {
            Self::Capture(CaptureError::StreamStopped(stop)) => {
                capture_stop_cause(&stop.domain, stop.code)
            }
            Self::Capture(CaptureError::DisplayMirrored { .. }) => StreamEndCause::DisplayMirrored,
            Self::Capture(_) | Self::Encode(_) => StreamEndCause::MediaFailed,
            Self::PeerGone(_) => StreamEndCause::PeerGone,
            Self::WriteTimeout | Self::Input(_) | Self::Clipboard(_) | Self::Protocol(_) => {
                StreamEndCause::Other
            }
        }
    }
}

/// Describes the stream this encoder is producing, in the shared vocabulary.
///
/// The translation from macOS capture formats to the wire's colour description
/// is the only part of framing that is this host's business. Frame type
/// selection, flag packing and header layout live in
/// [`arcen_media::video::video_header`], beside the same decisions every other
/// Pier makes — they were written out three times, and a Deck refuses a frame
/// whose header disagrees with the plan it was promised.
/// The capture facts a frame header states: its layout and its dynamic range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireShape {
    /// The captured layout.
    pub format: CapturePixelFormat,
    /// SDR, or which HDR the capture was asked for.
    pub dynamic_range: crate::capture::CaptureDynamicRange,
}

impl WireShape {
    /// The shape of what `capture` delivers.
    #[must_use]
    pub const fn of(capture: &CaptureConfig) -> Self {
        Self {
            format: capture.pixel_format,
            dynamic_range: capture.dynamic_range,
        }
    }
}

impl From<CapturePixelFormat> for WireShape {
    /// An SDR capture of `format`.
    fn from(format: CapturePixelFormat) -> Self {
        Self {
            format,
            dynamic_range: crate::capture::CaptureDynamicRange::Sdr,
        }
    }
}

#[must_use]
const fn wire_profile(
    codec: EncoderCodec,
    shape: WireShape,
) -> arcen_media::video::VideoWireProfile {
    let format = shape.format;
    let (chroma, bit_depth) = match format {
        // BGRA is captured, never coded; the encoder converts to 4:2:0.
        CapturePixelFormat::Bgra8 | CapturePixelFormat::Nv12VideoRange => (
            arcen_media::ChromaSubsampling::Yuv420,
            arcen_media::BitDepth::Eight,
        ),
        CapturePixelFormat::Nv12TenBitVideoRange => (
            arcen_media::ChromaSubsampling::Yuv420,
            arcen_media::BitDepth::Ten,
        ),
        CapturePixelFormat::FourFourFourTenBit
        | CapturePixelFormat::FourFourFourTenBitFullRange => (
            arcen_media::ChromaSubsampling::Yuv444,
            arcen_media::BitDepth::Ten,
        ),
    };
    // The range is the capture's: VideoToolbox carries the surface's range
    // into the stream, measured by reading the SPS back.
    let range = if matches!(format, CapturePixelFormat::FourFourFourTenBitFullRange) {
        arcen_media::ColorRange::Full
    } else {
        arcen_media::ColorRange::Limited
    };
    arcen_media::video::VideoWireProfile {
        codec: match codec {
            EncoderCodec::H264 => arcen_media::video::FramedVideoCodec::H264,
            EncoderCodec::Hevc => arcen_media::video::FramedVideoCodec::H265,
        },
        chroma,
        bit_depth,
        range,
        // HDR is captured and encoded with the BT.2020 matrix; SDR, of any
        // depth, with BT.709.
        matrix: match shape.dynamic_range {
            crate::capture::CaptureDynamicRange::Sdr => arcen_media::ColorMatrix::Bt709,
            crate::capture::CaptureDynamicRange::HdrLocalDisplay
            | crate::capture::CaptureDynamicRange::HdrCanonicalDisplay => {
                arcen_media::ColorMatrix::Bt2020Ncl
            }
        },
    }
}

/// Builds the header for one access unit on the legacy single-monitor path.
#[must_use]
pub fn header_for(
    unit: &EncodedAccessUnit,
    codec: EncoderCodec,
    shape: impl Into<WireShape>,
    timestamp_ms: u32,
) -> Vec<u8> {
    let header = arcen_media::video::video_header(
        wire_profile(codec, shape.into()),
        arcen_media::video::VideoWireRoute::default(),
        unit.keyframe,
        timestamp_ms,
    );
    arcen_protocol::encode_video_header(header)
}

/// Builds the region-video header for one monitor's access unit.
#[must_use]
pub fn region_header_for(
    unit: &EncodedAccessUnit,
    codec: EncoderCodec,
    shape: impl Into<WireShape>,
    timestamp_ms: u32,
    monitor_id: arcen_media::SessionMonitorId,
    topology_generation: arcen_media::TopologyGeneration,
    stream_epoch: arcen_media::MediaStreamEpoch,
) -> Vec<u8> {
    let header = arcen_media::video::video_header(
        wire_profile(codec, shape.into()),
        arcen_media::video::VideoWireRoute {
            monitor_id: monitor_id.get(),
            topology_generation: topology_generation.get(),
            stream_epoch: stream_epoch.get(),
        },
        unit.keyframe,
        timestamp_ms,
    );
    arcen_protocol::encode_video_header(header)
}

fn clipboard_wire_message(
    message: arcen_protocol::clipboard::ClipboardWireMessage,
) -> Result<Message, StreamError> {
    match message {
        arcen_protocol::clipboard::ClipboardWireMessage::Offer(offer) => {
            let offer = serde_json::to_string(&offer).map_err(|error| {
                StreamError::Clipboard(format!("serialize clipboard offer: {error}"))
            })?;
            Ok(Message::Text(offer))
        }
        arcen_protocol::clipboard::ClipboardWireMessage::Chunk(frame) => Ok(Message::Binary(frame)),
    }
}

/// Host-to-client clipboard, one wire message per turn, from the worker's
/// shared outbox: a newer copy preempts one in progress at the next turn.
struct ClipboardSender {
    outbox: Option<std::sync::Arc<arcen_media::clipboard::relay::SharedOutbox>>,
}

impl ClipboardSender {
    const fn new() -> Self {
        Self { outbox: None }
    }

    fn poll_latest(&mut self, clipboard: Option<&crate::clipboard_session::ClipboardWorker>) {
        if self.outbox.is_none() {
            self.outbox = clipboard.map(|worker| std::sync::Arc::clone(&worker.outgoing));
        }
    }

    fn has_work(&self) -> bool {
        self.outbox.as_ref().is_some_and(|outbox| outbox.has_work())
    }

    async fn send_one(
        &mut self,
        writer: &tokio::sync::mpsc::Sender<Message>,
    ) -> Result<(), StreamError> {
        let Some(outbox) = self.outbox.as_ref() else {
            return Ok(());
        };
        let step = outbox
            .step()
            .map_err(|error| StreamError::Clipboard(error.to_string()))?;
        if let arcen_media::clipboard::relay::Step::Ready { message, .. } = step {
            enqueue(writer, clipboard_wire_message(message)?).await?;
        }
        Ok(())
    }
}

/// Drains captured audio and sends it, returning how many packets went out.
///
/// Separated from the loop so the loop reads as a set of cases rather than as
/// the bodies of those cases.
async fn send_audio(
    writer: &tokio::sync::mpsc::Sender<Message>,
    side_channel: Option<&tokio::sync::mpsc::Sender<Vec<u8>>>,
    encoder: &mut AudioPacketEncoder,
    audio: Option<&mut crate::audio::AudioCaptureSession>,
    clock: &mut AudioTimeline,
    sent: &mut u64,
    stats_dropped: &mut u64,
) -> Result<(), StreamError> {
    let Some(session) = audio else {
        return Ok(());
    };
    let mut packets = session.drain_packets();
    if side_channel.is_none() {
        // Bounded before writing, not after. This drain used to write every packet
        // the capture side had accumulated, and that buffer holds two seconds of
        // stereo — up to a hundred packets, each one an await on the same
        // connection the video uses, ahead of video in the loop that picks what to
        // do next. A backlog therefore did not merely delay sound, it held the
        // writer while frames queued behind it. The Linux Pier has never had this
        // shape: it bounds the queue at eight and takes one packet at a time.
        let dropped = arcen_media::audio::trim_audio_backlog(
            &mut packets,
            arcen_media::audio::AUDIO_SEND_BACKLOG_PACKETS,
        );
        if dropped > 0 {
            *stats_dropped += dropped as u64;
            tracing::debug!(
                target: arcen_telemetry::names::target::MEDIA,
                dropped,
                "dropped audio too old to play in time rather than delay the picture behind it"
            );
        }
    }
    for packet in packets {
        let Some(payload) = encoder.encode(&packet, clock.next()) else {
            *stats_dropped += 1;
            continue;
        };
        // Never waits. A full priority lane means the wire is behind by more
        // audio than is worth playing; this packet is dropped and counted,
        // and the loop goes on reading input and taking frames.
        if let Some(channel) = side_channel {
            // The lane is sized for a burst (AUDIO_PRIORITY_SEND_BACKLOG_PACKETS),
            // so a full lane is a stalled writer, not jitter: drop and count
            // rather than let audio block video and input.
            match channel.try_send(payload) {
                Ok(()) => {}
                Err(_) => {
                    *stats_dropped += 1;
                    continue;
                }
            }
        } else {
            match writer.try_send(Message::Binary(payload)) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    *stats_dropped += 1;
                    continue;
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    return Err(StreamError::PeerGone("writer stopped".to_owned()));
                }
            }
        }
        // Committed against the session's counter here, not accumulated
        // locally and returned at the end. A batch that sent three packets and
        // failed on the fourth used to report none of them, so the record of a
        // session that lost its client mid-drain understated what the client
        // had actually received.
        *sent += 1;
    }
    Ok(())
}

/// Starts the task that writes audio frames to the service's side channel.
///
/// Returns the sender audio is handed to, and the task, which ends when the
/// sender is dropped or the channel closes.
/// Starts exact still image for a session whose plan is on, over the
/// surface this capture encodes. A refusal is logged and the session
/// streams without it: the Deck then simply never sees a verdict.
fn start_refine(
    plan: arcen_media::refine::RefinePlan,
    capture: &CaptureConfig,
) -> (
    Option<crate::refine::MacRefine>,
    Option<crate::refine::MacRefineSession>,
) {
    let arcen_media::refine::RefinePlan::On { contract, .. } = plan else {
        return (None, None);
    };
    let matrix = crate::encode::colour_for_capture(capture)
        .and_then(|colour| crate::refine::matrix_from_core_video(colour.matrix));
    let started = matrix
        .ok_or_else(|| "the capture's encoder matrix has no Y′CbCr refinement".to_owned())
        .and_then(|matrix| {
            crate::refine::MacRefine::start(
                plan,
                capture.width,
                capture.height,
                contract.transfer,
                contract.primaries,
                matrix,
            )
        });
    match started {
        Ok((refine, session)) => (Some(refine), Some(session)),
        Err(error) => {
            tracing::warn!(
                target: arcen_telemetry::names::target::MEDIA,
                %error,
                "exact still image did not start; the session streams without it"
            );
            (None, None)
        }
    }
}

fn spawn_audio_channel(
    channel: Option<tokio::net::UnixStream>,
) -> (
    Option<tokio::sync::mpsc::Sender<Vec<u8>>>,
    Option<tokio::task::JoinHandle<()>>,
) {
    let Some(mut channel) = channel else {
        return (None, None);
    };
    let (sender, mut frames) = tokio::sync::mpsc::channel::<Vec<u8>>(
        arcen_media::audio::AUDIO_PRIORITY_SEND_BACKLOG_PACKETS,
    );
    let task = tokio::spawn(async move {
        use tokio::io::AsyncWriteExt as _;
        while let Some(frame) = frames.recv().await {
            let mut buffer = Vec::with_capacity(4 + frame.len());
            buffer.extend_from_slice(&u32::try_from(frame.len()).unwrap_or(u32::MAX).to_be_bytes());
            buffer.extend_from_slice(&frame);
            if channel.write_all(&buffer).await.is_err() {
                return;
            }
        }
    });
    (Some(sender), Some(task))
}

/// The presentation clock for one session's audio.
///
/// Anchored to the wire clock once and then advanced by exactly one packet
/// duration, which is what the Linux Pier does. Stamping each packet with the
/// wall clock instead would carry capture and scheduling jitter into the
/// presentation times, and a player that spaces audio by its timestamps would
/// reproduce that jitter as audible unevenness — the packets are 20 ms of
/// sound whatever moment the host happened to drain them.
#[derive(Debug, Default)]
pub struct AudioTimeline {
    next: Option<u32>,
}

impl AudioTimeline {
    /// Returns the timestamp for the next packet.
    fn next(&mut self) -> u32 {
        let timestamp = match self.next {
            Some(previous) => {
                previous.wrapping_add(u32::from(arcen_media::audio::AUDIO_V1_FRAME_DURATION_MS))
            }
            None => arcen_protocol::wire::now_wire_timestamp_ms(),
        };
        self.next = Some(timestamp);
        timestamp
    }
}

/// Frames one PCM packet for the wire.
///
/// The samples are interleaved 16-bit, which is what the shared audio contract
/// calls `audio-v1`, and they are written little-endian because that is what
/// the packet body is defined as; the header's own fields are big-endian and
/// are written by the shared encoder rather than by hand here.
fn encode_audio_packet(samples: &[i16], timestamp_ms: u32) -> Vec<u8> {
    let header = arcen_protocol::wire::encode_audio_header(arcen_protocol::wire::AudioHeader {
        codec: arcen_protocol::wire::AudioCodec::Pcm,
        timestamp_ms,
    });
    let mut payload = Vec::with_capacity(header.len() + samples.len() * 2);
    payload.extend_from_slice(&header);
    for sample in samples {
        payload.extend_from_slice(&sample.to_le_bytes());
    }
    payload
}

/// How often the loop asks whether a health snapshot is owed.
///
/// Not the snapshot interval itself — `SnapshotCadence` owns that. This is only
/// how often the question is asked, and it must be well under the cadence so a
/// stalled session is reported near its due time rather than a cadence late.
const HEALTH_TICK: std::time::Duration = std::time::Duration::from_millis(500);

/// How long a still desktop may go without sending anything.
///
/// One second, matching the Linux Pier. A Deck that has received nothing for
/// longer cannot tell a still desktop from a dead host.
const KEEPALIVE: Duration = Duration::from_secs(1);
/// The window each `health_stats` covers, as on the Linux and Windows Piers.
const HEALTH_STATS_WINDOW: Duration = Duration::from_secs(2);
/// How often the encoding rate is reconsidered.
const RATE_TICK: Duration = Duration::from_secs(1);
/// Longest the encoder sleeps on an idle desktop before checking what it owes.
const IDLE_WAKE: Duration = Duration::from_millis(100);

/// Returns the health-snapshot cadence for a session.
///
/// The interval is overridable so an end-to-end test can observe a real
/// snapshot without streaming for five seconds. A test that has to wait that
/// long gets skipped, and an emission nobody checks is an emission nobody
/// knows is broken.
fn snapshot_cadence() -> arcen_telemetry::SnapshotCadence {
    std::env::var("ARCEN_HEALTH_SNAPSHOT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map_or_else(
            arcen_telemetry::SnapshotCadence::new,
            arcen_telemetry::SnapshotCadence::every_secs,
        )
}

fn capture_frame_timeout() -> Duration {
    std::env::var(FRAME_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map_or(FRAME_TIMEOUT, Duration::from_millis)
}

fn first_frame_timeout() -> Duration {
    std::env::var(FIRST_FRAME_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map_or(FIRST_FRAME_TIMEOUT, Duration::from_millis)
}

pub fn write_timeout() -> Duration {
    std::env::var(WRITE_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map_or(WRITE_TIMEOUT, Duration::from_millis)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureWait {
    FirstFrameStillPending,
    IdleAfterFirstFrame,
}

fn classify_capture_wait(
    error: CaptureError,
    has_frame: bool,
    first_frame_wait: Duration,
    first_frame_limit: Duration,
) -> Result<CaptureWait, StreamError> {
    match error {
        CaptureError::FrameTimeout if !has_frame && first_frame_wait >= first_frame_limit => {
            Err(StreamError::Capture(CaptureError::FirstFrameTimeout))
        }
        CaptureError::FrameTimeout if !has_frame => Ok(CaptureWait::FirstFrameStillPending),
        CaptureError::FrameTimeout => Ok(CaptureWait::IdleAfterFirstFrame),
        CaptureError::StreamEnded => Err(StreamError::Capture(CaptureError::StreamEnded)),
        error => Err(StreamError::Capture(error)),
    }
}

/// How many outbound bulk messages — video, clipboard — may wait for the wire.
///
/// Bounded, so a client that stops reading still applies backpressure instead
/// of growing this without limit. Two, because everything queued here is
/// latency: the frames are already encoded and cannot be dropped to catch up.
/// Eight was a quarter of a second of 1440p that audio had to wait behind.
const WRITER_QUEUE_DEPTH: usize = 2;
/// How many priority messages — audio, replies, cursor shapes — may wait.
///
/// Eight audio packets is the same 160 ms the shared audio backlog allows.
const PRIORITY_QUEUE_DEPTH: usize = 8;

/// Owns the sink and drains the queue, so the session never awaits a flush.
///
/// `SinkExt::send` is `poll_ready` then `start_send` then `poll_flush`, and
/// awaiting it inside the session loop meant the session stopped reading
/// input, stopped draining audio and stopped taking frames off the producer
/// queue for as long as the wire took. Measured on the lab at 2560x1440: 26.33
/// ms in send and 71.96 ms of frames waiting behind it, against 42 ms of
/// capture and 24 ms of encode — the two largest numbers in the session, both
/// caused by the session doing the writing itself.
///
/// The Linux Pier has never done this: it pushes into a bounded channel and a
/// writer owns the sink. This is that shape, as a future the same task drives
/// rather than a spawned task, because the sink borrows the socket and cannot
/// outlive it.
///
/// # Errors
///
/// Returns the first write failure, which ends the session.
async fn drive_writer<S>(
    sink: &mut S,
    priority: &mut tokio::sync::mpsc::Receiver<Message>,
    bulk: &mut tokio::sync::mpsc::Receiver<Message>,
    bulk_writes: &arcen_media::video::VideoWriteMeter,
) -> Result<(), StreamError>
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    // Two lanes, the priority one always first: the Linux Pier's
    // `sender_loop` shape. Audio and replies are small and late audio is
    // audible; a picture waits one packet longer and nobody sees it. With one
    // FIFO, sound queued behind every frame ahead of it and arrived in bursts,
    // which the Deck heard as a queue swinging between trimmed and empty.
    let mut priority_open = true;
    let mut bulk_open = true;
    while priority_open || bulk_open {
        let (message, from_bulk) = tokio::select! {
            biased;
            message = priority.recv(), if priority_open => {
                if message.is_none() {
                    priority_open = false;
                }
                (message, false)
            }
            message = bulk.recv(), if bulk_open => {
                if message.is_none() {
                    bulk_open = false;
                }
                (message, true)
            }
        };
        if let Some(message) = message {
            // Video (and the refinement records on its queue) is unsent
            // until the transport takes it (`RateHints::video_backlog`).
            let write = from_bulk.then(|| bulk_writes.begin());
            send_message(sink, message).await?;
            drop(write);
        }
    }
    Ok(())
}

/// Hands a message to the writer, or reports that the writer is gone.
///
/// Awaits queue space, never the wire. A full queue is the client not reading,
/// which is backpressure worth feeling; a closed queue is the writer having
/// failed, and the error it failed with is the one the session reports.
async fn enqueue(
    writer: &tokio::sync::mpsc::Sender<Message>,
    message: Message,
) -> Result<(), StreamError> {
    writer
        .send(message)
        .await
        .map_err(|_| StreamError::PeerGone("writer stopped".to_owned()))
}

async fn stage_produced_frame(
    priority: &tokio::sync::mpsc::Sender<Message>,
    mut produced: Produced,
    pending_frame: &mut Option<Produced>,
) -> Result<Option<arcen_protocol::messages::ServedPipelineMsg>, StreamError> {
    let served = produced.served_pipeline.take();
    if let Some(message) = served.as_ref()
        && let Ok(text) = serde_json::to_string(&message)
    {
        enqueue(priority, Message::Text(text)).await?;
    }
    *pending_frame = Some(produced);
    Ok(served)
}

/// Sends what a Native tablet step produced: USB frames for the Deck's bulk
/// lane, then the tablet-mode result when Native tablet ended.
async fn send_tablet_output(
    writer: &tokio::sync::mpsc::Sender<Message>,
    output: crate::bridged_tablet::SessionOutput,
    input: Option<&mut crate::input_session::InputSession>,
    pointer: Option<&mut crate::bridged_tablet::HostPenPointer>,
) -> Result<(), StreamError> {
    // A pen this host reads itself (ADR 0022 §14) goes straight to the
    // injector; a failed post is logged, never fatal to the session.
    if let Some(input) = input {
        for pen in &output.pens {
            if let Err(error) = input.apply_host_pen(pen) {
                tracing::debug!(
                    target: arcen_telemetry::names::target::HID,
                    ?error,
                    "Native tablet: a pen event this host read was not posted"
                );
            }
        }
    }
    // The pointer it moved, for a Deck that draws its cursor there.
    if let Some(pointer) = pointer {
        pointer.observe(&output.positions);
        send_host_pen_pointer(writer, pointer, Instant::now()).await?;
    }
    // Each forwarded device's answer goes ahead of its first URB, on the
    // same queue as the frames.
    for record in output.usb {
        enqueue(
            writer,
            match record {
                crate::forwarded_devices::Outbound::Text(text) => Message::Text(text),
                crate::forwarded_devices::Outbound::Binary(frame) => Message::Binary(frame),
            },
        )
        .await?;
    }
    for frame in output.frames {
        enqueue(writer, Message::Binary(frame)).await?;
    }
    if let Some(notice) = output.notice {
        enqueue(writer, Message::Text(notice)).await?;
    }
    Ok(())
}

/// Sends the newest host pointer position a bridged pen moved, when one
/// waits and the rate allows it (on the input/cursor lane, `CursorPosition`).
async fn send_host_pen_pointer(
    writer: &tokio::sync::mpsc::Sender<Message>,
    pointer: &mut crate::bridged_tablet::HostPenPointer,
    now: Instant,
) -> Result<(), StreamError> {
    if let Some(record) = pointer.take_record(now) {
        enqueue(writer, Message::Binary(record.to_vec())).await?;
    }
    Ok(())
}

/// Resolves at `due` (never when `None`; the arm is disabled then).
/// Applies the input a session held while its lock screen brought the
/// password field up (`InputSession::apply_held`), sending any reply it owes:
/// a timer arm of the session loop, so the picture never waits on it.
async fn apply_held_input(
    writer: &tokio::sync::mpsc::Sender<Message>,
    input: Option<&mut crate::input_session::InputSession>,
) -> Result<(), StreamError> {
    let Some(session) = input else {
        return Ok(());
    };
    session
        .apply_held(Instant::now())
        .map_err(|error| StreamError::Input(error.to_string()))?;
    while let Some(reply) = session.take_reply() {
        enqueue(writer, Message::Text(reply)).await?;
    }
    Ok(())
}

async fn sleep_until_due(due: Option<Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due.into()).await,
        None => std::future::pending().await,
    }
}

async fn send_input_mode_results(
    writer: &tokio::sync::mpsc::Sender<Message>,
    results: &InputModeResults,
) -> Result<(), StreamError> {
    let cursor = serde_json::to_string(&results.cursor)
        .map_err(|error| StreamError::Protocol(format!("serialize cursor mode result: {error}")))?;
    enqueue(writer, Message::Text(cursor)).await?;
    let tablet = serde_json::to_string(&results.tablet)
        .map_err(|error| StreamError::Protocol(format!("serialize tablet mode result: {error}")))?;
    enqueue(writer, Message::Text(tablet)).await
}

/// Sends one message with an explicit write deadline.
///
/// # Errors
///
/// Returns [`StreamError::WriteTimeout`] when peer flow control prevents
/// progress, or [`StreamError::PeerGone`] when the framing layer fails.
pub async fn send_message_with_timeout<S>(
    sink: &mut S,
    message: Message,
    timeout: Duration,
) -> Result<(), StreamError>
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    tokio::time::timeout(timeout, futures_util::SinkExt::send(sink, message))
        .await
        .map_err(|_| StreamError::WriteTimeout)?
        .map_err(|error| StreamError::PeerGone(error.to_string()))
}

/// Sends one post-handshake message under the stream write deadline.
///
/// # Errors
///
/// Returns [`StreamError::WriteTimeout`] when peer flow control prevents
/// progress, or [`StreamError::PeerGone`] when the framing layer fails.
pub async fn send_message<S>(sink: &mut S, message: Message) -> Result<(), StreamError>
where
    S: futures_util::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    send_message_with_timeout(sink, message, write_timeout()).await
}

/// What an incoming message means for the stream loop.
pub(crate) enum Incoming {
    /// Handled; keep streaming.
    Continue,
    /// Transport path signal injected by a split service relay.
    PathSignal(arcen_telemetry::PathSignal),
    /// The lane relay's running count of video frames it is done with.
    VideoReleased(u64),
    /// Handled, and the client is owed this answer.
    Reply(String),
    /// A `health_ping`: the client is owed the pong, and the client
    /// telemetry it carried feeds the session's health.
    HealthPing {
        /// The `health_pong`.
        reply: String,
        /// The Deck's QoS and network facts, when it sent any.
        telemetry: Option<arcen_protocol::messages::ClientTelemetrySnapshotMsg>,
    },
    /// The microphone must stop while the session goes on.
    StopMicrophone(arcen_protocol::messages::PierMicrophoneStop),
    /// The Deck's `microphone_stream_stop` (`None`: it did not parse).
    ClientMicrophoneStop(Option<arcen_protocol::messages::MicrophoneStreamStopMsg>),
    /// The client is gone.
    PeerLeft,
}

/// Answers a session-control message, if this one expects an answer.
///
/// Control messages used to fall through to the input parser, where they were
/// counted as unsupported input and dropped — a `health_ping` got no pong, so
/// a Deck displaying host health displayed nothing, and the count that would
/// have shown it is not in the stream summary either.
fn handle_control(
    text: &str,
    stats: &mut StreamStats,
    keyframe_requests: Option<&std::sync::atomic::AtomicU64>,
    full_frame_requests: Option<&mut arcen_media::video::FullFrameRequestCoalescer>,
    refine: Option<&std::sync::mpsc::SyncSender<arcen_protocol::refine::RefineControlMsg>>,
) -> Option<Incoming> {
    // Read the type as the service's relay reads it (shared
    // `classify_session_text`): a message that is not a plain object with
    // one `type` is no control message here, so one the relay would have
    // refused as a service message can never be taken for one.
    let arcen_protocol::lanes::SessionText::Typed(kind) =
        arcen_protocol::lanes::classify_session_text(text)
    else {
        return None;
    };
    match kind.as_ref() {
        // Exact still image controls (the Deck's, or the relay's own when its
        // refine backlog overflowed). Ignored when this session does not
        // refine: never counted as input.
        "refine_reset" | "refine_control" => {
            if let (Some(refine), Ok(command)) = (
                refine,
                serde_json::from_str::<arcen_protocol::refine::RefineControlMsg>(text),
            ) {
                let _ = refine.try_send(command);
            }
            Some(Incoming::Continue)
        }
        arcen_protocol::messages::HEALTH_PING => {
            let health_ping =
                serde_json::from_str::<arcen_protocol::messages::HealthPingMsg>(text).ok()?;
            let health_reply = arcen_protocol::messages::HealthPongMsg {
                msg_type: arcen_protocol::messages::HEALTH_PONG.to_owned(),
                ping_timestamp_ms: health_ping.timestamp_ms,
                sequence: health_ping.sequence,
                server_timestamp_ms: u64::from(arcen_protocol::wire::now_wire_timestamp_ms()),
                server_state: "streaming".to_owned(),
            };
            serde_json::to_string(&health_reply)
                .ok()
                .map(|reply| Incoming::HealthPing {
                    reply,
                    telemetry: health_ping.client_telemetry,
                })
        }
        "path_signal" | "video_released" => {
            serde_json::from_str::<arcen_session::agent_relay::ServiceMessage>(text)
                .ok()
                .and_then(|message| match message {
                    arcen_session::agent_relay::ServiceMessage::PathSignal { signal, .. } => {
                        Some(Incoming::PathSignal(signal))
                    }
                    arcen_session::agent_relay::ServiceMessage::VideoReleased {
                        released, ..
                    } => Some(Incoming::VideoReleased(released)),
                    _ => None,
                })
        }
        arcen_protocol::messages::MICROPHONE_STREAM_STOP => Some(Incoming::ClientMicrophoneStop(
            serde_json::from_str::<arcen_protocol::messages::MicrophoneStreamStopMsg>(text).ok(),
        )),
        arcen_protocol::messages::REQUEST_FULL_FRAME => {
            stats.full_frame_requests += 1;
            let request_keyframe = full_frame_requests
                .map(|coalescer| coalescer.request(Instant::now()).deliver_now)
                .unwrap_or(true);
            if request_keyframe && let Some(requests) = keyframe_requests {
                requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Some(Incoming::Continue)
        }
        _ => None,
    }
}

/// The session's keyboard-layout watcher, for a Deck told `host_keymap`
/// and for keys posted as `CGEvent`s (`types_keys`), which carry the
/// layout's characters under Secure Event Input
/// (`InputController::set_host_keymap`). A watcher that cannot start leaves
/// the Deck assuming the layouts match, as before, and says so.
fn start_keymap_watch(
    host_keymap: bool,
    types_keys: bool,
) -> Option<crate::input::layout::KeymapWatch> {
    if !host_keymap && !types_keys {
        return None;
    }
    match std::env::current_exe()
        .and_then(|program| crate::input::layout::KeymapWatch::start(&program))
    {
        Ok(watch) => Some(watch),
        Err(error) => {
            tracing::warn!(
                target: arcen_telemetry::names::target::HID,
                %error,
                "cannot watch the keyboard layout; the Deck sends keys by position"
            );
            None
        }
    }
}

/// The watcher's next notice, as sent and as read (`None`: it stopped).
async fn next_keymap_notice(
    watch: Option<&mut crate::input::layout::KeymapWatch>,
) -> Option<(String, Option<arcen_protocol::messages::HostKeymapMsg>)> {
    let json = watch?.next().await?;
    let notice = serde_json::from_str::<arcen_protocol::messages::HostKeymapMsg>(&json).ok();
    if let Some(notice) = notice.as_ref() {
        tracing::info!(
            target: arcen_telemetry::names::target::HID,
            generation = notice.generation,
            layouts = ?notice.layouts,
            active_layout = ?notice.active_layout,
            positions = notice.keys.len(),
            "session keyboard layout read"
        );
    }
    Some((json, notice))
}

/// The next change of the desk's privacy (`None` once nobody sends any).
async fn next_desk_privacy(
    updates: Option<&mut crate::desk_privacy::DeskPrivacyUpdates>,
) -> Option<arcen_session::console_session::desk_privacy::DeskPrivacyStatus> {
    match updates {
        Some(updates) => updates.recv().await,
        None => std::future::pending().await,
    }
}

/// Tells the Deck the desk's privacy changed (`desk_privacy_update`).
async fn send_desk_privacy(
    priority: &tokio::sync::mpsc::Sender<Message>,
    status: arcen_session::console_session::desk_privacy::DeskPrivacyStatus,
) -> Result<(), StreamError> {
    let json = serde_json::to_string(&arcen_protocol::messages::DeskPrivacyUpdateMsg::new(
        status.token(),
    ))
    .map_err(|error| StreamError::Protocol(format!("desk_privacy_update: {error}")))?;
    enqueue(priority, Message::Text(json)).await
}

/// Hands a layout notice to the session's input, and to the Deck when it
/// was told `host_keymap`.
async fn take_keymap_notice(
    priority: &tokio::sync::mpsc::Sender<Message>,
    host_keymap: bool,
    input: Option<&mut crate::input_session::InputSession>,
    (json, notice): (String, Option<arcen_protocol::messages::HostKeymapMsg>),
) -> Result<(), StreamError> {
    if let (Some(input), Some(notice)) = (input, notice.as_ref()) {
        input.set_host_keymap(notice);
    }
    if host_keymap {
        enqueue(priority, Message::Text(json)).await?;
    }
    Ok(())
}

/// Applies one message from the client.
///
/// Text is either a clipboard offer or input; binary is dispatched by frame
/// type. A client asking for something this host has not built loses that
/// feature, not its desktop, so unsupported kinds are counted by name rather
/// than ending the session — counting is what makes the gap visible instead of
/// silent.
pub(crate) fn handle_incoming(
    message: Option<Result<Message, tokio_tungstenite::tungstenite::Error>>,
    stats: &mut StreamStats,
    clipboard: Option<(
        &mut arcen_protocol::clipboard::ClipboardReassembler,
        &crate::clipboard_session::ClipboardWorker,
    )>,
    microphone: Option<
        &mut crate::microphone_input::MicrophoneIngress<
            crate::microphone_input::NativeMicrophoneDevice,
        >,
    >,
    input: Option<&mut crate::input_session::InputSession>,
    keyframe_requests: Option<&std::sync::atomic::AtomicU64>,
    full_frame_requests: Option<&mut arcen_media::video::FullFrameRequestCoalescer>,
    refine: Option<&std::sync::mpsc::SyncSender<arcen_protocol::refine::RefineControlMsg>>,
) -> Result<Incoming, StreamError> {
    let (reassembler, worker) = match clipboard {
        Some((reassembler, worker)) => (Some(reassembler), Some(worker)),
        None => (None, None),
    };
    match message {
        Some(Ok(Message::Text(text))) => {
            let offer = read_clipboard_offer(&text);
            match (offer, reassembler) {
                // An offer opens a transfer. The shared reassembler owns what
                // follows: contiguity, sequence order, size and expiry are its
                // rules, not this host's.
                (Some(offer), Some(reassembler)) => {
                    // The negotiated direction, kind and size are checked
                    // before a reassembly starts, not when it completes.
                    let admitted = worker.is_some_and(|worker| {
                        arcen_media::clipboard::relay::admit_size(
                            worker.negotiation(),
                            arcen_media::clipboard::ClipboardFlow::ClientToHost,
                            offer.kind.into(),
                            usize::try_from(offer.size_bytes).unwrap_or(usize::MAX),
                        )
                        .is_ok()
                    });
                    if !admitted || reassembler.begin(offer).is_err() {
                        stats.clipboard_rejected += 1;
                    }
                }
                // An offer arriving on a session that negotiated no clipboard
                // is refused rather than parsed. Counting it is what separates
                // "the client is confused" from "the host dropped it".
                (Some(_), None) => stats.clipboard_rejected += 1,
                (None, _) => {
                    if let Some(outcome) =
                        handle_control(&text, stats, keyframe_requests, full_frame_requests, refine)
                    {
                        return Ok(outcome);
                    }
                    if let Some(session) = input {
                        session
                            .apply(&text)
                            .map_err(|error| StreamError::Input(error.to_string()))?;
                        if let Some(reply) = session.take_reply() {
                            return Ok(Incoming::Reply(reply));
                        }
                    }
                }
            }
            Ok(Incoming::Continue)
        }
        Some(Ok(Message::Close(_))) => Ok(Incoming::PeerLeft),
        // A Deck that left in order sent its close record; a stream that just
        // ends is a Deck that crashed or went silent (as the Linux Pier reads it).
        None => Err(StreamError::PeerGone(
            "the connection ended without a close record".to_owned(),
        )),
        Some(Ok(Message::Binary(bytes))) => {
            match dispatch_binary(&bytes, reassembler.zip(worker), microphone) {
                BinaryOutcome::Handled => {}
                BinaryOutcome::Rejected => stats.clipboard_rejected += 1,
                BinaryOutcome::MicrophoneRefused => {}
                BinaryOutcome::MicrophoneStop(stop) => return Ok(Incoming::StopMicrophone(stop)),
                BinaryOutcome::Unsupported(kind) => {
                    stats.unsupported_binary += 1;
                    stats.last_unsupported_binary = Some(kind);
                }
            }
            Ok(Incoming::Continue)
        }
        Some(Ok(_)) => Ok(Incoming::Continue),
        Some(Err(error)) => Err(StreamError::PeerGone(error.to_string())),
    }
}

/// Reads the clipboard and input counters and releases anything still held.
///
/// A key or button left down outlives the session on the physical machine, so
/// the release is unconditional rather than dependent on how the stream ended.
fn collect_peripheral_stats(
    stats: &mut StreamStats,
    clipboard: Option<&crate::clipboard_session::ClipboardWorker>,
    input: Option<&mut crate::input_session::InputSession>,
) {
    if let Some(clipboard) = clipboard {
        stats.clipboard = clipboard.stats();
    }
    if let Some(session) = input {
        stats.input = session.stats();
        let _ = session.release_all();
    }
}

/// The capture thread and the handles needed to read from and stop it.
#[derive(Clone)]
struct ProducerCancel {
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ProducerCancel {
    fn new() -> Self {
        Self {
            cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn token(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        std::sync::Arc::clone(&self.cancelled)
    }

    fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl Drop for ProducerCancel {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Producer {
    frames: tokio::sync::mpsc::Receiver<Result<Produced, String>>,
    cancelled: ProducerCancel,
    handle: std::thread::JoinHandle<Result<(), StreamError>>,
    /// Frames `ScreenCaptureKit` shed because the encoder was behind.
    dropped: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Full-frame requests published by the async session and consumed by the
    /// blocking encoder thread.
    keyframe_requests: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Frames not encoded because the compositor reported no change.
    suppressed: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Raw captured frames superseded before encode by the latest-wins handoff.
    superseded: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Rate-capped skips and idle evidence, for health.
    health: std::sync::Arc<CaptureHealthCounters>,
    /// The encoding rate the session wants, in bits per second; zero keeps
    /// the encoder's own.
    rate: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// The frame rate a Detail stream runs at, as the shared rate controller
    /// decided it (`RateController::detail_framerate`); zero keeps the
    /// capture's own.
    detail_fps: std::sync::Arc<std::sync::atomic::AtomicU32>,
}

/// What the encode loop publishes for health beyond the frame counts.
#[derive(Debug, Default)]
struct CaptureHealthCounters {
    /// See [`StreamStats::frames_detail_skipped`].
    detail_skipped: std::sync::atomic::AtomicU64,
    /// Frames Keel skipped because nothing changed.
    keel_unchanged: std::sync::atomic::AtomicU64,
    /// Each display's live source reports, registered once the capture
    /// starts and kept by `ScreenCaptureKit`'s callback, so each health
    /// window reads the evidence as it arrived.
    sources: std::sync::Mutex<Vec<std::sync::Arc<crate::capture::SourceReports>>>,
    /// Each display's offered frames (see [`StreamStats::offered_per_display`]),
    /// published by the multi-display loop.
    display_offered: std::sync::Mutex<Vec<u64>>,
}

impl CaptureHealthCounters {
    fn register_sources(&self, sources: Vec<std::sync::Arc<crate::capture::SourceReports>>) {
        *self
            .sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = sources;
    }

    fn publish_offered(&self, display: usize, offered: u64) {
        let mut displays = self
            .display_offered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if displays.len() <= display {
            displays.resize(display + 1, 0);
        }
        displays[display] = offered;
    }

    fn offered_per_display(&self) -> Vec<u64> {
        self.display_offered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Source reports per display. A single display's unchanged evidence is
    /// its `Idle` buffers plus Keel's unchanged skips; the multi-display loop
    /// has no Keel, so each display's is its own `Idle` buffers.
    fn reports_per_display(&self) -> Vec<arcen_telemetry::DamageSourceReports> {
        let keel = self
            .keel_unchanged
            .load(std::sync::atomic::Ordering::Relaxed);
        let sources = self
            .sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut per_display: Vec<arcen_telemetry::DamageSourceReports> =
            sources.iter().map(|source| source.report()).collect();
        match per_display.as_mut_slice() {
            [] => vec![arcen_telemetry::DamageSourceReports {
                unchanged: keel,
                ..arcen_telemetry::DamageSourceReports::default()
            }],
            [only] => {
                only.unchanged = only.unchanged.saturating_add(keel);
                per_display
            }
            _ => per_display,
        }
    }
}

/// Refreshes the capture-side counters the loops publish into `stats`.
fn load_capture_counters(
    stats: &mut StreamStats,
    dropped: &std::sync::atomic::AtomicU64,
    superseded: &std::sync::atomic::AtomicU64,
    suppressed: &std::sync::atomic::AtomicU64,
    health: &CaptureHealthCounters,
) {
    stats.frames_dropped = dropped.load(std::sync::atomic::Ordering::Relaxed);
    stats.raw_frames_superseded = superseded.load(std::sync::atomic::Ordering::Relaxed);
    stats.frames_suppressed = suppressed.load(std::sync::atomic::Ordering::Relaxed);
    stats.frames_detail_skipped = health
        .detail_skipped
        .load(std::sync::atomic::Ordering::Relaxed);
    stats.source_reports = health.reports_per_display();
    stats.offered_per_display = health.offered_per_display();
    stats.frames_unchanged = stats.source_reports.iter().fold(0_u64, |total, display| {
        total.saturating_add(display.unchanged)
    });
}

/// The counters a producer publishes and the requests it reads.
///
/// Grouped because they travel together and always have: four separate
/// arguments threaded through two spawn paths is four chances to pass the
/// wrong one.
#[derive(Clone, Copy)]
struct ProducerSignals<'a> {
    /// Set when the client has gone and the producer should stop.
    cancelled: &'a std::sync::atomic::AtomicBool,
    /// Frames `ScreenCaptureKit` shed because the encoder was behind.
    dropped: &'a std::sync::atomic::AtomicU64,
    /// Full-frame requests published by the async session.
    keyframe_requests: &'a std::sync::atomic::AtomicU64,
    /// Frames not encoded because the compositor reported no change.
    suppressed: &'a std::sync::atomic::AtomicU64,
    /// Raw captured frames superseded before encode by the latest-wins handoff.
    superseded: &'a std::sync::atomic::AtomicU64,
    /// Rate-capped skips and idle evidence, for health.
    health: &'a CaptureHealthCounters,
    /// The encoding rate the session wants; zero keeps the encoder's own.
    rate: &'a std::sync::atomic::AtomicU64,
    /// The Detail frame rate the session wants; zero keeps the capture's own.
    detail_fps: &'a std::sync::atomic::AtomicU32,
}

/// Spawns the capture and encode thread.
///
/// Capture and encode run off the async runtime because `ScreenCaptureKit` hands
/// frames to a dispatch queue and `VideoToolbox` encode blocks; doing either on
/// the runtime would stall every other task, and the objects involved are not
/// `Send`, so they must not cross an await point.
///
/// Cancellation is explicit rather than implied by the channel closing,
/// because the producer can be parked inside a blocking capture wait or a
/// blocking send when the client disappears.
fn spawn_producer(
    capture: CaptureConfig,
    codec: EncoderCodec,
    motion_priority: arcen_media::video::MotionPriority,
    requested_pipeline: Option<arcen_media::video::PipelineId>,
    served_pipeline: Option<arcen_protocol::messages::ServedStreamPipeline>,
    frame_budget: Option<u64>,
    refine: Option<crate::refine::MacRefine>,
) -> Producer {
    // Two, not eight. Encoded frames cannot be dropped to catch up — a P-frame
    // whose reference never arrived is corruption until the next keyframe — so
    // anything queued here is latency the person feels and cannot be recovered
    // from. The place to absorb a rate mismatch is the raw handoff, where a
    // superseded frame costs nothing, and that is already latest-wins.
    let (frames_tx, frames_rx) = tokio::sync::mpsc::channel::<Result<Produced, String>>(2);
    let cancelled = ProducerCancel::new();
    let producer_cancel = cancelled.token();
    // Published by the capture thread and read by the session, so a shedding
    // host is visible in the record rather than inferred from a low rate.
    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let producer_dropped = std::sync::Arc::clone(&dropped);
    let keyframe_requests = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let producer_keyframe_requests = std::sync::Arc::clone(&keyframe_requests);
    let suppressed = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let producer_suppressed = std::sync::Arc::clone(&suppressed);
    let superseded = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let producer_superseded = std::sync::Arc::clone(&superseded);
    let health = std::sync::Arc::new(CaptureHealthCounters::default());
    let producer_health = std::sync::Arc::clone(&health);
    let rate = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let producer_rate = std::sync::Arc::clone(&rate);
    let detail_fps = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let producer_detail_fps = std::sync::Arc::clone(&detail_fps);
    let producer = std::thread::spawn(move || {
        produce(
            capture,
            codec,
            motion_priority,
            requested_pipeline,
            served_pipeline,
            frame_budget,
            &frames_tx,
            ProducerSignals {
                cancelled: &producer_cancel,
                dropped: &producer_dropped,
                keyframe_requests: &producer_keyframe_requests,
                suppressed: &producer_suppressed,
                superseded: &producer_superseded,
                health: &producer_health,
                rate: &producer_rate,
                detail_fps: &producer_detail_fps,
            },
            refine,
        )
    });
    Producer {
        frames: frames_rx,
        cancelled,
        handle: producer,
        dropped,
        keyframe_requests,
        suppressed,
        superseded,
        health,
        rate,
        detail_fps,
    }
}

/// Spawns the multi-display producer, which runs one capture and encode
/// thread per display.
struct MultiProducerConfig {
    monitors: Vec<RegionStreamPlan>,
    codec: EncoderCodec,
    motion_priority: arcen_media::video::MotionPriority,
    requested_pipeline: Option<arcen_media::video::PipelineId>,
    served_pipeline: Option<arcen_protocol::messages::ServedStreamPipeline>,
    frame_budget: Option<u64>,
}

fn spawn_multi_producer(config: MultiProducerConfig) -> Producer {
    // Two per monitor, for the reason given in `spawn_producer`. Each
    // monitor's thread blocks on a full channel; only that monitor stalls.
    let depth = 2 * config.monitors.len().max(2);
    let (frames_tx, frames_rx) = tokio::sync::mpsc::channel::<Result<Produced, String>>(depth);
    let cancelled = ProducerCancel::new();
    let producer_cancel = cancelled.token();
    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let producer_dropped = std::sync::Arc::clone(&dropped);
    let keyframe_requests = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let producer_keyframe_requests = std::sync::Arc::clone(&keyframe_requests);
    let suppressed = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let producer_suppressed = std::sync::Arc::clone(&suppressed);
    let superseded = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let producer_superseded = std::sync::Arc::clone(&superseded);
    let health = std::sync::Arc::new(CaptureHealthCounters::default());
    let producer_health = std::sync::Arc::clone(&health);
    // The session's rate controller drives this; each display's thread
    // applies it to its own encoder, clamped to that region's ceiling.
    let rate = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let producer_rate = std::sync::Arc::clone(&rate);
    // Region encoders run at the capture rate; nothing reads this.
    let detail_fps = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let producer_detail_fps = std::sync::Arc::clone(&detail_fps);
    let producer = std::thread::spawn(move || {
        produce_multi(
            config,
            &frames_tx,
            ProducerSignals {
                cancelled: &producer_cancel,
                dropped: &producer_dropped,
                keyframe_requests: &producer_keyframe_requests,
                suppressed: &producer_suppressed,
                superseded: &producer_superseded,
                health: &producer_health,
                rate: &producer_rate,
                detail_fps: &producer_detail_fps,
            },
        )
    });
    Producer {
        frames: frames_rx,
        cancelled,
        handle: producer,
        dropped,
        keyframe_requests,
        suppressed,
        superseded,
        health,
        rate,
        detail_fps,
    }
}

/// Starts the pasteboard worker and the shared transfer reassembler.
///
/// A session without a pasteboard still streams; it just carries no clipboard,
/// which is better than refusing the desktop. The reassembler owns transfer
/// state — one transfer at a time, contiguous offsets, increasing sequence,
/// expiry of an abandoned offer — and re-deriving those rules per host is how
/// two hosts end up disagreeing about the same client.
fn start_clipboard(
    negotiation: Option<arcen_media::clipboard::ClipboardNegotiation>,
) -> Result<
    Option<(
        crate::clipboard_session::ClipboardWorker,
        arcen_protocol::clipboard::ClipboardReassembler,
    )>,
    StreamError,
> {
    // No negotiation means no pasteboard is opened at all. The host used to
    // start the worker unconditionally and let the policy refuse individual
    // payloads, which still read the local pasteboard on every poll for a user
    // who had switched the clipboard off.
    let Some(negotiation) = negotiation else {
        return Ok(None);
    };
    let worker = crate::clipboard_session::ClipboardWorker::start(negotiation, CLIPBOARD_POLL);
    let reassembler =
        arcen_protocol::clipboard::ClipboardReassembler::new(negotiation.policy().max_bytes)
            .map_err(|error| StreamError::Clipboard(format!("clipboard reassembler: {error:?}")))?;
    Ok(Some((worker, reassembler)))
}

/// Stops the capture thread and surfaces any failure it hit after its last
/// good frame.
///
/// The order matters. The producer can be blocked inside `blocking_send` on a
/// full channel, so it must be told to stop *and* the channel drained before
/// joining it — joining first would wait on a thread waiting on a receiver
/// nobody is reading. `join` also blocks, so it runs off the async runtime
/// rather than stalling every other task on this worker.
async fn shutdown_producer(
    cancelled: &ProducerCancel,
    frames_rx: &mut tokio::sync::mpsc::Receiver<Result<Produced, String>>,
    producer: std::thread::JoinHandle<Result<(), StreamError>>,
) -> Result<(), StreamError> {
    shutdown_producer_with_timeout(cancelled, frames_rx, producer, PRODUCER_JOIN_TIMEOUT).await
}

async fn shutdown_producer_with_timeout(
    cancelled: &ProducerCancel,
    frames_rx: &mut tokio::sync::mpsc::Receiver<Result<Produced, String>>,
    producer: std::thread::JoinHandle<Result<(), StreamError>>,
    timeout: Duration,
) -> Result<(), StreamError> {
    cancelled.cancel();
    frames_rx.close();
    while frames_rx.try_recv().is_ok() {}
    let joined = match crate::blocking::join_thread_with_timeout(
        "arcen-macos-producer-reaper",
        producer,
        timeout,
    )
    .await
    .map_err(|error| StreamError::Encode(format!("start capture reaper: {error}")))?
    {
        crate::blocking::JoinOutcome::Completed(joined) => joined,
        crate::blocking::JoinOutcome::TimedOut => {
            return Err(StreamError::Encode(format!(
                "capture thread did not stop within {timeout:?}"
            )));
        }
        crate::blocking::JoinOutcome::ReaperStopped => {
            return Err(StreamError::Encode(
                "capture reaper ended without a result".to_owned(),
            ));
        }
    };
    match joined {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(StreamError::Encode("capture thread panicked".to_owned())),
    }
}

/// The durations accumulated while streaming, summed across sent frames.
#[derive(Clone, Copy)]
struct Timings {
    total_frame: Duration,
    worst_frame: Duration,
    total_queue: Duration,
    total_send: Duration,
    total_capture_wait: Duration,
    total_encode: Duration,
}

/// Turns accumulated durations into the per-frame averages an operator reads.
///
/// Every mean is guarded on a non-zero frame count: a session that sent
/// nothing must report zero rather than a division by zero rendered as `NaN`,
/// which reads in a log like a measurement rather than an absence of one.
fn finalize_timings(stats: &mut StreamStats, elapsed: Duration, timings: Timings) {
    stats.elapsed_ms = elapsed.as_millis();
    let averages = arcen_telemetry::stage_averages(
        elapsed,
        stats.frames_sent,
        arcen_telemetry::StageTotals {
            frame: timings.total_frame,
            worst_frame: timings.worst_frame,
            capture_wait: timings.total_capture_wait,
            encode: timings.total_encode,
            send: timings.total_send,
        },
    );
    stats.sent_fps = averages.sent_fps;
    stats.mean_frame_ms = averages.mean_frame_ms;
    stats.max_frame_ms = averages.max_frame_ms;
    stats.mean_capture_wait_ms = averages.mean_capture_wait_ms;
    stats.mean_encode_ms = averages.mean_encode_ms;
    stats.mean_send_ms = averages.mean_send_ms;
    // Computed here rather than through the shared stage averages, which the
    // other hosts share and this measurement has not been proven useful to yet.
    stats.mean_queue_ms = if stats.frames_sent == 0 {
        0.0
    } else {
        #[allow(clippy::cast_precision_loss)]
        {
            timings.total_queue.as_secs_f64() * 1000.0 / stats.frames_sent as f64
        }
    };
}

/// How a measured rate compares with the rate this session promised, judged
/// by the shared health policy against the content that actually changed.
///
/// `ScreenCaptureKit` is damage-driven: a still desktop delivers almost no
/// frames, and this host then sends only a keepalive a second. Judged against
/// the target alone, an idle session that delivered every change read as
/// `degraded`. Judged against `fps_content` — changed frames captured, shed
/// or superseded, less those suppressed because nothing changed — it is
/// healthy, while a host that falls behind a busy screen still is not: the
/// frames it could not keep up with are counted in the content and never in
/// the sent rate.
#[cfg(test)]
fn health_verdict(
    rates: arcen_telemetry::SnapshotRates,
    fps_content: Option<u32>,
    fps_target: u32,
) -> &'static str {
    let sample = arcen_telemetry::QosSample {
        fps_actual: Some(rates.sent_fps),
        fps_target: Some(fps_target),
        fps_content,
        frames_sent: Some(rates.sent_frames),
        ..arcen_telemetry::QosSample::default()
    };
    arcen_observability::session_health::state_name(
        arcen_telemetry::assess_health(&sample, &arcen_telemetry::QosTargets::default()).overall,
    )
}

/// Frames carrying changed content that capture handed this session so far:
/// captured, shed by the capture callback, or superseded before encode, less
/// those Keel suppressed because nothing had changed.
///
/// `frames_captured` advances with each sent frame, so it can trail the live
/// suppression count by up to one keepalive interval; the subtraction
/// saturates rather than going negative across that gap.
fn frames_offered(stats: &StreamStats) -> u64 {
    stats
        .frames_captured
        .saturating_add(stats.frames_dropped)
        .saturating_add(stats.raw_frames_superseded)
        .saturating_sub(stats.frames_suppressed)
}

/// Whether a health window proved the screen still, on every display.
///
/// `ScreenCaptureKit` falling behind a busy screen is invisible in the
/// capture counts — it simply delivers fewer frames, and the encode loop's
/// waits time out just as they do on a still screen — so the offered rate
/// proves the content rate only in a window with positive evidence that the
/// screen did not change ([`StreamStats::source_reports`], judged by the
/// shared `arcen_telemetry::DamageSourceIdle`: a still report in the window,
/// or nothing delivered since the last one) — from every display, because
/// one still display says nothing about another that is falling behind. Any
/// other window reports no content rate and is judged against the target, as
/// the Linux and Windows Piers do with their capture loops' idle polls.
#[derive(Debug, Default, Clone)]
struct IdleEvidence {
    displays: Vec<arcen_telemetry::DamageSourceIdle>,
}

impl IdleEvidence {
    /// Consumes one window, given each display's reports so far.
    fn proven(&mut self, per_display: &[arcen_telemetry::DamageSourceReports]) -> bool {
        self.displays.resize_with(
            per_display.len(),
            arcen_telemetry::DamageSourceIdle::default,
        );
        // Every display consumes its window, proven or not.
        let proven = self
            .displays
            .iter_mut()
            .zip(per_display)
            .fold(true, |all, (display, reports)| {
                display.proven(*reports) && all
            });
        !per_display.is_empty() && proven
    }
}

/// The Deck's view of this host: one `health_stats` per
/// [`HEALTH_STATS_WINDOW`], built by the shared session health every Pier
/// runs (`arcen_observability::SessionHealth`: window, assessment of host
/// delivery and the Deck's client telemetry, two-window hysteresis), with the
/// QUIC path measured by the shared tracker.
///
/// The path is measured where the connection is: by this process when it
/// owns it, and otherwise by the network service, which fills `path` into
/// this message as it relays it (`relay.rs`).
struct HealthStatsReporter {
    health: arcen_observability::SessionHealth,
    path: arcen_transport::PathQualityTracker,
    codec: &'static str,
    chroma: &'static str,
    resolution: String,
    /// The rate each display is captured at (the primary's).
    fps_target: u32,
    /// Displays whose frames the counts include.
    outputs: u32,
    /// The sum of every display's own rate (`0`: `fps_target` times
    /// `outputs`), which the window is judged against.
    outputs_fps_target: u32,
    idle: IdleEvidence,
    /// Each display's own line, for a multi-display session.
    displays: Option<DisplayRates>,
    /// The last window's own assessment, for `HEALTH_SNAPSHOT`'s
    /// `window_state` (as the Linux and Windows Piers report it).
    last_window: Option<arcen_telemetry::HealthState>,
}

/// Each display's own rate in a multi-display session, and the one that fell
/// behind its content named with why (`health_stats.monitors`, the shared
/// `MonitorRates` the Linux and Windows Piers fill; ADR 0026: degrade
/// visibly).
///
/// A display's content rate is proven only in a window where that display's
/// capture showed positive evidence the screen did not change (an `Idle`
/// buffer, or nothing delivered since one: `arcen_telemetry::DamageSourceIdle`):
/// `ScreenCaptureKit` falling behind a busy screen simply delivers fewer
/// frames, so any other window owes the display's served rate.
#[derive(Debug)]
struct DisplayRates {
    /// Session monitor id and served rate, in display (capture) order.
    displays: Vec<(arcen_media::SessionMonitorId, u32)>,
    rates: arcen_observability::MonitorRates,
    offered_at: Vec<u64>,
    idle: Vec<arcen_telemetry::DamageSourceIdle>,
    window_started_ms: Option<u64>,
    /// The last window's evidence across every display, each judged on its
    /// own target and content (`arcen_telemetry::outputs_content`).
    content: arcen_telemetry::OutputsContent,
}

impl DisplayRates {
    fn new(displays: Vec<(arcen_media::SessionMonitorId, u32)>) -> Self {
        Self {
            displays,
            rates: arcen_observability::MonitorRates::default(),
            offered_at: Vec::new(),
            idle: Vec::new(),
            window_started_ms: None,
            content: arcen_telemetry::OutputsContent::default(),
        }
    }

    /// One window at the session clock `elapsed_ms`.
    fn observe(
        &mut self,
        elapsed_ms: u64,
        stats: &StreamStats,
        targets: &arcen_telemetry::QosTargets,
    ) -> (
        Vec<arcen_protocol::messages::MonitorRateMsg>,
        Vec<arcen_observability::MonitorRateChange>,
    ) {
        let window_ms = self
            .window_started_ms
            .map_or(HEALTH_STATS_WINDOW.as_secs() * 1_000, |started| {
                elapsed_ms.saturating_sub(started)
            })
            .max(1);
        self.window_started_ms = Some(elapsed_ms);
        let at = |counts: &[u64], display: usize| counts.get(display).copied().unwrap_or(0);
        self.idle.resize_with(
            self.displays.len(),
            arcen_telemetry::DamageSourceIdle::default,
        );
        let idle = &mut self.idle;
        let counters: Vec<arcen_observability::MonitorCounters> = self
            .displays
            .iter()
            .enumerate()
            .map(|(display, (monitor, fps_target))| {
                let offered = at(&stats.offered_per_display, display);
                let still = idle[display].proven(
                    stats
                        .source_reports
                        .get(display)
                        .copied()
                        .unwrap_or_default(),
                );
                let content_fps = still.then(|| {
                    let changed = offered.saturating_sub(at(&self.offered_at, display));
                    u32::try_from(
                        changed.saturating_mul(1_000).saturating_add(window_ms / 2) / window_ms,
                    )
                    .unwrap_or(u32::MAX)
                });
                arcen_observability::MonitorCounters {
                    session_monitor_id: monitor.get(),
                    fps_target: *fps_target,
                    frames_sent: at(&stats.sent_per_display, display),
                    content_fps,
                }
            })
            .collect();
        self.content = arcen_telemetry::outputs_content(
            counters
                .iter()
                .map(|display| (display.fps_target, display.content_fps)),
        );
        self.offered_at.clone_from(&stats.offered_per_display);
        self.rates.observe(elapsed_ms, &counters, targets)
    }
}

/// One health window: the message for the Deck, and the state change to log
/// when the hysteresis committed one.
struct HealthReport {
    message: arcen_protocol::messages::HealthStatsMsg,
    transition: Option<(
        arcen_telemetry::LifecycleEventKind,
        arcen_telemetry::StructuredFields,
    )>,
}

impl HealthStatsReporter {
    fn new(
        codec: EncoderCodec,
        chroma: arcen_media::ChromaSubsampling,
        width: usize,
        height: usize,
        fps_target: u32,
        outputs: u32,
    ) -> Self {
        Self {
            health: arcen_observability::SessionHealth::new_with_fps_warmup(
                arcen_telemetry::QosTargets::default(),
            ),
            path: arcen_transport::PathQualityTracker::default(),
            codec: match codec {
                EncoderCodec::H264 => "h264",
                EncoderCodec::Hevc => "h265",
            },
            chroma: chroma.token(),
            resolution: format!("{width}x{height}"),
            fps_target,
            outputs,
            outputs_fps_target: 0,
            idle: IdleEvidence::default(),
            displays: None,
            last_window: None,
        }
    }

    /// Adds each display's own line (session monitor id and served rate, in
    /// display order).
    fn with_display_rates(mut self, displays: Vec<(arcen_media::SessionMonitorId, u32)>) -> Self {
        self.displays = Some(DisplayRates::new(displays));
        self
    }

    /// Judges the window against the sum of every display's own rate.
    fn with_outputs_fps_target(mut self, outputs_fps_target: u32) -> Self {
        self.outputs_fps_target = outputs_fps_target;
        self
    }

    /// The session's committed health, for `HEALTH_SNAPSHOT`.
    fn committed(&self) -> CommittedHealth {
        CommittedHealth {
            state: self.health.committed(),
            cause: self.health.committed_cause(),
            window: self.last_window,
            outputs: self.outputs,
        }
    }

    /// Records the client telemetry a `health_ping` carried, on the same
    /// session clock [`Self::report`] uses.
    fn record_client(
        &mut self,
        elapsed: Duration,
        telemetry: Option<arcen_protocol::messages::ClientTelemetrySnapshotMsg>,
    ) {
        let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        self.health.record_client_at(elapsed_ms, telemetry);
    }

    fn report(
        &mut self,
        elapsed: Duration,
        stats: &StreamStats,
        connection: Option<&quinn::Connection>,
    ) -> HealthReport {
        let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        // `ScreenCaptureKit` is damage-driven, so a still desktop is judged
        // against the content that changed (`frames_offered`), not the
        // target, in a window that proved the screen still. The keepalive
        // owes a frame a second even then, and the shared policy judges a
        // window that sent nothing at all — early or late tick alike —
        // against the full target.
        let mut counters = arcen_observability::HostCounters {
            frames_sent: stats.frames_sent,
            frames_dropped: stats.frames_dropped,
            bytes_sent: stats.bytes_sent,
            input_events: stats.input.applied,
            content: arcen_observability::ContentEvidence::Offered {
                total: frames_offered(stats),
                proven: self.idle.proven(&stats.source_reports),
            },
            outputs: self.outputs,
            outputs_fps_target: self.outputs_fps_target,
            ..arcen_observability::HostCounters::default()
        };
        // Each display's own line, observed first: a display that sent
        // nothing while its content changed makes the window critical.
        let mut monitors = Vec::new();
        if let Some(displays) = self.displays.as_mut() {
            let (lines, changes) = displays.observe(elapsed_ms, stats, &self.health.targets());
            for change in &changes {
                arcen_observability::log_monitor_rate_change(change);
            }
            monitors = lines;
            // Each display owes its own content, as on the Linux and Windows
            // Piers: one still display proves nothing about a busy one, and
            // a busy one no longer makes a still one owe its whole rate.
            counters.content =
                arcen_observability::ContentEvidence::Rate(displays.content.fps_content);
            counters.outputs_fps_target = displays.content.fps_target;
            counters.stalled_outputs = displays.rates.stalled_outputs();
            counters.stalled_stream = displays.rates.stalled_stream();
        }
        let observation = self.health.observe(elapsed_ms, self.fps_target, counters);
        self.last_window = observation.assessment.overall;
        if let Some(error) = &observation.clock_error {
            tracing::warn!(
                target: arcen_telemetry::names::target::HEALTH,
                %error,
                "health tracker rejected a non-monotonic tick; assessment skipped"
            );
        }
        let mut message = arcen_observability::SessionHealth::health_stats(
            &observation,
            counters,
            self.fps_target,
            self.codec,
            self.chroma,
            self.resolution.clone(),
        );
        message.encode_time_ms = stats.mean_encode_ms;
        message.capture_time_ms = stats.mean_capture_wait_ms;
        message.path = connection.map(|connection| self.path.sample(elapsed, connection));
        if self.displays.is_some() {
            message.monitors = monitors;
        }
        message.host_notice =
            arcen_session::console_session::secure_prompt::HostNotice::for_session(
                elapsed,
                crate::audio::permission_prompt_pending(),
                crate::attached_desk::host_display_is_main(),
            )
            .map(|notice| notice.token().to_owned());
        HealthReport {
            message,
            transition: observation.transition,
        }
    }
}

/// The session's committed health for the network service
/// (`AgentMessage::CommittedHealth`), sent on every health tick beside the
/// Deck's `health_stats`: the same state the session's `HEALTH_*` transitions
/// and its own `HEALTH_SNAPSHOT` report, so the service's minute snapshot is
/// the worst of them (`ServiceHealth`) and not a second judgement. The
/// service consumes it; it never reaches the Deck. `None` while the session
/// has not settled on a state: that says nothing, so nothing is sent.
fn committed_health_message(state: Option<arcen_telemetry::HealthState>) -> Option<String> {
    let committed = state?;
    serde_json::to_string(&arcen_session::agent_relay::AgentMessage::CommittedHealth {
        committed: Some(committed),
    })
    .ok()
}

/// Logs a committed health state change (`HEALTH_OK`, `HEALTH_DEGRADED`,
/// `HEALTH_CRITICAL`), with the fields the shared session health built.
fn emit_health_transition(
    telemetry: &crate::observability::HostTelemetry,
    session_id: &arcen_telemetry::CorrelationId,
    transition: Option<(
        arcen_telemetry::LifecycleEventKind,
        arcen_telemetry::StructuredFields,
    )>,
) {
    let Some((kind, fields)) = transition else {
        return;
    };
    if !telemetry.is_enabled() {
        return;
    }
    telemetry.emit(
        kind,
        &crate::observability::SessionScope::service(session_id.clone()),
        fields,
        arcen_telemetry::names::target::HEALTH,
        "health state changed",
    );
}

/// What one `HEALTH_SNAPSHOT` reports: the snapshot window's rates and the
/// session's committed health.
struct SnapshotFacts {
    rates: arcen_telemetry::SnapshotRates,
    fps_content: Option<u32>,
    /// The window's whole target: every display's own rate added up.
    fps_target: u32,
    committed: CommittedHealth,
}

/// The session's committed health (the state its last `HEALTH_*` event
/// reported, and why) and the displays its counts add up.
#[derive(Debug, Clone, Copy)]
struct CommittedHealth {
    state: Option<arcen_telemetry::HealthState>,
    cause: Option<&'static str>,
    /// The last health window's own assessment.
    window: Option<arcen_telemetry::HealthState>,
    outputs: u32,
}

/// The `HEALTH_SNAPSHOT` fields for one snapshot window, as every Pier
/// reports them (`arcen_observability::session_health::snapshot_fields`):
/// `overall_state` is the committed state, so a snapshot never says
/// `critical` for a session no `HEALTH_CRITICAL` reported, with its cause
/// while unhealthy; `window_state` is the last health window's own
/// assessment by the session's health (each display judged, as on every
/// Pier); frame rates are per display, `outputs` the displays.
fn health_snapshot_fields(facts: &SnapshotFacts) -> Option<arcen_telemetry::StructuredFields> {
    use arcen_telemetry::FieldValue;
    let outputs = facts.committed.outputs.max(1);
    let mut fields = arcen_telemetry::lifecycle_fields::health_snapshot(
        arcen_observability::session_health::state_name(facts.committed.state),
        Some(facts.rates.sent_fps / outputs),
        Some(facts.fps_target.div_ceil(outputs)),
        facts.fps_content.map(|content| content / outputs),
    )?;
    if let Some(window) = facts.committed.window {
        fields
            .insert(
                "window_state",
                FieldValue::String(window.as_str().to_owned()),
            )
            .ok()?;
    }
    if let Some(cause) = facts.committed.cause.filter(|_| {
        facts
            .committed
            .state
            .is_some_and(|state| state != arcen_telemetry::HealthState::Ok)
    }) {
        fields
            .insert("dominant_cause", FieldValue::String(cause.to_owned()))
            .ok()?;
    }
    if outputs > 1 {
        fields
            .insert("outputs", FieldValue::Integer(i64::from(outputs)))
            .ok()?;
    }
    Some(fields)
}

/// Emits one `HEALTH_SNAPSHOT` for a live session.
///
/// The schema declares which fields a health snapshot carries, and the encode
/// and frame timings are not among them, so they are not smuggled in under
/// invented names. They reach the record through the session summary instead,
/// where the schema has somewhere to put them. What belongs here is the
/// measured frame rate, which is the number that shows a stall while it is
/// still happening rather than after the session ends.
fn emit_health_snapshot(
    telemetry: &crate::observability::HostTelemetry,
    session_id: &arcen_telemetry::CorrelationId,
    facts: SnapshotFacts,
    stats: &StreamStats,
) {
    if !telemetry.is_enabled() {
        return;
    }
    let Some(fields) = health_snapshot_fields(&facts) else {
        return;
    };
    telemetry.emit(
        arcen_telemetry::LifecycleEventKind::HealthSnapshot,
        &crate::observability::SessionScope::service(session_id.clone()),
        fields,
        arcen_telemetry::names::target::HEALTH,
        "health snapshot",
    );
    emit_health_diagnostics(facts.rates.sent_fps, stats);
}

fn emit_health_diagnostics(fps_actual: u32, stats: &StreamStats) {
    // The canonical HEALTH_SNAPSHOT schema has no field for per-stage timings
    // or input counters, and the schema is append-only and shared, so they are
    // not smuggled in under invented names. They ride the diagnostic channel
    // instead, which reaches the same sinks and keeps latency measurable
    // rather than asserted.
    //
    // Capture-wait, encode and send are reported separately because they fail
    // differently: a slow encoder and a slow network both show up as a low
    // frame rate, and only the split says which.
    tracing::info!(
        target: arcen_telemetry::names::target::MEDIA,
        fps_actual,
        frames_captured = stats.frames_captured,
        frames_dropped = stats.frames_dropped,
        raw_frames_superseded = stats.raw_frames_superseded,
        frames_encoded = stats.frames_encoded,
        frames_sent = stats.frames_sent,
        frames_suppressed = stats.frames_suppressed,
        frames_detail_skipped = stats.frames_detail_skipped,
        bytes_sent = stats.bytes_sent,
        mean_capture_wait_ms = stats.mean_capture_wait_ms,
        mean_frame_ms = stats.mean_frame_ms,
        mean_encode_ms = stats.mean_encode_ms,
        mean_send_ms = stats.mean_send_ms,
        mean_queue_ms = stats.mean_queue_ms,
        max_frame_ms = stats.max_frame_ms,
        "streaming",
    );
    // Pen throughput is reported whether or not a pen is in use: a zero here
    // during a tablet session is the evidence that samples are not arriving,
    // and it is only evidence if the line is printed when the count is zero.
    tracing::info!(
        target: arcen_telemetry::names::target::HID,
        input_applied = stats.input.applied,
        input_out_of_order = stats.input.out_of_order,
        pen_samples = stats.input.pen_samples,
        pen_proximity_edges = stats.input.pen_proximity_edges,
        pen_rejected = stats.input.pen_rejected,
        "input",
    );
}

/// Everything one streaming session needs besides its socket.
///
/// Grouped rather than passed as eight positional arguments, several of which
/// are `Option`s of unrelated things: at that width a call site can transpose
/// two of them and still compile.
#[derive(Debug)]
pub struct StreamSession<'a> {
    /// Which display, at what size and format.
    pub capture: CaptureConfig,
    /// Which encoder.
    pub codec: EncoderCodec,
    /// Shared detail/motion trade-off hook for this session.
    pub motion_priority: arcen_media::video::MotionPriority,
    /// What the Deck requested, retained for authoritative served-pipeline correction.
    pub requested_pipeline: Option<arcen_media::video::PipelineId>,
    /// What the handshake resolved after native proof/fallback/admin policy.
    pub served_pipeline: Option<arcen_protocol::messages::ServedStreamPipeline>,
    /// Stop after this many frames, for probes and tests.
    pub frame_budget: Option<u64>,
    /// Where normalized input coordinates land.
    pub input_bounds: crate::input::DesktopBounds,
    /// Where records go.
    pub telemetry: crate::observability::HostTelemetry,
    /// Ties this session's records together.
    pub session_id: arcen_telemetry::CorrelationId,
    /// Host audio, when the session carries it.
    pub audio: Option<&'a mut crate::audio::AudioCaptureSession>,
    /// The clipboard this session negotiated, if any.
    ///
    /// `None` means no pasteboard is opened at all. Starting the worker and
    /// letting a policy refuse individual payloads still reads the local
    /// pasteboard on every poll, for a user who had switched clipboard off.
    pub clipboard: Option<arcen_media::clipboard::ClipboardNegotiation>,
    /// Deck-to-host microphone ingress for this session, when negotiated.
    pub microphone: Option<
        &'a mut crate::microphone_input::MicrophoneIngress<
            crate::microphone_input::NativeMicrophoneDevice,
        >,
    >,
    /// Who draws the pointer: the Deck locally, or the compositor into the
    /// picture. Only the local case wants a shape reported.
    pub cursor_mode: arcen_protocol::messages::CursorMode,
    /// Authoritative cursor/tablet negotiation results for this session.
    pub input_mode_results: InputModeResults,
    /// The service's audio side channel for this session, when the Deck
    /// accepts audio on its own priority stream. Audio sent here never waits
    /// behind a video frame on the session socket.
    pub audio_channel: Option<tokio::net::UnixStream>,
    /// How audio is encoded for the wire.
    pub audio_encoding: AudioEncoding,
    /// Direct QUIC connection for path sampling. Relayed agents receive the
    /// same signal as local control messages injected by the service relay.
    pub path_signal_connection: Option<quinn::Connection>,
    /// Exact still image: the shared plan the hello stated (ADR 0016).
    pub refine: arcen_media::refine::RefinePlan,
    /// Tell the Deck this session's keyboard layout (`host_keymap`).
    pub host_keymap: bool,
    /// The desk's privacy as it changes, told to the Deck as
    /// `desk_privacy_update` (`DeskPrivacy::take_updates`).
    pub desk_privacy: Option<crate::desk_privacy::DeskPrivacyUpdates>,
    /// Counts each frame written, for a session that drops the stream.
    pub sent_frames: arcen_telemetry::SentFrames,
}

/// How a session's audio is encoded for the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioEncoding {
    /// 16-bit PCM, 1.5 Mbit/s for 48 kHz stereo.
    Pcm,
    /// Opus at the negotiated tier, through the shared encoder.
    Opus(arcen_media::audio::AudioBitrateTier),
}

impl AudioEncoding {
    /// The encoding a negotiated stream asks for. Anything that is not Opus is
    /// sent as PCM, which every Deck decodes.
    #[must_use]
    pub fn for_stream(stream: arcen_media::audio::ResolvedAudioStream) -> Self {
        if stream.codec == Some(arcen_protocol::wire::AudioCodec::Opus) {
            Self::Opus(stream.bitrate)
        } else {
            Self::Pcm
        }
    }
}

/// Turns captured 20 ms packets into wire audio frames.
struct AudioPacketEncoder {
    opus: Option<arcen_media::audio::OpusEncoder>,
    buffer: Vec<u8>,
}

impl AudioPacketEncoder {
    fn new(encoding: AudioEncoding) -> Self {
        let opus = match encoding {
            AudioEncoding::Pcm => None,
            AudioEncoding::Opus(tier) => match arcen_media::audio::OpusEncoder::new(tier) {
                Ok(encoder) => Some(encoder),
                Err(error) => {
                    tracing::warn!(
                        target: arcen_telemetry::names::target::MEDIA,
                        %error,
                        "no Opus encoder; audio is sent as PCM"
                    );
                    None
                }
            },
        };
        Self {
            opus,
            buffer: vec![0_u8; arcen_media::audio::MAX_OPUS_PACKET_BYTES],
        }
    }

    /// One wire frame for one packet, or `None` when encoding failed and the
    /// packet is better dropped than sent mislabelled.
    fn encode(&mut self, samples: &[i16], timestamp_ms: u32) -> Option<Vec<u8>> {
        let Some(opus) = self.opus.as_mut() else {
            return Some(encode_audio_packet(samples, timestamp_ms));
        };
        let length = opus.encode(samples, &mut self.buffer).ok()?;
        let header = arcen_protocol::wire::encode_audio_header(arcen_protocol::wire::AudioHeader {
            codec: arcen_protocol::wire::AudioCodec::Opus,
            timestamp_ms,
        });
        let mut payload = Vec::with_capacity(header.len() + length);
        payload.extend_from_slice(&header);
        payload.extend_from_slice(&self.buffer[..length]);
        Some(payload)
    }
}

/// One monitor's capture and region-frame identity.
#[derive(Debug, Clone, Copy)]
pub struct RegionStreamPlan {
    pub capture: CaptureConfig,
    pub monitor_id: arcen_media::SessionMonitorId,
    pub topology_generation: arcen_media::TopologyGeneration,
    pub stream_epoch: arcen_media::MediaStreamEpoch,
}

/// Everything a multi-monitor streaming session needs besides its socket.
#[derive(Debug)]
pub struct MultiStreamSession<'a> {
    pub monitors: Vec<RegionStreamPlan>,
    pub codec: EncoderCodec,
    pub motion_priority: arcen_media::video::MotionPriority,
    pub requested_pipeline: Option<arcen_media::video::PipelineId>,
    pub served_pipeline: Option<arcen_protocol::messages::ServedStreamPipeline>,
    pub frame_budget: Option<u64>,
    pub input: crate::input_session::InputMode,
    pub telemetry: crate::observability::HostTelemetry,
    pub session_id: arcen_telemetry::CorrelationId,
    pub audio: Option<&'a mut crate::audio::AudioCaptureSession>,
    /// The clipboard this session negotiated, if any.
    pub clipboard: Option<arcen_media::clipboard::ClipboardNegotiation>,
    /// Who draws the pointer: the Deck locally, or the compositor into the
    /// picture. Only the local case wants a shape reported.
    pub cursor_mode: arcen_protocol::messages::CursorMode,
    /// Authoritative cursor/tablet negotiation results for this session.
    pub input_mode_results: InputModeResults,
    /// How audio is encoded for the wire.
    pub audio_encoding: AudioEncoding,
    /// Direct QUIC connection for path sampling. Relayed agents receive the
    /// same signal as local control messages injected by the service relay.
    pub path_signal_connection: Option<quinn::Connection>,
    /// Tell the Deck this session's keyboard layout (`host_keymap`).
    pub host_keymap: bool,
    /// The desk's privacy as it changes, told to the Deck as
    /// `desk_privacy_update` (`DeskPrivacy::take_updates`).
    pub desk_privacy: Option<crate::desk_privacy::DeskPrivacyUpdates>,
    /// Counts each frame written, for a session that drops the stream.
    pub sent_frames: arcen_telemetry::SentFrames,
}

/// A stream that stopped before the client left cleanly.
///
/// Carries the statistics as well as the cause. A session that ran for
/// minutes and then lost its client has produced exactly the evidence someone
/// will want, and returning only the error threw all of it away: the frame
/// count reported as zero, and the latency summary never emitted at all. That
/// is backwards — an abrupt ending is the one most worth looking at.
#[derive(Debug)]
pub struct StreamEnded {
    /// What the session managed to do before it stopped.
    pub stats: StreamStats,
    /// Why it stopped.
    pub error: StreamError,
}

impl std::fmt::Display for StreamEnded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(formatter)
    }
}

/// Streams the desktop to a connected client until it leaves or the budget is
/// spent.
///
/// # Errors
///
/// Returns [`StreamEnded`] when capture, encode, or the socket fails. It
/// carries the statistics as well as the cause, so a session that streamed
/// for minutes before losing its client still reports what it did.
#[allow(clippy::too_many_lines)]
pub async fn stream(
    socket: &mut PierSocket,
    session: StreamSession<'_>,
) -> Result<StreamStats, Box<StreamEnded>> {
    let StreamSession {
        capture,
        codec,
        frame_budget,
        input_bounds,
        telemetry,
        session_id,
        mut audio,
        clipboard: clipboard_negotiation,
        mut microphone,
        cursor_mode: session_cursor_mode,
        input_mode_results,
        audio_channel,
        audio_encoding,
        path_signal_connection,
        motion_priority,
        requested_pipeline,
        served_pipeline,
        refine: refine_plan,
        host_keymap,
        mut desk_privacy,
        sent_frames,
    } = session;
    let operational_motion_priority =
        arcen_media::video::operational_motion_priority(served_pipeline.as_ref(), motion_priority);
    let mut audio_encoder = AudioPacketEncoder::new(audio_encoding);
    let (side_audio, side_audio_writer) = spawn_audio_channel(audio_channel);
    let (refine, mut refine_session) = start_refine(refine_plan, &capture);
    // The refinement budget from the link (ADR 0016 R6), only while the
    // session refines: what the writer handed on, and whether it holds.
    let mut refine_budget = match refine_plan {
        arcen_media::refine::RefinePlan::On { max_mbps, .. } if refine_session.is_some() => Some(
            arcen_media::refine::budget::RefineBudgetSampler::new(max_mbps),
        ),
        _ => None,
    };
    let mut refine_written = 0_u64;
    let mut refine_held = false;
    let Producer {
        frames: mut frames_rx,
        cancelled,
        handle: producer,
        dropped: capture_dropped,
        keyframe_requests,
        suppressed: capture_suppressed,
        superseded: raw_superseded,
        health: capture_health,
        rate: encode_rate,
        detail_fps,
    } = spawn_producer(
        capture,
        codec,
        operational_motion_priority,
        requested_pipeline,
        served_pipeline.clone(),
        frame_budget,
        refine,
    );
    // What the path carries decides how fast to encode; see
    // `arcen_media::rate_control`. The ceiling is what this session was sized
    // for, the rate the encoder starts at.
    let width = u32::try_from(capture.width).unwrap_or(u32::MAX);
    let height = u32::try_from(capture.height).unwrap_or(u32::MAX);
    let fps = capture.fps;
    let chroma = capture.pixel_format.chroma();
    let depth = capture.pixel_format.bit_depth();
    let writer_queue_depth = served_pipeline
        .as_ref()
        .and_then(arcen_media::video::PipelineId::from_served_wire)
        .map_or(WRITER_QUEUE_DEPTH, |pipeline| {
            arcen_media::video::pipeline_contract(pipeline)
                .queue
                .host_writer_messages
        });
    let policy = arcen_media::video::operational_rate_control_policy(
        served_pipeline.as_ref(),
        width,
        height,
        fps,
        chroma,
        depth,
        motion_priority,
    );
    let mut rate_controller = arcen_media::rate_control::RateController::new(policy);
    let mut last_detail_framerate = None;
    // Holds a follow-display session at the rate this host proves it
    // encodes, on the session's own offered/encoded counts.
    let mut governor = served_pipeline
        .as_ref()
        .and_then(arcen_media::video::PipelineId::from_served_wire)
        .and_then(|pipeline| arcen_media::video::HostRateGovernor::for_pipeline(pipeline, fps));
    let mut governor_mark = (0_u64, 0_u64);
    // The encoder's working time at the last rate tick: the governor's
    // proof that VideoToolbox, not the capture cadence, kept the rate down.
    let mut governor_busy_mark = Duration::ZERO;
    let mut current_served_pipeline = served_pipeline.clone();
    let mut path_state = arcen_telemetry::PathSignalState::default();
    let mut latest_path_signal: Option<arcen_media::rate_control::PathSignal> = None;
    let mut rate_tick = tokio::time::interval(RATE_TICK);
    let rate_control = std::env::var("ARCEN_RATE_CONTROL").as_deref() != Ok("0");
    let mut rate_mark = (0_u64, 0_u64, Duration::ZERO);

    // The rate this session promised, so a snapshot can say whether it is being
    // met rather than only whether anything arrived at all.
    let fps_target = capture.fps;
    let started = Instant::now();
    let mut cadence = snapshot_cadence();
    let mut snapshot_idle = IdleEvidence::default();
    // Driven by a timer rather than by frame arrival. The check used to sit
    // after `send_frame`, so the one condition a health snapshot exists to
    // report — no frames at all — produced no snapshot either. A capture that
    // wedged went silent in exactly the way a healthy idle desktop does.
    //
    // The tick is deliberately finer than the cadence: `due` is the authority
    // on when a snapshot is owed, and asking it often costs a comparison.
    let mut health_tick = tokio::time::interval(HEALTH_TICK);
    health_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut health_stats_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + HEALTH_STATS_WINDOW,
        HEALTH_STATS_WINDOW,
    );
    health_stats_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The session's screen lock, known to the service before any share starts.
    let lock_watch = crate::screen_lock::LockWatch::start();
    let mut health_stats = HealthStatsReporter::new(
        codec,
        capture.pixel_format.chroma(),
        capture.width,
        capture.height,
        capture.fps,
        1,
    );
    let mut stats = StreamStats {
        monitors_served: 1,
        ..StreamStats::default()
    };
    let mut total_queue = Duration::ZERO;
    let mut total_send = Duration::ZERO;
    let mut total_capture_wait = Duration::ZERO;
    let mut total_encode = Duration::ZERO;
    let mut total_frame = Duration::ZERO;
    let mut worst_frame = Duration::ZERO;

    // The fallible part runs inside its own scope so that whatever happens,
    // the timings are finalised and the summary is emitted below. Returning
    // early from here used to skip both, which meant the sessions that ended
    // badly — the ones worth investigating — were the only ones that left no
    // latency evidence and a frame count of zero.
    // Owned outside the fallible block so the counters survive every ending.
    // Declared inside, a `?` anywhere in the loop dropped them before anything
    // could be read, and `finish` then reported the zeroes it started with —
    // for exactly the sessions worth investigating.
    //
    // Ownership, not a shared borrow: `ClipboardWorker` holds an
    // `mpsc::Receiver`, which is `Send` but not `Sync`, so a `&` spanning an
    // await would make this future non-`Send` and unspawnable.
    let mut input = crate::input_session::InputSession::new(input_bounds).ok();
    // A failed start is carried in rather than raised here, so it still ends the
    // session through `finish` and is reported like every other stream failure.
    let (mut clipboard, clipboard_start) = match start_clipboard(clipboard_negotiation) {
        Ok(worker) => (worker, None),
        Err(error) => (None, Some(error)),
    };

    let outcome: Result<(), StreamError> = async {
        if let Some(error) = clipboard_start {
            return Err(error);
        }
        // Split so video can be written while input is read. Without this the
        // session could only do one at a time, and a client pressing a key
        // while frames flowed would be ignored until the stream paused.
        let (mut sink, mut incoming) = socket.split();
        // The writer owns the sink; the loop below owns a queue into it. See
        // `drive_writer` for why the session must not do its own flushing.
        let (writer, mut writer_queue) = tokio::sync::mpsc::channel::<Message>(writer_queue_depth);
        let (priority, mut priority_queue) =
            tokio::sync::mpsc::channel::<Message>(PRIORITY_QUEUE_DEPTH);
        let bulk_writes = arcen_media::video::VideoWriteMeter::default();
        // Frames the lane relay is done with, once it reports
        // (`Incoming::VideoReleased`): until then it is unknown whether the
        // relay still holds video, and the rate controller is told so.
        let mut video_released: Option<u64> = None;
        let pump = drive_writer(&mut sink, &mut priority_queue, &mut writer_queue, &bulk_writes);
        tokio::pin!(pump);
        send_input_mode_results(&priority, &input_mode_results).await?;
        // The lock state first, so the service knows it before a share starts.
        if let Some(text) = lock_watch.report() {
            let _ = priority.try_send(Message::Text(text));
        }
        // Native tablet (ADR 0022): inactive unless the handshake accepted it.
        let (mut native_tablet, first) = crate::bridged_tablet::SessionTablet::start(
            input_mode_results.native_tablet.clone(),
            &input_mode_results.tablet,
            &input_mode_results.forwarding,
        );
        // Where a pen this host reads itself puts the pointer, for a Deck
        // that draws its cursor at host positions (negotiated in the hello).
        let mut host_pen_pointer = if input_mode_results.cursor.cursor_positions {
            crate::bridged_tablet::HostPenPointer::new(capture.width, capture.height)
        } else {
            None
        };
        send_tablet_output(&priority, first, input.as_mut(), host_pen_pointer.as_mut()).await?;
        // A session without an event source still streams; it just carries no
        // input, which is better than refusing the desktop.
        // Only worth running when the Deck draws the pointer itself. In host
        // cursor mode the compositor already draws the real one into the
        // picture, and naming it as well would have the Deck draw a second.
        let cursor = if session_cursor_mode == arcen_protocol::messages::CursorMode::Local {
            crate::cursor_probe::CursorWatcher::start(cursor_report(
                input_mode_results.cursor.cursor_images,
                vec![pointer_output(
                    0,
                    (
                        input_bounds.origin_x,
                        input_bounds.origin_y,
                        input_bounds.width,
                        input_bounds.height,
                    ),
                    capture.width,
                )],
            ))
        } else {
            None
        };
        warn_unreadable_cursor(cursor.is_none(), session_cursor_mode);
        let mut cursor_tick = tokio::time::interval(CURSOR_POLL);
        let mut cursor_shapes_sent = 0_u64;
        let mut cursor_images_sent = 0_u64;
        let mut clipboard_tick = tokio::time::interval(CLIPBOARD_POLL);
        let mut clipboard_send_tick = tokio::time::interval(CLIPBOARD_SEND_TICK);
        let mut audio_tick = tokio::time::interval(AUDIO_POLL);
        let mut microphone_tick = microphone_playout_clock().await;
        let mut audio_clock = AudioTimeline::default();
        let mut clipboard_sender = ClipboardSender::new();
        let mut full_frame_requests =
            arcen_media::video::FullFrameRequestCoalescer::new(FULL_FRAME_KEYFRAME_GUARD);
        let mut full_frame_tick = tokio::time::interval(Duration::from_millis(50));
        full_frame_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        // The writer runs concurrently with the whole loop, not as one arm
        // inside it. As an arm it was polled only between iterations, so the
        // moment an arm awaited queue space the one task that drains that
        // queue stopped being polled: the session waited for the writer and
        // the writer waited to be polled. A Deck that vanished mid-frame left
        // the host wedged — holding its capacity-one session lease, refusing
        // every later connection with "a session is already active" until the
        // agent was restarted. Capture must never hold an invalid session
        // indefinitely; the wait is bounded.
        // A finished frame waiting for room in the video lane. Taken from the
        // encoder only when there is room, so the loop never blocks on video:
        // while the lane is full the encoder waits, and capture's latest-frame
        // slot replaces the picture it would have encoded next.
        let mut pending_frame: Option<Produced> = None;
        let mut pending_tile: Option<Vec<u8>> = None;
        let mut keymap_watch = start_keymap_watch(
            host_keymap,
            input
                .as_ref()
                .is_some_and(crate::input_session::InputSession::types_text),
        );
        let streaming = async {
        loop {
            let host_pen_pointer_due = host_pen_pointer
                .as_ref()
                .and_then(crate::bridged_tablet::HostPenPointer::due_at);
            let held_input_due = input
                .as_ref()
                .and_then(crate::input_session::InputSession::held_input_due);
            tokio::select! {
                biased;
                // Input first: a keystroke waiting behind a frame is a keystroke
                // the person feels as lag.
                message = incoming.next() => {
                    if let Some(Ok(Message::Binary(bytes))) = &message
                        && native_tablet.takes(bytes)
                    {
                        let output = native_tablet.on_deck_frame(bytes);
                        send_tablet_output(&priority, output, input.as_mut(), host_pen_pointer.as_mut()).await?;
                        continue;
                    }
                    if let Some(Ok(Message::Text(text))) = &message
                        && let Some(record) = crate::bridged_tablet::SessionTablet::device_record(text)
                    {
                        let output = native_tablet.on_device_record(record);
                        send_tablet_output(&priority, output, input.as_mut(), host_pen_pointer.as_mut()).await?;
                        continue;
                    }
                    let clipboard_arg = clipboard
                        .as_mut()
                        .map(|(worker, reassembler)| (reassembler, &*worker));
                    match handle_incoming(
                        message,
                        &mut stats,
                        clipboard_arg,
                        microphone.as_deref_mut(),
                        input.as_mut(),
                        Some(&keyframe_requests),
                        Some(&mut full_frame_requests),
                        refine_session.as_ref().map(|refine| &refine.controls),
                    )? {
                        Incoming::Continue => continue,
                        Incoming::PathSignal(signal) => {
                            latest_path_signal = Some(signal);
                            continue;
                        }
                        Incoming::VideoReleased(released) => {
                            video_released = Some(released);
                            continue;
                        }
                        Incoming::Reply(text) => {
                            enqueue(&priority, Message::Text(text)).await?;
                            continue;
                        }
                        Incoming::HealthPing { reply, telemetry } => {
                            health_stats.record_client(started.elapsed(), telemetry);
                            enqueue(&priority, Message::Text(reply)).await?;
                            continue;
                        }
                        Incoming::StopMicrophone(stop) => {
                            if let Some(ingress) = microphone.as_deref_mut() {
                                stop_microphone_mid_session(&priority, ingress, stop).await?;
                            }
                        }
                        Incoming::ClientMicrophoneStop(stop) => {
                            let generation = microphone.as_deref().map(
                                crate::microphone_input::MicrophoneIngress::generation,
                            );
                            match (stop, microphone.as_deref_mut()) {
                                (Some(stop), Some(ingress)) if stop.is_valid_for(generation) => {
                                    // Its own teardown record says how the
                                    // stop went; the session goes on.
                                    unverified_microphone_cleanup(
                                        ingress.shutdown_wait("client_stop").await,
                                    )?;
                                    tracing::info!(
                                        target: arcen_telemetry::names::target::MEDIA,
                                        reason = ?stop.reason,
                                        "client stopped microphone publication"
                                    );
                                }
                                _ => {
                                    return Err(StreamError::Protocol(
                                        "invalid microphone_stream_stop for this session".to_owned(),
                                    ));
                                }
                            }
                        }
                        Incoming::PeerLeft => break,
                    }
                }
                output = native_tablet.next(), if native_tablet.needs_next() => {
                    send_tablet_output(&priority, output, input.as_mut(), host_pen_pointer.as_mut()).await?;
                }
                notice = next_keymap_notice(keymap_watch.as_mut()), if keymap_watch.is_some() => {
                    match notice {
                        Some(notice) => {
                            take_keymap_notice(&priority, host_keymap, input.as_mut(), notice).await?;
                        }
                        None => keymap_watch = None,
                    }
                    continue;
                }
                status = next_desk_privacy(desk_privacy.as_mut()), if desk_privacy.is_some() => {
                    match status {
                        Some(status) => send_desk_privacy(&priority, status).await?,
                        None => desk_privacy = None,
                    }
                    continue;
                }
                () = sleep_until_due(held_input_due), if held_input_due.is_some() => {
                    apply_held_input(&priority, input.as_mut()).await?;
                }
                () = sleep_until_due(host_pen_pointer_due), if host_pen_pointer_due.is_some() => {
                    if let Some(pointer) = host_pen_pointer.as_mut() {
                        send_host_pen_pointer(&priority, pointer, Instant::now()).await?;
                    }
                    continue;
                }
                _ = full_frame_tick.tick() => {
                    if full_frame_requests.poll(Instant::now()).deliver_now {
                        keyframe_requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    continue;
                }
                _ = microphone_tick.tick(), if microphone.as_deref().is_some_and(
                    crate::microphone_input::MicrophoneIngress::is_open,
                ) => {
                    if let Some(ingress) = microphone.as_deref_mut()
                        && let Err(error) = ingress.playout_tick()
                    {
                        tracing::warn!(
                            target: arcen_telemetry::names::target::MEDIA,
                            generation = ingress.generation(),
                            reason = ?error,
                            "macOS microphone playout failed; the microphone stops and the session goes on"
                        );
                        stop_microphone_mid_session(
                            &priority,
                            ingress,
                            arcen_protocol::messages::PierMicrophoneStop::Playout,
                        )
                        .await?;
                    }
                    continue;
                }
                _ = audio_tick.tick() => {
                    // Audio is drained on its own cadence rather than between
                    // frames: a desktop that stops changing stops producing
                    // frames, and audio that only moved when the picture did
                    // would drop out exactly when someone is listening to
                    // something on a still screen.
                    send_audio(
                        &priority,
                        side_audio.as_ref(),
                        &mut audio_encoder,
                        audio.as_deref_mut(),
                        &mut audio_clock,
                        &mut stats.audio_packets_sent,
                        &mut stats.audio_packets_dropped,
                    )
                    .await?;
                    continue;
                }
                permit = writer.reserve(), if pending_frame.is_some() => {
                    let permit = permit
                        .map_err(|_| StreamError::PeerGone("writer stopped".to_owned()))?;
                    // Exact still image: the frame's fence (and a barrier)
                    // go first, one message each, on the same ordered queue.
                    if let Some(frame) = pending_frame.as_mut()
                        && !frame.refine_before.is_empty()
                    {
                        permit.send(Message::Binary(frame.refine_before.remove(0)));
                        continue;
                    }
                    if let Some(frame) = pending_frame.take() {
                        let accumulators = Accumulators {
                            total_queue: &mut total_queue,
                            total_send: &mut total_send,
                            total_capture_wait: &mut total_capture_wait,
                            total_encode: &mut total_encode,
                            total_frame: &mut total_frame,
                            worst_frame: &mut worst_frame,
                        };
                        send_frame(permit, frame, &mut stats, &sent_frames, accumulators);
                    }
                    continue;
                }
                _ = health_stats_tick.tick() => {
                    if let Some(session) = input.as_ref() {
                        stats.input = session.stats();
                    }
                    load_capture_counters(
                        &mut stats,
                        &capture_dropped,
                        &raw_superseded,
                        &capture_suppressed,
                        &capture_health,
                    );
                    finalize_timings(
                        &mut stats,
                        started.elapsed(),
                        Timings {
                            total_frame,
                            worst_frame,
                            total_queue,
                            total_send,
                            total_capture_wait,
                            total_encode,
                        },
                    );
                    let report = health_stats.report(
                        started.elapsed(),
                        &stats,
                        path_signal_connection.as_ref(),
                    );
                    stats.worst_health = health_stats.health.worst_committed();
                    if let Some(session) = input.as_ref() {
                        stats.input = session.stats();
                    }
                    emit_health_transition(&telemetry, &session_id, report.transition);
                    if let Ok(text) = serde_json::to_string(&report.message) {
                        enqueue(&priority, Message::Text(text)).await?;
                        stats.health_stats_sent += 1;
                    }
                    // Best effort and never waiting: the next tick says it
                    // again, and a service-only metric must not hold the
                    // session loop behind a full lane.
                    if let Some(text) = committed_health_message(health_stats.committed().state) {
                        let _ = priority.try_send(Message::Text(text));
                    }
                    // The session's screen lock, for the service's shares: the
                    // service cannot read this session's own window-server
                    // record. Best effort, said again every tick.
                    if let Some(text) = lock_watch.report() {
                        let _ = priority.try_send(Message::Text(text));
                    }
                    continue;
                }
                _ = health_tick.tick() => {
                    // A session that streams for an hour should leave an hour
                    // of evidence, not one summary at the end that a crash
                    // discards. The rate is measured over the window that
                    // actually elapsed, so a stall reads as a low number and a
                    // dead capture as zero, rather than as silence.
                    load_capture_counters(
                        &mut stats,
                        &capture_dropped,
                        &raw_superseded,
                        &capture_suppressed,
                        &capture_health,
                    );
                    if let Some(rates) = cadence.due_rates(
                        started.elapsed(),
                        stats.frames_sent,
                        frames_offered(&stats),
                    ) {
                        let fps_content =
                            snapshot_idle
                                .proven(&stats.source_reports)
                                .then_some(rates.offered_fps);
                        // Refreshed here rather than only at the end, so a pen
                        // that stops arriving mid-session is visible while the
                        // session is still up.
                        if let Some(session) = input.as_ref() {
                            stats.input = session.stats();
                        }
                        finalize_timings(
                            &mut stats,
                            started.elapsed(),
                            Timings {
                                total_frame,
                                worst_frame,
                                total_queue,
                                total_send,
                                total_capture_wait,
                                total_encode,
                            },
                        );
                        emit_health_snapshot(
                            &telemetry,
                            &session_id,
                            SnapshotFacts {
                                rates,
                                fps_content,
                                fps_target,
                                committed: health_stats.committed(),
                            },
                            &stats,
                        );
                    }
                    continue;
                }
                _ = rate_tick.tick() => {
                    let (bytes, frames, queued) = rate_mark;
                    let frames_now = stats.frames_sent.saturating_sub(frames);
                    let offered = frames_offered(&stats);
                    let encoded = stats.frames_encoded;
                    if let Some(governor) = governor.as_mut() {
                        let second = |now: u64, then: u64| {
                            u32::try_from(now.saturating_sub(then)).unwrap_or(u32::MAX)
                        };
                        // What the encode loop was asked for: the published
                        // Detail rate, zero while it keeps the session's.
                        let asked = match detail_fps.load(std::sync::atomic::Ordering::Relaxed) {
                            0 => governor.fps(),
                            published => published,
                        };
                        let load = arcen_media::video::EncoderLoad {
                            busy_ms: Some(
                                u32::try_from(
                                    total_encode.saturating_sub(governor_busy_mark).as_millis(),
                                )
                                .unwrap_or(u32::MAX),
                            ),
                            pacing: None,
                            budget_bound: false,
                        };
                        if let Some(step) = governor.observe(
                            second(encoded, governor_mark.1),
                            Some(second(offered, governor_mark.0)),
                            asked,
                            load,
                        ) {
                            log_governor_step(step, fps);
                            last_detail_framerate = None;
                        }
                    }
                    governor_mark = (offered, encoded);
                    governor_busy_mark = total_encode;
                    let host_fps = governor
                        .as_ref()
                        .map_or(fps, arcen_media::video::HostRateGovernor::fps);
                    let path = path_signal_connection
                        .as_ref()
                        .map(|connection| {
                            arcen_transport::observe_quinn_path_signal(
                                &mut path_state,
                                started.elapsed(),
                                connection,
                            )
                        })
                        .or(latest_path_signal);
                    let sample = arcen_media::rate_control::RateSample {
                        delivered_bytes: stats.bytes_sent.saturating_sub(bytes),
                        peak_pipeline_delivered_bytes: stats.bytes_sent.saturating_sub(bytes),
                        elapsed: RATE_TICK,
                        mean_frame_wait: total_queue
                            .saturating_sub(queued)
                            .checked_div(u32::try_from(frames_now).unwrap_or(u32::MAX))
                            .unwrap_or_default(),
                        frames: frames_now,
                        pipeline_count: 1,
                        path,
                    };
                    rate_mark = (stats.bytes_sent, stats.frames_sent, total_queue);
                    let refine_tick = match (refine_budget.as_mut(), refine_session.as_ref()) {
                        (Some(sampler), Some(session)) => {
                            let tick = sampler.window(arcen_media::refine::budget::RefineBudgetInputs {
                                elapsed: RATE_TICK,
                                path: sample.path,
                                interactive_bytes: sample.delivered_bytes,
                                refine_bytes_total: refine_written,
                                video_backlog: pending_frame.is_some(),
                                video_frame_wait: sample.mean_frame_wait,
                                video_target_bps: rate_controller.target_bps(),
                            });
                            refine_held = tick.decision.hold.is_some();
                            if let Some(
                                arcen_media::capenc_control::CapencControlCommand::RefineRate {
                                    bps,
                                    hold,
                                },
                            ) = tick.decision.capenc_command()
                            {
                                session.set_link_rate(bps, hold);
                            }
                            let summary = sampler.summary(&tick);
                            if tick.changed {
                                tracing::info!(
                                    target: arcen_telemetry::names::target::MEDIA,
                                    "{} {summary}",
                                    arcen_telemetry::names::refine::BUDGET
                                );
                            } else {
                                tracing::debug!(
                                    target: arcen_telemetry::names::target::MEDIA,
                                    "{} {summary}",
                                    arcen_telemetry::names::refine::BUDGET
                                );
                            }
                            Some(tick)
                        }
                        _ => None,
                    };
                    if rate_control {
                        let hints = arcen_media::rate_control::RateHints {
                            refine_active: refine_tick
                                .is_some_and(|tick| tick.decision.refine_active),
                            video_backlog: video_released.map(|released| {
                                bulk_writes.unsent(
                                    pending_frame.is_some()
                                        || writer.capacity() < writer.max_capacity()
                                        || stats.frames_sent > released,
                                )
                            }),
                            ..arcen_media::rate_control::RateHints::default()
                        };
                        let change = rate_controller.observe_with(sample, hints);
                        if let Some(reason) = rate_controller.last_refine_deferral() {
                            if let Some(sampler) = refine_budget.as_mut() {
                                sampler.note_video_deferral();
                            }
                            tracing::debug!(
                                target: arcen_telemetry::names::target::MEDIA,
                                reason = reason.token(),
                                "encoder rate waits: refinement pauses first"
                            );
                        }
                        if let Some(change) = change {
                            encode_rate.store(change.target_bps, std::sync::atomic::Ordering::Relaxed);
                            tracing::info!(
                                target: arcen_telemetry::names::target::MEDIA,
                                previous_bps = change.previous_bps,
                                target_bps = change.target_bps,
                                reason = change.reason.token(),
                                delivered_bps = sample.delivered_bytes * 8,
                                rtt_ms = sample.path.map(|path| path.rtt().as_millis()),
                                queue_delay_ms = rate_controller.last_queue_delay().map(|delay| delay.as_millis()),
                                path_queue_delay_ms = sample.path.map(|path| path.queue_delay().as_millis()),
                                idle_queue = rate_controller.last_idle_queue(),
                                loss_rate_permille = sample.path.map(loss_rate_permille),
                                mean_frame_wait_ms = sample.mean_frame_wait.as_secs_f64() * 1000.0,
                                "encoder rate follows the path"
                            );
                        }
                        publish_detail_framerate(
                            &rate_controller,
                            operational_motion_priority,
                            host_fps,
                            &detail_fps,
                            &mut last_detail_framerate,
                        );
                    }
                    continue;
                }
                _ = clipboard_tick.tick() => {
                    clipboard_sender.poll_latest(clipboard.as_ref().map(|(worker, _)| worker));
                    if clipboard_sender.has_work() {
                        clipboard_sender.send_one(&writer).await?;
                    }
                    continue;
                }
                ready = frames_rx.recv(), if pending_frame.is_none() && !cancelled.is_cancelled() => {
                    match ready {
                        Some(next) => {
                            let served_update = stage_produced_frame(
                                &priority,
                                next.map_err(StreamError::Encode)?,
                                &mut pending_frame,
                            )
                            .await?;
                            if let Some(served_update) = served_update
                                && Some(served_update.served.clone()) != current_served_pipeline
                            {
                                current_served_pipeline = Some(served_update.served.clone());
                                let policy = arcen_media::video::operational_rate_control_policy(
                                    current_served_pipeline.as_ref(),
                                    width,
                                    height,
                                    fps,
                                    chroma,
                                    depth,
                                    motion_priority,
                                );
                                let start_bps = policy.start_bps;
                                rate_controller =
                                    arcen_media::rate_control::RateController::new(policy);
                                encode_rate.store(
                                    start_bps,
                                    std::sync::atomic::Ordering::Relaxed,
                                );
                                // A new contract starts at its own rate.
                                last_detail_framerate = None;
                                publish_detail_framerate(
                                    &rate_controller,
                                    operational_motion_priority,
                                    fps,
                                    &detail_fps,
                                    &mut last_detail_framerate,
                                );
                            }
                            continue;
                        }
                        None => break,
                    }
                }
                _ = cursor_tick.tick(), if cursor.is_some() => {
                    // After frames: a pointer shape is worth a few
                    // milliseconds of delay and a picture is not.
                    match cursor.as_ref().and_then(
                        crate::cursor_probe::CursorWatcher::take_changed,
                    ) {
                        Some(crate::cursor_probe::CursorMessage::Shape(message)) => {
                            if let Ok(text) = serde_json::to_string(&message) {
                                enqueue(&priority, Message::Text(text)).await?;
                                cursor_shapes_sent += 1;
                            }
                        }
                        // On the input/cursor lane, like `CursorPosition`.
                        Some(crate::cursor_probe::CursorMessage::Record(record)) => {
                            enqueue(&priority, Message::Binary(record)).await?;
                            cursor_images_sent += 1;
                        }
                        None => {}
                    }
                    continue;
                }
                _ = clipboard_send_tick.tick(), if clipboard_sender.has_work() => {
                    clipboard_sender.send_one(&writer).await?;
                    continue;
                }
                // Exact still image: tiles and digests, behind every video
                // frame on the same writer; the relay puts them on the
                // refine lane.
                record = async {
                    match refine_session.as_mut() {
                        Some(refine) => refine.tiles.recv().await,
                        None => std::future::pending().await,
                    }
                }, if pending_tile.is_none() && pending_frame.is_none() && !refine_held => {
                    match record {
                        Some(record) => pending_tile = Some(record),
                        // The worker is gone; the frame path reports why.
                        None => refine_session = None,
                    }
                    continue;
                }
                permit = writer.reserve(), if pending_tile.is_some() && pending_frame.is_none() => {
                    let permit = permit
                        .map_err(|_| StreamError::PeerGone("writer stopped".to_owned()))?;
                    if let Some(record) = pending_tile.take() {
                        refine_written = refine_written.saturating_add(record.len() as u64);
                        permit.send(Message::Binary(record));
                    }
                    continue;
                }
            }
        }

        // Reported together, because separately they mislead. Images seen
        // counts what the desktop actually did; the rest counts what was
        // sent. Images climbing while nothing is sent means the polling works
        // and what follows it does not — which is a different bug from the
        // cursor never changing at all, and the two look identical otherwise.
        if let Some(cursor) = cursor.as_ref() {
            tracing::info!(
                target: arcen_telemetry::names::target::HID,
                cursor_images_seen = cursor.images_seen(),
                cursor_images_sent,
                cursor_images_refused = cursor.images_refused(),
                cursor_shapes_sent,
                "cursor shape reporting"
            );
        }
        if let Some(pointer) = host_pen_pointer.as_ref() {
            tracing::info!(
                target: arcen_telemetry::names::target::HID,
                host_pen_positions_sent = pointer.reports(),
                "host pointer positions for a pen this host read"
            );
        }
        Ok::<(), StreamError>(())
        };
        tokio::pin!(streaming);
        tokio::select! {
            biased;
            // The writer failing ends the session however healthy the loop
            // looks: everything the loop does is queue work for it.
            result = &mut pump => result,
            result = &mut streaming => result,
        }
    }
    .await;
    let cleanup = shutdown_producer(&cancelled, &mut frames_rx, producer).await;
    let outcome = match (outcome, cleanup) {
        (Ok(()), cleanup) => cleanup,
        (Err(error), _) => Err(error),
    };

    load_capture_counters(
        &mut stats,
        &capture_dropped,
        &raw_superseded,
        &capture_suppressed,
        &capture_health,
    );

    // On every ending, not only the clean one.
    collect_peripheral_stats(
        &mut stats,
        clipboard.as_ref().map(|(worker, _)| worker),
        input.as_mut(),
    );

    finish(
        stats,
        outcome,
        &telemetry,
        started.elapsed(),
        Timings {
            total_frame,
            worst_frame,
            total_queue,
            total_send,
            total_capture_wait,
            total_encode,
        },
    )
}

/// Streams every admitted monitor as region-video frames.
///
/// # Errors
///
/// Returns [`StreamEnded`] when capture, encode, or the socket fails. It
/// carries aggregate statistics across every monitor.
#[allow(clippy::needless_continue, clippy::too_many_lines)]
pub async fn stream_multi(
    socket: &mut PierSocket,
    session: MultiStreamSession<'_>,
) -> Result<StreamStats, Box<StreamEnded>> {
    let MultiStreamSession {
        monitors,
        codec,
        motion_priority,
        requested_pipeline,
        served_pipeline,
        frame_budget,
        input,
        telemetry,
        session_id,
        mut audio,
        clipboard: clipboard_negotiation,
        cursor_mode: session_cursor_mode,
        mut input_mode_results,
        audio_encoding,
        path_signal_connection,
        host_keymap,
        mut desk_privacy,
        sent_frames,
    } = session;
    let mut audio_encoder = AudioPacketEncoder::new(audio_encoding);
    // Counted before the plans are moved into the producer.
    let region_count = u32::try_from(monitors.len()).unwrap_or(1).max(1);
    // Each display at its own rate: the window owes their sum.
    let fps_target = monitors
        .iter()
        .map(|monitor| monitor.capture.fps)
        .fold(0_u32, u32::saturating_add);
    let primary_capture = monitors.first().map(|monitor| monitor.capture);
    // Every display in its own scale and pixel space, numbered by its
    // display id: displays of different scales show the pointer at each
    // one's own size.
    let cursor_outputs: Vec<arcen_input::cursor::PointerOutput> = monitors
        .iter()
        .filter_map(|monitor| {
            let display = monitor.capture.display_id;
            crate::displays::point_bounds(display)
                .map(|bounds| pointer_output(display, bounds, monitor.capture.width))
        })
        .collect();
    // Each display's identity and own rate, in capture order.
    let display_rates: Vec<(arcen_media::SessionMonitorId, u32)> = monitors
        .iter()
        .map(|monitor| (monitor.monitor_id, monitor.capture.fps))
        .collect();
    let operational_motion_priority =
        arcen_media::video::operational_motion_priority(served_pipeline.as_ref(), motion_priority);
    let Producer {
        frames: mut frames_rx,
        cancelled,
        handle: producer,
        dropped: capture_dropped,
        keyframe_requests,
        suppressed: capture_suppressed,
        superseded: raw_superseded,
        health: capture_health,
        rate: encode_rate,
        detail_fps: _,
    } = spawn_multi_producer(MultiProducerConfig {
        monitors,
        codec,
        motion_priority: operational_motion_priority,
        requested_pipeline,
        served_pipeline: served_pipeline.clone(),
        frame_budget,
    });

    // Every monitor in a multi-display session is captured at the same rate,
    // and the aggregate `frames_sent` counts all of them, so the target a
    // snapshot is judged against is that rate times the number of regions.
    // Comparing an aggregate against a single display's target would report a
    // healthy two-screen session as running at double its contract.
    let writer_queue_depth = served_pipeline
        .as_ref()
        .and_then(arcen_media::video::PipelineId::from_served_wire)
        .map_or(WRITER_QUEUE_DEPTH, |pipeline| {
            arcen_media::video::pipeline_contract(pipeline)
                .queue
                .host_writer_messages
        });
    let started = Instant::now();
    let mut cadence = snapshot_cadence();
    let mut snapshot_idle = IdleEvidence::default();
    // Driven by a timer rather than by frame arrival. The check used to sit
    // after `send_frame`, so the one condition a health snapshot exists to
    // report — no frames at all — produced no snapshot either. A capture that
    // wedged went silent in exactly the way a healthy idle desktop does.
    //
    // The tick is deliberately finer than the cadence: `due` is the authority
    // on when a snapshot is owed, and asking it often costs a comparison.
    let mut health_tick = tokio::time::interval(HEALTH_TICK);
    health_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut health_stats_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + HEALTH_STATS_WINDOW,
        HEALTH_STATS_WINDOW,
    );
    health_stats_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The session's screen lock, known to the service before any share starts.
    let lock_watch = crate::screen_lock::LockWatch::start();
    let mut health_stats = HealthStatsReporter::new(
        codec,
        primary_capture.map_or(arcen_media::ChromaSubsampling::Yuv420, |capture| {
            capture.pixel_format.chroma()
        }),
        primary_capture.map_or(0, |capture| capture.width),
        primary_capture.map_or(0, |capture| capture.height),
        // The primary display's own rate for the Deck; the shared session
        // health judges the aggregate counts against every display's own.
        primary_capture.map_or(0, |capture| capture.fps),
        region_count,
    )
    .with_outputs_fps_target(fps_target)
    .with_display_rates(display_rates.clone());
    let mut stats = StreamStats {
        sent_per_display: vec![0; display_rates.len()],
        monitors_served: region_count,
        ..StreamStats::default()
    };
    let mut total_queue = Duration::ZERO;
    let mut total_send = Duration::ZERO;
    let mut total_capture_wait = Duration::ZERO;
    let mut total_encode = Duration::ZERO;
    let mut total_frame = Duration::ZERO;
    let mut worst_frame = Duration::ZERO;

    // Owned outside the fallible block so the counters survive every ending.
    // Declared inside, a `?` anywhere in the loop dropped them before anything
    // could be read, and `finish` then reported the zeroes it started with —
    // for exactly the sessions worth investigating.
    //
    // Ownership, not a shared borrow: `ClipboardWorker` holds an
    // `mpsc::Receiver`, which is `Send` but not `Sync`, so a `&` spanning an
    // await would make this future non-`Send` and unspawnable.
    let mut input = input.start().ok();
    // A failed start is carried in rather than raised here, so it still ends the
    // session through `finish` and is reported like every other stream failure.
    let (mut clipboard, clipboard_start) = match start_clipboard(clipboard_negotiation) {
        Ok(worker) => (worker, None),
        Err(error) => (None, Some(error)),
    };

    let outcome: Result<(), StreamError> = async {
        if let Some(error) = clipboard_start {
            return Err(error);
        }
        let (mut sink, mut incoming) = socket.split();
        // The writer owns the sink; the loop below owns a queue into it. See
        // `drive_writer` for why the session must not do its own flushing.
        let (writer, mut writer_queue) = tokio::sync::mpsc::channel::<Message>(writer_queue_depth);
        let (priority, mut priority_queue) =
            tokio::sync::mpsc::channel::<Message>(PRIORITY_QUEUE_DEPTH);
        let bulk_writes = arcen_media::video::VideoWriteMeter::default();
        // Frames the lane relay is done with, once it reports
        // (`Incoming::VideoReleased`): until then it is unknown whether the
        // relay still holds video, and the rate controller is told so.
        let mut video_released: Option<u64> = None;
        let pump = drive_writer(&mut sink, &mut priority_queue, &mut writer_queue, &bulk_writes);
        tokio::pin!(pump);
        // Host pointer positions are reported only on the single-display
        // path, where a pen sample's fraction is the captured display's.
        input_mode_results.cursor.cursor_positions = false;
        send_input_mode_results(&priority, &input_mode_results).await?;
        // The lock state first, so the service knows it before a share starts.
        if let Some(text) = lock_watch.report() {
            let _ = priority.try_send(Message::Text(text));
        }
        // Native tablet (ADR 0022): inactive unless the handshake accepted it.
        let (mut native_tablet, first) = crate::bridged_tablet::SessionTablet::start(
            input_mode_results.native_tablet.clone(),
            &input_mode_results.tablet,
            &input_mode_results.forwarding,
        );
        send_tablet_output(&priority, first, input.as_mut(), None).await?;
        // Only worth running when the Deck draws the pointer itself. In host
        // cursor mode the compositor already draws the real one into the
        // picture, and naming it as well would have the Deck draw a second.
        let cursor = if session_cursor_mode == arcen_protocol::messages::CursorMode::Local {
            crate::cursor_probe::CursorWatcher::start(cursor_report(
                input_mode_results.cursor.cursor_images,
                cursor_outputs.clone(),
            ))
        } else {
            None
        };
        warn_unreadable_cursor(cursor.is_none(), session_cursor_mode);
        let mut cursor_tick = tokio::time::interval(CURSOR_POLL);
        let mut cursor_shapes_sent = 0_u64;
        let mut cursor_images_sent = 0_u64;
        let mut clipboard_tick = tokio::time::interval(CLIPBOARD_POLL);
        let mut clipboard_send_tick = tokio::time::interval(CLIPBOARD_SEND_TICK);
        let mut audio_tick = tokio::time::interval(AUDIO_POLL);
        let mut audio_clock = AudioTimeline::default();
        let mut clipboard_sender = ClipboardSender::new();
        let mut full_frame_requests =
            arcen_media::video::FullFrameRequestCoalescer::new(FULL_FRAME_KEYFRAME_GUARD);
        let mut full_frame_tick = tokio::time::interval(Duration::from_millis(50));
        full_frame_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let primary_capture = primary_capture
            .ok_or_else(|| StreamError::Capture(CaptureError::StartFailed("no monitors".to_owned())))?;
        let (width, height, fps, chroma, depth) = (
            u32::try_from(primary_capture.width).unwrap_or(u32::MAX),
            u32::try_from(primary_capture.height).unwrap_or(u32::MAX),
            primary_capture.fps,
            primary_capture.pixel_format.chroma(),
            primary_capture.pixel_format.bit_depth(),
        );
        let policy = arcen_media::video::operational_rate_control_policy(
            served_pipeline.as_ref(),
            width,
            height,
            fps,
            chroma,
            depth,
            motion_priority,
        );
        let mut rate_controller = arcen_media::rate_control::RateController::new(policy);
        let mut current_served_pipeline = served_pipeline.clone();
        let mut path_state = arcen_telemetry::PathSignalState::default();
        let mut latest_path_signal: Option<arcen_media::rate_control::PathSignal> = None;
        let mut rate_tick = tokio::time::interval(RATE_TICK);
        rate_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let rate_control = std::env::var("ARCEN_RATE_CONTROL").as_deref() != Ok("0");
        let mut rate_marks = MultiRateMarks::default();
        let mut monitor_bytes: std::collections::BTreeMap<arcen_media::SessionMonitorId, u64> =
            std::collections::BTreeMap::new();
        let multi_pipeline_count = region_count;

        // Concurrent with the whole loop, not an arm inside it: see the
        // single-display path above for the deadlock that arrangement caused.
        // A finished frame waiting for room in the video lane. Taken from the
        // encoder only when there is room, so the loop never blocks on video:
        // while the lane is full the encoder waits, and capture's latest-frame
        // slot replaces the picture it would have encoded next.
        let mut pending_frame: Option<Produced> = None;
        let mut keymap_watch = start_keymap_watch(
            host_keymap,
            input
                .as_ref()
                .is_some_and(crate::input_session::InputSession::types_text),
        );
        let streaming = async {
        loop {
            let held_input_due = input
                .as_ref()
                .and_then(crate::input_session::InputSession::held_input_due);
            tokio::select! {
                biased;
                message = incoming.next() => {
                    if let Some(Ok(Message::Binary(bytes))) = &message
                        && native_tablet.takes(bytes)
                    {
                        let output = native_tablet.on_deck_frame(bytes);
                        send_tablet_output(&priority, output, input.as_mut(), None).await?;
                        continue;
                    }
                    if let Some(Ok(Message::Text(text))) = &message
                        && let Some(record) = crate::bridged_tablet::SessionTablet::device_record(text)
                    {
                        let output = native_tablet.on_device_record(record);
                        send_tablet_output(&priority, output, input.as_mut(), None).await?;
                        continue;
                    }
                    let clipboard_arg = clipboard
                        .as_mut()
                        .map(|(worker, reassembler)| (reassembler, &*worker));
                    match handle_incoming(
                        message,
                        &mut stats,
                        clipboard_arg,
                        None,
                        input.as_mut(),
                        Some(&keyframe_requests),
                        Some(&mut full_frame_requests),
                        None,
                    )? {
                        Incoming::Continue => continue,
                        Incoming::PathSignal(signal) => {
                            latest_path_signal = Some(signal);
                            continue;
                        }
                        Incoming::VideoReleased(released) => {
                            video_released = Some(released);
                            continue;
                        }
                        Incoming::Reply(text) => {
                            enqueue(&priority, Message::Text(text)).await?;
                            continue;
                        }
                        Incoming::HealthPing { reply, telemetry } => {
                            health_stats.record_client(started.elapsed(), telemetry);
                            enqueue(&priority, Message::Text(reply)).await?;
                            continue;
                        }
                        // This loop carries no microphone: nothing to stop.
                        Incoming::StopMicrophone(_) | Incoming::ClientMicrophoneStop(_) => continue,
                        Incoming::PeerLeft => break,
                    }
                }
                output = native_tablet.next(), if native_tablet.needs_next() => {
                    send_tablet_output(&priority, output, input.as_mut(), None).await?;
                }
                notice = next_keymap_notice(keymap_watch.as_mut()), if keymap_watch.is_some() => {
                    match notice {
                        Some(notice) => {
                            take_keymap_notice(&priority, host_keymap, input.as_mut(), notice).await?;
                        }
                        None => keymap_watch = None,
                    }
                    continue;
                }
                status = next_desk_privacy(desk_privacy.as_mut()), if desk_privacy.is_some() => {
                    match status {
                        Some(status) => send_desk_privacy(&priority, status).await?,
                        None => desk_privacy = None,
                    }
                    continue;
                }
                () = sleep_until_due(held_input_due), if held_input_due.is_some() => {
                    apply_held_input(&priority, input.as_mut()).await?;
                    continue;
                }
                _ = full_frame_tick.tick() => {
                    if full_frame_requests.poll(Instant::now()).deliver_now {
                        keyframe_requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    continue;
                }
                _ = audio_tick.tick() => {
                    send_audio(
                        &priority,
                        None,
                        &mut audio_encoder,
                        audio.as_deref_mut(),
                        &mut audio_clock,
                        &mut stats.audio_packets_sent,
                        &mut stats.audio_packets_dropped,
                    )
                    .await?;
                    continue;
                }
                permit = writer.reserve(), if pending_frame.is_some() => {
                    let permit = permit
                        .map_err(|_| StreamError::PeerGone("writer stopped".to_owned()))?;
                    if let Some(frame) = pending_frame.take() {
                        account_monitor_bytes(&mut monitor_bytes, frame.monitor_id, frame.payload.len() as u64);
                        account_display_frame(&mut stats.sent_per_display, &display_rates, frame.monitor_id);
                        let accumulators = Accumulators {
                            total_queue: &mut total_queue,
                            total_send: &mut total_send,
                            total_capture_wait: &mut total_capture_wait,
                            total_encode: &mut total_encode,
                            total_frame: &mut total_frame,
                            worst_frame: &mut worst_frame,
                        };
                        send_frame(permit, frame, &mut stats, &sent_frames, accumulators);
                    }
                    continue;
                }
                _ = rate_tick.tick() => {
                    let frames_now = stats.frames_sent.saturating_sub(rate_marks.frames);
                    let path = path_signal_connection
                        .as_ref()
                        .map(|connection| {
                            arcen_transport::observe_quinn_path_signal(
                                &mut path_state,
                                started.elapsed(),
                                connection,
                            )
                        })
                        .or(latest_path_signal);
                    let sample = arcen_media::rate_control::RateSample {
                        delivered_bytes: stats.bytes_sent.saturating_sub(rate_marks.bytes),
                        peak_pipeline_delivered_bytes: rate_marks.peak_monitor_delta(&monitor_bytes),
                        elapsed: RATE_TICK,
                        mean_frame_wait: total_queue
                            .saturating_sub(rate_marks.queued)
                            .checked_div(u32::try_from(frames_now).unwrap_or(u32::MAX))
                            .unwrap_or_default(),
                        frames: frames_now,
                        pipeline_count: multi_pipeline_count,
                        path,
                    };
                    rate_marks.update(stats.bytes_sent, stats.frames_sent, total_queue, &monitor_bytes);
                    if rate_control {
                        let hints = arcen_media::rate_control::RateHints {
                            video_backlog: video_released.map(|released| {
                                bulk_writes.unsent(
                                    pending_frame.is_some()
                                        || writer.capacity() < writer.max_capacity()
                                        || stats.frames_sent > released,
                                )
                            }),
                            ..arcen_media::rate_control::RateHints::default()
                        };
                        let change = rate_controller.observe_with(sample, hints);
                        let target_bps = rate_controller.target_bps();
                        encode_rate.store(target_bps, std::sync::atomic::Ordering::Relaxed);
                        if let Some(change) = change {
                            tracing::info!(
                                target: arcen_telemetry::names::target::MEDIA,
                                previous_bps = change.previous_bps,
                                target_bps = change.target_bps,
                                reason = change.reason.token(),
                                delivered_bps = sample.delivered_bytes * 8,
                                pipelines = multi_pipeline_count,
                                rtt_ms = sample.path.map(|path| path.rtt().as_millis()),
                                queue_delay_ms = rate_controller.last_queue_delay().map(|delay| delay.as_millis()),
                                path_queue_delay_ms = sample.path.map(|path| path.queue_delay().as_millis()),
                                idle_queue = rate_controller.last_idle_queue(),
                                loss_rate_permille = sample.path.map(loss_rate_permille),
                                mean_frame_wait_ms = sample.mean_frame_wait.as_secs_f64() * 1000.0,
                                "multi-monitor encoder rate follows the path"
                            );
                        }
                    }
                    continue;
                }
                _ = health_stats_tick.tick() => {
                    if let Some(session) = input.as_ref() {
                        stats.input = session.stats();
                    }
                    load_capture_counters(
                        &mut stats,
                        &capture_dropped,
                        &raw_superseded,
                        &capture_suppressed,
                        &capture_health,
                    );
                    finalize_timings(
                        &mut stats,
                        started.elapsed(),
                        Timings {
                            total_frame,
                            worst_frame,
                            total_queue,
                            total_send,
                            total_capture_wait,
                            total_encode,
                        },
                    );
                    let report = health_stats.report(
                        started.elapsed(),
                        &stats,
                        path_signal_connection.as_ref(),
                    );
                    stats.worst_health = health_stats.health.worst_committed();
                    if let Some(session) = input.as_ref() {
                        stats.input = session.stats();
                    }
                    emit_health_transition(&telemetry, &session_id, report.transition);
                    if let Ok(text) = serde_json::to_string(&report.message) {
                        enqueue(&priority, Message::Text(text)).await?;
                        stats.health_stats_sent += 1;
                    }
                    // Best effort and never waiting: the next tick says it
                    // again, and a service-only metric must not hold the
                    // session loop behind a full lane.
                    if let Some(text) = committed_health_message(health_stats.committed().state) {
                        let _ = priority.try_send(Message::Text(text));
                    }
                    // The session's screen lock, for the service's shares: the
                    // service cannot read this session's own window-server
                    // record. Best effort, said again every tick.
                    if let Some(text) = lock_watch.report() {
                        let _ = priority.try_send(Message::Text(text));
                    }
                    continue;
                }
                _ = health_tick.tick() => {
                    // A session that streams for an hour should leave an hour
                    // of evidence, not one summary at the end that a crash
                    // discards. The rate is measured over the window that
                    // actually elapsed, so a stall reads as a low number and a
                    // dead capture as zero, rather than as silence.
                    load_capture_counters(
                        &mut stats,
                        &capture_dropped,
                        &raw_superseded,
                        &capture_suppressed,
                        &capture_health,
                    );
                    if let Some(rates) = cadence.due_rates(
                        started.elapsed(),
                        stats.frames_sent,
                        frames_offered(&stats),
                    ) {
                        let fps_content =
                            snapshot_idle
                                .proven(&stats.source_reports)
                                .then_some(rates.offered_fps);
                        // Refreshed here rather than only at the end, so a pen
                        // that stops arriving mid-session is visible while the
                        // session is still up.
                        if let Some(session) = input.as_ref() {
                            stats.input = session.stats();
                        }
                        finalize_timings(
                            &mut stats,
                            started.elapsed(),
                            Timings {
                                total_frame,
                                worst_frame,
                                total_queue,
                                total_send,
                                total_capture_wait,
                                total_encode,
                            },
                        );
                        emit_health_snapshot(
                            &telemetry,
                            &session_id,
                            SnapshotFacts {
                                rates,
                                fps_content,
                                fps_target,
                                committed: health_stats.committed(),
                            },
                            &stats,
                        );
                    }
                    continue;
                }
                _ = clipboard_tick.tick() => {
                    clipboard_sender.poll_latest(clipboard.as_ref().map(|(worker, _)| worker));
                    if clipboard_sender.has_work() {
                        clipboard_sender.send_one(&writer).await?;
                    }
                    continue;
                }
                ready = frames_rx.recv(), if pending_frame.is_none() && !cancelled.is_cancelled() => {
                    match ready {
                        Some(next) => {
                            let served_update = stage_produced_frame(
                                &priority,
                                next.map_err(StreamError::Encode)?,
                                &mut pending_frame,
                            )
                            .await?;
                            if let Some(served_update) = served_update
                                && Some(served_update.served.clone()) != current_served_pipeline
                            {
                                current_served_pipeline = Some(served_update.served.clone());
                                let policy = arcen_media::video::operational_rate_control_policy(
                                    current_served_pipeline.as_ref(),
                                    width,
                                    height,
                                    fps,
                                    chroma,
                                    depth,
                                    motion_priority,
                                );
                                let start_bps = policy.start_bps;
                                rate_controller =
                                    arcen_media::rate_control::RateController::new(policy);
                                encode_rate.store(
                                    start_bps,
                                    std::sync::atomic::Ordering::Relaxed,
                                );
                            }
                            continue;
                        }
                        None => break,
                    }
                }
                _ = cursor_tick.tick(), if cursor.is_some() => {
                    // After frames: a pointer shape is worth a few
                    // milliseconds of delay and a picture is not.
                    match cursor.as_ref().and_then(
                        crate::cursor_probe::CursorWatcher::take_changed,
                    ) {
                        Some(crate::cursor_probe::CursorMessage::Shape(message)) => {
                            if let Ok(text) = serde_json::to_string(&message) {
                                enqueue(&priority, Message::Text(text)).await?;
                                cursor_shapes_sent += 1;
                            }
                        }
                        // On the input/cursor lane, like `CursorPosition`.
                        Some(crate::cursor_probe::CursorMessage::Record(record)) => {
                            enqueue(&priority, Message::Binary(record)).await?;
                            cursor_images_sent += 1;
                        }
                        None => {}
                    }
                    continue;
                }
                _ = clipboard_send_tick.tick(), if clipboard_sender.has_work() => {
                    clipboard_sender.send_one(&writer).await?;
                    continue;
                }
            }
        }

        // Reported together, because separately they mislead. Images seen
        // counts what the desktop actually did; the rest counts what was
        // sent. Images climbing while nothing is sent means the polling works
        // and what follows it does not — which is a different bug from the
        // cursor never changing at all, and the two look identical otherwise.
        if let Some(cursor) = cursor.as_ref() {
            tracing::info!(
                target: arcen_telemetry::names::target::HID,
                cursor_images_seen = cursor.images_seen(),
                cursor_images_sent,
                cursor_images_refused = cursor.images_refused(),
                cursor_shapes_sent,
                "cursor shape reporting"
            );
        }
        Ok::<(), StreamError>(())
        };
        tokio::pin!(streaming);
        tokio::select! {
            biased;
            result = &mut pump => result,
            result = &mut streaming => result,
        }
    }
    .await;
    let cleanup = shutdown_producer(&cancelled, &mut frames_rx, producer).await;
    let outcome = match (outcome, cleanup) {
        (Ok(()), cleanup) => cleanup,
        (Err(error), _) => Err(error),
    };

    load_capture_counters(
        &mut stats,
        &capture_dropped,
        &raw_superseded,
        &capture_suppressed,
        &capture_health,
    );

    // On every ending, not only the clean one.
    collect_peripheral_stats(
        &mut stats,
        clipboard.as_ref().map(|(worker, _)| worker),
        input.as_mut(),
    );

    finish(
        stats,
        outcome,
        &telemetry,
        started.elapsed(),
        Timings {
            total_frame,
            worst_frame,
            total_queue,
            total_send,
            total_capture_wait,
            total_encode,
        },
    )
}

/// The running timing totals one frame contributes to.
struct Accumulators<'a> {
    total_send: &'a mut Duration,
    /// How long finished frames waited for the writer to take them.
    total_queue: &'a mut Duration,
    total_capture_wait: &'a mut Duration,
    total_encode: &'a mut Duration,
    total_frame: &'a mut Duration,
    worst_frame: &'a mut Duration,
}

/// Writes one encoded frame to the client and accounts for it.
///
/// The counters move only after the write succeeds, so a frame that never
/// reached the client is never counted as sent.
fn send_frame(
    permit: tokio::sync::mpsc::Permit<'_, Message>,
    frame: Produced,
    stats: &mut StreamStats,
    sent_frames: &arcen_telemetry::SentFrames,
    totals: Accumulators<'_>,
) {
    // `max`, because a multi-display session's threads queue concurrently:
    // a display's totals may be a frame older than the one queued before it.
    stats.frames_captured = stats.frames_captured.max(frame.captured);
    stats.frames_encoded = stats.frames_encoded.max(frame.encoded);
    if frame.keyframe {
        stats.keyframes += 1;
    }
    let send_started = Instant::now();
    *totals.total_queue += send_started.saturating_duration_since(frame.queued_at);
    let sent_bytes = frame.payload.len() as u64;
    permit.send(Message::Binary(frame.payload));
    *totals.total_send += send_started.elapsed();
    *totals.total_capture_wait += frame.capture_wait;
    *totals.total_encode += frame.encode_took;
    *totals.total_frame += frame.took;
    *totals.worst_frame = (*totals.worst_frame).max(frame.took);
    stats.frames_sent += 1;
    sent_frames.add_one();
    stats.bytes_sent += sent_bytes;
}

fn account_monitor_bytes(
    monitor_bytes: &mut std::collections::BTreeMap<arcen_media::SessionMonitorId, u64>,
    monitor_id: Option<arcen_media::SessionMonitorId>,
    bytes: u64,
) {
    if let Some(monitor_id) = monitor_id {
        let entry = monitor_bytes.entry(monitor_id).or_default();
        *entry = entry.saturating_add(bytes);
    }
}

/// Counts one frame sent for its display ([`StreamStats::sent_per_display`]).
fn account_display_frame(
    sent_per_display: &mut [u64],
    displays: &[(arcen_media::SessionMonitorId, u32)],
    monitor_id: Option<arcen_media::SessionMonitorId>,
) {
    let display = monitor_id.and_then(|id| displays.iter().position(|(monitor, _)| *monitor == id));
    if let Some(sent) = display.and_then(|display| sent_per_display.get_mut(display)) {
        *sent = sent.saturating_add(1);
    }
}

fn loss_rate_permille(path: arcen_media::rate_control::PathSignal) -> u64 {
    let permille = (path.loss_rate() * 1000.0).round().clamp(0.0, 1000.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        permille as u64
    }
}

#[derive(Default)]
struct MultiRateMarks {
    bytes: u64,
    frames: u64,
    queued: Duration,
    monitor_bytes: std::collections::BTreeMap<arcen_media::SessionMonitorId, u64>,
}

impl MultiRateMarks {
    fn peak_monitor_delta(
        &self,
        now: &std::collections::BTreeMap<arcen_media::SessionMonitorId, u64>,
    ) -> u64 {
        now.iter()
            .map(|(monitor_id, bytes)| {
                bytes.saturating_sub(self.monitor_bytes.get(monitor_id).copied().unwrap_or(0))
            })
            .max()
            .unwrap_or(0)
    }

    fn update(
        &mut self,
        bytes: u64,
        frames: u64,
        queued: Duration,
        monitor_bytes: &std::collections::BTreeMap<arcen_media::SessionMonitorId, u64>,
    ) {
        self.bytes = bytes;
        self.frames = frames;
        self.queued = queued;
        self.monitor_bytes = monitor_bytes.clone();
    }
}

/// Finalises the timings, emits the summary, and reports what the session did.
///
/// Runs on every ending, not just the clean one. The summary used to be
/// skipped whenever the stream returned early, so the sessions that ended
/// badly were the only ones that left no latency evidence behind.
fn finish(
    mut stats: StreamStats,
    outcome: Result<(), StreamError>,
    telemetry: &crate::observability::HostTelemetry,
    elapsed: Duration,
    timings: Timings,
) -> Result<StreamStats, Box<StreamEnded>> {
    finalize_timings(&mut stats, elapsed, timings);
    emit_stream_summary(telemetry, &stats);
    match outcome {
        Ok(()) => Ok(stats),
        Err(error) => Err(Box::new(StreamEnded { stats, error })),
    }
}

/// Reports the per-stage timings for a finished session.
///
/// These ride the diagnostic channel because the canonical `SESSION_END`
/// schema declares no field for them, and that schema is shared and
/// append-only. `SESSION_END` still carries `frames_sent`, which is what says
/// whether a picture arrived at all; this says where the time went.
fn emit_stream_summary(telemetry: &crate::observability::HostTelemetry, stats: &StreamStats) {
    if !telemetry.is_enabled() {
        return;
    }
    tracing::info!(
        target: arcen_telemetry::names::target::MEDIA,
        frames_captured = stats.frames_captured,
        frames_encoded = stats.frames_encoded,
        frames_sent = stats.frames_sent,
        frames_suppressed = stats.frames_suppressed,
        bytes_sent = stats.bytes_sent,
        audio_packets_sent = stats.audio_packets_sent,
        health_stats_sent = stats.health_stats_sent,
        audio_packets_dropped = stats.audio_packets_dropped,
        sent_fps = stats.sent_fps,
        mean_capture_wait_ms = stats.mean_capture_wait_ms,
        mean_frame_ms = stats.mean_frame_ms,
        mean_encode_ms = stats.mean_encode_ms,
        mean_send_ms = stats.mean_send_ms,
        mean_queue_ms = stats.mean_queue_ms,
        mean_frame_ms = stats.mean_frame_ms,
        max_frame_ms = stats.max_frame_ms,
        "stream summary",
    );
    tracing::info!(
        target: arcen_telemetry::names::target::HID,
        input_applied = stats.input.applied,
        input_out_of_order = stats.input.out_of_order,
        input_malformed = stats.input.malformed,
        input_unmapped_keys = stats.input.unmapped_keys,
        input_scroll_events = stats.input.scroll_events,
        input_text_chars = stats.input.text_chars,
        input_text_refused = stats.input.text_refused,
        pen_samples = stats.input.pen_samples,
        pen_proximity_edges = stats.input.pen_proximity_edges,
        pen_rejected = stats.input.pen_rejected,
        "input summary",
    );
}

/// One finished frame, ready for the wire.
struct Produced {
    /// When encoding finished and the frame joined the queue to the writer.
    ///
    /// Carried so the time a frame spends waiting for the writer can be told
    /// apart from the time it spends in flight. The Deck reports the age of a
    /// frame when it presents it; without this, a host cannot say whether that
    /// age was accumulated on its own side or beyond it.
    queued_at: Instant,
    payload: Vec<u8>,
    keyframe: bool,
    captured: u64,
    encoded: u64,
    took: Duration,
    capture_wait: Duration,
    encode_took: Duration,
    monitor_id: Option<arcen_media::SessionMonitorId>,
    served_pipeline: Option<arcen_protocol::messages::ServedPipelineMsg>,
    /// Exact still image: the video-lane records (barrier, fence) that must
    /// reach the Deck immediately before this access unit (ADR 0016 R2).
    refine_before: Vec<Vec<u8>>,
}

struct EncodeCounters<'a> {
    captured: &'a mut u64,
    encoded: &'a mut u64,
    encoded_keyframe_request: &'a mut u64,
    /// Exact still image, when this session refines: every encoded surface
    /// is compared while it is encoded, and its fence precedes it.
    refine: Option<&'a mut crate::refine::MacRefine>,
    /// The encoder's current target, which refinement never exceeds.
    rate_bps: u64,
}

fn encode_single_frame(
    encoder: &mut Encoder,
    frame: &CapturedFrame,
    capture_wait: Duration,
    counters: &mut EncodeCounters<'_>,
    codec: EncoderCodec,
    pixel_format: WireShape,
    keyframe_requests: &std::sync::atomic::AtomicU64,
) -> Result<Option<Produced>, StreamError> {
    let frame_started = Instant::now();
    let encode_started = Instant::now();
    let requested_keyframe = keyframe_requests.load(std::sync::atomic::Ordering::Relaxed);
    let force_keyframe = requested_keyframe != *counters.encoded_keyframe_request;
    if let Some(refine) = counters.refine.as_deref_mut() {
        // A keyframe the Deck asked for is a recovery: nothing refined
        // before it inherits validity (ADR 0016 R3).
        refine
            .observe(frame, force_keyframe, counters.rate_bps)
            .map_err(StreamError::Encode)?;
    }
    let Some(unit) = encoder
        .encode_with_keyframe_request(frame, force_keyframe)
        .map_err(|error| StreamError::Encode(error.to_string()))?
    else {
        if let Some(refine) = counters.refine.as_deref_mut() {
            refine.skip_fence();
        }
        return Ok(None);
    };
    let refine_before = match counters.refine.as_deref_mut() {
        Some(refine) => refine.fence_records().map_err(StreamError::Encode)?,
        None => Vec::new(),
    };
    if force_keyframe {
        *counters.encoded_keyframe_request = requested_keyframe;
    }
    let encode_took = encode_started.elapsed();
    *counters.encoded += 1;

    let timestamp_ms = arcen_protocol::wire::now_wire_timestamp_ms();
    let mut payload = header_for(&unit, codec, pixel_format, timestamp_ms);
    payload.extend_from_slice(&unit.bytes);

    Ok(Some(Produced {
        queued_at: Instant::now(),
        payload,
        keyframe: unit.keyframe,
        captured: *counters.captured,
        encoded: *counters.encoded,
        took: frame_started.elapsed(),
        capture_wait,
        encode_took,
        monitor_id: None,
        served_pipeline: None,
        refine_before,
    }))
}

/// Captures and encodes until the budget is met, the session is cancelled, or
/// the consumer hangs up.
///
/// An idle desktop does not end this loop: `ScreenCaptureKit` delivers frames
/// when the screen changes, so a still screen is a normal state rather than a
/// reason to disconnect.
#[allow(clippy::too_many_lines)]
/// One captured surface with the time the capture thread waited for it.
struct StagedFrame {
    frame: CapturedFrame,
    capture_wait: Duration,
}

// SAFETY: a staged frame owns an `IOSurface` and the `CMSampleBuffer` holding
// its pool lease. Both are CoreFoundation-style objects whose retain and
// release are atomic and whose contents carry no thread affinity; Apple's own
// capture pipelines hand sample buffers from a capture queue to an encoding
// thread, which is exactly this transfer. `objc2` withholds `Send` from every
// CF type by default because Objective-C objects in general may be
// thread-affine, not because `CMSampleBuffer` is.
//
// Arcen already depends on this being true: `ScreenCaptureKit` builds each
// `CapturedFrame` on its dispatch queue and a different thread receives it. The
// `block2` closure that does so is not required to be `Send`, so that transfer
// has always been unchecked rather than proven — this states the property
// where it can be read instead of leaving it implied.
//
// Only `Send` is asserted. A frame moves between threads one owner at a time;
// `Sync` would permit two threads to hold the same surface at once, which
// nothing here needs and the pool accounting could not survive.
#[allow(unsafe_code)]
unsafe impl Send for StagedFrame {}

/// The one-slot handoff between the capture thread and the encode thread.
///
/// Latest-wins on purpose. A live desktop has no use for a frame that has been
/// superseded, and queueing them costs twice: the person sees older pixels, and
/// every queued frame keeps one `ScreenCaptureKit` pool surface checked out.
/// That second cost is not theoretical — a probe that held sixty surfaces from
/// the eight-surface pool stopped receiving frames altogether, and
/// `dropped_frames` stayed at zero throughout, because starving the pool stops
/// delivery upstream of the counter that exists to notice loss.
struct LatestFrame {
    slot: Mutex<Option<StagedFrame>>,
    ready: Condvar,
    closed: std::sync::atomic::AtomicBool,
    superseded: std::sync::atomic::AtomicU64,
}

impl LatestFrame {
    fn new() -> Self {
        Self {
            slot: Mutex::new(None),
            ready: Condvar::new(),
            closed: std::sync::atomic::AtomicBool::new(false),
            superseded: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Publishes a frame, replacing any the encoder has not taken yet.
    ///
    /// Returns false once the consumer is gone, which is how the capture thread
    /// learns to stop.
    fn publish(&self, mut staged: StagedFrame) -> bool {
        if self.closed.load(std::sync::atomic::Ordering::Relaxed) {
            return false;
        }
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(old) = slot.take() {
            staged.frame.damage.merge_superseded(old.frame.damage);
            self.superseded
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        *slot = Some(staged);
        drop(slot);
        self.ready.notify_one();
        true
    }

    /// Takes the newest frame, waiting up to `timeout` for one to appear.
    ///
    /// `None` means the wait expired with nothing published, which is an idle
    /// desktop rather than a fault.
    fn take(&self, timeout: Duration) -> Option<StagedFrame> {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(staged) = slot.take() {
            return Some(staged);
        }
        let (mut slot, _) = self
            .ready
            .wait_timeout(slot, timeout)
            .unwrap_or_else(PoisonError::into_inner);
        slot.take()
    }

    /// Releases the held surface and wakes both sides so they can finish.
    fn close(&self) {
        self.closed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        // Dropped here rather than at scope exit so the pool gets its surface
        // back before the capture session is torn down.
        slot.take();
        drop(slot);
        self.ready.notify_all();
    }

    fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn superseded(&self) -> u64 {
        self.superseded.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Runs capture and encode as two overlapping stages.
///
/// They used to be one loop: wait for a frame, encode it, block until the
/// writer took it, then go back and wait for the next one. Every stage paid for
/// the one before it, so the session ran at the rate of their sum rather than
/// of the slowest. The recorded means from a real session say what that cost —
/// 24.10 ms waiting, 15.39 ms encoding, 25.84 ms sending, which predicts
/// 1000/65.33 = 15.31 fps against 15.34 fps actually measured. Stages that add
/// up like that are not merely slow, they are serialised, and no amount of
/// making any one of them faster changes the shape.
///
/// Split, the session runs at the slowest stage instead of the sum. The same
/// measured costs then predict roughly 30 fps rather than 15, and the capture
/// thread returns to `ScreenCaptureKit` immediately instead of holding a pool
/// surface for the length of an encode and a network write.
fn produce(
    capture: CaptureConfig,
    codec: EncoderCodec,
    motion_priority: arcen_media::video::MotionPriority,
    requested_pipeline: Option<arcen_media::video::PipelineId>,
    served_pipeline: Option<arcen_protocol::messages::ServedStreamPipeline>,
    frame_budget: Option<u64>,
    frames: &tokio::sync::mpsc::Sender<Result<Produced, String>>,
    signals: ProducerSignals<'_>,
    refine: Option<crate::refine::MacRefine>,
) -> Result<(), StreamError> {
    let ProducerSignals {
        cancelled,
        dropped,
        keyframe_requests,
        suppressed,
        superseded,
        health,
        rate,
        detail_fps,
    } = signals;
    let session = CaptureSession::start(capture).map_err(StreamError::Capture)?;
    health.register_sources(vec![session.source_reports()]);

    let latest = LatestFrame::new();
    let outcome = std::thread::scope(|scope| {
        let encode_side = scope.spawn(|| {
            let result = encode_loop(
                &latest,
                EncodeLoopContext {
                    capture,
                    codec,
                    motion_priority,
                    requested_pipeline,
                    served_pipeline,
                    frame_budget,
                    frames,
                    cancelled,
                    keyframe_requests,
                    suppressed,
                    health,
                    rate,
                    detail_fps,
                    refine,
                },
            );
            // Whatever ended the encode side, the capture side must stop
            // waiting for a reader that is no longer there.
            latest.close();
            result
        });
        let capture_result = capture_loop(
            &session,
            &latest,
            cancelled,
            CaptureLoopCounters {
                dropped,
                superseded,
                health,
            },
        );
        latest.close();
        let encode_result = encode_side
            .join()
            .unwrap_or_else(|_| Err(StreamError::Encode("encode thread panicked".to_owned())));
        capture_result.and(encode_result)
    });

    session.stop();
    // The source's own rate, reported every session rather than only when it
    // looks wrong. `mean_capture_wait_ms` says how long the consumer waited;
    // this says how often the source offered. When the two agree, the
    // ceiling is ScreenCaptureKit's and no amount of consumer tuning moves it.
    let cadence = session.source_cadence();
    tracing::info!(
        target: arcen_telemetry::names::target::MEDIA,
        source_callbacks = cadence.callbacks,
        mean_source_interval_ms = cadence.mean_interval_ms,
        max_source_interval_ms = cadence.max_interval_ms,
        superseded = latest.superseded(),
        "capture source cadence",
    );
    if latest.superseded() > 0 {
        tracing::debug!(
            target: "arcen::media",
            superseded = latest.superseded(),
            "captured frames replaced by a newer one before the encoder took them"
        );
    }
    outcome
}

/// Reports which encoder `VideoToolbox` actually gave this session.
///
/// Read rather than assumed. Hardware encoding has been allowed by default
/// since macOS 10.15, so neither asking for it nor staying silent proves
/// anything about what was selected; only the read-back does. A host that
/// cannot tell a hardware session from a software one will describe both the
/// same way, and the first thing anyone asks about a slow stream is which one
/// it was.
fn report_encoder_backend(encoder: &Encoder) {
    match encoder.uses_hardware_acceleration() {
        Some(true) => tracing::info!(
            target: "arcen::media",
            encoder_backend = "hardware",
            "VideoToolbox selected a hardware encoder"
        ),
        Some(false) => tracing::warn!(
            target: "arcen::media",
            encoder_backend = "software",
            "VideoToolbox selected a software encoder; expect lower capacity"
        ),
        None => tracing::warn!(
            target: "arcen::media",
            encoder_backend = "unknown",
            "VideoToolbox did not report which encoder it selected"
        ),
    }
}

/// Pulls frames from `ScreenCaptureKit` and hands the newest to the encoder.
///
/// Deliberately does nothing else. Every millisecond spent here is a
/// millisecond a pool surface stays checked out, and a starved pool stops
/// delivery rather than reporting it.
///
/// # Errors
///
/// Returns [`StreamError::Capture`] when the capture session fails, as opposed
/// to merely producing no frame because the desktop is idle.
/// How many published frames between capture-cadence reports.
///
/// About ten seconds at the rates this host currently achieves: often enough
/// to see a session change behaviour, rare enough not to crowd the log.
const CADENCE_REPORT_FRAMES: u64 = 150;

/// What the capture side publishes for the session.
#[derive(Clone, Copy)]
struct CaptureLoopCounters<'a> {
    dropped: &'a std::sync::atomic::AtomicU64,
    superseded: &'a std::sync::atomic::AtomicU64,
    health: &'a CaptureHealthCounters,
}

fn capture_loop(
    session: &CaptureSession,
    latest: &LatestFrame,
    cancelled: &std::sync::atomic::AtomicBool,
    counters: CaptureLoopCounters<'_>,
) -> Result<(), StreamError> {
    let CaptureLoopCounters {
        dropped,
        superseded,
        health,
    } = counters;
    let frame_timeout = capture_frame_timeout();
    let first_frame_limit = first_frame_timeout();
    let first_frame_started = Instant::now();
    let mut seen_frame = false;
    let mut idle_waits = 0_u64;
    let mut published = 0_u64;

    loop {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) || latest.is_closed() {
            break;
        }
        let wait_started = Instant::now();
        match session.next_frame(frame_timeout) {
            Ok(frame) => {
                seen_frame = true;
                // Republished each turn rather than only at the end, so a host
                // that is shedding right now says so in its next health
                // snapshot instead of in a summary nobody sees until it is over.
                dropped.store(
                    session.dropped_frames(),
                    std::sync::atomic::Ordering::Relaxed,
                );
                published += 1;
                // Reported while the session runs rather than at teardown,
                // because teardown is exactly when this is least reliable: the
                // producer is joined with a timeout and abandoned if it misses
                // it, so an end-of-run summary is the one record a wedged
                // capture will never write.
                if published.is_multiple_of(CADENCE_REPORT_FRAMES) {
                    let cadence = session.source_cadence();
                    tracing::info!(
                        target: arcen_telemetry::names::target::MEDIA,
                        source_callbacks = cadence.callbacks,
                        mean_source_interval_ms = cadence.mean_interval_ms,
                        max_source_interval_ms = cadence.max_interval_ms,
                        mean_callback_work_ms = cadence.mean_work_ms,
                        max_callback_work_ms = cadence.max_work_ms,
                        mean_arrival_age_ms = cadence.mean_arrival_age_ms,
                        max_arrival_age_ms = cadence.max_arrival_age_ms,
                        superseded = latest.superseded(),
                        "capture source cadence",
                    );
                }
                if !latest.publish(StagedFrame {
                    frame,
                    capture_wait: wait_started.elapsed(),
                }) {
                    break;
                }
                superseded.store(latest.superseded(), std::sync::atomic::Ordering::Relaxed);
            }
            Err(error) => match classify_capture_wait(
                error,
                seen_frame,
                first_frame_started.elapsed(),
                first_frame_limit,
            )? {
                CaptureWait::FirstFrameStillPending | CaptureWait::IdleAfterFirstFrame => {
                    idle_waits += 1;
                }
            },
        }
    }

    if idle_waits > 0 {
        tracing::debug!(
            target: "arcen::media",
            idle_waits,
            "capture waits that produced no frame, which is an idle desktop rather than a fault"
        );
    }
    Ok(())
}

/// What the encode stage needs that is not the encoder or the frame source.
struct EncodeLoopContext<'a> {
    capture: CaptureConfig,
    codec: EncoderCodec,
    motion_priority: arcen_media::video::MotionPriority,
    requested_pipeline: Option<arcen_media::video::PipelineId>,
    served_pipeline: Option<arcen_protocol::messages::ServedStreamPipeline>,
    frame_budget: Option<u64>,
    frames: &'a tokio::sync::mpsc::Sender<Result<Produced, String>>,
    cancelled: &'a std::sync::atomic::AtomicBool,
    keyframe_requests: &'a std::sync::atomic::AtomicU64,
    suppressed: &'a std::sync::atomic::AtomicU64,
    health: &'a CaptureHealthCounters,
    rate: &'a std::sync::atomic::AtomicU64,
    detail_fps: &'a std::sync::atomic::AtomicU32,
    /// Exact still image, when this session refines.
    refine: Option<crate::refine::MacRefine>,
}

/// Whether the encode stage has nothing left to do.
///
/// A budget reached, a cancelled session and a client that has gone all end the
/// same way, and naming them together keeps the loop about frames.
fn stream_is_finished(
    frame_budget: Option<u64>,
    sent: u64,
    cancelled: &std::sync::atomic::AtomicBool,
    frames: &tokio::sync::mpsc::Sender<Result<Produced, String>>,
) -> bool {
    frame_budget.is_some_and(|budget| sent >= budget)
        || cancelled.load(std::sync::atomic::Ordering::Relaxed)
        || frames.is_closed()
}

fn video_config_for_capture(
    codec: EncoderCodec,
    capture: CaptureConfig,
) -> arcen_media::VideoConfiguration {
    arcen_media::VideoConfiguration {
        codec: match codec {
            EncoderCodec::H264 => arcen_media::VideoCodec::H264,
            EncoderCodec::Hevc => arcen_media::VideoCodec::H265,
        },
        chroma: capture.pixel_format.chroma(),
        bit_depth: capture.pixel_format.bit_depth(),
        range: if matches!(
            capture.pixel_format,
            CapturePixelFormat::FourFourFourTenBitFullRange
        ) {
            arcen_media::ColorRange::Full
        } else {
            arcen_media::ColorRange::Limited
        },
        matrix: if matches!(capture.dynamic_range, CaptureDynamicRange::Sdr) {
            arcen_media::ColorMatrix::Bt709
        } else {
            arcen_media::ColorMatrix::Bt2020Ncl
        },
        primaries: if matches!(capture.dynamic_range, CaptureDynamicRange::Sdr) {
            arcen_media::ColorPrimaries::Bt709
        } else {
            arcen_media::ColorPrimaries::Bt2020
        },
        transfer: if matches!(capture.dynamic_range, CaptureDynamicRange::Sdr) {
            arcen_media::TransferCharacteristics::Bt709
        } else {
            arcen_media::TransferCharacteristics::Pq
        },
    }
}

fn served_pipeline_msg(
    requested: Option<arcen_media::video::PipelineId>,
    codec: EncoderCodec,
    capture: CaptureConfig,
    motion_priority: arcen_media::video::MotionPriority,
    encoder: &Encoder,
) -> arcen_protocol::messages::ServedPipelineMsg {
    let backend = crate::encode::accelerator_class_from_encoder(encoder);
    served_pipeline_msg_for_backend(requested, codec, capture, motion_priority, backend)
}

fn served_pipeline_msg_for_backend(
    requested: Option<arcen_media::video::PipelineId>,
    codec: EncoderCodec,
    capture: CaptureConfig,
    motion_priority: arcen_media::video::MotionPriority,
    backend: Option<arcen_media::video::AcceleratorClass>,
) -> arcen_protocol::messages::ServedPipelineMsg {
    let served = arcen_media::video::served_pipeline(
        requested,
        video_config_for_capture(codec, capture),
        capture.fps,
        motion_priority,
        arcen_media::video::ServedPipelineContext {
            backend,
            exact_or_admin_override: requested.is_none(),
        },
    );
    arcen_protocol::messages::ServedPipelineMsg::new(
        served,
        backend.map_or("unknown", arcen_media::video::AcceleratorClass::token),
        backend
            .is_none()
            .then_some("VideoToolbox did not report encoder acceleration".to_string()),
    )
}

fn operational_start_bps_for_capture(
    served: &arcen_protocol::messages::ServedStreamPipeline,
    capture: CaptureConfig,
) -> u64 {
    let (start, _) = arcen_media::video::operational_bitrate_bounds(
        Some(served),
        u32::try_from(capture.width).unwrap_or(u32::MAX),
        u32::try_from(capture.height).unwrap_or(u32::MAX),
        capture.fps,
        capture.pixel_format.chroma(),
        capture.pixel_format.bit_depth(),
    );
    u64::from(start)
}

fn operational_encoder_bitrate_bounds_for_capture(
    served: Option<&arcen_protocol::messages::ServedStreamPipeline>,
    capture: CaptureConfig,
) -> (u64, u64) {
    let (start, max) = arcen_media::video::operational_encoder_bitrate_bounds(
        served,
        u32::try_from(capture.width).unwrap_or(u32::MAX),
        u32::try_from(capture.height).unwrap_or(u32::MAX),
        capture.fps,
        capture.pixel_format.chroma(),
        capture.pixel_format.bit_depth(),
    );
    (u64::from(start), u64::from(max))
}

fn operational_live_bitrate_bounds_for_capture(
    served: Option<&arcen_protocol::messages::ServedStreamPipeline>,
    capture: CaptureConfig,
) -> (u64, u64) {
    let (start, max) = arcen_media::video::operational_bitrate_bounds(
        served,
        u32::try_from(capture.width).unwrap_or(u32::MAX),
        u32::try_from(capture.height).unwrap_or(u32::MAX),
        capture.fps,
        capture.pixel_format.chroma(),
        capture.pixel_format.bit_depth(),
    );
    (u64::from(start), u64::from(max))
}

fn reconfigure_encoder_for_served_pipeline(
    encoder: &mut Encoder,
    served: &arcen_protocol::messages::ServedStreamPipeline,
    capture: CaptureConfig,
    applied_rate: &mut u64,
) -> Result<u64, StreamError> {
    let start_bps = operational_start_bps_for_capture(served, capture);
    encoder
        .set_average_bitrate(start_bps)
        .map_err(|error| StreamError::Encode(error.to_string()))?;
    *applied_rate = start_bps;
    Ok(start_bps)
}

/// Serves a full-frame request from the last picture, if one is owed.
///
/// A Deck that cannot decode what it is being sent asks for a full frame, and a
/// still desktop is exactly when nothing else will produce one. Returns `None`
/// when nothing is owed or there is no picture to serve it from, both of which
/// are ordinary.
///
/// # Errors
///
/// Returns [`StreamError::Encode`] when the encoder rejects the frame.
fn encode_pending_recovery_point(
    encoder: &mut Encoder,
    last_frame: Option<&CapturedFrame>,
    counters: &mut EncodeCounters<'_>,
    codec: EncoderCodec,
    pixel_format: WireShape,
    keyframe_requests: &std::sync::atomic::AtomicU64,
) -> Result<Option<Produced>, StreamError> {
    let requested = keyframe_requests.load(std::sync::atomic::Ordering::Relaxed);
    if requested == *counters.encoded_keyframe_request {
        return Ok(None);
    }
    let Some(frame) = last_frame else {
        return Ok(None);
    };
    encode_single_frame(
        encoder,
        frame,
        Duration::ZERO,
        counters,
        codec,
        pixel_format,
        keyframe_requests,
    )
}

/// How each frame's damage was classified, counted over a session.
///
/// `frames_suppressed` stayed at zero on a desktop nobody was touching, and
/// zero is consistent with two opposite causes: the compositor naming changed
/// regions on every frame, or this host never learning what changed and
/// conservatively treating every frame as fully damaged. They need opposite
/// fixes, so they are counted apart.
#[derive(Debug, Default, Clone, Copy)]
struct DamageCensus {
    /// No usable damage metadata; the whole frame is assumed changed.
    unknown: u64,
    /// The compositor positively said nothing changed.
    still: u64,
    /// The compositor named changed regions.
    named: u64,
    /// Rectangles named, summed, so an average area is available.
    rects: u64,
    /// Damaged pixels named, summed over frames.
    damaged_pixels: u64,
    /// Frame pixels, summed over the same frames, so the two divide.
    frame_pixels: u64,
}

impl DamageCensus {
    /// Classifies one frame's reported damage.
    ///
    /// Deliberately separate from `observe_damage`, which owns the policy.
    /// This only counts, so the policy keeps one caller and one meaning.
    fn observe(&mut self, reported: &crate::capture::FrameDamage, frame_pixels: u64) {
        self.frame_pixels += frame_pixels;
        match reported {
            crate::capture::FrameDamage::Unknown => self.unknown += 1,
            crate::capture::FrameDamage::Rects(rects) if rects.is_empty() => self.still += 1,
            crate::capture::FrameDamage::Rects(rects) => {
                self.named += 1;
                self.rects += rects.len() as u64;
                self.damaged_pixels += rects
                    .iter()
                    .map(|rect| u64::from(rect.width) * u64::from(rect.height))
                    .sum::<u64>();
            }
        }
    }
}

/// Folds one frame's reported damage into the accumulated damage and cadence.
///
/// Separated from the loop so the policy can be tested without a screen. The
/// three cases are genuinely different and collapsing any two of them is a
/// bug someone will have to find from a bandwidth graph:
///
/// - being told nothing is not being told nothing changed, so an unknown marks
///   the whole frame and counts as activity;
/// - an empty rectangle list is the compositor positively saying the desktop is
///   still, which owes a keepalive but not a picture;
/// - anything else is activity covering the blocks it names.
fn observe_damage(
    reported: &crate::capture::FrameDamage,
    damage: &mut arcen_keel::ExternalDamage,
    cadence: &mut arcen_keel::IdleCadence,
    width: usize,
    height: usize,
) {
    match reported {
        crate::capture::FrameDamage::Unknown => {
            damage.mark_rect(arcen_keel::PixelRect {
                x: 0,
                y: 0,
                width,
                height,
            });
            cadence.note_frame();
        }
        crate::capture::FrameDamage::Rects(rects) if rects.is_empty() => {
            cadence.note_unchanged_frame();
        }
        crate::capture::FrameDamage::Rects(rects) => {
            for rect in rects {
                damage.mark_rect(arcen_keel::PixelRect {
                    x: rect.x as usize,
                    y: rect.y as usize,
                    width: rect.width as usize,
                    height: rect.height as usize,
                });
            }
            cadence.note_frame();
        }
    }
}

/// Logs a frame-rate governor step: a rate below the session's is never
/// silent.
fn log_governor_step(step: arcen_media::video::GovernorStep, session_fps: u32) {
    arcen_observability::log_governed_frame_rate(
        step.fps,
        step.previous_fps,
        session_fps,
        step.reason.token(),
        step.reason.counts(),
        step.reason.busy_ms(),
    );
}

/// Publishes the shared controller's Detail frame rate to the encode loop and
/// logs every change with its reason, so a rate below the contract is never
/// silent. Only Detail streams shed frames; other priorities publish nothing.
fn publish_detail_framerate(
    controller: &arcen_media::rate_control::RateController,
    priority: arcen_media::video::MotionPriority,
    contract_fps: u32,
    published: &std::sync::atomic::AtomicU32,
    last: &mut Option<arcen_media::rate_control::DetailFramerate>,
) {
    if priority != arcen_media::video::MotionPriority::Detail {
        return;
    }
    let detail = controller.detail_framerate(contract_fps);
    if *last == Some(detail) {
        return;
    }
    published.store(detail.fps, std::sync::atomic::Ordering::Relaxed);
    tracing::info!(
        target: arcen_telemetry::names::target::MEDIA,
        fps = detail.fps,
        contract_fps,
        fps_reason = detail.reason.token(),
        target_bps = controller.target_bps(),
        bitrate_bound = controller.bitrate_bound(),
        "encoder frame rate follows bitrate"
    );
    *last = Some(detail);
}

/// How soon after the last frame a Detail stream sent the next arrival may
/// be sent, for the frame rate the session published.
///
/// Captured frames arrive on the capture cadence, so a Detail stream can only
/// send every k-th of them: k = ceil(capture / detail), the smallest step
/// that never outruns the published rate. A cap of 24 on a 30 fps capture
/// therefore sends 15 fps, a cap of 12 sends 10 fps, and the full rate sends
/// every frame. The threshold sits half a capture frame below k frames, so an
/// arrival a few milliseconds early is still sent on cadence. Rounding the
/// ratio to the nearest whole frame instead let any cap above two-thirds of
/// the capture rate send the full rate.
fn detail_skip_threshold(capture_fps: u32, detail_fps: u32) -> Duration {
    let capture_fps = capture_fps.max(1);
    let detail_fps = detail_fps.clamp(1, capture_fps);
    let step = capture_fps.div_ceil(detail_fps);
    Duration::from_secs_f64((f64::from(step) - 0.5) / f64::from(capture_fps))
}

/// Whether a Detail stream skips a frame that arrived `since_previous` after
/// the last frame it sent.
fn detail_interval_skips(since_previous: Duration, skip_threshold: Duration) -> bool {
    since_previous < skip_threshold
}

/// Encodes the newest captured frame and hands it to the writer.
///
/// Blocking here is now safe in a way it was not before: this thread blocking
/// on an encode or on a full writer queue no longer stops capture, so the pool
/// keeps turning over and the frame this eventually encodes is a recent one.
///
/// The encoder is built here rather than handed in because a `VideoToolbox`
/// session is pinned to nothing but must not be moved across threads by us
/// either; owning it for the life of this loop keeps that question closed.
///
/// # Errors
///
/// Returns [`StreamError::Encode`] when the session cannot be created or a
/// frame cannot be encoded.
// One frame's life from staged to sent, including the decision not to send it.
// Splitting it further would scatter that sequence across functions that each
// need most of the same state, which is harder to follow than the length.
#[allow(clippy::too_many_lines)]
fn encode_loop(latest: &LatestFrame, context: EncodeLoopContext<'_>) -> Result<(), StreamError> {
    let EncodeLoopContext {
        capture,
        codec,
        frame_budget,
        frames,
        cancelled,
        keyframe_requests,
        suppressed,
        health,
        rate,
        detail_fps,
        motion_priority,
        requested_pipeline,
        served_pipeline,
        mut refine,
    } = context;
    let mut applied_rate = 0_u64;
    let (start, max) = arcen_media::video::operational_encoder_bitrate_bounds(
        served_pipeline.as_ref(),
        u32::try_from(capture.width).unwrap_or(u32::MAX),
        u32::try_from(capture.height).unwrap_or(u32::MAX),
        capture.fps,
        capture.pixel_format.chroma(),
        capture.pixel_format.bit_depth(),
    );
    let start_bps = u64::from(start);
    let max_bps = u64::from(max);
    let mut detail_threshold = detail_skip_threshold(capture.fps, capture.fps);
    let mut applied_detail_fps = 0_u32;
    let mut encoder = Encoder::new(
        EncoderConfig::realtime_for(
            i32::try_from(capture.width).unwrap_or(1920),
            i32::try_from(capture.height).unwrap_or(1080),
            codec,
            capture.fps,
            capture.pixel_format.chroma(),
            capture.pixel_format.bit_depth(),
        )
        .with_bitrate_bounds(
            i32::try_from(start_bps).unwrap_or(i32::MAX),
            i32::try_from(max_bps).unwrap_or(i32::MAX),
        )
        .with_motion_priority(motion_priority)
        .with_keyframe_policy(arcen_media::video::operational_keyframe_policy(
            served_pipeline.as_ref(),
        ))
        .with_colour(crate::encode::colour_for_capture(&capture))
        .with_diagnostic_bitrate_override(),
    )
    .map_err(|error| StreamError::Encode(error.to_string()))?;
    report_encoder_backend(&encoder);
    let mut served_pipeline_update = Some(served_pipeline_msg(
        requested_pipeline,
        codec,
        capture,
        motion_priority,
        &encoder,
    ));
    if let Some(message) = served_pipeline_update.as_ref() {
        let configured_start = reconfigure_encoder_for_served_pipeline(
            &mut encoder,
            &message.served,
            capture,
            &mut applied_rate,
        )?;
        rate.store(configured_start, std::sync::atomic::Ordering::Relaxed);
    }
    let hdr_white = hdr_white_stage_for(&capture);
    let mut hdr_white_stats = HdrWhiteStats::default();
    let idle_timeout = capture_frame_timeout();
    // Damage-driven scheduling, the same shape the Linux Pier uses. A desktop
    // nobody is touching should cost a keepalive, not a stream: the compositor
    // already says what it redrew, and re-encoding an unchanged picture thirty
    // times a second spends a link's whole budget on a still image.
    let mut damage =
        arcen_keel::ExternalDamage::new(capture.width, capture.height).map_err(|error| {
            StreamError::Encode(format!(
                "damage tracking rejected the capture size: {error}"
            ))
        })?;
    let mut cadence = arcen_keel::IdleCadence::new(KEEPALIVE);
    let mut census = DamageCensus::default();
    let mut last_emit = Instant::now();
    let mut last_sent_arrival: Option<Instant> = None;
    let mut suppressed_here = 0_u64;
    let mut capture_count = 0_u64;
    let mut encode_count = 0_u64;
    let mut sent = 0_u64;
    let mut encoded_keyframe_request = 0_u64;
    let mut last_frame: Option<CapturedFrame> = None;

    loop {
        if stream_is_finished(frame_budget, sent, cancelled, frames) {
            break;
        }
        // Between frames, never inside one: VideoToolbox takes a new average
        // rate for the frames that follow.
        // The frame rate is the shared controller's decision (published by the
        // session with its reason logged): it keeps the contract's rate while
        // the stream is content-limited, so it is not derived from the rate here.
        let wanted_fps = detail_fps.load(std::sync::atomic::Ordering::Relaxed);
        if motion_priority == arcen_media::video::MotionPriority::Detail
            && wanted_fps != 0
            && wanted_fps != applied_detail_fps
        {
            detail_threshold = detail_skip_threshold(capture.fps, wanted_fps);
            applied_detail_fps = wanted_fps;
        }
        let wanted = rate.load(std::sync::atomic::Ordering::Relaxed);
        if wanted != 0 && wanted != applied_rate {
            match encoder.set_average_bitrate(wanted) {
                Ok(()) => applied_rate = wanted,
                Err(error) => {
                    tracing::warn!(
                        target: arcen_telemetry::names::target::MEDIA,
                        %error,
                        "encoder refused a new rate"
                    );
                    applied_rate = wanted;
                }
            }
        }
        // Short waits, so an idle desktop still wakes to serve what it owes.
        // ScreenCaptureKit delivers nothing while the screen is still, so a
        // wait as long as the capture timeout meant a still desktop sent no
        // keepalive at all — the Deck showed its stall overlay over a healthy
        // session — and a recovery point asked for on a still screen went out
        // up to two seconds late.
        let Some(staged) = latest.take(idle_timeout.min(IDLE_WAKE)) else {
            // Nothing published within the wait: an idle desktop. It owes a
            // recovery point somebody asked for, and a keepalive once a second.
            let mut counters = EncodeCounters {
                captured: &mut capture_count,
                encoded: &mut encode_count,
                encoded_keyframe_request: &mut encoded_keyframe_request,
                refine: refine.as_mut(),
                rate_bps: applied_rate,
            };
            let mut produced = encode_pending_recovery_point(
                &mut encoder,
                last_frame.as_ref(),
                &mut counters,
                codec,
                WireShape::of(&capture),
                keyframe_requests,
            )?;
            if produced.is_none() && last_emit.elapsed() >= KEEPALIVE {
                if let Some(frame) = last_frame.as_ref() {
                    produced = encode_single_frame(
                        &mut encoder,
                        frame,
                        Duration::ZERO,
                        &mut counters,
                        codec,
                        WireShape::of(&capture),
                        keyframe_requests,
                    )?;
                }
            }
            let Some(produced) = produced else {
                continue;
            };
            let mut produced = produced;
            produced.served_pipeline = served_pipeline_update.take();
            if frames.blocking_send(Ok(produced)).is_err() {
                break;
            }
            sent += 1;
            last_emit = Instant::now();
            continue;
        };

        let arrival = Instant::now();
        capture_count += 1;
        let capture_wait = staged.capture_wait;
        observe_damage(
            &staged.frame.damage,
            &mut damage,
            &mut cadence,
            capture.width,
            capture.height,
        );
        census.observe(
            &staged.frame.damage,
            (capture.width as u64) * (capture.height as u64),
        );
        if capture_count.is_multiple_of(CADENCE_REPORT_FRAMES) {
            tracing::info!(
                target: arcen_telemetry::names::target::MEDIA,
                damage_unknown = census.unknown,
                damage_still = census.still,
                damage_named = census.named,
                damage_rects = census.rects,
                damage_area_pct = if census.frame_pixels == 0 {
                    0.0
                } else {
                    100.0 * census.damaged_pixels as f64 / census.frame_pixels as f64
                },
                frames_suppressed = suppressed_here,
                "capture damage census",
            );
        }
        let idr_pending = keyframe_requests.load(std::sync::atomic::Ordering::Relaxed)
            != encoded_keyframe_request;
        // Paced from the previous sent frame's arrival, not from after its
        // send: a send that blocked on back-pressure must not make the next
        // frames look early, and an on-cadence frame must not be skipped.
        if motion_priority == arcen_media::video::MotionPriority::Detail
            && !idr_pending
            && last_sent_arrival.is_some_and(|previous| {
                detail_interval_skips(arrival.duration_since(previous), detail_threshold)
            })
        {
            // Content that changed and was not sent: counted against health.
            health
                .detail_skipped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            continue;
        }
        let decision = cadence.decision(idr_pending, last_emit.elapsed());
        // Kept whatever the decision, because the damage it carries has already
        // been accumulated and a later frame will need this picture to serve a
        // recovery point from.
        last_frame = Some(whiten(
            hdr_white.as_ref(),
            staged.frame,
            &mut hdr_white_stats,
        ));
        // What the HDR stream actually carries, every five seconds or so: an
        // HDR application on the host shows here as highlights above the
        // 203-nit white every ordinary window sits at.
        if hdr_white.is_some() && capture_count.is_multiple_of(150) {
            if let Some((p99, max)) = last_frame
                .as_ref()
                .and_then(crate::capture::ten_bit_luma_census)
            {
                tracing::info!(
                    target: arcen_telemetry::names::target::MEDIA,
                    luma_p99 = p99,
                    luma_max = max,
                    p99_nits = crate::capture::pq_code_to_nits(p99),
                    max_nits = crate::capture::pq_code_to_nits(max),
                    white_stage_mean_ms = hdr_white_stats.mean_ms(),
                    white_stage_failures = hdr_white_stats.failures,
                    "HDR luminance census"
                );
            }
        }
        let Some(mode) = decision else {
            suppressed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            health
                .keel_unchanged
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            suppressed_here += 1;
            continue;
        };
        let Some(frame) = last_frame.as_ref() else {
            continue;
        };
        let Some(produced) = encode_single_frame(
            &mut encoder,
            frame,
            capture_wait,
            &mut EncodeCounters {
                captured: &mut capture_count,
                encoded: &mut encode_count,
                encoded_keyframe_request: &mut encoded_keyframe_request,
                refine: refine.as_mut(),
                rate_bps: applied_rate,
            },
            codec,
            WireShape::of(&capture),
            keyframe_requests,
        )?
        else {
            continue;
        };
        let mut produced = produced;
        produced.served_pipeline = served_pipeline_update.take();
        if frames.blocking_send(Ok(produced)).is_err() {
            // The client went away; stopping is correct, not an error.
            break;
        }
        sent += 1;
        // Committed only once the frame is actually on its way. Clearing the
        // accumulated damage when the decision was made instead would lose
        // every region a failed send was carrying.
        cadence.on_submitted();
        damage.reset();
        last_emit = Instant::now();
        last_sent_arrival = Some(arrival);
        if mode != arcen_keel::EmitMode::Activity {
            tracing::debug!(
                target: "arcen::media",
                reason = mode.name(),
                "sent a frame the desktop did not ask for"
            );
        }
    }

    if suppressed_here > 0 {
        tracing::debug!(
            target: "arcen::media",
            suppressed = suppressed_here,
            "frames not encoded because the compositor reported no change"
        );
    }
    Ok(())
}

/// One display's encoder, owned by that display's producer thread.
struct RegionEncoder {
    plan: RegionStreamPlan,
    encoder: Encoder,
    applied_rate_bps: u64,
    live_max_rate_bps: u64,
    /// This monitor's HDR white stage, when its capture is HDR.
    hdr_white: Option<crate::hdr_white::PqWhiteStage>,
    hdr_white_stats: HdrWhiteStats,
}

/// The HDR white stage for a capture, or `None` for SDR and when one cannot
/// be built — in which case the stream stays valid PQ, only dimmer, and the
/// reason is logged.
///
/// HDR frames arrive with SDR white where macOS puts it; the stream carries it
/// where the shared PQ contract does.
fn hdr_white_stage_for(capture: &CaptureConfig) -> Option<crate::hdr_white::PqWhiteStage> {
    if capture.dynamic_range == crate::capture::CaptureDynamicRange::Sdr {
        return None;
    }
    match crate::hdr_white::PqWhiteStage::new(
        capture.width,
        capture.height,
        arcen_media::video::pq_white::MACOS_CAPTURE_WHITE_NITS,
    ) {
        Ok(stage) => {
            tracing::info!(
                target: arcen_telemetry::names::target::MEDIA,
                display_id = capture.display_id,
                gain = stage.gain(),
                target_white_nits = arcen_media::video::pq_white::GRAPHICS_WHITE_NITS,
                "HDR white stage ready"
            );
            Some(stage)
        }
        Err(error) => {
            tracing::warn!(
                target: arcen_telemetry::names::target::MEDIA,
                display_id = capture.display_id,
                %error,
                "no HDR white stage; SDR content stays at the capture's white"
            );
            None
        }
    }
}

/// Runs `frame` through `stage`, or passes it on as captured when there is
/// none or it fails. A failed frame is still valid PQ; the count is logged at
/// powers of two so a persistent fault is visible without flooding.
fn whiten(
    stage: Option<&crate::hdr_white::PqWhiteStage>,
    frame: CapturedFrame,
    stats: &mut HdrWhiteStats,
) -> CapturedFrame {
    let Some(stage) = stage else {
        return frame;
    };
    let started = Instant::now();
    let result = stage.apply(&frame);
    stats.frames += 1;
    stats.elapsed += started.elapsed();
    match result {
        Ok(converted) => converted,
        Err(error) => {
            stats.failures += 1;
            if stats.failures.is_power_of_two() {
                tracing::warn!(
                    target: arcen_telemetry::names::target::MEDIA,
                    %error,
                    failures = stats.failures,
                    "HDR white stage failed; sending the frame as captured"
                );
            }
            frame
        }
    }
}

/// What the HDR white stage has cost so far.
#[derive(Debug, Default, Clone, Copy)]
struct HdrWhiteStats {
    frames: u64,
    failures: u64,
    elapsed: Duration,
}

impl HdrWhiteStats {
    /// Mean milliseconds per frame the stage ran on.
    fn mean_ms(self) -> f64 {
        if self.frames == 0 {
            return 0.0;
        }
        // Frame counts stay far inside `f64`'s exact range.
        #[allow(clippy::cast_precision_loss)]
        let frames = self.frames as f64;
        self.elapsed.as_secs_f64() * 1000.0 / frames
    }
}

fn make_region_encoders(
    monitors: &[RegionStreamPlan],
    codec: EncoderCodec,
    motion_priority: arcen_media::video::MotionPriority,
    served_pipeline: Option<&arcen_protocol::messages::ServedStreamPipeline>,
) -> Result<Vec<RegionEncoder>, StreamError> {
    monitors
        .iter()
        .copied()
        .map(|plan| {
            let (start_bps, native_max_bps) =
                operational_encoder_bitrate_bounds_for_capture(served_pipeline, plan.capture);
            let (_, live_max_bps) =
                operational_live_bitrate_bounds_for_capture(served_pipeline, plan.capture);
            let encoder = Encoder::new(
                EncoderConfig::realtime_for(
                    i32::try_from(plan.capture.width).unwrap_or(1920),
                    i32::try_from(plan.capture.height).unwrap_or(1080),
                    codec,
                    plan.capture.fps,
                    plan.capture.pixel_format.chroma(),
                    plan.capture.pixel_format.bit_depth(),
                )
                .with_bitrate_bounds(
                    i32::try_from(start_bps).unwrap_or(i32::MAX),
                    i32::try_from(native_max_bps).unwrap_or(i32::MAX),
                )
                .with_motion_priority(motion_priority)
                .with_keyframe_policy(arcen_media::video::operational_keyframe_policy(
                    served_pipeline,
                ))
                .with_colour(crate::encode::colour_for_capture(&plan.capture)),
            )
            .map_err(|error| StreamError::Encode(error.to_string()))?;
            Ok(RegionEncoder {
                plan,
                encoder,
                applied_rate_bps: start_bps,
                live_max_rate_bps: live_max_bps,
                hdr_white: hdr_white_stage_for(&plan.capture),
                hdr_white_stats: HdrWhiteStats::default(),
            })
        })
        .collect()
}

fn served_pipeline_msg_for_region_encoders(
    requested: Option<arcen_media::video::PipelineId>,
    codec: EncoderCodec,
    motion_priority: arcen_media::video::MotionPriority,
    encoders: &[RegionEncoder],
) -> Option<arcen_protocol::messages::ServedPipelineMsg> {
    let capture = encoders.first()?.plan.capture;
    let backend = arcen_media::video::aggregate_encoder_backend(
        encoders
            .iter()
            .map(|encoder| crate::encode::accelerator_class_from_encoder(&encoder.encoder)),
    );
    Some(served_pipeline_msg_for_backend(
        requested,
        codec,
        capture,
        motion_priority,
        backend,
    ))
}

fn reconfigure_region_encoders_for_served_pipeline(
    encoders: &mut [RegionEncoder],
    served: &arcen_protocol::messages::ServedStreamPipeline,
) -> Result<(), StreamError> {
    for encoder in encoders {
        let (start_bps, native_max_bps) =
            operational_encoder_bitrate_bounds_for_capture(Some(served), encoder.plan.capture);
        let (_, live_max_bps) =
            operational_live_bitrate_bounds_for_capture(Some(served), encoder.plan.capture);
        encoder
            .encoder
            .set_bitrate_bounds(start_bps, native_max_bps)
            .map_err(|error| StreamError::Encode(error.to_string()))?;
        encoder.applied_rate_bps = start_bps;
        encoder.live_max_rate_bps = live_max_bps;
    }
    Ok(())
}

fn apply_rate_to_region_encoder(
    encoder: &mut RegionEncoder,
    target_bps: u64,
) -> Result<bool, StreamError> {
    let clamped =
        arcen_media::video::clamp_live_bitrate_target(target_bps, encoder.live_max_rate_bps);
    if clamped == 0 || clamped == encoder.applied_rate_bps {
        return Ok(false);
    }
    encoder
        .encoder
        .set_average_bitrate(clamped)
        .map_err(|error| StreamError::Encode(error.to_string()))?;
    encoder.applied_rate_bps = clamped;
    Ok(true)
}

/// One display's frames, as that display's producer thread waits for them.
///
/// A seam, so the per-display threading is testable without
/// `ScreenCaptureKit`.
trait MonitorFrames {
    type Frame;
    fn next_frame(&self, timeout: Duration) -> Result<Self::Frame, CaptureError>;
    /// Frames this display's stream shed, cumulative.
    fn dropped_frames(&self) -> u64;
}

impl MonitorFrames for crate::capture::FrameSource {
    type Frame = CapturedFrame;

    fn next_frame(&self, timeout: Duration) -> Result<CapturedFrame, CaptureError> {
        Self::next_frame(self, timeout)
    }

    fn dropped_frames(&self) -> u64 {
        Self::dropped_frames(self)
    }
}

/// What one display's producer thread needs from its encoder; the other half
/// of the [`MonitorFrames`] seam.
trait MonitorEncoder {
    type Frame;
    /// Prepares a captured frame for encoding and keepalive re-encoding.
    fn admit(&mut self, frame: Self::Frame) -> Self::Frame;
    /// Applies the session's wanted rate; true when it changed anything.
    fn apply_rate(&mut self, target_bps: u64) -> Result<bool, StreamError>;
    fn encode(
        &mut self,
        frame: &Self::Frame,
        force_keyframe: bool,
    ) -> Result<Option<EncodedAccessUnit>, StreamError>;
    fn monitor_id(&self) -> arcen_media::SessionMonitorId;
    /// The region video payload for `unit`: header, then the access unit.
    fn region_payload(&self, unit: &EncodedAccessUnit, timestamp_ms: u32) -> Vec<u8>;
}

impl MonitorEncoder for RegionEncoder {
    type Frame = CapturedFrame;

    fn admit(&mut self, frame: CapturedFrame) -> CapturedFrame {
        whiten(self.hdr_white.as_ref(), frame, &mut self.hdr_white_stats)
    }

    fn apply_rate(&mut self, target_bps: u64) -> Result<bool, StreamError> {
        apply_rate_to_region_encoder(self, target_bps)
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_keyframe: bool,
    ) -> Result<Option<EncodedAccessUnit>, StreamError> {
        self.encoder
            .encode_with_keyframe_request(frame, force_keyframe)
            .map_err(|error| StreamError::Encode(error.to_string()))
    }

    fn monitor_id(&self) -> arcen_media::SessionMonitorId {
        self.plan.monitor_id
    }

    fn region_payload(&self, unit: &EncodedAccessUnit, timestamp_ms: u32) -> Vec<u8> {
        let mut payload = region_header_for(
            unit,
            self.encoder.config().codec,
            WireShape::of(&self.plan.capture),
            timestamp_ms,
            self.plan.monitor_id,
            self.plan.topology_generation,
            self.plan.stream_epoch,
        );
        payload.extend_from_slice(&unit.bytes);
        payload
    }
}

/// What every display's producer thread shares.
struct MultiShared<'a> {
    frames: &'a tokio::sync::mpsc::Sender<Result<Produced, String>>,
    /// The session's stop request.
    cancelled: &'a std::sync::atomic::AtomicBool,
    /// Set when any display's thread ends, for whatever reason: one display
    /// failing, the budget spent or the client gone ends the whole producer,
    /// as it did when every display shared one loop.
    stop: std::sync::atomic::AtomicBool,
    keyframe_requests: &'a std::sync::atomic::AtomicU64,
    rate: &'a std::sync::atomic::AtomicU64,
    dropped: &'a std::sync::atomic::AtomicU64,
    health: &'a CaptureHealthCounters,
    frame_budget: Option<u64>,
    sent: std::sync::atomic::AtomicU64,
    total_captured: std::sync::atomic::AtomicU64,
    total_encoded: std::sync::atomic::AtomicU64,
    idle_waits: std::sync::atomic::AtomicU64,
    /// Served pipeline truth, owed to exactly the first message produced.
    served_pipeline: Mutex<Option<arcen_protocol::messages::ServedPipelineMsg>>,
    served_pipeline_owed: std::sync::atomic::AtomicBool,
    frame_timeout: Duration,
    first_frame_started: Instant,
    first_frame_limit: Duration,
}

impl MultiShared<'_> {
    fn should_stop(&self) -> bool {
        self.stop.load(std::sync::atomic::Ordering::Relaxed)
            || self.cancelled.load(std::sync::atomic::Ordering::Relaxed)
            || self.frame_budget.is_some_and(|budget| {
                self.sent.load(std::sync::atomic::Ordering::Relaxed) >= budget
            })
    }

    /// Queues one produced frame; false once the client is gone.
    ///
    /// The first message carries the served pipeline truth. Whoever sends it
    /// holds the lock until it is queued, so no other display's frame can
    /// overtake it on the channel.
    fn send(&self, mut produced: Produced) -> bool {
        if self
            .served_pipeline_owed
            .load(std::sync::atomic::Ordering::Acquire)
        {
            let mut owed = self
                .served_pipeline
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            produced.served_pipeline = owed.take();
            let queued = self.frames.blocking_send(Ok(produced)).is_ok();
            self.served_pipeline_owed
                .store(false, std::sync::atomic::Ordering::Release);
            drop(owed);
            return queued;
        }
        self.frames.blocking_send(Ok(produced)).is_ok()
    }
}

/// Sets the shared stop flag when a display's thread ends, panics included,
/// so its siblings never outlive it waiting on a scope that cannot close.
struct StopOnExit<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for StopOnExit<'_> {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Serves every display from a thread of its own and returns the first error
/// any of them hit.
///
/// One thread per display, because one loop over every display coupled them:
/// each pass waited up to the frame timeout on each display in turn and
/// encoded synchronously, so an idle display's wait and every encode delayed
/// the next display's frame. Measured on a two-display M2 Ultra: 120 fps
/// requested, 30 fps presented per display.
fn serve_monitors<S, E>(
    monitors: Vec<(usize, S, E)>,
    shared: &MultiShared<'_>,
) -> Result<(), StreamError>
where
    S: MonitorFrames + Send,
    E: MonitorEncoder<Frame = S::Frame> + Send,
{
    let first_error: Mutex<Option<StreamError>> = Mutex::new(None);
    let record = |error: StreamError| {
        let mut slot = first_error.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(error);
        }
    };
    std::thread::scope(|scope| {
        for (index, source, encoder) in monitors {
            let record = &record;
            let spawned = std::thread::Builder::new()
                .name(format!("arcen-display-{index}"))
                .spawn_scoped(scope, move || {
                    let _stop = StopOnExit(&shared.stop);
                    if let Err(error) = serve_monitor(index, &source, encoder, shared) {
                        record(error);
                    }
                });
            if let Err(error) = spawned {
                shared
                    .stop
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                record(StreamError::Encode(format!(
                    "start display {index} producer: {error}"
                )));
                break;
            }
        }
    });
    first_error
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
        .map_or(Ok(()), Err)
}

/// What one display's thread remembers between frames.
struct MonitorLoop<F> {
    index: usize,
    captured: u64,
    dropped_seen: u64,
    encoded_keyframe_request: u64,
    last_frame: Option<F>,
    /// When this display last sent a frame: a still display sends a
    /// keepalive every [`KEEPALIVE`], as on the other Piers.
    last_sent: Instant,
}

/// Captures and encodes one display until the producer stops.
fn serve_monitor<S, E>(
    index: usize,
    source: &S,
    mut encoder: E,
    shared: &MultiShared<'_>,
) -> Result<(), StreamError>
where
    S: MonitorFrames,
    E: MonitorEncoder<Frame = S::Frame>,
{
    let mut state = MonitorLoop {
        index,
        captured: 0,
        dropped_seen: 0,
        encoded_keyframe_request: 0,
        last_frame: None,
        last_sent: Instant::now(),
    };
    loop {
        if shared.should_stop() {
            return Ok(());
        }
        let wanted = shared.rate.load(std::sync::atomic::Ordering::Relaxed);
        if wanted != 0
            && let Err(error) = encoder.apply_rate(wanted)
        {
            tracing::warn!(
                target: arcen_telemetry::names::target::MEDIA,
                %error,
                "a region encoder refused a new rate"
            );
        }
        let dropped = source.dropped_frames();
        if dropped > state.dropped_seen {
            shared.dropped.fetch_add(
                dropped - state.dropped_seen,
                std::sync::atomic::Ordering::Relaxed,
            );
            state.dropped_seen = dropped;
        }
        shared
            .health
            .publish_offered(index, state.captured.saturating_add(dropped));
        let wait_started = Instant::now();
        let frame = match source.next_frame(shared.frame_timeout) {
            Ok(frame) => frame,
            Err(error) => {
                let wait = classify_capture_wait(
                    error,
                    state.last_frame.is_some(),
                    shared.first_frame_started.elapsed(),
                    shared.first_frame_limit,
                )?;
                shared
                    .idle_waits
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if shared.frames.is_closed() {
                    return Ok(());
                }
                if wait == CaptureWait::FirstFrameStillPending {
                    continue;
                }
                let requested_keyframe = shared
                    .keyframe_requests
                    .load(std::sync::atomic::Ordering::Relaxed);
                let keyframe_due = requested_keyframe != state.encoded_keyframe_request;
                if state.last_frame.is_none()
                    || (!keyframe_due && state.last_sent.elapsed() < KEEPALIVE)
                {
                    continue;
                }
                let capture_wait = wait_started.elapsed();
                if !emit_region_frame(&mut encoder, &mut state, shared, capture_wait)? {
                    return Ok(());
                }
                continue;
            }
        };
        let capture_wait = wait_started.elapsed();
        state.captured += 1;
        shared
            .total_captured
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        shared.health.publish_offered(
            index,
            state.captured.saturating_add(source.dropped_frames()),
        );
        state.last_frame = Some(encoder.admit(frame));
        if !emit_region_frame(&mut encoder, &mut state, shared, capture_wait)? {
            return Ok(());
        }
    }
}

/// Encodes the display's last frame (a keyframe when one is owed) and queues
/// it. False once the client is gone.
fn emit_region_frame<E: MonitorEncoder>(
    encoder: &mut E,
    state: &mut MonitorLoop<E::Frame>,
    shared: &MultiShared<'_>,
    capture_wait: Duration,
) -> Result<bool, StreamError> {
    let Some(frame) = state.last_frame.as_ref() else {
        return Ok(true);
    };
    let frame_started = Instant::now();
    let requested_keyframe = shared
        .keyframe_requests
        .load(std::sync::atomic::Ordering::Relaxed);
    let force_keyframe = requested_keyframe != state.encoded_keyframe_request;
    let Some(unit) = encoder.encode(frame, force_keyframe)? else {
        return Ok(true);
    };
    if force_keyframe {
        state.encoded_keyframe_request = requested_keyframe;
    }
    let encode_took = frame_started.elapsed();
    let total_encoded = shared
        .total_encoded
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        + 1;
    let payload = encoder.region_payload(&unit, arcen_protocol::wire::now_wire_timestamp_ms());
    let produced = Produced {
        queued_at: Instant::now(),
        payload,
        keyframe: unit.keyframe,
        captured: shared
            .total_captured
            .load(std::sync::atomic::Ordering::Relaxed),
        encoded: total_encoded,
        took: frame_started.elapsed(),
        capture_wait,
        encode_took,
        monitor_id: Some(encoder.monitor_id()),
        served_pipeline: None,
        refine_before: Vec::new(),
    };
    if !shared.send(produced) {
        return Ok(false);
    }
    state.last_sent = Instant::now();
    shared
        .sent
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    tracing::trace!(
        target: "arcen::media",
        display = state.index,
        "region frame queued"
    );
    Ok(true)
}

/// Captures and encodes every monitor, one producer thread per monitor.
fn produce_multi(
    config: MultiProducerConfig,
    frames: &tokio::sync::mpsc::Sender<Result<Produced, String>>,
    signals: ProducerSignals<'_>,
) -> Result<(), StreamError> {
    let MultiProducerConfig {
        monitors,
        codec,
        motion_priority,
        requested_pipeline,
        served_pipeline,
        frame_budget,
    } = config;
    let ProducerSignals {
        cancelled,
        dropped,
        keyframe_requests,
        suppressed: _,
        superseded: _superseded,
        health,
        rate,
        detail_fps: _,
    } = signals;
    let mut capture = crate::multi_capture::MultiDisplayCapture::start_configured(
        monitors.iter().map(|monitor| monitor.capture).collect(),
    )
    .map_err(|error| StreamError::Capture(error.into_capture_error()))?;
    health.register_sources(capture.source_reports());
    let mut encoders =
        make_region_encoders(&monitors, codec, motion_priority, served_pipeline.as_ref())?;
    let served_pipeline_update = served_pipeline_msg_for_region_encoders(
        requested_pipeline,
        codec,
        motion_priority,
        &encoders,
    );
    if let Some(message) = served_pipeline_update.as_ref() {
        reconfigure_region_encoders_for_served_pipeline(&mut encoders, &message.served)?;
    }
    // Each display's frames go to its own thread; the streams themselves stay
    // here, where they were started and where they are stopped.
    let mut encoders: Vec<Option<RegionEncoder>> = encoders.into_iter().map(Some).collect();
    let workers: Vec<_> = capture
        .monitors_mut()
        .iter_mut()
        .filter_map(|monitor| {
            let index = usize::from(monitor.monitor_index);
            let encoder = encoders.get_mut(index)?.take()?;
            Some((index, monitor.take_frame_source(), encoder))
        })
        .collect();
    let shared = MultiShared {
        frames,
        cancelled,
        stop: std::sync::atomic::AtomicBool::new(false),
        keyframe_requests,
        rate,
        dropped,
        health,
        frame_budget,
        sent: std::sync::atomic::AtomicU64::new(0),
        total_captured: std::sync::atomic::AtomicU64::new(0),
        total_encoded: std::sync::atomic::AtomicU64::new(0),
        idle_waits: std::sync::atomic::AtomicU64::new(0),
        served_pipeline_owed: std::sync::atomic::AtomicBool::new(served_pipeline_update.is_some()),
        served_pipeline: Mutex::new(served_pipeline_update),
        frame_timeout: std::env::var(FRAME_TIMEOUT_ENV)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .map_or(Duration::from_millis(16), Duration::from_millis),
        first_frame_started: Instant::now(),
        first_frame_limit: first_frame_timeout(),
    };
    let outcome = serve_monitors(workers, &shared);
    capture.stop();
    let idle_waits = shared.idle_waits.load(std::sync::atomic::Ordering::Relaxed);
    if idle_waits > 0 {
        tracing::debug!(
            target: "arcen::media",
            idle_waits,
            "multi-display capture waits that produced no frame"
        );
    }
    outcome
}

/// What happened to a binary message from the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BinaryOutcome {
    /// The frame was understood and acted on.
    Handled,
    /// The frame was a clipboard chunk this host refused.
    Rejected,
    /// The microphone refused the frame; its own counters record why.
    MicrophoneRefused,
    /// The frame stops the microphone (counted by the microphone).
    MicrophoneStop(arcen_protocol::messages::PierMicrophoneStop),
    /// The frame names a capability this host has not built yet.
    Unsupported(UnsupportedBinary),
}

/// A binary frame kind the macOS Pier does not yet carry.
///
/// These are named rather than lumped together, because "the client sent
/// something we ignored" is not a diagnosis. Microphone audio and a USB
/// transfer fail for entirely different reasons and are fixed by different
/// work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnsupportedBinary {
    /// Upstream audio from the client's microphone.
    Microphone,
    /// A raw HID frame.
    RawHid,
    /// A USB transfer for a bridged device.
    UsbBridge,
    /// Video, which only ever travels host to client.
    Video,
    /// A frame type this build does not recognise at all.
    Unknown,
}

/// A mid-session microphone teardown whose cleanup could not be verified
/// ends the session, as on Windows: the session must not go on beside a HAL
/// sender it could not prove stopped. A timeout or a removed device is a
/// verified end (the teardown record says which); the session goes on.
fn unverified_microphone_cleanup(
    teardown: Result<(), crate::microphone_input::MicrophoneIngressError>,
) -> Result<(), StreamError> {
    match teardown {
        Err(crate::microphone_input::MicrophoneIngressError::Device(error))
            if error.is_fatal_cleanup() =>
        {
            Err(StreamError::Protocol(format!(
                "microphone cleanup could not be verified: {error:?}"
            )))
        }
        _ => Ok(()),
    }
}

/// Stops the microphone while the session goes on, as every Pier does: the
/// HAL sender is cleared and stopped under its own deadlines (its teardown
/// record says how), and the Deck is told with the disabled result every
/// Deck honours. The session's end then finds the teardown already done.
async fn stop_microphone_mid_session(
    writer: &tokio::sync::mpsc::Sender<Message>,
    ingress: &mut crate::microphone_input::MicrophoneIngress<
        crate::microphone_input::NativeMicrophoneDevice,
    >,
    stop: arcen_protocol::messages::PierMicrophoneStop,
) -> Result<(), StreamError> {
    unverified_microphone_cleanup(ingress.shutdown_wait(stop.label()).await)?;
    let notice = serde_json::to_string(&stop.deck_message())
        .map_err(|error| StreamError::Protocol(format!("microphone result: {error}")))?;
    enqueue(writer, Message::Text(notice)).await
}

/// The microphone's 20 ms playout clock, the same on every Pier: primed, so
/// the first tick is a full period away, and skipping missed ticks rather
/// than bursting to catch up after a stall.
async fn microphone_playout_clock() -> tokio::time::Interval {
    let mut clock = tokio::time::interval(AUDIO_POLL);
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    clock.tick().await;
    clock
}

/// Routes one binary message from the client to whatever owns it.
///
/// The first byte is a [`FrameType`]. Treating every binary message as a
/// clipboard payload — which this host did previously — means a microphone
/// frame or a USB transfer is written to the pasteboard, and it means the
/// real Deck's framed clipboard chunks are written including their header.
fn dispatch_binary(
    bytes: &[u8],
    clipboard: Option<(
        &mut arcen_protocol::clipboard::ClipboardReassembler,
        &crate::clipboard_session::ClipboardWorker,
    )>,
    microphone: Option<
        &mut crate::microphone_input::MicrophoneIngress<
            crate::microphone_input::NativeMicrophoneDevice,
        >,
    >,
) -> BinaryOutcome {
    use arcen_protocol::FrameType;

    let Some(kind) = bytes
        .first()
        .copied()
        .and_then(|byte| FrameType::try_from(byte).ok())
    else {
        return BinaryOutcome::Unsupported(UnsupportedBinary::Unknown);
    };

    match kind {
        FrameType::Clipboard => {
            let Some((reassembler, clipboard)) = clipboard else {
                return BinaryOutcome::Rejected;
            };
            let Ok((header, payload)) = arcen_protocol::decode_clipboard_chunk(bytes) else {
                reassembler.abort();
                return BinaryOutcome::Rejected;
            };
            match reassembler.push(header, payload) {
                Ok(Some(mut completed)) => {
                    let sequence = completed.sequence;
                    let completed_kind = completed.kind;
                    let truncated = completed.truncated;
                    clipboard.apply_remote(
                        sequence,
                        completed_kind,
                        completed.take_bytes(),
                        truncated,
                    );
                    BinaryOutcome::Handled
                }
                Ok(None) => BinaryOutcome::Handled,
                Err(_) => {
                    // A transfer that broke its own rules is abandoned whole.
                    // Keeping the partial bytes would let a later chunk
                    // complete a payload nobody offered.
                    reassembler.abort();
                    BinaryOutcome::Rejected
                }
            }
        }
        FrameType::AudioUpstream => {
            let Some(microphone) = microphone else {
                return BinaryOutcome::Unsupported(UnsupportedBinary::Microphone);
            };
            match microphone.ingest(bytes) {
                Ok(crate::microphone_input::IngressEvent::Observed(_)) => BinaryOutcome::Handled,
                Ok(crate::microphone_input::IngressEvent::Stop(
                    crate::microphone_input::StopCause::Discontinuity,
                )) => BinaryOutcome::MicrophoneStop(
                    arcen_protocol::messages::PierMicrophoneStop::Discontinuity,
                ),
                Err(_) => BinaryOutcome::MicrophoneRefused,
            }
        }
        FrameType::HidDeviceAdded | FrameType::HidDeviceRemoved | FrameType::HidReport => {
            BinaryOutcome::Unsupported(UnsupportedBinary::RawHid)
        }
        FrameType::UsbBridgeUrbSubmit
        | FrameType::UsbBridgeUrbCancel
        | FrameType::UsbBridgeUrbComplete => {
            BinaryOutcome::Unsupported(UnsupportedBinary::UsbBridge)
        }
        _ => BinaryOutcome::Unsupported(UnsupportedBinary::Video),
    }
}

/// Reads a `clipboard_data` offer.
///
/// Returns `None` for any other control message, which is what lets the input
/// session see everything that is not a clipboard announcement.
fn read_clipboard_offer(text: &str) -> Option<arcen_protocol::messages::ClipboardDataMsg> {
    arcen_protocol::lanes::plain_session_message(text, |kind| {
        kind == arcen_protocol::messages::CLIPBOARD_DATA
    })
}

/// Frame counts are far below the range where `f64` loses integer precision.
#[allow(clippy::cast_precision_loss, clippy::expect_used)]
#[cfg(test)]
mod tests {
    #[test]
    fn committed_health_is_sent_only_once_the_session_has_settled() {
        use arcen_session::agent_relay::AgentMessage;
        assert_eq!(super::committed_health_message(None), None);
        let text = super::committed_health_message(Some(arcen_telemetry::HealthState::Critical))
            .expect("a settled state is sent");
        assert_eq!(
            serde_json::from_str::<AgentMessage>(&text).expect("decodes"),
            AgentMessage::CommittedHealth {
                committed: Some(arcen_telemetry::HealthState::Critical)
            }
        );
    }

    #[test]
    fn each_display_reports_its_own_rate_and_a_busy_one_that_falls_behind_is_named() {
        let first = arcen_media::SessionMonitorId::new(1).expect("id");
        let second = arcen_media::SessionMonitorId::new(2).expect("id");
        let mut reporter = super::HealthStatsReporter::new(
            super::EncoderCodec::Hevc,
            arcen_media::ChromaSubsampling::Yuv420,
            1920,
            1080,
            60,
            2,
        )
        .with_outputs_fps_target(180)
        .with_display_rates(vec![(first, 60), (second, 120)]);
        let mut stats = super::StreamStats::default();
        let mut limited = Vec::new();
        // Display 1 keeps up with a busy screen; display 2 is busy (no `Idle`
        // evidence) and sends 50 a second of the 120 it is served at.
        for window in 1..=8_u64 {
            stats.frames_sent = window * 340;
            stats.sent_per_display = vec![window * 120, window * 100];
            stats.offered_per_display = stats.sent_per_display.clone();
            stats.source_reports = unchanged(&[0, 0]);
            let report = reporter.report(std::time::Duration::from_secs(window * 2), &stats, None);
            let monitors = &report.message.monitors;
            assert_eq!(monitors.len(), 2);
            assert_eq!(monitors[0].session_monitor_id, 1);
            assert_eq!(monitors[0].fps_target, 60);
            assert_eq!(monitors[1].fps_target, 120);
            assert!(monitors[0].limited_by.is_none(), "{monitors:?}");
            limited.push(monitors[1].limited_by.clone());
        }
        assert_eq!(limited[..5], [None, None, None, None, None]);
        assert_eq!(
            limited[7].as_deref(),
            Some(arcen_observability::MONITOR_LIMITED_HOST_SHORTFALL)
        );

        // Once display 2 proves its screen changed only 50 times a second, it
        // keeps up with its content and is cleared.
        for window in 9..=10_u64 {
            stats.sent_per_display = vec![window * 120, window * 100];
            stats.offered_per_display = stats.sent_per_display.clone();
            stats.source_reports = unchanged(&[0, window]);
            let report = reporter.report(std::time::Duration::from_secs(window * 2), &stats, None);
            assert!(report.message.monitors[1].limited_by.is_none());
        }
    }

    /// Review of #472: a still two-display Mac is judged per display by
    /// the session's health, so its snapshot's `window_state` is `ok`; a
    /// display that sends nothing while its screen changes is critical.
    #[test]
    fn a_still_two_display_window_is_ok_and_a_stalled_display_critical() {
        let first = arcen_media::SessionMonitorId::new(1).expect("id");
        let second = arcen_media::SessionMonitorId::new(2).expect("id");
        let mut reporter = super::HealthStatsReporter::new(
            super::EncoderCodec::Hevc,
            arcen_media::ChromaSubsampling::Yuv420,
            1920,
            1080,
            30,
            2,
        )
        .with_display_rates(vec![(first, 30), (second, 30)]);
        let mut stats = super::StreamStats::default();
        // Each display sends its keepalive on a still screen (two a window,
        // each offered and then found unchanged); judged past the warm-up.
        for window in 1..=8_u64 {
            stats.sent_per_display = vec![window * 2, window * 2];
            stats.offered_per_display = stats.sent_per_display.clone();
            stats.frames_sent = window * 4;
            stats.frames_captured = stats.frames_sent;
            stats.source_reports = unchanged(&[window * 20, window * 20]);
            reporter.report(std::time::Duration::from_secs(window * 2), &stats, None);
            if window >= 7 {
                assert_eq!(
                    reporter.committed().window,
                    Some(arcen_telemetry::HealthState::Ok),
                    "window {window}"
                );
            }
        }
        // Display 2 stops sending while its screen changes (no still
        // evidence); display 1 keeps its keepalive.
        for window in 9..=10_u64 {
            stats.sent_per_display[0] += 2;
            stats.offered_per_display[0] += 2;
            stats.offered_per_display[1] += 12;
            stats.frames_sent += 2;
            stats.frames_captured += 14;
            stats.source_reports[0].unchanged += 20;
            reporter.report(std::time::Duration::from_secs(window * 2), &stats, None);
            assert_eq!(
                reporter.committed().window,
                Some(arcen_telemetry::HealthState::Critical),
                "window {window}"
            );
        }
    }

    #[test]
    fn a_single_display_session_sends_no_display_lines() {
        let mut reporter = super::HealthStatsReporter::new(
            super::EncoderCodec::Hevc,
            arcen_media::ChromaSubsampling::Yuv420,
            1920,
            1080,
            60,
            1,
        );
        let report = reporter.report(
            std::time::Duration::from_secs(2),
            &super::StreamStats::default(),
            None,
        );
        assert!(report.message.monitors.is_empty());
    }

    #[test]
    fn a_sent_frame_counts_for_its_own_display() {
        let first = arcen_media::SessionMonitorId::new(3).expect("id");
        let second = arcen_media::SessionMonitorId::new(7).expect("id");
        let displays = [(first, 60), (second, 60)];
        let mut sent = vec![0, 0];
        super::account_display_frame(&mut sent, &displays, Some(second));
        super::account_display_frame(&mut sent, &displays, Some(second));
        super::account_display_frame(&mut sent, &displays, Some(first));
        super::account_display_frame(&mut sent, &displays, None);
        assert_eq!(sent, [1, 2]);
    }

    #[test]
    fn health_stats_report_windows_and_tell_a_still_desktop_from_a_stall() {
        use arcen_protocol::messages::HealthStateMsg;
        let mut reporter = super::HealthStatsReporter::new(
            super::EncoderCodec::Hevc,
            arcen_media::ChromaSubsampling::Yuv444,
            3840,
            2160,
            60,
            1,
        );
        let mut stats = super::StreamStats {
            frames_captured: 600,
            frames_sent: 600,
            bytes_sent: 5_000_000,
            ..Default::default()
        };
        let first = reporter
            .report(std::time::Duration::from_secs(10), &stats, None)
            .message;
        assert_eq!(first.msg_type, arcen_protocol::messages::HEALTH_STATS);
        assert_eq!(first.codec, "h265");
        assert_eq!(first.chroma, "yuv444");
        assert_eq!(first.resolution, "3840x2160");
        assert_eq!(
            first
                .sample_window_secs
                .map(arcen_protocol::messages::SampleWindowSecs::get),
            Some(2)
        );
        assert_eq!(first.frames_sent, 600);
        assert!(
            first.path.is_none(),
            "no connection here: the relay fills it"
        );
        // A still desktop past the warm-up: two keepalive frames, nothing
        // captured, and the encode loop waited on a still screen. Not a fault.
        stats.frames_sent += 2;
        stats.source_reports = unchanged(&[stats.frames_unchanged + 20]);
        stats.frames_unchanged += 20;
        let still = reporter
            .report(std::time::Duration::from_secs(22), &stats, None)
            .message;
        assert_eq!(still.frames_sent, 2);
        assert_eq!(still.health_state, Some(HealthStateMsg::Ok));
        // Nothing sent, keepalive included, over a tick that came a
        // millisecond early: still a stall.
        let stalled = reporter
            .report(std::time::Duration::from_millis(23_999), &stats, None)
            .message;
        assert_eq!(stalled.frames_sent, 0);
        assert_eq!(stalled.health_state, Some(HealthStateMsg::Critical));
        // And over a late one.
        let late = reporter
            .report(std::time::Duration::from_millis(26_013), &stats, None)
            .message;
        assert_eq!(late.health_state, Some(HealthStateMsg::Critical));
        // Sending again: back to judging what the desktop offered.
        stats.frames_sent += 2;
        stats.source_reports = unchanged(&[stats.frames_unchanged + 20]);
        stats.frames_unchanged += 20;
        let resumed = reporter
            .report(std::time::Duration::from_millis(28_001), &stats, None)
            .message;
        assert_eq!(resumed.health_state, Some(HealthStateMsg::Ok));
    }

    #[test]
    fn a_detail_stream_publishes_the_controllers_frame_rate_once_per_change() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let controller = arcen_media::rate_control::RateController::new(
            arcen_media::rate_control::RateControlPolicy::for_ceiling(40_000_000),
        );
        let published = AtomicU32::new(0);
        let mut last = None;
        super::publish_detail_framerate(
            &controller,
            arcen_media::video::MotionPriority::Detail,
            30,
            &published,
            &mut last,
        );
        assert_eq!(published.load(Ordering::Relaxed), 30);
        assert_eq!(last, Some(controller.detail_framerate(30)));
        // An unchanged decision is not republished.
        published.store(0, Ordering::Relaxed);
        super::publish_detail_framerate(
            &controller,
            arcen_media::video::MotionPriority::Detail,
            30,
            &published,
            &mut last,
        );
        assert_eq!(published.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_motion_stream_never_publishes_a_detail_frame_rate() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let controller = arcen_media::rate_control::RateController::new(
            arcen_media::rate_control::RateControlPolicy::for_ceiling(40_000_000),
        );
        let published = AtomicU32::new(0);
        let mut last = None;
        super::publish_detail_framerate(
            &controller,
            arcen_media::video::MotionPriority::Motion,
            60,
            &published,
            &mut last,
        );
        assert_eq!(published.load(Ordering::Relaxed), 0);
        assert_eq!(last, None);
    }

    #[test]
    fn the_detail_interval_never_outruns_the_capture() {
        // Asking for more than the capture is the capture: every frame.
        assert_eq!(
            super::detail_skip_threshold(30, 60),
            super::detail_skip_threshold(30, 30)
        );
        assert_eq!(
            super::detail_skip_threshold(30, 30),
            std::time::Duration::from_secs_f64(0.5 / 30.0)
        );
        assert_eq!(
            super::detail_skip_threshold(30, 10),
            std::time::Duration::from_secs_f64(2.5 / 30.0)
        );
    }

    #[test]
    fn opus_audio_is_labelled_opus_and_decodes_with_the_shared_decoder() {
        let tier = arcen_media::audio::AudioBitrateTier::Kbps128;
        let mut encoder = AudioPacketEncoder::new(AudioEncoding::Opus(tier));
        assert!(
            encoder.opus.is_some(),
            "the shared Opus encoder is available"
        );
        let tone: Vec<i16> = (0..1920)
            .map(|index| {
                let phase = f64::from(index / 2) * 2.0 * std::f64::consts::PI * 440.0 / 48_000.0;
                #[allow(clippy::cast_possible_truncation)]
                let sample = (phase.sin() * 8000.0) as i16;
                sample
            })
            .collect();
        let frame = encoder.encode(&tone, 1234).expect("encoded");
        let header = arcen_protocol::wire::decode_audio_header(&frame).expect("header");
        let body = &frame[arcen_protocol::wire::AUDIO_HEADER_SIZE..];
        assert_eq!(header.codec, arcen_protocol::wire::AudioCodec::Opus);
        assert_eq!(header.timestamp_ms, 1234);
        assert!(
            body.len() < 1920 * 2 / 4,
            "Opus is far smaller than PCM: {}",
            body.len()
        );
        let mut decoder = arcen_media::audio::OpusDecoder::new().expect("decoder");
        let mut out = vec![0_i16; 1920];
        decoder.decode(body, &mut out).expect("decodes");
        assert!(out.iter().any(|&sample| sample != 0));

        let mut pcm = AudioPacketEncoder::new(AudioEncoding::Pcm);
        let frame = pcm.encode(&tone, 5).expect("pcm");
        let header = arcen_protocol::wire::decode_audio_header(&frame).expect("header");
        let body = &frame[arcen_protocol::wire::AUDIO_HEADER_SIZE..];
        assert_eq!(header.codec, arcen_protocol::wire::AudioCodec::Pcm);
        assert_eq!(body.len(), 1920 * 2);
    }

    #[tokio::test]
    async fn queued_audio_is_written_before_queued_video() {
        let (bulk_tx, mut bulk) = tokio::sync::mpsc::channel::<Message>(4);
        let (priority_tx, mut priority) = tokio::sync::mpsc::channel::<Message>(4);
        bulk_tx
            .send(Message::Text("video-1".into()))
            .await
            .expect("video");
        bulk_tx
            .send(Message::Text("video-2".into()))
            .await
            .expect("video");
        priority_tx
            .send(Message::Text("audio".into()))
            .await
            .expect("audio");
        drop((bulk_tx, priority_tx));
        let written = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = std::sync::Arc::clone(&written);
        let sink = futures_util::sink::unfold((), move |(), message: Message| {
            let record = std::sync::Arc::clone(&record);
            async move {
                record
                    .lock()
                    .expect("record")
                    .push(message.into_text().expect("text").to_string());
                Ok::<(), std::io::Error>(())
            }
        });
        tokio::pin!(sink);
        drive_writer(
            &mut sink,
            &mut priority,
            &mut bulk,
            &arcen_media::video::VideoWriteMeter::default(),
        )
        .await
        .expect("drained");
        assert_eq!(
            *written.lock().expect("written"),
            vec!["audio", "video-1", "video-2"],
            "audio queued last still goes first"
        );
    }

    #[tokio::test]
    async fn served_pipeline_update_is_queued_before_first_region_frame() {
        let (priority_tx, mut priority) = tokio::sync::mpsc::channel::<Message>(2);
        let mut payload = region_header_for(
            &unit(true),
            EncoderCodec::Hevc,
            CapturePixelFormat::Nv12VideoRange,
            1,
            arcen_media::SessionMonitorId::new(1).expect("monitor"),
            arcen_media::TopologyGeneration::FIRST,
            arcen_media::MediaStreamEpoch::new(1).expect("epoch"),
        );
        payload.extend_from_slice(&[0, 0, 0, 1, 0x26]);
        let produced = Produced {
            queued_at: Instant::now(),
            payload,
            keyframe: true,
            captured: 1,
            encoded: 1,
            took: Duration::from_millis(1),
            capture_wait: Duration::ZERO,
            encode_took: Duration::from_millis(1),
            monitor_id: Some(arcen_media::SessionMonitorId::new(1).expect("monitor")),
            served_pipeline: Some(arcen_protocol::messages::ServedPipelineMsg::new(
                arcen_protocol::messages::ServedStreamPipeline::Grading,
                "hardware",
                None,
            )),
            refine_before: Vec::new(),
        };
        let mut pending = None;

        let staged_update = stage_produced_frame(&priority_tx, produced, &mut pending)
            .await
            .expect("staged");
        assert_eq!(
            staged_update.as_ref().map(|message| &message.served),
            Some(&arcen_protocol::messages::ServedStreamPipeline::Grading)
        );

        let message = priority.try_recv().expect("served truth queued first");
        let Message::Text(text) = message else {
            panic!("served truth is a JSON control message");
        };
        let served: arcen_protocol::messages::ServedPipelineMsg =
            serde_json::from_str(&text).expect("served pipeline parses");
        assert_eq!(
            served.served,
            arcen_protocol::messages::ServedStreamPipeline::Grading
        );
        let pending = pending.expect("region frame staged after truth");
        let header = arcen_protocol::wire::decode_video_header(&pending.payload)
            .expect("region header parses");
        assert_eq!(header.frame_type, FrameType::RegionVideoH265);
        assert!(pending.served_pipeline.is_none());
    }

    #[tokio::test]
    async fn every_frame_written_is_counted_where_the_session_can_read_it() {
        let (writer, mut written) = tokio::sync::mpsc::channel::<Message>(4);
        let mut stats = StreamStats::default();
        let sent_frames = arcen_telemetry::SentFrames::default();
        let session_view = sent_frames.clone();
        let mut timing = [Duration::ZERO; 6];
        for _ in 0..3 {
            let permit = writer.reserve().await.expect("writer open");
            let [queue, send, capture_wait, encode, frame, worst] = &mut timing;
            send_frame(
                permit,
                Produced {
                    queued_at: Instant::now(),
                    payload: vec![0, 0, 0, 1, 0x26],
                    keyframe: false,
                    captured: 1,
                    encoded: 1,
                    took: Duration::from_millis(1),
                    capture_wait: Duration::ZERO,
                    encode_took: Duration::from_millis(1),
                    monitor_id: None,
                    served_pipeline: None,
                    refine_before: Vec::new(),
                },
                &mut stats,
                &sent_frames,
                Accumulators {
                    total_queue: queue,
                    total_send: send,
                    total_capture_wait: capture_wait,
                    total_encode: encode,
                    total_frame: frame,
                    worst_frame: worst,
                },
            );
            assert!(written.try_recv().is_ok());
        }
        assert_eq!(stats.frames_sent, 3);
        // The stream, its statistics and its tally handle gone, as when the
        // desk watch drops a session's stream.
        drop((stats, sent_frames));
        assert_eq!(session_view.count(), 3);
    }

    #[test]
    fn multi_rate_marks_report_peak_region_delivery() {
        let first = arcen_media::SessionMonitorId::new(1).expect("monitor");
        let second = arcen_media::SessionMonitorId::new(2).expect("monitor");
        let mut marks = MultiRateMarks::default();
        let mut monitor_bytes = std::collections::BTreeMap::new();
        account_monitor_bytes(&mut monitor_bytes, Some(first), 1_000);
        account_monitor_bytes(&mut monitor_bytes, Some(second), 2_000);
        marks.update(3_000, 2, Duration::from_millis(4), &monitor_bytes);

        account_monitor_bytes(&mut monitor_bytes, Some(first), 500);
        account_monitor_bytes(&mut monitor_bytes, Some(second), 3_000);
        assert_eq!(marks.peak_monitor_delta(&monitor_bytes), 3_000);
    }

    #[test]
    fn multi_rate_target_clamps_to_each_region_ceiling() {
        assert_eq!(
            arcen_media::video::clamp_live_bitrate_target(500_000_000, 250_000_000),
            250_000_000
        );
        assert_eq!(
            arcen_media::video::clamp_live_bitrate_target(4_000_000, 8_000_000),
            4_000_000
        );
    }

    fn assert_live_target_can_rise_above_start(
        served: arcen_protocol::messages::ServedStreamPipeline,
        capture: CaptureConfig,
    ) {
        let (encoder_start, encoder_max) =
            operational_encoder_bitrate_bounds_for_capture(Some(&served), capture);
        let (live_start, live_max) =
            operational_live_bitrate_bounds_for_capture(Some(&served), capture);
        assert_eq!(encoder_start, live_start);
        assert!(
            live_max > live_start,
            "{served:?} live ceiling must allow rate-control growth"
        );
        assert_eq!(
            arcen_media::video::clamp_live_bitrate_target(live_max, live_max),
            live_max
        );
        assert_eq!(
            arcen_media::video::clamp_live_bitrate_target(live_max, encoder_max),
            encoder_max,
            "this assertion documents the old bug: native encoder max is not the live ceiling"
        );
    }

    #[test]
    fn auto_speed_and_software_multi_region_live_targets_can_rise_above_start() {
        assert_live_target_can_rise_above_start(
            arcen_protocol::messages::ServedStreamPipeline::Auto,
            CaptureConfig::sdr(1, 3840, 2160, 30),
        );
        assert_live_target_can_rise_above_start(
            arcen_protocol::messages::ServedStreamPipeline::Speed,
            CaptureConfig::sdr(1, 1920, 1080, 60),
        );
        assert_live_target_can_rise_above_start(
            arcen_protocol::messages::ServedStreamPipeline::Software,
            CaptureConfig::sdr(1, 1920, 1080, 30),
        );
    }

    #[test]
    fn grading_and_hdr_live_ceilings_match_native_encoder_ceilings() {
        for (served, capture) in [
            (
                arcen_protocol::messages::ServedStreamPipeline::Grading,
                CaptureConfig::grading(1, 3840, 2160, 30),
            ),
            (
                arcen_protocol::messages::ServedStreamPipeline::Hdr,
                CaptureConfig::hdr(1, 3840, 2160, 30),
            ),
        ] {
            let (_, native_max) =
                operational_encoder_bitrate_bounds_for_capture(Some(&served), capture);
            let (_, live_max) = operational_live_bitrate_bounds_for_capture(Some(&served), capture);
            assert_eq!(
                live_max, native_max,
                "{served:?} live target stays within VT DataRateLimits"
            );
        }
    }

    #[test]
    fn multi_region_encoder_bounds_follow_served_pipeline() {
        let capture = CaptureConfig::grading(1, 3840, 2160, 30);
        let served = arcen_protocol::messages::ServedStreamPipeline::Grading;
        let (start, max) = operational_encoder_bitrate_bounds_for_capture(Some(&served), capture);
        assert_eq!(
            (start as u32, max as u32),
            arcen_media::video::pipeline_contract(arcen_media::video::PipelineId::Grading)
                .encoder_bitrate_bounds(
                    3840,
                    2160,
                    30,
                    capture.pixel_format.chroma(),
                    capture.pixel_format.bit_depth(),
                )
        );
        assert!(max > start, "Grading carries a VideoToolbox ceiling");
    }

    #[test]
    fn exact_request_matching_auto_shape_stays_custom_after_encoder_init() {
        let capture = CaptureConfig::sdr(1, 1920, 1080, 30);
        let message = served_pipeline_msg_for_backend(
            None,
            EncoderCodec::H264,
            capture,
            arcen_media::video::MotionPriority::Detail,
            Some(arcen_media::video::AcceleratorClass::Hardware),
        );
        assert_eq!(
            message.served,
            arcen_protocol::messages::ServedStreamPipeline::Custom,
            "an exact/custom request must not become Auto only because its shape matches Auto"
        );
    }

    #[test]
    fn exact_request_matching_grading_shape_stays_custom_after_encoder_init() {
        let capture = CaptureConfig::grading(1, 1920, 1080, 30);
        let message = served_pipeline_msg_for_backend(
            None,
            EncoderCodec::Hevc,
            capture,
            arcen_media::video::MotionPriority::Detail,
            Some(arcen_media::video::AcceleratorClass::Hardware),
        );
        assert_eq!(
            message.served,
            arcen_protocol::messages::ServedStreamPipeline::Custom,
            "an exact/custom request must not become Grading only because its shape matches Grading"
        );
    }

    #[test]
    fn macos_operational_bounds_follow_served_pipeline_truth() {
        let grading_shape = (
            3840,
            2160,
            30,
            arcen_media::ChromaSubsampling::Yuv444,
            arcen_media::BitDepth::Ten,
        );
        assert_eq!(
            arcen_media::video::operational_bitrate_bounds(
                Some(&arcen_protocol::messages::ServedStreamPipeline::Grading),
                grading_shape.0,
                grading_shape.1,
                grading_shape.2,
                grading_shape.3,
                grading_shape.4,
            ),
            arcen_media::video::pipeline_contract(arcen_media::video::PipelineId::Grading)
                .bitrate_bounds(
                    grading_shape.0,
                    grading_shape.1,
                    grading_shape.2,
                    grading_shape.3,
                    grading_shape.4,
                ),
            "an HDR request served as Grading must run the Grading contract"
        );

        let exact_shape = (
            1920,
            1080,
            60,
            arcen_media::ChromaSubsampling::Yuv420,
            arcen_media::BitDepth::Eight,
        );
        assert_eq!(
            arcen_media::video::operational_bitrate_bounds(
                Some(&arcen_protocol::messages::ServedStreamPipeline::Custom),
                exact_shape.0,
                exact_shape.1,
                exact_shape.2,
                exact_shape.3,
                exact_shape.4,
            ),
            (
                arcen_media::video::link_capped_average_bitrate_bps(
                    exact_shape.0,
                    exact_shape.1,
                    exact_shape.2,
                    exact_shape.3,
                    exact_shape.4,
                ),
                arcen_media::video::average_bitrate_bps(
                    exact_shape.0,
                    exact_shape.1,
                    exact_shape.2,
                    exact_shape.3,
                    exact_shape.4,
                ),
            ),
            "Exact/custom macOS sessions keep the legacy bounds"
        );

        assert_eq!(
            arcen_media::video::operational_bitrate_bounds(
                Some(&arcen_protocol::messages::ServedStreamPipeline::Software),
                exact_shape.0,
                exact_shape.1,
                30,
                exact_shape.3,
                exact_shape.4,
            ),
            arcen_media::video::pipeline_contract(arcen_media::video::PipelineId::Software)
                .bitrate_bounds(
                    exact_shape.0,
                    exact_shape.1,
                    30,
                    exact_shape.3,
                    exact_shape.4
                ),
            "software fallback uses the Software contract"
        );
    }

    #[test]
    fn actual_software_encoder_readback_changes_start_bitrate_before_first_frame() {
        let capture = CaptureConfig::sdr(1, 1920, 1080, 30);
        let provisional = operational_start_bps_for_capture(
            &arcen_protocol::messages::ServedStreamPipeline::Auto,
            capture,
        );
        let authoritative = served_pipeline_msg_for_backend(
            Some(arcen_media::video::PipelineId::Auto),
            EncoderCodec::H264,
            capture,
            arcen_media::video::MotionPriority::Detail,
            Some(arcen_media::video::AcceleratorClass::Software),
        );
        assert_eq!(
            authoritative.served,
            arcen_protocol::messages::ServedStreamPipeline::Software
        );
        let actual = operational_start_bps_for_capture(&authoritative.served, capture);
        assert_eq!(
            actual,
            u64::from(
                arcen_media::video::pipeline_contract(arcen_media::video::PipelineId::Software)
                    .bitrate_bounds(
                        1920,
                        1080,
                        30,
                        arcen_media::ChromaSubsampling::Yuv420,
                        arcen_media::BitDepth::Eight,
                    )
                    .0
            )
        );
        assert_ne!(
            actual, provisional,
            "the encoder and controller must leave the provisional Auto start when read-back says software"
        );
    }

    #[test]
    fn multi_monitor_aggregate_software_uses_software_start_for_every_region() {
        let capture = CaptureConfig::sdr(1, 2560, 1440, 60);
        let aggregate = arcen_media::video::aggregate_encoder_backend([
            Some(arcen_media::video::AcceleratorClass::Hardware),
            Some(arcen_media::video::AcceleratorClass::Software),
        ]);
        let message = served_pipeline_msg_for_backend(
            Some(arcen_media::video::PipelineId::Speed),
            EncoderCodec::H264,
            capture,
            arcen_media::video::MotionPriority::Motion,
            aggregate,
        );
        assert_eq!(
            message.served,
            arcen_protocol::messages::ServedStreamPipeline::Software
        );
        assert_eq!(
            operational_start_bps_for_capture(&message.served, capture),
            u64::from(
                arcen_media::video::pipeline_contract(arcen_media::video::PipelineId::Software)
                    .bitrate_bounds(
                        2560,
                        1440,
                        60,
                        arcen_media::ChromaSubsampling::Yuv420,
                        arcen_media::BitDepth::Eight,
                    )
                    .0
            ),
            "multi-monitor region encoders must use the aggregate served contract"
        );
    }

    use super::*;
    use arcen_protocol::wire::{BitDepth, ChromaSubsampling, FrameType, VideoCodec};
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing_subscriber::Layer;
    use tracing_subscriber::layer::Context;
    use tracing_subscriber::prelude::*;

    #[derive(Default)]
    struct CollectSink {
        messages: Vec<Message>,
    }

    impl futures_util::Sink<Message> for CollectSink {
        type Error = std::io::Error;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn start_send(
            mut self: std::pin::Pin<&mut Self>,
            message: Message,
        ) -> Result<(), Self::Error> {
            self.messages.push(message);
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[derive(Default)]
    struct HealthRecord {
        capture_wait: Option<f64>,
        encode: Option<f64>,
        send: Option<f64>,
        max_frame: Option<f64>,
        raw_superseded: Option<u64>,
    }

    struct HealthVisitor<'a>(&'a mut HealthRecord);

    impl Visit for HealthVisitor<'_> {
        fn record_f64(&mut self, field: &Field, value: f64) {
            match field.name() {
                "mean_capture_wait_ms" => self.0.capture_wait = Some(value),
                "mean_encode_ms" => self.0.encode = Some(value),
                "mean_send_ms" => self.0.send = Some(value),
                "max_frame_ms" => self.0.max_frame = Some(value),
                _ => {}
            }
        }

        fn record_u64(&mut self, field: &Field, value: u64) {
            if field.name() == "raw_frames_superseded" {
                self.0.raw_superseded = Some(value);
            }
        }

        fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
    }

    struct HealthLayer {
        records: Arc<Mutex<Vec<HealthRecord>>>,
    }

    impl<S> Layer<S> for HealthLayer
    where
        S: tracing::Subscriber,
    {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            if event.metadata().target() != arcen_telemetry::names::target::MEDIA {
                return;
            }
            let mut record = HealthRecord::default();
            event.record(&mut HealthVisitor(&mut record));
            if record.encode.is_some() {
                self.records.lock().expect("records lock").push(record);
            }
        }
    }

    fn unit(keyframe: bool) -> EncodedAccessUnit {
        EncodedAccessUnit {
            bytes: vec![0, 0, 0, 1, 0x26],
            keyframe,
            pts: 0,
            timescale: 60,
        }
    }

    #[tokio::test]
    async fn clipboard_sender_emits_only_one_wire_message_per_turn() {
        let bytes = vec![b'z'; arcen_protocol::CHUNK_BYTES + 1];
        let negotiation = arcen_media::clipboard::ClipboardNegotiation::resolve(
            arcen_media::clipboard::ClipboardPolicy::default(),
            true,
            arcen_media::clipboard::ClipboardRequest {
                protocol_version: arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION,
                text: arcen_media::clipboard::ClipboardDirections::both(),
                image: arcen_media::clipboard::ClipboardDirections::both(),
            },
        )
        .expect("negotiation");
        let outbox = std::sync::Arc::new(arcen_media::clipboard::relay::SharedOutbox::new());
        let item = arcen_media::clipboard::relay::ClipboardItem::checked(
            negotiation,
            arcen_media::clipboard::ClipboardFlow::HostToClient,
            1,
            arcen_media::clipboard::ClipboardKind::TextUtf8,
            bytes,
            false,
        )
        .expect("item");
        let _ = outbox.offer(item);
        let mut sender = ClipboardSender {
            outbox: Some(outbox),
        };
        // Collected from the writer queue rather than a sink: the clipboard
        // sender hands messages to the writer now, like everything else that
        // used to write for itself.
        let (writer, mut queue) = tokio::sync::mpsc::channel::<Message>(8);

        sender.send_one(&writer).await.expect("offer send");
        let offer = queue.try_recv().expect("an offer was queued");
        assert!(offer.is_text());
        assert!(sender.has_work());

        sender.send_one(&writer).await.expect("first chunk send");
        let chunk = queue.try_recv().expect("a chunk was queued");
        assert!(chunk.is_binary());
        assert!(sender.has_work());
    }

    #[test]
    fn capture_stop_is_terminal_not_idle() {
        use arcen_session::console_session::stream_end::{
            SCREEN_CAPTURE_KIT_ERROR_DOMAIN, StreamEndCause,
        };
        let stop = |code| {
            CaptureError::StreamStopped(crate::capture::StreamStop {
                description: "stopped".to_owned(),
                domain: SCREEN_CAPTURE_KIT_ERROR_DOMAIN.to_owned(),
                code,
            })
        };
        let error =
            classify_capture_wait(stop(-3817), true, Duration::ZERO, Duration::from_secs(10))
                .expect_err("a native stop must end the stream");
        assert!(matches!(
            error,
            StreamError::Capture(CaptureError::StreamStopped(_))
        ));
        // A person's Stop Sharing is named as such, not as a capture failure.
        assert_eq!(error.end_cause(), StreamEndCause::CaptureStopped);
        // The system's own stop is a capture failure, as before.
        let error =
            classify_capture_wait(stop(-3821), true, Duration::ZERO, Duration::from_secs(10))
                .expect_err("a native stop must end the stream");
        assert_eq!(error.end_cause(), StreamEndCause::MediaFailed);
        assert_eq!(
            StreamError::Capture(CaptureError::StreamEnded).end_cause(),
            StreamEndCause::MediaFailed
        );
        // A created display that capture found mirrored is named (#842).
        assert_eq!(
            StreamError::Capture(CaptureError::DisplayMirrored {
                display_id: 20,
                master: 3
            })
            .end_cause(),
            StreamEndCause::DisplayMirrored
        );
        assert_eq!(
            StreamError::Capture(CaptureError::DisplayNotFound(20)).end_cause(),
            StreamEndCause::MediaFailed
        );
        assert_eq!(
            StreamError::PeerGone("reset".to_owned()).end_cause(),
            StreamEndCause::PeerGone
        );
    }

    #[test]
    fn first_frame_wait_is_bounded_but_later_idle_is_allowed() {
        let limit = Duration::from_millis(50);
        let first = classify_capture_wait(CaptureError::FrameTimeout, false, limit, limit)
            .expect_err("a capture that never proves an image must fail");
        assert!(matches!(
            first,
            StreamError::Capture(CaptureError::FirstFrameTimeout)
        ));

        assert_eq!(
            classify_capture_wait(
                CaptureError::FrameTimeout,
                true,
                Duration::from_secs(60),
                limit,
            )
            .expect("a proven still desktop stays connected"),
            CaptureWait::IdleAfterFirstFrame,
        );
    }

    #[tokio::test]
    async fn post_handshake_writes_have_a_progress_deadline() {
        struct PendingSink;
        impl futures_util::Sink<Message> for PendingSink {
            type Error = std::io::Error;
            fn poll_ready(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Pending
            }
            fn start_send(self: std::pin::Pin<&mut Self>, _: Message) -> Result<(), Self::Error> {
                unreachable!("poll_ready never permits a send")
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_close(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
        }

        let mut sink = PendingSink;
        let started = Instant::now();
        let error = send_message_with_timeout(
            &mut sink,
            Message::Text("health_pong".to_owned()),
            Duration::from_millis(5),
        )
        .await
        .expect_err("a peer that stops reading must not hold the session");
        assert!(matches!(error, StreamError::WriteTimeout));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn wedged_producer_teardown_returns_under_its_deadline() {
        let cancelled = ProducerCancel::new();
        let (_tx, mut rx) = tokio::sync::mpsc::channel(1);
        let producer = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(60));
            Ok(())
        });

        let started = Instant::now();
        let error = shutdown_producer_with_timeout(
            &cancelled,
            &mut rx,
            producer,
            Duration::from_millis(20),
        )
        .await
        .expect_err("a wedged native encoder must not hang async teardown");
        assert!(matches!(error, StreamError::Encode(_)));
        assert!(cancelled.is_cancelled());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn dropping_a_producer_cancel_token_requests_shutdown() {
        let token = ProducerCancel::new();
        let shared = token.token();
        assert!(!token.is_cancelled());
        drop(token);
        assert!(shared.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn health_diagnostics_emit_live_stage_latency() {
        let records = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(HealthLayer {
            records: Arc::clone(&records),
        });
        let mut stats = StreamStats {
            frames_captured: 2,
            raw_frames_superseded: 3,
            frames_encoded: 2,
            frames_sent: 2,
            bytes_sent: 128,
            ..Default::default()
        };

        assert!(stats.mean_encode_ms.abs() < f64::EPSILON);
        finalize_timings(
            &mut stats,
            Duration::from_secs(1),
            Timings {
                total_queue: Duration::from_millis(30),
                total_frame: Duration::from_millis(60),
                worst_frame: Duration::from_millis(35),
                total_send: Duration::from_millis(10),
                total_capture_wait: Duration::from_millis(20),
                total_encode: Duration::from_millis(40),
            },
        );

        tracing::subscriber::with_default(subscriber, || emit_health_diagnostics(2, &stats));
        let records = records.lock().expect("records lock");
        let record = records.first().expect("health diagnostic record");
        assert_eq!(record.raw_superseded, Some(3));
        assert_eq!(record.capture_wait, Some(10.0));
        assert_eq!(record.encode, Some(20.0));
        assert_eq!(record.send, Some(5.0));
        assert_eq!(record.max_frame, Some(35.0));
    }

    #[test]
    fn a_health_snapshot_reports_the_committed_state_per_display() {
        let field = |fields: &arcen_telemetry::StructuredFields, key: &str| {
            fields.as_map().get(key).cloned()
        };
        let string = |text: &str| Some(arcen_telemetry::FieldValue::String(text.to_owned()));
        let integer = |value: i64| Some(arcen_telemetry::FieldValue::Integer(value));
        // Two displays at 30 fps that sent nothing this window: the window
        // is critical, but no `HEALTH_CRITICAL` committed it (#463).
        let stalled = SnapshotFacts {
            rates: arcen_telemetry::SnapshotRates {
                sent_frames: 0,
                sent_fps: 0,
                offered_fps: 0,
            },
            fps_content: None,
            fps_target: 60,
            committed: CommittedHealth {
                state: Some(arcen_telemetry::HealthState::Ok),
                cause: None,
                window: Some(arcen_telemetry::HealthState::Critical),
                outputs: 2,
            },
        };
        let fields = health_snapshot_fields(&stalled).expect("declared fields");
        assert_eq!(field(&fields, "overall_state"), string("ok"));
        assert_eq!(field(&fields, "window_state"), string("critical"));
        assert_eq!(field(&fields, "fps_target"), integer(30));
        assert_eq!(field(&fields, "outputs"), integer(2));
        assert_eq!(field(&fields, "dominant_cause"), None);
        let committed = SnapshotFacts {
            committed: CommittedHealth {
                state: Some(arcen_telemetry::HealthState::Critical),
                cause: Some("fps"),
                window: Some(arcen_telemetry::HealthState::Critical),
                outputs: 2,
            },
            ..stalled
        };
        let fields = health_snapshot_fields(&committed).expect("declared fields");
        assert_eq!(field(&fields, "overall_state"), string("critical"));
        assert_eq!(field(&fields, "dominant_cause"), string("fps"));
        arcen_telemetry::ValidatedLifecycleEvent::new(
            arcen_telemetry::LifecycleEventKind::HealthSnapshot,
            arcen_telemetry::CorrelationId::new("0123456789abcdef").expect("correlation"),
            fields,
        )
        .expect("the closed schema accepts the snapshot");
    }

    #[test]
    fn a_session_missing_its_contract_is_not_reported_as_healthy() {
        let rates = |sent_fps: u32, offered_fps| arcen_telemetry::SnapshotRates {
            sent_frames: u64::from(sent_fps) * 5,
            sent_fps,
            offered_fps,
        };
        assert_eq!(health_verdict(rates(60, 60), Some(60), 60), "ok");
        // Content changing at sixty with four sent is a host falling behind.
        assert_eq!(health_verdict(rates(4, 60), Some(60), 60), "critical");
        assert_eq!(health_verdict(rates(50, 60), Some(60), 60), "degraded");
        // A still desktop: nine sent, eight changed, target thirty.
        assert_eq!(health_verdict(rates(9, 8), Some(8), 30), "ok");
        // Nothing changed at all, only keepalives.
        assert_eq!(health_verdict(rates(1, 0), Some(0), 30), "ok");
        // Not even the keepalive went out: a stall, however still the screen.
        assert_eq!(health_verdict(rates(0, 0), Some(0), 30), "critical");
        // No contract to miss.
        assert_eq!(health_verdict(rates(0, 0), Some(0), 0), "unavailable");
    }

    /// One health window's verdict from cumulative counters, as the
    /// snapshot tick computes it.
    fn window_verdict(
        stats: &StreamStats,
        idle: &mut IdleEvidence,
        fps_target: u32,
    ) -> &'static str {
        let mut cadence = arcen_telemetry::SnapshotCadence::new();
        let rates = cadence
            .due_rates(
                Duration::from_secs(5),
                stats.frames_sent,
                frames_offered(stats),
            )
            .expect("window due");
        let fps_content = idle
            .proven(&stats.source_reports)
            .then_some(rates.offered_fps);
        health_verdict(rates, fps_content, fps_target)
    }

    /// How many of `arrivals` a Detail stream skips, paced as the encode
    /// loop paces it.
    fn detail_skips(arrivals_ms: &[f64], detail_fps: u32, capture_fps: u32) -> usize {
        let threshold = detail_skip_threshold(capture_fps, detail_fps);
        let mut last_sent: Option<f64> = None;
        let mut skipped = 0;
        for &arrival in arrivals_ms {
            let skip = last_sent.is_some_and(|previous| {
                detail_interval_skips(
                    Duration::from_secs_f64((arrival - previous) / 1_000.0),
                    threshold,
                )
            });
            if skip {
                skipped += 1;
            } else {
                last_sent = Some(arrival);
            }
        }
        skipped
    }

    /// Capture waits are never idle evidence: `ScreenCaptureKit` at 8 fps
    /// on a busy screen times them out as often as a still screen does.
    #[test]
    fn sck_at_eight_fps_on_a_busy_screen_is_not_excused() {
        let health = CaptureHealthCounters::default();
        let mut stats = StreamStats {
            frames_captured: 40,
            frames_sent: 40,
            ..StreamStats::default()
        };
        let counter = std::sync::atomic::AtomicU64::new(0);
        load_capture_counters(&mut stats, &counter, &counter, &counter, &health);
        assert_eq!(stats.frames_unchanged, 0);
        assert_eq!(
            window_verdict(&stats, &mut IdleEvidence::default(), 30),
            "critical"
        );
    }

    /// Each display's reports when it said still `counts` times and nothing
    /// else: old evidence only, no latch (the last buffer was not still).
    pub(super) fn unchanged(counts: &[u64]) -> Vec<arcen_telemetry::DamageSourceReports> {
        counts
            .iter()
            .map(|count| arcen_telemetry::DamageSourceReports {
                delivered: *count,
                unchanged: *count,
                last_still: false,
            })
            .collect()
    }

    /// A source that delivered `changed` frames, then `idle` `Idle` buffers.
    fn source(changed: u64, idle: u64) -> std::sync::Arc<crate::capture::SourceReports> {
        let source = std::sync::Arc::new(crate::capture::SourceReports::default());
        feed(&source, changed, idle);
        source
    }

    fn feed(source: &crate::capture::SourceReports, changed: u64, idle: u64) {
        for _ in 0..changed {
            source.record(false, false);
        }
        for _ in 0..idle {
            source.record(true, true);
        }
    }

    /// The truly still desktop: `ScreenCaptureKit` hands over only
    /// `SCFrameStatus::Idle` buffers, and the host sends its keepalives.
    #[test]
    fn an_idle_desktop_of_idle_status_buffers_is_ok() {
        let health = CaptureHealthCounters::default();
        health.register_sources(vec![source(0, 150)]);
        let mut stats = StreamStats {
            frames_sent: 5,
            ..StreamStats::default()
        };
        let counter = std::sync::atomic::AtomicU64::new(0);
        load_capture_counters(&mut stats, &counter, &counter, &counter, &health);
        assert_eq!(stats.frames_unchanged, 150);
        assert_eq!(
            window_verdict(&stats, &mut IdleEvidence::default(), 30),
            "ok"
        );
    }

    /// One still display says nothing about another falling behind: a
    /// multi-display window proves the content rate only when every display
    /// showed unchanged evidence in it.
    #[test]
    fn every_display_must_show_idle_evidence() {
        let still = source(0, 0);
        let busy = source(0, 0);
        let health = CaptureHealthCounters::default();
        health.register_sources(vec![
            std::sync::Arc::clone(&still),
            std::sync::Arc::clone(&busy),
        ]);
        let mut idle = IdleEvidence::default();
        feed(&still, 0, 30);
        feed(&busy, 40, 0);
        let unchanged = |health: &CaptureHealthCounters| {
            health
                .reports_per_display()
                .iter()
                .map(|display| display.unchanged)
                .collect::<Vec<_>>()
        };
        assert_eq!(unchanged(&health), vec![30, 0]);
        assert!(!idle.proven(&health.reports_per_display()));
        // A busy two-display session where only the first display is still:
        // judged against the target, so the second display's shortfall shows.
        let mut stats = StreamStats {
            frames_captured: 80,
            frames_sent: 80,
            ..StreamStats::default()
        };
        let counter = std::sync::atomic::AtomicU64::new(0);
        feed(&still, 0, 30);
        feed(&busy, 40, 0);
        load_capture_counters(&mut stats, &counter, &counter, &counter, &health);
        assert_eq!(window_verdict(&stats, &mut idle.clone(), 60), "critical");
        // Both displays still in the next window: proven.
        feed(&still, 0, 30);
        feed(&busy, 0, 5);
        assert!(idle.proven(&health.reports_per_display()));
        // Keel's skips only count for the single-display loop.
        health
            .keel_unchanged
            .store(7, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(unchanged(&health), vec![90, 5]);
        health.register_sources(vec![std::sync::Arc::clone(&still)]);
        assert_eq!(unchanged(&health), vec![97]);
    }

    /// #541: `ScreenCaptureKit` reports `Idle` once after the screen stops
    /// changing and then delivers nothing until it changes again (seen live
    /// on a still macOS desktop: a proven window about once a minute, when
    /// the menu-bar clock changed). Every window of that silence is a still
    /// desktop sending its keepalives, and is ok; a capture that goes silent
    /// in the middle of motion, or a window with no keepalive, is not.
    #[test]
    fn a_still_desktop_stays_ok_after_its_one_idle_report() {
        use arcen_protocol::messages::HealthStateMsg;
        let capture = source(0, 0);
        let health = CaptureHealthCounters::default();
        health.register_sources(vec![std::sync::Arc::clone(&capture)]);
        let mut reporter = super::HealthStatsReporter::new(
            super::EncoderCodec::Hevc,
            arcen_media::ChromaSubsampling::Yuv420,
            1920,
            1080,
            60,
            1,
        );
        let counter = std::sync::atomic::AtomicU64::new(0);
        let mut stats = StreamStats::default();
        let mut window = 0_u64;
        let mut next = |stats: &mut StreamStats, sent: u64, captured: u64| {
            window += 1;
            stats.frames_sent += sent;
            stats.frames_captured += captured;
            load_capture_counters(stats, &counter, &counter, &counter, &health);
            reporter
                .report(Duration::from_secs(window * 2), stats, None)
                .message
                .health_state
        };
        // Motion past the warm-up: SCK at the full rate, every frame sent.
        for _ in 0..6 {
            feed(&capture, 120, 0);
            next(&mut stats, 120, 120);
        }
        // The screen stops: one `Idle` buffer, then silence for a minute.
        feed(&capture, 0, 1);
        for _ in 0..30 {
            assert_eq!(next(&mut stats, 2, 0), Some(HealthStateMsg::Ok));
        }
        // A window with no keepalive at all is a stall, however still.
        assert_eq!(next(&mut stats, 0, 0), Some(HealthStateMsg::Critical));
        assert_eq!(next(&mut stats, 2, 0), Some(HealthStateMsg::Ok));
        // Motion again, and then the capture stops delivering mid-motion:
        // its last word was changed content, so the keepalives owe the
        // target.
        feed(&capture, 120, 0);
        next(&mut stats, 120, 120);
        next(&mut stats, 2, 0);
        assert_eq!(next(&mut stats, 2, 0), Some(HealthStateMsg::Critical));
    }

    /// #541 with two displays: one moving (no `Idle` evidence, sending
    /// nearly its whole rate) beside a still one on its keepalive. Each owes
    /// its own content, so the pair is ok; before, the still display made
    /// the whole session owe 120 and read 59 of it as critical.
    #[test]
    fn a_still_display_beside_a_moving_one_owes_only_its_keepalive() {
        use arcen_protocol::messages::HealthStateMsg;
        let first = arcen_media::SessionMonitorId::new(1).expect("id");
        let second = arcen_media::SessionMonitorId::new(2).expect("id");
        let moving = source(0, 0);
        let still = source(30, 1);
        let health = CaptureHealthCounters::default();
        health.register_sources(vec![
            std::sync::Arc::clone(&moving),
            std::sync::Arc::clone(&still),
        ]);
        let mut reporter = super::HealthStatsReporter::new(
            super::EncoderCodec::Hevc,
            arcen_media::ChromaSubsampling::Yuv420,
            1920,
            1080,
            60,
            2,
        )
        .with_outputs_fps_target(120)
        .with_display_rates(vec![(first, 60), (second, 60)]);
        let counter = std::sync::atomic::AtomicU64::new(0);
        let mut stats = StreamStats::default();
        let mut offered = [0_u64, 30];
        let mut sent = [0_u64, 30];
        for window in 1..=10_u64 {
            feed(&moving, 114, 0);
            offered[0] += 114;
            sent[0] += 114;
            sent[1] += 2;
            health.publish_offered(0, offered[0]);
            health.publish_offered(1, offered[1]);
            stats.sent_per_display = sent.to_vec();
            stats.frames_sent = sent.iter().sum();
            stats.frames_captured = offered.iter().sum();
            load_capture_counters(&mut stats, &counter, &counter, &counter, &health);
            let verdict = reporter
                .report(Duration::from_secs(window * 2), &stats, None)
                .message
                .health_state;
            if window >= 7 {
                assert_eq!(verdict, Some(HealthStateMsg::Ok), "window {window}");
            }
        }
        // The moving display stalls: SCK keeps delivering its changes, it
        // sends nothing. Critical, whatever the still one does.
        for window in 11..=12_u64 {
            feed(&moving, 114, 0);
            offered[0] += 114;
            sent[1] += 2;
            health.publish_offered(0, offered[0]);
            stats.sent_per_display = sent.to_vec();
            stats.frames_sent = sent.iter().sum();
            stats.frames_captured = offered.iter().sum();
            load_capture_counters(&mut stats, &counter, &counter, &counter, &health);
            let verdict = reporter
                .report(Duration::from_secs(window * 2), &stats, None)
                .message
                .health_state;
            assert_eq!(verdict, Some(HealthStateMsg::Critical), "window {window}");
        }
    }

    /// Back-pressure: the writer took ten frames a second while the screen
    /// changed thirty times. Paced from arrival, the frames that piled up
    /// behind a blocked send are superseded (content), not exempt skips.
    #[test]
    fn backpressure_ten_of_thirty_is_a_shortfall() {
        // A send that blocked for 100 ms: the next arrival is not early.
        assert!(!detail_interval_skips(
            Duration::from_millis(100),
            detail_skip_threshold(30, 30)
        ));
        let stats = StreamStats {
            frames_captured: 50,
            raw_frames_superseded: 100,
            frames_sent: 50,
            source_reports: unchanged(&[2]),
            ..StreamStats::default()
        };
        let verdict = window_verdict(&stats, &mut IdleEvidence::default(), 30);
        // 10 of 30 is a third of the expected rate: past degraded, critical.
        assert!(matches!(verdict, "degraded" | "critical"), "{verdict}");
        assert_eq!(verdict, "critical");
    }

    #[test]
    fn an_on_cadence_thirty_fps_stream_skips_nothing_and_is_ok() {
        // Thirty arrivals a second with a few milliseconds of jitter either way.
        let arrivals: Vec<f64> = (0_u8..30)
            .map(|frame| {
                f64::from(frame) * 1_000.0 / 30.0 + [0.0, 4.0, -4.0][usize::from(frame % 3)]
            })
            .collect();
        assert_eq!(detail_skips(&arrivals, 30, 30), 0);
        let stats = StreamStats {
            frames_captured: 150,
            frames_sent: 150,
            source_reports: unchanged(&[1]),
            ..StreamStats::default()
        };
        assert_eq!(
            window_verdict(&stats, &mut IdleEvidence::default(), 30),
            "ok"
        );
        // Capped to ten, the same arrivals send every third frame.
        assert_eq!(detail_skips(&arrivals, 10, 30), 20);
    }

    /// A cap the capture cadence cannot hit exactly sends the next rate below
    /// it, never the full rate: 24 of 30 sends 15 (every second frame), 12
    /// of 30 sends 10 (every third). Rounding the frame ratio to the nearest
    /// whole frame sent all 30 for any cap above 20.
    #[test]
    fn a_detail_cap_between_capture_steps_sends_the_step_below() {
        let arrivals: Vec<f64> = (0_u8..30)
            .map(|frame| {
                f64::from(frame) * 1_000.0 / 30.0 + [0.0, 4.0, -4.0][usize::from(frame % 3)]
            })
            .collect();
        assert_eq!(30 - detail_skips(&arrivals, 24, 30), 15);
        assert_eq!(30 - detail_skips(&arrivals, 12, 30), 10);
        assert_eq!(30 - detail_skips(&arrivals, 21, 30), 15);
        assert_eq!(30 - detail_skips(&arrivals, 15, 30), 15);
        assert_eq!(30 - detail_skips(&arrivals, 29, 30), 15);
    }

    /// Congestion that caps a Detail stream below a busy screen (30 -> 24):
    /// every interval skip is content that was not sent.
    #[test]
    fn a_detail_cap_below_a_busy_screen_is_a_shortfall() {
        let stats = StreamStats {
            frames_captured: 152,
            frames_suppressed: 2,
            frames_detail_skipped: 30,
            frames_sent: 120,
            source_reports: unchanged(&[2]),
            ..StreamStats::default()
        };
        assert_eq!(
            window_verdict(&stats, &mut IdleEvidence::default(), 30),
            "degraded"
        );
        let capped = StreamStats {
            frames_sent: 50,
            frames_detail_skipped: 100,
            ..stats
        };
        assert_eq!(
            window_verdict(&capped, &mut IdleEvidence::default(), 30),
            "critical"
        );
    }

    #[test]
    fn suppressed_still_frames_are_not_offered_content_but_shed_frames_are() {
        let stats = StreamStats {
            frames_captured: 100,
            frames_suppressed: 90,
            frames_dropped: 3,
            raw_frames_superseded: 7,
            ..StreamStats::default()
        };
        assert_eq!(frames_offered(&stats), 20);
        let trailing = StreamStats {
            frames_captured: 10,
            frames_suppressed: 12,
            ..StreamStats::default()
        };
        assert_eq!(frames_offered(&trailing), 0);
    }

    #[tokio::test]
    async fn audio_sends_are_counted_as_they_succeed() {
        // A client that disappears mid-drain used to discard the whole batch,
        // so a session that had delivered audio recorded none of it.
        struct FailsAfter(usize, usize);
        impl futures_util::Sink<Message> for FailsAfter {
            type Error = std::io::Error;
            fn poll_ready(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn start_send(
                mut self: std::pin::Pin<&mut Self>,
                _: Message,
            ) -> Result<(), Self::Error> {
                if self.0 >= self.1 {
                    return Err(std::io::Error::other("peer gone"));
                }
                self.0 += 1;
                Ok(())
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_close(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
        }

        let mut sink = FailsAfter(0, 3);
        let mut clock = AudioTimeline::default();
        let mut sent = 0u64;
        let packets: Vec<Vec<i16>> = (0..5).map(|_| vec![0i16; 960]).collect();
        // Drive the same loop `send_audio` runs, against a sink that fails
        // partway, and assert the successes were committed.
        let mut result = Ok(());
        for packet in packets {
            let payload = encode_audio_packet(&packet, clock.next());
            if let Err(error) =
                futures_util::SinkExt::send(&mut sink, Message::Binary(payload)).await
            {
                result = Err(StreamError::PeerGone(error.to_string()));
                break;
            }
            sent += 1;
        }
        assert!(result.is_err(), "the sink was supposed to fail");
        assert_eq!(sent, 3, "the three delivered packets must still be counted");
    }

    #[test]
    fn a_close_frame_is_a_departure_and_a_vanished_connection_is_not() {
        let mut stats = StreamStats::default();
        let mut incoming =
            |message| handle_incoming(message, &mut stats, None, None, None, None, None, None);
        assert!(matches!(
            incoming(Some(Ok(Message::Close(None)))),
            Ok(Incoming::PeerLeft)
        ));
        let lost = incoming(None).err().expect("no close frame is a lost Deck");
        assert_eq!(
            lost.end_cause(),
            arcen_session::console_session::stream_end::StreamEndCause::PeerGone
        );
    }

    #[test]
    fn a_health_ping_is_answered_rather_than_parsed_as_input() {
        // Control messages fell through to the input parser, where they were
        // counted as unsupported and dropped. A Deck showing host health
        // showed nothing, and the count that would have revealed it is not in
        // the stream summary either.
        let mut stats = StreamStats::default();
        let request = serde_json::json!({
            "type": arcen_protocol::messages::HEALTH_PING,
            "timestamp_ms": 1_234_u64,
            "sequence": 7_u64,
        })
        .to_string();
        let Some(Incoming::HealthPing { reply, .. }) =
            handle_control(&request, &mut stats, None, None, None)
        else {
            panic!("a health_ping must be answered");
        };
        let response: arcen_protocol::messages::HealthPongMsg =
            serde_json::from_str(&reply).expect("the Deck must be able to parse this");
        assert_eq!(response.msg_type, arcen_protocol::messages::HEALTH_PONG);
        assert_eq!(response.ping_timestamp_ms, 1_234);
        assert_eq!(response.sequence, 7);
        assert_eq!(response.server_state, "streaming");
    }

    #[test]
    fn a_full_frame_request_is_counted_and_published_to_the_encoder() {
        let mut stats = StreamStats::default();
        let requests = std::sync::atomic::AtomicU64::new(0);
        let mut full_frame_requests =
            arcen_media::video::FullFrameRequestCoalescer::new(FULL_FRAME_KEYFRAME_GUARD);
        let request =
            serde_json::json!({ "type": arcen_protocol::messages::REQUEST_FULL_FRAME }).to_string();
        assert!(matches!(
            handle_control(
                &request,
                &mut stats,
                Some(&requests),
                Some(&mut full_frame_requests),
                None
            ),
            Some(Incoming::Continue)
        ));
        assert_eq!(stats.full_frame_requests, 1);
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the blocking encoder thread must see the request"
        );
        assert!(matches!(
            handle_control(
                &request,
                &mut stats,
                Some(&requests),
                Some(&mut full_frame_requests),
                None
            ),
            Some(Incoming::Continue)
        ));
        assert_eq!(stats.full_frame_requests, 2);
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "bursts should coalesce the same way Linux's IDR guard does"
        );
        if full_frame_requests
            .poll(Instant::now() + FULL_FRAME_KEYFRAME_GUARD)
            .deliver_now
        {
            requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        assert_eq!(requests.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    #[test]
    fn input_is_still_input() {
        // The dispatch must not swallow messages it does not recognise, or
        // every pointer move becomes an unhandled control message.
        let mut stats = StreamStats::default();
        let move_event = serde_json::json!({
            "type": "mouse_move",
            "x": 0.5, "y": 0.5,
            "sequence": 1, "timestamp_ns": 0,
        })
        .to_string();
        assert!(handle_control(&move_event, &mut stats, None, None, None).is_none());
    }

    #[test]
    fn microphone_frames_are_handled_or_refused_by_the_microphone() {
        // Every decoded disposition, a wrong generation included, counts as
        // handled; a frame the microphone refuses is the microphone's to
        // count, never the clipboard's; an implausible ordering jump stops
        // the microphone (and only the microphone).
        use crate::microphone_input::{
            MicrophoneSessionBinding, NativeMicrophoneDevice, PreparedMicrophone,
        };
        let frame = |sequence: u32, generation: u32| {
            let header =
                arcen_protocol::encode_microphone_header(arcen_protocol::MicrophoneHeader {
                    codec: arcen_protocol::AudioCodec::Pcm,
                    sequence,
                    timestamp_ms: (sequence - 1) * 20,
                    generation,
                })
                .unwrap();
            [
                header.as_slice(),
                &[0; arcen_protocol::MICROPHONE_PCM_BYTES],
            ]
            .concat()
        };
        let mut ingress = PreparedMicrophone::new(
            MicrophoneSessionBinding::new(7).unwrap(),
            arcen_media::audio::ResolvedMicrophoneStream {
                codec: Some(arcen_protocol::AudioCodec::Pcm),
                bitrate: arcen_media::audio::AudioBitrateTier::Off,
                generation: 7,
                reason: arcen_protocol::messages::MicrophoneStreamReason::Enabled,
            },
        )
        .unwrap()
        .attach(
            NativeMicrophoneDevice::scripted_for_test(Ok(()), Ok(())),
            arcen_telemetry::CorrelationId::new("test-session").unwrap(),
        );
        let mut stats = StreamStats::default();
        let mut malformed = frame(42, 7);
        malformed.pop();
        for bytes in [frame(1, 7), frame(41, 8), malformed] {
            assert!(matches!(
                handle_incoming(
                    Some(Ok(Message::Binary(bytes))),
                    &mut stats,
                    None,
                    Some(&mut ingress),
                    None,
                    None,
                    None,
                    None,
                ),
                Ok(Incoming::Continue)
            ));
        }
        assert!(matches!(
            handle_incoming(
                Some(Ok(Message::Binary(frame(40, 7)))),
                &mut stats,
                None,
                Some(&mut ingress),
                None,
                None,
                None,
                None,
            ),
            Ok(Incoming::StopMicrophone(
                arcen_protocol::messages::PierMicrophoneStop::Discontinuity
            ))
        ));
        assert_eq!(stats.clipboard_rejected, 0);
        assert_eq!(stats.unsupported_binary, 0);
        let microphone = ingress.take_interval_stats();
        assert_eq!(microphone.received_frames, 4);
        assert_eq!(microphone.accepted_frames, 1);
        assert_eq!(microphone.rejected_discontinuities, 1);
        assert_eq!(microphone.decoder_resets, 0);
        assert_eq!(microphone.wrong_generation_frames, 1);
        assert_eq!(microphone.decoder_errors, 1);

        assert!(matches!(
            handle_incoming(
                Some(Ok(Message::Binary(frame(1, 7)))),
                &mut stats,
                None,
                None,
                None,
                None,
                None,
                None,
            ),
            Ok(Incoming::Continue)
        ));
        assert_eq!(stats.unsupported_binary, 1);
        assert_eq!(
            stats.last_unsupported_binary,
            Some(UnsupportedBinary::Microphone)
        );
        assert_eq!(stats.clipboard_rejected, 0);
    }

    #[test]
    fn a_mid_session_stop_tears_down_once_and_tells_the_deck() {
        let _records = crate::microphone_input::TEARDOWN_RECORD_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(mid_session_stop());
    }

    async fn mid_session_stop() {
        use crate::microphone_input::{
            MicrophoneDeviceError, MicrophoneIngressError, MicrophoneSessionBinding,
            NativeMicrophoneDevice, PreparedMicrophone,
        };
        let mut ingress = PreparedMicrophone::new(
            MicrophoneSessionBinding::new(7).unwrap(),
            arcen_media::audio::ResolvedMicrophoneStream {
                codec: Some(arcen_protocol::AudioCodec::Pcm),
                bitrate: arcen_media::audio::AudioBitrateTier::Off,
                generation: 7,
                reason: arcen_protocol::messages::MicrophoneStreamReason::Enabled,
            },
        )
        .unwrap()
        .attach(
            NativeMicrophoneDevice::scripted_for_test(
                Ok(()),
                Err(MicrophoneDeviceError::DeviceRemoved),
            ),
            arcen_telemetry::CorrelationId::new("test-session").unwrap(),
        );
        let (writer, mut sent) = tokio::sync::mpsc::channel(4);
        stop_microphone_mid_session(
            &writer,
            &mut ingress,
            arcen_protocol::messages::PierMicrophoneStop::Discontinuity,
        )
        .await
        .unwrap();
        assert!(!ingress.is_open());
        let Some(Message::Text(text)) = sent.recv().await else {
            panic!("the Deck is told with a text control message");
        };
        let result: arcen_protocol::messages::MicrophoneStreamResultMsg =
            serde_json::from_str(text.as_ref()).unwrap();
        assert!(!result.enabled);
        assert_eq!(
            result.reason,
            arcen_protocol::messages::MicrophoneStreamReason::CaptureFailure
        );
        // The session's end returns the first teardown's result without
        // touching the device again: a second native stop would find the
        // scripted worker gone and fail differently.
        let removed = Err(MicrophoneIngressError::Device(
            MicrophoneDeviceError::DeviceRemoved,
        ));
        assert_eq!(ingress.shutdown_wait("session_end").await, removed);
        assert_eq!(ingress.take_interval_stats().backend_failures, 1);
    }

    #[test]
    fn only_an_unverified_microphone_cleanup_ends_the_session() {
        use crate::microphone_input::{MicrophoneDeviceError, MicrophoneIngressError};
        assert!(unverified_microphone_cleanup(Ok(())).is_ok());
        for verified in [
            MicrophoneDeviceError::Timeout,
            MicrophoneDeviceError::DeviceRemoved,
        ] {
            assert!(
                unverified_microphone_cleanup(Err(MicrophoneIngressError::Device(verified)))
                    .is_ok()
            );
        }
        for unverified in [
            MicrophoneDeviceError::FatalCleanup,
            MicrophoneDeviceError::WorkerFailed,
        ] {
            assert!(matches!(
                unverified_microphone_cleanup(Err(MicrophoneIngressError::Device(unverified))),
                Err(StreamError::Protocol(_))
            ));
        }
    }

    #[test]
    fn the_deck_s_microphone_stop_reaches_the_session_loop() {
        let mut stats = StreamStats::default();
        let stop = serde_json::to_string(&arcen_protocol::messages::MicrophoneStreamStopMsg::new(
            7,
            arcen_protocol::messages::MicrophoneStreamReason::DisabledByClient,
        ))
        .unwrap();
        assert!(matches!(
            handle_control(&stop, &mut stats, None, None, None),
            Some(Incoming::ClientMicrophoneStop(Some(stop))) if stop.is_valid_for(Some(7))
        ));
        let malformed = r#"{"type":"microphone_stream_stop","generation":"seven"}"#;
        assert!(matches!(
            handle_control(malformed, &mut stats, None, None, None),
            Some(Incoming::ClientMicrophoneStop(None))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn the_microphone_clock_is_primed_and_skips_after_a_stall() {
        let started = tokio::time::Instant::now();
        let mut clock = microphone_playout_clock().await;
        clock.tick().await;
        assert_eq!(started.elapsed(), AUDIO_POLL);
        // A 100 ms stall yields one late tick, then the 20 ms grid again.
        tokio::time::advance(Duration::from_millis(100)).await;
        clock.tick().await;
        let late = tokio::time::Instant::now();
        clock.tick().await;
        assert!(tokio::time::Instant::now() - late >= Duration::from_millis(10));
    }

    #[test]
    fn the_relay_s_release_count_reaches_the_rate_loop() {
        let mut stats = StreamStats::default();
        let report =
            serde_json::to_string(&arcen_session::agent_relay::ServiceMessage::VideoReleased {
                session: 1,
                released: 3,
            })
            .expect("json");
        assert!(matches!(
            handle_control(&report, &mut stats, None, None, None),
            Some(Incoming::VideoReleased(3))
        ));
    }

    /// The agent reads a control message's type as the service's relay
    /// does: a repeated `type` or an array is no control message, so a Deck
    /// cannot get a forged release past the relay's check (#753 review).
    #[test]
    fn a_control_message_is_read_only_from_a_plain_object() {
        let mut stats = StreamStats::default();
        for forged in [
            r#"{"type":"health_ping","type":"video_released","session":1,"released":99}"#,
            r#"["video_released",1,99]"#,
            r#"{"type":"health_ping","type":"path_signal","session":1,"signal":{}}"#,
        ] {
            assert!(
                handle_control(forged, &mut stats, None, None, None).is_none(),
                "{forged}"
            );
        }
    }

    #[test]
    fn audio_packets_advance_by_their_own_duration_not_by_the_wall_clock() {
        // Anchored to the wire clock once, then advanced by exactly one packet
        // duration — the Linux Pier does the same. Stamping each packet with
        // the wall clock carries drain jitter into the presentation times, and
        // a player spacing audio by those timestamps reproduces it as audible
        // unevenness. The packets are 20 ms of sound whenever they were taken.
        let mut clock = AudioTimeline::default();
        let first = clock.next();
        let second = clock.next();
        let third = clock.next();
        let step = u32::from(arcen_media::audio::AUDIO_V1_FRAME_DURATION_MS);
        assert_eq!(second.wrapping_sub(first), step);
        assert_eq!(third.wrapping_sub(second), step);

        // The anchor is the wire clock, so audio and video share an origin.
        let now = arcen_protocol::wire::now_wire_timestamp_ms();
        assert!(
            now.wrapping_sub(first) < 5_000,
            "audio must start on the same clock the video headers use",
        );
    }

    #[test]
    fn a_stream_that_lost_its_client_still_reports_what_it_sent() {
        // Observed on the lab Mac: a session streamed for three and a half
        // minutes, the client was killed, and SESSION_END recorded
        // frames_sent = 0 with no latency summary at all. The count had been
        // hardcoded to zero on every error path because the error carried no
        // statistics, so the ordinary way a remote session ends looked
        // identical to one that never produced a picture.
        let stats = StreamStats {
            frames_sent: 6_142,
            bytes_sent: 90_210_048,
            ..Default::default()
        };
        let ended = StreamEnded {
            stats,
            error: StreamError::PeerGone("connection lost".to_owned()),
        };
        assert_eq!(ended.stats.frames_sent, 6_142);
        assert_eq!(ended.to_string(), "client gone: connection lost");
    }

    #[test]
    fn the_header_describes_the_codec_the_decoder_will_receive() {
        let hevc = header_for(
            &unit(false),
            EncoderCodec::Hevc,
            CapturePixelFormat::Nv12VideoRange,
            0,
        );
        assert_eq!(hevc[0], FrameType::VideoH265 as u8);
        assert_eq!(hevc[1], VideoCodec::H265 as u8);

        let h264 = header_for(
            &unit(false),
            EncoderCodec::H264,
            CapturePixelFormat::Nv12VideoRange,
            0,
        );
        assert_eq!(h264[0], FrameType::VideoH264 as u8);
        assert_eq!(h264[1], VideoCodec::H264 as u8);
    }

    #[test]
    fn keyframes_are_marked_so_a_client_knows_where_it_can_start() {
        let key = header_for(
            &unit(true),
            EncoderCodec::Hevc,
            CapturePixelFormat::Nv12VideoRange,
            0,
        );
        assert_eq!(
            key[3] & arcen_protocol::wire::VIDEO_KEYFRAME_FLAG,
            arcen_protocol::wire::VIDEO_KEYFRAME_FLAG
        );

        let inter = header_for(
            &unit(false),
            EncoderCodec::Hevc,
            CapturePixelFormat::Nv12VideoRange,
            0,
        );
        assert_eq!(inter[3] & arcen_protocol::wire::VIDEO_KEYFRAME_FLAG, 0);
    }

    #[test]
    fn chroma_and_depth_follow_the_captured_format() {
        // Getting this wrong hands a decoder the wrong picture shape, which is
        // worse than refusing the mode.
        let eight_bit = header_for(
            &unit(false),
            EncoderCodec::Hevc,
            CapturePixelFormat::Nv12VideoRange,
            0,
        );
        assert_eq!(eight_bit[2], ChromaSubsampling::Yuv420 as u8);

        let grading = header_for(
            &unit(false),
            EncoderCodec::Hevc,
            CapturePixelFormat::FourFourFourTenBit,
            0,
        );
        assert_eq!(grading[2], ChromaSubsampling::Yuv444 as u8);
        let decoded = arcen_protocol::wire::decode_video_header(&grading).expect("parses");
        assert_eq!(decoded.bit_depth(), Ok(BitDepth::Ten));
    }

    #[test]
    fn grading_headers_say_full_range_on_every_monitor() {
        // The Grading capture is xf44 and its SPS says full range; a header
        // saying limited would have the Deck expand codes that were never
        // compressed. Region headers are what every monitor of a multi-display
        // session carries, so they are checked as well as the legacy header.
        let capture = crate::capture::CaptureConfig::grading(1, 1920, 1080, 30);
        let legacy = header_for(&unit(true), EncoderCodec::Hevc, capture.pixel_format, 0);
        let region = region_header_for(
            &unit(true),
            EncoderCodec::Hevc,
            capture.pixel_format,
            0,
            arcen_media::SessionMonitorId::new(3).expect("monitor id"),
            arcen_media::TopologyGeneration::new(1).expect("generation"),
            arcen_media::MediaStreamEpoch::new(1).expect("epoch"),
        );
        for bytes in [legacy, region] {
            let decoded = arcen_protocol::wire::decode_video_header(&bytes).expect("parses");
            assert_eq!(decoded.chroma, ChromaSubsampling::Yuv444);
            assert_eq!(decoded.bit_depth(), Ok(BitDepth::Ten));
            assert_eq!(
                decoded.color_range(),
                arcen_protocol::wire::ColorRange::Full
            );
        }
        let fast = header_for(
            &unit(true),
            EncoderCodec::Hevc,
            CapturePixelFormat::Nv12VideoRange,
            0,
        );
        let decoded = arcen_protocol::wire::decode_video_header(&fast).expect("parses");
        assert_eq!(
            decoded.color_range(),
            arcen_protocol::wire::ColorRange::Limited
        );
    }

    #[test]
    fn a_header_round_trips_through_the_shared_decoder() {
        // The Deck decodes this, so a header it cannot read is a black window.
        let bytes = header_for(
            &unit(true),
            EncoderCodec::Hevc,
            CapturePixelFormat::FourFourFourTenBit,
            1234,
        );
        let decoded =
            arcen_protocol::wire::decode_video_header(&bytes).expect("the Deck must parse this");
        assert_eq!(decoded.frame_type, FrameType::VideoH265);
        assert_eq!(decoded.codec, VideoCodec::H265);
        assert_eq!(decoded.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(decoded.timestamp_ms, 1234);
        assert_eq!(decoded.monitor_id, 0);
    }

    #[test]
    fn region_headers_carry_nonzero_monitor_and_generation() {
        let bytes = region_header_for(
            &unit(true),
            EncoderCodec::Hevc,
            CapturePixelFormat::Nv12VideoRange,
            77,
            arcen_media::SessionMonitorId::new(2).expect("monitor"),
            arcen_media::TopologyGeneration::new(3).expect("generation"),
            arcen_media::MediaStreamEpoch::new(3).expect("epoch"),
        );
        let decoded =
            arcen_protocol::wire::decode_video_header(&bytes).expect("region header parses");
        assert_eq!(decoded.frame_type, FrameType::RegionVideoH265);
        assert_eq!(decoded.monitor_id, 2);
        assert_eq!(decoded.topology_generation, 3);
        assert_eq!(decoded.stream_epoch, 3);
    }

    #[test]
    fn the_header_is_the_legacy_single_monitor_size() {
        let bytes = header_for(
            &unit(false),
            EncoderCodec::Hevc,
            CapturePixelFormat::Nv12VideoRange,
            0,
        );
        assert_eq!(bytes.len(), arcen_protocol::wire::VIDEO_HEADER_SIZE);
    }
}

#[cfg(test)]
mod damage_policy_tests {
    use super::{KEEPALIVE, observe_damage};
    use crate::capture::{DamageRect, FrameDamage};
    use arcen_keel::{EmitMode, ExternalDamage, IdleCadence};
    use std::time::Duration;

    const WIDTH: usize = 1920;
    const HEIGHT: usize = 1080;

    fn fixture() -> (ExternalDamage, IdleCadence) {
        (
            ExternalDamage::new(WIDTH, HEIGHT).expect("grid"),
            IdleCadence::new(KEEPALIVE),
        )
    }

    fn settled(damage: &mut ExternalDamage, cadence: &mut IdleCadence) {
        // Get past the first frame, which is always owed.
        observe_damage(
            &FrameDamage::Rects(vec![DamageRect {
                x: 0,
                y: 0,
                width: 16,
                height: 16,
            }]),
            damage,
            cadence,
            WIDTH,
            HEIGHT,
        );
        assert_eq!(
            cadence.decision(false, Duration::ZERO),
            Some(EmitMode::FirstFrame)
        );
        cadence.on_submitted();
        damage.reset();
    }

    #[test]
    fn a_still_desktop_is_not_worth_encoding() {
        let (mut damage, mut cadence) = fixture();
        settled(&mut damage, &mut cadence);
        observe_damage(
            &FrameDamage::Rects(Vec::new()),
            &mut damage,
            &mut cadence,
            WIDTH,
            HEIGHT,
        );
        assert_eq!(cadence.decision(false, Duration::ZERO), None);
        assert_eq!(damage.summary().dirty_blocks, 0);
    }

    #[test]
    fn a_still_desktop_still_owes_a_keepalive() {
        let (mut damage, mut cadence) = fixture();
        settled(&mut damage, &mut cadence);
        observe_damage(
            &FrameDamage::Rects(Vec::new()),
            &mut damage,
            &mut cadence,
            WIDTH,
            HEIGHT,
        );
        assert_eq!(
            cadence.decision(false, KEEPALIVE),
            Some(EmitMode::Keepalive)
        );
    }

    #[test]
    fn unknown_damage_marks_the_whole_frame_and_counts_as_activity() {
        // Being told nothing must never read as "nothing changed".
        let (mut damage, mut cadence) = fixture();
        settled(&mut damage, &mut cadence);
        observe_damage(
            &FrameDamage::Unknown,
            &mut damage,
            &mut cadence,
            WIDTH,
            HEIGHT,
        );
        let summary = damage.summary();
        assert_eq!(summary.dirty_blocks, summary.total_blocks);
        assert_eq!(
            cadence.decision(false, Duration::ZERO),
            Some(EmitMode::Activity)
        );
    }

    #[test]
    fn a_changed_region_is_activity_covering_only_its_blocks() {
        let (mut damage, mut cadence) = fixture();
        settled(&mut damage, &mut cadence);
        observe_damage(
            &FrameDamage::Rects(vec![DamageRect {
                x: 0,
                y: 0,
                width: 32,
                height: 32,
            }]),
            &mut damage,
            &mut cadence,
            WIDTH,
            HEIGHT,
        );
        let summary = damage.summary();
        assert_eq!(summary.dirty_blocks, 4, "a 32x32 rect is four 16x16 blocks");
        assert!(summary.dirty_blocks < summary.total_blocks);
        assert_eq!(
            cadence.decision(false, Duration::ZERO),
            Some(EmitMode::Activity)
        );
    }

    #[test]
    fn damage_accumulates_across_frames_that_were_not_sent() {
        // A superseded frame's damage must survive it. Losing it would let the
        // next frame claim a region was clean when it never was.
        let (mut damage, mut cadence) = fixture();
        settled(&mut damage, &mut cadence);
        for x in [0_u32, 64, 128] {
            observe_damage(
                &FrameDamage::Rects(vec![DamageRect {
                    x,
                    y: 0,
                    width: 16,
                    height: 16,
                }]),
                &mut damage,
                &mut cadence,
                WIDTH,
                HEIGHT,
            );
        }
        assert_eq!(damage.summary().dirty_blocks, 3);
    }

    #[test]
    fn latest_handoff_merges_superseded_damage_into_clean_newer_frame() {
        let (mut damage, mut cadence) = fixture();
        settled(&mut damage, &mut cadence);
        let mut newer = FrameDamage::Rects(Vec::new());
        newer.merge_superseded(FrameDamage::Rects(vec![DamageRect {
            x: 64,
            y: 0,
            width: 16,
            height: 16,
        }]));
        observe_damage(&newer, &mut damage, &mut cadence, WIDTH, HEIGHT);
        assert_eq!(damage.summary().dirty_blocks, 1);
        assert_eq!(
            cadence.decision(false, Duration::ZERO),
            Some(EmitMode::Activity),
            "a clean newer frame carrying superseded damage must encode immediately"
        );
    }

    #[test]
    fn a_recovery_request_is_served_from_a_still_desktop() {
        // A Deck that cannot decode asks for a full frame, and a still desktop
        // is exactly when nothing else would produce one.
        let (mut damage, mut cadence) = fixture();
        settled(&mut damage, &mut cadence);
        observe_damage(
            &FrameDamage::Rects(Vec::new()),
            &mut damage,
            &mut cadence,
            WIDTH,
            HEIGHT,
        );
        assert_eq!(cadence.decision(true, Duration::ZERO), Some(EmitMode::Idr));
    }

    #[test]
    fn a_rectangle_beyond_the_surface_does_not_escape_the_grid() {
        let (mut damage, mut cadence) = fixture();
        settled(&mut damage, &mut cadence);
        observe_damage(
            &FrameDamage::Rects(vec![DamageRect {
                x: u32::MAX,
                y: u32::MAX,
                width: u32::MAX,
                height: u32::MAX,
            }]),
            &mut damage,
            &mut cadence,
            WIDTH,
            HEIGHT,
        );
        let summary = damage.summary();
        assert!(summary.dirty_blocks <= summary.total_blocks);
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod per_display_producer_tests {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use super::{
        CaptureHealthCounters, MonitorEncoder, MonitorFrames, MultiShared, Produced, StreamError,
        serve_monitors,
    };
    use crate::capture::CaptureError;
    use crate::encode::EncodedAccessUnit;

    #[derive(Clone, Copy)]
    enum Script {
        /// A frame on every call, about a millisecond apart.
        Busy,
        /// Nothing after its first frame: every wait times out.
        Idle,
        /// The stream is stopped after its first frame.
        StopsAfterFirst,
    }

    /// A display that always yields one frame first, then follows its script.
    struct ScriptedDisplay {
        script: Script,
        calls: AtomicU64,
    }

    impl ScriptedDisplay {
        const fn new(script: Script) -> Self {
            Self {
                script,
                calls: AtomicU64::new(0),
            }
        }
    }

    impl MonitorFrames for ScriptedDisplay {
        type Frame = u64;

        fn next_frame(&self, timeout: Duration) -> Result<u64, CaptureError> {
            let call = self.calls.fetch_add(1, Ordering::Relaxed);
            if call == 0 {
                return Ok(0);
            }
            match self.script {
                Script::Busy => {
                    std::thread::sleep(Duration::from_millis(1));
                    Ok(call)
                }
                Script::Idle => {
                    std::thread::sleep(timeout);
                    Err(CaptureError::FrameTimeout)
                }
                Script::StopsAfterFirst => {
                    Err(CaptureError::StreamStopped(crate::capture::StreamStop {
                        description: "display removed".to_owned(),
                        domain: "com.apple.ScreenCaptureKit.SCStreamErrorDomain".to_owned(),
                        code: -3815,
                    }))
                }
            }
        }

        fn dropped_frames(&self) -> u64 {
            0
        }
    }

    /// An encoder that takes two milliseconds, like a fast media engine.
    struct TimedEncoder {
        monitor: arcen_media::SessionMonitorId,
    }

    impl TimedEncoder {
        fn for_monitor(id: u16) -> Self {
            Self {
                monitor: arcen_media::SessionMonitorId::new(id).expect("monitor id"),
            }
        }
    }

    impl MonitorEncoder for TimedEncoder {
        type Frame = u64;

        fn admit(&mut self, frame: u64) -> u64 {
            frame
        }

        fn apply_rate(&mut self, _target_bps: u64) -> Result<bool, StreamError> {
            Ok(false)
        }

        fn encode(
            &mut self,
            _frame: &u64,
            force_keyframe: bool,
        ) -> Result<Option<EncodedAccessUnit>, StreamError> {
            std::thread::sleep(Duration::from_millis(2));
            Ok(Some(EncodedAccessUnit {
                bytes: vec![0, 0, 0, 1, 0x26],
                keyframe: force_keyframe,
                pts: 0,
                timescale: 60,
            }))
        }

        fn monitor_id(&self) -> arcen_media::SessionMonitorId {
            self.monitor
        }

        fn region_payload(&self, unit: &EncodedAccessUnit, _timestamp_ms: u32) -> Vec<u8> {
            unit.bytes.clone()
        }
    }

    struct Signals {
        cancelled: AtomicBool,
        keyframe_requests: AtomicU64,
        rate: AtomicU64,
        dropped: AtomicU64,
        health: CaptureHealthCounters,
    }

    impl Signals {
        fn new() -> Self {
            Self {
                cancelled: AtomicBool::new(false),
                keyframe_requests: AtomicU64::new(0),
                rate: AtomicU64::new(0),
                dropped: AtomicU64::new(0),
                health: CaptureHealthCounters::default(),
            }
        }

        fn shared<'a>(
            &'a self,
            frames: &'a tokio::sync::mpsc::Sender<Result<Produced, String>>,
            frame_timeout: Duration,
        ) -> MultiShared<'a> {
            MultiShared {
                frames,
                cancelled: &self.cancelled,
                stop: AtomicBool::new(false),
                keyframe_requests: &self.keyframe_requests,
                rate: &self.rate,
                dropped: &self.dropped,
                health: &self.health,
                frame_budget: None,
                sent: AtomicU64::new(0),
                total_captured: AtomicU64::new(0),
                total_encoded: AtomicU64::new(0),
                idle_waits: AtomicU64::new(0),
                served_pipeline: std::sync::Mutex::new(Some(
                    arcen_protocol::messages::ServedPipelineMsg::new(
                        arcen_protocol::messages::ServedStreamPipeline::Auto,
                        "hardware",
                        None,
                    ),
                )),
                served_pipeline_owed: AtomicBool::new(true),
                frame_timeout,
                first_frame_started: Instant::now(),
                first_frame_limit: Duration::from_secs(5),
            }
        }
    }

    fn drain(
        mut frames: tokio::sync::mpsc::Receiver<Result<Produced, String>>,
    ) -> std::thread::JoinHandle<Vec<Produced>> {
        std::thread::spawn(move || {
            let mut produced = Vec::new();
            while let Some(frame) = frames.blocking_recv() {
                produced.push(frame.expect("a produced frame"));
            }
            produced
        })
    }

    fn from_monitor(produced: &[Produced], id: u16) -> Vec<&Produced> {
        let id = arcen_media::SessionMonitorId::new(id).expect("monitor id");
        produced
            .iter()
            .filter(|frame| frame.monitor_id == Some(id))
            .collect()
    }

    #[test]
    fn an_idle_display_does_not_hold_back_a_busy_one() {
        // One loop over both displays waited out the idle display's timeout
        // before every frame of the busy one: with a 50 ms timeout that caps
        // the busy display at 20 fps, eight frames in this 400 ms window.
        let timeout = Duration::from_millis(50);
        let window = Duration::from_millis(400);
        let signals = Signals::new();
        let (frames_tx, frames_rx) = tokio::sync::mpsc::channel(4);
        let collected = drain(frames_rx);
        let shared = signals.shared(&frames_tx, timeout);
        let outcome = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(window / 2);
                signals.keyframe_requests.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(window / 2);
                signals.cancelled.store(true, Ordering::Relaxed);
            });
            serve_monitors(
                vec![
                    (
                        0,
                        ScriptedDisplay::new(Script::Idle),
                        TimedEncoder::for_monitor(1),
                    ),
                    (
                        1,
                        ScriptedDisplay::new(Script::Busy),
                        TimedEncoder::for_monitor(2),
                    ),
                ],
                &shared,
            )
        });
        drop(shared);
        drop(frames_tx);
        outcome.expect("a cancelled producer ends cleanly");
        let produced = collected.join().expect("drain");

        let busy = from_monitor(&produced, 2);
        assert!(
            busy.len() >= 30,
            "the busy display ran at the idle one's timeout: {} frames in {window:?}",
            busy.len()
        );
        // Keyframe requests and keepalives stay per display: the idle display
        // sent its first frame, then re-encoded it once as the requested
        // keyframe, and the busy display forced exactly one keyframe too.
        let idle = from_monitor(&produced, 1);
        assert_eq!(idle.len(), 2, "first frame, then the requested keyframe");
        assert!(!idle[0].keyframe && idle[1].keyframe);
        assert_eq!(busy.iter().filter(|frame| frame.keyframe).count(), 1);
        // The served pipeline truth rides on exactly the first message.
        assert!(produced[0].served_pipeline.is_some());
        assert_eq!(
            produced
                .iter()
                .filter(|frame| frame.served_pipeline.is_some())
                .count(),
            1
        );
        assert_eq!(signals.health.offered_per_display().len(), 2);
    }

    #[test]
    fn a_failing_display_ends_every_display_with_its_error() {
        let signals = Signals::new();
        let (frames_tx, frames_rx) = tokio::sync::mpsc::channel(4);
        let collected = drain(frames_rx);
        let shared = signals.shared(&frames_tx, Duration::from_millis(16));
        let started = Instant::now();
        let outcome = serve_monitors(
            vec![
                (
                    0,
                    ScriptedDisplay::new(Script::Busy),
                    TimedEncoder::for_monitor(1),
                ),
                (
                    1,
                    ScriptedDisplay::new(Script::StopsAfterFirst),
                    TimedEncoder::for_monitor(2),
                ),
            ],
            &shared,
        );
        let ended_after = started.elapsed();
        drop(shared);
        drop(frames_tx);
        collected.join().expect("drain");

        assert!(
            matches!(
                outcome,
                Err(StreamError::Capture(CaptureError::StreamStopped(_)))
            ),
            "the stopped display's error ends the producer: {outcome:?}"
        );
        assert!(
            ended_after < Duration::from_secs(2),
            "the busy display kept running for {ended_after:?}"
        );
    }
}

/// How fast the multi-display producer serves two real displays on this Mac.
///
/// Capture and encode only: no session, no client, no input. Ignored because
/// it needs two attached displays and Screen Recording consent. Run with
/// `cargo test -p arcen-pier-macos --lib real_display_rate -- --ignored --nocapture`.
#[cfg(test)]
#[allow(clippy::expect_used, clippy::cast_precision_loss)]
mod real_display_rate {
    use std::time::{Duration, Instant};

    use super::{MultiProducerConfig, RegionStreamPlan, spawn_multi_producer};
    use crate::capture::CaptureConfig;
    use crate::encode::EncoderCodec;

    #[test]
    #[ignore = "needs two displays and Screen Recording consent; run by hand"]
    fn two_displays_are_served_at_their_own_rates() {
        let displays = crate::displays::probe().expect("displays");
        if displays.len() < 2 {
            println!("skipped: {} display(s)", displays.len());
            return;
        }
        let window = Duration::from_secs(
            std::env::var("ARCEN_BENCH_SECS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(6),
        );
        let monitors: Vec<RegionStreamPlan> = displays
            .iter()
            .take(2)
            .enumerate()
            .map(|(index, display)| RegionStreamPlan {
                capture: CaptureConfig::sdr(display.display_id, 1920, 1080, 120),
                monitor_id: arcen_media::SessionMonitorId::new(
                    u16::try_from(index + 1).expect("id"),
                )
                .expect("monitor"),
                topology_generation: arcen_media::TopologyGeneration::FIRST,
                stream_epoch: arcen_media::MediaStreamEpoch::new(1).expect("epoch"),
            })
            .collect();
        let mut producer = spawn_multi_producer(MultiProducerConfig {
            monitors,
            codec: EncoderCodec::Hevc,
            motion_priority: arcen_media::video::MotionPriority::Detail,
            requested_pipeline: None,
            served_pipeline: Some(arcen_protocol::messages::ServedStreamPipeline::Auto),
            frame_budget: None,
        });
        let started = Instant::now();
        // Per monitor: frames, capture wait, encode, worst frame.
        let mut seen: [(u64, Duration, Duration, Duration); 2] = Default::default();
        while started.elapsed() < window {
            let Some(frame) = producer.frames.blocking_recv() else {
                break;
            };
            let frame = frame.expect("a frame");
            let index = usize::from(frame.monitor_id.expect("region").get()) - 1;
            let entry = &mut seen[index];
            entry.0 += 1;
            entry.1 += frame.capture_wait;
            entry.2 += frame.encode_took;
            entry.3 = entry.3.max(frame.took);
        }
        let elapsed = started.elapsed();
        producer.cancelled.cancel();
        producer.frames.close();
        while producer.frames.try_recv().is_ok() {}
        let outcome = producer.handle.join().expect("producer thread");
        for (index, (frames, wait, encode, worst)) in seen.iter().enumerate() {
            let count = (*frames).max(1) as f64;
            println!(
                "display {}: {frames} frames, {:.1} fps, mean capture wait {:.2} ms, \
                 mean encode {:.2} ms, worst encode+queue {:.2} ms",
                index + 1,
                *frames as f64 / elapsed.as_secs_f64(),
                wait.as_secs_f64() * 1000.0 / count,
                encode.as_secs_f64() * 1000.0 / count,
                worst.as_secs_f64() * 1000.0,
            );
        }
        println!(
            "dropped by ScreenCaptureKit: {}; producer ended: {outcome:?}",
            producer.dropped.load(std::sync::atomic::Ordering::Relaxed)
        );
    }
}
