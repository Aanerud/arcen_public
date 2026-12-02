// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Registration of the privileged USB helper as a launchd daemon.
//!
//! This is what removes the recurring `sudo`. The *helper* runs as root, not
//! the app (ADR 0011) — but the user
//! should never type a password per session. `SMAppService.daemon` installs the
//! daemon once, launchd starts it as root from then on, and the only user-facing
//! step is a single approval in System Settings.
//!
//! `SMAppService` exists only on macOS 13 and later. Deck itself runs on
//! macOS 12, so every entry point here asks the Deck platform profile
//! ([`crate::platform`]) first and reports [`HelperInstallState::UnsupportedOs`]
//! instead of touching the API.
//!
//! See `docs/adr/0011-macos-privileged-usb-helper.md`.

use crate::usb_helper_client::{QueryAnswer, QueryFailure};
use arcen_usb_bridge::component_ipc::{ComponentRestart, ComponentVersion};
use arcen_usb_bridge::{DeckPlatform, NativeComponentAction, NativeUsbComponentState};
use objc2_foundation::NSString;
use objc2_service_management::{SMAppService, SMAppServiceStatus};

fn helper_supported() -> bool {
    crate::platform::current().native_usb_helper_supported()
}

/// Filename of the bundled LaunchDaemon plist, relative to
/// `Contents/Library/LaunchDaemons/`.
pub const DAEMON_PLIST: &str = "tech.arcen.deck.usbhelper.plist";

/// What the daemon registration currently is, from Deck's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperInstallState {
    /// launchd has the daemon and the user approved it. Nothing to do.
    Enabled,
    /// Registered, but the user has not approved it in System Settings yet.
    RequiresApproval,
    /// Never registered, or explicitly removed.
    NotRegistered,
    /// BackgroundTaskManagement holds no record for this daemon.
    ///
    /// Despite the name this does **not** mean the plist is missing. macOS
    /// reports status 3 here when BTM answers `record not found`, which is the
    /// ordinary state of a daemon that has simply never been registered — the
    /// system log shows `Setting up BundleProgram keys` succeeding immediately
    /// before it. Treat it like [`Self::NotRegistered`] and register.
    NotFound,
    /// This macOS predates `SMAppService`, so the helper cannot be installed.
    UnsupportedOs,
    /// A status this build does not know about.
    Unknown(isize),
}

impl HelperInstallState {
    /// The shared component state this registration status means. Every word
    /// the Deck shows about the helper comes from there, so the macOS and
    /// Windows Decks say the same thing for the same state.
    #[must_use]
    pub const fn component_state(self) -> NativeUsbComponentState {
        match self {
            Self::Enabled => NativeUsbComponentState::Ready,
            Self::RequiresApproval => NativeUsbComponentState::AwaitingApproval,
            Self::NotRegistered | Self::NotFound => NativeUsbComponentState::NotInstalled,
            Self::UnsupportedOs => NativeUsbComponentState::UnsupportedOs,
            Self::Unknown(_) => NativeUsbComponentState::Unknown,
        }
    }

    /// Human-readable guidance, so the UI never has to invent wording for a
    /// state it did not expect.
    #[must_use]
    pub fn guidance(self) -> String {
        self.component_state().guidance(DeckPlatform::MacOs)
    }

    /// Whether Hard USB can be attempted without further user action.
    #[must_use]
    pub const fn is_ready(self) -> bool {
        matches!(self, Self::Enabled)
    }

