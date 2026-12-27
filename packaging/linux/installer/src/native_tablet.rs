// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! USB passthrough: the administrator's one switch (`usb.passthrough` in
//! `pier.json`, set by `--usb-passthrough` / `--no-usb-passthrough`;
//! enabled when absent) and the virtual USB host controller Native tablet
//! and device forwarding need, the distribution's in-tree USB/IP
//! `vhci-hcd`.
//!
//! Nothing here happens when an administrator disabled passthrough. Rocky
//! Linux and RHEL build `vhci-hcd` but ship it only in
//! `kernel-modules-internal` (the `devel` repository; Red Hat labels the
//! package internal and unsupported), one package per kernel release. The
//! installer installs that package only when the administrator enabled
//! passthrough explicitly (`--usb-passthrough`, or `"enabled"` written in
//! the configuration), as 0.24.0 did for Native tablet; the default installs
//! nothing, and without the module the Pier serves without passthrough and
//! says why. When it installs, it does so for the exact running kernel, with
//! GPG checking on, verifies that the module is signed by the same key as
//! the kernel's own modules, and records that it did so: `--uninstall` and
//! `--no-usb-passthrough` remove only a package this installer installed,
//! and `--no-native-tablet-modules` installs none. Nothing is loaded at
//! install time; the Pier runs `modprobe vhci-hcd` once, when it starts (a
//! Pier already running needs a restart). Other distributions are told
//! where the module would come from. Secure Boot and the machine owner key
//! list are never touched (ADR 0020).
//!
//! Every Linux installer from 0.19.0 to 0.24.0 wrote
//! `usb.native_tablet = "disabled"` into a new `pier.json` as its own
//! default, and an administrator's `--no-native-tablet` left such a file
//! unchanged, so on upgrade that value may be an administrator's choice and
//! nothing on the host proves it is not. It is kept: passthrough stays off,
//! and a file whose bytes are still exactly one of those templates
//! ([`INSTALLER_TEMPLATES`]) gets a one-line note on how to turn it on. A
//! new install has no `usb` section: passthrough is on.

use std::path::Path;
use std::process::{Command, Stdio};

use crate::{Options, is_root_prefix, map_path};

#[path = "../../../../hosts/linux/src/usb_bridge/kmod.rs"]
#[allow(dead_code)]
mod kmod;

/// Records each `kernel-modules-internal` package this installer installed,
/// one NEVRA per line, so uninstall removes exactly those.
pub const MARKER: &str = "/var/lib/arcen/installer-installed-kernel-modules-internal";
const MAX_MARKER_BYTES: usize = 16 * 1024;
const RPM: &str = "/usr/bin/rpm";
const DNF: &str = "/usr/bin/dnf";
const MODINFO: &str = "/usr/sbin/modinfo";
/// Modules of the kernel's own packages whose signer the bridged controller's
/// must match. The first one present is used.
const REFERENCE_MODULES: &[&str] = &["xfs", "ext4", "usb-storage", "hid-multitouch", "uinput"];

/// The operator's USB passthrough choice on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// `--usb-passthrough`: set `usb.passthrough = "enabled"`.
    Enable,
    /// `--native-tablet`, 0.24.0's spelling, which enabled only Native
    /// tablet: the same as [`Self::Enable`] unless the configuration
    /// restricts device forwarding ([`Policy::restrictions`]), which it must
    /// not broaden; then nothing changes.
    LegacyEnable,
    /// `--no-usb-passthrough` (or `--no-native-tablet`): set
    /// `usb.passthrough = "disabled"` and remove the controller package this
    /// installer installed.
    Disable,
}

impl Choice {
    const fn token(self) -> &'static str {
        if self.enables() {
            "enabled"
        } else {
            "disabled"
        }
    }

    /// Whether the choice asks for passthrough on.
    #[must_use]
    pub const fn enables(self) -> bool {
        matches!(self, Self::Enable | Self::LegacyEnable)
    }
}

const CONFIG_PATH: &str = "/etc/arcen/pier.json";

/// SHA-256 of each `pier.json` template a released Linux installer wrote
/// with `usb.native_tablet = "disabled"` as its default, by the first and
/// last release that shipped it
/// (`git show <tag>:packaging/linux/arcen-pier.json | sha256sum`). A file
/// with exactly these bytes was never edited by hand, but its value may
/// still be an administrator's `--no-native-tablet`, which did not change
/// it; it is only recognised to explain why passthrough stays off.
pub const INSTALLER_TEMPLATES: [(&str, [u8; 32]); 7] = [
    (
        "v0.19.0",
        hex("c482b31e27a7858bda3ee59fe8e90f22cd2bda3881e316c6a50ab345dd52332f"),
    ),
    (
        "v0.20.0",
        hex("fe2e5264e4a9fdf145e90bc818168bd02d97d8399c9bc90d1a89d98be020cf24"),
    ),
    (
        "v0.20.1",
        hex("ddaeb7b7619e68ca5fb5f76ddaa5c821f2ef62d89822bac7e391f9f44dae7739"),
    ),
    (
        "v0.20.2 to v0.20.3",
        hex("3dff1ec9ec3e33e76ec301874cd3a807fc6c1750b6df0feb20188dfeb1f18a15"),
    ),
    (
        "v0.20.3-reissue1 to v0.22.3",
        hex("88804ddcd5abe58d538dc62f22939996d032e2408e53f2531bdec38206f86e94"),
    ),
    (
        "v0.23.1-rc1",
        hex("72e5710573015246ff0ced2f434127c1d8dfcb826dd90dc3d5bbd23605e05e0a"),
    ),
    (
        "v0.23.0 to v0.24.0",
        hex("cd2f1f8e3d75ac234f499dd776d1f59f21e9fda772c347177ce469b70e23c392"),
    ),
];

const fn hex(text: &str) -> [u8; 32] {
    const fn nibble(byte: u8) -> u8 {
        match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            _ => panic!("not lowercase hex"),
        }
    }
    let bytes = text.as_bytes();
    assert!(bytes.len() == 64, "a SHA-256 is 64 hex digits");
    let mut out = [0u8; 32];
    let mut index = 0;
    while index < 32 {
        out[index] = nibble(bytes[2 * index]) << 4 | nibble(bytes[2 * index + 1]);
        index += 1;
    }
    out
}

/// The release whose unedited installer template `bytes` is, if any.
#[must_use]
pub fn installer_template(bytes: &[u8]) -> Option<&'static str> {
    use sha2::Digest as _;
    let digest: [u8; 32] = sha2::Sha256::digest(bytes).into();
    INSTALLER_TEMPLATES
        .iter()
        .find(|(_, hash)| *hash == digest)
        .map(|(release, _)| *release)
}

