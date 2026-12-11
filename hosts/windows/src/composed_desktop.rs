// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The session's composed desktop after a display change (#553): the
//! Windows adapter for `arcen_outputs::composed_desktop`.
//!
//! The agent samples each monitor of its own desktop through GDI just
//! before it changes the session's displays ([`PendingBaseline`], read
//! before an earlier session's journal is replayed too) and again once they
//! are set, before capture starts; and the same around its restore as it
//! leaves ([`watch_after_restore`]). The desktop reads black only when every
//! monitor does. A desktop that was lit before and stays black after, while
//! Explorer runs, is logged as an error, which the field log keeps, and
//! recorded as `SHELL_DESKTOP_BLACK` (2006). The shell is nudged twice,
//! never restarted: every top-level window is told the displays changed
//! (`WM_DISPLAYCHANGE`, as Windows sends after a mode set), then Explorer's
//! own desktop and taskbar windows are repainted (`RedrawWindow`) and the
//! current wallpaper is set again for this session only
//! (`SystemParametersInfoW(SPI_SETDESKWALLPAPER)` with `SPIF_SENDCHANGE`,
//! which broadcasts `WM_SETTINGCHANGE`; never `SPIF_UPDATEINIFILE`, so the
//! user's profile is not written).
//!
//! The stuck shell of #553 stayed black for every later session, which
//! then read the desktop as black before its own change. A desktop black
//! before a change is judged after all when nothing but the shell has the
//! foreground and the shell is set to draw a wallpaper whose own pixels
//! are lit where it covers the desktop (`IDesktopWallpaper`'s position,
//! one picture on every monitor), or a solid colour that is not black
//! ([`platform::shell_background`], shared `Baseline::Stuck`). A restore
//! reads the wallpaper only after the displays are back
//! ([`restore_then_baseline`]). Every reading also names the state of Explorer's
//! desktop view (`SHELLDLL_DefView` under `Progman` or a `WorkerW`), which
//! the field log keeps beside the verdict.

use std::time::{Duration, Instant};

use arcen_outputs::composed_desktop::{
    Baseline, ComposedDesktopWatch, Reading, WatchOutcome, WatchStep, SAMPLE_INTERVAL,
};

use crate::logging::DISPLAY;

/// Which display change the watch follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// The session set its displays.
    Apply,
    /// The session gave the displays back as it left.
    Restore,
}

impl Phase {
    const fn token(self) -> &'static str {
        match self {
            Self::Apply => "apply",
            Self::Restore => "restore",
        }
    }
}

/// Where a watch worth the field's record is recorded.
#[derive(Clone)]
pub(crate) struct Recorder {
    pub(crate) emitter: crate::LifecycleEmitter,
    pub(crate) correlation_id: arcen_telemetry::CorrelationId,
}

/// Reads the baseline: one GDI sample, with what the shell is set to draw.
fn read_baseline() -> Baseline {
    judged(platform::read(), platform::shell_background())
}

/// The baseline `reading` gives with what the shell is set to draw.
fn judged(
    reading: Reading,
    background: arcen_outputs::composed_desktop::ShellBackground,
) -> Baseline {
    let baseline = Baseline::judge(reading, background);
    if baseline == Baseline::Stuck {
        tracing::warn!(
            target: DISPLAY,
            shell_view = platform::shell_view(),
            "the session's desktop is black before this display change although the shell is set to draw it lit and nothing covers it; an earlier display change may have left the shell drawing black (#553)"
        );
    }
    baseline
}

/// The desktop read just before the session's first display change, on a
/// thread of its own so it can run beside the display truth read.
pub(crate) enum PendingBaseline {
    Reading(tokio::sync::oneshot::Receiver<Baseline>),
    Read(Baseline),
}

impl PendingBaseline {
    /// Starts the read: one GDI sample.
    pub(crate) fn start() -> Self {
        let (done, read) = tokio::sync::oneshot::channel();
        let _ = std::thread::Builder::new()
            .name("composed-desktop".to_string())
            .spawn(move || {
                let _ = done.send(read_baseline());
            });
        Self::Reading(read)
    }

    /// Waits for the read, at most [`BASELINE_READ_DEADLINE`]; a read that
    /// did not finish in time, or at all, is no baseline. The baseline is
    /// optional evidence: a GDI read that hangs never holds the setup.
    pub(crate) async fn settle(&mut self) -> Baseline {
        self.settle_within(BASELINE_READ_DEADLINE).await
    }

    async fn settle_within(&mut self, deadline: Duration) -> Baseline {
        let baseline = match self {
            Self::Read(baseline) => return *baseline,
            Self::Reading(read) => match tokio::time::timeout(deadline, read).await {
                Ok(read) => read.unwrap_or(Baseline::Unknown),
                Err(_) => {
                    tracing::warn!(
                        target: DISPLAY,
                        deadline_ms = u64::try_from(deadline.as_millis()).unwrap_or(u64::MAX),
                        "the desktop was not read before the display change in time; no baseline (#553)"
                    );
                    Baseline::Unknown
                }
            },
        };
        *self = Self::Read(baseline);
        baseline
    }
}

