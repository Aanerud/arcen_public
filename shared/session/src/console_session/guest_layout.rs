// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The layout of another product's desktop when a Deck attaches (ADR 0025
//! §8, amended 2026-11-25).
//!
//! A remote-desktop product that owns the console lays its desktop out for
//! its own client at each connect and leaves that layout when the client
//! goes. A Deck that attaches later found the desktop in the last client's
//! layout and saw each of its monitors fitted, letterboxed when the shapes
//! differ. Arcen now does what that product does: while nobody uses the
//! desktop through it, the desktop takes the Deck's monitors on attach, the
//! layout it had is journalled, and the Deck's layout stays when the Deck
//! leaves (the session is still locked, never ended).
//!
//! Arcen never changes the desktop while the other product's client is
//! attached, nor when it cannot tell whether one is. Then, and when the
//! administrator keeps the other product's layout
//! (`platform.session.guest_layout = "keep"`), the desktop is shown as it
//! is and each Deck monitor is fitted to the output in its place.
//!
//! The decision is [`guest_layout_policy`]; the platform adapter gathers
//! the facts (who owns the console, whether that product's client is
//! attached, the setting) and lays the desktop out or reads it.

use serde::{Deserialize, Serialize};

use super::ConsoleOrigin;

/// What the administrator chose for another product's desktop
/// (`platform.session.guest_layout`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestLayoutSetting {
    /// Lay the desktop out to the Deck's monitors on attach, while the
    /// other product has no client attached. The default.
    #[default]
    Deck,
    /// Never change the other product's layout: each Deck monitor shows
    /// the output in its place, fitted.
    Keep,
}

impl GuestLayoutSetting {
    /// Every setting, in configuration order.
    pub const ALL: [Self; 2] = [Self::Deck, Self::Keep];

    /// The configuration token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Deck => "deck",
            Self::Keep => "keep",
        }
    }

    /// Parses [`Self::token`].
    #[must_use]
    pub fn from_token(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|setting| setting.token() == value)
    }
}

/// Whether the other product's own client is attached to its desktop now,
/// as far as the host can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignClient {
    /// Its client is attached (on Linux, input devices it made in user
    /// space: [`super::another_products_client_input`]).
    Attached,
    /// The host proved no client is attached.
    Absent,
    /// No client of it is attached, but the product has not proved it let
    /// go of the desktop: a process outside Arcen and the desk's drivers
    /// still holds an interface that makes input in user space
    /// (`/dev/uinput`, `/dev/uhid`) with no keyboard or pointer of its own,
    /// or those holders could not be read. A product's server for its last
    /// client keeps its interfaces, and its connection to the X server,
    /// while it ends: a field workstation's product server, its client
    /// closed, still held `/dev/uhid` while it ended, and aborted on the
    /// screen change Arcen's layout made (ADR 0025 §8, amended 2026-12-02).
    /// Only the guest layout and a returning Deck's attach ask about it
    /// (the Linux Pier reads the holders for them alone): the desktop is
    /// not changed. The sign-in and join checks read the client's devices
    /// only and never see this answer.
    Leaving,
    /// The check could not run or could not be completed.
    Unknown,
}

impl ForeignClient {
    /// Stable token for logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Attached => "attached",
            Self::Absent => "absent",
            Self::Leaving => "leaving",
            Self::Unknown => "unknown",
        }
    }

    /// The answer from what the host read: whether a keyboard or pointer
    /// of the product's client exists now
    /// ([`super::another_products_client_input`]), and, when none does,
    /// who else holds the user-space input interfaces at all (any
    /// interface). Only nobody outside Arcen and the desk's drivers proves
    /// the client gone; holders that could not be read never do.
    #[must_use]
    pub const fn from_input(client_input: bool, holders: super::UserSpaceInputCreators) -> Self {
        if client_input {
            return Self::Attached;
        }
        match holders {
            super::UserSpaceInputCreators::ArcenOnly => Self::Absent,
            super::UserSpaceInputCreators::Other | super::UserSpaceInputCreators::Unknown => {
                Self::Leaving
            }
        }
    }
}

/// Why another product's desktop is shown as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShownBecause {
    /// The administrator keeps the other product's layout.
    SettingKeep,
    /// The other product's client is attached.
    ClientAttached,
    /// Whether its client is attached is not known.
    ClientUnknown,
    /// Its client is gone but the product has not let go of the desktop
    /// ([`ForeignClient::Leaving`]).
    ClientLeaving,
}

