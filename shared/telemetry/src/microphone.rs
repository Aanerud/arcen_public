// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The Deck microphone's teardown summary on a driver-backed Pier (Windows
//! and macOS): one record, the same fields and levels on both.
//!
//! The summary is written once per attachment, after the Pier's native sink
//! stopped, by `arcen_observability::microphone::log_feeder_summary`. A clean
//! stop is `mic_<pier>_feeder_stopped` at info; a timeout, a removed device or
//! any other failure is its own event at warn and says whether the native
//! cleanup was verified. The Linux Pier's helper reports through its own
//! `mic_linux_*` records.

/// Which Pier a summary describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicrophoneFeederPier {
    Windows,
    Macos,
}

impl MicrophoneFeederPier {
    /// How the Pier is named in the record's message.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Windows => "Windows",
            Self::Macos => "macOS",
        }
    }
}

/// How the feeder's teardown ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicrophoneFeederEnd {
    /// Cleared and stopped as asked.
    Stopped,
    /// The sink did not answer within its deadline.
    TimedOut,
    /// The device went away.
    DeviceRemoved,
    /// Any other failure.
    Failed,
}

/// The counters a summary carries, under the names its record uses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MicrophoneFeederCounters {
    pub received_frames: u64,
    pub received_bytes: u64,
    pub accepted_frames: u64,
    pub duplicate_frames: u64,
    pub late_frames: u64,
    pub wrong_generation_frames: u64,
    pub discontinuities: u64,
    pub rejected_discontinuities: u64,
    pub silence_frames: u64,
    pub underflow_frames: u64,
    pub decoder_resets: u64,
    pub decoder_errors: u64,
    pub feeder_mailbox_drops: u64,
    pub feeder_timeouts: u64,
    pub device_failures: u64,
}

/// One feeder's teardown, ready to be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicrophoneFeederSummary<'a> {
    pub pier: MicrophoneFeederPier,
    pub sid: &'a str,
    pub generation: u32,
    pub duration_ms: u64,
    pub counters: MicrophoneFeederCounters,
    /// Frames queued when the stop began, before they were discarded.
    pub jitter_depth: usize,
    pub jitter_target: usize,
    pub jitter_max: usize,
    pub end: MicrophoneFeederEnd,
    /// Whether the native cleanup was proved; always true for a clean stop.
    pub cleanup_verified: bool,
    pub stop_reason: &'a str,
    /// The native error, for a failed teardown.
    pub reason: Option<String>,
}

impl MicrophoneFeederSummary<'_> {
    /// The record's event name.
    #[must_use]
    pub const fn event(&self) -> &'static str {
        match (self.pier, self.end) {
            (MicrophoneFeederPier::Windows, MicrophoneFeederEnd::Stopped) => {
                "mic_windows_feeder_stopped"
            }
            (MicrophoneFeederPier::Windows, MicrophoneFeederEnd::TimedOut) => {
                "mic_windows_feeder_timeout"
            }
            (MicrophoneFeederPier::Windows, MicrophoneFeederEnd::DeviceRemoved) => {
                "mic_windows_device_removed"
            }
            (MicrophoneFeederPier::Windows, MicrophoneFeederEnd::Failed) => {
                "mic_windows_feeder_failure"
            }
            (MicrophoneFeederPier::Macos, MicrophoneFeederEnd::Stopped) => {
                "mic_macos_feeder_stopped"
            }
            (MicrophoneFeederPier::Macos, MicrophoneFeederEnd::TimedOut) => {
                "mic_macos_feeder_timeout"
            }
            (MicrophoneFeederPier::Macos, MicrophoneFeederEnd::DeviceRemoved) => {
                "mic_macos_device_removed"
            }
            (MicrophoneFeederPier::Macos, MicrophoneFeederEnd::Failed) => {
                "mic_macos_feeder_failure"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pier_and_end_has_its_own_event() {
        let mut names = std::collections::BTreeSet::new();
        for pier in [MicrophoneFeederPier::Windows, MicrophoneFeederPier::Macos] {
            for end in [
                MicrophoneFeederEnd::Stopped,
                MicrophoneFeederEnd::TimedOut,
                MicrophoneFeederEnd::DeviceRemoved,
                MicrophoneFeederEnd::Failed,
            ] {
                let summary = MicrophoneFeederSummary {
                    pier,
                    sid: "s",
                    generation: 1,
                    duration_ms: 0,
                    counters: MicrophoneFeederCounters::default(),
                    jitter_depth: 0,
                    jitter_target: 3,
                    jitter_max: 10,
                    end,
                    cleanup_verified: true,
                    stop_reason: "test",
                    reason: None,
                };
                let event = summary.event();
                assert!(event.starts_with(match pier {
                    MicrophoneFeederPier::Windows => "mic_windows_",
                    MicrophoneFeederPier::Macos => "mic_macos_",
                }));
                assert!(names.insert(event), "{event} repeats");
            }
        }
        assert_eq!(names.len(), 8);
    }
}
