// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Operator settings every Pier shares: the multi-monitor policy
//! (`multi_monitor`) and the log policy (`logging`).
//!
//! Each Pier still reads the keys it had under `platform` before these were
//! common. The rules are the same everywhere:
//!
//! - precedence: a command-line override, then the common key, then the
//!   earlier platform key, then the Pier's built-in default;
//! - a common key and its earlier platform key that are both set must agree;
//!   a contradiction is refused, never settled by picking one;
//! - `false` (an operator's off) is kept wherever it is written;
//! - a key the Pier cannot honour is refused when it is set, rather than
//!   accepted and ignored.
//!
//! "Enabled" here is what the operator permits. Whether a host can serve
//! several monitors is measured by the Pier's own adapter (its heads, its
//! virtual displays, its encoder), and a Pier offers multi-monitor only when
//! both hold.

use std::fmt;
use std::path::{Component, Path, PathBuf};

use arcen_telemetry::{
    DEFAULT_RETENTION_DAYS, DEFAULT_ROTATE_BYTES, FieldValue, MAX_FIELD_STRING_BYTES,
    MAX_ROTATE_BYTES, RetentionPolicy, StructuredFields,
};

use crate::desktop_provider::PierPlatform;
use crate::pier_config::{
    LoggingConfig, LoggingProfileError, MultiMonitorConfig, ResolvedLoggingProfile,
};

const MIB: u64 = 1024 * 1024;
/// Longest accepted `logging.managed_log`.
const MAX_LOG_PATH_BYTES: usize = 4096;

/// Where an effective setting came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingSource {
    /// A command-line override.
    CommandLine,
    /// The common key.
    Common,
    /// The Pier's earlier `platform` key.
    Legacy,
    /// The Pier's built-in default.
    Default,
}

impl SettingSource {
    /// Lower-case name for logs and reports.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::CommandLine => "command_line",
            Self::Common => "config",
            Self::Legacy => "legacy_platform_key",
            Self::Default => "default",
        }
    }
}

/// An effective value and where it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setting<T> {
    pub value: T,
    pub source: SettingSource,
}

impl<T> Setting<T> {
    const fn new(value: T, source: SettingSource) -> Self {
        Self { value, source }
    }
}

/// A common setting a Pier refuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperatorPolicyError {
    /// A common key and its earlier platform key disagree.
    Conflict {
        common: &'static str,
        legacy: &'static str,
        common_value: String,
        legacy_value: String,
    },
    /// A number outside the accepted range.
    OutOfRange {
        key: &'static str,
        value: u64,
        min: u64,
        max: u64,
    },
    /// A key this Pier cannot honour was set.
    Unsupported {
        key: &'static str,
        platform: &'static str,
        why: &'static str,
    },
    /// A path that is not an acceptable log file.
    InvalidPath {
        key: &'static str,
        path: String,
        why: &'static str,
    },
    /// The logging profile keys conflict.
    Logging(LoggingProfileError),
}

impl fmt::Display for OperatorPolicyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict {
                common,
                legacy,
                common_value,
                legacy_value,
            } => write!(
                formatter,
                "{common} is {common_value} but {legacy} is {legacy_value}; set one of them \
                 ({common} is the current key) or make them agree"
            ),
            Self::OutOfRange {
                key,
                value,
                min,
                max,
            } => write!(formatter, "{key} {value} is outside {min}..={max}"),
            Self::Unsupported { key, platform, why } => {
                write!(
                    formatter,
                    "{key} is not supported on the {platform} Pier: {why}"
                )
            }
            Self::InvalidPath { key, path, why } => write!(formatter, "{key} {path:?}: {why}"),
            Self::Logging(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for OperatorPolicyError {}

const fn platform_name(platform: PierPlatform) -> &'static str {
    match platform {
        PierPlatform::Linux { .. } => "Linux",
        PierPlatform::Windows => "Windows",
        PierPlatform::Macos => "macOS",
    }
}

