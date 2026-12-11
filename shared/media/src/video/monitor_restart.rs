// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Whether one failed monitor pipeline of a multi-monitor session may be
//! restarted on its own (#685).
//!
//! A Match My Layout session runs one capture and encode pipeline per
//! monitor. When one of them ends on its own (its capture process died, its
//! source was replaced) the others are fine, so only that monitor is
//! restarted, keyframe first, while the other lanes keep streaming. The
//! rules, the same on every Pier:
//!
//! - **Same binding.** The replacement captures the same output with the
//!   same backend, codec and geometry. No backend switch, no other connector,
//!   no re-enumerated adapter or output ordinal: a replacement that comes up
//!   bound differently is refused and counts as a failed try.
//! - **Same served contract.** The replacement serves the video contract
//!   (chroma, depth, range, colour) and the cursor authority the Deck was
//!   told for the monitor ([`served_contract_mismatch`]); one that resolves
//!   otherwise is refused like a rebound one, never served silently.
//! - **Generation fence.** An end reported for a superseded topology, an
//!   earlier run of the monitor, or a run never started is ignored. A second
//!   report of an end already being handled is a duplicate.
//! - **One budget.** Every monitor of the set shares one
//!   [`CaptureRestartBudget`] (its rolling window and its count), so a set
//!   never restarts more often than a single capture does.
//! - **Atomic end.** When the budget is spent, or a monitor's run counter
//!   cannot advance, every monitor ends together: never a subset kept running.
//! - **Recovery is proven.** A restart is complete only when the restarted
//!   lane has queued its keyframe; a replacement that gives none is a failed
//!   try.
//!
//! The ends are stamped by their producer (the pump or route that saw the
//! pipeline's frames stop) with the topology generation and the run it
//! belonged to, so the fence never relies on arrival order.

use std::time::Duration;

use crate::{SessionMonitorId, TopologyGeneration, VideoCodec};

use super::{CaptureRestartBudget, CaptureRestartDecision, EncoderBackend, ResolvedMediaPlan};

/// What one monitor pipeline is bound to: the output it captures and how it
/// encodes it. A replacement must come up with an equal binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorBinding {
    /// The output the pipeline captures by ordinal (an `NvFBC` or DXGI
    /// output index, a position in a capture roster).
    pub output_ordinal: u32,
    /// The output's own name when the platform gives one (a compositor
    /// connector, a `RandR` output, a display device path); `None` when the
    /// output is addressed by ordinal only.
    pub connector: Option<String>,
    /// The adapter the pipeline captures and encodes on, when the platform
    /// names one (a packed adapter LUID); `None` on a single-adapter route.
    pub adapter: Option<u64>,
    /// The encoder backend the pipeline resolved.
    pub backend: EncoderBackend,
    /// The codec it encodes.
    pub codec: VideoCodec,
    /// The encoded picture's width.
    pub width: u32,
    /// The encoded picture's height.
    pub height: u32,
}

impl MonitorBinding {
    /// The first way `replacement` differs from this binding, if any.
    #[must_use]
    pub fn mismatch(&self, replacement: &Self) -> Option<BindingMismatch> {
        if self.output_ordinal != replacement.output_ordinal {
            Some(BindingMismatch::OutputOrdinal)
        } else if self.connector != replacement.connector {
            Some(BindingMismatch::Connector)
        } else if self.adapter != replacement.adapter {
            Some(BindingMismatch::Adapter)
        } else if self.backend != replacement.backend {
            Some(BindingMismatch::Backend)
        } else if self.codec != replacement.codec {
            Some(BindingMismatch::Codec)
        } else if (self.width, self.height) != (replacement.width, replacement.height) {
            Some(BindingMismatch::Geometry)
        } else {
            None
        }
    }
}

/// How a replacement pipeline came up bound differently from the one it
/// replaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingMismatch {
    OutputOrdinal,
    Connector,
    Adapter,
    Backend,
    Codec,
    Geometry,
    /// Another chroma, depth, range or colour than the Deck was told.
    VideoContract,
    /// Another cursor authority: the pointer drawn into the video, or by the
    /// Deck, differently from what the Deck was told.
    CursorAuthority,
}

impl BindingMismatch {
    /// Stable token for logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::OutputOrdinal => "output_ordinal",
            Self::Connector => "connector",
            Self::Adapter => "adapter",
            Self::Backend => "backend",
            Self::Codec => "codec",
            Self::Geometry => "geometry",
            Self::VideoContract => "video_contract",
            Self::CursorAuthority => "cursor_authority",
        }
    }
}

