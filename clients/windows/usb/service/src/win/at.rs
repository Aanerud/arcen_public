// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Work below `%ProgramData%\Arcen` relative to a folder handle the caller
//! holds, never by path: opening a child, listing, moving into another held
//! folder and deleting a tree. Every open
//! uses `FILE_OPEN_REPARSE_POINT`, so a link (junction, symbolic link, mount
//! point) is opened, moved or deleted as itself and never followed.

use std::fs::File;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};

use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_FOR_BACKUP_INTENT,
    FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, FileRenameInformation, NtCreateFile,
    NtSetInformationFile,
};
use windows::Win32::Foundation::{
    ERROR_NO_MORE_FILES, HANDLE, RtlNtStatusToDosError, UNICODE_STRING,
};
use windows::Win32::Security::PSECURITY_DESCRIPTOR;
use windows::Win32::Storage::FileSystem::{
    FILE_ACCESS_RIGHTS, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    FILE_DISPOSITION_INFO_EX, FILE_DISPOSITION_INFO_EX_FLAGS, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_FULL_DIR_INFO, FILE_RENAME_INFO, FILE_SHARE_MODE, FileDispositionInfoEx,
    FileFullDirectoryInfo, FileFullDirectoryRestartInfo, GetFileInformationByHandleEx,
    SetFileInformationByHandle,
};
use windows::Win32::System::IO::IO_STATUS_BLOCK;
use windows::core::PWSTR;

use super::common::{DELETE, FILE_ATTRIBUTE_REPARSE_POINT, READ_CONTROL, SYNCHRONIZE};

/// Listing a folder (`FILE_LIST_DIRECTORY`).
pub(crate) const FILE_LIST_DIRECTORY: u32 = 0x1;
/// Making a subfolder (`FILE_ADD_SUBDIRECTORY`).
pub(crate) const FILE_ADD_SUBDIRECTORY: u32 = 0x4;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const SHARE_READ_WRITE: u32 = 0x3;
const SHARE_ALL: u32 = 0x7;
const OBJ_CASE_INSENSITIVE: u32 = 0x40;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

/// Opens `name`, a single path component, inside the folder `parent`: an
/// existing object (`create` `None`) or a new folder with the security
/// descriptor `create` gives. A link is opened as the link. The handle can
/// always read the object's attributes and security, so it can be checked.
pub(crate) fn open_at(
    parent: &File,
    name: &str,
    access: u32,
    share: u32,
    create: Option<PSECURITY_DESCRIPTOR>,
) -> std::io::Result<File> {
    if name.is_empty() || name.contains(['\\', '/']) || name == "." || name == ".." {
        return Err(std::io::Error::other(format!("{name:?} is not one name")));
    }
    let mut units: Vec<u16> = name.encode_utf16().collect();
    let length = u16::try_from(units.len() * 2).map_err(std::io::Error::other)?;
    let object_name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: PWSTR(units.as_mut_ptr()),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: u32::try_from(size_of::<OBJECT_ATTRIBUTES>()).unwrap_or(0),
        RootDirectory: HANDLE(parent.as_raw_handle()),
        ObjectName: &raw const object_name,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: create.map_or(std::ptr::null(), |descriptor| descriptor.0.cast_const()),
        SecurityQualityOfService: std::ptr::null(),
    };
    let mut handle = HANDLE::default();
    let mut status_block = IO_STATUS_BLOCK::default();
    let mut options =
        FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_FOR_BACKUP_INTENT;
    if create.is_some() {
        options |= FILE_DIRECTORY_FILE;
    }
    // SAFETY: valid attributes whose name and descriptor outlive the call;
    // the handle is owned by the File returned below.
    let status = unsafe {
        NtCreateFile(
            &raw mut handle,
            FILE_ACCESS_RIGHTS(access | READ_CONTROL | SYNCHRONIZE | FILE_READ_ATTRIBUTES),
            &raw const attributes,
            &raw mut status_block,
            None,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            FILE_SHARE_MODE(share),
            if create.is_some() {
                FILE_CREATE
            } else {
                FILE_OPEN
            },
            options,
            None,
            0,
        )
    };
    nt_result(status)?;
    // SAFETY: a handle NtCreateFile just opened for us.
    Ok(unsafe { File::from_raw_handle(handle.0) })
}

/// An entry of a listed folder.
pub(crate) struct Entry {
    pub(crate) name: String,
    pub(crate) attributes: u32,
}

