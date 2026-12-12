// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The X display numbers this host already uses by convention, and
//! `platform.session.login_display` (#581).
//!
//! Site scripts written for another remote-access product may pin
//! `DISPLAY` to the fixed number that product runs its sessions on
//! (`:100`); in an Arcen login session on `:1` their applications find no
//! X server. The installer reads, without executing or changing anything,
//! what this host shows of such a number: X server logs
//! (`/var/log/Xorg.N.log`, `~/.local/share/xorg/Xorg.N.log`), X sockets and
//! locks, display-manager settings, service units and running processes
//! that start an X server on a fixed `:N`, and environment files that pin
//! `DISPLAY` (`/etc/environment`, `/etc/profile.d`, `/etc/X11/xinit`, and
//! configuration directories under `/opt`). Every read is bounded (size,
//! depth, count and time), never follows a symbolic link, and names no
//! product. The decision is the shared `display_convention`'s.
//!
//! When the host shows exactly one convention, and neither
//! `platform.session.login_display` nor an earlier record names a choice,
//! the installer records that number in its own file ([`RECORD`]) and says
//! why in the install log. It never writes the value into `pier.json`: a
//! Pier before 0.23.1 refuses the key, so a rollback must find `pier.json`
//! as the administrator left it (#600). The Pier takes the administrator's
//! value first, then the record. An upgrade keeps the record;
//! `--no-login-display-convention` declines the convention and is kept by
//! upgrades and `--uninstall`; `--uninstall` removes a recorded display.
//! A value the 0.23.1 preview installer put into `pier.json` moves out
//! into the record ([`LEGACY_MARKER`]).

use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arcen_session::console_session::display_convention::{
    self as convention, ConfiguredLoginDisplay, ConventionChoice, ConventionSource, DisplayFinding,
    InstallerLoginDisplay, LoginDisplayPlan, PreviewMigration, RecordChange, SetGate,
};
use arcen_session::console_session::login_session::LoginDisplay;

use crate::desktop::InstallLog;
use crate::{Options, is_root_prefix, map_path, remove_file, write_atomic, write_site_config};

const CONFIG_PATH: &str = "/etc/arcen/pier.json";
/// The installer's record of the login display, which the Pier reads.
pub const RECORD: &str = convention::INSTALLER_RECORD_PATH;
/// The 0.23.1 preview installer's record of the value it wrote into
/// `pier.json` (`display=:N`, `prior=null|absent`); retired (#600).
pub const LEGACY_MARKER: &str = "/var/lib/arcen/installer-set-login-display";
const KEY: &str = "login_display";
/// The Pier's own desktop display when the configuration names none (the
/// Pier's built-in `platform.session.display`).
const DEFAULT_RESERVED: &str = ":10";

/// The whole probe stops after this long (a stale network home or `/opt`
/// mount must not hang an install); what it found by then is reported,
/// and nothing is set.
const PROBE_DEADLINE: Duration = Duration::from_secs(20);
const MAX_TEXT_BYTES: u64 = 256 * 1024;
const MAX_UNIT_BYTES: u64 = 64 * 1024;
const MAX_CMDLINE_BYTES: u64 = 4096;
const MAX_FILES_READ: usize = 2000;
const MAX_ENTRIES: usize = 50_000;
const MAX_HOMES: usize = 500;
const OPT_DEPTH: usize = 4;
/// Directories under `/opt` whose files are read for a pinned `DISPLAY`.
const CONFIG_DIR_NAMES: [&str; 6] = ["cfg", "conf", "config", "etc", "env", "profile.d"];
const CONFIG_EXTENSIONS: [&str; 8] = ["cfg", "conf", "env", "sh", "csh", "ini", "profile", "rc"];
const ENVIRONMENT_FILES: [&str; 8] = [
    "/etc/environment",
    "/etc/security/pam_env.conf",
    "/etc/profile",
    "/etc/bashrc",
    "/etc/bash.bashrc",
    "/etc/csh.cshrc",
    "/etc/csh.login",
    "/etc/X11/Xsession",
];
const ENVIRONMENT_DIRS: [&str; 4] = [
    "/etc/profile.d",
    "/etc/X11/xinit",
    "/etc/X11/Xsession.d",
    "/etc/X11/xinit/xinitrc.d",
];
const GDM_FILES: [&str; 3] = [
    "/etc/gdm/custom.conf",
    "/etc/gdm3/custom.conf",
    "/etc/gdm3/daemon.conf",
];
const UNIT_DIRS: [&str; 4] = [
    "/etc/systemd/system",
    "/run/systemd/system",
    "/usr/lib/systemd/system",
    "/lib/systemd/system",
];

/// What the probe found.
#[derive(Debug, Default, Clone)]
pub struct Probe {
    pub findings: Vec<DisplayFinding>,
    /// Things worth telling the administrator that name no number.
    pub notes: Vec<String>,
    /// Whether every read finished before [`PROBE_DEADLINE`] and within
    /// the budgets.
    pub complete: bool,
}

struct Walk {
    probe: Probe,
    files_read: usize,
    entries: usize,
    exhausted: bool,
}

impl Walk {
    fn found(&mut self, display: u32, source: ConventionSource, path: impl Into<String>) {
        self.probe.findings.push(DisplayFinding {
            display,
            source,
            path: path.into(),
        });
    }

    fn entry(&mut self) -> bool {
        self.entries += 1;
        if self.entries > MAX_ENTRIES {
            self.exhausted = true;
        }
        !self.exhausted
    }

    /// Reads a regular file, never through a link, up to `limit` bytes;
    /// `None` for anything else or a larger file.
    fn read(&mut self, path: &Path, limit: u64) -> Option<String> {
        if self.files_read >= MAX_FILES_READ {
            self.exhausted = true;
            return None;
        }
        self.files_read += 1;
        let before = fs::symlink_metadata(path).ok()?;
        if !before.is_file() || before.len() > limit {
            return None;
        }
        // Never through a link, and never waiting on a FIFO swapped in.
        let nonblock = i32::from_ne_bytes(rustix::fs::OFlags::NONBLOCK.bits().to_ne_bytes());
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(crate::no_follow_close_on_exec() | nonblock)
            .open(path)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > limit {
            return None;
        }
        let mut text = String::new();
        file.take(limit).read_to_string(&mut text).ok()?;
        Some(text)
    }
}

