// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Encoder-output-to-decode latency on a shared clock (ADR 0035).
//!
//! Every frame already carries the Pier's wall-clock time in its header
//! (`timestamp_ms`, ADR 0026): the moment the Pier received the encoded frame
//! from its encoder. Against the Deck's own clock, at the moment the Deck's
//! decoder finishes that frame, the difference is a latency only if the two
//! clocks agree. When both ends have checked their clock against the same NTP
//! server and report it synchronised, they agree to within the sum of their
//! offsets, plus whatever the path's asymmetry hid from each end's check. The
//! figure is therefore shown as an estimate, with the offsets stated, never as
//! an error bound. It does not include the time inside the encoder before the
//! stamp, nor presentation and scan-out after the decoder. Otherwise Stream
//! Statistics says the clock is not shared. The Deck never sets its clock.

use std::time::{Duration, Instant};

use arcen_protocol::clock::ClockClaimMsg;
use arcen_protocol::messages::HealthStatsMsg;
use arcen_telemetry::clock::{
    CHECK_VALID_FOR, ClockClaim, ClockStatus, Comparability, compare, normalize_server,
};

/// The row's label: exactly the two moments it measures.
pub const ROW_LABEL: &str = "Encoder output to decode";

/// The wire clock counts whole milliseconds, so a frame's age is good to at
/// least this much even on perfectly agreeing clocks.
pub const WIRE_CLOCK_RESOLUTION_MS: f64 = 1.0;

/// Ages beyond this are not a latency (a stalled frame, or a clock that
/// disagrees); they are shown as a disagreement, not as a number.
pub const MAX_PLAUSIBLE_AGE_MS: i32 = 10_000;

/// Starts this Deck's clock check against the server `settings` name; nothing
/// when it names none. The first call decides for the life of the process, so
/// a changed setting applies the next time the Deck starts.
pub fn start_clock_check(settings: &crate::settings::ClientSettings) {
    arcen_telemetry::clock::start_process_watcher(settings.ntp_server.as_deref());
}

/// What the row is built from.
#[derive(Debug, Clone, Copy, Default)]
pub struct FrameClockFacts<'a> {
    /// This Deck's clock check: `None` when the Deck names no server.
    pub local: Option<&'a ClockStatus>,
    /// The Pier's current claim ([`current_pier_claim`]): `None` for an older
    /// Pier or one that names no server.
    pub pier: Option<&'a ClockClaimMsg>,
    /// How old `pier` is ([`current_pier_claim`]). An unknown age is
    /// [`Duration::MAX`]: stale.
    pub pier_claim_age: Duration,
    /// The median recent age of a frame when the Deck decoded it, in
    /// milliseconds on the wire clock; `None` before a fresh frame.
    pub capture_age_ms: Option<i32>,
}

