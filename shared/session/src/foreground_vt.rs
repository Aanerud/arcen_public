// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The virtual terminal in front, around a short-lived X server a Pier
//! starts for itself.
//!
//! A Pier that probes its GPU with an X server of its own (the Linux Pier's
//! start-time NVIDIA head probe) borrows a virtual terminal for a few
//! seconds: an X server on `seat0` always activates the terminal it runs on.
//! Starting or upgrading the Pier must not change which terminal is in
//! front of the desk, so the Pier notes the terminal in front before the
//! probe and decides afterwards, from what it then reads, whether to bring
//! it back. The decision never moves the desk away from a terminal someone
//! else chose while the probe ran (a person at the desk, a display manager
//! starting its login screen), and never acts on a reading it does not
//! have (#519).

/// What to do with the terminal in front after a probe X server ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeVtAfter {
    /// The terminal in front is the one that was in front before.
    Unchanged,
    /// The probe left its own terminal in front: activate `to`, the one
    /// that was in front before it started.
    Restore {
        /// The terminal to bring back.
        to: u32,
        /// The probe's terminal, in front now.
        from: u32,
    },
    /// Another terminal than the probe's is in front now: something other
    /// than the probe moved it. It is left as it is.
    MovedByOther {
        /// The terminal in front before the probe.
        before: u32,
        /// The terminal in front now.
        now: u32,
    },
    /// The probe's terminal is in front but it is not known which terminal
    /// the probe ran on, so the change cannot be attributed to it: nothing
    /// is changed.
    Unattributed {
        /// The terminal in front before the probe.
        before: u32,
        /// The terminal in front now.
        now: u32,
    },
    /// The terminal in front before or after is not known: nothing is
    /// changed.
    Unknown,
}

impl ProbeVtAfter {
    /// A stable label for logs.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Restore { .. } => "restore",
            Self::MovedByOther { .. } => "moved_by_other",
            Self::Unattributed { .. } => "unattributed",
            Self::Unknown => "unknown",
        }
    }
}

/// Decides, after a probe X server ended, whether the terminal that was in
/// front before it started is brought back.
///
/// `before` is the terminal in front before the probe started, `probe` the
/// terminal the probe was started on (the free terminal it was given), and
/// `now` the terminal in front now. Terminal numbers start at 1; `None` or
/// 0 is an unread value. Only a probe that left its own terminal in front
/// is undone.
#[must_use]
pub fn after_probe(before: Option<u32>, probe: Option<u32>, now: Option<u32>) -> ProbeVtAfter {
    let known = |vt: Option<u32>| vt.filter(|vt| *vt > 0);
    let (Some(before), Some(now)) = (known(before), known(now)) else {
        return ProbeVtAfter::Unknown;
    };
    if before == now {
        return ProbeVtAfter::Unchanged;
    }
    match known(probe) {
        Some(probe) if probe == now => ProbeVtAfter::Restore {
            to: before,
            from: now,
        },
        Some(_) => ProbeVtAfter::MovedByOther { before, now },
        None => ProbeVtAfter::Unattributed { before, now },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_probe_that_left_its_terminal_in_front_is_undone() {
        // The field case: the desk on vt7 (a display manager's terminal),
        // the probe given the free vt1, vt1 in front afterwards.
        assert_eq!(
            after_probe(Some(7), Some(1), Some(1)),
            ProbeVtAfter::Restore { to: 7, from: 1 }
        );
    }

    #[test]
    fn nothing_moves_when_the_desk_is_where_it_was() {
        assert_eq!(
            after_probe(Some(7), Some(1), Some(7)),
            ProbeVtAfter::Unchanged
        );
        // The probe was given the terminal already in front.
        assert_eq!(
            after_probe(Some(2), Some(2), Some(2)),
            ProbeVtAfter::Unchanged
        );
    }

    #[test]
    fn a_terminal_someone_else_chose_meanwhile_is_kept() {
        assert_eq!(
            after_probe(Some(7), Some(1), Some(3)),
            ProbeVtAfter::MovedByOther { before: 7, now: 3 }
        );
    }

    #[test]
    fn a_change_that_cannot_be_attributed_or_read_changes_nothing() {
        assert_eq!(
            after_probe(Some(7), None, Some(1)),
            ProbeVtAfter::Unattributed { before: 7, now: 1 }
        );
        assert_eq!(
            after_probe(Some(7), Some(0), Some(1)),
            ProbeVtAfter::Unattributed { before: 7, now: 1 }
        );
        assert_eq!(after_probe(None, Some(1), Some(1)), ProbeVtAfter::Unknown);
        assert_eq!(after_probe(Some(7), Some(1), None), ProbeVtAfter::Unknown);
        assert_eq!(
            after_probe(Some(0), Some(1), Some(1)),
            ProbeVtAfter::Unknown
        );
    }
}