/// The one-line note for a `pier.json` still exactly as a 0.19.0 to 0.24.0
/// installer wrote it: its `usb.native_tablet = "disabled"` is kept
/// (passthrough off), because an administrator's `--no-native-tablet` left
/// the same bytes; `None` for any other file.
#[must_use]
pub fn template_note(text: &str) -> Option<String> {
    let release = installer_template(text.as_bytes())?;
    Some(format!(
        "USB passthrough: kept off: {CONFIG_PATH} is still the {release} installer's file, whose \
         usb.native_tablet = \"disabled\" may be an administrator's --no-native-tablet; turn \
         passthrough on with --usb-passthrough (or usb.passthrough = \"enabled\" and a Pier \
         restart)"
    ))
}

/// The USB policy from the same complete configuration schema the Linux Pier
/// reads. A key written twice anywhere in the document is also refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// What the Pier resolves, with its warnings.
    pub resolved: arcen_session::pier_config::ResolvedUsbPassthrough,
    /// The administrator enabled passthrough explicitly:
    /// `usb.passthrough = "enabled"`, or, without it, the deprecated
    /// `usb.native_tablet = "enabled"` (0.24.0's opt-in), and nothing turns
    /// it off. Only then may the installer install the controller package.
    pub explicit: bool,
    /// What the configuration says against device forwarding, which 0.24.0's
    /// `--native-tablet` did not lift: `usb.passthrough = "disabled"`,
    /// `usb.hid_devices.enabled = false`, and each written
    /// `usb.hid_devices` restriction.
    pub restrictions: Vec<String>,
}

/// Check the original bytes before any migration can collapse duplicate keys.
fn check_document(text: &str) -> Result<(), String> {
    use arcen_session::pier_config::UsbConfig;
    let mut document = serde_json::Deserializer::from_str(text);
    UsbConfig::from_document(&mut document)
        .and_then(|_| document.end())
        .map_err(|error| {
            let message = error.to_string();
            let reason = if message.starts_with("duplicate field ")
                || (message.starts_with("the key `") && message.contains("` is written twice"))
            {
                "a key is written twice"
            } else {
                "invalid JSON or USB configuration"
            };
            format!(
                "{CONFIG_PATH}: {reason} at line {} column {}",
                error.line(),
                error.column()
            )
        })
}

/// [`Policy`] of a complete Linux Pier configuration.
///
/// # Errors
///
/// The JSON document is invalid or does not match the Linux Pier schema.
/// The policy is then unknown, never the default.
pub fn policy(text: &str) -> Result<Policy, String> {
    use arcen_session::pier_config::{UsbPassthroughSetting, linux::PierFileConfig};
    check_document(text)?;
    let config: PierFileConfig = serde_json::from_str(text).map_err(|error| {
        format!(
            "{CONFIG_PATH}: invalid Linux Pier configuration at line {} column {}",
            error.line(),
            error.column()
        )
    })?;
    let usb = config.usb;
    let resolved = usb.passthrough();
    let explicit = resolved.policy.enabled
        && match usb.passthrough {
            Some(setting) => setting == UsbPassthroughSetting::Enabled,
            None => usb.native_tablet == Some(UsbPassthroughSetting::Enabled),
        };
    let mut restrictions = Vec::new();
    if usb.passthrough == Some(UsbPassthroughSetting::Disabled) {
        restrictions.push("usb.passthrough = \"disabled\"".to_owned());
    }
    if let Some(section) = usb.hid_devices {
        if section.enabled == Some(false) {
            restrictions.push("usb.hid_devices.enabled = false".to_owned());
        }
        restrictions.extend(
            section
                .restrictions()
                .into_iter()
                .map(|key| format!("usb.hid_devices.{key}")),
        );
    }
    Ok(Policy {
        resolved,
        explicit,
        restrictions,
    })
}

/// Whether the configuration enables USB passthrough explicitly
/// ([`Policy::explicit`]); `false` when it does not parse.
#[cfg(test)]
#[must_use]
pub fn explicitly_enabled(text: &str) -> bool {
    policy(text).is_ok_and(|policy| policy.explicit)
}

/// USB passthrough as the Pier resolves `text`'s `usb` section (the shared
/// policy, deprecated keys included); a document without one is the
/// default: enabled.
///
/// # Errors
///
/// As [`policy`].
#[cfg(test)]
pub fn configured(
    text: &str,
) -> Result<arcen_session::pier_config::ResolvedUsbPassthrough, String> {
    policy(text).map(|policy| policy.resolved)
}

/// The configuration the installer acts on: the packaged template under
/// `--force` (which replaces the site file, so `read` is never called) or
/// when there is no file (`read` gives `None`, a new install), otherwise the
/// kept site file's original bytes, before any migration.
///
/// # Errors
///
/// The site file exists but cannot be read, or is not UTF-8.
pub fn kept_config(
    force: bool,
    read: impl FnOnce() -> Result<Option<Vec<u8>>, String>,
) -> Result<String, String> {
    if force {
        return Ok(crate::CONFIG_TEMPLATE.to_owned());
    }
    match read()? {
        None => Ok(crate::CONFIG_TEMPLATE.to_owned()),
        Some(bytes) => String::from_utf8(bytes).map_err(|error| format!("{CONFIG_PATH}: {error}")),
    }
}

/// Refuses a site file path that exists but is not a regular file (a link,
/// FIFO, directory or device), inspected without opening or following it:
/// `--force` replaces the file without reading it, and the writer refuses
/// such an entry only after the binaries are in place.
///
/// # Errors
///
/// The entry is not a regular file, or cannot be inspected.
pub fn refuse_non_regular_site(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(()),
        Ok(_) => Err(format!(
            "{} is not a regular file (a link, FIFO, directory or device); the installer \
             will not replace it. Remove it, then run the installer again.",
            path.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("inspect {}: {error}", path.display())),
    }
}

/// Reads the site file at `path` as the install does: no link followed, a
/// regular file only, opened without blocking ([`crate::read_site_file`]).
pub fn read_site(path: &Path) -> Result<Option<Vec<u8>>, String> {
    crate::read_site_file(path).map(|file| file.map(|(bytes, _)| bytes))
}

/// The installer's USB decision, taken once from the site file's original
/// bytes before anything is written or migrated ([`kept_config`], then
/// [`prospect`]), and carried through the install ([`apply_decision`]).
///
/// # Errors
///
/// The site file cannot be read or the Pier would refuse it (a key written
/// twice, an invalid value): the install stops before it changes or
/// installs anything.
pub fn decide(options: &Options, choice: Option<Choice>) -> Result<Prospect, String> {
    let path = map_path(&options.prefix, CONFIG_PATH);
    refuse_non_regular_site(&path)?;
    kept_config(options.force, || read_site(&path))
        .and_then(|text| prospect(&text, choice))
        .map_err(|error| {
            format!(
                "{error}\nThe Pier would refuse this configuration; nothing was changed or \
                 installed. Fix it, or run with --force to replace it with the packaged \
                 configuration."
            )
        })
}