/// Runs the probe under `root` (`/` on a real host) within
/// [`PROBE_DEADLINE`].
#[must_use]
pub fn probe(root: &Path) -> Probe {
    // The worker publishes what it found after each step, so a read that
    // stalls past the deadline leaves the earlier steps' findings.
    let published: Arc<Mutex<(Probe, bool)>> = Arc::new(Mutex::new((Probe::default(), false)));
    let worker = Arc::clone(&published);
    let root = root.to_path_buf();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("display-probe".to_owned())
        .spawn(move || {
            gather(&root, &worker);
            let _ = done_tx.send(());
        });
    let finished = spawned.is_ok() && done_rx.recv_timeout(PROBE_DEADLINE).is_ok();
    let (mut probe, exhausted) = published.lock().map_or_else(
        |poisoned| poisoned.into_inner().clone(),
        |state| state.clone(),
    );
    probe.complete = finished && !exhausted;
    if !finished {
        probe.notes.push(format!(
            "the display-number probe did not finish within {} s (a slow mount?); its findings \
             may be incomplete",
            PROBE_DEADLINE.as_secs()
        ));
    } else if exhausted {
        probe.notes.push(
            "the display-number probe reached its file budget; its findings may be incomplete"
                .to_owned(),
        );
    }
    probe
}

fn gather(root: &Path, published: &Mutex<(Probe, bool)>) {
    let mut walk = Walk {
        probe: Probe::default(),
        files_read: 0,
        entries: 0,
        exhausted: false,
    };
    let steps: [fn(&mut Walk, &Path); 8] = [
        |walk, root| x_server_logs(walk, &join(root, "/var/log"), "/var/log"),
        sockets_and_locks,
        display_managers,
        units,
        processes,
        environment_files,
        opt_config,
        // Last: a network home is the likeliest read to stall.
        user_x_server_logs,
    ];
    for step in steps {
        step(&mut walk, root);
        if let Ok(mut state) = published.lock() {
            *state = (walk.probe.clone(), walk.exhausted);
        }
    }
}

fn join(root: &Path, absolute: &str) -> PathBuf {
    root.join(absolute.trim_start_matches('/'))
}

/// The entries of a directory that is not a link, as (name, type).
fn entries(walk: &mut Walk, dir: &Path) -> Vec<(String, fs::FileType)> {
    let Ok(metadata) = fs::symlink_metadata(dir) else {
        return Vec::new();
    };
    if !metadata.is_dir() {
        return Vec::new();
    }
    let Ok(read) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut list = Vec::new();
    for entry in read.flatten() {
        if !walk.entry() {
            break;
        }
        if let (Some(name), Ok(kind)) = (entry.file_name().to_str(), entry.file_type()) {
            list.push((name.to_owned(), kind));
        }
    }
    list.sort_by(|a, b| a.0.cmp(&b.0));
    list
}

fn x_server_logs(walk: &mut Walk, dir: &Path, shown: &str) {
    for (name, kind) in entries(walk, dir) {
        if kind.is_file() {
            if let Some(display) = convention::xorg_log_display(&name) {
                walk.found(
                    display,
                    ConventionSource::XServerLog,
                    format!("{shown}/{name}"),
                );
            }
        }
    }
}

fn user_x_server_logs(walk: &mut Walk, root: &Path) {
    let mut homes: Vec<(PathBuf, String)> = vec![(join(root, "/root"), "/root".to_owned())];
    for (name, kind) in entries(walk, &join(root, "/home")) {
        if kind.is_dir() {
            homes.push((
                join(root, &format!("/home/{name}")),
                format!("/home/{name}"),
            ));
        }
    }
    for (home, shown) in homes.into_iter().take(MAX_HOMES) {
        let mut dir = home;
        let mut a_directory = true;
        for part in [".local", "share", "xorg"] {
            dir.push(part);
            // Missing, or a link: not read.
            if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
                a_directory = false;
                break;
            }
        }
        if a_directory {
            x_server_logs(walk, &dir, &format!("{shown}/.local/share/xorg"));
        }
    }
}

fn sockets_and_locks(walk: &mut Walk, root: &Path) {
    for (name, kind) in entries(walk, &join(root, "/tmp/.X11-unix")) {
        if kind.is_socket() || kind.is_file() {
            if let Some(display) = convention::x_socket_display(&name) {
                walk.found(
                    display,
                    ConventionSource::XSocket,
                    format!("/tmp/.X11-unix/{name}"),
                );
            }
        }
    }
    for (name, kind) in entries(walk, &join(root, "/tmp")) {
        if kind.is_file() {
            if let Some(display) = convention::x_lock_display(&name) {
                walk.found(display, ConventionSource::XLock, format!("/tmp/{name}"));
            }
        }
    }
}

fn display_managers(walk: &mut Walk, root: &Path) {
    for path in GDM_FILES {
        if let Some(text) = walk.read(&join(root, path), MAX_TEXT_BYTES) {
            if convention::gdm_xdmcp_enabled(&text) {
                walk.probe.notes.push(format!(
                    "{path} enables XDMCP: remote X servers bring display numbers of their own"
                ));
            }
        }
    }
    let mut lightdm = vec!["/etc/lightdm/lightdm.conf".to_owned()];
    for (name, kind) in entries(walk, &join(root, "/etc/lightdm/lightdm.conf.d")) {
        if kind.is_file() && name.ends_with(".conf") {
            lightdm.push(format!("/etc/lightdm/lightdm.conf.d/{name}"));
        }
    }
    for path in lightdm {
        if let Some(text) = walk.read(&join(root, &path), MAX_TEXT_BYTES) {
            for display in convention::lightdm_displays(&text) {
                walk.found(display, ConventionSource::DisplayManager, path.clone());
            }
        }
    }
}

fn units(walk: &mut Walk, root: &Path) {
    for dir in UNIT_DIRS {
        for (name, kind) in entries(walk, &join(root, dir)) {
            // Arcen's own units start no X server on a fixed number.
            if !kind.is_file() || !name.ends_with(".service") || name.starts_with("arcen") {
                continue;
            }
            let path = format!("{dir}/{name}");
            if let Some(text) = walk.read(&join(root, &path), MAX_UNIT_BYTES) {
                for display in convention::unit_x_server_displays(&text) {
                    walk.found(display, ConventionSource::ServiceUnit, path.clone());
                }
            }
        }
    }
}

