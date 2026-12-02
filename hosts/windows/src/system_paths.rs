// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The machine's own folders, read from the system and HKLM, never from
//! environment variables. The session agent's environment is the user's,
//! `HKCU\Environment` included, so a path built from `%ProgramFiles%` or
//! `%SystemRoot%` there is a path the user chose; the agent runs at High
//! integrity and holds the service's pipe, so nothing it runs or loads may
//! come from one.

use std::path::PathBuf;

/// `C:\Windows`, from the kernel.
pub(crate) fn windows_dir() -> PathBuf {
    sys::windows_dir().unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}

/// `C:\Windows\System32`, from the kernel.
pub(crate) fn system32() -> PathBuf {
    sys::system32().unwrap_or_else(|| windows_dir().join("System32"))
}

/// The system drive (`C:`), from the Windows directory.
fn system_drive() -> String {
    let windows = windows_dir();
    let text = windows.to_string_lossy();
    text.get(..2).unwrap_or("C:").to_owned()
}

/// The 64-bit Program Files folder, from HKLM (`ProgramW6432Dir`, then
/// `ProgramFilesDir`).
pub(crate) fn program_files() -> PathBuf {
    sys::hklm_string(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion",
        "ProgramW6432Dir",
    )
    .or_else(|| {
        sys::hklm_string(
            r"SOFTWARE\Microsoft\Windows\CurrentVersion",
            "ProgramFilesDir",
        )
    })
    .and_then(|raw| expand_system_drive(&raw, &system_drive()))
    .map_or_else(
        || PathBuf::from(format!(r"{}\Program Files", system_drive())),
        PathBuf::from,
    )
}

/// `C:\ProgramData`, from HKLM (`ProfileList\ProgramData`).
pub(crate) fn program_data() -> PathBuf {
    sys::hklm_string(
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList",
        "ProgramData",
    )
    .and_then(|raw| expand_system_drive(&raw, &system_drive()))
    .map_or_else(
        || PathBuf::from(format!(r"{}\ProgramData", system_drive())),
        PathBuf::from,
    )
}

/// A registry value with `%SystemDrive%` expanded from the system, and no
/// other variable: anything else would come from the environment.
fn expand_system_drive(raw: &str, drive: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    let expanded = match lower.find("%systemdrive%") {
        Some(at) => format!(
            "{}{drive}{}",
            &raw[..at],
            &raw[at + "%systemdrive%".len()..]
        ),
        None => raw.to_owned(),
    };
    (!expanded.contains('%') && expanded.len() >= 3).then_some(expanded)
}

#[cfg(windows)]
mod sys {
    use std::path::PathBuf;

    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegGetValueW, HKEY_LOCAL_MACHINE, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    };
    use windows::Win32::System::SystemInformation::{
        GetSystemDirectoryW, GetSystemWindowsDirectoryW,
    };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    fn from_buffer(buffer: &[u16], length: u32) -> Option<PathBuf> {
        let length = usize::try_from(length).ok()?;
        (length > 0 && length < buffer.len())
            .then(|| PathBuf::from(String::from_utf16_lossy(&buffer[..length])))
    }

    pub(super) fn windows_dir() -> Option<PathBuf> {
        let mut buffer = [0_u16; 260];
        // SAFETY: the buffer is sized; the call writes at most its length.
        let length = unsafe { GetSystemWindowsDirectoryW(Some(&mut buffer)) };
        from_buffer(&buffer, length)
    }

    pub(super) fn system32() -> Option<PathBuf> {
        let mut buffer = [0_u16; 260];
        // SAFETY: as above.
        let length = unsafe { GetSystemDirectoryW(Some(&mut buffer)) };
        from_buffer(&buffer, length)
    }

    /// A REG_SZ or REG_EXPAND_SZ value of HKLM, unexpanded.
    pub(super) fn hklm_string(key: &str, value: &str) -> Option<String> {
        let (key, value) = (wide(key), wide(value));
        let mut buffer = vec![0_u16; 512];
        let mut bytes = u32::try_from(buffer.len() * 2).ok()?;
        // SAFETY: NUL-terminated names; the buffer holds `bytes` bytes.
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(key.as_ptr()),
                PCWSTR(value.as_ptr()),
                RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
        };
        if status.is_err() {
            return None;
        }
        let units = (bytes as usize / 2).min(buffer.len());
        let text: String = String::from_utf16_lossy(&buffer[..units])
            .trim_end_matches('\0')
            .to_owned();
        (!text.is_empty()).then_some(text)
    }
}

#[cfg(not(windows))]
mod sys {
    use std::path::PathBuf;

    pub(super) fn windows_dir() -> Option<PathBuf> {
        None
    }

    pub(super) fn system32() -> Option<PathBuf> {
        None
    }

    pub(super) fn hklm_string(_key: &str, _value: &str) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_system_drive_is_expanded() {
        assert_eq!(
            expand_system_drive(r"%SystemDrive%\ProgramData", "D:").as_deref(),
            Some(r"D:\ProgramData")
        );
        assert_eq!(
            expand_system_drive(r"C:\Program Files", "C:").as_deref(),
            Some(r"C:\Program Files")
        );
        assert_eq!(expand_system_drive(r"%USERPROFILE%\x", "C:"), None);
    }

    /// What the user's environment says never moves a machine folder
    /// (the session agent's environment is the user's).
    #[cfg(windows)]
    #[test]
    fn machine_folders_ignore_the_environment() {
        /// Puts the process environment back, even when an assertion fails:
        /// every child process another test starts inherits it, and
        /// PowerShell does not start under a false `SystemRoot`.
        struct Restore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (name, value) in &self.0 {
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
        let before = (program_files(), program_data(), system32(), windows_dir());
        let planted = std::env::temp_dir().join("arcen-planted");
        let names = [
            "ProgramFiles",
            "ProgramW6432",
            "ProgramData",
            "SystemRoot",
            "windir",
            "SystemDrive",
        ];
        let _restore = Restore(
            names
                .iter()
                .map(|name| (*name, std::env::var_os(name)))
                .collect(),
        );
        for name in names {
            std::env::set_var(name, &planted);
        }
        let after = (program_files(), program_data(), system32(), windows_dir());
        assert_eq!(before, after);
        assert!(!after.0.starts_with(&planted));
        assert!(after.0.ends_with("Program Files"), "{}", after.0.display());
        assert!(after.2.ends_with("System32") || after.2.ends_with("system32"));
    }
}