/// The configuration `--check` describes: the file's text, or the
/// template's when there is no file (a new install); any other read error
/// leaves the policy unknown.
///
/// # Errors
///
/// The file exists but cannot be read, or its USB policy does not parse.
#[cfg(test)]
pub fn policy_for_check(
    read: std::io::Result<String>,
) -> Result<(String, arcen_session::pier_config::ResolvedUsbPassthrough), String> {
    let text = kept_config(false, || match read {
        Ok(text) => Ok(Some(text.into_bytes())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{CONFIG_PATH}: {error}")),
    })?;
    let resolved = configured(&text)?;
    Ok((text, resolved))
}

/// `usb.passthrough` of a configuration document, when it is a string.
fn written(text: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()?
        .pointer("/usb/passthrough")?
        .as_str()
        .map(str::to_owned)
}

/// The deprecated keys the installer replaces with `usb.passthrough`.
const DEPRECATED_KEYS: [&str; 2] = ["native_tablet", "hid_devices"];

/// `text` with `usb.passthrough` set to `choice` and the deprecated
/// `usb.native_tablet` and `usb.hid_devices` removed; `None` when it
/// already is. A document without a `usb` section gets one inserted at the
/// top, so the operator's layout and key order stay as written; an existing
/// `usb.passthrough` is replaced in place; otherwise the document is
/// re-serialized. Either way the result is parsed back and must equal the
/// original with only those keys changed.
///
/// # Errors
///
/// When `text` is not a JSON object.
pub fn with_choice(text: &str, choice: Choice) -> Result<Option<String>, String> {
    let original: serde_json::Value =
        serde_json::from_str(text).map_err(|error| format!("{CONFIG_PATH}: {error}"))?;
    let serde_json::Value::Object(map) = &original else {
        return Err(format!("{CONFIG_PATH}: not a JSON object"));
    };
    let deprecated = original
        .get("usb")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|usb| DEPRECATED_KEYS.iter().any(|key| usb.contains_key(*key)));
    if written(text).as_deref() == Some(choice.token()) && !deprecated {
        return Ok(None);
    }
    let mut expected = original.clone();
    if let Some(object) = expected.as_object_mut() {
        let usb = object
            .entry("usb")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if !usb.is_object() {
            *usb = serde_json::Value::Object(serde_json::Map::new());
        }
        if let Some(usb) = usb.as_object_mut() {
            for key in DEPRECATED_KEYS {
                usb.remove(key);
            }
            usb.insert(
                "passthrough".to_owned(),
                serde_json::Value::String(choice.token().to_owned()),
            );
        }
    }
    let inserted = (!map.contains_key("usb"))
        .then(|| {
            let open = text.find('{')?;
            text[..open].trim().is_empty().then(|| {
                let rest = &text[open + 1..];
                let separator = if map.is_empty() { "" } else { "," };
                format!(
                    "{{\n  \"usb\": {{\n    \"passthrough\": \"{}\"\n  }}{separator}{rest}",
                    choice.token()
                )
            })
        })
        .flatten();
    // An existing value is replaced in place when the key appears once.
    let replaced = || {
        (!deprecated).then_some(())?;
        let old = written(text)?;
        let needle = "\"passthrough\"";
        (text.matches(needle).count() == 1).then_some(())?;
        let key = text.find(needle)?;
        let value_at = key + text[key..].find(&format!("\"{old}\""))?;
        text[key + needle.len()..value_at].trim().eq(":").then(|| {
            format!(
                "{}\"{}\"{}",
                &text[..value_at],
                choice.token(),
                &text[value_at + old.len() + 2..]
            )
        })
    };
    let candidate = match inserted.or_else(replaced) {
        Some(candidate) => candidate,
        None => {
            let mut pretty = serde_json::to_string_pretty(&expected)
                .map_err(|error| format!("{CONFIG_PATH}: {error}"))?;
            pretty.push('\n');
            pretty
        }
    };
    let reparsed: serde_json::Value = serde_json::from_str(&candidate)
        .map_err(|error| format!("{CONFIG_PATH}: edited document does not parse: {error}"))?;
    if reparsed != expected {
        return Err(format!(
            "{CONFIG_PATH}: setting usb.passthrough changed more than that key"
        ));
    }
    Ok(Some(candidate))
}

/// USB passthrough after the configuration step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// Passthrough is enabled (explicitly or by default).
    pub enabled: bool,
    /// The administrator enabled it explicitly, so the installer may install
    /// `vhci-hcd`'s package; the default installs nothing.
    pub requested: bool,
}

/// What the installer does with a configuration and the operator's choice:
/// the same for `--check` and for the install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prospect {
    /// The configuration to write, when it changes.
    pub write: Option<String>,
    pub outcome: Outcome,
    /// What is said, in order.
    pub notes: Vec<String>,
    /// The `usb` section this was decided from, as parsed (no key written
    /// twice); [`apply_decision`] refuses a file whose section differs.
    pub usb_section: Option<serde_json::Value>,
}

/// The `usb` section of a document [`policy`] accepted.
fn usb_section(text: &str) -> Option<serde_json::Value> {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|value| value.get("usb").cloned())
}