/// How long the setup waits for [`PendingBaseline`]: one GDI sample of
/// each monitor and a look at the shell's background, normally well under
/// a second.
const BASELINE_READ_DEADLINE: Duration = Duration::from_secs(3);

/// How long a restore's baseline waits, after the displays are given back,
/// for what the shell is set to draw (the wallpaper's placement and its own
/// pixels): the process is leaving.
const RESTORE_SHELL_BACKGROUND_DEADLINE: Duration = Duration::from_secs(1);

/// Gives the displays back with `restore` and judges the desktop as it was
/// just before (#553). Blocking. The desktop is sampled right before the
/// restore, but what the shell is set to draw, which opens and decodes the
/// wallpaper, is read only once the displays are back, and for at most
/// [`RESTORE_SHELL_BACKGROUND_DEADLINE`]: no file read or decode delays the
/// restore. What the shell is set to draw is the user's choice and does
/// not change with the restore. No baseline when the restore failed.
pub(crate) fn restore_then_baseline<T, E>(
    restore: impl FnOnce() -> Result<T, E>,
) -> Result<(T, Baseline), E> {
    around_restore(platform::read, restore, || {
        shell_background_within(RESTORE_SHELL_BACKGROUND_DEADLINE)
    })
}

fn around_restore<T, E>(
    read: impl FnOnce() -> Reading,
    restore: impl FnOnce() -> Result<T, E>,
    background: impl FnOnce() -> arcen_outputs::composed_desktop::ShellBackground,
) -> Result<(T, Baseline), E> {
    let reading = read();
    let restored = restore()?;
    Ok((restored, judged(reading, background())))
}

/// What the shell is set to draw, read on a thread of its own for at most
/// `deadline`; not known past it.
fn shell_background_within(deadline: Duration) -> arcen_outputs::composed_desktop::ShellBackground {
    let (done, read) = std::sync::mpsc::sync_channel(1);
    let spawned = std::thread::Builder::new()
        .name("shell-background".to_string())
        .spawn(move || {
            let _ = done.send(platform::shell_background());
        });
    if spawned.is_err() {
        return arcen_outputs::composed_desktop::ShellBackground::Unknown;
    }
    read.recv_timeout(deadline)
        .unwrap_or(arcen_outputs::composed_desktop::ShellBackground::Unknown)
}

/// Watches the desktop after the session's display change, within the
/// agent's setup budget. Blocking: run it on a thread of its own.
pub(crate) fn watch_after_display_change(
    session_log_id: &str,
    baseline: Baseline,
    recorder: Option<Recorder>,
) -> WatchOutcome {
    let started = Instant::now();
    let deadline =
        crate::session::AGENT_SETUP.wait_deadline(started, ComposedDesktopWatch::budget());
    watch(
        Phase::Apply,
        session_log_id,
        baseline,
        started,
        deadline,
        recorder,
    )
}

/// Watches the desktop after the session's restore, briefly: the process is
/// leaving. A shell the restore left black is notified once here and judged
/// again, with the repaint, by the next session ([`Baseline::Stuck`]).
/// Blocking: run it on a thread of its own.
pub(crate) fn watch_after_restore(
    session_log_id: &str,
    baseline: Baseline,
    recorder: Option<Recorder>,
) -> WatchOutcome {
    let started = Instant::now();
    let deadline = started + ComposedDesktopWatch::restore_budget();
    watch(
        Phase::Restore,
        session_log_id,
        baseline,
        started,
        deadline,
        recorder,
    )
}

fn watch(
    phase: Phase,
    session_log_id: &str,
    baseline: Baseline,
    started: Instant,
    deadline: Instant,
    recorder: Option<Recorder>,
) -> WatchOutcome {
    let mut watch = ComposedDesktopWatch::new(baseline);
    let mut last = None;
    let outcome = loop {
        let reading = platform::read();
        if let Reading::Sample { sample, .. } = reading {
            last = Some(sample.lit_permille);
        }
        match watch.observe(started.elapsed(), reading) {
            WatchStep::Done(outcome) => break outcome,
            WatchStep::NotifyShell => {
                let notified = platform::notify_shell();
                tracing::warn!(
                    target: DISPLAY,
                    sid = %session_log_id,
                    phase = phase.token(),
                    black_ms = started.elapsed().as_millis() as u64,
                    notified,
                    shell_view = platform::shell_view(),
                    "the session's desktop stayed black after its display change; telling the shell the displays changed"
                );
            }
            WatchStep::RefreshShell => {
                let refreshed = platform::refresh_shell();
                tracing::warn!(
                    target: DISPLAY,
                    sid = %session_log_id,
                    phase = phase.token(),
                    black_ms = started.elapsed().as_millis() as u64,
                    repainted = refreshed.repainted,
                    wallpaper_set_again = refreshed.wallpaper_set_again,
                    shell_view = platform::shell_view(),
                    "the session's desktop is still black after the shell was told the displays changed; repainting the shell's desktop and setting its wallpaper again"
                );
            }
            WatchStep::SampleAgain => {}
        }
        // Never delay the session past its budget for this; the last
        // reading is taken at the deadline.
        let now = Instant::now();
        if now >= deadline {
            break watch.out_of_time();
        }
        std::thread::sleep(SAMPLE_INTERVAL.min(deadline - now));
    };
    report(
        phase,
        session_log_id,
        baseline,
        outcome,
        started.elapsed(),
        last,
        recorder,
    );
    outcome
}

