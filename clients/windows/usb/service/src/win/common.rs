// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Paths and strings both component binaries use (`arcen-usb-prepare`
//! includes this file): the protected component directory, wide strings.

use std::fs::{File, OpenOptions};
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::windows::io::AsRawHandle as _;
use std::path::{Path, PathBuf};

use arcen_usb_bridge::component_root::{FolderFacts, RootFolder, RootRefusal};
use std::ffi::c_void;
use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};

use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACL, ACL_SIZE_INFORMATION, AclSizeInformation, DACL_SECURITY_INFORMATION, GetAce,
    GetAclInformation, GetSecurityDescriptorDacl, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
};
use windows::Win32::Storage::FileSystem::{
    CreateDirectoryW, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FileDispositionInfo, SetFileInformationByHandle,
};
use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows::core::{PCWSTR, PWSTR};

/// A NUL-terminated UTF-16 copy of `text`.
pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Why this Windows may not use the component, in the Deck's words; `None`
/// where it may. The shared verdict on `CurrentBuildNumber` and the
/// architecture ([`arcen_usb_bridge::windows_native_usb`]; Windows 10 until
/// it is qualified). The service and the prepare tool refuse to prepare or
/// claim a device where it says so, even though the installer does not
/// install them there; cleanup and recovery run everywhere.
pub(crate) fn system_refusal() -> Option<String> {
    arcen_usb_bridge::windows_native_usb(windows_build(), cfg!(target_arch = "x86_64")).refusal()
}

/// `CurrentBuildNumber`, read as the Deck reads it.
fn windows_build() -> Option<u32> {
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let key = wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
    let value = wide("CurrentBuildNumber");
    let mut buffer = [0_u16; 32];
    let mut size = u32::try_from(std::mem::size_of_val(&buffer)).ok()?;
    // SAFETY: reads one REG_SZ into a buffer of `size` bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&raw mut size),
        )
    };
    if status.is_err() {
        return None;
    }
    from_wide(&buffer).trim().parse().ok()
}

/// The text before the first NUL of a UTF-16 buffer.
pub(crate) fn from_wide(buffer: &[u16]) -> String {
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// `C:\Windows`.
pub(crate) fn system_root() -> Option<PathBuf> {
    let mut buffer = [0_u16; 260];
    // SAFETY: writes at most 260 units into `buffer`.
    let length = unsafe { GetSystemWindowsDirectoryW(Some(&mut buffer)) } as usize;
    (length > 0 && length < buffer.len()).then(|| PathBuf::from(from_wide(&buffer)))
}

/// `%ProgramData%`.
pub(crate) fn program_data() -> PathBuf {
    std::env::var_os("ProgramData").map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from)
}

/// `%ProgramData%\Arcen\USB`: the component's state, writable only by
/// SYSTEM and administrators, readable by users (the Deck reads which
/// tablets are prepared).
pub(crate) fn component_root() -> PathBuf {
    program_data().join(RootFolder::Usb.relative())
}

/// The path of one of the component's folders.
pub(crate) fn folder_path(folder: RootFolder) -> PathBuf {
    program_data().join(folder.relative())
}

/// Owners the component trusts for its directories and files: SYSTEM,
/// Administrators, `TrustedInstaller`.
const TRUSTED_OWNERS: [&str; 3] = [
    "S-1-5-18",
    "S-1-5-32-544",
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
];

/// Access bits that let a holder change an object or what it contains.
const WRITE_LIKE: u32 = 0x0002 // FILE_WRITE_DATA / FILE_ADD_FILE
    | 0x0004 // FILE_APPEND_DATA / FILE_ADD_SUBDIRECTORY
    | 0x0010 // FILE_WRITE_EA
    | 0x0100 // FILE_WRITE_ATTRIBUTES (enough to set a reparse point)
    | 0x0040 // FILE_DELETE_CHILD
    | 0x0001_0000 // DELETE
    | 0x0004_0000 // WRITE_DAC
    | 0x0008_0000 // WRITE_OWNER
    | 0x0200_0000 // MAXIMUM_ALLOWED
    | 0x1000_0000 // GENERIC_ALL
    | 0x4000_0000; // GENERIC_WRITE
