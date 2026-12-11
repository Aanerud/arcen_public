// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Pure Windows integration for aggregate encoder-set admission.
//!
//! Every candidate retains the topology planner's stable
//! `(adapter_luid, target_id)` binding. Adapter descriptions are used only to
//! enforce the operator allowlist; they are never used as output identity.

use std::collections::BTreeMap;

use arcen_media::video::EncoderBackend;
use arcen_media::{
    candidate_zero_codec, plan_candidate_layouts, preflight_candidate_zero, BoundEncoderPlan,
    CandidateCompat, CandidateLayout, CandidatePlanError, CandidatePolicy, CandidateRegion,
    CandidateVideo, ChromaSubsampling as MediaChromaSubsampling, CodecChoice, DefaultWorkloadError,
    EncoderAdmissionError, EncoderAdmissionThresholds, EncoderBindingId, EncoderMeasurementAdapter,
    EncoderProbeFailure, EncoderProbeRequest, EncoderProbeTrace, EncoderSetCandidate,
    EncoderSetDecision, HardwareEncoder, MediaContractError, MediaStreamEpoch,
    RegionActivityProfiles, RegionEncoderBinding, RegionMediaRoster, VideoCodec as MediaVideoCodec,
    WorkloadRegion,
};
use arcen_protocol::messages::MonitorQualityIntentMsg;
use arcen_protocol::{ChromaSubsampling, VideoCodec};

use crate::multi_monitor_capenc::{
    build_pipeline_specs, MonitorPipelineSpec, MonitorPipelineTemplate, MultiCapencConfigError,
};
use arcen_media::video::EncoderRequest;
use arcen_outputs::windows_topology::WindowsTopologyPlan;

#[derive(Debug)]
pub enum WindowsEncoderAdmissionError {
    Pipeline(MultiCapencConfigError),
    Media(MediaContractError),
    Region(arcen_media::RegionContractError),
    Admission(EncoderAdmissionError),
    NoAllowedAdapters,
    UnapprovedAdapter {
        monitor_id: u16,
        adapter_name: String,
    },
    ConcreteEncoderRequired,
    FullColorRequiresYuv444 {
        monitor_id: u16,
    },
    FullColorExceedsHardwareCeiling {
        required: usize,
        ceiling: usize,
    },
    FullColorRequiresHardwareEncoder {
        monitor_id: u16,
    },
    SoftwareFallbackDisabled {
        requested: usize,
        ceiling: usize,
    },
    SoftwareGeometryUnsupported {
        monitor_id: u16,
        width: u32,
        height: u32,
    },
    MissingPipelineSpec {
        monitor_id: u16,
    },
    PipelineGeometryMismatch {
        monitor_id: u16,
    },
    NonConcreteEncoder {
        monitor_id: u16,
    },
    /// A display kept on NVENC is larger than the set's codec can encode:
    /// the format cannot fit, refused before anything is measured.
    CodecExceedsEncoder {
        codec: MediaVideoCodec,
        width: u32,
        height: u32,
        max_width: u32,
        max_height: u32,
    },
}

impl std::fmt::Display for WindowsEncoderAdmissionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pipeline(error) => write!(formatter, "Windows pipeline planning failed: {error}"),
            Self::Media(error) => write!(formatter, "Windows media contract failed: {error}"),
            Self::Region(error) => write!(formatter, "Windows region contract failed: {error}"),
            Self::Admission(error) => write!(formatter, "aggregate encoder admission failed: {error}"),
            Self::NoAllowedAdapters => {
                formatter.write_str("multi-monitor encoder admission has no allowed adapters")
            }
            Self::UnapprovedAdapter {
                monitor_id,
                adapter_name,
            } => write!(
                formatter,
                "monitor {monitor_id} is bound to unapproved adapter {adapter_name:?}"
            ),
            Self::ConcreteEncoderRequired => formatter.write_str(
                "Windows multi-monitor encoder admission requires a concrete NVENC or OpenH264 primary plan",
            ),
            Self::FullColorRequiresYuv444 { monitor_id } => write!(
                formatter,
                "monitor {monitor_id} requires full color but the host plan is not YUV444"
            ),
            Self::FullColorExceedsHardwareCeiling { required, ceiling } => write!(
                formatter,
                "{required} full-color monitors exceed the operator hardware ceiling {ceiling}"
            ),
            Self::FullColorRequiresHardwareEncoder { monitor_id } => write!(
                formatter,
                "monitor {monitor_id} requires full color, but this Pier encodes with OpenH264 (H.264 4:2:0) and cannot serve a full-colour display"
            ),
            Self::SoftwareFallbackDisabled { requested, ceiling } => write!(
                formatter,
                "{requested} monitors exceed the operator hardware ceiling {ceiling} and software fallback is disabled"
            ),
            Self::SoftwareGeometryUnsupported {
                monitor_id,
                width,
                height,
            } => write!(
                formatter,
                "monitor {monitor_id} exact geometry {width}x{height} is unsupported by OpenH264"
            ),
            Self::MissingPipelineSpec { monitor_id } => {
                write!(formatter, "monitor {monitor_id} has no matching pipeline spec")
            }
            Self::PipelineGeometryMismatch { monitor_id } => write!(
                formatter,
                "monitor {monitor_id} pipeline geometry differs from the topology plan"
            ),
            Self::NonConcreteEncoder { monitor_id } => write!(
                formatter,
                "monitor {monitor_id} retained a missing or automatic encoder selection"
            ),
            Self::CodecExceedsEncoder {
                codec,
                width,
                height,
                max_width,
                max_height,
            } => write!(
                formatter,
                "the requested {} cannot encode a {width}x{height} monitor on NVENC (at most {max_width}x{max_height})",
                codec.token()
            ),
        }
    }
}

impl std::error::Error for WindowsEncoderAdmissionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Pipeline(error) => Some(error),
            Self::Media(error) => Some(error),
            Self::Region(error) => Some(error),
            Self::Admission(error) => Some(error),
            _ => None,
        }
    }
}

impl From<MultiCapencConfigError> for WindowsEncoderAdmissionError {
    fn from(error: MultiCapencConfigError) -> Self {
        Self::Pipeline(error)
    }
}

impl From<MediaContractError> for WindowsEncoderAdmissionError {
    fn from(error: MediaContractError) -> Self {
        Self::Media(error)
    }
}

impl From<arcen_media::RegionContractError> for WindowsEncoderAdmissionError {
    fn from(error: arcen_media::RegionContractError) -> Self {
        Self::Region(error)
    }
}

impl From<EncoderAdmissionError> for WindowsEncoderAdmissionError {
    fn from(error: EncoderAdmissionError) -> Self {
        Self::Admission(error)
    }
}

impl From<DefaultWorkloadError> for WindowsEncoderAdmissionError {
    fn from(error: DefaultWorkloadError) -> Self {
        match error {
            DefaultWorkloadError::Region(error) => Self::Region(error),
            DefaultWorkloadError::MissingRegion(monitor_id) => Self::MissingPipelineSpec {
                monitor_id: monitor_id.get(),
            },
            DefaultWorkloadError::Admission(error) => Self::Admission(error),
        }
    }
}

impl From<CandidatePlanError> for WindowsEncoderAdmissionError {
    fn from(error: CandidatePlanError) -> Self {
        match error {
            CandidatePlanError::FullColorExceedsHardwareCeiling { required, ceiling } => {
                Self::FullColorExceedsHardwareCeiling { required, ceiling }
            }
            CandidatePlanError::FullColorWithoutHardwareEncoder { session_monitor_id } => {
                Self::FullColorRequiresHardwareEncoder {
                    monitor_id: session_monitor_id.get(),
                }
            }
            CandidatePlanError::SoftwareFallbackDisabled { requested, ceiling } => {
                Self::SoftwareFallbackDisabled { requested, ceiling }
            }
            CandidatePlanError::FullColorRequiresYuv444 { session_monitor_id } => {
                Self::FullColorRequiresYuv444 {
                    monitor_id: session_monitor_id.get(),
                }
            }
            CandidatePlanError::SoftwareGeometryUnsupported {
                session_monitor_id,
                width,
                height,
            } => Self::SoftwareGeometryUnsupported {
                monitor_id: session_monitor_id.get(),
                width,
                height,
            },
            CandidatePlanError::CodecExceedsEncoder {
                codec,
                width,
                height,
                max_width,
                max_height,
            } => Self::CodecExceedsEncoder {
                codec,
                width,
                height,
                max_width,
                max_height,
            },
            CandidatePlanError::Media(error) => Self::Media(error),
        }
    }
}

/// What launches one Windows candidate: its stable-output specs and the exact
/// template they were planned from.
#[derive(Clone, Debug)]
struct PlannedPipelines {
    specs: Vec<MonitorPipelineSpec>,
    template: MonitorPipelineTemplate,
}

