// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! usbip-win2 on this host: where its `usbip.exe` is, what it is, and
//! running it with a bound. Every command line is the shared
//! `arcen_usb_bridge::windows_usbip`'s.

use std::path::PathBuf;
use std::time::Duration;

use arcen_usb_bridge::windows_usbip::{UsbipWin2Facts, UsbipWin2Unavailable, UsbipWin2Version};

/// Longest a `usbip.exe` command may take; an attach answers in about
/// 70 ms, a detach in about 2 s.
pub(crate) const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
/// Most bytes of a command's output kept.
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// The UDE controller's service.
const CONTROLLER_SERVICE: &str = "usbip2_ude";

/// `usbip.exe` where usbip-win2's installer puts it.
pub(crate) fn client_path() -> PathBuf {
    // From HKLM, never the environment: the session agent qualifies the
    // install too, and its environment is the user's.
    crate::system_paths::program_files()
        .join("USBip")
        .join("usbip.exe")
}

/// What this host has of usbip-win2, and whether the route may be offered.
pub(crate) async fn qualify() -> Result<UsbipWin2Version, UsbipWin2Unavailable> {
    let client = client_path();
    let client_present = client.is_file();
    let path = client.clone();
    #[allow(
        clippy::disallowed_methods,
        reason = "awaited to completion; one WinVerifyTrust call on a local file"
    )]
    let signed = tokio::task::spawn_blocking(move || sys::signature_valid(&path));
    let client_signed = client_present && signed.await.unwrap_or(false);
    // Only a signed client is ever run, here to read its version.
    let client_version = if client_signed {
        run(&["--version".to_owned()]).await.ok().and_then(|out| {
            out.lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_owned)
        })
    } else {
        None
    };
    UsbipWin2Facts {
        client_present,
        client_version,
        client_signed,
        controller_installed: sys::service_installed(CONTROLLER_SERVICE),
    }
    .qualify()
}

/// Runs `usbip.exe` with `args`, bounded by [`COMMAND_TIMEOUT`]: its
/// standard output when it succeeded.
///
/// # Errors
///
/// It could not start, timed out, or failed (with its output).
pub(crate) async fn run(args: &[String]) -> Result<String, String> {
    let mut command = tokio::process::Command::new(client_path());
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW: no console flashes on the user's desktop.
        command.creation_flags(0x0800_0000);
    }
    let output = tokio::time::timeout(COMMAND_TIMEOUT, command.output())
        .await
        .map_err(|_| format!("usbip {} timed out", args.join(" ")))?
        .map_err(|error| format!("usbip {}: {error}", args.join(" ")))?;
    let bounded = |bytes: &[u8]| {
        String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_OUTPUT_BYTES)])
            .trim()
            .to_owned()
    };
    let stdout = bounded(&output.stdout);
    if output.status.success() {
        Ok(stdout)
    } else {
        Err(format!(
            "usbip {} failed ({}): {} {}",
            args.join(" "),
            output.status,
            stdout,
            bounded(&output.stderr)
        ))
    }
}

#[cfg(windows)]
mod sys {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows::core::{GUID, PCWSTR};
    use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE, HWND};
    use windows::Win32::Security::WinTrust::{
        WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0,
        WINTRUST_FILE_INFO, WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE,
        WTD_STATEACTION_VERIFY, WTD_UI_NONE,
    };
    use windows::Win32::System::Registry::{
        RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    /// Whether `path` carries a valid Authenticode signature (embedded or
    /// catalog), chained to a trusted root.
    pub(super) fn signature_valid(path: &Path) -> bool {
        let wide_path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut file = WINTRUST_FILE_INFO {
            cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
            pcwszFilePath: PCWSTR(wide_path.as_ptr()),
            hFile: HANDLE::default(),
            pgKnownSubject: std::ptr::null_mut(),
        };
        let mut data = WINTRUST_DATA {
            cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
            dwUIChoice: WTD_UI_NONE,
            fdwRevocationChecks: WTD_REVOKE_NONE,
            dwUnionChoice: WTD_CHOICE_FILE,
            Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
            dwStateAction: WTD_STATEACTION_VERIFY,
            ..Default::default()
        };
        let mut action: GUID = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        // SAFETY: `data` and `file` outlive both calls, and the path is NUL
        // terminated; the close call releases the state the verify call made.
        let status = unsafe {
            WinVerifyTrust(
                HWND::default(),
                &mut action,
                std::ptr::from_mut(&mut data).cast(),
            )
        };
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        // SAFETY: as above.
        unsafe {
            WinVerifyTrust(
                HWND::default(),
                &mut action,
                std::ptr::from_mut(&mut data).cast(),
            )
        };
        status == 0
    }

    /// Whether the kernel service `name` is registered and not marked for
    /// deletion.
    pub(super) fn service_installed(name: &str) -> bool {
        let key = wide(&format!(r"SYSTEM\CurrentControlSet\Services\{name}"));
        let image = wide("ImagePath");
        let mut size = 0_u32;
        // SAFETY: a size query with no buffer; the strings are NUL terminated.
        let found = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(key.as_ptr()),
                PCWSTR(image.as_ptr()),
                RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
                None,
                None,
                Some(&mut size),
            )
        };
        if found != ERROR_SUCCESS {
            return false;
        }
        let flag = wide("DeleteFlag");
        let mut value = 0_u32;
        let mut value_size = std::mem::size_of::<u32>() as u32;
        // SAFETY: the buffer is one DWORD, as `value_size` says.
        let deleted = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(key.as_ptr()),
                PCWSTR(flag.as_ptr()),
                RRF_RT_REG_DWORD,
                None,
                Some(std::ptr::from_mut(&mut value).cast()),
                Some(&mut value_size),
            )
        };
        !(deleted == ERROR_SUCCESS && value != 0)
    }
}

#[cfg(not(windows))]
mod sys {
    pub(super) fn signature_valid(_path: &std::path::Path) -> bool {
        false
    }

    pub(super) fn service_installed(_name: &str) -> bool {
        false
    }
}
