// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! How long a Deck may hold the tablet: the component's lease policy.
//!
//! A privileged USB component (the Windows `ArcenUsbComponent` service)
//! hands each physical device it captures to one verified Deck connection. It verifies the Deck
//! **at accept**: the client runs in the active console session, as that
//! session's user. The lease lasts only while that stays true. It is
//! revoked when:
//!
//! - the console session is disconnected, or the console moves to another
//!   session (fast user switching, a remote takeover);
//! - the authorising session logs off;
//! - the authorising Deck process exits (even if another process inherited
//!   its pipe handle);
//! - the component stops.
//!
//! **A screen lock by the same user does not revoke the lease**: the user
//! and session are unchanged, the Deck keeps its window, and a remote
//! session that locks the local console must not lose its tablet. Unlock
//! changes nothing either.
//!
//! This module is the policy and its state, with no operating-system calls,
//! so it is tested everywhere. The platform feeds it session notifications
//! ([`SessionChange::from_wts`]), the console session it observes, and the
//! client's exit; it acts on the [`Revocation`] it gets back by ending the
//! session ([`crate::component_session::SessionRevocation`]), which cancels
//! in-flight transfers and restores the tablet's own driver.

use std::fmt::{Display, Formatter};
use std::time::Duration;

/// The console session ID Windows reports when no session is attached to
/// the physical console (`WTSGetActiveConsoleSessionId`).
pub const NO_CONSOLE_SESSION: u32 = 0xFFFF_FFFF;

/// A session notification, as the platform reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionChange {
    /// A session was connected to the physical console.
    ConsoleConnect(u32),
    /// A session was disconnected from the physical console.
    ConsoleDisconnect(u32),
    /// A session was connected remotely.
    RemoteConnect(u32),
    /// A session was disconnected remotely.
    RemoteDisconnect(u32),
    /// A user logged on to a session.
    Logon(u32),
    /// A user logged off a session.
    Logoff(u32),
    /// A session was locked.
    Lock(u32),
    /// A session was unlocked.
    Unlock(u32),
    /// Anything else (remote control status and later additions).
    Other,
}

impl SessionChange {
    /// Maps a `WTS_*` session-change code (`SERVICE_CONTROL_SESSIONCHANGE`'s
    /// event type) and its session ID.
    #[must_use]
    pub const fn from_wts(event: u32, session: u32) -> Self {
        match event {
            1 => Self::ConsoleConnect(session),
            2 => Self::ConsoleDisconnect(session),
            3 => Self::RemoteConnect(session),
            4 => Self::RemoteDisconnect(session),
            5 => Self::Logon(session),
            6 => Self::Logoff(session),
            7 => Self::Lock(session),
            8 => Self::Unlock(session),
            _ => Self::Other,
        }
    }

    /// Whether this may change who sits at the console: everything except
    /// lock, unlock and unknown notifications.
    #[must_use]
    pub const fn moves_console(self) -> bool {
        !matches!(self, Self::Lock(_) | Self::Unlock(_) | Self::Other)
    }
}

/// Why a lease ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Revocation {
    /// The authorising session left the physical console.
    ConsoleDisconnected,
    /// Another session now has the physical console.
    ConsoleSwitched {
        /// The session that has it.
        to: u32,
    },
    /// The authorising session was connected remotely instead.
    RemoteTakeover,
    /// The authorising session logged off.
    LoggedOff,
    /// The authorising Deck process exited.
    ClientExited,
    /// The component is stopping.
    ComponentStopping,
}

impl Display for Revocation {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConsoleDisconnected => {
                f.write_str("the tablet was released: the session left this PC's console")
            }
            Self::ConsoleSwitched { to } => write!(
                f,
                "the tablet was released: another session ({to}) now has this PC's console"
            ),
            Self::RemoteTakeover => {
                f.write_str("the tablet was released: the session was connected remotely")
            }
            Self::LoggedOff => f.write_str("the tablet was released: the user signed out"),
            Self::ClientExited => {
                f.write_str("the tablet was released: the Deck that was authorised exited")
            }
            Self::ComponentStopping => {
                f.write_str("the tablet was released: the Arcen USB component is stopping")
            }
        }
    }
}

/// One granted lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lease {
    /// Unique for the component's lifetime.
    pub id: u64,
    /// The console session that was active, and the client's, at accept.
    pub console_session: u32,
}

/// Most leases a component grants at once: one per device a Deck holds
/// through it (each device is its own connection), the tablet included.
pub const MAX_LEASES: usize = crate::MAX_HID_FORWARD_DEVICES as usize + 1;

