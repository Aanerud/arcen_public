// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The broker conversation (ADR 0034): a Deck signs in once to a broker and
//! is told which machines it may open.
//!
//! A broker is an ordinary Arcen QUIC endpoint. Its `server_hello` carries
//! the [`BROKER_V1_CAPABILITY`] flag in `device_capabilities`; the Deck then
//! sends [`BrokerSignInMsg`] and receives [`BrokerMachinesMsg`] (again, whenever
//! the list changes) or [`BrokerRefusedMsg`]. Opening a machine is not a
//! message: the Deck dials the broker's address with the machine's
//! [`BrokerMachine::server_name`] as its TLS server name, and the broker
//! forwards that connection unopened.

use std::fmt::{self, Formatter};

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::messages::ServerHelloMsg;

/// `device_capabilities` key in a broker's `server_hello`: `true` says this
/// endpoint speaks the broker conversation.
pub const BROKER_V1_CAPABILITY: &str = "broker_v1";
/// Deck → broker: the credentials to check. See [`BrokerSignInMsg`].
pub const BROKER_SIGN_IN: &str = "broker_sign_in";
/// Broker → Deck: the machines the user may open. See [`BrokerMachinesMsg`].
pub const BROKER_MACHINES: &str = "broker_machines";
/// Broker → Deck: the sign-in was refused. See [`BrokerRefusedMsg`].
pub const BROKER_REFUSED: &str = "broker_refused";

/// Most machines one list carries.
pub const MAX_BROKER_MACHINES: usize = 256;
/// Longest machine id, in bytes.
pub const MAX_BROKER_ID_BYTES: usize = 64;
/// Longest machine name, in bytes.
pub const MAX_BROKER_NAME_BYTES: usize = 128;
/// Longest TLS server name (a DNS name), in bytes.
pub const MAX_BROKER_SERVER_NAME_BYTES: usize = 253;
/// Longest username, in bytes.
pub const MAX_BROKER_USERNAME_BYTES: usize = 256;
/// Longest password, in bytes.
pub const MAX_BROKER_PASSWORD_BYTES: usize = 1024;
/// Longest refusal reason, in bytes.
pub const MAX_BROKER_REASON_BYTES: usize = 240;

/// Why a broker message is not acceptable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerValidationError {
    /// The `type` is not this message's.
    MessageType,
    /// A username or password is empty, too long or has a control character.
    Credentials,
    /// More than [`MAX_BROKER_MACHINES`] machines.
    TooManyMachines,
    /// A machine id is empty, too long, or repeated in the list.
    MachineId,
    /// A machine name is empty, too long or has a control character.
    MachineName,
    /// A machine's server name is not a DNS name.
    MachineServerName,
    /// A refusal reason is empty, too long or has a control character.
    Reason,
}

impl fmt::Display for BrokerValidationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::MessageType => "the broker message has the wrong type",
            Self::Credentials => "the broker sign-in carries unusable credentials",
            Self::TooManyMachines => "the broker listed too many machines",
            Self::MachineId => "the broker listed a machine with an unusable id",
            Self::MachineName => "the broker listed a machine with an unusable name",
            Self::MachineServerName => "the broker listed a machine with an unusable server name",
            Self::Reason => "the broker gave an unusable reason",
        })
    }
}

impl std::error::Error for BrokerValidationError {}

/// Whether a `server_hello` says its sender is a broker.
#[must_use]
pub fn server_hello_is_broker(hello: &ServerHelloMsg) -> bool {
    hello
        .device_capabilities
        .get(BROKER_V1_CAPABILITY)
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

/// A server hello a broker sends: the capability and nothing about a desktop.
#[must_use]
pub fn broker_server_hello(name: &str) -> ServerHelloMsg {
    serde_json::from_value(serde_json::json!({
        "type": crate::messages::SERVER_HELLO,
        "server_name": name,
        "device_capabilities": { BROKER_V1_CAPABILITY: true },
    }))
    .expect("a hello of only defaulted fields and a capability parses")
}

fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

fn plain_text(text: &str, limit: usize) -> bool {
    !text.trim().is_empty() && text.len() <= limit && !has_control(text)
}

/// A TLS server name: dot-separated labels of letters, digits and hyphens
/// (underscore too: internal names use it), none empty, none longer than 63
/// bytes, and not an IP literal's brackets or a port.
fn valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_BROKER_SERVER_NAME_BYTES
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        })
}

/// Deck → broker, control lane: the credentials the broker checks. They are
/// the same ones the Deck then sends to a machine; the broker uses them to
/// decide what to list and keeps neither.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrokerSignInMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub username: String,
    pub password: String,
}

