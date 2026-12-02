// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! `arcen-usb-service repair-root`: the elevated installer's repair of the
//! component's folders, run as SYSTEM by the MSI before it starts the
//! service. The service itself never runs this: it refuses an untrusted
//! folder and waits.
//!
//! The decisions are shared (`arcen_usb_bridge::component_root`). The repair
//! works only through handles it holds, opened without following a link and
//! without delete sharing, and checks each object on the handle it then
//! acts on. It never adopts an object someone else made: a handle its maker
//! opened earlier keeps the rights it was opened with, `WRITE_DAC` included,
//! whatever owner and DACL the object gets later. An untrusted `Arcen` is
//! moved aside, as itself and with everything in it, into a new protected
//! `%ProgramData%\Arcen-quarantine-…` folder (such handles follow it there),
//! and a new `Arcen` is created in its place with the component's security
//! (`FILE_CREATE`: if anything took the name meanwhile, the repair refuses).
//! A component folder someone else made inside a trusted `Arcen` goes to a
//! `quarantine-…` subfolder the same way. No permission is ever set on, and
//! no walk ever enters, anything the repair did not make, so nothing outside
//! (through a link or a hard link) is touched. An `Arcen` that is a link or
//! not a folder, and the `Arcen` of an installed Pier, are refused
//! unchanged.

