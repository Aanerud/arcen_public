// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A Windows Pier serves the displays Windows actually set (#605, #606).
//!
//! A multi-display plan names outputs by their display path
//! ([`AdapterLuid`] + target id, see [`crate::windows_topology`]) and asks
//! for one desktop rectangle each. What Windows does with it is the truth the
//! session is built from:
//!
//! 1. **Before the change** ([`bind_plan_targets`]): every planned display
//!    path must be active and show the planned monitor (the same device
//!    path, when the plan recorded one). A path that is not, but whose monitor Windows
//!    still shows under a new adapter LUID or target id (an indirect display
//!    driver restarting its adapter, Windows renumbering its sources) is
//!    rebound by the monitor's device path. A monitor that is gone is never
//!    applied: the plan is stale.
//! 2. **After the change** ([`read_back`]): the desktop Windows reports is
//!    read back. When every planned display is active and alone, at
//!    whatever size and place Windows set, the session is served from that
//!    reading; encoders, capture and the hello never use the plan's
//!    rectangles. The Deck's served-layout report names every display not
//!    served at the size it asked for.
//! 3. **When plan and reality disagree** ([`replan_after`]): a stale plan or
//!    a plan Windows refused, or a desktop that is not the plan's displays
//!    is planned again, once, from the displays as Windows now has them; a
//!    synthesized timing the GPU refuses is planned again at the modes the
//!    displays list. Only a second
//!    failure refuses the session, with the reason.
//! 4. **Putting the displays back** ([`bind_restore_targets`]): the desktop
//!    recorded before the change is restored by the paths Windows lists now.
//!    A recorded display whose adapter restarted (an indirect display driver
//!    restarting during verify, #613) is found by its monitor's device path
//!    and restored there, and the rollback succeeds; a recorded display
//!    Windows no longer shows is never applied, and the rollback fails with
//!    the recovery journal kept. Only a rollback that put the displays back
//!    is followed by a re-plan.

use std::time::Duration;

use arcen_media::{LayoutRect, Rotation, SessionMonitorId};

use crate::OutputStage;
use crate::windows_topology::{
    ActiveOutputPlacement, AdapterLuid, AvailableOutput, CaptureSelectorError,
    MAX_VIRTUAL_DESKTOP_DIMENSION_PX, TopologyDrift, WindowsTopologyPlan, resolve_capture_selector,
    signed_desktop_bounds, topology_drift,
};

/// One display path Windows reports active, read just before a plan is
/// applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTarget {
    pub adapter_luid: AdapterLuid,
    pub target_id: u32,
    /// See [`crate::windows_topology::AvailableOutput::monitor_path`].
    pub monitor_path: Option<String>,
    /// The `\\.\DISPLAYn` name of the path's source now. A rebound plan
    /// takes it: the name planned with is gone once the adapter restarted.
    pub device_name: Option<String>,
}

/// Whether a plan's display paths are the ones Windows has active now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetBinding {
    /// Every planned path is active as planned.
    Bound,
    /// Every planned monitor is active, some under a new adapter LUID or
    /// target id: the plan, rebound to them.
    Rebound(WindowsTopologyPlan),
    /// These planned displays (client display ids) have no active path.
    Stale(Vec<String>),
}

/// Checks `plan` against the display paths Windows has `active`, rebinding
/// a monitor whose path changed but whose monitor did not.
///
/// A rebind needs the monitor's device path on both sides and exactly one
/// active path showing it that no other planned monitor uses. Nothing else
/// (a `\\.\DISPLAYn` name, an adapter description, an output ordinal)
/// identifies a monitor across a change. A rebound monitor takes the path's
/// current `\\.\DISPLAYn` name; its DXGI ordinals are refreshed from a
/// fresh inventory with [`with_current_selectors`] before anything reads
/// them.
///
/// A path active under the planned ids is the planned display only when it
/// shows the same monitor: a monitor replaced on the same adapter and target
/// id, or one Windows can no longer read, is not bound by its ids. That
/// display is rebound by its device path when Windows shows it elsewhere,
/// and stale otherwise. A plan recorded without a monitor device path has
/// only its ids.
#[must_use]
pub fn bind_plan_targets(plan: &WindowsTopologyPlan, active: &[ActiveTarget]) -> TargetBinding {
    let is_bound = |adapter_luid: AdapterLuid, target_id: u32, planned: Option<&str>| {
        active.iter().any(|target| {
            target.adapter_luid == adapter_luid
                && target.target_id == target_id
                && match (planned, target.monitor_path.as_deref()) {
                    (Some(planned), Some(current)) => planned == current,
                    (Some(_), None) => false,
                    (None, _) => true,
                }
        })
    };
    let mut rebound = plan.clone();
    let mut stale = Vec::new();
    let mut changed = false;
    for index in 0..rebound.monitors.len() {
        let monitor = &rebound.monitors[index];
        if is_bound(
            monitor.adapter_luid,
            monitor.target_id,
            monitor.monitor_path.as_deref(),
        ) {
            continue;
        }
        let Some(path) = monitor.monitor_path.as_deref() else {
            stale.push(monitor.client_display_id.clone());
            continue;
        };
        let mut showing = active
            .iter()
            .filter(|target| target.monitor_path.as_deref() == Some(path));
        let (Some(target), None) = (showing.next(), showing.next()) else {
            stale.push(monitor.client_display_id.clone());
            continue;
        };
        let claimed = rebound.monitors.iter().enumerate().any(|(other, planned)| {
            other != index
                && planned.adapter_luid == target.adapter_luid
                && planned.target_id == target.target_id
        });
        if claimed {
            stale.push(monitor.client_display_id.clone());
            continue;
        }
        let monitor = &mut rebound.monitors[index];
        monitor.adapter_luid = target.adapter_luid;
        monitor.target_id = target.target_id;
        if let Some(device_name) = &target.device_name {
            monitor.device_name.clone_from(device_name);
        }
        changed = true;
    }
    if !stale.is_empty() {
        TargetBinding::Stale(stale)
    } else if changed {
        TargetBinding::Rebound(rebound)
    } else {
        TargetBinding::Bound
    }
}

