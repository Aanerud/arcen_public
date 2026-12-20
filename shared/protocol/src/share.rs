// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Sharing one display through a paired broker (ADR 0037): the wire.
//!
//! Three conversations, all additive:
//!
//! 1. **Session** (Deck ↔ Pier, control lane): [`ShareAvailableMsg`],
//!    [`ShareStartMsg`], [`ShareStartedMsg`], [`ShareRefusedMsg`],
//!    [`ShareStopMsg`], [`ShareEndedMsg`].
//! 2. **Share connection** (broker → Pier, a connection that stated
//!    [`LanePurpose::Share`](crate::lanes::LanePurpose::Share)): the first
//!    record is [`ShareAttachMsg`]; afterwards the Pier sends the display's
//!    own binary records and [`ShareStatsMsg`] once a second, and the broker
//!    may send only [`ShareKeyframeRequestMsg`] and [`ShareDetachMsg`]
//!    ([`ShareBrokerRecord`]).
//! 3. **Broker conversation** (Deck ↔ broker, ADR 0034): [`BrokerShareOfferMsg`],
//!    [`BrokerShareWatcherMsg`], [`BrokerShareWatcherDecisionMsg`],
//!    [`BrokerShareWatcherRemoveMsg`], [`BrokerShareEndMsg`].
//!
//! The rules (when sharing is offered, who may attach, when a share ends) are
//! `arcen_session::share_registry`; the per-share queue is
//! `arcen_media::share_fanout`. This module is only the wire.

use std::fmt::{self, Formatter};

use serde::{Deserialize, Serialize};
use zeroize::{ZeroizeOnDrop, Zeroizing};

use crate::paired_status::is_status_token_shape;

/// Pier → Deck, control lane: whether the Share button is offered.
pub const SHARE_AVAILABLE: &str = "share_available";
/// Deck → Pier: share one of the session's displays.
pub const SHARE_START: &str = "share_start";
/// Pier → Deck: the share exists.
pub const SHARE_STARTED: &str = "share_started";
/// Pier → Deck: the share was refused, in words.
pub const SHARE_REFUSED: &str = "share_refused";
/// Deck → Pier: stop sharing.
pub const SHARE_STOP: &str = "share_stop";
/// Pier → Deck: the share ended, and why.
pub const SHARE_ENDED: &str = "share_ended";
/// Broker → Pier, first record of a share connection.
pub const SHARE_ATTACH: &str = "share_attach";
/// Broker → Pier: send the next key frame.
pub const SHARE_KEYFRAME_REQUEST: &str = "share_keyframe_request";
/// Broker → Pier: the broker is done; the share ends.
pub const SHARE_DETACH: &str = "share_detach";
/// Pier → broker, once a second.
pub const SHARE_STATS: &str = "share_stats";
/// Deck → broker: a display is being shared.
pub const BROKER_SHARE_OFFER: &str = "broker_share_offer";
/// Broker → Deck: someone wants to watch.
pub const BROKER_SHARE_WATCHER: &str = "broker_share_watcher";
/// Deck → broker: the user's answer.
pub const BROKER_SHARE_WATCHER_DECISION: &str = "broker_share_watcher_decision";
/// Deck → broker: remove a watcher.
pub const BROKER_SHARE_WATCHER_REMOVE: &str = "broker_share_watcher_remove";
/// Deck → broker: the share ended.
pub const BROKER_SHARE_END: &str = "broker_share_end";

/// Random bytes in a share id.
pub const SHARE_ID_BYTES: usize = 16;
/// Characters of a share id: lowercase hexadecimal.
pub const SHARE_ID_CHARS: usize = SHARE_ID_BYTES * 2;
/// The session monitor id of the one stream of a session without
/// `multi_monitor_v1`: the wire forbids 0 as a session monitor id.
pub const SINGLE_STREAM_SESSION_MONITOR_ID: u16 = 1;

/// The session monitor id a share of the stream whose records name
/// `wire_monitor_id` carries: a record's own id, or
/// [`SINGLE_STREAM_SESSION_MONITOR_ID`] for the 0 a single stream's records
/// (video header, canvas, cursor position) use. Every Pier and the Deck map
/// with this one function.
#[must_use]
pub const fn share_monitor_id(wire_monitor_id: u16) -> u16 {
    if wire_monitor_id == 0 {
        SINGLE_STREAM_SESSION_MONITOR_ID
    } else {
        wire_monitor_id
    }
}

/// The session monitors a hello serves: its applied `multi_monitor_v1`
/// topology's, or, with none, the single stream as
/// [`SINGLE_STREAM_SESSION_MONITOR_ID`] (ADR 0037 §2). One function for every
/// Pier.
#[must_use]
pub fn served_monitors_of_hello(hello: &crate::messages::ServerHelloMsg) -> Vec<u16> {
    let applied = hello
        .multi_monitor_v1()
        .ok()
        .flatten()
        .and_then(|capability| {
            capability.applied_topology().map(|topology| {
                topology
                    .monitors()
                    .iter()
                    .map(|monitor| monitor.session_monitor_id)
                    .collect::<Vec<_>>()
            })
        });
    match applied {
        Some(monitors) if !monitors.is_empty() => monitors,
        _ => vec![SINGLE_STREAM_SESSION_MONITOR_ID],
    }
}