/// The first way a replacement's resolved plan serves the Deck differently
/// from the plan the monitor was served with: its video contract, or who
/// draws the cursor (`cursor_mode`, `cursor_in_video`). [`MonitorBinding`]
/// covers where and with what a replacement encodes; a replacement that
/// passes it but resolves another colour contract or cursor authority would
/// change what the Deck decodes, or whether it draws the pointer, without
/// telling it. The caller refuses such a replacement before any of its
/// frames is served and reports [`MonitorRestarts::on_replacement_failed`].
#[must_use]
pub fn served_contract_mismatch(
    served: &ResolvedMediaPlan,
    replacement: &ResolvedMediaPlan,
) -> Option<BindingMismatch> {
    if served.video != replacement.video {
        Some(BindingMismatch::VideoContract)
    } else if served.cursor_mode != replacement.cursor_mode
        || served.cursor_in_video != replacement.cursor_in_video
    {
        Some(BindingMismatch::CursorAuthority)
    } else {
        None
    }
}

/// One monitor pipeline's frames stopped, as its producer saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorPipelineEnded {
    /// The monitor whose pipeline ended.
    pub monitor: SessionMonitorId,
    /// The topology the pipeline was started for.
    pub generation: TopologyGeneration,
    /// Which run of the monitor's pipeline ended: 0 for the one started with
    /// the topology, `n` for its `n`-th replacement.
    pub run: u32,
}

/// Why a reported end is ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleEnd {
    /// It belongs to another topology than the one being served.
    Topology,
    /// The monitor is not part of the topology being served.
    UnknownMonitor,
    /// An earlier run of the monitor, already replaced.
    EarlierRun,
    /// A run that was never started.
    UnknownRun,
}

impl StaleEnd {
    /// Stable token for logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Topology => "superseded_topology",
            Self::UnknownMonitor => "unknown_monitor",
            Self::EarlierRun => "earlier_run",
            Self::UnknownRun => "unknown_run",
        }
    }
}

/// Why every monitor ends together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorSetEnd {
    /// The shared restart budget is spent.
    BudgetExhausted,
    /// A monitor's run counter cannot advance.
    RunsExhausted,
}

impl MonitorSetEnd {
    /// Stable token for logs.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::BudgetExhausted => "restart_budget_exhausted",
            Self::RunsExhausted => "restart_runs_exhausted",
        }
    }
}

/// What to do about a reported end or a failed replacement.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorRestartDecision {
    /// Start a replacement for `monitor` on its binding, as run `run`; this
    /// is restart `attempt` within the shared window.
    Restart {
        monitor: SessionMonitorId,
        run: u32,
        attempt: usize,
    },
    /// Nothing to do: the end is from a pipeline that is no longer served.
    Stale(StaleEnd),
    /// Nothing to do: this end is already being handled.
    Duplicate,
    /// End every monitor of the set together.
    EndAll(MonitorSetEnd),
}

/// A replacement that cannot be adopted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplacementRefused {
    /// The monitor is not restarting as this run.
    NotRestarting,
    /// The replacement is bound differently from the original.
    Rebound(BindingMismatch),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Running,
    Restarting,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MonitorSlot {
    monitor: SessionMonitorId,
    binding: MonitorBinding,
    run: u32,
    state: SlotState,
}

/// The restart state of one topology's monitor pipelines. A new topology
/// starts a new one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorRestarts {
    generation: TopologyGeneration,
    slots: Vec<MonitorSlot>,
    budget: CaptureRestartBudget,
    ended: Option<MonitorSetEnd>,
}

impl MonitorRestarts {
    /// Every monitor of `generation`'s topology running its first run on
    /// `bindings`.
    #[must_use]
    pub fn new(
        generation: TopologyGeneration,
        bindings: impl IntoIterator<Item = (SessionMonitorId, MonitorBinding)>,
    ) -> Self {
        Self {
            generation,
            slots: bindings
                .into_iter()
                .map(|(monitor, binding)| MonitorSlot {
                    monitor,
                    binding,
                    run: 0,
                    state: SlotState::Running,
                })
                .collect(),
            budget: CaptureRestartBudget::new(),
            ended: None,
        }
    }

    /// The topology generation this state serves.
    #[must_use]
    pub const fn generation(&self) -> TopologyGeneration {
        self.generation
    }

