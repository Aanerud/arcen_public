// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The default desktop of a remote-first sign-in
//! (`platform.session.default_desktop`): the Linux adapter.
//!
//! Every decision is `arcen_session::console_session::account_desktop`'s.
//! This module reads the account's AccountsService record and templates,
//! the record of what Arcen applied before and, without the setting, the
//! configuration of another remote-desktop product's agent that
//! `platform.session.default_desktop_from` names, and carries out an `Apply`
//! through AccountsService's own D-Bus interface (`SetXSession`,
//! `SetSession`), as the login screen's session menu does, so the running
//! `accounts-daemon` and GDM see it. It never edits AccountsService's files.

use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::time::Duration;

use arcen_session::console_session::account_desktop::{
    self as policy, AccountChoice, DefaultDesktop, DefaultDesktopDecision, DesktopId,
    OtherProductAgent,
};

use crate::logging::target;

/// AccountsService records and templates are small; anything larger is
/// not one.
const MAX_RECORD_BYTES: u64 = 64 * 1024;
const DBUS_TIMEOUT: Duration = Duration::from_secs(5);

/// What [`prepare`] found and did for one sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Prepared {
    /// The setting, else the desktop another remote-desktop product starts.
    pub(crate) default: Option<DefaultDesktop>,
    pub(crate) choice: AccountChoice,
    pub(crate) decision: DefaultDesktopDecision,
    /// An `Apply` that AccountsService refused or that could not be asked.
    pub(crate) failed: bool,
}

impl Prepared {
    /// Stable token for logs and the launcher's response.
    pub(crate) fn token(&self) -> &'static str {
        if self.failed {
            "default_not_applied"
        } else {
            self.decision.token()
        }
    }
}

fn read_small(path: &Path) -> Option<String> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_RECORD_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// A user name that is one path component.
fn plain_name(username: &str) -> bool {
    !username.is_empty()
        && username.len() <= 256
        && username != "."
        && username != ".."
        && !username.contains(['/', '\0'])
}

/// The desktop ids installed in `/usr/share/xsessions`.
pub(crate) fn installed() -> Vec<String> {
    let names: Vec<String> = std::fs::read_dir(policy::XSESSIONS_DIR)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    policy::installed_desktops(&names)
}

/// Another remote-desktop product's agent, when its configuration file at
/// `path` (`platform.session.default_desktop_from`) is a readable regular
/// file; `None` while it is not installed.
fn other_product_agent_at(path: &Path) -> Option<OtherProductAgent> {
    // The administrator named it, so a link the agent's package made is
    // followed.
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > policy::AGENT_CONF_MAX_BYTES {
        tracing::warn!(target: target::SESSION, path = %path.display(), "another remote-desktop product's agent configuration is not a small regular file; its desktop is not used");
        return None;
    }
    match std::fs::read(path) {
        Ok(bytes) => Some(OtherProductAgent::from_conf(&String::from_utf8_lossy(
            &bytes,
        ))),
        Err(error) => {
            tracing::warn!(target: target::SESSION, path = %path.display(), %error, "another remote-desktop product's agent configuration could not be read; its desktop is not used");
            None
        }
    }
}

fn template_sessions() -> Vec<String> {
    let mut sessions = Vec::new();
    for dir in policy::ACCOUNTS_TEMPLATE_DIRS {
        for template in policy::ACCOUNTS_TEMPLATES {
            if let Some(session) = read_small(&Path::new(dir).join(template))
                .as_deref()
                .and_then(policy::record_session)
            {
                if !sessions.contains(&session) {
                    sessions.push(session);
                }
            }
        }
    }
    sessions
}

fn applied_path(uid: u32) -> std::path::PathBuf {
    Path::new(policy::APPLIED_DIR).join(uid.to_string())
}

fn applied_for(uid: u32) -> Option<String> {
    read_small(&applied_path(uid))
        .as_deref()
        .and_then(policy::applied_record)
}

/// Records, root-only, the default applied to `uid`.
fn record_applied(uid: u32, desktop: &DesktopId) -> Result<(), String> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(policy::APPLIED_DIR)
        .map_err(|error| format!("{}: {error}", policy::APPLIED_DIR))?;
    let path = applied_path(uid);
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&temporary);
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&temporary)?;
        writeln!(file, "{desktop}")?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("{}: {error}", path.display()));
    }
    Ok(())
}

