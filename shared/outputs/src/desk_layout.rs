// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The desk's own monitors beside a login session Arcen creates (ADR 0025
//! §10, #520).
//!
//! The rule (owner, 2026-12-03): *"always set things back after a
//! connection, and take precedence while we own a connection."* A login
//! session Arcen starts used to get an X server with the Deck's heads only,
//! so the monitors plugged into the workstation stayed dark for the whole
//! session, also on the lock screen after the Deck left. Now:
//!
//! - **Before Arcen takes the GPU**, the desk's monitors are recorded as the
//!   driver lights them with nothing forced ([`DeskLayout::from_probe`]):
//!   which heads have a monitor, each one's mode, place, rotation and the
//!   primary. That record is what is set back.
//! - **While a Deck is attached**, Arcen's layout takes precedence: the
//!   session's X server also knows the desk's heads (with the monitors' own
//!   EDIDs), but they stay off and never take a Deck monitor
//!   ([`without_outputs`]); desk privacy applies as on any console.
//! - **When the Deck leaves** and the session is locked, the desk is put
//!   back as recorded ([`DeskLayout::plan`]): its monitors lit, the Deck's
//!   heads off, so the lock screen is shown at the desk.
//! - **On the next connection**, Arcen takes precedence again.
//!
//! The Deck's heads come first when the GPU has too few heads for both
//! ([`login_session_heads_beside_desk`]): a desk monitor on a head the Deck
//! needs is not set back.

use arcen_media::Rotation;

use crate::console_layout::{
    ConsoleHeadPlan, ConsoleLayoutPlan, ConsoleOutput, HeadScaling, LoginSessionHeads,
    MAX_VIRTUAL_OUTPUTS, gpu_heads, takes_a_monitor,
};

/// One monitor of the desk, as the desk had it before Arcen took the GPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeskMonitor {
    /// The NVIDIA display device (`DFP-N`) it is plugged into.
    pub head: String,
    /// The mode it was driven at: native (pre-rotation) size and refresh in
    /// millihertz (`0` when unknown).
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    /// Its place in the desk's screen, the desk's origin at 0,0.
    pub x: i32,
    pub y: i32,
    pub rotation: Rotation,
    pub primary: bool,
}

impl DeskMonitor {
    /// Its extent in the X screen (axes swapped when rotated a quarter
    /// turn).
    #[must_use]
    pub const fn screen_extent(&self) -> (u32, u32) {
        match self.rotation {
            Rotation::Degrees90 | Rotation::Degrees270 => (self.height, self.width),
            Rotation::Degrees0 | Rotation::Degrees180 => (self.width, self.height),
        }
    }
}

/// The desk's monitors, recorded before Arcen took the GPU: at most
/// [`MAX_VIRTUAL_OUTPUTS`], each on its own `DFP-N` head, exactly one
/// primary, the arrangement's origin at 0,0. Empty when nothing is plugged
/// in.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeskLayout {
    monitors: Vec<DeskMonitor>,
}

/// One output of the X server that probed the desk: no head forced, so
/// "connected" is what is plugged in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbedOutput {
    /// The display device the driver names this `RandR` output
    /// (`NvidiaRandrNames::head_of`); `None` when it named none.
    pub head: Option<String>,
    pub connected: bool,
    /// The monitor's EDID was read: without it the session's X server
    /// could not give the head the monitor's own modes.
    pub has_edid: bool,
    /// What the driver lit it at, if it lit it.
    pub lit: Option<ProbedMode>,
    /// It is the `RandR` primary.
    pub primary: bool,
}

/// The mode and place the driver lit a probed output at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbedMode {
    /// Native (pre-rotation) mode size and refresh in millihertz.
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub x: i32,
    pub y: i32,
    pub rotation: Rotation,
}

/// Why the desk's recorded layout cannot be laid on the session's outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeskLayoutError {
    /// Nothing was recorded: there is no desk to set back.
    Empty,
    /// The driver names no output for a recorded head.
    HeadUnnamed { head: String },
    /// The output is not connected, or lists no mode.
    OutputUnavailable { output: String },
    /// The output lists no mode of the recorded size.
    NoMode {
        output: String,
        width: u32,
        height: u32,
    },
}

impl DeskLayoutError {
    /// Stable token for logs.
    #[must_use]
    pub const fn token(&self) -> &'static str {
        match self {
            Self::Empty => "desk_layout_empty",
            Self::HeadUnnamed { .. } => "desk_head_unnamed",
            Self::OutputUnavailable { .. } => "desk_output_unavailable",
            Self::NoMode { .. } => "desk_output_no_mode",
        }
    }
}