    /// The current run of `monitor`, `None` when it is not in the topology.
    #[must_use]
    pub fn run(&self, monitor: SessionMonitorId) -> Option<u32> {
        self.slot(monitor).map(|slot| slot.run)
    }

    /// The binding `monitor` was started on.
    #[must_use]
    pub fn binding(&self, monitor: SessionMonitorId) -> Option<&MonitorBinding> {
        self.slot(monitor).map(|slot| &slot.binding)
    }

    /// Whether the set has ended.
    #[must_use]
    pub const fn ended(&self) -> Option<MonitorSetEnd> {
        self.ended
    }

    fn slot(&self, monitor: SessionMonitorId) -> Option<&MonitorSlot> {
        self.slots.iter().find(|slot| slot.monitor == monitor)
    }

    /// Decides about a pipeline end reported at `now` (a monotonic clock
    /// with any common origin), and records a granted restart.
    pub fn on_pipeline_ended(
        &mut self,
        end: MonitorPipelineEnded,
        now: Duration,
    ) -> MonitorRestartDecision {
        if let Some(reason) = self.ended {
            return MonitorRestartDecision::EndAll(reason);
        }
        if end.generation != self.generation {
            return MonitorRestartDecision::Stale(StaleEnd::Topology);
        }
        let Some(index) = self
            .slots
            .iter()
            .position(|slot| slot.monitor == end.monitor)
        else {
            return MonitorRestartDecision::Stale(StaleEnd::UnknownMonitor);
        };
        let slot = &self.slots[index];
        if end.run < slot.run {
            return MonitorRestartDecision::Stale(StaleEnd::EarlierRun);
        }
        if end.run > slot.run {
            return MonitorRestartDecision::Stale(StaleEnd::UnknownRun);
        }
        if slot.state == SlotState::Restarting {
            return MonitorRestartDecision::Duplicate;
        }
        self.grant(index, now)
    }

    /// A replacement for `monitor` failed to start, came up bound
    /// differently, or gave no keyframe: decides about another try, which
    /// spends the shared budget like any restart.
    pub fn on_replacement_failed(
        &mut self,
        monitor: SessionMonitorId,
        now: Duration,
    ) -> MonitorRestartDecision {
        if let Some(reason) = self.ended {
            return MonitorRestartDecision::EndAll(reason);
        }
        let Some(index) = self.slots.iter().position(|slot| slot.monitor == monitor) else {
            return MonitorRestartDecision::Stale(StaleEnd::UnknownMonitor);
        };
        if self.slots[index].state != SlotState::Restarting {
            return MonitorRestartDecision::Duplicate;
        }
        self.grant(index, now)
    }

    fn grant(&mut self, index: usize, now: Duration) -> MonitorRestartDecision {
        let Some(next_run) = self.slots[index].run.checked_add(1) else {
            return self.end_all(MonitorSetEnd::RunsExhausted);
        };
        match self.budget.on_epoch_ended(now) {
            CaptureRestartDecision::Exhausted => self.end_all(MonitorSetEnd::BudgetExhausted),
            CaptureRestartDecision::Restart { attempt } => {
                let slot = &mut self.slots[index];
                slot.run = next_run;
                slot.state = SlotState::Restarting;
                MonitorRestartDecision::Restart {
                    monitor: slot.monitor,
                    run: next_run,
                    attempt,
                }
            }
        }
    }

    fn end_all(&mut self, reason: MonitorSetEnd) -> MonitorRestartDecision {
        self.ended = Some(reason);
        MonitorRestartDecision::EndAll(reason)
    }

    /// Checks a replacement started as `run` of `monitor` against the
    /// binding the monitor was started on, before any of its frames is
    /// served.
    ///
    /// # Errors
    ///
    /// [`ReplacementRefused::NotRestarting`] when `monitor` is not
    /// restarting as `run` (or the set has ended), and
    /// [`ReplacementRefused::Rebound`] when the replacement captures another
    /// output, adapter or connector, or encodes differently. Either way the
    /// caller stops the replacement and reports
    /// [`Self::on_replacement_failed`].
    pub fn check_replacement(
        &self,
        monitor: SessionMonitorId,
        run: u32,
        replacement: &MonitorBinding,
    ) -> Result<(), ReplacementRefused> {
        let slot = self
            .slot(monitor)
            .filter(|slot| {
                self.ended.is_none() && slot.state == SlotState::Restarting && slot.run == run
            })
            .ok_or(ReplacementRefused::NotRestarting)?;
        match slot.binding.mismatch(replacement) {
            Some(mismatch) => Err(ReplacementRefused::Rebound(mismatch)),
            None => Ok(()),
        }
    }