/// `plan` with every monitor's current selectors (`\\.\DISPLAYn` name,
/// DXGI ordinals, adapter description) taken from `outputs`, a fresh
/// inventory, by its display path. Whatever reads a monitor's name or
/// ordinal after a rebind (Advanced Color's target lookup, the window-layout
/// record, capture) then names the display Windows has now.
///
/// # Errors
///
/// A planned display path the inventory does not resolve, exactly once.
pub fn with_current_selectors(
    plan: &WindowsTopologyPlan,
    outputs: &[AvailableOutput],
) -> Result<WindowsTopologyPlan, CaptureSelectorError> {
    let mut current = plan.clone();
    for monitor in &mut current.monitors {
        let selector = resolve_capture_selector(outputs, monitor.adapter_luid, monitor.target_id)?;
        monitor.global_index = selector.global_index;
        monitor.adapter_output_index = selector.adapter_output_index;
        monitor.adapter_name = selector.adapter_name;
        monitor.device_name = selector.device_name;
    }
    Ok(current)
}

/// The reason a display's applied media plan carries when Windows set it at
/// another size than the plan asked for: served at that size, nothing
/// scaled.
pub const SERVED_AS_WINDOWS_SET_REASON: &str = "served_as_windows_set";

/// One display Windows set at another size than the plan asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServedChange {
    pub session_monitor_id: SessionMonitorId,
    pub client_display_id: String,
    pub planned: (u32, u32),
    pub served: (u32, u32),
}

/// Why a plan cannot be served from what Windows set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanVsReality {
    /// A planned display is not active, or another display is.
    Desktop(TopologyDrift),
    /// The displays are the plan's, laid out so no session can be served
    /// from them (overlapping, the primary away from the origin, or a
    /// desktop past the encoder's ceiling).
    Unservable(String),
}

impl std::fmt::Display for PlanVsReality {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Desktop(drift) => write!(formatter, "the desktop is not the plan's: {drift}"),
            Self::Unservable(reason) => formatter.write_str(reason),
        }
    }
}

/// What the session is served from, once Windows set a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadBack {
    /// Windows set the plan exactly.
    AsPlanned,
    /// Windows set every planned display, alone, some at another place or
    /// size: the plan as Windows set it, and the displays whose size
    /// changed.
    Served {
        plan: WindowsTopologyPlan,
        changes: Vec<ServedChange>,
    },
    /// Not servable from this reading; plan again ([`replan_after`]).
    Replan(PlanVsReality),
}

