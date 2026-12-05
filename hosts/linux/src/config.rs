// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Persisted Linux Pier configuration.

use std::path::{Path, PathBuf};

use arcen_session::pier_config::PierConfig;
use serde::Deserialize;

pub type PierFileConfig = PierConfig<LinuxPlatformConfig>;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinuxPlatformConfig {
    pub auth: LinuxAuthConfig,
    pub capture: LinuxCaptureConfig,
    pub session: LinuxSessionConfig,
    pub input: LinuxInputConfig,
    pub audio: LinuxAudioBackendConfig,
    pub logging: LinuxLoggingConfig,
    pub deskside: crate::deskside::LinuxDesksideConfig,
    pub multi_monitor: LinuxMultiMonitorFile,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinuxAuthConfig {
    pub mode: Option<String>,
    pub pam_service: Option<String>,
    /// Retired by SEC-001 and retained only so an existing `pier.json` still
    /// parses under `deny_unknown_fields`. A release build refuses to start if
    /// this is `true`; it is honoured only by an `insecure-lab-no-auth` build.
    pub unsafe_allow_remote_no_auth: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinuxCaptureConfig {
    pub monitor: Option<u32>,
    pub display: Option<String>,
    pub xauthority: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinuxSessionConfig {
    pub desktop: Option<String>,
    /// The desktop (an `/usr/share/xsessions` id) a remote-first sign-in
    /// starts for an account that never chose one; absent: the account's
    /// template value (ADR 0025).
    pub default_desktop: Option<String>,
    /// The configuration file of another remote-desktop product's agent:
    /// without `default_desktop`, accounts without a choice get the desktop
    /// that agent starts (ADR 0025 parity).
    pub default_desktop_from: Option<String>,
    /// The X display (`:N`) Arcen's own login sessions take when it is
    /// free, so site scripts that pin `DISPLAY` find the desktop (#581);
    /// absent: the lowest free number.
    pub login_display: Option<String>,
    pub display: Option<String>,
    pub gpu_head: Option<String>,
    pub xorg_bin: Option<String>,
    /// Whether headless Wayland sessions run the compositor's Xwayland for
    /// X11 applications: `auto` (default; where the qualification record
    /// proves it), `on` (required, or the Pier refuses to start) or `off`.
    pub wayland_x11_apps: Option<arcen_session::wayland_x11::X11AppsSetting>,
    pub xorg_config_template: Option<String>,
    pub runtime_root: Option<String>,
    pub agent_bin: Option<String>,
    pub launcher_bin: Option<String>,
    pub zoneinfo_root: Option<String>,
    pub disconnected_idle_timeout_secs: Option<u64>,
    /// `console` (default): join the user's console session (ADR 0025);
    /// `dedicated`: a private desktop per sign-in, for a host without a
    /// display manager.
    pub mode: Option<String>,
    /// Another product's desktop: `deck` (default) lays it out to the
    /// Deck's monitors on attach while that product has no client
    /// attached; `keep` never changes its layout (ADR 0025 §8).
    pub guest_layout: Option<arcen_session::console_session::guest_layout::GuestLayoutSetting>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinuxInputConfig {
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinuxAudioBackendConfig {
    pub capture_binary: Option<String>,
    pub user: Option<String>,
    pub pactl_binary: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinuxLoggingConfig {
    /// Earlier name of the common `logging.managed_log`; still read, and
    /// must agree with it when both are set.
    pub managed_log: Option<String>,
}

/// `platform.multi_monitor`: the NVIDIA head roster, which only the Linux
/// Pier has, and the earlier names of the common `multi_monitor` keys
/// (`advertise_enabled` is `multi_monitor.enabled`, `nvenc_session_limit`
/// is `multi_monitor.encoder_session_limit`), still read and required to
/// agree with them when both are set.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinuxMultiMonitorFile {
    pub advertise_enabled: Option<bool>,
    /// Ordered NVIDIA head tokens available to plan against, e.g.
    /// `["DFP-0", "DFP-1"]`. Empty (the default) means discover heads at
    /// service startup.
    pub heads: Vec<String>,
    pub nvenc_session_limit: Option<u8>,
    pub allow_software_fallback: Option<bool>,
}

impl LinuxMultiMonitorFile {
    /// The earlier keys, for the shared resolution.
    #[must_use]
    pub const fn legacy(&self) -> arcen_session::operator_policy::LegacyMultiMonitor {
        arcen_session::operator_policy::LegacyMultiMonitor {
            advertise_enabled: self.advertise_enabled,
            max_monitors: None,
            nvenc_session_limit: self.nvenc_session_limit,
            allow_software_fallback: self.allow_software_fallback,
        }
    }
}

/// The effective `multi_monitor_v1` operator gate: the shared
/// [`arcen_session::operator_policy::MultiMonitorPolicy`] plus the head
/// roster. Defaults to advertisement enabled with an empty `heads` roster:
/// the Linux Pier discovers NVIDIA heads automatically at service startup.
/// Empty `heads` means "discover"; non-empty `heads` is an administrator
/// override; `advertise_enabled: false` is the administrator off switch.
/// This gate is the sole production safety switch: the separate, hardcoded
/// `media::multi_capenc::MULTI_MONITOR_CARRIER_READY` gate is `true` now
/// that Carrier A is fully wired end to end (see `session::multi_monitor`),
/// so it no longer withholds anything on its own.
#[derive(Debug, Clone)]
pub struct LinuxMultiMonitorConfig {
    /// Advertisement switch. `false` is an explicit administrator off switch.
    pub advertise_enabled: bool,
    /// Ordered NVIDIA head tokens available to plan against, e.g.
    /// `["DFP-0", "DFP-1"]`. Empty (the default) means discover heads at
    /// service startup.
    pub heads: Vec<String>,
    /// Optional operator ceiling for simultaneous NVENC sessions on the
    /// configured GPU.
    pub nvenc_session_limit: Option<u8>,
    /// Whether monitors that explicitly permit 4:2:0 may use the software
    /// encoder when the NVENC ceiling is exhausted.
    pub allow_software_fallback: bool,
    /// Operator ceiling on the monitors offered (`multi_monitor.max_monitors`).
    pub max_monitors: Option<u8>,
    /// The GPU's own heads, set once at start from `heads` (configured, or
    /// found by the start-time NVIDIA discovery): the only names an X server
    /// Arcen creates for a joined console may use. A live console read
    /// replaces `heads` for one connection's offer, never these.
    pub gpu_heads: Vec<String>,
}

impl Default for LinuxMultiMonitorConfig {
    fn default() -> Self {
        Self {
            advertise_enabled: true,
            heads: Vec::new(),
            nvenc_session_limit: None,
            allow_software_fallback: false,
            max_monitors: None,
            gpu_heads: Vec::new(),
        }
    }
}

pub struct LoadedConfig {
    pub path: PathBuf,
    pub value: PierFileConfig,
}

pub fn load(explicit_path: Option<PathBuf>) -> Result<Option<LoadedConfig>, String> {
    let (path, required) = explicit_path.map_or_else(
        || (PathBuf::from("/etc/arcen/pier.json"), false),
        |path| (path, true),
    );
    if !path.exists() {
        return if required {
            Err(format!("Pier config does not exist: {}", path.display()))
        } else {
            Ok(None)
        };
    }
    let bytes = std::fs::read(&path)
        .map_err(|error| format!("read Pier config {}: {error}", path.display()))?;
    let mut value: PierFileConfig = serde_json::from_slice(&bytes).map_err(|error| {
        // Written before the log exists: the configuration names its level.
        if let Some(line) = arcen_observability::usb_forward::hid_devices_config_refused(&bytes) {
            eprintln!("{line}");
        }
        format!("parse Pier config {}: {error}", path.display())
    })?;
    value
        .capture
        .desktop_provider_for(arcen_session::desktop_provider::PierPlatform::Linux {
            // Only a Linux build with the `wayland-provider` feature carries
            // the headless Mutter session adapter.
            wayland_adapter_built: crate::session::wayland::WAYLAND_ADAPTER_BUILT,
        })
        .map_err(|error| format!("Pier config {}: {error}", path.display()))?;
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    resolve_optional_path(&mut value.tls.cert, base);
    resolve_optional_path(&mut value.tls.key, base);
    resolve_optional_path(&mut value.capture.binary, base);
    resolve_optional_path(&mut value.auth.disclaimer.directory, base);
    resolve_optional_path(&mut value.platform.capture.xauthority, base);
    resolve_optional_path(&mut value.platform.session.xorg_bin, base);
    resolve_optional_path(&mut value.platform.session.xorg_config_template, base);
    resolve_optional_path(&mut value.platform.session.runtime_root, base);
    resolve_optional_path(&mut value.platform.session.agent_bin, base);
    resolve_optional_path(&mut value.platform.session.launcher_bin, base);
    resolve_optional_path(&mut value.platform.session.zoneinfo_root, base);
    resolve_optional_path(&mut value.platform.audio.capture_binary, base);
    resolve_optional_path(&mut value.platform.audio.pactl_binary, base);
    // The earlier key, as before, relative to the configuration's
    // directory, now made absolute (`--config pier.json` gave a path
    // relative to wherever the Pier ran). The common `logging.managed_log`
    // is checked as written and placed by the shared rules.
    resolve_optional_path(
        &mut value.platform.logging.managed_log,
        &config_directory(&path),
    );
    resolve_optional_pathbuf(&mut value.platform.deskside.console_xauthority, base);
    for path in &mut value.platform.deskside.input_devices {
        if path.is_relative() {
            *path = base.join(&*path);
        }
    }
    Ok(Some(LoadedConfig { path, value }))
}

/// The absolute directory of the configuration file `path`, made absolute
/// lexically: `pier.json`, `./pier.json` and `../etc/pier.json` all work.
#[must_use]
pub fn config_directory(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    absolute
        .parent()
        .map_or_else(|| PathBuf::from("/"), Path::to_path_buf)
}

fn resolve_optional_pathbuf(value: &mut Option<PathBuf>, base: &Path) {
    if let Some(path) = value {
        if path.is_relative() {
            *path = base.join(&*path);
        }
    }
}

fn resolve_optional_path(value: &mut Option<String>, base: &Path) {
    let Some(raw) = value else {
        return;
    };
    let path = PathBuf::from(&*raw);
    if path.is_relative() {
        *raw = base.join(path).to_string_lossy().into_owned();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unknown_or_incomplete_policy() {
        for document in [
            r#"{"audio":{"enabled":true,"compressed":false},"platform":{}}"#,
            r#"{"microphone_input":{"enabled":false},"platform":{}}"#,
            r#"{"audio":{"enabled":true,"compressed":false},"microphone_input":{"enabled":false},"platform":{},"surprise":true}"#,
        ] {
            assert!(serde_json::from_str::<PierFileConfig>(document).is_err());
        }
    }

    #[test]
    fn parses_common_and_linux_sections() {
        let parsed: PierFileConfig = serde_json::from_str(
            r#"{
                "listen":{"host":"0.0.0.0","port":18444},
                "audio":{"enabled":true,"compressed":false},
                "microphone_input":{"enabled":false},
                "platform":{
                    "auth":{"mode":"pam","pam_service":"login"},
                    "capture":{"monitor":1,"display":":11"},
                    "audio":{"user":"session"}
                }
            }"#,
        )
        .expect("config");
        assert_eq!(parsed.listen.port, Some(18_444));
        assert!(!parsed.audio.compressed);
        assert_eq!(parsed.platform.auth.mode.as_deref(), Some("pam"));
        assert_eq!(parsed.platform.capture.display.as_deref(), Some(":11"));
    }

    #[test]
    fn wayland_provider_is_accepted_only_by_an_adapter_build() {
        let parsed: PierFileConfig = serde_json::from_str(
            r#"{
                "capture":{"provider":"wayland"},
                "audio":{"enabled":true,"compressed":false},
                "microphone_input":{"enabled":false},
                "platform":{}
            }"#,
        )
        .expect("config");
        let platform = arcen_session::desktop_provider::PierPlatform::Linux {
            wayland_adapter_built: crate::session::wayland::WAYLAND_ADAPTER_BUILT,
        };
        let validated = parsed.capture.desktop_provider_for(platform);
        if cfg!(all(target_os = "linux", feature = "wayland-provider")) {
            assert_eq!(
                validated,
                Ok(arcen_session::desktop_provider::ProviderPreference::Wayland)
            );
        } else {
            assert!(validated.is_err());
        }
    }

    #[test]
    fn packaged_template_matches_the_strict_schema() {
        let parsed: PierFileConfig =
            serde_json::from_str(include_str!("../../../packaging/linux/arcen-pier.json"))
                .expect("packaged config");
        assert_eq!(parsed.video.codec, None);
        assert_eq!(parsed.video.chroma, None);
        assert_eq!(parsed.video.bit_depth.as_deref(), Some("10"));
        assert_eq!(parsed.video.color_range.as_deref(), Some("full"));
        assert_eq!(parsed.video.encoder.as_deref(), Some("auto"));
        // Everything is on by default; the file is for turning things off.
        assert!(parsed.audio.enabled);
        assert!(parsed.audio.compressed);
        assert!(parsed.microphone_input.enabled);
        assert_eq!(parsed.redirection.timezone, Some(true));
    }
}