/// Resolves `text` (the configuration the installer keeps, see
/// [`kept_config`]) and `choice` into what the installer does.
///
/// # Errors
///
/// The policy cannot be read ([`policy`]) or the edit fails.
pub fn prospect(text: &str, choice: Option<Choice>) -> Result<Prospect, String> {
    check_document(text)?;
    let migrated =
        arcen_session::pier_config_migration::migrate_quic_product_config(text.as_bytes())
            .map_err(|_| format!("{CONFIG_PATH}: invalid legacy listen or TLS configuration"))?;
    let prospective = match migrated.as_deref() {
        Some(bytes) => std::str::from_utf8(bytes)
            .map_err(|_| format!("{CONFIG_PATH}: migrated configuration is not UTF-8"))?,
        None => text,
    };
    let current = policy(prospective)?;
    let section = usb_section(text);
    let kept = |notes: Vec<String>| Prospect {
        usb_section: section.clone(),
        write: None,
        outcome: Outcome {
            enabled: current.resolved.policy.enabled,
            requested: current.explicit,
        },
        notes,
    };
    let mut notes: Vec<String> = current
        .resolved
        .warnings
        .iter()
        .map(|warning| {
            format!(
                "warning: {CONFIG_PATH}: {warning}; --usb-passthrough or --no-usb-passthrough \
                 rewrites it"
            )
        })
        .collect();
    let Some(choice) = choice else {
        if let Some(note) = template_note(text) {
            return Ok(kept(vec![note]));
        }
        notes.push(if current.resolved.policy.enabled {
            "USB passthrough: enabled: a Deck's pen tablet (Native tablet) and its admitted HID \
             devices are attached to the remote desktop through the kernel's USB/IP controller \
             vhci-hcd. Turn it off with --no-usb-passthrough (usb.passthrough = \"disabled\")."
                .to_owned()
        } else {
            "USB passthrough: disabled by this Pier's configuration; nothing installed for it. \
             Enable it with --usb-passthrough."
                .to_owned()
        });
        return Ok(kept(notes));
    };
    if choice == Choice::LegacyEnable && !current.restrictions.is_empty() {
        notes.push(format!(
            "warning: --native-tablet: {CONFIG_PATH} kept unchanged. In 0.24.0 it enabled only \
             Native tablet; it now sets usb.passthrough, which would also lift {} and forward \
             every device the shared classifier admits. Run with --usb-passthrough to accept \
             that.",
            current.restrictions.join(", ")
        ));
        return Ok(kept(notes));
    }
    let enabled = choice.enables();
    let write = with_choice(prospective, choice)?;
    if let Some(edited) = &write {
        policy(edited)?;
    }
    Ok(Prospect {
        usb_section: section,
        write,
        outcome: Outcome {
            enabled,
            requested: enabled,
        },
        notes: vec![if enabled {
            "USB passthrough: enabled (usb.passthrough = \"enabled\"). A Deck's physical pen \
             tablet (Native tablet) and its admitted HID devices are attached to the remote \
             desktop as virtual USB devices through the kernel's USB/IP controller vhci-hcd; \
             each device is classified by the shared classifier and admitted only into the \
             signed-in user's own desktop (ADR 0021, ADR 0030). Restart the Pier for it to take \
             effect."
                .to_owned()
        } else {
            "USB passthrough: disabled (usb.passthrough = \"disabled\"): no Native tablet and \
             no HID device forwarding; Decks are offered Tablet support instead. Restart the \
             Pier for it to take effect."
                .to_owned()
        }],
    })
}

/// Carries out a [`decide`]d USB decision: the choice's edit, made on
/// `pier.json` as it is now (after the install's own migration, which does
/// not touch `usb`), through the site-configuration writer (owner kept,
/// access never widened), then what the decision says, and the package
/// removal for `--no-usb-passthrough`.
///
/// # Errors
///
/// When the configuration cannot be read or written.
pub fn apply_decision(
    options: &Options,
    choice: Option<Choice>,
    decision: Prospect,
    log: &mut crate::desktop::InstallLog,
) -> Result<Outcome, String> {
    // The file on disk now, re-parsed: a usb section changed since the
    // decision (configuration management, an administrator) is not
    // overwritten and authorises nothing.
    let path = map_path(&options.prefix, CONFIG_PATH);
    // A dry run with --force writes no template: the file it would write is
    // the one decided from.
    let text = kept_config(options.dry_run && options.force, || read_site(&path))?;
    policy(&text)?;
    if usb_section(&text) != decision.usb_section {
        return Err(format!(
            "{CONFIG_PATH}: its usb section changed while the installer ran; USB passthrough \
             was left as the file now says and nothing was installed for it. Run the \
             installer again to apply the current configuration."
        ));
    }
    if let (Some(choice), Some(_)) = (choice, &decision.write) {
        if let Some(edited) = with_choice(&text, choice)? {
            crate::write_site_config(options, CONFIG_PATH, edited.as_bytes(), true)?;
        }
    }
    for note in decision.notes {
        log.note(note);
    }
    if choice == Some(Choice::Disable) {
        remove(options);
    }
    Ok(decision.outcome)
}

/// [`decide`] then [`apply_decision`] on the configuration as it is.
#[cfg(test)]
pub fn apply_choice(
    options: &Options,
    choice: Option<Choice>,
    log: &mut crate::desktop::InstallLog,
) -> Result<Outcome, String> {
    let decision = decide(options, choice)?;
    apply_decision(options, choice, decision, log)
}

/// What the installer does about `vhci-hcd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// The module is loaded or installed for the running kernel.
    Available,
    /// Rocky/RHEL family without the module: install the package.
    Install { kernel: String },
    /// Opted out with `--no-native-tablet-modules`.
    OptedOut { reason: String },
    /// Rocky/RHEL family without the module, and passthrough enabled only by
    /// default: nothing is installed (the administrator's
    /// `--usb-passthrough` installs it).
    NotRequested { reason: String },
    /// Not Rocky/RHEL, and the module is missing: explain.
    Unavailable { reason: String },
}

/// Decides from the facts and the operator's choice: `requested` when the
/// administrator enabled passthrough explicitly.
#[must_use]
pub fn plan(facts: &arcen_usb_bridge::VhciHcdFacts, opted_out: bool, requested: bool) -> Plan {
    if facts.loaded || facts.module_for_running_kernel {
        return Plan::Available;
    }
    let reason = arcen_usb_bridge::missing_vhci_hcd_reason(facts);
    if !facts.rhel_family || !arcen_usb_bridge::valid_kernel_release(&facts.running_kernel) {
        return Plan::Unavailable { reason };
    }
    if opted_out {
        return Plan::OptedOut { reason };
    }
    if !requested {
        return Plan::NotRequested { reason };
    }
    Plan::Install {
        kernel: facts.running_kernel.clone(),
    }
}

/// Whether `dnf repolist --all` lists a repository with id `devel`.
#[must_use]
pub fn lists_devel_repository(repolist: &str) -> bool {
    repolist
        .lines()
        .any(|line| line.split_whitespace().next() == Some("devel"))
}

/// The `dnf` invocations to try, in order: the package from the configured
/// repositories (with `devel` enabled when it exists), then — for a Rocky
/// kernel whose point release has moved on — the exact signed package from
/// Rocky's own `devel` tree or vault. GPG checking is on for every one.
#[must_use]
pub fn install_attempts(kernel: &str, devel_repository: bool) -> Vec<Vec<String>> {
    let package = arcen_usb_bridge::kernel_modules_internal_package(kernel);
    let mut first = vec![
        "-y".to_owned(),
        "--setopt=gpgcheck=1".to_owned(),
        "--setopt=localpkg_gpgcheck=1".to_owned(),
    ];
    if devel_repository {
        first.push("--enablerepo=devel".to_owned());
    }
    first.push("install".to_owned());
    first.push(package);
    let mut attempts = vec![first];
    for url in arcen_usb_bridge::rocky_package_urls(kernel) {
        attempts.push(vec![
            "-y".to_owned(),
            "--setopt=gpgcheck=1".to_owned(),
            "--setopt=localpkg_gpgcheck=1".to_owned(),
            "install".to_owned(),
            url,
        ]);
    }
    attempts
}

/// Whether the controller's signer is the kernel's own signing key.
#[must_use]
pub fn signer_matches(vhci_signer: &str, reference_signer: &str) -> bool {
    let vhci = vhci_signer.trim();
    !vhci.is_empty() && vhci == reference_signer.trim()
}

