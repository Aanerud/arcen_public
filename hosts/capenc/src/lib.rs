// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
// arcen-capenc — fused capture+encode helper.
//
// One native process per host that captures the desktop and encodes it on
// the SAME GPU with zero host pixel copies, writing Annex-B H.264/HEVC
// access units to stdout for the Python server (server/capenc_backend.py).
// stdin carries one-word commands ("IDR" = force keyframe); stderr carries
// diagnostics + a 1 Hz stats line. The wire/CLI contract is identical on
// every platform:
//
//   arcen-capenc <output_index> <codec> [fps] [yuv444] [framed-v1]
//                      [selftest [WxH]]
//
// stdout defaults to raw Annex-B for the deployed Python host. `framed-v1`
// switches stdout to repeated `u32_be payload_len || Annex-B AU` records for
// native hosts; pipe reads never need to guess where a child write ended.
//
// Platform backends:
//   Windows: DXGI Desktop Duplication -> NVENC via D3D11 (win.rs, nvenc.rs)
//   Linux:   NvFBC SHARED_CUDA        -> NVENC via CUDA  (linux.rs, nvenc_cuda.rs)
//
// NVIDIA entry points are loaded at runtime (LoadLibrary / dlopen) with
// vendored struct definitions — no NVENC SDK, no CUDA toolkit, no NVIDIA
// build-time dependencies at all.

pub mod admission_probe;

/// Environment variable naming the capture GPU by PCI address
/// (`0000:00:10.0`). The Linux Pier sets it for a dedicated session to the GPU
/// its X server drives; capenc then opens CUDA on that device instead of
/// ordinal 0.
pub const CAPTURE_GPU_PCI_ENV: &str = arcen_media::video::capture_handoff::ENCODER_GPU_PCI_ENV;

/// The operator's CUDA ordinal for capture when no PCI address is named.
pub const CUDA_DEVICE_ENV: &str = "ARCEN_CUDA_DEVICE";

// Vendored NVENC bindings (bindgen output, patched to fixed-width LONG/GUID
// so the layout is correct on both windows-x64 and linux-x64).
#[cfg(feature = "nvenc")]
#[allow(warnings)]
mod nvenc_sys;

// `capenc probe-matrix`: pure report-shaping/aggregation logic, deliberately
// free of any `windows`/`nvenc_sys` type so it compiles and is unit-testable
// in every feature/OS combination this crate builds (see the module doc).
// The real per-backend trial calls it is fed live in `win.rs`.
mod probe_matrix;

#[cfg(any(windows, test))]
mod frame_policy;
#[cfg(all(feature = "nvenc", windows))]
mod nvenc;
mod nvenc_policy;
/// Keel damage to NVENC QP-map translation. Built on any target so the
/// geometry and the Keel block-size invariant stay under test everywhere,
/// not only where NVENC happens to compile.
mod qp_map;
#[cfg(all(any(feature = "nvenc", feature = "software-h264"), windows))]
mod secure_feed;
#[cfg(all(any(feature = "nvenc", feature = "software-h264"), windows))]
pub use secure_feed::{owned_by_local_system, secure_desktop_showing, FeedPoll, LiveFeed};
#[cfg(all(any(feature = "nvenc", feature = "software-h264"), windows))]
mod even_pad;
#[cfg(all(any(feature = "nvenc", feature = "software-h264"), windows))]
mod wgc;
#[cfg(windows)]
mod win;
/// Research diagnostic for genuine >8bpc source capture. See
/// `docs/architecture/color-fidelity.md`.
#[cfg(windows)]
mod win_color_probe;
/// Exact still image on the Windows FP16 NVENC path (ADR 0016).
#[cfg(all(feature = "nvenc", windows))]
mod win_refine;

#[cfg(all(feature = "mf-hw", windows))]
mod mf_encoder;
#[cfg(all(feature = "software-h264", windows))]
mod win_mf;
#[cfg(all(feature = "mf-hw", windows))]
mod win_mf_hw;

#[cfg(all(feature = "nvenc", target_os = "linux"))]
mod linux;
#[cfg(any(target_os = "linux", test))]
mod linux_policy;
// Compiled for the NVENC build as well as the software one.
//
// XShm is the only route to more than eight bits per channel on Linux --
// NvFBC has no ten-bit buffer format (see `linux::nvfbc`'s own constants) --
// so the ten-bit NVENC path needs this module too, not just the software
// encoder it was originally written for.
#[cfg(all(feature = "nvenc", target_os = "linux"))]
mod conversion_pool;
#[cfg(all(any(feature = "software-h264", feature = "nvenc"), target_os = "linux"))]
mod linux_x11;
#[cfg(all(feature = "nvenc", target_os = "linux"))]
mod nvenc_cuda;
// Wayland provider capture (`wayland` feature). The portable lease, layout,
// hand-off and evidence modules also build under `test` on every target.
#[cfg(any(test, all(feature = "wayland", target_os = "linux")))]
mod wayland;

/// Creates or resizes a remote-monitor session's virtual output (see
/// `wayland::materialise`); used by the Linux Pier's session agent.
#[cfg(all(feature = "wayland", target_os = "linux"))]
pub use wayland::materialise::{materialise_virtual_output, MaterialisedOutput};

#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
use std::io::BufRead;
use std::io::Write;
#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Whether the Linux Xorg capture backend selected for `bit_depth` copies and
/// converts every frame on the CPU (the depth-30 XShm path), and so is bound
/// by `arcen_media::video::host_converted_capture_fits`. The eight-bit NvFBC
/// path stays on the GPU and has no such budget.
#[cfg(target_os = "linux")]
#[must_use]
pub const fn linux_capture_is_host_converted(bit_depth: arcen_media::BitDepth) -> bool {
    matches!(
        linux_policy::linux_capture_backend(bit_depth),
        linux_policy::LinuxCaptureBackend::XShm
    )
}

/// Whether the Linux capture backend selected for `bit_depth` can composite
/// the host cursor into captured frames.
///
/// NvFBC owns the eight-bit fast path and can include the cursor. The
/// depth-30 XShm path deliberately captures only root-window pixels, so its
/// cursor must remain client-local.
#[cfg(target_os = "linux")]
#[must_use]
pub const fn linux_capture_supports_host_cursor(bit_depth: arcen_media::BitDepth) -> bool {
    matches!(
        linux_policy::linux_capture_backend(bit_depth),
        linux_policy::LinuxCaptureBackend::NvFbc
    )
}
#[cfg(any(
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
use std::sync::Arc;
use std::sync::OnceLock;
#[cfg(any(
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
use std::time::Duration;

#[cfg(any(test, windows, target_os = "linux"))]
use arcen_media::video::EncoderBackend;
#[cfg(any(test, windows, target_os = "linux"))]
use arcen_media::video::MotionPriority;
#[cfg(any(windows, target_os = "linux"))]
use arcen_media::video::{
    format_unavailable_v1, BackendUnavailableNotice, BackendUnavailableReason,
};
#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
use arcen_media::video::{
    resolve_media_plan, BackendAvailability, BackendCandidate, BackendLimits, EncoderRequest,
    MediaRequest, ResolvedMediaPlan,
};
#[cfg(any(test, windows, target_os = "linux"))]
use arcen_media::EncodeIntent;
#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
use arcen_media::{VideoCodec, VideoConfiguration};
#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
use arcen_protocol::messages::CursorMode;
// The colour vocabulary is unconditional: `ColorSpec` is part of capenc's
// public surface, so it must exist on every platform and feature combination
// even where no encoder is compiled in.
use arcen_media::video::{ColorTransform, VideoVariant};
use arcen_media::{
    BitDepth, ChromaSubsampling, ColorMatrix, ColorPrimaries, ColorRange, TransferCharacteristics,
};
use arcen_telemetry::CorrelationId;

#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
pub(crate) const FRAMED_OUTPUT_V1: &str = "framed-v1";
#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
pub(crate) const MAX_ACCESS_UNIT_BYTES: usize = 16 * 1024 * 1024;

#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
pub(crate) struct ControlState {
    want_idr: AtomicBool,
    input_activity: AtomicBool,
    bitrate_bps: AtomicU64,
    framerate_fps: AtomicU32,
    stop: AtomicBool,
    /// `REFINE-RESET` arrived (lossless refinement, ADR 0016).
    refine_reset: AtomicBool,
    /// `REFINE-PAUSE` (1) or `REFINE-RESUME` (2), the latest one wins.
    refine_enable: AtomicU32,
    /// The latest `REFINE-RATE`, packed by [`pack_refine_rate`]; 0 = none.
    refine_rate: AtomicU64,
    /// Canvas control lines (ADR 0028), bounded by the shared inbox: the
    /// Deck's in arrival order, input positions newest only.
    canvas: std::sync::Mutex<arcen_media::capenc_control::CanvasControlInbox>,
}

/// Packs a `REFINE-RATE` into one non-zero word: the hold flag in bit 0,
/// the rate above it (saturated far beyond any link).
#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
const fn pack_refine_rate(bps: u64, hold: bool) -> u64 {
    let bps = if bps > (u64::MAX >> 2) {
        u64::MAX >> 2
    } else {
        bps
    };
    ((bps << 1) | hold as u64) + 1
}

