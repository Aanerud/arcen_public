// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! What a failed credential check tells the Deck, the same on every Pier.
//!
//! A Pier checks a password against the machine's own sign-in service: PAM
//! (often `sssd` or `pam_krb5` in front of a directory), `LogonUserW`, Open
//! Directory. Only that service refusing the credential or the account may
//! read as a wrong password. A service that did not answer in time, or
//! answered that it could not check (the directory is unreachable, a module
//! failed), has learned nothing about the password, and a Deck that says
//! "wrong password" then sends the user to retype a right one, which can lock
//! a directory account out and sends support the wrong way (#562).
//!
//! Each Pier names its verifier's result in the vocabulary here
//! ([`PamStatus`], a Win32 error) and asks for a [`CheckFailure`]; a
//! [`CheckFailure::Unavailable`] is answered with
//! [`SIGN_IN_SERVICE_UNAVAILABLE`] and is not counted by the sign-in
//! throttle. A refusal keeps each Pier's own wrong-password words, which
//! every Deck already reads as one.
//!
//! The answer never says whether an account exists: an unknown account is a
//! refusal like a wrong password. Only results that by definition mean the
//! service could not consult its account data are unavailable. A host whose
//! directory is unreachable may still check an account it has cached, so in
//! that state a cached account can be refused while another gets the
//! unavailable answer; the time the check takes already shows the same
//! difference.

use crate::auth_throttle::AttemptOutcome;

/// What a Deck is told when the host's sign-in service could not check the
/// password: it did not answer in time, or it answered that it could not.
/// Every Deck that knows these words says so in its own; an older Deck shows
/// them under Details as the host's reason.
pub const SIGN_IN_SERVICE_UNAVAILABLE: &str = "The host could not check the password: its \
     sign-in service did not answer. The password may be right; try again in a minute or ask \
     the host's administrator.";

/// The words [`SIGN_IN_SERVICE_UNAVAILABLE`] starts with, lowercased, by
/// which a Deck recognises it.
pub const SIGN_IN_SERVICE_UNAVAILABLE_PREFIX: &str = "the host could not check the password";

/// Why a credential check did not prove the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckFailure {
    /// The sign-in service refused the credential or the account (a wrong
    /// password, an unknown account, too many tries). Told as a wrong
    /// password.
    Refused,
    /// The sign-in service could not check the credential, or did not answer
    /// in time. Told as [`SIGN_IN_SERVICE_UNAVAILABLE`].
    Unavailable,
}

impl CheckFailure {
    /// What the sign-in throttle learns: only a refusal is a failed guess.
    #[must_use]
    pub const fn throttle_outcome(self) -> AttemptOutcome {
        match self {
            Self::Refused => AttemptOutcome::Refused,
            Self::Unavailable => AttemptOutcome::Undecided,
        }
    }

    /// What the Deck is told: `refused`, the Pier's own wrong-password
    /// words, or [`SIGN_IN_SERVICE_UNAVAILABLE`].
    #[must_use]
    pub const fn deck_reason(self, refused: &'static str) -> &'static str {
        match self {
            Self::Refused => refused,
            Self::Unavailable => SIGN_IN_SERVICE_UNAVAILABLE,
        }
    }
}

/// A PAM result by its name (X/Open SSO), whichever implementation's numbers
/// the host has: Linux-PAM and Open PAM number them differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PamStatus {
    /// `PAM_AUTH_ERR`: the credential is wrong.
    AuthErr,
    /// `PAM_USER_UNKNOWN`.
    UserUnknown,
    /// `PAM_MAXTRIES`.
    MaxTries,
    /// `PAM_CRED_INSUFFICIENT`.
    CredInsufficient,
    /// `PAM_PERM_DENIED`.
    PermDenied,
    /// `PAM_AUTHINFO_UNAVAIL`: the module could not reach its account data
    /// (network or directory failure).
    AuthinfoUnavail,
    /// `PAM_SYSTEM_ERR`.
    SystemErr,
    /// `PAM_BUF_ERR`: out of memory.
    BufErr,
    /// `PAM_CONV_ERR`: the conversation with the host failed.
    ConvErr,
    /// `PAM_ABORT`: the stack aborted.
    Abort,
    /// `PAM_SERVICE_ERR`: the service's configuration failed.
    ServiceErr,
    /// `PAM_OPEN_ERR`: a module could not be loaded.
    OpenErr,
    /// `PAM_SYMBOL_ERR`: a module is missing a function.
    SymbolErr,
    /// Any other result.
    Other,
}

