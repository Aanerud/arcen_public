// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Supervises the `arcen-capenc` engine as a Rust→Rust subprocess (Stage 1
//! — no Python anywhere). The engine captures the desktop (DXGI Desktop
//! Duplication, auto-falling-back to WGC on vGPU/RDP) and encodes with NVENC,
//! emitting **length-prefixed** access units on stdout: `[u32 BE len][AU]`
//! (the framing fix that fixed the black frame). We read those, detect keyframes
//! per-AU, and forward each AU to the session over a channel.
//!
//! IDR-on-demand is a single `IDR\n` line on the engine's stdin — no restart.
//!
//! Stage 2 folds this engine in-process (shared D3D11 device, no pipe); this
//! module is the seam that disappears then.

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use arcen_media::video::{
    parse_ready_capture, parse_ready_conversion, parse_ready_v1, parse_unavailable_v1,
    BackendUnavailableNotice, EncoderBackend, EncoderRequest, MediaRequest, ReadyExpectation,
    ResolvedMediaPlan,
};
use arcen_media::{
    BitDepth, ColorMatrix, ColorPrimaries, ColorRange, EncodeIntent, TransferCharacteristics,
    VideoConfiguration,
};
use arcen_protocol::messages::CursorMode;
use arcen_protocol::wire::{
    BitDepth as WireBitDepth, ColorMatrix as WireColorMatrix, ColorRange as WireColorRange,
};
use arcen_protocol::{ChromaSubsampling, VideoCodec};
use arcen_telemetry::{CorrelationId, OperationalProfile};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;
use tracing::Instrument;

use crate::latest::{VideoPushResult, VideoQueue};
use crate::logging::CAPENC;
use crate::{chroma_name, codec_name};

const MAX_AU_BYTES: u32 = 16 * 1024 * 1024;
/// Encoded frames read from the engine but not yet taken by the frame router.
///
/// One: a frame waiting here is invisible to the outbound queue's backlog
/// budget (`arcen_media::video::video_backlog_budget`), so a deeper queue
/// would only hold more stale pictures in front of a slow network; the
/// reader waits for room instead, so the engine's stdout fills and it
/// captures the current screen when it can write again.
/// `ARCEN_VIDEO_BACKLOG=legacy` restores four.
const FRAME_QUEUE_CAPACITY: usize = 1;
const LEGACY_FRAME_QUEUE_CAPACITY: usize = 4;
const CAPENC_READY_TIMEOUT: Duration = Duration::from_secs(10);
const CAPENC_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
const CAPENC_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PRE_READY_DIAGNOSTICS: usize = 32;

/// Whether this Pier contains capenc's exact-still-image producer.
pub const REFINE_COMPILED: bool = cfg!(feature = "lossless-refine");
/// capenc's refinement scope: the one refined monitor; every capenc process
/// starts its own generation (`process_unique_generation`).
pub(crate) const REFINE_SCOPE: (u16, u64, u64) = (arcen_media::refine::PRIMARY_MONITOR, 1, 1);
/// Refine-lane records (tiles, digests) read from capenc and not yet handed
/// to the broker. A still desktop's first pass fits; beyond it the reader
/// asks capenc to start over.
pub(crate) const REFINE_LANE_RECORDS: usize = 256;
/// Video-lane refinement records capenc may write before one access unit
/// (a barrier and a fence; anything more is a broken producer).
const MAX_REFINE_PREFIX_RECORDS: usize = 8;

/// What the exact-still-image plan of one capture needs from the session
/// (ADR 0016). Present only for a single-monitor capture.
#[derive(Debug, Clone)]
pub struct RefineForward {
    /// `video.lossless_refinement`.
    pub operator_enabled: bool,
    /// What the Deck asked for (`AuthResponse.lossless_refine_v1`).
    pub deck: Option<arcen_protocol::refine::LosslessRefineCapability>,
}

/// The video-lane refinement records of one capenc, carried until the
/// access unit they precede (or a later one, when it was dropped) is
/// written: [`arcen_protocol::refine::carry`].
pub type RefineCarry = Arc<std::sync::Mutex<arcen_protocol::refine::carry::RefineVideoCarry>>;

/// Where an encoded frame's refinement records wait.
#[derive(Debug, Clone)]
pub struct RefineTag {
    /// The capenc's carry.
    pub carry: RefineCarry,
    /// The frame's sequence number in it.
    pub seq: u64,
}

impl RefineTag {
    /// The records to write immediately before this frame: its own and
    /// those of every earlier frame that was dropped, merged.
    pub fn take(&self) -> Vec<Vec<u8>> {
        self.carry
            .lock()
            .map(|mut carry| carry.take_through(self.seq))
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone)]
pub struct EncodedFrame {
    /// An access unit, or (with [`Self::canvas`]) a whole canvas record.
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub timestamp_ms: u32,
    /// Exact still image: where this frame's refinement records wait;
    /// `None` unless the capture refines.
    pub refine: Option<RefineTag>,
    /// A canvas record (ADR 0028), not an access unit: `data` is the whole
    /// wire frame (type `0x0E`) and `keyframe` marks a reset.
    pub canvas: bool,
}

/// What the canvas plan of one capture needs from the session (ADR 0028):
/// the Deck's offer and the operator's CPU share. Present only for a
/// single-monitor capture whose Deck offered it.
#[derive(Debug, Clone)]
pub struct CanvasForward {
    /// `AuthResponse.canvas_v1`.
    pub deck: arcen_protocol::canvas::CanvasCapability,
    /// `video.software.cpu_share`.
    pub cpu_share: arcen_media::canvas::CpuShare,
}

/// Whether this Pier's capenc carries the shared software loop: always,
/// since every Pier links `arcen-capenc/software-h264`.
pub const SOFTWARE_COMPILED: bool = true;

/// The capenc argument that pads an odd capture to an even picture.
pub(crate) const PAD_TO_EVEN_ARG: &str = "pad=even";

pub struct CapencConfig {
    pub binary: String,
    pub output_index: u32,
    pub adapter_name: Option<String>,
    pub adapter_output_index: Option<u32>,
    pub device_name: Option<String>,
    pub codec: VideoCodec,
    pub chroma: ChromaSubsampling,
    pub bit_depth: BitDepth,
    pub color_range: ColorRange,
    pub color_matrix: ColorMatrix,
    /// Resolved transfer characteristics to encode and signal.
    pub transfer: TransferCharacteristics,
    /// Resolved colour primaries to encode and signal.
    pub color_primaries: ColorPrimaries,
    /// Resolved encoder intent to request.
    pub intent: EncodeIntent,
    /// What later bitrate controllers should preserve first under pressure.
    pub motion_priority: arcen_media::video::MotionPriority,
    /// Damage-driven QP biasing to request. Roster-wide; see
    /// `docs/architecture/qp-maps.md`.
    pub qp_map: arcen_media::video::QpMapPolicy,
    /// Mirrors the session agent's effective profile so capenc's debug-only
    /// stderr diagnostics follow `pier.json` `logging.level`.
    pub debug_diagnostics: bool,
    /// Optional native encoder ceiling from the served pipeline contract.
    pub encoder_max_bitrate_bps: Option<u32>,
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    /// Encoder backend selection passed to `arcen-capenc` as `encoder=<v>`.
    /// `None` preserves the engine's default (auto: NVENC if available, else
    /// source-built OpenH264).
    pub encoder: Option<EncoderRequest>,
    pub cursor_mode: CursorMode,
    /// Pad an odd-sized capture to the even picture `width` by `height`
    /// names (`pad=even`, shared `StreamPadding::to_even`): one black
    /// column or row, nothing scaled. Set for Match My Layout, whose plan
    /// streams a desktop a line short of the Deck's display so (#499).
    pub pad_to_even: bool,
    pub session_log_id: CorrelationId,
    /// Exact still image (ADR 0016): the operator's switch and the Deck's
    /// capability. `None` for probes and multi-monitor pipelines. Whether
    /// this capture refines is [`Self::refine_plan`], decided by the
    /// shared plan.
    pub refine: Option<RefineForward>,
    /// The canvas (ADR 0028) for a single-monitor capture whose Deck
    /// offered it; whether it runs is [`Self::canvas_plan`].
    pub canvas: Option<CanvasForward>,
}

impl CapencConfig {
    /// The shared canvas plan for this capture (ADR 0028): only the
    /// Software contract, one monitor, within the Deck's terms.
    #[must_use]
    pub fn canvas_plan(&self) -> arcen_media::canvas::serve::CanvasServePlan {
        let monitors = [(0u16, self.width, self.height)];
        arcen_media::canvas::serve::plan_canvas(&arcen_media::canvas::serve::CanvasServeFacts {
            offer: self.canvas.as_ref().map(|forward| &forward.deck),
            software: self.encoder == Some(EncoderRequest::SoftwareH264)
                && self.chroma == ChromaSubsampling::Yuv420
                && self.bit_depth == BitDepth::Eight,
            monitors: &monitors,
            operator_enabled: true,
            built: SOFTWARE_COMPILED,
        })
    }

    /// The canvas argument for capenc when the plan serves it.
    fn canvas_args(&self) -> Option<arcen_media::canvas::serve::CanvasCapencArgs> {
        let forward = self.canvas.as_ref()?;
        self.canvas_plan().terms.map(|terms| {
            arcen_media::canvas::serve::CanvasCapencArgs::single_monitor(terms, forward.cpu_share)
        })
    }

    /// The shared exact-still-image plan for this capture (ADR 0016).
    #[must_use]
    pub fn refine_plan(&self) -> arcen_media::refine::RefinePlan {
        let Some(forward) = self.refine.as_ref() else {
            return arcen_media::refine::RefinePlan::Off(
                arcen_media::refine::RefineOffReason::MultiMonitor,
            );
        };
        arcen_media::refine::plan_for_capture(
            REFINE_COMPILED,
            forward.operator_enabled,
            forward.deck.as_ref(),
            arcen_media::refine::CaptureRefineFacts {
                depth: self.bit_depth,
                chroma: Capenc::media_chroma(self.chroma),
                transfer: self.transfer,
                primaries: self.color_primaries,
                // Every ten-bit contract is an FP16 WGC capture that capenc
                // maps or reads back into host memory; eight-bit captures
                // stay on the GPU (and are never refined).
                source: match self.bit_depth {
                    BitDepth::Eight => arcen_media::refine::RefineSourceKind::GpuOnly,
                    BitDepth::Ten | BitDepth::Twelve => {
                        arcen_media::refine::RefineSourceKind::CpuRgb
                    }
                },
                single_monitor: true,
            },
        )
    }
}

/// A running capenc engine. Dropping it kills the child (which also stops when
/// our stdin closes — the engine treats a closed stdin as "parent gone").
pub struct Capenc {
    child: Child,
    idr: IdrRequester,
    control: mpsc::Sender<StdinCommand>,
    pipeline_telemetry: Arc<PipelineTelemetry>,
    refine_plan: arcen_media::refine::RefinePlan,
    refine_lane: Option<mpsc::Receiver<Vec<u8>>>,
    refine_control: mpsc::UnboundedSender<arcen_media::capenc_control::CapencControlCommand>,
    /// The canvas plan this capenc was started with (ADR 0028).
    canvas_plan: arcen_media::canvas::serve::CanvasServePlan,
    /// Where the session applied input, for the canvas's input priority:
    /// the shared feed (`None` without a canvas) and one latest-wins line.
    canvas_input: std::sync::Mutex<Option<arcen_media::canvas::serve::CanvasInputFeed>>,
    canvas_input_line: Arc<CanvasInputSlot>,
}

/// The newest `CANVAS-INPUT` line waiting for capenc's stdin: one line, a
/// newer one replaces it, so input never queues behind a slow pipe.
#[derive(Debug, Default)]
struct CanvasInputSlot {
    line: std::sync::Mutex<Option<arcen_media::capenc_control::CapencControlCommand>>,
    ready: tokio::sync::Notify,
}

impl CanvasInputSlot {
    fn put(&self, command: arcen_media::capenc_control::CapencControlCommand) {
        *self
            .line
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(command);
        self.ready.notify_one();
    }

    fn take(&self) -> Option<arcen_media::capenc_control::CapencControlCommand> {
        self.line
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PipelineTelemetrySnapshot {
    pub encoder_fps: f64,
    pub capture_fps: f64,
    /// Frames the source produced that second while capenc was away
    /// encoding (`capture_behind`); `None` from a capenc that does not say.
    pub capture_behind: Option<u64>,
    /// Wall time capenc's loop spent working that second (`busy_ms`): the
    /// frame-rate governor's proof that the encoder, not the capture
    /// cadence, kept the rate down. `None` from a capenc that does not say.
    pub busy_ms: Option<u64>,
    pub average_stage_ms: f64,
    pub maximum_stage_ms: f64,
    pub average_readback_ms: f64,
    pub maximum_readback_ms: f64,
    pub average_conversion_ms: f64,
    pub maximum_conversion_ms: f64,
    pub average_encode_ms: f64,
    pub maximum_encode_ms: f64,
    pub slow_frames: u64,
    pub dropped_frames: u64,
}

#[derive(Debug, Default)]
struct PipelineTelemetry {
    encoder_fps: AtomicU64,
    capture_fps: AtomicU64,
    /// `capture_behind + 1`, zero while not reported.
    capture_behind: AtomicU64,
    /// `busy_ms + 1`, zero while not reported.
    busy_ms: AtomicU64,
    average_stage_ms: AtomicU64,
    maximum_stage_ms: AtomicU64,
    average_readback_ms: AtomicU64,
    maximum_readback_ms: AtomicU64,
    average_conversion_ms: AtomicU64,
    maximum_conversion_ms: AtomicU64,
    average_encode_ms: AtomicU64,
    maximum_encode_ms: AtomicU64,
    slow_frames: AtomicU64,
    dropped_frames: AtomicU64,
    /// Every stats second's content proof since the health tick last took
    /// it (`arcen_telemetry::ContentWindow`).
    content: std::sync::Mutex<arcen_telemetry::ContentWindow>,
}

impl PipelineTelemetry {
    fn record(&self, stats: &PipelineStats) {
        self.content
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record(stats.content_fps());
        self.encoder_fps.store(
            stats.encoder_fps.unwrap_or_default().to_bits(),
            Ordering::Relaxed,
        );
        self.capture_fps.store(
            stats.capture_fps.unwrap_or_default().to_bits(),
            Ordering::Relaxed,
        );
        self.capture_behind.store(
            stats
                .capture_behind
                .map_or(0, |behind| behind.saturating_add(1)),
            Ordering::Relaxed,
        );
        self.busy_ms.store(
            stats.busy_ms.map_or(0, |busy| busy.saturating_add(1)),
            Ordering::Relaxed,
        );
        self.average_stage_ms.store(
            stats.average_stage_ms.unwrap_or_default().to_bits(),
            Ordering::Relaxed,
        );
        self.maximum_stage_ms.store(
            stats.maximum_stage_ms.unwrap_or_default().to_bits(),
            Ordering::Relaxed,
        );
        self.average_readback_ms.store(
            stats.average_readback_ms.unwrap_or_default().to_bits(),
            Ordering::Relaxed,
        );
        self.maximum_readback_ms.store(
            stats.maximum_readback_ms.unwrap_or_default().to_bits(),
            Ordering::Relaxed,
        );
        self.average_conversion_ms.store(
            stats.average_conversion_ms.unwrap_or_default().to_bits(),
            Ordering::Relaxed,
        );
        self.maximum_conversion_ms.store(
            stats.maximum_conversion_ms.unwrap_or_default().to_bits(),
            Ordering::Relaxed,
        );
        self.average_encode_ms.store(
            stats.average_encode_ms.unwrap_or_default().to_bits(),
            Ordering::Relaxed,
        );
        self.maximum_encode_ms.store(
            stats.maximum_encode_ms.unwrap_or_default().to_bits(),
            Ordering::Relaxed,
        );
        self.slow_frames
            .store(stats.slow_frames.unwrap_or_default(), Ordering::Relaxed);
        self.dropped_frames
            .store(stats.dropped_frames.unwrap_or_default(), Ordering::Relaxed);
    }

    fn snapshot(&self) -> PipelineTelemetrySnapshot {
        PipelineTelemetrySnapshot {
            encoder_fps: f64::from_bits(self.encoder_fps.load(Ordering::Relaxed)),
            capture_fps: f64::from_bits(self.capture_fps.load(Ordering::Relaxed)),
            capture_behind: self.capture_behind.load(Ordering::Relaxed).checked_sub(1),
            busy_ms: self.busy_ms.load(Ordering::Relaxed).checked_sub(1),
            average_stage_ms: f64::from_bits(self.average_stage_ms.load(Ordering::Relaxed)),
            maximum_stage_ms: f64::from_bits(self.maximum_stage_ms.load(Ordering::Relaxed)),
            average_readback_ms: f64::from_bits(self.average_readback_ms.load(Ordering::Relaxed)),
            maximum_readback_ms: f64::from_bits(self.maximum_readback_ms.load(Ordering::Relaxed)),
            average_conversion_ms: f64::from_bits(
                self.average_conversion_ms.load(Ordering::Relaxed),
            ),
            maximum_conversion_ms: f64::from_bits(
                self.maximum_conversion_ms.load(Ordering::Relaxed),
            ),
            average_encode_ms: f64::from_bits(self.average_encode_ms.load(Ordering::Relaxed)),
            maximum_encode_ms: f64::from_bits(self.maximum_encode_ms.load(Ordering::Relaxed)),
            slow_frames: self.slow_frames.load(Ordering::Relaxed),
            dropped_frames: self.dropped_frames.load(Ordering::Relaxed),
        }
    }

    /// The content rate proved over the health window since the last call,
    /// only when every stats second in it proved one; starts the next window.
    fn take_content_fps(&self) -> Option<u32> {
        self.content
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_fps()
    }
}

#[derive(Debug)]
pub enum CapencStartError {
    StartFailed {
        binary: String,
        args: Vec<String>,
        source: String,
    },
    Unavailable(BackendUnavailableNotice),
    ReadyRejected {
        raw_line: String,
        expectation: String,
        source: String,
    },
    ExitedBeforeReady {
        status: Option<String>,
        diagnostics: Vec<String>,
    },
    ReadyTimeout {
        seconds: u64,
        diagnostics: Vec<String>,
        child_status: Option<String>,
    },
    Fatal(String),
}

impl CapencStartError {
    fn fatal(detail: impl Into<String>) -> Self {
        Self::Fatal(detail.into())
    }
}

impl std::fmt::Display for CapencStartError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StartFailed {
                binary,
                args,
                source,
            } => write!(
                formatter,
                "capenc child never started: spawn {binary:?} with args {:?}: {source}",
                args
            ),
            Self::Unavailable(notice) => write!(
                formatter,
                "capenc backend {:?} unavailable before READY: {:?}",
                notice.backend, notice.reason
            ),
            Self::ReadyRejected {
                raw_line,
                expectation,
                source,
            } => write!(
                formatter,
                "capenc emitted READY but parent rejected it: {source}; raw_ready={raw_line:?}; expectation={expectation}"
            ),
            Self::ExitedBeforeReady {
                status,
                diagnostics,
            } => write!(
                formatter,
                "capenc child started and exited before READY{}; diagnostics={}",
                status
                    .as_deref()
                    .map_or_else(String::new, |value| format!(" with status {value}")),
                format_diagnostics(diagnostics)
            ),
            Self::ReadyTimeout {
                seconds,
                diagnostics,
                child_status,
            } => write!(
                formatter,
                "capenc child started but did not emit READY within {seconds} seconds{}; diagnostics={}",
                child_status
                    .as_deref()
                    .map_or_else(String::new, |value| format!(
                        "; child status at timeout {value}"
                    )),
                format_diagnostics(diagnostics)
            ),
            Self::Fatal(detail) => formatter.write_str(detail),
        }
    }
}

