// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Has Windows settled on a committed multi-display plan? The strict check a
//! Windows Pier polls after a topology commit, over the shared
//! [`crate::applied_topology`] comparison.
//!
//! Two readings, in the order the Pier takes them:
//!
//! 1. [`verify_settled_geometry`]: the capture-capable outputs on the plan's
//!    adapters (the inventory's scope, never every active display path):
//!    exactly the plan's outputs, keyed by adapter and target, each at its
//!    planned rectangle on the signed virtual desktop.
//! 2. [`verify_settled_rotations`]: each planned output's display path turned
//!    as planned. This reading claims the turns only; paths the plan does not
//!    name (another adapter's, an indirect display's) are not compared.
//!
//! Neither reading claims an order, a primary flag or a refresh, and neither
//! decides what happens on a mismatch: polling, the revised plan read back
//! after a timeout, rollback and the indirect display's own checks stay the
//! Pier's. Each mismatch is reported as the first one in the plan's order,
//! worded as the Pier has always worded it.

use std::fmt;

use arcen_media::Rotation;

use crate::applied_topology::{
    BoundsRule, DesktopPixels, Expect, Fact, ObservedRow, ObservedTopology, Placement, PlannedRow,
    PlannedTopology, RosterOrder, TopologyDiff, TopologyDifference, compare_applied_topology,
};
use crate::windows_topology::{AdapterLuid, WindowsMonitorPlan, WindowsTopologyPlan};

/// An output as the plan and the operating system key it: its adapter and
/// its target on that adapter.
pub type OutputKey = (AdapterLuid, u32);

/// One capture-capable output on the plan's adapters, as the inventory reads
/// it after the commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettledOutput {
    pub adapter_luid: AdapterLuid,
    pub target_id: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// One active display path's turn, as the display configuration reads it:
/// `None` for a turn Windows reports that Arcen does not name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettledPath {
    pub adapter_luid: AdapterLuid,
    pub target_id: u32,
    pub rotation: Option<Rotation>,
}

/// The first way the settled desktop is not yet the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettleMismatch {
    /// The plan itself cannot be compared (two monitors on one output).
    InvalidPlan(String),
    /// Not as many capture-capable outputs as planned monitors.
    OutputCount { observed: usize, planned: usize },
    /// A planned output is not among the capture-capable outputs.
    Missing { device_name: String },
    /// A planned output is at another rectangle.
    Geometry {
        device_name: String,
        observed: Placement,
        planned: Placement,
    },
    /// A planned output has no active display path.
    PathMissing { device_name: String },
    /// A planned output's path is turned otherwise, or by a turn Arcen does
    /// not name.
    Rotation {
        device_name: String,
        rotation: Rotation,
    },
}

impl fmt::Display for SettleMismatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPlan(reason) => {
                write!(
                    formatter,
                    "applied topology plan cannot be verified: {reason}"
                )
            }
            Self::OutputCount { observed, planned } => write!(
                formatter,
                "applied topology exposes {observed} capture-capable outputs instead of {planned}"
            ),
            Self::Missing { device_name } => write!(
                formatter,
                "applied output {device_name} is missing after topology commit"
            ),
            Self::Geometry {
                device_name,
                observed,
                planned,
            } => write!(
                formatter,
                "applied output {device_name} geometry is {}x{}@{},{} instead of {}x{}@{},{}",
                observed.width,
                observed.height,
                observed.x,
                observed.y,
                planned.width,
                planned.height,
                planned.x,
                planned.y
            ),
            Self::PathMissing { device_name } => {
                write!(formatter, "applied path {device_name} is missing")
            }
            Self::Rotation {
                device_name,
                rotation,
            } => write!(
                formatter,
                "applied output {device_name} rotation does not match {rotation:?}"
            ),
        }
    }
}

impl std::error::Error for SettleMismatch {}

const fn key(monitor: &WindowsMonitorPlan) -> OutputKey {
    (monitor.adapter_luid, monitor.target_id)
}

