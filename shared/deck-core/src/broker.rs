// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! What a Deck knows about the brokers it is signed in to (ADR 0034): the
//! machine list each one gave, the credentials held for it, and the
//! connection a chosen machine becomes.
//!
//! This is the portable half. The conversation itself, a QUIC connection to
//! the broker, is `runtime::broker`; it reports here through [`BrokerNews`].
//! The password lives only in [`BrokerSessions`], in memory, and is zeroized
//! when the user signs out, when a sign-in is refused or fails, and when the
//! Deck drops it. It is never written to disk and never printed.

use std::collections::BTreeMap;

use arcen_protocol::broker::BrokerMachine;
use zeroize::Zeroize;

use crate::config::{ConnectionKind, SavedConnectionSummary};
use crate::connection_draft::ConnectionDraft;

/// Where to dial to reach a machine: the broker's address, not the machine's.
/// The machine is named by the TLS server name the draft's `host` carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerRoute {
    pub host: String,
    pub port: u16,
    /// The SHA-256 of the broker's certificate, lowercase hexadecimal, as the
    /// Deck saw it at the broker's sign-in. The Deck tells the machine's Pier
    /// after its own sign-in (`via_broker`, ADR 0036).
    pub fingerprint: Option<String>,
}

/// What the conversation with one broker last reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerNews {
    /// The machines the user may open now; replaces any earlier list.
    Machines(Vec<BrokerMachine>),
    /// The fingerprint of the certificate the broker presented, after the
    /// Deck's trust checks passed.
    Identified(String),
    /// The broker could not be reached, or the connection to it was lost; the
    /// Deck keeps trying and the last list stays, marked offline.
    Offline,
    /// The broker refused the sign-in, in its own plain words.
    Refused(String),
    /// The sign-in cannot go on (not a broker, wrong software); the Deck's
    /// words.
    Failed(String),
}

/// One broker's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerPhase {
    /// Nothing is held for the broker: the sign-in form shows.
    SignedOut,
    /// The sign-in is on its way.
    SigningIn,
    /// Signed in. `offline` is true while the Deck is reconnecting.
    Listed {
        machines: Vec<BrokerMachine>,
        offline: bool,
    },
}

struct Entry {
    phase: BrokerPhase,
    fingerprint: Option<String>,
    username: String,
    password: String,
}

impl Entry {
    fn wipe(&mut self) {
        self.password.zeroize();
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.wipe();
    }
}

/// The brokers this Deck is signed in to, by saved-connection id.
#[derive(Default)]
pub struct BrokerSessions {
    entries: BTreeMap<String, Entry>,
    refusals: BTreeMap<String, String>,
}