impl std::error::Error for CapencStartError {}

impl From<String> for CapencStartError {
    fn from(detail: String) -> Self {
        Self::Fatal(detail)
    }
}

fn push_diagnostic(diagnostics: &mut VecDeque<String>, line: String) {
    if diagnostics.len() == MAX_PRE_READY_DIAGNOSTICS {
        diagnostics.pop_front();
    }
    diagnostics.push_back(line);
}

fn format_diagnostics<'a>(diagnostics: impl IntoIterator<Item = &'a String>) -> String {
    let mut diagnostics = diagnostics.into_iter().peekable();
    if diagnostics.peek().is_none() {
        "<none>".to_string()
    } else {
        diagnostics.cloned().collect::<Vec<_>>().join(" | ")
    }
}

fn format_ready_expectation(expectation: &ReadyExpectation<'_>) -> String {
    format!("{expectation:?}")
}

#[derive(Debug)]
enum StdinCommand {
    Bitrate(u64),
    Framerate(u32),
    Shutdown,
}

#[derive(Clone)]
pub struct IdrRequester {
    tx: mpsc::UnboundedSender<&'static str>,
}

#[derive(Clone)]
pub struct BitrateRequester {
    tx: mpsc::Sender<StdinCommand>,
}

impl IdrRequester {
    fn new(tx: mpsc::UnboundedSender<&'static str>) -> Self {
        Self { tx }
    }

    pub fn request(&self, reason: &'static str) -> bool {
        match self.tx.send(reason) {
            Ok(()) => {
                tracing::info!(target: CAPENC, reason, "IDR recovery queued");
                true
            }
            Err(mpsc::error::SendError(_)) => {
                tracing::warn!(target: CAPENC, reason, "IDR request dropped: engine stdin closed");
                false
            }
        }
    }
}

impl BitrateRequester {
    fn new(tx: mpsc::Sender<StdinCommand>) -> Self {
        Self { tx }
    }

    pub fn request(&self, bps: u64) -> bool {
        self.tx.try_send(StdinCommand::Bitrate(bps)).is_ok()
    }

    pub fn request_framerate(&self, fps: u32) -> bool {
        self.tx.try_send(StdinCommand::Framerate(fps)).is_ok()
    }
}

/// Waits until this session's input desktop has been the ordinary Default
/// desktop for `INPUT_DESKTOP_READY_STABILITY` (or the post-login ceiling has
/// passed). The full wait runs once per session log id: the agent waits before
/// its first display change, and capture's later wait returns at once.
pub(crate) async fn wait_for_input_desktop_ready(session_log_id: &CorrelationId) {
    wait_for_input_desktop_ready_with(session_log_id, input_desktop_is_default).await;
}

async fn wait_for_input_desktop_ready_with(
    session_log_id: &CorrelationId,
    input_desktop_is_default: impl Fn() -> Result<bool, String>,
) {
    static FULL_GATE_SEEN: std::sync::OnceLock<
        std::sync::Mutex<std::collections::BTreeSet<String>>,
    > = std::sync::OnceLock::new();
    static IN_FLIGHT: std::sync::OnceLock<
        std::sync::Mutex<std::collections::BTreeMap<String, Arc<tokio::sync::Notify>>>,
    > = std::sync::OnceLock::new();

    let key = session_log_id.as_str().to_owned();
    let seen =
        FULL_GATE_SEEN.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeSet::new()));
    if seen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&key)
        && matches!(input_desktop_is_default(), Ok(true))
    {
        return;
    }

    let in_flight =
        IN_FLIGHT.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let notify = {
        let mut guards = in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(notify) = guards.get(&key) {
            Some(Arc::clone(notify))
        } else {
            guards.insert(key.clone(), Arc::new(tokio::sync::Notify::new()));
            None
        }
    };
    if let Some(notify) = notify {
        notify.notified().await;
        return;
    }

    let started = std::time::Instant::now();
    let mut gate = crate::first_login::InputDesktopGate::default();
    loop {
        let elapsed = started.elapsed();
        let observation = input_desktop_is_default();
        match &observation {
            Ok(true) => {}
            Ok(false) => tracing::debug!(
                target: CAPENC,
                sid = %session_log_id,
                "input desktop is not Default yet"
            ),
            Err(error) => tracing::debug!(
                target: CAPENC,
                sid = %session_log_id,
                %error,
                "input desktop readiness probe failed; waiting for ceiling or fresh evidence"
            ),
        }
        if let Some(ready) = gate.observe(elapsed, observation) {
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key.clone());
            if let Some(notify) = in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&key)
            {
                notify.notify_waiters();
            }
            tracing::info!(
                target: CAPENC,
                sid = %session_log_id,
                wait_ms = ready.waited().as_millis(),
                reason = ready.reason(),
                evidence = ?ready.evidence_detail(),
                "input desktop transition wait complete"
            );
            return;
        }
        tokio::time::sleep(crate::first_login::POLL_INTERVAL).await;
    }
}

#[cfg(test)]
const fn spawn_needs_full_desktop_gate(full_gate_seen: bool, input_default: bool) -> bool {
    !full_gate_seen || !input_default
}

#[cfg(windows)]
pub(crate) fn input_desktop_is_default() -> Result<bool, String> {
    use windows::Win32::Foundation::{BOOL, HANDLE};
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_CONTROL_FLAGS,
        DESKTOP_READOBJECTS, HDESK, UOI_NAME,
    };

    struct DesktopHandle(HDESK);
    impl Drop for DesktopHandle {
        fn drop(&mut self) {
            unsafe {
                // SAFETY: The handle was returned by OpenInputDesktop and is
                // owned by this guard, so it is closed exactly once here.
                let _ = CloseDesktop(self.0);
            }
        }
    }

    let desktop = unsafe {
        // SAFETY: OpenInputDesktop has no pointer arguments. We request only
        // object-read access to query UOI_NAME, and the returned handle is
        // closed by DesktopHandle.
        OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), BOOL(0), DESKTOP_READOBJECTS)
    }
    .map_err(|error| format!("OpenInputDesktop: {error}"))?;
    let desktop = DesktopHandle(desktop);
    let mut needed = 0u32;
    let _ = unsafe {
        // SAFETY: The desktop handle is live; a zero-sized probe with a valid
        // length out-pointer is the documented sizing call.
        GetUserObjectInformationW(HANDLE(desktop.0 .0), UOI_NAME, None, 0, Some(&mut needed))
    };
    if needed == 0 {
        return Err("GetUserObjectInformationW(UOI_NAME) returned no size".to_string());
    }
    let mut buffer = vec![0u16; needed.div_ceil(2) as usize];
    unsafe {
        // SAFETY: buffer is writable for `needed` bytes and the desktop handle
        // remains live for the duration of the call.
        GetUserObjectInformationW(
            HANDLE(desktop.0 .0),
            UOI_NAME,
            Some(buffer.as_mut_ptr().cast()),
            needed,
            Some(&mut needed),
        )
    }
    .map_err(|error| format!("GetUserObjectInformationW(UOI_NAME): {error}"))?;
    let end = buffer
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(buffer.len());
    let name = String::from_utf16_lossy(&buffer[..end]);
    Ok(name == "Default")
}