/// What a `pam_authenticate` that did not succeed means. A result that says
/// the stack itself or its account data failed is
/// [`CheckFailure::Unavailable`]; everything else, an unknown account and
/// any result not named here included, is [`CheckFailure::Refused`].
#[must_use]
pub const fn pam_authenticate_failure(status: PamStatus) -> CheckFailure {
    match status {
        PamStatus::AuthinfoUnavail
        | PamStatus::SystemErr
        | PamStatus::BufErr
        | PamStatus::ConvErr
        | PamStatus::Abort
        | PamStatus::ServiceErr
        | PamStatus::OpenErr
        | PamStatus::SymbolErr => CheckFailure::Unavailable,
        PamStatus::AuthErr
        | PamStatus::UserUnknown
        | PamStatus::MaxTries
        | PamStatus::CredInsufficient
        | PamStatus::PermDenied
        | PamStatus::Other => CheckFailure::Refused,
    }
}

/// One message a PAM module sends a Pier's conversation, by its style.
/// Styles 1 to 4 are numbered alike in Linux-PAM and `OpenPAM`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PamPrompt {
    /// `PAM_PROMPT_ECHO_OFF`: a hidden answer, the password.
    EchoOff,
    /// `PAM_PROMPT_ECHO_ON`: a visible answer, which a module asks for the
    /// account's name.
    EchoOn,
    /// `PAM_ERROR_MSG`: text for the user; nothing is answered.
    ErrorMsg,
    /// `PAM_TEXT_INFO`: text for the user; nothing is answered.
    TextInfo,
    /// Anything else (a binary or radio prompt): a conversation no Pier
    /// can hold.
    Other,
}

impl PamPrompt {
    /// The prompt of style `style`.
    #[must_use]
    pub const fn from_style(style: i32) -> Self {
        match style {
            1 => Self::EchoOff,
            2 => Self::EchoOn,
            3 => Self::ErrorMsg,
            4 => Self::TextInfo,
            _ => Self::Other,
        }
    }
}

/// What a Pier's PAM conversation answers a [`PamPrompt`] with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PamAnswer {
    /// The password: only to a hidden prompt.
    Password,
    /// The account's name, which is not secret.
    Username,
    /// No answer.
    Nothing,
    /// End the conversation, failed (`PAM_CONV_ERR`).
    Refuse,
}

/// The conversation every Pier holds with PAM: the password goes only to a
/// hidden prompt, never to a visible one, where a module may treat the
/// answer as text it can show or log; a visible prompt is answered with the
/// account's name; any other interaction is refused.
#[must_use]
pub const fn pam_answer(prompt: PamPrompt) -> PamAnswer {
    match prompt {
        PamPrompt::EchoOff => PamAnswer::Password,
        PamPrompt::EchoOn => PamAnswer::Username,
        PamPrompt::ErrorMsg | PamPrompt::TextInfo => PamAnswer::Nothing,
        PamPrompt::Other => PamAnswer::Refuse,
    }
}