fn processes(walk: &mut Walk, root: &Path) {
    for (name, kind) in entries(walk, &join(root, "/proc")) {
        if !kind.is_dir() || !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let path = join(root, &format!("/proc/{name}/cmdline"));
        let Ok(file) = fs::File::open(&path) else {
            continue;
        };
        let mut cmdline = Vec::new();
        if file
            .take(MAX_CMDLINE_BYTES)
            .read_to_end(&mut cmdline)
            .is_err()
        {
            continue;
        }
        if let Some(display) = convention::cmdline_x_server_display(&cmdline) {
            let program = cmdline
                .split(|b| *b == 0)
                .next()
                .and_then(|p| std::str::from_utf8(p).ok())
                .unwrap_or_default()
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_owned();
            walk.found(
                display,
                ConventionSource::RunningXServer,
                format!("/proc/{name}/cmdline ({program})"),
            );
        }
    }
}

fn pinned_in(walk: &mut Walk, root: &Path, path: &str) {
    if let Some(text) = walk.read(&join(root, path), MAX_TEXT_BYTES) {
        for display in convention::pinned_displays(&text) {
            walk.found(display, ConventionSource::EnvironmentFile, path.to_owned());
        }
    }
}

fn environment_files(walk: &mut Walk, root: &Path) {
    for path in ENVIRONMENT_FILES {
        pinned_in(walk, root, path);
    }
    for dir in ENVIRONMENT_DIRS {
        for (name, kind) in entries(walk, &join(root, dir)) {
            if kind.is_file() {
                pinned_in(walk, root, &format!("{dir}/{name}"));
            }
        }
    }
}

/// Configuration directories under `/opt` (`/opt/<vendor>/cfg/env.cfg`),
/// to [`OPT_DEPTH`], never through a link and never into Arcen's own.
fn opt_config(walk: &mut Walk, root: &Path) {
    let mut stack: Vec<(String, usize)> = vec![("/opt".to_owned(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        if walk.exhausted {
            return;
        }
        let in_config_dir = dir
            .rsplit('/')
            .next()
            .is_some_and(|name| CONFIG_DIR_NAMES.contains(&name));
        for (name, kind) in entries(walk, &join(root, &dir)) {
            let path = format!("{dir}/{name}");
            if kind.is_dir() {
                if depth + 1 < OPT_DEPTH && path != "/opt/arcen" {
                    stack.push((path, depth + 1));
                }
            } else if kind.is_file() && in_config_dir && config_file_name(&name) {
                pinned_in(walk, root, &path);
            }
        }
    }
}

fn config_file_name(name: &str) -> bool {
    name == "environment"
        || name
            .rsplit_once('.')
            .is_some_and(|(_, extension)| CONFIG_EXTENSIONS.contains(&extension))
}

/// `platform.session.login_display` of a configuration document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Configured {
    Absent,
    Null,
    Set(LoginDisplay),
    Invalid(String),
    /// The document is not a JSON object (mid-edit or broken): what it
    /// names is unknown, so nothing is decided from it.
    Unreadable,
}

impl Configured {
    /// As the shared decision sees it: `null` and absent are both unset.
    /// Callers never decide from [`Self::Unreadable`]; it maps to a value
    /// the installer keeps for the administrator.
    fn shared(&self) -> ConfiguredLoginDisplay<'_> {
        match self {
            Self::Absent | Self::Null => ConfiguredLoginDisplay::Unset,
            Self::Set(display) => ConfiguredLoginDisplay::Set(*display),
            Self::Invalid(text) => ConfiguredLoginDisplay::Invalid(text),
            Self::Unreadable => ConfiguredLoginDisplay::Invalid("<unreadable>"),
        }
    }

    const fn operator(&self) -> Option<LoginDisplay> {
        match self {
            Self::Set(display) => Some(*display),
            _ => None,
        }
    }
}

#[must_use]
pub fn configured(text: &str) -> Configured {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return Configured::Unreadable;
    };
    if !value.is_object() {
        return Configured::Unreadable;
    }
    match value.pointer("/platform/session/login_display") {
        None => Configured::Absent,
        Some(serde_json::Value::Null) => Configured::Null,
        Some(serde_json::Value::String(text)) => LoginDisplay::parse(text)
            .map_or_else(|| Configured::Invalid(text.clone()), Configured::Set),
        Some(other) => Configured::Invalid(other.to_string()),
    }
}

/// The Pier's own desktop display, `platform.session.display`.
fn reserved_displays(text: &str) -> Vec<u32> {
    let display = serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|value| {
            value
                .pointer("/platform/session/display")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| DEFAULT_RESERVED.to_owned());
    arcen_session::console_session::local_display_number(&display)
        .into_iter()
        .collect()
}

/// The one `"login_display": <value>` member's byte range, key through
/// value, when the key appears once.
fn member(text: &str) -> Option<(usize, usize)> {
    let needle = format!("\"{KEY}\"");
    (text.matches(&needle).count() == 1).then_some(())?;
    let key = text.find(&needle)?;
    let after_key = key + needle.len();
    let colon = after_key + text[after_key..].find(':')?;
    text[after_key..colon].trim().is_empty().then_some(())?;
    let value_start = colon + 1 + (text[colon + 1..].len() - text[colon + 1..].trim_start().len());
    let rest = &text[value_start..];
    let value_len = if rest.starts_with("null") {
        4
    } else if let Some(stripped) = rest.strip_prefix('"') {
        stripped.find('"')? + 2
    } else {
        return None;
    };
    Some((key, value_start + value_len))
}

