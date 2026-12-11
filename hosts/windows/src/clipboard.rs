// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! User-session Win32 clipboard adapter and bounded transport queues.

use arcen_media::clipboard::check::WithDib;
use arcen_media::clipboard::latest::LatestClipboard;
use arcen_media::clipboard::relay::admit_size;
use arcen_media::clipboard::{
    ClipboardFlow, ClipboardKind, EchoMarker, EchoSuppressor, EchoToken, RepeatedCopyFilter,
    MAX_DECODED_IMAGE_BYTES,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::clipboard_queue::{
    admit_native_read, host_dib_png, host_text_read_bound, NativeReadRefusal,
};
pub use crate::clipboard_queue::{
    host_text_item, negotiate, policy_message, ClipboardItem, ClipboardNegotiation,
    ClipboardWriterQueue,
};

const CF_UNICODETEXT_VALUE: u32 = 13;
const CF_DIBV5_VALUE: u32 = 17;
const WM_ARCEN_CLIPBOARD_WAKE: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 0x431;
const WM_ARCEN_CLIPBOARD_STOP: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 0x432;
const OPEN_RETRY_DELAYS_MS: [u64; 8] = [5, 10, 20, 40, 80, 80, 80, 80];

struct ThreadState {
    negotiation: ClipboardNegotiation,
    outbound: Arc<ClipboardWriterQueue>,
    /// The newest Deck item waiting for injection, checked and with its
    /// image's `CF_DIBV5` already made on the session's clipboard checker;
    /// its high-water mark survives the take, so an older item is refused
    /// after a newer one.
    inbound: Mutex<LatestClipboard<WithDib<ClipboardItem>>>,
    hwnd: AtomicPtr<std::ffi::c_void>,
    marker_format: AtomicU32,
    next_sequence: AtomicU64,
    last_native_sequence: AtomicU32,
    thread_id: AtomicU32,
    wake_pending: AtomicBool,
    stopping: AtomicBool,
    suppressor: Mutex<EchoSuppressor>,
    /// One local copy can raise two updates (OLE set, then flush).
    repeats: Mutex<RepeatedCopyFilter>,
}

impl ThreadState {
    fn next_sequence(&self) -> Option<u64> {
        // Not `fetch_update` (deprecated by Rust 1.99) nor `try_update`
        // (stable only from 1.95, above the MSRV).
        let mut current = self.next_sequence.load(Ordering::Acquire);
        loop {
            let next = current.checked_add(1)?;
            match self.next_sequence.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(previous) => return (previous != 0).then_some(previous),
                Err(actual) => current = actual,
            }
        }
    }

    fn replace_inbound(&self, prepared: WithDib<ClipboardItem>) -> bool {
        self.inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .offer(prepared.item().sequence(), prepared)
    }
}

static WINDOWS: OnceLock<Mutex<HashMap<usize, Weak<ThreadState>>>> = OnceLock::new();

fn windows() -> &'static Mutex<HashMap<usize, Weak<ThreadState>>> {
    WINDOWS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Dedicated user-session clipboard listener thread.