/// Merges a common key and its earlier platform key.
fn merge<T: Copy + PartialEq + fmt::Debug>(
    common: Option<T>,
    legacy: Option<T>,
    keys: (&'static str, &'static str),
    legacy_keys: &mut Vec<&'static str>,
) -> Result<Option<Setting<T>>, OperatorPolicyError> {
    if legacy.is_some() {
        legacy_keys.push(keys.1);
    }
    match (common, legacy) {
        (Some(common_value), Some(legacy_value)) if common_value != legacy_value => {
            Err(OperatorPolicyError::Conflict {
                common: keys.0,
                legacy: keys.1,
                common_value: format!("{common_value:?}"),
                legacy_value: format!("{legacy_value:?}"),
            })
        }
        (Some(value), _) => Ok(Some(Setting::new(value, SettingSource::Common))),
        (None, Some(value)) => Ok(Some(Setting::new(value, SettingSource::Legacy))),
        (None, None) => Ok(None),
    }
}

/// The earlier `platform.multi_monitor` keys a Pier still reads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LegacyMultiMonitor {
    /// `platform.multi_monitor.advertise_enabled` (every Pier).
    pub advertise_enabled: Option<bool>,
    /// `platform.multi_monitor.max_monitors` (Windows, macOS).
    pub max_monitors: Option<u8>,
    /// `platform.multi_monitor.nvenc_session_limit` (Linux, Windows).
    pub nvenc_session_limit: Option<u8>,
    /// `platform.multi_monitor.allow_software_fallback` (Linux, Windows).
    pub allow_software_fallback: Option<bool>,
}

/// What a Pier's multi-monitor adapter honours, and its built-in defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MultiMonitorSupport {
    /// Whether multi-monitor is permitted when nothing says otherwise.
    pub enabled_by_default: bool,
    /// Whether an encoder session ceiling applies (NVENC Piers).
    pub encoder_session_limit: bool,
    /// The software-fallback default where the Pier has a software
    /// multi-monitor encoder; `None` where it has none.
    pub software_fallback_default: Option<bool>,
    /// Whether the Pier's earlier `platform.multi_monitor.max_monitors` was
    /// never range-checked, so its out-of-range values keep their earlier
    /// meaning: 0 withholds the offer, a larger value is capped at the
    /// protocol limit (the shared offer rule did both). Only the common key
    /// refuses them.
    pub earlier_ceiling_unchecked: bool,
}

impl MultiMonitorSupport {
    /// The adapter facts of each Pier.
    ///
    /// The macOS Pier (a preview) serves session-owned virtual displays
    /// encoded by `VideoToolbox`: it has no encoder session ceiling and no
    /// software multi-monitor encoder, and stays off until enabled. The
    /// Windows Pier falls back to `OpenH264` for 4:2:0 monitors by default;
    /// the Linux Pier only when the operator allows it.
    #[must_use]
    pub const fn for_platform(platform: PierPlatform) -> Self {
        match platform {
            PierPlatform::Linux { .. } => Self {
                enabled_by_default: true,
                encoder_session_limit: true,
                software_fallback_default: Some(false),
                earlier_ceiling_unchecked: false,
            },
            PierPlatform::Windows => Self {
                enabled_by_default: true,
                encoder_session_limit: true,
                software_fallback_default: Some(true),
                earlier_ceiling_unchecked: false,
            },
            PierPlatform::Macos => Self {
                enabled_by_default: false,
                encoder_session_limit: false,
                software_fallback_default: None,
                earlier_ceiling_unchecked: true,
            },
        }
    }
}

/// The effective multi-monitor policy of a Pier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiMonitorPolicy {
    /// What the operator permits; the adapter still proves the host.
    pub enabled: Setting<bool>,
    /// Ceiling on the monitors offered; `None`: the host's own limit;
    /// `Some(0)`: no offer (only an earlier key read as before).
    pub max_monitors: Setting<Option<u8>>,
    /// An earlier `platform.multi_monitor.max_monitors` outside 1 through
    /// the protocol limit, read as the Pier read it before
    /// ([`MultiMonitorSupport::earlier_ceiling_unchecked`]).
    pub max_monitors_as_written: Option<u8>,
    /// Ceiling on hardware encoder sessions; `None`: measured.
    pub encoder_session_limit: Setting<Option<u8>>,
    /// Whether 4:2:0 monitors may fall back to the software encoder.
    pub allow_software_fallback: Setting<bool>,
    /// Earlier platform keys present in the configuration.
    pub legacy_keys: Vec<&'static str>,
    /// Out-of-range ceilings set aside because multi-monitor is off; refused
    /// if a command line turns it on.
    pub ignored_while_off: Vec<OperatorPolicyError>,
    /// What this Pier's adapter supports.
    pub support: MultiMonitorSupport,
}

