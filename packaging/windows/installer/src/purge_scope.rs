// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

//! What `--purge` may delete under `--programdata` (R3-10).
//!
//! The data directory can be shared: the Windows Deck's USB component keeps
//! its state in `%ProgramData%\Arcen\USB`, and an operator may point
//! `--programdata` at a folder of their own. Purge therefore deletes only
//! the entries the installer and the Pier create there, removes the
//! directory only once it is then empty, and refuses a root that is not
//! recognisably Arcen's before it deletes anything.
//!
//! Paths are Windows paths held as text, so these rules are tested on every
//! development host.

/// The files the installer writes directly under `--programdata`.
const INSTALLER_FILES: [&str; 9] = [
    "pier.json",
    "pier-administration.md",
    "LICENSE",
    "LICENSE-EXCEPTION.md",
    "NOTICE",
    "TRADEMARKS.md",
    "THIRD_PARTY_NOTICES.md",
    "eventlog-source.ps1",
    "usbip-win2.ps1",
];

/// The folders the installer creates directly under `--programdata`.
const INSTALLER_DIRECTORIES: [&str; 5] = ["logs", "runtime", "tls", "rollback", "recovery"];

/// The files the installer's scripts and the Pier itself keep there:
/// `usbip-win2.ps1`'s marker and setup log and, retired, the
/// display-recovery journal that lived in the root before it moved to
/// `runtime` (#88). Keep retired names: an upgrade or purge must still
/// remove what an earlier build left behind.
const FILES_WRITTEN_AT_RUN_TIME: [&str; 3] = [
    "usbip-win2.installed-by-arcen.json",
    "usbip-win2-setup.log",
    "display-recovery.json",
];

/// The folders kept there at run time: the Pier's support bundles
/// (`hosts/windows/src/paths.rs`), the folder the Pier reads its sign-in
/// disclaimers from by default, and the microphone driver's rollback
/// backup that `driver\upgrade-driver.ps1` keeps.
const DIRECTORIES_WRITTEN_AT_RUN_TIME: [&str; 3] =
    ["Support", "disclaimers", "microphone-driver-backup"];

/// The files the installer writes outside `--programdata` (in `--prefix`)
/// whose previous copies it moves to `rollback` (`atomic_write`).
const PROGRAM_FILES: [&str; 2] = ["arcen-pier.exe", "arcen_credential_provider.dll"];

/// What the Pier keeps in `recovery` (`hosts/windows/src/paths.rs`
/// `recovery_dir`): the attachment record (`owner_guard.rs`), the display
/// journal's binding and, retired, the journal itself (`recovery.rs`),
/// the time-zone journal (`timezone.rs`), the local-playback journal
/// (`local_playback.rs`) and the USB lease journal
/// (`usb_forward/broker.rs`).
const RECOVERY_RECORDS: [&str; 6] = [
    "deck-attachment.record",
    "display-journal.owner",
    "display-recovery.json",
    "timezone-recovery.json",
    "local-playback.json",
    "usbip-leases.json",
];

/// Pier folders whose names an operator's own data directory may already
/// use (R4-03): purge takes only the Pier's files from them
/// ([`in_shared_folder`]) and each folder only once it is then empty.
/// A `recovery` or `rollback` may be the operator's own, accepted by the
/// installer because Administrators own it (R5-02), so they are filtered in
/// every data directory, the default `%ProgramData%\Arcen` included: a root
/// judged by its path text alone may be a sibling whose name only looks
/// like it (R6-03). `tls` and `runtime` hold only the Pier's key and agent
/// state, and `microphone-driver-backup` only the driver script's backup,
/// so they are removed whole.
const SHARED_FOLDERS: [&str; 5] = ["logs", "Support", "disclaimers", "recovery", "rollback"];

/// Whether `name`, a Pier folder directly under `--programdata`, is one
/// purge must not take whole: one of [`SHARED_FOLDERS`].
pub(crate) fn is_shared_folder(name: &str) -> bool {
    SHARED_FOLDERS
        .iter()
        .any(|shared| name.eq_ignore_ascii_case(shared))
}

/// What purge does with an entry of a shared folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SharedEntry {
    /// A file the Pier wrote: delete it.
    Remove,
    /// A Pier subfolder: take the Pier's files from it in turn.
    Descend,
    /// Not the Pier's: keep it.
    Keep,
}

