// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Writes the Deck microphone's teardown summary
//! (`arcen_telemetry::microphone`) the same way on every driver-backed Pier.

use arcen_telemetry::microphone::{MicrophoneFeederEnd, MicrophoneFeederSummary};
use arcen_telemetry::names::target::MEDIA;

/// Writes `summary`: info for a clean stop, warn for any failure, which also
/// carries whether the native cleanup was verified and the native error.
pub fn log_feeder_summary(summary: &MicrophoneFeederSummary<'_>) {
    let counters = &summary.counters;
    let label = summary.pier.label();
    if summary.end == MicrophoneFeederEnd::Stopped {
        tracing::info!(
            target: MEDIA,
            event = summary.event(),
            sid = summary.sid,
            generation = summary.generation,
            duration_ms = summary.duration_ms,
            sample_rate_hz = 48_000u32,
            channels = 1u8,
            frame_duration_ms = 20u16,
            received_frames = counters.received_frames,
            received_bytes = counters.received_bytes,
            accepted_frames = counters.accepted_frames,
            duplicate_frames = counters.duplicate_frames,
            late_frames = counters.late_frames,
            wrong_generation_frames = counters.wrong_generation_frames,
            discontinuities = counters.discontinuities,
            rejected_discontinuities = counters.rejected_discontinuities,
            silence_frames = counters.silence_frames,
            underflow_frames = counters.underflow_frames,
            decoder_resets = counters.decoder_resets,
            decoder_errors = counters.decoder_errors,
            jitter_depth = summary.jitter_depth,
            jitter_target = summary.jitter_target,
            jitter_max = summary.jitter_max,
            feeder_mailbox_drops = counters.feeder_mailbox_drops,
            feeder_timeouts = counters.feeder_timeouts,
            device_failures = counters.device_failures,
            stop_reason = summary.stop_reason,
            "{label} microphone feeder stopped"
        );
    } else {
        tracing::warn!(
            target: MEDIA,
            event = summary.event(),
            sid = summary.sid,
            generation = summary.generation,
            duration_ms = summary.duration_ms,
            sample_rate_hz = 48_000u32,
            channels = 1u8,
            frame_duration_ms = 20u16,
            received_frames = counters.received_frames,
            received_bytes = counters.received_bytes,
            accepted_frames = counters.accepted_frames,
            duplicate_frames = counters.duplicate_frames,
            late_frames = counters.late_frames,
            wrong_generation_frames = counters.wrong_generation_frames,
            discontinuities = counters.discontinuities,
            rejected_discontinuities = counters.rejected_discontinuities,
            silence_frames = counters.silence_frames,
            underflow_frames = counters.underflow_frames,
            decoder_resets = counters.decoder_resets,
            decoder_errors = counters.decoder_errors,
            jitter_depth = summary.jitter_depth,
            jitter_target = summary.jitter_target,
            jitter_max = summary.jitter_max,
            feeder_mailbox_drops = counters.feeder_mailbox_drops,
            feeder_timeouts = counters.feeder_timeouts,
            device_failures = counters.device_failures,
            cleanup_verified = summary.cleanup_verified,
            stop_reason = summary.stop_reason,
            reason = summary.reason.as_deref().unwrap_or(""),
            "{label} microphone feeder stopped after failure"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use arcen_telemetry::microphone::{MicrophoneFeederCounters, MicrophoneFeederPier};
    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context, SubscriberExt};

    use super::*;

    type Records = Arc<Mutex<Vec<(tracing::Level, BTreeMap<String, String>)>>>;

    struct Capture(Records);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
        fn on_event(&self, event: &tracing::Event<'_>, _context: Context<'_, S>) {
            struct Fields<'a>(&'a mut BTreeMap<String, String>);
            impl Visit for Fields<'_> {
                fn record_str(&mut self, field: &Field, value: &str) {
                    self.0.insert(field.name().to_owned(), value.to_owned());
                }
                fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                    self.0.insert(field.name().to_owned(), format!("{value:?}"));
                }
            }
            let mut fields = BTreeMap::new();
            event.record(&mut Fields(&mut fields));
            self.0
                .lock()
                .unwrap()
                .push((*event.metadata().level(), fields));
        }
    }

    fn summary(end: MicrophoneFeederEnd) -> MicrophoneFeederSummary<'static> {
        MicrophoneFeederSummary {
            pier: MicrophoneFeederPier::Macos,
            sid: "session",
            generation: 7,
            duration_ms: 1_500,
            counters: MicrophoneFeederCounters {
                accepted_frames: 75,
                feeder_timeouts: 1,
                ..MicrophoneFeederCounters::default()
            },
            jitter_depth: 3,
            jitter_target: 3,
            jitter_max: 10,
            end,
            cleanup_verified: end != MicrophoneFeederEnd::Failed,
            stop_reason: "session_end",
            reason: (end != MicrophoneFeederEnd::Stopped).then(|| "Err(Device(Timeout))".into()),
        }
    }

    #[test]
    fn a_clean_stop_is_info_and_a_failure_is_warn_with_its_evidence() {
        let records = Records::default();
        let subscriber = tracing_subscriber::registry().with(Capture(Arc::clone(&records)));
        tracing::subscriber::with_default(subscriber, || {
            log_feeder_summary(&summary(MicrophoneFeederEnd::Stopped));
            log_feeder_summary(&summary(MicrophoneFeederEnd::TimedOut));
        });
        let records = records.lock().unwrap();
        let (level, stopped) = &records[0];
        assert_eq!(*level, tracing::Level::INFO);
        assert_eq!(stopped["event"], "mic_macos_feeder_stopped");
        assert_eq!(stopped["message"], "macOS microphone feeder stopped");
        assert_eq!(stopped["jitter_depth"], "3");
        assert_eq!(stopped["accepted_frames"], "75");
        assert!(!stopped.contains_key("cleanup_verified"));

        let (level, failed) = &records[1];
        assert_eq!(*level, tracing::Level::WARN);
        assert_eq!(failed["event"], "mic_macos_feeder_timeout");
        assert_eq!(failed["cleanup_verified"], "true");
        assert_eq!(failed["reason"], "Err(Device(Timeout))");
        assert_eq!(failed["feeder_timeouts"], "1");
    }
}