/// [`served_monitors_of_hello`] for the hello's text; `None` when it does not
/// parse (nothing changes).
#[must_use]
pub fn served_monitors_of_hello_text(text: &str) -> Option<Vec<u16>> {
    let hello: crate::messages::ServerHelloMsg = serde_json::from_str(text).ok()?;
    Some(served_monitors_of_hello(&hello))
}

/// Longest reason, in bytes.
pub const MAX_SHARE_REASON_BYTES: usize = 240;
/// Longest watcher id, in bytes.
pub const MAX_WATCHER_ID_BYTES: usize = 64;
/// Longest watcher or display name, in bytes.
pub const MAX_SHARE_NAME_BYTES: usize = 128;
/// Longest colour or codec token of a [`ShareDisplay`], in bytes.
pub const MAX_SHARE_TOKEN_BYTES: usize = 32;
/// Longest text record a Pier reads on a share connection. Anything longer
/// closes it.
pub const MAX_SHARE_CONTROL_TEXT_BYTES: usize = 4096;

/// Why a share message is not acceptable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareValidationError {
    /// The `type` is not this message's.
    MessageType,
    /// A share id is not [`SHARE_ID_CHARS`] lowercase hexadecimal characters.
    ShareId,
    /// A session monitor id is zero (reserved for legacy framing).
    MonitorId,
    /// A status token has not the shape of one.
    Token,
    /// A reason is empty, too long or has a control character.
    Reason,
    /// A watcher id or name is empty, too long or has a control character.
    Watcher,
    /// A display's name, size or contract is unusable.
    Display,
    /// A TLS server name is not a DNS name.
    ServerName,
}

impl fmt::Display for ShareValidationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::MessageType => "the share message has the wrong type",
            Self::ShareId => "the share id is not 32 lowercase hexadecimal characters",
            Self::MonitorId => "the session monitor id is zero",
            Self::Token => "the status token has not the shape of one",
            Self::Reason => "the share reason is unusable",
            Self::Watcher => "the watcher id or name is unusable",
            Self::Display => "the shared display is unusable",
            Self::ServerName => "the server name is not a DNS name",
        })
    }
}

impl std::error::Error for ShareValidationError {}

/// The identity of one share: 128 random bits, lowercase hexadecimal, issued
/// by the Pier (`arcen_session::share_registry`). `Debug` shows only its first
/// characters, so a log line never holds the whole id; [`Self::as_str`] is the
/// wire text.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ShareId(String);

impl ShareId {
    /// The id for `text`, if it has the shape of one.
    ///
    /// # Errors
    ///
    /// [`ShareValidationError::ShareId`].
    pub fn parse(text: impl Into<String>) -> Result<Self, ShareValidationError> {
        let text = text.into();
        if is_share_id_shape(&text) {
            Ok(Self(text))
        } else {
            Err(ShareValidationError::ShareId)
        }
    }

    /// An id of `bytes` (the registry draws them at random).
    #[must_use]
    pub fn from_bytes(bytes: &[u8; SHARE_ID_BYTES]) -> Self {
        Self(crate::broker_pairing::to_hex(bytes))
    }

    /// The whole id, for the wire and for comparing. Never for a log: use
    /// [`Self::log_token`].
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The first six characters and an ellipsis: what a log may say of a share.
    #[must_use]
    pub fn log_token(&self) -> String {
        format!("{}…", &self.0[..6])
    }
}

impl TryFrom<String> for ShareId {
    type Error = ShareValidationError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse(text)
    }
}

impl From<ShareId> for String {
    fn from(id: ShareId) -> Self {
        id.0
    }
}

impl fmt::Debug for ShareId {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "ShareId({})", self.log_token())
    }
}

/// Whether `text` has the shape of a share id.
#[must_use]
pub fn is_share_id_shape(text: &str) -> bool {
    text.len() == SHARE_ID_CHARS
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Why a share ended. The wire token of [`ShareEndedMsg::reason`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareEndReason {
    /// The user chose Stop sharing.
    Stopped,
    /// The user signed out.
    SignedOut,
    /// The session locked.
    Locked,
    /// The Deck disconnected.
    Disconnected,
    /// The session ended for another reason.
    SessionEnded,
    /// The shared monitor left the session.
    MonitorLeft,
    /// The administrator blocked sharing.
    Blocked,
    /// The broker detached.
    BrokerDetached,
    /// The broker is no longer this Pier's paired broker.
    BrokerUnpaired,
    /// A reason a newer Pier uses. Never sent.
    #[serde(other)]
    Other,
}

impl ShareEndReason {
    /// Stable token, the wire value.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::SignedOut => "signed_out",
            Self::Locked => "locked",
            Self::Disconnected => "disconnected",
            Self::SessionEnded => "session_ended",
            Self::MonitorLeft => "monitor_left",
            Self::Blocked => "blocked",
            Self::BrokerDetached => "broker_detached",
            Self::BrokerUnpaired => "broker_unpaired",
            Self::Other => "other",
        }
    }
}

fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

fn plain_text(text: &str, limit: usize) -> bool {
    !text.trim().is_empty() && text.len() <= limit && !has_control(text)
}

