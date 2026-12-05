// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The desktop a remote-first sign-in starts for an account that never
//! chose one (`platform.session.default_desktop`).
//!
//! A display manager starts the desktop the account's settings name
//! (`AccountsService` `Session`/`XSession`). An account that never chose one
//! carries its distribution's template value (`Session=gnome` on Enterprise
//! Linux), so a sign-in from a Deck while nobody is at the desk starts that
//! desktop, which may not be the one the workstation's users know (GNOME
//! Classic, say). An administrator may name the desktop such accounts get.
//! Arcen then records it in the account's settings before the login screen
//! takes the sign-in — as the person would by choosing it on the login
//! screen — and only when the account has no choice of its own:
//!
//! - no `AccountsService` record, no session in it, or the template's value:
//!   no choice, the default is applied;
//! - the value Arcen applied before (kept in [`APPLIED_DIR`]): applied
//!   again only when the administrator changed the setting since;
//! - anything else, including the template's value chosen again after
//!   Arcen applied the default, is the account's own choice and is never
//!   changed.
//!
//! Without that setting, on a workstation where another remote-desktop
//! product's agent is installed and the administrator names its
//! configuration (`platform.session.default_desktop_from`), the default is
//! the desktop that product starts ([`OtherProductAgent`]), so a sign-in
//! from a Deck looks the same as one through that product. Arcen carries
//! no product's name or file locations of its own; the administrator's
//! setting and the account's own choice always win.
//!
//! The same decision gives the desktop of Arcen's own login session on a
//! host without a display manager. This module holds what needs no
//! operating system: the setting, the record and template readers and the
//! decision.

/// `AccountsService`'s per-account records (`[User]` with `Session=` and
/// `XSession=`).
pub const ACCOUNTS_USER_DIR: &str = "/var/lib/AccountsService/users";

/// `AccountsService`'s account templates, the administrator's first.
pub const ACCOUNTS_TEMPLATE_DIRS: [&str; 2] = [
    "/etc/accountsservice/user-templates",
    "/usr/share/accountsservice/user-templates",
];

/// The templates `AccountsService` gives new accounts (`administrator` for
/// accounts in the administrators' group).
pub const ACCOUNTS_TEMPLATES: [&str; 2] = ["standard", "administrator"];

/// Where Arcen keeps, per uid, the default desktop it applied (root-only).
pub const APPLIED_DIR: &str = "/var/lib/arcen/default-desktop";

/// Where X session entries are installed; a desktop id is the file name of
/// an entry without `.desktop`.
pub const XSESSIONS_DIR: &str = "/usr/share/xsessions";

/// Longest desktop id accepted.
pub const MAX_DESKTOP_ID_LEN: usize = 64;

/// A desktop id (`gnome-classic`, `gnome-xorg`): the name of an X session
/// entry without `.desktop`. ASCII letters, digits, `.`, `_` and `-`, not
/// starting with `.` or `-`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopId(String);

