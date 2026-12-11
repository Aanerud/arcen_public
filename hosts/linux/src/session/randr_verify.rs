// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Pure `xrandr --query` output parser and applied-topology verifier for the
//! `multi_monitor_v1` Linux vertical slice.
//!
//! After the generated multi-head Xorg config
//! (`session::xorg_multihead::render_multi_head_xorg_config`) is written and
//! the dedicated Xorg server reports ready
//! (`session::launcher::DedicatedXorg::wait_ready`), the privileged launcher
//! runs `xrandr --query` against that display and this module verifies the
//! *exact* RandR state it reports — every planned output's geometry,
//! rotation, and primary flag, plus the overall `Screen 0: current WxH`
//! bounds — matches the [`LinuxTopologyPlan`] this session committed to
//! before any capenc child or client-facing `server_hello` is ever produced.
//! A generated Xorg config that Xorg silently reinterpreted differently (a
//! rejected MetaMode, a driver falling back to a default layout, a
//! disconnected head) must never be served to a client as if it were the
//! planned topology; this module is the one place that closes that gap.
//!
//! The plan names its heads as the NVIDIA Xorg configuration does
//! (`DFP-N`); `RandR` names the same display devices by connector (`DP-N`,
//! `HDMI-N`, `DVI-D-N` on a vGPU). An applied output is a planned head only
//! when the driver itself says so: the caller passes the driver's own map
//! ([`NvidiaRandrNames`], read over NV-CONTROL from the same X server), and
//! a name the driver did not give matches nothing.
//!
//! This module performs no process I/O itself: the caller runs `xrandr
//! --query`, reads the driver's names, and passes this module both.
//!
//! # `xrandr --query` output shape this parser understands
//!
//! ```text
//! Screen 0: minimum 320 x 200, current 3200 x 1080, maximum 8192 x 8192
//! DFP-0 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 521mm x 293mm
//!    1920x1080     60.00*+
//! DFP-1 connected 1280x720+1920+0 right (normal left inverted right x axis y axis) 400mm x 300mm
//!    1280x720      60.00*+
//! DFP-2 disconnected (normal left inverted right x axis y axis)
//! ```
//!
//! An output line's rotation word (`normal`/`left`/`inverted`/`right`) is
//! xrandr's *currently applied* transform, printed only when it is not
//! `normal`; the parenthesized `(normal left inverted right ...)` clause that
//! always follows is the output's list of *supported* rotations, not the
//! applied one, and this parser does not read it. Mode lines (indented,
//! starting with a resolution) are skipped: this parser only reads the one
//! `Screen` line and each un-indented output header line.

use crate::display::topology::LinuxTopologyPlan;
use arcen_media::Rotation;
use arcen_outputs::applied_topology::{
    compare_applied_topology, BoundsRule, DesktopPixels, Expect, Extent, Fact, ObservedRow,
    ObservedTopology, Placement, PlannedRow, PlannedTopology, PlannedTopologyError, RosterOrder,
    TopologyDifference,
};
use arcen_outputs::NvidiaRandrNames;
use thiserror::Error;

/// One parsed RandR output header line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRandrOutput {
    pub name: String,
    pub connected: bool,
    pub primary: bool,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub rotation: Rotation,
}

/// Complete parsed `xrandr --query` state this module reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRandrState {
    pub screen_width: u32,
    pub screen_height: u32,
    /// Connected outputs that show a picture.
    pub outputs: Vec<ParsedRandrOutput>,
    /// Connected outputs that show none (no geometry on their line): the
    /// desk's heads a login session starts with off (#520).
    pub off: Vec<String>,
}

/// Typed rejection parsing or verifying `xrandr --query` text.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RandrVerifyError {
    #[error("xrandr --query output is empty")]
    EmptyOutput,
    #[error("xrandr --query output did not start with a recognized \"Screen 0:\" line")]
    MissingScreenLine,
    #[error("xrandr --query \"Screen\" line could not be parsed: {0:?}")]
    UnparsableScreenLine(String),
    #[error("xrandr --query output line could not be parsed as a connected output: {0:?}")]
    UnparsableOutputLine(String),
    #[error(
        "applied screen bounds {actual_width}x{actual_height} do not match the planned virtual framebuffer {expected_width}x{expected_height}"
    )]
    ScreenBoundsMismatch {
        expected_width: u32,
        expected_height: u32,
        actual_width: u32,
        actual_height: u32,
    },
    #[error(
        "planned head {0:?} is not a display device the NVIDIA driver named on this X server, so no RandR output can be matched to it"
    )]
    HeadNotNamedByDriver(String),
    #[error("planned head {0:?} is not reported as a connected RandR output at all")]
    HeadNotConnected(String),
    #[error(
        "RandR reports connected output {0:?}, which is not any head this session's topology plan assigned — an unplanned/extra connected head must never be silently tolerated alongside the applied roster"
    )]
    UnexpectedConnectedHead(String),
    #[error(
        "RandR's connected-output order does not match the plan's dense head order: applied position {position} is {actual_head:?}, but the plan expects {expected_head:?} there. Every monitor's own NvFBC \"dense capture index\" (see `media::multi_capenc::dense_output_index`) assumes RandR enumerates connected outputs in exactly this plan order, so this mismatch is verified explicitly rather than assumed — left unchecked, it would silently route a monitor's capture to the wrong physical head"
    )]
    OutputOrderMismatch {
        position: usize,
        expected_head: String,
        actual_head: String,
    },
    #[error(
        "planned head {head:?} geometry {expected_x}+{expected_y} {expected_width}x{expected_height} does not match applied {actual_x}+{actual_y} {actual_width}x{actual_height}"
    )]
    GeometryMismatch {
        head: String,
        expected_x: i32,
        expected_y: i32,
        expected_width: u32,
        expected_height: u32,
        actual_x: i32,
        actual_y: i32,
        actual_width: u32,
        actual_height: u32,
    },
    #[error(
        "planned head {head:?} rotation {expected:?} does not match applied rotation {actual:?}"
    )]
    RotationMismatch {
        head: String,
        expected: Rotation,
        actual: Rotation,
    },
    #[error("planned head {head:?} primary={expected} does not match applied primary={actual}")]
    PrimaryMismatch {
        head: String,
        expected: bool,
        actual: bool,
    },
    #[error("RandR reports connected output {0:?} more than once")]
    DuplicateConnectedHead(String),
}

