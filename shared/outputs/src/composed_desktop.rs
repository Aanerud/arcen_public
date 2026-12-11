// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Whether a session's desktop is composed at all after a display change,
//! and what a Pier does when it is not (#553).
//!
//! Once on a Windows Pier, after a Deck quit and an immediate reconnect, the
//! shell composed the user's whole desktop black (only Windows' activation
//! watermark showed) for every later session and at the desk, until
//! `explorer.exe` was restarted. Desktop Duplication delivered black, WGC
//! refused the monitor, and restarting DWM or the GPU did not help. The
//! trigger was not reproduced, so a Pier checks the outcome instead: it
//! samples its own desktop just before it changes a session's displays and
//! again after, and a desktop that went from lit to black, and stays black
//! while the shell runs, is reported and the shell told that the displays
//! changed.
//!
//! Black means black, not dark: nearly every sample at zero ([`is_black`]),
//! so a dark wallpaper, a dark taskbar, a vertical or auto-hidden taskbar's
//! sliver or a near-black full-screen app is never black. A desktop that was
//! already black before the change (a black wallpaper with the taskbar
//! hidden, a black full-screen app) is never acted on: the stuck shell of
//! #553 is a change, and only a change is judged.
//!
//! The platform adapter samples each monitor of the composed desktop (BGRA,
//! any size) and says whether the shell runs; this module judges the
//! samples ([`sample_bgra`], [`DesktopSample::brightest`]) and decides when
//! to act ([`ComposedDesktopWatch`]). It keeps no clock: the adapter passes
//! the time since the display change.
//!
//! The stuck shell outlived the session that left it: every later session
//! found the desktop black before its own display change, which reads as
//! black by choice. So a desktop black before a change is judged after all
//! when the adapter says the shell is set to draw something lit there and
//! nothing covers it ([`ShellBackground`], [`Baseline::Stuck`]). The watch
//! asks the adapter to act twice: first the cheap notification Windows itself
//! sends after a mode set, then, when that did not bring the desktop back, a
//! repaint of the shell's own background ([`WatchStep::RefreshShell`]). The
//! same watch, shorter, follows a session's restore
//! ([`ComposedDesktopWatch::restore_budget`]), so a shell left black by a
//! restore is seen by the session that caused it.
//!
//! [`is_black`]: DesktopSample::is_black

use std::time::Duration;

/// A sample whose red, green and blue add up to no more than this is black;
/// anything brighter is lit. A dark terminal's background (`#0C0C0C`, 36),
/// a dark taskbar or window frame are lit; only a composed nothing is black.
pub const BLACK_CHANNEL_SUM: u16 = 6;

/// A desktop is black when no more than this share of its samples, in
/// permille, is lit: at least 99 % black. The activation watermark Windows
/// draws over the stuck desktop lights under one percent; a vertical
/// taskbar on a 2560-wide monitor lights almost two.
pub const LIT_AT_MOST_PERMILLE: u16 = 10;

/// How long a desktop may read black after a display change before the Pier
/// acts. A mode change or a lock-screen transition composes black for about
/// a second; the stuck desktop of #553 stayed black for good.
pub const BLACK_SETTLE: Duration = Duration::from_secs(3);

/// How long the Pier waits for the desktop after notifying the shell.
pub const AFTER_NOTIFY: Duration = Duration::from_secs(2);

/// How often the adapter samples while the watch waits.
pub const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

/// The grid [`sample_bgra`] reads, columns and rows: one sample every 20
/// lines of a 2160-line image, so a 48-line taskbar is always read, even
/// on a stacked layout judged as one image.
pub const SAMPLE_GRID: (u32, u32) = (192, 108);

/// One judged sample of the composed desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopSample {
    /// Share of the grid that is lit, in permille.
    pub lit_permille: u16,
}

impl DesktopSample {
    /// Whether the desktop reads black: at least 99 % of it at zero.
    #[must_use]
    pub const fn is_black(self) -> bool {
        self.lit_permille <= LIT_AT_MOST_PERMILLE
    }

    /// The judgement of a desktop of several monitors, each sampled on its
    /// own: the brightest of them, so the desktop reads black only when
    /// every monitor does. A taskbar on one monitor of a wide layout then
    /// counts as much as on a desktop of one. `None` for no monitors.
    #[must_use]
    pub fn brightest(monitors: impl IntoIterator<Item = Self>) -> Option<Self> {
        monitors
            .into_iter()
            .max_by_key(|sample| sample.lit_permille)
    }
}

/// Why a buffer could not be judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleError {
    /// Zero width or height, or a row pitch shorter than a row.
    Geometry,
    /// The buffer is shorter than its geometry says.
    Truncated,
}

