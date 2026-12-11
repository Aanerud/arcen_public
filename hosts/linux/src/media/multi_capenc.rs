// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Multi-monitor `capenc` supervision: one dedicated `capenc` child per
//! applied monitor, reusing the existing single-child implementation
//! (`media::capenc`) for spawn/READY-validation/keyframe/shutdown so this
//! module never re-parses the `capenc` wire protocol.
//!
//! Every monitor's `capenc` child runs in its own OS process, which already
//! gives each pipeline independent bounded output (each child gets its own
//! [`CapencSession`] with its own bounded access-unit channel — see
//! `media::capenc::FRAME_CHANNEL_CAPACITY`) and independent Keel damage
//! -tracking state: Keel (`shared/keel`) runs inside the `arcen-capenc`
//! binary itself (see `hosts/capenc/src/linux_x11.rs`), not in this
//! supervisor, so one child process's private memory is already a fully
//! independent Keel instance — no additional Keel wiring belongs in the pier
//! process.
//!
//! Startup is atomic: [`MultiCapencSupervisor::start`] spawns pipelines in
//! plan order and, the moment any one child fails to start/reach READY,
//! stops every pipeline started so far (all at once, waited for within one
//! bound) before returning an error. No partial multi-monitor session is
//! ever left serving.
//!
//! # Carrier gate
//!
//! [`MULTI_MONITOR_CARRIER_READY`] is a hardcoded constant guarding real
//! multi-monitor delivery independently of the operator gate
//! (`session::multi_monitor::MultiMonitorGate::advertise_enabled`, itself
//! off by default). Carrier A (`muxed_reliable_stream`,
//! `session::monitor_mux::MonitorMux`) keeps every monitor's encoded video
//! multiplexed onto the session's one existing reliable transport stream —
//! it needs no additional transport, only the wiring in this module plus
//! `net::server::run_attachment`. Now that wiring is complete end to end
//! (admission, generated multi-head Xorg config integrated into
//! `session::launcher::DedicatedXorg`, exact RandR verification, one
//! `capenc` child per monitor, the fair `MonitorMux`, and the applied
//! capability published in `ServerHello`), this constant is `true`: the
//! default-off operator gate above is the actual, sole production safety
//! switch — no host ever advertises or admits `multi_monitor_v1` without an
//! operator explicitly opting in via `--multi-monitor`/configuration, no
//! matter what this constant is set to. The supervisor's atomic rollback
//! remains fully unit tested independently of both gates (with an
//! injectable fake spawner/shutdown so the rollback algorithm itself needs
//! no real `capenc` binary or GPU).

use std::path::PathBuf;

#[cfg(test)]
use arcen_media::video::EncoderBackend;
use arcen_media::{
    candidate_zero_codec, preflight_candidate_zero, software_fitted_size, CandidateCompat,
    CandidateRegion, CodecChoice, HardwareEncoder, SessionMonitorId, SlotPlanError, SoftwareFit,
    SoftwareOnly,
};
use arcen_outputs::{start_all_or_rollback, RollbackFailure};
use arcen_protocol::messages::CursorMode;
use arcen_telemetry::CorrelationId;
use thiserror::Error;

use crate::display::topology::{LinuxMonitorPlan, LinuxTopologyBackend, LinuxTopologyPlan};
use crate::logging::target;
use crate::session::identity::UserExecution;

use super::capenc::{
    self, BitrateRequester, CapencConfig, CapencSession, CapencStartError, EncoderSelection,
    IdrRequester,
};
use super::ResolvedMediaPlan;

/// Carrier gate for real multi-monitor `capenc` delivery. See the module
/// documentation: `true` now that Carrier A is fully wired end to end; the
/// operator's own explicit, default-off `--multi-monitor` configuration
/// remains the real, independent production safety switch.
pub const MULTI_MONITOR_CARRIER_READY: bool = true;

/// Per-session, per-monitor-independent facts shared by every pipeline this
/// session starts (binary, encoder policy, X session credentials).
#[derive(Debug, Clone)]
pub struct MonitorPipelineTemplate {
    pub binary: PathBuf,
    pub codec: String,
    pub encoder: EncoderSelection,
    pub fps: u32,
    /// Each monitor's own rate, by client display id
    /// (`Config::monitor_fps`): its Deck display's refresh within `fps`. A
    /// monitor not listed takes `fps`.
    pub monitor_fps: Vec<(String, u32)>,
    pub yuv444: bool,
    pub bit_depth: arcen_media::BitDepth,
    pub color_range: arcen_media::ColorRange,
    pub color_matrix: arcen_media::ColorMatrix,
    pub transfer: arcen_media::TransferCharacteristics,
    pub color_primaries: arcen_media::ColorPrimaries,
    /// What the desktop's code values mean, the same for every monitor.
    pub desktop_encoding: arcen_media::video::DesktopSignalEncoding,
    /// Encoder intent for the whole roster.
    ///
    /// Roster-wide rather than per monitor, for the same reason the codec is:
    /// a monitor encoding to a different budget than its peers would make one
    /// screen of a single desktop feel different from the next.
    pub intent: arcen_media::EncodeIntent,
    /// Motion/detail preference for the whole roster, for the same reason.
    pub motion_priority: arcen_media::video::MotionPriority,
    /// Damage-driven QP biasing for the whole roster.
    pub qp_map: arcen_media::video::QpMapPolicy,
    pub debug_diagnostics: bool,
    pub qp_map_config: Option<arcen_session::pier_config::QpMapConfig>,
    pub requested_pipeline: Option<arcen_media::video::PipelineId>,
    pub codec_pinned: bool,
    pub variant_pinned: bool,
    /// Optional native encoder ceiling from the served pipeline contract.
    pub encoder_max_bitrate_bps: Option<u32>,
    pub video_selection: arcen_protocol::messages::VideoSelectionIntent,
    /// What the Deck decodes, from its authenticated request: an adaptive
    /// roster past a codec's picture ceiling may climb only to a codec in
    /// it (`arcen_media::video::adaptive_codec_ladder_for_size`).
    pub client_video: Option<arcen_protocol::messages::ClientVideoCapabilitiesMsg>,
    pub cursor_mode: CursorMode,
    pub display: Option<String>,
    pub xauthority: Option<String>,
    pub execution: Option<UserExecution>,
    pub session_log_id: CorrelationId,
    /// One capture binding per monitor of a virtual-output topology (each
    /// headless Wayland output is its own stream); empty for dedicated Xorg,
    /// whose monitors are NvFBC outputs of one X display.
    pub capture_bindings: Vec<MonitorCaptureBinding>,
    /// The RandR output each monitor of the plan captures, by plan
    /// position, on a joined console shown as it is (another product's
    /// desktop, ADR 0025 §8); empty when outputs are addressed by position.
    pub output_names: Vec<String>,
}

/// Where one virtual output's capture comes from: the session-user
/// execution context whose environment carries that output's own capture
/// hand-off, and what the host's qualification proved for it.
#[derive(Debug, Clone)]
pub struct MonitorCaptureBinding {
    pub session_monitor_id: SessionMonitorId,
    /// The compositor connector the stream records.
    pub connector: String,
    /// Execution context carrying the output's hand-off.
    pub execution: UserExecution,
    /// The output's Wayland Speed evidence per codec token (rate and what
    /// it rests on); capenc takes the entry for the codec it encodes with.
    pub capture_rates_by_codec: Vec<(String, u32, arcen_media::video::CaptureRateEvidence)>,
    /// Whether the host verified the GPU import route.
    pub gpu_import_verified: bool,
}

impl MonitorPipelineTemplate {
    /// The rate `client_display_id`'s pipeline encodes at: its own entry in
    /// [`Self::monitor_fps`], never above [`Self::fps`].
    pub(crate) fn fps_for(&self, client_display_id: &str) -> u32 {
        self.monitor_fps
            .iter()
            .find(|(id, _)| id == client_display_id)
            .map_or(self.fps, |(_, fps)| (*fps).clamp(1, self.fps.max(1)))
    }

    pub(crate) fn qp_map_for_config(
        &self,
        config: &CapencConfig,
    ) -> arcen_media::video::QpMapPolicy {
        if config.encoder == EncoderSelection::SoftwareH264 {
            return arcen_media::video::QpMapPolicy::Off;
        }
        let codec = arcen_media::VideoCodec::from_token(&config.codec)
            .unwrap_or(arcen_media::VideoCodec::H264);
        let video = arcen_media::VideoConfiguration {
            codec,
            chroma: if config.yuv444 {
                arcen_media::ChromaSubsampling::Yuv444
            } else {
                arcen_media::ChromaSubsampling::Yuv420
            },
            bit_depth: config.bit_depth,
            range: config.color_range,
            matrix: config.color_matrix,
            primaries: config.color_primaries,
            transfer: config.transfer,
        };
        let resolved_video =
            arcen_media::video::resolve_desktop_plan(video, config.desktop_encoding)
                .map_or(video, |plan| plan.video);
        let served = arcen_media::video::served_pipeline(
            self.requested_pipeline,
            resolved_video,
            config.fps,
            config.motion_priority,
            arcen_media::video::ServedPipelineContext {
                backend: Some(arcen_media::video::AcceleratorClass::Hardware),
                exact_or_admin_override: self.codec_pinned
                    || self.variant_pinned
                    || self.requested_pipeline.is_none(),
            },
        );
        self.qp_map_config
            .as_ref()
            .and_then(|config| config.effective_token(served.token()).ok())
            .and_then(arcen_media::video::QpMapPolicy::from_token)
            .unwrap_or(self.qp_map)
    }
}

/// Typed rejection building [`MonitorPipelineSpec`]s from a [`LinuxTopologyPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MultiCapencConfigError {
    #[error("topology plan contains no monitors")]
    EmptyPlan,
    #[error("assigned head {0:?} is not a recognized DFP-N NvFBC output")]
    InvalidHeadToken(String),
    #[error("virtual output {0:?} has no capture binding (no stream of the session matches it)")]
    MissingCaptureBinding(SessionMonitorId),
    /// This experimental v1's fail-closed encoder-admission contract (see
    /// [`validate_uniform_exact_encoder_policy`]): `auto` is refused for a
    /// committed multi-monitor session outright, because its own
    /// per-attempt NVENC-then-software fallback (`media::capenc::spawn`)
    /// could independently pick a different backend — and, for the
    /// pipelines that fall back, a different clamped geometry — for each
    /// monitor's pipeline, silently diverging from the Xorg RandR geometry
    /// this session already committed to before any pipeline started.
    #[error(
        "multi-monitor sessions must pin an explicit concrete encoder (nvenc or software-h264); \
         auto could silently select a different backend/geometry per monitor after the Xorg \
         multi-head commit"
    )]
    AutoEncoderNotPermitted,
    /// Same contract, other half: an explicit `software-h264` pin is only
    /// safe when *every* monitor's already-committed Xorg geometry fits the
    /// software encoder's contract exactly, with no clamp at all — a
    /// per-monitor clamp here would silently diverge the delivered video
    /// geometry from the Xorg-committed one, exactly as `auto`'s hidden
    /// fallback could.
    #[error(
        "monitor {session_monitor_id:?}'s committed geometry {width}x{height} exceeds the \
         software encoder's exact limits (would be clamped to {fitted_width}x{fitted_height}); \
         pinning software-h264 for a multi-monitor session requires every monitor's committed \
         geometry to be served exactly, never clamped"
    )]
    SoftwareGeometryWouldClamp {
        session_monitor_id: SessionMonitorId,
        width: u32,
        height: u32,
        fitted_width: u32,
        fitted_height: u32,
    },
    #[error(
        "{required} display(s) require full-color NVENC but host policy allows only {limit} hardware session(s)"
    )]
    FullColorExceedsNvencLimit { required: usize, limit: usize },
    #[error(
        "display {} requires full color, but this Pier encodes with OpenH264 (H.264 4:2:0) and cannot serve a full-colour display",
        session_monitor_id.get()
    )]
    FullColorRequiresHardwareEncoder {
        session_monitor_id: SessionMonitorId,
    },
    #[error(
        "requested {requested} monitors but host policy allows only {limit} NVENC session(s) and software fallback is disabled"
    )]
    SoftwareFallbackDisabled { requested: usize, limit: usize },
    #[error(
        "the requested {codec} cannot encode a {width}x{height} monitor on NVENC (at most \
         {max_width}x{max_height}); an exact request keeps its codec, Auto would climb to one \
         that fits"
    )]
    CodecExceedsEncoder {
        codec: String,
        width: u32,
        height: u32,
        max_width: u32,
        max_height: u32,
    },
}

