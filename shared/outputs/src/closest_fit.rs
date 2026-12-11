// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Which of a Deck's monitors a host shows, and on which of its outputs,
//! when it cannot apply the Deck's whole layout (ADR 0009, amendment
//! 2026-12-06).
//!
//! A closest fit always contains the Deck's primary (amendment 4) and as
//! many of its other monitors as the host's outputs can show; among sets of
//! the same size the Deck's roster order decides (3): a set holding an
//! earlier monitor wins. An output that cannot show one monitor is tried
//! for another, and a monitor no output can show is left out, never the
//! whole layout. The search is pure and bounded: a Deck asks for at most
//! four monitors.
//!
//! Each Pier says which pairs work (`usable`); what a pair needs (a mode, a
//! rotation, an encoder) is the Pier's fact, and which pairs are chosen is
//! this module's decision.

/// One monitor of the Deck's roster shown on one of the host's outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FitPair {
    /// The monitor's index in the Deck's roster.
    pub monitor: usize,
    /// The output's index in the host's inventory.
    pub output: usize,
}

/// The closest fit of `roster_len` monitors (the Deck's primary at
/// `primary`) onto `outputs` outputs, where `usable(monitor, output)` says
/// whether that output can show that monitor.
///
/// The pairs come in the order a Pier places them: the primary first, then
/// the other shown monitors in roster order. Each gets the first output, in
/// inventory order, that leaves the rest of the set showable, so a host
/// whose outputs all work shows the primary on its first output and the
/// next monitors on the next ones, as before. `None` when no output can
/// show the primary (or the roster or inventory is empty, or `primary` is
/// not in the roster).
#[must_use]
pub fn closest_fit(
    roster_len: usize,
    primary: usize,
    outputs: usize,
    usable: impl Fn(usize, usize) -> bool,
) -> Option<Vec<FitPair>> {
    closest_fit_planned(roster_len, primary, outputs, usable, |_| {
        Ok::<(), std::convert::Infallible>(())
    })
    .map(|(pairs, ())| pairs)
}

/// [`closest_fit`] for a Pier whose limits are not only pairwise: `plan`
/// plans each candidate set (a desktop that must stay within a size, or a
/// placement that must hold together) and the first set it plans wins, in
/// the same order as [`closest_fit`]. A set whose plan fails is passed
/// over for the next. With at most four monitors that is at most eight
/// sets, each planned once and purely.
pub fn closest_fit_planned<P, E>(
    roster_len: usize,
    primary: usize,
    outputs: usize,
    usable: impl Fn(usize, usize) -> bool,
    mut plan: impl FnMut(&[FitPair]) -> Result<P, E>,
) -> Option<(Vec<FitPair>, P)> {
    if primary >= roster_len || outputs == 0 {
        return None;
    }
    let others: Vec<usize> = (0..roster_len).filter(|index| *index != primary).collect();
    let largest = others.len().min(outputs - 1);
    for size in (0..=largest).rev() {
        for chosen in roster_ordered_subsets(&others, size) {
            let order: Vec<usize> = std::iter::once(primary).chain(chosen).collect();
            let mut taken = vec![false; outputs];
            let mut assigned = Vec::with_capacity(order.len());
            if !assign(&order, &mut taken, &mut assigned, &usable) {
                continue;
            }
            let pairs: Vec<FitPair> = order
                .into_iter()
                .zip(assigned)
                .map(|(monitor, output)| FitPair { monitor, output })
                .collect();
            if let Ok(planned) = plan(&pairs) {
                return Some((pairs, planned));
            }
        }
    }
    None
}

/// Every `size`-element subset of `items`, each in `items`' order, the
/// subsets ordered so one holding an earlier item comes first.
fn roster_ordered_subsets(items: &[usize], size: usize) -> Vec<Vec<usize>> {
    fn extend(
        items: &[usize],
        size: usize,
        start: usize,
        current: &mut Vec<usize>,
        out: &mut Vec<Vec<usize>>,
    ) {
        if current.len() == size {
            out.push(current.clone());
            return;
        }
        for index in start..items.len() {
            current.push(items[index]);
            extend(items, size, index + 1, current, out);
            current.pop();
        }
    }
    let mut out = Vec::new();
    extend(items, size, 0, &mut Vec::with_capacity(size), &mut out);
    out
}