/// The Pier's clock claim as it stands now, and how old it is.
///
/// The hello states the claim once, at the start; every health window after it
/// states it again. Once a window has arrived the hello's claim is never read
/// again, so a server that became unreachable, or a clock that stepped, cannot
/// leave a long session showing a figure the Pier no longer stands behind. A
/// claim is as old as the message that carried it; when the Deck does not know
/// when that arrived the claim is stale ([`Duration::MAX`]), never current.
#[must_use]
pub fn current_pier_claim<'a>(
    hello: Option<(&'a ClockClaimMsg, Option<Instant>)>,
    health: Option<(&'a HealthStatsMsg, Option<Instant>)>,
) -> (Option<&'a ClockClaimMsg>, Duration) {
    let age = |at: Option<Instant>| at.map_or(Duration::MAX, |at| at.elapsed());
    match (health, hello) {
        (Some((stats, at)), _) => (stats.clock.as_ref(), age(at)),
        (None, Some((claim, at))) => (Some(claim), age(at)),
        (None, None) => (None, Duration::ZERO),
    }
}

/// Whether the Pier's frame times and this Deck's clock can be compared.
#[must_use]
pub fn comparability(local: Option<&ClockStatus>, pier: Option<&ClockClaimMsg>) -> Comparability {
    let local = local.map(|status| ClockClaim {
        server: &status.server,
        synced: status.synced,
        offset_ms: status.offset_ms.unwrap_or(0.0),
    });
    // A claim the Deck cannot trust is no claim: `usable_ntp` refuses another
    // source, an empty name and a synchronised claim without a measurement.
    let pier = pier
        .and_then(ClockClaimMsg::usable_ntp)
        .map(|(server, synced, offset_ms)| ClockClaim {
            server,
            synced,
            offset_ms,
        });
    compare(local, pier)
}

/// Why two ends' times are not comparable, or the sum of their offsets.
enum Verdict {
    Shared { offsets_ms: f64 },
    NotShared(&'static str),
}

fn verdict(
    local: Option<&ClockStatus>,
    pier: Option<&ClockClaimMsg>,
    pier_claim_age: Duration,
) -> Verdict {
    if pier_claim_age > CHECK_VALID_FOR {
        return Verdict::NotShared("the Pier's clock status is out of date");
    }
    match comparability(local, pier) {
        Comparability::Shared { uncertainty_ms } => Verdict::Shared {
            offsets_ms: uncertainty_ms,
        },
        other => Verdict::NotShared(why_not(other)),
    }
}

/// What a frame-age sample belongs to: the server the two clocks share, or
/// `None` while they do not. A sample recorded under one key is never read
/// under another ([`crate::client_telemetry::ClientTelemetry::capture_age_ms`]).
#[must_use]
pub fn share_key(
    local: Option<&ClockStatus>,
    pier: Option<&ClockClaimMsg>,
    pier_claim_age: Duration,
) -> Option<String> {
    match verdict(local, pier, pier_claim_age) {
        Verdict::Shared { .. } => local.map(|status| normalize_server(&status.server)),
        Verdict::NotShared(_) => None,
    }
}

/// The median frame age for the row: `telemetry`'s samples under the share the
/// clocks have now, so a stall or a loss of the share leaves none.
#[must_use]
pub fn frame_age_ms(
    telemetry: &crate::client_telemetry::ClientTelemetry,
    local: Option<&ClockStatus>,
    pier: Option<&ClockClaimMsg>,
    pier_claim_age: Duration,
) -> Option<i32> {
    telemetry.capture_age_ms(share_key(local, pier, pier_claim_age).as_deref())
}

/// The Stream Statistics row for encoder-output-to-decode latency; `None` when
/// this Deck names no time server, which is the feature unused and shows
/// nothing.
#[must_use]
pub fn frame_age_row(facts: FrameClockFacts<'_>) -> Option<String> {
    let local = facts.local?;
    let offsets_ms = match verdict(facts.local, facts.pier, facts.pier_claim_age) {
        Verdict::Shared { offsets_ms } => offsets_ms,
        Verdict::NotShared(reason) => {
            return Some(format!("{ROW_LABEL}: clock not shared ({reason})"));
        }
    };
    let offsets = offsets_ms.ceil();
    #[allow(
        clippy::cast_possible_truncation,
        reason = "offsets of a few milliseconds, rounded up, fit an i32"
    )]
    let earliest = -((offsets + WIRE_CLOCK_RESOLUTION_MS) as i32);
    Some(match facts.capture_age_ms {
        None => format!("{ROW_LABEL}: waiting for frames"),
        Some(age) if !(earliest..=MAX_PLAUSIBLE_AGE_MS).contains(&age) => format!(
            "{ROW_LABEL}: clock not shared (the two clocks disagree by more than they report)"
        ),
        // An estimate: each end's offset comes from a round trip that assumes
        // the two directions take equally long, which no measurement here
        // checks, so the offsets are stated, not offered as a bound.
        Some(age) => format!(
            "{ROW_LABEL}: {} ms (estimate; clock offsets {offsets:.0} ms; shared clock {})",
            age.max(0),
            local.server,
        ),
    })
}