/// Admission-time (pre-spawn), pure preflight for this experimental v1's
/// fail-closed multi-monitor encoder contract: "committed multi-head
/// geometry must be exactly supported by every selected pipeline before
/// session commit."
///
/// Either the operator has pinned `nvenc` with no fallback, or has pinned
/// `software-h264` and every monitor's already-committed Xorg geometry
/// provably fits the software encoder's own contract exactly (checked here,
/// purely, via [`capenc::fit_to_encoder_limits`] — no process spawned, no
/// display mutated). `auto` and the Windows-only backend are refused
/// outright: see [`MultiCapencConfigError::AutoEncoderNotPermitted`].
///
/// This is the pure, pre-spawn half of the contract; see
/// [`verify_uniform_exact_pipeline_geometry`] for the post-READY half that
/// verifies what every pipeline actually reported once running. Also called
/// from `session::multi_monitor::admit_against_advertised_offer` — earlier
/// still, right after a requested topology is planned but before this host
/// ever calls `SessionRegistry::acquire()`/starts a dedicated Xorg for it —
/// so a policy-incompatible encoder/geometry combination never reaches an
/// Xorg commit at all, not just before `capenc` spawns. `pub(crate)` (not
/// private) for that cross-module admission-time reuse; kept in this module
/// rather than duplicated so the encoder/geometry contract has one
/// implementation.
pub(crate) fn validate_uniform_exact_encoder_policy(
    plan: &LinuxTopologyPlan,
    encoder: EncoderSelection,
) -> Result<(), MultiCapencConfigError> {
    match encoder {
        EncoderSelection::Auto
        | EncoderSelection::MediaFoundationHardware
        | EncoderSelection::SoftwareAv1 => Err(MultiCapencConfigError::AutoEncoderNotPermitted),
        EncoderSelection::NativeNvenc => Ok(()),
        EncoderSelection::SoftwareH264 => {
            for monitor in &plan.monitors {
                let (fitted_width, fitted_height) = capenc::fit_to_encoder_limits(
                    EncoderSelection::SoftwareH264,
                    monitor.width,
                    monitor.height,
                );
                if fitted_width != monitor.width || fitted_height != monitor.height {
                    return Err(MultiCapencConfigError::SoftwareGeometryWouldClamp {
                        session_monitor_id: monitor.session_monitor_id,
                        width: monitor.width,
                        height: monitor.height,
                        fitted_width,
                        fitted_height,
                    });
                }
            }
            Ok(())
        }
    }
}

/// One monitor's fully resolved `capenc` launch spec: which session monitor
/// it serves, which NvFBC output it captures, and its complete
/// [`CapencConfig`].
#[derive(Debug, Clone)]
pub struct MonitorPipelineSpec {
    pub session_monitor_id: SessionMonitorId,
    /// The `DFP-N` head this monitor was assigned by
    /// `display::topology::plan_topology`, kept only for diagnostics/logging
    /// and to mirror the token `session::xorg_multihead` renders into the
    /// Xorg config — never used to derive [`Self::output_index`].
    pub head: String,
    /// 0-based NvFBC desktop-output index, derived from this monitor's
    /// dense position within the plan-ordered monitor roster so it stays
    /// stable across restarts as long as head assignment does not change.
    pub output_index: u32,
    pub config: CapencConfig,
    /// The compositor connector of a virtual output's stream; `None` for an
    /// NvFBC output.
    pub virtual_output: Option<String>,
}

/// Casts a validated plan-roster position (always `<= MAX_MULTI_MONITOR_COUNT`,
/// see `arcen_media::MAX_MULTI_MONITOR_COUNT`) to the `u32` NvFBC expects.
#[allow(clippy::cast_possible_truncation)]
const fn dense_output_index(position: usize) -> u32 {
    position as u32
}

/// Validates that `head` is an NVIDIA `DFP-N` NvFBC-capable output token.
///
/// Defensive only: `display::topology::plan_topology` never assigns any
/// other token, but every field crossing from a topology plan into a
/// `capenc` launch spec is still explicitly validated here rather than
/// trusted blindly.
fn validate_head_token(head: &str) -> Result<(), MultiCapencConfigError> {
    if arcen_outputs::is_nvidia_dfp_head_token(head) {
        Ok(())
    } else {
        Err(MultiCapencConfigError::InvalidHeadToken(head.to_owned()))
    }
}

/// Builds one [`MonitorPipelineSpec`] per applied monitor in `plan`, in plan
/// order, sharing every session-wide `template` field and taking only
/// per-monitor width/height/output-index from the plan.
///
/// Each spec's `output_index` is this monitor's dense position within
/// `plan.monitors` — the exact same plan-ordered roster
/// `session::xorg_multihead::render_multi_head_xorg_config` renders into the
/// generated Xorg config's `ConnectedMonitor`/`MetaModes` option lines (see
/// `display::topology::plan_topology`'s head-assignment order) — not the
/// assigned `DFP-N` head token's own numeric suffix. NVIDIA's NvFBC
/// enumerates connected outputs densely in that same `ConnectedMonitor`
/// order, so a non-contiguous head selection (e.g. heads `DFP-0` and `DFP-2`
/// assigned together) still yields NvFBC output ordinals `0, 1` — never a
/// gap at `2` — while `DFP-1` and `DFP-3` assigned together likewise yield
/// `0, 1`. Parsing the head token's own suffix instead (e.g. treating
/// `DFP-2` as NvFBC output `2`) would silently point `capenc` at the wrong
/// physical output, or an output that does not exist on this dense screen at
/// all, whenever any head roster is non-contiguous or does not start at
/// `DFP-0`.
///
/// # Errors
///
/// Returns an error when the plan has no monitors or an assigned head is not
/// a recognized `DFP-N` token (defensive: `display::topology::plan_topology`
/// never produces one).
pub fn build_pipeline_specs(
    plan: &LinuxTopologyPlan,
    template: &MonitorPipelineTemplate,
) -> Result<Vec<MonitorPipelineSpec>, MultiCapencConfigError> {
    if plan.monitors.is_empty() {
        return Err(MultiCapencConfigError::EmptyPlan);
    }
    validate_uniform_exact_encoder_policy(plan, template.encoder)?;
    let virtual_outputs = plan.backend == LinuxTopologyBackend::VirtualOutputs;
    plan.monitors
        .iter()
        .enumerate()
        .map(|(position, monitor)| {
            let binding = if virtual_outputs {
                Some(
                    template
                        .capture_bindings
                        .iter()
                        .find(|binding| binding.session_monitor_id == monitor.session_monitor_id)
                        .ok_or(MultiCapencConfigError::MissingCaptureBinding(
                            monitor.session_monitor_id,
                        ))?,
                )
            } else {
                validate_head_token(&monitor.head)?;
                None
            };
            let output_index = dense_output_index(position);
            let execution = binding.map_or_else(
                || template.execution.clone(),
                |binding| Some(binding.execution.clone()),
            );
            let capture_rates_by_codec = binding
                .map(|binding| binding.capture_rates_by_codec.clone())
                .unwrap_or_default();
            let gpu_import_verified = binding.is_some_and(|binding| binding.gpu_import_verified);
            let (display, xauthority) = if virtual_outputs {
                (None, None)
            } else {
                (template.display.clone(), template.xauthority.clone())
            };
            Ok(MonitorPipelineSpec {
                session_monitor_id: monitor.session_monitor_id,
                head: monitor.head.clone(),
                output_index,
                virtual_output: binding.map(|binding| binding.connector.clone()),
                config: CapencConfig {
                    binary: template.binary.clone(),
                    output_index,
                    output_name: template.output_names.get(position).cloned(),
                    codec: template.codec.clone(),
                    encoder: template.encoder,
                    fps: template.fps_for(&monitor.client_display_id),
                    yuv444: template.yuv444,
                    // Auth-time intent is resolved before the topology is
                    // committed, so every monitor receives the same final
                    // session colour contract and the first hello stays true.
                    bit_depth: template.bit_depth,
                    color_range: template.color_range,
                    color_matrix: template.color_matrix,
                    transfer: template.transfer,
                    color_primaries: template.color_primaries,
                    desktop_encoding: template.desktop_encoding,
                    video_selection: template.video_selection,
                    codec_pinned: false,
                    variant_pinned: false,
                    // Encoder intent follows the template for the same reason
                    // the colour axes now do: it is resolved once for the
                    // session, so a monitor added to the roster must not
                    // silently encode to a different budget than its peers.
                    intent: template.intent,
                    motion_priority: template.motion_priority,
                    qp_map: template.qp_map_for_config(&CapencConfig {
                        binary: template.binary.clone(),
                        output_index,
                        output_name: None,
                        codec: template.codec.clone(),
                        encoder: template.encoder,
                        fps: template.fps_for(&monitor.client_display_id),
                        yuv444: template.yuv444,
                        bit_depth: template.bit_depth,
                        color_range: template.color_range,
                        color_matrix: template.color_matrix,
                        transfer: template.transfer,
                        color_primaries: template.color_primaries,
                        desktop_encoding: template.desktop_encoding,
                        video_selection: template.video_selection,
                        codec_pinned: false,
                        variant_pinned: false,
                        intent: template.intent,
                        motion_priority: template.motion_priority,
                        qp_map: template.qp_map,
                        debug_diagnostics: template.debug_diagnostics,
                        encoder_max_bitrate_bps: template.encoder_max_bitrate_bps,
                        width: monitor.width,
                        height: monitor.height,
                        cursor_mode: template.cursor_mode,
                        capture_rate: None,
                        capture_rate_evidence: arcen_media::video::CaptureRateEvidence::Measured,
                        capture_rates_by_codec: capture_rates_by_codec.clone(),
                        speed_runtime_shortfall: false,
                        gpu_import_verified,
                        // No wide proof covers several outputs at once (a wide
                        // request is served as Auto before this; see
                        // `Config::wayland_multi_output`).
                        wayland_fidelity_args: Vec::new(),
                        refine: None,
                        canvas: None,
                        display: display.clone(),
                        xauthority: xauthority.clone(),
                        execution: execution.clone(),
                        session_log_id: template.session_log_id.clone(),
                    }),
                    debug_diagnostics: template.debug_diagnostics,
                    encoder_max_bitrate_bps: template.encoder_max_bitrate_bps,
                    width: monitor.width,
                    height: monitor.height,
                    cursor_mode: template.cursor_mode,
                    // A virtual output's Speed evidence and import route are
                    // its own hand-off's; NvFBC outputs have neither.
                    capture_rate: None,
                    capture_rate_evidence: arcen_media::video::CaptureRateEvidence::Measured,
                    capture_rates_by_codec,
                    speed_runtime_shortfall: false,
                    gpu_import_verified,
                    // No wide proof covers several outputs at once (a wide
                    // request is served as Auto before this; see
                    // `Config::wayland_multi_output`).
                    wayland_fidelity_args: Vec::new(),
                    refine: None,
                    canvas: None,
                    display,
                    xauthority,
                    execution,
                    session_log_id: template.session_log_id.clone(),
                },
            })
        })
        .collect()
}

/// The released Linux candidate rule, as named shared policies (#627 step 4).
///
/// Each field is a 0.23.2 behaviour kept so moving onto the shared generator
/// changes no decision; #627 step 5 resolves them (`scripts/ci/platform-differences.toml`).
/// `ceiling` is the operator's NVENC session ceiling, which a software-only
/// roster is still checked against.
pub(crate) const fn released_candidate_compat(ceiling: Option<u8>) -> CandidateCompat {
    CandidateCompat {
        software_fit: SoftwareFit::UnchangedByResolver,
        software_fps_cap: Some(30),
        software_only: SoftwareOnly::SessionVideo { ceiling },
    }
}

/// The candidate rule of a Linux Pier whose multi-monitor encoder is
/// OpenH264: the shared checked all-software set, as on the Windows Pier
/// (GAP-077). Every display gets OpenH264's own contract (H.264 4:2:0,
/// eight-bit, at most its 60 FPS) whatever video the session asked for, a
/// full-colour display is refused, and no NVENC ceiling or fallback
/// permission applies to a host that has no hardware encode. Only the
/// software fit keeps the released Linux rule (GAP-074).
pub(crate) const fn software_only_candidate_compat() -> CandidateCompat {
    CandidateCompat {
        software_fit: SoftwareFit::UnchangedByResolver,
        software_fps_cap: None,
        software_only: SoftwareOnly::CheckedAllSoftware,
    }
}

/// The hardware a multi-monitor roster with `encoder` encodes on, and the
/// candidate rule it plans under: OpenH264 alone for a software-only
/// roster, NVENC under the released Linux rule otherwise (the only other
/// encoder a multi-monitor roster admits, [`validate_uniform_exact_encoder_policy`]).
pub(crate) const fn roster_hardware(
    encoder: EncoderSelection,
    ceiling: Option<u8>,
) -> (HardwareEncoder, CandidateCompat) {
    match encoder {
        EncoderSelection::SoftwareH264 => (HardwareEncoder::None, software_only_candidate_compat()),
        _ => (
            HardwareEncoder::Present {
                backend: arcen_media::video::EncoderBackend::NativeNvenc,
                ceiling,
            },
            released_candidate_compat(ceiling),
        ),
    }
}