pub struct WindowsClipboardRuntime {
    state: Arc<ThreadState>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WindowsClipboardRuntime {
    pub fn start(
        negotiation: ClipboardNegotiation,
        outbound: Arc<ClipboardWriterQueue>,
    ) -> Result<Self, String> {
        let mut token = [0u8; 16];
        getrandom::getrandom(&mut token)
            .map_err(|error| format!("clipboard origin randomness: {error}"))?;
        let state = Arc::new(ThreadState {
            negotiation,
            outbound,
            inbound: Mutex::new(LatestClipboard::new()),
            hwnd: AtomicPtr::new(std::ptr::null_mut()),
            marker_format: AtomicU32::new(0),
            next_sequence: AtomicU64::new(1),
            last_native_sequence: AtomicU32::new(0),
            thread_id: AtomicU32::new(0),
            wake_pending: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            suppressor: Mutex::new(EchoSuppressor::new(EchoToken(token))),
            repeats: Mutex::new(RepeatedCopyFilter::new()),
        });
        let thread_state = Arc::clone(&state);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("arcen-clipboard".to_string())
            .spawn(move || clipboard_thread(thread_state, ready_tx))
            .map_err(|error| format!("start clipboard thread: {error}"))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                state,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err("clipboard thread ended before readiness".to_string())
            }
        }
    }

    /// Hands a checked Deck item to the clipboard thread, which writes it
    /// without decoding anything (an image's bitmap is already made).
    pub fn inject(&self, prepared: WithDib<ClipboardItem>) -> bool {
        if self.state.stopping.load(Ordering::Acquire) {
            return false;
        }
        if !self.state.replace_inbound(prepared) {
            return false;
        }
        if self.state.wake_pending.swap(true, Ordering::AcqRel) {
            return true;
        }
        let hwnd = self.state.hwnd.load(Ordering::Acquire);
        if hwnd.is_null() {
            self.state.wake_pending.store(false, Ordering::Release);
            return false;
        }
        // SAFETY: the message contains no pointer; the HWND remains owned until shutdown joins.
        let posted = unsafe {
            windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                windows::Win32::Foundation::HWND(hwnd),
                WM_ARCEN_CLIPBOARD_WAKE,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            )
        }
        .is_ok();
        if !posted {
            self.state.wake_pending.store(false, Ordering::Release);
        }
        posted
    }

    pub fn shutdown(&mut self) {
        self.state.stopping.store(true, Ordering::Release);
        let hwnd = self.state.hwnd.load(Ordering::Acquire);
        let mut posted = false;
        if !hwnd.is_null() {
            // SAFETY: the message contains no pointer; the HWND is joined below.
            posted = unsafe {
                windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                    windows::Win32::Foundation::HWND(hwnd),
                    WM_ARCEN_CLIPBOARD_STOP,
                    windows::Win32::Foundation::WPARAM(0),
                    windows::Win32::Foundation::LPARAM(0),
                )
            }
            .is_ok();
        }
        if !posted {
            let thread_id = self.state.thread_id.load(Ordering::Acquire);
            if thread_id != 0 {
                // SAFETY: thread id belongs to the joined clipboard thread and
                // the message carries no pointers.
                let _ = unsafe {
                    windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                        thread_id,
                        WM_ARCEN_CLIPBOARD_STOP,
                        windows::Win32::Foundation::WPARAM(0),
                        windows::Win32::Foundation::LPARAM(0),
                    )
                };
            }
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.state.outbound.close();
        if let Ok(mut inbound) = self.state.inbound.lock() {
            inbound.clear();
        }
    }
}

impl Drop for WindowsClipboardRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn clipboard_thread(
    state: Arc<ThreadState>,
    ready: std::sync::mpsc::SyncSender<Result<(), String>>,
) {
    // SAFETY: returns the numeric identity of the current clipboard thread.
    state.thread_id.store(
        unsafe { windows::Win32::System::Threading::GetCurrentThreadId() },
        Ordering::Release,
    );
    let result = create_clipboard_window(&state);
    let hwnd = match result {
        Ok(hwnd) => hwnd,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    state.hwnd.store(hwnd.0, Ordering::Release);
    windows()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(hwnd.0 as usize, Arc::downgrade(&state));

    // SAFETY: hwnd is a live message-only window on this thread.
    if let Err(error) =
        unsafe { windows::Win32::System::DataExchange::AddClipboardFormatListener(hwnd) }
    {
        let _ = ready.send(Err(format!("register clipboard listener: {error}")));
        cleanup_window(hwnd, &state);
        return;
    }
    let _ = ready.send(Ok(()));

    // SAFETY: MSG storage is initialized; GetMessage/Translate/Dispatch are used
    // on this window's owning thread until a stop message destroys the window.
    unsafe {
        let mut message = windows::Win32::UI::WindowsAndMessaging::MSG::default();
        loop {
            let status =
                windows::Win32::UI::WindowsAndMessaging::GetMessageW(&raw mut message, None, 0, 0)
                    .0;
            if status <= 0 {
                break;
            }
            if state.stopping.load(Ordering::Acquire) || message.message == WM_ARCEN_CLIPBOARD_STOP
            {
                break;
            }
            let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&raw const message);
            windows::Win32::UI::WindowsAndMessaging::DispatchMessageW(&raw const message);
        }
    }
    cleanup_window(hwnd, &state);
}

