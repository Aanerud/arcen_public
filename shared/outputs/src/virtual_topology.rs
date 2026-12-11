// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Placement of a requested multi-monitor topology onto compositor virtual
//! outputs.
//!
//! A host whose outputs are virtual monitors it creates on demand (a
//! headless Wayland compositor's `RecordVirtual` monitors, a macOS virtual
//! display) has no head inventory to assign: every requested monitor gets
//! one virtual output of exactly its requested size and refresh, placed by
//! the client's logical arrangement. This module is that placement and
//! nothing else: no compositor call, no I/O.
//!
//! Conventions are fixed and stated, never inferred: a virtual output is
//! created at its already-oriented extent
//! ([`TransformConvention::AlreadyCompositorOriented`]) and the desktop is
//! translated so its bounding box starts at `(0, 0)`
//! ([`OriginPolicy::TranslateToNonNegative`]), which is what a compositor
//! layout of adjacent monitors anchored at the origin needs. Rotation is
//! served only when the host says it can rotate a virtual output.

use std::fmt::{Display, Formatter};

use arcen_media::{
    LayoutRect, LogicalRect, MediaContractError, OriginPolicy, PhysicalSize,
    RequestedMonitorTopology, Rotation, Scale120, SessionMonitorId, TopologyGeneration,
    TopologyPlacementError, TransformConvention,
};

/// Convention under which virtual-output plans are made.
pub const VIRTUAL_TRANSFORM_CONVENTION: TransformConvention =
    TransformConvention::AlreadyCompositorOriented;

/// Origin policy under which virtual-output plans are made.
pub const VIRTUAL_ORIGIN_POLICY: OriginPolicy = OriginPolicy::TranslateToNonNegative;

/// What a host can serve, stated by the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualOutputLimits {
    /// Most outputs one desktop serves.
    pub max_outputs: usize,
    /// Smallest edge of one output, in pixels.
    pub min_edge: u32,
    /// Largest edge of one output, in pixels.
    pub max_edge: u32,
    /// Largest edge of the whole desktop, in pixels.
    pub max_desktop_edge: u32,
    /// Highest refresh rate one output may run at.
    pub max_refresh_hz: u32,
    /// Whether an output may be rotated.
    pub rotation: bool,
}

/// One planned virtual output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualOutputPlan {
    /// Wire identity of the region, 1-based in requested-roster order.
    pub session_monitor_id: SessionMonitorId,
    /// The client's opaque display identity.
    pub client_display_id: String,
    /// Left edge in desktop pixels (non-negative).
    pub x: i32,
    /// Top edge in desktop pixels (non-negative).
    pub y: i32,
    /// Output width in pixels.
    pub width: u32,
    /// Output height in pixels.
    pub height: u32,
    /// Requested refresh rate.
    pub refresh_hz: u32,
    /// Requested logical arrangement rectangle.
    pub logical_rect: LogicalRect,
    /// Stream extent.
    pub physical_size: PhysicalSize,
    /// Requested presentation (backing) scale.
    pub scale: Scale120,
    /// Physical size the client reported, in millimetres (zero when unknown).
    pub width_mm: u32,
    /// Physical size the client reported, in millimetres (zero when unknown).
    pub height_mm: u32,
    /// Rotation (always [`Rotation::Degrees0`] unless the limits allow it).
    pub rotation: Rotation,
    /// Whether this output anchors the desktop.
    pub primary: bool,
}

impl VirtualOutputPlan {
    /// The output's desktop rectangle.
    ///
    /// # Errors
    ///
    /// When the rectangle overflows the signed desktop domain.
    pub fn rect(&self) -> Result<LayoutRect, MediaContractError> {
        LayoutRect::new(self.x, self.y, self.width, self.height)
    }
}

/// A complete virtual-output plan for one topology generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualTopologyPlan {
    /// Generation of the requested topology.
    pub generation: TopologyGeneration,
    /// Width of the desktop's bounding box.
    pub desktop_width: u32,
    /// Height of the desktop's bounding box.
    pub desktop_height: u32,
    /// Planned outputs, in requested-roster order.
    pub outputs: Vec<VirtualOutputPlan>,
}

