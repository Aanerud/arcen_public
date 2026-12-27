// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Pure Windows physical multi-monitor topology planner.
//!
//! Maps a validated [`RequestedMonitorTopology`] onto this host's *physical*
//! Windows outputs: exactly one applied output rectangle per requested
//! monitor, drawn from an operator/probe-supplied [`PhysicalOutputInventory`].
//! This module is pure planning logic only — no CCD/`SetDisplayConfig`/NVAPI
//! I/O happens here, and it never mutates the live display. Real output
//! enumeration lives in the Windows Pier's `gpu_probe`/`display`; production
//! callers translate that enumeration into an [`AvailableOutput`] roster and
//! feed it in here.
//!
//! # Stable identity
//!
//! Every output this planner reasons about is identified by its
//! [`AdapterLuid`] (the adapter that owns its display path, which for an
//! indirect display is not the GPU that renders it; see
//! [`AvailableOutput::adapter_luid`]) plus its CCD/`DISPLAYCONFIG` target id
//! (`target_id`) — stable for the lifetime of one Windows session as long as
//! the monitor stays connected and its adapter is not restarted. The
//! monitor's device path ([`AvailableOutput::monitor_path`]) outlives an
//! adapter restart, and a preflight rebinds a plan by it
//! ([`crate::windows_served_outputs::bind_plan_targets`]). [`Self::adapter_output_index`]
//! (the adapter-local `EnumOutputs`/DXGI ordinal), [`Self::global_index`]
//! (the whole-desktop DXGI enumeration ordinal — matches `display::
//! ResolvedOutput::global_index`), and `adapter_name` are all *not* used as
//! identity here: `adapter_output_index`/`global_index` can be reassigned by
//! the driver whenever the attached output set changes anywhere on the host
//! — exactly the instability `display::OutputSelector::GlobalIndex` already
//! documents for this host's existing single-output path — and `adapter_name`
//! alone is ambiguous whenever two adapters share a model string (identical
//! GPUs). No rejection/assignment decision in this module ever keys on any of
//! them.
//!
//! `global_index`/`adapter_output_index`/`adapter_name`/`device_name` are
//! still carried on [`AvailableOutput`]/[`WindowsMonitorPlan`] as the
//! *current-at-probe-time* concrete selector the Windows Pier's `capenc::CapencConfig`
//! needs (it cannot select by LUID directly), but they are snapshots, not
//! identity: [`resolve_capture_selector`] must be called against a **freshly
//! re-probed** [`PhysicalOutputInventory`] immediately before every capture
//! start or restart to obtain a current [`CaptureSelector`], never reused
//! across an enumeration boundary.
//!
//! # Multi-GPU
//!
//! Outputs across different adapters (different [`AdapterLuid`]s) are
//! ordinary inventory entries; target ids are only unique *within* one
//! adapter, so [`PhysicalOutputInventory`] validates uniqueness on the full
//! `(adapter_luid, target_id)` pair, never on `target_id` alone. Assignment
//! itself never assumes a single adapter or a contiguous target id range.
//!
//! # Edge-aware mixed-scale placement
//!
//! Where each monitor lands on the virtual desktop is not this module's own
//! math: it is the shared [`arcen_media::plan_edge_aware_offsets`] primitive,
//! the same one the Linux planner uses. Starting from the primary, a monitor
//! that logically touches an already-placed neighbor (a shared full edge with
//! perpendicular-axis overlap) is placed flush against that neighbor's own
//! already-computed host-pixel footprint, using the *neighbor's* scale for the
//! shared edge's cross-axis offset. A chain of differently scaled monitors
//! therefore stays gap-free and overlap-free no matter how many hops separate
//! it from the primary.
//!
//! This replaces the earlier global-primary-scale placement, which converted
//! every monitor's *absolute* logical offset from the primary with a single
//! scale derived from the primary alone. That stayed exact only while every
//! monitor shared the primary's scale; from the second hop onwards a
//! mixed-scale chain accumulated either a gap (a high-scale primary
//! over-converting a lower-scale neighbor's offset) or an overlap (the
//! inverse), and a differently scaled monitor placed directly left of or above
//! the primary landed on top of it.
//!
//! A monitor with no touching path back to the primary — a genuine gap in the
//! client's logical layout, or a Deck monitor the offer left out between it
//! and the primary — is moved flush against the monitors already placed, on
//! its own side, because Windows keeps no gap: it set a portrait monitor
//! planned at x -4700 at -1692 (#968). It keeps its other coordinate when
//! that still meets a placed monitor.
//!
//! # Signed Windows virtual-desktop coordinates
//!
//! Unlike an Xorg/RandR screen (which must start at a non-negative origin),
//! the Windows virtual desktop is natively signed and the OS itself always
//! anchors the *primary* display's own origin at `(0, 0)` — `GetSystemMetrics
//! (SM_XVIRTUALSCREEN/SM_YVIRTUALSCREEN)` can be negative for a monitor above
//! or left of the primary, but the primary's own desktop rectangle is never
//! moved off `(0, 0)`. [`plan_topology`] never translates a computed layout
//! to a non-negative origin (that would drag the primary away from `(0, 0)`
//! whenever any monitor sits above/left of it) and instead requires the
//! client's declared primary to already be at logical `(0, 0)`, rejecting the
//! request otherwise (see [`WindowsTopologyError::PrimaryNotAtLogicalOrigin`]).
//! [`WindowsTopologyPlan::desktop_x`]/[`WindowsTopologyPlan::desktop_y`] may
//! therefore be negative.

use arcen_media::{
    AppliedMonitor, AppliedMonitorTopology, AppliedPoint, AppliedRect, AppliedRegionSet,
    AppliedSize, LayoutBounds, LayoutRect, LogicalRect, MediaContractError, OriginPolicy,
    OutputIdentity, PhysicalSize, RegionContractError, RegionGeneration, RegionId, RegionPlacement,
    RegionSet, RequestedMonitor, RequestedMonitorTopology, Rotation, Scale120, SessionMonitorId,
    StreamPadding, TopologyGeneration, TopologyPlacementError, TransformConvention,
};

use crate::ui_scale::{OutputScaleFacts, WindowsUiScale, whole_millimetres};

/// A Windows adapter LUID (`LUID`: `LowPart`, `HighPart`), the stable
/// identity of the adapter that owns an output for one boot.
///
/// The layout is Win32's own, so the Windows Pier hands this value straight
/// to NVAPI/DXGI out-parameters; nothing here reads the OS.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AdapterLuid {
    pub low_part: u32,
    pub high_part: i32,
}

/// Explicit shared transform convention for this planner: Windows CCD source
/// modes are already in rotated desktop coordinates, while the target keeps a
/// native signal mode plus `DISPLAYCONFIG_PATH_TARGET_INFO::rotation`.
/// Captured/READY regions therefore use compositor-oriented source extents.
const TRANSFORM_CONVENTION: TransformConvention = TransformConvention::AlreadyCompositorOriented;
/// Explicit shared origin policy for this planner: the Windows virtual desktop
/// is natively signed and the OS anchors the primary's own origin at `(0, 0)`,
/// so a computed layout is never translated to a non-negative origin.
const ORIGIN_POLICY: OriginPolicy = OriginPolicy::PreserveSigned;

/// The widest Windows desktop a layout may span: window and pointer
/// messages carry signed 16-bit desktop coordinates. The encoder's own
/// ceiling is not a desktop limit: each display is captured and encoded on
/// its own, and encoder admission checks each display's size.
pub const MAX_VIRTUAL_DESKTOP_DIMENSION_PX: u32 = 32_767;

/// One exact mode a physical output can be driven at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

/// Whether an output listing `offered_hz` runs at the refresh a Deck names
/// as `wanted_hz`: the same whole hertz, or one lower.
///
/// Windows enumerates refresh rates as whole hertz rounded down
/// (`DEVMODEW::dmDisplayFrequency`): a 2560x1440 panel whose native timing
/// runs at 59.951 Hz is offered as 2560x1440@59, while a Deck names its
/// 60 Hz display (or a 59.94 Hz one) as 60 (#465).
#[must_use]
pub const fn same_refresh(offered_hz: u32, wanted_hz: u32) -> bool {
    offered_hz == wanted_hz || offered_hz.saturating_add(1) == wanted_hz
}

/// Whether a fixed `offered` mode serves a Deck display of `wanted` exactly
/// within one line, and the padding that takes: at the same refresh
/// ([`same_refresh`]), either the Deck's size itself (padded only where it
/// is odd) or the Deck's even size less one column, one row or both, which
/// the stream pads back with black lines at the right and bottom
/// ([`StreamPadding::to_even`]).
///
/// Every desktop pixel then reaches the Deck one to one, at the panel's own
/// timing: nothing is scaled, on the stream or at the desk, and only the
/// padding line is not the desktop's. A panel whose 60 Hz mode is
/// 2560x1439, with 2560x1440 only at 30 Hz, serves a 2560x1440@60 display
/// so (#499).
#[must_use]
pub fn exact_within_one_line(offered: OutputMode, wanted: OutputMode) -> Option<StreamPadding> {
    if !same_refresh(offered.refresh_hz, wanted.refresh_hz) {
        return None;
    }
    let padding = StreamPadding::to_even(offered.width, offered.height);
    let size = (offered.width, offered.height);
    (size == (wanted.width, wanted.height)
        || padding.padded(offered.width, offered.height) == (wanted.width, wanted.height))
        .then_some(padding)
}

/// A rectangle of a path's desktop image, edges exclusive at the right and
/// bottom (Windows' `RECTL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ImageRect {
    /// The whole of a `width` x `height` surface.
    #[must_use]
    pub fn whole(width: u32, height: u32) -> Self {
        Self {
            left: 0,
            top: 0,
            right: i32::try_from(width).unwrap_or(i32::MAX),
            bottom: i32::try_from(height).unwrap_or(i32::MAX),
        }
    }
}

/// How Windows shows a source's desktop on a display path
/// (`DISPLAYCONFIG_DESKTOP_IMAGE_INFO`): the path's source surface, where
/// the desktop image is placed in it, and which part of the desktop is
/// shown. A desktop shown one to one has all three the desktop's size; a
/// desktop Windows scales (a 1280x720 desktop on a display it keeps at its
/// 1920x1080 timing) has a 1920x1080 surface and region and a 1280x720 clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopImage {
    pub path_source: (u32, u32),
    pub region: ImageRect,
    pub clip: ImageRect,
}

impl DesktopImage {
    /// Whether this image shows a `source`-sized desktop one to one.
    #[must_use]
    pub fn one_to_one(&self, source: (u32, u32)) -> bool {
        let whole = ImageRect::whole(source.0, source.1);
        self.path_source == source && self.region == whole && self.clip == whole
    }
}

/// The desktop image a display path has, by its index in the mode table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathDesktopImage {
    /// The path names none (`desktopModeInfoIdx` invalid).
    Absent,
    /// The path names a mode that is not a desktop image.
    Unreadable,
    Present(DesktopImage),
}

/// What a planned display path keeps of the timing and desktop image
/// Windows had on it when its source becomes the plan's
/// ([`retarget_path`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathRetarget {
    /// The timing and desktop image already show the planned source one to
    /// one.
    Keep,
    /// The timing fits and the image's surface is the planned source's
    /// size, but Windows was scaling another desktop size into it: the
    /// image is made the whole source, one to one, under the same timing.
    OneToOneImage,
    /// Neither fits: both indices are left invalid and `SetDisplayConfig`
    /// (`SDC_ALLOW_CHANGES`) chooses a timing and image for the new source.
    LeaveToWindows,
}

/// What a planned display path keeps when its source mode becomes `source`
/// shown at the timing `target`, given the path's current timing (`timing`,
/// the active size of its target mode, `None` when it names none) and
/// desktop image.
///
/// A source resized under a timing or desktop image of another size is a
/// configuration Windows refuses with `ERROR_INVALID_PARAMETER` (87): a
/// dummy plug running a 2560x1440 desktop asked for a 1920x1080 source under
/// its old timing and image, and a virtual display Windows kept at its
/// 1920x1080 timing while scaling a 1280x720 desktop into it (#620: the
/// image's surface was 1920x1080, its clip the old 1280x720 desktop). Only an
/// image that shows the planned source one to one is applied.
#[must_use]
pub fn retarget_path(
    timing: Option<(u32, u32)>,
    image: PathDesktopImage,
    source: (u32, u32),
    target: (u32, u32),
) -> PathRetarget {
    if timing != Some(target) {
        return PathRetarget::LeaveToWindows;
    }
    match image {
        PathDesktopImage::Absent => PathRetarget::Keep,
        PathDesktopImage::Present(image) if image.one_to_one(source) => PathRetarget::Keep,
        PathDesktopImage::Present(image) if image.path_source == source => {
            PathRetarget::OneToOneImage
        }
        PathDesktopImage::Present(_) | PathDesktopImage::Unreadable => PathRetarget::LeaveToWindows,
    }
}

/// How a physical output's drivable modes are bounded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputModeCapability {
    /// A GPU/driver path (matching this host's existing NVAPI custom-timing
    /// path in `nvapi.rs`/`display.rs`'s `DisplayPolicy::ExactIsolated`) that
    /// can synthesize any mode inside these inclusive bounds.
    CustomTimingCapable {
        min_width: u32,
        max_width: u32,
        min_height: u32,
        max_height: u32,
        min_refresh_hz: u32,
        max_refresh_hz: u32,
    },
    /// A fixed enumerated mode list (matching this host's existing
    /// `DisplayPolicy::Negotiated`-family non-NVIDIA path): this output can
    /// only be driven at exactly one of these modes.
    FixedModes(Vec<OutputMode>),
}

impl OutputModeCapability {
    /// Whether driving this output at `mode` needs a *synthesized* timing
    /// (this host's NVAPI custom-timing path) rather than a mode the display
    /// driver already enumerates.
    ///
    /// Only [`Self::CustomTimingCapable`] outputs are ever driven at a mode
    /// the driver does not enumerate, so they always keep this host's
    /// existing NVAPI path. A [`Self::FixedModes`] output is by construction
    /// only ever planned at one of its own enumerated modes, which the
    /// vendor-neutral CCD apply can set on its own.
    #[must_use]
    pub const fn requires_custom_timing(&self) -> bool {
        matches!(self, Self::CustomTimingCapable { .. })
    }

    /// The mode this output is driven at for a request of `wanted`: `wanted`
    /// itself when the output offers it; else, on a fixed list, a mode that
    /// serves it exactly within one line ([`exact_within_one_line`]): the
    /// same size one hertz lower (#465), then a mode one line short at the
    /// same hertz, then one line short one hertz lower (#499).
    ///
    /// Refusing those as "no supported mode" showed Match My Layout as never
    /// exact on such panels, although every desktop pixel reached the Deck.
    fn matching_mode(&self, wanted: OutputMode) -> Option<OutputMode> {
        match self {
            Self::FixedModes(modes) => modes
                .iter()
                .copied()
                .filter(|mode| exact_within_one_line(*mode, wanted).is_some())
                .min_by_key(|mode| {
                    (
                        (mode.width, mode.height) != (wanted.width, wanted.height),
                        mode.refresh_hz != wanted.refresh_hz,
                    )
                }),
            Self::CustomTimingCapable { .. } => self.supports_custom(wanted).then_some(wanted),
        }
    }

    /// The refresh rates this output offers at `width`x`height`, for a
    /// refusal to name; empty for a custom-timing output or a size it does
    /// not offer.
    fn refreshes_at(&self, width: u32, height: u32) -> Vec<u32> {
        let Self::FixedModes(modes) = self else {
            return Vec::new();
        };
        let mut refreshes: Vec<u32> = modes
            .iter()
            .filter(|mode| mode.width == width && mode.height == height)
            .map(|mode| mode.refresh_hz)
            .collect();
        refreshes.sort_unstable();
        refreshes.dedup();
        refreshes
    }

    fn supports_custom(&self, mode: OutputMode) -> bool {
        match self {
            Self::CustomTimingCapable {
                min_width,
                max_width,
                min_height,
                max_height,
                min_refresh_hz,
                max_refresh_hz,
            } => {
                mode.width >= *min_width
                    && mode.width <= *max_width
                    && mode.height >= *min_height
                    && mode.height <= *max_height
                    && mode.refresh_hz >= *min_refresh_hz
                    && mode.refresh_hz <= *max_refresh_hz
            }
            Self::FixedModes(_) => false,
        }
    }

    fn is_empty(&self) -> bool {
        matches!(self, Self::FixedModes(modes) if modes.is_empty())
    }
}

/// One physical Windows output available to plan against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableOutput {
    /// Stable identity component: the adapter that owns this output's
    /// display path, as Windows' display configuration names it
    /// (`DISPLAYCONFIG_PATH_TARGET_INFO::adapterId`). For a GPU's own
    /// connector it is that GPU. For an indirect display (an `IddCx` driver
    /// such as a virtual display driver) it is the indirect display adapter,
    /// not the GPU that renders it, which DXGI lists the output under
    /// (`adapter_name`, `global_index`): a plan bound by the GPU's LUID
    /// names no display path Windows knows (#606).
    pub adapter_luid: AdapterLuid,
    /// Stable identity component: this output's CCD/`DISPLAYCONFIG` target id
    /// on `adapter_luid`. Unique only within one adapter.
    pub target_id: u32,
    /// The monitor on this target as Windows names it for good: its device
    /// interface path (`DISPLAYCONFIG_TARGET_DEVICE_NAME::monitorDevicePath`).
    /// It survives what `\\.\DISPLAYn` names and adapter LUIDs do not: an
    /// indirect display driver restarting its adapter, or Windows renumbering
    /// its sources. `None` when Windows reports none.
    pub monitor_path: Option<String>,
    /// Adapter-local `EnumOutputs`/DXGI ordinal, as of this inventory's probe
    /// time. Current-selector use only — never stable identity, and never
    /// used as a re-resolution key (see module documentation).
    pub adapter_output_index: u32,
    /// Exact, case-insensitive DXGI adapter description, matching
    /// `config::DesktopConfig::adapter`. Diagnostics use only: two adapters
    /// of the same model share this string, so it is never sufficient to
    /// disambiguate an output on its own.
    pub adapter_name: String,
    /// Whole-desktop DXGI enumeration ordinal, as of this inventory's probe
    /// time — matches `display::ResolvedOutput::global_index`, the actual
    /// value the Windows Pier's `capenc::CapencConfig::output_index` needs. Current
    /// selector use only, same re-resolution requirement as
    /// `adapter_output_index`.
    pub global_index: u32,
    /// Current DXGI device name, matching `display::ResolvedOutput::
    /// device_name`, as of this inventory's probe time. Current-selector use
    /// only.
    pub device_name: String,
    pub mode_capability: OutputModeCapability,
    /// Whether this CCD target should use panel rotation or a Pier-owned
    /// native timing for portrait outputs.
    pub ccd_output_kind: crate::windows_multi_monitor::WindowsCcdOutputKind,
    /// Non-empty set of rotations this output's assigned pipe/CRTC can apply.
    pub supported_rotations: Vec<Rotation>,
    /// Current attached desktop rectangle and refresh, captured by the same
    /// interactive-session probe that supplied the current DXGI selectors.
    pub current_x: i32,
    pub current_y: i32,
    pub current_width: u32,
    pub current_height: u32,
    pub current_refresh_hz: u32,
    pub primary: bool,
}

/// The output a provider made for one requested monitor (an NVIDIA
/// headless display whose EDID was written for it), by stable identity.
/// The planners put that monitor on that output, whatever order Windows
/// enumerates its outputs in (#968).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorOutputBinding {
    pub client_display_id: String,
    pub adapter_luid: AdapterLuid,
    pub target_id: u32,
}

/// Typed rejection building/using a [`PhysicalOutputInventory`] or planning a
/// topology onto one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowsTopologyError {
    /// No physical outputs were supplied to plan against.
    EmptyInventory,
    /// An inventory entry declared no drivable modes.
    OutputHasNoModes {
        adapter_luid: AdapterLuid,
        target_id: u32,
    },
    /// An inventory entry declared no supported rotations.
    OutputHasNoRotations {
        adapter_luid: AdapterLuid,
        target_id: u32,
    },
    /// Two inventory entries share the same `(adapter_luid, target_id)`.
    DuplicateOutputInInventory {
        adapter_luid: AdapterLuid,
        target_id: u32,
    },
    /// The requested monitor count exceeds the available physical output
    /// count.
    InsufficientOutputs { requested: usize, available: usize },
    /// The client's declared primary monitor is not at logical `(0, 0)`.
    /// Windows always anchors the primary display's own desktop origin at
    /// `(0, 0)` (see the module documentation's "Signed Windows
    /// virtual-desktop coordinates" section); this host requires the
    /// client's request to already agree, rather than silently
    /// re-centering it.
    PrimaryNotAtLogicalOrigin { x: i32, y: i32 },
    /// A monitor's requested exact mode matches no supported mode on its
    /// assigned output.
    NoMatchingMode {
        client_display_id: String,
        width: u32,
        height: u32,
        refresh_hz: u32,
        /// The refresh rates the output offers at this size (empty: none,
        /// or a custom-timing output), so a refusal says why.
        offered_refresh_hz: Vec<u32>,
    },
    /// A monitor's output offers its size only one line short (#499), and
    /// another monitor touches the edge the shorter desktop would lose.
    LineShortBesideAnother {
        client_display_id: String,
        width: u32,
        height: u32,
        offered_width: u32,
        offered_height: u32,
    },
    /// A monitor's requested rotation exceeds its assigned output's
    /// capability.
    UnsupportedRotation {
        client_display_id: String,
        rotation: Rotation,
    },
    /// The planned bounding desktop exceeds this tranche's encode ceiling.
    DesktopTooLarge { width: u32, height: u32 },
    /// The requested/applied topology violated a shared media contract
    /// invariant.
    InvalidTopology(MediaContractError),
    /// A requested presentation scale could not be represented in the shared
    /// 1/120 scale domain.
    RegionScaleOutOfRange(String),
    /// The committed Windows topology could not be represented by the shared
    /// region aggregate.
    InvalidRegion(RegionContractError),
    /// The shared topology placement primitives rejected this layout.
    Placement(TopologyPlacementError),
    /// The inventory binds monitors to the outputs made for them, and this
    /// monitor's output is not among them.
    UnboundMonitor { client_display_id: String },
    /// The bindings give this monitor more than one output, or give its
    /// output to another monitor too.
    AmbiguousBinding { client_display_id: String },
}

impl From<TopologyPlacementError> for WindowsTopologyError {
    /// Preserves this planner's existing typed rejections: shared contract and
    /// region failures keep mapping to [`Self::InvalidTopology`] and
    /// [`Self::InvalidRegion`] exactly as they did before the shared
    /// primitives were adopted.
    fn from(value: TopologyPlacementError) -> Self {
        match value {
            TopologyPlacementError::Contract(error) => Self::InvalidTopology(error),
            TopologyPlacementError::Region(error) => Self::InvalidRegion(error),
            other => Self::Placement(other),
        }
    }
}