/// Reads back what Windows set for `plan` from the outputs it reports
/// `active` (each source's desktop rectangle).
#[must_use]
pub fn read_back(plan: &WindowsTopologyPlan, active: &[ActiveOutputPlacement]) -> ReadBack {
    let Some(drift) = topology_drift(plan, active) else {
        return ReadBack::AsPlanned;
    };
    if !drift.unplanned.is_empty() || !drift.missing.is_empty() {
        return ReadBack::Replan(PlanVsReality::Desktop(drift));
    }
    let mut served = plan.clone();
    let mut changes = Vec::new();
    let mut rects = Vec::with_capacity(served.monitors.len());
    for monitor in &mut served.monitors {
        let Some(output) = active.iter().find(|output| {
            output.adapter_luid == monitor.adapter_luid && output.target_id == monitor.target_id
        }) else {
            return ReadBack::Replan(PlanVsReality::Desktop(drift));
        };
        if monitor.primary && (output.x, output.y) != (0, 0) {
            return ReadBack::Replan(PlanVsReality::Unservable(format!(
                "Windows placed the primary display {} at {},{}",
                monitor.client_display_id, output.x, output.y
            )));
        }
        let rect = match LayoutRect::new(output.x, output.y, output.width, output.height) {
            Ok(rect) => rect,
            Err(error) => {
                return ReadBack::Replan(PlanVsReality::Unservable(format!(
                    "display {} reads back as {}x{} at {},{}: {error}",
                    monitor.client_display_id, output.width, output.height, output.x, output.y
                )));
            }
        };
        if (output.width, output.height) != (monitor.width, monitor.height) {
            changes.push(ServedChange {
                session_monitor_id: monitor.session_monitor_id,
                client_display_id: monitor.client_display_id.clone(),
                planned: (monitor.width, monitor.height),
                served: (output.width, output.height),
            });
            (monitor.mode_width, monitor.mode_height) = match monitor.rotation {
                Rotation::Degrees90 | Rotation::Degrees270 => (output.height, output.width),
                Rotation::Degrees0 | Rotation::Degrees180 => (output.width, output.height),
            };
        }
        monitor.x = output.x;
        monitor.y = output.y;
        monitor.width = output.width;
        monitor.height = output.height;
        rects.push(rect);
    }
    if let Some((first, second)) = first_overlap(&rects) {
        return ReadBack::Replan(PlanVsReality::Unservable(format!(
            "Windows laid displays {} and {} over each other",
            served.monitors[first].client_display_id, served.monitors[second].client_display_id
        )));
    }
    let bounds = match signed_desktop_bounds(rects) {
        Ok(bounds) => bounds,
        Err(error) => return ReadBack::Replan(PlanVsReality::Unservable(error.to_string())),
    };
    if bounds.width > MAX_VIRTUAL_DESKTOP_DIMENSION_PX
        || bounds.height > MAX_VIRTUAL_DESKTOP_DIMENSION_PX
    {
        return ReadBack::Replan(PlanVsReality::Unservable(format!(
            "Windows set a {}x{} desktop, past the {MAX_VIRTUAL_DESKTOP_DIMENSION_PX}-pixel \
             ceiling",
            bounds.width, bounds.height
        )));
    }
    served.desktop_x = bounds.x;
    served.desktop_y = bounds.y;
    served.desktop_width = bounds.width;
    served.desktop_height = bounds.height;
    if let Err(error) = served.region_sets() {
        return ReadBack::Replan(PlanVsReality::Unservable(error.to_string()));
    }
    ReadBack::Served {
        plan: served,
        changes,
    }
}

fn first_overlap(rects: &[LayoutRect]) -> Option<(usize, usize)> {
    let span = |rect: &LayoutRect| {
        (
            i64::from(rect.x),
            i64::from(rect.y),
            i64::from(rect.x) + i64::from(rect.width),
            i64::from(rect.y) + i64::from(rect.height),
        )
    };
    for (first, a) in rects.iter().enumerate() {
        let (ax, ay, ar, ab) = span(a);
        for (offset, b) in rects[first + 1..].iter().enumerate() {
            let (bx, by, br, bb) = span(b);
            if ax < br && bx < ar && ay < bb && by < ab {
                return Some((first, first + 1 + offset));
            }
        }
    }
    None
}

/// How many times a session plans its displays again after Windows did not
/// match the plan, before it refuses.
pub const MAX_REPLANS: u32 = 1;

/// The setup time a re-plan needs left: reading the displays again, applying
/// and verifying the second plan, and starting capture on it before the
/// broker's readiness wait ends. Without it the session is refused with the
/// first failure's reason rather than ended by the broker. Measured on a
/// GRID vGPU Pier with two virtual displays (#609): about 3 s to read and
/// plan, 6 to 9 s to apply and verify, and 10 s from a verified plan to the
/// first frames of every display. The time left is counted with the one
/// re-plan extension of the setup budget
/// (`arcen_session::setup_budget::SetupExtension::Replan`), which the host
/// claims, from its broker too, as it plans again.
pub const REPLAN_SETUP_RESERVE: Duration = Duration::from_secs(20);

/// What a session plans again on, after a multi-display apply failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replan {
    /// The displays as Windows has them now: the plan was stale before the
    /// change (preflight), Windows refused to apply it (bind: a display
    /// path that went away while it was applied, #606), or what Windows set
    /// did not read back as servable (verify).
    CurrentDisplays,
    /// The same displays at the modes their drivers list: the GPU refused a
    /// synthesized timing the plan needed (bind). The Deck is told which
    /// display is not served at its size.
    ListedModes,
}

/// Whether, and on what, a multi-display apply that failed at `stage` is
/// planned again, after `replans` earlier re-plans, with `setup_left` of the
/// session's setup budget remaining once the re-plan's extension is counted.
///
/// A plan Windows did not match or refused is planned again from the
/// displays as they are, and a plan with a synthesized timing that failed to
/// bind at the modes the displays list. Nothing else is: a second failure,
/// a failed rollback (the displays are not known to be as they were) and a
/// setup with less than [`REPLAN_SETUP_RESERVE`] left refuse the session
/// with their reason. A rollback that found its displays re-enumerated and
/// restored them by monitor ([`RestoreTargets::Reenumerated`]) did not fail.
#[must_use]
pub fn replan_after(
    stage: OutputStage,
    rollback_failed: bool,
    replans: u32,
    synthesized_timing: bool,
    setup_left: Duration,
) -> Option<Replan> {
    if replans >= MAX_REPLANS || rollback_failed || setup_left < REPLAN_SETUP_RESERVE {
        return None;
    }
    match stage {
        OutputStage::Bind if synthesized_timing => Some(Replan::ListedModes),
        OutputStage::Preflight | OutputStage::Bind | OutputStage::Verify => {
            Some(Replan::CurrentDisplays)
        }
        OutputStage::Admission | OutputStage::Commit => None,
    }
}

