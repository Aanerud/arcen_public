// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

#![allow(unsafe_code)]

//! Native macOS account authentication.
//!
//! A client that reaches the port and pins the certificate has proved it is
//! talking to the right machine. It has not proved anybody is allowed to use
//! it. This module is what stands between the two.
//!
//! Authentication goes through PAM, which on macOS is backed by
//! `pam_opendirectory` and therefore honours local accounts, directory
//! accounts, disabled accounts and password policy without Arcen reimplementing
//! any of it.
//!
//! The service name is Arcen's own rather than a borrowed one. Reusing
//! `login` or `sshd` would inherit session modules that start launchd sessions
//! and mount home directories as a side effect of a password check. If the
//! service file is absent, PAM falls back to `other`, which on macOS is
//! `pam_deny` — a host with no policy installed refuses everyone rather than
//! admitting everyone.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;

use serde::Serialize;

/// PAM service Arcen authenticates against.
///
/// Installed as `/etc/pam.d/arcen`. Absent, PAM uses `other`, which denies.
pub const PAM_SERVICE: &str = "arcen";

const PAM_SUCCESS: c_int = 0;
// OpenPAM's numbering (`security/pam_constants.h`), not Linux-PAM's.
const PAM_OPEN_ERR: c_int = 1;
const PAM_SYMBOL_ERR: c_int = 2;
const PAM_SERVICE_ERR: c_int = 3;
const PAM_SYSTEM_ERR: c_int = 4;
const PAM_BUF_ERR: c_int = 5;
const PAM_CONV_ERR: c_int = 6;
const PAM_PERM_DENIED: c_int = 7;
const PAM_MAXTRIES: c_int = 8;
const PAM_AUTH_ERR: c_int = 9;
const PAM_CRED_INSUFFICIENT: c_int = 11;
const PAM_AUTHINFO_UNAVAIL: c_int = 12;
const PAM_USER_UNKNOWN: c_int = 13;
const PAM_ABORT: c_int = 26;
/// `pam_get_item` selector for the account PAM settled on.
const PAM_USER: c_int = 2;
/// Refuse accounts with no password rather than treating blank as valid.
const PAM_DISALLOW_NULL_AUTHTOK: c_int = 0x0001;

#[repr(C)]
struct PamMessage {
    msg_style: c_int,
    msg: *const c_char,
}

#[repr(C)]
struct PamResponse {
    resp: *mut c_char,
    resp_retcode: c_int,
}

#[repr(C)]
struct PamConv {
    conv: Option<
        unsafe extern "C" fn(
            num_msg: c_int,
            msg: *mut *const PamMessage,
            resp: *mut *mut PamResponse,
            appdata: *mut c_void,
        ) -> c_int,
    >,
    appdata_ptr: *mut c_void,
}

#[link(name = "pam")]
unsafe extern "C" {
    fn pam_start(
        service: *const c_char,
        user: *const c_char,
        conv: *const PamConv,
        handle: *mut *mut c_void,
    ) -> c_int;
    fn pam_authenticate(handle: *mut c_void, flags: c_int) -> c_int;
    fn pam_acct_mgmt(handle: *mut c_void, flags: c_int) -> c_int;
    fn pam_end(handle: *mut c_void, status: c_int) -> c_int;
    fn pam_get_item(handle: *const c_void, item_type: c_int, item: *mut *const c_void) -> c_int;
    fn pam_strerror(handle: *mut c_void, code: c_int) -> *const c_char;
}

#[link(name = "c")]
unsafe extern "C" {
    fn calloc(count: usize, size: usize) -> *mut c_void;
    fn free(pointer: *mut c_void);
    fn strdup(source: *const c_char) -> *mut c_char;
    fn strlen(source: *const c_char) -> usize;
    fn getpwnam_r(
        name: *const c_char,
        record: *mut Passwd,
        buffer: *mut c_char,
        length: usize,
        result: *mut *mut Passwd,
    ) -> c_int;
}