/// Ordered Windows candidate sets plus their exact stable output bindings,
/// on the shared [`BoundEncoderPlan`].
#[derive(Clone, Debug)]
pub struct WindowsEncoderAdmissionPlan {
    plan: BoundEncoderPlan<PlannedPipelines>,
}

impl WindowsEncoderAdmissionPlan {
    #[allow(dead_code)]
    #[must_use]
    pub fn candidate_count(&self) -> usize {
        self.plan.candidate_count()
    }

    #[must_use]
    pub fn primary_specs(&self) -> &[MonitorPipelineSpec] {
        &self.plan.primary().specs
    }

    #[must_use]
    pub const fn activity_profiles(&self) -> &RegionActivityProfiles {
        self.plan.activity_profiles()
    }

    #[allow(dead_code)]
    #[must_use]
    pub fn selected_specs(&self, decision: &EncoderSetDecision) -> Option<&[MonitorPipelineSpec]> {
        self.plan
            .selected(decision)
            .map(|pipelines| pipelines.specs.as_slice())
    }

    /// The negotiated media roster of the encoder set this decision accepted.
    ///
    /// This is the authority for every admitted region's published bitrate:
    /// `multi_monitor_gate::build_applied_capability` reads
    /// `RegionMediaPlan::bitrate_budget` off it verbatim rather than
    /// recomputing a nominal budget from the applied geometry, so the wire can
    /// only ever carry a budget this admission actually accepted.
    #[must_use]
    pub fn selected_media_roster(
        &self,
        decision: &EncoderSetDecision,
    ) -> Option<&RegionMediaRoster> {
        self.plan.selected_media_roster(decision)
    }

    #[must_use]
    pub fn selected_template(
        &self,
        decision: &EncoderSetDecision,
    ) -> Option<&MonitorPipelineTemplate> {
        self.plan
            .selected(decision)
            .map(|pipelines| &pipelines.template)
    }

    #[allow(dead_code)]
    /// Runs the shared concurrent measurement framework over these exact
    /// stable output/backend bindings.
    ///
    /// # Errors
    ///
    /// Returns shared validation errors before an adapter is invoked.
    pub fn admit<A: EncoderMeasurementAdapter>(
        &self,
        profiles: &RegionActivityProfiles,
        thresholds: EncoderAdmissionThresholds,
        adapter: &A,
    ) -> Result<EncoderSetDecision, WindowsEncoderAdmissionError> {
        Ok(self.plan.admit(profiles, thresholds, adapter)?)
    }

    /// Executes production bounded child probes against a freshly resolved
    /// stable-output inventory.
    ///
    /// # Errors
    ///
    /// Returns shared validation failures. Per-child failures remain candidate
    /// outcomes so measured reassignment can continue.
    pub fn admit_runtime(
        &self,
        thresholds: EncoderAdmissionThresholds,
        inventory: &arcen_outputs::windows_topology::PhysicalOutputInventory,
    ) -> Result<EncoderSetDecision, WindowsEncoderAdmissionError> {
        let adapter = WindowsChildProbeAdapter {
            plan: self,
            inventory,
        };
        self.admit(self.plan.activity_profiles(), thresholds, &adapter)
    }

    #[cfg(test)]
    fn sets(&self) -> &[arcen_media::BoundEncoderSet<PlannedPipelines>] {
        self.plan.sets()
    }
}

struct WindowsChildProbeAdapter<'a> {
    plan: &'a WindowsEncoderAdmissionPlan,
    inventory: &'a arcen_outputs::windows_topology::PhysicalOutputInventory,
}

impl EncoderMeasurementAdapter for WindowsChildProbeAdapter<'_> {
    fn measure(
        &self,
        request: &EncoderProbeRequest,
    ) -> Result<EncoderProbeTrace, EncoderProbeFailure> {
        let payload = self.plan.plan.probe_payload(request)?;
        let spec = payload
            .specs
            .iter()
            .find(|spec| spec.session_monitor_id == request.plan.session_monitor_id)
            .ok_or_else(|| {
                EncoderProbeFailure::invalid("Windows probe pipeline spec is missing")
            })?;
        let mut resolved = crate::multi_monitor_capenc::resolve_pipeline_specs(
            std::slice::from_ref(spec),
            self.inventory,
            &payload.template,
        )
        .map_err(|error| EncoderProbeFailure::context_open(error.to_string()))?;
        let pipeline = resolved
            .pop()
            .ok_or_else(|| EncoderProbeFailure::invalid("Windows probe resolution is empty"))?;
        let mut command = crate::capenc::admission_probe_command(&pipeline.config)
            .map_err(EncoderProbeFailure::context_open)?;
        arcen_capenc::admission_probe::run_admission_probe_child(&mut command, request)
    }
}

/// Builds measured-admission candidates from the exact Windows topology and
/// capture planner.
///
/// Which regions go to which encoder, in which order, is the shared
/// [`plan_candidate_layouts`]: candidate zero honours the operator hardware
/// ceiling, and later candidates progressively move only non-full-color
/// regions to exact OpenH264/YUV420 plans. This Pier states its regions
/// (rotation-aware footprint, even-padded stream, per-display rate and
/// quality intent) and binds each layout to its stable `(LUID, target)`
/// outputs and the exact per-candidate template. The operator adapter
/// allowlist is rechecked against every stable topology binding before any
/// candidate is returned.
///
/// A host whose resolved session encoder is the OpenH264 software path
/// (`capenc::EncoderRequest::SoftwareH264` — every host without direct NVENC)
/// has no hardware encode sessions at all, so it plans exactly one
/// all-software candidate. That is the same exact OpenH264/YUV420 region plan
/// this function already produces for hardware-exhausted regions, and it is
/// still subject to measured runtime admission, so a software host is never
/// admitted on paper alone. Full-color (4:4:4) regions remain refused there:
/// the software fallback encodes nothing but H.264 4:2:0.
///
/// # Errors
///
/// Returns an allowlist, quality, fallback geometry, pipeline, or shared media
/// contract error.
pub fn plan_encoder_sets(
    topology: &WindowsTopologyPlan,
    template: &MonitorPipelineTemplate,
    quality_intents: &BTreeMap<String, MonitorQualityIntentMsg>,
    allowed_adapters: &[String],
    hardware_context_ceiling: Option<u8>,
    allow_software_fallback: bool,
) -> Result<WindowsEncoderAdmissionPlan, WindowsEncoderAdmissionError> {
    if !allowed_adapters.is_empty() {
        for monitor in &topology.monitors {
            if !allowed_adapters
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&monitor.adapter_name))
            {
                return Err(WindowsEncoderAdmissionError::UnapprovedAdapter {
                    monitor_id: monitor.session_monitor_id.get(),
                    adapter_name: monitor.adapter_name.clone(),
                });
            }
        }
    }
    let hardware = match template.encoder {
        Some(EncoderRequest::NativeNvenc) => HardwareEncoder::Present {
            backend: EncoderBackend::NativeNvenc,
            ceiling: hardware_context_ceiling,
        },
        Some(EncoderRequest::SoftwareH264) => HardwareEncoder::None,
        // AV1 is never parsed here, and Media Foundation hardware (Alpha) is
        // single-display only: `prepare_multi_monitor_media` maps it to
        // OpenH264 before planning.
        Some(
            EncoderRequest::Auto
            | EncoderRequest::MediaFoundationHardware
            | EncoderRequest::SoftwareAv1,
        )
        | None => {
            return Err(WindowsEncoderAdmissionError::ConcreteEncoderRequired);
        }
    };
    let regions = topology
        .monitors
        .iter()
        .map(|monitor| CandidateRegion {
            session_monitor_id: monitor.session_monitor_id,
            primary: monitor.primary,
            quality_intent: quality_intent(monitor, quality_intents),
            footprint: (monitor.width, monitor.height),
            // The pipeline encodes the stream, which pads an odd desktop to
            // even (#499).
            stream: monitor.stream_size(),
            fps: template.fps_for(monitor.session_monitor_id),
        })
        .collect::<Vec<_>>();
    let policy = CandidatePolicy {
        hardware,
        allow_software_fallback,
        video: CandidateVideo {
            codec: media_codec(template.codec),
            chroma: media_chroma(template.chroma),
            bit_depth: template.bit_depth,
        },
        codec_choice: if template.encoder == Some(EncoderRequest::NativeNvenc)
            && template.video_selection
                == arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance
        {
            CodecChoice::AdaptiveRoster {
                client: template.client_video,
            }
        } else {
            CodecChoice::Exact
        },
        range: template.color_range,
        matrix: template.color_matrix,
        primaries: template.color_primaries,
        transfer: template.transfer,
        epoch: MediaStreamEpoch::new(topology.generation.get())?,
        compat: CandidateCompat::SHARED,
    };

    let layouts = plan_candidate_layouts(&regions, &policy)?;
    let mut sets = Vec::with_capacity(layouts.len());
    for layout in &layouts {
        let mut codec_template = template.clone();
        codec_template.codec = crate::capenc::protocol_codec(layout.video.codec);
        codec_template.chroma = protocol_chroma(layout.video.chroma);
        codec_template.bit_depth = layout.video.bit_depth;
        let mut specs = build_pipeline_specs(topology)?;
        for (spec, assignment) in specs.iter_mut().zip(&layout.regions) {
            let encoder = match assignment.plan.backend {
                EncoderBackend::NativeNvenc => EncoderRequest::NativeNvenc,
                EncoderBackend::OpenH264 => EncoderRequest::SoftwareH264,
                _ => {
                    return Err(WindowsEncoderAdmissionError::NonConcreteEncoder {
                        monitor_id: assignment.plan.session_monitor_id.get(),
                    });
                }
            };
            spec.set_media_policy(
                encoder,
                crate::capenc::protocol_codec(assignment.plan.video.codec),
                protocol_chroma(assignment.plan.video.chroma),
            );
            spec.chroma_reason = assignment
                .chroma_refusal
                .map(arcen_media::DisplayChromaRefusal::token);
        }
        let candidate = candidate_from_layout(topology, layout, &specs)?;
        sets.push((
            candidate,
            PlannedPipelines {
                specs,
                template: codec_template,
            },
        ));
    }
    let regions = topology.monitors.iter().map(|monitor| WorkloadRegion {
        session_monitor_id: monitor.session_monitor_id,
        primary: monitor.primary,
        full_color: quality_intent(monitor, quality_intents).is_full_color(),
    });
    let plan = BoundEncoderPlan::with_default_workload(sets, topology.generation.get(), regions)?;
    Ok(WindowsEncoderAdmissionPlan { plan })
}