const fn why_not(verdict: Comparability) -> &'static str {
    match verdict {
        Comparability::Shared { .. } => "",
        Comparability::LocalUnconfigured => "this Deck names no time server",
        Comparability::PeerUnconfigured => "the Pier names no time server",
        Comparability::LocalUnsynced => "this Deck's clock is not synchronised",
        Comparability::PeerUnsynced => "the Pier's clock is not synchronised",
        Comparability::DifferentServers => "the Pier and this Deck use different time servers",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deck(server: &str, synced: bool, offset_ms: f64) -> ClockStatus {
        ClockStatus {
            server: server.to_owned(),
            synced,
            offset_ms: Some(offset_ms),
        }
    }

    fn facts<'a>(
        local: Option<&'a ClockStatus>,
        pier: Option<&'a ClockClaimMsg>,
        age: Option<i32>,
    ) -> FrameClockFacts<'a> {
        FrameClockFacts {
            local,
            pier,
            pier_claim_age: Duration::ZERO,
            capture_age_ms: age,
        }
    }

    fn row(facts: FrameClockFacts<'_>) -> String {
        frame_age_row(facts).expect("this Deck names a server")
    }

    fn ago(age: Duration) -> Instant {
        Instant::now()
            .checked_sub(age)
            .expect("a monotonic clock that old")
    }

    #[test]
    fn a_shared_clock_shows_an_estimate_with_both_offsets_stated() {
        let local = deck("time.example.internal", true, 1.5);
        let pier = ClockClaimMsg::ntp("Time.Example.Internal.", true, Some(-2.0));
        assert_eq!(
            row(facts(Some(&local), Some(&pier), Some(41))),
            "Encoder output to decode: 41 ms (estimate; clock offsets 4 ms; shared clock \
             time.example.internal)"
        );
        assert_eq!(
            row(facts(Some(&local), Some(&pier), None)),
            "Encoder output to decode: waiting for frames"
        );
    }

    #[test]
    fn a_zero_offset_does_not_promise_a_bound_the_path_could_break() {
        // A 20 ms one-way imbalance biases each end's offset by 10 ms; a
        // compensating clock error makes the measured offsets zero, and the
        // frame's age is then 10 ms off with every offset reading 0.
        let local = deck("t.example.internal", true, 0.0);
        let pier = ClockClaimMsg::ntp("t.example.internal", true, Some(0.0));
        let shown = row(facts(Some(&local), Some(&pier), Some(30)));
        assert!(!shown.contains('±'), "{shown}");
        assert!(shown.contains("estimate"), "{shown}");
        assert!(shown.contains("clock offsets 0 ms"), "{shown}");
        assert!(!shown.to_lowercase().contains("capture"), "{shown}");
    }

    #[test]
    fn every_other_case_says_the_clock_is_not_shared() {
        let server = "time.example.internal";
        let synced = deck(server, true, 0.0);
        let pier = ClockClaimMsg::ntp(server, true, Some(0.0));
        let row = |local: Option<&ClockStatus>, pier: Option<&ClockClaimMsg>| {
            row(facts(local, pier, Some(40)))
        };
        let unsynced = deck(server, false, 80.0);
        let other = ClockClaimMsg::ntp("other.example.internal", true, Some(0.0));
        let unsynced_pier = ClockClaimMsg::ntp(server, false, None);
        for (local, pier, reason) in [
            // An older Pier says nothing at all.
            (Some(&synced), None, "the Pier names no time server"),
            (
                Some(&unsynced),
                Some(&pier),
                "this Deck's clock is not synchronised",
            ),
            (
                Some(&synced),
                Some(&unsynced_pier),
                "the Pier's clock is not synchronised",
            ),
            (
                Some(&synced),
                Some(&other),
                "the Pier and this Deck use different time servers",
            ),
        ] {
            assert_eq!(
                row(local, pier),
                format!("Encoder output to decode: clock not shared ({reason})")
            );
        }
        // A Deck that names no server shows no row at all: the feature is unused.
        assert_eq!(frame_age_row(facts(None, Some(&pier), Some(40))), None);
        // A synchronised claim with no measurement, or from another source, is
        // not a claim.
        let mut ptp = pier.clone();
        ptp.source = "ptp".to_owned();
        for bad in [ClockClaimMsg::ntp(server, true, None), ptp] {
            assert!(row(Some(&synced), Some(&bad)).contains("clock not shared"));
        }
    }

    #[test]
    fn an_age_the_clocks_cannot_explain_is_not_shown_as_a_latency() {
        let local = deck("t.example.internal", true, 0.0);
        let pier = ClockClaimMsg::ntp("t.example.internal", true, Some(0.0));
        for age in [-250, 60_000] {
            assert!(
                row(facts(Some(&local), Some(&pier), Some(age))).contains("clock not shared"),
                "{age}"
            );
        }
        // Within the resolution a slightly negative age is zero.
        assert!(
            row(facts(Some(&local), Some(&pier), Some(-1)))
                .starts_with("Encoder output to decode: 0 ms (estimate")
        );
    }

    #[test]
    fn a_hello_claim_expires_like_a_health_claim_and_fresh_health_restores_it() {
        let hello = ClockClaimMsg::ntp("t.example.internal", true, Some(0.0));
        let local = deck("t.example.internal", true, 0.0);
        let shown = |(claim, age): (Option<&ClockClaimMsg>, Duration)| {
            row(FrameClockFacts {
                pier_claim_age: age,
                ..facts(Some(&local), claim, Some(40))
            })
        };
        // A hello that just arrived, and no windows yet: shared.
        assert!(
            shown(current_pier_claim(
                Some((&hello, Some(Instant::now()))),
                None
            ))
            .contains("40 ms (estimate")
        );
        // The same hello, still the only claim, after a valid check's lifetime.
        let old = ago(CHECK_VALID_FOR + Duration::from_secs(1));
        assert_eq!(
            shown(current_pier_claim(Some((&hello, Some(old))), None)),
            "Encoder output to decode: clock not shared (the Pier's clock status is out of date)"
        );
        // An unknown receipt time is stale, never current.
        assert!(shown(current_pier_claim(Some((&hello, None)), None)).contains("out of date"));
        // A fresh health window restores eligibility.
        let window = HealthStatsMsg {
            clock: Some(hello.clone()),
            ..HealthStatsMsg::default()
        };
        assert!(
            shown(current_pier_claim(
                Some((&hello, Some(old))),
                Some((&window, Some(Instant::now())))
            ))
            .contains("40 ms (estimate")
        );
        // A health claim expires by the same rule.
        assert!(
            shown(current_pier_claim(
                Some((&hello, Some(old))),
                Some((&window, Some(old)))
            ))
            .contains("out of date")
        );
    }

    #[test]
    fn once_a_health_window_has_arrived_the_hello_claim_is_never_read_again() {
        let hello = ClockClaimMsg::ntp("t.example.internal", true, Some(0.0));
        let now = Some(Instant::now());
        let (claim, _) = current_pier_claim(Some((&hello, now)), None);
        assert_eq!(claim, Some(&hello));
        // A window that lost its server says so, and the hello's does not
        // outlive it.
        let lost = HealthStatsMsg {
            clock: Some(ClockClaimMsg::ntp("t.example.internal", false, Some(900.0))),
            ..HealthStatsMsg::default()
        };
        let (claim, age) = current_pier_claim(Some((&hello, now)), Some((&lost, now)));
        assert_eq!(claim, lost.clock.as_ref());
        let local = deck("t.example.internal", true, 0.0);
        assert!(
            row(FrameClockFacts {
                pier_claim_age: age,
                ..facts(Some(&local), claim, Some(40))
            })
            .contains("the Pier's clock is not synchronised")
        );
        // A window without a clock (the Pier stopped claiming one) is no claim.
        let silent = HealthStatsMsg::default();
        assert_eq!(
            current_pier_claim(Some((&hello, now)), Some((&silent, now))).0,
            None
        );
    }

    #[test]
    fn samples_belong_to_the_server_the_clocks_share() {
        let local = deck("T.example.internal", true, 0.0);
        let pier = ClockClaimMsg::ntp("t.example.internal.", true, Some(0.0));
        assert_eq!(
            share_key(Some(&local), Some(&pier), Duration::ZERO).as_deref(),
            Some("t.example.internal")
        );
        let lost = ClockClaimMsg::ntp("t.example.internal", false, None);
        assert_eq!(share_key(Some(&local), Some(&lost), Duration::ZERO), None);
        assert_eq!(share_key(Some(&local), Some(&pier), Duration::MAX), None);
        assert_eq!(share_key(None, Some(&pier), Duration::ZERO), None);
    }
}