/// The component's leases (one per served connection, all for the console
/// session at the time) and the console generation they were granted under.
#[derive(Debug, Default)]
pub struct LeaseAuthority {
    /// Bumped by every notification that may move the console, so a grant
    /// can tell that the console changed while the client was verified.
    generation: u64,
    next_id: u64,
    leases: Vec<Lease>,
}

impl LeaseAuthority {
    /// A fresh authority: no lease.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            generation: 0,
            next_id: 0,
            leases: Vec::new(),
        }
    }

    /// The console generation; read it before verifying a client and hand
    /// it to [`Self::grant`].
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// The leases in force.
    #[must_use]
    pub fn leases(&self) -> &[Lease] {
        &self.leases
    }

    /// Whether lease `id` is in force.
    #[must_use]
    pub fn holds(&self, id: u64) -> bool {
        self.leases.iter().any(|lease| lease.id == id)
    }

    /// Grants a lease for a client verified against `console_session` while
    /// the generation was `observed_generation`.
    ///
    /// # Errors
    ///
    /// The console moved during verification, there is no console session,
    /// the leases in force belong to another console session, or
    /// [`MAX_LEASES`] are held.
    pub fn grant(
        &mut self,
        observed_generation: u64,
        console_session: u32,
    ) -> Result<Lease, String> {
        if observed_generation != self.generation {
            return Err(
                "the console session changed while the Deck was verified; connect again".to_owned(),
            );
        }
        if console_session == NO_CONSOLE_SESSION {
            return Err("no session is attached to this PC's console".to_owned());
        }
        if self
            .leases
            .iter()
            .any(|lease| lease.console_session != console_session)
        {
            return Err("the devices are leased to another session".to_owned());
        }
        if self.leases.len() >= MAX_LEASES {
            return Err(format!(
                "the Arcen USB component already holds {MAX_LEASES} devices"
            ));
        }
        self.next_id += 1;
        let lease = Lease {
            id: self.next_id,
            console_session,
        };
        self.leases.push(lease);
        Ok(lease)
    }

    /// Applies a session notification; returns the leases it revoked.
    pub fn on_change(&mut self, change: SessionChange) -> Vec<(Lease, Revocation)> {
        if change.moves_console() {
            self.generation = self.generation.wrapping_add(1);
        }
        let mut revoked = Vec::new();
        self.leases.retain(|lease| {
            let mine = lease.console_session;
            let revocation = match change {
                SessionChange::ConsoleDisconnect(session) if session == mine => {
                    Revocation::ConsoleDisconnected
                }
                SessionChange::ConsoleConnect(session) if session != mine => {
                    Revocation::ConsoleSwitched { to: session }
                }
                SessionChange::RemoteConnect(session) if session == mine => {
                    Revocation::RemoteTakeover
                }
                SessionChange::Logoff(session) if session == mine => Revocation::LoggedOff,
                _ => return true,
            };
            revoked.push((*lease, revocation));
            false
        });
        revoked
    }

    /// Applies the console session the platform observes now (a poll that
    /// backs up notifications, and the only signal where none arrive).
    pub fn on_console_observed(&mut self, console_session: u32) -> Vec<(Lease, Revocation)> {
        let mut revoked = Vec::new();
        self.leases.retain(|lease| {
            if console_session == lease.console_session {
                return true;
            }
            revoked.push((
                *lease,
                if console_session == NO_CONSOLE_SESSION {
                    Revocation::ConsoleDisconnected
                } else {
                    Revocation::ConsoleSwitched {
                        to: console_session,
                    }
                },
            ));
            false
        });
        if !revoked.is_empty() {
            self.generation = self.generation.wrapping_add(1);
        }
        revoked
    }

    /// Revokes lease `id` for a reason the platform observed itself (the
    /// client exited, the component stops).
    pub fn revoke(&mut self, id: u64, revocation: Revocation) -> Option<(Lease, Revocation)> {
        let index = self.leases.iter().position(|lease| lease.id == id)?;
        Some((self.leases.remove(index), revocation))
    }

    /// Revokes every lease (the component stops).
    pub fn revoke_any(&mut self, revocation: Revocation) -> Vec<(Lease, Revocation)> {
        self.leases
            .drain(..)
            .map(|lease| (lease, revocation))
            .collect()
    }

    /// Ends lease `id` normally (the Deck went away).
    pub fn release(&mut self, id: u64) {
        self.leases.retain(|lease| lease.id != id);
    }
}