#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
impl ControlState {
    fn new() -> Self {
        Self {
            want_idr: AtomicBool::new(false),
            input_activity: AtomicBool::new(false),
            bitrate_bps: AtomicU64::new(0),
            framerate_fps: AtomicU32::new(0),
            stop: AtomicBool::new(false),
            refine_reset: AtomicBool::new(false),
            refine_enable: AtomicU32::new(0),
            refine_rate: AtomicU64::new(0),
            canvas: std::sync::Mutex::new(
                arcen_media::capenc_control::CanvasControlInbox::default(),
            ),
        }
    }

    fn push_canvas(&self, command: arcen_media::capenc_control::CapencControlCommand) {
        self.canvas
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(command);
    }

    /// Takes the canvas control lines that arrived since the last call.
    #[cfg_attr(
        not(any(windows, all(target_os = "linux", feature = "software-h264"))),
        allow(dead_code, reason = "only the shared software loop serves a canvas")
    )]
    pub(crate) fn take_canvas_controls(
        &self,
    ) -> Vec<arcen_media::capenc_control::CapencControlCommand> {
        self.canvas
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Consumes a pending `REFINE-RATE`: `(bps, hold)`.
    #[cfg_attr(
        not(all(any(target_os = "linux", windows), feature = "nvenc")),
        allow(
            dead_code,
            reason = "only the NVENC wide producers (Linux Xorg depth-30 and Wayland, Windows FP16) refine"
        )
    )]
    pub(crate) fn take_refine_rate(&self) -> Option<(u64, bool)> {
        match self.refine_rate.swap(0, Ordering::AcqRel) {
            0 => None,
            packed => {
                let value = packed - 1;
                Some((value >> 1, value & 1 == 1))
            }
        }
    }

    /// Consumes a pending `REFINE-RESET`.
    #[cfg_attr(
        not(all(any(target_os = "linux", windows), feature = "nvenc")),
        allow(
            dead_code,
            reason = "only the NVENC wide producers (Linux Xorg depth-30 and Wayland, Windows FP16) refine"
        )
    )]
    pub(crate) fn take_refine_reset(&self) -> bool {
        self.refine_reset.swap(false, Ordering::AcqRel)
    }

    /// Consumes a pending `REFINE-PAUSE` (`Some(false)`) or
    /// `REFINE-RESUME` (`Some(true)`).
    #[cfg_attr(
        not(all(any(target_os = "linux", windows), feature = "nvenc")),
        allow(
            dead_code,
            reason = "only the NVENC wide producers (Linux Xorg depth-30 and Wayland, Windows FP16) refine"
        )
    )]
    pub(crate) fn take_refine_enabled(&self) -> Option<bool> {
        match self.refine_enable.swap(0, Ordering::AcqRel) {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }

    /// Read the pending IDR flag without clearing it.
    ///
    /// Narrower than the rest of this impl on purpose. The Linux caller lives
    /// in `linux.rs`, which is `#[cfg(all(feature = "nvenc", ...))]`; the
    /// software-h264 X11 path only ever calls `take_idr`. Gating this with the
    /// others made it dead code in a Linux build with `software-h264` but not
    /// `nvenc` — a configuration CI builds and a macOS workstation cannot,
    /// because off Linux the whole impl only exists under `test`, where this is
    /// used.
    #[cfg(any(test, windows, all(target_os = "linux", feature = "nvenc")))]
    pub(crate) fn idr_pending(&self) -> bool {
        self.want_idr.load(Ordering::Acquire) || desktop_return_idr_pending()
    }

    pub(crate) fn take_idr(&self) -> bool {
        let asked = self.want_idr.swap(false, Ordering::AcqRel);
        take_desktop_return_idr() || asked
    }

    /// Consumes a pending input/focus wake for this region.
    ///
    /// A wake keeps a region responsive across the activity scheduler's
    /// static-content suppression. It never replaces a keyframe, a refresh
    /// deadline, or any encoder admission decision.
    pub(crate) fn take_input_activity(&self) -> bool {
        self.input_activity.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn take_bitrate_bps(&self) -> Option<u64> {
        match self.bitrate_bps.swap(0, Ordering::AcqRel) {
            0 => None,
            bps => Some(bps),
        }
    }

    pub(crate) fn take_framerate_fps(&self) -> Option<u32> {
        match self.framerate_fps.swap(0, Ordering::AcqRel) {
            0 => None,
            fps => Some(fps),
        }
    }

    pub(crate) fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

/// A keyframe owed because the stream returns to the desktop after a
/// secure prompt (#449): the first picture of the desktop again starts
/// clean, whatever the Deck decoded while the prompt was up.
#[cfg(windows)]
static DESKTOP_RETURN_IDR: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Asks the encode loop for a keyframe: the stream returns to the desktop.
#[cfg(windows)]
pub(crate) fn request_desktop_return_idr() {
    DESKTOP_RETURN_IDR.store(true, Ordering::Release);
}

#[cfg(windows)]
fn desktop_return_idr_pending() -> bool {
    DESKTOP_RETURN_IDR.load(Ordering::Acquire)
}

#[cfg(windows)]
fn take_desktop_return_idr() -> bool {
    DESKTOP_RETURN_IDR.swap(false, Ordering::AcqRel)
}

#[cfg(not(windows))]
const fn desktop_return_idr_pending() -> bool {
    false
}

#[cfg(not(windows))]
const fn take_desktop_return_idr() -> bool {
    false
}

#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
fn read_control<R: BufRead>(reader: R, state: &ControlState, label: &str) {
    for line in reader.lines() {
        match line {
            Ok(command) => {
                match command.parse::<arcen_media::capenc_control::CapencControlCommand>() {
                    Ok(arcen_media::capenc_control::CapencControlCommand::Idr) => {
                        state.want_idr.store(true, Ordering::Release);
                    }
                    Ok(arcen_media::capenc_control::CapencControlCommand::Wake) => {
                        state.input_activity.store(true, Ordering::Release);
                    }
                    Ok(arcen_media::capenc_control::CapencControlCommand::Bitrate { bps }) => {
                        state.bitrate_bps.store(bps, Ordering::Release);
                    }
                    Ok(arcen_media::capenc_control::CapencControlCommand::Framerate { fps }) => {
                        state.framerate_fps.store(fps, Ordering::Release);
                    }
                    Ok(arcen_media::capenc_control::CapencControlCommand::RefineReset) => {
                        state.refine_reset.store(true, Ordering::Release);
                    }
                    Ok(arcen_media::capenc_control::CapencControlCommand::RefinePause) => {
                        state.refine_enable.store(1, Ordering::Release);
                    }
                    Ok(arcen_media::capenc_control::CapencControlCommand::RefineResume) => {
                        state.refine_enable.store(2, Ordering::Release);
                    }
                    Ok(arcen_media::capenc_control::CapencControlCommand::RefineRate {
                        bps,
                        hold,
                    }) => {
                        state
                            .refine_rate
                            .store(pack_refine_rate(bps, hold), Ordering::Release);
                    }
                    Ok(
                        command @ (arcen_media::capenc_control::CapencControlCommand::CanvasAck {
                            ..
                        }
                        | arcen_media::capenc_control::CapencControlCommand::CanvasReset {
                            ..
                        }
                        | arcen_media::capenc_control::CapencControlCommand::CanvasInput {
                            ..
                        }),
                    ) => state.push_canvas(command),
                    Ok(arcen_media::capenc_control::CapencControlCommand::Stop) => break,
                    Err(error) => log(&format!(
                        "{label}: unknown stdin command: {command:?}: {error}"
                    )),
                }
            }
            Err(error) => {
                log(&format!("{label}: stdin read error: {error}"));
                break;
            }
        }
    }
    state.stop.store(true, Ordering::Release);
}

#[cfg(any(
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
pub(crate) fn spawn_control_thread(label: &'static str) -> Arc<ControlState> {
    let state = Arc::new(ControlState::new());
    let reader_state = Arc::clone(&state);
    let _ = std::thread::Builder::new()
        .name("arcen-capenc-control".to_string())
        .spawn(move || read_control(std::io::stdin().lock(), &reader_state, label));
    state
}

#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CursorCaptureMode {
    Local,
    Host,
}

#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
impl CursorCaptureMode {
    pub(crate) const fn include_cursor(self) -> bool {
        matches!(self, Self::Host)
    }

    #[allow(dead_code)]
    pub(crate) const fn requires_wgc(self) -> bool {
        matches!(self, Self::Host)
    }
}

#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
pub(crate) fn cursor_mode_from_args(args: &[String]) -> Result<CursorCaptureMode, &'static str> {
    match args
        .iter()
        .find_map(|argument| argument.strip_prefix("cursor="))
        .unwrap_or("local")
    {
        "local" => Ok(CursorCaptureMode::Local),
        "host" => Ok(CursorCaptureMode::Host),
        _ => Err("cursor must be local or host"),
    }
}

static SESSION_LOG_ID: OnceLock<Option<CorrelationId>> = OnceLock::new();