use std::fs::File;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use arcen_usb_bridge::component_root::{
    FolderFacts, RepairStep, RootFolder, repair_plan, service_verdict,
};
use windows::Win32::Foundation::{HANDLE, HLOCAL, LUID, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, PSECURITY_DESCRIPTOR,
    SE_BACKUP_NAME, SE_PRIVILEGE_ENABLED, SE_RESTORE_NAME, TOKEN_ADJUST_PRIVILEGES,
    TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegOpenKeyExW,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::PCWSTR;

use super::at::{FILE_ADD_SUBDIRECTORY, FILE_LIST_DIRECTORY, move_into, open_at, open_to_move};
use super::common::{
    DELETE, FILE_ATTRIBUTE_REPARSE_POINT, READ_CONTROL, SHARE_ALL, SHARE_NO_DELETE,
    create_protected_dir, folder_path, handle_facts, open_object, program_data, root_facts, wide,
    with_component_descriptor,
};
use super::eventlog::{self, Event};

/// The Windows Pier's service; its installer owns and protects `Arcen`.
const PIER_SERVICE_KEY: &str = r"SYSTEM\CurrentControlSet\Services\ArcenPier";
/// The quarantine: SYSTEM and Administrators only, nothing inherited.
const QUARANTINE_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
/// Access to a folder the repair works in.
const FOLDER_ACCESS: u32 = READ_CONTROL | FILE_LIST_DIRECTORY | FILE_ADD_SUBDIRECTORY;

/// Repairs the folders; `Ok` with what was done, or `Err` with why the
/// folders are still not usable. Either way it is logged to the event log.
pub(crate) fn repair_root() -> Result<Vec<String>, String> {
    let outcome = repair();
    match &outcome {
        Ok(lines) => eventlog::write(
            Event::Repaired,
            &format!(
                "The Arcen Deck installer checked ProgramData\\Arcen for USB support: {}",
                lines.join("; ")
            ),
        ),
        Err(error) => eventlog::write(
            Event::RepairRefused,
            &format!(
                "The Arcen Deck installer did not repair ProgramData\\Arcen for USB support: {error}. \
                 The component runs but serves no device until the folder is fixed."
            ),
        ),
    }
    outcome
}

fn repair() -> Result<Vec<String>, String> {
    // A user may deny SYSTEM access to a folder they made; backup and
    // restore let the repair open it and move it aside.
    enable_privileges();
    let (facts, reason) = root_facts();
    let mut log = Vec::new();
    if let Some(reason) = &reason {
        log.push(format!("found: {reason}"));
    }
    let steps = repair_plan(&facts, pier_installed()).map_err(|refusal| {
        format!(
            "{} ({refusal:?}): the installer changes nothing then; {}",
            reason
                .as_deref()
                .unwrap_or("ProgramData\\Arcen is not usable"),
            match refusal {
                arcen_usb_bridge::component_root::RootRefusal::Linked => {
                    "an administrator must remove it"
                }
                _ => "it belongs to the installed Arcen Pier: repair or reinstall the Pier",
            }
        )
    })?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let arcen_path = folder_path(RootFolder::Arcen);
    let arcen = match steps[0] {
        RepairStep::Create => {
            create_protected_dir(&arcen_path)?;
            let arcen = hold(&arcen_path)?;
            log.push(format!("created {}", arcen_path.display()));
            arcen
        }
        RepairStep::MoveAside => move_aside(&program_data(), stamp, &mut log)?,
        RepairStep::Keep | RepairStep::Quarantine => hold(&arcen_path)?,
    };
    // USB inside the held Arcen, then packages inside the held USB.
    let usb = child(&arcen, "USB", steps[1], stamp, &mut log)?;
    let packages = child(&usb, "packages", steps[2], stamp, &mut log)?;
    drop(packages);
    drop(usb);
    let (after, reason) = root_facts();
    drop(arcen);
    if let Err(refusal) = service_verdict(&after) {
        return Err(format!(
            "still {refusal:?} after the repair: {}",
            reason.unwrap_or_default()
        ));
    }
    if log.is_empty() {
        log.push("nothing to repair".to_owned());
    }
    Ok(log)
}

/// Opens a folder and checks it on that same handle: a trusted, plain folder.
fn hold(path: &Path) -> Result<File, String> {
    let folder = open_object(path, FOLDER_ACCESS, SHARE_NO_DELETE)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    match handle_facts(&folder, path, true) {
        (FolderFacts::Trusted, _) => Ok(folder),
        (_, reason) => Err(reason.unwrap_or_else(|| format!("{} is not trusted", path.display()))),
    }
}

/// Moves an untrusted `Arcen` in `parent_path` (`%ProgramData%`) aside and
/// makes a new one: opens it once, as itself, checks it is a plain folder
/// on that handle, moves it (and all it holds) into a new protected
/// `Arcen-quarantine-…` folder beside it, and creates `Arcen` anew with the
/// component's security. Returns the new `Arcen`, held.
fn move_aside(parent_path: &Path, stamp: u64, log: &mut Vec<String>) -> Result<File, String> {
    let parent = open_object(parent_path, FOLDER_ACCESS, SHARE_ALL)
        .map_err(|error| format!("open {}: {error}", parent_path.display()))?;
    let attributes = {
        use std::os::windows::fs::MetadataExt as _;
        parent
            .metadata()
            .map_err(|error| format!("{}: {error}", parent_path.display()))?
            .file_attributes()
    };
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(format!("{} is a link", parent_path.display()));
    }
    let path = parent_path.join("Arcen");
    // DELETE without delete sharing: fails while anyone else holds `Arcen`
    // open in a way that forbids moving it; the repair then refuses.
    let arcen = open_at(
        &parent,
        "Arcen",
        READ_CONTROL | DELETE,
        SHARE_NO_DELETE,
        None,
    )
    .map_err(|error| {
        format!(
            "open {} to move it aside: {error} (a program may hold it open; close it or \
                 restart Windows, then run the installer again)",
            path.display()
        )
    })?;
    match handle_facts(&arcen, &path, true) {
        (FolderFacts::ReparsePoint | FolderFacts::NotAFolder | FolderFacts::Missing, reason) => {
            return Err(reason.unwrap_or_else(|| format!("{} changed", path.display())));
        }
        (FolderFacts::Trusted, _) => {
            drop(arcen);
            return hold(&path);
        }
        (FolderFacts::Untrusted | FolderFacts::Unreadable, _) => {}
    }
    let (quarantine, name) = make_quarantine(&parent, "Arcen-quarantine", stamp)?;
    move_into(&arcen, &quarantine, "Arcen")
        .map_err(|error| format!("move {} aside: {error}", path.display()))?;
    drop(arcen);
    drop(quarantine);
    log.push(format!(
        "{} was moved aside, unchanged and with all it held, to {}",
        path.display(),
        parent_path.join(&name).join("Arcen").display()
    ));
    let fresh = with_component_descriptor(|descriptor| {
        open_at(
            &parent,
            "Arcen",
            FOLDER_ACCESS,
            SHARE_NO_DELETE,
            Some(descriptor),
        )
        .map_err(|error| {
            format!(
                "create {} anew: {error} (something made it again after it was moved aside)",
                path.display()
            )
        })
    })?;
    match handle_facts(&fresh, &path, true) {
        (FolderFacts::Trusted, _) => {
            log.push(format!("created {} anew", path.display()));
            Ok(fresh)
        }
        (_, reason) => Err(format!(
            "{} is not trusted right after it was created: {}",
            path.display(),
            reason.unwrap_or_default()
        )),
    }
}

