// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The canonical log file of a Pier that writes its own (Linux, macOS),
//! rotated by size, and its rotated files pruned by age, under the shared
//! `logging.rotate_mb` and `logging.retention_days` (see
//! `arcen_session::operator_policy`).
//!
//! A rotated file is named `<name>-<YYYYMMDD>-<unix seconds>`, the name
//! logrotate's `dateext` gives on Linux, so either may rotate the file and
//! the pruning sees both. How the file is opened (its mode, its owner) is
//! the Pier's: it passes the opener.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use arcen_telemetry::{
    LogFileId, LogFileKind, LogFileRecord, MAX_LOG_FILE_RECORDS, RetentionPolicy,
    plan_log_maintenance,
};

/// Opens the active log file for appending, creating it if needed.
pub type LogFileOpener = fn(&Path) -> io::Result<File>;

/// An append-only log file that starts a new file once the next write would
/// take it past its rotation size.
#[derive(Debug)]
pub struct RotatingFile {
    path: PathBuf,
    file: File,
    written: u64,
    limit: u64,
    open: LogFileOpener,
}

impl RotatingFile {
    /// Opens `path` with `open`, to be rotated past `limit` bytes.
    ///
    /// # Errors
    ///
    /// The file cannot be opened or inspected.
    pub fn open(path: PathBuf, limit: u64, open: LogFileOpener) -> io::Result<Self> {
        let file = open(&path)?;
        let written = file.metadata()?.len();
        Ok(Self {
            path,
            file,
            written,
            limit: limit.max(1),
            open,
        })
    }

    /// The active file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Opens the active file again, after something else rotated it.
    ///
    /// # Errors
    ///
    /// The file cannot be flushed, opened or inspected.
    pub fn reopen(&mut self) -> io::Result<()> {
        self.file.flush()?;
        let file = (self.open)(&self.path)?;
        self.written = file.metadata()?.len();
        self.file = file;
        Ok(())
    }

    /// Moves the active file aside and starts a new one.
    ///
    /// # Errors
    ///
    /// The file cannot be renamed or a new one opened. The current file
    /// stays in use at the active path: when the new file cannot be opened
    /// (no descriptors, no space, over quota), the rotated file is moved
    /// back, so later writes, rotations and logrotate still find it.
    pub fn rotate(&mut self) -> io::Result<PathBuf> {
        self.file.flush()?;
        let archive = archive_path(&self.path, SystemTime::now());
        fs::rename(&self.path, &archive)?;
        match (self.open)(&self.path) {
            Ok(file) => {
                self.file = file;
                self.written = 0;
                Ok(archive)
            }
            Err(error) => {
                // Best effort: if this fails too, the file keeps being
                // written under the archive name, as before the fix.
                let _ = fs::rename(&archive, &self.path);
                Err(error)
            }
        }
    }
}

impl Write for RotatingFile {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let incoming = u64::try_from(buffer.len()).unwrap_or(u64::MAX);
        if self.written > 0 && self.written.saturating_add(incoming) > self.limit {
            // A log that cannot rotate keeps logging into the same file; the
            // next attempt is one rotation size later.
            if self.rotate().is_err() {
                self.written = 0;
            }
        }
        let written = self.file.write(buffer)?;
        self.written = self
            .written
            .saturating_add(u64::try_from(written).unwrap_or(u64::MAX));
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// The name `active` is rotated to at `now`: `<name>-<YYYYMMDD>-<seconds>`,
/// with `-<n>` added when that name is taken.
#[must_use]
pub fn archive_path(active: &Path, now: SystemTime) -> PathBuf {
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |age| age.as_secs());
    let (year, month, day) = civil_date(seconds / 86_400);
    let name = active
        .file_name()
        .map_or_else(|| "log".into(), |name| name.to_string_lossy().into_owned());
    let base = format!("{name}-{year:04}{month:02}{day:02}-{seconds}");
    let mut candidate = active.with_file_name(&base);
    let mut suffix = 1u32;
    while fs::symlink_metadata(&candidate).is_ok() {
        candidate = active.with_file_name(format!("{base}-{suffix}"));
        suffix = suffix.saturating_add(1);
    }
    candidate
}