const INHERIT_ONLY_ACE: u8 = 0x08;

fn sid_string(sid: PSID) -> Option<String> {
    let mut text = PWSTR::null();
    // SAFETY: converts a valid SID; the string is LocalAlloc'd and freed.
    unsafe { ConvertSidToStringSidW(sid, &raw mut text) }.ok()?;
    // SAFETY: a NUL-terminated string from the call above.
    let value = unsafe { text.to_string() }.ok();
    // SAFETY: frees the string allocated above.
    unsafe { LocalFree(HLOCAL(text.0.cast())) };
    value
}

/// Why an object's security is not trusted: its owner is not
/// SYSTEM/Administrators/`TrustedInstaller`, its DACL is missing, or an ACE
/// that applies to it lets anyone else write, delete or re-permission it
/// ([`FolderFacts::Untrusted`]); or it could not be read
/// ([`FolderFacts::Unreadable`]).
fn untrusted_security(object: &File, path: &Path) -> Option<(FolderFacts, String)> {
    let mut owner = PSID::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: reads owner and DACL of the open object into a LocalAlloc'd
    // descriptor freed below.
    let code = unsafe {
        GetSecurityInfo(
            HANDLE(object.as_raw_handle()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&raw mut owner),
            None,
            Some(&raw mut dacl),
            None,
            Some(&raw mut descriptor),
        )
    };
    if code.is_err() {
        return Some((
            FolderFacts::Unreadable,
            format!("security of {} unreadable: {code:?}", path.display()),
        ));
    }
    let verdict = (|| {
        let owner = sid_string(owner).unwrap_or_default();
        if !TRUSTED_OWNERS.contains(&owner.as_str()) {
            return Some((
                FolderFacts::Untrusted,
                format!(
                    "{} is owned by {owner}, not by SYSTEM or Administrators",
                    path.display()
                ),
            ));
        }
        if dacl.is_null() {
            return Some((
                FolderFacts::Untrusted,
                format!("{} has no DACL (everyone has access)", path.display()),
            ));
        }
        let mut info = ACL_SIZE_INFORMATION::default();
        // SAFETY: reads the ACE count of a valid DACL.
        if unsafe {
            GetAclInformation(
                dacl,
                (&raw mut info).cast(),
                u32::try_from(size_of::<ACL_SIZE_INFORMATION>()).unwrap_or(0),
                AclSizeInformation,
            )
        }
        .is_err()
        {
            return Some((
                FolderFacts::Unreadable,
                format!("{} DACL unreadable", path.display()),
            ));
        }
        for index in 0..info.AceCount {
            let mut ace: *mut c_void = std::ptr::null_mut();
            // SAFETY: an index below the ACE count of a valid DACL.
            if unsafe { GetAce(dacl, index, &raw mut ace) }.is_err() || ace.is_null() {
                return Some((
                    FolderFacts::Unreadable,
                    format!("{} ACE {index} unreadable", path.display()),
                ));
            }
            let bytes = ace.cast::<u8>();
            // SAFETY: every ACE starts with ACE_HEADER {type u8, flags u8,
            // size u16}; allowed ACEs continue with mask u32 and the SID.
            let (kind, flags) = unsafe { (*bytes, *bytes.add(1)) };
            match kind {
                // ACCESS_DENIED_ACE_TYPE only takes rights away.
                1 => {}
                _ if flags & INHERIT_ONLY_ACE != 0 => {}
                // ACCESS_ALLOWED_ACE_TYPE.
                0 => {
                    // SAFETY: as above; the mask is at offset 4, the SID at 8.
                    let mask = unsafe { bytes.add(4).cast::<u32>().read_unaligned() };
                    let sid = sid_string(PSID(unsafe { bytes.add(8) }.cast())).unwrap_or_default();
                    if mask & WRITE_LIKE != 0 && !TRUSTED_OWNERS.contains(&sid.as_str()) {
                        return Some((
                            FolderFacts::Untrusted,
                            format!(
                                "{} lets {sid} change it (access mask {mask:#x})",
                                path.display()
                            ),
                        ));
                    }
                }
                other => {
                    return Some((
                        FolderFacts::Untrusted,
                        format!(
                            "{} carries an ACE of type {other} the component does not accept",
                            path.display()
                        ),
                    ));
                }
            }
        }
        None
    })();
    // SAFETY: frees the descriptor allocated above.
    unsafe { LocalFree(HLOCAL(descriptor.0)) };
    verdict
}