    /// Label for the status control that sits beside the Native tablet option.
    ///
    /// Short enough to live on the option's own row: the row states where the
    /// helper stands, and the description below explains why it is needed.
    #[must_use]
    pub fn action_label(self) -> &'static str {
        self.component_state().action_label(DeckPlatform::MacOs)
    }

    /// What clicking that control must do.
    ///
    /// `NotFound` installs rather than reporting a missing file: macOS returns
    /// it for a daemon that has simply never been registered, so the only
    /// useful response is the same one `NotRegistered` gets.
    #[must_use]
    pub fn action(self) -> HelperAction {
        match self.component_state().action() {
            NativeComponentAction::Install => HelperAction::Install,
            NativeComponentAction::Approve => HelperAction::Approve,
            // A launchd daemon starts itself once approved, and macOS needs no
            // per-tablet preparation, so neither maps to a different step.
            NativeComponentAction::Start
            | NativeComponentAction::Prepare
            | NativeComponentAction::Recheck => HelperAction::Recheck,
        }
    }
}

/// What the helper status control does when clicked, for the state it shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperAction {
    /// Register the daemon with launchd.
    Install,
    /// Send the user to Login Items, where a pending daemon is approved.
    Approve,
    /// Nothing to change; read the status again.
    Recheck,
}

// `SMAppServiceStatus` is a newtype over NSInteger with associated constants,
// not a Rust enum, so this compares rather than matches.
fn map_status(status: SMAppServiceStatus) -> HelperInstallState {
    if status == SMAppServiceStatus::Enabled {
        HelperInstallState::Enabled
    } else if status == SMAppServiceStatus::RequiresApproval {
        HelperInstallState::RequiresApproval
    } else if status == SMAppServiceStatus::NotRegistered {
        HelperInstallState::NotRegistered
    } else if status == SMAppServiceStatus::NotFound {
        HelperInstallState::NotFound
    } else {
        HelperInstallState::Unknown(status.0)
    }
}

fn daemon() -> objc2::rc::Retained<SMAppService> {
    let plist = NSString::from_str(DAEMON_PLIST);
    // SAFETY: `daemonServiceWithPlistName:` takes an NSString and returns a retained
    // SMAppService; both are ordinary Objective-C object lifetimes managed by
    // objc2's `Retained`.
    unsafe { SMAppService::daemonServiceWithPlistName(&plist) }
}

/// Where this process thinks its main bundle is, and whether the daemon plist
/// is actually there. `NotFound` is otherwise a dead end to debug: it does not
/// distinguish "wrong bundle" from "missing plist" from "unsigned".
#[must_use]
pub fn diagnostics() -> (String, String, bool) {
    use objc2_foundation::NSBundle;
    let bundle = NSBundle::mainBundle();
    let bundle_path = bundle.bundlePath().to_string();
    let plist_path = format!("{bundle_path}/Contents/Library/LaunchDaemons/{DAEMON_PLIST}");
    let exists = std::path::Path::new(&plist_path).is_file();
    (bundle_path, plist_path, exists)
}

/// Reads the current registration state without changing anything.
#[must_use]
pub fn install_state() -> HelperInstallState {
    if !helper_supported() {
        return HelperInstallState::UnsupportedOs;
    }
    // SAFETY: `status` is a property read on a live SMAppService instance.
    map_status(unsafe { daemon().status() })
}

/// Registers the daemon with launchd.
///
/// The first call raises one administrator authentication prompt. After that,
/// launchd starts the helper as root automatically and the user is never asked
/// again, which is the whole point of this over `sudo`.
///
/// # Errors
///
/// Returns the localized failure description when registration is refused, for
/// example because the user cancelled the authentication prompt.
pub fn register() -> Result<HelperInstallState, String> {
    if !helper_supported() {
        return Ok(HelperInstallState::UnsupportedOs);
    }
    let service = daemon();
    // SAFETY: `registerAndReturnError:` is the documented registration entry
    // point; objc2 surfaces the NSError out-param as a Result.
    let result = unsafe { service.registerAndReturnError() };
    // SAFETY: see `install_state`.
    let state = map_status(unsafe { service.status() });
    match result {
        Ok(()) => Ok(state),
        // "Operation not permitted" on first registration is the documented
        // normal path, not a failure: the daemon is recorded and then waits for
        // the user in Login Items. Trust the resulting status over the error,
        // and keep the error: a damaged Background Task Management record
        // also answers with an error and an enabled status, and then launchd
        // never starts the helper (`ComponentVersion::Absent`).
        Err(error)
            if matches!(
                state,
                HelperInstallState::RequiresApproval | HelperInstallState::Enabled
            ) =>
        {
            tracing::info!(
                target: crate::logging::target::USB,
                state = ?state,
                code = error.code(),
                domain = %error.domain(),
                error = %error.localizedDescription(),
                "SMAppService register reported an error; the status decides"
            );
            Ok(state)
        }
        Err(error) => Err(format!(
            "could not install the Arcen USB helper: {}",
            error.localizedDescription()
        )),
    }
}