/// One end of a display path: its source or its target, an id on an
/// adapter. Both change when the adapter restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathEnd {
    pub adapter_luid: AdapterLuid,
    pub id: u32,
}

/// A display path of the desktop recorded before a change, which a rollback
/// puts back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedPath {
    pub source: PathEnd,
    pub target: PathEnd,
    /// The monitor's device path, recorded with the path. See
    /// [`crate::windows_topology::AvailableOutput::monitor_path`].
    pub monitor_path: Option<String>,
}

/// A display path Windows lists now, active or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedPath {
    pub source: PathEnd,
    pub target: PathEnd,
    /// The monitor Windows shows on the path's target, when read. `None`
    /// when it could not be read, as for a target whose monitor is gone.
    pub monitor_path: Option<String>,
    pub active: bool,
    /// Whether Windows reports a monitor on the target
    /// (`targetInfo.targetAvailable`). All-path listings keep naming a
    /// target whose monitor was unplugged or turned off; it is never
    /// restored onto.
    pub available: bool,
}

/// Where a rollback puts each recorded display path back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreTargets {
    /// Windows lists every recorded path as it was recorded: restore the
    /// record as it is.
    AsRecorded,
    /// Some recorded displays were re-enumerated (their adapter restarted
    /// and came back with a new LUID or target id) and Windows shows each
    /// one's monitor on exactly one active path. The listed path every
    /// recorded path is restored on, by index into the listing, in record
    /// order.
    Reenumerated(Vec<usize>),
    /// These recorded displays (their monitor device path, or their target
    /// when they have none) are not listed as recorded and their monitor is
    /// not on exactly one active path. Nothing may be applied: the targets
    /// are gone.
    Missing(Vec<String>),
}

/// Binds the `recorded` desktop to the display paths Windows `listed` now,
/// by the same rule a plan is bound with ([`bind_plan_targets`]): a path
/// listed as recorded, on an available target that shows the recorded
/// monitor, is kept; one that is not is found by its monitor's device path
/// on exactly one active, available path no other recorded path takes. A
/// listed monitor that could not be read never matches a recorded one, so
/// a target whose monitor is gone is never restored onto as recorded. A
/// `\\.\DISPLAYn` name, an output ordinal or an adapter description never
/// identifies a display here.
#[must_use]
pub fn bind_restore_targets(recorded: &[RecordedPath], listed: &[ListedPath]) -> RestoreTargets {
    // A recorded monitor matches only the same monitor, read; a record
    // without one (no stable identity was captured) has only its ids.
    let same_monitor = |recorded: &RecordedPath, listed: &ListedPath| match (
        &recorded.monitor_path,
        &listed.monitor_path,
    ) {
        (Some(recorded), Some(listed)) => recorded == listed,
        (Some(_), None) => false,
        (None, _) => true,
    };
    let mut mapping: Vec<Option<usize>> = recorded
        .iter()
        .map(|path| {
            listed.iter().position(|current| {
                current.available
                    && current.source == path.source
                    && current.target == path.target
                    && same_monitor(path, current)
            })
        })
        .collect();
    let as_recorded = mapping.iter().all(Option::is_some);
    let mut missing = Vec::new();
    for index in 0..recorded.len() {
        if mapping[index].is_some() {
            continue;
        }
        let path = &recorded[index];
        let rebound = path.monitor_path.as_deref().and_then(|monitor| {
            let mut showing = listed.iter().enumerate().filter(|(_, current)| {
                current.active
                    && current.available
                    && current.monitor_path.as_deref() == Some(monitor)
            });
            match (showing.next(), showing.next()) {
                (Some((found, _)), None) => Some(found),
                _ => None,
            }
        });
        let taken = |found: usize| {
            mapping
                .iter()
                .flatten()
                .any(|&other| listed[other].target == listed[found].target)
        };
        match rebound {
            Some(found) if !taken(found) => mapping[index] = Some(found),
            _ => missing.push(path.monitor_path.clone().unwrap_or_else(|| {
                format!(
                    "target {} on adapter {:08x}{:08x}",
                    path.target.id,
                    path.target.adapter_luid.high_part,
                    path.target.adapter_luid.low_part
                )
            })),
        }
    }
    if !missing.is_empty() {
        RestoreTargets::Missing(missing)
    } else if as_recorded {
        RestoreTargets::AsRecorded
    } else {
        RestoreTargets::Reenumerated(mapping.into_iter().flatten().collect())
    }
}

#[cfg(test)]
mod tests {
    use arcen_media::{RequestedMonitorTopology, Rotation};

    use super::*;
    use crate::windows_topology::tests::{generation, luid, monitor, output};
    use crate::windows_topology::{PhysicalOutputInventory, plan_topology};

    const VDD: &str =
        r"\\?\DISPLAY#MTT1337#1&28a6823a&0&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
    const VDD2: &str =
        r"\\?\DISPLAY#MTT1337#1&28a6823a&0&UID257#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";