/// `text` without the `platform.session.login_display` member, keeping
/// the rest of the document's bytes where it can (a 0.23.0 Pier refuses
/// the member, even `null`). Parsed back, the result must equal the
/// original without that one member; otherwise the document is
/// re-serialized.
///
/// # Errors
///
/// When `text` is not a JSON object.
pub fn without_login_display(text: &str) -> Result<String, String> {
    let original: serde_json::Value =
        serde_json::from_str(text).map_err(|error| format!("{CONFIG_PATH}: {error}"))?;
    if !original.is_object() {
        return Err(format!("{CONFIG_PATH}: not a JSON object"));
    }
    let mut expected = original;
    if let Some(session) = expected
        .pointer_mut("/platform/session")
        .and_then(serde_json::Value::as_object_mut)
    {
        session.remove(KEY);
    }
    let candidate = member(text).and_then(|(key, end)| {
        let after = &text[end..];
        let trimmed = after.trim_start();
        if let Some(rest) = trimmed.strip_prefix(',') {
            // A member followed by others: from the start of its line
            // through its comma.
            let line_start = text[..key].rfind('\n').map_or(key, |n| n);
            let keep_after = &rest[rest.len() - rest.trim_start_matches([' ', '\t']).len()..];
            Some(format!("{}{}", &text[..line_start], keep_after))
        } else {
            // The last member: from the comma before it.
            let before = text[..key].trim_end();
            match before.strip_suffix(',').map(str::len) {
                Some(comma) => Some(format!("{}{}", &text[..comma], after)),
                None => {
                    let opening = before.strip_suffix('{').map(str::len)?;
                    Some(format!("{}{}", &text[..=opening], after.trim_start()))
                }
            }
        }
    });
    let checked = candidate.filter(|candidate| {
        serde_json::from_str::<serde_json::Value>(candidate).is_ok_and(|v| v == expected)
    });
    match checked {
        Some(candidate) => Ok(candidate),
        None => {
            let mut text = serde_json::to_string_pretty(&expected)
                .map_err(|error| format!("{CONFIG_PATH}: {error}"))?;
            text.push('\n');
            Ok(text)
        }
    }
}

/// The display the 0.23.1 preview's record ([`LEGACY_MARKER`]) says it set.
fn parse_legacy_marker(text: &str) -> Option<LoginDisplay> {
    text.lines()
        .find_map(|line| line.strip_prefix("display="))
        .and_then(LoginDisplay::parse)
}

/// The installer's record as read from disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordRead {
    Absent,
    Valid(InstallerLoginDisplay),
    /// Present but not a record: ignored by the Pier, replaced or removed
    /// by the installer.
    Unusable,
}

impl RecordRead {
    const fn record(self) -> Option<InstallerLoginDisplay> {
        match self {
            Self::Valid(record) => Some(record),
            Self::Absent | Self::Unusable => None,
        }
    }
}

fn read_record(path: &Path) -> Result<RecordRead, std::io::Error> {
    match fs::read_to_string(path) {
        Ok(text) => {
            Ok(InstallerLoginDisplay::parse(&text).map_or(RecordRead::Unusable, RecordRead::Valid))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(RecordRead::Absent),
        Err(error) => Err(error),
    }
}

/// The configuration and record after moving a 0.23.1 preview's value out
/// of `pier.json` (#600), computed in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Migrated {
    /// `pier.json` after, when it changes.
    config: Option<String>,
    /// The record to write, when it changes.
    record: Option<InstallerLoginDisplay>,
    migration: PreviewMigration,
    preview_display: LoginDisplay,
}

/// What a preview record means for `text` and the current record. When a
/// record already exists, an earlier migration was interrupted: only the
/// member still equal to the preview's display is removed, and the record
/// is not changed.
fn migrate(
    text: &str,
    preview_display: LoginDisplay,
    current: RecordRead,
) -> Result<Migrated, String> {
    if configured(text) == Configured::Unreadable {
        return Err(format!("{CONFIG_PATH}: not a JSON object"));
    }
    let migration = convention::preview_migration(preview_display, configured(text).shared());
    let config = match migration {
        PreviewMigration::MoveToRecord(_) => Some(without_login_display(text)?),
        PreviewMigration::Declined | PreviewMigration::Leave => None,
    };
    let record = match (migration, current) {
        (_, RecordRead::Valid(_)) | (PreviewMigration::Leave, _) => None,
        (PreviewMigration::MoveToRecord(display), _) => {
            Some(InstallerLoginDisplay::Detected(display))
        }
        (PreviewMigration::Declined, _) => Some(InstallerLoginDisplay::Declined),
    };
    Ok(Migrated {
        config,
        record,
        migration,
        preview_display,
    })
}

fn migration_line(migrated: &Migrated, done: bool) -> String {
    let display = migrated.preview_display;
    let ((did, would), what) = match migrated.migration {
        PreviewMigration::MoveToRecord(_) => (
            ("moved", "move"),
            format!(
                "{display}, which the 0.23.1 preview installer set in /etc/arcen/pier.json, out \
                 of pier.json into {RECORD}, so an earlier Pier can still read pier.json"
            ),
        ),
        PreviewMigration::Declined => (
            ("recorded", "record"),
            format!(
                "that platform.session.login_display was taken out after the 0.23.1 preview \
                 installer set {display}: the host's convention stays declined ({RECORD})"
            ),
        ),
        PreviewMigration::Leave => (
            ("kept", "keep"),
            format!(
                "platform.session.login_display, changed after the 0.23.1 preview installer \
                 set {display}, in /etc/arcen/pier.json"
            ),
        ),
    };
    if done {
        format!("login display: {did} {what}")
    } else {
        format!("login display: an install would {would} {what}")
    }
}

fn unreadable_line(preview: Option<LoginDisplay>) -> String {
    let preview = preview.map_or_else(String::new, |display| {
        format!(
            "; the 0.23.1 preview installer's {display} is moved out of pier.json once it \
             parses ({LEGACY_MARKER} is kept)"
        )
    });
    format!(
        "login display: WARNING: {CONFIG_PATH} does not parse as a JSON object, so the \
         installer reads no login display from it and changes nothing{preview}"
    )
}