/// Packages named in the marker (valid `kernel-modules-internal-*` only).
#[must_use]
pub fn parse_marker(text: &str) -> Vec<String> {
    let mut packages: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| {
            line.strip_prefix("kernel-modules-internal-")
                .is_some_and(arcen_usb_bridge::valid_kernel_release)
        })
        .map(str::to_owned)
        .collect();
    packages.sort();
    packages.dedup();
    packages
}

/// The marker after recording `package`.
#[must_use]
pub fn render_marker(existing: &str, package: &str) -> String {
    let mut packages = parse_marker(existing);
    packages.push(package.to_owned());
    packages.sort();
    packages.dedup();
    let mut text = packages.join("\n");
    text.push('\n');
    text
}

fn quiet(program: &str, args: &[&str]) -> Option<String> {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn package_installed(package: &str) -> bool {
    quiet(RPM, &["-q", package]).is_some()
}

fn signer(kernel: &str, module: &str) -> Option<String> {
    quiet(MODINFO, &["-k", kernel, "-F", "signer", module]).filter(|value| !value.is_empty())
}

fn reference_signer(kernel: &str) -> Option<(String, &'static str)> {
    REFERENCE_MODULES
        .iter()
        .find_map(|module| signer(kernel, module).map(|value| (value, *module)))
}

fn read_marker(options: &Options) -> String {
    let path = map_path(&options.prefix, MARKER);
    std::fs::read(&path)
        .ok()
        .filter(|bytes| bytes.len() <= MAX_MARKER_BYTES)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

/// What `--check` says about the validated USB decision and its controller.
pub fn describe(prospect: &Prospect, opted_out: bool) {
    for note in &prospect.notes {
        println!("{note}");
    }
    if !prospect.outcome.enabled {
        return;
    }
    let requested = prospect.outcome.requested;
    let facts = kmod::vhci_hcd_facts();
    match plan(&facts, opted_out, requested) {
        Plan::Available => println!(
            "USB passthrough: the in-tree USB/IP controller vhci-hcd is available for kernel {}",
            facts.running_kernel
        ),
        Plan::Install { kernel } => println!(
            "USB passthrough: the installer would install {} (Rocky/RHEL devel repository, GPG \
             checked) for the in-tree USB/IP controller vhci-hcd",
            arcen_usb_bridge::kernel_modules_internal_package(&kernel)
        ),
        Plan::NotRequested { reason } => println!(
            "USB passthrough: unavailable until vhci-hcd exists: {reason} (the installer installs \
             it only with --usb-passthrough)"
        ),
        Plan::OptedOut { reason } | Plan::Unavailable { reason } => {
            println!("USB passthrough: unavailable until vhci-hcd exists: {reason}");
        }
    }
}

/// Install step: makes `vhci-hcd` available for the running kernel where the
/// distribution ships it, and explains the outcome. Never fails the install.
pub fn ensure(
    options: &Options,
    opted_out: bool,
    requested: bool,
    log: &mut crate::desktop::InstallLog,
) {
    let facts = kmod::vhci_hcd_facts();
    let kernel = match plan(&facts, opted_out, requested) {
        Plan::Available => {
            log.note(format!(
                "USB passthrough: vhci-hcd (in-tree USB/IP virtual host controller) is available \
                 for kernel {}; the Pier loads it when it starts (restart a running Pier)",
                facts.running_kernel
            ));
            return;
        }
        Plan::OptedOut { reason } => {
            log.note(format!(
                "USB passthrough: --no-native-tablet-modules: nothing installed ({reason})"
            ));
            return;
        }
        Plan::NotRequested { reason } => {
            log.note(format!(
                "USB passthrough: unavailable on this host until vhci-hcd exists: {reason}. The \
                 installer installs that package only when USB passthrough is enabled explicitly \
                 (--usb-passthrough); the default installs nothing"
            ));
            return;
        }
        Plan::Unavailable { reason } => {
            log.note(format!(
                "USB passthrough: unavailable on this host: {reason}"
            ));
            return;
        }
        Plan::Install { kernel } => kernel,
    };
    let package = arcen_usb_bridge::kernel_modules_internal_package(&kernel);
    if options.dry_run || !is_root_prefix(&options.prefix) {
        println!(
            "{}: would install {package} for USB passthrough (vhci-hcd)",
            if options.dry_run {
                "dry-run"
            } else {
                "staging prefix"
            }
        );
        return;
    }
    log.note(format!(
        "USB passthrough: installing {package}. Rocky Linux/RHEL ship the in-tree USB/IP virtual \
         host controller (vhci-hcd) only in this package, from the distribution's devel \
         repository; Red Hat labels it internal and unsupported. It is signed by the \
         distribution, so Secure Boot is unaffected. Opt out with --no-native-tablet-modules."
    ));
    let devel = quiet(DNF, &["-q", "repolist", "--all"])
        .is_some_and(|listing| lists_devel_repository(&listing));
    let installed = install_attempts(&kernel, devel).iter().any(|attempt| {
        Command::new(DNF)
            .args(attempt)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
            && package_installed(&package)
    });
    if !installed {
        log.note(format!(
            "USB passthrough: {package} could not be installed (no repository or vault carries \
             it for this kernel, or its signature did not verify); USB passthrough stays \
             unavailable. Tablet support is unaffected."
        ));
        return;
    }
    let vhci = signer(&kernel, "vhci-hcd").unwrap_or_default();
    match reference_signer(&kernel) {
        Some((reference, module)) if signer_matches(&vhci, &reference) => {
            record(options, &package, log);
            log.note(format!(
                "USB passthrough: {package} installed; vhci-hcd is signed by \"{vhci}\", the key \
                 that signs this kernel's own modules ({module}). Nothing is loaded now. After \
                 a kernel update install the matching package \
                 (`{}`); the Pier and `arcen-pier validate-config` name the exact command.",
                arcen_usb_bridge::kernel_modules_internal_command("$(uname -r)")
            ));
        }
        reference => {
            log.note(format!(
                "USB passthrough: vhci-hcd's signer \"{vhci}\" does not match this kernel's own \
                 ({}); removing {package} again",
                reference.map_or_else(|| "unknown".to_owned(), |(value, _)| value)
            ));
            let _ = Command::new(DNF)
                .args(["-y", "remove", &package])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .status();
        }
    }
}

fn record(options: &Options, package: &str, log: &mut crate::desktop::InstallLog) {
    let path = map_path(&options.prefix, MARKER);
    let text = render_marker(&read_marker(options), package);
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&path, text));
    if let Err(error) = written {
        log.note(format!(
            "warning: could not record that the installer installed {package} ({error}); \
             --uninstall will leave it installed"
        ));
    }
}