impl VirtualTopologyPlan {
    /// The primary output.
    #[must_use]
    pub fn primary(&self) -> Option<&VirtualOutputPlan> {
        self.outputs.iter().find(|output| output.primary)
    }

    /// Output indices with the primary first and the rest in roster order:
    /// the order a compositor that treats its first output as primary must
    /// be given.
    #[must_use]
    pub fn primary_first_order(&self) -> Vec<usize> {
        let primary = self
            .outputs
            .iter()
            .position(|output| output.primary)
            .unwrap_or(0);
        std::iter::once(primary)
            .chain((0..self.outputs.len()).filter(|index| *index != primary))
            .collect()
    }
}

/// Why a requested topology cannot be placed on virtual outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VirtualTopologyError {
    /// More monitors than the host serves.
    TooManyOutputs {
        /// Requested.
        requested: usize,
        /// Served.
        max: usize,
    },
    /// An output edge is outside the host's bounds.
    OutputSize {
        /// Client display identity.
        display: String,
        /// Requested width.
        width: u32,
        /// Requested height.
        height: u32,
    },
    /// An odd pixel dimension (encoders need even sizes).
    OddSize {
        /// Client display identity.
        display: String,
        /// Requested width.
        width: u32,
        /// Requested height.
        height: u32,
    },
    /// A refresh rate of zero or above the host's ceiling.
    Refresh {
        /// Client display identity.
        display: String,
        /// Requested refresh.
        refresh_hz: u32,
    },
    /// A rotation the host cannot apply to a virtual output.
    Rotation {
        /// Client display identity.
        display: String,
        /// Requested rotation.
        rotation: Rotation,
    },
    /// The desktop's bounding box exceeds the host's bound.
    DesktopTooLarge {
        /// Bounding width.
        width: u32,
        /// Bounding height.
        height: u32,
    },
    /// The shared placement rejected the layout.
    Placement(TopologyPlacementError),
    /// A shared contract rejected the topology.
    Contract(MediaContractError),
}

impl Display for VirtualTopologyError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooManyOutputs { requested, max } => write!(
                formatter,
                "{requested} monitors requested, this host serves at most {max} virtual outputs"
            ),
            Self::OutputSize {
                display,
                width,
                height,
            } => write!(
                formatter,
                "monitor {display:?} requests {width}x{height}, outside this host's virtual output size"
            ),
            Self::OddSize {
                display,
                width,
                height,
            } => write!(
                formatter,
                "monitor {display:?} requests an odd size {width}x{height}; encoders need even sizes"
            ),
            Self::Refresh {
                display,
                refresh_hz,
            } => write!(
                formatter,
                "monitor {display:?} requests {refresh_hz} Hz, outside this host's virtual output refresh"
            ),
            Self::Rotation { display, rotation } => write!(
                formatter,
                "monitor {display:?} requests rotation {rotation:?}, which this host does not apply to a virtual output"
            ),
            Self::DesktopTooLarge { width, height } => write!(
                formatter,
                "the planned desktop {width}x{height} exceeds this host's bound"
            ),
            Self::Placement(error) => write!(formatter, "placement failed: {error}"),
            Self::Contract(error) => write!(formatter, "invalid topology: {error}"),
        }
    }
}

impl std::error::Error for VirtualTopologyError {}

impl From<TopologyPlacementError> for VirtualTopologyError {
    fn from(error: TopologyPlacementError) -> Self {
        match error {
            TopologyPlacementError::Contract(error) => Self::Contract(error),
            other => Self::Placement(other),
        }
    }
}

impl From<MediaContractError> for VirtualTopologyError {
    fn from(error: MediaContractError) -> Self {
        Self::Contract(error)
    }
}

/// The order a roster is placed and numbered in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RosterOrder {
    /// The Deck's own order: monitor `n` of the request is session
    /// monitor `n` (the Linux Pier's virtual outputs).
    Requested,
    /// The Deck's primary first, then the others in the Deck's order,
    /// numbered in that order (the macOS Pier's virtual displays).
    PrimaryFirst,
}