fn valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= crate::broker::MAX_BROKER_SERVER_NAME_BYTES
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        })
}

fn check_type(found: &str, expected: &str) -> Result<(), ShareValidationError> {
    if found == expected {
        Ok(())
    } else {
        Err(ShareValidationError::MessageType)
    }
}

fn check_monitor(session_monitor_id: u16) -> Result<(), ShareValidationError> {
    if session_monitor_id == 0 {
        Err(ShareValidationError::MonitorId)
    } else {
        Ok(())
    }
}

macro_rules! typed_read {
    ($name:ident) => {
        impl $name {
            /// Reads a peer's text as this message. `None` for anything else,
            /// whatever the reason: the caller never says which.
            #[must_use]
            pub fn read(text: &str) -> Option<Self> {
                let message: Self = serde_json::from_str(text).ok()?;
                message.validate().ok()?;
                Some(message)
            }

            /// The message as the text to send.
            #[must_use]
            pub fn to_text(&self) -> String {
                serde_json::to_string(self).unwrap_or_default()
            }
        }
    };
}

/// `share_available`: whether the Deck shows the Share button.
///
/// `available` true: show it. False with a `reason`: show it disabled and say
/// the reason in words. False without one: hide it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShareAvailableMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ShareAvailableMsg {
    /// Sharing is offered.
    #[must_use]
    pub fn offered() -> Self {
        Self {
            msg_type: SHARE_AVAILABLE.to_owned(),
            available: true,
            reason: None,
        }
    }

    /// Sharing is not offered; `reason` (if any) is shown beside a disabled button.
    #[must_use]
    pub fn unavailable(reason: Option<String>) -> Self {
        Self {
            msg_type: SHARE_AVAILABLE.to_owned(),
            available: false,
            reason,
        }
    }

    /// Checks a received message.
    ///
    /// # Errors
    ///
    /// The first unusable field.
    pub fn validate(&self) -> Result<(), ShareValidationError> {
        check_type(&self.msg_type, SHARE_AVAILABLE)?;
        match &self.reason {
            Some(reason) if self.available || !plain_text(reason, MAX_SHARE_REASON_BYTES) => {
                Err(ShareValidationError::Reason)
            }
            _ => Ok(()),
        }
    }
}
typed_read!(ShareAvailableMsg);

/// `share_start`: the Deck asks to share one display.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShareStartMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub session_monitor_id: u16,
}

impl ShareStartMsg {
    #[must_use]
    pub fn new(session_monitor_id: u16) -> Self {
        Self {
            msg_type: SHARE_START.to_owned(),
            session_monitor_id,
        }
    }

    /// Checks a received message.
    ///
    /// # Errors
    ///
    /// The first unusable field.
    pub fn validate(&self) -> Result<(), ShareValidationError> {
        check_type(&self.msg_type, SHARE_START)?;
        check_monitor(self.session_monitor_id)
    }
}
typed_read!(ShareStartMsg);

/// `share_started`: the Pier made the share.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShareStartedMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub share_id: ShareId,
    pub session_monitor_id: u16,
    /// Set on a start the Pier says again to reconcile a Deck that may have
    /// missed texts: a Deck that already knows the share ignores it, one that
    /// does not adopts it. Absent (false) on the answer to a `share_start`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub replay: bool,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(value: &bool) -> bool {
    !*value
}

impl ShareStartedMsg {
    #[must_use]
    pub fn new(share_id: ShareId, session_monitor_id: u16) -> Self {
        Self {
            msg_type: SHARE_STARTED.to_owned(),
            share_id,
            session_monitor_id,
            replay: false,
        }
    }

    /// A start said again (see [`Self::replay`]).
    #[must_use]
    pub fn replayed(share_id: ShareId, session_monitor_id: u16) -> Self {
        Self {
            replay: true,
            ..Self::new(share_id, session_monitor_id)
        }
    }

    /// Checks a received message.
    ///
    /// # Errors
    ///
    /// The first unusable field.
    pub fn validate(&self) -> Result<(), ShareValidationError> {
        check_type(&self.msg_type, SHARE_STARTED)?;
        check_monitor(self.session_monitor_id)
    }
}
typed_read!(ShareStartedMsg);

/// `share_refused`: the Pier will not share, in words a user can read.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShareRefusedMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub reason: String,
    /// The display of the `share_start` this answers, so a Deck can match a
    /// late or replayed refusal to its own request. Absent when the Pier
    /// cannot say (a refusal lost with the text queue, an unreadable request).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_monitor_id: Option<u16>,
}

impl ShareRefusedMsg {
    /// A refusal.
    ///
    /// # Errors
    ///
    /// [`ShareValidationError::Reason`] for an empty, long or control-character reason.
    pub fn new(reason: impl Into<String>) -> Result<Self, ShareValidationError> {
        let message = Self {
            msg_type: SHARE_REFUSED.to_owned(),
            reason: reason.into(),
            session_monitor_id: None,
        };
        message.validate()?;
        Ok(message)
    }

    /// This refusal, naming the display of the request it answers.
    #[must_use]
    pub fn for_monitor(mut self, session_monitor_id: u16) -> Self {
        self.session_monitor_id = Some(session_monitor_id);
        self
    }