/// What purge does with `name` in the shared folder `folder` (its
/// components below `--programdata`, for example `["logs", "archive"]`).
/// Folder names and the Pier's fixed file names compare case-insensitively,
/// as Windows does; a name with a variable part must have the exact form
/// its producer writes (R5-03): logs by the rule the Pier's own log
/// maintenance applies (`arcen_telemetry::is_pier_log_archive_name`,
/// `is_session_agent_log_name`). The Pier writes
/// `logs\arcen-pier.log` and `logs\arcen-secure-desktop.log`, archives as
/// `arcen-pier-<epoch>[-<n>].log` in `logs\archive`, session agents' logs
/// as `arcen-session-agent-<uuid>[-<epoch>[-<n>]].log` in `logs\sessions`
/// and `logs\archive\sessions` (`hosts/windows/src/paths.rs`,
/// `log_maintenance.rs`), support bundles as
/// `arcen-support-<time>-<pid>[-<n>].zip`, staged as `.<name>.partial`, in
/// `Support` (`arcen_observability`), the records of [`RECOVERY_RECORDS`]
/// in `recovery`, and the installer moves a replaced file to
/// `rollback\<name>.pre-<time>`. Nothing writes in `disclaimers`: the Pier
/// only reads the operator's texts there. `extra`: as for
/// [`is_pier_owned`].
pub(crate) fn in_shared_folder(
    folder: &[&str],
    name: &str,
    is_dir: bool,
    extra: &[&str],
) -> SharedEntry {
    let is = |own: &str| name.eq_ignore_ascii_case(own);
    let lower: Vec<String> = folder
        .iter()
        .map(|part| part.to_ascii_lowercase())
        .collect();
    let lower: Vec<&str> = lower.iter().map(String::as_str).collect();
    match (lower.as_slice(), is_dir) {
        (["logs"], true) if is("archive") || is("sessions") => SharedEntry::Descend,
        // The credential provider's opt-in diagnostics and their switch
        // (`hosts/windows/credential-provider/src/log.rs`) are the Pier's too.
        (["logs"], false)
            if is("arcen-pier.log")
                || is("arcen-secure-desktop.log")
                || is("credential-provider.log")
                || is("enable-cp-diagnostics") =>
        {
            SharedEntry::Remove
        }
        (["logs", "archive"], true) if is("sessions") => SharedEntry::Descend,
        (["logs", "archive"], false) if arcen_telemetry::is_pier_log_archive_name(name) => {
            SharedEntry::Remove
        }
        (["logs", "sessions"] | ["logs", "archive", "sessions"], false)
            if arcen_telemetry::is_session_agent_log_name(name) =>
        {
            SharedEntry::Remove
        }
        (["support"], false)
            if is_support_bundle(name)
                || between(name, ".", ".partial").is_some_and(is_support_bundle) =>
        {
            SharedEntry::Remove
        }
        (["recovery"], false) if is_recovery_record(name) => SharedEntry::Remove,
        (["rollback"], false) if is_rollback_copy(name, extra) => SharedEntry::Remove,
        _ => SharedEntry::Keep,
    }
}

/// The part of `name` between `prefix` and `suffix`, both compared
/// case-insensitively.
fn between<'a>(name: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    let rest = name
        .get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .and_then(|_| name.get(prefix.len()..))?;
    let cut = rest.len().checked_sub(suffix.len())?;
    rest.get(cut..)
        .filter(|tail| tail.eq_ignore_ascii_case(suffix))
        .and_then(|_| rest.get(..cut))
}

/// `text` as `format!("{}")` writes a `T`: no sign, no leading zero.
fn decimal<T: std::str::FromStr + ToString>(text: &str) -> bool {
    text.parse::<T>()
        .is_ok_and(|value| value.to_string() == text)
}

/// `arcen_observability::support_bundle::COLLISION_LIMIT`: a bundle's
/// collision suffix is `-1` up to one below it.
const SUPPORT_COLLISION_LIMIT: u16 = 100;

/// `arcen-support-<time>-<pid>[-<n>].zip`, as
/// `arcen_observability::support_bundle::pier_archive_name` and
/// `write_archive` name a Pier's bundle.
fn is_support_bundle(name: &str) -> bool {
    let Some(stem) = between(name, "arcen-support-", ".zip") else {
        return false;
    };
    let mut pieces = stem.split('-');
    let named = |time: &str, pid: &str| decimal::<u64>(time) && decimal::<u32>(pid);
    match (pieces.next(), pieces.next(), pieces.next(), pieces.next()) {
        (Some(time), Some(pid), None, None) => named(time, pid),
        (Some(time), Some(pid), Some(suffix), None) => {
            named(time, pid)
                && decimal::<u16>(suffix)
                && suffix
                    .parse::<u16>()
                    .is_ok_and(|suffix| (1..SUPPORT_COLLISION_LIMIT).contains(&suffix))
        }
        _ => false,
    }
}