/// The RandR output named by `output=<name>`, read once from the process
/// arguments: capture binds that output instead of the positional index.
#[cfg(all(target_os = "linux", any(feature = "nvenc", feature = "software-h264")))]
pub(crate) fn requested_output_name() -> Option<&'static str> {
    static OUTPUT_NAME: OnceLock<Option<String>> = OnceLock::new();
    OUTPUT_NAME
        .get_or_init(|| {
            std::env::args()
                .find_map(|argument| argument.strip_prefix("output=").map(str::to_owned))
                .filter(|name| !name.is_empty())
        })
        .as_deref()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompiledBackendFeatures {
    pub nvenc: bool,
    /// The Media Foundation hardware encoder (Alpha).
    pub mf_hw: bool,
    pub software_h264: bool,
    /// Whether the `rav1e` software AV1 backend (`EncoderBackend::Rav1e`) is
    /// compiled in. Always `false` today: unlike `software_h264`, capenc's
    /// `Cargo.toml` has no `software-av1` feature yet to forward
    /// `arcen-media/software-av1-source` -- see `probe_matrix.rs`'s
    /// `attempt_rav1e_for_row` doc for exactly what that feature needs to
    /// say and why it cannot be added from this file. This field exists now,
    /// alongside the other three, so the day that feature is added this
    /// struct needs no further change to report it.
    pub software_av1: bool,
}

/// One Media Foundation hardware encoder MFT a host registers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaFoundationHardwareEncoder {
    pub adapter: String,
    pub codec: arcen_media::VideoCodec,
    pub name: String,
    pub vendor: String,
}

/// The Media Foundation hardware encoder MFTs (Alpha) on every adapter, for
/// host diagnostics. Enumeration only: a session admits one only after a real
/// encode (`encoder=mf-hw mf-hw-admit=WxH`).
///
/// # Errors
///
/// Media Foundation or DXGI did not start, or this build has no `mf-hw`.
pub fn media_foundation_hardware_encoders() -> Result<Vec<MediaFoundationHardwareEncoder>, String> {
    #[cfg(all(feature = "mf-hw", windows))]
    {
        mf_encoder::inventory().map(|found| {
            found
                .into_iter()
                .map(
                    |(adapter, codec, name, vendor)| MediaFoundationHardwareEncoder {
                        adapter,
                        codec,
                        name,
                        vendor,
                    },
                )
                .collect()
        })
    }
    #[cfg(not(all(feature = "mf-hw", windows)))]
    {
        Err("this build has no Media Foundation hardware encoder".to_string())
    }
}

/// The codecs NVENC on one adapter can encode at all
/// ([`nvenc_output_codecs`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NvencAdapterCodecs {
    /// The adapter's LUID, which keys the probe in this process.
    pub adapter_luid: u64,
    /// What its `NvEncGetEncodeGUIDs` lists, H.264 before HEVC before AV1.
    pub codecs: Vec<arcen_media::VideoCodec>,
    /// Whether this answer was proved earlier in this process.
    pub cached: bool,
}

/// The codecs NVENC lists on the adapter that owns one desktop output
/// (`adapter_name`, its `adapter_output_index`, `device_name`), so a host
/// chooses among them before it starts an encoder: a GPU before Ada lists
/// no AV1. Proved once per adapter in this process (one short encode
/// session, no picture) and then answered from memory.
///
/// # Errors
///
/// The output did not resolve, or NVENC did not open or would not say; or
/// this build has no NVENC on Windows.
pub fn nvenc_output_codecs(
    adapter_name: &str,
    adapter_output_index: u32,
    device_name: &str,
) -> Result<NvencAdapterCodecs, String> {
    #[cfg(all(feature = "nvenc", windows))]
    {
        win::nvenc_output_codecs(adapter_name, adapter_output_index, device_name)
    }
    #[cfg(not(all(feature = "nvenc", windows)))]
    {
        let _ = (adapter_name, adapter_output_index, device_name);
        Err("this build has no Windows NVENC".to_string())
    }
}

/// The capenc argument that asks for [`NvencCodecsLine`] instead of a
/// capture: the codecs NVENC lists on the GPU this child's environment
/// names, the same CUDA device a capture would open (Linux).
pub const NVENC_CODECS_ARG: &str = "nvenc-codecs-v1";

const NVENC_CODECS_PREFIX: &str = "[capenc] NVENC-CODECS version=1 ";

/// capenc's answer to [`NVENC_CODECS_ARG`], one stderr line:
/// `[capenc] NVENC-CODECS version=1 gpu=<pci|unknown> codecs=h264,h265`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NvencCodecsLine {
    /// The PCI address CUDA reported for the GPU, when it did.
    pub gpu: Option<String>,
    /// What its `NvEncGetEncodeGUIDs` lists, H.264 before HEVC before AV1.
    pub codecs: Vec<arcen_media::VideoCodec>,
}

impl NvencCodecsLine {
    /// The line, without the `[capenc] ` log prefix [`log`] adds.
    #[must_use]
    pub fn format(&self) -> String {
        format!(
            "{}gpu={} codecs={}",
            NVENC_CODECS_PREFIX.trim_start_matches("[capenc] "),
            self.gpu.as_deref().unwrap_or("unknown"),
            self.codecs
                .iter()
                .map(|codec| codec.token())
                .collect::<Vec<_>>()
                .join(",")
        )
    }

    /// Reads the answer from one capenc stderr line; `None` for any other
    /// line. A codec token this build does not know is refused.
    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        let rest = line.strip_prefix(NVENC_CODECS_PREFIX)?;
        let mut gpu = None;
        let mut codecs = None;
        for field in rest.split_whitespace() {
            if let Some(value) = field.strip_prefix("gpu=") {
                gpu = (value != "unknown").then(|| value.to_string());
            } else if let Some(value) = field.strip_prefix("codecs=") {
                codecs = value
                    .split(',')
                    .filter(|token| !token.is_empty())
                    .map(arcen_media::VideoCodec::from_token)
                    .collect::<Option<Vec<_>>>();
            }
        }
        Some(Self {
            gpu,
            codecs: codecs?,
        })
    }
}

#[must_use]
pub const fn compiled_backend_features() -> CompiledBackendFeatures {
    CompiledBackendFeatures {
        nvenc: cfg!(feature = "nvenc"),
        mf_hw: cfg!(feature = "mf-hw"),
        software_h264: cfg!(feature = "software-h264"),
        software_av1: cfg!(feature = "software-av1"),
    }
}

fn format_log_line(msg: &str, session_log_id: Option<&CorrelationId>) -> String {
    session_log_id.map_or_else(
        || format!("[capenc] {msg}"),
        |id| format!("[capenc] {msg} sid={id}"),
    )
}

/// The attempt-scoped correlation id the parent passed, when any.
#[cfg_attr(not(all(feature = "wayland", target_os = "linux")), allow(dead_code))]
pub(crate) fn session_log_id() -> Option<&'static CorrelationId> {
    SESSION_LOG_ID.get().and_then(Option::as_ref)
}

pub fn log(msg: &str) {
    let session_log_id = SESSION_LOG_ID.get().and_then(Option::as_ref);
    let _ = writeln!(
        std::io::stderr(),
        "{}",
        format_log_line(msg, session_log_id)
    );
}

/// How a [`notice`] line starts, for a supervising Pier to record it at
/// info rather than as a diagnostic.
pub const NOTICE_PREFIX: &str = "[capenc] notice: ";

/// Logs a decision worth one line in an ordinary (info) log: a working
/// route the helper chose over another, not a failure.
pub fn notice(msg: &str) {
    log(&format!("notice: {msg}"));
}

#[cfg(windows)]
pub(crate) fn debug_log(msg: &str) {
    if std::env::var_os("ARCEN_CAPENC_DEBUG").is_some()
        || std::env::var_os("ARCEN_DEBUG").is_some()
        || std::env::var_os("RUST_LOG")
            .is_some_and(|value| value.to_string_lossy().contains("debug"))
    {
        log(msg);
    }
}

/// Logs what an HEVC stream's SPS says it carries, whenever that changes.
///
/// The plan says what was asked for; the SPS is what the Deck's decoder
/// obeys. The Deck logs "received stream truth" from the same bytes, so the
/// two ends compare line for line, as they do for the macOS Pier.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct StreamTruthLog {
    hevc: bool,
    last: Option<arcen_media::hevc_sps::HevcStreamTruth>,
}

/// Parameter sets lead an access unit; an SPS never needs more than this.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const PARAMETER_SET_WINDOW: usize = 1024;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl StreamTruthLog {
    pub(crate) fn new(codec: &str) -> Self {
        Self {
            hevc: arcen_media::VideoCodec::from_token(codec) == Some(arcen_media::VideoCodec::H265),
            last: None,
        }
    }

    /// Reads the SPS at the head of `access_unit`, if it carries one, and
    /// returns it when it differs from the last one seen.
    pub(crate) fn observe(
        &mut self,
        access_unit: &[u8],
    ) -> Option<arcen_media::hevc_sps::HevcStreamTruth> {
        if !self.hevc {
            return None;
        }
        let head = &access_unit[..access_unit.len().min(PARAMETER_SET_WINDOW)];
        let truth = arcen_media::hevc_sps::stream_truth_in_access_unit(head).ok()?;
        if self.last == Some(truth) {
            return None;
        }
        self.last = Some(truth);
        log(&format!(
            "encoded stream truth: {} profile_idc={} chroma_format_idc={} bit_depth={}",
            truth.summary(),
            truth.profile_idc,
            truth.chroma_format_idc,
            truth.bit_depth_luma,
        ));
        Some(truth)
    }
}