impl Entry {
    /// A folder that is not a link: the only kind a tree walk descends into.
    pub(crate) fn is_plain_folder(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_DIRECTORY != 0
            && self.attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
    }
}

/// The entries of the folder `dir` (opened with [`FILE_LIST_DIRECTORY`]),
/// without `.` and `..`.
pub(crate) fn entries(dir: &File) -> std::io::Result<Vec<Entry>> {
    let mut found = Vec::new();
    let mut buffer = vec![0_u64; 8192];
    let bytes = u32::try_from(buffer.len() * size_of::<u64>()).unwrap_or(u32::MAX);
    let mut class = FileFullDirectoryRestartInfo;
    loop {
        // SAFETY: fills `buffer` with FILE_FULL_DIR_INFO records.
        let listed = unsafe {
            GetFileInformationByHandleEx(
                HANDLE(dir.as_raw_handle()),
                class,
                buffer.as_mut_ptr().cast(),
                bytes,
            )
        };
        match listed {
            Ok(()) => {}
            Err(error) if error.code() == ERROR_NO_MORE_FILES.to_hresult() => break,
            Err(error) => return Err(error.into()),
        }
        class = FileFullDirectoryInfo;
        let base = buffer.as_ptr().cast::<u8>();
        let mut offset = 0_usize;
        loop {
            // SAFETY: `offset` follows NextEntryOffset inside the filled
            // buffer; each record holds its name right after the header.
            let (next, attributes, name) = unsafe {
                // Records start on 8-byte boundaries of a u64 buffer, and
                // are read unaligned anyway.
                #[allow(clippy::cast_ptr_alignment)]
                let record = base.add(offset).cast::<FILE_FULL_DIR_INFO>();
                let header = record.read_unaligned();
                let units = std::slice::from_raw_parts(
                    (&raw const (*record).FileName).cast::<u16>(),
                    header.FileNameLength as usize / 2,
                );
                (
                    header.NextEntryOffset,
                    header.FileAttributes,
                    String::from_utf16_lossy(units),
                )
            };
            if name != "." && name != ".." {
                found.push(Entry { name, attributes });
            }
            if next == 0 {
                break;
            }
            offset += next as usize;
        }
    }
    Ok(found)
}

/// Moves the open object (a file, a folder or a link, as itself) into the
/// folder `into`, as `name`, which must not be taken.
pub(crate) fn move_into(object: &File, into: &File, name: &str) -> std::io::Result<()> {
    let units: Vec<u16> = name.encode_utf16().collect();
    let bytes = size_of::<FILE_RENAME_INFO>() + units.len() * size_of::<u16>();
    let mut buffer = vec![0_u64; bytes.div_ceil(size_of::<u64>())];
    let record = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    let mut status_block = IO_STATUS_BLOCK::default();
    // SAFETY: `buffer` holds a FILE_RENAME_INFORMATION (the same layout as
    // FILE_RENAME_INFO) and the name; ReplaceIfExists stays false; the name
    // is relative to `into`, which outlives the call. (The Win32
    // SetFileInformationByHandle refuses a RootDirectory.)
    let status = unsafe {
        (*record).RootDirectory = HANDLE(into.as_raw_handle());
        (*record).FileNameLength = u32::try_from(units.len() * 2).unwrap_or(0);
        std::ptr::copy_nonoverlapping(
            units.as_ptr(),
            (&raw mut (*record).FileName).cast::<u16>(),
            units.len(),
        );
        NtSetInformationFile(
            HANDLE(object.as_raw_handle()),
            &raw mut status_block,
            record.cast_const().cast(),
            u32::try_from(bytes).unwrap_or(0),
            FileRenameInformation,
        )
    };
    nt_result(status)
}

fn nt_result(status: windows::Win32::Foundation::NTSTATUS) -> std::io::Result<()> {
    if status.is_ok() {
        return Ok(());
    }
    // SAFETY: converts a status code.
    let code = unsafe { RtlNtStatusToDosError(status) };
    Err(std::io::Error::from_raw_os_error(
        i32::try_from(code).unwrap_or(i32::MAX),
    ))
}

