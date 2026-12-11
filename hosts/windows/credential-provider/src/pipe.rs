// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Credential Provider side of the SYSTEM-only broker control pipe.
//!
//! When LogonUI `Advise`s the provider, [`CredentialPipe::start`] launches a
//! background thread that connects to the broker's named pipe, verifies the
//! server is running as **SYSTEM** (fail-closed), publishes a fresh per-Advise
//! ephemeral public key + challenge via `Ready`, and blocks for exactly one
//! sealed credential push. On a valid push it decrypts the credential (single
//! use, see [`arcen_cp_ipc::cp_session`]), stores it in the shared
//! [`crate::fields::CredentialFields`] as a one-shot autologon, and — outside
//! any lock — signals `ICredentialProviderEvents::CredentialsChanged` through a
//! thread-agile reference so LogonUI re-queries and auto-submits the tile once.
//!
//! `UnAdvise` (or provider teardown) signals the worker's stop event and
//! returns at once; it never joins the worker, which may itself be calling
//! into LogonUI's apartment (`CredentialsChanged`). The worker alone owns its
//! pipe handle and does overlapped I/O that waits on the stop event too, so a
//! stop at any moment (even before the pipe is open) ends it promptly; it
//! holds its own reference on this DLL until it has exited. All I/O and
//! decryption logic that can be reasoned about without Windows lives in the pure
//! [`arcen_cp_ipc`] crate and is unit-tested there; this module is the thin,
//! Windows-only transport + COM notification glue.

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Duration;