/// One of [`RECOVERY_RECORDS`], the `<stem>.tmp-<pid>` its interrupted
/// write left (`write_atomic_bytes` in `hosts/windows/src/recovery.rs`),
/// or the unreadable attachment record set aside (`owner_guard.rs`).
fn is_recovery_record(name: &str) -> bool {
    let listed = |candidate: &str| {
        RECOVERY_RECORDS
            .iter()
            .any(|own| candidate.eq_ignore_ascii_case(own))
    };
    listed(name)
        || name.eq_ignore_ascii_case("deck-attachment.record.unreadable")
        || name.rsplit_once(".tmp-").is_some_and(|(stem, pid)| {
            decimal::<u32>(pid)
                && RECOVERY_RECORDS.iter().any(|own| {
                    own.rsplit_once('.')
                        .is_some_and(|(own_stem, _)| stem.eq_ignore_ascii_case(own_stem))
                })
        })
}

/// The TLS files installers 0.9.8 to 0.20.x replaced through `atomic_write`,
/// so their previous copies, an old private key among them, sit in
/// `rollback` (`arcen_transport::cert_store` `MaterialPaths`: the
/// certificate and key on `--force`, the pins and marker from
/// `write_pins_and_marker`). Retired: current installers no longer move
/// them there, but purge must still remove what those builds left.
const RETIRED_ROLLBACK_PAYLOADS: [&str; 5] = [
    "host.crt",
    "host.key",
    "host.cert-sha256",
    "host.spki-sha256",
    "host.generated-by-arcen",
];

/// `<name>.pre-<time>`, the copy `atomic_write` moves a replaced file to:
/// `name` one of [`INSTALLER_FILES`], [`PROGRAM_FILES`],
/// [`RETIRED_ROLLBACK_PAYLOADS`] or `extra`.
fn is_rollback_copy(name: &str, extra: &[&str]) -> bool {
    name.rsplit_once(".pre-").is_some_and(|(payload, time)| {
        decimal::<u64>(time)
            && [
                &INSTALLER_FILES[..],
                &PROGRAM_FILES[..],
                &RETIRED_ROLLBACK_PAYLOADS[..],
                extra,
            ]
            .iter()
            .any(|names| names.iter().any(|own| payload.eq_ignore_ascii_case(own)))
    })
}

/// Files whose presence marks a directory as a Pier data directory, for a
/// `--programdata` not named `Arcen`.
pub(crate) const PURGE_MARKERS: [&str; 2] = ["pier.json", "pier-administration.md"];

/// Whether `name`, an entry directly under `--programdata` that is a
/// folder when `is_dir` and a plain file otherwise, is the Pier's: a
/// folder of [`INSTALLER_DIRECTORIES`] or [`DIRECTORIES_WRITTEN_AT_RUN_TIME`],
/// or a file of [`INSTALLER_FILES`], [`FILES_WRITTEN_AT_RUN_TIME`] or
/// `extra` (the pinned usbip-win2 installer's file name), or the
/// `.<name>.new-<pid>` an interrupted write of one of them left behind.
/// A folder under a file's name, or a file under a folder's, is not the
/// Pier's (R5-02). Compared case-insensitively, as Windows does.
pub(crate) fn is_pier_owned(name: &str, is_dir: bool, extra: &[&str]) -> bool {
    let listed = |candidate: &str, names: &[&[&str]]| {
        names
            .iter()
            .any(|names| names.iter().any(|own| candidate.eq_ignore_ascii_case(own)))
    };
    if is_dir {
        return listed(
            name,
            &[
                &INSTALLER_DIRECTORIES[..],
                &DIRECTORIES_WRITTEN_AT_RUN_TIME[..],
            ][..],
        );
    }
    let owned = |candidate: &str| {
        listed(
            candidate,
            &[&INSTALLER_FILES[..], &FILES_WRITTEN_AT_RUN_TIME[..], extra][..],
        )
    };
    if owned(name) {
        return true;
    }
    name.strip_prefix('.')
        .and_then(|rest| rest.rsplit_once(".new-"))
        .is_some_and(|(payload, pid)| {
            !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()) && owned(payload)
        })
}