fn cleanup_window(hwnd: windows::Win32::Foundation::HWND, state: &ThreadState) {
    state.hwnd.store(std::ptr::null_mut(), Ordering::Release);
    windows()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&(hwnd.0 as usize));
    // SAFETY: hwnd was created on this thread and is no longer dispatched after cleanup.
    unsafe {
        let _ = windows::Win32::System::DataExchange::RemoveClipboardFormatListener(hwnd);
        let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
    }
}

fn create_clipboard_window(
    state: &ThreadState,
) -> Result<windows::Win32::Foundation::HWND, String> {
    use windows::core::w;
    use windows::Win32::Foundation::HINSTANCE;
    use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, RegisterClassW, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW,
    };

    // SAFETY: static UTF-16 format name is valid and NUL-terminated.
    let marker_format = unsafe { RegisterClipboardFormatW(w!("ArcenClipboardOrigin")) };
    if marker_format == 0 {
        return Err("register ArcenClipboardOrigin format failed".to_string());
    }
    state.marker_format.store(marker_format, Ordering::Release);
    // SAFETY: None requests the current process module.
    let module = unsafe { GetModuleHandleW(None) }
        .map_err(|error| format!("clipboard module lookup: {error}"))?;
    let instance = HINSTANCE(module.0);
    let class = WNDCLASSW {
        lpfnWndProc: Some(clipboard_window_proc),
        hInstance: instance,
        lpszClassName: w!("ArcenClipboardListenerWindow"),
        ..Default::default()
    };
    // SAFETY: class points to static names and a valid callback.
    let _ = unsafe { RegisterClassW(&raw const class) };
    // SAFETY: the class and instance are valid; no raw application pointer is passed.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("ArcenClipboardListenerWindow"),
            w!("Arcen Clipboard"),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            instance,
            None,
        )
    }
    .map_err(|error| format!("create clipboard message window: {error}"))
}

unsafe extern "system" fn clipboard_window_proc(
    hwnd: windows::Win32::Foundation::HWND,
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        clipboard_window_proc_inner(hwnd, message, wparam, lparam)
    }));
    match result {
        Ok(result) => result,
        Err(_) => {
            // SAFETY: no borrowed data crosses the callback; quit tears down this thread.
            unsafe { windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(1) };
            windows::Win32::Foundation::LRESULT(0)
        }
    }
}

fn clipboard_window_proc_inner(
    hwnd: windows::Win32::Foundation::HWND,
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, PostQuitMessage, WM_CLIPBOARDUPDATE,
    };

    let state = windows()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(hwnd.0 as usize))
        .and_then(Weak::upgrade);
    if let Some(state) = state {
        match message {
            WM_CLIPBOARDUPDATE => {
                observe_local_clipboard(hwnd, &state);
                return windows::Win32::Foundation::LRESULT(0);
            }
            WM_ARCEN_CLIPBOARD_WAKE => {
                state.wake_pending.store(false, Ordering::Release);
                inject_remote_clipboard(hwnd, &state);
                return windows::Win32::Foundation::LRESULT(0);
            }
            WM_ARCEN_CLIPBOARD_STOP => {
                // SAFETY: this posts thread-local WM_QUIT without pointer arguments.
                unsafe { PostQuitMessage(0) };
                return windows::Win32::Foundation::LRESULT(0);
            }
            _ => {}
        }
    }
    // SAFETY: unhandled messages are forwarded unchanged to the system default.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn observe_local_clipboard(hwnd: windows::Win32::Foundation::HWND, state: &ThreadState) {
    use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;

    // SAFETY: the function has no pointers and returns the desktop clipboard sequence.
    let native_sequence = unsafe { GetClipboardSequenceNumber() };
    if native_sequence == 0
        || state
            .last_native_sequence
            .swap(native_sequence, Ordering::AcqRel)
            == native_sequence
    {
        return;
    }
    if !open_clipboard_with_retries(
        || {
            // SAFETY: hwnd is the live listener window on the calling thread.
            unsafe { windows::Win32::System::DataExchange::OpenClipboard(hwnd) }.is_ok()
        },
        std::thread::sleep,
    ) {
        return;
    }
    let _close = ClipboardCloseGuard;
    let marker_format = state.marker_format.load(Ordering::Acquire);
    if let Some(marker) = read_marker(marker_format) {
        let suppressor = state
            .suppressor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if suppressor.should_suppress(marker) {
            return;
        }
    }
    let Some(sequence) = state.next_sequence() else {
        return;
    };
    let item = read_local_item(sequence, state.negotiation);
    if let Some(item) = item {
        let _ = enqueue_unless_repeat(
            &state.repeats,
            &state.outbound,
            item,
            std::time::Instant::now(),
        );
    }
}

