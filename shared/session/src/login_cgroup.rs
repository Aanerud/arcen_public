// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Where a process's cgroup places it in logind's login hierarchy.
//!
//! systemd puts every login session's processes in
//! `/user.slice/user-<uid>.slice/session-<id>.scope` and an account's own
//! service manager in `/user.slice/user-<uid>.slice/user@<uid>.service`.
//! Only root creates those first levels. Below its delegated
//! `user@<uid>.service` an account may create cgroups with any name, so a
//! path proves a session only by its leading levels, read from the root of
//! the hierarchy. Matching a suffix (`…/session-<id>.scope`) would let a
//! cgroup the account named after a session elsewhere pass as that session
//! (#713 R3-08).
//!
//! A path is read from `/proc/<pid>/cgroup`: the unified hierarchy (`0::`),
//! or systemd's own (`name=systemd`) on a legacy host. A process below the
//! session's scope counts as in the session: it was placed there by
//! whatever runs in the session. Any empty, `.` or `..` level makes the
//! path unreadable, so nothing is placed.

use crate::polkit_remote::valid_session_id;

/// Where one process sits in the login hierarchy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginCgroup {
    uid: u32,
    session: Option<String>,
}

impl LoginCgroup {
    /// Places a process from the contents of its `/proc/<pid>/cgroup`.
    /// `None` outside `user.slice` (a system service, the init scope) and
    /// for a path that is not well formed.
    #[must_use]
    pub fn parse(cgroup: &str) -> Option<Self> {
        let unified = cgroup
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .filter(|path| *path != "/");
        let path = unified.or_else(|| {
            cgroup
                .lines()
                .find_map(|line| line.split_once(":name=systemd:").map(|(_, path)| path))
        })?;
        Self::from_path(path)
    }

    /// Places a process from its cgroup path
    /// (`/user.slice/user-<uid>.slice/…`).
    #[must_use]
    pub fn from_path(path: &str) -> Option<Self> {
        let relative = path.trim_end().strip_prefix('/')?;
        let levels: Vec<&str> = relative.split('/').collect();
        if levels
            .iter()
            .any(|level| level.is_empty() || *level == "." || *level == "..")
        {
            return None;
        }
        let mut levels = levels.into_iter();
        if levels.next() != Some("user.slice") {
            return None;
        }
        let uid = levels
            .next()
            .and_then(|slice| slice.strip_prefix("user-")?.strip_suffix(".slice"))
            .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))?
            .parse::<u32>()
            .ok()?;
        let session = levels.next().and_then(|scope| {
            let id = scope.strip_prefix("session-")?.strip_suffix(".scope")?;
            valid_session_id(id).then(|| id.to_owned())
        });
        Some(Self { uid, session })
    }

    /// The account whose slice holds the process.
    #[must_use]
    pub const fn uid(&self) -> u32 {
        self.uid
    }

    /// The logind session whose scope holds the process; `None` for one
    /// elsewhere in the account's slice (its service manager, or anything
    /// the account started there).
    #[must_use]
    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// Whether the process is in `uid`'s session `session`.
    #[must_use]
    pub fn is_in_session(&self, uid: u32, session: &str) -> bool {
        self.uid == uid && self.session.as_deref() == Some(session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(uid: u32, id: &str) -> Option<LoginCgroup> {
        Some(LoginCgroup {
            uid,
            session: Some(id.to_owned()),
        })
    }

    fn manager(uid: u32) -> Option<LoginCgroup> {
        Some(LoginCgroup { uid, session: None })
    }

    #[test]
    fn a_session_is_proved_by_its_leading_levels_only() {
        assert_eq!(
            LoginCgroup::parse("0::/user.slice/user-1000.slice/session-35175.scope\n"),
            session(1000, "35175")
        );
        assert_eq!(
            LoginCgroup::parse("0::/user.slice/user-42.slice/session-c1.scope\n"),
            session(42, "c1")
        );
        // Below the session's scope is still the session.
        assert_eq!(
            LoginCgroup::parse("0::/user.slice/user-42.slice/session-c1.scope/sub\n"),
            session(42, "c1")
        );
        // The account's manager, and a cgroup it named after a session.
        assert_eq!(
            LoginCgroup::parse(
                "0::/user.slice/user-42.slice/user@42.service/session.slice/gsd.service\n"
            ),
            manager(42)
        );
        assert_eq!(
            LoginCgroup::parse(
                "0::/user.slice/user-1001.slice/user@1001.service/app.slice/session-7.scope\n"
            ),
            manager(1001)
        );
    }

    /// #713 R3-08: the suffix of the session's own path, under another
    /// hierarchy or a delegated subtree, is not the session. Before, the
    /// console's process discovery accepted any line ending in
    /// `/user.slice/user-<uid>.slice/session-<id>.scope`.
    #[test]
    fn a_path_that_only_ends_like_the_session_is_not_it() {
        for cgroup in [
            "0::/system.slice/x.service/user.slice/user-1000.slice/session-3.scope\n",
            "0::/user.slice/user-1000.slice/user@1000.service/user.slice/user-1000.slice/session-3.scope\n",
            "0::/machine.slice/user.slice/user-1000.slice/session-3.scope\n",
        ] {
            let placed = LoginCgroup::parse(cgroup);
            assert!(
                !placed
                    .as_ref()
                    .is_some_and(|login| login.is_in_session(1000, "3")),
                "{cgroup}: {placed:?}"
            );
        }
        assert!(
            LoginCgroup::parse("0::/user.slice/user-1000.slice/session-3.scope\n")
                .is_some_and(|login| login.is_in_session(1000, "3"))
        );
        // Another account's session, and another session of the account.
        assert!(
            !LoginCgroup::parse("0::/user.slice/user-1001.slice/session-3.scope\n")
                .is_some_and(|login| login.is_in_session(1000, "3"))
        );
        assert!(
            !LoginCgroup::parse("0::/user.slice/user-1000.slice/session-4.scope\n")
                .is_some_and(|login| login.is_in_session(1000, "3"))
        );
    }

    #[test]
    fn anything_else_is_placed_nowhere() {
        for cgroup in [
            "0::/system.slice/acpid.service\n",
            "0::/init.scope\n",
            "",
            "0::/\n",
            "0::/user.slice/user-x.slice/session-1.scope\n",
            "0::/user.slice/user-.slice/session-1.scope\n",
            "0::/user.slice/user-+1.slice/session-1.scope\n",
            "0::/user.slice/user-1000.slice/../user-0.slice/session-1.scope\n",
            "0::/user.slice//user-1000.slice/session-1.scope\n",
            "0::user.slice/user-1000.slice/session-1.scope\n",
        ] {
            assert_eq!(LoginCgroup::parse(cgroup), None, "{cgroup:?}");
        }
        // A session id that could not name a logind session.
        assert_eq!(
            LoginCgroup::parse("0::/user.slice/user-1000.slice/session-a.b.scope\n"),
            manager(1000)
        );
    }

    #[test]
    fn a_legacy_host_is_read_from_systemds_own_hierarchy() {
        assert_eq!(
            LoginCgroup::parse(
                "12:cpu:/user.slice\n1:name=systemd:/user.slice/user-1000.slice/session-7.scope\n0::/\n"
            ),
            session(1000, "7")
        );
    }
}
