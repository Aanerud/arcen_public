// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Clipboard policy, sequence, echo-suppression, and raster contracts.

pub mod bridge;
pub mod check;
pub mod eligibility;
pub mod formats;
pub(crate) mod image;
pub mod latest;
pub mod relay;
mod repeat;

pub use repeat::{REPEATED_COPY_WINDOW, RepeatedCopyFilter};

pub use image::{
    ClipboardImageError, ImageInfo, ImageLimits, dib_to_png, dibv5_to_png, png_to_dibv5,
    validate_png,
};

use serde::{Deserialize, Serialize};
use std::error::Error;
use std::fmt::{Debug, Display, Formatter};

/// Default host-authoritative clipboard transfer limit.
pub const DEFAULT_CLIPBOARD_BYTES: usize = 8 * 1024 * 1024;
/// Absolute encoded transfer ceiling accepted by protocol v1: the wire's own
/// constant, not a second copy of it.
pub use arcen_protocol::wire::HARD_MAX_CLIPBOARD_BYTES;
/// Absolute decoded RGBA/BGRA raster ceiling.
pub const MAX_DECODED_IMAGE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum accepted width or height.
pub const MAX_IMAGE_DIMENSION: u32 = 8192;
/// Fixed byte length of an encoded echo marker.
pub const ECHO_MARKER_BYTES: usize = 24;

/// Directions permitted by the authoritative host policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardDirection {
    /// Permit both transfer directions.
    #[default]
    Both,
    /// Permit Deck-to-Pier transfers only.
    ClientToHost,
    /// Permit Pier-to-Deck transfers only.
    HostToClient,
    /// Disable clipboard redirection.
    Disabled,
}

/// Content kinds permitted by the authoritative host policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardContent {
    /// Permit text and PNG images.
    #[default]
    All,
    /// Permit UTF-8 text only.
    Text,
    /// Permit PNG images only.
    Image,
}

/// Direction of one clipboard transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardFlow {
    /// Deck to Pier.
    ClientToHost,
    /// Pier to Deck.
    HostToClient,
}

/// Normalized wire content kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardKind {
    /// UTF-8 text bytes.
    TextUtf8,
    /// PNG image bytes.
    ImagePng,
}

impl From<arcen_protocol::messages::ClipboardContentKind> for ClipboardKind {
    fn from(kind: arcen_protocol::messages::ClipboardContentKind) -> Self {
        match kind {
            arcen_protocol::messages::ClipboardContentKind::TextUtf8 => Self::TextUtf8,
            arcen_protocol::messages::ClipboardContentKind::ImagePng => Self::ImagePng,
        }
    }
}

impl From<ClipboardKind> for arcen_protocol::messages::ClipboardContentKind {
    fn from(kind: ClipboardKind) -> Self {
        match kind {
            ClipboardKind::TextUtf8 => Self::TextUtf8,
            ClipboardKind::ImagePng => Self::ImagePng,
        }
    }
}

/// Validated host-authoritative clipboard policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardPolicy {
    /// Permitted direction.
    pub direction: ClipboardDirection,
    /// Permitted content.
    pub content: ClipboardContent,
    /// Maximum encoded transfer bytes.
    pub max_bytes: usize,
}

impl ClipboardPolicy {
    /// Constructs a policy with a transfer limit in `1..=20 MiB`.
    ///
    /// # Errors
    ///
    /// Returns [`ClipboardPolicyError::InvalidMaximum`] when `max_bytes` is
    /// outside the supported range.
    pub const fn new(
        direction: ClipboardDirection,
        content: ClipboardContent,
        max_bytes: usize,
    ) -> Result<Self, ClipboardPolicyError> {
        if max_bytes == 0 || max_bytes > HARD_MAX_CLIPBOARD_BYTES {
            return Err(ClipboardPolicyError::InvalidMaximum { max_bytes });
        }
        Ok(Self {
            direction,
            content,
            max_bytes,
        })
    }

