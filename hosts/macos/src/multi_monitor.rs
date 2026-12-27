// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! macOS host-side `multi_monitor_v1` planning and wire metadata.
//!
//! The native work here is deliberately small: create one virtual display for
//! each Deck monitor, arrange those displays to mirror the Deck's requested
//! layout, assign one capture stream to each admitted monitor, and publish the
//! applied topology before any region frame is sent. Topology negotiation,
//! monitor-id validity, media rosters and wire validation stay in the shared
//! crates.

use arcen_outputs::admission::{AdmissionGates, OfferEncoder, OfferPolicy, offer_max_monitors};
use arcen_protocol::messages::{
    AppliedMonitorDescriptorMsg, AppliedMonitorMediaPlanMsg, AppliedMonitorTopologyMsg,
    AuthMultiMonitorOfferMsg, AuthMultiMonitorRequestMsg, ClientDisplayId, CursorMode,
    MonitorQualityIntentMsg, MultiMonitorCarrierMsg, MultiMonitorValidationError,
    RequestedMonitorDescriptorMsg, RotationMsg, ServerMultiMonitorMsg, TopologyBackendKindMsg,
};

use crate::displays::DisplaySnapshot;
use crate::{CAN_CAPTURE_MULTIPLE_DISPLAYS, MacOsMultiMonitorConfig, may_advertise_multi_monitor};

const OFFERED_CARRIERS: [MultiMonitorCarrierMsg; 1] = [MultiMonitorCarrierMsg::MuxedReliableStream];
/// A Deck states each monitor as seen on its desk
/// (`AlreadyCompositorOriented`), so a quarter-turned Deck monitor asks for a
/// portrait size and the virtual display is created at exactly that size:
/// the picture is upright as seen, and the Deck's own compositor turns it onto
/// the physical panel. `CGVirtualDisplay` has no rotation of its own; it does
/// not need one.
const SUPPORTED_ROTATIONS: [RotationMsg; 4] = [
    RotationMsg::Degrees0,
    RotationMsg::Degrees90,
    RotationMsg::Degrees180,
    RotationMsg::Degrees270,
];
const REGION_INPUT_ROUTING_AVAILABLE: bool = true;
static NEXT_VIRTUAL_DISPLAY_SET: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(1);

/// One display admitted into a multi-monitor session.
#[derive(Debug, Clone, PartialEq)]
pub struct MacOsMonitorPlan {
    pub display: DisplaySnapshot,
    pub client_display_id: ClientDisplayId,
    pub requested_monitor: arcen_media::RequestedMonitor,
    pub session_monitor_id: arcen_media::SessionMonitorId,
    pub x: i32,
    pub y: i32,
    pub width_px: u32,
    pub height_px: u32,
    pub refresh_hz: u32,
    pub is_primary: bool,
    /// The rate this monitor is served at: its own Deck display's, within
    /// the session's.
    pub fps: u32,
    /// What the Deck asked of this monitor's colour, as it asked it.
    pub quality_intent: MonitorQualityIntentMsg,
}

/// The live virtual displays created for one multi-monitor session.
///
/// Fields drop in order: the desk gets its own mirror sets back (#843)
/// before the displays it mirrored go.
#[derive(Debug)]
pub struct MacOsVirtualDisplays {
    /// The desk planned around these displays, taken to be arranged once
    /// the attachment is recorded (shared `ATTACH_STEPS`, A1-03).
    pub desk: Option<crate::attached_desk::DeskArrangement>,
    _child: crate::virtual_display::VirtualDisplayChild,
    len: usize,
}

impl MacOsVirtualDisplays {
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// The session's resolved video plan and what the Deck's preset asked for.
///
/// Both are needed to tell a preset served as another preset (its preset-wide
/// full-colour marks went with it) from a plan that merely carries an
/// unrelated degradation (shared `preset_served_quality_intent`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServedVideo {
    pub plan: arcen_media::session_plan::ResolvedVideoPlan,
    /// The chroma the request asked for; 4:2:0 when it asked nothing.
    pub requested_chroma: arcen_media::ChromaSubsampling,
}

/// The committed multi-monitor topology and media roster for one session.
#[derive(Debug, Clone, PartialEq)]
pub struct MacOsMultiMonitorPlan {
    pub generation: arcen_media::TopologyGeneration,
    pub carrier: MultiMonitorCarrierMsg,
    pub monitors: Vec<MacOsMonitorPlan>,
    pub media_roster: arcen_media::RegionMediaRoster,
    pub server_capability: ServerMultiMonitorMsg,
    /// Who draws the pointer on every monitor, settled once at sign-in and
    /// published on each applied media plan; the stream and the input result
    /// read the same decision.
    pub cursor_mode: CursorMode,
    pub desktop_x: i32,
    pub desktop_y: i32,
    pub desktop_width_px: u32,
    pub desktop_height_px: u32,
    pub applied_regions: arcen_media::AppliedRegionSet,
}

impl MacOsMultiMonitorPlan {
    /// Takes the places the session's displays read (`read`,
    /// `displays::point_bounds`) once the desk was arranged after the
    /// handshake (#843, A1-03), which moved the primary to the desktop's
    /// origin and the others with it; input posts at these places. All of
    /// them or none, read again while one is unreadable: a partial set
    /// posted one display's input at its place before the arrangement
    /// (A3-09). Returns whether it took them.
    pub fn take_arranged_origins(
        &mut self,
        read: impl Fn(u32) -> Option<(f64, f64, f64, f64)>,
    ) -> bool {
        let read_all = |_| {
            self.monitors
                .iter()
                .map(|monitor| read(monitor.display.display_id))
                .collect::<Option<Vec<_>>>()
                .or_else(|| {
                    std::thread::sleep(ARRANGED_READ_RETRY);
                    None
                })
        };
        let Some(bounds) = (0..ARRANGED_READS).find_map(read_all) else {
            return false;
        };
        for (monitor, (x, y, _, _)) in self.monitors.iter_mut().zip(bounds) {
            (monitor.display.origin_x, monitor.display.origin_y) = (x, y);
        }
        true
    }
}

/// How many times the places are read after the desk is arranged, and how
/// long apart.
const ARRANGED_READS: u32 = 10;
const ARRANGED_READ_RETRY: std::time::Duration = std::time::Duration::from_millis(100);

/// Why a requested topology could not be admitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MacOsMultiMonitorError {
    NotAdvertised,
    Offer(MultiMonitorValidationError),
    UnsupportedRotation {
        client_display_id: String,
        rotation: RotationMsg,
    },
    CoordinateOverflow(&'static str),
    InvalidMedia(arcen_media::MediaContractError),
    InvalidPlacement(arcen_media::TopologyPlacementError),
    InvalidRegion(arcen_media::RegionContractError),
    InvalidWire(MultiMonitorValidationError),
    VirtualDisplay {
        client_display_id: String,
        detail: String,
    },
    Arrangement(String),
    HdrNotProven {
        client_display_id: String,
        display_id: u32,
    },
    /// A display made for the layout stayed another display's mirror
    /// (#842); refused, never fitted.
    DisplayMirrored(arcen_outputs::display_mirror::MirroredDisplay),
    /// The video this session is served cannot satisfy this monitor's own
    /// colour request: refused whole rather than served in less colour than
    /// the display was told it would get. The error names the monitor by its
    /// session id, never by what the Deck called it.
    ServedColour(arcen_media::RegionChromaAdmissionError),
    /// A monitor admitted to the layout has no media plan in the roster.
    MissingMediaPlan(arcen_media::SessionMonitorId),
}

/// Why this host did not publish a pre-auth `multi_monitor_v1` offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultiMonitorOfferWithheld {
    OperatorDisabled,
    CaptureUnavailable,
    VirtualDisplayUnavailable,
    RegionInputUnavailable,
}

impl std::fmt::Display for MultiMonitorOfferWithheld {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OperatorDisabled => formatter.write_str("multi_monitor.enabled is false"),
            Self::CaptureUnavailable => {
                formatter.write_str("this build cannot capture multiple displays concurrently")
            }
            Self::VirtualDisplayUnavailable => {
                formatter.write_str("this macOS did not expose virtual display creation")
            }
            Self::RegionInputUnavailable => formatter.write_str(
                "region input routing is not implemented, so a Deck would reject Match My Layout",
            ),
        }
    }
}

impl std::fmt::Display for MacOsMultiMonitorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAdvertised => {
                formatter.write_str("host did not advertise multi-monitor support")
            }
            Self::Offer(error) => {
                write!(formatter, "requested topology exceeds the offer: {error}")
            }
            Self::UnsupportedRotation {
                client_display_id,
                rotation,
            } => write!(
                formatter,
                "requested monitor {client_display_id} uses unsupported rotation {rotation}"
            ),
            Self::CoordinateOverflow(context) => write!(formatter, "{context} overflowed"),
            Self::InvalidMedia(error) => write!(formatter, "invalid media plan: {error}"),
            Self::InvalidPlacement(error) => {
                write!(formatter, "invalid monitor placement: {error}")
            }
            Self::InvalidRegion(error) => {
                write!(formatter, "invalid region input topology: {error}")
            }
            Self::InvalidWire(error) => write!(formatter, "invalid applied topology: {error}"),
            Self::VirtualDisplay {
                client_display_id,
                detail,
            } => write!(
                formatter,
                "could not create an exact virtual display for {client_display_id}: {detail}"
            ),
            Self::Arrangement(detail) => {
                write!(formatter, "could not arrange virtual displays: {detail}")
            }
            Self::HdrNotProven {
                client_display_id,
                display_id,
            } => write!(
                formatter,
                "HDR requested for {client_display_id}, but virtual display {display_id} did not prove HDR headroom"
            ),
            Self::DisplayMirrored(mirrored) => formatter.write_str(&mirrored.message()),
            Self::ServedColour(refusal) => write!(
                formatter,
                "monitor {} cannot be served its colour: {}",
                refusal.monitor_id().get(),
                refusal.token()
            ),
            Self::MissingMediaPlan(monitor) => {
                write!(formatter, "monitor {} has no media plan", monitor.get())
            }
        }
    }
}

impl std::error::Error for MacOsMultiMonitorError {}

impl From<arcen_media::MediaContractError> for MacOsMultiMonitorError {
    fn from(error: arcen_media::MediaContractError) -> Self {
        Self::InvalidMedia(error)
    }
}

impl From<arcen_media::TopologyPlacementError> for MacOsMultiMonitorError {
    fn from(error: arcen_media::TopologyPlacementError) -> Self {
        Self::InvalidPlacement(error)
    }
}

impl From<arcen_outputs::virtual_topology::VirtualTopologyError> for MacOsMultiMonitorError {
    fn from(error: arcen_outputs::virtual_topology::VirtualTopologyError) -> Self {
        match error {
            arcen_outputs::virtual_topology::VirtualTopologyError::Placement(error) => {
                Self::InvalidPlacement(error)
            }
            arcen_outputs::virtual_topology::VirtualTopologyError::Contract(error) => {
                Self::InvalidMedia(error)
            }
            // Backend limits are the Wayland planner's; the placement alone
            // never returns them.
            other => Self::Arrangement(other.to_string()),
        }
    }
}

impl From<arcen_media::RegionContractError> for MacOsMultiMonitorError {
    fn from(error: arcen_media::RegionContractError) -> Self {
        Self::InvalidRegion(error)
    }
}

impl From<MultiMonitorValidationError> for MacOsMultiMonitorError {
    fn from(error: MultiMonitorValidationError) -> Self {
        Self::InvalidWire(error)
    }
}

/// Builds this connection's pre-auth `multi_monitor_v1` offer.
#[must_use]
pub fn build_offer(
    config: &MacOsMultiMonitorConfig,
    displays: &[DisplaySnapshot],
) -> Option<AuthMultiMonitorOfferMsg> {
    build_offer_with_reason(config, displays).ok()
}

/// Builds this connection's offer or returns the explicit reason it was withheld.
pub fn build_offer_with_reason(
    config: &MacOsMultiMonitorConfig,
    displays: &[DisplaySnapshot],
) -> Result<AuthMultiMonitorOfferMsg, MultiMonitorOfferWithheld> {
    build_offer_for_count(config, displays.len())
}

/// [`build_offer_with_reason`] for `display_count` displays, before they are
/// read: a Mac whose displays are asleep offers from the displays online,
/// and reads them once the account is proved (#712 R5-24).
///
/// # Errors
///
/// Why the offer is withheld.
pub fn build_offer_for_count(
    config: &MacOsMultiMonitorConfig,
    display_count: usize,
) -> Result<AuthMultiMonitorOfferMsg, MultiMonitorOfferWithheld> {
    if !config.advertise_enabled {
        return Err(MultiMonitorOfferWithheld::OperatorDisabled);
    }
    if !CAN_CAPTURE_MULTIPLE_DISPLAYS {
        return Err(MultiMonitorOfferWithheld::CaptureUnavailable);
    }
    if !REGION_INPUT_ROUTING_AVAILABLE {
        return Err(MultiMonitorOfferWithheld::RegionInputUnavailable);
    }
    if !crate::virtual_display::VirtualDisplay::is_supported() {
        return Err(MultiMonitorOfferWithheld::VirtualDisplayUnavailable);
    }
    // The checks above name this Pier's own reasons; the shared policy
    // decides the rest. Any refusal it returns here is a capture limit.
    let max_monitors = offer_max_monitors(&OfferPolicy {
        gates: AdmissionGates {
            carrier_ready: true,
            operator_enabled: config.advertise_enabled,
            inventory_available: may_advertise_multi_monitor(
                config,
                display_count,
                CAN_CAPTURE_MULTIPLE_DISPLAYS,
                REGION_INPUT_ROUTING_AVAILABLE,
                true,
            ),
            offer_advertised: false,
        },
        encoder: OfferEncoder::Native,
        host_capacity: Some(crate::multi_capture::MAX_CAPTURED_DISPLAYS),
        operator_ceiling: config.max_monitors,
    })
    .map_err(|_| MultiMonitorOfferWithheld::CaptureUnavailable)?;
    AuthMultiMonitorOfferMsg::new(
        max_monitors,
        SUPPORTED_ROTATIONS.to_vec(),
        OFFERED_CARRIERS.to_vec(),
    )
    .map_err(|_| MultiMonitorOfferWithheld::CaptureUnavailable)
}