/// Judges a BGRA (or BGRX) image of the composed desktop on a
/// [`SAMPLE_GRID`] (every pixel of an image no larger): the share of grid
/// points whose colour is lit. Alpha is ignored. `row_pitch` is in bytes.
///
/// # Errors
///
/// [`SampleError`] when the geometry is empty or the buffer too short.
pub fn sample_bgra(
    data: &[u8],
    row_pitch: usize,
    width: u32,
    height: u32,
) -> Result<DesktopSample, SampleError> {
    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|width| width.checked_mul(4))
        .ok_or(SampleError::Geometry)?;
    if width == 0 || height == 0 || row_pitch < row_bytes {
        return Err(SampleError::Geometry);
    }
    let needed = usize::try_from(height - 1)
        .ok()
        .and_then(|rows| rows.checked_mul(row_pitch))
        .and_then(|bytes| bytes.checked_add(row_bytes))
        .ok_or(SampleError::Geometry)?;
    if data.len() < needed {
        return Err(SampleError::Truncated);
    }
    let (columns, rows) = (SAMPLE_GRID.0.min(width), SAMPLE_GRID.1.min(height));
    let mut lit = 0u32;
    for row in 0..rows {
        // The centre of each grid cell, so a one-line border never decides.
        let y = (u64::from(row) * 2 + 1) * u64::from(height) / (u64::from(rows) * 2);
        let row_start = usize::try_from(y).map_err(|_| SampleError::Geometry)? * row_pitch;
        for column in 0..columns {
            let x = (u64::from(column) * 2 + 1) * u64::from(width) / (u64::from(columns) * 2);
            let at = row_start + usize::try_from(x).map_err(|_| SampleError::Geometry)? * 4;
            let sum = u16::from(data[at]) + u16::from(data[at + 1]) + u16::from(data[at + 2]);
            if sum > BLACK_CHANNEL_SUM {
                lit += 1;
            }
        }
    }
    let total = u64::from(columns) * u64::from(rows);
    let lit_permille = u16::try_from(u64::from(lit) * 1000 / total).unwrap_or(1000);
    Ok(DesktopSample { lit_permille })
}

/// What the adapter read this time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    /// A judged sample, and whether the shell runs.
    Sample {
        sample: DesktopSample,
        shell_running: bool,
    },
    /// The desktop could not be read: it is not the input desktop any more
    /// (a secure desktop, the lock screen) or the read failed.
    Unreadable,
}

/// What the shell is set to draw where no window covers the desktop, as the
/// adapter reads it beside the baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellBackground {
    /// A wallpaper whose pixels are lit, or a solid colour that is not
    /// black, and nothing but the shell itself (its desktop or taskbar) has
    /// the foreground.
    Lit,
    /// A black solid colour and no wallpaper, or a wallpaper that is black.
    Black,
    /// Not known: a wallpaper that could not be examined, or an application
    /// has the foreground and may cover the desktop (a black full-screen
    /// player).
    Unknown,
}

impl ShellBackground {
    /// What the shell draws with a wallpaper placed as `placement` says:
    /// judged from the picture's own pixels, as the desktop is
    /// ([`sample_bgra`]), only where the picture is all the desktop shows.
    /// A black picture is black by choice. A picture that leaves the
    /// background colour showing is lit, or black, only when the colour
    /// agrees with it; otherwise how much of each the desktop shows is not
    /// known. A wallpaper the adapter could not examine (`None`), or whose
    /// placement it could not read, is not known either, never taken as
    /// lit: a desktop black before the change is then not judged stuck on
    /// its account.
    #[must_use]
    pub const fn of_wallpaper(
        examined: Option<DesktopSample>,
        placement: WallpaperPlacement,
    ) -> Self {
        let Some(picture) = examined else {
            return Self::Unknown;
        };
        match placement {
            WallpaperPlacement::Covers | WallpaperPlacement::Cropped { .. }
                if picture.is_black() =>
            {
                Self::Black
            }
            WallpaperPlacement::Covers | WallpaperPlacement::Cropped { .. } => Self::Lit,
            WallpaperPlacement::Framed { background_lit } => {
                match (picture.is_black(), background_lit) {
                    (true, false) => Self::Black,
                    (false, true) => Self::Lit,
                    _ => Self::Unknown,
                }
            }
            WallpaperPlacement::Unknown => Self::Unknown,
        }
    }
}

/// Where the shell puts its wallpaper picture on a monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WallpaperPosition {
    /// At its own size in the middle.
    Center,
    /// Repeated from the corner.
    Tile,
    /// Scaled to the monitor, out of proportion.
    Stretch,
    /// Scaled whole into the monitor, in proportion.
    Fit,
    /// Scaled in proportion until it covers the monitor, cropped.
    Fill,
    /// One picture across every monitor.
    Span,
}

/// A rectangle of a wallpaper picture, in the picture's own pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureRect {
    /// Its left edge.
    pub x: u32,
    /// Its top edge.
    pub y: u32,
    /// Its width, at least one pixel.
    pub width: u32,
    /// Its height, at least one pixel.
    pub height: u32,
}

/// How the desktop composes the wallpaper, as the adapter reads it.
///
/// The adapter judges the picture only by the part of it the monitors show
/// ([`WallpaperPlacement::visible_part`]): it decodes and samples that part,
/// never the whole picture when the shell crops it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WallpaperPlacement {
    /// The whole picture covers every monitor: stretched or tiled.
    Covers,
    /// The picture is scaled in proportion until it covers a monitor
    /// `screen_width` by `screen_height` (in any unit) and cropped to it,
    /// centred: filled, or spanned over a single monitor. Only the centred
    /// crop shows.
    Cropped {
        /// The monitors' width.
        screen_width: u32,
        /// The monitors' height.
        screen_height: u32,
    },
    /// The one picture may leave the background colour showing around it
    /// (fitted or centred); `background_lit` is whether that colour is lit.
    Framed {
        /// Whether the background colour is lit ([`BLACK_CHANNEL_SUM`]).
        background_lit: bool,
    },
    /// Not known: the position could not be read, or the monitors show
    /// different pictures.
    Unknown,
}