impl std::fmt::Display for WindowsTopologyError {
    #[allow(clippy::too_many_lines, reason = "one arm per refusal")]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyInventory => {
                formatter.write_str("no physical outputs are available to plan against")
            }
            Self::OutputHasNoModes {
                adapter_luid,
                target_id,
            } => write!(
                formatter,
                "output target {target_id} on adapter {adapter_luid:?} declares no supported modes"
            ),
            Self::OutputHasNoRotations {
                adapter_luid,
                target_id,
            } => write!(
                formatter,
                "output target {target_id} on adapter {adapter_luid:?} declares no supported rotations"
            ),
            Self::DuplicateOutputInInventory {
                adapter_luid,
                target_id,
            } => write!(
                formatter,
                "duplicate output target {target_id} on adapter {adapter_luid:?} in inventory"
            ),
            Self::InsufficientOutputs {
                requested,
                available,
            } => write!(
                formatter,
                "requested {requested} monitors but only {available} physical outputs are available"
            ),
            Self::PrimaryNotAtLogicalOrigin { x, y } => write!(
                formatter,
                "declared primary monitor is at logical ({x}, {y}), not (0, 0), which this host requires"
            ),
            Self::NoMatchingMode {
                client_display_id,
                width,
                height,
                refresh_hz,
                offered_refresh_hz,
            } => {
                write!(
                    formatter,
                    "monitor {client_display_id:?} requests {width}x{height}@{refresh_hz}hz, which matches no supported mode on its assigned output"
                )?;
                if offered_refresh_hz.is_empty() {
                    write!(formatter, " (it offers no {width}x{height} mode)")
                } else {
                    let offered = offered_refresh_hz
                        .iter()
                        .map(|hz| format!("{hz}hz"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    write!(formatter, " (it offers {width}x{height} at {offered})")
                }
            }
            Self::LineShortBesideAnother {
                client_display_id,
                width,
                height,
                offered_width,
                offered_height,
            } => write!(
                formatter,
                "monitor {client_display_id:?} requests {width}x{height}, which its assigned output offers only as {offered_width}x{offered_height}, and another monitor touches the edge that desktop would lose"
            ),
            Self::UnsupportedRotation {
                client_display_id,
                rotation,
            } => write!(
                formatter,
                "monitor {client_display_id:?} requests rotation {rotation:?}, which its assigned output does not support"
            ),
            Self::DesktopTooLarge { width, height } => write!(
                formatter,
                "planned desktop {width}x{height} exceeds the maximum {MAX_VIRTUAL_DESKTOP_DIMENSION_PX}x{MAX_VIRTUAL_DESKTOP_DIMENSION_PX}"
            ),
            Self::InvalidTopology(error) => {
                write!(formatter, "requested/applied topology is invalid: {error}")
            }
            Self::RegionScaleOutOfRange(id) => {
                write!(
                    formatter,
                    "monitor {id:?} scale cannot be represented in shared Scale120 units"
                )
            }
            Self::InvalidRegion(error) => {
                write!(
                    formatter,
                    "shared region contract rejected the Windows topology: {error}"
                )
            }
            Self::Placement(error) => {
                write!(
                    formatter,
                    "shared topology placement rejected the Windows layout: {error}"
                )
            }
            Self::UnboundMonitor { client_display_id } => write!(
                formatter,
                "monitor {client_display_id:?} has no output made for it among this host's outputs"
            ),
            Self::AmbiguousBinding { client_display_id } => write!(
                formatter,
                "monitor {client_display_id:?} is bound to more than one output, or shares its output with another monitor"
            ),
        }
    }
}

impl std::error::Error for WindowsTopologyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidTopology(error) => Some(error),
            Self::InvalidRegion(error) => Some(error),
            Self::Placement(error) => Some(error),
            _ => None,
        }
    }
}

impl From<MediaContractError> for WindowsTopologyError {
    fn from(error: MediaContractError) -> Self {
        Self::InvalidTopology(error)
    }
}

impl From<RegionContractError> for WindowsTopologyError {
    fn from(error: RegionContractError) -> Self {
        Self::InvalidRegion(error)
    }
}

/// Validated, ordered inventory of physical Windows outputs available to
/// plan against. Order is significant: outputs are assigned to requested
/// monitors in inventory order (primary first), so callers list preferred
/// outputs first (e.g. the operator-configured/probed adapter order), unless
/// [`Self::with_bindings`] names the output each monitor goes on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalOutputInventory {
    outputs: Vec<AvailableOutput>,
    /// `Some` once [`Self::with_bindings`] made bindings required: every
    /// requested monitor must then have exactly one output of its own.
    bindings: Option<Vec<MonitorOutputBinding>>,
}

impl PhysicalOutputInventory {
    /// Validates a physical output roster.
    ///
    /// # Errors
    ///
    /// Returns an error when the roster is empty, an entry declares no
    /// modes/rotations, or two entries share the same
    /// `(adapter_luid, target_id)`.
    pub fn new(outputs: Vec<AvailableOutput>) -> Result<Self, WindowsTopologyError> {
        if outputs.is_empty() {
            return Err(WindowsTopologyError::EmptyInventory);
        }
        let mut seen = std::collections::BTreeSet::new();
        for output in &outputs {
            if output.mode_capability.is_empty() {
                return Err(WindowsTopologyError::OutputHasNoModes {
                    adapter_luid: output.adapter_luid,
                    target_id: output.target_id,
                });
            }
            if output.supported_rotations.is_empty() {
                return Err(WindowsTopologyError::OutputHasNoRotations {
                    adapter_luid: output.adapter_luid,
                    target_id: output.target_id,
                });
            }
            let key = (
                output.adapter_luid.low_part,
                output.adapter_luid.high_part,
                output.target_id,
            );
            if !seen.insert(key) {
                return Err(WindowsTopologyError::DuplicateOutputInInventory {
                    adapter_luid: output.adapter_luid,
                    target_id: output.target_id,
                });
            }
        }
        Ok(Self {
            outputs,
            bindings: None,
        })
    }

    /// This inventory with each monitor planned onto its own output, matched
    /// by `(adapter_luid, target_id)`, never by inventory position. The
    /// bindings are then required: a monitor with no binding, more than one,
    /// an output missing from the inventory, or an output another monitor is
    /// bound to is refused, even when `bindings` is empty (#968).
    #[must_use]
    pub fn with_bindings(mut self, bindings: Vec<MonitorOutputBinding>) -> Self {
        self.bindings = Some(bindings);
        self
    }

    /// The output bound to the monitor `client_display_id`
    /// ([`Self::with_bindings`]); `None` when none is.
    #[must_use]
    pub fn bound_output(&self, client_display_id: &str) -> Option<&AvailableOutput> {
        let binding = self
            .bindings
            .as_ref()?
            .iter()
            .find(|binding| binding.client_display_id == client_display_id)?;
        self.outputs.iter().find(|output| {
            (output.adapter_luid, output.target_id) == (binding.adapter_luid, binding.target_id)
        })
    }

    /// The outputs in the order the planners give them to `requested`
    /// ([`assignment_order`]): each monitor's bound output first, then the
    /// rest. Without required bindings, the inventory as it is.
    fn assigned(
        &self,
        requested: &RequestedMonitorTopology,
    ) -> Result<std::borrow::Cow<'_, Self>, WindowsTopologyError> {
        let Some(bindings) = self.bindings.as_ref() else {
            return Ok(std::borrow::Cow::Borrowed(self));
        };
        let mut outputs: Vec<AvailableOutput> = Vec::with_capacity(self.outputs.len());
        for index in assignment_order(requested) {
            let id = &requested.monitors()[index].monitor().identity.id;
            let unbound = || WindowsTopologyError::UnboundMonitor {
                client_display_id: id.clone(),
            };
            let ambiguous = || WindowsTopologyError::AmbiguousBinding {
                client_display_id: id.clone(),
            };
            let mut own = bindings
                .iter()
                .filter(|binding| &binding.client_display_id == id);
            let binding = own.next().ok_or_else(unbound)?;
            if own.next().is_some() {
                return Err(ambiguous());
            }
            let output = self
                .outputs
                .iter()
                .find(|output| {
                    (output.adapter_luid, output.target_id)
                        == (binding.adapter_luid, binding.target_id)
                })
                .ok_or_else(unbound)?;
            if outputs.contains(output) {
                return Err(ambiguous());
            }
            outputs.push(output.clone());
        }
        let rest = self
            .outputs
            .iter()
            .filter(|output| !outputs.contains(output));
        let rest = rest.cloned().collect::<Vec<_>>();
        outputs.extend(rest);
        Self::new(outputs).map(std::borrow::Cow::Owned)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.outputs.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.outputs.is_empty()
    }

    #[must_use]
    pub fn outputs(&self) -> &[AvailableOutput] {
        &self.outputs
    }

    /// Resolves a stable `(adapter_luid, target_id)` binding against this
    /// inventory's current entries.
    ///
    /// Callers performing an actual capture start/restart must pass a
    /// **freshly re-probed** inventory here — never the one a topology plan
    /// was originally built against — since [`AvailableOutput::global_index`]
    /// /`adapter_output_index`/`device_name` are only valid as of one probe.
    ///
    /// # Errors
    ///
    /// Returns [`CaptureSelectorError::MissingBinding`] when no entry matches,
    /// or [`CaptureSelectorError::AmbiguousBinding`] when more than one does
    /// (a defense-in-depth guard; a validated inventory's `(adapter_luid,
    /// target_id)` uniqueness already prevents this in practice).
    pub fn resolve(
        &self,
        adapter_luid: AdapterLuid,
        target_id: u32,
    ) -> Result<CaptureSelector, CaptureSelectorError> {
        resolve_capture_selector(&self.outputs, adapter_luid, target_id)
    }
}

/// A validated, freshly re-resolved mapping from one stable
/// `(adapter_luid, target_id)` binding to today's concrete capenc selectors.
///
/// Because the Windows Pier's `capenc::CapencConfig` cannot select an output by LUID
/// directly, this must be re-derived from a **freshly re-probed**
/// [`PhysicalOutputInventory`] immediately before every capture start or
/// restart attempt — never cached across an enumeration boundary — via
/// [`resolve_capture_selector`]/[`PhysicalOutputInventory::resolve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSelector {
    pub adapter_luid: AdapterLuid,
    pub target_id: u32,
    /// Current whole-desktop DXGI enumeration ordinal — the actual value
    /// `CapencConfig::output_index` must be set to.
    pub global_index: u32,
    pub adapter_name: String,
    pub adapter_output_index: u32,
    pub device_name: String,
}

/// Typed rejection resolving a stable `(adapter_luid, target_id)` binding
/// against a freshly probed inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureSelectorError {
    /// No output in the fresh inventory matches this binding — e.g. the
    /// monitor was unplugged, or its owning adapter is gone. Fail closed:
    /// never fall back to a stale or positional selector.
    MissingBinding {
        adapter_luid: AdapterLuid,
        target_id: u32,
    },
    /// More than one output in the fresh inventory matches this binding.
    /// `(adapter_luid, target_id)` is unique by construction in any
    /// [`PhysicalOutputInventory`] built via [`PhysicalOutputInventory::new`],
    /// so this is a defense-in-depth guard, not a case normal production
    /// input can reach — and it is never resolved by falling back to
    /// `adapter_name`, which identical-model adapters can share.
    AmbiguousBinding {
        adapter_luid: AdapterLuid,
        target_id: u32,
        matches: usize,
    },
}

impl std::fmt::Display for CaptureSelectorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingBinding {
                adapter_luid,
                target_id,
            } => write!(
                formatter,
                "output target {target_id} on adapter {adapter_luid:?} is no longer present in the fresh output inventory"
            ),
            Self::AmbiguousBinding {
                adapter_luid,
                target_id,
                matches,
            } => write!(
                formatter,
                "output target {target_id} on adapter {adapter_luid:?} matched {matches} entries in the fresh output inventory"
            ),
        }
    }
}

impl std::error::Error for CaptureSelectorError {}

/// Resolves a stable `(adapter_luid, target_id)` binding against `outputs` —
/// a fresh probe result, not necessarily the inventory a plan was originally
/// built against. Matches strictly on the stable identity pair; `adapter_name`
/// alone is never sufficient (identical-model adapters can share it) and is
/// never consulted here.
///
/// # Errors
///
/// Returns [`CaptureSelectorError::MissingBinding`] when no entry matches, or
/// [`CaptureSelectorError::AmbiguousBinding`] when more than one does.
pub fn resolve_capture_selector(
    outputs: &[AvailableOutput],
    adapter_luid: AdapterLuid,
    target_id: u32,
) -> Result<CaptureSelector, CaptureSelectorError> {
    let mut matches = outputs.iter().filter(|candidate| {
        candidate.adapter_luid == adapter_luid && candidate.target_id == target_id
    });
    let Some(first) = matches.next() else {
        return Err(CaptureSelectorError::MissingBinding {
            adapter_luid,
            target_id,
        });
    };
    let extra = matches.count();
    if extra > 0 {
        return Err(CaptureSelectorError::AmbiguousBinding {
            adapter_luid,
            target_id,
            matches: extra + 1,
        });
    }
    Ok(CaptureSelector {
        adapter_luid,
        target_id,
        global_index: first.global_index,
        adapter_name: first.adapter_name.clone(),
        adapter_output_index: first.adapter_output_index,
        device_name: first.device_name.clone(),
    })
}

/// One applied physical output binding, in host virtual-desktop pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsMonitorPlan {
    pub session_monitor_id: SessionMonitorId,
    pub client_display_id: String,
    /// Stable identity: see the module documentation.
    pub adapter_luid: AdapterLuid,
    pub target_id: u32,
    /// See [`AvailableOutput::monitor_path`].
    pub monitor_path: Option<String>,
    /// Current-selector snapshot as of planning time only; never stable
    /// identity, and never used directly for a capture start/restart without
    /// first re-resolving via [`resolve_capture_selector`].
    pub adapter_output_index: u32,
    pub adapter_name: String,
    /// Current whole-desktop DXGI enumeration ordinal, as of planning time
    /// only — see [`AvailableOutput::global_index`].
    pub global_index: u32,
    /// Current DXGI device name, as of planning time only — see
    /// [`AvailableOutput::device_name`].
    pub device_name: String,
    /// Host virtual-desktop horizontal origin. Signed: may be negative for a
    /// monitor placed above/left of the primary (see the module
    /// documentation's "Signed Windows virtual-desktop coordinates"
    /// section). Always exactly `0` for the primary monitor.
    pub x: i32,
    /// Host virtual-desktop vertical origin. Signed; same primary-at-`0`
    /// guarantee as `x`.
    pub y: i32,
    /// Windows CCD source mode: the desktop footprint. For 90/270-degree
    /// targets this is the already-rotated portrait desktop surface, not the
    /// native target timing. Captured and streamed padded to even
    /// ([`Self::stream_size`]).
    pub width: u32,
    pub height: u32,
    /// Exact native target timing this output must be set to before CCD
    /// applies `rotation`. For 90/270-degree targets this is swapped relative
    /// to `width`/`height`, allowing a landscape EDID mode plus rotation to
    /// serve a portrait desktop source.
    pub mode_width: u32,
    pub mode_height: u32,
    /// Requested logical desktop rectangle retained in shared fixed-point
    /// units so region input never re-derives it from applied pixels.
    pub logical_rect: LogicalRect,
    /// Requested presentation scale in the shared 1/120 representation:
    /// the stream's logical-to-physical ratio, for regions. Never the UI
    /// scale (see `ui_scale`).
    pub scale: Scale120,
    /// The Windows UI scale this monitor is given: the client's request
    /// from the millimetres it advertised (its Remote UI scale), and the
    /// Windows step that serves it.
    pub ui_scale: WindowsUiScale,
    pub refresh_hz: u32,
    pub rotation: Rotation,
    pub primary: bool,
    /// Whether this monitor's output is driven through the NVAPI
    /// synthesized-timing path ([`OutputModeCapability::CustomTimingCapable`]).
    /// A fixed-mode output in the same plan is set through CCD at one of its
    /// own modes, whatever the other monitors need.
    pub custom_timing: bool,
    /// Deck display colour contract for the physical output this monitor is
    /// mapped onto, when the Deck reported one.
    pub color: Option<arcen_media::display_color::DisplayColor>,
}

/// Complete Windows physical topology plan for one committed
/// [`TopologyGeneration`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsTopologyPlan {
    pub generation: TopologyGeneration,
    /// Bounding virtual-desktop horizontal origin. Signed: negative whenever
    /// any monitor sits left of the primary. Never translated to `0`/
    /// non-negative (see the module documentation).
    pub desktop_x: i32,
    /// Bounding virtual-desktop vertical origin. Signed; same convention as
    /// `desktop_x`.
    pub desktop_y: i32,
    /// Bounding virtual-desktop width every applied monitor fits inside.
    pub desktop_width: u32,
    /// Bounding virtual-desktop height every applied monitor fits inside.
    pub desktop_height: u32,
    /// Applied monitors, in requested-roster order (not output-assignment
    /// order).
    pub monitors: Vec<WindowsMonitorPlan>,
    /// Whether applying this plan needs the NVAPI synthesized-timing path for
    /// any monitor (see [`WindowsMonitorPlan::custom_timing`] for which).
    ///
    /// True when any assigned output is [`OutputModeCapability::CustomTimingCapable`],
    /// i.e. it was planned at a mode it does not itself enumerate. Outputs
    /// that only enumerate fixed modes are by construction planned at one of
    /// their own enumerated modes, which the vendor-neutral CCD apply sets
    /// without NVAPI — the only path available on a host with no NVIDIA
    /// driver at all.
    pub requires_custom_timing: bool,
}

impl WindowsTopologyPlan {
    #[must_use]
    pub fn primary(&self) -> &WindowsMonitorPlan {
        self.monitors
            .iter()
            .find(|monitor| monitor.primary)
            .unwrap_or(&self.monitors[0])
    }

    /// Builds the shared requested and applied region aggregates represented
    /// by this committed Windows topology, through the shared
    /// [`arcen_media::build_region_sets`] constructor under this planner's
    /// explicit [`TransformConvention::AlreadyCompositorOriented`] convention.
    ///
    /// # Errors
    ///
    /// Returns a shared region-contract error when a malformed recovery or
    /// provider plan has inconsistent identities, geometry, or transformed
    /// extents.
    pub fn region_sets(&self) -> Result<(RegionSet, AppliedRegionSet), WindowsTopologyError> {
        let generation = RegionGeneration::new(self.generation.get())?;
        let placements = self
            .monitors
            .iter()
            .map(WindowsMonitorPlan::region_placement)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(arcen_media::build_even_padded_region_sets(
            generation,
            TRANSFORM_CONVENTION,
            &placements,
        )?)
    }

    /// The rectangle every monitor's stream covers, each at its desktop
    /// origin and [`WindowsMonitorPlan::stream_size`]: the Deck's layout as
    /// served, which a monitor a line short of the Deck's (#499) fills with
    /// its padding.
    ///
    /// # Errors
    ///
    /// When a stream rectangle cannot be represented.
    pub fn stream_bounds(&self) -> Result<LayoutBounds, WindowsTopologyError> {
        signed_desktop_bounds(
            self.monitors
                .iter()
                .map(|monitor| {
                    let (width, height) = monitor.stream_size();
                    LayoutRect::new(monitor.x, monitor.y, width, height)
                })
                .collect::<Result<Vec<_>, MediaContractError>>()?,
        )
    }
}

impl WindowsMonitorPlan {
    /// The lines this monitor's stream adds to its desktop: none, unless the
    /// desktop is odd-sized, as on an output whose own mode is a line short
    /// of the Deck's display (#499). The capture engine pads it so
    /// (`pad=even`).
    #[must_use]
    pub const fn stream_padding(&self) -> StreamPadding {
        StreamPadding::to_even(self.width, self.height)
    }

    /// The size this monitor is captured, encoded and shown at: its desktop,
    /// padded to even ([`Self::stream_padding`]).
    #[must_use]
    pub const fn stream_size(&self) -> (u32, u32) {
        self.stream_padding().padded(self.width, self.height)
    }

    fn region_placement(&self) -> Result<RegionPlacement, WindowsTopologyError> {
        Ok(RegionPlacement {
            region_id: RegionId::new(u32::from(self.session_monitor_id.get()))?,
            output: OutputIdentity::new(format!(
                "luid:{}:{}:target:{}",
                self.adapter_luid.high_part, self.adapter_luid.low_part, self.target_id
            ))?,
            logical_rect: self.logical_rect,
            stream_size: {
                let (width, height) = self.stream_size();
                PhysicalSize::new(width, height)?
            },
            scale: self.scale,
            rotation: self.rotation,
            primary: self.primary,
            applied_rect: AppliedRect::new(
                AppliedPoint::new(i64::from(self.x), i64::from(self.y)),
                AppliedSize::new(self.width, self.height)?,
            )?,
        })
    }
}

fn region_logical_rect(monitor: &RequestedMonitor) -> Result<LogicalRect, WindowsTopologyError> {
    Ok(arcen_media::logical_rect_from_layout(
        monitor.logical_arrangement_rect()?,
    )?)
}

/// The Windows UI scale for one requested client display: from the
/// millimetres the client advertised for its Remote UI scale, else from its
/// backing ratio ([`crate::ui_scale`]).
#[must_use]
pub fn monitor_ui_scale(monitor: &arcen_media::Monitor) -> WindowsUiScale {
    let logical_width = (monitor.scale.is_finite() && monitor.scale > 0.0)
        .then(|| f64::from(monitor.width_px) / f64::from(monitor.scale))
        .filter(|logical| logical.is_finite() && *logical >= 1.0 && *logical <= f64::from(u32::MAX))
        .map(|logical| {
            // Range-checked above.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let logical = logical.round() as u32;
            logical
        });
    WindowsUiScale::from_facts(&OutputScaleFacts {
        width_px: monitor.width_px,
        height_px: monitor.height_px,
        logical_width,
        width_mm: whole_millimetres(monitor.width_mm),
        height_mm: whole_millimetres(monitor.height_mm),
    })
}

fn region_scale(client_display_id: &str, scale: f32) -> Result<Scale120, WindowsTopologyError> {
    arcen_media::scale120_from_scale(scale).map_err(|error| match error {
        TopologyPlacementError::ScaleOutOfRange => {
            WindowsTopologyError::RegionScaleOutOfRange(client_display_id.to_owned())
        }
        other => WindowsTopologyError::from(other),
    })
}

/// Returns the checked aggregate desktop bounds of already-placed host-pixel
/// footprints under this planner's explicit
/// [`OriginPolicy::PreserveSigned`] policy, which never translates a layout
/// (so the primary stays anchored at `(0, 0)` and monitors above/left of it
/// keep their negative coordinates).
/// Whether a monitor shown at `shown` instead of its requested `requested`
/// rectangle (#499) loses an edge another of `rects` touches: a monitor
/// right of a narrower one, or below a shorter one, would sit a line away
/// from it on the desktop, which the Deck's layout does not have.
fn loses_a_touching_edge(requested: LayoutRect, shown: (u32, u32), rects: &[LayoutRect]) -> bool {
    let right = i64::from(requested.x) + i64::from(requested.width);
    let bottom = i64::from(requested.y) + i64::from(requested.height);
    rects.iter().any(|other| {
        let (left, top) = (i64::from(other.x), i64::from(other.y));
        let other_right = left + i64::from(other.width);
        let other_bottom = top + i64::from(other.height);
        let beside = shown.0 < requested.width
            && left == right
            && top < bottom
            && i64::from(requested.y) < other_bottom;
        let below = shown.1 < requested.height
            && top == bottom
            && left < right
            && i64::from(requested.x) < other_right;
        beside || below
    })
}

pub(crate) fn signed_desktop_bounds(
    rects: Vec<LayoutRect>,
) -> Result<LayoutBounds, WindowsTopologyError> {
    Ok(arcen_media::apply_origin_policy(rects, ORIGIN_POLICY)?.bounds())
}

