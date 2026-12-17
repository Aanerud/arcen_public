// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Persisted Linux Pier configuration.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::PierConfig;
use crate::console_session::guest_layout::GuestLayoutSetting;
use crate::deskside::DesksidePolicy;
use crate::operator_policy::LegacyMultiMonitor;
use crate::wayland_x11::X11AppsSetting;

const MAX_INPUT_PINS: usize = 32;
/// Maximum number of physical output pins in a deskside configuration or journal.
pub const MAX_OUTPUT_PINS: usize = 16;
/// Length of a lowercase hexadecimal SHA-256 digest.
pub const HASH_HEX_BYTES: usize = 64;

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
    pub deskside: LinuxDesksideConfig,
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
    pub wayland_x11_apps: Option<X11AppsSetting>,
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
    pub guest_layout: Option<GuestLayoutSetting>,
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
    pub const fn legacy(&self) -> LegacyMultiMonitor {
        LegacyMultiMonitor {
            advertise_enabled: self.advertise_enabled,
            max_monitors: None,
            nvenc_session_limit: self.nvenc_session_limit,
            allow_software_fallback: self.allow_software_fallback,
        }
    }
}

/// Disabled-by-default physical-console policy passed to the root launcher.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinuxDesksideConfig {
    pub enabled: bool,
    pub firmware_sha256: String,
    pub console_uid: Option<u32>,
    pub console_display: Option<String>,
    pub console_xauthority: Option<PathBuf>,
    pub input_devices: Vec<PathBuf>,
    pub outputs: Vec<PhysicalOutputPin>,
}

impl std::fmt::Debug for LinuxDesksideConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LinuxDesksideConfig")
            .field("enabled", &self.enabled)
            .field("console_uid", &self.console_uid)
            .field("console_display", &self.console_display)
            .field(
                "console_xauthority_configured",
                &self.console_xauthority.is_some(),
            )
            .field("input_device_count", &self.input_devices.len())
            .field("output_count", &self.outputs.len())
            .finish_non_exhaustive()
    }
}

impl LinuxDesksideConfig {
    /// Checks the deskside policy against the Pier's session mode.
    ///
    /// # Errors
    ///
    /// Returns a description of the first setting the mode cannot honour.
    pub fn validate(
        &self,
        pam_mode: bool,
        uinput_mode: bool,
        capture_display: &str,
        session_gpu_head: &str,
    ) -> Result<(), String> {
        if !self.enabled {
            if self.firmware_sha256.is_empty()
                && self.console_uid.is_none()
                && self.console_display.is_none()
                && self.console_xauthority.is_none()
                && self.input_devices.is_empty()
                && self.outputs.is_empty()
            {
                return Ok(());
            }
            return Err("deskside pins require --deskside".to_string());
        }
        if !pam_mode || !uinput_mode {
            return Err("deskside requires PAM and uinput session ownership".to_string());
        }
        validate_hash(&self.firmware_sha256, "firmware_sha256")?;
        let console_uid = self
            .console_uid
            .ok_or_else(|| "deskside requires --deskside-console-uid".to_string())?;
        if console_uid == 0 {
            return Err("deskside console UID must be a non-root user".to_string());
        }
        let console_display = self
            .console_display
            .as_deref()
            .ok_or_else(|| "deskside requires --deskside-console-display".to_string())?;
        if !valid_display(console_display) || console_display == capture_display {
            return Err(
                "deskside console DISPLAY must be valid and distinct from capture DISPLAY"
                    .to_string(),
            );
        }
        let xauthority = self
            .console_xauthority
            .as_deref()
            .ok_or_else(|| "deskside requires --deskside-console-xauthority".to_string())?;
        if !linux_absolute_path(xauthority) {
            return Err("deskside console Xauthority must be absolute".to_string());
        }
        if self.input_devices.is_empty() || self.input_devices.len() > MAX_INPUT_PINS {
            return Err(format!(
                "deskside requires 1..={MAX_INPUT_PINS} physical input pins"
            ));
        }
        let mut input_pins = HashSet::with_capacity(self.input_devices.len());
        for pin in &self.input_devices {
            if !linux_input_pin(pin).is_some_and(|components| input_pins.insert(components)) {
                return Err(
                    "deskside input pins must be unique absolute /dev/input/by-id paths"
                        .to_string(),
                );
            }
        }
        if self.outputs.is_empty() || self.outputs.len() > MAX_OUTPUT_PINS {
            return Err(format!(
                "deskside requires 1..={MAX_OUTPUT_PINS} physical output pins"
            ));
        }
        let mut output_names = HashSet::with_capacity(self.outputs.len());
        let mut drm_hashes = HashSet::with_capacity(self.outputs.len());
        let mut edid_hashes = HashSet::with_capacity(self.outputs.len());
        for output in &self.outputs {
            output.validate()?;
            if output.name == session_gpu_head
                || !output_names.insert(output.name.as_str())
                || !drm_hashes.insert(output.drm_sha256.as_str())
                || !edid_hashes.insert(output.edid_sha256.as_str())
            {
                return Err(
                    "deskside output pins must be unique and distinct from session GPU head"
                        .to_string(),
                );
            }
        }
        Ok(())
    }