/// One committed monitor as the shared candidate generator sees it: its
/// committed geometry is both the footprint and the stream.
pub(crate) fn candidate_region(monitor: &LinuxMonitorPlan, fps: u32) -> CandidateRegion {
    CandidateRegion {
        session_monitor_id: monitor.session_monitor_id,
        primary: monitor.primary,
        quality_intent: monitor.quality_intent,
        footprint: (monitor.width, monitor.height),
        stream: (monitor.width, monitor.height),
        fps,
    }
}

impl From<SlotPlanError> for MultiCapencConfigError {
    fn from(error: SlotPlanError) -> Self {
        match error {
            SlotPlanError::FullColorExceedsHardwareCeiling { required, ceiling } => {
                Self::FullColorExceedsNvencLimit {
                    required,
                    limit: ceiling,
                }
            }
            SlotPlanError::FullColorWithoutHardwareEncoder { session_monitor_id } => {
                Self::FullColorRequiresHardwareEncoder { session_monitor_id }
            }
            SlotPlanError::SoftwareFallbackDisabled { requested, ceiling } => {
                Self::SoftwareFallbackDisabled {
                    requested,
                    limit: ceiling,
                }
            }
            SlotPlanError::SoftwareGeometryUnsupported {
                session_monitor_id,
                width,
                height,
            } => {
                let (fitted_width, fitted_height) = software_fitted_size((width, height));
                Self::SoftwareGeometryWouldClamp {
                    session_monitor_id,
                    width,
                    height,
                    fitted_width,
                    fitted_height,
                }
            }
            SlotPlanError::CodecExceedsEncoder {
                codec,
                width,
                height,
                max_width,
                max_height,
            } => Self::CodecExceedsEncoder {
                codec: codec.token().to_owned(),
                width,
                height,
                max_width,
                max_height,
            },
        }
    }
}

/// The NVENC codec attachment-time candidate zero asks of its hardware
/// displays, for the auth-time preflight: the session's codec when exact, or
/// the first rung of an adaptive roster's ladder for these displays, as
/// [`crate::media::encoder_admission::plan_encoder_sets`] chooses it. `None`
/// when the session's multi-monitor encoder is not NVENC (no hardware codec
/// to check) or its codec token is unknown.
#[must_use]
pub fn candidate_zero_nvenc_codec(
    plan: &LinuxTopologyPlan,
    encoder: EncoderSelection,
    codec: &str,
    video_selection: arcen_protocol::messages::VideoSelectionIntent,
    client_video: Option<arcen_protocol::messages::ClientVideoCapabilitiesMsg>,
) -> Option<arcen_media::VideoCodec> {
    if encoder != EncoderSelection::NativeNvenc {
        return None;
    }
    let preferred = arcen_media::VideoCodec::from_token(codec)?;
    let choice =
        if video_selection == arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance {
            CodecChoice::AdaptiveRoster {
                client: client_video,
            }
        } else {
            CodecChoice::Exact
        };
    let regions = plan
        .monitors
        .iter()
        .map(|monitor| candidate_region(monitor, 1))
        .collect::<Vec<_>>();
    Some(candidate_zero_codec(
        &regions,
        arcen_media::video::EncoderBackend::NativeNvenc,
        preferred,
        choice,
    ))
}

/// Auth-time admission of a committed topology for the session's
/// multi-monitor `encoder`: what attachment-time planning refuses for
/// candidate zero (the shared [`preflight_candidate_zero`] under the rule
/// [`roster_hardware`] gives it), before any Xorg is committed. On NVENC that
/// is the operator's ceiling and fallback permission and, with candidate
/// zero's NVENC codec ([`candidate_zero_nvenc_codec`]), a display kept on
/// NVENC that codec cannot encode, with the same codec-and-size reason
/// attachment gives. On OpenH264 it is the checked all-software set's
/// refusals (a full-colour display, a stream OpenH264 cannot take).
pub fn validate_monitor_resource_policy(
    plan: &LinuxTopologyPlan,
    encoder: EncoderSelection,
    nvenc_session_limit: Option<u8>,
    allow_software_fallback: bool,
    hardware_codec: Option<arcen_media::VideoCodec>,
) -> Result<(), MultiCapencConfigError> {
    let regions = plan
        .monitors
        .iter()
        .map(|monitor| candidate_region(monitor, 1))
        .collect::<Vec<_>>();
    let (hardware, compat) = roster_hardware(encoder, nvenc_session_limit);
    Ok(preflight_candidate_zero(
        &regions,
        hardware,
        allow_software_fallback,
        &compat,
        hardware_codec,
    )?)
}

/// Typed rejection from [`MultiCapencSupervisor::start`].
#[derive(Debug, Error)]
pub enum MultiCapencStartError {
    #[error("the capenc multi-monitor carrier is not yet enabled on this host")]
    CarrierNotYetEnabled,
    #[error("multi-monitor pipeline configuration is invalid: {0}")]
    InvalidConfig(#[from] MultiCapencConfigError),
    #[error(
        "monitor pipeline {session_monitor_id:?} (head {head}, output {output_index}) failed to start: {source}"
    )]
    PipelineStartFailed {
        session_monitor_id: SessionMonitorId,
        head: String,
        output_index: u32,
        failure_index: usize,
        #[source]
        source: CapencStartError,
        rollback_failures: Vec<RollbackFailure<std::convert::Infallible>>,
    },
}

/// What a set of monitors serves, from each monitor's admitted epoch: their
/// common contract, or Auto's when they differ (one monitor serving Auto
/// means the set does not run the stronger contract), so the label never
/// claims more than every monitor serves.
fn set_admitted_epoch(
    epochs: &[arcen_media::video::AdmittedEpoch],
) -> Option<arcen_media::video::AdmittedEpoch> {
    // TODO: a mixed set without an Auto member (for example Grading beside
    // Speed) should report the weakest contract, or none, rather than the
    // first; no Wayland multi-monitor set can mix them today (Speed and the
    // wide contracts are served as Auto there).
    let first = *epochs.first()?;
    if epochs.iter().all(|epoch| epoch.pipeline == first.pipeline) {
        return Some(first);
    }
    epochs
        .iter()
        .copied()
        .find(|epoch| epoch.pipeline == arcen_media::video::PipelineId::Auto)
        .or(Some(first))
}

/// One running monitor pipeline's routing plus its opaque handle (a real
/// [`CapencPipelineHandle`] in production, an injectable fake in tests).
#[derive(Debug)]
struct MonitorPipeline<H> {
    session_monitor_id: SessionMonitorId,
    /// Kept alongside `output_index` purely for diagnostics/logging (see
    /// [`MonitorPipelineSpec::head`]) — never used to route capture traffic.
    head: String,
    output_index: u32,
    handle: H,
}

/// A running `capenc` child plus its resolved media plan, held per monitor.
pub struct CapencPipelineHandle {
    pub session: CapencSession,
    pub plan: ResolvedMediaPlan,
}

/// Supervises one `capenc` child per applied monitor for one session.
///
/// Construction is atomic (see [`arcen_outputs::start_all_or_rollback`]); once built, every
/// pipeline in [`Self::pipelines`] is independently running and READY. One
/// monitor whose pipeline ended is restarted alone: [`Self::begin_restart`]
/// takes it out of the set with the spec it was started with (the same
/// output, encoder request and geometry), [`MonitorRestart::start`] starts
/// the replacement without holding the supervisor, and [`Self::adopt`] puts
/// it back once it is proven. Whether it may be, and whether the replacement
/// came up on the same binding, is the shared
/// [`arcen_media::video::MonitorRestarts`] decision (#685). A set that cannot
/// be kept whole calls [`Self::shutdown`]: never a subset left running.
pub struct MultiCapencSupervisor {
    pipelines: Vec<MonitorPipeline<CapencPipelineHandle>>,
    /// Every monitor's launch spec, in start order, for a restart on the
    /// same binding.
    specs: Vec<MonitorPipelineSpec>,
    /// What each monitor was first served with (its video contract and
    /// cursor authority), which every replacement must serve again.
    served: Vec<(SessionMonitorId, ResolvedMediaPlan)>,
    /// The attachment's retirement fence: every child of this set, each
    /// replacement too, is started under it and keeps it until it is seen
    /// to exit, however its stop ends (bounded, cancelled or dropped), so
    /// the attachment's caller gives nothing back before every one is gone.
    retirement: capenc::ChildFence,
}

/// One monitor's restart, taken out of its supervisor: the ended child (to
/// reap) and what its replacement is started from and must serve. Dropping
/// it kills the ended child.
pub struct MonitorRestart {
    ended: Option<CapencSession>,
    spec: MonitorPipelineSpec,
    served: ResolvedMediaPlan,
    retirement: capenc::ChildFence,
}

/// A restarted monitor pipeline that is not serving yet: the caller checks
/// its binding, pumps its frames from a keyframe, then
/// [adopts](MultiCapencSupervisor::adopt) it. Dropping it kills the child.
pub struct StartedReplacement {
    session: CapencSession,
    spec: MonitorPipelineSpec,
    frames: Option<tokio::sync::mpsc::Receiver<crate::media::annexb::AccessUnit>>,
    plan: ResolvedMediaPlan,
    binding: arcen_media::video::MonitorBinding,
}

/// Why a monitor's replacement pipeline did not start.
#[derive(Debug, Error)]
pub enum MonitorReplaceError {
    #[error("monitor {0:?} is not part of this session's topology")]
    UnknownMonitor(SessionMonitorId),
    #[error("the replacement pipeline failed to start: {0}")]
    Start(#[source] CapencStartError),
    #[error("the replacement pipeline gave no frame stream")]
    NoFrames,
    #[error("the replacement pipeline would serve another contract ({})", .0.token())]
    ContractChanged(arcen_media::video::BindingMismatch),
}

/// A replacement serves what its monitor was served, or nothing: another
/// video contract or cursor authority is refused, never shown to the Deck
/// it was not negotiated with.
fn check_served_contract(
    served: &ResolvedMediaPlan,
    replacement: &ResolvedMediaPlan,
) -> Result<(), MonitorReplaceError> {
    match arcen_media::video::served_contract_mismatch(served, replacement) {
        Some(mismatch) => Err(MonitorReplaceError::ContractChanged(mismatch)),
        None => Ok(()),
    }
}

/// A restart's child that was not seen to exit: terminal, as a failed start
/// not seen to exit is, so no encoder is started beside it (F-04).
fn unreaped(reason: &'static str) -> MonitorReplaceError {
    MonitorReplaceError::Start(CapencStartError::StartAbandoned(Box::new(
        CapencStartError::PipelineRefused(reason),
    )))
}

/// A restart's reap of the child it replaces, waited for only within
/// [`capenc::FENCED_REAP_BOUND`]: past it the stop goes on, owning the
/// child, on its own task, and the restart is abandoned as for an exit not
/// seen, so a reap that never ends cannot hold the attachment's other
/// monitors' ends back.
async fn reap_ended(stops: Vec<tokio::task::JoinHandle<bool>>) -> Result<(), MonitorReplaceError> {
    if stops_within(stops, capenc::FENCED_REAP_BOUND).await {
        Ok(())
    } else {
        Err(unreaped("the ended capenc's exit was not seen"))
    }
}
impl MonitorRestart {
    /// Reaps the ended child, then starts a replacement on the same output
    /// with the same encoder request. `rebound` carries a virtual output's
    /// current hand-off when its stream was replaced; the connector it names
    /// is checked by the caller against the original binding. A replacement
    /// that would serve another video contract or cursor authority is
    /// stopped and refused. Otherwise `idr` (with every clone of it, the
    /// monitor's queue's and its bitrate requester's included) follows the
    /// new child.
    ///
    /// # Errors
    ///
    /// When the replacement fails to start or serves another contract;
    /// nothing of the replacement is left running. When the ended child was
    /// not seen to exit within [`capenc::FENCED_REAP_BOUND`] (its stop goes
    /// on, on its own task), or a refused replacement was not seen to exit
    /// within that bound (its stop goes on the same way), the error is the
    /// terminal [`CapencStartError::StartAbandoned`] and nothing else is
    /// started on the output.
    pub async fn start(
        self,
        rebound: Option<&MonitorCaptureBinding>,
        idr: &IdrRequester,
    ) -> Result<StartedReplacement, MonitorReplaceError> {
        let Self {
            ended,
            mut spec,
            served,
            retirement,
        } = self;
        reap_ended(begin_stops(ended)).await?;
        if let Some(binding) = rebound {
            spec.virtual_output = Some(binding.connector.clone());
            spec.config.execution = Some(binding.execution.clone());
        }
        let (mut session, plan) = capenc::spawn_fenced(spec.config.clone(), &retirement)
            .await
            .map_err(MonitorReplaceError::Start)?;
        if let Err(refused) = check_served_contract(&served, &plan) {
            if !stops_within(begin_stops([session]), capenc::FENCED_REAP_BOUND).await {
                return Err(unreaped("a refused replacement's exit was not seen"));
            }
            return Err(refused);
        }
        let Some(frames) = session.take_frames() else {
            if !stops_within(begin_stops([session]), capenc::FENCED_REAP_BOUND).await {
                return Err(unreaped("a frameless replacement's exit was not seen"));
            }
            return Err(MonitorReplaceError::NoFrames);
        };
        idr.retarget(&session);
        let binding = monitor_binding(&spec, &plan);
        Ok(StartedReplacement {
            session,
            spec,
            frames: Some(frames),
            plan,
            binding,
        })
    }
}

impl StartedReplacement {
    /// What the replacement is bound to, for the shared restart check.
    #[must_use]
    pub const fn binding(&self) -> &arcen_media::video::MonitorBinding {
        &self.binding
    }