impl std::fmt::Display for DeskLayoutError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("no desk monitor was recorded"),
            Self::HeadUnnamed { head } => {
                write!(formatter, "the driver names no output for desk head {head}")
            }
            Self::OutputUnavailable { output } => {
                write!(
                    formatter,
                    "desk output {output} is not connected or lists no mode"
                )
            }
            Self::NoMode {
                output,
                width,
                height,
            } => write!(
                formatter,
                "desk output {output} lists no {width}x{height} mode"
            ),
        }
    }
}

impl std::error::Error for DeskLayoutError {}

impl DeskLayout {
    /// The desk's monitors from what an X server with no head forced shows:
    /// every connected output whose monitor's EDID was read and that the
    /// driver lit, on a `DFP-N` head, at the mode and place the driver chose
    /// (its own arrangement, moved to the origin), in `RandR` order. The
    /// primary is the `RandR` primary, else the first. An output without an
    /// EDID or not lit is no monitor the session could light.
    #[must_use]
    pub fn from_probe(outputs: &[ProbedOutput]) -> Self {
        let mut monitors: Vec<DeskMonitor> = outputs
            .iter()
            .filter(|output| output.connected && output.has_edid)
            .filter_map(|output| {
                let head = output
                    .head
                    .as_deref()
                    .filter(|head| crate::is_nvidia_dfp_head_token(head))?;
                let lit = output.lit?;
                (lit.width > 0 && lit.height > 0).then(|| DeskMonitor {
                    head: head.to_owned(),
                    width: lit.width,
                    height: lit.height,
                    refresh_mhz: lit.refresh_mhz,
                    x: lit.x,
                    y: lit.y,
                    rotation: lit.rotation,
                    primary: output.primary,
                })
            })
            .collect();
        let mut seen: Vec<String> = Vec::new();
        monitors.retain(|monitor| {
            let fresh = !seen.contains(&monitor.head);
            seen.push(monitor.head.clone());
            fresh
        });
        monitors.truncate(MAX_VIRTUAL_OUTPUTS);
        Self::normalised(monitors)
    }

    /// A recorded layout read back (a journal): `None` unless it is one
    /// [`Self::from_probe`] could have made (distinct `DFP-N` heads, at most
    /// [`MAX_VIRTUAL_OUTPUTS`], every size non-zero, exactly one primary,
    /// origin at 0,0).
    #[must_use]
    pub fn recorded(monitors: Vec<DeskMonitor>) -> Option<Self> {
        let heads: Vec<String> = monitors.iter().map(|m| m.head.clone()).collect();
        let valid = monitors.len() <= MAX_VIRTUAL_OUTPUTS
            && (monitors.is_empty() || gpu_heads(&heads).is_some())
            && monitors.iter().all(|m| m.width > 0 && m.height > 0)
            && (monitors.is_empty() || monitors.iter().filter(|m| m.primary).count() == 1)
            && (monitors.is_empty()
                || (monitors.iter().map(|m| m.x).min() == Some(0)
                    && monitors.iter().map(|m| m.y).min() == Some(0)));
        valid.then_some(Self { monitors })
    }

    fn normalised(mut monitors: Vec<DeskMonitor>) -> Self {
        if monitors.is_empty() {
            return Self::default();
        }
        let left = monitors.iter().map(|m| m.x).min().unwrap_or(0);
        let top = monitors.iter().map(|m| m.y).min().unwrap_or(0);
        let primary = monitors.iter().position(|m| m.primary).unwrap_or(0);
        for (index, monitor) in monitors.iter_mut().enumerate() {
            monitor.x -= left;
            monitor.y -= top;
            monitor.primary = index == primary;
        }
        Self { monitors }
    }

    #[must_use]
    pub fn monitors(&self) -> &[DeskMonitor] {
        &self.monitors
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.monitors.is_empty()
    }

    /// The desk's heads, in recorded order.
    #[must_use]
    pub fn heads(&self) -> Vec<String> {
        self.monitors.iter().map(|m| m.head.clone()).collect()
    }

    /// The desk without the monitors on `taken` heads (the Deck's), the
    /// rest kept where they were (moved to the origin) with a primary of
    /// their own.
    #[must_use]
    pub fn without_heads(&self, taken: &[String]) -> Self {
        Self::normalised(
            self.monitors
                .iter()
                .filter(|monitor| !taken.contains(&monitor.head))
                .cloned()
                .collect(),
        )
    }

