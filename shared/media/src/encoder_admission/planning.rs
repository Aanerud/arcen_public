// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The mechanics every Pier's encoder-set plan shares: ordered candidates
//! bound to the product's exact native payload, the default workload they
//! are measured under, and the lookups a decision and a probe need.
//!
//! What a candidate *is* (which regions go to which encoder) stays with the
//! product that builds it; this module only keeps each candidate beside its
//! payload so the one measured decision selects both.

use crate::{
    ActivityClass, DirtyRatio, RegionContractError, RegionGeneration, RegionId, RegionMediaRoster,
    SessionMonitorId,
};

use super::{
    EncoderAdmissionError, EncoderAdmissionThresholds, EncoderMeasurementAdapter,
    EncoderProbeFailure, EncoderProbeRequest, EncoderSetCandidate, EncoderSetDecision,
    RegionActivityProfile, RegionActivityProfiles, RegionAdmissionPriority, admit_encoder_sets,
};

/// Ordered encoder-set candidates, each bound to the native payload `P` that
/// launches it, and the workload they are measured under.
#[derive(Clone, Debug)]
pub struct BoundEncoderPlan<P> {
    sets: Vec<BoundEncoderSet<P>>,
    profiles: RegionActivityProfiles,
}

/// One candidate and the native payload that launches it.
#[derive(Clone, Debug)]
pub struct BoundEncoderSet<P> {
    pub candidate: EncoderSetCandidate,
    pub payload: P,
}

/// What the default workload needs to know about one region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkloadRegion {
    pub session_monitor_id: SessionMonitorId,
    pub primary: bool,
    pub full_color: bool,
}

/// Why the default workload could not be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DefaultWorkloadError {
    /// The topology generation or a region id is not a valid region value.
    Region(RegionContractError),
    /// No candidate plans this active region.
    MissingRegion(SessionMonitorId),
    /// The profiles do not form a valid roster.
    Admission(EncoderAdmissionError),
}

/// Why a probe request does not name a binding of its candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeBindingError {
    /// The candidate has no binding for the request's region.
    Missing,
    /// The request's binding is not the one planned for that region.
    Differs,
}

impl<P> BoundEncoderPlan<P> {
    /// Candidates in preference order, measured under `profiles`.
    #[must_use]
    pub fn new(sets: Vec<(EncoderSetCandidate, P)>, profiles: RegionActivityProfiles) -> Self {
        Self {
            sets: sets
                .into_iter()
                .map(|(candidate, payload)| BoundEncoderSet { candidate, payload })
                .collect(),
            profiles,
        }
    }

    /// Candidates in preference order, measured under the default workload
    /// ([`default_activity_profiles`]) of `regions` at topology `generation`.
    ///
    /// # Errors
    ///
    /// As [`default_activity_profiles`].
    pub fn with_default_workload(
        sets: Vec<(EncoderSetCandidate, P)>,
        generation: u64,
        regions: impl IntoIterator<Item = WorkloadRegion>,
    ) -> Result<Self, DefaultWorkloadError> {
        let candidates = sets
            .iter()
            .map(|(candidate, _)| candidate)
            .collect::<Vec<_>>();
        let profiles = default_activity_profiles(generation, regions, &candidates)?;
        Ok(Self::new(sets, profiles))
    }

    #[must_use]
    pub fn candidate_count(&self) -> usize {
        self.sets.len()
    }

    /// Every candidate and its payload, in preference order.
    #[must_use]
    pub fn sets(&self) -> &[BoundEncoderSet<P>] {
        &self.sets
    }

    /// The preferred candidate's payload.
    ///
    /// # Panics
    ///
    /// When the plan has no candidate; every Pier refuses before building one.
    #[must_use]
    pub fn primary(&self) -> &P {
        &self.sets[0].payload
    }

    #[must_use]
    pub const fn activity_profiles(&self) -> &RegionActivityProfiles {
        &self.profiles
    }