/// Sets the account's desktop through AccountsService, as the login
/// screen's session menu does.
async fn set_account_desktop(username: &str, desktop: &DesktopId) -> Result<(), String> {
    let connection = zbus::Connection::system()
        .await
        .map_err(|error| format!("system bus: {error}"))?;
    let reply = connection
        .call_method(
            Some("org.freedesktop.Accounts"),
            "/org/freedesktop/Accounts",
            Some("org.freedesktop.Accounts"),
            "FindUserByName",
            &(username,),
        )
        .await
        .map_err(|error| format!("FindUserByName: {error}"))?;
    let user: zbus::zvariant::OwnedObjectPath = reply
        .body()
        .deserialize()
        .map_err(|error| format!("FindUserByName: {error}"))?;
    connection
        .call_method(
            Some("org.freedesktop.Accounts"),
            &user,
            Some("org.freedesktop.Accounts.User"),
            "SetXSession",
            &(desktop.as_str(),),
        )
        .await
        .map_err(|error| format!("SetXSession: {error}"))?;
    // `Session` (AccountsService 0.6.50 and later) is what GDM reads first.
    match connection
        .call_method(
            Some("org.freedesktop.Accounts"),
            &user,
            Some("org.freedesktop.Accounts.User"),
            "SetSession",
            &(desktop.as_str(),),
        )
        .await
    {
        Ok(_) => Ok(()),
        Err(zbus::Error::MethodError(name, _, _))
            if name.as_str() == "org.freedesktop.DBus.Error.UnknownMethod" =>
        {
            Ok(())
        }
        Err(error) => Err(format!("SetSession: {error}")),
    }
}

/// Before a remote-first sign-in (or Arcen's own login session): gives an
/// account without a desktop choice of its own the configured default, or
/// without one the desktop the agent configured at `agent_conf`
/// (`platform.session.default_desktop_from`) would start.
pub(crate) async fn prepare(
    username: &str,
    uid: u32,
    setting: Option<&DesktopId>,
    agent_conf: Option<&Path>,
) -> Prepared {
    if !plain_name(username) {
        return Prepared {
            default: None,
            choice: AccountChoice::None,
            decision: DefaultDesktopDecision::Keep(policy::KeepReason::NoSetting),
            failed: false,
        };
    }
    let record = read_small(&Path::new(policy::ACCOUNTS_USER_DIR).join(username));
    let current = record.as_deref().and_then(policy::record_session);
    let applied = applied_for(uid);
    let choice =
        policy::account_choice(record.as_deref(), &template_sessions(), applied.as_deref());
    let installed = installed();
    // The administrator's setting wins; the other product is read only
    // without it.
    let other_product = match (setting, agent_conf) {
        (None, Some(path)) => other_product_agent_at(path),
        _ => None,
    };
    let default = policy::default_desktop(setting, other_product.as_ref(), &installed);
    let decision = policy::decide(default.as_ref(), &choice, current.as_deref(), &installed);
    let mut failed = false;
    if let DefaultDesktopDecision::Apply(DefaultDesktop { desktop, .. }) = &decision {
        match tokio::time::timeout(DBUS_TIMEOUT, set_account_desktop(username, desktop)).await {
            Ok(Ok(())) => {
                if let Err(error) = record_applied(uid, desktop) {
                    tracing::warn!(target: target::SESSION, %error, "the applied default desktop could not be recorded; a later sign-in may apply it again");
                }
            }
            Ok(Err(error)) => {
                failed = true;
                tracing::warn!(target: target::SESSION, %error, desktop = %desktop, "AccountsService did not take the default desktop; the account's own setting stays");
            }
            Err(_) => {
                failed = true;
                tracing::warn!(target: target::SESSION, desktop = %desktop, "AccountsService did not answer; the account's own setting stays");
            }
        }
    }
    tracing::info!(
        target: target::SESSION,
        username,
        default_desktop = %default.as_ref().map_or("", |default| default.desktop.as_str()),
        default_source = default.as_ref().map_or("none", |default| default.source.token()),
        other_product_desktop_session = match (agent_conf, &other_product) {
            (None, _) => "not_configured",
            (Some(_), None) if setting.is_some() => "not_read",
            (Some(_), None) => "not_installed",
            (Some(_), Some(agent)) => agent.desktop_session().unwrap_or(""),
        },
        account_desktop = current.as_deref().unwrap_or(""),
        decision = if failed { "default_not_applied" } else { decision.token() },
        "default desktop for this sign-in"
    );
    Prepared {
        default,
        choice,
        decision,
        failed,
    }
}

