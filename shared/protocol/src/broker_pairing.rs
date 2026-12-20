// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The messages by which a Pier and a broker pair on the first sign-in
//! through that broker (ADR 0036).
//!
//! 1. A Deck that signed in to a Pier through a broker tells the Pier, inside
//!    its end-to-end session, which broker: [`ViaBrokerMsg`]. A Deck can lie,
//!    so the Pier holds the fingerprint as pending and trusts nothing yet.
//! 2. The broker connects to the Pier like any peer, and in place of the
//!    sign-in answer sends [`BrokerPairBeginMsg`]. The Pier answers with a
//!    [`BrokerPairChallengeMsg`], the broker proves it holds the certificate's
//!    private key with a [`BrokerPairProofMsg`] over [`proof_message`], and the
//!    Pier answers [`BrokerPairedMsg`] with the status token of ADR 0033.
//!
//! The rules (pending entries, the one-broker rule, the verification) are
//! `arcen_session::paired_status` and `arcen_transport::key_proof`; this
//! module is only the wire.

use serde::{Deserialize, Serialize};

use crate::paired_status::IssuedStatusToken;

/// Deck → Pier, inside the session after a sign-in through a broker.
pub const VIA_BROKER: &str = "via_broker";
/// Broker → Pier, in place of the sign-in answer.
pub const BROKER_PAIR_BEGIN: &str = "broker_pair_begin";
/// Pier → broker: the nonce to sign.
pub const BROKER_PAIR_CHALLENGE: &str = "broker_pair_challenge";
/// Broker → Pier: the certificate and the signature over the challenge.
pub const BROKER_PAIR_PROOF: &str = "broker_pair_proof";
/// Pier → broker: pairing done, with the status token.
pub const BROKER_PAIRED: &str = "broker_paired";

/// Characters of a broker fingerprint: the SHA-256 of the broker
/// certificate's DER, lowercase hexadecimal.
pub const BROKER_FINGERPRINT_CHARS: usize = 64;
/// Bytes of random in a challenge.
pub const CHALLENGE_BYTES: usize = 32;
/// Most bytes of a broker certificate (DER) a Pier reads.
pub const MAX_BROKER_CERTIFICATE_BYTES: usize = 4096;
/// Most bytes of a signature a Pier reads.
pub const MAX_BROKER_SIGNATURE_BYTES: usize = 1024;

const PROOF_DOMAIN: &[u8] = b"arcen-broker-pair-v1";

/// Whether `text` has the shape of a broker fingerprint (64 lowercase
/// hexadecimal characters).
#[must_use]
pub fn is_broker_fingerprint_shape(text: &str) -> bool {
    text.len() == BROKER_FINGERPRINT_CHARS
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Lowercase hexadecimal of `bytes`.
#[must_use]
pub fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// The bytes of lowercase or uppercase hexadecimal `text`; `None` for an odd
/// length, a character that is not a digit, or more than `max_bytes`.
#[must_use]
pub fn from_hex(text: &str, max_bytes: usize) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 || text.len() / 2 > max_bytes {
        return None;
    }
    text.as_bytes()
        .chunks(2)
        .map(|pair| {
            let digit = |byte: u8| char::from(byte).to_digit(16);
            u8::try_from(digit(pair[0])? * 16 + digit(pair[1])?).ok()
        })
        .collect()
}

/// What a broker signs: the challenge bound to the Pier it was given by
/// (`pier_identity`, the `spki-sha256:…` identity of the Pier's key). A proof
/// made for another Pier, or for a Pier that is not the one the broker dialled,
/// verifies nowhere else.
#[must_use]
pub fn proof_message(challenge: &[u8], pier_identity: &str) -> Vec<u8> {
    let mut message = Vec::with_capacity(PROOF_DOMAIN.len() + challenge.len() + 64);
    message.extend_from_slice(PROOF_DOMAIN);
    message.push(0);
    message.extend_from_slice(challenge);
    message.push(0);
    message.extend_from_slice(pier_identity.as_bytes());
    message
}

macro_rules! typed_read {
    ($name:ident, $tag:expr) => {
        impl $name {
            /// Reads a peer's text as this message. `None` for anything else,
            /// whatever the reason.
            #[must_use]
            pub fn read(text: &str) -> Option<Self> {
                let message: Self = serde_json::from_str(text).ok()?;
                (message.msg_type == $tag).then_some(message)
            }
        }
    };
}

/// `via_broker`: the Deck names the broker it came through.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ViaBrokerMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    /// The SHA-256 of the broker's certificate, as the Deck pinned it at the
    /// broker's sign-in.
    pub fingerprint: String,
}

impl ViaBrokerMsg {
    #[must_use]
    pub fn new(fingerprint: impl Into<String>) -> Self {
        Self {
            msg_type: VIA_BROKER.to_owned(),
            fingerprint: fingerprint.into(),
        }
    }
}
typed_read!(ViaBrokerMsg, VIA_BROKER);

/// `broker_pair_begin`: a broker says which fingerprint it will prove.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrokerPairBeginMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub fingerprint: String,
}

impl BrokerPairBeginMsg {
    #[must_use]
    pub fn new(fingerprint: impl Into<String>) -> Self {
        Self {
            msg_type: BROKER_PAIR_BEGIN.to_owned(),
            fingerprint: fingerprint.into(),
        }
    }
}
typed_read!(BrokerPairBeginMsg, BROKER_PAIR_BEGIN);