/// The colour half of a capenc request, separate from codec and geometry.
///
/// Bundled rather than passed as five more positional arguments because the
/// call sites already carry a codec string, a size and a cursor mode, and a
/// bare `bool` for chroma was exactly the kind of argument that gets passed in
/// the wrong position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorSpec {
    pub chroma: ChromaSubsampling,
    pub bit_depth: BitDepth,
    pub range: ColorRange,
    pub matrix: ColorMatrix,
    pub primaries: ColorPrimaries,
    pub transfer: TransferCharacteristics,
}

impl ColorSpec {
    /// The contract capenc produced before colour was negotiable: 8-bit,
    /// BT.709, limited range, with chroma chosen by the old `yuv444` flag.
    #[must_use]
    pub const fn legacy(yuv444: bool) -> Self {
        Self {
            chroma: if yuv444 {
                ChromaSubsampling::Yuv444
            } else {
                ChromaSubsampling::Yuv420
            },
            bit_depth: BitDepth::Eight,
            range: ColorRange::Limited,
            matrix: ColorMatrix::Bt709,
            primaries: ColorPrimaries::Bt709,
            transfer: TransferCharacteristics::Bt709,
        }
    }

    /// The colour half of a probe-matrix variant.
    #[must_use]
    pub const fn from_variant(variant: VideoVariant) -> Self {
        Self {
            chroma: variant.video.chroma,
            bit_depth: variant.video.bit_depth,
            range: variant.video.range,
            matrix: variant.video.matrix,
            primaries: variant.video.primaries,
            transfer: variant.video.transfer,
        }
    }

    /// The complete coded format this colour spec describes for `codec`.
    #[must_use]
    pub const fn video(self, codec: arcen_media::VideoCodec) -> arcen_media::VideoConfiguration {
        arcen_media::VideoConfiguration {
            codec,
            chroma: self.chroma,
            bit_depth: self.bit_depth,
            range: self.range,
            matrix: self.matrix,
            primaries: self.primaries,
            transfer: self.transfer,
        }
    }

    /// The conversion this colour spec implies.
    #[must_use]
    pub fn transform(self) -> ColorTransform {
        ColorTransform::new(self.matrix, self.range, self.bit_depth)
    }
}

impl Default for ColorSpec {
    fn default() -> Self {
        Self::legacy(false)
    }
}

/// Parse an optional `variant=<id>` argument into a colour spec.
///
/// This is how the probe matrix is driven: one stable id selects codec, chroma,
/// depth, range and matrix together, so a row recorded in the findings file
/// names exactly the format that was attempted. Absent, the legacy 8-bit
/// limited contract applies, with chroma still coming from the positional
/// `yuv444` token so existing invocations keep working unchanged.
///
/// Lives here, unconditionally, rather than in `linux_policy.rs` (where it
/// used to live): every real host entry point needs it —
/// `win.rs`/`win_mf.rs` on Windows, `linux.rs`/`linux_x11.rs` on Linux — and
/// `linux_policy` is `#[cfg(any(target_os = "linux", test))]`, invisible to
/// a non-test Windows build. That gap is exactly why no Windows call site
/// ever wired this in: the function they would have called did not exist
/// there.
///
/// # Errors
///
/// Rejects a repeated argument and any id the shared vocabulary does not
/// recognise, rather than falling back to a default that would silently
/// mislabel the resulting stream.
pub(crate) fn requested_variant(args: &[String]) -> Result<Option<VideoVariant>, String> {
    let mut selected = None;
    for value in args
        .iter()
        .filter_map(|argument| argument.strip_prefix("variant="))
    {
        if selected.is_some() {
            return Err("variant may be specified only once".to_string());
        }
        selected = Some(
            VideoVariant::from_id(&value.to_ascii_lowercase())
                .map_err(|error| format!("unsupported variant {value:?}: {error}"))?,
        );
    }
    Ok(selected)
}

/// Resolve the QP-map policy for this run.
///
/// Absent means [`crate::qp_map::QpMapPolicy::Off`] — the shipped behaviour,
/// and deliberately the default until the benchmark says otherwise. An
/// unknown value is an error rather than a fallback, for the same reason
/// `variant=` and `intent=` refuse to guess: a benchmark run that silently
/// measured the wrong arm would be worse than no benchmark.
#[cfg(any(test, windows, target_os = "linux"))]
pub(crate) fn requested_qp_map(args: &[String]) -> Result<crate::qp_map::QpMapPolicy, String> {
    let mut selected = None;
    for value in args
        .iter()
        .filter_map(|argument| argument.strip_prefix("qp-map="))
    {
        if selected.is_some() {
            return Err("qp-map may be specified only once".to_string());
        }
        selected = Some(
            crate::qp_map::QpMapPolicy::from_token(&value.to_ascii_lowercase()).ok_or_else(
                || {
                    let known = crate::qp_map::QpMapPolicy::ALL
                        .iter()
                        .map(|policy| policy.token())
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("unsupported qp-map {value:?}: expected one of {known}")
                },
            )?,
        );
    }
    Ok(selected.unwrap_or_default())
}

/// Resolve the colour contract for this run.
///
/// An explicit `variant=` wins; otherwise the legacy contract is reconstructed
/// from the positional `yuv444` token. Every real run entry point
/// (`win::run_with_args`, `win_mf`'s `OpenH264RunOpts`, `win_mf_hw`'s `RunOpts`
/// construction, `linux::run_with_args`/`probe_with_args`,
/// `linux_x11::run_with_args`) must call this rather than constructing
/// `ColorSpec::legacy(...)` directly, and must feed the *same* resolved
/// value to both the encoder and `resolved_media_plan` — see
/// `variant_argv_reaches_resolved_media_plan_with_the_requested_contract`
/// for why: a value resolved twice, independently, is how the READY line and
/// the actual encode end up disagreeing.
///
/// # Errors
///
/// Propagates `requested_variant`'s error for an unknown or repeated
/// `variant=`.
pub(crate) fn requested_color(args: &[String], yuv444: bool) -> Result<ColorSpec, String> {
    let mut color =
        requested_variant(args)?.map_or_else(|| ColorSpec::legacy(yuv444), ColorSpec::from_variant);
    // `variant=` names codec, chroma, depth, range and matrix and has no room
    // for transfer or primaries, so those arrive as their own tokens. Absent
    // means the variant's own value, which is BT.709 for every variant today.
    //
    // An unknown token is an error rather than a silent BT.709: encoding SDR
    // while the parent believes it asked for PQ is exactly the disagreement
    // between the READY line and the actual encode that this function exists
    // to prevent.
    if let Some(value) = single_token(args, "transfer=")? {
        color.transfer = TransferCharacteristics::from_token(&value)
            .ok_or_else(|| format!("unknown transfer {value:?}"))?;
    }
    if let Some(value) = single_token(args, "primaries=")? {
        color.primaries = ColorPrimaries::from_token(&value)
            .ok_or_else(|| format!("unknown primaries {value:?}"))?;
    }
    Ok(color)
}

/// Reads one `name=value` argv token, refusing a repeat.
///
/// A repeated token is a caller bug that would otherwise resolve to whichever
/// copy happened to be scanned last.
fn single_token(args: &[String], prefix: &str) -> Result<Option<String>, String> {
    let mut found: Option<String> = None;
    for value in args.iter().filter_map(|arg| arg.strip_prefix(prefix)) {
        if found.is_some() {
            return Err(format!("repeated {prefix} argument"));
        }
        found = Some(value.to_owned());
    }
    Ok(found)
}

/// Resolve what the encoder should optimise for.
///
/// Absent argument means [`EncodeIntent::Interactive`], which is what capenc
/// has always encoded. An unknown value is an error rather than a silent
/// fallback: a caller asking for `quality` and quietly getting latency-first
/// output is precisely the kind of unreported degradation this work removes.
#[cfg(any(test, windows, target_os = "linux"))]
pub(crate) fn requested_intent(args: &[String]) -> Result<EncodeIntent, String> {
    let mut selected = None;
    for value in args
        .iter()
        .filter_map(|argument| argument.strip_prefix("intent="))
    {
        if selected.is_some() {
            return Err("intent may be specified only once".to_string());
        }
        selected = Some(
            EncodeIntent::from_token(&value.to_ascii_lowercase()).ok_or_else(|| {
                let known = EncodeIntent::ALL
                    .iter()
                    .map(|intent| intent.token())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("unsupported intent {value:?}: expected one of {known}")
            })?,
        );
    }
    Ok(selected.unwrap_or_default())
}

/// Resolve what to preserve when the link is tight.
#[cfg(any(test, windows, target_os = "linux"))]
pub(crate) fn requested_motion_priority(args: &[String]) -> Result<MotionPriority, String> {
    let mut selected = None;
    for value in args
        .iter()
        .filter_map(|argument| argument.strip_prefix("priority="))
    {
        if selected.is_some() {
            return Err("priority may be specified only once".to_string());
        }
        selected = Some(
            MotionPriority::from_token(&value.to_ascii_lowercase()).ok_or_else(|| {
                let known = MotionPriority::ALL
                    .iter()
                    .map(|priority| priority.token())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("unsupported priority {value:?}: expected one of {known}")
            })?,
        );
    }
    Ok(selected.unwrap_or_default())
}