    /// Checks a received message.
    ///
    /// # Errors
    ///
    /// The first unusable field.
    pub fn validate(&self) -> Result<(), ShareValidationError> {
        check_type(&self.msg_type, SHARE_REFUSED)?;
        if let Some(monitor) = self.session_monitor_id {
            check_monitor(monitor)?;
        }
        if plain_text(&self.reason, MAX_SHARE_REASON_BYTES) {
            Ok(())
        } else {
            Err(ShareValidationError::Reason)
        }
    }
}
typed_read!(ShareRefusedMsg);

/// `share_stop`: the Deck user chose Stop sharing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShareStopMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub share_id: ShareId,
}

impl ShareStopMsg {
    #[must_use]
    pub fn new(share_id: ShareId) -> Self {
        Self {
            msg_type: SHARE_STOP.to_owned(),
            share_id,
        }
    }

    /// Checks a received message.
    ///
    /// # Errors
    ///
    /// The first unusable field.
    pub fn validate(&self) -> Result<(), ShareValidationError> {
        check_type(&self.msg_type, SHARE_STOP)
    }
}
typed_read!(ShareStopMsg);

/// `share_ended`: the Pier forgot the share.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShareEndedMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub share_id: ShareId,
    pub reason: ShareEndReason,
}

impl ShareEndedMsg {
    #[must_use]
    pub fn new(share_id: ShareId, reason: ShareEndReason) -> Self {
        Self {
            msg_type: SHARE_ENDED.to_owned(),
            share_id,
            reason,
        }
    }

    /// Checks a received message.
    ///
    /// # Errors
    ///
    /// The first unusable field.
    pub fn validate(&self) -> Result<(), ShareValidationError> {
        check_type(&self.msg_type, SHARE_ENDED)
    }
}
typed_read!(ShareEndedMsg);

/// `share_attach`: the first record of a share connection. A secret: the
/// token is wiped when dropped and never shown by `Debug`.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShareAttachMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    /// The broker's ADR 0033 status token.
    pub status_token: Zeroizing<String>,
    pub share_id: ShareId,
}

impl ZeroizeOnDrop for ShareAttachMsg {}

impl ShareAttachMsg {
    #[must_use]
    pub fn new(status_token: impl Into<String>, share_id: ShareId) -> Self {
        Self {
            msg_type: SHARE_ATTACH.to_owned(),
            status_token: Zeroizing::new(status_token.into()),
            share_id,
        }
    }

    /// Checks a received message.
    ///
    /// # Errors
    ///
    /// The first unusable field.
    pub fn validate(&self) -> Result<(), ShareValidationError> {
        check_type(&self.msg_type, SHARE_ATTACH)?;
        if is_status_token_shape(&self.status_token) {
            Ok(())
        } else {
            Err(ShareValidationError::Token)
        }
    }

    /// Reads a peer's text as an attach, into storage that is wiped when
    /// dropped. `None` for anything else, whatever the reason.
    #[must_use]
    pub fn read(text: &str) -> Option<Self> {
        let message: Self = serde_json::from_str(text).ok()?;
        message.validate().ok()?;
        Some(message)
    }

    /// The text to send, in storage that is wiped when dropped.
    #[must_use]
    pub fn to_text(&self) -> Zeroizing<String> {
        Zeroizing::new(serde_json::to_string(self).unwrap_or_default())
    }
}

impl fmt::Debug for ShareAttachMsg {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ShareAttachMsg")
            .field("status_token", &"<redacted>")
            .field("share_id", &self.share_id)
            .finish()
    }
}

/// `share_keyframe_request`: the broker wants a key frame.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShareKeyframeRequestMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
}

impl Default for ShareKeyframeRequestMsg {
    fn default() -> Self {
        Self {
            msg_type: SHARE_KEYFRAME_REQUEST.to_owned(),
        }
    }
}

impl ShareKeyframeRequestMsg {
    /// Checks a received message.
    ///
    /// # Errors
    ///
    /// The type is not this message's.
    pub fn validate(&self) -> Result<(), ShareValidationError> {
        check_type(&self.msg_type, SHARE_KEYFRAME_REQUEST)
    }
}
typed_read!(ShareKeyframeRequestMsg);

/// `share_detach`: the broker is finished with the share.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShareDetachMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
}

impl Default for ShareDetachMsg {
    fn default() -> Self {
        Self {
            msg_type: SHARE_DETACH.to_owned(),
        }
    }
}

impl ShareDetachMsg {
    /// Checks a received message.
    ///
    /// # Errors
    ///
    /// The type is not this message's.
    pub fn validate(&self) -> Result<(), ShareValidationError> {
        check_type(&self.msg_type, SHARE_DETACH)
    }
}
typed_read!(ShareDetachMsg);

/// What a broker may send on an attached share connection. Everything else,
/// input included, is `None` and closes the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareBrokerRecord {
    /// [`ShareKeyframeRequestMsg`].
    KeyframeRequest,
    /// [`ShareDetachMsg`].
    Detach,
}