/// Sends a local copy unless it repeats the copy sent last (the same copy
/// announced twice); a dropped repeat is scrubbed.
fn enqueue_unless_repeat(
    repeats: &Mutex<RepeatedCopyFilter>,
    outbound: &ClipboardWriterQueue,
    item: ClipboardItem,
    now: std::time::Instant,
) -> bool {
    let repeat = repeats
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_repeat(item.kind(), item.bytes(), now);
    if repeat {
        tracing::debug!(
            target: crate::logging::SESSION,
            sequence = item.sequence(),
            kind = ?item.kind(),
            size = item.bytes().len(),
            "clipboard update repeats the copy just sent; not sent again"
        );
        return false;
    }
    outbound.enqueue(item)
}

fn inject_remote_clipboard(hwnd: windows::Win32::Foundation::HWND, state: &ThreadState) {
    let prepared = state
        .inbound
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
        .map(|slot| slot.payload);
    let Some(prepared) = prepared else {
        return;
    };
    let item = prepared.item();
    if admit_size(
        state.negotiation,
        ClipboardFlow::ClientToHost,
        item.kind(),
        item.bytes().len(),
    )
    .is_err()
    {
        return;
    }
    if !open_clipboard_with_retries(
        || {
            // SAFETY: hwnd is the live listener window on the calling thread.
            unsafe { windows::Win32::System::DataExchange::OpenClipboard(hwnd) }.is_ok()
        },
        std::thread::sleep,
    ) {
        return;
    }
    let _close = ClipboardCloseGuard;
    // SAFETY: clipboard is open on this thread.
    if unsafe { windows::Win32::System::DataExchange::EmptyClipboard() }.is_err() {
        return;
    }
    state
        .repeats
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    let marker = state
        .suppressor
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .mark_injected(item.sequence());
    let marker_format = state.marker_format.load(Ordering::Acquire);
    if marker.is_none_or(|marker| set_clipboard_bytes(marker_format, &marker.encode()).is_err()) {
        return;
    }
    let result = match item.kind() {
        ClipboardKind::TextUtf8 => {
            let text = std::str::from_utf8(item.bytes()).map_err(|_| "clipboard text is not UTF-8");
            text.and_then(|text| {
                let mut wide = text.encode_utf16().collect::<Vec<_>>();
                wide.push(0);
                let byte_len = wide
                    .len()
                    .checked_mul(2)
                    .ok_or("clipboard UTF-16 size overflow")?;
                let bytes = unsafe {
                    // SAFETY: u16 is plain data and byte_len covers the initialized vector.
                    std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), byte_len)
                };
                set_clipboard_bytes(CF_UNICODETEXT_VALUE, bytes)
            })
        }
        // Made from the one decode that checked the PNG, before the
        // clipboard was opened: nothing is decoded while it is held.
        ClipboardKind::ImagePng => prepared
            .dib()
            .ok_or("clipboard image has no bitmap")
            .and_then(|dib| set_clipboard_bytes(CF_DIBV5_VALUE, dib)),
    };
    if result.is_err() {
        tracing::warn!(
            target: crate::logging::SESSION,
            sequence = item.sequence(),
            kind = ?item.kind(),
            size = item.bytes().len(),
            reason = "native_write",
            "clipboard injection rejected"
        );
    }
}

struct ClipboardCloseGuard;

impl Drop for ClipboardCloseGuard {
    fn drop(&mut self) {
        // SAFETY: every guard is created only after OpenClipboard succeeds.
        let _ = unsafe { windows::Win32::System::DataExchange::CloseClipboard() };
    }
}