/// Optional encoder-side bitrate ceiling, in bits per second.
///
/// The parent Pier derives this from the served shared pipeline contract. An
/// absent token preserves the shipped encoder setup; a repeated or invalid
/// token is refused so a fidelity run cannot silently benchmark the wrong
/// ceiling.
#[cfg(any(test, windows, target_os = "linux"))]
pub(crate) fn requested_encoder_max_bitrate_bps(args: &[String]) -> Result<Option<u32>, String> {
    let mut selected = None;
    for value in args
        .iter()
        .filter_map(|argument| argument.strip_prefix("max-bitrate="))
    {
        if selected.is_some() {
            return Err("max-bitrate may be specified only once".to_string());
        }
        let bps = value
            .parse::<u32>()
            .ok()
            .filter(|bps| *bps > 0)
            .ok_or_else(|| format!("invalid max-bitrate {value:?}: expected a positive u32"))?;
        selected = Some(bps);
    }
    Ok(selected)
}

/// Linux's portable OpenH264 path has neither the quality NVENC preset nor
/// NVENC's per-block QP-map API. Keep this check pure so every dispatch path
/// (initial selection and native-to-software fallback) rejects the same
/// unsupported experiment arms.
#[cfg(any(test, target_os = "linux"))]
pub(crate) fn linux_software_policy_supported(
    intent: EncodeIntent,
    qp_map_policy: crate::qp_map::QpMapPolicy,
) -> bool {
    intent == EncodeIntent::Interactive && !qp_map_policy.submits_map()
}

#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
pub(crate) fn resolved_media_plan(
    backend: EncoderBackend,
    codec: &str,
    color: ColorSpec,
    width: u32,
    height: u32,
    fps: u32,
    cursor_mode: CursorCaptureMode,
) -> Result<ResolvedMediaPlan, String> {
    resolved_media_plan_for_source(
        backend,
        codec,
        color,
        width,
        height,
        fps,
        cursor_mode,
        arcen_media::video::CursorEvidence::Unknown,
    )
}

/// [`resolved_media_plan`] for a capture source whose cursor evidence is
/// `source_cursor`: a producer that drew the cursor into its frames lets any
/// backend state `cursor=host` (`BackendLimits::with_source_cursor`).
#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolved_media_plan_for_source(
    backend: EncoderBackend,
    codec: &str,
    color: ColorSpec,
    width: u32,
    height: u32,
    fps: u32,
    cursor_mode: CursorCaptureMode,
    source_cursor: arcen_media::video::CursorEvidence,
) -> Result<ResolvedMediaPlan, String> {
    // Table lookup rather than a match: a new codec is added to the shared
    // vocabulary and is understood here without an edit.
    let codec = VideoCodec::from_token(&codec.to_ascii_lowercase()).ok_or_else(|| {
        // Name the value. "unsupported READY codec" with no subject cannot
        // distinguish a genuinely unknown codec from an argument-position bug,
        // and that ambiguity cost hours.
        format!(
            "unsupported READY codec {codec:?}; expected one of {:?}",
            VideoCodec::ALL
                .iter()
                .map(|value| value.token())
                .collect::<Vec<_>>()
        )
    })?;
    let encoder = match backend {
        EncoderBackend::NativeNvenc => EncoderRequest::NativeNvenc,
        EncoderBackend::MediaFoundationHardware => EncoderRequest::MediaFoundationHardware,
        EncoderBackend::OpenH264 => EncoderRequest::SoftwareH264,
        EncoderBackend::Rav1e => EncoderRequest::SoftwareAv1,
        // VideoToolbox exists in the shared vocabulary because the macOS Pier
        // reports it. This helper runs on Linux and Windows, where no such
        // encoder can be opened, so a READY naming it is a host describing a
        // backend this machine cannot have rather than a codec question.
        EncoderBackend::VideoToolbox => {
            return Err(format!(
                "unsupported READY encoder backend {:?} on this platform",
                backend.ready_token()
            ));
        }
    };
    let contract = backend.contract().with_source_cursor(source_cursor);
    let request = MediaRequest {
        encoder,
        video: VideoConfiguration {
            codec,
            chroma: color.chroma,
            bit_depth: color.bit_depth,
            range: color.range,
            matrix: color.matrix,
            primaries: color.primaries,
            transfer: color.transfer,
        },
        width,
        height,
        fps,
        cursor_mode: match cursor_mode {
            CursorCaptureMode::Local => CursorMode::Local,
            CursorCaptureMode::Host => CursorMode::Host,
        },
    };
    resolve_media_plan(
        request,
        &[BackendCandidate {
            backend,
            // Capability comes from the backend's declared contract, narrowed
            // to what this run actually produced. Previously it was rebuilt by
            // hand here, which is how the child's idea of a backend could drift
            // from the host's.
            availability: BackendAvailability::Available(BackendLimits {
                max_width: width.min(contract.max_width),
                max_height: height.min(contract.max_height),
                max_fps: fps.min(contract.max_fps),
                cursor_in_video: cursor_mode.include_cursor() && contract.cursor_in_video,
                ..contract
            }),
        }],
    )
    .map_err(|error| format!("resolve active media plan: {error}"))
}

#[cfg(any(
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
pub(crate) fn announce_ready(plan: ResolvedMediaPlan) -> std::io::Result<()> {
    announce_ready_from(plan, None)
}

/// Announce READY, naming the capture path that will feed the encoder.
///
/// `capture` is `None` only where a path has not been taught to report itself;
/// the Pier reads an absent field as "unreported" rather than guessing, so a
/// path that stays silent degrades the log without breaking the handshake.
#[cfg(any(
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
pub(crate) fn announce_ready_from(
    plan: ResolvedMediaPlan,
    capture: Option<arcen_media::video::CaptureBackend>,
) -> std::io::Result<()> {
    announce_ready_from_with_conversion(plan, capture, None)
}

#[cfg(any(
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
pub(crate) fn announce_ready_from_with_conversion(
    plan: ResolvedMediaPlan,
    capture: Option<arcen_media::video::CaptureBackend>,
    conversion: Option<arcen_media::video::ConversionBackend>,
) -> std::io::Result<()> {
    let session_log_id = SESSION_LOG_ID
        .get()
        .and_then(Option::as_ref)
        .map(CorrelationId::as_str);
    writeln!(
        std::io::stderr(),
        "{}",
        arcen_media::video::format_ready_v1_with_capture_and_conversion(
            plan,
            capture,
            conversion,
            session_log_id
        )
    )
}

/// States a capture admission (`[capenc] ADMISSION …`) before READY.
#[cfg(all(feature = "wayland", target_os = "linux"))]
pub(crate) fn announce_admission(
    notice: &arcen_media::video::CaptureAdmissionNotice,
) -> std::io::Result<()> {
    let session_log_id = session_log_id().map(CorrelationId::as_str);
    writeln!(std::io::stderr(), "{}", notice.format(session_log_id))
}

#[cfg(any(windows, target_os = "linux"))]
pub(crate) fn announce_unavailable(
    backend: EncoderBackend,
    reason: BackendUnavailableReason,
) -> std::io::Result<()> {
    writeln!(
        std::io::stderr(),
        "{}",
        format_unavailable_v1(BackendUnavailableNotice { backend, reason })
    )
}

fn initialize_session_log_id() -> Result<(), &'static str> {
    let session_log_id = match std::env::var("ARCEN_SESSION_LOG_ID") {
        Ok(value) => Some(
            CorrelationId::parse_uuid(value)
                .map_err(|_| "ARCEN_SESSION_LOG_ID must be a canonical lowercase UUID")?,
        ),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err("ARCEN_SESSION_LOG_ID must be valid UTF-8");
        }
    };
    SESSION_LOG_ID
        .set(session_log_id)
        .map_err(|_| "session log id was already initialized")
}

#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
pub(crate) fn framed_output_from_args(args: &[String]) -> bool {
    args.iter().any(|arg| arg == FRAMED_OUTPUT_V1)
}

#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
pub(crate) fn validate_access_unit(access_unit: &[u8], framed: bool) -> std::io::Result<()> {
    if access_unit.is_empty() || access_unit.len() > MAX_ACCESS_UNIT_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "encoded access unit is empty or exceeds the 16 MiB cap",
        ));
    }
    if framed {
        u32::try_from(access_unit.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "encoded access unit exceeds framed-v1 u32 length",
            )
        })?;
    }
    Ok(())
}

#[cfg(any(
    test,
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
pub(crate) fn write_access_unit(
    writer: &mut impl Write,
    access_unit: &[u8],
    framed: bool,
) -> std::io::Result<()> {
    validate_access_unit(access_unit, framed)?;
    if framed {
        let len = u32::try_from(access_unit.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "encoded access unit exceeds framed-v1 u32 length",
            )
        })?;
        writer.write_all(&len.to_be_bytes())?;
    }
    writer.write_all(access_unit)?;
    writer.flush()
}

/// Writes one record of the shared software loop
/// (`arcen_media::canvas::CanvasEncodeLoop`) in the framing the parent
/// asked for: a canvas record as a framed-v2 `Canvas` record, an access
/// unit as framed-v2, framed-v1 or raw Annex-B.
#[cfg(any(windows, all(target_os = "linux", feature = "software-h264")))]
pub(crate) fn write_loop_record(
    writer: &mut impl Write,
    record: &arcen_media::canvas::LoopRecord,
    framed_v1: bool,
    framed_v2: bool,
) -> std::io::Result<()> {
    use arcen_media::canvas::LoopRecord;
    use arcen_media::capenc_stream::{write_record, CapencRecordKind};
    match record {
        LoopRecord::AccessUnit { bytes, .. } if framed_v2 => {
            validate_access_unit(bytes, true)?;
            write_record(writer, CapencRecordKind::AccessUnit, bytes)
        }
        LoopRecord::AccessUnit { bytes, .. } => write_access_unit(writer, bytes, framed_v1),
        LoopRecord::Canvas { bytes, .. } => write_record(writer, CapencRecordKind::Canvas, bytes),
    }
}