/// Admits an auth-time request by creating one exact virtual display per Deck monitor.
///
/// # Errors
///
/// Returns [`MacOsMultiMonitorError`] when the request was sent without an
/// offer, exceeds that offer, cannot create every requested virtual display
/// exactly, cannot mirror the requested arrangement, or cannot produce valid
/// applied topology / media / region-input metadata. Any partial display set is
/// dropped before the error returns.
#[allow(clippy::too_many_arguments)]
pub fn admit_virtual_request(
    offer: Option<&AuthMultiMonitorOfferMsg>,
    request: Option<&AuthMultiMonitorRequestMsg>,
    video: ServedVideo,
    codec: crate::encode::EncoderCodec,
    monitor_fps: &dyn Fn(&str) -> u32,
    pq_requested: bool,
    force_sdr_panel: bool,
    desk: arcen_session::console_session::attached_desk::DeskDisplays,
    cursor_mode: CursorMode,
) -> Result<Option<(MacOsMultiMonitorPlan, MacOsVirtualDisplays)>, MacOsMultiMonitorError> {
    let Some(request) = request else {
        return Ok(None);
    };
    let Some(offer) = offer else {
        return Err(MacOsMultiMonitorError::NotAdvertised);
    };
    let carrier = validate_request(offer, request)?;
    let specs = planned_virtual_specs(request, monitor_fps, pq_requested, force_sdr_panel)?;
    // Before any display is made: a colour request the session's video cannot
    // serve is refused with nothing to unwind. Every requested monitor counts,
    // including one a closest fit would later leave out.
    admit_served_colour(&specs, video, codec)?;
    let before = crate::display_truth::RestoreCheck::capture();
    let (specs, (lease, displays)) = match create_virtual_displays(&specs, desk) {
        Ok(created) => (specs, created),
        Err(exact) => {
            let Some(alternative) = alternative_after_failed_exact(&exact, &specs) else {
                return Err(exact);
            };
            // The failed set's owner has exited; only a desktop proved back
            // as it was may be asked for a second set (ADR 0009, amendment
            // 2026-12-06, 3).
            match before.map(crate::display_truth::RestoreCheck::verify) {
                Some(Ok(())) => {}
                Some(Err(rollback)) => {
                    tracing::warn!(
                        target: arcen_telemetry::names::target::MEDIA,
                        %exact,
                        %rollback,
                        "Match My Layout refused: the failed displays were not proved gone, so no smaller layout is tried"
                    );
                    return Err(exact);
                }
                None => return Err(exact),
            }
            tracing::warn!(
                target: arcen_telemetry::names::target::MEDIA,
                %exact,
                requested = specs.len(),
                shown = alternative.len(),
                "Match My Layout could not be served whole; serving the closest fit, which the Deck names"
            );
            let created = create_virtual_displays(&alternative, desk).map_err(|again| {
                MacOsMultiMonitorError::Arrangement(format!(
                    "{exact}; the closest fit of {} display(s) failed too: {again}",
                    alternative.len()
                ))
            })?;
            (alternative, created)
        }
    };
    let plan =
        plan_from_virtual_displays(&specs, &displays, offer, carrier, video, codec, cursor_mode)?;
    Ok(Some((plan, lease)))
}

/// The one smaller set of displays to try after the exact set could not be
/// created (ADR 0009, amendment 2026-12-06): the shared closest fit
/// ([`arcen_outputs::closest_fit::closest_fit`]) without the display
/// `WindowServer` refused when the failure names one, else the Deck's
/// primary alone, since an unattributed creation or arrangement failure
/// says nothing about which display caused it. `None` when no smaller set
/// may be tried: a failure that is not the displays' (a request, a
/// placement), an HDR proof that failed (never fitted), a failure on the
/// primary, or a layout of one display.
fn alternative_after_failed_exact(
    exact: &MacOsMultiMonitorError,
    specs: &[PlannedVirtualMonitor],
) -> Option<Vec<PlannedVirtualMonitor>> {
    if specs.len() < 2 {
        return None;
    }
    // `planned_virtual_specs` puts the primary first (`RosterOrder::PrimaryFirst`).
    let refused = match exact {
        MacOsMultiMonitorError::VirtualDisplay {
            client_display_id, ..
        } => Some(specs.iter().position(|spec| {
            spec.requested_wire.client_display_id.as_str() == client_display_id
        })?),
        MacOsMultiMonitorError::Arrangement(_) => None,
        _ => return None,
    };
    let pairs =
        arcen_outputs::closest_fit::closest_fit(specs.len(), 0, specs.len(), |monitor, _| {
            refused.map_or(monitor == 0, |refused| monitor != refused)
        })?;
    let mut shown: Vec<usize> = pairs.iter().map(|pair| pair.monitor).collect();
    shown.sort_unstable();
    Some(
        shown
            .into_iter()
            .map(|index| specs[index].clone())
            .collect(),
    )
}

/// Serves a Match My Layout request on `main`, the session's own display,
/// with no display of the Pier's own: a locked session's lock screen, where a
/// display made now could not be removed until the unlock (shared
/// `console_session::lock_screen_sign_in`). The Deck's primary monitor is
/// applied on `main` at that display's own size; every other requested
/// monitor is omitted, which the Deck reports as a partial layout.
///
/// # Errors
///
/// Returns [`MacOsMultiMonitorError`] when the request was sent without an
/// offer, exceeds it, or cannot produce valid applied topology, media or
/// region-input metadata.
pub fn admit_on_existing_display(
    offer: Option<&AuthMultiMonitorOfferMsg>,
    request: Option<&AuthMultiMonitorRequestMsg>,
    video: ServedVideo,
    codec: crate::encode::EncoderCodec,
    monitor_fps: &dyn Fn(&str) -> u32,
    main: DisplaySnapshot,
    cursor_mode: CursorMode,
) -> Result<Option<MacOsMultiMonitorPlan>, MacOsMultiMonitorError> {
    let Some(request) = request else {
        return Ok(None);
    };
    let Some(offer) = offer else {
        return Err(MacOsMultiMonitorError::NotAdvertised);
    };
    let carrier = validate_request(offer, request)?;
    let mut specs = planned_virtual_specs(request, monitor_fps, false, true)?;
    // The primary comes first (`RosterOrder::PrimaryFirst`).
    specs.truncate(1);
    let width = u32::try_from(main.pixel_width)
        .map_err(|_| MacOsMultiMonitorError::CoordinateOverflow("display width"))?;
    let height = u32::try_from(main.pixel_height)
        .map_err(|_| MacOsMultiMonitorError::CoordinateOverflow("display height"))?;
    for spec in &mut specs {
        spec.requested_wire.width_px = width;
        spec.requested_wire.height_px = height;
        spec.layout_rect = arcen_media::LayoutRect::new(0, 0, width, height)?;
    }
    plan_from_displays(
        &specs,
        &[main],
        offer,
        carrier,
        video,
        codec,
        TopologyBackendKindMsg::PhysicalOutputs,
        cursor_mode,
    )
    .map(Some)
}

/// The shared negotiation against the offer this handshake sent
/// ([`arcen_media::negotiate_regions`]), before any display is created or
/// planned. The virtual displays keep this Pier's own primary-first order.
fn validate_request(
    offer: &AuthMultiMonitorOfferMsg,
    request: &AuthMultiMonitorRequestMsg,
) -> Result<MultiMonitorCarrierMsg, MacOsMultiMonitorError> {
    arcen_media::negotiate_regions(offer, request, &OFFERED_CARRIERS)
        .map(|negotiated| *negotiated.carrier())
        .map_err(|failure| match failure {
            arcen_media::NegotiationFailure::Offer(error)
            | arcen_media::NegotiationFailure::Carrier(error) => {
                MacOsMultiMonitorError::Offer(error)
            }
            arcen_media::NegotiationFailure::Request(error) => {
                MacOsMultiMonitorError::InvalidMedia(error)
            }
        })
}

#[derive(Debug, Clone, PartialEq)]
struct PlannedVirtualMonitor {
    requested_wire: RequestedMonitorDescriptorMsg,
    requested_monitor: arcen_media::RequestedMonitor,
    session_monitor_id: arcen_media::SessionMonitorId,
    layout_rect: arcen_media::LayoutRect,
    /// The Deck monitor's own logical rectangle, in its points: kept for
    /// what it was asked, not where its display is placed.
    #[cfg_attr(not(test), allow(dead_code))]
    raw_layout_rect: arcen_media::LayoutRect,
    panel: crate::virtual_display::VirtualPanel,
    identity: crate::virtual_display::PanelIdentity,
    refresh_hz: u32,
    fps: u32,
}

#[cfg(test)]
impl PlannedVirtualMonitor {
    const fn raw_x(&self) -> i32 {
        self.raw_layout_rect.x
    }

    const fn raw_y(&self) -> i32 {
        self.raw_layout_rect.y
    }
}

fn planned_virtual_specs(
    request: &AuthMultiMonitorRequestMsg,
    monitor_fps: &dyn Fn(&str) -> u32,
    pq_requested: bool,
    force_sdr_panel: bool,
) -> Result<Vec<PlannedVirtualMonitor>, MacOsMultiMonitorError> {
    let display_set = NEXT_VIRTUAL_DISPLAY_SET.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let wire = request.requested_topology().monitors();
    let requested = arcen_media::RequestedMonitorTopology::try_from(request.requested_topology())
        .map_err(MacOsMultiMonitorError::InvalidMedia)?;
    // The Deck's primary first, numbered in that order; signed pixel places
    // walked from it, and each monitor's own logical origin for the child.
    let geometry = arcen_outputs::virtual_topology::place_virtual_roster(
        &requested,
        arcen_outputs::virtual_topology::RosterOrder::PrimaryFirst,
    )?;
    geometry
        .rows
        .into_iter()
        .map(|row| {
            let (Some(requested_wire), Some(requested_monitor)) = (
                wire.get(row.roster_index),
                requested.monitors().get(row.roster_index),
            ) else {
                return Err(MacOsMultiMonitorError::Arrangement(format!(
                    "placed monitor {} is not in the request",
                    row.roster_index
                )));
            };
            if !SUPPORTED_ROTATIONS.contains(&requested_wire.rotation) {
                return Err(MacOsMultiMonitorError::UnsupportedRotation {
                    client_display_id: requested_wire.client_display_id.as_str().to_owned(),
                    rotation: requested_wire.rotation,
                });
            }
            let panel = virtual_panel_for(pq_requested, force_sdr_panel, requested_wire);
            let fps = monitor_fps(requested_wire.client_display_id.as_str()).max(1);
            Ok(PlannedVirtualMonitor {
                requested_wire: requested_wire.clone(),
                requested_monitor: requested_monitor.clone(),
                session_monitor_id: row.session_monitor_id,
                layout_rect: row.signed_rect,
                raw_layout_rect: row.logical_rect,
                panel,
                identity: panel_identity(requested_wire, display_set),
                refresh_hz: arcen_outputs::virtual_topology::arranged_hz(
                    fps,
                    Some(requested_wire.refresh_hz),
                    crate::session::ARRANGED_CADENCE,
                ),
                fps,
            })
        })
        .collect()
}

fn virtual_panel_for(
    pq_requested: bool,
    force_sdr_panel: bool,
    monitor: &RequestedMonitorDescriptorMsg,
) -> crate::virtual_display::VirtualPanel {
    let client_hdr = monitor
        .color
        .as_ref()
        .map(arcen_media::display_color::DisplayColor::from_msg)
        .is_some_and(arcen_media::display_color::DisplayColor::is_hdr);
    if pq_requested && !force_sdr_panel && client_hdr {
        crate::virtual_display::VirtualPanel::Hdr
    } else {
        crate::virtual_display::VirtualPanel::Sdr
    }
}

fn virtual_serial(display_id: &ClientDisplayId, display_set: u32) -> u32 {
    let mut hash = 0x811C_9DC5_u32;
    for byte in display_id.as_str().as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    0x4100_0000 | ((display_set & 0x0000_0FFF) << 16) | (hash & 0x0000_FFFF)
}

fn panel_identity(
    monitor: &RequestedMonitorDescriptorMsg,
    display_set: u32,
) -> crate::virtual_display::PanelIdentity {
    let facts = arcen_outputs::virtual_topology::panel_facts(
        arcen_outputs::virtual_topology::PanelInput {
            name: &monitor.name,
            width_mm: monitor.width_mm,
            height_mm: monitor.height_mm,
            scale: monitor.scale,
            color: monitor
                .color
                .as_ref()
                .map(arcen_media::display_color::DisplayColor::from_msg),
        },
        (monitor.width_px, monitor.height_px),
    );
    crate::virtual_display::PanelIdentity {
        size_mm: facts.size_mm,
        name: facts.name,
        color: facts.color,
        serial: virtual_serial(&monitor.client_display_id, display_set),
    }
}