/// `struct passwd` as Darwin lays it out.
#[repr(C)]
#[allow(clippy::struct_field_names)]
struct Passwd {
    pw_name: *mut c_char,
    pw_passwd: *mut c_char,
    pw_uid: u32,
    pw_gid: u32,
    pw_change: i64,
    pw_class: *mut c_char,
    pw_gecos: *mut c_char,
    pw_dir: *mut c_char,
    pw_shell: *mut c_char,
    pw_expire: i64,
}

/// An account as the system names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    /// The short name.
    pub name: String,
    /// The numeric identity.
    pub uid: u32,
}

/// Looks an account up by any name the directory answers to.
///
/// Directory services answer for aliases as well as short names, and the record
/// that comes back carries the short name and uid. Those are what can be
/// compared with the console owner and the agent's own account; the string a
/// client typed cannot.
#[must_use]
pub fn resolve_account(name: &str) -> Option<Account> {
    let name = CString::new(name).ok()?;
    let mut record = std::mem::MaybeUninit::<Passwd>::zeroed();
    let mut buffer = vec![0 as c_char; 16 * 1024];
    let mut result: *mut Passwd = ptr::null_mut();
    // SAFETY: every pointer is live for the call and `buffer` is as long as
    // stated. `getpwnam_r` writes only into `record` and `buffer`.
    let status = unsafe {
        getpwnam_r(
            name.as_ptr(),
            record.as_mut_ptr(),
            buffer.as_mut_ptr(),
            buffer.len(),
            &raw mut result,
        )
    };
    if status != 0 || result.is_null() {
        return None;
    }
    // SAFETY: a non-null result points at `record`, now initialised, whose
    // strings live in `buffer`.
    let record = unsafe { record.assume_init_ref() };
    if record.pw_name.is_null() {
        return None;
    }
    // SAFETY: `pw_name` is a NUL-terminated string inside `buffer`.
    let short = unsafe { CStr::from_ptr(record.pw_name) }
        .to_string_lossy()
        .into_owned();
    Some(Account {
        name: short,
        uid: record.pw_uid,
    })
}

/// The account and its password, carried only as long as the conversation
/// needs them.
struct Secret {
    username: CString,
    password: CString,
}

impl Drop for Secret {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.password).into_bytes_with_nul();
        zeroize::Zeroize::zeroize(&mut bytes);
    }
}

/// Answers PAM by the shared conversation rule
/// (`arcen_session::credential_check::pam_answer`): the password only to a
/// hidden prompt, the account's name to a visible one, nothing to text, and
/// any other interaction refused (#712 R5-11).
///
/// # Safety
///
/// Called by PAM with its own message array; `appdata` is the [`Secret`] handed
/// to `pam_start`.
unsafe extern "C" fn converse(
    num_msg: c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata: *mut c_void,
) -> c_int {
    use arcen_session::credential_check::{PamAnswer, PamPrompt, pam_answer};
    if num_msg <= 0 || msg.is_null() || resp.is_null() || appdata.is_null() {
        return PAM_CONV_ERR;
    }
    let count = usize::try_from(num_msg).unwrap_or(0);
    // SAFETY: PAM owns `appdata` for the lifetime of the transaction.
    let secret = unsafe { &*appdata.cast::<Secret>() };

    // PAM frees this array, so it must come from the allocator PAM expects.
    let responses = unsafe { calloc(count, size_of::<PamResponse>()) }.cast::<PamResponse>();
    if responses.is_null() {
        return PAM_CONV_ERR;
    }

    for index in 0..count {
        // SAFETY: PAM guarantees `num_msg` entries.
        let message = unsafe { *msg.add(index) };
        let answer = if message.is_null() {
            PamAnswer::Refuse
        } else {
            // SAFETY: the entry is a live message for this call.
            pam_answer(PamPrompt::from_style(unsafe { (*message).msg_style }))
        };
        let text = match answer {
            PamAnswer::Password => secret.password.as_ptr(),
            PamAnswer::Username => secret.username.as_ptr(),
            // Informational and error messages need no answer. They are not
            // forwarded anywhere: PAM text can name accounts and policy.
            PamAnswer::Nothing => continue,
            PamAnswer::Refuse => {
                // SAFETY: `responses` holds `count` entries, set or null.
                unsafe { release_responses(responses, count) };
                return PAM_CONV_ERR;
            }
        };
        // SAFETY: duplicated with the allocator PAM frees with.
        let copy = unsafe { strdup(text) };
        if copy.is_null() {
            // SAFETY: as above.
            unsafe { release_responses(responses, count) };
            return PAM_CONV_ERR;
        }
        // SAFETY: `responses` has `count` initialised entries.
        unsafe { (*responses.add(index)).resp = copy };
    }

    // SAFETY: the caller owns the array from here.
    unsafe { *resp = responses };
    PAM_SUCCESS
}

