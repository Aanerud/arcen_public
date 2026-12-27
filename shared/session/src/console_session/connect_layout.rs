// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Whoever connects gets their own Deck's layout (ADR 0025 §6, amended
//! 2026-12-25, ED-0020).
//!
//! The Deck's displays replace the console's layout on every connection,
//! one display as much as several, in every Displays mode, whatever is
//! plugged into the host and whatever an earlier connection left: a fresh
//! sign-in, a sign-in that finds the console held for an earlier Deck, the
//! sign-in hand-over, a console Arcen owns, one at a desk and one another
//! product owns. The console's own layout comes back when the Deck leaves.
//! Native modes only on another product's desktop (§8), and never while
//! that product's client is attached.
//!
//! [`console_layout_ask`] decides which layout a joined console is asked
//! to take for the connecting Deck. Nothing an earlier connection left
//! decides it:
//!
//! - A sign-in never reattaches a console held for an earlier Deck: the
//!   same account's sign-in takes the held session over
//!   ([`crate::direct_reconnect::fresh_sign_in`]), which hands the console
//!   back ([`super::detached_hold::after_deck_left`]), and the sign-in joins
//!   it afresh with its own layout.
//! - A resume continues the attachment it resumes: its grant is bound to
//!   that attachment's whole layout request (each Pier's resume
//!   `TopologyBinding`), so a Deck whose layout changed signs in afresh.
//! - A layout journal only records what to put back; it never decides what
//!   is laid.

use super::ConsoleOrigin;

/// What the connecting Deck asks of the console's layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeckLayout {
    /// Several monitors: a committed plan of the console's own outputs.
    Monitors,
    /// One display, in any Displays mode.
    OneDisplay,
    /// Nothing the console could take (no display facts, or a plan for
    /// outputs that are not the console's).
    Nothing,
}

/// The layout a joined console is asked to take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleLayoutAsk {
    /// Every monitor of the Deck's plan.
    Monitors,
    /// The one served Deck display, at its size.
    OneDisplay,
    /// None: the Deck named no display the console could take, so the
    /// console is served as one picture at its own size.
    Keep,
}

impl ConsoleLayoutAsk {
    /// Stable token for logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Monitors => "monitors",
            Self::OneDisplay => "one_display",
            Self::Keep => "keep",
        }
    }
}

/// What a joined console is asked to take for `deck`, whoever started it.
///
/// The Deck's layout is always asked for: what the host has plugged in, who
/// owns the console and what an earlier connection left never decide it. A
/// console that cannot take one display is shown as it is and the Deck is
/// told; another product's desktop is judged once more by
/// [`super::guest_layout`] before anything changes (§8).
#[must_use]
pub const fn console_layout_ask(deck: DeckLayout) -> ConsoleLayoutAsk {
    match deck {
        DeckLayout::Monitors => ConsoleLayoutAsk::Monitors,
        DeckLayout::OneDisplay => ConsoleLayoutAsk::OneDisplay,
        DeckLayout::Nothing => ConsoleLayoutAsk::Keep,
    }
}

/// Whether Arcen resizes a joined console's X screen to the Deck's layout
/// (`RandR` `SetScreenSize`, within the largest screen its server takes).
/// Only its own login session (§10): its X server was created for the first
/// Deck's layout, nobody at the desk uses it, and a later Deck of the same
/// account is laid out to its own monitors on the heads the session has, a
/// larger or rotated layout included (#531). A console the display manager
/// or another product owns keeps its screen: a layout it cannot hold is
/// refused, and the Deck offered Primary Display Only.
#[must_use]
pub const fn resizes_screen(origin: ConsoleOrigin) -> bool {
    matches!(origin, ConsoleOrigin::Arcen)
}

/// Which layout of a joined console is its own: what a Deck's hand-back
/// puts back on the lock screen (ADR 0025 §6, §10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OwnLayout {
    /// What the console shows as the Deck is laid out.
    #[default]
    AsShown,
    /// What Arcen's own login session was created with, recorded once its
    /// X server proved it and before its desktop started (#540). The
    /// desktop lays a new account's monitors out itself as it starts
    /// (GNOME Shell on X11 switched a rotated head off), which is not the
    /// session's own layout.
    AsCreated,
}

impl OwnLayout {
    /// Stable token for logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::AsShown => "as_shown",
            Self::AsCreated => "as_created",
        }
    }
}

/// The console's own layout for the sign-in that joins it. Only the sign-in
/// that created Arcen's own login session (§10) restores the layout it was
/// created with: no later one finds the desktop starting, and whatever the
/// account arranged at the desk since is its own.
#[must_use]
pub const fn own_layout(origin: ConsoleOrigin, created_by_this_sign_in: bool) -> OwnLayout {
    match origin {
        ConsoleOrigin::Arcen if created_by_this_sign_in => OwnLayout::AsCreated,
        _ => OwnLayout::AsShown,
    }
}

