// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The X display numbers a host already uses by convention, and the login
//! display ([`super::login_session::LoginDisplay`]) they recommend (#581).
//!
//! Another remote-access product may run its sessions on a fixed display
//! number (`:100`), and site scripts and application launchers written for
//! it pin `DISPLAY` to that number. In an Arcen login session on the lowest
//! free number (`:1`) those applications reach no X server. The installer
//! reads what the host shows of such a convention (X server logs, X sockets
//! and locks, display-manager settings, units and processes that start an X
//! server on a fixed `:N`, and environment files that pin `DISPLAY`) and
//! this module decides from those facts alone, without naming any product:
//! a convention is a number from [`CONVENTION_MIN`] up that every finding
//! agrees on and at least one lasting finding names.
//!
//! The installer records the display it chose in its own file
//! ([`INSTALLER_RECORD_PATH`]), never in `pier.json`: a Pier before 0.23.1
//! refuses a configuration that names `platform.session.login_display`, so
//! a rollback must find `pier.json` as the administrator left it (#600).
//! The Pier takes the administrator's value first, then that record
//! ([`effective_login_display`]).
//!
//! The parsers here read text the caller already has; reading files and
//! processes, with their bounds, is the platform's.

use super::login_session::LoginDisplay;
use std::collections::BTreeMap;

/// The lowest display number taken as a site convention. Lower numbers are
/// the console's, a display manager's and ordinary sessions' (Arcen's own
/// login sessions start at `:1`), and say nothing about a fixed number.
pub const CONVENTION_MIN: u32 = 10;

/// The X display the Linux Pier's NVIDIA head discovery starts for a few
/// seconds at start-up. Its server, socket and lock are Arcen's own and
/// never a site convention; an install that runs while a Pier starts would
/// otherwise see a conflict.
pub const PIER_DISCOVERY_DISPLAY: u32 = 97;

/// Where a display number was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ConventionSource {
    /// An X server log, `Xorg.N.log` (system or per-user).
    XServerLog,
    /// A display manager's configuration.
    DisplayManager,
    /// A service unit that starts an X server on a fixed `:N`.
    ServiceUnit,
    /// An environment or configuration file that pins `DISPLAY=:N`.
    EnvironmentFile,
    /// A running process: an X server started on a fixed `:N`.
    RunningXServer,
    /// An X socket, `/tmp/.X11-unix/XN`.
    XSocket,
    /// An X lock file, `/tmp/.XN-lock`.
    XLock,
}

impl ConventionSource {
    /// Stable log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::XServerLog => "x_server_log",
            Self::DisplayManager => "display_manager",
            Self::ServiceUnit => "service_unit",
            Self::EnvironmentFile => "environment_file",
            Self::RunningXServer => "running_x_server",
            Self::XSocket => "x_socket",
            Self::XLock => "x_lock",
        }
    }

    /// Whether the finding outlives the X server that left it. Sockets,
    /// locks and processes show a number in use now, which a single
    /// session of anything may hold; only a lasting finding can make a
    /// number a convention.
    #[must_use]
    pub const fn lasting(self) -> bool {
        matches!(
            self,
            Self::XServerLog | Self::DisplayManager | Self::ServiceUnit | Self::EnvironmentFile
        )
    }
}

/// One display number and where it was found.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DisplayFinding {
    pub display: u32,
    pub source: ConventionSource,
    /// The file or process it came from, for the operator.
    pub path: String,
}

/// The display number of an X server log's file name: `Xorg.N.log` or
/// `Xorg.N.log.old`.
#[must_use]
pub fn xorg_log_display(file_name: &str) -> Option<u32> {
    let rest = file_name.strip_prefix("Xorg.")?;
    let number = rest
        .strip_suffix(".log")
        .or_else(|| rest.strip_suffix(".log.old"))?;
    plain_number(number)
}

/// The display number of an X socket's name in `/tmp/.X11-unix`: `XN`.
#[must_use]
pub fn x_socket_display(name: &str) -> Option<u32> {
    plain_number(name.strip_prefix('X')?)
}

/// The display number of an X lock file's name in `/tmp`: `.XN-lock`.
#[must_use]
pub fn x_lock_display(name: &str) -> Option<u32> {
    plain_number(name.strip_prefix(".X")?.strip_suffix("-lock")?)
}

/// Programs that start an X server on the display their command line
/// names.
const X_SERVERS: [&str; 12] = [
    "X",
    "Xorg",
    "Xorg.bin",
    "Xorg.wrap",
    "Xvfb",
    "Xvnc",
    "Xtigervnc",
    "Xephyr",
    "Xnest",
    "Xdummy",
    "vncserver",
    "tigervncserver",
];

/// The fixed display an X server's command line starts it on: the first
/// word naming an X server (after `env`, `exec`, variable assignments and
/// a unit's `-@+!:` prefixes), then its first `:N` argument; for
/// `xvfb-run`, its `-n N` or `--server-num N`. `None` when the command
/// starts no X server or lets it choose (`-displayfd`, no number).
#[must_use]
pub fn x_server_command_display<'a>(words: impl IntoIterator<Item = &'a str>) -> Option<u32> {
    let mut words = words.into_iter();
    let program = loop {
        let word = words.next()?;
        let word = word.trim_start_matches(['-', '@', '+', '!', ':']);
        if is_assignment(word) {
            continue;
        }
        let base = word.rsplit('/').next().unwrap_or(word);
        if base == "env" || base == "exec" || base.is_empty() {
            continue;
        }
        break base;
    };
    let rest: Vec<&str> = words.collect();
    if program == "xvfb-run" {
        let mut iter = rest.iter();
        while let Some(word) = iter.next() {
            if let Some(number) = word.strip_prefix("--server-num=") {
                return plain_number(number);
            }
            if *word == "-n" || *word == "--server-num" {
                return plain_number(iter.next()?);
            }
        }
        return None;
    }
    if !X_SERVERS.contains(&program) {
        return None;
    }
    rest.iter().find_map(|word| local_display(word))
}

