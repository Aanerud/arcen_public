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

/// What the desktop was just before the display change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Baseline {
    /// Lit: a black desktop after the change is a change.
    Lit,
    /// Already black: a desktop that is black by choice (a black wallpaper
    /// with the taskbar hidden, a black full-screen app) or one already
    /// stuck. Black after the change is not acted on.
    Dark,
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
}

/// What the adapter does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchStep {
    /// Sample again after [`SAMPLE_INTERVAL`].
    SampleAgain,
    /// Tell the shell the displays changed, then sample again.
    NotifyShell,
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
    /// It stayed black after the notification.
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
                | Self::StillBlack
                | Self::NotifiedUnconfirmed
                | Self::ShellNotRunning
        )
    }
}

/// Watches the composed desktop after one display change: a desktop that
/// was lit before the change and is black for the whole [`BLACK_SETTLE`]
/// after it, while the shell runs, gets one shell notification and
/// [`AFTER_NOTIFY`] to come back. A lit sample ends the watch at once, and
/// so does a black one when the desktop was not lit before the change, so a
/// working or a dark-by-choice desktop costs one sample.
#[derive(Debug, Clone)]
pub struct ComposedDesktopWatch {
    baseline: Baseline,
    notified_at: Option<Duration>,
}

impl ComposedDesktopWatch {
    #[must_use]
    pub const fn new(baseline: Baseline) -> Self {
        Self {
            baseline,
            notified_at: None,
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
            return WatchStep::Done(if self.notified_at.is_some() {
                WatchOutcome::RecoveredAfterNotify
            } else {
                WatchOutcome::Composed
            });
        }
        match self.baseline {
            Baseline::Lit => {}
            Baseline::Dark => return WatchStep::Done(WatchOutcome::AlreadyDark),
            Baseline::Unknown => return WatchStep::Done(WatchOutcome::NoBaseline),
        }
        match self.notified_at {
            Some(at) if elapsed.saturating_sub(at) >= AFTER_NOTIFY => {
                WatchStep::Done(WatchOutcome::StillBlack)
            }
            Some(_) => WatchStep::SampleAgain,
            None if elapsed < BLACK_SETTLE => WatchStep::SampleAgain,
            None if !shell_running => WatchStep::Done(WatchOutcome::ShellNotRunning),
            None => {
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

    /// The longest a watch runs: the settle, the wait after the
    /// notification, and a second for the samples themselves (a GDI sample
    /// of a large desktop takes tens of milliseconds, so the notification
    /// lands a little after the settle).
    #[must_use]
    pub const fn budget() -> Duration {
        BLACK_SETTLE
            .saturating_add(AFTER_NOTIFY)
            .saturating_add(Duration::from_secs(1))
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
                WatchStep::NotifyShell => panic!("the shell was notified"),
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
    fn a_desktop_still_black_after_the_notification_is_reported() {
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
            WatchStep::Done(WatchOutcome::StillBlack)
        );
        assert!(WatchOutcome::StillBlack.was_black());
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
                WatchStep::SampleAgain | WatchStep::NotifyShell => {}
            }
            // Each sample costs time of its own on top of the interval.
            elapsed += SAMPLE_INTERVAL + ms(40);
            steps += 1;
            assert!(steps < 100);
        }
        assert!(elapsed <= ComposedDesktopWatch::budget(), "{elapsed:?}");
    }
}
