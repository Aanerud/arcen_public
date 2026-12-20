// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Shared, platform-parameterized Pier configuration schema.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use arcen_telemetry::{OperationalProfile, QosTargets};

pub mod linux;

/// Common Pier configuration plus one required platform-specific section.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PierConfig<P> {
    #[serde(default)]
    pub listen: ListenConfig,
    #[serde(default)]
    pub tls: TlsConfig,
    #[serde(default)]
    pub capture: CaptureConfig,
    #[serde(default)]
    pub video: VideoConfig,
    pub audio: AudioConfig,
    pub microphone_input: MicrophoneInputConfig,
    #[serde(default)]
    pub clipboard: ClipboardConfig,
    #[serde(default)]
    pub auth: AuthConfig,
    #[serde(default)]
    pub redirection: RedirectionConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
    /// Multi-monitor policy common to every Pier (`multi_monitor`); see
    /// [`crate::operator_policy::resolve_multi_monitor`].
    #[serde(default)]
    pub multi_monitor: MultiMonitorConfig,
    /// Linux headless Wayland desktop policy.
    #[serde(default)]
    pub wayland: WaylandConfig,
    /// USB passthrough from a Deck: Native tablet and HID devices.
    #[serde(default)]
    pub usb: UsbConfig,
    /// What the desk shows and accepts while a Deck is attached.
    #[serde(default)]
    pub privacy: PrivacyConfig,
    /// Where this Pier's clock is checked, so frame times can be compared
    /// with a Deck's (ADR 0035). Absent: nothing changes.
    #[serde(default)]
    pub time: TimeConfig,
    /// Whether a Deck user may share a display through the paired broker
    /// (`sharing`, ADR 0037). Absent: allowed.
    #[serde(default)]
    pub sharing: SharingPolicy,
    pub platform: P,
}

/// The administrator's `sharing` key (ADR 0037): whether a Deck user in a
/// session through the paired broker may share a display. `blocked` shows the
/// Deck's Share button disabled with a reason and ends every live share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SharingPolicy {
    #[default]
    Allowed,
    Blocked,
}

/// Clock policy (`time`).
///
/// `time.ntp_server` names the NTP server this Pier's operating-system clock
/// is checked against. The Pier never sets the clock: it asks the server what
/// time it is, compares that with its own clock, and states in its hello
/// whether the two agree. A Deck that checks against the same server can then
/// show an encoder-output-to-decode latency estimate. Absent, nothing is checked and no frame
/// carries a time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TimeConfig {
    /// `time.ntp_server`: a host name or address, with an optional port.
    #[serde(deserialize_with = "valid_ntp_server")]
    pub ntp_server: Option<String>,
}

fn valid_ntp_server<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    match Option::<String>::deserialize(deserializer)? {
        Some(server) if !arcen_telemetry::clock::is_valid_server(&server) => {
            Err(serde::de::Error::custom(
                "time.ntp_server must be a host name or address of at most 255 characters, \
                 without spaces",
            ))
        }
        other => Ok(other.map(|server| server.trim().to_owned())),
    }
}

/// Multi-monitor policy every Pier reads (`multi_monitor`). Each key is
/// optional; a Pier still reads its earlier `platform.multi_monitor` keys,
/// and a key set in both places must agree. Which monitors and adapters
/// are used, and what the host can prove it serves, stay with the Pier.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MultiMonitorConfig {
    /// `false` turns multi-monitor off. `true` permits it; the Pier still
    /// offers it only where it proves it can serve several monitors.
    /// Absent: the Pier's built-in default.
    pub enabled: Option<bool>,
    /// The most monitors offered to a Deck, from 1 to the protocol limit.
    pub max_monitors: Option<u8>,
    /// The most hardware encoder sessions (NVENC) multi-monitor opens at
    /// once; absent: measured at run time. Linux and Windows.
    pub encoder_session_limit: Option<u8>,
    /// Whether monitors that allow 4:2:0 may use the software encoder when
    /// the hardware sessions run out. Linux and Windows.
    pub allow_software_fallback: Option<bool>,
}

/// Privacy policy (`privacy`).
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PrivacyConfig {
    /// `on`, or absent: each Deck's user chooses (private by default);
    /// while a private Deck is attached to a desktop the desk's monitors
    /// show, those monitors are blanked and the desk's keyboard and mouse
    /// blocked as far as the Pier can, and what it cannot do is reported to
    /// the Deck, never refused. `required`: always private, and a desk that
    /// cannot be made private refuses the attachment (or ends it). `off`:
    /// the desk stays live (logged at start and shown on the Deck). See
    /// [`crate::console_session::desk_privacy::DeskPrivacyPolicy`].
    pub desk: Option<crate::console_session::desk_privacy::DeskPrivacySetting>,
}

impl PrivacyConfig {
    /// The effective desk privacy policy.
    #[must_use]
    pub const fn desk_policy(self) -> crate::console_session::desk_privacy::DeskPrivacyPolicy {
        crate::console_session::desk_privacy::DeskPrivacyPolicy::resolve(self.desk)
    }
}

/// USB passthrough policy (`usb`).
///
/// `usb.passthrough` is the one administrator switch: `"enabled"` (the
/// default when absent, on every Pier) or `"disabled"`, which turns off all
/// USB forwarding on the Pier: Native tablet and every forwarded HID device.
/// Which devices can be forwarded is never configured: the shared classifier
/// ([`arcen_usb_bridge::classify_claimed_device`]) is the only filter.
/// Resolve with [`Self::passthrough`].
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UsbConfig {
    /// `usb.passthrough`; absent: enabled.
    pub passthrough: Option<UsbPassthroughSetting>,
    /// Deprecated `usb.native_tablet` (0.24): still accepted so an upgraded
    /// Pier parses its configuration; `"disabled"` turns passthrough off,
    /// `"enabled"` has no effect. Read only through [`Self::passthrough`].
    pub native_tablet: Option<UsbPassthroughSetting>,
    /// Deprecated `usb.hid_devices` (0.24): `enabled: false` turns
    /// passthrough off, and so does an `allow`, `deny` or `max_devices`
    /// restriction `usb.passthrough` cannot express, unless
    /// `usb.passthrough` is written. Read only through [`Self::passthrough`].
    pub hid_devices: Option<DeprecatedHidDevices>,
}

/// The deprecated `usb.hid_devices` section, accepted for upgrades:
/// `enabled`, and whether a restriction is written (its values are not
/// read).
/// A restriction key counts as written whatever its value, `null`
/// included: a written restriction holds passthrough off.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeprecatedHidDevices {
    pub enabled: Option<bool>,
    #[serde(deserialize_with = "written")]
    allow: bool,
    #[serde(deserialize_with = "written")]
    deny: bool,
    #[serde(deserialize_with = "written")]
    max_devices: bool,
}

/// `true` for any value, `null` included; an absent key keeps the default.
fn written<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    UniqueKeys::deserialize(deserializer).map(|_| true)
}

/// Any value, read and discarded, refused when an object in it, at any
/// depth, writes a key twice: a reader that kept the last value would see
/// a document other than the one the Pier refuses.
struct UniqueKeys;

impl<'de> Deserialize<'de> for UniqueKeys {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = UniqueKeys;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("any value without a key written twice")
            }

            fn visit_bool<E>(self, _: bool) -> Result<UniqueKeys, E> {
                Ok(UniqueKeys)
            }

            fn visit_i64<E>(self, _: i64) -> Result<UniqueKeys, E> {
                Ok(UniqueKeys)
            }

            fn visit_u64<E>(self, _: u64) -> Result<UniqueKeys, E> {
                Ok(UniqueKeys)
            }

            fn visit_f64<E>(self, _: f64) -> Result<UniqueKeys, E> {
                Ok(UniqueKeys)
            }

            fn visit_str<E>(self, _: &str) -> Result<UniqueKeys, E> {
                Ok(UniqueKeys)
            }

            fn visit_unit<E>(self) -> Result<UniqueKeys, E> {
                Ok(UniqueKeys)
            }

            fn visit_none<E>(self) -> Result<UniqueKeys, E> {
                Ok(UniqueKeys)
            }

            fn visit_some<D: serde::Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<UniqueKeys, D::Error> {
                UniqueKeys::deserialize(deserializer)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<UniqueKeys, A::Error> {
                while seq.next_element::<UniqueKeys>()?.is_some() {}
                Ok(UniqueKeys)
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<UniqueKeys, A::Error> {
                let mut keys = std::collections::BTreeSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !keys.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!(
                            "the key `{key}` is written twice"
                        )));
                    }
                    map.next_value::<UniqueKeys>()?;
                }
                Ok(UniqueKeys)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