/// A new, protected quarantine folder `<prefix>-<time>-<n>` in the held
/// folder; a name someone else took is skipped.
fn make_quarantine(parent: &File, prefix: &str, stamp: u64) -> Result<(File, String), String> {
    with_sddl(QUARANTINE_SDDL, |descriptor| {
        for attempt in 0..8 {
            let name = format!("{prefix}-{stamp}-{attempt}");
            match open_at(
                parent,
                &name,
                FOLDER_ACCESS,
                SHARE_NO_DELETE,
                Some(descriptor),
            ) {
                Ok(folder) => return Ok((folder, name)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(format!("create quarantine: {error}")),
            }
        }
        Err("every quarantine name was taken".to_owned())
    })
}

/// `name` inside the held `parent`, after its step: kept (checked on its
/// own handle), created, or quarantined into `parent`'s quarantine and
/// created. Returns it held.
fn child(
    parent: &File,
    name: &str,
    step: RepairStep,
    stamp: u64,
    log: &mut Vec<String>,
) -> Result<File, String> {
    if step == RepairStep::Quarantine {
        let object = open_to_move(parent, name).map_err(|error| format!("open {name}: {error}"))?;
        let (into, quarantine) = make_quarantine(parent, "quarantine", stamp)?;
        move_into(&object, &into, name).map_err(|error| format!("quarantine {name}: {error}"))?;
        log.push(format!(
            "{name} was not trusted; moved, unchanged, into {quarantine}"
        ));
    }
    if step == RepairStep::Keep {
        let folder = open_at(parent, name, FOLDER_ACCESS, SHARE_NO_DELETE, None)
            .map_err(|error| format!("open {name}: {error}"))?;
        return match handle_facts(&folder, Path::new(name), true) {
            (FolderFacts::Trusted, _) => Ok(folder),
            (_, reason) => Err(reason.unwrap_or_else(|| format!("{name} changed"))),
        };
    }
    let folder = with_component_descriptor(|descriptor| {
        open_at(
            parent,
            name,
            FOLDER_ACCESS,
            SHARE_NO_DELETE,
            Some(descriptor),
        )
        .map_err(|error| format!("create {name}: {error}"))
    })?;
    match handle_facts(&folder, Path::new(name), true) {
        (FolderFacts::Trusted, _) => {
            log.push(format!("created {name}"));
            Ok(folder)
        }
        (_, reason) => Err(format!(
            "{name} is not trusted right after it was created: {}",
            reason.unwrap_or_default()
        )),
    }
}

fn with_sddl<T>(
    sddl: &str,
    act: impl FnOnce(PSECURITY_DESCRIPTOR) -> Result<T, String>,
) -> Result<T, String> {
    let text = wide(sddl);
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: parses a constant SDDL string into a LocalAlloc'd descriptor.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(text.as_ptr()),
            SDDL_REVISION_1,
            &raw mut descriptor,
            None,
        )
    }
    .map_err(|error| format!("security descriptor: {error}"))?;
    let outcome = act(descriptor);
    // SAFETY: frees the descriptor allocated above.
    unsafe { LocalFree(HLOCAL(descriptor.0)) };
    outcome
}