fn read_local_item(sequence: u64, negotiation: ClipboardNegotiation) -> Option<ClipboardItem> {
    use windows::Win32::System::DataExchange::IsClipboardFormatAvailable;

    let policy = negotiation.policy();
    if negotiation.allows(ClipboardFlow::HostToClient, ClipboardKind::TextUtf8)
        // SAFETY: format availability has no pointer arguments.
        && unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT_VALUE) }.is_ok()
    {
        match read_unicode_text(policy.max_bytes) {
            Ok(Some(text)) if !text.is_empty() => {
                // Text above the cap is refused whole, as on every Pier;
                // it is never sent as a prefix.
                return host_text_item(negotiation, sequence, text)
                    .map_err(|error| refuse_host_copy(error.token()))
                    .ok();
            }
            Ok(_) => {}
            Err(refusal) => {
                // Above the UTF-16 read bound the text is above the cap in
                // any script: refused before it is read, and said so.
                if let Some(reason) = refusal.host_copy_reason() {
                    refuse_host_copy(reason);
                    return None;
                }
            }
        }
    }
    if negotiation.allows(ClipboardFlow::HostToClient, ClipboardKind::ImagePng)
        // SAFETY: format availability has no pointer arguments.
        && unsafe { IsClipboardFormatAvailable(CF_DIBV5_VALUE) }.is_ok()
    {
        let maximum = MAX_DECODED_IMAGE_BYTES.checked_add(124)?;
        let dib = match read_clipboard_bytes(CF_DIBV5_VALUE, maximum) {
            Ok(dib) => dib,
            Err(refusal) => {
                if let Some(reason) = refusal.host_copy_reason() {
                    refuse_host_copy(reason);
                }
                return None;
            }
        };
        let png = match host_dib_png(&dib, policy.max_bytes) {
            Ok(png) => png,
            Err(refusal) => {
                if let Some(reason) = refusal.host_copy_reason() {
                    refuse_host_copy(reason);
                }
                return None;
            }
        };
        return ClipboardItem::checked(
            negotiation,
            ClipboardFlow::HostToClient,
            sequence,
            ClipboardKind::ImagePng,
            png,
            false,
        )
        .map_err(|error| refuse_host_copy(error.token()))
        .ok();
    }
    None
}

fn refuse_host_copy(reason: &'static str) {
    tracing::warn!(
        target: crate::logging::SESSION,
        event = "clipboard_host_item_refused",
        reason,
        "host clipboard item not sent"
    );
}

/// Host text of at most `maximum_utf8` UTF-8 bytes. `Ok(None)` is text that
/// is not strict UTF-16; `Err` is no text, or text above the read bound.
fn read_unicode_text(maximum_utf8: usize) -> Result<Option<String>, NativeReadRefusal> {
    let maximum_wide = host_text_read_bound(maximum_utf8).ok_or(NativeReadRefusal::Absent)?;
    let bytes = read_clipboard_bytes(CF_UNICODETEXT_VALUE, maximum_wide)?;
    Ok(decode_strict_utf16(&bytes))
}

fn decode_strict_utf16(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 2 || bytes.len() % 2 != 0 {
        return None;
    }
    let wide = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect::<Vec<_>>();
    let nul = wide.iter().position(|unit| *unit == 0)?;
    if wide[nul..].iter().any(|unit| *unit != 0) {
        return None;
    }
    String::from_utf16(&wide[..nul]).ok()
}

fn read_marker(format: u32) -> Option<EchoMarker> {
    (format != 0)
        .then(|| read_clipboard_bytes(format, arcen_media::clipboard::ECHO_MARKER_BYTES).ok())
        .flatten()
        .and_then(|bytes| EchoMarker::decode(&bytes))
}

/// The bytes of one clipboard format, sized before they are copied.
fn read_clipboard_bytes(format: u32, maximum: usize) -> Result<Vec<u8>, NativeReadRefusal> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::GetClipboardData;
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    // SAFETY: clipboard is open on this thread; returned HANDLE remains system-owned.
    let handle = unsafe { GetClipboardData(format) }.map_err(|_| NativeReadRefusal::Absent)?;
    let global = HGLOBAL(handle.0);
    // SAFETY: global is the clipboard's movable-memory handle.
    let size = admit_native_read(unsafe { GlobalSize(global) }, maximum)?;
    // SAFETY: global is valid while clipboard remains open.
    let pointer = unsafe { GlobalLock(global) };
    if pointer.is_null() {
        return Err(NativeReadRefusal::Absent);
    }
    let mut bytes = Vec::new();
    if bytes.try_reserve_exact(size).is_err() {
        // SAFETY: balances the successful GlobalLock above.
        let _ = unsafe { GlobalUnlock(global) };
        return Err(NativeReadRefusal::Absent);
    }
    // SAFETY: GlobalSize bounded the readable allocation and the lock pins it.
    bytes.extend_from_slice(unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), size) });
    // SAFETY: balances the successful GlobalLock above; an unlocked result may
    // report ERROR_NOT_LOCKED when the lock count reaches zero, which is benign.
    let _ = unsafe { GlobalUnlock(global) };
    Ok(bytes)
}