impl DesktopId {
    /// `None` for anything but a plain id.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let valid = !text.is_empty()
            && text.len() <= MAX_DESKTOP_ID_LEN
            && !text.starts_with(['.', '-'])
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
        valid.then(|| Self(text.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for DesktopId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The desktop ids installed, from the file names in [`XSESSIONS_DIR`],
/// sorted.
#[must_use]
pub fn installed_desktops<S: AsRef<str>>(file_names: &[S]) -> Vec<String> {
    let mut ids: Vec<String> = file_names
        .iter()
        .filter_map(|name| name.as_ref().strip_suffix(".desktop"))
        .filter_map(DesktopId::parse)
        .map(|id| id.0)
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// The session an `AccountsService` record (or template) names: `Session=`,
/// else `XSession=`, in its `[User]` group; `None` when it names none.
#[must_use]
pub fn record_session(text: &str) -> Option<String> {
    let mut in_user = false;
    let mut session = None;
    let mut x_session = None;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_user = line == "[User]";
            continue;
        }
        if !in_user {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            match key.trim() {
                "Session" => session = Some(value.to_owned()),
                "XSession" => x_session = Some(value.to_owned()),
                _ => {}
            }
        }
    }
    session.or(x_session)
}

/// The setting in an agent's configuration that names the desktop it
/// starts: `desktop_session`, alone or after a prefix
/// (`<prefix>.desktop_session`); its value is an entry in
/// [`XSESSIONS_DIR`].
pub const AGENT_DESKTOP_KEY: &str = "desktop_session";

/// The desktop such an agent prefers when [`AGENT_DESKTOP_KEY`] is empty, if
/// installed; otherwise it starts the first entry in [`XSESSIONS_DIR`] in
/// alphabetical order (its published configuration guide).
pub const AGENT_PREFERRED_DESKTOP: &str = "kde-plasma";

/// An agent's configuration file is a few kilobytes; anything larger is not
/// one.
pub const AGENT_CONF_MAX_BYTES: u64 = 256 * 1024;

/// Longest `platform.session.default_desktop_from` path accepted.
pub const AGENT_CONF_PATH_MAX: usize = 4096;

/// Whether `path` can name an agent's configuration file
/// (`platform.session.default_desktop_from`): absolute, without `..`
/// components or control characters.
#[must_use]
pub fn valid_agent_conf_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= AGENT_CONF_PATH_MAX
        && !path.chars().any(char::is_control)
        && !path.split('/').any(|component| component == "..")
}

fn is_agent_desktop_key(key: &str) -> bool {
    key == AGENT_DESKTOP_KEY
        || key
            .strip_suffix(AGENT_DESKTOP_KEY)
            .is_some_and(|prefix| prefix.len() > 1 && prefix.ends_with('.'))
}

/// Another remote-desktop product's installed agent, as far as the desktop
/// it starts for a user who has none running.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OtherProductAgent {
    /// [`AGENT_DESKTOP_KEY`]'s value; `None` when absent or empty.
    desktop_session: Option<String>,
}

impl OtherProductAgent {
    /// The agent whose configuration file reads `text`: `key = value`
    /// lines, `#` and `;` comments; the last value of the key counts.
    #[must_use]
    pub fn from_conf(text: &str) -> Self {
        let mut desktop_session = None;
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with(['#', ';']) {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if !is_agent_desktop_key(key.trim()) {
                continue;
            }
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|inner| inner.strip_suffix('"'))
                .or_else(|| {
                    value
                        .strip_prefix('\'')
                        .and_then(|inner| inner.strip_suffix('\''))
                })
                .unwrap_or(value)
                .trim();
            desktop_session = (!value.is_empty()).then(|| value.to_owned());
        }
        Self { desktop_session }
    }

    /// The configured desktop session, as written; `None` when unset.
    #[must_use]
    pub fn desktop_session(&self) -> Option<&str> {
        self.desktop_session.as_deref()
    }

    /// The desktop the agent starts, when it is an installed X session
    /// entry: the configured one (`gnome-classic`, `gnome-classic.desktop`
    /// or its path in [`XSESSIONS_DIR`]), else
    /// [`AGENT_PREFERRED_DESKTOP`], else the installed entry whose
    /// file name comes first in byte order. `None` when the configured one is not a plain
    /// installed entry: what the agent then starts is not known.
    #[must_use]
    pub fn desktop(&self, installed: &[String]) -> Option<DesktopId> {
        let is_installed = |id: &str| installed.iter().any(|entry| entry == id);
        if let Some(configured) = &self.desktop_session {
            let name = configured
                .strip_prefix(XSESSIONS_DIR)
                .and_then(|rest| rest.strip_prefix('/'))
                .unwrap_or(configured);
            let name = name.strip_suffix(".desktop").unwrap_or(name);
            return DesktopId::parse(name).filter(|id| is_installed(id.as_str()));
        }
        if is_installed(AGENT_PREFERRED_DESKTOP) {
            return DesktopId::parse(AGENT_PREFERRED_DESKTOP);
        }
        // By file name: `gnome-classic-xorg.desktop` comes before
        // `gnome.desktop` (`-` before `.`).
        installed
            .iter()
            .filter_map(|entry| DesktopId::parse(entry))
            .min_by_key(|id| format!("{id}.desktop"))
    }
}

/// Where a sign-in's default desktop comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultSource {
    /// `platform.session.default_desktop`.
    Setting,
    /// The desktop another remote-desktop product's agent starts.
    OtherProduct,
}