    /// The X screen the desk's layout needs.
    #[must_use]
    pub fn screen_size(&self) -> (u32, u32) {
        self.monitors.iter().fold((0, 0), |(width, height), m| {
            let (w, h) = m.screen_extent();
            let right = u32::try_from(m.x.max(0)).unwrap_or(0).saturating_add(w);
            let bottom = u32::try_from(m.y.max(0)).unwrap_or(0).saturating_add(h);
            (width.max(right), height.max(bottom))
        })
    }

    /// The desk set back on the session's `outputs` (`RandR` order):
    /// every recorded monitor on the output the driver names for its head
    /// (`output_of`), at the recorded size (the refresh nearest the
    /// recorded one), place and rotation, the recorded primary primary,
    /// every other connected output (the Deck's heads) off. Its heads are
    /// in `RandR` order, as a layout's proof reads them.
    ///
    /// # Errors
    ///
    /// [`DeskLayoutError`] when nothing was recorded, or a recorded monitor's
    /// output is unnamed, unavailable or lacks its mode.
    pub fn plan<'a>(
        &self,
        outputs: &[ConsoleOutput],
        output_of: impl Fn(&str) -> Option<&'a str>,
    ) -> Result<ConsoleLayoutPlan, DeskLayoutError> {
        if self.monitors.is_empty() {
            return Err(DeskLayoutError::Empty);
        }
        let mut placed: Vec<(usize, ConsoleHeadPlan)> = Vec::with_capacity(self.monitors.len());
        for monitor in &self.monitors {
            let name = output_of(&monitor.head).ok_or_else(|| DeskLayoutError::HeadUnnamed {
                head: monitor.head.clone(),
            })?;
            let (position, output) = outputs
                .iter()
                .enumerate()
                .find(|(_, output)| output.name == name)
                .filter(|(_, output)| takes_a_monitor(output))
                .ok_or_else(|| DeskLayoutError::OutputUnavailable {
                    output: name.to_owned(),
                })?;
            let mode = output
                .modes
                .iter()
                .filter(|mode| (mode.width, mode.height) == (monitor.width, monitor.height))
                .min_by_key(|mode| mode.refresh_mhz.abs_diff(monitor.refresh_mhz))
                .copied()
                .ok_or_else(|| DeskLayoutError::NoMode {
                    output: name.to_owned(),
                    width: monitor.width,
                    height: monitor.height,
                })?;
            placed.push((
                position,
                ConsoleHeadPlan {
                    output: name.to_owned(),
                    mode,
                    viewport_in: (monitor.width, monitor.height),
                    x: monitor.x,
                    y: monitor.y,
                    rotation: monitor.rotation,
                    primary: monitor.primary,
                    scaled: false,
                    mode_name: None,
                },
            ));
        }
        placed.sort_by_key(|(position, _)| *position);
        let heads: Vec<ConsoleHeadPlan> = placed.into_iter().map(|(_, head)| head).collect();
        let unused = outputs
            .iter()
            .filter(|output| takes_a_monitor(output))
            .filter(|output| !heads.iter().any(|head| head.output == output.name))
            .map(|output| output.name.clone())
            .collect();
        Ok(ConsoleLayoutPlan {
            heads,
            unused,
            scaling: HeadScaling::ViewPortIn,
        })
    }
}

/// The console's `outputs` a Deck's layout may take: every one but the
/// desk's (`desk`, `RandR` names), which stay off while a Deck is attached
/// to a login session Arcen created.
#[must_use]
pub fn without_outputs(outputs: &[ConsoleOutput], desk: &[String]) -> Vec<ConsoleOutput> {
    outputs
        .iter()
        .filter(|output| !desk.contains(&output.name))
        .cloned()
        .collect()
}

