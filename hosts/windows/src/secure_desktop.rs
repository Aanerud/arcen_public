// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The secure-desktop bridge (issue #449): the Deck sees and answers a User
//! Account Control prompt, as the desk does.
//!
//! Windows draws a consent or credential prompt on the secure desktop
//! (`winsta0\Winlogon`) while the session stays signed in and unlocked. Only
//! `LocalSystem` may open that desktop, so the session agent (the user) can
//! neither capture it nor send input to it: before this bridge the Deck kept
//! the last picture, its input went nowhere, and the prompt could only be
//! answered at the desk.
//!
//! The broker starts `arcen-pier secure-desktop --agent-pid N` as
//! `LocalSystem` in the agent's session ([`start_bridge`]). The bridge:
//!
//! * reads which desktop has the input and whether the session is locked,
//!   ten times a second, and publishes it in a read-only feed section
//!   (shared `secure_prompt::FeedHeader`);
//! * tells a consent prompt from Windows' own sign-in UI on the secure
//!   desktop by what runs there (`consent.exe`, `LogonUI.exe` in System32
//!   as `LocalSystem`; shared `InputDesktop::secure`): the welcome screen of
//!   a sign-in that is completing, before the session reached its desktop,
//!   is not a prompt and is neither copied nor answered; the security
//!   options (Ctrl+Alt+Del) of an unlocked session are served and answered
//!   as a prompt is, without the Deck being told of one (#502);
//! * while an unlocked session shows a secure prompt, copies the secure
//!   desktop into the feed with GDI (Desktop Duplication returns no picture
//!   on some virtual GPUs, GDI always does), which the capture engine
//!   encodes instead of its own frozen capture;
//! * replays, on the secure desktop, the input records the agent could not
//!   inject itself (shared `secure_prompt::BridgeRecord`), and holds the
//!   desk's keyboard and mouse there when desk privacy holds them on the
//!   user's desktop.
//!
//! What the bridge trusts and why:
//!
//! * It accepts input only from the agent process it was started for (the
//!   pipe client's process id, checked on every connection, while the bridge
//!   holds a handle to that process so the id cannot be reused) and replays
//!   only what the shared record validation accepts.
//! * It replays only while the session is unlocked and the secure desktop has
//!   the input. The prompt still asks for consent, or for an administrator's
//!   credentials, exactly as at the desk: the Deck user is the session owner,
//!   signed in with the account's password.
//! * The feed and the pipe are created by `LocalSystem` with explicit
//!   descriptors (the session user may read the feed and write the pipe,
//!   both at High integrity only), and the agent and the capture engine use
//!   them only after checking that their owner is `LocalSystem`, so a
//!   process of the user that squats either name is never read or written.
//! * The bridge exits when the agent exits.

use arcen_session::console_session::secure_prompt::{
    self, CanaryGrace, DeskInputCheck, HostNotice, PromptPhase, RefusedInputTally, TallyNote,
};
use arcen_session::console_session::DepartureScreen;

use crate::logging::SESSION;

/// The `arcen-pier` subcommand that runs the bridge.
pub(crate) const SUBCOMMAND: &str = "secure-desktop";

/// The bridge's arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BridgeArguments {
    /// The session agent the bridge serves.
    pub(crate) agent_pid: u32,
    /// `--signed-in`: the session has already reached its own desktop
    /// ([`bridge_signed_in`]), so Windows' sign-in UI on its secure desktop
    /// is the security options, not a sign-in completing (#502).
    pub(crate) signed_in: bool,
}

/// The argument that tells a bridge its session is already signed in.
const SIGNED_IN_ARG: &str = "--signed-in";

/// Whether a bridge starts knowing its session has reached its own desktop.
/// A join of an unlocked, signed-in session (`existing_session`) has, and so
/// has every bridge started again after the agent ran; a sign-in or unlock
/// through the Credential Provider (`cp_first_login`,
/// `cp_exact_console_unlock`) may still be on Windows' welcome screen until
/// the bridge sees the desktop itself.
pub(crate) fn bridge_signed_in(identity_binding: &str, restarts: u32) -> bool {
    restarts > 0 || identity_binding == "existing_session"
}

/// Parses `--agent-pid N [--signed-in]`.
pub(crate) fn parse_arguments(
    arguments: &mut impl Iterator<Item = String>,
) -> Result<BridgeArguments, String> {
    let mut agent_pid = None;
    let mut signed_in = false;
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            SIGNED_IN_ARG => signed_in = true,
            "--agent-pid" => {
                let value = arguments
                    .next()
                    .ok_or_else(|| "--agent-pid requires a process id".to_string())?;
                agent_pid = Some(
                    value
                        .parse::<u32>()
                        .ok()
                        .filter(|pid| *pid != 0)
                        .ok_or_else(|| format!("invalid --agent-pid: {value}"))?,
                );
            }
            other => return Err(format!("unknown {SUBCOMMAND} argument: {other}")),
        }
    }
    Ok(BridgeArguments {
        agent_pid: agent_pid.ok_or_else(|| format!("{SUBCOMMAND} requires --agent-pid"))?,
        signed_in,
    })
}

/// How often the broker starts a bridge again for one agent after it ended
/// while the agent lives (a crash, a kill).
const BRIDGE_RESTARTS: u32 = 5;
/// How long the broker waits before starting a bridge again: the agent and
/// the capture engine let go of the ended bridge's feed once its heartbeat
/// has stood still for the shared `FEED_STALE_MS`, and a new bridge cannot
/// create the feed before they have.
const BRIDGE_RESTART_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

/// What the broker does when a bridge ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BridgeEnded {
    /// Its agent ended: so does the supervision.
    AgentGone,
    /// It ended while its agent lives: start another, after the delay.
    Restart,
    /// It ended too often: the session goes on without one.
    GiveUp,
}

const fn bridge_ended(agent_alive: bool, restarts: u32) -> BridgeEnded {
    if !agent_alive {
        BridgeEnded::AgentGone
    } else if restarts < BRIDGE_RESTARTS {
        BridgeEnded::Restart
    } else {
        BridgeEnded::GiveUp
    }
}

/// Broker: starts the bridge for the agent `agent_pid` in WTS session
/// `session_id`, and supervises it on a thread of its own: a bridge that
/// ends while its agent lives is logged and started again (a few times).
/// Without a bridge the session is as before this bridge existed: a secure
/// prompt freezes the picture until it closes. `identity_binding` is how
/// the attachment bound the session ([`bridge_signed_in`]).
pub(crate) fn start_bridge(session_id: u32, agent_pid: u32, identity_binding: &'static str) {
    let supervised = std::thread::Builder::new()
        .name("arcen-secure-bridge-supervisor".to_string())
        .spawn(move || platform::supervise_bridge(session_id, agent_pid, identity_binding));
    if let Err(error) = supervised {
        tracing::warn!(
            target: SESSION,
            windows_session_id = session_id,
            agent_pid,
            %error,
            "secure-desktop bridge did not start; a consent prompt will not reach the Deck"
        );
    }
}

/// Runs the bridge until its agent exits.
pub(crate) fn run(arguments: BridgeArguments) -> Result<(), String> {
    platform::run_bridge(arguments.agent_pid, arguments.signed_in)
}

/// Agent: starts watching this agent's bridge feed.
pub(crate) fn start_agent_link() {
    platform::start_agent_link();
}

/// Agent: how the desk's blocked input is proved now, and whether the
/// bridge holds it on the secure desktop.
pub(crate) fn desk_input_check() -> (DeskInputCheck, bool) {
    platform::agent_desk_input_check()
}

/// Agent: whether a desktop the agent cannot open has the input now: the
/// bridge says so, or, without a live bridge, the input desktop will not
/// open for this process.
fn secure_desktop_has_input() -> bool {
    match platform::agent_phase() {
        PromptPhase::Locked => true,
        PromptPhase::Unknown => platform::input_desktop_refused(),
        phase => phase.secure_desktop_has_input(),
    }
}