    /// The restarted lane of `monitor` queued its keyframe as `run`: the
    /// monitor runs again. `false` (and nothing changes) when the monitor was
    /// not restarting as `run`.
    pub fn on_recovered(&mut self, monitor: SessionMonitorId, run: u32) -> bool {
        if self.ended.is_some() {
            return false;
        }
        match self.slots.iter_mut().find(|slot| slot.monitor == monitor) {
            Some(slot) if slot.state == SlotState::Restarting && slot.run == run => {
                slot.state = SlotState::Running;
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;

    fn monitor(id: u16) -> SessionMonitorId {
        SessionMonitorId::new(id).expect("nonzero")
    }

    fn generation(value: u64) -> TopologyGeneration {
        TopologyGeneration::new(value).expect("nonzero")
    }

    fn binding(ordinal: u32, connector: &str) -> MonitorBinding {
        MonitorBinding {
            output_ordinal: ordinal,
            connector: Some(connector.to_owned()),
            adapter: Some(7),
            backend: EncoderBackend::NativeNvenc,
            codec: VideoCodec::H265,
            width: 2560,
            height: 1440,
        }
    }

    fn two_monitors(at: u64) -> MonitorRestarts {
        MonitorRestarts::new(
            generation(at),
            [
                (monitor(1), binding(0, "DP-1")),
                (monitor(2), binding(1, "DP-2")),
            ],
        )
    }

    fn ended(id: u16, at: u64, run: u32) -> MonitorPipelineEnded {
        MonitorPipelineEnded {
            monitor: monitor(id),
            generation: generation(at),
            run,
        }
    }

    /// Restarts `id` and proves its keyframe, returning the run.
    fn restart_and_recover(restarts: &mut MonitorRestarts, id: u16, now: u64) -> u32 {
        let run = restarts.run(monitor(id)).expect("known monitor");
        let MonitorRestartDecision::Restart { run, .. } =
            restarts.on_pipeline_ended(ended(id, restarts.generation().get(), run), S(now))
        else {
            panic!("restart expected");
        };
        restarts
            .check_replacement(
                monitor(id),
                run,
                &restarts.binding(monitor(id)).cloned().expect("bound"),
            )
            .expect("same binding");
        assert!(restarts.on_recovered(monitor(id), run));
        run
    }

    #[test]
    fn a_failed_monitor_restarts_alone_on_its_binding() {
        let mut restarts = two_monitors(1);
        assert_eq!(
            restarts.on_pipeline_ended(ended(2, 1, 0), S(5)),
            MonitorRestartDecision::Restart {
                monitor: monitor(2),
                run: 1,
                attempt: 1,
            }
        );
        assert_eq!(
            restarts.run(monitor(1)),
            Some(0),
            "the other lane is untouched"
        );
        assert_eq!(
            restarts.check_replacement(monitor(2), 1, &binding(1, "DP-2")),
            Ok(())
        );
        assert!(restarts.on_recovered(monitor(2), 1));
        assert_eq!(restarts.ended(), None);
    }

    #[test]
    fn an_end_from_another_topology_is_ignored_even_at_the_edges() {
        let mut restarts = two_monitors(1);
        for stale in [2, u64::from(u32::MAX), u64::MAX] {
            assert_eq!(
                restarts.on_pipeline_ended(ended(1, stale, 0), S(1)),
                MonitorRestartDecision::Stale(StaleEnd::Topology)
            );
        }
        let mut at_max = two_monitors(u64::from(u32::MAX));
        assert_eq!(
            at_max.on_pipeline_ended(ended(1, u64::from(u32::MAX) - 1, 0), S(1)),
            MonitorRestartDecision::Stale(StaleEnd::Topology)
        );
        assert!(matches!(
            at_max.on_pipeline_ended(ended(1, u64::from(u32::MAX), 0), S(1)),
            MonitorRestartDecision::Restart { run: 1, .. }
        ));
        assert_eq!(
            restarts.on_pipeline_ended(ended(9, 1, 0), S(1)),
            MonitorRestartDecision::Stale(StaleEnd::UnknownMonitor)
        );
    }

    #[test]
    fn runs_zero_to_three_restart_then_the_set_ends_together() {
        let mut restarts = two_monitors(1);
        for (run, now) in [(0, 10), (1, 20), (2, 30)] {
            assert_eq!(restarts.run(monitor(1)), Some(run));
            let next = restart_and_recover(&mut restarts, 1, now);
            assert_eq!(next, run + 1);
        }
        assert_eq!(
            restarts.on_pipeline_ended(ended(1, 1, 3), S(40)),
            MonitorRestartDecision::EndAll(MonitorSetEnd::BudgetExhausted)
        );
        // The end is atomic: every monitor, and every later report, ends.
        assert_eq!(
            restarts.on_pipeline_ended(ended(2, 1, 0), S(41)),
            MonitorRestartDecision::EndAll(MonitorSetEnd::BudgetExhausted)
        );
        assert_eq!(
            restarts.on_replacement_failed(monitor(1), S(41)),
            MonitorRestartDecision::EndAll(MonitorSetEnd::BudgetExhausted)
        );
        assert!(!restarts.on_recovered(monitor(1), 3));
    }

    #[test]
    fn the_budget_is_shared_by_every_monitor_of_the_set() {
        let mut restarts = two_monitors(1);
        restart_and_recover(&mut restarts, 1, 1);
        restart_and_recover(&mut restarts, 2, 2);
        restart_and_recover(&mut restarts, 1, 3);
        assert_eq!(
            restarts.on_pipeline_ended(ended(2, 1, 1), S(4)),
            MonitorRestartDecision::EndAll(MonitorSetEnd::BudgetExhausted)
        );
    }

    #[test]
    fn earlier_unknown_and_max_runs_are_ignored() {
        let mut restarts = two_monitors(1);
        restart_and_recover(&mut restarts, 1, 1);
        assert_eq!(
            restarts.on_pipeline_ended(ended(1, 1, 0), S(2)),
            MonitorRestartDecision::Stale(StaleEnd::EarlierRun)
        );
        for unknown in [2, 3, u32::MAX] {
            assert_eq!(
                restarts.on_pipeline_ended(ended(1, 1, unknown), S(2)),
                MonitorRestartDecision::Stale(StaleEnd::UnknownRun)
            );
        }
    }

    #[test]
    fn a_run_counter_that_cannot_advance_ends_the_set() {
        let mut restarts = two_monitors(1);
        restarts.slots[0].run = u32::MAX;
        assert_eq!(
            restarts.on_pipeline_ended(ended(1, 1, u32::MAX), S(1)),
            MonitorRestartDecision::EndAll(MonitorSetEnd::RunsExhausted)
        );
        assert_eq!(restarts.ended(), Some(MonitorSetEnd::RunsExhausted));
    }

    #[test]
    fn a_duplicate_end_is_handled_once() {
        let mut restarts = two_monitors(1);
        assert!(matches!(
            restarts.on_pipeline_ended(ended(1, 1, 0), S(1)),
            MonitorRestartDecision::Restart { run: 1, .. }
        ));
        // The same end reported again, and the original run's late report.
        assert_eq!(
            restarts.on_pipeline_ended(ended(1, 1, 1), S(1)),
            MonitorRestartDecision::Duplicate
        );
        assert_eq!(
            restarts.on_pipeline_ended(ended(1, 1, 0), S(1)),
            MonitorRestartDecision::Stale(StaleEnd::EarlierRun)
        );
    }

    #[test]
    fn a_replacement_bound_elsewhere_is_refused_and_counts_as_a_try() {
        let mut restarts = two_monitors(1);
        let _ = restarts.on_pipeline_ended(ended(2, 1, 0), S(1));
        assert_eq!(
            restarts.check_replacement(monitor(2), 1, &binding(1, "DP-1")),
            Err(ReplacementRefused::Rebound(BindingMismatch::Connector))
        );
        assert_eq!(
            restarts.check_replacement(monitor(2), 1, &binding(0, "DP-2")),
            Err(ReplacementRefused::Rebound(BindingMismatch::OutputOrdinal)),
            "re-enumerated output ordinal"
        );
        let other_adapter = MonitorBinding {
            adapter: Some(8),
            ..binding(1, "DP-2")
        };
        assert_eq!(
            restarts.check_replacement(monitor(2), 1, &other_adapter),
            Err(ReplacementRefused::Rebound(BindingMismatch::Adapter)),
            "re-enumerated adapter"
        );
        let software = MonitorBinding {
            backend: EncoderBackend::OpenH264,
            ..binding(1, "DP-2")
        };
        assert_eq!(
            restarts.check_replacement(monitor(2), 1, &software),
            Err(ReplacementRefused::Rebound(BindingMismatch::Backend)),
            "never a hidden backend switch"
        );
        assert_eq!(
            restarts.check_replacement(monitor(2), 2, &binding(1, "DP-2")),
            Err(ReplacementRefused::NotRestarting),
            "a run not started"
        );
        assert_eq!(
            restarts.on_replacement_failed(monitor(2), S(2)),
            MonitorRestartDecision::Restart {
                monitor: monitor(2),
                run: 2,
                attempt: 2,
            }
        );
    }

    fn served_plan() -> ResolvedMediaPlan {
        ResolvedMediaPlan {
            backend: EncoderBackend::NativeNvenc,
            video: crate::VideoConfiguration::legacy_h264(),
            width: 2560,
            height: 1440,
            fps: 60,
            cursor_mode: arcen_protocol::messages::CursorMode::Host,
            cursor_in_video: true,
            codecs: crate::CodecSet::from_slice(&[VideoCodec::H264]),
            chroma: crate::ChromaSet::from_slice(&[crate::ChromaSubsampling::Yuv420]),
            bit_depths: crate::BitDepthSet::from_slice(&[crate::BitDepth::Eight]),
            ranges: crate::ColorRangeSet::from_slice(&[crate::ColorRange::Limited]),
        }
    }

    #[test]
    fn a_replacement_that_changes_the_served_contract_is_refused() {
        let served = served_plan();
        assert_eq!(served_contract_mismatch(&served, &served), None);
        let local_cursor = ResolvedMediaPlan {
            cursor_mode: arcen_protocol::messages::CursorMode::Local,
            cursor_in_video: false,
            ..served
        };
        assert_eq!(
            served_contract_mismatch(&served, &local_cursor),
            Some(BindingMismatch::CursorAuthority),
            "the Deck would stop seeing a pointer it was told the video carries"
        );
        let no_cursor_in_video = ResolvedMediaPlan {
            cursor_in_video: false,
            ..served
        };
        assert_eq!(
            served_contract_mismatch(&served, &no_cursor_in_video),
            Some(BindingMismatch::CursorAuthority)
        );
        let mut full_range = served;
        full_range.video.range = crate::ColorRange::Full;
        assert_eq!(
            served_contract_mismatch(&served, &full_range),
            Some(BindingMismatch::VideoContract)
        );
        let other_rate = ResolvedMediaPlan { fps: 30, ..served };
        assert_eq!(
            served_contract_mismatch(&served, &other_rate),
            None,
            "a launch rate is not part of the served contract"
        );
    }

    #[test]
    fn a_replacement_without_a_keyframe_is_not_recovered() {
        let mut restarts = two_monitors(1);
        let _ = restarts.on_pipeline_ended(ended(1, 1, 0), S(1));
        // No IDR: the caller never proves recovery and reports the failure.
        assert!(!restarts.on_recovered(monitor(1), 2), "a run not started");
        assert!(matches!(
            restarts.on_replacement_failed(monitor(1), S(11)),
            MonitorRestartDecision::Restart {
                run: 2,
                attempt: 2,
                ..
            }
        ));
        assert!(matches!(
            restarts.on_replacement_failed(monitor(1), S(21)),
            MonitorRestartDecision::Restart {
                run: 3,
                attempt: 3,
                ..
            }
        ));
        assert_eq!(
            restarts.on_replacement_failed(monitor(1), S(31)),
            MonitorRestartDecision::EndAll(MonitorSetEnd::BudgetExhausted)
        );
        assert_eq!(
            restarts.on_replacement_failed(monitor(2), S(31)),
            MonitorRestartDecision::EndAll(MonitorSetEnd::BudgetExhausted)
        );
    }

    #[test]
    fn a_running_monitor_has_no_replacement_to_fail() {
        let mut restarts = two_monitors(1);
        assert_eq!(
            restarts.on_replacement_failed(monitor(1), S(1)),
            MonitorRestartDecision::Duplicate
        );
        assert_eq!(
            restarts.on_replacement_failed(monitor(9), S(1)),
            MonitorRestartDecision::Stale(StaleEnd::UnknownMonitor)
        );
    }
}