fn report(
    phase: Phase,
    session_log_id: &str,
    baseline: Baseline,
    outcome: WatchOutcome,
    elapsed: Duration,
    lit_permille: Option<u16>,
    recorder: Option<Recorder>,
) {
    let elapsed_ms = elapsed.as_millis() as u64;
    let shell_view = platform::shell_view();
    if outcome.worth_record(baseline) {
        if let Some(recorder) = recorder {
            record(
                &recorder,
                phase,
                baseline,
                outcome,
                elapsed_ms,
                lit_permille,
                shell_view,
            );
        }
    }
    let phase = phase.token();
    let baseline = baseline.token();
    match outcome {
        WatchOutcome::AlreadyDark | WatchOutcome::NoBaseline => tracing::info!(
            target: DISPLAY,
            sid = %session_log_id,
            phase,
            outcome = outcome.token(),
            baseline,
            elapsed_ms,
            lit_permille,
            shell_view,
            "the session's desktop reads black after its display change and was not seen lit before it (a black wallpaper or app); not judged"
        ),
        WatchOutcome::Composed | WatchOutcome::Unreadable | WatchOutcome::OutOfTime => {
            tracing::info!(
                target: DISPLAY,
                sid = %session_log_id,
                phase,
                outcome = outcome.token(),
                baseline,
                elapsed_ms,
                lit_permille,
                shell_view,
                "the session's desktop after its display change"
            )
        }
        WatchOutcome::RecoveredAfterNotify => tracing::error!(
            target: DISPLAY,
            sid = %session_log_id,
            phase,
            outcome = outcome.token(),
            baseline,
            elapsed_ms,
            lit_permille,
            shell_view,
            "the session's desktop was composed black after its display change; it came back once the shell was told the displays changed (#553)"
        ),
        WatchOutcome::RecoveredAfterRefresh => tracing::error!(
            target: DISPLAY,
            sid = %session_log_id,
            phase,
            outcome = outcome.token(),
            baseline,
            elapsed_ms,
            lit_permille,
            shell_view,
            "the session's desktop was composed black after its display change; it came back once the shell repainted its desktop and set its wallpaper again (#553)"
        ),
        WatchOutcome::NotifiedUnconfirmed => tracing::error!(
            target: DISPLAY,
            sid = %session_log_id,
            phase,
            outcome = outcome.token(),
            baseline,
            elapsed_ms,
            lit_permille,
            shell_view,
            "the session's desktop was composed black after its display change; the shell was nudged, and the desktop was not judged again before the session had to go on (#553)"
        ),
        WatchOutcome::StillBlack => tracing::error!(
            target: DISPLAY,
            sid = %session_log_id,
            phase,
            outcome = outcome.token(),
            baseline,
            elapsed_ms,
            lit_permille,
            shell_view,
            "the session's desktop is composed black after its display change, with Explorer running, and neither telling the shell nor repainting it brought it back; restarting explorer.exe in the session brought it back when this was seen (#553)"
        ),
        WatchOutcome::ShellNotRunning => tracing::error!(
            target: DISPLAY,
            sid = %session_log_id,
            phase,
            outcome = outcome.token(),
            baseline,
            elapsed_ms,
            lit_permille,
            shell_view,
            "the session's desktop is composed black after its display change and no shell is running; Windows restarts Explorer itself (#553)"
        ),
    }
}

fn record(
    recorder: &Recorder,
    phase: Phase,
    baseline: Baseline,
    outcome: WatchOutcome,
    elapsed_ms: u64,
    lit_permille: Option<u16>,
    shell_view: &'static str,
) {
    use arcen_telemetry::{FieldValue, LifecycleEventKind, StructuredFields};
    let mut fields = StructuredFields::default();
    let _ = fields.insert("phase", FieldValue::String(phase.token().to_string()));
    let _ = fields.insert("outcome", FieldValue::String(outcome.token().to_string()));
    let _ = fields.insert("baseline", FieldValue::String(baseline.token().to_string()));
    let _ = fields.insert(
        "elapsed_ms",
        FieldValue::Integer(i64::try_from(elapsed_ms).unwrap_or(i64::MAX)),
    );
    if let Some(lit_permille) = lit_permille {
        let _ = fields.insert("lit_permille", FieldValue::Integer(i64::from(lit_permille)));
    }
    let _ = fields.insert("shell_view", FieldValue::String(shell_view.to_string()));
    crate::emit_lifecycle_event(
        &recorder.emitter,
        LifecycleEventKind::ShellDesktopBlack,
        recorder.correlation_id.clone(),
        fields,
    );
}