use windows::core::{AgileReference, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, FreeLibrary, ERROR_IO_PENDING, HANDLE, HMODULE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0,
};
use windows::Win32::Security::{
    CreateWellKnownSid, EqualSid, GetTokenInformation, TokenUser, WinLocalSystemSid, PSID,
    TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_OVERLAPPED,
    FILE_SHARE_MODE, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::{
    FreeLibraryAndExitThread, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
};
use windows::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
    SetEvent, WaitForMultipleObjects, WaitForSingleObject, INFINITE, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::UI::Shell::ICredentialProviderEvents;

use arcen_cp_ipc::cp_session::{provider_serve, CredentialSession, ProviderIdentity};
use arcen_cp_ipc::transport::StreamFrames;
use arcen_cp_ipc::{image_basename_matches, UsageScenario, CP_PIPE_NAME};

use crate::credential::SharedFields;
use crate::provider::ProviderUsage;
use crate::secret::SecretWide;

const FILE_SHARE_NONE: FILE_SHARE_MODE = FILE_SHARE_MODE(0);
const GENERIC_READ_WRITE: u32 = 0x8000_0000 | 0x4000_0000;

/// The broker image the pipe server is expected to run as. Verified best-effort;
/// the SYSTEM token check is the mandatory gate (see [`verify_server`]).
const EXPECTED_BROKER_IMAGE: &str = "arcen-pier.exe";

/// Single-use decryption window per connection. The recipient is also consumed
/// on first use, so this only bounds how long one published `Ready` is valid.
const SESSION_EXPIRY_MS: u64 = 5 * 60 * 1000;

/// A pushed plaintext credential should be consumed by LogonUI immediately.
/// Profile creation may take minutes, but the password must not remain armed
/// for that entire wait.
const ARMED_CREDENTIAL_TTL: Duration = Duration::from_secs(30);

/// Backoff between (re)connect attempts while the provider stays advised.
const RECONNECT_BACKOFF: Duration = Duration::from_millis(500);

/// How long `CreateFile`/`WaitNamedPipe` waits for a pipe instance to be free.
const CONNECT_WAIT_MS: u32 = 2_000;

/// Owns the background pipe worker for one Advise lifecycle.
pub struct CredentialPipe {
    /// The running worker's stop signal; the worker itself is detached.
    worker: Option<Arc<StopSignal>>,
}

/// A manual-reset event that, once set, stays set: one Advise lifecycle's
/// stop. The worker waits on it beside every pipe operation, and checks it
/// before it arms or notifies anything, so a stopped worker never acts.
pub(crate) struct StopSignal(HANDLE);

// SAFETY: an event handle may be waited on and set from any thread; it is
// closed only by the last owner (`Drop`).
unsafe impl Send for StopSignal {}
// SAFETY: as above; every operation on it is a thread-safe kernel call.
unsafe impl Sync for StopSignal {}

impl StopSignal {
    pub(crate) fn new() -> Result<Self, String> {
        // SAFETY: an unnamed manual-reset event, initially clear.
        unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map(Self)
            .map_err(|error| format!("create the CP stop event: {error}"))
    }

    /// Stops the worker. Idempotent; never waits.
    pub(crate) fn set(&self) {
        // SAFETY: a live event handle owned by this signal.
        let _ = unsafe { SetEvent(self.0) };
    }

    pub(crate) fn is_set(&self) -> bool {
        // SAFETY: a live event handle; a zero timeout only polls.
        let state = unsafe { WaitForSingleObject(self.0, 0) };
        state == WAIT_OBJECT_0
    }

    /// Waits up to `timeout` for the stop; whether it came.
    fn wait(&self, timeout: Duration) -> bool {
        let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: a live event handle.
        let state = unsafe { WaitForSingleObject(self.0, millis) };
        state == WAIT_OBJECT_0
    }
}

impl Drop for StopSignal {
    fn drop(&mut self) {
        // SAFETY: the last owner closes the event once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

impl CredentialPipe {
    pub fn new() -> Self {
        Self { worker: None }
    }

    /// Start (or restart) the worker for a freshly-advised provider.
    pub fn start(
        &mut self,
        fields: SharedFields,
        events: &ICredentialProviderEvents,
        context: usize,
        usage: ProviderUsage,
    ) {
        self.stop_worker();
        let agile = match AgileReference::new(events) {
            Ok(agile) => agile,
            Err(error) => {
                crate::log::debug(&format!("could not marshal CP events: {error}"));
                return;
            }
        };
        let stop = match StopSignal::new() {
            Ok(stop) => Arc::new(stop),
            Err(error) => {
                crate::log::debug(&error);
                return;
            }
        };
        let scenario = match usage {
            ProviderUsage::Logon => UsageScenario::Logon,
            ProviderUsage::UnlockWorkstation => UsageScenario::UnlockWorkstation,
        };
        // The worker keeps this DLL loaded until it has exited, however long
        // after UnAdvise that is; it releases the reference as it exits.
        let module = match pin_current_module() {
            Ok(module) => module,
            Err(error) => {
                crate::log::debug(&format!(
                    "could not pin the CP module for its worker: {error}"
                ));
                return;
            }
        };
        let module_raw = module.0 as isize;
        let params = WorkerParams {
            fields,
            agile,
            context,
            scenario,
            clsid: crate::registration::CLSID_STRING.to_string(),
            stop: Arc::clone(&stop),
        };
        match std::thread::Builder::new()
            .name("arcen-cp-client".to_string())
            .spawn(move || {
                worker_main(params);
                // SAFETY: the reference pinned for this worker; released and
                // the thread ended atomically, so no DLL code runs after it.
                unsafe { FreeLibraryAndExitThread(HMODULE(module_raw as *mut _), 0) }
            }) {
            // Detached: stopping never joins it (see `stop`).
            Ok(_detached) => self.worker = Some(stop),
            Err(error) => {
                // SAFETY: the worker did not start; this thread still owns the pin.
                let _ = unsafe { FreeLibrary(module) };
                crate::log::debug(&format!("could not spawn CP pipe worker: {error}"));
            }
        }
    }

    /// Stop the worker: set its stop event and return. It is never joined
    /// here, because it may be calling `CredentialsChanged` into the very
    /// apartment that is calling `UnAdvise`; it ends its pipe I/O on the
    /// event, arms and notifies nothing more, and exits on its own.
    /// Idempotent and safe to call from `UnAdvise` and `Drop`.
    pub fn stop(&mut self) {
        self.stop_worker();
    }

    fn stop_worker(&mut self) {
        if let Some(stop) = self.worker.take() {
            stop.set();
        }
    }
}

impl Default for CredentialPipe {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for CredentialPipe {
    fn drop(&mut self) {
        self.stop_worker();
    }
}

struct WorkerParams {
    fields: SharedFields,
    agile: AgileReference<ICredentialProviderEvents>,
    context: usize,
    scenario: UsageScenario,
    clsid: String,
    stop: Arc<StopSignal>,
}

fn worker_main(params: WorkerParams) {
    // Initialize COM so the agile reference can be resolved on this thread. Track
    // whether we owe a matching CoUninitialize.
    // SAFETY: no COM object is passed; multithreaded apartment is requested.
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_owned = com.is_ok();

    while !params.stop.is_set() {
        match connect_and_serve(&params) {
            Ok(true) => {
                // A credential was armed; loop to serve any retry within this
                // Advise lifecycle (each push uses a fresh single-use session).
            }
            Ok(false) => {}
            Err(detail) => {
                crate::log::debug(&format!("CP pipe attempt ended: {detail}"));
            }
        }
        if params.stop.wait(RECONNECT_BACKOFF) {
            break;
        }
    }

    // The agile reference and the fields go before COM does.
    drop(params);
    if com_owned {
        // SAFETY: balanced with the successful CoInitializeEx above.
        unsafe { CoUninitialize() };
    }
}

/// Connect, verify the server, serve exactly one push, and (on success) arm the
/// autologon and notify LogonUI. Returns `Ok(true)` if a credential was armed.
fn connect_and_serve(params: &WorkerParams) -> Result<bool, String> {
    let conn = connect_verified(&params.stop)?;
    let mut frames = StreamFrames::new(conn);
    let mut session = CredentialSession::generate(now_ms().saturating_add(SESSION_EXPIRY_MS))
        .map_err(|error| format!("generate CP session: {error}"))?;
    // SAFETY: GetCurrentProcessId has no failure mode and no arguments.
    let pid = unsafe { GetCurrentProcessId() };
    let identity = ProviderIdentity {
        clsid: params.clsid.clone(),
        usage: params.scenario,
        pid,
    };

    match provider_serve(
        &mut frames,
        &mut session,
        &identity,
        &now_ms,
        |request_id, payload| arm_and_notify(params, request_id, &payload),
    ) {
        Ok(()) => Ok(true),
        Err(error) => Err(error.to_string()),
    }
}

/// Store the decrypted credential as a one-shot autologon, then signal
/// `CredentialsChanged` outside the fields lock.
fn arm_and_notify(
    params: &WorkerParams,
    request_id: u64,
    payload: &arcen_cp_ipc::CredentialPayload,
) -> Result<(), String> {
    // A stopped (unadvised) provider arms nothing: the broker is told the
    // push was not armed.
    if params.stop.is_set() {
        return Err("the provider was unadvised".to_string());
    }
    let expires_at_ms = now_ms().saturating_add(ARMED_CREDENTIAL_TTL.as_millis() as u64);

    // A newly accepted push supersedes every earlier pending credential even if
    // native arming setup later fails. The stop is checked again under the
    // fields lock: a newer Advise's worker only starts after this one's stop
    // is set, so a stopped worker never clears what that worker armed.
    {
        let mut fields = match params.fields.lock() {
            Ok(fields) => fields,
            Err(poisoned) => poisoned.into_inner(),
        };
        if params.stop.is_set() {
            return Err("the provider was unadvised".to_string());
        }
        fields.clear_autologon();
    }

    let username = payload.username().to_string();
    let password = SecretWide::from_text(payload.password());
    let expiry_fields = Arc::clone(&params.fields);
    let module = match pin_current_module() {
        Ok(module) => module,
        Err(error) => {
            return Err(format!("pin credential-provider module: {error}"));
        }
    };
    let module_raw = module.0 as isize;
    let expiry = std::thread::Builder::new()
        .name("arcen-cp-expiry".to_string())
        .spawn(move || {
            std::thread::sleep(ARMED_CREDENTIAL_TTL);
            let expired = match expiry_fields.lock() {
                Ok(mut fields) => fields.clear_autologon_request(request_id),
                Err(poisoned) => poisoned.into_inner().clear_autologon_request(request_id),
            };
            if expired {
                crate::log::debug("expired an unconsumed broker credential");
            }
            drop(expiry_fields);
            // SAFETY: `module` is the extra reference acquired specifically for
            // this worker. The API releases it and terminates the current thread
            // atomically, so no DLL instruction executes after the final release.
            unsafe { FreeLibraryAndExitThread(HMODULE(module_raw as *mut _), 0) };
        });
    if let Err(error) = expiry {
        // SAFETY: the worker did not start, so this thread still owns the pin.
        let _ = unsafe { FreeLibrary(module) };
        return Err(format!("start credential-expiry worker: {error}"));
    }
    {
        // Hold the lock only long enough to atomically swap in the credential,
        // and only while this worker is still advised (see above).
        let mut fields = match params.fields.lock() {
            Ok(fields) => fields,
            Err(poisoned) => poisoned.into_inner(),
        };
        if params.stop.is_set() {
            return Err("the provider was unadvised".to_string());
        }
        fields.arm_autologon(username, password, request_id, expires_at_ms);
    }
    // Notify LogonUI *after* releasing the lock so its re-query cannot re-enter
    // us while we hold the fields mutex; never after UnAdvise.
    let notify_result = if params.stop.is_set() {
        Err("the provider was unadvised".to_string())
    } else {
        notify(params)
    };
    if let Err(error) = notify_result {
        match params.fields.lock() {
            Ok(mut fields) => {
                fields.clear_autologon_request(request_id);
            }
            Err(poisoned) => {
                poisoned.into_inner().clear_autologon_request(request_id);
            }
        }
        return Err(error);
    }
    crate::log::debug(&format!("armed broker credential request={request_id}"));
    Ok(())
}

/// `CredentialsChanged` through the worker's agile reference.
fn notify(params: &WorkerParams) -> Result<(), String> {
    match params.agile.resolve() {
        Ok(events) => {
            // SAFETY: `events` is a valid apartment-local proxy for the LogonUI
            // callback; the advise context is passed back verbatim.
            unsafe { events.CredentialsChanged(params.context) }
                .map_err(|error| format!("CredentialsChanged: {error}"))
        }
        Err(error) => Err(format!("resolve CP events: {error}")),
    }
}

fn pin_current_module() -> Result<HMODULE, String> {
    let mut module = HMODULE::default();
    let address = arm_and_notify as *const () as *const u16;
    // SAFETY: FROM_ADDRESS interprets the pointer as an address within this DLL,
    // not as a string. Omitting UNCHANGED_REFCOUNT acquires one module reference.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
            PCWSTR(address),
            &mut module,
        )
    }
    .map_err(|error| format!("GetModuleHandleExW(FROM_ADDRESS): {error}"))?;
    if module.is_invalid() {
        Err("GetModuleHandleExW returned an invalid module".to_string())
    } else {
        Ok(module)
    }
}

/// Open the broker pipe and confirm the server is SYSTEM. Fails closed.
fn connect_verified(stop: &Arc<StopSignal>) -> Result<PipeConn, String> {
    let conn = connect(CP_PIPE_NAME, stop)?;
    verify_server(conn.handle)?;
    Ok(conn)
}

/// Open the pipe `name` for overlapped I/O that `stop` ends.
fn connect(name: &str, stop: &Arc<StopSignal>) -> Result<PipeConn, String> {
    let name = wide(name);
    // Best-effort wait for a free instance; ignore its result and let CreateFile
    // report the real outcome.
    // SAFETY: `name` is a NUL-terminated wide string.
    let _ = unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), CONNECT_WAIT_MS) };
    if stop.is_set() {
        return Err("stopped".to_string());
    }

    // SAFETY: `name` is NUL-terminated; no security attributes/template handle.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            GENERIC_READ_WRITE,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            // SECURITY_IDENTIFICATION caps what the pipe server may do with
            // this connection's token: it can learn who we are and check our
            // group membership, but it cannot impersonate us.
            //
            // This client runs inside LogonUI.exe as SYSTEM. Without the flag,
            // Windows offers the connection at SecurityImpersonation, so
            // whichever process owns the pipe name can call
            // ImpersonateNamedPipeClient and act as SYSTEM — the classic
            // named-pipe impersonation escalation. The name is only guaranteed
            // to be ours while the broker holds it, and the DLL stays
            // registered across service stops, crashes and upgrades, so the
            // window is real.
            //
            // verify_server (connect_verified) does not close this on its own: it runs after
            // CreateFileW returns, and by then the impersonation context
            // already exists. A verdict reached afterwards cannot take back a
            // token that has already been handed over. This flag is what
            // prevents it being handed over at all, and costs nothing, because
            // we never want the broker to impersonate us.
            FILE_FLAGS_AND_ATTRIBUTES(
                SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0 | FILE_FLAG_OVERLAPPED.0,
            ),
            None,
        )
    }
    .map_err(|error| format!("open broker pipe: {error}"))?;
    if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
        return Err("broker pipe handle is invalid".to_string());
    }

    // From here the connection owns the handle and closes it on every path.
    PipeConn::new(handle, Arc::clone(stop))
}

