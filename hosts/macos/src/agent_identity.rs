// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! An agent's identity, proven to the service over Mach (#712 R5-06).
//!
//! A Unix socket's peer credentials do not name who connected.
//! `LOCAL_PEERTOKEN` reads the socket's `last_pid` and returns that
//! process's audit token at the time of the query (xnu
//! `bsd/kern/uipc_usrreq.c`, `uipc_ctloutput`, `LOCAL_PEERTOKEN`;
//! `last_pid` is set by `so_update_last_owner_locked` in
//! `bsd/kern/uipc_socket.c` whenever a process uses the socket). A process
//! that connects, forks a child that keeps the socket, and then executes
//! the signed Agent Helper passes any check made through the socket, while
//! the child holds the connection.
//!
//! So when the service requires release-signed agents, it gives each
//! registering socket a fresh nonce
//! ([`arcen_session::agent_relay::ServiceMessage::ProveIdentity`]). The
//! agent sends the nonce back in a Mach message, whose audit trailer the
//! kernel fills in for the sending process at send time; the service's Mach
//! receiver checks that sender against the Agent Helper's release signing
//! requirement and records the proof in the shared
//! [`IdentityProofBook`], bound to the socket and its account. The Agent
//! Helper proves only nonces read on sockets it opened itself, and first
//! requires the Mach service to answer as the release-signed Pier service,
//! so a name shadowed in its session's bootstrap is never given a nonce.

use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use arcen_session::agent_relay::{IdentityNonce, IdentityProofBook, ProofOutcome};

static BOOK: LazyLock<Mutex<IdentityProofBook>> =
    LazyLock::new(|| Mutex::new(IdentityProofBook::default()));

static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

/// How often a registration looks for its proof.
const PROOF_POLL: Duration = Duration::from_millis(20);

fn now() -> Duration {
    EPOCH.elapsed()
}

fn book() -> std::sync::MutexGuard<'static, IdentityProofBook> {
    BOOK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A fresh nonce for the registering socket `socket` of account `uid`,
/// drawn from the operating system's random source; `None` when none could
/// be drawn or too many proofs are pending.
#[must_use]
pub fn issue(socket: u64, uid: u32) -> Option<IdentityNonce> {
    let mut bytes = [0_u8; 16];
    getrandom::getrandom(&mut bytes).ok()?;
    let nonce = IdentityNonce::from_bytes(bytes);
    book().issue(nonce, socket, uid, now()).ok()?;
    Some(nonce)
}

/// Records a proof of `nonce` by a verified agent running as `euid`; the
/// service's Mach receiver calls it. Returns whether it was recorded.
#[must_use]
pub fn record_proof(nonce: IdentityNonce, euid: u32) -> bool {
    book().prove(nonce, euid, now())
}

/// Waits until `nonce`'s proof arrives or `deadline` passes, then reads and
/// removes it as the registration on `socket` sees it.
pub async fn await_proof(
    nonce: IdentityNonce,
    socket: u64,
    deadline: tokio::time::Instant,
) -> ProofOutcome {
    while !book().answered(nonce) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(PROOF_POLL).await;
    }
    book().take(nonce, socket)
}

/// Proves this agent to the service with `nonce`, off the async runtime:
/// the Mach exchange blocks for at most two short deadlines.
///
/// # Errors
///
/// Why the proof was not made.
pub async fn prove(nonce: IdentityNonce) -> Result<(), String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("arcen-agent-identity".to_owned())
        .spawn(move || {
            let _ = sender.send(crate::microphone_input::prove_agent_identity(nonce));
        })
        .map_err(|error| format!("identity proof thread: {error}"))?;
    receiver
        .await
        .map_err(|_| "the identity proof thread ended".to_owned())?
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    /// A registration reads its own socket's proof once, and waits no
    /// longer than its deadline when none comes.
    #[tokio::test]
    async fn a_registration_reads_its_own_proof_once_and_waits_no_longer_than_its_deadline() {
        let nonce = issue(1_001, 501).expect("issued");
        assert!(record_proof(nonce, 501));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        assert_eq!(
            await_proof(nonce, 1_001, deadline).await,
            ProofOutcome::Proven
        );
        assert_eq!(
            await_proof(nonce, 1_001, deadline).await,
            ProofOutcome::Unknown
        );
        assert!(!record_proof(nonce, 501), "a used nonce takes no proof");

        let unproven = issue(1_002, 501).expect("issued");
        let started = tokio::time::Instant::now();
        let outcome = await_proof(unproven, 1_002, started + Duration::from_millis(100)).await;
        assert_eq!(outcome, ProofOutcome::Unproven);
        assert!(started.elapsed() < Duration::from_secs(1));

        let other = issue(1_003, 501).expect("issued");
        assert_ne!(other, unproven, "every nonce is fresh");
        assert!(record_proof(other, 502));
        assert_eq!(
            await_proof(other, 1_003, tokio::time::Instant::now()).await,
            ProofOutcome::WrongAccount
        );
    }
}