/// Writes one access unit in the framing the parent asked for: a framed-v2
/// `AccessUnit` record whenever `framed-v2` was requested — also when lossless
/// refinement was refused — otherwise framed-v1 or raw Annex-B.
#[cfg(any(test, all(any(target_os = "linux", windows), feature = "nvenc")))]
pub(crate) fn write_access_unit_as_requested(
    writer: &mut impl Write,
    access_unit: &[u8],
    framed_v1: bool,
    framed_v2: bool,
) -> std::io::Result<()> {
    if framed_v2 {
        validate_access_unit(access_unit, true)?;
        arcen_media::capenc_stream::write_record(
            writer,
            arcen_media::capenc_stream::CapencRecordKind::AccessUnit,
            access_unit,
        )
    } else {
        write_access_unit(writer, access_unit, framed_v1)
    }
}

#[cfg(any(
    windows,
    all(target_os = "linux", any(feature = "nvenc", feature = "software-h264"))
))]
pub(crate) fn frame_interval_from_fps(fps: u32) -> Duration {
    let fps = fps.clamp(1, 240);
    Duration::from_micros(1_000_000 / u64::from(fps))
}

/// A stats second's working time (`busy_ms=` on the stats line) from the
/// loop's summed stage times in milliseconds: the Pier's frame-rate
/// governor lowers a rate only on proof that the loop itself was busy
/// (`arcen_media::video::EncoderLoad`), never on uneven frame counts.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(crate) fn busy_ms(stage_ms_sums: &[f64]) -> u64 {
    let total: f64 = stage_ms_sums
        .iter()
        .filter(|ms| ms.is_finite() && **ms > 0.0)
        .sum();
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a non-negative sum of one second's stage times"
    )]
    let busy = total.round() as u64;
    busy
}

/// Exits with status 2 when the dispatched path cannot honour the output
/// arguments (`framed-v2`, `refine=on`).
#[cfg(any(windows, target_os = "linux"))]
pub(crate) fn refuse_unsupported_output(
    args: &[String],
    route: arcen_media::capenc_stream::CapencRoute,
) {
    if let Err(error) = arcen_media::capenc_stream::check_output_request(args, route) {
        log(&format!("ERROR: {error}"));
        std::process::exit(2);
    }
}

pub fn run_with_args(args: Vec<String>) {
    if let Err(error) = initialize_session_log_id() {
        let _ = writeln!(std::io::stderr(), "[capenc] ERROR: {error}");
        std::process::exit(2);
    }
    // Only genuinely unused where neither platform arm consumes it.
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = &args;

    #[cfg(windows)]
    {
        // framed-v2 and refinement are honoured only by the FP16 NVENC
        // path, framed-v2 and the canvas only by the software loop; `win`
        // refuses them on every other path it dispatches to.
        refuse_unsupported_output(
            &args,
            if args.iter().any(|arg| arg == "encoder=software-h264") {
                arcen_media::capenc_stream::CapencRoute::Software
            } else {
                arcen_media::capenc_stream::CapencRoute::WindowsWide
            },
        );
        win::run_with_args(args);
    }

    #[cfg(target_os = "linux")]
    {
        // Validate these experiment axes before encoder dispatch. In
        // particular, the software path must not silently ignore an unknown
        // or repeated token just because it has no NVENC constructor.
        let intent = match requested_intent(&args) {
            Ok(intent) => intent,
            Err(error) => {
                log(&format!("ERROR: invalid intent: {error}"));
                std::process::exit(2);
            }
        };
        let qp_map_policy = match requested_qp_map(&args) {
            Ok(policy) => policy,
            Err(error) => {
                log(&format!("ERROR: invalid qp-map: {error}"));
                std::process::exit(2);
            }
        };
        if args
            .iter()
            .any(|argument| argument == "wayland-ramp-client")
        {
            #[cfg(feature = "wayland")]
            std::process::exit(wayland::ramp_client::run(&args));
            #[cfg(not(feature = "wayland"))]
            {
                log("ERROR: wayland-ramp-client requires this build to have --features wayland");
                std::process::exit(2);
            }
        }
        if args
            .iter()
            .any(|argument| argument == "wayland-capture-probe")
        {
            #[cfg(feature = "wayland")]
            std::process::exit(wayland::probe::run(&args));
            #[cfg(not(feature = "wayland"))]
            {
                log("ERROR: wayland-capture-probe requires this build to have --features wayland");
                std::process::exit(2);
            }
        }
        if args.iter().any(|argument| argument == "probe-matrix") {
            #[cfg(feature = "nvenc")]
            std::process::exit(linux::probe_matrix_with_args(&args));
            #[cfg(not(feature = "nvenc"))]
            {
                log("ERROR: probe-matrix requires this build to have --features nvenc");
                std::process::exit(2);
            }
        }
        if args.iter().any(|argument| argument == NVENC_CODECS_ARG) {
            #[cfg(feature = "nvenc")]
            std::process::exit(linux::nvenc_codecs_with_args());
            #[cfg(not(feature = "nvenc"))]
            {
                log("ERROR: nvenc-codecs-v1 requires this build to have --features nvenc");
                std::process::exit(2);
            }
        }
        let requested = match linux_policy::RequestedEncoder::from_args(&args) {
            Ok(requested) => requested,
            Err(error) => {
                log(&format!("ERROR: {error}"));
                std::process::exit(2);
            }
        };
        // A Wayland session hands capenc its capture stream through the
        // shared hand-off; Xorg sessions never set it. Dispatch once, here.
        if std::env::var_os(arcen_media::video::capture_handoff::CAPTURE_PROVIDER_ENV).is_some() {
            refuse_unsupported_output(&args, arcen_media::capenc_stream::CapencRoute::Wayland);
            #[cfg(feature = "wayland")]
            std::process::exit(wayland::pipelines::run(&args));
            #[cfg(not(feature = "wayland"))]
            {
                log("ERROR: this session hands capenc a Wayland capture stream, but this build has no Wayland capture");
                let _ = announce_unavailable(
                    if requested == linux_policy::RequestedEncoder::SoftwareH264 {
                        EncoderBackend::OpenH264
                    } else {
                        EncoderBackend::NativeNvenc
                    },
                    BackendUnavailableReason::NotBuilt,
                );
                std::process::exit(2);
            }
        }
        let startup_path = linux_policy::startup_path(
            requested,
            args.iter().any(|argument| argument == "probe-v1"),
        );
        if startup_path == linux_policy::StartupPath::Software {
            if !linux_software_policy_supported(intent, qp_map_policy) {
                log(
                    "ERROR: software-h264 supports only intent=interactive and qp-map=off; \
                     quality and QP delta maps require native NVENC",
                );
                std::process::exit(2);
            }
            refuse_unsupported_output(&args, arcen_media::capenc_stream::CapencRoute::Software);
            #[cfg(feature = "software-h264")]
            linux_x11::run_with_args(args);
            #[cfg(not(feature = "software-h264"))]
            {
                let _ = announce_unavailable(
                    EncoderBackend::OpenH264,
                    BackendUnavailableReason::NotBuilt,
                );
                std::process::exit(2);
            }
        }
        if startup_path == linux_policy::StartupPath::NativeProbe {
            #[cfg(feature = "nvenc")]
            linux::probe_with_args(args);
            #[cfg(not(feature = "nvenc"))]
            {
                let _ = announce_unavailable(
                    EncoderBackend::NativeNvenc,
                    BackendUnavailableReason::NotBuilt,
                );
                std::process::exit(2);
            }
        }
        #[cfg(feature = "nvenc")]
        linux::run_with_args(args, requested);
        #[cfg(not(feature = "nvenc"))]
        {
            let _ = announce_unavailable(
                EncoderBackend::NativeNvenc,
                BackendUnavailableReason::NotBuilt,
            );
            std::process::exit(2);
        }
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        log("ERROR: no backend for this platform/feature combination");
        std::process::exit(1);
    }
}

