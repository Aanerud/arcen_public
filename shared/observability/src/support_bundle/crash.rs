// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Opt-in crash evidence for a Pier's support bundle (GAP-040).
//!
//! A crash report can hold what the program was handling: a sign-in
//! password, clipboard text. So nothing here runs unless the operator asked
//! (`--include-crash-dumps`, [`Collector::crash_report_choice`]), and a
//! source is accepted only when its form is proved to carry no process
//! memory. Each Pier names its source ([`PierCrashSource`]); everything
//! after that is shared: which files are eligible, how many and how large,
//! and what survives of them.
//!
//! The one source proved today is an Apple diagnostic report (`.ips`): a
//! text report of stack frames. A file name is not evidence of what is in
//! it, and its text is never copied: the report must itself name the
//! executable it was matched to, and the document written is built from
//! fixed categories only ([`ips`]). Every report that is left out, cut or
//! refused, and every problem reading a folder, is a notice in the
//! manifest under `crash`. A Pier whose operating system keeps crash data
//! only as memory dumps (systemd-coredump cores, WER dumps this product does
//! not configure to stacks only) declares [`PierCrashSource::NotProven`] and
//! the manifest says that nothing was collected.

mod ips;

use std::fs::DirEntry;
use std::io::{Read, Seek, Write};
use std::path::PathBuf;
use std::time::SystemTime;

use arcen_telemetry::{BundleSource, NoticeCode, NoticeKind};

pub use ips::{CrashReportRefusal, PIER_CRASH_REPORT_SCHEMA, sanitize_diagnostic_report};

use super::{Collector, SupportBundleError};

/// How many of the newest eligible reports a bundle keeps.
pub const PIER_CRASH_REPORTS_KEPT: usize = 3;
/// The largest report that is read at all; a larger one, or one that grows
/// past it while read, is left out.
pub const PIER_CRASH_REPORT_MAX_INPUT_BYTES: u64 = 4 * 1024 * 1024;
/// The most directory entries examined in one folder; more is noted.
pub const PIER_CRASH_FOLDER_SCAN_LIMIT: usize = 4096;

/// Where a Pier's own crash reports are, or that no safe source is proved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PierCrashSource {
    /// No source whose form is proved free of process memory: the bundle
    /// records that the request was not collected.
    NotProven,
    /// Apple diagnostic reports (`.ips`) of this product's executables.
    DiagnosticReports(DiagnosticReportSource),
}

/// A folder set and the executables whose reports are the product's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticReportSource {
    /// Folders read directly, never recursively; a folder that is a link
    /// is refused.
    pub folders: Vec<PathBuf>,
    /// The product's executable names; a report is `<name>-<date…>.ips`
    /// and must name the same executable inside.
    pub executables: Vec<String>,
}

/// The executable of `executables` that `name` is a diagnostic report of:
/// `<executable>-<date…>.ips`, the date starting with a digit so that
/// another executable that merely begins with the product's name is not
/// taken for it, and only name characters Apple writes. The file name only
/// proposes; the report must confirm it ([`sanitize_diagnostic_report`]).
#[must_use]
pub fn matched_executable<'a>(name: &str, executables: &'a [String]) -> Option<&'a str> {
    let stem = name.strip_suffix(".ips")?;
    executables.iter().map(String::as_str).find(|executable| {
        stem.strip_prefix(executable)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|rest| {
                rest.bytes()
                    .next()
                    .is_some_and(|byte| byte.is_ascii_digit())
                    && rest.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                    })
            })
    })
}

/// Whether `name` is one of the product's diagnostic report names.
#[must_use]
pub fn is_product_diagnostic_report(name: &str, executables: &[String]) -> bool {
    matched_executable(name, executables).is_some()
}

struct Candidate {
    path: PathBuf,
    modified: SystemTime,
    name: String,
    executable: String,
}