/// Removes the daemon registration.
///
/// # Errors
///
/// Returns the localized failure description when launchd refuses removal.
pub fn unregister() -> Result<(), String> {
    if !helper_supported() {
        return Ok(());
    }
    let service = daemon();
    // SAFETY: mirror of `register`, with the same object lifetime rules.
    unsafe { service.unregisterAndReturnError() }.map_err(|error| {
        format!(
            "could not remove the Arcen USB helper: {}",
            error.localizedDescription()
        )
    })
}

/// The helper version this Deck ships: the helper crate is versioned with
/// the Deck (`the_bundled_helper_is_versioned_with_the_deck`).
pub const BUNDLED_HELPER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long a re-registered helper has to answer with the bundled version.
const RESTART_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// How long an approved helper that does not answer is given before it
/// counts as absent: launchd starts an approved daemon at once.
const ABSENT_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// How long registering the daemon again, right after unregistering it, is
/// retried. Measured on macOS 26.5: for a moment after `unregister`,
/// Background Task Management still reports the item disabled, and
/// `register` fails with "Job is not allowed to bootstrap" (status: not
/// registered); a later `register` enabled it, with no approval, and launchd
/// started the bundled helper.
const REGISTER_RETRY: std::time::Duration = std::time::Duration::from_secs(30);

/// This process's last version check: `None` until one ran, then whether
/// the running helper is current, or what it still is.
static VERSION_CHECK: std::sync::Mutex<Option<ComponentVersion>> = std::sync::Mutex::new(None);

/// The registration state, as Settings › USB forwarding shows it: an
/// approved helper that the version check found outdated, and could not
/// restart, says so.
#[must_use]
pub fn component_state() -> NativeUsbComponentState {
    let state = install_state();
    // Never waits for a check that is running: Settings reads this on the
    // UI thread.
    if state.is_ready() {
        if let Ok(check) = VERSION_CHECK.try_lock() {
            if let Some(stuck) = check.as_ref().and_then(ComponentVersion::stuck_state) {
                return stuck;
            }
        }
    }
    state.component_state()
}