    /// Two virtual displays of one indirect display adapter, side by side.
    fn two_virtual_displays() -> WindowsTopologyPlan {
        let mut first = output(luid(7), 256, 1_920, 1_080);
        first.monitor_path = Some(VDD.to_string());
        let mut second = output(luid(7), 257, 1_920, 1_080);
        second.monitor_path = Some(VDD2.to_string());
        let inventory = PhysicalOutputInventory::new(vec![first, second]).expect("inventory");
        let requested = RequestedMonitorTopology::new(vec![
            monitor("a", (0, 0), (1_920, 1_080), true, Rotation::Degrees0),
            monitor("b", (1_920, 0), (1_920, 1_080), false, Rotation::Degrees0),
        ])
        .expect("requested topology");
        plan_topology(&requested, generation(), &inventory).expect("plan")
    }

    fn target(adapter: u32, target_id: u32, path: Option<&str>) -> ActiveTarget {
        ActiveTarget {
            adapter_luid: luid(adapter),
            target_id,
            monitor_path: path.map(str::to_string),
            device_name: Some(format!(r"\\.\DISPLAY{}", 16 + target_id - 256)),
        }
    }

    fn placed(plan: &WindowsTopologyPlan, index: usize) -> ActiveOutputPlacement {
        let monitor = &plan.monitors[index];
        ActiveOutputPlacement {
            adapter_luid: monitor.adapter_luid,
            target_id: monitor.target_id,
            x: monitor.x,
            y: monitor.y,
            width: monitor.width,
            height: monitor.height,
        }
    }

    #[test]
    fn a_plan_whose_paths_are_active_is_bound() {
        let plan = two_virtual_displays();
        let active = [
            target(7, 256, Some(VDD)),
            target(7, 257, Some(VDD2)),
            target(1, 24_835, None),
        ];
        assert_eq!(bind_plan_targets(&plan, &active), TargetBinding::Bound);
    }

    // #606: the virtual display driver's adapter came back under a new LUID
    // between planning and the change (the field saw a new \\.\DISPLAYn
    // name on every attempt). The monitors are the same.
    #[test]
    fn monitors_whose_adapter_restarted_are_rebound_by_their_device_path() {
        let plan = two_virtual_displays();
        let active = [target(9, 256, Some(VDD)), target(9, 257, Some(VDD2))];
        let TargetBinding::Rebound(rebound) = bind_plan_targets(&plan, &active) else {
            panic!("expected a rebind");
        };
        assert!(
            rebound
                .monitors
                .iter()
                .all(|monitor| monitor.adapter_luid == luid(9))
        );
        assert_eq!(
            rebound
                .monitors
                .iter()
                .map(|monitor| monitor.target_id)
                .collect::<Vec<_>>(),
            vec![256, 257]
        );
        assert_eq!(rebound.monitors[0].x, plan.monitors[0].x);
        // The names planned with are gone with the old adapter; Advanced
        // Color and the window-layout record look displays up by name.
        assert_eq!(
            rebound
                .monitors
                .iter()
                .map(|monitor| monitor.device_name.as_str())
                .collect::<Vec<_>>(),
            vec![r"\\.\DISPLAY16", r"\\.\DISPLAY17"]
        );
    }