const fn placement(monitor: &WindowsMonitorPlan) -> Placement {
    Placement {
        x: monitor.x,
        y: monitor.y,
        width: monitor.width,
        height: monitor.height,
    }
}

fn planned(
    plan: &WindowsTopologyPlan,
    row: impl Fn(&WindowsMonitorPlan) -> PlannedRow<OutputKey>,
) -> Result<PlannedTopology<OutputKey, DesktopPixels>, SettleMismatch> {
    PlannedTopology::new(
        plan.monitors.iter().map(row).collect(),
        RosterOrder::ByKey,
        BoundsRule::NotClaimed,
    )
    .map_err(|error| SettleMismatch::InvalidPlan(error.to_string()))
}

/// The first difference about `monitor`, if any.
fn about<'a>(
    diff: &'a TopologyDiff<OutputKey>,
    monitor: &WindowsMonitorPlan,
) -> Option<&'a TopologyDifference<OutputKey>> {
    let wanted = key(monitor);
    diff.differences()
        .iter()
        .find(|difference| match difference {
            TopologyDifference::Missing(key)
            | TopologyDifference::Placement { key, .. }
            | TopologyDifference::Rotation { key, .. } => *key == wanted,
            TopologyDifference::Unproven { key, .. } => *key == Some(wanted),
            _ => false,
        })
}

/// Whether the capture-capable outputs on the plan's adapters are exactly
/// the plan's outputs, each at its planned rectangle.
///
/// # Errors
///
/// [`SettleMismatch`]: the output count first, then the first planned
/// monitor, in the plan's order, that is missing or elsewhere.
pub fn verify_settled_geometry(
    plan: &WindowsTopologyPlan,
    outputs: &[SettledOutput],
) -> Result<(), SettleMismatch> {
    let expected = planned(plan, |monitor| PlannedRow {
        key: key(monitor),
        placement: Expect::Equal(placement(monitor)),
        rotation: Expect::NotClaimed,
        primary: Expect::NotClaimed,
    })?;
    let observed = ObservedTopology::<OutputKey, DesktopPixels>::new(
        outputs
            .iter()
            .map(|output| ObservedRow {
                key: (output.adapter_luid, output.target_id),
                placement: Fact::Known(Placement {
                    x: output.x,
                    y: output.y,
                    width: output.width,
                    height: output.height,
                }),
                rotation: Fact::Unreadable,
                primary: Fact::Unreadable,
            })
            .collect(),
        Fact::Unreadable,
    );
    let Err(diff) = compare_applied_topology(&expected, &observed) else {
        return Ok(());
    };
    // A repeated or unplanned output with as many outputs as monitors always
    // leaves a planned one missing, reported below.
    if outputs.len() != plan.monitors.len() {
        return Err(SettleMismatch::OutputCount {
            observed: outputs.len(),
            planned: plan.monitors.len(),
        });
    }
    for monitor in &plan.monitors {
        match about(&diff, monitor) {
            Some(TopologyDifference::Missing(_)) => {
                return Err(SettleMismatch::Missing {
                    device_name: monitor.device_name.clone(),
                });
            }
            Some(TopologyDifference::Placement { observed, .. }) => {
                return Err(SettleMismatch::Geometry {
                    device_name: monitor.device_name.clone(),
                    observed: *observed,
                    planned: placement(monitor),
                });
            }
            _ => {}
        }
    }
    Err(SettleMismatch::InvalidPlan(format!(
        "unexpected difference {:?}",
        diff.first()
    )))
}