/// Confirm the pipe server process is running as SYSTEM (mandatory) and, if the
/// image path is resolvable, that it is the configured broker (best-effort).
fn verify_server(pipe: HANDLE) -> Result<(), String> {
    let mut server_pid = 0u32;
    // SAFETY: pipe is a live client handle; server_pid is a valid out-param.
    unsafe { GetNamedPipeServerProcessId(pipe, &mut server_pid) }
        .map_err(|error| format!("GetNamedPipeServerProcessId: {error}"))?;

    // SAFETY: pid came from the kernel; limited-information access suffices.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, server_pid) }
        .map_err(|error| format!("OpenProcess(server pid {server_pid}): {error}"))?;
    let process = OwnedHandle(process);

    if !process_is_system(process.0)? {
        return Err("pipe server is not running as SYSTEM".to_string());
    }
    // Image check is advisory: a renamed broker binary must not lock out a
    // SYSTEM-verified server, but a mismatch is logged.
    match query_image_name(process.0) {
        Ok(image) if !image_basename_matches(&image, EXPECTED_BROKER_IMAGE) => {
            crate::log::debug(&format!(
                "pipe server image {image:?} differs from expected broker; proceeding on SYSTEM check"
            ));
        }
        Ok(_) => {}
        Err(error) => crate::log::debug(&format!("could not read server image: {error}")),
    }
    Ok(())
}