    /// Returns whether the policy permits this direction and kind.
    #[must_use]
    pub const fn allows(self, flow: ClipboardFlow, kind: ClipboardKind) -> bool {
        let direction_allowed = matches!(
            (self.direction, flow),
            (ClipboardDirection::Both, _)
                | (
                    ClipboardDirection::ClientToHost,
                    ClipboardFlow::ClientToHost
                )
                | (
                    ClipboardDirection::HostToClient,
                    ClipboardFlow::HostToClient
                )
        );
        let content_allowed = matches!(
            (self.content, kind),
            (ClipboardContent::All, _)
                | (ClipboardContent::Text, ClipboardKind::TextUtf8)
                | (ClipboardContent::Image, ClipboardKind::ImagePng)
        );
        direction_allowed && content_allowed
    }

    /// Checks direction, content, and encoded size before a boundary crossing.
    ///
    /// # Errors
    ///
    /// Returns a bounded policy reason when the transfer is not permitted.
    pub const fn check_size(
        self,
        flow: ClipboardFlow,
        kind: ClipboardKind,
        bytes: usize,
    ) -> Result<(), ClipboardPolicyError> {
        if matches!(self.direction, ClipboardDirection::Disabled) {
            return Err(ClipboardPolicyError::Disabled);
        }
        if !matches!(
            (self.direction, flow),
            (ClipboardDirection::Both, _)
                | (
                    ClipboardDirection::ClientToHost,
                    ClipboardFlow::ClientToHost
                )
                | (
                    ClipboardDirection::HostToClient,
                    ClipboardFlow::HostToClient
                )
        ) {
            return Err(ClipboardPolicyError::DirectionNotAllowed);
        }
        if !matches!(
            (self.content, kind),
            (ClipboardContent::All, _)
                | (ClipboardContent::Text, ClipboardKind::TextUtf8)
                | (ClipboardContent::Image, ClipboardKind::ImagePng)
        ) {
            return Err(ClipboardPolicyError::ContentNotAllowed);
        }
        if bytes > self.max_bytes {
            return Err(ClipboardPolicyError::TooLarge {
                bytes,
                maximum: self.max_bytes,
            });
        }
        Ok(())
    }

    /// Borrows the largest valid UTF-8 prefix within the configured limit.
    ///
    /// Direction and content authorization remain explicit through
    /// [`Self::allows`] or [`Self::check_size`].
    #[must_use]
    pub fn prepare_text(self, _flow: ClipboardFlow, text: &str) -> ClipboardText<'_> {
        if text.len() <= self.max_bytes {
            return ClipboardText {
                text,
                truncated: false,
            };
        }
        let mut end = self.max_bytes;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        ClipboardText {
            text: &text[..end],
            truncated: true,
        }
    }
}

impl Default for ClipboardPolicy {
    fn default() -> Self {
        Self {
            direction: ClipboardDirection::Both,
            content: ClipboardContent::All,
            max_bytes: DEFAULT_CLIPBOARD_BYTES,
        }
    }
}

/// Borrowed policy-prepared text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardText<'a> {
    /// Borrowed UTF-8 prefix.
    pub text: &'a str,
    /// Whether bytes were removed.
    pub truncated: bool,
}

/// Clipboard policy validation failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardPolicyError {
    /// Configured maximum is outside `1..=20 MiB`.
    InvalidMaximum { max_bytes: usize },
    /// Clipboard redirection is disabled.
    Disabled,
    /// Transfer direction is disallowed.
    DirectionNotAllowed,
    /// Content kind is disallowed.
    ContentNotAllowed,
    /// Encoded transfer exceeds policy.
    TooLarge { bytes: usize, maximum: usize },
}

impl Display for ClipboardPolicyError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidMaximum { max_bytes } => {
                write!(formatter, "invalid clipboard maximum: {max_bytes}")
            }
            Self::Disabled => formatter.write_str("clipboard redirection disabled"),
            Self::DirectionNotAllowed => formatter.write_str("clipboard direction not allowed"),
            Self::ContentNotAllowed => formatter.write_str("clipboard content not allowed"),
            Self::TooLarge { bytes, maximum } => {
                write!(
                    formatter,
                    "clipboard item has {bytes} bytes; maximum is {maximum}"
                )
            }
        }
    }
}

impl Error for ClipboardPolicyError {}

/// Monotonic nonzero sequence gate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClipboardSequenceGate {
    last: u64,
}

impl ClipboardSequenceGate {
    /// Accepts only a nonzero sequence newer than every previously accepted one.
    pub const fn accept(&mut self, sequence: u64) -> bool {
        if sequence == 0 || sequence <= self.last {
            return false;
        }
        self.last = sequence;
        true
    }

