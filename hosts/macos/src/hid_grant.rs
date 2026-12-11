// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The `hid-injector` child, bound to an attachment the service authorised
//! (#777).
//!
//! The child is the only process that carries
//! `com.apple.developer.hid.virtual.device`, and it publishes system-wide
//! `IOHIDUserDevice`s: the keyboard and absolute pointer, a Native tablet's
//! interfaces, a forwarded device's. Its plan arrives on a pipe, so it
//! cannot tell from the plan who started it: a process of the console
//! account could start the Pier's executable itself. Nor can it trust its
//! parent's path, which a fork-then-exec defeats as in R5-06.
//!
//! So a release-signed child publishes only with a grant the service
//! issued for a live attachment:
//! 1. the service records each attachment it hands an agent, with the
//!    agent's account ([`attached`], [`detached`]);
//! 2. the agent, inside the attachment it serves ([`serving`]), asks the
//!    service over Mach for a single-use grant for the child it starts
//!    ([`for_child`]); the service issues one only to the release-signed
//!    Agent Helper, for an attachment of its own account;
//! 3. the agent writes the grant to the child's standard input, first
//!    ([`write_preamble`]): never an argument or the environment, which
//!    other processes of the account can read;
//! 4. before it creates any device, the child proves the grant over Mach
//!    ([`admit_this_child`]), after the service answered as the
//!    release-signed Pier service. The service checks, from the kernel's
//!    audit trailer, that the sender is the release-signed Pier executable
//!    of the grant's account, that the attachment is still live, and that
//!    the grant was never used (shared
//!    [`arcen_session::agent_relay::AttachmentGrants`]). Otherwise the
//!    child publishes nothing.
//!
//! What the child requires follows from its own code signature
//! ([`SelfSignature`]):
//! - **release**: it satisfies Arcen's release requirement for the Pier, so
//!   it publishes only with a proven grant, as above;
//! - **development**: its signature is readable and either names no team or
//!   a team other than Arcen's release team (unsigned, ad hoc, or a
//!   developer's own certificate), or is a valid signature of Arcen's team
//!   whose leaf is not Developer ID (Apple Development). Such a child cannot
//!   be told apart from any other program by its signature, so it publishes
//!   as before, on its other checks alone;
//! - **unverified**: anything else: its own code or signature cannot be
//!   read, it is a Developer ID signature of Arcen's team that fails the
//!   release requirement, or a signature of Arcen's team that fails
//!   validation (whose leaf then cannot be told). It publishes nothing
//!   ([`UNVERIFIED`]); a failed check never reads as a developer build.

use std::io::{Read, Write};
use std::sync::{LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use arcen_session::agent_relay::{
    AttachmentGrant, AttachmentGrants, GRANT_PREAMBLE_LEN, IdentityNonce,
};

/// Why a release-signed child started without a grant publishes nothing.
pub const NO_GRANT: &str = "this device owner was not started for an attachment the Pier service \
     authorised, so it publishes nothing";

/// Why a child whose own code signature could not be verified publishes
/// nothing.
pub const UNVERIFIED: &str = "this device owner could not verify its own code signature, so it \
     publishes nothing";

/// What a process's own code signature says, and so what it requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfSignature {
    /// Signed by Arcen for release: the grant is required.
    Release,
    /// Readable, and not a Developer ID signature of Arcen's release team:
    /// a development build.
    Development,
    /// The check itself failed: refuse.
    Unverified,
}

/// How code fared against a signing requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// Valid, and it satisfies the requirement.
    Satisfied,
    /// Valid, and it does not (`errSecCSReqFailed`).
    NotSatisfied,
    /// The check failed: the code is not valid, or the requirement could
    /// not be made.
    Failed,
}

/// The Developer ID markers of the release requirement alone: an
/// intermediate issued for Developer ID and a Developer ID Application leaf.
pub const DEVELOPER_ID_REQUIREMENT: &str = "anchor apple generic and \
     certificate 1[field.1.2.840.113635.100.6.2.6] exists and \
     certificate leaf[field.1.2.840.113635.100.6.1.13] exists";