/// The heads of a new login session's X server beside the desk's monitors:
/// the Deck's (as [`crate::console_layout::login_session_heads`] chooses
/// them, `gpu_head` for one head) on the discovered heads no desk monitor
/// uses where there are enough, and the desk left with the monitors on heads
/// the Deck did not take. The Deck takes precedence: a Deck that needs a
/// desk monitor's head gets it, and that monitor is not set back.
#[must_use]
pub fn login_session_heads_beside_desk(
    monitors: usize,
    discovered: &[String],
    gpu_head: &str,
    desk: &DeskLayout,
) -> (LoginSessionHeads, DeskLayout) {
    let desk_heads = desk.heads();
    let heads = match crate::console_layout::login_session_heads(monitors, discovered) {
        LoginSessionHeads::PerMonitor(_) => {
            let mut free: Vec<String> = discovered
                .iter()
                .filter(|head| !desk_heads.contains(head))
                .cloned()
                .collect();
            for head in discovered {
                if free.len() >= monitors {
                    break;
                }
                if !free.contains(head) {
                    free.push(head.clone());
                }
            }
            free.truncate(monitors);
            let mut chosen: Vec<String> = discovered
                .iter()
                .filter(|head| free.contains(head))
                .cloned()
                .collect();
            chosen.truncate(monitors);
            LoginSessionHeads::PerMonitor(chosen)
        }
        one @ LoginSessionHeads::One(_) => one,
    };
    let taken: Vec<String> = match &heads {
        LoginSessionHeads::PerMonitor(heads) => heads.clone(),
        LoginSessionHeads::One(_) => vec![gpu_head.to_owned()],
    };
    (heads, desk.without_heads(&taken))
}

