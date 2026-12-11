// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Multi-monitor encoder-set admission records: what each measured candidate
//! did and what was decided, the same fields and levels on every Pier.
//!
//! `arcen_media` projects an admission decision into these records
//! (`EncoderSetDecision::admission_records`), and
//! `arcen_observability::encoder_admission::log_admission` writes them on
//! [`crate::names::target::MEDIA`].

/// `event` of a candidate's aggregate measurement.
pub const MEASUREMENT_EVENT: &str = "encoder_admission_measurement";
/// `event` of one region's measurement within a candidate.
pub const REGION_MEASUREMENT_EVENT: &str = "encoder_admission_region_measurement";
/// `event` of a candidate whose probe failed.
pub const PROBE_FAILED_EVENT: &str = "encoder_admission_probe_failed";
/// `event` of one region's probe failure within a candidate.
pub const REGION_PROBE_FAILED_EVENT: &str = "encoder_admission_region_probe_failed";
/// `event` of a measured candidate that missed a threshold.
pub const THRESHOLD_FAILED_EVENT: &str = "encoder_admission_threshold_failed";
/// `event` of the decision.
pub const DECISION_EVENT: &str = "encoder_admission_decision";

/// Encode and queue latency percentiles, in whole milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionLatencies {
    pub p50_encode_ms: u64,
    pub p95_encode_ms: u64,
    pub p50_queue_ms: u64,
    pub p95_queue_ms: u64,
}

/// One admission record, in the order it is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionRecord {
    /// A candidate that was measured (info).
    Measurement {
        candidate: usize,
        passed: bool,
        latencies: AdmissionLatencies,
        delivered_millifps: u32,
        fairness_basis_points: u16,
    },
    /// One region of a measured candidate (info).
    RegionMeasurement {
        candidate: usize,
        monitor_id: u16,
        latencies: AdmissionLatencies,
        delivered_millifps: u32,
        delivery_ratio_basis_points: u16,
    },
    /// A candidate whose probe failed (warn).
    ProbeFailed { candidate: usize, failures: usize },
    /// One region's probe failure: its kind and detail (warn).
    RegionProbeFailed {
        candidate: usize,
        monitor_id: u16,
        kind: String,
        detail: String,
    },
    /// A measured candidate that did not keep up, and which thresholds it
    /// missed (warn).
    ThresholdFailed {
        candidate: usize,
        violations: String,
    },
    /// The decision: `accept`, `reassign`, `step_down` or `reject` (info).
    Decision {
        decision: &'static str,
        selected_candidate: Option<usize>,
        admitted_fps: Option<u32>,
        requested_fps: Option<u32>,
    },
}

impl AdmissionRecord {
    /// The record's `event` field.
    #[must_use]
    pub const fn event(&self) -> &'static str {
        match self {
            Self::Measurement { .. } => MEASUREMENT_EVENT,
            Self::RegionMeasurement { .. } => REGION_MEASUREMENT_EVENT,
            Self::ProbeFailed { .. } => PROBE_FAILED_EVENT,
            Self::RegionProbeFailed { .. } => REGION_PROBE_FAILED_EVENT,
            Self::ThresholdFailed { .. } => THRESHOLD_FAILED_EVENT,
            Self::Decision { .. } => DECISION_EVENT,
        }
    }
}