impl ShownBecause {
    /// Stable token for logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::SettingKeep => "guest_layout_keep",
            Self::ClientAttached => "foreign_client_attached",
            Self::ClientUnknown => "foreign_client_unknown",
            Self::ClientLeaving => "foreign_client_leaving",
        }
    }
}

/// What happens to the layout of another product's desktop when a Deck
/// attaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestLayoutPolicy {
    /// Read, never changed: each Deck monitor shows the output in its
    /// place, fitted.
    Shown(ShownBecause),
    /// Laid out to the Deck's monitors (the layout it had journalled
    /// first); the Deck's layout stays when the Deck leaves.
    ApplyOnAttach,
}

impl GuestLayoutPolicy {
    /// Stable token for logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Shown(because) => because.token(),
            Self::ApplyOnAttach => "apply_on_attach",
        }
    }
}

/// What happens to a layout Arcen laid on a console when the Deck leaves
/// (the hand-back, a resume hold that ends, or the Pier's recovery after a
/// launcher that did not hand it back).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutDeparture {
    /// The console's own layout, journalled before, is put back (ADR 0025
    /// §6). The default, and what a journal without the field means.
    #[default]
    RestoreOwn,
    /// The Deck's layout stays and the journal is kept only as a record:
    /// another product lays its desktop out again for its own client, and
    /// a layout put back under a client that is connecting would fight it.
    /// Such a layout is never scaled either (`arcen_outputs`
    /// `HeadScaling::NativeOnly`): the product keeps a head's transform
    /// when it lays the desktop out again.
    LeaveDecks,
}

/// [`LayoutDeparture`] for a console started by `origin`.
#[must_use]
pub const fn layout_departure(origin: ConsoleOrigin) -> LayoutDeparture {
    match origin {
        ConsoleOrigin::OtherProduct => LayoutDeparture::LeaveDecks,
        ConsoleOrigin::DisplayManager | ConsoleOrigin::Arcen => LayoutDeparture::RestoreOwn,
    }
}

/// The facts [`guest_layout_policy`] decides from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestLayoutFacts {
    /// Who started the console session.
    pub origin: ConsoleOrigin,
    /// Whether the other product's client is attached.
    pub foreign_client: ForeignClient,
    /// `platform.session.guest_layout`.
    pub setting: GuestLayoutSetting,
}

