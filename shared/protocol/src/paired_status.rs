// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The messages of a Pier's ready / in-use status for paired peers (ADR 0033).
//!
//! A peer that signed in once holds a status token the Pier issued. Later it
//! may ask the Pier whether it is free, without signing in. The token rules
//! (issue, hash, expiry, revocation, the constant-shape refusal) are
//! `arcen_session::paired_status`; this module is only the wire.

use serde::{Deserialize, Serialize};
use zeroize::{ZeroizeOnDrop, Zeroizing};

/// A peer's status question, sent in place of the sign-in answer.
pub const STATUS_QUERY: &str = "status_query";
/// A Pier's answer to a valid [`StatusQueryMsg`].
pub const STATUS: &str = "status";

/// Bytes of random in a status token.
pub const STATUS_TOKEN_BYTES: usize = 32;
/// Characters of a status token: lowercase hexadecimal.
pub const STATUS_TOKEN_CHARS: usize = STATUS_TOKEN_BYTES * 2;

/// Whether `token` has the shape of a status token (64 lowercase hexadecimal
/// characters). A text of any other shape is never looked up.
#[must_use]
pub fn is_status_token_shape(token: &str) -> bool {
    token.len() == STATUS_TOKEN_CHARS
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// What a sign-in is for (`AuthResponse.purpose`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignInPurpose {
    /// Start a session: the default, and what every older peer sends.
    #[default]
    Session,
    /// Check the credentials and issue a status token, nothing else: no
    /// session slot is claimed, the desktop and its displays are not
    /// touched and a signed-in user is never displaced.
    Pair,
}

impl SignInPurpose {
    /// Whether the sign-in starts a session and so claims the slot.
    #[must_use]
    pub const fn claims_slot(self) -> bool {
        matches!(self, Self::Session)
    }

    pub(crate) const fn is_session(&self) -> bool {
        matches!(self, Self::Session)
    }
}

/// A status token and the time a Pier gives it (`AuthResult.status_token`).
/// A secret: it is shown once, here, and never logged.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IssuedStatusToken {
    /// The token: [`STATUS_TOKEN_CHARS`] lowercase hexadecimal characters.
    /// Wiped when dropped.
    pub token: Zeroizing<String>,
    /// Seconds the token stays valid from now.
    pub valid_secs: u64,
}

impl ZeroizeOnDrop for IssuedStatusToken {}

impl std::fmt::Debug for IssuedStatusToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IssuedStatusToken")
            .field("token", &"<redacted>")
            .field("valid_secs", &self.valid_secs)
            .finish()
    }
}

/// `status_query`: asks a Pier whether it is free, before any sign-in.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusQueryMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    /// The token the Pier issued to this peer. Wiped when dropped.
    pub token: Zeroizing<String>,
}

impl ZeroizeOnDrop for StatusQueryMsg {}

impl StatusQueryMsg {
    /// A query holding `token`.
    #[must_use]
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            msg_type: STATUS_QUERY.to_owned(),
            token: Zeroizing::new(token.into()),
        }
    }

    /// Reads a peer's text as a status query. `None` for anything else,
    /// whatever the reason: the caller closes without telling which.
    #[must_use]
    pub fn read(text: &str) -> Option<Self> {
        let query: Self = serde_json::from_str(text).ok()?;
        (query.msg_type == STATUS_QUERY).then_some(query)
    }
}

impl std::fmt::Debug for StatusQueryMsg {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StatusQueryMsg")
            .field("token", &"<redacted>")
            .finish()
    }
}

/// The two states a Pier ever tells a paired peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PierStatus {
    /// No session holds the Pier.
    Ready,
    /// A session holds the Pier. Never says whose.
    InUse,
}

/// `status`: a Pier's whole answer to a valid query.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub state: PierStatus,
}

impl StatusMsg {
    /// The answer for `state`.
    #[must_use]
    pub fn new(state: PierStatus) -> Self {
        Self {
            msg_type: STATUS.to_owned(),
            state,
        }
    }

    /// Reads a Pier's text as a status answer.
    #[must_use]
    pub fn read(text: &str) -> Option<Self> {
        let status: Self = serde_json::from_str(text).ok()?;
        (status.msg_type == STATUS).then_some(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_query_and_the_answer_round_trip_with_their_wire_names() {
        let token = "ab".repeat(32);
        let query = serde_json::to_string(&StatusQueryMsg::new(token.clone())).unwrap();
        assert_eq!(
            query,
            format!(r#"{{"type":"status_query","token":"{token}"}}"#)
        );
        assert_eq!(
            StatusQueryMsg::read(&query),
            Some(StatusQueryMsg::new(token))
        );
        for (state, wire) in [(PierStatus::Ready, "ready"), (PierStatus::InUse, "in_use")] {
            let text = serde_json::to_string(&StatusMsg::new(state)).unwrap();
            assert_eq!(text, format!(r#"{{"type":"status","state":"{wire}"}}"#));
            assert_eq!(StatusMsg::read(&text), Some(StatusMsg::new(state)));
        }
    }

    #[test]
    fn another_message_is_not_a_status_query() {
        assert!(StatusQueryMsg::read(r#"{"type":"auth_response","token":"x"}"#).is_none());
        assert!(StatusQueryMsg::read(r#"{"type":"status_query"}"#).is_none());
        assert!(StatusQueryMsg::read("not json").is_none());
    }

    #[test]
    fn only_a_lowercase_hex_token_of_full_length_has_the_shape() {
        assert!(is_status_token_shape(&"0f".repeat(32)));
        assert!(!is_status_token_shape(&"0F".repeat(32)));
        assert!(!is_status_token_shape(&"0f".repeat(31)));
        assert!(!is_status_token_shape(&"zz".repeat(32)));
    }

    #[test]
    fn a_token_never_reaches_a_debug_log() {
        let token = "cd".repeat(32);
        let shown = format!(
            "{:?} {:?}",
            StatusQueryMsg::new(token.clone()),
            IssuedStatusToken {
                token: Zeroizing::new(token.clone()),
                valid_secs: 1
            }
        );
        assert!(!shown.contains(&token));
    }
}