/// Moves a 0.23.1 preview's installer-set value out of `pier.json`, and
/// retires the preview's record. Returns `pier.json` and the installer's
/// record as they are afterwards (in memory under `--dry-run`).
fn migrate_preview(
    options: &Options,
    text: String,
    current: RecordRead,
    log: &mut InstallLog,
) -> Result<(String, RecordRead), String> {
    let marker = map_path(&options.prefix, LEGACY_MARKER);
    let preview = match fs::read_to_string(&marker) {
        Ok(marker_text) => parse_legacy_marker(&marker_text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((text, current));
        }
        Err(error) => return Err(format!("read {}: {error}", marker.display())),
    };
    let Some(preview) = preview else {
        remove_file(options, LEGACY_MARKER)?;
        return Ok((text, current));
    };
    if configured(&text) == Configured::Unreadable {
        // Not knowing what pier.json names, the preview's value can be
        // neither moved nor taken as declined: its record stays, so the
        // next install or uninstall after the file is fixed does this.
        log.note(unreadable_line(Some(preview)));
        log.record(format!(
            "login_display: preview_migration=deferred_unreadable display={preview}"
        ));
        return Ok((text, current));
    }
    let migrated = migrate(&text, preview, current)?;
    let mut record = current;
    if let Some(written) = migrated.record {
        write_record(options, written)?;
        record = RecordRead::Valid(written);
    }
    let text = match migrated.config.clone() {
        Some(edited) => {
            write_site_config(options, CONFIG_PATH, edited.as_bytes(), true)?;
            edited
        }
        None => text,
    };
    remove_file(options, LEGACY_MARKER)?;
    let line = migration_line(&migrated, true);
    log.note(line);
    log.record(format!(
        "login_display: preview_migration={} display={preview}",
        match migrated.migration {
            PreviewMigration::MoveToRecord(_) => "moved",
            PreviewMigration::Declined => "declined",
            PreviewMigration::Leave => "kept_configured",
        }
    ));
    Ok((text, record))
}

fn write_record(options: &Options, record: InstallerLoginDisplay) -> Result<(), String> {
    write_atomic(options, RECORD, record.render().as_bytes(), 0o644, true)
}

/// The probe of this host and the decision for `text`'s configuration.
struct Decision {
    probe: Probe,
    recommendation: convention::Recommendation,
    plan: LoginDisplayPlan,
}

fn decide_from(
    probe: Probe,
    text: &str,
    record: Option<InstallerLoginDisplay>,
    choice: Option<ConventionChoice>,
    serves_login_sessions: bool,
) -> Decision {
    let reserved = reserved_displays(text);
    let recommendation = convention::recommend(&probe.findings, &reserved);
    let gate = if !serves_login_sessions {
        SetGate::WaylandHost
    } else if !probe.complete {
        SetGate::ProbeIncomplete
    } else {
        SetGate::Allowed
    };
    let plan = convention::login_display_plan(
        &recommendation,
        configured(text).shared(),
        record,
        choice,
        gate,
    );
    Decision {
        probe,
        recommendation,
        plan,
    }
}

fn report(decision: &Decision, log: &mut InstallLog) {
    for line in convention::report_lines(
        &decision.probe.findings,
        &decision.recommendation,
        decision.plan.action,
    ) {
        log.note(line);
    }
    for note in &decision.probe.notes {
        log.note(format!("  note: {note}"));
    }
    log.record(format!(
        "login_display: recommendation={} action={} findings={}",
        decision.recommendation.token(),
        decision.plan.action.token(),
        decision.probe.findings.len()
    ));
}

fn effective_line(text: &str, record: Option<InstallerLoginDisplay>) -> String {
    format!(
        "  Arcen's own login sessions take: {}",
        convention::effective_login_display(configured(text).operator(), record).summary()
    )
}

/// `--check`: the probe, what the installer would do, and the login
/// display the Pier uses now and where it comes from; read-only.
///
/// `snapshot` is the configuration `--check` read once (the template under
/// `--force`); `None` when it could not be read.
pub fn describe(serves_login_sessions: bool, snapshot: Option<&str>, log: &mut InstallLog) {
    let text = snapshot.unwrap_or_default().to_owned();
    let current = read_record(Path::new(RECORD));
    let current_record = current.as_ref().ok().copied().unwrap_or(RecordRead::Absent);
    let preview = fs::read_to_string(LEGACY_MARKER)
        .ok()
        .as_deref()
        .and_then(parse_legacy_marker);
    if configured(&text) == Configured::Unreadable {
        log.note(unreadable_line(preview));
        return;
    }
    // A preview's value still in pier.json: what an install would do.
    let (planned_text, planned_record) =
        match preview.and_then(|preview| migrate(&text, preview, current_record).ok()) {
            Some(migrated) => {
                log.note(migration_line(&migrated, false));
                (
                    migrated.config.clone().unwrap_or_else(|| text.clone()),
                    migrated.record.map_or(current_record, RecordRead::Valid),
                )
            }
            None => (text.clone(), current_record),
        };
    report(
        &decide_from(
            probe(Path::new("/")),
            &planned_text,
            planned_record.record(),
            None,
            serves_login_sessions,
        ),
        log,
    );
    log.note(effective_line(&text, current_record.record()));
    match current {
        Err(error) => log.note(format!(
            "  note: {RECORD}: {error}; run as root to see the installer's record"
        )),
        Ok(RecordRead::Unusable) => log.note(format!(
            "  note: {RECORD} is not a record the Pier reads; it is ignored, and the next \
             install replaces or removes it"
        )),
        Ok(_) => {}
    }
}

/// Moves a 0.23.1 preview's value out of `pier.json`, probes this host,
/// reports, and records the login display in the installer's own file
/// ([`RECORD`]) when the shared decision says so. `pier.json` is never
/// given a value.
///
/// # Errors
///
/// When the configuration or the record cannot be read or written.
pub fn install(
    options: &Options,
    serves_login_sessions: bool,
    log: &mut InstallLog,
) -> Result<(), String> {
    let probe = if is_root_prefix(&options.prefix) {
        Some(probe(Path::new("/")))
    } else {
        println!("staging prefix: skipped the X display-number probe");
        None
    };
    apply(options, probe, serves_login_sessions, log)
}

