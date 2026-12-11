// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Binding a local connection to a code-signing proof (#712 R5-06, R5-09).
//!
//! A privileged service that accepts local connections cannot tell from a
//! socket's peer credentials which program holds it: the kernel can name the
//! process that last wrote, not the one that will read the answer. So it
//! issues a one-time [`IdentityNonce`] on the connection, and the program
//! proves it over a channel the kernel attributes to the sender at send time
//! (a Mach message's audit trailer on macOS). The [`IdentityProofBook`] binds
//! each nonce to the connection and account it was issued to, takes one proof
//! for it, and forgets it on first use. Pure: no clock, no randomness, no
//! operating-system call; the caller supplies all three.

/// A one-time challenge a privileged service issues to one local connection
/// (the macOS Pier's agent registration, `ServiceMessage::ProveIdentity` in
/// `arcen-session`): 128 bits from the operating system's random source, so
/// never reused; one still pending is never issued twice
/// ([`IdentityProofBook::issue`]).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct IdentityNonce([u8; 16]);

impl std::fmt::Debug for IdentityNonce {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("IdentityNonce(..)")
    }
}

impl IdentityNonce {
    /// The nonce made of `bytes`, which the caller drew from the operating
    /// system's random source.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Its bytes.
    #[must_use]
    pub const fn to_bytes(self) -> [u8; 16] {
        self.0
    }

    /// Lowercase hexadecimal, as the macOS Pier's `ProveIdentity` carries it.
    #[must_use]
    pub fn to_hex(self) -> String {
        use std::fmt::Write as _;
        self.0
            .iter()
            .fold(String::with_capacity(32), |mut text, byte| {
                let _ = write!(text, "{byte:02x}");
                text
            })
    }

    /// The nonce in `text`: exactly 32 lowercase hexadecimal digits.
    #[must_use]
    pub fn parse_hex(text: &str) -> Option<Self> {
        let digits = text.as_bytes();
        if digits.len() != 32 {
            return None;
        }
        let value = |digit: u8| match digit {
            b'0'..=b'9' => Some(digit - b'0'),
            b'a'..=b'f' => Some(digit - b'a' + 10),
            _ => None,
        };
        let mut bytes = [0_u8; 16];
        for (byte, pair) in bytes.iter_mut().zip(digits.chunks_exact(2)) {
            *byte = (value(pair[0])? << 4) | value(pair[1])?;
        }
        Some(Self(bytes))
    }
}

/// The most identity proofs pending at once; the registrations that wait
/// for them are already bounded per account.
pub const MAX_PENDING_PROOFS: usize = 256;

/// How long an issued nonce may wait for its proof.
pub const PROOF_LIFETIME: std::time::Duration = std::time::Duration::from_secs(10);

/// Why a nonce was not issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueRefusal {
    /// This nonce was issued before: a nonce is never reused.
    Reused,
    /// [`MAX_PENDING_PROOFS`] are pending.
    Full,
}

/// What a registration learns about its socket's proof
/// ([`IdentityProofBook::take`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofOutcome {
    /// A proof arrived from the socket's own account.
    Proven,
    /// No proof arrived.
    Unproven,
    /// The proof came from another account than the socket's.
    WrongAccount,
    /// More than one proof arrived for the nonce.
    Contested,
    /// The nonce was not issued to this socket.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProofState {
    Issued,
    Proven { euid: u32 },
    Contested,
}

#[derive(Debug, Clone, Copy)]
struct ProofEntry {
    socket: u64,
    socket_uid: u32,
    issued_at: std::time::Duration,
    state: ProofState,
}

/// The nonces a service issued to local connections (sockets), and the
/// proofs that came back for them. Each nonce is bound to the socket it was issued on
/// and that socket's peer account, is proven at most once, and is removed
/// when its registration reads it, whatever it says, or after
/// [`PROOF_LIFETIME`]. Pure: the caller passes its own monotonic time.
#[derive(Debug, Default)]
pub struct IdentityProofBook {
    entries: std::collections::HashMap<IdentityNonce, ProofEntry>,
}