impl ShareBrokerRecord {
    /// Reads one text record of a share connection. Binary records, text
    /// longer than [`MAX_SHARE_CONTROL_TEXT_BYTES`] and every other message
    /// are `None`.
    #[must_use]
    pub fn read(text: &str) -> Option<Self> {
        if text.len() > MAX_SHARE_CONTROL_TEXT_BYTES {
            return None;
        }
        match crate::lanes::session_text_type(text).as_deref() {
            Some(SHARE_KEYFRAME_REQUEST) => {
                ShareKeyframeRequestMsg::read(text).map(|_| Self::KeyframeRequest)
            }
            Some(SHARE_DETACH) => ShareDetachMsg::read(text).map(|_| Self::Detach),
            _ => None,
        }
    }
}

/// `share_stats`: what the share's queue did in the last second, shown in
/// the Deck's Stream Statistics.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShareStatsMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    /// Records sent since the share attached.
    pub sent_records: u64,
    /// Bytes sent since the share attached.
    pub sent_bytes: u64,
    /// Times the share fell behind and dropped to the next key frame.
    pub dropped_to_key_frame: u64,
    /// Records dropped in those times.
    pub dropped_records: u64,
    /// Records waiting now.
    pub queue_depth: u32,
    /// Whether the share is dropping records until a key frame.
    pub skipping: bool,
    /// The share the numbers are of. Always present on the session control
    /// lane (the Deck shows one row per share); optional on the share
    /// connection, where the broker already knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share_id: Option<ShareId>,
}

impl ShareStatsMsg {
    /// The same numbers, naming the share.
    #[must_use]
    pub fn for_share(mut self, share_id: ShareId) -> Self {
        self.share_id = Some(share_id);
        self
    }

    #[must_use]
    pub fn new(
        sent_records: u64,
        sent_bytes: u64,
        dropped_to_key_frame: u64,
        dropped_records: u64,
        queue_depth: u32,
        skipping: bool,
    ) -> Self {
        Self {
            msg_type: SHARE_STATS.to_owned(),
            sent_records,
            sent_bytes,
            dropped_to_key_frame,
            dropped_records,
            queue_depth,
            skipping,
            share_id: None,
        }
    }

    /// Checks a received message.
    ///
    /// # Errors
    ///
    /// The type is not this message's.
    pub fn validate(&self) -> Result<(), ShareValidationError> {
        check_type(&self.msg_type, SHARE_STATS)
    }
}
typed_read!(ShareStatsMsg);

/// The display on offer: its name, size and video contract as the Deck
/// received them in the hello.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShareDisplay {
    pub session_monitor_id: u16,
    pub name: String,
    pub width_px: u32,
    pub height_px: u32,
    /// `h264`, `hevc` or `av1`.
    pub codec: String,
    /// `420` or `444`.
    pub chroma: String,
    #[serde(default)]
    pub bit_depth: u8,
    /// The transfer, primaries and range tokens the frame headers carry
    /// (`srgb`, `bt709`, `pq`; `bt709`, `bt2020`; `limited`, `full`).
    /// Empty when the Deck was not told.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub transfer: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub primaries: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub range: String,
}

impl ShareDisplay {
    /// Checks the display.
    ///
    /// # Errors
    ///
    /// [`ShareValidationError::MonitorId`] or [`ShareValidationError::Display`].
    pub fn validate(&self) -> Result<(), ShareValidationError> {
        check_monitor(self.session_monitor_id)?;
        let token = |text: &str| text.len() <= MAX_SHARE_TOKEN_BYTES && !has_control(text);
        let usable = plain_text(&self.name, MAX_SHARE_NAME_BYTES)
            && self.width_px > 0
            && self.height_px > 0
            && !self.codec.is_empty()
            && !self.chroma.is_empty()
            && [
                &self.codec,
                &self.chroma,
                &self.transfer,
                &self.primaries,
                &self.range,
            ]
            .into_iter()
            .all(|text| token(text));
        if usable {
            Ok(())
        } else {
            Err(ShareValidationError::Display)
        }
    }
}

/// `broker_share_offer`: the Deck tells its broker a display is being shared.
/// `server_name` is the machine's, as the broker listed it (ADR 0034).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrokerShareOfferMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub server_name: String,
    pub share_id: ShareId,
    pub display: ShareDisplay,
}

impl BrokerShareOfferMsg {
    #[must_use]
    pub fn new(server_name: impl Into<String>, share_id: ShareId, display: ShareDisplay) -> Self {
        Self {
            msg_type: BROKER_SHARE_OFFER.to_owned(),
            server_name: server_name.into(),
            share_id,
            display,
        }
    }

    /// Checks a received message.
    ///
    /// # Errors
    ///
    /// The first unusable field.
    pub fn validate(&self) -> Result<(), ShareValidationError> {
        check_type(&self.msg_type, BROKER_SHARE_OFFER)?;
        if !valid_server_name(&self.server_name) {
            return Err(ShareValidationError::ServerName);
        }
        self.display.validate()
    }
}
typed_read!(BrokerShareOfferMsg);

/// `broker_share_watcher`: someone asks to watch; the Deck's user decides.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrokerShareWatcherMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub share_id: ShareId,
    pub watcher_id: String,
    pub name: String,
}