/// Derives every requested monitor's host-pixel desktop origin from the
/// client's logical arrangement, anchored at the primary, through the shared
/// edge-aware placement primitive (see the module documentation's "Edge-aware
/// mixed-scale placement" section).
///
/// # Errors
///
/// Returns an error when `primary_index` is out of range, a requested
/// monitor's logical rectangle is invalid, or a coordinate conversion
/// overflows the signed Windows desktop domain.
fn plan_monitor_offsets(
    monitors: &[RequestedMonitor],
    primary_index: usize,
) -> Result<Vec<(i32, i32)>, WindowsTopologyError> {
    let offsets =
        arcen_media::plan_edge_aware_offsets(monitors, primary_index, TRANSFORM_CONVENTION)?;
    close_gaps(monitors, primary_index, offsets)
}

/// Windows keeps no gap between monitors: a portrait monitor planned at x
/// -4700, beyond the place of a Deck monitor the offer left out, was set at
/// -1692 (#968). A monitor that touches none placed before it (an edge or a
/// corner) moves towards them on its Deck side until it does, keeping its
/// other coordinate when that still meets one ([`place_beside`]).
#[allow(
    clippy::too_many_lines,
    reason = "one pass that places each monitor or cluster beyond a gap"
)]
fn close_gaps(
    monitors: &[RequestedMonitor],
    primary_index: usize,
    mut offsets: Vec<(i32, i32)>,
) -> Result<Vec<(i32, i32)>, WindowsTopologyError> {
    let size = |index: usize| {
        let monitor = monitors[index].monitor();
        (monitor.width_px, monitor.height_px)
    };
    let rect =
        |index: usize, (x, y): (i32, i32)| LayoutRect::new(x, y, size(index).0, size(index).1);
    let touches = |a: LayoutRect, b: LayoutRect, overlap: bool| {
        let (ax, ay, bx, by) = (
            i64::from(a.x),
            i64::from(a.y),
            i64::from(b.x),
            i64::from(b.y),
        );
        if overlap {
            ax < b.right_exclusive()
                && bx < a.right_exclusive()
                && ay < b.bottom_exclusive()
                && by < a.bottom_exclusive()
        } else {
            ax <= b.right_exclusive()
                && bx <= a.right_exclusive()
                && ay <= b.bottom_exclusive()
                && by <= a.bottom_exclusive()
        }
    };
    let primary_centre = requested_centre(monitors[primary_index].monitor());
    let mut placed = vec![rect(primary_index, offsets[primary_index])?];
    let mut pending = (0..monitors.len())
        .filter(|index| *index != primary_index)
        .collect::<Vec<_>>();
    while !pending.is_empty() {
        let mut touching = None;
        for (slot, &index) in pending.iter().enumerate() {
            let candidate = rect(index, offsets[index])?;
            if placed.iter().any(|rect| touches(*rect, candidate, false)) {
                touching = Some(slot);
                break;
            }
        }
        if let Some(slot) = touching {
            let index = pending.remove(slot);
            placed.push(rect(index, offsets[index])?);
            continue;
        }
        // Nothing touches: the cluster nearest the placed monitors moves as
        // one, so screens beyond a gap keep their order and their offsets to
        // each other (#968).
        let gap = |candidate: LayoutRect| {
            placed
                .iter()
                .map(|rect| {
                    let dx = (i64::from(candidate.x) - rect.right_exclusive())
                        .max(i64::from(rect.x) - candidate.right_exclusive())
                        .max(0);
                    let dy = (i64::from(candidate.y) - rect.bottom_exclusive())
                        .max(i64::from(rect.y) - candidate.bottom_exclusive())
                        .max(0);
                    dx + dy
                })
                .min()
                .unwrap_or(0)
        };
        let mut nearest = 0;
        let mut nearest_gap = i64::MAX;
        for (slot, &index) in pending.iter().enumerate() {
            let candidate_gap = gap(rect(index, offsets[index])?);
            if candidate_gap < nearest_gap {
                (nearest, nearest_gap) = (slot, candidate_gap);
            }
        }
        let index = pending.remove(nearest);
        let mut cluster = vec![index];
        let mut grown = true;
        while grown {
            grown = false;
            for slot in 0..pending.len() {
                let candidate = rect(pending[slot], offsets[pending[slot]])?;
                let mut joins = false;
                for &member in &cluster {
                    if touches(rect(member, offsets[member])?, candidate, false) {
                        joins = true;
                    }
                }
                if joins {
                    cluster.push(pending.remove(slot));
                    grown = true;
                    break;
                }
            }
        }
        let before = offsets[index];
        {
            let centre = requested_centre(monitors[index].monitor());
            let offset = (centre.0 - primary_centre.0, centre.1 - primary_centre.1);
            let (x, y) = offsets[index];
            // Beside the monitors in its own row (or column) first.
            let (dx, dy) = if offset.0.abs() >= offset.1.abs() {
                (0, y)
            } else {
                (x, 0)
            };
            let shifted = placed
                .iter()
                .map(|rect| LayoutRect::new(rect.x - dx, rect.y - dy, rect.width, rect.height))
                .collect::<Result<Vec<_>, _>>()?;
            let (x, y) = place_beside(&shifted, offset, size(index))?;
            let kept = rect(index, (x + dx, y + dy))?;
            offsets[index] = if placed.iter().any(|rect| touches(*rect, kept, false))
                && !placed.iter().any(|rect| touches(*rect, kept, true))
            {
                (kept.x, kept.y)
            } else {
                place_beside(&placed, offset, size(index))?
            };
        }
        let shift = (
            i64::from(offsets[index].0) - i64::from(before.0),
            i64::from(offsets[index].1) - i64::from(before.1),
        );
        let fit =
            |value: i64| i32::try_from(value).map_err(|_| MediaContractError::CoordinateOverflow);
        let mut moved = Vec::with_capacity(cluster.len());
        for &member in &cluster[1..] {
            let (x, y) = offsets[member];
            moved.push((
                member,
                (fit(i64::from(x) + shift.0)?, fit(i64::from(y) + shift.1)?),
            ));
        }
        let mut overlaps = false;
        for &(member, at) in &moved {
            let candidate = rect(member, at)?;
            if placed.iter().any(|rect| touches(*rect, candidate, true)) {
                overlaps = true;
            }
        }
        placed.push(rect(index, offsets[index])?);
        if overlaps {
            // The cluster does not fit there as one: its other members are
            // placed one at a time, as any monitor beyond a gap.
            pending.extend(&cluster[1..]);
        } else {
            for (member, at) in moved {
                offsets[member] = at;
                placed.push(rect(member, at)?);
            }
        }
    }
    Ok(offsets)
}

fn client_display_id_of(applied: &AppliedMonitor) -> Result<String, WindowsTopologyError> {
    Ok(applied
        .client_display_id()
        .map_err(WindowsTopologyError::InvalidTopology)?
        .as_str()
        .to_owned())
}

/// Builds a no-mutation physical-output plan from the desktop Windows has
/// already applied. Every selected output is captured at its current
/// rectangle/mode while the requested client-display roster is preserved.
///
/// # Errors
///
/// Returns a typed rejection when the inventory cannot cover the requested
/// roster with current outputs, or an applied-topology invariant is violated.
pub fn plan_current_topology(
    requested: &RequestedMonitorTopology,
    generation: TopologyGeneration,
    inventory: &PhysicalOutputInventory,
) -> Result<WindowsTopologyPlan, WindowsTopologyError> {
    let requested_monitors = requested.monitors();
    if requested_monitors.len() > inventory.len() {
        return Err(WindowsTopologyError::InsufficientOutputs {
            requested: requested_monitors.len(),
            available: inventory.len(),
        });
    }
    let assigned = inventory.assigned(requested)?;
    let inventory = &*assigned;
    plan_current_monitors(
        requested,
        &assignment_order(requested),
        generation,
        inventory,
    )
}

/// Shows a requested layout on the outputs this host has when it cannot be
/// applied exactly: the closest fit ([`crate::closest_fit`]) of the Deck's
/// primary and as many of its other monitors as the outputs can show, the
/// Deck's roster order deciding ties. An output that cannot show one
/// monitor (no even mode for it, or not its rotation) is tried for another,
/// and a monitor no output can show is left out rather than the layout
/// refused. When every output can show every monitor this is the Deck's
/// primary on the first output, then its other monitors in roster order on
/// the remaining outputs. Each is shown at the mode its output offers that
/// best fits the Deck monitor ([`fitted_mode`]: an
/// even size, the closest shape, the largest that is not bigger than the
/// Deck's). A fixed-mode output (a dummy plug on a consumer GPU) is never
/// asked for a mode it does not list, and an odd-sized mode it lists
/// (2560x1439) is never shown: 4:2:0 video needs even sizes, and only the
/// exact plan serves one, padded, where it touches no neighbour
/// ([`exact_within_one_line`]). The
/// primary sits at the desktop origin and every other monitor beside the
/// shown ones, on the side the Deck has it ([`place_beside`]). Deck monitors
/// beyond the host's outputs are left out of the plan (the Deck shows them
/// as not shown). Nothing is invented: a host with one output shows the
/// Deck's primary only.
///
/// # Errors
///
/// Returns a typed rejection when the inventory is empty, no output can
/// show the Deck's primary (the reason its first output gives: no even
/// mode, or not its rotation), or an applied-topology invariant is
/// violated.
#[allow(
    clippy::too_many_lines,
    reason = "one pass that fits, places and describes every shown monitor"
)]
pub fn plan_shown_topology(
    requested: &RequestedMonitorTopology,
    generation: TopologyGeneration,
    inventory: &PhysicalOutputInventory,
) -> Result<WindowsTopologyPlan, WindowsTopologyError> {
    if inventory.is_empty() {
        return Err(WindowsTopologyError::EmptyInventory);
    }
    let assigned = inventory.assigned(requested)?;
    let inventory = &*assigned;
    let requested_monitors = requested.monitors();
    let outputs = inventory.outputs();
    let primary_index = assignment_order(requested)[0];
    let fit = crate::closest_fit::closest_fit(
        requested_monitors.len(),
        primary_index,
        outputs.len(),
        |monitor_index, output_index| {
            shown_mode(
                requested_monitors[monitor_index].monitor(),
                &outputs[output_index],
            )
            .is_ok()
        },
    )
    .ok_or_else(|| {
        // No output shows the primary, so its first output says why.
        shown_mode(requested_monitors[primary_index].monitor(), &outputs[0])
            .err()
            .unwrap_or(WindowsTopologyError::EmptyInventory)
    })?;
    let mut plans = Vec::with_capacity(fit.len());
    let mut rects: Vec<LayoutRect> = Vec::with_capacity(fit.len());
    let mut requires_custom_timing = false;
    let primary_centre = requested_centre(requested.primary().monitor());
    for pair in fit {
        let monitor_index = pair.monitor;
        let output = &outputs[pair.output];
        let monitor = requested_monitors[monitor_index].monitor();
        let mode = shown_mode(monitor, output)?;
        let (width, height) = match monitor.rotation {
            Rotation::Degrees90 | Rotation::Degrees270 => (mode.height, mode.width),
            Rotation::Degrees0 | Rotation::Degrees180 => (mode.width, mode.height),
        };
        let (x, y) = if rects.is_empty() {
            (0, 0)
        } else {
            let centre = requested_centre(monitor);
            place_beside(
                &rects,
                (centre.0 - primary_centre.0, centre.1 - primary_centre.1),
                (width, height),
            )?
        };
        let rect = LayoutRect::new(x, y, width, height)?;
        let ccd_mode = crate::windows_multi_monitor::windows_ccd_mode_plan(
            width,
            height,
            monitor.rotation,
            output.ccd_output_kind,
        );
        let raw_id =
            u16::try_from(monitor_index + 1).map_err(|_| MediaContractError::CoordinateOverflow)?;
        let session_monitor_id =
            SessionMonitorId::new(raw_id).map_err(WindowsTopologyError::from)?;
        rects.push(rect);
        requires_custom_timing |= output.mode_capability.requires_custom_timing();
        plans.push((
            monitor_index,
            WindowsMonitorPlan {
                session_monitor_id,
                client_display_id: monitor.identity.id.clone(),
                adapter_luid: output.adapter_luid,
                target_id: output.target_id,
                monitor_path: output.monitor_path.clone(),
                adapter_output_index: output.adapter_output_index,
                adapter_name: output.adapter_name.clone(),
                global_index: output.global_index,
                device_name: output.device_name.clone(),
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: rect.height,
                mode_width: ccd_mode.target_width,
                mode_height: ccd_mode.target_height,
                logical_rect: region_logical_rect(&requested_monitors[monitor_index])?,
                scale: region_scale(&monitor.identity.id, monitor.scale)?,
                ui_scale: monitor_ui_scale(monitor),
                refresh_hz: mode.refresh_hz.max(1),
                rotation: ccd_mode.target_rotation,
                primary: monitor.primary,
                custom_timing: output.mode_capability.requires_custom_timing(),
                color: monitor
                    .color
                    .as_ref()
                    .map(arcen_media::display_color::DisplayColor::from_msg),
            },
        ));
    }
    let bounds = signed_desktop_bounds(rects)?;
    if bounds.width > MAX_VIRTUAL_DESKTOP_DIMENSION_PX
        || bounds.height > MAX_VIRTUAL_DESKTOP_DIMENSION_PX
    {
        return Err(WindowsTopologyError::DesktopTooLarge {
            width: bounds.width,
            height: bounds.height,
        });
    }
    plans.sort_by_key(|(monitor_index, _)| *monitor_index);
    Ok(WindowsTopologyPlan {
        generation,
        desktop_x: bounds.x,
        desktop_y: bounds.y,
        desktop_width: bounds.width,
        desktop_height: bounds.height,
        monitors: plans.into_iter().map(|(_, plan)| plan).collect(),
        requires_custom_timing,
    })
}

/// The mode `output` shows `monitor` at in a shown layout
/// ([`fitted_mode`]), or why it cannot: not its rotation, or no even mode
/// for it.
fn shown_mode(
    monitor: &arcen_media::Monitor,
    output: &AvailableOutput,
) -> Result<OutputMode, WindowsTopologyError> {
    if !output.supported_rotations.contains(&monitor.rotation) {
        return Err(WindowsTopologyError::UnsupportedRotation {
            client_display_id: monitor.identity.id.clone(),
            rotation: monitor.rotation,
        });
    }
    fitted_mode(output, monitor).ok_or_else(|| WindowsTopologyError::NoMatchingMode {
        client_display_id: monitor.identity.id.clone(),
        width: monitor.width_px,
        height: monitor.height_px,
        refresh_hz: monitor.refresh_hz,
        offered_refresh_hz: output
            .mode_capability
            .refreshes_at(monitor.width_px, monitor.height_px),
    })
}

/// The mode (in the output's native orientation, as the Deck states its
/// monitor) that best shows `monitor` on `output`: the Deck's own size when
/// the output can drive it; otherwise, of the even-sized modes it lists, the
/// shared [`crate::mode_fit::FitProfile::ShapeThenFit`] order (the closest
/// shape, then the largest that is not bigger than the Deck's, the smallest
/// bigger one when none fits), then the refresh nearest the Deck's, then the
/// higher refresh. `None` when the output lists no even mode.
#[must_use]
pub fn fitted_mode(output: &AvailableOutput, monitor: &arcen_media::Monitor) -> Option<OutputMode> {
    let wanted = OutputMode {
        width: monitor.width_px,
        height: monitor.height_px,
        refresh_hz: monitor.refresh_hz,
    };
    // The Deck's own size only: a mode a line short (#499) is exact only
    // where `plan_topology` placed it, and shown beside its neighbours it
    // would be published at its padded stream and overlap the one below or
    // right of it.
    if let Some(mode) = output
        .mode_capability
        .matching_mode(wanted)
        .filter(|mode| (mode.width, mode.height) == (wanted.width, wanted.height))
    {
        return Some(mode);
    }
    let modes: Vec<OutputMode> = match &output.mode_capability {
        OutputModeCapability::FixedModes(modes) => modes.clone(),
        OutputModeCapability::CustomTimingCapable { .. } => vec![OutputMode {
            width: output.current_width,
            height: output.current_height,
            refresh_hz: output.current_refresh_hz,
        }],
    };
    let requested = arcen_media::AppliedSize::new(wanted.width, wanted.height).ok()?;
    modes
        .into_iter()
        .filter(|mode| mode.width % 2 == 0 && mode.height % 2 == 0)
        .filter_map(|mode| {
            arcen_media::AppliedSize::new(mode.width, mode.height)
                .ok()
                .map(|size| (mode, size))
        })
        .min_by_key(|(mode, size)| {
            (
                crate::mode_fit::shape_then_fit(requested, *size),
                mode.refresh_hz.abs_diff(wanted.refresh_hz),
                u32::MAX - mode.refresh_hz,
            )
        })
        .map(|(mode, _)| mode)
}

fn requested_centre(monitor: &arcen_media::Monitor) -> (i64, i64) {
    let (width, height) = match monitor.rotation {
        Rotation::Degrees90 | Rotation::Degrees270 => (monitor.height_px, monitor.width_px),
        Rotation::Degrees0 | Rotation::Degrees180 => (monitor.width_px, monitor.height_px),
    };
    (
        i64::from(monitor.x) * 2 + i64::from(width),
        i64::from(monitor.y) * 2 + i64::from(height),
    )
}

/// Where a monitor of `size` goes beside the monitors already `placed`, on
/// the side its Deck monitor is on relative to the Deck's primary (`offset`,
/// centre to centre, the larger axis deciding): its other edge aligned with
/// the primary's (the primary is at the origin), and flush against the
/// outermost placed monitor it would otherwise overlap on that side. Only
/// the monitors in its own row (left/right) or column (above/below) count,
/// so a tall or wide monitor on another side never pushes it away into a
/// gap: the primary is always in that row or column, so the new monitor
/// shares an edge with a placed one and the layout stays connected.
fn place_beside(
    placed: &[LayoutRect],
    offset: (i64, i64),
    (width, height): (u32, u32),
) -> Result<(i32, i32), WindowsTopologyError> {
    let (width, height) = (i64::from(width), i64::from(height));
    let spans = |start: i64, extent: u32, end: i64| start < end && start + i64::from(extent) > 0;
    let in_row = || {
        placed
            .iter()
            .filter(move |rect| spans(i64::from(rect.y), rect.height, height))
    };
    let in_column = || {
        placed
            .iter()
            .filter(move |rect| spans(i64::from(rect.x), rect.width, width))
    };
    let (x, y) = if offset.0.abs() >= offset.1.abs() {
        if offset.0 < 0 {
            let left = in_row().map(|rect| i64::from(rect.x)).min().unwrap_or(0);
            (left - width, 0)
        } else {
            let right = in_row()
                .map(|rect| i64::from(rect.x) + i64::from(rect.width))
                .max()
                .unwrap_or(0);
            (right, 0)
        }
    } else if offset.1 < 0 {
        let top = in_column().map(|rect| i64::from(rect.y)).min().unwrap_or(0);
        (0, top - height)
    } else {
        let bottom = in_column()
            .map(|rect| i64::from(rect.y) + i64::from(rect.height))
            .max()
            .unwrap_or(0);
        (0, bottom)
    };
    let fit = |value: i64| i32::try_from(value).map_err(|_| MediaContractError::CoordinateOverflow);
    Ok((fit(x)?, fit(y)?))
}

/// The Deck's primary first, then its other monitors in roster order: the
/// order monitors take this host's outputs in.
fn assignment_order(requested: &RequestedMonitorTopology) -> Vec<usize> {
    let monitors = requested.monitors();
    let primary_index = monitors
        .iter()
        .position(|monitor| monitor.monitor().primary)
        .unwrap_or(0);
    std::iter::once(primary_index)
        .chain((0..monitors.len()).filter(|index| *index != primary_index))
        .collect()
}

/// Plans the requested monitors at `selected` (in output order) onto the
/// outputs' current rectangles; the plan keeps roster order.
fn plan_current_monitors(
    requested: &RequestedMonitorTopology,
    selected: &[usize],
    generation: TopologyGeneration,
    inventory: &PhysicalOutputInventory,
) -> Result<WindowsTopologyPlan, WindowsTopologyError> {
    let requested_monitors = requested.monitors();
    let mut plans = Vec::with_capacity(selected.len());
    let mut rects = Vec::with_capacity(selected.len());
    let mut requires_custom_timing = false;
    for (&monitor_index, output) in selected.iter().zip(inventory.outputs()) {
        let monitor = requested_monitors[monitor_index].monitor();
        if !output.supported_rotations.contains(&monitor.rotation) {
            return Err(WindowsTopologyError::UnsupportedRotation {
                client_display_id: monitor.identity.id.clone(),
                rotation: monitor.rotation,
            });
        }
        let raw_id =
            u16::try_from(monitor_index + 1).map_err(|_| MediaContractError::CoordinateOverflow)?;
        let session_monitor_id =
            SessionMonitorId::new(raw_id).map_err(WindowsTopologyError::from)?;
        let rect = LayoutRect::new(
            output.current_x,
            output.current_y,
            output.current_width,
            output.current_height,
        )?;
        let ccd_mode = crate::windows_multi_monitor::windows_ccd_mode_plan(
            rect.width,
            rect.height,
            monitor.rotation,
            output.ccd_output_kind,
        );
        rects.push(rect);
        requires_custom_timing |= output.mode_capability.requires_custom_timing();
        plans.push((
            monitor_index,
            WindowsMonitorPlan {
                session_monitor_id,
                client_display_id: monitor.identity.id.clone(),
                adapter_luid: output.adapter_luid,
                target_id: output.target_id,
                monitor_path: output.monitor_path.clone(),
                adapter_output_index: output.adapter_output_index,
                adapter_name: output.adapter_name.clone(),
                global_index: output.global_index,
                device_name: output.device_name.clone(),
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: rect.height,
                mode_width: ccd_mode.target_width,
                mode_height: ccd_mode.target_height,
                logical_rect: region_logical_rect(&requested_monitors[monitor_index])?,
                scale: region_scale(&monitor.identity.id, monitor.scale)?,
                ui_scale: monitor_ui_scale(monitor),
                refresh_hz: output.current_refresh_hz.max(1),
                rotation: ccd_mode.target_rotation,
                primary: monitor.primary,
                custom_timing: output.mode_capability.requires_custom_timing(),
                color: monitor
                    .color
                    .as_ref()
                    .map(arcen_media::display_color::DisplayColor::from_msg),
            },
        ));
    }
    let bounds = signed_desktop_bounds(rects)?;
    if bounds.width > MAX_VIRTUAL_DESKTOP_DIMENSION_PX
        || bounds.height > MAX_VIRTUAL_DESKTOP_DIMENSION_PX
    {
        return Err(WindowsTopologyError::DesktopTooLarge {
            width: bounds.width,
            height: bounds.height,
        });
    }
    plans.sort_by_key(|(monitor_index, _)| *monitor_index);
    Ok(WindowsTopologyPlan {
        generation,
        desktop_x: bounds.x,
        desktop_y: bounds.y,
        desktop_width: bounds.width,
        desktop_height: bounds.height,
        monitors: plans.into_iter().map(|(_, plan)| plan).collect(),
        requires_custom_timing,
    })
}