/// Wipes and frees the answers given so far and their array, when the
/// conversation fails and PAM will not take them.
///
/// # Safety
///
/// `responses` is a `calloc`ed array of `count` entries whose `resp` is null
/// or a `strdup`ed string.
unsafe fn release_responses(responses: *mut PamResponse, count: usize) {
    for index in 0..count {
        // SAFETY: within the array.
        let answer = unsafe { (*responses.add(index)).resp };
        if !answer.is_null() {
            // SAFETY: a NUL-terminated string this conversation allocated.
            let bytes =
                unsafe { std::slice::from_raw_parts_mut(answer.cast::<u8>(), strlen(answer)) };
            zeroize::Zeroize::zeroize(bytes);
            // SAFETY: allocated by `strdup`.
            unsafe { free(answer.cast::<c_void>()) };
        }
    }
    // SAFETY: allocated by `calloc`.
    unsafe { free(responses.cast::<c_void>()) };
}

/// Why a client was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthFailure {
    /// The username or password was wrong.
    ///
    /// Deliberately one reason. Telling a caller which half was wrong tells an
    /// attacker which usernames exist.
    InvalidCredentials,
    /// The account exists and the password was right, but the account may not
    /// be used: expired, disabled, or outside the permitted set.
    AccountNotPermitted,
    /// The username or password could not be represented, most often an
    /// embedded NUL.
    MalformedInput,
    /// PAM itself failed to start.
    PolicyUnavailable,
    /// PAM could not check the password (Open Directory or another module
    /// failed: the shared `credential_check` rule), or did not answer in
    /// time. Says nothing about the password.
    SignInServiceUnavailable,
    /// The account is valid, but this Mac's screen belongs to another one.
    ///
    /// Only said after the password was proved, so it reveals nothing an
    /// attacker without the credential could learn.
    NotConsoleOwner,
    /// Too many recent failures from this address or for this account; the
    /// password was not checked.
    TooManyAttempts,
    /// The account is valid, but another session already holds this host.
    HostBusy,
    /// The account is valid, but the session before holds this host: it
    /// would not lock as its Deck left, and `privacy.desk = "required"`
    /// keeps the desk private until it does (shared `lock_wait`). Worded as
    /// [`Self::HostBusy`] first, so every Deck reads it as busy.
    HostLockRefused,
    /// The account is valid, and the Deck before it has left, but its
    /// session did not finish tearing down within the shared bound
    /// (`session_admission::DEPARTURE_WAIT`). Nobody is using this Mac, so
    /// it is not worded as busy (shared
    /// `DetachedTakeoverRefusal::OwnerDidNotAnswer`).
    HostStillEnding,
}

impl AuthFailure {
    /// What a refused claim on the session slot tells the Deck
    /// (`arcen_session::session_admission::SessionAdmissionRuntime::claim`).
    #[must_use]
    pub const fn from_claim(refusal: arcen_session::session_admission::ClaimRefusal) -> Self {
        use arcen_session::session_admission::ClaimRefusal;
        match refusal {
            ClaimRefusal::Busy | ClaimRefusal::Gate(_) => Self::HostBusy,
            ClaimRefusal::LockRefused => Self::HostLockRefused,
            ClaimRefusal::StillEnding => Self::HostStillEnding,
        }
    }

