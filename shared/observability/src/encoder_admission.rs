// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Writes multi-monitor encoder-set admission records
//! (`arcen_telemetry::encoder_admission`) the same way on every Pier that
//! measures encoder sets.

use arcen_telemetry::encoder_admission::AdmissionRecord;
use arcen_telemetry::names::target::MEDIA;

/// Writes `records` in order: measurements and the decision at info, probe
/// failures and missed thresholds at warn.
pub fn log_admission(records: &[AdmissionRecord]) {
    for record in records {
        let event = record.event();
        match record {
            AdmissionRecord::Measurement {
                candidate,
                passed,
                latencies,
                delivered_millifps,
                fairness_basis_points,
            } => tracing::info!(
                target: MEDIA,
                event,
                candidate,
                passed,
                p50_encode_ms = latencies.p50_encode_ms,
                p95_encode_ms = latencies.p95_encode_ms,
                p50_queue_ms = latencies.p50_queue_ms,
                p95_queue_ms = latencies.p95_queue_ms,
                delivered_millifps,
                fairness_basis_points,
                "aggregate encoder admission measurement"
            ),
            AdmissionRecord::RegionMeasurement {
                candidate,
                monitor_id,
                latencies,
                delivered_millifps,
                delivery_ratio_basis_points,
            } => tracing::info!(
                target: MEDIA,
                event,
                candidate,
                monitor_id,
                p50_encode_ms = latencies.p50_encode_ms,
                p95_encode_ms = latencies.p95_encode_ms,
                p50_queue_ms = latencies.p50_queue_ms,
                p95_queue_ms = latencies.p95_queue_ms,
                delivered_millifps,
                delivery_ratio_basis_points,
                "region encoder admission measurement"
            ),
            AdmissionRecord::ProbeFailed {
                candidate,
                failures,
            } => tracing::warn!(
                target: MEDIA,
                event,
                candidate,
                failures,
                "aggregate encoder admission probe failed"
            ),
            AdmissionRecord::RegionProbeFailed {
                candidate,
                monitor_id,
                kind,
                detail,
            } => tracing::warn!(
                target: MEDIA,
                event,
                candidate,
                monitor_id,
                kind = %kind,
                detail = %detail,
                "region encoder admission probe failed"
            ),
            AdmissionRecord::ThresholdFailed {
                candidate,
                violations,
            } => tracing::warn!(
                target: MEDIA,
                event,
                candidate,
                violations = %violations,
                "aggregate encoder admission candidate did not keep up"
            ),
            AdmissionRecord::Decision {
                decision,
                selected_candidate,
                admitted_fps,
                requested_fps,
            } => tracing::info!(
                target: MEDIA,
                event,
                decision,
                selected_candidate = ?selected_candidate,
                admitted_fps = *admitted_fps,
                requested_fps = *requested_fps,
                "aggregate encoder admission decision"
            ),
        }
    }
}