impl SelfSignature {
    /// The rule, from the release requirement (`release`), the Developer ID
    /// markers (`developer_id`) and the signing team (`team`, `None` when
    /// unsigned or ad hoc, `Err` when it could not be read):
    /// - release when the release requirement is satisfied;
    /// - development when the team was read and is not Arcen's release
    ///   team, or is Arcen's on a valid signature whose leaf is not
    ///   Developer ID (Apple Development);
    /// - unverified otherwise: an unreadable team, a Developer ID signature
    ///   of Arcen's team that fails the release requirement, or a signature
    ///   of Arcen's team that is not valid (its leaf cannot be told).
    #[must_use]
    pub fn classify(release: Check, developer_id: Check, team: Result<Option<&str>, ()>) -> Self {
        use arcen_identity::code_identity::ARCEN_RELEASE_TEAM_ID;
        if release == Check::Satisfied {
            return Self::Release;
        }
        let Ok(team) = team else {
            return Self::Unverified;
        };
        let apple_development =
            release == Check::NotSatisfied && developer_id == Check::NotSatisfied;
        if team != Some(ARCEN_RELEASE_TEAM_ID) || apple_development {
            Self::Development
        } else {
            Self::Unverified
        }
    }
}

static GRANTS: LazyLock<Mutex<AttachmentGrants>> =
    LazyLock::new(|| Mutex::new(AttachmentGrants::default()));

static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

fn now() -> Duration {
    EPOCH.elapsed()
}

fn grants() -> MutexGuard<'static, AttachmentGrants> {
    GRANTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The service handed `attachment` to an agent running as `uid`.
pub fn attached(attachment: u64, uid: u32) {
    grants().attach(attachment, uid);
}

/// `attachment` ended: no grant for it is issued or accepted again.
pub fn detached(attachment: u64) {
    grants().detach(attachment);
}

/// A fresh grant for a child the agent of account `uid` starts for
/// `attachment`, drawn from the operating system's random source; the
/// service's Mach receiver calls it for a verified agent. `None` when the
/// attachment is not live or not `uid`'s, or no nonce could be issued.
#[must_use]
pub(crate) fn issue(attachment: u64, uid: u32) -> Option<IdentityNonce> {
    let mut bytes = [0_u8; 16];
    getrandom::getrandom(&mut bytes).ok()?;
    let nonce = IdentityNonce::from_bytes(bytes);
    grants().issue(nonce, attachment, uid, now()).ok()?;
    Some(nonce)
}

/// Whether a verified child running as `uid` proved `nonce` for
/// `attachment`; the service's Mach receiver calls it. The grant is used
/// up whatever the answer.
#[must_use]
pub(crate) fn redeem(nonce: IdentityNonce, attachment: u64, uid: u32) -> bool {
    grants().redeem(nonce, attachment, uid, now()).is_ok()
}

/// A grant the agent hands the child it starts (shared
/// [`AttachmentGrant`]).
pub type ChildGrant = AttachmentGrant;

/// Writes the child's grant, or its absence, ahead of its plan.
///
/// # Errors
///
/// The write error when the child has gone.
pub fn write_preamble(output: &mut impl Write, grant: Option<ChildGrant>) -> std::io::Result<()> {
    output.write_all(&AttachmentGrant::preamble(grant))?;
    output.flush()
}

/// Reads the grant [`write_preamble`] wrote.
///
/// # Errors
///
/// Why the preamble is out of contract.
pub fn read_preamble(input: &mut impl Read) -> Result<Option<ChildGrant>, String> {
    let mut preamble = [0_u8; GRANT_PREAMBLE_LEN];
    input
        .read_exact(&mut preamble)
        .map_err(|_| "the session closed before it said who started this device owner")?;
    AttachmentGrant::from_preamble(&preamble).map_err(|refusal| refusal.to_string())
}

tokio::task_local! {
    static ATTACHMENT: u64;
}

/// Runs `future`, an agent's service of the relayed attachment
/// `attachment`: a child started inside it is given a grant for that
/// attachment ([`for_child`]).
pub async fn serving<F: std::future::Future>(attachment: u64, future: F) -> F::Output {
    ATTACHMENT.scope(attachment, future).await
}