/// The fixed X displays a service unit's `ExecStart=` lines start.
#[must_use]
pub fn unit_x_server_displays(unit: &str) -> Vec<u32> {
    unit.lines()
        .filter_map(|line| line.trim().strip_prefix("ExecStart="))
        .filter_map(|command| x_server_command_display(command.split_whitespace()))
        .collect()
}

/// The fixed X display of a process's command line (`/proc/<pid>/cmdline`,
/// arguments separated by NUL).
#[must_use]
pub fn cmdline_x_server_display(cmdline: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(cmdline).ok()?;
    x_server_command_display(text.split('\0').filter(|word| !word.is_empty()))
}

/// The display numbers a `LightDM` configuration fixes: its
/// `minimum-display-number=` and an `xserver-command=` that names `:N`.
#[must_use]
pub fn lightdm_displays(text: &str) -> Vec<u32> {
    let mut displays = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "minimum-display-number" => displays.extend(plain_number(value.trim())),
            "xserver-command" => {
                displays.extend(x_server_command_display(value.split_whitespace()));
            }
            _ => {}
        }
    }
    displays
}

/// Whether a GDM configuration (`custom.conf`, `daemon.conf`) enables
/// XDMCP: remote X servers then bring display numbers of their own.
#[must_use]
pub fn gdm_xdmcp_enabled(text: &str) -> bool {
    let mut in_xdmcp = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_xdmcp = line.eq_ignore_ascii_case("[xdmcp]");
            continue;
        }
        if in_xdmcp {
            if let Some((key, value)) = line.split_once('=') {
                if key.trim().eq_ignore_ascii_case("Enable") {
                    let value = value.trim();
                    if value.eq_ignore_ascii_case("true") || value == "1" {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// The local displays a file pins `DISPLAY` to, line by line, ignoring
/// comments: `DISPLAY=:N` (with `export`, quotes, spaces around `=`, or as
/// an `env` argument), `setenv DISPLAY :N` (csh) and
/// `DISPLAY DEFAULT=:N` / `OVERRIDE=:N` (`pam_env.conf`). A value with a
/// host (`localhost:10.0`, forwarded displays) or a variable is not a pin.
#[must_use]
pub fn pinned_displays(text: &str) -> Vec<u32> {
    let mut displays = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with('#') {
            continue;
        }
        let mut from = 0;
        while let Some(at) = line[from..].find("DISPLAY") {
            let start = from + at;
            let end = start + "DISPLAY".len();
            from = end;
            let before = line[..start].chars().next_back();
            let after = line[end..].chars().next();
            if before.is_some_and(is_identifier_char) || after.is_some_and(is_identifier_char) {
                continue;
            }
            let rest = line[end..].trim_start_matches([' ', '\t']);
            let value = if let Some(value) = rest.strip_prefix('=') {
                Some(value.trim_start_matches([' ', '\t']))
            } else if line[..start].trim_end().ends_with("setenv") && rest.len() < line[end..].len()
            {
                Some(rest)
            } else {
                rest.strip_prefix("DEFAULT=")
                    .or_else(|| rest.strip_prefix("OVERRIDE="))
            };
            if let Some(number) = value.and_then(pinned_value) {
                displays.push(number);
            }
        }
    }
    displays
}

/// What the host's findings recommend for `platform.session.login_display`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recommendation {
    /// Nothing from [`CONVENTION_MIN`] up, other than the Pier's own
    /// display.
    NoConvention,
    /// Only X sockets, locks or running servers: numbers in use now that
    /// nothing lasting names.
    OnlyInUse { displays: Vec<u32> },
    /// Every finding agrees on one number, and a lasting one names it.
    Display {
        display: LoginDisplay,
        evidence: Vec<DisplayFinding>,
    },
    /// Findings name different numbers.
    Conflict {
        displays: Vec<(u32, Vec<DisplayFinding>)>,
    },
}

impl Recommendation {
    /// Stable log token.
    #[must_use]
    pub const fn token(&self) -> &'static str {
        match self {
            Self::NoConvention => "no_convention",
            Self::OnlyInUse { .. } => "only_in_use",
            Self::Display { .. } => "display",
            Self::Conflict { .. } => "conflict",
        }
    }
}

/// Decides from `findings`; `reserved` are the Pier's own displays
/// (`platform.session.display`), whose sockets and locks are Arcen's.
#[must_use]
pub fn recommend(findings: &[DisplayFinding], reserved: &[u32]) -> Recommendation {
    let mut by_display: BTreeMap<u32, Vec<DisplayFinding>> = BTreeMap::new();
    for finding in findings {
        if finding.display >= CONVENTION_MIN
            && finding.display != PIER_DISCOVERY_DISPLAY
            && !reserved.contains(&finding.display)
            && LoginDisplay::new(finding.display).is_some()
        {
            let entry = by_display.entry(finding.display).or_default();
            if !entry.contains(finding) {
                entry.push(finding.clone());
            }
        }
    }
    for evidence in by_display.values_mut() {
        evidence.sort();
    }
    let lasting = |evidence: &[DisplayFinding]| evidence.iter().any(|f| f.source.lasting());
    if by_display.is_empty() {
        return Recommendation::NoConvention;
    }
    if !by_display.values().any(|evidence| lasting(evidence)) {
        return Recommendation::OnlyInUse {
            displays: by_display.into_keys().collect(),
        };
    }
    if by_display.len() > 1 {
        return Recommendation::Conflict {
            displays: by_display.into_iter().collect(),
        };
    }
    let Some((number, evidence)) = by_display.into_iter().next() else {
        return Recommendation::NoConvention;
    };
    match LoginDisplay::new(number) {
        Some(display) => Recommendation::Display { display, evidence },
        None => Recommendation::NoConvention,
    }
}

/// Where the installer keeps the login display it chose, outside
/// `/etc/arcen/pier.json` (#600): a Pier before 0.23.1 refuses a
/// configuration that names `platform.session.login_display`, so a value
/// the installer chose must never be written there, or a rollback leaves
/// a Pier that cannot start. The Linux Pier reads this file when
/// `pier.json` sets no value; the installer owns it.
pub const INSTALLER_RECORD_PATH: &str = "/var/lib/arcen/login-display";

const RECORD_KEY: &str = "login_display";
const RECORD_DECLINED: &str = "declined";

/// The installer's own `login_display` record ([`INSTALLER_RECORD_PATH`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallerLoginDisplay {
    /// The host's convention, which login sessions take when `pier.json`
    /// sets no value.
    Detected(LoginDisplay),
    /// The administrator declined the host's convention
    /// (`--no-login-display-convention`): login sessions take the lowest
    /// free number unless `pier.json` sets one.
    Declined,
}

