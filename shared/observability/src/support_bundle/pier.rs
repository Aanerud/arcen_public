// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The support-bundle recipe every Pier shares (#633 D): its archive name,
//! limits and pseudonymization, the TLS material it never carries, its
//! managed logs and its redacted `config/pier.json`.
//!
//! What stays with each Pier: entropy for the key (drawn from its own
//! source, [`write_pier_bundle`] only stamps it), the output directory and
//! its permissions, the component, which logs exist (the listing), and every
//! other source and notice of its own.

use std::fs::File;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use arcen_telemetry::{
    BundleComponent, BundlePath, BundlePseudonymKey, BundlePseudonymizer, BundleSource, NoticeCode,
    NoticeKind,
};

use super::{
    BundleLimits, Collector, LogCandidate, SupportBundleError, collect_canonical_logs,
    command_error, read_json_document, redact_pier_config, write_archive,
};

/// The managed logs a Pier offers a bundle, newest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PierLogListing {
    /// The log files to export.
    pub logs: Vec<LogCandidate>,
    /// More logs existed than a listing names.
    pub truncated: bool,
    /// The Pier still writes its legacy plain-text log.
    pub legacy: bool,
}

/// Why a Pier could not list its logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogListingError {
    /// The log folder may not be read by this account.
    PermissionDenied,
    /// The log folder is missing or unreadable.
    Unavailable,
}

/// Where a Pier keeps the configuration a bundle carries, redacted.
pub const PIER_CONFIG_ARCHIVE_PATH: &str = "config/pier.json";

/// The archive name of a Pier's bundle:
/// `arcen-support-{generated_at}-{process_id}{suffix}.zip`.
#[must_use]
pub fn pier_archive_name(generated_at: u64, process_id: u32, suffix: &str) -> String {
    format!("arcen-support-{generated_at}-{process_id}{suffix}.zip")
}

/// Writes a Pier's bundle into `directory` under [`pier_archive_name`]
/// ([`write_archive`]: private, collision-safe, published only when
/// complete).
///
/// # Errors
///
/// As [`write_archive`].
pub fn write_pier_archive<T>(
    directory: &Path,
    generated_at: u64,
    process_id: u32,
    build: impl FnOnce(File) -> Result<(File, T), SupportBundleError>,
) -> Result<(PathBuf, T), SupportBundleError> {
    write_archive(
        directory,
        |suffix| pier_archive_name(generated_at, process_id, suffix),
        build,
    )
}

/// Writes a Pier's `support-bundle` into `directory`, stamped now: the
/// generation time (Unix seconds) and the process id name the archive
/// ([`write_pier_archive`]), and its pseudonymization key is filled by
/// `entropy`, the Pier's own approved source (false when it failed).
/// `build` writes the archive's entries into the file it is given, with
/// that time and key, and returns how many sources it omitted.
///
/// # Errors
///
/// The command's message: a clock before the Unix epoch, no entropy, or
/// what [`write_pier_archive`] or `build` reported ([`command_error`]).
pub fn write_pier_bundle(
    directory: &Path,
    entropy: impl FnOnce(&mut [u8; 32]) -> bool,
    build: impl FnOnce(File, u64, BundlePseudonymKey) -> Result<(File, usize), String>,
) -> Result<(PathBuf, usize), String> {
    let generated_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "system clock precedes the Unix epoch".to_string())?
        .as_secs();
    let mut key = BundlePseudonymKey::zeroed();
    if !entropy(key.entropy_buffer()) {
        return Err("generate support-bundle pseudonymization key".to_string());
    }
    write_pier_archive(directory, generated_at, std::process::id(), |file| {
        build(file, generated_at, key).map_err(SupportBundleError::Archive)
    })
    .map_err(command_error)
}

impl<W: Write + Seek> Collector<W> {
    /// A Pier's bundle in `writer`: [`BundleLimits::PIER`] and a
    /// pseudonymizer keyed by `key`, the entropy the Pier drew.
    pub fn new_pier(
        writer: W,
        component: BundleComponent,
        generated_at: u64,
        key: BundlePseudonymKey,
    ) -> Self {
        Self::new(
            writer,
            component,
            generated_at,
            BundlePseudonymizer::new(key),
            BundleLimits::PIER,
        )
    }

    /// Records that the Pier's TLS private key and certificate are never in
    /// the bundle.
    ///
    /// # Errors
    ///
    /// A schema bound was exceeded.
    pub fn note_pier_tls_exclusions(&mut self) -> Result<(), SupportBundleError> {
        self.notice(
            "config/tls/key",
            NoticeKind::Omitted,
            NoticeCode::PrivateKeyExcluded,
        )?;
        self.notice(
            "config/tls/cert",
            NoticeKind::Omitted,
            NoticeCode::CertificateExcluded,
        )
    }

    /// Exports the Pier's managed logs within the log budget, or records
    /// why there are none; a legacy log mode and a cut listing are noted.
    ///
    /// # Errors
    ///
    /// Writing failed or a schema bound was exceeded.
    pub fn collect_pier_logs(
        &mut self,
        listing: Result<PierLogListing, LogListingError>,
    ) -> Result<(), SupportBundleError> {
        let listing = match listing {
            Ok(listing) => listing,
            Err(LogListingError::PermissionDenied) => {
                return self.notice(
                    "logs",
                    NoticeKind::PermissionDenied,
                    NoticeCode::SourcePermissionDenied,
                );
            }
            Err(LogListingError::Unavailable) => {
                return self.notice(
                    "logs",
                    NoticeKind::Unavailable,
                    NoticeCode::SourceUnavailable,
                );
            }
        };
        if listing.legacy {
            self.notice("logs", NoticeKind::Advisory, NoticeCode::LegacyLogMode)?;
        }
        if listing.truncated {
            self.notice("logs", NoticeKind::Truncated, NoticeCode::LogCandidateLimit)?;
        }
        collect_canonical_logs(self, &listing.logs)
    }

    /// Adds the Pier's configuration at `source`, redacted and
    /// pretty-printed, as `config/pier.json`, or records why not (missing,
    /// unsafe, too large, not JSON).
    ///
    /// # Errors
    ///
    /// Reading failed after opening, serializing failed, or a schema bound
    /// was exceeded.
    pub fn collect_pier_config(&mut self, source: &Path) -> Result<(), SupportBundleError> {
        let archive = BundlePath::new(PIER_CONFIG_ARCHIVE_PATH)?;
        let Some(mut document) = read_json_document(self, source, PIER_CONFIG_ARCHIVE_PATH)? else {
            return Ok(());
        };
        let redactions = redact_pier_config(&archive, &mut document)?;
        let bytes = serde_json::to_vec_pretty(&document).map_err(|error| {
            SupportBundleError::Archive(format!("serialize redacted Pier config: {error}"))
        })?;
        self.add_document(
            PIER_CONFIG_ARCHIVE_PATH,
            BundleSource::Configuration,
            None,
            &bytes,
            redactions,
        )
        .map(|_| ())
    }
}
