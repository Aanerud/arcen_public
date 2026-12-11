// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Pure Linux integration for aggregate encoder-set admission.
//!
//! Which regions go to which encoder is the shared candidate generator
//! (`arcen_media::plan_candidate_layouts`); each layout is bound to
//! `multi_capenc`'s exact pipeline specs. Every hardware binding therefore
//! remains tied to the committed dedicated Xorg head/output index or virtual
//! output; no measurement adapter is allowed to auto-select a different GPU
//! or backend.

use arcen_media::video::EncoderBackend;
#[cfg(test)]
use arcen_media::BoundEncoderSet;
use arcen_media::{
    plan_candidate_layouts, BoundEncoderPlan, CandidateLayout, CandidatePlanError, CandidatePolicy,
    CandidateVideo, ChromaSubsampling, CodecChoice, DefaultWorkloadError, EncoderAdmissionError,
    EncoderAdmissionThresholds, EncoderBindingId, EncoderMeasurementAdapter, EncoderProbeFailure,
    EncoderProbeRequest, EncoderProbeTrace, EncoderSetCandidate, EncoderSetDecision,
    MediaContractError, MediaStreamEpoch, RegionActivityProfiles, RegionEncoderBinding,
    RegionMediaRoster, SlotPlanError, VideoCodec, WorkloadRegion,
};
use arcen_outputs::RegionReason;
use thiserror::Error;

use crate::display::topology::LinuxTopologyPlan;

use super::capenc::EncoderSelection;
use super::multi_capenc::{
    build_pipeline_specs, candidate_region, roster_hardware, MonitorPipelineSpec,
    MonitorPipelineTemplate, MultiCapencConfigError,
};