impl MultiMonitorPolicy {
    /// The policy of a Pier with no `multi_monitor` configuration.
    #[must_use]
    pub const fn defaults(platform: PierPlatform) -> Self {
        let support = MultiMonitorSupport::for_platform(platform);
        Self {
            enabled: Setting::new(support.enabled_by_default, SettingSource::Default),
            max_monitors: Setting::new(None, SettingSource::Default),
            max_monitors_as_written: None,
            encoder_session_limit: Setting::new(None, SettingSource::Default),
            allow_software_fallback: Setting::new(
                matches!(support.software_fallback_default, Some(true)),
                SettingSource::Default,
            ),
            legacy_keys: Vec::new(),
            ignored_while_off: Vec::new(),
            support,
        }
    }

    /// Applies a command-line on/off override.
    ///
    /// # Errors
    ///
    /// Turning multi-monitor on while the configuration holds a ceiling that
    /// was set aside only because it was off (out of range): the operator's
    /// limit is refused, not dropped.
    pub fn with_command_line(mut self, enabled: Option<bool>) -> Result<Self, OperatorPolicyError> {
        if let Some(value) = enabled {
            if value {
                if let Some(error) = self.ignored_while_off.first() {
                    return Err(error.clone());
                }
            }
            self.enabled = Setting::new(value, SettingSource::CommandLine);
        }
        Ok(self)
    }

    /// One line for the startup log: each value and its source. A key this
    /// Pier refuses reads `unsupported`.
    #[must_use]
    pub fn summary(&self) -> String {
        let max_monitors = match (self.max_monitors.value, self.max_monitors_as_written) {
            (None, _) => format!("host_limit ({})", self.max_monitors.source.token()),
            (Some(0), _) => format!("0 ({}, no offer)", self.max_monitors.source.token()),
            (Some(value), Some(written)) => format!(
                "{value} ({}, capped from {written})",
                self.max_monitors.source.token()
            ),
            (Some(value), None) => format!("{value} ({})", self.max_monitors.source.token()),
        };
        let encoder_session_limit = if self.support.encoder_session_limit {
            self.encoder_session_limit.value.map_or_else(
                || format!("measured ({})", self.encoder_session_limit.source.token()),
                |value| format!("{value} ({})", self.encoder_session_limit.source.token()),
            )
        } else {
            "unsupported".to_owned()
        };
        let allow_software_fallback = if self.support.software_fallback_default.is_some() {
            format!(
                "{} ({})",
                self.allow_software_fallback.value,
                self.allow_software_fallback.source.token()
            )
        } else {
            "unsupported".to_owned()
        };
        format!(
            "multi_monitor.enabled={} ({}), max_monitors={max_monitors}, \
             encoder_session_limit={encoder_session_limit}, \
             allow_software_fallback={allow_software_fallback}",
            self.enabled.value,
            self.enabled.source.token(),
        )
    }

    /// Warnings for an earlier key that is read as the Pier read it before
    /// but that its common key would refuse.
    #[must_use]
    pub fn earlier_key_notices(&self) -> Vec<String> {
        self.max_monitors_as_written
            .map(|written| match self.max_monitors.value {
                Some(0) => "platform.multi_monitor.max_monitors is 0: multi-monitor is not \
                            offered, as before; the common multi_monitor.max_monitors refuses 0 \
                            (set multi_monitor.enabled to false instead)"
                    .to_owned(),
                value => format!(
                    "platform.multi_monitor.max_monitors is {written}: capped at {}, as before; \
                     the common multi_monitor.max_monitors refuses values above it",
                    value.unwrap_or(written)
                ),
            })
            .into_iter()
            .collect()
    }
}