impl DeprecatedHidDevices {
    /// The restrictions written (`allow`, `deny`, `max_devices`), which
    /// `usb.passthrough` cannot express.
    #[must_use]
    pub fn restrictions(&self) -> Vec<&'static str> {
        [
            ("allow", self.allow),
            ("deny", self.deny),
            ("max_devices", self.max_devices),
        ]
        .into_iter()
        .filter_map(|(key, written)| written.then_some(key))
        .collect()
    }
}

/// The administrator's USB passthrough choice (`usb.passthrough`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UsbPassthroughSetting {
    Enabled,
    Disabled,
}

/// Where the effective USB passthrough decision came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsbPassthroughSource {
    /// Nothing configured: enabled, on every Pier.
    #[default]
    Default,
    /// `usb.passthrough` in the Pier configuration.
    Config,
    /// A deprecated key (`usb.native_tablet = "disabled"` or
    /// `usb.hid_devices.enabled = false`) turned it off.
    DeprecatedKey,
}

/// The reason a Deck is given, for Native tablet and for HID device
/// forwarding alike, when an administrator turned USB passthrough off.
pub const USB_PASSTHROUGH_DISABLED_REASON: &str = "USB passthrough is disabled on this host by \
     its administrator (usb.passthrough is \"disabled\" in the Pier configuration)";

/// The effective USB passthrough decision, the same on every Pier. Whether
/// a host can provide Native tablet or device forwarding is a separate
/// fact ([`Self::offer`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct UsbPassthroughPolicy {
    pub enabled: bool,
    pub source: UsbPassthroughSource,
}

impl Default for UsbPassthroughPolicy {
    /// Enabled: no `usb` configuration.
    fn default() -> Self {
        Self {
            enabled: true,
            source: UsbPassthroughSource::Default,
        }
    }
}

/// The resolved policy and the warnings a Pier logs once at start (each
/// deprecated key present, a conflict between keys).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResolvedUsbPassthrough {
    pub policy: UsbPassthroughPolicy,
    pub warnings: Vec<String>,
}

impl UsbConfig {
    /// The `usb` section of a whole Pier configuration document, read from
    /// the document's own deserializer (for JSON, over its bytes) the way a
    /// Pier reads it: typed, and a key written twice anywhere in the
    /// document is refused, as the Pier refuses it, not resolved to its last
    /// value. Other sections are otherwise not checked (their types are the
    /// Pier's). Absent: the default.
    ///
    /// # Errors
    ///
    /// The document is not a map, or its `usb` section would make a Pier
    /// refuse the configuration.
    pub fn from_document<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        struct Document;
        impl<'de> serde::de::Visitor<'de> for Document {
            type Value = UsbConfig;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a Pier configuration object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<UsbConfig, A::Error> {
                let mut usb = None;
                let mut seen = std::collections::BTreeSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key != "usb" {
                        if !seen.insert(key.clone()) {
                            return Err(serde::de::Error::custom(format!(
                                "the key `{key}` is written twice"
                            )));
                        }
                        map.next_value::<UniqueKeys>()?;
                    } else if usb.is_some() {
                        return Err(serde::de::Error::duplicate_field("usb"));
                    } else {
                        usb = Some(map.next_value::<UsbConfig>()?);
                    }
                }
                Ok(usb.unwrap_or_default())
            }
        }
        deserializer.deserialize_map(Document)
    }

    /// Resolves `usb.passthrough` and the deprecated keys once, for every
    /// Pier: `usb.passthrough` wins when written; otherwise a deprecated
    /// `usb.native_tablet = "disabled"` or `usb.hid_devices.enabled = false`
    /// turns passthrough off, and so does a `usb.hid_devices` `allow`,
    /// `deny` or `max_devices` restriction, because the one switch cannot
    /// express it and an upgrade must never forward a device the
    /// administrator restricted; otherwise it is enabled. Each deprecated
    /// key present gives one warning naming `usb.passthrough`, and a
    /// deprecated key whose `enabled` value disagrees with `usb.passthrough`
    /// one more.
    #[must_use]
    pub fn passthrough(&self) -> ResolvedUsbPassthrough {
        let mut warnings = Vec::new();
        // What each deprecated key says: `Some(false)` turns passthrough
        // off; `Some(true)` has no effect but can conflict.
        let mut deprecated: Vec<(&str, Option<bool>)> = Vec::new();
        // Restrictions the one switch cannot express hold passthrough off
        // unless `usb.passthrough` is written.
        let mut restricted = false;
        if let Some(setting) = self.native_tablet {
            let value = match setting {
                UsbPassthroughSetting::Enabled => "enabled",
                UsbPassthroughSetting::Disabled => "disabled",
            };
            warnings.push(format!(
                "usb.native_tablet is deprecated: use usb.passthrough (\"enabled\" or \
                 \"disabled\") instead; usb.native_tablet = \"{value}\" is read as {}",
                if setting == UsbPassthroughSetting::Disabled {
                    "usb.passthrough = \"disabled\""
                } else {
                    "no setting"
                }
            ));
            deprecated.push((
                "usb.native_tablet",
                Some(setting == UsbPassthroughSetting::Enabled),
            ));
        }
        if let Some(section) = self.hid_devices {
            let restrictions = section.restrictions();
            let off = section.enabled == Some(false);
            let held = !off && !restrictions.is_empty() && self.passthrough.is_none();
            restricted |= held;
            warnings.push(format!(
                "usb.hid_devices is deprecated: use usb.passthrough (\"enabled\" or \
                 \"disabled\") instead; usb.hid_devices is read as {}{}",
                if off || held {
                    "usb.passthrough = \"disabled\""
                } else {
                    "no setting"
                },
                match (restrictions.is_empty(), held) {
                    (true, _) => String::new(),
                    (false, true) => format!(
                        "; USB passthrough stays off because its {} restricted which devices \
                         are forwarded, which usb.passthrough cannot express; to accept \
                         forwarding every device the shared classifier admits (at most {}), \
                         set usb.passthrough = \"enabled\"",
                        restrictions.join(", "),
                        arcen_usb_bridge::MAX_HID_FORWARD_DEVICES
                    ),
                    (false, false) => format!(
                        "; its {} no longer apply (the shared classifier decides which devices \
                         can be forwarded)",
                        restrictions.join(", ")
                    ),
                }
            ));
            deprecated.push(("usb.hid_devices", section.enabled));
        }
        let policy = if let Some(setting) = self.passthrough {
            let enabled = setting == UsbPassthroughSetting::Enabled;
            for (key, asks) in &deprecated {
                if asks.is_some_and(|asks| asks != enabled) {
                    warnings.push(format!(
                        "{key} conflicts with usb.passthrough = \"{}\"; usb.passthrough wins",
                        if enabled { "enabled" } else { "disabled" }
                    ));
                }
            }
            UsbPassthroughPolicy {
                enabled,
                source: UsbPassthroughSource::Config,
            }
        } else if restricted || deprecated.iter().any(|(_, asks)| *asks == Some(false)) {
            UsbPassthroughPolicy {
                enabled: false,
                source: UsbPassthroughSource::DeprecatedKey,
            }
        } else {
            UsbPassthroughPolicy::default()
        };
        ResolvedUsbPassthrough { policy, warnings }
    }
}

