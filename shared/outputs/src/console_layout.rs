// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Deck's layout on a joined console's own outputs (ADR 0025 §6).
//!
//! While a Deck that matches its layout is attached, the console takes the
//! Deck's monitors: one output per Deck monitor, in the Deck's order, each
//! at the Deck monitor's size, place, rotation and refresh, the Deck's
//! primary as primary. The console's own outputs are what the X server
//! reports (forced virtual heads on a headless host, the desk's monitors
//! on a workstation); this module only decides, from those facts, which
//! output shows which monitor and how, and renders the decision as one
//! NVIDIA `MetaMode` so it is applied atomically. The platform adapter reads
//! the outputs, applies the `MetaMode` and restores the console's own
//! layout afterwards.
//!
//! A monitor takes an output mode of exactly its native size when the
//! output lists one (the refresh nearest the Deck's). Otherwise the output
//! keeps a mode it lists — its preferred mode, the panel's own timing — and
//! shows the Deck's size through a scaling viewport (`ViewPortIn`), so a
//! desk monitor is never driven with a timing it did not offer. Outputs
//! the layout does not use are switched off.
//!
//! Another product's desktop (ADR 0025 §8) is never scaled
//! ([`plan_native_console_layout`], [`HeadScaling::NativeOnly`]): every
//! head drives a mode of its Deck monitor's own size with an identity
//! transform. A size an output does not list is added as a reduced-blanking
//! mode ([`missing_native_modes`], [`cvt_reduced_blanking`]); one that still
//! cannot be driven leaves the desktop as it is.

use std::fmt::Write as _;

use arcen_media::Rotation;

/// Where the installer's forced virtual outputs live (a headless console).
pub const VIRTUAL_OUTPUTS_CONF_PATH: &str = "/etc/X11/xorg.conf.d/10-arcen-console-outputs.conf";

/// The first line of Arcen's file; nothing else is ever replaced or removed.
pub const VIRTUAL_OUTPUTS_MARKER: &str =
    "# Arcen console virtual outputs (install-arcen-pier --console-outputs).";

/// Most virtual outputs the installer forces: the Deck's monitor limit.
pub const MAX_VIRTUAL_OUTPUTS: usize = arcen_media::MAX_MULTI_MONITOR_COUNT;

/// Whether `head` is an NVIDIA display device token the file may name
/// (`DFP-N`, `DP-N`, `HDMI-N`, `DVI-D-N`, `CRT-N`).
#[must_use]
pub fn is_forced_head_token(head: &str) -> bool {
    let Some((kind, index)) = head.rsplit_once('-') else {
        return false;
    };
    matches!(kind, "DFP" | "DP" | "HDMI" | "DVI-D" | "DVI-I" | "CRT")
        && !index.is_empty()
        && index.len() <= 2
        && index.bytes().all(|byte| byte.is_ascii_digit())
}

/// The heads to force for `count` outputs: `DFP-0` … (NVIDIA's names on a
/// virtual GPU and on most data-centre GPUs).
#[must_use]
pub fn default_forced_heads(count: usize) -> Vec<String> {
    (0..count.min(MAX_VIRTUAL_OUTPUTS))
        .map(|index| format!("DFP-{index}"))
        .collect()
}

/// The `xorg.conf.d` file that makes the console's X server (the login
/// screen's and every user session's) see `heads` as connected monitors,
/// with only the first one lit at start. An `OutputClass` matched on the
/// NVIDIA kernel driver merges into whatever `xorg.conf` the host has; the
/// Deck's layout lights the others while it is attached. `None` for an
/// empty or invalid list.
#[must_use]
pub fn virtual_outputs_conf(heads: &[String]) -> Option<String> {
    if heads.is_empty()
        || heads.len() > MAX_VIRTUAL_OUTPUTS
        || !heads.iter().all(|head| is_forced_head_token(head))
    {
        return None;
    }
    Some(format!(
        "{VIRTUAL_OUTPUTS_MARKER}\n\
         # Forces the console's NVIDIA outputs below as connected so a Deck that matches its\n\
         # layout gets one output per monitor. Remove with --no-console-outputs or --uninstall.\n\
         Section \"OutputClass\"\n\
         \x20   Identifier \"arcen-console-outputs\"\n\
         \x20   MatchDriver \"nvidia-drm\"\n\
         \x20   Option \"ConnectedMonitor\" \"{}\"\n\
         \x20   Option \"MetaModes\" \"{}: nvidia-auto-select +0+0\"\n\
         EndSection\n",
        heads.join(","),
        heads[0]
    ))
}

/// The `--console-outputs` value an installer recommends on a host whose
/// NVIDIA GPU drives no monitor (`nvidia_monitor_connected` `Some(false)`;
/// `None` when the host cannot tell), so a Deck that matches its layout has
/// outputs to use: the GPU's real heads as the Pier's start-time probe found
/// them (`discovered`, e.g. `DFP-0,DFP-2,DFP-4,DFP-6` on a board whose
/// outputs are those heads), else a count. `None`: nothing to recommend.
#[must_use]
pub fn headless_console_outputs_advice(
    nvidia_monitor_connected: Option<bool>,
    discovered: &[String],
) -> Option<String> {
    if nvidia_monitor_connected != Some(false) {
        return None;
    }
    let heads: Vec<&String> = discovered
        .iter()
        .filter(|head| is_forced_head_token(head))
        .take(MAX_VIRTUAL_OUTPUTS)
        .collect();
    Some(if heads.len() >= 2 {
        heads
            .iter()
            .map(|head| head.as_str())
            .collect::<Vec<_>>()
            .join(",")
    } else {
        MAX_VIRTUAL_OUTPUTS.to_string()
    })
}

/// Whether `text` is a file [`virtual_outputs_conf`] wrote.
#[must_use]
pub fn is_virtual_outputs_conf(text: &str) -> bool {
    text.lines().next() == Some(VIRTUAL_OUTPUTS_MARKER)
}

/// The heads a file [`virtual_outputs_conf`] wrote forces (its
/// `ConnectedMonitor` list), so an installer can write the same file again.
/// `None` when `text` is not Arcen's file or its list is not valid heads.
#[must_use]
pub fn forced_heads(text: &str) -> Option<Vec<String>> {
    if !is_virtual_outputs_conf(text) {
        return None;
    }
    let list = text.lines().find_map(|line| {
        line.trim()
            .strip_prefix("Option \"ConnectedMonitor\" \"")?
            .strip_suffix('"')
    })?;
    let heads: Vec<String> = list.split(',').map(str::to_owned).collect();
    (heads.len() <= MAX_VIRTUAL_OUTPUTS && heads.iter().all(|head| is_forced_head_token(head)))
        .then_some(heads)
}

/// The GPU's own heads, as the start-time NVIDIA discovery found them (or
/// the administrator configured them): `None` unless every one is an NVIDIA
/// `DFP-N` token and none is named twice. A board's usable heads need not
/// be consecutive (`DFP-0`, `DFP-2`, `DFP-4`, `DFP-6` on a physical board,
/// whose odd heads are TMDS outputs).
#[must_use]
pub fn gpu_heads(heads: &[String]) -> Option<&[String]> {
    let distinct = heads
        .iter()
        .enumerate()
        .all(|(index, head)| !heads[..index].contains(head));
    (distinct
        && heads
            .iter()
            .all(|head| crate::is_nvidia_dfp_head_token(head)))
    .then_some(heads)
}

/// The head names a joined console's inventory of `monitors` outputs
/// carries: the GPU's own heads in order when discovery found that many,
/// so a plan built on it never names a head the board lacks; else `DFP-0`
/// … ([`default_forced_heads`]), labels only (a joined console's outputs are
/// laid out in `RandR` order, never by these names).
#[must_use]
pub fn console_inventory_heads(monitors: usize, discovered: &[String]) -> Vec<String> {
    let monitors = monitors.min(MAX_VIRTUAL_OUTPUTS);
    match gpu_heads(discovered) {
        Some(heads) if heads.len() >= monitors => heads[..monitors].to_vec(),
        _ => default_forced_heads(monitors),
    }
}

/// The heads the X server of a login session Arcen starts (ADR 0025 §10)
/// is created with, for the Deck whose sign-in starts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginSessionHeads {
    /// The template's one head, at the Deck display's size with its EDID.
    One(OneHeadReason),
    /// One head per Deck monitor, in the plan's order: the first of the
    /// GPU's discovered heads, in discovery order.
    PerMonitor(Vec<String>),
}

/// Why a login session's X server keeps one head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OneHeadReason {
    /// The Deck asked for one monitor (or the host offered one head).
    OneMonitor,
    /// More monitors than any X server here is created with.
    TooManyMonitors,
    /// Discovery found fewer heads than the Deck has monitors (none, when
    /// the Pier started beside an X server and probed nothing this boot).
    TooFewHeads,
    /// A discovered head is not an NVIDIA `DFP-N` token, or is named twice.
    InvalidHeads,
}

impl OneHeadReason {
    /// Stable log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::OneMonitor => "one_monitor",
            Self::TooManyMonitors => "too_many_monitors",
            Self::TooFewHeads => "too_few_heads",
            Self::InvalidHeads => "invalid_heads",
        }
    }
}

/// Which heads a new login session's X server takes for a Deck of
/// `monitors` monitors on a GPU whose start-time discovery found
/// `discovered` (in order). Several monitors get the first that many
/// discovered heads, never the names a plan carries (a plan built while
/// another X server answered numbers its heads `DFP-0` …), so the console
/// has an output for every monitor when its layout is laid; one monitor
/// keeps the single head sized to the Deck display. The installer's forced
/// outputs ([`VIRTUAL_OUTPUTS_CONF_PATH`]) change nothing here: the
/// session's own `ConnectedMonitor` names its heads.
#[must_use]
pub fn login_session_heads(monitors: usize, discovered: &[String]) -> LoginSessionHeads {
    if monitors < 2 {
        return LoginSessionHeads::One(OneHeadReason::OneMonitor);
    }
    if monitors > MAX_VIRTUAL_OUTPUTS {
        return LoginSessionHeads::One(OneHeadReason::TooManyMonitors);
    }
    let Some(heads) = gpu_heads(discovered) else {
        return LoginSessionHeads::One(OneHeadReason::InvalidHeads);
    };
    if heads.len() < monitors {
        return LoginSessionHeads::One(OneHeadReason::TooFewHeads);
    }
    LoginSessionHeads::PerMonitor(heads[..monitors].to_vec())
}

/// One video mode an output lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputMode {
    pub width: u32,
    pub height: u32,
    /// Refresh in millihertz (`0` when unknown).
    pub refresh_mhz: u32,
}

/// One output of the console's X screen, in `RandR` order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleOutput {
    /// `RandR` output name, e.g. `DVI-D-1` or `DP-2`.
    pub name: String,
    /// Whether something is connected (a monitor, or a head the driver
    /// was told is connected).
    pub connected: bool,
    /// Modes it lists.
    pub modes: Vec<OutputMode>,
    /// The `RandR` name of each of `modes`, in the same order; empty when
    /// not read.
    pub mode_names: Vec<String>,
    /// Index into `modes` of the preferred mode, if any.
    pub preferred: Option<usize>,
}

/// One Deck monitor to show, as the topology planner placed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsoleHeadRequest {
    /// Native (pre-rotation) width.
    pub width: u32,
    /// Native (pre-rotation) height.
    pub height: u32,
    /// Placement in the X screen (non-negative, the bounding box's origin
    /// at 0,0).
    pub x: i32,
    pub y: i32,
    pub rotation: Rotation,
    pub refresh_hz: u32,
    pub primary: bool,
}