    /// The `stage` and `reason_class` of the `SESSION_AUTH_FAIL` it ends a
    /// sign-in with. A fact every Pier observes takes the shared name
    /// (`arcen_telemetry::session_failure`); one only this Pier observes
    /// keeps a reviewed static class ([`Self::as_str`]).
    #[must_use]
    pub const fn failure_class(self) -> (&'static str, &'static str) {
        use arcen_telemetry::session_failure::{CommonFailure, classify};
        let common = match self {
            Self::InvalidCredentials => CommonFailure::InvalidCredentials,
            Self::SignInServiceUnavailable | Self::PolicyUnavailable => {
                CommonFailure::CheckUnavailable
            }
            Self::TooManyAttempts => CommonFailure::Throttled,
            // Proved or refused by this Pier's own account and console
            // rules.
            Self::AccountNotPermitted | Self::MalformedInput | Self::NotConsoleOwner => {
                return ("authenticate", self.as_str());
            }
            Self::HostBusy | Self::HostLockRefused | Self::HostStillEnding => {
                return ("session_admission", self.as_str());
            }
        };
        let record = classify(common);
        (record.stage(), record.reason_class())
    }

    /// Returns a stable code safe to log.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidCredentials => "invalid_credentials",
            Self::AccountNotPermitted => "account_not_permitted",
            Self::MalformedInput => "malformed_input",
            Self::PolicyUnavailable => "policy_unavailable",
            Self::SignInServiceUnavailable => "sign_in_service_unavailable",
            Self::NotConsoleOwner => "not_console_owner",
            Self::TooManyAttempts => "too_many_attempts",
            Self::HostBusy => "host_busy",
            Self::HostLockRefused => "host_lock_refused",
            Self::HostStillEnding => "host_still_ending",
        }
    }
}

impl std::fmt::Display for AuthFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            // What a client is told. It never learns which half was wrong.
            Self::InvalidCredentials => "the username or password is incorrect",
            Self::AccountNotPermitted => "this account may not sign in here",
            Self::MalformedInput => "the username or password is not valid text",
            Self::PolicyUnavailable => "authentication policy is unavailable on this host",
            Self::SignInServiceUnavailable => {
                arcen_session::credential_check::SIGN_IN_SERVICE_UNAVAILABLE
            }
            Self::NotConsoleOwner => {
                "this Mac's screen belongs to another account; sign in as the person at the \
                 console, or switch to your account at the machine first"
            }
            Self::TooManyAttempts => arcen_session::auth_throttle::THROTTLED_MESSAGE,
            Self::HostBusy => "another session is already using this Mac",
            Self::HostLockRefused => {
                "another session is already using this Mac: the last one would not lock when its \
                 Deck left, so its desk stays dark with its input blocked until it locks \
                 (privacy.desk = \"required\"). Ask this Mac's administrator to check that its \
                 lock screen is not turned off by policy"
            }
            Self::HostStillEnding => {
                arcen_session::session_admission::DetachedTakeoverRefusal::OwnerDidNotAnswer
                    .deck_reason()
            }
        })
    }
}

impl std::error::Error for AuthFailure {}

/// An authenticated account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authenticated {
    /// The account PAM accepted, by its short name — not whatever alias the
    /// client typed.
    pub user: String,
    /// Its numeric identity, when the directory could resolve one.
    pub uid: Option<u32>,
}

/// What the sign-in throttle learns from a password check. Only a credential
/// or account the directory refused counts; a host that could not start PAM
/// has not learned anything about the person asking.
#[must_use]
pub const fn throttle_outcome(
    checked: &Result<Authenticated, AuthFailure>,
) -> arcen_session::auth_throttle::AttemptOutcome {
    use arcen_session::auth_throttle::AttemptOutcome;
    match checked {
        Ok(_) => AttemptOutcome::Accepted,
        Err(AuthFailure::InvalidCredentials | AuthFailure::AccountNotPermitted) => {
            AttemptOutcome::Refused
        }
        Err(_) => AttemptOutcome::Undecided,
    }
}