impl BrokerShareWatcherMsg {
    #[must_use]
    pub fn new(share_id: ShareId, watcher_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            msg_type: BROKER_SHARE_WATCHER.to_owned(),
            share_id,
            watcher_id: watcher_id.into(),
            name: name.into(),
        }
    }

    /// Checks a received message.
    ///
    /// # Errors
    ///
    /// The first unusable field.
    pub fn validate(&self) -> Result<(), ShareValidationError> {
        check_type(&self.msg_type, BROKER_SHARE_WATCHER)?;
        if plain_text(&self.watcher_id, MAX_WATCHER_ID_BYTES)
            && plain_text(&self.name, MAX_SHARE_NAME_BYTES)
        {
            Ok(())
        } else {
            Err(ShareValidationError::Watcher)
        }
    }
}
typed_read!(BrokerShareWatcherMsg);

/// `broker_share_watcher_decision`: the Deck user's Allow or Decline.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrokerShareWatcherDecisionMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub share_id: ShareId,
    pub watcher_id: String,
    pub allow: bool,
}

impl BrokerShareWatcherDecisionMsg {
    #[must_use]
    pub fn new(share_id: ShareId, watcher_id: impl Into<String>, allow: bool) -> Self {
        Self {
            msg_type: BROKER_SHARE_WATCHER_DECISION.to_owned(),
            share_id,
            watcher_id: watcher_id.into(),
            allow,
        }
    }

    /// Checks a received message.
    ///
    /// # Errors
    ///
    /// The first unusable field.
    pub fn validate(&self) -> Result<(), ShareValidationError> {
        check_type(&self.msg_type, BROKER_SHARE_WATCHER_DECISION)?;
        if plain_text(&self.watcher_id, MAX_WATCHER_ID_BYTES) {
            Ok(())
        } else {
            Err(ShareValidationError::Watcher)
        }
    }
}
typed_read!(BrokerShareWatcherDecisionMsg);

/// `broker_share_watcher_remove`: the Deck user removes a watcher.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrokerShareWatcherRemoveMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub share_id: ShareId,
    pub watcher_id: String,
}

impl BrokerShareWatcherRemoveMsg {
    #[must_use]
    pub fn new(share_id: ShareId, watcher_id: impl Into<String>) -> Self {
        Self {
            msg_type: BROKER_SHARE_WATCHER_REMOVE.to_owned(),
            share_id,
            watcher_id: watcher_id.into(),
        }
    }

    /// Checks a received message.
    ///
    /// # Errors
    ///
    /// The first unusable field.
    pub fn validate(&self) -> Result<(), ShareValidationError> {
        check_type(&self.msg_type, BROKER_SHARE_WATCHER_REMOVE)?;
        if plain_text(&self.watcher_id, MAX_WATCHER_ID_BYTES) {
            Ok(())
        } else {
            Err(ShareValidationError::Watcher)
        }
    }
}
typed_read!(BrokerShareWatcherRemoveMsg);

/// `broker_share_end`: the Deck tells the broker the share is over.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrokerShareEndMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub share_id: ShareId,
}

impl BrokerShareEndMsg {
    #[must_use]
    pub fn new(share_id: ShareId) -> Self {
        Self {
            msg_type: BROKER_SHARE_END.to_owned(),
            share_id,
        }
    }

