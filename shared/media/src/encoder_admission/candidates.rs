// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Encoder-set candidate generation: which regions go to which encoder, in
//! which order of preference, and the media plan each region is offered.
//!
//! A Pier states its regions and encoder facts; this module returns ordered
//! [`CandidateLayout`]s. The Pier then binds each layout to its own outputs
//! and launch specs ([`super::BoundEncoderPlan`]) and measures them. No
//! native identity, handle or launch argument enters here.
//!
//! The rules (#627):
//! - candidate zero honours the hardware ceiling; when the operator allows
//!   software fallback, each later step moves one more region to `OpenH264`,
//!   but never a full-colour region and never one `OpenH264` cannot encode;
//! - before any region moves to software, every whole-roster hardware codec
//!   is tried (an adaptive roster's uniform ladder);
//! - a host with no hardware encoder plans exactly one all-software set,
//!   which is not a fallback and does not consult the fallback permission;
//! - the last hardware slot goes first to a region that needs hardware
//!   (full colour, or a stream `OpenH264` cannot encode), then full colour,
//!   then the primary, then the larger footprint, then input order.

use arcen_protocol::messages::{ClientVideoCapabilitiesMsg, MonitorQualityIntentMsg};

use crate::video::{EncoderBackend, adaptive_roster_codec_ladder};
use crate::{
    BitDepth, BitrateBudgetKbps, ChromaSubsampling, ColorMatrix, ColorPrimaries, ColorRange,
    DisplayChromaRefusal, MediaContractError, MediaStreamEpoch, RegionMediaPlan, SessionMonitorId,
    TransferCharacteristics, VideoCodec, VideoConfiguration, region_chroma,
};

/// One region as candidate generation sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CandidateRegion {
    pub session_monitor_id: SessionMonitorId,
    pub primary: bool,
    pub quality_intent: MonitorQualityIntentMsg,
    /// The committed on-desktop footprint `(width, height)`. The slot order
    /// and an adaptive roster's codec ladder read it.
    pub footprint: (u32, u32),
    /// The exact picture the encoder is given `(width, height)`, which may
    /// differ from the footprint (an odd desktop padded to even). Software
    /// eligibility and the offered plan read it.
    pub stream: (u32, u32),
    /// The rate requested for this region.
    pub fps: u32,
}

/// The video a candidate set asks of its hardware regions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CandidateVideo {
    pub codec: VideoCodec,
    pub chroma: ChromaSubsampling,
    pub bit_depth: BitDepth,
}

/// The hardware encoder a host has, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HardwareEncoder {
    /// No hardware encode sessions: one all-software set.
    None,
    /// Hardware encode on `backend`, at most `ceiling` sessions when set.
    Present {
        backend: EncoderBackend,
        ceiling: Option<u8>,
    },
}

/// How the hardware codec is chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecChoice {
    /// The session's codec, chroma and depth, as asked.
    Exact,
    /// An adaptive roster: the session's codec first, then every uniform
    /// codec of the ladder that fits the largest footprint, each 4:2:0, and
    /// H.264 at eight bits ([`adaptive_roster_codec_ladder`]).
    AdaptiveRoster {
        client: Option<ClientVideoCapabilitiesMsg>,
    },
}

/// Everything about the session that shapes its candidates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CandidatePolicy {
    pub hardware: HardwareEncoder,
    /// The operator's permission to give up hardware sessions the host has.
    pub allow_software_fallback: bool,
    pub video: CandidateVideo,
    pub codec_choice: CodecChoice,
    pub range: ColorRange,
    pub matrix: ColorMatrix,
    /// The session's resolved primaries and transfer, which a hardware
    /// region carries; `OpenH264` regions are BT.709 SDR.
    pub primaries: ColorPrimaries,
    pub transfer: TransferCharacteristics,
    pub epoch: MediaStreamEpoch,
    /// Released differences from the shared rule this Pier still keeps.
    pub compat: CandidateCompat,
}

/// A Pier's released differences from the shared candidate rule, each kept
/// by name so moving the Pier onto shared code changes no decision. #627
/// step 5 resolves them one at a time; new code uses
/// [`CandidateCompat::SHARED`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CandidateCompat {
    pub software_fit: SoftwareFit,
    /// A rate cap on a region moved to software, below the backend's own.
    pub software_fps_cap: Option<u32>,
    pub software_only: SoftwareOnly,
}

impl CandidateCompat {
    /// The shared rule, with no released difference.
    pub const SHARED: Self = Self {
        software_fit: SoftwareFit::EvenWithinContract,
        software_fps_cap: None,
        software_only: SoftwareOnly::CheckedAllSoftware,
    };
}

/// Whether `OpenH264` can take a region's stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoftwareFit {
    /// [`software_stream_supported`]: within the contract and even.
    EvenWithinContract,
    /// [`software_fitted_size`] leaves the stream unchanged, which accepts
    /// an odd height (#627 difference 3).
    UnchangedByResolver,
}

/// What a host without hardware encode plans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoftwareOnly {
    /// One all-software set; full colour and streams `OpenH264` cannot
    /// encode are refused, and the fallback permission is not consulted.
    CheckedAllSoftware,
    /// One set with the session's codec, chroma and depth on `OpenH264` for
    /// every region, at the requested rate (not held to the backend's 60),
    /// after the ceiling, full-colour and fallback checks against `ceiling`
    /// as if it were hardware (#627 difference 2). The generator does not
    /// check the regions' streams here; a Pier that selects it refuses a
    /// stream `OpenH264` cannot encode itself.
    SessionVideo { ceiling: Option<u8> },
}

/// One candidate set, regions in input order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateLayout {
    /// What this set asks of its hardware regions.
    pub video: CandidateVideo,
    /// How many regions this set keeps on hardware.
    pub hardware_count: usize,
    pub regions: Vec<RegionAssignment>,
}