/// Maps an xrandr current-rotation word to [`Rotation`]. Exactly the inverse
/// of `session::xorg_multihead::rotation_token`'s NVIDIA MetaModes mapping:
/// `"right"` is 90 degrees clockwise, `"left"` is 270 degrees clockwise (90
/// degrees counter-clockwise), `"inverted"` is 180 degrees, and the absent
/// word (xrandr's implicit default) is `"normal"`/[`Rotation::Degrees0`].
fn parse_rotation_word(word: &str) -> Option<Rotation> {
    match word {
        "normal" => Some(Rotation::Degrees0),
        "right" => Some(Rotation::Degrees90),
        "inverted" => Some(Rotation::Degrees180),
        "left" => Some(Rotation::Degrees270),
        _ => None,
    }
}

/// Parses one `WxH+X+Y` geometry token (e.g. `"1920x1080+0+0"`).
fn parse_geometry_token(token: &str) -> Option<(i32, i32, u32, u32)> {
    let (size, rest) = token.split_once('+')?;
    let (x, y) = rest.split_once('+')?;
    let (width, height) = size.split_once('x')?;
    Some((
        x.parse().ok()?,
        y.parse().ok()?,
        width.parse().ok()?,
        height.parse().ok()?,
    ))
}

/// Parses the leading `Screen 0: minimum ... , current W x H, maximum ...`
/// line, returning `(width, height)` from its `current` clause.
fn parse_screen_line(line: &str) -> Result<(u32, u32), RandrVerifyError> {
    let current = line
        .split(',')
        .find_map(|clause| clause.trim().strip_prefix("current "))
        .ok_or_else(|| RandrVerifyError::UnparsableScreenLine(line.to_owned()))?;
    let mut tokens = current.split_whitespace();
    let width = tokens.next().and_then(|value| value.parse::<u32>().ok());
    let separator = tokens.next();
    let height = tokens.next().and_then(|value| value.parse::<u32>().ok());
    match (width, separator, height) {
        (Some(width), Some("x"), Some(height)) => Ok((width, height)),
        _ => Err(RandrVerifyError::UnparsableScreenLine(line.to_owned())),
    }
}

/// One parsed output header line.
enum OutputLine {
    Shown(ParsedRandrOutput),
    /// Connected, showing nothing (`DP-7 connected (normal left ...)`).
    Off(String),
    Disconnected,
}

/// Parses one un-indented output header line (e.g.
/// `"DFP-0 connected primary 1920x1080+0+0 (normal ...) 521mm x 293mm"`):
/// a `disconnected` output is never planned against, so this parser has
/// nothing useful to check on it; a connected one without a geometry shows
/// nothing.
fn parse_output_line(line: &str) -> Result<OutputLine, RandrVerifyError> {
    let mut tokens = line.split_whitespace();
    let Some(name) = tokens.next() else {
        return Err(RandrVerifyError::UnparsableOutputLine(line.to_owned()));
    };
    let Some(state) = tokens.next() else {
        return Err(RandrVerifyError::UnparsableOutputLine(line.to_owned()));
    };
    if state == "disconnected" {
        return Ok(OutputLine::Disconnected);
    }
    if state != "connected" {
        return Err(RandrVerifyError::UnparsableOutputLine(line.to_owned()));
    }
    let mut next = tokens
        .next()
        .ok_or_else(|| RandrVerifyError::UnparsableOutputLine(line.to_owned()))?;
    let primary = next == "primary";
    if primary {
        next = tokens
            .next()
            .ok_or_else(|| RandrVerifyError::UnparsableOutputLine(line.to_owned()))?;
    }
    if next.starts_with('(') {
        return Ok(OutputLine::Off(name.to_owned()));
    }
    let (x, y, width, height) = parse_geometry_token(next)
        .ok_or_else(|| RandrVerifyError::UnparsableOutputLine(line.to_owned()))?;
    // The current-rotation word, when present, is the very next token and is
    // never itself the start of the parenthesized supported-rotations
    // clause; its absence means xrandr's implicit "normal".
    let rotation = match tokens.next() {
        Some(word) if !word.starts_with('(') => parse_rotation_word(word)
            .ok_or_else(|| RandrVerifyError::UnparsableOutputLine(line.to_owned()))?,
        _ => Rotation::Degrees0,
    };
    Ok(OutputLine::Shown(ParsedRandrOutput {
        name: name.to_owned(),
        connected: true,
        primary,
        x,
        y,
        width,
        height,
        rotation,
    }))
}