pub(crate) const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
pub(crate) const READ_CONTROL: u32 = 0x0002_0000;
pub(crate) const FILE_READ_ATTRIBUTES: u32 = 0x80;
pub(crate) const SYNCHRONIZE: u32 = 0x0010_0000;
/// The `DELETE` access right: needed to rename or delete an object by handle.
pub(crate) const DELETE: u32 = 0x0001_0000;
pub(crate) const SHARE_ALL: u32 = 0x7;
/// Listing a folder (`FILE_LIST_DIRECTORY`).
const LIST_DIRECTORY: u32 = 0x1;
/// Read and write sharing, not delete: while the handle is open nobody can
/// rename, move or delete the object, so its path keeps naming it.
pub(crate) const SHARE_NO_DELETE: u32 = 0x3;

/// Opens the object at `path` itself with `access` (plus reading its
/// attributes and security): a link in the last component is opened as the
/// link, never followed.
pub(crate) fn open_object(path: &Path, access: u32, share: u32) -> std::io::Result<File> {
    OpenOptions::new()
        .access_mode(access | READ_CONTROL | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
        .share_mode(share)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
}

/// What an open object is, read from its handle alone: a link, not a
/// folder (when one is wanted), or whose owner and DACL say.
pub(crate) fn handle_facts(
    object: &File,
    path: &Path,
    folder: bool,
) -> (FolderFacts, Option<String>) {
    let meta = match object.metadata() {
        Ok(meta) => meta,
        Err(error) => {
            return (
                FolderFacts::Unreadable,
                Some(format!("{}: {error}", path.display())),
            );
        }
    };
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return (
            FolderFacts::ReparsePoint,
            Some(format!(
                "{} is a reparse point (a junction, symbolic link or mount point)",
                path.display()
            )),
        );
    }
    if folder && !meta.is_dir() {
        return (
            FolderFacts::NotAFolder,
            Some(format!("{} is not a folder", path.display())),
        );
    }
    untrusted_security(object, path).map_or((FolderFacts::Trusted, None), |(facts, reason)| {
        (facts, Some(reason))
    })
}

/// Refuses a file or folder the component must not trust: a reparse point
/// (junction, symbolic link, mount point), an object a standard user owns,
/// or one whose DACL lets anyone but SYSTEM, Administrators or
/// `TrustedInstaller` change it — so a user can neither have planted it nor
/// alter it later. Checked on one handle to the object itself.
pub(crate) fn require_trusted(path: &Path) -> Result<(), String> {
    let object =
        open_object(path, 0, SHARE_ALL).map_err(|error| format!("{}: {error}", path.display()))?;
    match handle_facts(&object, path, false) {
        (FolderFacts::Trusted, _) => Ok(()),
        (_, reason) => Err(reason.unwrap_or_else(|| format!("{} is not trusted", path.display()))),
    }
}

/// What one existing or missing folder is, without changing anything, and
/// why when it is not trusted: the link check and the security read come
/// from the same handle to the object itself.
pub(crate) fn folder_facts(path: &Path) -> (FolderFacts, Option<String>) {
    match open_object(path, 0, SHARE_ALL) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (FolderFacts::Missing, None),
        Err(error) => (
            FolderFacts::Unreadable,
            Some(format!("{}: {error}", path.display())),
        ),
        Ok(object) => handle_facts(&object, path, true),
    }
}