impl UsbPassthroughPolicy {
    /// Why USB passthrough is off ([`USB_PASSTHROUGH_DISABLED_REASON`]),
    /// in words shown to a Deck user for Native tablet and for HID device
    /// forwarding alike; `None` when it is on.
    #[must_use]
    pub const fn disabled_reason(self) -> Option<&'static str> {
        if self.enabled {
            None
        } else {
            Some(USB_PASSTHROUGH_DISABLED_REASON)
        }
    }

    /// What a Pier offers: the administrator's refusal when passthrough is
    /// off, otherwise whether this host can provide the capability
    /// (`capability`, with its own reason). Every Pier advertises and
    /// negotiates exactly this for Native tablet and for device forwarding,
    /// so an administrator's `disabled` wins over any capability.
    ///
    /// # Errors
    ///
    /// The reason the capability is not offered, in words a Deck shows its
    /// user.
    pub fn offer(self, capability: Result<(), String>) -> Result<(), String> {
        match self.disabled_reason() {
            Some(reason) => Err(reason.to_owned()),
            None => capability,
        }
    }

    /// The warning a Pier logs when the administrator explicitly wrote
    /// `usb.passthrough = "enabled"` and this host cannot provide `what`
    /// (`capability` holds the reason); `None` otherwise, so an explicit
    /// setting is never silently without effect.
    #[must_use]
    pub fn unprovidable_warning(
        self,
        what: &str,
        capability: &Result<(), String>,
    ) -> Option<String> {
        match (self.enabled, self.source, capability) {
            (true, UsbPassthroughSource::Config, Err(reason)) => Some(format!(
                "usb.passthrough is \"enabled\" but this Pier cannot provide {what}: {reason}"
            )),
            _ => None,
        }
    }

    /// The device-forwarding policy the shared admission applies: every
    /// device the classifier admits, up to
    /// [`arcen_usb_bridge::MAX_HID_FORWARD_DEVICES`] at once, or none when
    /// passthrough is off.
    ///
    /// # Panics
    ///
    /// Never: `{"enabled": false}` is a valid policy (pinned by this
    /// module's tests).
    #[must_use]
    pub fn hid_forward_policy(self) -> arcen_usb_bridge::HidForwardPolicy {
        use serde::de::value::{Error, MapDeserializer};
        if self.enabled {
            return arcen_usb_bridge::HidForwardPolicy::default();
        }
        // The policy's own parser builds `{"enabled": false}`: the
        // forwarding policy keeps its one definition in `arcen-usb-bridge`.
        let fields = MapDeserializer::<_, Error>::new(std::iter::once(("enabled", Off)));
        arcen_usb_bridge::HidForwardPolicy::deserialize(fields).unwrap_or_else(|error| {
            unreachable!("a forwarding policy that is only disabled is always valid: {error}")
        })
    }
}

/// `false` for an `Option<bool>` field, without a JSON parser.
struct Off;

impl<'de> serde::Deserializer<'de> for Off {
    type Error = serde::de::value::Error;

    fn deserialize_any<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        visitor.visit_bool(false)
    }

    fn deserialize_option<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        visitor.visit_some(self)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf
        unit unit_struct newtype_struct seq tuple tuple_struct map struct enum identifier
        ignored_any
    }
}

impl serde::de::IntoDeserializer<'_, serde::de::value::Error> for Off {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

/// Linux headless Wayland desktop policy (`wayland`).
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WaylandConfig {
    /// `run` (default): GNOME's first-login assistant and welcome tour run
    /// as on a GDM login. `skip`: Arcen sets GNOME's own completion markers
    /// for the user before the desktop starts, so neither opens. See
    /// [`crate::desktop_session::first_login`].
    pub first_login_setup: crate::desktop_session::first_login::FirstLoginSetup,
    /// Lab only (default `false`): give each headless Wayland session a
    /// virtual tablet on a private udev seat, for a compositor built with
    /// the headless-input lab patch (see `arcen_input::seat_pen`). Not for
    /// production: it needs a patched Mutter and grants the session user
    /// its own virtual pen's event node.
    pub lab_seat_pen: bool,
    /// `auto` (default): a desktop runs its compositor natively on its own
    /// logind seat, with a real pen, when the host's qualification proved
    /// it and the seat can be built; otherwise headless, with the reason
    /// logged. `native_seat`: always native, or the desktop is refused.
    /// `headless`: never native. See [`crate::native_seat`].
    pub session_mode: crate::native_seat::SessionMode,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ListenConfig {
    pub host: Option<String>,
    /// Canonical direct-session QUIC UDP port.
    pub port: Option<u16>,
    /// Deprecated pre-QUIC-default alias retained for in-place config
    /// migration. When present, product Piers prefer this value over `port`.
    pub quic_port: Option<u16>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TlsConfig {
    pub mode: Option<String>,
    #[serde(alias = "certificate")]
    pub cert: Option<String>,
    #[serde(alias = "private_key")]
    pub key: Option<String>,
    pub minimum_version: Option<String>,
    pub disabled_cipher_suites: Vec<String>,
    pub expiry_warning_days: Option<u64>,
    pub expected_sans: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureConfig {
    pub binary: Option<String>,
    /// Linux desktop provider: `auto` (default, chosen from host facts),
    /// or the operator override `xorg` or `wayland`. Unknown tokens fail
    /// configuration loading; every Pier must also call
    /// [`CaptureConfig::desktop_provider_for`] so a value it cannot honour is
    /// refused rather than ignored. See [`crate::desktop_provider`].
    pub provider: Option<crate::desktop_provider::ProviderPreference>,
    /// Linux headless Wayland: the qualification record this Pier reads and
    /// `arcen-pier wayland qualify` writes. Unset (the default) is the
    /// production record; a development Pier names its own so it never
    /// reads or overwrites the installed service's. See
    /// [`crate::wayland_qualification::QualificationTarget`].
    pub wayland_qualification_record: Option<String>,
    /// Linux headless Wayland: whether the Pier re-qualifies the host
    /// itself at start when an update made its record stale (default
    /// `true`); `false` only refuses, naming the command. See
    /// [`crate::wayland_qualification::auto_requalify_decision`].
    pub wayland_auto_requalify: Option<bool>,
    /// Linux headless Wayland: the prefix GNOME Shell or Mutter is installed
    /// in (`<prefix>/bin/gnome-shell`). Unset (the default) is the
    /// distribution's `/usr`; a side-by-side install such as
    /// `/opt/arcen-gnome/51` is used only by Arcen's sessions. See
    /// [`crate::compositor_prefix::CompositorPrefix`].
    pub wayland_compositor_prefix: Option<String>,
}

impl CaptureConfig {
    /// The configured provider preference, validated for `platform`.
    ///
    /// # Errors
    ///
    /// See [`crate::desktop_provider::validate_desktop_provider_for`].
    pub const fn desktop_provider_for(
        &self,
        platform: crate::desktop_provider::PierPlatform,
    ) -> Result<
        crate::desktop_provider::ProviderPreference,
        crate::desktop_provider::DesktopProviderConfigError,
    > {
        crate::desktop_provider::validate_desktop_provider_for(platform, self.provider)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VideoConfig {
    pub codec: Option<String>,
    pub chroma: Option<String>,
    pub bit_depth: Option<String>,
    pub color_range: Option<String>,
    pub color_matrix: Option<String>,
    pub color_policy: Option<String>,
    /// Damage-driven QP biasing: `off` (default), `on`, or `neutral`.
    ///
    /// Operator-owned rather than client-negotiated: it redistributes bits
    /// within a frame without changing the format a client decodes, so there
    /// is nothing to negotiate. See `docs/architecture/qp-maps.md`.
    pub qp_map: Option<QpMapConfig>,
    /// How the captured desktop's pixels are encoded where the platform
    /// cannot report it (Linux Xorg): `sdr` (default) or `rec2100-pq`, the
    /// operator's promise that a colour-managed application writes Rec.2100
    /// PQ code values into the desktop.
    pub desktop_encoding: Option<String>,
    /// The depth a Linux Xorg desktop is created at: `auto` (default; 30
    /// only for a desktop created by a ten-bit session or declared
    /// `rec2100-pq`, 24 otherwise), `24`, or `30`. Fixed for the desktop's
    /// whole life. Other hosts ignore it.
    pub x11_desktop_depth: Option<String>,
    /// Exact still image (lossless refinement, ADR 0016): `enabled` or
    /// absent lets the Pier refine a still picture to the source's exact
    /// pixels for a Deck that asks for it, on a contract that allows it;
    /// `disabled`: never. See [`LosslessRefinementSetting`].
    pub lossless_refinement: Option<LosslessRefinementSetting>,
    pub variant: Option<String>,
    pub fps: Option<u32>,
    pub encoder: Option<String>,
    /// How the software pipeline spends the host (`video.software`).
    pub software: Option<SoftwareVideoConfig>,
}

impl VideoConfig {
    /// `video.software.cpu_share`, when the administrator set it.
    #[must_use]
    pub fn software_cpu_share_percent(&self) -> Option<u8> {
        self.software
            .and_then(|software| software.cpu_share)
            .map(CpuSharePercent::percent)
    }
}

/// `video.software`: how the software (canvas) pipeline spends the host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SoftwareVideoConfig {
    /// The share of the host's logical cores the software pipeline may
    /// spend, a whole percentage from 1 to 100. Absent: 50 (the shared
    /// default, `arcen_media::canvas::DEFAULT_CPU_SHARE_PERCENT`).
    pub cpu_share: Option<CpuSharePercent>,
}

/// A whole percentage from 1 to 100, refused at load otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CpuSharePercent(u8);

impl CpuSharePercent {
    /// The percentage.
    #[must_use]
    pub const fn percent(self) -> u8 {
        self.0
    }
}

impl<'de> Deserialize<'de> for CpuSharePercent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = u64::deserialize(deserializer)?;
        u8::try_from(value)
            .ok()
            .filter(|percent| (1..=100).contains(percent))
            .map(Self)
            .ok_or_else(|| {
                serde::de::Error::custom(format!(
                    "Pier config video.software.cpu_share {value}: expected a whole percentage from 1 to 100"
                ))
            })
    }
}

/// The administrator's exact-still-image choice (`video.lossless_refinement`).
///
/// On unless an administrator turns it off. It engages only when a Deck
/// asks for it and the shared plan (`arcen_media::refine::resolve_refine_plan`)
/// allows the session's contract (Grading or HDR, 4:4:4 ten-bit, a CPU
/// refine source); it spends spare bandwidth only while the picture is
/// still. Every other session reports why it is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LosslessRefinementSetting {
    #[default]
    Enabled,
    Disabled,
}

impl LosslessRefinementSetting {
    /// Resolves the optional key: absent means [`Self::Enabled`].
    #[must_use]
    pub fn resolve(setting: Option<Self>) -> bool {
        matches!(setting.unwrap_or_default(), Self::Enabled)
    }
}

/// Whether a remote session leaves the host's own speakers audible.
///
/// This is separate from whether audio is *transmitted*. Someone sitting at
/// the host machine hearing the remote user's audio is a privacy failure
/// regardless of what the network is carrying, so the default silences local
/// playback for the whole session even when redirection is switched off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalPlayback {
    /// Local speakers stay silent for the duration of the session.
    #[default]
    Muted,
    /// Local speakers keep working. The operator asked for this explicitly.
    Audible,
}