/// Proleptic Gregorian `(year, month, day)` of a day count since 1970-01-01.
fn civil_date(days: u64) -> (u64, u64, u64) {
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

/// Deletes the rotated files of `active` (regular files named `<name>-…` in
/// its directory, compressed or not) that `policy` no longer keeps.
/// Returns how many were deleted.
///
/// # Errors
///
/// The directory cannot be read, holds more rotated files than one pass
/// considers, or a file cannot be deleted.
pub fn prune_archives(
    active: &Path,
    policy: &RetentionPolicy,
    now: SystemTime,
) -> Result<usize, String> {
    let directory = active
        .parent()
        .ok_or_else(|| format!("managed log has no parent: {}", active.display()))?;
    let active_name = active
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("managed log name is not UTF-8: {}", active.display()))?;
    let prefix = format!("{active_name}-");
    let mut archives = Vec::new();
    let entries = fs::read_dir(directory)
        .map_err(|error| format!("enumerate {}: {error}", directory.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("enumerate {}: {error}", directory.display()))?;
        let archive = entry.path();
        let metadata = fs::symlink_metadata(&archive)
            .map_err(|error| format!("inspect {}: {error}", archive.display()))?;
        let recognized = archive
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(&prefix));
        if recognized && metadata.is_file() && !metadata.file_type().is_symlink() {
            archives.push((archive, metadata));
        }
        if archives.len() > MAX_LOG_FILE_RECORDS {
            return Err(format!(
                "recognized log count exceeds {MAX_LOG_FILE_RECORDS}"
            ));
        }
    }
    let records = archives
        .iter()
        .enumerate()
        .map(|(index, (_, metadata))| LogFileRecord {
            id: LogFileId::new(u32::try_from(index).unwrap_or(u32::MAX)),
            kind: LogFileKind::Archive,
            size_bytes: metadata.len(),
            age_seconds: metadata
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .map_or(0, |age| age.as_secs()),
        })
        .collect::<Vec<_>>();
    let plan = plan_log_maintenance(policy, &records).map_err(|error| error.to_string())?;
    let mut deleted = 0;
    for id in plan.delete {
        let Some((archive, _)) = usize::try_from(id.value())
            .ok()
            .and_then(|index| archives.get(index))
        else {
            continue;
        };
        fs::remove_file(archive)
            .map_err(|error| format!("delete expired log {}: {error}", archive.display()))?;
        deleted += 1;
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "arcen-rotating-file-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        fs::create_dir_all(&directory).expect("scratch");
        directory
    }

    fn append(path: &Path) -> io::Result<File> {
        fs::OpenOptions::new().create(true).append(true).open(path)
    }

    #[test]
    fn rotated_names_match_logrotate_dateext_and_never_collide() {
        let directory = scratch("names");
        let active = directory.join("arcen-pier.log");
        // 2026-11-20T12:00:00Z.
        let now = UNIX_EPOCH + Duration::from_secs(1_795_176_000);
        let first = archive_path(&active, now);
        assert_eq!(
            first.file_name().expect("name"),
            "arcen-pier.log-20261120-1795176000"
        );
        fs::write(&first, b"taken").expect("taken");
        assert_eq!(
            archive_path(&active, now).file_name().expect("name"),
            "arcen-pier.log-20261120-1795176000-1"
        );
        assert_eq!(civil_date(0), (1970, 1, 1));
        assert_eq!(civil_date(11_016), (2000, 2, 29));
        fs::remove_dir_all(&directory).expect("cleanup");
    }

    #[test]
    fn a_write_that_would_pass_the_size_starts_a_new_file_and_keeps_records_whole() {
        let directory = scratch("rotate");
        let active = directory.join("arcen-pier.log");
        let mut log = RotatingFile::open(active.clone(), 10, append).expect("open");
        log.write_all(b"12345678\n").expect("first");
        log.write_all(b"abcdefgh\n").expect("second");
        log.write_all(b"ABCDEFGH\n").expect("third");
        log.flush().expect("flush");
        assert_eq!(fs::read(&active).expect("active"), b"ABCDEFGH\n");
        let mut rotated: Vec<_> = fs::read_dir(&directory)
            .expect("list")
            .map(|entry| entry.expect("entry").path())
            .filter(|path| path != &active)
            .map(|path| fs::read(path).expect("archive"))
            .collect();
        rotated.sort();
        assert_eq!(
            rotated,
            vec![b"12345678\n".to_vec(), b"abcdefgh\n".to_vec()]
        );
        fs::remove_dir_all(&directory).expect("cleanup");
    }

    static FAIL_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    fn append_unless_failing(path: &Path) -> io::Result<File> {
        if FAIL_OPEN.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(io::Error::other("injected open failure"));
        }
        append(path)
    }

    #[test]
    fn a_failed_open_after_the_rename_keeps_the_active_file_in_place() {
        let directory = scratch("open-failure");
        let active = directory.join("arcen-pier.log");
        let mut log = RotatingFile::open(active.clone(), 10, append_unless_failing).expect("open");
        log.write_all(b"12345678\n").expect("first");
        // No descriptors or space for the new file: the rotation fails, and
        // the file it renamed is moved back.
        FAIL_OPEN.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(log.rotate().is_err());
        log.write_all(b"abcdefgh\n")
            .expect("second, into the same file");
        log.flush().expect("flush");
        assert_eq!(
            fs::read(&active).expect("active path still there"),
            b"12345678\nabcdefgh\n"
        );
        let others: Vec<_> = fs::read_dir(&directory)
            .expect("list")
            .map(|entry| entry.expect("entry").path())
            .filter(|path| path != &active)
            .collect();
        assert!(
            others.is_empty(),
            "nothing left under an archive name: {others:?}"
        );
        // Once the new file can be opened, rotation works again.
        FAIL_OPEN.store(false, std::sync::atomic::Ordering::SeqCst);
        log.write_all(b"ABCDEFGH\n").expect("third");
        log.flush().expect("flush");
        assert_eq!(fs::read(&active).expect("active"), b"ABCDEFGH\n");
        fs::remove_dir_all(&directory).expect("cleanup");
    }

    #[test]
    fn a_logrotate_rename_then_reopen_starts_a_new_file() {
        // logrotate renames the active file and sends HUP; until the Pier
        // reopens, records go to the renamed file, then to a new one whose
        // size the next rotation counts from zero.
        let directory = scratch("logrotate");
        let active = directory.join("arcen-pier.log");
        let mut log = RotatingFile::open(active.clone(), 20, append).expect("open");
        log.write_all(b"before\n").expect("before");
        let renamed = directory.join("arcen-pier.log-20261202-1796169600");
        fs::rename(&active, &renamed).expect("logrotate rename");
        log.write_all(b"between\n").expect("between");
        log.reopen().expect("HUP reopen");
        log.write_all(b"after-0123456\n").expect("after");
        log.flush().expect("flush");
        assert_eq!(fs::read(&renamed).expect("renamed"), b"before\nbetween\n");
        assert_eq!(fs::read(&active).expect("new"), b"after-0123456\n");
        // 14 bytes in the new file: the next 7 would pass 20 and rotate.
        log.write_all(b"rotate\n").expect("rotating write");
        log.flush().expect("flush");
        assert_eq!(fs::read(&active).expect("active"), b"rotate\n");
        fs::remove_dir_all(&directory).expect("cleanup");
    }

    #[test]
    fn a_failed_rename_keeps_logging_and_leaves_no_archive() {
        // The active file was deleted under the Pier: the rename fails, the
        // write still succeeds, and nothing appears under an archive name;
        // the next reopen starts the file again.
        let directory = scratch("rename-failure");
        let active = directory.join("arcen-pier.log");
        let mut log = RotatingFile::open(active.clone(), 10, append).expect("open");
        log.write_all(b"12345678\n").expect("first");
        fs::remove_file(&active).expect("deleted under the Pier");
        log.write_all(b"abcdefgh\n")
            .expect("a failed rotation never fails the write");
        assert!(log.rotate().is_err());
        assert_eq!(
            fs::read_dir(&directory).expect("list").count(),
            0,
            "no archive and no active file"
        );
        log.reopen().expect("reopen");
        log.write_all(b"ABC\n").expect("after reopen");
        log.flush().expect("flush");
        assert_eq!(fs::read(&active).expect("active"), b"ABC\n");
        fs::remove_dir_all(&directory).expect("cleanup");
    }

    #[test]
    fn a_reopened_file_continues_from_its_size() {
        let directory = scratch("reopen");
        let active = directory.join("arcen-pier.log");
        fs::write(&active, b"0123456789").expect("existing");
        let mut log = RotatingFile::open(active.clone(), 12, append).expect("open");
        log.write_all(b"xyz\n").expect("write");
        assert_eq!(fs::read(&active).expect("active"), b"xyz\n");
        fs::remove_dir_all(&directory).expect("cleanup");
    }

    #[test]
    fn pruning_keeps_the_active_file_and_recent_archives() {
        let directory = scratch("prune");
        let active = directory.join("arcen-pier.log");
        fs::write(&active, b"active").expect("active");
        fs::write(
            directory.join("arcen-pier.log-20260101-1767225600.gz"),
            b"old",
        )
        .expect("old");
        fs::write(directory.join("other.log-20260101-1"), b"foreign").expect("foreign");
        let policy = RetentionPolicy::new(1024, 7).expect("policy");
        // Nothing is older than seven days yet.
        assert_eq!(
            prune_archives(&active, &policy, SystemTime::now()).expect("prune"),
            0
        );
        let later = SystemTime::now() + Duration::from_secs(8 * 86_400);
        assert_eq!(prune_archives(&active, &policy, later).expect("prune"), 1);
        assert!(active.exists());
        assert!(directory.join("other.log-20260101-1").exists());
        fs::remove_dir_all(&directory).expect("cleanup");
    }
}