fn set_clipboard_bytes(format: u32, bytes: &[u8]) -> Result<(), &'static str> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::System::DataExchange::SetClipboardData;
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    // SAFETY: requests a movable allocation with an exact checked slice length.
    let global =
        unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }.map_err(|_| "GlobalAlloc failed")?;
    // SAFETY: global is a fresh movable allocation owned by this function.
    let pointer = unsafe { GlobalLock(global) };
    if pointer.is_null() {
        // SAFETY: ownership has not been transferred.
        let _ = unsafe { GlobalFree(global) };
        return Err("GlobalLock failed");
    }
    // SAFETY: destination is valid for bytes.len() and does not overlap source.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len()) };
    // SAFETY: balances the successful GlobalLock above.
    let _ = unsafe { GlobalUnlock(global) };
    // SAFETY: clipboard is open and takes ownership only on success.
    if unsafe { SetClipboardData(format, HANDLE(global.0)) }.is_err() {
        // SAFETY: SetClipboardData failed, so ownership remains local.
        let _ = unsafe { GlobalFree(global) };
        return Err("SetClipboardData failed");
    }
    Ok(())
}

fn open_clipboard_with_retries<Open, Sleep>(mut open: Open, mut sleep: Sleep) -> bool
where
    Open: FnMut() -> bool,
    Sleep: FnMut(std::time::Duration),
{
    if open() {
        return true;
    }
    for delay in OPEN_RETRY_DELAYS_MS {
        sleep(std::time::Duration::from_millis(delay));
        if open() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_media::clipboard::ClipboardPolicy;
    use tokio_tungstenite::tungstenite::Message;

    #[tokio::test]
    async fn one_copy_announced_twice_reaches_the_deck_once() {
        let queue = ClipboardWriterQueue::new();
        let repeats = Mutex::new(RepeatedCopyFilter::new());
        let copied = std::time::Instant::now();
        let negotiation = negotiate(
            ClipboardPolicy::default(),
            &arcen_protocol::messages::ClientHelloMsg {
                clipboard_protocol_version: arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION,
                clipboard_text_s2c: true,
                ..arcen_protocol::messages::ClientHelloMsg::default()
            },
        )
        .unwrap();
        let item = |sequence| host_text_item(negotiation, sequence, "copied once".into()).unwrap();
        assert!(enqueue_unless_repeat(&repeats, &queue, item(1), copied));
        // OleFlushClipboard re-places the same data under a new sequence.
        assert!(!enqueue_unless_repeat(
            &repeats,
            &queue,
            item(2),
            copied + std::time::Duration::from_millis(40)
        ));
        assert!(matches!(queue.pop().await.unwrap(), Some(Message::Text(_))));
        assert!(matches!(
            queue.pop().await.unwrap(),
            Some(Message::Binary(_))
        ));
        // A Deck item replaced the clipboard: the same local copy is new again.
        repeats.lock().unwrap().clear();
        assert!(enqueue_unless_repeat(
            &repeats,
            &queue,
            item(3),
            copied + std::time::Duration::from_millis(80)
        ));
    }

    #[test]
    fn clipboard_open_uses_exact_retry_schedule() {
        let mut attempts = 0;
        let mut delays = Vec::new();
        assert!(!open_clipboard_with_retries(
            || {
                attempts += 1;
                false
            },
            |delay| delays.push(delay.as_millis() as u64)
        ));
        assert_eq!(attempts, 9);
        assert_eq!(delays, OPEN_RETRY_DELAYS_MS);
    }

    #[test]
    fn utf16_is_strict_and_requires_nul() {
        assert_eq!(decode_strict_utf16(&[b'A', 0, 0, 0]), Some("A".to_string()));
        assert!(decode_strict_utf16(&[b'A', 0]).is_none());
        assert!(decode_strict_utf16(&[0, 0, b'B', 0]).is_none());
        assert!(decode_strict_utf16(&[0, 0, 0]).is_none());
        assert!(decode_strict_utf16(&[0x00, 0xd8, 0, 0]).is_none());
    }
}
