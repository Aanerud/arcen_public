// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Who a local peer is, as the kernel and code signing say (#712 R5-06,
//! R5-09): the portable half.
//!
//! A product that binds a local connection to a program reads two things
//! from the operating system: the audit token the kernel recorded for a
//! message's sender, and whether that sender's code satisfies a signing
//! requirement. Both reads are FFI and stay in the product. What they are
//! checked against is portable and lives here: the requirement text a
//! release-signed Arcen program must satisfy ([`release_requirement`]), and
//! the fields of an audit token ([`AuditToken`]), read from its words as
//! XNU lays them out (`bsm/libbsm.h` `audit_token_to_*`), and the rule a
//! component that reads a client's Authenticode publisher applies to it
//! ([`signed_client`]).

/// The Apple Developer team that signs Arcen's release builds.
pub const ARCEN_RELEASE_TEAM_ID: &str = "NWR7ZH8L7U";

/// The code-signing requirement a program signed by Arcen for release
/// satisfies: its signing identifier, Apple's anchor, the team, and the
/// Developer ID certificate markers (an intermediate issued for Developer
/// ID and a Developer ID Application leaf). `None` when `identifier` or
/// `team` holds anything but ASCII letters, digits, `.` and `-`, so the text
/// cannot be steered.
#[must_use]
pub fn release_requirement(identifier: &str, team: &str) -> Option<String> {
    let plain = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
    };
    (plain(identifier) && plain(team)).then(|| {
        format!(
            "identifier \"{identifier}\" and anchor apple generic and \
             certificate leaf[subject.OU] = \"{team}\" and \
             certificate 1[field.1.2.840.113635.100.6.2.6] exists and \
             certificate leaf[field.1.2.840.113635.100.6.1.13] exists"
        )
    })
}

/// A kernel audit token: the identity XNU records for a message's sender
/// at send time. Eight 32-bit words: audit user, effective user, effective
/// group, real user, real group, process id, audit session, process id
/// version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditToken([u32; 8]);

impl AuditToken {
    /// The token whose words are `words`, as a Mach trailer carries them.
    #[must_use]
    pub const fn from_words(words: [u32; 8]) -> Self {
        Self(words)
    }

    /// Its words.
    #[must_use]
    pub const fn words(self) -> [u32; 8] {
        self.0
    }

    /// The audit user id.
    #[must_use]
    pub const fn auid(self) -> u32 {
        self.0[0]
    }

    /// The effective user id.
    #[must_use]
    pub const fn euid(self) -> u32 {
        self.0[1]
    }

    /// The effective group id.
    #[must_use]
    pub const fn egid(self) -> u32 {
        self.0[2]
    }

    /// The real user id.
    #[must_use]
    pub const fn ruid(self) -> u32 {
        self.0[3]
    }

    /// The real group id.
    #[must_use]
    pub const fn rgid(self) -> u32 {
        self.0[4]
    }

    /// The process id.
    #[must_use]
    pub const fn pid(self) -> u32 {
        self.0[5]
    }

    /// The audit session id.
    #[must_use]
    pub const fn asid(self) -> u32 {
        self.0[6]
    }

    /// The process id version: tells one process from a later one that
    /// reused its pid.
    #[must_use]
    pub const fn pid_version(self) -> u32 {
        self.0[7]
    }

    /// Whether `other` names the same process: the same pid and pid
    /// version.
    #[must_use]
    pub const fn same_process(self, other: Self) -> bool {
        self.pid() == other.pid() && self.pid_version() == other.pid_version()
    }
}

/// What a privileged component makes of the program that connected to it,
/// from the publishers code signing reports (#791, the Windows mirror of
/// R5-09).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignedClient {
    /// The component is not itself release-signed (a developer build): it
    /// cannot tell a release Deck from another program, so it serves on
    /// the user check alone, as before.
    NotRequired,
    /// The client is signed by the component's own publisher.
    Proven,
    /// The component is release-signed and the client is not signed by its
    /// publisher (unsigned, signed by someone else, or unverifiable).
    Refused,
}

/// The rule: a component signed by `component` serves only a client whose
/// valid signature names the same publisher; an unsigned component
/// (`None`) serves on the user check alone. Each publisher is the
/// verified leaf certificate's full subject, compared exactly. An empty
/// publisher matches nothing: a signed component with one refuses every
/// client rather than serve less safely.
#[must_use]
pub fn signed_client(component: Option<&str>, client: Option<&str>) -> SignedClient {
    match (component, client) {
        (None, _) => SignedClient::NotRequired,
        (Some(component), Some(client)) if !component.is_empty() && component == client => {
            SignedClient::Proven
        }
        (Some(_), _) => SignedClient::Refused,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_release_requirement_names_the_program_the_team_and_developer_id() {
        assert_eq!(
            release_requirement("pier.arcen.tech", ARCEN_RELEASE_TEAM_ID).as_deref(),
            Some(
                "identifier \"pier.arcen.tech\" and anchor apple generic and \
                 certificate leaf[subject.OU] = \"NWR7ZH8L7U\" and \
                 certificate 1[field.1.2.840.113635.100.6.2.6] exists and \
                 certificate leaf[field.1.2.840.113635.100.6.1.13] exists"
            )
        );
        // Nothing that could close the quotes or add a clause.
        for steered in [
            "",
            "a\" or anchor apple",
            "a b",
            "a/b",
            "a\nb",
            "deck.arcen.tech\0",
        ] {
            assert_eq!(
                release_requirement(steered, ARCEN_RELEASE_TEAM_ID),
                None,
                "{steered:?}"
            );
            assert_eq!(
                release_requirement("deck.arcen.tech", steered),
                None,
                "{steered:?}"
            );
        }
    }

    #[test]
    fn an_audit_token_reads_its_fields_where_xnu_puts_them() {
        let token = AuditToken::from_words([500, 501, 20, 502, 21, 4242, 100_007, 3]);
        assert_eq!(
            (
                token.auid(),
                token.euid(),
                token.egid(),
                token.ruid(),
                token.rgid(),
                token.pid(),
                token.asid(),
                token.pid_version()
            ),
            (500, 501, 20, 502, 21, 4242, 100_007, 3)
        );
        let reused = AuditToken::from_words([500, 501, 20, 502, 21, 4242, 100_007, 4]);
        assert!(token.same_process(token));
        assert!(
            !token.same_process(reused),
            "a reused pid is another process"
        );
        assert_eq!(AuditToken::from_words(token.words()), token);
    }

    #[test]
    fn a_signed_component_serves_only_a_client_of_its_own_publisher() {
        let arcen = "CN=Example Publisher AS, O=Example Publisher AS, C=NO";
        assert_eq!(signed_client(None, None), SignedClient::NotRequired);
        assert_eq!(signed_client(None, Some(arcen)), SignedClient::NotRequired);
        assert_eq!(
            signed_client(Some(arcen), Some(arcen)),
            SignedClient::Proven
        );
        assert_eq!(signed_client(Some(arcen), None), SignedClient::Refused);
        for other in [
            "CN=Someone Else, O=Someone Else, C=NO",
            "cn=example publisher as, o=example publisher as, c=no",
            "CN=Example Publisher AS, O=Example Publisher AS",
            "",
        ] {
            assert_eq!(
                signed_client(Some(arcen), Some(other)),
                SignedClient::Refused,
                "{other:?}"
            );
        }
        assert_eq!(signed_client(Some(""), Some("")), SignedClient::Refused);
    }
}