/// Plans a validated 1..=4 monitor [`RequestedMonitorTopology`] onto
/// `inventory`'s physical outputs (primary first, remaining monitors
/// assigned in roster order to remaining outputs in inventory order).
///
/// # Errors
///
/// Returns a typed rejection when the requested monitor count exceeds the
/// available output count, an assigned output has no mode matching a
/// monitor's exact requested resolution/refresh, a monitor's requested
/// rotation exceeds its assigned output's capability, the planned bounding
/// desktop exceeds this tranche's ceiling, or an applied-topology invariant is
/// violated. No partial plan is ever returned: the caller must treat any
/// `Err` as a whole-topology rejection (exact all-or-nothing mapping).
///
/// # Panics
///
/// Never in practice: every monitor index is assigned exactly one output
/// slot before the plan is assembled.
#[allow(
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "one all-or-nothing planning pass; every monitor index is assigned one output slot before assembly"
)]
pub fn plan_topology(
    requested: &RequestedMonitorTopology,
    generation: TopologyGeneration,
    inventory: &PhysicalOutputInventory,
) -> Result<WindowsTopologyPlan, WindowsTopologyError> {
    let monitors = requested.monitors();
    if monitors.len() > inventory.len() {
        return Err(WindowsTopologyError::InsufficientOutputs {
            requested: monitors.len(),
            available: inventory.len(),
        });
    }
    let assigned = inventory.assigned(requested)?;
    let inventory = &*assigned;

    // Windows always anchors the primary display's own desktop origin at
    // `(0, 0)` (see the module documentation) and this planner never
    // translates a layout to force that after the fact, so the client's
    // declared primary must already agree.
    let primary_monitor = requested.primary().monitor();
    if primary_monitor.x != 0 || primary_monitor.y != 0 {
        return Err(WindowsTopologyError::PrimaryNotAtLogicalOrigin {
            x: primary_monitor.x,
            y: primary_monitor.y,
        });
    }
    let primary_index = monitors
        .iter()
        .position(|monitor| monitor.monitor().primary)
        .unwrap_or(0);
    // Edge-aware: every monitor's host-pixel origin is derived by walking the
    // touching-edge graph out from the primary, placing each monitor flush
    // against its first-reached already-placed neighbor using that neighbor's
    // own scale, so a mixed-scale chain never accumulates a gap or an overlap
    // -- see `plan_monitor_offsets` and the module documentation.
    let offsets = plan_monitor_offsets(monitors, primary_index)?;

    let mut applied_monitors = Vec::with_capacity(monitors.len());
    for (index, requested_monitor) in monitors.iter().enumerate() {
        let (desktop_x, desktop_y) = offsets[index];
        // Deterministic 1-based session monitor ids, in requested-roster
        // order. `index + 1` is always in `1..=4` (the roster is already
        // bounded by `RequestedMonitorTopology::new`), so only the `u16`
        // conversion below can realistically fail.
        let raw_id =
            u16::try_from(index + 1).map_err(|_| MediaContractError::CoordinateOverflow)?;
        let session_monitor_id =
            SessionMonitorId::new(raw_id).map_err(WindowsTopologyError::from)?;
        applied_monitors.push(AppliedMonitor::new(
            session_monitor_id,
            requested_monitor.clone(),
            desktop_x,
            desktop_y,
        )?);
    }

    let topology = AppliedMonitorTopology::new(generation, applied_monitors)?;
    // Windows CCD source modes are already in desktop orientation. Do not use
    // `AppliedMonitor::desktop_rect_px` here: that helper swaps extents for
    // native-mode-plus-transform hosts, while Windows needs the rotated source
    // surface dimensions and stores the native target timing separately in
    // `mode_width`/`mode_height`.
    //
    // Unlike an Xorg/RandR screen, the Windows virtual desktop is natively
    // signed and never translated to a non-negative origin here: shared
    // edge-aware placement already anchors the primary at desktop `(0, 0)`,
    // and any monitor above/left of it legitimately carries negative
    // coordinates, exactly like `GetSystemMetrics(SM_XVIRTUALSCREEN)` can be
    // negative. Translating to a non-negative origin (as the Linux/Xorg
    // planner does) would drag the primary away from `(0, 0)` whenever any
    // monitor sits above/left of it, which this host must never do. That is
    // the explicit shared `OriginPolicy::PreserveSigned` policy.
    let footprint_rects = topology
        .monitors()
        .iter()
        .map(|monitor| {
            let raw = monitor.monitor();
            LayoutRect::new(
                monitor.desktop_x_px,
                monitor.desktop_y_px,
                raw.width_px,
                raw.height_px,
            )
        })
        .collect::<Result<Vec<_>, MediaContractError>>()?;
    let bounds = signed_desktop_bounds(footprint_rects.clone())?;

    if bounds.width > MAX_VIRTUAL_DESKTOP_DIMENSION_PX
        || bounds.height > MAX_VIRTUAL_DESKTOP_DIMENSION_PX
    {
        return Err(WindowsTopologyError::DesktopTooLarge {
            width: bounds.width,
            height: bounds.height,
        });
    }

    // Assign outputs: the primary monitor gets the first inventory output;
    // the remaining monitors (in original roster order, primary excluded)
    // get the remaining outputs in inventory order. Deterministic and stable
    // across identical requests, and correct regardless of how outputs are
    // distributed across adapters (multi-GPU aware): assignment only ever
    // consumes inventory slots by position, never by adapter or a global
    // ordinal. `topology` preserves requested-roster order, so `primary_index`
    // (resolved above for placement) indexes it unchanged.
    let mut assignment_order = Vec::with_capacity(topology.monitors().len());
    assignment_order.push(primary_index);
    for index in 0..topology.monitors().len() {
        if index != primary_index {
            assignment_order.push(index);
        }
    }

    let mut plans: Vec<Option<WindowsMonitorPlan>> = vec![None; topology.monitors().len()];
    let mut requires_custom_timing = false;
    for (output_slot, monitor_index) in assignment_order.into_iter().enumerate() {
        let applied_monitor = &topology.monitors()[monitor_index];
        let output = &inventory.outputs()[output_slot];
        let client_display_id = client_display_id_of(applied_monitor)?;
        let rotation = applied_monitor.monitor().rotation;
        if !output.supported_rotations.contains(&rotation) {
            return Err(WindowsTopologyError::UnsupportedRotation {
                client_display_id,
                rotation,
            });
        }
        let ccd_mode = crate::windows_multi_monitor::windows_ccd_mode_plan(
            applied_monitor.monitor().width_px,
            applied_monitor.monitor().height_px,
            rotation,
            output.ccd_output_kind,
        );
        let requested_refresh_hz = applied_monitor.monitor().refresh_hz;
        let scale = region_scale(&client_display_id, applied_monitor.monitor().scale)?;
        let requested_mode = OutputMode {
            width: ccd_mode.target_width,
            height: ccd_mode.target_height,
            refresh_hz: requested_refresh_hz,
        };
        let Some(driven) = output.mode_capability.matching_mode(requested_mode) else {
            return Err(WindowsTopologyError::NoMatchingMode {
                client_display_id,
                width: ccd_mode.target_width,
                height: ccd_mode.target_height,
                refresh_hz: requested_refresh_hz,
                offered_refresh_hz: output
                    .mode_capability
                    .refreshes_at(ccd_mode.target_width, ccd_mode.target_height),
            });
        };
        let refresh_hz = driven.refresh_hz;
        // The output's own mode may be a line short of the Deck's display
        // (#499): the desktop is that mode, at the Deck's place, and its
        // stream pads it back to the Deck's size.
        let requested_rect = footprint_rects[monitor_index];
        let (width, height) = crate::windows_multi_monitor::windows_ccd_source_of_target(
            driven.width,
            driven.height,
            rotation,
            output.ccd_output_kind,
        );
        if (width, height) != (requested_rect.width, requested_rect.height)
            && loses_a_touching_edge(requested_rect, (width, height), &footprint_rects)
        {
            return Err(WindowsTopologyError::LineShortBesideAnother {
                client_display_id,
                width: requested_rect.width,
                height: requested_rect.height,
                offered_width: width,
                offered_height: height,
            });
        }
        let rect = LayoutRect::new(requested_rect.x, requested_rect.y, width, height)?;
        requires_custom_timing |= output.mode_capability.requires_custom_timing();
        plans[monitor_index] = Some(WindowsMonitorPlan {
            session_monitor_id: applied_monitor.session_monitor_id,
            client_display_id,
            adapter_luid: output.adapter_luid,
            target_id: output.target_id,
            monitor_path: output.monitor_path.clone(),
            adapter_output_index: output.adapter_output_index,
            adapter_name: output.adapter_name.clone(),
            global_index: output.global_index,
            device_name: output.device_name.clone(),
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
            mode_width: driven.width,
            mode_height: driven.height,
            logical_rect: region_logical_rect(applied_monitor.requested_monitor())?,
            scale,
            ui_scale: monitor_ui_scale(applied_monitor.monitor()),
            refresh_hz,
            rotation: ccd_mode.target_rotation,
            primary: applied_monitor.monitor().primary,
            custom_timing: output.mode_capability.requires_custom_timing(),
            color: applied_monitor
                .monitor()
                .color
                .as_ref()
                .map(arcen_media::display_color::DisplayColor::from_msg),
        });
    }

    let monitors = plans
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .expect("every monitor index was assigned exactly one output slot above");
    // The desktop of what is applied: a monitor a line short of the Deck's
    // makes it a line smaller too.
    let bounds = signed_desktop_bounds(
        monitors
            .iter()
            .map(|monitor| LayoutRect::new(monitor.x, monitor.y, monitor.width, monitor.height))
            .collect::<Result<Vec<_>, MediaContractError>>()?,
    )?;

    Ok(WindowsTopologyPlan {
        generation,
        desktop_x: bounds.x,
        desktop_y: bounds.y,
        desktop_width: bounds.width,
        desktop_height: bounds.height,
        monitors,
        requires_custom_timing,
    })
}

/// One output Windows reports active, with the desktop rectangle of its
/// source, as the Pier reads it back after a plan was applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveOutputPlacement {
    pub adapter_luid: AdapterLuid,
    pub target_id: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// An output as Windows and a plan key it: its adapter and its target.
type OutputKey = (AdapterLuid, u32);

impl ActiveOutputPlacement {
    const fn key(&self) -> OutputKey {
        (self.adapter_luid, self.target_id)
    }
}

impl WindowsMonitorPlan {
    const fn output_key(&self) -> OutputKey {
        (self.adapter_luid, self.target_id)
    }
}

/// How the active Windows desktop differs from the plan the session applied.
///
/// A physical plan owns the whole desktop: every output it does not name was
/// made inactive, so an output Windows brings back is drift, not a neighbour.
/// Windows does this on its own when a session display's HDR state changes:
/// it lays the desktop out again and can reactivate a display the plan
/// turned off.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TopologyDrift {
    /// Active outputs the plan does not contain.
    pub unplanned: Vec<ActiveOutputPlacement>,
    /// Planned monitors with no active output.
    pub missing: Vec<SessionMonitorId>,
    /// Planned monitors active at another position or size.
    pub displaced: Vec<SessionMonitorId>,
}

impl std::fmt::Display for TopologyDrift {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut parts = Vec::new();
        if !self.unplanned.is_empty() {
            let outputs = self
                .unplanned
                .iter()
                .map(|output| {
                    format!(
                        "target {} {}x{}@{},{}",
                        output.target_id, output.width, output.height, output.x, output.y
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("unplanned active output(s): {outputs}"));
        }
        let ids = |monitors: &[SessionMonitorId]| {
            monitors
                .iter()
                .map(|monitor| monitor.get().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        if !self.missing.is_empty() {
            parts.push(format!("missing monitor(s): {}", ids(&self.missing)));
        }
        if !self.displaced.is_empty() {
            parts.push(format!("moved monitor(s): {}", ids(&self.displaced)));
        }
        formatter.write_str(&parts.join("; "))
    }
}

/// Compares what Windows reports active with the applied `plan`. `None` when
/// the desktop is exactly the plan: its monitors at their rectangles and no
/// other output active.
///
/// The comparison is the shared [`crate::applied_topology`] one, keyed by
/// adapter LUID and target id, in any order, every active output in scope;
/// its differences are reported here as Windows drift. An output Windows
/// reports twice is never matched silently: every listing after the first
/// is an unplanned output, so the desktop is not the plan. A plan naming one
/// output twice (never planned) has every monitor missing.
#[must_use]
pub fn topology_drift(
    plan: &WindowsTopologyPlan,
    active: &[ActiveOutputPlacement],
) -> Option<TopologyDrift> {
    use crate::applied_topology::{
        BoundsRule, DesktopPixels, Expect, Fact, ObservedRow, ObservedTopology, Placement,
        PlannedRow, PlannedTopology, RosterOrder, TopologyDifference, compare_applied_topology,
    };
    let Ok(expected) = PlannedTopology::<OutputKey, DesktopPixels>::new(
        plan.monitors
            .iter()
            .map(|monitor| PlannedRow {
                key: monitor.output_key(),
                placement: Expect::Equal(Placement {
                    x: monitor.x,
                    y: monitor.y,
                    width: monitor.width,
                    height: monitor.height,
                }),
                rotation: Expect::NotClaimed,
                primary: Expect::NotClaimed,
            })
            .collect(),
        RosterOrder::ByKey,
        BoundsRule::NotClaimed,
    ) else {
        return Some(TopologyDrift {
            unplanned: active.to_vec(),
            missing: plan
                .monitors
                .iter()
                .map(|monitor| monitor.session_monitor_id)
                .collect(),
            displaced: Vec::new(),
        });
    };
    let observed = ObservedTopology::<OutputKey, DesktopPixels>::new(
        active
            .iter()
            .map(|output| ObservedRow {
                key: output.key(),
                placement: Fact::Known(Placement {
                    x: output.x,
                    y: output.y,
                    width: output.width,
                    height: output.height,
                }),
                rotation: Fact::Unreadable,
                primary: Fact::Unreadable,
            })
            .collect(),
        Fact::Unreadable,
    );
    let diff = compare_applied_topology(&expected, &observed).err()?;
    let differences = diff.differences();
    let mut seen = Vec::with_capacity(active.len());
    let unplanned = active
        .iter()
        .filter(|output| {
            let key = output.key();
            let repeated = seen.contains(&key);
            seen.push(key);
            repeated || differences.contains(&TopologyDifference::Unexpected(key))
        })
        .copied()
        .collect();
    let missing = plan
        .monitors
        .iter()
        .filter(|monitor| differences.contains(&TopologyDifference::Missing(monitor.output_key())))
        .map(|monitor| monitor.session_monitor_id)
        .collect();
    let displaced = plan
        .monitors
        .iter()
        .filter(|monitor| {
            differences.iter().any(|difference| {
                matches!(difference, TopologyDifference::Placement { key, .. } if *key == monitor.output_key())
            })
        })
        .map(|monitor| monitor.session_monitor_id)
        .collect();
    Some(TopologyDrift {
        unplanned,
        missing,
        displaced,
    })
}

/// How many times a session puts its applied plan back after Windows moved
/// the desktop under it, before it refuses.
pub const MAX_TOPOLOGY_REASSERTIONS: u32 = 1;

/// What the Pier does with the desktop it reads back after a change Windows
/// may answer by laying the desktop out again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriftResponse {
    /// The desktop is the plan.
    Kept,
    /// Apply the plan again, then read the desktop back again.
    Reassert,
    /// The plan did not hold after [`MAX_TOPOLOGY_REASSERTIONS`]; the
    /// session must not start on a desktop its input and capture do not
    /// describe.
    Refuse,
}

/// Decides [`DriftResponse`] from the drift read back and how many times the
/// plan was already put back.
#[must_use]
pub fn drift_response(drift: Option<&TopologyDrift>, reassertions: u32) -> DriftResponse {
    match drift {
        None => DriftResponse::Kept,
        Some(_) if reassertions < MAX_TOPOLOGY_REASSERTIONS => DriftResponse::Reassert,
        Some(_) => DriftResponse::Refuse,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use arcen_media::{
        LogicalPoint, LogicalSize, Monitor, MonitorIdentity, OutputTransform, RequestedMonitor,
    };

    pub(crate) fn generation() -> TopologyGeneration {
        TopologyGeneration::new(1).expect("nonzero generation")
    }

    pub(crate) fn luid(low_part: u32) -> AdapterLuid {
        AdapterLuid {
            low_part,
            high_part: 0,
        }
    }

    /// A generous custom-timing-capable output (matches this host's NVAPI
    /// custom-timing path): accepts any requested mode inside the bounds
    /// below, so tests can request arbitrary sizes without also listing an
    /// exact mode. `width`/`height` are unused (kept for call-site clarity
    /// about the fixture's intended resolution) since custom-timing bounds
    /// already cover every size these tests request.
    pub(crate) fn output(
        adapter_luid: AdapterLuid,
        target_id: u32,
        width: u32,
        height: u32,
    ) -> AvailableOutput {
        AvailableOutput {
            adapter_luid,
            target_id,
            monitor_path: None,
            adapter_output_index: target_id,
            adapter_name: format!("adapter-{}", adapter_luid.low_part),
            // Fixtures default the ephemeral current-selector fields to the
            // same value as `adapter_output_index`/`target_id`; tests that
            // specifically exercise non-contiguous/stale global indices
            // override these via struct-update syntax.
            global_index: target_id,
            device_name: format!(r"\\.\DISPLAY{}", target_id + 1),
            mode_capability: OutputModeCapability::CustomTimingCapable {
                min_width: 320,
                max_width: 7_680,
                min_height: 240,
                max_height: 4_320,
                min_refresh_hz: 30,
                max_refresh_hz: 240,
            },
            ccd_output_kind: crate::windows_multi_monitor::WindowsCcdOutputKind::PhysicalPanel,
            supported_rotations: vec![
                Rotation::Degrees0,
                Rotation::Degrees90,
                Rotation::Degrees180,
                Rotation::Degrees270,
            ],
            current_x: if target_id == 0 {
                0
            } else {
                i32::try_from(width).unwrap_or(i32::MAX)
            },
            current_y: 0,
            current_width: width,
            current_height: height,
            current_refresh_hz: 60,
            primary: target_id == 0,
        }
    }

    fn fixed_mode_output(
        adapter_luid: AdapterLuid,
        target_id: u32,
        modes: Vec<OutputMode>,
    ) -> AvailableOutput {
        let current = modes.first().copied().unwrap_or(OutputMode {
            width: 1_920,
            height: 1_080,
            refresh_hz: 60,
        });
        AvailableOutput {
            adapter_luid,
            target_id,
            monitor_path: None,
            adapter_output_index: target_id,
            adapter_name: format!("adapter-{}", adapter_luid.low_part),
            global_index: target_id,
            device_name: format!(r"\\.\DISPLAY{}", target_id + 1),
            mode_capability: OutputModeCapability::FixedModes(modes),
            ccd_output_kind: crate::windows_multi_monitor::WindowsCcdOutputKind::PhysicalPanel,
            supported_rotations: vec![Rotation::Degrees0],
            current_x: if target_id == 0 {
                0
            } else {
                i32::try_from(current.width).unwrap_or(i32::MAX)
            },
            current_y: 0,
            current_width: current.width,
            current_height: current.height,
            current_refresh_hz: current.refresh_hz,
            primary: target_id == 0,
        }
    }

    pub(crate) fn monitor(
        id: &str,
        position: (i32, i32),
        size_px: (u32, u32),
        primary: bool,
        rotation: Rotation,
    ) -> RequestedMonitor {
        monitor_scaled(id, position, size_px, size_px, 1.0, primary, rotation)
    }

    fn monitor_scaled(
        id: &str,
        position: (i32, i32),
        size_px: (u32, u32),
        logical_size: (u32, u32),
        scale: f32,
        primary: bool,
        rotation: Rotation,
    ) -> RequestedMonitor {
        let (x, y) = position;
        let (width_px, height_px) = size_px;
        let (logical_width, logical_height) = logical_size;
        let monitor = Monitor {
            identity: MonitorIdentity {
                id: id.to_owned(),
                name: format!("Display {id}"),
                vendor: 0,
                model: 0,
                serial: 0,
            },
            x,
            y,
            width_px,
            height_px,
            scale,
            refresh_hz: 60,
            rotation,
            primary,
            width_mm: 0.0,
            height_mm: 0.0,
            color: None,
        };
        RequestedMonitor::new(monitor, logical_width, logical_height).expect("requested monitor")
    }

    fn monitor_scaled_with_color(
        id: &str,
        position: (i32, i32),
        size_px: (u32, u32),
        color: arcen_media::display_color::WindowsOutputColor,
    ) -> RequestedMonitor {
        let mut monitor = monitor_scaled(
            id,
            position,
            size_px,
            size_px,
            1.0,
            true,
            Rotation::Degrees0,
        );
        monitor.monitor.color = Some(color.to_msg());
        monitor
    }

    fn horizontal_separation_px(left: &WindowsMonitorPlan, right: &WindowsMonitorPlan) -> i64 {
        i64::from(right.x) - (i64::from(left.x) + i64::from(left.width))
    }

    fn vertical_separation_px(top: &WindowsMonitorPlan, bottom: &WindowsMonitorPlan) -> i64 {
        i64::from(bottom.y) - (i64::from(top.y) + i64::from(top.height))
    }

    fn monitor_plan<'a>(plan: &'a WindowsTopologyPlan, id: &str) -> &'a WindowsMonitorPlan {
        plan.monitors
            .iter()
            .find(|monitor| monitor.client_display_id == id)
            .unwrap_or_else(|| panic!("{id} monitor plan"))
    }

    fn placed_rect(monitor: &WindowsMonitorPlan) -> (i32, i32, u32, u32) {
        (monitor.x, monitor.y, monitor.width, monitor.height)
    }

    /// Asserts the two invariants every planned Windows desktop must hold
    /// regardless of scale mix: no two monitors share a pixel, the primary is
    /// anchored at `(0, 0)`, and the reported bounding desktop covers exactly
    /// the union of the planned footprints (signed origins included).
    fn assert_no_overlap_and_exact_signed_bounds(plan: &WindowsTopologyPlan) {
        for (index, left) in plan.monitors.iter().enumerate() {
            for right in plan.monitors.iter().skip(index + 1) {
                let overlaps_horizontally = i64::from(left.x)
                    < i64::from(right.x) + i64::from(right.width)
                    && i64::from(right.x) < i64::from(left.x) + i64::from(left.width);
                let overlaps_vertically = i64::from(left.y)
                    < i64::from(right.y) + i64::from(right.height)
                    && i64::from(right.y) < i64::from(left.y) + i64::from(left.height);
                assert!(
                    !(overlaps_horizontally && overlaps_vertically),
                    "{:?} and {:?} overlap on the virtual desktop",
                    placed_rect(left),
                    placed_rect(right)
                );
            }
        }
        let primary = plan.primary();
        assert_eq!(
            (primary.x, primary.y),
            (0, 0),
            "Windows always anchors the primary at (0, 0)"
        );
        let min_x = plan
            .monitors
            .iter()
            .map(|monitor| i64::from(monitor.x))
            .min()
            .expect("at least one monitor");
        let min_y = plan
            .monitors
            .iter()
            .map(|monitor| i64::from(monitor.y))
            .min()
            .expect("at least one monitor");
        let max_right = plan
            .monitors
            .iter()
            .map(|monitor| i64::from(monitor.x) + i64::from(monitor.width))
            .max()
            .expect("at least one monitor");
        let max_bottom = plan
            .monitors
            .iter()
            .map(|monitor| i64::from(monitor.y) + i64::from(monitor.height))
            .max()
            .expect("at least one monitor");
        assert_eq!(i64::from(plan.desktop_x), min_x);
        assert_eq!(i64::from(plan.desktop_y), min_y);
        assert_eq!(i64::from(plan.desktop_width), max_right - min_x);
        assert_eq!(i64::from(plan.desktop_height), max_bottom - min_y);
    }

    /// Asserts a left-to-right chain is flush: every neighbor pair touches
    /// with neither a gap nor an overlap.
    fn assert_horizontal_chain_is_flush(chain: &[&WindowsMonitorPlan]) {
        for pair in chain.windows(2) {
            assert_eq!(
                horizontal_separation_px(pair[0], pair[1]),
                0,
                "{:?} and {:?} must touch exactly",
                placed_rect(pair[0]),
                placed_rect(pair[1])
            );
        }
    }

    /// Asserts a top-to-bottom chain is flush, same contract as
    /// [`assert_horizontal_chain_is_flush`] on the vertical axis.
    fn assert_vertical_chain_is_flush(chain: &[&WindowsMonitorPlan]) {
        for pair in chain.windows(2) {
            assert_eq!(
                vertical_separation_px(pair[0], pair[1]),
                0,
                "{:?} and {:?} must touch exactly",
                placed_rect(pair[0]),
                placed_rect(pair[1])
            );
        }
    }

    #[test]
    fn plans_a_single_monitor() {
        let inventory = PhysicalOutputInventory::new(vec![output(luid(1), 0, 1_920, 1_080)])
            .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![monitor(
            "a",
            (0, 0),
            (1_920, 1_080),
            true,
            Rotation::Degrees0,
        )])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        assert_eq!(plan.monitors.len(), 1);
        assert_eq!(plan.desktop_width, 1_920);
        assert_eq!(plan.desktop_height, 1_080);
        assert!(plan.primary().primary);
    }

