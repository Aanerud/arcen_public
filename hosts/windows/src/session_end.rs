// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The session agent's one `SESSION_END`, including when Windows ends the
//! session under a live Deck: its user signs out, or Windows restarts or
//! shuts down.
//!
//! Windows ends the agent's process as it signs the session out. A process
//! that loads user32 hears of that only through a top-level window's
//! `WM_QUERYENDSESSION`/`WM_ENDSESSION` (its console control handler is not
//! called), so the agent keeps a hidden window for that alone. On
//! `WM_ENDSESSION` it writes the session's end at once, with the frames
//! counted so far, and flushes the log before returning, after which
//! Windows ends the process. Whichever of that and the ordinary end comes
//! first writes the record (the shared `SessionTally`).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Instant;

use arcen_session::host_shutdown::{SessionEndedBy, SessionTally, SessionTotals};
use arcen_telemetry::{
    CorrelationId, FieldValue, HealthState, LifecycleEventKind, SessionSummary, StructuredFields,
};

use crate::logging::{LogController, SESSION};
use crate::LifecycleEmitter;

struct LiveSession {
    emitter: LifecycleEmitter,
    log_controller: LogController,
    user: String,
    peer: String,
    started_at: Instant,
    attachment: Mutex<CorrelationId>,
    tally: Mutex<SessionTally>,
}

static LIVE: OnceLock<LiveSession> = OnceLock::new();

/// The agent's session summary (#467), which every end record carries:
/// the Deck, the monitors, and the worst health, noted as they become
/// known; committed-text and Caps Lock noted on the input path without a
/// lock.
static SUMMARY: Mutex<Option<SessionSummary>> = Mutex::new(None);
static TEXT_COMMITS: AtomicU64 = AtomicU64::new(0);
static CAPS_LOCK_USED: AtomicBool = AtomicBool::new(false);

fn update_summary(update: impl FnOnce(&mut SessionSummary)) {
    update(
        SUMMARY
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(SessionSummary::default),
    );
}

/// The Deck's build identity (product and release) from its `client_hello`.
pub(crate) fn note_deck(product: Option<&str>, version: Option<&str>) {
    update_summary(|summary| {
        *summary = std::mem::take(summary).with_deck(product, version);
    });
}

/// Monitors the Deck's sign-in asked for.
pub(crate) fn note_monitors_requested(requested: u32) {
    update_summary(|summary| summary.monitors_requested = Some(requested));
}

/// Monitors the session streams.
pub(crate) fn note_monitors_served(served: u32) {
    update_summary(|summary| summary.monitors_served = Some(served));
}