/// Resolves the common `multi_monitor` keys with a Pier's earlier platform
/// keys. `monitor_limit` is the protocol's monitor limit.
///
/// # Errors
///
/// A conflict between a common key and its platform key, a value out of
/// range, or a key the Pier cannot honour.
pub fn resolve_multi_monitor(
    platform: PierPlatform,
    common: &MultiMonitorConfig,
    legacy: &LegacyMultiMonitor,
    monitor_limit: u8,
) -> Result<MultiMonitorPolicy, OperatorPolicyError> {
    let support = MultiMonitorSupport::for_platform(platform);
    let mut legacy_keys = Vec::new();
    let enabled = merge(
        common.enabled,
        legacy.advertise_enabled,
        (
            "multi_monitor.enabled",
            "platform.multi_monitor.advertise_enabled",
        ),
        &mut legacy_keys,
    )?
    .unwrap_or(Setting::new(
        support.enabled_by_default,
        SettingSource::Default,
    ));
    let max_monitors = merge(
        common.max_monitors,
        legacy.max_monitors,
        (
            "multi_monitor.max_monitors",
            "platform.multi_monitor.max_monitors",
        ),
        &mut legacy_keys,
    )?;
    // An earlier key this Pier never range-checked keeps its earlier
    // meaning; only the common key refuses such a value.
    let mut max_monitors_as_written = None;
    let max_monitors = max_monitors.map(|setting| {
        let out_of_range = setting.value == 0 || setting.value > monitor_limit;
        if support.earlier_ceiling_unchecked
            && setting.source == SettingSource::Legacy
            && out_of_range
        {
            max_monitors_as_written = Some(setting.value);
            Setting::new(setting.value.min(monitor_limit), setting.source)
        } else {
            setting
        }
    });
    // A ceiling out of range is refused while multi-monitor is on. While it
    // is off, earlier releases did not check it, so it is set aside instead
    // and an operator's off keeps loading; it is refused again if a command
    // line turns multi-monitor on ([`MultiMonitorPolicy::with_command_line`]),
    // so an operator's limit never silently vanishes.
    let mut ignored_while_off = Vec::new();
    let max_monitors = checked_ceiling(
        max_monitors,
        (
            "multi_monitor.max_monitors",
            "platform.multi_monitor.max_monitors",
        ),
        max_monitors.is_none_or(|setting| {
            (setting.value != 0 || max_monitors_as_written.is_some())
                && setting.value <= monitor_limit
        }),
        u64::from(monitor_limit),
        enabled.value,
        &mut ignored_while_off,
    )?;
    let encoder_session_limit = merge(
        common.encoder_session_limit,
        legacy.nvenc_session_limit,
        (
            "multi_monitor.encoder_session_limit",
            "platform.multi_monitor.nvenc_session_limit",
        ),
        &mut legacy_keys,
    )?;
    if encoder_session_limit.is_some() && !support.encoder_session_limit {
        return Err(OperatorPolicyError::Unsupported {
            key: "multi_monitor.encoder_session_limit",
            platform: platform_name(platform),
            why: "its encoder has no session ceiling to set",
        });
    }
    let encoder_session_limit = checked_ceiling(
        encoder_session_limit,
        (
            "multi_monitor.encoder_session_limit",
            "platform.multi_monitor.nvenc_session_limit",
        ),
        encoder_session_limit.is_none_or(|setting| setting.value != 0),
        u64::from(u8::MAX),
        enabled.value,
        &mut ignored_while_off,
    )?;
    let allow_software_fallback =
        software_fallback(platform, support, *common, *legacy, &mut legacy_keys)?;
    Ok(MultiMonitorPolicy {
        enabled,
        max_monitors: max_monitors.map_or(Setting::new(None, SettingSource::Default), |setting| {
            Setting::new(Some(setting.value), setting.source)
        }),
        max_monitors_as_written,
        encoder_session_limit: encoder_session_limit
            .map_or(Setting::new(None, SettingSource::Default), |setting| {
                Setting::new(Some(setting.value), setting.source)
            }),
        allow_software_fallback,
        legacy_keys,
        ignored_while_off,
        support,
    })
}

/// A ceiling that is in range (`valid`) is kept. One out of range is
/// refused while multi-monitor is `enabled`; while it is off it goes to
/// `ignored_while_off` instead.
fn checked_ceiling(
    setting: Option<Setting<u8>>,
    keys: (&'static str, &'static str),
    valid: bool,
    max: u64,
    enabled: bool,
    ignored_while_off: &mut Vec<OperatorPolicyError>,
) -> Result<Option<Setting<u8>>, OperatorPolicyError> {
    let Some(setting) = setting else {
        return Ok(None);
    };
    if valid {
        return Ok(Some(setting));
    }
    let error = OperatorPolicyError::OutOfRange {
        key: if setting.source == SettingSource::Common {
            keys.0
        } else {
            keys.1
        },
        value: u64::from(setting.value),
        min: 1,
        max,
    };
    if enabled {
        Err(error)
    } else {
        ignored_while_off.push(error);
        Ok(None)
    }
}

