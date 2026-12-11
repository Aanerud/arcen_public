// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Did the operating system apply the layout a Pier committed to?
//!
//! One comparison of a committed plan with a fresh observation, the same on
//! every Pier: which outputs are there, in which order when order is a
//! claim, the screen they share, and each output's place, size, turn and
//! primary flag. It answers only "do these observations match this plan?";
//! what a Pier does about a mismatch (refuse, serve a revised plan, roll
//! back) stays the Pier's.
//!
//! The plan states its claims before the operating system is read: a field
//! the plan does not claim is never compared, and a claimed field the
//! observation could not read is a difference ([`Field`] in
//! [`TopologyDifference::Unproven`]), never a match. Outputs are matched by
//! a provider's own key, never by array position, name, size or a guessed
//! connector suffix. Coordinates carry their space ([`DesktopPixels`],
//! [`DisplayPoints`]), so a plan in one space cannot be compared with an
//! observation in another.
//!
//! This is evidence, not a verdict for the Deck: the Deck still checks what
//! the hello says against what it asked for
//! (`arcen_protocol::served_layout`), independently.

use std::fmt;
use std::marker::PhantomData;

use arcen_media::Rotation;

/// Pixels on a desktop the operating system composes (an X screen, the
/// Windows virtual desktop).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopPixels;

/// Points on a display arrangement measured in points (macOS
/// `CoreGraphics`), which differ from pixels on a scaled display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayPoints;

/// A coordinate space a plan and an observation share.
pub trait Space: private::Sealed {}
impl Space for DesktopPixels {}
impl Space for DisplayPoints {}

mod private {
    pub trait Sealed {}
    impl Sealed for super::DesktopPixels {}
    impl Sealed for super::DisplayPoints {}
}

/// An output's place and extent in one space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// A screen's extent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub width: u32,
    pub height: u32,
}

/// Whether the plan claims an order of its outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RosterOrder {
    /// Outputs are matched by key; the order they are read in says nothing.
    ByKey,
    /// The operating system's order is the capture ordinal of each output
    /// (`NvFBC` on Xorg), so it must be the plan's order, position for
    /// position.
    CaptureOrdinals,
}

/// What the plan claims about the screen its outputs share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundsRule {
    /// Not a claim.
    NotClaimed,
    /// The screen is exactly this size (a dedicated Xorg framebuffer).
    Equal(Extent),
    /// The screen holds at least this size (a joined console's screen).
    Contains(Extent),
}

/// A claim the plan makes about one field, or none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect<T> {
    NotClaimed,
    Equal(T),
}

/// A field as the operating system answered: its value, or that it could
/// not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fact<T> {
    Known(T),
    Unreadable,
}

/// One output the plan committed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedRow<K> {
    pub key: K,
    pub placement: Expect<Placement>,
    pub rotation: Expect<Rotation>,
    pub primary: Expect<bool>,
}

/// One output the operating system reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedRow<K> {
    pub key: K,
    pub placement: Fact<Placement>,
    pub rotation: Fact<Rotation>,
    pub primary: Fact<bool>,
}

/// A plan that cannot be compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlannedTopologyError<K> {
    /// A plan with no output.
    Empty,
    /// Two planned outputs share a key.
    DuplicateKey(K),
}

impl<K: fmt::Debug> fmt::Display for PlannedTopologyError<K> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("a topology plan names no output"),
            Self::DuplicateKey(key) => write!(formatter, "a topology plan names {key:?} twice"),
        }
    }
}

impl<K: fmt::Debug> std::error::Error for PlannedTopologyError<K> {}

/// The outputs a Pier committed to, with every claim it makes about them,
/// fixed before the operating system is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedTopology<K, S: Space> {
    rows: Vec<PlannedRow<K>>,
    order: RosterOrder,
    bounds: BoundsRule,
    space: PhantomData<S>,
}