fn create_virtual_displays(
    specs: &[PlannedVirtualMonitor],
    desk: arcen_session::console_session::attached_desk::DeskDisplays,
) -> Result<(MacOsVirtualDisplays, Vec<DisplaySnapshot>), MacOsMultiMonitorError> {
    let requests = specs
        .iter()
        .map(|spec| crate::virtual_display::VirtualDisplayChildRequest {
            width: spec.requested_wire.width_px,
            height: spec.requested_wire.height_px,
            refresh_hz: f64::from(spec.refresh_hz),
            hdr: spec.panel == crate::virtual_display::VirtualPanel::Hdr,
            size_mm: spec.identity.size_mm,
            name: spec.identity.name.clone(),
            serial: spec.identity.serial,
            // The places the hello publishes: the displays are made at 1x
            // (no HiDPI backing), so their points are their pixels and the
            // walked pixel places are an arrangement WindowServer can keep
            // as asked. A Deck monitor's own logical origin, in its own
            // points, would overlap a scaled neighbour.
            x: spec.layout_rect.x,
            y: spec.layout_rect.y,
        })
        .collect::<Vec<_>>();
    let (child, child_displays) = crate::virtual_display::VirtualDisplayChild::start(&requests)
        .map_err(|failure| {
            tracing::warn!(
                target: arcen_telemetry::names::target::MEDIA,
                %failure,
                "virtual display child failed"
            );
            child_failure_error(failure, specs)
        })?;
    let mut displays = join_child_displays(specs, &child_displays)?;
    std::thread::sleep(std::time::Duration::from_millis(1500));
    // A saved mirror set WindowServer applied after the child's own check
    // (#842): taken out again before the layout is proved, or refused by
    // name instead of as a layout not read back as planned.
    for display in &displays {
        crate::display_mirror::keep_extended(display.display_id)
            .map_err(MacOsMultiMonitorError::DisplayMirrored)?;
    }
    // The Deck's primary becomes the main display and the desk's displays
    // mirror it (#843, shared `attached_desk`): only planned here, and
    // arranged once the attachment is recorded (shared `ATTACH_STEPS`).
    let desk_arrangement = specs
        .iter()
        .zip(&displays)
        .find(|(spec, _)| spec.requested_wire.is_primary)
        .and_then(|(_, primary)| {
            crate::attached_desk::lead_private_desk(desk, primary.display_id);
            let session = displays
                .iter()
                .map(|display| display.display_id)
                .collect::<Vec<_>>();
            crate::attached_desk::DeskArrangement::apply(desk, primary.display_id, &session)
                .unwrap_or_else(|reason| {
                    tracing::error!(
                        target: arcen_telemetry::names::target::MEDIA,
                        %reason,
                        desk = desk.token(),
                        "the Deck's primary display could not be made the main display; the desk \
                         was put back as it was"
                    );
                    None
                })
        });
    // The desk is not arranged before the hello, so the proof claims no
    // main display; the arrangement's own read-back proves it (A1-03).
    let claims_main = false;
    let deadline = std::time::Instant::now() + LAYOUT_PROOF_DEADLINE;
    loop {
        let readings = displays
            .iter()
            .map(|display| OwnedReading::read(display.display_id))
            .collect::<Vec<_>>();
        match prove_owned_layout(specs, &mut displays, &readings, claims_main) {
            Ok(()) => break,
            Err(reason) if std::time::Instant::now() < deadline => {
                let _ = reason;
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            Err(reason) => {
                tracing::warn!(
                    target: arcen_telemetry::names::target::MEDIA,
                    %reason,
                    "Match My Layout refused: the displays were not read back as planned"
                );
                return Err(MacOsMultiMonitorError::Arrangement(format!(
                    "the virtual displays were not read back as planned: {reason}"
                )));
            }
        }
    }
    for (spec, display) in specs.iter().zip(&displays) {
        if spec.panel == crate::virtual_display::VirtualPanel::Hdr
            && !crate::displays::potential_headroom(display.display_id)
                .is_some_and(|headroom| headroom > 1.0)
        {
            return Err(MacOsMultiMonitorError::HdrNotProven {
                client_display_id: spec.requested_wire.client_display_id.as_str().to_owned(),
                display_id: display.display_id,
            });
        }
    }
    Ok((
        MacOsVirtualDisplays {
            desk: desk_arrangement,
            _child: child,
            len: displays.len(),
        },
        displays,
    ))
}

/// How long after the settle the displays may take to read back as planned.
const LAYOUT_PROOF_DEADLINE: std::time::Duration = std::time::Duration::from_secs(3);

/// What `CoreGraphics` reports for one display the session owns.
#[derive(Debug, Clone, Copy, PartialEq)]
struct OwnedReading {
    display_id: u32,
    /// Its place and extent in points, when it is active.
    point_bounds: Option<(f64, f64, f64, f64)>,
    /// Its current mode's pixel size.
    mode_pixels: Option<(u32, u32)>,
    /// Whether it is the main display.
    main: bool,
}

impl OwnedReading {
    fn read(display_id: u32) -> Self {
        Self {
            display_id,
            point_bounds: crate::displays::point_bounds(display_id),
            mode_pixels: crate::display_truth::mode_pixels(display_id),
            main: crate::attached_desk::is_main(display_id),
        }
    }
}

/// A point coordinate that is a whole number, as a placement on 1x displays
/// is; anything else cannot be compared with a pixel place.
#[allow(clippy::cast_possible_truncation)] // bounded to ±1e12 before the cast
fn whole_points(value: f64) -> Option<i64> {
    let rounded = value.round();
    ((value - rounded).abs() < 1e-6 && rounded.abs() < 1e12).then_some(rounded as i64)
}

/// Each owned display's current mode is its planned pixel size. Logged
/// only, never refused (#920): macOS gives a process no mode for a display
/// that came online after it started, so the long-running agent never
/// reads one for the displays it makes. The 1x bounds prove the size.
fn prove_modes(
    specs: &[PlannedVirtualMonitor],
    displays: &[DisplaySnapshot],
    readings: &[OwnedReading],
    named: &dyn Fn(u32) -> String,
) -> Result<(), String> {
    for (spec, display) in specs.iter().zip(displays.iter()) {
        let wanted = (spec.requested_wire.width_px, spec.requested_wire.height_px);
        let shown = readings
            .iter()
            .find(|reading| reading.display_id == display.display_id)
            .and_then(|reading| reading.mode_pixels);
        if shown != Some(wanted) {
            return Err(match shown {
                Some((width, height)) => format!(
                    "{} shows a {width}x{height} mode instead of {}x{}",
                    named(display.display_id),
                    wanted.0,
                    wanted.1
                ),
                None => format!("{} has no current mode", named(display.display_id)),
            });
        }
    }
    Ok(())
}

/// A difference from the plan, worded for the refusal.
fn difference_text(
    difference: &arcen_outputs::applied_topology::TopologyDifference<u32>,
    named: &dyn Fn(u32) -> String,
) -> String {
    use arcen_outputs::applied_topology::TopologyDifference;
    match difference {
        TopologyDifference::Duplicate(id) => format!("{} was read twice", named(*id)),
        TopologyDifference::Unexpected(id) => {
            format!("{} is not one of the session's", named(*id))
        }
        TopologyDifference::Missing(id) => format!("{} was not read back", named(*id)),
        TopologyDifference::Placement {
            key,
            expected,
            observed,
        } => format!(
            "{} is {}x{} at {},{} from the primary instead of {}x{} at {},{}",
            named(*key),
            observed.width,
            observed.height,
            observed.x,
            observed.y,
            expected.width,
            expected.height,
            expected.x,
            expected.y
        ),
        TopologyDifference::Primary { key, expected, .. } => {
            if *expected {
                format!("{} is not the main display", named(*key))
            } else {
                format!(
                    "{} is the main display instead of the Deck's primary",
                    named(*key)
                )
            }
        }
        TopologyDifference::Unproven { key: Some(id), .. } => {
            format!("{}'s place could not be read", named(*id))
        }
        other => format!("{other:?}"),
    }
}

/// Whether the displays the session owns are where the hello will say they
/// are, read back from `CoreGraphics` (#629): each owned display active, at
/// its planned extent in points (the displays are 1x; its current mode is
/// only logged, #920), and placed relative to the Deck's primary exactly as
/// planned.
/// The plan is the shared comparison's
/// ([`arcen_outputs::applied_topology::compare_applied_topology`]), keyed by
/// the display ids the child returned, in points with the primary's measured
/// origin as the one common translation; the displays are 1x, so a planned
/// pixel place is a point place. Displays the session does not own (the
/// Mac's own) are outside this reading. With `claims_main` (the desk was
/// arranged around the Deck, #843) the Deck's primary must be the main
/// display and no other owned display may be. On proof the snapshots take
/// the measured absolute origins, which input and capture use.
fn prove_owned_layout(
    specs: &[PlannedVirtualMonitor],
    displays: &mut [DisplaySnapshot],
    readings: &[OwnedReading],
    claims_main: bool,
) -> Result<(), String> {
    use arcen_outputs::applied_topology::{
        BoundsRule, DisplayPoints, Expect, Fact, ObservedRow, ObservedTopology, Placement,
        PlannedRow, PlannedTopology, RosterOrder, compare_applied_topology,
    };
    let named = |display_id: u32| {
        specs
            .iter()
            .zip(displays.iter())
            .find(|(_, display)| display.display_id == display_id)
            .map_or_else(
                || format!("display {display_id}"),
                |(spec, _)| {
                    format!(
                        "display {display_id} ({})",
                        spec.requested_wire.client_display_id.as_str()
                    )
                },
            )
    };
    if let Err(reason) = prove_modes(specs, displays, readings, &named) {
        tracing::debug!(
            target: arcen_telemetry::names::target::MEDIA,
            %reason,
            "virtual display mode not read back; not refused, the bounds decide"
        );
    }
    let expected = PlannedTopology::<u32, DisplayPoints>::new(
        specs
            .iter()
            .zip(displays.iter())
            .map(|(spec, display)| PlannedRow {
                key: display.display_id,
                placement: Expect::Equal(Placement {
                    x: spec.layout_rect.x,
                    y: spec.layout_rect.y,
                    width: spec.requested_wire.width_px,
                    height: spec.requested_wire.height_px,
                }),
                rotation: Expect::NotClaimed,
                primary: if claims_main {
                    Expect::Equal(spec.requested_wire.is_primary)
                } else {
                    Expect::NotClaimed
                },
            })
            .collect(),
        RosterOrder::ByKey,
        BoundsRule::NotClaimed,
    )
    .map_err(|error| error.to_string())?;
    let primary_index = specs
        .iter()
        .position(|spec| spec.requested_wire.is_primary)
        .ok_or_else(|| "no planned primary".to_owned())?;
    let primary_origin = readings
        .iter()
        .find(|reading| reading.display_id == displays[primary_index].display_id)
        .and_then(|reading| reading.point_bounds)
        .and_then(|(x, y, _, _)| Some((whole_points(x)?, whole_points(y)?)));
    let planned_primary = (
        i64::from(specs[primary_index].layout_rect.x),
        i64::from(specs[primary_index].layout_rect.y),
    );
    let placed = |reading: &OwnedReading| -> Option<Placement> {
        let (origin_x, origin_y) = primary_origin?;
        let (x, y, width, height) = reading.point_bounds?;
        Some(Placement {
            x: i32::try_from(whole_points(x)? - origin_x + planned_primary.0).ok()?,
            y: i32::try_from(whole_points(y)? - origin_y + planned_primary.1).ok()?,
            width: u32::try_from(whole_points(width)?).ok()?,
            height: u32::try_from(whole_points(height)?).ok()?,
        })
    };
    let observed = ObservedTopology::<u32, DisplayPoints>::new(
        readings
            .iter()
            .map(|reading| ObservedRow {
                key: reading.display_id,
                placement: placed(reading).map_or(Fact::Unreadable, Fact::Known),
                rotation: Fact::Unreadable,
                primary: Fact::Known(reading.main),
            })
            .collect(),
        Fact::Unreadable,
    );
    if let Err(diff) = compare_applied_topology(&expected, &observed) {
        return Err(difference_text(diff.first(), &named));
    }
    for display in displays.iter_mut() {
        if let Some((x, y, _, _)) = readings
            .iter()
            .find(|reading| reading.display_id == display.display_id)
            .and_then(|reading| reading.point_bounds)
        {
            display.origin_x = x;
            display.origin_y = y;
        }
    }
    Ok(())
}

/// The child's displays joined to the requests they answer, in request
/// order: exactly one display per request and no display twice, or the set
/// is refused before any region or hello is built from it. A healthy child
/// answers each request in order; this guards a faulty reply.
fn join_child_displays(
    specs: &[PlannedVirtualMonitor],
    child_displays: &[crate::virtual_display::VirtualDisplayChildSnapshot],
) -> Result<Vec<DisplaySnapshot>, MacOsMultiMonitorError> {
    if child_displays.len() != specs.len() {
        return Err(MacOsMultiMonitorError::Arrangement(format!(
            "the virtual display child returned {} display(s) for {} request(s)",
            child_displays.len(),
            specs.len()
        )));
    }
    let mut seen = std::collections::HashSet::with_capacity(child_displays.len());
    if let Some(repeated) = child_displays
        .iter()
        .find(|display| !seen.insert(display.display_id))
    {
        return Err(MacOsMultiMonitorError::Arrangement(format!(
            "the virtual display child returned display {} for two requests",
            repeated.display_id
        )));
    }
    specs
        .iter()
        .zip(child_displays)
        .map(|(spec, display)| {
            Ok(DisplaySnapshot {
                display_id: display.display_id,
                pixel_width: usize::try_from(spec.requested_wire.width_px)
                    .map_err(|_| MacOsMultiMonitorError::CoordinateOverflow("display width"))?,
                pixel_height: usize::try_from(spec.requested_wire.height_px)
                    .map_err(|_| MacOsMultiMonitorError::CoordinateOverflow("display height"))?,
                origin_x: f64::from(spec.layout_rect.x),
                origin_y: f64::from(spec.layout_rect.y),
            })
        })
        .collect()
}

/// The child's failure as this Pier's error: a display that stayed another
/// display's mirror (#842), refused and never fitted; the display
/// `WindowServer` refused, named by the Deck display its request was for
/// (the child is sent one request per spec, in spec order); or a failure of
/// the set.
fn child_failure_error(
    failure: crate::virtual_display::VirtualDisplayChildFailure,
    specs: &[PlannedVirtualMonitor],
) -> MacOsMultiMonitorError {
    if let Some(mirrored) = failure.mirrored {
        return MacOsMultiMonitorError::DisplayMirrored(mirrored.into());
    }
    match failure.request.and_then(|index| specs.get(index)) {
        Some(spec) => MacOsMultiMonitorError::VirtualDisplay {
            client_display_id: spec.requested_wire.client_display_id.as_str().to_owned(),
            detail: failure.detail,
        },
        None => MacOsMultiMonitorError::Arrangement(failure.to_string()),
    }
}

#[derive(Debug)]
struct GenericVirtualDisplays<T> {
    displays: Vec<T>,
}

fn create_virtual_displays_with<T>(
    specs: &[PlannedVirtualMonitor],
    mut create: impl FnMut(&PlannedVirtualMonitor) -> Result<(T, u32), String>,
) -> Result<(GenericVirtualDisplays<T>, Vec<DisplaySnapshot>), MacOsMultiMonitorError> {
    let mut displays = Vec::with_capacity(specs.len());
    let mut snapshots = Vec::with_capacity(specs.len());
    for spec in specs {
        let (display, display_id) =
            create(spec).map_err(|detail| MacOsMultiMonitorError::VirtualDisplay {
                client_display_id: spec.requested_wire.client_display_id.as_str().to_owned(),
                detail,
            })?;
        snapshots.push(DisplaySnapshot {
            display_id,
            pixel_width: usize::try_from(spec.requested_wire.width_px)
                .map_err(|_| MacOsMultiMonitorError::CoordinateOverflow("display width"))?,
            pixel_height: usize::try_from(spec.requested_wire.height_px)
                .map_err(|_| MacOsMultiMonitorError::CoordinateOverflow("display height"))?,
            origin_x: f64::from(spec.layout_rect.x),
            origin_y: f64::from(spec.layout_rect.y),
        });
        displays.push(display);
    }
    Ok((GenericVirtualDisplays { displays }, snapshots))
}

fn plan_from_virtual_displays(
    specs: &[PlannedVirtualMonitor],
    displays: &[DisplaySnapshot],
    offer: &AuthMultiMonitorOfferMsg,
    carrier: MultiMonitorCarrierMsg,
    video: ServedVideo,
    codec: crate::encode::EncoderCodec,
    cursor_mode: CursorMode,
) -> Result<MacOsMultiMonitorPlan, MacOsMultiMonitorError> {
    plan_from_displays(
        specs,
        displays,
        offer,
        carrier,
        video,
        codec,
        TopologyBackendKindMsg::VirtualOutputs,
        cursor_mode,
    )
}

/// The plan for `specs` laid on `displays`. `backend` is what the displays
/// are: this session's own virtual displays, or the session's existing
/// display at a lock screen, which is a physical output.
#[allow(clippy::too_many_arguments)]
fn plan_from_displays(
    specs: &[PlannedVirtualMonitor],
    displays: &[DisplaySnapshot],
    offer: &AuthMultiMonitorOfferMsg,
    carrier: MultiMonitorCarrierMsg,
    video: ServedVideo,
    codec: crate::encode::EncoderCodec,
    backend: TopologyBackendKindMsg,
    cursor_mode: CursorMode,
) -> Result<MacOsMultiMonitorPlan, MacOsMultiMonitorError> {
    if displays.len() != specs.len() {
        return Err(MacOsMultiMonitorError::Arrangement(format!(
            "{} display(s) for {} planned monitor(s)",
            displays.len(),
            specs.len()
        )));
    }
    // The shown set's signed places translated so its desktop starts at
    // (0, 0): the shared origin rule, applied to the set actually shown (a
    // closest fit or a lock screen shows fewer than were placed).
    let applied = arcen_media::apply_origin_policy(
        specs.iter().map(|spec| spec.layout_rect).collect(),
        arcen_outputs::virtual_topology::VIRTUAL_ORIGIN_POLICY,
    )?;
    let monitors = specs
        .iter()
        .zip(displays)
        .zip(applied.rects())
        .map(|((spec, display), applied)| {
            Ok(MacOsMonitorPlan {
                display: *display,
                client_display_id: spec.requested_wire.client_display_id.clone(),
                requested_monitor: spec.requested_monitor.clone(),
                session_monitor_id: spec.session_monitor_id,
                x: applied.x,
                y: applied.y,
                width_px: spec.requested_wire.width_px,
                height_px: spec.requested_wire.height_px,
                refresh_hz: spec.refresh_hz,
                is_primary: spec.requested_wire.is_primary,
                fps: spec.fps,
                quality_intent: spec.requested_wire.quality_intent,
            })
        })
        .collect::<Result<Vec<_>, MacOsMultiMonitorError>>()?;
    let media_roster = media_roster(
        &monitors
            .iter()
            .map(MediaSlot::of_monitor)
            .collect::<Vec<_>>(),
        arcen_media::TopologyGeneration::FIRST,
        video.plan,
        codec,
    )?;
    // Each display against the plan it will actually be served, never the
    // session's plan or the first display's.
    let reasons = served_colour(
        monitors.iter().map(|monitor| ColourAsk {
            session_monitor_id: monitor.session_monitor_id,
            intent: monitor.quality_intent,
        }),
        &media_roster,
        video,
        codec,
    )?;
    let applied_regions = region_sets(&monitors, arcen_media::TopologyGeneration::FIRST)?.1;
    let server_capability = server_capability(
        offer,
        carrier,
        arcen_media::TopologyGeneration::FIRST,
        &monitors,
        &media_roster,
        &AppliedFacts {
            video: video.plan,
            reasons: &reasons,
            cursor_mode,
        },
        backend,
    )?;
    let bounds = desktop_bounds(&monitors)?;
    Ok(MacOsMultiMonitorPlan {
        generation: arcen_media::TopologyGeneration::FIRST,
        carrier,
        monitors,
        media_roster,
        server_capability,
        cursor_mode,
        desktop_x: bounds.x,
        desktop_y: bounds.y,
        desktop_width_px: bounds.width,
        desktop_height_px: bounds.height,
        applied_regions,
    })
}

/// What a monitor's media plan is made from.
#[derive(Clone, Copy)]
struct MediaSlot {
    session_monitor_id: arcen_media::SessionMonitorId,
    width_px: u32,
    height_px: u32,
    fps: u32,
}

impl MediaSlot {
    fn of_monitor(monitor: &MacOsMonitorPlan) -> Self {
        Self {
            session_monitor_id: monitor.session_monitor_id,
            width_px: monitor.width_px,
            height_px: monitor.height_px,
            fps: monitor.fps,
        }
    }

    fn of_spec(spec: &PlannedVirtualMonitor) -> Self {
        Self {
            session_monitor_id: spec.session_monitor_id,
            width_px: spec.requested_wire.width_px,
            height_px: spec.requested_wire.height_px,
            fps: spec.fps,
        }
    }
}

/// One requested monitor's colour request.
struct ColourAsk {
    session_monitor_id: arcen_media::SessionMonitorId,
    intent: MonitorQualityIntentMsg,
}

/// What the applied descriptors state besides geometry and each display's own
/// media plan.
struct AppliedFacts<'a> {
    video: arcen_media::session_plan::ResolvedVideoPlan,
    reasons: &'a [arcen_outputs::RegionReason],
    cursor_mode: CursorMode,
}