/// The worst health the session committed so far.
pub(crate) fn note_worst_health(worst: Option<(HealthState, Option<&'static str>)>) {
    if worst.is_some() {
        update_summary(|summary| {
            if summary
                .worst_health
                .is_none_or(|(current, _)| worst.is_some_and(|(state, _)| state > current))
            {
                summary.worst_health = worst;
            }
        });
    }
}

/// One committed-text message arrived (counted; its text never kept).
pub(crate) fn note_text_commit() {
    TEXT_COMMITS.fetch_add(1, Ordering::Relaxed);
}

/// A key event's reported Caps Lock state.
pub(crate) fn note_caps_lock(caps_lock_on: Option<bool>) {
    if caps_lock_on == Some(true) {
        CAPS_LOCK_USED.store(true, Ordering::Relaxed);
    }
}

/// The session summary as it stands, for an end record.
pub(crate) fn summary() -> SessionSummary {
    let mut summary = SUMMARY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .unwrap_or_default();
    summary.text_commits = Some(TEXT_COMMITS.load(Ordering::Relaxed));
    summary.caps_lock_used = Some(CAPS_LOCK_USED.load(Ordering::Relaxed));
    summary
}

/// The agent's session began streaming: from now on its end is recorded
/// even if Windows ends the session.
pub(crate) fn begin(
    emitter: LifecycleEmitter,
    log_controller: LogController,
    session_log_id: CorrelationId,
    user: &str,
    peer: &str,
    started_at: Instant,
) {
    let live = LiveSession {
        emitter,
        log_controller,
        user: user.to_owned(),
        peer: peer.to_owned(),
        started_at,
        attachment: Mutex::new(session_log_id),
        tally: Mutex::new(SessionTally::default()),
    };
    if LIVE.set(live).is_ok() {
        watch_for_session_end();
    }
}

/// A resumed attachment's log id, which the end record carries.
pub(crate) fn set_attachment(session_log_id: CorrelationId) {
    if let Some(live) = LIVE.get() {
        *live
            .attachment
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = session_log_id;
    }
}

/// What the current attachment has sent and dropped so far.
pub(crate) fn observe_attachment(frames_sent: u64, frames_dropped: u64) {
    if let Some(live) = LIVE.get() {
        tally(live).observe_attachment(frames_sent, frames_dropped);
    }
}

/// The current attachment ended having sent and dropped these.
pub(crate) fn close_attachment(frames_sent: u64, frames_dropped: u64) {
    if let Some(live) = LIVE.get() {
        tally(live).close_attachment(frames_sent, frames_dropped);
    }
}

/// The totals for the ordinary end record, or `None` when the end was
/// already recorded (or no session began).
pub(crate) fn end() -> Option<SessionTotals> {
    LIVE.get().and_then(|live| tally(live).end())
}

fn tally(live: &LiveSession) -> std::sync::MutexGuard<'_, SessionTally> {
    live.tally.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The one-shot notice that the user is signing out, which the agent's writer
/// takes before anything else it has queued, and answers once it is written.
#[derive(Default)]
pub(crate) struct SignOutSlot {
    ack: Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
    wake: tokio::sync::Notify,
}

impl SignOutSlot {
    /// Whether a notice is posted and not yet taken by the writer.
    #[cfg(test)]
    pub(crate) fn is_posted(&self) -> bool {
        self.ack
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Waits for the notice and hands back its acknowledgement.
    pub(crate) async fn next(&self) -> Option<std::sync::mpsc::SyncSender<()>> {
        self.wake.notified().await;
        self.ack
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

/// The attachment in flight's slot; it dies with the writer that owns it.
static NOTICE_SLOT: Mutex<std::sync::Weak<SignOutSlot>> = Mutex::new(std::sync::Weak::new());

pub(crate) fn tell_broker_on_sign_out(slot: &std::sync::Arc<SignOutSlot>) {
    *NOTICE_SLOT.lock().unwrap_or_else(PoisonError::into_inner) = std::sync::Arc::downgrade(slot);
}

/// All the time the notice has, from handing it over to its being written;
/// Windows lets a handler seconds, a sign-out is never held longer than this.
const NOTICE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(1);

/// Hands the notice to the writer and waits for it to be written, up to
/// `deadline`; a writer that is gone answers at once.
pub(crate) fn send_notice(
    slot: &std::sync::Weak<SignOutSlot>,
    deadline: std::time::Duration,
) -> bool {
    let (ack, done) = std::sync::mpsc::sync_channel(1);
    let Some(slot) = slot.upgrade() else {
        return false;
    };
    *slot.ack.lock().unwrap_or_else(PoisonError::into_inner) = Some(ack);
    slot.wake.notify_one();
    drop(slot);
    done.recv_timeout(deadline).is_ok()
}

fn tell_broker() {
    let slot = NOTICE_SLOT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let started = Instant::now();
    if send_notice(&slot, NOTICE_DEADLINE) {
        tracing::info!(target: SESSION, elapsed_ms = started.elapsed().as_millis() as u64, "sign-out notice write acknowledged");
    } else {
        tracing::warn!(target: SESSION, "sign-out notice not acknowledged by deadline; the write may still complete, otherwise the broker falls back to the session ending");
    }
}

/// Windows is ending the session: write its end now.
fn record_ended_by(by: SessionEndedBy) {
    let Some(live) = LIVE.get() else {
        return;
    };
    let Some(totals) = tally(live).end() else {
        return;
    };
    let duration_ms = i64::try_from(live.started_at.elapsed().as_millis()).unwrap_or(i64::MAX);
    let attachment = live
        .attachment
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    tracing::info!(
        target: SESSION,
        reason_class = by.reason_class(),
        frames_sent = totals.frames_sent,
        "Windows is ending the session; its end is recorded now"
    );
    crate::emit_lifecycle_event_with_context(
        &live.emitter,
        LifecycleEventKind::SessionEnd,
        attachment,
        session_end_fields(by, duration_ms, totals),
        Some(live.user.clone()),
        crate::session::local_hostname(),
        Some(live.peer.clone()),
        None,
    );
    if let Err(error) = live.log_controller.flush_log() {
        eprintln!("session end flush failed: {error}");
    }
}

fn session_end_fields(
    by: SessionEndedBy,
    duration_ms: i64,
    totals: SessionTotals,
) -> StructuredFields {
    let mut fields = StructuredFields::default();
    let _ = fields.insert(
        "reason_class",
        FieldValue::String(by.reason_class().to_string()),
    );
    let _ = fields.insert("duration_ms", FieldValue::Integer(duration_ms));
    let _ = fields.insert(
        "frames_sent",
        FieldValue::Integer(i64::try_from(totals.frames_sent).unwrap_or(i64::MAX)),
    );
    let _ = fields.insert(
        "frames_dropped",
        FieldValue::Integer(i64::try_from(totals.frames_dropped).unwrap_or(i64::MAX)),
    );
    summary().insert_into(&mut fields);
    fields
}

/// How Windows is ending the session, from `WM_ENDSESSION`'s `lParam`;
/// `None` when it is not: Restart Manager closing the agent's process so an
/// installer can replace a file it holds (`ENDSESSION_CLOSEAPP`).
const fn ended_by(lparam: u32) -> Option<SessionEndedBy> {
    const ENDSESSION_CLOSEAPP: u32 = 0x0000_0001;
    const ENDSESSION_LOGOFF: u32 = 0x8000_0000;
    if lparam & ENDSESSION_CLOSEAPP != 0 {
        None
    } else if lparam & ENDSESSION_LOGOFF != 0 {
        Some(SessionEndedBy::SignOut)
    } else {
        Some(SessionEndedBy::HostShutdown)
    }
}

/// How the session is ending, for a `WM_ENDSESSION` whose `wParam` says it is
/// (`ending`): a cancelled end is not one.
const fn ending_by(ending: bool, lparam: u32) -> Option<SessionEndedBy> {
    if ending {
        ended_by(lparam)
    } else {
        None
    }
}

#[cfg(windows)]
fn watch_for_session_end() {
    let spawned = std::thread::Builder::new()
        .name("session-end-watch".to_string())
        .spawn(|| {
            if let Err(error) = run_watch_window() {
                tracing::warn!(
                    target: SESSION,
                    %error,
                    "the session's end cannot be watched; a sign-out or restart leaves no end record"
                );
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(target: SESSION, %error, "the session-end watch did not start");
    }
}

#[cfg(not(windows))]
fn watch_for_session_end() {}

#[cfg(windows)]
fn run_watch_window() -> Result<(), String> {
    use windows::core::w;
    use windows::Win32::Foundation::HINSTANCE;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, GetMessageW, RegisterClassW, TranslateMessage, MSG,
        WINDOW_EX_STYLE, WNDCLASSW, WS_OVERLAPPED,
    };

    // SAFETY: None requests the current process module.
    let module =
        unsafe { GetModuleHandleW(None) }.map_err(|error| format!("module lookup: {error}"))?;
    let instance = HINSTANCE(module.0);
    let class = WNDCLASSW {
        lpfnWndProc: Some(watch_window_proc),
        hInstance: instance,
        lpszClassName: w!("ArcenSessionEndWatch"),
        ..Default::default()
    };
    // SAFETY: class points to static names and a valid callback.
    if unsafe { RegisterClassW(&raw const class) } == 0 {
        return Err(format!(
            "RegisterClassW: {}",
            std::io::Error::last_os_error()
        ));
    }
    // A hidden top-level window: a message-only window is not told the
    // session is ending.
    // SAFETY: the class and instance are valid; no application pointer is
    // passed.
    let _window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("ArcenSessionEndWatch"),
            w!("Arcen session end"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            instance,
            None,
        )
    }
    .map_err(|error| format!("CreateWindowExW: {error}"))?;
    let mut message = MSG::default();
    // SAFETY: message is a live MSG owned by this thread, which owns the
    // window whose messages it dispatches.
    unsafe {
        while GetMessageW(&raw mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&raw const message);
            DispatchMessageW(&raw const message);
        }
    }
    Ok(())
}

#[cfg(windows)]
unsafe extern "system" fn watch_window_proc(
    hwnd: windows::Win32::Foundation::HWND,
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, WM_ENDSESSION, WM_QUERYENDSESSION,
    };

    match message {
        // Never stand in the way of a sign-out or restart.
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let flags = lparam.0 as u32;
                if let Some(by) = ending_by(wparam.0 != 0, flags) {
                    let _ = std::panic::catch_unwind(|| record_ended_by(by));
                    if by == SessionEndedBy::SignOut {
                        let _ = std::panic::catch_unwind(tell_broker);
                    }
                }
            }
            LRESULT(0)
        }
        // SAFETY: forwarded unchanged from the system's call.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sign_out_and_a_restart_are_told_apart() {
        assert_eq!(ended_by(0x8000_0000), Some(SessionEndedBy::SignOut));
        assert_eq!(ended_by(0), Some(SessionEndedBy::HostShutdown));
        // ENDSESSION_CRITICAL alone: a forced shutdown.
        assert_eq!(ended_by(0x4000_0000), Some(SessionEndedBy::HostShutdown));
    }

    #[test]
    fn a_cancelled_end_session_is_never_a_sign_out() {
        assert_eq!(ending_by(false, 0x8000_0000), None);
        assert_eq!(ending_by(true, 0x8000_0000), Some(SessionEndedBy::SignOut));
    }

    #[test]
    fn an_installer_closing_the_agent_does_not_end_the_session() {
        assert_eq!(ended_by(0x0000_0001), None);
        assert_eq!(ended_by(0x8000_0001), None);
    }

    #[test]
    fn the_end_record_has_the_session_end_schema() {
        let fields = session_end_fields(
            SessionEndedBy::HostShutdown,
            1_200,
            SessionTotals {
                frames_sent: 36,
                frames_dropped: 1,
            },
        );
        assert!(arcen_telemetry::ValidatedLifecycleEvent::new(
            LifecycleEventKind::SessionEnd,
            CorrelationId::from_uuid_v4_bytes([7; 16]),
            fields,
        )
        .is_ok());
    }

    #[test]
    fn the_end_record_carries_the_session_summary() {
        note_deck(Some("arcen-deck-macos"), Some("0.22.3"));
        note_monitors_requested(2);
        note_monitors_served(2);
        note_text_commit();
        note_caps_lock(Some(true));
        note_worst_health(Some((HealthState::Degraded, Some("fps"))));
        note_worst_health(Some((HealthState::Ok, None)));
        let fields = session_end_fields(
            SessionEndedBy::HostShutdown,
            1_200,
            SessionTotals {
                frames_sent: 36,
                frames_dropped: 1,
            },
        );
        let map = fields.as_map();
        assert_eq!(
            map.get("deck"),
            Some(&FieldValue::String("macos/0.22.3".to_owned()))
        );
        assert_eq!(map.get("monitors_requested"), Some(&FieldValue::Integer(2)));
        assert_eq!(map.get("caps_lock_used"), Some(&FieldValue::Boolean(true)));
        assert_eq!(
            map.get("worst_health_cause"),
            Some(&FieldValue::String("fps".to_owned()))
        );
        assert!(arcen_telemetry::ValidatedLifecycleEvent::new(
            LifecycleEventKind::SessionEnd,
            CorrelationId::from_uuid_v4_bytes([7; 16]),
            fields,
        )
        .is_ok());
    }
}