impl ConsoleHeadRequest {
    /// The monitor's extent in the X screen (axes swapped when rotated a
    /// quarter turn).
    #[must_use]
    pub const fn screen_extent(&self) -> (u32, u32) {
        match self.rotation {
            Rotation::Degrees90 | Rotation::Degrees270 => (self.height, self.width),
            Rotation::Degrees0 | Rotation::Degrees180 => (self.width, self.height),
        }
    }
}

/// How one output shows one Deck monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleHeadPlan {
    pub output: String,
    /// The output mode driven (one the output lists).
    pub mode: OutputMode,
    /// The Deck monitor's native size, scanned into `mode`.
    pub viewport_in: (u32, u32),
    pub x: i32,
    pub y: i32,
    pub rotation: Rotation,
    pub primary: bool,
    /// Whether the mode differs from the viewport (the output scales).
    pub scaled: bool,
    /// For a native layout, the `RandR` name of the mode, which the
    /// `MetaMode` names (a size alone does not find a mode another product
    /// or Arcen added under its own name: the driver turns the head off).
    pub mode_name: Option<String>,
}

impl ConsoleHeadPlan {
    /// This head's extent in the X screen.
    #[must_use]
    pub const fn screen_extent(&self) -> (u32, u32) {
        match self.rotation {
            Rotation::Degrees90 | Rotation::Degrees270 => (self.viewport_in.1, self.viewport_in.0),
            Rotation::Degrees0 | Rotation::Degrees180 => (self.viewport_in.0, self.viewport_in.1),
        }
    }
}

/// Whether a head may show a Deck monitor through a mode of another size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadScaling {
    /// A console Arcen lays out and puts back (ADR 0025 §6): an output that
    /// does not list the monitor's size keeps a mode it offers and scales
    /// (`ViewPortIn`).
    ViewPortIn,
    /// Another product's desktop (ADR 0025 §8): only a mode of the
    /// monitor's own size, and an identity transform on every head. A
    /// scaled head is a `RandR` transform on its CRTC, which that product
    /// keeps when it lays the desktop out again (a later monitor shrank
    /// to a corner) and which the desktop's own mapping misreads.
    NativeOnly,
}

/// The console's layout while the Deck is attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleLayoutPlan {
    /// One head per Deck monitor, in the Deck's (request) order, which is
    /// also the outputs' `RandR` order: capture addresses heads by that
    /// position.
    pub heads: Vec<ConsoleHeadPlan>,
    /// Connected outputs the layout switches off.
    pub unused: Vec<String>,
    /// How its heads were chosen.
    pub scaling: HeadScaling,
}

/// Why the console cannot take the Deck's layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsoleLayoutError {
    /// No monitors were requested.
    Empty,
    /// The console has fewer connected outputs than the Deck has monitors.
    NotEnoughOutputs { requested: usize, available: usize },
    /// An output lists no mode at all.
    NoModes { output: String },
    /// Exactly one requested monitor must be primary.
    PrimaryCount(usize),
    /// A console shown as it is (another product's desktop) shows no
    /// output a Deck monitor could be mapped to; Arcen does not change it.
    ShownLayoutDiffers { requested: usize, shown: usize },
    /// Another product's desktop: an output has no mode of the Deck
    /// monitor's own size, and such a desktop is never scaled.
    NoNativeMode {
        output: String,
        width: u32,
        height: u32,
    },
    /// The layout's bounding box (rotation included) is larger than the X
    /// screen can be: the largest the server takes, or, once applied, the
    /// screen it shows.
    ScreenTooSmall {
        width: u32,
        height: u32,
        max_width: u32,
        max_height: u32,
    },
}

impl ConsoleLayoutError {
    /// Stable token for logs and refusals.
    #[must_use]
    pub const fn token(&self) -> &'static str {
        match self {
            Self::Empty => "console_layout_empty",
            Self::NotEnoughOutputs { .. } => "console_outputs_insufficient",
            Self::NoModes { .. } => "console_output_without_modes",
            Self::PrimaryCount(_) => "console_layout_primary",
            Self::ShownLayoutDiffers { .. } => "console_layout_differs",
            Self::NoNativeMode { .. } => "console_layout_no_native_mode",
            Self::ScreenTooSmall { .. } => "console_screen_too_large",
        }
    }
}

impl std::fmt::Display for ConsoleLayoutError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("no monitors requested"),
            Self::NotEnoughOutputs {
                requested,
                available,
            } => write!(
                formatter,
                "the console has {available} connected outputs for {requested} monitors"
            ),
            Self::NoModes { output } => write!(formatter, "output {output} lists no modes"),
            Self::PrimaryCount(count) => {
                write!(
                    formatter,
                    "{count} monitors are marked primary (one required)"
                )
            }
            Self::ShownLayoutDiffers { requested, shown } => write!(
                formatter,
                "the desktop shows {shown} monitors for the Deck's {requested}, and is not changed"
            ),
            Self::NoNativeMode {
                output,
                width,
                height,
            } => write!(
                formatter,
                "output {output} has no {width}x{height} mode and would not take one; another product's desktop is never scaled"
            ),
            Self::ScreenTooSmall {
                width,
                height,
                max_width,
                max_height,
            } => write!(
                formatter,
                "the layout needs a {width}x{height} screen; this X server's is at most {max_width}x{max_height}"
            ),
        }
    }
}

impl std::error::Error for ConsoleLayoutError {}

/// One output of a console's X server that shows a picture now: the size of
/// the desktop area it shows before rotation ([`shown_size`]: its mode's
/// size unless the head is scaled), rotation, refresh and place in the X
/// screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownOutput {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub rotation: Rotation,
    /// Refresh in millihertz (`0` when unknown).
    pub refresh_mhz: u32,
    pub primary: bool,
}

impl ShownOutput {
    /// This output's extent in the X screen (axes swapped when rotated a
    /// quarter turn).
    #[must_use]
    pub const fn screen_extent(&self) -> (u32, u32) {
        match self.rotation {
            Rotation::Degrees90 | Rotation::Degrees270 => (self.height, self.width),
            Rotation::Degrees0 | Rotation::Degrees180 => (self.width, self.height),
        }
    }

    /// A point of this output's picture (`0.0..=1.0` across it) as a point
    /// of the whole X screen of `screen` pixels (`0.0..=1.0` across that):
    /// where a single-display Deck's pointer lands when it is shown only
    /// this output ([`single_display_output`]).
    #[must_use]
    pub fn screen_point(&self, x: f64, y: f64, screen: (u32, u32)) -> (f64, f64) {
        let (width, height) = self.screen_extent();
        let across = |origin: i32, extent: u32, at: f64, total: u32| {
            ((f64::from(origin) + at.clamp(0.0, 1.0) * f64::from(extent)) / f64::from(total.max(1)))
                .clamp(0.0, 1.0)
        };
        (
            across(self.x, width, x, screen.0),
            across(self.y, height, y, screen.1),
        )
    }
}

/// The pre-rotation size of the desktop area an output shows, from the
/// area its CRTC covers in the X screen (`RandR`'s CRTC width and height,
/// after rotation and any transform) and its rotation. On an unscaled head
/// this is its mode's size; on a scaled one (a `ViewPortIn` smaller than
/// the mode, a `RandR` transform) it is the smaller area, which is what a
/// capture of the output delivers. Reading the mode's size there placed
/// the output beyond the screen's edge (field, 2026-11-25).
#[must_use]
pub const fn shown_size(scanout: (u32, u32), rotation: Rotation) -> (u32, u32) {
    match rotation {
        Rotation::Degrees90 | Rotation::Degrees270 => (scanout.1, scanout.0),
        Rotation::Degrees0 | Rotation::Degrees180 => scanout,
    }
}

/// The output a single-display Deck is shown on a desktop shown as it is
/// (another product's, ADR 0025 §8): the one its primary maps to by
/// [`match_shown_layout`]'s rule, the desktop's primary output (the first
/// shown when none is). `None` when the desktop shows fewer than two
/// outputs: its whole screen is then that one picture.
#[must_use]
pub fn single_display_output(shown: &[ShownOutput]) -> Option<&ShownOutput> {
    (shown.len() > 1).then(|| &shown[host_primary_index(shown)])
}

/// The output a Deck with one display is served of a joined desktop whose X
/// screen is `screen`; `None` serves the whole screen.
///
/// The Deck's own layout is one output: it alone is the picture when the
/// screen reaches beyond it (a console another program owns keeps its
/// screen's size, [`ScreenSizing::Keep`]). A desktop shown as it is with
/// several outputs is one picture, except another product's (`guest`),
/// which shows its primary ([`single_display_output`]).
#[must_use]
pub fn single_picture_output(
    shown: &[ShownOutput],
    screen: (u32, u32),
    guest: bool,
) -> Option<&ShownOutput> {
    match shown {
        [only] => (only.screen_extent() != screen).then_some(only),
        _ if guest => single_display_output(shown),
        _ => None,
    }
}

/// The desktop's primary output, else the first shown.
fn host_primary_index(shown: &[ShownOutput]) -> usize {
    shown.iter().position(|output| output.primary).unwrap_or(0)
}

/// How a host output shows the Deck monitor it was matched to. The Deck
/// fits each picture into its window (1:1 when the sizes are equal, scaled
/// otherwise, letterboxed only when the aspect ratios differ); nothing here
/// changes the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "four independent observations, each reported on its own"
)]
pub struct ShownFit {
    /// The output's extent equals the Deck monitor's.
    pub same_size: bool,
    /// The aspect ratios differ (more than 0.5 %): the Deck letterboxes.
    pub aspect_differs: bool,
    /// The output is rotated differently from the Deck monitor.
    pub rotation_differs: bool,
    /// The refresh rates differ by more than half a hertz (both known).
    pub refresh_differs: bool,
}

impl ShownFit {
    fn between(request: &ConsoleHeadRequest, output: &ShownOutput) -> Self {
        let (deck_width, deck_height) = request.screen_extent();
        let (width, height) = output.screen_extent();
        let cross = |a: u32, b: u32| u64::from(a) * u64::from(b);
        let left = cross(width, deck_height);
        let right = cross(deck_width, height);
        let refresh_mhz = u64::from(request.refresh_hz) * 1000;
        Self {
            same_size: (width, height) == (deck_width, deck_height),
            // |w·H − W·h| > 0.5 % of W·h, in integers.
            aspect_differs: left.abs_diff(right) * 200 > right.max(1),
            rotation_differs: output.rotation != request.rotation,
            refresh_differs: output.refresh_mhz != 0
                && refresh_mhz != 0
                && u64::from(output.refresh_mhz).abs_diff(refresh_mhz) > 500,
        }
    }

    /// Whether the picture is shown exactly as the Deck monitor would be.
    #[must_use]
    pub const fn exact(&self) -> bool {
        self.same_size && !self.aspect_differs && !self.rotation_differs && !self.refresh_differs
    }
}

/// One Deck monitor and the host output that shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownMatch {
    /// Index of the Deck monitor in the requests.
    pub request: usize,
    pub output: ShownOutput,
    pub fit: ShownFit,
}