impl DefaultSource {
    /// Stable token for logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Setting => "setting",
            Self::OtherProduct => "other_product",
        }
    }
}

/// The default desktop for accounts without a choice of their own, and
/// where it comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultDesktop {
    pub desktop: DesktopId,
    pub source: DefaultSource,
}

/// The default desktop: the administrator's setting whenever there is one
/// (installed or not; [`decide`] keeps the account's desktop when it is
/// not), else the desktop another remote-desktop product's installed agent
/// (`platform.session.default_desktop_from`) starts, when that is an
/// installed entry; else none (the display manager's or
/// `platform.session.desktop`).
#[must_use]
pub fn default_desktop(
    setting: Option<&DesktopId>,
    other_product: Option<&OtherProductAgent>,
    installed: &[String],
) -> Option<DefaultDesktop> {
    if let Some(setting) = setting {
        return Some(DefaultDesktop {
            desktop: setting.clone(),
            source: DefaultSource::Setting,
        });
    }
    other_product
        .and_then(|agent| agent.desktop(installed))
        .map(|desktop| DefaultDesktop {
            desktop,
            source: DefaultSource::OtherProduct,
        })
}

/// What the account's settings say about its desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountChoice {
    /// No record, no session in it, or a template's value: no choice.
    None,
    /// The default Arcen applied, unchanged since.
    AppliedByArcen(String),
    /// The account's own choice.
    Chosen(String),
}

/// Classifies an account from its `AccountsService` record, the sessions the
/// templates give, and the default Arcen applied to it before.
#[must_use]
pub fn account_choice(
    record: Option<&str>,
    template_sessions: &[String],
    applied: Option<&str>,
) -> AccountChoice {
    let Some(current) = record.and_then(record_session) else {
        return AccountChoice::None;
    };
    match applied {
        Some(applied) if applied == current => AccountChoice::AppliedByArcen(current),
        None if template_sessions.contains(&current) => AccountChoice::None,
        // Anything else, including the template's value chosen again after
        // Arcen applied the default, the account chose.
        _ => AccountChoice::Chosen(current),
    }
}

/// Why the account's desktop is left as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepReason {
    /// `platform.session.default_desktop` is not set and no other
    /// remote-desktop product's desktop applies.
    NoSetting,
    /// The account chose its desktop.
    AccountChoice,
    /// The account already has the default.
    AlreadyDefault,
    /// The configured desktop is not installed.
    NotInstalled,
}

impl KeepReason {
    /// Stable token for logs and session truth.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::NoSetting => "no_default_desktop",
            Self::AccountChoice => "account_choice",
            Self::AlreadyDefault => "already_default",
            Self::NotInstalled => "default_desktop_not_installed",
        }
    }
}

/// What to do with the account's desktop setting before a sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultDesktopDecision {
    /// Record this desktop in the account's settings.
    Apply(DefaultDesktop),
    Keep(KeepReason),
}

impl DefaultDesktopDecision {
    /// Stable token for logs and session truth.
    #[must_use]
    pub const fn token(&self) -> &'static str {
        match self {
            Self::Apply(DefaultDesktop {
                source: DefaultSource::Setting,
                ..
            }) => "default_applied",
            Self::Apply(DefaultDesktop {
                source: DefaultSource::OtherProduct,
                ..
            }) => "other_product_default",
            Self::Keep(reason) => reason.token(),
        }
    }
}

/// The decision for one account. `default` is [`default_desktop`]'s;
/// `installed` are the desktop ids [`installed_desktops`] found.
#[must_use]
pub fn decide(
    default: Option<&DefaultDesktop>,
    choice: &AccountChoice,
    current: Option<&str>,
    installed: &[String],
) -> DefaultDesktopDecision {
    use DefaultDesktopDecision::{Apply, Keep};
    let Some(default) = default else {
        return Keep(KeepReason::NoSetting);
    };
    let setting = &default.desktop;
    match choice {
        AccountChoice::Chosen(_) => return Keep(KeepReason::AccountChoice),
        AccountChoice::AppliedByArcen(applied) if applied == setting.as_str() => {
            return Keep(KeepReason::AlreadyDefault);
        }
        AccountChoice::AppliedByArcen(_) | AccountChoice::None => {}
    }
    if !installed.iter().any(|id| id == setting.as_str()) {
        return Keep(KeepReason::NotInstalled);
    }
    if *choice == AccountChoice::None && current == Some(setting.as_str()) {
        return Keep(KeepReason::AlreadyDefault);
    }
    Apply(default.clone())
}

