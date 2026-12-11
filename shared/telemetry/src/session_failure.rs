// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! What a failed sign-in is called in a support log, the same on every Pier.
//!
//! One observed outcome gets one `SESSION_AUTH_FAIL` (1101) `stage` and
//! `reason_class`, whichever Pier observed it, so a log reader can count
//! "wrong password" or "the deadline passed" across a fleet. The vocabulary
//! is payload-free: a record never carries the user, the credential, a frame
//! or an operating-system error. Which native error is which failure is each
//! Pier's adapter; a failure only one Pier can observe keeps its own reviewed
//! static class there.
//!
//! The labels are the Windows Pier's where it observed the fact first, and
//! the Linux Pier's for the sign-in prompt; the change for each Pier is in
//! `docs/operations/error-codes.md` ("Sign-in failure names").

use crate::StructuredFields;
use crate::lifecycle::LifecycleEventKind;

/// How the Pier checked the credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMethod {
    /// PAM (Linux) or the macOS equivalent the Pier names `pam`.
    Pam,
    /// The Windows logon (`LogonUser` and the credential provider).
    WindowsLogon,
}

impl AuthMethod {
    /// The `auth_method` field.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Pam => "pam",
            Self::WindowsLogon => "windows_logon",
        }
    }
}

/// A sign-in failure every Pier can observe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommonFailure {
    /// The credentials were checked and refused.
    InvalidCredentials,
    /// The credentials could not be checked (the sign-in service failed).
    CheckUnavailable,
    /// Too many attempts; the credentials were not checked.
    Throttled,
    /// No answer to the sign-in prompt before its deadline.
    AuthResponseTimeout,
    /// The whole handshake's own deadline passed. Not evidence that the
    /// credential check timed out.
    ApplicationDeadline,
    /// Another message where the answer to the sign-in prompt was expected.
    WrongAuthFrame,
    /// The answer to the sign-in prompt could not be read.
    MalformedAuthResponse,
    /// The credentials were accepted and the Deck's video request cannot be
    /// served.
    VideoSetupRefused,
    /// The credentials were accepted and the Deck's multi-monitor request
    /// cannot be admitted.
    MultiMonitorSetupRefused,
}

/// The `stage` and `reason_class` a failure is logged with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailureRecord {
    stage: &'static str,
    reason_class: &'static str,
}

impl FailureRecord {
    /// The event a failure is logged as: `SESSION_AUTH_FAIL`.
    #[must_use]
    pub const fn kind(self) -> LifecycleEventKind {
        LifecycleEventKind::SessionAuthFail
    }

    /// The `stage` field.
    #[must_use]
    pub const fn stage(self) -> &'static str {
        self.stage
    }

    /// The `reason_class` field.
    #[must_use]
    pub const fn reason_class(self) -> &'static str {
        self.reason_class
    }

    /// The event's fields for a Pier checking credentials with `method`.
    #[must_use]
    pub fn fields(self, method: AuthMethod) -> Option<StructuredFields> {
        crate::lifecycle_fields::session_auth_fail(method.token(), self.stage, self.reason_class)
    }
}

/// What a failure is called.
#[must_use]
pub const fn classify(failure: CommonFailure) -> FailureRecord {
    let (stage, reason_class) = match failure {
        CommonFailure::InvalidCredentials => ("credential_verification", "invalid_credentials"),
        CommonFailure::CheckUnavailable => {
            ("credential_verification", "sign_in_service_unavailable")
        }
        CommonFailure::Throttled => ("throttle", "too_many_attempts"),
        CommonFailure::AuthResponseTimeout => ("await_auth_response", "timeout"),
        CommonFailure::ApplicationDeadline => ("application_handshake_timeout", "timeout"),
        CommonFailure::WrongAuthFrame => ("await_auth_response", "protocol_error"),
        CommonFailure::MalformedAuthResponse => ("parse_auth_response", "protocol_error"),
        CommonFailure::VideoSetupRefused => ("validate_video_request", "setup_refused"),
        CommonFailure::MultiMonitorSetupRefused => {
            ("validate_multi_monitor_request", "setup_refused")
        }
    };
    FailureRecord {
        stage,
        reason_class,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CorrelationId, FieldValue, ValidatedLifecycleEvent};

    const ALL: [CommonFailure; 9] = [
        CommonFailure::InvalidCredentials,
        CommonFailure::CheckUnavailable,
        CommonFailure::Throttled,
        CommonFailure::AuthResponseTimeout,
        CommonFailure::ApplicationDeadline,
        CommonFailure::WrongAuthFrame,
        CommonFailure::MalformedAuthResponse,
        CommonFailure::VideoSetupRefused,
        CommonFailure::MultiMonitorSetupRefused,
    ];

    #[test]
    fn every_failure_is_a_valid_session_auth_fail_for_every_method() {
        for failure in ALL {
            for method in [AuthMethod::Pam, AuthMethod::WindowsLogon] {
                let record = classify(failure);
                let fields = record.fields(method).expect("fields");
                assert_eq!(
                    fields.as_map().get("auth_method"),
                    Some(&FieldValue::String(method.token().to_owned()))
                );
                ValidatedLifecycleEvent::new(
                    record.kind(),
                    CorrelationId::from_uuid_v4_bytes([7; 16]),
                    fields,
                )
                .expect("schema");
            }
        }
    }

    #[test]
    fn each_failure_is_told_apart_from_the_others() {
        for (index, failure) in ALL.iter().enumerate() {
            let record = classify(*failure);
            for other in &ALL[index + 1..] {
                let theirs = classify(*other);
                assert_ne!(
                    (record.stage(), record.reason_class()),
                    (theirs.stage(), theirs.reason_class()),
                    "{failure:?} and {other:?}"
                );
            }
        }
    }

    #[test]
    fn the_handshake_deadline_is_not_a_credential_timeout() {
        assert_ne!(
            classify(CommonFailure::ApplicationDeadline).stage(),
            classify(CommonFailure::AuthResponseTimeout).stage()
        );
    }
}