    #[test]
    fn a_rebound_plan_takes_the_current_selectors_of_its_display_paths() {
        let plan = two_virtual_displays();
        let TargetBinding::Rebound(rebound) = bind_plan_targets(
            &plan,
            &[target(9, 256, Some(VDD)), target(9, 257, Some(VDD2))],
        ) else {
            panic!("expected a rebind");
        };
        let fresh = |target_id: u32, global_index: u32| AvailableOutput {
            global_index,
            adapter_output_index: global_index,
            device_name: format!(r"\\.\DISPLAY{}", 20 + global_index),
            ..output(luid(9), target_id, 1_920, 1_080)
        };
        let current = with_current_selectors(&rebound, &[fresh(257, 1), fresh(256, 2)])
            .expect("every path resolves");
        let selectors = current
            .monitors
            .iter()
            .map(|monitor| {
                (
                    monitor.target_id,
                    monitor.global_index,
                    monitor.adapter_output_index,
                    monitor.device_name.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            selectors,
            vec![(256, 2, 2, r"\\.\DISPLAY22"), (257, 1, 1, r"\\.\DISPLAY21")]
        );
        assert!(with_current_selectors(&rebound, &[fresh(256, 2)]).is_err());
    }

    #[test]
    fn a_monitor_that_is_gone_or_has_no_device_path_makes_the_plan_stale() {
        let plan = two_virtual_displays();
        assert_eq!(
            bind_plan_targets(&plan, &[target(7, 256, Some(VDD))]),
            TargetBinding::Stale(vec!["b".to_string()])
        );
        let mut nameless = plan.clone();
        nameless.monitors[1].monitor_path = None;
        assert_eq!(
            bind_plan_targets(
                &nameless,
                &[target(7, 256, Some(VDD)), target(9, 257, Some(VDD2))]
            ),
            TargetBinding::Stale(vec!["b".to_string()])
        );
    }

    #[test]
    fn a_device_path_another_planned_monitor_holds_is_never_taken() {
        let plan = two_virtual_displays();
        // Monitor b's path now shows on the target monitor a was planned
        // on, so a's target shows another monitor and a is stale too.
        let active = [target(7, 256, Some(VDD2))];
        assert_eq!(
            bind_plan_targets(&plan, &active),
            TargetBinding::Stale(vec!["a".to_string(), "b".to_string()])
        );
    }

    // R2-11: a monitor replaced on the same adapter and target id between
    // planning and apply is not the planned display.
    #[test]
    fn planned_ids_showing_another_monitor_are_not_bound() {
        const OTHER: &str =
            r"\?\DISPLAY#DEL4242#5&1&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
        let plan = two_virtual_displays();
        assert_eq!(
            bind_plan_targets(
                &plan,
                &[target(7, 256, Some(VDD)), target(7, 257, Some(OTHER))]
            ),
            TargetBinding::Stale(vec!["b".to_string()])
        );
        assert_eq!(
            bind_plan_targets(&plan, &[target(7, 256, Some(VDD)), target(7, 257, None)]),
            TargetBinding::Stale(vec!["b".to_string()])
        );
        // The planned monitor moved to a new target: rebound there.
        let TargetBinding::Rebound(rebound) = bind_plan_targets(
            &plan,
            &[
                target(7, 256, Some(VDD)),
                target(7, 257, Some(OTHER)),
                target(7, 258, Some(VDD2)),
            ],
        ) else {
            panic!("expected a rebind");
        };
        assert_eq!(rebound.monitors[1].target_id, 258);
        // A plan recorded without an identity has only its ids.
        let mut nameless = plan.clone();
        nameless.monitors[1].monitor_path = None;
        assert_eq!(
            bind_plan_targets(
                &nameless,
                &[target(7, 256, Some(VDD)), target(7, 257, Some(OTHER))]
            ),
            TargetBinding::Bound
        );
    }

    #[test]
    fn a_desktop_windows_set_as_planned_is_served_as_planned() {
        let plan = two_virtual_displays();
        let active = [placed(&plan, 0), placed(&plan, 1)];
        assert_eq!(read_back(&plan, &active), ReadBack::AsPlanned);
    }

    // #605: the session is built from what Windows set. A display Windows
    // set a line short is served at that size, padded to an even stream,
    // and named as changed; nothing downstream sees the plan's size.
    #[test]
    fn a_display_windows_set_at_another_size_is_served_at_that_size() {
        let plan = two_virtual_displays();
        let mut second = placed(&plan, 1);
        second.height = 1_079;
        let ReadBack::Served {
            plan: served,
            changes,
        } = read_back(&plan, &[placed(&plan, 0), second])
        else {
            panic!("expected the read-back to be served");
        };
        assert_eq!(
            changes,
            vec![ServedChange {
                session_monitor_id: plan.monitors[1].session_monitor_id,
                client_display_id: "b".to_string(),
                planned: (1_920, 1_080),
                served: (1_920, 1_079),
            }]
        );
        let monitor = &served.monitors[1];
        assert_eq!((monitor.width, monitor.height), (1_920, 1_079));
        assert_eq!((monitor.mode_width, monitor.mode_height), (1_920, 1_079));
        assert_eq!(monitor.stream_size(), (1_920, 1_080));
        assert_eq!(
            (served.desktop_width, served.desktop_height),
            (3_840, 1_080)
        );
        assert_eq!(
            read_back(&served, &[placed(&plan, 0), second]),
            ReadBack::AsPlanned
        );
    }

    #[test]
    fn a_display_windows_moved_and_resized_is_served_where_windows_put_it() {
        let plan = two_virtual_displays();
        let second = ActiveOutputPlacement {
            x: 1_920,
            y: 0,
            width: 1_280,
            height: 720,
            ..placed(&plan, 1)
        };
        let ReadBack::Served { plan: served, .. } = read_back(&plan, &[placed(&plan, 0), second])
        else {
            panic!("expected the read-back to be served");
        };
        assert_eq!(
            (served.desktop_width, served.desktop_height),
            (3_200, 1_080)
        );
    }

    #[test]
    fn a_missing_or_unplanned_display_is_planned_again() {
        let plan = two_virtual_displays();
        assert!(matches!(
            read_back(&plan, &[placed(&plan, 0)]),
            ReadBack::Replan(PlanVsReality::Desktop(_))
        ));
        let desk = ActiveOutputPlacement {
            adapter_luid: luid(1),
            target_id: 24_835,
            x: 3_840,
            y: 0,
            width: 2_560,
            height: 1_440,
        };
        assert!(matches!(
            read_back(&plan, &[placed(&plan, 0), placed(&plan, 1), desk]),
            ReadBack::Replan(PlanVsReality::Desktop(_))
        ));
    }

    /// A display Windows lists twice, the second time elsewhere, is never
    /// served from its first listing: the reading is planned again.
    #[test]
    fn a_display_listed_twice_is_planned_again_not_served_from_its_first_listing() {
        let plan = two_virtual_displays();
        let moved_twin = ActiveOutputPlacement {
            x: 1_000,
            ..placed(&plan, 1)
        };
        let ReadBack::Replan(PlanVsReality::Desktop(drift)) =
            read_back(&plan, &[placed(&plan, 0), placed(&plan, 1), moved_twin])
        else {
            panic!("a repeated display must be planned again");
        };
        assert_eq!(drift.unplanned, vec![moved_twin]);
    }

    #[test]
    fn overlapping_displays_or_a_moved_primary_are_planned_again() {
        let plan = two_virtual_displays();
        let overlapping = ActiveOutputPlacement {
            x: 1_000,
            ..placed(&plan, 1)
        };
        assert!(matches!(
            read_back(&plan, &[placed(&plan, 0), overlapping]),
            ReadBack::Replan(PlanVsReality::Unservable(_))
        ));
        let primary = ActiveOutputPlacement {
            x: -1_920,
            ..placed(&plan, 0)
        };
        let second = ActiveOutputPlacement {
            x: 0,
            ..placed(&plan, 1)
        };
        assert!(matches!(
            read_back(&plan, &[primary, second]),
            ReadBack::Replan(PlanVsReality::Unservable(_))
        ));
    }

    #[test]
    fn a_plan_is_made_again_once_and_only_for_a_disagreement() {
        use Replan::{CurrentDisplays, ListedModes};
        let left = REPLAN_SETUP_RESERVE;
        assert_eq!(
            replan_after(OutputStage::Preflight, false, 0, false, left),
            Some(CurrentDisplays)
        );
        assert_eq!(
            replan_after(OutputStage::Verify, false, 0, true, left),
            Some(CurrentDisplays)
        );
        assert_eq!(
            replan_after(OutputStage::Bind, false, 0, true, left),
            Some(ListedModes)
        );
        assert_eq!(
            replan_after(OutputStage::Bind, false, 0, false, left),
            Some(CurrentDisplays)
        );
        assert_eq!(
            replan_after(OutputStage::Verify, false, MAX_REPLANS, false, left),
            None
        );
        assert_eq!(
            replan_after(OutputStage::Verify, true, 0, false, left),
            None
        );
        assert_eq!(
            replan_after(OutputStage::Admission, false, 0, false, left),
            None
        );
        assert_eq!(
            replan_after(OutputStage::Commit, false, 0, false, left),
            None
        );
    }

    // A re-plan that cannot finish before the broker stops waiting is not
    // started: the Deck gets the first failure's reason, not a timeout.
    #[test]
    fn no_plan_is_made_again_without_the_setup_time_it_needs() {
        let short = REPLAN_SETUP_RESERVE.saturating_sub(Duration::from_millis(1));
        assert_eq!(
            replan_after(OutputStage::Preflight, false, 0, false, short),
            None
        );
        assert_eq!(replan_after(OutputStage::Bind, false, 0, true, short), None);
    }

    const DESK: &str =
        r"\\?\DISPLAY#ARN0927#6&1c0306b0&0&UID24835#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";

    fn end(adapter: u32, id: u32) -> PathEnd {
        PathEnd {
            adapter_luid: luid(adapter),
            id,
        }
    }

    fn recorded(adapter: u32, source: u32, target: u32, monitor: &str) -> RecordedPath {
        RecordedPath {
            source: end(adapter, source),
            target: end(adapter, target),
            monitor_path: Some(monitor.to_string()),
        }
    }

    fn listed(adapter: u32, source: u32, target: u32, monitor: &str, active: bool) -> ListedPath {
        ListedPath {
            source: end(adapter, source),
            target: end(adapter, target),
            monitor_path: Some(monitor.to_string()),
            active,
            available: true,
        }
    }

    /// A target Windows still lists after its monitor went away: nothing
    /// shows on it, and its monitor cannot be read.
    fn vacant(adapter: u32, source: u32, target: u32) -> ListedPath {
        ListedPath {
            source: end(adapter, source),
            target: end(adapter, target),
            monitor_path: None,
            active: false,
            available: false,
        }
    }

    /// The desk display (GPU adapter 1, off during the session) and two
    /// virtual displays of an indirect display adapter (7), as recorded
    /// before the session.
    fn recorded_desktop() -> Vec<RecordedPath> {
        vec![
            recorded(1, 0, 24_835, DESK),
            recorded(7, 0, 256, VDD),
            recorded(7, 1, 257, VDD2),
        ]
    }

    #[test]
    fn a_desktop_windows_still_lists_as_recorded_is_restored_as_recorded() {
        let listing = [
            listed(1, 1, 24_835, DESK, false),
            listed(1, 0, 24_835, DESK, false),
            listed(7, 0, 256, VDD, true),
            listed(7, 1, 257, VDD2, true),
        ];
        assert_eq!(
            bind_restore_targets(&recorded_desktop(), &listing),
            RestoreTargets::AsRecorded
        );
    }

    // #613: the virtual display adapter restarted while the applied layout
    // was verified. Its displays came back under a new adapter LUID; the
    // recorded LUID is gone, and restoring the record as it is was refused
    // (SetDisplayConfig 87). The monitors are the same.
    #[test]
    fn displays_whose_adapter_restarted_are_restored_on_their_monitors_new_paths() {
        let listing = [
            listed(1, 0, 24_835, DESK, false),
            listed(1, 1, 24_835, DESK, false),
            listed(9, 1, 257, VDD2, true),
            listed(9, 0, 256, VDD, true),
            listed(9, 0, 257, VDD2, false),
        ];
        assert_eq!(
            bind_restore_targets(&recorded_desktop(), &listing),
            RestoreTargets::Reenumerated(vec![0, 3, 2])
        );
    }

    // Never apply a restore to vanished targets: a monitor Windows no longer
    // shows, or shows on more than one active path, fails the rollback, and
    // the recovery journal keeps the record for the watchdog.
    #[test]
    fn a_recorded_display_whose_monitor_is_gone_or_ambiguous_is_missing() {
        let gone = [
            listed(1, 0, 24_835, DESK, false),
            listed(9, 0, 256, VDD, true),
        ];
        assert_eq!(
            bind_restore_targets(&recorded_desktop(), &gone),
            RestoreTargets::Missing(vec![VDD2.to_string()])
        );
        let twice = [
            listed(1, 0, 24_835, DESK, false),
            listed(9, 0, 256, VDD, true),
            listed(9, 1, 257, VDD2, true),
            listed(9, 2, 257, VDD2, true),
        ];
        assert_eq!(
            bind_restore_targets(&recorded_desktop(), &twice),
            RestoreTargets::Missing(vec![VDD2.to_string()])
        );
        // An inactive path names no single source to restore the monitor on.
        let inactive = [
            listed(1, 0, 24_835, DESK, false),
            listed(9, 0, 256, VDD, true),
            listed(9, 1, 257, VDD2, false),
        ];
        assert_eq!(
            bind_restore_targets(&recorded_desktop(), &inactive),
            RestoreTargets::Missing(vec![VDD2.to_string()])
        );
        let mut nameless = recorded_desktop();
        nameless[2].monitor_path = None;
        assert!(matches!(
            bind_restore_targets(
                &nameless,
                &[
                    listed(1, 0, 24_835, DESK, false),
                    listed(9, 0, 256, VDD, true),
                    listed(9, 1, 257, VDD2, true),
                ]
            ),
            RestoreTargets::Missing(_)
        ));
    }

    // A recorded path id that now shows another monitor (the adapter kept its
    // LUID and its targets swapped monitors) is restored on its monitor, not
    // on its old id.
    #[test]
    fn a_display_is_restored_on_its_monitor_never_on_a_reused_id() {
        let swapped = [
            listed(1, 0, 24_835, DESK, false),
            listed(7, 0, 256, VDD2, true),
            listed(7, 1, 257, VDD, true),
        ];
        assert_eq!(
            bind_restore_targets(&recorded_desktop(), &swapped),
            RestoreTargets::Reenumerated(vec![0, 2, 1])
        );
        // A target another recorded display holds is never taken.
        assert_eq!(
            bind_restore_targets(
                &[recorded(7, 0, 256, VDD), recorded(9, 1, 300, VDD2)],
                &[listed(7, 0, 256, VDD, true), listed(7, 1, 256, VDD2, true)]
            ),
            RestoreTargets::Missing(vec![VDD2.to_string()])
        );
    }

    // A desk monitor unplugged or turned off during the session: Windows
    // still lists its target, with no monitor to read. It is never restored
    // onto as recorded.
    #[test]
    fn a_recorded_monitor_whose_target_shows_none_is_missing() {
        let listing = [
            vacant(1, 0, 24_835),
            listed(7, 0, 256, VDD, true),
            listed(7, 1, 257, VDD2, true),
        ];
        assert_eq!(
            bind_restore_targets(&recorded_desktop(), &listing),
            RestoreTargets::Missing(vec![DESK.to_string()])
        );
    }

    // The adapter kept its LUID and re-enumerated a display under a new
    // target id: the old id is listed with no monitor, and the display is
    // restored where its monitor is.
    #[test]
    fn a_monitor_that_moved_to_a_new_target_id_is_restored_there_not_on_the_old_id() {
        let listing = [
            listed(1, 0, 24_835, DESK, false),
            listed(7, 0, 256, VDD, true),
            vacant(7, 1, 257),
            listed(7, 1, 258, VDD2, true),
        ];
        assert_eq!(
            bind_restore_targets(&recorded_desktop(), &listing),
            RestoreTargets::Reenumerated(vec![0, 1, 3])
        );
    }

    #[test]
    fn an_unavailable_target_is_never_chosen() {
        let unavailable = |path: ListedPath| ListedPath {
            available: false,
            ..path
        };
        // Listed as recorded, even with the recorded monitor read.
        assert_eq!(
            bind_restore_targets(
                &recorded_desktop(),
                &[
                    unavailable(listed(1, 0, 24_835, DESK, false)),
                    listed(7, 0, 256, VDD, true),
                    listed(7, 1, 257, VDD2, true),
                ]
            ),
            RestoreTargets::Missing(vec![DESK.to_string()])
        );
        // Nor as the one path showing a re-enumerated monitor.
        assert_eq!(
            bind_restore_targets(
                &recorded_desktop(),
                &[
                    listed(1, 0, 24_835, DESK, false),
                    listed(9, 0, 256, VDD, true),
                    unavailable(listed(9, 1, 257, VDD2, true)),
                ]
            ),
            RestoreTargets::Missing(vec![VDD2.to_string()])
        );
    }
}