/// launchd keeps running the helper an earlier Deck registered until the
/// Mac restarts: an app update replaces the bundled binary, not the running
/// daemon. Asks the helper its version once per process (again after
/// [`forget_version_check`]) and, when it is older than the bundled one
/// (`ComponentVersion`: a newer helper is left alone), unregisters and
/// registers the daemon so launchd starts the new binary. The attempt is
/// recorded in the settings first and made once per bundled version
/// (`ComponentRestart`); a helper still older after it says to restart
/// the Mac.
///
/// Does nothing while the daemon is not approved, no helper answers (the
/// install path handles those), or `ARCEN_USB_HELPER_SOCKET` names a helper
/// an administrator started. Blocks up to [`RESTART_WAIT`].
///
/// # Errors
///
/// The guidance for the state the helper was left in when it is not up to
/// date (macOS may want the daemon approved again in Login Items).
pub fn ensure_current_helper() -> Result<(), String> {
    if std::env::var_os("ARCEN_USB_HELPER_SOCKET").is_some() {
        return Ok(());
    }
    // The helper serves the console's user. Anyone else (fast user
    // switching, an SSH or `launchctl asuser` session while another user or
    // the login window holds the console) gets no answer from a helper older
    // than the version query, and restarting the shared daemon would drop
    // the console user's forwarded device. Not recorded as checked: the
    // check runs once this user holds the console.
    if !checks_version(console_owner_uid(), current_uid()) {
        tracing::info!(
            target: crate::logging::target::USB,
            "this user does not hold the console, so the privileged USB helper's version is not checked"
        );
        return Ok(());
    }
    let socket = crate::usb_helper_client::DEFAULT_SOCKET;
    let mut check = VERSION_CHECK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if check.is_some() || !install_state().is_ready() {
        return Ok(());
    }
    let before = crate::usb_helper_client::socket_identity(socket);
    let answer = match query_within(socket, ABSENT_GRACE) {
        Ok(answer) => Some(answer),
        // A socket that refuses this user is left by a helper older than
        // the bundled one (which may or may not still run): this Deck
        // cannot use it either way.
        Err(QueryFailure::Denied) => {
            tracing::warn!(
                target: crate::logging::target::USB,
                "the privileged USB helper's socket refuses this user (a helper older than this Deck's)"
            );
            None
        }
        // Approved and turned on, and nothing answers: launchd does not
        // run it. Either way it is registered again once, like an older
        // helper.
        Err(QueryFailure::Unreachable(error)) => {
            tracing::warn!(
                target: crate::logging::target::USB,
                %error,
                "the privileged USB helper is approved but nothing answers its socket"
            );
            None
        }
    };
    let version = answer.as_ref().map_or(ComponentVersion::Absent, |answer| {
        ComponentVersion::check(answer.info.as_ref(), BUNDLED_HELPER_VERSION)
    });
    let old_pid = answer.and_then(|answer| answer.pid);
    let repository = crate::ui::app::config_repository_for_process();
    let attempted = arcen_deck_core::config::usb_component_restarted_for(&repository);
    match version.restart(attempted.as_deref(), BUNDLED_HELPER_VERSION) {
        ComponentRestart::Nothing => {
            if let ComponentVersion::Newer { running } = &version {
                tracing::info!(
                    target: crate::logging::target::USB,
                    running = %running,
                    bundled = BUNDLED_HELPER_VERSION,
                    "the privileged USB helper is newer than this Deck's; leaving it"
                );
            }
            *check = Some(version);
            Ok(())
        }
        ComponentRestart::AlreadyTried => {
            let line = stuck_line(&version);
            // An absent helper is a failure the user must act on, logged
            // at the level every logging profile keeps.
            if version == ComponentVersion::Absent {
                tracing::error!(
                    target: crate::logging::target::USB,
                    bundled = BUNDLED_HELPER_VERSION,
                    "the privileged USB helper is approved and still not running after it was registered again for this version: {line}"
                );
            } else {
                tracing::warn!(
                    target: crate::logging::target::USB,
                    running = ?version,
                    bundled = BUNDLED_HELPER_VERSION,
                    "the privileged USB helper is still not current after a restart for this version: {line}"
                );
            }
            *check = Some(version);
            Err(line)
        }
        ComponentRestart::Restart => {
            tracing::warn!(
                target: crate::logging::target::USB,
                running = ?version,
                bundled = BUNDLED_HELPER_VERSION,
                "the privileged USB helper is outdated; registering the bundled one again"
            );
            if let Err(error) = arcen_deck_core::config::record_usb_component_restart(
                &repository,
                BUNDLED_HELPER_VERSION,
            ) {
                tracing::warn!(
                    target: crate::logging::target::USB,
                    %error,
                    "the helper restart could not be recorded"
                );
            }
            let (outcome, result) = restart_helper(socket, version, before, old_pid);
            *check = outcome;
            result
        }
    }
}