/// Parses complete `xrandr --query` stdout text into [`ParsedRandrState`].
///
/// # Errors
///
/// Returns an error when the output is empty, the leading `Screen` line is
/// missing/unparsable, or a connected output's header line cannot be parsed.
/// Disconnected outputs and indented mode lines are silently skipped.
pub fn parse_xrandr_query(text: &str) -> Result<ParsedRandrState, RandrVerifyError> {
    let mut lines = text.lines();
    let screen_line = lines.next().ok_or(RandrVerifyError::EmptyOutput)?;
    if !screen_line.trim_start().starts_with("Screen") {
        return Err(RandrVerifyError::MissingScreenLine);
    }
    let (screen_width, screen_height) = parse_screen_line(screen_line)?;
    let mut outputs = Vec::new();
    let mut off = Vec::new();
    for line in lines {
        // Mode lines are always indented; output header lines never are.
        if line.is_empty() || line.starts_with(char::is_whitespace) {
            continue;
        }
        match parse_output_line(line)? {
            OutputLine::Shown(output) => outputs.push(output),
            OutputLine::Off(name) => off.push(name),
            OutputLine::Disconnected => {}
        }
    }
    Ok(ParsedRandrState {
        screen_width,
        screen_height,
        outputs,
        off,
    })
}

/// Verifies that `xrandr_query_output` (this display's captured `xrandr
/// --query` stdout) exactly matches every geometry/rotation/primary flag
/// [`LinuxTopologyPlan::monitors`] planned, plus the overall bounding
/// `Screen` size. `driver_names` is the NVIDIA driver's map from each
/// planned head (`DFP-N`) to its `RandR` output name on this X server; an
/// output matches a head only through it.
///
/// Every planned head must first be named by the driver
/// ([`RandrVerifyError::HeadNotNamedByDriver`]). Verification is then exact
/// in three independent ways, checked in this order:
/// 1. **Roster**: the set of RandR-connected outputs must equal the set of
///    planned heads exactly — no head connected that the plan did not
///    assign ([`RandrVerifyError::UnexpectedConnectedHead`]), and no
///    planned head left unconnected
///    ([`RandrVerifyError::HeadNotConnected`]).
/// 2. **Dense order**: once the roster is known to match, RandR's own
///    connected-output enumeration order must match `plan.monitors`'
///    order position-for-position
///    ([`RandrVerifyError::OutputOrderMismatch`]) — every monitor's NvFBC
///    capture ordinal (`media::multi_capenc::dense_output_index`) is that
///    monitor's *position in the plan*, on the documented assumption that
///    NvFBC (like RandR) enumerates connected outputs in this same
///    plan-declared order; a same-set-but-reordered applied state would
///    otherwise "verify" while silently routing capture to the wrong
///    physical head, so this is checked explicitly rather than assumed.
/// 3. **Per-head applied state**: each planned monitor's geometry,
///    rotation, and primary flag.
///
/// A connected output that shows nothing must be one of `off_heads` (the
/// desk's heads a login session Arcen creates starts with off, #520):
/// NvFBC enumerates only outputs that show a picture, so it moves no
/// monitor's capture ordinal (measured on a physical RTX A6000, driver 580),
/// and any other is refused as an extra head.
///
/// # Errors
///
/// Returns [`RandrVerifyError`] the moment any planned monitor's assigned
/// head is not named by the driver or is missing/disconnected, any extra
/// head is connected beyond the plan and the desk's, RandR's connected-output order does
/// not match the plan's order,
/// any planned head's applied geometry, rotation, or primary flag differs
/// from the plan, or the overall applied screen bounds differ from
/// [`LinuxTopologyPlan::virtual_width`]/[`LinuxTopologyPlan::virtual_height`].
/// No partial match is accepted: every planned monitor must verify exactly.
pub fn verify_applied_topology(
    xrandr_query_output: &str,
    plan: &LinuxTopologyPlan,
    driver_names: &NvidiaRandrNames,
    off_heads: &[String],
) -> Result<(), RandrVerifyError> {
    let state = parse_xrandr_query(xrandr_query_output)?;
    if let Some(extra) = state.off.iter().find(|output| {
        !off_heads
            .iter()
            .any(|head| driver_names.is_head(head, output))
    }) {
        return Err(RandrVerifyError::UnexpectedConnectedHead(extra.clone()));
    }
    if let Some(monitor) = plan
        .monitors
        .iter()
        .find(|monitor| driver_names.randr_output(&monitor.head).is_none())
    {
        return Err(RandrVerifyError::HeadNotNamedByDriver(monitor.head.clone()));
    }
    // The comparison is the shared one (`arcen_outputs::applied_topology`):
    // each RandR output is keyed by the planned head the driver says it is,
    // or by its own name when it is none, and the plan claims the exact
    // screen and RandR's order as the NvFBC capture ordinals.
    let planned = PlannedTopology::<RandrKey, DesktopPixels>::new(
        plan.monitors
            .iter()
            .map(|monitor| PlannedRow {
                key: RandrKey::Head(monitor.head.clone()),
                placement: Expect::Equal(Placement {
                    x: monitor.x,
                    y: monitor.y,
                    width: monitor.width,
                    height: monitor.height,
                }),
                rotation: Expect::Equal(monitor.rotation),
                primary: Expect::Equal(monitor.primary),
            })
            .collect(),
        RosterOrder::CaptureOrdinals,
        BoundsRule::Equal(Extent {
            width: plan.virtual_width,
            height: plan.virtual_height,
        }),
    )
    .map_err(|error| match error {
        PlannedTopologyError::DuplicateKey(key) => {
            RandrVerifyError::DuplicateConnectedHead(key.name(driver_names).to_owned())
        }
        PlannedTopologyError::Empty => RandrVerifyError::EmptyOutput,
    })?;
    let observed = ObservedTopology::<RandrKey, DesktopPixels>::new(
        state
            .outputs
            .iter()
            .map(|applied| ObservedRow {
                key: plan
                    .monitors
                    .iter()
                    .find(|monitor| driver_names.is_head(&monitor.head, &applied.name))
                    .map_or_else(
                        || RandrKey::Unplanned(applied.name.clone()),
                        |monitor| RandrKey::Head(monitor.head.clone()),
                    ),
                placement: Fact::Known(Placement {
                    x: applied.x,
                    y: applied.y,
                    width: applied.width,
                    height: applied.height,
                }),
                rotation: Fact::Known(applied.rotation),
                primary: Fact::Known(applied.primary),
            })
            .collect(),
        Fact::Known(Extent {
            width: state.screen_width,
            height: state.screen_height,
        }),
    );
    let Err(diff) = compare_applied_topology(&planned, &observed) else {
        return Ok(());
    };
    Err(match diff.first() {
        TopologyDifference::Duplicate(key) => {
            RandrVerifyError::DuplicateConnectedHead(key.name(driver_names).to_owned())
        }
        TopologyDifference::Unexpected(key) => {
            RandrVerifyError::UnexpectedConnectedHead(key.name(driver_names).to_owned())
        }
        TopologyDifference::Bounds { observed, .. } => RandrVerifyError::ScreenBoundsMismatch {
            expected_width: plan.virtual_width,
            expected_height: plan.virtual_height,
            actual_width: observed.width,
            actual_height: observed.height,
        },
        TopologyDifference::Missing(key) | TopologyDifference::Unproven { key: Some(key), .. } => {
            RandrVerifyError::HeadNotConnected(key.head().to_owned())
        }
        TopologyDifference::Unproven { key: None, .. } => RandrVerifyError::MissingScreenLine,
        TopologyDifference::CaptureOrder { at, wanted, .. } => {
            RandrVerifyError::OutputOrderMismatch {
                position: *at,
                expected_head: wanted.head().to_owned(),
                actual_head: state.outputs[*at].name.clone(),
            }
        }
        TopologyDifference::Placement {
            key,
            expected,
            observed,
        } => RandrVerifyError::GeometryMismatch {
            head: key.head().to_owned(),
            expected_x: expected.x,
            expected_y: expected.y,
            expected_width: expected.width,
            expected_height: expected.height,
            actual_x: observed.x,
            actual_y: observed.y,
            actual_width: observed.width,
            actual_height: observed.height,
        },
        TopologyDifference::Rotation {
            key,
            expected,
            observed,
        } => RandrVerifyError::RotationMismatch {
            head: key.head().to_owned(),
            expected: *expected,
            actual: *observed,
        },
        TopologyDifference::Primary {
            key,
            expected,
            observed,
        } => RandrVerifyError::PrimaryMismatch {
            head: key.head().to_owned(),
            expected: *expected,
            actual: *observed,
        },
    })
}