/// Refuses, before any display is made, a requested layout whose colour the
/// session's video cannot serve ([`served_colour`]). It reads every
/// requested monitor, a superset of whatever is later shown (a closest fit,
/// or a lock screen's primary alone), so a layout that passes here cannot be
/// refused by the final check on the same video.
fn admit_served_colour(
    specs: &[PlannedVirtualMonitor],
    video: ServedVideo,
    codec: crate::encode::EncoderCodec,
) -> Result<(), MacOsMultiMonitorError> {
    let roster = media_roster(
        &specs.iter().map(MediaSlot::of_spec).collect::<Vec<_>>(),
        arcen_media::TopologyGeneration::FIRST,
        video.plan,
        codec,
    )?;
    served_colour(
        specs.iter().map(|spec| ColourAsk {
            session_monitor_id: spec.session_monitor_id,
            intent: spec.requested_wire.quality_intent,
        }),
        &roster,
        video,
        codec,
    )
    .map(|_| ())
}

/// Checks each monitor's own colour request against the media plan it is
/// served, by the shared rule ([`arcen_media::admit_served_region_chroma`]),
/// and returns the reasons the applied descriptors publish.
///
/// One video plan serves every monitor of a macOS session, so a monitor that
/// requires 4:4:4 in a session served 4:2:0 cannot be satisfied: the whole
/// request is refused, naming that monitor by its session id. The preset's
/// own marks are dropped only on evidence that the Deck's 4:4:4 preset was
/// served as another contract (shared
/// [`arcen_media::preset_served_quality_intent`]: a 4:4:4 request and a
/// visibly degraded plan); a plan degraded for an unrelated reason, or an
/// Auto or Speed session, keeps every display's requirement.
fn served_colour(
    asks: impl IntoIterator<Item = ColourAsk>,
    roster: &arcen_media::RegionMediaRoster,
    video: ServedVideo,
    codec: crate::encode::EncoderCodec,
) -> Result<Vec<arcen_outputs::RegionReason>, MacOsMultiMonitorError> {
    let contract = video_configuration(video.plan, codec);
    let mut reasons = Vec::new();
    for ask in asks {
        let served =
            roster
                .plan(ask.session_monitor_id)
                .ok_or(MacOsMultiMonitorError::MissingMediaPlan(
                    ask.session_monitor_id,
                ))?;
        let intent = arcen_media::preset_served_quality_intent(
            ask.intent,
            video.requested_chroma,
            contract.chroma,
            video.plan.degraded.is_some(),
        );
        let admitted = arcen_media::admit_served_region_chroma(
            intent,
            contract.chroma,
            contract.bit_depth,
            served,
        )
        .map_err(MacOsMultiMonitorError::ServedColour)?;
        if let Some(refusal) = admitted.refusal {
            reasons.push(arcen_outputs::RegionReason {
                session_monitor_id: ask.session_monitor_id,
                reason: refusal.token(),
                degraded: false,
            });
        }
    }
    Ok(reasons)
}