fn apply(
    options: &Options,
    probe: Option<Probe>,
    serves_login_sessions: bool,
    log: &mut InstallLog,
) -> Result<(), String> {
    let path = map_path(&options.prefix, CONFIG_PATH);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(_) if options.dry_run => crate::CONFIG_TEMPLATE.to_owned(),
        Err(error) => return Err(format!("read {}: {error}", path.display())),
    };
    let record_path = map_path(&options.prefix, RECORD);
    if !options.force && configured(&text) == Configured::Unreadable {
        let preview = fs::read_to_string(map_path(&options.prefix, LEGACY_MARKER))
            .ok()
            .as_deref()
            .and_then(parse_legacy_marker);
        log.note(unreadable_line(preview));
        log.record("login_display: skipped, pier.json unreadable");
        return Ok(());
    }
    // --force has just replaced the configuration with the packaged one, so
    // the earlier records no longer describe it.
    let (text, current) = if options.force {
        remove_file(options, LEGACY_MARKER)?;
        remove_file(options, RECORD)?;
        (text, RecordRead::Absent)
    } else {
        let current = read_record(&record_path)
            .map_err(|error| format!("read {}: {error}", record_path.display()))?;
        migrate_preview(options, text, current, log)?
    };
    let Some(probe) = probe else {
        return Ok(());
    };
    let decision = decide_from(
        probe,
        &text,
        current.record(),
        options.login_display_convention,
        serves_login_sessions,
    );
    report(&decision, log);
    let after = match decision.plan.record {
        RecordChange::Write(record) => {
            write_record(options, record)?;
            log.record(format!("login_display: recorded {}", record_token(record)));
            Some(record)
        }
        RecordChange::Remove => {
            remove_file(options, RECORD)?;
            None
        }
        RecordChange::Keep if current == RecordRead::Unusable => {
            remove_file(options, RECORD)?;
            None
        }
        RecordChange::Keep => current.record(),
    };
    log.note(effective_line(&text, after));
    Ok(())
}

fn record_token(record: InstallerLoginDisplay) -> String {
    match record {
        InstallerLoginDisplay::Detected(display) => display.to_string(),
        InstallerLoginDisplay::Declined => "declined".to_owned(),
    }
}