impl IdentityProofBook {
    /// Issues `nonce` to the socket `socket` of account `socket_uid`.
    ///
    /// # Errors
    ///
    /// [`IssueRefusal`] when the nonce was issued before or too many are
    /// pending.
    pub fn issue(
        &mut self,
        nonce: IdentityNonce,
        socket: u64,
        socket_uid: u32,
        now: std::time::Duration,
    ) -> Result<(), IssueRefusal> {
        self.forget_expired(now);
        if self.entries.contains_key(&nonce) {
            return Err(IssueRefusal::Reused);
        }
        if self.entries.len() >= MAX_PENDING_PROOFS {
            return Err(IssueRefusal::Full);
        }
        self.entries.insert(
            nonce,
            ProofEntry {
                socket,
                socket_uid,
                issued_at: now,
                state: ProofState::Issued,
            },
        );
        Ok(())
    }

    /// Records a proof of `nonce` from a verified agent running as
    /// `prover_uid`. Returns whether it was the nonce's first proof; a
    /// second one marks the nonce contested.
    pub fn prove(
        &mut self,
        nonce: IdentityNonce,
        prover_uid: u32,
        now: std::time::Duration,
    ) -> bool {
        self.forget_expired(now);
        let Some(entry) = self.entries.get_mut(&nonce) else {
            return false;
        };
        match entry.state {
            ProofState::Issued => {
                entry.state = ProofState::Proven { euid: prover_uid };
                true
            }
            ProofState::Proven { .. } | ProofState::Contested => {
                entry.state = ProofState::Contested;
                false
            }
        }
    }

    /// Whether `nonce` has a proof (or a contest) to read.
    #[must_use]
    pub fn answered(&self, nonce: IdentityNonce) -> bool {
        self.entries
            .get(&nonce)
            .is_some_and(|entry| entry.state != ProofState::Issued)
    }

    /// Reads and removes `nonce`, as the registration on `socket` sees it.
    pub fn take(&mut self, nonce: IdentityNonce, socket: u64) -> ProofOutcome {
        let Some(entry) = self.entries.remove(&nonce) else {
            return ProofOutcome::Unknown;
        };
        if entry.socket != socket {
            return ProofOutcome::Unknown;
        }
        match entry.state {
            ProofState::Issued => ProofOutcome::Unproven,
            ProofState::Contested => ProofOutcome::Contested,
            ProofState::Proven { euid } if euid == entry.socket_uid => ProofOutcome::Proven,
            ProofState::Proven { .. } => ProofOutcome::WrongAccount,
        }
    }

    fn forget_expired(&mut self, now: std::time::Duration) {
        self.entries
            .retain(|_, entry| now.saturating_sub(entry.issued_at) < PROOF_LIFETIME);
    }
}

/// Why an [`AttachmentGrants`] grant was not issued or not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantRefusal {
    /// The attachment is not live, or not the account's.
    NotAttached,
    /// The nonce could not be issued.
    Issue(IssueRefusal),
    /// The proof did not admit the program: what the book read.
    Proof(ProofOutcome),
}

/// Single-use grants a service issues for the programs an agent starts on
/// behalf of one live attachment (#777: the macOS Pier's entitled
/// `hid-injector` child). The service records each attachment with the
/// account its agent runs as; an agent of that account asks for a grant
/// for it, hands the nonce to the program it starts, and that program
/// proves the nonce over a channel the kernel attributes to the sender.
/// A grant is bound to its attachment and account, taken by its first
/// proof whatever it says, refused once its attachment has ended, and
/// forgotten after [`PROOF_LIFETIME`] ([`IdentityProofBook`], keyed by
/// attachment). Pure: the caller passes its own monotonic time.
#[derive(Debug, Default)]
pub struct AttachmentGrants {
    attachments: std::collections::HashMap<u64, u32>,
    proofs: IdentityProofBook,
}

impl AttachmentGrants {
    /// Records the live attachment `attachment`, served by an agent of
    /// account `uid`.
    pub fn attach(&mut self, attachment: u64, uid: u32) {
        self.attachments.insert(attachment, uid);
    }