/// Entry point when this helper runs as its own binary.
pub fn run() {
    let args: Vec<String> = std::env::args().collect();
    run_with_args(args);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_nvenc_codecs_line_reads_back_as_logged() {
        let line = NvencCodecsLine {
            gpu: Some("0000:00:10.0".to_string()),
            codecs: vec![arcen_media::VideoCodec::H264, arcen_media::VideoCodec::H265],
        };
        let logged = format_log_line(&line.format(), None) + " sid=0f3c";
        assert_eq!(NvencCodecsLine::parse(&logged), Some(line));
        let unknown_gpu = format_log_line(
            &NvencCodecsLine {
                gpu: None,
                codecs: vec![arcen_media::VideoCodec::Av1],
            }
            .format(),
            None,
        );
        assert_eq!(
            NvencCodecsLine::parse(&unknown_gpu).map(|line| (line.gpu, line.codecs)),
            Some((None, vec![arcen_media::VideoCodec::Av1]))
        );
        assert_eq!(
            NvencCodecsLine::parse("[capenc] NVENC-CODECS version=1 gpu=unknown codecs=h264,vvc"),
            None,
            "a codec this build does not know is no answer"
        );
        assert_eq!(NvencCodecsLine::parse("[capenc] PROBE version=1"), None);
    }

    #[test]
    fn busy_ms_sums_the_loop_stages_and_ignores_unmeasured_ones() {
        assert_eq!(busy_ms(&[612.4, 0.0, 301.3]), 914);
        assert_eq!(busy_ms(&[f64::NAN, -3.0, 2.6]), 3);
        assert_eq!(busy_ms(&[]), 0);
    }

    #[test]
    fn framed_v2_access_units_are_records_even_without_refinement() {
        use arcen_media::capenc_stream::{record_body_length, record_kind, CapencRecordKind};
        let access_unit = [0_u8, 0, 0, 1, 0x65, 0x88];
        let mut out = Vec::new();
        write_access_unit_as_requested(&mut out, &access_unit, false, true).unwrap();
        let length = record_body_length(out[..4].try_into().unwrap()).unwrap();
        assert_eq!(
            record_kind(out[4], length),
            Ok(CapencRecordKind::AccessUnit)
        );
        assert_eq!(&out[5..], &access_unit);
        let mut v1 = Vec::new();
        write_access_unit_as_requested(&mut v1, &access_unit, true, false).unwrap();
        assert_eq!(&v1[..4], &(access_unit.len() as u32).to_be_bytes());
    }

    /// The SPS NVENC wrote for a 640x360 HEVC 4:4:4 10-bit full-range BT.709
    /// self-test on the Linux lab's V100 (ffprobe: Rext, yuv444p10le, pc).
    const NVENC_REXT_444_10_SPS: &str = "4201010408000003009c0800000300005a9000a040303e196cb5a5212c97180b7010101040000003004000000f02";

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn stream_truth_reads_an_nvenc_keyframe_once_and_ignores_other_codecs() {
        let mut access_unit = vec![0, 0, 0, 1, 0x46, 0x01, 0x10];
        access_unit.extend_from_slice(&[0, 0, 0, 1]);
        access_unit.extend_from_slice(&hex(NVENC_REXT_444_10_SPS));
        access_unit.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xaf]);
        access_unit.extend(std::iter::repeat_n(0x55, 4096));

        let mut hevc = StreamTruthLog::new("h265");
        let truth = hevc.observe(&access_unit).expect("the keyframe's SPS");
        assert_eq!(
            (
                truth.profile_idc,
                truth.chroma_format_idc,
                truth.bit_depth_luma
            ),
            (4, 3, 10)
        );
        assert!(truth
            .summary()
            .starts_with("rext 4:4:4 10-bit bt709/bt709/bt709 full"));
        assert_eq!(
            hevc.observe(&access_unit),
            None,
            "logged once, not per frame"
        );
        assert_eq!(hevc.observe(&[0, 0, 0, 1, 0x02, 0x01, 0xd0]), None);

        assert_eq!(StreamTruthLog::new("h264").observe(&access_unit), None);
    }

    #[test]
    fn raw_output_remains_backward_compatible_default() {
        let mut out = Vec::new();
        write_access_unit(&mut out, b"\0\0\0\x01\x65payload", false).unwrap();
        assert_eq!(out, b"\0\0\0\x01\x65payload");
    }

    #[test]
    fn framed_v1_prefixes_big_endian_payload_length() {
        let au = b"\0\0\0\x01\x65payload";
        let mut out = Vec::new();
        write_access_unit(&mut out, au, true).unwrap();
        assert_eq!(&out[..4], &(au.len() as u32).to_be_bytes());
        assert_eq!(&out[4..], au);
    }

    #[test]
    fn stop_command_preserves_idr_and_requests_graceful_teardown() {
        let state = ControlState::new();
        read_control(
            std::io::Cursor::new(b"IDR\nSTOP\nignored\n"),
            &state,
            "test",
        );
        assert!(state.take_idr());
        assert!(state.stop_requested());
    }

    #[test]
    fn the_latest_refine_rate_wins_with_its_hold() {
        let state = ControlState::new();
        assert_eq!(state.take_refine_rate(), None);
        read_control(
            std::io::Cursor::new(b"REFINE-RATE 9000000\nREFINE-RATE 0 HOLD\nSTOP\n"),
            &state,
            "test",
        );
        assert_eq!(state.take_refine_rate(), Some((0, true)));
        assert_eq!(state.take_refine_rate(), None);
        state
            .refine_rate
            .store(pack_refine_rate(12_500_000, false), Ordering::Release);
        assert_eq!(state.take_refine_rate(), Some((12_500_000, false)));
    }

    #[test]
    fn control_eof_requests_graceful_teardown() {
        let state = ControlState::new();
        read_control(std::io::Cursor::new(Vec::<u8>::new()), &state, "test");
        assert!(state.stop_requested());
        assert!(!state.idr_pending());
    }

    #[test]
    fn wake_command_is_a_one_shot_input_signal_independent_of_idr() {
        let state = ControlState::new();
        read_control(std::io::Cursor::new(b"WAKE\nwake\nSTOP\n"), &state, "test");
        // A wake must never imply a keyframe: the two signals are independent.
        assert!(!state.idr_pending());
        assert!(state.take_input_activity());
        assert!(
            !state.take_input_activity(),
            "an input wake is consumed exactly once"
        );
    }

    #[test]
    fn access_unit_cap_is_16_mib_and_rejects_empty_output() {
        assert_eq!(MAX_ACCESS_UNIT_BYTES, 16 * 1024 * 1024);
        assert!(validate_access_unit(&[], true).is_err());
        assert!(
            validate_access_unit(&vec![0; MAX_ACCESS_UNIT_BYTES.saturating_add(1)], true).is_err()
        );
        assert!(write_access_unit(&mut Vec::new(), &[], true).is_err());
        assert!(write_access_unit(
            &mut Vec::new(),
            &vec![0; MAX_ACCESS_UNIT_BYTES.saturating_add(1)],
            true
        )
        .is_err());
    }

    #[test]
    fn framed_mode_token_is_position_independent() {
        let args = vec![
            "arcen-capenc".to_string(),
            "0".to_string(),
            "h265".to_string(),
            "yuv444".to_string(),
            FRAMED_OUTPUT_V1.to_string(),
        ];
        assert!(framed_output_from_args(&args));
    }

    #[test]
    fn cursor_mode_is_strict_and_defaults_local() {
        assert_eq!(
            cursor_mode_from_args(&["arcen-capenc".to_string()]).unwrap(),
            CursorCaptureMode::Local
        );
        assert_eq!(
            cursor_mode_from_args(&["arcen-capenc".to_string(), "cursor=host".to_string()])
                .unwrap(),
            CursorCaptureMode::Host
        );
        assert!(
            cursor_mode_from_args(&["arcen-capenc".to_string(), "cursor=dynamic".to_string()])
                .is_err()
        );
        assert!(CursorCaptureMode::Host.include_cursor());
        assert!(CursorCaptureMode::Host.requires_wgc());
        assert!(!CursorCaptureMode::Local.include_cursor());
        assert!(!CursorCaptureMode::Local.requires_wgc());
    }

    fn args_vec(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn variant_selection_drives_the_whole_colour_contract() {
        // Absent, the legacy contract is reconstructed from the positional
        // yuv444 token so existing invocations are unchanged.
        let legacy = requested_color(&args_vec(&["0", "h265", "60", "yuv444"]), true).unwrap();
        assert_eq!(legacy.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(legacy.bit_depth, BitDepth::Eight);
        assert_eq!(legacy.range, ColorRange::Limited);

        // An explicit variant selects every colour axis at once.
        let grading = requested_color(
            &args_vec(&["0", "h265", "variant=hevc-444-10-full-bt709"]),
            false,
        )
        .unwrap();
        assert_eq!(grading.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(grading.bit_depth, BitDepth::Ten);
        assert_eq!(grading.range, ColorRange::Full);
        assert_eq!(grading.matrix, ColorMatrix::Bt709);

        // The variant wins over the positional token rather than merging with
        // it, so a row in the findings file is unambiguous.
        let identity = requested_color(
            &args_vec(&["0", "h265", "yuv420", "variant=hevc-444-10-full-identity"]),
            false,
        )
        .unwrap();
        assert_eq!(identity.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(identity.matrix, ColorMatrix::Identity);
    }

    /// Intent parses from argv, defaults to latency-first, and refuses to
    /// guess — for the same reason `variant=` does. A session that asked for
    /// grading quality and silently got the interactive encoder would look
    /// like a codec regression and be debugged as one.
    #[test]
    fn intent_parses_defaults_to_interactive_and_refuses_to_guess() {
        assert_eq!(
            requested_intent(&args_vec(&["0", "h265", "60"])).unwrap(),
            EncodeIntent::Interactive,
            "absent intent must keep the shipped behaviour",
        );
        assert_eq!(
            requested_intent(&args_vec(&["0", "h265", "60", "intent=quality"])).unwrap(),
            EncodeIntent::Quality,
        );
        // Case is normalised, matching `variant=`.
        assert_eq!(
            requested_intent(&args_vec(&["intent=QUALITY"])).unwrap(),
            EncodeIntent::Quality,
        );
        assert!(requested_intent(&args_vec(&["intent=nonsense"])).is_err());
        assert!(requested_intent(&args_vec(&["intent=quality", "intent=interactive"])).is_err());
    }

    #[test]
    fn motion_priority_parses_defaults_to_detail_and_refuses_to_guess() {
        use arcen_media::video::MotionPriority;
        assert_eq!(
            requested_motion_priority(&args_vec(&["0", "h265", "60"])).unwrap(),
            MotionPriority::Detail,
            "absent priority must keep the shipped behaviour",
        );
        assert_eq!(
            requested_motion_priority(&args_vec(&["0", "h265", "60", "priority=motion"])).unwrap(),
            MotionPriority::Motion,
        );
        assert_eq!(
            requested_motion_priority(&args_vec(&["priority=MOTION"])).unwrap(),
            MotionPriority::Motion,
        );
        assert!(requested_motion_priority(&args_vec(&["priority=nonsense"])).is_err());
        assert!(
            requested_motion_priority(&args_vec(&["priority=detail", "priority=motion"])).is_err()
        );
    }

    /// The QP-map policy must default to off and refuse to guess, so a
    /// benchmark can never silently measure the wrong arm.
    #[test]
    fn qp_map_policy_parses_defaults_to_off_and_refuses_to_guess() {
        use crate::qp_map::QpMapPolicy;
        assert_eq!(
            requested_qp_map(&args_vec(&["0", "h265", "60"])).unwrap(),
            QpMapPolicy::Off,
        );
        assert_eq!(
            requested_qp_map(&args_vec(&["qp-map=on"])).unwrap(),
            QpMapPolicy::On,
        );
        assert_eq!(
            requested_qp_map(&args_vec(&["qp-map=NEUTRAL"])).unwrap(),
            QpMapPolicy::Neutral,
        );
        assert!(requested_qp_map(&args_vec(&["qp-map=maybe"])).is_err());
        assert!(requested_qp_map(&args_vec(&["qp-map=on", "qp-map=off"])).is_err());
    }

    #[test]
    fn max_bitrate_parses_as_an_optional_positive_u32() {
        assert_eq!(
            requested_encoder_max_bitrate_bps(&args_vec(&["0", "h265", "60"])).unwrap(),
            None
        );
        assert_eq!(
            requested_encoder_max_bitrate_bps(&args_vec(&["max-bitrate=250000000"])).unwrap(),
            Some(250_000_000)
        );
        assert!(requested_encoder_max_bitrate_bps(&args_vec(&["max-bitrate=0"])).is_err());
        assert!(requested_encoder_max_bitrate_bps(&args_vec(&["max-bitrate=nope"])).is_err());
        assert!(requested_encoder_max_bitrate_bps(&args_vec(&[
            "max-bitrate=250000000",
            "max-bitrate=1"
        ]))
        .is_err());
    }

    #[test]
    fn a_source_drawn_cursor_lets_openh264_state_cursor_host() {
        use arcen_media::video::CursorEvidence;
        let resolve = |cursor| {
            resolved_media_plan_for_source(
                EncoderBackend::OpenH264,
                "h264",
                ColorSpec::legacy(false),
                1920,
                1080,
                30,
                CursorCaptureMode::Host,
                cursor,
            )
        };
        let plan = resolve(CursorEvidence::Composited).expect("compositor cursor");
        assert_eq!(plan.cursor_mode, CursorMode::Host);
        assert!(plan.cursor_in_video);
        // Xorg MIT-SHM has no cursor in its pixels: unchanged refusal.
        assert!(resolve(CursorEvidence::Unknown).is_err());
        assert!(resolved_media_plan(
            EncoderBackend::OpenH264,
            "h264",
            ColorSpec::legacy(false),
            1920,
            1080,
            30,
            CursorCaptureMode::Host,
        )
        .is_err());
    }

    #[test]
    fn linux_software_policy_refuses_unimplementable_nvenc_arms() {
        use crate::qp_map::QpMapPolicy;
        assert!(linux_software_policy_supported(
            EncodeIntent::Interactive,
            QpMapPolicy::Off
        ));
        assert!(!linux_software_policy_supported(
            EncodeIntent::Quality,
            QpMapPolicy::Off
        ));
        assert!(!linux_software_policy_supported(
            EncodeIntent::Interactive,
            QpMapPolicy::Neutral
        ));
        assert!(!linux_software_policy_supported(
            EncodeIntent::Interactive,
            QpMapPolicy::On
        ));
    }

    #[test]
    fn unknown_or_repeated_variants_fail_rather_than_defaulting() {
        // Silently defaulting would mislabel the resulting stream, which is
        // the exact failure the colour work exists to remove.
        assert!(requested_variant(&args_vec(&["variant=hevc-444-12-full-bt709"])).is_err());
        assert!(requested_variant(&args_vec(&["variant=nonsense"])).is_err());
        assert!(requested_variant(&args_vec(&[
            "variant=hevc-444-10-full-bt709",
            "variant=h264-420-8-full-bt709"
        ]))
        .is_err());
        assert!(requested_variant(&args_vec(&["0", "h265"]))
            .unwrap()
            .is_none());
    }

    /// The bug this test guards against: `variant=<id>` used to parse and
    /// validate successfully while every real run entry point still built
    /// `ColorSpec::legacy(...)`, so the encoder silently produced 8-bit
    /// BT.709 limited regardless of what was requested. This traces a
    /// *realistic* argv (as `win::run_with_args`/`linux::run_with_args`
    /// actually receive it — output index, codec, fps, then `variant=`)
    /// through `requested_color` and into `resolved_media_plan`, the same
    /// function that builds the READY line a real run announces, so the
    /// assertion is not merely about the parser in isolation: it is about
    /// the exact contract a client would be told this session produced.
    /// `Encoder::new` itself cannot be exercised here (it needs a live
    /// device), but every real call site now feeds it this identical
    /// `color` value — see `win.rs`/`win_mf.rs`/`linux.rs`/`linux_x11.rs`.
    #[test]
    fn variant_argv_reaches_resolved_media_plan_with_the_requested_contract() {
        let args = args_vec(&["0", "h265", "60", "variant=hevc-444-10-full-bt709"]);
        let color = requested_color(&args, false).expect("a real, coherent probe-matrix variant");
        assert_eq!(color.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(color.bit_depth, BitDepth::Ten);
        assert_eq!(color.range, ColorRange::Full);
        assert_eq!(color.matrix, ColorMatrix::Bt709);

        let plan = resolved_media_plan(
            EncoderBackend::NativeNvenc,
            "h265",
            color,
            3840,
            2160,
            60,
            CursorCaptureMode::Local,
        )
        .expect("the grading-reference contract must resolve to a valid plan");
        assert_eq!(plan.video.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(plan.video.bit_depth, BitDepth::Ten);
        assert_eq!(plan.video.range, ColorRange::Full);
        assert_eq!(plan.video.matrix, ColorMatrix::Bt709);
        assert!(plan.supports_yuv444());
        assert!(plan.supports_main10());
        assert!(plan.supports_full_range());
    }

    #[test]
    fn openh264_ready_plan_is_h264_420_local_cursor_and_explicit_backend() {
        let plan = resolved_media_plan(
            EncoderBackend::OpenH264,
            "h264",
            crate::ColorSpec::legacy(false),
            1920,
            1080,
            30,
            CursorCaptureMode::Local,
        )
        .expect("valid OpenH264 plan");
        assert_eq!(plan.backend, EncoderBackend::OpenH264);
        assert_eq!(plan.video.codec, VideoCodec::H264);
        assert_eq!(plan.video.chroma, ChromaSubsampling::Yuv420);
        assert!(plan.supports_h264());
        assert!(!plan.supports_h265());
        assert!(!plan.supports_yuv444());
        assert!(!plan.cursor_in_video);
    }

    /// OpenH264 must refuse a host-composited cursor rather than quietly
    /// dropping it.
    ///
    /// The portable software encoder cannot composite the cursor into the
    /// frame, so a `Host` request is not a preference it can partially honour —
    /// `resolved_media_plan` rejects the whole plan. That matters because the
    /// alternative failure mode is a session that silently never shows a
    /// cursor.
    ///
    /// This case used to be asserted the other way round: the test requested
    /// `Host` and expected a valid plan with the cursor in video. That had
    /// stopped being true and the test was failing, invisibly, because an
    /// earlier `cargo check` step in the same CI job failed first and this one
    /// never ran.
    #[test]
    fn openh264_refuses_a_host_composited_cursor() {
        let error = resolved_media_plan(
            EncoderBackend::OpenH264,
            "h264",
            crate::ColorSpec::legacy(false),
            1920,
            1080,
            30,
            CursorCaptureMode::Host,
        )
        .expect_err("OpenH264 cannot composite a host cursor");
        assert!(
            error.contains("backend does not support"),
            "unexpected rejection reason: {error}"
        );
    }

    #[test]
    fn session_log_id_prefix_is_additive() {
        let id = CorrelationId::from_uuid_v4_bytes([0; 16]);
        assert_eq!(
            format_log_line("enc_fps=60", Some(&id)),
            "[capenc] enc_fps=60 sid=00000000-0000-4000-8000-000000000000"
        );
        assert_eq!(format_log_line("selftest", None), "[capenc] selftest");
    }
}