/// One monitor placed on the virtual desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualGeometryRow {
    /// The monitor's index in the request.
    pub roster_index: usize,
    pub client_display_id: String,
    /// Its session monitor id, from its position in the [`RosterOrder`].
    pub session_monitor_id: SessionMonitorId,
    /// Its requested logical rectangle, as the Deck arranged it.
    pub logical_rect: LayoutRect,
    /// Its signed pixel rectangle, placed around the primary at `(0, 0)`.
    pub signed_rect: LayoutRect,
    /// The same rectangle translated so the desktop starts at `(0, 0)`.
    pub applied_rect: LayoutRect,
}

/// A roster placed on a virtual desktop, in its [`RosterOrder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualGeometry {
    pub rows: Vec<VirtualGeometryRow>,
    /// The width of the desktop's bounding box.
    pub desktop_width: u32,
    /// The height of the desktop's bounding box.
    pub desktop_height: u32,
}

/// Places every monitor of `requested` in `order`: one edge-aware walk from
/// the Deck's primary, as-seen sizes (`AlreadyCompositorOriented`), each
/// monitor's signed rectangle around the primary and the same rectangle
/// translated so the desktop starts at `(0, 0)`, numbered from 1 in `order`.
/// Geometry only: a backend's own limits (sizes, refresh, rotation, desktop
/// size) are checked by its planner, such as [`plan_virtual_topology`].
///
/// # Errors
///
/// [`VirtualTopologyError`] for a roster without exactly one primary, a
/// placement the shared walk refuses, or a coordinate out of range.
pub fn place_virtual_roster(
    requested: &RequestedMonitorTopology,
    order: RosterOrder,
) -> Result<VirtualGeometry, VirtualTopologyError> {
    let monitors = requested.monitors();
    let primary_index = monitors
        .iter()
        .position(|monitor| monitor.monitor().primary)
        .ok_or(MediaContractError::PrimaryMonitorCount(0))?;
    let ordered: Vec<usize> = match order {
        RosterOrder::Requested => (0..monitors.len()).collect(),
        RosterOrder::PrimaryFirst => std::iter::once(primary_index)
            .chain((0..monitors.len()).filter(|index| *index != primary_index))
            .collect(),
    };
    let ordered_monitors: Vec<_> = ordered
        .iter()
        .map(|&index| monitors[index].clone())
        .collect();
    let primary_position = ordered
        .iter()
        .position(|&index| index == primary_index)
        .unwrap_or(0);
    let signed = arcen_media::place_monitors(
        &ordered_monitors,
        primary_position,
        VIRTUAL_TRANSFORM_CONVENTION,
        OriginPolicy::PreserveSigned,
    )?;
    let applied = arcen_media::apply_origin_policy(signed.rects().to_vec(), VIRTUAL_ORIGIN_POLICY)?;
    let bounds = applied.bounds();
    let mut rows = Vec::with_capacity(ordered.len());
    for (position, ((&roster_index, signed_rect), applied_rect)) in ordered
        .iter()
        .zip(signed.rects())
        .zip(applied.rects())
        .enumerate()
    {
        let monitor = &monitors[roster_index];
        let session_monitor_id = u16::try_from(position + 1)
            .map_err(|_| MediaContractError::CoordinateOverflow)
            .and_then(SessionMonitorId::new)?;
        rows.push(VirtualGeometryRow {
            roster_index,
            client_display_id: monitor.client_display_id()?.as_str().to_owned(),
            session_monitor_id,
            logical_rect: monitor.logical_arrangement_rect()?,
            signed_rect: *signed_rect,
            applied_rect: *applied_rect,
        });
    }
    Ok(VirtualGeometry {
        rows,
        desktop_width: bounds.width,
        desktop_height: bounds.height,
    })
}

/// How a created display's refresh follows the rate it is captured at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefreshCadence {
    /// The lowest refresh a display is created at.
    pub min_hz: u32,
    /// The highest refresh a display is created at.
    pub max_hz: u32,
    /// Display refreshes per captured frame: a capture that lands on every
    /// vsync of a display refreshing at exactly its rate can lose half of
    /// them, so a backend asks for a spare one.
    pub vsyncs_per_frame: u32,
}

impl RefreshCadence {
    /// The highest capture rate this cadence serves: one frame per
    /// `vsyncs_per_frame` refreshes of its fastest display.
    #[must_use]
    pub const fn max_capture_fps(self) -> u32 {
        match self.max_hz.checked_div(self.vsyncs_per_frame) {
            Some(fps) => fps,
            None => self.max_hz,
        }
    }
}