impl BrokerSignInMsg {
    /// A sign-in.
    ///
    /// # Errors
    ///
    /// [`BrokerValidationError::Credentials`] for an empty, long or
    /// control-character username, or an empty or long password.
    pub fn new(
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<Self, BrokerValidationError> {
        let message = Self {
            msg_type: BROKER_SIGN_IN.to_owned(),
            username: username.into(),
            password: password.into(),
        };
        message.validate()?;
        Ok(message)
    }

    /// Checks a received sign-in.
    ///
    /// # Errors
    ///
    /// The first unusable field.
    pub fn validate(&self) -> Result<(), BrokerValidationError> {
        if self.msg_type != BROKER_SIGN_IN {
            return Err(BrokerValidationError::MessageType);
        }
        if !plain_text(&self.username, MAX_BROKER_USERNAME_BYTES)
            || self.password.is_empty()
            || self.password.len() > MAX_BROKER_PASSWORD_BYTES
        {
            return Err(BrokerValidationError::Credentials);
        }
        Ok(())
    }
}

/// The password is wiped whenever a sign-in is dropped, as an
/// `AuthResponse`'s is.
impl Drop for BrokerSignInMsg {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

impl zeroize::ZeroizeOnDrop for BrokerSignInMsg {}

impl fmt::Debug for BrokerSignInMsg {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BrokerSignInMsg")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// What a broker knows of a machine right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrokerMachineStatus {
    /// Free: opening it starts a session.
    Ready,
    /// A session is on it. The user may still open it (the machine decides).
    InUse,
    /// Off, or the broker cannot reach it. Also what a status this Deck does
    /// not know reads as.
    #[serde(other)]
    Unreachable,
}

impl BrokerMachineStatus {
    /// Whether Connect is offered.
    #[must_use]
    pub const fn can_connect(self) -> bool {
        matches!(self, Self::Ready | Self::InUse)
    }
}

/// One machine a user may open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerMachine {
    /// The broker's own id for the machine; stable across lists.
    pub id: String,
    /// What the user sees.
    pub name: String,
    /// The TLS server name to dial with, and the name the machine's
    /// certificate is checked and pinned under.
    pub server_name: String,
    pub status: BrokerMachineStatus,
}

/// Broker → Deck, control lane: the machines the user may open. Sent after a
/// sign-in and again whenever a status or the set changes; each list replaces
/// the one before.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrokerMachinesMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub machines: Vec<BrokerMachine>,
}

impl BrokerMachinesMsg {
    /// A list.
    ///
    /// # Errors
    ///
    /// The first unusable field.
    pub fn new(machines: Vec<BrokerMachine>) -> Result<Self, BrokerValidationError> {
        let message = Self {
            msg_type: BROKER_MACHINES.to_owned(),
            machines,
        };
        message.validate()?;
        Ok(message)
    }

    /// Checks a received list: bounded, ids unique, names printable, server
    /// names DNS names.
    ///
    /// # Errors
    ///
    /// The first unusable field.
    pub fn validate(&self) -> Result<(), BrokerValidationError> {
        if self.msg_type != BROKER_MACHINES {
            return Err(BrokerValidationError::MessageType);
        }
        if self.machines.len() > MAX_BROKER_MACHINES {
            return Err(BrokerValidationError::TooManyMachines);
        }
        for (index, machine) in self.machines.iter().enumerate() {
            if !plain_text(&machine.id, MAX_BROKER_ID_BYTES)
                || self.machines[..index]
                    .iter()
                    .any(|earlier| earlier.id == machine.id)
            {
                return Err(BrokerValidationError::MachineId);
            }
            if !plain_text(&machine.name, MAX_BROKER_NAME_BYTES) {
                return Err(BrokerValidationError::MachineName);
            }
            if !valid_server_name(&machine.server_name) {
                return Err(BrokerValidationError::MachineServerName);
            }
        }
        Ok(())
    }
}

/// Broker → Deck, control lane: the sign-in was refused, in words the user
/// can read. The broker then closes the connection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrokerRefusedMsg {
    #[serde(rename = "type")]
    pub msg_type: String,
    pub reason: String,
}

impl BrokerRefusedMsg {
    /// A refusal.
    ///
    /// # Errors
    ///
    /// [`BrokerValidationError::Reason`] for an empty, long or
    /// control-character reason.
    pub fn new(reason: impl Into<String>) -> Result<Self, BrokerValidationError> {
        let message = Self {
            msg_type: BROKER_REFUSED.to_owned(),
            reason: reason.into(),
        };
        message.validate()?;
        Ok(message)
    }