fn process_is_system(process: HANDLE) -> Result<bool, String> {
    let mut token = HANDLE::default();
    // SAFETY: process is a live handle; token is a valid out-param.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }
        .map_err(|error| format!("OpenProcessToken: {error}"))?;
    let token = OwnedHandle(token);

    let mut bytes = 0u32;
    // SAFETY: sizing call with no output buffer.
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut bytes) };
    if bytes < std::mem::size_of::<TOKEN_USER>() as u32 {
        return Err("GetTokenInformation(TokenUser) sizing failed".to_string());
    }
    let mut storage = vec![0u8; bytes as usize];
    // SAFETY: storage has at least the sized byte count and holds a TOKEN_USER.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(storage.as_mut_ptr().cast()),
            bytes,
            &mut bytes,
        )
    }
    .map_err(|error| format!("GetTokenInformation(TokenUser): {error}"))?;
    // SAFETY: storage holds a TOKEN_USER whose Sid points within it.
    let user_sid = unsafe { (*(storage.as_ptr().cast::<TOKEN_USER>())).User.Sid };

    let mut system = vec![0u8; 128];
    let mut system_len = system.len() as u32;
    // SAFETY: system buffer/len are valid out-params for the well-known SID.
    unsafe {
        CreateWellKnownSid(
            WinLocalSystemSid,
            None,
            PSID(system.as_mut_ptr().cast()),
            &mut system_len,
        )
    }
    .map_err(|error| format!("CreateWellKnownSid(SYSTEM): {error}"))?;

    // SAFETY: both SIDs are valid and live for the comparison.
    Ok(unsafe { EqualSid(user_sid, PSID(system.as_ptr() as *mut _)) }.is_ok())
}