/// The refresh to create a display at for capture at `fps`: `fps` times the
/// cadence's vsyncs per frame, at least the Deck display's own
/// `requested_hz` when the request names one, within the cadence's range.
/// Not the rate the monitor is served at; that is the session's.
#[must_use]
pub fn arranged_hz(fps: u32, requested_hz: Option<u32>, cadence: RefreshCadence) -> u32 {
    let floor = cadence.min_hz.min(cadence.max_hz);
    requested_hz
        .unwrap_or(0)
        .max(fps.max(1).saturating_mul(cadence.vsyncs_per_frame.max(1)))
        .clamp(floor, cadence.max_hz)
}

/// The name a created display takes when the Deck display has none.
pub const UNNAMED_PANEL: &str = "Deck display";

/// What a Deck display reports about its panel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PanelInput<'a> {
    /// The Deck display's name, untrimmed.
    pub name: &'a str,
    /// Reported width in millimetres; zero or not finite when unknown.
    pub width_mm: f32,
    /// Reported height in millimetres; zero or not finite when unknown.
    pub height_mm: f32,
    /// The Deck display's scale, for a size derived when none is reported.
    pub scale: f32,
    /// The Deck display's colour report, interpreted by the shared rule.
    pub color: Option<arcen_media::display_color::DisplayColor>,
}

/// The panel a created display presents for a Deck display.
#[derive(Debug, Clone, PartialEq)]
pub struct PanelFacts {
    /// Physical width and height in millimetres: the Deck's when it reports
    /// them, otherwise derived from the served pixels and its scale.
    pub size_mm: (u32, u32),
    /// The Deck display's name, trimmed, or [`UNNAMED_PANEL`].
    pub name: String,
    /// The Deck display's colour report.
    pub color: Option<arcen_media::display_color::DisplayColor>,
}

/// The panel facts for a display served at `served` (width, height) pixels,
/// by the size rule the Windows Pier's EDID uses
/// ([`crate::edid::physical_size_mm`]), so every created display gives a
/// Deck panel the same density.
#[must_use]
pub fn panel_facts(input: PanelInput<'_>, served: (u32, u32)) -> PanelFacts {
    let size_mm = crate::edid::physical_size_mm(crate::edid::EdidRequest {
        width: served.0,
        height: served.1,
        refresh_hz: 0,
        width_mm: input.width_mm,
        height_mm: input.height_mm,
        scale: input.scale,
        product_id: 0,
        serial: 0,
        // shared-contract colourless-edid: `physical_size_mm` reads only the
        // size facts; the colour is carried in the panel facts below.
        color: None,
    });
    let name = input.name.trim();
    PanelFacts {
        size_mm,
        name: if name.is_empty() {
            UNNAMED_PANEL.to_owned()
        } else {
            name.to_owned()
        },
        color: input.color,
    }
}