fn agent_signature() -> SelfSignature {
    static SIGNATURE: OnceLock<SelfSignature> = OnceLock::new();
    *SIGNATURE.get_or_init(crate::microphone_input::self_signature_agent)
}

/// The grant for a child this agent starts now, from inside the attachment
/// it serves ([`serving`]): asked of the service over Mach, so it blocks
/// for at most two short Mach deadlines. `None` outside an attachment, in
/// a development build of the Agent Helper (whose child requires none), or
/// when the service issued none, which the child then refuses visibly. An
/// agent whose own signature could not be verified still asks: the service
/// decides from the kernel's audit trailer.
#[must_use]
pub fn for_child() -> Option<ChildGrant> {
    let attachment = ATTACHMENT.try_with(|attachment| *attachment).ok()?;
    if agent_signature() == SelfSignature::Development {
        return None;
    }
    match crate::microphone_input::request_hid_grant(attachment) {
        Ok(nonce) => Some(ChildGrant { nonce, attachment }),
        Err(reason) => {
            tracing::warn!(
                target: arcen_telemetry::names::target::HID,
                attachment,
                %reason,
                "no device grant from the Pier service; the device owner will publish nothing"
            );
            None
        }
    }
}

/// Whether a child given `grant` may publish: always for a development
/// build; never when its own `signature` could not be verified; for a
/// release build only once `prove` accepted the grant. A release child
/// without one publishes nothing.
///
/// # Errors
///
/// Why not, in words a Deck shows its user.
pub fn admit_child(
    grant: Option<ChildGrant>,
    signature: SelfSignature,
    prove: impl FnOnce(IdentityNonce, u64) -> Result<(), String>,
) -> Result<(), String> {
    match signature {
        SelfSignature::Development => return Ok(()),
        SelfSignature::Unverified => return Err(UNVERIFIED.to_owned()),
        SelfSignature::Release => {}
    }
    let grant = grant.ok_or_else(|| NO_GRANT.to_owned())?;
    prove(grant.nonce, grant.attachment)
        .map_err(|reason| format!("the Pier service did not authorise this device owner: {reason}"))
}

