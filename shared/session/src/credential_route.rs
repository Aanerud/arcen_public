// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Which process may be handed a Deck's credential, and what it may be
//! handed instead.
//!
//! A Pier whose network process relays sign-ins to a desktop agent that runs
//! as a person (the macOS service and its Aqua agents) must not hand that
//! agent another account's password: the person who owns the agent could
//! read it. So before a credential leaves the network process, the account
//! the Deck names is compared with the account the agent runs as
//! ([`route_credential`]). Only that account's own agent, or an agent that
//! runs as the system (a login window), is given the credential; any other
//! name is refused unchecked ([`CredentialRoute::OtherAccount`]).
//!
//! Only the account's exact short name, byte for byte, is matched without
//! the directory: it is the record's own name, which no other account
//! holds. Every other spelling (another case, the full name, an alias) is
//! resolved by the directory ([`CredentialRoute::Lookup`], decided by
//! [`route_resolved`]) and forwarded only when it resolves to the served
//! account's uid. A full name is never matched locally: two accounts may
//! share one, and one account's full name may be another's short name; nor
//! is case folded locally, where Unicode folding makes look-alikes equal
//! (the Kelvin sign folds to `k`). An unknown name and another account's
//! name are refused alike, so the refusal never says whether an account
//! exists; it says only that the name is not the served account's, which
//! the screen at the desk already shows.
//!
//! When the network process checks the credential itself, the agent is
//! given an [`AuthGrant`] instead: proof of one sign-in, for its own account
//! and this connection, answering a challenge the agent issued, briefly and
//! once ([`GrantChallenges`]).

use serde::{Deserialize, Serialize};

/// The account a desktop agent runs as: its uid, and the short name the
/// network process may compare without asking the directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServedAccount {
    uid: u32,
    short_name: Option<String>,
}

impl ServedAccount {
    /// The account `uid`, whose record is named `short_name` (`None` when
    /// the directory did not say: every name is then looked up).
    #[must_use]
    pub fn new(uid: u32, short_name: Option<String>) -> Self {
        Self {
            uid,
            short_name: short_name.filter(|name| !name.is_empty()),
        }
    }

    /// The account's numeric identity.
    #[must_use]
    pub const fn uid(&self) -> u32 {
        self.uid
    }

    /// Whether `claimed` is exactly the account's short name. Anything else
    /// is for the directory to resolve.
    #[must_use]
    pub fn answers_to(&self, claimed: &str) -> bool {
        self.short_name.as_deref() == Some(claimed)
    }
}

/// What the directory said about a name the Deck gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountLookup {
    /// The name is this account.
    Found(u32),
    /// No account answers to the name.
    NotFound,
    /// The directory did not answer in time.
    Unavailable,
}

/// Where a Deck's credential may go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialRoute {
    /// To the agent: it runs as the system, or as the named account.
    Forward,
    /// The name is not one the served account is known by; only the
    /// directory can say whether it is an alias ([`route_resolved`]).
    Lookup,
    /// Refused without forwarding: the name is another account's, or no
    /// account's.
    OtherAccount,
    /// Refused without forwarding: the Deck named no account.
    NoAccount,
    /// Refused without forwarding: the directory could not say whose the
    /// name is. Nothing was learnt about the credential.
    LookupUnavailable,
}

/// Where the credential for `claimed` may go, when the agent serves `served`
/// (`None`: an agent that runs as the system, such as a login window's,
/// which may sign any account in).
#[must_use]
pub fn route_credential(served: Option<&ServedAccount>, claimed: &str) -> CredentialRoute {
    match served {
        None => CredentialRoute::Forward,
        Some(_) if claimed.is_empty() => CredentialRoute::NoAccount,
        Some(served) if served.answers_to(claimed) => CredentialRoute::Forward,
        Some(_) => CredentialRoute::Lookup,
    }
}

/// Where the credential goes once the directory has said whose the name is
/// ([`CredentialRoute::Lookup`]).
#[must_use]
pub const fn route_resolved(served: &ServedAccount, lookup: AccountLookup) -> CredentialRoute {
    match lookup {
        AccountLookup::Found(uid) if uid == served.uid => CredentialRoute::Forward,
        AccountLookup::Found(_) | AccountLookup::NotFound => CredentialRoute::OtherAccount,
        AccountLookup::Unavailable => CredentialRoute::LookupUnavailable,
    }
}

/// Proof that the network process checked one sign-in itself (PAM, as the
/// service account), handed to the agent of the account it proved instead of
/// the credential: for that account, on one relayed connection, in answer to
/// one challenge the agent issued ([`GrantChallenges`]).
///
/// The grant carries no expiry of its own. The agent that admits it is the
/// one that issued its nonce, so the lifetime is read on one clock, the
/// agent's ([`arcen_identity::local_proof::PROOF_LIFETIME`] from the
/// challenge); a copy, a replay or a grant for another connection finds no
/// challenge to answer.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthGrant {
    /// The account's short name, as the directory gave it.
    pub account: String,
    /// The account's numeric identity.
    pub uid: u32,
    /// The relayed connection the sign-in came on.
    pub connection: u64,
    /// The agent's challenge it answers
    /// ([`arcen_identity::local_proof::IdentityNonce::to_hex`]).
    pub nonce: String,
}