impl InstallerLoginDisplay {
    /// Reads a record: comment lines (`#`) and blank lines are skipped,
    /// and exactly one `login_display=` line names `:N` or `declined`.
    /// `None` for anything else, which the reader ignores.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut found = None;
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (RECORD_KEY, value) = line.split_once('=')? else {
                return None;
            };
            if found.is_some() {
                return None;
            }
            found = Some(match value.trim() {
                RECORD_DECLINED => Self::Declined,
                value => Self::Detected(LoginDisplay::parse(value)?),
            });
        }
        found
    }

    /// The record's text, as [`Self::parse`] reads it.
    #[must_use]
    pub fn render(self) -> String {
        let value = match self {
            Self::Detected(display) => display.to_string(),
            Self::Declined => RECORD_DECLINED.to_owned(),
        };
        format!(
            "# Written by the Arcen installer. platform.session.login_display in\n\
             # /etc/arcen/pier.json comes first; change this with the installer's\n\
             # --login-display-convention or --no-login-display-convention.\n\
             {RECORD_KEY}={value}\n"
        )
    }
}

/// `platform.session.login_display` in `pier.json`, as the installer
/// found it. `null` and an absent member are the same: no value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfiguredLoginDisplay<'a> {
    /// Absent or `null`.
    Unset,
    /// A valid display: the administrator's, which comes first.
    Set(LoginDisplay),
    /// A value the Pier refuses; the administrator's to fix.
    Invalid(&'a str),
}

/// The administrator's choice on the installer's command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConventionChoice {
    /// `--login-display-convention`: forget an earlier decline, so the
    /// host's convention is used again.
    Use,
    /// `--no-login-display-convention`: do not use the host's convention.
    Decline,
}

/// Why a recommended display is not recorded on this install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetGate {
    Allowed,
    /// The host's desktops are Wayland; the setting applies only to the
    /// X11 login sessions Arcen starts.
    WaylandHost,
    /// The probe did not finish, so the findings may be incomplete.
    ProbeIncomplete,
}

impl SetGate {
    const fn reason(self) -> &'static str {
        match self {
            Self::Allowed => "",
            Self::WaylandHost => {
                "this host's desktops are Wayland, and the setting applies only to the X11 \
                 login sessions Arcen starts"
            }
            Self::ProbeIncomplete => "the probe did not finish, so the findings may be incomplete",
        }
    }
}

/// What the installer does about the login display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginDisplayAction {
    /// No value anywhere, and the host shows one convention: record it in
    /// the installer's file.
    Set(LoginDisplay),
    /// As [`Self::Set`], but this install may not record it.
    HeldBack(LoginDisplay, SetGate),
    /// The administrator declined the convention on this install.
    Decline,
    /// The administrator's value in `pier.json` stays and comes first;
    /// the recommendation, if any, for the log.
    KeepConfigured {
        configured: LoginDisplay,
        recommended: Option<LoginDisplay>,
    },
    /// A value the Pier refuses stays for the administrator to correct.
    KeepInvalid,
    /// The display an earlier install recorded stays: an upgrade never
    /// changes it.
    KeepDetected {
        display: LoginDisplay,
        recommended: Option<LoginDisplay>,
    },
    /// The administrator declined the convention earlier: it stays
    /// declined, whatever the host shows.
    KeepDeclined { recommended: Option<LoginDisplay> },
    /// Findings conflict: nothing changes, and the installer warns.
    WarnConflict,
    /// No convention: nothing changes.
    Nothing,
}

impl LoginDisplayAction {
    /// Stable log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Set(_) => "set",
            Self::HeldBack(..) => "held_back",
            Self::Decline => "decline",
            Self::KeepConfigured { .. } => "keep_configured",
            Self::KeepInvalid => "keep_invalid",
            Self::KeepDetected { .. } => "keep_detected",
            Self::KeepDeclined { .. } => "keep_declined",
            Self::WarnConflict => "warn_conflict",
            Self::Nothing => "nothing",
        }
    }
}