    #[must_use]
    pub const fn policy(&self) -> DesksidePolicy {
        if self.enabled {
            DesksidePolicy::Required
        } else {
            DesksidePolicy::Disabled
        }
    }
}

/// Operator pin for one physical console output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalOutputPin {
    pub name: String,
    pub drm_sha256: String,
    pub edid_sha256: String,
}

impl PhysicalOutputPin {
    /// Parses a `name,drm_sha256,edid_sha256` output pin.
    ///
    /// # Errors
    ///
    /// Returns a description when a field is missing or malformed.
    pub fn parse(value: &str) -> Result<Self, String> {
        let mut fields = value.split(',');
        let pin = Self {
            name: fields.next().unwrap_or_default().to_string(),
            drm_sha256: fields.next().unwrap_or_default().to_string(),
            edid_sha256: fields.next().unwrap_or_default().to_string(),
        };
        if fields.next().is_some() {
            return Err("--deskside-output expects NAME,DRM_SHA256,EDID_SHA256".to_string());
        }
        pin.validate()?;
        Ok(pin)
    }

    fn validate(&self) -> Result<(), String> {
        if self.name.is_empty()
            || self.name.len() > 32
            || !self
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err("deskside output name is invalid".to_string());
        }
        validate_hash(&self.drm_sha256, "DRM_SHA256")?;
        validate_hash(&self.edid_sha256, "EDID_SHA256")
    }
}

fn validate_hash(value: &str, field: &str) -> Result<(), String> {
    if value.len() != HASH_HEX_BYTES
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(format!("{field} must be 64 lowercase hex characters"));
    }
    Ok(())
}

/// Checks whether a deskside X11 display is a local display numbered 0 through 99.
#[must_use]
pub fn valid_display(value: &str) -> bool {
    value
        .strip_prefix(':')
        .and_then(|number| number.parse::<u16>().ok())
        .is_some_and(|number| number <= 99)
}

/// Checks whether a path is valid UTF-8 and begins with a Linux root slash.
#[must_use]
pub fn linux_absolute_path(path: &Path) -> bool {
    path.to_str().is_some_and(|value| value.starts_with('/'))
}