/// Settings' line for a helper the Deck could not bring up to date.
fn stuck_line(version: &ComponentVersion) -> String {
    version
        .stuck_state()
        .map(|state| state.guidance(DeckPlatform::MacOs))
        .unwrap_or_default()
}

/// Registers the daemon right after it was unregistered, retrying every
/// second for up to [`REGISTER_RETRY`] while macOS still refuses to
/// bootstrap it. Returns the state it was left in.
fn register_again() -> HelperInstallState {
    let started = std::time::Instant::now();
    let mut attempts = 0_u32;
    loop {
        attempts += 1;
        let failure = match register() {
            Ok(state)
                if state.is_ready() || matches!(state, HelperInstallState::RequiresApproval) =>
            {
                tracing::info!(
                    target: crate::logging::target::USB,
                    attempts,
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    state = ?state,
                    "the privileged USB helper was registered again"
                );
                return state;
            }
            Ok(state) => format!("{state:?}"),
            Err(error) => error,
        };
        if started.elapsed() >= REGISTER_RETRY {
            tracing::error!(
                target: crate::logging::target::USB,
                attempts,
                error = %failure,
                "the privileged USB helper could not be registered again"
            );
            return install_state();
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

/// Whether this user's Deck may check the helper's version and restart it:
/// only while it holds the console, whom the helper serves. An unreadable
/// console owner counts as someone else's: no restart.
fn checks_version(console_owner: Option<u32>, me: u32) -> bool {
    console_owner == Some(me)
}

/// The uid that owns `/dev/console`, as the helper reads it.
fn console_owner_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/dev/console")
        .ok()
        .map(|metadata| metadata.uid())
}

fn current_uid() -> u32 {
    // SAFETY: `getuid` has no arguments and cannot fail.
    unsafe { libc::getuid() }
}

/// Asks the helper, again every 250 ms while nothing listens, for up to
/// `wait`.
fn query_within(socket: &str, wait: std::time::Duration) -> Result<QueryAnswer, QueryFailure> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        match crate::usb_helper_client::query(socket) {
            Err(QueryFailure::Unreachable(_)) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            other => return other,
        }
    }
}

/// What a re-registration left running when no new helper answered within
/// [`RESTART_WAIT`]: the old helper, if it still answers this user (only a
/// restart of the Mac replaces it), or nothing this Deck can use, which is
/// launchd refusing the job: macOS reports it enabled and does not start
/// it.
fn left_running(old: ComponentVersion, still_answers: bool) -> ComponentVersion {
    if still_answers && !matches!(old, ComponentVersion::Absent) {
        old
    } else {
        ComponentVersion::Absent
    }
}

/// Unregisters and registers the daemon, waits for launchd to replace the
/// old helper (its socket is bound again, read without connecting, since a
/// helper from before device requests captures a tablet on any connection),
/// then asks the new one once. The outcome is `None` when the daemon now
/// waits for the user: the next check, once it is approved, asks again.
/// No new helper at all, and none answering, is
/// [`ComponentVersion::Absent`]: Settings says macOS does not start it, and
/// how to repair that.
fn restart_helper(
    socket: &str,
    outdated: ComponentVersion,
    before: Option<(u64, u64)>,
    old_pid: Option<i32>,
) -> (Option<ComponentVersion>, Result<(), String>) {
    if let Err(error) = unregister() {
        tracing::warn!(target: crate::logging::target::USB, %error, "helper unregister failed");
    }
    let state = register_again();
    if !state.is_ready() {
        // Approval again, or not registered: Settings shows that state
        // and its one action.
        tracing::warn!(
            target: crate::logging::target::USB,
            state = ?state,
            "the re-registered privileged USB helper needs the user"
        );
        return (None, Err(state.guidance()));
    }
    let deadline = std::time::Instant::now() + RESTART_WAIT;
    let mut version = None;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(500));
        let now = crate::usb_helper_client::socket_identity(socket);
        if now.is_none() || now == before {
            continue;
        }
        // A new socket: connect until it listens, and take its first answer.
        let Ok(answer) = crate::usb_helper_client::query(socket) else {
            continue;
        };
        if old_pid.is_some() && answer.pid == old_pid {
            break;
        }
        version = Some(ComponentVersion::check(
            answer.info.as_ref(),
            BUNDLED_HELPER_VERSION,
        ));
        break;
    }
    let version = version.unwrap_or_else(|| {
        let still_answers = crate::usb_helper_client::query(socket).is_ok();
        left_running(outdated, still_answers)
    });
    if version == ComponentVersion::Absent {
        tracing::error!(
            target: crate::logging::target::USB,
            bundled = BUNDLED_HELPER_VERSION,
            "the privileged USB helper was registered again and macOS did not start it; its \
             Background Task Management record may be damaged"
        );
    }
    if version.stuck_state().is_none() {
        tracing::info!(
            target: crate::logging::target::USB,
            version = ?version,
            "the privileged USB helper was restarted"
        );
        return (Some(version), Ok(()));
    }
    let line = stuck_line(&version);
    tracing::warn!(target: crate::logging::target::USB, "{line}");
    (Some(version), Err(line))
}