    /// Returns the latest accepted sequence, or zero before the first acceptance.
    #[must_use]
    pub const fn last(self) -> u64 {
        self.last
    }
}

/// Session-scoped loop-suppression token.
///
/// This value is not a credential and provides no authentication. Its `Debug`
/// output is always redacted to prevent accidental logging.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct EchoToken(pub [u8; 16]);

impl Debug for EchoToken {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("EchoToken([redacted])")
    }
}

/// Fixed endpoint marker attached to an injected clipboard item.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct EchoMarker {
    /// Session token.
    pub token: EchoToken,
    /// Nonzero injected sequence.
    pub sequence: u64,
}

impl EchoMarker {
    /// Encodes the fixed 24-byte token-plus-big-endian-sequence marker.
    #[must_use]
    pub fn encode(self) -> [u8; ECHO_MARKER_BYTES] {
        let mut encoded = [0u8; ECHO_MARKER_BYTES];
        encoded[..16].copy_from_slice(&self.token.0);
        encoded[16..].copy_from_slice(&self.sequence.to_be_bytes());
        encoded
    }

    /// Decodes a fixed marker and rejects zero sequences.
    #[must_use]
    pub fn decode(encoded: &[u8]) -> Option<Self> {
        if encoded.len() != ECHO_MARKER_BYTES {
            return None;
        }
        let mut token = [0u8; 16];
        token.copy_from_slice(&encoded[..16]);
        let sequence = u64::from_be_bytes(encoded[16..].try_into().ok()?);
        (sequence != 0).then_some(Self {
            token: EchoToken(token),
            sequence,
        })
    }
}

impl Debug for EchoMarker {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EchoMarker")
            .field("token", &"[redacted]")
            .field("sequence", &self.sequence)
            .finish()
    }
}

/// Tracks the one local injection eligible for echo suppression.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct EchoSuppressor {
    token: EchoToken,
    injected_sequence: Option<u64>,
}

impl EchoSuppressor {
    /// Creates a suppressor for one session.
    #[must_use]
    pub const fn new(token: EchoToken) -> Self {
        Self {
            token,
            injected_sequence: None,
        }
    }

    /// Records a nonzero injected sequence and returns its marker.
    #[must_use]
    pub fn mark_injected(&mut self, sequence: u64) -> Option<EchoMarker> {
        if sequence == 0 {
            return None;
        }
        self.injected_sequence = Some(sequence);
        Some(EchoMarker {
            token: self.token,
            sequence,
        })
    }

    /// Returns true only for this session's currently injected item.
    #[must_use]
    pub fn should_suppress(self, marker: EchoMarker) -> bool {
        marker.token == self.token && self.injected_sequence == Some(marker.sequence)
    }

    /// Clears suppression state when ownership changes or the session ends.
    pub fn clear(&mut self) {
        self.injected_sequence = None;
    }
}

impl Debug for EchoSuppressor {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EchoSuppressor")
            .field("token", &"[redacted]")
            .field("injected_sequence", &self.injected_sequence)
            .finish()
    }
}

/// A host policy narrowed by what the client actually asked for.
///
/// The host's configuration says what it is willing to carry; the client's
/// hello says what it wants carried. Serving the intersection is the whole
/// point, and a host that consults only its own half reads the local
/// pasteboard and puts it on the wire for a user who switched clipboard off.
/// The receiver discarding it afterwards is not a defence — the contents have
/// already left the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardNegotiation {
    policy: ClipboardPolicy,
    text: ClipboardDirections,
    image: ClipboardDirections,
}

/// Which way one kind of clipboard content may travel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ClipboardDirections {
    /// The client may paste into the host.
    pub client_to_host: bool,
    /// The host may paste into the client.
    pub host_to_client: bool,
}

impl ClipboardDirections {
    /// Both directions.
    #[must_use]
    pub const fn both() -> Self {
        Self {
            client_to_host: true,
            host_to_client: true,
        }
    }

    /// Whether this flow is permitted.
    #[must_use]
    pub const fn allows(self, flow: ClipboardFlow) -> bool {
        match flow {
            ClipboardFlow::ClientToHost => self.client_to_host,
            ClipboardFlow::HostToClient => self.host_to_client,
        }
    }
}