/// `multi_monitor.allow_software_fallback`: a Pier without a software
/// multi-monitor encoder accepts only "no".
fn software_fallback(
    platform: PierPlatform,
    support: MultiMonitorSupport,
    common: MultiMonitorConfig,
    legacy: LegacyMultiMonitor,
    legacy_keys: &mut Vec<&'static str>,
) -> Result<Setting<bool>, OperatorPolicyError> {
    let fallback = merge(
        common.allow_software_fallback,
        legacy.allow_software_fallback,
        (
            "multi_monitor.allow_software_fallback",
            "platform.multi_monitor.allow_software_fallback",
        ),
        legacy_keys,
    )?;
    match (support.software_fallback_default, fallback) {
        (None, Some(Setting { value: true, .. })) => Err(OperatorPolicyError::Unsupported {
            key: "multi_monitor.allow_software_fallback",
            platform: platform_name(platform),
            why: "it has no software multi-monitor encoder",
        }),
        (_, Some(setting)) => Ok(setting),
        (default, None) => Ok(Setting::new(
            default.unwrap_or(false),
            SettingSource::Default,
        )),
    }
}

/// The earlier `platform.logging` keys a Pier still reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyLogging {
    /// `platform.logging.rotate_mb` (Windows).
    pub rotate_mb: Option<u64>,
    /// `platform.logging.managed_log` (Linux), already resolved against the
    /// configuration's directory.
    pub managed_log: Option<String>,
}

/// What a Pier's log sink honours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogSinkSupport {
    /// Whether the operator chooses the canonical log file. The Linux Pier
    /// writes where it is told; the Windows Pier keeps its logs under
    /// `%ProgramData%\Arcen\logs`, whose ACLs the installer owns, and the
    /// macOS Pier under `/Library/Logs/Arcen/Pier`.
    pub managed_log_path: bool,
    /// Whether the Pier rotates its log at `logging.rotate_mb` and deletes
    /// rotated files after `logging.retention_days`. The macOS Pier's
    /// service and agents append to the same file, and newsyslog rotates
    /// it (20 MiB, five files kept) until they can reopen it together.
    pub rotation_and_retention: bool,
}

impl LogSinkSupport {
    /// The sink facts of each Pier.
    #[must_use]
    pub const fn for_platform(platform: PierPlatform) -> Self {
        Self {
            managed_log_path: matches!(platform, PierPlatform::Linux { .. }),
            rotation_and_retention: !matches!(platform, PierPlatform::Macos),
        }
    }
}

/// The effective log policy of a Pier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogPolicy {
    /// The operational profile and its source.
    pub profile: ResolvedLoggingProfile,
    /// Rotation and retention, retention within the supported range.
    pub retention: RetentionPolicy,
    /// Where the rotation size came from.
    pub rotate_source: SettingSource,
    /// Where the retention came from.
    pub retention_source: SettingSource,
    /// The configured retention, when it was outside the supported range.
    pub retention_clamped_from: Option<u16>,
    /// The canonical log file, where the operator chose one.
    pub managed_log: Setting<Option<PathBuf>>,
    /// Earlier platform keys present in the configuration.
    pub legacy_keys: Vec<&'static str>,
    /// What this Pier's sink enforces.
    pub support: LogSinkSupport,
}

impl LogPolicy {
    /// The policy of a Pier with no `logging` configuration.
    #[must_use]
    pub fn defaults(platform: PierPlatform) -> Self {
        Self {
            profile: ResolvedLoggingProfile {
                profile: arcen_telemetry::OperationalProfile::Critical,
                source: crate::pier_config::LoggingProfileSource::ProductionDefault,
            },
            retention: RetentionPolicy::default(),
            rotate_source: SettingSource::Default,
            retention_source: SettingSource::Default,
            retention_clamped_from: None,
            managed_log: Setting::new(None, SettingSource::Default),
            legacy_keys: Vec::new(),
            support: LogSinkSupport::for_platform(platform),
        }
    }