/// Uninstall step: removes the packages this installer recorded (and only
/// those), then the record. `--purge` removes nothing more.
pub fn remove(options: &Options) {
    let marker = map_path(&options.prefix, MARKER);
    let packages = parse_marker(&read_marker(options));
    if packages.is_empty() {
        return;
    }
    if options.dry_run || !is_root_prefix(&options.prefix) {
        println!(
            "dry-run: would remove {} (installed by this installer for Native tablet)",
            packages.join(", ")
        );
        return;
    }
    if Path::new(kmod::VHCI_HCD_SYSFS).exists() {
        let _ = Command::new("modprobe")
            .args(["-r", "vhci-hcd"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let present: Vec<&str> = packages
        .iter()
        .map(String::as_str)
        .filter(|package| package_installed(package))
        .collect();
    let removed = present.is_empty()
        || Command::new(DNF)
            .args(["-y", "remove"])
            .args(&present)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
    if removed {
        if !present.is_empty() {
            println!(
                "removed {} (installed by this installer for Native tablet)",
                present.join(", ")
            );
        }
        let _ = std::fs::remove_file(&marker);
    } else {
        println!(
            "warning: could not remove {}; remove it with `dnf remove` (the record {} is kept)",
            present.join(", "),
            marker.display()
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn facts(rhel: bool, running: bool, loaded: bool) -> arcen_usb_bridge::VhciHcdFacts {
        arcen_usb_bridge::VhciHcdFacts {
            running_kernel: "5.14.0-611.55.1.el9_7.x86_64".to_owned(),
            loaded,
            module_for_running_kernel: running,
            module_for_other_kernels: Vec::new(),
            rhel_family: rhel,
        }
    }

    #[test]
    fn the_choice_is_written_without_disturbing_the_rest_of_the_configuration() {
        let template = include_str!("../../arcen-pier.json");
        // The template says nothing: USB passthrough is enabled.
        assert_eq!(written(template), None);
        assert!(configured(template).expect("policy").policy.enabled);
        assert!(configured(template).expect("policy").warnings.is_empty());
        let disabled = with_choice(template, Choice::Disable)
            .expect("edit")
            .expect("changed");
        assert!(disabled.starts_with("{\n  \"usb\": {\n    \"passthrough\": \"disabled\"\n  },"));
        assert!(!configured(&disabled).expect("policy").policy.enabled);
        // Only the value changes, in place.
        let enabled = with_choice(&disabled, Choice::Enable)
            .expect("edit")
            .expect("changed");
        assert_eq!(written(&enabled).as_deref(), Some("enabled"));
        let differing = disabled
            .lines()
            .zip(enabled.lines())
            .filter(|(before, after)| before != after)
            .count();
        assert_eq!(differing, 1);
        assert_eq!(disabled.lines().count(), enabled.lines().count());
        assert_eq!(with_choice(&enabled, Choice::Enable).expect("edit"), None);

        // An operator's file without a usb section gets one at the top; the
        // rest keeps its order.
        let operator = "{\n  \"listen\": {\"port\": 18444},\n  \"audio\": {}\n}\n";
        let edited = with_choice(operator, Choice::Enable)
            .expect("edit")
            .expect("changed");
        assert!(edited.starts_with("{\n  \"usb\": {\n    \"passthrough\": \"enabled\"\n  },"));
        assert!(edited.ends_with("\"listen\": {\"port\": 18444},\n  \"audio\": {}\n}\n"));
        let empty = with_choice("{}", Choice::Disable)
            .expect("edit")
            .expect("changed");
        assert_eq!(written(&empty).as_deref(), Some("disabled"));

        // A usb section without the key is re-serialized, and still exact.
        let other = "{\"usb\": {}, \"b\": 1, \"a\": [1, 2]}";
        let rewritten = with_choice(other, Choice::Enable)
            .expect("edit")
            .expect("changed");
        let value: serde_json::Value = serde_json::from_str(&rewritten).expect("json");
        assert_eq!(value["a"], serde_json::json!([1, 2]));
        assert_eq!(value["usb"]["passthrough"], "enabled");

        assert!(with_choice("[1]", Choice::Enable).is_err());
        assert!(with_choice("{not json", Choice::Enable).is_err());
    }

    #[test]
    fn a_deprecated_key_keeps_its_meaning_until_the_choice_replaces_it() {
        // The 0.24 Linux template wrote `usb.native_tablet = "disabled"`.
        let old = complete_config(
            r#","usb":{"native_tablet":"disabled","hid_devices":{"allow":["vendor"]}}"#,
        );
        let resolved = configured(&old).expect("policy");
        assert!(!resolved.policy.enabled, "disabled stays disabled");
        assert_eq!(resolved.warnings.len(), 2);
        assert!(
            resolved
                .warnings
                .iter()
                .all(|warning| warning.contains("usb.passthrough"))
        );
        for choice in [Choice::Enable, Choice::Disable] {
            let edited = with_choice(&old, choice).expect("edit").expect("changed");
            let value: serde_json::Value = serde_json::from_str(&edited).expect("json");
            assert_eq!(
                value["usb"],
                serde_json::json!({"passthrough": choice.token()}),
                "the deprecated keys are replaced"
            );
            assert_eq!(
                value["audio"],
                serde_json::json!({"enabled": true, "compressed": false})
            );
            assert!(configured(&edited).expect("policy").warnings.is_empty());
            assert_eq!(
                configured(&edited).expect("policy").policy.enabled,
                choice == Choice::Enable
            );
        }
        // Already the choice, but a deprecated key beside it: rewritten.
        let both = "{\"usb\": {\"passthrough\": \"disabled\", \"native_tablet\": \"disabled\"}}";
        assert!(with_choice(both, Choice::Disable).expect("edit").is_some());
    }

    #[test]
    fn the_old_native_tablet_flag_never_lifts_a_forwarding_restriction() {
        for (text, named) in [
            (
                r#","usb":{"hid_devices":{"allow":["vendor"],"max_devices":2}}"#,
                "usb.hid_devices.allow, usb.hid_devices.max_devices",
            ),
            (
                r#","usb":{"hid_devices":{"deny":null}}"#,
                "usb.hid_devices.deny",
            ),
            (
                r#","usb":{"hid_devices":{"enabled":false}}"#,
                "usb.hid_devices.enabled = false",
            ),
            (
                r#","usb":{"passthrough":"disabled"}"#,
                "usb.passthrough = \"disabled\"",
            ),
        ] {
            let text = complete_config(text);
            let kept = prospect(&text, Some(Choice::LegacyEnable)).expect("prospect");
            assert_eq!(kept.write, None, "{text}: the file is kept");
            assert!(!kept.outcome.enabled && !kept.outcome.requested, "{text}");
            assert!(
                kept.notes
                    .iter()
                    .any(|note| note.contains(named) && note.contains("--usb-passthrough")),
                "{text}: {:?}",
                kept.notes
            );
            // The new spelling accepts the broader policy explicitly.
            let accepted = prospect(&text, Some(Choice::Enable)).expect("prospect");
            let edited = accepted.write.expect("rewritten");
            assert!(accepted.outcome.enabled && accepted.outcome.requested);
            assert!(policy(&edited).expect("policy").restrictions.is_empty());
        }
        // Without a restriction the old flag still enables, as in 0.24.0.
        for text in [r#","usb":{"native_tablet":"disabled"}"#, ""] {
            let text = complete_config(text);
            let enabled = prospect(&text, Some(Choice::LegacyEnable)).expect("prospect");
            assert!(
                enabled.outcome.enabled && enabled.outcome.requested,
                "{text}"
            );
            assert_eq!(
                written(&enabled.write.expect("rewritten")).as_deref(),
                Some("enabled")
            );
        }
    }

    #[test]
    fn check_and_install_resolve_the_same_prospective_configuration() {
        let site = complete_config(r#","usb":{"passthrough":"disabled"}"#);
        // --force replaces the site file with the template: enabled.
        let forced =
            kept_config(true, || unreachable!("--force never reads the site file")).expect("force");
        assert_eq!(forced, crate::CONFIG_TEMPLATE);
        assert!(prospect(&forced, None).expect("prospect").outcome.enabled);
        // Without it the kept site file decides, then the explicit flag.
        let kept = kept_config(false, || Ok(Some(site.clone().into_bytes()))).expect("kept");
        assert!(!prospect(&kept, None).expect("prospect").outcome.enabled);
        assert!(
            prospect(&kept, Some(Choice::Enable))
                .expect("prospect")
                .outcome
                .enabled
        );
        assert_eq!(
            kept_config(false, || Ok(None)).expect("new"),
            crate::CONFIG_TEMPLATE
        );
        assert!(kept_config(false, || Err("unreadable".to_owned())).is_err());
        assert!(kept_config(false, || Ok(Some(vec![0xff]))).is_err());
    }

    #[test]
    fn prospect_validates_the_usb_edit_after_legacy_quic_migration() {
        use arcen_session::pier_config::linux::PierFileConfig;

        let legacy = complete_config(
            r#","listen":{"port":18443,"quic_port":19444},"usb":{"native_tablet":"disabled"}"#,
        )
        .replace("TLS1.3", "TLS1.2");
        let prospect = prospect(&legacy, Some(Choice::Enable)).expect("prospect");
        let edited = prospect.write.expect("USB edit");
        let pier: PierFileConfig = serde_json::from_str(&edited).expect("complete configuration");
        assert_eq!(pier.listen.port, Some(19444));
        assert_eq!(pier.listen.quic_port, None);
        assert_eq!(pier.tls.minimum_version.as_deref(), Some("TLS1.3"));
        assert_eq!(
            prospect.outcome.enabled,
            pier.usb.passthrough().policy.enabled
        );
        assert!(prospect.outcome.requested);
    }

    #[test]
    fn the_site_file_is_read_without_following_a_link_or_waiting_on_a_fifo() {
        let directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(".arcen-linux-installer-tests")
            .join(format!(
                "arcen-installer-read-site-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_nanos())
            ));
        std::fs::create_dir_all(&directory).expect("directory");
        let path = directory.join("pier.json");
        assert_eq!(read_site(&path), Ok(None), "no file: a new install");
        std::fs::write(&path, b"{}").expect("write");
        assert_eq!(read_site(&path), Ok(Some(b"{}".to_vec())));
        std::fs::remove_file(&path).expect("remove");
        // A FIFO no writer ever opens: refused at once, never waited on.
        let fifo = Command::new("mkfifo").arg(&path).status().expect("mkfifo");
        assert!(fifo.success());
        assert!(read_site(&path).is_err());
        assert!(kept_config(false, || read_site(&path)).is_err());
        // Under --force the FIFO is never opened at all.
        assert_eq!(
            kept_config(true, || read_site(&path)).expect("force"),
            crate::CONFIG_TEMPLATE
        );
        std::fs::remove_file(&path).expect("remove");
        // A link is not followed.
        let target = directory.join("elsewhere.json");
        std::fs::write(&target, b"{}").expect("write");
        std::os::unix::fs::symlink(&target, &path).expect("link");
        assert!(read_site(&path).is_err());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_key_written_twice_is_refused_as_the_pier_refuses_it() {
        for text in [
            r#","usb":{"passthrough":"disabled","passthrough":"enabled"}"#,
            r#","usb":{"passthrough":"disabled"},"usb":{"passthrough":"enabled"}"#,
        ] {
            let text = complete_config(text);
            assert!(policy(&text).is_err(), "{text}");
            assert!(!explicitly_enabled(&text), "{text}: no package authorised");
            for choice in [None, Some(Choice::Enable)] {
                assert!(prospect(&text, choice).is_err(), "{text}");
            }
        }
    }

    #[test]
    fn check_reports_an_unknown_policy_instead_of_the_enabled_default() {
        use std::io::{Error, ErrorKind};
        // A root-owned 0600 configuration the operator cannot read.
        let unreadable = policy_for_check(Err(Error::from(ErrorKind::PermissionDenied)))
            .expect_err("unreadable");
        assert!(unreadable.contains("/etc/arcen/pier.json"), "{unreadable}");
        // An invalid value, a broken document, and a non-object.
        for text in [
            complete_config(r#","usb":{"passthrough":"on"}"#),
            complete_config(r#","usb":{"native_tablet":"off"}"#),
            complete_config(r#","usb":"disabled""#),
            "{\"usb\": {".to_owned(),
            "[]".to_owned(),
            String::new(),
        ] {
            assert!(configured(&text).is_err(), "{text}");
            assert!(policy_for_check(Ok(text.clone())).is_err(), "{text}");
        }
        // No file (a new install) or no usb section: the default, enabled.
        let (text, missing) =
            policy_for_check(Err(Error::from(ErrorKind::NotFound))).expect("missing file");
        assert_eq!(text, crate::CONFIG_TEMPLATE);
        assert!(missing.policy.enabled);
        assert!(
            configured(&complete_config(""))
                .expect("policy")
                .policy
                .enabled
        );
        // A readable disabled policy is read as such.
        let (_, disabled) =
            policy_for_check(Ok(complete_config(r#","usb":{"passthrough":"disabled"}"#)))
                .expect("readable");
        assert!(!disabled.policy.enabled);
    }

    #[test]
    fn rocky_without_the_module_installs_it_only_when_explicitly_enabled() {
        assert_eq!(
            plan(&facts(true, false, false), false, true),
            Plan::Install {
                kernel: "5.14.0-611.55.1.el9_7.x86_64".to_owned()
            }
        );
        assert!(matches!(
            plan(&facts(true, false, false), true, true),
            Plan::OptedOut { .. }
        ));
        // The default (passthrough enabled, nobody asked) installs nothing
        // and names what is missing.
        let Plan::NotRequested { reason } = plan(&facts(true, false, false), false, false) else {
            panic!("the default installs no package");
        };
        assert!(reason.contains("kernel-modules-internal"));
        assert_eq!(
            plan(&facts(true, true, false), false, false),
            Plan::Available
        );
        assert_eq!(
            plan(&facts(false, false, true), false, true),
            Plan::Available
        );
        let Plan::Unavailable { reason } = plan(&facts(false, false, false), false, true) else {
            panic!("another distribution is told, not changed");
        };
        assert!(reason.contains("kernel-modules-internal"));
    }

    #[test]
    fn only_an_explicit_enable_asks_for_the_controller_package() {
        assert!(!explicitly_enabled(include_str!("../../arcen-pier.json")));
        let enabled = |fields| explicitly_enabled(&complete_config(fields));
        assert!(!enabled(""));
        assert!(enabled(r#","usb":{"passthrough":"enabled"}"#));
        assert!(!enabled(r#","usb":{"passthrough":"disabled"}"#));
        // 0.24.0's opt-in still asks for it; a disabled key beside it wins.
        assert!(enabled(r#","usb":{"native_tablet":"enabled"}"#));
        assert!(!enabled(
            r#","usb":{"native_tablet":"enabled","hid_devices":{"enabled":false}}"#
        ));
        assert!(!enabled(
            r#","usb":{"passthrough":"disabled","native_tablet":"enabled"}"#
        ));
        assert!(!enabled(r#","usb":{"hid_devices":{"enabled":true}}"#));
    }

    pub(crate) fn complete_config(extra: &str) -> String {
        format!(
            "{{\"audio\":{{\"enabled\":true,\"compressed\":false}},\
             \"microphone_input\":{{\"enabled\":false}},\"platform\":{{}},\
             \"tls\":{{\"minimum_version\":\"TLS1.3\"}}{extra}}}\n"
        )
    }

    /// v0.24.0's `packaging/linux/arcen-pier.json`: today's template with the
    /// `usb` section it wrote, in place.
    pub(crate) fn v0_24_0_template() -> String {
        let template = include_str!("../../arcen-pier.json");
        let anchor = "  \"logging\": {\n";
        assert_eq!(template.matches(anchor).count(), 1);
        template.replacen(
            anchor,
            &format!("  \"usb\": {{\n    \"native_tablet\": \"disabled\"\n  }},\n{anchor}"),
            1,
        )
    }

    #[test]
    fn an_unedited_installer_template_keeps_passthrough_off_and_says_how_to_turn_it_on() {
        let old = v0_24_0_template();
        assert_eq!(
            installer_template(old.as_bytes()),
            Some("v0.23.0 to v0.24.0")
        );
        // 0.24.0's --no-native-tablet left these exact bytes: the value may
        // be an administrator's, so it is kept.
        assert!(!configured(&old).expect("policy").policy.enabled);
        assert!(!explicitly_enabled(&old));
        let note = template_note(&old).expect("recognised");
        assert!(!note.contains('\n'), "one line: {note}");
        assert!(note.contains("kept off") && note.contains("--usb-passthrough"));
        assert!(note.contains("usb.passthrough = \"enabled\""));
        // A fresh install's template has no usb section: enabled.
        let fresh = include_str!("../../arcen-pier.json");
        assert_eq!(template_note(fresh), None);
        assert!(configured(fresh).expect("policy").policy.enabled);
    }

    #[test]
    fn an_edited_file_keeps_its_deprecated_setting_without_the_template_note() {
        let old = v0_24_0_template();
        for edited in [
            old.replace("\"level\": 0", "\"level\": 1"),
            format!("{old}\n"),
            old.replace('\n', "\r\n"),
        ] {
            assert_eq!(installer_template(edited.as_bytes()), None);
            assert_eq!(template_note(&edited), None);
            let resolved = configured(&edited).expect("policy");
            assert!(!resolved.policy.enabled, "disabled stays");
            assert!(
                resolved
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("usb.native_tablet is deprecated"))
            );
        }
    }

    #[test]
    fn install_attempts_keep_gpg_checking_and_fall_back_to_the_vault() {
        let attempts = install_attempts("5.14.0-611.55.1.el9_7.x86_64", true);
        assert_eq!(attempts.len(), 3);
        for attempt in &attempts {
            assert!(attempt.contains(&"--setopt=gpgcheck=1".to_owned()));
            assert!(attempt.contains(&"--setopt=localpkg_gpgcheck=1".to_owned()));
            assert!(!attempt.iter().any(|arg| arg.contains("nogpgcheck")));
        }
        assert!(attempts[0].contains(&"--enablerepo=devel".to_owned()));
        assert_eq!(
            attempts[0].last().map(String::as_str),
            Some("kernel-modules-internal-5.14.0-611.55.1.el9_7.x86_64")
        );
        assert!(attempts[2].last().is_some_and(|url| {
            url.starts_with("https://dl.rockylinux.org/vault/rocky/9.7/devel/x86_64/os/Packages/k/")
        }));
        let without_devel = install_attempts("5.14.0-611.55.1.el9_7.x86_64", false);
        assert!(!without_devel[0].contains(&"--enablerepo=devel".to_owned()));
        assert_eq!(install_attempts("6.8.0-45-generic", true).len(), 1);
    }

    #[test]
    fn the_devel_repository_is_found_by_its_id() {
        let listing = "repo id    repo name    status\n\
                       baseos     Rocky Linux 10 - BaseOS   enabled\n\
                       devel      Rocky Linux 10 - Devel WARNING! FOR BUILDROOT USE ONLY!  disabled\n\
                       devel-source  Rocky Linux 10 - Devel Source  disabled\n";
        assert!(lists_devel_repository(listing));
        assert!(!lists_devel_repository(
            "repo id\nbaseos x enabled\ndevel-source y\n"
        ));
    }

    #[test]
    fn the_signer_must_be_the_kernels_own() {
        assert!(signer_matches(
            "Rocky Linux kernel signing key\n",
            "Rocky Linux kernel signing key"
        ));
        assert!(!signer_matches("", ""));
        assert!(!signer_matches("Lab MOK", "Rocky Linux kernel signing key"));
    }

    #[test]
    fn the_marker_records_only_well_formed_package_names() {
        let text = render_marker("", "kernel-modules-internal-6.12.0-211.66.1.el10_2.x86_64");
        let text = render_marker(
            &text,
            "kernel-modules-internal-6.12.0-211.72.1.el10_2.x86_64",
        );
        let text = render_marker(
            &text,
            "kernel-modules-internal-6.12.0-211.66.1.el10_2.x86_64",
        );
        assert_eq!(parse_marker(&text).len(), 2);
        assert!(parse_marker("kernel\nkernel-modules-internal-6.1;rm -rf /\nbash\n").is_empty());
    }
}