fn query_image_name(process: HANDLE) -> Result<String, String> {
    let mut buffer = vec![0u16; 1024];
    let mut size = buffer.len() as u32;
    // SAFETY: process is a live handle; buffer/size are valid out-params.
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buffer.as_mut_ptr()),
            &mut size,
        )
    }
    .map_err(|error| format!("QueryFullProcessImageNameW: {error}"))?;
    Ok(String::from_utf16_lossy(&buffer[..size as usize]))
}

/// The worker's byte stream over the broker pipe: it alone owns the handle,
/// and every read and write is overlapped I/O that also waits on the stop
/// event, so a stop ends it at once, wherever the worker is.
struct PipeConn {
    handle: HANDLE,
    /// The manual-reset event each operation completes on.
    io_event: HANDLE,
    stop: Arc<StopSignal>,
}

// SAFETY: the connection uniquely owns its pipe and event handles, which
// any thread may use; it is used by one thread at a time (`&mut self`).
unsafe impl Send for PipeConn {}

impl PipeConn {
    /// Takes ownership of `handle` (closed on every path).
    fn new(handle: HANDLE, stop: Arc<StopSignal>) -> Result<Self, String> {
        // SAFETY: an unnamed manual-reset event, initially clear.
        match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(io_event) => Ok(Self {
                handle,
                io_event,
                stop,
            }),
            Err(error) => {
                // SAFETY: the pipe handle is owned here and closed once.
                unsafe {
                    let _ = CloseHandle(handle);
                }
                Err(format!("create the CP I/O event: {error}"))
            }
        }
    }

    /// Runs one overlapped operation to completion, or cancels it when the
    /// stop event is set first.
    fn complete(
        &self,
        start: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> std::io::Result<u32> {
        if self.stop.is_set() {
            return Err(stopped());
        }
        let mut overlapped = OVERLAPPED {
            hEvent: self.io_event,
            ..OVERLAPPED::default()
        };
        let pending = match start(std::ptr::addr_of_mut!(overlapped)) {
            Ok(()) => false,
            Err(error) if error.code() == ERROR_IO_PENDING.to_hresult() => true,
            Err(error) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    error.to_string(),
                ))
            }
        };
        if pending {
            // SAFETY: both handles are live for the wait.
            let woke =
                unsafe { WaitForMultipleObjects(&[self.io_event, self.stop.0], false, INFINITE) };
            if woke != WAIT_OBJECT_0 {
                // Stopped (or the wait failed): cancel, then wait for the
                // cancellation, so nothing still writes into `overlapped` or
                // the buffer once this returns.
                let mut ignored = 0u32;
                // SAFETY: the operation started above on this handle.
                unsafe {
                    let _ = CancelIoEx(self.handle, Some(std::ptr::addr_of!(overlapped)));
                    let _ = GetOverlappedResult(self.handle, &overlapped, &mut ignored, true);
                }
                return Err(stopped());
            }
        }
        let mut transferred = 0u32;
        // SAFETY: the operation on this handle has completed.
        unsafe { GetOverlappedResult(self.handle, &overlapped, &mut transferred, true) }.map_err(
            |error| std::io::Error::new(std::io::ErrorKind::BrokenPipe, error.to_string()),
        )?;
        Ok(transferred)
    }
}

