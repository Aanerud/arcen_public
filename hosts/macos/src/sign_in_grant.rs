// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A signed-in account's agent admits a sign-in the service checked (#712
//! R5-03, `platform.service_checks_sign_in`).
//!
//! When the service checks a Deck's password itself, the agent is relayed
//! the Deck's `auth_response` without its credential. It then issues a
//! fresh challenge for this attachment
//! ([`arcen_session::agent_relay::AgentMessage::GrantChallenge`]) and
//! admits the sign-in only with the service's
//! [`arcen_session::credential_route::AuthGrant`] answering it: for its own
//! account, on this attachment, once, within the shared lifetime on this
//! process's own monotonic clock. The bookkeeping is the shared
//! [`GrantChallenges`]; this module draws the nonce and keeps the clock.
//! The challenge travels only on the socket the agent verified as the
//! service's (`crate::relay::park`), and the relay refuses the grant's type
//! from a Deck, so only the service can answer it.

use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use arcen_session::agent_relay::IdentityNonce;
use arcen_session::credential_route::{AuthGrant, GrantChallenges, GrantRefusal};

static CHALLENGES: LazyLock<Mutex<GrantChallenges>> =
    LazyLock::new(|| Mutex::new(GrantChallenges::default()));

static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

fn now() -> Duration {
    EPOCH.elapsed()
}

fn challenges() -> MutexGuard<'static, GrantChallenges> {
    CHALLENGES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A fresh challenge for a grant on `connection`, for this agent's account
/// `own_uid`, drawn from the operating system's random source; `None` when
/// none could be drawn or too many are pending.
#[must_use]
pub fn challenge(connection: u64, own_uid: u32) -> Option<IdentityNonce> {
    let mut bytes = [0_u8; 16];
    getrandom::getrandom(&mut bytes).ok()?;
    let nonce = IdentityNonce::from_bytes(bytes);
    challenges()
        .challenge(nonce, connection, own_uid, now())
        .ok()?;
    Some(nonce)
}

/// Admits `grant`, which arrived on `connection`: the account the service
/// proved.
///
/// # Errors
///
/// Why the grant is not this agent's to use.
pub fn admit(grant: AuthGrant, connection: u64) -> Result<String, GrantRefusal> {
    challenges().admit(grant, connection, now())
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_grant_answers_only_this_agents_own_challenge_once() {
        let nonce = challenge(41, 501).expect("challenge");
        let grant = || AuthGrant::issue("alice".to_owned(), 501, 41, nonce);
        assert_eq!(admit(grant(), 41), Ok("alice".to_owned()));
        assert!(matches!(
            admit(grant(), 41),
            Err(GrantRefusal::Unchallenged(_))
        ));
        let other = challenge(42, 501).expect("challenge");
        assert_ne!(other, nonce, "every challenge is fresh");
        assert_eq!(
            admit(AuthGrant::issue("bob".to_owned(), 502, 42, other), 42),
            Err(GrantRefusal::OtherAccount)
        );
    }
}