impl WallpaperPlacement {
    /// The placement of a wallpaper at `position` (`None`: not read).
    /// `one_picture` says every monitor shows the same picture: a desktop
    /// whose monitors show different ones is not judged by one of them.
    /// `monitors` are the sizes of the monitors on the desktop. A filled
    /// picture shows one crop on monitors of one shape and different crops
    /// on monitors of different shapes, and a spanned one shows a crop of
    /// the whole desktop's bounding box, which on more than one monitor
    /// includes parts no monitor shows: only one crop that every monitor
    /// shows is judged, otherwise the placement is not known.
    #[must_use]
    pub fn of(
        position: Option<WallpaperPosition>,
        one_picture: bool,
        background_lit: bool,
        monitors: &[(u32, u32)],
    ) -> Self {
        let cropped_to = |shape: Option<&(u32, u32)>| match shape {
            Some(&(screen_width, screen_height)) if screen_width > 0 && screen_height > 0 => {
                Self::Cropped {
                    screen_width,
                    screen_height,
                }
            }
            _ => Self::Unknown,
        };
        match position {
            _ if !one_picture => Self::Unknown,
            None => Self::Unknown,
            Some(WallpaperPosition::Tile | WallpaperPosition::Stretch) => Self::Covers,
            Some(WallpaperPosition::Fill) => {
                let first = monitors.first();
                let one_shape = first.is_some_and(|&(width, height)| {
                    monitors.iter().all(|&(other_width, other_height)| {
                        u64::from(width) * u64::from(other_height)
                            == u64::from(other_width) * u64::from(height)
                    })
                });
                cropped_to(first.filter(|_| one_shape))
            }
            Some(WallpaperPosition::Span) => {
                cropped_to(monitors.first().filter(|_| monitors.len() == 1))
            }
            Some(WallpaperPosition::Center | WallpaperPosition::Fit) => {
                Self::Framed { background_lit }
            }
        }
    }

    /// The part of a `picture_width` by `picture_height` picture the
    /// monitors show and the adapter samples: all of it, unless the shell
    /// crops it ([`Self::Cropped`]); `None` when the placement or the
    /// picture's size is not known.
    #[must_use]
    pub fn visible_part(self, picture_width: u32, picture_height: u32) -> Option<PictureRect> {
        if picture_width == 0 || picture_height == 0 {
            return None;
        }
        let whole = PictureRect {
            x: 0,
            y: 0,
            width: picture_width,
            height: picture_height,
        };
        match self {
            Self::Covers | Self::Framed { .. } => Some(whole),
            Self::Unknown => None,
            Self::Cropped {
                screen_width,
                screen_height,
            } => {
                let (picture_w, picture_h) = (u64::from(picture_width), u64::from(picture_height));
                let (screen_w, screen_h) = (u64::from(screen_width), u64::from(screen_height));
                if screen_w == 0 || screen_h == 0 {
                    return None;
                }
                if picture_w * screen_h > picture_h * screen_w {
                    // Wider than the monitors: its sides are cut off.
                    let width = (picture_h * screen_w / screen_h).clamp(1, picture_w);
                    Some(PictureRect {
                        x: u32::try_from((picture_w - width) / 2).ok()?,
                        width: u32::try_from(width).ok()?,
                        ..whole
                    })
                } else {
                    // Taller (or the same shape): its top and bottom are.
                    let height = (picture_w * screen_h / screen_w).clamp(1, picture_h);
                    Some(PictureRect {
                        y: u32::try_from((picture_h - height) / 2).ok()?,
                        height: u32::try_from(height).ok()?,
                        ..whole
                    })
                }
            }
        }
    }
}

/// What the desktop was just before the display change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Baseline {
    /// Lit: a black desktop after the change is a change.
    Lit,
    /// Already black: a desktop that is black by choice (a black wallpaper
    /// with the taskbar hidden, a black full-screen app). Black after the
    /// change is not acted on.
    Dark,
    /// Black although the shell is set to draw a lit background and nothing
    /// covers it: a shell an earlier display change left drawing black
    /// (#553). Judged after the change as a lit baseline is.
    Stuck,
    /// Not read (a secure desktop, a locked session, a failed read). Black
    /// after the change is not acted on either.
    Unknown,
}

impl Baseline {
    /// The baseline a reading taken before the change gives.
    #[must_use]
    pub const fn from_reading(reading: Reading) -> Self {
        match reading {
            Reading::Sample { sample, .. } if sample.is_black() => Self::Dark,
            Reading::Sample { .. } => Self::Lit,
            Reading::Unreadable => Self::Unknown,
        }
    }

    /// The baseline a reading gives together with what the shell is set to
    /// draw: a black desktop whose shell should draw it lit is
    /// [`Baseline::Stuck`], never black by choice.
    #[must_use]
    pub const fn judge(reading: Reading, background: ShellBackground) -> Self {
        match (Self::from_reading(reading), background) {
            (Self::Dark, ShellBackground::Lit) => Self::Stuck,
            (baseline, _) => baseline,
        }
    }

    /// Whether a desktop black after the change is a fault to act on.
    #[must_use]
    pub const fn judges_black(self) -> bool {
        matches!(self, Self::Lit | Self::Stuck)
    }

    /// Stable token for logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Lit => "lit",
            Self::Dark => "dark",
            Self::Stuck => "stuck",
            Self::Unknown => "unknown",
        }
    }
}

/// What the adapter does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchStep {
    /// Sample again after [`SAMPLE_INTERVAL`].
    SampleAgain,
    /// Tell the shell the displays changed, then sample again.
    NotifyShell,
    /// The notification did not bring the desktop back: have the shell
    /// repaint its own background, then sample again.
    RefreshShell,
    /// The watch is over.
    Done(WatchOutcome),
}

