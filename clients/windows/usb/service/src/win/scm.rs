// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Running under the service control manager as `ArcenUsbComponent`.
//!
//! The service accepts stop and session-change controls; a session change
//! (console connect or disconnect, remote connect, logoff, lock…) goes to
//! the lease policy, which may revoke the served Deck's tablet.
//!
//! It reports running at once, whatever its folder is like, so an installer
//! or a boot never waits on it. When its folder cannot be trusted it stays
//! running but *refused*: it serves nothing, records the reason in its own
//! registry key (`arcen_usb_bridge::component_root::REFUSAL_KEY`), which
//! the Deck reads, writes the detail to the event log, and looks at the
//! folder again every few seconds, so the installer's repair takes effect
//! without a restart.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use arcen_usb_bridge::component_root::{REFUSAL_KEY, REFUSAL_VALUE, REFUSED_RECHECK, RootRefusal};

use windows::Win32::Foundation::{ERROR_CALL_NOT_IMPLEMENTED, NO_ERROR};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_VOLATILE, RegCloseKey,
    RegCreateKeyExW, RegDeleteKeyValueW, RegSetValueExW,
};
use windows::Win32::System::RemoteDesktop::WTSSESSION_NOTIFICATION;
use windows::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_STOP,
    SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_STOP,
    SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE,
    SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW,
    SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW,
};
use windows::core::{PCWSTR, PWSTR};

use super::eventlog::{self, Event};
use super::runtime::{self, Config};
use super::wide;

/// The service name the installer registers.
pub(crate) const SERVICE_NAME: &str = arcen_usb_bridge::winusb_package::SERVICE_NAME;

static STOP: AtomicBool = AtomicBool::new(false);
static STATUS: OnceLock<usize> = OnceLock::new();

/// Records the refusal the Deck shows (`None` clears it). The key inherits
/// the service key's security: SYSTEM and administrators write, users read.
pub(crate) fn record_refusal(refusal: Option<RootRefusal>) {
    let key = wide(REFUSAL_KEY);
    let value = wide(REFUSAL_VALUE);
    let Some(refusal) = refusal else {
        // SAFETY: NUL-terminated key and value names.
        let _ = unsafe {
            RegDeleteKeyValueW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(key.as_ptr()),
                PCWSTR(value.as_ptr()),
            )
        };
        return;
    };
    let mut handle = HKEY::default();
    // SAFETY: creates or opens a volatile subkey of the service's own key.
    let created = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_VOLATILE,
            KEY_SET_VALUE,
            None,
            &raw mut handle,
            None,
        )
    };
    if created.is_err() {
        return;
    }
    let code = refusal.code().to_le_bytes();
    // SAFETY: an open key and a four-byte REG_DWORD.
    let _ = unsafe { RegSetValueExW(handle, PCWSTR(value.as_ptr()), 0, REG_DWORD, Some(&code)) };
    // SAFETY: the key opened above.
    let _ = unsafe { RegCloseKey(handle) };
}

fn report(state: SERVICE_STATUS_CURRENT_STATE, exit: u32) {
    let Some(&handle) = STATUS.get() else { return };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        },
        dwWin32ExitCode: exit,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 5000,
    };
    // SAFETY: the handle came from RegisterServiceCtrlHandlerExW.
    let _ = unsafe { SetServiceStatus(SERVICE_STATUS_HANDLE(handle as *mut _), &raw const status) };
}

unsafe extern "system" fn control(
    control: u32,
    event: u32,
    data: *mut core::ffi::c_void,
    _context: *mut core::ffi::c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_SESSIONCHANGE => {
            if !data.is_null() {
                // SAFETY: for SERVICE_CONTROL_SESSIONCHANGE the SCM passes a
                // WTSSESSION_NOTIFICATION that lives for this call.
                let session = unsafe { (*data.cast::<WTSSESSION_NOTIFICATION>()).dwSessionId };
                runtime::session_changed(event, session);
            }
            NO_ERROR.0
        }
        SERVICE_CONTROL_STOP => {
            report(SERVICE_STOP_PENDING, 0);
            STOP.store(true, Ordering::SeqCst);
            runtime::wake();
            NO_ERROR.0
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let name = wide(SERVICE_NAME);
    // SAFETY: registers our handler for this service.
    let Ok(handle) =
        (unsafe { RegisterServiceCtrlHandlerExW(PCWSTR(name.as_ptr()), Some(control), None) })
    else {
        return;
    };
    let _ = STATUS.set(handle.0 as usize);
    report(SERVICE_START_PENDING, 0);
    // A refusal left by a process that did not end cleanly is history.
    record_refusal(None);
    if let Some(root) = trusted_root() {
        report(SERVICE_RUNNING, 0);
        // `root` holds Arcen and USB open until the service stops.
        runtime::run(&Config::installed(root.path().to_path_buf()), &STOP);
    }
    record_refusal(None);
    report(SERVICE_STOPPED, 0);
}

/// The component's folder once it can be trusted, held, or `None` when the
/// service was stopped first. Meanwhile the service runs refused.
fn trusted_root() -> Option<super::common::HeldRoot> {
    let mut refused: Option<RootRefusal> = None;
    loop {
        match super::secure_component_root() {
            Ok(root) => {
                if refused.is_some() {
                    record_refusal(None);
                    eventlog::write(
                        Event::Serving,
                        &format!(
                            "The Arcen USB component's folder {} is trusted now; the component \
                             serves Arcen Deck again.",
                            root.path().display()
                        ),
                    );
                }
                return Some(root);
            }
            Err(error) => {
                if refused != Some(error.refusal) {
                    eventlog::write(
                        Event::Refused,
                        &format!(
                            "The Arcen USB component runs but serves no device: {}. Arcen Deck \
                             shows: {}",
                            error.detail,
                            error.refusal.words()
                        ),
                    );
                    record_refusal(Some(error.refusal));
                    report(SERVICE_RUNNING, 0);
                    refused = Some(error.refusal);
                }
                if stopped_within(REFUSED_RECHECK) {
                    return None;
                }
            }
        }
    }
}

/// Waits up to `limit` for a stop; true when one came.
fn stopped_within(limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if STOP.load(Ordering::SeqCst) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    STOP.load(Ordering::SeqCst)
}

/// Hands the process to the service control manager; returns `false` when
/// the process was not started by it.
pub(crate) fn dispatch() -> bool {
    let mut name = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: a NULL-terminated table whose strings outlive the call.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }.is_ok()
}