/// A Deck's monitors mapped onto a desktop shown as it is (another
/// product's desktop, ADR 0025 §8): each Deck monitor that has a host
/// output gets that output's own picture, in its own window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownLayoutMatch {
    /// In request order; the Deck's primary is always one of them.
    pub matches: Vec<ShownMatch>,
    /// Host outputs no Deck monitor shows (the host has more monitors).
    pub not_shown: Vec<String>,
    /// Deck monitors without a host output (the host has fewer); they get
    /// no window.
    pub without_output: Vec<usize>,
}

impl ShownLayoutMatch {
    /// Whether the desktop is exactly the Deck's layout: every monitor
    /// matched, same sizes, rotations and relative places, nothing left
    /// over.
    #[must_use]
    pub fn exact(&self, requests: &[ConsoleHeadRequest]) -> bool {
        if !self.not_shown.is_empty() || !self.without_output.is_empty() {
            return false;
        }
        let request_origin = origin(requests.iter().map(|request| (request.x, request.y)));
        let shown_origin = origin(
            self.matches
                .iter()
                .map(|matched| (matched.output.x, matched.output.y)),
        );
        self.matches.iter().all(|matched| {
            let request = &requests[matched.request];
            matched.fit.same_size
                && !matched.fit.rotation_differs
                && (
                    matched.output.x - shown_origin.0,
                    matched.output.y - shown_origin.1,
                ) == (request.x - request_origin.0, request.y - request_origin.1)
        })
    }