    /// Forgets `attachment`: no grant for it is issued or accepted again.
    pub fn detach(&mut self, attachment: u64) {
        self.attachments.remove(&attachment);
    }

    fn attached_to(&self, attachment: u64, uid: u32) -> bool {
        self.attachments.get(&attachment) == Some(&uid)
    }

    /// Issues `nonce` for a program the agent of account `uid` starts for
    /// `attachment`.
    ///
    /// # Errors
    ///
    /// [`GrantRefusal::NotAttached`] when `attachment` is not live or not
    /// `uid`'s; [`GrantRefusal::Issue`] when the nonce cannot be issued.
    pub fn issue(
        &mut self,
        nonce: IdentityNonce,
        attachment: u64,
        uid: u32,
        now: std::time::Duration,
    ) -> Result<(), GrantRefusal> {
        if !self.attached_to(attachment, uid) {
            return Err(GrantRefusal::NotAttached);
        }
        self.proofs
            .issue(nonce, attachment, uid, now)
            .map_err(GrantRefusal::Issue)
    }

    /// Accepts the proof of `nonce` from a verified program running as
    /// `uid`, which names `attachment`. The nonce is taken whatever the
    /// answer.
    ///
    /// # Errors
    ///
    /// [`GrantRefusal::NotAttached`] when `attachment` has ended or is not
    /// `uid`'s; [`GrantRefusal::Proof`] when the nonce was not issued for
    /// `attachment` and `uid`, or was used before.
    pub fn redeem(
        &mut self,
        nonce: IdentityNonce,
        attachment: u64,
        uid: u32,
        now: std::time::Duration,
    ) -> Result<(), GrantRefusal> {
        let live = self.attached_to(attachment, uid);
        self.proofs.prove(nonce, uid, now);
        let outcome = self.proofs.take(nonce, attachment);
        if !live {
            return Err(GrantRefusal::NotAttached);
        }
        match outcome {
            ProofOutcome::Proven => Ok(()),
            other => Err(GrantRefusal::Proof(other)),
        }
    }
}

/// A grant an agent hands a program it starts for one attachment
/// ([`AttachmentGrants`]). It travels on the program's standard input,
/// ahead of anything else ([`Self::preamble`]): never in its arguments or
/// environment, which other processes of the account can read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AttachmentGrant {
    /// The single-use nonce the service issued.
    pub nonce: IdentityNonce,
    /// The attachment it was issued for.
    pub attachment: u64,
}

impl std::fmt::Debug for AttachmentGrant {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AttachmentGrant")
            .field("attachment", &self.attachment)
            .finish_non_exhaustive()
    }
}

/// Bytes of an [`AttachmentGrant::preamble`].
pub const GRANT_PREAMBLE_LEN: usize = 25;

/// A preamble that is not one [`AttachmentGrant::preamble`] writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MalformedGrant;

impl std::fmt::Display for MalformedGrant {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the attachment grant is out of contract")
    }
}

impl std::error::Error for MalformedGrant {}

impl AttachmentGrant {
    /// The preamble carrying `grant`, or its absence: a presence byte (0 or
    /// 1), the 16-byte nonce and the attachment, little-endian; all zero
    /// after a 0.
    #[must_use]
    pub fn preamble(grant: Option<Self>) -> [u8; GRANT_PREAMBLE_LEN] {
        let mut preamble = [0_u8; GRANT_PREAMBLE_LEN];
        if let Some(grant) = grant {
            preamble[0] = 1;
            preamble[1..17].copy_from_slice(&grant.nonce.to_bytes());
            preamble[17..].copy_from_slice(&grant.attachment.to_le_bytes());
        }
        preamble
    }

