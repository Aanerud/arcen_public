// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A display a Pier created for its Deck is never another display's mirror
//! (#842).
//!
//! A display that shows another display's picture has no desktop of its
//! own. macOS leaves a mirror set's slave out of the displays
//! `ScreenCaptureKit` may capture, so a session served on one starts with no
//! picture; and macOS keeps a person's Mirror choice against a display's
//! vendor, product and serial and applies it again to every display created
//! with that identity, so one choice broke every later session.
//!
//! The rule, for every display a Pier created to serve its Deck:
//!
//! - It may be the master of a mirror set (another display showing the
//!   Deck's picture): the picture is its own and stays capturable.
//! - A display it mirrors is taken out of the set, read back, and taken out
//!   again at most [`UNMIRROR_ATTEMPTS`] times in all ([`MirrorRepair`]).
//! - One that still mirrors refuses a session being set up
//!   ([`DisplayTruthReason::DisplayMirrored`], never the generic capture
//!   failure). A running session reports it once and carries on, and the
//!   display gets new attempts once it has read as its own again.
//!
//! A physical display is never this rule's: it judges only the displays the
//! Pier made. Reading the mirror set, the native transaction and the pauses
//! between attempts stay the Pier's.

use crate::display_truth::DisplayTruthReason;

/// How many times a Pier takes one display out of a mirror set, reading it
/// back after each, before it gives up on it.
pub const UNMIRROR_ATTEMPTS: u8 = 3;

/// A served display's place in a mirror set, as the operating system reads
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorRole {
    /// It shows its own picture: in no mirror set, or the master of one.
    Own,
    /// It shows the picture of `master`, by the operating system's display
    /// id.
    Mirrors { master: u32 },
}

impl MirrorRole {
    /// From the id of the display a display mirrors, `0` for none (macOS
    /// `CGDisplayMirrorsDisplay` answers `kCGNullDirectDisplay`, `0`).
    #[must_use]
    pub const fn from_master(master: u32) -> Self {
        if master == 0 {
            Self::Own
        } else {
            Self::Mirrors { master }
        }
    }
}

/// What a Pier does about a served display after one reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorStep {
    /// It shows its own picture. `recovered` when it mirrored at an earlier
    /// reading: an attempt worked, or someone set it back.
    Own { recovered: bool },
    /// Take it out of the mirror set; `attempt` counts from 1.
    TakeOut { attempt: u8, master: u32 },
    /// Every attempt is spent and it still mirrors `master`. A session being
    /// set up is refused ([`MirroredDisplay`]); a running one reports it
    /// once and carries on.
    GiveUp { master: u32 },
    /// Given up already: nothing more until it reads as its own.
    Spent,
}

/// One served display's repair, reading by reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MirrorRepair {
    used: u8,
    given_up: bool,
}

impl MirrorRepair {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            used: 0,
            given_up: false,
        }
    }

    /// Records one reading and says what to do next.
    pub const fn observe(&mut self, role: MirrorRole) -> MirrorStep {
        match role {
            MirrorRole::Own => {
                let recovered = self.used > 0;
                self.used = 0;
                self.given_up = false;
                MirrorStep::Own { recovered }
            }
            MirrorRole::Mirrors { master } => {
                if self.used < UNMIRROR_ATTEMPTS {
                    self.used += 1;
                    MirrorStep::TakeOut {
                        attempt: self.used,
                        master,
                    }
                } else if self.given_up {
                    MirrorStep::Spent
                } else {
                    self.given_up = true;
                    MirrorStep::GiveUp { master }
                }
            }
        }
    }
}

/// A served display that stayed another display's mirror after every
/// attempt ([`MirrorStep::GiveUp`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MirroredDisplay {
    /// The display the Pier created.
    pub display_id: u32,
    /// The display it mirrors.
    pub master: u32,
}

impl MirroredDisplay {
    /// The Pier's log line for it, led by
    /// [`DisplayTruthReason::DisplayMirrored`].
    #[must_use]
    pub fn message(self) -> String {
        DisplayTruthReason::DisplayMirrored.message(&self.to_string())
    }
}

impl std::fmt::Display for MirroredDisplay {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "display {} still mirrors display {} after {UNMIRROR_ATTEMPTS} attempts to take it \
             out of the mirror set",
            self.display_id, self.master
        )
    }
}

impl std::error::Error for MirroredDisplay {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_display_with_its_own_picture_is_left_alone() {
        let mut repair = MirrorRepair::new();
        assert_eq!(MirrorRole::from_master(0), MirrorRole::Own);
        assert_eq!(
            repair.observe(MirrorRole::from_master(0)),
            MirrorStep::Own { recovered: false }
        );
        assert_eq!(repair, MirrorRepair::new());
    }

    // The field case: macOS put the Pier's new display back into a saved
    // mirror set as the slave of the desk's display, id 3.
    #[test]
    fn a_mirroring_display_is_taken_out_and_read_back_as_its_own() {
        let mut repair = MirrorRepair::new();
        let mirrored = MirrorRole::from_master(3);
        assert_eq!(mirrored, MirrorRole::Mirrors { master: 3 });
        assert_eq!(
            repair.observe(mirrored),
            MirrorStep::TakeOut {
                attempt: 1,
                master: 3
            }
        );
        assert_eq!(
            repair.observe(MirrorRole::Own),
            MirrorStep::Own { recovered: true }
        );
        assert_eq!(repair, MirrorRepair::new());
    }

    #[test]
    fn a_display_that_stays_mirrored_is_given_up_once_and_tried_again_after_it_recovers() {
        let mut repair = MirrorRepair::new();
        let mirrored = MirrorRole::Mirrors { master: 3 };
        for attempt in 1..=UNMIRROR_ATTEMPTS {
            assert_eq!(
                repair.observe(mirrored),
                MirrorStep::TakeOut { attempt, master: 3 }
            );
        }
        assert_eq!(repair.observe(mirrored), MirrorStep::GiveUp { master: 3 });
        for _ in 0..5 {
            assert_eq!(repair.observe(mirrored), MirrorStep::Spent);
        }
        // Someone set it to Extended: a later Mirror is a new episode.
        assert_eq!(
            repair.observe(MirrorRole::Own),
            MirrorStep::Own { recovered: true }
        );
        assert_eq!(
            repair.observe(MirrorRole::Mirrors { master: 5 }),
            MirrorStep::TakeOut {
                attempt: 1,
                master: 5
            }
        );
    }

    #[test]
    fn a_refusal_is_led_by_its_code() {
        let refused = MirroredDisplay {
            display_id: 20,
            master: 3,
        };
        assert_eq!(
            DisplayTruthReason::DisplayMirrored.code(),
            "display_mirrored"
        );
        assert_eq!(
            refused.message(),
            "display_mirrored: display 20 still mirrors display 3 after 3 attempts to take it \
             out of the mirror set"
        );
    }
}