    /// The replacement's resolved media plan.
    #[must_use]
    pub const fn plan(&self) -> ResolvedMediaPlan {
        self.plan
    }

    /// The replacement's access-unit stream, once.
    pub fn take_frames(
        &mut self,
    ) -> Option<tokio::sync::mpsc::Receiver<crate::media::annexb::AccessUnit>> {
        self.frames.take()
    }

    /// Stops a replacement that is not adopted. Returns whether its child
    /// was seen to exit, as [`CapencSession::shutdown`] does.
    #[must_use]
    pub async fn shutdown(self) -> bool {
        self.session.shutdown().await
    }

    /// A replacement around `session`, bound as the tests' first monitor.
    #[cfg(test)]
    pub(crate) fn around(session: CapencSession) -> Self {
        let spec = tests::spec(1, 0);
        let plan = tests::resolved_plan(EncoderBackend::NativeNvenc, 1920, 1080);
        let binding = monitor_binding(&spec, &plan);
        Self {
            session,
            spec,
            frames: None,
            plan,
            binding,
        }
    }
}

/// What a monitor pipeline is bound to, for the shared restart decision: the
/// output it captures (the `NvFBC` ordinal, and the connector of a virtual
/// output or the `RandR` output of a shown console) and what it encodes.
fn monitor_binding(
    spec: &MonitorPipelineSpec,
    plan: &ResolvedMediaPlan,
) -> arcen_media::video::MonitorBinding {
    arcen_media::video::MonitorBinding {
        output_ordinal: spec.output_index,
        connector: spec
            .virtual_output
            .clone()
            .or_else(|| spec.config.output_name.clone()),
        adapter: None,
        backend: plan.backend,
        codec: plan.video.codec,
        width: plan.width,
        height: plan.height,
    }
}

impl MultiCapencSupervisor {
    /// Starts one `capenc` child per spec, atomically.
    ///
    /// # Errors
    ///
    /// Returns [`MultiCapencStartError::CarrierNotYetEnabled`] unconditionally
    /// while [`MULTI_MONITOR_CARRIER_READY`] is `false` (today, always), or
    /// [`MultiCapencStartError::PipelineStartFailed`] when any child fails to
    /// spawn or reach READY. The failing child itself is killed and waited
    /// for within [`capenc::FENCED_REAP_BOUND`] (past it, reaped on its own)
    /// before its start returns, so the rollback begins without waiting on
    /// it; every previously started child in this call has then been told
    /// to stop, all at once, and waited for within
    /// [`capenc::FENCED_REAP_BOUND`] before the error is returned; a child
    /// still running past that bound goes on being stopped and reaped on a
    /// task of its own. Every child is started under `retirement`, the
    /// attachment's fence, which it keeps until it is seen to exit.
    pub async fn start(
        specs: Vec<MonitorPipelineSpec>,
        retirement: capenc::ChildFence,
    ) -> Result<Self, MultiCapencStartError> {
        if !MULTI_MONITOR_CARRIER_READY {
            return Err(MultiCapencStartError::CarrierNotYetEnabled);
        }
        let restart_specs = specs.clone();
        // A sibling's rollback only begins its stop: every stop runs at once,
        // each on a task that keeps the child until it is reaped, and the
        // group is waited for within one bound below.
        let mut stops = Vec::new();
        let started = start_all_or_rollback(
            specs,
            |spec| {
                let session_monitor_id = spec.session_monitor_id;
                let head = spec.head.clone();
                let output_index = spec.output_index;
                let retirement = retirement.clone();
                async move {
                    capenc::spawn_fenced(spec.config, &retirement)
                        .await
                        .map(|(session, plan)| MonitorPipeline {
                            session_monitor_id,
                            head: head.clone(),
                            output_index,
                            handle: CapencPipelineHandle { session, plan },
                        })
                        .map_err(|source| (session_monitor_id, head, output_index, source))
                }
            },
            |pipeline: MonitorPipeline<CapencPipelineHandle>| {
                tracing::warn!(
                    target: target::CAPENC,
                    head = pipeline.head,
                    output_index = pipeline.output_index,
                    "rolling back monitor pipeline after a sibling pipeline failed to start"
                );
                stops.extend(begin_stops([pipeline.handle.session]));
                std::future::ready(Ok::<(), std::convert::Infallible>(()))
            },
        )
        .await;
        let pipelines = match started {
            Ok(pipelines) => pipelines,
            Err(failure) => {
                if !stops_within(stops, capenc::FENCED_REAP_BOUND).await {
                    tracing::warn!(
                        target: target::CAPENC,
                        "a rolled-back monitor pipeline was not seen to exit within its bound; its stop goes on"
                    );
                }
                let failure_index = failure.index();
                let rollback_failures = failure.rollback_failures().to_vec();
                let (session_monitor_id, head, output_index, source) = failure.into_start_error();
                return Err(MultiCapencStartError::PipelineStartFailed {
                    session_monitor_id,
                    head,
                    output_index,
                    failure_index,
                    source,
                    rollback_failures,
                });
            }
        };
        tracing::info!(
            target: target::CAPENC,
            monitors = pipelines.len(),
            "multi-monitor capenc pipelines started"
        );
        let served = pipelines
            .iter()
            .map(|pipeline| (pipeline.session_monitor_id, pipeline.handle.plan))
            .collect();
        Ok(Self {
            pipelines,
            specs: restart_specs,
            served,
            retirement,
        })
    }

    /// The shared restart state for this set, every monitor on the binding
    /// it started with, fenced to `generation`.
    #[must_use]
    pub fn restart_state(
        &self,
        generation: arcen_media::TopologyGeneration,
    ) -> arcen_media::video::MonitorRestarts {
        arcen_media::video::MonitorRestarts::new(
            generation,
            self.pipelines.iter().filter_map(|pipeline| {
                let spec = self
                    .specs
                    .iter()
                    .find(|spec| spec.session_monitor_id == pipeline.session_monitor_id)?;
                Some((
                    pipeline.session_monitor_id,
                    monitor_binding(spec, &pipeline.handle.plan),
                ))
            }),
        )
    }

    /// Takes one monitor's restart out of the set: its ended child (when it
    /// is still in the set) and the spec and served plan its replacement
    /// starts from. The other monitors keep running.
    ///
    /// # Errors
    ///
    /// When the monitor is not in this topology.
    pub fn begin_restart(
        &mut self,
        session_monitor_id: SessionMonitorId,
    ) -> Result<MonitorRestart, MonitorReplaceError> {
        let spec = self
            .specs
            .iter()
            .find(|spec| spec.session_monitor_id == session_monitor_id)
            .cloned()
            .ok_or(MonitorReplaceError::UnknownMonitor(session_monitor_id))?;
        let served = self
            .served
            .iter()
            .find(|(monitor, _)| *monitor == session_monitor_id)
            .map(|(_, plan)| *plan)
            .ok_or(MonitorReplaceError::UnknownMonitor(session_monitor_id))?;
        let ended = self
            .pipelines
            .iter()
            .position(|pipeline| pipeline.session_monitor_id == session_monitor_id)
            .map(|position| self.pipelines.remove(position).handle.session);
        Ok(MonitorRestart {
            ended,
            spec,
            served,
            retirement: self.retirement.clone(),
        })
    }

    /// Puts a proven replacement back into the set, in start order, as its
    /// monitor's pipeline; its spec (with a virtual output's new hand-off)
    /// is the one a later restart starts from.
    pub fn adopt(&mut self, replacement: StartedReplacement) {
        let StartedReplacement {
            session,
            spec,
            plan,
            ..
        } = replacement;
        let session_monitor_id = spec.session_monitor_id;
        let Some(spec_index) = self
            .specs
            .iter()
            .position(|known| known.session_monitor_id == session_monitor_id)
        else {
            // Not part of this topology: never served.
            tokio::spawn(session.shutdown());
            return;
        };
        if let Some(position) = self
            .pipelines
            .iter()
            .position(|pipeline| pipeline.session_monitor_id == session_monitor_id)
        {
            let stale = self.pipelines.remove(position);
            tokio::spawn(stale.handle.session.shutdown());
        }
        let position = self
            .pipelines
            .iter()
            .filter(|pipeline| {
                self.specs
                    .iter()
                    .position(|spec| spec.session_monitor_id == pipeline.session_monitor_id)
                    .is_some_and(|index| index < spec_index)
            })
            .count();
        self.pipelines.insert(
            position,
            MonitorPipeline {
                session_monitor_id,
                head: spec.head.clone(),
                output_index: spec.output_index,
                handle: CapencPipelineHandle { session, plan },
            },
        );
        self.specs[spec_index] = spec;
    }

    /// Returns the session monitor ids and NvFBC output indices of every
    /// currently running pipeline, in start order.
    #[must_use]
    pub fn routes(&self) -> Vec<(SessionMonitorId, u32)> {
        self.pipelines
            .iter()
            .map(|pipeline| (pipeline.session_monitor_id, pipeline.output_index))
            .collect()
    }

    /// Every monitor pipeline's per-second content proofs, in start order
    /// (`arcen_telemetry::ContentWindow`), each with its monitor and the
    /// rate that monitor is served at, for session health.
    #[must_use]
    pub fn content_windows(
        &self,
    ) -> Vec<(
        SessionMonitorId,
        u32,
        crate::media::capenc::ContentWindowCell,
    )> {
        self.pipelines
            .iter()
            .map(|pipeline| {
                (
                    pipeline.session_monitor_id,
                    pipeline.handle.plan.fps,
                    pipeline.handle.session.content_window(),
                )
            })
            .collect()
    }

    /// Returns a cloneable keyframe-request handle for one monitor's
    /// pipeline, or `None` when `session_monitor_id` is not running.
    #[must_use]
    pub fn idr_for(&self, session_monitor_id: SessionMonitorId) -> Option<IdrRequester> {
        self.pipelines
            .iter()
            .find(|pipeline| pipeline.session_monitor_id == session_monitor_id)
            .map(|pipeline| pipeline.handle.session.idr())
    }

    /// Takes every running pipeline's access-unit frame stream, resolved
    /// media plan, and keyframe-request handle, in start order, so the
    /// caller (`net::server`, Carrier A wiring) can build one
    /// `session::client::FrameQueue` and one generalized frame pump per
    /// monitor and feed them into a `session::monitor_mux::MonitorMux`.
    ///
    /// Each pipeline's underlying frame stream can only be taken once (it is
    /// an `Option` inside `CapencSession`); calling this more than once
    /// yields fewer entries the second time, one per pipeline whose stream
    /// had not already been taken.
    pub fn take_frame_sources(&mut self) -> Vec<MonitorFrameSource> {
        self.pipelines
            .iter_mut()
            .filter_map(|pipeline| {
                let frames = pipeline.handle.session.take_frames()?;
                Some(MonitorFrameSource {
                    session_monitor_id: pipeline.session_monitor_id,
                    head: pipeline.head.clone(),
                    frames,
                    plan: pipeline.handle.plan,
                    idr: pipeline.handle.session.idr(),
                    bitrate: pipeline.handle.session.bitrate(),
                })
            })
            .collect()
    }

    /// The contract the monitors' captures admitted, when each decided
    /// admission itself (Wayland outputs): see [`set_admitted_epoch`].
    /// `None` when any monitor stated none (an NvFBC capture).
    #[must_use]
    pub fn admitted_epoch(&self) -> Option<arcen_media::video::AdmittedEpoch> {
        let epochs = self
            .pipelines
            .iter()
            .map(|pipeline| {
                pipeline
                    .handle
                    .session
                    .capture_admission()?
                    .served()?
                    .epoch()
            })
            .collect::<Option<Vec<_>>>()?;
        set_admitted_epoch(&epochs)
    }

