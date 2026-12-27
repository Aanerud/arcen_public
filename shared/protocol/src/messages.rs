// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use serde::de::{self, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::{self, Formatter};
use std::num::NonZeroU64;

use crate::wire::AudioCodec;
use arcen_usb_bridge::UsbSpeed;

/// Close reason a host sends when a connection's requested multi-monitor
/// topology cannot be served by the persistent desktop it would reattach to.
///
/// A desktop's committed topology is frozen for its whole lifetime, so a
/// desktop created by a single-primary or capability-probe connect can never
/// grow into Match My Layout on a later reconnect. ADR-0009 forbids silently
/// serving the primary-only subset, so the host closes instead.
///
/// Shared as one exact literal rather than duplicated on each side: the
/// client recognises this reason to offer the user the two real recoveries
/// -- reconnect to the existing desktop as-is, or replace it via
/// `AuthResponse::replace_incompatible_desktop` -- and a drifting copy would
/// silently turn that choice back into the dead end it replaced. Must stay
/// within the 120-byte control-frame budget so it reaches the user verbatim.
pub const MULTI_MONITOR_TOPOLOGY_CONFLICT_REASON: &str =
    "This desktop was started without your layout. Reconnect to keep it, or start a fresh session.";

/// How a Deck recognises that a host cannot serve its matched layout: it
/// then offers Primary Display Only. A host's own close reason starts with
/// it, as does the Deck's negotiation failure.
pub const MULTI_MONITOR_UNSUPPORTED_PREFIX: &str =
    "Match My Layout could not be negotiated with this host";

/// A joined console that cannot take the Deck's layout (ADR 0025 §6): the
/// sign-in ends with this reason (within the 120-byte control-frame budget)
/// and the Pier log names why.
pub const CONSOLE_LAYOUT_UNSUPPORTED_REASON: &str =
    "Match My Layout could not be negotiated with this host: its console cannot take this layout.";

pub const CLIENT_HELLO: &str = "client_hello";
pub const SERVER_HELLO: &str = "server_hello";
pub const AUTH_REQUEST: &str = "auth_request";
pub const AUTH_RESPONSE: &str = "auth_response";
pub const AUTH_RESULT: &str = "auth_result";
pub const REQUEST_FULL_FRAME: &str = "request_full_frame";
pub const HEALTH_PING: &str = "health_ping";
pub const HEALTH_PONG: &str = "health_pong";
pub const HEALTH_STATS: &str = "health_stats";
pub const SERVED_PIPELINE: &str = "served_pipeline";
/// Pier notice that the desk's privacy changed during the session. See
/// [`DeskPrivacyUpdateMsg`].
pub const DESK_PRIVACY_UPDATE: &str = "desk_privacy_update";
pub const MOUSE_SCROLL: &str = "mouse_scroll";
pub const GESTURE_MAGNIFY: &str = "gesture_magnify";
pub const GESTURE_ROTATE: &str = "gesture_rotate";
pub const GESTURE_SMART_ZOOM: &str = "gesture_smart_zoom";
pub const GESTURE_SWIPE: &str = "gesture_swipe";
pub const MOUSE_MOVE_RELATIVE: &str = "mouse_move_relative";
pub const CURSOR_MODE_RESULT: &str = "cursor_mode_result";
pub const TABLET_MODE_RESULT: &str = "tablet_mode_result";
pub const DISPLAY_UPDATE: &str = "display_update";
pub const DISPLAY_UPDATE_RESULT: &str = "display_update_result";
/// Client→host [`DisplayRefreshUpdateMsg`].
pub const DISPLAY_REFRESH_UPDATE: &str = "display_refresh_update";
pub const KEY_RESET_MODIFIERS: &str = "key_reset_modifiers";
/// `KeyResetModifiersMsg::reason` asking the host to release everything held
/// (keys, buttons, pen and region focus), not only keys: sent by a Pier's
/// lane relay to its session agent when the input lane was replaced or lost
/// (ADR 0014), and by a Deck that discarded an input backlog behind a
/// stalled input lane (`arcen_input::InputLaneOutbox`).
pub const RELEASE_ALL_HELD_INPUT_REASON: &str = "input_lane_recovery";
/// The `KeyResetModifiersMsg::reason`s Decks and Piers send. A Pier logs a
/// reason only as one of these ([`KeyResetModifiersMsg::reason_token`]),
/// never as the peer's own text.
pub const KEY_RESET_REASONS: [&str; 16] = [
    RELEASE_ALL_HELD_INPUT_REASON,
    "disconnect",
    "focus_out",
    "menu_release_modifiers",
    "paste_as_keystrokes",
    "paste_as_keystrokes_declined",
    "paste_as_keystrokes_stopped",
    "release_keyboard",
    "release_stuck_keys",
    "send_key",
    "session_teardown",
    "viewport_switch",
    "input_smoke_teardown",
    "input_smoke_keys_reset",
    "input_smoke_paste",
    "unknown",
];
pub const TEXT_COMMIT: &str = "text_commit";
/// Pier notice that a `text_commit` was not (fully) typed, or typed without
/// proof. See [`TextCommitResultMsg`].
pub const TEXT_COMMIT_RESULT: &str = "text_commit_result";
/// Pier notice of which characters the session's keyboard layout types at
/// each key position. See [`HostKeymapMsg`].
pub const HOST_KEYMAP: &str = "host_keymap";
/// Pier offer to sign another account out. See [`AccountSwitchOfferMsg`].
pub const ACCOUNT_SWITCH_OFFER: &str = "account_switch_offer";
/// Deck answer to an offer. See [`AccountSwitchReplyMsg`].
pub const ACCOUNT_SWITCH_REPLY: &str = "account_switch_reply";
/// Pier notice of how an offer ended. See [`AccountSwitchResultMsg`].
pub const ACCOUNT_SWITCH_RESULT: &str = "account_switch_result";
/// Characters in an account-switch `offer_id` (32 bytes as lowercase
/// hexadecimal).
pub const ACCOUNT_SWITCH_OFFER_ID_CHARS: usize = 64;
/// The longest an account-switch offer may stand, in seconds.
pub const MAX_ACCOUNT_SWITCH_OFFER_SECS: u32 = 600;
pub const BUILD_IDENTITY_CAPABILITY: &str = "build_identity";
/// `device_capabilities` key for HID device forwarding over the USB bridge
/// (ADR 0030): Native tablet carries an admitted HID device as well as a pen
/// tablet. In a `server_hello` its value says whether this Pier forwards
/// devices now (`true`) or knows the feature with forwarding off (`false`);
/// absent, the Pier predates it and refuses every device that is not a
/// tablet. In a `client_hello`, `true` says the Deck may put a non-tablet
/// device in `usb_hard_device`; it does so only for a Pier that sent `true`.
pub const USB_HID_FORWARD_CAPABILITY: &str = "usb_hid_forward_v1";

/// `device_capabilities` key in a `server_hello` (#963): a string, present
/// only when this Pier's administrator turned USB passthrough off
/// (`usb.passthrough = "disabled"`). It is the one reason a Deck shows for
/// Native tablet and for every HID device alike; such a Pier offers
/// neither. At most [`MAX_TABLET_MODE_REASON_BYTES`], no control
/// characters; anything else is ignored. A Deck that predates it shows its
/// own wording.
pub const USB_PASSTHROUGH_DISABLED_CAPABILITY: &str = "usb_passthrough_disabled";

/// `device_capabilities` key in a `server_hello` (#718 R1-05): `true` says
/// this Pier reads a URB completion that carries an OUT transfer's written
/// count ([`crate::wire::USB_URB_COMPLETE_OUT_WRITTEN`]). A Deck sends that
/// form only to such a Pier; to any other it sends the completion it always
/// sent, which reports zero bytes written. A Deck states nothing: a Pier
/// takes the count from whichever completion arrives.
pub const USB_OUT_WRITTEN_CAPABILITY: &str = "usb_out_written_v1";

/// `device_capabilities` key for several bridged USB devices on one
/// connection, each with its own lifecycle (ADR 0030). In a `server_hello`
/// its value is the most devices this Pier holds for one connection at once
/// (a number, at least 1); absent, the Pier takes one device, in the client
/// hello's `usb_hard_device`. In a `client_hello`, `true` says the Deck
/// speaks the per-device records: it may attach a device at any time after
/// the hello ([`UsbDeviceAttachMsg`]) and give one back
/// ([`UsbDeviceDetachMsg`]), and it reads the Pier's answer for each
/// ([`UsbDeviceResultMsg`]). Every URB frame of a device carries that
/// device's attachment generation, which the answer names: it is the
/// per-device handle on the wire, so the frames themselves are unchanged.
/// The device of `usb_hard_device` is device [`HELLO_USB_DEVICE`], and a
/// Pier that speaks the records names its generation in a result too.
pub const USB_HARD_DEVICES_CAPABILITY: &str = "usb_hard_devices_v1";
/// Deck record: attach one more device. See [`UsbDeviceAttachMsg`].
pub const USB_DEVICE_ATTACH: &str = "usb_device_attach";
/// Deck record: give one device back. See [`UsbDeviceDetachMsg`].
pub const USB_DEVICE_DETACH: &str = "usb_device_detach";
/// Pier record: one device attached, refused or stopped. See
/// [`UsbDeviceResultMsg`].
pub const USB_DEVICE_RESULT: &str = "usb_device_result";
/// The device handle of the client hello's `usb_hard_device`; a Deck numbers
/// the devices it attaches later from 1, never reusing a handle in one
/// connection.
pub const HELLO_USB_DEVICE: u16 = 0;
/// Longest serial number a device record carries, in characters (a USB
/// string descriptor holds at most 126).
pub const MAX_USB_SERIAL_CHARS: usize = 126;

/// What a Pier's hello says about HID device forwarding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbHidForward {
    /// No `usb_hid_forward_v1`: a Pier that only bridges tablets.
    Unknown,
    /// The Pier forwards no device now (its administrator has not enabled
    /// it, or it has no route).
    Off,
    /// The Pier forwards admitted HID devices.
    On,
}

fn valid_passthrough_reason(reason: &str) -> bool {
    !reason.is_empty()
        && reason.len() <= MAX_TABLET_MODE_REASON_BYTES
        && !reason.chars().any(char::is_control)
}

fn capability_flag(capabilities: &BTreeMap<String, Value>, key: &str) -> Option<bool> {
    capabilities
        .get(key)
        .map(|value| value.as_bool() == Some(true))
}
pub const CLIPBOARD_DATA: &str = "clipboard_data";
/// Host notice that a host-to-client clipboard transfer was abandoned.
pub const CLIPBOARD_TRANSFER_FAILED: &str = "clipboard_transfer_failed";
pub const AUDIO_STREAM_RESULT: &str = "audio_stream_result";
pub const MICROPHONE_STREAM_RESULT: &str = "microphone_stream_result";
pub const MICROPHONE_STREAM_STOP: &str = "microphone_stream_stop";
/// Negotiated typed-pen sample. Legal only once both peers have confirmed
/// `input_protocol_version >= 3` and `InputCapabilitiesMsg.pen = available`;
/// see [`PenEventMsg`].
pub const PEN_EVENT: &str = "pen_event";
pub use crate::region_input::{
    RegionInputMetadataMsg, RegionInputPositionMsg, RegionInputValidationError, RegionPenEventMsg,
    RegionPointerButtonMsg, RegionPointerEnterMsg, RegionPointerLeaveMsg, RegionPointerMotionMsg,
    RegionPointerScrollMsg, REGION_PEN_EVENT, REGION_POINTER_BUTTON, REGION_POINTER_ENTER,
    REGION_POINTER_LEAVE, REGION_POINTER_MOTION, REGION_POINTER_SCROLL,
};
/// Clipboard capability and framing sub-version.
pub const CLIPBOARD_PROTOCOL_VERSION: u16 = 1;
/// Audio-output capability and configuration sub-version.
pub const AUDIO_PROTOCOL_VERSION: u16 = 1;
/// Client-to-host microphone capability and framing sub-version.
pub const MICROPHONE_PROTOCOL_VERSION: u16 = 1;
/// Maximum codec entries accepted in one audio capability message.
pub const MAX_AUDIO_CODECS: usize = 2;
/// Input capability sub-version carried independently of the base protocol.
///
/// Bumped 2 -> 3 to add negotiated typed-pen support (`PenEventMsg`,
/// `InputCapabilitiesMsg` pen/pressure/tilt/rotation/eraser/proximity truth).
/// Bumped 3 -> 4 to make the region-scoped input-v1 replacement explicit:
/// both peers must advertise `region_input = available` before any
/// `region_pointer_*` or `region_pen_event` command is legal. Older input
/// `wire::PROTOCOL_VERSION` does not change. Input v5 distinguishes wheel
/// travel from content pixels; old input revisions are parseable for diagnostics
/// but cannot join a current session. Check exact parity before accepting input.
pub const INPUT_PROTOCOL_VERSION: u32 = 5;
/// Minimum input version for relative pointer commands.
pub const RELATIVE_POINTER_INPUT_PROTOCOL_VERSION: u32 = 2;
/// Minimum input version for typed pen commands.
pub const PEN_INPUT_PROTOCOL_VERSION: u32 = 3;
/// Minimum input version for region-scoped input-v1 commands.
pub const REGION_INPUT_PROTOCOL_VERSION: u32 = 4;
/// Minimum input version for native gesture commands.
pub const GESTURE_INPUT_PROTOCOL_VERSION: u32 = 4;
/// Refusal when a peer could interpret an input delta or button differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputProtocolMismatch {
    pub received: u32,
}

impl std::fmt::Display for InputProtocolMismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "input protocol mismatch: this build requires v{INPUT_PROTOCOL_VERSION}, peer reported v{}; update both peers",
            self.received
        )
    }
}

impl std::error::Error for InputProtocolMismatch {}

/// Check the peer before accepting or sending any input, on either endpoint.
///
/// # Errors
///
/// Returns the reported version when the two builds cannot interpret input
/// under the same contract.
pub const fn require_current_input_protocol(received: u32) -> Result<(), InputProtocolMismatch> {
    if received == INPUT_PROTOCOL_VERSION {
        Ok(())
    } else {
        Err(InputProtocolMismatch { received })
    }
}
/// Maximum UTF-8 bytes allowed in a cursor negotiation reason.
pub const MAX_CURSOR_MODE_REASON_BYTES: usize = 160;
/// Maximum UTF-8 bytes allowed in a tablet-mode negotiation reason.
pub const MAX_TABLET_MODE_REASON_BYTES: usize = 240;
/// Direct-transport reconnect authentication method.
pub const AUTH_METHOD_RESUME: &str = "resume";
/// Maximum UTF-8 bytes allowed in a client network identity (SSID), aligned
/// with `arcen-telemetry::MAX_NETWORK_IDENTITY_BYTES`.
pub const MAX_NETWORK_IDENTITY_BYTES: usize = 64;
/// Device-capability key for additive multi-monitor-v1 negotiation metadata.
pub const MULTI_MONITOR_V1: &str = "multi_monitor_v1";
/// Maximum monitors supported by the first approved multi-monitor tranche.
pub const MAX_MULTI_MONITOR_COUNT: usize = 4;
/// Maximum UTF-8 bytes allowed in an opaque client display identifier.
pub const MAX_CLIENT_DISPLAY_ID_BYTES: usize = 64;

pub use crate::multi_monitor::{
    AdvertisedMultiMonitorOffer, AppliedMonitorDescriptorMsg, AppliedMonitorMediaPlanMsg,
    AppliedMonitorTopologyMsg, AuthMultiMonitorOfferMsg, AuthMultiMonitorRequestMsg,
    AuthRequestMultiMonitorOfferError, ClientDisplayId, ClientDisplayIdError,
    ClientMultiMonitorMsg, MonitorQualityIntentMsg, MultiMonitorCapabilityError,
    MultiMonitorCarrierMsg, MultiMonitorValidationError, RequestedMonitorDescriptorMsg,
    RequestedMonitorTopologyMsg, RotationMsg, SafeAreaPolicyMsg, ServerMultiMonitorMsg,
    TopologyBackendKindMsg,
};

/// Fixed audio bitrate tiers carried by audio-v1.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AudioBitrateTierMsg {
    Off,
    Kbps32,
    Kbps64,
    Kbps128,
    Kbps256,
    Kbps510,
}

/// Immutable product-build identity advertised during the handshake.
///
/// `artifact_sha256` is optional because source builds may not have a
/// packaging manifest. When present it is the hash of the exact executable
/// being run, not a trust anchor and not a replacement for code signing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuildIdentityMsg {
    pub product: String,
    pub version: String,
    pub build_id: String,
    pub source_revision: String,
    pub build_profile: String,
    pub feature_profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_state: Option<String>,
}

impl BuildIdentityMsg {
    #[must_use]
    pub fn development(product: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            product: product.into(),
            version: version.into(),
            build_id: "development".to_string(),
            source_revision: "unknown".to_string(),
            build_profile: "debug".to_string(),
            feature_profile: "default".to_string(),
            artifact_sha256: None,
            signing_state: None,
        }
    }
}

fn decode_build_identity(
    capabilities: &BTreeMap<String, Value>,
) -> Result<Option<BuildIdentityMsg>, serde_json::Error> {
    capabilities
        .get(BUILD_IDENTITY_CAPABILITY)
        .cloned()
        .map(serde_json::from_value)
        .transpose()
}

fn attach_build_identity(capabilities: &mut BTreeMap<String, Value>, identity: BuildIdentityMsg) {
    capabilities.insert(
        BUILD_IDENTITY_CAPABILITY.to_string(),
        serde_json::to_value(identity).expect("BuildIdentityMsg serializes"),
    );
}

/// Exact audio formats and codecs an endpoint can produce or consume.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioOutputCapabilitiesMsg {
    pub protocol_version: u16,
    #[serde(deserialize_with = "deserialize_audio_codecs")]
    pub codecs: Vec<AudioCodec>,
    pub sample_rate_hz: u32,
    pub channels: u8,
    pub frame_duration_ms: u16,
    #[serde(default)]
    pub fec: bool,
    #[serde(default)]
    pub dtx: bool,
}

impl ServerHelloMsg {
    #[must_use]
    pub fn with_build_identity(mut self, identity: BuildIdentityMsg) -> Self {
        attach_build_identity(&mut self.device_capabilities, identity);
        self
    }

    /// States [`USB_HID_FORWARD_CAPABILITY`]: whether this Pier forwards
    /// admitted HID devices now.
    #[must_use]
    pub fn with_usb_hid_forward(mut self, forwarding: bool) -> Self {
        self.device_capabilities.insert(
            USB_HID_FORWARD_CAPABILITY.to_owned(),
            Value::Bool(forwarding),
        );
        self
    }

    /// States [`USB_PASSTHROUGH_DISABLED_CAPABILITY`]: this Pier's
    /// administrator turned USB passthrough off, for `reason`. A reason
    /// over [`MAX_TABLET_MODE_REASON_BYTES`] or with a control character is
    /// not sent.
    #[must_use]
    pub fn with_usb_passthrough_disabled(mut self, reason: &str) -> Self {
        if valid_passthrough_reason(reason) {
            self.device_capabilities.insert(
                USB_PASSTHROUGH_DISABLED_CAPABILITY.to_owned(),
                Value::String(reason.to_owned()),
            );
        }
        self
    }

    /// The administrator's reason when this Pier turned USB passthrough
    /// off; `None` when it did not say so (or said it malformed).
    #[must_use]
    pub fn usb_passthrough_disabled(&self) -> Option<&str> {
        self.device_capabilities
            .get(USB_PASSTHROUGH_DISABLED_CAPABILITY)
            .and_then(Value::as_str)
            .filter(|reason| valid_passthrough_reason(reason))
    }

    /// What this Pier said about HID device forwarding.
    #[must_use]
    pub fn usb_hid_forward(&self) -> UsbHidForward {
        match capability_flag(&self.device_capabilities, USB_HID_FORWARD_CAPABILITY) {
            None => UsbHidForward::Unknown,
            Some(false) => UsbHidForward::Off,
            Some(true) => UsbHidForward::On,
        }
    }

    /// States [`USB_OUT_WRITTEN_CAPABILITY`]: this Pier reads an OUT
    /// transfer's written count from a URB completion.
    #[must_use]
    pub fn with_usb_out_written_v1(mut self) -> Self {
        self.device_capabilities
            .insert(USB_OUT_WRITTEN_CAPABILITY.to_owned(), Value::Bool(true));
        self
    }

    /// Whether this Pier reads OUT written counts. Only `true` counts: a
    /// Pier that predates [`USB_OUT_WRITTEN_CAPABILITY`] refuses them.
    #[must_use]
    pub fn usb_out_written_v1(&self) -> bool {
        capability_flag(&self.device_capabilities, USB_OUT_WRITTEN_CAPABILITY) == Some(true)
    }

    /// States [`USB_HARD_DEVICES_CAPABILITY`]: this Pier takes up to `max`
    /// bridged devices from one connection (at least one).
    #[must_use]
    pub fn with_usb_hard_devices(mut self, max: u8) -> Self {
        self.device_capabilities.insert(
            USB_HARD_DEVICES_CAPABILITY.to_owned(),
            Value::from(max.max(1)),
        );
        self
    }

    /// Whether this Pier speaks the per-device records
    /// ([`USB_HARD_DEVICES_CAPABILITY`] with a positive number).
    #[must_use]
    pub fn usb_hard_devices_v1(&self) -> bool {
        self.device_capabilities
            .get(USB_HARD_DEVICES_CAPABILITY)
            .and_then(Value::as_u64)
            .is_some_and(|max| max >= 1)
    }

    /// The most bridged devices this Pier takes from one connection: one
    /// for a Pier that predates [`USB_HARD_DEVICES_CAPABILITY`] or states
    /// anything but a positive number, and never more than
    /// [`arcen_usb_bridge::MAX_HID_FORWARD_DEVICES`].
    #[must_use]
    pub fn usb_hard_devices_max(&self) -> usize {
        self.device_capabilities
            .get(USB_HARD_DEVICES_CAPABILITY)
            .and_then(Value::as_u64)
            .filter(|max| *max >= 1)
            .map_or(1, |max| {
                usize::try_from(max)
                    .unwrap_or(usize::MAX)
                    .min(usize::from(arcen_usb_bridge::MAX_HID_FORWARD_DEVICES))
            })
    }

    pub fn build_identity(&self) -> Result<Option<BuildIdentityMsg>, serde_json::Error> {
        decode_build_identity(&self.device_capabilities)
    }
}

fn deserialize_audio_codecs<'de, D>(deserializer: D) -> Result<Vec<AudioCodec>, D::Error>
where
    D: Deserializer<'de>,
{
    struct AudioCodecsVisitor;

    impl<'de> Visitor<'de> for AudioCodecsVisitor {
        type Value = Vec<AudioCodec>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "at most {MAX_AUDIO_CODECS} audio codecs")
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut codecs = Vec::with_capacity(MAX_AUDIO_CODECS);
            while let Some(codec) = sequence.next_element()? {
                if codecs.len() == MAX_AUDIO_CODECS {
                    return Err(de::Error::invalid_length(MAX_AUDIO_CODECS + 1, &self));
                }
                codecs.push(codec);
            }
            Ok(codecs)
        }
    }

    deserializer.deserialize_seq(AudioCodecsVisitor)
}

impl AudioOutputCapabilitiesMsg {
    /// Returns whether this is a bounded fixed-format audio-v1 capability.
    #[must_use]
    pub fn is_valid_v1(&self) -> bool {
        self.protocol_version == AUDIO_PROTOCOL_VERSION
            && !self.codecs.is_empty()
            && self.codecs.len() <= MAX_AUDIO_CODECS
            && self.sample_rate_hz == 48_000
            && self.channels == 2
            && self.frame_duration_ms == 20
            && !self.fec
            && !self.dtx
    }
}

/// Exact fixed-format client microphone support.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MicrophoneCapabilitiesMsg {
    pub protocol_version: u16,
    #[serde(deserialize_with = "deserialize_audio_codecs")]
    pub codecs: Vec<AudioCodec>,
    pub sample_rate_hz: u32,
    pub channels: u8,
    pub frame_duration_ms: u16,
    #[serde(default)]
    pub fec: bool,
    #[serde(default)]
    pub dtx: bool,
}

impl MicrophoneCapabilitiesMsg {
    /// Returns whether this is a bounded fixed-format microphone-v1 capability.
    #[must_use]
    pub fn is_valid_v1(&self) -> bool {
        self.protocol_version == MICROPHONE_PROTOCOL_VERSION
            && !self.codecs.is_empty()
            && self.codecs.len() <= MAX_AUDIO_CODECS
            && self.sample_rate_hz == 48_000
            && self.channels == 1
            && self.frame_duration_ms == 20
            && !self.fec
            && !self.dtx
    }
}

/// Exact audio stream selected for one attachment.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioStreamConfigMsg {
    pub protocol_version: u16,
    pub codec: AudioCodec,
    pub sample_rate_hz: u32,
    pub channels: u8,
    pub frame_duration_ms: u16,
    pub bitrate: AudioBitrateTierMsg,
    pub fec: bool,
    pub dtx: bool,
}

impl AudioStreamConfigMsg {
    /// Returns whether the selected configuration is valid for audio-v1.
    #[must_use]
    pub const fn is_valid_v1(self) -> bool {
        self.protocol_version == AUDIO_PROTOCOL_VERSION
            && self.sample_rate_hz == 48_000
            && self.channels == 2
            && self.frame_duration_ms == 20
            && !matches!(self.bitrate, AudioBitrateTierMsg::Off)
            && !self.fec
            && !self.dtx
    }
}

/// Exact microphone-v1 stream selected for one attachment.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct MicrophoneStreamConfigMsg {
    pub protocol_version: u16,
    pub codec: AudioCodec,
    pub sample_rate_hz: u32,
    pub channels: u8,
    pub frame_duration_ms: u16,
    /// Opus bitrate tier. Fixed PCM uses `Off` and declares its exact rate
    /// through `pcm_bitrate_kbps` so the wire never labels PCM as Opus.
    pub bitrate: AudioBitrateTierMsg,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pcm_bitrate_kbps: Option<u16>,
    pub generation: u32,
    pub fec: bool,
    pub dtx: bool,
}

impl MicrophoneStreamConfigMsg {
    #[must_use]
    pub const fn is_valid_v1(self) -> bool {
        self.protocol_version == MICROPHONE_PROTOCOL_VERSION
            && self.sample_rate_hz == 48_000
            && self.channels == 1
            && self.frame_duration_ms == 20
            && match self.codec {
                AudioCodec::Opus => {
                    !matches!(self.bitrate, AudioBitrateTierMsg::Off)
                        && self.pcm_bitrate_kbps.is_none()
                }
                AudioCodec::Pcm => {
                    matches!(self.bitrate, AudioBitrateTierMsg::Off)
                        && matches!(self.pcm_bitrate_kbps, Some(768))
                }
            }
            && self.generation != 0
            && !self.fec
            && !self.dtx
    }
}

/// Bounded, non-sensitive outcome for audio stream selection.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AudioStreamReason {
    Enabled,
    LegacyPcm,
    DisabledByPolicy,
    BelowMinimumBitrate,
    VersionMismatch,
    NoCommonCodec,
    InvalidCapabilities,
    CodecUnavailable,
    CodecFailure,
    CaptureUnavailable,
    /// The audio-output lane exhausted its recovery budget (ADR 0014);
    /// audio is disabled for the rest of the attachment.
    LaneUnavailable,
    #[default]
    NotNegotiated,
}

/// Bounded, non-sensitive microphone selection outcome.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MicrophoneStreamReason {
    Enabled,
    DisabledByOperator,
    DisabledByClient,
    VersionMismatch,
    NoCommonCodec,
    InvalidCapabilities,
    BackendUnavailable,
    PermissionDenied,
    CaptureFailure,
    #[default]
    NotNegotiated,
}

/// Host confirmation of the audio stream active for one attachment.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioStreamResultMsg {
    #[serde(rename = "type", default = "default_audio_stream_result_type")]
    pub msg_type: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<AudioStreamConfigMsg>,
    #[serde(default)]
    pub reason: AudioStreamReason,
}

impl AudioStreamResultMsg {
    #[must_use]
    pub fn enabled(config: AudioStreamConfigMsg, reason: AudioStreamReason) -> Self {
        Self {
            msg_type: default_audio_stream_result_type(),
            enabled: true,
            config: Some(config),
            reason,
        }
    }

    #[must_use]
    pub fn disabled(reason: AudioStreamReason) -> Self {
        Self {
            msg_type: default_audio_stream_result_type(),
            enabled: false,
            config: None,
            reason,
        }
    }
}

fn default_audio_stream_result_type() -> String {
    AUDIO_STREAM_RESULT.to_owned()
}

/// Host confirmation that authorizes one generation of upstream microphone frames.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MicrophoneStreamResultMsg {
    #[serde(rename = "type", default = "default_microphone_stream_result_type")]
    pub msg_type: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<MicrophoneStreamConfigMsg>,
    #[serde(default)]
    pub reason: MicrophoneStreamReason,
}

impl MicrophoneStreamResultMsg {
    #[must_use]
    pub fn enabled(config: MicrophoneStreamConfigMsg, reason: MicrophoneStreamReason) -> Self {
        Self {
            msg_type: default_microphone_stream_result_type(),
            enabled: true,
            config: Some(config),
            reason,
        }
    }

    #[must_use]
    pub fn disabled(reason: MicrophoneStreamReason) -> Self {
        Self {
            msg_type: default_microphone_stream_result_type(),
            enabled: false,
            config: None,
            reason,
        }
    }
}

fn default_microphone_stream_result_type() -> String {
    MICROPHONE_STREAM_RESULT.to_owned()
}

/// Why a Pier stopped an authorized microphone while the session goes on.
///
/// Every Pier tells the Deck with [`Self::deck_message`], a disabled
/// `microphone_stream_result`: every Deck that has a microphone retires its
/// capture on it. `microphone_stream_stop` is the Deck's message to the
/// Pier; Decks did not act on one sent the other way until they were taught
/// to, so a Pier never relies on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PierMicrophoneStop {
    /// An implausible ordering jump in the Deck's frames.
    Discontinuity,
    /// The Pier's virtual microphone failed, timed out or went away.
    Playout,
    /// The Pier's microphone helper failed or its pipe closed.
    Helper,
    /// The microphone lane exhausted its recovery.
    LaneUnavailable,
}

impl PierMicrophoneStop {
    /// The reason the Deck is given, from the vocabulary every Deck parses.
    #[must_use]
    pub const fn deck_reason(self) -> MicrophoneStreamReason {
        match self {
            Self::Playout => MicrophoneStreamReason::BackendUnavailable,
            Self::Discontinuity | Self::Helper | Self::LaneUnavailable => {
                MicrophoneStreamReason::CaptureFailure
            }
        }
    }

    /// The stop reason a Pier's own microphone records carry.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Discontinuity => "discontinuity",
            Self::Playout => "playout_failure",
            Self::Helper => "helper_failure",
            Self::LaneUnavailable => "lane_unavailable",
        }
    }

    /// The message that stops the Deck's capture.
    #[must_use]
    pub fn deck_message(self) -> MicrophoneStreamResultMsg {
        MicrophoneStreamResultMsg::disabled(self.deck_reason())
    }
}

/// Client request to stop one authorized microphone generation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MicrophoneStreamStopMsg {
    #[serde(rename = "type", default = "default_microphone_stream_stop_type")]
    pub msg_type: String,
    pub protocol_version: u16,
    pub generation: u32,
    pub reason: MicrophoneStreamReason,
}

impl MicrophoneStreamStopMsg {
    #[must_use]
    pub fn new(generation: u32, reason: MicrophoneStreamReason) -> Self {
        Self {
            msg_type: default_microphone_stream_stop_type(),
            protocol_version: MICROPHONE_PROTOCOL_VERSION,
            generation,
            reason,
        }
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.msg_type == MICROPHONE_STREAM_STOP
            && self.protocol_version == MICROPHONE_PROTOCOL_VERSION
            && self.generation != 0
            && matches!(
                self.reason,
                MicrophoneStreamReason::DisabledByClient
                    | MicrophoneStreamReason::PermissionDenied
                    | MicrophoneStreamReason::CaptureFailure
            )
    }

    /// Whether this is a valid stop for `generation`, the microphone a
    /// receiver negotiated or runs (`None`: it has none). A Pier treats any
    /// other stop as a protocol error; a Deck ignores it.
    #[must_use]
    pub fn is_valid_for(&self, generation: Option<u32>) -> bool {
        self.is_valid() && generation == Some(self.generation)
    }
}

fn default_microphone_stream_stop_type() -> String {
    MICROPHONE_STREAM_STOP.to_owned()
}

/// How the host should interpret the video's codec field.
///
/// Colour axes remain explicit in every mode. Only `AdaptivePerformance`
/// authorizes the host to replace the preferred codec with the highest-ranked
/// usable hardware codec that the client can decode.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VideoSelectionIntent {
    /// Preserve the concrete codec and colour contract exactly where possible.
    /// This is the compatibility default for clients predating auth-time video
    /// intent and for diagnostic/probe-matrix requests.
    #[default]
    Exact,
    /// Ordinary 4:2:0 desktop session: rank hardware AV1, HEVC, then H.264
    /// without changing the independently requested colour axes.
    AdaptivePerformance,
    /// Prefer the supplied fidelity contract (normally HEVC 4:4:4) and report
    /// any fallback explicitly rather than substituting an ordinary AV1 tier.
    ColorFidelity,
}

const fn is_exact_video_selection(value: &VideoSelectionIntent) -> bool {
    matches!(value, VideoSelectionIntent::Exact)
}

/// User-visible stream pipeline named on the authenticated setup wire.
///
/// Unknown future tokens are preserved instead of rejected so a newer Deck or
/// Pier can still parse the rest of the message and apply compatibility
/// inference or an explicit refusal at the policy layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamPipeline {
    Auto,
    Speed,
    Grading,
    Hdr,
    Unknown(String),
}

/// Pipeline the host actually served.
///
/// This is wider than [`StreamPipeline`]: Deck requests are limited to the
/// four product pipelines or absent custom axes, while a host's truth also
/// needs to name CPU software fallback and exact/custom streams. Unknown future
/// tokens are preserved so a newer host does not break parsing of the whole
/// hello.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServedStreamPipeline {
    Auto,
    Speed,
    Grading,
    Hdr,
    Software,
    Custom,
    Unknown(String),
}

impl ServedStreamPipeline {
    /// Stable wire token.
    #[must_use]
    pub fn token(&self) -> &str {
        match self {
            Self::Auto => "auto",
            Self::Speed => "speed",
            Self::Grading => "grading",
            Self::Hdr => "hdr",
            Self::Software => "software",
            Self::Custom => "custom",
            Self::Unknown(token) => token.as_str(),
        }
    }

    /// Parse a stable token, preserving unknown future values.
    #[must_use]
    pub fn from_token(value: &str) -> Self {
        match value {
            "auto" => Self::Auto,
            "speed" => Self::Speed,
            "grading" => Self::Grading,
            "hdr" => Self::Hdr,
            "software" => Self::Software,
            "custom" => Self::Custom,
            other => Self::Unknown(other.to_owned()),
        }
    }
}

impl Serialize for ServedStreamPipeline {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.token())
    }
}

impl<'de> Deserialize<'de> for ServedStreamPipeline {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ServedStreamPipelineVisitor;

        impl Visitor<'_> for ServedStreamPipelineVisitor {
            type Value = ServedStreamPipeline;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                formatter.write_str("a served stream pipeline token")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(ServedStreamPipeline::from_token(value))
            }
        }

        deserializer.deserialize_str(ServedStreamPipelineVisitor)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServedPipelineMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub served: ServedStreamPipeline,
    /// `"hardware"`, `"software"`, or `"unknown"`.
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What the user can do about a downgrade, in one sentence for the
    /// Deck to show beside it. `reason` stays the stable machine token;
    /// this is only ever displayed. Absent for every older host and for a
    /// downgrade with nothing the user can change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The concrete encoder backend's wire token (`native-nvenc`,
    /// `media-foundation-hw`, `openh264-sw-h264`, …) serving the stream, so a
    /// Deck can name it after a mid-session change. `backend` above is only
    /// its class. Absent from older hosts; a Deck then keeps the hello's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder: Option<String>,
}

impl ServedPipelineMsg {
    #[must_use]
    pub fn new(
        served: ServedStreamPipeline,
        backend: impl Into<String>,
        reason: Option<String>,
    ) -> Self {
        Self {
            msg_type: SERVED_PIPELINE.to_owned(),
            served,
            backend: backend.into(),
            reason,
            detail: None,
            encoder: None,
        }
    }

    /// The same message naming the concrete encoder backend (its wire token).
    #[must_use]
    pub fn with_encoder(mut self, encoder: impl Into<String>) -> Self {
        self.encoder = Some(encoder.into());
        self
    }

    /// The same message carrying a sentence the Deck shows the user.
    #[must_use]
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

/// [`ServedPipelineMsg::detail`] for a ten-bit request reattaching to a
/// persistent desktop that was started at eight bits.
///
/// The desktop's depth is fixed for its whole life, so the only remedies
/// are a fresh desktop or an operator pin; the host never replaces a
/// desktop (and the user's applications) by itself.
pub const EIGHT_BIT_DESKTOP_DETAIL: &str = "This remote desktop was started for 8-bit presets. \
Sign out of it and reconnect with Grading or HDR for a 10-bit desktop, or ask the host's \
administrator to set video.x11_desktop_depth to 30.";

/// [`ServedPipelineMsg::detail`] for a Grading or HDR request reattaching
/// to a Wayland desktop whose compositor was started in its SDR colour
/// state (reason `desktop_composed_sdr`): by an Auto or Speed sign-in, or
/// one with several displays.
///
/// The colour state is fixed for the desktop's whole life; the host never
/// replaces a desktop (and the user's applications) by itself.
pub const SDR_COMPOSED_DESKTOP_DETAIL: &str = "This remote desktop was started for 8-bit \
presets, and its colour cannot change while it runs. Sign out of it and reconnect with \
Grading or HDR on one display for a 10-bit desktop.";

/// [`ServedPipelineMsg::detail`] for an HDR request a host serves as
/// Grading because its displays offer no HDR (reason
/// `hdr_display_unsupported`).
pub const HDR_DISPLAY_UNSUPPORTED_DETAIL: &str = "This host's displays do not support HDR \
(a dummy plug, for example), so it shows Grading: 10-bit colour without HDR.";

/// [`ServedPipelineMsg::detail`] for an HDR request a host serves as
/// Grading because its desktop is SDR and cannot report HDR (reason
/// `sdr_source`): an Xorg desktop, whose code values only an administrator
/// can declare to be Rec.2100 PQ.
pub const SDR_DESKTOP_DETAIL: &str = "This host's desktop is SDR, so it shows Grading: \
10-bit colour without HDR. If an application on the host draws HDR (Rec.2100 PQ), ask the \
host's administrator to set video.desktop_encoding to rec2100-pq.";

impl StreamPipeline {
    /// Stable wire token.
    #[must_use]
    pub fn token(&self) -> &str {
        match self {
            Self::Auto => "auto",
            Self::Speed => "speed",
            Self::Grading => "grading",
            Self::Hdr => "hdr",
            Self::Unknown(token) => token.as_str(),
        }
    }

    /// Parse a stable token, preserving unknown future values.
    #[must_use]
    pub fn from_token(value: &str) -> Self {
        match value {
            "auto" => Self::Auto,
            "speed" => Self::Speed,
            "grading" => Self::Grading,
            "hdr" => Self::Hdr,
            other => Self::Unknown(other.to_owned()),
        }
    }

    /// Whether this build knows the token's policy contract.
    #[must_use]
    pub const fn is_known(&self) -> bool {
        matches!(self, Self::Auto | Self::Speed | Self::Grading | Self::Hdr)
    }
}

impl Serialize for StreamPipeline {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.token())
    }
}

impl<'de> Deserialize<'de> for StreamPipeline {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StreamPipelineVisitor;

        impl Visitor<'_> for StreamPipelineVisitor {
            type Value = StreamPipeline;

            fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                formatter.write_str("a stream pipeline token")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(StreamPipeline::from_token(value))
            }
        }

        deserializer.deserialize_str(StreamPipelineVisitor)
    }
}

/// Client decode capabilities needed before the host creates its encoder.
///
/// These mirror the video subset of `ClientHelloMsg`. They travel in the
/// authenticated setup request because protocol order requires the host to
/// create the real encoder before it can send an authoritative `ServerHello`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientVideoCapabilitiesMsg {
    #[serde(default)]
    pub h264: bool,
    #[serde(default)]
    pub h265: bool,
    #[serde(default)]
    pub av1: bool,
    #[serde(default)]
    pub yuv444: bool,
    #[serde(default)]
    pub main10: bool,
    #[serde(default)]
    pub main12: bool,
    #[serde(default)]
    pub full_range: bool,
    #[serde(default)]
    pub identity_matrix: bool,
    /// Client can consume BT.601 matrix coefficients.
    ///
    /// Absent/false retains the safe legacy answer for peers predating this
    /// additive capability bit.
    #[serde(default)]
    pub bt601_matrix: bool,
    /// Client can consume BT.2020 non-constant-luminance matrix coefficients.
    ///
    /// Absent/false retains the safe legacy answer for peers predating this
    /// additive capability bit.
    #[serde(default)]
    pub bt2020_ncl_matrix: bool,
    /// Client presents an IEC 61966-2-1 sRGB-coded SDR stream (H.273
    /// transfer characteristics 13, token `srgb`) as sRGB, and accepts it as
    /// the exact answer to a `bt709` SDR request.
    ///
    /// A host whose capture delivers linear light (Windows FP16 scRGB) then
    /// re-encodes with the sRGB curve the compositor linearised with, so the
    /// stream carries the desktop's own code values, and says so. Absent or
    /// false keeps the legacy BT.709 re-encoding for peers predating this
    /// additive capability bit.
    #[serde(default, skip_serializing_if = "is_false")]
    pub srgb_transfer: bool,
}

impl ClientVideoCapabilitiesMsg {
    #[must_use]
    pub fn from_client_hello(hello: &ClientHelloMsg) -> Self {
        Self {
            h264: hello.supports_h264,
            h265: hello.supports_h265,
            av1: hello.supports_av1,
            yuv444: hello.supports_yuv444,
            main10: hello.supports_main10,
            main12: hello.supports_main12,
            full_range: hello.supports_full_range,
            identity_matrix: hello.supports_identity_matrix,
            bt601_matrix: hello.supports_bt601_matrix,
            bt2020_ncl_matrix: hello.supports_bt2020_ncl_matrix,
            srgb_transfer: hello.supports_srgb_transfer,
        }
    }
}

/// Auth-time video request used to create the first, authoritative media plan.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InitialVideoRequestMsg {
    pub quality: QualitySettings,
    pub capabilities: ClientVideoCapabilitiesMsg,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<StreamPipeline>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QualitySettings {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub quality_bias: f64,
    pub max_fps: u32,
    pub max_bandwidth_mbps: f64,
    pub codec: String,
    pub chroma: String,
    /// Whether `codec` is exact, adaptive-performance preference, or a
    /// colour-fidelity target. Absent means exact for old clients.
    #[serde(default, skip_serializing_if = "is_exact_video_selection")]
    pub video_selection: VideoSelectionIntent,
    /// Requested coded component depth, as a `BitDepth` token (`8`/`10`/`12`).
    ///
    /// The host serves the deepest depth it can that is no deeper than this,
    /// and reports any reduction rather than applying it silently.
    #[serde(default = "default_bit_depth")]
    pub bit_depth: String,
    /// Requested coded sample range (`limited`/`full`).
    #[serde(default = "default_color_range")]
    pub color_range: String,
    /// Requested matrix coefficients (`bt709`/`identity`/`bt601`/`bt2020ncl`).
    #[serde(default = "default_color_matrix")]
    pub color_matrix: String,
    /// Requested transfer characteristics (`bt709`/`srgb`/`pq`/`hlg`).
    ///
    /// **This is the field that asks for HDR.** `pq` (SMPTE ST 2084) is the
    /// only value that means "compose, capture and encode this desktop wide":
    /// it is what makes a host apply an HDR EDID, enable Advanced Color, and
    /// take a wide capture format. Depth alone does not, because 10-bit BT.709
    /// SDR is an ordinary and useful thing to ask for -- banding headroom
    /// without any HDR involvement.
    ///
    /// Defaults to `bt709` so a client that predates the field, or one that
    /// simply does not want HDR, is unchanged.
    #[serde(default = "default_transfer")]
    pub transfer: String,
    /// Requested colour primaries (`bt709`/`bt2020`/`display_p3`).
    ///
    /// Carried beside `transfer` because HDR10 is both: PQ over BT.2020. A
    /// host that honoured one and not the other would produce a stream whose
    /// signalling contradicts its pixels.
    #[serde(default = "default_color_primaries")]
    pub color_primaries: String,
    /// What the encoder should optimise for (`interactive`/`quality`).
    ///
    /// `interactive` is latency-first and is what Arcen has always encoded.
    /// `quality` lets the encoder spend more per frame, for grading and VFX
    /// review where the image is judged rather than driven.
    #[serde(default = "default_encode_intent")]
    pub encode_intent: String,
    /// What to preserve when the link is tight (`detail`/`motion`).
    ///
    /// Absent means `detail`, which is the historical behaviour: keep
    /// per-frame quality and let frame rate fall.
    #[serde(default = "default_motion_priority")]
    pub motion_priority: String,
    pub force_lossless: bool,
    pub intra_refresh: bool,
    pub enable_audio: bool,
    pub audio_bitrate_kbps: u32,
}

impl Default for QualitySettings {
    fn default() -> Self {
        Self {
            msg_type: "quality_settings".to_string(),
            quality_bias: 0.5,
            max_fps: 60,
            max_bandwidth_mbps: 50.0,
            codec: "h264".to_string(),
            chroma: "yuv422".to_string(),
            video_selection: VideoSelectionIntent::Exact,
            bit_depth: default_bit_depth(),
            color_range: default_color_range(),
            color_matrix: default_color_matrix(),
            transfer: default_transfer(),
            color_primaries: default_color_primaries(),
            encode_intent: default_encode_intent(),
            motion_priority: default_motion_priority(),
            force_lossless: false,
            intra_refresh: false,
            enable_audio: true,
            audio_bitrate_kbps: 128,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthRequest {
    #[serde(rename = "type")]
    pub msg_type: String,
    #[serde(default = "default_auth_methods")]
    pub auth_methods: Vec<String>,
    #[serde(default)]
    pub challenge: String,
    #[serde(default)]
    pub salt: String,
    #[serde(default)]
    pub auth_mode: Option<String>,
    /// Exact bounded host-provided disclaimer text, when operator policy enables it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disclaimer: Option<String>,
    /// The disclaimer only a sign-in on this connection must acknowledge,
    /// sent instead of [`Self::disclaimer`] while the host holds a session
    /// a Deck may resume: a resuming Deck ignores it (its grant is bound to
    /// the disclaimer it acknowledged when it signed in), and a Deck that
    /// signs in shows it and acknowledges it in
    /// `AuthResponse.disclaimer_acceptance_sha256`. Same bounds as
    /// [`Self::disclaimer`]. Older Decks do not read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_in_disclaimer: Option<String>,
    /// Optional pre-auth host multi-monitor-v1 offer. Legacy hosts omit it,
    /// which means clients must remain primary-only during authentication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_monitor_v1: Option<AuthMultiMonitorOfferMsg>,
}

fn default_auth_methods() -> Vec<String> {
    vec!["password".to_string(), "token".to_string()]
}

impl AuthRequest {
    /// Attaches a validated pre-auth host multi-monitor-v1 offer.
    ///
    /// # Errors
    ///
    /// Returns an error when the advertised offer is internally inconsistent.
    pub fn with_multi_monitor_v1_offer(
        mut self,
        offer: AuthMultiMonitorOfferMsg,
    ) -> Result<Self, MultiMonitorValidationError> {
        crate::multi_monitor::attach_auth_request_multi_monitor_v1_offer(&mut self, offer)?;
        Ok(self)
    }

    /// Returns the optional pre-auth host multi-monitor-v1 offer.
    #[must_use]
    pub fn multi_monitor_v1_offer(&self) -> Option<&AuthMultiMonitorOfferMsg> {
        self.multi_monitor_v1.as_ref()
    }

    /// Returns validated evidence that the host advertised multi-monitor-v1
    /// support before authentication.
    ///
    /// # Errors
    ///
    /// Returns an error when the host did not advertise the offer or when the
    /// stored offer is internally inconsistent.
    pub fn required_multi_monitor_v1_offer(
        &self,
    ) -> Result<AdvertisedMultiMonitorOffer<'_>, AuthRequestMultiMonitorOfferError> {
        crate::multi_monitor::required_auth_request_multi_monitor_v1_offer(self)
    }

    /// Advertises direct-transport resume only when host policy supports it.
    #[must_use]
    pub fn with_resume_support(mut self, supported: bool) -> Self {
        self.auth_methods
            .retain(|method| method != AUTH_METHOD_RESUME);
        if supported {
            self.auth_methods.push(AUTH_METHOD_RESUME.to_owned());
        }
        self
    }

    /// Returns whether direct-transport resume was explicitly advertised.
    #[must_use]
    pub fn supports_resume(&self) -> bool {
        self.auth_methods
            .iter()
            .any(|method| method == AUTH_METHOD_RESUME)
    }
}

/// A single physical display on the client, reported to the host so it can
/// build a matching X session (native resolution, one virtual output per
/// monitor). Physical-pixel dimensions + a separate `scale` follow the
/// RustDesk `DisplayInfo` convention; the IronRDP validation rules (even
/// width, exactly one primary at 0,0) are enforced when this is populated.
///
/// The physical-size + identity fields (`width_mm`/`height_mm`/`vendor`/
/// `model`/`serial`) let the HOST synthesize a spec-correct EDID for the
/// virtual head: real millimetres give the right DPI (fonts scale correctly),
/// and the vendor/product identity can be surfaced to pro apps. We deliberately
/// do NOT ship a raw EDID blob from macOS clients — Apple Silicon exposes no
/// raw EDID at all (the DCP framebuffer path has no `IODisplayEDID`), so the
/// host synthesizes from these attributes instead. The `edid` field stays as an
/// optional passthrough for platforms that *do* expose a real blob (Intel Macs,
/// some external displays); empty ⇒ "host, please synthesize".
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ClientMonitor {
    /// Client-local display id (macOS CGDirectDisplayID). Session-local, not
    /// stable across reconnect — used only for the legacy compatibility
    /// roster. Multi-monitor-v1 uses [`ClientDisplayId`] instead.
    pub id: u32,
    /// Position of this monitor in the client's virtual desktop, in points.
    /// The primary monitor is at (0, 0).
    pub x: i32,
    pub y: i32,
    /// True framebuffer pixels (Retina-aware). Even by construction.
    pub width_px: u32,
    pub height_px: u32,
    /// Backing scale factor (1.0 non-Retina, 2.0 Retina, 1.5 some Intel modes).
    pub scale: f32,
    /// Nominal refresh rate in Hz (60 when the OS reports 0, e.g. built-in panels).
    pub refresh_hz: u32,
    /// Exactly one monitor in a layout is primary.
    pub is_primary: bool,
    /// Human-readable name for logs / the Displays panel.
    pub name: String,
    /// Physical size in millimetres (`CGDisplayScreenSize`). 0.0 when unknown;
    /// the host then falls back to deriving mm from `scale`.
    #[serde(default)]
    pub width_mm: f32,
    #[serde(default)]
    pub height_mm: f32,
    /// Display identity (`CGDisplay{Vendor,Model,Serial}Number`). 0 when unknown.
    /// The host may fold these into the synthesized EDID's manufacturer/product
    /// fields (external displays); built-in Apple panels keep the Flame-friendly
    /// Eizo identity by default.
    #[serde(default)]
    pub vendor: u32,
    #[serde(default)]
    pub model: u32,
    #[serde(default)]
    pub serial: u32,
    /// Optional raw EDID (base64). Empty on macOS/Apple-Silicon (no raw EDID
    /// exposed) ⇒ host synthesizes from the attributes above. Reserved for
    /// platforms that expose a real blob.
    #[serde(default)]
    pub edid: String,
    /// What this display can show: gamut and HDR. Absent from a Deck that
    /// predates it, and then a host falls back to its own defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<DisplayColorMsg>,
    /// Clockwise rotation of the display in degrees (0, 90, 180 or 270), as
    /// its operating system applies it (the multi-monitor descriptors'
    /// `rotation`). It does not change how `width_px`/`height_px` are read.
    /// Absent (0) from a Deck that predates it.
    #[serde(default, skip_serializing_if = "is_zero_rotation")]
    pub rotation_degrees: u16,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if signature"
)]
fn is_zero_rotation(degrees: &u16) -> bool {
    *degrees == 0
}

/// The widest standard gamut a client display can show.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DisplayGamutMsg {
    /// sRGB / BT.709 primaries.
    #[default]
    Srgb,
    /// Display P3 (DCI-P3 primaries, D65 white).
    DisplayP3,
    /// BT.2020 primaries.
    Bt2020,
}

/// A client display's colour capability, as its operating system states it.
///
/// Only facts the client actually read are sent. `hdr_headroom` is how far
/// above SDR white the display can reach (macOS:
/// `maximumPotentialExtendedDynamicRangeColorComponentValue`); `1.0` means
/// SDR only and `0.0` unknown. The luminance fields are present only when
/// the platform states them, for example from the display's EDID HDR static
/// metadata; macOS exposes none, and a host derives them from the headroom
/// with the shared rule in `arcen_media::display_color`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct DisplayColorMsg {
    #[serde(default)]
    pub gamut: DisplayGamutMsg,
    #[serde(default)]
    pub hdr_headroom: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_nits: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_frame_average_nits: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_nits: Option<f32>,
}

#[non_exhaustive]
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct AuthResponse {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub method: String,
    pub username: String,
    pub credential: String,
    /// Primary display size in physical pixels. The host reads this from the
    /// auth response (before it creates the session) to size the session's X
    /// server — see `server/main.py` `create_session(width, height)`.
    pub screen_width: u32,
    pub screen_height: u32,
    /// Full client display layout. Empty when enumeration is unavailable, in
    /// which case the host falls back to its configured default size. At
    /// most [`MAX_AUTH_RESPONSE_MONITORS`]: an answer naming more is
    /// malformed, refused while it is read.
    #[serde(default, deserialize_with = "deserialize_auth_monitors")]
    pub monitors: Vec<ClientMonitor>,
    /// Additive multi-monitor-v1 auth-time request carrying the requested
    /// topology plus the client's ordered carrier support after the host
    /// explicitly advertised an offer. Old peers ignore it and remain
    /// primary-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_monitor_v1: Option<AuthMultiMonitorRequestMsg>,
    /// How the client wants displays handled: "match_layout" | "single_primary"
    /// | "windowed" | "pick".
    #[serde(default)]
    pub displays_mode: String,
    /// Video intent and decode limits available before host display/encoder
    /// creation. Old clients omit this and retain the previous host-default
    /// startup followed by `quality_settings` behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_video: Option<InitialVideoRequestMsg>,
    /// Attempt-scoped diagnostic correlation UUID generated by the Deck.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_log_id: Option<String>,
    /// Lowercase SHA-256 acknowledgment of the exact displayed disclaimer text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disclaimer_acceptance_sha256: Option<String>,
    /// Client IANA time-zone identifier captured for this connection attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// Explicit opt-in requested during successful initial authentication.
    #[serde(default, skip_serializing_if = "is_false")]
    pub resume_requested: bool,
    /// 32-byte Deck holder nonce encoded by the integrating client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_holder_nonce: Option<String>,
    /// Opaque direct-transport resume grant presented on a resume attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_grant: Option<String>,
    /// Requested cursor authority for this connection.
    #[serde(default, skip_serializing_if = "is_local_cursor_mode")]
    pub cursor_preference: CursorMode,
    /// The client can draw host cursor images (`FrameType::CursorUpdate`).
    ///
    /// Sent at authentication because a host may fix how its desktop
    /// reports the cursor when it opens that desktop (a Wayland `ScreenCast`
    /// stream's `cursor-mode`). Absent and `false` for every older client.
    #[serde(default, skip_serializing_if = "is_false")]
    pub cursor_image_v1: bool,
    /// The client draws its cursor where the host reports its pointer
    /// (`FrameType::CursorPosition`, [`crate::cursor_position`]) when the
    /// host pointer moves for a reason the client did not cause. Absent and
    /// `false` for every older client, which never receives the record.
    #[serde(default, skip_serializing_if = "is_false")]
    pub cursor_position_v1: bool,
    /// The automatic cursor: a host that knows it ignores
    /// [`Self::cursor_preference`] and decides itself
    /// (`arcen_input::resolve_automatic_cursor_mode`): a host that sends
    /// cursor images serves Local (the client draws them); one that sends
    /// none draws the pointer into the video and says so with
    /// [`CursorModeResultMsg::automatic`]. A host that does not know it
    /// serves `cursor_preference` exactly as before, so the preference is the
    /// client's request to older hosts. Absent and `false` for every older
    /// client, which never gets a host-drawn pointer it did not ask for.
    #[serde(default, skip_serializing_if = "is_false")]
    pub cursor_automatic_v1: bool,
    /// Explicit client instruction to replace a persistent desktop whose
    /// committed multi-monitor topology cannot serve this request.
    ///
    /// A desktop's committed topology is fixed for its whole lifetime, so a
    /// desktop created without one can never grow into Match My Layout on a
    /// later reconnect. Replacing it is destructive -- the user's running
    /// remote applications are lost -- so the host must never infer this
    /// from the mismatch alone. The client sets it only after the user has
    /// explicitly chosen to start fresh. Absent and `false` for every
    /// existing peer, which keeps the previous refuse-and-explain behaviour.
    #[serde(default, skip_serializing_if = "is_false")]
    pub replace_incompatible_desktop: bool,
    /// The client can apply exact still-image tiles (lossless refinement,
    /// ADR 0016) and the user has it switched on. Sent at authentication
    /// because the host starts its encoder before the hellos. Absent for
    /// every older client and whenever the client's switch is off; the host
    /// then never grants the refine lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lossless_refine_v1: Option<crate::refine::LosslessRefineCapability>,
    /// The client keeps a per-monitor canvas and applies canvas records
    /// (ADR 0028), within these limits. Sent at authentication, like
    /// `lossless_refine_v1`. Absent for every older client and whenever the
    /// client's canvas is switched off; the host then never sends a canvas
    /// record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas_v1: Option<crate::canvas::CanvasCapability>,
    /// The refresh each Deck display shows frames at, apart from the
    /// virtual display mode the Deck asks the host to create
    /// (`ClientMonitor::refresh_hz`, which a Deck keeps at or below 60 Hz so
    /// a `HiDPI` mode fits an EDID 1.4 timing), and which display shows a
    /// single-stream session. Absent from a Deck that predates it: a host
    /// then follows the requested mode's refresh, as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_refresh_v1: Option<DeckDisplayRefreshMsg>,
    /// What the Deck's user asked for the host's desk while attached:
    /// `private` (its monitors blanked and its input blocked, the Deck's
    /// default) or `visible` (they turned desk privacy off). Sent at
    /// authentication because a Pier makes the desk private before it
    /// sends its hello. A free-form token: a Pier reads absent (an older
    /// Deck) and anything it does not know as `private`
    /// (`arcen_session::console_session::desk_privacy::DeckDeskPrivacy`),
    /// and the administrator's `privacy.desk` decides whether it is asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desk_privacy_request: Option<String>,
    /// The Deck can show a confirmed change of account
    /// ([`AccountSwitchOfferMsg`]) and answer it. Only a Deck that sets it
    /// is ever sent an offer; a Pier refuses every other Deck exactly as
    /// before. Absent and `false` for every older Deck.
    #[serde(default, skip_serializing_if = "is_false")]
    pub account_switch_v1: bool,
    /// What this sign-in is for. `pair` checks the credentials and issues a
    /// status token and nothing else (no session slot, no desktop, no
    /// displays; ADR 0033). Absent for every older peer: a session.
    #[serde(
        default,
        skip_serializing_if = "crate::paired_status::SignInPurpose::is_session"
    )]
    pub purpose: crate::paired_status::SignInPurpose,
    /// The peer asks for a status token, to ask this Pier later whether it
    /// is free without signing in (ADR 0033). Honoured only on a sign-in
    /// that succeeds. Absent and `false` for every older peer.
    #[serde(default, skip_serializing_if = "is_false")]
    pub status_token_requested: bool,
}

/// Whether a sign-in answer that did not parse as an [`AuthResponse`] is
/// another message (a JSON object of another `type`) rather than an answer
/// that cannot be read. Only the type is read: no JSON tree of the answer,
/// which may carry the password, is built, and nothing of it is kept.
#[must_use]
pub fn auth_response_is_another_message(text: &str) -> bool {
    crate::lanes::session_text_type(text).is_some_and(|kind| kind != AUTH_RESPONSE)
}

/// Why a Deck's sign-in answer was not read ([`read_auth_response`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthResponseRefusal {
    /// A message of another `type`: the wrong frame, not a sign-in answer.
    AnotherMessage,
    /// Not a message, or an `auth_response` that cannot be read; what the
    /// log may say about it.
    Malformed(Option<RejectedRecord>),
}

/// Reads a Deck's answer to the sign-in prompt: its `type` first, which
/// must be [`AUTH_RESPONSE`], then the answer itself, typed, under the
/// shared limits. Only the type is read before the typed parse (no JSON
/// tree of an answer that may carry the password), and nothing of a
/// refused text is kept.
///
/// A record of another type that happens to have every field of an answer
/// is the wrong frame, never a sign-in (#713 R3-11): before, the Linux Pier
/// parsed any such record and routed it by its `method`.
///
/// # Errors
///
/// [`AuthResponseRefusal`]: another message, or a malformed answer.
pub fn read_auth_response(text: &str) -> Result<AuthResponse, AuthResponseRefusal> {
    match crate::lanes::session_text_type(text) {
        None => return Err(AuthResponseRefusal::Malformed(None)),
        Some(kind) if kind != AUTH_RESPONSE => return Err(AuthResponseRefusal::AnotherMessage),
        Some(_) => {}
    }
    serde_json::from_str::<AuthResponse>(text)
        .map_err(|error| AuthResponseRefusal::Malformed(Some(RejectedRecord::of(&error))))
}

/// Why a host's answer was not read as an `auth_result`
/// ([`read_auth_result`]).
#[derive(Debug)]
pub enum AuthResultRefusal {
    /// A message of another `type`, or with none (`None`): the wrong frame,
    /// not an answer to the sign-in.
    AnotherMessage(Option<String>),
    /// Not JSON, or an `auth_result` that cannot be read.
    Malformed(serde_json::Error),
}

/// Reads a host's `auth_result` as the Deck reads it: one JSON tree, whose
/// `type` must be [`AUTH_RESULT`], then the answer, typed
/// ([`auth_result_from_value`]). A relay that judges a session's answer
/// uses this too, so the relay and the Deck never read one answer two ways:
/// what one cannot read, the other does not act on.
///
/// # Errors
///
/// [`AuthResultRefusal`]: another message, or a malformed answer.
pub fn read_auth_result(text: &str) -> Result<AuthResult, AuthResultRefusal> {
    serde_json::from_str::<serde_json::Value>(text)
        .map_err(AuthResultRefusal::Malformed)
        .and_then(auth_result_from_value)
}

/// [`read_auth_result`] of an answer already read as JSON.
///
/// # Errors
///
/// [`AuthResultRefusal`]: another message, or a malformed answer.
pub fn auth_result_from_value(value: serde_json::Value) -> Result<AuthResult, AuthResultRefusal> {
    match value.get("type").and_then(serde_json::Value::as_str) {
        Some(AUTH_RESULT) => {}
        other => return Err(AuthResultRefusal::AnotherMessage(other.map(str::to_owned))),
    }
    serde_json::from_value(value).map_err(AuthResultRefusal::Malformed)
}

/// What a log may say about a peer record that failed its typed parse: the
/// failure's class and position, never serde's message, which quotes the
/// rejected value (`unknown variant "…"`, `invalid type: string "…"`). Before
/// sign-in that value is an unauthenticated peer's text, and in a sign-in
/// answer it may be the password.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RejectedRecord {
    /// `syntax`, `data`, `eof` or `io` (`serde_json::error::Category`).
    pub class: &'static str,
    /// The 1-based line where parsing stopped.
    pub line: usize,
    /// The 1-based column where parsing stopped.
    pub column: usize,
}

impl RejectedRecord {
    /// The loggable part of `error`.
    #[must_use]
    pub fn of(error: &serde_json::Error) -> Self {
        use serde_json::error::Category;
        Self {
            class: match error.classify() {
                Category::Io => "io",
                Category::Syntax => "syntax",
                Category::Data => "data",
                Category::Eof => "eof",
            },
            line: error.line(),
            column: error.column(),
        }
    }
}

impl fmt::Display for RejectedRecord {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} error at line {} column {}",
            self.class, self.line, self.column
        )
    }
}

/// How a Deck asks for its displays to be handled
/// ([`AuthResponse::displays_mode`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplaysMode {
    /// `single_primary`, or no mode at all (a Deck that predates the field).
    SinglePrimary,
    /// `windowed`.
    Windowed,
    /// `match_layout`.
    MatchLayout,
    /// `pick`.
    Pick,
}

/// A `displays_mode` the protocol does not define. Its text is never kept,
/// logged or sent back: only its length is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownDisplaysMode {
    /// The length, in bytes, of what the Deck sent.
    pub len: usize,
}

impl fmt::Display for UnknownDisplaysMode {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("display mode is not supported by this host")
    }
}

impl std::error::Error for UnknownDisplaysMode {}

impl DisplaysMode {
    /// Reads a Deck's `displays_mode`.
    ///
    /// # Errors
    ///
    /// [`UnknownDisplaysMode`] for any other text.
    pub fn parse(mode: &str) -> Result<Self, UnknownDisplaysMode> {
        match mode {
            "" | "single_primary" => Ok(Self::SinglePrimary),
            "windowed" => Ok(Self::Windowed),
            "match_layout" => Ok(Self::MatchLayout),
            "pick" => Ok(Self::Pick),
            other => Err(UnknownDisplaysMode { len: other.len() }),
        }
    }

    /// The protocol token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::SinglePrimary => "single_primary",
            Self::Windowed => "windowed",
            Self::MatchLayout => "match_layout",
            Self::Pick => "pick",
        }
    }

    /// The refusal a host sends for a mode it does not serve: it names only
    /// the protocol token, never what the Deck sent.
    #[must_use]
    pub fn unsupported(self) -> String {
        format!(
            "display mode {:?} is not supported by this host",
            self.token()
        )
    }
}

/// The most displays [`DeckDisplayRefreshMsg::displays`] is read for; any
/// further entry is ignored.
pub const MAX_DECK_DISPLAY_REFRESH_ENTRIES: usize = 16;

/// The most displays [`AuthResponse::monitors`] may list. A sign-in answer
/// naming more is malformed: it is refused while it is read, before the
/// entries are kept. No Deck has more displays; how many a session streams
/// is a separate, smaller limit (`MAX_MULTI_MONITOR_COUNT`).
pub const MAX_AUTH_RESPONSE_MONITORS: usize = 16;

/// [`AuthResponse::monitors`], refused past [`MAX_AUTH_RESPONSE_MONITORS`].
fn deserialize_auth_monitors<'de, D>(deserializer: D) -> Result<Vec<ClientMonitor>, D::Error>
where
    D: Deserializer<'de>,
{
    struct MonitorsVisitor;

    impl<'de> Visitor<'de> for MonitorsVisitor {
        type Value = Vec<ClientMonitor>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "at most {MAX_AUTH_RESPONSE_MONITORS} monitors")
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut monitors = Vec::new();
            while let Some(monitor) = sequence.next_element()? {
                if monitors.len() == MAX_AUTH_RESPONSE_MONITORS {
                    return Err(de::Error::invalid_length(
                        MAX_AUTH_RESPONSE_MONITORS + 1,
                        &self,
                    ));
                }
                monitors.push(monitor);
            }
            Ok(monitors)
        }
    }

    deserializer.deserialize_seq(MonitorsVisitor)
}

/// [`DeckDisplayRefreshMsg::displays`]: the first
/// [`MAX_DECK_DISPLAY_REFRESH_ENTRIES`] entries; any further entry is
/// skipped while it is read, never kept.
fn deserialize_refresh_entries<'de, D>(
    deserializer: D,
) -> Result<Vec<DeckPanelRefreshMsg>, D::Error>
where
    D: Deserializer<'de>,
{
    struct RefreshVisitor;

    impl<'de> Visitor<'de> for RefreshVisitor {
        type Value = Vec<DeckPanelRefreshMsg>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a list of display refresh rates")
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut displays = Vec::new();
            while displays.len() < MAX_DECK_DISPLAY_REFRESH_ENTRIES {
                let Some(display) = sequence.next_element()? else {
                    return Ok(displays);
                };
                displays.push(display);
            }
            while sequence.next_element::<de::IgnoredAny>()?.is_some() {}
            Ok(displays)
        }
    }

    deserializer.deserialize_seq(RefreshVisitor)
}

/// The highest display refresh a host reads from a Deck; a larger value is
/// read as this.
pub const MAX_DECK_DISPLAY_REFRESH_HZ: u32 = 240;

/// The Deck displays' own refresh rates ([`AuthResponse::display_refresh_v1`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeckDisplayRefreshMsg {
    /// The display (`ClientMonitor::id`) that shows a single-stream session:
    /// the one its window is on when the Deck connects. Absent when the Deck
    /// cannot tell; the host then takes the primary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_display_id: Option<u32>,
    /// Each display's refresh, by `ClientMonitor::id` (also
    /// `RequestedMonitorDescriptorMsg::client_monitor_id`). Read for the
    /// first [`MAX_DECK_DISPLAY_REFRESH_ENTRIES`] entries only.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_refresh_entries"
    )]
    pub displays: Vec<DeckPanelRefreshMsg>,
}

/// One Deck display's refresh.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeckPanelRefreshMsg {
    /// `ClientMonitor::id`.
    pub id: u32,
    /// The highest nominal rate the display shows frames at (a variable-rate
    /// panel's maximum), in hertz.
    pub refresh_hz: u32,
}

impl DeckDisplayRefreshMsg {
    /// The refresh of the display that shows a single-stream session
    /// ([`Self::stream_display_id`]), when the Deck stated both.
    #[must_use]
    pub fn stream_refresh_hz(&self) -> Option<u32> {
        self.stream_display_id.and_then(|id| self.refresh_of(id))
    }

    /// The refresh of display `id`, when the Deck stated a usable one.
    #[must_use]
    pub fn refresh_of(&self, id: u32) -> Option<u32> {
        self.displays
            .iter()
            .take(MAX_DECK_DISPLAY_REFRESH_ENTRIES)
            .find(|display| display.id == id)
            .map(|display| display.refresh_hz.min(MAX_DECK_DISPLAY_REFRESH_HZ))
            .filter(|refresh| *refresh > 0)
    }
}

impl std::fmt::Debug for AuthResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuthResponse")
            .field("msg_type", &self.msg_type)
            .field("method", &self.method)
            .field("username", &self.username)
            .field("credential", &"<redacted>")
            .field("screen_width", &self.screen_width)
            .field("screen_height", &self.screen_height)
            .field("monitors", &self.monitors)
            .field("multi_monitor_v1", &self.multi_monitor_v1)
            .field("displays_mode", &self.displays_mode)
            .field("initial_video", &self.initial_video)
            .field("session_log_id", &self.session_log_id)
            .field(
                "disclaimer_acceptance_sha256",
                &self.disclaimer_acceptance_sha256,
            )
            .field("timezone", &self.timezone)
            .field("resume_requested", &self.resume_requested)
            .field(
                "resume_holder_nonce",
                &self.resume_holder_nonce.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "resume_grant",
                &self.resume_grant.as_ref().map(|_| "<redacted>"),
            )
            .field("cursor_preference", &self.cursor_preference)
            .field("cursor_image_v1", &self.cursor_image_v1)
            .field("cursor_position_v1", &self.cursor_position_v1)
            .field("cursor_automatic_v1", &self.cursor_automatic_v1)
            .field("lossless_refine_v1", &self.lossless_refine_v1)
            .field("canvas_v1", &self.canvas_v1)
            .field("display_refresh_v1", &self.display_refresh_v1)
            .field("desk_privacy_request", &self.desk_privacy_request)
            .field("account_switch_v1", &self.account_switch_v1)
            .field("purpose", &self.purpose)
            .field("status_token_requested", &self.status_token_requested)
            .finish()
    }
}

/// The sign-in password and the resume holder nonce and grant are wiped
/// whenever an `AuthResponse` is dropped, so a host refusing a sign-in at any
/// step cannot leave them behind in freed memory.
impl Drop for AuthResponse {
    fn drop(&mut self) {
        self.wipe_secrets();
    }
}

impl zeroize::ZeroizeOnDrop for AuthResponse {}

impl AuthResponse {
    /// The display mode this sign-in asks for ([`DisplaysMode::parse`]).
    ///
    /// # Errors
    ///
    /// [`UnknownDisplaysMode`], which keeps nothing of the text.
    pub fn requested_displays_mode(&self) -> Result<DisplaysMode, UnknownDisplaysMode> {
        DisplaysMode::parse(&self.displays_mode)
    }

    /// Monitors this sign-in asked to be streamed: its multi-monitor
    /// request's displays, or one without a request (primary only). For
    /// the Pier's session summary.
    #[must_use]
    pub fn requested_monitor_count(&self) -> u32 {
        self.multi_monitor_v1
            .as_ref()
            .map_or(1, AuthMultiMonitorRequestMsg::monitor_count)
    }

    /// Wipes the password, resume holder nonce and resume grant now and
    /// leaves them empty. Dropping the response does the same.
    pub fn wipe_secrets(&mut self) {
        use zeroize::Zeroize;
        self.credential.zeroize();
        self.resume_holder_nonce.zeroize();
        self.resume_grant.zeroize();
    }

    pub fn password(username: impl Into<String>, credential: impl Into<String>) -> Self {
        Self {
            msg_type: AUTH_RESPONSE.to_string(),
            method: "password".to_string(),
            username: username.into(),
            credential: credential.into(),
            screen_width: 0,
            screen_height: 0,
            monitors: Vec::new(),
            multi_monitor_v1: None,
            displays_mode: String::new(),
            initial_video: None,
            session_log_id: None,
            disclaimer_acceptance_sha256: None,
            timezone: None,
            resume_requested: false,
            resume_holder_nonce: None,
            resume_grant: None,
            cursor_preference: CursorMode::Local,
            cursor_image_v1: false,
            cursor_position_v1: false,
            cursor_automatic_v1: false,
            replace_incompatible_desktop: false,
            lossless_refine_v1: None,
            canvas_v1: None,
            display_refresh_v1: None,
            desk_privacy_request: None,
            account_switch_v1: false,
            purpose: crate::paired_status::SignInPurpose::Session,
            status_token_requested: false,
        }
    }

    pub fn pam(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            msg_type: AUTH_RESPONSE.to_string(),
            method: "pam".to_string(),
            username: username.into(),
            credential: password.into(),
            screen_width: 0,
            screen_height: 0,
            monitors: Vec::new(),
            multi_monitor_v1: None,
            displays_mode: String::new(),
            initial_video: None,
            session_log_id: None,
            disclaimer_acceptance_sha256: None,
            timezone: None,
            resume_requested: false,
            resume_holder_nonce: None,
            resume_grant: None,
            cursor_preference: CursorMode::Local,
            cursor_image_v1: false,
            cursor_position_v1: false,
            cursor_automatic_v1: false,
            replace_incompatible_desktop: false,
            lossless_refine_v1: None,
            canvas_v1: None,
            display_refresh_v1: None,
            desk_privacy_request: None,
            account_switch_v1: false,
            purpose: crate::paired_status::SignInPurpose::Session,
            status_token_requested: false,
        }
    }

    pub fn token(username: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            msg_type: AUTH_RESPONSE.to_string(),
            method: "token".to_string(),
            username: username.into(),
            credential: token.into(),
            screen_width: 0,
            screen_height: 0,
            monitors: Vec::new(),
            multi_monitor_v1: None,
            displays_mode: String::new(),
            initial_video: None,
            session_log_id: None,
            disclaimer_acceptance_sha256: None,
            timezone: None,
            resume_requested: false,
            resume_holder_nonce: None,
            resume_grant: None,
            cursor_preference: CursorMode::Local,
            cursor_image_v1: false,
            cursor_position_v1: false,
            cursor_automatic_v1: false,
            replace_incompatible_desktop: false,
            lossless_refine_v1: None,
            canvas_v1: None,
            display_refresh_v1: None,
            desk_privacy_request: None,
            account_switch_v1: false,
            purpose: crate::paired_status::SignInPurpose::Session,
            status_token_requested: false,
        }
    }

    /// Creates a credential-free response for optional no-auth metadata exchange.
    pub fn none() -> Self {
        Self {
            msg_type: AUTH_RESPONSE.to_string(),
            method: "none".to_string(),
            username: String::new(),
            credential: String::new(),
            screen_width: 0,
            screen_height: 0,
            monitors: Vec::new(),
            multi_monitor_v1: None,
            displays_mode: String::new(),
            initial_video: None,
            session_log_id: None,
            disclaimer_acceptance_sha256: None,
            timezone: None,
            resume_requested: false,
            resume_holder_nonce: None,
            resume_grant: None,
            cursor_preference: CursorMode::Local,
            cursor_image_v1: false,
            cursor_position_v1: false,
            cursor_automatic_v1: false,
            replace_incompatible_desktop: false,
            lossless_refine_v1: None,
            canvas_v1: None,
            display_refresh_v1: None,
            desk_privacy_request: None,
            account_switch_v1: false,
            purpose: crate::paired_status::SignInPurpose::Session,
            status_token_requested: false,
        }
    }

    /// Creates a credential-free direct-transport resume response.
    pub fn resume(holder_nonce: impl Into<String>, resume_grant: impl Into<String>) -> Self {
        let mut response = Self::none();
        response.method = AUTH_METHOD_RESUME.to_owned();
        response.resume_holder_nonce = Some(holder_nonce.into());
        response.resume_grant = Some(resume_grant.into());
        response
    }

    /// The Deck display refresh a session's frame rate follows. `None` when
    /// the Deck named none.
    ///
    /// A multi-monitor request follows its fastest display: the host serves
    /// each monitor at no more than its own display
    /// ([`Self::monitor_display_refresh_hz`]), so a slow display never caps
    /// a fast one. A single stream follows the display that shows it
    /// ([`DeckDisplayRefreshMsg::stream_display_id`]), else the primary (or
    /// first) legacy monitor. Each display's own refresh
    /// ([`Self::display_refresh_v1`]) is taken when the Deck stated it, else
    /// the refresh of the mode it asked for (an older Deck: exactly what
    /// hosts followed before).
    #[must_use]
    pub fn display_refresh_hz(&self) -> Option<u32> {
        if let Some(request) = self.multi_monitor_v1.as_ref() {
            return request
                .requested_topology()
                .monitors()
                .iter()
                .filter_map(|monitor| self.monitor_display_refresh_hz(monitor))
                .max();
        }
        self.stream_display_refresh_hz()
    }

    /// The refresh of the Deck display that shows a single-stream session
    /// (also a multi-monitor request a host serves as one stream): the
    /// display [`DeckDisplayRefreshMsg::stream_display_id`] names, else the
    /// primary (or first) legacy monitor; its stated refresh, else its
    /// requested mode's. `None` when the Deck named none.
    #[must_use]
    pub fn stream_display_refresh_hz(&self) -> Option<u32> {
        let stated = self.display_refresh_v1.as_ref();
        let shown = stated
            .and_then(|stated| stated.stream_display_id)
            .and_then(|id| self.monitors.iter().find(|monitor| monitor.id == id))
            .or_else(|| self.monitors.iter().find(|monitor| monitor.is_primary))
            .or_else(|| self.monitors.first())?;
        stated
            .and_then(|stated| stated.refresh_of(shown.id))
            .or_else(|| {
                Some(shown.refresh_hz.min(MAX_DECK_DISPLAY_REFRESH_HZ)).filter(|hz| *hz > 0)
            })
    }

    /// The refresh of the Deck display that shows `monitor` of this
    /// response's multi-monitor request: what the Deck stated for it
    /// ([`Self::display_refresh_v1`]), else the refresh of the mode it asked
    /// for. `None` when neither is known.
    #[must_use]
    pub fn monitor_display_refresh_hz(
        &self,
        monitor: &crate::multi_monitor::RequestedMonitorDescriptorMsg,
    ) -> Option<u32> {
        self.display_refresh_v1
            .as_ref()
            .and_then(|stated| stated.refresh_of(monitor.client_monitor_id))
            .or_else(|| {
                Some(monitor.refresh_hz.min(MAX_DECK_DISPLAY_REFRESH_HZ)).filter(|hz| *hz > 0)
            })
    }

    /// [`Self::monitor_display_refresh_hz`] of every monitor of this
    /// response's multi-monitor request that has one, by client display id,
    /// the primary first. Empty without a multi-monitor request.
    #[must_use]
    pub fn monitor_display_refreshes(&self) -> Vec<(String, u32)> {
        let Some(request) = self.multi_monitor_v1.as_ref() else {
            return Vec::new();
        };
        let topology = request.requested_topology();
        std::iter::once(topology.primary())
            .chain(
                topology
                    .monitors()
                    .iter()
                    .filter(|monitor| !monitor.is_primary),
            )
            .filter_map(|monitor| {
                self.monitor_display_refresh_hz(monitor)
                    .map(|refresh| (monitor.client_display_id.as_str().to_owned(), refresh))
            })
            .collect()
    }

    /// [`Self::monitor_display_refresh_hz`] for the requested monitor
    /// `client_display_id`; `None` without a multi-monitor request naming it.
    #[must_use]
    pub fn display_refresh_hz_for(&self, client_display_id: &str) -> Option<u32> {
        self.multi_monitor_v1
            .as_ref()?
            .requested_topology()
            .monitors()
            .iter()
            .find(|monitor| monitor.client_display_id.as_str() == client_display_id)
            .and_then(|monitor| self.monitor_display_refresh_hz(monitor))
    }

    /// Attach the enumerated client display layout. Sets `screen_width/height`
    /// from the primary monitor (falling back to the first monitor) so the host
    /// sizes the session's X server to the client's real primary resolution.
    pub fn with_displays(
        mut self,
        monitors: Vec<ClientMonitor>,
        displays_mode: impl Into<String>,
    ) -> Self {
        if let Some(primary) = monitors
            .iter()
            .find(|m| m.is_primary)
            .or_else(|| monitors.first())
        {
            self.screen_width = primary.width_px;
            self.screen_height = primary.height_px;
        }
        self.displays_mode = displays_mode.into();
        self.monitors = monitors;
        self
    }

    /// Attaches an additive multi-monitor-v1 request that was admitted against
    /// a validated pre-auth host offer, using the client's ordered
    /// carrier-support list to prove a pre-`ServerHello` intersection, and
    /// updates the legacy primary-compatible monitor roster and display mode.
    pub fn with_multi_monitor_v1(
        mut self,
        offer: AdvertisedMultiMonitorOffer<'_>,
        requested_topology: RequestedMonitorTopologyMsg,
        carriers: Vec<MultiMonitorCarrierMsg>,
    ) -> Result<Self, MultiMonitorValidationError> {
        crate::multi_monitor::attach_auth_response_multi_monitor_v1(
            &mut self,
            offer,
            requested_topology,
            carriers,
        )?;
        Ok(self)
    }

    /// Attaches the client IANA time-zone identifier.
    #[must_use]
    pub fn with_timezone(mut self, timezone: impl Into<String>) -> Self {
        self.timezone = Some(timezone.into());
        self
    }

    /// Attaches an optional client IANA time-zone identifier.
    #[must_use]
    pub fn with_optional_timezone(mut self, timezone: Option<String>) -> Self {
        self.timezone = timezone;
        self
    }

    /// Requests resume capability during initial authentication.
    #[must_use]
    pub fn with_resume_requested(mut self, holder_nonce: impl Into<String>) -> Self {
        self.resume_requested = true;
        self.resume_holder_nonce = Some(holder_nonce.into());
        self
    }

    /// Attaches the requested cursor authority.
    #[must_use]
    pub const fn with_cursor_preference(mut self, preference: CursorMode) -> Self {
        self.cursor_preference = preference;
        self
    }

    /// Declares that this client draws host cursor images.
    #[must_use]
    pub const fn with_cursor_image_v1(mut self, supported: bool) -> Self {
        self.cursor_image_v1 = supported;
        self
    }

    /// Declares that this client draws its cursor at host-reported pointer
    /// positions.
    #[must_use]
    pub const fn with_cursor_position_v1(mut self, supported: bool) -> Self {
        self.cursor_position_v1 = supported;
        self
    }

    /// Asks for the automatic cursor ([`Self::cursor_automatic_v1`]).
    #[must_use]
    pub const fn with_cursor_automatic_v1(mut self, automatic: bool) -> Self {
        self.cursor_automatic_v1 = automatic;
        self
    }

    /// States the Deck displays' own refresh rates
    /// ([`Self::display_refresh_v1`]); `None` sends nothing.
    #[must_use]
    pub fn with_display_refresh(mut self, refresh: Option<DeckDisplayRefreshMsg>) -> Self {
        self.display_refresh_v1 = refresh;
        self
    }

    /// Declares that this Deck can confirm a change of account
    /// ([`Self::account_switch_v1`]).
    #[must_use]
    pub const fn with_account_switch_v1(mut self, supported: bool) -> Self {
        self.account_switch_v1 = supported;
        self
    }

    /// Makes this sign-in a pairing-only one ([`Self::purpose`]).
    #[must_use]
    pub const fn pairing_only(mut self) -> Self {
        self.purpose = crate::paired_status::SignInPurpose::Pair;
        self.status_token_requested = true;
        self
    }

    /// Asks for a status token on a successful sign-in
    /// ([`Self::status_token_requested`]).
    #[must_use]
    pub const fn with_status_token_requested(mut self, requested: bool) -> Self {
        self.status_token_requested = requested;
        self
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthResult {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub success: bool,
    #[serde(default)]
    pub message: String,
    /// Newly issued opaque direct-transport resume grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_grant: Option<String>,
    /// Host-selected resume window in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_window_secs: Option<u32>,
    /// Whether this authentication attached to an existing session.
    #[serde(default, skip_serializing_if = "is_false")]
    pub resumed: bool,
    /// Stable machine-readable resume failure code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ResumeErrorCode>,
    /// The credentials were accepted, but the host could not start the
    /// session (display, encoder or session agent). A failure without it is
    /// an authentication refusal.
    #[serde(default, skip_serializing_if = "is_false")]
    pub session_setup_failed: bool,
    /// The status token the peer asked for
    /// ([`AuthResponse::status_token_requested`]), on a successful sign-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_token: Option<crate::paired_status::IssuedStatusToken>,
}

impl AuthResult {
    /// The answer of a host that accepted the credentials and then could not
    /// start the session: unsuccessful, with `session_setup_failed`, so the
    /// Deck reports a host problem rather than a wrong password.
    #[must_use]
    pub fn session_setup_refused(message: impl Into<String>) -> Self {
        Self {
            msg_type: AUTH_RESULT.to_owned(),
            success: false,
            message: message.into(),
            resume_grant: None,
            resume_window_secs: None,
            resumed: false,
            error_code: None,
            session_setup_failed: true,
            status_token: None,
        }
    }
}

impl std::fmt::Debug for AuthResult {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuthResult")
            .field("msg_type", &self.msg_type)
            .field("success", &self.success)
            .field("message", &self.message)
            .field(
                "resume_grant",
                &self.resume_grant.as_ref().map(|_| "<redacted>"),
            )
            .field("resume_window_secs", &self.resume_window_secs)
            .field("resumed", &self.resumed)
            .field("error_code", &self.error_code)
            .field("session_setup_failed", &self.session_setup_failed)
            .field("status_token", &self.status_token)
            .finish()
    }
}

/// Stable direct-resume failure codes carried by protocol v3.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ResumeErrorCode {
    /// Host does not support direct resume.
    Unsupported,
    /// Presented resume authority expired.
    Expired,
    /// Presented grant generation/nonce was already consumed.
    Replayed,
    /// Native OS principal or native session changed.
    NativeIdentityChanged,
    /// Host identity or direct topology changed.
    TopologyChanged,
    /// Bound active session no longer exists.
    SessionGone,
    /// Host failed without exposing internal details.
    InternalFailure,
}

const fn is_false(value: &bool) -> bool {
    !*value
}

/// Pointer coordinate transport used by an input message.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PointerMotionMode {
    #[default]
    Absolute,
    Relative,
}

/// Requested or active cursor rendering authority.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CursorMode {
    #[default]
    Local,
    Host,
}

/// Requested or active tablet mode.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TabletModeMsg {
    /// AppKit/local-termination typed pen path over input-v3.
    #[default]
    LocalTermination,
    /// Native tablet: the client's physical pen tablet, of any make, is
    /// bridged over USB so the host's own driver stack owns it.
    ///
    /// The wire token is `wacom_usb_bridge` for compatibility with 0.15
    /// peers. It is a legacy name: the mode is vendor-neutral. The neutral
    /// spelling `usb_tablet_bridge` is accepted on input but never emitted,
    /// so an older peer always reads what a newer one writes.
    #[serde(rename = "wacom_usb_bridge", alias = "usb_tablet_bridge")]
    UsbTabletBridge,
    /// Disable tablet redirection and keep mouse compatibility behavior.
    DisabledMouseCompat,
}

const fn is_absolute_motion_mode(mode: &PointerMotionMode) -> bool {
    matches!(mode, PointerMotionMode::Absolute)
}

const fn is_local_cursor_mode(mode: &CursorMode) -> bool {
    matches!(mode, CursorMode::Local)
}

/// Proven availability of one input capability.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InputCapabilityAvailability {
    Available,
    Unavailable,
    #[default]
    Unknown,
}

impl InputCapabilityAvailability {
    /// Whether nothing is known (a peer that predates the field).
    #[must_use]
    pub const fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }
}

/// Typed input capability truth carried in client and server hellos.
///
/// The `pen*` fields were added in input v3 and mirror
/// `arcen_input::InputCapabilities`'s pen truth exactly. `#[serde(default)]`
/// means every field is `Unknown` on a peer that predates it, and `Unknown`
/// never authorizes typed pen — both peers must prove `Available` (and input
/// v3) before either sends or expects `PenEventMsg`/`PEN_EVENT`. Input v4 adds
/// the independent `region_input` proof required by every Region* command.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct InputCapabilitiesMsg {
    #[serde(default)]
    pub absolute_pointer: InputCapabilityAvailability,
    #[serde(default)]
    pub relative_pointer: InputCapabilityAvailability,
    #[serde(default)]
    pub host_cursor: InputCapabilityAvailability,
    /// Region-scoped pointer and pen DTOs (`region_pointer_*`,
    /// `region_pen_event`). Legal only with input protocol v4+.
    #[serde(default)]
    pub region_input: InputCapabilityAvailability,
    /// Gesture DTO support (`gesture_magnify`, `gesture_rotate`,
    /// `gesture_smart_zoom`, `gesture_swipe`), not proof of native injection.
    /// Legal only with input protocol v4+ and explicit host availability;
    /// inspect `gesture_routes` for the actual result of each gesture.
    #[serde(default)]
    pub gestures: InputCapabilityAvailability,
    /// What each gesture actually does on the host. A keyboard/wheel shortcut
    /// is `Emulated`, never `Native`; `Unknown` makes no promise.
    #[serde(default)]
    pub gesture_routes: GestureRoutesMsg,
    /// What a `pixel` scroll does on the Pier. `Native` injects logical
    /// content pixels, `Emulated` injects wheel travel under OS wheel policy;
    /// `Refused`/`Unknown` cannot authorize a Pixel sample. This is separate
    /// from `precise_scroll_v1` (whether continuous scroll DTOs are accepted).
    #[serde(default, skip_serializing_if = "GestureRouteMsg::is_unknown")]
    pub pixel_scroll: GestureRouteMsg,
    /// Which of the five mouse buttons reach this endpoint's desktop.
    #[serde(default)]
    pub mouse_buttons: MouseButtonsMsg,
    /// Pen digitizer availability.
    #[serde(default)]
    pub pen: InputCapabilityAvailability,
    /// Pen pressure availability.
    #[serde(default)]
    pub pen_pressure: InputCapabilityAvailability,
    /// Pen X/Y tilt availability.
    #[serde(default)]
    pub pen_tilt: InputCapabilityAvailability,
    /// Pen barrel rotation availability.
    #[serde(default)]
    pub pen_rotation: InputCapabilityAvailability,
    /// Pen eraser-end availability.
    #[serde(default)]
    pub pen_eraser: InputCapabilityAvailability,
    /// Pen proximity/hover availability.
    #[serde(default)]
    pub pen_proximity: InputCapabilityAvailability,
    /// Whether the pen's barrel buttons reach the desktop. A host whose pen
    /// device carries no buttons (an emulated stylus without a button
    /// interface) says so here; a host that predates this field leaves it
    /// `Unknown`.
    #[serde(default)]
    pub pen_barrel_buttons: InputCapabilityAvailability,
    /// From a host: it gives [`PenEventMsg::buttons`] bit 0 the desktop's
    /// right click and bit 1 its middle click, whatever its pen device calls
    /// them (see [`PenEventMsg::buttons`]). `Unknown` is a host that predates
    /// the field: a Linux one of those clicks the middle button for bit 0 and
    /// the right button for bit 1, so a client swaps the two bits for it.
    /// Clients leave it `Unknown`.
    #[serde(default)]
    pub pen_button_actions: InputCapabilityAvailability,
    /// Committed text (`text_commit`). From a client: it sends committed text
    /// and understands [`TextCommitResultMsg`] and [`HostKeymapMsg`]. From a
    /// host: it types committed text into the desktop and reports what it
    /// could not type. `Unknown` (a peer that predates the field) never
    /// authorizes sending `text_commit`.
    #[serde(default)]
    pub text_commit: InputCapabilityAvailability,
    /// Whether the host can type characters its session's keyboard layout
    /// lacks (emoji, another script). Meaningful only with `text_commit`.
    #[serde(default)]
    pub text_commit_unicode: InputCapabilityAvailability,
    /// The extended key identifiers [`crate::keys::KEY_ALTGR`] and
    /// [`crate::keys::KEY_INTL_BACKSLASH`]. From a host: it injects them as
    /// its own `AltGr` and ISO keys. From a client: it may send them. A
    /// client sends them only to a host that says `Available`; `Unknown` (a
    /// host that predates the field) gets the keys as before (right Option
    /// as Alt, the ISO key as the client always mapped it).
    #[serde(default)]
    pub extended_keys: InputCapabilityAvailability,
    /// From a host: a Meta (Windows) key released after pointer input with no
    /// other key since its press does not trigger the OS's lone-Meta action
    /// (Start): the host masks it itself, without a visible key. A client then
    /// sends no mask of its own; with `Unknown` (a host that predates the
    /// field) it taps Control before such a release. Clients leave it
    /// `Unknown`.
    #[serde(default)]
    pub meta_pointer_mask: InputCapabilityAvailability,
    /// From a host: which PC keys outside the main block and F1–F12 it
    /// injects (Insert, Print Screen, Scroll Lock, Pause, Menu, F13–F24), so
    /// a client can grey out what the host would drop. Absent from a host
    /// that predates it and from clients, which leave it unknown.
    #[serde(default, skip_serializing_if = "PcKeysMsg::is_unknown")]
    pub pc_keys: PcKeysMsg,
    /// From a host: it sets its Caps, Num and Scroll Lock to the states a
    /// `key_event` gives ([`KeyEventMsg::caps_lock_on`] …) before it types
    /// the key, from the locks its desktop really has, and never sets a lock
    /// before that lock's own key. A client states its locks only to a host
    /// that says `Available`: a host that predates the field (`Unknown`, not
    /// serialized) may toggle a lock key's own lock twice. Clients leave it
    /// `Unknown`.
    #[serde(
        default,
        skip_serializing_if = "InputCapabilityAvailability::is_unknown"
    )]
    pub lock_states: InputCapabilityAvailability,
}

/// One negotiated gesture's result on the Pier.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GestureRouteMsg {
    Native,
    Emulated,
    Refused,
    #[default]
    Unknown,
}

/// Independent gesture routes; unknown does not authorize an assumption
/// about native gesture support.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GestureRoutesMsg {
    #[serde(default)]
    pub magnify: GestureRouteMsg,
    #[serde(default)]
    pub rotate: GestureRouteMsg,
    #[serde(default)]
    pub smart_zoom: GestureRouteMsg,
    #[serde(default)]
    pub swipe: GestureRouteMsg,
}

impl GestureRouteMsg {
    #[must_use]
    pub const fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }

    /// Only native or explicitly emulated gestures should be offered.
    #[must_use]
    pub const fn accepted(self) -> bool {
        matches!(self, Self::Native | Self::Emulated)
    }
}

impl GestureRoutesMsg {
    /// Hosts that turn a pinch into Control+wheel and decline every other
    /// gesture. This does not claim native magnification.
    #[must_use]
    pub const fn shortcut_pinch_only() -> Self {
        Self {
            magnify: GestureRouteMsg::Emulated,
            rotate: GestureRouteMsg::Refused,
            smart_zoom: GestureRouteMsg::Refused,
            swipe: GestureRouteMsg::Refused,
        }
    }
}

/// Button identities 1 left, 2 middle, 3 right, 4 back, 5 forward.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MouseButtonsMsg {
    #[serde(default)]
    pub left: InputCapabilityAvailability,
    #[serde(default)]
    pub middle: InputCapabilityAvailability,
    #[serde(default)]
    pub right: InputCapabilityAvailability,
    #[serde(default)]
    pub back: InputCapabilityAvailability,
    #[serde(default)]
    pub forward: InputCapabilityAvailability,
}

impl MouseButtonsMsg {
    /// Explicit proof that the endpoint accepts a button.
    #[must_use]
    pub const fn accepts(self, button: u8) -> bool {
        matches!(
            match button {
                1 => self.left,
                2 => self.middle,
                3 => self.right,
                4 => self.back,
                5 => self.forward,
                _ => InputCapabilityAvailability::Unavailable,
            },
            InputCapabilityAvailability::Available
        )
    }
}

/// The PC keys a host injects beyond the main block and F1–F12
/// ([`InputCapabilitiesMsg::pc_keys`]). Every field is `Unknown` (and
/// `last_function_key` 0) on a host that predates it; such a host injects
/// what its platform always did, which
/// `arcen_input::keyboard::host_keys::host_accepts` knows.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PcKeysMsg {
    /// Insert.
    #[serde(default)]
    pub insert: InputCapabilityAvailability,
    /// Print Screen (with Alt: `SysRq`, which a host never passes to its
    /// kernel).
    #[serde(default)]
    pub print_screen: InputCapabilityAvailability,
    /// Scroll Lock.
    #[serde(default)]
    pub scroll_lock: InputCapabilityAvailability,
    /// Pause (with Control: Break).
    #[serde(default)]
    pub pause: InputCapabilityAvailability,
    /// The Menu (application, context menu) key.
    #[serde(default)]
    pub menu: InputCapabilityAvailability,
    /// The highest function key the host injects: 24 for F1–F24, 12 when
    /// it injects none above F12. 0: the host does not say.
    #[serde(default)]
    pub last_function_key: u8,
}

impl PcKeysMsg {
    /// Nothing is known: a host that predates the field, or a client.
    #[must_use]
    pub fn is_unknown(&self) -> bool {
        *self == Self::default()
    }
}

/// Whether a host masks a pointer-only Meta release itself.
#[must_use]
pub const fn supports_meta_pointer_mask_v1(capabilities: InputCapabilitiesMsg) -> bool {
    matches!(
        capabilities.meta_pointer_mask,
        InputCapabilityAvailability::Available
    )
}

/// Whether a host's capabilities accept the extended key identifiers.
#[must_use]
pub const fn supports_extended_keys_v1(capabilities: InputCapabilitiesMsg) -> bool {
    matches!(
        capabilities.extended_keys,
        InputCapabilityAvailability::Available
    )
}

/// Whether a host reconciles the lock states a client gives with its key
/// events ([`InputCapabilitiesMsg::lock_states`]).
#[must_use]
pub const fn supports_lock_states_v1(capabilities: InputCapabilitiesMsg) -> bool {
    matches!(
        capabilities.lock_states,
        InputCapabilityAvailability::Available
    )
}

/// Whether a peer's capabilities authorize committed text (`text_commit`).
#[must_use]
pub const fn supports_text_commit_v1(capabilities: InputCapabilitiesMsg) -> bool {
    matches!(
        capabilities.text_commit,
        InputCapabilityAvailability::Available
    )
}

/// Whether one peer has explicitly advertised region-input-v1 support.
#[must_use]
pub const fn supports_region_input_v1(
    input_protocol_version: u32,
    capabilities: InputCapabilitiesMsg,
) -> bool {
    input_protocol_version >= REGION_INPUT_PROTOCOL_VERSION
        && matches!(
            capabilities.region_input,
            InputCapabilityAvailability::Available
        )
}

/// Whether one peer has explicitly advertised gesture-v1 support.
#[must_use]
pub const fn supports_gestures_v1(
    input_protocol_version: u32,
    capabilities: InputCapabilitiesMsg,
) -> bool {
    input_protocol_version >= GESTURE_INPUT_PROTOCOL_VERSION
        && matches!(
            capabilities.gestures,
            InputCapabilityAvailability::Available
        )
}

/// Host/client truth for tablet-mode availability.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct TabletModeCapabilitiesMsg {
    #[serde(default)]
    pub local_termination: InputCapabilityAvailability,
    /// Native tablet (USB bridged) availability. Serialized under the legacy
    /// key `wacom_usb_bridge`; the neutral key `usb_tablet_bridge` is
    /// accepted on input. A peer must send only one of the two.
    #[serde(default, rename = "wacom_usb_bridge", alias = "usb_tablet_bridge")]
    pub usb_tablet_bridge: InputCapabilityAvailability,
    #[serde(default)]
    pub disabled_mouse_compat: InputCapabilityAvailability,
}

impl Default for TabletModeCapabilitiesMsg {
    fn default() -> Self {
        Self {
            local_termination: InputCapabilityAvailability::Unknown,
            usb_tablet_bridge: InputCapabilityAvailability::Unknown,
            disabled_mouse_compat: InputCapabilityAvailability::Available,
        }
    }
}

fn is_default_tablet_mode(mode: &TabletModeMsg) -> bool {
    matches!(mode, TabletModeMsg::LocalTermination)
}

fn is_default_tablet_mode_capabilities(capabilities: &TabletModeCapabilitiesMsg) -> bool {
    *capabilities == TabletModeCapabilitiesMsg::default()
}

/// Clipboard v1 payload kind.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardContentKind {
    TextUtf8,
    ImagePng,
}

/// Host-authoritative clipboard direction advertised during setup.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardDirectionMsg {
    Both,
    ClientToHost,
    HostToClient,
    Disabled,
}

/// Host-authoritative clipboard content policy advertised during setup.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardContentMsg {
    All,
    Text,
    Image,
}

/// Exact clipboard subprotocol and host policy.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClipboardPolicyMsg {
    pub protocol_version: u16,
    pub direction: ClipboardDirectionMsg,
    pub content: ClipboardContentMsg,
    pub max_bytes: u32,
}

impl ClipboardPolicyMsg {
    /// Returns true only for the one supported clipboard subprotocol version.
    #[must_use]
    pub const fn is_v1(self) -> bool {
        self.protocol_version == CLIPBOARD_PROTOCOL_VERSION
    }
}

/// Clipboard offer metadata. Payload bytes follow in binary clipboard chunks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClipboardDataMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub sequence: u64,
    pub kind: ClipboardContentKind,
    pub size_bytes: u32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

impl ClipboardDataMsg {
    #[must_use]
    pub fn new(
        sequence: u64,
        kind: ClipboardContentKind,
        size_bytes: u32,
        truncated: bool,
    ) -> Self {
        Self {
            msg_type: CLIPBOARD_DATA.to_owned(),
            sequence,
            kind,
            size_bytes,
            truncated,
        }
    }
}

/// Why a host abandoned a host-to-client clipboard transfer.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardTransferFailure {
    /// The bulk lane had no room; the transfer was dropped rather than
    /// holding audio, input or control behind it (ADR 0014).
    BulkLaneFull,
    /// The bulk lane was unavailable (failed, disabled or not opened).
    BulkLaneUnavailable,
}

/// Sent on the control lane when a host-to-client clipboard transfer was
/// abandoned part way. The client discards any partial transfer with this
/// sequence and may tell the user; no further chunk of it follows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClipboardTransferFailedMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub sequence: u64,
    pub reason: ClipboardTransferFailure,
}

impl ClipboardTransferFailedMsg {
    #[must_use]
    pub fn new(sequence: u64, reason: ClipboardTransferFailure) -> Self {
        Self {
            msg_type: CLIPBOARD_TRANSFER_FAILED.to_owned(),
            sequence,
            reason,
        }
    }
}

/// Physical or explicitly synthetic USB device bound to one Hard USB
/// attachment. The host uses these facts only as policy input; they never
/// authorize a device on their own.
///
/// Vendor and product ids are informational. A host decides whether the
/// device is a pen tablet from `device_class` and `hid_report_descriptors`
/// (`arcen_usb_bridge::authorize_hard_usb_tablet`), and then checks the
/// descriptors the device actually returns against these
/// (`arcen_usb_bridge::BridgedDeviceGuard`, which also validates the device and
/// configuration descriptors it serves).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsbHardDeviceMsg {
    pub vendor_id: u16,
    pub product_id: u16,
    pub bcd_device: u16,
    pub device_class: u8,
    pub speed: UsbSpeed,
    /// Report descriptor of every HID interface, as read by the client's
    /// privileged capture helper. Absent on 0.15 clients; a host refuses Hard
    /// USB without it rather than guessing from vendor ids.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hid_report_descriptors: Vec<UsbHidReportDescriptorMsg>,
    /// The device's serial number string, when it has one: with the ids it
    /// tells two identical devices apart. Informational, like the ids; at
    /// most [`MAX_USB_SERIAL_CHARS`] printable characters
    /// ([`UsbHardDeviceMsg::serial`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial_number: Option<String>,
}

/// One HID interface's report descriptor, lowercase hex on the wire.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsbHidReportDescriptorMsg {
    pub interface: u8,
    /// Lowercase hexadecimal descriptor bytes, at most
    /// `2 * MAX_HID_REPORT_DESCRIPTOR_BYTES` characters.
    pub descriptor: String,
}

/// Malformed Hard USB report-descriptor claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbHidReportDescriptorError {
    /// More descriptors than a bridged device may have interfaces.
    TooMany,
    /// A descriptor exceeds `MAX_HID_REPORT_DESCRIPTOR_BYTES`.
    TooLarge(u8),
    /// A descriptor is not even-length hexadecimal.
    NotHex(u8),
}

impl fmt::Display for UsbHidReportDescriptorError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooMany => formatter.write_str("too many HID report descriptors"),
            Self::TooLarge(interface) => {
                write!(
                    formatter,
                    "interface {interface} report descriptor is too large"
                )
            }
            Self::NotHex(interface) => {
                write!(
                    formatter,
                    "interface {interface} report descriptor is not hex"
                )
            }
        }
    }
}

impl std::error::Error for UsbHidReportDescriptorError {}

impl UsbHidReportDescriptorMsg {
    /// Encodes one interface's descriptor for the wire.
    #[must_use]
    pub fn new(interface: u8, descriptor: &[u8]) -> Self {
        use fmt::Write as _;
        let mut hex = String::with_capacity(descriptor.len() * 2);
        for byte in descriptor {
            let _ = write!(hex, "{byte:02x}");
        }
        Self {
            interface,
            descriptor: hex,
        }
    }

    /// Decodes and bounds-checks the descriptor bytes.
    ///
    /// # Errors
    ///
    /// Returns [`UsbHidReportDescriptorError`] for oversized or non-hex data.
    pub fn decode(
        &self,
    ) -> Result<arcen_usb_bridge::InterfaceReportDescriptor, UsbHidReportDescriptorError> {
        let text = self.descriptor.as_bytes();
        if text.len() > 2 * arcen_usb_bridge::MAX_HID_REPORT_DESCRIPTOR_BYTES {
            return Err(UsbHidReportDescriptorError::TooLarge(self.interface));
        }
        if text.len() % 2 != 0 {
            return Err(UsbHidReportDescriptorError::NotHex(self.interface));
        }
        let nibble = |digit: u8| match digit {
            b'0'..=b'9' => Some(digit - b'0'),
            b'a'..=b'f' => Some(digit - b'a' + 10),
            b'A'..=b'F' => Some(digit - b'A' + 10),
            _ => None,
        };
        let descriptor = text
            .chunks_exact(2)
            .map(|pair| Some(nibble(pair[0])? << 4 | nibble(pair[1])?))
            .collect::<Option<Vec<u8>>>()
            .ok_or(UsbHidReportDescriptorError::NotHex(self.interface))?;
        Ok(arcen_usb_bridge::InterfaceReportDescriptor {
            interface: self.interface,
            descriptor,
        })
    }
}

impl UsbHardDeviceMsg {
    /// The serial number, when it is one a device can have: 1 to
    /// [`MAX_USB_SERIAL_CHARS`] characters, none of them a control
    /// character. Anything else counts as none.
    #[must_use]
    pub fn serial(&self) -> Option<&str> {
        self.serial_number.as_deref().filter(|serial| {
            let count = serial.chars().count();
            (1..=MAX_USB_SERIAL_CHARS).contains(&count) && !serial.chars().any(char::is_control)
        })
    }

    /// Decodes every claimed report descriptor, refusing the whole set when
    /// any one is malformed.
    ///
    /// # Errors
    ///
    /// Returns [`UsbHidReportDescriptorError`] for too many, oversized or
    /// non-hex descriptors.
    pub fn report_descriptors(
        &self,
    ) -> Result<Vec<arcen_usb_bridge::InterfaceReportDescriptor>, UsbHidReportDescriptorError> {
        if self.hid_report_descriptors.len() > arcen_usb_bridge::MAX_INTERFACES {
            return Err(UsbHidReportDescriptorError::TooMany);
        }
        self.hid_report_descriptors
            .iter()
            .map(UsbHidReportDescriptorMsg::decode)
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ClientHelloMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub client_name: String,
    pub version: String,
    pub screen_width: u32,
    pub screen_height: u32,
    pub supports_h264: bool,
    pub supports_h265: bool,
    pub supports_av1: bool,
    pub supports_yuv444: bool,
    /// Client can decode ten-bit. Probed at runtime, not assumed: on macOS
    /// there is no API that answers this per profile, so the only truth is a
    /// real decode session.
    #[serde(default)]
    pub supports_main10: bool,
    /// Client can decode twelve-bit.
    #[serde(default)]
    pub supports_main12: bool,
    /// Client can consume full-range coded samples.
    #[serde(default)]
    pub supports_full_range: bool,
    /// Client can consume an identity (GBR) matrix stream.
    #[serde(default)]
    pub supports_identity_matrix: bool,
    /// Client can consume a BT.601 matrix stream.
    #[serde(default)]
    pub supports_bt601_matrix: bool,
    /// Client can consume a BT.2020 non-constant-luminance matrix stream.
    #[serde(default)]
    pub supports_bt2020_ncl_matrix: bool,
    /// Client presents an sRGB-coded SDR stream (`srgb`, H.273 transfer 13)
    /// as sRGB; see [`ClientVideoCapabilitiesMsg::srgb_transfer`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub supports_srgb_transfer: bool,
    pub supports_audio: bool,
    /// Exact audio-output support. Absent means legacy PCM behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_output: Option<AudioOutputCapabilitiesMsg>,
    /// Client microphone producer support. Absent means no upstream audio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microphone_output: Option<MicrophoneCapabilitiesMsg>,
    /// Historical broad hint, not proof of typed pen or individual axes.
    /// Input-v5 decisions use `input_capabilities.pen` and its axis fields.
    pub supports_pen: bool,
    /// Explicit, negotiated opt-in to the quarantined experimental-raw-hid
    /// pen-tablet passthrough (devices whose HID report descriptor classifies
    /// as a pen tablet; see `arcen_usb_bridge::classify_pen_tablet`). `true` only
    /// when the client was built with the `experimental-raw-hid` Cargo
    /// feature AND an operator explicitly enabled it at runtime. Absent/false
    /// on every old peer and on all default production builds — this is not
    /// USB bridging and must never imply it. The host must still apply its
    /// own independent runtime opt-in and bounds before admitting anything.
    #[serde(default)]
    pub experimental_raw_hid: bool,
    /// Explicit client support for Hard USB bridge v1. Host policy remains
    /// authoritative and old/default clients send false.
    #[serde(default)]
    pub usb_hard_v1: bool,
    /// The client accepts audio frames on a separate, higher-priority QUIC
    /// stream ([`crate::AUDIO_PRIORITY_STREAM_V1`]). Audio on the one session
    /// stream waits behind every video byte the transport has already
    /// accepted; on its own stream it does not. Absent/false on old clients,
    /// which keep receiving audio on the session stream.
    #[serde(default)]
    pub audio_priority_stream_v1: bool,
    /// Exact device facts for the captured Hard USB attachment. Absent on old
    /// clients and whenever capture was not completed before `client_hello`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb_hard_device: Option<UsbHardDeviceMsg>,
    pub decoder_backend: String,
    pub capture_mode: String,
    pub picked_monitor_id: i32,
    pub picked_monitor_name: String,
    /// Exact clipboard subprotocol version. Zero means disabled.
    #[serde(default, skip_serializing_if = "is_zero_u16")]
    pub clipboard_protocol_version: u16,
    #[serde(default)]
    pub clipboard_text_c2s: bool,
    #[serde(default)]
    pub clipboard_text_s2c: bool,
    #[serde(default)]
    pub clipboard_image_c2s: bool,
    #[serde(default)]
    pub clipboard_image_s2c: bool,
    #[serde(default)]
    pub input_protocol_version: u32,
    #[serde(default, skip_serializing_if = "is_default_input_capabilities")]
    pub input_capabilities: InputCapabilitiesMsg,
    #[serde(default, skip_serializing_if = "is_local_cursor_mode")]
    pub cursor_preference: CursorMode,
    /// Echo of [`AuthResponse::cursor_image_v1`]; the authenticated value
    /// wins when they differ.
    #[serde(default, skip_serializing_if = "is_false")]
    pub cursor_image_v1: bool,
    /// Echo of [`AuthResponse::cursor_position_v1`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub cursor_position_v1: bool,
    /// Echo of [`AuthResponse::cursor_automatic_v1`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub cursor_automatic_v1: bool,
    /// Tablet mode requested by the client for this connection.
    #[serde(default, skip_serializing_if = "is_default_tablet_mode")]
    pub tablet_mode_requested: TabletModeMsg,
    /// Client-side mode capability truth (local monitor/backend/runtime).
    #[serde(default, skip_serializing_if = "is_default_tablet_mode_capabilities")]
    pub tablet_mode_capabilities: TabletModeCapabilitiesMsg,
    pub device_capabilities: BTreeMap<String, Value>,
    /// Attempt-scoped diagnostic correlation UUID. Hosts that already consumed
    /// it from `AuthResponse` use this only as a consistency echo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_log_id: Option<String>,
    /// Client IANA time-zone identifier captured for this connection attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// Initial client network-path snapshot. Absent means unavailable/legacy;
    /// subsequent snapshots ride `HealthPingMsg.client_telemetry.network`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_snapshot: Option<ClientNetworkSnapshotMsg>,
    /// Transport identifier for the socket carrying this handshake.
    ///
    /// The current direct client sends exactly one `CAPABILITY_TRANSPORT_*`
    /// value from `arcen-transport` (`"transport:quic-v1"` in product builds).
    /// The host verifies that it matches the already accepted socket. Dormant
    /// compatibility builds may additionally accept their feature-gated value.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transport_capabilities: Vec<String>,
}

impl Default for ClientHelloMsg {
    fn default() -> Self {
        Self {
            msg_type: CLIENT_HELLO.to_string(),
            client_name: "Arcen Deck".to_string(),
            version: "3.0.0".to_string(),
            screen_width: 1920,
            screen_height: 1080,
            supports_h264: true,
            supports_h265: true,
            supports_av1: true,
            supports_yuv444: true,
            supports_main10: false,
            supports_main12: false,
            supports_full_range: false,
            supports_identity_matrix: false,
            supports_bt601_matrix: false,
            supports_bt2020_ncl_matrix: false,
            supports_srgb_transfer: false,
            supports_audio: true,
            audio_output: None,
            microphone_output: None,
            supports_pen: true,
            experimental_raw_hid: false,
            usb_hard_v1: false,
            audio_priority_stream_v1: false,
            usb_hard_device: None,
            decoder_backend: String::new(),
            capture_mode: "mirror_all".to_string(),
            picked_monitor_id: -1,
            picked_monitor_name: String::new(),
            clipboard_protocol_version: 0,
            clipboard_text_c2s: false,
            clipboard_text_s2c: false,
            clipboard_image_c2s: false,
            clipboard_image_s2c: false,
            input_protocol_version: INPUT_PROTOCOL_VERSION,
            input_capabilities: InputCapabilitiesMsg::default(),
            cursor_preference: CursorMode::Local,
            cursor_image_v1: false,
            cursor_position_v1: false,
            cursor_automatic_v1: false,
            tablet_mode_requested: TabletModeMsg::LocalTermination,
            tablet_mode_capabilities: TabletModeCapabilitiesMsg::default(),
            device_capabilities: BTreeMap::new(),
            session_log_id: None,
            timezone: None,
            network_snapshot: None,
            transport_capabilities: Vec::new(),
        }
    }
}

impl ClientHelloMsg {
    /// Whether a session text message is a `client_hello` that accepts audio
    /// on the priority stream. A relay reads the Deck's messages as text and
    /// asks this before moving audio off the session stream.
    #[must_use]
    pub fn text_accepts_audio_priority_stream(text: &str) -> bool {
        text.contains(CLIENT_HELLO)
            && serde_json::from_str::<Self>(text).is_ok_and(|hello| hello.audio_priority_stream_v1)
    }

    #[must_use]
    pub fn with_build_identity(mut self, identity: BuildIdentityMsg) -> Self {
        attach_build_identity(&mut self.device_capabilities, identity);
        self
    }

    pub fn build_identity(&self) -> Result<Option<BuildIdentityMsg>, serde_json::Error> {
        decode_build_identity(&self.device_capabilities)
    }

    /// Offers [`USB_HID_FORWARD_CAPABILITY`]: this Deck may forward an
    /// admitted HID device to a Pier that forwards them.
    #[must_use]
    pub fn with_usb_hid_forward_v1(mut self) -> Self {
        self.device_capabilities
            .insert(USB_HID_FORWARD_CAPABILITY.to_owned(), Value::Bool(true));
        self
    }

    /// Whether this Deck offered HID device forwarding. Only `true` counts.
    #[must_use]
    pub fn usb_hid_forward_v1(&self) -> bool {
        capability_flag(&self.device_capabilities, USB_HID_FORWARD_CAPABILITY) == Some(true)
    }

    /// Offers [`USB_HARD_DEVICES_CAPABILITY`]: this Deck speaks the
    /// per-device records.
    #[must_use]
    pub fn with_usb_hard_devices_v1(mut self) -> Self {
        self.device_capabilities
            .insert(USB_HARD_DEVICES_CAPABILITY.to_owned(), Value::Bool(true));
        self
    }

    /// Whether this Deck speaks the per-device records. Only `true` counts.
    #[must_use]
    pub fn usb_hard_devices_v1(&self) -> bool {
        capability_flag(&self.device_capabilities, USB_HARD_DEVICES_CAPABILITY) == Some(true)
    }

    /// Returns the client's effective tablet-mode capability truth.
    ///
    /// Older clients predate the explicit mode fields but already advertise
    /// input-v3 pen support. Preserve that local-termination compatibility only
    /// when the new field is absent (`Unknown`); an explicit `Unavailable`
    /// remains authoritative.
    #[must_use]
    pub fn effective_tablet_mode_capabilities(&self) -> TabletModeCapabilitiesMsg {
        let mut capabilities = self.tablet_mode_capabilities;
        if capabilities.local_termination == InputCapabilityAvailability::Unknown
            && self.input_protocol_version >= PEN_INPUT_PROTOCOL_VERSION
            && self.input_capabilities.pen == InputCapabilityAvailability::Available
        {
            capabilities.local_termination = InputCapabilityAvailability::Available;
        }
        capabilities
    }

    /// Overwrite the placeholder `screen_width/height` with the client's real
    /// primary display size. The host also re-reads screen size from this
    /// message (after the auth response), so a stale 1920x1080 here would
    /// clobber the honest value ingested at auth time. Keep both in agreement.
    pub fn with_display_size(mut self, monitors: &[ClientMonitor]) -> Self {
        if let Some(primary) = monitors
            .iter()
            .find(|m| m.is_primary)
            .or_else(|| monitors.first())
        {
            self.screen_width = primary.width_px;
            self.screen_height = primary.height_px;
        }
        self
    }

    /// Attaches the client IANA time-zone identifier.
    #[must_use]
    pub fn with_timezone(mut self, timezone: impl Into<String>) -> Self {
        self.timezone = Some(timezone.into());
        self
    }

    /// Attaches an optional client IANA time-zone identifier.
    #[must_use]
    pub fn with_optional_timezone(mut self, timezone: Option<String>) -> Self {
        self.timezone = timezone;
        self
    }

    /// Attaches the same cursor preference sent during authentication.
    #[must_use]
    pub const fn with_cursor_preference(mut self, preference: CursorMode) -> Self {
        self.cursor_preference = preference;
        self
    }

    /// Attaches the same cursor-image capability sent during authentication.
    #[must_use]
    pub const fn with_cursor_image_v1(mut self, supported: bool) -> Self {
        self.cursor_image_v1 = supported;
        self
    }

    /// Declares that this client draws its cursor at host-reported pointer
    /// positions.
    #[must_use]
    pub const fn with_cursor_position_v1(mut self, supported: bool) -> Self {
        self.cursor_position_v1 = supported;
        self
    }

    /// Asks for the automatic cursor ([`Self::cursor_automatic_v1`]).
    #[must_use]
    pub const fn with_cursor_automatic_v1(mut self, automatic: bool) -> Self {
        self.cursor_automatic_v1 = automatic;
        self
    }

    /// Attaches an optional initial client network-path snapshot.
    #[must_use]
    pub fn with_network_snapshot(mut self, snapshot: Option<ClientNetworkSnapshotMsg>) -> Self {
        self.network_snapshot = snapshot;
        self
    }

    /// Attaches additive multi-monitor-v1 capabilities and requested-roster
    /// echo inside `device_capabilities`, and keeps the legacy primary screen
    /// size coherent when a requested topology is present.
    ///
    /// # Errors
    ///
    /// Returns an error when the capability object is invalid or cannot be
    /// serialized.
    pub fn with_multi_monitor_v1(
        mut self,
        capability: &ClientMultiMonitorMsg,
    ) -> Result<Self, MultiMonitorCapabilityError> {
        crate::multi_monitor::attach_client_hello_multi_monitor_v1(&mut self, capability)?;
        Ok(self)
    }

    /// Reads additive multi-monitor-v1 capability metadata from
    /// `device_capabilities`.
    ///
    /// # Errors
    ///
    /// Returns an error when the stored capability object cannot be parsed.
    pub fn multi_monitor_v1(&self) -> Result<Option<ClientMultiMonitorMsg>, serde_json::Error> {
        crate::multi_monitor::decode_client_hello_multi_monitor_v1(self)
    }
}

fn is_default_input_capabilities(capabilities: &InputCapabilitiesMsg) -> bool {
    *capabilities == InputCapabilitiesMsg::default()
}

/// Host colour capability advertised in `server_hello`.
///
/// This previously existed but was hardcoded to `main10: false` by every host,
/// which made it a decorative field. It now carries the resolved backend's real
/// capability so a client can tell what the host could serve, separately from
/// what it *is* serving.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServerColorCaps {
    /// Host can encode ten-bit.
    #[serde(default)]
    pub main10: bool,
    /// Host can encode twelve-bit. Software backends only.
    #[serde(default)]
    pub main12: bool,
    #[serde(default)]
    pub chroma_422: bool,
    #[serde(default)]
    pub chroma_444: bool,
    /// Host can emit full-range coded samples.
    #[serde(default)]
    pub full_range: bool,
    /// Host can encode with an identity (GBR) matrix.
    #[serde(default)]
    pub identity_matrix: bool,
    /// Resolved bit depth actually in use, as a `BitDepth` token.
    #[serde(default = "default_bit_depth")]
    pub active_bit_depth: String,
    /// Resolved colour range actually in use.
    #[serde(default = "default_color_range")]
    pub active_range: String,
    /// Resolved matrix coefficients actually in use.
    #[serde(default = "default_color_matrix")]
    pub active_matrix: String,
    /// Resolved colour primaries actually in use.
    #[serde(default = "default_color_primaries")]
    pub active_primaries: String,
    /// Resolved transfer characteristics actually in use.
    #[serde(default = "default_transfer")]
    pub active_transfer: String,
    #[serde(default = "default_pix_fmt")]
    pub advertised_pix_fmt: String,
    #[serde(default = "default_negotiated_state")]
    pub negotiated_state: String,
}

fn default_bit_depth() -> String {
    "8".to_string()
}

fn default_color_range() -> String {
    "limited".to_string()
}

fn default_color_matrix() -> String {
    "bt709".to_string()
}

/// Latency-first, matching what Arcen has always encoded.
fn default_encode_intent() -> String {
    "interactive".to_string()
}

/// Detail-first, matching what Arcen has always done when bandwidth is tight.
fn default_motion_priority() -> String {
    "detail".to_string()
}

fn default_color_primaries() -> String {
    "bt709".to_string()
}

fn default_transfer() -> String {
    "bt709".to_string()
}

fn default_pix_fmt() -> String {
    "p010le".to_string()
}

fn default_negotiated_state() -> String {
    "not_supported".to_string()
}

impl Default for ServerColorCaps {
    fn default() -> Self {
        Self {
            main10: false,
            main12: false,
            chroma_422: false,
            chroma_444: false,
            full_range: false,
            identity_matrix: false,
            active_bit_depth: default_bit_depth(),
            active_range: default_color_range(),
            active_matrix: default_color_matrix(),
            active_primaries: default_color_primaries(),
            active_transfer: default_transfer(),
            advertised_pix_fmt: default_pix_fmt(),
            negotiated_state: default_negotiated_state(),
        }
    }
}

/// The frame rate a host serves a session at (`ServerHelloMsg::stream_rate`).
///
/// Auto and Speed follow the Deck display's refresh; `basis` names what
/// decided the rate (an `arcen_media::video::FrameRateBasis` token:
/// `display`, `administrator`, `encoder`, `capture_source`, …), so a Deck can
/// say why a session runs below its display. The rate may later fall at run
/// time (the link, the host keeping up); `health_pong`'s `fps_target`
/// carries that.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamRateMsg {
    /// Frames per second the session starts at.
    pub fps: u32,
    /// The Deck display refresh the rate followed, when the Deck named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_refresh_hz: Option<u32>,
    /// What decided `fps`.
    #[serde(default)]
    pub basis: String,
    /// The host follows [`DisplayRefreshUpdateMsg`]: a single-stream
    /// session's rate follows its window to another Deck display. Absent
    /// (false) on hosts that do not; a Deck must not send the message then.
    #[serde(default, skip_serializing_if = "is_false")]
    pub follows_display_moves: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServerHelloMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    #[serde(default = "default_server_name")]
    pub server_name: String,
    #[serde(default = "default_version")]
    pub version: String,
    /// Canonical authenticated OS username. Empty when no OS session exists.
    #[serde(default)]
    pub os_user: String,
    /// logind/session-manager identifier. Empty when unavailable.
    #[serde(default)]
    pub session_id: String,
    /// Session transport type such as `x11`. Empty when unavailable.
    #[serde(default)]
    pub session_type: String,
    /// The host's operating system: `windows`, `linux` or `macos` (see
    /// [`HostPlatform`]). Absent from hosts that predate it; read it through
    /// [`ServerHelloMsg::host_platform`], which falls back to
    /// `session_type` and the build identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    /// Authenticated graphical desktop such as `gnome-classic`. Empty when unavailable.
    #[serde(default)]
    pub desktop: String,
    #[serde(default = "default_width")]
    pub screen_width: u32,
    #[serde(default = "default_height")]
    pub screen_height: u32,
    /// Legacy host-defined monitor roster preserved byte-for-byte in its
    /// existing schema. Rich applied multi-monitor-v1 rosters stay inside the
    /// additive `multi_monitor_v1` capability instead of redefining this
    /// field.
    #[serde(default)]
    pub monitors: Vec<Value>,
    #[serde(default = "default_true")]
    pub supports_h264: bool,
    #[serde(default)]
    pub supports_h265: bool,
    #[serde(default)]
    pub supports_av1: bool,
    #[serde(default = "default_true")]
    pub supports_yuv444: bool,
    #[serde(default = "default_true")]
    pub supports_audio: bool,
    /// Exact host audio-output support. Absent means legacy PCM behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_output: Option<AudioOutputCapabilitiesMsg>,
    /// Host microphone-consumer support. Absent means upstream audio is forbidden.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microphone_input: Option<MicrophoneCapabilitiesMsg>,
    #[serde(default = "default_true")]
    /// Historical broad hint, not proof of typed pen or individual axes.
    /// Input-v5 decisions use `input_capabilities.pen` and its axis fields.
    pub supports_pen: bool,
    /// Explicit, negotiated host support for the quarantined
    /// experimental-raw-hid pen-tablet passthrough. `true` only when the host was
    /// built with the `experimental-raw-hid` Cargo feature AND an operator
    /// explicitly enabled it at runtime. Absent/false on every old host and
    /// on all default production builds. A client must still see this AND
    /// its own local opt-in before ever starting raw HID capture, and a host
    /// must still see the client's own `experimental_raw_hid` opt-in before
    /// admitting any descriptor or report. Not USB bridging.
    #[serde(default)]
    pub experimental_raw_hid: bool,
    /// Additive Hard USB bridge v1 capability. This means only that the host
    /// has a policy/backend eligible for negotiation; it never authorizes a
    /// device by itself.
    #[serde(default)]
    pub usb_hard_v1: bool,
    /// Host accepts mid-session `display_update` stream-resize requests.
    /// Absent (false) on hosts that predate the message or sessions without
    /// display control — clients must never send `display_update` unless this
    /// is true.
    #[serde(default)]
    pub supports_display_update: bool,
    /// Host accepts continuous high-resolution wheel travel and phased scroll
    /// DTOs. `input_capabilities.pixel_scroll` separately states whether Pixel
    /// is natively injected, wheel-emulated, or refused; this boolean alone
    /// never authorizes or describes a Pixel route. Absent/false means the
    /// client gathers wheel travel into whole notches. Applies to both
    /// legacy `mouse_scroll` and input-v4 `region_pointer_scroll`.
    #[serde(default)]
    pub precise_scroll_v1: bool,
    /// This session shows the operating system's sign-in screen rather than a
    /// signed-in desktop.
    ///
    /// Signing in there ends it: the sign-in screen belongs to no user and
    /// goes away when someone logs in, and that user's desktop is a different
    /// session. So a client that sees this session close has not lost its
    /// connection; it should hold the last frame and connect again to the
    /// desktop that replaces it. Absent/false for a signed-in desktop and on
    /// hosts that do not report it.
    #[serde(default)]
    pub login_window: bool,
    #[serde(default)]
    pub requires_auth: bool,
    #[serde(default)]
    pub encoder_backend: String,
    /// Whether `encoder_backend` runs on dedicated silicon or the CPU.
    ///
    /// `"hardware"` or `"software"`. Empty from hosts that predate this field,
    /// in which case a client may fall back to guessing from
    /// `encoder_backend`'s name. New backends must set it: a name-based guess
    /// cannot classify a vendor it has never heard of.
    #[serde(default)]
    pub encoder_class: String,
    #[serde(default)]
    pub available_encoders: BTreeMap<String, Value>,
    #[serde(default = "default_codec")]
    pub codec: String,
    /// Pipeline the host actually served. Omitted by legacy hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_pipeline: Option<ServedStreamPipeline>,
    /// The frame rate the host serves the session at, and why. Omitted by
    /// hosts that predate it (they serve the requested `max_fps`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_rate: Option<StreamRateMsg>,
    #[serde(default)]
    pub color_caps: ServerColorCaps,
    #[serde(default)]
    pub input_protocol_version: u32,
    #[serde(default)]
    pub input_capabilities: InputCapabilitiesMsg,
    /// Host-side mode capability truth (per-session/runtime-real).
    #[serde(default, skip_serializing_if = "is_default_tablet_mode_capabilities")]
    pub tablet_mode_capabilities: TabletModeCapabilitiesMsg,
    /// Host policy is absent for disabled, ineligible, and legacy sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard: Option<ClipboardPolicyMsg>,
    #[serde(default)]
    pub device_capabilities: BTreeMap<String, Value>,
    /// Transport capability of the socket carrying this handshake.
    ///
    /// Protocol ordering requires the host to send `ServerHello` before it
    /// receives `ClientHello`, so this reports the already accepted QUIC socket
    /// rather than an in-band upgrade decision. The client must reject a value
    /// that differs from its selected socket. Absence is invalid in product
    /// builds. The value is a `CAPABILITY_TRANSPORT_*` identifier from
    /// `arcen-transport` (`"transport:quic-v1"` in product builds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub negotiated_transport: Option<String>,
    /// Whether this session refines still pictures to exact source pixels
    /// (lossless refinement, ADR 0016), and why not when it does not.
    /// Present only when the client asked for it; absent from older hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lossless_refine: Option<crate::refine::LosslessRefineStatusMsg>,
    /// Whether this session streams through the canvas (ADR 0028), for
    /// which monitors, and why not when it does not. Present only when the
    /// client sent `canvas_v1`; absent from older hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas: Option<crate::canvas::CanvasStatusMsg>,
    /// What the desk at the host shows while this Deck is attached:
    /// `blanked` (its monitors are blank and its input blocked), `required`
    /// (blanked because the administrator requires it), `off` (the
    /// administrator turned desk privacy off), `visible` (the Deck's user
    /// turned it off), `not_shown` (no monitor at the desk shows this
    /// desktop), or what of a private desk could not be made private:
    /// `screens_visible`, `input_live`, `not_private`. A change during the
    /// session arrives as [`DeskPrivacyUpdateMsg`]. A free-form token so a
    /// newer host's state never fails an older Deck's hello; absent from
    /// hosts that predate it. `arcen_session::console_session::
    /// desk_privacy::DeskPrivacyStatus` reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desk_privacy: Option<String>,
    /// Whether this Pier's clock agrees with the NTP server its operator
    /// named, and by how much (ADR 0035). Absent when the Pier names none,
    /// and from older Piers: "clock: none". Its frames' wire-clock stamps
    /// are comparable with a Deck's own clock only when both claim `synced`
    /// against the same server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock: Option<crate::clock::ClockClaimMsg>,
}

/// A host's operating system, as its hello tells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostPlatform {
    /// A macOS desktop (an Aqua session).
    MacOs,
    /// A Windows desktop.
    Windows,
    /// A Linux desktop (X11 or Wayland).
    Linux,
    /// A host that does not say, or names something this build does not
    /// know.
    Unknown,
}

impl HostPlatform {
    /// The `server_hello.platform` token; `None` for [`Self::Unknown`].
    #[must_use]
    pub const fn token(self) -> Option<&'static str> {
        match self {
            Self::MacOs => Some("macos"),
            Self::Windows => Some("windows"),
            Self::Linux => Some("linux"),
            Self::Unknown => None,
        }
    }

    /// The platform a `server_hello.platform` token names.
    #[must_use]
    pub fn from_token(token: &str) -> Self {
        match token.to_ascii_lowercase().as_str() {
            "macos" => Self::MacOs,
            "windows" => Self::Windows,
            "linux" => Self::Linux,
            _ => Self::Unknown,
        }
    }

    /// The platform a Pier's build-identity `product` names.
    #[must_use]
    pub fn from_product(product: &str) -> Self {
        match product {
            "arcen-pier-macos" => Self::MacOs,
            "arcen-pier-windows" => Self::Windows,
            "arcen-pier-linux" => Self::Linux,
            _ => Self::Unknown,
        }
    }
}

impl ServerHelloMsg {
    /// The host's operating system.
    ///
    /// From the explicit `platform` field when a host sends one; otherwise
    /// from `session_type` (`aqua` is macOS; `x11` and `wayland` are Linux);
    /// otherwise from the build identity's `product`, which a Pier sends even
    /// where its `session_type` is empty (Windows).
    #[must_use]
    pub fn host_platform(&self) -> HostPlatform {
        if let Some(platform) = self.platform.as_deref().map(HostPlatform::from_token) {
            if platform != HostPlatform::Unknown {
                return platform;
            }
        }
        let session_type = self.session_type.to_ascii_lowercase();
        match session_type.as_str() {
            "aqua" => return HostPlatform::MacOs,
            "x11" | "wayland" => return HostPlatform::Linux,
            _ => {}
        }
        self.build_identity()
            .ok()
            .flatten()
            .map_or(HostPlatform::Unknown, |identity| {
                HostPlatform::from_product(&identity.product)
            })
    }

    /// Whether this host is a macOS desktop.
    ///
    /// A macOS host has a Command key of its own, so a client must send its
    /// Command key as Command rather than swapping it for Control as it does
    /// for Linux and Windows hosts, where Control is the shortcut key.
    #[must_use]
    pub fn host_is_macos(&self) -> bool {
        self.host_platform() == HostPlatform::MacOs
    }

    /// Attaches additive multi-monitor-v1 capability metadata while preserving
    /// the existing top-level `server_hello.monitors` schema unchanged.
    ///
    /// # Errors
    ///
    /// Returns an error when the capability object is invalid or cannot be
    /// serialized.
    pub fn with_multi_monitor_v1(
        mut self,
        capability: &ServerMultiMonitorMsg,
    ) -> Result<Self, MultiMonitorCapabilityError> {
        crate::multi_monitor::attach_server_hello_multi_monitor_v1(&mut self, capability)?;
        Ok(self)
    }

    /// Reads additive multi-monitor-v1 capability metadata from
    /// `device_capabilities`.
    ///
    /// # Errors
    ///
    /// Returns an error when the stored capability object cannot be parsed.
    pub fn multi_monitor_v1(&self) -> Result<Option<ServerMultiMonitorMsg>, serde_json::Error> {
        crate::multi_monitor::decode_server_hello_multi_monitor_v1(self)
    }
}

const fn is_zero_u16(value: &u16) -> bool {
    *value == 0
}

/// Bounded host explanation for a cursor negotiation result.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "String", into = "String")]
pub struct CursorModeReason(String);

impl CursorModeReason {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CursorModeReason {
    type Error = CursorModeReasonError;

    fn try_from(reason: String) -> Result<Self, Self::Error> {
        if reason.len() > MAX_CURSOR_MODE_REASON_BYTES {
            return Err(CursorModeReasonError::TooLong);
        }
        if reason.chars().any(char::is_control) {
            return Err(CursorModeReasonError::ControlCharacter);
        }
        Ok(Self(reason))
    }
}

impl From<CursorModeReason> for String {
    fn from(reason: CursorModeReason) -> Self {
        reason.0
    }
}

/// Invalid cursor result reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorModeReasonError {
    TooLong,
    ControlCharacter,
}

impl std::fmt::Display for CursorModeReasonError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLong => formatter.write_str("cursor mode reason is too long"),
            Self::ControlCharacter => {
                formatter.write_str("cursor mode reason contains a control character")
            }
        }
    }
}

impl std::error::Error for CursorModeReasonError {}

/// Bounded host explanation for a tablet-mode negotiation result.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "String", into = "String")]
pub struct TabletModeReason(String);

impl TabletModeReason {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for TabletModeReason {
    type Error = TabletModeReasonError;

    fn try_from(reason: String) -> Result<Self, Self::Error> {
        if reason.len() > MAX_TABLET_MODE_REASON_BYTES {
            return Err(TabletModeReasonError::TooLong);
        }
        if reason.chars().any(char::is_control) {
            return Err(TabletModeReasonError::ControlCharacter);
        }
        Ok(Self(reason))
    }
}

impl From<TabletModeReason> for String {
    fn from(reason: TabletModeReason) -> Self {
        reason.0
    }
}

/// Invalid tablet mode result reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabletModeReasonError {
    TooLong,
    ControlCharacter,
}

impl std::fmt::Display for TabletModeReasonError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLong => formatter.write_str("tablet mode reason is too long"),
            Self::ControlCharacter => {
                formatter.write_str("tablet mode reason contains a control character")
            }
        }
    }
}

impl std::error::Error for TabletModeReasonError {}

/// Host confirmation of the one tablet mode active for this connection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TabletModeResultMsg {
    #[serde(rename = "type", default = "default_tablet_mode_result_type")]
    pub msg_type: String,
    #[serde(default)]
    pub requested: TabletModeMsg,
    #[serde(default)]
    pub active: TabletModeMsg,
    #[serde(default)]
    pub accepted: bool,
    #[serde(default)]
    pub reason: TabletModeReason,
    /// Policy reminder surfaced by hosts when changing mode requires reconnect.
    #[serde(default)]
    pub reconnect_required: bool,
}

fn default_tablet_mode_result_type() -> String {
    TABLET_MODE_RESULT.to_owned()
}

/// Deck record, on the bulk lane: attach `usb_device` as device `device`
/// ([`USB_HARD_DEVICES_CAPABILITY`]), at any time after the hello. The Pier
/// classifies and admits it as it would the hello's device and answers with
/// a [`UsbDeviceResultMsg`]; a pen tablet is refused here (it takes the
/// hello's tablet mode).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsbDeviceAttachMsg {
    #[serde(rename = "type", default = "default_usb_device_attach_type")]
    pub msg_type: String,
    /// The handle the Deck chose (from 1; never reused in one connection).
    pub device: u16,
    /// The device's facts, as in a client hello.
    pub usb_device: UsbHardDeviceMsg,
    /// Why now (ticked for this host at connect, plugged in, chosen during
    /// the session), for the Pier's log (bounded as a tablet-mode reason).
    #[serde(default)]
    pub reason: TabletModeReason,
}

fn default_usb_device_attach_type() -> String {
    USB_DEVICE_ATTACH.to_owned()
}

impl UsbDeviceAttachMsg {
    /// Attach `usb_device` as `device` because of `reason`.
    #[must_use]
    pub fn new(device: u16, usb_device: UsbHardDeviceMsg, reason: &str) -> Self {
        Self {
            msg_type: default_usb_device_attach_type(),
            device,
            usb_device,
            reason: bounded_reason(reason),
        }
    }
}

/// Deck record, on the bulk lane: give device `device` back to the Deck.
/// The Pier detaches it at once (its outstanding URBs end) and answers with
/// a [`UsbDeviceResultMsg`] that is not `accepted`; every other device and
/// the session go on.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsbDeviceDetachMsg {
    #[serde(rename = "type", default = "default_usb_device_detach_type")]
    pub msg_type: String,
    /// The handle the device was attached with.
    pub device: u16,
    /// Why, for the Pier's log (bounded as a tablet-mode reason).
    #[serde(default)]
    pub reason: TabletModeReason,
}

/// A Deck's per-device record ([`UsbDeviceAttachMsg`] or
/// [`UsbDeviceDetachMsg`]), as a Pier reads it from a bulk-lane message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeckUsbDeviceRecord {
    Attach(UsbDeviceAttachMsg),
    Detach(UsbDeviceDetachMsg),
    /// A record of either type that does not parse.
    Malformed,
}

impl DeckUsbDeviceRecord {
    /// The record in `text`; `None` when it is another message.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text).ok()?;
        let parsed = match value.get("type").and_then(Value::as_str)? {
            USB_DEVICE_ATTACH => serde_json::from_value(value).map(Self::Attach),
            USB_DEVICE_DETACH => serde_json::from_value(value).map(Self::Detach),
            _ => return None,
        };
        Some(parsed.unwrap_or(Self::Malformed))
    }
}

fn default_usb_device_detach_type() -> String {
    USB_DEVICE_DETACH.to_owned()
}

impl UsbDeviceDetachMsg {
    /// Give `device` back because of `reason`.
    #[must_use]
    pub fn new(device: u16, reason: &str) -> Self {
        Self {
            msg_type: default_usb_device_detach_type(),
            device,
            reason: bounded_reason(reason),
        }
    }
}

/// `reason` without control characters, cut at a character boundary to
/// [`MAX_TABLET_MODE_REASON_BYTES`].
fn bounded_reason(reason: &str) -> TabletModeReason {
    let mut text: String = reason.chars().filter(|c| !c.is_control()).collect();
    while text.len() > MAX_TABLET_MODE_REASON_BYTES {
        text.pop();
    }
    TabletModeReason::try_from(text).unwrap_or_default()
}

/// A Pier's record for one device ([`USB_HARD_DEVICES_CAPABILITY`]), on the
/// bulk lane: it is attached (`accepted`, with the `generation` every URB
/// frame of it carries, sent ahead of its first URB), it was refused, or it
/// stopped (given back, refused after it attached, or ended by the host).
/// Every other device and the session go on. The hello's tablet is also
/// answered by the `tablet_mode_result` it always was.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsbDeviceResultMsg {
    #[serde(rename = "type", default = "default_usb_device_result_type")]
    pub msg_type: String,
    /// The device's handle ([`HELLO_USB_DEVICE`] for the hello's device).
    pub device: u16,
    pub vendor_id: u16,
    pub product_id: u16,
    /// Whether the device is attached on the host now.
    pub accepted: bool,
    /// The attachment generation every URB of this device carries; present
    /// only while it is attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<NonZeroU64>,
    /// Why it was refused or stopped, in the user's words (bounded as a
    /// tablet-mode reason).
    #[serde(default)]
    pub reason: TabletModeReason,
}

fn default_usb_device_result_type() -> String {
    USB_DEVICE_RESULT.to_owned()
}

impl UsbDeviceResultMsg {
    /// Device `index` is attached and its URBs carry `generation`.
    #[must_use]
    pub fn attached(index: u16, device: &UsbHardDeviceMsg, generation: NonZeroU64) -> Self {
        Self {
            msg_type: default_usb_device_result_type(),
            device: index,
            vendor_id: device.vendor_id,
            product_id: device.product_id,
            accepted: true,
            generation: Some(generation),
            reason: TabletModeReason::default(),
        }
    }

    /// Device `index` was refused, or stopped, because of `reason` (cut to
    /// the reason bound at a character boundary).
    #[must_use]
    pub fn refused(index: u16, device: &UsbHardDeviceMsg, reason: &str) -> Self {
        Self {
            msg_type: default_usb_device_result_type(),
            device: index,
            vendor_id: device.vendor_id,
            product_id: device.product_id,
            accepted: false,
            generation: None,
            reason: bounded_reason(reason),
        }
    }
}

impl Default for TabletModeResultMsg {
    fn default() -> Self {
        Self {
            msg_type: default_tablet_mode_result_type(),
            requested: TabletModeMsg::LocalTermination,
            active: TabletModeMsg::LocalTermination,
            accepted: false,
            reason: TabletModeReason::default(),
            reconnect_required: false,
        }
    }
}

/// Host confirmation of the one cursor authority active for this connection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CursorModeResultMsg {
    #[serde(rename = "type", default = "default_cursor_mode_result_type")]
    pub msg_type: String,
    #[serde(default)]
    pub requested: CursorMode,
    #[serde(default)]
    pub active: CursorMode,
    #[serde(default)]
    pub accepted: bool,
    #[serde(default)]
    pub reason: CursorModeReason,
    /// The host sends `FrameType::CursorUpdate` cursor images on this
    /// attachment. Absent and `false` from older hosts and whenever the
    /// host reports cursor shapes by name only.
    #[serde(default, skip_serializing_if = "is_false")]
    pub cursor_images: bool,
    /// The host reports its pointer position (`FrameType::CursorPosition`)
    /// whenever it moves for a reason this client did not cause. Absent and
    /// `false` from older hosts and whenever the host cannot read its
    /// pointer for this attachment.
    #[serde(default, skip_serializing_if = "is_false")]
    pub cursor_positions: bool,
    /// The host settled this authority by the automatic-cursor rule the
    /// client asked for ([`AuthResponse::cursor_automatic_v1`]) rather than
    /// by `requested`. Absent and `false` from older hosts and for every
    /// client that did not ask. Informational: [`Self::host_draws_pointer`]
    /// reads `active` alone.
    #[serde(default, skip_serializing_if = "is_false")]
    pub automatic: bool,
}

impl CursorModeResultMsg {
    /// Whether the host draws the pointer into the video, so the client
    /// shows no pointer of its own: whenever `active` is
    /// [`CursorMode::Host`], whatever was requested or accepted. Every Pier
    /// reports Host only when its capture composites the pointer (a Wayland
    /// desktop embedded in Host mode answers a Local request with Host), so
    /// a client pointer as well would be a second one.
    #[must_use]
    pub const fn host_draws_pointer(&self) -> bool {
        matches!(self.active, CursorMode::Host)
    }
}

fn default_cursor_mode_result_type() -> String {
    CURSOR_MODE_RESULT.to_owned()
}

impl Default for CursorModeResultMsg {
    fn default() -> Self {
        Self {
            msg_type: default_cursor_mode_result_type(),
            requested: CursorMode::Local,
            active: CursorMode::Local,
            accepted: false,
            reason: CursorModeReason::default(),
            cursor_images: false,
            cursor_positions: false,
            automatic: false,
        }
    }
}

/// Host→client: the host cursor shape changed. Sent by the host whenever the
/// OS cursor shape changes while `cursor=local` authority is active, so the
/// client can mirror the correct cursor (e.g. resize arrows at window edges)
/// without waiting for the next video frame. Ignored by clients that do not
/// support cursor shape streaming; the client always falls back to its
/// default cursor shape (`CursorShapeKind::Default`) when this message has
/// not yet been received or when it has not been received for this connection.
///
/// Only legal while `CursorMode::Local` is active. When host cursor mode is
/// active the cursor is already embedded in the video stream; the host must
/// not send this message in that case.
pub const CURSOR_SHAPE: &str = "cursor_shape";

/// Named host OS cursor shapes. Covers the resize-edge, text, hand, and
/// common wait/progress shapes that matter most for remote desktop use.
/// Exact pixel images travel separately as `FrameType::CursorUpdate`
/// ([`crate::cursor`]) to clients that declared `cursor_image_v1`; this
/// name remains their fallback and the only shape older clients see.
///
/// Unknown variants received from a newer host are deserialised as
/// `CursorShapeKind::Default` via the custom `Deserialize` impl, so an
/// older client never fails to parse a `cursor_shape` message that carries
/// a shape it does not know about.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorShapeKind {
    /// The host OS default arrow cursor.
    #[default]
    Default,
    /// Text insertion (I-beam).
    Text,
    /// Resize cursor — vertical (north/south).
    ResizeNs,
    /// Resize cursor — horizontal (east/west).
    ResizeEw,
    /// Resize cursor — diagonal (north-west/south-east).
    ResizeNwse,
    /// Resize cursor — diagonal (north-east/south-west).
    ResizeNesw,
    /// All-direction move cursor.
    ResizeAll,
    /// Pointing hand / hyperlink.
    Pointer,
    /// Precision crosshair (e.g. graphics application).
    Crosshair,
    /// Grab/open hand.
    Grab,
    /// Grabbing/closed hand.
    Grabbing,
    /// Zoom in.
    ZoomIn,
    /// Zoom out.
    ZoomOut,
    /// Spinner / hour glass — blocked operation.
    Wait,
    /// Progress (busy, but UI still interactive).
    Progress,
    /// Help (question mark arrow).
    Help,
    /// Not allowed / no-entry.
    NotAllowed,
    /// The host cursor is hidden (full-screen application, game, etc.).
    /// The client should hide its local cursor too while this is active.
    Hidden,
}

impl<'de> serde::Deserialize<'de> for CursorShapeKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(match s.as_str() {
            "default" => Self::Default,
            "text" => Self::Text,
            "resize_ns" => Self::ResizeNs,
            "resize_ew" => Self::ResizeEw,
            "resize_nwse" => Self::ResizeNwse,
            "resize_nesw" => Self::ResizeNesw,
            "resize_all" => Self::ResizeAll,
            "pointer" => Self::Pointer,
            "crosshair" => Self::Crosshair,
            "grab" => Self::Grab,
            "grabbing" => Self::Grabbing,
            "zoom_in" => Self::ZoomIn,
            "zoom_out" => Self::ZoomOut,
            "wait" => Self::Wait,
            "progress" => Self::Progress,
            "help" => Self::Help,
            "not_allowed" => Self::NotAllowed,
            "hidden" => Self::Hidden,
            // Any variant from a newer host that this build does not know
            // about falls back to Default rather than failing to parse the
            // whole message.
            _ => Self::Default,
        })
    }
}

/// Host→client cursor shape notification.
///
/// The host sends this whenever the cursor shape changes while
/// `cursor=local` authority is active. The client updates its displayed
/// cursor to match. Old clients that do not recognise this message type
/// ignore it silently (unknown messages are already discarded).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CursorShapeMsg {
    #[serde(rename = "type", default = "default_cursor_shape_type")]
    pub msg_type: String,
    /// Current cursor shape.
    #[serde(default)]
    pub shape: CursorShapeKind,
    /// Host-monotonic sequence, starting at 1. The client ignores any
    /// message whose sequence is not greater than the last one applied,
    /// so a reordered or late-arriving message cannot regress the shape.
    #[serde(default)]
    pub sequence: u64,
}

fn default_cursor_shape_type() -> String {
    CURSOR_SHAPE.to_owned()
}

impl Default for CursorShapeMsg {
    fn default() -> Self {
        Self {
            msg_type: default_cursor_shape_type(),
            shape: CursorShapeKind::Default,
            sequence: 0,
        }
    }
}

/// Client→host: the Deck display that shows a single-stream session changed
/// (its window moved to another display) or that display's refresh did.
///
/// Sent only to a host whose `server_hello.stream_rate` states
/// [`StreamRateMsg::follows_display_moves`], never in a multi-monitor
/// session (each monitor already follows its own display). The host serves
/// the session at the new display's refresh within the same limits it
/// applied at connect (administrator, encoder, capture source), and reports
/// the rate through `health_pong`'s `fps_target`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DisplayRefreshUpdateMsg {
    #[serde(rename = "type", default = "default_display_refresh_update_type")]
    pub msg_type: String,
    /// Client-monotonic, starting at 1 on each attachment (a resume starts
    /// again); a host ignores a sequence that is not greater than the last
    /// one it applied on that attachment.
    #[serde(default)]
    pub sequence: u64,
    /// The displays' refresh and the one that now shows the session.
    #[serde(default)]
    pub refresh: DeckDisplayRefreshMsg,
}

fn default_display_refresh_update_type() -> String {
    DISPLAY_REFRESH_UPDATE.to_owned()
}

impl DisplayRefreshUpdateMsg {
    /// The update numbered `sequence`.
    #[must_use]
    pub fn new(sequence: u64, refresh: DeckDisplayRefreshMsg) -> Self {
        Self {
            msg_type: default_display_refresh_update_type(),
            sequence,
            refresh,
        }
    }
}

pub const MIN_STREAM_WIDTH: u32 = 320;
pub const MIN_STREAM_HEIGHT: u32 = 240;
pub const MAX_STREAM_WIDTH: u32 = 16384;
pub const MAX_STREAM_HEIGHT: u32 = 8640;

/// Client→host: retarget the single active stream surface mid-session.
///
/// Legal only after `client_hello`, and only when the host advertised
/// `supports_display_update` in `server_hello`. The host answers every
/// request with a [`DisplayUpdateResultMsg`] carrying the same `sequence`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DisplayUpdateMsg {
    #[serde(rename = "type", default = "default_display_update_type")]
    pub msg_type: String,
    /// Client-monotonic, starting at 1. The host ignores any request whose
    /// sequence is not greater than the last one it applied, so a stale
    /// in-flight resize can never override a newer one.
    #[serde(default)]
    pub sequence: u64,
    /// Requested stream size in pixels. Must be even and within the
    /// `MIN_STREAM_*`/`MAX_STREAM_*` bounds; the client pre-clamps.
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    /// Backing scale the client applied (1.0 logical, 2.0 HiDPI). Diagnostic
    /// only — the host acts solely on `width`/`height`.
    #[serde(default)]
    pub scale: f32,
    /// Why the client asked: "connect_fit", "fullscreen", "resize",
    /// "retina_toggle". Logging only; free-form.
    #[serde(default)]
    pub reason: String,
}

fn default_display_update_type() -> String {
    DISPLAY_UPDATE.to_owned()
}

impl Default for DisplayUpdateMsg {
    fn default() -> Self {
        Self {
            msg_type: default_display_update_type(),
            sequence: 0,
            width: 0,
            height: 0,
            scale: 0.0,
            reason: String::new(),
        }
    }
}

/// Host→client answer to a [`DisplayUpdateMsg`]. `width`/`height` always
/// report the size actually streaming after the request was processed — the
/// new size when accepted, the unchanged current size when rejected.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DisplayUpdateResultMsg {
    #[serde(rename = "type", default = "default_display_update_result_type")]
    pub msg_type: String,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub accepted: bool,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    /// Bounded human-readable reason on rejection; empty when accepted.
    #[serde(default)]
    pub message: String,
}

fn default_display_update_result_type() -> String {
    DISPLAY_UPDATE_RESULT.to_owned()
}

impl Default for DisplayUpdateResultMsg {
    fn default() -> Self {
        Self {
            msg_type: default_display_update_result_type(),
            sequence: 0,
            accepted: false,
            width: 0,
            height: 0,
            message: String::new(),
        }
    }
}

/// Bounded, control-character-free, non-empty client Wi-Fi identity (SSID)
/// safe to carry into host logs. Mirrors `arcen-telemetry`'s
/// `MAX_NETWORK_IDENTITY_BYTES` bound.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "String", into = "String")]
pub struct NetworkIdentityMsg(String);

impl NetworkIdentityMsg {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for NetworkIdentityMsg {
    type Error = NetworkIdentityError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty() {
            return Err(NetworkIdentityError::Empty);
        }
        if value.len() > MAX_NETWORK_IDENTITY_BYTES {
            return Err(NetworkIdentityError::TooLong);
        }
        if value.chars().any(char::is_control) {
            return Err(NetworkIdentityError::ControlCharacter);
        }
        Ok(Self(value))
    }
}

impl From<NetworkIdentityMsg> for String {
    fn from(identity: NetworkIdentityMsg) -> Self {
        identity.0
    }
}

/// Invalid client network identity (SSID).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkIdentityError {
    Empty,
    TooLong,
    ControlCharacter,
}

impl std::fmt::Display for NetworkIdentityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("network identity is empty"),
            Self::TooLong => formatter.write_str("network identity is too long"),
            Self::ControlCharacter => {
                formatter.write_str("network identity contains a control character")
            }
        }
    }
}

impl std::error::Error for NetworkIdentityError {}

/// Client network interface family, mirroring
/// `arcen-telemetry::InterfaceKind` exactly so both ends of a session share
/// one vocabulary. Always present when the containing snapshot is present;
/// the snapshot itself being absent is what means unavailable/legacy.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NetworkInterfaceKind {
    Ethernet,
    Wifi,
    Cellular,
    Vpn,
    Loopback,
    Other,
}

/// Endpoint network scope, mirroring `arcen-telemetry::NetworkScope` exactly.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NetworkScopeMsg {
    /// Private, loopback, link-local, or unique-local addressing.
    Lan,
    /// Public addressing.
    Wan,
}

/// Client network-path facts, validated against the same bounds as
/// `arcen-telemetry::NetworkSnapshot`. Sent once in `client_hello`;
/// subsequent snapshots ride `HealthPingMsg.client_telemetry.network` so host
/// logs can see path changes without a dedicated channel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    try_from = "ClientNetworkSnapshotWire",
    into = "ClientNetworkSnapshotWire"
)]
pub struct ClientNetworkSnapshotMsg {
    interface_kind: NetworkInterfaceKind,
    scope: NetworkScopeMsg,
    link_mbps: Option<u32>,
    rssi_dbm: Option<i32>,
    mtu: Option<u32>,
    ssid: Option<NetworkIdentityMsg>,
}

impl ClientNetworkSnapshotMsg {
    /// Creates a validated client network snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error for a zero link rate, an MTU or RSSI outside the
    /// supported range, or Wi-Fi-only facts (SSID/RSSI) attached to a
    /// non-Wi-Fi interface. `ssid` is already a validated, non-empty,
    /// bounded, control-character-free [`NetworkIdentityMsg`].
    pub fn new(
        interface_kind: NetworkInterfaceKind,
        scope: NetworkScopeMsg,
        link_mbps: Option<u32>,
        rssi_dbm: Option<i32>,
        mtu: Option<u32>,
        ssid: Option<NetworkIdentityMsg>,
    ) -> Result<Self, ClientNetworkSnapshotError> {
        if link_mbps == Some(0) {
            return Err(ClientNetworkSnapshotError::InvalidLinkRate);
        }
        if mtu.is_some_and(|value| !(MIN_NETWORK_MTU..=MAX_NETWORK_MTU).contains(&value)) {
            return Err(ClientNetworkSnapshotError::InvalidMtu);
        }
        if rssi_dbm.is_some_and(|value| !(MIN_RSSI_DBM..=MAX_RSSI_DBM).contains(&value)) {
            return Err(ClientNetworkSnapshotError::InvalidRssi);
        }
        if interface_kind != NetworkInterfaceKind::Wifi && (ssid.is_some() || rssi_dbm.is_some()) {
            return Err(ClientNetworkSnapshotError::WifiFactsOnOtherInterface);
        }
        Ok(Self {
            interface_kind,
            scope,
            link_mbps,
            rssi_dbm,
            mtu,
            ssid,
        })
    }

    #[must_use]
    pub const fn interface_kind(&self) -> NetworkInterfaceKind {
        self.interface_kind
    }

    #[must_use]
    pub const fn scope(&self) -> NetworkScopeMsg {
        self.scope
    }

    #[must_use]
    pub const fn link_mbps(&self) -> Option<u32> {
        self.link_mbps
    }

    #[must_use]
    pub const fn rssi_dbm(&self) -> Option<i32> {
        self.rssi_dbm
    }

    #[must_use]
    pub const fn mtu(&self) -> Option<u32> {
        self.mtu
    }

    #[must_use]
    pub fn ssid(&self) -> Option<&str> {
        self.ssid.as_ref().map(NetworkIdentityMsg::as_str)
    }
}

/// Minimum supported network MTU: the smallest IPv4-mandated MTU
/// (RFC 791/1122), well below any standard Ethernet/Wi-Fi link.
pub const MIN_NETWORK_MTU: u32 = 576;
/// Maximum supported network MTU. This intentionally exceeds the 16-bit
/// `u16::MAX = 65,535` Ethernet/jumbo-frame ceiling because real loopback
/// interfaces report a larger, still-bounded value: Linux `lo` and current
/// Windows loopback adapters both default to an MTU of exactly 65,536 bytes.
/// A defensive `u32` field lets the wire represent that real, observed value
/// instead of rejecting a truthful loopback fact or silently clamping it.
pub const MAX_NETWORK_MTU: u32 = 65_536;
/// Minimum plausible Wi-Fi RSSI in dBm, aligned with `arcen-telemetry`.
pub const MIN_RSSI_DBM: i32 = -127;
/// Maximum plausible Wi-Fi RSSI in dBm (0 = strongest), aligned with
/// `arcen-telemetry`.
pub const MAX_RSSI_DBM: i32 = 0;

/// Untrusted wire shape for [`ClientNetworkSnapshotMsg`]; every value is
/// validated by [`ClientNetworkSnapshotMsg::new`] before it becomes a value
/// this crate hands to callers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ClientNetworkSnapshotWire {
    interface_kind: NetworkInterfaceKind,
    scope: NetworkScopeMsg,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link_mbps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rssi_dbm: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mtu: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ssid: Option<NetworkIdentityMsg>,
}

impl TryFrom<ClientNetworkSnapshotWire> for ClientNetworkSnapshotMsg {
    type Error = ClientNetworkSnapshotError;

    fn try_from(wire: ClientNetworkSnapshotWire) -> Result<Self, Self::Error> {
        Self::new(
            wire.interface_kind,
            wire.scope,
            wire.link_mbps,
            wire.rssi_dbm,
            wire.mtu,
            wire.ssid,
        )
    }
}

impl From<ClientNetworkSnapshotMsg> for ClientNetworkSnapshotWire {
    fn from(value: ClientNetworkSnapshotMsg) -> Self {
        Self {
            interface_kind: value.interface_kind,
            scope: value.scope,
            link_mbps: value.link_mbps,
            rssi_dbm: value.rssi_dbm,
            mtu: value.mtu,
            ssid: value.ssid,
        }
    }
}

/// Invalid client network snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientNetworkSnapshotError {
    InvalidLinkRate,
    InvalidMtu,
    InvalidRssi,
    WifiFactsOnOtherInterface,
}

impl std::fmt::Display for ClientNetworkSnapshotError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidLinkRate => {
                formatter.write_str("network link rate must be nonzero when available")
            }
            Self::InvalidMtu => formatter.write_str(&format!(
                "network MTU is outside {MIN_NETWORK_MTU}..={MAX_NETWORK_MTU}"
            )),
            Self::InvalidRssi => formatter.write_str(&format!(
                "network RSSI is outside {MIN_RSSI_DBM}..={MAX_RSSI_DBM} dBm"
            )),
            Self::WifiFactsOnOtherInterface => {
                formatter.write_str("SSID or RSSI was attached to a non-Wi-Fi interface")
            }
        }
    }
}

impl std::error::Error for ClientNetworkSnapshotError {}

/// Three-state operational health, mirroring `arcen-telemetry`'s health
/// vocabulary without depending on that crate. Carried only inside an
/// `Option`; the containing field being absent means "not assessed", not
/// `Ok`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum HealthStateMsg {
    Ok,
    Degraded,
    Critical,
}

/// Minimum QoS/health sample aggregation window, in seconds.
pub const MIN_SAMPLE_WINDOW_SECS: u32 = 1;
/// Maximum QoS/health sample aggregation window, in seconds (one hour) —
/// well above the fastest (2 s Debug) and slowest (60 s proof-of-life)
/// cadences in the observability contract.
pub const MAX_SAMPLE_WINDOW_SECS: u32 = 3_600;

/// Validated, nonzero, bounded QoS/health sample aggregation window.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "u32", into = "u32")]
pub struct SampleWindowSecs(u32);

impl SampleWindowSecs {
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl TryFrom<u32> for SampleWindowSecs {
    type Error = SampleWindowSecsError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        if !(MIN_SAMPLE_WINDOW_SECS..=MAX_SAMPLE_WINDOW_SECS).contains(&value) {
            return Err(SampleWindowSecsError);
        }
        Ok(Self(value))
    }
}

impl From<SampleWindowSecs> for u32 {
    fn from(value: SampleWindowSecs) -> Self {
        value.0
    }
}

/// Invalid QoS/health sample aggregation window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleWindowSecsError;

impl std::fmt::Display for SampleWindowSecsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "sample window must be {MIN_SAMPLE_WINDOW_SECS}..={MAX_SAMPLE_WINDOW_SECS} seconds"
        )
    }
}

impl std::error::Error for SampleWindowSecsError {}

/// Bounded client-experience QoS sample. Every field is `Option`; absence
/// means the client did not have that fact for this window, never zero.
/// Timing fields are whole milliseconds (never negative/NaN by
/// construction) so this type stays `Eq`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientQosSampleMsg {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames_received: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames_decoded: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames_presented: Option<u64>,
    /// Decoded frames the client handed on but did not show because a newer
    /// frame took their place, or the compositor showed the same picture
    /// without a presentation time: handled, not lost
    /// (`arcen_telemetry::QosSample::frames_superseded`). Absent from
    /// clients that predate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames_superseded: Option<u64>,
    /// The part of `frames_superseded` that reached the compositor:
    /// drawables submitted and returned without a presentation time
    /// (`arcen_telemetry::QosSample::frames_submitted_untimed`). Only these
    /// and presented frames prove the presenter alive. Absent from clients
    /// that predate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames_submitted_untimed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames_dropped: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_time_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_time_ms: Option<u32>,
    /// Client-observed time to hand an input event to its transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_send_time_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_health: Option<HealthStateMsg>,
    /// Aggregation window this sample covers, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_window_secs: Option<SampleWindowSecs>,
    /// Age of this sample relative to when the ping was sent, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_age_ms: Option<u64>,
}

/// Bounded client telemetry carried on the existing 5-second health ping so a
/// host can (at Debug) show client experience/network facts end-to-end
/// without controlling the client's local log profile. No log-level, log
/// profile, or remote logging-control field is ever included here.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientTelemetrySnapshotMsg {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qos: Option<ClientQosSampleMsg>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<ClientNetworkSnapshotMsg>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthPongMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    #[serde(default)]
    pub ping_timestamp_ms: u64,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub server_timestamp_ms: u64,
    #[serde(default)]
    pub server_state: String,
}

impl Default for HealthPongMsg {
    fn default() -> Self {
        Self {
            msg_type: HEALTH_PONG.to_string(),
            ping_timestamp_ms: 0,
            sequence: 0,
            server_timestamp_ms: 0,
            server_state: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HealthPingMsg {
    #[serde(rename = "type", default = "default_health_ping_type")]
    pub msg_type: String,
    #[serde(default)]
    pub timestamp_ms: u64,
    /// Echoed by `HealthPongMsg.sequence` for application RTT. Reused as the
    /// one sequence mechanism for both ping/pong RTT and telemetry framing;
    /// no separate telemetry sequence is added.
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub client_state: String,
    /// Bounded client QoS/network facts. Absent on legacy clients or windows
    /// with nothing new to report; never a stand-in for zero/healthy values.
    /// Carries no log-level, log-profile, or remote logging-control field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_telemetry: Option<ClientTelemetrySnapshotMsg>,
}

fn default_health_ping_type() -> String {
    HEALTH_PING.to_string()
}

impl Default for HealthPingMsg {
    fn default() -> Self {
        Self {
            msg_type: default_health_ping_type(),
            timestamp_ms: 0,
            sequence: 0,
            client_state: String::new(),
            client_telemetry: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthStatsMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    #[serde(default)]
    pub rtt_ms: f64,
    #[serde(default)]
    pub fps_actual: f64,
    #[serde(default)]
    pub fps_target: f64,
    #[serde(default)]
    pub bandwidth_mbps: f64,
    #[serde(default)]
    pub frames_sent: u64,
    #[serde(default)]
    pub frames_dropped: u64,
    #[serde(default)]
    pub encode_time_ms: f64,
    #[serde(default)]
    pub capture_time_ms: f64,
    #[serde(default)]
    pub input_latency_ms: f64,
    #[serde(default)]
    pub input_events: u64,
    #[serde(default)]
    pub last_input_sequence: u64,
    #[serde(default)]
    pub last_input_type: String,
    #[serde(default)]
    pub transmit_time_ms: f64,
    #[serde(default)]
    pub decode_time_ms: f64,
    #[serde(default)]
    pub display_time_ms: f64,
    #[serde(default)]
    pub keyframe_requested: u64,
    #[serde(default)]
    pub keyframe_emitted: u64,
    #[serde(default = "default_codec")]
    pub codec: String,
    #[serde(default = "default_chroma")]
    pub chroma: String,
    #[serde(default = "default_resolution")]
    pub resolution: String,
    #[serde(default)]
    pub clients_connected: u64,
    /// Host-assessed operational health for this session. Absent on hosts
    /// that predate this field; never a stand-in for `Ok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_state: Option<HealthStateMsg>,
    /// Aggregation window these stats cover, in seconds. Absent means unknown
    /// cadence, not zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_window_secs: Option<SampleWindowSecs>,
    /// The host's own measurement of the QUIC path it sends media over.
    /// Absent on hosts that predate it or carriers without QUIC statistics;
    /// never a stand-in for a perfect path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathQualityMsg>,
    /// Each monitor's own rate over the window, in a multi-monitor session
    /// whose monitors run at their own rates; empty otherwise (and from
    /// hosts that predate it).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub monitors: Vec<MonitorRateMsg>,
    /// A condition at the host the Deck should name while it lasts, as a
    /// stable token (`secure_prompt`: the host shows a secure prompt the
    /// Deck sees and can answer; `secure_prompt_unserved`: one the Deck
    /// cannot see, answered only at the host; `audio_permission_prompt`: the
    /// session has no sound until the host's permission prompt to record it,
    /// on the screen the Deck shows, is answered). The Deck maps a token it
    /// knows to its own words and ignores one it does not. Absent: nothing
    /// to name (and every older host).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_notice: Option<String>,
    /// The Pier's clock state now (ADR 0035), sent with every health window
    /// so a Deck never trusts the hello's claim for a whole session: a
    /// server that becomes unreachable, or a clock that steps, shows here
    /// within a window. Absent: the Pier names no clock source (and every
    /// older Pier).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock: Option<crate::clock::ClockClaimMsg>,
}

/// Longest `limited_by` token a [`MonitorRateMsg`] may carry.
pub const MAX_MONITOR_RATE_REASON_BYTES: usize = 32;

/// One monitor's frame rate in a [`HealthStatsMsg`] window: what it is
/// served at, what it sent, and, while it falls short of what its content
/// owed, what holds it down. A Deck shows the reason rather than leaving a
/// slow display unexplained.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MonitorRateMsg {
    pub session_monitor_id: u16,
    /// The rate this monitor is served at.
    #[serde(default)]
    pub fps_target: u32,
    /// Frames it sent per second over the window.
    #[serde(default)]
    pub fps_actual: f64,
    /// A frame-rate basis token (`host_shortfall`: the host did not keep
    /// up) while the monitor delivers below what its content owed; absent
    /// while it keeps up. Untrusted text: see [`Self::limited_by_token`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limited_by: Option<String>,
}

impl MonitorRateMsg {
    /// `limited_by` when it is a plausible token (at most
    /// [`MAX_MONITOR_RATE_REASON_BYTES`] ASCII lowercase letters, digits or
    /// `_`), else `None`.
    #[must_use]
    pub fn limited_by_token(&self) -> Option<&str> {
        self.limited_by.as_deref().filter(|token| {
            !token.is_empty()
                && token.len() <= MAX_MONITOR_RATE_REASON_BYTES
                && token
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        })
    }
}

/// Longest congestion-controller token a [`PathQualityMsg`] may carry.
pub const MAX_CONGESTION_CONTROL_TOKEN_BYTES: usize = 16;

/// Sender-side QUIC path facts for one health window, measured by the host
/// on the connection that carries the Deck's video.
///
/// The host is the media sender, so only it sees retransmissions, its
/// congestion window and the controller pacing the pictures; the Deck shows
/// these numbers instead of guessing a "direct/relay" label. Counts are
/// deltas over `window_ms`; RTTs are QUIC's smoothed and windowed-minimum
/// values.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PathQualityMsg {
    /// Congestion controller token (`bbr`, `cubic`, `newreno`); a receiver
    /// shows an unknown or oversized token as unknown.
    #[serde(default)]
    pub congestion_control: String,
    /// Smoothed round-trip time in microseconds.
    #[serde(default)]
    pub rtt_us: u64,
    /// Lowest round-trip time over the recent baseline window, in
    /// microseconds; `rtt_us - min_rtt_us` is queueing delay.
    #[serde(default)]
    pub min_rtt_us: u64,
    /// Congestion window in bytes.
    #[serde(default)]
    pub cwnd_bytes: u64,
    /// Packets the host sent during the window.
    #[serde(default)]
    pub sent_packets: u64,
    /// Packets QUIC declared lost (and so retransmitted) during the window.
    #[serde(default)]
    pub lost_packets: u64,
    /// Congestion events during the window.
    #[serde(default)]
    pub congestion_events: u64,
    /// UDP bytes the host put on the wire during the window, every lane and
    /// retransmission included.
    #[serde(default)]
    pub wire_bytes: u64,
    /// Length of the window the deltas cover, in milliseconds.
    #[serde(default)]
    pub window_ms: u64,
    /// Largest UDP payload the host currently sends on this path (QUIC's
    /// path MTU), in bytes; 0 when not reported.
    #[serde(default)]
    pub mtu_bytes: u64,
    /// Loss bursts QUIC's path MTU black-hole detector flagged during the
    /// window: bursts in which no lost packet was smaller than the 1200-byte
    /// floor. With discovery on, each one returns the connection to the
    /// floor. Heavy congestion loss trips it too, so it is evidence to read
    /// beside `lost_packets`, not proof of an MTU problem.
    #[serde(default)]
    pub black_holes: u64,
}

impl PathQualityMsg {
    /// The congestion-controller token, or `None` when it is empty, too long
    /// or not printable ASCII.
    #[must_use]
    pub fn congestion_control_token(&self) -> Option<&str> {
        let token = self.congestion_control.as_str();
        (!token.is_empty()
            && token.len() <= MAX_CONGESTION_CONTROL_TOKEN_BYTES
            && token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'))
        .then_some(token)
    }

    /// Lost share of the packets sent in the window, in permille.
    #[must_use]
    pub fn loss_permille(&self) -> Option<u64> {
        (self.sent_packets > 0).then(|| {
            self.lost_packets
                .min(self.sent_packets)
                .saturating_mul(1000)
                .div_ceil(self.sent_packets)
        })
    }

    /// Wire throughput over the window in bits per second.
    #[must_use]
    pub fn wire_bps(&self) -> Option<u64> {
        (self.window_ms > 0).then(|| {
            u64::try_from(u128::from(self.wire_bytes) * 8 * 1000 / u128::from(self.window_ms))
                .unwrap_or(u64::MAX)
        })
    }
}

fn default_chroma() -> String {
    "yuv444".to_string()
}

fn default_resolution() -> String {
    "1920x1080".to_string()
}

impl Default for HealthStatsMsg {
    fn default() -> Self {
        Self {
            msg_type: HEALTH_STATS.to_string(),
            rtt_ms: 0.0,
            fps_actual: 0.0,
            fps_target: 0.0,
            bandwidth_mbps: 0.0,
            frames_sent: 0,
            frames_dropped: 0,
            encode_time_ms: 0.0,
            capture_time_ms: 0.0,
            input_latency_ms: 0.0,
            input_events: 0,
            last_input_sequence: 0,
            last_input_type: String::new(),
            transmit_time_ms: 0.0,
            decode_time_ms: 0.0,
            display_time_ms: 0.0,
            keyframe_requested: 0,
            keyframe_emitted: 0,
            codec: default_codec(),
            chroma: default_chroma(),
            resolution: default_resolution(),
            clients_connected: 0,
            health_state: None,
            sample_window_secs: None,
            path: None,
            monitors: Vec::new(),
            host_notice: None,
            clock: None,
        }
    }
}

fn default_server_name() -> String {
    "Arcen Pier".to_string()
}

fn default_version() -> String {
    "3.0.0".to_string()
}

fn default_width() -> u32 {
    1920
}

fn default_height() -> u32 {
    1080
}

fn default_codec() -> String {
    "h264".to_string()
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestFullFrameMsg {
    #[serde(rename = "type", default = "default_request_full_frame_type")]
    pub msg_type: String,
}

fn default_request_full_frame_type() -> String {
    REQUEST_FULL_FRAME.to_string()
}

impl Default for RequestFullFrameMsg {
    fn default() -> Self {
        Self {
            msg_type: default_request_full_frame_type(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MouseMoveMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub x: f64,
    pub y: f64,
    /// Legacy mapped desktop coordinate. New region-aware adapters use
    /// `RegionPointerMotionMsg.logical_x`.
    #[serde(default = "default_server_coordinate")]
    pub server_x: i32,
    /// Legacy mapped desktop coordinate. New region-aware adapters use
    /// `RegionPointerMotionMsg.logical_y`.
    #[serde(default = "default_server_coordinate")]
    pub server_y: i32,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub timestamp_ns: u64,
    #[serde(default = "default_true")]
    pub coalescable: bool,
}

impl Default for MouseMoveMsg {
    fn default() -> Self {
        Self {
            msg_type: "mouse_move".to_string(),
            x: 0.0,
            y: 0.0,
            server_x: -1,
            server_y: -1,
            sequence: 0,
            timestamp_ns: 0,
            coalescable: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MouseMoveRelativeMsg {
    #[serde(rename = "type", default = "default_mouse_move_relative_type")]
    pub msg_type: String,
    #[serde(default)]
    pub dx: i32,
    #[serde(default)]
    pub dy: i32,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub timestamp_ns: u64,
    #[serde(default = "default_true")]
    pub coalescable: bool,
}

fn default_mouse_move_relative_type() -> String {
    MOUSE_MOVE_RELATIVE.to_owned()
}

impl Default for MouseMoveRelativeMsg {
    fn default() -> Self {
        Self {
            msg_type: default_mouse_move_relative_type(),
            dx: 0,
            dy: 0,
            sequence: 0,
            timestamp_ns: 0,
            coalescable: true,
        }
    }
}

/// The five mouse button identities in input v5 (left through forward).
pub const MAX_MOUSE_BUTTON: u8 = 5;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MouseButtonMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub x: f64,
    pub y: f64,
    pub button: u8,
    pub pressed: bool,
    /// Legacy mapped desktop coordinate retained for deployed products.
    #[serde(default = "default_server_coordinate")]
    pub server_x: i32,
    /// Legacy mapped desktop coordinate retained for deployed products.
    #[serde(default = "default_server_coordinate")]
    pub server_y: i32,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub timestamp_ns: u64,
    #[serde(default)]
    pub coalescable: bool,
    #[serde(default, skip_serializing_if = "is_absolute_motion_mode")]
    pub motion_mode: PointerMotionMode,
}

impl Default for MouseButtonMsg {
    fn default() -> Self {
        Self {
            msg_type: "mouse_button".to_string(),
            x: 0.0,
            y: 0.0,
            button: 1,
            pressed: false,
            server_x: -1,
            server_y: -1,
            sequence: 0,
            timestamp_ns: 0,
            coalescable: false,
            motion_mode: PointerMotionMode::Absolute,
        }
    }
}

/// What a scroll delta measures.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollUnitMsg {
    /// Wheel notches: what every host has always understood.
    #[default]
    Line,
    /// High-resolution wheel travel: 120 units per notch, NOT pixels.
    Wheel,
    /// Continuous content travel in logical pixels, NOT wheel units.
    Pixel,
}

/// Where a continuous scroll is in its gesture.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollPhaseMsg {
    /// Not part of a gesture: a plain wheel notch.
    #[default]
    None,
    /// Fingers touched down and started moving.
    Began,
    /// The gesture continues.
    Changed,
    /// Fingers lifted.
    Ended,
    /// The gesture was interrupted.
    Cancelled,
}

const fn is_line_unit(unit: &ScrollUnitMsg) -> bool {
    matches!(unit, ScrollUnitMsg::Line)
}

const fn is_no_phase(phase: &ScrollPhaseMsg) -> bool {
    matches!(phase, ScrollPhaseMsg::None)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MouseScrollMsg {
    #[serde(rename = "type", default = "default_mouse_scroll_type")]
    pub msg_type: String,
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
    #[serde(default)]
    pub dx: f64,
    #[serde(default)]
    pub dy: f64,
    /// Legacy mapped desktop coordinate retained for deployed products.
    #[serde(default = "default_server_coordinate")]
    pub server_x: i32,
    /// Legacy mapped desktop coordinate retained for deployed products.
    #[serde(default = "default_server_coordinate")]
    pub server_y: i32,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub timestamp_ns: u64,
    #[serde(default)]
    pub coalescable: bool,
    #[serde(default, skip_serializing_if = "is_absolute_motion_mode")]
    pub motion_mode: PointerMotionMode,
    /// What `dx`/`dy` measure. Absent means wheel notches.
    #[serde(default, skip_serializing_if = "is_line_unit")]
    pub unit: ScrollUnitMsg,
    /// Where a continuous scroll is in its gesture. Absent for a wheel.
    #[serde(default, skip_serializing_if = "is_no_phase")]
    pub phase: ScrollPhaseMsg,
}

fn default_mouse_scroll_type() -> String {
    MOUSE_SCROLL.to_string()
}

const fn default_server_coordinate() -> i32 {
    -1
}

impl Default for MouseScrollMsg {
    fn default() -> Self {
        Self {
            msg_type: default_mouse_scroll_type(),
            x: 0.0,
            y: 0.0,
            dx: 0.0,
            dy: 0.0,
            server_x: default_server_coordinate(),
            server_y: default_server_coordinate(),
            sequence: 0,
            timestamp_ns: 0,
            coalescable: false,
            motion_mode: PointerMotionMode::Absolute,
            unit: ScrollUnitMsg::Line,
            phase: ScrollPhaseMsg::None,
        }
    }
}

fn default_gesture_magnify_type() -> String {
    GESTURE_MAGNIFY.to_owned()
}

fn default_gesture_rotate_type() -> String {
    GESTURE_ROTATE.to_owned()
}

fn default_gesture_smart_zoom_type() -> String {
    GESTURE_SMART_ZOOM.to_owned()
}

fn default_gesture_swipe_type() -> String {
    GESTURE_SWIPE.to_owned()
}

/// Direction of a native swipe gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwipeDirectionMsg {
    Left,
    Right,
    Up,
    Down,
}

/// An input message carrying the session's global input `sequence`, which
/// a Pier checks before injecting it (duplicates and stale messages are
/// dropped). One trait for every Pier, not a copy in each.
pub trait SequencedInput {
    /// The message's input sequence number.
    fn sequence(&self) -> u64;
}

macro_rules! sequenced_input {
    ($($message:ty),+ $(,)?) => {
        $(
            impl SequencedInput for $message {
                fn sequence(&self) -> u64 {
                    self.sequence
                }
            }
        )+
    };
}

sequenced_input!(
    KeyEventMsg,
    MouseMoveMsg,
    MouseMoveRelativeMsg,
    MouseButtonMsg,
    MouseScrollMsg,
    PenEventMsg,
    GestureMagnifyMsg,
);

/// Magnification gesture delta. `scale_delta` is additive: `0.10` means
/// roughly 10% larger than the previous sample.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GestureMagnifyMsg {
    #[serde(rename = "type", default = "default_gesture_magnify_type")]
    pub msg_type: String,
    pub scale_delta: f64,
    #[serde(default)]
    pub phase: ScrollPhaseMsg,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub timestamp_ns: u64,
    #[serde(default)]
    pub coalescable: bool,
}

/// Rotation gesture delta in degrees.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GestureRotateMsg {
    #[serde(rename = "type", default = "default_gesture_rotate_type")]
    pub msg_type: String,
    pub degrees_delta: f64,
    #[serde(default)]
    pub phase: ScrollPhaseMsg,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub timestamp_ns: u64,
    #[serde(default)]
    pub coalescable: bool,
}

/// Double-tap smart zoom at the current pointer focus.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GestureSmartZoomMsg {
    #[serde(rename = "type", default = "default_gesture_smart_zoom_type")]
    pub msg_type: String,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub timestamp_ns: u64,
}

/// Multi-finger swipe gesture.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GestureSwipeMsg {
    #[serde(rename = "type", default = "default_gesture_swipe_type")]
    pub msg_type: String,
    pub direction: SwipeDirectionMsg,
    pub fingers: u8,
    #[serde(default)]
    pub phase: ScrollPhaseMsg,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub timestamp_ns: u64,
    #[serde(default)]
    pub coalescable: bool,
}

impl Default for GestureMagnifyMsg {
    fn default() -> Self {
        Self {
            msg_type: default_gesture_magnify_type(),
            scale_delta: 0.0,
            phase: ScrollPhaseMsg::None,
            sequence: 0,
            timestamp_ns: 0,
            coalescable: false,
        }
    }
}

impl Default for GestureRotateMsg {
    fn default() -> Self {
        Self {
            msg_type: default_gesture_rotate_type(),
            degrees_delta: 0.0,
            phase: ScrollPhaseMsg::None,
            sequence: 0,
            timestamp_ns: 0,
            coalescable: false,
        }
    }
}

impl Default for GestureSmartZoomMsg {
    fn default() -> Self {
        Self {
            msg_type: default_gesture_smart_zoom_type(),
            sequence: 0,
            timestamp_ns: 0,
        }
    }
}

impl Default for GestureSwipeMsg {
    fn default() -> Self {
        Self {
            msg_type: default_gesture_swipe_type(),
            direction: SwipeDirectionMsg::Left,
            fingers: 0,
            phase: ScrollPhaseMsg::None,
            sequence: 0,
            timestamp_ns: 0,
            coalescable: false,
        }
    }
}

impl GestureMagnifyMsg {
    /// Validates finite scale and nonzero ordering identity.
    ///
    /// # Errors
    ///
    /// Returns [`GestureValidationError`] when a field cannot be trusted.
    pub fn validate(&self) -> Result<(), GestureValidationError> {
        validate_gesture_f64("scale_delta", self.scale_delta)?;
        validate_gesture_sequence(self.sequence)
    }
}

impl GestureRotateMsg {
    /// Validates finite degrees and nonzero ordering identity.
    ///
    /// # Errors
    ///
    /// Returns [`GestureValidationError`] when a field cannot be trusted.
    pub fn validate(&self) -> Result<(), GestureValidationError> {
        validate_gesture_f64("degrees_delta", self.degrees_delta)?;
        validate_gesture_sequence(self.sequence)
    }
}

impl GestureSmartZoomMsg {
    /// Validates nonzero ordering identity.
    ///
    /// # Errors
    ///
    /// Returns [`GestureValidationError::ZeroSequence`] for sequence zero.
    pub fn validate(&self) -> Result<(), GestureValidationError> {
        validate_gesture_sequence(self.sequence)
    }
}

impl GestureSwipeMsg {
    /// Validates finger count, phase, and nonzero ordering identity.
    ///
    /// # Errors
    ///
    /// Returns [`GestureValidationError`] when a field cannot be trusted.
    pub fn validate(&self) -> Result<(), GestureValidationError> {
        validate_gesture_sequence(self.sequence)?;
        if self.fingers == 0 || self.fingers > 5 {
            return Err(GestureValidationError::FingerCountOutOfRange);
        }
        Ok(())
    }
}

fn validate_gesture_sequence(sequence: u64) -> Result<(), GestureValidationError> {
    if sequence == 0 {
        Err(GestureValidationError::ZeroSequence)
    } else {
        Ok(())
    }
}

fn validate_gesture_f64(field: &'static str, value: f64) -> Result<(), GestureValidationError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(GestureValidationError::FieldOutOfRange(field))
    }
}

/// Invalid native gesture wire field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GestureValidationError {
    ZeroSequence,
    FieldOutOfRange(&'static str),
    FingerCountOutOfRange,
}

impl std::fmt::Display for GestureValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ZeroSequence => formatter.write_str("gesture sequence must be nonzero"),
            Self::FieldOutOfRange(field) => write!(formatter, "gesture {field} is not finite"),
            Self::FingerCountOutOfRange => formatter.write_str("gesture finger count is invalid"),
        }
    }
}

impl std::error::Error for GestureValidationError {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KeyEventMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    /// Legacy protocol-v3 name: this value is a Qt key identifier, not an
    /// evdev scan code. Deployed Python hosts either consume it directly
    /// (XTest) or translate it to the platform-native code before injection.
    pub scan_code: u32,
    /// `true` for a key already held is its automatic repeat, sent only to a
    /// Windows host; a host that repeats keys itself ignores it.
    pub pressed: bool,
    /// Compact wire modifier mask after destination policy is applied:
    /// Shift=0x01, Ctrl=0x02, Alt=0x04, Meta=0x08, Keypad=0x10.
    #[serde(default)]
    pub modifiers: u32,
    /// `None` means the client cannot observe this lock state. Omitting unknown
    /// values prevents a host from treating "unknown" as a false/off claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caps_lock_on: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub num_lock_on: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_lock_on: Option<bool>,
    /// Legacy mapped desktop coordinate retained for deployed products.
    #[serde(default = "default_server_coordinate")]
    pub server_x: i32,
    /// Legacy mapped desktop coordinate retained for deployed products.
    #[serde(default = "default_server_coordinate")]
    pub server_y: i32,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub timestamp_ns: u64,
    #[serde(default)]
    pub coalescable: bool,
}

impl Default for KeyEventMsg {
    fn default() -> Self {
        Self {
            msg_type: "key_event".to_string(),
            scan_code: 0,
            pressed: false,
            modifiers: 0,
            caps_lock_on: None,
            num_lock_on: None,
            scroll_lock_on: None,
            server_x: -1,
            server_y: -1,
            sequence: 0,
            timestamp_ns: 0,
            coalescable: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeyResetModifiersMsg {
    #[serde(rename = "type", default = "default_key_reset_modifiers_type")]
    pub msg_type: String,
    #[serde(default = "default_reset_reason")]
    pub reason: String,
}

fn default_key_reset_modifiers_type() -> String {
    KEY_RESET_MODIFIERS.to_string()
}

fn default_reset_reason() -> String {
    "unknown".to_string()
}

impl KeyResetModifiersMsg {
    /// Whether this reset asks for everything held to be released (keys,
    /// buttons, pen and region focus), not only keys: a Pier's lane relay
    /// after the input lane was lost, or a Deck that discarded an input
    /// backlog it could not send ([`RELEASE_ALL_HELD_INPUT_REASON`]).
    #[must_use]
    pub fn releases_all_held_input(&self) -> bool {
        self.reason == RELEASE_ALL_HELD_INPUT_REASON
    }

    /// The reason as a bounded token from [`KEY_RESET_REASONS`]; `unknown`
    /// for any other text.
    #[must_use]
    pub fn reason_token(&self) -> &'static str {
        known_token(&self.reason, &KEY_RESET_REASONS)
    }
}

/// What kind of JSON a peer's message was rejected for, for a Pier's log:
/// never the parser's message, which can quote the peer's text.
#[must_use]
pub fn rejection_kind(error: &serde_json::Error) -> &'static str {
    match error.classify() {
        serde_json::error::Category::Io => "io",
        serde_json::error::Category::Syntax => "syntax",
        serde_json::error::Category::Data => "data",
        serde_json::error::Category::Eof => "eof",
    }
}

/// `text` as one of the `known` tokens, or `unknown`: what a Pier may log
/// of a reason a peer sent, never the peer's own text.
#[must_use]
pub fn known_token(text: &str, known: &[&'static str]) -> &'static str {
    known
        .iter()
        .copied()
        .find(|token| *token == text)
        .unwrap_or("unknown")
}

impl Default for KeyResetModifiersMsg {
    fn default() -> Self {
        Self {
            msg_type: default_key_reset_modifiers_type(),
            reason: default_reset_reason(),
        }
    }
}

/// Wire tool identifier for a negotiated typed-pen sample. Mirrors
/// `arcen_input::PenTool` exactly; this crate does not depend on
/// `arcen-input`, so product adapters perform the checked conversion.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PenToolMsg {
    /// Pen tip.
    Tip,
    /// Eraser end.
    Eraser,
}

/// Negotiated typed-pen sample (`PEN_EVENT` / `"pen_event"`).
///
/// Legal only once both peers have confirmed `input_protocol_version >= 3`
/// and `InputCapabilitiesMsg.pen = available` (see `WIRE.md`). This is a wire
/// DTO: it carries no interpretation of the surrounding session, and
/// products convert it with checked bounds to the canonical
/// `arcen_input::PenEvent` rather than this crate depending on `arcen-input`.
///
/// Field ranges (checked by [`PenEventMsg::validate`], not by `serde` itself,
/// so a malformed or out-of-range payload still deserializes but must be
/// rejected by `validate()` before a product advances its input sequence or
/// injects native input):
/// - `x`, `y`: normalized, inclusive `0.0..=1.0`.
/// - `pressure`: inclusive `0.0..=1.0`.
/// - `tilt_x_degrees`, `tilt_y_degrees`: inclusive `-90.0..=90.0`.
/// - `rotation_degrees`: inclusive `0.0..=360.0` (`0` and `360` both denote
///   the same physical angle; both are accepted so a sender's boundary
///   convention never fails validation).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PenEventMsg {
    #[serde(rename = "type", default = "default_pen_event_type")]
    pub msg_type: String,
    /// Normalized horizontal coordinate.
    pub x: f64,
    /// Normalized vertical coordinate.
    pub y: f64,
    /// Legacy mapped server horizontal coordinate; `-1` means unmapped.
    /// New region-aware adapters use `RegionPenEventMsg.logical_x`.
    #[serde(default = "default_server_coordinate")]
    pub server_x: i32,
    /// Legacy mapped server vertical coordinate; `-1` means unmapped.
    /// New region-aware adapters use `RegionPenEventMsg.logical_y`.
    #[serde(default = "default_server_coordinate")]
    pub server_y: i32,
    /// Normalized pressure.
    pub pressure: f32,
    /// X tilt in degrees.
    #[serde(default)]
    pub tilt_x_degrees: f32,
    /// Y tilt in degrees.
    #[serde(default)]
    pub tilt_y_degrees: f32,
    /// Barrel rotation in degrees.
    #[serde(default)]
    pub rotation_degrees: f32,
    /// Tip or eraser tool.
    pub tool: PenToolMsg,
    /// Whether the tool is in digitizer proximity.
    #[serde(default)]
    pub in_proximity: bool,
    /// Whether the tip is touching the surface.
    #[serde(default)]
    pub touching: bool,
    /// Barrel buttons held, by what they do: bit 0 is the pen's right click
    /// (Windows Ink's barrel button), bit 1 its middle click. A client
    /// decides which physical button means which (its pen settings, or what
    /// its tablet driver already decided); a host presses its desktop's
    /// right and middle buttons for them. Further bits are further barrel
    /// buttons with no agreed click.
    #[serde(default)]
    pub buttons: u16,
    /// Sequence participating in the one globally ordered input stream
    /// shared with keyboard, mouse, and pen events. Zero remains legacy and
    /// unsequenced.
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub timestamp_ns: u64,
    #[serde(default = "default_true")]
    pub coalescable: bool,
}

/// [`PenEventMsg::buttons`]: the pen's right click.
pub const PEN_BUTTON_RIGHT_CLICK: u16 = 1 << 0;
/// [`PenEventMsg::buttons`]: the pen's middle click.
pub const PEN_BUTTON_MIDDLE_CLICK: u16 = 1 << 1;

fn default_pen_event_type() -> String {
    PEN_EVENT.to_string()
}

impl Default for PenEventMsg {
    fn default() -> Self {
        Self {
            msg_type: default_pen_event_type(),
            x: 0.0,
            y: 0.0,
            server_x: default_server_coordinate(),
            server_y: default_server_coordinate(),
            pressure: 0.0,
            tilt_x_degrees: 0.0,
            tilt_y_degrees: 0.0,
            rotation_degrees: 0.0,
            tool: PenToolMsg::Tip,
            in_proximity: false,
            touching: false,
            buttons: 0,
            sequence: 0,
            timestamp_ns: 0,
            coalescable: true,
        }
    }
}

impl PenEventMsg {
    /// Validates finiteness and physical ranges before a product converts
    /// this DTO, advances its input sequence, or injects native input.
    /// Deserialization alone accepts an out-of-range or non-finite payload
    /// (there is no custom `Deserialize`); callers must call this first.
    ///
    /// # Errors
    ///
    /// Returns the first invalid field.
    pub fn validate(&self) -> Result<(), PenEventValidationError> {
        validate_unit_f64("x", self.x)?;
        validate_unit_f64("y", self.y)?;
        validate_range_f32("pressure", self.pressure, 0.0, 1.0)?;
        validate_range_f32("tilt_x_degrees", self.tilt_x_degrees, -90.0, 90.0)?;
        validate_range_f32("tilt_y_degrees", self.tilt_y_degrees, -90.0, 90.0)?;
        validate_range_f32("rotation_degrees", self.rotation_degrees, 0.0, 360.0)
    }
}

fn validate_unit_f64(field: &'static str, value: f64) -> Result<(), PenEventValidationError> {
    if value.is_finite() && (0.0..=1.0).contains(&value) {
        Ok(())
    } else {
        Err(PenEventValidationError::OutOfRange(field))
    }
}

fn validate_range_f32(
    field: &'static str,
    value: f32,
    minimum: f32,
    maximum: f32,
) -> Result<(), PenEventValidationError> {
    if value.is_finite() && (minimum..=maximum).contains(&value) {
        Ok(())
    } else {
        Err(PenEventValidationError::OutOfRange(field))
    }
}

/// Malformed, non-finite, or out-of-range `PenEventMsg` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PenEventValidationError {
    OutOfRange(&'static str),
}

impl std::fmt::Display for PenEventValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OutOfRange(field) => {
                write!(formatter, "pen event {field} is outside its allowed range")
            }
        }
    }
}

impl std::error::Error for PenEventValidationError {}

/// Largest `text_commit` a peer may send, in UTF-8 bytes. Committed input
/// method text is short; a longer composition is split into several commits.
pub const MAX_TEXT_COMMIT_BYTES: usize = 1024;

/// Text the client's input method committed (dead-key results, IME
/// conversions, characters the host's layout types differently). Carried on
/// the input/cursor lane, ordered with key events. Never logged: it may be a
/// password.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TextCommitMsg {
    #[serde(rename = "type", default = "default_text_commit_type")]
    pub msg_type: String,
    #[serde(default)]
    pub text: String,
    /// The client's input sequence number, echoed in a
    /// [`TextCommitResultMsg`]. Zero when the client does not number commits.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub sequence: u64,
}

const fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

fn default_text_commit_type() -> String {
    TEXT_COMMIT.to_string()
}

impl Default for TextCommitMsg {
    fn default() -> Self {
        Self {
            msg_type: default_text_commit_type(),
            text: String::new(),
            sequence: 0,
        }
    }
}

/// Why a `text_commit` is not acceptable at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextCommitError {
    /// No text.
    Empty,
    /// More than [`MAX_TEXT_COMMIT_BYTES`].
    TooLong,
    /// A control character (C0, DEL or C1): keys go as `key_event`.
    ControlCharacter,
    /// A Unicode noncharacter.
    Noncharacter,
}

impl std::fmt::Display for TextCommitError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Empty => "empty text",
            Self::TooLong => "text longer than the commit limit",
            Self::ControlCharacter => "text contains a control character",
            Self::Noncharacter => "text contains a Unicode noncharacter",
        })
    }
}

impl std::error::Error for TextCommitError {}

impl TextCommitMsg {
    /// A commit of `text` with `sequence`.
    #[must_use]
    pub fn new(text: impl Into<String>, sequence: u64) -> Self {
        Self {
            text: text.into(),
            sequence,
            ..Self::default()
        }
    }

    /// Checks the text is a printable commit within the size limit.
    ///
    /// # Errors
    ///
    /// [`TextCommitError`] for empty, oversized, control or noncharacter
    /// text.
    pub fn validate(&self) -> Result<(), TextCommitError> {
        validate_commit_text(&self.text)
    }
}

/// Checks `text` is a printable commit within [`MAX_TEXT_COMMIT_BYTES`].
///
/// # Errors
///
/// [`TextCommitError`] for empty, oversized, control or noncharacter text.
pub fn validate_commit_text(text: &str) -> Result<(), TextCommitError> {
    if text.is_empty() {
        return Err(TextCommitError::Empty);
    }
    if text.len() > MAX_TEXT_COMMIT_BYTES {
        return Err(TextCommitError::TooLong);
    }
    for character in text.chars() {
        if character.is_control() {
            return Err(TextCommitError::ControlCharacter);
        }
        let code = u32::from(character);
        if (0xFDD0..=0xFDEF).contains(&code) || code & 0xFFFE == 0xFFFE {
            return Err(TextCommitError::Noncharacter);
        }
    }
    Ok(())
}

/// Why a host did not type (part of) a commit.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TextRefusalReason {
    /// The session's active keyboard layout has no key for the character,
    /// and the host has no other way to type it.
    NotInSessionLayout,
    /// The character is not on the session's layout and the compositor
    /// offers no text input (an EIS `ei_text` device) to type it with.
    CompositorLacksTextInput,
    /// The session's keyboard layout is not known, so the character could
    /// not be proven typeable.
    KeymapUnknown,
    /// The text is not an acceptable commit (see [`TextCommitError`]).
    InvalidText,
    /// The session's input connection was down or overflowed.
    InputUnavailable,
    /// This host or session does not type committed text.
    HostUnsupported,
    /// Commits arrived faster than the host accepts them.
    RateLimited,
    /// A reason this build does not know.
    #[default]
    #[serde(other)]
    Unknown,
}

impl TextRefusalReason {
    /// The wire token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::NotInSessionLayout => "not_in_session_layout",
            Self::CompositorLacksTextInput => "compositor_lacks_text_input",
            Self::KeymapUnknown => "keymap_unknown",
            Self::InvalidText => "invalid_text",
            Self::InputUnavailable => "input_unavailable",
            Self::HostUnsupported => "host_unsupported",
            Self::RateLimited => "rate_limited",
            Self::Unknown => "unknown",
        }
    }
}

/// Most refused characters a [`TextCommitResultMsg`] echoes back.
pub const MAX_REFUSED_TEXT_CHARS: usize = 64;

/// Pier notice that what the desk at the host shows changed during the
/// session (a screen that could no longer be proved dark, or one proved
/// dark again): the same token as [`ServerHelloMsg::desk_privacy`], which
/// it supersedes. Sent only when the state changes; a Deck that does not
/// know the message or the token ignores it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeskPrivacyUpdateMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    /// The desk's state now (`ServerHelloMsg::desk_privacy`'s tokens).
    pub desk_privacy: String,
}

impl DeskPrivacyUpdateMsg {
    #[must_use]
    pub fn new(desk_privacy: impl Into<String>) -> Self {
        Self {
            msg_type: DESK_PRIVACY_UPDATE.to_owned(),
            desk_privacy: desk_privacy.into(),
        }
    }
}

/// Why an account-switch message is malformed. A Deck or Pier that reads
/// one treats it as a protocol error; a malformed reply never confirms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountSwitchValidationError {
    /// The `type` is not this message's.
    MessageType,
    /// `offer_id` is not [`ACCOUNT_SWITCH_OFFER_ID_CHARS`] lowercase
    /// hexadecimal characters.
    OfferId,
    /// `expires_in_secs` is zero or above [`MAX_ACCOUNT_SWITCH_OFFER_SECS`].
    Lifetime,
}

impl fmt::Display for AccountSwitchValidationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::MessageType => "account switch message has the wrong type",
            Self::OfferId => "account switch offer_id is not 64 lowercase hexadecimal characters",
            Self::Lifetime => "account switch offer lifetime is out of range",
        })
    }
}

impl std::error::Error for AccountSwitchValidationError {}

fn valid_offer_id(offer_id: &str) -> bool {
    offer_id.len() == ACCOUNT_SWITCH_OFFER_ID_CHARS
        && offer_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn redacted_offer_id(offer_id: &str) -> &'static str {
    if offer_id.is_empty() {
        ""
    } else {
        "<redacted>"
    }
}

/// Pier → Deck, control lane, `account_switch_v1` only: another account's
/// session holds the workstation, no remote client is attached to it, and
/// the Deck's account authenticated. The Deck asks its user to choose
/// Cancel (the default) or Sign out and continue, and answers with
/// [`AccountSwitchReplyMsg`] before `expires_in_secs` pass. It shows no
/// content of the other session; the offer names none.
///
/// Sent in place of `auth_result`; the Pier sends `auth_result` only after
/// [`AccountSwitchResultMsg`].
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountSwitchOfferMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    /// The offer's one-use id: 64 lowercase hexadecimal characters.
    pub offer_id: String,
    /// Seconds until the offer expires, `1..=MAX_ACCOUNT_SWITCH_OFFER_SECS`.
    pub expires_in_secs: u32,
}

impl AccountSwitchOfferMsg {
    /// An offer.
    ///
    /// # Errors
    ///
    /// Returns an error for a malformed id or lifetime.
    pub fn new(
        offer_id: impl Into<String>,
        expires_in_secs: u32,
    ) -> Result<Self, AccountSwitchValidationError> {
        let message = Self {
            msg_type: ACCOUNT_SWITCH_OFFER.to_owned(),
            offer_id: offer_id.into(),
            expires_in_secs,
        };
        message.validate()?;
        Ok(message)
    }

    /// Checks a received offer.
    ///
    /// # Errors
    ///
    /// Returns the first malformed field.
    pub fn validate(&self) -> Result<(), AccountSwitchValidationError> {
        if self.msg_type != ACCOUNT_SWITCH_OFFER {
            return Err(AccountSwitchValidationError::MessageType);
        }
        if !valid_offer_id(&self.offer_id) {
            return Err(AccountSwitchValidationError::OfferId);
        }
        if self.expires_in_secs == 0 || self.expires_in_secs > MAX_ACCOUNT_SWITCH_OFFER_SECS {
            return Err(AccountSwitchValidationError::Lifetime);
        }
        Ok(())
    }
}

impl fmt::Debug for AccountSwitchOfferMsg {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccountSwitchOfferMsg")
            .field("msg_type", &self.msg_type)
            .field("offer_id", &redacted_offer_id(&self.offer_id))
            .field("expires_in_secs", &self.expires_in_secs)
            .finish()
    }
}

/// The Deck user's choice. There is no other value: anything else fails to
/// parse, and a reply that does not parse never confirms.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AccountSwitchChoiceMsg {
    /// Sign the other account out gracefully, then sign in.
    Confirm,
    /// Change nothing.
    Cancel,
}

/// Deck → Pier, control lane: the user's answer to the offer `offer_id`,
/// on the connection that received it.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountSwitchReplyMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    /// The offer answered.
    pub offer_id: String,
    /// The user's choice.
    pub choice: AccountSwitchChoiceMsg,
}

impl AccountSwitchReplyMsg {
    /// A reply to `offer`.
    #[must_use]
    pub fn new(offer: &AccountSwitchOfferMsg, choice: AccountSwitchChoiceMsg) -> Self {
        Self {
            msg_type: ACCOUNT_SWITCH_REPLY.to_owned(),
            offer_id: offer.offer_id.clone(),
            choice,
        }
    }

    /// Checks a received reply.
    ///
    /// # Errors
    ///
    /// Returns the first malformed field.
    pub fn validate(&self) -> Result<(), AccountSwitchValidationError> {
        if self.msg_type != ACCOUNT_SWITCH_REPLY {
            return Err(AccountSwitchValidationError::MessageType);
        }
        if !valid_offer_id(&self.offer_id) {
            return Err(AccountSwitchValidationError::OfferId);
        }
        Ok(())
    }
}

impl fmt::Debug for AccountSwitchReplyMsg {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccountSwitchReplyMsg")
            .field("msg_type", &self.msg_type)
            .field("offer_id", &redacted_offer_id(&self.offer_id))
            .field("choice", &self.choice)
            .finish()
    }
}

/// How an offer ended.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AccountSwitchOutcomeMsg {
    /// The other account was signed out and its session ended; the Pier
    /// now signs the Deck's account in and answers with `auth_result`.
    SignedOut,
    /// The user cancelled, or the Pier withdrew the offer as the Deck left.
    Cancelled,
    /// The offer expired.
    Expired,
    /// The facts changed before the confirmation (a remote client
    /// returned, the session changed).
    Stale,
    /// The reply named no live offer (replayed, mismatched).
    Rejected,
    /// An application or the other account's user refused the logout.
    LogoutVetoed,
    /// The logout did not finish in time.
    LogoutTimedOut,
    /// The logout failed, or its end could not be proved.
    LogoutFailed,
    /// A newer outcome this Deck does not know.
    #[serde(other)]
    Unknown,
}

/// Pier → Deck, control lane: how the offer `offer_id` ended. Every outcome
/// but [`AccountSwitchOutcomeMsg::SignedOut`] means nothing was signed out
/// or the logout stopped; the Pier closes the connection after it.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountSwitchResultMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    /// The offer that ended.
    pub offer_id: String,
    /// How it ended.
    pub outcome: AccountSwitchOutcomeMsg,
}

impl AccountSwitchResultMsg {
    /// The result for `offer_id`.
    #[must_use]
    pub fn new(offer_id: impl Into<String>, outcome: AccountSwitchOutcomeMsg) -> Self {
        Self {
            msg_type: ACCOUNT_SWITCH_RESULT.to_owned(),
            offer_id: offer_id.into(),
            outcome,
        }
    }

    /// Checks a received result.
    ///
    /// # Errors
    ///
    /// Returns the first malformed field.
    pub fn validate(&self) -> Result<(), AccountSwitchValidationError> {
        if self.msg_type != ACCOUNT_SWITCH_RESULT {
            return Err(AccountSwitchValidationError::MessageType);
        }
        if !valid_offer_id(&self.offer_id) {
            return Err(AccountSwitchValidationError::OfferId);
        }
        Ok(())
    }
}

impl fmt::Debug for AccountSwitchResultMsg {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccountSwitchResultMsg")
            .field("msg_type", &self.msg_type)
            .field("offer_id", &redacted_offer_id(&self.offer_id))
            .field("outcome", &self.outcome)
            .finish()
    }
}

/// Host notice for one `text_commit` that was not fully typed, or typed
/// without proof that the session's layout has every character. Sent only
/// to a client that advertised `text_commit`, and only when there is
/// something to report.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TextCommitResultMsg {
    #[serde(rename = "type", default = "default_text_commit_result_type")]
    pub msg_type: String,
    /// The commit's `sequence`.
    #[serde(default)]
    pub sequence: u64,
    /// Characters typed.
    #[serde(default)]
    pub delivered_chars: u32,
    /// Characters not typed.
    #[serde(default)]
    pub refused_chars: u32,
    /// The characters not typed, in order, at most
    /// [`MAX_REFUSED_TEXT_CHARS`] (the client typed them; it is told which).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub refused_text: String,
    /// Why they were not typed.
    #[serde(default)]
    pub reason: TextRefusalReason,
    /// Characters were typed without proof that the session's layout has
    /// them (the layout could not be read); the compositor may have dropped
    /// some.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unverified: bool,
}

fn default_text_commit_result_type() -> String {
    TEXT_COMMIT_RESULT.to_string()
}

impl Default for TextCommitResultMsg {
    fn default() -> Self {
        Self {
            msg_type: default_text_commit_result_type(),
            sequence: 0,
            delivered_chars: 0,
            refused_chars: 0,
            refused_text: String::new(),
            reason: TextRefusalReason::Unknown,
            unverified: false,
        }
    }
}

/// The characters one key position types on the host, unmodified and with
/// Shift. A position whose level is a dead key or no character is `None`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostKeyCharsMsg {
    /// The position, as the Qt key identifier a `key_event` carries.
    pub qt_key: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shift: Option<String>,
}

/// Most key positions a [`HostKeymapMsg`] carries.
pub const MAX_HOST_KEYMAP_KEYS: usize = 128;

/// Host notice of what its session's active keyboard layout types at each
/// printable key position, so a client can tell which keystrokes the host
/// would type differently and send those as committed text instead. Sent to
/// a client that advertised `text_commit`, at attach and whenever the
/// layout changes; without one the client assumes the layouts match.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostKeymapMsg {
    #[serde(rename = "type", default = "default_host_keymap_type")]
    pub msg_type: String,
    /// Increases with every layout change the host saw.
    #[serde(default)]
    pub generation: u64,
    /// Where the host read the layout (`compositor_keymap`, `eis_keymap`).
    #[serde(default)]
    pub source: String,
    /// The layouts the session's keymap holds, in group order (XKB layout
    /// names such as `no`, `de(nodeadkeys)`).
    #[serde(default)]
    pub layouts: Vec<String>,
    /// The active layout, when the host knows which one is active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_layout: Option<String>,
    /// The active layout's characters per position.
    #[serde(default)]
    pub keys: Vec<HostKeyCharsMsg>,
}

fn default_host_keymap_type() -> String {
    HOST_KEYMAP.to_string()
}

impl Default for HostKeymapMsg {
    fn default() -> Self {
        Self {
            msg_type: default_host_keymap_type(),
            generation: 0,
            source: String::new(),
            layouts: Vec::new(),
            active_layout: None,
            keys: Vec::new(),
        }
    }
}

pub fn msg_type(value: &Value) -> Option<&str> {
    value.get("type").and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipeline_fields_are_additive_and_round_trip() {
        let old: InitialVideoRequestMsg = serde_json::from_str(
            r#"{"quality":{"type":"quality_settings","quality_bias":0.5,"max_fps":30,"max_bandwidth_mbps":50.0,"codec":"h264","chroma":"yuv420","force_lossless":false,"intra_refresh":false,"enable_audio":true,"audio_bitrate_kbps":128},"capabilities":{"h264":true}}"#,
        )
        .expect("old request parses");
        assert_eq!(old.pipeline, None);

        let request = InitialVideoRequestMsg {
            pipeline: Some(StreamPipeline::Speed),
            ..old
        };
        let json = serde_json::to_string(&request).expect("request json");
        assert!(json.contains(r#""pipeline":"speed""#));
        let round_trip: InitialVideoRequestMsg = serde_json::from_str(&json).expect("round trip");
        assert_eq!(round_trip.pipeline, Some(StreamPipeline::Speed));
    }

    #[test]
    fn unknown_pipeline_token_preserves_the_message() {
        let request: InitialVideoRequestMsg = serde_json::from_str(
            r#"{"pipeline":"cinema","quality":{"type":"quality_settings","quality_bias":0.5,"max_fps":30,"max_bandwidth_mbps":50.0,"codec":"h264","chroma":"yuv420","force_lossless":false,"intra_refresh":false,"enable_audio":true,"audio_bitrate_kbps":128},"capabilities":{"h264":true}}"#,
        )
        .expect("unknown future token parses");
        assert_eq!(
            request.pipeline,
            Some(StreamPipeline::Unknown("cinema".to_string()))
        );
    }

    #[test]
    fn server_hello_active_pipeline_is_optional() {
        let old: ServerHelloMsg = serde_json::from_str(r#"{"type":"server_hello","codec":"h264"}"#)
            .expect("old hello parses");
        assert_eq!(old.active_pipeline, None);
        let mut hello = old;
        hello.active_pipeline = Some(ServedStreamPipeline::Grading);
        let round_trip: ServerHelloMsg =
            serde_json::from_value(serde_json::to_value(&hello).expect("json")).expect("hello");
        assert_eq!(
            round_trip.active_pipeline,
            Some(ServedStreamPipeline::Grading)
        );
    }

    #[test]
    fn server_hello_stream_rate_is_additive() {
        let old: ServerHelloMsg = serde_json::from_str(r#"{"type":"server_hello","codec":"h264"}"#)
            .expect("old hello parses");
        assert_eq!(old.stream_rate, None);
        assert!(!serde_json::to_string(&old).unwrap().contains("stream_rate"));
        let mut hello = old;
        hello.stream_rate = Some(StreamRateMsg {
            fps: 120,
            display_refresh_hz: Some(120),
            basis: "display".to_owned(),
            follows_display_moves: false,
        });
        let round_trip: ServerHelloMsg =
            serde_json::from_value(serde_json::to_value(&hello).expect("json")).expect("hello");
        assert_eq!(round_trip.stream_rate, hello.stream_rate);
    }

    #[test]
    fn the_served_display_refresh_comes_from_the_primary_monitor() {
        let monitor = |refresh_hz, is_primary| ClientMonitor {
            refresh_hz,
            is_primary,
            width_px: 1920,
            height_px: 1080,
            ..ClientMonitor::default()
        };
        let response = AuthResponse::password("user", "secret");
        assert_eq!(response.display_refresh_hz(), None);
        let response = AuthResponse::password("user", "secret")
            .with_displays(vec![monitor(60, false), monitor(144, true)], "match_layout");
        assert_eq!(response.display_refresh_hz(), Some(144));
        let response = AuthResponse::password("user", "secret")
            .with_displays(vec![monitor(0, true)], "single_primary");
        assert_eq!(response.display_refresh_hz(), None);
    }

    #[test]
    fn a_single_stream_follows_the_stated_refresh_of_the_display_that_shows_it() {
        let monitor = |id, refresh_hz, is_primary| ClientMonitor {
            id,
            refresh_hz,
            is_primary,
            width_px: 1920,
            height_px: 1080,
            ..ClientMonitor::default()
        };
        // The Deck asks for 30 Hz and 60 Hz modes; its displays run at 30 Hz
        // (primary) and 120 Hz, and the window is on the 120 Hz one.
        let displays = vec![monitor(1, 30, true), monitor(2, 60, false)];
        let stated = DeckDisplayRefreshMsg {
            stream_display_id: Some(2),
            displays: vec![
                DeckPanelRefreshMsg {
                    id: 1,
                    refresh_hz: 30,
                },
                DeckPanelRefreshMsg {
                    id: 2,
                    refresh_hz: 120,
                },
            ],
        };
        let response = AuthResponse::password("user", "secret")
            .with_displays(displays.clone(), "windowed")
            .with_display_refresh(Some(stated.clone()));
        assert_eq!(response.display_refresh_hz(), Some(120));
        // No window display named: the primary's stated refresh.
        let primary = AuthResponse::password("user", "secret")
            .with_displays(displays.clone(), "windowed")
            .with_display_refresh(Some(DeckDisplayRefreshMsg {
                stream_display_id: None,
                ..stated.clone()
            }));
        assert_eq!(primary.display_refresh_hz(), Some(30));
        // A display the Deck stated nothing for keeps its mode's refresh.
        let unstated = AuthResponse::password("user", "secret")
            .with_displays(displays, "windowed")
            .with_display_refresh(Some(DeckDisplayRefreshMsg {
                stream_display_id: Some(2),
                displays: Vec::new(),
            }));
        assert_eq!(unstated.display_refresh_hz(), Some(60));
        // Absurd rates are bounded; zero is no statement.
        let bounded = DeckDisplayRefreshMsg {
            stream_display_id: None,
            displays: vec![
                DeckPanelRefreshMsg {
                    id: 1,
                    refresh_hz: 100_000,
                },
                DeckPanelRefreshMsg {
                    id: 2,
                    refresh_hz: 0,
                },
            ],
        };
        assert_eq!(bounded.refresh_of(1), Some(MAX_DECK_DISPLAY_REFRESH_HZ));
        assert_eq!(bounded.refresh_of(2), None);
    }

    #[test]
    fn a_display_refresh_update_round_trips_and_the_capability_is_additive() {
        let update = DisplayRefreshUpdateMsg::new(
            3,
            DeckDisplayRefreshMsg {
                stream_display_id: Some(2),
                displays: vec![
                    DeckPanelRefreshMsg {
                        id: 1,
                        refresh_hz: 120,
                    },
                    DeckPanelRefreshMsg {
                        id: 2,
                        refresh_hz: 60,
                    },
                ],
            },
        );
        let json = serde_json::to_value(&update).expect("json");
        assert_eq!(json["type"], DISPLAY_REFRESH_UPDATE);
        let parsed: DisplayRefreshUpdateMsg = serde_json::from_value(json).expect("parse");
        assert_eq!(parsed, update);
        assert_eq!(parsed.refresh.stream_refresh_hz(), Some(60));

        let old: StreamRateMsg =
            serde_json::from_str(r#"{"fps":60,"basis":"display"}"#).expect("old rate");
        assert!(!old.follows_display_moves);
        assert!(!serde_json::to_string(&old)
            .expect("json")
            .contains("follows_display_moves"));
    }

    #[test]
    fn display_refresh_v1_is_additive() {
        let old: AuthResponse = serde_json::from_str(
            r#"{"type":"auth_response","method":"pam","username":"u","credential":"p","screen_width":0,"screen_height":0}"#,
        )
        .expect("old response parses");
        assert_eq!(old.display_refresh_v1, None);
        assert!(!serde_json::to_string(&old)
            .unwrap()
            .contains("display_refresh_v1"));
        let stated =
            AuthResponse::password("u", "p").with_display_refresh(Some(DeckDisplayRefreshMsg {
                stream_display_id: Some(4),
                displays: vec![DeckPanelRefreshMsg {
                    id: 4,
                    refresh_hz: 144,
                }],
            }));
        let round_trip: AuthResponse =
            serde_json::from_value(serde_json::to_value(&stated).expect("json")).expect("parse");
        assert_eq!(round_trip.display_refresh_v1, stated.display_refresh_v1);
    }

    #[test]
    fn the_deck_s_desk_privacy_request_is_optional_and_free_form() {
        let legacy = AuthResponse::pam("artist", "password");
        let json = serde_json::to_value(&legacy).expect("json");
        assert!(json.get("desk_privacy_request").is_none());
        let mut visible = AuthResponse::pam("artist", "password");
        visible.desk_privacy_request = Some("visible".to_owned());
        let round_trip: AuthResponse =
            serde_json::from_value(serde_json::to_value(&visible).expect("json")).expect("parse");
        assert_eq!(round_trip.desk_privacy_request.as_deref(), Some("visible"));
        let mut future = serde_json::to_value(&legacy).expect("json");
        future["desk_privacy_request"] = serde_json::json!("dimmed");
        let parsed: AuthResponse = serde_json::from_value(future).expect("an unknown token parses");
        assert_eq!(parsed.desk_privacy_request.as_deref(), Some("dimmed"));

        let update = DeskPrivacyUpdateMsg::new("screens_visible");
        let json = serde_json::to_value(&update).expect("json");
        assert_eq!(json["type"], DESK_PRIVACY_UPDATE);
        assert_eq!(json["desk_privacy"], "screens_visible");
        assert_eq!(
            crate::lanes::lane_for_message_type(DESK_PRIVACY_UPDATE),
            crate::lanes::LaneRole::Control
        );
    }

    const OFFER_ID: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

    #[test]
    fn account_switch_messages_round_trip_on_the_control_lane() {
        let offer = AccountSwitchOfferMsg::new(OFFER_ID, 120).unwrap();
        let json = serde_json::to_value(&offer).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "type": "account_switch_offer",
                "offer_id": OFFER_ID,
                "expires_in_secs": 120,
            })
        );
        let parsed: AccountSwitchOfferMsg = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, offer);
        parsed.validate().unwrap();

        for (choice, token) in [
            (AccountSwitchChoiceMsg::Confirm, "confirm"),
            (AccountSwitchChoiceMsg::Cancel, "cancel"),
        ] {
            let reply = AccountSwitchReplyMsg::new(&offer, choice);
            let json = serde_json::to_value(&reply).unwrap();
            assert_eq!(json["type"], ACCOUNT_SWITCH_REPLY);
            assert_eq!(json["offer_id"], OFFER_ID);
            assert_eq!(json["choice"], token);
            let parsed: AccountSwitchReplyMsg = serde_json::from_value(json).unwrap();
            assert_eq!(parsed, reply);
            parsed.validate().unwrap();
        }

        let result = AccountSwitchResultMsg::new(OFFER_ID, AccountSwitchOutcomeMsg::LogoutVetoed);
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["type"], ACCOUNT_SWITCH_RESULT);
        assert_eq!(json["outcome"], "logout_vetoed");
        let parsed: AccountSwitchResultMsg = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, result);
        parsed.validate().unwrap();

        for message_type in [
            ACCOUNT_SWITCH_OFFER,
            ACCOUNT_SWITCH_REPLY,
            ACCOUNT_SWITCH_RESULT,
        ] {
            assert_eq!(
                crate::lanes::lane_for_message_type(message_type),
                crate::lanes::LaneRole::Control
            );
        }
        let shown = format!("{offer:?}{result:?}");
        assert!(!shown.contains(OFFER_ID) && shown.contains("<redacted>"));
    }

    #[test]
    fn a_malformed_account_switch_message_is_refused() {
        for bad in [
            "",
            &OFFER_ID[..62],
            &OFFER_ID.to_uppercase(),
            "g0112233445566778899aabbccddeeff00112233445566778899aabbccddeeff",
        ] {
            assert_eq!(
                AccountSwitchOfferMsg::new(bad, 60).err(),
                Some(AccountSwitchValidationError::OfferId)
            );
        }
        for lifetime in [0, MAX_ACCOUNT_SWITCH_OFFER_SECS + 1] {
            assert_eq!(
                AccountSwitchOfferMsg::new(OFFER_ID, lifetime).err(),
                Some(AccountSwitchValidationError::Lifetime)
            );
        }
        let mut offer = AccountSwitchOfferMsg::new(OFFER_ID, 60).unwrap();
        offer.msg_type = ACCOUNT_SWITCH_REPLY.to_owned();
        assert_eq!(
            offer.validate(),
            Err(AccountSwitchValidationError::MessageType)
        );
        // A choice that is neither confirm nor cancel never parses, so it
        // never confirms.
        for choice in ["\"yes\"", "\"CONFIRM\"", "null", "1"] {
            let text = format!(
                r#"{{"type":"account_switch_reply","offer_id":"{OFFER_ID}","choice":{choice}}}"#
            );
            assert!(serde_json::from_str::<AccountSwitchReplyMsg>(&text).is_err());
        }
        // A newer outcome reads as unknown, never as signed out.
        let newer: AccountSwitchResultMsg = serde_json::from_str(&format!(
            r#"{{"type":"account_switch_result","offer_id":"{OFFER_ID}","outcome":"queued"}}"#
        ))
        .unwrap();
        assert_eq!(newer.outcome, AccountSwitchOutcomeMsg::Unknown);
    }

    #[test]
    fn pairing_fields_are_absent_unless_used_and_older_peers_read_them_as_a_session() {
        use crate::paired_status::{IssuedStatusToken, SignInPurpose};
        let plain = serde_json::to_value(AuthResponse::pam("bob", "pw")).unwrap();
        assert!(plain.get("purpose").is_none());
        assert!(plain.get("status_token_requested").is_none());
        let pair = serde_json::to_value(AuthResponse::pam("bob", "pw").pairing_only()).unwrap();
        assert_eq!(pair["purpose"], "pair");
        assert_eq!(pair["status_token_requested"], true);
        let back: AuthResponse = serde_json::from_value(pair).unwrap();
        assert_eq!(back.purpose, SignInPurpose::Pair);
        assert!(!back.purpose.claims_slot());
        let legacy: AuthResponse = serde_json::from_value(serde_json::json!({
            "type": "auth_response", "method": "pam", "username": "bob",
            "credential": "pw", "screen_width": 1, "screen_height": 1,
        }))
        .unwrap();
        assert!(legacy.purpose.claims_slot());
        assert!(!legacy.status_token_requested);

        let result: AuthResult = serde_json::from_value(serde_json::json!({
            "type": "auth_result", "success": true,
            "status_token": {"token": "ab".repeat(32), "valid_secs": 60},
        }))
        .unwrap();
        assert_eq!(
            result.status_token,
            Some(IssuedStatusToken {
                token: "ab".repeat(32).into(),
                valid_secs: 60
            })
        );
        assert!(!format!("{result:?}").contains(&"ab".repeat(32)));
        let none = serde_json::to_value(AuthResult::session_setup_refused("x")).unwrap();
        assert!(none.get("status_token").is_none());
    }

    #[test]
    fn only_a_deck_that_asks_is_offered_a_change_of_account() {
        let older = AuthResponse::password("bob", "pw");
        let json = serde_json::to_value(&older).unwrap();
        assert!(
            json.get("account_switch_v1").is_none(),
            "an older Pier sees nothing new"
        );
        let legacy = serde_json::json!({
            "type": "auth_response",
            "method": "password",
            "username": "bob",
            "credential": "pw",
            "screen_width": 1920,
            "screen_height": 1080,
        });
        let parsed: AuthResponse = serde_json::from_value(legacy).unwrap();
        assert!(!parsed.account_switch_v1, "an older Deck is never offered");
        let newer = AuthResponse::password("bob", "pw").with_account_switch_v1(true);
        let json = serde_json::to_value(&newer).unwrap();
        assert_eq!(json["account_switch_v1"], true);
        let parsed: AuthResponse = serde_json::from_value(json).unwrap();
        assert!(parsed.account_switch_v1);
    }

    #[test]
    fn served_pipeline_message_round_trips_and_preserves_unknown_served_token() {
        let message = ServedPipelineMsg::new(
            ServedStreamPipeline::Software,
            "software",
            Some("OpenH264 fallback".to_string()),
        );
        let json = serde_json::to_value(&message).expect("json");
        assert_eq!(json["type"], SERVED_PIPELINE);
        assert_eq!(json["served"], "software");
        let decoded: ServedPipelineMsg = serde_json::from_value(json).expect("round trip");
        assert_eq!(decoded, message);

        let future: ServedPipelineMsg = serde_json::from_value(serde_json::json!({
            "type": "served_pipeline",
            "served": "cinema",
            "backend": "hardware"
        }))
        .expect("unknown served token does not break message parsing");
        assert_eq!(
            future.served,
            ServedStreamPipeline::Unknown("cinema".to_string())
        );
        assert_eq!(future.detail, None);
    }

    #[test]
    fn served_pipeline_detail_is_optional_both_ways() {
        let plain = ServedPipelineMsg::new(
            ServedStreamPipeline::Auto,
            "hardware",
            Some("eight_bit_source".to_string()),
        );
        assert!(!serde_json::to_string(&plain)
            .expect("json")
            .contains("detail"));
        let detailed = plain.clone().with_detail(EIGHT_BIT_DESKTOP_DETAIL);
        let json = serde_json::to_value(&detailed).expect("json");
        assert_eq!(json["reason"], "eight_bit_source");
        assert_eq!(json["detail"], EIGHT_BIT_DESKTOP_DETAIL);
        let decoded: ServedPipelineMsg = serde_json::from_value(json).expect("round trip");
        assert_eq!(decoded, detailed);
        // The sentence names both remedies and the exact operator key.
        assert!(EIGHT_BIT_DESKTOP_DETAIL.contains("Sign out"));
        assert!(EIGHT_BIT_DESKTOP_DETAIL.contains("video.x11_desktop_depth"));
    }

    #[test]
    fn only_an_opted_in_client_hello_accepts_the_audio_priority_stream() {
        let hello = |flag: bool| {
            serde_json::to_string(&ClientHelloMsg {
                audio_priority_stream_v1: flag,
                ..ClientHelloMsg::default()
            })
            .expect("json")
        };
        assert!(ClientHelloMsg::text_accepts_audio_priority_stream(&hello(
            true
        )));
        assert!(!ClientHelloMsg::text_accepts_audio_priority_stream(&hello(
            false
        )));
        assert!(!ClientHelloMsg::text_accepts_audio_priority_stream(
            "not json client_hello"
        ));
        assert!(!ClientHelloMsg::text_accepts_audio_priority_stream(
            r#"{"type":"quality_settings","audio_priority_stream_v1":true}"#
        ));
        assert!(crate::wire::is_audio_frame(&[0x10, 1]));
        assert!(!crate::wire::is_audio_frame(&[0x04, 1]));
        assert!(!crate::wire::is_audio_frame(&[]));
    }

    #[test]
    fn precise_scroll_fields_are_additive() {
        let old: MouseScrollMsg =
            serde_json::from_str(r#"{"type":"mouse_scroll","x":0.5,"y":0.5,"dx":0,"dy":1}"#)
                .expect("old message");
        assert_eq!(old.unit, ScrollUnitMsg::Line);
        assert_eq!(old.phase, ScrollPhaseMsg::None);
        let plain = serde_json::to_string(&MouseScrollMsg::default()).expect("encode");
        assert!(
            !plain.contains("unit") && !plain.contains("phase"),
            "{plain}"
        );
        let precise = serde_json::to_string(&MouseScrollMsg {
            dy: 3.25,
            unit: ScrollUnitMsg::Pixel,
            phase: ScrollPhaseMsg::Began,
            ..MouseScrollMsg::default()
        })
        .expect("encode");
        assert!(precise.contains(r#""unit":"pixel""#) && precise.contains(r#""phase":"began""#));
    }

    #[test]
    fn client_hello_serializes_python_wire_type_field() {
        let json = serde_json::to_value(ClientHelloMsg::default()).unwrap();
        assert_eq!(json.get("type").unwrap(), CLIENT_HELLO);
        assert_eq!(json.get("capture_mode").unwrap(), "mirror_all");
        assert_eq!(json.get("clipboard_text_c2s").unwrap(), false);
        assert!(json.get("clipboard_protocol_version").is_none());
        assert!(json.get("audio_output").is_none());
        assert_eq!(
            json.get("supports_bt601_matrix"),
            Some(&serde_json::json!(false))
        );
        assert_eq!(
            json.get("supports_bt2020_ncl_matrix"),
            Some(&serde_json::json!(false))
        );
    }

    #[test]
    fn client_matrix_capabilities_are_additive_and_default_false_for_old_peers() {
        let legacy: ClientVideoCapabilitiesMsg = serde_json::from_value(serde_json::json!({
            "h264": true,
            "h265": true,
        }))
        .expect("pre-matrix capability shape remains decodable");
        assert!(!legacy.bt601_matrix);
        assert!(!legacy.bt2020_ncl_matrix);

        let legacy_hello: ClientHelloMsg =
            serde_json::from_value(serde_json::to_value(ClientHelloMsg::default()).unwrap())
                .expect("default client hello remains decodable");
        assert!(!legacy_hello.supports_bt601_matrix);
        assert!(!legacy_hello.supports_bt2020_ncl_matrix);
    }

    /// An old host must see the wire it always saw from a Deck that does not
    /// claim sRGB presentation, and an old Deck must decode as "no claim".
    #[test]
    fn srgb_transfer_capability_is_additive_and_absent_when_false() {
        let legacy: ClientVideoCapabilitiesMsg =
            serde_json::from_value(serde_json::json!({"h265": true})).expect("legacy shape");
        assert!(!legacy.srgb_transfer);
        let legacy_json = serde_json::to_value(legacy).unwrap();
        assert!(legacy_json.get("srgb_transfer").is_none());
        assert!(serde_json::to_value(ClientHelloMsg::default())
            .unwrap()
            .get("supports_srgb_transfer")
            .is_none());

        let hello = ClientHelloMsg {
            supports_srgb_transfer: true,
            ..ClientHelloMsg::default()
        };
        let wire = serde_json::to_value(&hello).unwrap();
        assert_eq!(
            wire.get("supports_srgb_transfer"),
            Some(&serde_json::json!(true))
        );
        let capabilities = ClientVideoCapabilitiesMsg::from_client_hello(&hello);
        assert!(capabilities.srgb_transfer);
        assert_eq!(
            serde_json::to_value(capabilities)
                .unwrap()
                .get("srgb_transfer"),
            Some(&serde_json::json!(true))
        );
    }

    /// The field that asks for HDR. Depth alone must not imply it: 10-bit
    /// BT.709 SDR is an ordinary request for banding headroom, and a host that
    /// treated it as HDR would apply an EDID and tone map for no reason.
    #[test]
    fn hdr_is_requested_by_transfer_not_by_depth() {
        let sdr_ten_bit = QualitySettings {
            bit_depth: "10".to_string(),
            ..QualitySettings::default()
        };
        assert_eq!(sdr_ten_bit.transfer, "bt709");
        assert_eq!(sdr_ten_bit.color_primaries, "bt709");

        let hdr10 = QualitySettings {
            bit_depth: "10".to_string(),
            transfer: "pq".to_string(),
            color_primaries: "bt2020".to_string(),
            color_matrix: "bt2020ncl".to_string(),
            ..QualitySettings::default()
        };
        let wire = serde_json::to_value(&hdr10).expect("serialize");
        assert_eq!(wire.get("transfer").and_then(|v| v.as_str()), Some("pq"));
        assert_eq!(
            wire.get("color_primaries").and_then(|v| v.as_str()),
            Some("bt2020")
        );
        let decoded: QualitySettings = serde_json::from_value(wire).expect("round trip");
        assert_eq!(decoded, hdr10);
    }

    /// A client that predates the fields must still decode, and must read as
    /// SDR rather than as an accidental HDR request.
    #[test]
    fn a_client_without_the_hdr_fields_reads_as_sdr() {
        let mut wire = serde_json::to_value(QualitySettings::default()).expect("serialize");
        let object = wire.as_object_mut().expect("object");
        object.remove("transfer");
        object.remove("color_primaries");

        let decoded: QualitySettings = serde_json::from_value(wire).expect("legacy decode");
        assert_eq!(decoded.transfer, "bt709");
        assert_eq!(decoded.color_primaries, "bt709");
    }

    #[test]
    fn motion_priority_round_trips_and_legacy_defaults_to_detail() {
        let motion = QualitySettings {
            motion_priority: "motion".to_string(),
            ..QualitySettings::default()
        };
        let wire = serde_json::to_value(&motion).expect("serialize");
        assert_eq!(
            wire.get("motion_priority").and_then(|value| value.as_str()),
            Some("motion")
        );
        let decoded: QualitySettings = serde_json::from_value(wire).expect("round trip");
        assert_eq!(decoded, motion);

        let mut legacy = serde_json::to_value(QualitySettings::default()).expect("serialize");
        legacy.as_object_mut().unwrap().remove("motion_priority");
        let decoded: QualitySettings = serde_json::from_value(legacy).expect("legacy decode");
        assert_eq!(decoded.motion_priority, "detail");
    }

    #[test]
    fn auth_time_video_intent_is_additive_and_legacy_exact() {
        let legacy_quality = serde_json::to_value(QualitySettings::default()).unwrap();
        assert!(
            legacy_quality.get("video_selection").is_none(),
            "the exact compatibility default stays absent on the wire"
        );
        let decoded: QualitySettings = serde_json::from_value(legacy_quality).unwrap();
        assert_eq!(decoded.video_selection, VideoSelectionIntent::Exact);

        let mut response = AuthResponse::pam("artist", "secret");
        assert!(
            serde_json::to_value(&response)
                .unwrap()
                .get("initial_video")
                .is_none(),
            "old-client shape stays unchanged until the client opts in"
        );
        response.initial_video = Some(InitialVideoRequestMsg {
            quality: QualitySettings {
                video_selection: VideoSelectionIntent::AdaptivePerformance,
                codec: "h264".to_string(),
                chroma: "yuv420".to_string(),
                ..QualitySettings::default()
            },
            capabilities: ClientVideoCapabilitiesMsg {
                h264: true,
                h265: true,
                av1: true,
                ..ClientVideoCapabilitiesMsg::default()
            },
            pipeline: Some(StreamPipeline::Auto),
        });
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(
            json["initial_video"]["quality"]["video_selection"],
            "adaptive_performance"
        );
        assert_eq!(
            json["initial_video"]["quality"]["motion_priority"],
            "detail"
        );
        let round_trip: AuthResponse = serde_json::from_value(json).unwrap();
        assert_eq!(
            round_trip
                .initial_video
                .as_ref()
                .expect("initial video request")
                .quality
                .video_selection,
            VideoSelectionIntent::AdaptivePerformance
        );

        let hello = ClientHelloMsg {
            supports_h264: true,
            supports_h265: true,
            supports_av1: false,
            supports_yuv444: true,
            supports_main10: true,
            supports_full_range: true,
            ..ClientHelloMsg::default()
        };
        assert_eq!(
            ClientVideoCapabilitiesMsg::from_client_hello(&hello),
            ClientVideoCapabilitiesMsg {
                h264: true,
                h265: true,
                av1: false,
                yuv444: true,
                main10: true,
                main12: false,
                full_range: true,
                identity_matrix: false,
                bt601_matrix: false,
                bt2020_ncl_matrix: false,
                srgb_transfer: false,
            }
        );
    }

    #[test]
    fn build_identity_is_typed_and_legacy_optional_on_both_hellos() {
        assert_eq!(ClientHelloMsg::default().build_identity().unwrap(), None);
        let legacy_server: ServerHelloMsg =
            serde_json::from_value(serde_json::json!({"type": SERVER_HELLO})).unwrap();
        assert_eq!(legacy_server.build_identity().unwrap(), None);

        let identity = BuildIdentityMsg {
            product: "arcen-deck-macos".to_string(),
            version: "0.1.0".to_string(),
            build_id: "ci-42".to_string(),
            source_revision: "abcdef1".to_string(),
            build_profile: "release".to_string(),
            feature_profile: "quic".to_string(),
            artifact_sha256: Some("12".repeat(32)),
            signing_state: Some("notarized".to_string()),
        };
        let client = ClientHelloMsg::default().with_build_identity(identity.clone());
        let server = legacy_server.with_build_identity(identity.clone());
        assert_eq!(client.build_identity().unwrap(), Some(identity.clone()));
        assert_eq!(server.build_identity().unwrap(), Some(identity));
        assert!(serde_json::to_value(client).unwrap()["device_capabilities"]
            .get(BUILD_IDENTITY_CAPABILITY)
            .is_some());
    }

    #[test]
    fn audio_v1_is_explicit_typed_and_legacy_compatible() {
        let legacy: ClientHelloMsg =
            serde_json::from_value(serde_json::to_value(ClientHelloMsg::default()).unwrap())
                .unwrap();
        assert_eq!(legacy.audio_output, None);

        let capabilities = AudioOutputCapabilitiesMsg {
            protocol_version: AUDIO_PROTOCOL_VERSION,
            codecs: vec![AudioCodec::Opus, AudioCodec::Pcm],
            sample_rate_hz: 48_000,
            channels: 2,
            frame_duration_ms: 20,
            fec: false,
            dtx: false,
        };
        assert!(capabilities.is_valid_v1());
        let hello = ClientHelloMsg {
            audio_output: Some(capabilities.clone()),
            ..ClientHelloMsg::default()
        };
        assert_eq!(
            serde_json::from_value::<ClientHelloMsg>(serde_json::to_value(&hello).unwrap())
                .unwrap(),
            hello
        );

        let config = AudioStreamConfigMsg {
            protocol_version: AUDIO_PROTOCOL_VERSION,
            codec: AudioCodec::Opus,
            sample_rate_hz: 48_000,
            channels: 2,
            frame_duration_ms: 20,
            bitrate: AudioBitrateTierMsg::Kbps128,
            fec: false,
            dtx: false,
        };
        assert!(config.is_valid_v1());
        let result = AudioStreamResultMsg::enabled(config, AudioStreamReason::Enabled);
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["type"], AUDIO_STREAM_RESULT);
        assert_eq!(
            serde_json::from_value::<AudioStreamResultMsg>(json).unwrap(),
            result
        );
    }

    #[test]
    fn microphone_v1_defaults_absent_and_requires_exact_mono_shape() {
        let legacy_client: ClientHelloMsg =
            serde_json::from_str(r#"{"type":"client_hello","client_name":"old","version":"3","screen_width":1,"screen_height":1,"supports_h264":false,"supports_h265":false,"supports_av1":false,"supports_yuv444":false,"supports_audio":false,"supports_pen":false,"decoder_backend":"","capture_mode":"","picked_monitor_id":-1,"picked_monitor_name":"","device_capabilities":{}}"#)
                .unwrap();
        assert_eq!(legacy_client.microphone_output, None);

        let capabilities = MicrophoneCapabilitiesMsg {
            protocol_version: MICROPHONE_PROTOCOL_VERSION,
            codecs: vec![AudioCodec::Opus, AudioCodec::Pcm],
            sample_rate_hz: 48_000,
            channels: 1,
            frame_duration_ms: 20,
            fec: false,
            dtx: false,
        };
        assert!(capabilities.is_valid_v1());
        let mut invalid = capabilities.clone();
        invalid.channels = 2;
        assert!(!invalid.is_valid_v1());

        let config = MicrophoneStreamConfigMsg {
            protocol_version: MICROPHONE_PROTOCOL_VERSION,
            codec: AudioCodec::Opus,
            sample_rate_hz: 48_000,
            channels: 1,
            frame_duration_ms: 20,
            bitrate: AudioBitrateTierMsg::Kbps64,
            pcm_bitrate_kbps: None,
            generation: 9,
            fec: false,
            dtx: false,
        };
        let result = MicrophoneStreamResultMsg::enabled(config, MicrophoneStreamReason::Enabled);
        assert!(result.config.unwrap().is_valid_v1());
        assert!(MicrophoneStreamConfigMsg {
            codec: AudioCodec::Pcm,
            bitrate: AudioBitrateTierMsg::Off,
            pcm_bitrate_kbps: Some(768),
            ..config
        }
        .is_valid_v1());
        assert!(!MicrophoneStreamConfigMsg {
            codec: AudioCodec::Pcm,
            bitrate: AudioBitrateTierMsg::Kbps510,
            pcm_bitrate_kbps: Some(768),
            ..config
        }
        .is_valid_v1());
        assert_eq!(
            serde_json::from_value::<MicrophoneStreamResultMsg>(
                serde_json::to_value(&result).unwrap()
            )
            .unwrap(),
            result
        );
        let stop = MicrophoneStreamStopMsg::new(9, MicrophoneStreamReason::PermissionDenied);
        assert!(stop.is_valid());
        assert_eq!(
            serde_json::from_value::<MicrophoneStreamStopMsg>(serde_json::to_value(&stop).unwrap())
                .unwrap(),
            stop
        );
        assert!(
            !MicrophoneStreamStopMsg::new(0, MicrophoneStreamReason::CaptureFailure).is_valid()
        );
        assert!(!MicrophoneStreamStopMsg::new(9, MicrophoneStreamReason::Enabled).is_valid());
        let mut wrong_version =
            MicrophoneStreamStopMsg::new(9, MicrophoneStreamReason::CaptureFailure);
        wrong_version.protocol_version += 1;
        assert!(!wrong_version.is_valid());
        assert!(stop.is_valid_for(Some(9)));
        assert!(!stop.is_valid_for(Some(10)));
        assert!(!stop.is_valid_for(None));
        assert!(!wrong_version.is_valid_for(Some(9)));
    }

    #[test]
    fn a_pier_stops_the_deck_microphone_with_a_disabled_result_every_deck_parses() {
        // A Deck that predates `PierMicrophoneStop` parses the result with
        // the same struct and retires its capture on `enabled: false`; a
        // reason it did not know would fail that parse and end its session.
        for stop in [
            PierMicrophoneStop::Discontinuity,
            PierMicrophoneStop::Playout,
            PierMicrophoneStop::Helper,
            PierMicrophoneStop::LaneUnavailable,
        ] {
            let wire = serde_json::to_value(stop.deck_message()).unwrap();
            assert_eq!(wire["type"], MICROPHONE_STREAM_RESULT);
            assert_eq!(wire["enabled"], false);
            assert!(wire.get("config").is_none());
            let parsed = serde_json::from_value::<MicrophoneStreamResultMsg>(wire).unwrap();
            assert_eq!(parsed.reason, stop.deck_reason());
            assert!(matches!(
                parsed.reason,
                MicrophoneStreamReason::CaptureFailure | MicrophoneStreamReason::BackendUnavailable
            ));
        }
        assert_eq!(
            PierMicrophoneStop::Playout.deck_reason(),
            MicrophoneStreamReason::BackendUnavailable
        );
    }

    #[test]
    fn audio_v1_rejects_unbounded_or_non_fixed_capabilities() {
        let too_many = AudioOutputCapabilitiesMsg {
            protocol_version: AUDIO_PROTOCOL_VERSION,
            codecs: vec![AudioCodec::Pcm; MAX_AUDIO_CODECS + 1],
            sample_rate_hz: 48_000,
            channels: 2,
            frame_duration_ms: 20,
            fec: false,
            dtx: false,
        };
        assert!(!too_many.is_valid_v1());
        let too_many_json = serde_json::to_value(&too_many).unwrap();
        assert!(serde_json::from_value::<AudioOutputCapabilitiesMsg>(too_many_json).is_err());
        assert!(!AudioOutputCapabilitiesMsg {
            sample_rate_hz: 44_100,
            ..too_many
        }
        .is_valid_v1());
    }

    #[test]
    fn clipboard_v1_is_explicit_and_legacy_booleans_cannot_enable_it() {
        let legacy: ClientHelloMsg = serde_json::from_value(serde_json::json!({
            "type": "client_hello",
            "client_name": "legacy",
            "version": "3",
            "screen_width": 1,
            "screen_height": 1,
            "supports_h264": true,
            "supports_h265": false,
            "supports_av1": false,
            "supports_yuv444": false,
            "supports_audio": false,
            "supports_pen": false,
            "decoder_backend": "",
            "capture_mode": "mirror_all",
            "picked_monitor_id": -1,
            "picked_monitor_name": "",
            "clipboard_text_c2s": true,
            "clipboard_text_s2c": true,
            "clipboard_image_c2s": true,
            "clipboard_image_s2c": true,
            "device_capabilities": {}
        }))
        .unwrap();
        assert_eq!(legacy.clipboard_protocol_version, 0);
        assert!(legacy.clipboard_text_c2s);

        let policy = ClipboardPolicyMsg {
            protocol_version: CLIPBOARD_PROTOCOL_VERSION,
            direction: ClipboardDirectionMsg::Both,
            content: ClipboardContentMsg::All,
            max_bytes: 8 * 1024 * 1024,
        };
        assert!(policy.is_v1());
        let offer = ClipboardDataMsg::new(7, ClipboardContentKind::TextUtf8, 3, true);
        let json = serde_json::to_value(&offer).unwrap();
        assert_eq!(json["type"], CLIPBOARD_DATA);
        assert_eq!(
            serde_json::from_value::<ClipboardDataMsg>(json).unwrap(),
            offer
        );
    }

    #[test]
    fn legacy_auth_response_without_session_log_id_still_parses() {
        let response: AuthResponse = serde_json::from_str(
            r#"{"type":"auth_response","method":"pam","username":"artist","credential":"secret","screen_width":1920,"screen_height":1080}"#,
        )
        .unwrap();
        assert_eq!(response.session_log_id, None);
        assert_eq!(response.disclaimer_acceptance_sha256, None);
        assert_eq!(response.timezone, None);
        assert_eq!(response.multi_monitor_v1, None);
        assert!(!response.resume_requested);
        assert_eq!(response.resume_holder_nonce, None);
        assert_eq!(response.resume_grant, None);
        assert_eq!(response.cursor_preference, CursorMode::Local);
    }

    #[test]
    fn legacy_auth_json_is_unchanged_when_resume_is_off() {
        let legacy_response = r#"{"type":"auth_response","method":"pam","username":"artist","credential":"secret","screen_width":0,"screen_height":0,"monitors":[],"displays_mode":""}"#;
        let response = AuthResponse::pam("artist", "secret");
        assert_eq!(serde_json::to_string(&response).unwrap(), legacy_response);

        let legacy_result = r#"{"type":"auth_result","success":true,"message":"ok"}"#;
        let result: AuthResult = serde_json::from_str(legacy_result).unwrap();
        assert_eq!(result.resume_grant, None);
        assert_eq!(result.resume_window_secs, None);
        assert!(!result.resumed);
        assert_eq!(result.error_code, None);
        assert_eq!(serde_json::to_string(&result).unwrap(), legacy_result);
    }

    #[test]
    fn cursor_preference_defaults_local_and_matches_auth_and_hello() {
        let auth: AuthResponse = serde_json::from_str(
            r#"{"type":"auth_response","method":"none","username":"","credential":"","screen_width":0,"screen_height":0}"#,
        )
        .unwrap();
        let hello: ClientHelloMsg =
            serde_json::from_value(serde_json::to_value(ClientHelloMsg::default()).unwrap())
                .unwrap();
        assert_eq!(auth.cursor_preference, CursorMode::Local);
        assert_eq!(hello.cursor_preference, CursorMode::Local);

        let auth = AuthResponse::none().with_cursor_preference(CursorMode::Host);
        let hello = ClientHelloMsg::default().with_cursor_preference(CursorMode::Host);
        assert_eq!(auth.cursor_preference, hello.cursor_preference);
        assert_eq!(
            serde_json::to_value(auth).unwrap()["cursor_preference"],
            "host"
        );
    }

    #[test]
    fn cursor_image_capability_is_additive_and_omitted_when_false() {
        let auth: AuthResponse = serde_json::from_str(
            r#"{"type":"auth_response","method":"none","username":"","credential":"","screen_width":0,"screen_height":0}"#,
        )
        .unwrap();
        assert!(!auth.cursor_image_v1);
        let auth_json = serde_json::to_value(AuthResponse::none()).unwrap();
        assert!(auth_json.get("cursor_image_v1").is_none());
        let hello_json = serde_json::to_value(ClientHelloMsg::default()).unwrap();
        assert!(hello_json.get("cursor_image_v1").is_none());
        let result_json = serde_json::to_value(CursorModeResultMsg::default()).unwrap();
        assert!(result_json.get("cursor_images").is_none());

        let auth = AuthResponse::none().with_cursor_image_v1(true);
        let hello = ClientHelloMsg::default().with_cursor_image_v1(true);
        assert_eq!(
            serde_json::to_value(&auth).unwrap()["cursor_image_v1"],
            true
        );
        let hello: ClientHelloMsg =
            serde_json::from_value(serde_json::to_value(hello).unwrap()).unwrap();
        assert!(hello.cursor_image_v1);
        let result: CursorModeResultMsg = serde_json::from_str(
            r#"{"type":"cursor_mode_result","requested":"local","active":"local","accepted":true,"reason":"","cursor_images":true}"#,
        )
        .unwrap();
        assert!(result.cursor_images);
    }

    #[test]
    fn the_automatic_cursor_is_additive_and_older_peers_ignore_it() {
        // Nothing is sent unless asked, so older peers see the same bytes.
        for json in [
            serde_json::to_value(AuthResponse::none()).unwrap(),
            serde_json::to_value(ClientHelloMsg::default()).unwrap(),
        ] {
            assert!(json.get("cursor_automatic_v1").is_none());
        }
        let result_json = serde_json::to_value(CursorModeResultMsg::default()).unwrap();
        assert!(result_json.get("automatic").is_none());
        // An older Deck's request and an older Pier's result read as "not
        // automatic".
        let auth: AuthResponse = serde_json::from_str(
            r#"{"type":"auth_response","method":"none","username":"","credential":"","screen_width":0,"screen_height":0}"#,
        )
        .unwrap();
        assert!(!auth.cursor_automatic_v1);
        let old_pier: CursorModeResultMsg = serde_json::from_str(
            r#"{"type":"cursor_mode_result","requested":"local","active":"local","accepted":true,"reason":""}"#,
        )
        .unwrap();
        assert!(!old_pier.automatic && !old_pier.host_draws_pointer());
        // Round trip when asked.
        let auth: AuthResponse = serde_json::from_value(
            serde_json::to_value(AuthResponse::none().with_cursor_automatic_v1(true)).unwrap(),
        )
        .unwrap();
        let hello: ClientHelloMsg = serde_json::from_value(
            serde_json::to_value(ClientHelloMsg::default().with_cursor_automatic_v1(true)).unwrap(),
        )
        .unwrap();
        assert!(auth.cursor_automatic_v1 && hello.cursor_automatic_v1);
        // A 0.20.6 Deck reads a new Pier's result; a 0.20.6 Pier reads a new
        // Deck's request: unknown fields are ignored, never refused.
        #[derive(Deserialize)]
        #[allow(dead_code, reason = "the 0.20.6 shape, read only")]
        struct ResultBefore {
            requested: CursorMode,
            active: CursorMode,
            accepted: bool,
            #[serde(default)]
            cursor_images: bool,
        }
        let automatic = CursorModeResultMsg {
            active: CursorMode::Host,
            accepted: true,
            automatic: true,
            ..CursorModeResultMsg::default()
        };
        let before: ResultBefore =
            serde_json::from_value(serde_json::to_value(&automatic).unwrap()).unwrap();
        assert_eq!(before.active, CursorMode::Host);
        let mut future =
            serde_json::to_value(AuthResponse::none().with_cursor_automatic_v1(true)).unwrap();
        future["a_future_cursor_field"] = serde_json::json!(true);
        assert!(serde_json::from_value::<AuthResponse>(future).is_ok());
    }

    #[test]
    fn the_client_hides_its_pointer_only_when_the_host_draws_it() {
        let result = |requested, active, accepted, automatic| CursorModeResultMsg {
            requested,
            active,
            accepted,
            automatic,
            ..CursorModeResultMsg::default()
        };
        use CursorMode::{Host, Local};
        // Active Host is in the pixels: an accepted Host request, the
        // automatic fallback, and a Linux Wayland desktop embedded in Host
        // mode answering a Local request.
        assert!(result(Host, Host, true, false).host_draws_pointer());
        assert!(result(Local, Host, true, true).host_draws_pointer());
        assert!(result(Host, Host, true, true).host_draws_pointer());
        assert!(result(Local, Host, false, false).host_draws_pointer());
        // Active Local is the client's: the automatic cursor with images,
        // and a refused Host request.
        assert!(!result(Local, Local, true, true).host_draws_pointer());
        assert!(!result(Host, Local, true, true).host_draws_pointer());
        assert!(!result(Host, Local, false, false).host_draws_pointer());
    }

    #[test]
    fn cursor_position_capability_is_additive_and_omitted_when_false() {
        for json in [
            serde_json::to_value(AuthResponse::none()).unwrap(),
            serde_json::to_value(ClientHelloMsg::default()).unwrap(),
        ] {
            assert!(json.get("cursor_position_v1").is_none());
        }
        let result_json = serde_json::to_value(CursorModeResultMsg::default()).unwrap();
        assert!(result_json.get("cursor_positions").is_none());

        let auth: AuthResponse = serde_json::from_value(
            serde_json::to_value(AuthResponse::none().with_cursor_position_v1(true)).unwrap(),
        )
        .unwrap();
        let hello: ClientHelloMsg = serde_json::from_value(
            serde_json::to_value(ClientHelloMsg::default().with_cursor_position_v1(true)).unwrap(),
        )
        .unwrap();
        assert!(auth.cursor_position_v1 && hello.cursor_position_v1);
        assert!(!auth.cursor_image_v1 && !hello.cursor_image_v1);
        let result: CursorModeResultMsg = serde_json::from_str(
            r#"{"type":"cursor_mode_result","requested":"local","active":"local","accepted":true,"reason":"","cursor_positions":true}"#,
        )
        .unwrap();
        assert!(result.cursor_positions && !result.cursor_images);
    }

    #[test]
    fn resume_advertisement_opt_in_and_attempt_round_trip() {
        let request: AuthRequest = serde_json::from_str(
            r#"{"type":"auth_request","auth_methods":["pam"],"challenge":"","salt":"","auth_mode":null}"#,
        )
        .unwrap();
        assert!(!request.supports_resume());
        let request = request.with_resume_support(true);
        assert!(request.supports_resume());
        assert_eq!(
            request
                .auth_methods
                .iter()
                .filter(|method| method.as_str() == AUTH_METHOD_RESUME)
                .count(),
            1
        );
        assert!(!request.with_resume_support(false).supports_resume());

        let opt_in = AuthResponse::pam("artist", "secret").with_resume_requested("holder-nonce");
        let opt_in: AuthResponse =
            serde_json::from_value(serde_json::to_value(opt_in).unwrap()).unwrap();
        assert!(opt_in.resume_requested);
        assert_eq!(opt_in.resume_holder_nonce.as_deref(), Some("holder-nonce"));
        assert_eq!(opt_in.resume_grant, None);

        let attempt = AuthResponse::resume("holder-nonce", "opaque-sensitive-grant");
        assert_eq!(attempt.method, AUTH_METHOD_RESUME);
        assert!(attempt.username.is_empty());
        assert!(attempt.credential.is_empty());
        assert!(!attempt.resume_requested);
        assert_eq!(
            serde_json::from_value::<AuthResponse>(serde_json::to_value(&attempt).unwrap())
                .unwrap(),
            attempt
        );
    }

    #[test]
    fn a_session_setup_failure_is_distinct_and_absent_by_default() {
        let legacy: AuthResult = serde_json::from_str(
            r#"{"type":"auth_result","success":false,"message":"Invalid credentials"}"#,
        )
        .unwrap();
        assert!(!legacy.session_setup_failed);
        let setup = AuthResult::session_setup_refused("capenc READY failed");
        assert!(!setup.success);
        assert!(setup.resume_grant.is_none());
        let json = serde_json::to_value(&setup).unwrap();
        assert_eq!(json["session_setup_failed"], true);
        assert_eq!(serde_json::from_value::<AuthResult>(json).unwrap(), setup);
        let refusal = AuthResult {
            session_setup_failed: false,
            status_token: None,
            ..setup
        };
        assert!(serde_json::to_value(&refusal)
            .unwrap()
            .get("session_setup_failed")
            .is_none());
    }

    #[test]
    fn resume_result_round_trips_and_debug_redacts_grants() {
        let result = AuthResult {
            msg_type: AUTH_RESULT.to_owned(),
            success: true,
            message: "resumed".to_owned(),
            resume_grant: Some("opaque-sensitive-grant".to_owned()),
            resume_window_secs: Some(1_200),
            resumed: true,
            error_code: None,
            session_setup_failed: false,
            status_token: None,
        };
        assert_eq!(
            serde_json::from_value::<AuthResult>(serde_json::to_value(&result).unwrap()).unwrap(),
            result
        );
        let debug = format!("{result:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("opaque-sensitive-grant"));

        let attempt = AuthResponse::resume("holder-sensitive", "grant-sensitive");
        let debug = format!("{attempt:?}");
        assert!(!debug.contains("holder-sensitive"));
        assert!(!debug.contains("grant-sensitive"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn resume_error_codes_have_exact_stable_wire_values() {
        for (code, wire) in [
            (ResumeErrorCode::Unsupported, "\"unsupported\""),
            (ResumeErrorCode::Expired, "\"expired\""),
            (ResumeErrorCode::Replayed, "\"replayed\""),
            (
                ResumeErrorCode::NativeIdentityChanged,
                "\"native_identity_changed\"",
            ),
            (ResumeErrorCode::TopologyChanged, "\"topology_changed\""),
            (ResumeErrorCode::SessionGone, "\"session_gone\""),
            (ResumeErrorCode::InternalFailure, "\"internal_failure\""),
        ] {
            assert_eq!(serde_json::to_string(&code).unwrap(), wire);
            assert_eq!(serde_json::from_str::<ResumeErrorCode>(wire).unwrap(), code);
        }
    }

    #[test]
    fn legacy_consumers_ignore_all_resume_additions() {
        #[derive(Deserialize)]
        struct LegacyAuthResult {
            #[serde(rename = "type")]
            msg_type: String,
            success: bool,
        }

        let legacy: LegacyAuthResult = serde_json::from_str(
            r#"{"type":"auth_result","success":false,"resume_grant":"opaque","resume_window_secs":1200,"resumed":false,"error_code":"expired"}"#,
        )
        .unwrap();
        assert_eq!(legacy.msg_type, AUTH_RESULT);
        assert!(!legacy.success);
    }

    #[test]
    fn disclaimer_auth_fields_are_additive_and_feature_off_json_is_unchanged() {
        let legacy_request = r#"{"type":"auth_request","auth_methods":["pam"],"challenge":"c","salt":"s","auth_mode":"pam"}"#;
        let request: AuthRequest = serde_json::from_str(legacy_request).unwrap();
        assert_eq!(request.disclaimer, None);
        assert_eq!(request.multi_monitor_v1_offer(), None);
        assert_eq!(serde_json::to_string(&request).unwrap(), legacy_request);

        let legacy_response = AuthResponse::pam("artist", "secret");
        let json = serde_json::to_value(&legacy_response).unwrap();
        assert!(!json
            .as_object()
            .unwrap()
            .contains_key("disclaimer_acceptance_sha256"));

        let request = AuthRequest {
            disclaimer: Some("Exact text\n".to_owned()),
            ..request
        };
        let request_json = serde_json::to_value(&request).unwrap();
        assert_eq!(request_json["disclaimer"], "Exact text\n");
        assert!(!request_json
            .as_object()
            .unwrap()
            .contains_key("sign_in_disclaimer"));

        let held = AuthRequest {
            disclaimer: None,
            sign_in_disclaimer: Some("Exact text\n".to_owned()),
            ..request
        };
        let held_json = serde_json::to_value(&held).unwrap();
        assert_eq!(held_json["sign_in_disclaimer"], "Exact text\n");
        assert!(!held_json.as_object().unwrap().contains_key("disclaimer"));
        assert_eq!(
            serde_json::from_value::<AuthRequest>(held_json).unwrap(),
            held
        );

        let mut response = legacy_response;
        response.disclaimer_acceptance_sha256 = Some("ab".repeat(32));
        let response: AuthResponse =
            serde_json::from_value(serde_json::to_value(response).unwrap()).unwrap();
        assert_eq!(
            response.disclaimer_acceptance_sha256.as_deref(),
            Some(&*"ab".repeat(32))
        );
    }

    #[test]
    fn legacy_request_consumer_ignores_disclaimer_field() {
        #[derive(Deserialize)]
        struct LegacyAuthRequest {
            #[serde(rename = "type")]
            msg_type: String,
        }

        let legacy: LegacyAuthRequest =
            serde_json::from_str(r#"{"type":"auth_request","disclaimer":"Exact text"}"#).unwrap();
        assert_eq!(legacy.msg_type, AUTH_REQUEST);
    }

    #[test]
    fn auth_request_multi_monitor_v1_offer_is_additive_and_legacy_shape_still_parses() {
        let legacy_request = r#"{"type":"auth_request","auth_methods":["pam"],"challenge":"c","salt":"s","auth_mode":"pam"}"#;
        let request: AuthRequest = serde_json::from_str(legacy_request).unwrap();
        assert_eq!(request.multi_monitor_v1_offer(), None);
        assert_eq!(
            request.required_multi_monitor_v1_offer(),
            Err(AuthRequestMultiMonitorOfferError::Missing)
        );
        assert_eq!(serde_json::to_string(&request).unwrap(), legacy_request);

        let offer = AuthMultiMonitorOfferMsg::new(
            4,
            vec![
                RotationMsg::Degrees0,
                RotationMsg::Degrees90,
                RotationMsg::Degrees180,
                RotationMsg::Degrees270,
            ],
            vec![
                MultiMonitorCarrierMsg::MuxedReliableStream,
                MultiMonitorCarrierMsg::PerMonitorReliableStream,
            ],
        )
        .expect("offer");
        let offered = serde_json::from_str::<AuthRequest>(legacy_request)
            .unwrap()
            .with_multi_monitor_v1_offer(offer.clone())
            .expect("offer");
        let json = serde_json::to_value(&offered).unwrap();
        assert_eq!(json["multi_monitor_v1"]["max_monitors"], 4);
        assert_eq!(
            json["multi_monitor_v1"]["supported_rotations"][1],
            "degrees90"
        );
        assert_eq!(
            json["multi_monitor_v1"]["carriers"][1],
            "per_monitor_reliable_stream"
        );

        let round_trip: AuthRequest = serde_json::from_value(json).unwrap();
        assert_eq!(round_trip.multi_monitor_v1_offer(), Some(&offer));
        assert_eq!(
            round_trip
                .required_multi_monitor_v1_offer()
                .expect("validated offer")
                .max_monitors(),
            4
        );
    }

    #[test]
    fn session_log_id_is_additive_on_auth_and_client_hello() {
        let sid = "01234567-89ab-4def-8123-456789abcdef".to_string();
        let mut auth = AuthResponse::pam("artist", "secret");
        auth.session_log_id = Some(sid.clone());
        let auth: AuthResponse =
            serde_json::from_value(serde_json::to_value(auth).unwrap()).unwrap();
        assert_eq!(auth.session_log_id.as_deref(), Some(sid.as_str()));

        let hello = ClientHelloMsg {
            session_log_id: Some(sid.clone()),
            ..ClientHelloMsg::default()
        };
        let hello: ClientHelloMsg =
            serde_json::from_value(serde_json::to_value(hello).unwrap()).unwrap();
        assert_eq!(hello.session_log_id.as_deref(), Some(sid.as_str()));
    }

    #[test]
    fn timezone_is_additive_on_auth_and_client_hello() {
        let auth = AuthResponse::pam("artist", "secret").with_timezone("Europe/Oslo");
        let auth: AuthResponse =
            serde_json::from_value(serde_json::to_value(auth).unwrap()).unwrap();
        assert_eq!(auth.timezone.as_deref(), Some("Europe/Oslo"));

        let hello = ClientHelloMsg::default().with_timezone("Europe/Oslo");
        let hello: ClientHelloMsg =
            serde_json::from_value(serde_json::to_value(hello).unwrap()).unwrap();
        assert_eq!(hello.timezone.as_deref(), Some("Europe/Oslo"));
    }

    #[test]
    fn absent_timezone_is_omitted_and_old_client_hello_parses() {
        let auth_json = serde_json::to_value(AuthResponse::none()).unwrap();
        assert!(!auth_json.as_object().unwrap().contains_key("timezone"));

        let hello_json = serde_json::to_value(ClientHelloMsg::default()).unwrap();
        assert!(!hello_json.as_object().unwrap().contains_key("timezone"));
        let hello: ClientHelloMsg = serde_json::from_value(hello_json).unwrap();
        assert_eq!(hello.timezone, None);
    }

    #[test]
    fn legacy_consumers_ignore_timezone_fields() {
        #[derive(Deserialize)]
        struct LegacyMessage {
            #[serde(rename = "type")]
            msg_type: String,
        }

        let auth: LegacyMessage =
            serde_json::from_str(r#"{"type":"auth_response","timezone":"Europe/Oslo"}"#).unwrap();
        assert_eq!(auth.msg_type, AUTH_RESPONSE);

        let hello: LegacyMessage =
            serde_json::from_str(r#"{"type":"client_hello","timezone":"Europe/Oslo"}"#).unwrap();
        assert_eq!(hello.msg_type, CLIENT_HELLO);
    }

    #[test]
    fn no_auth_metadata_response_has_no_credential() {
        let response = AuthResponse::none();
        assert_eq!(response.method, "none");
        assert!(response.username.is_empty());
        assert!(response.credential.is_empty());
    }

    #[test]
    fn parses_server_hello_with_python_defaults() {
        let hello: ServerHelloMsg = serde_json::from_str(
            r#"{"type":"server_hello","server_name":"Linux Host","codec":"h264"}"#,
        )
        .unwrap();
        assert_eq!(hello.msg_type, SERVER_HELLO);
        assert_eq!(hello.screen_width, 1920);
        assert!(hello.supports_h264);
        assert!(hello.os_user.is_empty());
        assert!(hello.session_id.is_empty());
        assert!(hello.session_type.is_empty());
        assert!(hello.desktop.is_empty());
        assert_eq!(hello.input_protocol_version, 0);
        assert_eq!(hello.input_capabilities, InputCapabilitiesMsg::default());
    }

    #[test]
    fn server_hello_session_identity_is_additive_v3_wire_data() {
        let hello: ServerHelloMsg = serde_json::from_str(
            r#"{
                "type":"server_hello",
                "os_user":"artist",
                "session_id":"c17",
                "session_type":"x11",
                "desktop":"gnome-classic"
            }"#,
        )
        .unwrap();
        let json = serde_json::to_value(&hello).unwrap();
        assert_eq!(json["os_user"], "artist");
        assert_eq!(json["session_id"], "c17");
        assert_eq!(json["session_type"], "x11");
        assert_eq!(json["desktop"], "gnome-classic");
    }

    #[test]
    fn host_platform_comes_from_platform_then_session_type_then_product() {
        let hello = |json: &str| -> ServerHelloMsg { serde_json::from_str(json).unwrap() };
        let with_product = |product: &str| {
            hello(r#"{"type":"server_hello"}"#)
                .with_build_identity(BuildIdentityMsg::development(product, "0.17.0"))
        };
        assert_eq!(
            hello(r#"{"type":"server_hello","platform":"windows"}"#).host_platform(),
            HostPlatform::Windows
        );
        assert_eq!(
            hello(r#"{"type":"server_hello","session_type":"aqua"}"#).host_platform(),
            HostPlatform::MacOs
        );
        assert_eq!(
            hello(r#"{"type":"server_hello","session_type":"wayland"}"#).host_platform(),
            HostPlatform::Linux
        );
        // A 0.17.0 Windows Pier: empty session_type, product only.
        assert_eq!(
            with_product("arcen-pier-windows").host_platform(),
            HostPlatform::Windows
        );
        assert_eq!(
            with_product("arcen-pier-linux").host_platform(),
            HostPlatform::Linux
        );
        // An unknown token falls through to what else the hello says.
        let mut future = with_product("arcen-pier-macos");
        future.platform = Some("plan9".to_owned());
        assert_eq!(future.host_platform(), HostPlatform::MacOs);
        assert!(future.host_is_macos());
        assert_eq!(
            hello(r#"{"type":"server_hello"}"#).host_platform(),
            HostPlatform::Unknown
        );
    }

    #[test]
    fn platform_and_extended_keys_are_absent_from_a_legacy_hello() {
        let legacy = serde_json::to_value(
            serde_json::from_str::<ServerHelloMsg>(r#"{"type":"server_hello"}"#).unwrap(),
        )
        .unwrap();
        assert!(legacy.get("platform").is_none());
        assert_eq!(legacy["input_capabilities"]["extended_keys"], "unknown");
        let hello: ServerHelloMsg = serde_json::from_str(
            r#"{"type":"server_hello","platform":"windows",
                "input_capabilities":{"extended_keys":"available"}}"#,
        )
        .unwrap();
        assert!(supports_extended_keys_v1(hello.input_capabilities));
        assert!(!supports_meta_pointer_mask_v1(hello.input_capabilities));
        assert_eq!(serde_json::to_value(&hello).unwrap()["platform"], "windows");
    }

    #[test]
    fn lock_states_are_absent_until_a_host_states_them() {
        let legacy: ServerHelloMsg = serde_json::from_str(r#"{"type":"server_hello"}"#).unwrap();
        assert!(!supports_lock_states_v1(legacy.input_capabilities));
        let value = serde_json::to_value(&legacy).unwrap();
        assert!(value["input_capabilities"].get("lock_states").is_none());
        let hello: ServerHelloMsg = serde_json::from_str(
            r#"{"type":"server_hello","input_capabilities":{"lock_states":"available"}}"#,
        )
        .unwrap();
        assert!(supports_lock_states_v1(hello.input_capabilities));
        assert_eq!(
            serde_json::to_value(&hello).unwrap()["input_capabilities"]["lock_states"],
            "available"
        );
    }

    #[test]
    fn pc_keys_are_absent_until_a_host_states_them() {
        let legacy = serde_json::to_value(
            serde_json::from_str::<ServerHelloMsg>(r#"{"type":"server_hello"}"#).unwrap(),
        )
        .unwrap();
        assert!(legacy["input_capabilities"].get("pc_keys").is_none());
        let hello: ServerHelloMsg = serde_json::from_str(
            r#"{"type":"server_hello","input_capabilities":{"pc_keys":
                {"menu":"available","print_screen":"unavailable","last_function_key":20}}}"#,
        )
        .unwrap();
        let keys = hello.input_capabilities.pc_keys;
        assert_eq!(keys.menu, InputCapabilityAvailability::Available);
        assert_eq!(keys.print_screen, InputCapabilityAvailability::Unavailable);
        assert_eq!(keys.insert, InputCapabilityAvailability::Unknown);
        assert_eq!(keys.last_function_key, 20);
        let json = serde_json::to_value(&hello).unwrap();
        assert_eq!(
            json["input_capabilities"]["pc_keys"]["last_function_key"],
            20
        );
    }

    #[test]
    fn auth_response_uses_type_key() {
        let msg = AuthResponse::pam("artist", "secret");
        let json = serde_json::to_value(msg).unwrap();
        assert_eq!(json.get("type").unwrap(), AUTH_RESPONSE);
        assert_eq!(json.get("method").unwrap(), "pam");
    }

    fn auth_response_with_monitors(count: u32) -> serde_json::Value {
        let mut response = AuthResponse::pam("artist", "secret");
        response.monitors = (0..count)
            .map(|id| ClientMonitor {
                id,
                width_px: 1920,
                height_px: 1080,
                is_primary: id == 0,
                ..ClientMonitor::default()
            })
            .collect();
        serde_json::to_value(&response).unwrap()
    }

    #[test]
    fn a_sign_in_naming_more_monitors_than_any_deck_has_is_malformed() {
        let sixteen = auth_response_with_monitors(16);
        let read: AuthResponse = serde_json::from_value(sixteen).unwrap();
        assert_eq!(read.monitors.len(), MAX_AUTH_RESPONSE_MONITORS);
        assert!(serde_json::from_value::<AuthResponse>(auth_response_with_monitors(17)).is_err());
        let text = auth_response_with_monitors(100_000).to_string();
        assert!(serde_json::from_str::<AuthResponse>(&text).is_err());
    }

    #[test]
    fn display_refresh_keeps_sixteen_entries_and_skips_the_rest_unread() {
        let mut json = serde_json::to_value(AuthResponse::pam("artist", "secret")).unwrap();
        let mut displays: Vec<serde_json::Value> = (0..20)
            .map(|id| serde_json::json!({ "id": id, "refresh_hz": 60 }))
            .collect();
        // Past the sixteenth, entries are skipped without being read as one.
        displays.push(serde_json::json!("not a display"));
        json["display_refresh_v1"] = serde_json::json!({ "displays": displays });
        let read: AuthResponse = serde_json::from_value(json).unwrap();
        let refresh = read.display_refresh_v1.as_ref().unwrap();
        assert_eq!(refresh.displays.len(), MAX_DECK_DISPLAY_REFRESH_ENTRIES);
        assert_eq!(refresh.refresh_of(15), Some(60));
        assert_eq!(refresh.refresh_of(16), None);
    }

    #[test]
    fn an_unreadable_sign_in_answer_is_told_from_another_message_by_its_type_only() {
        assert!(auth_response_is_another_message(
            r#"{"type":"client_hello","credential":"hunter2"}"#
        ));
        assert!(!auth_response_is_another_message(
            r#"{"type":"auth_response","credential":"hunter2","monitors":7}"#
        ));
        assert!(!auth_response_is_another_message(
            r#"{"credential":"hunter2"}"#
        ));
        assert!(!auth_response_is_another_message("hunter2 is not json"));
        assert!(!auth_response_is_another_message(r#"{"type":7}"#));
        // An answer refused for naming too many displays is malformed, not
        // another message.
        assert!(!auth_response_is_another_message(
            &auth_response_with_monitors(17).to_string()
        ));
    }

    #[test]
    fn a_rejected_records_loggable_form_never_quotes_what_the_peer_sent() {
        for hostile in [
            r#"{"type":"auth_response","method":"pam","username":"artist","credential":"hunter2","screen_width":"hunter2-width","screen_height":1080}"#,
            r#"{"type":"auth_response","method":"pam","username":"artist","credential":"pw","screen_width":1920,"screen_height":1080,"cursor_preference":"hunter2-cursor"}"#,
            r#"{"type":"auth_response","monitors":"hunter2-monitors"}"#,
        ] {
            let error = serde_json::from_str::<AuthResponse>(hostile).unwrap_err();
            assert!(
                error.to_string().contains("hunter2"),
                "serde's own message quotes the value: {error}"
            );
            let rejected = RejectedRecord::of(&error);
            let logged = rejected.to_string();
            assert!(!logged.contains("hunter2"), "{logged}");
            assert_eq!(rejected.class, "data", "{logged}");
            assert_eq!(
                (rejected.line, rejected.column),
                (error.line(), error.column())
            );
        }
        let syntax =
            serde_json::from_str::<AuthResponse>(r#"{"credential":"hunter2""#).unwrap_err();
        assert_eq!(RejectedRecord::of(&syntax).class, "eof");
    }

    #[test]
    fn an_unknown_display_mode_is_refused_without_repeating_it() {
        let mut response = AuthResponse::pam("artist", "secret");
        for (text, mode) in [
            ("", DisplaysMode::SinglePrimary),
            ("single_primary", DisplaysMode::SinglePrimary),
            ("windowed", DisplaysMode::Windowed),
            ("match_layout", DisplaysMode::MatchLayout),
            ("pick", DisplaysMode::Pick),
        ] {
            response.displays_mode = text.to_owned();
            assert_eq!(response.requested_displays_mode(), Ok(mode));
        }
        response.displays_mode = format!("\"{}", "x".repeat(900_000));
        let unknown = response.requested_displays_mode().unwrap_err();
        assert_eq!(unknown.len, 900_001);
        assert_eq!(
            unknown.to_string(),
            "display mode is not supported by this host"
        );
        assert_eq!(
            DisplaysMode::Pick.unsupported(),
            "display mode \"pick\" is not supported by this host"
        );
    }

    #[test]
    fn auth_response_wipes_its_secrets_and_does_so_on_drop() {
        fn zeroized_on_drop<T: zeroize::ZeroizeOnDrop>() {}
        zeroized_on_drop::<AuthResponse>();

        let mut msg = AuthResponse::pam("artist", "dummy-password");
        msg.resume_holder_nonce = Some("nonce".to_string());
        msg.resume_grant = Some("grant".to_string());
        msg.wipe_secrets();
        assert!(msg.credential.is_empty());
        assert_eq!(msg.resume_holder_nonce, None);
        assert_eq!(msg.resume_grant, None);
        assert_eq!(msg.username, "artist");
    }

    #[test]
    fn auth_response_debug_redacts_credential() {
        let msg = AuthResponse::pam("artist", "dummy-password").with_timezone("Europe/Oslo");
        let debug = format!("{msg:?}");
        assert!(debug.contains("<redacted>"));
        assert!(debug.contains("Europe/Oslo"));
        assert!(!debug.contains("dummy-password"));
    }

    #[test]
    fn client_hello_and_auth_response_report_the_same_primary_size() {
        // Regression: the host re-reads screen size from BOTH the auth response
        // and the (later) client_hello. Before the fix, client_hello sent a
        // hardcoded 1920x1080 that clobbered the honest auth-response value on
        // the host. Both builders must agree on the real primary size.
        let monitors = vec![
            ClientMonitor {
                id: 1,
                x: 0,
                y: 0,
                width_px: 3600,
                height_px: 2338,
                scale: 2.0,
                refresh_hz: 120,
                is_primary: true,
                name: "Built-in Display".to_string(),
                width_mm: 301.8,
                height_mm: 196.0,
                vendor: 0x610,
                model: 0xa05e,
                serial: 0xfd626d62,
                edid: String::new(),
                color: None,
                rotation_degrees: 0,
            },
            ClientMonitor {
                id: 2,
                x: 3600,
                y: 0,
                width_px: 2560,
                height_px: 1440,
                scale: 1.0,
                refresh_hz: 60,
                is_primary: false,
                name: "Display 2".to_string(),
                ..Default::default()
            },
        ];
        let hello = ClientHelloMsg::default().with_display_size(&monitors);
        assert_eq!(hello.screen_width, 3600);
        assert_eq!(hello.screen_height, 2338);

        let auth = AuthResponse::password("artist", "x").with_displays(monitors, "match_layout");
        assert_eq!(hello.screen_width, auth.screen_width);
        assert_eq!(hello.screen_height, auth.screen_height);
    }

    #[test]
    fn client_hello_display_size_keeps_default_when_no_monitors() {
        let hello = ClientHelloMsg::default().with_display_size(&[]);
        assert_eq!(hello.screen_width, 1920);
        assert_eq!(hello.screen_height, 1080);
    }

    #[test]
    fn parses_health_stats_with_input_counters() {
        let stats: HealthStatsMsg = serde_json::from_str(
            r#"{
                "type":"health_stats",
                "fps_actual":59.8,
                "input_events":12,
                "last_input_sequence":44,
                "last_input_type":"mouse_move"
            }"#,
        )
        .unwrap();
        assert_eq!(stats.msg_type, HEALTH_STATS);
        assert_eq!(stats.fps_actual, 59.8);
        assert_eq!(stats.input_events, 12);
        assert_eq!(stats.last_input_sequence, 44);
        assert_eq!(stats.last_input_type, "mouse_move");
        assert_eq!(stats.codec, "h264");
        assert_eq!(stats.chroma, "yuv444");
    }

    #[test]
    fn key_event_parses_legacy_boolean_lock_payload() {
        let msg: KeyEventMsg = serde_json::from_str(
            r#"{
                "type":"key_event",
                "scan_code":65,
                "pressed":true,
                "caps_lock_on":false,
                "num_lock_on":true,
                "scroll_lock_on":false,
                "server_x":-1,
                "server_y":-1,
                "sequence":7,
                "timestamp_ns":9,
                "coalescable":false
            }"#,
        )
        .unwrap();
        assert_eq!(msg.scan_code, 65);
        assert_eq!(msg.modifiers, 0);
        assert_eq!(msg.caps_lock_on, Some(false));
        assert_eq!(msg.num_lock_on, Some(true));
        assert_eq!(msg.scroll_lock_on, Some(false));
    }

    #[test]
    fn key_event_missing_lock_state_is_unknown_and_omitted() {
        let msg: KeyEventMsg = serde_json::from_str(
            r#"{
                "type":"key_event",
                "scan_code":65,
                "pressed":true,
                "server_x":-1,
                "server_y":-1,
                "sequence":7,
                "timestamp_ns":9,
                "coalescable":false
            }"#,
        )
        .unwrap();
        assert_eq!(msg.modifiers, 0);
        assert_eq!(msg.caps_lock_on, None);
        assert_eq!(msg.num_lock_on, None);
        assert_eq!(msg.scroll_lock_on, None);

        let json = serde_json::to_value(msg).unwrap();
        assert!(!json.as_object().unwrap().contains_key("caps_lock_on"));
        assert!(!json.as_object().unwrap().contains_key("num_lock_on"));
        assert!(!json.as_object().unwrap().contains_key("scroll_lock_on"));
    }

    #[test]
    fn mouse_move_parses_legacy_json_with_python_defaults() {
        let msg: MouseMoveMsg =
            serde_json::from_str(r#"{"type":"mouse_move","x":0.25,"y":0.75}"#).unwrap();
        assert_eq!(
            msg,
            MouseMoveMsg {
                x: 0.25,
                y: 0.75,
                ..MouseMoveMsg::default()
            }
        );
        assert_eq!(msg.server_x, -1);
        assert_eq!(msg.server_y, -1);
        assert_eq!(msg.sequence, 0);
        assert_eq!(msg.timestamp_ns, 0);
        assert!(msg.coalescable);
    }

    #[test]
    fn mouse_button_parses_legacy_json_with_python_defaults() {
        let msg: MouseButtonMsg = serde_json::from_str(
            r#"{"type":"mouse_button","x":0.25,"y":0.75,"button":3,"pressed":true}"#,
        )
        .unwrap();
        assert_eq!(
            msg,
            MouseButtonMsg {
                x: 0.25,
                y: 0.75,
                button: 3,
                pressed: true,
                ..MouseButtonMsg::default()
            }
        );
        assert_eq!(msg.server_x, -1);
        assert_eq!(msg.server_y, -1);
        assert_eq!(msg.sequence, 0);
        assert_eq!(msg.timestamp_ns, 0);
        assert!(!msg.coalescable);
        assert_eq!(msg.motion_mode, PointerMotionMode::Absolute);
    }

    #[test]
    fn relative_motion_has_stable_input_v2_json() {
        let msg = MouseMoveRelativeMsg {
            dx: -17,
            dy: 9,
            sequence: 22,
            timestamp_ns: 44,
            ..MouseMoveRelativeMsg::default()
        };
        assert_eq!(
            serde_json::to_string(&msg).unwrap(),
            r#"{"type":"mouse_move_relative","dx":-17,"dy":9,"sequence":22,"timestamp_ns":44,"coalescable":true}"#
        );
        assert_eq!(
            serde_json::from_str::<MouseMoveRelativeMsg>(
                r#"{"type":"mouse_move_relative","dx":1,"unknown":true}"#
            )
            .unwrap(),
            MouseMoveRelativeMsg {
                dx: 1,
                ..MouseMoveRelativeMsg::default()
            }
        );
        assert_eq!(INPUT_PROTOCOL_VERSION, 5);
        // Bumped to 4 when the video header gained bit depth, colour range and
        // matrix coefficients in its flags byte; to 5 when the session moved
        // onto isolated QUIC lanes (ADR 0014).
        assert_eq!(crate::wire::PROTOCOL_VERSION, 5);
    }

    #[test]
    fn relative_edge_and_scroll_emit_motion_mode_while_absolute_stays_legacy() {
        let absolute = serde_json::to_value(MouseButtonMsg::default()).unwrap();
        assert!(!absolute.as_object().unwrap().contains_key("motion_mode"));

        let relative = MouseScrollMsg {
            motion_mode: PointerMotionMode::Relative,
            ..MouseScrollMsg::default()
        };
        assert_eq!(
            serde_json::to_value(relative).unwrap()["motion_mode"],
            "relative"
        );
    }

    #[test]
    fn typed_input_capabilities_default_unknown_and_round_trip() {
        let old: InputCapabilitiesMsg = serde_json::from_str("{}").unwrap();
        assert_eq!(old.absolute_pointer, InputCapabilityAvailability::Unknown);
        assert_eq!(old.relative_pointer, InputCapabilityAvailability::Unknown);
        assert_eq!(old.host_cursor, InputCapabilityAvailability::Unknown);
        assert_eq!(old.region_input, InputCapabilityAvailability::Unknown);
        assert_eq!(old.pen, InputCapabilityAvailability::Unknown);
        assert_eq!(old.pen_pressure, InputCapabilityAvailability::Unknown);
        assert_eq!(old.pen_tilt, InputCapabilityAvailability::Unknown);
        assert_eq!(old.pen_rotation, InputCapabilityAvailability::Unknown);
        assert_eq!(old.pen_eraser, InputCapabilityAvailability::Unknown);
        assert_eq!(old.pen_proximity, InputCapabilityAvailability::Unknown);
        assert_eq!(old.gesture_routes.magnify, GestureRouteMsg::Unknown);
        assert_eq!(old.pixel_scroll, GestureRouteMsg::Unknown);
        assert!(!old.mouse_buttons.accepts(1));

        let hello = ClientHelloMsg {
            input_capabilities: InputCapabilitiesMsg {
                absolute_pointer: InputCapabilityAvailability::Available,
                relative_pointer: InputCapabilityAvailability::Available,
                host_cursor: InputCapabilityAvailability::Unavailable,
                ..InputCapabilitiesMsg::default()
            },
            ..ClientHelloMsg::default()
        };
        assert_eq!(
            serde_json::from_value::<ClientHelloMsg>(serde_json::to_value(&hello).unwrap())
                .unwrap(),
            hello
        );
    }

    #[test]
    fn input_v5_refuses_old_or_new_peers_and_names_the_required_revision() {
        assert!(require_current_input_protocol(INPUT_PROTOCOL_VERSION).is_ok());
        for received in [0, 3, 4, 6] {
            let refusal = require_current_input_protocol(received).unwrap_err();
            assert_eq!(refusal.received, received);
            assert!(refusal.to_string().contains("requires v5"));
        }
        assert!(serde_json::from_str::<ScrollUnitMsg>(r#""point""#).is_err());
        assert_eq!(
            serde_json::to_string(&ScrollUnitMsg::Wheel).unwrap(),
            r#""wheel""#
        );
        assert_eq!(
            serde_json::to_string(&ScrollUnitMsg::Pixel).unwrap(),
            r#""pixel""#
        );
    }

    #[test]
    fn gesture_route_and_all_five_buttons_are_independent_truth() {
        let facts = InputCapabilitiesMsg {
            gesture_routes: GestureRoutesMsg {
                magnify: GestureRouteMsg::Emulated,
                rotate: GestureRouteMsg::Refused,
                smart_zoom: GestureRouteMsg::Refused,
                swipe: GestureRouteMsg::Native,
            },
            mouse_buttons: MouseButtonsMsg {
                left: InputCapabilityAvailability::Available,
                middle: InputCapabilityAvailability::Available,
                right: InputCapabilityAvailability::Available,
                back: InputCapabilityAvailability::Available,
                forward: InputCapabilityAvailability::Available,
            },
            ..InputCapabilitiesMsg::default()
        };
        assert_eq!(facts.gesture_routes.magnify, GestureRouteMsg::Emulated);
        assert_eq!(facts.gesture_routes.rotate, GestureRouteMsg::Refused);
        for button in 1..=5 {
            assert!(facts.mouse_buttons.accepts(button));
        }
        assert!(!facts.mouse_buttons.accepts(6));
        assert_eq!(
            serde_json::from_value::<InputCapabilitiesMsg>(serde_json::to_value(facts).unwrap())
                .unwrap(),
            facts
        );
    }

    #[test]
    fn pixel_route_is_independent_of_precise_wheel_capability() {
        let mut hello: ServerHelloMsg =
            serde_json::from_value(serde_json::json!({"type": SERVER_HELLO})).unwrap();
        hello.precise_scroll_v1 = true;
        assert_eq!(
            hello.input_capabilities.pixel_scroll,
            GestureRouteMsg::Unknown
        );
        assert!(!serde_json::to_string(&hello.input_capabilities)
            .unwrap()
            .contains("pixel_scroll"));
        hello.input_capabilities.pixel_scroll = GestureRouteMsg::Emulated;
        let encoded = serde_json::to_value(&hello).unwrap();
        assert_eq!(encoded["input_capabilities"]["pixel_scroll"], "emulated");
        assert_eq!(
            serde_json::from_value::<ServerHelloMsg>(encoded)
                .unwrap()
                .input_capabilities
                .pixel_scroll,
            GestureRouteMsg::Emulated
        );
    }

    #[test]
    fn region_input_requires_v4_and_explicit_availability() {
        let available = InputCapabilitiesMsg {
            region_input: InputCapabilityAvailability::Available,
            ..InputCapabilitiesMsg::default()
        };
        assert!(!supports_region_input_v1(
            REGION_INPUT_PROTOCOL_VERSION - 1,
            available
        ));
        assert!(supports_region_input_v1(
            REGION_INPUT_PROTOCOL_VERSION,
            available
        ));
        assert!(!supports_region_input_v1(
            REGION_INPUT_PROTOCOL_VERSION,
            InputCapabilitiesMsg::default()
        ));
    }

    /// Input-v3 pen capability truth mirrors the same additive-default and
    /// round-trip contract as the pre-existing pointer/cursor capabilities.
    #[test]
    fn typed_pen_capabilities_default_unknown_and_round_trip() {
        let capabilities = InputCapabilitiesMsg {
            pen: InputCapabilityAvailability::Available,
            pen_pressure: InputCapabilityAvailability::Available,
            pen_tilt: InputCapabilityAvailability::Available,
            pen_rotation: InputCapabilityAvailability::Unavailable,
            pen_eraser: InputCapabilityAvailability::Available,
            pen_proximity: InputCapabilityAvailability::Available,
            pen_barrel_buttons: InputCapabilityAvailability::Unavailable,
            ..InputCapabilitiesMsg::default()
        };
        let json = serde_json::to_value(capabilities).unwrap();
        assert_eq!(json["pen"], "available");
        assert_eq!(json["pen_rotation"], "unavailable");
        assert_eq!(json["pen_barrel_buttons"], "unavailable");
        assert_eq!(
            serde_json::from_value::<InputCapabilitiesMsg>(json).unwrap(),
            capabilities
        );

        // A server_hello that predates input v3 carries none of these keys;
        // they must default to Unknown, never Available.
        let legacy: InputCapabilitiesMsg =
            serde_json::from_str(r#"{"absolute_pointer":"available","host_cursor":"available"}"#)
                .unwrap();
        assert_eq!(legacy.pen, InputCapabilityAvailability::Unknown);
        assert_eq!(legacy.pen_pressure, InputCapabilityAvailability::Unknown);
        assert_eq!(legacy.pen_tilt, InputCapabilityAvailability::Unknown);
        assert_eq!(legacy.pen_rotation, InputCapabilityAvailability::Unknown);
        assert_eq!(legacy.pen_eraser, InputCapabilityAvailability::Unknown);
        assert_eq!(legacy.pen_proximity, InputCapabilityAvailability::Unknown);
        assert_eq!(
            legacy.pen_barrel_buttons,
            InputCapabilityAvailability::Unknown
        );
    }

    #[test]
    fn cursor_result_reason_is_bounded_and_control_free() {
        let reason = CursorModeReason::try_from("wgc unavailable".to_owned()).unwrap();
        let result = CursorModeResultMsg {
            requested: CursorMode::Host,
            active: CursorMode::Local,
            accepted: false,
            reason,
            ..CursorModeResultMsg::default()
        };
        assert_eq!(
            serde_json::to_value(&result).unwrap()["type"],
            CURSOR_MODE_RESULT
        );
        assert_eq!(
            serde_json::from_value::<CursorModeResultMsg>(serde_json::to_value(&result).unwrap())
                .unwrap(),
            result
        );
        assert!(CursorModeReason::try_from("x".repeat(MAX_CURSOR_MODE_REASON_BYTES + 1)).is_err());
        assert!(serde_json::from_str::<CursorModeReason>("\"bad\\nreason\"").is_err());
    }

    #[test]
    fn key_event_parses_legacy_json_with_python_defaults() {
        let msg: KeyEventMsg =
            serde_json::from_str(r#"{"type":"key_event","scan_code":65,"pressed":true}"#).unwrap();
        assert_eq!(
            msg,
            KeyEventMsg {
                scan_code: 65,
                pressed: true,
                ..KeyEventMsg::default()
            }
        );
        assert_eq!(msg.modifiers, 0);
        assert_eq!(msg.caps_lock_on, None);
        assert_eq!(msg.num_lock_on, None);
        assert_eq!(msg.scroll_lock_on, None);
        assert_eq!(msg.server_x, -1);
        assert_eq!(msg.server_y, -1);
        assert_eq!(msg.sequence, 0);
        assert_eq!(msg.timestamp_ns, 0);
        assert!(!msg.coalescable);
    }

    #[test]
    fn key_event_round_trips_qt_key_modifiers_and_known_lock_state() {
        let msg = KeyEventMsg {
            scan_code: 0x0100_0021,
            pressed: true,
            modifiers: 0x02,
            caps_lock_on: Some(false),
            ..KeyEventMsg::default()
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["scan_code"], 0x0100_0021_u32);
        assert_eq!(json["modifiers"], 0x02_u32);
        assert_eq!(json["caps_lock_on"], false);
        assert!(!json.as_object().unwrap().contains_key("num_lock_on"));
        assert_eq!(serde_json::from_value::<KeyEventMsg>(json).unwrap(), msg);
    }

    #[test]
    fn request_full_frame_round_trips_with_type_field() {
        let msg = RequestFullFrameMsg::default();
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["type"], REQUEST_FULL_FRAME);
        assert_eq!(
            serde_json::from_value::<RequestFullFrameMsg>(json).unwrap(),
            msg
        );
    }

    #[test]
    fn request_full_frame_parses_minimal_json_with_python_defaults() {
        let msg: RequestFullFrameMsg = serde_json::from_str("{}").unwrap();
        assert_eq!(msg, RequestFullFrameMsg::default());
        assert_eq!(msg.msg_type, REQUEST_FULL_FRAME);
    }

    #[test]
    fn health_ping_round_trips_with_type_field() {
        let msg = HealthPingMsg {
            timestamp_ms: 1_700_000_000_000,
            sequence: 7,
            client_state: "streaming".to_string(),
            ..Default::default()
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["type"], HEALTH_PING);
        assert_eq!(json["timestamp_ms"], 1_700_000_000_000_u64);
        assert_eq!(json["sequence"], 7_u64);
        assert_eq!(json["client_state"], "streaming");
        assert_eq!(serde_json::from_value::<HealthPingMsg>(json).unwrap(), msg);
    }

    #[test]
    fn health_ping_parses_minimal_json_with_python_defaults() {
        let msg: HealthPingMsg = serde_json::from_str(r#"{"type":"health_ping"}"#).unwrap();
        assert_eq!(msg, HealthPingMsg::default());
        assert_eq!(msg.msg_type, HEALTH_PING);
        assert_eq!(msg.timestamp_ms, 0);
        assert_eq!(msg.sequence, 0);
        assert_eq!(msg.client_state, "");
        assert_eq!(msg.client_telemetry, None);
    }

    fn sample_network_snapshot() -> ClientNetworkSnapshotMsg {
        ClientNetworkSnapshotMsg::new(
            NetworkInterfaceKind::Wifi,
            NetworkScopeMsg::Lan,
            Some(866),
            Some(-52),
            Some(1_500),
            Some(NetworkIdentityMsg::try_from("HomeWifi-5G".to_string()).unwrap()),
        )
        .unwrap()
    }

    #[test]
    fn network_identity_rejects_empty_oversized_and_control_characters() {
        let ok = NetworkIdentityMsg::try_from("HomeWifi-5G".to_string()).unwrap();
        assert_eq!(ok.as_str(), "HomeWifi-5G");
        assert_eq!(
            NetworkIdentityMsg::try_from(String::new()),
            Err(NetworkIdentityError::Empty)
        );
        assert_eq!(
            NetworkIdentityMsg::try_from("x".repeat(MAX_NETWORK_IDENTITY_BYTES + 1)),
            Err(NetworkIdentityError::TooLong)
        );
        assert_eq!(
            NetworkIdentityMsg::try_from("bad\nssid".to_string()),
            Err(NetworkIdentityError::ControlCharacter)
        );
        assert!(serde_json::from_str::<NetworkIdentityMsg>("\"bad\\nssid\"").is_err());
        assert!(serde_json::from_str::<NetworkIdentityMsg>("\"\"").is_err());
    }

    #[test]
    fn client_network_snapshot_new_enforces_bounds_and_interface_semantics() {
        assert!(ClientNetworkSnapshotMsg::new(
            NetworkInterfaceKind::Wifi,
            NetworkScopeMsg::Lan,
            Some(866),
            Some(-52),
            Some(1_500),
            Some(NetworkIdentityMsg::try_from("HomeWifi-5G".to_string()).unwrap()),
        )
        .is_ok());

        // Wi-Fi-only facts (SSID, RSSI) are impossible on a non-Wi-Fi
        // interface and must be rejected, not silently accepted.
        assert_eq!(
            ClientNetworkSnapshotMsg::new(
                NetworkInterfaceKind::Ethernet,
                NetworkScopeMsg::Lan,
                Some(1_000),
                None,
                Some(1_500),
                Some(NetworkIdentityMsg::try_from("not-wifi".to_string()).unwrap()),
            ),
            Err(ClientNetworkSnapshotError::WifiFactsOnOtherInterface)
        );
        assert_eq!(
            ClientNetworkSnapshotMsg::new(
                NetworkInterfaceKind::Ethernet,
                NetworkScopeMsg::Lan,
                Some(1_000),
                Some(-40),
                Some(1_500),
                None,
            ),
            Err(ClientNetworkSnapshotError::WifiFactsOnOtherInterface)
        );
        // Zero is not a valid link rate; it must stay absent (`None`) instead.
        assert_eq!(
            ClientNetworkSnapshotMsg::new(
                NetworkInterfaceKind::Wifi,
                NetworkScopeMsg::Lan,
                Some(0),
                None,
                None,
                None,
            ),
            Err(ClientNetworkSnapshotError::InvalidLinkRate)
        );
        assert_eq!(
            ClientNetworkSnapshotMsg::new(
                NetworkInterfaceKind::Wifi,
                NetworkScopeMsg::Lan,
                None,
                None,
                Some(100),
                None,
            ),
            Err(ClientNetworkSnapshotError::InvalidMtu)
        );
        assert_eq!(
            ClientNetworkSnapshotMsg::new(
                NetworkInterfaceKind::Wifi,
                NetworkScopeMsg::Lan,
                None,
                Some(5),
                None,
                None,
            ),
            Err(ClientNetworkSnapshotError::InvalidRssi)
        );
    }

    #[test]
    fn client_network_snapshot_accepts_real_loopback_mtu_and_rejects_out_of_bounds() {
        // Linux `lo` and current Windows loopback adapters both report an
        // MTU of exactly 65,536 bytes — one past the 16-bit Ethernet/jumbo
        // ceiling. This must be accepted, not rejected or silently clamped.
        assert!(ClientNetworkSnapshotMsg::new(
            NetworkInterfaceKind::Loopback,
            NetworkScopeMsg::Lan,
            None,
            None,
            Some(65_536),
            None,
        )
        .is_ok());
        assert_eq!(
            ClientNetworkSnapshotMsg::new(
                NetworkInterfaceKind::Loopback,
                NetworkScopeMsg::Lan,
                None,
                None,
                Some(MAX_NETWORK_MTU + 1),
                None,
            ),
            Err(ClientNetworkSnapshotError::InvalidMtu)
        );
        assert_eq!(
            ClientNetworkSnapshotMsg::new(
                NetworkInterfaceKind::Wifi,
                NetworkScopeMsg::Lan,
                None,
                None,
                Some(MIN_NETWORK_MTU - 1),
                None,
            ),
            Err(ClientNetworkSnapshotError::InvalidMtu)
        );
        assert!(ClientNetworkSnapshotMsg::new(
            NetworkInterfaceKind::Wifi,
            NetworkScopeMsg::Lan,
            None,
            None,
            Some(MIN_NETWORK_MTU),
            None,
        )
        .is_ok());
    }

    #[test]
    fn client_network_snapshot_rejects_malformed_untrusted_json() {
        let zero_link_rate = r#"{"interface_kind":"wifi","scope":"lan","link_mbps":0}"#;
        assert!(serde_json::from_str::<ClientNetworkSnapshotMsg>(zero_link_rate).is_err());

        let bad_mtu = r#"{"interface_kind":"ethernet","scope":"lan","mtu":100}"#;
        assert!(serde_json::from_str::<ClientNetworkSnapshotMsg>(bad_mtu).is_err());

        let mtu_over_bounds = format!(
            r#"{{"interface_kind":"loopback","scope":"lan","mtu":{}}}"#,
            MAX_NETWORK_MTU + 1
        );
        assert!(serde_json::from_str::<ClientNetworkSnapshotMsg>(&mtu_over_bounds).is_err());

        let loopback_real_mtu = r#"{"interface_kind":"loopback","scope":"lan","mtu":65536}"#;
        assert!(serde_json::from_str::<ClientNetworkSnapshotMsg>(loopback_real_mtu).is_ok());

        let bad_rssi = r#"{"interface_kind":"wifi","scope":"lan","rssi_dbm":5}"#;
        assert!(serde_json::from_str::<ClientNetworkSnapshotMsg>(bad_rssi).is_err());

        let wifi_facts_on_ethernet = r#"{"interface_kind":"ethernet","scope":"lan","ssid":"Home"}"#;
        assert!(serde_json::from_str::<ClientNetworkSnapshotMsg>(wifi_facts_on_ethernet).is_err());

        let empty_ssid = r#"{"interface_kind":"wifi","scope":"lan","ssid":""}"#;
        assert!(serde_json::from_str::<ClientNetworkSnapshotMsg>(empty_ssid).is_err());

        let oversized_ssid = format!(
            r#"{{"interface_kind":"wifi","scope":"lan","ssid":"{}"}}"#,
            "x".repeat(MAX_NETWORK_IDENTITY_BYTES + 1)
        );
        assert!(serde_json::from_str::<ClientNetworkSnapshotMsg>(&oversized_ssid).is_err());

        // `interface_kind`/`scope` are mandatory once a snapshot is present at
        // all: a partially populated snapshot is malformed, not defaulted.
        let missing_required_fields = r#"{"scope":"lan"}"#;
        assert!(serde_json::from_str::<ClientNetworkSnapshotMsg>(missing_required_fields).is_err());

        // Unknown interface-kind/scope vocabulary (e.g. the pre-review
        // `"internet"` scope) must not silently coerce to a fallback.
        let unknown_scope = r#"{"interface_kind":"wifi","scope":"internet"}"#;
        assert!(serde_json::from_str::<ClientNetworkSnapshotMsg>(unknown_scope).is_err());
    }

    #[test]
    fn sample_window_secs_rejects_zero_and_out_of_range() {
        assert_eq!(SampleWindowSecs::try_from(0), Err(SampleWindowSecsError));
        assert_eq!(
            SampleWindowSecs::try_from(MAX_SAMPLE_WINDOW_SECS + 1),
            Err(SampleWindowSecsError)
        );
        assert!(SampleWindowSecs::try_from(5).is_ok());

        assert!(serde_json::from_str::<ClientQosSampleMsg>(r#"{"sample_window_secs":0}"#).is_err());
        assert!(serde_json::from_str::<HealthStatsMsg>(
            r#"{"type":"health_stats","sample_window_secs":0}"#
        )
        .is_err());
    }

    #[test]
    fn client_network_snapshot_round_trips_on_client_hello_and_health_ping() {
        let snapshot = sample_network_snapshot();

        let hello = ClientHelloMsg::default().with_network_snapshot(Some(snapshot.clone()));
        let hello_json = serde_json::to_value(&hello).unwrap();
        assert_eq!(hello_json["network_snapshot"]["interface_kind"], "wifi");
        assert_eq!(hello_json["network_snapshot"]["scope"], "lan");
        assert_eq!(hello_json["network_snapshot"]["ssid"], "HomeWifi-5G");
        assert!(!hello_json["network_snapshot"]
            .as_object()
            .unwrap()
            .contains_key("status"));
        let round_tripped: ClientHelloMsg = serde_json::from_value(hello_json).unwrap();
        assert_eq!(round_tripped.network_snapshot, Some(snapshot.clone()));

        let ping = HealthPingMsg {
            sequence: 9,
            client_telemetry: Some(ClientTelemetrySnapshotMsg {
                qos: Some(ClientQosSampleMsg {
                    frames_received: Some(150),
                    frames_decoded: Some(149),
                    frames_presented: Some(148),
                    frames_superseded: None,
                    frames_submitted_untimed: None,
                    frames_dropped: Some(1),
                    decode_time_ms: Some(4),
                    display_time_ms: Some(2),
                    input_send_time_ms: Some(1),
                    client_health: Some(HealthStateMsg::Ok),
                    sample_window_secs: Some(SampleWindowSecs::try_from(5).unwrap()),
                    sample_age_ms: Some(120),
                }),
                network: Some(snapshot.clone()),
            }),
            ..HealthPingMsg::default()
        };
        let ping_json = serde_json::to_value(&ping).unwrap();
        assert_eq!(ping_json["sequence"], 9_u64);
        assert_eq!(
            ping_json["client_telemetry"]["qos"]["frames_received"],
            150_u64
        );
        assert_eq!(ping_json["client_telemetry"]["qos"]["client_health"], "ok");
        assert_eq!(
            ping_json["client_telemetry"]["network"]["ssid"],
            "HomeWifi-5G"
        );
        let round_tripped_ping: HealthPingMsg = serde_json::from_value(ping_json).unwrap();
        assert_eq!(round_tripped_ping, ping);
    }

    #[test]
    fn absent_client_telemetry_and_network_snapshot_are_omitted_never_zero() {
        let hello_json = serde_json::to_value(ClientHelloMsg::default()).unwrap();
        assert!(!hello_json
            .as_object()
            .unwrap()
            .contains_key("network_snapshot"));

        let ping_json = serde_json::to_value(HealthPingMsg::default()).unwrap();
        assert!(!ping_json
            .as_object()
            .unwrap()
            .contains_key("client_telemetry"));

        // Every fact in a present-but-empty QoS sample must stay absent, never
        // fabricate zero/healthy values.
        let sparse_qos = ClientQosSampleMsg::default();
        assert_eq!(
            serde_json::to_value(&sparse_qos).unwrap(),
            serde_json::json!({})
        );

        let stats_json = serde_json::to_value(HealthStatsMsg::default()).unwrap();
        assert!(!stats_json.as_object().unwrap().contains_key("health_state"));
        assert!(!stats_json
            .as_object()
            .unwrap()
            .contains_key("sample_window_secs"));
    }

    /// Exact `ClientHelloMsg` shape as it stood immediately before this PR
    /// added `network_snapshot`, reconstructed field-for-field so
    /// compatibility tests exercise the real old wire shape rather than a
    /// hand-written approximation.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    struct PreObservabilityClientHelloMsg {
        #[serde(rename = "type")]
        msg_type: String,
        client_name: String,
        version: String,
        screen_width: u32,
        screen_height: u32,
        supports_h264: bool,
        supports_h265: bool,
        supports_av1: bool,
        supports_yuv444: bool,
        supports_audio: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audio_output: Option<AudioOutputCapabilitiesMsg>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        microphone_output: Option<MicrophoneCapabilitiesMsg>,
        supports_pen: bool,
        decoder_backend: String,
        capture_mode: String,
        picked_monitor_id: i32,
        picked_monitor_name: String,
        #[serde(default, skip_serializing_if = "is_zero_u16")]
        clipboard_protocol_version: u16,
        #[serde(default)]
        clipboard_text_c2s: bool,
        #[serde(default)]
        clipboard_text_s2c: bool,
        #[serde(default)]
        clipboard_image_c2s: bool,
        #[serde(default)]
        clipboard_image_s2c: bool,
        #[serde(default)]
        input_protocol_version: u32,
        #[serde(default, skip_serializing_if = "is_default_input_capabilities")]
        input_capabilities: InputCapabilitiesMsg,
        #[serde(default, skip_serializing_if = "is_local_cursor_mode")]
        cursor_preference: CursorMode,
        device_capabilities: BTreeMap<String, Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_log_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
    }

    impl From<ClientHelloMsg> for PreObservabilityClientHelloMsg {
        fn from(hello: ClientHelloMsg) -> Self {
            Self {
                msg_type: hello.msg_type,
                client_name: hello.client_name,
                version: hello.version,
                screen_width: hello.screen_width,
                screen_height: hello.screen_height,
                supports_h264: hello.supports_h264,
                supports_h265: hello.supports_h265,
                supports_av1: hello.supports_av1,
                supports_yuv444: hello.supports_yuv444,
                supports_audio: hello.supports_audio,
                audio_output: hello.audio_output,
                microphone_output: hello.microphone_output,
                supports_pen: hello.supports_pen,
                decoder_backend: hello.decoder_backend,
                capture_mode: hello.capture_mode,
                picked_monitor_id: hello.picked_monitor_id,
                picked_monitor_name: hello.picked_monitor_name,
                clipboard_protocol_version: hello.clipboard_protocol_version,
                clipboard_text_c2s: hello.clipboard_text_c2s,
                clipboard_text_s2c: hello.clipboard_text_s2c,
                clipboard_image_c2s: hello.clipboard_image_c2s,
                clipboard_image_s2c: hello.clipboard_image_s2c,
                input_protocol_version: hello.input_protocol_version,
                input_capabilities: hello.input_capabilities,
                cursor_preference: hello.cursor_preference,
                device_capabilities: hello.device_capabilities,
                session_log_id: hello.session_log_id,
                timezone: hello.timezone,
            }
        }
    }

    #[test]
    fn pre_pr3_client_hello_shape_is_bidirectionally_compatible() {
        // Old client -> new host: an old wire payload carrying none of this
        // PR's fields still parses, with the new field absent (never
        // fabricated).
        let old = PreObservabilityClientHelloMsg::from(ClientHelloMsg::default());
        let old_json = serde_json::to_string(&old).unwrap();
        assert!(!old_json.contains("network_snapshot"));
        let upgraded: ClientHelloMsg = serde_json::from_str(&old_json).unwrap();
        assert_eq!(upgraded.network_snapshot, None);
        assert_eq!(upgraded.client_name, old.client_name);
        assert_eq!(upgraded.device_capabilities, old.device_capabilities);

        // New client -> old host: a new wire payload with `network_snapshot`
        // populated still parses against the exact pre-PR3 shape, which
        // silently drops the unknown field per current unknown-field policy.
        let new = ClientHelloMsg::default().with_network_snapshot(Some(sample_network_snapshot()));
        let new_json = serde_json::to_string(&new).unwrap();
        assert!(new_json.contains("network_snapshot"));
        let downgraded: PreObservabilityClientHelloMsg = serde_json::from_str(&new_json).unwrap();
        assert_eq!(downgraded.client_name, new.client_name);
        assert_eq!(downgraded.device_capabilities, new.device_capabilities);
    }

    /// Exact `HealthPingMsg` shape as it stood immediately before this PR
    /// added `client_telemetry`.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    struct PreObservabilityHealthPingMsg {
        #[serde(rename = "type", default = "default_health_ping_type")]
        msg_type: String,
        #[serde(default)]
        timestamp_ms: u64,
        #[serde(default)]
        sequence: u64,
        #[serde(default)]
        client_state: String,
    }

    impl Default for PreObservabilityHealthPingMsg {
        fn default() -> Self {
            Self {
                msg_type: default_health_ping_type(),
                timestamp_ms: 0,
                sequence: 0,
                client_state: String::new(),
            }
        }
    }

    #[test]
    fn pre_pr3_health_ping_shape_is_bidirectionally_compatible() {
        // Old client -> new host.
        let old = PreObservabilityHealthPingMsg {
            timestamp_ms: 1_700_000_000_000,
            sequence: 42,
            client_state: "streaming".to_string(),
            ..PreObservabilityHealthPingMsg::default()
        };
        let old_json = serde_json::to_string(&old).unwrap();
        let upgraded: HealthPingMsg = serde_json::from_str(&old_json).unwrap();
        assert_eq!(upgraded.client_telemetry, None);
        assert_eq!(upgraded.sequence, old.sequence);
        assert_eq!(upgraded.timestamp_ms, old.timestamp_ms);
        assert_eq!(upgraded.client_state, old.client_state);

        // New client -> old host: unknown `client_telemetry` is dropped, and
        // the shared `sequence` (reused for RTT) still round-trips.
        let new = HealthPingMsg {
            sequence: 21,
            client_telemetry: Some(ClientTelemetrySnapshotMsg {
                qos: Some(ClientQosSampleMsg {
                    frames_decoded: Some(3),
                    ..ClientQosSampleMsg::default()
                }),
                network: None,
            }),
            ..HealthPingMsg::default()
        };
        let new_json = serde_json::to_string(&new).unwrap();
        assert!(new_json.contains("client_telemetry"));
        let downgraded: PreObservabilityHealthPingMsg = serde_json::from_str(&new_json).unwrap();
        assert_eq!(downgraded.sequence, new.sequence);
        assert_eq!(downgraded.msg_type, HEALTH_PING);
    }

    /// Exact `HealthStatsMsg` shape as it stood immediately before this PR
    /// added `health_state`/`sample_window_secs`.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    struct PreObservabilityHealthStatsMsg {
        #[serde(rename = "type")]
        msg_type: String,
        #[serde(default)]
        rtt_ms: f64,
        #[serde(default)]
        fps_actual: f64,
        #[serde(default)]
        fps_target: f64,
        #[serde(default)]
        bandwidth_mbps: f64,
        #[serde(default)]
        frames_sent: u64,
        #[serde(default)]
        frames_dropped: u64,
        #[serde(default)]
        encode_time_ms: f64,
        #[serde(default)]
        capture_time_ms: f64,
        #[serde(default)]
        input_latency_ms: f64,
        #[serde(default)]
        input_events: u64,
        #[serde(default)]
        last_input_sequence: u64,
        #[serde(default)]
        last_input_type: String,
        #[serde(default)]
        transmit_time_ms: f64,
        #[serde(default)]
        decode_time_ms: f64,
        #[serde(default)]
        display_time_ms: f64,
        #[serde(default)]
        keyframe_requested: u64,
        #[serde(default)]
        keyframe_emitted: u64,
        #[serde(default = "default_codec")]
        codec: String,
        #[serde(default = "default_chroma")]
        chroma: String,
        #[serde(default = "default_resolution")]
        resolution: String,
        #[serde(default)]
        clients_connected: u64,
    }

    impl Default for PreObservabilityHealthStatsMsg {
        fn default() -> Self {
            Self {
                msg_type: HEALTH_STATS.to_string(),
                rtt_ms: 0.0,
                fps_actual: 0.0,
                fps_target: 0.0,
                bandwidth_mbps: 0.0,
                frames_sent: 0,
                frames_dropped: 0,
                encode_time_ms: 0.0,
                capture_time_ms: 0.0,
                input_latency_ms: 0.0,
                input_events: 0,
                last_input_sequence: 0,
                last_input_type: String::new(),
                transmit_time_ms: 0.0,
                decode_time_ms: 0.0,
                display_time_ms: 0.0,
                keyframe_requested: 0,
                keyframe_emitted: 0,
                codec: default_codec(),
                chroma: default_chroma(),
                resolution: default_resolution(),
                clients_connected: 0,
            }
        }
    }

    #[test]
    fn pre_pr3_health_stats_shape_is_bidirectionally_compatible() {
        // Old host -> new client.
        let old = PreObservabilityHealthStatsMsg {
            fps_actual: 59.8,
            input_events: 12,
            ..PreObservabilityHealthStatsMsg::default()
        };
        let old_json = serde_json::to_string(&old).unwrap();
        let upgraded: HealthStatsMsg = serde_json::from_str(&old_json).unwrap();
        assert_eq!(upgraded.health_state, None);
        assert_eq!(upgraded.sample_window_secs, None);
        assert_eq!(upgraded.fps_actual, old.fps_actual);
        assert_eq!(upgraded.input_events, old.input_events);

        // New host -> old client: unknown `health_state`/`sample_window_secs`
        // are dropped, shared fields still round-trip.
        let new = HealthStatsMsg {
            health_state: Some(HealthStateMsg::Degraded),
            sample_window_secs: Some(SampleWindowSecs::try_from(10).unwrap()),
            ..HealthStatsMsg::default()
        };
        let new_json = serde_json::to_string(&new).unwrap();
        assert!(new_json.contains("health_state"));
        let downgraded: PreObservabilityHealthStatsMsg = serde_json::from_str(&new_json).unwrap();
        assert_eq!(downgraded.codec, new.codec);
        assert_eq!(downgraded.msg_type, HEALTH_STATS);
    }

    #[test]
    fn health_stats_health_state_and_sample_window_are_additive() {
        let stats = HealthStatsMsg {
            health_state: Some(HealthStateMsg::Degraded),
            sample_window_secs: Some(SampleWindowSecs::try_from(10).unwrap()),
            ..HealthStatsMsg::default()
        };
        let json = serde_json::to_value(&stats).unwrap();
        assert_eq!(json["health_state"], "degraded");
        assert_eq!(json["sample_window_secs"], 10);
        let round_tripped: HealthStatsMsg = serde_json::from_value(json).unwrap();
        assert_eq!(round_tripped, stats);

        // Old host JSON without these fields still parses with `None`, never
        // a fabricated `Ok`/zero window.
        let legacy: HealthStatsMsg = serde_json::from_str(r#"{"type":"health_stats"}"#).unwrap();
        assert_eq!(legacy.health_state, None);
        assert_eq!(legacy.sample_window_secs, None);
        assert_eq!(legacy.path, None);
    }

    #[test]
    fn health_stats_path_quality_is_additive_and_bounded() {
        let stats = HealthStatsMsg {
            path: Some(PathQualityMsg {
                congestion_control: "bbr".to_string(),
                rtt_us: 41_500,
                min_rtt_us: 38_000,
                cwnd_bytes: 120_000,
                sent_packets: 4_000,
                lost_packets: 3,
                congestion_events: 1,
                wire_bytes: 2_500_000,
                window_ms: 2_000,
                mtu_bytes: 1_252,
                black_holes: 0,
            }),
            ..HealthStatsMsg::default()
        };
        let json = serde_json::to_string(&stats).unwrap();
        let round_tripped: HealthStatsMsg = serde_json::from_str(&json).unwrap();
        assert_eq!(round_tripped, stats);
        // An old Deck's decoder ignores the new field.
        let downgraded: PreObservabilityHealthStatsMsg = serde_json::from_str(&json).unwrap();
        assert_eq!(downgraded.msg_type, HEALTH_STATS);

        let path = round_tripped.path.unwrap();
        assert_eq!(path.congestion_control_token(), Some("bbr"));
        // 3 of 4000 rounds up to 1 permille rather than hiding as zero.
        assert_eq!(path.loss_permille(), Some(1));
        assert_eq!(path.wire_bps(), Some(10_000_000));

        let hostile = PathQualityMsg {
            congestion_control: "bbr\u{1b}[2J".to_string(),
            lost_packets: 9,
            ..PathQualityMsg::default()
        };
        assert_eq!(hostile.congestion_control_token(), None);
        assert_eq!(hostile.loss_permille(), None);
        assert_eq!(hostile.wire_bps(), None);
        let oversized = PathQualityMsg {
            congestion_control: "x".repeat(MAX_CONGESTION_CONTROL_TOKEN_BYTES + 1),
            sent_packets: 2,
            lost_packets: 5,
            ..PathQualityMsg::default()
        };
        assert_eq!(oversized.congestion_control_token(), None);
        assert_eq!(oversized.loss_permille(), Some(1000));
    }

    #[test]
    fn health_ping_reuses_single_sequence_for_rtt_and_telemetry() {
        let ping = HealthPingMsg {
            sequence: 55,
            client_telemetry: Some(ClientTelemetrySnapshotMsg::default()),
            ..HealthPingMsg::default()
        };
        let json = serde_json::to_value(&ping).unwrap();
        let obj = json.as_object().unwrap();
        assert_eq!(obj["sequence"], 55_u64);
        // Exactly one sequence field exists: no duplicate telemetry sequence
        // mechanism at the top level or nested inside the telemetry payload.
        assert!(!obj.contains_key("telemetry_sequence"));
        if let Some(telemetry) = obj.get("client_telemetry") {
            assert!(!telemetry.as_object().unwrap().contains_key("sequence"));
        }

        let pong = HealthPongMsg {
            sequence: ping.sequence,
            ..HealthPongMsg::default()
        };
        assert_eq!(pong.sequence, ping.sequence);

        // `HealthPingMsg` retains its `Eq` contract even with client
        // telemetry attached, since every new field is integer/enum-typed.
        fn assert_eq_impl<T: Eq>() {}
        assert_eq_impl::<HealthPingMsg>();
    }

    #[test]
    fn no_remote_log_control_field_crosses_the_wire() {
        fn assert_no_log_control_keys(value: &serde_json::Value) {
            match value {
                serde_json::Value::Object(map) => {
                    for (key, nested) in map {
                        let lower = key.to_lowercase();
                        assert!(
                            !lower.contains("log_level")
                                && !lower.contains("loglevel")
                                && !lower.contains("log_profile")
                                && !lower.contains("verbosity")
                                && !lower.contains("logging"),
                            "unexpected logging-control field `{key}`"
                        );
                        assert_no_log_control_keys(nested);
                    }
                }
                serde_json::Value::Array(items) => {
                    for item in items {
                        assert_no_log_control_keys(item);
                    }
                }
                _ => {}
            }
        }

        let hello =
            ClientHelloMsg::default().with_network_snapshot(Some(sample_network_snapshot()));
        assert_no_log_control_keys(&serde_json::to_value(&hello).unwrap());

        let ping = HealthPingMsg {
            client_telemetry: Some(ClientTelemetrySnapshotMsg {
                qos: Some(ClientQosSampleMsg {
                    client_health: Some(HealthStateMsg::Critical),
                    ..ClientQosSampleMsg::default()
                }),
                network: Some(sample_network_snapshot()),
            }),
            ..HealthPingMsg::default()
        };
        assert_no_log_control_keys(&serde_json::to_value(&ping).unwrap());

        let stats = HealthStatsMsg {
            health_state: Some(HealthStateMsg::Ok),
            sample_window_secs: Some(SampleWindowSecs::try_from(60).unwrap()),
            ..HealthStatsMsg::default()
        };
        assert_no_log_control_keys(&serde_json::to_value(&stats).unwrap());
    }

    #[test]
    fn mouse_scroll_round_trips_with_type_field() {
        let msg = MouseScrollMsg {
            x: 0.25,
            y: 0.75,
            dx: 1.0,
            dy: -2.0,
            server_x: 960,
            server_y: 540,
            sequence: 8,
            timestamp_ns: 123,
            ..Default::default()
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["type"], MOUSE_SCROLL);
        assert_eq!(json["server_x"], 960);
        assert_eq!(json["server_y"], 540);
        assert_eq!(serde_json::from_value::<MouseScrollMsg>(json).unwrap(), msg);
    }

    #[test]
    fn mouse_scroll_parses_minimal_json_with_python_defaults() {
        let msg: MouseScrollMsg = serde_json::from_str(r#"{"type":"mouse_scroll"}"#).unwrap();
        assert_eq!(msg, MouseScrollMsg::default());
        assert_eq!(msg.msg_type, MOUSE_SCROLL);
        assert_eq!(msg.server_x, -1);
        assert_eq!(msg.server_y, -1);
        assert!(!msg.coalescable);
    }

    #[test]
    fn clipboard_transfer_failure_names_its_sequence_and_reason() {
        let msg = ClipboardTransferFailedMsg::new(9, ClipboardTransferFailure::BulkLaneFull);
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["type"], CLIPBOARD_TRANSFER_FAILED);
        assert_eq!(json["sequence"], 9);
        assert_eq!(json["reason"], "bulk_lane_full");
        assert_eq!(
            crate::lanes::lane_for_message_type(CLIPBOARD_TRANSFER_FAILED),
            crate::lanes::LaneRole::Control
        );
    }

    #[test]
    fn key_reset_modifiers_round_trips_with_type_field() {
        let msg = KeyResetModifiersMsg {
            reason: "reconnect".to_string(),
            ..Default::default()
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["type"], KEY_RESET_MODIFIERS);
        assert_eq!(json["reason"], "reconnect");
        assert_eq!(
            serde_json::from_value::<KeyResetModifiersMsg>(json).unwrap(),
            msg
        );
    }

    #[test]
    fn key_reset_modifiers_parses_minimal_json_with_python_defaults() {
        let msg: KeyResetModifiersMsg =
            serde_json::from_str(r#"{"type":"key_reset_modifiers"}"#).unwrap();
        assert_eq!(msg, KeyResetModifiersMsg::default());
        assert_eq!(msg.msg_type, KEY_RESET_MODIFIERS);
        assert_eq!(msg.reason, "unknown");
    }

    #[test]
    fn a_rejected_message_is_logged_by_kind_never_by_its_text() {
        let error =
            |json: &str| serde_json::from_str::<KeyResetModifiersMsg>(json).expect_err("rejected");
        assert_eq!(
            rejection_kind(&error(r#"{"reason": 7, "x": "secret"}"#)),
            "data"
        );
        assert_eq!(rejection_kind(&error(r#"{"reason": "secret""#)), "eof");
        assert_eq!(rejection_kind(&error(r#"{"reason": secret}"#)), "syntax");
    }

    #[test]
    fn a_reset_reason_is_logged_only_as_a_known_token() {
        let reset = |reason: &str| KeyResetModifiersMsg {
            reason: reason.to_owned(),
            ..KeyResetModifiersMsg::default()
        };
        assert_eq!(reset("focus_out").reason_token(), "focus_out");
        // The macOS Deck's input smoke test.
        assert_eq!(
            reset("input_smoke_paste").reason_token(),
            "input_smoke_paste"
        );
        assert_eq!(
            reset(RELEASE_ALL_HELD_INPUT_REASON).reason_token(),
            RELEASE_ALL_HELD_INPUT_REASON
        );
        for text in [
            "",
            "Focus_Out",
            "focus_out\nforged line",
            "a".repeat(4096).as_str(),
        ] {
            assert_eq!(reset(text).reason_token(), "unknown");
        }
    }

    #[test]
    fn text_commit_round_trips_with_type_field() {
        let msg = TextCommitMsg {
            text: "あ".to_string(),
            ..Default::default()
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["type"], TEXT_COMMIT);
        assert_eq!(json["text"], "あ");
        assert_eq!(serde_json::from_value::<TextCommitMsg>(json).unwrap(), msg);
    }

    #[test]
    fn text_commit_parses_minimal_json_with_python_defaults() {
        let msg: TextCommitMsg = serde_json::from_str(r#"{"type":"text_commit"}"#).unwrap();
        assert_eq!(msg, TextCommitMsg::default());
        assert_eq!(msg.msg_type, TEXT_COMMIT);
        assert_eq!(msg.text, "");
    }

    #[test]
    fn text_commit_sequence_is_optional_on_the_wire() {
        let legacy: TextCommitMsg =
            serde_json::from_str(r#"{"type":"text_commit","text":"x"}"#).unwrap();
        assert_eq!(legacy.sequence, 0);
        let numbered = TextCommitMsg::new("æ", 7);
        let json = serde_json::to_value(&numbered).unwrap();
        assert_eq!(json["sequence"], 7);
        let unnumbered = serde_json::to_value(TextCommitMsg::new("æ", 0)).unwrap();
        assert!(unnumbered.get("sequence").is_none());
    }

    #[test]
    fn text_commit_validation_admits_printable_text_only() {
        assert_eq!(TextCommitMsg::new("æøå 😀 日本語", 1).validate(), Ok(()));
        assert_eq!(
            TextCommitMsg::new("", 1).validate(),
            Err(TextCommitError::Empty)
        );
        assert_eq!(
            TextCommitMsg::new("a\nb", 1).validate(),
            Err(TextCommitError::ControlCharacter)
        );
        assert_eq!(
            TextCommitMsg::new("\u{85}", 1).validate(),
            Err(TextCommitError::ControlCharacter)
        );
        assert_eq!(
            TextCommitMsg::new("\u{FFFF}", 1).validate(),
            Err(TextCommitError::Noncharacter)
        );
        assert_eq!(
            TextCommitMsg::new("x".repeat(MAX_TEXT_COMMIT_BYTES + 1), 1).validate(),
            Err(TextCommitError::TooLong)
        );
        assert_eq!(
            TextCommitMsg::new("x".repeat(MAX_TEXT_COMMIT_BYTES), 1).validate(),
            Ok(())
        );
    }

    #[test]
    fn text_commit_result_round_trips_and_tolerates_unknown_reasons() {
        let result = TextCommitResultMsg {
            sequence: 9,
            delivered_chars: 3,
            refused_chars: 1,
            refused_text: "😀".to_owned(),
            reason: TextRefusalReason::CompositorLacksTextInput,
            ..Default::default()
        };
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["type"], TEXT_COMMIT_RESULT);
        assert_eq!(json["reason"], "compositor_lacks_text_input");
        assert!(json.get("unverified").is_none());
        assert_eq!(
            serde_json::from_value::<TextCommitResultMsg>(json).unwrap(),
            result
        );
        let future: TextCommitResultMsg = serde_json::from_str(
            r#"{"type":"text_commit_result","sequence":1,"reason":"from_the_future"}"#,
        )
        .unwrap();
        assert_eq!(future.reason, TextRefusalReason::Unknown);
        for reason in [
            TextRefusalReason::NotInSessionLayout,
            TextRefusalReason::CompositorLacksTextInput,
            TextRefusalReason::KeymapUnknown,
            TextRefusalReason::InvalidText,
            TextRefusalReason::InputUnavailable,
            TextRefusalReason::HostUnsupported,
            TextRefusalReason::RateLimited,
            TextRefusalReason::Unknown,
        ] {
            assert_eq!(serde_json::to_value(reason).unwrap(), reason.token());
        }
    }

    #[test]
    fn host_keymap_round_trips() {
        let keymap = HostKeymapMsg {
            generation: 2,
            source: "compositor_keymap".to_owned(),
            layouts: vec!["no".to_owned(), "us".to_owned()],
            active_layout: Some("no".to_owned()),
            keys: vec![HostKeyCharsMsg {
                qt_key: 0x27,
                base: Some("æ".to_owned()),
                shift: Some("Æ".to_owned()),
            }],
            ..Default::default()
        };
        let json = serde_json::to_value(&keymap).unwrap();
        assert_eq!(json["type"], HOST_KEYMAP);
        assert_eq!(json["keys"][0]["base"], "æ");
        assert_eq!(
            serde_json::from_value::<HostKeymapMsg>(json).unwrap(),
            keymap
        );
        let minimal: HostKeymapMsg = serde_json::from_str(r#"{"type":"host_keymap"}"#).unwrap();
        assert_eq!(minimal, HostKeymapMsg::default());
    }

    #[test]
    fn text_commit_needs_an_explicit_capability() {
        let legacy: InputCapabilitiesMsg = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.text_commit, InputCapabilityAvailability::Unknown);
        assert_eq!(
            legacy.text_commit_unicode,
            InputCapabilityAvailability::Unknown
        );
        assert!(!supports_text_commit_v1(legacy));
        let unavailable = InputCapabilitiesMsg {
            text_commit: InputCapabilityAvailability::Unavailable,
            ..legacy
        };
        assert!(!supports_text_commit_v1(unavailable));
        let available = InputCapabilitiesMsg {
            text_commit: InputCapabilityAvailability::Available,
            ..legacy
        };
        assert!(supports_text_commit_v1(available));
        let json = serde_json::to_value(available).unwrap();
        assert_eq!(json["text_commit"], "available");
    }

    #[test]
    fn display_update_round_trips_with_type_field() {
        let msg = DisplayUpdateMsg {
            sequence: 7,
            width: 1512,
            height: 944,
            scale: 2.0,
            reason: "fullscreen".to_string(),
            ..Default::default()
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["type"], DISPLAY_UPDATE);
        assert_eq!(json["sequence"], 7);
        assert_eq!(json["width"], 1512);
        assert_eq!(json["height"], 944);
        assert_eq!(
            serde_json::from_value::<DisplayUpdateMsg>(json).unwrap(),
            msg
        );
    }

    #[test]
    fn display_update_parses_minimal_json() {
        let msg: DisplayUpdateMsg = serde_json::from_str(r#"{"type":"display_update"}"#).unwrap();
        assert_eq!(msg, DisplayUpdateMsg::default());
        assert_eq!(msg.sequence, 0);
        assert_eq!(msg.width, 0);
    }

    #[test]
    fn display_update_result_round_trips() {
        let msg = DisplayUpdateResultMsg {
            sequence: 7,
            accepted: false,
            width: 1512,
            height: 982,
            message: "display retarget failed".to_string(),
            ..Default::default()
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["type"], DISPLAY_UPDATE_RESULT);
        assert_eq!(json["accepted"], false);
        assert_eq!(
            serde_json::from_value::<DisplayUpdateResultMsg>(json).unwrap(),
            msg
        );
    }

    #[test]
    fn legacy_server_hello_defaults_display_update_capability_off() {
        // A hello from a host that predates the field must parse with the
        // capability off so clients never send display_update to old hosts.
        let hello: ServerHelloMsg = serde_json::from_str(r#"{"type":"server_hello"}"#).unwrap();
        assert!(!hello.supports_display_update);
    }

    #[test]
    fn stream_bounds_are_even_and_ordered() {
        assert_eq!(MIN_STREAM_WIDTH % 2, 0);
        assert_eq!(MIN_STREAM_HEIGHT % 2, 0);
        assert_eq!(MAX_STREAM_WIDTH % 2, 0);
        assert_eq!(MAX_STREAM_HEIGHT % 2, 0);
        assert!(std::hint::black_box(MIN_STREAM_WIDTH) < MAX_STREAM_WIDTH);
        assert!(std::hint::black_box(MIN_STREAM_HEIGHT) < MAX_STREAM_HEIGHT);
    }

    fn sample_pen_event() -> PenEventMsg {
        PenEventMsg {
            x: 0.5,
            y: 0.25,
            server_x: 960,
            server_y: 270,
            pressure: 0.75,
            tilt_x_degrees: -12.0,
            tilt_y_degrees: 10.0,
            rotation_degrees: 180.0,
            tool: PenToolMsg::Tip,
            in_proximity: true,
            touching: true,
            buttons: 0b01,
            sequence: 42,
            timestamp_ns: 123_456,
            coalescable: false,
            ..PenEventMsg::default()
        }
    }

    /// Golden wire shape: field names, order-independent JSON, and the exact
    /// `"pen_event"` type discriminator are locked.
    #[test]
    fn pen_event_golden_json_round_trips() {
        let msg = sample_pen_event();
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["type"], PEN_EVENT);
        assert_eq!(json["x"], 0.5);
        assert_eq!(json["y"], 0.25);
        assert_eq!(json["server_x"], 960);
        assert_eq!(json["server_y"], 270);
        assert_eq!(json["tool"], "tip");
        assert_eq!(json["in_proximity"], true);
        assert_eq!(json["touching"], true);
        assert_eq!(json["buttons"], 1);
        assert_eq!(json["sequence"], 42);
        assert_eq!(json["coalescable"], false);
        assert_eq!(serde_json::from_value::<PenEventMsg>(json).unwrap(), msg);
        assert!(msg.validate().is_ok());
    }

    /// An eraser sample round-trips with the same shape as the tip.
    #[test]
    fn pen_event_eraser_tool_round_trips() {
        let msg = PenEventMsg {
            tool: PenToolMsg::Eraser,
            ..sample_pen_event()
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["tool"], "eraser");
        assert_eq!(serde_json::from_value::<PenEventMsg>(json).unwrap(), msg);
    }

    /// A minimal/legacy-shaped payload (only the required fields) must still
    /// parse, with every additive field defaulting exactly like
    /// `MouseMoveMsg`/`MouseButtonMsg`: `-1` server sentinel, zero
    /// sequence/timestamp/tilt/rotation/buttons, `false` proximity/touching,
    /// and `coalescable = true`.
    #[test]
    fn pen_event_parses_minimal_json_with_safe_defaults() {
        let msg: PenEventMsg = serde_json::from_str(
            r#"{"type":"pen_event","x":0.1,"y":0.9,"pressure":0.3,"tool":"tip"}"#,
        )
        .unwrap();
        assert_eq!(
            msg,
            PenEventMsg {
                x: 0.1,
                y: 0.9,
                pressure: 0.3,
                ..PenEventMsg::default()
            }
        );
        assert_eq!(msg.server_x, -1);
        assert_eq!(msg.server_y, -1);
        assert_eq!(msg.tilt_x_degrees, 0.0);
        assert_eq!(msg.tilt_y_degrees, 0.0);
        assert_eq!(msg.rotation_degrees, 0.0);
        assert!(!msg.in_proximity);
        assert!(!msg.touching);
        assert_eq!(msg.buttons, 0);
        assert_eq!(msg.sequence, 0);
        assert_eq!(msg.timestamp_ns, 0);
        assert!(msg.coalescable);
        assert!(msg.validate().is_ok());
    }

    /// Unknown/future fields do not break deserialization (unknown-field
    /// tolerance, matching every other message type in this file).
    #[test]
    fn pen_event_ignores_unknown_fields() {
        let msg: PenEventMsg = serde_json::from_str(
            r#"{"type":"pen_event","x":0.1,"y":0.9,"pressure":0.3,"tool":"tip","future_field":true}"#,
        )
        .unwrap();
        assert_eq!(msg.x, 0.1);
    }

    /// Non-finite and out-of-range fields must fail `validate()` before a
    /// product ever advances its input sequence or injects native input.
    /// Deserialization itself does not reject them — only `validate()` does.
    #[test]
    fn pen_event_validate_rejects_non_finite_and_out_of_range_fields() {
        let base = sample_pen_event();

        let mut nan_pressure = base.clone();
        nan_pressure.pressure = f32::NAN;
        assert_eq!(
            nan_pressure.validate(),
            Err(PenEventValidationError::OutOfRange("pressure"))
        );

        let mut infinite_x = base.clone();
        infinite_x.x = f64::INFINITY;
        assert_eq!(
            infinite_x.validate(),
            Err(PenEventValidationError::OutOfRange("x"))
        );

        let mut over_pressure = base.clone();
        over_pressure.pressure = 1.5;
        assert_eq!(
            over_pressure.validate(),
            Err(PenEventValidationError::OutOfRange("pressure"))
        );

        let mut bad_tilt = base.clone();
        bad_tilt.tilt_x_degrees = 91.0;
        assert_eq!(
            bad_tilt.validate(),
            Err(PenEventValidationError::OutOfRange("tilt_x_degrees"))
        );

        let mut bad_rotation = base.clone();
        bad_rotation.rotation_degrees = -0.1;
        assert_eq!(
            bad_rotation.validate(),
            Err(PenEventValidationError::OutOfRange("rotation_degrees"))
        );

        // Rotation's inclusive upper bound (360) is accepted: 0 and 360 both
        // denote the same physical angle, and a sender may use either
        // boundary convention.
        let mut rotation_360 = base;
        rotation_360.rotation_degrees = 360.0;
        assert!(rotation_360.validate().is_ok());
    }

    /// A round-tripped `PenEventMsg` still deserializes even when malformed
    /// numerically (JSON has no NaN/Infinity, but an untrusted peer can send
    /// an out-of-range finite value); `validate()` is the required gate.
    #[test]
    fn pen_event_deserializes_out_of_range_value_but_validate_rejects_it() {
        let msg: PenEventMsg = serde_json::from_str(
            r#"{"type":"pen_event","x":0.1,"y":0.9,"pressure":2.0,"tool":"tip"}"#,
        )
        .unwrap();
        assert_eq!(msg.pressure, 2.0);
        assert_eq!(
            msg.validate(),
            Err(PenEventValidationError::OutOfRange("pressure"))
        );
    }

    /// An input-v2 peer never advertises pen capability truth, so a host
    /// must never treat it as authorized for typed pen — the same
    /// unknown-never-authorizes rule already proven for pointer/cursor
    /// capabilities.
    #[test]
    fn input_v2_peer_capabilities_never_authorize_pen() {
        // Exact ClientHelloMsg JSON shape as an input-v2 (pre-pen) peer would
        // have sent it: input_protocol_version = 2 and no pen capability
        // keys at all.
        let legacy_v2_hello: ClientHelloMsg = serde_json::from_str(
            r#"{
                "type":"client_hello","client_name":"old","version":"3",
                "screen_width":1,"screen_height":1,
                "supports_h264":false,"supports_h265":false,"supports_av1":false,
                "supports_yuv444":false,"supports_audio":false,"supports_pen":false,
                "decoder_backend":"","capture_mode":"","picked_monitor_id":-1,
                "picked_monitor_name":"","device_capabilities":{},
                "input_protocol_version":2,
                "input_capabilities":{"absolute_pointer":"available","relative_pointer":"available"}
            }"#,
        )
        .unwrap();
        assert_eq!(legacy_v2_hello.input_protocol_version, 2);
        assert_eq!(
            legacy_v2_hello.input_capabilities.pen,
            InputCapabilityAvailability::Unknown
        );
        assert_eq!(
            legacy_v2_hello.input_capabilities.region_input,
            InputCapabilityAvailability::Unknown
        );
        assert_ne!(
            legacy_v2_hello.input_protocol_version,
            INPUT_PROTOCOL_VERSION
        );
        assert_eq!(INPUT_PROTOCOL_VERSION, 5);
    }

    /// Adding pen fields must not disturb the already-locked mouse/keyboard
    /// legacy compatibility contract.
    #[test]
    fn pen_wire_contract_does_not_change_mouse_or_key_event_defaults() {
        let mouse: MouseMoveMsg =
            serde_json::from_str(r#"{"type":"mouse_move","x":0.1,"y":0.2}"#).unwrap();
        assert_eq!(mouse.server_x, -1);
        assert_eq!(mouse.server_y, -1);
        assert!(mouse.coalescable);

        let key: KeyEventMsg =
            serde_json::from_str(r#"{"type":"key_event","scan_code":65,"pressed":true}"#).unwrap();
        assert_eq!(key.modifiers, 0);
        assert!(!key.coalescable);
    }

    #[test]
    fn tablet_mode_defaults_are_backward_compatible() {
        let hello = ClientHelloMsg::default();
        let json = serde_json::to_value(&hello).unwrap();
        assert!(json.get("tablet_mode_requested").is_none());
        assert!(json.get("tablet_mode_capabilities").is_none());
        assert!(json.get("usb_hard_device").is_none());

        let legacy: ClientHelloMsg = serde_json::from_value(json).unwrap();
        assert_eq!(
            legacy.tablet_mode_requested,
            TabletModeMsg::LocalTermination
        );
    }

    /// #718 R1-05: OUT written counts go only to a Pier that says it reads
    /// them; an older Pier (no key) and a Deck's hello are unchanged.
    #[test]
    fn usb_out_written_is_one_additive_pier_capability() {
        let old_pier: ServerHelloMsg =
            serde_json::from_str(r#"{"type":"server_hello","codec":"h264"}"#).unwrap();
        assert!(!old_pier.usb_out_written_v1());
        let pier = old_pier.clone().with_usb_out_written_v1();
        let back: ServerHelloMsg =
            serde_json::from_str(&serde_json::to_string(&pier).unwrap()).unwrap();
        assert!(back.usb_out_written_v1());
        assert_eq!(
            serde_json::to_value(&back).unwrap()["device_capabilities"][USB_OUT_WRITTEN_CAPABILITY],
            Value::Bool(true)
        );
        // Anything but `true` is an older Pier.
        let mut odd = old_pier;
        odd.device_capabilities
            .insert(USB_OUT_WRITTEN_CAPABILITY.to_owned(), Value::from(1));
        assert!(!odd.usb_out_written_v1());
        let deck = serde_json::to_value(ClientHelloMsg::default()).unwrap();
        assert!(deck["device_capabilities"]
            .get(USB_OUT_WRITTEN_CAPABILITY)
            .is_none());
    }

    /// #713 R3-11: the shared sign-in reader takes only an `auth_response`.
    /// A record of another type with every field of an answer parsed as one
    /// before, and a Pier then routed it by its `method`.
    #[test]
    fn the_sign_in_reader_takes_only_an_auth_response() {
        let answer = AuthResponse::password("artist", "hunter2");
        let text = serde_json::to_string(&answer).unwrap();
        assert!(read_auth_response(&text).is_ok_and(|read| read == answer));
        let mut other = serde_json::to_value(&answer).unwrap();
        other["type"] = Value::from(AUTH_REQUEST);
        let other = other.to_string();
        assert!(serde_json::from_str::<AuthResponse>(&other).is_ok());
        assert_eq!(
            read_auth_response(&other).err(),
            Some(AuthResponseRefusal::AnotherMessage)
        );
        assert_eq!(
            read_auth_response("hunter2").err(),
            Some(AuthResponseRefusal::Malformed(None))
        );
        // An answer that cannot be read is described, never quoted.
        let Err(AuthResponseRefusal::Malformed(Some(rejected))) =
            read_auth_response(r#"{"type":"auth_response","method":"pam","username":"hunter2"}"#)
        else {
            panic!("an incomplete answer is malformed");
        };
        assert!(!rejected.to_string().contains("hunter2"));
    }

    /// b1 re-review R3-11: a relay and the Deck read a host's answer to
    /// the sign-in one way. Only an `auth_result` is one, by its decoded
    /// type; one whose fields cannot be read is malformed, never another
    /// message; a repeated field is read as the Deck's JSON tree reads it.
    #[test]
    fn a_relay_and_the_deck_read_one_auth_result_one_way() {
        let read = |text: &str| read_auth_result(text);
        assert!(read(r#"{"type":"auth_result","success":true}"#).is_ok_and(|r| r.success));
        assert!(read(r#"{"type":"auth\u005fresult","success":true}"#).is_ok_and(|r| r.success));
        assert!(
            read(r#"{"type":"auth_result","success":true,"success":false}"#)
                .is_ok_and(|r| !r.success)
        );
        for malformed in [
            r#"{"type":"auth_result","success":"true"}"#,
            r#"{"type":"auth_result"}"#,
            r#"{"type":"auth_result","success":true,"resume_window_secs":-1}"#,
            "auth_result",
        ] {
            assert!(
                matches!(read(malformed), Err(AuthResultRefusal::Malformed(_))),
                "{malformed}"
            );
        }
        for (other, kind) in [
            (
                r#"{"type":"health_stats","success":true}"#,
                Some("health_stats"),
            ),
            (r#"{"kind":"auth_result","success":true}"#, None),
            (r#"["auth_result",true]"#, None),
        ] {
            assert!(
                matches!(
                    read(other),
                    Err(AuthResultRefusal::AnotherMessage(read_kind))
                        if read_kind.as_deref() == kind
                ),
                "{other}"
            );
        }
        let value = serde_json::json!({"type": AUTH_RESULT, "success": true, "message": "OK"});
        assert!(auth_result_from_value(value).is_ok_and(|r| r.success && r.message == "OK"));
    }

    #[test]
    fn hid_device_forwarding_is_one_additive_capability() {
        // Old peers: neither hello carries it.
        let old_pier: ServerHelloMsg =
            serde_json::from_str(r#"{"type":"server_hello","codec":"h264"}"#).unwrap();
        assert_eq!(old_pier.usb_hid_forward(), UsbHidForward::Unknown);
        assert!(!ClientHelloMsg::default().usb_hid_forward_v1());
        let old_deck = serde_json::to_value(ClientHelloMsg::default()).unwrap();
        assert!(old_deck["device_capabilities"]
            .get(USB_HID_FORWARD_CAPABILITY)
            .is_none());

        // A Pier with forwarding on and off, through the wire and back.
        for (forwarding, expected) in [(true, UsbHidForward::On), (false, UsbHidForward::Off)] {
            let hello = old_pier.clone().with_usb_hid_forward(forwarding);
            let wire = serde_json::to_string(&hello).unwrap();
            let back: ServerHelloMsg = serde_json::from_str(&wire).unwrap();
            assert_eq!(back.usb_hid_forward(), expected);
            assert_eq!(
                serde_json::to_value(&back).unwrap()["device_capabilities"]
                    [USB_HID_FORWARD_CAPABILITY],
                serde_json::Value::Bool(forwarding)
            );
        }

        // A Deck that offers it; an older Pier ignores the unknown key.
        let deck = ClientHelloMsg::default().with_usb_hid_forward_v1();
        let wire = serde_json::to_string(&deck).unwrap();
        let back: ClientHelloMsg = serde_json::from_str(&wire).unwrap();
        assert!(back.usb_hid_forward_v1());
        assert!(!back.usb_hard_v1, "it implies no Hard USB capture");

        // An administrator's passthrough refusal travels as its words;
        // a malformed one is ignored.
        assert_eq!(old_pier.usb_passthrough_disabled(), None);
        let disabled = old_pier
            .clone()
            .with_usb_hid_forward(false)
            .with_usb_passthrough_disabled("USB passthrough is disabled");
        let back: ServerHelloMsg =
            serde_json::from_str(&serde_json::to_string(&disabled).unwrap()).unwrap();
        assert_eq!(
            back.usb_passthrough_disabled(),
            Some("USB passthrough is disabled")
        );
        for bad in [
            "",
            "two\nlines",
            &"x".repeat(MAX_TABLET_MODE_REASON_BYTES + 1),
        ] {
            assert_eq!(
                old_pier
                    .clone()
                    .with_usb_passthrough_disabled(bad)
                    .usb_passthrough_disabled(),
                None
            );
            let mut forged = old_pier.clone();
            forged.device_capabilities.insert(
                USB_PASSTHROUGH_DISABLED_CAPABILITY.to_owned(),
                serde_json::Value::String(bad.to_owned()),
            );
            assert_eq!(forged.usb_passthrough_disabled(), None);
        }

        // Anything but `true` is no offer.
        for value in [r#""yes""#, "1", "null", "{}"] {
            let text = format!(
                r#"{{"type":"server_hello","codec":"h264","device_capabilities":{{"{USB_HID_FORWARD_CAPABILITY}":{value}}}}}"#
            );
            let hello: ServerHelloMsg = serde_json::from_str(&text).unwrap();
            assert_eq!(hello.usb_hid_forward(), UsbHidForward::Off, "{value}");
        }
    }

    #[test]
    fn hard_usb_device_metadata_is_additive_and_exact() {
        let hello = ClientHelloMsg {
            usb_hard_v1: true,
            usb_hard_device: Some(UsbHardDeviceMsg {
                vendor_id: 0x1234,
                product_id: 0x0317,
                bcd_device: 0x0100,
                device_class: 0,
                speed: UsbSpeed::Full,
                hid_report_descriptors: vec![UsbHidReportDescriptorMsg::new(
                    2,
                    arcen_usb_bridge::SYNTHETIC_TABLET_REPORT_DESCRIPTOR,
                )],
                serial_number: None,
            }),
            ..ClientHelloMsg::default()
        };
        let json = serde_json::to_value(&hello).unwrap();
        assert_eq!(json["usb_hard_device"]["vendor_id"], 0x1234);
        assert_eq!(json["usb_hard_device"]["speed"], "full");
        assert_eq!(
            json["usb_hard_device"]["hid_report_descriptors"][0]["descriptor"]
                .as_str()
                .unwrap()
                .get(..8),
            Some("050d0902")
        );
        let decoded = serde_json::from_value::<ClientHelloMsg>(json)
            .unwrap()
            .usb_hard_device
            .unwrap();
        assert_eq!(Some(&decoded), hello.usb_hard_device.as_ref());
        let descriptors = decoded.report_descriptors().unwrap();
        assert_eq!(descriptors[0].interface, 2);
        assert_eq!(
            descriptors[0].descriptor,
            arcen_usb_bridge::SYNTHETIC_TABLET_REPORT_DESCRIPTOR
        );
    }

    #[test]
    fn a_0_15_hard_usb_device_without_descriptors_still_parses_and_round_trips() {
        let legacy = r#"{"vendor_id":1386,"product_id":791,"bcd_device":256,"device_class":0,"speed":"full"}"#;
        let device: UsbHardDeviceMsg = serde_json::from_str(legacy).unwrap();
        assert!(device.hid_report_descriptors.is_empty());
        assert!(device.report_descriptors().unwrap().is_empty());
        assert_eq!(serde_json::to_string(&device).unwrap(), legacy);
    }

    #[test]
    fn malformed_report_descriptor_claims_are_refused_whole() {
        let mut device = UsbHardDeviceMsg {
            vendor_id: 0,
            product_id: 0,
            bcd_device: 0,
            device_class: 0,
            speed: UsbSpeed::High,
            hid_report_descriptors: vec![
                UsbHidReportDescriptorMsg::new(0, &[0x05, 0x0d]),
                UsbHidReportDescriptorMsg {
                    interface: 1,
                    descriptor: "0g".to_owned(),
                },
            ],
            serial_number: None,
        };
        assert_eq!(
            device.report_descriptors(),
            Err(UsbHidReportDescriptorError::NotHex(1))
        );
        device.hid_report_descriptors[1].descriptor = "abc".to_owned();
        assert_eq!(
            device.report_descriptors(),
            Err(UsbHidReportDescriptorError::NotHex(1))
        );
        device.hid_report_descriptors[1].descriptor =
            "00".repeat(arcen_usb_bridge::MAX_HID_REPORT_DESCRIPTOR_BYTES + 1);
        assert_eq!(
            device.report_descriptors(),
            Err(UsbHidReportDescriptorError::TooLarge(1))
        );
        device.hid_report_descriptors =
            vec![UsbHidReportDescriptorMsg::new(0, &[1]); arcen_usb_bridge::MAX_INTERFACES + 1];
        assert_eq!(
            device.report_descriptors(),
            Err(UsbHidReportDescriptorError::TooMany)
        );
        let upper = UsbHidReportDescriptorMsg {
            interface: 3,
            descriptor: "0D0A".to_owned(),
        };
        assert_eq!(upper.decode().unwrap().descriptor, vec![0x0d, 0x0a]);
    }

    /// 0.15 Decks and Piers spell the native tablet mode `wacom_usb_bridge`.
    /// The vendor-neutral Rust name must keep reading and writing exactly
    /// that, so mixed 0.15/0.16 pairs negotiate unchanged.
    #[test]
    fn native_tablet_mode_keeps_the_0_15_wire_token() {
        assert_eq!(
            serde_json::to_string(&TabletModeMsg::UsbTabletBridge).unwrap(),
            r#""wacom_usb_bridge""#
        );
        assert_eq!(
            serde_json::from_str::<TabletModeMsg>(r#""wacom_usb_bridge""#).unwrap(),
            TabletModeMsg::UsbTabletBridge
        );
        assert_eq!(
            serde_json::from_str::<TabletModeMsg>(r#""usb_tablet_bridge""#).unwrap(),
            TabletModeMsg::UsbTabletBridge
        );

        let capabilities_0_15 = r#"{"local_termination":"available","wacom_usb_bridge":"unavailable","disabled_mouse_compat":"available"}"#;
        let capabilities: TabletModeCapabilitiesMsg =
            serde_json::from_str(capabilities_0_15).unwrap();
        assert_eq!(
            capabilities.usb_tablet_bridge,
            InputCapabilityAvailability::Unavailable
        );
        assert_eq!(
            serde_json::to_string(&capabilities).unwrap(),
            capabilities_0_15
        );
        let neutral: TabletModeCapabilitiesMsg = serde_json::from_str(
            r#"{"local_termination":"available","usb_tablet_bridge":"available"}"#,
        )
        .unwrap();
        assert_eq!(
            neutral.usb_tablet_bridge,
            InputCapabilityAvailability::Available
        );

        let result_0_15 = r#"{"type":"tablet_mode_result","requested":"wacom_usb_bridge","active":"disabled_mouse_compat","accepted":false,"reason":"unavailable","reconnect_required":true}"#;
        let result: TabletModeResultMsg = serde_json::from_str(result_0_15).unwrap();
        assert_eq!(result.requested, TabletModeMsg::UsbTabletBridge);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&serde_json::to_string(&result).unwrap())
                .unwrap(),
            serde_json::from_str::<serde_json::Value>(result_0_15).unwrap()
        );
    }

    #[test]
    fn a_0_15_client_hello_requesting_native_tablet_round_trips() {
        let hello = ClientHelloMsg {
            tablet_mode_requested: TabletModeMsg::UsbTabletBridge,
            tablet_mode_capabilities: TabletModeCapabilitiesMsg {
                local_termination: InputCapabilityAvailability::Available,
                usb_tablet_bridge: InputCapabilityAvailability::Available,
                disabled_mouse_compat: InputCapabilityAvailability::Available,
            },
            ..ClientHelloMsg::default()
        };
        let json = serde_json::to_value(&hello).unwrap();
        assert_eq!(json["tablet_mode_requested"], "wacom_usb_bridge");
        assert_eq!(
            json["tablet_mode_capabilities"]["wacom_usb_bridge"],
            "available"
        );
        assert!(json["tablet_mode_capabilities"]
            .get("usb_tablet_bridge")
            .is_none());
        let back: ClientHelloMsg = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(back.tablet_mode_requested, TabletModeMsg::UsbTabletBridge);
        assert_eq!(serde_json::to_value(&back).unwrap(), json);
    }

    #[test]
    fn legacy_input_v3_pen_capability_authorizes_only_local_termination() {
        let legacy = ClientHelloMsg {
            input_protocol_version: PEN_INPUT_PROTOCOL_VERSION,
            input_capabilities: InputCapabilitiesMsg {
                pen: InputCapabilityAvailability::Available,
                ..InputCapabilitiesMsg::default()
            },
            tablet_mode_capabilities: TabletModeCapabilitiesMsg::default(),
            ..ClientHelloMsg::default()
        };
        let effective = legacy.effective_tablet_mode_capabilities();
        assert_eq!(
            effective.local_termination,
            InputCapabilityAvailability::Available
        );
        assert_eq!(
            effective.usb_tablet_bridge,
            InputCapabilityAvailability::Unknown
        );

        let explicit_unavailable = ClientHelloMsg {
            tablet_mode_capabilities: TabletModeCapabilitiesMsg {
                local_termination: InputCapabilityAvailability::Unavailable,
                ..TabletModeCapabilitiesMsg::default()
            },
            ..legacy
        };
        assert_eq!(
            explicit_unavailable
                .effective_tablet_mode_capabilities()
                .local_termination,
            InputCapabilityAvailability::Unavailable
        );
    }

    #[test]
    fn tablet_mode_reason_rejects_overlong_strings() {
        let too_long = "x".repeat(MAX_TABLET_MODE_REASON_BYTES + 1);
        assert_eq!(
            TabletModeReason::try_from(too_long),
            Err(TabletModeReasonError::TooLong)
        );
    }

    #[test]
    fn cursor_shape_msg_default_type_field_is_cursor_shape() {
        let msg = CursorShapeMsg::default();
        assert_eq!(msg.msg_type, CURSOR_SHAPE);
        assert_eq!(msg.shape, CursorShapeKind::Default);
        assert_eq!(msg.sequence, 0);
    }

    #[test]
    fn cursor_shape_msg_round_trips_through_json() {
        let msg = CursorShapeMsg {
            msg_type: CURSOR_SHAPE.to_owned(),
            shape: CursorShapeKind::ResizeNs,
            sequence: 7,
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["type"], CURSOR_SHAPE);
        assert_eq!(json["shape"], "resize_ns");
        assert_eq!(json["sequence"], 7);
        let round_tripped: CursorShapeMsg = serde_json::from_value(json).unwrap();
        assert_eq!(round_tripped, msg);
    }

    #[test]
    fn cursor_shape_kind_defaults_to_default_on_unknown_variant() {
        // An older client receiving a shape added by a newer host must fall
        // back to Default rather than failing to deserialise the whole message.
        let json = serde_json::json!({"type": "cursor_shape", "shape": "totally_new_shape_2099", "sequence": 1});
        let msg: CursorShapeMsg = serde_json::from_value(json).unwrap();
        assert_eq!(msg.shape, CursorShapeKind::Default);
    }

    #[test]
    fn cursor_shape_kind_all_variants_serialise_as_snake_case() {
        let pairs = [
            (CursorShapeKind::Default, "default"),
            (CursorShapeKind::Text, "text"),
            (CursorShapeKind::ResizeNs, "resize_ns"),
            (CursorShapeKind::ResizeEw, "resize_ew"),
            (CursorShapeKind::ResizeNwse, "resize_nwse"),
            (CursorShapeKind::ResizeNesw, "resize_nesw"),
            (CursorShapeKind::ResizeAll, "resize_all"),
            (CursorShapeKind::Pointer, "pointer"),
            (CursorShapeKind::Crosshair, "crosshair"),
            (CursorShapeKind::Grab, "grab"),
            (CursorShapeKind::Grabbing, "grabbing"),
            (CursorShapeKind::ZoomIn, "zoom_in"),
            (CursorShapeKind::ZoomOut, "zoom_out"),
            (CursorShapeKind::Wait, "wait"),
            (CursorShapeKind::Progress, "progress"),
            (CursorShapeKind::Help, "help"),
            (CursorShapeKind::NotAllowed, "not_allowed"),
            (CursorShapeKind::Hidden, "hidden"),
        ];
        for (kind, expected) in pairs {
            let json = serde_json::to_value(kind).unwrap();
            assert_eq!(json, expected, "{kind:?} did not serialise as {expected}");
            let round_tripped: CursorShapeKind = serde_json::from_value(json).unwrap();
            assert_eq!(round_tripped, kind);
        }
    }

    #[test]
    fn several_usb_devices_each_have_their_own_records_and_old_peers_take_one() {
        // An older Pier says nothing: one device, in the hello.
        let old_pier: ServerHelloMsg =
            serde_json::from_str(r#"{"type":"server_hello","codec":"h264"}"#).unwrap();
        assert_eq!(old_pier.usb_hard_devices_max(), 1);
        assert!(!old_pier.usb_hard_devices_v1());
        let pier = old_pier.clone().with_usb_hard_devices(16);
        assert!(pier.usb_hard_devices_v1());
        let back: ServerHelloMsg =
            serde_json::from_value(serde_json::to_value(&pier).unwrap()).unwrap();
        assert_eq!(back.usb_hard_devices_max(), 16);
        for (value, max) in [
            (serde_json::json!(0), 1),
            (serde_json::json!(true), 1),
            (serde_json::json!(4), 4),
            (
                serde_json::json!(1_000),
                usize::from(arcen_usb_bridge::MAX_HID_FORWARD_DEVICES),
            ),
        ] {
            let mut hello = old_pier.clone();
            hello
                .device_capabilities
                .insert(USB_HARD_DEVICES_CAPABILITY.to_owned(), value.clone());
            assert_eq!(hello.usb_hard_devices_max(), max, "{value}");
        }
        assert!(!ClientHelloMsg::default().usb_hard_devices_v1());
        let deck = ClientHelloMsg::default().with_usb_hard_devices_v1();
        let back: ClientHelloMsg =
            serde_json::from_value(serde_json::to_value(&deck).unwrap()).unwrap();
        assert!(back.usb_hard_devices_v1());

        let pad = UsbHardDeviceMsg {
            vendor_id: 0x054C,
            product_id: 0x0CE6,
            bcd_device: 0x0100,
            device_class: 0,
            speed: UsbSpeed::Full,
            hid_report_descriptors: vec![UsbHidReportDescriptorMsg::new(3, &[0x05, 0x01])],
            serial_number: Some("A1B2C3".to_owned()),
        };
        let attach = UsbDeviceAttachMsg::new(2, pad.clone(), "ticked for this host");
        let json = serde_json::to_value(&attach).unwrap();
        assert_eq!(json["type"], USB_DEVICE_ATTACH);
        assert_eq!(json["device"], 2);
        assert_eq!(json["usb_device"]["serial_number"], "A1B2C3");
        assert_eq!(
            serde_json::from_value::<UsbDeviceAttachMsg>(json).unwrap(),
            attach
        );
        let detach = UsbDeviceDetachMsg::new(2, "given back to this Mac");
        let json = serde_json::to_value(&detach).unwrap();
        assert_eq!(json["type"], USB_DEVICE_DETACH);
        assert_eq!(
            serde_json::from_value::<UsbDeviceDetachMsg>(json).unwrap(),
            detach
        );
        let generation = NonZeroU64::new(0xDEAD_BEEF_0000_0001).unwrap();
        let attached = UsbDeviceResultMsg::attached(2, &pad, generation);
        let json = serde_json::to_value(&attached).unwrap();
        assert_eq!(json["type"], USB_DEVICE_RESULT);
        assert_eq!(json["generation"], 0xDEAD_BEEF_0000_0001_u64);
        assert_eq!(
            serde_json::from_value::<UsbDeviceResultMsg>(json).unwrap(),
            attached
        );
        let refused = UsbDeviceResultMsg::refused(2, &pad, &format!("{}\n", "x".repeat(400)));
        assert!(!refused.accepted);
        assert_eq!(refused.generation, None);
        assert_eq!(refused.reason.as_str().len(), MAX_TABLET_MODE_REASON_BYTES);
        let json = serde_json::to_value(&refused).unwrap();
        assert!(json.get("generation").is_none());
        assert_eq!(
            DeckUsbDeviceRecord::parse(&serde_json::to_string(&attach).unwrap()),
            Some(DeckUsbDeviceRecord::Attach(attach.clone()))
        );
        assert_eq!(
            DeckUsbDeviceRecord::parse(&serde_json::to_string(&detach).unwrap()),
            Some(DeckUsbDeviceRecord::Detach(detach.clone()))
        );
        assert_eq!(
            DeckUsbDeviceRecord::parse(r#"{"type":"usb_device_attach","device":"x"}"#),
            Some(DeckUsbDeviceRecord::Malformed)
        );
        assert_eq!(
            DeckUsbDeviceRecord::parse(r#"{"type":"clipboard_data"}"#),
            None
        );
        assert_eq!(DeckUsbDeviceRecord::parse("not json"), None);
        // Every record rides the bulk lane, in order with the URB frames.
        for record in [
            serde_json::to_string(&attach).unwrap(),
            serde_json::to_string(&detach).unwrap(),
            serde_json::to_string(&attached).unwrap(),
        ] {
            assert_eq!(
                crate::lanes::lane_for_session_text(&record),
                crate::lanes::LaneRole::BulkAux
            );
        }
    }

    #[test]
    fn a_serial_number_tells_identical_devices_apart_and_a_bad_one_counts_as_none() {
        let mut device = UsbHardDeviceMsg {
            vendor_id: 1,
            product_id: 2,
            bcd_device: 3,
            device_class: 0,
            speed: UsbSpeed::Full,
            hid_report_descriptors: Vec::new(),
            serial_number: None,
        };
        let legacy: UsbHardDeviceMsg = serde_json::from_value(serde_json::json!({
            "vendor_id": 1, "product_id": 2, "bcd_device": 3, "device_class": 0, "speed": "full"
        }))
        .unwrap();
        assert_eq!(legacy, device);
        assert!(serde_json::to_value(&device)
            .unwrap()
            .get("serial_number")
            .is_none());
        assert_eq!(device.serial(), None);
        device.serial_number = Some("0001".to_owned());
        assert_eq!(device.serial(), Some("0001"));
        for bad in [
            String::new(),
            "a\u{7}b".to_owned(),
            "x".repeat(MAX_USB_SERIAL_CHARS + 1),
        ] {
            device.serial_number = Some(bad);
            assert_eq!(device.serial(), None);
        }
    }
}
