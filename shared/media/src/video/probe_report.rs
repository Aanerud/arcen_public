// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! What the colour-matrix probe reports share between the macOS Deck
//! (`probe-matrix`, decode side) and capenc (`probe-matrix`, encode side),
//! #633 E. The vocabulary is `docs/testing/color-matrix-results.json`'s.
//!
//! Only the outcome vocabulary, the common row fields, the note rule and the
//! `recorded_at` time are shared. Each reporter keeps its own trials and
//! its own output view (key set and order).

use serde::Serialize;

/// The `encoder_init` and `decode` value vocabulary, exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProbeOutcome {
    /// The trial succeeded.
    Ok,
    /// The trial ran and failed for a reason other than the format.
    Failed,
    /// The combination cannot be encoded or decoded at all.
    Unsupported,
    /// No trial ran.
    Untested,
}

impl ProbeOutcome {
    /// The report's token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Unsupported => "unsupported",
            Self::Untested => "untested",
        }
    }
}

/// The fields every reporter's row has. A field a reporter could not
/// observe stays at its zero value (`Untested`, `None`, empty), never
/// fabricated.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeRowCore {
    /// The probe-matrix variant id.
    pub variant: String,
    /// The encoder trial.
    pub encoder_init: ProbeOutcome,
    /// Why the encoder trial did not succeed.
    pub encoder_error: Option<String>,
    /// The decode trial.
    pub decode: ProbeOutcome,
    /// Frames per second a short sustained trial reached.
    pub sustained_fps: Option<f64>,
    /// The bitrate of that trial.
    pub bitrate_mbps: Option<f64>,
    /// Every explanation the reporter recorded for the row.
    pub notes: String,
}

impl ProbeRowCore {
    /// A row for `variant` with no trial run.
    #[must_use]
    pub const fn new(variant: String) -> Self {
        Self {
            variant,
            encoder_init: ProbeOutcome::Untested,
            encoder_error: None,
            decode: ProbeOutcome::Untested,
            sustained_fps: None,
            bitrate_mbps: None,
            notes: String::new(),
        }
    }

    /// Appends `text` to the notes, after `"; "` when there are some, so no
    /// explanation overwrites another.
    pub fn push_note(&mut self, text: &str) {
        if !self.notes.is_empty() {
            self.notes.push_str("; ");
        }
        self.notes.push_str(text);
    }
}

/// A report's `recorded_at`: `unix_seconds` as UTC `YYYY-MM-DDTHH:MM:SSZ`.
/// A reporter passes 0 for a clock before the epoch.
#[must_use]
pub fn recorded_at(unix_seconds: u64) -> String {
    let (year, month, day, hour, minute, second) = crate::civil_date::utc_civil(unix_seconds);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_at_is_exact_utc_across_boundaries() {
        assert_eq!(recorded_at(0), "1970-01-01T00:00:00Z");
        assert_eq!(recorded_at(86_399), "1970-01-01T23:59:59Z");
        assert_eq!(recorded_at(86_400), "1970-01-02T00:00:00Z");
        // Leap days: 2000 (divisible by 400) and 2024; 2100 is not one.
        assert_eq!(recorded_at(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(recorded_at(1_709_164_800), "2024-02-29T00:00:00Z");
        assert_eq!(recorded_at(4_107_542_400), "2100-03-01T00:00:00Z");
        assert_eq!(recorded_at(1_794_186_123), "2026-11-09T01:02:03Z");
        // Year-end rollover.
        assert_eq!(recorded_at(1_798_761_599), "2026-12-31T23:59:59Z");
        assert_eq!(recorded_at(1_798_761_600), "2027-01-01T00:00:00Z");
    }

    #[test]
    fn a_row_starts_untested_and_keeps_every_note() {
        let mut row = ProbeRowCore::new("h264-420-8".to_owned());
        assert_eq!(
            (row.encoder_init, row.decode, row.notes.as_str()),
            (ProbeOutcome::Untested, ProbeOutcome::Untested, "")
        );
        row.push_note("first note");
        row.push_note("second note");
        assert_eq!(row.notes, "first note; second note");
    }

    #[test]
    fn outcome_tokens_are_the_report_vocabulary() {
        for (outcome, token) in [
            (ProbeOutcome::Ok, "ok"),
            (ProbeOutcome::Failed, "failed"),
            (ProbeOutcome::Unsupported, "unsupported"),
            (ProbeOutcome::Untested, "untested"),
        ] {
            assert_eq!(outcome.token(), token);
            assert_eq!(serde_json::to_value(outcome).unwrap(), token);
        }
    }
}