impl<K: PartialEq + Clone, S: Space> PlannedTopology<K, S> {
    /// A plan of `rows` in the plan's order.
    ///
    /// # Errors
    ///
    /// [`PlannedTopologyError`] for a plan with no output or a key named
    /// twice.
    pub fn new(
        rows: Vec<PlannedRow<K>>,
        order: RosterOrder,
        bounds: BoundsRule,
    ) -> Result<Self, PlannedTopologyError<K>> {
        if rows.is_empty() {
            return Err(PlannedTopologyError::Empty);
        }
        for (index, row) in rows.iter().enumerate() {
            if rows[..index].iter().any(|earlier| earlier.key == row.key) {
                return Err(PlannedTopologyError::DuplicateKey(row.key.clone()));
            }
        }
        Ok(Self {
            rows,
            order,
            bounds,
            space: PhantomData,
        })
    }

    /// The planned outputs, in the plan's order.
    #[must_use]
    pub fn rows(&self) -> &[PlannedRow<K>] {
        &self.rows
    }
}

/// What the operating system reports, in the order it reports it, read in
/// the same scope as the plan (all active outputs, or every output the
/// session owns).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedTopology<K, S: Space> {
    rows: Vec<ObservedRow<K>>,
    bounds: Fact<Extent>,
    space: PhantomData<S>,
}

impl<K, S: Space> ObservedTopology<K, S> {
    /// An observation of `rows` in the operating system's order, on a
    /// screen of `bounds`.
    #[must_use]
    pub const fn new(rows: Vec<ObservedRow<K>>, bounds: Fact<Extent>) -> Self {
        Self {
            rows,
            bounds,
            space: PhantomData,
        }
    }

    /// The observed outputs, in the operating system's order.
    #[must_use]
    pub fn rows(&self) -> &[ObservedRow<K>] {
        &self.rows
    }
}

/// A claimed field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Bounds,
    Placement,
    Rotation,
    Primary,
}

/// One way an observation differs from the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopologyDifference<K> {
    /// The operating system reports one output twice.
    Duplicate(K),
    /// The screen does not satisfy the plan's [`BoundsRule`].
    Bounds {
        expected: BoundsRule,
        observed: Extent,
    },
    /// An output the plan did not name.
    Unexpected(K),
    /// A planned output the operating system does not report.
    Missing(K),
    /// The plan claims capture ordinals and the output at `at` is not the
    /// planned one.
    CaptureOrder { at: usize, wanted: K, seen: K },
    /// An output's place or extent.
    Placement {
        key: K,
        expected: Placement,
        observed: Placement,
    },
    /// An output's turn.
    Rotation {
        key: K,
        expected: Rotation,
        observed: Rotation,
    },
    /// An output's primary flag.
    Primary {
        key: K,
        expected: bool,
        observed: bool,
    },
    /// A claimed field the operating system could not read (`key` is
    /// `None` for the screen).
    Unproven { field: Field, key: Option<K> },
}

/// Every way an observation differs from the plan, in a fixed order:
/// duplicates, the screen, outputs not planned, planned outputs missing,
/// capture order, then each planned output's fields in the plan's order.
/// Never empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopologyDiff<K> {
    differences: Vec<TopologyDifference<K>>,
}

impl<K> TopologyDiff<K> {
    /// Every difference, in the fixed order.
    #[must_use]
    pub fn differences(&self) -> &[TopologyDifference<K>] {
        &self.differences
    }

    /// The first difference, which a Pier that reports one reason reports.
    #[must_use]
    pub fn first(&self) -> &TopologyDifference<K> {
        &self.differences[0]
    }
}

/// The observation, proved to match the plan: its rows in the plan's
/// order, each matching every claim the plan made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedTopology<'a, K> {
    rows: Vec<&'a ObservedRow<K>>,
}

impl<K> VerifiedTopology<'_, K> {
    /// The observed outputs, in the plan's order.
    #[must_use]
    pub fn rows(&self) -> &[&ObservedRow<K>] {
        &self.rows
    }
}