impl<W: Write + Seek> Collector<W> {
    /// Records the crash-report choice and, only when it was asked for and
    /// `source` is proved, adds the newest [`PIER_CRASH_REPORTS_KEPT`]
    /// reports as `crash/report-N.json`, projected
    /// ([`sanitize_diagnostic_report`]). Not asked for, or no proved source:
    /// the manifest says so and nothing is read.
    ///
    /// # Errors
    ///
    /// Writing failed or a schema bound was exceeded.
    pub fn collect_pier_crash_reports(
        &mut self,
        requested: bool,
        source: &PierCrashSource,
    ) -> Result<(), SupportBundleError> {
        let PierCrashSource::DiagnosticReports(reports) = source else {
            return self.crash_report_choice(requested, false);
        };
        self.crash_report_choice(requested, true)?;
        if !requested {
            return Ok(());
        }
        let mut found = Vec::new();
        for folder in &reports.folders {
            self.scan_crash_folder(folder, &reports.executables, &mut found)?;
        }
        if found.is_empty() {
            return self.notice("crash", NoticeKind::Advisory, NoticeCode::SourceNotFound);
        }
        found.sort_by(|left, right| {
            right
                .modified
                .cmp(&left.modified)
                .then_with(|| left.name.cmp(&right.name))
        });
        if found.len() > PIER_CRASH_REPORTS_KEPT {
            self.notice("crash", NoticeKind::Advisory, NoticeCode::SourceTooLarge)?;
            found.truncate(PIER_CRASH_REPORTS_KEPT);
        }
        for (index, candidate) in found.iter().enumerate() {
            self.add_crash_report(&format!("crash/report-{}.json", index + 1), candidate)?;
        }
        Ok(())
    }