/// `broker_pair_challenge`: the Pier's nonce, [`CHALLENGE_BYTES`] bytes in
/// lowercase hexadecimal.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrokerPairChallengeMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub nonce: String,
}

impl BrokerPairChallengeMsg {
    #[must_use]
    pub fn new(nonce: &[u8; CHALLENGE_BYTES]) -> Self {
        Self {
            msg_type: BROKER_PAIR_CHALLENGE.to_owned(),
            nonce: to_hex(nonce),
        }
    }

    /// The nonce's bytes, if it is a whole challenge.
    #[must_use]
    pub fn nonce_bytes(&self) -> Option<Vec<u8>> {
        from_hex(&self.nonce, CHALLENGE_BYTES).filter(|bytes| bytes.len() == CHALLENGE_BYTES)
    }
}
typed_read!(BrokerPairChallengeMsg, BROKER_PAIR_CHALLENGE);

/// `broker_pair_proof`: the broker's certificate and its signature over
/// [`proof_message`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrokerPairProofMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    /// The certificate's DER, hexadecimal. Its SHA-256 must be the
    /// fingerprint the Pier holds as pending.
    pub certificate: String,
    /// The TLS `SignatureScheme` code point the signature was made with.
    pub scheme: u16,
    /// The signature, hexadecimal.
    pub signature: String,
}

impl BrokerPairProofMsg {
    #[must_use]
    pub fn new(certificate_der: &[u8], scheme: u16, signature: &[u8]) -> Self {
        Self {
            msg_type: BROKER_PAIR_PROOF.to_owned(),
            certificate: to_hex(certificate_der),
            scheme,
            signature: to_hex(signature),
        }
    }
}
typed_read!(BrokerPairProofMsg, BROKER_PAIR_PROOF);

/// `broker_paired`: the Pier's answer to a good proof.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrokerPairedMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub status_token: IssuedStatusToken,
}

impl BrokerPairedMsg {
    #[must_use]
    pub fn new(status_token: IssuedStatusToken) -> Self {
        Self {
            msg_type: BROKER_PAIRED.to_owned(),
            status_token,
        }
    }
}
typed_read!(BrokerPairedMsg, BROKER_PAIRED);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_message_round_trips_with_its_wire_name() {
        let fingerprint = "ab".repeat(32);
        let via = serde_json::to_string(&ViaBrokerMsg::new(fingerprint.clone())).unwrap();
        assert_eq!(
            via,
            format!(r#"{{"type":"via_broker","fingerprint":"{fingerprint}"}}"#)
        );
        assert_eq!(
            ViaBrokerMsg::read(&via),
            Some(ViaBrokerMsg::new(fingerprint.clone()))
        );
        let begin = serde_json::to_string(&BrokerPairBeginMsg::new(fingerprint.clone())).unwrap();
        assert!(begin.contains(r#""type":"broker_pair_begin""#));
        assert!(BrokerPairBeginMsg::read(&begin).is_some());
        let challenge = BrokerPairChallengeMsg::new(&[7; CHALLENGE_BYTES]);
        let text = serde_json::to_string(&challenge).unwrap();
        assert_eq!(
            BrokerPairChallengeMsg::read(&text).unwrap().nonce_bytes(),
            Some(vec![7; CHALLENGE_BYTES])
        );
        let proof = serde_json::to_string(&BrokerPairProofMsg::new(&[1, 2], 0x0403, &[9])).unwrap();
        assert_eq!(
            proof,
            r#"{"type":"broker_pair_proof","certificate":"0102","scheme":1027,"signature":"09"}"#
        );
        assert!(BrokerPairProofMsg::read(&proof).is_some());
    }

    #[test]
    fn a_message_of_another_type_is_not_read() {
        assert!(ViaBrokerMsg::read(r#"{"type":"status_query","fingerprint":"x"}"#).is_none());
        assert!(BrokerPairBeginMsg::read(r#"{"type":"via_broker","fingerprint":"x"}"#).is_none());
        assert!(BrokerPairProofMsg::read("not json").is_none());
    }

    #[test]
    fn a_fingerprint_and_a_hex_field_are_checked_strictly() {
        assert!(is_broker_fingerprint_shape(&"0f".repeat(32)));
        assert!(!is_broker_fingerprint_shape(&"0F".repeat(32)));
        assert!(!is_broker_fingerprint_shape(&"0f".repeat(31)));
        assert_eq!(from_hex("0aFf", 2), Some(vec![0x0a, 0xff]));
        assert_eq!(from_hex("0aff", 1), None);
        assert_eq!(from_hex("abc", 4), None);
        assert_eq!(from_hex("zz", 4), None);
        let short = BrokerPairChallengeMsg {
            msg_type: BROKER_PAIR_CHALLENGE.to_owned(),
            nonce: "00".repeat(8),
        };
        assert_eq!(short.nonce_bytes(), None);
    }

    #[test]
    fn a_proof_is_bound_to_the_challenge_and_to_the_pier() {
        let base = proof_message(&[1; 32], "spki-sha256:aa");
        assert_ne!(base, proof_message(&[2; 32], "spki-sha256:aa"));
        assert_ne!(base, proof_message(&[1; 32], "spki-sha256:bb"));
    }
}