    /// Shuts down every pipeline. Always terminates every child even if one
    /// shutdown observes an error internally (each `CapencSession::shutdown`
    /// call is itself already best-effort/idempotent-safe). Returns whether
    /// every child was seen to exit.
    ///
    /// Every child's stop begins at once ([`begin_stops`]), so one child
    /// that does not stop never holds back another's.
    pub async fn shutdown(self) -> bool {
        let mut reaped = true;
        for stop in begin_stops(
            self.pipelines
                .into_iter()
                .map(|pipeline| pipeline.handle.session),
        ) {
            reaped &= stop.await.unwrap_or(false);
        }
        reaped
    }
}

/// Begins every session's stop at once, each on a task of its own that
/// keeps the child (and any fence it holds) until it is reaped, so one
/// child that does not stop never holds back another's.
fn begin_stops(
    sessions: impl IntoIterator<Item = CapencSession>,
) -> Vec<tokio::task::JoinHandle<bool>> {
    sessions
        .into_iter()
        .map(|session| tokio::spawn(session.shutdown()))
        .collect()
}

/// Whether every stop begun by [`begin_stops`] saw its child exit, the
/// whole group waited for within one `bound`: past it the stops go on, on
/// their own tasks, and the group is reported as not seen to exit.
async fn stops_within(
    stops: Vec<tokio::task::JoinHandle<bool>>,
    bound: std::time::Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + bound;
    let mut reaped = true;
    for stop in stops {
        reaped &= matches!(tokio::time::timeout_at(deadline, stop).await, Ok(Ok(true)));
    }
    reaped
}

/// One running monitor pipeline's frame source, extracted from a
/// [`MultiCapencSupervisor`] for the caller to build a per-monitor
/// `FrameQueue` + frame pump + `MonitorMux`.
pub struct MonitorFrameSource {
    pub session_monitor_id: SessionMonitorId,
    /// Kept for diagnostics/logging only, mirroring
    /// [`MonitorPipelineSpec::head`] — never used for routing.
    pub head: String,
    pub frames: tokio::sync::mpsc::Receiver<crate::media::annexb::AccessUnit>,
    pub plan: ResolvedMediaPlan,
    pub idr: IdrRequester,
    pub bitrate: BitrateRequester,
}

/// Typed post-READY rejection: what every started pipeline's own resolved
/// [`ResolvedMediaPlan`] must still prove true. See
/// [`verify_uniform_exact_pipeline_geometry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum MultiCapencGeometryError {
    #[error(
        "monitor {session_monitor_id:?} resolved capenc geometry \
         {resolved_width}x{resolved_height} does not exactly match its committed Xorg geometry \
         {committed_width}x{committed_height}"
    )]
    GeometryMismatch {
        session_monitor_id: SessionMonitorId,
        committed_width: u32,
        committed_height: u32,
        resolved_width: u32,
        resolved_height: u32,
    },
}

/// Verifies every started pipeline's own resolved [`ResolvedMediaPlan`]
/// exactly matches its monitor's already-committed Xorg/RandR geometry.
/// Mixed backends are intentional when host policy assigns overflow monitors
/// to exact software 4:2:0 pipelines.
///
/// Defense in depth alongside the pure, pre-spawn
/// [`validate_uniform_exact_encoder_policy`] (invoked from
/// [`build_pipeline_specs`]): that preflight already makes a *policy*-driven
/// silent clamp or backend split structurally impossible for the two
/// concrete encoder requests this host permits, but this still verifies
/// what capenc's own child processes actually reported in their READY
/// handshake, rather than trusting the preflight computation alone — a real
/// hardware quirk that clamps one monitor's NVENC geometry, for instance, is
/// still caught here even though no policy asked for it.
///
/// A monitor with no matching started `source` is intentionally skipped
/// here (silently, from this check's own point of view): the caller
/// separately verifies the plan's primary has a matching started pipeline,
/// and the roster/order itself is `session::randr_verify`'s job — this
/// check only ever asserts something about a pipeline that actually exists.
pub fn verify_uniform_exact_pipeline_geometry(
    plan: &LinuxTopologyPlan,
    sources: &[MonitorFrameSource],
) -> Result<(), MultiCapencGeometryError> {
    for monitor in &plan.monitors {
        let Some(source) = sources
            .iter()
            .find(|source| source.session_monitor_id == monitor.session_monitor_id)
        else {
            continue;
        };
        if source.plan.width != monitor.width || source.plan.height != monitor.height {
            return Err(MultiCapencGeometryError::GeometryMismatch {
                session_monitor_id: monitor.session_monitor_id,
                committed_width: monitor.width,
                committed_height: monitor.height,
                resolved_width: source.plan.width,
                resolved_height: source.plan.height,
            });
        }
    }
    Ok(())
}

/// One attachment's active capenc backend: either the legacy single-child
/// session every non-multi-monitor attachment still uses, or a Carrier A
/// [`MultiCapencSupervisor`] running one child per applied monitor.
///
/// Kept as a thin enum (mirroring
/// [`crate::session::monitor_mux::VideoSource`]) with only a unifying
/// [`Self::shutdown`] so every existing single-monitor `capenc.shutdown()`
/// call site in `net::server::run_attachment` keeps working unchanged
/// regardless of which variant is active. Every other single-monitor touch
/// point (`idr`, frame stream, resolved media plan, health/backpressure
/// stats) instead uses the *primary* monitor's own values, extracted once at
/// spawn time — see the module documentation on why a combined multi-future
/// pump is unnecessary.
pub enum CapencHandle {
    Single(CapencSession),
    Multi(MultiCapencSupervisor),
}

impl CapencHandle {
    /// The served contract a capture source stated in its admission (the
    /// Wayland provider), or `None` when the source made no admission
    /// decision of its own (Xorg, multi-monitor).
    #[must_use]
    pub fn admitted_epoch(&self) -> Option<arcen_media::video::AdmittedEpoch> {
        match self {
            Self::Single(session) => session.capture_admission()?.served()?.epoch(),
            Self::Multi(supervisor) => supervisor.admitted_epoch(),
        }
    }

    /// Why a single capture serves another pipeline than it was asked for,
    /// when it decided that itself (the Wayland provider), whatever the
    /// reason: Speed with no qualified rate on this copy path or at this
    /// size (#769), HDR on an output whose HDR state is not proven, a
    /// software fallback. `None` for a capture
    /// that serves what it was asked, or decided nothing. A multi-monitor
    /// set is `None`, so its served pipeline names only the plan-time
    /// reason, as before #769.
    #[must_use]
    pub fn admission_downgrade(&self) -> Option<arcen_media::video::AdmissionReason> {
        match self {
            Self::Single(session) => session.capture_admission()?.admission.downgrade_reason(),
            Self::Multi(_) => None,
        }
    }

    /// Shuts down the active backend: the single child, or every running
    /// monitor pipeline in the supervisor. Returns whether every child was
    /// seen to exit.
    pub async fn shutdown(self) -> bool {
        match self {
            Self::Single(session) => session.shutdown().await,
            Self::Multi(supervisor) => supervisor.shutdown().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_protocol::messages::MonitorQualityIntentMsg;
    use std::sync::{Arc, Mutex};

    /// Validated test-builder for a nonzero [`SessionMonitorId`], centralizing
    /// the one `.expect()` this module's fixtures need instead of scattering
    /// it across every call site.
    fn sid(value: u16) -> SessionMonitorId {
        SessionMonitorId::new(value).expect("nonzero session monitor id")
    }

    fn config_for(output_index: u32) -> CapencConfig {
        CapencConfig {
            binary: PathBuf::from("/nonexistent/arcen-capenc"),
            output_index,
            output_name: None,
            codec: "h264".to_owned(),
            encoder: EncoderSelection::Auto,
            fps: 60,
            yuv444: false,
            bit_depth: arcen_media::BitDepth::Eight,
            color_range: arcen_media::ColorRange::Limited,
            color_matrix: arcen_media::ColorMatrix::Bt709,
            transfer: arcen_media::TransferCharacteristics::Bt709,
            color_primaries: arcen_media::ColorPrimaries::Bt709,
            desktop_encoding: arcen_media::video::DesktopSignalEncoding::Sdr,
            video_selection: arcen_protocol::messages::VideoSelectionIntent::Exact,
            codec_pinned: false,
            variant_pinned: false,
            intent: arcen_media::EncodeIntent::default(),
            motion_priority: arcen_media::video::MotionPriority::Detail,
            qp_map: arcen_media::video::QpMapPolicy::default(),
            debug_diagnostics: false,
            encoder_max_bitrate_bps: None,
            width: 1920,
            height: 1080,
            cursor_mode: CursorMode::Local,
            capture_rate: None,
            capture_rate_evidence: arcen_media::video::CaptureRateEvidence::Measured,
            capture_rates_by_codec: Vec::new(),
            speed_runtime_shortfall: false,
            gpu_import_verified: false,
            wayland_fidelity_args: Vec::new(),
            refine: None,
            canvas: None,
            display: None,
            xauthority: None,
            execution: None,
            session_log_id: CorrelationId::from_uuid_v4_bytes([0; 16]),
        }
    }

    pub(super) fn spec(session_monitor_id: u16, output_index: u32) -> MonitorPipelineSpec {
        MonitorPipelineSpec {
            virtual_output: None,
            session_monitor_id: sid(session_monitor_id),
            head: format!("DFP-{output_index}"),
            output_index,
            config: config_for(output_index),
        }
    }

    fn monitor_plan(session_monitor_id: u16, head: &str, primary: bool) -> LinuxMonitorPlan {
        monitor_plan_sized(session_monitor_id, head, primary, 1920, 1080)
    }

    fn monitor_plan_sized(
        session_monitor_id: u16,
        head: &str,
        primary: bool,
        width: u32,
        height: u32,
    ) -> LinuxMonitorPlan {
        LinuxMonitorPlan {
            refresh_hz: 60,
            width_mm: 0,
            height_mm: 0,
            session_monitor_id: sid(session_monitor_id),
            client_display_id: format!("display-{session_monitor_id}"),
            head: head.to_owned(),
            x: 0,
            y: 0,
            width,
            height,
            logical_rect: arcen_media::LogicalRect::new(
                arcen_media::LogicalPoint::from_pixels(0, 0).expect("logical origin"),
                arcen_media::LogicalSize::from_pixels(u64::from(width), u64::from(height))
                    .expect("logical size"),
            )
            .expect("logical rect"),
            physical_size: arcen_media::PhysicalSize::new(width, height).expect("physical size"),
            scale: arcen_media::Scale120::new(120).expect("unit scale"),
            rotation: arcen_media::Rotation::Degrees0,
            primary,
            quality_intent: MonitorQualityIntentMsg::BandwidthOptimized,
            mode_token: format!("{width}x{height}"),
        }
    }

    fn template() -> MonitorPipelineTemplate {
        MonitorPipelineTemplate {
            capture_bindings: Vec::new(),
            output_names: Vec::new(),
            binary: PathBuf::from("/nonexistent/arcen-capenc"),
            codec: "h264".to_owned(),
            // `NativeNvenc`, not `Auto`: these fixtures exercise
            // `build_pipeline_specs`'s head-token/output-index derivation,
            // not its encoder-policy preflight (see
            // `validate_uniform_exact_encoder_policy_*` below for that).
            encoder: EncoderSelection::NativeNvenc,
            fps: 60,
            monitor_fps: Vec::new(),
            yuv444: false,
            bit_depth: arcen_media::BitDepth::Eight,
            color_range: arcen_media::ColorRange::Limited,
            color_matrix: arcen_media::ColorMatrix::Bt709,
            transfer: arcen_media::TransferCharacteristics::Bt709,
            color_primaries: arcen_media::ColorPrimaries::Bt709,
            desktop_encoding: arcen_media::video::DesktopSignalEncoding::Sdr,
            intent: arcen_media::EncodeIntent::default(),
            motion_priority: arcen_media::video::MotionPriority::Detail,
            qp_map: arcen_media::video::QpMapPolicy::default(),
            debug_diagnostics: false,
            qp_map_config: None,
            requested_pipeline: None,
            codec_pinned: false,
            variant_pinned: false,
            encoder_max_bitrate_bps: None,
            video_selection: arcen_protocol::messages::VideoSelectionIntent::Exact,
            client_video: None,
            cursor_mode: CursorMode::Local,
            display: None,
            xauthority: None,
            execution: None,
            session_log_id: CorrelationId::from_uuid_v4_bytes([0; 16]),
        }
    }

    fn virtual_binding(session_monitor_id: u16, connector: &str) -> MonitorCaptureBinding {
        let identity = crate::session::identity::UserIdentity {
            username: "artist".into(),
            uid: 1001,
            gid: 100,
            supplementary_groups: vec![100],
            home: "/home/artist".into(),
            shell: "/bin/bash".into(),
        };
        let runtime_dir = crate::session::wayland::private_runtime_dir(1001, "c9");
        let ready = crate::session::wayland::WaylandAgentReady {
            compositor: "gnome-shell".into(),
            input_socket: runtime_dir.join(crate::session::wayland::INPUT_SOCKET_NAME),
            runtime_dir: runtime_dir.clone(),
            wayland_display: "wayland-0".into(),
            outputs: vec![],
            streams: vec![],
            input_device_types: 7,
            generation: 3,
            compositor_render_node: None,
            compositor_gpu_pci: None,
            compositor_gpu_vendor: None,
            output_mode: arcen_session::wayland_outputs::VirtualOutputMode::RemoteMonitors,
            output_socket: None,
            clipboard: None,
            x11: None,
            cursor_mode: crate::session::wayland::StreamCursorMode::Embedded,
            composition: None,
        };
        let handoff = arcen_media::video::capture_handoff::PipeWireCaptureHandoff::new(
            40 + u32::from(session_monitor_id),
            connector,
            3,
            (1920, 1080),
            (0, 0),
            crate::session::wayland::StreamCursorMode::Embedded.screencast(),
            &runtime_dir,
        )
        .expect("hand-off");
        let environment = crate::session::identity::SessionEnvironment::build_wayland(
            &identity,
            "gnome",
            None,
            [("XDG_SESSION_ID".into(), "c9".into())],
        )
        .with_wayland_session(&ready, &handoff);
        MonitorCaptureBinding {
            session_monitor_id: sid(session_monitor_id),
            connector: connector.to_owned(),
            execution: UserExecution::new(identity, environment),
            capture_rates_by_codec: vec![(
                "h264".to_owned(),
                58,
                arcen_media::video::CaptureRateEvidence::Measured,
            )],
            gpu_import_verified: true,
        }
    }

    #[test]
    fn virtual_outputs_capture_each_monitor_from_its_own_binding() {
        let plan = LinuxTopologyPlan {
            backend: LinuxTopologyBackend::VirtualOutputs,
            generation: arcen_media::TopologyGeneration::new(1).expect("generation"),
            virtual_width: 3840,
            virtual_height: 1080,
            monitors: vec![
                monitor_plan(1, "virtual-1", true),
                monitor_plan(2, "virtual-2", false),
            ],
        };
        let mut template = template();
        template.display = Some(":0".into());
        template.capture_bindings =
            vec![virtual_binding(2, "Meta-2"), virtual_binding(1, "Meta-1")];
        let specs = build_pipeline_specs(&plan, &template).expect("specs");
        for (spec, connector) in specs.iter().zip(["Meta-1", "Meta-2"]) {
            assert_eq!(spec.virtual_output.as_deref(), Some(connector));
            assert_eq!(
                spec.config.display, None,
                "a Wayland capture names no X display"
            );
            assert_eq!(spec.config.capture_rate, None);
            assert_eq!(
                spec.config.capture_rates_by_codec,
                vec![(
                    "h264".to_owned(),
                    58,
                    arcen_media::video::CaptureRateEvidence::Measured
                )]
            );
            assert!(spec.config.gpu_import_verified);
            let execution = spec.config.execution.as_ref().expect("execution");
            assert_eq!(
                execution
                    .environment
                    .get(arcen_media::video::capture_handoff::CAPTURE_OUTPUT_ENV),
                Some(connector),
                "each monitor's capenc gets its own output's environment"
            );
        }

        template.capture_bindings.pop();
        assert!(matches!(
            build_pipeline_specs(&plan, &template),
            Err(MultiCapencConfigError::MissingCaptureBinding(id)) if id == sid(1)
        ));
    }

    fn template_with_encoder(encoder: EncoderSelection) -> MonitorPipelineTemplate {
        MonitorPipelineTemplate {
            capture_bindings: Vec::new(),
            output_names: Vec::new(),
            encoder,
            ..template()
        }
    }

    pub(super) fn resolved_plan(
        backend: EncoderBackend,
        width: u32,
        height: u32,
    ) -> ResolvedMediaPlan {
        ResolvedMediaPlan {
            backend,
            video: arcen_media::VideoConfiguration::legacy_h264(),
            width,
            height,
            fps: 60,
            codecs: arcen_media::CodecSet::from_slice(&[arcen_media::VideoCodec::H264]),
            chroma: arcen_media::ChromaSet::from_slice(&[arcen_media::ChromaSubsampling::Yuv420]),
            bit_depths: arcen_media::BitDepthSet::from_slice(&[arcen_media::BitDepth::Eight]),
            ranges: arcen_media::ColorRangeSet::from_slice(&[arcen_media::ColorRange::Limited]),
            cursor_mode: CursorMode::Local,
            cursor_in_video: false,
        }
    }

    /// F-04: an ended child whose exit was not seen ends the restart as
    /// terminal; no replacement is spawned on the same output.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_unreaped_ended_child_abandons_the_restart_without_a_replacement() {
        let child = tokio::process::Command::new("sh")
            .args(["-c", "sleep 30"])
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("spawn fixture");
        let pid = nix::unistd::Pid::from_raw(
            i32::try_from(child.id().expect("a running fixture")).expect("pid"),
        );
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).expect("kill fixture");
        nix::sys::wait::waitpid(pid, None).expect("reap fixture elsewhere");
        let restart = MonitorRestart {
            ended: Some(capenc::test_support::session_around(child)),
            spec: spec(1, 0),
            served: resolved_plan(EncoderBackend::NativeNvenc, 1920, 1080),
            retirement: capenc::ChildFence::new().0,
        };
        let (idr, _rx) = capenc::test_support::fake_idr();
        // The spec's binary does not exist: a spawn would fail with `Spawn`.
        assert!(matches!(
            restart.start(None, &idr).await,
            Err(MonitorReplaceError::Start(
                CapencStartError::StartAbandoned(_)
            ))
        ));
    }