/// The desktop a session runs: what logind recorded (`DESKTOP=`), else
/// `XDG_SESSION_DESKTOP` of the user's processes in its scope (GDM 40
/// records none). Only a plain desktop id is reported.
pub(crate) fn session_desktop(session_id: &str, uid: u32) -> Option<String> {
    if session_id.is_empty() || !session_id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    read_small(&Path::new("/run/systemd/sessions").join(session_id))
        .and_then(|record| {
            record
                .lines()
                .find_map(|line| line.strip_prefix("DESKTOP=").map(str::to_owned))
        })
        .or_else(|| super::console::session_environ_desktop(session_id, uid))
        .and_then(|desktop| DesktopId::parse(&desktop))
        .map(|desktop| desktop.as_str().to_owned())
}

/// At Pier start: a configured default desktop that is not installed is
/// never applied; say so once. Without one, name the desktop the agent
/// `platform.session.default_desktop_from` names would give.
pub fn check_at_start(setting: Option<&DesktopId>, agent_conf: Option<&Path>) {
    let installed = installed();
    let Some(setting) = setting else {
        let Some(path) = agent_conf else {
            return;
        };
        match other_product_agent_at(path).map(|agent| (agent.desktop(&installed), agent)) {
            Some((Some(desktop), _)) => tracing::info!(
                target: target::SESSION,
                default_desktop = %desktop,
                default_source = "other_product",
                agent_conf = %path.display(),
                "remote-first sign-ins give accounts without a desktop choice the desktop the other remote-desktop product starts"
            ),
            Some((None, agent)) => tracing::warn!(
                target: target::SESSION,
                agent_conf = %path.display(),
                desktop_session = agent.desktop_session().unwrap_or(""),
                installed = %installed.join(","),
                "the desktop the other remote-desktop product starts is not an X session entry in /usr/share/xsessions; accounts keep their own desktop"
            ),
            None => tracing::info!(
                target: target::SESSION,
                agent_conf = %path.display(),
                "platform.session.default_desktop_from names no agent configuration on this host; accounts keep their own desktop until it is installed"
            ),
        }
        return;
    };
    if agent_conf.is_some() {
        tracing::info!(target: target::SESSION, "platform.session.default_desktop is set, so platform.session.default_desktop_from is not used");
    }
    if installed.iter().any(|id| id == setting.as_str()) {
        tracing::info!(target: target::SESSION, default_desktop = %setting, "remote-first sign-ins give accounts without a desktop choice this desktop");
    } else {
        tracing::warn!(
            target: target::SESSION,
            default_desktop = %setting,
            installed = %installed.join(","),
            "platform.session.default_desktop names no X session entry in /usr/share/xsessions; accounts keep their own desktop"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_user_names_name_a_record() {
        assert!(plain_name("someone"));
        assert!(plain_name("user@example.internal"));
        for bad in ["", ".", "..", "a/b", "../etc/passwd", "a\0b"] {
            assert!(!plain_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_session_desktop_is_read_only_for_a_plain_session_id() {
        assert_eq!(session_desktop("../x", 4_000_000_001), None);
        assert_eq!(session_desktop("", 4_000_000_001), None);
    }

    #[tokio::test]
    async fn without_a_setting_nothing_is_changed() {
        let missing = std::env::temp_dir().join(format!(
            "arcen-other-product-absent-{}.conf",
            std::process::id()
        ));
        let prepared = prepare(
            "arcen-test-no-such-account",
            4_000_000_001,
            None,
            Some(&missing),
        )
        .await;
        assert_eq!(prepared.token(), "no_default_desktop");
        assert_eq!(prepared.default, None);
        assert_eq!(prepared.choice, AccountChoice::None);
        assert!(!prepared.failed);
    }

    struct ConfDir(std::path::PathBuf);

    impl ConfDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("arcen-other-product-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("conf dir");
            Self(dir)
        }

        fn write(&self, text: &str) -> std::path::PathBuf {
            let path = self.0.join("agent.conf");
            std::fs::write(&path, text).expect("conf");
            path
        }
    }

    impl Drop for ConfDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_other_products_configuration_is_read_only_from_a_small_file() {
        let dir = ConfDir::new("read");
        assert_eq!(
            other_product_agent_at(&dir.write("agent.desktop_session = \n"))
                .expect("installed")
                .desktop_session(),
            None
        );
        assert_eq!(
            other_product_agent_at(&dir.write("agent.desktop_session = gnome-classic\n"))
                .expect("installed")
                .desktop_session(),
            Some("gnome-classic")
        );
        assert_eq!(
            other_product_agent_at(&dir.write("agent.desktop_session = gnome\n"))
                .expect("installed")
                .desktop_session(),
            Some("gnome")
        );
        // Not installed, not a file, too large.
        assert_eq!(other_product_agent_at(&dir.0.join("absent.conf")), None);
        assert_eq!(other_product_agent_at(&dir.0), None);
        let large = "#".repeat(usize::try_from(policy::AGENT_CONF_MAX_BYTES).unwrap() + 1);
        assert_eq!(other_product_agent_at(&dir.write(&large)), None);
    }

    #[tokio::test]
    async fn the_setting_is_used_and_the_other_product_is_not_read() {
        let dir = ConfDir::new("setting");
        let conf = dir.write("agent.desktop_session = gnome\n");
        let setting = DesktopId::parse("arcen-test-not-installed").expect("id");
        let prepared = prepare(
            "arcen-test-no-such-account",
            4_000_000_001,
            Some(&setting),
            Some(&conf),
        )
        .await;
        assert_eq!(
            prepared.default,
            Some(DefaultDesktop {
                desktop: setting,
                source: policy::DefaultSource::Setting,
            })
        );
        assert_eq!(prepared.token(), "default_desktop_not_installed");
    }

    /// Lab proof on a host with GNOME Classic in `/usr/share/xsessions` and
    /// a throwaway account with no AccountsService record
    /// (`ARCEN_DESKTOP_FROM_ACCOUNT`, `ARCEN_DESKTOP_FROM_UID`): an agent configuration with
    /// an empty desktop session gives it the desktop that product starts,
    /// through AccountsService. Remove the account's records afterwards.
    #[tokio::test]
    #[ignore = "lab only: root, AccountsService and a throwaway account; changes that account's desktop"]
    async fn native_the_other_products_desktop_is_applied_through_accounts_service() {
        let account =
            std::env::var("ARCEN_DESKTOP_FROM_ACCOUNT").expect("ARCEN_DESKTOP_FROM_ACCOUNT");
        let uid: u32 = std::env::var("ARCEN_DESKTOP_FROM_UID")
            .expect("ARCEN_DESKTOP_FROM_UID")
            .parse()
            .expect("uid");
        let conf_text = std::env::var("ARCEN_DESKTOP_FROM_CONF")
            .unwrap_or_else(|_| "agent.desktop_session = \n".to_owned());
        let expected =
            std::env::var("ARCEN_DESKTOP_FROM_EXPECT").expect("ARCEN_DESKTOP_FROM_EXPECT");
        let dir = ConfDir::new("live");
        let conf = dir.write(&conf_text);
        let prepared = prepare(&account, uid, None, Some(&conf)).await;
        eprintln!(
            "decision={} default={:?} choice={:?}",
            prepared.token(),
            prepared.default,
            prepared.choice
        );
        assert_eq!(prepared.token(), "other_product_default");
        let record = read_small(&Path::new(policy::ACCOUNTS_USER_DIR).join(&account))
            .expect("AccountsService record");
        assert_eq!(
            policy::record_session(&record).as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(applied_for(uid).as_deref(), Some(expected.as_str()));
        let again = prepare(&account, uid, None, Some(&conf)).await;
        assert_eq!(again.token(), "already_default");
        let chosen = policy::login_session_desktop(
            &again.choice,
            &again.decision,
            again.default.as_ref(),
            "gnome",
        );
        assert_eq!(chosen, expected);
    }
}