/// What a failed `LogonUserW` means, by its Win32 error. Windows could not
/// reach or trust a domain controller, or ran out of resources:
/// [`CheckFailure::Unavailable`]. Anything else, `ERROR_LOGON_FAILURE`
/// (1326) and the account restrictions included, is
/// [`CheckFailure::Refused`].
#[must_use]
pub const fn windows_logon_failure(win32_error: u32) -> CheckFailure {
    match win32_error {
        // ERROR_NOT_ENOUGH_MEMORY, ERROR_OUTOFMEMORY
        8 | 14
        // ERROR_NO_LOGON_SERVERS
        | 1311
        // ERROR_CANT_ACCESS_DOMAIN_INFO
        | 1351
        // ERROR_TIME_SKEW: Kerberos refuses a clock this far from the DC's
        | 1398
        // ERROR_NO_SYSTEM_RESOURCES, ERROR_TIMEOUT
        | 1450 | 1460
        // RPC_S_SERVER_UNAVAILABLE, RPC_S_CALL_FAILED, RPC_S_CALL_FAILED_DNE
        | 1722 | 1726 | 1727
        // ERROR_NO_TRUST_LSA_SECRET, ERROR_NO_TRUST_SAM_ACCOUNT,
        // ERROR_TRUSTED_DOMAIN_FAILURE, ERROR_TRUSTED_RELATIONSHIP_FAILURE
        | 1786..=1789
        // ERROR_NETLOGON_NOT_STARTED
        | 1792
        // ERROR_DOMAIN_CONTROLLER_NOT_FOUND
        | 1908 => CheckFailure::Unavailable,
        _ => CheckFailure::Refused,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_password_answers_only_a_hidden_prompt() {
        let answers: Vec<PamAnswer> = (0..9)
            .map(|style| pam_answer(PamPrompt::from_style(style)))
            .collect();
        assert_eq!(
            answers,
            [
                PamAnswer::Refuse,
                PamAnswer::Password,
                PamAnswer::Username,
                PamAnswer::Nothing,
                PamAnswer::Nothing,
                PamAnswer::Refuse,
                PamAnswer::Refuse,
                PamAnswer::Refuse,
                PamAnswer::Refuse,
            ]
        );
    }

    #[test]
    fn only_a_service_that_could_not_check_is_unavailable() {
        for refused in [
            PamStatus::AuthErr,
            PamStatus::UserUnknown,
            PamStatus::MaxTries,
            PamStatus::CredInsufficient,
            PamStatus::PermDenied,
            PamStatus::Other,
        ] {
            assert_eq!(
                pam_authenticate_failure(refused),
                CheckFailure::Refused,
                "{refused:?}"
            );
        }
        for unavailable in [
            PamStatus::AuthinfoUnavail,
            PamStatus::SystemErr,
            PamStatus::BufErr,
            PamStatus::ConvErr,
            PamStatus::Abort,
            PamStatus::ServiceErr,
            PamStatus::OpenErr,
            PamStatus::SymbolErr,
        ] {
            assert_eq!(
                pam_authenticate_failure(unavailable),
                CheckFailure::Unavailable,
                "{unavailable:?}"
            );
        }
        // ERROR_LOGON_FAILURE, ERROR_ACCOUNT_RESTRICTION, ERROR_NO_SUCH_USER,
        // ERROR_ACCOUNT_DISABLED, ERROR_ACCOUNT_LOCKED_OUT, ERROR_NO_SUCH_DOMAIN,
        // an unknown error.
        for refused in [1326, 1327, 1317, 1331, 1909, 1355, 0, 5] {
            assert_eq!(
                windows_logon_failure(refused),
                CheckFailure::Refused,
                "{refused}"
            );
        }
        for unavailable in [1311, 1722, 1789, 1792, 1908, 1398] {
            assert_eq!(
                windows_logon_failure(unavailable),
                CheckFailure::Unavailable,
                "{unavailable}"
            );
        }
    }

    #[test]
    fn an_unavailable_service_is_not_a_wrong_password() {
        const REFUSED: &str = "Invalid credentials";
        assert_eq!(CheckFailure::Refused.deck_reason(REFUSED), REFUSED);
        assert_eq!(
            CheckFailure::Refused.throttle_outcome(),
            AttemptOutcome::Refused
        );
        assert_eq!(
            CheckFailure::Unavailable.deck_reason(REFUSED),
            SIGN_IN_SERVICE_UNAVAILABLE
        );
        assert_eq!(
            CheckFailure::Unavailable.throttle_outcome(),
            AttemptOutcome::Undecided
        );
        assert!(
            SIGN_IN_SERVICE_UNAVAILABLE
                .to_ascii_lowercase()
                .starts_with(SIGN_IN_SERVICE_UNAVAILABLE_PREFIX)
        );
        // Nothing in it reads as any Deck's wrong-password words.
        let lower = SIGN_IN_SERVICE_UNAVAILABLE.to_ascii_lowercase();
        for credentials in [
            "authentication failed",
            "invalid credentials",
            "the username or password is",
        ] {
            assert!(!lower.starts_with(credentials), "{credentials}");
        }
    }
}