/// The session's multi-monitor encoder, as [`plan_encoder_sets`] will be
/// given it, for [`preflight_created_displays`].
#[derive(Clone, Copy, Debug)]
pub struct PreflightEncoder {
    /// The resolved multi-monitor encoder: `NativeNvenc` or `SoftwareH264`.
    pub encoder: EncoderRequest,
    /// The session's codec, kept exactly unless `video_selection` lets an
    /// adaptive roster choose.
    pub codec: VideoCodec,
    pub video_selection: arcen_protocol::messages::VideoSelectionIntent,
    pub client_video: Option<arcen_protocol::messages::ClientVideoCapabilitiesMsg>,
    pub hardware_context_ceiling: Option<u8>,
    pub allow_software_fallback: bool,
}

/// What planning would refuse for candidate zero on the displays a provider
/// is about to create for the Deck (NVIDIA headless, IddCx), checked before
/// it creates any, as the Linux Pier checks its committed layout before any
/// Xorg starts: the shared [`preflight_candidate_zero`] on the requested
/// sizes, in the order and with the session monitor ids the topology plan
/// gives them, and the NVENC codec [`plan_encoder_sets`] asks of them first.
/// A display the session's exact codec cannot encode is refused with the
/// same codec-and-size reason planning gives, and no display is changed.
///
/// # Errors
///
/// The refusal [`plan_encoder_sets`] would return for candidate zero.
pub fn preflight_created_displays(
    requested: &[arcen_protocol::messages::RequestedMonitorDescriptorMsg],
    session: &PreflightEncoder,
) -> Result<(), WindowsEncoderAdmissionError> {
    let regions = requested
        .iter()
        .enumerate()
        .map(|(index, monitor)| {
            let raw_id =
                u16::try_from(index + 1).map_err(|_| MediaContractError::CoordinateOverflow)?;
            let (width, height) = (monitor.width_px, monitor.height_px);
            Ok(CandidateRegion {
                session_monitor_id: arcen_media::SessionMonitorId::new(raw_id)?,
                primary: monitor.is_primary,
                quality_intent: monitor.quality_intent,
                footprint: (width, height),
                stream: arcen_media::StreamPadding::to_even(width, height).padded(width, height),
                fps: 1,
            })
        })
        .collect::<Result<Vec<_>, MediaContractError>>()?;
    let hardware = match session.encoder {
        EncoderRequest::NativeNvenc => HardwareEncoder::Present {
            backend: EncoderBackend::NativeNvenc,
            ceiling: session.hardware_context_ceiling,
        },
        EncoderRequest::SoftwareH264 => HardwareEncoder::None,
        EncoderRequest::Auto
        | EncoderRequest::MediaFoundationHardware
        | EncoderRequest::SoftwareAv1 => {
            return Err(WindowsEncoderAdmissionError::ConcreteEncoderRequired);
        }
    };
    let hardware_codec = matches!(hardware, HardwareEncoder::Present { .. }).then(|| {
        let choice = if session.video_selection
            == arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance
        {
            CodecChoice::AdaptiveRoster {
                client: session.client_video,
            }
        } else {
            CodecChoice::Exact
        };
        candidate_zero_codec(
            &regions,
            EncoderBackend::NativeNvenc,
            media_codec(session.codec),
            choice,
        )
    });
    preflight_candidate_zero(
        &regions,
        hardware,
        session.allow_software_fallback,
        &CandidateCompat::SHARED,
        hardware_codec,
    )
    .map_err(|error| CandidatePlanError::from(error).into())
}

trait QualityIntentExt {
    fn is_full_color(self) -> bool;
}

impl QualityIntentExt for MonitorQualityIntentMsg {
    fn is_full_color(self) -> bool {
        self == Self::FullColorRequired
    }
}

fn quality_intent(
    monitor: &arcen_outputs::windows_topology::WindowsMonitorPlan,
    quality_intents: &BTreeMap<String, MonitorQualityIntentMsg>,
) -> MonitorQualityIntentMsg {
    quality_intents
        .get(&monitor.client_display_id)
        .copied()
        .unwrap_or_default()
}

/// Binds one shared candidate layout to this topology's stable outputs.
fn candidate_from_layout(
    topology: &WindowsTopologyPlan,
    layout: &CandidateLayout,
    specs: &[MonitorPipelineSpec],
) -> Result<EncoderSetCandidate, WindowsEncoderAdmissionError> {
    let mut plans = Vec::with_capacity(topology.monitors.len());
    let mut bindings = Vec::with_capacity(topology.monitors.len());
    for (monitor, assignment) in topology.monitors.iter().zip(&layout.regions) {
        let spec = specs
            .iter()
            .find(|spec| spec.session_monitor_id == monitor.session_monitor_id)
            .ok_or(WindowsEncoderAdmissionError::MissingPipelineSpec {
                monitor_id: monitor.session_monitor_id.get(),
            })?;
        // The pipeline encodes the stream, which pads an odd desktop to even
        // (#499); comparing it with the desktop refused every display a line
        // short (#605).
        if (spec.width, spec.height) != monitor.stream_size()
            || (spec.width, spec.height) != (assignment.plan.width, assignment.plan.height)
        {
            return Err(WindowsEncoderAdmissionError::PipelineGeometryMismatch {
                monitor_id: monitor.session_monitor_id.get(),
            });
        }
        plans.push(assignment.plan);
        bindings.push(RegionEncoderBinding {
            session_monitor_id: monitor.session_monitor_id,
            binding_id: EncoderBindingId::new(format!(
                "windows-dxgi:luid={:08x}:{:08x}:target={}:backend={}",
                monitor.adapter_luid.high_part,
                monitor.adapter_luid.low_part,
                monitor.target_id,
                assignment.plan.backend.ready_token()
            ))?,
        });
    }
    let roster = RegionMediaRoster::new(plans)?;
    Ok(EncoderSetCandidate::new(roster, bindings)?)
}

const fn media_codec(codec: VideoCodec) -> MediaVideoCodec {
    match codec {
        VideoCodec::Jpeg => MediaVideoCodec::Jpeg,
        VideoCodec::H264 => MediaVideoCodec::H264,
        VideoCodec::H265 => MediaVideoCodec::H265,
        VideoCodec::Vp9 => MediaVideoCodec::Vp9,
        VideoCodec::Av1 => MediaVideoCodec::Av1,
    }
}

const fn protocol_chroma(chroma: MediaChromaSubsampling) -> ChromaSubsampling {
    match chroma {
        MediaChromaSubsampling::Yuv420 => ChromaSubsampling::Yuv420,
        MediaChromaSubsampling::Yuv422 => ChromaSubsampling::Yuv422,
        MediaChromaSubsampling::Yuv444 => ChromaSubsampling::Yuv444,
    }
}