    /// One line for logs and the Deck: which output shows which Deck
    /// monitor, and how each differs.
    #[must_use]
    pub fn describe(&self, requests: &[ConsoleHeadRequest]) -> String {
        let mut parts: Vec<String> = self
            .matches
            .iter()
            .map(|matched| {
                let request = &requests[matched.request];
                let (width, height) = matched.output.screen_extent();
                let (deck_width, deck_height) = request.screen_extent();
                let mut part = format!(
                    "display {} <- {} {width}x{height}",
                    matched.request + 1,
                    matched.output.name
                );
                if !matched.fit.same_size {
                    let _ = write!(part, " (Deck {deck_width}x{deck_height}, scaled");
                    if matched.fit.aspect_differs {
                        part.push_str(", letterboxed");
                    }
                    part.push(')');
                }
                if matched.fit.rotation_differs {
                    part.push_str(" (rotated differently)");
                }
                if matched.fit.refresh_differs {
                    let _ = write!(
                        part,
                        " ({}.{:03} Hz, Deck {} Hz)",
                        matched.output.refresh_mhz / 1000,
                        matched.output.refresh_mhz % 1000,
                        request.refresh_hz
                    );
                }
                part
            })
            .collect();
        if !self.not_shown.is_empty() {
            parts.push(format!("not shown: {}", self.not_shown.join(", ")));
        }
        if !self.without_output.is_empty() {
            parts.push(format!(
                "no host monitor for display {}",
                self.without_output
                    .iter()
                    .map(|index| (index + 1).to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        parts.join("; ")
    }
}

fn origin(places: impl Iterator<Item = (i32, i32)>) -> (i32, i32) {
    places.fold((i32::MAX, i32::MAX), |(x, y), (px, py)| {
        (x.min(px), y.min(py))
    })
}

/// A rectangle's centre relative to `anchor`'s, in units of `anchor`'s own
/// extent, so a layout at another scale lands on the same numbers.
fn relative_centre(
    (x, y, width, height): (i32, i32, u32, u32),
    (ax, ay, aw, ah): (i32, i32, u32, u32),
) -> (f64, f64) {
    let centre = |origin: i32, extent: u32| f64::from(origin) + f64::from(extent) / 2.0;
    (
        (centre(x, width) - centre(ax, aw)) / f64::from(aw.max(1)),
        (centre(y, height) - centre(ay, ah)) / f64::from(ah.max(1)),
    )
}

/// Maps a Deck's monitors onto a desktop shown as it is — another
/// product's desktop, whose outputs Arcen never changes (ADR 0025 §8) —
/// by arrangement, the way that product laid the desktop out for its own
/// client: the Deck's primary on the desktop's primary output (the first
/// shown output when none is primary), then each further Deck monitor on
/// the output in the same direction from it (left, right, above, below),
/// nearest first, with places measured in each primary's own size so a
/// desktop at another scale maps the same way. Sizes, refresh and rotation
/// may differ: each output is streamed as it is and the Deck fits it
/// ([`ShownFit`]). Host outputs left over are not shown; Deck monitors left
/// over get no window.
///
/// # Errors
///
/// [`ConsoleLayoutError::Empty`] for no requests,
/// [`ConsoleLayoutError::PrimaryCount`] unless exactly one is primary, and
/// [`ConsoleLayoutError::ShownLayoutDiffers`] when the desktop shows
/// nothing.
pub fn match_shown_layout(
    requests: &[ConsoleHeadRequest],
    shown: &[ShownOutput],
) -> Result<ShownLayoutMatch, ConsoleLayoutError> {
    if requests.is_empty() {
        return Err(ConsoleLayoutError::Empty);
    }
    let primaries = requests.iter().filter(|request| request.primary).count();
    if primaries != 1 {
        return Err(ConsoleLayoutError::PrimaryCount(primaries));
    }
    if shown.is_empty() {
        return Err(ConsoleLayoutError::ShownLayoutDiffers {
            requested: requests.len(),
            shown: 0,
        });
    }
    let deck_primary = requests
        .iter()
        .position(|request| request.primary)
        .unwrap_or(0);
    let host_primary = host_primary_index(shown);
    let request_rect = |request: &ConsoleHeadRequest| {
        let (width, height) = request.screen_extent();
        (request.x, request.y, width, height)
    };
    let output_rect = |output: &ShownOutput| {
        let (width, height) = output.screen_extent();
        (output.x, output.y, width, height)
    };
    let deck_anchor = request_rect(&requests[deck_primary]);
    let host_anchor = output_rect(&shown[host_primary]);
    let mut pairs: Vec<(f64, usize, usize)> = Vec::new();
    for (request_index, request) in requests.iter().enumerate() {
        if request_index == deck_primary {
            continue;
        }
        let deck = relative_centre(request_rect(request), deck_anchor);
        for (output_index, output) in shown.iter().enumerate() {
            if output_index == host_primary {
                continue;
            }
            let host = relative_centre(output_rect(output), host_anchor);
            let distance = (deck.0 - host.0).powi(2) + (deck.1 - host.1).powi(2);
            pairs.push((distance, request_index, output_index));
        }
    }
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let mut output_for: Vec<Option<usize>> = vec![None; requests.len()];
    let mut taken = vec![false; shown.len()];
    output_for[deck_primary] = Some(host_primary);
    taken[host_primary] = true;
    for (_, request_index, output_index) in pairs {
        if output_for[request_index].is_none() && !taken[output_index] {
            output_for[request_index] = Some(output_index);
            taken[output_index] = true;
        }
    }
    let mut matches = Vec::new();
    let mut without_output = Vec::new();
    for (request_index, output_index) in output_for.into_iter().enumerate() {
        match output_index {
            Some(output_index) => matches.push(ShownMatch {
                request: request_index,
                output: shown[output_index].clone(),
                fit: ShownFit::between(&requests[request_index], &shown[output_index]),
            }),
            None => without_output.push(request_index),
        }
    }
    let not_shown = shown
        .iter()
        .zip(&taken)
        .filter(|(_, taken)| !**taken)
        .map(|(output, _)| output.name.clone())
        .collect();
    Ok(ShownLayoutMatch {
        matches,
        not_shown,
        without_output,
    })
}

/// Whether `output` can show a Deck monitor: connected, and listing at
/// least one mode. A head forced connected with nothing behind it (another
/// product's `ConnectedMonitor` on a physical board) lists no mode and is
/// left alone.
#[must_use]
pub fn takes_a_monitor(output: &ConsoleOutput) -> bool {
    output.connected && !output.modes.is_empty()
}

/// How many Deck monitors the console's `outputs` can show at once: the
/// joined session's own X server is the authority for a console's
/// multi-monitor offer (ADR 0025 §6), read at each sign-in.
#[must_use]
pub fn console_monitor_capacity(outputs: &[ConsoleOutput]) -> usize {
    outputs
        .iter()
        .filter(|output| takes_a_monitor(output))
        .count()
        .min(MAX_VIRTUAL_OUTPUTS)
}

/// The names of the outputs a console can show a Deck monitor on: those
/// that take one now ([`takes_a_monitor`]) and the `hidden` ones a layout
/// still on the console marked `non-desktop`, which read as absent until
/// their restore is done but are the console's own.
#[must_use]
pub fn console_outputs_with_hidden(outputs: &[ConsoleOutput], hidden: &[String]) -> Vec<String> {
    let mut names: Vec<String> = outputs
        .iter()
        .filter(|output| takes_a_monitor(output))
        .map(|output| output.name.clone())
        .collect();
    names.extend(
        hidden
            .iter()
            .filter(|name| !names.contains(name))
            .cloned()
            .collect::<Vec<_>>(),
    );
    names
}

/// Plans `requests` onto the console's `outputs`: the i-th Deck monitor on
/// the i-th output that can show one ([`takes_a_monitor`], `RandR` order),
/// every other such output off; outputs listing no mode are not touched.
///
/// # Errors
///
/// [`ConsoleLayoutError`] when the console cannot show every monitor; the
/// caller then serves the console as it is (one picture), saying why.
pub fn plan_console_layout(
    requests: &[ConsoleHeadRequest],
    outputs: &[ConsoleOutput],
) -> Result<ConsoleLayoutPlan, ConsoleLayoutError> {
    plan_layout(requests, outputs, HeadScaling::ViewPortIn)
}

/// [`plan_console_layout`] for another product's desktop: every head
/// drives a mode of exactly its Deck monitor's size
/// ([`HeadScaling::NativeOnly`]); nothing is scaled.
///
/// # Errors
///
/// As [`plan_console_layout`], and [`ConsoleLayoutError::NoNativeMode`]
/// for the first output without a mode of its monitor's size (the adapter
/// adds the [`missing_native_modes`] and plans again).
pub fn plan_native_console_layout(
    requests: &[ConsoleHeadRequest],
    outputs: &[ConsoleOutput],
) -> Result<ConsoleLayoutPlan, ConsoleLayoutError> {
    plan_layout(requests, outputs, HeadScaling::NativeOnly)
}

/// The outputs a native layout would use (the i-th Deck monitor on the
/// i-th output that can show one) that list no mode of their monitor's
/// size, each with the reduced-blanking mode to add for it: at the Deck
/// monitor's refresh, at most [`MAX_ADDED_MODE_REFRESH_HZ`].
#[must_use]
pub fn missing_native_modes(
    requests: &[ConsoleHeadRequest],
    outputs: &[ConsoleOutput],
) -> Vec<NativeModeNeed> {
    requests
        .iter()
        .zip(outputs.iter().filter(|output| takes_a_monitor(output)))
        .filter(|(request, output)| native_mode(output, request).is_none())
        .filter_map(|(request, output)| {
            let refresh_hz = request.refresh_hz.clamp(1, MAX_ADDED_MODE_REFRESH_HZ);
            Some(NativeModeNeed {
                output: output.name.clone(),
                timing: cvt_reduced_blanking(request.width, request.height, refresh_hz)?,
            })
        })
        .collect()
}

/// The fastest refresh of a mode Arcen adds to another product's output:
/// the rate such products drive their own client-sized modes at, which a
/// head's EDID accepts.
pub const MAX_ADDED_MODE_REFRESH_HZ: u32 = 60;

/// A mode to add to one output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeModeNeed {
    pub output: String,
    pub timing: ModeTiming,
}

/// One video mode's timing, as `RandR` creates a mode (`RRCreateMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeTiming {
    pub width: u32,
    pub height: u32,
    /// Pixel clock in kilohertz.
    pub dot_clock_khz: u32,
    pub hsync_start: u32,
    pub hsync_end: u32,
    pub htotal: u32,
    pub vsync_start: u32,
    pub vsync_end: u32,
    pub vtotal: u32,
    /// The refresh it was computed for.
    pub refresh_hz: u32,
}

impl ModeTiming {
    /// The name Arcen gives a mode it adds (`2560x1600_60_arcen`).
    #[must_use]
    pub fn name(&self) -> String {
        format!("{}x{}_{}_arcen", self.width, self.height, self.refresh_hz)
    }
}

/// VESA CVT reduced-blanking (version 1) timing for a progressive mode of
/// exactly `width`x`height` at `refresh_hz`: horizontal blanking 160 pixels
/// (front porch 48, sync 32), vertical front porch 3 lines, a sync width by
/// aspect ratio, at least 460 µs of vertical blanking, the pixel clock in
/// 0.25 MHz steps; `+HSync -VSync`. `None` for an empty size or refresh, or
/// one whose clock does not fit.
#[must_use]
pub fn cvt_reduced_blanking(width: u32, height: u32, refresh_hz: u32) -> Option<ModeTiming> {
    const H_BLANK: u32 = 160;
    const H_FRONT_PORCH: u32 = 48;
    const H_SYNC: u32 = 32;
    const V_FRONT_PORCH: u32 = 3;
    const MIN_V_BACK_PORCH: u32 = 6;
    const MIN_V_BLANK_PS: u64 = 460_000_000;
    const CLOCK_STEP_HZ: u64 = 250_000;
    if width == 0 || height == 0 || refresh_hz == 0 {
        return None;
    }
    let (w, h) = (u64::from(width), u64::from(height));
    let v_sync = if w * 3 == h * 4 {
        4
    } else if w * 9 == h * 16 {
        5
    } else if w * 10 == h * 16 {
        6
    } else if w * 4 == h * 5 || w * 9 == h * 15 {
        7
    } else {
        10
    };
    let frame_ps = 1_000_000_000_000 / u64::from(refresh_hz);
    let line_ps = frame_ps.checked_sub(MIN_V_BLANK_PS)? / h;
    if line_ps == 0 {
        return None;
    }
    let blank_lines = u32::try_from(MIN_V_BLANK_PS / line_ps + 1).ok()?;
    let blank_lines = blank_lines.max(V_FRONT_PORCH + v_sync + MIN_V_BACK_PORCH);
    let vtotal = height.checked_add(blank_lines)?;
    let htotal = width.checked_add(H_BLANK)?;
    let clock_hz = u64::from(refresh_hz) * u64::from(vtotal) * u64::from(htotal);
    let dot_clock_khz = u32::try_from(clock_hz / CLOCK_STEP_HZ * CLOCK_STEP_HZ / 1000).ok()?;
    Some(ModeTiming {
        width,
        height,
        dot_clock_khz,
        hsync_start: width + H_FRONT_PORCH,
        hsync_end: width + H_FRONT_PORCH + H_SYNC,
        htotal,
        vsync_start: height + V_FRONT_PORCH,
        vsync_end: height + V_FRONT_PORCH + v_sync,
        vtotal,
        refresh_hz,
    })
}

fn plan_layout(
    requests: &[ConsoleHeadRequest],
    outputs: &[ConsoleOutput],
    scaling: HeadScaling,
) -> Result<ConsoleLayoutPlan, ConsoleLayoutError> {
    if requests.is_empty() {
        return Err(ConsoleLayoutError::Empty);
    }
    let primaries = requests.iter().filter(|request| request.primary).count();
    if primaries != 1 {
        return Err(ConsoleLayoutError::PrimaryCount(primaries));
    }
    let connected: Vec<&ConsoleOutput> = outputs
        .iter()
        .filter(|output| takes_a_monitor(output))
        .collect();
    if connected.len() < requests.len() {
        return Err(ConsoleLayoutError::NotEnoughOutputs {
            requested: requests.len(),
            available: connected.len(),
        });
    }
    let mut heads = Vec::with_capacity(requests.len());
    for (request, output) in requests.iter().zip(&connected) {
        let (mode, mode_name) = match scaling {
            HeadScaling::ViewPortIn => (
                choose_mode(output, request.width, request.height, request.refresh_hz)?,
                None,
            ),
            HeadScaling::NativeOnly => {
                let (mode, name) = native_mode(output, request).ok_or_else(|| {
                    ConsoleLayoutError::NoNativeMode {
                        output: output.name.clone(),
                        width: request.width,
                        height: request.height,
                    }
                })?;
                (mode, Some(name))
            }
        };
        heads.push(ConsoleHeadPlan {
            output: output.name.clone(),
            mode,
            viewport_in: (request.width, request.height),
            x: request.x,
            y: request.y,
            rotation: request.rotation,
            primary: request.primary,
            scaled: (mode.width, mode.height) != (request.width, request.height),
            mode_name,
        });
    }
    let unused = connected
        .iter()
        .skip(requests.len())
        .map(|output| output.name.clone())
        .collect();
    Ok(ConsoleLayoutPlan {
        heads,
        unused,
        scaling,
    })
}

/// Whether a mode name may stand in a `MetaMode`: a plain token
/// (`2560x1600`, `2560x1600_60_arcen`), never one that could end the mode
/// or the head (another product names its modes; its X server reports
/// them).
#[must_use]
pub fn metamode_mode_token(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

/// The size a single-display screen shows, read back from its live NVIDIA
/// `MetaMode` (the driver's `token=value … ::` prefix already removed):
/// exactly one active head, `head`, at the origin, with exactly one
/// `ViewPortIn` and a panning domain (when stated) of the same size. Only
/// then is the X screen, which a capture of it sees, that size.
///
/// `None` for anything else: a second active head (one `ViewPortIn` among
/// several heads does not say what the screen shows), another head, a head
/// off the origin, a screen panned larger than its viewport, or a
/// malformed `MetaMode`. A head whose mode is `NULL` is off and not
/// counted.
#[must_use]
pub fn single_head_viewport(metamode: &str, head: &str) -> Option<(u32, u32)> {
    let mut active = metamode_heads(metamode)?
        .into_iter()
        .filter(|(_, mode)| mode.split_whitespace().next() != Some("NULL"));
    let (name, mode) = active.next()?;
    if active.next().is_some() || name != head {
        return None;
    }
    let (placement, attributes) = match mode.split_once('{') {
        Some((placement, rest)) => (placement, Some(rest.strip_suffix('}')?)),
        None => (mode, None),
    };
    let mut viewports = attributes?
        .split(',')
        .filter_map(|attribute| attribute.trim().strip_prefix("ViewPortIn="));
    let viewport = metamode_size(viewports.next()?)?;
    if viewports.next().is_some() {
        return None;
    }
    let mut tokens = placement.split_whitespace();
    tokens.next()?;
    for token in tokens {
        if let Some(panning) = token.strip_prefix('@') {
            if metamode_size(panning)? != viewport {
                return None;
            }
        } else if token != "+0+0" {
            return None;
        }
    }
    Some(viewport)
}

/// A `MetaMode`'s heads as `(name, the rest)`, split on the commas outside
/// braces; `None` when its braces do not balance or a head has no name.
fn metamode_heads(metamode: &str) -> Option<Vec<(&str, &str)>> {
    let mut heads = Vec::new();
    let mut depth = 0_u32;
    let mut start = 0;
    for (index, character) in metamode.char_indices() {
        match character {
            '{' => depth = depth.checked_add(1)?,
            '}' => depth = depth.checked_sub(1)?,
            ',' if depth == 0 => {
                heads.push(&metamode[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }
    heads.push(&metamode[start..]);
    heads
        .into_iter()
        .map(|head| {
            let (name, mode) = head.split_once(':')?;
            let name = name.trim();
            (!name.is_empty()).then_some((name, mode.trim()))
        })
        .collect()
}

/// A `WxH` size, both edges non-zero.
fn metamode_size(value: &str) -> Option<(u32, u32)> {
    let (width, height) = value.trim().split_once('x')?;
    let width = width.parse::<u32>().ok()?;
    let height = height.parse::<u32>().ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

/// The mode of exactly the monitor's size an output lists under a name a
/// `MetaMode` can carry, the refresh nearest the monitor's.
fn native_mode(
    output: &ConsoleOutput,
    request: &ConsoleHeadRequest,
) -> Option<(OutputMode, String)> {
    let wanted_mhz = request.refresh_hz.saturating_mul(1000);
    output
        .modes
        .iter()
        .zip(&output.mode_names)
        .filter(|(mode, name)| {
            (mode.width, mode.height) == (request.width, request.height)
                && metamode_mode_token(name)
        })
        .min_by_key(|(mode, _)| mode.refresh_mhz.abs_diff(wanted_mhz))
        .map(|(mode, name)| (*mode, name.clone()))
}

/// The mode of exactly `width`x`height` an output lists, the refresh
/// nearest `refresh_hz`.
fn exact_mode(
    output: &ConsoleOutput,
    width: u32,
    height: u32,
    refresh_hz: u32,
) -> Option<OutputMode> {
    let wanted_mhz = refresh_hz.saturating_mul(1000);
    output
        .modes
        .iter()
        .filter(|mode| mode.width == width && mode.height == height)
        .min_by_key(|mode| mode.refresh_mhz.abs_diff(wanted_mhz))
        .copied()
}

/// The mode an output drives for a monitor of native `width`x`height`:
/// exactly that size when listed (refresh nearest `refresh_hz`), otherwise
/// the preferred mode (or the largest listed), scaled.
fn choose_mode(
    output: &ConsoleOutput,
    width: u32,
    height: u32,
    refresh_hz: u32,
) -> Result<OutputMode, ConsoleLayoutError> {
    if let Some(mode) = exact_mode(output, width, height, refresh_hz) {
        return Ok(mode);
    }
    output
        .preferred
        .and_then(|index| output.modes.get(index))
        .or_else(|| {
            output
                .modes
                .iter()
                .max_by_key(|mode| u64::from(mode.width) * u64::from(mode.height))
        })
        .copied()
        .ok_or_else(|| ConsoleLayoutError::NoModes {
            output: output.name.clone(),
        })
}

/// The `MetaMode` attribute that gives a head the identity transform.
const IDENTITY_TRANSFORM_ATTRIBUTE: &str = ", Transform=(1.000000,0.000000,0.000000,0.000000,1.000000,0.000000,0.000000,0.000000,1.000000)";

/// NVIDIA's `MetaMode` rotation token for a clockwise display rotation (a
/// clockwise quarter turn is NVIDIA's `right`).
#[must_use]
pub const fn nvidia_rotation_token(rotation: Rotation) -> &'static str {
    match rotation {
        Rotation::Degrees0 => "normal",
        Rotation::Degrees90 => "right",
        Rotation::Degrees180 => "inverted",
        Rotation::Degrees270 => "left",
    }
}

impl ConsoleLayoutPlan {
    /// The whole layout as one NVIDIA `CurrentMetaMode` value: every used
    /// output's mode, X-screen viewport, position and rotation. Outputs
    /// the `MetaMode` does not name are switched off. A native layout
    /// ([`HeadScaling::NativeOnly`]) also states an identity `Transform`
    /// on every head, so none keeps a transform an earlier layout left on
    /// its CRTC.
    #[must_use]
    pub fn nvidia_metamode(&self) -> String {
        let transform = match self.scaling {
            HeadScaling::ViewPortIn => "",
            HeadScaling::NativeOnly => IDENTITY_TRANSFORM_ATTRIBUTE,
        };
        self.heads
            .iter()
            .map(|head| {
                let (screen_w, screen_h) = head.screen_extent();
                let mode = head
                    .mode_name
                    .clone()
                    .unwrap_or_else(|| format!("{}x{}", head.mode.width, head.mode.height));
                format!(
                    "{}: {mode} @{}x{} {:+}{:+} {{ViewPortIn={}x{}, ViewPortOut={}x{}+0+0, Rotation={}{transform}}}",
                    head.output,
                    screen_w,
                    screen_h,
                    head.x,
                    head.y,
                    screen_w,
                    screen_h,
                    head.mode.width,
                    head.mode.height,
                    nvidia_rotation_token(head.rotation)
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The output that must be `RandR` primary.
    #[must_use]
    pub fn primary_output(&self) -> Option<&str> {
        self.heads
            .iter()
            .find(|head| head.primary)
            .map(|head| head.output.as_str())
    }

    /// The X screen the layout needs: the bounding box of every head's
    /// extent from the screen's origin.
    #[must_use]
    pub fn screen_size(&self) -> (u32, u32) {
        self.heads.iter().fold((0, 0), |(width, height), head| {
            let (head_width, head_height) = head.screen_extent();
            let right = u32::try_from(head.x.max(0))
                .unwrap_or(0)
                .saturating_add(head_width);
            let bottom = u32::try_from(head.y.max(0))
                .unwrap_or(0)
                .saturating_add(head_height);
            (width.max(right), height.max(bottom))
        })
    }

    /// Whether the layout fits an X screen whose largest size is
    /// `max_width`x`max_height` (`RandR` `GetScreenSizeRange`).
    #[must_use]
    pub fn fits_screen(&self, max_width: u32, max_height: u32) -> bool {
        let (width, height) = self.screen_size();
        width <= max_width && height <= max_height
    }

    /// How the X screen is sized around this layout ([`plan_screen`] for
    /// [`Self::screen_size`]).
    ///
    /// # Errors
    ///
    /// As [`plan_screen`].
    pub fn screen_plan(
        &self,
        screen: ScreenFacts,
        sizing: ScreenSizing,
    ) -> Result<ScreenPlan, ConsoleLayoutError> {
        plan_screen(self.screen_size(), self.mode_reach(), screen, sizing)
    }

    /// How far the heads' modes reach in the X screen (each head's mode,
    /// not its viewport, from its place): `RandR` takes no screen smaller
    /// than that (the X server's `SetScreenSize` checks every active CRTC's
    /// mode, whatever it scales). Larger than [`Self::screen_size`] only
    /// where a head shows its Deck monitor scaled (`ViewPortIn`).
    #[must_use]
    pub fn mode_reach(&self) -> (u32, u32) {
        self.heads.iter().fold((0, 0), |(width, height), head| {
            let (mode_width, mode_height) = match head.rotation {
                Rotation::Degrees90 | Rotation::Degrees270 => (head.mode.height, head.mode.width),
                Rotation::Degrees0 | Rotation::Degrees180 => (head.mode.width, head.mode.height),
            };
            let right = u32::try_from(head.x.max(0))
                .unwrap_or(0)
                .saturating_add(mode_width);
            let bottom = u32::try_from(head.y.max(0))
                .unwrap_or(0)
                .saturating_add(mode_height);
            (width.max(right), height.max(bottom))
        })
    }

    /// Proves, after the layout was applied, that the X screen holds every
    /// head: a head that reaches past the screen cannot be captured (#531:
    /// NVIDIA "adjusts" a `MetaMode` panning domain larger than its
    /// virtual screen, keeps the head, and capture then fails).
    ///
    /// # Errors
    ///
    /// [`ConsoleLayoutError::ScreenTooSmall`] with the screen's size.
    pub fn held_by_screen(&self, screen: (u32, u32)) -> Result<(), ConsoleLayoutError> {
        let (width, height) = self.screen_size();
        if width <= screen.0 && height <= screen.1 {
            Ok(())
        } else {
            Err(ConsoleLayoutError::ScreenTooSmall {
                width,
                height,
                max_width: screen.0,
                max_height: screen.1,
            })
        }
    }
}

/// Whether Arcen sizes a console's X screen to the Deck's layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenSizing {
    /// Arcen's own login session (ADR 0025 §10): its X screen is resized
    /// (`RandR` `SetScreenSize`) to each Deck's layout, within the largest
    /// screen the X server takes, so whoever connects gets their own layout
    /// whatever the first Deck's was.
    FollowLayout,
    /// A console another program owns (the display manager's session,
    /// another product's desktop): its screen is not resized; a layout
    /// larger than the largest screen it takes is refused.
    Keep,
}

/// The console's X screen as its server reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenFacts {
    /// The screen's size now (the root window).
    pub current: (u32, u32),
    /// The largest screen the server takes (`RandR` `GetScreenSizeRange`,
    /// NVIDIA's maximum for the GPU: 32767x32767 on a physical RTX board,
    /// 30720x17280 on a GRID vGPU).
    pub max: (u32, u32),
    /// How far the active CRTCs' modes reach now ([`ConsoleLayoutPlan::mode_reach`]
    /// of what the screen shows): `RandR` takes no screen smaller.
    pub reach: (u32, u32),
}

/// The X screen around one layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScreenPlan {
    /// The size the screen is grown to before the layout's `MetaMode` is
    /// applied: NVIDIA clamps a `MetaMode` to its current virtual screen.
    pub grow_to: Option<(u32, u32)>,
    /// The size the screen is set to once the layout is applied: exactly
    /// the layout's, so the desktop and its captures see no dead area.
    /// `None` also when a head of the layout shows its monitor scaled:
    /// `RandR` takes no screen smaller than that head's mode, and NVIDIA
    /// sizes the screen to the `MetaMode` itself.
    pub settle_to: Option<(u32, u32)>,
}

/// How the X screen is sized for a layout of `needed` (its bounding box,
/// rotation included) whose modes reach `reach` ([`ConsoleLayoutPlan::mode_reach`])
/// on a screen of `screen`. Every size asked of `RandR` covers the modes
/// shown when it is asked: the grow covers what the screen shows now, the
/// settle the layout's own modes.
///
/// # Errors
///
/// [`ConsoleLayoutError::ScreenTooSmall`] when the layout is larger than
/// the largest screen the server takes, whatever the sizing: the Deck is
/// refused before anything changes and offered Primary Display Only.
pub fn plan_screen(
    needed: (u32, u32),
    reach: (u32, u32),
    screen: ScreenFacts,
    sizing: ScreenSizing,
) -> Result<ScreenPlan, ConsoleLayoutError> {
    if needed.0 > screen.max.0 || needed.1 > screen.max.1 {
        return Err(ConsoleLayoutError::ScreenTooSmall {
            width: needed.0,
            height: needed.1,
            max_width: screen.max.0,
            max_height: screen.max.1,
        });
    }
    if sizing == ScreenSizing::Keep || needed.0 == 0 || needed.1 == 0 {
        return Ok(ScreenPlan::default());
    }
    let grown = (
        screen.current.0.max(needed.0).max(screen.reach.0),
        screen.current.1.max(needed.1).max(screen.reach.1),
    );
    let settles = needed.0 >= reach.0 && needed.1 >= reach.1;
    Ok(ScreenPlan {
        grow_to: (grown != screen.current).then_some(grown),
        settle_to: (grown != needed && settles).then_some(needed),
    })
}

#[cfg(test)]
mod screen_sizing_tests {
    use super::*;

    const RTX: (u32, u32) = (32_767, 32_767);

    fn head(output: &str, size: (u32, u32), x: i32, y: i32, rotation: Rotation) -> ConsoleHeadPlan {
        let mode = OutputMode {
            width: size.0,
            height: size.1,
            refresh_mhz: 60_000,
        };
        ConsoleHeadPlan {
            output: output.to_owned(),
            mode,
            viewport_in: size,
            x,
            y,
            rotation,
            primary: x == 0,
            scaled: false,
            mode_name: None,
        }
    }

    fn layout(heads: Vec<ConsoleHeadPlan>) -> ConsoleLayoutPlan {
        ConsoleLayoutPlan {
            heads,
            unused: Vec::new(),
            scaling: HeadScaling::ViewPortIn,
        }
    }

    /// The layouts of issue #531, on a session created for the first.
    fn first() -> ConsoleLayoutPlan {
        layout(vec![
            head("DP-0", (2560, 1440), 0, 0, Rotation::Degrees0),
            head("DP-2", (1920, 1080), 2560, 304, Rotation::Degrees0),
        ])
    }

    fn wider() -> ConsoleLayoutPlan {
        layout(vec![
            head("DP-0", (2560, 1440), 0, 0, Rotation::Degrees0),
            head("DP-2", (2560, 1440), 2560, 0, Rotation::Degrees0),
        ])
    }

    fn rotated() -> ConsoleLayoutPlan {
        layout(vec![
            head("DP-0", (2560, 1440), 0, 240, Rotation::Degrees0),
            head("DP-2", (1920, 1080), 2560, 0, Rotation::Degrees90),
        ])
    }

    #[test]
    fn arcens_login_session_grows_its_screen_for_a_later_larger_or_rotated_layout() {
        let screen = ScreenFacts {
            current: first().screen_size(),
            max: RTX,
            reach: first().mode_reach(),
        };
        assert_eq!(screen.current, (4480, 1440));
        assert_eq!(
            wider().screen_plan(screen, ScreenSizing::FollowLayout),
            Ok(ScreenPlan {
                grow_to: Some((5120, 1440)),
                settle_to: None,
            })
        );
        // Rotated: grown on both axes first, then settled to the layout.
        assert_eq!(rotated().screen_size(), (3640, 1920));
        assert_eq!(
            rotated().screen_plan(screen, ScreenSizing::FollowLayout),
            Ok(ScreenPlan {
                grow_to: Some((4480, 1920)),
                settle_to: Some((3640, 1920)),
            })
        );
        // A smaller layout shrinks the screen to itself; the same one
        // changes nothing.
        let after_rotated = ScreenFacts {
            current: (3640, 1920),
            max: RTX,
            reach: (3640, 1920),
        };
        assert_eq!(
            first().screen_plan(after_rotated, ScreenSizing::FollowLayout),
            Ok(ScreenPlan {
                grow_to: Some((4480, 1920)),
                settle_to: Some((4480, 1440)),
            })
        );
        assert_eq!(
            first().screen_plan(screen, ScreenSizing::FollowLayout),
            Ok(ScreenPlan::default())
        );
    }

    /// Measured on the field workstation (#520): a one-display Deck of
    /// 1800x1130 is shown on a head whose EDID's mode is 2560x1440, scaled;
    /// `RandR` then refuses any screen smaller than 2560x1440
    /// (`SetScreenSize` `BadMatch`), while NVIDIA sized the screen to
    /// 1800x1130 itself.
    #[test]
    fn a_scaled_head_is_never_asked_for_a_screen_smaller_than_its_mode() {
        let mut scaled = head("DP-0", (1800, 1130), 0, 0, Rotation::Degrees0);
        scaled.mode = OutputMode {
            width: 2560,
            height: 1440,
            refresh_mhz: 60_000,
        };
        scaled.scaled = true;
        let one = layout(vec![scaled]);
        assert_eq!(one.screen_size(), (1800, 1130));
        assert_eq!(one.mode_reach(), (2560, 1440));
        let desk = layout(vec![head("DP-7", (1920, 1080), 0, 0, Rotation::Degrees0)]);
        let on_desk = ScreenFacts {
            current: (1920, 1080),
            max: RTX,
            reach: (1920, 1080),
        };
        // Laid on the desk's screen: grown to hold it, never settled below
        // the scaled head's mode.
        assert_eq!(
            one.screen_plan(on_desk, ScreenSizing::FollowLayout),
            Ok(ScreenPlan {
                grow_to: Some((1920, 1130)),
                settle_to: None,
            })
        );
        // And back: the grow covers the scaled head's mode (1920x1130 was
        // refused), then the screen is the desk's exactly.
        let shown_scaled = ScreenFacts {
            current: (1800, 1130),
            max: RTX,
            reach: (2560, 1440),
        };
        assert_eq!(
            desk.screen_plan(shown_scaled, ScreenSizing::FollowLayout),
            Ok(ScreenPlan {
                grow_to: Some((2560, 1440)),
                settle_to: Some((1920, 1080)),
            })
        );
    }

    #[test]
    fn a_layout_larger_than_the_largest_screen_is_refused_whatever_the_sizing() {
        let screen = ScreenFacts {
            current: (4480, 1440),
            max: (30_720, 17_280),
            reach: (4480, 1440),
        };
        let huge = layout(vec![
            head("DVI-D-0", (7680, 4320), 0, 0, Rotation::Degrees90),
            head("DVI-D-1", (7680, 4320), 0, 7680, Rotation::Degrees90),
            head("DVI-D-2", (7680, 4320), 0, 15_360, Rotation::Degrees0),
        ]);
        assert_eq!(huge.screen_size(), (7680, 19_680));
        for sizing in [ScreenSizing::FollowLayout, ScreenSizing::Keep] {
            let refused = huge.screen_plan(screen, sizing).unwrap_err();
            assert_eq!(refused.token(), "console_screen_too_large");
            assert_eq!(
                refused,
                ConsoleLayoutError::ScreenTooSmall {
                    width: 7680,
                    height: 19_680,
                    max_width: 30_720,
                    max_height: 17_280,
                }
            );
        }
    }

    #[test]
    fn a_console_arcen_does_not_own_keeps_its_screen() {
        let screen = ScreenFacts {
            current: (4480, 1440),
            max: RTX,
            reach: (4480, 1440),
        };
        for plan in [first(), wider(), rotated()] {
            assert_eq!(
                plan.screen_plan(screen, ScreenSizing::Keep),
                Ok(ScreenPlan::default())
            );
        }
    }

    #[test]
    fn a_head_past_the_screen_it_was_applied_to_is_not_proven() {
        // #531: the rotated layout on the first Deck's 4480x1440 screen.
        let refused = rotated().held_by_screen((4480, 1440)).unwrap_err();
        assert_eq!(
            refused,
            ConsoleLayoutError::ScreenTooSmall {
                width: 3640,
                height: 1920,
                max_width: 4480,
                max_height: 1440,
            }
        );
        assert!(wider().held_by_screen((4480, 1440)).is_err());
        assert_eq!(rotated().held_by_screen((3640, 1920)), Ok(()));
        assert_eq!(first().held_by_screen((4480, 1440)), Ok(()));
    }
}

#[cfg(test)]
mod login_session_heads_tests {
    use super::*;

    fn heads(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn a_login_session_takes_the_first_discovered_heads_in_order() {
        // The field board: usable heads on the even numbers.
        let field = heads(&["DFP-0", "DFP-2", "DFP-4", "DFP-6"]);
        assert_eq!(
            login_session_heads(2, &field),
            LoginSessionHeads::PerMonitor(heads(&["DFP-0", "DFP-2"]))
        );
        assert_eq!(
            login_session_heads(4, &field),
            LoginSessionHeads::PerMonitor(field.clone())
        );
    }

    #[test]
    fn one_monitor_too_few_or_bad_heads_keep_the_single_head() {
        let field = heads(&["DFP-0", "DFP-2", "DFP-4", "DFP-6"]);
        for (monitors, discovered, reason) in [
            (0, field.clone(), OneHeadReason::OneMonitor),
            (1, field.clone(), OneHeadReason::OneMonitor),
            (5, field.clone(), OneHeadReason::TooManyMonitors),
            (2, Vec::new(), OneHeadReason::TooFewHeads),
            (3, heads(&["DFP-0", "DFP-2"]), OneHeadReason::TooFewHeads),
            (2, heads(&["DFP-0", "DFP-0"]), OneHeadReason::InvalidHeads),
            (2, heads(&["DFP-0", "HDMI-0"]), OneHeadReason::InvalidHeads),
            (2, heads(&["DFP-0", "DFP-1\""]), OneHeadReason::InvalidHeads),
        ] {
            assert_eq!(
                login_session_heads(monitors, &discovered),
                LoginSessionHeads::One(reason),
                "{monitors} {discovered:?}"
            );
        }
    }

    #[test]
    fn a_console_inventory_carries_the_discovered_head_names() {
        let field = heads(&["DFP-0", "DFP-2", "DFP-4", "DFP-6"]);
        assert_eq!(
            console_inventory_heads(2, &field),
            heads(&["DFP-0", "DFP-2"])
        );
        // More outputs than discovery found, or nothing discovered: labels.
        assert_eq!(
            console_inventory_heads(3, &heads(&["DFP-0", "DFP-2"])),
            heads(&["DFP-0", "DFP-1", "DFP-2"])
        );
        assert_eq!(console_inventory_heads(2, &[]), heads(&["DFP-0", "DFP-1"]));
        assert_eq!(console_inventory_heads(9, &field), field);
    }
}

#[cfg(test)]
mod single_display_tests {
    use super::*;

    fn shown(name: &str, x: i32, y: i32, width: u32, height: u32, primary: bool) -> ShownOutput {
        ShownOutput {
            name: name.to_owned(),
            width,
            height,
            x,
            y,
            rotation: Rotation::Degrees0,
            refresh_mhz: 60_000,
            primary,
        }
    }

    #[test]
    fn a_single_display_deck_is_shown_the_primary_output_of_a_wider_desktop() {
        // The field shape: two 2560x1600 outputs side by side, the right one
        // primary; the X screen is 5120x1600.
        let outputs = [
            shown("DP-1", 0, 0, 2560, 1600, false),
            shown("DP-2", 2560, 0, 2560, 1600, true),
        ];
        let output = single_display_output(&outputs).expect("two outputs");
        assert_eq!(output.name, "DP-2");
        assert_eq!(output.screen_point(0.0, 0.0, (5120, 1600)), (0.5, 0.0));
        assert_eq!(output.screen_point(1.0, 1.0, (5120, 1600)), (1.0, 1.0));
        assert_eq!(output.screen_point(0.5, 0.25, (5120, 1600)), (0.75, 0.25));
        // No primary: the first shown, as Match my layout maps its primary.
        let unnamed = [
            shown("DFP-1", 0, 400, 1920, 1200, false),
            shown("DFP-0", 1920, 0, 2560, 1600, false),
        ];
        assert_eq!(
            single_display_output(&unnamed).map(|o| o.name.as_str()),
            Some("DFP-1")
        );
        // One output: the whole screen is that picture, nothing to choose.
        assert_eq!(single_display_output(&outputs[..1]), None);
        assert_eq!(single_display_output(&[]), None);
    }

    /// R3-03: a read-back size is only what one active head at the origin
    /// shows; one `ViewPortIn` among several heads is not.
    #[test]
    fn a_read_back_size_is_taken_only_from_one_head_at_the_origin() {
        assert_eq!(
            single_head_viewport(
                "DPY-0: 3840x2160 @1280x720 +0+0 {ViewPortIn=1280x720, ViewPortOut=3840x2160+0+0}",
                "DPY-0"
            ),
            Some((1280, 720))
        );
        // A switched-off head is not shown.
        assert_eq!(
            single_head_viewport(
                "DPY-0: nvidia-auto-select {ViewPortIn=1280x720, ViewPortOut=3840x2160+0+0}, \
                 DPY-1: NULL",
                "DPY-0"
            ),
            Some((1280, 720))
        );
        for ambiguous in [
            // A second active head: the screen is wider than the viewport.
            "DPY-0: 3840x2160 @1280x720 +0+0 {ViewPortIn=1280x720, ViewPortOut=3840x2160+0+0}, \
             DPY-1: 1920x1080 @1920x1080 +1280+0",
            "DPY-1: 1920x1080 +0+0, DPY-0: 3840x2160 +1920+0 {ViewPortIn=1280x720}",
            // Another head than the one held.
            "DPY-1: 3840x2160 @1280x720 +0+0 {ViewPortIn=1280x720}",
            // Off the origin, or panned beyond the viewport.
            "DPY-0: 3840x2160 @1280x720 +1280+0 {ViewPortIn=1280x720}",
            "DPY-0: 3840x2160 @3840x2160 +0+0 {ViewPortIn=1280x720}",
            // No viewport, two, or a malformed MetaMode.
            "DPY-0: 3840x2160 @3840x2160 +0+0",
            "DPY-0: 3840x2160 {ViewPortIn=1280x720, ViewPortIn=1920x1080}",
            "DPY-0: 3840x2160 {ViewPortIn=1280x720",
            "",
        ] {
            assert_eq!(
                single_head_viewport(ambiguous, "DPY-0"),
                None,
                "{ambiguous}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str, connected: bool, modes: &[(u32, u32, u32)]) -> ConsoleOutput {
        ConsoleOutput {
            name: name.to_owned(),
            connected,
            modes: modes
                .iter()
                .map(|&(width, height, refresh_mhz)| OutputMode {
                    width,
                    height,
                    refresh_mhz,
                })
                .collect(),
            mode_names: modes
                .iter()
                .map(|&(width, height, _)| format!("{width}x{height}"))
                .collect(),
            preferred: Some(0),
        }
    }

    fn vgx(name: &str) -> ConsoleOutput {
        output(
            name,
            true,
            &[
                (2560, 1600, 59_860),
                (7680, 4320, 59_990),
                (1920, 1200, 59_950),
                (1920, 1200, 74_930),
            ],
        )
    }

    fn request(width: u32, height: u32, x: i32, y: i32, primary: bool) -> ConsoleHeadRequest {
        ConsoleHeadRequest {
            width,
            height,
            x,
            y,
            rotation: Rotation::Degrees0,
            refresh_hz: 60,
            primary,
        }
    }

    #[test]
    fn the_field_layout_takes_two_heads_at_their_own_sizes() {
        // Primary 2560x1600 at 0,0 and a 1920x1200 left of and below it at
        // -1920,400: the planner has translated the box to 0,0.
        let plan = plan_console_layout(
            &[
                request(2560, 1600, 1920, 0, true),
                request(1920, 1200, 0, 400, false),
            ],
            &[
                vgx("DVI-D-0"),
                vgx("DVI-D-1"),
                vgx("DVI-D-2"),
                vgx("DVI-D-3"),
            ],
        )
        .expect("plan");
        assert_eq!(plan.heads.len(), 2);
        assert!(plan.heads.iter().all(|head| !head.scaled));
        assert_eq!(plan.heads[1].mode.refresh_mhz, 59_950, "nearest refresh");
        assert_eq!(plan.unused, ["DVI-D-2", "DVI-D-3"]);
        assert_eq!(plan.primary_output(), Some("DVI-D-0"));
        assert_eq!(
            plan.nvidia_metamode(),
            "DVI-D-0: 2560x1600 @2560x1600 +1920+0 {ViewPortIn=2560x1600, ViewPortOut=2560x1600+0+0, Rotation=normal}, \
             DVI-D-1: 1920x1200 @1920x1200 +0+400 {ViewPortIn=1920x1200, ViewPortOut=1920x1200+0+0, Rotation=normal}"
        );
    }

    /// The field layout of 2026-11-25: the other product left DP-0 in a
    /// 4K mode and DP-2 at 2560x1440, and both list the modes it made for
    /// earlier clients; the Deck has 2560x1600 and a 1920x1200 on its left.
    fn left_by_another_product() -> [ConsoleOutput; 4] {
        let mut outputs = [
            output("DP-0", true, &[(3840, 2160, 60_000), (2560, 1600, 59_972)]),
            output("DP-2", true, &[(2560, 1440, 59_951), (1920, 1200, 59_950)]),
            output("DP-4", true, &[]),
            output("DP-6", true, &[]),
        ];
        // Modes the product made under its own names.
        outputs[0].mode_names[1] = "2560x1600_55400rkqnm_541".to_owned();
        outputs[1].mode_names[1] = "1920x1200_70645jbvjy_545".to_owned();
        outputs
    }

    #[test]
    fn another_products_desktop_takes_the_decks_sizes_natively_with_identity_transforms() {
        let plan = plan_native_console_layout(
            &[
                request(2560, 1600, 1920, 0, true),
                request(1920, 1200, 0, 400, false),
            ],
            &left_by_another_product(),
        )
        .expect("plan");
        assert_eq!(plan.scaling, HeadScaling::NativeOnly);
        assert!(plan.heads.iter().all(|head| !head.scaled
            && (head.mode.width, head.mode.height) == head.viewport_in));
        assert!(plan.unused.is_empty(), "heads without modes are left alone");
        let identity = "Transform=(1.000000,0.000000,0.000000,0.000000,1.000000,0.000000,0.000000,0.000000,1.000000)";
        assert_eq!(
            plan.nvidia_metamode(),
            format!(
                "DP-0: 2560x1600_55400rkqnm_541 @2560x1600 +1920+0 {{ViewPortIn=2560x1600, ViewPortOut=2560x1600+0+0, Rotation=normal, {identity}}}, \
                 DP-2: 1920x1200_70645jbvjy_545 @1920x1200 +0+400 {{ViewPortIn=1920x1200, ViewPortOut=1920x1200+0+0, Rotation=normal, {identity}}}"
            )
        );
    }

    #[test]
    fn no_head_of_another_products_desktop_is_ever_scaled() {
        // A size neither output lists: a console Arcen owns scales it, a
        // guest desktop names the output and the mode it needs instead.
        let requests = [
            request(1728, 1117, 0, 0, true),
            request(1920, 1200, 1728, 0, false),
        ];
        let outputs = left_by_another_product();
        assert!(
            plan_console_layout(&requests, &outputs)
                .expect("own console")
                .heads[0]
                .scaled
        );
        assert_eq!(
            plan_native_console_layout(&requests, &outputs),
            Err(ConsoleLayoutError::NoNativeMode {
                output: "DP-0".to_owned(),
                width: 1728,
                height: 1117,
            })
        );
        // The mode to add, at no more than 60 Hz for a 120 Hz Deck.
        let mut fast = requests;
        fast[0].refresh_hz = 120;
        let needs = missing_native_modes(&fast, &outputs);
        assert_eq!(needs.len(), 1);
        assert_eq!(needs[0].output, "DP-0");
        assert_eq!(
            needs[0].timing,
            cvt_reduced_blanking(1728, 1117, 60).expect("timing")
        );
        assert_eq!(needs[0].timing.name(), "1728x1117_60_arcen");
        // Once the output lists it, the layout is native.
        // A mode whose name could not stand in a MetaMode counts as missing.
        let mut added = outputs;
        added[0].modes.push(OutputMode {
            width: 1728,
            height: 1117,
            refresh_mhz: 60_000,
        });
        added[0]
            .mode_names
            .push("1728x1117, DP-4: 640x480".to_owned());
        assert_eq!(missing_native_modes(&requests, &added).len(), 1);
        added[0].mode_names[2] = "1728x1117_60_arcen".to_owned();
        let plan = plan_native_console_layout(&requests, &added).expect("plan");
        assert!(plan.heads.iter().all(|head| !head.scaled));
        assert_eq!(
            plan.heads[0].mode_name.as_deref(),
            Some("1728x1117_60_arcen")
        );
        assert!(
            plan.nvidia_metamode()
                .starts_with("DP-0: 1728x1117_60_arcen @1728x1117 +0+0")
        );
        assert!(missing_native_modes(&requests, &added).is_empty());
    }

    #[test]
    fn reduced_blanking_matches_the_vesa_timings() {
        let timing = |w, h| {
            let t = cvt_reduced_blanking(w, h, 60).expect("timing");
            (
                t.dot_clock_khz,
                [t.hsync_start, t.hsync_end, t.htotal],
                [t.vsync_start, t.vsync_end, t.vtotal],
            )
        };
        // `cvt -r` / the VESA CVT 1.2 spreadsheet.
        assert_eq!(
            timing(2560, 1600),
            (268_500, [2608, 2640, 2720], [1603, 1609, 1646])
        );
        assert_eq!(
            timing(1920, 1200),
            (154_000, [1968, 2000, 2080], [1203, 1209, 1235])
        );
        assert_eq!(
            timing(1920, 1080),
            (138_500, [1968, 2000, 2080], [1083, 1088, 1111])
        );
        assert_eq!(cvt_reduced_blanking(0, 1080, 60), None);
        assert_eq!(cvt_reduced_blanking(1920, 1080, 0), None);
    }

    #[test]
    fn a_scaled_head_is_shown_as_the_area_it_covers_not_its_mode() {
        // The field's hand fix of 2026-11-25: DP-0 drove its 3840x2160
        // mode with ViewPortIn 2560x1600 (a RandR transform), so its CRTC
        // covered 2560x1600 at +1920+0 of a 4480x1600 screen.
        let dp0 = shown_size((2560, 1600), Rotation::Degrees0);
        assert_eq!(dp0, (2560, 1600));
        let outputs = [
            primary(shown("DP-0", dp0, (1920, 0))),
            shown(
                "DP-2",
                shown_size((1920, 1200), Rotation::Degrees0),
                (0, 400),
            ),
        ];
        for output in &outputs {
            let (width, height) = output.screen_extent();
            assert!(
                output.x + i32::try_from(width).unwrap() <= 4480
                    && output.y + i32::try_from(height).unwrap() <= 1600,
                "{} lies inside the screen",
                output.name
            );
        }
        let requests = [
            request(2560, 1600, 1920, 0, true),
            request(1920, 1200, 0, 400, false),
        ];
        assert!(
            match_shown_layout(&requests, &outputs)
                .expect("mapped")
                .exact(&requests)
        );
        // A portrait head: RandR reports the rotated area, the output's
        // own size is the other way round.
        assert_eq!(shown_size((1200, 1920), Rotation::Degrees90), (1920, 1200));
        assert_eq!(shown_size((1920, 1200), Rotation::Degrees180), (1920, 1200));
    }

    #[test]
    fn the_screen_a_layout_needs_spans_every_head() {
        // Two 5K monitors and a portrait one: wider than any one encoder,
        // within a console X server's own maximum.
        let mut portrait = request(1920, 1200, 10240, 0, false);
        portrait.rotation = Rotation::Degrees90;
        let plan = plan_console_layout(
            &[
                request(5120, 2880, 0, 0, true),
                request(5120, 2880, 5120, 0, false),
                portrait,
            ],
            &[vgx("DVI-D-0"), vgx("DVI-D-1"), vgx("DVI-D-2")],
        )
        .expect("plan");
        assert_eq!(plan.screen_size(), (10240 + 1200, 2880));
        assert!(plan.fits_screen(30720, 17280));
        assert!(!plan.fits_screen(8192, 8192));
    }

    #[test]
    fn a_size_the_output_does_not_list_is_scaled_from_its_preferred_mode() {
        let plan = plan_console_layout(
            &[request(3024, 1964, 0, 0, true)],
            &[output(
                "DP-1",
                true,
                &[(2560, 1440, 59_950), (3840, 2160, 60_000)],
            )],
        )
        .expect("plan");
        let head = &plan.heads[0];
        assert!(head.scaled);
        assert_eq!((head.mode.width, head.mode.height), (2560, 1440));
        assert!(plan.nvidia_metamode().starts_with(
            "DP-1: 2560x1440 @3024x1964 +0+0 {ViewPortIn=3024x1964, ViewPortOut=2560x1440+0+0"
        ));
    }

    #[test]
    fn a_rotated_monitor_states_its_screen_extent_and_rotation() {
        let mut portrait = request(1920, 1200, 2560, 0, false);
        portrait.rotation = Rotation::Degrees90;
        let plan = plan_console_layout(
            &[request(2560, 1600, 0, 0, true), portrait],
            &[vgx("DVI-D-0"), vgx("DVI-D-1")],
        )
        .expect("plan");
        assert_eq!(plan.heads[1].screen_extent(), (1200, 1920));
        assert!(plan.nvidia_metamode().ends_with(
            "DVI-D-1: 1920x1200 @1200x1920 +2560+0 {ViewPortIn=1200x1920, ViewPortOut=1920x1200+0+0, Rotation=right}"
        ));
    }

    fn shown(name: &str, (width, height): (u32, u32), (x, y): (i32, i32)) -> ShownOutput {
        ShownOutput {
            name: name.to_owned(),
            width,
            height,
            x,
            y,
            rotation: Rotation::Degrees0,
            refresh_mhz: 60_000,
            primary: false,
        }
    }

    #[test]
    fn a_headless_gpu_is_recommended_its_real_heads() {
        let found: Vec<String> = ["DFP-0", "DFP-2", "DFP-4", "DFP-6", "DFP-7"]
            .map(str::to_owned)
            .to_vec();
        assert_eq!(
            headless_console_outputs_advice(Some(false), &found).as_deref(),
            Some("DFP-0,DFP-2,DFP-4,DFP-6")
        );
        assert_eq!(
            headless_console_outputs_advice(Some(false), &[]).as_deref(),
            Some("4")
        );
        assert_eq!(headless_console_outputs_advice(Some(true), &found), None);
        assert_eq!(headless_console_outputs_advice(None, &found), None);
    }

    fn primary(mut output: ShownOutput) -> ShownOutput {
        output.primary = true;
        output
    }

    fn names(matched: &ShownLayoutMatch) -> Vec<(usize, &str)> {
        matched
            .matches
            .iter()
            .map(|matched| (matched.request, matched.output.name.as_str()))
            .collect()
    }

    /// The field desktop: DP-2 1920x1200 at 0,400 left of the primary DP-0
    /// 2560x1600 at 1920,0; DP-4 and DP-6 forced connected and unlit.
    fn field_desktop() -> [ShownOutput; 2] {
        [
            primary(shown("DP-0", (2560, 1600), (1920, 0))),
            shown("DP-2", (1920, 1200), (0, 400)),
        ]
    }

    #[test]
    fn a_desktop_with_the_decks_own_layout_maps_exactly() {
        let deck = [
            request(2560, 1600, 1920, 0, true),
            request(1920, 1200, 0, 400, false),
        ];
        let matched = match_shown_layout(&deck, &field_desktop()).expect("maps");
        assert_eq!(names(&matched), [(0, "DP-0"), (1, "DP-2")]);
        assert!(matched.exact(&deck));
        assert!(matched.matches.iter().all(|matched| matched.fit.exact()));
        assert_eq!(
            matched.describe(&deck),
            "display 1 <- DP-0 2560x1600; display 2 <- DP-2 1920x1200"
        );
        // Shifted as a whole is still the same layout.
        let shifted = [
            request(2560, 1600, 1927, 3, true),
            request(1920, 1200, 7, 403, false),
        ];
        assert!(
            match_shown_layout(&shifted, &field_desktop())
                .expect("maps")
                .exact(&shifted)
        );
    }

    #[test]
    fn a_deck_at_another_scale_maps_by_arrangement_and_is_scaled() {
        // The host was laid out at 2x 3840x2160 side by side; the Deck
        // reports 2x 1920x1080 (logical), primary on the left.
        let desktop = [
            primary(shown("DP-0", (3840, 2160), (0, 0))),
            shown("DP-2", (3840, 2160), (3840, 0)),
        ];
        let deck = [
            request(1920, 1080, 0, 0, true),
            request(1920, 1080, 1920, 0, false),
        ];
        let matched = match_shown_layout(&deck, &desktop).expect("maps");
        assert_eq!(names(&matched), [(0, "DP-0"), (1, "DP-2")]);
        assert!(!matched.exact(&deck));
        assert!(matched.matches.iter().all(|matched| !matched.fit.same_size
            && !matched.fit.aspect_differs
            && !matched.fit.rotation_differs));
        assert_eq!(
            matched.describe(&deck),
            "display 1 <- DP-0 3840x2160 (Deck 1920x1080, scaled); display 2 <- DP-2 3840x2160 (Deck 1920x1080, scaled)"
        );
    }

    #[test]
    fn the_secondary_follows_its_direction_not_the_randr_order() {
        // RandR lists the right-hand output first; the Deck's second
        // monitor is on the left of its primary, a little lower and smaller.
        let desktop = [
            shown("DP-4", (1920, 1080), (4480, 0)),
            primary(shown("DP-0", (2560, 1440), (1920, 0))),
            shown("DP-2", (1920, 1200), (0, 400)),
        ];
        let deck = [
            request(1920, 1080, 0, 300, false),
            request(2560, 1440, 1920, 0, true),
        ];
        let matched = match_shown_layout(&deck, &desktop).expect("maps");
        assert_eq!(names(&matched), [(0, "DP-2"), (1, "DP-0")]);
        assert_eq!(matched.not_shown, ["DP-4"]);
        assert!(matched.without_output.is_empty());
        let fit = matched.matches[0].fit;
        assert!(!fit.same_size && fit.aspect_differs);
        assert!(
            matched
                .describe(&deck)
                .ends_with("display 2 <- DP-0 2560x1440; not shown: DP-4")
        );
    }

    #[test]
    fn four_host_monitors_for_two_deck_displays_show_the_nearest_two() {
        // A 2x2 desktop; the Deck has its primary and one display above it.
        let desktop = [
            primary(shown("DP-0", (1920, 1080), (0, 1080))),
            shown("DP-2", (1920, 1080), (1920, 1080)),
            shown("DP-4", (1920, 1080), (0, 0)),
            shown("DP-6", (1920, 1080), (1920, 0)),
        ];
        let deck = [
            request(2560, 1440, 0, 1440, true),
            request(2560, 1440, 0, 0, false),
        ];
        let matched = match_shown_layout(&deck, &desktop).expect("maps");
        assert_eq!(names(&matched), [(0, "DP-0"), (1, "DP-4")]);
        assert_eq!(matched.not_shown, ["DP-2", "DP-6"]);
    }

    #[test]
    fn fewer_host_monitors_leave_deck_displays_without_a_window() {
        let desktop = [primary(shown("DP-0", (2560, 1440), (0, 0)))];
        let deck = [
            request(1920, 1080, 0, 0, false),
            request(2560, 1440, 1920, 0, true),
        ];
        let matched = match_shown_layout(&deck, &desktop).expect("maps");
        assert_eq!(names(&matched), [(1, "DP-0")]);
        assert_eq!(matched.without_output, [0]);
        assert_eq!(
            matched.describe(&deck),
            "display 2 <- DP-0 2560x1440; no host monitor for display 1"
        );
    }

    #[test]
    fn without_a_primary_output_the_first_shown_is_the_primary() {
        let desktop = [
            shown("DP-0", (1920, 1080), (1920, 0)),
            shown("DP-2", (1920, 1080), (0, 0)),
        ];
        let deck = [
            request(1920, 1080, 1920, 0, true),
            request(1920, 1080, 0, 0, false),
        ];
        let matched = match_shown_layout(&deck, &desktop).expect("maps");
        assert_eq!(names(&matched), [(0, "DP-0"), (1, "DP-2")]);
        assert!(matched.exact(&deck));
    }

    #[test]
    fn refresh_and_rotation_differences_are_reported_never_refused() {
        let mut portrait = shown("DP-2", (1920, 1200), (2560, 0));
        portrait.rotation = Rotation::Degrees90;
        let mut main = primary(shown("DP-0", (2560, 1600), (0, 0)));
        main.refresh_mhz = 59_972;
        let mut deck_main = request(2560, 1600, 0, 0, true);
        deck_main.refresh_hz = 120;
        let deck = [deck_main, request(1920, 1200, 2560, 0, false)];
        let matched = match_shown_layout(&deck, &[main, portrait]).expect("maps");
        assert!(matched.matches[0].fit.refresh_differs);
        assert!(matched.matches[1].fit.rotation_differs);
        assert!(matched.matches[1].fit.aspect_differs);
        assert_eq!(matched.matches[1].output.screen_extent(), (1200, 1920));
        let line = matched.describe(&deck);
        assert!(line.contains("(59.972 Hz, Deck 120 Hz)"), "{line}");
        assert!(line.contains("(rotated differently)"), "{line}");
    }

    #[test]
    fn nothing_shown_or_no_primary_is_refused() {
        let deck = [request(1920, 1080, 0, 0, true)];
        let error = match_shown_layout(&deck, &[]).expect_err("nothing shown");
        assert_eq!(error.token(), "console_layout_differs");
        assert_eq!(
            match_shown_layout(&[], &field_desktop()),
            Err(ConsoleLayoutError::Empty)
        );
        assert_eq!(
            match_shown_layout(&[request(10, 10, 0, 0, false)], &field_desktop()),
            Err(ConsoleLayoutError::PrimaryCount(0))
        );
    }

    #[test]
    fn outputs_a_layout_still_hides_count_for_the_next_sign_in() {
        let outputs = [
            output("DVI-D-0", true, &[(2560, 1440, 59_950)]),
            output("DVI-D-1", false, &[]),
        ];
        let hidden = ["DVI-D-1".to_owned(), "DVI-D-2".to_owned()];
        assert_eq!(
            console_outputs_with_hidden(&outputs, &hidden),
            ["DVI-D-0", "DVI-D-1", "DVI-D-2"]
        );
        assert_eq!(console_outputs_with_hidden(&outputs, &[]), ["DVI-D-0"]);
    }

    #[test]
    fn forced_outputs_without_modes_take_no_monitor_and_are_left_alone() {
        // Another product's server: two desk monitors, two heads forced
        // connected with nothing behind them, in RandR order between them.
        let outputs = [
            output("DP-0", true, &[(2560, 1600, 59_972)]),
            output("DP-1", false, &[]),
            output("DP-4", true, &[]),
            output("DP-2", true, &[(1920, 1200, 59_950)]),
            output("DP-6", true, &[]),
        ];
        assert_eq!(console_monitor_capacity(&outputs), 2);
        let plan = plan_console_layout(
            &[
                request(2560, 1600, 1920, 0, true),
                request(1920, 1200, 0, 400, false),
            ],
            &outputs,
        )
        .expect("two monitors on the two desk outputs");
        let names: Vec<_> = plan.heads.iter().map(|head| head.output.as_str()).collect();
        assert_eq!(names, ["DP-0", "DP-2"]);
        assert!(plan.unused.is_empty());
        assert!(plan.heads.iter().all(|head| !head.scaled));
    }

    #[test]
    fn disconnected_outputs_are_not_used_and_too_few_refuse() {
        let outputs = [vgx("DVI-D-0"), output("DVI-D-1", false, &[])];
        let error = plan_console_layout(
            &[
                request(2560, 1600, 0, 0, true),
                request(1920, 1200, 2560, 0, false),
            ],
            &outputs,
        )
        .expect_err("one connected output");
        assert_eq!(
            error,
            ConsoleLayoutError::NotEnoughOutputs {
                requested: 2,
                available: 1
            }
        );
        assert_eq!(error.token(), "console_outputs_insufficient");
    }

    #[test]
    fn the_virtual_outputs_file_forces_heads_and_lights_the_first() {
        let heads = default_forced_heads(4);
        assert_eq!(heads, ["DFP-0", "DFP-1", "DFP-2", "DFP-3"]);
        let text = virtual_outputs_conf(&heads).expect("file");
        assert!(is_virtual_outputs_conf(&text));
        assert!(text.contains("Option \"ConnectedMonitor\" \"DFP-0,DFP-1,DFP-2,DFP-3\""));
        assert!(text.contains("Option \"MetaModes\" \"DFP-0: nvidia-auto-select +0+0\""));
        assert!(text.contains("MatchDriver \"nvidia-drm\""));
        assert!(!is_virtual_outputs_conf("Section \"OutputClass\"\n"));
        assert_eq!(virtual_outputs_conf(&[]), None);
        assert_eq!(
            virtual_outputs_conf(&default_forced_heads(9)).map(|_| ()),
            Some(())
        );
        assert_eq!(virtual_outputs_conf(&["DFP-0\"; rm".to_owned()]), None);
        assert_eq!(forced_heads(&text), Some(heads));
        assert_eq!(forced_heads("Section \"OutputClass\"\n"), None);
        let edited = text.replace("DFP-0,DFP-1,DFP-2,DFP-3", "DFP-0,/etc/x");
        assert_eq!(forced_heads(&edited), None);
        assert!(is_forced_head_token("DVI-D-1") && is_forced_head_token("DP-10"));
        assert!(
            !is_forced_head_token("DFP-")
                && !is_forced_head_token("eDP-1")
                && !is_forced_head_token("DFP-123")
        );
    }

    #[test]
    fn exactly_one_primary_and_modes_are_required() {
        assert_eq!(
            plan_console_layout(&[request(10, 10, 0, 0, false)], &[vgx("A")]),
            Err(ConsoleLayoutError::PrimaryCount(0))
        );
        assert_eq!(
            plan_console_layout(&[], &[vgx("A")]),
            Err(ConsoleLayoutError::Empty)
        );
        assert_eq!(
            plan_console_layout(&[request(10, 10, 0, 0, true)], &[output("A", true, &[])]),
            Err(ConsoleLayoutError::NotEnoughOutputs {
                requested: 1,
                available: 0
            })
        );
    }
}