    /// The payload of the candidate `decision` selected.
    #[must_use]
    pub fn selected(&self, decision: &EncoderSetDecision) -> Option<&P> {
        let index = decision.selected_candidate_index()?;
        self.sets.get(index).map(|set| &set.payload)
    }

    /// The negotiated media roster of the candidate `decision` selected: the
    /// authority for every admitted region's published bitrate, never a
    /// budget recomputed from the applied geometry.
    #[must_use]
    pub fn selected_media_roster(
        &self,
        decision: &EncoderSetDecision,
    ) -> Option<&RegionMediaRoster> {
        let index = decision.selected_candidate_index()?;
        self.sets.get(index).map(|set| set.candidate.roster())
    }

    /// Runs the shared concurrent measurement over these exact bindings.
    ///
    /// # Errors
    ///
    /// Shared validation errors, before `adapter` is called.
    pub fn admit<A: EncoderMeasurementAdapter>(
        &self,
        profiles: &RegionActivityProfiles,
        thresholds: EncoderAdmissionThresholds,
        adapter: &A,
    ) -> Result<EncoderSetDecision, EncoderAdmissionError> {
        let candidates = self.sets.iter().map(|set| set.candidate.clone()).collect();
        admit_encoder_sets(candidates, profiles, thresholds, adapter)
    }

    /// Checks that `request` names the binding its candidate planned for its
    /// region, before a native probe starts.
    ///
    /// # Errors
    ///
    /// [`ProbeBindingError`]; a request outside the plan is
    /// [`ProbeBindingError::Missing`].
    pub fn check_probe_binding(
        &self,
        request: &EncoderProbeRequest,
    ) -> Result<(), ProbeBindingError> {
        let expected = self
            .sets
            .get(request.candidate_index)
            .and_then(|set| set.candidate.binding(request.plan.session_monitor_id))
            .ok_or(ProbeBindingError::Missing)?;
        if expected == &request.binding_id {
            Ok(())
        } else {
            Err(ProbeBindingError::Differs)
        }
    }

    /// The payload of `request`'s candidate, once the request names the
    /// binding that candidate planned for its region: what a Pier's
    /// measurement adapter launches the native probe from.
    ///
    /// # Errors
    ///
    /// An invalid-measurement [`EncoderProbeFailure`] for a candidate index
    /// outside the plan or a [`ProbeBindingError`].
    pub fn probe_payload(&self, request: &EncoderProbeRequest) -> Result<&P, EncoderProbeFailure> {
        let set = self.sets.get(request.candidate_index).ok_or_else(|| {
            EncoderProbeFailure::invalid("probe candidate index is outside the plan")
        })?;
        self.check_probe_binding(request).map_err(|error| {
            EncoderProbeFailure::invalid(match error {
                ProbeBindingError::Missing => "probe binding is missing",
                ProbeBindingError::Differs => "probe binding differs from the planned candidate",
            })
        })?;
        Ok(&set.payload)
    }
}

/// The workload a candidate set is measured under when no live activity is
/// known: the primary and every full-colour region at full motion, at the
/// lowest rate any candidate gives that region, and every other region idle
/// at 1 FPS. Full-colour regions keep their admission priority.
///
/// # Errors
///
/// [`DefaultWorkloadError`].
pub fn default_activity_profiles(
    generation: u64,
    regions: impl IntoIterator<Item = WorkloadRegion>,
    candidates: &[&EncoderSetCandidate],
) -> Result<RegionActivityProfiles, DefaultWorkloadError> {
    let generation = RegionGeneration::new(generation).map_err(DefaultWorkloadError::Region)?;
    let mut profiles = Vec::new();
    for region in regions {
        let active = region.primary || region.full_color;
        let target_fps = if active {
            candidates
                .iter()
                .filter_map(|candidate| {
                    candidate
                        .roster()
                        .plan(region.session_monitor_id)
                        .map(|plan| plan.fps)
                })
                .min()
                .ok_or(DefaultWorkloadError::MissingRegion(
                    region.session_monitor_id,
                ))?
        } else {
            1
        };
        profiles.push(RegionActivityProfile {
            session_monitor_id: region.session_monitor_id,
            region_generation: generation,
            region_id: RegionId::new(u32::from(region.session_monitor_id.get()))
                .map_err(DefaultWorkloadError::Region)?,
            activity_class: if active {
                ActivityClass::FullMotion
            } else {
                ActivityClass::Idle
            },
            dirty_ratio: if active {
                DirtyRatio::FULL
            } else {
                DirtyRatio::ZERO
            },
            target_fps,
            priority: if region.full_color {
                RegionAdmissionPriority::FullColorRequired
            } else {
                RegionAdmissionPriority::Standard
            },
        });
    }
    RegionActivityProfiles::new(profiles).map_err(DefaultWorkloadError::Admission)
}