#[cfg(not(windows))]
pub(crate) fn input_desktop_is_default() -> Result<bool, String> {
    Ok(true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChildShutdown {
    Graceful,
    Forced,
}

impl Capenc {
    /// Spawn the engine and start the reader/stderr tasks. Encoded frames arrive
    /// on the returned receiver.
    pub async fn spawn(
        cfg: CapencConfig,
    ) -> Result<(Capenc, Arc<VideoQueue<EncodedFrame>>, ResolvedMediaPlan), CapencStartError> {
        wait_for_input_desktop_ready(&cfg.session_log_id).await;
        // Multi-call dispatch: the Pier spawns itself with the `capenc`
        // subcommand rather than a separate executable. This is what makes the
        // installed footprint one binary, and it closes SEC-101/SEC-151 by
        // construction because there is no configurable helper path to hijack.
        let mut args = vec!["capenc".to_string()];
        args.extend(Self::build_args(&cfg));
        let expectation = Self::ready_expectation(&cfg)?;
        let binary = std::env::current_exe().map_err(|error| {
            CapencStartError::fatal(format!("resolve current executable: {error}"))
        })?;

        tracing::info!(
            target: CAPENC,
            binary = %binary.display(),
            configured_binary = %cfg.binary,
            output = cfg.output_index,
            adapter = cfg.adapter_name.as_deref().unwrap_or("<global-index>"),
            adapter_output = ?cfg.adapter_output_index,
            device = cfg.device_name.as_deref().unwrap_or("<resolved-by-engine>"),
            codec = codec_name(cfg.codec),
            chroma = chroma_name(cfg.chroma),
            fps = cfg.fps,
            encoder = cfg.encoder.map(EncoderRequest::as_arg).unwrap_or("engine-default"),
            cursor = ?cfg.cursor_mode,
            "spawning capture+encode engine"
        );

        let mut command = Command::new(&binary);
        command
            .args(&args)
            .env("ARCEN_SESSION_LOG_ID", cfg.session_log_id.as_str())
            // Whose secure-desktop bridge feed the engine shows while a
            // consent prompt has the input (#449).
            .env(
                arcen_session::console_session::secure_prompt::AGENT_PID_ENV,
                std::process::id().to_string(),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if cfg.debug_diagnostics {
            command.env("ARCEN_CAPENC_DEBUG", "1");
        }
        let mut child = command
            .spawn()
            .map_err(|error| CapencStartError::StartFailed {
                binary: binary.display().to_string(),
                args: args.clone(),
                source: error.to_string(),
            })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "capenc: no stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "capenc: no stdout".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "capenc: no stderr".to_string())?;

        let mut stderr_lines = BufReader::new(stderr).lines();
        let plan = match Self::wait_for_ready(&mut stderr_lines, expectation, CAPENC_READY_TIMEOUT)
            .await
        {
            Ok(Ok(plan)) => plan,
            Ok(Err(mut error)) => {
                if let CapencStartError::ExitedBeforeReady { status, .. } = &mut error {
                    if status.is_none() {
                        *status = child.wait().await.ok().map(|value| value.to_string());
                    }
                } else {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                }
                return Err(error);
            }
            Err(mut error) => {
                let child_status = child
                    .try_wait()
                    .ok()
                    .flatten()
                    .map(|value| value.to_string());
                if let CapencStartError::ReadyTimeout {
                    child_status: status,
                    ..
                } = &mut error
                {
                    *status = child_status;
                }
                let _ = child.start_kill();
                let _ = child.wait().await;
                return Err(error);
            }
        };

        let frames = Arc::new(VideoQueue::new(if crate::latest::video_backlog_legacy() {
            LEGACY_FRAME_QUEUE_CAPACITY
        } else {
            FRAME_QUEUE_CAPACITY
        }));
        let (stdin_tx, stdin_rx) = mpsc::channel(1);
        let (refine_tx, refine_rx) = mpsc::unbounded_channel();
        let canvas_input_line = Arc::new(CanvasInputSlot::default());
        let (idr_tx, idr_rx) = mpsc::unbounded_channel();
        let idr = IdrRequester::new(idr_tx);
        let pipeline_telemetry = Arc::new(PipelineTelemetry::default());

        let codec = Self::protocol_codec(plan.video.codec);
        // Every record this helper emits carries its own output identity.
        // Two concurrent multi-monitor engines otherwise logged identical
        // "capture and encode aggregate" lines with nothing to tell them
        // apart, so a stuttering monitor could not be identified from the
        // host log at all.
        let helper_span = tracing::info_span!(
            target: CAPENC,
            "capenc_helper",
            sid = %cfg.session_log_id,
            output = cfg.output_index,
            device = cfg.device_name.as_deref().unwrap_or("<resolved-by-engine>"),
        );
        let refine_plan = cfg.refine_plan();
        let canvas_plan = cfg.canvas_plan();
        let refine_lane = if refine_plan.is_on() || canvas_plan.is_on() {
            let (target, lane_rx) = if refine_plan.is_on() {
                let (lane_tx, lane_rx) = mpsc::channel(REFINE_LANE_RECORDS);
                (
                    Some(RefineTarget {
                        carry: Arc::new(std::sync::Mutex::new(
                            arcen_protocol::refine::carry::RefineVideoCarry::new(),
                        )),
                        lane: lane_tx,
                        control: refine_tx.clone(),
                    }),
                    Some(lane_rx),
                )
            } else {
                (None, None)
            };
            tokio::spawn(
                read_framed_v2(stdout, codec, frames.clone(), idr.clone(), target)
                    .instrument(helper_span.clone()),
            );
            lane_rx
        } else {
            tokio::spawn(
                read_length_prefixed(stdout, codec, frames.clone(), idr.clone())
                    .instrument(helper_span.clone()),
            );
            None
        };
        tokio::spawn(
            retry_pending_idr(frames.clone(), idr.clone()).instrument(helper_span.clone()),
        );
        tokio::spawn(
            write_stdin(
                stdin,
                idr_rx,
                stdin_rx,
                refine_rx,
                Arc::clone(&canvas_input_line),
            )
            .instrument(helper_span.clone()),
        );
        tokio::spawn(
            forward_stderr(stderr_lines, Arc::clone(&pipeline_telemetry)).instrument(helper_span),
        );

        Ok((
            Capenc {
                child,
                idr,
                control: stdin_tx,
                pipeline_telemetry,
                refine_plan,
                refine_lane,
                refine_control: refine_tx,
                canvas_input: std::sync::Mutex::new(
                    arcen_media::canvas::serve::CanvasInputFeed::for_plan(&canvas_plan),
                ),
                canvas_input_line,
                canvas_plan,
            },
            frames,
            plan,
        ))
    }

    fn media_codec(codec: VideoCodec) -> arcen_media::VideoCodec {
        match codec {
            VideoCodec::Jpeg => arcen_media::VideoCodec::Jpeg,
            VideoCodec::H264 => arcen_media::VideoCodec::H264,
            VideoCodec::H265 => arcen_media::VideoCodec::H265,
            VideoCodec::Vp9 => arcen_media::VideoCodec::Vp9,
            VideoCodec::Av1 => arcen_media::VideoCodec::Av1,
        }
    }

    pub fn pipeline_telemetry(&self) -> PipelineTelemetrySnapshot {
        self.pipeline_telemetry.snapshot()
    }

    /// The changed-content rate this capture proved over the health window
    /// since the last call (`arcen_telemetry::ContentWindow`), for
    /// `QosSample::fps_content`.
    pub fn take_content_fps(&self) -> Option<u32> {
        self.pipeline_telemetry.take_content_fps()
    }

    fn media_chroma(chroma: ChromaSubsampling) -> arcen_media::ChromaSubsampling {
        match chroma {
            ChromaSubsampling::Yuv420 => arcen_media::ChromaSubsampling::Yuv420,
            ChromaSubsampling::Yuv422 => arcen_media::ChromaSubsampling::Yuv422,
            ChromaSubsampling::Yuv444 => arcen_media::ChromaSubsampling::Yuv444,
        }
    }

    pub(crate) fn protocol_codec(codec: arcen_media::VideoCodec) -> VideoCodec {
        match codec {
            arcen_media::VideoCodec::Jpeg => VideoCodec::Jpeg,
            arcen_media::VideoCodec::H264 => VideoCodec::H264,
            arcen_media::VideoCodec::H265 => VideoCodec::H265,
            arcen_media::VideoCodec::Vp9 => VideoCodec::Vp9,
            arcen_media::VideoCodec::Av1 => VideoCodec::Av1,
        }
    }

    pub(crate) fn protocol_chroma(chroma: arcen_media::ChromaSubsampling) -> ChromaSubsampling {
        match chroma {
            arcen_media::ChromaSubsampling::Yuv420 => ChromaSubsampling::Yuv420,
            arcen_media::ChromaSubsampling::Yuv422 => ChromaSubsampling::Yuv422,
            arcen_media::ChromaSubsampling::Yuv444 => ChromaSubsampling::Yuv444,
        }
    }

    pub(crate) fn protocol_bit_depth(bit_depth: arcen_media::BitDepth) -> WireBitDepth {
        match bit_depth {
            arcen_media::BitDepth::Eight => WireBitDepth::Eight,
            arcen_media::BitDepth::Ten => WireBitDepth::Ten,
            arcen_media::BitDepth::Twelve => WireBitDepth::Twelve,
        }
    }

    pub(crate) fn protocol_color_range(range: arcen_media::ColorRange) -> WireColorRange {
        match range {
            arcen_media::ColorRange::Limited => WireColorRange::Limited,
            arcen_media::ColorRange::Full => WireColorRange::Full,
        }
    }

    pub(crate) fn protocol_color_matrix(matrix: arcen_media::ColorMatrix) -> WireColorMatrix {
        match matrix {
            arcen_media::ColorMatrix::Bt709 => WireColorMatrix::Bt709,
            arcen_media::ColorMatrix::Identity => WireColorMatrix::Identity,
            arcen_media::ColorMatrix::Bt601 => WireColorMatrix::Bt601,
            arcen_media::ColorMatrix::Bt2020Ncl => WireColorMatrix::Bt2020Ncl,
        }
    }

    fn ready_expectation(cfg: &CapencConfig) -> Result<ReadyExpectation<'_>, String> {
        if cfg.width == 0 || cfg.height == 0 || cfg.fps == 0 {
            return Err("capenc READY expectation has invalid geometry".to_string());
        }
        let encoder = cfg.encoder.unwrap_or(EncoderRequest::Auto);
        let allowed_backends: &'static [EncoderBackend] = match encoder {
            EncoderRequest::Auto => &[EncoderBackend::NativeNvenc, EncoderBackend::OpenH264],
            EncoderRequest::NativeNvenc => &[EncoderBackend::NativeNvenc],
            EncoderRequest::MediaFoundationHardware => &[EncoderBackend::MediaFoundationHardware],
            EncoderRequest::SoftwareH264 => &[EncoderBackend::OpenH264],
            EncoderRequest::SoftwareAv1 => &[EncoderBackend::Rav1e],
        };
        Ok(ReadyExpectation {
            request: MediaRequest {
                encoder,
                video: VideoConfiguration {
                    codec: Self::media_codec(cfg.codec),
                    chroma: Self::media_chroma(cfg.chroma),
                    bit_depth: cfg.bit_depth,
                    range: cfg.color_range,
                    matrix: cfg.color_matrix,
                    primaries: cfg.color_primaries,
                    transfer: cfg.transfer,
                },
                width: cfg.width,
                height: cfg.height,
                fps: cfg.fps,
                cursor_mode: cfg.cursor_mode,
            },
            allowed_backends,
            session_log_id: Some(cfg.session_log_id.as_str()),
        })
    }

    async fn wait_for_ready<R>(
        lines: &mut Lines<R>,
        expectation: ReadyExpectation<'_>,
        ready_timeout: Duration,
    ) -> Result<Result<ResolvedMediaPlan, CapencStartError>, CapencStartError>
    where
        R: AsyncBufRead + Unpin,
    {
        let mut helper_reported_failure = false;
        let mut diagnostics: VecDeque<String> = VecDeque::new();
        let deadline = tokio::time::Instant::now() + ready_timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(CapencStartError::ReadyTimeout {
                    seconds: ready_timeout.as_secs(),
                    diagnostics: diagnostics.into(),
                    child_status: None,
                });
            }
            let line = match tokio::time::timeout(remaining, lines.next_line()).await {
                Ok(line) => line,
                Err(_) => {
                    return Err(CapencStartError::ReadyTimeout {
                        seconds: ready_timeout.as_secs(),
                        diagnostics: diagnostics.into(),
                        child_status: None,
                    });
                }
            };
            match line {
                Ok(Some(line)) if line.starts_with("[capenc] READY ") => {
                    let plan = match parse_ready_v1(&line, expectation) {
                        Ok(plan) => plan,
                        Err(error) => {
                            return Ok(Err(CapencStartError::ReadyRejected {
                                raw_line: line.clone(),
                                expectation: format_ready_expectation(&expectation),
                                source: error.to_string(),
                            }));
                        }
                    };
                    if let Some(conversion) = parse_ready_conversion(&line) {
                        tracing::info!(
                            target: CAPENC,
                            event = "capture_path_selected",
                            capture_backend = parse_ready_capture(&line)
                                .map(|backend| backend.ready_token())
                                .unwrap_or("unreported"),
                            conversion_backend = conversion.ready_token(),
                            "capenc capture path selected"
                        );
                    }
                    forward_capenc_line(&line);
                    return Ok(Ok(plan));
                }
                Ok(Some(line)) if line.starts_with("[capenc] UNAVAILABLE ") => {
                    forward_capenc_line(&line);
                    push_diagnostic(&mut diagnostics, line.clone());
                    let notice = match parse_unavailable_v1(&line) {
                        Ok(notice) => notice,
                        Err(error) => {
                            return Ok(Err(CapencStartError::fatal(format!(
                                "malformed capenc UNAVAILABLE: {error}; diagnostics={}",
                                format_diagnostics(&diagnostics)
                            ))));
                        }
                    };
                    if !expectation.allowed_backends.contains(&notice.backend) {
                        return Err(CapencStartError::fatal(format!(
                            "capenc UNAVAILABLE named disallowed backend {:?}",
                            notice.backend
                        )));
                    }
                    return Ok(Err(CapencStartError::Unavailable(notice)));
                }
                Ok(Some(line)) => {
                    if line.contains("ERROR") || line.contains("failed") {
                        helper_reported_failure = true;
                    }
                    forward_capenc_line(&line);
                    push_diagnostic(&mut diagnostics, line);
                }
                Ok(None) => {
                    if helper_reported_failure {
                        push_diagnostic(
                            &mut diagnostics,
                            "parent observed helper-reported pre-READY failure".to_string(),
                        );
                    }
                    return Ok(Err(CapencStartError::ExitedBeforeReady {
                        status: None,
                        diagnostics: diagnostics.into(),
                    }));
                }
                Err(_) => {
                    return Ok(Err(CapencStartError::fatal(format!(
                        "capenc stderr failed before READY; diagnostics={}",
                        format_diagnostics(&diagnostics)
                    ))));
                }
            }
        }
    }

    pub(crate) fn build_args(cfg: &CapencConfig) -> Vec<String> {
        let mut args = vec![
            cfg.output_index.to_string(),
            codec_name(cfg.codec).to_string(),
            cfg.fps.to_string(),
        ];
        if cfg.chroma == ChromaSubsampling::Yuv444 {
            args.push("yuv444".to_string());
        }
        let variant = arcen_media::video::VideoVariant::new(VideoConfiguration {
            codec: Self::media_codec(cfg.codec),
            chroma: Self::media_chroma(cfg.chroma),
            bit_depth: cfg.bit_depth,
            range: cfg.color_range,
            matrix: cfg.color_matrix,
            primaries: cfg.color_primaries,
            transfer: cfg.transfer,
        });
        if variant.is_coherent() {
            args.push(format!("variant={}", variant.id()));
        }
        if let Some(max_bitrate_bps) = cfg.encoder_max_bitrate_bps {
            args.push(format!("max-bitrate={max_bitrate_bps}"));
        }
        // Their own tokens: `variant=<id>` names codec, chroma, depth,
        // range and matrix and has no room for these. Emitted only when
        // they differ from BT.709, so a session that never asked for HDR
        // produces the argv it always did.
        if cfg.transfer != TransferCharacteristics::Bt709 {
            args.push(format!("transfer={}", cfg.transfer.token()));
        }
        if cfg.color_primaries != ColorPrimaries::Bt709 {
            args.push(format!("primaries={}", cfg.color_primaries.token()));
        }
        // Only when it is not the default: an absent `intent=` already means
        // `Interactive` to the engine's own parser, so emitting it
        // unconditionally would change the argv of every session that never
        // asked for a different intent — and invalidate the argv assertions
        // that pin those unchanged commands — while telling capenc nothing new.
        if cfg.intent != EncodeIntent::default() {
            args.push(format!("intent={}", cfg.intent.token()));
        }
        if cfg.motion_priority != arcen_media::video::MotionPriority::default() {
            args.push(format!("priority={}", cfg.motion_priority.token()));
        }
        // Same conditional shape and same reason.
        if cfg.qp_map != arcen_media::video::QpMapPolicy::default() {
            args.push(format!("qp-map={}", cfg.qp_map.token()));
        }
        // Exact still image: only on a plan the shared rule grants (never
        // an eight-bit capture); its records need framed-v2 (ADR 0016).
        let refine = cfg.refine_plan();
        let canvas = cfg.canvas_args();
        args.push(if refine.is_on() || canvas.is_some() {
            arcen_media::capenc_stream::FRAMED_OUTPUT_V2.to_string()
        } else {
            "framed-v1".to_string()
        });
        args.extend(refine.capenc_args(REFINE_SCOPE));
        // Canvas: only the software loop, for a Deck that offered it.
        if let Some(canvas) = canvas {
            args.push(canvas.to_arg());
        }
        if let Some(encoder) = cfg.encoder {
            args.push(format!("encoder={}", encoder.as_arg()));
        }
        if let Some(adapter_name) = cfg.adapter_name.as_deref() {
            args.push(format!("adapter={adapter_name}"));
        }
        if let Some(adapter_output_index) = cfg.adapter_output_index {
            args.push(format!("adapter-output={adapter_output_index}"));
        }
        if let Some(device_name) = cfg.device_name.as_deref() {
            args.push(format!("device={device_name}"));
        }
        if cfg.pad_to_even {
            args.push(PAD_TO_EVEN_ARG.to_string());
        }
        args.push(format!(
            "cursor={}",
            match cfg.cursor_mode {
                CursorMode::Local => "local",
                CursorMode::Host => "host",
            }
        ));
        args
    }

    /// The exact-still-image plan this capenc was started with.
    pub fn refine_plan(&self) -> arcen_media::refine::RefinePlan {
        self.refine_plan
    }

    /// The refine-lane records (tiles, digests) of a refining capenc, for
    /// the attachment's writer; `None` once taken or when it does not
    /// refine.
    pub fn take_refine_lane(&mut self) -> Option<mpsc::Receiver<Vec<u8>>> {
        self.refine_lane.take()
    }

    /// Where the session's link budget sends `REFINE-RATE` (ADR 0016 R6);
    /// `None` when this capenc does not refine.
    pub fn refine_requester(
        &self,
    ) -> Option<mpsc::UnboundedSender<arcen_media::capenc_control::CapencControlCommand>> {
        self.refine_plan
            .is_on()
            .then(|| self.refine_control.clone())
    }

    /// A Deck refinement control (`refine_reset` / `refine_control`) for
    /// this capenc; ignored when it does not refine.
    pub fn request_refine(&self, command: arcen_media::capenc_control::CapencControlCommand) {
        if self.refine_plan.is_on() {
            let _ = self.refine_control.send(command);
        }
    }

    /// The canvas plan this capenc was started with (ADR 0028), for the
    /// hello.
    pub fn canvas_plan(&self) -> &arcen_media::canvas::serve::CanvasServePlan {
        &self.canvas_plan
    }

    /// A Deck canvas control (`canvas_ack` / `canvas_reset_request`,
    /// already validated) for this capenc; ignored when it serves no
    /// canvas.
    pub fn request_canvas(&self, command: arcen_media::capenc_control::CapencControlCommand) {
        if self.canvas_plan.is_on() {
            let _ = self.refine_control.send(command);
        }
    }

    /// The session applied pointer or pen input at normalised `(x, y)`:
    /// the canvas's encode loop keeps that neighbourhood mandatory (ADR
    /// 0028 §11). Only a position due under the shared feed's rule becomes
    /// a line, and it replaces any line still waiting; nothing without a
    /// canvas.
    pub fn note_canvas_input(&self, x: f64, y: f64) {
        let command = self
            .canvas_input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
            .and_then(|feed| feed.applied(x, y, std::time::Instant::now()));
        if let Some(command) = command {
            self.canvas_input_line.put(command);
        }
    }

    /// Real IDR-on-demand: one line on the engine's stdin, no restart.
    pub fn request_keyframe(&self, reason: &'static str) -> bool {
        self.idr.request(reason)
    }

    pub fn idr(&self) -> IdrRequester {
        self.idr.clone()
    }

    pub fn bitrate(&self) -> BitrateRequester {
        BitrateRequester::new(self.control.clone())
    }

    /// Stop the engine. Closing stdin signals the engine to exit; we then reap.
    pub async fn shutdown(&mut self) {
        match shutdown_child(&mut self.child, &self.control, CAPENC_SHUTDOWN_TIMEOUT).await {
            ChildShutdown::Graceful => {
                tracing::info!(target: CAPENC, "engine stopped gracefully");
            }
            ChildShutdown::Forced => {
                tracing::warn!(target: CAPENC, "engine ignored graceful stop and was force-killed");
            }
        }
    }
}