    #[test]
    fn plans_two_monitors_side_by_side() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(1), 1, 1_920, 1_080),
        ])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("a", (0, 0), (1_920, 1_080), true, Rotation::Degrees0),
            monitor("b", (1_920, 0), (1_920, 1_080), false, Rotation::Degrees0),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        assert_eq!(plan.desktop_width, 3_840);
        assert_eq!(plan.desktop_height, 1_080);
        let second = plan
            .monitors
            .iter()
            .find(|monitor| monitor.client_display_id == "b")
            .expect("second monitor");
        assert_eq!(second.x, 1_920);
        assert_eq!(second.y, 0);
    }

    fn two_display_plan() -> WindowsTopologyPlan {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 1, 1_920, 1_080),
            output(luid(1), 2, 1_920, 1_080),
        ])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("a", (0, 0), (1_920, 1_080), true, Rotation::Degrees0),
            monitor("b", (1_920, 0), (1_920, 1_080), false, Rotation::Degrees0),
        ])
        .expect("requested topology");
        plan_topology(&requested, generation(), &inventory).expect("plan")
    }

    fn placed(monitor: &WindowsMonitorPlan) -> ActiveOutputPlacement {
        ActiveOutputPlacement {
            adapter_luid: monitor.adapter_luid,
            target_id: monitor.target_id,
            x: monitor.x,
            y: monitor.y,
            width: monitor.width,
            height: monitor.height,
        }
    }

    #[test]
    fn a_desktop_that_is_exactly_the_plan_has_no_drift() {
        let plan = two_display_plan();
        let active = plan.monitors.iter().map(placed).collect::<Vec<_>>();
        assert_eq!(topology_drift(&plan, &active), None);
        assert_eq!(drift_response(None, 0), DriftResponse::Kept);
    }

    // The lab regression: switching HDR on for both session displays made
    // Windows bring the desk's display back beside them, so the desktop grew
    // from 3840x1080 to 6400x1600 before input started.
    #[test]
    fn a_display_windows_brings_back_after_an_hdr_change_is_drift_and_is_put_back_once() {
        let plan = two_display_plan();
        let mut active = plan.monitors.iter().map(placed).collect::<Vec<_>>();
        let desk = ActiveOutputPlacement {
            adapter_luid: luid(1),
            target_id: 0,
            x: 3_840,
            y: 0,
            width: 2_560,
            height: 1_600,
        };
        active.push(desk);
        let drift = topology_drift(&plan, &active).expect("drift");
        assert_eq!(drift.unplanned, vec![desk]);
        assert!(drift.missing.is_empty() && drift.displaced.is_empty());
        assert_eq!(
            drift.to_string(),
            "unplanned active output(s): target 0 2560x1600@3840,0"
        );
        assert_eq!(drift_response(Some(&drift), 0), DriftResponse::Reassert);
        assert_eq!(
            drift_response(Some(&drift), MAX_TOPOLOGY_REASSERTIONS),
            DriftResponse::Refuse
        );
    }

    #[test]
    fn a_moved_or_missing_planned_monitor_is_drift() {
        let plan = two_display_plan();
        let first = placed(&plan.monitors[0]);
        let mut moved = placed(&plan.monitors[1]);
        moved.x += 1;
        let drift = topology_drift(&plan, &[first, moved]).expect("drift");
        assert_eq!(drift.displaced, vec![plan.monitors[1].session_monitor_id]);
        let drift = topology_drift(&plan, &[first]).expect("drift");
        assert_eq!(drift.missing, vec![plan.monitors[1].session_monitor_id]);
        assert!(drift.unplanned.is_empty());
    }

    #[test]
    fn drift_is_judged_by_key_whatever_order_windows_lists_the_outputs_in() {
        let plan = two_display_plan();
        let mut active = plan.monitors.iter().map(placed).collect::<Vec<_>>();
        active.reverse();
        assert_eq!(topology_drift(&plan, &active), None);
    }

    #[test]
    fn an_output_windows_lists_twice_is_never_the_plan() {
        let plan = two_display_plan();
        let mut active = plan.monitors.iter().map(placed).collect::<Vec<_>>();
        let mut again = active[0];
        again.x = 7_680;
        active.push(again);
        let drift = topology_drift(&plan, &active).expect("a repeated output is drift");
        assert_eq!(
            drift.unplanned,
            vec![again],
            "the later listing, never chosen"
        );
        assert!(drift.missing.is_empty() && drift.displaced.is_empty());
        assert_eq!(drift_response(Some(&drift), 0), DriftResponse::Reassert);
        active.pop();
        active.push(active[0]);
        assert_eq!(
            topology_drift(&plan, &active).map(|drift| drift.unplanned.len()),
            Some(1),
            "even an identical repeat"
        );
    }

    /// The drift before it moved onto `applied_topology`, kept to prove that
    /// every reading without a repeated output gives the same answer.
    fn drift_before_applied_topology(
        plan: &WindowsTopologyPlan,
        active: &[ActiveOutputPlacement],
    ) -> Option<TopologyDrift> {
        let is = |output: &ActiveOutputPlacement, monitor: &WindowsMonitorPlan| {
            output.adapter_luid == monitor.adapter_luid && output.target_id == monitor.target_id
        };
        let mut drift = TopologyDrift {
            unplanned: active
                .iter()
                .filter(|output| !plan.monitors.iter().any(|monitor| is(output, monitor)))
                .copied()
                .collect(),
            ..TopologyDrift::default()
        };
        for monitor in &plan.monitors {
            match active.iter().find(|output| is(output, monitor)) {
                None => drift.missing.push(monitor.session_monitor_id),
                Some(output)
                    if (output.x, output.y, output.width, output.height)
                        != (monitor.x, monitor.y, monitor.width, monitor.height) =>
                {
                    drift.displaced.push(monitor.session_monitor_id);
                }
                Some(_) => {}
            }
        }
        let exact =
            drift.unplanned.is_empty() && drift.missing.is_empty() && drift.displaced.is_empty();
        (!exact).then_some(drift)
    }

    #[test]
    fn drift_without_a_repeated_output_is_what_it_was_before() {
        let plan = two_display_plan();
        let mut pool = plan.monitors.iter().map(placed).collect::<Vec<_>>();
        for monitor in plan.monitors.iter().map(placed) {
            pool.push(ActiveOutputPlacement {
                x: monitor.x + 8,
                ..monitor
            });
            pool.push(ActiveOutputPlacement {
                width: monitor.width / 2,
                ..monitor
            });
        }
        pool.push(ActiveOutputPlacement {
            adapter_luid: luid(1),
            target_id: 0,
            x: 3_840,
            y: 0,
            width: 2_560,
            height: 1_600,
        });
        pool.push(ActiveOutputPlacement {
            adapter_luid: luid(9),
            target_id: 4,
            x: -1_920,
            y: 0,
            width: 1_920,
            height: 1_080,
        });
        let mut checked = 0;
        for mask in 0_u32..(1 << pool.len()) {
            let mut active: Vec<ActiveOutputPlacement> = (0..pool.len())
                .filter(|index| mask & (1 << index) != 0)
                .map(|index| pool[index])
                .collect();
            let keys = active
                .iter()
                .map(|output| (output.adapter_luid, output.target_id))
                .collect::<Vec<_>>();
            if (1..keys.len()).any(|index| keys[..index].contains(&keys[index])) {
                continue;
            }
            for _ in 0..2 {
                assert_eq!(
                    topology_drift(&plan, &active),
                    drift_before_applied_topology(&plan, &active),
                    "{active:?}"
                );
                active.reverse();
                checked += 1;
            }
        }
        assert!(checked > 50, "{checked}");
    }

    #[test]
    fn missing_and_moved_monitors_are_reported_in_the_plan_order() {
        let plan = two_display_plan();
        let mut moved = placed(&plan.monitors[0]);
        moved.y += 10;
        let drift = topology_drift(&plan, &[moved]).expect("drift");
        assert_eq!(drift.displaced, vec![plan.monitors[0].session_monitor_id]);
        assert_eq!(drift.missing, vec![plan.monitors[1].session_monitor_id]);
        assert_eq!(
            drift.to_string(),
            "missing monitor(s): 2; moved monitor(s): 1"
        );
    }

    #[test]
    fn each_monitor_gets_the_ui_scale_its_millimetres_ask_for_not_its_stream_ratio() {
        // Match my layout with a fixed Remote UI scale of 150%: a point
        // stream (ratio 1) and a 2x backing stream; and, without
        // millimetres, a 2x stream keeps its ratio.
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(1), 1, 2_880, 1_800),
            output(luid(1), 2, 2_880, 1_800),
        ])
        .expect("inventory");
        let mm = |pixels: u16, percent: f32| f32::from(pixels) * 25.4 / (96.0 * percent / 100.0);
        let mut point = monitor("point", (0, 0), (1_920, 1_080), true, Rotation::Degrees0);
        point.monitor.width_mm = mm(1_920, 150.0);
        point.monitor.height_mm = mm(1_080, 150.0);
        let mut backing = monitor_scaled(
            "backing",
            (1_920, 0),
            (2_880, 1_800),
            (1_440, 900),
            2.0,
            false,
            Rotation::Degrees0,
        );
        backing.monitor.width_mm = mm(2_880, 300.0);
        backing.monitor.height_mm = mm(1_800, 300.0);
        let legacy = monitor_scaled(
            "legacy",
            (3_360, 0),
            (2_880, 1_800),
            (1_440, 900),
            2.0,
            false,
            Rotation::Degrees0,
        );
        let requested =
            RequestedMonitorTopology::new(vec![point, backing, legacy]).expect("topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        let scales = ["point", "backing", "legacy"].map(|id| {
            let monitor = monitor_plan(&plan, id);
            (monitor.ui_scale.step_percent, monitor.ui_scale.basis)
        });
        assert_eq!(
            scales,
            [
                (150, crate::ScaleBasis::RequestedDensity),
                (300, crate::ScaleBasis::RequestedDensity),
                (200, crate::ScaleBasis::BackingPixels),
            ]
        );
        // The region scale stays the stream's ratio.
        assert_eq!(monitor_plan(&plan, "point").scale.get(), 120);
        assert_eq!(monitor_plan(&plan, "backing").scale.get(), 240);
    }

    #[test]
    fn three_monitor_mixed_scale_chain_has_no_gap_or_overlap() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(1), 1, 1_920, 1_080),
            output(luid(1), 2, 1_920, 1_080),
        ])
        .expect("inventory");

        // Regression for the former global-primary-scale defect: the 2x
        // primary used to convert the second (1x -> 1.5x) hop's absolute
        // logical offset with its own scale, leaving a +1280px gap between
        // the middle and tail monitors. Edge-aware placement converts each
        // hop against its own neighbor, so every hop is flush.
        let gap_requested = RequestedMonitorTopology::new(vec![
            monitor_scaled(
                "gap-primary",
                (0, 0),
                (1_920, 1_080),
                (960, 540),
                2.0,
                true,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "gap-middle",
                (960, 0),
                (1_280, 720),
                (1_280, 720),
                1.0,
                false,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "gap-tail",
                (2_240, 0),
                (1_200, 900),
                (800, 600),
                1.5,
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("gap topology");
        let gap_plan = plan_topology(&gap_requested, generation(), &inventory).expect("gap plan");
        let gap_primary = monitor_plan(&gap_plan, "gap-primary");
        let gap_middle = monitor_plan(&gap_plan, "gap-middle");
        let gap_tail = monitor_plan(&gap_plan, "gap-tail");
        assert_eq!(placed_rect(gap_primary), (0, 0, 1_920, 1_080));
        assert_eq!(placed_rect(gap_middle), (1_920, 0, 1_280, 720));
        assert_eq!(placed_rect(gap_tail), (3_200, 0, 1_200, 900));
        assert_horizontal_chain_is_flush(&[gap_primary, gap_middle, gap_tail]);
        assert_no_overlap_and_exact_signed_bounds(&gap_plan);
        assert_eq!(gap_plan.desktop_width, 4_400);
        assert_eq!(gap_plan.desktop_height, 1_080);

        // The inverse fixture covers the matching overlap defect: a 1x
        // primary used to under-convert the hop after a 2x middle monitor,
        // producing a -960px separation (a real overlap of two physical
        // outputs). It is now flush as well.
        let overlap_requested = RequestedMonitorTopology::new(vec![
            monitor_scaled(
                "overlap-primary",
                (0, 0),
                (1_280, 720),
                (1_280, 720),
                1.0,
                true,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "overlap-middle",
                (1_280, 0),
                (1_920, 1_080),
                (960, 540),
                2.0,
                false,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "overlap-tail",
                (2_240, 0),
                (1_280, 960),
                (1_024, 768),
                1.25,
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("overlap topology");
        let overlap_plan =
            plan_topology(&overlap_requested, generation(), &inventory).expect("overlap plan");
        let overlap_primary = monitor_plan(&overlap_plan, "overlap-primary");
        let overlap_middle = monitor_plan(&overlap_plan, "overlap-middle");
        let overlap_tail = monitor_plan(&overlap_plan, "overlap-tail");
        assert_eq!(placed_rect(overlap_primary), (0, 0, 1_280, 720));
        assert_eq!(placed_rect(overlap_middle), (1_280, 0, 1_920, 1_080));
        assert_eq!(placed_rect(overlap_tail), (3_200, 0, 1_280, 960));
        assert_horizontal_chain_is_flush(&[overlap_primary, overlap_middle, overlap_tail]);
        assert_no_overlap_and_exact_signed_bounds(&overlap_plan);
        assert_eq!(overlap_plan.desktop_width, 4_480);
        assert_eq!(overlap_plan.desktop_height, 1_080);
    }

    #[test]
    fn four_monitor_mixed_scale_chain_has_no_gap_or_overlap() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_280, 720),
            output(luid(1), 1, 1_920, 1_080),
            output(luid(2), 0, 1_280, 960),
            output(luid(2), 1, 1_200, 900),
        ])
        .expect("inventory");
        // Four distinct scales (1x, 2x, 1.25x, 1.5x) chained left to right,
        // so every hop is converted against a differently scaled neighbor.
        let requested = RequestedMonitorTopology::new(vec![
            monitor_scaled(
                "a",
                (0, 0),
                (1_280, 720),
                (1_280, 720),
                1.0,
                true,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "b",
                (1_280, 0),
                (1_920, 1_080),
                (960, 540),
                2.0,
                false,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "c",
                (2_240, 0),
                (1_280, 960),
                (1_024, 768),
                1.25,
                false,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "d",
                (3_264, 0),
                (1_200, 900),
                (800, 600),
                1.5,
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        let a = monitor_plan(&plan, "a");
        let b = monitor_plan(&plan, "b");
        let c = monitor_plan(&plan, "c");
        let d = monitor_plan(&plan, "d");
        assert_eq!(placed_rect(a), (0, 0, 1_280, 720));
        assert_eq!(placed_rect(b), (1_280, 0, 1_920, 1_080));
        assert_eq!(placed_rect(c), (3_200, 0, 1_280, 960));
        assert_eq!(placed_rect(d), (4_480, 0, 1_200, 900));
        assert_horizontal_chain_is_flush(&[a, b, c, d]);
        assert_no_overlap_and_exact_signed_bounds(&plan);
        assert_eq!(plan.desktop_width, 5_680);
        assert_eq!(plan.desktop_height, 1_080);
        // Exact modes stay the native requested ones, unaffected by placement.
        assert_eq!((b.mode_width, b.mode_height), (1_920, 1_080));
        assert_eq!((d.mode_width, d.mode_height), (1_200, 900));
    }

    #[test]
    fn mixed_scale_chain_above_the_primary_stays_flush_and_signed() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(1), 1, 1_280, 720),
            output(luid(1), 2, 1_200, 1_080),
        ])
        .expect("inventory");
        // A vertical mixed-scale stack growing upwards from the primary: both
        // hops carry negative host coordinates and both must stay flush.
        let requested = RequestedMonitorTopology::new(vec![
            monitor_scaled(
                "primary",
                (0, 0),
                (1_920, 1_080),
                (960, 540),
                2.0,
                true,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "above",
                (0, -720),
                (1_280, 720),
                (1_280, 720),
                1.0,
                false,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "top",
                (0, -1_440),
                (1_200, 1_080),
                (800, 720),
                1.5,
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        let primary = monitor_plan(&plan, "primary");
        let above = monitor_plan(&plan, "above");
        let top = monitor_plan(&plan, "top");
        assert_eq!(placed_rect(primary), (0, 0, 1_920, 1_080));
        assert_eq!(placed_rect(above), (0, -720, 1_280, 720));
        assert_eq!(placed_rect(top), (0, -1_800, 1_200, 1_080));
        assert_vertical_chain_is_flush(&[top, above, primary]);
        assert_no_overlap_and_exact_signed_bounds(&plan);
        assert_eq!((plan.desktop_x, plan.desktop_y), (0, -1_800));
        assert_eq!((plan.desktop_width, plan.desktop_height), (1_920, 2_880));
    }

    #[test]
    fn mixed_scale_chain_across_a_rotated_hop_stays_flush() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(1), 1, 1_080, 1_920),
            output(luid(1), 2, 1_280, 720),
        ])
        .expect("inventory");
        // The middle monitor's CCD source mode is already in desktop
        // orientation. Windows rotates the target timing separately, so the
        // chain continues from the source width, not the landscape timing.
        let requested = RequestedMonitorTopology::new(vec![
            monitor_scaled(
                "primary",
                (0, 0),
                (1_920, 1_080),
                (960, 540),
                2.0,
                true,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "portrait",
                (960, 0),
                (1_080, 1_920),
                (540, 960),
                2.0,
                false,
                Rotation::Degrees90,
            ),
            monitor_scaled(
                "tail",
                (1_500, 0),
                (1_280, 720),
                (1_280, 720),
                1.0,
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        let primary = monitor_plan(&plan, "primary");
        let portrait = monitor_plan(&plan, "portrait");
        let tail = monitor_plan(&plan, "tail");
        assert_eq!(placed_rect(primary), (0, 0, 1_920, 1_080));
        assert_eq!((portrait.width, portrait.height), (1_080, 1_920));
        assert_eq!((portrait.mode_width, portrait.mode_height), (1_920, 1_080));
        assert_eq!(placed_rect(portrait), (1_920, 0, 1_080, 1_920));
        assert_eq!(placed_rect(tail), (3_000, 0, 1_280, 720));
        assert_horizontal_chain_is_flush(&[primary, portrait, tail]);
        assert_no_overlap_and_exact_signed_bounds(&plan);
        assert_eq!((plan.desktop_width, plan.desktop_height), (4_280, 1_920));
        let (regions, applied_regions) = plan.region_sets().expect("regions");
        let portrait_region = regions
            .get(RegionId::new(2).expect("portrait id"))
            .expect("portrait region");
        assert_eq!(
            portrait_region.physical_size(),
            PhysicalSize::new(1_080, 1_920).unwrap()
        );
        assert_eq!(portrait_region.transform(), OutputTransform::Normal);
        let applied_portrait = applied_regions
            .get(portrait_region.id())
            .expect("applied portrait");
        assert_eq!(
            applied_portrait.applied_rect().origin(),
            AppliedPoint::new(1_920, 0)
        );
        assert_eq!(
            applied_portrait.applied_rect().size(),
            AppliedSize::new(1_080, 1_920).unwrap()
        );
    }

    #[test]
    fn generates_explicit_shared_regions_for_mixed_scale_signed_layout() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(1), 1, 1_280, 960),
        ])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor_scaled(
                "main",
                (0, 0),
                (1_920, 1_080),
                (1_920, 1_080),
                1.0,
                true,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "left",
                (-1_024, -96),
                (1_280, 960),
                (1_024, 768),
                1.25,
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        let (regions, applied) = plan.region_sets().expect("shared regions");
        assert_eq!(regions.generation().get(), plan.generation.get());
        assert_eq!(applied.generation(), regions.generation());
        let left = regions
            .get(RegionId::new(2).expect("left id"))
            .expect("left region");
        let left_plan = plan
            .monitors
            .iter()
            .find(|monitor| monitor.session_monitor_id.get() == 2)
            .expect("left monitor plan");
        assert_eq!(
            left.output_identity().as_str(),
            format!(
                "luid:{}:{}:target:{}",
                left_plan.adapter_luid.high_part,
                left_plan.adapter_luid.low_part,
                left_plan.target_id
            )
        );
        assert_eq!(
            left.logical_rect().origin(),
            LogicalPoint::from_pixels(-1_024, -96).expect("logical origin")
        );
        assert_eq!(
            left.logical_rect().size(),
            LogicalSize::from_pixels(1_024, 768).expect("logical size")
        );
        assert_eq!(left.physical_size(), PhysicalSize::new(1_280, 960).unwrap());
        assert_eq!(left.scale().get(), 150);
        let applied_left = applied.get(left.id()).expect("applied left");
        // The 1.25x monitor is placed flush against the primary's left edge
        // by its own 1280px footprint width, not by its 1024 logical width:
        // the former global-primary-scale placement produced -1024, which
        // overlapped the primary by 256px.
        assert_eq!(
            applied_left.applied_rect().origin(),
            AppliedPoint::new(-1_280, -96)
        );
        assert_eq!(
            applied_left.applied_rect().size(),
            AppliedSize::new(1_280, 960).unwrap()
        );
        assert_eq!(horizontal_separation_px(left_plan, plan.primary()), 0);
        assert_no_overlap_and_exact_signed_bounds(&plan);
        assert_eq!((plan.desktop_x, plan.desktop_y), (-1_280, -96));
        assert_eq!((plan.desktop_width, plan.desktop_height), (3_200, 1_176));
    }

    #[test]
    fn plans_four_monitors() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(1), 1, 1_920, 1_080),
            output(luid(2), 0, 1_920, 1_080),
            output(luid(2), 1, 1_920, 1_080),
        ])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("a", (0, 0), (1_920, 1_080), true, Rotation::Degrees0),
            monitor("b", (1_920, 0), (1_920, 1_080), false, Rotation::Degrees0),
            monitor("c", (3_840, 0), (1_920, 1_080), false, Rotation::Degrees0),
            monitor("d", (5_760, 0), (1_920, 1_080), false, Rotation::Degrees0),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        assert_eq!(plan.monitors.len(), 4);
        assert_eq!(plan.desktop_width, 7_680);
    }

    #[test]
    fn assigns_outputs_across_non_contiguous_multi_gpu_targets_by_stable_identity() {
        // Two adapters, each exposing target ids 0 and 2 (non-contiguous, and
        // colliding numerically across adapters) — the plan must key
        // assignment on `(adapter_luid, target_id)`, never a global ordinal.
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(10), 0, 1_920, 1_080),
            output(luid(10), 2, 1_920, 1_080),
            output(luid(20), 0, 1_920, 1_080),
            output(luid(20), 2, 1_920, 1_080),
        ])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("a", (0, 0), (1_920, 1_080), true, Rotation::Degrees0),
            monitor("b", (1_920, 0), (1_920, 1_080), false, Rotation::Degrees0),
            monitor("c", (3_840, 0), (1_920, 1_080), false, Rotation::Degrees0),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        // The primary is assigned the first inventory slot: adapter 10 / target 0.
        assert_eq!(plan.primary().adapter_luid, luid(10));
        assert_eq!(plan.primary().target_id, 0);
        // Every assigned (adapter_luid, target_id) pair must be unique.
        let mut seen = std::collections::BTreeSet::new();
        for monitor_plan in &plan.monitors {
            assert!(seen.insert((
                monitor_plan.adapter_luid.low_part,
                monitor_plan.adapter_luid.high_part,
                monitor_plan.target_id
            )));
        }
    }

    #[test]
    fn primary_is_assigned_first_inventory_output_even_when_listed_second_in_the_roster() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(1), 1, 2_560, 1_440),
        ])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("a", (-1_920, 0), (1_920, 1_080), false, Rotation::Degrees0),
            monitor("b", (0, 0), (2_560, 1_440), true, Rotation::Degrees0),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        let primary = plan.primary();
        assert_eq!(primary.client_display_id, "b");
        assert_eq!(primary.target_id, 0);
    }

    #[test]
    fn plan_carries_client_display_color_to_each_physical_monitor() {
        let inventory = PhysicalOutputInventory::new(vec![output(luid(1), 0, 3_600, 2_260)])
            .expect("inventory");
        // arcen-outputs names no protocol type: build the message the way
        // a Display P3 panel with HDR on and 16x headroom reports itself.
        let color = arcen_media::display_color::WindowsOutputColor {
            hdr_enabled: true,
            primaries: [[0.680, 0.320], [0.265, 0.690], [0.150, 0.060]],
            min_luminance: 0.0,
            max_luminance: 1_600.0,
            max_full_frame_luminance: 1_600.0,
            sdr_white_nits: Some(100.0),
        };
        let requested = RequestedMonitorTopology::new(vec![monitor_scaled_with_color(
            "xdr",
            (0, 0),
            (3_600, 2_260),
            color,
        )])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        let planned_color = plan.monitors[0].color.expect("display color");
        assert_eq!(
            planned_color.gamut(),
            arcen_media::ColorPrimaries::DisplayP3
        );
        assert!(planned_color.is_hdr());
        assert_eq!(planned_color.hdr_headroom(), Some(16.0));
    }

    #[test]
    fn host_regions_use_windows_ccd_oriented_source_convention() {
        let inventory = PhysicalOutputInventory::new(vec![output(luid(1), 0, 1_080, 1_920)])
            .expect("inventory");
        // Windows CCD uses an already-oriented source surface and applies
        // rotation to the native target timing separately.
        // For a 90-degree 1080x1920 source, the target timing is 1920x1080.
        let rotated = Monitor {
            identity: MonitorIdentity {
                id: "a".to_owned(),
                name: "Display a".to_owned(),
                vendor: 0,
                model: 0,
                serial: 0,
            },
            x: 0,
            y: 0,
            width_px: 1_080,
            height_px: 1_920,
            scale: 1.0,
            refresh_hz: 60,
            rotation: Rotation::Degrees90,
            primary: true,
            width_mm: 0.0,
            height_mm: 0.0,
            color: None,
        };
        let requested_monitor =
            RequestedMonitor::new(rotated, 1_920, 1_080).expect("requested monitor");
        let requested =
            RequestedMonitorTopology::new(vec![requested_monitor]).expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        let applied = &plan.monitors[0];
        assert_eq!((applied.width, applied.height), (1_080, 1_920));
        assert_eq!((applied.mode_width, applied.mode_height), (1_920, 1_080));
        let (regions, applied_regions) = plan.region_sets().expect("rotated regions");
        let region = regions.primary();
        assert_eq!(
            region.physical_size(),
            PhysicalSize::new(1_080, 1_920).unwrap()
        );
        assert_eq!(region.transform(), OutputTransform::Normal);
        assert_eq!(
            applied_regions.primary().applied_rect().size(),
            AppliedSize::new(1_080, 1_920).unwrap()
        );
    }

    #[test]
    fn physical_portrait_secondary_uses_portrait_source_and_landscape_target_timing() {
        let mut primary_output = fixed_mode_output(
            luid(1),
            0,
            vec![OutputMode {
                width: 5_120,
                height: 2_880,
                refresh_hz: 60,
            }],
        );
        primary_output.supported_rotations = Rotation::ALL.to_vec();
        let mut portrait_output = fixed_mode_output(
            luid(1),
            1,
            vec![OutputMode {
                width: 5_120,
                height: 2_880,
                refresh_hz: 60,
            }],
        );
        portrait_output.supported_rotations = Rotation::ALL.to_vec();
        let inventory =
            PhysicalOutputInventory::new(vec![primary_output, portrait_output]).expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor_scaled(
                "primary",
                (0, 0),
                (5_120, 2_880),
                (2_560, 1_440),
                2.0,
                true,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "portrait",
                (-1_440, -1_120),
                (2_880, 5_120),
                (1_440, 2_560),
                2.0,
                false,
                Rotation::Degrees270,
            ),
        ])
        .expect("requested topology");

        let plan = plan_topology(&requested, generation(), &inventory)
            .expect("landscape timing plus target rotation should satisfy a portrait source");
        let primary = monitor_plan(&plan, "primary");
        let portrait = monitor_plan(&plan, "portrait");

        assert_eq!(placed_rect(primary), (0, 0, 5_120, 2_880));
        assert_eq!((primary.mode_width, primary.mode_height), (5_120, 2_880));
        assert_eq!(placed_rect(portrait), (-2_880, -2_240, 2_880, 5_120));
        assert_eq!((portrait.mode_width, portrait.mode_height), (5_120, 2_880));
        assert_no_overlap_and_exact_signed_bounds(&plan);
        assert_eq!((plan.desktop_x, plan.desktop_y), (-2_880, -2_240));
        assert_eq!((plan.desktop_width, plan.desktop_height), (8_000, 5_120));
        let (regions, applied_regions) = plan.region_sets().expect("regions");
        let portrait_region = regions
            .get(RegionId::new(u32::from(portrait.session_monitor_id.get())).expect("region id"))
            .expect("portrait region");
        assert_eq!(
            portrait_region.physical_size(),
            PhysicalSize::new(2_880, 5_120).unwrap()
        );
        assert_eq!(portrait_region.transform(), OutputTransform::Normal);
        assert_eq!(
            applied_regions
                .get(portrait_region.id())
                .expect("applied portrait")
                .applied_rect()
                .size(),
            AppliedSize::new(2_880, 5_120).unwrap()
        );
    }

    #[test]
    fn pier_owned_portrait_secondary_uses_native_portrait_timing_and_identity_rotation() {
        let mut primary_output = fixed_mode_output(
            luid(1),
            0,
            vec![OutputMode {
                width: 5_120,
                height: 2_880,
                refresh_hz: 60,
            }],
        );
        primary_output.ccd_output_kind =
            crate::windows_multi_monitor::WindowsCcdOutputKind::PierOwnedTiming;
        primary_output.supported_rotations = Rotation::ALL.to_vec();
        let mut portrait_output = fixed_mode_output(
            luid(1),
            1,
            vec![OutputMode {
                width: 2_880,
                height: 5_120,
                refresh_hz: 60,
            }],
        );
        portrait_output.ccd_output_kind =
            crate::windows_multi_monitor::WindowsCcdOutputKind::PierOwnedTiming;
        portrait_output.supported_rotations = Rotation::ALL.to_vec();
        let inventory =
            PhysicalOutputInventory::new(vec![primary_output, portrait_output]).expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor_scaled(
                "primary",
                (0, 0),
                (5_120, 2_880),
                (2_560, 1_440),
                2.0,
                true,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "portrait",
                (-1_440, -1_120),
                (2_880, 5_120),
                (1_440, 2_560),
                2.0,
                false,
                Rotation::Degrees270,
            ),
        ])
        .expect("requested topology");

        let plan = plan_topology(&requested, generation(), &inventory)
            .expect("native portrait timing should satisfy a Pier-owned output");
        let portrait = monitor_plan(&plan, "portrait");

        assert_eq!(placed_rect(portrait), (-2_880, -2_240, 2_880, 5_120));
        assert_eq!((portrait.mode_width, portrait.mode_height), (2_880, 5_120));
        assert_eq!(portrait.rotation, Rotation::Degrees0);
        let (regions, applied_regions) = plan.region_sets().expect("regions");
        let portrait_region = regions
            .get(RegionId::new(u32::from(portrait.session_monitor_id.get())).expect("region id"))
            .expect("portrait region");
        assert_eq!(
            portrait_region.physical_size(),
            PhysicalSize::new(2_880, 5_120).unwrap()
        );
        assert_eq!(portrait_region.transform(), OutputTransform::Normal);
        assert_eq!(
            applied_regions
                .get(portrait_region.id())
                .expect("applied portrait")
                .applied_rect()
                .size(),
            AppliedSize::new(2_880, 5_120).unwrap()
        );
    }

    #[test]
    fn rejects_rotation_the_assigned_output_does_not_support() {
        let mut fixed = fixed_mode_output(
            luid(1),
            0,
            vec![OutputMode {
                width: 1_920,
                height: 1_080,
                refresh_hz: 60,
            }],
        );
        fixed.supported_rotations = vec![Rotation::Degrees0];
        let inventory = PhysicalOutputInventory::new(vec![fixed]).expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![monitor(
            "a",
            (0, 0),
            (1_920, 1_080),
            true,
            Rotation::Degrees90,
        )])
        .expect("requested topology");
        let error = plan_topology(&requested, generation(), &inventory).expect_err("rejected");
        assert!(matches!(
            error,
            WindowsTopologyError::UnsupportedRotation { .. }
        ));
    }

    #[test]
    fn preserves_signed_negative_origins_without_translating_to_zero() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(1), 1, 1_920, 1_080),
        ])
        .expect("inventory");
        // "b" sits to the left of the primary at a negative logical origin.
        let requested = RequestedMonitorTopology::new(vec![
            monitor("a", (0, 0), (1_920, 1_080), true, Rotation::Degrees0),
            monitor("b", (-1_920, 0), (1_920, 1_080), false, Rotation::Degrees0),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        // Unlike the Linux/Xorg planner, Windows never translates a
        // negative-origin layout to a non-negative one: the primary stays
        // at desktop `(0, 0)` and "b" keeps its true, negative offset.
        let a = plan
            .monitors
            .iter()
            .find(|monitor| monitor.client_display_id == "a")
            .expect("a");
        assert_eq!(a.x, 0);
        assert_eq!(a.y, 0);
        let b = plan
            .monitors
            .iter()
            .find(|monitor| monitor.client_display_id == "b")
            .expect("b");
        assert_eq!(b.x, -1_920);
        assert_eq!(b.y, 0);
        assert_eq!(plan.desktop_x, -1_920);
        assert_eq!(plan.desktop_y, 0);
        assert_eq!(plan.desktop_width, 3_840);
        assert_eq!(plan.desktop_height, 1_080);
    }

    #[test]
    fn mixed_scale_negative_origin_stays_signed_and_flush() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_440, 900),
            output(luid(1), 1, 1_280, 720),
        ])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor_scaled(
                "primary",
                (0, 0),
                (1_440, 900),
                (960, 600),
                1.5,
                true,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "left",
                (-1_280, 0),
                (1_280, 720),
                (1_280, 720),
                1.0,
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        let primary = plan.primary();
        let left = monitor_plan(&plan, "left");

        // Windows never translates the primary away from (0, 0), and the
        // 1x monitor left of a 1.5x primary is placed flush against the
        // primary's own left edge using its own footprint width. The former
        // global-primary-scale placement converted -1280 logical units at the
        // primary's 1.5x scale to -1920, leaving a 640px gap.
        assert_eq!((primary.x, primary.y), (0, 0));
        assert_eq!(placed_rect(left), (-1_280, 0, 1_280, 720));
        assert_eq!(horizontal_separation_px(left, primary), 0);
        assert_no_overlap_and_exact_signed_bounds(&plan);
        assert_eq!((plan.desktop_x, plan.desktop_y), (-1_280, 0));
        assert_eq!((plan.desktop_width, plan.desktop_height), (2_720, 900));
    }

    #[test]
    fn preserves_signed_negative_origin_for_a_monitor_placed_above_the_primary() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(1), 1, 1_920, 1_080),
        ])
        .expect("inventory");
        // "b" sits directly above the primary at a negative logical origin.
        let requested = RequestedMonitorTopology::new(vec![
            monitor("a", (0, 0), (1_920, 1_080), true, Rotation::Degrees0),
            monitor("b", (0, -1_080), (1_920, 1_080), false, Rotation::Degrees0),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        let a = plan
            .monitors
            .iter()
            .find(|monitor| monitor.client_display_id == "a")
            .expect("a");
        assert_eq!((a.x, a.y), (0, 0));
        let b = plan
            .monitors
            .iter()
            .find(|monitor| monitor.client_display_id == "b")
            .expect("b");
        assert_eq!((b.x, b.y), (0, -1_080));
        assert_eq!(plan.desktop_x, 0);
        assert_eq!(plan.desktop_y, -1_080);
        assert_eq!(plan.desktop_height, 2_160);
    }

    #[test]
    fn a_diagonal_corner_touch_is_not_an_edge_and_uses_the_primary_scale() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(1), 1, 1_280, 720),
        ])
        .expect("inventory");
        // Corner contact shares exactly one point and has no
        // perpendicular-axis overlap, so it is a genuine layout gap rather
        // than an ambiguous edge to snap to: the monitor keeps its absolute
        // logical offset converted at the primary's own scale.
        let requested = RequestedMonitorTopology::new(vec![
            monitor_scaled(
                "primary",
                (0, 0),
                (1_920, 1_080),
                (960, 540),
                2.0,
                true,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "diagonal",
                (960, 540),
                (1_280, 720),
                (1_280, 720),
                1.0,
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        assert_eq!(
            placed_rect(monitor_plan(&plan, "primary")),
            (0, 0, 1_920, 1_080)
        );
        assert_eq!(
            placed_rect(monitor_plan(&plan, "diagonal")),
            (1_920, 1_080, 1_280, 720)
        );
        assert_no_overlap_and_exact_signed_bounds(&plan);
        assert_eq!((plan.desktop_width, plan.desktop_height), (3_200, 1_800));
    }

    #[test]
    fn a_monitor_touching_two_neighbors_anchors_deterministically_on_the_first_reached() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(1), 1, 1_280, 720),
            output(luid(1), 2, 1_440, 810),
        ])
        .expect("inventory");
        // `corner` touches two logical edges at once: the primary's bottom
        // edge and `right`'s left edge. Under mixed scales those two
        // adjacencies cannot both be honored (each neighbor converts the
        // shared edge at its own scale), so the walk is ambiguous by
        // construction. It must still resolve deterministically -- the
        // breadth-first spanning tree anchors on the first-reached neighbor,
        // the primary -- and must never resolve into an overlap.
        let requested = RequestedMonitorTopology::new(vec![
            monitor_scaled(
                "primary",
                (0, 0),
                (1_920, 1_080),
                (960, 540),
                2.0,
                true,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "right",
                (960, 0),
                (1_280, 720),
                (1_280, 720),
                1.0,
                false,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "corner",
                (0, 540),
                (1_440, 810),
                (960, 540),
                1.5,
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        let primary = monitor_plan(&plan, "primary");
        let right = monitor_plan(&plan, "right");
        let corner = monitor_plan(&plan, "corner");
        assert_eq!(placed_rect(primary), (0, 0, 1_920, 1_080));
        assert_eq!(placed_rect(right), (1_920, 0, 1_280, 720));
        assert_eq!(placed_rect(corner), (0, 1_080, 1_440, 810));
        assert_horizontal_chain_is_flush(&[primary, right]);
        assert_vertical_chain_is_flush(&[primary, corner]);
        assert_no_overlap_and_exact_signed_bounds(&plan);
        assert_eq!((plan.desktop_width, plan.desktop_height), (3_200, 1_890));

        // Same roster, `corner` listed before `right`: the primary is still
        // reached first for both, so placement is identical regardless of
        // roster order.
        let reordered = RequestedMonitorTopology::new(vec![
            monitor_scaled(
                "primary",
                (0, 0),
                (1_920, 1_080),
                (960, 540),
                2.0,
                true,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "corner",
                (0, 540),
                (1_440, 810),
                (960, 540),
                1.5,
                false,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "right",
                (960, 0),
                (1_280, 720),
                (1_280, 720),
                1.0,
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("reordered topology");
        let reordered_plan =
            plan_topology(&reordered, generation(), &inventory).expect("reordered plan");
        assert_eq!(
            placed_rect(monitor_plan(&reordered_plan, "corner")),
            (0, 1_080, 1_440, 810)
        );
        assert_eq!(
            placed_rect(monitor_plan(&reordered_plan, "right")),
            (1_920, 0, 1_280, 720)
        );
        assert_no_overlap_and_exact_signed_bounds(&reordered_plan);
    }

    #[test]
    fn a_disconnected_monitor_is_moved_flush_as_windows_sets_it() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(1), 1, 1_280, 720),
        ])
        .expect("inventory");
        // No touching edge anywhere: Windows keeps no gap, so the island
        // goes flush against the primary on its own side (#968).
        let requested = RequestedMonitorTopology::new(vec![
            monitor_scaled(
                "primary",
                (0, 0),
                (1_920, 1_080),
                (960, 540),
                2.0,
                true,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "island",
                (2_000, 0),
                (1_280, 720),
                (1_280, 720),
                1.0,
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        let island = monitor_plan(&plan, "island");
        assert_eq!(placed_rect(island), (1_920, 0, 1_280, 720));
        assert_no_overlap_and_exact_signed_bounds(&plan);
        assert_eq!((plan.desktop_width, plan.desktop_height), (3_200, 1_080));
    }

    /// The lab's two-screen session (#968): the Deck's middle 3008-wide
    /// monitor was left out by the offer, its portrait monitor kept its
    /// place beyond it at x -4700, and Windows set it at -1692.
    #[test]
    fn a_portrait_monitor_beyond_a_left_out_one_is_placed_flush() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_800, 1_130),
            output(luid(1), 1, 1_692, 3_008),
        ])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("1", (0, 0), (1_800, 1_130), true, Rotation::Degrees0),
            monitor(
                "3",
                (-4_700, -2_293),
                (1_692, 3_008),
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        assert_eq!(
            placed_rect(monitor_plan(&plan, "3")),
            (-1_692, -2_293, 1_692, 3_008)
        );
        assert_eq!((plan.desktop_x, plan.desktop_width), (-1_692, 3_492));
    }

    /// Two screens beyond a gap keep their order and their offsets to each
    /// other whatever order the Deck lists them in (#968).
    #[test]
    fn a_cluster_beyond_a_gap_moves_as_one_in_either_roster_order() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(1), 1, 1_920, 1_080),
            output(luid(1), 2, 1_920, 1_080),
        ])
        .expect("inventory");
        let primary = monitor("p", (0, 0), (1_920, 1_080), true, Rotation::Degrees0);
        let near = monitor(
            "near",
            (3_840, 0),
            (1_920, 1_080),
            false,
            Rotation::Degrees0,
        );
        let far = monitor(
            "far",
            (5_760, 100),
            (1_920, 1_080),
            false,
            Rotation::Degrees0,
        );
        for roster in [
            vec![primary.clone(), far.clone(), near.clone()],
            vec![primary.clone(), near.clone(), far.clone()],
        ] {
            let requested = RequestedMonitorTopology::new(roster).expect("requested topology");
            let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
            assert_eq!(
                placed_rect(monitor_plan(&plan, "near")),
                (1_920, 0, 1_920, 1_080)
            );
            assert_eq!(
                placed_rect(monitor_plan(&plan, "far")),
                (3_840, 100, 1_920, 1_080)
            );
            assert_no_overlap_and_exact_signed_bounds(&plan);
        }
    }

    #[test]
    fn a_portrait_monitor_left_of_the_primary_is_flush() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 2_560, 1_440),
            output(luid(1), 1, 1_692, 3_008),
            output(luid(1), 2, 2_560, 1_440),
        ])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("1", (0, 0), (2_560, 1_440), true, Rotation::Degrees0),
            monitor("2", (2_560, 0), (2_560, 1_440), false, Rotation::Degrees0),
            monitor(
                "3",
                (-1_692, -784),
                (1_692, 3_008),
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plan");
        assert_eq!(
            placed_rect(monitor_plan(&plan, "3")),
            (-1_692, -784, 1_692, 3_008)
        );
        assert_eq!(
            placed_rect(monitor_plan(&plan, "2")),
            (2_560, 0, 2_560, 1_440)
        );
        assert_no_overlap_and_exact_signed_bounds(&plan);
    }

    /// Outputs that each offer one size only, as an NVIDIA headless display
    /// does once its EDID was written for one Deck monitor.
    fn provisioned_outputs() -> Vec<AvailableOutput> {
        let edid = |target_id, width, height| AvailableOutput {
            global_index: 3 - target_id,
            primary: false,
            ..fixed_mode_output(luid(1), target_id, vec![mode(width, height, 60)])
        };
        vec![
            edid(0, 2_560, 1_440),
            edid(1, 1_920, 1_080),
            edid(2, 1_692, 3_008),
        ]
    }

    #[test]
    fn bound_monitors_are_paired_with_their_outputs_in_any_enumeration_order() {
        let requested = RequestedMonitorTopology::new(vec![
            monitor("3", (-1_692, 0), (1_692, 3_008), false, Rotation::Degrees0),
            monitor("1", (0, 0), (2_560, 1_440), true, Rotation::Degrees0),
            monitor("2", (2_560, 0), (1_920, 1_080), false, Rotation::Degrees0),
        ])
        .expect("requested topology");
        let bindings = [("1", 0), ("2", 1), ("3", 2)]
            .map(|(id, target_id)| MonitorOutputBinding {
                client_display_id: id.to_owned(),
                adapter_luid: luid(1),
                target_id,
            })
            .to_vec();
        let orders = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        for order in orders {
            let outputs = provisioned_outputs();
            let permuted = order.iter().map(|&i| outputs[i].clone()).collect();
            let inventory = PhysicalOutputInventory::new(permuted)
                .expect("inventory")
                .with_bindings(bindings.clone());
            for plan in [
                plan_topology(&requested, generation(), &inventory),
                plan_current_topology(&requested, generation(), &inventory),
                plan_shown_topology(&requested, generation(), &inventory),
            ] {
                let plan = plan.unwrap_or_else(|error| panic!("{order:?}: {error}"));
                let pairing = plan
                    .monitors
                    .iter()
                    .map(|monitor| (monitor.client_display_id.as_str(), monitor.target_id))
                    .collect::<Vec<_>>();
                assert_eq!(pairing, [("3", 2), ("1", 0), ("2", 1)], "{order:?}");
            }
        }
        // Without the bindings, position decides: the order that fails.
        let outputs = provisioned_outputs();
        let inventory = PhysicalOutputInventory::new(vec![
            outputs[0].clone(),
            outputs[1].clone(),
            outputs[2].clone(),
        ])
        .expect("inventory");
        assert!(matches!(
            plan_topology(&requested, generation(), &inventory),
            Err(WindowsTopologyError::NoMatchingMode { .. })
        ));
    }

    #[test]
    fn required_bindings_refuse_empty_missing_and_ambiguous_mappings() {
        let requested = RequestedMonitorTopology::new(vec![
            monitor("1", (0, 0), (2_560, 1_440), true, Rotation::Degrees0),
            monitor("2", (2_560, 0), (1_920, 1_080), false, Rotation::Degrees0),
        ])
        .expect("requested topology");
        let bind = |id: &str, target_id| MonitorOutputBinding {
            client_display_id: id.to_owned(),
            adapter_luid: luid(1),
            target_id,
        };
        let plan = |bindings: Vec<MonitorOutputBinding>| {
            let inventory = PhysicalOutputInventory::new(provisioned_outputs())
                .expect("inventory")
                .with_bindings(bindings);
            plan_topology(&requested, generation(), &inventory)
        };
        // Every identity lost: refused, never planned by position.
        assert_eq!(
            plan(Vec::new()),
            Err(WindowsTopologyError::UnboundMonitor {
                client_display_id: "1".to_owned()
            })
        );
        // An output the inventory does not have.
        assert_eq!(
            plan(vec![bind("1", 0), bind("2", 9)]),
            Err(WindowsTopologyError::UnboundMonitor {
                client_display_id: "2".to_owned()
            })
        );
        // Two outputs for one monitor, and one output for two monitors.
        assert_eq!(
            plan(vec![bind("1", 0), bind("1", 1), bind("2", 1)]),
            Err(WindowsTopologyError::AmbiguousBinding {
                client_display_id: "1".to_owned()
            })
        );
        assert_eq!(
            plan(vec![bind("1", 0), bind("2", 0)]),
            Err(WindowsTopologyError::AmbiguousBinding {
                client_display_id: "2".to_owned()
            })
        );
        assert!(plan(vec![bind("1", 0), bind("2", 1)]).is_ok());
    }

    #[test]
    fn a_bound_inventory_refuses_a_monitor_without_its_output() {
        let requested = RequestedMonitorTopology::new(vec![
            monitor("1", (0, 0), (2_560, 1_440), true, Rotation::Degrees0),
            monitor("2", (2_560, 0), (1_920, 1_080), false, Rotation::Degrees0),
        ])
        .expect("requested topology");
        let inventory = PhysicalOutputInventory::new(provisioned_outputs())
            .expect("inventory")
            .with_bindings(vec![MonitorOutputBinding {
                client_display_id: "1".to_owned(),
                adapter_luid: luid(1),
                target_id: 0,
            }]);
        assert_eq!(
            plan_topology(&requested, generation(), &inventory),
            Err(WindowsTopologyError::UnboundMonitor {
                client_display_id: "2".to_owned()
            })
        );
    }

    #[test]
    fn a_desktop_wider_than_one_encoder_picture_is_planned() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 7_680, 4_320),
            output(luid(1), 1, 1_280, 720),
        ])
        .expect("inventory");
        // The island right of a 7680-wide primary ends at 8960px. Each display
        // is encoded on its own, so only its own size meets the encoder's
        // 8192 px ceiling.
        let requested = RequestedMonitorTopology::new(vec![
            monitor_scaled(
                "primary",
                (0, 0),
                (7_680, 4_320),
                (3_840, 2_160),
                2.0,
                true,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "island",
                (3_840, 0),
                (1_280, 720),
                (1_280, 720),
                1.0,
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("planned");
        assert_eq!((plan.desktop_width, plan.desktop_height), (8_960, 4_320));
    }

    #[test]
    fn rejects_a_placement_offset_that_overflows_the_signed_desktop() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 3_840, 2_160),
            output(luid(1), 1, 1_280, 720),
        ])
        .expect("inventory");
        // An extreme logical offset multiplied by a huge primary scale
        // cannot be represented on the signed Windows desktop: placement
        // fails closed instead of wrapping into a plausible coordinate.
        let requested = RequestedMonitorTopology::new(vec![
            monitor_scaled(
                "primary",
                (0, 0),
                (3_840, 2_160),
                (2, 2),
                1.0,
                true,
                Rotation::Degrees0,
            ),
            monitor_scaled(
                "far",
                (2_000_000_000, 0),
                (1_280, 720),
                (1_280, 720),
                1.0,
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        let error = plan_topology(&requested, generation(), &inventory).expect_err("rejected");
        assert_eq!(
            error,
            WindowsTopologyError::InvalidTopology(MediaContractError::CoordinateOverflow)
        );
    }

    #[test]
    fn rejects_a_declared_primary_not_at_logical_origin() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(1), 1, 1_920, 1_080),
        ])
        .expect("inventory");
        // The primary is declared at a nonzero logical origin: Windows must
        // reject this rather than silently re-centering the layout.
        let requested = RequestedMonitorTopology::new(vec![
            monitor("a", (100, 50), (1_920, 1_080), true, Rotation::Degrees0),
            monitor("b", (2_020, 50), (1_920, 1_080), false, Rotation::Degrees0),
        ])
        .expect("requested topology");
        let error = plan_topology(&requested, generation(), &inventory).expect_err("rejected");
        assert_eq!(
            error,
            WindowsTopologyError::PrimaryNotAtLogicalOrigin { x: 100, y: 50 }
        );
    }

    #[test]
    fn rejects_insufficient_outputs_atomically() {
        let inventory = PhysicalOutputInventory::new(vec![output(luid(1), 0, 1_920, 1_080)])
            .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("a", (0, 0), (1_920, 1_080), true, Rotation::Degrees0),
            monitor("b", (1_920, 0), (1_920, 1_080), false, Rotation::Degrees0),
        ])
        .expect("requested topology");
        let error = plan_topology(&requested, generation(), &inventory).expect_err("rejected");
        assert_eq!(
            error,
            WindowsTopologyError::InsufficientOutputs {
                requested: 2,
                available: 1,
            }
        );
    }

    #[test]
    fn rejects_a_request_with_no_matching_mode_even_when_one_monitor_would_have_fit() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            fixed_mode_output(
                luid(1),
                1,
                vec![OutputMode {
                    width: 1_280,
                    height: 720,
                    refresh_hz: 60,
                }],
            ),
        ])
        .expect("inventory");
        // "b" requests 4K, but its assigned fixed-mode output only has 720p.
        let requested = RequestedMonitorTopology::new(vec![
            monitor("a", (0, 0), (1_920, 1_080), true, Rotation::Degrees0),
            monitor("b", (1_920, 0), (3_840, 2_160), false, Rotation::Degrees0),
        ])
        .expect("requested topology");
        let error = plan_topology(&requested, generation(), &inventory).expect_err("rejected");
        assert!(matches!(error, WindowsTopologyError::NoMatchingMode { .. }));
    }

    fn mode(width: u32, height: u32, refresh_hz: u32) -> OutputMode {
        OutputMode {
            width,
            height,
            refresh_hz,
        }
    }

    /// #465: a 2560x1440 panel whose native timing runs at 59.951 Hz is
    /// enumerated by Windows as 2560x1440@59 (whole hertz rounded down),
    /// and a Deck asking 2560x1440@60 was refused as "no supported mode" in
    /// every session, although the shown fallback applied that same size.
    #[test]
    fn a_60_hz_request_takes_the_same_size_windows_lists_one_hertz_lower() {
        let inventory = PhysicalOutputInventory::new(vec![
            fixed_mode_output(
                luid(1),
                0,
                vec![
                    mode(2_560, 1_439, 59),
                    mode(2_560, 1_440, 59),
                    mode(1_920, 1_080, 60),
                ],
            ),
            fixed_mode_output(luid(1), 1, vec![mode(1_920, 1_080, 60)]),
        ])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("1", (0, 0), (2_560, 1_440), true, Rotation::Degrees0),
            monitor("2", (-1_920, 0), (1_920, 1_080), false, Rotation::Degrees0),
        ])
        .expect("requested topology");

        let plan = plan_topology(&requested, generation(), &inventory).expect("exact plan");
        let first = &plan.monitors[0];
        assert_eq!((first.width, first.height), (2_560, 1_440));
        assert_eq!(first.refresh_hz, 59, "the mode the output offers");
        let second = &plan.monitors[1];
        assert_eq!(
            (second.x, second.width, second.height),
            (-1_920, 1_920, 1_080)
        );
        assert_eq!(second.refresh_hz, 60, "an exact mode stays exact");
    }

    /// #499, the field panels: the primary's 60 Hz mode is 2560x1439
    /// (listed at 59 Hz; 2560x1440 only at 30 Hz), the other's 1920x1079.
    /// Each is driven at its own mode, unscaled, and streamed padded back to
    /// the Deck's size with one black row.
    #[test]
    fn a_panel_one_row_short_at_the_same_refresh_is_exact_and_streamed_padded() {
        let inventory = PhysicalOutputInventory::new(vec![
            fixed_mode_output(
                luid(1),
                0,
                vec![
                    mode(2_560, 1_440, 30),
                    mode(2_560, 1_439, 59),
                    mode(1_920, 1_080, 30),
                ],
            ),
            fixed_mode_output(luid(1), 1, vec![mode(1_920, 1_079, 60)]),
        ])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("1", (0, 0), (2_560, 1_440), true, Rotation::Degrees0),
            monitor("2", (-1_920, 0), (1_920, 1_080), false, Rotation::Degrees0),
        ])
        .expect("requested topology");

        let plan = plan_topology(&requested, generation(), &inventory).expect("exact plan");
        let first = &plan.monitors[0];
        assert_eq!(
            (
                first.width,
                first.height,
                first.mode_width,
                first.mode_height
            ),
            (2_560, 1_439, 2_560, 1_439),
            "the panel's own mode, not 2560x1440 at 30 Hz"
        );
        assert_eq!(first.refresh_hz, 59);
        assert_eq!(first.stream_size(), (2_560, 1_440));
        assert_eq!(
            first.stream_padding(),
            StreamPadding {
                columns: 0,
                rows: 1
            }
        );
        let second = &plan.monitors[1];
        assert_eq!(
            (second.x, second.y, second.width, second.height),
            (-1_920, 0, 1_920, 1_079)
        );
        assert_eq!(second.stream_size(), (1_920, 1_080));
        assert_eq!(
            (plan.desktop_x, plan.desktop_width, plan.desktop_height),
            (-1_920, 4_480, 1_439),
            "the desktop is what is applied"
        );
        let streams = plan.stream_bounds().expect("stream bounds");
        assert_eq!(
            (streams.x, streams.y, streams.width, streams.height),
            (-1_920, 0, 4_480, 1_440),
            "the streams are the Deck's layout"
        );
        let (requested_regions, applied) = plan.region_sets().expect("padded regions");
        assert_eq!(
            requested_regions.primary().physical_size(),
            PhysicalSize::new(2_560, 1_440).expect("size")
        );
        assert_eq!(
            applied.primary().applied_rect().size(),
            AppliedSize::new(2_560, 1_439).expect("size")
        );
    }

    #[test]
    fn exact_within_one_line_never_scales_or_crops() {
        let wanted = mode(2_560, 1_440, 60);
        assert_eq!(
            exact_within_one_line(mode(2_560, 1_440, 60), wanted),
            Some(StreamPadding::NONE)
        );
        assert_eq!(
            exact_within_one_line(mode(2_560, 1_439, 60), wanted),
            Some(StreamPadding {
                columns: 0,
                rows: 1
            })
        );
        assert_eq!(
            exact_within_one_line(mode(2_559, 1_439, 59), wanted),
            Some(StreamPadding {
                columns: 1,
                rows: 1
            })
        );
        // Another refresh, a larger desktop (it would be cropped), two lines
        // short, and an odd Deck size are not exact.
        for offered in [
            mode(2_560, 1_439, 30),
            mode(2_560, 1_441, 60),
            mode(2_560, 1_438, 60),
        ] {
            assert_eq!(exact_within_one_line(offered, wanted), None, "{offered:?}");
        }
        assert_eq!(
            exact_within_one_line(mode(1_920, 1_079, 60), mode(1_920, 1_079, 60)),
            Some(StreamPadding {
                columns: 0,
                rows: 1
            }),
            "an odd desktop the Deck asked for exactly still streams padded"
        );
        assert_eq!(
            exact_within_one_line(mode(1_920, 1_078, 60), mode(1_920, 1_079, 60)),
            None
        );
    }

    #[test]
    fn the_listed_size_wins_over_one_line_short() {
        let inventory = PhysicalOutputInventory::new(vec![fixed_mode_output(
            luid(1),
            0,
            vec![mode(2_560, 1_439, 60), mode(2_560, 1_440, 59)],
        )])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![monitor(
            "1",
            (0, 0),
            (2_560, 1_440),
            true,
            Rotation::Degrees0,
        )])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("exact plan");
        assert_eq!(
            (plan.monitors[0].height, plan.monitors[0].refresh_hz),
            (1_440, 59)
        );
        assert_eq!(plan.monitors[0].stream_padding(), StreamPadding::NONE);
    }

    /// A monitor right below one a row short would sit a row away from it:
    /// not the Deck's layout, so not exact.
    #[test]
    fn one_row_short_above_another_monitor_is_not_exact() {
        let inventory = PhysicalOutputInventory::new(vec![
            fixed_mode_output(luid(1), 0, vec![mode(2_560, 1_439, 60)]),
            fixed_mode_output(luid(1), 1, vec![mode(2_560, 1_440, 60)]),
        ])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("top", (0, 0), (2_560, 1_440), true, Rotation::Degrees0),
            monitor(
                "below",
                (0, 1_440),
                (2_560, 1_440),
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        let error = plan_topology(&requested, generation(), &inventory).expect_err("a gap");
        assert!(
            matches!(
                error,
                WindowsTopologyError::LineShortBesideAnother {
                    offered_height: 1_439,
                    ..
                }
            ),
            "{error}"
        );

        let beside = RequestedMonitorTopology::new(vec![
            monitor("top", (0, 0), (2_560, 1_440), true, Rotation::Degrees0),
            monitor(
                "right",
                (2_560, 0),
                (2_560, 1_440),
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        let plan = plan_topology(&beside, generation(), &inventory)
            .expect("a monitor beside loses no touching edge");
        assert_eq!(plan.monitors[0].height, 1_439);
    }

    /// The exact plan refuses a row-short panel above another monitor; the
    /// shown layout that follows must not take the row-short mode either,
    /// or the published streams (its padded 2560x1440 and the monitor
    /// placed at its 1439th row) overlap by a row.
    #[test]
    fn the_shown_layout_after_a_refused_short_panel_publishes_no_overlap() {
        let inventory = PhysicalOutputInventory::new(vec![
            fixed_mode_output(
                luid(1),
                0,
                vec![mode(2_560, 1_440, 30), mode(2_560, 1_439, 59)],
            ),
            fixed_mode_output(luid(1), 1, vec![mode(1_920, 1_080, 60)]),
        ])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("top", (0, 0), (2_560, 1_440), true, Rotation::Degrees0),
            monitor(
                "below",
                (0, 1_440),
                (1_920, 1_080),
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        assert!(matches!(
            plan_topology(&requested, generation(), &inventory),
            Err(WindowsTopologyError::LineShortBesideAnother { .. })
        ));

        let plan = plan_shown_topology(&requested, generation(), &inventory).expect("shown");
        let streams = plan
            .monitors
            .iter()
            .map(|monitor| {
                let (width, height) = monitor.stream_size();
                (
                    i64::from(monitor.x),
                    i64::from(monitor.y),
                    i64::from(width),
                    i64::from(height),
                )
            })
            .collect::<Vec<_>>();
        for (index, a) in streams.iter().enumerate() {
            for b in &streams[index + 1..] {
                let overlap =
                    a.0 < b.0 + b.2 && b.0 < a.0 + a.2 && a.1 < b.1 + b.3 && b.1 < a.1 + a.3;
                assert!(!overlap, "{a:?} overlaps {b:?}");
            }
        }
        assert_eq!(
            (plan.monitors[0].width, plan.monitors[0].height),
            (2_560, 1_440),
            "the even mode, not the row-short one"
        );
        assert_eq!(plan.monitors[0].stream_padding(), StreamPadding::NONE);
    }

    #[test]
    fn a_refusal_names_the_rates_the_output_offers_at_that_size() {
        let inventory = PhysicalOutputInventory::new(vec![fixed_mode_output(
            luid(1),
            0,
            vec![mode(2_560, 1_440, 30), mode(2_560, 1_440, 58)],
        )])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![monitor(
            "1",
            (0, 0),
            (2_560, 1_440),
            true,
            Rotation::Degrees0,
        )])
        .expect("requested topology");

        let error = plan_topology(&requested, generation(), &inventory)
            .expect_err("two hertz lower is another mode");
        assert_eq!(
            error.to_string(),
            "monitor \"1\" requests 2560x1440@60hz, which matches no supported mode on its \
             assigned output (it offers 2560x1440 at 30hz, 58hz)"
        );

        let elsewhere = PhysicalOutputInventory::new(vec![fixed_mode_output(
            luid(1),
            0,
            vec![mode(1_920, 1_080, 60)],
        )])
        .expect("inventory");
        let error = plan_topology(&requested, generation(), &elsewhere).expect_err("no such size");
        assert!(
            error.to_string().ends_with("(it offers no 2560x1440 mode)"),
            "{error}"
        );
    }

    #[test]
    fn rejects_duplicate_outputs_in_inventory() {
        let error = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(1), 0, 1_920, 1_080),
        ])
        .expect_err("rejected");
        assert!(matches!(
            error,
            WindowsTopologyError::DuplicateOutputInInventory { .. }
        ));
    }

    #[test]
    fn rejects_an_empty_inventory() {
        let error = PhysicalOutputInventory::new(Vec::new()).expect_err("rejected");
        assert_eq!(error, WindowsTopologyError::EmptyInventory);
    }

    #[test]
    fn resolves_a_stable_binding_to_its_current_non_contiguous_global_index() {
        // Global indices are deliberately non-contiguous/out of inventory
        // order, as a real DXGI re-enumeration could produce.
        let mut first = output(luid(1), 0, 1_920, 1_080);
        first.global_index = 3;
        first.adapter_output_index = 1;
        first.device_name = r"\\.\DISPLAY4".to_owned();
        let mut second = output(luid(1), 1, 1_920, 1_080);
        second.global_index = 0;
        second.adapter_output_index = 0;
        second.device_name = r"\\.\DISPLAY1".to_owned();
        let inventory = PhysicalOutputInventory::new(vec![first, second]).expect("inventory");

        let selector = inventory.resolve(luid(1), 1).expect("resolves");
        assert_eq!(selector.adapter_luid, luid(1));
        assert_eq!(selector.target_id, 1);
        assert_eq!(selector.global_index, 0);
        assert_eq!(selector.adapter_output_index, 0);
        assert_eq!(selector.device_name, r"\\.\DISPLAY1");
    }

    #[test]
    fn resolves_correctly_across_identically_named_adapters_by_luid_not_name() {
        // Two physically distinct adapters that happen to share the exact
        // same DXGI description string (e.g. two identical GPU models).
        // Resolution must key strictly on `(adapter_luid, target_id)` and
        // must never fall back to `adapter_name`.
        let mut first = output(luid(1), 0, 1_920, 1_080);
        first.adapter_name = "NVIDIA GeForce RTX 4090".to_owned();
        first.global_index = 0;
        let mut second = output(luid(2), 0, 1_920, 1_080);
        second.adapter_name = "NVIDIA GeForce RTX 4090".to_owned();
        second.global_index = 1;
        let inventory = PhysicalOutputInventory::new(vec![first, second]).expect("inventory");

        let resolved_first = inventory.resolve(luid(1), 0).expect("resolves first");
        assert_eq!(resolved_first.global_index, 0);
        let resolved_second = inventory.resolve(luid(2), 0).expect("resolves second");
        assert_eq!(resolved_second.global_index, 1);
    }

    #[test]
    fn fails_closed_when_a_stable_binding_is_missing_from_a_fresh_inventory() {
        let inventory = PhysicalOutputInventory::new(vec![output(luid(1), 0, 1_920, 1_080)])
            .expect("inventory");
        // Target 1 was never present (e.g. unplugged before re-enumeration).
        let error = inventory.resolve(luid(1), 1).expect_err("missing");
        assert_eq!(
            error,
            CaptureSelectorError::MissingBinding {
                adapter_luid: luid(1),
                target_id: 1,
            }
        );
    }

    #[test]
    fn fails_closed_on_an_ambiguous_binding_rather_than_falling_back_to_adapter_name() {
        // A validated `PhysicalOutputInventory` can never contain a
        // duplicate `(adapter_luid, target_id)` pair, so this calls the raw
        // resolver directly against a hand-built slice to prove the
        // defense-in-depth guard exists and is never bypassed by matching on
        // `adapter_name` alone.
        let mut duplicate = output(luid(1), 0, 1_920, 1_080);
        duplicate.device_name = r"\\.\DISPLAY9".to_owned();
        let outputs = vec![output(luid(1), 0, 1_920, 1_080), duplicate];
        let error = resolve_capture_selector(&outputs, luid(1), 0).expect_err("ambiguous binding");
        assert_eq!(
            error,
            CaptureSelectorError::AmbiguousBinding {
                adapter_luid: luid(1),
                target_id: 0,
                matches: 2,
            }
        );
    }
    /// The exact attached-output inventory probed inside the interactive
    /// session of the `pier-windows-software.example.internal` Windows host: a QEMU guest whose only
    /// display device is std-VGA driven by the inbox Microsoft Basic Display
    /// Adapter. One output, no NVIDIA driver, and a fixed 64 Hz mode list.
    fn co_maintenance_output() -> AvailableOutput {
        let modes = [
            (640, 480),
            (800, 600),
            (1_024, 768),
            (1_152, 864),
            (1_280, 720),
            (1_280, 768),
            (1_280, 800),
            (1_280, 960),
            (1_280, 1_024),
            (1_360, 768),
            (1_366, 768),
            (1_600, 900),
            (1_600, 1_200),
            (1_680, 1_050),
            (1_920, 1_080),
            (1_920, 1_200),
            (2_560, 1_440),
            (2_560, 1_600),
            (3_840, 2_160),
        ]
        .into_iter()
        .map(|(width, height)| OutputMode {
            width,
            height,
            refresh_hz: 64,
        })
        .collect::<Vec<_>>();
        AvailableOutput {
            adapter_luid: AdapterLuid {
                low_part: 0x0000_66d5,
                high_part: 0,
            },
            target_id: 0,
            monitor_path: None,
            adapter_output_index: 0,
            adapter_name: "Microsoft Basic Render Driver".to_owned(),
            global_index: 0,
            device_name: r"\\.\DISPLAY1".to_owned(),
            mode_capability: OutputModeCapability::FixedModes(modes),
            ccd_output_kind: crate::windows_multi_monitor::WindowsCcdOutputKind::PhysicalPanel,
            supported_rotations: vec![Rotation::Degrees0],
            current_x: 0,
            current_y: 0,
            current_width: 1_920,
            current_height: 1_200,
            current_refresh_hz: 64,
            primary: true,
        }
    }

    fn monitor_at_refresh(
        id: &str,
        position: (i32, i32),
        size_px: (u32, u32),
        refresh_hz: u32,
        primary: bool,
    ) -> RequestedMonitor {
        let (x, y) = position;
        let (width_px, height_px) = size_px;
        let monitor = Monitor {
            identity: MonitorIdentity {
                id: id.to_owned(),
                name: format!("Display {id}"),
                vendor: 0,
                model: 0,
                serial: 0,
            },
            x,
            y,
            width_px,
            height_px,
            scale: 1.0,
            refresh_hz,
            rotation: Rotation::Degrees0,
            primary,
            width_mm: 0.0,
            height_mm: 0.0,
            color: None,
        };
        RequestedMonitor::new(monitor, width_px, height_px).expect("requested monitor")
    }

    #[test]
    fn only_custom_timing_capable_outputs_require_a_synthesized_timing() {
        assert!(
            !OutputModeCapability::FixedModes(vec![OutputMode {
                width: 1_920,
                height: 1_200,
                refresh_hz: 64,
            }])
            .requires_custom_timing()
        );
        assert!(
            OutputModeCapability::CustomTimingCapable {
                min_width: 320,
                max_width: 7_680,
                min_height: 240,
                max_height: 4_320,
                min_refresh_hz: 30,
                max_refresh_hz: 240,
            }
            .requires_custom_timing()
        );
    }

    /// Regression for `regress-comaintenance-multimon`: a software/OpenH264 host
    /// with no NVIDIA driver plans its own single attached output at one of
    /// its enumerated modes, and the plan says so — nothing on the apply path
    /// may reach for NVAPI to set a mode this output already advertises.
    #[test]
    fn software_host_plans_its_single_fixed_mode_output_without_custom_timing() {
        let inventory =
            PhysicalOutputInventory::new(vec![co_maintenance_output()]).expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![monitor_at_refresh(
            "deck-1",
            (0, 0),
            (1_920, 1_200),
            64,
            true,
        )])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plans");
        assert_eq!(plan.monitors.len(), 1);
        assert!(!plan.requires_custom_timing);
        let monitor = &plan.monitors[0];
        assert_eq!(monitor.adapter_name, "Microsoft Basic Render Driver");
        assert_eq!(monitor.mode_width, 1_920);
        assert_eq!(monitor.mode_height, 1_200);
        assert_eq!(monitor.refresh_hz, 64);
        assert!(monitor.primary);
    }

    /// The same host must still refuse a two-monitor layout: it physically
    /// has one output, and no gate above may paper over that.
    #[test]
    fn software_host_refuses_a_second_monitor_it_has_no_output_for() {
        let inventory =
            PhysicalOutputInventory::new(vec![co_maintenance_output()]).expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor_at_refresh("deck-1", (0, 0), (1_920, 1_200), 64, true),
            monitor_at_refresh("deck-2", (1_920, 0), (1_920, 1_200), 64, false),
        ])
        .expect("requested topology");
        let error = plan_topology(&requested, generation(), &inventory).expect_err("rejected");
        assert_eq!(
            error,
            WindowsTopologyError::InsufficientOutputs {
                requested: 2,
                available: 1,
            }
        );
    }

    /// A mixed host keeps today's behavior: one custom-timing-capable output
    /// anywhere in the plan still routes the whole apply through the
    /// synthesized-timing path.
    #[test]
    fn any_custom_timing_capable_output_marks_the_whole_plan() {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            fixed_mode_output(
                luid(2),
                1,
                vec![OutputMode {
                    width: 1_920,
                    height: 1_080,
                    refresh_hz: 60,
                }],
            ),
        ])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("a", (0, 0), (1_920, 1_080), true, Rotation::Degrees0),
            monitor("b", (1_920, 0), (1_920, 1_080), false, Rotation::Degrees0),
        ])
        .expect("requested topology");
        let plan = plan_topology(&requested, generation(), &inventory).expect("plans");
        assert!(plan.requires_custom_timing);
        // Each monitor says which path it needs: a professional NVIDIA output
        // beside a fixed-mode one (a GeForce) does not drag the latter onto
        // NVAPI.
        let custom = plan
            .monitors
            .iter()
            .map(|monitor| (monitor.client_display_id.as_str(), monitor.custom_timing))
            .collect::<Vec<_>>();
        assert_eq!(custom, vec![("a", true), ("b", false)]);
    }

    /// The no-mutation current-topology planner reports the same requirement
    /// from the same capability, so a caller that captures today's rectangles
    /// on a software host never reaches for NVAPI either.
    #[test]
    fn current_topology_planner_reports_the_same_custom_timing_requirement() {
        let inventory =
            PhysicalOutputInventory::new(vec![co_maintenance_output()]).expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![monitor_at_refresh(
            "deck-1",
            (0, 0),
            (1_920, 1_200),
            64,
            true,
        )])
        .expect("requested topology");
        let plan = plan_current_topology(&requested, generation(), &inventory).expect("plans");
        assert!(!plan.requires_custom_timing);
        assert_eq!(plan.monitors[0].refresh_hz, 64);
    }

    fn dummy_plug(target_id: u32) -> AvailableOutput {
        fixed_mode_output(
            luid(1),
            target_id,
            vec![OutputMode {
                width: 1_920,
                height: 1_080,
                refresh_hz: 60,
            }],
        )
    }

    /// Three Deck monitors on a host with two fixed-mode outputs: the exact
    /// planner refuses, the shown planner gives the Deck's primary and its
    /// next monitor one output each, at the outputs' own modes, and leaves
    /// the third out.
    #[test]
    fn shown_topology_serves_as_many_monitors_as_the_host_has_outputs() {
        let inventory =
            PhysicalOutputInventory::new(vec![dummy_plug(0), dummy_plug(1)]).expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor(
                "left",
                (-2_560, 0),
                (2_560, 1_440),
                false,
                Rotation::Degrees0,
            ),
            monitor("main", (0, 0), (3_024, 1_964), true, Rotation::Degrees0),
            monitor(
                "right",
                (3_024, 0),
                (2_560, 1_440),
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        assert_eq!(
            plan_topology(&requested, generation(), &inventory),
            Err(WindowsTopologyError::InsufficientOutputs {
                requested: 3,
                available: 2,
            })
        );
        let plan = plan_shown_topology(&requested, generation(), &inventory).expect("plans");
        let shown = plan
            .monitors
            .iter()
            .map(|monitor| {
                (
                    monitor.client_display_id.as_str(),
                    monitor.session_monitor_id.get(),
                    monitor.target_id,
                    monitor.width,
                    monitor.height,
                    monitor.primary,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            shown,
            vec![
                ("left", 1, 1, 1_920, 1_080, false),
                ("main", 2, 0, 1_920, 1_080, true),
            ]
        );
    }

    /// An output that can show no Deck monitor (it lists only an odd mode)
    /// is passed over, not a reason to refuse the layout: the primary and
    /// the first other monitor are shown on the two outputs that can, and
    /// the third is left out for the Deck to name (#626).
    #[test]
    fn shown_topology_passes_over_an_output_that_can_show_no_monitor() {
        let inventory = PhysicalOutputInventory::new(vec![
            dummy_plug(0),
            fixed_mode_output(luid(1), 1, vec![mode(2_560, 1_439, 60)]),
            dummy_plug(2),
        ])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("main", (0, 0), (1_920, 1_080), true, Rotation::Degrees0),
            monitor(
                "right",
                (1_920, 0),
                (1_920, 1_080),
                false,
                Rotation::Degrees0,
            ),
            monitor("far", (3_840, 0), (1_920, 1_080), false, Rotation::Degrees0),
        ])
        .expect("requested topology");
        let plan = plan_shown_topology(&requested, generation(), &inventory).expect("plans");
        let shown = plan
            .monitors
            .iter()
            .map(|monitor| {
                (
                    monitor.client_display_id.as_str(),
                    monitor.session_monitor_id.get(),
                    monitor.target_id,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(shown, vec![("main", 1, 0), ("right", 2, 2)]);
    }

    /// The primary is never left out: a host none of whose outputs can show
    /// it refuses with the reason its first output gives.
    #[test]
    fn shown_topology_without_an_output_for_the_primary_is_refused() {
        let inventory = PhysicalOutputInventory::new(vec![fixed_mode_output(
            luid(1),
            0,
            vec![mode(2_560, 1_439, 60)],
        )])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("main", (0, 0), (2_560, 1_440), true, Rotation::Degrees0),
            monitor(
                "right",
                (2_560, 0),
                (1_920, 1_080),
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        assert!(matches!(
            plan_shown_topology(&requested, generation(), &inventory),
            Err(WindowsTopologyError::NoMatchingMode { client_display_id, .. })
                if client_display_id == "main"
        ));
    }

    /// A mode a fixed-mode output does not list is not a reason to refuse:
    /// the output is shown at the mode it has.
    #[test]
    fn shown_topology_keeps_a_fixed_mode_output_at_its_own_mode() {
        let inventory =
            PhysicalOutputInventory::new(vec![dummy_plug(0), dummy_plug(1)]).expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("main", (0, 0), (3_024, 1_964), true, Rotation::Degrees0),
            monitor(
                "side",
                (3_024, 0),
                (2_560, 1_440),
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        assert!(matches!(
            plan_topology(&requested, generation(), &inventory),
            Err(WindowsTopologyError::NoMatchingMode { .. })
        ));
        let plan = plan_shown_topology(&requested, generation(), &inventory).expect("plans");
        assert_eq!(plan.monitors.len(), 2);
        assert!(
            plan.monitors
                .iter()
                .all(|monitor| (monitor.mode_width, monitor.mode_height) == (1_920, 1_080))
        );
        assert_eq!((plan.desktop_width, plan.desktop_height), (3_840, 1_080));
    }

    /// Every shown monitor shares an edge (of positive length) with the
    /// primary or with one that does, and no two overlap.
    fn assert_connected_without_overlap(plan: &WindowsTopologyPlan) {
        let rects = plan
            .monitors
            .iter()
            .map(|monitor| {
                (
                    i64::from(monitor.x),
                    i64::from(monitor.y),
                    i64::from(monitor.x) + i64::from(monitor.width),
                    i64::from(monitor.y) + i64::from(monitor.height),
                )
            })
            .collect::<Vec<_>>();
        let overlap = |a0: i64, a1: i64, b0: i64, b1: i64| a0.max(b0) < a1.min(b1);
        for (i, a) in rects.iter().enumerate() {
            for b in &rects[i + 1..] {
                assert!(
                    !(overlap(a.0, a.2, b.0, b.2) && overlap(a.1, a.3, b.1, b.3)),
                    "{a:?} overlaps {b:?}"
                );
            }
        }
        let touches = |a: &(i64, i64, i64, i64), b: &(i64, i64, i64, i64)| {
            ((a.2 == b.0 || b.2 == a.0) && overlap(a.1, a.3, b.1, b.3))
                || ((a.3 == b.1 || b.3 == a.1) && overlap(a.0, a.2, b.0, b.2))
        };
        let primary = plan
            .monitors
            .iter()
            .position(|monitor| monitor.primary)
            .expect("a primary");
        let mut reached = vec![false; rects.len()];
        reached[primary] = true;
        let mut grew = true;
        while grew {
            grew = false;
            for i in 0..rects.len() {
                if !reached[i]
                    && (0..rects.len()).any(|j| reached[j] && touches(&rects[i], &rects[j]))
                {
                    reached[i] = true;
                    grew = true;
                }
            }
        }
        assert!(
            reached.iter().all(|r| *r),
            "a shown monitor is an island: {rects:?}"
        );
    }

    fn any_mode_output(target_id: u32) -> AvailableOutput {
        fixed_mode_output(
            luid(1),
            target_id,
            [
                (1_920, 1_080),
                (1_080, 1_920),
                (1_920, 1_200),
                (3_840, 1_080),
            ]
            .into_iter()
            .map(|(width, height)| OutputMode {
                width,
                height,
                refresh_hz: 60,
            })
            .collect(),
        )
    }

    fn shown_rects(monitors: Vec<RequestedMonitor>) -> WindowsTopologyPlan {
        let inventory = PhysicalOutputInventory::new(
            (0..u32::try_from(monitors.len()).expect("monitor count"))
                .map(any_mode_output)
                .collect(),
        )
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(monitors).expect("requested topology");
        let plan = plan_shown_topology(&requested, generation(), &inventory).expect("plans");
        assert_connected_without_overlap(&plan);
        plan
    }

    fn rect_of(plan: &WindowsTopologyPlan, id: &str) -> (i32, i32, u32, u32) {
        let monitor = plan
            .monitors
            .iter()
            .find(|monitor| monitor.client_display_id == id)
            .expect("shown");
        (monitor.x, monitor.y, monitor.width, monitor.height)
    }

    /// A tall monitor on the left must not push a monitor below the
    /// primary down past its own bottom.
    #[test]
    fn a_tall_left_monitor_does_not_push_one_below_into_a_gap() {
        let plan = shown_rects(vec![
            monitor("main", (0, 0), (1_920, 1_080), true, Rotation::Degrees0),
            monitor(
                "tall",
                (-1_080, -420),
                (1_080, 1_920),
                false,
                Rotation::Degrees0,
            ),
            monitor(
                "below",
                (0, 1_080),
                (1_920, 1_080),
                false,
                Rotation::Degrees0,
            ),
        ]);
        assert_eq!(rect_of(&plan, "tall"), (-1_080, 0, 1_080, 1_920));
        assert_eq!(rect_of(&plan, "below"), (0, 1_080, 1_920, 1_080));
    }

    /// A 1920x1200 monitor beside a 1920x1080 primary, then one below.
    #[test]
    fn a_taller_side_monitor_does_not_push_one_below_into_a_gap() {
        let plan = shown_rects(vec![
            monitor("main", (0, 0), (1_920, 1_080), true, Rotation::Degrees0),
            monitor(
                "left",
                (-1_920, 0),
                (1_920, 1_200),
                false,
                Rotation::Degrees0,
            ),
            monitor(
                "below",
                (0, 1_080),
                (1_920, 1_080),
                false,
                Rotation::Degrees0,
            ),
        ]);
        assert_eq!(rect_of(&plan, "below"), (0, 1_080, 1_920, 1_080));
    }

    /// Four monitors: a wide one above must not push the one on the right
    /// away, nor a tall one on the left the one below.
    #[test]
    fn four_shown_monitors_stay_connected_around_the_primary() {
        let plan = shown_rects(vec![
            monitor("main", (0, 0), (1_920, 1_080), true, Rotation::Degrees0),
            monitor(
                "above",
                (-960, -1_080),
                (3_840, 1_080),
                false,
                Rotation::Degrees0,
            ),
            monitor(
                "right",
                (1_920, 0),
                (1_920, 1_080),
                false,
                Rotation::Degrees0,
            ),
            monitor(
                "tall",
                (-1_080, -420),
                (1_080, 1_920),
                false,
                Rotation::Degrees0,
            ),
        ]);
        assert_eq!(rect_of(&plan, "above"), (0, -1_080, 3_840, 1_080));
        assert_eq!(rect_of(&plan, "right"), (1_920, 0, 1_920, 1_080));
        assert_eq!(rect_of(&plan, "tall"), (-1_080, 0, 1_080, 1_920));
    }

    /// The field host's plugs run an odd 2560x1439 desktop and list 1080p
    /// and a few smaller modes. A 5K main display and a 3:2 laptop panel are
    /// shown at the even modes that fit them best, the laptop on the left as
    /// on the Deck; the odd desktop is never planned.
    /// The shown order before it moved into `mode_fit`, kept to prove the
    /// move changed no choice.
    fn fitted_before_mode_fit(modes: &[OutputMode], wanted: OutputMode) -> Option<OutputMode> {
        let wanted_area = u64::from(wanted.width) * u64::from(wanted.height);
        modes
            .iter()
            .copied()
            .filter(|mode| mode.width > 0 && mode.height > 0)
            .filter(|mode| mode.width % 2 == 0 && mode.height % 2 == 0)
            .min_by_key(|mode| {
                let across = u64::from(mode.width) * u64::from(wanted.height);
                let down = u64::from(wanted.width) * u64::from(mode.height);
                let shape_cost = across.abs_diff(down) * 100 / down.max(1);
                let area = u64::from(mode.width) * u64::from(mode.height);
                let (bigger, size_cost) = if area <= wanted_area {
                    (0, wanted_area - area)
                } else {
                    (1, area - wanted_area)
                };
                (
                    shape_cost,
                    bigger,
                    size_cost,
                    mode.refresh_hz.abs_diff(wanted.refresh_hz),
                    u32::MAX - mode.refresh_hz,
                )
            })
    }

    #[test]
    fn the_shown_fit_chooses_as_it_did_before_it_moved_into_mode_fit() {
        let sizes = [
            (640, 480),
            (1_024, 768),
            (1_280, 720),
            (1_280, 800),
            (1_366, 768),
            (1_600, 900),
            (1_680, 1_050),
            (1_920, 1_080),
            (1_920, 1_200),
            (2_560, 1_439),
            (2_560, 1_440),
            (2_560, 1_600),
            (3_840, 2_160),
            (1_080, 1_920),
            (0, 1_080),
        ];
        let refreshes = [30, 59, 60, 75, 120, 144];
        let mut checked = 0;
        for (index, &(width, height)) in sizes.iter().enumerate() {
            for listed in 1..=sizes.len() {
                let modes: Vec<OutputMode> = sizes
                    .iter()
                    .cycle()
                    .skip(index)
                    .take(listed)
                    .enumerate()
                    .map(|(step, &(width, height))| OutputMode {
                        width,
                        height,
                        refresh_hz: refreshes[step % refreshes.len()],
                    })
                    .collect();
                for &(asked_width, asked_height) in &sizes[..sizes.len() - 1] {
                    for refresh_hz in [60, 144] {
                        let wanted = OutputMode {
                            width: asked_width,
                            height: asked_height,
                            refresh_hz,
                        };
                        if modes
                            .iter()
                            .any(|mode| (mode.width, mode.height) == (asked_width, asked_height))
                        {
                            continue;
                        }
                        let output = fixed_mode_output(luid(1), 0, modes.clone());
                        let monitor = monitor(
                            "m",
                            (0, 0),
                            (asked_width, asked_height),
                            true,
                            Rotation::Degrees0,
                        );
                        let mut asked = monitor.monitor().clone();
                        asked.refresh_hz = refresh_hz;
                        assert_eq!(
                            fitted_mode(&output, &asked),
                            fitted_before_mode_fit(&modes, wanted),
                            "{asked_width}x{asked_height}@{refresh_hz} from {modes:?} (shift {index}, {width}x{height})"
                        );
                        checked += 1;
                    }
                }
            }
        }
        assert!(checked > 1_000, "{checked}");
    }

    #[test]
    fn shown_topology_fits_each_monitor_to_an_even_mode_the_output_lists() {
        let modes = vec![
            OutputMode {
                width: 2_560,
                height: 1_439,
                refresh_hz: 60,
            },
            OutputMode {
                width: 1_920,
                height: 1_080,
                refresh_hz: 60,
            },
            OutputMode {
                width: 1_680,
                height: 1_050,
                refresh_hz: 60,
            },
            OutputMode {
                width: 1_280,
                height: 720,
                refresh_hz: 60,
            },
        ];
        let inventory = PhysicalOutputInventory::new(vec![
            fixed_mode_output(luid(1), 0, modes.clone()),
            fixed_mode_output(luid(1), 1, modes),
        ])
        .expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("studio", (0, 0), (5_120, 2_880), true, Rotation::Degrees0),
            monitor(
                "laptop",
                (-3_024, 916),
                (3_024, 1_964),
                false,
                Rotation::Degrees0,
            ),
        ])
        .expect("requested topology");
        let plan = plan_shown_topology(&requested, generation(), &inventory).expect("plans");
        let shown = plan
            .monitors
            .iter()
            .map(|monitor| {
                (
                    monitor.client_display_id.as_str(),
                    monitor.x,
                    monitor.y,
                    monitor.width,
                    monitor.height,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            shown,
            vec![
                ("studio", 0, 0, 1_920, 1_080),
                ("laptop", -1_680, 0, 1_680, 1_050),
            ]
        );
        assert_eq!(
            (plan.desktop_x, plan.desktop_width, plan.desktop_height),
            (-1_680, 3_600, 1_080)
        );
    }

    fn image(path_source: (u32, u32), region: (u32, u32), clip: (u32, u32)) -> PathDesktopImage {
        PathDesktopImage::Present(DesktopImage {
            path_source,
            region: ImageRect::whole(region.0, region.1),
            clip: ImageRect::whole(clip.0, clip.1),
        })
    }

    // #620: Windows kept a virtual display at its 1920x1080 timing and
    // scaled a 1280x720 desktop into it (surface 1920x1080, clip 1280x720).
    // Keeping that image under a 1920x1080 source was refused with 87; the
    // image is made one to one under the same timing.
    #[test]
    fn a_scaled_desktop_image_is_made_one_to_one_under_its_fitting_timing() {
        let full_hd = (1_920, 1_080);
        assert_eq!(
            retarget_path(
                Some(full_hd),
                image(full_hd, full_hd, (1_280, 720)),
                full_hd,
                full_hd
            ),
            PathRetarget::OneToOneImage
        );
        // Scaled the other way, into a region of the surface.
        assert_eq!(
            retarget_path(
                Some(full_hd),
                image(full_hd, (1_440, 1_080), full_hd),
                full_hd,
                full_hd
            ),
            PathRetarget::OneToOneImage
        );
    }

    #[test]
    fn a_path_keeps_only_a_timing_and_image_that_show_the_source_one_to_one() {
        let full_hd = (1_920, 1_080);
        assert_eq!(
            retarget_path(
                Some(full_hd),
                image(full_hd, full_hd, full_hd),
                full_hd,
                full_hd
            ),
            PathRetarget::Keep
        );
        assert_eq!(
            retarget_path(Some(full_hd), PathDesktopImage::Absent, full_hd, full_hd),
            PathRetarget::Keep
        );
        // A dummy plug running a 2560x1440 desktop scaled onto its 1080p
        // timing: the image's surface is not the planned source.
        let qhd = (2_560, 1_440);
        assert_eq!(
            retarget_path(Some(full_hd), image(qhd, qhd, qhd), full_hd, full_hd),
            PathRetarget::LeaveToWindows
        );
        // A timing of another size, or none, is never kept.
        assert_eq!(
            retarget_path(
                Some((1_280, 720)),
                image(full_hd, full_hd, full_hd),
                full_hd,
                full_hd
            ),
            PathRetarget::LeaveToWindows
        );
        assert_eq!(
            retarget_path(None, PathDesktopImage::Absent, full_hd, full_hd),
            PathRetarget::LeaveToWindows
        );
        assert_eq!(
            retarget_path(
                Some(full_hd),
                PathDesktopImage::Unreadable,
                full_hd,
                full_hd
            ),
            PathRetarget::LeaveToWindows
        );
    }
}