    /// One line for the startup log: each value and its source.
    #[must_use]
    pub fn summary(&self) -> String {
        let rotation = if self.support.rotation_and_retention {
            format!(
                "rotate_mb={} ({}), retention_days={} ({}{})",
                self.retention.rotate_bytes() / MIB,
                self.rotate_source.token(),
                self.retention.retention_days(),
                self.retention_source.token(),
                self.retention_clamped_from
                    .map_or_else(String::new, |value| format!(", clamped from {value}")),
            )
        } else {
            format!(
                "rotate_mb=unsupported (newsyslog rotates), retention_days={} ({}, not enforced on this Pier)",
                self.retention.retention_days(),
                self.retention_source.token(),
            )
        };
        let managed_log = if self.support.managed_log_path {
            format!(
                "{} ({})",
                self.managed_log
                    .value
                    .as_ref()
                    .map_or_else(|| "native".to_owned(), |path| path.display().to_string()),
                self.managed_log.source.token(),
            )
        } else {
            "unsupported".to_owned()
        };
        format!(
            "logging.level={} ({:?}), {rotation}, managed_log={managed_log}",
            self.profile.profile.as_str(),
            self.profile.source,
        )
    }
}

/// The effective settings as the optional `multi_monitor` and `log_policy`
/// fields of `EFFECTIVE_PROFILE`, which every Pier writes at start at every
/// logging level, so a level-0 log still says what took effect and where
/// each value came from. A summary longer than a field may hold is cut at a
/// character boundary; one a field cannot hold at all (a control character
/// in a log path) is left out.
#[must_use]
pub fn effective_settings_fields(
    multi_monitor: &MultiMonitorPolicy,
    logging: &LogPolicy,
) -> StructuredFields {
    let mut fields = StructuredFields::default();
    for (name, summary) in [
        ("multi_monitor", multi_monitor.summary()),
        ("log_policy", logging.summary()),
    ] {
        let mut end = summary.len().min(MAX_FIELD_STRING_BYTES);
        while !summary.is_char_boundary(end) {
            end -= 1;
        }
        let _ = fields.insert(name, FieldValue::String(summary[..end].to_owned()));
    }
    fields
}

/// Checks the value an operator wrote for `logging.managed_log`: a file
/// name, no `.` or `..` component, bounded, printable. A relative value is
/// allowed; [`resolve_logging`] places it in the configuration's directory.
/// Only the written value is checked, never the directory it is joined to.
///
/// # Errors
///
/// The reason the value is refused.
pub fn validate_log_path(key: &'static str, path: &str) -> Result<PathBuf, OperatorPolicyError> {
    let refuse = |why| OperatorPolicyError::InvalidPath {
        key,
        path: path.to_owned(),
        why,
    };
    if path.is_empty() || path.len() > MAX_LOG_PATH_BYTES {
        return Err(refuse("must be between 1 and 4096 bytes"));
    }
    if path.chars().any(char::is_control) {
        return Err(refuse("must not contain control characters"));
    }
    let candidate = Path::new(path);
    if candidate
        .components()
        .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Err(refuse("must not contain `.` or `..` components"));
    }
    if path.ends_with('/') || path.ends_with('\\') || candidate.file_name().is_none() {
        return Err(refuse("must name a file, not a directory"));
    }
    Ok(candidate.to_path_buf())
}