/// `--uninstall`: moves a 0.23.1 preview's value out of `pier.json` (it
/// was the installer's), removes the display the installer recorded, and
/// keeps a decline, the administrator's choice, as `pier.json` is kept
/// (`--purge` removes it with `/var/lib/arcen`).
///
/// # Errors
///
/// When the configuration or the record cannot be read or written.
pub fn remove(options: &Options) -> Result<(), String> {
    let path = map_path(&options.prefix, CONFIG_PATH);
    let record_path = map_path(&options.prefix, RECORD);
    let current = read_record(&record_path)
        .map_err(|error| format!("read {}: {error}", record_path.display()))?;
    let mut log = InstallLog::default();
    let current = match fs::read_to_string(&path) {
        Ok(text) => migrate_preview(options, text, current, &mut log)?.1,
        // No configuration to move a value out of: the preview's record is
        // meaningless.
        Err(_) => {
            remove_file(options, LEGACY_MARKER)?;
            current
        }
    };
    match current {
        RecordRead::Valid(InstallerLoginDisplay::Declined) => println!(
            "login display: kept {RECORD} (the host's convention is declined; --purge removes it)"
        ),
        RecordRead::Valid(InstallerLoginDisplay::Detected(display)) => {
            remove_file(options, RECORD)?;
            println!("login display: removed {display}, which the installer recorded");
        }
        RecordRead::Unusable => remove_file(options, RECORD)?,
        RecordRead::Absent => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(text: &str) -> LoginDisplay {
        LoginDisplay::parse(text).expect("valid")
    }

    const TEMPLATE: &str = include_str!("../../arcen-pier.json");
    /// A configuration as a 0.23.0 install left it.
    const OLDER: &str = "{\n  \"audio\": { \"user\": \"session\" },\n  \"platform\": {\n    \"session\": {\n      \"mode\": \"console\",\n      \"display\": \":11\"\n    }\n  }\n}\n";

    #[test]
    fn the_packaged_configuration_names_no_key_the_previous_release_refuses() {
        // A 0.23.0 Pier refuses an unknown key, even `null`, and a rollback
        // keeps the configuration a fresh install wrote (#600).
        let value: serde_json::Value = serde_json::from_str(TEMPLATE).expect("json");
        let session = value["platform"]["session"].as_object().expect("session");
        for key in ["login_display", "default_desktop_from"] {
            assert!(!session.contains_key(key), "{key}");
        }
        assert_eq!(configured(TEMPLATE), Configured::Absent);
    }

    #[test]
    fn the_member_goes_without_a_trace() {
        let preview = OLDER.replace(
            "\"session\": {\n",
            "\"session\": {\n      \"login_display\": \":100\",\n",
        );
        assert_eq!(configured(&preview), Configured::Set(display(":100")));
        assert_eq!(without_login_display(&preview).expect("remove"), OLDER);
        // The preview template's null, set in place.
        let template_line = TEMPLATE.replace(
            "      \"display\": \":11\",\n",
            "      \"login_display\": \":100\",\n      \"display\": \":11\",\n",
        );
        assert_ne!(template_line, TEMPLATE);
        assert_eq!(
            without_login_display(&template_line).expect("remove"),
            TEMPLATE
        );
        // Last in its object, alone in it, and a document without it.
        assert_eq!(
            without_login_display(
                "{\"platform\": {\"session\": {\"mode\": \"console\", \"login_display\": null}}}"
            )
            .expect("remove"),
            "{\"platform\": {\"session\": {\"mode\": \"console\"}}}"
        );
        assert_eq!(
            without_login_display("{\"platform\": {\"session\": {\"login_display\": \":100\"}}}")
                .expect("remove"),
            "{\"platform\": {\"session\": {}}}"
        );
        let bare = "{\"listen\": {\"port\": 18444}}";
        let value: serde_json::Value =
            serde_json::from_str(&without_login_display(bare).expect("remove")).expect("json");
        assert_eq!(value["listen"]["port"], 18444);
    }

    #[test]
    fn the_configured_value_is_read_as_the_pier_reads_it() {
        assert_eq!(configured("{}"), Configured::Absent);
        assert_eq!(configured("{\"platform\": {"), Configured::Unreadable);
        assert_eq!(configured("[]"), Configured::Unreadable);
        assert_eq!(
            configured("{\"platform\":{\"session\":{\"login_display\":\"100\"}}}"),
            Configured::Invalid("100".to_owned())
        );
        assert_eq!(
            configured("{\"platform\":{\"session\":{\"login_display\":100}}}"),
            Configured::Invalid("100".to_owned())
        );
        assert_eq!(reserved_displays("{}"), [10]);
        assert_eq!(
            reserved_displays("{\"platform\":{\"session\":{\"display\":\":12\"}}}"),
            [12]
        );
    }

    fn probe_with(display: u32) -> Probe {
        Probe {
            findings: vec![DisplayFinding {
                display,
                source: ConventionSource::XServerLog,
                path: format!("/var/log/Xorg.{display}.log"),
            }],
            notes: Vec::new(),
            complete: true,
        }
    }

    fn host(name: &str, config: &str) -> Options {
        let prefix = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(".arcen-linux-installer-tests")
            .join(format!("login-display-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&prefix);
        let options = Options {
            prefix,
            dry_run: false,
            uninstall: false,
            purge: false,
            force: false,
            no_service: true,
            restart: false,
            check: false,
            qualify_outputs: Vec::new(),
            disable_gdm: false,
            restore_gdm: false,
            no_native_tablet_modules: false,
            native_tablet: None,
            console_outputs: None,
            login_display_convention: None,
            extra_sans: Vec::new(),
        };
        let path = map_path(&options.prefix, CONFIG_PATH);
        fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        fs::write(path, config).expect("config");
        options
    }

    fn config_of(options: &Options) -> String {
        fs::read_to_string(map_path(&options.prefix, CONFIG_PATH)).expect("config")
    }

    fn record_of(options: &Options) -> Option<String> {
        fs::read_to_string(map_path(&options.prefix, RECORD)).ok()
    }

    fn recorded(options: &Options) -> Option<InstallerLoginDisplay> {
        record_of(options).and_then(|text| InstallerLoginDisplay::parse(&text))
    }

    fn install_with(options: &Options, probe: Option<Probe>) {
        apply(options, probe, true, &mut InstallLog::default()).expect("install");
    }

    fn uninstall(options: &Options) {
        remove(options).expect("uninstall");
    }

    #[test]
    fn the_convention_is_recorded_outside_pier_json_which_an_earlier_pier_still_reads() {
        for config in [TEMPLATE, OLDER] {
            let options = host("record", config);
            install_with(&options, Some(probe_with(100)));
            assert_eq!(
                config_of(&options),
                config,
                "pier.json is never given a value"
            );
            assert_eq!(
                recorded(&options),
                Some(InstallerLoginDisplay::Detected(display(":100")))
            );
            // An upgrade keeps the record, even when the host now shows
            // another number.
            let record = record_of(&options);
            install_with(&options, Some(probe_with(120)));
            assert_eq!(record_of(&options), record);
            assert_eq!(config_of(&options), config);
            // Uninstalling leaves pier.json as it was and no record.
            uninstall(&options);
            assert_eq!(config_of(&options), config);
            assert_eq!(record_of(&options), None);
            fs::remove_dir_all(&options.prefix).expect("clean");
        }
    }

    #[test]
    fn the_administrators_value_is_never_overridden_or_copied() {
        let set = OLDER.replace(
            "\"display\": \":11\"",
            "\"display\": \":11\",\n      \"login_display\": \":120\"",
        );
        let options = host("operator", &set);
        install_with(&options, Some(probe_with(100)));
        assert_eq!(config_of(&options), set);
        assert_eq!(record_of(&options), None);
        fs::remove_dir_all(&options.prefix).expect("clean");
    }

    /// A host the 0.23.1 preview installer set `:100` on: the value in
    /// pier.json, and its record.
    fn preview_host(name: &str, config: &str, prior: &str) -> Options {
        let options = host(name, config);
        let marker = map_path(&options.prefix, LEGACY_MARKER);
        fs::create_dir_all(marker.parent().expect("parent")).expect("dir");
        fs::write(marker, format!("display=:100\nprior={prior}\n")).expect("marker");
        options
    }

    fn with_member(config: &str, value: &str) -> String {
        config.replacen(
            "\"session\": {\n",
            &format!("\"session\": {{\n      \"login_display\": {value},\n"),
            1,
        )
    }

    #[test]
    fn a_value_the_preview_installer_set_moves_out_of_pier_json() {
        // prior=absent: an upgrade from 0.23.0. prior=null: the preview's
        // template, whose null a 0.23.0 Pier refuses too.
        for (before, prior) in [(OLDER, "absent"), (TEMPLATE, "null")] {
            let options = preview_host("preview", &with_member(before, "\":100\""), prior);
            // Staging (no probe) and a real install both migrate.
            install_with(&options, None);
            assert_eq!(config_of(&options), before);
            assert_eq!(configured(&config_of(&options)), Configured::Absent);
            assert_eq!(
                recorded(&options),
                Some(InstallerLoginDisplay::Detected(display(":100")))
            );
            assert!(!map_path(&options.prefix, LEGACY_MARKER).exists());
            install_with(&options, Some(probe_with(100)));
            assert_eq!(config_of(&options), before);
            fs::remove_dir_all(&options.prefix).expect("clean");
        }
        // Uninstalling straight from the preview state leaves no trace.
        let options = preview_host(
            "preview-uninstall",
            &with_member(OLDER, "\":100\""),
            "absent",
        );
        uninstall(&options);
        assert_eq!(config_of(&options), OLDER);
        assert_eq!(record_of(&options), None);
        assert!(!map_path(&options.prefix, LEGACY_MARKER).exists());
        fs::remove_dir_all(&options.prefix).expect("clean");
        // A value the administrator changed stays theirs.
        let changed = with_member(OLDER, "\":120\"");
        let options = preview_host("preview-changed", &changed, "absent");
        install_with(&options, Some(probe_with(100)));
        assert_eq!(config_of(&options), changed);
        assert_eq!(record_of(&options), None);
        fs::remove_dir_all(&options.prefix).expect("clean");
    }

    #[test]
    fn moving_the_preview_value_keeps_a_hardened_pier_json_hardened() {
        use std::os::unix::fs::PermissionsExt as _;

        let options = preview_host(
            "preview-hardened",
            &with_member(OLDER, "\":100\""),
            "absent",
        );
        let path = map_path(&options.prefix, CONFIG_PATH);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).expect("chmod");
        install_with(&options, None);
        assert_eq!(config_of(&options), OLDER);
        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o640, "the edit must not widen pier.json");
        fs::remove_dir_all(&options.prefix).expect("clean");
    }

    #[test]
    fn a_pier_json_that_does_not_parse_is_no_opt_out_and_keeps_the_preview_record() {
        let preview = with_member(OLDER, "\":100\"");
        // Mid-edit: the closing brace is missing.
        let broken = preview.trim_end().trim_end_matches('}').to_owned();
        assert_eq!(configured(&broken), Configured::Unreadable);
        let options = preview_host("preview-broken", &broken, "absent");
        uninstall(&options);
        assert_eq!(record_of(&options), None, "no decline nobody made");
        assert!(map_path(&options.prefix, LEGACY_MARKER).exists());
        assert_eq!(config_of(&options), broken);
        // An install over the broken file records nothing either.
        install_with(&options, Some(probe_with(100)));
        assert_eq!(record_of(&options), None);
        assert!(map_path(&options.prefix, LEGACY_MARKER).exists());
        // Fixed, the next install still moves the preview's value out.
        fs::write(map_path(&options.prefix, CONFIG_PATH), &preview).expect("fix");
        install_with(&options, Some(probe_with(100)));
        assert_eq!(config_of(&options), OLDER);
        assert_eq!(
            recorded(&options),
            Some(InstallerLoginDisplay::Detected(display(":100")))
        );
        assert!(!map_path(&options.prefix, LEGACY_MARKER).exists());
        fs::remove_dir_all(&options.prefix).expect("clean");
    }

    #[test]
    fn a_declined_convention_survives_upgrades_uninstall_and_reinstall() {
        // Declined on the command line.
        let mut options = host("decline", OLDER);
        install_with(&options, Some(probe_with(100)));
        options.login_display_convention = Some(ConventionChoice::Decline);
        install_with(&options, Some(probe_with(100)));
        assert_eq!(recorded(&options), Some(InstallerLoginDisplay::Declined));
        options.login_display_convention = None;
        install_with(&options, Some(probe_with(100)));
        uninstall(&options);
        assert_eq!(recorded(&options), Some(InstallerLoginDisplay::Declined));
        install_with(&options, Some(probe_with(100)));
        assert_eq!(recorded(&options), Some(InstallerLoginDisplay::Declined));
        assert_eq!(config_of(&options), OLDER);
        // Taken back: the convention is recorded again.
        options.login_display_convention = Some(ConventionChoice::Use);
        install_with(&options, Some(probe_with(100)));
        assert_eq!(
            recorded(&options),
            Some(InstallerLoginDisplay::Detected(display(":100")))
        );
        fs::remove_dir_all(&options.prefix).expect("clean");
        // #598: the preview's opt-out (null or no member after it set one).
        for after in [with_member(OLDER, "null"), OLDER.to_owned()] {
            let options = preview_host("preview-optout", &after, "absent");
            install_with(&options, Some(probe_with(100)));
            uninstall(&options);
            install_with(&options, Some(probe_with(100)));
            assert_eq!(recorded(&options), Some(InstallerLoginDisplay::Declined));
            assert_eq!(config_of(&options), after);
            fs::remove_dir_all(&options.prefix).expect("clean");
        }
    }

    #[test]
    fn force_forgets_both_records() {
        let mut options = preview_host("force", OLDER, "absent");
        fs::write(
            map_path(&options.prefix, RECORD),
            InstallerLoginDisplay::Declined.render(),
        )
        .expect("record");
        options.force = true;
        install_with(&options, Some(probe_with(100)));
        assert!(!map_path(&options.prefix, LEGACY_MARKER).exists());
        assert_eq!(
            recorded(&options),
            Some(InstallerLoginDisplay::Detected(display(":100")))
        );
        fs::remove_dir_all(&options.prefix).expect("clean");
    }

    #[test]
    fn the_probe_finds_a_convention_under_a_root_and_follows_no_link() {
        let root = std::env::temp_dir().join(format!("arcen-display-probe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mk = |path: &str, text: &str| {
            let file = join(&root, path);
            fs::create_dir_all(file.parent().expect("parent")).expect("dir");
            fs::write(file, text).expect("write");
        };
        mk("/var/log/Xorg.100.log", "");
        mk("/var/log/Xorg.0.log", "");
        mk("/opt/testvendor/cfg/env.cfg", "DISPLAY=:100\n");
        mk("/opt/testvendor/cfg/readme.txt", "DISPLAY=:120\n");
        mk("/opt/arcen/cfg/env.cfg", "DISPLAY=:130\n");
        mk("/elsewhere/cfg/env.cfg", "DISPLAY=:140\n");
        mk("/etc/profile.d/site.sh", "export DISPLAY=:100\n");
        mk(
            "/etc/systemd/system/virtual-x.service",
            "[Service]\nExecStart=/usr/bin/Xvfb :100\n",
        );
        mk("/home/artist/.local/share/xorg/Xorg.100.log", "");
        std::os::unix::fs::symlink(join(&root, "/elsewhere"), join(&root, "/opt/linked"))
            .expect("link");
        let probe = probe(&root);
        assert!(probe.complete, "{:?}", probe.notes);
        let mut seen: Vec<(u32, &str)> = probe
            .findings
            .iter()
            .map(|f| (f.display, f.path.as_str()))
            .collect();
        seen.sort_unstable();
        assert_eq!(
            seen,
            [
                (0, "/var/log/Xorg.0.log"),
                (100, "/etc/profile.d/site.sh"),
                (100, "/etc/systemd/system/virtual-x.service"),
                (100, "/home/artist/.local/share/xorg/Xorg.100.log"),
                (100, "/opt/testvendor/cfg/env.cfg"),
                (100, "/var/log/Xorg.100.log"),
            ]
        );
        let recommendation = convention::recommend(&probe.findings, &[11]);
        assert_eq!(
            convention::login_display_plan(
                &recommendation,
                ConfiguredLoginDisplay::Unset,
                None,
                None,
                SetGate::Allowed,
            )
            .record,
            RecordChange::Write(InstallerLoginDisplay::Detected(display(":100")))
        );
        fs::remove_dir_all(&root).expect("clean");
    }
}
