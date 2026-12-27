// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! What the desk's own displays do while a Deck's displays are attached
//! (#843; ADR 0025 §6, amended 2026-12-08).
//!
//! A Pier that serves the Deck on displays of its own (the macOS Pier's
//! virtual displays) used to add them beside the desk's monitor and leave
//! that monitor the main display: menu bar, Dock, new windows and dialogs
//! opened where the Deck could not see them, and with Match My Layout the
//! desk's monitor was a desktop of its own. The Deck's layout owns the
//! desktop while it is attached:
//!
//! - **The Deck's primary is the main display.** It is placed at the
//!   desktop's origin, the Pier's other displays keep their places
//!   relative to it ([`plan_desk`]).
//! - **A desk display is never a desktop of its own.** Every display that is
//!   not one of the Pier's mirrors the Deck's primary, in that direction:
//!   the Pier's display is the mirror set's master, so it keeps its picture
//!   and stays capturable (the reverse is #842). What it shows follows the
//!   shared desk privacy decision ([`DeskDisplays::for_attachment`]):
//!   shown, it mirrors and stays lit, so people at the desk follow the
//!   session. A private desk is left as it is, as in the public release:
//!   it keeps its place and stays the main display, kept dark by the Pier's
//!   existing blanking. The arrangement is made before desk privacy is
//!   armed, so a mirror there would show the session on a lit desk (F-01),
//!   and a desk left at the origin unmirrored keeps the main display
//!   whatever the Deck's display asks for (LF-M01).
//! - **For the attachment only.** The Pier applies it for the login session,
//!   never saved, and gives each desk display back the mirror set it had
//!   before ([`give_back`]) on every ending; after an agent that died
//!   ([`left_behind`]) it undoes what the dead agent could not, giving a
//!   desk display back the mirror set the Pier kept for it
//!   ([`mirrors_text`], [`restored_master`]) or none (F-03).
//! - **Only once recorded.** The handshake plans the arrangement and changes
//!   nothing at the desk; it is applied after the lock guard is armed and
//!   the attachment recorded ([`ATTACH_STEPS`], [`mirrors_desk`]), so an
//!   agent that dies before then leaves a person's mirror sets untouched.
//!
//! Nothing changes when no display of the Pier's own serves the Deck (a
//! locked session's lock screen, the login window) or nobody's desktop is on
//! the desk (a developer's `serve`). Reading the displays, the native
//! transaction and its read-back stay the Pier's.

use super::desk_privacy::DeskPrivacyPlan;
use super::owner_death::OwnerDeathCover::{self, Guard, RecordOnly};

/// What the desk's displays do for one attachment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeskDisplays {
    /// Nothing at the desk is changed.
    LeaveAlone,
    /// A private desk: left as it is, not arranged (F-01, LF-M01), and
    /// kept dark by desk privacy.
    MirrorDark,
    /// Each desk display mirrors the Deck's primary and stays lit (the
    /// Deck's user, or the administrator, turned desk privacy off).
    MirrorShown,
}

impl DeskDisplays {
    /// For an attachment served on displays of the Pier's own
    /// (`on_pier_displays`) under `privacy`, which is `None` when nobody's
    /// desktop is on the desk (the login window, a developer's `serve`).
    #[must_use]
    pub const fn for_attachment(on_pier_displays: bool, privacy: Option<DeskPrivacyPlan>) -> Self {
        if !on_pier_displays {
            return Self::LeaveAlone;
        }
        match privacy {
            None | Some(DeskPrivacyPlan::NotShown) => Self::LeaveAlone,
            Some(plan) if plan.protects() => Self::MirrorDark,
            Some(_) => Self::MirrorShown,
        }
    }

    /// Whether the desk's displays are arranged at all: only a shown desk.
    #[must_use]
    pub const fn arranges(self) -> bool {
        matches!(self, Self::MirrorShown)
    }

    /// Stable log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::LeaveAlone => "leave_alone",
            Self::MirrorDark => "mirror_dark",
            Self::MirrorShown => "mirror_shown",
        }
    }
}

/// One step of attaching a Deck's displays to a shown desk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachStep {
    /// The handshake makes the Pier's displays; it changes nothing at the
    /// desk and only plans the arrangement.
    ServeDisplays,
    /// The lock guard is armed and the attachment recorded.
    ArmLockGuard,
    /// The desk is arranged: the Deck's primary main, each desk display a
    /// mirror of it ([`mirrors_desk`]).
    MirrorDesk,
}