/// Opens a folder that must be trusted and keeps it from being renamed,
/// moved or deleted while the handle lives (`extra` adds access, such as
/// [`DELETE`]). Every path below it then names what was checked.
///
/// # Errors
///
/// Why it is missing, a link, or not trusted.
pub(crate) fn hold_trusted_folder(path: &Path, extra: u32) -> Result<File, String> {
    let object = open_object(path, extra, SHARE_NO_DELETE)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    match handle_facts(&object, path, true) {
        (FolderFacts::Trusted, _) => Ok(object),
        (_, reason) => Err(reason.unwrap_or_else(|| format!("{} is not trusted", path.display()))),
    }
}

/// Deletes the held folder when its last handle closes, if it is empty
/// (opened with [`DELETE`]); fails, changing nothing, when it is not.
pub(crate) fn delete_if_empty(folder: &File) -> Result<(), String> {
    let info = FILE_DISPOSITION_INFO {
        DeleteFile: true.into(),
    };
    // SAFETY: an open handle and a FILE_DISPOSITION_INFO of the right size.
    unsafe {
        SetFileInformationByHandle(
            HANDLE(folder.as_raw_handle()),
            FileDispositionInfo,
            (&raw const info).cast(),
            u32::try_from(size_of::<FILE_DISPOSITION_INFO>()).unwrap_or(0),
        )
    }
    .map_err(|error| error.to_string())
}

/// The facts of the three folders, outermost first, and the first reason.
pub(crate) fn root_facts() -> ([FolderFacts; 3], Option<String>) {
    let mut facts = [FolderFacts::Missing; 3];
    let mut first = None;
    for (slot, folder) in facts.iter_mut().zip(RootFolder::ALL) {
        let (fact, reason) = folder_facts(&folder_path(folder));
        *slot = fact;
        if first.is_none() {
            first = reason;
        }
    }
    (facts, first)
}

/// Why the component does not use its folder: the refusal a Deck shows,
/// and the detail the event log records.
#[derive(Debug, Clone)]
pub(crate) struct RootError {
    pub(crate) refusal: RootRefusal,
    pub(crate) detail: String,
}

impl std::fmt::Display for RootError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

/// The component's security descriptor: owner Administrators; SYSTEM and
/// Administrators full; Users read and execute; inherited by children;
/// nothing inherited from above.
const COMPONENT_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)";

pub(crate) fn with_component_descriptor<T>(
    act: impl FnOnce(PSECURITY_DESCRIPTOR) -> Result<T, String>,
) -> Result<T, String> {
    let sddl = wide(COMPONENT_SDDL);
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: parses a constant SDDL string into a LocalAlloc'd descriptor.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &raw mut descriptor,
            None,
        )
    }
    .map_err(|error| format!("component security descriptor: {error}"))?;
    let outcome = act(descriptor);
    // SAFETY: frees the descriptor allocated above.
    unsafe { LocalFree(HLOCAL(descriptor.0)) };
    outcome
}

/// Creates a directory with the component's owner and protected DACL in the
/// same call, so it is never observable with anything else.
pub(crate) fn create_protected_dir(path: &Path) -> Result<(), String> {
    with_component_descriptor(|descriptor| {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let name = wide(&path.to_string_lossy());
        // SAFETY: creates one directory with a valid security descriptor.
        unsafe { CreateDirectoryW(PCWSTR(name.as_ptr()), Some(&raw const attributes)) }
            .map_err(|error| format!("create {}: {error}", path.display()))
    })
}