    /// The grant, or its absence, that `preamble` carries.
    ///
    /// # Errors
    ///
    /// [`MalformedGrant`] for anything [`Self::preamble`] does not write.
    pub fn from_preamble(
        preamble: &[u8; GRANT_PREAMBLE_LEN],
    ) -> Result<Option<Self>, MalformedGrant> {
        match preamble[0] {
            0 if preamble[1..].iter().all(|byte| *byte == 0) => Ok(None),
            1 => {
                let mut nonce = [0_u8; 16];
                nonce.copy_from_slice(&preamble[1..17]);
                let mut attachment = [0_u8; 8];
                attachment.copy_from_slice(&preamble[17..]);
                Ok(Some(Self {
                    nonce: IdentityNonce::from_bytes(nonce),
                    attachment: u64::from_le_bytes(attachment),
                }))
            }
            _ => Err(MalformedGrant),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nonce(byte: u8) -> IdentityNonce {
        IdentityNonce::from_bytes([byte; 16])
    }

    const fn at(seconds: u64) -> std::time::Duration {
        std::time::Duration::from_secs(seconds)
    }

    /// A proof admits only the socket its nonce was issued to, from that
    /// socket's own account, once; the nonce goes on first use whatever it
    /// says, and a second proof contests it (#712 R5-06).
    #[test]
    fn an_identity_proof_admits_only_its_own_socket_and_account_once() {
        let mut book = IdentityProofBook::default();
        book.issue(nonce(1), 10, 501, at(0)).expect("issued");
        assert_eq!(
            book.issue(nonce(1), 11, 501, at(0)),
            Err(IssueRefusal::Reused)
        );
        assert!(!book.answered(nonce(1)));
        assert!(book.prove(nonce(1), 501, at(1)));
        assert!(book.answered(nonce(1)));
        // Another socket cannot read it, and its read takes it away.
        assert_eq!(book.take(nonce(1), 11), ProofOutcome::Unknown);
        assert_eq!(book.take(nonce(1), 10), ProofOutcome::Unknown);

        book.issue(nonce(2), 10, 501, at(0)).expect("issued");
        assert!(book.prove(nonce(2), 502, at(1)));
        assert_eq!(book.take(nonce(2), 10), ProofOutcome::WrongAccount);

        book.issue(nonce(3), 10, 501, at(0)).expect("issued");
        assert!(book.prove(nonce(3), 501, at(1)));
        assert!(!book.prove(nonce(3), 501, at(1)));
        assert_eq!(book.take(nonce(3), 10), ProofOutcome::Contested);

        book.issue(nonce(4), 10, 501, at(0)).expect("issued");
        assert_eq!(book.take(nonce(4), 10), ProofOutcome::Unproven);
        assert!(!book.prove(nonce(4), 501, at(1)), "a used nonce is gone");

        book.issue(nonce(5), 10, 501, at(0)).expect("issued");
        assert!(book.prove(nonce(5), 501, at(1)));
        assert_eq!(book.take(nonce(5), 10), ProofOutcome::Proven);
        assert_eq!(book.take(nonce(5), 10), ProofOutcome::Unknown);

        // An unanswered nonce expires, and a proof that never was issued
        // records nothing.
        book.issue(nonce(6), 10, 501, at(0)).expect("issued");
        assert!(!book.prove(nonce(6), 501, PROOF_LIFETIME));
        assert!(!book.prove(nonce(7), 501, at(0)));
    }

    #[test]
    fn pending_proofs_are_bounded() {
        let mut book = IdentityProofBook::default();
        for index in 0..MAX_PENDING_PROOFS {
            let mut bytes = [0_u8; 16];
            bytes[..8].copy_from_slice(&(index as u64).to_le_bytes());
            book.issue(IdentityNonce::from_bytes(bytes), 1, 501, at(0))
                .expect("issued");
        }
        assert_eq!(
            book.issue(nonce(0xff), 1, 501, at(0)),
            Err(IssueRefusal::Full)
        );
        // Expired ones make room.
        assert_eq!(book.issue(nonce(0xff), 1, 501, PROOF_LIFETIME), Ok(()));
    }

    /// A grant admits one program, of its own attachment's account, once,
    /// and only while that attachment is live (#777).
    #[test]
    fn an_attachment_grant_admits_one_program_of_its_attachment_and_account_once() {
        let mut grants = AttachmentGrants::default();
        // Nothing is issued for an attachment that is not live, or not the
        // asking account's.
        assert_eq!(
            grants.issue(nonce(1), 7, 501, at(0)),
            Err(GrantRefusal::NotAttached)
        );
        grants.attach(7, 501);
        grants.attach(8, 502);
        assert_eq!(
            grants.issue(nonce(1), 7, 502, at(0)),
            Err(GrantRefusal::NotAttached)
        );

        // Proven once; a replay is refused.
        grants.issue(nonce(1), 7, 501, at(0)).expect("issued");
        assert_eq!(grants.redeem(nonce(1), 7, 501, at(1)), Ok(()));
        assert_eq!(
            grants.redeem(nonce(1), 7, 501, at(1)),
            Err(GrantRefusal::Proof(ProofOutcome::Unknown))
        );

        // Another account's program, or another attachment named, is
        // refused, and the nonce is gone after it.
        grants.issue(nonce(2), 7, 501, at(0)).expect("issued");
        assert_eq!(
            grants.redeem(nonce(2), 8, 502, at(1)),
            Err(GrantRefusal::Proof(ProofOutcome::Unknown))
        );
        assert_eq!(
            grants.redeem(nonce(2), 7, 501, at(1)),
            Err(GrantRefusal::Proof(ProofOutcome::Unknown))
        );
        grants.issue(nonce(3), 7, 501, at(0)).expect("issued");
        assert_eq!(
            grants.redeem(nonce(3), 7, 502, at(1)),
            Err(GrantRefusal::NotAttached)
        );
        assert_eq!(
            grants.redeem(nonce(3), 7, 501, at(1)),
            Err(GrantRefusal::Proof(ProofOutcome::Unknown))
        );

        // A grant whose attachment ended is refused; one never issued, or
        // expired, admits nothing.
        grants.issue(nonce(4), 7, 501, at(0)).expect("issued");
        grants.detach(7);
        assert_eq!(
            grants.redeem(nonce(4), 7, 501, at(1)),
            Err(GrantRefusal::NotAttached)
        );
        assert_eq!(
            grants.issue(nonce(5), 7, 501, at(1)),
            Err(GrantRefusal::NotAttached)
        );
        assert_eq!(
            grants.redeem(nonce(6), 8, 502, at(1)),
            Err(GrantRefusal::Proof(ProofOutcome::Unknown))
        );
        grants.issue(nonce(7), 8, 502, at(0)).expect("issued");
        assert_eq!(
            grants.redeem(nonce(7), 8, 502, PROOF_LIFETIME),
            Err(GrantRefusal::Proof(ProofOutcome::Unknown))
        );
    }

    #[test]
    fn a_grant_travels_as_its_preamble_and_nothing_else_reads_as_one() {
        let grant = AttachmentGrant {
            nonce: nonce(9),
            attachment: 0x0102_0304_0506_0708,
        };
        for sent in [Some(grant), None] {
            assert_eq!(
                AttachmentGrant::from_preamble(&AttachmentGrant::preamble(sent)),
                Ok(sent)
            );
        }
        let mut stray = [0_u8; GRANT_PREAMBLE_LEN];
        stray[3] = 1;
        assert_eq!(AttachmentGrant::from_preamble(&stray), Err(MalformedGrant));
        stray[0] = 2;
        assert_eq!(AttachmentGrant::from_preamble(&stray), Err(MalformedGrant));
        assert_eq!(
            format!("{grant:?}"),
            "AttachmentGrant { attachment: 72623859790382856, .. }"
        );
    }

    #[test]
    fn a_nonce_travels_as_32_hex_digits() {
        let value =
            IdentityNonce::from_bytes([0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 0xfe, 0xff]);
        assert_eq!(value.to_hex(), "000102030405060708090a0b0c0dfeff");
        assert_eq!(IdentityNonce::parse_hex(&value.to_hex()), Some(value));
        for bad in ["", "00", &"0".repeat(31), &"G".repeat(32), &"A".repeat(32)] {
            assert_eq!(IdentityNonce::parse_hex(bad), None, "{bad}");
        }
        assert_eq!(format!("{value:?}"), "IdentityNonce(..)");
    }
}