pub(crate) fn admission_probe_command(cfg: &CapencConfig) -> Result<std::process::Command, String> {
    Capenc::ready_expectation(cfg)?;
    let binary =
        std::env::current_exe().map_err(|error| format!("resolve current executable: {error}"))?;
    let mut command = std::process::Command::new(binary);
    command
        .arg("capenc")
        .args(Capenc::build_args(cfg))
        .env("ARCEN_SESSION_LOG_ID", cfg.session_log_id.as_str());
    if cfg.debug_diagnostics {
        command.env("ARCEN_CAPENC_DEBUG", "1");
    }
    Ok(command)
}

/// How long the Media Foundation hardware admission probe may take: inside
/// the agent's 25 s setup budget with room for the display work after it.
const MEDIA_FOUNDATION_ADMISSION_TIMEOUT: Duration = Duration::from_secs(8);
/// Codecs the admission probe tries, in the order a Pier prefers them.
const MEDIA_FOUNDATION_ADMISSION_CODECS: &str = "h264,h265";

/// What a Media Foundation hardware (Alpha) admission probe proved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MediaFoundationAdmission {
    /// One proven encode per codec, in probe order.
    pub proven: Vec<arcen_media::video::HardwareEncoderAdmission>,
    /// Why nothing (or not everything) was proven, for the log.
    pub detail: String,
}

impl MediaFoundationAdmission {
    pub(crate) fn codecs(&self) -> Vec<arcen_media::VideoCodec> {
        self.proven.iter().map(|proof| proof.codec).collect()
    }

    /// Reads the probe's stdout (`ADMITTED` lines) and stderr (its typed
    /// `UNAVAILABLE` reason and last log line). Only proofs for this backend
    /// at the asked size count.
    pub(crate) fn from_probe_output(stdout: &str, stderr: &str, width: u32, height: u32) -> Self {
        let proven = stdout
            .lines()
            .filter_map(arcen_media::video::HardwareEncoderAdmission::parse_line)
            .filter(|proof| {
                proof.backend == EncoderBackend::MediaFoundationHardware
                    && proof.width == width
                    && proof.height == height
            })
            .collect();
        let detail = stderr
            .lines()
            .find_map(|line| parse_unavailable_v1(line).ok())
            .map(|notice| format!("{:?}", notice.reason))
            .into_iter()
            .chain(
                stderr
                    .lines()
                    .rev()
                    .find(|line| line.contains("not admitted") || line.contains("unavailable"))
                    .map(|line| line.chars().take(240).collect::<String>()),
            )
            .collect::<Vec<_>>()
            .join(": ");
        Self { proven, detail }
    }
}

/// Runs the Media Foundation hardware (Alpha) admission probe on the
/// session's adapter: the Pier's own binary as `capenc … encoder=mf-hw
/// mf-hw-admit=WxH`, one real encode per codec whose SPS the shared parsers
/// check. A probe that fails, times out or proves nothing admits nothing,
/// and Auto falls through to OpenH264.
pub(crate) async fn media_foundation_hardware_admission(
    session_log_id: &CorrelationId,
    adapter_name: &str,
    adapter_output_index: u32,
    width: u32,
    height: u32,
    fps: u32,
) -> MediaFoundationAdmission {
    let (width, height) = (width & !1, height & !1);
    let binary = match std::env::current_exe() {
        Ok(binary) => binary,
        Err(error) => {
            return MediaFoundationAdmission {
                detail: format!("resolve current executable: {error}"),
                ..MediaFoundationAdmission::default()
            }
        }
    };
    let mut command = Command::new(binary);
    command
        .args([
            "capenc".to_string(),
            "0".to_string(),
            "h264".to_string(),
            fps.max(1).to_string(),
            "encoder=mf-hw".to_string(),
            format!("mf-hw-admit={width}x{height}"),
            format!("mf-hw-codecs={MEDIA_FOUNDATION_ADMISSION_CODECS}"),
            format!("adapter={adapter_name}"),
            format!("adapter-output={adapter_output_index}"),
        ])
        .env("ARCEN_SESSION_LOG_ID", session_log_id.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output =
        match tokio::time::timeout(MEDIA_FOUNDATION_ADMISSION_TIMEOUT, command.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                return MediaFoundationAdmission {
                    detail: format!("admission probe did not start: {error}"),
                    ..MediaFoundationAdmission::default()
                }
            }
            Err(_) => {
                return MediaFoundationAdmission {
                    detail: format!(
                        "admission probe exceeded {} s",
                        MEDIA_FOUNDATION_ADMISSION_TIMEOUT.as_secs()
                    ),
                    ..MediaFoundationAdmission::default()
                }
            }
        };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    for line in stderr.lines().filter(|line| !line.trim().is_empty()) {
        tracing::debug!(target: CAPENC, sid = %session_log_id, line, "MF hardware admission probe");
    }
    let mut admission =
        MediaFoundationAdmission::from_probe_output(&stdout, &stderr, width, height);
    if !output.status.success() && admission.detail.is_empty() {
        admission.detail = format!("admission probe exited with {}", output.status);
    }
    admission
}

async fn shutdown_child(
    child: &mut Child,
    control: &mpsc::Sender<StdinCommand>,
    timeout: Duration,
) -> ChildShutdown {
    let graceful = async {
        let _ = control.send(StdinCommand::Shutdown).await;
        child.wait().await
    };
    match tokio::time::timeout(timeout, graceful).await {
        Ok(Ok(_)) => ChildShutdown::Graceful,
        Ok(Err(_)) | Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            ChildShutdown::Forced
        }
    }
}

pub(crate) fn protocol_codec(codec: arcen_media::VideoCodec) -> VideoCodec {
    Capenc::protocol_codec(codec)
}

pub(crate) fn media_codec(codec: VideoCodec) -> arcen_media::VideoCodec {
    Capenc::media_codec(codec)
}

pub(crate) fn media_chroma(chroma: ChromaSubsampling) -> arcen_media::ChromaSubsampling {
    Capenc::media_chroma(chroma)
}

pub(crate) fn protocol_chroma(chroma: arcen_media::ChromaSubsampling) -> ChromaSubsampling {
    Capenc::protocol_chroma(chroma)
}

pub(crate) fn protocol_bit_depth(bit_depth: arcen_media::BitDepth) -> WireBitDepth {
    Capenc::protocol_bit_depth(bit_depth)
}

pub(crate) fn protocol_color_range(range: arcen_media::ColorRange) -> WireColorRange {
    Capenc::protocol_color_range(range)
}

pub(crate) fn protocol_color_matrix(matrix: arcen_media::ColorMatrix) -> WireColorMatrix {
    Capenc::protocol_color_matrix(matrix)
}

/// Read framed-v1 `[u32 BE len][AU]*` from the engine's stdout. Each AU is one complete
/// access unit — exactly one WS message downstream.
async fn read_length_prefixed<R>(
    stdout: R,
    codec: VideoCodec,
    frames: Arc<VideoQueue<EncodedFrame>>,
    idr: IdrRequester,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    read_length_prefixed_inner(stdout, codec, frames.clone(), idr).await;
    frames.close();
}

async fn read_length_prefixed_inner<R>(
    stdout: R,
    codec: VideoCodec,
    frames: Arc<VideoQueue<EncodedFrame>>,
    idr: IdrRequester,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut r = BufReader::new(stdout);
    let mut len_buf = [0u8; 4];
    let mut frame_count: u64 = 0;
    loop {
        if r.read_exact(&mut len_buf).await.is_err() {
            tracing::info!(
                target: CAPENC,
                reason_class = "stdout_closed",
                frames = frame_count,
                "engine stdout closed"
            );
            break;
        }
        let len = u32::from_be_bytes(len_buf);
        if len == 0 || len > MAX_AU_BYTES {
            tracing::error!(target: CAPENC, len, "invalid AU length prefix — stopping reader");
            break;
        }
        let mut au = vec![0u8; len as usize];
        if r.read_exact(&mut au).await.is_err() {
            tracing::warn!(
                target: CAPENC,
                reason_class = "short_access_unit",
                expected_bytes = len,
                "short AU read — engine gone"
            );
            break;
        }
        let keyframe = arcen_media::annexb::video_unit_is_keyframe(&au, media_codec(codec));
        frame_count += 1;
        // Stamped when read from the engine, so the Deck's frame age counts
        // every wait on this side.
        let frame = EncodedFrame {
            data: au,
            keyframe,
            timestamp_ms: now_ms(),
            refine: None,
            canvas: false,
        };
        // Back-pressure, not loss: while the router is held back by the
        // outbound backlog budget the engine stalls on its pipe. Past the
        // shared room wait the queue's drop-and-IDR recovery takes over.
        if !crate::latest::video_backlog_legacy() {
            frames
                .wait_for_room(Some(arcen_media::video::VIDEO_ROOM_WAIT))
                .await;
        }
        if !enqueue_encoded_frame(&frames, &idr, frame) {
            break;
        }
    }
    frames.close();
}

/// Where a refining capenc's records go (ADR 0016).
struct RefineTarget {
    carry: RefineCarry,
    lane: mpsc::Sender<Vec<u8>>,
    control: mpsc::UnboundedSender<arcen_media::capenc_control::CapencControlCommand>,
}

/// Read framed-v2 records from a refining engine: access units into the
/// frame queue, each tagged with the video-lane records (fences, barriers)
/// that precede it in the carry, and refine-lane records (tiles, digests)
/// into the attachment's bounded queue. The engine runs as the signed-in
/// user, so every record is bounded before it is read; a malformed one ends
/// the stream.
async fn read_framed_v2<R>(
    stdout: R,
    codec: VideoCodec,
    frames: Arc<VideoQueue<EncodedFrame>>,
    idr: IdrRequester,
    refine: Option<RefineTarget>,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    read_framed_v2_inner(stdout, codec, frames.clone(), idr, refine).await;
    frames.close();
}

async fn read_framed_v2_inner<R>(
    stdout: R,
    codec: VideoCodec,
    frames: Arc<VideoQueue<EncodedFrame>>,
    idr: IdrRequester,
    refine: Option<RefineTarget>,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    use arcen_media::capenc_stream::{record_body_length, record_kind, CapencRecordKind};
    let mut r = BufReader::new(stdout);
    let mut frame_count: u64 = 0;
    let mut prefix: Vec<Vec<u8>> = Vec::new();
    let mut next_seq: u64 = 0;
    let mut last_overflow_reset: Option<std::time::Instant> = None;
    loop {
        let mut length = [0u8; arcen_media::capenc_stream::RECORD_LENGTH_BYTES];
        if r.read_exact(&mut length).await.is_err() {
            tracing::info!(
                target: CAPENC,
                reason_class = "stdout_closed",
                frames = frame_count,
                "engine stdout closed"
            );
            break;
        }
        let body_length = match record_body_length(length) {
            Ok(body_length) => body_length,
            Err(error) => {
                tracing::error!(target: CAPENC, %error, "invalid framed-v2 record length — stopping reader");
                break;
            }
        };
        let mut kind = [0u8; 1];
        if r.read_exact(&mut kind).await.is_err() {
            break;
        }
        let kind = match record_kind(kind[0], body_length) {
            Ok(kind) => kind,
            Err(error) => {
                tracing::error!(target: CAPENC, %error, "invalid framed-v2 record — stopping reader");
                break;
            }
        };
        let mut body = vec![0u8; body_length];
        if r.read_exact(&mut body).await.is_err() {
            tracing::warn!(
                target: CAPENC,
                reason_class = "short_access_unit",
                expected_bytes = body_length,
                "short framed-v2 record — engine gone"
            );
            break;
        }
        match kind {
            CapencRecordKind::AccessUnit => {
                if body.is_empty() || body.len() > MAX_AU_BYTES as usize {
                    tracing::error!(target: CAPENC, len = body.len(), "invalid AU length — stopping reader");
                    break;
                }
                let seq = next_seq;
                next_seq = next_seq.wrapping_add(1);
                if let Some(refine) = refine.as_ref().filter(|_| !prefix.is_empty()) {
                    if let Ok(mut carry) = refine.carry.lock() {
                        carry.push(seq, std::mem::take(&mut prefix));
                        // The carry refused a record or could not keep its
                        // bound: an invalidation is lost, so the generation
                        // starts over.
                        if carry.take_reset_request() {
                            let _ = refine.control.send(
                                arcen_media::capenc_control::CapencControlCommand::RefineReset,
                            );
                            tracing::info!(
                                target: CAPENC,
                                "refinement record refused — exact still image starts over"
                            );
                        }
                    }
                }
                let keyframe =
                    arcen_media::annexb::video_unit_is_keyframe(&body, media_codec(codec));
                frame_count += 1;
                let frame = EncodedFrame {
                    data: body,
                    keyframe,
                    timestamp_ms: now_ms(),
                    refine: refine.as_ref().map(|refine| RefineTag {
                        carry: Arc::clone(&refine.carry),
                        seq,
                    }),
                    canvas: false,
                };
                if !crate::latest::video_backlog_legacy() {
                    frames
                        .wait_for_room(Some(arcen_media::video::VIDEO_ROOM_WAIT))
                        .await;
                }
                if !enqueue_encoded_frame(&frames, &idr, frame) {
                    break;
                }
            }
            // Canvas (ADR 0028), produced only with `canvas=`: the record
            // is its own wire frame and a reset its recovery point. The Deck
            // validates every record.
            CapencRecordKind::Canvas => {
                let Some(reset) = arcen_media::canvas::serve::canvas_record_is_reset(&body) else {
                    tracing::error!(target: CAPENC, "invalid canvas record — stopping reader");
                    break;
                };
                frame_count += 1;
                let frame = EncodedFrame {
                    data: body,
                    keyframe: reset,
                    timestamp_ms: now_ms(),
                    refine: None,
                    canvas: true,
                };
                // A canvas frame waits for the consumer however long the
                // path stalls: dropping one would cost a new generation
                // (ADR 0028 §11). A reset never waits.
                if !crate::latest::video_backlog_legacy() {
                    frames
                        .wait_for_record_room(arcen_media::video::OutboundVideoRecord::new(
                            true, reset,
                        ))
                        .await;
                }
                if !enqueue_encoded_frame(&frames, &idr, frame) {
                    break;
                }
            }
            CapencRecordKind::RefineVideo => {
                if prefix.len() < MAX_REFINE_PREFIX_RECORDS {
                    prefix.push(body);
                }
            }
            CapencRecordKind::RefineLane => {
                let Some(refine) = refine.as_ref() else {
                    continue;
                };
                if refine.lane.try_send(body).is_err() {
                    // A dropped tile leaves the Deck's digest incomplete:
                    // start a new generation instead, at most once a second.
                    let due =
                        last_overflow_reset.is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
                    if due {
                        last_overflow_reset = Some(std::time::Instant::now());
                        let _ = refine
                            .control
                            .send(arcen_media::capenc_control::CapencControlCommand::RefineReset);
                        tracing::info!(
                            target: CAPENC,
                            "refine queue full — exact still image starts over"
                        );
                    }
                }
            }
            // Cursor events and positions are Wayland-only; ignore them.
            CapencRecordKind::Cursor | CapencRecordKind::CursorPosition => {}
        }
    }
    frames.close();
}

fn enqueue_encoded_frame(
    frames: &VideoQueue<EncodedFrame>,
    idr: &IdrRequester,
    frame: EncodedFrame,
) -> bool {
    let keyframe = frame.keyframe;
    match frames.push(frame, keyframe) {
        VideoPushResult::Enqueued { cleared } => {
            if cleared > 0 {
                tracing::debug!(
                    target: CAPENC,
                    cleared,
                    "capenc keyframe cleared superseded queued AUs"
                );
            }
            true
        }
        VideoPushResult::Dropped {
            count,
            recovery_started,
            idr_request,
            stream_started,
        } => {
            let reason = if recovery_started {
                "capenc_queue_drop"
            } else {
                "capenc_queue_awaiting_keyframe"
            };
            if idr_request {
                frames.note_keyframe_request_handoff(idr.request(reason));
            }
            if recovery_started && stream_started {
                tracing::warn!(
                    target: CAPENC,
                    dropped = count,
                    idr_request,
                    "capenc frame queue lost AU: cleared prediction chain, awaiting IDR"
                );
            } else if recovery_started {
                // Nothing was taken yet: a multi-display session starts its
                // monitors one after another, and the first fills its queue
                // before the stream begins. The stream starts at the IDR.
                tracing::debug!(
                    target: CAPENC,
                    dropped = count,
                    idr_request,
                    "capenc frame queue full before the stream began: queued AUs superseded, the stream starts at an IDR"
                );
            } else {
                tracing::debug!(
                    target: CAPENC,
                    dropped = count,
                    idr_request,
                    "capenc frame queue suppressed non-keyframe while awaiting IDR"
                );
            }
            true
        }
        VideoPushResult::Closed(_) => {
            tracing::info!(target: CAPENC, "frame queue closed: stopping reader");
            false
        }
    }
}