/// The layout policy for a console another product owns; `None` for a
/// console that is not another product's (the display manager's, or
/// Arcen's own login session), which Arcen lays out for the Deck and puts
/// back when it leaves (ADR 0025 §6).
///
/// Only a proved absent client lets Arcen change the desktop; an attached
/// client, one still leaving or an unknown answer shows it as it is.
#[must_use]
pub const fn guest_layout_policy(facts: GuestLayoutFacts) -> Option<GuestLayoutPolicy> {
    if !matches!(facts.origin, ConsoleOrigin::OtherProduct) {
        return None;
    }
    Some(match (facts.foreign_client, facts.setting) {
        (ForeignClient::Attached, _) => GuestLayoutPolicy::Shown(ShownBecause::ClientAttached),
        (ForeignClient::Unknown, _) => GuestLayoutPolicy::Shown(ShownBecause::ClientUnknown),
        (ForeignClient::Leaving, _) => GuestLayoutPolicy::Shown(ShownBecause::ClientLeaving),
        (ForeignClient::Absent, GuestLayoutSetting::Keep) => {
            GuestLayoutPolicy::Shown(ShownBecause::SettingKeep)
        }
        (ForeignClient::Absent, GuestLayoutSetting::Deck) => GuestLayoutPolicy::ApplyOnAttach,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(
        origin: ConsoleOrigin,
        foreign_client: ForeignClient,
        setting: GuestLayoutSetting,
    ) -> GuestLayoutFacts {
        GuestLayoutFacts {
            origin,
            foreign_client,
            setting,
        }
    }

    #[test]
    fn another_products_idle_desktop_takes_the_decks_layout_by_default() {
        let policy = guest_layout_policy(facts(
            ConsoleOrigin::OtherProduct,
            ForeignClient::Absent,
            GuestLayoutSetting::default(),
        ));
        assert_eq!(policy, Some(GuestLayoutPolicy::ApplyOnAttach));
    }

    #[test]
    fn only_another_products_desktop_keeps_the_decks_layout_when_the_deck_leaves() {
        assert_eq!(
            layout_departure(ConsoleOrigin::OtherProduct),
            LayoutDeparture::LeaveDecks
        );
        for origin in [ConsoleOrigin::DisplayManager, ConsoleOrigin::Arcen] {
            assert_eq!(layout_departure(origin), LayoutDeparture::RestoreOwn);
        }
    }

    #[test]
    fn an_attached_or_unknown_client_keeps_the_desktop_as_it_is_whatever_the_setting() {
        for setting in GuestLayoutSetting::ALL {
            assert_eq!(
                guest_layout_policy(facts(
                    ConsoleOrigin::OtherProduct,
                    ForeignClient::Attached,
                    setting
                )),
                Some(GuestLayoutPolicy::Shown(ShownBecause::ClientAttached))
            );
            assert_eq!(
                guest_layout_policy(facts(
                    ConsoleOrigin::OtherProduct,
                    ForeignClient::Unknown,
                    setting
                )),
                Some(GuestLayoutPolicy::Shown(ShownBecause::ClientUnknown))
            );
        }
    }

    #[test]
    fn a_product_still_leaving_keeps_its_layout() {
        use crate::console_session::UserSpaceInputCreators;
        // Field (#496): the client closed, its devices gone, the product's
        // server still held /dev/uhid while it ended.
        let leaving = ForeignClient::from_input(false, UserSpaceInputCreators::Other);
        assert_eq!(leaving, ForeignClient::Leaving);
        for setting in GuestLayoutSetting::ALL {
            assert_eq!(
                guest_layout_policy(facts(ConsoleOrigin::OtherProduct, leaving, setting)),
                Some(GuestLayoutPolicy::Shown(ShownBecause::ClientLeaving))
            );
        }
        // Holders that cannot be read never prove the product gone.
        assert_eq!(
            ForeignClient::from_input(false, UserSpaceInputCreators::Unknown),
            ForeignClient::Leaving
        );
        // Nobody outside Arcen and the desk's drivers: gone, laid out.
        let absent = ForeignClient::from_input(false, UserSpaceInputCreators::ArcenOnly);
        assert_eq!(absent, ForeignClient::Absent);
        assert_eq!(
            guest_layout_policy(facts(
                ConsoleOrigin::OtherProduct,
                absent,
                GuestLayoutSetting::Deck
            )),
            Some(GuestLayoutPolicy::ApplyOnAttach)
        );
        // A client's own keyboard or pointer is attached, whoever holds what.
        for holders in [
            UserSpaceInputCreators::ArcenOnly,
            UserSpaceInputCreators::Other,
            UserSpaceInputCreators::Unknown,
        ] {
            assert_eq!(
                ForeignClient::from_input(true, holders),
                ForeignClient::Attached
            );
        }
    }

    #[test]
    fn the_administrator_can_keep_the_other_products_layout() {
        assert_eq!(
            guest_layout_policy(facts(
                ConsoleOrigin::OtherProduct,
                ForeignClient::Absent,
                GuestLayoutSetting::Keep
            )),
            Some(GuestLayoutPolicy::Shown(ShownBecause::SettingKeep))
        );
    }

    #[test]
    fn a_console_that_is_not_another_products_has_no_guest_policy() {
        for origin in [ConsoleOrigin::DisplayManager, ConsoleOrigin::Arcen] {
            for client in [
                ForeignClient::Attached,
                ForeignClient::Absent,
                ForeignClient::Leaving,
                ForeignClient::Unknown,
            ] {
                assert_eq!(
                    guest_layout_policy(facts(origin, client, GuestLayoutSetting::Deck)),
                    None
                );
            }
        }
    }

    #[test]
    fn the_setting_reads_and_writes_its_tokens() {
        for setting in GuestLayoutSetting::ALL {
            assert_eq!(
                GuestLayoutSetting::from_token(setting.token()),
                Some(setting)
            );
            let json = serde_json::to_string(&setting).unwrap();
            assert_eq!(json, format!("\"{}\"", setting.token()));
            assert_eq!(
                serde_json::from_str::<GuestLayoutSetting>(&json).unwrap(),
                setting
            );
        }
        assert_eq!(GuestLayoutSetting::from_token("apply"), None);
    }
}