/// The order a shown desk is attached in: a person's own mirror sets change
/// only once the attachment is recorded, because the recovery after an
/// agent that died gives them back from beside that record (F-03, A1-03).
/// Every ending before that leaves the desk as it was.
pub const ATTACH_STEPS: [AttachStep; 3] = [
    AttachStep::ServeDisplays,
    AttachStep::ArmLockGuard,
    AttachStep::MirrorDesk,
];

/// Whether the desk may be arranged under `cover`: only when the
/// attachment record was written, the record the recovery after an agent
/// that died is keyed on. A guard alone restores no mirror set.
#[must_use]
pub const fn mirrors_desk(cover: OwnerDeathCover) -> bool {
    matches!(cover, Guard { record: true } | RecordOnly)
}

/// One online display as the arrangement reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeskDisplay<K> {
    pub id: K,
    /// One of the Pier's own displays (the Deck's).
    pub pier_virtual: bool,
    /// The display it mirrors now, if any.
    pub mirrors: Option<K>,
}

/// A desk display the arrangement mirrors, with the mirror set it had, to
/// give back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeskMirror<K> {
    pub display: K,
    pub before: Option<K>,
}

/// One transaction: the Pier's displays at `origins` (the Deck's primary at
/// the desktop's origin, the others where they were relative to it), and
/// each of `mirrors` mirroring `main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeskArrangement<K> {
    pub main: K,
    pub origins: Vec<(K, i32, i32)>,
    pub mirrors: Vec<DeskMirror<K>>,
}

/// The arrangement for `desk`, or `None` when nothing is changed.
/// `session` is the attachment's own displays with their places now;
/// `primary` is the Deck's primary among them; `displays` is every online
/// display. A display that is the Pier's but not the session's is left
/// alone, and so is a desk display already mirroring `primary`, and every
/// desk display of a desk that must be dark ([`DeskDisplays::MirrorDark`]).
#[must_use]
pub fn plan_desk<K: Clone + PartialEq>(
    desk: DeskDisplays,
    primary: &K,
    session: &[(K, i32, i32)],
    displays: &[DeskDisplay<K>],
) -> Option<DeskArrangement<K>> {
    if !desk.arranges() {
        return None;
    }
    let &(_, primary_x, primary_y) = session.iter().find(|(id, _, _)| id == primary)?;
    let origins = session
        .iter()
        .map(|(id, x, y)| {
            (
                id.clone(),
                x.saturating_sub(primary_x),
                y.saturating_sub(primary_y),
            )
        })
        .collect();
    let mirrors = displays
        .iter()
        .filter(|display| {
            desk == DeskDisplays::MirrorShown
                && !display.pier_virtual
                && display.id != *primary
                && display.mirrors.as_ref() != Some(primary)
        })
        .map(|display| DeskMirror {
            display: display.id.clone(),
            before: display.mirrors.clone(),
        })
        .collect();
    Some(DeskArrangement {
        main: primary.clone(),
        origins,
        mirrors,
    })
}

/// Past every layout: a system that closes gaps puts the desk beside it.
const BESIDE_THE_DECK: i32 = 1 << 16;

/// A private desk made room for the Deck: where each display goes, and the
/// desk displays taken out of a mirror set of a Pier display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivateDesk<K> {
    pub origins: Vec<(K, i32, i32)>,
    pub released: Vec<K>,
}

/// The arrangement that makes the Deck's `primary` main while the desk is
/// private ([`DeskDisplays::MirrorDark`]), or `None` when the desk is not.
/// `displays` is every online display with its place. The Pier's displays go
/// to the origin as in [`plan_desk`]; the desk's go beside them as one block,
/// off the origin, which one left there keeps (LF-M01). None mirrors a Pier
/// display, so none can show the Deck's desktop, lit or dark (F-01); one that
/// mirrors another desk display follows it and is not moved.
#[must_use]
pub fn plan_private_desk<K: Clone + PartialEq>(
    desk: DeskDisplays,
    primary: &K,
    displays: &[(DeskDisplay<K>, i32, i32)],
) -> Option<PrivateDesk<K>> {
    if desk != DeskDisplays::MirrorDark {
        return None;
    }
    let pier = |id: &K| displays.iter().any(|(d, ..)| d.pier_virtual && d.id == *id);
    let &(_, main_x, main_y) = displays.iter().find(|(d, ..)| d.id == *primary)?;
    let own = displays
        .iter()
        .filter(|(d, ..)| !d.pier_virtual && d.mirrors.as_ref().is_none_or(pier))
        .collect::<Vec<_>>();
    let left = own.iter().map(|&&(_, x, _)| x).min().unwrap_or(0);
    let piers = displays.iter().filter(|(d, ..)| d.pier_virtual);
    Some(PrivateDesk {
        origins: piers
            .map(|(d, x, y)| (d.id.clone(), x - main_x, y - main_y))
            .chain(
                own.iter()
                    .map(|(d, x, y)| (d.id.clone(), BESIDE_THE_DECK + x - left, *y)),
            )
            .collect(),
        released: own
            .iter()
            .filter(|(d, ..)| d.mirrors.is_some())
            .map(|(d, ..)| d.id.clone())
            .collect(),
    })
}