async fn retry_pending_idr(frames: Arc<VideoQueue<EncodedFrame>>, idr: IdrRequester) {
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    while !frames.is_closed() {
        tick.tick().await;
        if frames.keyframe_request_due() {
            frames.note_keyframe_request_handoff(idr.request("capenc_queue_recovery_retry"));
        }
    }
}

async fn write_stdin(
    mut stdin: ChildStdin,
    mut idr_requests: mpsc::UnboundedReceiver<&'static str>,
    mut commands: mpsc::Receiver<StdinCommand>,
    mut refine: mpsc::UnboundedReceiver<arcen_media::capenc_control::CapencControlCommand>,
    canvas_input: Arc<CanvasInputSlot>,
) {
    let mut refine_open = true;
    loop {
        tokio::select! {
            () = canvas_input.ready.notified() => {
                let Some(command) = canvas_input.take() else {
                    continue;
                };
                let line = command.as_wire_line();
                let write = async {
                    stdin.write_all(line.as_bytes()).await?;
                    stdin.flush().await
                };
                if tokio::time::timeout(CAPENC_WRITE_TIMEOUT, write)
                    .await
                    .map_or(true, |written| written.is_err())
                {
                    tracing::warn!(target: CAPENC, "capenc canvas input write failed");
                    return;
                }
            }
            command = refine.recv(), if refine_open => {
                let Some(command) = command else {
                    refine_open = false;
                    continue;
                };
                let line = command.as_wire_line();
                let write = async {
                    stdin.write_all(line.as_bytes()).await?;
                    stdin.flush().await
                };
                if tokio::time::timeout(CAPENC_WRITE_TIMEOUT, write)
                    .await
                    .map_or(true, |written| written.is_err())
                {
                    tracing::warn!(target: CAPENC, "capenc refine control write failed");
                    return;
                }
            }
            reason = idr_requests.recv() => {
                let Some(reason) = reason else {
                    if commands.is_closed() {
                        return;
                    }
                    continue;
                };
                let write = async {
                    stdin.write_all(b"IDR\n").await?;
                    stdin.flush().await
                };
                match tokio::time::timeout(CAPENC_WRITE_TIMEOUT, write).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => {
                        tracing::warn!(
                            target: CAPENC,
                            reason,
                            reason_class = "control_pipe_write_failed",
                            "capenc IDR write failed"
                        );
                        return;
                    }
                    Err(_) => {
                        tracing::warn!(target: CAPENC, reason, "capenc IDR write timed out");
                        return;
                    }
                }
            }
            command = commands.recv() => {
                let Some(command) = command else {
                    if idr_requests.is_closed() {
                        return;
                    }
                    continue;
                };
                match command {
                    StdinCommand::Bitrate(bps) => {
                let line = arcen_media::capenc_control::CapencControlCommand::Bitrate { bps }
                    .as_wire_line();
                let write = async {
                    stdin.write_all(line.as_bytes()).await?;
                    stdin.flush().await
                };
                if tokio::time::timeout(CAPENC_WRITE_TIMEOUT, write)
                    .await
                    .is_err()
                {
                    tracing::warn!(target: CAPENC, "capenc bitrate write timed out");
                    return;
                }
            }
                    StdinCommand::Framerate(fps) => {
                let line = arcen_media::capenc_control::CapencControlCommand::Framerate { fps }
                    .as_wire_line();
                let write = async {
                    stdin.write_all(line.as_bytes()).await?;
                    stdin.flush().await
                };
                if tokio::time::timeout(CAPENC_WRITE_TIMEOUT, write)
                    .await
                    .is_err()
                {
                    tracing::warn!(target: CAPENC, "capenc framerate write timed out");
                    return;
                }
            }
                    StdinCommand::Shutdown => {
                let stop = async {
                    stdin.write_all(b"STOP\n").await?;
                    stdin.flush().await
                };
                let _ = tokio::time::timeout(CAPENC_WRITE_TIMEOUT, stop).await;
                return;
            }
                }
            }
        }
    }
}

async fn forward_stderr<R>(mut lines: Lines<R>, telemetry: Arc<PipelineTelemetry>)
where
    R: AsyncBufRead + Unpin,
{
    while let Ok(Some(line)) = lines.next_line().await {
        forward_capenc_line_with_telemetry(&line, Some(&telemetry));
    }
}

fn forward_capenc_line(line: &str) {
    forward_capenc_line_with_telemetry(line, None);
}

fn forward_capenc_line_with_telemetry(line: &str, telemetry: Option<&PipelineTelemetry>) {
    if is_pipeline_stats(line) {
        let stats = parse_pipeline_stats(line);
        if let Some(telemetry) = telemetry {
            telemetry.record(&stats);
        }
        tracing::info!(
            target: CAPENC,
            event = "capture_encode_snapshot",
            encoder_fps = stats.encoder_fps,
            capture_fps = stats.capture_fps,
            average_stage_ms = stats.average_stage_ms,
            maximum_stage_ms = stats.maximum_stage_ms,
            average_readback_ms = stats.average_readback_ms,
            maximum_readback_ms = stats.maximum_readback_ms,
            average_conversion_ms = stats.average_conversion_ms,
            maximum_conversion_ms = stats.maximum_conversion_ms,
            average_encode_ms = stats.average_encode_ms,
            maximum_encode_ms = stats.maximum_encode_ms,
            slow_frames = stats.slow_frames,
            dropped_frames = stats.dropped_frames,
            "capture and encode aggregate"
        );
        // Level 3 only. Keep each event below StructuredFields' hard 16-field
        // limit. One oversized event silently loses every field after the
        // limit, which previously hid the restage outcomes and capture
        // counters this diagnostic exists to expose.
        tracing::debug!(
            target: CAPENC,
            event = "capture_encode_submission_detail",
            fresh_encode_count = stats.fresh_encode_count,
            average_fresh_encode_ms = stats.average_fresh_encode_ms,
            maximum_fresh_encode_ms = stats.maximum_fresh_encode_ms,
            restaged_encode_count = stats.restaged_encode_count,
            average_restaged_encode_ms = stats.average_restaged_encode_ms,
            maximum_restaged_encode_ms = stats.maximum_restaged_encode_ms,
            blank_encode_count = stats.blank_encode_count,
            average_blank_encode_ms = stats.average_blank_encode_ms,
            maximum_blank_encode_ms = stats.maximum_blank_encode_ms,
            "capture and encode submission detail"
        );
        tracing::debug!(
            target: CAPENC,
            event = "capture_encode_copy_detail",
            average_copy_ms = stats.average_copy_ms,
            maximum_copy_ms = stats.maximum_copy_ms,
            average_mirror_ms = stats.average_mirror_ms,
            maximum_mirror_ms = stats.maximum_mirror_ms,
            average_restage_ms = stats.average_restage_ms,
            maximum_restage_ms = stats.maximum_restage_ms,
            restage_copied = stats.restage_copied,
            restage_skipped = stats.restage_skipped,
            restage_unavailable = stats.restage_unavailable,
            "capture and encode copy detail"
        );
        tracing::debug!(
            target: CAPENC,
            event = "capture_encode_loop_detail",
            capture_new_frames = stats.capture_new_frames,
            capture_empty_polls = stats.capture_empty_polls,
            capture_timeouts = stats.capture_timeouts,
            capture_cursor_only = stats.capture_cursor_only,
            capture_pointer_updates = stats.capture_pointer_updates,
            encode_submitted = stats.encode_submitted,
            encode_skipped_no_new = stats.encode_skipped_no_new,
            kilobits_per_second = stats.kilobits_per_second,
            "capture and encode loop detail"
        );
    } else if helper_line_is_notice(line) {
        tracing::info!(
            target: CAPENC,
            reason_class = "helper_notice",
            line = %helper_line(line),
            "capture and encode helper notice"
        );
    } else if helper_line_reports_failure(line) {
        // Carry the line. Recording only that a failure happened, without what
        // the helper said about it, made Windows capenc failures diagnosable
        // solely from a truncated blob attached to the final error.
        tracing::warn!(
            target: CAPENC,
            reason_class = "helper_reported_failure",
            line = %helper_line(line),
            "capture and encode helper reported a failure"
        );
    } else {
        tracing::debug!(
            target: CAPENC,
            reason_class = "helper_diagnostic",
            line = %helper_line(line),
            "capture and encode helper diagnostic"
        );
    }
}

/// A route the helper chose over another: recorded at info. Checked before
/// [`helper_line_reports_failure`], since a notice may quote the refusal it
/// worked around.
fn helper_line_is_notice(line: &str) -> bool {
    line.starts_with(arcen_capenc::NOTICE_PREFIX)
}

fn helper_line_reports_failure(line: &str) -> bool {
    !helper_line_is_notice(line) && (line.contains("ERROR") || line.contains("failed"))
}

/// Bound a helper stderr line for structured logging.
///
/// The telemetry field contract caps string values, and the helper appends a
/// correlation suffix to every line that is already recorded on the event, so
/// it is dropped here rather than spending the budget twice.
fn helper_line(line: &str) -> String {
    const MAX: usize = 400;
    let trimmed = line
        .split(" sid=")
        .next()
        .unwrap_or(line)
        .trim_start_matches("[capenc] ")
        .trim();
    if trimmed.len() <= MAX {
        return trimmed.to_string();
    }
    let mut end = MAX;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &trimmed[..end])
}

fn is_pipeline_stats(line: &str) -> bool {
    line.starts_with("[capenc] enc_fps=")
}

#[derive(Debug, Default, PartialEq)]
struct PipelineStats {
    encoder_fps: Option<f64>,
    capture_fps: Option<f64>,
    average_stage_ms: Option<f64>,
    maximum_stage_ms: Option<f64>,
    average_copy_ms: Option<f64>,
    maximum_copy_ms: Option<f64>,
    average_readback_ms: Option<f64>,
    maximum_readback_ms: Option<f64>,
    average_conversion_ms: Option<f64>,
    maximum_conversion_ms: Option<f64>,
    average_mirror_ms: Option<f64>,
    maximum_mirror_ms: Option<f64>,
    average_encode_ms: Option<f64>,
    maximum_encode_ms: Option<f64>,
    fresh_encode_count: Option<u64>,
    average_fresh_encode_ms: Option<f64>,
    maximum_fresh_encode_ms: Option<f64>,
    restaged_encode_count: Option<u64>,
    average_restaged_encode_ms: Option<f64>,
    maximum_restaged_encode_ms: Option<f64>,
    blank_encode_count: Option<u64>,
    average_blank_encode_ms: Option<f64>,
    maximum_blank_encode_ms: Option<f64>,
    average_restage_ms: Option<f64>,
    maximum_restage_ms: Option<f64>,
    restage_copied: Option<u64>,
    restage_skipped: Option<u64>,
    restage_unavailable: Option<u64>,
    capture_new_frames: Option<u64>,
    capture_empty_polls: Option<u64>,
    capture_timeouts: Option<u64>,
    capture_cursor_only: Option<u64>,
    capture_pointer_updates: Option<u64>,
    capture_behind: Option<u64>,
    busy_ms: Option<u64>,
    encode_submitted: Option<u64>,
    encode_skipped_no_new: Option<u64>,
    kilobits_per_second: Option<u64>,
    slow_frames: Option<u64>,
    dropped_frames: Option<u64>,
}

impl PipelineStats {
    /// Changed-content frames this second proves.
    ///
    /// Desktop Duplication and Windows.Graphics.Capture deliver a frame only
    /// when something changed, so `capture_new` is the content rate — but
    /// only a second in which the loop also found nothing new at least once
    /// (an empty poll, or an encode skipped for want of a new frame) proves
    /// the source set the pace. A second busy throughout proves nothing, and
    /// health then judges the frame rate against the target as before. The
    /// legacy Media Foundation line reports the same counters.
    fn content_fps(&self) -> Option<u32> {
        let idle = self.capture_empty_polls.unwrap_or(0) > 0
            || self.encode_skipped_no_new.unwrap_or(0) > 0;
        if !idle {
            return None;
        }
        u32::try_from(self.capture_new_frames?).ok()
    }
}

fn parse_pipeline_stats(line: &str) -> PipelineStats {
    let mut stats = PipelineStats::default();
    for item in line.split_ascii_whitespace().skip(1) {
        let Some((key, value)) = item.split_once('=') else {
            continue;
        };
        match key {
            "enc_fps" => stats.encoder_fps = value.parse().ok(),
            "cap_fps" => stats.capture_fps = value.parse().ok(),
            "avg_stage_ms" => stats.average_stage_ms = value.parse().ok(),
            "max_stage_ms" => stats.maximum_stage_ms = value.parse().ok(),
            "avg_copy_ms" => stats.average_copy_ms = value.parse().ok(),
            "max_copy_ms" => stats.maximum_copy_ms = value.parse().ok(),
            "avg_readback_ms" => stats.average_readback_ms = value.parse().ok(),
            "max_readback_ms" => stats.maximum_readback_ms = value.parse().ok(),
            "avg_conversion_ms" => stats.average_conversion_ms = value.parse().ok(),
            "max_conversion_ms" => stats.maximum_conversion_ms = value.parse().ok(),
            "avg_mirror_ms" => stats.average_mirror_ms = value.parse().ok(),
            "max_mirror_ms" => stats.maximum_mirror_ms = value.parse().ok(),
            "avg_ms" | "avg_encode_ms" => stats.average_encode_ms = value.parse().ok(),
            "max_ms" | "max_encode_ms" => stats.maximum_encode_ms = value.parse().ok(),
            "fresh_encode_count" => stats.fresh_encode_count = value.parse().ok(),
            "avg_fresh_encode_ms" => stats.average_fresh_encode_ms = value.parse().ok(),
            "max_fresh_encode_ms" => stats.maximum_fresh_encode_ms = value.parse().ok(),
            "restaged_encode_count" => stats.restaged_encode_count = value.parse().ok(),
            "avg_restaged_encode_ms" => stats.average_restaged_encode_ms = value.parse().ok(),
            "max_restaged_encode_ms" => stats.maximum_restaged_encode_ms = value.parse().ok(),
            "blank_encode_count" => stats.blank_encode_count = value.parse().ok(),
            "avg_blank_encode_ms" => stats.average_blank_encode_ms = value.parse().ok(),
            "max_blank_encode_ms" => stats.maximum_blank_encode_ms = value.parse().ok(),
            "avg_restage_ms" => stats.average_restage_ms = value.parse().ok(),
            "max_restage_ms" => stats.maximum_restage_ms = value.parse().ok(),
            "restage_copied" => stats.restage_copied = value.parse().ok(),
            "restage_skipped" => stats.restage_skipped = value.parse().ok(),
            "restage_unavailable" => stats.restage_unavailable = value.parse().ok(),
            "capture_new" => stats.capture_new_frames = value.parse().ok(),
            "capture_empty" => stats.capture_empty_polls = value.parse().ok(),
            "timeout" => stats.capture_timeouts = value.parse().ok(),
            "cursor_only" => stats.capture_cursor_only = value.parse().ok(),
            "pointer_updates" => stats.capture_pointer_updates = value.parse().ok(),
            "capture_behind" => stats.capture_behind = value.parse().ok(),
            "busy_ms" => stats.busy_ms = value.parse().ok(),
            "encode_submitted" => stats.encode_submitted = value.parse().ok(),
            "encode_skipped_no_new" => stats.encode_skipped_no_new = value.parse().ok(),
            "kbps" => stats.kilobits_per_second = value.parse().ok(),
            "slow" => stats.slow_frames = value.parse().ok(),
            "dropped" => stats.dropped_frames = value.parse().ok(),
            _ => {}
        }
    }
    stats
}