    /// Lists one folder. Each kind of problem is a notice, once per folder:
    /// a folder that is a link, an entry that could not be read, an
    /// eligible name that is not a regular file, and a listing cut at
    /// [`PIER_CRASH_FOLDER_SCAN_LIMIT`].
    fn scan_crash_folder(
        &mut self,
        folder: &std::path::Path,
        executables: &[String],
        found: &mut Vec<Candidate>,
    ) -> Result<(), SupportBundleError> {
        match std::fs::symlink_metadata(folder) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return self.notice("crash", NoticeKind::Invalid, NoticeCode::UnsafeFileType);
            }
            // A folder this macOS keeps only once something is retired.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return self.file_notice("crash", &error),
        }
        let entries = match std::fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(error) => return self.file_notice("crash", &error),
        };
        let (mut unreadable, mut unsafe_entry) = (false, false);
        for (scanned, entry) in entries.enumerate() {
            if scanned >= PIER_CRASH_FOLDER_SCAN_LIMIT {
                self.notice("crash", NoticeKind::Truncated, NoticeCode::SourceTooLarge)?;
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    if !std::mem::replace(&mut unreadable, true) {
                        self.file_notice("crash", &error)?;
                    }
                    continue;
                }
            };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Some(executable) = matched_executable(&name, executables) else {
                continue;
            };
            match regular_file_modified(&entry) {
                Ok(Some(modified)) => found.push(Candidate {
                    path: entry.path(),
                    modified,
                    name,
                    executable: executable.to_owned(),
                }),
                // `DirEntry::file_type` does not follow a link: this name
                // is a link, a folder or a device, and is not read.
                Ok(None) => {
                    if !std::mem::replace(&mut unsafe_entry, true) {
                        self.notice("crash", NoticeKind::Invalid, NoticeCode::UnsafeFileType)?;
                    }
                }
                Err(error) => {
                    if !std::mem::replace(&mut unreadable, true) {
                        self.file_notice("crash", &error)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn add_crash_report(
        &mut self,
        entry: &str,
        candidate: &Candidate,
    ) -> Result<(), SupportBundleError> {
        let Some((file, opened)) = self.open_source(&candidate.path, entry)? else {
            return Ok(());
        };
        let size = opened.len();
        if size > PIER_CRASH_REPORT_MAX_INPUT_BYTES {
            return self.notice(entry, NoticeKind::Omitted, NoticeCode::SourceTooLarge);
        }
        let mut bytes = Vec::new();
        // One byte past the cap: a file that grew since it was opened is
        // seen as too large, not read as if it were whole.
        if let Err(error) = (&file)
            .take(PIER_CRASH_REPORT_MAX_INPUT_BYTES + 1)
            .read_to_end(&mut bytes)
        {
            return self.file_notice(entry, &error);
        }
        if bytes.len() as u64 > PIER_CRASH_REPORT_MAX_INPUT_BYTES {
            return self.notice(entry, NoticeKind::Omitted, NoticeCode::SourceTooLarge);
        }
        let unchanged = file.metadata().is_ok_and(|after| {
            after.len() == size && after.modified().ok() == opened.modified().ok()
        });
        if bytes.len() as u64 != size || !unchanged {
            return self.notice(
                entry,
                NoticeKind::Omitted,
                NoticeCode::SourceChangedDuringRead,
            );
        }
        let document = match sanitize_diagnostic_report(&bytes, &candidate.executable) {
            Ok(document) => document,
            Err(refusal) => {
                let (kind, code) = refusal_notice(refusal);
                return self.notice(entry, kind, code);
            }
        };
        let rendered = serde_json::to_vec_pretty(&document).map_err(|error| {
            SupportBundleError::Archive(format!("serialize projected crash report: {error}"))
        })?;
        if rendered.len() as u64 > self.limits().max_document_bytes {
            return self.notice(entry, NoticeKind::Omitted, NoticeCode::SourceTooLarge);
        }
        self.add_document(
            entry,
            BundleSource::Diagnostics,
            Some(size),
            &rendered,
            Vec::new(),
        )
        .map(|_| ())
    }
}

/// What a refused report is called in the manifest.
const fn refusal_notice(refusal: CrashReportRefusal) -> (NoticeKind, NoticeCode) {
    match refusal {
        CrashReportRefusal::ProductMismatch => {
            (NoticeKind::Omitted, NoticeCode::SensitiveRuntimeExcluded)
        }
        CrashReportRefusal::TooManyImages => (NoticeKind::Omitted, NoticeCode::SourceTooLarge),
        CrashReportRefusal::NotText
        | CrashReportRefusal::NotAnIpsReport
        | CrashReportRefusal::Malformed
        | CrashReportRefusal::NoUsefulData => (NoticeKind::Invalid, NoticeCode::SourceInvalid),
    }
}

/// The entry's modification time when it is a regular file, not a link
/// (`DirEntry::file_type` does not follow one); `None` for anything else.
fn regular_file_modified(entry: &DirEntry) -> std::io::Result<Option<SystemTime>> {
    if !entry.file_type()?.is_file() {
        return Ok(None);
    }
    entry.metadata()?.modified().map(Some)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use arcen_telemetry::{BundleComponent, BundlePseudonymKey, SupportBundleManifest};
    use serde_json::{Value, json};

    use super::super::tests::scratch;
    use super::*;

    const EXE: &str = "arcen-pier-macos";
    /// Stands in for everything that must never reach a bundle.
    const SECRET: &str = "hunter2";

    fn executables() -> Vec<String> {
        vec![EXE.to_owned()]
    }

    fn frame(image: usize, offset: u64) -> Value {
        json!({
            "imageIndex": image,
            "imageOffset": offset,
            "symbol": SECRET,
            "symbolLocation": 12,
            "sourceFile": "/Users/ARTIST/src/lib.rs",
        })
    }

    fn image(name: &str) -> Value {
        json!({
            "name": name,
            "path": format!("/Users/ARTIST/{name}"),
            "uuid": "22222222-2222-4222-8222-222222222222",
            "arch": "arm64",
            "base": 4_294_967_296_u64,
            "size": 65_536,
            "source": "P",
        })
    }

    /// A synthetic report in Apple's shape. Every free-form field carries
    /// `SECRET`, so a copied one is found; every invented identity is a
    /// placeholder.
    fn report() -> (Value, Value) {
        let header = json!({
            "app_name": EXE,
            "app_version": "0.24.1",
            "build_version": "7",
            "bug_type": "309",
            "os_version": "macOS 26.0 (25A000)",
            "timestamp": "2026-01-02 03:04:05.00 +0100",
            "incident_id": "00000000-0000-4000-8000-000000000000",
            "name": format!("ARTIST-{SECRET}"),
        });
        let body = json!({
            "captureTime": "2026-01-02 03:04:05.0000 +0100",
            "procLaunch": "2026-01-02 03:00:00.0000 +0100",
            "procName": EXE,
            "procPath": format!("/Users/ARTIST/Applications/Arcen Pier.app/Contents/MacOS/{EXE}"),
            "parentProc": "launchd",
            "userID": 501,
            "pid": 4242,
            "cpuType": "ARM-64",
            "osVersion": {"train": "macOS 26.0", "build": "25A000", "releaseType": "User"},
            "exception": {
                "type": "EXC_BAD_ACCESS",
                "signal": "SIGSEGV",
                "subtype": format!("KERN_INVALID_ADDRESS at 0x0000000000000010 {SECRET}"),
                "codes": "0x0000000000000001, 0x0000000000000010",
                "rawCodes": [1, 16],
            },
            "termination": {
                "namespace": "SIGNAL",
                "code": 11,
                "indicator": format!("Segmentation fault: 11 {SECRET}"),
                "reasons": [SECRET],
                "byProc": "ARTIST-process",
            },
            "asi": {"libsystem_c.dylib": [SECRET]},
            "faultingThread": 0,
            "threads": [{
                "triggered": true,
                "id": 99,
                "queue": "com.apple.main-thread",
                "threadState": {"x": [{"value": 123_456}], "pc": {"value": 1}},
                "frames": [frame(0, 4096), frame(1, 8)],
            }],
            "usedImages": [image(EXE), image("libsystem_c.dylib")],
            "vmSummary": SECRET,
        });
        (header, body)
    }

    fn render((header, body): &(Value, Value)) -> String {
        format!("{header}\n{body}\n")
    }

    fn project(report: &(Value, Value)) -> Result<Value, CrashReportRefusal> {
        sanitize_diagnostic_report(render(report).as_bytes(), EXE)
    }

    /// Every string in `value`, with its key.
    fn strings(value: &Value, found: &mut Vec<(String, String)>) {
        match value {
            Value::Object(map) => {
                for (key, inner) in map {
                    if let Value::String(text) = inner {
                        found.push((key.clone(), text.clone()));
                    }
                    strings(inner, found);
                }
            }
            Value::Array(items) => items.iter().for_each(|inner| strings(inner, found)),
            _ => {}
        }
    }

    #[test]
    fn only_a_product_report_name_proposes_an_executable() {
        let names = executables();
        assert_eq!(
            matched_executable("arcen-pier-macos-2026-01-02-030405.ips", &names),
            Some(EXE)
        );
        for refused in [
            "arcen-pier-macos-2026-01-02-030405.crash",
            "arcen-pier-macos.ips",
            "arcen-pier-macos-helper-2026-01-02.ips",
            "other-2026-01-02-030405.ips",
            "arcen-pier-macos-2026 01.ips",
            "arcen-pier-macos-2026/../x.ips",
        ] {
            assert!(!is_product_diagnostic_report(refused, &names), "{refused}");
        }
    }

    #[test]
    fn a_projection_is_built_from_fixed_categories_and_copies_no_text() {
        let document = project(&report()).expect("projected");
        let text = serde_json::to_string(&document).expect("render");
        for leaked in [
            SECRET,
            "ARTIST",
            "launchd",
            "Contents/MacOS",
            "symbol",
            "procPath",
            "123456",
            "4242",
            "501",
            "0x0000",
            "4294967296",
            "queue",
        ] {
            assert!(!text.contains(leaked), "{leaked} survived in {text}");
        }
        assert_eq!(document["schema"], PIER_CRASH_REPORT_SCHEMA);
        assert_eq!(document["product"], EXE);
        assert_eq!(document["header"]["app_version"], "0.24.1");
        assert_eq!(document["header"]["os_version"], "macOS 26.0 (25A000)");
        let body = &document["body"];
        assert_eq!(body["exception"]["type"], "EXC_BAD_ACCESS");
        assert_eq!(body["exception"]["subtype"], "KERN_INVALID_ADDRESS");
        assert_eq!(body["termination"]["namespace"], "SIGNAL");
        assert_eq!(body["termination"]["code"], 11);
        // A frame is a position and nothing else.
        assert_eq!(
            body["threads"][0]["frames"][0],
            json!({"imageIndex": 0, "imageOffset": 4096})
        );
        assert_eq!(
            body["usedImages"][1],
            json!({
                "index": 1,
                "uuid": "22222222-2222-4222-8222-222222222222",
                "arch": "arm64",
                "name": "libsystem_c.dylib",
            })
        );
    }

    #[test]
    fn free_form_text_in_an_allowed_key_is_dropped_not_copied() {
        let (mut header, mut body) = report();
        header["app_version"] = json!(format!("1.0 {SECRET}"));
        header["build_version"] = json!(format!("{SECRET}"));
        header["bug_type"] = json!(format!("309 {SECRET}"));
        header["os_version"] = json!(format!("macOS 26.0 {SECRET}"));
        header["timestamp"] = json!(format!("2026-01-02 03:04:05 +0100 {SECRET}"));
        body["captureTime"] = json!(SECRET);
        body["cpuType"] = json!(SECRET);
        body["osVersion"] = json!({"train": SECRET, "build": SECRET, "releaseType": SECRET});
        body["exception"] = json!({"type": SECRET, "signal": SECRET, "subtype": SECRET});
        body["termination"] = json!({"namespace": SECRET, "code": SECRET});
        body["usedImages"][0] = json!({
            "name": format!("{SECRET}.dylib/{SECRET} secret"),
            "uuid": SECRET,
            "arch": SECRET,
        });
        body["usedImages"][1]["name"] = json!(format!("{SECRET} name.dylib"));
        let document = project(&(header, body)).expect("projected");
        let mut found = Vec::new();
        strings(&document, &mut found);
        // What is left are the schema words, the product and the one image's
        // valid fixed-shape facts: nothing free-form the report said.
        let allowed = [
            ("schema", PIER_CRASH_REPORT_SCHEMA),
            ("source_format", "apple-ips"),
            ("product", EXE),
            // Image 1 keeps its own, valid, uuid and architecture.
            ("arch", "arm64"),
            ("uuid", "22222222-2222-4222-8222-222222222222"),
        ];
        for (key, text) in &found {
            assert!(
                allowed.contains(&(key.as_str(), text.as_str())),
                "{key} = {text}"
            );
        }
        assert_eq!(
            document["body"]["threads"][0]["frames"][1]["imageOffset"],
            8
        );
    }

    /// The shapes Apple writes pass; a word that merely fits a character
    /// class does not.
    #[test]
    fn version_build_and_time_fields_take_only_their_own_shape() {
        let (mut header, mut body) = report();
        header["os_version"] = json!("macOS 26.1 (25B78)");
        header["timestamp"] = json!("2026-01-02 03:04:05.0000 -0800");
        body["osVersion"]["build"] = json!("25A5349a");
        let document = project(&(header, body)).expect("projected");
        assert_eq!(document["header"]["os_version"], "macOS 26.1 (25B78)");
        assert_eq!(
            document["header"]["timestamp"],
            "2026-01-02 03:04:05.0000 -0800"
        );
        assert_eq!(document["body"]["osVersion"]["build"], "25A5349a");
        for word in ["hunter2", "25B78hunter2", "B78", "2525B78", "25b78"] {
            let (mut header, mut body) = report();
            header["os_version"] = json!(format!("macOS 26.1 ({word})"));
            body["osVersion"]["build"] = json!(word);
            header["app_version"] = json!(word);
            let document = project(&(header, body)).expect("projected");
            assert!(document["header"].get("os_version").is_none(), "{word}");
            assert!(document["header"].get("app_version").is_none(), "{word}");
            assert!(
                document["body"]["osVersion"].get("build").is_none(),
                "{word}"
            );
        }
    }

    #[test]
    fn a_report_of_another_program_is_refused_whatever_its_file_name() {
        for (field, value) in [
            ("app_name", json!("someone-else")),
            ("procName", json!("someone-else")),
            (
                "procPath",
                json!("/Applications/Other.app/Contents/MacOS/other"),
            ),
            ("procName", json!(format!("{EXE}-helper"))),
            ("procName", Value::Null),
        ] {
            let (mut header, mut body) = report();
            if field == "app_name" {
                header[field] = value;
            } else {
                body[field] = value;
            }
            assert_eq!(
                project(&(header, body)),
                Err(CrashReportRefusal::ProductMismatch),
                "{field}"
            );
        }
        let (header, mut body) = report();
        body.as_object_mut().expect("object").remove("procName");
        assert_eq!(
            project(&(header, body)),
            Err(CrashReportRefusal::ProductMismatch)
        );
        // The same report is fine for the executable it names.
        assert!(sanitize_diagnostic_report(render(&report()).as_bytes(), "other").is_err());
    }

    #[test]
    fn a_malformed_report_is_refused_not_trimmed() {
        let broken: [fn(&mut Value); 7] = [
            |body| body["threads"] = json!("none"),
            |body| body["usedImages"] = json!({}),
            |body| body["threads"][0]["frames"][0]["imageIndex"] = json!(9),
            |body| body["threads"][0]["frames"][0]["imageOffset"] = json!(u64::MAX),
            |body| body["threads"][0]["frames"][0] = json!("frame"),
            |body| body["faultingThread"] = json!(3),
            |body| body["threads"][0]["triggered"] = json!("yes"),
        ];
        for (index, breakage) in broken.iter().enumerate() {
            let (header, mut body) = report();
            breakage(&mut body);
            assert_eq!(
                project(&(header, body)),
                Err(CrashReportRefusal::Malformed),
                "case {index}"
            );
        }
        assert_eq!(
            sanitize_diagnostic_report(&[0xff, 0xfe], EXE),
            Err(CrashReportRefusal::NotText)
        );
        for bytes in [&b""[..], b"{}", b"{}\n[]", b"not json\n{}", b"MDMP"] {
            assert_eq!(
                sanitize_diagnostic_report(bytes, EXE),
                Err(CrashReportRefusal::NotAnIpsReport)
            );
        }
    }

    #[test]
    fn a_report_with_no_stack_has_nothing_to_attribute() {
        let (header, mut body) = report();
        body["threads"][0]["frames"] = json!([]);
        assert_eq!(
            project(&(header, body)),
            Err(CrashReportRefusal::NoUsefulData)
        );
    }

    #[test]
    fn a_cut_stack_still_names_the_faulting_thread_and_its_totals() {
        let (header, mut body) = report();
        let threads: Vec<Value> = (0..40)
            .map(|index| {
                json!({
                    "triggered": index == 37,
                    "frames": (0..200).map(|offset| frame(0, offset)).collect::<Vec<_>>(),
                })
            })
            .collect();
        body["threads"] = json!(threads);
        body["faultingThread"] = json!(35);
        let document = project(&(header, body)).expect("projected");
        let body = &document["body"];
        assert_eq!(body["faultingThread"], 35);
        assert_eq!(body["threads_total"], 40);
        assert_eq!(body["threads_included"], 32);
        let kept: Vec<u64> = body["threads"]
            .as_array()
            .expect("threads")
            .iter()
            .map(|thread| thread["index"].as_u64().expect("index"))
            .collect();
        assert!(kept.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(kept.contains(&35) && kept.contains(&37));
        let faulting = &body["threads"][kept.iter().position(|i| *i == 35).expect("kept")];
        assert_eq!(faulting["frames_total"], 200);
        assert_eq!(faulting["frames"].as_array().expect("frames").len(), 128);
        // The innermost frames stay, in order.
        assert_eq!(faulting["frames"][127]["imageOffset"], 127);
    }

    #[test]
    fn more_images_than_a_document_names_is_refused_not_misattributed() {
        let (header, mut body) = report();
        body["usedImages"] = json!((0..400).map(|_| image("lib.dylib")).collect::<Vec<_>>());
        body["threads"] = json!(
            (0..4)
                .map(|thread| json!({
                    "frames": (0..100).map(|n| frame(thread * 100 + n, 1)).collect::<Vec<_>>(),
                }))
                .collect::<Vec<_>>()
        );
        body["faultingThread"] = json!(0);
        assert_eq!(
            project(&(header, body)),
            Err(CrashReportRefusal::TooManyImages)
        );
    }

    fn new_bundle() -> Collector<Cursor<Vec<u8>>> {
        Collector::new_pier(
            Cursor::new(Vec::new()),
            BundleComponent {
                name: "arcen-test".to_owned(),
                version: "test".to_owned(),
                os: "test".to_owned(),
                arch: "test".to_owned(),
            },
            1_794_726_245,
            BundlePseudonymKey::from_bytes([0x11; 32]),
        )
    }

    fn finish(bundle: Collector<Cursor<Vec<u8>>>) -> (Vec<u8>, SupportBundleManifest) {
        let (writer, manifest, _) = bundle.finish().expect("archive");
        (writer.into_inner(), manifest)
    }

    fn noted(manifest: &SupportBundleManifest) -> Vec<(String, NoticeKind, NoticeCode)> {
        manifest
            .notices
            .iter()
            .map(|notice| (notice.source.as_str().to_owned(), notice.kind, notice.code))
            .collect()
    }

    fn source_for(folder: &std::path::Path) -> PierCrashSource {
        PierCrashSource::DiagnosticReports(DiagnosticReportSource {
            folders: vec![folder.to_path_buf(), folder.join("Retired")],
            executables: executables(),
        })
    }

    fn collect(root: &std::path::Path, requested: bool) -> (Vec<u8>, SupportBundleManifest) {
        let mut bundle = new_bundle();
        bundle
            .collect_pier_crash_reports(requested, &source_for(root))
            .expect("collected");
        finish(bundle)
    }

    #[test]
    fn nothing_is_read_unless_it_was_asked_for() {
        let root = scratch("crash-not-asked");
        std::fs::write(
            root.join("arcen-pier-macos-2026-01-02-030405.ips"),
            render(&report()),
        )
        .expect("report");
        let (_, manifest) = collect(&root, false);
        assert!(manifest.entries.is_empty());
        assert_eq!(
            noted(&manifest),
            [(
                "crash".to_owned(),
                NoticeKind::Omitted,
                NoticeCode::CrashReportsNotRequested
            )]
        );
    }

    #[test]
    fn an_unproved_source_records_that_it_collected_nothing() {
        let mut bundle = new_bundle();
        bundle
            .collect_pier_crash_reports(true, &PierCrashSource::NotProven)
            .expect("choice");
        let (_, manifest) = finish(bundle);
        assert!(manifest.entries.is_empty());
        assert_eq!(
            noted(&manifest),
            [(
                "crash".to_owned(),
                NoticeKind::Unavailable,
                NoticeCode::CrashReportsNotCollected
            )]
        );
    }

    #[test]
    fn a_request_keeps_the_newest_few_projected_and_says_what_it_left_out() {
        let root = scratch("crash-asked");
        std::fs::create_dir_all(root.join("Retired")).expect("retired");
        for (index, folder) in [".", ".", ".", "Retired", "Retired"].iter().enumerate() {
            std::fs::write(
                root.join(folder)
                    .join(format!("arcen-pier-macos-2026-01-0{index}-000000.ips")),
                render(&report()),
            )
            .expect("report");
        }
        std::fs::write(root.join("unrelated-2026-01-02.ips"), SECRET).expect("unrelated");
        let (archive, manifest) = collect(&root, true);
        let notes = noted(&manifest);
        for expected in [
            (NoticeKind::Advisory, NoticeCode::CrashReportsRequested),
            (NoticeKind::Advisory, NoticeCode::SourceTooLarge),
        ] {
            assert!(
                notes.contains(&("crash".to_owned(), expected.0, expected.1)),
                "{expected:?} in {notes:?}"
            );
        }
        let kept: Vec<&str> = manifest
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(kept.len(), PIER_CRASH_REPORTS_KEPT, "{kept:?}");
        let mut archive = zip::ZipArchive::new(Cursor::new(archive)).expect("ZIP");
        for path in kept {
            assert!(path.starts_with("crash/report-"));
            let mut text = String::new();
            archive
                .by_name(path)
                .expect("entry")
                .read_to_string(&mut text)
                .expect("text");
            assert!(!text.contains(SECRET) && !text.contains("ARTIST"));
        }
    }

    #[test]
    fn a_file_named_for_the_product_is_judged_by_what_it_says() {
        let root = scratch("crash-judged");
        let name = |tag: &str| root.join(format!("arcen-pier-macos-2026-01-0{tag}-000000.ips"));
        let (mut other, other_body) = report();
        other["app_name"] = json!("someone-else");
        std::fs::write(name("1"), render(&(other, other_body))).expect("mismatch");
        let (header, mut no_stack) = report();
        no_stack["threads"][0]["frames"] = json!([]);
        std::fs::write(name("2"), render(&(header, no_stack))).expect("no stack");
        std::fs::write(name("3"), format!("{SECRET}\n{SECRET}\n")).expect("not a report");
        let (_, manifest) = collect(&root, true);
        assert!(manifest.entries.is_empty(), "{:?}", manifest.entries);
        let notes = noted(&manifest);
        for kind in [
            (NoticeKind::Omitted, NoticeCode::SensitiveRuntimeExcluded),
            (NoticeKind::Invalid, NoticeCode::SourceInvalid),
        ] {
            assert!(
                notes.iter().any(|note| (note.1, note.2) == kind),
                "{kind:?} in {notes:?}"
            );
        }
    }

    #[test]
    fn an_oversized_report_and_a_missing_folder_are_reported() {
        let root = scratch("crash-sizes");
        let (_, manifest) = collect(&root.join("absent"), true);
        assert!(noted(&manifest).contains(&(
            "crash".to_owned(),
            NoticeKind::Advisory,
            NoticeCode::SourceNotFound
        )));
        std::fs::File::create(root.join("arcen-pier-macos-2026-01-02-000000.ips"))
            .and_then(|file| file.set_len(PIER_CRASH_REPORT_MAX_INPUT_BYTES + 1))
            .expect("sparse");
        let (_, manifest) = collect(&root, true);
        assert!(manifest.entries.is_empty());
        assert!(noted(&manifest).contains(&(
            "crash/report-1.json".to_owned(),
            NoticeKind::Omitted,
            NoticeCode::SourceTooLarge
        )));
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_report_or_folder_is_refused_and_said_so() {
        let root = scratch("crash-links");
        let real = root.join("real");
        std::fs::create_dir_all(&real).expect("real folder");
        std::fs::write(real.join("target.txt"), SECRET).expect("target");
        std::os::unix::fs::symlink(
            real.join("target.txt"),
            real.join("arcen-pier-macos-2026-01-02-000000.ips"),
        )
        .expect("link");
        let (_, manifest) = collect(&real, true);
        assert!(manifest.entries.is_empty());
        let unsafe_name = (
            "crash".to_owned(),
            NoticeKind::Invalid,
            NoticeCode::UnsafeFileType,
        );
        assert!(noted(&manifest).contains(&unsafe_name));
        let linked = root.join("linked");
        std::os::unix::fs::symlink(&real, &linked).expect("folder link");
        let (_, manifest) = collect(&linked, true);
        assert!(manifest.entries.is_empty());
        assert!(noted(&manifest).contains(&unsafe_name));
    }
}