    /// Checks a received refusal.
    ///
    /// # Errors
    ///
    /// The first unusable field.
    pub fn validate(&self) -> Result<(), BrokerValidationError> {
        if self.msg_type != BROKER_REFUSED {
            return Err(BrokerValidationError::MessageType);
        }
        if !plain_text(&self.reason, MAX_BROKER_REASON_BYTES) {
            return Err(BrokerValidationError::Reason);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(id: &str, status: BrokerMachineStatus) -> BrokerMachine {
        BrokerMachine {
            id: id.to_owned(),
            name: format!("Desk {id}"),
            server_name: format!("pier-{id}.example.internal"),
            status,
        }
    }

    #[test]
    fn the_messages_round_trip_with_their_wire_names() {
        let sign_in = BrokerSignInMsg::new("alice@corp.example", "secret").unwrap();
        let json = serde_json::to_value(&sign_in).unwrap();
        assert_eq!(json["type"], "broker_sign_in");
        assert_eq!(
            serde_json::from_value::<BrokerSignInMsg>(json).unwrap(),
            sign_in
        );

        let list = BrokerMachinesMsg::new(vec![
            machine("a", BrokerMachineStatus::Ready),
            machine("b", BrokerMachineStatus::InUse),
            machine("c", BrokerMachineStatus::Unreachable),
        ])
        .unwrap();
        let json = serde_json::to_value(&list).unwrap();
        assert_eq!(json["type"], "broker_machines");
        assert_eq!(json["machines"][1]["status"], "in_use");
        assert_eq!(
            serde_json::from_value::<BrokerMachinesMsg>(json).unwrap(),
            list
        );

        let refused = BrokerRefusedMsg::new("The password is not right.").unwrap();
        assert_eq!(
            serde_json::to_value(&refused).unwrap()["type"],
            "broker_refused"
        );
    }

    #[test]
    fn an_unknown_status_reads_as_unreachable_and_never_connects() {
        let parsed: BrokerMachine = serde_json::from_str(
            r#"{"id":"a","name":"A","server_name":"a.example.internal","status":"sleeping"}"#,
        )
        .unwrap();
        assert_eq!(parsed.status, BrokerMachineStatus::Unreachable);
        assert!(!parsed.status.can_connect());
        assert!(BrokerMachineStatus::Ready.can_connect());
        assert!(BrokerMachineStatus::InUse.can_connect());
    }

    #[test]
    fn a_list_is_bounded_and_its_names_are_checked() {
        let many = (0..=MAX_BROKER_MACHINES)
            .map(|index| machine(&index.to_string(), BrokerMachineStatus::Ready))
            .collect();
        assert_eq!(
            BrokerMachinesMsg::new(many),
            Err(BrokerValidationError::TooManyMachines)
        );
        let twice = vec![
            machine("a", BrokerMachineStatus::Ready),
            machine("a", BrokerMachineStatus::Ready),
        ];
        assert_eq!(
            BrokerMachinesMsg::new(twice),
            Err(BrokerValidationError::MachineId)
        );
        for bad in [
            "",
            "pier.example:18444",
            "[::1]",
            "a..b",
            "a b.example",
            "-",
        ] {
            let mut odd = machine("a", BrokerMachineStatus::Ready);
            odd.server_name = bad.to_owned();
            let result = BrokerMachinesMsg::new(vec![odd]);
            if bad == "-" {
                assert!(result.is_ok(), "a single label of hyphens is only odd");
            } else {
                assert_eq!(
                    result,
                    Err(BrokerValidationError::MachineServerName),
                    "{bad}"
                );
            }
        }
        let mut unnamed = machine("a", BrokerMachineStatus::Ready);
        unnamed.name = "bad\nname".to_owned();
        assert_eq!(
            BrokerMachinesMsg::new(vec![unnamed]),
            Err(BrokerValidationError::MachineName)
        );
    }

    #[test]
    fn a_sign_in_wipes_its_password_on_drop() {
        fn zeroized_on_drop<T: zeroize::ZeroizeOnDrop>() {}
        zeroized_on_drop::<BrokerSignInMsg>();
        let mut message = BrokerSignInMsg::new("alice", "hunter2").unwrap();
        message.password.zeroize();
        assert!(message.password.is_empty());
        assert_eq!(message.username, "alice");
    }

    #[test]
    fn a_sign_in_needs_both_credentials_and_never_prints_the_password() {
        assert_eq!(
            BrokerSignInMsg::new("", "secret"),
            Err(BrokerValidationError::Credentials)
        );
        assert_eq!(
            BrokerSignInMsg::new("alice", ""),
            Err(BrokerValidationError::Credentials)
        );
        let sign_in = BrokerSignInMsg::new("alice", "hunter2").unwrap();
        assert!(!format!("{sign_in:?}").contains("hunter2"));
    }

    #[test]
    fn a_broker_hello_carries_the_capability_and_a_pier_hello_does_not() {
        let hello = broker_server_hello("Broker");
        let json = serde_json::to_value(&hello).unwrap();
        assert_eq!(json["device_capabilities"]["broker_v1"], true);
        assert!(server_hello_is_broker(
            &serde_json::from_value(json).unwrap()
        ));
        assert!(!server_hello_is_broker(
            &serde_json::from_str(r#"{"type":"server_hello"}"#).unwrap()
        ));
    }

    #[test]
    fn a_message_of_another_type_is_refused() {
        let mut list = BrokerMachinesMsg::new(Vec::new()).unwrap();
        list.msg_type = BROKER_REFUSED.to_owned();
        assert_eq!(list.validate(), Err(BrokerValidationError::MessageType));
    }
}