/// Deletes the open object (opened with `DELETE`) at once, read-only or
/// not; a folder must be empty.
fn delete_now(object: &File) -> std::io::Result<()> {
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_INFO_EX_FLAGS(
            FILE_DISPOSITION_FLAG_DELETE.0
                | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS.0
                | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE.0,
        ),
    };
    // SAFETY: an open handle and a FILE_DISPOSITION_INFO_EX.
    unsafe {
        SetFileInformationByHandle(
            HANDLE(object.as_raw_handle()),
            FileDispositionInfoEx,
            (&raw const info).cast(),
            u32::try_from(size_of::<FILE_DISPOSITION_INFO_EX>()).unwrap_or(0),
        )
    }
    .map_err(std::io::Error::from)
}

/// Deletes `name` inside the folder `parent` and everything below it,
/// descending only into plain folders: a link is deleted as the link.
pub(crate) fn remove_tree_at(parent: &File, name: &str) -> std::io::Result<()> {
    let object = open_at(
        parent,
        name,
        DELETE | FILE_LIST_DIRECTORY | READ_CONTROL,
        SHARE_ALL,
        None,
    )?;
    let attributes = {
        use std::os::windows::fs::MetadataExt as _;
        object.metadata()?.file_attributes()
    };
    let plain_folder = Entry {
        name: String::new(),
        attributes,
    }
    .is_plain_folder();
    if plain_folder {
        for entry in entries(&object)? {
            remove_tree_at(&object, &entry.name)?;
        }
    }
    delete_now(&object)
}

/// Opens `name` inside `parent` to move it: the object itself, never
/// followed, kept from being renamed by anyone else meanwhile.
pub(crate) fn open_to_move(parent: &File, name: &str) -> std::io::Result<File> {
    open_at(parent, name, DELETE | READ_CONTROL, SHARE_READ_WRITE, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::common::{SHARE_NO_DELETE, open_object};

    /// A tree with a junction inside goes; the junction's target and its
    /// file stay. Moving moves a link as itself.
    #[test]
    fn deleting_and_moving_relative_to_a_held_folder_never_follow_a_link() {
        let base = std::env::temp_dir().join(format!("arcen-usb-at-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).expect("outside");
        std::fs::write(outside.join("keep.txt"), "keep").expect("keep");
        let tree = base.join("tree");
        std::fs::create_dir_all(tree.join("a").join("b")).expect("tree");
        std::fs::write(tree.join("a").join("b").join("f.txt"), "x").expect("file");
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(tree.join("a").join("link"))
            .arg(&outside)
            .output()
            .expect("cmd");
        let held = open_object(
            &base,
            FILE_LIST_DIRECTORY | FILE_ADD_SUBDIRECTORY,
            SHARE_NO_DELETE,
        )
        .expect("hold base");
        let listed: Vec<String> = entries(&held)
            .expect("list")
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        // A child opened for listing alone can still be checked (the
        // uninstall checks USB that way).
        let checked = open_at(&held, "tree", FILE_LIST_DIRECTORY, SHARE_NO_DELETE, None)
            .map(|child| crate::win::common::handle_facts(&child, &tree, true).0);
        let removed = remove_tree_at(&held, "tree");
        let kept = outside.join("keep.txt").is_file();
        let gone = !tree.exists();
        // A junction moved into another held folder stays a junction.
        let made2 = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(base.join("link2"))
            .arg(&outside)
            .output()
            .expect("cmd");
        std::fs::create_dir(base.join("into")).expect("into");
        let into = open_object(&base.join("into"), FILE_ADD_SUBDIRECTORY, SHARE_NO_DELETE)
            .expect("hold into");
        let moved = open_to_move(&held, "link2").and_then(|link| move_into(&link, &into, "link2"));
        drop(into);
        let moved_is_link = crate::win::common::folder_facts(&base.join("into").join("link2")).0;
        let still_kept = outside.join("keep.txt").is_file();
        drop(held);
        let _ = std::fs::remove_dir(base.join("into").join("link2"));
        let _ = std::fs::remove_dir_all(&base);
        assert!(made.status.success() && made2.status.success());
        assert!(listed.contains(&"tree".to_owned()) && listed.contains(&"outside".to_owned()));
        assert!(
            checked.as_ref().is_ok_and(|facts| {
                *facts != arcen_usb_bridge::component_root::FolderFacts::Unreadable
            }),
            "{checked:?}"
        );
        assert!(removed.is_ok(), "{removed:?}");
        assert!(gone && kept, "the tree goes, the junction's target stays");
        assert!(moved.is_ok(), "{moved:?}");
        assert_eq!(
            moved_is_link,
            arcen_usb_bridge::component_root::FolderFacts::ReparsePoint
        );
        assert!(still_kept);
    }
}