/// Re-applies the component's exact DACL to a directory already verified as
/// trusted (an upgrade may have changed the grants).
fn reprotect(path: &Path) -> Result<(), String> {
    with_component_descriptor(|descriptor| {
        let mut present = false.into();
        let mut defaulted = false.into();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        // SAFETY: reads the DACL pointer inside the descriptor.
        unsafe {
            GetSecurityDescriptorDacl(
                descriptor,
                &raw mut present,
                &raw mut dacl,
                &raw mut defaulted,
            )
        }
        .map_err(|error| format!("component DACL: {error}"))?;
        let name = wide(&path.to_string_lossy());
        // SAFETY: applies a protected DACL to our own, already trusted,
        // directory.
        let code = unsafe {
            SetNamedSecurityInfoW(
                PCWSTR(name.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                PSID::default(),
                PSID::default(),
                Some(dacl),
                None,
            )
        };
        if code.is_ok() {
            Ok(())
        } else {
            Err(format!("protect {}: {code:?}", path.display()))
        }
    })
}

/// The component's folder, checked, with `Arcen` and `Arcen\USB` held open
/// without delete sharing for as long as this lives: neither can be
/// renamed, moved or deleted meanwhile, so the path keeps naming the
/// folders that were checked, and every file the service reads or writes by
/// path below it is inside them (only SYSTEM and administrators can add to
/// `USB`). Drop it only when the service stops using the path.
pub(crate) struct HeldRoot {
    path: PathBuf,
    _arcen: File,
    _usb: File,
}

impl HeldRoot {
    /// `%ProgramData%\Arcen\USB`.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// Creates the component's directories atomically with their security, or
/// verifies the ones that exist. `%ProgramData%` lets any user create
/// folders, so an existing `Arcen`, `Arcen\USB` or `packages` that a user
/// owns or may change, or any reparse point on the way, is refused — never
/// adopted (only the elevated installer repairs it: `repair-root`). A folder
/// this call creates is checked like an existing one afterwards: whoever
/// made it (this call or a racing one), it must be what the component would
/// have made.
pub(crate) fn secure_component_root() -> Result<HeldRoot, RootError> {
    for folder in RootFolder::ALL {
        let dir = folder_path(folder);
        let failed = |detail: String| RootError {
            refusal: RootRefusal::Failed,
            detail,
        };
        match folder_facts(&dir) {
            (FolderFacts::Missing, _) => {
                let created = create_protected_dir(&dir);
                match folder_facts(&dir) {
                    (FolderFacts::Trusted, _) => {}
                    (FolderFacts::Missing, _) => {
                        return Err(failed(created.err().unwrap_or_else(|| {
                            format!("{} is gone right after it was created", dir.display())
                        })));
                    }
                    (fact, reason) => return Err(refused(&dir, fact, reason)),
                }
            }
            (FolderFacts::Trusted, _) => {
                if folder != RootFolder::Arcen {
                    reprotect(&dir).map_err(failed)?;
                }
            }
            (fact, reason) => return Err(refused(&dir, fact, reason)),
        }
    }
    hold_component_root()
}

/// Opens `Arcen`, then `USB`, each as itself and without delete sharing,
/// and checks each on its own handle. `USB` is opened by path through the
/// held `Arcen`, which nobody can rename or replace meanwhile.
fn hold_component_root() -> Result<HeldRoot, RootError> {
    let hold = |path: PathBuf| -> Result<File, RootError> {
        let folder =
            open_object(&path, LIST_DIRECTORY, SHARE_NO_DELETE).map_err(|error| RootError {
                refusal: RootRefusal::Failed,
                detail: format!("hold {}: {error}", path.display()),
            })?;
        match handle_facts(&folder, &path, true) {
            (FolderFacts::Trusted, _) => Ok(folder),
            (fact, reason) => Err(refused(&path, fact, reason)),
        }
    };
    let arcen = hold(folder_path(RootFolder::Arcen))?;
    let usb = hold(component_root())?;
    Ok(HeldRoot {
        path: component_root(),
        _arcen: arcen,
        _usb: usb,
    })
}

fn refused(dir: &Path, fact: FolderFacts, reason: Option<String>) -> RootError {
    RootError {
        refusal: arcen_usb_bridge::component_root::service_verdict(&[fact; 3])
            .err()
            .unwrap_or(RootRefusal::Failed),
        detail: reason.unwrap_or_else(|| format!("{} is not usable", dir.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `C:\ProgramData`'s own DACL on Windows 11, whose last ACE lets every
    /// user add files and folders (0x116) to any folder created in it.
    const PROGRAM_DATA_SDDL: &str = "D:PAI(A;OICIIO;GA;;;CO)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)\
         (A;OICI;0x1200a9;;;BU)(A;CI;DCLCRPCR;;;BU)";

    fn protect(path: &Path, sddl: &str) {
        let text = wide(sddl);
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: parses a constant SDDL string; freed below.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(text.as_ptr()),
                SDDL_REVISION_1,
                &raw mut descriptor,
                None,
            )
        }
        .expect("SDDL");
        let mut present = false.into();
        let mut defaulted = false.into();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        // SAFETY: reads the DACL pointer inside the descriptor.
        unsafe {
            GetSecurityDescriptorDacl(
                descriptor,
                &raw mut present,
                &raw mut dacl,
                &raw mut defaulted,
            )
        }
        .expect("DACL");
        let name = wide(&path.to_string_lossy());
        // SAFETY: a folder this test made; the DACL lives in the descriptor.
        let code = unsafe {
            SetNamedSecurityInfoW(
                PCWSTR(name.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                PSID::default(),
                PSID::default(),
                Some(dacl),
                None,
            )
        };
        // SAFETY: frees the descriptor allocated above.
        unsafe { LocalFree(HLOCAL(descriptor.0)) };
        assert!(code.is_ok(), "protect {}: {code:?}", path.display());
    }

    /// The field failure of 0.22.0 and 0.22.1: Windows Installer created
    /// `ProgramData\Arcen` before the service started, so it inherited
    /// `ProgramData`'s grant to every user. The service must refuse such a
    /// folder (and so must never let an installer make it).
    #[test]
    fn a_folder_inheriting_program_datas_user_grant_is_not_trusted() {
        let base = std::env::temp_dir().join(format!("arcen-usb-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir(&base).expect("base");
        protect(&base, PROGRAM_DATA_SDDL);
        let arcen = base.join("Arcen");
        std::fs::create_dir(&arcen).expect("Arcen");
        let (facts, reason) = folder_facts(&arcen);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(facts, FolderFacts::Untrusted, "{reason:?}");
        let reason = reason.expect("a reason");
        // Elevated, the owner is Administrators and the user grant is the
        // reason; otherwise the owner (this user) already is.
        assert!(
            reason.contains("S-1-5-32-545 change it (access mask 0x116)")
                || reason.contains("is owned by"),
            "{reason}"
        );
        assert_eq!(folder_facts(&base.join("missing")).0, FolderFacts::Missing);
    }

    /// A junction (which a standard user may make anywhere they can write)
    /// is seen as a link from its own handle and is never held as a trusted
    /// folder.
    #[test]
    fn a_junction_is_a_link_and_never_held() {
        let base = std::env::temp_dir().join(format!("arcen-usb-junction-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = base.join("target");
        std::fs::create_dir_all(&target).expect("target");
        std::fs::write(target.join("keep.txt"), "keep").expect("file");
        let link = base.join("link");
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .expect("cmd");
        let facts = folder_facts(&link).0;
        let held = hold_trusted_folder(&link, 0).is_ok();
        let _ = std::fs::remove_dir(&link);
        let kept = target.join("keep.txt").is_file();
        let _ = std::fs::remove_dir_all(&base);
        assert!(made.status.success(), "mklink: {made:?}");
        assert_eq!(facts, FolderFacts::ReparsePoint);
        assert!(!held);
        assert!(kept, "the junction's target must be untouched");
    }

    #[test]
    fn a_held_folder_is_deleted_only_when_empty() {
        let dir = std::env::temp_dir().join(format!("arcen-usb-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).expect("dir");
        std::fs::write(dir.join("f"), "x").expect("file");
        let full = open_object(&dir, DELETE, SHARE_NO_DELETE).expect("open");
        let refused = delete_if_empty(&full).is_err();
        drop(full);
        let kept = dir.is_dir();
        std::fs::remove_file(dir.join("f")).expect("empty it");
        let empty = open_object(&dir, DELETE, SHARE_NO_DELETE).expect("open");
        let deleted = delete_if_empty(&empty).is_ok();
        drop(empty);
        let gone = !dir.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(refused && kept, "a folder with a file must stay");
        assert!(
            deleted && gone,
            "an empty folder goes when the handle closes"
        );
    }
}