/// Service: whether a secure desktop has the input of `session_id`, an
/// unlocked session that has reached its own desktop, read from what runs
/// in it (shared `SecureDesktopProcesses::secure_desktop_up`): the service
/// cannot open the session's input desktop. A Deck that leaves then has the
/// session locked before its displays come back (#529).
pub(crate) fn secure_desktop_up_in(session_id: u32) -> bool {
    platform::secure_desktop_processes(session_id).secure_desktop_up()
}

/// Agent (or its watchdog): what the console shows of its own session now
/// (shared `DepartureScreen::from_prompt_phase`): locked, any secure input
/// desktop (a consent prompt, the security options, the sign-in UI, or one
/// the input desktop refuses this process for), or its own desktop.
pub(crate) fn own_screen() -> DepartureScreen {
    if crate::windows_session::own_session_locked() == Some(true) {
        return DepartureScreen::Locked;
    }
    DepartureScreen::from_prompt_phase(platform::agent_phase(), platform::input_desktop_refused())
}

/// Agent: what the Deck is told now (`health_stats` `host_notice`).
pub(crate) fn host_notice() -> Option<HostNotice> {
    let phase = platform::agent_phase();
    let refused = phase == PromptPhase::Unknown && platform::input_desktop_refused();
    secure_prompt::host_notice(phase, refused)
}

static REFUSED: std::sync::Mutex<RefusedInputTally> =
    std::sync::Mutex::new(RefusedInputTally::new());
static REFUSING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Agent: `events` the user's desktop refused and the bridge did not take.
/// Returns whether a secure desktop had the input: they are counted, once
/// per episode, instead of warned one by one.
pub(crate) fn note_refused(events: usize) -> bool {
    if !secure_desktop_has_input() {
        return false;
    }
    let began = REFUSED
        .lock()
        .ok()
        .and_then(|mut tally| tally.refused(u64::try_from(events).unwrap_or(u64::MAX)));
    REFUSING.store(true, std::sync::atomic::Ordering::Release);
    if began == Some(TallyNote::Began) {
        tracing::warn!(
            target: crate::logging::INPUT,
            phase = ?platform::agent_phase(),
            "Deck input reaches no desktop: a secure desktop has the input and nothing serves it; the events are counted until input is taken again"
        );
    }
    true
}

/// Agent: the user's desktop took input again.
pub(crate) fn note_delivered() {
    if !REFUSING.swap(false, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let ended = REFUSED.lock().ok().and_then(|mut tally| tally.delivered());
    if let Some(TallyNote::Ended { dropped }) = ended {
        tracing::warn!(
            target: crate::logging::INPUT,
            dropped,
            "Deck input reaches the desktop again; events dropped while a secure desktop had the input"
        );
    }
}

/// Agent: whether a failed hook canary met a secure prompt the agent has
/// not seen yet: the bridge is live and the input desktop has just stopped
/// opening for this process (the canary ran inside the watch's 100 ms).
/// The next check reads the prompt and settles as a prompt does.
fn canary_met_a_new_prompt() -> bool {
    platform::agent_phase() == PromptPhase::Desktop && platform::input_desktop_refused()
}

static CANARY_GRACE: std::sync::Mutex<CanaryGrace> = std::sync::Mutex::new(CanaryGrace::new());

/// Agent: whether a failed hook canary is excused because it met a prompt
/// not read yet ([`canary_met_a_new_prompt`]), once in a row (shared
/// `CanaryGrace`).
pub(crate) fn excuse_failed_canary() -> bool {
    let met = canary_met_a_new_prompt();
    CANARY_GRACE.lock().is_ok_and(|mut grace| grace.failed(met))
}

/// Agent: the hook canary passed, or a prompt was read: a later failure
/// that meets a new prompt may be excused again.
pub(crate) fn renew_canary_grace() {
    if let Ok(mut grace) = CANARY_GRACE.lock() {
        grace.renew();
    }
}

/// What the agent's supervision does about the desk's input hooks now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeskHookVerdict {
    /// Probe the agent's own hooks, as without a prompt.
    Probe,
    /// Nothing to probe now: the prompt is settling, or the bridge holds
    /// the desk's input on the secure desktop.
    Held,
    /// A secure prompt has the input and nothing holds the desk's input.
    Unheld,
}

/// The verdict for a check and the bridge's hold.
pub(crate) const fn desk_hook_verdict(
    check: DeskInputCheck,
    bridge_holds: bool,
) -> DeskHookVerdict {
    match check {
        DeskInputCheck::AgentCanary => DeskHookVerdict::Probe,
        DeskInputCheck::Settling => DeskHookVerdict::Held,
        DeskInputCheck::Bridge if bridge_holds => DeskHookVerdict::Held,
        DeskInputCheck::Bridge => DeskHookVerdict::Unheld,
    }
}