const fn media_chroma(chroma: ChromaSubsampling) -> MediaChromaSubsampling {
    match chroma {
        ChromaSubsampling::Yuv420 => MediaChromaSubsampling::Yuv420,
        ChromaSubsampling::Yuv422 => MediaChromaSubsampling::Yuv422,
        ChromaSubsampling::Yuv444 => MediaChromaSubsampling::Yuv444,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use arcen_media::{
        ActivityClass, BitDepth, ColorMatrix, ColorRange, DirtyRatio, EncoderProbeSample,
        LogicalPoint, LogicalRect, LogicalSize, RegionAdmissionPriority, Rotation, Scale120,
        SessionMonitorId, TopologyGeneration,
    };
    use arcen_protocol::messages::CursorMode;
    use arcen_telemetry::CorrelationId;

    use super::*;
    use crate::nvapi::AdapterLuid;
    use arcen_media::EncoderSetAttemptOutcome;
    use arcen_outputs::windows_topology::WindowsMonitorPlan;

    fn sid(value: u16) -> SessionMonitorId {
        SessionMonitorId::new(value).expect("monitor id")
    }

    fn monitor(id: u16, target_id: u32, primary: bool, adapter_name: &str) -> WindowsMonitorPlan {
        WindowsMonitorPlan {
            session_monitor_id: sid(id),
            client_display_id: format!("display-{id}"),
            adapter_luid: AdapterLuid {
                low_part: 0x1020_3040,
                high_part: 0x5060_7080,
            },
            target_id,
            monitor_path: None,
            adapter_output_index: target_id,
            adapter_name: adapter_name.to_owned(),
            global_index: target_id,
            device_name: format!(r"\\.\DISPLAY{}", target_id + 1),
            x: 0,
            y: 0,
            width: 1_792,
            height: 1_072,
            mode_width: 1_792,
            mode_height: 1_072,
            logical_rect: LogicalRect::new(
                LogicalPoint::from_pixels(0, 0).expect("origin"),
                LogicalSize::from_pixels(1_792, 1_072).expect("size"),
            )
            .expect("rect"),
            scale: Scale120::new(120).expect("scale"),
            ui_scale: arcen_outputs::WindowsUiScale::from_percent(
                100,
                arcen_outputs::ScaleBasis::Unknown,
            ),
            refresh_hz: 60,
            rotation: Rotation::Degrees0,
            primary,
            custom_timing: false,
            color: None,
        }
    }

    fn topology(adapter_name: &str) -> WindowsTopologyPlan {
        WindowsTopologyPlan {
            generation: TopologyGeneration::new(9).expect("generation"),
            desktop_x: 0,
            desktop_y: 0,
            desktop_width: 3_584,
            desktop_height: 1_072,
            monitors: vec![
                monitor(1, 3, true, adapter_name),
                monitor(2, 7, false, adapter_name),
            ],
            requires_custom_timing: false,
        }
    }

    fn template() -> MonitorPipelineTemplate {
        MonitorPipelineTemplate {
            codec: VideoCodec::H265,
            chroma: ChromaSubsampling::Yuv444,
            bit_depth: BitDepth::Eight,
            color_range: ColorRange::Limited,
            color_matrix: ColorMatrix::Bt709,
            transfer: arcen_media::TransferCharacteristics::Bt709,
            color_primaries: arcen_media::ColorPrimaries::Bt709,
            intent: arcen_media::EncodeIntent::default(),
            motion_priority: arcen_media::video::MotionPriority::Detail,
            qp_map: arcen_media::video::QpMapPolicy::default(),
            debug_diagnostics: false,
            qp_map_config: None,
            requested_pipeline: None,
            codec_pinned: false,
            variant_pinned: false,
            encoder_max_bitrate_bps: None,
            fps: 60,
            monitor_fps: Vec::new(),
            encoder: Some(EncoderRequest::NativeNvenc),
            video_selection: arcen_protocol::messages::VideoSelectionIntent::Exact,
            client_video: None,
            cursor_mode: CursorMode::Local,
            session_log_id: CorrelationId::from_uuid_v4_bytes([0; 16]),
        }
    }

    fn intents() -> BTreeMap<String, MonitorQualityIntentMsg> {
        BTreeMap::from([
            (
                "display-1".to_owned(),
                MonitorQualityIntentMsg::BandwidthOptimized,
            ),
            (
                "display-2".to_owned(),
                MonitorQualityIntentMsg::FullColorRequired,
            ),
        ])
    }

    struct StallPrimaryAdapter;

    impl EncoderMeasurementAdapter for StallPrimaryAdapter {
        fn measure(
            &self,
            request: &EncoderProbeRequest,
        ) -> Result<EncoderProbeTrace, EncoderProbeFailure> {
            let encode_latency = if request.candidate_index == 0 {
                Duration::from_millis(865)
            } else {
                Duration::from_millis(5)
            };
            Ok(EncoderProbeTrace {
                elapsed: request.measurement_window,
                samples: request
                    .sample_frames
                    .iter()
                    .map(|frame| EncoderProbeSample {
                        sequence: frame.sequence,
                        kind: frame.kind,
                        queue_age: Duration::from_millis(1),
                        encode_latency,
                        delivered: true,
                    })
                    .collect(),
            })
        }
    }

    fn thresholds() -> EncoderAdmissionThresholds {
        EncoderAdmissionThresholds {
            measurement_window: Duration::from_secs(1),
            max_probe_duration: Duration::from_secs(10),
            warmup_frames: 2,
            max_sample_frames_per_region: 120,
            max_p95_encode_latency: Duration::from_millis(20),
            max_p95_queue_age: Duration::from_millis(10),
            min_delivered_fps_basis_points: 9_000,
            min_fairness_basis_points: 9_500,
        }
    }

    #[test]
    fn a_420_display_in_a_grading_session_is_refused_and_planned_444() {
        let mut grading = template();
        grading.bit_depth = BitDepth::Ten;
        let plan = plan_encoder_sets(
            &topology("Approved GPU"),
            &grading,
            &intents(),
            &["approved gpu".to_owned()],
            None,
            false,
        )
        .expect("plan");
        let specs = &plan.sets()[0].payload.specs;
        assert!(specs
            .iter()
            .all(|spec| spec.chroma == Some(ChromaSubsampling::Yuv444)));
        assert_eq!(
            specs[0].chroma_reason,
            Some(arcen_media::DisplayChromaRefusal::OutsideFullColorContract.token())
        );
        assert_eq!(specs[1].chroma_reason, None);

        let eight_bit = plan_encoder_sets(
            &topology("Approved GPU"),
            &template(),
            &intents(),
            &["approved gpu".to_owned()],
            None,
            false,
        )
        .expect("plan");
        assert_eq!(
            eight_bit.sets()[0].payload.specs[0].chroma,
            Some(ChromaSubsampling::Yuv420)
        );
        assert_eq!(eight_bit.sets()[0].payload.specs[0].chroma_reason, None);
    }

    // #605: a display whose own mode is a line short (a dummy plug's
    // 1920x1079, #499) is captured and encoded as its even-padded stream.
    // Admission compared that stream with the odd desktop and refused every
    // such session with "pipeline geometry differs from the topology plan".
    #[test]
    fn a_display_a_line_short_is_admitted_at_its_padded_stream() {
        let mut topology = topology("Approved GPU");
        for monitor in &mut topology.monitors {
            monitor.width = 1_920;
            monitor.height = 1_080;
            monitor.mode_width = 1_920;
            monitor.mode_height = 1_080;
        }
        topology.monitors[1].x = 1_920;
        topology.monitors[1].height = 1_079;
        topology.monitors[1].mode_height = 1_079;
        topology.desktop_width = 3_840;
        topology.desktop_height = 1_080;
        let standard = BTreeMap::new();
        for (fallback, encoder) in [
            (false, EncoderRequest::NativeNvenc),
            (true, EncoderRequest::SoftwareH264),
        ] {
            let plan = plan_encoder_sets(
                &topology,
                &template(),
                &standard,
                &["approved gpu".to_owned()],
                fallback.then_some(1),
                fallback,
            )
            .expect("a line-short display is admitted");
            let set = plan.sets().last().expect("a candidate");
            let spec = set
                .payload
                .specs
                .iter()
                .find(|spec| spec.session_monitor_id == sid(2))
                .expect("spec");
            assert_eq!((spec.width, spec.height), (1_920, 1_080));
            if fallback {
                assert!(set
                    .payload
                    .specs
                    .iter()
                    .any(|spec| spec.encoder == Some(encoder)));
            }
        }
    }

    #[test]
    fn full_color_secondary_keeps_nvenc_in_every_reassignment() {
        let plan = plan_encoder_sets(
            &topology("Approved GPU"),
            &template(),
            &intents(),
            &["approved gpu".to_owned()],
            None,
            true,
        )
        .expect("plan");
        assert_eq!(plan.candidate_count(), 2);
        assert_eq!(
            plan.sets()[1].payload.specs[0].encoder,
            Some(EncoderRequest::SoftwareH264)
        );
        assert_eq!(
            plan.sets()[1].payload.specs[1].encoder,
            Some(EncoderRequest::NativeNvenc)
        );
        assert_eq!(
            plan.sets()[1].payload.specs[1].chroma,
            Some(ChromaSubsampling::Yuv444)
        );
    }

    #[test]
    fn unapproved_gpu_is_rejected_before_candidate_creation() {
        let error = plan_encoder_sets(
            &topology("Compute Reserved GPU"),
            &template(),
            &intents(),
            &["Approved GPU".to_owned()],
            None,
            true,
        )
        .expect_err("unapproved adapter must fail closed");
        assert!(matches!(
            error,
            WindowsEncoderAdmissionError::UnapprovedAdapter { .. }
        ));
    }

    #[test]
    fn binding_uses_stable_luid_and_target_not_enumeration_index() {
        let topology = topology("Approved GPU");
        let plan = plan_encoder_sets(
            &topology,
            &template(),
            &intents(),
            &["Approved GPU".to_owned()],
            Some(1),
            true,
        )
        .expect("plan");
        let binding = plan.sets()[0]
            .candidate
            .binding(sid(2))
            .expect("binding")
            .as_str();
        assert!(binding.contains("luid=50607080:10203040"));
        assert!(binding.contains("target=7"));
        assert!(!binding.contains("global"));
        assert!(!binding.contains("Approved GPU"));
    }

    #[test]
    fn generated_profiles_distinguish_primary_full_color_and_idle_siblings() {
        let mut topology = topology("Approved GPU");
        topology.desktop_width = 5_376;
        topology.monitors.push(monitor(3, 9, false, "Approved GPU"));
        let plan = plan_encoder_sets(
            &topology,
            &template(),
            &intents(),
            &["Approved GPU".to_owned()],
            None,
            true,
        )
        .expect("plan");

        let primary = plan.activity_profiles().profile(sid(1)).expect("primary");
        assert_eq!(primary.activity_class, ActivityClass::FullMotion);
        assert_eq!(primary.dirty_ratio, DirtyRatio::FULL);
        assert_eq!(primary.priority, RegionAdmissionPriority::Standard);

        let full_color = plan
            .activity_profiles()
            .profile(sid(2))
            .expect("full color");
        assert_eq!(full_color.activity_class, ActivityClass::FullMotion);
        assert_eq!(full_color.dirty_ratio, DirtyRatio::FULL);
        assert_eq!(
            full_color.priority,
            RegionAdmissionPriority::FullColorRequired
        );

        let idle = plan.activity_profiles().profile(sid(3)).expect("idle");
        assert_eq!(idle.activity_class, ActivityClass::Idle);
        assert_eq!(idle.dirty_ratio, DirtyRatio::ZERO);
        assert_eq!(idle.target_fps, 1);
    }

    #[test]
    fn measured_stall_selects_reassigned_specs_before_startup() {
        let plan = plan_encoder_sets(
            &topology("Approved GPU"),
            &template(),
            &intents(),
            &["Approved GPU".to_owned()],
            None,
            true,
        )
        .expect("plan");
        let decision = plan
            .admit(plan.activity_profiles(), thresholds(), &StallPrimaryAdapter)
            .expect("decision");
        assert!(matches!(
            decision,
            EncoderSetDecision::Reassign {
                selected_candidate_index: 1,
                ..
            }
        ));
        let selected = plan.selected_specs(&decision).expect("reassigned specs");
        assert_eq!(selected[0].encoder, Some(EncoderRequest::SoftwareH264));
        assert_eq!(selected[1].encoder, Some(EncoderRequest::NativeNvenc));
        assert!(matches!(
            decision.attempts()[0].outcome,
            EncoderSetAttemptOutcome::ThresholdFailed { .. }
        ));
    }
    fn software_template() -> MonitorPipelineTemplate {
        MonitorPipelineTemplate {
            codec: VideoCodec::H264,
            chroma: ChromaSubsampling::Yuv420,
            bit_depth: BitDepth::Eight,
            color_range: ColorRange::Limited,
            color_matrix: ColorMatrix::Bt709,
            transfer: arcen_media::TransferCharacteristics::Bt709,
            color_primaries: arcen_media::ColorPrimaries::Bt709,
            intent: arcen_media::EncodeIntent::default(),
            motion_priority: arcen_media::video::MotionPriority::Detail,
            qp_map: arcen_media::video::QpMapPolicy::default(),
            debug_diagnostics: false,
            qp_map_config: None,
            requested_pipeline: None,
            codec_pinned: false,
            variant_pinned: false,
            encoder_max_bitrate_bps: None,
            fps: 60,
            monitor_fps: Vec::new(),
            encoder: Some(EncoderRequest::SoftwareH264),
            video_selection: arcen_protocol::messages::VideoSelectionIntent::Exact,
            client_video: None,
            cursor_mode: CursorMode::Local,
            session_log_id: CorrelationId::from_uuid_v4_bytes([0; 16]),
        }
    }

    fn standard_intents() -> BTreeMap<String, MonitorQualityIntentMsg> {
        BTreeMap::from([
            (
                "display-1".to_owned(),
                MonitorQualityIntentMsg::BandwidthOptimized,
            ),
            (
                "display-2".to_owned(),
                MonitorQualityIntentMsg::BandwidthOptimized,
            ),
        ])
    }

    #[test]
    fn software_overflow_keeps_large_displays_on_nvenc() {
        let mut primary = monitor(1, 3, true, "Approved GPU");
        primary.width = 1_512;
        primary.height = 950;
        primary.mode_width = 1_512;
        primary.mode_height = 950;
        // Both beyond OpenH264's own 3840x2160 in either orientation.
        let mut landscape = monitor(2, 7, false, "Approved GPU");
        landscape.width = 5_120;
        landscape.height = 2_880;
        landscape.mode_width = 5_120;
        landscape.mode_height = 2_880;
        let mut portrait = monitor(3, 8, false, "Approved GPU");
        portrait.width = 2_880;
        portrait.height = 5_120;
        portrait.mode_width = 5_120;
        portrait.mode_height = 2_880;
        portrait.rotation = Rotation::Degrees270;
        let topology = WindowsTopologyPlan {
            generation: TopologyGeneration::new(10).expect("generation"),
            desktop_x: -5_120,
            desktop_y: -1_870,
            desktop_width: 6_632,
            desktop_height: 2_820,
            monitors: vec![primary, landscape, portrait],
            requires_custom_timing: true,
        };
        let intents = BTreeMap::from([
            (
                "display-1".to_owned(),
                MonitorQualityIntentMsg::BandwidthOptimized,
            ),
            (
                "display-2".to_owned(),
                MonitorQualityIntentMsg::BandwidthOptimized,
            ),
            (
                "display-3".to_owned(),
                MonitorQualityIntentMsg::BandwidthOptimized,
            ),
        ]);

        let plan = plan_encoder_sets(
            &topology,
            &template(),
            &intents,
            &["approved gpu".to_owned()],
            Some(2),
            true,
        )
        .expect("two NVENC plus one software candidate");

        assert_eq!(plan.candidate_count(), 1);
        assert_eq!(
            plan.sets()[0].payload.specs[0].encoder,
            Some(EncoderRequest::SoftwareH264)
        );
        assert_eq!(
            plan.sets()[0].payload.specs[1].encoder,
            Some(EncoderRequest::NativeNvenc)
        );
        assert_eq!(
            plan.sets()[0].payload.specs[2].encoder,
            Some(EncoderRequest::NativeNvenc)
        );
    }

    /// Regression for `regress-comaintenance-multimon`: a host whose resolved
    /// session encoder is the OpenH264 software path and has no hardware
    /// encode sessions, so it plans exactly one all-software candidate rather
    /// than being refused outright for not being NVENC.
    #[test]
    fn software_only_host_plans_one_all_software_candidate() {
        let plan = plan_encoder_sets(
            &topology("Microsoft Basic Render Driver"),
            &software_template(),
            &standard_intents(),
            &["microsoft basic render driver".to_owned()],
            None,
            false,
        )
        .expect("plan");
        assert_eq!(plan.candidate_count(), 1);
        for spec in &plan.sets()[0].payload.specs {
            assert_eq!(spec.encoder, Some(EncoderRequest::SoftwareH264));
            assert_eq!(spec.codec, Some(VideoCodec::H264));
            assert_eq!(spec.chroma, Some(ChromaSubsampling::Yuv420));
        }
        let roster = plan.sets()[0].candidate.roster();
        for id in [sid(1), sid(2)] {
            assert_eq!(
                roster.plan(id).expect("region plan").backend,
                EncoderBackend::OpenH264
            );
        }
    }

    /// The software ceiling is honest in both directions: a 4:4:4 client
    /// intent is refused rather than silently downgraded, because the
    /// software fallback encodes nothing but H.264 4:2:0.
    #[test]
    fn software_only_host_refuses_a_full_color_intent() {
        let error = plan_encoder_sets(
            &topology("Microsoft Basic Render Driver"),
            &software_template(),
            &intents(),
            &["Microsoft Basic Render Driver".to_owned()],
            None,
            true,
        )
        .expect_err("full color must fail closed on a software host");
        assert!(
            matches!(
                error,
                WindowsEncoderAdmissionError::FullColorRequiresHardwareEncoder { .. }
            ),
            "unexpected error: {error}"
        );
        assert!(
            !error.to_string().contains("ceiling"),
            "a host without hardware encode has no ceiling to name: {error}"
        );
    }

    /// `allow_software_fallback` is permission to give up hardware sessions
    /// this host has. A host with no hardware encoder never had any, so the
    /// operator policy does not apply to it.
    #[test]
    fn software_only_host_does_not_consult_the_hardware_fallback_policy() {
        for allow_software_fallback in [false, true] {
            let plan = plan_encoder_sets(
                &topology("Microsoft Basic Render Driver"),
                &software_template(),
                &standard_intents(),
                &["Microsoft Basic Render Driver".to_owned()],
                Some(2),
                allow_software_fallback,
            )
            .expect("plan");
            assert_eq!(plan.candidate_count(), 1);
            assert_eq!(
                plan.sets()[0].payload.specs[0].encoder,
                Some(EncoderRequest::SoftwareH264)
            );
        }
    }

    #[test]
    fn software_only_host_still_fails_closed_on_an_unapproved_adapter() {
        let error = plan_encoder_sets(
            &topology("Compute Reserved GPU"),
            &software_template(),
            &standard_intents(),
            &["Microsoft Basic Render Driver".to_owned()],
            None,
            false,
        )
        .expect_err("unapproved adapter must fail closed");
        assert!(matches!(
            error,
            WindowsEncoderAdmissionError::UnapprovedAdapter { .. }
        ));
    }

    #[test]
    fn an_unresolved_encoder_template_is_still_rejected() {
        for encoder in [None, Some(EncoderRequest::Auto)] {
            let mut template = software_template();
            template.encoder = encoder;
            let error = plan_encoder_sets(
                &topology("Microsoft Basic Render Driver"),
                &template,
                &standard_intents(),
                &["Microsoft Basic Render Driver".to_owned()],
                None,
                false,
            )
            .expect_err("an unresolved encoder must fail closed");
            assert!(
                matches!(error, WindowsEncoderAdmissionError::ConcreteEncoderRequired),
                "unexpected error: {error}"
            );
        }
    }

    /// The NVENC path keeps today's exact candidate ladder: the software
    /// admission above is additive only.
    #[test]
    fn nvenc_host_candidate_ladder_is_unchanged() {
        let plan = plan_encoder_sets(
            &topology("Approved GPU"),
            &template(),
            &standard_intents(),
            &["Approved GPU".to_owned()],
            None,
            true,
        )
        .expect("plan");
        assert_eq!(plan.candidate_count(), 3);
        assert_eq!(
            plan.sets()[0].payload.specs[0].encoder,
            Some(EncoderRequest::NativeNvenc)
        );
        assert_eq!(
            plan.sets()[2].payload.specs[0].encoder,
            Some(EncoderRequest::SoftwareH264)
        );
    }

    #[test]
    fn mf_monitor_candidates_use_eight_bit_while_preserving_supported_range() {
        let mut template = template();
        template.bit_depth = BitDepth::Ten;
        template.color_range = ColorRange::Full;
        let plan = plan_encoder_sets(
            &topology("Approved GPU"),
            &template,
            &standard_intents(),
            &["Approved GPU".to_owned()],
            None,
            true,
        )
        .expect("plan");
        let software_set = plan
            .sets()
            .iter()
            .find(|set| {
                set.payload
                    .specs
                    .iter()
                    .any(|spec| spec.encoder == Some(EncoderRequest::SoftwareH264))
            })
            .expect("software candidate");
        for region in software_set.candidate.roster().plans() {
            if region.backend == EncoderBackend::OpenH264 {
                assert_eq!(region.video.bit_depth, BitDepth::Eight);
                assert_eq!(region.video.range, ColorRange::Full);
                assert_eq!(region.video.matrix, ColorMatrix::Bt709);
            }
        }
    }

    #[test]
    fn adaptive_nvenc_candidates_are_uniform_and_ordered_for_the_whole_roster() {
        let mut template = template();
        template.codec = VideoCodec::Av1;
        template.chroma = ChromaSubsampling::Yuv420;
        template.video_selection =
            arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance;
        let plan = plan_encoder_sets(
            &topology("Approved GPU"),
            &template,
            &standard_intents(),
            &["Approved GPU".to_owned()],
            None,
            false,
        )
        .expect("adaptive plan");
        assert_eq!(plan.candidate_count(), 3);
        assert_eq!(
            plan.sets()
                .iter()
                .map(|set| set.payload.template.codec)
                .collect::<Vec<_>>(),
            [VideoCodec::Av1, VideoCodec::H265, VideoCodec::H264]
        );
        for set in plan.sets() {
            assert!(set
                .payload
                .specs
                .iter()
                .all(|spec| spec.codec == Some(set.payload.template.codec)));
        }
        assert_eq!(plan.sets()[2].payload.template.bit_depth, BitDepth::Eight);
    }

    #[test]
    fn adaptive_codecs_and_software_reassignment_fit_the_shared_candidate_bound() {
        let mut template = template();
        template.codec = VideoCodec::H265;
        template.chroma = ChromaSubsampling::Yuv420;
        template.video_selection =
            arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance;
        let plan = plan_encoder_sets(
            &topology("Approved GPU"),
            &template,
            &standard_intents(),
            &["Approved GPU".to_owned()],
            None,
            true,
        )
        .expect("adaptive plan with software reassignment");

        assert_eq!(plan.candidate_count(), 6);
        assert!(plan.candidate_count() <= arcen_media::MAX_ENCODER_SET_CANDIDATES);
        plan.admit(plan.activity_profiles(), thresholds(), &StallPrimaryAdapter)
            .expect("the shared admission bound must accept the generated candidate roster");
    }

    /// v0.23.2 characterisation (#627 step 1): what this planner produces
    /// today, pinned as small tables before any of it moves to shared code.
    /// The same scenario names appear in the Linux planner's tests; a row
    /// marked `DIVERGENCE n` is where the two Piers differ today on the same
    /// input, numbered as in #627's "Differences to decide explicitly".
    /// They are pinned as they are, not smoothed over.
    mod characterisation {
        use arcen_media::RegionMediaPlan;

        use super::*;

        /// `id backend codec chroma depth range matrix WxH@fps budget`.
        fn region(plan: &RegionMediaPlan) -> String {
            let video = plan.video;
            format!(
                "{} {} {} {:?} {:?} {:?} {:?} {}x{}@{} {}",
                plan.session_monitor_id.get(),
                plan.backend.ready_token(),
                video.codec.token(),
                video.chroma,
                video.bit_depth,
                video.range,
                video.matrix,
                plan.width,
                plan.height,
                plan.fps,
                plan.bitrate_budget.get(),
            )
        }

        /// Every candidate set in order, one row per region.
        fn sets(plan: &WindowsEncoderAdmissionPlan) -> Vec<Vec<String>> {
            plan.sets()
                .iter()
                .map(|set| set.candidate.roster().plans().iter().map(region).collect())
                .collect()
        }

        /// `id class target_fps priority`.
        fn workload(plan: &WindowsEncoderAdmissionPlan) -> Vec<String> {
            plan.activity_profiles()
                .profiles()
                .iter()
                .map(|profile| {
                    format!(
                        "{} {:?} {} {:?}",
                        profile.session_monitor_id.get(),
                        profile.activity_class,
                        profile.target_fps,
                        profile.priority
                    )
                })
                .collect()
        }

        /// The native launch payload: `id luid target encoder codec chroma
        /// reason WxH`.
        fn payload(specs: &[MonitorPipelineSpec]) -> Vec<String> {
            specs
                .iter()
                .map(|spec| {
                    format!(
                        "{} luid={:08x}:{:08x} target={} {:?} {:?} {:?} reason={:?} {}x{}",
                        spec.session_monitor_id.get(),
                        spec.adapter_luid.high_part,
                        spec.adapter_luid.low_part,
                        spec.target_id,
                        spec.encoder.expect("encoder"),
                        spec.codec.expect("codec"),
                        spec.chroma.expect("chroma"),
                        spec.chroma_reason,
                        spec.width,
                        spec.height,
                    )
                })
                .collect()
        }

        struct PassAdapter;

        impl EncoderMeasurementAdapter for PassAdapter {
            fn measure(
                &self,
                request: &EncoderProbeRequest,
            ) -> Result<EncoderProbeTrace, EncoderProbeFailure> {
                Ok(EncoderProbeTrace {
                    elapsed: request.measurement_window,
                    samples: request
                        .sample_frames
                        .iter()
                        .map(|frame| EncoderProbeSample {
                            sequence: frame.sequence,
                            kind: frame.kind,
                            queue_age: Duration::from_millis(1),
                            encode_latency: Duration::from_millis(5),
                            delivered: true,
                        })
                        .collect(),
                })
            }
        }

        /// `kind selected=n passed=[..]` after measuring with `adapter`.
        fn decide<A: EncoderMeasurementAdapter>(
            plan: &WindowsEncoderAdmissionPlan,
            adapter: &A,
        ) -> (String, EncoderSetDecision) {
            let decision = plan
                .admit(plan.activity_profiles(), thresholds(), adapter)
                .expect("decision");
            let kind = match decision {
                EncoderSetDecision::Accept { .. } => "accept",
                EncoderSetDecision::Reassign { .. } => "reassign",
                EncoderSetDecision::StepDown { .. } => "step_down",
                EncoderSetDecision::Reject { .. } => "reject",
            };
            let passed = decision
                .attempts()
                .iter()
                .map(|attempt| attempt.outcome.passed())
                .collect::<Vec<_>>();
            (
                format!(
                    "{kind} selected={:?} passed={passed:?}",
                    decision.selected_candidate_index()
                ),
                decision,
            )
        }

        fn standard(
            id: u16,
            target_id: u32,
            primary: bool,
            width: u32,
            height: u32,
        ) -> WindowsMonitorPlan {
            let mut monitor = monitor(id, target_id, primary, "Approved GPU");
            monitor.width = width;
            monitor.height = height;
            monitor.mode_width = width;
            monitor.mode_height = height;
            monitor
        }

        fn layout(monitors: Vec<WindowsMonitorPlan>) -> WindowsTopologyPlan {
            WindowsTopologyPlan {
                generation: TopologyGeneration::new(7).expect("generation"),
                desktop_x: 0,
                desktop_y: 0,
                desktop_width: monitors.iter().map(|monitor| monitor.width).sum(),
                desktop_height: monitors
                    .iter()
                    .map(|monitor| monitor.height)
                    .max()
                    .unwrap_or(0),
                monitors,
                requires_custom_timing: false,
            }
        }

        fn two_standard() -> WindowsTopologyPlan {
            layout(vec![
                standard(1, 3, true, 1_920, 1_080),
                standard(2, 7, false, 1_920, 1_080),
            ])
        }

        /// Exact NVENC HEVC 4:4:4, limited BT.709, at `depth`.
        fn exact_hevc_444(depth: BitDepth) -> MonitorPipelineTemplate {
            let mut template = template();
            template.bit_depth = depth;
            template
        }

        fn plan(
            topology: &WindowsTopologyPlan,
            template: &MonitorPipelineTemplate,
            intents: &BTreeMap<String, MonitorQualityIntentMsg>,
            ceiling: Option<u8>,
            fallback: bool,
        ) -> Result<WindowsEncoderAdmissionPlan, WindowsEncoderAdmissionError> {
            plan_encoder_sets(
                topology,
                template,
                intents,
                &["approved gpu".to_owned()],
                ceiling,
                fallback,
            )
        }

        fn rows(rows: &[&[&str]]) -> Vec<Vec<String>> {
            rows.iter()
                .map(|set| set.iter().map(|row| (*row).to_owned()).collect())
                .collect()
        }

        #[test]
        fn mixed_intents_exact_hevc_444_eight_bit() {
            let plan = plan(
                &two_standard(),
                &exact_hevc_444(BitDepth::Eight),
                &intents(),
                None,
                true,
            )
            .expect("plan");
            assert_eq!(
                sets(&plan),
                rows(&[
                    &[
                        "1 native-nvenc h265 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                        "2 native-nvenc h265 Yuv444 Eight Limited Bt709 1920x1080@60 6220",
                    ],
                    // DIVERGENCE 6: Windows keeps OpenH264's 60 FPS on a
                    // reassigned software region; Linux caps it at 30.
                    &[
                        "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                        "2 native-nvenc h265 Yuv444 Eight Limited Bt709 1920x1080@60 6220",
                    ],
                ])
            );
            // DIVERGENCE 6, as workload: 60 here, 30 on Linux.
            assert_eq!(
                workload(&plan),
                [
                    "1 FullMotion 60 Standard",
                    "2 FullMotion 60 FullColorRequired"
                ]
            );

            let (trace, decision) = decide(&plan, &PassAdapter);
            assert_eq!(trace, "accept selected=Some(0) passed=[true]");
            assert_eq!(
                payload(plan.selected_specs(&decision).expect("specs")),
                [
                    "1 luid=50607080:10203040 target=3 NativeNvenc H265 Yuv420 reason=None 1920x1080",
                    "2 luid=50607080:10203040 target=7 NativeNvenc H265 Yuv444 reason=None 1920x1080",
                ]
            );
            let (trace, decision) = decide(&plan, &StallPrimaryAdapter);
            assert_eq!(trace, "reassign selected=Some(1) passed=[false, true]");
            assert_eq!(
                payload(plan.selected_specs(&decision).expect("specs")),
                [
                    "1 luid=50607080:10203040 target=3 SoftwareH264 H264 Yuv420 reason=None 1920x1080",
                    "2 luid=50607080:10203040 target=7 NativeNvenc H265 Yuv444 reason=None 1920x1080",
                ]
            );
            assert_eq!(
                plan.selected_media_roster(&decision)
                    .expect("roster")
                    .plans()
                    .iter()
                    .map(region)
                    .collect::<Vec<_>>(),
                sets(&plan)[1]
            );
            assert_eq!(
                plan.selected_template(&decision).expect("template").codec,
                VideoCodec::H265
            );
        }

        #[test]
        fn grading_bandwidth_display_on_hardware() {
            let plan = plan(
                &two_standard(),
                &exact_hevc_444(BitDepth::Ten),
                &intents(),
                None,
                true,
            )
            .expect("plan");
            assert_eq!(
                sets(&plan),
                rows(&[
                    // DIVERGENCE 5, resolved in #627 step 5b: a
                    // bandwidth-optimized display's 4:2:0 inside a ten-bit
                    // 4:4:4 contract is refused and served 4:4:4 with a
                    // reason, now on Linux too.
                    &[
                        "1 native-nvenc h265 Yuv444 Ten Limited Bt709 1920x1080@60 6220",
                        "2 native-nvenc h265 Yuv444 Ten Limited Bt709 1920x1080@60 6220",
                    ],
                    &[
                        "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                        "2 native-nvenc h265 Yuv444 Ten Limited Bt709 1920x1080@60 6220",
                    ],
                ])
            );
            assert_eq!(
                payload(&plan.sets()[0].payload.specs),
                [
                    "1 luid=50607080:10203040 target=3 NativeNvenc H265 Yuv444 reason=Some(\"chroma_420_outside_full_color_contract\") 1920x1080",
                    "2 luid=50607080:10203040 target=7 NativeNvenc H265 Yuv444 reason=None 1920x1080",
                ]
            );
        }

        /// DIVERGENCE 1, resolved in #627 step 5a: one hardware slot, a small
        /// primary and a portrait secondary OpenH264 cannot encode (3840
        /// high). The slot goes to the secondary and one set is planned, now
        /// on Linux too.
        #[test]
        fn small_primary_and_portrait_secondary_on_one_slot() {
            let mut portrait = standard(2, 7, false, 2_160, 3_840);
            portrait.mode_width = 3_840;
            portrait.mode_height = 2_160;
            portrait.rotation = Rotation::Degrees90;
            let topology = layout(vec![standard(1, 3, true, 1_512, 950), portrait]);
            let plan = plan(
                &topology,
                &exact_hevc_444(BitDepth::Eight),
                &BTreeMap::new(),
                Some(1),
                true,
            )
            .expect("plan");
            assert_eq!(
                sets(&plan),
                rows(&[&[
                    "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1512x950@60 4309",
                    "2 native-nvenc h265 Yuv444 Eight Limited Bt709 2160x3840@60 24883",
                ]])
            );
        }

        #[test]
        fn adaptive_hevc_two_standard_displays() {
            let mut adaptive = exact_hevc_444(BitDepth::Eight);
            adaptive.video_selection =
                arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance;
            let plan =
                plan(&two_standard(), &adaptive, &BTreeMap::new(), None, true).expect("plan");
            let nvenc = |id, codec| {
                format!("{id} native-nvenc {codec} Yuv420 Eight Limited Bt709 1920x1080@60 6220")
            };
            // DIVERGENCE 6: software at 60 here, 30 on Linux.
            let software = |id| {
                format!("{id} openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220")
            };
            // Every uniform hardware codec before any software, then one
            // region fewer on hardware per step. The last two sets are the
            // same all-software roster, once per codec template.
            assert_eq!(
                sets(&plan),
                vec![
                    vec![nvenc(1, "h265"), nvenc(2, "h265")],
                    vec![nvenc(1, "h264"), nvenc(2, "h264")],
                    vec![nvenc(1, "h265"), software(2)],
                    vec![nvenc(1, "h264"), software(2)],
                    vec![software(1), software(2)],
                    vec![software(1), software(2)],
                ]
            );
            assert_eq!(
                workload(&plan),
                ["1 FullMotion 60 Standard", "2 Idle 1 Standard"]
            );
        }

        #[test]
        fn software_only_host() {
            let plan = plan(
                &two_standard(),
                &software_template(),
                &BTreeMap::new(),
                None,
                false,
            )
            .expect("plan");
            // The same as Linux on this input.
            assert_eq!(
                sets(&plan),
                rows(&[&[
                    "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                    "2 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                ]])
            );
            assert_eq!(
                payload(&plan.sets()[0].payload.specs),
                [
                    "1 luid=50607080:10203040 target=3 SoftwareH264 H264 Yuv420 reason=None 1920x1080",
                    "2 luid=50607080:10203040 target=7 SoftwareH264 H264 Yuv420 reason=None 1920x1080",
                ]
            );
        }

        /// DIVERGENCE 2, resolved (GAP-077): a software-only host refuses a
        /// full-colour display, on Windows and on Linux, as one that needs
        /// a hardware encoder.
        #[test]
        fn software_only_host_with_a_full_colour_display() {
            let intents = BTreeMap::from([(
                "display-2".to_owned(),
                MonitorQualityIntentMsg::FullColorRequired,
            )]);
            let planned = plan(&two_standard(), &software_template(), &intents, None, false);
            assert!(
                matches!(
                    planned,
                    Err(WindowsEncoderAdmissionError::FullColorRequiresHardwareEncoder { .. })
                ),
                "{planned:?}"
            );
        }

        /// DIVERGENCE 4, resolved in #627 step 5a: an exact H.264 pin on a 5K
        /// display is refused by codec and size before any probe, as on
        /// Linux. 0.23.2 planned it and left the refusal to the encoder,
        /// where it read as a measured capacity failure.
        #[test]
        fn exact_h264_on_a_5k_primary() {
            let topology = layout(vec![
                standard(1, 3, true, 5_120, 2_880),
                standard(2, 7, false, 1_920, 1_080),
            ]);
            let mut h264 = exact_hevc_444(BitDepth::Eight);
            h264.codec = VideoCodec::H264;
            h264.chroma = ChromaSubsampling::Yuv420;
            let planned = plan(&topology, &h264, &BTreeMap::new(), None, false);
            assert!(
                matches!(
                    planned,
                    Err(WindowsEncoderAdmissionError::CodecExceedsEncoder {
                        codec: MediaVideoCodec::H264,
                        width: 5_120,
                        height: 2_880,
                        max_width: 4_096,
                        max_height: 4_096,
                    })
                ),
                "{planned:?}"
            );
            assert_eq!(
                planned.map(|_| ()).unwrap_err().to_string(),
                "the requested h264 cannot encode a 5120x2880 monitor on NVENC (at most 4096x4096)"
            );
        }

        /// A Deck display as the request names it, for
        /// [`preflight_created_displays`].
        fn requested(
            id: &str,
            primary: bool,
            width: u32,
            height: u32,
        ) -> arcen_protocol::messages::RequestedMonitorDescriptorMsg {
            arcen_protocol::messages::RequestedMonitorDescriptorMsg {
                client_display_id: arcen_protocol::messages::ClientDisplayId::new(id.to_owned())
                    .expect("client display id"),
                client_monitor_id: 0,
                x: 0,
                y: 0,
                width_px: width,
                height_px: height,
                logical_width: width,
                logical_height: height,
                scale: 1.0,
                refresh_hz: 60,
                rotation: arcen_protocol::messages::RotationMsg::Degrees0,
                is_primary: primary,
                name: id.to_owned(),
                width_mm: 0.0,
                height_mm: 0.0,
                vendor: 0,
                model: 0,
                serial: 0,
                edid: String::new(),
                color: None,
                safe_area_policy: arcen_protocol::messages::SafeAreaPolicyMsg::StandardFullscreen,
                quality_intent: MonitorQualityIntentMsg::HostDefault,
            }
        }

        /// The #708 Q-ENC-5K2 layout: a small primary beside a 5K display.
        fn small_primary_and_5k() -> [arcen_protocol::messages::RequestedMonitorDescriptorMsg; 2] {
            [
                requested("primary", true, 1_280, 720),
                requested("5k", false, 5_120, 2_880),
            ]
        }

        fn nvenc_session(
            codec: VideoCodec,
            video_selection: arcen_protocol::messages::VideoSelectionIntent,
        ) -> PreflightEncoder {
            PreflightEncoder {
                encoder: EncoderRequest::NativeNvenc,
                codec,
                video_selection,
                client_video: None,
                hardware_context_ceiling: Some(1),
                allow_software_fallback: true,
            }
        }

        /// #744: an exact H.264 session with a 5K display is refused from
        /// the Deck's request alone, before a provider creates the display,
        /// with the reason planning gives once it exists (and the Linux
        /// Pier gives at sign-in).
        #[test]
        fn exact_h264_on_a_5k_display_is_refused_before_it_is_created() {
            let refusal = preflight_created_displays(
                &small_primary_and_5k(),
                &nvenc_session(
                    VideoCodec::H264,
                    arcen_protocol::messages::VideoSelectionIntent::Exact,
                ),
            )
            .unwrap_err();
            assert_eq!(
                refusal.to_string(),
                "the requested h264 cannot encode a 5120x2880 monitor on NVENC (at most 4096x4096)"
            );
            let mut h264 = exact_hevc_444(BitDepth::Eight);
            h264.codec = VideoCodec::H264;
            h264.chroma = ChromaSubsampling::Yuv420;
            let topology = layout(vec![
                standard(1, 3, true, 1_280, 720),
                standard(2, 7, false, 5_120, 2_880),
            ]);
            let planned = plan(&topology, &h264, &BTreeMap::new(), Some(1), true);
            assert_eq!(
                planned.map(|_| ()).unwrap_err().to_string(),
                refusal.to_string()
            );
        }

        /// #744: Auto lets the roster climb to a codec the Deck decodes that
        /// encodes 5K, so the same layout passes, with the 5K display on
        /// the one NVENC session and the primary on OpenH264, as planning
        /// puts them.
        #[test]
        fn auto_on_a_5k_display_passes_before_it_is_created() {
            let client = arcen_protocol::messages::ClientVideoCapabilitiesMsg {
                h264: true,
                h265: true,
                ..Default::default()
            };
            preflight_created_displays(
                &small_primary_and_5k(),
                &PreflightEncoder {
                    client_video: Some(client),
                    ..nvenc_session(
                        VideoCodec::H264,
                        arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance,
                    )
                },
            )
            .expect("an adaptive roster serves 5K on NVENC");
            let mut auto = exact_hevc_444(BitDepth::Eight);
            auto.codec = VideoCodec::H264;
            auto.chroma = ChromaSubsampling::Yuv420;
            auto.video_selection =
                arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance;
            auto.client_video = Some(client);
            let topology = layout(vec![
                standard(1, 3, true, 1_280, 720),
                standard(2, 7, false, 5_120, 2_880),
            ]);
            let planned = plan(&topology, &auto, &BTreeMap::new(), Some(1), true).expect("plan");
            let first = &sets(&planned)[0];
            assert!(first[0].starts_with("1 openh264-sw-h264 h264"), "{first:?}");
            assert!(first[1].starts_with("2 native-nvenc h265"), "{first:?}");
        }

        /// #744: a host without NVENC cannot put 5K on OpenH264, refused
        /// before the display is created, naming the display.
        #[test]
        fn a_software_session_refuses_a_5k_display_before_it_is_created() {
            let refusal = preflight_created_displays(
                &small_primary_and_5k(),
                &PreflightEncoder {
                    encoder: EncoderRequest::SoftwareH264,
                    ..nvenc_session(
                        VideoCodec::H264,
                        arcen_protocol::messages::VideoSelectionIntent::Exact,
                    )
                },
            )
            .unwrap_err();
            assert!(
                matches!(
                    refusal,
                    WindowsEncoderAdmissionError::SoftwareGeometryUnsupported {
                        monitor_id: 2,
                        width: 5_120,
                        height: 2_880,
                    }
                ),
                "{refusal:?}"
            );
        }

        /// DIVERGENCE 3: a display a line short. Windows encodes its
        /// even-padded stream, 1080, on software too; Linux plans the
        /// committed 1079 lines as is.
        #[test]
        fn odd_height_secondary_on_one_slot() {
            let topology = layout(vec![
                standard(1, 3, true, 1_920, 1_080),
                standard(2, 7, false, 1_920, 1_079),
            ]);
            let plan = plan(
                &topology,
                &exact_hevc_444(BitDepth::Eight),
                &BTreeMap::new(),
                Some(1),
                true,
            )
            .expect("plan");
            assert_eq!(
                sets(&plan),
                rows(&[
                    &[
                        "1 native-nvenc h265 Yuv444 Eight Limited Bt709 1920x1080@60 6220",
                        "2 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                    ],
                    &[
                        "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                        "2 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                    ],
                ])
            );
        }
    }
}
