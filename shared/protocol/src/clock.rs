// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! What a Pier says about its clock (ADR 0035).
//!
//! A Pier whose operator named an NTP server reports, in its hello, whether
//! its operating-system clock agrees with that server and by how much. A Deck
//! that agrees with the same server can then compare a frame's capture time
//! with the time it shows it. The Pier never sets the clock.

use serde::{Deserialize, Serialize};

/// `source` of a clock claim made against an NTP server.
pub const CLOCK_SOURCE_NTP: &str = "ntp";

/// `server_hello.clock`. Absent means the Pier names no clock source, or is an
/// older Pier; either way its frame times are not comparable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClockClaimMsg {
    /// Where the clock is checked against. Only [`CLOCK_SOURCE_NTP`] exists;
    /// any other value is read as no claim.
    pub source: String,
    /// The configured server, as the operator wrote it.
    pub server: String,
    /// Whether the Pier's clock agreed with `server` at its last check.
    pub synced: bool,
    /// The server's time minus the Pier's, in milliseconds, at the last
    /// check. Absent before the first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_ms: Option<f64>,
}

impl ClockClaimMsg {
    /// A claim against an NTP server.
    #[must_use]
    pub fn ntp(server: impl Into<String>, synced: bool, offset_ms: Option<f64>) -> Self {
        Self {
            source: CLOCK_SOURCE_NTP.to_owned(),
            server: server.into(),
            synced,
            offset_ms,
        }
    }

    /// The claim's server and offset when it is a usable NTP claim: the
    /// source is `ntp`, the server is a valid name, and a synchronised claim
    /// carries a finite offset. `None` is "no claim", never "synchronised".
    #[must_use]
    pub fn usable_ntp(&self) -> Option<(&str, bool, f64)> {
        if self.source != CLOCK_SOURCE_NTP
            || self.server.is_empty()
            || self.server.len() > MAX_CLOCK_SERVER_BYTES
        {
            return None;
        }
        match (self.synced, self.offset_ms) {
            (_, Some(offset)) if offset.is_finite() => Some((&self.server, self.synced, offset)),
            (false, None) => Some((&self.server, false, 0.0)),
            _ => None,
        }
    }
}

/// The longest server name a receiver accepts in a claim.
pub const MAX_CLOCK_SERVER_BYTES: usize = 255;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_claim_is_additive_and_round_trips() {
        let claim = ClockClaimMsg::ntp("time.example.internal", true, Some(-1.5));
        let json = serde_json::to_value(&claim).expect("serialises");
        assert_eq!(
            json,
            serde_json::json!({"source": "ntp", "server": "time.example.internal",
                "synced": true, "offset_ms": -1.5})
        );
        assert_eq!(
            serde_json::from_value::<ClockClaimMsg>(json).expect("parses"),
            claim
        );
        let unchecked = ClockClaimMsg::ntp("time.example.internal", false, None);
        assert!(serde_json::to_value(&unchecked)
            .expect("serialises")
            .get("offset_ms")
            .is_none());
    }

    #[test]
    fn a_health_window_carries_the_claim_only_when_there_is_one() {
        use crate::messages::HealthStatsMsg;
        let quiet = serde_json::to_value(HealthStatsMsg::default()).expect("serialises");
        assert!(quiet.get("clock").is_none());
        let stats = HealthStatsMsg {
            clock: Some(ClockClaimMsg::ntp("a.example.internal", false, Some(900.0))),
            ..HealthStatsMsg::default()
        };
        let back: HealthStatsMsg =
            serde_json::from_value(serde_json::to_value(&stats).expect("serialises"))
                .expect("parses");
        assert_eq!(back.clock, stats.clock);
    }

    #[test]
    fn only_a_well_formed_ntp_claim_is_usable() {
        assert_eq!(
            ClockClaimMsg::ntp("a.example.internal", true, Some(2.0)).usable_ntp(),
            Some(("a.example.internal", true, 2.0))
        );
        let mut other = ClockClaimMsg::ntp("a.example.internal", true, Some(2.0));
        other.source = "ptp".to_owned();
        assert_eq!(other.usable_ntp(), None);
        // A synchronised claim without a measurement is malformed, not proof.
        assert_eq!(ClockClaimMsg::ntp("a", true, None).usable_ntp(), None);
        assert_eq!(
            ClockClaimMsg::ntp("a", true, Some(f64::NAN)).usable_ntp(),
            None
        );
        assert_eq!(ClockClaimMsg::ntp("", false, None).usable_ntp(), None);
    }
}