#[cfg(windows)]
mod platform {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use arcen_session::console_session::secure_prompt::{
        self, BridgeRecord, DeskInputCheck, FeedFrame, FeedHeader, InputDesktop, PromptPhase,
        SecureDesktopProcesses, FEED_HEADER_BYTES,
    };
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        LocalFree, ERROR_ALREADY_EXISTS, ERROR_PIPE_CONNECTED, GENERIC_ALL, GENERIC_WRITE, HANDLE,
        HLOCAL, HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
        SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HBITMAP,
        HDC, SRCCOPY,
    };
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_SHARE_NONE,
        OPEN_EXISTING, PIPE_ACCESS_INBOUND, READ_CONTROL, SECURITY_IDENTIFICATION,
        SECURITY_SQOS_PRESENT,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, VirtualAlloc, FILE_MAP_ALL_ACCESS,
        MEMORY_MAPPED_VIEW_ADDRESS, MEM_COMMIT, PAGE_READWRITE, SEC_RESERVE,
    };
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
        DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, HDESK, UOI_NAME,
    };
    use windows::Win32::System::Threading::{
        GetCurrentThreadId, GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW,
        WaitForMultipleObjects, WaitForSingleObject, INFINITE, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, GetSystemMetrics, PeekMessageW,
        PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HC_ACTION,
        KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WH_KEYBOARD_LL, WH_MOUSE_LL,
        WM_QUIT,
    };

    use super::SESSION;

    /// How often the bridge reads the input desktop.
    const WATCH_PERIOD: Duration = Duration::from_millis(100);
    /// How often the bridge copies the secure desktop: a prompt is a still
    /// dialog, and the capture engine re-sends the last picture anyway.
    const CAPTURE_PERIOD: Duration = Duration::from_millis(66);
    /// `LLMHF_INJECTED`.
    const MOUSE_INJECTED: u32 = 0x0000_0001;

    fn own(handle: HANDLE) -> OwnedHandle {
        // SAFETY: callers pass a newly created, uniquely owned handle.
        unsafe { OwnedHandle::from_raw_handle(handle.0) }
    }

    fn raw(handle: &OwnedHandle) -> HANDLE {
        HANDLE(handle.as_raw_handle())
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain([0]).collect()
    }

    fn session_of(process_id: u32) -> Result<u32, String> {
        let mut session = 0u32;
        // SAFETY: the out-parameter is valid.
        unsafe { ProcessIdToSessionId(process_id, &mut session) }
            .map_err(|error| format!("ProcessIdToSessionId({process_id}): {error}"))?;
        Ok(session)
    }

    /// What runs on the secure desktop in `session`: the consent UI of a User
    /// Account Control prompt and Windows' sign-in UI (#502). A process
    /// counts only as the shared `secure_desktop_ui` identifies it: that
    /// image in the system directory, run as `LocalSystem`; one that cannot
    /// be read is absent.
    pub(super) fn secure_desktop_processes(session: u32) -> SecureDesktopProcesses {
        let mut found = SecureDesktopProcesses::default();
        let system32 = crate::system_paths::system32();
        let system32 = system32.to_string_lossy();
        // SAFETY: no pointers; the snapshot is owned below.
        let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
            return found;
        };
        let snapshot = own(snapshot);
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        // SAFETY: a live snapshot and a sized entry.
        let mut more = unsafe { Process32FirstW(raw(&snapshot), &mut entry) }.is_ok();
        while more {
            let length = entry
                .szExeFile
                .iter()
                .position(|unit| *unit == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..length]);
            if (name.eq_ignore_ascii_case("consent.exe")
                || name.eq_ignore_ascii_case("LogonUI.exe"))
                && session_of(entry.th32ProcessID).ok() == Some(session)
            {
                if let Some(ui) = process_identity(entry.th32ProcessID).and_then(|(image, sid)| {
                    secure_prompt::secure_desktop_ui(&image, &sid, &system32)
                }) {
                    found.note(ui);
                }
            }
            // SAFETY: as above.
            more = unsafe { Process32NextW(raw(&snapshot), &mut entry) }.is_ok();
        }
        found
    }

    /// A process's full image path and its token user's SID; `None` when
    /// either cannot be read.
    fn process_identity(process_id: u32) -> Option<(String, String)> {
        // SAFETY: no pointers; the handle is owned below.
        let process =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) }.ok()?;
        let process = own(process);
        let mut buffer = vec![0_u16; 1024];
        let mut size = buffer.len() as u32;
        // SAFETY: a live handle; the buffer and size are valid out-params.
        unsafe {
            QueryFullProcessImageNameW(
                raw(&process),
                PROCESS_NAME_WIN32,
                windows::core::PWSTR(buffer.as_mut_ptr()),
                &mut size,
            )
        }
        .ok()?;
        let image = String::from_utf16_lossy(buffer.get(..size as usize)?);
        let sid = crate::auth::process_user_sid(raw(&process)).ok()?;
        Some((image, sid))
    }

    /// The bridge's own injection marker, so its hooks pass what it replays.
    fn marker() -> usize {
        static MARKER: OnceLock<usize> = OnceLock::new();
        *MARKER.get_or_init(|| {
            let mut seed = [0_u8; 4];
            let _ = getrandom::getrandom(&mut seed);
            usize::try_from(u32::from_ne_bytes(seed).max(1)).unwrap_or(1)
        })
    }

    // --- Security descriptors and ownership ------------------------------------

    struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

    impl SecurityDescriptor {
        fn from_sddl(sddl: &str) -> Result<Self, String> {
            let sddl = wide(sddl);
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            // SAFETY: sddl is NUL-terminated; descriptor receives a LocalAlloc'd
            // descriptor freed on drop.
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(sddl.as_ptr()),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    None,
                )
            }
            .map_err(|error| format!("security descriptor: {error}"))?;
            Ok(Self(descriptor))
        }

        fn attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0 .0,
                bInheritHandle: false.into(),
            }
        }
    }

    impl Drop for SecurityDescriptor {
        fn drop(&mut self) {
            if !self.0 .0.is_null() {
                // SAFETY: allocated by the SDDL conversion.
                unsafe {
                    let _ = LocalFree(HLOCAL(self.0 .0));
                }
            }
        }
    }

    /// Owned by `LocalSystem`, both readable by the session's user at High
    /// integrity only (the agent and the capture engine run at High).
    fn feed_sddl(user_sid: &str) -> String {
        format!("O:SYG:SYD:P(A;;GA;;;SY)(A;;GR;;;{user_sid})S:(ML;;NWNRNX;;;HI)")
    }

    fn pipe_sddl(user_sid: &str) -> String {
        format!("O:SYG:SYD:P(A;;GA;;;SY)(A;;GRGW;;;{user_sid})S:(ML;;NWNRNX;;;HI)")
    }

    fn owned_by_local_system(handle: HANDLE) -> bool {
        arcen_capenc::owned_by_local_system(handle)
    }

    // --- Desktops ----------------------------------------------------------------

    fn desktop_name(desktop: HDESK) -> String {
        let mut name = [0u16; 64];
        let mut needed = 0u32;
        // SAFETY: the buffer and its byte length match.
        let read = unsafe {
            GetUserObjectInformationW(
                HANDLE(desktop.0),
                UOI_NAME,
                Some(name.as_mut_ptr().cast()),
                std::mem::size_of_val(&name) as u32,
                Some(&mut needed),
            )
        };
        if read.is_err() {
            return String::new();
        }
        let end = name
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(name.len());
        String::from_utf16_lossy(&name[..end])
    }

    /// The input desktop, as `LocalSystem` reads it.
    fn read_input_desktop() -> InputDesktop {
        // SAFETY: no pointers; the handle is closed below.
        let Ok(desktop) =
            (unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) })
        else {
            return InputDesktop::Unknown;
        };
        let name = desktop_name(desktop);
        // SAFETY: opened above.
        unsafe {
            let _ = CloseDesktop(desktop);
        }
        InputDesktop::from_name(&name)
    }

    /// Attaches the calling thread (which owns no window or hook) to the
    /// input desktop, closing the desktop it held before.
    struct ThreadDesktop(Option<HDESK>);

    impl ThreadDesktop {
        fn attach(&mut self) -> Result<String, String> {
            // SAFETY: plain desktop calls; the handle stays open while it is
            // this thread's desktop.
            let desktop = unsafe {
                OpenInputDesktop(
                    DESKTOP_CONTROL_FLAGS(0),
                    false,
                    DESKTOP_ACCESS_FLAGS(GENERIC_ALL.0),
                )
            }
            .map_err(|error| format!("OpenInputDesktop: {error}"))?;
            // SAFETY: the thread has no windows or hooks.
            if let Err(error) = unsafe { SetThreadDesktop(desktop) } {
                // SAFETY: opened above and not attached.
                unsafe {
                    let _ = CloseDesktop(desktop);
                }
                return Err(format!("SetThreadDesktop: {error}"));
            }
            if let Some(previous) = self.0.replace(desktop) {
                // SAFETY: no longer this thread's desktop.
                unsafe {
                    let _ = CloseDesktop(previous);
                }
            }
            Ok(desktop_name(desktop))
        }
    }

    // --- The feed (bridge side) ----------------------------------------------------

    struct FeedWriter {
        _section: OwnedHandle,
        view: MEMORY_MAPPED_VIEW_ADDRESS,
        capacity: u64,
        header: FeedHeader,
    }

    // SAFETY: the view is a private mapping of this process, written only
    // under the bridge's mutex.
    unsafe impl Send for FeedWriter {}

    impl FeedWriter {
        fn create(name: &str, user_sid: &str, capacity: u64) -> Result<Self, String> {
            let descriptor = SecurityDescriptor::from_sddl(&feed_sddl(user_sid))?;
            let attributes = descriptor.attributes();
            let size = capacity + FEED_HEADER_BYTES as u64;
            let name = wide(name);
            // SAFETY: the attributes and name outlive the call.
            let section = unsafe {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    Some(&attributes),
                    PAGE_READWRITE | SEC_RESERVE,
                    (size >> 32) as u32,
                    size as u32,
                    PCWSTR(name.as_ptr()),
                )
            }
            .map_err(|error| format!("CreateFileMappingW: {error}"))?;
            let section = own(section);
            if std::io::Error::last_os_error().raw_os_error() == Some(ERROR_ALREADY_EXISTS.0 as i32)
            {
                return Err("the feed name is already taken; refusing it".to_string());
            }
            // SAFETY: the section is live; the whole of it is mapped.
            let view = unsafe { MapViewOfFile(raw(&section), FILE_MAP_ALL_ACCESS, 0, 0, 0) };
            if view.Value.is_null() {
                return Err(format!(
                    "MapViewOfFile: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let writer = Self {
                _section: section,
                view,
                capacity,
                header: FeedHeader {
                    sequence: 0,
                    desktop: InputDesktop::Unknown,
                    session_locked: false,
                    desk_input_blocked: false,
                    prompt_episode: 0,
                    heartbeat_ms: 0,
                    capacity,
                    frame: None,
                },
            };
            writer.commit(FEED_HEADER_BYTES)?;
            writer.write_body();
            Ok(writer)
        }

        /// Commits the first `bytes` of the reserved section for every process
        /// that maps it, for the section's life.
        fn commit(&self, bytes: usize) -> Result<(), &'static str> {
            // SAFETY: the range lies in the view of the reserved section.
            let at =
                unsafe { VirtualAlloc(Some(self.view.Value), bytes, MEM_COMMIT, PAGE_READWRITE) };
            (!at.is_null())
                .then_some(())
                .ok_or("no memory for the feed")
        }

        fn base(&self) -> *mut u8 {
            self.view.Value.cast::<u8>()
        }

        fn sequence_word(&self) -> &AtomicU64 {
            // SAFETY: the mapping is page-aligned and at least a header long,
            // so the sequence word is an aligned u64 for this writer's life;
            // every process touches it only atomically.
            unsafe {
                AtomicU64::from_ptr(
                    self.base()
                        .add(secure_prompt::FEED_SEQUENCE_OFFSET)
                        .cast::<u64>(),
                )
            }
        }

        /// Writes every header byte but the sequence word.
        fn write_body(&self) {
            let mut body = [0_u8; FEED_HEADER_BYTES];
            self.header.encode_body_into(&mut body);
            let sequence = secure_prompt::FEED_SEQUENCE_OFFSET;
            // SAFETY: both ranges lie in the mapped header and miss the
            // sequence word, which only `begin` and `end` store.
            unsafe {
                std::ptr::copy_nonoverlapping(body.as_ptr(), self.base(), sequence);
                std::ptr::copy_nonoverlapping(
                    body.as_ptr().add(sequence + 8),
                    self.base().add(sequence + 8),
                    FEED_HEADER_BYTES - sequence - 8,
                );
            }
        }

        /// Opens a write: the odd sequence is stored first, and the Release
        /// fence keeps every later write of the body behind it.
        fn begin(&mut self) {
            self.header.sequence = secure_prompt::seqlock_begin(self.header.sequence);
            self.sequence_word()
                .store(self.header.sequence, Ordering::Relaxed);
            std::sync::atomic::fence(Ordering::Release);
        }

        /// Closes a write: the body is complete before the even sequence is
        /// stored, last, with Release ordering.
        fn end(&mut self) {
            self.write_body();
            self.header.sequence = secure_prompt::seqlock_end(self.header.sequence);
            self.sequence_word()
                .store(self.header.sequence, Ordering::Release);
        }

        fn update(&mut self, change: impl FnOnce(&mut FeedHeader)) {
            self.begin();
            change(&mut self.header);
            self.end();
        }

        fn write_frame(&mut self, frame: FeedFrame, pixels: &[u8]) {
            assert!(pixels.len() as u64 <= self.capacity);
            if let Err(error) = self.commit(FEED_HEADER_BYTES + pixels.len()) {
                tracing::warn!(target: SESSION, error, "secure-desktop bridge: the Deck keeps its last picture");
                return;
            }
            self.begin();
            // SAFETY: the pixels fit the range committed after the header.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    pixels.as_ptr(),
                    self.base().add(FEED_HEADER_BYTES),
                    pixels.len(),
                );
            }
            self.header.frame = Some(frame);
            self.end();
        }
    }

    impl Drop for FeedWriter {
        fn drop(&mut self) {
            // SAFETY: mapped in `create`.
            unsafe {
                let _ = UnmapViewOfFile(self.view);
            }
        }
    }

    /// What the bridge's threads share.
    struct Bridge {
        agent_pid: u32,
        feed: Mutex<FeedWriter>,
        phase: AtomicU8,
        episode: AtomicU64,
        block_desk_input: AtomicBool,
        hooks_live: Arc<AtomicBool>,
    }

    fn phase_code(phase: PromptPhase) -> u8 {
        match phase {
            PromptPhase::Unknown => 0,
            PromptPhase::Desktop => 1,
            PromptPhase::SecurePrompt => 2,
            PromptPhase::Locked => 3,
            PromptPhase::SignIn => 4,
            PromptPhase::WindowsSecurity => 5,
        }
    }

    fn phase_from(code: u8) -> PromptPhase {
        match code {
            1 => PromptPhase::Desktop,
            2 => PromptPhase::SecurePrompt,
            3 => PromptPhase::Locked,
            4 => PromptPhase::SignIn,
            5 => PromptPhase::WindowsSecurity,
            _ => PromptPhase::Unknown,
        }
    }

    // --- Broker -----------------------------------------------------------------

    pub(super) fn supervise_bridge(session_id: u32, agent_pid: u32, identity_binding: &str) {
        // Held for the supervision's life, so the id cannot name another
        // process later.
        // SAFETY: no pointers; the handle is owned below.
        let agent = match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, agent_pid) } {
            Ok(agent) => own(agent),
            Err(error) => {
                tracing::warn!(target: SESSION, agent_pid, %error, "secure-desktop bridge not started: the agent is gone");
                return;
            }
        };
        let pid = agent_pid.to_string();
        let mut restarts = 0u32;
        loop {
            let mut arguments = vec![super::SUBCOMMAND, "--agent-pid", pid.as_str()];
            if super::bridge_signed_in(identity_binding, restarts) {
                arguments.push(super::SIGNED_IN_ARG);
            }
            let started =
                crate::console_recovery::start_local_system_in_session(session_id, &arguments);
            let exit_code = match started {
                Ok((bridge, bridge_pid)) => {
                    tracing::info!(
                        target: SESSION,
                        windows_session_id = session_id,
                        agent_pid,
                        bridge_pid,
                        restarts,
                        "secure-desktop bridge started"
                    );
                    let handles = [raw(&bridge), raw(&agent)];
                    // SAFETY: both handles are live; no timeout.
                    let woke = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                    if woke.0 == WAIT_OBJECT_0.0 + 1 {
                        return;
                    }
                    let mut code = 0u32;
                    // SAFETY: the handle is live; the out-parameter is valid.
                    let _ = unsafe { GetExitCodeProcess(raw(&bridge), &mut code) };
                    format!("exit code {code}")
                }
                Err(error) => error,
            };
            // SAFETY: the handle is live.
            let agent_alive = unsafe { WaitForSingleObject(raw(&agent), 0) } != WAIT_OBJECT_0;
            match super::bridge_ended(agent_alive, restarts) {
                super::BridgeEnded::AgentGone => return,
                super::BridgeEnded::Restart => {
                    restarts += 1;
                    tracing::warn!(
                        target: SESSION,
                        agent_pid,
                        ended = %exit_code,
                        restarts,
                        "secure-desktop bridge ended while its agent lives; starting it again"
                    );
                    std::thread::sleep(super::BRIDGE_RESTART_DELAY);
                }
                super::BridgeEnded::GiveUp => {
                    tracing::warn!(
                        target: SESSION,
                        agent_pid,
                        ended = %exit_code,
                        restarts,
                        "secure-desktop bridge keeps ending; this session goes on without it, and a consent prompt will not reach the Deck"
                    );
                    return;
                }
            }
        }
    }

    // --- The bridge process ------------------------------------------------------

    pub(super) fn run_bridge(agent_pid: u32, signed_in: bool) -> Result<(), String> {
        crate::input::initialize_process_dpi_awareness();
        let session = session_of(std::process::id())?;
        if session_of(agent_pid)? != session {
            return Err(format!(
                "agent {agent_pid} is not in this bridge's session {session}"
            ));
        }
        // SAFETY: no pointers; the handle is owned below.
        let agent = unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                false,
                agent_pid,
            )
        }
        .map_err(|error| format!("OpenProcess(agent {agent_pid}): {error}"))?;
        let agent = own(agent);
        let user_sid = crate::auth::process_user_sid(raw(&agent))?;
        // Reserved, not committed: the Deck's layout is applied later.
        let capacity = secure_prompt::FEED_CAPACITY;
        let feed = FeedWriter::create(
            &secure_prompt::feed_object_name(agent_pid),
            &user_sid,
            capacity,
        )?;
        let bridge = Arc::new(Bridge {
            agent_pid,
            feed: Mutex::new(feed),
            phase: AtomicU8::new(phase_code(PromptPhase::Unknown)),
            episode: AtomicU64::new(0),
            block_desk_input: AtomicBool::new(false),
            hooks_live: Arc::new(AtomicBool::new(false)),
        });
        let pipe = create_pipe(agent_pid, &user_sid)?;
        {
            let bridge = Arc::clone(&bridge);
            std::thread::Builder::new()
                .name("arcen-secure-input".to_string())
                .spawn(move || input_thread(&bridge, pipe))
                .map_err(|error| format!("spawn the input thread: {error}"))?;
        }
        tracing::info!(
            target: SESSION,
            agent_pid,
            windows_session_id = session,
            capacity,
            "secure-desktop bridge ready"
        );

        let started = Instant::now();
        let mut episode: Option<Episode> = None;
        let mut last_phase = PromptPhase::Unknown;
        // Whether the session has shown its own desktop since this bridge
        // started: before, Windows' sign-in UI is a sign-in completing;
        // after, it is the security options (#502).
        let mut reached_desktop = signed_in;
        loop {
            // SAFETY: the handle is live.
            if unsafe { WaitForSingleObject(raw(&agent), 0) } == WAIT_OBJECT_0 {
                break;
            }
            let mut desktop = read_input_desktop();
            reached_desktop |= desktop == InputDesktop::Default;
            if desktop.is_secure() {
                desktop = InputDesktop::secure(secure_desktop_processes(session), reached_desktop);
            }
            // A lock state Windows does not give counts as locked: nothing is
            // served or replayed on it.
            let locked = crate::windows_session::own_session_locked().unwrap_or(true);
            let phase = secure_prompt::prompt_phase(desktop, locked);
            if phase != last_phase {
                tracing::info!(
                    target: SESSION,
                    agent_pid,
                    ?phase,
                    ?desktop,
                    locked,
                    "secure-desktop bridge: the session's input desktop changed"
                );
                last_phase = phase;
            }
            // One episode for each stretch of a secure desktop holding the
            // input of the unlocked session: the desk's hold for each, a copy
            // of the desktop for the Deck only of one it serves (a prompt,
            // the security options), not of a sign-in completing.
            let holds_input = phase.secure_desktop_has_input();
            if episode
                .as_ref()
                .is_some_and(|current| current.phase != phase)
            {
                if let Some(ending) = episode.take() {
                    ending.stop(&bridge);
                }
            }
            if holds_input && episode.is_none() {
                let number = bridge.episode.fetch_add(1, Ordering::AcqRel) + 1;
                episode = Some(Episode::start(&bridge, number, phase));
            }
            if let Some(current) = episode.as_mut() {
                current.sync_hooks(&bridge);
            }
            bridge.phase.store(phase_code(phase), Ordering::Release);
            let heartbeat = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let blocked = bridge.hooks_live.load(Ordering::Acquire);
            let number = bridge.episode.load(Ordering::Acquire);
            if let Ok(mut feed) = bridge.feed.lock() {
                feed.update(|header| {
                    header.desktop = desktop;
                    header.session_locked = locked;
                    header.desk_input_blocked = blocked;
                    header.prompt_episode = number;
                    header.heartbeat_ms = heartbeat;
                    if !phase.serves_secure_desktop() {
                        header.frame = None;
                    }
                });
            }
            std::thread::sleep(WATCH_PERIOD);
        }
        if let Some(ending) = episode.take() {
            ending.stop(&bridge);
        }
        tracing::info!(target: SESSION, agent_pid, "secure-desktop bridge: the agent exited");
        Ok(())
    }

    fn virtual_screen() -> (i32, i32, u32, u32) {
        // SAFETY: no pointers.
        unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                u32::try_from(GetSystemMetrics(SM_CXVIRTUALSCREEN)).unwrap_or(0),
                u32::try_from(GetSystemMetrics(SM_CYVIRTUALSCREEN)).unwrap_or(0),
            )
        }
    }

    /// One secure prompt, security-options screen or sign-in: the capture
    /// thread (not for a sign-in), and the hook thread when the desk's input
    /// is held.
    struct Episode {
        phase: PromptPhase,
        stop: Arc<AtomicBool>,
        capture: Option<std::thread::JoinHandle<()>>,
        hooks: Option<(u32, std::thread::JoinHandle<()>)>,
        /// The hold could not be placed in this episode: not tried again.
        hooks_refused: bool,
    }

    impl Episode {
        fn start(bridge: &Arc<Bridge>, number: u64, phase: PromptPhase) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let capture = if phase.serves_secure_desktop() {
                let bridge = Arc::clone(bridge);
                let stop = Arc::clone(&stop);
                std::thread::Builder::new()
                    .name("arcen-secure-capture".to_string())
                    .spawn(move || capture_thread(&bridge, &stop, number))
                    .ok()
            } else {
                tracing::info!(
                    target: SESSION,
                    episode = number,
                    "secure-desktop bridge: Windows' sign-in screen has the input; it is not a prompt, and nothing is copied for the Deck or replayed"
                );
                None
            };
            let mut episode = Self {
                phase,
                stop,
                capture,
                hooks: None,
                hooks_refused: false,
            };
            episode.sync_hooks(bridge);
            episode
        }

        /// Places or removes the desk's hold when the agent's changes.
        fn sync_hooks(&mut self, bridge: &Bridge) {
            let wanted = bridge.block_desk_input.load(Ordering::Acquire);
            if wanted && self.hooks.is_none() && !self.hooks_refused {
                self.hooks = start_hooks(Arc::clone(&bridge.hooks_live));
                self.hooks_refused = self.hooks.is_none();
            } else if !wanted {
                self.stop_hooks(bridge);
            }
        }

        fn stop_hooks(&mut self, bridge: &Bridge) {
            if let Some((thread_id, join)) = self.hooks.take() {
                // SAFETY: WM_QUIT carries no pointers.
                unsafe {
                    let _ = PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
                }
                let _ = join.join();
            }
            bridge.hooks_live.store(false, Ordering::Release);
        }

        fn stop(mut self, bridge: &Bridge) {
            self.stop.store(true, Ordering::Release);
            if let Some(capture) = self.capture.take() {
                let _ = capture.join();
            }
            self.stop_hooks(bridge);
        }
    }

    // --- Capture ------------------------------------------------------------------

    struct Gdi {
        screen: HDC,
        memory: HDC,
        bitmap: HBITMAP,
        bits: *mut u8,
        width: u32,
        height: u32,
    }

    impl Gdi {
        fn new(width: u32, height: u32) -> Option<Self> {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: i32::try_from(width).ok()?,
                    // Negative: top-down rows.
                    biHeight: -i32::try_from(height).ok()?,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            // SAFETY: the screen DC of this thread's desktop; released on drop.
            let screen = unsafe { GetDC(HWND::default()) };
            if screen.is_invalid() {
                return None;
            }
            // SAFETY: plain GDI object creation; every object is freed on drop.
            unsafe {
                let memory = CreateCompatibleDC(screen);
                let mut bits = std::ptr::null_mut();
                let Ok(bitmap) =
                    CreateDIBSection(memory, &info, DIB_RGB_COLORS, &mut bits, None, 0)
                else {
                    let _ = DeleteDC(memory);
                    ReleaseDC(HWND::default(), screen);
                    return None;
                };
                SelectObject(memory, bitmap);
                Some(Self {
                    screen,
                    memory,
                    bitmap,
                    bits: bits.cast(),
                    width,
                    height,
                })
            }
        }

        fn grab(&mut self, left: i32, top: i32) -> Option<&mut [u8]> {
            let width = i32::try_from(self.width).ok()?;
            let height = i32::try_from(self.height).ok()?;
            // SAFETY: both DCs are live; the DIB covers width by height.
            unsafe {
                BitBlt(
                    self.memory,
                    0,
                    0,
                    width,
                    height,
                    self.screen,
                    left,
                    top,
                    SRCCOPY | CAPTUREBLT,
                )
            }
            .ok()?;
            let length =
                usize::try_from(secure_prompt::frame_bytes(self.width, self.height)).ok()?;
            // SAFETY: the DIB section holds `length` bytes for its life.
            Some(unsafe { std::slice::from_raw_parts_mut(self.bits, length) })
        }
    }

    impl Drop for Gdi {
        fn drop(&mut self) {
            // SAFETY: created in `new`, freed once.
            unsafe {
                let _ = DeleteObject(self.bitmap);
                let _ = DeleteDC(self.memory);
                ReleaseDC(HWND::default(), self.screen);
            }
        }
    }

    fn capture_thread(bridge: &Bridge, stop: &AtomicBool, episode: u64) {
        let mut desktop = ThreadDesktop(None);
        match desktop.attach() {
            Ok(name) => tracing::info!(
                target: SESSION,
                episode,
                desktop = %name,
                "secure-desktop bridge: copying the secure prompt for the Deck"
            ),
            Err(error) => {
                tracing::warn!(target: SESSION, episode, %error, "secure-desktop bridge: the secure desktop could not be opened");
                return;
            }
        }
        let mut gdi: Option<Gdi> = None;
        let mut previous: Vec<u8> = Vec::new();
        let mut counter = 0u64;
        let mut refused_size = None;
        while !stop.load(Ordering::Acquire) {
            let started = Instant::now();
            let (left, top, width, height) = virtual_screen();
            let capacity = bridge.feed.lock().map(|feed| feed.capacity).unwrap_or(0);
            if width == 0 || height == 0 || secure_prompt::frame_bytes(width, height) > capacity {
                if refused_size != Some((width, height)) {
                    tracing::warn!(target: SESSION, width, height, capacity, "secure-desktop bridge: the desktop does not fit the feed; the Deck keeps its last picture");
                    refused_size = Some((width, height));
                }
                std::thread::sleep(CAPTURE_PERIOD);
                continue;
            }
            if gdi
                .as_ref()
                .is_none_or(|gdi| gdi.width != width || gdi.height != height)
            {
                gdi = Gdi::new(width, height);
            }
            if let Some(pixels) = gdi.as_mut().and_then(|gdi| gdi.grab(left, top)) {
                // GDI leaves alpha undefined; the encoders expect opaque BGRA.
                for pixel in pixels.chunks_exact_mut(4) {
                    pixel[3] = 0xff;
                }
                if previous.as_slice() != &*pixels {
                    previous.clear();
                    previous.extend_from_slice(pixels);
                    counter += 1;
                    let frame = FeedFrame {
                        left,
                        top,
                        width,
                        height,
                        stride: width * secure_prompt::FEED_BYTES_PER_PIXEL,
                        counter,
                    };
                    if let Ok(mut feed) = bridge.feed.lock() {
                        feed.write_frame(frame, &previous);
                    }
                    if counter == 1 {
                        tracing::info!(target: SESSION, episode, width, height, "secure-desktop bridge: first picture of the secure prompt");
                    }
                }
            }
            if let Some(rest) = CAPTURE_PERIOD.checked_sub(started.elapsed()) {
                std::thread::sleep(rest);
            }
        }
        drop(gdi);
    }

    // --- The desk's input on the secure desktop -----------------------------------

    static HOOK_MARKER: AtomicU64 = AtomicU64::new(0);

    fn passes(injected: bool, extra_info: usize) -> bool {
        let marker = HOOK_MARKER.load(Ordering::Relaxed);
        // A low-level mouse hook sees only the low 32 bits of the marker.
        injected && (extra_info as u64 & 0xffff_ffff) == (marker & 0xffff_ffff)
    }

    unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            // SAFETY: Windows passes a KBDLLHOOKSTRUCT for HC_ACTION.
            let event = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            if !passes((event.flags.0 & LLKHF_INJECTED.0) != 0, event.dwExtraInfo) {
                return LRESULT(1);
            }
        }
        // SAFETY: forwards the hook call unchanged.
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            // SAFETY: Windows passes a MSLLHOOKSTRUCT for HC_ACTION.
            let event = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            if !passes((event.flags & MOUSE_INJECTED) != 0, event.dwExtraInfo) {
                return LRESULT(1);
            }
        }
        // SAFETY: forwards the hook call unchanged.
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    fn start_hooks(live: Arc<AtomicBool>) -> Option<(u32, std::thread::JoinHandle<()>)> {
        HOOK_MARKER.store(marker() as u64, Ordering::Relaxed);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let join = std::thread::Builder::new()
            .name("arcen-secure-hooks".to_string())
            .spawn(move || {
                let mut desktop = ThreadDesktop(None);
                if let Err(error) = desktop.attach() {
                    tracing::warn!(target: SESSION, %error, "secure-desktop bridge: the desk's input cannot be held on the secure desktop");
                    let _ = ready_tx.send(None);
                    return;
                }
                // SAFETY: low-level hooks need no module of another process;
                // both are removed before the thread ends.
                let hooks = unsafe {
                    (
                        SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), None, 0),
                        SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0),
                    )
                };
                let (Ok(keyboard), Ok(mouse)) = hooks else {
                    tracing::warn!(target: SESSION, "secure-desktop bridge: the desk's input hooks could not be placed on the secure desktop");
                    // SAFETY: unhook whichever was placed.
                    unsafe {
                        if let Ok(hook) = hooks.0 {
                            let _ = UnhookWindowsHookEx(hook);
                        }
                        if let Ok(hook) = hooks.1 {
                            let _ = UnhookWindowsHookEx(hook);
                        }
                    }
                    let _ = ready_tx.send(None);
                    return;
                };
                live.store(true, Ordering::Release);
                let mut message = MSG::default();
                // SAFETY: creates this thread's message queue before its id is
                // handed out, so the WM_QUIT that ends the episode arrives.
                unsafe {
                    let _ = PeekMessageW(&mut message, HWND::default(), 0, 0, PM_NOREMOVE);
                }
                // SAFETY: no pointers.
                let _ = ready_tx.send(Some(unsafe { GetCurrentThreadId() }));
                tracing::info!(target: SESSION, "secure-desktop bridge: the desk's keyboard and mouse are held on the secure desktop");
                // SAFETY: a standard message loop on this thread; WM_QUIT ends it.
                while unsafe { GetMessageW(&mut message, HWND::default(), 0, 0) }.as_bool() {
                    // SAFETY: message came from GetMessageW.
                    unsafe {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
                live.store(false, Ordering::Release);
                // SAFETY: placed above on this thread.
                unsafe {
                    let _ = UnhookWindowsHookEx(keyboard);
                    let _ = UnhookWindowsHookEx(mouse);
                }
            })
            .ok()?;
        match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Some(thread_id)) => Some((thread_id, join)),
            _ => None,
        }
    }

    // --- Input ----------------------------------------------------------------------

    fn create_pipe(agent_pid: u32, user_sid: &str) -> Result<OwnedHandle, String> {
        let descriptor = SecurityDescriptor::from_sddl(&pipe_sddl(user_sid))?;
        let attributes = descriptor.attributes();
        let name = wide(&secure_prompt::pipe_object_name(agent_pid));
        // SAFETY: name and attributes outlive the call; one inbound instance,
        // and FIRST_PIPE_INSTANCE fails closed against a squatter.
        let pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                0,
                64 * 1024,
                0,
                Some(&attributes),
            )
        };
        if pipe.is_invalid() || pipe == INVALID_HANDLE_VALUE {
            return Err(format!(
                "CreateNamedPipeW: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(own(pipe))
    }

    fn read_exact(pipe: HANDLE, buffer: &mut [u8]) -> bool {
        let mut filled = 0usize;
        while filled < buffer.len() {
            let mut read = 0u32;
            // SAFETY: the buffer slice is valid for its length.
            if unsafe { ReadFile(pipe, Some(&mut buffer[filled..]), Some(&mut read), None) }
                .is_err()
                || read == 0
            {
                return false;
            }
            filled += read as usize;
        }
        true
    }

    fn input_thread(bridge: &Bridge, pipe: OwnedHandle) {
        let pipe = raw(&pipe);
        let mut desktop = ThreadDesktop(None);
        let mut attached_episode = 0u64;
        loop {
            // SAFETY: the pipe handle is live for the bridge's life.
            match unsafe { ConnectNamedPipe(pipe, None) } {
                Ok(()) => {}
                Err(error) if error.code() == ERROR_PIPE_CONNECTED.to_hresult() => {}
                Err(error) => {
                    tracing::warn!(target: SESSION, %error, "secure-desktop bridge: ConnectNamedPipe failed");
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                }
            }
            let mut client = 0u32;
            // SAFETY: the out-parameter is valid.
            let identified = unsafe { GetNamedPipeClientProcessId(pipe, &mut client) }.is_ok();
            if !identified || client != bridge.agent_pid {
                tracing::warn!(target: SESSION, client, "secure-desktop bridge: refused a pipe client that is not its agent");
                // SAFETY: the pipe is live.
                unsafe {
                    let _ = DisconnectNamedPipe(pipe);
                }
                continue;
            }
            let mut replayed = 0u64;
            let mut dropped = 0u64;
            let mut record = [0_u8; secure_prompt::BRIDGE_RECORD_BYTES];
            while read_exact(pipe, &mut record) {
                let decoded = match BridgeRecord::decode(&record) {
                    Ok(decoded) => decoded,
                    Err(error) => {
                        tracing::warn!(target: SESSION, ?error, "secure-desktop bridge: refused a record; closing the connection");
                        break;
                    }
                };
                let input = match decoded {
                    BridgeRecord::Hello { block_desk_input } => {
                        bridge
                            .block_desk_input
                            .store(block_desk_input, Ordering::Release);
                        tracing::info!(target: SESSION, block_desk_input, "secure-desktop bridge: the agent says whether the desk's input is held");
                        continue;
                    }
                    BridgeRecord::Mouse {
                        dx,
                        dy,
                        data,
                        flags,
                    } => INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx,
                                dy,
                                mouseData: data as u32,
                                dwFlags: MOUSE_EVENT_FLAGS(flags),
                                time: 0,
                                dwExtraInfo: marker(),
                            },
                        },
                    },
                    BridgeRecord::Key { vk, scan, flags } => INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(vk),
                                wScan: scan,
                                dwFlags: KEYBD_EVENT_FLAGS(flags),
                                time: 0,
                                dwExtraInfo: marker(),
                            },
                        },
                    },
                };
                let phase = phase_from(bridge.phase.load(Ordering::Acquire));
                // The watch samples every 100 ms: read the lock again now,
                // so a lock in between never gets an event on the lock
                // screen.
                let unlocked = crate::windows_session::own_session_locked() == Some(false);
                if !phase.serves_secure_desktop() || !unlocked {
                    dropped += 1;
                    continue;
                }
                let episode = bridge.episode.load(Ordering::Acquire);
                if episode != attached_episode {
                    match desktop.attach() {
                        Ok(_) => attached_episode = episode,
                        Err(error) => {
                            tracing::warn!(target: SESSION, %error, "secure-desktop bridge: input cannot reach the secure desktop");
                            dropped += 1;
                            continue;
                        }
                    }
                }
                // SAFETY: one initialised INPUT; cbsize matches.
                let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
                if sent == 1 {
                    replayed += 1;
                    if replayed == 1 {
                        tracing::info!(target: SESSION, episode, "secure-desktop bridge: replaying the Deck's input on the secure prompt");
                    }
                } else {
                    dropped += 1;
                    // The secure desktop may have been replaced (another
                    // prompt): attach again on the next record.
                    attached_episode = 0;
                }
            }
            tracing::info!(target: SESSION, replayed, dropped, "secure-desktop bridge: its agent disconnected");
            // SAFETY: the pipe is live.
            unsafe {
                let _ = DisconnectNamedPipe(pipe);
            }
        }
    }

    // --- The agent's link ------------------------------------------------------------

    struct Link {
        agent_pid: u32,
        phase: AtomicU8,
        desk_input_blocked: AtomicBool,
        prompt_seen: Mutex<Option<(u64, Instant)>>,
        pipe: Mutex<Option<OwnedHandle>>,
        /// The `block_desk_input` the bridge was last told.
        told_block: AtomicBool,
    }

    static LINK: OnceLock<Arc<Link>> = OnceLock::new();

    pub(super) fn start_agent_link() {
        let link = Arc::clone(LINK.get_or_init(|| {
            Arc::new(Link {
                agent_pid: std::process::id(),
                phase: AtomicU8::new(phase_code(PromptPhase::Unknown)),
                desk_input_blocked: AtomicBool::new(false),
                prompt_seen: Mutex::new(None),
                pipe: Mutex::new(None),
                told_block: AtomicBool::new(false),
            })
        }));
        let _ = std::thread::Builder::new()
            .name("arcen-secure-link".to_string())
            .spawn(move || watch_feed(&link));
    }

    fn watch_feed(link: &Link) {
        let mut feed = arcen_capenc::LiveFeed::new(link.agent_pid);
        let mut opened = false;
        let mut last_phase = PromptPhase::Unknown;
        let mut last_pipe_try: Option<Instant> = None;
        loop {
            let poll = feed.poll();
            if poll.went_stale {
                // The bridge ended (it crashed or was killed): its last
                // header no longer speaks for the session. Capture and
                // desk privacy go back to their own means, and the pipe is
                // let go so a restarted bridge can create it again.
                tracing::warn!(
                    target: SESSION,
                    "secure-desktop bridge stopped (its heartbeat stood still); the agent proves the desk itself again"
                );
                opened = false;
                if let Ok(mut pipe) = link.pipe.lock() {
                    *pipe = None;
                }
            }
            let header = poll.header;
            if header.is_some() && !opened {
                opened = true;
                tracing::info!(target: SESSION, "secure-desktop bridge feed is live");
            }
            let phase = header.map_or(PromptPhase::Unknown, |header| header.phase());
            link.phase.store(phase_code(phase), Ordering::Release);
            link.desk_input_blocked.store(
                header.is_some_and(|header| header.desk_input_blocked),
                Ordering::Release,
            );
            if let Ok(mut seen) = link.prompt_seen.lock() {
                match (phase, header) {
                    (phase, Some(header)) if phase.secure_desktop_has_input() => {
                        if seen.is_none_or(|(episode, _)| episode != header.prompt_episode) {
                            *seen = Some((header.prompt_episode, Instant::now()));
                        }
                    }
                    _ => *seen = None,
                }
            }
            if phase != last_phase {
                tracing::info!(
                    target: SESSION,
                    ?phase,
                    "secure prompt: the session's input desktop changed"
                );
                last_phase = phase;
            }
            if phase.secure_desktop_has_input() {
                super::renew_canary_grace();
            }
            // Connected early, so the bridge knows the desk's hold before a
            // prompt appears.
            if header.is_some()
                && last_pipe_try.is_none_or(|tried| tried.elapsed() >= Duration::from_secs(1))
            {
                last_pipe_try = Some(Instant::now());
                ensure_pipe(link);
            }
            tell_desk_hold(link);
            std::thread::sleep(WATCH_PERIOD);
        }
    }

    fn ensure_pipe(link: &Link) {
        let Ok(mut pipe) = link.pipe.lock() else {
            return;
        };
        if pipe.is_some() {
            return;
        }
        let name = wide(&secure_prompt::pipe_object_name(link.agent_pid));
        // SAFETY: the name outlives the call; no inheritance.
        let Ok(handle) = (unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                GENERIC_WRITE.0 | READ_CONTROL.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                // The bridge may only identify this client, never act as it.
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        }) else {
            return;
        };
        let handle = own(handle);
        if !owned_by_local_system(raw(&handle)) {
            tracing::warn!(target: SESSION, "secure-desktop pipe is not owned by LocalSystem; ignored");
            return;
        }
        let block_desk_input = crate::deskside::desk_input_hooked();
        let hello = BridgeRecord::Hello { block_desk_input }.encode();
        if write_all(raw(&handle), &hello) {
            tracing::info!(target: SESSION, block_desk_input, "secure-desktop bridge connected");
            link.told_block.store(block_desk_input, Ordering::Release);
            *pipe = Some(handle);
        }
    }

    /// Tells a connected bridge when the desk's hold changes (the
    /// attachment ends and the desk gets its keyboard and mouse back).
    fn tell_desk_hold(link: &Link) {
        let block_desk_input = crate::deskside::desk_input_hooked();
        if link.told_block.load(Ordering::Acquire) == block_desk_input {
            return;
        }
        let Ok(mut pipe) = link.pipe.lock() else {
            return;
        };
        let Some(handle) = pipe.as_ref() else {
            return;
        };
        let hello = BridgeRecord::Hello { block_desk_input }.encode();
        if write_all(raw(handle), &hello) {
            link.told_block.store(block_desk_input, Ordering::Release);
        } else {
            *pipe = None;
        }
    }

    fn write_all(pipe: HANDLE, bytes: &[u8]) -> bool {
        let mut written = 0usize;
        while written < bytes.len() {
            let mut count = 0u32;
            // SAFETY: the slice is valid for its length.
            if unsafe { WriteFile(pipe, Some(&bytes[written..]), Some(&mut count), None) }.is_err()
                || count == 0
            {
                return false;
            }
            written += count as usize;
        }
        true
    }

    pub(super) fn agent_phase() -> PromptPhase {
        LINK.get().map_or(PromptPhase::Unknown, |link| {
            phase_from(link.phase.load(Ordering::Acquire))
        })
    }

    pub(super) fn input_desktop_refused() -> bool {
        arcen_capenc::secure_desktop_showing()
    }

    pub(super) fn agent_desk_input_check() -> (DeskInputCheck, bool) {
        let Some(link) = LINK.get() else {
            return (DeskInputCheck::AgentCanary, false);
        };
        let phase = phase_from(link.phase.load(Ordering::Acquire));
        let age = link
            .prompt_seen
            .lock()
            .ok()
            .and_then(|seen| *seen)
            .map_or(0, |(_, since)| {
                u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
            });
        (
            secure_prompt::desk_input_check(phase, age),
            link.desk_input_blocked.load(Ordering::Acquire),
        )
    }

    /// Hands input the agent could not inject to the bridge. Returns whether
    /// the bridge took it.
    pub(crate) fn forward(inputs: &[INPUT]) -> bool {
        let Some(link) = LINK.get() else {
            return false;
        };
        let phase = phase_from(link.phase.load(Ordering::Acquire));
        let Ok(mut pipe) = link.pipe.lock() else {
            return false;
        };
        if secure_prompt::input_route(phase, pipe.is_some())
            != secure_prompt::InputRoute::SecureBridge
        {
            return false;
        }
        let mut bytes = Vec::with_capacity(inputs.len() * secure_prompt::BRIDGE_RECORD_BYTES);
        for input in inputs {
            let record = if input.r#type == INPUT_MOUSE {
                // SAFETY: the union is the mouse member for INPUT_MOUSE.
                let mouse = unsafe { input.Anonymous.mi };
                BridgeRecord::Mouse {
                    dx: mouse.dx,
                    dy: mouse.dy,
                    data: mouse.mouseData as i32,
                    flags: mouse.dwFlags.0,
                }
            } else if input.r#type == INPUT_KEYBOARD {
                // SAFETY: the union is the keyboard member for INPUT_KEYBOARD.
                let key = unsafe { input.Anonymous.ki };
                BridgeRecord::Key {
                    vk: key.wVk.0,
                    scan: key.wScan,
                    flags: key.dwFlags.0,
                }
            } else {
                continue;
            };
            bytes.extend_from_slice(&record.encode());
        }
        let delivered = pipe
            .as_ref()
            .is_some_and(|handle| write_all(raw(handle), &bytes));
        if !delivered {
            *pipe = None;
        }
        delivered
    }
}