#[cfg(test)]
mod tests {
    use crate::ChromaSubsampling;
    use crate::video::EncoderBackend;

    use super::super::tests::{candidate, healthy_trace, sid, thresholds};
    use super::super::{EncoderProbeFailure, EncoderProbeTrace};
    use super::*;

    fn region(id: u16, primary: bool, full_color: bool) -> WorkloadRegion {
        WorkloadRegion {
            session_monitor_id: sid(id),
            primary,
            full_color,
        }
    }

    /// Two candidates of three regions: all hardware, then region 1 on
    /// OpenH264 at 30 FPS. The payload stands for a Pier's launch specs.
    fn plan() -> BoundEncoderPlan<&'static str> {
        let nvenc = (EncoderBackend::NativeNvenc, ChromaSubsampling::Yuv420, 60);
        let full = (EncoderBackend::NativeNvenc, ChromaSubsampling::Yuv444, 60);
        let software = (EncoderBackend::OpenH264, ChromaSubsampling::Yuv420, 30);
        BoundEncoderPlan::with_default_workload(
            vec![
                (candidate(&[nvenc, full, nvenc]), "all-hardware"),
                (candidate(&[software, full, nvenc]), "primary-on-software"),
            ],
            7,
            [
                region(1, true, false),
                region(2, false, true),
                region(3, false, false),
            ],
        )
        .expect("plan")
    }

    #[test]
    fn the_default_workload_runs_primary_and_full_colour_at_their_slowest_rate() {
        let rows = plan()
            .activity_profiles()
            .profiles()
            .iter()
            .map(|profile| {
                (
                    profile.session_monitor_id.get(),
                    profile.region_generation.get(),
                    profile.region_id.get(),
                    profile.activity_class,
                    profile.dirty_ratio,
                    profile.target_fps,
                    profile.priority,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            [
                (
                    1,
                    7,
                    1,
                    ActivityClass::FullMotion,
                    DirtyRatio::FULL,
                    30,
                    RegionAdmissionPriority::Standard
                ),
                (
                    2,
                    7,
                    2,
                    ActivityClass::FullMotion,
                    DirtyRatio::FULL,
                    60,
                    RegionAdmissionPriority::FullColorRequired
                ),
                (
                    3,
                    7,
                    3,
                    ActivityClass::Idle,
                    DirtyRatio::ZERO,
                    1,
                    RegionAdmissionPriority::Standard
                ),
            ]
        );
    }

    #[test]
    fn an_active_region_no_candidate_plans_is_refused() {
        let only = candidate(&[(EncoderBackend::NativeNvenc, ChromaSubsampling::Yuv420, 60)]);
        assert_eq!(
            default_activity_profiles(
                7,
                [region(1, true, false), region(4, false, true)],
                &[&only]
            )
            .map(|_| ()),
            Err(DefaultWorkloadError::MissingRegion(sid(4)))
        );
        assert!(matches!(
            default_activity_profiles(0, [region(1, true, false)], &[&only]),
            Err(DefaultWorkloadError::Region(_))
        ));
    }

    struct Stall<'a> {
        plan: &'a BoundEncoderPlan<&'static str>,
    }

    impl EncoderMeasurementAdapter for Stall<'_> {
        fn measure(
            &self,
            request: &EncoderProbeRequest,
        ) -> Result<EncoderProbeTrace, EncoderProbeFailure> {
            assert_eq!(self.plan.check_probe_binding(request), Ok(()));
            assert_eq!(
                self.plan.probe_payload(request),
                Ok(&self.plan.sets()[request.candidate_index].payload)
            );
            let mut outside = request.clone();
            outside.candidate_index = self.plan.candidate_count();
            assert_eq!(
                self.plan.check_probe_binding(&outside),
                Err(ProbeBindingError::Missing)
            );
            assert_eq!(
                self.plan.probe_payload(&outside),
                Err(EncoderProbeFailure::invalid(
                    "probe candidate index is outside the plan"
                ))
            );
            let other = 1 - request.candidate_index;
            let mut moved = request.clone();
            moved.binding_id = self
                .plan
                .sets()
                .get(other)
                .and_then(|set| set.candidate.binding(request.plan.session_monitor_id))
                .expect("binding")
                .clone();
            if request.plan.session_monitor_id == sid(1) {
                assert_eq!(
                    self.plan.check_probe_binding(&moved),
                    Err(ProbeBindingError::Differs)
                );
                assert_eq!(
                    self.plan.probe_payload(&moved),
                    Err(EncoderProbeFailure::invalid(
                        "probe binding differs from the planned candidate"
                    ))
                );
            }
            let mut trace = healthy_trace(request);
            if request.candidate_index == 0 {
                for sample in &mut trace.samples {
                    sample.encode_latency = std::time::Duration::from_millis(865);
                }
            }
            Ok(trace)
        }
    }

    #[test]
    fn the_measured_decision_selects_its_payload_and_roster_and_probes_are_bound() {
        let plan = plan();
        assert_eq!(plan.candidate_count(), 2);
        assert_eq!(*plan.primary(), "all-hardware");
        assert_eq!(
            plan.sets()
                .iter()
                .map(|set| set.payload)
                .collect::<Vec<_>>(),
            ["all-hardware", "primary-on-software"]
        );
        let decision = plan
            .admit(
                plan.activity_profiles(),
                thresholds(),
                &Stall { plan: &plan },
            )
            .expect("decision");
        assert_eq!(decision.selected_candidate_index(), Some(1));
        // The admission records every Pier writes: the stalled candidate's
        // measurement and missed threshold, the reassigned one's, then the
        // decision.
        use arcen_telemetry::encoder_admission::{
            AdmissionLatencies, AdmissionRecord, DECISION_EVENT, MEASUREMENT_EVENT,
            REGION_MEASUREMENT_EVENT, THRESHOLD_FAILED_EVENT,
        };
        let records = decision.admission_records();
        let region = REGION_MEASUREMENT_EVENT;
        assert_eq!(
            records
                .iter()
                .map(AdmissionRecord::event)
                .collect::<Vec<_>>(),
            [
                MEASUREMENT_EVENT,
                region,
                region,
                region,
                THRESHOLD_FAILED_EVENT,
                MEASUREMENT_EVENT,
                region,
                region,
                region,
                DECISION_EVENT,
            ]
        );
        assert!(matches!(
            records.first(),
            Some(AdmissionRecord::Measurement {
                candidate: 0,
                passed: false,
                latencies: AdmissionLatencies {
                    p50_encode_ms: 865,
                    p95_encode_ms: 865,
                    ..
                },
                ..
            })
        ));
        assert_eq!(
            records.last(),
            Some(&AdmissionRecord::Decision {
                decision: "reassign",
                selected_candidate: Some(1),
                admitted_fps: None,
                requested_fps: None,
            })
        );
        assert_eq!(plan.selected(&decision), Some(&"primary-on-software"));
        assert_eq!(
            plan.selected_media_roster(&decision),
            plan.sets().get(1).map(|set| set.candidate.roster())
        );
    }
}