/// What a client said it wants its clipboard to carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardRequest {
    /// The clipboard protocol version the client speaks.
    pub protocol_version: u16,
    /// Which directions may carry text.
    pub text: ClipboardDirections,
    /// Which directions may carry images.
    pub image: ClipboardDirections,
}

impl ClipboardRequest {
    /// What a client hello asks the clipboard to carry.
    #[must_use]
    pub const fn from_hello(hello: &arcen_protocol::messages::ClientHelloMsg) -> Self {
        Self {
            protocol_version: hello.clipboard_protocol_version,
            text: ClipboardDirections {
                client_to_host: hello.clipboard_text_c2s,
                host_to_client: hello.clipboard_text_s2c,
            },
            image: ClipboardDirections {
                client_to_host: hello.clipboard_image_c2s,
                host_to_client: hello.clipboard_image_s2c,
            },
        }
    }
}

impl ClipboardNegotiation {
    /// Narrows a host policy by the client's request.
    ///
    /// Returns `None` when this session carries no clipboard at all: the host
    /// is not eligible, the protocol versions differ, the host has it
    /// disabled, or the intersection is empty. A `None` here must mean no
    /// pasteboard is read and nothing is sent.
    #[must_use]
    pub fn resolve(
        policy: ClipboardPolicy,
        eligible: bool,
        request: ClipboardRequest,
    ) -> Option<Self> {
        if !eligible
            || request.protocol_version != arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION
            || matches!(policy.direction, ClipboardDirection::Disabled)
        {
            return None;
        }
        let resolved = Self {
            policy,
            text: request.text,
            image: request.image,
        };
        (resolved.allows(ClipboardFlow::ClientToHost, ClipboardKind::TextUtf8)
            || resolved.allows(ClipboardFlow::ClientToHost, ClipboardKind::ImagePng)
            || resolved.allows(ClipboardFlow::HostToClient, ClipboardKind::TextUtf8)
            || resolved.allows(ClipboardFlow::HostToClient, ClipboardKind::ImagePng))
        .then_some(resolved)
    }

    /// Returns the host policy this negotiation narrowed.
    #[must_use]
    pub const fn policy(self) -> ClipboardPolicy {
        self.policy
    }

    /// Whether this flow and content kind may cross.
    #[must_use]
    pub fn allows(self, flow: ClipboardFlow, kind: ClipboardKind) -> bool {
        if !self.policy.allows(flow, kind) {
            return false;
        }
        match kind {
            ClipboardKind::TextUtf8 => self.text.allows(flow),
            ClipboardKind::ImagePng => self.image.allows(flow),
        }
    }
}

/// Renders a policy as the wire message that advertises it.
///
/// This is pure mapping between two shared vocabularies, so it lives here
/// rather than in a host. Every Pier must describe its clipboard policy to a
/// Deck, and a platform-local copy of this translation is how two hosts end up
/// advertising different policies for the same configuration.
#[must_use]
pub fn policy_message(policy: ClipboardPolicy) -> arcen_protocol::messages::ClipboardPolicyMsg {
    use arcen_protocol::messages::{
        CLIPBOARD_PROTOCOL_VERSION, ClipboardContentMsg, ClipboardDirectionMsg, ClipboardPolicyMsg,
    };

    ClipboardPolicyMsg {
        protocol_version: CLIPBOARD_PROTOCOL_VERSION,
        direction: match policy.direction {
            ClipboardDirection::Both => ClipboardDirectionMsg::Both,
            ClipboardDirection::ClientToHost => ClipboardDirectionMsg::ClientToHost,
            ClipboardDirection::HostToClient => ClipboardDirectionMsg::HostToClient,
            ClipboardDirection::Disabled => ClipboardDirectionMsg::Disabled,
        },
        content: match policy.content {
            ClipboardContent::All => ClipboardContentMsg::All,
            ClipboardContent::Text => ClipboardContentMsg::Text,
            ClipboardContent::Image => ClipboardContentMsg::Image,
        },
        // A validated policy always fits, but saturating keeps a
        // misconfiguration from taking down a session.
        max_bytes: u32::try_from(policy.max_bytes).unwrap_or(u32::MAX),
    }
}