/// Plans `requested` onto one virtual output per monitor, as `generation`.
///
/// Atomic: either every monitor is planned or the whole topology is refused.
///
/// # Errors
///
/// [`VirtualTopologyError`] naming the first refusal.
pub fn plan_virtual_topology(
    requested: &RequestedMonitorTopology,
    generation: TopologyGeneration,
    limits: VirtualOutputLimits,
) -> Result<VirtualTopologyPlan, VirtualTopologyError> {
    let monitors = requested.monitors();
    if monitors.is_empty() || monitors.len() > limits.max_outputs {
        return Err(VirtualTopologyError::TooManyOutputs {
            requested: monitors.len(),
            max: limits.max_outputs,
        });
    }
    for monitor in monitors {
        let display = monitor.client_display_id()?.as_str().to_owned();
        let raw = monitor.monitor();
        let (width, height) = (raw.width_px, raw.height_px);
        if width < limits.min_edge
            || height < limits.min_edge
            || width > limits.max_edge
            || height > limits.max_edge
        {
            return Err(VirtualTopologyError::OutputSize {
                display,
                width,
                height,
            });
        }
        if width % 2 != 0 || height % 2 != 0 {
            return Err(VirtualTopologyError::OddSize {
                display,
                width,
                height,
            });
        }
        if raw.refresh_hz == 0 || raw.refresh_hz > limits.max_refresh_hz {
            return Err(VirtualTopologyError::Refresh {
                display,
                refresh_hz: raw.refresh_hz,
            });
        }
        if raw.rotation != Rotation::Degrees0 && !limits.rotation {
            return Err(VirtualTopologyError::Rotation {
                display,
                rotation: raw.rotation,
            });
        }
    }
    let geometry = place_virtual_roster(requested, RosterOrder::Requested)?;
    if geometry.desktop_width > limits.max_desktop_edge
        || geometry.desktop_height > limits.max_desktop_edge
    {
        return Err(VirtualTopologyError::DesktopTooLarge {
            width: geometry.desktop_width,
            height: geometry.desktop_height,
        });
    }
    let mut outputs = Vec::with_capacity(monitors.len());
    for row in geometry.rows {
        let monitor = &monitors[row.roster_index];
        let raw = monitor.monitor();
        let rect = row.applied_rect;
        let physical_size = PhysicalSize::new(raw.width_px, raw.height_px)
            .map_err(TopologyPlacementError::Region)?;
        outputs.push(VirtualOutputPlan {
            session_monitor_id: row.session_monitor_id,
            client_display_id: row.client_display_id,
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
            refresh_hz: raw.refresh_hz,
            logical_rect: arcen_media::logical_rect_from_layout(row.logical_rect)?,
            physical_size,
            scale: arcen_media::scale120_from_scale(raw.scale)?,
            width_mm: crate::ui_scale::whole_millimetres(raw.width_mm),
            height_mm: crate::ui_scale::whole_millimetres(raw.height_mm),
            rotation: raw.rotation,
            primary: raw.primary,
        });
    }
    Ok(VirtualTopologyPlan {
        generation,
        desktop_width: geometry.desktop_width,
        desktop_height: geometry.desktop_height,
        outputs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_media::{Monitor, MonitorIdentity, RequestedMonitor};

    const LIMITS: VirtualOutputLimits = VirtualOutputLimits {
        max_outputs: 4,
        min_edge: 320,
        max_edge: 8192,
        max_desktop_edge: 16_384,
        max_refresh_hz: 240,
        rotation: false,
    };

    fn monitor(
        id: &str,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        primary: bool,
    ) -> RequestedMonitor {
        let monitor = Monitor {
            identity: MonitorIdentity {
                id: id.to_owned(),
                ..MonitorIdentity::default()
            },
            x,
            y,
            width_px: width,
            height_px: height,
            scale: 1.0,
            refresh_hz: 60,
            rotation: Rotation::Degrees0,
            primary,
            width_mm: 0.0,
            height_mm: 0.0,
            color: None,
        };
        RequestedMonitor::new(monitor, width, height).expect("requested monitor")
    }

    fn topology(monitors: Vec<RequestedMonitor>) -> RequestedMonitorTopology {
        RequestedMonitorTopology::new(monitors).expect("topology")
    }

    fn generation() -> TopologyGeneration {
        TopologyGeneration::new(1).expect("generation")
    }

    fn ids(geometry: &VirtualGeometry) -> Vec<(&str, u16)> {
        geometry
            .rows
            .iter()
            .map(|row| (row.client_display_id.as_str(), row.session_monitor_id.get()))
            .collect()
    }

    #[test]
    fn the_roster_order_decides_the_numbering_and_not_the_places() {
        let roster = topology(vec![
            monitor("left", -1920, 0, 1920, 1080, false),
            monitor("primary", 0, 0, 1920, 1080, true),
            monitor("above", 0, -1080, 1920, 1080, false),
        ]);
        let requested = place_virtual_roster(&roster, RosterOrder::Requested).expect("placed");
        let first = place_virtual_roster(&roster, RosterOrder::PrimaryFirst).expect("placed");
        assert_eq!(ids(&requested), [("left", 1), ("primary", 2), ("above", 3)]);
        assert_eq!(ids(&first), [("primary", 1), ("left", 2), ("above", 3)]);
        let place = |geometry: &VirtualGeometry, id: &str| {
            geometry
                .rows
                .iter()
                .find(|row| row.client_display_id == id)
                .map(|row| (row.signed_rect, row.applied_rect))
        };
        for id in ["left", "primary", "above"] {
            assert_eq!(place(&requested, id), place(&first, id));
        }
    }

    /// The macOS Pier's offset fixture: a 1800x1130 built-in left of and
    /// below a 2560x1440 primary.
    #[test]
    fn a_primary_first_roster_keeps_signed_and_translated_places_apart() {
        let geometry = place_virtual_roster(
            &topology(vec![
                monitor("built-in", -1800, 832, 1800, 1130, false),
                monitor("primary", 0, 0, 2560, 1440, true),
            ]),
            RosterOrder::PrimaryFirst,
        )
        .expect("placed");
        assert_eq!(
            (geometry.desktop_width, geometry.desktop_height),
            (4360, 1962)
        );
        assert_eq!(ids(&geometry), [("primary", 1), ("built-in", 2)]);
        let (primary, built_in) = (&geometry.rows[0], &geometry.rows[1]);
        assert_eq!((primary.applied_rect.x, primary.applied_rect.y), (1800, 0));
        assert_eq!((built_in.applied_rect.x, built_in.applied_rect.y), (0, 832));
        assert_eq!(
            (built_in.signed_rect.x, built_in.signed_rect.y),
            (-1800, 832)
        );
        assert_eq!(
            (built_in.logical_rect.x, built_in.logical_rect.y),
            (-1800, 832)
        );
    }

    const MAC_CADENCE: RefreshCadence = RefreshCadence {
        min_hz: 60,
        max_hz: 120,
        vsyncs_per_frame: 2,
    };

    #[test]
    fn a_created_display_refreshes_at_a_spare_vsync_within_the_cadence() {
        assert_eq!(arranged_hz(0, None, MAC_CADENCE), 60);
        assert_eq!(arranged_hz(30, None, MAC_CADENCE), 60);
        assert_eq!(arranged_hz(45, None, MAC_CADENCE), 90);
        assert_eq!(arranged_hz(60, None, MAC_CADENCE), 120);
        assert_eq!(arranged_hz(u32::MAX, None, MAC_CADENCE), 120);
        assert_eq!(
            arranged_hz(30, Some(100), MAC_CADENCE),
            100,
            "the Deck display's own faster rate"
        );
        assert_eq!(arranged_hz(30, Some(240), MAC_CADENCE), 120);
        assert_eq!(arranged_hz(60, Some(50), MAC_CADENCE), 120);
        assert_eq!(MAC_CADENCE.max_capture_fps(), 60);
        let inverted = RefreshCadence {
            min_hz: 90,
            max_hz: 60,
            vsyncs_per_frame: 0,
        };
        assert_eq!(arranged_hz(10, None, inverted), 60, "never panics");
        assert_eq!(inverted.max_capture_fps(), 60);
    }

    #[test]
    fn panel_facts_take_the_reported_size_or_derive_it_from_the_served_pixels() {
        let reported = panel_facts(
            PanelInput {
                name: "  Studio  ",
                width_mm: 302.0,
                height_mm: 196.0,
                scale: 2.0,
                color: None,
            },
            (1800, 1130),
        );
        assert_eq!(reported.size_mm, (302, 196));
        assert_eq!(reported.name, "Studio");
        let derived = panel_facts(
            PanelInput {
                name: " ",
                width_mm: 0.0,
                height_mm: f32::NAN,
                scale: 2.0,
                color: None,
            },
            (1800, 1130),
        );
        assert_eq!(derived.size_mm, (238, 149));
        assert_eq!(derived.name, UNNAMED_PANEL);
    }

    /// The macOS Pier's mixed-scale fixture: a 1x monitor listed first on the
    /// left, a 2x Retina primary (1440x900 points, 2880x1800 pixels) and a 1x
    /// quarter-turned portrait monitor on the right, 300 points higher.
    #[test]
    fn mixed_scales_and_a_rotation_place_from_the_primary_in_pixels() {
        let retina = {
            let mut placed = monitor("retina", 0, 0, 2880, 1800, true).monitor().clone();
            placed.scale = 2.0;
            RequestedMonitor::new(placed, 1440, 900).expect("retina")
        };
        let portrait = {
            let mut placed = monitor("portrait", 1440, -300, 1080, 1920, false)
                .monitor()
                .clone();
            placed.rotation = Rotation::Degrees90;
            RequestedMonitor::new(placed, 1080, 1920).expect("portrait")
        };
        let geometry = place_virtual_roster(
            &topology(vec![
                monitor("left", -1920, 0, 1920, 1080, false),
                retina,
                portrait,
            ]),
            RosterOrder::PrimaryFirst,
        )
        .expect("placed");
        assert_eq!(
            ids(&geometry),
            [("retina", 1), ("left", 2), ("portrait", 3)]
        );
        let rects = geometry
            .rows
            .iter()
            .map(|row| {
                (
                    (row.signed_rect.x, row.signed_rect.y),
                    (row.logical_rect.x, row.logical_rect.y),
                    (row.applied_rect.x, row.applied_rect.y),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            rects,
            [
                ((0, 0), (0, 0), (1920, 600)),
                ((-1920, 0), (-1920, 0), (0, 600)),
                ((2880, -600), (1440, -300), (4800, 0)),
            ]
        );
        assert_eq!(
            (geometry.desktop_width, geometry.desktop_height),
            (5880, 2400)
        );
    }

    #[test]
    fn the_wayland_plan_is_the_requested_order_geometry() {
        let roster = topology(vec![
            monitor("left", -1920, 0, 1920, 1080, false),
            monitor("primary", 0, 0, 1920, 1080, true),
        ]);
        let plan = plan_virtual_topology(&roster, generation(), LIMITS).expect("plan");
        let geometry = place_virtual_roster(&roster, RosterOrder::Requested).expect("placed");
        for (output, row) in plan.outputs.iter().zip(&geometry.rows) {
            assert_eq!(output.session_monitor_id, row.session_monitor_id);
            assert_eq!(
                (output.x, output.y),
                (row.applied_rect.x, row.applied_rect.y)
            );
        }
    }

    #[test]
    fn side_by_side_outputs_keep_roster_order_and_sizes() {
        let plan = plan_virtual_topology(
            &topology(vec![
                monitor("a", 0, 0, 1920, 1080, true),
                monitor("b", 1920, 0, 1280, 1024, false),
            ]),
            generation(),
            LIMITS,
        )
        .expect("plan");
        assert_eq!((plan.desktop_width, plan.desktop_height), (3200, 1080));
        let rects: Vec<_> = plan
            .outputs
            .iter()
            .map(|output| (output.x, output.y, output.width, output.height))
            .collect();
        assert_eq!(rects, vec![(0, 0, 1920, 1080), (1920, 0, 1280, 1024)]);
        assert_eq!(plan.outputs[1].session_monitor_id.get(), 2);
        assert_eq!(plan.primary_first_order(), vec![0, 1]);
    }

    #[test]
    fn a_monitor_left_of_the_primary_translates_the_desktop_to_the_origin() {
        let plan = plan_virtual_topology(
            &topology(vec![
                monitor("main", 0, 0, 1920, 1080, true),
                monitor("left", -1280, 0, 1280, 800, false),
            ]),
            generation(),
            LIMITS,
        )
        .expect("plan");
        assert_eq!((plan.outputs[0].x, plan.outputs[0].y), (1280, 0));
        assert_eq!((plan.outputs[1].x, plan.outputs[1].y), (0, 0));
        assert_eq!(plan.primary_first_order(), vec![0, 1]);
    }

    #[test]
    fn a_stacked_layout_places_the_second_output_below() {
        let plan = plan_virtual_topology(
            &topology(vec![
                monitor("top", 0, -1080, 1920, 1080, false),
                monitor("bottom", 0, 0, 1920, 1080, true),
            ]),
            generation(),
            LIMITS,
        )
        .expect("plan");
        assert_eq!((plan.outputs[0].x, plan.outputs[0].y), (0, 0));
        assert_eq!((plan.outputs[1].x, plan.outputs[1].y), (0, 1080));
        assert_eq!(plan.primary_first_order(), vec![1, 0]);
        assert_eq!(plan.primary().map(|output| output.y), Some(1080));
    }

    #[test]
    fn four_outputs_are_served_and_five_never_reach_the_planner() {
        let plan = plan_virtual_topology(
            &topology(vec![
                monitor("1", 0, 0, 1920, 1080, true),
                monitor("2", 1920, 0, 1920, 1080, false),
                monitor("3", 0, 1080, 1920, 1080, false),
                monitor("4", 1920, 1080, 1920, 1080, false),
            ]),
            generation(),
            LIMITS,
        )
        .expect("plan");
        assert_eq!((plan.desktop_width, plan.desktop_height), (3840, 2160));
        let two = VirtualOutputLimits {
            max_outputs: 2,
            ..LIMITS
        };
        let refused = plan_virtual_topology(
            &topology(vec![
                monitor("1", 0, 0, 1920, 1080, true),
                monitor("2", 1920, 0, 1920, 1080, false),
                monitor("3", 3840, 0, 1920, 1080, false),
            ]),
            generation(),
            two,
        );
        assert!(matches!(
            refused,
            Err(VirtualTopologyError::TooManyOutputs {
                requested: 3,
                max: 2
            })
        ));
    }

    #[test]
    fn odd_small_and_fast_outputs_are_refused_whole() {
        let odd = plan_virtual_topology(
            &topology(vec![
                monitor("a", 0, 0, 1920, 1080, true),
                monitor("b", 1920, 0, 1281, 1024, false),
            ]),
            generation(),
            LIMITS,
        );
        assert!(matches!(odd, Err(VirtualTopologyError::OddSize { .. })));
        let small = plan_virtual_topology(
            &topology(vec![monitor("a", 0, 0, 200, 200, true)]),
            generation(),
            LIMITS,
        );
        assert!(matches!(
            small,
            Err(VirtualTopologyError::OutputSize { .. })
        ));
        let mut fast = monitor("a", 0, 0, 1920, 1080, true);
        fast.monitor.refresh_hz = 480;
        let fast = plan_virtual_topology(&topology(vec![fast]), generation(), LIMITS);
        assert!(matches!(fast, Err(VirtualTopologyError::Refresh { .. })));
    }

    #[test]
    fn rotation_is_refused_unless_the_host_rotates_virtual_outputs() {
        let mut rotated = monitor("a", 0, 0, 1080, 1920, true);
        rotated.monitor.rotation = Rotation::Degrees90;
        let refused = plan_virtual_topology(&topology(vec![rotated.clone()]), generation(), LIMITS);
        assert!(matches!(
            refused,
            Err(VirtualTopologyError::Rotation { .. })
        ));
        let allowed = VirtualOutputLimits {
            rotation: true,
            ..LIMITS
        };
        let plan = plan_virtual_topology(&topology(vec![rotated]), generation(), allowed)
            .expect("rotation allowed");
        assert_eq!(
            (plan.outputs[0].width, plan.outputs[0].height),
            (1080, 1920)
        );
    }

    #[test]
    fn refresh_scale_and_physical_size_are_kept() {
        let mut hidpi = monitor("retina", 0, 0, 3024, 1964, true);
        hidpi.monitor.scale = 2.0;
        hidpi.monitor.refresh_hz = 120;
        hidpi.monitor.width_mm = 302.4;
        hidpi.monitor.height_mm = 196.4;
        hidpi.logical_width = 1512;
        hidpi.logical_height = 982;
        let plan =
            plan_virtual_topology(&topology(vec![hidpi]), generation(), LIMITS).expect("plan");
        let output = &plan.outputs[0];
        assert_eq!(output.refresh_hz, 120);
        assert_eq!(output.scale.get(), 240);
        assert_eq!((output.width_mm, output.height_mm), (302, 196));
        assert_eq!((output.width, output.height), (3024, 1964));
    }

    #[test]
    fn the_desktop_bound_is_enforced() {
        let tight = VirtualOutputLimits {
            max_desktop_edge: 3000,
            ..LIMITS
        };
        let refused = plan_virtual_topology(
            &topology(vec![
                monitor("a", 0, 0, 1920, 1080, true),
                monitor("b", 1920, 0, 1920, 1080, false),
            ]),
            generation(),
            tight,
        );
        assert!(matches!(
            refused,
            Err(VirtualTopologyError::DesktopTooLarge { width: 3840, .. })
        ));
    }
}