/// Compares a fresh observation with the plan a Pier committed to.
///
/// # Errors
///
/// [`TopologyDiff`] naming every difference, when any claim of the plan
/// does not hold or cannot be proved.
pub fn compare_applied_topology<'a, K: PartialEq + Clone, S: Space>(
    expected: &PlannedTopology<K, S>,
    observed: &'a ObservedTopology<K, S>,
) -> Result<VerifiedTopology<'a, K>, TopologyDiff<K>> {
    let mut differences = roster_differences(expected, observed);
    let mut verified = Vec::with_capacity(expected.rows.len());
    for planned in &expected.rows {
        let Some(row) = observed.rows.iter().find(|row| row.key == planned.key) else {
            continue;
        };
        compare_field(
            planned.placement,
            row.placement,
            Field::Placement,
            &planned.key,
            &mut differences,
            |expected, observed| TopologyDifference::Placement {
                key: planned.key.clone(),
                expected,
                observed,
            },
        );
        compare_field(
            planned.rotation,
            row.rotation,
            Field::Rotation,
            &planned.key,
            &mut differences,
            |expected, observed| TopologyDifference::Rotation {
                key: planned.key.clone(),
                expected,
                observed,
            },
        );
        compare_field(
            planned.primary,
            row.primary,
            Field::Primary,
            &planned.key,
            &mut differences,
            |expected, observed| TopologyDifference::Primary {
                key: planned.key.clone(),
                expected,
                observed,
            },
        );
        verified.push(row);
    }
    if differences.is_empty() {
        Ok(VerifiedTopology { rows: verified })
    } else {
        Err(TopologyDiff { differences })
    }
}

/// Duplicates, the screen, outputs not planned, planned outputs missing and
/// capture order, in that order.
fn roster_differences<K: PartialEq + Clone, S: Space>(
    expected: &PlannedTopology<K, S>,
    observed: &ObservedTopology<K, S>,
) -> Vec<TopologyDifference<K>> {
    let mut differences = Vec::new();
    for (index, row) in observed.rows.iter().enumerate() {
        if observed.rows[..index]
            .iter()
            .any(|earlier| earlier.key == row.key)
            && !differences
                .iter()
                .any(|difference| matches!(difference, TopologyDifference::Duplicate(key) if *key == row.key))
        {
            differences.push(TopologyDifference::Duplicate(row.key.clone()));
        }
    }
    match (expected.bounds, observed.bounds) {
        (BoundsRule::NotClaimed, _) => {}
        (_, Fact::Unreadable) => differences.push(TopologyDifference::Unproven {
            field: Field::Bounds,
            key: None,
        }),
        (BoundsRule::Equal(want), Fact::Known(seen)) => {
            if want != seen {
                differences.push(TopologyDifference::Bounds {
                    expected: expected.bounds,
                    observed: seen,
                });
            }
        }
        (BoundsRule::Contains(want), Fact::Known(seen)) => {
            if seen.width < want.width || seen.height < want.height {
                differences.push(TopologyDifference::Bounds {
                    expected: expected.bounds,
                    observed: seen,
                });
            }
        }
    }
    for row in &observed.rows {
        if !expected.rows.iter().any(|planned| planned.key == row.key)
            && !differences
                .iter()
                .any(|difference| matches!(difference, TopologyDifference::Unexpected(key) if *key == row.key))
        {
            differences.push(TopologyDifference::Unexpected(row.key.clone()));
        }
    }
    for planned in &expected.rows {
        if !observed.rows.iter().any(|row| row.key == planned.key) {
            differences.push(TopologyDifference::Missing(planned.key.clone()));
        }
    }
    let roster_exact = differences.iter().all(|difference| {
        matches!(
            difference,
            TopologyDifference::Bounds { .. } | TopologyDifference::Unproven { .. }
        )
    });
    if expected.order == RosterOrder::CaptureOrdinals && roster_exact {
        for (at, (planned, row)) in expected.rows.iter().zip(&observed.rows).enumerate() {
            if planned.key != row.key {
                differences.push(TopologyDifference::CaptureOrder {
                    at,
                    wanted: planned.key.clone(),
                    seen: row.key.clone(),
                });
                break;
            }
        }
    }
    differences
}