impl std::fmt::Debug for AuthGrant {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuthGrant")
            .field("account", &self.account)
            .field("uid", &self.uid)
            .field("connection", &self.connection)
            .finish_non_exhaustive()
    }
}

impl AuthGrant {
    /// The grant for `account` (`uid`) on `connection`, answering the
    /// agent's challenge `nonce`.
    #[must_use]
    pub fn issue(
        account: String,
        uid: u32,
        connection: u64,
        nonce: arcen_identity::local_proof::IdentityNonce,
    ) -> Self {
        Self {
            account,
            uid,
            connection,
            nonce: nonce.to_hex(),
        }
    }
}

/// Why an agent refused an [`AuthGrant`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantRefusal {
    /// The grant is for another account than the agent's.
    OtherAccount,
    /// The grant is for another connection than the one it arrived on.
    OtherConnection,
    /// The grant's nonce is not one a challenge carries.
    Malformed,
    /// The grant answers no live challenge of this agent for this
    /// connection: never issued, used before, expired or contested. What
    /// the challenge book read.
    Unchallenged(arcen_identity::local_proof::ProofOutcome),
}

/// The challenges an agent issued for [`AuthGrant`]s, and the grants that
/// answered them: each nonce is bound to the connection it was issued for
/// and the agent's own account, admits one grant, is taken by the first
/// grant that names it whatever it says, and expires after
/// [`arcen_identity::local_proof::PROOF_LIFETIME`] on the agent's own
/// monotonic clock ([`arcen_identity::local_proof::IdentityProofBook`]).
/// Pure: the caller draws the nonce from the operating system's random
/// source and passes its own time.
#[derive(Debug, Default)]
pub struct GrantChallenges {
    book: arcen_identity::local_proof::IdentityProofBook,
}

impl GrantChallenges {
    /// Issues `nonce` for a grant on `connection`, for an agent that runs as
    /// `own_uid`.
    ///
    /// # Errors
    ///
    /// Why the nonce was not issued: used before, or too many pending.
    pub fn challenge(
        &mut self,
        nonce: arcen_identity::local_proof::IdentityNonce,
        connection: u64,
        own_uid: u32,
        now: std::time::Duration,
    ) -> Result<(), arcen_identity::local_proof::IssueRefusal> {
        self.book.issue(nonce, connection, own_uid, now)
    }