/// Open PAM's result by its name, for the shared credential-check rule.
const fn pam_status(code: c_int) -> arcen_session::credential_check::PamStatus {
    use arcen_session::credential_check::PamStatus;
    match code {
        PAM_AUTH_ERR => PamStatus::AuthErr,
        PAM_USER_UNKNOWN => PamStatus::UserUnknown,
        PAM_MAXTRIES => PamStatus::MaxTries,
        PAM_CRED_INSUFFICIENT => PamStatus::CredInsufficient,
        PAM_PERM_DENIED => PamStatus::PermDenied,
        PAM_AUTHINFO_UNAVAIL => PamStatus::AuthinfoUnavail,
        PAM_SYSTEM_ERR => PamStatus::SystemErr,
        PAM_BUF_ERR => PamStatus::BufErr,
        PAM_CONV_ERR => PamStatus::ConvErr,
        PAM_ABORT => PamStatus::Abort,
        PAM_SERVICE_ERR => PamStatus::ServiceErr,
        PAM_OPEN_ERR => PamStatus::OpenErr,
        PAM_SYMBOL_ERR => PamStatus::SymbolErr,
        _ => PamStatus::Other,
    }
}

/// What a `pam_authenticate` that did not succeed tells the Deck: a wrong
/// password only when PAM refused the credential (#562).
const fn authenticate_failure(code: c_int) -> AuthFailure {
    use arcen_session::credential_check::{CheckFailure, pam_authenticate_failure};
    match pam_authenticate_failure(pam_status(code)) {
        CheckFailure::Refused => AuthFailure::InvalidCredentials,
        CheckFailure::Unavailable => AuthFailure::SignInServiceUnavailable,
    }
}

/// Authenticates `user` with `password` against the local account database.
///
/// The password is not logged, not returned, and is released as soon as PAM is
/// finished with it.
///
/// # Errors
///
/// Returns an [`AuthFailure`] describing only what a client may safely learn.
pub fn authenticate(user: &str, password: &str) -> Result<Authenticated, AuthFailure> {
    // A NUL would silently truncate the credential and could authenticate a
    // different string than the one supplied.
    let service = CString::new(PAM_SERVICE).map_err(|_| AuthFailure::PolicyUnavailable)?;
    let user_c = CString::new(user).map_err(|_| AuthFailure::MalformedInput)?;
    let secret = Box::new(Secret {
        username: user_c.clone(),
        password: CString::new(password).map_err(|_| AuthFailure::MalformedInput)?,
    });

    let conv = PamConv {
        conv: Some(converse),
        appdata_ptr: std::ptr::from_ref(secret.as_ref())
            .cast::<c_void>()
            .cast_mut(),
    };
    let mut handle: *mut c_void = ptr::null_mut();

    // SAFETY: all pointers are live for the duration of the call.
    let started = unsafe {
        pam_start(
            service.as_ptr(),
            user_c.as_ptr(),
            &raw const conv,
            &raw mut handle,
        )
    };
    if started != PAM_SUCCESS || handle.is_null() {
        return Err(AuthFailure::PolicyUnavailable);
    }

    // SAFETY: `handle` is a live transaction until `pam_end`.
    let authenticated = unsafe { pam_authenticate(handle, PAM_DISALLOW_NULL_AUTHTOK) };
    let account = if authenticated == PAM_SUCCESS {
        // A correct password is not permission to use the machine: expiry and
        // access policy are a separate question PAM answers here.
        // SAFETY: same live transaction.
        unsafe { pam_acct_mgmt(handle, PAM_DISALLOW_NULL_AUTHTOK) }
    } else {
        authenticated
    };

    // The name PAM settled on, which a module may have rewritten from the one
    // supplied. Read before `pam_end`, which frees it.
    let settled = if account == PAM_SUCCESS {
        let mut item: *const c_void = ptr::null();
        // SAFETY: same live transaction; PAM owns the returned string.
        let status = unsafe { pam_get_item(handle, PAM_USER, &raw mut item) };
        (status == PAM_SUCCESS && !item.is_null()).then(|| {
            // SAFETY: `PAM_USER` is a NUL-terminated string owned by PAM
            // until `pam_end`.
            unsafe { CStr::from_ptr(item.cast::<c_char>()) }
                .to_string_lossy()
                .into_owned()
        })
    } else {
        None
    };

    // SAFETY: ends the transaction and releases PAM's state.
    unsafe { pam_end(handle, account) };
    drop(secret);

    if authenticated != PAM_SUCCESS {
        return Err(authenticate_failure(authenticated));
    }
    if account != PAM_SUCCESS {
        return Err(AuthFailure::AccountNotPermitted);
    }
    let settled = settled.unwrap_or_else(|| user.to_owned());
    Ok(match resolve_account(&settled) {
        Some(resolved) => Authenticated {
            user: resolved.name,
            uid: Some(resolved.uid),
        },
        None => Authenticated {
            user: settled,
            uid: None,
        },
    })
}