/// Operator QP-map policy, either one policy for every served pipeline or a
/// per-pipeline object whose missing entries fall back to the contract default.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum QpMapConfig {
    Single(String),
    PerPipeline(BTreeMap<String, String>),
}

impl QpMapConfig {
    const POLICIES: &'static [&'static str] = &["off", "on", "neutral"];
    const PIPELINES: &'static [&'static str] =
        &["auto", "speed", "grading", "hdr", "software", "custom"];

    /// Validates all configured keys/tokens and returns a selected token for
    /// the served pipeline. Missing object keys resolve to the pipeline
    /// contract default, which is currently `off` for every pipeline.
    ///
    /// # Errors
    ///
    /// Returns a config-shaped error naming the bad key/token and allowed
    /// values.
    pub fn effective_token(&self, served_pipeline: &str) -> Result<&str, String> {
        match self {
            Self::Single(token) => {
                let token = Self::normalize_policy(token, "video.qp_map")?;
                Ok(token)
            }
            Self::PerPipeline(map) => {
                for (key, value) in map {
                    Self::normalize_pipeline_key(key)?;
                    Self::normalize_policy(value, &format!("video.qp_map.{key}"))?;
                }
                let served = served_pipeline.to_ascii_lowercase();
                let Some(token) = map.get(served.as_str()) else {
                    return Ok("off");
                };
                let token = Self::normalize_policy(token, &format!("video.qp_map.{served}"))?;
                Ok(token)
            }
        }
    }

    fn normalize_policy<'a>(value: &'a str, key: &str) -> Result<&'a str, String> {
        let token = value.trim();
        if Self::POLICIES.contains(&token) {
            Ok(token)
        } else {
            Err(format!(
                "Pier config {key} {value:?}: expected one of {}",
                Self::POLICIES.join(", ")
            ))
        }
    }

    fn normalize_pipeline_key(key: &str) -> Result<(), String> {
        if Self::PIPELINES.contains(&key) {
            Ok(())
        } else {
            Err(format!(
                "Pier config video.qp_map key {key:?}: expected one of {}",
                Self::PIPELINES.join(", ")
            ))
        }
    }
}

impl LocalPlayback {
    /// Returns whether the host must hold a mute lease for the session.
    #[must_use]
    pub const fn requires_mute(self) -> bool {
        matches!(self, Self::Muted)
    }

    /// The configuration token, also used on helper command lines.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Muted => "muted",
            Self::Audible => "audible",
        }
    }

    /// Parses [`Self::token`].
    #[must_use]
    pub fn from_token(token: &str) -> Option<Self> {
        match token {
            "muted" => Some(Self::Muted),
            "audible" => Some(Self::Audible),
            _ => None,
        }
    }
}

/// Required host authority for host-to-Deck audio.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioConfig {
    pub enabled: bool,
    /// `true` forces the documented Opus policy; `false` forces PCM.
    pub compressed: bool,
    /// Whether the host's own speakers stay audible during a session.
    ///
    /// Absent in existing configurations, which is why it carries a default
    /// rather than becoming a required field: an operator upgrading a host
    /// must not have it refuse to start. The default is the safe direction.
    #[serde(default)]
    pub local_playback: LocalPlayback,
}