/// Minimum operator profile that retains the one-second capture/encode
/// aggregate.
///
/// Level 0 is a production profile that must stay quiet, so the aggregate is
/// deliberately not mandatory. Pinned as a function rather than left implicit
/// in a macro so the intended tier is testable.
const fn pipeline_snapshot_profile() -> OperationalProfile {
    OperationalProfile::Info
}

/// Minimum operator profile that retains the bounded capture/encode detail
/// needed to explain a latency regression.
///
/// This is the Level 3 optimization evidence: fresh versus restaged versus
/// blank submissions, the whole-frame mirror and republish copies, and the
/// capture outcomes that explain why a second produced the encodes it did.
const fn pipeline_detail_profile() -> OperationalProfile {
    OperationalProfile::Debug
}

// `event` counts as a structured field. These constants pin every Level 3
// pipeline event below the telemetry contract's hard field limit.
const PIPELINE_SUBMISSION_DETAIL_FIELDS: usize = 10;
const PIPELINE_COPY_DETAIL_FIELDS: usize = 10;
const PIPELINE_LOOP_DETAIL_FIELDS: usize = 8;

// The detail event must be strictly noisier than the operational aggregate,
// and neither may be mandatory at Level 0. Pinned at compile time so the two
// tiers cannot silently converge and start spamming a production host.
const _: () = assert!(pipeline_detail_profile().includes(pipeline_snapshot_profile()));
const _: () = assert!(!OperationalProfile::Critical.includes(pipeline_snapshot_profile()));
const _: () = assert!(!OperationalProfile::Info.includes(pipeline_detail_profile()));
const _: () = assert!(PIPELINE_SUBMISSION_DETAIL_FIELDS <= arcen_telemetry::MAX_STRUCTURED_FIELDS);
const _: () = assert!(PIPELINE_COPY_DETAIL_FIELDS <= arcen_telemetry::MAX_STRUCTURED_FIELDS);
const _: () = assert!(PIPELINE_LOOP_DETAIL_FIELDS <= arcen_telemetry::MAX_STRUCTURED_FIELDS);