/// Gives each monitor of `order` its first free usable output, backing up
/// when a later monitor would be left without one.
fn assign(
    order: &[usize],
    taken: &mut [bool],
    assigned: &mut Vec<usize>,
    usable: &impl Fn(usize, usize) -> bool,
) -> bool {
    let Some(&monitor) = order.get(assigned.len()) else {
        return true;
    };
    for output in 0..taken.len() {
        if taken[output] || !usable(monitor, output) {
            continue;
        }
        taken[output] = true;
        assigned.push(output);
        if assign(order, taken, assigned, usable) {
            return true;
        }
        assigned.pop();
        taken[output] = false;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(fit: &[FitPair]) -> Vec<(usize, usize)> {
        fit.iter().map(|pair| (pair.monitor, pair.output)).collect()
    }

    #[test]
    fn every_output_usable_keeps_the_primary_first_and_roster_order_after() {
        let fit = closest_fit(3, 1, 3, |_, _| true).expect("fit");
        assert_eq!(pairs(&fit), [(1, 0), (0, 1), (2, 2)]);
    }

    #[test]
    fn more_monitors_than_outputs_keeps_the_earliest_others() {
        let fit = closest_fit(4, 0, 2, |_, _| true).expect("fit");
        assert_eq!(pairs(&fit), [(0, 0), (1, 1)]);
    }

    #[test]
    fn a_monitor_no_output_can_show_is_left_out_not_the_layout() {
        // Monitor 1 fits nowhere (an output listing only an odd mode for
        // it); monitor 2 still gets the second output.
        let fit = closest_fit(3, 0, 2, |monitor, _| monitor != 1).expect("fit");
        assert_eq!(pairs(&fit), [(0, 0), (2, 1)]);
    }

    #[test]
    fn an_output_that_cannot_show_one_monitor_is_tried_for_another() {
        // Output 0 can only show monitor 1; the primary moves to output 1.
        let fit = closest_fit(2, 0, 2, |monitor, output| output != 0 || monitor == 1).expect("fit");
        assert_eq!(pairs(&fit), [(0, 1), (1, 0)]);
    }

    #[test]
    fn the_largest_set_wins_over_the_earlier_monitor() {
        // Monitors 1 and 2 both need output 1; 1 and 3 can both be shown.
        let usable = |monitor: usize, output: usize| match monitor {
            0 => output == 0,
            1 | 2 => output == 1,
            _ => output == 2,
        };
        let fit = closest_fit(4, 0, 3, usable).expect("fit");
        assert_eq!(pairs(&fit), [(0, 0), (1, 1), (3, 2)]);
    }

    #[test]
    fn a_set_its_plan_refuses_is_passed_over_for_the_next() {
        // Monitors 1 and 2 together overflow the desktop: the next set in
        // roster order (0, 1, 3) is planned instead, and nothing smaller.
        let mut planned = Vec::new();
        let fit = closest_fit_planned(
            4,
            0,
            4,
            |_, _| true,
            |pairs| {
                let set: Vec<usize> = pairs.iter().map(|pair| pair.monitor).collect();
                planned.push(set.clone());
                if set.contains(&1) && set.contains(&2) {
                    Err("too wide")
                } else {
                    Ok(set.len())
                }
            },
        )
        .expect("fit");
        assert_eq!(pairs(&fit.0), [(0, 0), (1, 1), (3, 2)]);
        assert_eq!(fit.1, 3);
        assert_eq!(planned, [vec![0, 1, 2, 3], vec![0, 1, 2], vec![0, 1, 3]]);
    }

    #[test]
    fn no_fit_without_the_primary() {
        assert_eq!(closest_fit(2, 0, 2, |monitor, _| monitor != 0), None);
        assert_eq!(closest_fit(2, 0, 0, |_, _| true), None);
        assert_eq!(closest_fit(0, 0, 2, |_, _| true), None);
    }
}