/// Lets the next [`ensure_current_helper`] ask again (Check again).
pub fn forget_version_check() {
    *VERSION_CHECK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

/// Opens the Login Items pane so the user can approve a pending daemon.
pub fn open_login_items_settings() {
    if !helper_supported() {
        return;
    }
    // SAFETY: a class method with no arguments that only presents system UI.
    unsafe { SMAppService::openSystemSettingsLoginItems() };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundled_helper_is_versioned_with_the_deck() {
        let helper = include_str!("../usb-helper/Cargo.toml");
        assert!(
            helper
                .lines()
                .any(|line| line == format!("version = \"{BUNDLED_HELPER_VERSION}\"")),
            "the helper's version must be the Deck's ({BUNDLED_HELPER_VERSION})"
        );
    }

    #[test]
    fn a_deck_that_does_not_hold_the_console_never_checks_or_restarts_the_helper() {
        // The helper does not answer it (an older one cannot), which would
        // read as outdated or absent and restart the console user's daemon.
        assert!(!checks_version(Some(502), 501));
        assert!(!checks_version(Some(0), 501), "the login window holds it");
        assert!(!checks_version(None, 501), "unreadable: no restart");
        assert!(checks_version(Some(501), 501));
    }

    #[test]
    fn a_helper_that_did_not_come_back_is_absent_unless_the_old_one_still_answers() {
        let older = ComponentVersion::Outdated {
            running: Some("0.22.2".to_owned()),
        };
        assert_eq!(left_running(older.clone(), true), older);
        assert_eq!(left_running(older, false), ComponentVersion::Absent);
        assert_eq!(
            left_running(ComponentVersion::Absent, true),
            ComponentVersion::Absent
        );
        assert_eq!(
            left_running(ComponentVersion::Absent, false),
            ComponentVersion::Absent
        );
    }

    #[test]
    fn every_state_has_actionable_guidance() {
        for state in [
            HelperInstallState::Enabled,
            HelperInstallState::RequiresApproval,
            HelperInstallState::NotRegistered,
            HelperInstallState::NotFound,
            HelperInstallState::UnsupportedOs,
            HelperInstallState::Unknown(42),
        ] {
            assert!(
                !state.guidance().is_empty(),
                "state {state:?} must explain itself to the user"
            );
        }
    }

    #[test]
    fn only_enabled_is_ready() {
        assert!(HelperInstallState::Enabled.is_ready());
        for state in [
            HelperInstallState::RequiresApproval,
            HelperInstallState::NotRegistered,
            HelperInstallState::NotFound,
            HelperInstallState::UnsupportedOs,
            HelperInstallState::Unknown(0),
        ] {
            assert!(
                !state.is_ready(),
                "{state:?} must not be treated as ready for Hard USB"
            );
        }
    }

    #[test]
    fn the_deck_shows_the_shared_component_wording() {
        for state in [
            HelperInstallState::Enabled,
            HelperInstallState::RequiresApproval,
            HelperInstallState::NotRegistered,
            HelperInstallState::NotFound,
            HelperInstallState::UnsupportedOs,
            HelperInstallState::Unknown(9),
        ] {
            let shared = state.component_state();
            assert_eq!(state.guidance(), shared.guidance(DeckPlatform::MacOs));
            assert_eq!(
                state.action_label(),
                shared.action_label(DeckPlatform::MacOs)
            );
            assert_eq!(state.is_ready(), shared.is_ready(), "{state:?}");
        }
    }

    #[test]
    fn requires_approval_points_at_login_items() {
        assert!(HelperInstallState::RequiresApproval
            .guidance()
            .contains("Login Items"));
    }

    #[test]
    fn not_found_is_treated_exactly_like_not_registered() {
        // macOS reports a never-registered daemon as NotFound, because
        // BackgroundTaskManagement answers "record not found" — verified in the
        // system log, where `Setting up BundleProgram keys` succeeds moments
        // before status 3 is returned. So NotFound must not be described as a
        // missing helper, and must lead to the same action: register it.
        assert_eq!(
            HelperInstallState::NotFound.guidance(),
            HelperInstallState::NotRegistered.guidance()
        );
        assert!(!HelperInstallState::NotFound.is_ready());
        assert_eq!(
            HelperInstallState::NotFound.action(),
            HelperAction::Install,
            "a never-registered daemon must offer installation, not a dead end"
        );
        assert_eq!(
            HelperInstallState::NotFound.action_label(),
            HelperInstallState::NotRegistered.action_label()
        );
    }

    #[test]
    fn every_state_offers_a_labelled_control() {
        for state in [
            HelperInstallState::Enabled,
            HelperInstallState::RequiresApproval,
            HelperInstallState::NotRegistered,
            HelperInstallState::NotFound,
            HelperInstallState::UnsupportedOs,
            HelperInstallState::Unknown(7),
        ] {
            assert!(
                !state.action_label().is_empty(),
                "state {state:?} must give its control a label"
            );
        }
    }

    /// The control must never offer an install that cannot help. A pending
    /// daemon is already registered — registering again does not clear the
    /// approval, so only Login Items can.
    #[test]
    fn requires_approval_sends_the_user_to_login_items() {
        assert_eq!(
            HelperInstallState::RequiresApproval.action(),
            HelperAction::Approve
        );
    }

    /// An installed helper still needs a way to be re-read: approval can be
    /// revoked in System Settings while Deck is running.
    #[test]
    fn enabled_still_offers_a_recheck() {
        assert_eq!(HelperInstallState::Enabled.action(), HelperAction::Recheck);
    }

    /// Only states that are genuinely not registered may offer installation,
    /// so the control cannot invite a redundant admin prompt.
    #[test]
    fn install_is_offered_only_when_registration_is_missing() {
        for state in [
            HelperInstallState::Enabled,
            HelperInstallState::RequiresApproval,
            HelperInstallState::UnsupportedOs,
            HelperInstallState::Unknown(0),
        ] {
            assert_ne!(
                state.action(),
                HelperAction::Install,
                "{state:?} is already registered; installing again cannot help"
            );
        }
    }

    /// On macOS 12 nothing can be installed, so the control must neither offer
    /// an install nor send the user to a Login Items pane that cannot help.
    #[test]
    fn unsupported_os_explains_itself_and_offers_no_install() {
        let state = HelperInstallState::UnsupportedOs;
        assert!(!state.is_ready());
        assert_eq!(state.action(), HelperAction::Recheck);
        assert!(state.guidance().contains("macOS 13"));
        assert!(state.action_label().contains("macOS 13"));
    }
}