    #[test]
    fn a_replacement_with_another_cursor_authority_or_contract_is_refused() {
        let served = ResolvedMediaPlan {
            cursor_mode: CursorMode::Host,
            cursor_in_video: true,
            ..resolved_plan(EncoderBackend::NativeNvenc, 1920, 1080)
        };
        assert!(check_served_contract(&served, &served).is_ok());
        // Same output, backend, codec and geometry (the binding check
        // passes) but the replacement no longer draws the pointer.
        let local = ResolvedMediaPlan {
            cursor_mode: CursorMode::Local,
            cursor_in_video: false,
            ..served
        };
        assert!(matches!(
            check_served_contract(&served, &local),
            Err(MonitorReplaceError::ContractChanged(
                arcen_media::video::BindingMismatch::CursorAuthority
            ))
        ));
        let mut ten_bit = served;
        ten_bit.video.bit_depth = arcen_media::BitDepth::Ten;
        assert!(matches!(
            check_served_contract(&served, &ten_bit),
            Err(MonitorReplaceError::ContractChanged(
                arcen_media::video::BindingMismatch::VideoContract
            ))
        ));
    }

    fn frame_source(
        session_monitor_id: u16,
        head: &str,
        plan: ResolvedMediaPlan,
    ) -> MonitorFrameSource {
        let (idr, _rx) = capenc::test_support::fake_idr();
        let bitrate = capenc::test_support::fake_bitrate(&idr);
        let (_tx, frames) = tokio::sync::mpsc::channel(1);
        MonitorFrameSource {
            session_monitor_id: sid(session_monitor_id),
            head: head.to_owned(),
            frames,
            plan,
            idr,
            bitrate,
        }
    }

    #[test]
    fn validate_head_token_accepts_known_tokens_and_rejects_unknown_ones() {
        assert_eq!(validate_head_token("DFP-0"), Ok(()));
        assert_eq!(validate_head_token("DFP-3"), Ok(()));
        assert_eq!(validate_head_token("DFP-4"), Ok(()));
        assert_eq!(
            validate_head_token("HDMI-0"),
            Err(MultiCapencConfigError::InvalidHeadToken(
                "HDMI-0".to_owned()
            ))
        );
    }

    #[test]
    fn build_pipeline_specs_rejects_an_empty_plan() {
        let plan = LinuxTopologyPlan {
            backend: crate::display::topology::LinuxTopologyBackend::DedicatedXorg,
            generation: arcen_media::TopologyGeneration::new(1).expect("generation"),
            virtual_width: 0,
            virtual_height: 0,
            monitors: Vec::new(),
        };
        assert_eq!(
            build_pipeline_specs(&plan, &template()).unwrap_err(),
            MultiCapencConfigError::EmptyPlan
        );
    }