/// What a Deck's hand-back does with the console's layout, once the session
/// is locked (ADR 0025 §6, §10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutHandBack {
    /// Nothing yet: the Deck is held for its resume, and the layout it was
    /// laid out to (on Arcen's own login session, the desk kept dark beside
    /// the Deck's heads) stays until the hold ends, so the resumed capture
    /// finds its outputs.
    Hold,
    /// The Deck's layout departs: the console's own comes back (on Arcen's
    /// own login session, the desk with it), or it stays on another
    /// product's desktop.
    Depart,
    /// No layout of the Deck's is held (none was asked for, or it failed
    /// and was put back), but the sign-in that created Arcen's own login
    /// session owes the desk the monitors it had before the session took
    /// the GPU (#520): the hand-back sets them back itself (#570).
    SetBackDesk,
    /// Nothing to put back.
    Nothing,
}

impl LayoutHandBack {
    /// Stable token for logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Hold => "hold",
            Self::Depart => "depart",
            Self::SetBackDesk => "set_back_desk",
            Self::Nothing => "nothing",
        }
    }
}

/// What the hand-back of a Deck whose console's own layout is `own` does:
/// `laid` when a layout of the Deck's is held on the console,
/// `held_for_resume` while the Deck is held for its resume. The desk is
/// owed from the moment Arcen's own login session runs (its X server starts
/// with the desk's heads off), whether or not a layout was ever laid, so
/// every hand-back of the creating sign-in that is not a resume hold gives
/// it back.
#[must_use]
pub const fn layout_hand_back(own: OwnLayout, laid: bool, held_for_resume: bool) -> LayoutHandBack {
    let owes_desk = matches!(own, OwnLayout::AsCreated);
    if held_for_resume && (laid || owes_desk) {
        LayoutHandBack::Hold
    } else if laid {
        LayoutHandBack::Depart
    } else if owes_desk {
        LayoutHandBack::SetBackDesk
    } else {
        LayoutHandBack::Nothing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_creating_sign_in_sets_the_desk_back_with_or_without_a_layout() {
        // #570: no layout asked for (or one that failed) still owes the desk.
        assert_eq!(
            layout_hand_back(OwnLayout::AsCreated, false, false),
            LayoutHandBack::SetBackDesk
        );
        // A laid layout carries the desk itself as it departs.
        assert_eq!(
            layout_hand_back(OwnLayout::AsCreated, true, false),
            LayoutHandBack::Depart
        );
        // A resume hold keeps the Deck's heads, laid out or not.
        for laid in [false, true] {
            assert_eq!(
                layout_hand_back(OwnLayout::AsCreated, laid, true),
                LayoutHandBack::Hold
            );
        }
    }

    #[test]
    fn a_console_arcen_did_not_create_owes_no_desk() {
        assert_eq!(
            layout_hand_back(OwnLayout::AsShown, false, false),
            LayoutHandBack::Nothing
        );
        assert_eq!(
            layout_hand_back(OwnLayout::AsShown, false, true),
            LayoutHandBack::Nothing
        );
        assert_eq!(
            layout_hand_back(OwnLayout::AsShown, true, false),
            LayoutHandBack::Depart
        );
        assert_eq!(
            layout_hand_back(OwnLayout::AsShown, true, true),
            LayoutHandBack::Hold
        );
    }

    #[test]
    fn only_the_sign_in_that_created_arcens_login_session_restores_it_as_created() {
        assert_eq!(own_layout(ConsoleOrigin::Arcen, true), OwnLayout::AsCreated);
        assert_eq!(own_layout(ConsoleOrigin::Arcen, false), OwnLayout::AsShown);
        for origin in [ConsoleOrigin::DisplayManager, ConsoleOrigin::OtherProduct] {
            for created in [false, true] {
                assert_eq!(own_layout(origin, created), OwnLayout::AsShown);
            }
        }
    }

    #[test]
    fn only_arcens_own_login_session_has_its_screen_resized() {
        assert!(resizes_screen(ConsoleOrigin::Arcen));
        assert!(!resizes_screen(ConsoleOrigin::DisplayManager));
        assert!(!resizes_screen(ConsoleOrigin::OtherProduct));
    }

    // ED-0020: before, a console at a desk kept its own layout for a
    // one-display Deck, and another product's desktop kept it for a Deck in
    // Primary Display Only.
    #[test]
    fn the_decks_layout_always_replaces_the_hosts() {
        assert_eq!(
            console_layout_ask(DeckLayout::Monitors),
            ConsoleLayoutAsk::Monitors
        );
        assert_eq!(
            console_layout_ask(DeckLayout::OneDisplay),
            ConsoleLayoutAsk::OneDisplay
        );
        assert_eq!(
            console_layout_ask(DeckLayout::Nothing),
            ConsoleLayoutAsk::Keep
        );
    }

    #[test]
    fn a_sign_in_never_finds_a_console_held_for_an_earlier_deck() {
        use super::super::detached_hold::{AfterDeckLeft, after_deck_left};
        use crate::direct_reconnect::{
            AccountPrincipal, FreshSignIn, SessionAttachment, fresh_sign_in,
        };
        let account = AccountPrincipal {
            name: "alice",
            id: 1000,
        };
        assert_eq!(
            fresh_sign_in(account, account, SessionAttachment::Detached),
            FreshSignIn::TakeOverDetached,
            "the same account's sign-in takes a held session over"
        );
        assert_eq!(
            after_deck_left(true, false),
            AfterDeckLeft::LeaveConsole,
            "and the console it held is handed back, so the sign-in joins it afresh"
        );
    }
}