fn pier_installed() -> bool {
    let key = wide(PIER_SERVICE_KEY);
    let mut handle = HKEY::default();
    // SAFETY: opens a key for reading; closed below.
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            0,
            KEY_READ,
            &raw mut handle,
        )
    };
    if opened.is_err() {
        return false;
    }
    // SAFETY: the key opened above.
    let _ = unsafe { RegCloseKey(handle) };
    true
}

/// SYSTEM holds these privileges but has them disabled: opening past a DACL
/// a user may have set, and moving what they made.
fn enable_privileges() {
    let mut token = HANDLE::default();
    // SAFETY: our own process token, for adjusting privileges.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &raw mut token,
        )
    }
    .is_err()
    {
        return;
    }
    for name in [SE_RESTORE_NAME, SE_BACKUP_NAME] {
        let mut luid = LUID::default();
        // SAFETY: a constant privilege name.
        if unsafe { LookupPrivilegeValueW(PCWSTR::null(), name, &raw mut luid) }.is_err() {
            continue;
        }
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        // SAFETY: a valid token and one privilege.
        let _ = unsafe {
            AdjustTokenPrivileges(token, false, Some(&raw const privileges), 0, None, None)
        };
    }
    // SAFETY: the token handle opened above.
    let _ = unsafe { windows::Win32::Foundation::CloseHandle(token) };
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::AsRawHandle as _;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW};

    use super::*;

    fn final_path(object: &File) -> String {
        let mut buffer = vec![0_u16; 1024];
        // SAFETY: an open handle and a buffer of its length.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                HANDLE(object.as_raw_handle()),
                &mut buffer,
                FILE_NAME_NORMALIZED,
            )
        } as usize;
        String::from_utf16_lossy(&buffer[..length.min(buffer.len())])
    }

    /// A handle its maker opened on `Arcen` with `WRITE_DAC` before the
    /// repair follows the old folder into the quarantine; the `Arcen` the
    /// component then uses is a new object it made.
    #[test]
    fn an_untrusted_arcen_is_moved_aside_with_its_open_handles_and_made_anew() {
        let base = std::env::temp_dir().join(format!("arcen-usb-aside-{}", std::process::id()));
        let _ = std::process::Command::new("cmd")
            .args(["/c", "rmdir", "/s", "/q"])
            .arg(&base)
            .output();
        let arcen = base.join("Arcen");
        std::fs::create_dir_all(&arcen).expect("Arcen");
        std::fs::write(arcen.join("theirs.txt"), "theirs").expect("file");
        let granted = std::process::Command::new("icacls")
            .arg(&arcen)
            .args(["/grant", "*S-1-5-32-545:(OI)(CI)F", "/Q"])
            .output()
            .expect("icacls");
        // WRITE_DAC, sharing everything: what a lingering program could hold.
        let stale = open_object(&arcen, 0x0004_0000, SHARE_ALL).expect("stale handle");
        let mut log = Vec::new();
        let moved = move_aside(&base, 7, &mut log);
        let stale_at = final_path(&stale);
        let fresh_facts = crate::win::common::folder_facts(&arcen).0;
        let fresh_is_empty = std::fs::read_dir(&arcen).map(|mut dir| dir.next().is_none());
        let theirs_kept = base
            .join("Arcen-quarantine-7-0")
            .join("Arcen")
            .join("theirs.txt")
            .is_file();
        drop(stale);
        drop(moved);
        let _ = std::process::Command::new("cmd")
            .args(["/c", "rmdir", "/s", "/q"])
            .arg(&base)
            .output();
        assert!(granted.status.success());
        assert!(
            stale_at.ends_with(r"Arcen-quarantine-7-0\Arcen"),
            "{stale_at} {log:?}"
        );
        assert_eq!(fresh_facts, FolderFacts::Trusted, "{log:?}");
        assert!(matches!(fresh_is_empty, Ok(true)));
        assert!(theirs_kept);
    }
}