#[cfg(windows)]
pub(crate) use platform::forward;

#[cfg(not(windows))]
mod platform {
    use arcen_session::console_session::secure_prompt::{
        self, DeskInputCheck, HostNotice, PromptPhase, RefusedInputTally, TallyNote,
    };

    pub(super) fn supervise_bridge(_session_id: u32, _agent_pid: u32, _identity_binding: &str) {}

    pub(super) fn run_bridge(_agent_pid: u32, _signed_in: bool) -> Result<(), String> {
        Err("the secure-desktop bridge is only available on Windows".to_string())
    }

    pub(super) fn start_agent_link() {}

    pub(super) fn agent_phase() -> PromptPhase {
        PromptPhase::Unknown
    }

    pub(super) fn input_desktop_refused() -> bool {
        false
    }

    pub(super) fn agent_desk_input_check() -> (DeskInputCheck, bool) {
        (DeskInputCheck::AgentCanary, false)
    }

    pub(super) fn secure_desktop_processes(_session: u32) -> secure_prompt::SecureDesktopProcesses {
        secure_prompt::SecureDesktopProcesses::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bridge_takes_exactly_its_agent() {
        let parse =
            |words: &[&str]| parse_arguments(&mut words.iter().map(|word| (*word).to_string()));
        assert_eq!(
            parse(&["--agent-pid", "4242"]),
            Ok(BridgeArguments {
                agent_pid: 4242,
                signed_in: false
            })
        );
        assert_eq!(
            parse(&["--agent-pid", "4242", "--signed-in"]),
            Ok(BridgeArguments {
                agent_pid: 4242,
                signed_in: true
            })
        );
        assert!(parse(&[]).is_err());
        assert!(parse(&["--agent-pid", "0"]).is_err());
        assert!(parse(&["--agent-pid", "x"]).is_err());
        assert!(parse(&["--agent-pid", "1", "--other"]).is_err());
    }

    /// #502 review: a Deck joining a signed-in, unlocked session while the
    /// security options are up must be able to cancel them; only a sign-in
    /// or unlock through the Credential Provider starts on the welcome
    /// screen.
    #[test]
    fn only_a_credential_provider_sign_in_starts_before_the_desktop() {
        assert!(bridge_signed_in("existing_session", 0));
        assert!(!bridge_signed_in("cp_first_login", 0));
        assert!(!bridge_signed_in("cp_exact_console_unlock", 0));
        // Started again after the agent ran: the session has signed in.
        assert!(bridge_signed_in("cp_first_login", 1));
        assert!(bridge_signed_in("cp_exact_console_unlock", BRIDGE_RESTARTS));
    }

    #[test]
    fn a_bridge_that_ends_while_its_agent_lives_is_started_again_a_few_times() {
        assert_eq!(bridge_ended(false, 0), BridgeEnded::AgentGone);
        assert_eq!(bridge_ended(true, 0), BridgeEnded::Restart);
        assert_eq!(
            bridge_ended(true, BRIDGE_RESTARTS - 1),
            BridgeEnded::Restart
        );
        assert_eq!(bridge_ended(true, BRIDGE_RESTARTS), BridgeEnded::GiveUp);
        assert_eq!(bridge_ended(false, BRIDGE_RESTARTS), BridgeEnded::AgentGone);
    }

    #[test]
    fn a_secure_prompt_is_proved_by_the_bridge_hold() {
        assert_eq!(
            desk_hook_verdict(DeskInputCheck::AgentCanary, false),
            DeskHookVerdict::Probe
        );
        assert_eq!(
            desk_hook_verdict(DeskInputCheck::Settling, false),
            DeskHookVerdict::Held
        );
        assert_eq!(
            desk_hook_verdict(DeskInputCheck::Bridge, true),
            DeskHookVerdict::Held
        );
        assert_eq!(
            desk_hook_verdict(DeskInputCheck::Bridge, false),
            DeskHookVerdict::Unheld
        );
    }
}