/// A session X server configuration that also knows the desk's `desk`
/// heads: they are added to its one `ConnectedMonitor` list after the
/// session's own heads (the `MetaModes` does not name them, so they start
/// off), and the session's `primary` head is made the first in
/// `nvidiaXineramaInfoOrder`, which NVIDIA reports as the `RandR` primary
/// (without it the first connected head is primary, even one that is off).
/// `None` when the configuration has no one `ConnectedMonitor` line, already
/// orders its heads, or a head is no `DFP-N` token. Unchanged for no desk.
#[must_use]
pub fn with_desk_heads(config: &str, desk: &[String], primary: &str) -> Option<String> {
    if desk.is_empty() {
        return Some(config.to_owned());
    }
    if !crate::is_nvidia_dfp_head_token(primary)
        || !desk
            .iter()
            .all(|head| crate::is_nvidia_dfp_head_token(head))
        || config.contains("\"nvidiaXineramaInfoOrder\"")
    {
        return None;
    }
    let mut hits = 0usize;
    let mut out = Vec::with_capacity(config.lines().count() + 1);
    for line in config.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("Option") && trimmed.contains("\"ConnectedMonitor\"") {
            hits += 1;
            let indent = &line[..line.len() - trimmed.len()];
            let value = trimmed
                .strip_prefix("Option")?
                .trim_start()
                .strip_prefix("\"ConnectedMonitor\"")?
                .trim()
                .strip_prefix('"')?
                .strip_suffix('"')?;
            let mut heads: Vec<String> = value
                .split(',')
                .map(|head| head.trim().to_owned())
                .filter(|head| !head.is_empty())
                .collect();
            if heads.iter().any(|head| desk.contains(head)) || !heads.iter().any(|h| h == primary) {
                return None;
            }
            heads.extend(desk.iter().cloned());
            out.push(format!(
                "{indent}Option         \"ConnectedMonitor\" \"{}\"",
                heads.join(", ")
            ));
            out.push(format!(
                "{indent}Option         \"nvidiaXineramaInfoOrder\" \"{primary}\""
            ));
        } else {
            out.push(line.to_owned());
        }
    }
    if hits != 1 {
        return None;
    }
    let mut rendered = out.join("\n");
    if config.ends_with('\n') {
        rendered.push('\n');
    }
    Some(rendered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console_layout::{OneHeadReason, OutputMode};

    fn probed(head: &str, mode: Option<(u32, u32, i32, i32)>, primary: bool) -> ProbedOutput {
        ProbedOutput {
            head: Some(head.to_owned()),
            connected: true,
            has_edid: true,
            lit: mode.map(|(width, height, x, y)| ProbedMode {
                width,
                height,
                refresh_mhz: 60_000,
                x,
                y,
                rotation: Rotation::Degrees0,
            }),
            primary,
        }
    }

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
            mode_names: Vec::new(),
            preferred: (!modes.is_empty()).then_some(0),
        }
    }

    fn heads(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    /// The field workstation: one monitor on `DFP-7` (TMDS on a DP++
    /// connector), the Deck's heads discovered as the `DisplayPort` ones.
    fn field_desk() -> DeskLayout {
        DeskLayout::from_probe(&[
            ProbedOutput {
                head: Some("DFP-0".to_owned()),
                connected: false,
                has_edid: false,
                lit: None,
                primary: true,
            },
            probed("DFP-7", Some((1920, 1080, 0, 0)), false),
        ])
    }

    #[test]
    fn the_desk_is_what_the_driver_lit_with_nothing_forced() {
        let desk = field_desk();
        assert_eq!(desk.heads(), heads(&["DFP-7"]));
        assert!(desk.monitors()[0].primary, "the only monitor is primary");
        assert_eq!(desk.screen_size(), (1920, 1080));

        // Two monitors as the driver arranged them, moved to the origin; an
        // output without an EDID, not lit or without a DFP head is no desk
        // monitor.
        let mut no_edid = probed("DFP-3", Some((1280, 1024, 0, 0)), false);
        no_edid.has_edid = false;
        let mut unnamed = probed("DFP-5", Some((1280, 1024, 0, 0)), false);
        unnamed.head = None;
        let two = DeskLayout::from_probe(&[
            probed("DFP-0", Some((2560, 1440, 100, 0)), false),
            no_edid,
            unnamed,
            probed("DFP-4", None, false),
            probed("DFP-6", Some((1920, 1080, 2660, 0)), true),
        ]);
        assert_eq!(two.heads(), heads(&["DFP-0", "DFP-6"]));
        assert_eq!((two.monitors()[0].x, two.monitors()[1].x), (0, 2560));
        assert!(two.monitors()[1].primary && !two.monitors()[0].primary);
        assert_eq!(two.screen_size(), (4480, 1440));
        assert!(DeskLayout::from_probe(&[]).is_empty());
    }

    #[test]
    fn a_recorded_layout_is_read_back_only_when_whole() {
        let desk = field_desk();
        assert_eq!(
            DeskLayout::recorded(desk.monitors().to_vec()),
            Some(desk.clone())
        );
        let mut two_primaries = desk.monitors().to_vec();
        two_primaries.push(DeskMonitor {
            head: "DFP-6".to_owned(),
            x: 1920,
            ..two_primaries[0].clone()
        });
        assert_eq!(DeskLayout::recorded(two_primaries), None);
        let mut moved = desk.monitors().to_vec();
        moved[0].x = 10;
        assert_eq!(DeskLayout::recorded(moved), None);
        let mut bad_head = desk.monitors().to_vec();
        bad_head[0].head = "HDMI-0".to_owned();
        assert_eq!(DeskLayout::recorded(bad_head), None);
    }

    #[test]
    fn the_decks_heads_avoid_the_desk_and_take_precedence_when_short() {
        let discovered = heads(&["DFP-0", "DFP-2", "DFP-4", "DFP-6"]);
        // The field: the desk's head is not one the Deck would take.
        let (deck_heads, kept) =
            login_session_heads_beside_desk(2, &discovered, "DFP-0", &field_desk());
        assert_eq!(
            deck_heads,
            LoginSessionHeads::PerMonitor(heads(&["DFP-0", "DFP-2"]))
        );
        assert_eq!(kept.heads(), heads(&["DFP-7"]));

        // A desk monitor on the first DisplayPort head: the Deck goes round it.
        let on_first = DeskLayout::from_probe(&[probed("DFP-0", Some((1920, 1080, 0, 0)), true)]);
        let (deck_heads, kept) =
            login_session_heads_beside_desk(2, &discovered, "DFP-0", &on_first);
        assert_eq!(
            deck_heads,
            LoginSessionHeads::PerMonitor(heads(&["DFP-2", "DFP-4"]))
        );
        assert_eq!(kept.heads(), heads(&["DFP-0"]));

        // Four Deck monitors need every head: the Deck takes it, and that
        // monitor is not set back.
        let (deck_heads, kept) =
            login_session_heads_beside_desk(4, &discovered, "DFP-0", &on_first);
        assert_eq!(
            deck_heads,
            LoginSessionHeads::PerMonitor(discovered.clone())
        );
        assert!(kept.is_empty());

        // One monitor keeps the template's head; a desk monitor on it is
        // the Deck's.
        let (deck_heads, kept) =
            login_session_heads_beside_desk(1, &discovered, "DFP-0", &on_first);
        assert_eq!(
            deck_heads,
            LoginSessionHeads::One(OneHeadReason::OneMonitor)
        );
        assert!(kept.is_empty());
        let (_, kept) = login_session_heads_beside_desk(1, &discovered, "DFP-0", &field_desk());
        assert_eq!(kept.heads(), heads(&["DFP-7"]));
    }

    #[test]
    fn the_desk_is_set_back_on_its_own_outputs_with_the_decks_off() {
        let outputs = vec![
            output("DP-0", true, &[(2560, 1440, 60_000)]),
            output("DP-2", true, &[(1920, 1080, 60_000)]),
            output(
                "DP-7",
                true,
                &[
                    (1920, 1080, 50_000),
                    (1920, 1080, 60_000),
                    (1280, 1024, 60_000),
                ],
            ),
        ];
        let output_of = |head: &str| match head {
            "DFP-7" => Some("DP-7"),
            _ => None,
        };
        let plan = field_desk().plan(&outputs, output_of).expect("desk plan");
        assert_eq!(plan.heads.len(), 1);
        let head = &plan.heads[0];
        assert_eq!(head.output, "DP-7");
        assert_eq!(
            (head.mode.width, head.mode.height, head.mode.refresh_mhz),
            (1920, 1080, 60_000)
        );
        assert!(head.primary && !head.scaled);
        assert_eq!(plan.unused, heads(&["DP-0", "DP-2"]));
        assert_eq!(plan.primary_output(), Some("DP-7"));
        assert_eq!(
            plan.nvidia_metamode(),
            "DP-7: 1920x1080 @1920x1080 +0+0 {ViewPortIn=1920x1080, ViewPortOut=1920x1080+0+0, Rotation=normal}"
        );

        // While the Deck is attached its layout never takes the desk's output.
        let deck_outputs = without_outputs(&outputs, &heads(&["DP-7"]));
        assert_eq!(
            deck_outputs
                .iter()
                .map(|o| o.name.as_str())
                .collect::<Vec<_>>(),
            ["DP-0", "DP-2"]
        );

        // A recorded monitor the session cannot light is refused by name.
        assert_eq!(
            field_desk().plan(&outputs, |_| None).unwrap_err().token(),
            "desk_head_unnamed"
        );
        let off = vec![output("DP-7", false, &[])];
        assert_eq!(
            field_desk().plan(&off, output_of).unwrap_err().token(),
            "desk_output_unavailable"
        );
        let other_size = vec![output("DP-7", true, &[(1280, 1024, 60_000)])];
        assert_eq!(
            field_desk()
                .plan(&other_size, output_of)
                .unwrap_err()
                .token(),
            "desk_output_no_mode"
        );
        assert_eq!(
            DeskLayout::default()
                .plan(&outputs, output_of)
                .unwrap_err()
                .token(),
            "desk_layout_empty"
        );
    }

    #[test]
    fn the_desk_heads_join_the_session_x_server_off_and_never_primary() {
        let config = "Section \"Device\"\n    Option         \"ConnectedMonitor\" \"DFP-0, DFP-2\"\n    Option         \"MetaModes\" \"DFP-0: nvidia-auto-select +0+0, DFP-2: nvidia-auto-select +2560+0\"\nEndSection\n";
        let rendered = with_desk_heads(config, &heads(&["DFP-7"]), "DFP-0").expect("rendered");
        assert!(rendered.contains("\"ConnectedMonitor\" \"DFP-0, DFP-2, DFP-7\""));
        assert!(rendered.contains("\"nvidiaXineramaInfoOrder\" \"DFP-0\""));
        assert!(
            rendered.contains("\"MetaModes\" \"DFP-0: nvidia-auto-select +0+0, DFP-2: nvidia-auto-select +2560+0\""),
            "the desk's heads start off"
        );
        assert_eq!(
            with_desk_heads(config, &[], "DFP-0").as_deref(),
            Some(config)
        );
        // A desk head the session already has, a primary it lacks, two
        // lists or an ordering of its own: refused rather than merged.
        assert_eq!(with_desk_heads(config, &heads(&["DFP-2"]), "DFP-0"), None);
        assert_eq!(with_desk_heads(config, &heads(&["DFP-7"]), "DFP-4"), None);
        let twice = format!("{config}{config}");
        assert_eq!(with_desk_heads(&twice, &heads(&["DFP-7"]), "DFP-0"), None);
        let ordered = config.replace(
            "EndSection",
            "    Option         \"nvidiaXineramaInfoOrder\" \"DFP-2\"\nEndSection",
        );
        assert_eq!(with_desk_heads(&ordered, &heads(&["DFP-7"]), "DFP-0"), None);
        assert_eq!(with_desk_heads(config, &heads(&["DP-7"]), "DFP-0"), None);
    }
}