/// `logging.managed_log` (checked as written, placed in the
/// configuration's directory when relative) or the earlier
/// `platform.logging.managed_log` (as resolved before).
fn resolve_managed_log(
    platform: PierPlatform,
    support: LogSinkSupport,
    common: &LoggingConfig,
    legacy: &LegacyLogging,
    config_directory: Option<&Path>,
    legacy_keys: &mut Vec<&'static str>,
) -> Result<Setting<Option<PathBuf>>, OperatorPolicyError> {
    if legacy.managed_log.is_some() {
        legacy_keys.push("platform.logging.managed_log");
    }
    if (common.managed_log.is_some() || legacy.managed_log.is_some()) && !support.managed_log_path {
        return Err(OperatorPolicyError::Unsupported {
            key: "logging.managed_log",
            platform: platform_name(platform),
            why: "its logs stay in the platform's own log directory",
        });
    }
    let common_log = common
        .managed_log
        .as_deref()
        .map(|raw| {
            let written = validate_log_path("logging.managed_log", raw)?;
            if written.is_absolute() {
                return Ok(written);
            }
            config_directory
                .map(|directory| directory.join(&written))
                .ok_or(OperatorPolicyError::InvalidPath {
                    key: "logging.managed_log",
                    path: raw.to_owned(),
                    why: "a relative path needs a configuration file to be relative to",
                })
        })
        .transpose()?;
    // The earlier key keeps its earlier meaning: any path, already placed
    // in the configuration's directory when relative.
    let legacy_log = legacy.managed_log.as_deref().map(PathBuf::from);
    Ok(match (common_log, legacy_log) {
        (Some(common_path), Some(legacy_path)) if common_path != legacy_path => {
            return Err(OperatorPolicyError::Conflict {
                common: "logging.managed_log",
                legacy: "platform.logging.managed_log",
                common_value: format!("{:?}", common_path.display().to_string()),
                legacy_value: format!("{:?}", legacy_path.display().to_string()),
            });
        }
        (Some(path), _) => Setting::new(Some(path), SettingSource::Common),
        (None, Some(path)) => Setting::new(Some(path), SettingSource::Legacy),
        (None, None) => Setting::new(None, SettingSource::Default),
    })
}

/// Resolves the common `logging` keys with a Pier's earlier platform keys.
///
/// # Errors
///
/// A conflict between a common key and its platform key, a value out of
/// range, an unacceptable path, or a key the Pier cannot honour.
///
/// `config_directory` is the absolute directory of the configuration file;
/// a relative `logging.managed_log` is placed there. The earlier
/// `platform.logging.managed_log` arrives already resolved, as before.
pub fn resolve_logging(
    platform: PierPlatform,
    common: &LoggingConfig,
    legacy: &LegacyLogging,
    config_directory: Option<&Path>,
) -> Result<LogPolicy, OperatorPolicyError> {
    let support = LogSinkSupport::for_platform(platform);
    let profile = common
        .resolved_profile()
        .map_err(OperatorPolicyError::Logging)?;
    let mut legacy_keys = Vec::new();
    let max_mb = MAX_ROTATE_BYTES / MIB;
    let rotate = merge(
        common.rotate_mb,
        legacy.rotate_mb,
        ("logging.rotate_mb", "platform.logging.rotate_mb"),
        &mut legacy_keys,
    )?;
    let (rotate_bytes, rotate_source) = match rotate {
        Some(_) if !support.rotation_and_retention => {
            return Err(OperatorPolicyError::Unsupported {
                key: "logging.rotate_mb",
                platform: platform_name(platform),
                why: "newsyslog rotates its log (packaging/macos/pier/newsyslog.conf)",
            });
        }
        Some(Setting { value, source }) => {
            if value == 0 || value > max_mb {
                return Err(OperatorPolicyError::OutOfRange {
                    key: if source == SettingSource::Common {
                        "logging.rotate_mb"
                    } else {
                        "platform.logging.rotate_mb"
                    },
                    value,
                    min: 1,
                    max: max_mb,
                });
            }
            (value * MIB, source)
        }
        None => (DEFAULT_ROTATE_BYTES, SettingSource::Default),
    };
    let (retention_days, retention_source) = common
        .retention_days
        .map_or((DEFAULT_RETENTION_DAYS, SettingSource::Default), |days| {
            (days, SettingSource::Common)
        });
    let retention = RetentionPolicy::new(rotate_bytes, retention_days).map_err(|_| {
        OperatorPolicyError::OutOfRange {
            key: "logging.rotate_mb",
            value: rotate_bytes / MIB,
            min: 1,
            max: max_mb,
        }
    })?;
    let managed_log = resolve_managed_log(
        platform,
        support,
        common,
        legacy,
        config_directory,
        &mut legacy_keys,
    )?;
    Ok(LogPolicy {
        profile,
        retention,
        rotate_source,
        retention_source,
        retention_clamped_from: (retention.retention_days() != retention_days)
            .then_some(retention_days),
        managed_log,
        legacy_keys,
        support,
    })
}

#[cfg(test)]
mod tests;