    /// Admits `grant`, which arrived on `connection`, at `now`: the account
    /// it proved. Its nonce is taken whatever the answer.
    ///
    /// # Errors
    ///
    /// Why the grant is not this agent's to use.
    pub fn admit(
        &mut self,
        grant: AuthGrant,
        connection: u64,
        now: std::time::Duration,
    ) -> Result<String, GrantRefusal> {
        use arcen_identity::local_proof::{IdentityNonce, ProofOutcome};
        let nonce = IdentityNonce::parse_hex(&grant.nonce).ok_or(GrantRefusal::Malformed)?;
        self.book.prove(nonce, grant.uid, now);
        let outcome = self.book.take(nonce, connection);
        if grant.connection != connection {
            return Err(GrantRefusal::OtherConnection);
        }
        match outcome {
            ProofOutcome::Proven => Ok(grant.account),
            ProofOutcome::WrongAccount => Err(GrantRefusal::OtherAccount),
            other => Err(GrantRefusal::Unchallenged(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alice() -> ServedAccount {
        ServedAccount::new(501, Some("alice".to_owned()))
    }

    #[test]
    fn a_login_window_agent_may_be_given_any_credential() {
        assert_eq!(route_credential(None, "bob"), CredentialRoute::Forward);
        assert_eq!(route_credential(None, ""), CredentialRoute::Forward);
    }

    /// Only the exact short name is matched without the directory: another
    /// case, a full name, or a look-alike (the Kelvin sign, which Unicode
    /// folds to `k`) is looked up.
    #[test]
    fn a_persons_agent_is_given_only_its_exact_short_names_credential_unasked() {
        let alice = alice();
        assert_eq!(
            route_credential(Some(&alice), "alice"),
            CredentialRoute::Forward
        );
        assert_eq!(
            route_credential(Some(&alice), ""),
            CredentialRoute::NoAccount
        );
        for other in ["ALICE", "Alice Example", "bob", "alic", "alice "] {
            assert_eq!(
                route_credential(Some(&alice), other),
                CredentialRoute::Lookup,
                "{other}"
            );
        }
        let kim = ServedAccount::new(501, Some("kim".to_owned()));
        assert_eq!(
            route_credential(Some(&kim), "\u{212A}im"),
            CredentialRoute::Lookup
        );
        let unnamed = ServedAccount::new(501, None);
        assert_eq!(
            route_credential(Some(&unnamed), "alice"),
            CredentialRoute::Lookup
        );
    }

    /// A name is forwarded only when the directory resolves it to the
    /// served uid: the account's own other spellings are, while a full name
    /// that is another account's short name, or that two accounts share, is
    /// refused when it resolves elsewhere.
    #[test]
    fn a_looked_up_name_is_forwarded_only_for_the_served_uid() {
        let alice = alice();
        // "ALICE" or "Alice Example", resolved by the directory to alice.
        assert_eq!(
            route_resolved(&alice, AccountLookup::Found(501)),
            CredentialRoute::Forward
        );
        // Alice's full name is "bob", and "bob" is another account's short
        // name; or "John Smith" names two accounts and resolves to the
        // other one.
        assert_eq!(
            route_resolved(&alice, AccountLookup::Found(502)),
            CredentialRoute::OtherAccount
        );
        // A look-alike no account answers to reads as another account: the
        // refusal does not say whether a name exists.
        assert_eq!(
            route_resolved(&alice, AccountLookup::NotFound),
            CredentialRoute::OtherAccount
        );
        assert_eq!(
            route_resolved(&alice, AccountLookup::Unavailable),
            CredentialRoute::LookupUnavailable
        );
    }

    fn nonce(byte: u8) -> arcen_identity::local_proof::IdentityNonce {
        arcen_identity::local_proof::IdentityNonce::from_bytes([byte; 16])
    }

    const fn at(seconds: u64) -> std::time::Duration {
        std::time::Duration::from_secs(seconds)
    }

    /// A grant admits only an answer to the agent's own live challenge: for
    /// its account and connection, once, within the lifetime on the agent's
    /// clock (#712 R5-03).
    #[test]
    fn a_grant_admits_only_the_agents_own_challenge_once() {
        use arcen_identity::local_proof::{PROOF_LIFETIME, ProofOutcome};
        let mut challenges = GrantChallenges::default();
        let grant = |uid, connection, byte| {
            AuthGrant::issue("alice".to_owned(), uid, connection, nonce(byte))
        };

        challenges
            .challenge(nonce(1), 7, 501, at(0))
            .expect("issued");
        assert_eq!(
            challenges.admit(grant(501, 7, 1), 7, at(1)),
            Ok("alice".to_owned())
        );
        // A replayed copy finds no challenge.
        assert_eq!(
            challenges.admit(grant(501, 7, 1), 7, at(1)),
            Err(GrantRefusal::Unchallenged(ProofOutcome::Unknown))
        );

        // Another account's grant is refused, and its challenge is gone.
        challenges
            .challenge(nonce(2), 7, 501, at(0))
            .expect("issued");
        assert_eq!(
            challenges.admit(grant(502, 7, 2), 7, at(1)),
            Err(GrantRefusal::OtherAccount)
        );
        assert_eq!(
            challenges.admit(grant(501, 7, 2), 7, at(1)),
            Err(GrantRefusal::Unchallenged(ProofOutcome::Unknown))
        );

        // A grant for another connection, or arriving on one the challenge
        // was not issued for, is refused.
        challenges
            .challenge(nonce(3), 7, 501, at(0))
            .expect("issued");
        assert_eq!(
            challenges.admit(grant(501, 8, 3), 7, at(1)),
            Err(GrantRefusal::OtherConnection)
        );
        challenges
            .challenge(nonce(4), 7, 501, at(0))
            .expect("issued");
        assert_eq!(
            challenges.admit(grant(501, 8, 4), 8, at(1)),
            Err(GrantRefusal::Unchallenged(ProofOutcome::Unknown))
        );

        // A grant nobody challenged, an expired challenge, and a nonce that
        // is not one admit nothing.
        assert_eq!(
            challenges.admit(grant(501, 7, 5), 7, at(1)),
            Err(GrantRefusal::Unchallenged(ProofOutcome::Unknown))
        );
        challenges
            .challenge(nonce(6), 7, 501, at(0))
            .expect("issued");
        assert_eq!(
            challenges.admit(grant(501, 7, 6), 7, PROOF_LIFETIME),
            Err(GrantRefusal::Unchallenged(ProofOutcome::Unknown))
        );
        let mut malformed = grant(501, 7, 7);
        malformed.nonce = "not a nonce".to_owned();
        assert_eq!(
            challenges.admit(malformed, 7, at(1)),
            Err(GrantRefusal::Malformed)
        );

        // The nonce never appears in a log line.
        assert_eq!(
            format!("{:?}", grant(501, 7, 9)),
            r#"AuthGrant { account: "alice", uid: 501, connection: 7, .. }"#
        );
    }
}