impl std::fmt::Debug for BrokerSessions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BrokerSessions")
            .field("brokers", &self.entries.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl BrokerSessions {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Holds the credentials for `id` and marks the sign-in on its way. Any
    /// earlier state, and the last refusal, is replaced.
    pub fn begin_sign_in(&mut self, id: &str, username: &str, password: &str) {
        self.refusals.remove(id);
        self.entries.insert(
            id.to_owned(),
            Entry {
                phase: BrokerPhase::SigningIn,
                fingerprint: None,
                username: username.to_owned(),
                password: password.to_owned(),
            },
        );
    }

    /// Takes what the conversation reported. News for a broker the user has
    /// signed out of is dropped.
    pub fn apply(&mut self, id: &str, news: BrokerNews) {
        match news {
            BrokerNews::Machines(machines) => {
                if let Some(entry) = self.entries.get_mut(id) {
                    entry.phase = BrokerPhase::Listed {
                        machines,
                        offline: false,
                    };
                }
            }
            BrokerNews::Identified(fingerprint) => {
                if let Some(entry) = self.entries.get_mut(id) {
                    entry.fingerprint = Some(fingerprint);
                }
            }
            BrokerNews::Offline => {
                if let Some(entry) = self.entries.get_mut(id)
                    && let BrokerPhase::Listed { offline, .. } = &mut entry.phase
                {
                    *offline = true;
                }
            }
            BrokerNews::Refused(words) | BrokerNews::Failed(words) => {
                if self.entries.remove(id).is_some() {
                    self.refusals.insert(id.to_owned(), words);
                }
            }
        }
    }

    /// Signs out of `id`: the credentials are wiped and the form shows again.
    pub fn sign_out(&mut self, id: &str) {
        self.entries.remove(id);
        self.refusals.remove(id);
    }

    /// Signs out of every broker (the Deck is quitting).
    pub fn sign_out_all(&mut self) {
        self.entries.clear();
        self.refusals.clear();
    }

    /// Forgets the last refusal shown for `id` (the user is typing again).
    pub fn forget_refusal(&mut self, id: &str) {
        self.refusals.remove(id);
    }

    #[must_use]
    pub fn phase(&self, id: &str) -> BrokerPhase {
        self.entries
            .get(id)
            .map_or(BrokerPhase::SignedOut, |entry| entry.phase.clone())
    }

    /// The machines of a signed-in broker, and whether the Deck is
    /// reconnecting to it.
    #[must_use]
    pub fn listing(&self, id: &str) -> Option<(&[BrokerMachine], bool)> {
        match &self.entries.get(id)?.phase {
            BrokerPhase::Listed { machines, offline } => Some((machines, *offline)),
            _ => None,
        }
    }

    /// Whether the sign-in to `id` is on its way.
    #[must_use]
    pub fn is_signing_in(&self, id: &str) -> bool {
        matches!(
            self.entries.get(id).map(|entry| &entry.phase),
            Some(BrokerPhase::SigningIn)
        )
    }

    /// Why the last sign-in to `id` did not go through.
    #[must_use]
    pub fn refusal(&self, id: &str) -> Option<&str> {
        self.refusals.get(id).map(String::as_str)
    }

    /// The connection that opening `machine` is: the machine's own TLS name
    /// as its host (its certificate is pinned and checked under that name),
    /// the broker's address as the place to dial, and the credentials the
    /// user signed in to the broker with. `None` when the broker is not
    /// signed in, is offline, or the machine is not one the broker listed as
    /// connectable.
    #[must_use]
    pub fn machine_draft(
        &self,
        broker: &SavedConnectionSummary,
        machine_id: &str,
    ) -> Option<ConnectionDraft> {
        let entry = self.entries.get(&broker.id)?;
        let BrokerPhase::Listed {
            machines,
            offline: false,
        } = &entry.phase
        else {
            return None;
        };
        let machine = machines.iter().find(|machine| machine.id == machine_id)?;
        if !machine.status.can_connect() {
            return None;
        }
        let mut draft = ConnectionDraft::new(ConnectionKind::DirectMachine);
        draft.saved_connection_id = Some(broker.id.clone());
        draft.name = Some(machine.name.clone());
        draft.host.clone_from(&machine.server_name);
        draft.port = broker.port;
        draft.use_tls = true;
        draft.username.clone_from(&entry.username);
        draft.password.clone_from(&entry.password);
        draft.via = Some(Box::new(BrokerRoute {
            host: broker.host.clone(),
            port: broker.port,
            fingerprint: entry.fingerprint.clone(),
        }));
        Some(draft)
    }
}

#[cfg(test)]
mod tests {
    use arcen_protocol::broker::BrokerMachineStatus;

    use super::*;

    fn broker() -> SavedConnectionSummary {
        SavedConnectionSummary {
            id: "office".to_owned(),
            kind: ConnectionKind::Broker,
            name: "Office".to_owned(),
            host: "broker.example.internal".to_owned(),
            port: 18_444,
            use_tls: true,
            transport: crate::config::SavedTransport::Quic,
            identity_security_mode: None,
            settings: crate::config::SavedConnectionSettings::default(),
            unknown: serde_json::Map::new(),
        }
    }

    fn machine(id: &str, status: BrokerMachineStatus) -> BrokerMachine {
        BrokerMachine {
            id: id.to_owned(),
            name: format!("Desk {id}"),
            server_name: format!("pier-{id}.example.internal"),
            status,
        }
    }

    fn listed() -> BrokerSessions {
        let mut sessions = BrokerSessions::new();
        sessions.begin_sign_in("office", "alice", "secret");
        sessions.apply("office", BrokerNews::Identified("ab".repeat(32)));
        sessions.apply(
            "office",
            BrokerNews::Machines(vec![
                machine("a", BrokerMachineStatus::Ready),
                machine("b", BrokerMachineStatus::InUse),
                machine("c", BrokerMachineStatus::Unreachable),
            ]),
        );
        sessions
    }

    #[test]
    fn opening_a_machine_dials_the_broker_under_the_machines_name() {
        let sessions = listed();
        let draft = sessions.machine_draft(&broker(), "a").unwrap();
        assert_eq!(draft.host, "pier-a.example.internal");
        assert_eq!(draft.port, 18_444);
        assert_eq!(draft.name.as_deref(), Some("Desk a"));
        assert_eq!(draft.username, "alice");
        assert_eq!(draft.password, "secret");
        assert_eq!(
            draft.via,
            Some(Box::new(BrokerRoute {
                host: "broker.example.internal".to_owned(),
                port: 18_444,
                fingerprint: Some("ab".repeat(32)),
            }))
        );
        // Ready and in use connect; an unreachable machine does not.
        assert!(sessions.machine_draft(&broker(), "b").is_some());
        assert!(sessions.machine_draft(&broker(), "c").is_none());
        assert!(sessions.machine_draft(&broker(), "missing").is_none());
    }

    #[test]
    fn offline_or_signed_out_opens_nothing_and_a_refusal_wipes_the_password() {
        let mut sessions = listed();
        sessions.apply("office", BrokerNews::Offline);
        assert!(sessions.machine_draft(&broker(), "a").is_none());
        assert_eq!(
            sessions.listing("office").map(|(_, offline)| offline),
            Some(true)
        );
        sessions.apply("office", BrokerNews::Machines(Vec::new()));
        assert_eq!(
            sessions.listing("office").map(|(_, offline)| offline),
            Some(false)
        );

        sessions.apply("office", BrokerNews::Refused("Wrong password.".to_owned()));
        assert_eq!(sessions.phase("office"), BrokerPhase::SignedOut);
        assert_eq!(sessions.refusal("office"), Some("Wrong password."));
        assert!(sessions.machine_draft(&broker(), "a").is_none());
        // News for a broker nobody is signed in to is dropped.
        sessions.apply(
            "office",
            BrokerNews::Machines(vec![machine("a", BrokerMachineStatus::Ready)]),
        );
        assert_eq!(sessions.phase("office"), BrokerPhase::SignedOut);
    }

    #[test]
    fn an_entry_wipes_its_password() {
        let mut entry = Entry {
            phase: BrokerPhase::SigningIn,
            fingerprint: None,
            username: "alice".to_owned(),
            password: "secret".to_owned(),
        };
        entry.wipe();
        assert!(entry.password.is_empty());
    }

    #[test]
    fn signing_out_forgets_the_credentials() {
        let mut sessions = listed();
        sessions.sign_out("office");
        assert_eq!(sessions.phase("office"), BrokerPhase::SignedOut);
        assert!(sessions.machine_draft(&broker(), "a").is_none());
        assert!(!format!("{sessions:?}").contains("secret"));
    }
}