/// How a `RandR` output is matched to the plan: the planned head the NVIDIA
/// driver says it is, or, for an output the driver names as no planned
/// head, its own `RandR` name. The two never compare equal, so an output
/// whose `RandR` name happens to spell a head's type name (`DFP-0` while
/// the driver maps `DFP-0` to `DP-0`) is never taken for that head.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RandrKey {
    Head(String),
    Unplanned(String),
}

impl RandrKey {
    /// The planned head, or the unplanned output's name.
    fn head(&self) -> &str {
        match self {
            Self::Head(head) => head,
            Self::Unplanned(name) => name,
        }
    }

    /// The `RandR` name: the driver's for a planned head.
    fn name<'a>(&'a self, names: &'a NvidiaRandrNames) -> &'a str {
        match self {
            Self::Head(head) => names.randr_output(head).unwrap_or(head),
            Self::Unplanned(name) => name,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::topology::{plan_topology, HeadInventory, VALID_HEAD_TOKENS};
    use arcen_media::{
        Monitor, MonitorIdentity, RequestedMonitor, RequestedMonitorTopology, TopologyGeneration,
    };

    // NOTE: built with `concat!` rather than backslash-newline string
    // continuation, because Rust's `\`-newline continuation also strips the
    // *next* line's leading whitespace — which would silently delete the
    // indentation these fixtures rely on to distinguish an output header
    // line from an indented mode line.
    const ONE_HEAD: &str = concat!(
        "Screen 0: minimum 320 x 200, current 1920 x 1080, maximum 8192 x 8192\n",
        "DFP-0 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 521mm x 293mm\n",
        "   1920x1080     60.00*+\n",
    );

    const TWO_HEAD: &str = concat!(
        "Screen 0: minimum 320 x 200, current 3200 x 1080, maximum 8192 x 8192\n",
        "DFP-0 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 521mm x 293mm\n",
        "   1920x1080     60.00*+\n",
        "DFP-1 connected 1280x720+1920+0 (normal left inverted right x axis y axis) 400mm x 300mm\n",
        "   1280x720      60.00*+\n",
        "DFP-2 disconnected (normal left inverted right x axis y axis)\n",
    );

    const TWO_HEAD_RANDR_DVI_ALIASES: &str = concat!(
        "Screen 0: minimum 8 x 8, current 3200 x 1080, maximum 30720 x 17280\n",
        "DVI-D-0 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 521mm x 293mm\n",
        "   2560x1600     59.86*+\n",
        "DVI-D-1 connected 1280x720+1920+0 (normal left inverted right x axis y axis) 400mm x 300mm\n",
        "   2560x1600     59.86*+\n",
    );

    const ROTATED_HEAD: &str = concat!(
        "Screen 0: minimum 320 x 200, current 1080 x 1920, maximum 8192 x 8192\n",
        "DFP-0 connected primary 1080x1920+0+0 right (normal left inverted right x axis y axis) 293mm x 521mm\n",
        "   1920x1080     60.00*+\n",
    );

    const ONE_HEAD_PLUS_UNPLANNED_EXTRA: &str = concat!(
        "Screen 0: minimum 320 x 200, current 1920 x 1080, maximum 8192 x 8192\n",
        "DFP-0 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 521mm x 293mm\n",
        "   1920x1080     60.00*+\n",
        "DFP-1 connected 1280x720+1920+0 (normal left inverted right x axis y axis) 400mm x 300mm\n",
        "   1280x720      60.00*+\n",
    );

    // Same two connected outputs and overall bounds as `TWO_HEAD`, but with
    // the output header (and its mode line) for `DFP-1` listed *before*
    // `DFP-0` — exactly the same set, individually-correct geometry for
    // each head, just RandR's own reported enumeration order reversed
    // relative to the plan's `[DFP-0 primary, DFP-1 second]` order.
    const TWO_HEAD_REORDERED: &str = concat!(
        "Screen 0: minimum 320 x 200, current 3200 x 1080, maximum 8192 x 8192\n",
        "DFP-1 connected 1280x720+1920+0 (normal left inverted right x axis y axis) 400mm x 300mm\n",
        "   1280x720      60.00*+\n",
        "DFP-0 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 521mm x 293mm\n",
        "   1920x1080     60.00*+\n",
    );

    fn requested_monitor(
        id: &str,
        x: i32,
        y: i32,
        width_px: u32,
        height_px: u32,
        primary: bool,
        rotation: Rotation,
    ) -> RequestedMonitor {
        let monitor = Monitor {
            identity: MonitorIdentity {
                id: id.to_owned(),
                name: format!("Display {id}"),
                ..MonitorIdentity::default()
            },
            x,
            y,
            width_px,
            height_px,
            scale: 1.0,
            refresh_hz: 60,
            rotation,
            primary,
            width_mm: 0.0,
            height_mm: 0.0,
            color: None,
        };
        RequestedMonitor::new(monitor, width_px, height_px).expect("requested monitor")
    }

    fn plan_for(monitors: Vec<RequestedMonitor>, heads: usize) -> LinuxTopologyPlan {
        let requested = RequestedMonitorTopology::new(monitors).expect("requested topology");
        let generation = TopologyGeneration::new(1).expect("generation");
        let inventory =
            HeadInventory::uniform(VALID_HEAD_TOKENS.iter().take(heads).copied()).expect("heads");
        plan_topology(&requested, generation, &inventory).expect("plan")
    }

    #[test]
    fn parses_the_screen_line_and_one_connected_primary_output() {
        let state = parse_xrandr_query(ONE_HEAD).expect("parsed");
        assert_eq!(state.screen_width, 1920);
        assert_eq!(state.screen_height, 1080);
        assert_eq!(
            state.outputs,
            vec![ParsedRandrOutput {
                name: "DFP-0".to_owned(),
                connected: true,
                primary: true,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                rotation: Rotation::Degrees0,
            }]
        );
    }

    #[test]
    fn parses_two_connected_outputs_and_skips_a_disconnected_one() {
        let state = parse_xrandr_query(TWO_HEAD).expect("parsed");
        assert_eq!(state.screen_width, 3200);
        assert_eq!(state.screen_height, 1080);
        assert_eq!(state.outputs.len(), 2);
        assert_eq!(state.outputs[1].name, "DFP-1");
        assert!(!state.outputs[1].primary);
        assert_eq!(state.outputs[1].x, 1920);
    }

    fn driver_names(pairs: &[(&str, &str)]) -> NvidiaRandrNames {
        NvidiaRandrNames::from_driver(pairs.iter().map(|(type_name, randr_output)| {
            arcen_outputs::NvidiaDisplayDevice {
                type_name: (*type_name).to_owned(),
                randr_output: (*randr_output).to_owned(),
            }
        }))
        .expect("driver names")
    }

    /// The synthetic fixtures above name each output by its type-based name;
    /// this driver map says exactly that.
    fn type_named() -> NvidiaRandrNames {
        NvidiaRandrNames::from_driver((0..8).map(|index| arcen_outputs::NvidiaDisplayDevice {
            type_name: format!("DFP-{index}"),
            randr_output: format!("DFP-{index}"),
        }))
        .expect("driver names")
    }

    /// Recorded on a GRID V100D-16Q vGPU (driver 580.65.06) with
    /// `nvidia-settings --query dpys`: each `DFP-N` is `RandR`'s `DVI-D-N`.
    const GRID_DRIVER_NAMES: [(&str, &str); 4] = [
        ("DFP-0", "DVI-D-0"),
        ("DFP-1", "DVI-D-1"),
        ("DFP-2", "DVI-D-2"),
        ("DFP-3", "DVI-D-3"),
    ];

    /// Recorded from an RTX A6000 workstation's driver (580 series): its
    /// four DisplayPort connectors are `DFP-0/2/4/6` (the odd `DFP`s are
    /// their TMDS devices), and the driver set its modes on `DP-0/2/4/6`.
    const A6000_DRIVER_NAMES: [(&str, &str); 4] = [
        ("DFP-0", "DP-0"),
        ("DFP-2", "DP-2"),
        ("DFP-4", "DP-4"),
        ("DFP-6", "DP-6"),
    ];

    /// The issue #492 field shape: a Deck with a 2560x1440 and a 1920x1080
    /// monitor, served on the A6000's first two discovered heads.
    const A6000_TWO_HEAD: &str = concat!(
        "Screen 0: minimum 8 x 8, current 4480 x 1440, maximum 32767 x 32767\n",
        "DP-0 connected primary 2560x1440+0+0 (normal left inverted right x axis y axis) 597mm x 336mm\n",
        "   2560x1440     59.95*+\n",
        "DP-1 disconnected (normal left inverted right x axis y axis)\n",
        "DP-2 connected 1920x1080+2560+304 (normal left inverted right x axis y axis) 527mm x 296mm\n",
        "   1920x1080     60.00*+\n",
        "DP-3 disconnected (normal left inverted right x axis y axis)\n",
        "DP-4 disconnected (normal left inverted right x axis y axis)\n",
        "DP-5 disconnected (normal left inverted right x axis y axis)\n",
        "DP-6 disconnected (normal left inverted right x axis y axis)\n",
        "DP-7 disconnected (normal left inverted right x axis y axis)\n",
    );

    fn a6000_plan() -> LinuxTopologyPlan {
        let requested = RequestedMonitorTopology::new(vec![
            requested_monitor("primary", 0, 0, 2560, 1440, true, Rotation::Degrees0),
            requested_monitor("second", 2560, 304, 1920, 1080, false, Rotation::Degrees0),
        ])
        .expect("requested topology");
        let inventory =
            HeadInventory::uniform(["DFP-0", "DFP-2", "DFP-4", "DFP-6"]).expect("heads");
        plan_topology(
            &requested,
            TopologyGeneration::new(1).expect("generation"),
            &inventory,
        )
        .expect("plan")
    }

    #[test]
    fn a_physical_boards_displayport_heads_verify_through_the_drivers_names() {
        let plan = a6000_plan();
        assert_eq!(
            plan.monitors
                .iter()
                .map(|monitor| monitor.head.as_str())
                .collect::<Vec<_>>(),
            ["DFP-0", "DFP-2"]
        );
        assert_eq!(
            verify_applied_topology(
                A6000_TWO_HEAD,
                &plan,
                &driver_names(&A6000_DRIVER_NAMES),
                &[]
            ),
            Ok(())
        );
    }

    /// #520: the desk's monitor on `DFP-7` joins a login session's X server
    /// connected and off; only a head the session was told is the desk's
    /// may be.
    #[test]
    fn only_the_desks_heads_may_be_connected_and_off() {
        let plan = a6000_plan();
        let desk_off =
            A6000_TWO_HEAD.replace("DP-7 disconnected (normal", "DP-7 connected (normal");
        let mut names = A6000_DRIVER_NAMES.to_vec();
        names.push(("DFP-7", "DP-7"));
        let names = driver_names(&names);
        assert_eq!(
            verify_applied_topology(&desk_off, &plan, &names, &["DFP-7".to_owned()]),
            Ok(())
        );
        assert_eq!(
            verify_applied_topology(&desk_off, &plan, &names, &[]),
            Err(RandrVerifyError::UnexpectedConnectedHead("DP-7".to_owned()))
        );
        // A desk head the session lit is an extra head like any other.
        let desk_lit = A6000_TWO_HEAD.replace(
            "DP-7 disconnected (normal left inverted right x axis y axis)\n",
            "DP-7 connected 1920x1080+4480+0 (normal left inverted right x axis y axis) 527mm x 296mm\n",
        );
        assert_eq!(
            verify_applied_topology(&desk_lit, &plan, &names, &["DFP-7".to_owned()]),
            Err(RandrVerifyError::UnexpectedConnectedHead("DP-7".to_owned()))
        );
    }

    #[test]
    fn an_extra_connected_head_is_refused_under_the_drivers_names() {
        let plan = a6000_plan();
        let extra = A6000_TWO_HEAD.replace(
            "DP-4 disconnected (normal left inverted right x axis y axis)\n",
            "DP-4 connected 1920x1080+4480+0 (normal left inverted right x axis y axis) 527mm x 296mm\n   1920x1080     60.00*+\n",
        );
        assert_eq!(
            verify_applied_topology(&extra, &plan, &driver_names(&A6000_DRIVER_NAMES), &[]),
            Err(RandrVerifyError::UnexpectedConnectedHead("DP-4".to_owned()))
        );
    }

    #[test]
    fn a_head_is_never_matched_by_its_index_or_an_unknown_name() {
        let plan = a6000_plan();
        // A driver that names DFP-2 HDMI-0: RandR's DP-2 is not that head,
        // however well its index lines up.
        let hdmi = driver_names(&[("DFP-0", "DP-0"), ("DFP-2", "HDMI-0")]);
        assert_eq!(
            verify_applied_topology(A6000_TWO_HEAD, &plan, &hdmi, &[]),
            Err(RandrVerifyError::UnexpectedConnectedHead("DP-2".to_owned()))
        );
        // A planned head the driver did not name at all.
        assert_eq!(
            verify_applied_topology(
                A6000_TWO_HEAD,
                &plan,
                &driver_names(&[("DFP-0", "DP-0")]),
                &[]
            ),
            Err(RandrVerifyError::HeadNotNamedByDriver("DFP-2".to_owned()))
        );
        // RandR names the GRID driver gives are not this driver's.
        assert_eq!(
            verify_applied_topology(
                A6000_TWO_HEAD,
                &plan,
                &driver_names(&[("DFP-0", "DVI-D-0"), ("DFP-2", "DVI-D-2")]),
                &[]
            ),
            Err(RandrVerifyError::UnexpectedConnectedHead("DP-0".to_owned()))
        );
    }

    #[test]
    fn an_hdmi_head_verifies_when_the_driver_names_it() {
        let plan = a6000_plan();
        let hdmi_board = A6000_TWO_HEAD.replace("DP-2 connected", "HDMI-0 connected");
        assert_eq!(
            verify_applied_topology(
                &hdmi_board,
                &plan,
                &driver_names(&[("DFP-0", "DP-0"), ("DFP-1", "DP-1"), ("DFP-2", "HDMI-0")]),
                &[]
            ),
            Ok(())
        );
    }

    #[test]
    fn verifies_randr_dvi_names_on_a_vgpu_against_planned_dfp_heads() {
        let plan = plan_for(
            vec![
                requested_monitor("primary", 0, 0, 1920, 1080, true, Rotation::Degrees0),
                requested_monitor("second", 1920, 0, 1280, 720, false, Rotation::Degrees0),
            ],
            2,
        );
        let grid = driver_names(&GRID_DRIVER_NAMES);
        assert_eq!(
            verify_applied_topology(TWO_HEAD_RANDR_DVI_ALIASES, &plan, &grid, &[]),
            Ok(())
        );
        // The same RandR state under a map that swaps the two heads.
        let swapped = driver_names(&[("DFP-0", "DVI-D-1"), ("DFP-1", "DVI-D-0")]);
        assert!(matches!(
            verify_applied_topology(TWO_HEAD_RANDR_DVI_ALIASES, &plan, &swapped, &[]),
            Err(RandrVerifyError::OutputOrderMismatch { position: 0, .. })
        ));
    }

    #[test]
    fn parses_a_non_normal_current_rotation_word() {
        let state = parse_xrandr_query(ROTATED_HEAD).expect("parsed");
        assert_eq!(state.outputs[0].rotation, Rotation::Degrees90);
        assert_eq!(state.outputs[0].width, 1080);
        assert_eq!(state.outputs[0].height, 1920);
    }

    #[test]
    fn rejects_empty_output() {
        assert_eq!(parse_xrandr_query(""), Err(RandrVerifyError::EmptyOutput));
    }

    #[test]
    fn rejects_output_missing_the_screen_line() {
        assert_eq!(
            parse_xrandr_query("DFP-0 connected primary 1920x1080+0+0\n"),
            Err(RandrVerifyError::MissingScreenLine)
        );
    }

    #[test]
    fn one_head_plan_verifies_against_matching_xrandr_output() {
        let plan = plan_for(
            vec![requested_monitor(
                "primary",
                0,
                0,
                1920,
                1080,
                true,
                Rotation::Degrees0,
            )],
            1,
        );
        assert_eq!(
            verify_applied_topology(ONE_HEAD, &plan, &type_named(), &[]),
            Ok(())
        );
    }

    #[test]
    fn two_head_plan_verifies_against_matching_xrandr_output() {
        let plan = plan_for(
            vec![
                requested_monitor("primary", 0, 0, 1920, 1080, true, Rotation::Degrees0),
                requested_monitor("second", 1920, 0, 1280, 720, false, Rotation::Degrees0),
            ],
            2,
        );
        assert_eq!(
            verify_applied_topology(TWO_HEAD, &plan, &type_named(), &[]),
            Ok(())
        );
    }

    /// An output the driver names as no planned head is never taken for
    /// one, even when its RandR name spells a head's type name: here the
    /// driver maps `DFP-0` to `DP-0`, and RandR reports an output named
    /// `DFP-0` and no `DP-0`.
    #[test]
    fn an_output_named_like_a_head_the_driver_maps_elsewhere_is_unexpected() {
        let plan = plan_for(
            vec![requested_monitor(
                "primary",
                0,
                0,
                1920,
                1080,
                true,
                Rotation::Degrees0,
            )],
            1,
        );
        let names = driver_names(&[("DFP-0", "DP-0")]);
        assert_eq!(
            verify_applied_topology(ONE_HEAD, &plan, &names, &[]),
            Err(RandrVerifyError::UnexpectedConnectedHead(
                "DFP-0".to_owned()
            ))
        );
    }

    /// RandR reporting a planned head twice was accepted: the roster
    /// loops compared sets and the order check zipped only the planned
    /// prefix (#629). The shared comparison counts every observation.
    #[test]
    fn a_head_reported_twice_is_never_verified() {
        let plan = plan_for(
            vec![
                requested_monitor("primary", 0, 0, 1920, 1080, true, Rotation::Degrees0),
                requested_monitor("second", 1920, 0, 1280, 720, false, Rotation::Degrees0),
            ],
            2,
        );
        let twice = concat!(
            "Screen 0: minimum 320 x 200, current 3200 x 1080, maximum 8192 x 8192\n",
            "DFP-0 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 521mm x 293mm\n",
            "DFP-1 connected 1280x720+1920+0 (normal left inverted right x axis y axis) 400mm x 300mm\n",
            "DFP-0 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 521mm x 293mm\n",
        );
        assert_eq!(
            verify_applied_topology(twice, &plan, &type_named(), &[]),
            Err(RandrVerifyError::DuplicateConnectedHead("DFP-0".to_owned()))
        );
    }

    /// A head moved 200 pixels down, still to the right of the primary
    /// and inside the same screen: the Deck's served-layout check would
    /// call this exact (it compares sides), the operating system's
    /// placement is compared exactly.
    #[test]
    fn a_head_moved_on_the_same_side_is_a_geometry_mismatch() {
        let plan = plan_for(
            vec![
                requested_monitor("primary", 0, 0, 1920, 1080, true, Rotation::Degrees0),
                requested_monitor("second", 1920, 0, 1280, 720, false, Rotation::Degrees0),
            ],
            2,
        );
        let moved = concat!(
            "Screen 0: minimum 320 x 200, current 3200 x 1080, maximum 8192 x 8192\n",
            "DFP-0 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 521mm x 293mm\n",
            "DFP-1 connected 1280x720+1920+200 (normal left inverted right x axis y axis) 400mm x 300mm\n",
        );
        assert!(matches!(
            verify_applied_topology(moved, &plan, &type_named(), &[]),
            Err(RandrVerifyError::GeometryMismatch {
                actual_x: 1920,
                actual_y: 200,
                ..
            })
        ));
    }

    #[test]
    fn rotated_head_plan_verifies_against_the_rotated_footprint() {
        let plan = plan_for(
            vec![requested_monitor(
                "primary",
                0,
                0,
                1920,
                1080,
                true,
                Rotation::Degrees90,
            )],
            1,
        );
        assert_eq!(
            verify_applied_topology(ROTATED_HEAD, &plan, &type_named(), &[]),
            Ok(())
        );
    }

    #[test]
    fn rejects_a_mismatched_overall_screen_bounds() {
        let plan = plan_for(
            vec![requested_monitor(
                "primary",
                0,
                0,
                1920,
                1080,
                true,
                Rotation::Degrees0,
            )],
            1,
        );
        let wrong_bounds = ONE_HEAD.replace("current 1920 x 1080", "current 1920 x 1200");
        assert_eq!(
            verify_applied_topology(&wrong_bounds, &plan, &type_named(), &[]),
            Err(RandrVerifyError::ScreenBoundsMismatch {
                expected_width: 1920,
                expected_height: 1080,
                actual_width: 1920,
                actual_height: 1200,
            })
        );
    }

    #[test]
    fn rejects_a_planned_head_that_is_disconnected() {
        let plan = plan_for(
            vec![requested_monitor(
                "primary",
                0,
                0,
                1920,
                1080,
                true,
                Rotation::Degrees0,
            )],
            1,
        );
        let disconnected =
            "Screen 0: minimum 320 x 200, current 1920 x 1080, maximum 8192 x 8192\n\
DFP-0 disconnected (normal left inverted right x axis y axis)\n";
        assert_eq!(
            verify_applied_topology(disconnected, &plan, &type_named(), &[]),
            Err(RandrVerifyError::HeadNotConnected("DFP-0".to_owned()))
        );
    }

    #[test]
    fn rejects_an_extra_connected_head_not_in_the_plan() {
        // The plan committed to exactly one monitor (`DFP-0`), but RandR
        // now also reports `DFP-1` connected — an extra head the plan never
        // assigned must be rejected, not silently tolerated alongside the
        // planned roster.
        let plan = plan_for(
            vec![requested_monitor(
                "primary",
                0,
                0,
                1920,
                1080,
                true,
                Rotation::Degrees0,
            )],
            1,
        );
        assert_eq!(
            verify_applied_topology(ONE_HEAD_PLUS_UNPLANNED_EXTRA, &plan, &type_named(), &[]),
            Err(RandrVerifyError::UnexpectedConnectedHead(
                "DFP-1".to_owned()
            ))
        );
    }

    #[test]
    fn rejects_a_dense_order_mismatch_even_when_every_head_individually_matches() {
        // Same connected-output set, same overall bounds, and each head's
        // own geometry/rotation/primary flag individually matches its
        // plan-assigned counterpart exactly — the only thing wrong is that
        // RandR enumerated `DFP-1` before `DFP-0`, the reverse of the
        // plan's `[DFP-0 primary, DFP-1 second]` order. A name-keyed lookup
        // alone would let this "verify" successfully and then silently
        // route every monitor's capenc capture to the wrong dense NvFBC
        // ordinal; this must be caught explicitly instead.
        let plan = plan_for(
            vec![
                requested_monitor("primary", 0, 0, 1920, 1080, true, Rotation::Degrees0),
                requested_monitor("second", 1920, 0, 1280, 720, false, Rotation::Degrees0),
            ],
            2,
        );
        assert_eq!(
            verify_applied_topology(TWO_HEAD_REORDERED, &plan, &type_named(), &[]),
            Err(RandrVerifyError::OutputOrderMismatch {
                position: 0,
                expected_head: "DFP-0".to_owned(),
                actual_head: "DFP-1".to_owned(),
            })
        );
    }

    #[test]
    fn rejects_a_mismatched_position() {
        let plan = plan_for(
            vec![
                requested_monitor("primary", 0, 0, 1920, 1080, true, Rotation::Degrees0),
                requested_monitor("second", 1920, 0, 1280, 720, false, Rotation::Degrees0),
            ],
            2,
        );
        // DFP-1 applied at +1921+0 instead of the planned +1920+0.
        let shifted = TWO_HEAD.replace("1280x720+1920+0", "1280x720+1921+0");
        assert!(matches!(
            verify_applied_topology(&shifted, &plan, &type_named(), &[]),
            Err(RandrVerifyError::GeometryMismatch { head, .. }) if head == "DFP-1"
        ));
    }

    #[test]
    fn rejects_a_mismatched_rotation() {
        let plan = plan_for(
            vec![requested_monitor(
                "primary",
                0,
                0,
                1920,
                1080,
                true,
                Rotation::Degrees0,
            )],
            1,
        );
        let inverted = ONE_HEAD.replace(
            "primary 1920x1080+0+0 (normal",
            "primary 1920x1080+0+0 inverted (normal",
        );
        assert_eq!(
            verify_applied_topology(&inverted, &plan, &type_named(), &[]),
            Err(RandrVerifyError::RotationMismatch {
                head: "DFP-0".to_owned(),
                expected: Rotation::Degrees0,
                actual: Rotation::Degrees180,
            })
        );
    }

    #[test]
    fn rejects_a_mismatched_primary_flag() {
        let plan = plan_for(
            vec![
                requested_monitor("primary", 0, 0, 1920, 1080, true, Rotation::Degrees0),
                requested_monitor("second", 1920, 0, 1280, 720, false, Rotation::Degrees0),
            ],
            2,
        );
        // Applied state disagrees about which head is primary.
        let swapped = TWO_HEAD
            .replace("DFP-0 connected primary", "DFP-0 connected")
            .replace("DFP-1 connected", "DFP-1 connected primary");
        assert!(matches!(
            verify_applied_topology(&swapped, &plan, &type_named(), &[]),
            Err(RandrVerifyError::PrimaryMismatch { head, .. }) if head == "DFP-0"
        ));
    }

    #[test]
    fn rejects_an_unparsable_output_line() {
        let broken = "Screen 0: minimum 320 x 200, current 1920 x 1080, maximum 8192 x 8192\nnot an output line at all\n";
        assert!(matches!(
            parse_xrandr_query(broken),
            Err(RandrVerifyError::UnparsableOutputLine(_))
        ));
    }
}