/// How long, from its lease, a component waits for a Deck's whole device
/// request: the wait for its first byte
/// ([`crate::component_ipc::SELECT_WAIT`]) and a short read after it, since
/// a current Deck writes the request at once (#715 R6-02).
pub const REQUEST_DEADLINE: Duration =
    crate::component_ipc::SELECT_WAIT.saturating_add(Duration::from_secs(1));

/// Where a component is with one leased Deck connection (#715 R6-02).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpeningPhase {
    /// Reading the Deck's device request.
    Request,
    /// Choosing and claiming the device. No pipe I/O is pending; the claim
    /// checks the lease once it holds the journal lock, and again once the
    /// device is bound, and gives the device back at once if it was revoked.
    Claim,
    /// Serving: the session ends itself on a revocation, its notice first.
    Serving,
}

impl OpeningPhase {
    /// Whether the component cancels the connection's pending I/O now,
    /// `since_lease` after the grant: while it reads the request, once the
    /// lease is `revoked` or [`REQUEST_DEADLINE`] has passed, so a Deck that
    /// stalls mid-request (a suspended one, say) holds neither a revoked
    /// lease nor a stopping component. Ask again at every step: a cancel
    /// reaches only I/O already pending. Never while claiming or serving,
    /// which follow their own rules.
    #[must_use]
    pub fn cancels_io(self, since_lease: Duration, revoked: bool) -> bool {
        match self {
            Self::Request => revoked || since_lease >= REQUEST_DEADLINE,
            Self::Claim | Self::Serving => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONSOLE: u32 = 1;

    fn leased() -> (LeaseAuthority, Lease) {
        let mut authority = LeaseAuthority::new();
        let lease = authority
            .grant(authority.generation(), CONSOLE)
            .expect("granted");
        (authority, lease)
    }

    #[test]
    fn opening_io_is_cancelled_only_while_the_request_is_read() {
        let early = Duration::from_millis(10);
        let late = REQUEST_DEADLINE;
        // Reading the request: a revocation or the deadline ends the read.
        assert!(!OpeningPhase::Request.cancels_io(early, false));
        assert!(OpeningPhase::Request.cancels_io(early, true));
        assert!(OpeningPhase::Request.cancels_io(late, false));
        assert!(REQUEST_DEADLINE > crate::component_ipc::SELECT_WAIT);
        // Claiming has no pipe I/O; serving ends through its notice.
        for phase in [OpeningPhase::Claim, OpeningPhase::Serving] {
            for (since, revoked) in [(early, false), (early, true), (late, false), (late, true)] {
                assert!(!phase.cancels_io(since, revoked), "{phase:?}");
            }
        }
    }

    #[test]
    fn wts_codes_map_to_changes() {
        assert_eq!(
            SessionChange::from_wts(1, 3),
            SessionChange::ConsoleConnect(3)
        );
        assert_eq!(
            SessionChange::from_wts(2, 3),
            SessionChange::ConsoleDisconnect(3)
        );
        assert_eq!(
            SessionChange::from_wts(3, 3),
            SessionChange::RemoteConnect(3)
        );
        assert_eq!(
            SessionChange::from_wts(4, 3),
            SessionChange::RemoteDisconnect(3)
        );
        assert_eq!(SessionChange::from_wts(5, 3), SessionChange::Logon(3));
        assert_eq!(SessionChange::from_wts(6, 3), SessionChange::Logoff(3));
        assert_eq!(SessionChange::from_wts(7, 3), SessionChange::Lock(3));
        assert_eq!(SessionChange::from_wts(8, 3), SessionChange::Unlock(3));
        assert_eq!(SessionChange::from_wts(9, 3), SessionChange::Other);
        assert_eq!(SessionChange::from_wts(0, 3), SessionChange::Other);
    }

    #[test]
    fn a_console_disconnect_switch_logoff_or_remote_takeover_revokes() {
        for (change, expected) in [
            (
                SessionChange::ConsoleDisconnect(CONSOLE),
                Revocation::ConsoleDisconnected,
            ),
            (
                SessionChange::ConsoleConnect(2),
                Revocation::ConsoleSwitched { to: 2 },
            ),
            (
                SessionChange::RemoteConnect(CONSOLE),
                Revocation::RemoteTakeover,
            ),
            (SessionChange::Logoff(CONSOLE), Revocation::LoggedOff),
        ] {
            let (mut authority, lease) = leased();
            assert_eq!(
                authority.on_change(change),
                vec![(lease, expected)],
                "{change:?}"
            );
            assert!(authority.leases().is_empty(), "{change:?} ends the lease");
        }
    }

    #[test]
    fn a_lock_or_unlock_by_the_same_user_keeps_the_lease() {
        let (mut authority, lease) = leased();
        let generation = authority.generation();
        for change in [
            SessionChange::Lock(CONSOLE),
            SessionChange::Unlock(CONSOLE),
            SessionChange::Other,
        ] {
            assert!(authority.on_change(change).is_empty());
        }
        assert_eq!(authority.leases(), [lease]);
        assert_eq!(
            authority.generation(),
            generation,
            "lock does not move the console"
        );
    }

    #[test]
    fn other_sessions_coming_and_going_keep_the_lease() {
        let (mut authority, lease) = leased();
        for change in [
            SessionChange::ConsoleConnect(CONSOLE),
            SessionChange::ConsoleDisconnect(2),
            SessionChange::RemoteConnect(2),
            SessionChange::RemoteDisconnect(2),
            SessionChange::Logon(2),
            SessionChange::Logoff(2),
            SessionChange::Lock(2),
        ] {
            assert!(authority.on_change(change).is_empty(), "{change:?}");
        }
        assert_eq!(authority.leases(), [lease]);
    }

    #[test]
    fn a_console_change_during_verification_refuses_the_grant() {
        let mut authority = LeaseAuthority::new();
        let observed = authority.generation();
        assert!(
            authority
                .on_change(SessionChange::ConsoleConnect(2))
                .is_empty()
        );
        assert!(authority.grant(observed, CONSOLE).is_err());
        assert!(authority.grant(authority.generation(), CONSOLE).is_ok());
    }

    #[test]
    fn several_leases_for_one_console_session_are_granted_up_to_the_bound() {
        let mut authority = LeaseAuthority::new();
        assert!(authority.grant(0, NO_CONSOLE_SESSION).is_err());
        let (mut authority, first) = leased();
        let second = authority
            .grant(authority.generation(), CONSOLE)
            .expect("a second device");
        assert_ne!(first.id, second.id);
        assert!(
            authority
                .grant(authority.generation(), CONSOLE + 1)
                .is_err(),
            "another session's"
        );
        while authority.leases().len() < MAX_LEASES {
            authority
                .grant(authority.generation(), CONSOLE)
                .expect("within the bound");
        }
        assert!(authority.grant(authority.generation(), CONSOLE).is_err());
        // One console switch revokes every lease.
        assert_eq!(
            authority.on_change(SessionChange::ConsoleConnect(9)).len(),
            MAX_LEASES
        );
        assert!(authority.leases().is_empty());
    }

    #[test]
    fn the_observed_console_backs_up_the_notifications() {
        let (mut authority, lease) = leased();
        assert!(authority.on_console_observed(CONSOLE).is_empty());
        assert_eq!(
            authority.on_console_observed(4),
            vec![(lease, Revocation::ConsoleSwitched { to: 4 })]
        );
        let (mut authority, lease) = leased();
        assert_eq!(
            authority.on_console_observed(NO_CONSOLE_SESSION),
            vec![(lease, Revocation::ConsoleDisconnected)]
        );
        assert!(
            authority.on_console_observed(7).is_empty(),
            "nothing left to revoke"
        );
    }

    #[test]
    fn client_exit_and_stop_revoke_only_the_current_lease() {
        let (mut authority, lease) = leased();
        assert_eq!(
            authority.revoke(lease.id + 1, Revocation::ClientExited),
            None
        );
        assert_eq!(
            authority.revoke(lease.id, Revocation::ClientExited),
            Some((lease, Revocation::ClientExited))
        );
        let (mut authority, lease) = leased();
        assert_eq!(
            authority.revoke_any(Revocation::ComponentStopping),
            vec![(lease, Revocation::ComponentStopping)]
        );
        assert!(
            authority
                .revoke_any(Revocation::ComponentStopping)
                .is_empty()
        );
    }

    #[test]
    fn a_normal_release_frees_the_lease_and_ids_never_repeat() {
        let (mut authority, first) = leased();
        authority.release(first.id + 1);
        assert_eq!(authority.leases(), [first], "a stale id releases nothing");
        authority.release(first.id);
        assert!(authority.leases().is_empty());
        let second = authority
            .grant(authority.generation(), CONSOLE)
            .expect("granted");
        assert_ne!(second.id, first.id);
    }

    #[test]
    fn every_revocation_says_the_tablet_was_released() {
        for revocation in [
            Revocation::ConsoleDisconnected,
            Revocation::ConsoleSwitched { to: 2 },
            Revocation::RemoteTakeover,
            Revocation::LoggedOff,
            Revocation::ClientExited,
            Revocation::ComponentStopping,
        ] {
            assert!(
                revocation
                    .to_string()
                    .starts_with("the tablet was released: ")
            );
        }
    }
}