fn compare_field<K: Clone, T: PartialEq + Copy>(
    expected: Expect<T>,
    observed: Fact<T>,
    field: Field,
    key: &K,
    differences: &mut Vec<TopologyDifference<K>>,
    differ: impl FnOnce(T, T) -> TopologyDifference<K>,
) {
    let Expect::Equal(want) = expected else {
        return;
    };
    match observed {
        Fact::Known(seen) if seen == want => {}
        Fact::Known(seen) => differences.push(differ(want, seen)),
        Fact::Unreadable => differences.push(TopologyDifference::Unproven {
            field,
            key: Some(key.clone()),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: i32, y: i32) -> Placement {
        Placement {
            x,
            y,
            width: 1_920,
            height: 1_080,
        }
    }

    fn planned(key: &str, placement: Placement, primary: bool) -> PlannedRow<String> {
        PlannedRow {
            key: key.to_owned(),
            placement: Expect::Equal(placement),
            rotation: Expect::Equal(Rotation::Degrees0),
            primary: Expect::Equal(primary),
        }
    }

    fn seen(key: &str, placement: Placement, primary: bool) -> ObservedRow<String> {
        ObservedRow {
            key: key.to_owned(),
            placement: Fact::Known(placement),
            rotation: Fact::Known(Rotation::Degrees0),
            primary: Fact::Known(primary),
        }
    }

    fn two(order: RosterOrder) -> PlannedTopology<String, DesktopPixels> {
        PlannedTopology::new(
            vec![
                planned("A", at(0, 0), true),
                planned("B", at(1_920, 0), false),
            ],
            order,
            BoundsRule::Equal(Extent {
                width: 3_840,
                height: 1_080,
            }),
        )
        .expect("plan")
    }

    fn screen(width: u32) -> Fact<Extent> {
        Fact::Known(Extent {
            width,
            height: 1_080,
        })
    }

    #[test]
    fn a_matching_observation_is_verified_in_plan_order() {
        let observed = ObservedTopology::new(
            vec![seen("B", at(1_920, 0), false), seen("A", at(0, 0), true)],
            screen(3_840),
        );
        let verified =
            compare_applied_topology(&two(RosterOrder::ByKey), &observed).expect("verified");
        let keys: Vec<&str> = verified.rows().iter().map(|row| row.key.as_str()).collect();
        assert_eq!(keys, ["A", "B"]);
    }

    #[test]
    fn a_display_moved_200_pixels_is_a_difference_even_on_the_same_side() {
        // The Deck's served-layout check compares sides and would call this
        // exact; the operating system's placement is not the plan.
        let observed = ObservedTopology::new(
            vec![seen("A", at(0, 0), true), seen("B", at(2_120, 0), false)],
            screen(4_040),
        );
        let diff = compare_applied_topology(&two(RosterOrder::ByKey), &observed).unwrap_err();
        assert!(diff.differences().contains(&TopologyDifference::Placement {
            key: "B".to_owned(),
            expected: at(1_920, 0),
            observed: at(2_120, 0),
        }));
    }

    #[test]
    fn capture_ordinals_refuse_a_shuffle_that_by_key_accepts() {
        let observed = ObservedTopology::new(
            vec![seen("B", at(1_920, 0), false), seen("A", at(0, 0), true)],
            screen(3_840),
        );
        assert!(compare_applied_topology(&two(RosterOrder::ByKey), &observed).is_ok());
        let diff =
            compare_applied_topology(&two(RosterOrder::CaptureOrdinals), &observed).unwrap_err();
        assert_eq!(
            diff.first(),
            &TopologyDifference::CaptureOrder {
                at: 0,
                wanted: "A".to_owned(),
                seen: "B".to_owned(),
            }
        );
    }

    #[test]
    fn a_trailing_duplicate_is_never_exact() {
        let observed = ObservedTopology::new(
            vec![
                seen("A", at(0, 0), true),
                seen("B", at(1_920, 0), false),
                seen("A", at(0, 0), true),
            ],
            screen(3_840),
        );
        let diff =
            compare_applied_topology(&two(RosterOrder::CaptureOrdinals), &observed).unwrap_err();
        assert_eq!(diff.first(), &TopologyDifference::Duplicate("A".to_owned()));
    }

    #[test]
    fn extra_missing_and_unreadable_facts_are_named_in_order() {
        let mut moved = seen("A", at(0, 0), true);
        moved.rotation = Fact::Unreadable;
        let observed = ObservedTopology::new(
            vec![moved, seen("C", at(1_920, 0), false)],
            Fact::Unreadable,
        );
        let diff = compare_applied_topology(&two(RosterOrder::ByKey), &observed).unwrap_err();
        assert_eq!(
            diff.differences(),
            [
                TopologyDifference::Unproven {
                    field: Field::Bounds,
                    key: None
                },
                TopologyDifference::Unexpected("C".to_owned()),
                TopologyDifference::Missing("B".to_owned()),
                TopologyDifference::Unproven {
                    field: Field::Rotation,
                    key: Some("A".to_owned())
                },
            ]
        );
    }

    #[test]
    fn a_larger_screen_satisfies_contains_but_not_equal() {
        let rows = vec![planned("A", at(0, 0), true)];
        let want = Extent {
            width: 1_920,
            height: 1_080,
        };
        let observed = ObservedTopology::<String, DesktopPixels>::new(
            vec![seen("A", at(0, 0), true)],
            screen(3_840),
        );
        let containing =
            PlannedTopology::new(rows.clone(), RosterOrder::ByKey, BoundsRule::Contains(want))
                .expect("plan");
        assert!(compare_applied_topology(&containing, &observed).is_ok());
        let exact =
            PlannedTopology::new(rows, RosterOrder::ByKey, BoundsRule::Equal(want)).expect("plan");
        assert!(matches!(
            compare_applied_topology(&exact, &observed)
                .unwrap_err()
                .first(),
            TopologyDifference::Bounds { .. }
        ));
    }

    #[test]
    fn a_field_the_plan_does_not_claim_is_not_compared() {
        let mut row = planned("A", at(0, 0), true);
        row.primary = Expect::NotClaimed;
        let plan = PlannedTopology::<String, DisplayPoints>::new(
            vec![row],
            RosterOrder::ByKey,
            BoundsRule::NotClaimed,
        )
        .expect("plan");
        let mut observed_row = seen("A", at(0, 0), false);
        observed_row.primary = Fact::Unreadable;
        let observed = ObservedTopology::new(vec![observed_row], Fact::Unreadable);
        assert!(compare_applied_topology(&plan, &observed).is_ok());
    }

    #[test]
    fn an_empty_plan_or_a_key_named_twice_is_not_a_plan() {
        assert_eq!(
            PlannedTopology::<String, DesktopPixels>::new(
                Vec::new(),
                RosterOrder::ByKey,
                BoundsRule::NotClaimed
            ),
            Err(PlannedTopologyError::Empty)
        );
        assert_eq!(
            PlannedTopology::<String, DesktopPixels>::new(
                vec![planned("A", at(0, 0), true), planned("A", at(0, 0), true)],
                RosterOrder::ByKey,
                BoundsRule::NotClaimed
            ),
            Err(PlannedTopologyError::DuplicateKey("A".to_owned()))
        );
    }
}