/// How a watch ended. Every outcome for which [`WatchOutcome::was_black`]
/// holds is a fault worth the field log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchOutcome {
    /// The desktop is composed. The usual outcome, at the first sample.
    Composed,
    /// The desktop stopped being readable before it was judged black; the
    /// watch does not guess.
    Unreadable,
    /// It stayed black, the shell was notified, and it came back.
    RecoveredAfterNotify,
    /// It stayed black after the notification, the shell repainted its
    /// background, and it came back.
    RecoveredAfterRefresh,
    /// It stayed black after the notification and the repaint.
    StillBlack,
    /// It stayed black and the shell was notified, but the desktop stopped
    /// being readable, or the time ran out, before it was judged again.
    NotifiedUnconfirmed,
    /// The adapter ran out of time before the desktop was judged black.
    OutOfTime,
    /// It stayed black and no shell runs, so there was no one to notify.
    ShellNotRunning,
    /// Black after the change, and already black before it: not judged.
    AlreadyDark,
    /// Black after the change, with nothing read before it: not judged.
    NoBaseline,
}

impl WatchOutcome {
    /// Stable token for logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Composed => "composed",
            Self::Unreadable => "unreadable",
            Self::RecoveredAfterNotify => "recovered_after_notify",
            Self::RecoveredAfterRefresh => "recovered_after_refresh",
            Self::StillBlack => "still_black",
            Self::NotifiedUnconfirmed => "notified_unconfirmed",
            Self::OutOfTime => "out_of_time",
            Self::ShellNotRunning => "shell_not_running",
            Self::AlreadyDark => "already_dark",
            Self::NoBaseline => "no_baseline",
        }
    }

    /// Whether the desktop read black for the whole settle window.
    #[must_use]
    pub const fn was_black(self) -> bool {
        matches!(
            self,
            Self::RecoveredAfterNotify
                | Self::RecoveredAfterRefresh
                | Self::StillBlack
                | Self::NotifiedUnconfirmed
                | Self::ShellNotRunning
        )
    }

    /// Whether the watch is worth a record the field keeps (a lifecycle
    /// event): the desktop was black for the whole settle, or a stuck shell
    /// was seen before the change.
    #[must_use]
    pub const fn worth_record(self, baseline: Baseline) -> bool {
        self.was_black() || matches!(baseline, Baseline::Stuck)
    }
}

/// Watches the composed desktop after one display change: a desktop that
/// was lit (or stuck, [`Baseline::Stuck`]) before the change and is black
/// for the whole [`BLACK_SETTLE`] after it, while the shell runs, gets one
/// shell notification and [`AFTER_NOTIFY`] to come back, then one repaint of
/// the shell's background and [`AFTER_NOTIFY`] again. A lit sample ends the
/// watch at once, and so does a black one when the desktop was black by
/// choice before the change, so a working or a dark-by-choice desktop costs
/// one sample.
#[derive(Debug, Clone)]
pub struct ComposedDesktopWatch {
    baseline: Baseline,
    notified_at: Option<Duration>,
    refreshed_at: Option<Duration>,
}

impl ComposedDesktopWatch {
    #[must_use]
    pub const fn new(baseline: Baseline) -> Self {
        Self {
            baseline,
            notified_at: None,
            refreshed_at: None,
        }
    }

    /// Takes a reading made `elapsed` after the display change.
    pub fn observe(&mut self, elapsed: Duration, reading: Reading) -> WatchStep {
        let (sample, shell_running) = match reading {
            Reading::Unreadable => {
                return WatchStep::Done(if self.notified_at.is_some() {
                    WatchOutcome::NotifiedUnconfirmed
                } else {
                    WatchOutcome::Unreadable
                });
            }
            Reading::Sample {
                sample,
                shell_running,
            } => (sample, shell_running),
        };
        if !sample.is_black() {
            return WatchStep::Done(match (self.notified_at, self.refreshed_at) {
                (_, Some(_)) => WatchOutcome::RecoveredAfterRefresh,
                (Some(_), None) => WatchOutcome::RecoveredAfterNotify,
                (None, None) => WatchOutcome::Composed,
            });
        }
        match self.baseline {
            Baseline::Lit | Baseline::Stuck => {}
            Baseline::Dark => return WatchStep::Done(WatchOutcome::AlreadyDark),
            Baseline::Unknown => return WatchStep::Done(WatchOutcome::NoBaseline),
        }
        match (self.notified_at, self.refreshed_at) {
            (_, Some(at)) if elapsed.saturating_sub(at) >= AFTER_NOTIFY => {
                WatchStep::Done(WatchOutcome::StillBlack)
            }
            (Some(at), None) if elapsed.saturating_sub(at) >= AFTER_NOTIFY => {
                self.refreshed_at = Some(elapsed);
                WatchStep::RefreshShell
            }
            (_, Some(_)) | (Some(_), None) => WatchStep::SampleAgain,
            (None, None) if elapsed < BLACK_SETTLE => WatchStep::SampleAgain,
            (None, None) if !shell_running => WatchStep::Done(WatchOutcome::ShellNotRunning),
            (None, None) => {
                self.notified_at = Some(elapsed);
                WatchStep::NotifyShell
            }
        }
    }

    /// How the watch ends when the adapter has no time left for it.
    #[must_use]
    pub const fn out_of_time(&self) -> WatchOutcome {
        if self.notified_at.is_some() {
            WatchOutcome::NotifiedUnconfirmed
        } else {
            WatchOutcome::OutOfTime
        }
    }

    /// The longest a watch runs: the settle, the wait after each of the two
    /// nudges, and a second for the samples themselves (a GDI sample of a
    /// large desktop takes tens of milliseconds, so each nudge lands a
    /// little after its turn).
    #[must_use]
    pub const fn budget() -> Duration {
        BLACK_SETTLE
            .saturating_add(AFTER_NOTIFY)
            .saturating_add(AFTER_NOTIFY)
            .saturating_add(Duration::from_secs(1))
    }

