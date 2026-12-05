// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The session's composed desktop after a display change (#553): the
//! Windows adapter for `arcen_outputs::composed_desktop`.
//!
//! The agent samples each monitor of its own desktop through GDI just
//! before it changes the session's displays ([`PendingBaseline`], read
//! before an earlier session's journal is replayed too) and again once they
//! are set, before capture starts. The desktop reads black only when every
//! monitor does. A desktop that was lit before and stays black after, while
//! Explorer runs, is logged as an error, which the field log keeps, and
//! Explorer and every other top-level window are told the displays changed
//! (`WM_DISPLAYCHANGE`, as Windows sends after a mode set). A working
//! desktop, or one that was already black before the change, costs one
//! sample on each side.

use std::time::{Duration, Instant};

use arcen_outputs::composed_desktop::{
    Baseline, ComposedDesktopWatch, Reading, WatchOutcome, WatchStep, SAMPLE_INTERVAL,
};

use crate::logging::DISPLAY;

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
                let _ = done.send(Baseline::from_reading(platform::read()));
            });
        Self::Reading(read)
    }

    /// Waits for the read; a read that never finished is no baseline.
    pub(crate) async fn settle(&mut self) -> Baseline {
        let baseline = match self {
            Self::Read(baseline) => return *baseline,
            Self::Reading(read) => read.await.unwrap_or(Baseline::Unknown),
        };
        *self = Self::Read(baseline);
        baseline
    }
}

/// Watches the desktop after the session's display change, within the
/// agent's setup budget. Blocking: run it on a thread of its own.
pub(crate) fn watch_after_display_change(session_log_id: &str, baseline: Baseline) -> WatchOutcome {
    let started = Instant::now();
    let deadline =
        crate::session::AGENT_SETUP.wait_deadline(started, ComposedDesktopWatch::budget());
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
                    black_ms = started.elapsed().as_millis() as u64,
                    notified,
                    "the session's desktop stayed black after its display change; telling the shell the displays changed"
                );
            }
            WatchStep::SampleAgain => {}
        }
        // Never delay the session past its setup budget for this; the last
        // reading is taken at the deadline.
        let now = Instant::now();
        if now >= deadline {
            break watch.out_of_time();
        }
        std::thread::sleep(SAMPLE_INTERVAL.min(deadline - now));
    };
    report(session_log_id, baseline, outcome, started.elapsed(), last);
    outcome
}

fn report(
    session_log_id: &str,
    baseline: Baseline,
    outcome: WatchOutcome,
    elapsed: Duration,
    lit_permille: Option<u16>,
) {
    let elapsed_ms = elapsed.as_millis() as u64;
    let baseline = match baseline {
        Baseline::Lit => "lit",
        Baseline::Dark => "dark",
        Baseline::Unknown => "unknown",
    };
    match outcome {
        WatchOutcome::AlreadyDark | WatchOutcome::NoBaseline => tracing::info!(
            target: DISPLAY,
            sid = %session_log_id,
            outcome = outcome.token(),
            baseline,
            elapsed_ms,
            lit_permille,
            "the session's desktop reads black after its display change and was not seen lit before it (a black wallpaper or app); not judged"
        ),
        WatchOutcome::Composed | WatchOutcome::Unreadable | WatchOutcome::OutOfTime => {
            tracing::info!(
                target: DISPLAY,
                sid = %session_log_id,
                outcome = outcome.token(),
                baseline,
                elapsed_ms,
                lit_permille,
                "the session's desktop after its display change"
            )
        }
        WatchOutcome::RecoveredAfterNotify => tracing::error!(
            target: DISPLAY,
            sid = %session_log_id,
            outcome = outcome.token(),
            baseline,
            elapsed_ms,
            lit_permille,
            "the session's desktop was composed black after its display change; it came back once the shell was told the displays changed (#553)"
        ),
        WatchOutcome::NotifiedUnconfirmed => tracing::error!(
            target: DISPLAY,
            sid = %session_log_id,
            outcome = outcome.token(),
            baseline,
            elapsed_ms,
            lit_permille,
            "the session's desktop was composed black after its display change; the shell was told the displays changed, and the desktop was not judged again before capture had to start (#553)"
        ),
        WatchOutcome::StillBlack => tracing::error!(
            target: DISPLAY,
            sid = %session_log_id,
            outcome = outcome.token(),
            baseline,
            elapsed_ms,
            lit_permille,
            "the session's desktop is composed black after its display change, with Explorer running, and telling the shell did not bring it back; restarting explorer.exe in the session brought it back when this was seen (#553)"
        ),
        WatchOutcome::ShellNotRunning => tracing::error!(
            target: DISPLAY,
            sid = %session_log_id,
            outcome = outcome.token(),
            baseline,
            elapsed_ms,
            lit_permille,
            "the session's desktop is composed black after its display change and no shell is running; Windows restarts Explorer itself (#553)"
        ),
    }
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
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetSystemMetrics, SendNotifyMessageW, HWND_BROADCAST, SM_CXSCREEN,
        SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        WM_DISPLAYCHANGE,
    };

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
}

#[cfg(not(windows))]
mod platform {
    use arcen_outputs::composed_desktop::Reading;

    pub(super) fn read() -> Reading {
        Reading::Unreadable
    }

    pub(super) fn notify_shell() -> bool {
        false
    }
}
