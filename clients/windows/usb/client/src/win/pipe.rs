// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Deck's end of `\\.\pipe\arcen-usb-component`.
//!
//! - Opened with exactly the rights the service's DACL grants interactive
//!   users (`0x0012_018B`: read and write data, attributes, `READ_CONTROL`,
//!   `SYNCHRONIZE`), never `GENERIC_WRITE`.
//! - Opened with `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`: the
//!   server may learn who the Deck is, but can never act as the user.
//! - Accepted only when the process serving it
//!   (`GetNamedPipeServerProcessId`) is the process the service control
//!   manager started as `ArcenUsbComponent` and reports running. While that
//!   process lives no other process can hold its PID, the service keeps a
//!   pipe instance at all times, and users cannot create instances, so an
//!   impostor can neither hold the name nor pass this check.

use arcen_deck_core::runtime::usb_component::{ComponentClient, open_component};
use arcen_usb_bridge::component_ipc::CaptureRequest;
use arcen_usb_bridge::winusb_package::PIPE_NAME;
use tokio::net::windows::named_pipe::NamedPipeClient;
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, HANDLE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT,
};
use windows::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
use windows::core::PCWSTR;

use super::{OwnedHandle, scm, wide};
use crate::{PEER, PLATFORM};

/// The rights the pipe's DACL grants interactive users.
const PIPE_ACCESS: u32 = 0x0012_018B;
/// How long a busy pipe is waited for once (a previous session ending).
const BUSY_WAIT_MS: u32 = 2_000;

/// Opens the pipe, proves the service serves it, and asks the component for
/// the device `request` names (an older component is asked the old way for
/// a tablet only; `open_component`).
pub(crate) async fn connect(
    request: &CaptureRequest,
) -> Result<ComponentClient<NamedPipeClient>, String> {
    open_component(verified, PEER, request).await
}

/// A verified pipe handle on its way from the blocking pool to the runtime.
struct VerifiedPipe(OwnedHandle);
// SAFETY: a pipe handle is a kernel object reference usable from any thread;
// it is owned by exactly one `VerifiedPipe` and closed once.
unsafe impl Send for VerifiedPipe {}

/// One verified pipe instance. The busy-pipe wait and the service query
/// block, so they run on the blocking pool, never on an async worker
/// (#718 R6-09); the handle is adopted here, in the runtime's I/O context.
async fn verified() -> Result<NamedPipeClient, String> {
    #[allow(
        clippy::disallowed_methods,
        reason = "bounded (one BUSY_WAIT_MS wait and one service query); a handle opened after \
                  the caller gave up is closed when the task ends"
    )]
    let VerifiedPipe(handle) = tokio::task::spawn_blocking(|| {
        let handle = open()?;
        verify_server(handle.0)?;
        Ok::<_, String>(VerifiedPipe(handle))
    })
    .await
    .map_err(|error| format!("open the {PEER} pipe: {error}"))??;
    let raw = handle.0.0;
    std::mem::forget(handle);
    // SAFETY: `raw` is an overlapped pipe handle we own; tokio takes
    // ownership (and closes it on error).
    unsafe { NamedPipeClient::from_raw_handle(raw) }
        .map_err(|error| format!("attach the {PEER} pipe: {error}"))
}

fn open() -> Result<OwnedHandle, String> {
    let name = wide(PIPE_NAME);
    for attempt in 0..2 {
        // SAFETY: opens an existing pipe by NUL-terminated name.
        let opened = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                PIPE_ACCESS,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                HANDLE::default(),
            )
        };
        match opened {
            Ok(handle) => return Ok(OwnedHandle(handle)),
            Err(error) if error.code() == ERROR_PIPE_BUSY.to_hresult() && attempt == 0 => {
                // SAFETY: waits for an instance of the named pipe.
                let _ = unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), BUSY_WAIT_MS) };
            }
            Err(error) if error.code() == ERROR_PIPE_BUSY.to_hresult() => {
                return Err(format!("the {PEER} is serving another Deck session"));
            }
            Err(error) if error.code() == ERROR_FILE_NOT_FOUND.to_hresult() => {
                return Err(format!(
                    "the {PEER} is not answering. {}",
                    crate::component_state().guidance(PLATFORM)
                ));
            }
            Err(error) if error.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                return Err(format!(
                    "Windows refused the {PEER} pipe: only a user signed in at this PC can use \
                     Native tablet"
                ));
            }
            Err(error) => return Err(format!("open the {PEER} pipe: {error}")),
        }
    }
    Err(format!("the {PEER} is serving another Deck session"))
}

fn verify_server(pipe: HANDLE) -> Result<(), String> {
    let mut server = 0_u32;
    // SAFETY: a connected pipe handle we own.
    unsafe { GetNamedPipeServerProcessId(pipe, &raw mut server) }
        .map_err(|error| format!("refusing the {PEER} pipe: its server is unknown: {error}"))?;
    let service = scm::running_pid();
    let lab = cfg!(feature = "lab");
    crate::check_pipe_server(server, service, lab)?;
    if lab && service != Some(server) {
        tracing::warn!(
            target: arcen_deck_core::log_target::USB,
            server,
            service = ?service,
            "lab build: accepting a component pipe the installed service does not serve"
        );
    }
    Ok(())
}