    /// The longest the watch after a session's restore runs: the settle and
    /// the wait after the notification. The session is leaving and its
    /// process may be ended soon after, so the repaint is left to the next
    /// session, which finds the shell stuck ([`Baseline::Stuck`]).
    #[must_use]
    pub const fn restore_budget() -> Duration {
        BLACK_SETTLE.saturating_add(AFTER_NOTIFY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        let mut data = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                data.extend_from_slice(&pixel(x, y));
            }
        }
        data
    }

    fn sample(lit_permille: u16, shell_running: bool) -> Reading {
        Reading::Sample {
            sample: DesktopSample { lit_permille },
            shell_running,
        }
    }

    fn judged(data: &[u8], width: u32, height: u32) -> DesktopSample {
        sample_bgra(data, width as usize * 4, width, height).expect("geometry")
    }

    const BLACK: [u8; 4] = [0, 0, 0, 255];
    const DARK_TASKBAR: [u8; 4] = [32, 32, 32, 255];

    /// Runs a watch over the same reading until it ends; panics if it ever
    /// notifies the shell.
    fn run_without_notifying(baseline: Baseline, reading: Reading) -> WatchOutcome {
        let mut watch = ComposedDesktopWatch::new(baseline);
        let mut elapsed = ms(0);
        loop {
            match watch.observe(elapsed, reading) {
                WatchStep::Done(outcome) => return outcome,
                WatchStep::NotifyShell | WatchStep::RefreshShell => {
                    panic!("the shell was nudged")
                }
                WatchStep::SampleAgain => elapsed += SAMPLE_INTERVAL,
            }
        }
    }

    const fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn a_black_desktop_with_only_the_watermark_reads_black() {
        // 1800x1130 black, with a 260x60 light-grey watermark at the bottom right.
        let data = frame(1800, 1130, |x, y| {
            if (1500..1760).contains(&x) && (1040..1100).contains(&y) {
                [200, 200, 200, 255]
            } else {
                [0, 0, 0, 255]
            }
        });
        let sample = judged(&data, 1800, 1130);
        assert!(sample.is_black(), "{sample:?}");
        assert_eq!(
            Baseline::from_reading(Reading::Sample {
                sample: judged(&frame(1800, 1130, |_, _| [90, 60, 30, 255]), 1800, 1130),
                shell_running: true,
            }),
            Baseline::Lit
        );
    }

    #[test]
    fn a_vertical_taskbar_on_a_black_wallpaper_is_not_black() {
        // A 48-pixel dark taskbar down the left of a 2560x1440 black desktop: 1.9 %.
        let data = frame(2560, 1440, |x, _| if x < 48 { DARK_TASKBAR } else { BLACK });
        let sample = judged(&data, 2560, 1440);
        assert!(!sample.is_black(), "{sample:?}");
    }

    #[test]
    fn a_near_black_full_screen_app_is_not_black() {
        // Windows Terminal's Campbell background, #0C0C0C, over the whole display.
        let data = frame(1800, 1130, |_, _| [12, 12, 12, 255]);
        let sample = judged(&data, 1800, 1130);
        assert!(!sample.is_black(), "{sample:?}");
    }

    #[test]
    fn a_taskbar_between_stacked_monitors_is_sampled() {
        // Two 1920x1080 monitors stacked; the upper one's taskbar is lines 1032-1079.
        let data = frame(1920, 2160, |_, y| {
            if (1032..1080).contains(&y) {
                DARK_TASKBAR
            } else {
                BLACK
            }
        });
        let sample = judged(&data, 1920, 2160);
        assert!(!sample.is_black(), "{sample:?}");
    }

    #[test]
    fn a_taskbar_on_one_monitor_of_a_wide_layout_lights_the_desktop() {
        // Two 2560x1440 monitors side by side on a black wallpaper, a 48-pixel
        // vertical taskbar on the first only: under 1 % of the whole virtual
        // screen, but the desktop is not black.
        let taskbar = frame(2560, 1440, |x, _| if x < 48 { DARK_TASKBAR } else { BLACK });
        let empty = frame(2560, 1440, |_, _| BLACK);
        let whole = frame(5120, 1440, |x, _| if x < 48 { DARK_TASKBAR } else { BLACK });
        assert!(judged(&whole, 5120, 1440).is_black());
        let desktop =
            DesktopSample::brightest([judged(&empty, 2560, 1440), judged(&taskbar, 2560, 1440)])
                .expect("two monitors");
        assert!(!desktop.is_black(), "{desktop:?}");
        // Every monitor black is a black desktop; no monitor is no judgement.
        let black = DesktopSample::brightest([judged(&empty, 2560, 1440); 2]).expect("two");
        assert!(black.is_black());
        assert_eq!(DesktopSample::brightest([]), None);
    }

    #[test]
    fn a_black_wallpaper_with_the_taskbar_hidden_is_never_acted_on() {
        // Pure black with two desktop icons and the taskbar auto-hidden: black by
        // any measure, before the display change as after it.
        let data = frame(2560, 1440, |x, y| {
            if (20..80).contains(&x) && ((20..100).contains(&y) || (120..200).contains(&y)) {
                [200, 120, 40, 255]
            } else {
                BLACK
            }
        });
        let reading = Reading::Sample {
            sample: judged(&data, 2560, 1440),
            shell_running: true,
        };
        assert_eq!(Baseline::from_reading(reading), Baseline::Dark);
        let outcome = run_without_notifying(Baseline::from_reading(reading), reading);
        assert_eq!(outcome, WatchOutcome::AlreadyDark);
        assert!(!outcome.was_black());
    }

    #[test]
    fn black_after_an_unread_baseline_is_not_acted_on() {
        assert_eq!(
            Baseline::from_reading(Reading::Unreadable),
            Baseline::Unknown
        );
        let outcome = run_without_notifying(Baseline::Unknown, sample(0, true));
        assert_eq!(outcome, WatchOutcome::NoBaseline);
        assert!(!outcome.was_black());
    }

    #[test]
    fn a_dark_baseline_still_lets_a_lit_desktop_end_the_watch() {
        let mut watch = ComposedDesktopWatch::new(Baseline::Dark);
        assert_eq!(
            watch.observe(ms(0), sample(400, true)),
            WatchStep::Done(WatchOutcome::Composed)
        );
    }

    #[test]
    fn alpha_and_row_padding_do_not_count() {
        // Black pixels with opaque alpha, and white bytes in the row padding.
        let (width, height, pitch) = (100u32, 50u32, 100usize * 4 + 64);
        let mut data = vec![0u8; pitch * height as usize];
        for y in 0..height as usize {
            for x in 0..width as usize {
                data[y * pitch + x * 4 + 3] = 255;
            }
            data[y * pitch + width as usize * 4..(y + 1) * pitch].fill(255);
        }
        let judged = sample_bgra(&data, pitch, width, height).expect("geometry");
        assert_eq!(judged.lit_permille, 0);
    }

    #[test]
    fn bad_geometry_is_refused() {
        assert_eq!(sample_bgra(&[], 0, 0, 1), Err(SampleError::Geometry));
        assert_eq!(sample_bgra(&[0; 16], 8, 4, 1), Err(SampleError::Geometry));
        assert_eq!(sample_bgra(&[0; 31], 16, 4, 2), Err(SampleError::Truncated));
    }

    #[test]
    fn a_composed_desktop_ends_the_watch_at_the_first_sample() {
        let mut watch = ComposedDesktopWatch::new(Baseline::Lit);
        assert_eq!(
            watch.observe(ms(0), sample(800, true)),
            WatchStep::Done(WatchOutcome::Composed)
        );
    }

    #[test]
    fn a_black_moment_during_a_mode_change_is_not_acted_on() {
        let mut watch = ComposedDesktopWatch::new(Baseline::Lit);
        assert_eq!(
            watch.observe(ms(0), sample(0, true)),
            WatchStep::SampleAgain
        );
        assert_eq!(
            watch.observe(ms(1_000), sample(0, true)),
            WatchStep::SampleAgain
        );
        assert_eq!(
            watch.observe(ms(1_250), sample(670, true)),
            WatchStep::Done(WatchOutcome::Composed)
        );
    }

    #[test]
    fn a_desktop_black_past_the_settle_notifies_the_shell_once() {
        let mut watch = ComposedDesktopWatch::new(Baseline::Lit);
        assert_eq!(
            watch.observe(ms(2_999), sample(1, true)),
            WatchStep::SampleAgain
        );
        assert_eq!(
            watch.observe(ms(3_000), sample(1, true)),
            WatchStep::NotifyShell
        );
        assert_eq!(
            watch.observe(ms(3_250), sample(1, true)),
            WatchStep::SampleAgain
        );
        assert_eq!(
            watch.observe(ms(3_500), sample(820, true)),
            WatchStep::Done(WatchOutcome::RecoveredAfterNotify)
        );
    }

    #[test]
    fn a_desktop_still_black_after_the_notification_is_repainted_then_reported() {
        let mut watch = ComposedDesktopWatch::new(Baseline::Lit);
        assert_eq!(
            watch.observe(ms(3_100), sample(0, true)),
            WatchStep::NotifyShell
        );
        assert_eq!(
            watch.observe(ms(5_099), sample(0, true)),
            WatchStep::SampleAgain
        );
        assert_eq!(
            watch.observe(ms(5_100), sample(0, true)),
            WatchStep::RefreshShell
        );
        assert_eq!(
            watch.observe(ms(7_099), sample(0, true)),
            WatchStep::SampleAgain
        );
        assert_eq!(
            watch.observe(ms(7_100), sample(0, true)),
            WatchStep::Done(WatchOutcome::StillBlack)
        );
        assert!(WatchOutcome::StillBlack.was_black());
    }

    #[test]
    fn a_desktop_that_comes_back_after_the_repaint_is_reported_as_such() {
        let mut watch = ComposedDesktopWatch::new(Baseline::Lit);
        assert_eq!(
            watch.observe(ms(3_000), sample(0, true)),
            WatchStep::NotifyShell
        );
        assert_eq!(
            watch.observe(ms(5_000), sample(0, true)),
            WatchStep::RefreshShell
        );
        assert_eq!(
            watch.observe(ms(5_250), sample(640, true)),
            WatchStep::Done(WatchOutcome::RecoveredAfterRefresh)
        );
        assert!(WatchOutcome::RecoveredAfterRefresh.was_black());
    }

    #[test]
    fn a_shell_left_black_by_an_earlier_change_is_judged_not_taken_as_chosen() {
        let black = sample(2, true);
        // Black before the change, the shell set to draw a wallpaper and
        // nothing in front of it: the stuck shell of #553.
        let baseline = Baseline::judge(black, ShellBackground::Lit);
        assert_eq!(baseline, Baseline::Stuck);
        assert!(baseline.judges_black());
        let mut watch = ComposedDesktopWatch::new(baseline);
        assert_eq!(watch.observe(ms(0), black), WatchStep::SampleAgain);
        assert_eq!(watch.observe(ms(3_000), black), WatchStep::NotifyShell);
        assert_eq!(
            watch.observe(ms(3_250), sample(900, true)),
            WatchStep::Done(WatchOutcome::RecoveredAfterNotify)
        );
        // A composed desktop after the change is still worth the record:
        // the shell was stuck before it.
        assert!(WatchOutcome::Composed.worth_record(Baseline::Stuck));
        assert!(!WatchOutcome::Composed.worth_record(Baseline::Lit));
    }

    #[test]
    fn black_by_choice_stays_black_by_choice() {
        let black = sample(2, true);
        // A black solid colour, or an application in front (a black
        // full-screen player), is never a stuck shell.
        assert_eq!(
            Baseline::judge(black, ShellBackground::Black),
            Baseline::Dark
        );
        assert_eq!(
            Baseline::judge(black, ShellBackground::Unknown),
            Baseline::Dark
        );
        // A lit desktop is lit whatever the shell is set to draw.
        assert_eq!(
            Baseline::judge(sample(500, true), ShellBackground::Black),
            Baseline::Lit
        );
        assert_eq!(
            Baseline::judge(Reading::Unreadable, ShellBackground::Lit),
            Baseline::Unknown
        );
    }

    #[test]
    fn only_a_wallpaper_with_lit_pixels_makes_a_black_desktop_stuck() {
        let black_desktop = sample(0, true);
        let black_picture = sample_bgra(&[0, 0, 0, 255].repeat(16), 16, 4, 4).unwrap();
        let picture = sample_bgra(&[90, 60, 30, 255].repeat(16), 16, 4, 4).unwrap();
        let covers = WallpaperPlacement::Covers;
        assert_eq!(
            ShellBackground::of_wallpaper(Some(picture), covers),
            ShellBackground::Lit
        );
        assert_eq!(
            Baseline::judge(
                black_desktop,
                ShellBackground::of_wallpaper(Some(picture), covers)
            ),
            Baseline::Stuck
        );
        // A deliberately black wallpaper, icons and taskbar hidden: black by
        // choice, never a stuck shell to nudge again and again.
        assert_eq!(
            ShellBackground::of_wallpaper(Some(black_picture), covers),
            ShellBackground::Black
        );
        assert_eq!(
            Baseline::judge(
                black_desktop,
                ShellBackground::of_wallpaper(Some(black_picture), covers)
            ),
            Baseline::Dark
        );
        // A wallpaper that could not be examined proves nothing.
        assert_eq!(
            ShellBackground::of_wallpaper(None, covers),
            ShellBackground::Unknown
        );
        assert_eq!(
            Baseline::judge(black_desktop, ShellBackground::of_wallpaper(None, covers)),
            Baseline::Dark
        );
    }

    #[test]
    fn a_wallpaper_is_judged_only_where_its_placement_shows_what_the_desktop_draws() {
        let black_desktop = sample(0, true);
        let black_picture = sample_bgra(&[0, 0, 0, 255].repeat(16), 16, 4, 4).unwrap();
        let picture = sample_bgra(&[90, 60, 30, 255].repeat(16), 16, 4, 4).unwrap();
        // A small lit picture centred on a black background: the desktop is
        // mostly black by choice, never a stuck shell.
        let centred_on_black =
            WallpaperPlacement::of(Some(WallpaperPosition::Center), true, false, HD);
        assert_eq!(
            centred_on_black,
            WallpaperPlacement::Framed {
                background_lit: false
            }
        );
        assert_eq!(
            ShellBackground::of_wallpaper(Some(picture), centred_on_black),
            ShellBackground::Unknown
        );
        assert_eq!(
            Baseline::judge(
                black_desktop,
                ShellBackground::of_wallpaper(Some(picture), centred_on_black)
            ),
            Baseline::Dark
        );
        // Picture and background agree: what the desktop draws is known.
        let fitted_on_lit = WallpaperPlacement::of(Some(WallpaperPosition::Fit), true, true, HD);
        assert_eq!(
            ShellBackground::of_wallpaper(Some(picture), fitted_on_lit),
            ShellBackground::Lit
        );
        assert_eq!(
            ShellBackground::of_wallpaper(Some(black_picture), centred_on_black),
            ShellBackground::Black
        );
        assert_eq!(
            ShellBackground::of_wallpaper(Some(black_picture), fitted_on_lit),
            ShellBackground::Unknown
        );
        // A placement not read, or monitors that show different pictures.
        for unknown in [
            WallpaperPlacement::of(None, true, true, HD),
            WallpaperPlacement::of(Some(WallpaperPosition::Fill), false, true, HD),
        ] {
            assert_eq!(unknown, WallpaperPlacement::Unknown);
            assert_eq!(
                ShellBackground::of_wallpaper(Some(picture), unknown),
                ShellBackground::Unknown
            );
        }
        for covering in [WallpaperPosition::Tile, WallpaperPosition::Stretch] {
            assert_eq!(
                WallpaperPlacement::of(Some(covering), true, false, HD),
                WallpaperPlacement::Covers
            );
        }
    }

    const HD: &[(u32, u32)] = &[(1920, 1080)];

    /// A filled picture shows only its centred crop: a wide picture lit at
    /// its sides and black in the middle is black on a 16:9 desktop, and
    /// is judged by that crop, never by the whole picture.
    #[test]
    fn a_filled_wallpaper_is_judged_by_the_crop_the_monitors_show() {
        let filled = WallpaperPlacement::of(Some(WallpaperPosition::Fill), true, false, HD);
        assert_eq!(
            filled,
            WallpaperPlacement::Cropped {
                screen_width: 1920,
                screen_height: 1080
            }
        );
        // A 32:9 picture on 16:9 monitors: the middle half shows.
        assert_eq!(
            filled.visible_part(3840, 1080),
            Some(PictureRect {
                x: 960,
                y: 0,
                width: 1920,
                height: 1080
            })
        );
        // A 4:3 picture: its top and bottom are cut off.
        assert_eq!(
            filled.visible_part(1600, 1200),
            Some(PictureRect {
                x: 0,
                y: 150,
                width: 1600,
                height: 900
            })
        );
        // A picture of the monitors' own shape shows whole.
        assert_eq!(
            filled.visible_part(3840, 2160),
            Some(PictureRect {
                x: 0,
                y: 0,
                width: 3840,
                height: 2160
            })
        );
        // Lit only where it is cut off: the crop the adapter samples is
        // black, and so is what the shell draws.
        let (width, height) = (32_u32, 9_u32);
        let mut pixels = Vec::new();
        for _ in 0..height {
            for column in 0..width {
                let lit = !(8..24).contains(&column);
                pixels.extend_from_slice(if lit {
                    &[200, 200, 200, 255]
                } else {
                    &[0, 0, 0, 255]
                });
            }
        }
        let crop = filled.visible_part(width, height).unwrap();
        assert_eq!((crop.x, crop.width), (8, 16));
        let shown = sample_bgra(
            &pixels[(crop.x as usize * 4)..],
            width as usize * 4,
            crop.width,
            crop.height,
        )
        .unwrap();
        assert_eq!(
            ShellBackground::of_wallpaper(Some(shown), filled),
            ShellBackground::Black
        );
        // Monitors of different shapes show different crops; a picture
        // spanned over several monitors shows parts of a bounding box no
        // monitor may show: neither is judged.
        for unknown in [
            WallpaperPlacement::of(
                Some(WallpaperPosition::Fill),
                true,
                false,
                &[(1920, 1080), (1920, 1200)],
            ),
            WallpaperPlacement::of(
                Some(WallpaperPosition::Span),
                true,
                false,
                &[(1920, 1080), (1920, 1080)],
            ),
            WallpaperPlacement::of(Some(WallpaperPosition::Fill), true, false, &[]),
        ] {
            assert_eq!(unknown, WallpaperPlacement::Unknown);
            assert_eq!(unknown.visible_part(1920, 1080), None);
        }
        // Monitors of one shape share one crop; one spanned monitor is filled.
        assert_eq!(
            WallpaperPlacement::of(
                Some(WallpaperPosition::Fill),
                true,
                false,
                &[(1920, 1080), (2560, 1440)],
            ),
            filled
        );
        assert_eq!(
            WallpaperPlacement::of(Some(WallpaperPosition::Span), true, false, HD),
            filled
        );
    }

    #[test]
    fn without_a_shell_there_is_no_one_to_notify() {
        let mut watch = ComposedDesktopWatch::new(Baseline::Lit);
        assert_eq!(
            watch.observe(ms(3_000), sample(0, false)),
            WatchStep::Done(WatchOutcome::ShellNotRunning)
        );
    }

    #[test]
    fn an_unreadable_desktop_is_never_judged_black() {
        let mut watch = ComposedDesktopWatch::new(Baseline::Lit);
        assert_eq!(
            watch.observe(ms(0), sample(0, true)),
            WatchStep::SampleAgain
        );
        assert_eq!(
            watch.observe(ms(500), Reading::Unreadable),
            WatchStep::Done(WatchOutcome::Unreadable)
        );
        assert!(!WatchOutcome::Unreadable.was_black());

        let mut notified = ComposedDesktopWatch::new(Baseline::Lit);
        assert_eq!(
            notified.observe(ms(3_000), sample(0, true)),
            WatchStep::NotifyShell
        );
        assert_eq!(
            notified.observe(ms(3_250), Reading::Unreadable),
            WatchStep::Done(WatchOutcome::NotifiedUnconfirmed)
        );
    }

    #[test]
    fn running_out_of_time_is_not_a_black_verdict_unless_the_shell_was_notified() {
        let mut watch = ComposedDesktopWatch::new(Baseline::Lit);
        assert_eq!(
            watch.observe(ms(0), sample(0, true)),
            WatchStep::SampleAgain
        );
        assert_eq!(watch.out_of_time(), WatchOutcome::OutOfTime);
        assert!(!WatchOutcome::OutOfTime.was_black());
        assert_eq!(
            watch.observe(ms(3_000), sample(0, true)),
            WatchStep::NotifyShell
        );
        assert_eq!(watch.out_of_time(), WatchOutcome::NotifiedUnconfirmed);
    }

    #[test]
    fn the_budget_covers_a_full_watch() {
        let mut watch = ComposedDesktopWatch::new(Baseline::Lit);
        let mut elapsed = ms(0);
        let mut steps = 0;
        loop {
            match watch.observe(elapsed, sample(0, true)) {
                WatchStep::Done(outcome) => {
                    assert_eq!(outcome, WatchOutcome::StillBlack);
                    break;
                }
                WatchStep::SampleAgain | WatchStep::NotifyShell | WatchStep::RefreshShell => {}
            }
            // Each sample costs time of its own on top of the interval.
            elapsed += SAMPLE_INTERVAL + ms(40);
            steps += 1;
            assert!(steps < 100);
        }
        assert!(elapsed <= ComposedDesktopWatch::budget(), "{elapsed:?}");
    }

    #[test]
    fn the_restore_budget_lets_the_notification_land() {
        let mut watch = ComposedDesktopWatch::new(Baseline::Lit);
        let mut elapsed = ms(0);
        let mut notified = false;
        while elapsed < ComposedDesktopWatch::restore_budget() {
            match watch.observe(elapsed, sample(0, true)) {
                WatchStep::NotifyShell => notified = true,
                WatchStep::SampleAgain => {}
                other => panic!("unexpected {other:?} inside the restore budget"),
            }
            elapsed += SAMPLE_INTERVAL + ms(40);
        }
        assert!(notified);
        assert_eq!(watch.out_of_time(), WatchOutcome::NotifiedUnconfirmed);
    }
}