fn media_roster(
    slots: &[MediaSlot],
    generation: arcen_media::TopologyGeneration,
    video: arcen_media::session_plan::ResolvedVideoPlan,
    codec: crate::encode::EncoderCodec,
) -> Result<arcen_media::RegionMediaRoster, MacOsMultiMonitorError> {
    let epoch = arcen_media::MediaStreamEpoch::new(generation.get())?;
    let plans = slots
        .iter()
        .map(|slot| {
            let fps = slot.fps;
            let bitrate_budget = encoder_bitrate_budget(slot.width_px, slot.height_px, codec, fps)?;
            arcen_media::RegionMediaPlan::new(
                slot.session_monitor_id,
                epoch,
                arcen_media::video::EncoderBackend::VideoToolbox,
                video_configuration(video, codec),
                slot.width_px,
                slot.height_px,
                fps,
                bitrate_budget,
            )
            .map_err(MacOsMultiMonitorError::InvalidMedia)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(arcen_media::RegionMediaRoster::new(plans)?)
}

fn video_configuration(
    plan: arcen_media::session_plan::ResolvedVideoPlan,
    codec: crate::encode::EncoderCodec,
) -> arcen_media::VideoConfiguration {
    arcen_media::VideoConfiguration {
        codec: match codec {
            crate::encode::EncoderCodec::H264 => arcen_media::VideoCodec::H264,
            crate::encode::EncoderCodec::Hevc => arcen_media::VideoCodec::H265,
        },
        chroma: match plan.chroma {
            arcen_media::session_plan::PlanChroma::Yuv420 => arcen_media::ChromaSubsampling::Yuv420,
            arcen_media::session_plan::PlanChroma::Yuv444 => arcen_media::ChromaSubsampling::Yuv444,
        },
        bit_depth: match plan.bit_depth {
            arcen_media::session_plan::PlanBitDepth::Eight => arcen_media::BitDepth::Eight,
            arcen_media::session_plan::PlanBitDepth::Ten => arcen_media::BitDepth::Ten,
        },
        range: match plan.range {
            "full" => arcen_media::ColorRange::Full,
            _ => arcen_media::ColorRange::Limited,
        },
        matrix: match plan.matrix {
            "bt2020-ncl" | "bt2020" => arcen_media::ColorMatrix::Bt2020Ncl,
            _ => arcen_media::ColorMatrix::Bt709,
        },
        primaries: match plan.primaries {
            "bt2020" => arcen_media::ColorPrimaries::Bt2020,
            "display-p3" => arcen_media::ColorPrimaries::DisplayP3,
            _ => arcen_media::ColorPrimaries::Bt709,
        },
        transfer: match plan.transfer {
            "pq" => arcen_media::TransferCharacteristics::Pq,
            "hlg" => arcen_media::TransferCharacteristics::Hlg,
            "srgb" => arcen_media::TransferCharacteristics::Srgb,
            _ => arcen_media::TransferCharacteristics::Bt709,
        },
    }
}

fn encoder_bitrate_budget(
    width: u32,
    height: u32,
    codec: crate::encode::EncoderCodec,
    fps: u32,
) -> Result<arcen_media::BitrateBudgetKbps, MacOsMultiMonitorError> {
    let width = i32::try_from(width)
        .map_err(|_| MacOsMultiMonitorError::CoordinateOverflow("media width"))?;
    let height = i32::try_from(height)
        .map_err(|_| MacOsMultiMonitorError::CoordinateOverflow("media height"))?;
    let kbps = u32::try_from(
        crate::encode::EncoderConfig::realtime(width, height, codec, fps).bitrate_bps / 1_000,
    )
    .map_err(|_| MacOsMultiMonitorError::CoordinateOverflow("media bitrate"))?;
    arcen_media::BitrateBudgetKbps::new(kbps).map_err(MacOsMultiMonitorError::InvalidMedia)
}

fn desktop_bounds(
    monitors: &[MacOsMonitorPlan],
) -> Result<arcen_media::LayoutBounds, MacOsMultiMonitorError> {
    let rects = monitors
        .iter()
        .map(|monitor| {
            arcen_media::LayoutRect::new(monitor.x, monitor.y, monitor.width_px, monitor.height_px)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(arcen_media::LayoutBounds::from_rects(&rects)?)
}

fn server_capability(
    offer: &AuthMultiMonitorOfferMsg,
    carrier: MultiMonitorCarrierMsg,
    generation: arcen_media::TopologyGeneration,
    monitors: &[MacOsMonitorPlan],
    media_roster: &arcen_media::RegionMediaRoster,
    facts: &AppliedFacts<'_>,
    backend: TopologyBackendKindMsg,
) -> Result<ServerMultiMonitorMsg, MacOsMultiMonitorError> {
    let bounds = desktop_bounds(monitors)?;
    let descriptors = applied_descriptors(monitors, media_roster, facts)?;
    let applied = AppliedMonitorTopologyMsg::new(
        generation.get(),
        bounds.x,
        bounds.y,
        bounds.width,
        bounds.height,
        0,
        0,
        carrier,
        descriptors,
    )?;
    Ok(ServerMultiMonitorMsg::new(
        offer.max_monitors(),
        offer.supported_rotations().to_vec(),
        true,
        backend,
        OFFERED_CARRIERS.to_vec(),
        Some(applied),
    )?)
}

fn applied_descriptors(
    monitors: &[MacOsMonitorPlan],
    media_roster: &arcen_media::RegionMediaRoster,
    facts: &AppliedFacts<'_>,
) -> Result<Vec<AppliedMonitorDescriptorMsg>, MacOsMultiMonitorError> {
    monitors
        .iter()
        .map(|monitor| applied_descriptor(monitor, media_roster, facts))
        .collect()
}

/// One display's applied descriptor, stating the plan that display is served:
/// its own chroma and codec, its own reason (shared
/// `arcen_outputs::published_region_reason`), and the cursor this session
/// settled. The encoder class stays empty, "unknown": no encoder exists for
/// the display at the hello, and the `encoded stream truth` line is where a
/// class is measured, so none is claimed here.
fn applied_descriptor(
    monitor: &MacOsMonitorPlan,
    media_roster: &arcen_media::RegionMediaRoster,
    facts: &AppliedFacts<'_>,
) -> Result<AppliedMonitorDescriptorMsg, MacOsMultiMonitorError> {
    let media = media_roster.plan(monitor.session_monitor_id).ok_or(
        MacOsMultiMonitorError::MissingMediaPlan(monitor.session_monitor_id),
    )?;
    let session_degradation = facts
        .video
        .degraded
        .map(|reason| format!("{reason:?}").to_ascii_lowercase());
    let (degraded, degradation_reason) = arcen_outputs::published_region_reason(
        session_degradation.as_deref(),
        facts.reasons,
        monitor.session_monitor_id,
    );
    Ok(AppliedMonitorDescriptorMsg {
        client_display_id: monitor.client_display_id.clone(),
        session_monitor_id: monitor.session_monitor_id.get(),
        x: monitor.x,
        y: monitor.y,
        width_px: monitor.width_px,
        height_px: monitor.height_px,
        refresh_hz: monitor.refresh_hz,
        rotation: monitor.requested_monitor.monitor().rotation.into(),
        is_primary: monitor.is_primary,
        media_plan: AppliedMonitorMediaPlanMsg {
            stream_epoch: media.stream_epoch.get(),
            encoder_backend: "videotoolbox".to_owned(),
            encoder_class: String::new(),
            codec: media.video.codec.token().to_owned(),
            chroma: media.video.chroma.token().to_owned(),
            width_px: media.width,
            height_px: media.height,
            fps: media.fps,
            bitrate_kbps: media.applied_bitrate_kbps(),
            cursor_mode: facts.cursor_mode,
            degraded,
            degradation_reason: degradation_reason.to_owned(),
        },
    })
}

fn region_sets(
    monitors: &[MacOsMonitorPlan],
    generation: arcen_media::TopologyGeneration,
) -> Result<(arcen_media::RegionSet, arcen_media::AppliedRegionSet), MacOsMultiMonitorError> {
    let generation = arcen_media::RegionGeneration::new(generation.get())?;
    let placements = monitors
        .iter()
        .map(|monitor| {
            Ok(arcen_media::RegionPlacement {
                region_id: arcen_media::RegionId::new(u32::from(monitor.session_monitor_id.get()))?,
                output: arcen_media::OutputIdentity::new(format!(
                    "macos-virtual-display:{}",
                    monitor.display.display_id
                ))?,
                logical_rect: arcen_media::logical_rect_from_layout(
                    monitor.requested_monitor.logical_arrangement_rect()?,
                )?,
                stream_size: arcen_media::PhysicalSize::new(monitor.width_px, monitor.height_px)?,
                scale: arcen_media::scale120_from_scale(monitor.requested_monitor.monitor().scale)?,
                rotation: monitor.requested_monitor.monitor().rotation,
                primary: monitor.is_primary,
                applied_rect: arcen_media::AppliedRect::new(
                    arcen_media::AppliedPoint::new(i64::from(monitor.x), i64::from(monitor.y)),
                    arcen_media::AppliedSize::new(monitor.width_px, monitor.height_px)?,
                )?,
            })
        })
        .collect::<Result<Vec<_>, MacOsMultiMonitorError>>()?;
    Ok(arcen_media::build_region_sets(
        generation,
        arcen_media::TransformConvention::AlreadyCompositorOriented,
        &placements,
    )?)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
pub(crate) mod tests {
    use super::*;

    fn requested_at(
        id: &str,
        legacy: u32,
        primary: bool,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> RequestedMonitorDescriptorMsg {
        RequestedMonitorDescriptorMsg {
            client_display_id: ClientDisplayId::new(id).expect("display id"),
            client_monitor_id: legacy,
            x,
            y,
            width_px: width,
            height_px: height,
            logical_width: width,
            logical_height: height,
            scale: 1.0,
            refresh_hz: 60,
            rotation: RotationMsg::Degrees0,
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
            quality_intent: arcen_protocol::messages::MonitorQualityIntentMsg::HostDefault,
        }
    }

    /// A plan served as the request asked for it: the fixture requested the
    /// chroma it got, so nothing here is a downgraded preset.
    fn served(plan: arcen_media::session_plan::ResolvedVideoPlan) -> ServedVideo {
        ServedVideo {
            plan,
            requested_chroma: match plan.chroma {
                arcen_media::session_plan::PlanChroma::Yuv420 => {
                    arcen_media::ChromaSubsampling::Yuv420
                }
                arcen_media::session_plan::PlanChroma::Yuv444 => {
                    arcen_media::ChromaSubsampling::Yuv444
                }
            },
        }
    }

    /// The test fixtures state a local cursor unless a test says otherwise.
    fn plan_from_virtual_displays(
        specs: &[PlannedVirtualMonitor],
        displays: &[DisplaySnapshot],
        offer: &AuthMultiMonitorOfferMsg,
        carrier: MultiMonitorCarrierMsg,
        video: arcen_media::session_plan::ResolvedVideoPlan,
        codec: crate::encode::EncoderCodec,
    ) -> Result<MacOsMultiMonitorPlan, MacOsMultiMonitorError> {
        super::plan_from_virtual_displays(
            specs,
            displays,
            offer,
            carrier,
            served(video),
            codec,
            CursorMode::Local,
        )
    }

    fn admit_on_existing_display(
        offer: Option<&AuthMultiMonitorOfferMsg>,
        request: Option<&AuthMultiMonitorRequestMsg>,
        video: arcen_media::session_plan::ResolvedVideoPlan,
        codec: crate::encode::EncoderCodec,
        monitor_fps: &dyn Fn(&str) -> u32,
        main: DisplaySnapshot,
    ) -> Result<Option<MacOsMultiMonitorPlan>, MacOsMultiMonitorError> {
        super::admit_on_existing_display(
            offer,
            request,
            served(video),
            codec,
            monitor_fps,
            main,
            CursorMode::Local,
        )
    }

    fn request(monitors: Vec<RequestedMonitorDescriptorMsg>) -> AuthMultiMonitorRequestMsg {
        let topology =
            arcen_protocol::messages::RequestedMonitorTopologyMsg::new(monitors).expect("topology");
        AuthMultiMonitorRequestMsg::new(topology, OFFERED_CARRIERS.to_vec()).expect("request")
    }

    fn offer(max: u8) -> AuthMultiMonitorOfferMsg {
        AuthMultiMonitorOfferMsg::new(max, SUPPORTED_ROTATIONS.to_vec(), OFFERED_CARRIERS.to_vec())
            .expect("offer")
    }

    pub(crate) fn two_request() -> AuthMultiMonitorRequestMsg {
        request(vec![
            requested_at("secondary", 2, false, 1920, 0, 1920, 1080),
            requested_at("primary", 1, true, 0, 0, 1920, 1080),
        ])
    }

    #[test]
    fn planned_two_display_layout_is_primary_first_and_mirrors_arrangement() {
        let specs = planned_virtual_specs(&two_request(), &|_| 60, false, false).expect("specs");
        assert_eq!(specs.len(), 2);
        assert_eq!(
            specs[0].requested_wire.client_display_id.as_str(),
            "primary"
        );
        assert_eq!(specs[0].layout_rect.x, 0);
        assert_eq!(specs[1].layout_rect.x, 1920);
    }

    #[test]
    fn planned_four_display_layout_keeps_the_deck_shape() {
        let specs = planned_virtual_specs(
            &request(vec![
                requested_at("left", 2, false, -1280, 0, 1280, 1024),
                requested_at("primary", 1, true, 0, 0, 1920, 1080),
                requested_at("right", 3, false, 1920, 0, 1280, 1024),
                requested_at("above", 4, false, 0, -900, 1600, 900),
            ]),
            &|_| 30,
            false,
            false,
        )
        .expect("specs");
        assert_eq!(specs.len(), 4);
        assert_eq!(
            specs[0].requested_wire.client_display_id.as_str(),
            "primary"
        );
        assert_eq!((specs[1].layout_rect.x, specs[1].layout_rect.y), (-1280, 0));
        assert_eq!((specs[2].layout_rect.x, specs[2].layout_rect.y), (1920, 0));
        assert_eq!((specs[3].layout_rect.x, specs[3].layout_rect.y), (0, -900));
    }

    #[test]
    fn planned_offset_layout_preserves_raw_cg_origins_and_applied_bounds() {
        let specs = planned_virtual_specs(
            &request(vec![
                requested_at("primary", 2, true, 0, 0, 2560, 1440),
                requested_at("built-in", 1, false, -1800, 832, 1800, 1130),
            ]),
            &|_| 60,
            false,
            false,
        )
        .expect("specs");
        assert_eq!(specs[0].raw_x(), 0);
        assert_eq!(specs[0].raw_y(), 0);
        assert_eq!(specs[1].raw_x(), -1800);
        assert_eq!(specs[1].raw_y(), 832);

        let displays = specs
            .iter()
            .map(|spec| DisplaySnapshot {
                display_id: u32::from(spec.session_monitor_id.get()),
                pixel_width: spec.requested_wire.width_px as usize,
                pixel_height: spec.requested_wire.height_px as usize,
                origin_x: f64::from(spec.raw_x()),
                origin_y: f64::from(spec.raw_y()),
            })
            .collect::<Vec<_>>();
        let plan = plan_from_virtual_displays(
            &specs,
            &displays,
            &offer(2),
            MultiMonitorCarrierMsg::MuxedReliableStream,
            arcen_media::session_plan::ResolvedVideoPlan::standard(None),
            crate::encode::EncoderCodec::Hevc,
        )
        .expect("plan");
        assert_eq!(plan.desktop_width_px, 4360);
        assert_eq!(plan.desktop_height_px, 1962);
        assert_eq!((plan.monitors[0].x, plan.monitors[0].y), (1800, 0));
        assert_eq!((plan.monitors[1].x, plan.monitors[1].y), (0, 832));
    }

    /// A 2x Retina primary listed second, a 1x landscape monitor to its left
    /// listed first, and a 1x quarter-turned portrait monitor to its right:
    /// the placement, numbering and applied origins this Pier publishes for
    /// mixed scales and a rotation (#632 regression guard).
    fn mixed_scale_rotated_request() -> AuthMultiMonitorRequestMsg {
        let mut left = requested_at("left", 1, false, -1920, 0, 1920, 1080);
        left.name = "Left".to_owned();
        let mut retina = requested_at("retina", 2, true, 0, 0, 2880, 1800);
        retina.logical_width = 1440;
        retina.logical_height = 900;
        retina.scale = 2.0;
        retina.refresh_hz = 120;
        let mut portrait = requested_at("portrait", 3, false, 1440, -300, 1080, 1920);
        portrait.rotation = RotationMsg::Degrees90;
        request(vec![left, retina, portrait])
    }

    #[test]
    fn mixed_scales_and_a_rotation_keep_their_places_numbers_and_applied_origins() {
        let specs = planned_virtual_specs(&mixed_scale_rotated_request(), &|_| 60, false, false)
            .expect("specs");
        let rows = specs
            .iter()
            .map(|spec| {
                (
                    spec.requested_wire.client_display_id.as_str().to_owned(),
                    spec.session_monitor_id.get(),
                    spec.layout_rect,
                    spec.raw_layout_rect,
                    spec.refresh_hz,
                )
            })
            .collect::<Vec<_>>();
        let displays = specs
            .iter()
            .map(|spec| DisplaySnapshot {
                display_id: u32::from(spec.session_monitor_id.get()),
                pixel_width: spec.requested_wire.width_px as usize,
                pixel_height: spec.requested_wire.height_px as usize,
                origin_x: f64::from(spec.raw_x()),
                origin_y: f64::from(spec.raw_y()),
            })
            .collect::<Vec<_>>();
        let plan = plan_from_virtual_displays(
            &specs,
            &displays,
            &offer(4),
            MultiMonitorCarrierMsg::MuxedReliableStream,
            arcen_media::session_plan::ResolvedVideoPlan::standard(None),
            crate::encode::EncoderCodec::Hevc,
        )
        .expect("plan");
        let applied = plan
            .monitors
            .iter()
            .map(|monitor| (monitor.session_monitor_id.get(), monitor.x, monitor.y))
            .collect::<Vec<_>>();
        let rect =
            |x, y, width, height| arcen_media::LayoutRect::new(x, y, width, height).expect("rect");
        assert_eq!(
            rows,
            vec![
                (
                    "retina".to_owned(),
                    1,
                    rect(0, 0, 2880, 1800),
                    rect(0, 0, 1440, 900),
                    120
                ),
                (
                    "left".to_owned(),
                    2,
                    rect(-1920, 0, 1920, 1080),
                    rect(-1920, 0, 1920, 1080),
                    120
                ),
                (
                    "portrait".to_owned(),
                    3,
                    rect(2880, -600, 1080, 1920),
                    rect(1440, -300, 1080, 1920),
                    120
                ),
            ],
            "primary first, numbered in that order; pixel places walked from the \
             2x primary, the child's logical origins kept apart"
        );
        assert_eq!(applied, vec![(1, 1920, 600), (2, 0, 600), (3, 4800, 0)]);
        assert_eq!(
            (plan.desktop_width_px, plan.desktop_height_px),
            (5880, 2400)
        );
    }

    fn child_display(display_id: u32) -> crate::virtual_display::VirtualDisplayChildSnapshot {
        crate::virtual_display::VirtualDisplayChildSnapshot {
            display_id,
            width: 1920,
            height: 1080,
            x: 0,
            y: 0,
        }
    }

    #[test]
    fn the_child_reply_is_joined_one_display_per_request_or_refused() {
        let specs = planned_virtual_specs(&two_request(), &|_| 60, false, false).expect("specs");
        let joined =
            join_child_displays(&specs, &[child_display(7), child_display(8)]).expect("joined");
        assert_eq!(
            joined
                .iter()
                .map(|display| (display.display_id, display.origin_x))
                .collect::<Vec<_>>(),
            [(7, 0.0), (8, 1920.0)],
            "in request order, at the requested origins"
        );
        for (reply, expected) in [
            (vec![child_display(7)], "1 display(s) for 2 request(s)"),
            (
                vec![child_display(7), child_display(8), child_display(9)],
                "3 display(s) for 2 request(s)",
            ),
            (
                vec![child_display(7), child_display(7)],
                "display 7 for two requests",
            ),
        ] {
            match join_child_displays(&specs, &reply) {
                Err(MacOsMultiMonitorError::Arrangement(detail)) => {
                    assert!(detail.contains(expected), "{detail}");
                }
                other => panic!("a faulty child reply must be refused, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_plan_needs_one_display_per_planned_monitor() {
        let specs = planned_virtual_specs(&two_request(), &|_| 60, false, false).expect("specs");
        let one = [DisplaySnapshot {
            display_id: 1,
            pixel_width: 1920,
            pixel_height: 1080,
            origin_x: 0.0,
            origin_y: 0.0,
        }];
        assert!(matches!(
            plan_from_virtual_displays(
                &specs,
                &one,
                &offer(2),
                MultiMonitorCarrierMsg::MuxedReliableStream,
                arcen_media::session_plan::ResolvedVideoPlan::standard(None),
                crate::encode::EncoderCodec::Hevc,
            ),
            Err(MacOsMultiMonitorError::Arrangement(_))
        ));
    }

    /// The displays the child returned for `specs` (ids 11, 12, ...) and
    /// what `CoreGraphics` would read for each when it kept the plan,
    /// translated as a group by `shift`.
    fn owned_as_planned(
        specs: &[PlannedVirtualMonitor],
        shift: (f64, f64),
    ) -> (Vec<DisplaySnapshot>, Vec<OwnedReading>) {
        let displays = specs
            .iter()
            .enumerate()
            .map(|(index, spec)| DisplaySnapshot {
                display_id: 11 + u32::try_from(index).expect("index"),
                pixel_width: spec.requested_wire.width_px as usize,
                pixel_height: spec.requested_wire.height_px as usize,
                origin_x: f64::from(spec.layout_rect.x),
                origin_y: f64::from(spec.layout_rect.y),
            })
            .collect::<Vec<_>>();
        let readings = specs
            .iter()
            .zip(&displays)
            .map(|(spec, display)| OwnedReading {
                display_id: display.display_id,
                point_bounds: Some((
                    f64::from(spec.layout_rect.x) + shift.0,
                    f64::from(spec.layout_rect.y) + shift.1,
                    f64::from(spec.requested_wire.width_px),
                    f64::from(spec.requested_wire.height_px),
                )),
                mode_pixels: Some((spec.requested_wire.width_px, spec.requested_wire.height_px)),
                main: spec.requested_wire.is_primary,
            })
            .collect();
        (displays, readings)
    }

    #[test]
    fn a_layout_read_back_as_planned_is_proved_and_takes_the_measured_origins() {
        let specs = planned_virtual_specs(&mixed_scale_rotated_request(), &|_| 60, false, false)
            .expect("specs");
        let (mut displays, readings) = owned_as_planned(&specs, (-2_880.0, 400.0));
        assert_eq!(
            prove_owned_layout(&specs, &mut displays, &readings, true),
            Ok(()),
            "a group moved as a whole by WindowServer keeps its arrangement"
        );
        assert_eq!(
            displays
                .iter()
                .map(|display| (display.origin_x, display.origin_y))
                .collect::<Vec<_>>(),
            [(-2_880.0, 400.0), (-4_800.0, 400.0), (0.0, -200.0)],
            "input and capture take the absolute places read back"
        );
    }

    // #843: with the desk arranged around the Deck, a desk display left main
    // (the field case: the Mac's own display kept the menu bar and Dock) is
    // not the layout the hello would publish.
    #[test]
    fn an_arranged_desk_is_proved_only_with_the_decks_primary_as_main() {
        let specs = planned_virtual_specs(&mixed_scale_rotated_request(), &|_| 60, false, false)
            .expect("specs");
        let (mut displays, mut readings) = owned_as_planned(&specs, (0.0, 0.0));
        for reading in &mut readings {
            reading.main = false;
        }
        let refused = prove_owned_layout(&specs, &mut displays, &readings, true)
            .expect_err("the desk's display is main");
        assert!(
            refused.contains("(retina) is not the main display"),
            "{refused}"
        );
        // Not arranged (the arrangement failed, or the desk is left alone):
        // the main display is not claimed.
        assert_eq!(
            prove_owned_layout(&specs, &mut displays, &readings, false),
            Ok(())
        );
        readings[1].main = true;
        readings[0].main = true;
        let refused = prove_owned_layout(&specs, &mut displays, &readings, true)
            .expect_err("two main displays");
        assert!(
            refused.contains("(left) is the main display instead of the Deck's primary"),
            "{refused}"
        );
    }

    #[test]
    fn a_wrong_fact_from_coregraphics_is_never_proved() {
        let specs = planned_virtual_specs(&mixed_scale_rotated_request(), &|_| 60, false, false)
            .expect("specs");
        let refused = |change: &dyn Fn(&mut Vec<OwnedReading>)| {
            let (mut displays, mut readings) = owned_as_planned(&specs, (0.0, 0.0));
            change(&mut readings);
            prove_owned_layout(&specs, &mut displays, &readings, true).expect_err("not as planned")
        };
        assert!(
            refused(&|readings| {
                if let Some(bounds) = readings[2].point_bounds.as_mut() {
                    bounds.1 += 200.0;
                }
            })
            .contains("(portrait) is 1080x1920 at 2880,-400 from the primary instead of 1080x1920 at 2880,-600"),
            "one member moved on its own"
        );
        assert!(
            refused(&|readings| {
                if let Some(bounds) = readings[0].point_bounds.as_mut() {
                    bounds.2 = 1_440.0;
                    bounds.3 = 900.0;
                }
            })
            .contains("(retina) is 1440x900"),
            "a HiDPI extent is not the planned 1x display"
        );
        assert!(
            refused(&|readings| readings[1].point_bounds = None)
                .contains("(left)'s place could not be read")
        );
        assert!(
            refused(&|readings| {
                if let Some(bounds) = readings[1].point_bounds.as_mut() {
                    bounds.0 += 0.5;
                }
            })
            .contains("(left)'s place could not be read"),
        );
        assert!(refused(&|readings| readings[0].point_bounds = None).contains("could not be read"));
        assert!(
            refused(&|readings| {
                readings.pop();
            })
            .contains("(portrait) was not read back")
        );
        assert!(
            refused(&|readings| {
                let twin = readings[1];
                readings.push(twin);
            })
            .contains("(left) was read twice")
        );
    }

    // #920: macOS gives the long-running agent no mode for a display that
    // came online after it started; bounds read back as planned prove it.
    #[test]
    fn match_my_layout_takes_every_arranged_origin_or_none() {
        let specs = planned_virtual_specs(
            &request(vec![
                requested_at("primary", 1, true, 0, 0, 1920, 1080),
                requested_at("right", 2, false, 1920, 0, 1920, 1080),
            ]),
            &|_| 60,
            false,
            false,
        )
        .expect("specs");
        // Before the arrangement, beside a desk display at 0..1920.
        let displays = [(31, 1920.0), (32, 3840.0)].map(|(id, x)| DisplaySnapshot {
            display_id: id,
            pixel_width: 1920,
            pixel_height: 1080,
            origin_x: x,
            origin_y: 0.0,
        });
        let handshake = plan_from_virtual_displays(
            &specs,
            &displays,
            &offer(2),
            MultiMonitorCarrierMsg::MuxedReliableStream,
            arcen_media::session_plan::ResolvedVideoPlan::standard(None),
            crate::encode::EncoderCodec::Hevc,
        )
        .expect("plan");
        let centres = |plan: &MacOsMultiMonitorPlan| {
            plan.monitors
                .iter()
                .map(|m| m.display.origin_x + 960.0)
                .collect::<Vec<_>>()
        };
        // Arranged at 0 and 1920; the second place reads only the third time.
        let reads = std::cell::Cell::new(0);
        let arranged = |id: u32| {
            if id == 31 {
                return Some((0.0, 0.0, 1920.0, 1080.0));
            }
            reads.set(reads.get() + 1);
            (reads.get() >= 3).then_some((1920.0, 0.0, 1920.0, 1080.0))
        };
        let mut plan = handshake.clone();
        assert!(plan.take_arranged_origins(arranged));
        assert_eq!(centres(&plan), [960.0, 2880.0]);
        // A place that never reads takes none of them: the desk is given
        // back to the places the handshake proved.
        let mut plan = handshake.clone();
        let unread = |id: u32| (id == 31).then_some((0.0, 0.0, 1920.0, 1080.0));
        assert!(!plan.take_arranged_origins(unread));
        assert_eq!(centres(&plan), [2880.0, 4800.0]);
    }

    #[test]
    fn a_display_without_a_readable_mode_is_proved_by_its_bounds() {
        let specs = planned_virtual_specs(&mixed_scale_rotated_request(), &|_| 60, false, false)
            .expect("specs");
        let (mut displays, mut readings) = owned_as_planned(&specs, (0.0, 0.0));
        for reading in &mut readings {
            reading.mode_pixels = None;
        }
        assert_eq!(
            prove_owned_layout(&specs, &mut displays, &readings, true),
            Ok(())
        );
    }

    #[test]
    fn a_quarter_turned_deck_monitor_gets_an_upright_portrait_display() {
        let mut portrait = requested_at("portrait", 2, false, -1200, 0, 1200, 1920);
        portrait.logical_width = 1200;
        portrait.logical_height = 1920;
        portrait.rotation = RotationMsg::Degrees90;
        let specs = planned_virtual_specs(
            &request(vec![
                requested_at("primary", 1, true, 0, 0, 2560, 1600),
                portrait,
            ]),
            &|_| 60,
            false,
            false,
        )
        .expect("a rotated Deck monitor is admitted");
        assert_eq!(
            (
                specs[1].requested_wire.width_px,
                specs[1].requested_wire.height_px
            ),
            (1200, 1920),
            "the virtual display is created at the size seen on the desk"
        );
        assert_eq!(
            (specs[1].layout_rect.x, specs[1].layout_rect.width),
            (-1200, 1200)
        );
        let displays = specs
            .iter()
            .map(|spec| DisplaySnapshot {
                display_id: u32::from(spec.session_monitor_id.get()),
                pixel_width: spec.requested_wire.width_px as usize,
                pixel_height: spec.requested_wire.height_px as usize,
                origin_x: f64::from(spec.raw_x()),
                origin_y: f64::from(spec.raw_y()),
            })
            .collect::<Vec<_>>();
        let plan = plan_from_virtual_displays(
            &specs,
            &displays,
            &offer(2),
            MultiMonitorCarrierMsg::MuxedReliableStream,
            arcen_media::session_plan::ResolvedVideoPlan::standard(None),
            crate::encode::EncoderCodec::Hevc,
        )
        .expect("plan");
        let applied = plan.server_capability.applied_topology().expect("applied");
        let turned = applied
            .monitors()
            .iter()
            .find(|monitor| monitor.client_display_id.as_str() == "portrait")
            .expect("portrait applied");
        assert_eq!((turned.width_px, turned.height_px), (1200, 1920));
        assert_eq!(turned.rotation, RotationMsg::Degrees90);
    }

    /// The two-display fixture with each display's own quality intent, planned
    /// and laid on displays of the same size.
    fn colour_specs(
        primary: MonitorQualityIntentMsg,
        secondary: MonitorQualityIntentMsg,
    ) -> (Vec<PlannedVirtualMonitor>, Vec<DisplaySnapshot>) {
        let mut first = requested_at("primary", 1, true, 0, 0, 1920, 1080);
        first.quality_intent = primary;
        let mut second = requested_at("secondary", 2, false, 1920, 0, 1920, 1080);
        second.quality_intent = secondary;
        let specs = planned_virtual_specs(&request(vec![second, first]), &|_| 60, false, false)
            .expect("specs");
        let displays = specs
            .iter()
            .map(|spec| DisplaySnapshot {
                display_id: u32::from(spec.session_monitor_id.get()),
                pixel_width: 1920,
                pixel_height: 1080,
                origin_x: 0.0,
                origin_y: 0.0,
            })
            .collect();
        (specs, displays)
    }

    fn described<'a>(
        plan: &'a MacOsMultiMonitorPlan,
        id: &str,
    ) -> &'a arcen_protocol::messages::AppliedMonitorMediaPlanMsg {
        &plan
            .server_capability
            .applied_topology()
            .expect("applied")
            .monitors()
            .iter()
            .find(|monitor| monitor.client_display_id.as_str() == id)
            .expect("monitor applied")
            .media_plan
    }

    /// Asked for `requested`, served `plan`.
    fn preset(
        plan: arcen_media::session_plan::ResolvedVideoPlan,
        requested: arcen_media::ChromaSubsampling,
    ) -> ServedVideo {
        ServedVideo {
            plan,
            requested_chroma: requested,
        }
    }

    #[test]
    fn a_display_that_requires_full_colour_refuses_a_session_served_in_420() {
        use arcen_protocol::messages::MonitorQualityIntentMsg::{FullColorRequired, HostDefault};
        let (specs, displays) = colour_specs(HostDefault, FullColorRequired);
        let video = served(arcen_media::session_plan::ResolvedVideoPlan::standard(None));
        // Auto or Speed, as asked: nothing downgraded the preset, so the
        // display's own requirement stands, and names that display, not the
        // primary.
        let refused = admit_served_colour(&specs, video, crate::encode::EncoderCodec::Hevc)
            .expect_err("a 4:2:0 session cannot serve a required 4:4:4 display");
        let MacOsMultiMonitorError::ServedColour(refusal) = &refused else {
            panic!("expected a colour refusal, got {refused:?}");
        };
        assert_eq!(
            refusal.monitor_id().get(),
            specs[1].session_monitor_id.get()
        );
        // The session's own id and token, never what the Deck named it.
        let text = refused.to_string();
        assert_eq!(
            text,
            format!(
                "monitor {} cannot be served its colour: required_chroma_444_not_served",
                specs[1].session_monitor_id.get()
            )
        );
        assert!(!text.contains("secondary"), "{text}");
        // The final check on the shown set agrees.
        let final_refusal = super::plan_from_virtual_displays(
            &specs,
            &displays,
            &offer(2),
            MultiMonitorCarrierMsg::MuxedReliableStream,
            video,
            crate::encode::EncoderCodec::Hevc,
            CursorMode::Local,
        )
        .expect_err("the final roster refuses too");
        assert_eq!(final_refusal, refused);
    }

    #[test]
    fn an_unrelated_degradation_never_clears_an_independent_requirement() {
        use arcen_media::ChromaSubsampling::Yuv420;
        use arcen_media::session_plan::Degradation;
        use arcen_protocol::messages::MonitorQualityIntentMsg::{FullColorRequired, HostDefault};
        let (specs, displays) = colour_specs(HostDefault, FullColorRequired);
        // Auto asked (4:2:0); the plan is degraded for a codec or contract
        // reason that has nothing to do with a 4:4:4 preset.
        for reason in [
            Degradation::HostLacksExactContract,
            Degradation::HostLacksHevc,
            Degradation::ClientLacksSupport,
        ] {
            let video = preset(
                arcen_media::session_plan::ResolvedVideoPlan::standard(Some(reason)),
                Yuv420,
            );
            let refused = admit_served_colour(&specs, video, crate::encode::EncoderCodec::Hevc)
                .expect_err("the requirement stands");
            assert!(
                matches!(refused, MacOsMultiMonitorError::ServedColour(_)),
                "{reason:?}"
            );
            let final_refusal = super::plan_from_virtual_displays(
                &specs,
                &displays,
                &offer(2),
                MultiMonitorCarrierMsg::MuxedReliableStream,
                video,
                crate::encode::EncoderCodec::Hevc,
                CursorMode::Local,
            )
            .expect_err("preflight and final roster agree");
            assert_eq!(final_refusal, refused, "{reason:?}");
        }
    }

    #[test]
    fn a_visibly_downgraded_444_preset_drops_its_marks_and_says_why_on_every_display() {
        use arcen_media::ChromaSubsampling::Yuv444;
        use arcen_media::session_plan::Degradation;
        use arcen_protocol::messages::MonitorQualityIntentMsg::FullColorRequired;
        // Grading asked, served as Auto: the Deck marked every display, and
        // the host's documented downgrade is stated on each applied plan.
        let (specs, displays) = colour_specs(FullColorRequired, FullColorRequired);
        let video = preset(
            arcen_media::session_plan::ResolvedVideoPlan::standard(Some(
                Degradation::HostLacksChroma444,
            )),
            Yuv444,
        );
        admit_served_colour(&specs, video, crate::encode::EncoderCodec::Hevc)
            .expect("the preset's marks went with the preset");
        let plan = super::plan_from_virtual_displays(
            &specs,
            &displays,
            &offer(2),
            MultiMonitorCarrierMsg::MuxedReliableStream,
            video,
            crate::encode::EncoderCodec::Hevc,
            CursorMode::Local,
        )
        .expect("plan");
        for id in ["primary", "secondary"] {
            let media = described(&plan, id);
            assert_eq!(media.chroma, "yuv420", "{id}");
            assert!(media.degraded, "{id}");
            assert_eq!(media.degradation_reason, "hostlackschroma444", "{id}");
        }
    }

    #[test]
    fn the_lock_screen_route_reads_the_same_evidence_for_the_display_it_shows() {
        use arcen_media::ChromaSubsampling::{Yuv420, Yuv444};
        use arcen_media::session_plan::{Degradation, ResolvedVideoPlan};
        use arcen_protocol::messages::MonitorQualityIntentMsg::FullColorRequired;
        let mut primary = requested_at("primary", 1, true, 0, 0, 1920, 1080);
        primary.quality_intent = FullColorRequired;
        let request = request(vec![primary]);
        let admit = |video| {
            super::admit_on_existing_display(
                Some(&offer(2)),
                Some(&request),
                video,
                crate::encode::EncoderCodec::Hevc,
                &|_| 30,
                baseline_display(1),
                CursorMode::Local,
            )
        };
        let degraded = ResolvedVideoPlan::standard(Some(Degradation::HostLacksChroma444));
        // A downgraded 4:4:4 preset: served, and said on the display.
        let plan = admit(preset(degraded, Yuv444))
            .expect("admitted")
            .expect("a plan");
        assert!(described(&plan, "primary").degraded);
        // The same plan from an Auto request: the requirement stands.
        assert!(matches!(
            admit(preset(degraded, Yuv420)),
            Err(MacOsMultiMonitorError::ServedColour(_))
        ));
        assert!(matches!(
            admit(preset(ResolvedVideoPlan::standard(None), Yuv420)),
            Err(MacOsMultiMonitorError::ServedColour(_))
        ));
    }

    #[test]
    fn a_monitor_without_a_media_plan_is_a_missing_plan_not_a_duplicate_id() {
        use arcen_protocol::messages::MonitorQualityIntentMsg::HostDefault;
        let (specs, _) = colour_specs(HostDefault, HostDefault);
        let video = served(arcen_media::session_plan::ResolvedVideoPlan::standard(None));
        let roster = media_roster(
            &specs
                .iter()
                .map(MediaSlot::of_spec)
                .take(1)
                .collect::<Vec<_>>(),
            arcen_media::TopologyGeneration::FIRST,
            video.plan,
            crate::encode::EncoderCodec::Hevc,
        )
        .expect("roster of one");
        let absent = specs[1].session_monitor_id;
        let refused = served_colour(
            [ColourAsk {
                session_monitor_id: absent,
                intent: HostDefault,
            }],
            &roster,
            video,
            crate::encode::EncoderCodec::Hevc,
        )
        .expect_err("no plan for that monitor");
        assert_eq!(refused, MacOsMultiMonitorError::MissingMediaPlan(absent));
        assert_eq!(
            refused.to_string(),
            format!("monitor {} has no media plan", absent.get())
        );
    }

    #[test]
    fn a_bandwidth_display_in_a_grading_session_is_served_444_and_only_it_says_so() {
        use arcen_protocol::messages::MonitorQualityIntentMsg::{BandwidthOptimized, HostDefault};
        let (specs, displays) = colour_specs(HostDefault, BandwidthOptimized);
        let video = arcen_media::session_plan::ResolvedVideoPlan::grading(None);
        let plan = plan_from_virtual_displays(
            &specs,
            &displays,
            &offer(2),
            MultiMonitorCarrierMsg::MuxedReliableStream,
            video,
            crate::encode::EncoderCodec::Hevc,
        )
        .expect("plan");
        let secondary = described(&plan, "secondary");
        assert_eq!(secondary.chroma, "yuv444");
        assert!(!secondary.degraded);
        assert_eq!(
            secondary.degradation_reason,
            "chroma_420_outside_full_color_contract"
        );
        let primary = described(&plan, "primary");
        assert_eq!(primary.chroma, "yuv444");
        assert!(!primary.degraded && primary.degradation_reason.is_empty());
    }

    #[test]
    fn a_bandwidth_display_in_an_eight_bit_session_is_served_as_the_session_is() {
        use arcen_protocol::messages::MonitorQualityIntentMsg::BandwidthOptimized;
        let (specs, displays) = colour_specs(BandwidthOptimized, BandwidthOptimized);
        let plan = plan_from_virtual_displays(
            &specs,
            &displays,
            &offer(2),
            MultiMonitorCarrierMsg::MuxedReliableStream,
            arcen_media::session_plan::ResolvedVideoPlan::standard(None),
            crate::encode::EncoderCodec::Hevc,
        )
        .expect("plan");
        for id in ["primary", "secondary"] {
            let media = described(&plan, id);
            assert_eq!(media.chroma, "yuv420", "{id}");
            assert!(
                !media.degraded && media.degradation_reason.is_empty(),
                "{id}"
            );
        }
    }

    #[test]
    fn every_display_states_the_cursor_the_session_settled_and_no_unmeasured_encoder_class() {
        let (specs, displays) = colour_specs(
            MonitorQualityIntentMsg::HostDefault,
            MonitorQualityIntentMsg::HostDefault,
        );
        for cursor in [CursorMode::Local, CursorMode::Host] {
            let plan = super::plan_from_virtual_displays(
                &specs,
                &displays,
                &offer(2),
                MultiMonitorCarrierMsg::MuxedReliableStream,
                served(arcen_media::session_plan::ResolvedVideoPlan::standard(None)),
                crate::encode::EncoderCodec::Hevc,
                cursor,
            )
            .expect("plan");
            assert_eq!(plan.cursor_mode, cursor);
            for id in ["primary", "secondary"] {
                let media = described(&plan, id);
                assert_eq!(media.cursor_mode, cursor, "{id}");
                // Nothing has measured this display's encoder at the hello.
                assert!(media.encoder_class.is_empty(), "{id}");
                assert_eq!(media.encoder_backend, "videotoolbox");
            }
        }
    }

    #[test]
    fn each_monitor_is_served_and_arranged_at_its_own_rate() {
        // A 30 Hz primary beside a 120 Hz display: neither caps the other.
        let rate = |id: &str| if id == "primary" { 30 } else { 120 };
        let specs = planned_virtual_specs(&two_request(), &rate, false, false).expect("specs");
        assert_eq!((specs[0].fps, specs[0].refresh_hz), (30, 60));
        assert_eq!((specs[1].fps, specs[1].refresh_hz), (120, 120));
        let displays = specs
            .iter()
            .map(|spec| DisplaySnapshot {
                display_id: u32::from(spec.session_monitor_id.get()),
                pixel_width: spec.requested_wire.width_px as usize,
                pixel_height: spec.requested_wire.height_px as usize,
                origin_x: f64::from(spec.layout_rect.x),
                origin_y: f64::from(spec.layout_rect.y),
            })
            .collect::<Vec<_>>();
        let plan = plan_from_virtual_displays(
            &specs,
            &displays,
            &offer(2),
            MultiMonitorCarrierMsg::MuxedReliableStream,
            arcen_media::session_plan::ResolvedVideoPlan::standard(None),
            crate::encode::EncoderCodec::Hevc,
        )
        .expect("plan");
        let applied = plan.server_capability.applied_topology().expect("applied");
        let fps = |id: &str| {
            applied
                .monitors()
                .iter()
                .find(|monitor| monitor.client_display_id.as_str() == id)
                .map(|monitor| monitor.media_plan.fps)
        };
        assert_eq!(fps("primary"), Some(30));
        assert_eq!(
            plan.monitors.iter().map(|monitor| monitor.fps).max(),
            Some(120)
        );
    }

    #[test]
    fn virtual_display_serials_are_unique_per_deck_display_and_display_set() {
        let first = ClientDisplayId::new("1").expect("id");
        let second = ClientDisplayId::new("2").expect("id");
        assert_eq!(virtual_serial(&first, 7), virtual_serial(&first, 7));
        assert_ne!(virtual_serial(&first, 7), virtual_serial(&second, 7));
        assert_ne!(virtual_serial(&first, 7), virtual_serial(&first, 8));
    }

    #[test]
    fn partial_virtual_display_failure_drops_started_displays() {
        #[derive(Debug)]
        struct Token(std::rc::Rc<std::cell::Cell<u32>>);
        impl Drop for Token {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let specs = planned_virtual_specs(&two_request(), &|_| 60, false, false).expect("specs");
        let drops = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut calls = 0;
        let error = create_virtual_displays_with(&specs, |spec| {
            calls += 1;
            if calls == 2 {
                Err("refused".to_owned())
            } else {
                Ok((
                    Token(std::rc::Rc::clone(&drops)),
                    spec.session_monitor_id.get().into(),
                ))
            }
        })
        .expect_err("partial failure");
        assert!(
            error
                .to_string()
                .contains("could not create an exact virtual display")
        );
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn admitted_plan_uses_nonzero_session_monitor_ids_and_regions() {
        let specs = planned_virtual_specs(&two_request(), &|_| 60, false, false).expect("specs");
        let displays = specs
            .iter()
            .map(|spec| DisplaySnapshot {
                display_id: u32::from(spec.session_monitor_id.get()),
                pixel_width: spec.requested_wire.width_px as usize,
                pixel_height: spec.requested_wire.height_px as usize,
                origin_x: f64::from(spec.layout_rect.x),
                origin_y: f64::from(spec.layout_rect.y),
            })
            .collect::<Vec<_>>();
        let plan = plan_from_virtual_displays(
            &specs,
            &displays,
            &offer(2),
            MultiMonitorCarrierMsg::MuxedReliableStream,
            arcen_media::session_plan::ResolvedVideoPlan::standard(None),
            crate::encode::EncoderCodec::Hevc,
        )
        .expect("plan");
        assert_eq!(plan.monitors[0].session_monitor_id.get(), 1);
        assert_eq!(plan.monitors[1].session_monitor_id.get(), 2);
        assert_eq!(
            plan.server_capability.topology_backend(),
            TopologyBackendKindMsg::VirtualOutputs
        );
        let applied = plan.server_capability.applied_topology().expect("applied");
        assert_eq!(applied.primary().session_monitor_id, 1);
        assert_eq!(plan.applied_regions.regions().len(), 2);
        for monitor in applied.monitors() {
            assert_ne!(monitor.session_monitor_id, 0);
            assert_eq!(monitor.media_plan.stream_epoch, plan.generation.get());
        }
    }

    fn ids(specs: &[PlannedVirtualMonitor]) -> Vec<&str> {
        specs
            .iter()
            .map(|spec| spec.requested_wire.client_display_id.as_str())
            .collect()
    }

    #[test]
    fn a_display_that_never_came_online_is_the_one_left_out() {
        let three = request(vec![
            requested_at("left", 2, false, -1920, 0, 1920, 1080),
            requested_at("primary", 1, true, 0, 0, 1920, 1080),
            requested_at("right", 3, false, 1920, 0, 1920, 1080),
        ]);
        let specs = planned_virtual_specs(&three, &|_| 60, false, false).expect("specs");
        // A display that never came online after arranging names the
        // request it was created for: two of three are shown.
        let snapshots =
            [7_u32, 8, 9].map(
                |display_id| crate::virtual_display::VirtualDisplayChildSnapshot {
                    display_id,
                    width: 1920,
                    height: 1080,
                    x: 0,
                    y: 0,
                },
            );
        let not_online = child_failure_error(
            crate::virtual_display::arrangement_failure(
                &crate::virtual_display::DisplayArrangementError::DisplayNotOnline {
                    display_id: 8,
                },
                &snapshots,
            ),
            &specs,
        );
        assert_eq!(
            alternative_after_failed_exact(&not_online, &specs)
                .as_deref()
                .map(ids),
            Some(vec!["primary", "right"])
        );
        assert!(matches!(
            child_failure_error(
                crate::virtual_display::arrangement_failure(
                    &crate::virtual_display::DisplayArrangementError::Begin { code: 1000 },
                    &snapshots,
                ),
                &specs,
            ),
            MacOsMultiMonitorError::Arrangement(_)
        ));
    }

    #[test]
    fn a_failed_display_set_is_followed_by_one_smaller_set_only_when_the_failure_allows() {
        let three = request(vec![
            requested_at("left", 2, false, -1920, 0, 1920, 1080),
            requested_at("primary", 1, true, 0, 0, 1920, 1080),
            requested_at("right", 3, false, 1920, 0, 1920, 1080),
        ]);
        let specs = planned_virtual_specs(&three, &|_| 60, false, false).expect("specs");
        let refused = |id: &str| MacOsMultiMonitorError::VirtualDisplay {
            client_display_id: id.to_owned(),
            detail: "mode rejected".to_owned(),
        };
        // The child names the request WindowServer refused; it becomes the
        // Deck display it was for, and the rest is tried: two of three.
        let named = child_failure_error(
            crate::virtual_display::VirtualDisplayChildFailure {
                request: Some(2),
                detail: "mode rejected".to_owned(),
                mirrored: None,
            },
            &specs,
        );
        assert!(matches!(
            &named,
            MacOsMultiMonitorError::VirtualDisplay { client_display_id, .. }
                if client_display_id == "right"
        ));
        assert_eq!(
            alternative_after_failed_exact(&named, &specs)
                .as_deref()
                .map(ids),
            Some(vec!["primary", "left"])
        );
        // A failure of the set (arranging, the child itself) names none.
        assert!(matches!(
            child_failure_error(
                crate::virtual_display::VirtualDisplayChildFailure {
                    request: None,
                    detail: "arrangement failed".to_owned(),
                    mirrored: None,
                },
                &specs,
            ),
            MacOsMultiMonitorError::Arrangement(_)
        ));
        // A display the child found still mirrored (#842) is a refusal,
        // never a creation failure a smaller layout leaves out.
        let mirrored = child_failure_error(
            crate::virtual_display::VirtualDisplayChildFailure {
                request: Some(2),
                detail: "display mirrored".to_owned(),
                mirrored: Some(crate::virtual_display::ChildMirroredDisplay {
                    display_id: 9,
                    master: 1,
                }),
            },
            &specs,
        );
        assert!(matches!(
            &mirrored,
            MacOsMultiMonitorError::DisplayMirrored(display)
                if display.display_id == 9 && display.master == 1
        ));
        assert_eq!(alternative_after_failed_exact(&mirrored, &specs), None);
        // WindowServer named the display it refused: the rest is tried.
        assert_eq!(
            alternative_after_failed_exact(&refused("left"), &specs)
                .as_deref()
                .map(ids),
            Some(vec!["primary", "right"])
        );
        // An arrangement failure names none: the primary alone.
        assert_eq!(
            alternative_after_failed_exact(
                &MacOsMultiMonitorError::Arrangement("arrangement failed".to_owned()),
                &specs
            )
            .as_deref()
            .map(ids),
            Some(vec!["primary"])
        );
        // The primary refused, a failed HDR proof, or a request fault: no
        // smaller set.
        assert_eq!(
            alternative_after_failed_exact(&refused("primary"), &specs),
            None
        );
        assert_eq!(
            alternative_after_failed_exact(
                &MacOsMultiMonitorError::HdrNotProven {
                    client_display_id: "right".to_owned(),
                    display_id: 7,
                },
                &specs
            ),
            None
        );
        assert_eq!(
            alternative_after_failed_exact(&MacOsMultiMonitorError::NotAdvertised, &specs),
            None
        );
        // One display has no smaller set.
        assert_eq!(
            alternative_after_failed_exact(
                &MacOsMultiMonitorError::Arrangement("arrangement failed".to_owned()),
                &specs[..1]
            ),
            None
        );
    }

    #[test]
    fn a_lock_screen_serves_the_primary_on_the_existing_display_and_omits_the_rest() {
        let main = DisplaySnapshot {
            display_id: 16,
            pixel_width: 1920,
            pixel_height: 1080,
            origin_x: 0.0,
            origin_y: 0.0,
        };
        let request = two_request();
        let plan = admit_on_existing_display(
            Some(&offer(2)),
            Some(&request),
            arcen_media::session_plan::ResolvedVideoPlan::standard(None),
            crate::encode::EncoderCodec::Hevc,
            &|_| 30,
            main,
        )
        .expect("admitted")
        .expect("a plan");
        assert_eq!(plan.monitors.len(), 1);
        let monitor = &plan.monitors[0];
        assert_eq!(
            monitor.display, main,
            "the session's own display, not a new one"
        );
        assert!(monitor.is_primary);
        assert_eq!(
            monitor.client_display_id,
            request.requested_topology().primary().client_display_id
        );
        assert_eq!((monitor.width_px, monitor.height_px), (1920, 1080));
        let applied = plan.server_capability.applied_topology().expect("applied");
        assert_eq!(applied.monitors().len(), 1);
        assert_eq!(applied.primary().session_monitor_id, 1);
        // #626: the session's own display is a physical output, not one of
        // the Pier's virtual displays.
        assert_eq!(
            plan.server_capability.topology_backend(),
            TopologyBackendKindMsg::PhysicalOutputs
        );
        assert_eq!(plan.applied_regions.regions().len(), 1);
        // No request, no plan; a request without an offer is refused.
        assert!(
            admit_on_existing_display(
                Some(&offer(2)),
                None,
                arcen_media::session_plan::ResolvedVideoPlan::standard(None),
                crate::encode::EncoderCodec::Hevc,
                &|_| 30,
                main,
            )
            .expect("nothing asked")
            .is_none()
        );
        assert!(
            admit_on_existing_display(
                None,
                Some(&request),
                arcen_media::session_plan::ResolvedVideoPlan::standard(None),
                crate::encode::EncoderCodec::Hevc,
                &|_| 30,
                main,
            )
            .is_err()
        );
    }

    #[test]
    fn a_missing_offer_refuses_the_sidecar_request() {
        let error = admit_virtual_request(
            None,
            Some(&two_request()),
            served(arcen_media::session_plan::ResolvedVideoPlan::standard(None)),
            crate::encode::EncoderCodec::Hevc,
            &|_| 60,
            false,
            false,
            arcen_session::console_session::attached_desk::DeskDisplays::LeaveAlone,
            CursorMode::Local,
        )
        .expect_err("no offer");
        assert_eq!(error, MacOsMultiMonitorError::NotAdvertised);
    }

    #[test]
    fn refusal_message_names_exact_virtual_display_creation() {
        let specs = planned_virtual_specs(&two_request(), &|_| 60, false, false).expect("specs");
        let error =
            create_virtual_displays_with::<()>(&specs, |_| Err("unsupported mode".to_owned()))
                .expect_err("refused");
        assert!(
            error
                .to_string()
                .contains("could not create an exact virtual display")
        );
        assert!(error.to_string().contains("unsupported mode"));
    }

    const CROSS_PIER_BASELINE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/runtime/multi_monitor_outcomes.json"
    ));

    /// The facts a baseline case may state for this Pier.
    const BASELINE_FACTS: [&str; 4] = ["operator_enabled", "operator_ceiling", "outputs", "locked"];

    /// The variant path of a typed reason's `Debug` form without its fields:
    /// `Offer(RequestedMonitorCountExceedsMax { .. })` is
    /// `Offer(RequestedMonitorCountExceedsMax)`.
    fn variant_path(debug: &str) -> String {
        let name: String = debug
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        match debug[name.len()..].strip_prefix('(') {
            Some(inner) if inner.starts_with(|c: char| c.is_ascii_uppercase()) => {
                format!("{name}({})", variant_path(inner))
            }
            _ => name,
        }
    }

    fn baseline_rotation(degrees: &serde_json::Value) -> RotationMsg {
        match degrees.as_u64().expect("rotation in degrees") {
            0 => RotationMsg::Degrees0,
            90 => RotationMsg::Degrees90,
            180 => RotationMsg::Degrees180,
            270 => RotationMsg::Degrees270,
            other => panic!("rotation {other}"),
        }
    }

    fn baseline_request(
        baseline: &serde_json::Value,
        case: &serde_json::Value,
    ) -> Option<AuthMultiMonitorRequestMsg> {
        let roster = baseline["rosters"][case["request"].as_str()?]
            .as_array()
            .expect("roster");
        let monitors = roster
            .iter()
            .enumerate()
            .map(|(index, monitor)| {
                let coordinate =
                    |key: &str| i32::try_from(monitor[key].as_i64().expect(key)).expect(key);
                let extent =
                    |key: &str| u32::try_from(monitor[key].as_u64().expect(key)).expect(key);
                let (width, height) = (extent("w"), extent("h"));
                RequestedMonitorDescriptorMsg {
                    rotation: baseline_rotation(&monitor["rot"]),
                    ..requested_at(
                        monitor["id"].as_str().expect("id"),
                        u32::try_from(index + 1).expect("index"),
                        monitor["primary"].as_bool().expect("primary"),
                        coordinate("x"),
                        coordinate("y"),
                        width,
                        height,
                    )
                }
            })
            .collect();
        let carriers = case.get("carriers").map_or_else(
            || OFFERED_CARRIERS.to_vec(),
            |carriers| serde_json::from_value(carriers.clone()).expect("carriers"),
        );
        Some(
            AuthMultiMonitorRequestMsg::new(
                arcen_protocol::messages::RequestedMonitorTopologyMsg::new(monitors)
                    .expect("roster"),
                carriers,
            )
            .expect("request"),
        )
    }

    fn baseline_display(display_id: u32) -> DisplaySnapshot {
        DisplaySnapshot {
            display_id,
            pixel_width: 1920,
            pixel_height: 1080,
            origin_x: 0.0,
            origin_y: 0.0,
        }
    }

    /// What this Pier does with one baseline case, as its token.
    ///
    /// Admission runs the prefix both routes share
    /// ([`admit_on_existing_display`]: no request, no offer, the offer's
    /// validation); an admitted unlocked request is then numbered as the
    /// virtual displays it creates ([`planned_virtual_specs`]), which needs
    /// no display.
    fn baseline_token(baseline: &serde_json::Value, case: &serde_json::Value) -> String {
        let facts = &case["facts"];
        if let Some(facts) = facts.as_object() {
            for fact in facts.keys() {
                assert!(
                    BASELINE_FACTS.contains(&fact.as_str()),
                    "{}: this Pier has no fact {fact}; mark its column n/a",
                    case["name"]
                );
            }
        }
        // `advertise_with_config` builds the offer once per handshake from
        // the policy and the display list; admission and the lock-screen
        // route both take that same offer (`capabilities.multi_monitor_v1`).
        let config = MacOsMultiMonitorConfig {
            advertise_enabled: facts["operator_enabled"].as_bool().unwrap_or(true),
            max_monitors: facts["operator_ceiling"]
                .as_u64()
                .map(|ceiling| u8::try_from(ceiling).expect("ceiling")),
        };
        let outputs = u32::try_from(facts["outputs"].as_u64().unwrap_or(4)).expect("outputs");
        assert!(
            outputs > 0,
            "{}: an empty display list refuses the handshake; mark the column n/a",
            case["name"]
        );
        let displays = (1..=outputs).map(baseline_display).collect::<Vec<_>>();
        let offer = build_offer_with_reason(&config, &displays);
        if case["phase"] == "preauth" {
            return match offer {
                Ok(offer) => {
                    let rotations = match offer.supported_rotations() {
                        rotations if rotations == RotationMsg::ALL => "all",
                        [RotationMsg::Degrees0] => "upright",
                        other => panic!("rotations {other:?}"),
                    };
                    format!("offer max={} rotations={rotations}", offer.max_monitors())
                }
                Err(withheld) => format!("withheld ({withheld:?})"),
            };
        }
        let requested = baseline_request(baseline, case);
        let admitted = match admit_on_existing_display(
            offer.ok().as_ref(),
            requested.as_ref(),
            arcen_media::session_plan::ResolvedVideoPlan::standard(None),
            crate::encode::EncoderCodec::Hevc,
            &|_| 60,
            baseline_display(1),
        ) {
            Ok(None) => return "not_requested".to_owned(),
            Err(error) => return format!("refused:{}", variant_path(&format!("{error:?}"))),
            Ok(Some(plan)) => plan,
        };
        let ids = |ids: Vec<String>| ids.join(",");
        if facts["locked"].as_bool().unwrap_or(false) {
            return format!(
                "primary_only ids={}",
                ids(admitted
                    .monitors
                    .iter()
                    .map(|monitor| format!(
                        "{}={}",
                        monitor.client_display_id.as_str(),
                        monitor.session_monitor_id.get()
                    ))
                    .collect())
            );
        }
        let specs =
            planned_virtual_specs(requested.as_ref().expect("request"), &|_| 60, false, false)
                .expect("specs");
        format!(
            "admitted ids={}",
            ids(specs
                .iter()
                .map(|spec| format!(
                    "{}={}",
                    spec.requested_wire.client_display_id.as_str(),
                    spec.session_monitor_id.get()
                ))
                .collect())
        )
    }

    /// #626 step 1: what this Pier offers and admits for every case of the
    /// cross-Pier baseline, which the Linux and Windows Piers run with their
    /// own facts.
    #[test]
    fn match_my_layout_decisions_match_the_cross_pier_baseline() {
        let baseline: serde_json::Value =
            serde_json::from_str(CROSS_PIER_BASELINE).expect("baseline");
        // `build_offer_with_reason` asks this Mac whether it can create
        // virtual displays; every macOS the Pier runs on (14.2 or later) can.
        assert!(
            crate::virtual_display::VirtualDisplay::is_supported(),
            "this Mac cannot create virtual displays"
        );
        let mut differences = Vec::new();
        for case in baseline["cases"].as_array().expect("cases") {
            let name = case["name"].as_str().expect("name");
            let expected = case["expect"]["macos"]
                .as_str()
                .unwrap_or_else(|| panic!("{name} has no macos column"));
            if expected.starts_with("n/a: ") {
                continue;
            }
            let observed = baseline_token(&baseline, case);
            if observed != expected {
                differences.push(format!(
                    "{name}: expected {expected:?}, observed {observed:?}"
                ));
            }
        }
        assert!(differences.is_empty(), "{}", differences.join("\n"));
    }
}