    /// Checks a received message.
    ///
    /// # Errors
    ///
    /// The first unusable field.
    pub fn validate(&self) -> Result<(), ShareValidationError> {
        check_type(&self.msg_type, BROKER_SHARE_END)
    }
}
typed_read!(BrokerShareEndMsg);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_may_name_the_display_it_answers() {
        let plain = ShareRefusedMsg::new("No.").unwrap();
        assert!(!plain.to_text().contains("session_monitor_id"));
        let named = plain.for_monitor(2);
        assert_eq!(
            ShareRefusedMsg::read(&named.to_text())
                .unwrap()
                .session_monitor_id,
            Some(2)
        );
        let mut zero = named;
        zero.session_monitor_id = Some(0);
        assert!(zero.validate().is_err());
    }

    #[test]
    fn a_replayed_start_says_so_and_an_ordinary_one_stays_as_it_was() {
        let ordinary = ShareStartedMsg::new(ShareId::from_bytes(&[1; SHARE_ID_BYTES]), 2);
        assert!(!ordinary.to_text().contains("replay"));
        let replayed = ShareStartedMsg::replayed(ShareId::from_bytes(&[1; SHARE_ID_BYTES]), 2);
        let read = ShareStartedMsg::read(&replayed.to_text()).unwrap();
        assert!(read.replay);
        assert!(!ShareStartedMsg::read(&ordinary.to_text()).unwrap().replay);
    }

    fn id() -> ShareId {
        ShareId::from_bytes(&[0xab; SHARE_ID_BYTES])
    }

    fn display() -> ShareDisplay {
        ShareDisplay {
            session_monitor_id: 2,
            name: "Display 2".to_owned(),
            width_px: 3840,
            height_px: 2160,
            codec: "hevc".to_owned(),
            chroma: "444".to_owned(),
            bit_depth: 10,
            transfer: "srgb".to_owned(),
            primaries: "bt709".to_owned(),
            range: "full".to_owned(),
        }
    }

    #[test]
    fn every_message_round_trips_with_its_wire_name() {
        let share = "ab".repeat(16);
        let cases: Vec<(String, String)> = vec![
            (
                ShareAvailableMsg::offered().to_text(),
                r#"{"type":"share_available","available":true}"#.to_owned(),
            ),
            (
                ShareAvailableMsg::unavailable(Some("Off.".to_owned())).to_text(),
                r#"{"type":"share_available","available":false,"reason":"Off."}"#.to_owned(),
            ),
            (
                ShareStartMsg::new(2).to_text(),
                r#"{"type":"share_start","session_monitor_id":2}"#.to_owned(),
            ),
            (
                ShareStartedMsg::new(id(), 2).to_text(),
                format!(r#"{{"type":"share_started","share_id":"{share}","session_monitor_id":2}}"#),
            ),
            (
                ShareRefusedMsg::new("No.").unwrap().to_text(),
                r#"{"type":"share_refused","reason":"No."}"#.to_owned(),
            ),
            (
                ShareStopMsg::new(id()).to_text(),
                format!(r#"{{"type":"share_stop","share_id":"{share}"}}"#),
            ),
            (
                ShareEndedMsg::new(id(), ShareEndReason::MonitorLeft).to_text(),
                format!(
                    r#"{{"type":"share_ended","share_id":"{share}","reason":"monitor_left"}}"#
                ),
            ),
            (
                ShareKeyframeRequestMsg::default().to_text(),
                r#"{"type":"share_keyframe_request"}"#.to_owned(),
            ),
            (
                ShareDetachMsg::default().to_text(),
                r#"{"type":"share_detach"}"#.to_owned(),
            ),
            (
                ShareStatsMsg::new(5, 600, 1, 9, 3, true).to_text(),
                r#"{"type":"share_stats","sent_records":5,"sent_bytes":600,"dropped_to_key_frame":1,"dropped_records":9,"queue_depth":3,"skipping":true}"#.to_owned(),
            ),
            (
                BrokerShareWatcherMsg::new(id(), "w1", "Alice").to_text(),
                format!(
                    r#"{{"type":"broker_share_watcher","share_id":"{share}","watcher_id":"w1","name":"Alice"}}"#
                ),
            ),
            (
                BrokerShareWatcherDecisionMsg::new(id(), "w1", true).to_text(),
                format!(
                    r#"{{"type":"broker_share_watcher_decision","share_id":"{share}","watcher_id":"w1","allow":true}}"#
                ),
            ),
            (
                BrokerShareWatcherRemoveMsg::new(id(), "w1").to_text(),
                format!(
                    r#"{{"type":"broker_share_watcher_remove","share_id":"{share}","watcher_id":"w1"}}"#
                ),
            ),
            (
                BrokerShareEndMsg::new(id()).to_text(),
                format!(r#"{{"type":"broker_share_end","share_id":"{share}"}}"#),
            ),
        ];
        for (text, expected) in &cases {
            assert_eq!(text, expected);
        }
        assert!(ShareAvailableMsg::read(&cases[1].0).is_some());
        assert_eq!(
            ShareStartMsg::read(&cases[2].0),
            Some(ShareStartMsg::new(2))
        );
        assert_eq!(
            ShareStartedMsg::read(&cases[3].0),
            Some(ShareStartedMsg::new(id(), 2))
        );
        assert!(ShareRefusedMsg::read(&cases[4].0).is_some());
        assert_eq!(
            ShareStopMsg::read(&cases[5].0),
            Some(ShareStopMsg::new(id()))
        );
        assert_eq!(
            ShareEndedMsg::read(&cases[6].0),
            Some(ShareEndedMsg::new(id(), ShareEndReason::MonitorLeft))
        );
        assert!(ShareStatsMsg::read(&cases[9].0).is_some());
        assert!(BrokerShareWatcherMsg::read(&cases[10].0).is_some());
        assert!(BrokerShareWatcherDecisionMsg::read(&cases[11].0).is_some());
        assert!(BrokerShareWatcherRemoveMsg::read(&cases[12].0).is_some());
        assert!(BrokerShareEndMsg::read(&cases[13].0).is_some());
    }

    #[test]
    fn the_offer_and_the_attach_round_trip() {
        let offer = BrokerShareOfferMsg::new("pier-a.example.internal", id(), display());
        let text = offer.to_text();
        assert_eq!(BrokerShareOfferMsg::read(&text), Some(offer));
        assert!(text.contains(r#""type":"broker_share_offer""#));
        let token = "cd".repeat(32);
        let attach = ShareAttachMsg::new(token.clone(), id());
        let text = attach.to_text();
        assert_eq!(
            *text,
            format!(
                r#"{{"type":"share_attach","status_token":"{token}","share_id":"{}"}}"#,
                "ab".repeat(16)
            )
        );
        assert_eq!(ShareAttachMsg::read(&text), Some(attach));
    }

    #[test]
    fn a_share_id_has_one_shape_and_never_reaches_a_log_whole() {
        assert!(is_share_id_shape(&"0f".repeat(16)));
        for bad in [
            "0F".repeat(16),
            "0f".repeat(15),
            "zz".repeat(16),
            String::new(),
        ] {
            assert!(ShareId::parse(bad).is_err());
        }
        let shown = format!("{:?}", id());
        assert!(!shown.contains(id().as_str()));
        assert_eq!(id().log_token(), "ababab…");
        // A message with a malformed id does not read at all.
        assert!(ShareStopMsg::read(r#"{"type":"share_stop","share_id":"abc"}"#).is_none());
    }

    #[test]
    fn a_token_never_reaches_a_debug_log_and_a_bad_one_does_not_read() {
        let token = "ef".repeat(32);
        assert!(!format!("{:?}", ShareAttachMsg::new(token.clone(), id())).contains(&token));
        let short = format!(
            r#"{{"type":"share_attach","status_token":"abc","share_id":"{}"}}"#,
            id().as_str()
        );
        assert!(ShareAttachMsg::read(&short).is_none());
        assert!(ShareAttachMsg::read(r#"{"type":"status_query","token":"x"}"#).is_none());
    }

    #[test]
    fn the_unusable_is_refused_with_its_reason() {
        assert!(ShareStartMsg::read(r#"{"type":"share_start","session_monitor_id":0}"#).is_none());
        assert!(ShareRefusedMsg::new("").is_err());
        assert!(ShareRefusedMsg::new("a\nb").is_err());
        assert!(ShareRefusedMsg::new("x".repeat(MAX_SHARE_REASON_BYTES + 1)).is_err());
        // An offered share carries no reason.
        assert!(ShareAvailableMsg::read(
            r#"{"type":"share_available","available":true,"reason":"x"}"#
        )
        .is_none());
        assert!(BrokerShareWatcherMsg::new(id(), "", "Alice")
            .validate()
            .is_err());
        assert!(
            BrokerShareWatcherMsg::new(id(), "w", "x".repeat(MAX_SHARE_NAME_BYTES + 1))
                .validate()
                .is_err()
        );
        let mut bad = display();
        bad.width_px = 0;
        assert!(BrokerShareOfferMsg::new("pier.example.internal", id(), bad)
            .validate()
            .is_err());
        assert!(BrokerShareOfferMsg::new("not a name", id(), display())
            .validate()
            .is_err());
        assert!(ShareStartMsg::read(r#"{"type":"share_stop","session_monitor_id":1}"#).is_none());
    }

    #[test]
    fn an_end_reason_a_newer_pier_adds_reads_as_other() {
        let text = format!(
            r#"{{"type":"share_ended","share_id":"{}","reason":"future"}}"#,
            id().as_str()
        );
        assert_eq!(
            ShareEndedMsg::read(&text).unwrap().reason,
            ShareEndReason::Other
        );
        for reason in [
            ShareEndReason::Stopped,
            ShareEndReason::SignedOut,
            ShareEndReason::Locked,
            ShareEndReason::Disconnected,
            ShareEndReason::SessionEnded,
            ShareEndReason::MonitorLeft,
            ShareEndReason::Blocked,
            ShareEndReason::BrokerDetached,
            ShareEndReason::BrokerUnpaired,
        ] {
            let text = ShareEndedMsg::new(id(), reason).to_text();
            assert!(text.contains(&format!(r#""reason":"{}""#, reason.token())));
            assert_eq!(ShareEndedMsg::read(&text).unwrap().reason, reason);
        }
    }

    #[test]
    fn a_broker_may_send_only_a_key_frame_request_or_a_detach() {
        assert_eq!(
            ShareBrokerRecord::read(r#"{"type":"share_keyframe_request"}"#),
            Some(ShareBrokerRecord::KeyframeRequest)
        );
        assert_eq!(
            ShareBrokerRecord::read(r#"{"type":"share_detach"}"#),
            Some(ShareBrokerRecord::Detach)
        );
        for other in [
            r#"{"type":"key_event","key":"a"}"#,
            r#"{"type":"share_stats"}"#,
            r#"{"type":"share_attach"}"#,
            r#"{"type":"mouse_move","x":1,"y":1}"#,
            "not json",
            "",
        ] {
            assert_eq!(ShareBrokerRecord::read(other), None, "{other}");
        }
        let long = format!(
            r#"{{"type":"share_detach","pad":"{}"}}"#,
            "x".repeat(MAX_SHARE_CONTROL_TEXT_BYTES)
        );
        assert_eq!(ShareBrokerRecord::read(&long), None);
    }

    #[test]
    fn a_hello_without_a_topology_serves_the_single_stream() {
        let hello = r#"{"type":"server_hello","server_name":"Desk","device_capabilities":{}}"#;
        assert_eq!(served_monitors_of_hello_text(hello), Some(vec![1]));
        assert_eq!(served_monitors_of_hello_text("not json"), None);
    }

    #[test]
    fn a_single_stream_is_session_monitor_one_and_stats_may_name_their_share() {
        assert_eq!(share_monitor_id(0), SINGLE_STREAM_SESSION_MONITOR_ID);
        assert_eq!(SINGLE_STREAM_SESSION_MONITOR_ID, 1);
        assert_eq!(share_monitor_id(7), 7);
        let named = ShareStatsMsg::new(1, 2, 3, 4, 5, false).for_share(id());
        let text = named.to_text();
        assert!(text.contains(&format!(r#""share_id":"{}""#, id().as_str())));
        assert_eq!(ShareStatsMsg::read(&text), Some(named));
        // Without a share id the record is as before.
        assert!(!ShareStatsMsg::new(1, 2, 3, 4, 5, false)
            .to_text()
            .contains("share_id"));
    }
}