/// One region of a candidate set: the plan offered for it, and why its own
/// chroma request was refused, if it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionAssignment {
    pub plan: RegionMediaPlan,
    pub chroma_refusal: Option<DisplayChromaRefusal>,
}

/// Why no candidate set could be planned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CandidatePlanError {
    /// More regions require full colour than there are hardware sessions.
    FullColorExceedsHardwareCeiling { required: usize, ceiling: usize },
    /// A region requires full colour on a host that has no hardware encoder
    /// (the checked all-software set): `OpenH264` is H.264 4:2:0 only, and
    /// no ceiling or fallback setting changes that.
    FullColorWithoutHardwareEncoder {
        session_monitor_id: SessionMonitorId,
    },
    /// More regions than hardware sessions, and the operator does not allow
    /// software fallback.
    SoftwareFallbackDisabled { requested: usize, ceiling: usize },
    /// A full-colour region on hardware, in a session that is not 4:4:4.
    FullColorRequiresYuv444 {
        session_monitor_id: SessionMonitorId,
    },
    /// A region candidate zero must put on `OpenH264` that `OpenH264` cannot
    /// encode.
    SoftwareGeometryUnsupported {
        session_monitor_id: SessionMonitorId,
        width: u32,
        height: u32,
    },
    /// A region candidate zero keeps on hardware is larger than the set's
    /// codec can encode on the hardware backend: the format cannot fit,
    /// which is refused before anything is measured.
    CodecExceedsEncoder {
        codec: VideoCodec,
        width: u32,
        height: u32,
        max_width: u32,
        max_height: u32,
    },
    /// An offered plan is not a valid region plan.
    Media(MediaContractError),
}

/// Why candidate zero's hardware slots cannot be assigned
/// ([`preflight_candidate_zero`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotPlanError {
    /// More regions require full colour than there are hardware sessions.
    FullColorExceedsHardwareCeiling { required: usize, ceiling: usize },
    /// A region requires full colour on a host without a hardware encoder
    /// ([`CandidatePlanError::FullColorWithoutHardwareEncoder`]).
    FullColorWithoutHardwareEncoder {
        session_monitor_id: SessionMonitorId,
    },
    /// More regions than hardware sessions, without the fallback permission.
    SoftwareFallbackDisabled { requested: usize, ceiling: usize },
    /// A region left without a slot that `OpenH264` cannot encode.
    SoftwareGeometryUnsupported {
        session_monitor_id: SessionMonitorId,
        width: u32,
        height: u32,
    },
    /// A region kept on hardware whose exact stream the hardware codec
    /// cannot encode.
    CodecExceedsEncoder {
        codec: VideoCodec,
        width: u32,
        height: u32,
        max_width: u32,
        max_height: u32,
    },
}