/// What the second nudge did.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Refreshed {
    repainted: usize,
    wallpaper_set_again: bool,
}

#[cfg(windows)]
mod platform {
    use arcen_outputs::composed_desktop::{sample_bgra, DesktopSample, Reading};
    use windows::core::w;
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT, TRUE, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC,
        GetDeviceCaps, ReleaseDC, SelectObject, SetStretchBltMode, StretchBlt, BITMAPINFO,
        BITMAPINFOHEADER, BITSPIXEL, BI_RGB, COLORONCOLOR, DIB_RGB_COLORS, HDC, HMONITOR, SRCCOPY,
    };
    use windows::Win32::Graphics::Gdi::{
        GetSysColor, RedrawWindow, COLOR_BACKGROUND, HRGN, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME,
        RDW_INVALIDATE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowExW, FindWindowW, GetClassNameW, GetForegroundWindow, GetSystemMetrics,
        IsWindowVisible, SendNotifyMessageW, SystemParametersInfoW, HWND_BROADCAST, SM_CXSCREEN,
        SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        SPIF_SENDCHANGE, SPI_GETDESKWALLPAPER, SPI_SETDESKWALLPAPER,
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WM_DISPLAYCHANGE,
    };

    use arcen_outputs::composed_desktop::{
        ShellBackground, WallpaperPlacement, WallpaperPosition, BLACK_CHANNEL_SUM,
    };

    use super::Refreshed;

    /// The size each monitor is shrunk to before it is judged; the shared
    /// grid reads every pixel of it.
    const SAMPLE_WIDTH: u32 = 192;
    const SAMPLE_HEIGHT: u32 = 108;

    pub(super) fn read() -> Reading {
        // Only the session's own desktop is judged: a secure desktop is not
        // the desktop the display change gave the user, and Windows 11 draws
        // its lock screen (often black) on the session's own `Default`
        // desktop, so a locked session is never judged either.
        if !matches!(crate::capenc::input_desktop_is_default(), Ok(true))
            || crate::windows_session::own_session_locked() != Some(false)
        {
            return Reading::Unreadable;
        }
        let Some(sample) = sample_desktop() else {
            return Reading::Unreadable;
        };
        Reading::Sample {
            sample,
            shell_running: shell_running(),
        }
    }

    /// Every monitor of this desktop, in virtual-screen coordinates.
    fn monitor_rects() -> Vec<RECT> {
        unsafe extern "system" fn collect(
            _monitor: HMONITOR,
            _hdc: HDC,
            rect: *mut RECT,
            data: LPARAM,
        ) -> BOOL {
            // SAFETY: `data` is the address of the Vec passed below, alive for
            // the synchronous enumeration; `rect` is the monitor's rectangle.
            unsafe {
                let list = &mut *(data.0 as *mut Vec<RECT>);
                if let Some(rect) = rect.as_ref() {
                    list.push(*rect);
                }
            }
            TRUE
        }
        let mut rects: Vec<RECT> = Vec::new();
        // SAFETY: the callback only appends to `rects`, which outlives the call.
        let _ = unsafe {
            EnumDisplayMonitors(
                HDC::default(),
                None,
                Some(collect),
                LPARAM(&raw mut rects as isize),
            )
        };
        rects
    }

    /// Each monitor judged on its own, stopping at the first lit one: a
    /// composed desktop costs one monitor's sample. Falls back to the whole
    /// virtual screen when the monitors cannot be listed.
    fn sample_desktop() -> Option<DesktopSample> {
        let mut rects = monitor_rects();
        if rects.is_empty() {
            // SAFETY: plain metric queries.
            let (left, top, width, height) = unsafe {
                (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                    GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN),
                )
            };
            rects.push(RECT {
                left,
                top,
                right: left.saturating_add(width),
                bottom: top.saturating_add(height),
            });
        }
        let mut samples = Vec::with_capacity(rects.len());
        for rect in rects {
            let sample = sample_rect(rect)?;
            if !sample.is_black() {
                return Some(sample);
            }
            samples.push(sample);
        }
        DesktopSample::brightest(samples)
    }

    fn sample_rect(rect: RECT) -> Option<DesktopSample> {
        let (left, top) = (rect.left, rect.top);
        let width = rect.right.saturating_sub(rect.left);
        let height = rect.bottom.saturating_sub(rect.top);
        if width <= 0 || height <= 0 {
            return None;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: SAMPLE_WIDTH as i32,
                // Negative: top-down rows.
                biHeight: -(SAMPLE_HEIGHT as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: the screen DC of this thread's desktop, released below.
        let screen = unsafe { GetDC(HWND::default()) };
        if screen.is_invalid() {
            return None;
        }
        // SAFETY: every GDI object created here is freed before returning;
        // the DIB section holds SAMPLE_WIDTH x SAMPLE_HEIGHT 32-bit pixels
        // for as long as `bitmap` lives.
        unsafe {
            let memory = CreateCompatibleDC(screen);
            let mut bits = std::ptr::null_mut();
            let sample = match CreateDIBSection(memory, &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bitmap) => {
                    let previous = SelectObject(memory, bitmap);
                    SetStretchBltMode(memory, COLORONCOLOR);
                    let copied = StretchBlt(
                        memory,
                        0,
                        0,
                        SAMPLE_WIDTH as i32,
                        SAMPLE_HEIGHT as i32,
                        screen,
                        left,
                        top,
                        width,
                        height,
                        SRCCOPY,
                    )
                    .as_bool();
                    let sample = (copied && !bits.is_null()).then(|| {
                        let length = (SAMPLE_WIDTH * SAMPLE_HEIGHT * 4) as usize;
                        let data = std::slice::from_raw_parts(bits.cast::<u8>(), length);
                        sample_bgra(data, SAMPLE_WIDTH as usize * 4, SAMPLE_WIDTH, SAMPLE_HEIGHT)
                            .ok()
                    });
                    SelectObject(memory, previous);
                    let _ = DeleteObject(bitmap);
                    sample.flatten()
                }
                Err(_) => None,
            };
            let _ = DeleteDC(memory);
            ReleaseDC(HWND::default(), screen);
            sample
        }
    }

    /// Explorer's desktop window or taskbar exists on this desktop.
    fn shell_running() -> bool {
        // SAFETY: window lookups by class name; no handle is kept.
        unsafe {
            FindWindowW(w!("Progman"), None).is_ok_and(|window| !window.is_invalid())
                || FindWindowW(w!("Shell_TrayWnd"), None).is_ok_and(|window| !window.is_invalid())
        }
    }

    /// Posts `WM_DISPLAYCHANGE` with the primary display's size and depth to
    /// every top-level window on this desktop, as Windows does after a mode
    /// set. Never waits on a window that does not answer.
    pub(super) fn notify_shell() -> bool {
        // SAFETY: plain metric and DC queries; the DC is released at once.
        let (bits, width, height) = unsafe {
            let screen = GetDC(HWND::default());
            let bits = if screen.is_invalid() {
                32
            } else {
                let bits = GetDeviceCaps(screen, BITSPIXEL);
                ReleaseDC(HWND::default(), screen);
                bits
            };
            (
                bits,
                GetSystemMetrics(SM_CXSCREEN),
                GetSystemMetrics(SM_CYSCREEN),
            )
        };
        let size = ((height as u32 & 0xffff) << 16) | (width as u32 & 0xffff);
        // SAFETY: a broadcast notification with plain integer parameters.
        unsafe {
            SendNotifyMessageW(
                HWND_BROADCAST,
                WM_DISPLAYCHANGE,
                WPARAM(bits as usize),
                LPARAM(size as isize),
            )
        }
        .is_ok()
    }

    /// The shell's own top-level windows that draw the desktop and the
    /// taskbar: `Progman`, every top-level `WorkerW` (the wallpaper and,
    /// on older builds, the desktop view's host) and the taskbars.
    fn shell_windows() -> Vec<HWND> {
        let mut windows = Vec::new();
        // SAFETY: window lookups by class name; no handle is kept beyond
        // this call's use of it.
        unsafe {
            for class in [w!("Progman"), w!("Shell_TrayWnd")] {
                if let Ok(window) = FindWindowW(class, None) {
                    if !window.is_invalid() {
                        windows.push(window);
                    }
                }
            }
            for class in [w!("WorkerW"), w!("Shell_SecondaryTrayWnd")] {
                let mut after = HWND::default();
                // Bounded: a desktop has a handful of these.
                for _ in 0..64 {
                    match FindWindowExW(HWND::default(), after, class, None) {
                        Ok(window) if !window.is_invalid() => {
                            windows.push(window);
                            after = window;
                        }
                        _ => break,
                    }
                }
            }
        }
        windows
    }

    /// Explorer's desktop view (`SHELLDLL_DefView`), under `Progman` or a
    /// top-level `WorkerW`: `visible`, `hidden`, `missing` (Progman without
    /// it) or `no_progman`.
    pub(super) fn shell_view() -> &'static str {
        // SAFETY: window lookups by class name; no handle is kept.
        unsafe {
            let Ok(progman) = FindWindowW(w!("Progman"), None) else {
                return "no_progman";
            };
            if progman.is_invalid() {
                return "no_progman";
            }
            let mut view = FindWindowExW(progman, HWND::default(), w!("SHELLDLL_DefView"), None)
                .ok()
                .filter(|view| !view.is_invalid());
            if view.is_none() {
                let mut after = HWND::default();
                for _ in 0..64 {
                    match FindWindowExW(HWND::default(), after, w!("WorkerW"), None) {
                        Ok(worker) if !worker.is_invalid() => {
                            if let Ok(found) =
                                FindWindowExW(worker, HWND::default(), w!("SHELLDLL_DefView"), None)
                            {
                                if !found.is_invalid() {
                                    view = Some(found);
                                    break;
                                }
                            }
                            after = worker;
                        }
                        _ => break,
                    }
                }
            }
            match view {
                Some(view) if IsWindowVisible(view).as_bool() => "visible",
                Some(_) => "hidden",
                None => "missing",
            }
        }
    }

    fn class_name(window: HWND) -> String {
        let mut buffer = [0u16; 64];
        // SAFETY: the buffer outlives the call; the length is its size.
        let length = unsafe { GetClassNameW(window, &mut buffer) };
        String::from_utf16_lossy(&buffer[..usize::try_from(length).unwrap_or(0)])
    }

    /// The current wallpaper's path, as `SPI_GETDESKWALLPAPER` gives it:
    /// empty when there is none. `None` when it cannot be read.
    fn wallpaper() -> Option<Vec<u16>> {
        let mut buffer = vec![0u16; 1024];
        // SAFETY: the buffer holds `uiParam` characters and outlives the call.
        unsafe {
            SystemParametersInfoW(
                SPI_GETDESKWALLPAPER,
                buffer.len() as u32,
                Some(buffer.as_mut_ptr().cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        }
        .ok()?;
        let length = buffer.iter().position(|&unit| unit == 0).unwrap_or(0);
        buffer.truncate(length + 1);
        Some(buffer)
    }

    /// What the shell draws with the wallpaper at `path`, judged by the
    /// shared `ShellBackground::of_wallpaper`: where the shell places it
    /// ([`wallpaper_placement`]) and its own pixels where the monitors show
    /// them (shared `WallpaperPlacement::visible_part`: the centred crop of
    /// a filled picture), decoded (Windows Imaging Component) at no more
    /// than the sample grid and sampled with the shared `sample_bgra`. A
    /// placement that is not known is not decoded at all. The pixels are `None` when they cannot be examined
    /// (a missing or unreadable file, a format WIC lacks). `path` is
    /// NUL-terminated.
    fn examine_wallpaper(path: &[u16]) -> ShellBackground {
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

        // SAFETY: COM for this thread for the read only; balanced below
        // when it succeeded. A thread already in another apartment keeps
        // it (WIC's objects and the shell's wallpaper object work in
        // either).
        let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        // Every COM object is released inside, before COM is uninitialized.
        let placement = wallpaper_placement();
        let background = if placement == WallpaperPlacement::Unknown {
            ShellBackground::Unknown
        } else {
            ShellBackground::of_wallpaper(
                wallpaper_at_grid(path, placement).ok().flatten(),
                placement,
            )
        };
        if initialized {
            // SAFETY: balances the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
        background
    }

    /// Whether a `COLORREF` is lit ([`BLACK_CHANNEL_SUM`]).
    fn colour_lit(colour: u32) -> bool {
        let sum = (colour & 0xff) + ((colour >> 8) & 0xff) + ((colour >> 16) & 0xff);
        sum > u32::from(BLACK_CHANNEL_SUM)
    }

    /// Where the shell places its wallpaper (`IDesktopWallpaper`): its
    /// position, whether every monitor on the desktop shows the same
    /// picture, the monitors' sizes (which part of a filled picture shows),
    /// and whether the background colour around a fitted or centred one is
    /// lit. Unknown when the shell does not answer.
    fn wallpaper_placement() -> WallpaperPlacement {
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
        use windows::Win32::UI::Shell::{
            DesktopWallpaper, IDesktopWallpaper, DWPOS_CENTER, DWPOS_FILL, DWPOS_FIT, DWPOS_SPAN,
            DWPOS_STRETCH, DWPOS_TILE,
        };

        // SAFETY: COM is initialized on this thread by the caller; every
        // string the shell returns is freed in `one_picture`.
        unsafe {
            let Ok(wallpaper) =
                CoCreateInstance::<_, IDesktopWallpaper>(&DesktopWallpaper, None, CLSCTX_ALL)
            else {
                return WallpaperPlacement::Unknown;
            };
            let position = match wallpaper.GetPosition() {
                Ok(DWPOS_CENTER) => Some(WallpaperPosition::Center),
                Ok(DWPOS_TILE) => Some(WallpaperPosition::Tile),
                Ok(DWPOS_STRETCH) => Some(WallpaperPosition::Stretch),
                Ok(DWPOS_FIT) => Some(WallpaperPosition::Fit),
                Ok(DWPOS_FILL) => Some(WallpaperPosition::Fill),
                Ok(DWPOS_SPAN) => Some(WallpaperPosition::Span),
                _ => None,
            };
            let background_lit = wallpaper
                .GetBackgroundColor()
                .is_ok_and(|colour| colour_lit(colour.0));
            let mut monitors = Vec::new();
            let one_picture = one_picture(&wallpaper, &mut monitors);
            WallpaperPlacement::of(position, one_picture, background_lit, &monitors)
        }
    }

    /// Whether every monitor on the desktop shows the same wallpaper
    /// picture; the size of each monitor on the desktop goes to `monitors`.
    /// A monitor the shell knows but that is not on the desktop draws
    /// nothing and is passed over.
    ///
    /// # Safety
    ///
    /// COM is initialized on this thread.
    unsafe fn one_picture(
        wallpaper: &windows::Win32::UI::Shell::IDesktopWallpaper,
        monitors: &mut Vec<(u32, u32)>,
    ) -> bool {
        use windows::core::{PCWSTR, PWSTR};
        use windows::Win32::System::Com::CoTaskMemFree;

        /// Takes a string the shell allocated, and frees it.
        unsafe fn taken(text: PWSTR) -> String {
            let owned = text.to_string().unwrap_or_default().to_lowercase();
            CoTaskMemFree(Some(text.0.cast_const().cast()));
            owned
        }

        let Ok(count) = wallpaper.GetMonitorDevicePathCount() else {
            return false;
        };
        let mut shown: Option<String> = None;
        for index in 0..count {
            let Ok(monitor) = wallpaper.GetMonitorDevicePathAt(index) else {
                return false;
            };
            let id = PCWSTR(monitor.0.cast_const());
            let size = wallpaper
                .GetMonitorRECT(id)
                .ok()
                .filter(|rect| rect.right > rect.left && rect.bottom > rect.top)
                .and_then(|rect| {
                    Some((
                        u32::try_from(rect.right - rect.left).ok()?,
                        u32::try_from(rect.bottom - rect.top).ok()?,
                    ))
                });
            if let Some(size) = size {
                monitors.push(size);
            }
            let picture = size.map(|_| wallpaper.GetWallpaper(id));
            drop(taken(monitor));
            let picture = match picture {
                None => continue,
                Some(Ok(picture)) => taken(picture),
                Some(Err(_)) => return false,
            };
            match &shown {
                None => shown = Some(picture),
                Some(first) if *first == picture => {}
                Some(_) => return false,
            }
        }
        shown.is_some()
    }

    /// The wallpaper's pixels where the monitors show them, placed as
    /// `placement` says: the visible part is clipped out before it is
    /// scaled to the grid, so a cropped-away border never decides.
    fn wallpaper_at_grid(
        path: &[u16],
        placement: WallpaperPlacement,
    ) -> windows::core::Result<Option<DesktopSample>> {
        use arcen_outputs::composed_desktop::SAMPLE_GRID;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::GENERIC_READ;
        use windows::Win32::Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICImagingFactory, IWICPalette,
            WICBitmapDitherTypeNone, WICBitmapInterpolationModeNearestNeighbor,
            WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand, WICRect,
        };
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

        // SAFETY: `path` is NUL-terminated and outlives every call; the
        // pixel buffer holds `stride` bytes for each of `height` rows.
        unsafe {
            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let decoder = factory.CreateDecoderFromFilename(
                PCWSTR(path.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )?;
            let frame = decoder.GetFrame(0)?;
            let (mut width, mut height) = (0_u32, 0_u32);
            frame.GetSize(&mut width, &mut height)?;
            let Some(visible) = placement.visible_part(width, height) else {
                return Ok(None);
            };
            let (Ok(x), Ok(y), Ok(clip_width), Ok(clip_height)) = (
                i32::try_from(visible.x),
                i32::try_from(visible.y),
                i32::try_from(visible.width),
                i32::try_from(visible.height),
            ) else {
                return Ok(None);
            };
            let clipper = factory.CreateBitmapClipper()?;
            clipper.Initialize(
                &frame,
                &WICRect {
                    X: x,
                    Y: y,
                    Width: clip_width,
                    Height: clip_height,
                },
            )?;
            let (width, height) = (
                visible.width.min(SAMPLE_GRID.0),
                visible.height.min(SAMPLE_GRID.1),
            );
            let scaler = factory.CreateBitmapScaler()?;
            scaler.Initialize(
                &clipper,
                width,
                height,
                WICBitmapInterpolationModeNearestNeighbor,
            )?;
            let converter = factory.CreateFormatConverter()?;
            converter.Initialize(
                &scaler,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapDitherTypeNone,
                None::<&IWICPalette>,
                0.0,
                WICBitmapPaletteTypeCustom,
            )?;
            let stride = width * 4;
            let mut pixels = vec![0_u8; stride as usize * height as usize];
            converter.CopyPixels(std::ptr::null(), stride, &mut pixels)?;
            Ok(sample_bgra(&pixels, stride as usize, width, height).ok())
        }
    }

    /// What the shell is set to draw where nothing covers it. Only the
    /// shell itself (its desktop or a taskbar) or no window may have the
    /// foreground: an application there may cover the whole desktop.
    pub(super) fn shell_background() -> ShellBackground {
        // SAFETY: a plain foreground query; the handle is only read.
        let foreground = unsafe { GetForegroundWindow() };
        if !foreground.is_invalid() {
            let class = class_name(foreground);
            if !matches!(
                class.as_str(),
                "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
            ) {
                return ShellBackground::Unknown;
            }
        }
        match wallpaper() {
            None => ShellBackground::Unknown,
            // A path alone proves nothing: the picture may be black by
            // choice, or leave a black background showing. Only its own
            // pixels where it covers the desktop do (shared `of_wallpaper`).
            Some(path) if path.len() > 1 => examine_wallpaper(&path),
            Some(_) => {
                // SAFETY: a plain system colour query.
                if colour_lit(unsafe { GetSysColor(COLOR_BACKGROUND) }) {
                    ShellBackground::Lit
                } else {
                    ShellBackground::Black
                }
            }
        }
    }

    /// The second nudge: repaint the shell's desktop and taskbar windows
    /// (`RedrawWindow` with `RDW_ERASE`, which makes a window repaint its
    /// background) and set the current wallpaper again for this session
    /// only, which broadcasts `WM_SETTINGCHANGE` (`SPIF_SENDCHANGE`); the
    /// user's profile is never written (no `SPIF_UPDATEINIFILE`).
    pub(super) fn refresh_shell() -> Refreshed {
        let mut refreshed = Refreshed::default();
        for window in shell_windows() {
            // SAFETY: a repaint request on a live top-level window.
            let repainted = unsafe {
                RedrawWindow(
                    window,
                    None,
                    HRGN::default(),
                    RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN,
                )
            };
            if repainted.as_bool() {
                refreshed.repainted += 1;
            }
        }
        if let Some(mut path) = wallpaper() {
            // SAFETY: `path` is NUL-terminated and outlives the call.
            refreshed.wallpaper_set_again = unsafe {
                SystemParametersInfoW(
                    SPI_SETDESKWALLPAPER,
                    0,
                    Some(path.as_mut_ptr().cast()),
                    SPIF_SENDCHANGE,
                )
            }
            .is_ok();
        }
        refreshed
    }
}

#[cfg(not(windows))]
mod platform {
    use arcen_outputs::composed_desktop::{Reading, ShellBackground};

    use super::Refreshed;

    pub(super) fn read() -> Reading {
        Reading::Unreadable
    }

    pub(super) fn notify_shell() -> bool {
        false
    }

    pub(super) fn shell_view() -> &'static str {
        "unknown"
    }

    pub(super) fn shell_background() -> ShellBackground {
        ShellBackground::Unknown
    }

    pub(super) fn refresh_shell() -> Refreshed {
        Refreshed::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A restore never waits on the wallpaper: the desktop is sampled just
    /// before it, what the shell is set to draw (a file opened and decoded)
    /// only after it, and not at all when it failed (#553).
    #[test]
    fn a_restore_reads_the_wallpaper_only_after_the_displays_are_back() {
        use arcen_outputs::composed_desktop::ShellBackground;
        use std::cell::RefCell;
        let steps = RefCell::new(Vec::new());
        let restored = around_restore(
            || {
                steps.borrow_mut().push("sample");
                Reading::Unreadable
            },
            || {
                steps.borrow_mut().push("restore");
                Ok::<_, String>(())
            },
            || {
                steps.borrow_mut().push("wallpaper");
                ShellBackground::Unknown
            },
        );
        assert_eq!(restored, Ok(((), Baseline::Unknown)));
        assert_eq!(*steps.borrow(), ["sample", "restore", "wallpaper"]);

        steps.borrow_mut().clear();
        let failed = around_restore(
            || {
                steps.borrow_mut().push("sample");
                Reading::Unreadable
            },
            || {
                steps.borrow_mut().push("restore");
                Err::<(), _>("refused".to_string())
            },
            || {
                steps.borrow_mut().push("wallpaper");
                ShellBackground::Unknown
            },
        );
        assert_eq!(failed, Err("refused".to_string()));
        assert_eq!(*steps.borrow(), ["sample", "restore"]);
    }

    #[tokio::test]
    async fn a_baseline_read_that_never_finishes_holds_no_setup() {
        // The reading thread is stuck in GDI: its answer never comes.
        let (_stuck, read) = tokio::sync::oneshot::channel();
        let mut pending = PendingBaseline::Reading(read);
        let started = Instant::now();
        let baseline = tokio::time::timeout(
            Duration::from_secs(5),
            pending.settle_within(Duration::from_millis(50)),
        )
        .await
        .expect("the wait for the baseline is bounded");
        assert_eq!(baseline, Baseline::Unknown);
        assert!(started.elapsed() < Duration::from_secs(2));
        // Settled for good: the second wait does not wait again.
        assert_eq!(pending.settle().await, Baseline::Unknown);
    }
}