    #[test]
    fn build_pipeline_specs_derives_dense_output_indices_for_non_contiguous_heads_dfp_0_and_dfp_2()
    {
        // Heads DFP-0 and DFP-2 assigned together (DFP-1 unused) must still
        // enumerate as dense NvFBC output ordinals 0 and 1 — not 0 and 2 —
        // while each spec's own `head` token still reports the real DFP-N
        // assignment for diagnostics.
        let plan = LinuxTopologyPlan {
            backend: crate::display::topology::LinuxTopologyBackend::DedicatedXorg,
            generation: arcen_media::TopologyGeneration::new(1).expect("generation"),
            virtual_width: 3840,
            virtual_height: 1080,
            monitors: vec![
                monitor_plan(1, "DFP-0", true),
                monitor_plan(2, "DFP-2", false),
            ],
        };
        let specs = build_pipeline_specs(&plan, &template()).expect("specs");
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].head, "DFP-0");
        assert_eq!(specs[0].output_index, 0);
        assert_eq!(specs[0].config.output_index, 0);
        assert_eq!(specs[1].head, "DFP-2");
        assert_eq!(specs[1].output_index, 1);
        assert_eq!(specs[1].config.output_index, 1);
    }

    #[test]
    fn build_pipeline_specs_preserves_the_auth_time_colour_contract_on_every_monitor() {
        let plan = LinuxTopologyPlan {
            backend: crate::display::topology::LinuxTopologyBackend::DedicatedXorg,
            generation: arcen_media::TopologyGeneration::new(1).expect("generation"),
            virtual_width: 3840,
            virtual_height: 1080,
            monitors: vec![
                monitor_plan(1, "DFP-0", true),
                monitor_plan(2, "DFP-2", false),
            ],
        };
        let mut template = template();
        template.codec = "h265".to_string();
        template.yuv444 = true;
        template.bit_depth = arcen_media::BitDepth::Ten;
        template.color_range = arcen_media::ColorRange::Full;
        template.video_selection = arcen_protocol::messages::VideoSelectionIntent::ColorFidelity;
        let specs = build_pipeline_specs(&plan, &template).expect("specs");
        assert!(specs.iter().all(|spec| {
            spec.config.codec == "h265"
                && spec.config.yuv444
                && spec.config.bit_depth == arcen_media::BitDepth::Ten
                && spec.config.color_range == arcen_media::ColorRange::Full
                && spec.config.video_selection
                    == arcen_protocol::messages::VideoSelectionIntent::ColorFidelity
        }));
    }

    #[test]
    fn build_pipeline_specs_derives_dense_output_indices_for_non_contiguous_heads_dfp_1_and_dfp_3()
    {
        // Same property, shifted by one head: DFP-1 + DFP-3 (DFP-0/DFP-2
        // unused) must still enumerate as dense NvFBC output ordinals 0, 1.
        let plan = LinuxTopologyPlan {
            backend: crate::display::topology::LinuxTopologyBackend::DedicatedXorg,
            generation: arcen_media::TopologyGeneration::new(1).expect("generation"),
            virtual_width: 3840,
            virtual_height: 1080,
            monitors: vec![
                monitor_plan(1, "DFP-1", true),
                monitor_plan(2, "DFP-3", false),
            ],
        };
        let specs = build_pipeline_specs(&plan, &template()).expect("specs");
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].head, "DFP-1");
        assert_eq!(specs[0].output_index, 0);
        assert_eq!(specs[0].config.output_index, 0);
        assert_eq!(specs[1].head, "DFP-3");
        assert_eq!(specs[1].output_index, 1);
        assert_eq!(specs[1].config.output_index, 1);
    }

    #[test]
    fn build_pipeline_specs_rejects_an_unrecognized_head_token() {
        let plan = LinuxTopologyPlan {
            backend: crate::display::topology::LinuxTopologyBackend::DedicatedXorg,
            generation: arcen_media::TopologyGeneration::new(1).expect("generation"),
            virtual_width: 1920,
            virtual_height: 1080,
            monitors: vec![monitor_plan(1, "HDMI-0", true)],
        };
        assert_eq!(
            build_pipeline_specs(&plan, &template()).unwrap_err(),
            MultiCapencConfigError::InvalidHeadToken("HDMI-0".to_owned())
        );
    }

    fn two_head_plan_sized(width: u32, height: u32) -> LinuxTopologyPlan {
        LinuxTopologyPlan {
            backend: crate::display::topology::LinuxTopologyBackend::DedicatedXorg,
            generation: arcen_media::TopologyGeneration::new(1).expect("generation"),
            virtual_width: width * 2,
            virtual_height: height,
            monitors: vec![
                monitor_plan_sized(1, "DFP-0", true, width, height),
                monitor_plan_sized(2, "DFP-1", false, width, height),
            ],
        }
    }

    #[test]
    fn build_pipeline_specs_rejects_auto_encoder_for_a_multi_monitor_plan() {
        let plan = two_head_plan_sized(1920, 1080);
        assert_eq!(
            build_pipeline_specs(&plan, &template_with_encoder(EncoderSelection::Auto))
                .unwrap_err(),
            MultiCapencConfigError::AutoEncoderNotPermitted
        );
    }

    #[test]
    fn build_pipeline_specs_rejects_windows_media_foundation_encoder_for_a_multi_monitor_plan() {
        let plan = two_head_plan_sized(1920, 1080);
        assert_eq!(
            build_pipeline_specs(
                &plan,
                &template_with_encoder(EncoderSelection::MediaFoundationHardware)
            )
            .unwrap_err(),
            MultiCapencConfigError::AutoEncoderNotPermitted
        );
    }

    #[test]
    fn build_pipeline_specs_rejects_software_h264_when_a_monitor_would_be_clamped() {
        // 5120x3200 exceeds OpenH264's own 3840x2160 and would be
        // silently, aspect-preservingly scaled down — the exact scenario
        // issue #3 must fail closed on. The exact fitted values come from
        // `capenc::fit_to_encoder_limits`'s own scaling, not a naive clamp.
        let plan = two_head_plan_sized(5120, 3200);
        let error = build_pipeline_specs(
            &plan,
            &template_with_encoder(EncoderSelection::SoftwareH264),
        )
        .unwrap_err();
        let (fitted_width, fitted_height) =
            capenc::fit_to_encoder_limits(EncoderSelection::SoftwareH264, 5120, 3200);
        assert_ne!(
            (fitted_width, fitted_height),
            (5120, 3200),
            "fixture must actually exercise a real clamp"
        );
        assert_eq!(
            error,
            MultiCapencConfigError::SoftwareGeometryWouldClamp {
                session_monitor_id: sid(1),
                width: 5120,
                height: 3200,
                fitted_width,
                fitted_height,
            }
        );
    }

    #[test]
    fn build_pipeline_specs_accepts_software_h264_when_every_monitor_geometry_is_exactly_within_limits(
    ) {
        // 3840x2160 is exactly OpenH264's own ceiling: no clamp occurs, so
        // an explicit software-h264 pin must be accepted.
        let plan = two_head_plan_sized(3840, 2160);
        let specs = build_pipeline_specs(
            &plan,
            &template_with_encoder(EncoderSelection::SoftwareH264),
        )
        .expect("exact-fit software geometry must be accepted");
        assert_eq!(specs.len(), 2);
    }

    #[test]
    fn build_pipeline_specs_accepts_native_nvenc_unconditionally_at_preflight() {
        // NVENC's real per-GPU limits can't be pre-validated without I/O, so
        // the pure preflight never rejects it on geometry grounds, even at a
        // resolution that would clamp under software-h264.
        let plan = two_head_plan_sized(2560, 1600);
        let specs =
            build_pipeline_specs(&plan, &template_with_encoder(EncoderSelection::NativeNvenc))
                .expect("nvenc pin must be accepted unconditionally at preflight");
        assert_eq!(specs.len(), 2);
    }

    #[test]
    fn each_monitor_pipeline_encodes_at_its_own_rate_within_the_session() {
        let plan = two_head_plan_sized(1920, 1080);
        let mut template = template_with_encoder(EncoderSelection::NativeNvenc);
        template.fps = 120;
        template.monitor_fps = vec![
            (plan.monitors[0].client_display_id.clone(), 30),
            // A listed rate above the session's is held to it.
            (plan.monitors[1].client_display_id.clone(), 240),
        ];
        let specs = build_pipeline_specs(&plan, &template).expect("specs");
        assert_eq!(specs[0].config.fps, 30);
        assert_eq!(specs[1].config.fps, 120);
        // A monitor not listed takes the session's rate.
        template.monitor_fps.clear();
        let specs = build_pipeline_specs(&plan, &template).expect("specs");
        assert!(specs.iter().all(|spec| spec.config.fps == 120));
    }

    #[test]
    fn grading_quality_intent_reaches_every_monitor_pipeline() {
        let plan = two_head_plan_sized(1920, 1080);
        let mut template = template_with_encoder(EncoderSelection::NativeNvenc);
        template.intent = arcen_media::EncodeIntent::Quality;
        let specs = build_pipeline_specs(&plan, &template).expect("quality roster");
        assert!(specs
            .iter()
            .all(|spec| spec.config.intent == arcen_media::EncodeIntent::Quality));
    }

    /// Candidate zero of the shared planner for one NVENC session: the specs
    /// the resource policy assigns at that ceiling.
    fn candidate_zero_specs(
        plan: &LinuxTopologyPlan,
        template: &MonitorPipelineTemplate,
        nvenc_session_limit: Option<u8>,
    ) -> Vec<MonitorPipelineSpec> {
        let mut template = template.clone();
        template.display = Some(":99".to_owned());
        crate::media::encoder_admission::plan_encoder_sets(
            plan,
            &template,
            nvenc_session_limit,
            true,
        )
        .expect("candidate zero")
        .primary_specs()
        .to_vec()
    }

    #[test]
    fn resource_policy_assigns_primary_nvenc_and_exact_secondary_software() {
        let mut plan = two_head_plan_sized(1920, 1080);
        plan.monitors[1].width = 1800;
        plan.monitors[1].height = 1130;
        plan.monitors[1].mode_token = "1800x1130".to_string();
        let specs = candidate_zero_specs(&plan, &template(), Some(1));

        assert_eq!(specs[0].config.encoder, EncoderSelection::NativeNvenc);
        assert!(!specs[0].config.yuv444);
        assert_eq!(specs[1].config.encoder, EncoderSelection::SoftwareH264);
        assert_eq!(specs[1].config.codec, "h264");
        assert!(!specs[1].config.yuv444);
        assert_eq!(specs[1].config.fps, 30);
    }

    #[test]
    fn full_color_secondary_receives_the_only_nvenc_slot() {
        let mut plan = two_head_plan_sized(1920, 1080);
        plan.monitors[1].quality_intent = MonitorQualityIntentMsg::FullColorRequired;
        let mut template = template();
        template.codec = "h265".to_string();
        template.yuv444 = true;
        let specs = candidate_zero_specs(&plan, &template, Some(1));

        assert_eq!(specs[0].config.encoder, EncoderSelection::SoftwareH264);
        assert_eq!(specs[1].config.encoder, EncoderSelection::NativeNvenc);
        assert!(specs[1].config.yuv444);

        // #627 step 5b, the shared `region_chroma` rule: a full-colour
        // display in a 4:2:0 session is refused (0.23.2 served it 4:4:4 by
        // intent). A session served as 4:2:0 relaxes full-colour marks
        // before planning (`plan_under_served_contract`).
        template.yuv444 = false;
        template.display = Some(":99".to_owned());
        assert!(matches!(
            crate::media::encoder_admission::plan_encoder_sets(&plan, &template, Some(1), true),
            Err(crate::media::encoder_admission::LinuxEncoderAdmissionError::FullColorRequiresYuv444 {
                monitor_id: 2
            })
        ));
    }

    /// Mirrors Windows' `resolve_pipeline_specs_degrades_mf_depth_and_identity_matrix`.
    /// An overflow monitor pinned to OpenH264 must lose the roster's 10-bit
    /// and identity colour with the codec: OpenH264 is 8-bit 4:2:0 BT.709
    /// only, and nothing downstream re-validates the video config against the
    /// backend contract before the pipeline starts.
    #[test]
    fn software_overflow_monitors_degrade_colour_with_the_codec() {
        let plan = two_head_plan_sized(1920, 1080);
        let mut template = template();
        template.codec = "h265".to_string();
        template.bit_depth = arcen_media::BitDepth::Ten;
        template.color_matrix = arcen_media::ColorMatrix::Identity;
        let specs = candidate_zero_specs(&plan, &template, Some(1));

        assert_eq!(specs[0].config.encoder, EncoderSelection::NativeNvenc);
        assert_eq!(
            specs[0].config.bit_depth,
            arcen_media::BitDepth::Ten,
            "the NVENC monitor keeps the roster contract"
        );

        assert_eq!(specs[1].config.encoder, EncoderSelection::SoftwareH264);
        assert_eq!(
            specs[1].config.bit_depth,
            arcen_media::BitDepth::Eight,
            "OpenH264 cannot encode 10-bit; planning one is a late, misleading failure"
        );
        assert_eq!(
            specs[1].config.color_matrix,
            arcen_media::ColorMatrix::Bt709,
            "identity needs 4:4:4, which this monitor just lost"
        );
    }

    #[test]
    fn resource_policy_rejects_overflow_without_software_fallback() {
        let plan = two_head_plan_sized(1920, 1080);
        assert!(matches!(
            validate_monitor_resource_policy(
                &plan,
                EncoderSelection::NativeNvenc,
                Some(1),
                false,
                None
            ),
            Err(MultiCapencConfigError::SoftwareFallbackDisabled {
                requested: 2,
                limit: 1
            })
        ));
    }

    #[test]
    fn verify_uniform_exact_pipeline_geometry_accepts_an_exact_uniform_match() {
        let plan = two_head_plan_sized(1920, 1080);
        let sources = vec![
            frame_source(
                1,
                "DFP-0",
                resolved_plan(EncoderBackend::NativeNvenc, 1920, 1080),
            ),
            frame_source(
                2,
                "DFP-1",
                resolved_plan(EncoderBackend::NativeNvenc, 1920, 1080),
            ),
        ];
        assert_eq!(
            verify_uniform_exact_pipeline_geometry(&plan, &sources),
            Ok(())
        );
    }

    #[test]
    fn verify_uniform_exact_pipeline_geometry_rejects_a_geometry_mismatch() {
        let plan = two_head_plan_sized(1920, 1080);
        let sources = vec![
            frame_source(
                1,
                "DFP-0",
                resolved_plan(EncoderBackend::NativeNvenc, 1920, 1080),
            ),
            // Monitor 2 resolved a narrower geometry than the Xorg commit —
            // a real hardware quirk this check exists to catch.
            frame_source(
                2,
                "DFP-1",
                resolved_plan(EncoderBackend::NativeNvenc, 1280, 720),
            ),
        ];
        assert_eq!(
            verify_uniform_exact_pipeline_geometry(&plan, &sources).unwrap_err(),
            MultiCapencGeometryError::GeometryMismatch {
                session_monitor_id: sid(2),
                committed_width: 1920,
                committed_height: 1080,
                resolved_width: 1280,
                resolved_height: 720,
            }
        );
    }

    #[test]
    fn verify_uniform_exact_pipeline_geometry_accepts_an_exact_mixed_backend() {
        let plan = two_head_plan_sized(1920, 1080);
        let sources = vec![
            frame_source(
                1,
                "DFP-0",
                resolved_plan(EncoderBackend::NativeNvenc, 1920, 1080),
            ),
            frame_source(
                2,
                "DFP-1",
                resolved_plan(EncoderBackend::OpenH264, 1920, 1080),
            ),
        ];
        assert_eq!(
            verify_uniform_exact_pipeline_geometry(&plan, &sources),
            Ok(())
        );
    }

    #[test]
    fn verify_uniform_exact_pipeline_geometry_skips_a_monitor_with_no_started_source() {
        // A monitor whose pipeline never started (already reported through
        // `MultiCapencSupervisor::start`'s own rollback path) has no
        // matching source here; this check only ever asserts something
        // about a pipeline that actually exists.
        let plan = two_head_plan_sized(1920, 1080);
        let sources = vec![frame_source(
            1,
            "DFP-0",
            resolved_plan(EncoderBackend::NativeNvenc, 1920, 1080),
        )];
        assert_eq!(
            verify_uniform_exact_pipeline_geometry(&plan, &sources),
            Ok(())
        );
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct FakeHandle(u32);

    #[tokio::test]
    async fn every_pipeline_starts_when_every_spawn_succeeds() {
        let specs = vec![spec(1, 0), spec(2, 1), spec(3, 2), spec(4, 3)];
        let result = start_all_or_rollback(
            specs,
            |spec| async move { Ok::<_, &str>(FakeHandle(spec.output_index)) },
            |_handle: FakeHandle| async move { Ok::<(), &str>(()) },
        )
        .await
        .expect("every pipeline starts");
        assert_eq!(result.len(), 4);
        assert_eq!(
            result.iter().map(|handle| handle.0).collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
    }

    #[tokio::test]
    async fn shared_atomic_start_rolls_back_every_previously_started_sibling_in_reverse_order() {
        let specs = vec![spec(1, 0), spec(2, 1), spec(3, 2), spec(4, 3)];
        let shutdown_log = Arc::new(Mutex::new(Vec::new()));
        let shutdown_log_for_closure = Arc::clone(&shutdown_log);
        let result = start_all_or_rollback(
            specs,
            |spec| async move {
                if spec.output_index == 2 {
                    Err::<FakeHandle, _>("simulated failure")
                } else {
                    Ok(FakeHandle(spec.output_index))
                }
            },
            move |handle: FakeHandle| {
                let log = Arc::clone(&shutdown_log_for_closure);
                async move {
                    log.lock().expect("lock").push(handle.0);
                    Ok::<(), &str>(())
                }
            },
        )
        .await;

        let failure = result.expect_err("pipeline 2 must fail");
        assert_eq!(failure.index(), 2);
        assert_eq!(failure.started(), 2);
        assert_eq!(failure.start_error(), &"simulated failure");
        // Pipelines 0 and 1 already started before pipeline 2 failed; they
        // must be shut down in reverse start order. Pipeline 3 (after the
        // failure) must never have been attempted or shut down.
        assert_eq!(*shutdown_log.lock().expect("lock"), vec![1, 0]);
    }

    #[tokio::test]
    async fn every_failure_index_stops_spawning_and_rolls_back_in_reverse_order() {
        for failure_index in 0..4_u32 {
            let attempts = Arc::new(Mutex::new(Vec::new()));
            let attempts_for_spawn = Arc::clone(&attempts);
            let shutdowns = Arc::new(Mutex::new(Vec::new()));
            let shutdowns_for_closure = Arc::clone(&shutdowns);
            let result = start_all_or_rollback(
                vec![spec(1, 0), spec(2, 1), spec(3, 2), spec(4, 3)],
                move |spec| {
                    let attempts = Arc::clone(&attempts_for_spawn);
                    async move {
                        attempts.lock().expect("lock").push(spec.output_index);
                        if spec.output_index == failure_index {
                            Err::<FakeHandle, _>("simulated failure")
                        } else {
                            Ok(FakeHandle(spec.output_index))
                        }
                    }
                },
                move |handle: FakeHandle| {
                    let shutdowns = Arc::clone(&shutdowns_for_closure);
                    async move {
                        shutdowns.lock().expect("lock").push(handle.0);
                        Ok::<(), &str>(())
                    }
                },
            )
            .await;

            let failure = result.expect_err("selected pipeline must fail");
            assert_eq!(failure.index(), failure_index as usize);
            assert_eq!(failure.started(), failure_index as usize);
            assert_eq!(failure.start_error(), &"simulated failure");
            assert_eq!(
                *attempts.lock().expect("lock"),
                (0..=failure_index).collect::<Vec<_>>()
            );
            assert_eq!(
                *shutdowns.lock().expect("lock"),
                (0..failure_index).rev().collect::<Vec<_>>()
            );
        }
    }

    #[tokio::test]
    async fn shared_atomic_start_preserves_primary_and_every_rollback_error() {
        let specs = vec![spec(1, 0), spec(2, 1), spec(3, 2), spec(4, 3)];
        let shutdown_log = Arc::new(Mutex::new(Vec::new()));
        let shutdown_log_for_closure = Arc::clone(&shutdown_log);
        let result = start_all_or_rollback(
            specs,
            |spec| async move {
                if spec.output_index == 3 {
                    Err::<FakeHandle, _>("primary failure")
                } else {
                    Ok(FakeHandle(spec.output_index))
                }
            },
            move |handle: FakeHandle| {
                let log = Arc::clone(&shutdown_log_for_closure);
                async move {
                    log.lock().expect("lock").push(handle.0);
                    if handle.0 == 2 || handle.0 == 1 {
                        Err(format!("rollback {0} failed", handle.0))
                    } else {
                        Ok(())
                    }
                }
            },
        )
        .await;
        let failure = result.expect_err("pipeline 3 must fail");
        assert_eq!(failure.index(), 3);
        assert_eq!(failure.started(), 3);
        assert_eq!(failure.start_error(), &"primary failure");
        assert_eq!(
            failure
                .rollback_failures()
                .iter()
                .map(|failure| (failure.index, failure.source.as_str()))
                .collect::<Vec<_>>(),
            vec![(2, "rollback 2 failed"), (1, "rollback 1 failed")]
        );
        assert_eq!(
            *shutdown_log.lock().expect("lock"),
            vec![2, 1, 0],
            "rollback continues after stop failures"
        );
    }

    #[tokio::test]
    async fn a_stuck_rollback_stop_does_not_hold_the_group_past_its_bound() {
        let stuck = tokio::spawn(std::future::pending::<bool>());
        let stopped = tokio::spawn(async { true });
        let started = std::time::Instant::now();
        assert!(!stops_within(vec![stuck, stopped], std::time::Duration::from_millis(50)).await);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));

        let first = tokio::spawn(async { true });
        let second = tokio::spawn(async { true });
        assert!(stops_within(vec![first, second], std::time::Duration::from_secs(5)).await);
    }

    /// A restart's reap of the ended child that never completes abandons the
    /// restart, terminal, at its bound; it does not hold the restart (and
    /// with it the attachment's other monitors' ends) for as long as the
    /// child is not reaped.
    #[tokio::test(start_paused = true)]
    async fn a_restart_whose_reap_never_completes_is_abandoned_at_its_bound() {
        let never = tokio::spawn(std::future::pending::<bool>());
        let started = tokio::time::Instant::now();
        let reaped = tokio::time::timeout(capenc::FENCED_REAP_BOUND * 12, reap_ended(vec![never]))
            .await
            .expect("a reap that never completes must not hold the restart");
        assert!(matches!(
            reaped,
            Err(MonitorReplaceError::Start(
                CapencStartError::StartAbandoned(_)
            ))
        ));
        let elapsed = started.elapsed();
        assert!(elapsed >= capenc::FENCED_REAP_BOUND);
        assert!(elapsed < capenc::FENCED_REAP_BOUND * 2);
    }

    /// A3-03: a replacement refused for its contract, its stop held, is
    /// abandoned at the retirement bound (terminal: every monitor closes),
    /// not waited for; it keeps the attachment's retirement fence, and with
    /// it the session slot, until it is seen to exit.
    #[tokio::test]
    async fn a_refused_replacement_whose_stop_is_held_is_abandoned_at_its_bound() {
        let (directory, binary) = capenc::test_support::ready_stub("a3-03-contract", "local");
        let release = capenc::test_support::hold_stops(&directory);
        let (retirement, mut retiring) = capenc::ChildFence::new();
        let mut spec = spec(1, 0);
        spec.config.binary = binary;
        let served = ResolvedMediaPlan {
            cursor_mode: CursorMode::Host,
            cursor_in_video: true,
            ..resolved_plan(EncoderBackend::NativeNvenc, 1920, 1080)
        };
        let restart = MonitorRestart {
            ended: None,
            spec,
            served,
            retirement,
        };
        let (idr, _rx) = capenc::test_support::fake_idr();
        let refusing = std::time::Instant::now();
        let refused =
            tokio::time::timeout(capenc::FENCED_REAP_BOUND * 4, restart.start(None, &idr))
                .await
                .expect("a refused replacement's held stop must not hold the restart");
        assert!(matches!(
            refused,
            Err(MonitorReplaceError::Start(
                CapencStartError::StartAbandoned(_)
            ))
        ));
        assert!(refusing.elapsed() >= capenc::FENCED_REAP_BOUND);
        let slot = Arc::new(tokio::sync::Semaphore::new(1));
        let permit = Arc::clone(&slot).try_acquire_owned().expect("the slot");
        let ending = tokio::spawn(async move {
            let exited = retiring
                .wait_for(|state| *state == arcen_media::video::RetiredCapture::Exited)
                .await
                .is_ok();
            drop(permit);
            exited
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(
            Arc::clone(&slot).try_acquire_owned().is_err(),
            "a second reservation is refused while the refused replacement's stop is pending"
        );
        release.send_replace(true);
        assert!(
            ending.await.expect("the end"),
            "the replacement was seen to exit"
        );
        assert!(
            Arc::clone(&slot).try_acquire_owned().is_ok(),
            "a second reservation is taken once it was reaped"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn start_now_attempts_a_real_spawn_since_the_carrier_gate_is_open() {
        // MULTI_MONITOR_CARRIER_READY is `true` now that Carrier A is fully
        // wired, so `start` no longer fails fast with
        // `CarrierNotYetEnabled` — it genuinely attempts to spawn every
        // configured pipeline. `spec` points at a nonexistent binary, so the
        // real, independently-tested shared atomic-failure
        // path is what surfaces the error here instead.
        let specs = vec![spec(1, 0)];
        let result = MultiCapencSupervisor::start(specs, capenc::ChildFence::new().0).await;
        assert!(matches!(
            result
                .err()
                .expect("nonexistent capenc binary must fail to spawn"),
            MultiCapencStartError::PipelineStartFailed {
                source: CapencStartError::Spawn(_),
                ..
            }
        ));
    }

    fn epoch(pipeline: arcen_media::video::PipelineId) -> arcen_media::video::AdmittedEpoch {
        let contract = arcen_media::video::pipeline_contract(pipeline);
        arcen_media::video::AdmittedEpoch {
            pipeline,
            video: contract.colour,
            fps: contract.max_fps,
            priority: contract.priority,
            intent: contract.intent,
            keyframe: contract.keyframe,
            cursor_mode: arcen_protocol::messages::CursorMode::Host,
        }
    }

    #[test]
    fn a_monitor_set_is_labelled_with_what_every_monitor_serves() {
        use arcen_media::video::PipelineId;
        assert_eq!(set_admitted_epoch(&[]), None);
        let auto = epoch(PipelineId::Auto);
        let speed = epoch(PipelineId::Speed);
        assert_eq!(set_admitted_epoch(&[auto, auto]), Some(auto));
        assert_eq!(set_admitted_epoch(&[speed, speed]), Some(speed));
        // One monitor below the others: the set serves Auto.
        assert_eq!(set_admitted_epoch(&[speed, auto, speed]), Some(auto));
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;

    use arcen_media::video::EncoderBackend;

    use super::{MultiCapencSupervisor, ResolvedMediaPlan};

    /// A set of one monitor whose pipeline has ended (nothing of it runs),
    /// restarted from a spec that launches `binary`, and the plan it was
    /// served with.
    pub(crate) fn supervisor_with_ended_monitor(
        session_monitor_id: u16,
        binary: PathBuf,
    ) -> (MultiCapencSupervisor, ResolvedMediaPlan) {
        supervisor_with_ended_monitor_under(
            session_monitor_id,
            binary,
            &crate::media::capenc::ChildFence::new().0,
        )
    }

    /// [`supervisor_with_ended_monitor`] under the attachment's
    /// `retirement` fence.
    pub(crate) fn supervisor_with_ended_monitor_under(
        session_monitor_id: u16,
        binary: PathBuf,
        retirement: &crate::media::capenc::ChildFence,
    ) -> (MultiCapencSupervisor, ResolvedMediaPlan) {
        let mut spec = super::tests::spec(session_monitor_id, 1);
        spec.config.binary = binary;
        let served = super::tests::resolved_plan(EncoderBackend::NativeNvenc, 1920, 1080);
        let supervisor = MultiCapencSupervisor {
            pipelines: Vec::new(),
            served: vec![(spec.session_monitor_id, served)],
            specs: vec![spec],
            retirement: retirement.clone(),
        };
        (supervisor, served)
    }

    /// A monitor's spec, as the tests' own, that launches `binary`: its
    /// request is the one [`crate::media::capenc::test_support::ready_stub`]
    /// says READY to.
    pub(crate) fn spec_launching(
        session_monitor_id: u16,
        output_index: u32,
        binary: PathBuf,
    ) -> super::MonitorPipelineSpec {
        let mut spec = super::tests::spec(session_monitor_id, output_index);
        spec.config.binary = binary;
        spec
    }

    /// A set of one running monitor per session, for a test of the set's
    /// stop, under the attachment's `retirement` fence.
    pub(crate) fn supervisor_around(
        sessions: Vec<super::CapencSession>,
        retirement: &crate::media::capenc::ChildFence,
    ) -> MultiCapencSupervisor {
        let pipelines = sessions
            .into_iter()
            .zip(1u16..)
            .map(|(session, id)| super::MonitorPipeline {
                session_monitor_id: super::SessionMonitorId::new(id).expect("nonzero monitor id"),
                head: format!("HEAD-{id}"),
                output_index: u32::from(id),
                handle: super::CapencPipelineHandle {
                    session,
                    plan: super::tests::resolved_plan(EncoderBackend::NativeNvenc, 1920, 1080),
                },
            })
            .collect();
        MultiCapencSupervisor {
            pipelines,
            specs: Vec::new(),
            served: Vec::new(),
            retirement: retirement.clone(),
        }
    }
}