fn stopped() -> std::io::Error {
    // Not `Interrupted`: std's `read_exact` and `write_all`, which the frame
    // transport uses, retry that forever.
    std::io::Error::new(
        std::io::ErrorKind::ConnectionAborted,
        "the provider was unadvised",
    )
}

impl Read for PipeConn {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let handle = self.handle;
        let read = self.complete(|overlapped| {
            // SAFETY: a live handle opened for overlapped I/O; the buffer
            // outlives the operation: `complete` returns only once it
            // finished or its cancellation did.
            unsafe { ReadFile(handle, Some(buffer), None, Some(overlapped)) }
        })?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "pipe closed",
            ));
        }
        Ok(read as usize)
    }
}

impl Write for PipeConn {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let handle = self.handle;
        let written = self.complete(|overlapped| {
            // SAFETY: a live handle opened for overlapped I/O; the buffer
            // outlives the operation (see `complete`).
            unsafe { WriteFile(handle, Some(buffer), None, Some(overlapped)) }
        })?;
        Ok(written as usize)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for PipeConn {
    fn drop(&mut self) {
        // SAFETY: this connection uniquely owns both handles; no operation
        // is outstanding once `complete` has returned.
        unsafe {
            let _ = CloseHandle(self.handle);
            let _ = CloseHandle(self.io_event);
        }
    }
}

/// A plain owned kernel HANDLE closed on drop.
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: this guard uniquely owns the handle.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::ERROR_PIPE_CONNECTED;
    use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    /// A pipe server of this test's own (default security), and its name.
    fn server(tag: &str) -> (OwnedHandle, String) {
        let name = format!(
            r"\\.\pipe\arcen-cp-worker-test-{tag}-{}",
            std::process::id()
        );
        let wide_name = wide(&name);
        // SAFETY: a NUL-terminated name; default security for the test.
        let pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(wide_name.as_ptr()),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                4096,
                4096,
                0,
                None,
            )
        };
        assert!(!pipe.is_invalid() && pipe != INVALID_HANDLE_VALUE);
        (OwnedHandle(pipe), name)
    }

    fn accept(pipe: &OwnedHandle) {
        // SAFETY: the server instance this test created.
        if let Err(error) = unsafe { ConnectNamedPipe(pipe.0, None) } {
            assert_eq!(error.code(), ERROR_PIPE_CONNECTED.to_hresult());
        }
    }

    /// What a stopped worker's frame transport returns, through the same
    /// `StreamFrames` (std `read_exact`/`write_all`) the worker uses.
    fn frames_end(result: Result<(), arcen_cp_ipc::TransportError>) -> bool {
        result.is_err()
    }

    #[test]
    fn a_stop_ends_a_frame_read_the_server_never_answers() {
        let (pipe, name) = server("silent");
        let stop = Arc::new(StopSignal::new().expect("stop"));
        let conn = connect(&name, &stop).expect("connect");
        accept(&pipe);
        let (read_tx, read_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut frames = StreamFrames::new(conn);
            let _ = read_tx.send(frames_end(
                arcen_cp_ipc::FrameIo::read_message(&mut frames).map(|_| ()),
            ));
        });
        assert!(read_rx.recv_timeout(Duration::from_millis(300)).is_err());
        stop.set();
        let ended = read_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("the stop ends the frame read");
        assert!(ended);
        reader.join().expect("reader");
    }

    #[test]
    fn a_stop_before_the_read_starts_never_blocks() {
        // The race the shared handle lost: a stop that comes before the
        // worker's first read on a just-opened pipe.
        let (pipe, name) = server("early");
        let stop = Arc::new(StopSignal::new().expect("stop"));
        let conn = connect(&name, &stop).expect("connect");
        accept(&pipe);
        stop.set();
        let (read_tx, read_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut frames = StreamFrames::new(conn);
            let _ = read_tx.send(frames_end(
                arcen_cp_ipc::FrameIo::read_message(&mut frames).map(|_| ()),
            ));
        });
        assert_eq!(read_rx.recv_timeout(Duration::from_secs(1)), Ok(true));
        reader.join().expect("reader");
        assert!(
            connect(&name, &stop).is_err(),
            "a stopped worker opens nothing"
        );
    }

    #[test]
    fn a_stop_ends_a_write_the_server_never_drains() {
        let (pipe, name) = server("full");
        let stop = Arc::new(StopSignal::new().expect("stop"));
        let mut conn = connect(&name, &stop).expect("connect");
        accept(&pipe);
        let (write_tx, write_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            // Far more than the 4 KiB pipe buffer: the write waits for a
            // reader that never comes.
            let _ = write_tx.send(conn.write_all(&vec![0u8; 1 << 20]).is_err());
        });
        assert!(write_rx.recv_timeout(Duration::from_millis(300)).is_err());
        stop.set();
        assert_eq!(
            write_rx.recv_timeout(Duration::from_secs(2)),
            Ok(true),
            "the stop ends the write"
        );
        writer.join().expect("writer");
    }

    #[test]
    fn bytes_cross_the_overlapped_connection_both_ways() {
        let (pipe, name) = server("bytes");
        let stop = Arc::new(StopSignal::new().expect("stop"));
        let mut conn = connect(&name, &stop).expect("connect");
        accept(&pipe);
        conn.write_all(b"ready").expect("write");
        let mut got = [0u8; 5];
        let mut read = 0u32;
        // SAFETY: the server end, synchronous; `got` outlives the call.
        unsafe { ReadFile(pipe.0, Some(&mut got), Some(&mut read), None) }.expect("server read");
        assert_eq!(&got[..read as usize], b"ready");
        let mut written = 0u32;
        // SAFETY: as above.
        unsafe { WriteFile(pipe.0, Some(b"push"), Some(&mut written), None) }
            .expect("server write");
        let mut buffer = [0u8; 4];
        conn.read_exact(&mut buffer).expect("read");
        assert_eq!(&buffer, b"push");
    }
}