/// What happens to the installer's record ([`INSTALLER_RECORD_PATH`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordChange {
    Keep,
    Write(InstallerLoginDisplay),
    Remove,
}

/// The installer's decision: what it reports and what it does to its own
/// record. It never writes `pier.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginDisplayPlan {
    pub action: LoginDisplayAction,
    pub record: RecordChange,
}

/// Never overrides the administrator's value, never changes a display an
/// earlier install recorded, keeps a decline until the administrator
/// takes it back, and records a display only for a single lasting
/// convention when no value exists anywhere.
#[must_use]
pub fn login_display_plan(
    recommendation: &Recommendation,
    configured: ConfiguredLoginDisplay<'_>,
    record: Option<InstallerLoginDisplay>,
    choice: Option<ConventionChoice>,
    gate: SetGate,
) -> LoginDisplayPlan {
    let recommended = match recommendation {
        Recommendation::Display { display, .. } => Some(*display),
        _ => None,
    };
    if choice == Some(ConventionChoice::Decline) {
        return if record == Some(InstallerLoginDisplay::Declined) {
            LoginDisplayPlan {
                action: LoginDisplayAction::KeepDeclined { recommended },
                record: RecordChange::Keep,
            }
        } else {
            LoginDisplayPlan {
                action: LoginDisplayAction::Decline,
                record: RecordChange::Write(InstallerLoginDisplay::Declined),
            }
        };
    }
    let forgotten =
        choice == Some(ConventionChoice::Use) && record == Some(InstallerLoginDisplay::Declined);
    let record = if forgotten { None } else { record };
    let unchanged = if forgotten {
        RecordChange::Remove
    } else {
        RecordChange::Keep
    };
    let keep = |action| LoginDisplayPlan {
        action,
        record: unchanged,
    };
    match (configured, record) {
        (ConfiguredLoginDisplay::Set(configured), _) => keep(LoginDisplayAction::KeepConfigured {
            configured,
            recommended,
        }),
        (ConfiguredLoginDisplay::Invalid(_), _) => keep(LoginDisplayAction::KeepInvalid),
        (ConfiguredLoginDisplay::Unset, Some(InstallerLoginDisplay::Detected(display))) => {
            keep(LoginDisplayAction::KeepDetected {
                display,
                recommended,
            })
        }
        (ConfiguredLoginDisplay::Unset, Some(InstallerLoginDisplay::Declined)) => {
            keep(LoginDisplayAction::KeepDeclined { recommended })
        }
        (ConfiguredLoginDisplay::Unset, None) => match recommendation {
            Recommendation::Display { display, .. } if gate == SetGate::Allowed => {
                LoginDisplayPlan {
                    action: LoginDisplayAction::Set(*display),
                    record: RecordChange::Write(InstallerLoginDisplay::Detected(*display)),
                }
            }
            Recommendation::Display { display, .. } => {
                keep(LoginDisplayAction::HeldBack(*display, gate))
            }
            Recommendation::Conflict { .. } => keep(LoginDisplayAction::WarnConflict),
            Recommendation::NoConvention | Recommendation::OnlyInUse { .. } => {
                keep(LoginDisplayAction::Nothing)
            }
        },
    }
}

/// Where the login display a Pier uses comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LoginDisplaySource {
    /// `platform.session.login_display` in `pier.json`.
    Configured,
    /// The installer's record ([`INSTALLER_RECORD_PATH`]).
    Installer,
    /// The administrator declined the installer's convention.
    Declined,
    /// No value anywhere.
    #[default]
    Unset,
}

impl LoginDisplaySource {
    /// Stable log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Configured => "configured",
            Self::Installer => "installer",
            Self::Declined => "declined",
            Self::Unset => "unset",
        }
    }
}

/// The login display a Pier uses and where it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EffectiveLoginDisplay {
    pub display: Option<LoginDisplay>,
    pub source: LoginDisplaySource,
}

impl EffectiveLoginDisplay {
    /// One line for `validate-config`, the installer and the start-up log.
    #[must_use]
    pub fn summary(self) -> String {
        match (self.display, self.source) {
            (Some(display), LoginDisplaySource::Configured) => {
                format!("{display} (platform.session.login_display in pier.json)")
            }
            (Some(display), _) => format!(
                "{display} (the installer's record {INSTALLER_RECORD_PATH}; \
                 platform.session.login_display in pier.json is unset)"
            ),
            (None, LoginDisplaySource::Declined) => format!(
                "the lowest free number (the host's convention is declined in \
                 {INSTALLER_RECORD_PATH}; the installer's --login-display-convention takes \
                 this back)"
            ),
            (None, _) => "the lowest free number (no value set)".to_owned(),
        }
    }
}

/// The administrator's value in `pier.json` first, then the installer's
/// record.
#[must_use]
pub fn effective_login_display(
    configured: Option<LoginDisplay>,
    record: Option<InstallerLoginDisplay>,
) -> EffectiveLoginDisplay {
    match (configured, record) {
        (Some(display), _) => EffectiveLoginDisplay {
            display: Some(display),
            source: LoginDisplaySource::Configured,
        },
        (None, Some(InstallerLoginDisplay::Detected(display))) => EffectiveLoginDisplay {
            display: Some(display),
            source: LoginDisplaySource::Installer,
        },
        (None, Some(InstallerLoginDisplay::Declined)) => EffectiveLoginDisplay {
            display: None,
            source: LoginDisplaySource::Declined,
        },
        (None, None) => EffectiveLoginDisplay::default(),
    }
}