#[derive(Debug, Error)]
pub enum LinuxEncoderAdmissionError {
    #[error("Linux encoder candidate planning failed: {0}")]
    Pipeline(#[from] MultiCapencConfigError),
    #[error("Linux encoder candidate media contract failed: {0}")]
    Media(#[from] MediaContractError),
    #[error("Linux encoder activity contract failed: {0}")]
    Region(#[from] arcen_media::RegionContractError),
    #[error("aggregate encoder admission failed: {0}")]
    Admission(#[from] EncoderAdmissionError),
    #[error("monitor {monitor_id} has no matching pipeline spec")]
    MissingPipelineSpec { monitor_id: u16 },
    #[error("monitor {monitor_id} pipeline geometry differs from the topology plan")]
    PipelineGeometryMismatch { monitor_id: u16 },
    #[error("monitor {monitor_id} has no explicit Xorg display binding")]
    MissingDisplayBinding { monitor_id: u16 },
    #[error("monitor {monitor_id} retained a non-concrete encoder request {encoder:?}")]
    NonConcreteEncoder {
        monitor_id: u16,
        encoder: EncoderSelection,
    },
    #[error("monitor {monitor_id} uses unsupported Annex-B codec {codec:?}")]
    UnsupportedCodec { monitor_id: u16, codec: String },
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
    /// A full-colour display in a session that is not 4:4:4 (the shared
    /// `region_chroma` rule). A session served as Auto relaxes full-colour
    /// marks before planning (`plan_under_served_contract`).
    #[error("monitor {monitor_id} requires full colour in a session that is not 4:4:4")]
    FullColorRequiresYuv444 { monitor_id: u16 },
}

impl From<DefaultWorkloadError> for LinuxEncoderAdmissionError {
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

/// What launches one Linux candidate: its capenc specs, and each display's
/// own chroma reason its applied media plan publishes.
#[derive(Clone, Debug)]
struct PlannedPipelines {
    specs: Vec<MonitorPipelineSpec>,
    chroma_reasons: Vec<RegionReason>,
}

impl std::ops::Deref for PlannedPipelines {
    type Target = [MonitorPipelineSpec];

    fn deref(&self) -> &Self::Target {
        &self.specs
    }
}

/// Ordered Linux candidate sets plus the exact capenc specs behind each one,
/// on the shared [`BoundEncoderPlan`].
#[derive(Clone, Debug)]
pub struct LinuxEncoderAdmissionPlan {
    plan: BoundEncoderPlan<PlannedPipelines>,
}

impl LinuxEncoderAdmissionPlan {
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

    #[must_use]
    pub fn selected_specs(&self, decision: &EncoderSetDecision) -> Option<&[MonitorPipelineSpec]> {
        self.plan
            .selected(decision)
            .map(|pipelines| pipelines.specs.as_slice())
    }

    /// Each display's chroma reason in the encoder set this decision
    /// accepted: a 4:2:0 request refused inside a ten-bit 4:4:4 contract.
    #[must_use]
    pub fn selected_chroma_reasons(&self, decision: &EncoderSetDecision) -> &[RegionReason] {
        self.plan
            .selected(decision)
            .map_or(&[], |pipelines| pipelines.chroma_reasons.as_slice())
    }

    /// The negotiated media roster of the encoder set this decision accepted.
    ///
    /// This is the authority for every admitted region's published bitrate:
    /// `session::multi_monitor::build_applied_capability` reads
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

    /// Runs the shared concurrent measurement framework over these exact
    /// planned bindings.
    ///
    /// # Errors
    ///
    /// Returns shared validation errors before an adapter is invoked.
    pub fn admit<A: EncoderMeasurementAdapter>(
        &self,
        profiles: &RegionActivityProfiles,
        thresholds: EncoderAdmissionThresholds,
        adapter: &A,
    ) -> Result<EncoderSetDecision, LinuxEncoderAdmissionError> {
        Ok(self.plan.admit(profiles, thresholds, adapter)?)
    }

    /// Executes the production bounded child-process probes.
    ///
    /// # Errors
    ///
    /// Returns shared validation failures. Individual child failures remain
    /// measured candidate outcomes so later reassignment candidates can run.
    pub fn admit_runtime(
        &self,
        thresholds: EncoderAdmissionThresholds,
    ) -> Result<EncoderSetDecision, LinuxEncoderAdmissionError> {
        let adapter = LinuxChildProbeAdapter { plan: self };
        self.admit(self.plan.activity_profiles(), thresholds, &adapter)
    }

    #[cfg(test)]
    fn sets(&self) -> &[BoundEncoderSet<PlannedPipelines>] {
        self.plan.sets()
    }
}

struct LinuxChildProbeAdapter<'a> {
    plan: &'a LinuxEncoderAdmissionPlan,
}

impl EncoderMeasurementAdapter for LinuxChildProbeAdapter<'_> {
    fn measure(
        &self,
        request: &EncoderProbeRequest,
    ) -> Result<EncoderProbeTrace, EncoderProbeFailure> {
        let spec = self
            .plan
            .plan
            .probe_payload(request)?
            .iter()
            .find(|spec| spec.session_monitor_id == request.plan.session_monitor_id)
            .ok_or_else(|| EncoderProbeFailure::invalid("Linux probe pipeline spec is missing"))?;
        let mut command = super::capenc::admission_probe_command(&spec.config)
            .map_err(|error| EncoderProbeFailure::context_open(error.to_string()))?;
        arcen_capenc::admission_probe::run_admission_probe_child(command.as_std_mut(), request)
    }
}

/// Builds ordered Linux candidates.
///
/// Which regions go to NVENC or OpenH264, in which order, is the shared
/// [`plan_candidate_layouts`] under the rule for the roster's encoder
/// ([`super::multi_capenc::roster_hardware`]). On NVENC, under the released
/// Linux rule, candidate zero honors the operator's optional hardware
/// ceiling, and later candidates progressively move only non-full-color
/// regions to exact OpenH264 plans. A software-only roster is the shared
/// checked all-software set: OpenH264's own contract on every display.
/// No count is inferred from a vendor name or model. This Pier states its
/// committed monitors and binds each layout to the exact capenc specs of
/// its dedicated Xorg heads or virtual outputs.
///
/// A *further-degraded* candidate is only offered when every region it moves
/// to OpenH264 fits that encoder's exact limits. One whose geometry OpenH264
/// would have to clamp is simply not offered — it is a reassignment this host
/// declines to measure, never a reason to refuse the whole session. Candidate
/// zero is the one mandatory set: its refusal is exactly the refusal
/// [`super::multi_capenc::validate_monitor_resource_policy`] already returns
/// for the same ceiling at admission time (both are the shared candidate-zero
/// rule), so auth-time admission and attachment-time planning can never
/// disagree about whether the operator's configured ceiling can serve a
/// committed topology.
///
/// # Errors
///
/// Returns the multi-capenc policy error or a media/binding contract error.
pub fn plan_encoder_sets(
    topology: &LinuxTopologyPlan,
    template: &MonitorPipelineTemplate,
    hardware_context_ceiling: Option<u8>,
    allow_software_fallback: bool,
) -> Result<LinuxEncoderAdmissionPlan, LinuxEncoderAdmissionError> {
    let Some(codec) = VideoCodec::from_token(&template.codec) else {
        return Err(LinuxEncoderAdmissionError::UnsupportedCodec {
            monitor_id: topology
                .monitors
                .first()
                .map_or(0, |monitor| monitor.session_monitor_id.get()),
            codec: template.codec.clone(),
        });
    };
    let nvenc = template.encoder == EncoderSelection::NativeNvenc;
    let adaptive = nvenc
        && template.video_selection
            == arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance;
    let regions = topology
        .monitors
        .iter()
        .map(|monitor| candidate_region(monitor, template.fps_for(&monitor.client_display_id)))
        .collect::<Vec<_>>();
    let (hardware, compat) = roster_hardware(template.encoder, hardware_context_ceiling);
    let policy = CandidatePolicy {
        hardware,
        allow_software_fallback,
        video: CandidateVideo {
            codec,
            chroma: if template.yuv444 {
                ChromaSubsampling::Yuv444
            } else {
                ChromaSubsampling::Yuv420
            },
            bit_depth: template.bit_depth,
        },
        codec_choice: if adaptive {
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
        compat,
    };
    let layouts = plan_candidate_layouts(&regions, &policy)?;

    let mut sets = Vec::with_capacity(layouts.len());
    for layout in &layouts {
        let mut codec_template = template.clone();
        if adaptive {
            codec_template.codec = layout.video.codec.token().to_string();
        }
        codec_template.yuv444 = layout.video.chroma == ChromaSubsampling::Yuv444;
        codec_template.bit_depth = layout.video.bit_depth;
        let mut specs = build_pipeline_specs(topology, &codec_template)?;
        // Each display's capenc encodes exactly the plan the set offers it:
        // a display on OpenH264, in a mixed set or a software-only roster,
        // gets OpenH264's contract, not the session's video (GAP-077).
        for (spec, assignment) in specs.iter_mut().zip(&layout.regions) {
            let plan = assignment.plan;
            if plan.backend == EncoderBackend::OpenH264 {
                spec.config.encoder = EncoderSelection::SoftwareH264;
                spec.config.codec = plan.video.codec.token().to_string();
            }
            spec.config.yuv444 = plan.video.chroma == ChromaSubsampling::Yuv444;
            spec.config.fps = plan.fps;
            spec.config.bit_depth = plan.video.bit_depth;
            spec.config.color_matrix = plan.video.matrix;
            spec.config.qp_map = codec_template.qp_map_for_config(&spec.config);
        }
        let candidate = candidate_from_layout(topology, layout, &specs)?;
        let chroma_reasons = layout
            .regions
            .iter()
            .filter_map(|assignment| {
                assignment.chroma_refusal.map(|refusal| RegionReason {
                    session_monitor_id: assignment.plan.session_monitor_id,
                    reason: refusal.token(),
                    degraded: false,
                })
            })
            .collect();
        sets.push((
            candidate,
            PlannedPipelines {
                specs,
                chroma_reasons,
            },
        ));
    }
    debug_assert!(
        !sets.is_empty(),
        "candidate zero is either planned or returned as an error"
    );
    let regions = topology.monitors.iter().map(|monitor| WorkloadRegion {
        session_monitor_id: monitor.session_monitor_id,
        primary: monitor.primary,
        full_color: monitor.quality_intent
            == arcen_protocol::messages::MonitorQualityIntentMsg::FullColorRequired,
    });
    let plan = BoundEncoderPlan::with_default_workload(sets, topology.generation.get(), regions)?;
    Ok(LinuxEncoderAdmissionPlan { plan })
}

impl From<CandidatePlanError> for LinuxEncoderAdmissionError {
    fn from(error: CandidatePlanError) -> Self {
        match error {
            CandidatePlanError::FullColorExceedsHardwareCeiling { required, ceiling } => {
                Self::Pipeline(
                    SlotPlanError::FullColorExceedsHardwareCeiling { required, ceiling }.into(),
                )
            }
            CandidatePlanError::FullColorWithoutHardwareEncoder { session_monitor_id } => {
                Self::Pipeline(
                    SlotPlanError::FullColorWithoutHardwareEncoder { session_monitor_id }.into(),
                )
            }
            CandidatePlanError::SoftwareFallbackDisabled { requested, ceiling } => Self::Pipeline(
                SlotPlanError::SoftwareFallbackDisabled { requested, ceiling }.into(),
            ),
            CandidatePlanError::SoftwareGeometryUnsupported {
                session_monitor_id,
                width,
                height,
            } => Self::Pipeline(
                SlotPlanError::SoftwareGeometryUnsupported {
                    session_monitor_id,
                    width,
                    height,
                }
                .into(),
            ),
            CandidatePlanError::FullColorRequiresYuv444 { session_monitor_id } => {
                Self::FullColorRequiresYuv444 {
                    monitor_id: session_monitor_id.get(),
                }
            }
            CandidatePlanError::CodecExceedsEncoder {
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
            CandidatePlanError::Media(error) => Self::Media(error),
        }
    }
}

/// Binds one shared candidate layout to the committed heads or virtual
/// outputs its specs capture.
fn candidate_from_layout(
    topology: &LinuxTopologyPlan,
    layout: &CandidateLayout,
    specs: &[MonitorPipelineSpec],
) -> Result<EncoderSetCandidate, LinuxEncoderAdmissionError> {
    let mut plans = Vec::with_capacity(topology.monitors.len());
    let mut bindings = Vec::with_capacity(topology.monitors.len());
    for (monitor, assignment) in topology.monitors.iter().zip(&layout.regions) {
        let spec = specs
            .iter()
            .find(|spec| spec.session_monitor_id == monitor.session_monitor_id)
            .ok_or(LinuxEncoderAdmissionError::MissingPipelineSpec {
                monitor_id: monitor.session_monitor_id.get(),
            })?;
        if spec.config.width != monitor.width || spec.config.height != monitor.height {
            return Err(LinuxEncoderAdmissionError::PipelineGeometryMismatch {
                monitor_id: monitor.session_monitor_id.get(),
            });
        }
        // The capture an encoder is bound to: a virtual output's own stream,
        // or an NvFBC output of the session's X display.
        let capture = match spec.virtual_output.as_deref() {
            Some(connector) => format!("linux-wayland:output={connector}"),
            None => {
                let display = spec
                    .config
                    .display
                    .as_deref()
                    .filter(|display| !display.trim().is_empty())
                    .ok_or(LinuxEncoderAdmissionError::MissingDisplayBinding {
                        monitor_id: monitor.session_monitor_id.get(),
                    })?;
                format!("linux-xorg:display={display}")
            }
        };
        let backend = match spec.config.encoder {
            EncoderSelection::NativeNvenc => EncoderBackend::NativeNvenc,
            EncoderSelection::SoftwareH264 => EncoderBackend::OpenH264,
            encoder @ (EncoderSelection::Auto
            | EncoderSelection::MediaFoundationHardware
            | EncoderSelection::SoftwareAv1) => {
                return Err(LinuxEncoderAdmissionError::NonConcreteEncoder {
                    monitor_id: monitor.session_monitor_id.get(),
                    encoder,
                });
            }
        };
        plans.push(assignment.plan);
        bindings.push(RegionEncoderBinding {
            session_monitor_id: monitor.session_monitor_id,
            binding_id: EncoderBindingId::new(format!(
                "{capture}:head={}:output={}:backend={}",
                spec.head,
                spec.output_index,
                backend.ready_token()
            ))?,
        });
    }
    let roster = RegionMediaRoster::new(plans)?;
    Ok(EncoderSetCandidate::new(roster, bindings)?)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use arcen_media::{
        ActivityClass, DirtyRatio, EncoderProbeSample, LogicalPoint, LogicalRect, LogicalSize,
        PhysicalSize, RegionActivityProfile, RegionAdmissionPriority, RegionGeneration, RegionId,
        Rotation, Scale120, SessionMonitorId, TopologyGeneration,
    };
    use arcen_protocol::messages::{CursorMode, MonitorQualityIntentMsg};
    use arcen_telemetry::CorrelationId;

    use super::*;
    use crate::display::topology::LinuxMonitorPlan;
    use arcen_media::EncoderSetAttemptOutcome;

    fn sid(value: u16) -> SessionMonitorId {
        SessionMonitorId::new(value).expect("monitor id")
    }

    fn monitor(
        id: u16,
        head: &str,
        primary: bool,
        quality_intent: MonitorQualityIntentMsg,
    ) -> LinuxMonitorPlan {
        sized_monitor(id, head, primary, quality_intent, 1_920, 1_080)
    }

    fn sized_monitor(
        id: u16,
        head: &str,
        primary: bool,
        quality_intent: MonitorQualityIntentMsg,
        width: u32,
        height: u32,
    ) -> LinuxMonitorPlan {
        LinuxMonitorPlan {
            refresh_hz: 60,
            width_mm: 0,
            height_mm: 0,
            session_monitor_id: sid(id),
            client_display_id: format!("display-{id}"),
            head: head.to_owned(),
            x: 0,
            y: 0,
            width,
            height,
            logical_rect: LogicalRect::new(
                LogicalPoint::from_pixels(0, 0).expect("origin"),
                LogicalSize::from_pixels(u64::from(width), u64::from(height)).expect("size"),
            )
            .expect("rect"),
            physical_size: PhysicalSize::new(width, height).expect("physical size"),
            scale: Scale120::new(120).expect("scale"),
            rotation: Rotation::Degrees0,
            primary,
            quality_intent,
            mode_token: format!("{width}x{height}"),
        }
    }

    /// The committed topology pier-linux.example.internal planned for the Deck's
    /// `match_layout` request on 2026-08-10, its primary doubled to 6016x3384
    /// (above OpenH264's own 3840x2160) beside a 1800x1168 secondary (inside
    /// it), with neither monitor demanding full color.
    fn oversize_primary_topology() -> LinuxTopologyPlan {
        LinuxTopologyPlan {
            backend: crate::display::topology::LinuxTopologyBackend::DedicatedXorg,
            generation: TopologyGeneration::new(1).expect("generation"),
            virtual_width: 7_816,
            virtual_height: 3_654,
            monitors: vec![
                sized_monitor(
                    1,
                    "DFP-0",
                    true,
                    MonitorQualityIntentMsg::HostDefault,
                    6_016,
                    3_384,
                ),
                sized_monitor(
                    2,
                    "DFP-1",
                    false,
                    MonitorQualityIntentMsg::HostDefault,
                    1_800,
                    1_168,
                ),
            ],
        }
    }

    fn topology() -> LinuxTopologyPlan {
        LinuxTopologyPlan {
            backend: crate::display::topology::LinuxTopologyBackend::DedicatedXorg,
            generation: TopologyGeneration::new(7).expect("generation"),
            virtual_width: 3_840,
            virtual_height: 1_080,
            monitors: vec![
                monitor(
                    1,
                    "DFP-0",
                    true,
                    MonitorQualityIntentMsg::BandwidthOptimized,
                ),
                monitor(
                    2,
                    "DFP-2",
                    false,
                    MonitorQualityIntentMsg::FullColorRequired,
                ),
            ],
        }
    }

    fn template() -> MonitorPipelineTemplate {
        MonitorPipelineTemplate {
            capture_bindings: Vec::new(),
            output_names: Vec::new(),
            binary: PathBuf::from("/nonexistent/arcen-capenc"),
            codec: "h265".to_owned(),
            encoder: EncoderSelection::NativeNvenc,
            fps: 60,
            monitor_fps: Vec::new(),
            yuv444: true,
            bit_depth: arcen_media::BitDepth::Ten,
            color_range: arcen_media::ColorRange::Full,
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
            display: Some(":99".to_owned()),
            xauthority: None,
            execution: None,
            session_log_id: CorrelationId::from_uuid_v4_bytes([0; 16]),
        }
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

    /// #596: Grading on two displays of an eight-bit Xorg desktop is served
    /// as Auto (8-bit 4:2:0), resolved again when the sign-in attaches. The
    /// committed plan still carries the full-colour marks the Deck set on
    /// every display for Grading. Planned as asked, each display was 8-bit
    /// 4:4:4, which no preset names (`custom`), and a 4:2:0 encoder for it
    /// is a full-colour downgrade the admission refuses. Planned as served,
    /// every display is Auto.
    #[test]
    fn grading_served_as_auto_is_planned_as_auto_on_every_display() {
        let mut asked = topology();
        for monitor in &mut asked.monitors {
            monitor.quality_intent = MonitorQualityIntentMsg::FullColorRequired;
        }
        let mut auto = template();
        auto.yuv444 = false;
        auto.bit_depth = arcen_media::BitDepth::Eight;
        auto.color_range = arcen_media::ColorRange::Limited;
        let (served, relaxed) = crate::session::multi_monitor::plan_under_served_contract(
            &asked,
            arcen_media::ChromaSubsampling::Yuv420,
        );
        assert_eq!(relaxed, 2);
        let plan = plan_encoder_sets(&served, &auto, None, false).expect("plan");
        for id in [1, 2] {
            assert_eq!(
                plan.activity_profiles()
                    .profile(sid(id))
                    .expect("profile")
                    .priority,
                RegionAdmissionPriority::Standard
            );
        }
        let decision = plan
            .admit(plan.activity_profiles(), thresholds(), &PassAdapter)
            .expect("admitted");
        let specs = plan.selected_specs(&decision).expect("specs");
        assert_eq!(specs.len(), 2);
        assert!(specs.iter().all(
            |spec| !spec.config.yuv444 && spec.config.bit_depth == arcen_media::BitDepth::Eight
        ));

        // A 4:4:4 contract keeps every display's mark.
        let (kept, relaxed) = crate::session::multi_monitor::plan_under_served_contract(
            &asked,
            arcen_media::ChromaSubsampling::Yuv444,
        );
        assert_eq!(relaxed, 0);
        assert_eq!(kept, asked);
    }

    /// The auth-time resource admission the Pier runs at sign-in for this
    /// topology and session template, with software fallback allowed.
    fn admitted_at_sign_in(
        topology: &LinuxTopologyPlan,
        template: &MonitorPipelineTemplate,
        ceiling: Option<u8>,
    ) -> Result<(), MultiCapencConfigError> {
        crate::media::multi_capenc::validate_monitor_resource_policy(
            topology,
            template.encoder,
            ceiling,
            true,
            crate::media::multi_capenc::candidate_zero_nvenc_codec(
                topology,
                template.encoder,
                &template.codec,
                template.video_selection,
                template.client_video,
            ),
        )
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
    fn full_color_secondary_keeps_hardware_priority_in_reassignment() {
        let plan = plan_encoder_sets(&topology(), &template(), None, true).expect("plan");
        assert_eq!(plan.candidate_count(), 2);

        let fallback = &plan.sets()[1];
        assert_eq!(
            fallback.payload[0].config.encoder,
            EncoderSelection::SoftwareH264
        );
        assert_eq!(
            fallback.payload[1].config.encoder,
            EncoderSelection::NativeNvenc
        );
        assert!(fallback.payload[1].config.yuv444);
        assert!(fallback
            .candidate
            .binding(sid(2))
            .expect("binding")
            .as_str()
            .contains("display=:99"));
        assert!(fallback
            .candidate
            .binding(sid(2))
            .expect("binding")
            .as_str()
            .contains("head=DFP-2"));
    }

    #[test]
    fn configured_ceiling_is_a_bound_not_a_vendor_claim() {
        let plan = plan_encoder_sets(&topology(), &template(), Some(1), true).expect("plan");
        assert_eq!(plan.candidate_count(), 1);
        assert_eq!(
            plan.primary_specs()
                .iter()
                .filter(|spec| spec.config.encoder == EncoderSelection::NativeNvenc)
                .count(),
            1
        );
    }

    #[test]
    fn adaptive_codec_candidates_are_uniform_and_ordered_for_the_whole_roster() {
        let mut topology = topology();
        for monitor in &mut topology.monitors {
            monitor.quality_intent = MonitorQualityIntentMsg::BandwidthOptimized;
        }
        let mut template = template();
        template.codec = "av1".to_string();
        template.yuv444 = false;
        template.video_selection =
            arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance;

        let plan =
            plan_encoder_sets(&topology, &template, None, false).expect("adaptive codec plan");
        assert_eq!(plan.candidate_count(), 3);
        assert_eq!(
            plan.sets()
                .iter()
                .map(|set| set.payload[0].config.codec.as_str())
                .collect::<Vec<_>>(),
            ["av1", "h265", "h264"]
        );
        for set in plan.sets() {
            let codec = &set.payload[0].config.codec;
            assert!(
                set.payload.iter().all(|spec| spec.config.codec == *codec),
                "one aggregate candidate must never mix codecs across monitors"
            );
        }
        assert!(plan.sets()[2]
            .payload
            .iter()
            .all(|spec| spec.config.bit_depth == arcen_media::BitDepth::Eight));
    }

    /// Two 5K console monitors and a Deck that asked for H.264 under Auto:
    /// NVENC's H.264 stops at 4096, so the roster is offered HEVC, then AV1,
    /// and never an H.264 candidate that fails `InitializeEncoder`.
    #[test]
    fn a_5k_roster_past_h264s_ceiling_climbs_to_a_codec_the_deck_decodes() {
        let mut topology = topology();
        topology.monitors = vec![
            sized_monitor(
                1,
                "DFP-0",
                true,
                MonitorQualityIntentMsg::HostDefault,
                5_120,
                2_880,
            ),
            sized_monitor(
                2,
                "DFP-1",
                false,
                MonitorQualityIntentMsg::HostDefault,
                5_120,
                2_880,
            ),
        ];
        let mut template = template();
        template.codec = "h264".to_string();
        template.yuv444 = false;
        template.video_selection =
            arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance;
        let codecs = |template: &MonitorPipelineTemplate| {
            plan_encoder_sets(&topology, template, None, false)
                .expect("plan")
                .sets()
                .iter()
                .map(|set| set.payload[0].config.codec.clone())
                .collect::<Vec<_>>()
        };
        template.client_video = Some(arcen_protocol::messages::ClientVideoCapabilitiesMsg {
            h264: true,
            h265: true,
            av1: true,
            ..arcen_protocol::messages::ClientVideoCapabilitiesMsg::default()
        });
        assert_eq!(codecs(&template), ["h265", "av1"]);
        // A Deck that decodes only H.264, and an exact H.264 request, keep
        // their codec and are refused by name before any encoder is probed.
        template.client_video = Some(arcen_protocol::messages::ClientVideoCapabilitiesMsg {
            h264: true,
            ..arcen_protocol::messages::ClientVideoCapabilitiesMsg::default()
        });
        let refused = |template: &MonitorPipelineTemplate| {
            matches!(
                plan_encoder_sets(&topology, template, None, false),
                Err(LinuxEncoderAdmissionError::CodecExceedsEncoder {
                    width: 5_120,
                    max_width: 4_096,
                    ..
                })
            )
        };
        assert!(refused(&template));
        template.video_selection = arcen_protocol::messages::VideoSelectionIntent::Exact;
        assert!(refused(&template));
    }

    #[test]
    fn activity_profiles_can_cover_the_exact_linux_roster() {
        let plan = plan_encoder_sets(&topology(), &template(), Some(1), true).expect("plan");
        let profiles = RegionActivityProfiles::new(vec![
            RegionActivityProfile {
                session_monitor_id: sid(1),
                region_generation: RegionGeneration::new(7).expect("generation"),
                region_id: RegionId::new(1).expect("region"),
                activity_class: ActivityClass::Idle,
                dirty_ratio: DirtyRatio::ZERO,
                target_fps: 1,
                priority: RegionAdmissionPriority::Standard,
            },
            RegionActivityProfile {
                session_monitor_id: sid(2),
                region_generation: RegionGeneration::new(7).expect("generation"),
                region_id: RegionId::new(2).expect("region"),
                activity_class: ActivityClass::FullMotion,
                dirty_ratio: DirtyRatio::FULL,
                target_fps: 60,
                priority: RegionAdmissionPriority::FullColorRequired,
            },
        ])
        .expect("profiles");
        assert_eq!(
            profiles.profiles().len(),
            plan.primary_specs().len(),
            "activity and exact planned encoder rosters stay aligned"
        );
    }

    #[test]
    fn generated_profiles_distinguish_primary_full_color_and_idle_siblings() {
        let mut topology = topology();
        topology.virtual_width = 5_760;
        topology.monitors.push(monitor(
            3,
            "DFP-3",
            false,
            MonitorQualityIntentMsg::BandwidthOptimized,
        ));
        let plan = plan_encoder_sets(&topology, &template(), None, true).expect("plan");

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
        let plan = plan_encoder_sets(&topology(), &template(), None, true).expect("plan");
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
        assert_eq!(selected[0].config.encoder, EncoderSelection::SoftwareH264);
        assert_eq!(selected[1].config.encoder, EncoderSelection::NativeNvenc);
        assert!(matches!(
            decision.attempts()[0].outcome,
            EncoderSetAttemptOutcome::ThresholdFailed { .. }
        ));
    }

    /// Regression: an over-3840x2160 primary must not make the whole
    /// multi-monitor session unplannable just because the *most* degraded
    /// candidate (every region on OpenH264) is infeasible for it. Before this
    /// fix, `hardware_counts` always ended at `full_color_required` — `0` when
    /// no monitor demands full color — and that all-software candidate's
    /// `SoftwareGeometryWouldClamp` aborted planning, so pier-linux.example.internal closed every
    /// Match My Layout attachment with "capture/encoder initialization failed"
    /// and could never advertise `input_capabilities.region_input=available`.
    #[test]
    fn an_infeasible_all_software_candidate_is_skipped_not_fatal() {
        let plan = plan_encoder_sets(&oversize_primary_topology(), &template(), None, true)
            .expect("an oversize primary must still plan its hardware candidate");

        assert_eq!(
            plan.candidate_count(),
            2,
            "only the all-software candidate is infeasible for a 6016x3384 region"
        );
        assert!(
            plan.primary_specs()
                .iter()
                .all(|spec| spec.config.encoder == EncoderSelection::NativeNvenc),
            "candidate zero keeps every region on hardware"
        );
        let reassigned = &plan.sets()[1];
        assert_eq!(
            reassigned.payload[0].config.encoder,
            EncoderSelection::NativeNvenc,
            "the oversize primary is never reassigned to OpenH264"
        );
        assert_eq!(
            reassigned.payload[1].config.encoder,
            EncoderSelection::SoftwareH264,
            "only the region OpenH264 can encode exactly is reassigned"
        );
    }

    /// The operator ceiling pier-linux.example.internal actually runs (`nvenc_session_limit: 1`)
    /// with the same topology: candidate zero pins the oversize primary to
    /// NVENC and the exactly-encodable secondary to OpenH264, and no further
    /// degradation is offered.
    #[test]
    fn a_single_hardware_context_ceiling_still_plans_an_oversize_primary() {
        let plan = plan_encoder_sets(&oversize_primary_topology(), &template(), Some(1), true)
            .expect("ceiling of one must plan the committed topology");

        assert_eq!(plan.candidate_count(), 1);
        assert_eq!(
            plan.primary_specs()[0].config.encoder,
            EncoderSelection::NativeNvenc
        );
        assert_eq!(
            plan.primary_specs()[1].config.encoder,
            EncoderSelection::SoftwareH264
        );
    }

    /// #627 step 5a, feasibility first: when the operator's ceiling leaves
    /// one hardware slot, it goes to the region OpenH264 cannot encode
    /// exactly (here the 6016x3384 secondary), not to the primary. 0.23.2 gave
    /// it to the primary and refused the session; auth-time admission and
    /// attachment-time planning still agree.
    #[test]
    fn the_last_slot_goes_to_the_region_software_cannot_take_and_admission_agrees() {
        let mut topology = oversize_primary_topology();
        topology.monitors[0].primary = false;
        topology.monitors[1].primary = true;

        let plan = plan_encoder_sets(&topology, &template(), Some(1), true)
            .expect("the oversize secondary takes the slot");
        assert_eq!(plan.candidate_count(), 1);
        assert_eq!(
            plan.primary_specs()[0].config.encoder,
            EncoderSelection::NativeNvenc
        );
        assert_eq!(
            plan.primary_specs()[1].config.encoder,
            EncoderSelection::SoftwareH264
        );
        assert!(
            admitted_at_sign_in(&topology, &template(), Some(1)).is_ok(),
            "auth-time admission admits exactly what attachment-time planning plans"
        );

        // Two regions OpenH264 cannot take and one slot: still refused, by
        // both.
        topology.monitors[1].width = 6_016;
        topology.monitors[1].height = 3_384;
        let planned = plan_encoder_sets(&topology, &template(), Some(1), true);
        assert!(matches!(
            planned,
            Err(LinuxEncoderAdmissionError::Pipeline(
                MultiCapencConfigError::SoftwareGeometryWouldClamp {
                    width: 6_016,
                    height: 3_384,
                    ..
                }
            ))
        ));
        assert!(admitted_at_sign_in(&topology, &template(), Some(1)).is_err());
    }

    /// v0.23.2 characterisation (#627 step 1): what this planner produces
    /// today, pinned as small tables before any of it moves to shared code.
    /// The same scenario names appear in the Windows planner's tests; a
    /// row marked `DIVERGENCE n` is where the two Piers differ today on the
    /// same input, numbered as in #627's "Differences to decide explicitly".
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
        fn sets(plan: &LinuxEncoderAdmissionPlan) -> Vec<Vec<String>> {
            plan.sets()
                .iter()
                .map(|set| set.candidate.roster().plans().iter().map(region).collect())
                .collect()
        }

        /// `id class target_fps priority`.
        fn workload(plan: &LinuxEncoderAdmissionPlan) -> Vec<String> {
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

        /// The native launch payload: `id head out=n encoder codec 444 depth fps`.
        fn payload(specs: &[MonitorPipelineSpec]) -> Vec<String> {
            specs
                .iter()
                .map(|spec| {
                    format!(
                        "{} {} out={} {:?} {} 444={} {:?} {}fps",
                        spec.session_monitor_id.get(),
                        spec.head,
                        spec.output_index,
                        spec.config.encoder,
                        spec.config.codec,
                        spec.config.yuv444,
                        spec.config.bit_depth,
                        spec.config.fps,
                    )
                })
                .collect()
        }

        /// `kind selected=n passed=[..]` after measuring with `adapter`.
        fn decide<A: EncoderMeasurementAdapter>(
            plan: &LinuxEncoderAdmissionPlan,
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

        fn layout(monitors: Vec<LinuxMonitorPlan>) -> LinuxTopologyPlan {
            LinuxTopologyPlan {
                backend: crate::display::topology::LinuxTopologyBackend::DedicatedXorg,
                generation: TopologyGeneration::new(7).expect("generation"),
                virtual_width: monitors.iter().map(|monitor| monitor.width).sum(),
                virtual_height: monitors
                    .iter()
                    .map(|monitor| monitor.height)
                    .max()
                    .unwrap_or(0),
                monitors,
            }
        }

        fn standard(id: u16, primary: bool, width: u32, height: u32) -> LinuxMonitorPlan {
            sized_monitor(
                id,
                &format!("DFP-{}", id - 1),
                primary,
                MonitorQualityIntentMsg::HostDefault,
                width,
                height,
            )
        }

        fn mixed_intents() -> LinuxTopologyPlan {
            let mut topology = layout(vec![
                standard(1, true, 1_920, 1_080),
                standard(2, false, 1_920, 1_080),
            ]);
            topology.monitors[0].quality_intent = MonitorQualityIntentMsg::BandwidthOptimized;
            topology.monitors[1].quality_intent = MonitorQualityIntentMsg::FullColorRequired;
            topology
        }

        /// Exact NVENC HEVC 4:4:4, limited BT.709, at `depth`.
        fn exact_hevc_444(depth: arcen_media::BitDepth) -> MonitorPipelineTemplate {
            let mut template = template();
            template.bit_depth = depth;
            template.color_range = arcen_media::ColorRange::Limited;
            template
        }

        fn rows(rows: &[&[&str]]) -> Vec<Vec<String>> {
            rows.iter()
                .map(|set| set.iter().map(|row| (*row).to_owned()).collect())
                .collect()
        }

        #[test]
        fn mixed_intents_exact_hevc_444_eight_bit() {
            let plan = plan_encoder_sets(
                &mixed_intents(),
                &exact_hevc_444(arcen_media::BitDepth::Eight),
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
                    // DIVERGENCE 6: Linux caps a reassigned software region
                    // at 30 FPS; Windows keeps OpenH264's 60.
                    &[
                        "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@30 3110",
                        "2 native-nvenc h265 Yuv444 Eight Limited Bt709 1920x1080@60 6220",
                    ],
                ])
            );
            // DIVERGENCE 6, as workload: the primary's target is the lowest
            // rate any candidate gives it, 30 here, 60 on Windows.
            assert_eq!(
                workload(&plan),
                [
                    "1 FullMotion 30 Standard",
                    "2 FullMotion 60 FullColorRequired"
                ]
            );

            let (trace, decision) = decide(&plan, &PassAdapter);
            assert_eq!(trace, "accept selected=Some(0) passed=[true]");
            assert_eq!(
                payload(plan.selected_specs(&decision).expect("specs")),
                [
                    "1 DFP-0 out=0 NativeNvenc h265 444=false Eight 60fps",
                    "2 DFP-1 out=1 NativeNvenc h265 444=true Eight 60fps",
                ]
            );
            let (trace, decision) = decide(&plan, &StallPrimaryAdapter);
            assert_eq!(trace, "reassign selected=Some(1) passed=[false, true]");
            assert_eq!(
                payload(plan.selected_specs(&decision).expect("specs")),
                [
                    "1 DFP-0 out=0 SoftwareH264 h264 444=false Eight 30fps",
                    "2 DFP-1 out=1 NativeNvenc h265 444=true Eight 60fps",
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
        }

        #[test]
        fn grading_bandwidth_display_on_hardware() {
            let plan = plan_encoder_sets(
                &mixed_intents(),
                &exact_hevc_444(arcen_media::BitDepth::Ten),
                None,
                true,
            )
            .expect("plan");
            assert_eq!(
                sets(&plan),
                rows(&[
                    // DIVERGENCE 5, resolved in #627 step 5b: a bandwidth
                    // display inside a ten-bit 4:4:4 contract is refused and
                    // served 4:4:4 with a reason, as on Windows (0.23.2 Linux
                    // served it 4:2:0).
                    &[
                        "1 native-nvenc h265 Yuv444 Ten Limited Bt709 1920x1080@60 6220",
                        "2 native-nvenc h265 Yuv444 Ten Limited Bt709 1920x1080@60 6220",
                    ],
                    &[
                        "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@30 3110",
                        "2 native-nvenc h265 Yuv444 Ten Limited Bt709 1920x1080@60 6220",
                    ],
                ])
            );
            let (_, decision) = decide(&plan, &PassAdapter);
            assert_eq!(
                plan.selected_chroma_reasons(&decision),
                [RegionReason {
                    session_monitor_id: sid(1),
                    reason: "chroma_420_outside_full_color_contract",
                    degraded: false,
                }]
            );
            assert_eq!(
                payload(plan.selected_specs(&decision).expect("specs")),
                [
                    "1 DFP-0 out=0 NativeNvenc h265 444=true Ten 60fps",
                    "2 DFP-1 out=1 NativeNvenc h265 444=true Ten 60fps",
                ]
            );
        }

        /// DIVERGENCE 1, resolved in #627 step 5a: one hardware slot, a small
        /// primary and a portrait secondary OpenH264 cannot encode (3840
        /// high). The slot goes to the secondary, as on Windows; 0.23.2 gave
        /// it to the primary and refused.
        #[test]
        fn small_primary_and_portrait_secondary_on_one_slot() {
            let topology = layout(vec![
                standard(1, true, 1_512, 950),
                standard(2, false, 2_160, 3_840),
            ]);
            let plan = plan_encoder_sets(
                &topology,
                &exact_hevc_444(arcen_media::BitDepth::Eight),
                Some(1),
                true,
            )
            .expect("plan");
            assert_eq!(
                sets(&plan),
                rows(&[&[
                    "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1512x950@30 2154",
                    "2 native-nvenc h265 Yuv444 Eight Limited Bt709 2160x3840@60 24883",
                ]])
            );
            assert!(
                admitted_at_sign_in(
                    &topology,
                    &exact_hevc_444(arcen_media::BitDepth::Eight),
                    Some(1)
                )
                .is_ok(),
                "auth-time preflight admits the same topology"
            );
        }

        #[test]
        fn adaptive_hevc_two_standard_displays() {
            let topology = layout(vec![
                standard(1, true, 1_920, 1_080),
                standard(2, false, 1_920, 1_080),
            ]);
            let mut adaptive = exact_hevc_444(arcen_media::BitDepth::Eight);
            adaptive.video_selection =
                arcen_protocol::messages::VideoSelectionIntent::AdaptivePerformance;
            let plan = plan_encoder_sets(&topology, &adaptive, None, true).expect("plan");
            let nvenc = |id, codec| {
                format!("{id} native-nvenc {codec} Yuv420 Eight Limited Bt709 1920x1080@60 6220")
            };
            let software = |id| {
                format!("{id} openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@30 3110")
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
                ["1 FullMotion 30 Standard", "2 Idle 1 Standard"]
            );
        }

        fn software_only() -> MonitorPipelineTemplate {
            let mut template = exact_hevc_444(arcen_media::BitDepth::Eight);
            template.encoder = EncoderSelection::SoftwareH264;
            template.codec = "h264".to_owned();
            template.yuv444 = false;
            template
        }

        #[test]
        fn software_only_host() {
            let topology = layout(vec![
                standard(1, true, 1_920, 1_080),
                standard(2, false, 1_920, 1_080),
            ]);
            let plan = plan_encoder_sets(&topology, &software_only(), None, false).expect("plan");
            // The same as Windows on this input: one all-software set at the
            // template's rate (a software-only host is not capped at 30).
            assert_eq!(
                sets(&plan),
                rows(&[&[
                    "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                    "2 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                ]])
            );
        }

        /// DIVERGENCE 2, resolved (GAP-077): a software-only Linux host
        /// refuses a full-colour display, as Windows does, instead of
        /// serving it 4:2:0. At sign-in and at attachment the reason names
        /// the display and OpenH264, not an NVENC ceiling this Pier ignores.
        #[test]
        fn software_only_host_with_a_full_colour_display() {
            let mut topology = layout(vec![
                standard(1, true, 1_920, 1_080),
                standard(2, false, 1_920, 1_080),
            ]);
            topology.monitors[1].quality_intent = MonitorQualityIntentMsg::FullColorRequired;
            let refused = |error: &MultiCapencConfigError| {
                matches!(
                    error,
                    MultiCapencConfigError::FullColorRequiresHardwareEncoder { session_monitor_id }
                        if session_monitor_id.get() == 2
                ) && !error.to_string().contains("NVENC")
            };
            for ceiling in [None, Some(1)] {
                match plan_encoder_sets(&topology, &software_only(), ceiling, true) {
                    Err(LinuxEncoderAdmissionError::Pipeline(error)) => {
                        assert!(refused(&error), "attachment: {error}");
                    }
                    other => panic!("attachment: {other:?}"),
                }
                let error = crate::media::multi_capenc::validate_monitor_resource_policy(
                    &topology,
                    EncoderSelection::SoftwareH264,
                    ceiling,
                    true,
                    None,
                )
                .expect_err("sign-in refuses it too");
                assert!(refused(&error), "sign-in: {error}");
            }
        }

        /// #743: a software-only host given the session video of an Auto or
        /// Speed request (HEVC; ten-bit 4:4:4 here, the strongest a Deck
        /// asks for) plans OpenH264's own contract on every display, at no
        /// more than its 60 FPS, and every display's capenc is configured
        /// for exactly that: before, each was asked to encode the session's
        /// HEVC on OpenH264 and every candidate failed to open.
        #[test]
        fn software_only_host_with_the_session_video_of_an_auto_request() {
            let topology = layout(vec![
                standard(1, true, 1_920, 1_080),
                standard(2, false, 2_560, 1_440),
            ]);
            let mut session = exact_hevc_444(arcen_media::BitDepth::Ten);
            session.encoder = EncoderSelection::SoftwareH264;
            session.fps = 120;
            for ceiling in [None, Some(1)] {
                for fallback in [false, true] {
                    let plan = plan_encoder_sets(&topology, &session, ceiling, fallback)
                        .expect("a software-only roster is planned whatever NVENC limits say");
                    assert_eq!(
                        sets(&plan),
                        rows(&[&[
                            "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                            "2 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 2560x1440@60 11059",
                        ]])
                    );
                    for spec in plan.primary_specs() {
                        assert_eq!(spec.config.encoder, EncoderSelection::SoftwareH264);
                        assert_eq!(spec.config.codec, "h264");
                        assert!(!spec.config.yuv444);
                        assert_eq!(spec.config.bit_depth, arcen_media::BitDepth::Eight);
                        assert_eq!(spec.config.fps, 60);
                    }
                    let template = &session;
                    assert!(
                        crate::media::multi_capenc::validate_monitor_resource_policy(
                            &topology,
                            template.encoder,
                            ceiling,
                            fallback,
                            None,
                        )
                        .is_ok(),
                        "sign-in admits what attachment plans ({ceiling:?}, {fallback})"
                    );
                }
            }
        }

        /// DIVERGENCE 4, resolved in #627 step 5a: an exact H.264 pin on a 5K
        /// display is refused by codec and size before any probe, on both
        /// Piers (Windows planned it and left the refusal to the encoder).
        #[test]
        fn exact_h264_on_a_5k_primary() {
            let topology = layout(vec![
                standard(1, true, 5_120, 2_880),
                standard(2, false, 1_920, 1_080),
            ]);
            let mut h264 = exact_hevc_444(arcen_media::BitDepth::Eight);
            h264.codec = "h264".to_owned();
            h264.yuv444 = false;
            let planned = plan_encoder_sets(&topology, &h264, None, false);
            assert!(
                matches!(
                    planned,
                    Err(LinuxEncoderAdmissionError::CodecExceedsEncoder {
                        width: 5_120,
                        height: 2_880,
                        max_width: 4_096,
                        max_height: 4_096,
                        ..
                    })
                ),
                "{planned:?}"
            );
        }

        /// #705 review: an exact H.264 pin, one NVENC slot and fallback
        /// allowed, a small primary beside a 5120x2880 secondary. Feasibility
        /// first gives the slot to the secondary, which H.264 cannot encode:
        /// sign-in refuses with the same codec-and-size reason attachment
        /// gives, before any Xorg is committed (0.23.2 refused it at sign-in
        /// too, as `SoftwareGeometryWouldClamp`).
        #[test]
        fn exact_h264_with_a_5k_secondary_on_one_slot_is_refused_at_sign_in_as_at_attach() {
            let topology = layout(vec![
                standard(1, true, 1_920, 1_080),
                standard(2, false, 5_120, 2_880),
            ]);
            let mut h264 = exact_hevc_444(arcen_media::BitDepth::Eight);
            h264.codec = "h264".to_owned();
            h264.yuv444 = false;
            let attach = plan_encoder_sets(&topology, &h264, Some(1), true);
            assert!(
                matches!(
                    attach,
                    Err(LinuxEncoderAdmissionError::CodecExceedsEncoder {
                        width: 5_120,
                        height: 2_880,
                        max_width: 4_096,
                        max_height: 4_096,
                        ..
                    })
                ),
                "{attach:?}"
            );
            let sign_in = admitted_at_sign_in(&topology, &h264, Some(1));
            assert!(
                matches!(
                    sign_in,
                    Err(MultiCapencConfigError::CodecExceedsEncoder {
                        width: 5_120,
                        height: 2_880,
                        max_width: 4_096,
                        max_height: 4_096,
                        ..
                    })
                ),
                "{sign_in:?}"
            );
            assert_eq!(
                sign_in.unwrap_err().to_string(),
                attach.map(|_| ()).unwrap_err().to_string(),
                "sign-in and attachment give the same reason"
            );
        }

        /// DIVERGENCE 3: a display a line short. Linux plans and binds the
        /// committed geometry as is, 1079 lines on OpenH264 too; Windows
        /// encodes the even-padded stream, 1080.
        #[test]
        fn odd_height_secondary_on_one_slot() {
            let topology = layout(vec![
                standard(1, true, 1_920, 1_080),
                standard(2, false, 1_920, 1_079),
            ]);
            let plan = plan_encoder_sets(
                &topology,
                &exact_hevc_444(arcen_media::BitDepth::Eight),
                Some(1),
                true,
            )
            .expect("plan");
            assert_eq!(
                sets(&plan),
                rows(&[
                    &[
                        "1 native-nvenc h265 Yuv444 Eight Limited Bt709 1920x1080@60 6220",
                        "2 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1079@30 3107",
                    ],
                    &[
                        "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@30 3110",
                        "2 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1079@30 3107",
                    ],
                ])
            );
            assert_eq!(
                payload(&plan.sets()[0].payload),
                [
                    "1 DFP-0 out=0 NativeNvenc h265 444=true Eight 60fps",
                    "2 DFP-1 out=1 SoftwareH264 h264 444=false Eight 30fps",
                ]
            );
        }
    }
}