impl From<SlotPlanError> for CandidatePlanError {
    fn from(error: SlotPlanError) -> Self {
        match error {
            SlotPlanError::FullColorExceedsHardwareCeiling { required, ceiling } => {
                Self::FullColorExceedsHardwareCeiling { required, ceiling }
            }
            SlotPlanError::FullColorWithoutHardwareEncoder { session_monitor_id } => {
                Self::FullColorWithoutHardwareEncoder { session_monitor_id }
            }
            SlotPlanError::SoftwareFallbackDisabled { requested, ceiling } => {
                Self::SoftwareFallbackDisabled { requested, ceiling }
            }
            SlotPlanError::SoftwareGeometryUnsupported {
                session_monitor_id,
                width,
                height,
            } => Self::SoftwareGeometryUnsupported {
                session_monitor_id,
                width,
                height,
            },
            SlotPlanError::CodecExceedsEncoder {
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
        }
    }
}

impl From<MediaContractError> for CandidatePlanError {
    fn from(error: MediaContractError) -> Self {
        Self::Media(error)
    }
}

/// Whether `OpenH264` encodes a `(width, height)` stream exactly: within its
/// contract and even on both axes.
#[must_use]
pub fn software_stream_supported((width, height): (u32, u32)) -> bool {
    let limits = EncoderBackend::OpenH264.contract();
    width != 0
        && height != 0
        && width <= limits.max_width
        && height <= limits.max_height
        && width % 2 == 0
        && height % 2 == 0
}

/// The size `OpenH264` would encode a `(width, height)` stream at: the
/// degrading media resolver's fit, or the stream itself when it cannot fit
/// it at all.
#[must_use]
pub fn software_fitted_size((width, height): (u32, u32)) -> (u32, u32) {
    let limits = EncoderBackend::OpenH264.contract();
    let request = crate::video::MediaRequest {
        encoder: crate::video::EncoderRequest::SoftwareH264,
        video: VideoConfiguration {
            codec: VideoCodec::H264,
            chroma: ChromaSubsampling::Yuv420,
            bit_depth: BitDepth::Eight,
            range: ColorRange::Limited,
            matrix: ColorMatrix::Bt709,
            primaries: crate::ColorPrimaries::Bt709,
            transfer: crate::TransferCharacteristics::Bt709,
        },
        width,
        height,
        fps: limits.max_fps,
        cursor_mode: arcen_protocol::messages::CursorMode::Local,
    };
    let candidates = [crate::video::BackendCandidate {
        backend: EncoderBackend::OpenH264,
        availability: crate::video::BackendAvailability::Available(limits),
    }];
    crate::video::resolve_media_plan_degrading(request, &candidates)
        .map_or((width, height), |(plan, _)| (plan.width, plan.height))
}

/// The hardware bounds of a session: its slot count, how many regions
/// require full colour, and whether it has hardware to give up.
struct Bounds {
    hardware_max: usize,
    full_color_required: usize,
}

fn is_full_color(region: &CandidateRegion) -> bool {
    region.quality_intent == MonitorQualityIntentMsg::FullColorRequired
}

/// The ceiling, full-colour and fallback checks every candidate shares.
fn bounds(
    regions: &[CandidateRegion],
    hardware: HardwareEncoder,
    allow_software_fallback: bool,
    software_only: SoftwareOnly,
) -> Result<Bounds, SlotPlanError> {
    let region_count = regions.len();
    let (ceiling, gives_up_hardware) = match (hardware, software_only) {
        (HardwareEncoder::Present { ceiling, .. }, _)
        | (HardwareEncoder::None, SoftwareOnly::SessionVideo { ceiling }) => (Some(ceiling), true),
        (HardwareEncoder::None, SoftwareOnly::CheckedAllSoftware) => (None, false),
    };
    let hardware_max = ceiling.map_or(0, |ceiling| {
        ceiling.map_or(region_count, usize::from).min(region_count)
    });
    let full_color_required = regions
        .iter()
        .filter(|region| is_full_color(region))
        .count();
    // A host with no hardware encoder has no ceiling to name: what it lacks
    // is a full-colour encoder at all.
    if ceiling.is_none() {
        if let Some(region) = regions.iter().find(|region| is_full_color(region)) {
            return Err(SlotPlanError::FullColorWithoutHardwareEncoder {
                session_monitor_id: region.session_monitor_id,
            });
        }
    }
    if full_color_required > hardware_max {
        return Err(SlotPlanError::FullColorExceedsHardwareCeiling {
            required: full_color_required,
            ceiling: hardware_max,
        });
    }
    // `allow_software_fallback` is the operator's permission to give up
    // hardware sessions this host has; a host with none has nothing to give
    // up.
    if gives_up_hardware && region_count > hardware_max && !allow_software_fallback {
        return Err(SlotPlanError::SoftwareFallbackDisabled {
            requested: region_count,
            ceiling: hardware_max,
        });
    }
    Ok(Bounds {
        hardware_max,
        full_color_required,
    })
}

/// Indices of the regions a set with `hardware_count` slots keeps on
/// hardware.
fn hardware_slots(
    regions: &[CandidateRegion],
    compat: &CandidateCompat,
    hardware_count: usize,
) -> std::collections::BTreeSet<usize> {
    // Feasibility first: a region that needs hardware (full colour, or a
    // stream `OpenH264` cannot encode) before full colour, the primary, the
    // larger footprint and input order.
    let mut priority = regions.iter().enumerate().collect::<Vec<_>>();
    priority.sort_by_key(|(index, region)| {
        let requires_hardware =
            is_full_color(region) || !software_fits(compat.software_fit, region.stream);
        (
            !requires_hardware,
            !is_full_color(region),
            !region.primary,
            std::cmp::Reverse(u64::from(region.footprint.0) * u64::from(region.footprint.1)),
            *index,
        )
    });
    priority
        .into_iter()
        .take(hardware_count)
        .map(|(index, _)| index)
        .collect()
}

fn software_fits(fit: SoftwareFit, stream: (u32, u32)) -> bool {
    match fit {
        SoftwareFit::EvenWithinContract => software_stream_supported(stream),
        SoftwareFit::UnchangedByResolver => software_fitted_size(stream) == stream,
    }
}

/// Refuses a region a set with `hardware_count` slots must put on software
/// but cannot.
fn check_software_region(
    region: &CandidateRegion,
    fit: SoftwareFit,
    hardware_count: usize,
) -> Result<(), SlotPlanError> {
    if is_full_color(region) {
        return Err(SlotPlanError::FullColorExceedsHardwareCeiling {
            required: 1,
            ceiling: hardware_count,
        });
    }
    if !software_fits(fit, region.stream) {
        return Err(SlotPlanError::SoftwareGeometryUnsupported {
            session_monitor_id: region.session_monitor_id,
            width: region.stream.0,
            height: region.stream.1,
        });
    }
    Ok(())
}

/// The auth-time half of candidate zero: the ceiling, full-colour and
/// fallback checks, every region left without a slot fitting software, and,
/// given candidate zero's `hardware_codec` ([`candidate_zero_codec`]), every
/// region it keeps on hardware fitting that codec. It is what
/// [`plan_candidate_layouts`] refuses for candidate zero on these regions,
/// before chroma or the rest of the video is known, so admission and
/// planning do not disagree about slots, software fit or codec size.
///
/// # Errors
///
/// [`SlotPlanError`].
pub fn preflight_candidate_zero(
    regions: &[CandidateRegion],
    hardware: HardwareEncoder,
    allow_software_fallback: bool,
    compat: &CandidateCompat,
    hardware_codec: Option<VideoCodec>,
) -> Result<(), SlotPlanError> {
    let bounds = bounds(
        regions,
        hardware,
        allow_software_fallback,
        compat.software_only,
    )?;
    let on_hardware = hardware_slots(regions, compat, bounds.hardware_max);
    let backend = match hardware {
        HardwareEncoder::Present { backend, .. } => Some(backend),
        HardwareEncoder::None => None,
    };
    // In region order, as planning checks candidate zero, so both name the
    // same first refusal.
    for (index, region) in regions.iter().enumerate() {
        if on_hardware.contains(&index) {
            if let (Some(backend), Some(codec)) = (backend, hardware_codec) {
                check_hardware_codec(region, backend, codec)?;
            }
        } else {
            check_software_region(region, compat.software_fit, bounds.hardware_max)?;
        }
    }
    Ok(())
}

/// The hardware codec candidate zero asks of its hardware regions: the
/// session's codec when exact, or the first rung of an adaptive roster's
/// ladder for these regions' footprints, as [`plan_candidate_layouts`]
/// orders them.
#[must_use]
pub fn candidate_zero_codec(
    regions: &[CandidateRegion],
    backend: EncoderBackend,
    preferred: VideoCodec,
    choice: CodecChoice,
) -> VideoCodec {
    match choice {
        CodecChoice::Exact => preferred,
        CodecChoice::AdaptiveRoster { client } => adaptive_roster_codec_ladder(
            preferred,
            backend,
            regions.iter().map(|region| region.footprint),
            client,
        )
        .first()
        .copied()
        .unwrap_or(preferred),
    }
}

/// The ordered candidate sets for `regions` under `policy`.
///
/// # Errors
///
/// [`CandidatePlanError`] when candidate zero cannot be planned. A later
/// candidate that would put a region `OpenH264` cannot encode on software is
/// not offered rather than refused.
pub fn plan_candidate_layouts(
    regions: &[CandidateRegion],
    policy: &CandidatePolicy,
) -> Result<Vec<CandidateLayout>, CandidatePlanError> {
    let compat = &policy.compat;
    let bounds = bounds(
        regions,
        policy.hardware,
        policy.allow_software_fallback,
        compat.software_only,
    )?;
    let HardwareEncoder::Present { backend, .. } = policy.hardware else {
        return Ok(vec![software_only_layout(
            regions,
            policy,
            bounds.hardware_max,
        )?]);
    };
    let hardware_counts = if policy.allow_software_fallback {
        (bounds.full_color_required..=bounds.hardware_max)
            .rev()
            .collect::<Vec<_>>()
    } else {
        vec![bounds.hardware_max]
    };
    let videos = candidate_videos(regions, policy, backend);

    let mut layouts = Vec::with_capacity(hardware_counts.len() * videos.len());
    // Exhaust same-GPU codec options before moving any region to `OpenH264`.
    for hardware_count in hardware_counts {
        for video in &videos {
            match layout(regions, policy, backend, *video, hardware_count) {
                Ok(layout) => layouts.push(layout),
                // A later candidate is optional once a stronger one exists:
                // one `OpenH264` cannot represent, or whose codec cannot
                // encode a region it keeps on hardware, is simply not
                // offered.
                Err(
                    CandidatePlanError::SoftwareGeometryUnsupported { .. }
                    | CandidatePlanError::CodecExceedsEncoder { .. },
                ) if !layouts.is_empty() => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(layouts)
}

fn candidate_videos(
    regions: &[CandidateRegion],
    policy: &CandidatePolicy,
    backend: EncoderBackend,
) -> Vec<CandidateVideo> {
    let CodecChoice::AdaptiveRoster { client } = policy.codec_choice else {
        return vec![policy.video];
    };
    adaptive_roster_codec_ladder(
        policy.video.codec,
        backend,
        regions.iter().map(|region| region.footprint),
        client,
    )
    .into_iter()
    .map(|codec| CandidateVideo {
        codec,
        chroma: ChromaSubsampling::Yuv420,
        bit_depth: if codec == VideoCodec::H264 {
            BitDepth::Eight
        } else {
            policy.video.bit_depth
        },
    })
    .collect()
}

/// Refuses a hardware region whose exact stream `codec` cannot encode on
/// `backend` ([`crate::video::codec_dimension_ceiling`]).
fn check_hardware_codec(
    region: &CandidateRegion,
    backend: EncoderBackend,
    codec: VideoCodec,
) -> Result<(), SlotPlanError> {
    let (width, height) = region.stream;
    if crate::video::codec_fits_dimensions(backend, codec, width, height) {
        return Ok(());
    }
    let (max_width, max_height) = crate::video::codec_dimension_ceiling(backend, codec);
    Err(SlotPlanError::CodecExceedsEncoder {
        codec,
        width,
        height,
        max_width,
        max_height,
    })
}

/// The one set of a host without hardware encode.
fn software_only_layout(
    regions: &[CandidateRegion],
    policy: &CandidatePolicy,
    hardware_count: usize,
) -> Result<CandidateLayout, CandidatePlanError> {
    let mut assignments = Vec::with_capacity(regions.len());
    for region in regions {
        let plan = match policy.compat.software_only {
            SoftwareOnly::CheckedAllSoftware => {
                check_software_region(region, policy.compat.software_fit, hardware_count)?;
                software_plan(region, policy)?
            }
            SoftwareOnly::SessionVideo { .. } => offered_plan(
                region,
                policy,
                EncoderBackend::OpenH264,
                policy.video.codec,
                policy.video.chroma,
                policy.video.bit_depth,
                policy.matrix,
                region.fps,
            )?,
        };
        assignments.push(RegionAssignment {
            plan,
            chroma_refusal: None,
        });
    }
    Ok(CandidateLayout {
        video: policy.video,
        hardware_count,
        regions: assignments,
    })
}

fn layout(
    regions: &[CandidateRegion],
    policy: &CandidatePolicy,
    backend: EncoderBackend,
    video: CandidateVideo,
    hardware_count: usize,
) -> Result<CandidateLayout, CandidatePlanError> {
    let compat = &policy.compat;
    let on_hardware = hardware_slots(regions, compat, hardware_count);
    let mut assignments = Vec::with_capacity(regions.len());
    for (index, region) in regions.iter().enumerate() {
        let assignment = if on_hardware.contains(&index) {
            check_hardware_codec(region, backend, video.codec)?;
            if is_full_color(region) && video.chroma != ChromaSubsampling::Yuv444 {
                return Err(CandidatePlanError::FullColorRequiresYuv444 {
                    session_monitor_id: region.session_monitor_id,
                });
            }
            // Grading and HDR are 4:4:4 on every display: a display sent as
            // 4:2:0 there is refused, served 4:4:4, and says why.
            let served = region_chroma(region.quality_intent, video.chroma, video.bit_depth);
            RegionAssignment {
                plan: offered_plan(
                    region,
                    policy,
                    backend,
                    video.codec,
                    served.chroma,
                    video.bit_depth,
                    policy.matrix,
                    region.fps,
                )?,
                chroma_refusal: served.refusal,
            }
        } else {
            check_software_region(region, compat.software_fit, hardware_count)?;
            RegionAssignment {
                plan: software_plan(region, policy)?,
                chroma_refusal: None,
            }
        };
        assignments.push(assignment);
    }
    Ok(CandidateLayout {
        video,
        hardware_count,
        regions: assignments,
    })
}

/// `OpenH264`'s plan for a region: H.264 4:2:0 at eight bits, an identity
/// matrix (which needs 4:4:4) replaced by BT.709, and the region's rate held
/// to the backend's maximum.
fn software_plan(
    region: &CandidateRegion,
    policy: &CandidatePolicy,
) -> Result<RegionMediaPlan, MediaContractError> {
    let matrix = if policy.matrix.is_identity() {
        ColorMatrix::Bt709
    } else {
        policy.matrix
    };
    offered_plan(
        region,
        policy,
        EncoderBackend::OpenH264,
        VideoCodec::H264,
        ChromaSubsampling::Yuv420,
        BitDepth::Eight,
        matrix,
        region
            .fps
            .min(EncoderBackend::OpenH264.contract().max_fps)
            .min(policy.compat.software_fps_cap.unwrap_or(u32::MAX)),
    )
}

#[allow(clippy::too_many_arguments)]
fn offered_plan(
    region: &CandidateRegion,
    policy: &CandidatePolicy,
    backend: EncoderBackend,
    codec: VideoCodec,
    chroma: ChromaSubsampling,
    bit_depth: BitDepth,
    matrix: ColorMatrix,
    fps: u32,
) -> Result<RegionMediaPlan, MediaContractError> {
    let (width, height) = region.stream;
    // A hardware region carries the session's resolved colour; `OpenH264` is
    // BT.709 SDR only, and no HDR tag is copied onto it.
    let (primaries, transfer) = if backend == EncoderBackend::OpenH264 {
        (ColorPrimaries::Bt709, TransferCharacteristics::Bt709)
    } else {
        (policy.primaries, policy.transfer)
    };
    RegionMediaPlan::new(
        region.session_monitor_id,
        policy.epoch,
        backend,
        VideoConfiguration {
            codec,
            chroma,
            bit_depth,
            range: policy.range,
            matrix,
            primaries,
            transfer,
        },
        width,
        height,
        fps,
        BitrateBudgetKbps::nominal_for_geometry(width, height, fps),
    )
}

#[cfg(test)]
mod tests {
    use super::super::tests::sid;
    use super::*;

    /// `id backend codec chroma depth range matrix WxH@fps budget [refusal]`,
    /// the same rows the Pier characterisation tables pin.
    fn rows(layouts: &[CandidateLayout]) -> Vec<Vec<String>> {
        layouts
            .iter()
            .map(|layout| {
                layout
                    .regions
                    .iter()
                    .map(|region| {
                        let plan = region.plan;
                        let video = plan.video;
                        let mut row = format!(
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
                        );
                        if let Some(refusal) = region.chroma_refusal {
                            row.push(' ');
                            row.push_str(refusal.token());
                        }
                        row
                    })
                    .collect()
            })
            .collect()
    }

    fn expect(rows: &[&[&str]]) -> Vec<Vec<String>> {
        rows.iter()
            .map(|set| set.iter().map(|row| (*row).to_owned()).collect())
            .collect()
    }

    fn region(id: u16, primary: bool, (width, height): (u32, u32)) -> CandidateRegion {
        CandidateRegion {
            session_monitor_id: sid(id),
            primary,
            quality_intent: MonitorQualityIntentMsg::HostDefault,
            footprint: (width, height),
            stream: (width, height),
            fps: 60,
        }
    }

    fn two_standard() -> Vec<CandidateRegion> {
        vec![
            region(1, true, (1_920, 1_080)),
            region(2, false, (1_920, 1_080)),
        ]
    }

    fn mixed_intents() -> Vec<CandidateRegion> {
        let mut regions = two_standard();
        regions[0].quality_intent = MonitorQualityIntentMsg::BandwidthOptimized;
        regions[1].quality_intent = MonitorQualityIntentMsg::FullColorRequired;
        regions
    }

    fn nvenc(ceiling: Option<u8>) -> HardwareEncoder {
        HardwareEncoder::Present {
            backend: EncoderBackend::NativeNvenc,
            ceiling,
        }
    }

    fn policy(hardware: HardwareEncoder, fallback: bool, video: CandidateVideo) -> CandidatePolicy {
        CandidatePolicy {
            hardware,
            allow_software_fallback: fallback,
            video,
            codec_choice: CodecChoice::Exact,
            range: ColorRange::Limited,
            matrix: ColorMatrix::Bt709,
            primaries: ColorPrimaries::Bt709,
            transfer: TransferCharacteristics::Bt709,
            epoch: MediaStreamEpoch::new(7).expect("epoch"),
            compat: CandidateCompat::SHARED,
        }
    }

    fn hevc_444(bit_depth: BitDepth) -> CandidateVideo {
        CandidateVideo {
            codec: VideoCodec::H265,
            chroma: ChromaSubsampling::Yuv444,
            bit_depth,
        }
    }

    const H264_420: CandidateVideo = CandidateVideo {
        codec: VideoCodec::H264,
        chroma: ChromaSubsampling::Yuv420,
        bit_depth: BitDepth::Eight,
    };

    #[test]
    fn mixed_intents_keep_full_colour_on_hardware_and_move_the_rest() {
        let layouts = plan_candidate_layouts(
            &mixed_intents(),
            &policy(nvenc(None), true, hevc_444(BitDepth::Eight)),
        )
        .expect("layouts");
        assert_eq!(
            rows(&layouts),
            expect(&[
                &[
                    "1 native-nvenc h265 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                    "2 native-nvenc h265 Yuv444 Eight Limited Bt709 1920x1080@60 6220",
                ],
                &[
                    "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                    "2 native-nvenc h265 Yuv444 Eight Limited Bt709 1920x1080@60 6220",
                ],
            ])
        );
        assert_eq!(
            layouts
                .iter()
                .map(|layout| layout.hardware_count)
                .collect::<Vec<_>>(),
            [2, 1]
        );
    }

    #[test]
    fn a_bandwidth_display_in_a_ten_bit_444_contract_is_refused_and_says_why() {
        let layouts = plan_candidate_layouts(
            &mixed_intents(),
            &policy(nvenc(None), false, hevc_444(BitDepth::Ten)),
        )
        .expect("layouts");
        assert_eq!(
            rows(&layouts),
            expect(&[&[
                "1 native-nvenc h265 Yuv444 Ten Limited Bt709 1920x1080@60 6220 chroma_420_outside_full_color_contract",
                "2 native-nvenc h265 Yuv444 Ten Limited Bt709 1920x1080@60 6220",
            ]])
        );
    }

    #[test]
    fn the_last_slot_goes_to_the_region_software_cannot_encode() {
        let mut portrait = region(2, false, (2_160, 3_840));
        portrait.footprint = (2_160, 3_840);
        let layouts = plan_candidate_layouts(
            &[region(1, true, (1_512, 950)), portrait],
            &policy(nvenc(Some(1)), true, hevc_444(BitDepth::Eight)),
        )
        .expect("layouts");
        // The all-software step cannot carry the portrait, so it is not
        // offered; candidate zero stands.
        assert_eq!(
            rows(&layouts),
            expect(&[&[
                "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1512x950@60 4309",
                "2 native-nvenc h265 Yuv444 Eight Limited Bt709 2160x3840@60 24883",
            ]])
        );
        assert!(!software_stream_supported((2_160, 3_840)));
        assert!(software_stream_supported((3_840, 2_160)));
    }

    #[test]
    fn an_adaptive_roster_tries_every_uniform_codec_before_software() {
        let mut adaptive = policy(nvenc(None), true, hevc_444(BitDepth::Eight));
        adaptive.codec_choice = CodecChoice::AdaptiveRoster { client: None };
        let layouts = plan_candidate_layouts(&two_standard(), &adaptive).expect("layouts");
        let hw = |id, codec| {
            format!("{id} native-nvenc {codec} Yuv420 Eight Limited Bt709 1920x1080@60 6220")
        };
        let sw =
            |id| format!("{id} openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220");
        assert_eq!(
            rows(&layouts),
            vec![
                vec![hw(1, "h265"), hw(2, "h265")],
                vec![hw(1, "h264"), hw(2, "h264")],
                vec![hw(1, "h265"), sw(2)],
                vec![hw(1, "h264"), sw(2)],
                vec![sw(1), sw(2)],
                vec![sw(1), sw(2)],
            ]
        );
        assert_eq!(
            layouts
                .iter()
                .map(|layout| layout.video)
                .collect::<Vec<_>>()[..2],
            [
                CandidateVideo {
                    codec: VideoCodec::H265,
                    chroma: ChromaSubsampling::Yuv420,
                    bit_depth: BitDepth::Eight,
                },
                H264_420,
            ]
        );
    }

    #[test]
    fn a_software_only_host_plans_one_set_and_refuses_full_colour() {
        let software = policy(HardwareEncoder::None, false, H264_420);
        assert_eq!(
            rows(&plan_candidate_layouts(&two_standard(), &software).expect("layouts")),
            expect(&[&[
                "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                "2 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
            ]])
        );
        // An adaptive request on a software-only host stays exact.
        let mut adaptive = software;
        adaptive.codec_choice = CodecChoice::AdaptiveRoster { client: None };
        assert_eq!(
            plan_candidate_layouts(&two_standard(), &adaptive)
                .expect("layouts")
                .len(),
            1
        );
        let mut full = two_standard();
        full[1].quality_intent = MonitorQualityIntentMsg::FullColorRequired;
        assert_eq!(
            plan_candidate_layouts(&full, &software),
            Err(CandidatePlanError::FullColorWithoutHardwareEncoder {
                session_monitor_id: full[1].session_monitor_id,
            })
        );
    }

    #[test]
    fn refusals_name_the_first_reason_candidate_zero_cannot_be_planned() {
        assert_eq!(
            plan_candidate_layouts(
                &two_standard(),
                &policy(nvenc(Some(1)), false, hevc_444(BitDepth::Eight)),
            ),
            Err(CandidatePlanError::SoftwareFallbackDisabled {
                requested: 2,
                ceiling: 1,
            })
        );
        assert_eq!(
            plan_candidate_layouts(&mixed_intents(), &policy(nvenc(None), false, H264_420)),
            Err(CandidatePlanError::FullColorRequiresYuv444 {
                session_monitor_id: sid(2),
            })
        );
        assert_eq!(
            plan_candidate_layouts(
                &[
                    region(1, true, (1_920, 1_080)),
                    region(2, false, (5_120, 2_880)),
                    region(3, false, (5_120, 2_880))
                ],
                &policy(nvenc(Some(1)), true, hevc_444(BitDepth::Eight)),
            ),
            Err(CandidatePlanError::SoftwareGeometryUnsupported {
                session_monitor_id: sid(3),
                width: 5_120,
                height: 2_880,
            })
        );
    }

    #[test]
    fn a_padded_stream_is_offered_while_the_footprint_ranks() {
        let mut short = region(2, false, (1_920, 1_080));
        short.footprint = (1_920, 1_079);
        let layouts = plan_candidate_layouts(
            &[region(1, true, (1_920, 1_080)), short],
            &policy(nvenc(Some(1)), true, hevc_444(BitDepth::Eight)),
        )
        .expect("layouts");
        assert_eq!(
            rows(&layouts),
            expect(&[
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

    #[test]
    fn software_holds_the_rate_to_the_backend_and_drops_an_identity_matrix() {
        let mut fast = two_standard();
        fast[1].fps = 120;
        let mut identity = policy(nvenc(Some(1)), true, hevc_444(BitDepth::Ten));
        identity.matrix = ColorMatrix::Identity;
        let layouts = plan_candidate_layouts(&fast, &identity).expect("layouts");
        assert_eq!(
            rows(&layouts),
            expect(&[
                &[
                    "1 native-nvenc h265 Yuv444 Ten Limited Identity 1920x1080@60 6220",
                    "2 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                ],
                &[
                    "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                    "2 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                ],
            ])
        );
    }

    /// The released differences one Pier still selects (#627 step 4), each
    /// pinned here as the Pier characterisation pins it.
    fn released(ceiling: Option<u8>) -> CandidateCompat {
        CandidateCompat {
            software_fit: SoftwareFit::UnchangedByResolver,
            software_fps_cap: Some(30),
            software_only: SoftwareOnly::SessionVideo { ceiling },
        }
    }

    fn with(mut policy: CandidatePolicy, compat: CandidateCompat) -> CandidatePolicy {
        policy.compat = compat;
        policy
    }

    /// #627 step 5a: on every Pier the last slot goes to the region software
    /// cannot take, and the auth-time preflight agrees. Before, the released
    /// Linux order gave it to the primary and refused the session.
    #[test]
    fn every_pier_gives_the_last_slot_to_the_region_software_cannot_take() {
        let regions = [
            region(1, true, (1_512, 950)),
            region(2, false, (2_160, 3_840)),
        ];
        for compat in [CandidateCompat::SHARED, released(Some(1))] {
            let policy = with(
                policy(nvenc(Some(1)), true, hevc_444(BitDepth::Eight)),
                compat,
            );
            let layouts = plan_candidate_layouts(&regions, &policy).expect("layouts");
            assert_eq!(layouts.len(), 1);
            assert_eq!(
                layouts[0]
                    .regions
                    .iter()
                    .map(|region| region.plan.backend)
                    .collect::<Vec<_>>(),
                [EncoderBackend::OpenH264, EncoderBackend::NativeNvenc]
            );
            assert_eq!(
                preflight_candidate_zero(&regions, policy.hardware, true, &policy.compat, None),
                Ok(())
            );
        }
        // When more regions need hardware than there are slots, the first set
        // is still refused, and the preflight says the same.
        let two_large = [
            region(1, true, (5_120, 2_880)),
            region(2, false, (5_120, 2_880)),
        ];
        let policy = policy(nvenc(Some(1)), true, hevc_444(BitDepth::Eight));
        let refusal = SlotPlanError::SoftwareGeometryUnsupported {
            session_monitor_id: sid(2),
            width: 5_120,
            height: 2_880,
        };
        assert_eq!(
            plan_candidate_layouts(&two_large, &policy),
            Err(refusal.into())
        );
        assert_eq!(
            preflight_candidate_zero(&two_large, policy.hardware, true, &policy.compat, None),
            Err(refusal)
        );
        assert_eq!(software_fitted_size((2_160, 3_840)), (1_214, 2_160));
    }

    /// #627 step 5b: chroma is the shared `region_chroma` on every Pier. In
    /// a ten-bit 4:4:4 contract a bandwidth display is served 4:4:4 and says
    /// why (the released Linux rule served it 4:2:0); a full-colour display
    /// in a 4:2:0 session is refused. The released 30 FPS software cap stays.
    #[test]
    fn every_pier_serves_chroma_by_the_shared_rule_and_linux_keeps_its_cap() {
        let layouts = plan_candidate_layouts(
            &mixed_intents(),
            &with(
                policy(nvenc(None), true, hevc_444(BitDepth::Ten)),
                released(None),
            ),
        )
        .expect("layouts");
        assert_eq!(
            rows(&layouts),
            expect(&[
                &[
                    "1 native-nvenc h265 Yuv444 Ten Limited Bt709 1920x1080@60 6220 chroma_420_outside_full_color_contract",
                    "2 native-nvenc h265 Yuv444 Ten Limited Bt709 1920x1080@60 6220",
                ],
                &[
                    "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@30 3110",
                    "2 native-nvenc h265 Yuv444 Ten Limited Bt709 1920x1080@60 6220",
                ],
            ])
        );
        for compat in [CandidateCompat::SHARED, released(None)] {
            assert_eq!(
                plan_candidate_layouts(
                    &mixed_intents(),
                    &with(policy(nvenc(None), false, H264_420), compat)
                ),
                Err(CandidatePlanError::FullColorRequiresYuv444 {
                    session_monitor_id: sid(2),
                })
            );
        }
    }

    /// #627 step 5b: a hardware region carries the session's resolved
    /// primaries and transfer; an `OpenH264` region stays BT.709 SDR.
    #[test]
    fn hardware_regions_carry_the_session_colour_and_software_stays_sdr() {
        let mut hdr = policy(nvenc(Some(1)), true, hevc_444(BitDepth::Ten));
        hdr.primaries = ColorPrimaries::Bt2020;
        hdr.transfer = TransferCharacteristics::Pq;
        let layouts = plan_candidate_layouts(&two_standard(), &hdr).expect("layouts");
        let colour =
            |plan: RegionMediaPlan| (plan.backend, plan.video.primaries, plan.video.transfer);
        assert_eq!(
            layouts[0]
                .regions
                .iter()
                .map(|region| colour(region.plan))
                .collect::<Vec<_>>(),
            [
                (
                    EncoderBackend::NativeNvenc,
                    ColorPrimaries::Bt2020,
                    TransferCharacteristics::Pq
                ),
                (
                    EncoderBackend::OpenH264,
                    ColorPrimaries::Bt709,
                    TransferCharacteristics::Bt709
                ),
            ]
        );
    }

    #[test]
    fn released_software_only_plans_the_session_video_after_the_ceiling_checks() {
        let mut full = two_standard();
        full[1].quality_intent = MonitorQualityIntentMsg::FullColorRequired;
        let software = with(
            policy(HardwareEncoder::None, false, H264_420),
            released(None),
        );
        assert_eq!(
            rows(&plan_candidate_layouts(&full, &software).expect("layouts")),
            expect(&[&[
                "1 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
                "2 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1080@60 6220",
            ]])
        );
        let capped = with(
            policy(HardwareEncoder::None, false, H264_420),
            released(Some(1)),
        );
        assert_eq!(
            plan_candidate_layouts(&two_standard(), &capped),
            Err(CandidatePlanError::SoftwareFallbackDisabled {
                requested: 2,
                ceiling: 1,
            })
        );
    }

    /// #627 step 5a: a region kept on hardware that the set's codec cannot
    /// encode refuses candidate zero by codec and size on every Pier, before
    /// anything is measured; a software-only set has no hardware codec to
    /// refuse.
    #[test]
    fn a_hardware_region_its_codec_cannot_encode_is_refused_by_codec_and_size() {
        let regions = [
            region(1, true, (5_120, 2_880)),
            region(2, false, (1_920, 1_080)),
        ];
        let refusal = CandidatePlanError::CodecExceedsEncoder {
            codec: VideoCodec::H264,
            width: 5_120,
            height: 2_880,
            max_width: 4_096,
            max_height: 4_096,
        };
        for compat in [CandidateCompat::SHARED, released(None)] {
            let exact = with(policy(nvenc(None), false, H264_420), compat);
            assert_eq!(
                plan_candidate_layouts(&regions, &exact),
                Err(refusal.clone())
            );
        }
        // One slot, fallback allowed, the 5K display second: feasibility
        // first gives it the slot, and the auth-time preflight with
        // candidate zero's codec refuses exactly what planning refuses.
        let secondary = [
            region(1, true, (1_920, 1_080)),
            region(2, false, (5_120, 2_880)),
        ];
        for compat in [CandidateCompat::SHARED, released(Some(1))] {
            let one_slot = with(policy(nvenc(Some(1)), true, H264_420), compat);
            assert_eq!(
                plan_candidate_layouts(&secondary, &one_slot),
                Err(refusal.clone())
            );
            let codec = candidate_zero_codec(
                &secondary,
                EncoderBackend::NativeNvenc,
                VideoCodec::H264,
                CodecChoice::Exact,
            );
            assert_eq!(
                preflight_candidate_zero(&secondary, one_slot.hardware, true, &compat, Some(codec))
                    .map_err(CandidatePlanError::from),
                Err(refusal.clone())
            );
            assert_eq!(
                preflight_candidate_zero(&secondary, one_slot.hardware, true, &compat, None),
                Ok(()),
                "without the codec the preflight checks slots and software fit only"
            );
        }
        let software = policy(HardwareEncoder::None, false, H264_420);
        let small = [
            region(1, true, (1_920, 1_080)),
            region(2, false, (1_920, 1_080)),
        ];
        assert!(plan_candidate_layouts(&small, &software).is_ok());
        // The adaptive ladder climbs to a codec that fits; with none that
        // the Deck decodes it keeps the plain ladder and refuses precisely.
        let mut adaptive = policy(nvenc(None), false, H264_420);
        adaptive.codec_choice = CodecChoice::AdaptiveRoster { client: None };
        assert_eq!(plan_candidate_layouts(&regions, &adaptive), Err(refusal));
    }

    /// The adaptive ladder offers only codecs that encode the largest
    /// region, so the codec refusal never removes an adaptive set that fits.
    #[test]
    fn an_adaptive_roster_offers_only_codecs_that_fit() {
        let mut adaptive = policy(nvenc(None), true, hevc_444(BitDepth::Eight));
        adaptive.codec_choice = CodecChoice::AdaptiveRoster { client: None };
        // 4096 wide: HEVC and H.264 both fit, so the ladder offers both.
        let regions = [
            region(1, true, (4_096, 2_160)),
            region(2, false, (1_920, 1_080)),
        ];
        let codecs = plan_candidate_layouts(&regions, &adaptive)
            .expect("layouts")
            .iter()
            .map(|layout| layout.video.codec)
            .collect::<Vec<_>>();
        assert_eq!(codecs[..2], [VideoCodec::H265, VideoCodec::H264]);
        // 4098 wide: H.264 cannot, and the ladder offers HEVC alone.
        let regions = [
            region(1, true, (4_098, 2_160)),
            region(2, false, (1_920, 1_080)),
        ];
        let layouts = plan_candidate_layouts(&regions, &adaptive).expect("layouts");
        assert!(
            layouts
                .iter()
                .all(|layout| layout.video.codec == VideoCodec::H265)
        );
    }

    #[test]
    fn released_fit_takes_an_odd_stream_the_shared_fit_refuses() {
        let regions = [
            region(1, true, (1_920, 1_080)),
            region(2, false, (1_920, 1_079)),
        ];
        let layouts = plan_candidate_layouts(
            &regions,
            &with(
                policy(nvenc(Some(1)), true, hevc_444(BitDepth::Eight)),
                released(Some(1)),
            ),
        )
        .expect("layouts");
        assert_eq!(
            rows(&layouts)[0][1],
            "2 openh264-sw-h264 h264 Yuv420 Eight Limited Bt709 1920x1079@30 3107"
        );
        assert!(!software_stream_supported((1_920, 1_079)));
        assert_eq!(software_fitted_size((1_920, 1_079)), (1_920, 1_079));
    }
}