/// The desktop Arcen's own login session starts (a host without a display
/// manager): the account's setting as GDM would start it (its own choice,
/// or a default Arcen applied before), else the default the decision
/// applies or finds, else `configured` (`platform.session.desktop`).
#[must_use]
pub fn login_session_desktop(
    choice: &AccountChoice,
    decision: &DefaultDesktopDecision,
    default: Option<&DefaultDesktop>,
    configured: &str,
) -> String {
    match (choice, decision) {
        (AccountChoice::Chosen(desktop), _)
        | (AccountChoice::AppliedByArcen(desktop), DefaultDesktopDecision::Keep(_)) => {
            desktop.clone()
        }
        (_, DefaultDesktopDecision::Apply(default)) => default.desktop.as_str().to_owned(),
        (_, DefaultDesktopDecision::Keep(KeepReason::AlreadyDefault)) => default.map_or_else(
            || configured.to_owned(),
            |default| default.desktop.as_str().to_owned(),
        ),
        _ => configured.to_owned(),
    }
}

/// The record Arcen keeps in [`APPLIED_DIR`] for an account: the desktop
/// it applied.
#[must_use]
pub fn applied_record(text: &str) -> Option<String> {
    let line = text.lines().next()?.trim();
    DesktopId::parse(line).map(|id| id.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORD: &str = "[com.redhat.AccountsServiceUser.System]\nid='rocky'\n\n[User]\nSession=gnome\nIcon=/home/u/.face\nSystemAccount=false\n";
    const TEMPLATE: &str = "# defaults\n[Template]\nEnvironmentFiles=/etc/os-release;\n\n[User]\nSession=gnome\nIcon=${HOME}/.face\n";

    fn id(text: &str) -> DesktopId {
        DesktopId::parse(text).expect("id")
    }

    fn setting(text: &str) -> DefaultDesktop {
        DefaultDesktop {
            desktop: id(text),
            source: DefaultSource::Setting,
        }
    }

    /// `/usr/share/xsessions` on Rocky 9 with GNOME Classic installed.
    fn rocky9() -> Vec<String> {
        installed_desktops(&[
            "xinit-compat.desktop",
            "gnome.desktop",
            "gnome-xorg.desktop",
            "gnome-custom-session.desktop",
            "gnome-classic-xorg.desktop",
            "gnome-classic.desktop",
        ])
    }

    #[test]
    fn desktop_ids_are_plain_names() {
        assert_eq!(id("gnome-classic").as_str(), "gnome-classic");
        for bad in ["", ".hidden", "-x", "a/b", "a b", "x;y", &"a".repeat(65)] {
            assert_eq!(DesktopId::parse(bad), None, "{bad:?}");
        }
        assert_eq!(
            installed_desktops(&[
                "gnome.desktop",
                "gnome-classic.desktop",
                "README",
                ".x.desktop",
                "gnome.desktop"
            ]),
            ["gnome", "gnome-classic"]
        );
    }

    #[test]
    fn a_record_names_its_session_in_the_user_group() {
        assert_eq!(record_session(RECORD).as_deref(), Some("gnome"));
        assert_eq!(record_session(TEMPLATE).as_deref(), Some("gnome"));
        assert_eq!(
            record_session("[User]\nXSession=gnome-classic\n").as_deref(),
            Some("gnome-classic")
        );
        assert_eq!(
            record_session("[User]\nSession=\nXSession=x\n").as_deref(),
            Some("x")
        );
        assert_eq!(record_session("[Other]\nSession=gnome\n"), None);
        assert_eq!(record_session("[User]\nSystemAccount=false\n"), None);
    }

    #[test]
    fn only_an_account_without_a_choice_of_its_own_gets_the_default() {
        let templates = ["gnome".to_owned()];
        let installed = ["gnome".to_owned(), "gnome-classic".to_owned()];
        let classic = setting("gnome-classic");
        let decide_for = |record: Option<&str>, applied: Option<&str>| {
            let choice = account_choice(record, &templates, applied);
            let current = record.and_then(record_session);
            decide(Some(&classic), &choice, current.as_deref(), &installed)
        };
        // No record, the template's value: the default is applied.
        assert_eq!(
            decide_for(None, None),
            DefaultDesktopDecision::Apply(classic.clone())
        );
        assert_eq!(
            decide_for(Some(RECORD), None),
            DefaultDesktopDecision::Apply(classic.clone())
        );
        assert_eq!(
            decide_for(Some("[User]\nIcon=x\n"), None),
            DefaultDesktopDecision::Apply(classic.clone())
        );
        // An explicit choice is never changed.
        assert_eq!(
            decide_for(Some("[User]\nSession=gnome-xorg\n"), None),
            DefaultDesktopDecision::Keep(KeepReason::AccountChoice)
        );
        // Applied before and unchanged: nothing to do.
        assert_eq!(
            decide_for(
                Some("[User]\nSession=gnome-classic\n"),
                Some("gnome-classic")
            ),
            DefaultDesktopDecision::Keep(KeepReason::AlreadyDefault)
        );
        // The template's value chosen again after Arcen applied the
        // default is the account's choice.
        assert_eq!(
            decide_for(Some(RECORD), Some("gnome-classic")),
            DefaultDesktopDecision::Keep(KeepReason::AccountChoice)
        );
        // The administrator changed the setting since Arcen applied the old
        // one, which the account kept.
        let choice = account_choice(
            Some("[User]\nSession=gnome-xorg\n"),
            &templates,
            Some("gnome-xorg"),
        );
        assert_eq!(choice, AccountChoice::AppliedByArcen("gnome-xorg".into()));
        assert_eq!(
            decide(Some(&classic), &choice, Some("gnome-xorg"), &installed),
            DefaultDesktopDecision::Apply(classic.clone())
        );
    }

    #[test]
    fn nothing_is_applied_without_a_setting_an_installed_desktop_or_a_difference() {
        let installed = ["gnome".to_owned()];
        assert_eq!(
            decide(None, &AccountChoice::None, None, &installed),
            DefaultDesktopDecision::Keep(KeepReason::NoSetting)
        );
        assert_eq!(
            decide(
                Some(&setting("gnome-classic")),
                &AccountChoice::None,
                None,
                &installed
            ),
            DefaultDesktopDecision::Keep(KeepReason::NotInstalled)
        );
        assert_eq!(
            decide(
                Some(&setting("gnome")),
                &AccountChoice::None,
                Some("gnome"),
                &installed
            ),
            DefaultDesktopDecision::Keep(KeepReason::AlreadyDefault)
        );
        assert_eq!(
            DefaultDesktopDecision::Apply(setting("gnome")).token(),
            "default_applied"
        );
        assert_eq!(KeepReason::AccountChoice.token(), "account_choice");
    }

    #[test]
    fn the_login_session_starts_the_choice_then_the_default_then_the_configured_desktop() {
        let classic = setting("gnome-classic");
        let keep = |reason| DefaultDesktopDecision::Keep(reason);
        assert_eq!(
            login_session_desktop(
                &AccountChoice::Chosen("gnome-xorg".into()),
                &keep(KeepReason::AccountChoice),
                Some(&classic),
                "gnome"
            ),
            "gnome-xorg"
        );
        assert_eq!(
            login_session_desktop(
                &AccountChoice::None,
                &DefaultDesktopDecision::Apply(classic.clone()),
                Some(&classic),
                "gnome"
            ),
            "gnome-classic"
        );
        assert_eq!(
            login_session_desktop(
                &AccountChoice::AppliedByArcen("gnome-classic".into()),
                &keep(KeepReason::AlreadyDefault),
                Some(&classic),
                "gnome"
            ),
            "gnome-classic"
        );
        assert_eq!(
            login_session_desktop(
                &AccountChoice::AppliedByArcen("gnome-classic".into()),
                &keep(KeepReason::NoSetting),
                None,
                "gnome"
            ),
            "gnome-classic",
            "a default applied before stays the account's setting after the key is removed"
        );
        for reason in [KeepReason::NoSetting, KeepReason::NotInstalled] {
            assert_eq!(
                login_session_desktop(&AccountChoice::None, &keep(reason), Some(&classic), "gnome"),
                "gnome"
            );
        }
    }

    /// The field host's configuration: the key present, its value empty.
    const AGENT_CONF_EMPTY: &str =
        "# agent settings\nagent.desktop_session = \nagent.event_filter_mode = 2\n";

    fn agent(conf: &str) -> OtherProductAgent {
        OtherProductAgent::from_conf(conf)
    }

    #[test]
    fn the_other_products_configuration_names_its_desktop_session() {
        assert_eq!(agent(AGENT_CONF_EMPTY).desktop_session(), None);
        assert_eq!(agent("").desktop_session(), None);
        assert_eq!(
            agent("agent.desktop_session=gnome-classic\n").desktop_session(),
            Some("gnome-classic")
        );
        assert_eq!(
            agent("  agent.desktop_session = \"gnome\"  \n").desktop_session(),
            Some("gnome")
        );
        assert_eq!(
            agent("# agent.desktop_session = gnome\n; agent.desktop_session = x\n")
                .desktop_session(),
            None
        );
        assert_eq!(
            agent("agent.desktop_session = gnome\nagent.desktop_session = gnome-xorg\n")
                .desktop_session(),
            Some("gnome-xorg"),
            "the last value counts"
        );
        assert_eq!(
            agent("desktop_session = gnome-classic\n").desktop_session(),
            Some("gnome-classic")
        );
        for other in [
            "agent.desktop_session_extra = gnome\n",
            "agentdesktop_session = gnome\n",
            ".desktop_session = gnome\n",
            "[desktop_session]\n",
        ] {
            assert_eq!(agent(other).desktop_session(), None, "{other:?}");
        }
    }

    #[test]
    fn an_agent_configuration_is_named_by_an_absolute_plain_path() {
        assert!(valid_agent_conf_path("/etc/agent/agent.conf"));
        for bad in [
            "",
            "etc/agent.conf",
            "/etc/../root/x",
            "/etc/a\nb",
            &format!("/{}", "a".repeat(AGENT_CONF_PATH_MAX)),
        ] {
            assert!(!valid_agent_conf_path(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_other_product_starts_its_configured_desktop_else_its_default() {
        let installed = rocky9();
        // Empty: the first entry by file name, GNOME Classic on X11 on
        // Rocky 9 (the field host's "GNOME_SHELL_SESSION_MODE=classic").
        assert_eq!(
            agent(AGENT_CONF_EMPTY).desktop(&installed),
            Some(id("gnome-classic-xorg"))
        );
        assert_eq!(
            agent(AGENT_CONF_EMPTY).desktop(&installed_desktops(&[
                "gnome.desktop",
                "gnome-xorg.desktop"
            ])),
            Some(id("gnome-xorg"))
        );
        // KDE Plasma is preferred when it is installed.
        let mut with_plasma = installed.clone();
        with_plasma.push("kde-plasma".into());
        assert_eq!(
            agent(AGENT_CONF_EMPTY).desktop(&with_plasma),
            Some(id("kde-plasma"))
        );
        for configured in [
            "gnome-classic",
            "gnome-classic.desktop",
            "/usr/share/xsessions/gnome-classic.desktop",
        ] {
            assert_eq!(
                agent(&format!("agent.desktop_session = {configured}\n")).desktop(&installed),
                Some(id("gnome-classic")),
                "{configured}"
            );
        }
        assert_eq!(
            agent("agent.desktop_session = gnome\n").desktop(&installed),
            Some(id("gnome"))
        );
        // A configured desktop that is not an installed entry: what the
        // product starts is not known, so it gives no default.
        for configured in ["xfce", "/opt/x/gnome.desktop", "../gnome", "a b"] {
            assert_eq!(
                agent(&format!("agent.desktop_session = {configured}\n")).desktop(&installed),
                None,
                "{configured}"
            );
        }
        assert_eq!(agent(AGENT_CONF_EMPTY).desktop(&[]), None);
    }

    #[test]
    fn the_setting_wins_over_the_other_products_desktop() {
        let installed = rocky9();
        let classic = DefaultDesktop {
            desktop: id("gnome-classic-xorg"),
            source: DefaultSource::OtherProduct,
        };
        // Not installed: today's behaviour.
        assert_eq!(default_desktop(None, None, &installed), None);
        assert_eq!(
            default_desktop(None, Some(&agent(AGENT_CONF_EMPTY)), &installed),
            Some(classic.clone())
        );
        assert_eq!(
            default_desktop(
                None,
                Some(&agent("agent.desktop_session = gnome\n")),
                &installed
            ),
            Some(DefaultDesktop {
                desktop: id("gnome"),
                source: DefaultSource::OtherProduct,
            })
        );
        // Its entry missing: today's behaviour.
        assert_eq!(
            default_desktop(
                None,
                Some(&agent("agent.desktop_session = gnome-classic\n")),
                &[]
            ),
            None
        );
        assert_eq!(
            default_desktop(
                None,
                Some(&agent("agent.desktop_session = gnome-classic\n")),
                &installed_desktops(&["gnome.desktop", "gnome-xorg.desktop"])
            ),
            None
        );
        // The administrator's setting wins, installed or not.
        assert_eq!(
            default_desktop(
                Some(&id("gnome-xorg")),
                Some(&agent(AGENT_CONF_EMPTY)),
                &installed
            ),
            Some(setting("gnome-xorg"))
        );
        assert_eq!(
            default_desktop(
                Some(&id("xfce")),
                Some(&agent(AGENT_CONF_EMPTY)),
                &installed
            ),
            Some(setting("xfce"))
        );
    }

    #[test]
    fn an_account_without_a_choice_gets_the_other_products_desktop() {
        let templates = ["gnome".to_owned()];
        let installed = rocky9();
        let default = default_desktop(None, Some(&agent(AGENT_CONF_EMPTY)), &installed);
        // The field case: no AccountsService record.
        let choice = account_choice(None, &templates, None);
        let decision = decide(default.as_ref(), &choice, None, &installed);
        assert_eq!(decision.token(), "other_product_default");
        assert_eq!(
            login_session_desktop(&choice, &decision, default.as_ref(), "gnome"),
            "gnome-classic-xorg"
        );
        // The template's value is no choice either.
        let choice = account_choice(Some(RECORD), &templates, None);
        assert_eq!(
            decide(default.as_ref(), &choice, Some("gnome"), &installed).token(),
            "other_product_default"
        );
        // The account's own choice wins.
        let choice = account_choice(Some("[User]\nSession=gnome-xorg\n"), &templates, None);
        let decision = decide(default.as_ref(), &choice, Some("gnome-xorg"), &installed);
        assert_eq!(
            decision,
            DefaultDesktopDecision::Keep(KeepReason::AccountChoice)
        );
        assert_eq!(
            login_session_desktop(&choice, &decision, default.as_ref(), "gnome"),
            "gnome-xorg"
        );
        // The administrator's setting wins over the other product's desktop.
        let setting_default = default_desktop(
            Some(&id("gnome-xorg")),
            Some(&agent(AGENT_CONF_EMPTY)),
            &installed,
        );
        let choice = account_choice(None, &templates, None);
        let decision = decide(setting_default.as_ref(), &choice, None, &installed);
        assert_eq!(decision.token(), "default_applied");
        assert_eq!(
            login_session_desktop(&choice, &decision, setting_default.as_ref(), "gnome"),
            "gnome-xorg"
        );
        // Without the other product: today's behaviour.
        let decision = decide(None, &choice, None, &installed);
        assert_eq!(decision.token(), "no_default_desktop");
        assert_eq!(
            login_session_desktop(&choice, &decision, None, "gnome"),
            "gnome"
        );
    }

    #[test]
    fn the_applied_record_holds_one_desktop_id() {
        assert_eq!(
            applied_record("gnome-classic\n").as_deref(),
            Some("gnome-classic")
        );
        assert_eq!(applied_record("../etc\n"), None);
        assert_eq!(applied_record(""), None);
    }
}