/// What each mirrored desk display that is still `online` goes back to:
/// the display it mirrored before, when that one is online too, else
/// nothing.
#[must_use]
pub fn give_back<K: Clone + PartialEq>(
    mirrored: &[DeskMirror<K>],
    online: &[K],
) -> Vec<(K, Option<K>)> {
    mirrored
        .iter()
        .filter(|mirror| online.contains(&mirror.display))
        .map(|mirror| {
            (
                mirror.display.clone(),
                mirror
                    .before
                    .clone()
                    .filter(|before| online.contains(before)),
            )
        })
        .collect()
}

/// What a desk display mirrors once the agent that arranged it is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorMaster {
    /// Nothing.
    None,
    /// A display that is no longer online.
    Gone,
    /// One of the Pier's own displays.
    PierDisplay,
    /// Another desk display: a person's own mirror set.
    DeskDisplay,
}

/// Whether a display is taken out of its mirror set after an agent that
/// arranged the desk died (the lock guard, a restarted agent): a desk
/// display that mirrors one of the Pier's displays or one that is gone. A
/// person's own mirror set between desk displays is left alone, and so are
/// the Pier's displays (#842 judges those).
#[must_use]
pub const fn left_behind(pier_virtual: bool, master: MirrorMaster) -> bool {
    !pier_virtual && matches!(master, MirrorMaster::Gone | MirrorMaster::PierDisplay)
}

/// The first line of [`mirrors_text`].
const MIRRORS_HEADER: &str = "arcen-desk-mirrors 1";

/// `mirrored` as the text a Pier keeps beside its attachment record, one
/// `display before` line each (`0` for none), so a recovery after its agent
/// died knows the mirror set each desk display had (F-03).
#[must_use]
pub fn mirrors_text(mirrored: &[DeskMirror<u32>]) -> String {
    use std::fmt::Write as _;
    let mut text = format!("{MIRRORS_HEADER}\n");
    for mirror in mirrored {
        let _ = writeln!(text, "{} {}", mirror.display, mirror.before.unwrap_or(0));
    }
    text
}

/// The mirrors in `text` ([`mirrors_text`]); none when it is not that text.
#[must_use]
pub fn parse_mirrors(text: &str) -> Vec<DeskMirror<u32>> {
    let mut lines = text.lines();
    if lines.next() != Some(MIRRORS_HEADER) {
        return Vec::new();
    }
    lines
        .map_while(|line| {
            let (display, before) = line.split_once(' ')?;
            Some(DeskMirror {
                display: display.parse().ok()?,
                before: Some(before.parse().ok()?).filter(|before| *before != 0),
            })
        })
        .collect()
}