/// Returns PAM's own description of a code, for diagnostics only.
///
/// Never sent to a client: PAM text can name accounts and policy.
#[must_use]
pub fn describe(code: c_int) -> String {
    // SAFETY: a null handle is valid for `pam_strerror`.
    let text = unsafe { pam_strerror(ptr::null_mut(), code) };
    if text.is_null() {
        return format!("PAM code {code}");
    }
    // SAFETY: PAM returns a NUL-terminated static string.
    unsafe { CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Runs the conversation on messages of `styles` and returns its status
    /// and each answer.
    fn converse_with(styles: &[c_int]) -> (c_int, Vec<Option<String>>) {
        let secret = Secret {
            username: CString::new("artist").unwrap(),
            password: CString::new("hunter2").unwrap(),
        };
        let prompt = CString::new("prompt").unwrap();
        let messages: Vec<PamMessage> = styles
            .iter()
            .map(|style| PamMessage {
                msg_style: *style,
                msg: prompt.as_ptr(),
            })
            .collect();
        let mut pointers: Vec<*const PamMessage> =
            messages.iter().map(std::ptr::from_ref).collect();
        let mut responses: *mut PamResponse = ptr::null_mut();
        // SAFETY: every pointer is live for the call.
        let status = unsafe {
            converse(
                c_int::try_from(styles.len()).unwrap(),
                pointers.as_mut_ptr(),
                &raw mut responses,
                std::ptr::from_ref(&secret).cast::<c_void>().cast_mut(),
            )
        };
        if responses.is_null() {
            return (status, Vec::new());
        }
        let answers = (0..styles.len())
            .map(|index| {
                // SAFETY: the conversation returned `styles.len()` entries.
                let answer = unsafe { (*responses.add(index)).resp };
                (!answer.is_null()).then(|| {
                    // SAFETY: a string the conversation allocated.
                    let text = unsafe { CStr::from_ptr(answer) }
                        .to_string_lossy()
                        .into_owned();
                    unsafe { free(answer.cast::<c_void>()) };
                    text
                })
            })
            .collect();
        // SAFETY: the array the conversation allocated.
        unsafe { free(responses.cast::<c_void>()) };
        (status, answers)
    }

    /// The password answers only a hidden prompt; a visible one gets the
    /// account's name, text gets nothing, and a conversation the Pier
    /// cannot hold fails with nothing handed over (#712 R5-11).
    #[test]
    fn the_password_answers_only_a_hidden_prompt() {
        const ECHO_OFF: c_int = 1;
        const ECHO_ON: c_int = 2;
        const ERROR_MSG: c_int = 3;
        const TEXT_INFO: c_int = 4;
        const BINARY_PROMPT: c_int = 7;
        assert_eq!(
            converse_with(&[ECHO_ON, ECHO_OFF, TEXT_INFO, ERROR_MSG]),
            (
                PAM_SUCCESS,
                vec![
                    Some("artist".to_owned()),
                    Some("hunter2".to_owned()),
                    None,
                    None
                ]
            )
        );
        assert_eq!(
            converse_with(&[ECHO_OFF, BINARY_PROMPT]),
            (PAM_CONV_ERR, Vec::new())
        );
    }

    #[test]
    fn a_wrong_password_is_refused() {
        // The account exists on every Mac; the password does not.
        let outcome = authenticate("root", "definitely-not-the-password");
        assert!(
            matches!(
                outcome,
                Err(AuthFailure::InvalidCredentials | AuthFailure::AccountNotPermitted)
            ),
            "a wrong password must be refused, got {outcome:?}"
        );
    }

    #[test]
    fn an_unknown_account_is_refused_the_same_way_as_a_wrong_password() {
        // Distinguishing the two would tell an attacker which usernames exist.
        let unknown = authenticate("no-such-account-cf8a21", "anything");
        let wrong = authenticate("root", "definitely-not-the-password");
        assert!(unknown.is_err());
        assert!(wrong.is_err());
        assert_eq!(
            unknown.unwrap_err().as_str(),
            wrong.unwrap_err().as_str(),
            "an unknown account and a wrong password must look identical"
        );
    }

    #[test]
    fn only_pam_refusing_the_password_reads_as_a_wrong_one() {
        for refused in [
            PAM_AUTH_ERR,
            PAM_USER_UNKNOWN,
            PAM_MAXTRIES,
            PAM_PERM_DENIED,
            1024,
        ] {
            assert_eq!(
                authenticate_failure(refused),
                AuthFailure::InvalidCredentials,
                "{refused}"
            );
        }
        // Open Directory unreachable, a broken stack, a failed conversation
        // (#562).
        for unavailable in [
            PAM_AUTHINFO_UNAVAIL,
            PAM_SYSTEM_ERR,
            PAM_CONV_ERR,
            PAM_ABORT,
        ] {
            let failure = authenticate_failure(unavailable);
            assert_eq!(
                failure,
                AuthFailure::SignInServiceUnavailable,
                "{unavailable}"
            );
            assert_eq!(
                failure.to_string(),
                arcen_session::credential_check::SIGN_IN_SERVICE_UNAVAILABLE
            );
        }
    }

    #[test]
    fn an_alias_resolves_to_the_short_name_and_uid() {
        let root = resolve_account("root").expect("root exists on every Mac");
        assert_eq!(root.uid, 0);
        assert_eq!(root.name, "root");
        assert!(resolve_account("no-such-account-cf8a21").is_none());
        assert!(resolve_account("nul\0byte").is_none());
    }

    #[test]
    fn an_empty_password_is_refused() {
        // `PAM_DISALLOW_NULL_AUTHTOK`: a blank password is never a valid one.
        assert!(authenticate("root", "").is_err());
    }

    #[test]
    fn embedded_nuls_are_rejected_rather_than_truncated() {
        // Truncating would authenticate a different string than was supplied.
        assert_eq!(
            authenticate("us\0er", "password"),
            Err(AuthFailure::MalformedInput)
        );
        assert_eq!(
            authenticate("someone", "pass\0word"),
            Err(AuthFailure::MalformedInput)
        );
    }

    #[test]
    fn failures_carry_a_stable_code_and_a_message_that_reveals_nothing() {
        use arcen_session::session_admission::{ClaimRefusal, SessionAdmissionError};

        for failure in [
            AuthFailure::InvalidCredentials,
            AuthFailure::AccountNotPermitted,
            AuthFailure::MalformedInput,
            AuthFailure::PolicyUnavailable,
            AuthFailure::SignInServiceUnavailable,
            AuthFailure::NotConsoleOwner,
            AuthFailure::TooManyAttempts,
            AuthFailure::HostBusy,
            AuthFailure::HostLockRefused,
            AuthFailure::HostStillEnding,
        ] {
            assert!(!failure.as_str().is_empty());
            let message = failure.to_string();
            assert!(!message.is_empty());
            // No message may hint at which half of a credential was wrong.
            assert!(!message.contains("username is"));
            assert!(!message.contains("no such"));
        }
        // Every Deck reads a held slot as busy (deck-core matches the start).
        assert!(
            AuthFailure::HostLockRefused
                .to_string()
                .starts_with(&AuthFailure::HostBusy.to_string())
        );
        // A Deck that has left is not "another session": a teardown that
        // outlasts its bound says what it is.
        let ending = AuthFailure::HostStillEnding.to_string();
        assert!(!ending.to_ascii_lowercase().contains("another session"));
        assert!(ending.contains("still finishing its last connection"));
        assert_eq!(
            AuthFailure::from_claim(ClaimRefusal::Busy),
            AuthFailure::HostBusy
        );
        assert_eq!(
            AuthFailure::from_claim(ClaimRefusal::LockRefused),
            AuthFailure::HostLockRefused
        );
        assert_eq!(
            AuthFailure::from_claim(ClaimRefusal::StillEnding),
            AuthFailure::HostStillEnding
        );
        assert_eq!(
            AuthFailure::from_claim(ClaimRefusal::Gate(SessionAdmissionError::LockPoisoned)),
            AuthFailure::HostBusy
        );
    }
}