/// Whether each planned output's display path is turned as planned.
///
/// # Errors
///
/// [`SettleMismatch`] for the first planned monitor, in the plan's order,
/// with no active path or a different turn.
pub fn verify_settled_rotations(
    plan: &WindowsTopologyPlan,
    paths: &[SettledPath],
) -> Result<(), SettleMismatch> {
    let expected = planned(plan, |monitor| PlannedRow {
        key: key(monitor),
        placement: Expect::NotClaimed,
        rotation: Expect::Equal(monitor.rotation),
        primary: Expect::NotClaimed,
    })?;
    let observed = ObservedTopology::<OutputKey, DesktopPixels>::new(
        paths
            .iter()
            .map(|path| ObservedRow {
                key: (path.adapter_luid, path.target_id),
                placement: Fact::Unreadable,
                rotation: path.rotation.map_or(Fact::Unreadable, Fact::Known),
                primary: Fact::Unreadable,
            })
            .collect(),
        Fact::Unreadable,
    );
    let Err(diff) = compare_applied_topology(&expected, &observed) else {
        return Ok(());
    };
    // This reading claims the planned paths' turns only: paths the plan does
    // not name, and a planned path listed more than once (its first listing
    // is the one compared), are not differences here.
    for monitor in &plan.monitors {
        match about(&diff, monitor) {
            Some(TopologyDifference::Missing(_)) => {
                return Err(SettleMismatch::PathMissing {
                    device_name: monitor.device_name.clone(),
                });
            }
            Some(TopologyDifference::Rotation { .. } | TopologyDifference::Unproven { .. }) => {
                return Err(SettleMismatch::Rotation {
                    device_name: monitor.device_name.clone(),
                    rotation: monitor.rotation,
                });
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows_topology::tests::{generation, luid, monitor, output};
    use crate::windows_topology::{PhysicalOutputInventory, plan_topology};

    /// A primary and a portrait secondary on its left, on two adapters.
    fn plan_two_outputs() -> WindowsTopologyPlan {
        let inventory = PhysicalOutputInventory::new(vec![
            output(luid(1), 0, 1_920, 1_080),
            output(luid(2), 3, 1_920, 1_080),
        ])
        .expect("inventory");
        let requested = arcen_media::RequestedMonitorTopology::new(vec![
            monitor("primary", (0, 0), (2_560, 1_440), true, Rotation::Degrees0),
            monitor(
                "left",
                (-1_080, 0),
                (1_080, 1_920),
                false,
                Rotation::Degrees90,
            ),
        ])
        .expect("requested topology");
        plan_topology(&requested, generation(), &inventory).expect("plan")
    }

    fn settled(plan: &WindowsTopologyPlan) -> Vec<SettledOutput> {
        plan.monitors
            .iter()
            .map(|monitor| SettledOutput {
                adapter_luid: monitor.adapter_luid,
                target_id: monitor.target_id,
                x: monitor.x,
                y: monitor.y,
                width: monitor.width,
                height: monitor.height,
            })
            .collect()
    }

    fn paths(plan: &WindowsTopologyPlan) -> Vec<SettledPath> {
        plan.monitors
            .iter()
            .map(|monitor| SettledPath {
                adapter_luid: monitor.adapter_luid,
                target_id: monitor.target_id,
                rotation: Some(monitor.rotation),
            })
            .collect()
    }

    #[test]
    fn a_settled_plan_matches_in_any_order() {
        let plan = plan_two_outputs();
        let mut outputs = settled(&plan);
        outputs.reverse();
        assert_eq!(verify_settled_geometry(&plan, &outputs), Ok(()));
        let mut turns = paths(&plan);
        turns.reverse();
        turns.push(SettledPath {
            adapter_luid: luid(9),
            target_id: 0,
            rotation: Some(Rotation::Degrees90),
        });
        assert_eq!(
            verify_settled_rotations(&plan, &turns),
            Ok(()),
            "a path the plan does not name is not the rotation reading's to judge"
        );
    }

    #[test]
    fn the_output_count_is_reported_first_even_for_a_repeated_output() {
        let plan = plan_two_outputs();
        let mut outputs = settled(&plan);
        outputs.push(outputs[0]);
        assert_eq!(
            verify_settled_geometry(&plan, &outputs)
                .expect_err("three outputs")
                .to_string(),
            "applied topology exposes 3 capture-capable outputs instead of 2"
        );
    }

    #[test]
    fn a_repeated_output_in_place_of_a_planned_one_is_never_settled() {
        let plan = plan_two_outputs();
        let mut outputs = settled(&plan);
        outputs[1] = outputs[0];
        assert_eq!(
            verify_settled_geometry(&plan, &outputs),
            Err(SettleMismatch::Missing {
                device_name: plan.monitors[1].device_name.clone()
            })
        );
    }

    #[test]
    fn the_first_planned_monitor_in_error_is_reported_in_the_plan_order() {
        let plan = plan_two_outputs();
        let mut outputs = settled(&plan);
        outputs[0].x += 200;
        outputs[1].target_id += 40;
        let error = verify_settled_geometry(&plan, &outputs).expect_err("moved");
        let first = &plan.monitors[0];
        assert_eq!(
            error.to_string(),
            format!(
                "applied output {} geometry is {}x{}@{},{} instead of {}x{}@{},{}",
                first.device_name,
                first.width,
                first.height,
                first.x + 200,
                first.y,
                first.width,
                first.height,
                first.x,
                first.y
            ),
            "the first monitor's move, not the second's absence listed earlier in the diff"
        );
    }

    /// The two Windows readings have different scopes, on purpose. Drift
    /// and read-back are given every active output, so a display lit on
    /// another adapter is drift. The strict settle compares exactly the
    /// outputs it is given, without filtering: its narrower scope (the
    /// capture-capable outputs on the plan's adapters) is its caller's,
    /// the Pier's inventory read, so given that scope it settles, and given
    /// the extra display too it would not.
    #[test]
    fn an_extra_display_is_drift_and_the_settle_scope_is_the_callers() {
        use crate::windows_topology::{ActiveOutputPlacement, topology_drift};
        let plan = plan_two_outputs();
        assert_eq!(verify_settled_geometry(&plan, &settled(&plan)), Ok(()));
        let desk = ActiveOutputPlacement {
            adapter_luid: luid(9),
            target_id: 5,
            x: 2_560,
            y: 0,
            width: 1_920,
            height: 1_080,
        };
        let mut active = settled(&plan)
            .into_iter()
            .map(|output| ActiveOutputPlacement {
                adapter_luid: output.adapter_luid,
                target_id: output.target_id,
                x: output.x,
                y: output.y,
                width: output.width,
                height: output.height,
            })
            .collect::<Vec<_>>();
        assert_eq!(topology_drift(&plan, &active), None);
        active.push(desk);
        assert_eq!(
            topology_drift(&plan, &active).map(|drift| drift.unplanned),
            Some(vec![desk])
        );
        let mut unscoped = settled(&plan);
        unscoped.push(SettledOutput {
            adapter_luid: desk.adapter_luid,
            target_id: desk.target_id,
            x: desk.x,
            y: desk.y,
            width: desk.width,
            height: desk.height,
        });
        assert_eq!(
            verify_settled_geometry(&plan, &unscoped),
            Err(SettleMismatch::OutputCount {
                observed: 3,
                planned: 2
            }),
            "the settle does not filter; the Pier reads only the plan's adapters"
        );
    }

    #[test]
    fn the_right_geometry_cannot_hide_a_wrong_or_unnamed_turn() {
        let plan = plan_two_outputs();
        assert_eq!(verify_settled_geometry(&plan, &settled(&plan)), Ok(()));
        let mut turns = paths(&plan);
        turns[1].rotation = Some(Rotation::Degrees180);
        let second = &plan.monitors[1];
        assert_eq!(
            verify_settled_rotations(&plan, &turns)
                .expect_err("turned")
                .to_string(),
            format!(
                "applied output {} rotation does not match {:?}",
                second.device_name, second.rotation
            )
        );
        turns[1].rotation = None;
        assert!(matches!(
            verify_settled_rotations(&plan, &turns),
            Err(SettleMismatch::Rotation { .. })
        ));
        turns.remove(1);
        assert_eq!(
            verify_settled_rotations(&plan, &turns)
                .expect_err("no path")
                .to_string(),
            format!("applied path {} is missing", second.device_name)
        );
    }
}