/// What a desk display [`left_behind`] by an agent that died mirrors
/// again: the display `recorded` says it mirrored before the attachment,
/// when that one is online and not one of the Pier's (`pier_display`);
/// otherwise nothing. A person's own mirror set comes back (F-03).
#[must_use]
pub fn restored_master<K: Clone + PartialEq>(
    recorded: &[DeskMirror<K>],
    display: &K,
    online: &[K],
    pier_display: impl Fn(&K) -> bool,
) -> Option<K> {
    recorded
        .iter()
        .find(|mirror| mirror.display == *display)?
        .before
        .clone()
        .filter(|before| before != display && online.contains(before) && !pier_display(before))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desk(id: u32, mirrors: Option<u32>) -> DeskDisplay<u32> {
        DeskDisplay {
            id,
            pier_virtual: false,
            mirrors,
        }
    }

    fn pier(id: u32) -> DeskDisplay<u32> {
        DeskDisplay {
            id,
            pier_virtual: true,
            mirrors: None,
        }
    }

    #[test]
    fn the_desk_follows_the_shared_privacy_decision() {
        use crate::console_session::desk_privacy::DeskPrivacyPlan::{
            BestEffort, DeckVisible, NotShown, OperatorOff, Required,
        };
        for plan in [Required, BestEffort] {
            assert_eq!(
                DeskDisplays::for_attachment(true, Some(plan)),
                DeskDisplays::MirrorDark
            );
        }
        for plan in [DeckVisible, OperatorOff] {
            assert_eq!(
                DeskDisplays::for_attachment(true, Some(plan)),
                DeskDisplays::MirrorShown
            );
        }
        // The lock screen or login window on the session's own display,
        // nothing at the desk, nobody's desktop: nothing changes.
        for (on_pier, plan) in [
            (false, Some(Required)),
            (false, Some(DeckVisible)),
            (true, Some(NotShown)),
            (true, None),
        ] {
            let desk = DeskDisplays::for_attachment(on_pier, plan);
            assert_eq!(desk, DeskDisplays::LeaveAlone);
            assert!(!desk.arranges());
            assert_eq!(
                plan_desk(desk, &20, &[(20, 1920, 0)], &[desk_display()]),
                None
            );
        }
    }

    fn desk_display() -> DeskDisplay<u32> {
        desk(3, None)
    }

    // The field case: a Mac Studio with a physical Dell display (id 3) as
    // main; the Deck's display (id 20) was added beside it at 2560,0.
    #[test]
    fn the_decks_primary_becomes_main_and_the_desk_display_mirrors_it() {
        let plan = plan_desk(
            DeskDisplays::MirrorShown,
            &20,
            &[(20, 2560, 0)],
            &[desk(3, None), pier(20)],
        )
        .expect("arranged");
        assert_eq!(plan.main, 20);
        assert_eq!(plan.origins, vec![(20, 0, 0)]);
        assert_eq!(
            plan.mirrors,
            vec![DeskMirror {
                display: 3,
                before: None
            }]
        );
    }

    // The arrangement is made before desk privacy is armed: a private desk
    // mirroring the Deck's primary would show the session on a lit desk
    // (F-01), and one left unmirrored at the origin keeps the main display,
    // so the arrangement could never read back (LF-M01). A private desk is
    // left as it is, as in the public release.
    #[test]
    fn a_desk_that_must_be_dark_is_left_as_it_is() {
        assert!(!DeskDisplays::MirrorDark.arranges());
        assert_eq!(
            plan_desk(
                DeskDisplays::MirrorDark,
                &20,
                &[(20, 2560, 0)],
                &[desk(3, None), desk(4, Some(3)), pier(20)],
            ),
            None
        );
    }

    // #1106: a laptop left of and below the main monitor, which a third
    // mirrors, and a fourth that mirrors the Deck's display.
    #[test]
    fn a_private_desk_moves_beside_the_deck_and_mirrors_nothing_of_it() {
        let displays = [
            (desk(3, None), 0, 0),
            (desk(1, None), -1800, 832),
            (desk(4, Some(3)), 0, 0),
            (desk(5, Some(20)), 2560, 0),
            (pier(20), 2560, 0),
            (pier(21), 4480, -120),
        ];
        let plan = plan_private_desk(DeskDisplays::MirrorDark, &20, &displays).expect("private");
        let right = BESIDE_THE_DECK;
        assert_eq!(
            plan.origins,
            [
                (20, 0, 0),
                (21, 1920, -120),
                (3, right + 1800, 0),
                (1, right, 832),
                (5, right + 4360, 0),
            ]
        );
        assert_eq!(plan.released, [5]);
        for other in [DeskDisplays::MirrorShown, DeskDisplays::LeaveAlone] {
            assert_eq!(plan_private_desk(other, &20, &displays), None);
        }
    }

    #[test]
    fn match_my_layout_keeps_its_shape_around_the_primary() {
        let plan = plan_desk(
            DeskDisplays::MirrorShown,
            &21,
            &[(21, 2560, 0), (22, 4480, -120)],
            &[desk(3, None), desk(4, Some(3)), pier(21), pier(22)],
        )
        .expect("arranged");
        assert_eq!(plan.origins, vec![(21, 0, 0), (22, 1920, -120)]);
        // A person's own mirror set (4 showing 3) is remembered to give back.
        assert_eq!(
            plan.mirrors,
            vec![
                DeskMirror {
                    display: 3,
                    before: None
                },
                DeskMirror {
                    display: 4,
                    before: Some(3)
                },
            ]
        );
        // A primary that is not one of the session's displays is no plan.
        assert_eq!(
            plan_desk(
                DeskDisplays::MirrorShown,
                &9,
                &[(21, 0, 0)],
                &[desk(3, None)]
            ),
            None
        );
    }

    #[test]
    fn the_desk_gets_back_the_mirror_sets_it_had() {
        let mirrored = [
            DeskMirror {
                display: 3,
                before: None,
            },
            DeskMirror {
                display: 4,
                before: Some(3),
            },
            DeskMirror {
                display: 5,
                before: Some(6),
            },
        ];
        // 5's master was unplugged, and 7 is not one the Pier mirrored.
        assert_eq!(
            give_back(&mirrored, &[3, 4, 5, 7, 20]),
            vec![(3, None), (4, Some(3)), (5, None)]
        );
        // A display unplugged during the session is not given anything.
        assert_eq!(give_back(&mirrored, &[4, 3]), vec![(3, None), (4, Some(3))]);
    }

    // B (4) mirrored A (3) before the attachment; both mirrored the Deck's
    // primary (20) when its agent died, so only what the Pier kept tells
    // them apart (F-03).
    #[test]
    fn after_a_dead_agent_a_persons_mirror_set_comes_back() {
        let plan = plan_desk(
            DeskDisplays::MirrorShown,
            &20,
            &[(20, 2560, 0)],
            &[desk(3, None), desk(4, Some(3)), desk(5, Some(21)), pier(20)],
        )
        .expect("arranged");
        let recorded = parse_mirrors(&mirrors_text(&plan.mirrors));
        assert_eq!(recorded, plan.mirrors);
        let pier_display = |display: &u32| *display >= 20;
        let online = [3, 4, 5, 20, 21];
        let restored =
            [3, 4, 5, 6].map(|display| restored_master(&recorded, &display, &online, pier_display));
        // 5 mirrored a Pier display (21), and 6 was never mirrored.
        assert_eq!(restored, [None, Some(3), None, None]);
        // Without A, B mirrors nothing; text that is not the Pier's is none.
        assert_eq!(restored_master(&recorded, &4, &[4], pier_display), None);
        assert_eq!(parse_mirrors("3 0\n"), Vec::new());
    }

    // The recovery after a dead agent is keyed on the attachment record
    // (F-03): a mirror set changed before the record exists has no owner to
    // give it back (A1-03).
    #[test]
    fn the_desks_mirror_sets_change_only_after_the_lock_guard_is_armed() {
        let position = |step| ATTACH_STEPS.iter().position(|s| *s == step).unwrap();
        assert!(position(AttachStep::ServeDisplays) < position(AttachStep::ArmLockGuard));
        assert!(position(AttachStep::ArmLockGuard) < position(AttachStep::MirrorDesk));
    }

    // B (4) mirrors A (3). A handshake that ends, or an agent that dies,
    // before the attachment is recorded never reaches the mirror step.
    #[test]
    fn a_failure_before_the_guard_is_armed_leaves_the_desks_mirror_sets_untouched() {
        let mut before_guard = ATTACH_STEPS
            .iter()
            .take_while(|step| **step != AttachStep::ArmLockGuard);
        assert!(before_guard.all(|step| *step != AttachStep::MirrorDesk));
        // Arming that wrote no record covers no mirror set either.
        assert!(!mirrors_desk(OwnerDeathCover::Uncovered));
        assert!(!mirrors_desk(Guard { record: false }));
        assert!(mirrors_desk(Guard { record: true }));
        assert!(mirrors_desk(RecordOnly));
    }

    #[test]
    fn after_a_dead_agent_only_what_it_arranged_is_undone() {
        assert!(left_behind(false, MirrorMaster::PierDisplay));
        assert!(left_behind(false, MirrorMaster::Gone));
        assert!(!left_behind(false, MirrorMaster::DeskDisplay));
        assert!(!left_behind(false, MirrorMaster::None));
        assert!(!left_behind(true, MirrorMaster::Gone));
        assert!(!left_behind(true, MirrorMaster::PierDisplay));
    }
}