/// Reads a policy back from the wire message that advertised it: the inverse
/// of [`policy_message`], used where a trusted parent hands a policy to a
/// helper.
///
/// # Errors
///
/// [`ClipboardPolicyError::InvalidMaximum`] when the maximum is outside the
/// supported range or the version is not v1 (reported as an invalid maximum
/// of zero, because nothing can cross).
pub fn policy_from_message(
    message: arcen_protocol::messages::ClipboardPolicyMsg,
) -> Result<ClipboardPolicy, ClipboardPolicyError> {
    use arcen_protocol::messages::{ClipboardContentMsg, ClipboardDirectionMsg};

    if !message.is_v1() {
        return Err(ClipboardPolicyError::InvalidMaximum { max_bytes: 0 });
    }
    let direction = match message.direction {
        ClipboardDirectionMsg::Both => ClipboardDirection::Both,
        ClipboardDirectionMsg::ClientToHost => ClipboardDirection::ClientToHost,
        ClipboardDirectionMsg::HostToClient => ClipboardDirection::HostToClient,
        ClipboardDirectionMsg::Disabled => ClipboardDirection::Disabled,
    };
    let content = match message.content {
        ClipboardContentMsg::All => ClipboardContent::All,
        ClipboardContentMsg::Text => ClipboardContent::Text,
        ClipboardContentMsg::Image => ClipboardContent::Image,
    };
    let max_bytes = usize::try_from(message.max_bytes).unwrap_or(usize::MAX);
    ClipboardPolicy::new(direction, content, max_bytes)
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_policy_survives_the_round_trip_through_its_message() {
        for direction in [
            ClipboardDirection::Both,
            ClipboardDirection::ClientToHost,
            ClipboardDirection::HostToClient,
            ClipboardDirection::Disabled,
        ] {
            for content in [
                ClipboardContent::All,
                ClipboardContent::Text,
                ClipboardContent::Image,
            ] {
                let policy = ClipboardPolicy::new(direction, content, 1234).unwrap();
                assert_eq!(policy_from_message(policy_message(policy)), Ok(policy));
            }
        }
        let mut message = policy_message(ClipboardPolicy::default());
        message.protocol_version += 1;
        assert!(policy_from_message(message).is_err());
    }

    #[test]
    fn a_hello_maps_onto_a_request_field_by_field() {
        let hello = arcen_protocol::messages::ClientHelloMsg {
            clipboard_protocol_version: arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION,
            clipboard_text_c2s: true,
            clipboard_image_s2c: true,
            ..arcen_protocol::messages::ClientHelloMsg::default()
        };
        let request = ClipboardRequest::from_hello(&hello);
        assert!(request.text.client_to_host && !request.text.host_to_client);
        assert!(!request.image.client_to_host && request.image.host_to_client);
    }

    #[test]
    fn a_client_that_switched_the_clipboard_off_gets_no_clipboard() {
        // The host reading its own pasteboard and putting it on the wire for a
        // user who disabled clipboard is the failure this exists to prevent.
        // The Deck discarding it afterwards is not a defence: the contents
        // have already left the machine.
        let off = ClipboardRequest {
            protocol_version: arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION,
            text: ClipboardDirections::default(),
            image: ClipboardDirections::default(),
        };
        assert!(ClipboardNegotiation::resolve(ClipboardPolicy::default(), true, off).is_none());
    }

    #[test]
    fn each_direction_is_narrowed_on_its_own() {
        let text_out_only = ClipboardRequest {
            protocol_version: arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION,
            text: ClipboardDirections {
                client_to_host: false,
                host_to_client: true,
            },
            image: ClipboardDirections::default(),
        };
        let resolved =
            ClipboardNegotiation::resolve(ClipboardPolicy::default(), true, text_out_only)
                .expect("one direction is still a clipboard");
        assert!(resolved.allows(ClipboardFlow::HostToClient, ClipboardKind::TextUtf8));
        assert!(!resolved.allows(ClipboardFlow::ClientToHost, ClipboardKind::TextUtf8));
        assert!(!resolved.allows(ClipboardFlow::HostToClient, ClipboardKind::ImagePng));
    }

    #[test]
    fn a_version_the_host_does_not_speak_carries_nothing() {
        let mismatched = ClipboardRequest {
            protocol_version: arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION + 1,
            text: ClipboardDirections::both(),
            image: ClipboardDirections::both(),
        };
        assert!(
            ClipboardNegotiation::resolve(ClipboardPolicy::default(), true, mismatched).is_none()
        );
    }

    #[test]
    fn an_ineligible_host_carries_nothing_however_willing_the_client_is() {
        let everything = ClipboardRequest {
            protocol_version: arcen_protocol::messages::CLIPBOARD_PROTOCOL_VERSION,
            text: ClipboardDirections::both(),
            image: ClipboardDirections::both(),
        };
        assert!(
            ClipboardNegotiation::resolve(ClipboardPolicy::default(), false, everything).is_none()
        );
    }
    use super::*;

    #[test]
    fn policy_matrix_is_exact() {
        let directions = [
            ClipboardDirection::Both,
            ClipboardDirection::ClientToHost,
            ClipboardDirection::HostToClient,
            ClipboardDirection::Disabled,
        ];
        let contents = [
            ClipboardContent::All,
            ClipboardContent::Text,
            ClipboardContent::Image,
        ];
        let flows = [ClipboardFlow::ClientToHost, ClipboardFlow::HostToClient];
        let kinds = [ClipboardKind::TextUtf8, ClipboardKind::ImagePng];

        for direction in directions {
            for content in contents {
                let policy = ClipboardPolicy::new(direction, content, 64).expect("valid policy");
                for flow in flows {
                    for kind in kinds {
                        let direction_allowed = matches!(
                            (direction, flow),
                            (ClipboardDirection::Both, _)
                                | (
                                    ClipboardDirection::ClientToHost,
                                    ClipboardFlow::ClientToHost
                                )
                                | (
                                    ClipboardDirection::HostToClient,
                                    ClipboardFlow::HostToClient
                                )
                        );
                        let content_allowed = matches!(
                            (content, kind),
                            (ClipboardContent::All, _)
                                | (ClipboardContent::Text, ClipboardKind::TextUtf8)
                                | (ClipboardContent::Image, ClipboardKind::ImagePng)
                        );
                        assert_eq!(
                            policy.allows(flow, kind),
                            direction_allowed && content_allowed
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn policy_limits_and_utf8_prefix_are_bounded() {
        assert_eq!(
            ClipboardPolicy::new(ClipboardDirection::Both, ClipboardContent::All, 0),
            Err(ClipboardPolicyError::InvalidMaximum { max_bytes: 0 })
        );
        assert_eq!(
            ClipboardPolicy::new(
                ClipboardDirection::Both,
                ClipboardContent::All,
                HARD_MAX_CLIPBOARD_BYTES + 1
            ),
            Err(ClipboardPolicyError::InvalidMaximum {
                max_bytes: HARD_MAX_CLIPBOARD_BYTES + 1
            })
        );
        let policy = ClipboardPolicy::new(ClipboardDirection::Both, ClipboardContent::Text, 4)
            .expect("valid policy");
        assert_eq!(
            policy.prepare_text(ClipboardFlow::ClientToHost, "a\u{20ac}z"),
            ClipboardText {
                text: "a\u{20ac}",
                truncated: true
            }
        );
        assert_eq!(
            policy.prepare_text(ClipboardFlow::HostToClient, "abcd"),
            ClipboardText {
                text: "abcd",
                truncated: false
            }
        );
    }

    #[test]
    fn sequence_and_echo_are_latest_only() {
        let mut gate = ClipboardSequenceGate::default();
        assert!(!gate.accept(0));
        assert!(gate.accept(4));
        assert!(!gate.accept(4));
        assert!(!gate.accept(3));
        assert!(gate.accept(5));

        let token = EchoToken([7; 16]);
        let other = EchoToken([8; 16]);
        let mut suppressor = EchoSuppressor::new(token);
        let marker = suppressor.mark_injected(9).expect("nonzero sequence");
        assert_eq!(EchoMarker::decode(&marker.encode()), Some(marker));
        assert!(suppressor.should_suppress(marker));
        assert!(!suppressor.should_suppress(EchoMarker {
            token: other,
            sequence: 9
        }));
        assert!(!suppressor.should_suppress(EchoMarker { token, sequence: 8 }));
        suppressor.clear();
        assert!(!suppressor.should_suppress(marker));
        assert_eq!(format!("{token:?}"), "EchoToken([redacted])");
        assert!(!format!("{marker:?}").contains("7, 7"));
    }
}