/// [`admit_child`] for this process, from its own code signature; a proof
/// is made to the Pier service over Mach.
///
/// # Errors
///
/// As [`admit_child`].
pub fn admit_this_child(grant: Option<ChildGrant>) -> Result<(), String> {
    admit_child(
        grant,
        crate::microphone_input::self_signature(),
        crate::microphone_input::prove_hid_grant,
    )
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    /// A fake hub: the service's shared grant book and its checks, with
    /// the prover's account as the kernel would name it.
    struct Hub {
        grants: AttachmentGrants,
    }

    impl Hub {
        fn issue(&mut self, attachment: u64, uid: u32, byte: u8) -> Option<ChildGrant> {
            let nonce = IdentityNonce::from_bytes([byte; 16]);
            self.grants
                .issue(nonce, attachment, uid, Duration::ZERO)
                .ok()?;
            Some(ChildGrant { nonce, attachment })
        }

        fn prover(
            &mut self,
            uid: u32,
        ) -> impl FnOnce(IdentityNonce, u64) -> Result<(), String> + '_ {
            move |nonce, attachment| {
                self.grants
                    .redeem(nonce, attachment, uid, Duration::ZERO)
                    .map_err(|refusal| format!("{refusal:?}"))
            }
        }
    }

    /// A release-signed child publishes only with a grant the service
    /// issued for a live attachment of its own account, once (#777).
    #[test]
    fn a_child_publishes_only_with_an_unused_grant_of_its_attachment_and_account() {
        let mut hub = Hub {
            grants: AttachmentGrants::default(),
        };
        hub.grants.attach(7, 501);
        hub.grants.attach(8, 501);

        // Started without a grant: nothing is proven, nothing published.
        let mut asked = false;
        assert_eq!(
            admit_child(None, SelfSignature::Release, |_, _| {
                asked = true;
                Ok(())
            }),
            Err(NO_GRANT.to_owned())
        );
        assert!(!asked);
        // No grant for an attachment that is not the asking account's.
        assert_eq!(hub.issue(7, 502, 1), None);

        let grant = hub.issue(7, 501, 1).expect("issued");
        assert_eq!(
            admit_child(Some(grant), SelfSignature::Release, hub.prover(501)),
            Ok(())
        );
        assert!(
            admit_child(Some(grant), SelfSignature::Release, hub.prover(501)).is_err(),
            "a replayed grant is refused"
        );

        let grant = hub.issue(7, 501, 2).expect("issued");
        assert!(
            admit_child(Some(grant), SelfSignature::Release, hub.prover(502)).is_err(),
            "another account's child is refused"
        );
        let grant = hub.issue(7, 501, 3).expect("issued");
        let other = ChildGrant {
            attachment: 8,
            ..grant
        };
        assert!(
            admit_child(Some(other), SelfSignature::Release, hub.prover(501)).is_err(),
            "a grant named for another attachment of the account is refused"
        );

        // A developer build publishes on its other checks alone.
        assert_eq!(
            admit_child(None, SelfSignature::Development, |_, _| Err(String::new())),
            Ok(())
        );
    }

    /// A child whose own signature check failed publishes nothing, with or
    /// without a grant, and never reads as a developer build; a valid
    /// Apple Development signature of Arcen's team (`--dev-sign`) is a
    /// developer build (night review N-01, R-01).
    #[test]
    fn a_failed_signature_check_publishes_nothing() {
        use Check::{Failed, NotSatisfied, Satisfied};
        use SelfSignature::{Development, Release, Unverified};
        let arcen = Some(arcen_identity::code_identity::ARCEN_RELEASE_TEAM_ID);
        let cases = [
            // Developer ID, Arcen's team, this identifier: the release build.
            (Satisfied, Satisfied, Ok(arcen), Release),
            // Unsigned or ad hoc (cargo's linker signature).
            (Failed, Failed, Ok(None), Development),
            (NotSatisfied, NotSatisfied, Ok(None), Development),
            // A developer's own certificate, valid or not.
            (
                NotSatisfied,
                NotSatisfied,
                Ok(Some("ABCDE12345")),
                Development,
            ),
            (NotSatisfied, Satisfied, Ok(Some("ABCDE12345")), Development),
            (Failed, Failed, Ok(Some("ABCDE12345")), Development),
            // Arcen's team, Apple Development leaf (`--dev-sign`).
            (NotSatisfied, NotSatisfied, Ok(arcen), Development),
            // Arcen's team, Developer ID, failing the release requirement.
            (NotSatisfied, Satisfied, Ok(arcen), Unverified),
            // Arcen's team on a signature that is not valid.
            (Failed, Failed, Ok(arcen), Unverified),
            // The Developer ID check itself failed on Arcen's team.
            (NotSatisfied, Failed, Ok(arcen), Unverified),
            // The team could not be read.
            (NotSatisfied, NotSatisfied, Err(()), Unverified),
            (Failed, Failed, Err(()), Unverified),
        ];
        for (release, developer_id, team, expected) in cases {
            assert_eq!(
                SelfSignature::classify(release, developer_id, team),
                expected,
                "{release:?} {developer_id:?} {team:?}"
            );
        }

        let grant = ChildGrant {
            nonce: IdentityNonce::from_bytes([4; 16]),
            attachment: 7,
        };
        for grant in [None, Some(grant)] {
            let mut asked = false;
            assert_eq!(
                admit_child(grant, SelfSignature::Unverified, |_, _| {
                    asked = true;
                    Ok(())
                }),
                Err(UNVERIFIED.to_owned())
            );
            assert!(!asked);
        }
    }

    #[test]
    fn the_grant_travels_ahead_of_the_plan() {
        let grant = ChildGrant {
            nonce: IdentityNonce::from_bytes([9; 16]),
            attachment: 7,
        };
        let mut bytes = Vec::new();
        write_preamble(&mut bytes, Some(grant)).expect("written");
        bytes.extend_from_slice(b"plan");
        let mut input = bytes.as_slice();
        assert_eq!(read_preamble(&mut input), Ok(Some(grant)));
        assert_eq!(input, b"plan");
        assert!(read_preamble(&mut [1_u8; 3].as_slice()).is_err());
    }
}