/// What becomes of a value the 0.23.1 preview installer wrote into
/// `pier.json` (its record named the display it set).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewMigration {
    /// The value is still the one the installer set: it moves out of
    /// `pier.json` (the member is removed) into the installer's record.
    MoveToRecord(LoginDisplay),
    /// The administrator took it out (`null` or no member), the preview's
    /// documented opt-out: recorded as declined. `pier.json` is not
    /// touched.
    Declined,
    /// The administrator changed it: their value stays, and comes first.
    Leave,
}

/// Decides [`PreviewMigration`] from the display the preview installer's
/// record names and what `pier.json` holds now.
#[must_use]
pub fn preview_migration(
    installer_set: LoginDisplay,
    configured: ConfiguredLoginDisplay<'_>,
) -> PreviewMigration {
    match configured {
        ConfiguredLoginDisplay::Set(display) if display == installer_set => {
            PreviewMigration::MoveToRecord(display)
        }
        ConfiguredLoginDisplay::Unset => PreviewMigration::Declined,
        ConfiguredLoginDisplay::Set(_) | ConfiguredLoginDisplay::Invalid(_) => {
            PreviewMigration::Leave
        }
    }
}

/// The lines the installer prints and logs for a decision.
#[must_use]
pub fn report_lines(
    findings: &[DisplayFinding],
    recommendation: &Recommendation,
    action: LoginDisplayAction,
) -> Vec<String> {
    let mut lines = Vec::new();
    let listed = |lines: &mut Vec<String>, evidence: &[DisplayFinding]| {
        for finding in evidence {
            lines.push(format!(
                "    :{} {} {}",
                finding.display,
                finding.source.token(),
                finding.path
            ));
        }
    };
    let below = findings
        .iter()
        .filter(|f| f.display < CONVENTION_MIN)
        .count();
    match recommendation {
        Recommendation::NoConvention => lines.push(format!(
            "X display numbers: no fixed number from :{CONVENTION_MIN} up on this host"
        )),
        Recommendation::OnlyInUse { displays } => lines.push(format!(
            "X display numbers: {} in use now, but nothing lasting (an X server log, a \
             display manager setting, a unit or a pinned DISPLAY) names it",
            displays
                .iter()
                .map(|n| format!(":{n}"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
        Recommendation::Display { display, evidence } => {
            lines.push(format!(
                "X display numbers: this host uses {display} by convention:"
            ));
            listed(&mut lines, evidence);
        }
        Recommendation::Conflict { displays } => {
            lines.push(
                "X display numbers: WARNING: findings name different fixed numbers:".to_owned(),
            );
            for (_, evidence) in displays {
                listed(&mut lines, evidence);
            }
        }
    }
    if below > 0 {
        lines.push(format!(
            "  ({below} finding(s) below :{CONVENTION_MIN}: ordinary console and session \
             displays, not a convention)"
        ));
    }
    lines.push(action_line(action));
    lines
}

/// The report's last line: what the installer does.
fn action_line(action: LoginDisplayAction) -> String {
    let differs = |recommended: Option<LoginDisplay>, kept: LoginDisplay| {
        recommended
            .filter(|recommended| *recommended != kept)
            .map(|recommended| format!("; this host's convention is {recommended}"))
            .unwrap_or_default()
    };
    match action {
        LoginDisplayAction::Set(display) => format!(
            "  recorded {display} in {INSTALLER_RECORD_PATH}: Arcen's own login sessions take \
             {display} whenever it is free, so applications that expect it find the desktop \
             (/etc/arcen/pier.json is not changed; a platform.session.login_display set there \
             comes first)"
        ),
        LoginDisplayAction::HeldBack(display, gate) => format!(
            "  {display} was not recorded: {}; set platform.session.login_display to \
             \"{display}\" in /etc/arcen/pier.json if site scripts expect it",
            gate.reason()
        ),
        LoginDisplayAction::Decline => format!(
            "  declined (--no-login-display-convention), recorded in {INSTALLER_RECORD_PATH}: \
             login sessions take the lowest free number unless platform.session.login_display \
             is set; --login-display-convention takes this back"
        ),
        LoginDisplayAction::KeepConfigured {
            configured,
            recommended,
        } => format!(
            "  platform.session.login_display = \"{configured}\" in /etc/arcen/pier.json is \
             kept (configured){}",
            differs(recommended, configured)
        ),
        LoginDisplayAction::KeepInvalid => {
            "  platform.session.login_display is not :N (1-9999); the Pier refuses to start \
             until it is corrected or removed"
                .to_owned()
        }
        LoginDisplayAction::KeepDetected {
            display,
            recommended,
        } => format!(
            "  {display}, recorded by an earlier install in {INSTALLER_RECORD_PATH}, is kept{}",
            differs(recommended, display)
        ),
        LoginDisplayAction::KeepDeclined { .. } => format!(
            "  the host's convention stays declined ({INSTALLER_RECORD_PATH}): login sessions \
             take the lowest free number unless platform.session.login_display is set; \
             --login-display-convention takes this back"
        ),
        LoginDisplayAction::WarnConflict => {
            "  no number was recorded; choose the number site scripts expect and set \
             platform.session.login_display in /etc/arcen/pier.json"
                .to_owned()
        }
        LoginDisplayAction::Nothing => {
            "  no login display is needed; login sessions take the lowest free number".to_owned()
        }
    }
}

fn plain_number(text: &str) -> Option<u32> {
    if text.is_empty() || text.len() > 4 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn local_display(word: &str) -> Option<u32> {
    let word = word.strip_prefix("unix").unwrap_or(word);
    super::local_display_number(word)
}

fn is_identifier_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=')
        .is_some_and(|(name, _)| !name.is_empty() && name.chars().all(is_identifier_char))
}

fn pinned_value(value: &str) -> Option<u32> {
    let value = value.trim_start_matches(['"', '\'']);
    let end = value
        .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '#' | ',' | ')'))
        .unwrap_or(value.len());
    local_display(&value[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action_for(
        recommendation: &Recommendation,
        configured: ConfiguredLoginDisplay<'_>,
    ) -> LoginDisplayAction {
        login_display_plan(recommendation, configured, None, None, SetGate::Allowed).action
    }

    fn found(display: u32, source: ConventionSource, path: &str) -> DisplayFinding {
        DisplayFinding {
            display,
            source,
            path: path.to_owned(),
        }
    }

    #[test]
    fn file_names_give_their_display() {
        assert_eq!(xorg_log_display("Xorg.100.log"), Some(100));
        assert_eq!(xorg_log_display("Xorg.100.log.old"), Some(100));
        assert_eq!(xorg_log_display("Xorg.0.log"), Some(0));
        assert_eq!(xorg_log_display("Xorg.log"), None);
        assert_eq!(xorg_log_display("Xorg.1a.log"), None);
        assert_eq!(xorg_log_display("Xorg.100.log.1"), None);
        assert_eq!(x_socket_display("X100"), Some(100));
        assert_eq!(x_socket_display("X"), None);
        assert_eq!(x_socket_display("Xfoo"), None);
        assert_eq!(x_lock_display(".X100-lock"), Some(100));
        assert_eq!(x_lock_display(".X100-lock~"), None);
        assert_eq!(x_lock_display(".X11-unix"), None);
    }

    #[test]
    fn a_fixed_x_server_display_is_read_from_commands_and_units() {
        let words = |s: &'static str| s.split_whitespace();
        assert_eq!(
            x_server_command_display(words("/usr/bin/Xvfb :99 -screen 0 1920x1080x24")),
            Some(99)
        );
        assert_eq!(
            x_server_command_display(words("-/usr/bin/Xorg :100 vt8 -nolisten tcp")),
            Some(100)
        );
        assert_eq!(
            x_server_command_display(words("env HOME=/root /usr/bin/Xvnc :5")),
            Some(5)
        );
        assert_eq!(
            x_server_command_display(words("/usr/libexec/Xorg -displayfd 3")),
            None
        );
        assert_eq!(
            x_server_command_display(words("/usr/bin/xterm -display :100")),
            None
        );
        assert_eq!(
            x_server_command_display(words("xvfb-run -n 120 app")),
            Some(120)
        );
        assert_eq!(
            x_server_command_display(words("xvfb-run --server-num=121 app")),
            Some(121)
        );
        assert_eq!(x_server_command_display(words("xvfb-run -a app")), None);
        let unit = "[Unit]\nDescription=Virtual X\n[Service]\nExecStart=/usr/bin/Xvfb :99 -ac\n";
        assert_eq!(unit_x_server_displays(unit), [99]);
        assert_eq!(
            cmdline_x_server_display(b"/usr/libexec/Xorg\0:100\0-auth\0/run/x\0"),
            Some(100)
        );
        assert_eq!(
            cmdline_x_server_display(b"/usr/bin/bash\0-c\0Xorg :100\0"),
            None
        );
    }

    #[test]
    fn display_manager_settings_are_read() {
        let lightdm = "[Seat:*]\n# minimum-display-number=5\nminimum-display-number=50\n\
                       xserver-command=X :60 -core\n";
        assert_eq!(lightdm_displays(lightdm), [50, 60]);
        assert!(gdm_xdmcp_enabled("[daemon]\n[xdmcp]\nEnable=true\n"));
        assert!(!gdm_xdmcp_enabled(
            "[xdmcp]\n#Enable=true\n[daemon]\nEnable=true\n"
        ));
    }

    #[test]
    fn only_a_local_pinned_display_counts() {
        let text = "\
            # DISPLAY=:7\n\
            DISPLAY=:100\n\
            export DISPLAY=\":101.0\"\n\
            export DISPLAY = ':102'\n\
            setenv DISPLAY :103\n\
            DISPLAY DEFAULT=:104 OVERRIDE=${DISPLAY}\n\
            env DISPLAY=unix:105 app\n\
            DISPLAY=localhost:10.0\n\
            DISPLAY=${DISPLAY:-:106}\n\
            XDISPLAY=:107\n\
            DISPLAY_NUM=:108\n\
            echo $DISPLAY\n\
            os.environ['DISPLAY']\n\
            DISPLAY=:109; export DISPLAY\n";
        assert_eq!(pinned_displays(text), [100, 101, 102, 103, 104, 105, 109]);
    }

    #[test]
    fn one_lasting_convention_is_recommended() {
        let findings = [
            found(100, ConventionSource::XServerLog, "/var/log/Xorg.100.log"),
            found(
                100,
                ConventionSource::EnvironmentFile,
                "/opt/vendor/cfg/env.cfg",
            ),
            found(100, ConventionSource::XServerLog, "/var/log/Xorg.100.log"),
            found(0, ConventionSource::XServerLog, "/var/log/Xorg.0.log"),
            found(1, ConventionSource::XSocket, "/tmp/.X11-unix/X1"),
            found(11, ConventionSource::XSocket, "/tmp/.X11-unix/X11"),
        ];
        let recommendation = recommend(&findings, &[11]);
        let Recommendation::Display { display, evidence } = &recommendation else {
            panic!("{recommendation:?}");
        };
        assert_eq!(display.number(), 100);
        assert_eq!(evidence.len(), 2, "duplicates are listed once");
        let action = action_for(&recommendation, ConfiguredLoginDisplay::Unset);
        assert_eq!(action, LoginDisplayAction::Set(*display));
        let lines = report_lines(&findings, &recommendation, action);
        assert!(lines[0].contains(":100 by convention"), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("/opt/vendor/cfg/env.cfg")));
        assert!(lines.iter().any(|l| l.contains("2 finding(s) below :10")));
        assert!(
            lines
                .last()
                .is_some_and(|l| l.contains("recorded :100 in /var/lib/arcen/login-display"))
        );
    }

    #[test]
    fn different_numbers_change_nothing_and_name_the_files() {
        let findings = [
            found(100, ConventionSource::XServerLog, "/var/log/Xorg.100.log"),
            found(
                101,
                ConventionSource::EnvironmentFile,
                "/etc/profile.d/site.sh",
            ),
        ];
        let recommendation = recommend(&findings, &[11]);
        assert_eq!(recommendation.token(), "conflict");
        let action = action_for(&recommendation, ConfiguredLoginDisplay::Unset);
        assert_eq!(action, LoginDisplayAction::WarnConflict);
        let lines = report_lines(&findings, &recommendation, action).join("\n");
        assert!(lines.contains("WARNING"));
        assert!(
            lines.contains("/var/log/Xorg.100.log") && lines.contains("/etc/profile.d/site.sh")
        );
        // A number in use now that disagrees is a conflict too.
        let in_use = [
            found(100, ConventionSource::XServerLog, "/var/log/Xorg.100.log"),
            found(20, ConventionSource::XSocket, "/tmp/.X11-unix/X20"),
        ];
        assert_eq!(recommend(&in_use, &[11]).token(), "conflict");
    }

    #[test]
    fn numbers_only_in_use_or_low_or_reserved_recommend_nothing() {
        let in_use = [
            found(100, ConventionSource::XSocket, "/tmp/.X11-unix/X100"),
            found(100, ConventionSource::XLock, "/tmp/.X100-lock"),
            found(100, ConventionSource::RunningXServer, "/proc/42/cmdline"),
        ];
        let recommendation = recommend(&in_use, &[11]);
        assert_eq!(
            recommendation,
            Recommendation::OnlyInUse {
                displays: vec![100]
            }
        );
        assert_eq!(
            action_for(&recommendation, ConfiguredLoginDisplay::Unset),
            LoginDisplayAction::Nothing
        );
        let low = [
            found(0, ConventionSource::XServerLog, "/var/log/Xorg.0.log"),
            found(1, ConventionSource::EnvironmentFile, "/etc/environment"),
            found(11, ConventionSource::XServerLog, "/var/log/Xorg.11.log"),
        ];
        assert_eq!(recommend(&low, &[11]), Recommendation::NoConvention);
        assert_eq!(recommend(&[], &[11]), Recommendation::NoConvention);
        // The Pier's own discovery server, running while an install probes.
        let discovery = [
            found(
                97,
                ConventionSource::RunningXServer,
                "/proc/42/cmdline (Xorg)",
            ),
            found(97, ConventionSource::XSocket, "/tmp/.X11-unix/X97"),
            found(97, ConventionSource::XLock, "/tmp/.X97-lock"),
            found(100, ConventionSource::XServerLog, "/var/log/Xorg.100.log"),
        ];
        assert_eq!(recommend(&discovery, &[11]).token(), "display");
    }

    #[test]
    fn a_configured_value_is_never_replaced() {
        let findings = [found(
            100,
            ConventionSource::XServerLog,
            "/var/log/Xorg.100.log",
        )];
        let recommendation = recommend(&findings, &[]);
        let configured = LoginDisplay::parse(":120").expect("valid");
        let action = action_for(&recommendation, ConfiguredLoginDisplay::Set(configured));
        assert_eq!(
            action,
            LoginDisplayAction::KeepConfigured {
                configured,
                recommended: LoginDisplay::new(100),
            }
        );
        let lines = report_lines(&findings, &recommendation, action);
        assert!(lines.last().is_some_and(
            |l| l.contains("\":120\" in /etc/arcen/pier.json is kept") && l.contains(":100")
        ));
        assert_eq!(
            action_for(&recommendation, ConfiguredLoginDisplay::Invalid("100")),
            LoginDisplayAction::KeepInvalid
        );
    }

    fn convention_100() -> (Recommendation, LoginDisplay) {
        let findings = [found(
            100,
            ConventionSource::XServerLog,
            "/var/log/Xorg.100.log",
        )];
        (
            recommend(&findings, &[]),
            LoginDisplay::new(100).expect("valid"),
        )
    }

    #[test]
    fn the_convention_is_recorded_outside_pier_json_and_an_upgrade_keeps_it() {
        let (recommendation, d100) = convention_100();
        let first = login_display_plan(
            &recommendation,
            ConfiguredLoginDisplay::Unset,
            None,
            None,
            SetGate::Allowed,
        );
        assert_eq!(first.action, LoginDisplayAction::Set(d100));
        let RecordChange::Write(record) = first.record else {
            panic!("{first:?}");
        };
        assert_eq!(record, InstallerLoginDisplay::Detected(d100));
        // The record is what the Pier reads back.
        let text = record.render();
        assert_eq!(InstallerLoginDisplay::parse(&text), Some(record));
        // The next install keeps it, even when the host now shows another
        // number or none.
        for later in [
            recommendation.clone(),
            Recommendation::NoConvention,
            recommend(
                &[found(
                    120,
                    ConventionSource::XServerLog,
                    "/var/log/Xorg.120.log",
                )],
                &[],
            ),
        ] {
            let plan = login_display_plan(
                &later,
                ConfiguredLoginDisplay::Unset,
                Some(record),
                None,
                SetGate::Allowed,
            );
            assert_eq!(plan.record, RecordChange::Keep, "{later:?}");
            assert_eq!(plan.action.token(), "keep_detected");
        }
        // A Wayland host or an incomplete probe records nothing.
        let held = login_display_plan(
            &recommendation,
            ConfiguredLoginDisplay::Unset,
            None,
            None,
            SetGate::WaylandHost,
        );
        assert_eq!(
            held,
            LoginDisplayPlan {
                action: LoginDisplayAction::HeldBack(d100, SetGate::WaylandHost),
                record: RecordChange::Keep,
            }
        );
    }

    #[test]
    fn the_administrators_value_comes_first_and_a_decline_stays_until_taken_back() {
        let (recommendation, d100) = convention_100();
        let d120 = LoginDisplay::new(120).expect("valid");
        let detected = Some(InstallerLoginDisplay::Detected(d100));
        let declined = Some(InstallerLoginDisplay::Declined);
        // pier.json first, whatever the record says.
        for record in [None, detected, declined] {
            assert_eq!(
                effective_login_display(Some(d120), record),
                EffectiveLoginDisplay {
                    display: Some(d120),
                    source: LoginDisplaySource::Configured,
                }
            );
        }
        assert_eq!(
            effective_login_display(None, detected),
            EffectiveLoginDisplay {
                display: Some(d100),
                source: LoginDisplaySource::Installer,
            }
        );
        assert_eq!(
            effective_login_display(None, declined).source,
            LoginDisplaySource::Declined
        );
        assert_eq!(effective_login_display(None, None).display, None);
        assert!(
            effective_login_display(None, detected)
                .summary()
                .contains(INSTALLER_RECORD_PATH)
        );
        // Declining replaces a detected display, and is remembered.
        let decline = login_display_plan(
            &recommendation,
            ConfiguredLoginDisplay::Unset,
            detected,
            Some(ConventionChoice::Decline),
            SetGate::Allowed,
        );
        assert_eq!(
            decline,
            LoginDisplayPlan {
                action: LoginDisplayAction::Decline,
                record: RecordChange::Write(InstallerLoginDisplay::Declined),
            }
        );
        let later = login_display_plan(
            &recommendation,
            ConfiguredLoginDisplay::Unset,
            declined,
            None,
            SetGate::Allowed,
        );
        assert_eq!(
            later,
            LoginDisplayPlan {
                action: LoginDisplayAction::KeepDeclined {
                    recommended: Some(d100)
                },
                record: RecordChange::Keep,
            }
        );
        // Taken back: the convention is recorded again.
        let used = login_display_plan(
            &recommendation,
            ConfiguredLoginDisplay::Unset,
            declined,
            Some(ConventionChoice::Use),
            SetGate::Allowed,
        );
        assert_eq!(
            used.record,
            RecordChange::Write(InstallerLoginDisplay::Detected(d100))
        );
        // Taken back with nothing to record: the decline is removed.
        let removed = login_display_plan(
            &Recommendation::NoConvention,
            ConfiguredLoginDisplay::Unset,
            declined,
            Some(ConventionChoice::Use),
            SetGate::Allowed,
        );
        assert_eq!(removed.record, RecordChange::Remove);
        assert_eq!(removed.action, LoginDisplayAction::Nothing);
    }

    #[test]
    fn a_record_is_read_only_when_it_names_one_display_or_a_decline() {
        let d100 = LoginDisplay::new(100).expect("valid");
        assert_eq!(
            InstallerLoginDisplay::parse("login_display=:100\n"),
            Some(InstallerLoginDisplay::Detected(d100))
        );
        assert_eq!(
            InstallerLoginDisplay::parse(&InstallerLoginDisplay::Declined.render()),
            Some(InstallerLoginDisplay::Declined)
        );
        for bad in [
            "",
            "# only a comment\n",
            "login_display=:0\n",
            "login_display=100\n",
            "login_display=:100\nlogin_display=:101\n",
            "display=:100\nprior=absent\n",
            "login_display=:100\nother=1\n",
        ] {
            assert_eq!(InstallerLoginDisplay::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_preview_value_moves_out_of_pier_json_unless_the_administrator_changed_it() {
        let d100 = LoginDisplay::new(100).expect("valid");
        let d120 = LoginDisplay::new(120).expect("valid");
        assert_eq!(
            preview_migration(d100, ConfiguredLoginDisplay::Set(d100)),
            PreviewMigration::MoveToRecord(d100)
        );
        assert_eq!(
            preview_migration(d100, ConfiguredLoginDisplay::Unset),
            PreviewMigration::Declined
        );
        assert_eq!(
            preview_migration(d100, ConfiguredLoginDisplay::Set(d120)),
            PreviewMigration::Leave
        );
        assert_eq!(
            preview_migration(d100, ConfiguredLoginDisplay::Invalid("100")),
            PreviewMigration::Leave
        );
    }
}