fn now_ms() -> u32 {
    (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
        & 0xFFFF_FFFF) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_media::video::{
        format_ready_v1, format_unavailable_v1, BackendUnavailableNotice, BackendUnavailableReason,
        EncoderBackend,
    };

    /// #468: NVENC refusing the planar YUV444_10BIT D3D11 slot on every
    /// Grading start was a warning ("registration failed"), 40 a day on an
    /// RTX 5090 that streamed correctly through ABGR10. The helper now says
    /// it as a notice, which the agent records at info, even though it
    /// quotes the refusal; a real failure stays a failure.
    #[test]
    fn a_helper_notice_is_not_a_failure_even_when_it_quotes_one() {
        let notice = "[capenc] notice: wide FP16 D3D11 input: ABGR10 (NVENC does not register \
            a planar YUV444_10BIT D3D11 texture on this GPU and driver: slot 0: RegisterResource \
            -> NVENC status NV_ENC_ERR_UNSUPPORTED_PARAM; ERROR failed)";
        assert!(helper_line_is_notice(notice));
        assert!(!helper_line_reports_failure(notice));
        assert!(helper_line(notice).starts_with("notice: wide FP16 D3D11 input: ABGR10"));

        let failure = "[capenc] wide FP16 D3D11 slot 0: RegisterResource failed";
        assert!(!helper_line_is_notice(failure));
        assert!(helper_line_reports_failure(failure));
        assert!(!helper_line_reports_failure(
            "[capenc] NVENC ready: 2560x1440"
        ));
    }

    #[tokio::test]
    async fn desktop_gate_waits_once_per_session_then_returns_at_once() {
        let session = CorrelationId::from_uuid_v4_bytes([0x5a; 16]);
        let first = std::time::Instant::now();
        wait_for_input_desktop_ready_with(&session, || Ok(true)).await;
        assert!(
            first.elapsed() >= crate::first_login::INPUT_DESKTOP_READY_STABILITY,
            "the first wait for a session must observe the full stability window"
        );
        let second = std::time::Instant::now();
        wait_for_input_desktop_ready_with(&session, || Ok(true)).await;
        assert!(
            second.elapsed() < std::time::Duration::from_millis(250),
            "a second wait for the same session on the Default desktop must not wait again"
        );
    }

    #[test]
    fn desktop_gate_first_spawn_always_waits_even_when_default() {
        assert!(spawn_needs_full_desktop_gate(false, true));
    }

    #[test]
    fn desktop_gate_later_default_spawn_can_start_immediately() {
        assert!(!spawn_needs_full_desktop_gate(true, true));
    }

    #[test]
    fn desktop_gate_later_winlogon_spawn_waits_again() {
        assert!(spawn_needs_full_desktop_gate(true, false));
    }

    #[tokio::test]
    async fn desktop_gate_batch_waiters_share_one_notification() {
        let notify = Arc::new(tokio::sync::Notify::new());
        let first = Arc::clone(&notify);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let waiter = tokio::spawn(async move {
            let waiting = first.notified();
            let _ = ready_tx.send(());
            waiting.await;
            true
        });
        ready_rx.await.expect("waiter armed");
        notify.notify_waiters();
        assert!(waiter.await.expect("waiter joined"));
    }

    fn test_config() -> CapencConfig {
        CapencConfig {
            binary: "arcen-capenc.exe".to_string(),
            output_index: 3,
            adapter_name: Some("VMware SVGA 3D".to_string()),
            adapter_output_index: Some(0),
            device_name: Some(r"\\.\DISPLAY1".to_string()),
            codec: VideoCodec::H264,
            chroma: ChromaSubsampling::Yuv420,
            bit_depth: BitDepth::Eight,
            color_range: ColorRange::Limited,
            color_matrix: ColorMatrix::Bt709,
            transfer: arcen_media::TransferCharacteristics::Bt709,
            color_primaries: arcen_media::ColorPrimaries::Bt709,
            intent: EncodeIntent::default(),
            motion_priority: arcen_media::video::MotionPriority::Detail,
            qp_map: arcen_media::video::QpMapPolicy::default(),
            debug_diagnostics: false,
            encoder_max_bitrate_bps: None,
            fps: 30,
            width: 1920,
            height: 1080,
            encoder: Some(EncoderRequest::SoftwareH264),
            cursor_mode: CursorMode::Host,
            pad_to_even: false,
            session_log_id: CorrelationId::from_uuid_v4_bytes([0; 16]),
            refine: None,
            canvas: None,
        }
    }

    /// The intent token is conditional, and the reason matters: a session that
    /// never asked for a different intent must produce the exact argv it
    /// produced before intent existed, so that an operator diffing two spawn
    /// commands sees a token only where a real request caused one.
    #[test]
    fn build_args_emits_the_intent_token_only_when_it_is_not_the_default() {
        let mut cfg = test_config();
        assert_eq!(cfg.intent, EncodeIntent::Interactive);
        assert!(
            !Capenc::build_args(&cfg)
                .iter()
                .any(|arg| arg.starts_with("intent=")),
            "the default intent must leave the shipped argv untouched"
        );

        cfg.intent = EncodeIntent::Quality;
        assert!(
            Capenc::build_args(&cfg)
                .iter()
                .any(|arg| arg == "intent=quality"),
            "a requested intent must reach the engine verbatim"
        );
        cfg.motion_priority = arcen_media::video::MotionPriority::Motion;
        assert!(
            Capenc::build_args(&cfg)
                .iter()
                .any(|arg| arg == "priority=motion"),
            "a requested motion priority must reach the engine verbatim"
        );
    }

    /// The QP-map token follows the same conditional shape as `intent=`: a
    /// host that never opted into the experiment must produce the argv it
    /// always did, and one that did must have it reach the engine verbatim.
    #[test]
    fn qp_map_token_is_emitted_only_when_it_is_not_the_default() {
        let mut cfg = test_config();
        assert_eq!(cfg.qp_map, arcen_media::video::QpMapPolicy::Off);
        assert!(
            !Capenc::build_args(&cfg)
                .iter()
                .any(|arg| arg.starts_with("qp-map=")),
            "the default policy must leave the shipped argv untouched"
        );

        cfg.qp_map = arcen_media::video::QpMapPolicy::Neutral;
        assert!(
            Capenc::build_args(&cfg)
                .iter()
                .any(|arg| arg == "qp-map=neutral"),
            "the control arm must be selectable, or the benchmark has none"
        );
    }

    #[test]
    fn args_carry_pipeline_encoder_ceiling_only_when_host_resolved_one() {
        let mut cfg = test_config();
        cfg.codec = VideoCodec::H265;
        cfg.chroma = ChromaSubsampling::Yuv444;
        cfg.bit_depth = BitDepth::Ten;
        cfg.color_range = ColorRange::Full;
        cfg.color_matrix = ColorMatrix::Bt709;
        cfg.transfer = TransferCharacteristics::Bt709;
        cfg.color_primaries = ColorPrimaries::Bt709;

        assert!(
            !Capenc::build_args(&cfg)
                .iter()
                .any(|arg| arg.starts_with("max-bitrate=")),
            "a Custom colour match must not infer Grading's ceiling"
        );

        cfg.encoder_max_bitrate_bps =
            arcen_media::video::pipeline_contract(arcen_media::video::PipelineId::Grading)
                .encoder_ceiling_bps();
        assert!(Capenc::build_args(&cfg)
            .iter()
            .any(|arg| arg == "max-bitrate=250000000"));

        cfg.color_matrix = ColorMatrix::Bt2020Ncl;
        cfg.encoder_max_bitrate_bps = Some(500_000_000);
        assert!(
            Capenc::build_args(&cfg)
                .iter()
                .any(|arg| arg == "max-bitrate=500000000"),
            "any future pipeline ceiling, including HDR, must flow through the generic field"
        );

        let auto = test_config();
        assert!(!Capenc::build_args(&auto)
            .iter()
            .any(|arg| arg.starts_with("max-bitrate=")));
    }

    #[test]
    fn media_foundation_admission_counts_only_matching_proofs() {
        let proof = |codec: &str, width: u32| {
            format!(
                "[capenc] ADMITTED version=1 backend=media-foundation-hw codec={codec} \
                 width={width} height=1080 profile=77 encoder=Vendor H.264 Encoder MFT"
            )
        };
        let stdout = [
            proof("h264", 1920),
            proof("h265", 1280),
            "[capenc] ADMITTED version=1 backend=native-nvenc codec=h265 width=1920 \
             height=1080 profile=1 encoder=x"
                .to_string(),
            "noise".to_string(),
        ]
        .join("\n");
        let admission = MediaFoundationAdmission::from_probe_output(&stdout, "", 1920, 1080);
        assert_eq!(admission.codecs(), vec![arcen_media::VideoCodec::H264]);
        assert_eq!(admission.proven[0].encoder_name, "Vendor H.264 Encoder MFT");

        let refused = MediaFoundationAdmission::from_probe_output(
            "",
            "[capenc] MF hardware: no-op\n[capenc] UNAVAILABLE version=1 \
             backend=media-foundation-hw code=hardware_unavailable\n",
            1920,
            1080,
        );
        assert!(refused.codecs().is_empty());
        assert!(
            refused.detail.contains("HardwareUnavailable"),
            "{}",
            refused.detail
        );
    }

    #[test]
    fn embedded_capenc_keeps_windows_encoder_backends() {
        let features = arcen_capenc::compiled_backend_features();
        assert!(
            features.nvenc,
            "single-binary Pier must embed capenc with NVENC enabled"
        );
        assert!(
            features.software_h264,
            "single-binary Pier must embed source-built OpenH264 fallback"
        );
        assert!(
            features.mf_hw,
            "single-binary Pier must embed the Media Foundation hardware encoder (Alpha)"
        );
    }

    fn test_plan() -> ResolvedMediaPlan {
        ResolvedMediaPlan {
            backend: EncoderBackend::OpenH264,
            video: VideoConfiguration::legacy_h264(),
            width: 1920,
            height: 1080,
            fps: 30,
            cursor_mode: CursorMode::Host,
            cursor_in_video: true,
            codecs: arcen_media::CodecSet::from_slice(&[arcen_media::VideoCodec::H264]),
            chroma: arcen_media::ChromaSet::from_slice(&[arcen_media::ChromaSubsampling::Yuv420]),
            bit_depths: arcen_media::BitDepthSet::from_slice(&[arcen_media::BitDepth::Eight]),
            ranges: arcen_media::ColorRangeSet::from_slice(&[arcen_media::ColorRange::Limited]),
        }
    }

    #[test]
    fn capenc_args_pin_the_resolved_adapter_output_and_device() {
        let args = Capenc::build_args(&test_config());

        assert_eq!(
            args,
            [
                "3",
                "h264",
                "30",
                "variant=h264-420-8-limited-bt709",
                "framed-v1",
                "encoder=software-h264",
                "adapter=VMware SVGA 3D",
                "adapter-output=0",
                r"device=\\.\DISPLAY1",
                "cursor=host",
            ]
        );
    }

    #[tokio::test]
    async fn auto_expectation_accepts_openh264_after_parent_geometry_transaction() {
        let mut config = test_config();
        config.encoder = Some(EncoderRequest::Auto);
        let args = Capenc::build_args(&config);
        assert!(args.iter().any(|argument| argument == "encoder=auto"));

        let line = format!(
            "{}\n",
            format_ready_v1(test_plan(), Some(config.session_log_id.as_str()))
        );
        let mut lines = BufReader::new(std::io::Cursor::new(line)).lines();
        let plan = Capenc::wait_for_ready(
            &mut lines,
            Capenc::ready_expectation(&config).expect("valid auto expectation"),
            Duration::from_secs(1),
        )
        .await
        .expect("READY wait must not time out")
        .expect("auto accepts the concrete OpenH264 READY");
        assert_eq!(plan.backend, EncoderBackend::OpenH264);
    }

    #[tokio::test]
    async fn canonical_ready_resolves_authoritative_media_plan() {
        let config = test_config();
        let line = format!(
            "{}\n",
            format_ready_v1(test_plan(), Some(config.session_log_id.as_str()))
        );
        let mut lines = BufReader::new(std::io::Cursor::new(line)).lines();
        let plan = Capenc::wait_for_ready(
            &mut lines,
            Capenc::ready_expectation(&config).expect("valid expectation"),
            Duration::from_secs(1),
        )
        .await
        .expect("READY wait must not time out")
        .expect("canonical READY");
        assert_eq!(plan, test_plan());
    }

    #[tokio::test]
    async fn malformed_or_mismatched_ready_is_terminal() {
        for line in [
            format!(
                "{} codec=h264\n",
                format_ready_v1(test_plan(), Some("00000000-0000-4000-8000-000000000000"))
            ),
            format!(
                "{}\n",
                format_ready_v1(
                    ResolvedMediaPlan {
                        width: 1280,
                        ..test_plan()
                    },
                    Some("00000000-0000-4000-8000-000000000000")
                )
            ),
        ] {
            let config = test_config();
            let mut lines = BufReader::new(std::io::Cursor::new(line)).lines();
            let error = Capenc::wait_for_ready(
                &mut lines,
                Capenc::ready_expectation(&config).expect("valid expectation"),
                Duration::from_secs(1),
            )
            .await
            .expect("READY wait must not time out")
            .expect_err("invalid READY must fail");
            assert!(matches!(error, CapencStartError::ReadyRejected { .. }));
            assert!(error.to_string().contains("raw_ready="));
            assert!(error.to_string().contains("expectation="));
        }
    }

    #[tokio::test]
    async fn typed_native_unavailable_is_preserved_for_parent_fallback() {
        let mut config = test_config();
        config.encoder = Some(EncoderRequest::Auto);
        let notice = BackendUnavailableNotice {
            backend: EncoderBackend::NativeNvenc,
            reason: BackendUnavailableReason::SessionLimit,
        };
        let input = format!("{}\n", format_unavailable_v1(notice));
        let mut lines = BufReader::new(std::io::Cursor::new(input)).lines();
        let error = Capenc::wait_for_ready(
            &mut lines,
            Capenc::ready_expectation(&config).expect("valid expectation"),
            Duration::from_secs(1),
        )
        .await
        .expect("READY wait must not time out")
        .expect_err("UNAVAILABLE precedes any READY");
        assert!(matches!(error, CapencStartError::Unavailable(actual) if actual == notice));
    }

    #[tokio::test]
    async fn disallowed_unavailable_and_eof_before_ready_are_fatal() {
        for input in [
            "[capenc] UNAVAILABLE version=1 backend=openh264 code=not_built\n",
            "",
        ] {
            let config = test_config();
            let mut lines = BufReader::new(std::io::Cursor::new(input)).lines();
            let error = Capenc::wait_for_ready(
                &mut lines,
                Capenc::ready_expectation(&config).expect("valid expectation"),
                Duration::from_secs(1),
            )
            .await
            .expect("READY wait must not time out")
            .expect_err("startup failure must be terminal");
            assert!(matches!(
                error,
                CapencStartError::Fatal(_) | CapencStartError::ExitedBeforeReady { .. }
            ));
        }
    }

    #[tokio::test]
    async fn ready_wait_can_be_bounded_by_timeout() {
        let config = test_config();
        let (_writer, reader) = tokio::io::duplex(16);
        let mut lines = BufReader::new(reader).lines();
        let error = Capenc::wait_for_ready(
            &mut lines,
            Capenc::ready_expectation(&config).expect("valid expectation"),
            Duration::from_millis(1),
        )
        .await
        .expect_err("bounded READY wait must time out");
        assert!(matches!(error, CapencStartError::ReadyTimeout { .. }));
    }

    #[test]
    fn framed_v1_length_is_big_endian() {
        assert_eq!(u32::from_be_bytes([0, 0, 0x10, 0]), 4096);
    }

    #[test]
    fn stable_pipeline_stats_are_visible_at_light_log_tier() {
        assert!(is_pipeline_stats(
            "[capenc] enc_fps=30 avg_encode_ms=4.2 avg_hash_ms=1.4"
        ));
        assert!(!is_pipeline_stats(
            "[capenc] MF: adapter 0 'VMware SVGA 3D'"
        ));
    }

    #[test]
    fn pipeline_stats_are_parsed_into_aggregate_fields() {
        assert_eq!(
            parse_pipeline_stats(
                "[capenc] enc_fps=30 cap_fps=29.5 avg_stage_ms=7.5 max_stage_ms=9.0 \
                 avg_readback_ms=2.0 max_readback_ms=3.0 avg_conversion_ms=5.5 \
                 max_conversion_ms=6.0 avg_encode_ms=2.1 max_encode_ms=4.2 slow=1 dropped=2"
            ),
            PipelineStats {
                encoder_fps: Some(30.0),
                capture_fps: Some(29.5),
                average_stage_ms: Some(7.5),
                maximum_stage_ms: Some(9.0),
                average_readback_ms: Some(2.0),
                maximum_readback_ms: Some(3.0),
                average_conversion_ms: Some(5.5),
                maximum_conversion_ms: Some(6.0),
                average_encode_ms: Some(2.1),
                maximum_encode_ms: Some(4.2),
                slow_frames: Some(1),
                dropped_frames: Some(2),
                ..PipelineStats::default()
            }
        );
    }

    /// The exact line `hosts/capenc/src/win.rs::run_encode` emits once per
    /// second, so a field rename on either side fails here rather than in a
    /// lab log nobody can re-run.
    const FULL_PIPELINE_LINE: &str = "[capenc] enc_fps=27 cap_fps=9 avg_stage_ms=13.40 \
         max_stage_ms=18.10 avg_copy_ms=1.20 max_copy_ms=2.30 \
         avg_readback_ms=2.10 max_readback_ms=3.40 \
         avg_conversion_ms=10.80 max_conversion_ms=12.90 avg_mirror_ms=2.60 \
         max_mirror_ms=4.10 avg_encode_ms=6.20 max_encode_ms=11.30 \
         fresh_encode_count=9 avg_fresh_encode_ms=9.80 max_fresh_encode_ms=14.20 \
         restaged_encode_count=18 avg_restaged_encode_ms=4.40 \
         max_restaged_encode_ms=7.10 blank_encode_count=0 avg_blank_encode_ms=0.00 \
         max_blank_encode_ms=0.00 avg_restage_ms=3.10 max_restage_ms=5.20 \
         restage_copied=3 restage_skipped=15 restage_unavailable=0 kbps=41000 \
         capture_new=9 capture_empty=181 encode_submitted=27 encode_skipped_no_new=0 \
         timeout=180 cursor_only=1 want_idr=false";

    #[test]
    fn pipeline_stats_split_fresh_from_restaged_encode_cost() {
        let stats = parse_pipeline_stats(FULL_PIPELINE_LINE);
        assert_eq!(stats.fresh_encode_count, Some(9));
        assert_eq!(stats.average_fresh_encode_ms, Some(9.80));
        assert_eq!(stats.maximum_fresh_encode_ms, Some(14.20));
        assert_eq!(stats.restaged_encode_count, Some(18));
        assert_eq!(stats.average_restaged_encode_ms, Some(4.40));
        assert_eq!(stats.maximum_restaged_encode_ms, Some(7.10));
        assert_eq!(stats.blank_encode_count, Some(0));
        assert_eq!(stats.average_blank_encode_ms, Some(0.0));
        assert_eq!(stats.maximum_blank_encode_ms, Some(0.0));
        // The legacy aggregate must keep meaning exactly what it meant, or a
        // hardware comparison against the pre-split runs stops being valid.
        assert_eq!(stats.average_encode_ms, Some(6.20));
        assert_eq!(stats.maximum_encode_ms, Some(11.30));
        // Fresh must be dearer than restaged here, and every submission must
        // be accounted for by exactly one bucket.
        assert!(stats.average_fresh_encode_ms > stats.average_restaged_encode_ms);
        assert_eq!(
            stats.fresh_encode_count.unwrap()
                + stats.restaged_encode_count.unwrap()
                + stats.blank_encode_count.unwrap(),
            stats.encode_submitted.unwrap()
        );
    }

    #[test]
    fn pipeline_stats_carry_whole_frame_copy_and_capture_outcomes() {
        let stats = parse_pipeline_stats(FULL_PIPELINE_LINE);
        assert_eq!(stats.average_copy_ms, Some(1.20));
        assert_eq!(stats.maximum_copy_ms, Some(2.30));
        // The DXGI-held copy is a small fraction of the whole readback, which
        // is exactly the evidence that the release-early split is working.
        assert!(stats.average_copy_ms < stats.average_readback_ms);
        assert!(stats.average_copy_ms < stats.average_stage_ms);
        assert_eq!(stats.average_mirror_ms, Some(2.60));
        assert_eq!(stats.maximum_mirror_ms, Some(4.10));
        assert_eq!(stats.average_restage_ms, Some(3.10));
        assert_eq!(stats.maximum_restage_ms, Some(5.20));
        // Every republish is accounted for: copied, skipped because the slot
        // already held the newest generation, or unavailable.
        assert_eq!(stats.restage_copied, Some(3));
        assert_eq!(stats.restage_skipped, Some(15));
        assert_eq!(stats.restage_unavailable, Some(0));
        assert_eq!(
            stats.restage_copied.unwrap()
                + stats.restage_skipped.unwrap()
                + stats.restage_unavailable.unwrap(),
            stats.restaged_encode_count.unwrap()
        );
        assert_eq!(stats.capture_new_frames, Some(9));
        assert_eq!(stats.capture_empty_polls, Some(181));
        assert_eq!(stats.capture_timeouts, Some(180));
        assert_eq!(stats.capture_cursor_only, Some(1));
        assert_eq!(stats.encode_submitted, Some(27));
        assert_eq!(stats.encode_skipped_no_new, Some(0));
        assert_eq!(stats.kilobits_per_second, Some(41_000));
    }

    #[test]
    fn pipeline_stats_detail_is_level_three_and_absent_from_production_level_zero() {
        let production = OperationalProfile::Critical;
        let debug = OperationalProfile::Debug;
        assert!(!production.includes(pipeline_snapshot_profile()));
        assert!(!production.includes(pipeline_detail_profile()));
        assert!(debug.includes(pipeline_snapshot_profile()));
        assert!(debug.includes(pipeline_detail_profile()));
        // Detail is strictly noisier than the operational aggregate, so an
        // operator on Level 2 keeps the summary without the optimization spam.
        assert!(!OperationalProfile::Info.includes(pipeline_detail_profile()));
        assert!(OperationalProfile::Info.includes(pipeline_snapshot_profile()));
        assert!(PIPELINE_SUBMISSION_DETAIL_FIELDS <= arcen_telemetry::MAX_STRUCTURED_FIELDS);
        assert!(PIPELINE_COPY_DETAIL_FIELDS <= arcen_telemetry::MAX_STRUCTURED_FIELDS);
        assert!(PIPELINE_LOOP_DETAIL_FIELDS <= arcen_telemetry::MAX_STRUCTURED_FIELDS);
    }

    #[test]
    fn pipeline_stats_reject_unparseable_metrics_instead_of_defaulting_to_zero() {
        let stats = parse_pipeline_stats(
            "[capenc] enc_fps=30 fresh_encode_count=nan avg_fresh_encode_ms= \
             restaged_encode_count=18",
        );
        assert_eq!(stats.encoder_fps, Some(30.0));
        assert_eq!(stats.fresh_encode_count, None);
        assert_eq!(stats.average_fresh_encode_ms, None);
        assert_eq!(stats.restaged_encode_count, Some(18));
    }

    #[test]
    fn pipeline_stats_update_the_live_snapshot() {
        let telemetry = PipelineTelemetry::default();
        telemetry.record(&parse_pipeline_stats(
            "[capenc] enc_fps=8 cap_fps=9 avg_stage_ms=108.5 max_stage_ms=140 \
             avg_readback_ms=18.5 max_readback_ms=24 avg_conversion_ms=90 \
             max_conversion_ms=116 avg_encode_ms=2.5 max_encode_ms=4 slow=3 dropped=2 \
             busy_ms=998",
        ));
        assert_eq!(
            telemetry.snapshot(),
            PipelineTelemetrySnapshot {
                encoder_fps: 8.0,
                capture_fps: 9.0,
                capture_behind: None,
                busy_ms: Some(998),
                average_stage_ms: 108.5,
                maximum_stage_ms: 140.0,
                average_readback_ms: 18.5,
                maximum_readback_ms: 24.0,
                average_conversion_ms: 90.0,
                maximum_conversion_ms: 116.0,
                average_encode_ms: 2.5,
                maximum_encode_ms: 4.0,
                slow_frames: 3,
                dropped_frames: 2,
            }
        );
        // That line reported no capture counters: it proved nothing.
        assert_eq!(telemetry.take_content_fps(), None);
        let still = "[capenc] enc_fps=4 cap_fps=3 capture_new=3 capture_empty=57 \
                     raw_superseded=0 encode_submitted=4 encode_skipped_no_new=56";
        let busy = "[capenc] enc_fps=20 cap_fps=60 capture_new=60 capture_empty=0 \
                    raw_superseded=40 encode_submitted=20 encode_skipped_no_new=0";
        // Two still seconds in one health window.
        telemetry.record(&parse_pipeline_stats(still));
        telemetry.record(&parse_pipeline_stats(still));
        assert_eq!(telemetry.take_content_fps(), Some(3));
        // A busy second the encoder fell behind in, then a still one: the
        // latest line alone would have excused the busy second.
        telemetry.record(&parse_pipeline_stats(busy));
        telemetry.record(&parse_pipeline_stats(still));
        assert_eq!(telemetry.take_content_fps(), None);
    }

    #[tokio::test]
    async fn lost_encoded_au_suppresses_chain_until_idr_without_storming() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let idr = IdrRequester::new(tx);
        let queue = VideoQueue::new(1);
        let frame = |value, keyframe| EncodedFrame {
            data: vec![value],
            keyframe,
            timestamp_ms: 0,
            refine: None,
            canvas: false,
        };
        assert!(enqueue_encoded_frame(&queue, &idr, frame(1, false)));
        assert!(enqueue_encoded_frame(&queue, &idr, frame(2, false)));
        assert!(queue.awaiting_keyframe());
        assert_eq!(queue.len(), 0);
        assert!(enqueue_encoded_frame(&queue, &idr, frame(3, false)));
        assert!(matches!(rx.try_recv(), Ok("capenc_queue_drop")));
        assert!(
            rx.try_recv().is_err(),
            "repeated losses must coalesce behind one pending IDR"
        );
        assert_eq!(queue.len(), 0);

        assert!(enqueue_encoded_frame(&queue, &idr, frame(9, true)));
        assert!(!queue.awaiting_keyframe());
        assert_eq!(queue.pop().await.unwrap().data, vec![9]);
    }

    #[tokio::test]
    async fn capenc_eof_closes_frame_queue() {
        let (reader, writer) = tokio::io::duplex(16);
        drop(writer);
        let frames = Arc::new(VideoQueue::new(1));
        let (tx, _rx) = mpsc::unbounded_channel();
        read_length_prefixed(
            reader,
            VideoCodec::H264,
            frames.clone(),
            IdrRequester::new(tx),
        )
        .await;
        assert!(frames.pop().await.is_none());
    }

    #[tokio::test]
    async fn oversized_or_truncated_access_unit_is_terminal() {
        for bytes in [
            (MAX_AU_BYTES + 1).to_be_bytes().to_vec(),
            [4u32.to_be_bytes().as_slice(), &[0, 0]].concat(),
        ] {
            let (mut writer, reader) = tokio::io::duplex(16);
            let frames = Arc::new(VideoQueue::new(1));
            let (tx, _rx) = mpsc::unbounded_channel();
            let task = tokio::spawn(read_length_prefixed(
                reader,
                VideoCodec::H264,
                frames.clone(),
                IdrRequester::new(tx),
            ));
            writer.write_all(&bytes).await.expect("write test bytes");
            drop(writer);
            task.await.expect("reader task");
            assert!(frames.pop().await.is_none());
        }
    }

    #[test]
    fn idr_requests_use_separate_unbounded_mailbox() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let idr = IdrRequester::new(tx);
        assert!(idr.request("first_loss"));
        assert!(idr.request("client_request_full_frame"));
        assert!(matches!(rx.try_recv(), Ok("first_loss")));
        assert!(matches!(rx.try_recv(), Ok("client_request_full_frame")));
    }

    #[tokio::test]
    async fn stdout_eof_closes_frame_queue_after_draining() {
        let (mut writer, reader) = tokio::io::duplex(64);
        let frames = Arc::new(VideoQueue::new(1));
        let (tx, _rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(read_length_prefixed(
            reader,
            VideoCodec::H264,
            frames.clone(),
            IdrRequester::new(tx),
        ));
        let au = [0, 0, 0, 1, 0x65];
        writer
            .write_all(&(au.len() as u32).to_be_bytes())
            .await
            .unwrap();
        writer.write_all(&au).await.unwrap();
        drop(writer);
        task.await.unwrap();

        assert_eq!(frames.pop().await.unwrap().data, au);
        assert!(frames.pop().await.is_none());
    }

    #[tokio::test]
    async fn a_full_frame_queue_stalls_the_reader_instead_of_dropping() {
        let (mut writer, reader) = tokio::io::duplex(256);
        let frames = Arc::new(VideoQueue::new(1));
        let (tx, mut idr_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(read_length_prefixed(
            reader,
            VideoCodec::H264,
            frames.clone(),
            IdrRequester::new(tx),
        ));
        for nal in [0x65_u8, 0x41] {
            let au = [0, 0, 0, 1, nal];
            writer
                .write_all(&(au.len() as u32).to_be_bytes())
                .await
                .unwrap();
            writer.write_all(&au).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(frames.len(), 1, "the second AU waits in the reader");
        assert_eq!(frames.pop().await.unwrap().data[4], 0x65);
        assert_eq!(frames.pop().await.unwrap().data[4], 0x41);
        assert!(idr_rx.try_recv().is_err(), "nothing was dropped");
        drop(writer);
        task.await.unwrap();
    }

    fn refine_forward(operator_enabled: bool) -> RefineForward {
        RefineForward {
            operator_enabled,
            deck: Some(arcen_protocol::refine::LosslessRefineCapability {
                domains: vec!["rgb".into()],
                codecs: vec!["delta-zstd1".into()],
            }),
        }
    }

    /// Exact still image reaches capenc only on a plan the shared rule
    /// grants: a ten-bit 4:4:4 capture, the operator's switch on and a Deck
    /// that asked. Every other capture keeps its framed-v1 argv.
    #[test]
    fn capenc_gets_refinement_arguments_only_on_a_granted_plan() {
        let grading = CapencConfig {
            codec: VideoCodec::H265,
            chroma: ChromaSubsampling::Yuv444,
            bit_depth: BitDepth::Ten,
            color_range: ColorRange::Full,
            encoder: Some(EncoderRequest::Auto),
            refine: Some(refine_forward(true)),
            ..test_config()
        };
        let argv = Capenc::build_args(&grading);
        if REFINE_COMPILED {
            assert!(grading.refine_plan().is_on());
            for token in ["framed-v2", "refine=on", "refine-scope=1:1:1"] {
                assert!(argv.iter().any(|arg| arg == token), "{token}: {argv:?}");
            }
            assert!(!argv.iter().any(|arg| arg == "framed-v1"), "{argv:?}");
        }
        let hdr = CapencConfig {
            transfer: arcen_media::TransferCharacteristics::Pq,
            color_primaries: arcen_media::ColorPrimaries::Bt2020,
            color_matrix: ColorMatrix::Bt2020Ncl,
            refine: Some(refine_forward(true)),
            ..grading
        };
        assert_eq!(hdr.refine_plan().is_on(), REFINE_COMPILED);
        let off = |config: &CapencConfig| {
            let argv = Capenc::build_args(config);
            assert!(argv.iter().any(|arg| arg == "framed-v1"), "{argv:?}");
            assert!(
                !argv.iter().any(|arg| arg.starts_with("refine")),
                "{argv:?}"
            );
            config.refine_plan()
        };
        let operator_off = CapencConfig {
            refine: Some(refine_forward(false)),
            ..test_config()
        };
        let mut eight_bit = test_config();
        eight_bit.refine = Some(refine_forward(true));
        let multi = CapencConfig {
            bit_depth: BitDepth::Ten,
            chroma: ChromaSubsampling::Yuv444,
            refine: None,
            canvas: None,
            ..test_config()
        };
        if REFINE_COMPILED {
            assert_eq!(
                off(&operator_off),
                arcen_media::refine::RefinePlan::Off(
                    arcen_media::refine::RefineOffReason::OperatorOff
                )
            );
            assert_eq!(
                off(&eight_bit),
                arcen_media::refine::RefinePlan::Off(
                    arcen_media::refine::RefineOffReason::EightBit
                )
            );
        }
        assert_eq!(
            off(&multi),
            arcen_media::refine::RefinePlan::Off(
                arcen_media::refine::RefineOffReason::MultiMonitor
            )
        );
    }

    fn refine_scope() -> arcen_protocol::refine::RefineScope {
        arcen_protocol::refine::RefineScope {
            monitor_id: 1,
            topology_generation: 1,
            stream_epoch: 1,
            generation: std::num::NonZeroU32::new(2).unwrap(),
        }
    }

    fn refine_barrier() -> Vec<u8> {
        arcen_protocol::refine::RefineBarrier {
            scope: refine_scope(),
            reason: arcen_protocol::refine::BarrierReason::Recovery,
            contract: arcen_protocol::refine::RefineContractBytes {
                domain: 1,
                depth: 10,
                transfer: 1,
                primaries: 1,
                matrix: 0,
                range: 1,
                chroma: 2,
            },
            source_width: 160,
            source_height: 160,
        }
        .encode()
    }

    fn refine_fence(fence: u64, block: u32) -> Vec<u8> {
        arcen_protocol::refine::RefineFence {
            scope: refine_scope(),
            fence,
            block_count: 100,
            invalidated: arcen_protocol::refine::BlockRuns::from_sorted_indices([block]),
        }
        .encode()
    }

    /// R1-08: a video-lane record the carry cannot use costs the
    /// generation, and the reader asks capenc for a new one.
    #[tokio::test]
    async fn a_refinement_record_that_does_not_decode_asks_capenc_to_start_over() {
        use arcen_media::capenc_stream::{encode_record, CapencRecordKind};
        let (mut writer, reader) = tokio::io::duplex(4096);
        let frames = Arc::new(VideoQueue::new(4));
        let (tx, _idr_rx) = mpsc::unbounded_channel();
        let (lane_tx, _lane_rx) = mpsc::channel(4);
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        let target = RefineTarget {
            carry: Arc::new(std::sync::Mutex::new(
                arcen_protocol::refine::carry::RefineVideoCarry::new(),
            )),
            lane: lane_tx,
            control: control_tx,
        };
        let task = tokio::spawn(read_framed_v2(
            reader,
            VideoCodec::H264,
            frames.clone(),
            IdrRequester::new(tx),
            Some(target),
        ));
        let mut truncated = refine_fence(1, 3);
        truncated.truncate(truncated.len() - 2);
        for record in [
            encode_record(CapencRecordKind::RefineVideo, &truncated).unwrap(),
            encode_record(CapencRecordKind::AccessUnit, &[0, 0, 0, 1, 0x41]).unwrap(),
        ] {
            writer.write_all(&record).await.unwrap();
        }
        drop(writer);
        task.await.unwrap();
        let frame = frames.pop().await.expect("frame");
        assert!(frame.refine.expect("tagged").take().is_empty());
        assert_eq!(
            control_rx.try_recv().ok(),
            Some(arcen_media::capenc_control::CapencControlCommand::RefineReset)
        );
    }

    /// A refining capenc's fences ride with the frame they precede, and a
    /// frame that was dropped downstream hands its fences to the next one
    /// written (ADR 0016 R2); tiles go to the refine queue.
    #[tokio::test]
    async fn the_framed_v2_reader_never_loses_a_fence() {
        use arcen_media::capenc_stream::{encode_record, CapencRecordKind};
        let (mut writer, reader) = tokio::io::duplex(4096);
        let frames = Arc::new(VideoQueue::new(4));
        let (tx, _idr_rx) = mpsc::unbounded_channel();
        let (lane_tx, mut lane_rx) = mpsc::channel(4);
        let (control_tx, _control_rx) = mpsc::unbounded_channel();
        let target = RefineTarget {
            carry: Arc::new(std::sync::Mutex::new(
                arcen_protocol::refine::carry::RefineVideoCarry::new(),
            )),
            lane: lane_tx,
            control: control_tx,
        };
        let task = tokio::spawn(read_framed_v2(
            reader,
            VideoCodec::H264,
            frames.clone(),
            IdrRequester::new(tx),
            Some(target),
        ));
        let records = [
            encode_record(CapencRecordKind::RefineVideo, &refine_barrier()).unwrap(),
            encode_record(CapencRecordKind::AccessUnit, &[0, 0, 0, 1, 0x65]).unwrap(),
            encode_record(CapencRecordKind::RefineLane, &[0x0B, 7]).unwrap(),
            encode_record(CapencRecordKind::RefineVideo, &refine_fence(1, 2)).unwrap(),
            encode_record(CapencRecordKind::AccessUnit, &[0, 0, 0, 1, 0x41]).unwrap(),
            encode_record(CapencRecordKind::AccessUnit, &[0, 0, 0, 1, 0x41]).unwrap(),
        ];
        for record in records {
            writer.write_all(&record).await.unwrap();
        }
        drop(writer);
        task.await.unwrap();
        let first = frames.pop().await.expect("first frame");
        assert_eq!(
            first.refine.as_ref().expect("tagged").take(),
            vec![refine_barrier()],
            "a barrier precedes its own frame"
        );
        assert_eq!(lane_rx.recv().await.unwrap(), vec![0x0B, 7]);
        // The second frame is dropped before it is written: the third one
        // written carries its fence.
        let _dropped = frames.pop().await.expect("second frame");
        let third = frames.pop().await.expect("third frame");
        assert_eq!(
            third.refine.expect("tagged").take(),
            vec![refine_fence(1, 2)]
        );
    }

    /// Input positions never queue for capenc's stdin: one line waits, and
    /// a newer one replaces it.
    #[test]
    fn a_canvas_input_line_waits_one_deep_and_the_newest_wins() {
        use arcen_media::capenc_control::CapencControlCommand;
        let slot = CanvasInputSlot::default();
        let line = |x| CapencControlCommand::CanvasInput {
            monitor_id: 0,
            topology_generation: 0,
            x,
            y: 1,
        };
        for x in 0..100 {
            slot.put(line(x));
        }
        assert_eq!(slot.take(), Some(line(99)));
        assert_eq!(slot.take(), None);
    }

    /// A canvas reset and two frames of its generation, as capenc writes
    /// them.
    fn canvas_generation() -> [Vec<u8>; 3] {
        use arcen_protocol::canvas::{
            canvas_block_count, CanvasCommand, CanvasFrame, CanvasPixelFormat, CanvasRect,
            CanvasReset, CanvasResetReason, CanvasScope,
        };
        let scope = CanvasScope {
            monitor_id: 0,
            topology_generation: 0,
            stream_epoch: 0,
            generation: std::num::NonZeroU32::new(1).unwrap(),
        };
        let frame = |fence: u64| {
            CanvasFrame {
                scope,
                fence,
                timestamp_ms: 0,
                block_count: canvas_block_count(64, 32),
                commands: vec![CanvasCommand::Fill {
                    rect: CanvasRect {
                        x: 0,
                        y: 0,
                        width: 64,
                        height: 32,
                    },
                    rgb: [1, 2, 3],
                }],
            }
            .encode()
            .unwrap()
        };
        [
            CanvasReset {
                scope,
                reason: CanvasResetReason::Start,
                format: CanvasPixelFormat::Bgra8,
                width: 64,
                height: 32,
            }
            .encode()
            .unwrap(),
            frame(1),
            frame(2),
        ]
    }

    /// A canvas frame behind a stalled consumer waits in the reader past
    /// `VIDEO_ROOM_WAIT` for as long as the path stalls, then goes out in
    /// order: no drop, so no `IDR` and no new canvas generation (ADR 0028
    /// §11). The reset never waits.
    #[tokio::test]
    async fn a_canvas_frame_waits_for_a_stalled_consumer_without_a_new_generation() {
        use arcen_media::capenc_stream::{encode_record, CapencRecordKind};
        let (mut writer, reader) = tokio::io::duplex(1 << 16);
        let frames = Arc::new(VideoQueue::new(1));
        let (tx, mut idr_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(read_framed_v2(
            reader,
            VideoCodec::H264,
            frames.clone(),
            IdrRequester::new(tx),
            None,
        ));
        let records = canvas_generation();
        for record in &records {
            writer
                .write_all(&encode_record(CapencRecordKind::Canvas, record).unwrap())
                .await
                .unwrap();
        }
        tokio::time::sleep(arcen_media::video::VIDEO_ROOM_WAIT + Duration::from_millis(300)).await;
        assert_eq!(frames.len(), 1, "the frames wait in the reader");
        assert!(idr_rx.try_recv().is_err(), "nothing was dropped");
        for record in &records {
            let frame = frames.pop().await.expect("in order");
            assert!(frame.canvas);
            assert_eq!(&frame.data, record);
        }
        assert!(idr_rx.try_recv().is_err(), "no new generation");
        drop(writer);
        task.await.unwrap();
    }

    /// How long a fixture may take to start. PowerShell on a loaded test
    /// runner, or just after a reboot, can take several seconds; this bounds
    /// a hung start without racing a slow one.
    const FIXTURE_START_DEADLINE: Duration = Duration::from_secs(60);

    /// The graceful-shutdown deadline once the fixture is listening. It
    /// times only the shutdown: `STOP` sent, read, and the process reaped.
    const FIXTURE_SHUTDOWN_DEADLINE: Duration = Duration::from_secs(10);

    async fn spawn_shutdown_fixture(script: &str) -> (Child, mpsc::Sender<StdinCommand>) {
        spawn_shutdown_fixture_with(script, Stdio::null()).await
    }

    /// A fixture that writes `READY` once PowerShell is running its script,
    /// returned only after that line has been read.
    async fn spawn_ready_shutdown_fixture(script: &str) -> (Child, mpsc::Sender<StdinCommand>) {
        let script = format!("[Console]::Out.WriteLine('READY'); [Console]::Out.Flush(); {script}");
        let (mut child, control) = spawn_shutdown_fixture_with(&script, Stdio::piped()).await;
        let stdout = child.stdout.take().expect("fixture stdout");
        let ready = tokio::time::timeout(
            FIXTURE_START_DEADLINE,
            BufReader::new(stdout).lines().next_line(),
        )
        .await
        .expect("the fixture starts within the deadline")
        .expect("fixture stdout");
        assert_eq!(ready.as_deref(), Some("READY"));
        (child, control)
    }

    /// PowerShell running `script`, with the machine's own Windows folder in
    /// its environment. `system_paths::machine_folders_ignore_the_environment`
    /// plants false folders in this test process's environment, and
    /// PowerShell cannot start under a false `SystemRoot` ("Loading managed
    /// Windows PowerShell failed with error 8009001d"): a fixture that never
    /// ran would still have exited, and passed as a graceful shutdown.
    fn fixture_powershell(script: &str) -> Command {
        let windows = crate::system_paths::windows_dir();
        let mut command = Command::new("powershell.exe");
        command
            .args(["-NoProfile", "-Command", script])
            .env("SystemRoot", &windows)
            .env("windir", &windows);
        command
    }

    async fn spawn_shutdown_fixture_with(
        script: &str,
        stdout: Stdio,
    ) -> (Child, mpsc::Sender<StdinCommand>) {
        let mut child = fixture_powershell(script)
            .stdin(Stdio::piped())
            .stdout(stdout)
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn shutdown fixture");
        let stdin = child.stdin.take().expect("fixture stdin");
        let (idr_tx, idr_rx) = mpsc::unbounded_channel();
        drop(idr_tx);
        let (tx, rx) = mpsc::channel(1);
        let (_refine_tx, refine_rx) = mpsc::unbounded_channel();
        tokio::spawn(write_stdin(
            stdin,
            idr_rx,
            rx,
            refine_rx,
            Arc::new(CanvasInputSlot::default()),
        ));
        (child, tx)
    }

    #[tokio::test]
    async fn normal_and_resize_shutdown_reap_gracefully() {
        for _ in 0..2 {
            let (mut child, control) = spawn_ready_shutdown_fixture(
                "$line = [Console]::In.ReadLine(); if ($line -eq 'STOP') { exit 0 } else { exit 7 }",
            )
            .await;
            assert_eq!(
                shutdown_child(&mut child, &control, FIXTURE_SHUTDOWN_DEADLINE).await,
                ChildShutdown::Graceful
            );
            let status = child
                .try_wait()
                .expect("reaped child status")
                .expect("the child has exited");
            assert_eq!(status.code(), Some(0), "the child read STOP");
        }
    }

    #[tokio::test]
    async fn shutdown_tolerates_a_broken_control_pipe() {
        let (mut child, control) = spawn_shutdown_fixture("exit 0").await;
        let status = tokio::time::timeout(FIXTURE_START_DEADLINE, child.wait())
            .await
            .expect("the fixture exits within the deadline")
            .expect("fixture status");
        assert_eq!(status.code(), Some(0), "the fixture ran its script");
        assert_eq!(
            shutdown_child(&mut child, &control, FIXTURE_SHUTDOWN_DEADLINE).await,
            ChildShutdown::Graceful
        );
    }

    #[tokio::test]
    async fn shutdown_force_kills_only_after_timeout() {
        let (mut child, control) = spawn_shutdown_fixture("Start-Sleep -Seconds 30").await;
        assert_eq!(
            shutdown_child(&mut child, &control, Duration::from_millis(50)).await,
            ChildShutdown::Forced
        );
    }

    #[tokio::test]
    async fn shutdown_timeout_includes_a_blocked_control_send() {
        let mut child = fixture_powershell("Start-Sleep -Seconds 30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn shutdown fixture");
        let (control, _receiver) = mpsc::channel(1);
        control.send(StdinCommand::Bitrate(1)).await.unwrap();

        assert_eq!(
            shutdown_child(&mut child, &control, Duration::from_millis(50)).await,
            ChildShutdown::Forced
        );
    }
}