/// Required host authority for Deck-to-host microphone publication.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MicrophoneInputConfig {
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClipboardConfig {
    pub direction: Option<String>,
    pub content: Option<String>,
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuthConfig {
    pub disclaimer: DisclaimerConfig,
    pub reconnect_window_secs: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DisclaimerConfig {
    pub enabled: bool,
    pub locale: Option<String>,
    pub directory: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RedirectionConfig {
    pub timezone: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct LoggingConfig {
    /// Canonical cumulative operational profile.
    pub level: Option<OperationalProfile>,
    /// One-release compatibility input using the old numeric semantics.
    pub verbosity: Option<u8>,
    pub retention_days: Option<u16>,
    /// Size at which the active log file is rotated, in MiB (1 to 4194304);
    /// absent: 32. See [`crate::operator_policy::resolve_logging`].
    pub rotate_mb: Option<u64>,
    /// The canonical log file, an absolute path; Linux only.
    pub managed_log: Option<String>,
    pub qos_targets: QosTargets,
}

impl LoggingConfig {
    /// Resolves canonical, migrated legacy, or production-default policy.
    ///
    /// # Errors
    ///
    /// Returns an error for manually constructed conflicting or invalid legacy
    /// fields. Deserialization rejects these states before construction.
    pub const fn resolved_profile(&self) -> Result<ResolvedLoggingProfile, LoggingProfileError> {
        if self.level.is_some() && self.verbosity.is_some() {
            return Err(LoggingProfileError::ConflictingFields);
        }
        if let Some(level) = self.level {
            Ok(ResolvedLoggingProfile {
                profile: level,
                source: LoggingProfileSource::Level,
            })
        } else if let Some(verbosity) = self.verbosity {
            let profile = match verbosity {
                0 => OperationalProfile::Error,
                1 => OperationalProfile::Info,
                2 | 3 => OperationalProfile::Debug,
                _ => return Err(LoggingProfileError::InvalidLegacyVerbosity(verbosity)),
            };
            Ok(ResolvedLoggingProfile {
                profile,
                source: LoggingProfileSource::LegacyVerbosity,
            })
        } else {
            Ok(ResolvedLoggingProfile {
                profile: OperationalProfile::Critical,
                source: LoggingProfileSource::ProductionDefault,
            })
        }
    }
}

impl<'de> Deserialize<'de> for LoggingConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = LoggingConfigRaw::deserialize(deserializer)?;
        if raw.level.is_some() && raw.verbosity.is_some() {
            return Err(serde::de::Error::custom(
                "logging.level and legacy logging.verbosity are mutually exclusive",
            ));
        }
        let level = raw
            .level
            .map(OperationalProfile::try_from)
            .transpose()
            .map_err(serde::de::Error::custom)?;
        if raw.verbosity.is_some_and(|value| value > 3) {
            return Err(serde::de::Error::custom(
                "legacy logging.verbosity is outside 0..=3",
            ));
        }
        Ok(Self {
            level,
            verbosity: raw.verbosity,
            retention_days: raw.retention_days,
            rotate_mb: raw.rotate_mb,
            managed_log: raw.managed_log,
            qos_targets: raw.qos_targets,
        })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct LoggingConfigRaw {
    level: Option<u8>,
    verbosity: Option<u8>,
    retention_days: Option<u16>,
    rotate_mb: Option<u64>,
    managed_log: Option<String>,
    qos_targets: QosTargets,
}

/// Origin of the effective logging profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoggingProfileSource {
    /// Canonical `logging.level`.
    Level,
    /// Migrated one-release `logging.verbosity`.
    LegacyVerbosity,
    /// Built-in production Level 0.
    ProductionDefault,
}

#[cfg(test)]
mod qp_map_tests {
    use super::*;

    #[test]
    fn qp_map_string_form_applies_to_every_pipeline() {
        let config: QpMapConfig = serde_json::from_str(r#""on""#).unwrap();
        assert_eq!(config.effective_token("auto"), Ok("on"));
        assert_eq!(config.effective_token("hdr"), Ok("on"));
    }

    #[test]
    fn qp_map_object_form_resolves_served_pipeline_and_defaults_missing_to_off() {
        let config: QpMapConfig =
            serde_json::from_str(r#"{"auto":"on","speed":"neutral","hdr":"off"}"#).unwrap();
        assert_eq!(config.effective_token("auto"), Ok("on"));
        assert_eq!(config.effective_token("speed"), Ok("neutral"));
        assert_eq!(config.effective_token("hdr"), Ok("off"));
        assert_eq!(config.effective_token("grading"), Ok("off"));
    }

    #[test]
    fn qp_map_bad_token_and_unknown_key_name_allowed_values() {
        let bad_token: QpMapConfig = serde_json::from_str(r#"{"auto":"maybe"}"#).unwrap();
        assert!(
            bad_token
                .effective_token("auto")
                .unwrap_err()
                .contains("video.qp_map.auto")
        );
        let bad_key: QpMapConfig = serde_json::from_str(r#"{"cinema":"on"}"#).unwrap();
        assert!(
            bad_key
                .effective_token("cinema")
                .unwrap_err()
                .contains("expected one of auto, speed, grading, hdr, software, custom")
        );
    }
}

/// Effective profile and its configuration source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedLoggingProfile {
    /// Effective cumulative profile.
    pub profile: OperationalProfile,
    /// Configuration source.
    pub source: LoggingProfileSource,
}

/// Invalid manually constructed logging profile fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoggingProfileError {
    /// Canonical and legacy fields were both supplied.
    ConflictingFields,
    /// Legacy numeric value was outside `0..=3`.
    InvalidLegacyVerbosity(u8),
}

impl std::fmt::Display for LoggingProfileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConflictingFields => {
                formatter.write_str("logging.level and logging.verbosity conflict")
            }
            Self::InvalidLegacyVerbosity(value) => {
                write!(
                    formatter,
                    "legacy logging.verbosity {value} is outside 0..=3"
                )
            }
        }
    }
}

impl std::error::Error for LoggingProfileError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct TestPlatform {
        name: String,
    }

    #[test]
    fn audio_and_microphone_choices_are_required() {
        for document in [
            r#"{"microphone_input":{"enabled":false},"platform":{"name":"test"}}"#,
            r#"{"audio":{"enabled":true,"compressed":false},"platform":{"name":"test"}}"#,
        ] {
            assert!(serde_json::from_str::<PierConfig<TestPlatform>>(document).is_err());
        }
    }

    #[test]
    fn time_ntp_server_is_optional_and_must_name_a_server() {
        let base = r#""audio":{"enabled":false,"compressed":false},
            "microphone_input":{"enabled":false},"platform":{"name":"test"}"#;
        let parse = |time: &str| {
            serde_json::from_str::<PierConfig<TestPlatform>>(&format!("{{{time}{base}}}"))
        };
        assert_eq!(parse("").expect("without time").time.ntp_server, None);
        assert_eq!(
            parse(r#""time":{"ntp_server":" time.example.internal "},"#)
                .expect("a named server")
                .time
                .ntp_server
                .as_deref(),
            Some("time.example.internal")
        );
        for bad in [r#""""#, r#""two words""#, "5"] {
            assert!(
                parse(&format!(r#""time":{{"ntp_server":{bad}}},"#)).is_err(),
                "{bad}"
            );
        }
        assert!(parse(r#""time":{"server":"x"},"#).is_err());
    }

    #[test]
    fn desk_privacy_is_on_by_default_and_only_on_off_or_required_parse() {
        use crate::console_session::desk_privacy::DeskPrivacyMode;
        let base = r#""audio":{"enabled":false,"compressed":false},
            "microphone_input":{"enabled":false},"platform":{"name":"test"}"#;
        let default: PierConfig<TestPlatform> =
            serde_json::from_str(&format!("{{{base}}}")).expect("config without privacy");
        assert_eq!(
            default.privacy.desk_policy().mode,
            DeskPrivacyMode::FollowDeck
        );
        for (token, mode) in [
            ("on", DeskPrivacyMode::FollowDeck),
            ("off", DeskPrivacyMode::Off),
            ("required", DeskPrivacyMode::Required),
        ] {
            let parsed: PierConfig<TestPlatform> =
                serde_json::from_str(&format!(r#"{{"privacy":{{"desk":"{token}"}},{base}}}"#))
                    .expect(token);
            assert_eq!(parsed.privacy.desk_policy().mode, mode, "{token}");
        }
        for bad in [
            r#"{"desk":"false"}"#,
            r#"{"desk":false}"#,
            r#"{"desk":"dim"}"#,
            r#"{"desk":"Required"}"#,
            r#"{"desk":"strict"}"#,
            r#"{"monitors":"off"}"#,
        ] {
            assert!(
                serde_json::from_str::<PierConfig<TestPlatform>>(&format!(
                    r#"{{"privacy":{bad},{base}}}"#
                ))
                .is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn first_login_setup_defaults_to_run_and_rejects_unknown_tokens() {
        use crate::desktop_session::first_login::FirstLoginSetup;
        let base = r#""audio":{"enabled":false,"compressed":false},
            "microphone_input":{"enabled":false},"platform":{"name":"test"}"#;
        let default: PierConfig<TestPlatform> =
            serde_json::from_str(&format!("{{{base}}}")).expect("config without wayland");
        assert_eq!(default.wayland.first_login_setup, FirstLoginSetup::Run);
        let skip: PierConfig<TestPlatform> = serde_json::from_str(&format!(
            r#"{{"wayland":{{"first_login_setup":"skip"}},{base}}}"#
        ))
        .expect("skip");
        assert_eq!(skip.wayland.first_login_setup, FirstLoginSetup::Skip);
        for bad in [
            r#"{"first_login_setup":"never"}"#,
            r#"{"first_login":"skip"}"#,
        ] {
            assert!(
                serde_json::from_str::<PierConfig<TestPlatform>>(&format!(
                    r#"{{"wayland":{bad},{base}}}"#
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn capture_provider_is_validated_at_load_and_per_platform() {
        use crate::desktop_provider::{PierPlatform, ProviderPreference};
        let base = r#""audio":{"enabled":false,"compressed":false},
            "microphone_input":{"enabled":false},"platform":{"name":"test"}"#;
        let linux = PierPlatform::Linux {
            wayland_adapter_built: false,
        };
        let default: PierConfig<TestPlatform> =
            serde_json::from_str(&format!("{{{base}}}")).expect("config without provider");
        assert_eq!(
            default.capture.desktop_provider_for(linux),
            Ok(ProviderPreference::Auto)
        );
        assert!(
            default
                .capture
                .desktop_provider_for(PierPlatform::Windows)
                .is_ok()
        );
        let wayland: PierConfig<TestPlatform> =
            serde_json::from_str(&format!(r#"{{"capture":{{"provider":"wayland"}},{base}}}"#))
                .expect("config with provider");
        assert_eq!(wayland.capture.provider, Some(ProviderPreference::Wayland));
        assert!(wayland.capture.desktop_provider_for(linux).is_err());
        assert!(
            wayland
                .capture
                .desktop_provider_for(PierPlatform::Macos)
                .is_err()
        );
        for token in ["auto", "xorg"] {
            let configured: PierConfig<TestPlatform> =
                serde_json::from_str(&format!(r#"{{"capture":{{"provider":"{token}"}},{base}}}"#))
                    .expect("config with provider");
            assert_eq!(
                configured
                    .capture
                    .desktop_provider_for(linux)
                    .map(ProviderPreference::token),
                Ok(token)
            );
        }
        for typo in ["waylnd", "Wayland", "Auto", "x11", ""] {
            assert!(
                serde_json::from_str::<PierConfig<TestPlatform>>(&format!(
                    r#"{{"capture":{{"provider":"{typo}"}},{base}}}"#
                ))
                .is_err(),
                "{typo:?} must fail configuration loading"
            );
        }
    }

    #[test]
    fn local_playback_defaults_to_muted_for_configurations_that_predate_it() {
        // An operator upgrading a host must not have it refuse to start, and
        // the value it silently acquires must be the safe one: someone at the
        // host machine hearing the remote user is a privacy failure whether or
        // not the operator has heard of this setting.
        let config: PierConfig<TestPlatform> = serde_json::from_str(
            r#"{"audio":{"enabled":true,"compressed":false},
                "microphone_input":{"enabled":false},
                "platform":{"name":"test"}}"#,
        )
        .expect("an existing configuration still parses");
        assert_eq!(config.audio.local_playback, LocalPlayback::Muted);
        assert!(config.audio.local_playback.requires_mute());
    }

    #[test]
    fn local_playback_is_host_authoritative_and_explicit() {
        let audible: PierConfig<TestPlatform> = serde_json::from_str(
            r#"{"audio":{"enabled":false,"compressed":false,"local_playback":"audible"},
                "microphone_input":{"enabled":false},
                "platform":{"name":"test"}}"#,
        )
        .expect("parse");
        assert_eq!(audible.audio.local_playback, LocalPlayback::Audible);
        assert!(!audible.audio.local_playback.requires_mute());

        // Mute is required even when nothing is transmitted, which is the
        // whole point of keeping it separate from `enabled`.
        let muted_but_disabled: PierConfig<TestPlatform> = serde_json::from_str(
            r#"{"audio":{"enabled":false,"compressed":false,"local_playback":"muted"},
                "microphone_input":{"enabled":false},
                "platform":{"name":"test"}}"#,
        )
        .expect("parse");
        assert!(!muted_but_disabled.audio.enabled);
        assert!(muted_but_disabled.audio.local_playback.requires_mute());
    }

    fn usb(usb: &str) -> Result<UsbConfig, serde_json::Error> {
        serde_json::from_str::<PierConfig<TestPlatform>>(&format!(
            r#"{{"usb":{usb},"audio":{{"enabled":false,"compressed":false}},
                "microphone_input":{{"enabled":false}},
                "platform":{{"name":"test"}}}}"#
        ))
        .map(|config| config.usb)
    }

    fn resolved(text: &str) -> ResolvedUsbPassthrough {
        usb(text).expect(text).passthrough()
    }

    #[test]
    fn usb_passthrough_is_enabled_unless_the_administrator_disables_it() {
        let absent = serde_json::from_str::<PierConfig<TestPlatform>>(
            r#"{"audio":{"enabled":false,"compressed":false},
                "microphone_input":{"enabled":false},"platform":{"name":"test"}}"#,
        )
        .expect("a configuration without usb parses")
        .usb
        .passthrough();
        assert_eq!(absent, ResolvedUsbPassthrough::default());
        assert_eq!(absent.policy, UsbPassthroughPolicy::default());
        assert!(absent.policy.enabled);
        assert_eq!(absent.policy.source, UsbPassthroughSource::Default);
        assert_eq!(resolved("{}"), absent);

        let enabled = resolved(r#"{"passthrough":"enabled"}"#);
        assert!(enabled.warnings.is_empty());
        assert_eq!(
            enabled.policy,
            UsbPassthroughPolicy {
                enabled: true,
                source: UsbPassthroughSource::Config
            }
        );

        let disabled = resolved(r#"{"passthrough":"disabled"}"#);
        assert!(disabled.warnings.is_empty());
        assert_eq!(
            disabled.policy,
            UsbPassthroughPolicy {
                enabled: false,
                source: UsbPassthroughSource::Config
            }
        );
        assert_eq!(
            disabled.policy.disabled_reason(),
            Some(USB_PASSTHROUGH_DISABLED_REASON)
        );
        assert!(USB_PASSTHROUGH_DISABLED_REASON.contains("usb.passthrough"));

        for typo in [
            r#"{"passthrough":"on"}"#,
            r#"{"passthrough":true}"#,
            r#"{"pass_through":"disabled"}"#,
            r#"{"native_tablet":"on"}"#,
            r#"{"hid_devices":{"enabled":"no"}}"#,
            r#"{"hid_devices":true}"#,
            r#"{"hid_devices":{"max_device":1}}"#,
        ] {
            assert!(usb(typo).is_err(), "{typo} must fail configuration loading");
        }
    }

    #[test]
    fn disabled_usb_passthrough_turns_off_native_tablet_and_device_forwarding_alike() {
        let capable = || Ok::<(), String>(());
        let incapable = || Err::<(), String>("no pen device".to_owned());
        let disabled = resolved(r#"{"passthrough":"disabled"}"#).policy;
        let reason = USB_PASSTHROUGH_DISABLED_REASON.to_owned();
        assert_eq!(disabled.offer(capable()), Err(reason.clone()));
        assert_eq!(disabled.offer(incapable()), Err(reason));
        assert_eq!(
            disabled.unprovidable_warning("Native tablet", &incapable()),
            None
        );
        let forwarding = disabled.hid_forward_policy();
        assert!(!forwarding.enabled());
        assert_eq!(forwarding.allow(), None);
        assert!(forwarding.deny().is_empty());

        for on in [
            UsbPassthroughPolicy::default(),
            resolved(r#"{"passthrough":"enabled"}"#).policy,
        ] {
            assert_eq!(on.disabled_reason(), None);
            assert_eq!(on.offer(capable()), Ok(()));
            assert_eq!(on.offer(incapable()), incapable());
            assert_eq!(on.unprovidable_warning("Native tablet", &capable()), None);
            assert_eq!(
                on.hid_forward_policy(),
                arcen_usb_bridge::HidForwardPolicy::default()
            );
            assert_eq!(
                on.hid_forward_policy().max_devices(),
                arcen_usb_bridge::MAX_HID_FORWARD_DEVICES
            );
        }
        // Explicitly enabled on a host that cannot provide it: a warning.
        let explicit = resolved(r#"{"passthrough":"enabled"}"#).policy;
        assert!(
            explicit
                .unprovidable_warning("Native tablet", &incapable())
                .is_some_and(|warning| warning.contains("no pen device")
                    && warning.contains("usb.passthrough")
                    && warning.contains("Native tablet"))
        );
        // Not configured: an incapable host is not the administrator's doing.
        assert_eq!(
            UsbPassthroughPolicy::default().unprovidable_warning("Native tablet", &incapable()),
            None
        );
    }

    #[test]
    fn deprecated_usb_keys_still_parse_map_to_usb_passthrough_and_warn() {
        let off = UsbPassthroughPolicy {
            enabled: false,
            source: UsbPassthroughSource::DeprecatedKey,
        };
        for (text, policy) in [
            (r#"{"native_tablet":"disabled"}"#, off),
            (
                r#"{"native_tablet":"enabled"}"#,
                UsbPassthroughPolicy::default(),
            ),
            (r#"{"hid_devices":{"enabled":false}}"#, off),
            (
                r#"{"hid_devices":{"enabled":true}}"#,
                UsbPassthroughPolicy::default(),
            ),
            (r#"{"hid_devices":{}}"#, UsbPassthroughPolicy::default()),
            (
                r#"{"native_tablet":"enabled","hid_devices":{"enabled":false}}"#,
                off,
            ),
        ] {
            let resolved = resolved(text);
            assert_eq!(resolved.policy, policy, "{text}");
            let keys = usize::from(text.contains("native_tablet"))
                + usize::from(text.contains("hid_devices"));
            assert_eq!(
                resolved.warnings.len(),
                keys,
                "{text}: {:?}",
                resolved.warnings
            );
            assert!(
                resolved
                    .warnings
                    .iter()
                    .all(|warning| warning.contains("deprecated")
                        && warning.contains("usb.passthrough")),
                "{text}"
            );
        }
        assert_eq!(off.disabled_reason(), Some(USB_PASSTHROUGH_DISABLED_REASON));

        // Every 0.24 policy still parses. A restriction the one switch
        // cannot express is never widened: passthrough stays off, and the
        // warning names what was dropped and how to accept the broader
        // policy.
        for (text, named) in [
            (
                r#"{"hid_devices":{"allow":["1edb:da0f","054c:*","game_controller"],
                    "deny":["vendor"],"max_devices":2}}"#,
                "allow, deny, max_devices",
            ),
            (
                r#"{"hid_devices":{"deny":["vendor"],"max_devices":9}}"#,
                "deny, max_devices",
            ),
            (
                r#"{"hid_devices":{"enabled":true,"allow":["vendor"]}}"#,
                "allow",
            ),
            (r#"{"hid_devices":{"max_devices":99}}"#, "max_devices"),
            (r#"{"hid_devices":{"allow":"not a list"}}"#, "allow"),
            // An explicit null is written, not absent.
            (r#"{"hid_devices":{"deny":null}}"#, "deny"),
            (
                r#"{"hid_devices":{"enabled":true,"allow":null,"max_devices":null}}"#,
                "allow, max_devices",
            ),
        ] {
            let resolved = resolved(text);
            assert_eq!(resolved.policy, off, "{text}");
            assert!(!resolved.policy.hid_forward_policy().enabled(), "{text}");
            assert_eq!(resolved.warnings.len(), 1, "{text}");
            let warning = &resolved.warnings[0];
            assert!(
                warning.contains(&format!("its {named} restricted"))
                    && warning.contains("stays off")
                    && warning.contains("set usb.passthrough = \"enabled\""),
                "{text}: {warning}"
            );
        }
    }

    #[test]
    fn a_documents_usb_section_is_read_as_a_pier_reads_it() {
        let read = |text: &str| {
            let mut document = serde_json::Deserializer::from_str(text);
            UsbConfig::from_document(&mut document).and_then(|usb| document.end().map(|()| usb))
        };
        assert!(
            read(r#"{"audio":{}}"#)
                .expect("absent")
                .passthrough()
                .policy
                .enabled
        );
        assert!(
            !read(r#"{"usb":{"passthrough":"disabled"},"audio":{"x":1}}"#)
                .expect("disabled")
                .passthrough()
                .policy
                .enabled
        );
        // A key written twice is refused, never resolved to its last value.
        for duplicate in [
            r#"{"usb":{"passthrough":"disabled","passthrough":"enabled"}}"#,
            r#"{"usb":{"passthrough":"disabled"},"usb":{"passthrough":"enabled"}}"#,
            r#"{"usb":{"hid_devices":{"enabled":false,"enabled":true}}}"#,
            r#"{"audio":{"enabled":true,"enabled":false},"usb":{"passthrough":"enabled"}}"#,
            r#"{"audio":{},"audio":{}}"#,
            r#"{"platform":{"session":[{"a":1,"a":2}]}}"#,
            r#"{"usb":{"hid_devices":{"allow":[{"x":1,"x":1}]}}}"#,
        ] {
            assert!(read(duplicate).is_err(), "{duplicate}");
        }
        // Other sections' types are the Pier's to check, not this reader's.
        assert!(read(r#"{"audio":null,"listen":{"port":"x"},"a":[1,{"b":null}]}"#).is_ok());
        for invalid in [
            "[]",
            "{",
            r#"{"usb":null}"#,
            r#"{"usb":{"passthrough":"on"}}"#,
        ] {
            assert!(read(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn an_explicit_usb_passthrough_accepts_the_broader_policy_over_old_restrictions() {
        let on = resolved(
            r#"{"passthrough":"enabled","hid_devices":{"allow":["vendor"],"max_devices":2}}"#,
        );
        assert!(on.policy.enabled);
        assert_eq!(on.policy.source, UsbPassthroughSource::Config);
        assert_eq!(
            on.policy.hid_forward_policy(),
            arcen_usb_bridge::HidForwardPolicy::default()
        );
        assert_eq!(on.warnings.len(), 1, "{:?}", on.warnings);
        assert!(on.warnings[0].contains("its allow, max_devices no longer apply"));
        let off = resolved(r#"{"passthrough":"disabled","hid_devices":{"deny":["vendor"]}}"#);
        assert!(!off.policy.enabled);
        assert_eq!(off.warnings.len(), 1, "{:?}", off.warnings);
        // A disabled section with restrictions is simply off.
        let disabled = resolved(r#"{"hid_devices":{"enabled":false,"deny":["vendor"]}}"#);
        assert!(!disabled.policy.enabled);
        assert_eq!(disabled.policy.source, UsbPassthroughSource::DeprecatedKey);
    }

    #[test]
    fn usb_passthrough_wins_over_a_deprecated_key_and_a_conflict_is_logged() {
        let conflicts = |resolved: &ResolvedUsbPassthrough| {
            resolved
                .warnings
                .iter()
                .filter(|warning| warning.contains("conflicts"))
                .count()
        };
        let on = resolved(
            r#"{"passthrough":"enabled","native_tablet":"disabled",
                "hid_devices":{"enabled":false}}"#,
        );
        assert!(on.policy.enabled);
        assert_eq!(on.policy.source, UsbPassthroughSource::Config);
        assert_eq!(conflicts(&on), 2, "{:?}", on.warnings);
        assert_eq!(on.warnings.len(), 4);

        let off = resolved(r#"{"passthrough":"disabled","native_tablet":"enabled"}"#);
        assert!(!off.policy.enabled);
        assert_eq!(off.policy.source, UsbPassthroughSource::Config);
        assert_eq!(conflicts(&off), 1, "{:?}", off.warnings);
        assert!(
            off.warnings
                .iter()
                .any(|warning| warning.contains("conflicts")
                    && warning.contains("usb.native_tablet")
                    && warning.contains("usb.passthrough wins"))
        );

        // Agreeing keys: only the deprecation warnings.
        for text in [
            r#"{"passthrough":"disabled","native_tablet":"disabled"}"#,
            r#"{"passthrough":"enabled","hid_devices":{"enabled":true}}"#,
            r#"{"passthrough":"disabled","hid_devices":{}}"#,
        ] {
            let agreed = resolved(text);
            assert_eq!(conflicts(&agreed), 0, "{text}: {:?}", agreed.warnings);
            assert_eq!(agreed.warnings.len(), 1, "{text}");
        }
    }

    #[test]
    fn exact_still_image_is_on_unless_the_administrator_turns_it_off() {
        let parse = |video: &str| {
            serde_json::from_str::<PierConfig<TestPlatform>>(&format!(
                r#"{{{video}"audio":{{"enabled":false,"compressed":false}},
                    "microphone_input":{{"enabled":false}},
                    "platform":{{"name":"test"}}}}"#
            ))
        };
        let absent = parse("").expect("absent");
        assert!(LosslessRefinementSetting::resolve(
            absent.video.lossless_refinement
        ));
        let no_key = parse(r#""video":{},"#).expect("no key");
        assert!(LosslessRefinementSetting::resolve(
            no_key.video.lossless_refinement
        ));
        let on = parse(r#""video":{"lossless_refinement":"enabled"},"#).expect("enabled");
        assert!(LosslessRefinementSetting::resolve(
            on.video.lossless_refinement
        ));
        let off = parse(r#""video":{"lossless_refinement":"disabled"},"#).expect("disabled");
        assert!(!LosslessRefinementSetting::resolve(
            off.video.lossless_refinement
        ));
        for typo in [
            r#""video":{"lossless_refinement":"on"},"#,
            r#""video":{"lossless_refinement":true},"#,
        ] {
            assert!(
                parse(typo).is_err(),
                "{typo} must fail configuration loading"
            );
        }
    }

    #[test]
    fn an_unrecognised_local_playback_value_is_refused() {
        // Silently treating a typo as "audible" would leave a host audible
        // when its operator asked for silence.
        assert!(
            serde_json::from_str::<PierConfig<TestPlatform>>(
                r#"{"audio":{"enabled":true,"compressed":false,"local_playback":"quiet"},
                "microphone_input":{"enabled":false},
                "platform":{"name":"test"}}"#,
            )
            .is_err()
        );
    }

    #[test]
    fn software_cpu_share_is_a_percentage_and_absent_by_default() {
        let parse = |video: &str| {
            serde_json::from_str::<PierConfig<TestPlatform>>(&format!(
                r#"{{"video":{video},"audio":{{"enabled":true,"compressed":false}},
                    "microphone_input":{{"enabled":false}},"platform":{{"name":"test"}}}}"#
            ))
        };
        let unset = parse("{}").expect("valid config");
        assert_eq!(unset.video.software_cpu_share_percent(), None);
        let set = parse(r#"{"software":{"cpu_share":25}}"#).expect("valid config");
        assert_eq!(set.video.software_cpu_share_percent(), Some(25));
        for refused in [
            r#"{"software":{"cpu_share":0}}"#,
            r#"{"software":{"cpu_share":101}}"#,
            r#"{"software":{"cpu_share":0.5}}"#,
            r#"{"software":{"cpu_shares":50}}"#,
        ] {
            assert!(parse(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn common_schema_is_strict_and_platform_parameterized() {
        let config: PierConfig<TestPlatform> = serde_json::from_str(
            r#"{
                "listen":{"host":"0.0.0.0","port":18444},
                "video":{
                    "codec":"h265",
                    "chroma":"yuv444",
                    "bit_depth":"10",
                    "color_range":"full",
                    "color_matrix":"bt709",
                    "color_policy":"always-on",
                    "variant":"hevc-444-10-full-bt709",
                    "fps":60,
                    "encoder":"nvenc"
                },
                "audio":{"enabled":true,"compressed":false},
                "microphone_input":{"enabled":false},
                "platform":{"name":"test"}
            }"#,
        )
        .expect("valid config");
        assert_eq!(config.listen.port, Some(18_444));
        assert_eq!(config.listen.quic_port, None);
        assert_eq!(config.video.bit_depth.as_deref(), Some("10"));
        assert_eq!(config.video.color_range.as_deref(), Some("full"));
        assert_eq!(config.video.color_matrix.as_deref(), Some("bt709"));
        assert_eq!(config.video.color_policy.as_deref(), Some("always-on"));
        assert_eq!(
            config.video.variant.as_deref(),
            Some("hevc-444-10-full-bt709")
        );
        assert!(config.audio.enabled);
        assert!(!config.audio.compressed);
        assert_eq!(config.platform.name, "test");

        assert!(
            serde_json::from_str::<PierConfig<TestPlatform>>(
                r#"{
                    "audio":{"enabled":true,"compressed":false},
                    "microphone_input":{"enabled":false},
                    "surprise":true,
                    "platform":{"name":"test"}
                }"#
            )
            .is_err()
        );
    }

    #[test]
    fn canonical_level_defaults_to_production_critical() {
        let config: LoggingConfig = serde_json::from_str("{}").expect("default logging config");
        assert_eq!(
            config.resolved_profile(),
            Ok(ResolvedLoggingProfile {
                profile: OperationalProfile::Critical,
                source: LoggingProfileSource::ProductionDefault,
            })
        );
        let config: LoggingConfig = serde_json::from_str(r#"{"level":2,"retention_days":30}"#)
            .expect("canonical logging config");
        assert_eq!(
            config.resolved_profile(),
            Ok(ResolvedLoggingProfile {
                profile: OperationalProfile::Info,
                source: LoggingProfileSource::Level,
            })
        );
        assert_eq!(config.retention_days, Some(30));
    }

    #[test]
    fn legacy_verbosity_migrates_without_reinterpreting_numbers() {
        let expected = [
            OperationalProfile::Error,
            OperationalProfile::Info,
            OperationalProfile::Debug,
            OperationalProfile::Debug,
        ];
        for (legacy, profile) in expected.into_iter().enumerate() {
            let config: LoggingConfig =
                serde_json::from_str(&format!(r#"{{"verbosity":{legacy}}}"#))
                    .expect("legacy logging config");
            assert_eq!(
                config.verbosity,
                Some(u8::try_from(legacy).expect("a legacy level"))
            );
            assert_eq!(
                config.resolved_profile(),
                Ok(ResolvedLoggingProfile {
                    profile,
                    source: LoggingProfileSource::LegacyVerbosity,
                })
            );
        }
    }

    #[test]
    fn logging_rejects_both_forms_and_invalid_qos_targets() {
        assert!(serde_json::from_str::<LoggingConfig>(r#"{"level":0,"verbosity":0}"#).is_err());
        assert!(serde_json::from_str::<LoggingConfig>(r#"{"level":4}"#).is_err());
        assert!(serde_json::from_str::<LoggingConfig>(r#"{"verbosity":4}"#).is_err());
        assert!(
            serde_json::from_str::<LoggingConfig>(
                r#"{"qos_targets":{"rtt_degraded_ms":200,"rtt_critical_ms":100}}"#
            )
            .is_err()
        );
    }
}