fn linux_input_pin(path: &Path) -> Option<Vec<&[u8]>> {
    // Match Linux Path prefix and equality rules even on Windows: ignore
    // repeated slashes and `.` components, but preserve `..` and backslashes.
    let tail = path.as_os_str().as_encoded_bytes().strip_prefix(b"/")?;
    let components: Vec<_> = tail
        .split(|&byte| byte == b'/')
        .filter(|part| !part.is_empty() && *part != b".")
        .collect();
    components
        .starts_with(&[b"dev", b"input", b"by-id"])
        .then_some(components)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_packaged_and_legacy_linux_documents() {
        // Representative settings from the packaged Linux pier.json.
        let packaged = r#"{
            "listen":{"host":"0.0.0.0","port":18444},
            "tls":{"mode":"pem","cert":"/etc/arcen/host.crt","key":"/etc/arcen/host.key"},
            "video":{"bit_depth":"10","color_range":"full","encoder":"auto"},
            "audio":{"enabled":true,"compressed":true,"local_playback":"muted"},
            "microphone_input":{"enabled":true},
            "clipboard":{"direction":"both","content":"all","max_bytes":8388608},
            "redirection":{"timezone":true},
            "logging":{"level":0,"retention_days":30,"managed_log":"/var/log/arcen/arcen-pier.log"},
            "privacy":{"desk":"on"},
            "multi_monitor":{"enabled":true},
            "platform":{
                "auth":{"mode":"pam","pam_service":"login"},
                "capture":{"monitor":1,"display":":0","width":0,"height":0},
                "session":{"mode":"console","desktop":"gnome","default_desktop":null,
                    "display":":11","gpu_head":"DFP-2","wayland_x11_apps":"auto"},
                "input":{"mode":"uinput"},
                "audio":{"user":"session","pactl_binary":"/usr/bin/pactl"},
                "deskside":{"enabled":false,"firmware_sha256":"","input_devices":[],"outputs":[]}
            }
        }"#;
        let legacy = r#"{
            "tls":{"certificate":"/etc/arcen/host.crt","private_key":"/etc/arcen/host.key"},
            "audio":{"enabled":true,"compressed":true},
            "microphone_input":{"enabled":true},
            "platform":{
                "capture":{"monitor":1},
                "session":{"gpu_head":"DFP-2"},
                "multi_monitor":{"advertise_enabled":true,"heads":["DFP-2"],"nvenc_session_limit":2}
            }
        }"#;
        for document in [packaged, legacy] {
            let config: PierFileConfig = serde_json::from_str(document).expect("Linux Pier config");
            assert_eq!(config.tls.cert.as_deref(), Some("/etc/arcen/host.crt"));
            assert_eq!(config.tls.key.as_deref(), Some("/etc/arcen/host.key"));
            assert!(config.audio.enabled && config.audio.compressed);
            assert!(config.microphone_input.enabled);
            assert_eq!(config.platform.capture.monitor, Some(1));
            assert_eq!(config.platform.session.gpu_head.as_deref(), Some("DFP-2"));
            assert_eq!(config.platform.deskside.policy(), DesksidePolicy::Disabled);
        }
        let config: PierFileConfig = serde_json::from_str(legacy).expect("legacy Linux config");
        let legacy = config.platform.multi_monitor.legacy();
        assert_eq!(legacy.advertise_enabled, Some(true));
        assert_eq!(legacy.nvenc_session_limit, Some(2));
    }

    #[test]
    fn rejects_null_audio_wrong_nested_types_and_unknown_fields() {
        for document in [
            r#"{"audio":{"enabled":null,"compressed":true},"microphone_input":{"enabled":true},"platform":{}}"#,
            r#"{"audio":{"enabled":true,"compressed":true},"microphone_input":{"enabled":true},"platform":{"capture":{"monitor":"1"}}}"#,
            r#"{"audio":{"enabled":true,"compressed":true},"microphone_input":{"enabled":true},"platform":{"deskside":{"input_devices":[1]}}}"#,
            r#"{"audio":{"enabled":true,"compressed":true},"microphone_input":{"enabled":true},"platform":{"multi_monitor":{"heads":"DFP-2"}}}"#,
            r#"{"audio":{"enabled":true,"compressed":true},"microphone_input":{"enabled":true},"platform":{},"unknown":true}"#,
            r#"{"audio":{"enabled":true,"compressed":true},"microphone_input":{"enabled":true},"platform":{"session":{"unknown":true}}}"#,
            r#"{"audio":{"enabled":true,"compressed":true},"microphone_input":{"enabled":true},"platform":{"deskside":{"outputs":[{"name":"DP-1","drm_sha256":"","edid_sha256":"","unknown":true}]}}}"#,
        ] {
            assert!(
                serde_json::from_str::<PierFileConfig>(document).is_err(),
                "accepted invalid config: {document}"
            );
        }
    }

    #[test]
    fn deskside_pins_keep_linux_path_rules_and_redact_debug() {
        let firmware = "a".repeat(64);
        let drm = "b".repeat(64);
        let edid = "c".repeat(64);
        let mut deskside = LinuxDesksideConfig {
            enabled: true,
            firmware_sha256: firmware.clone(),
            console_uid: Some(1000),
            console_display: Some(":0".into()),
            console_xauthority: Some("/run/arcen/example-xauthority".into()),
            input_devices: vec!["/dev/input/by-id/demo-keyboard".into()],
            outputs: vec![
                PhysicalOutputPin::parse(&format!("DP-1,{drm},{edid}")).expect("output pin"),
            ],
        };
        assert_eq!(deskside.policy(), DesksidePolicy::Required);
        assert_eq!(deskside.validate(true, true, ":11", "DFP-2"), Ok(()));
        let debug = format!("{deskside:?}");
        for pin in [&firmware, &drm, &edid] {
            assert!(!debug.contains(pin.as_str()));
        }
        assert!(!debug.contains("example-xauthority"));
        assert!(!debug.contains("demo-keyboard"));
        deskside
            .input_devices
            .push("//dev/./input/by-id//demo-keyboard".into());
        assert!(deskside.validate(true, true, ":11", "DFP-2").is_err());
        deskside.input_devices = vec![r"\dev\input\by-id\demo-keyboard".into()];
        assert!(deskside.validate(true, true, ":11", "DFP-2").is_err());
    }
}