/// `path` without quotes, the `\\?\` prefix or trailing separators, with
/// `/` read as `\`. Nothing else is trimmed: a space or any other character
/// a Windows file name may hold is part of the name (R6-03).
fn normalized(path: &str) -> String {
    let unified = path.trim_matches('"').replace('/', "\\");
    let bare = unified.strip_prefix(r"\\?\").unwrap_or(unified.as_str());
    bare.trim_end_matches('\\').to_owned()
}

/// Why `programdata` is not a directory `--purge` may delete from, or
/// `None` when it is: refused are a drive or filesystem root,
/// `system_programdata` (`%ProgramData%`) itself, and a directory neither
/// named `Arcen` nor holding one of [`PURGE_MARKERS`] (`marked`).
pub(crate) fn purge_root_refusal(
    programdata: &str,
    system_programdata: &str,
    marked: bool,
) -> Option<String> {
    let path = normalized(programdata);
    let last = path.rsplit('\\').next().unwrap_or("");
    // Win32 drops trailing spaces and dots from a path's last name, so
    // `C:\ ` opens `C:\`: the refusals compare without them, which only
    // refuses more. The `Arcen` name below still compares exactly.
    let win32 = |text: &str| text.trim_end_matches([' ', '.']).to_owned();
    let resolved_last = win32(last);
    if resolved_last.is_empty() || resolved_last.ends_with(':') {
        return Some(format!(
            "{programdata} is a drive or filesystem root, not a Pier data directory"
        ));
    }
    if win32(path.as_str()).eq_ignore_ascii_case(&win32(normalized(system_programdata).as_str())) {
        return Some(format!(
            "{programdata} is %ProgramData% itself, not the Pier's directory inside it"
        ));
    }
    if !last.eq_ignore_ascii_case("Arcen") && !marked {
        return Some(format!(
            "{programdata} is not named Arcen and holds neither {}, so it is not known to \
             be a Pier data directory",
            PURGE_MARKERS.join(" nor ")
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_piers_own_entries_are_purged() {
        let extra = ["USBip-0.9.8.1-x64.exe"];
        for (name, is_dir) in [
            ("pier.json", false),
            ("LOGS", true),
            ("tls", true),
            ("Support", true),
            ("usbip-win2-setup.log", false),
            ("microphone-driver-backup", true),
            ("usbip-0.9.8.1-X64.EXE", false),
            (".pier.json.new-4242", false),
        ] {
            assert!(is_pier_owned(name, is_dir, &extra), "{name}");
        }
        for (name, is_dir) in [
            ("USB", true),
            ("usb-component-uninstall.txt", false),
            ("Deck", true),
            ("notes.txt", false),
            (".pier.json.new-", false),
            (".pier.json.new-12a", false),
            (".notes.txt.new-4242", false),
            ("pier.json.bak", false),
            // R5-02: the expected kind, or it is not the Pier's.
            ("LICENSE", true),
            (".pier.json.new-4242", true),
            ("tls", false),
            ("Support", false),
        ] {
            assert!(!is_pier_owned(name, is_dir, &extra), "{name}");
        }
    }

    /// R4-03: in a folder an operator's directory may share, only the
    /// files the Pier writes go.
    #[test]
    fn shared_folders_give_up_only_the_piers_files() {
        use SharedEntry::{Descend, Keep, Remove};
        assert!(is_shared_folder("LOGS") && is_shared_folder("support"));
        assert!(!is_shared_folder("tls") && !is_shared_folder("runtime"));
        // R5-02, R6-03: `recovery` and `rollback` may be the operator's,
        // and are filtered in every root, the default one included.
        assert!(is_shared_folder("Recovery") && is_shared_folder("rollback"));
        for (folder, name, is_dir, expected) in [
            (&["logs"][..], "arcen-pier.log", false, Remove),
            (&["Logs"][..], "ARCEN-SECURE-DESKTOP.LOG", false, Remove),
            (&["logs"][..], "credential-provider.log", false, Remove),
            (&["logs"][..], "enable-cp-diagnostics", false, Remove),
            (&["logs"][..], "sessions", true, Descend),
            (&["logs"][..], "archive", true, Descend),
            (
                &["logs", "archive"][..],
                "arcen-pier-1720000000-1.log",
                false,
                Remove,
            ),
            (&["logs", "archive"][..], "sessions", true, Descend),
            (
                &["logs", "archive", "sessions"][..],
                "arcen-session-agent-01234567-89ab-cdef-8123-456789abcdef.log",
                false,
                Remove,
            ),
            (
                &["Support"][..],
                "arcen-support-1794726245-42.zip",
                false,
                Remove,
            ),
            (
                &["Support"][..],
                ".arcen-support-1794726245-42.zip.partial",
                false,
                Remove,
            ),
            (&["logs"][..], "backup.log", false, Keep),
            (&["logs"][..], "arcen-pier.log", true, Keep),
            (&["logs"][..], "nightly", true, Keep),
            (
                &["logs", "sessions"][..],
                "arcen-session-agent-.log",
                false,
                Keep,
            ),
            (&["logs", "archive"][..], "arcen-pier.log", false, Keep),
            (&["Support"][..], "report.zip", false, Keep),
            (&["disclaimers"][..], "en_US.txt", false, Keep),
            // R5-03: the variable parts in the form their producer writes.
            (
                &["logs", "archive"][..],
                "arcen-pier-private.log",
                false,
                Keep,
            ),
            (
                &["logs", "sessions"][..],
                "arcen-session-agent-private.log",
                false,
                Keep,
            ),
            (
                &["Support"][..],
                "arcen-support-1794726245-42-99.zip",
                false,
                Remove,
            ),
            (&["Support"][..], "arcen-support-old-copy.zip", false, Keep),
            (
                &["Support"][..],
                "arcen-support-1794726245-42-100.zip",
                false,
                Keep,
            ),
            (
                &["Support"][..],
                ".arcen-support-x.zip.partial",
                false,
                Keep,
            ),
            // R5-02: in a shared `recovery` or `rollback`, only what the
            // Pier and the installer write there.
            (&["recovery"][..], "timezone-recovery.json", false, Remove),
            (&["recovery"][..], "deck-attachment.tmp-4242", false, Remove),
            (
                &["recovery"][..],
                "deck-attachment.record.unreadable",
                false,
                Remove,
            ),
            (&["recovery"][..], "operator-restore.json", false, Keep),
            (&["recovery"][..], "notes.tmp-4242", false, Keep),
            (&["recovery"][..], "timezone-recovery.json", true, Keep),
            (
                &["rollback"][..],
                "arcen-pier.exe.pre-1720000000",
                false,
                Remove,
            ),
            (
                &["rollback"][..],
                "USBIP-0.9.8.1-x64.exe.pre-1",
                false,
                Remove,
            ),
            (
                &["rollback"][..],
                "database.bak.pre-1720000000",
                false,
                Keep,
            ),
            (&["rollback"][..], "pier.json.pre-yesterday", false, Keep),
            // Review of R6-03: the TLS copies released installers left in a
            // default root's `rollback`, an old private key among them.
            (&["rollback"][..], "host.key.pre-1720000000", false, Remove),
            (
                &["rollback"][..],
                "HOST.GENERATED-BY-ARCEN.pre-1",
                false,
                Remove,
            ),
            (&["rollback"][..], "host.key.pre-x", false, Keep),
        ] {
            assert_eq!(
                in_shared_folder(folder, name, is_dir, &["USBip-0.9.8.1-x64.exe"]),
                expected,
                "{folder:?} {name}"
            );
        }
    }

    #[test]
    fn purge_refuses_a_root_that_is_not_recognisably_arcens() {
        let system = r"C:\ProgramData";
        assert_eq!(
            purge_root_refusal(r"C:\ProgramData\Arcen", system, false),
            None
        );
        assert_eq!(
            purge_root_refusal(r"c:/programdata/ARCEN/", system, false),
            None
        );
        assert_eq!(
            purge_root_refusal(r"D:\Staging\pier-data", system, true),
            None
        );

        for root in [r"C:\", "C:", r"\\?\C:\", r"\"] {
            assert!(
                purge_root_refusal(root, system, true).is_some_and(|why| why.contains("root")),
                "{root}"
            );
        }
        assert!(
            purge_root_refusal(r"C:\ProgramData\", system, true)
                .is_some_and(|why| why.contains("%ProgramData%"))
        );
        assert!(
            purge_root_refusal(r"D:\Shared", system, false)
                .is_some_and(|why| why.contains("not named Arcen"))
        );
        // R6-03: a character a Windows name may hold is part of the name,
        // never trimmed into `Arcen`; trailing spaces and dots Win32 drops
        // only widen the refusals.
        for root in [
            "C:\\ProgramData\\Arcen\u{a0}",
            "C:\\ProgramData\\Arcen\u{3000}",
        ] {
            assert!(
                purge_root_refusal(root, system, false)
                    .is_some_and(|why| why.contains("not named Arcen")),
                "{root}"
            );
        }
        for root in [r"C:\ ", r"C:\.", r"C:\ProgramData\.."] {
            assert!(
                purge_root_refusal(root, system, true).is_some_and(|why| why.contains("root")),
                "{root}"
            );
        }
        assert!(
            purge_root_refusal(r"C:\ProgramData. ", system, true)
                .is_some_and(|why| why.contains("%ProgramData%"))
        );
    }
}
