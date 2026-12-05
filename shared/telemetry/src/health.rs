// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Pure `QoS` assessment and caller-clocked health hysteresis.
//!
//! # Frame rate is judged against the content, never the nominal rate
//!
//! A Pier sends a frame only when its content changed (Keel's damage gate,
//! with a keepalive at least once a second), so a sent rate below the
//! session's target is the expected state of a still or slowly changing
//! desktop, and is never on its own evidence of a fault. Frame rate is
//! judged against what the content offered ([`QosSample::fps_content`],
//! [`fps_expected`]), and a shortfall counts only when it is larger than the
//! window's counting noise: content and sent frames are counted at different
//! instants, so a few frames a second either side of a window boundary is
//! measurement, not degradation ([`FPS_DEGRADED_MIN_SHORTFALL`],
//! [`FPS_CRITICAL_MIN_SHORTFALL`]). The same rule holds for the host's
//! frame-rate governor (`arcen_media::video::HostRateGovernor`, which lowers
//! a rate only on proof that the encoder is busy) and for anything a Deck
//! shows as a frame rate. New frame-rate checks follow it: compare with the
//! content rate where the pipeline proves one, and allow for the counting
//! noise.

use std::error::Error;
use std::fmt::{Display, Formatter};

use serde::{Deserialize, Serialize};

/// One bounded `QoS` observation. `None` means unavailable, never zero.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QosSample {
    /// Caller clock in milliseconds.
    pub timestamp_ms: u64,
    /// Observed frames per second.
    pub fps_actual: Option<u32>,
    /// Requested frames per second.
    pub fps_target: Option<u32>,
    /// Frames per second of changed content the source offered for delivery
    /// in this window, when the pipeline can prove it.
    ///
    /// Damage-driven sources — `ScreenCaptureKit`, Wayland `ScreenCast`, the
    /// Keel-gated Xorg and Windows loops — produce a frame only when something
    /// changed, so a still desktop legitimately sends a handful of frames a
    /// second against a target of thirty or sixty. Frame rate is judged
    /// against the smaller of this and [`Self::fps_target`]: a session that
    /// delivered every change is healthy, one that fell behind the changes is
    /// not. `None` means the pipeline cannot tell an idle source from a slow
    /// one, and frame rate is judged against the target as before.
    ///
    /// Report it only from counters that see changes the pipeline then failed
    /// to deliver (captured, superseded, skipped), never from the frames
    /// actually sent, or a backlog would excuse itself.
    pub fps_content: Option<u32>,
    /// Streams (monitors) the frame rates above add up, when more than one:
    /// a two-monitor session's rates are the sum of two streams, each with
    /// its own window boundary. `None` reads as one.
    ///
    /// Frame-rate slack and floors are per stream ([`FPS_QUANTISATION_SLACK`],
    /// [`IDLE_CONTENT_FPS`], [`FPS_CRITICAL_MIN_SHORTFALL`]), so a still
    /// two-monitor desktop is judged like two still desktops, not like one
    /// that fell behind.
    pub fps_streams: Option<u32>,
    /// Streams that sent no frame at all in this window while their content
    /// changed (more than [`IDLE_CONTENT_FPS`], or unproven): judged one by
    /// one, a stalled monitor beside one sending keepalives.
    ///
    /// The totals cannot show it: a monitor stuck at 0 fps with 4 to 10
    /// changed frames a second, beside a still one sending its keepalive,
    /// reads as a small low-motion shortfall of the pair. Any such stream
    /// makes the window critical, as a silent single monitor is. `None` (or
    /// zero) where the Pier has no per-stream counts.
    pub fps_stalled_streams: Option<u32>,
    /// The first of [`Self::fps_stalled_streams`], named, so the event a
    /// stalled window raises says which monitor stalled. `None` where the
    /// Pier does not name its streams.
    pub stalled_stream: Option<StalledStream>,
    /// FPS is inside a stream start/resume/recovery grace window.
    pub fps_warmup: bool,
    /// Estimated path bandwidth.
    pub bandwidth_mbps: Option<u32>,
    /// Frames submitted by the host.
    pub frames_sent: Option<u64>,
    /// Frames dropped by the host.
    pub frames_dropped: Option<u64>,
    /// Frames decoded by the client, counted up to the client's last look
    /// at its presenters in the window, so they are the frames
    /// [`Self::frames_presented`] and [`Self::frames_superseded`] account
    /// for. A frame decoded after that look is still on its way to the
    /// screen and counts in the next window.
    pub frames_decoded: Option<u64>,
    /// Frames presented by the client.
    pub frames_presented: Option<u64>,
    /// Decoded frames the client handed on but did not show because a newer
    /// frame took their place: a presenter queue that keeps only the newest
    /// frame, a frame replaced before the presenter took it, a drawable the
    /// compositor reported without a presentation time (it showed a later
    /// one, or the same picture was already on the glass).
    ///
    /// They are neither presented nor lost: the screen moved on to newer
    /// content, or never changed. Drawables the compositor returned without
    /// a timestamp ([`Self::frames_submitted_untimed`]) count as handled for
    /// [`unpresented_basis_points`]; frames dropped before they reached the
    /// compositor count as handled only up to what bunched arrivals explain
    /// ([`NEWEST_WINS_EXCUSED_BASIS_POINTS`]). Whether the screen kept up is
    /// the frame-rate rule's to judge, from [`Self::frames_presented`]
    /// alone. `None` from a client that does not report them.
    pub frames_superseded: Option<u64>,
    /// The part of [`Self::frames_superseded`] that reached the compositor:
    /// drawables submitted and returned without a presentation time (a
    /// macOS compositor does this for most repeated pictures on a still
    /// desktop).
    ///
    /// Only these, with [`Self::frames_presented`], prove the presenter is
    /// alive for [`fps_expected`]: a media worker that keeps replacing frames
    /// for a presenter that never takes them, or a pacer that keeps dropping
    /// them, supersedes frames while nothing reaches the glass. `None` from a
    /// client that does not report it.
    pub frames_submitted_untimed: Option<u64>,
    /// Host capture time.
    pub capture_time_ms: Option<u32>,
    /// Host encode time.
    pub encode_time_ms: Option<u32>,
    /// Client decode time.
    pub decode_time_ms: Option<u32>,
    /// Client display time.
    pub display_time_ms: Option<u32>,
    /// Application round-trip time.
    pub rtt_ms: Option<u32>,
    /// Input-to-acknowledgement latency.
    pub input_latency_ms: Option<u32>,
    /// Input events in the sample window.
    pub input_events: Option<u64>,
    /// Consecutive missed health intervals.
    pub heartbeat_misses: Option<u32>,
}

/// A stream (monitor) that sent no frame in a window while its content
/// changed ([`QosSample::fps_stalled_streams`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StalledStream {
    /// The stream's session monitor id.
    pub session_monitor_id: u16,
    /// Changed frames per second its capture proved; `None` when unproven
    /// (an unproven stream that sends nothing is a stall, as every Pier
    /// sends a still monitor its keepalive).
    pub fps_content: Option<u32>,
}

/// Which frame-rate rule judged a window, for the `fps_rule` field of a
/// health event: the same `value` and `threshold` mean different things
/// under each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FpsRule {
    /// One stream sent nothing while its content changed
    /// ([`QosSample::fps_stalled_streams`]): `value` is that stream's rate
    /// (zero) and `threshold` the one frame that would have passed.
    StalledStream,
    /// Nothing was delivered at all: judged against the target.
    Silent,
    /// Judged against the changed-content rate the source proved, below the
    /// target ([`QosSample::fps_content`]).
    Content,
    /// Judged against the target: the content rate is unproven, or at least
    /// the target.
    Target,
}

impl FpsRule {
    /// Stable log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::StalledStream => "stalled_stream",
            Self::Silent => "silent",
            Self::Content => "content",
            Self::Target => "target",
        }
    }
}

/// The rule [`assess_health`] judges a sample's frame rate by, or `None`
/// when frame rate cannot be judged.
#[must_use]
pub fn fps_rule(sample: &QosSample) -> Option<FpsRule> {
    let target = sample.fps_target.filter(|target| *target != 0)?;
    Some(if stalled_stream(sample) {
        FpsRule::StalledStream
    } else if silent_window(sample) {
        FpsRule::Silent
    } else if sample.fps_content.is_some_and(|content| content < target) {
        FpsRule::Content
    } else {
        FpsRule::Target
    })
}

/// The frame rate a health event reports as its `value`: the window's rate,
/// or under [`FpsRule::StalledStream`] the stalled stream's, which sent
/// nothing (the window's total includes the streams that did, and once read
/// as "one frame short").
#[must_use]
pub fn fps_value(sample: &QosSample) -> u32 {
    if stalled_stream(sample) {
        0
    } else {
        sample.fps_actual.unwrap_or(0)
    }
}

/// Validated health thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "QosTargetsWire", into = "QosTargetsWire")]
pub struct QosTargets {
    fps_degraded_percent: u8,
    fps_critical_percent: u8,
    rtt_degraded_ms: u32,
    rtt_critical_ms: u32,
    drop_degraded_basis_points: u16,
    drop_critical_basis_points: u16,
    input_degraded_ms: u32,
    input_critical_ms: u32,
    heartbeat_critical_misses: u32,
}

impl QosTargets {
    /// Creates a validated target set.
    ///
    /// Drop thresholds are basis points: 50 is 0.5%, 500 is 5%.
    ///
    /// # Errors
    ///
    /// Returns an error unless degraded and critical thresholds are ordered and
    /// all values are within meaningful bounds.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        fps_degraded_percent: u8,
        fps_critical_percent: u8,
        rtt_degraded_ms: u32,
        rtt_critical_ms: u32,
        drop_degraded_basis_points: u16,
        drop_critical_basis_points: u16,
        input_degraded_ms: u32,
        input_critical_ms: u32,
        heartbeat_critical_misses: u32,
    ) -> Result<Self, QosTargetError> {
        if fps_degraded_percent > 100
            || fps_critical_percent >= fps_degraded_percent
            || rtt_degraded_ms == 0
            || rtt_degraded_ms >= rtt_critical_ms
            || drop_degraded_basis_points >= drop_critical_basis_points
            || drop_critical_basis_points > 10_000
            || input_degraded_ms == 0
            || input_degraded_ms >= input_critical_ms
            || heartbeat_critical_misses == 0
        {
            return Err(QosTargetError);
        }
        Ok(Self {
            fps_degraded_percent,
            fps_critical_percent,
            rtt_degraded_ms,
            rtt_critical_ms,
            drop_degraded_basis_points,
            drop_critical_basis_points,
            input_degraded_ms,
            input_critical_ms,
            heartbeat_critical_misses,
        })
    }

    /// Percentage of target FPS below which health is degraded.
    #[must_use]
    pub const fn fps_degraded_percent(self) -> u8 {
        self.fps_degraded_percent
    }

    /// Percentage of target FPS below which health is critical.
    #[must_use]
    pub const fn fps_critical_percent(self) -> u8 {
        self.fps_critical_percent
    }

    /// RTT threshold for degraded health.
    #[must_use]
    pub const fn rtt_degraded_ms(self) -> u32 {
        self.rtt_degraded_ms
    }

    /// RTT threshold for critical health.
    #[must_use]
    pub const fn rtt_critical_ms(self) -> u32 {
        self.rtt_critical_ms
    }

    /// Drop-ratio threshold for degraded health, in basis points.
    #[must_use]
    pub const fn drop_degraded_basis_points(self) -> u16 {
        self.drop_degraded_basis_points
    }

    /// Drop-ratio threshold for critical health, in basis points.
    #[must_use]
    pub const fn drop_critical_basis_points(self) -> u16 {
        self.drop_critical_basis_points
    }

    /// Input-latency threshold for degraded health.
    #[must_use]
    pub const fn input_degraded_ms(self) -> u32 {
        self.input_degraded_ms
    }

    /// Input-latency threshold for critical health.
    #[must_use]
    pub const fn input_critical_ms(self) -> u32 {
        self.input_critical_ms
    }

    /// Missed-heartbeat threshold for critical health.
    #[must_use]
    pub const fn heartbeat_critical_misses(self) -> u32 {
        self.heartbeat_critical_misses
    }
}

impl Default for QosTargets {
    fn default() -> Self {
        Self {
            fps_degraded_percent: 90,
            fps_critical_percent: 70,
            rtt_degraded_ms: 60,
            rtt_critical_ms: 150,
            drop_degraded_basis_points: 50,
            drop_critical_basis_points: 500,
            input_degraded_ms: 50,
            input_critical_ms: 120,
            heartbeat_critical_misses: 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct QosTargetsWire {
    fps_degraded_percent: u8,
    fps_critical_percent: u8,
    rtt_degraded_ms: u32,
    rtt_critical_ms: u32,
    drop_degraded_basis_points: u16,
    drop_critical_basis_points: u16,
    input_degraded_ms: u32,
    input_critical_ms: u32,
    heartbeat_critical_misses: u32,
}

impl Default for QosTargetsWire {
    fn default() -> Self {
        QosTargets::default().into()
    }
}

impl TryFrom<QosTargetsWire> for QosTargets {
    type Error = QosTargetError;

    fn try_from(value: QosTargetsWire) -> Result<Self, Self::Error> {
        Self::new(
            value.fps_degraded_percent,
            value.fps_critical_percent,
            value.rtt_degraded_ms,
            value.rtt_critical_ms,
            value.drop_degraded_basis_points,
            value.drop_critical_basis_points,
            value.input_degraded_ms,
            value.input_critical_ms,
            value.heartbeat_critical_misses,
        )
    }
}

impl From<QosTargets> for QosTargetsWire {
    fn from(value: QosTargets) -> Self {
        Self {
            fps_degraded_percent: value.fps_degraded_percent,
            fps_critical_percent: value.fps_critical_percent,
            rtt_degraded_ms: value.rtt_degraded_ms,
            rtt_critical_ms: value.rtt_critical_ms,
            drop_degraded_basis_points: value.drop_degraded_basis_points,
            drop_critical_basis_points: value.drop_critical_basis_points,
            input_degraded_ms: value.input_degraded_ms,
            input_critical_ms: value.input_critical_ms,
            heartbeat_critical_misses: value.heartbeat_critical_misses,
        }
    }
}

/// Invalid `QoS` threshold ordering or bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QosTargetError;

impl Display for QosTargetError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("QoS targets are out of range or not strictly ordered")
    }
}

impl Error for QosTargetError {}

/// Three-state operational health.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthState {
    /// Working within targets.
    Ok,
    /// Working outside preferred targets.
    Degraded,
    /// Not working acceptably.
    Critical,
}

impl HealthState {
    /// The canonical lowercase name every host and Deck logs (`ok`,
    /// `degraded`, `critical`), the same as the serde form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Degraded => "degraded",
            Self::Critical => "critical",
        }
    }
}

/// Metric responsible for a health state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthCause {
    /// Delivered or experienced frame rate.
    Fps,
    /// Round-trip latency.
    Rtt,
    /// Frame loss.
    ///
    /// **Dual-purpose, and the two meanings need different counters.** On the
    /// host-delivery side this is real delivery loss, from
    /// `frames_sent`/`frames_dropped`. On the client-experience side
    /// [`assess_presentation_drop`] reuses it for frames that decoded fine and
    /// then never reached the screen without a newer frame taking their
    /// place, from `frames_decoded`/`frames_presented`/`frames_superseded`. A
    /// reporter that resolves the value
    /// from the wrong side prints zero host loss for a real presentation
    /// problem, which reads as a network fault that does not exist.
    Loss,
    /// Input latency.
    InputLatency,
    /// Missed health intervals.
    Heartbeat,
}

impl HealthCause {
    /// The unit of the `value` (and `threshold`) a health event reports for
    /// this cause, for its `value_unit` field: `loss` and `unpresented` are
    /// basis points (500 is 5 %), never frames or percent.
    #[must_use]
    pub const fn value_unit(self) -> &'static str {
        match self {
            Self::Fps => "fps",
            Self::Rtt | Self::InputLatency => "ms",
            Self::Loss => "basis_points",
            Self::Heartbeat => "misses",
        }
    }
}

/// State and cause for one side of a session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthSide {
    /// `None` means no applicable metrics were available.
    pub state: Option<HealthState>,
    /// Dominant cause when metrics were available.
    pub dominant_cause: Option<HealthCause>,
}

/// Host delivery, client experience, and worst overall health.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthAssessment {
    /// Capture/encode/delivery health.
    pub host_delivery: HealthSide,
    /// Decode/present/network/input health.
    pub client_experience: HealthSide,
    /// Worst available state across both sides.
    pub overall: Option<HealthState>,
}

/// Assesses one sample without allocating or consulting a clock.
#[must_use]
pub fn assess_health(sample: &QosSample, targets: &QosTargets) -> HealthAssessment {
    let host_present = sample.frames_sent.is_some()
        || sample.frames_dropped.is_some()
        || sample.capture_time_ms.is_some()
        || sample.encode_time_ms.is_some();
    let client_present = sample.frames_decoded.is_some()
        || sample.frames_presented.is_some()
        || sample.decode_time_ms.is_some()
        || sample.display_time_ms.is_some()
        || sample.rtt_ms.is_some()
        || sample.input_latency_ms.is_some()
        || sample.heartbeat_misses.is_some();

    let mut host = SideAccumulator::default();
    let mut client = SideAccumulator::default();
    if host_present {
        assess_fps(sample, targets, &mut host);
        assess_drop(
            sample.frames_sent,
            sample.frames_dropped,
            targets,
            &mut host,
        );
    }
    if client_present {
        assess_fps(sample, targets, &mut client);
        assess_presentation_drop(sample, targets, &mut client);
        assess_latency(sample, targets, &mut client);
    }

    let host_delivery = host.finish();
    let client_experience = client.finish();
    let overall = match (host_delivery.state, client_experience.state) {
        (Some(host_state), Some(client_state)) => Some(host_state.max(client_state)),
        (state @ Some(_), None) | (None, state @ Some(_)) => state,
        (None, None) => None,
    };
    HealthAssessment {
        host_delivery,
        client_experience,
        overall,
    }
}

#[derive(Debug, Default)]
struct SideAccumulator {
    state: Option<HealthState>,
    cause: Option<HealthCause>,
}

impl SideAccumulator {
    fn observe(&mut self, state: HealthState, cause: HealthCause) {
        if self.state.is_none_or(|current| state > current) {
            self.state = Some(state);
            self.cause = Some(cause);
        }
    }

    fn finish(self) -> HealthSide {
        HealthSide {
            state: self.state,
            dominant_cause: self.cause,
        }
    }
}

/// Frames per second a window had to deliver to be complete: the target,
/// lowered to the content rate when the source proved it was idle for part
/// of the window. `None` when frame rate cannot be judged.
///
/// A window that delivered nothing at all is judged against the target
/// whatever the content: every Pier sends a keepalive at least once a second
/// on a still desktop (Keel's idle cadence), so silence is a stall, never
/// idleness. Silence is judged from the window's frame count where the
/// sample has one, not from `fps_actual`: one keepalive in a two-second
/// window is an integer rate of zero, and is not silence. A client's count
/// is what its presenter put in front of the compositor: frames it presented
/// and drawables returned without a timestamp
/// ([`QosSample::frames_submitted_untimed`]). A macOS drawable that repeats
/// the picture on a still desktop often comes back without a presentation
/// time; a presenter that submitted every keepalive is not silent because
/// the compositor did not timestamp them. Frames superseded before they
/// reached the compositor are no proof of life: a dead presenter's worker
/// and pacer keep replacing them.
#[must_use]
pub fn fps_expected(sample: &QosSample) -> Option<u32> {
    let target = sample.fps_target.filter(|target| *target != 0)?;
    if silent_window(sample) {
        return Some(target);
    }
    Some(
        sample
            .fps_content
            .map_or(target, |content| content.min(target)),
    )
}

/// Whether the window delivered nothing: no frame sent (host), none
/// presented or submitted untimed (client), or a rate of zero where the
/// sample counts no frames.
///
/// A client that predates [`QosSample::frames_submitted_untimed`] cannot say
/// what reached its compositor; its window is silent only when nothing was
/// decoded or presented, so its untimestamped keepalives on a still desktop
/// do not read as a stall on a newer Pier either.
fn silent_window(sample: &QosSample) -> bool {
    let delivered = sample.frames_sent.or_else(|| {
        let presented = sample.frames_presented?;
        Some(match sample.frames_submitted_untimed {
            Some(untimed) => presented.saturating_add(untimed),
            None => presented.max(sample.frames_decoded.unwrap_or(0)),
        })
    });
    delivered.map_or(sample.fps_actual == Some(0), |frames| frames == 0)
}

/// Changed frames per second at or below which a source is idle: a still
/// desktop's keepalive (one a second on every Pier) and the odd changed
/// frame of a caret or a clock.
///
/// A window this quiet is not judged for frame rate or presentation as long
/// as frames still arrive and are handled (a silent window is still a
/// stall, see [`fps_expected`]). The picture is the same whether a repeat
/// reached the glass, so a shortfall here measures integer rates of one or
/// two frames a window, a frame in flight at the window boundary or a
/// compositor that does not timestamp a repeated picture, never anything a
/// user sees; seen live, idle desktops on every Pier went critical for it.
/// A presenter that stops is caught the moment the content moves.
pub const IDLE_CONTENT_FPS: u32 = 2;

/// Whether the window's content was idle ([`IDLE_CONTENT_FPS`] for each
/// stream).
fn idle_content(sample: &QosSample) -> bool {
    sample
        .fps_content
        .is_some_and(|content| content <= per_streams(sample, IDLE_CONTENT_FPS))
}

/// `per_stream` for each stream the sample's rates add up
/// ([`QosSample::fps_streams`]).
fn per_streams(sample: &QosSample, per_stream: u32) -> u32 {
    per_stream.saturating_mul(sample.fps_streams.unwrap_or(1).max(1))
}

/// The lowest whole frame rate this sample could have and not be judged
/// `state` or worse, for reporting the threshold a health transition
/// crossed. `None` when frame rate cannot be judged.
///
/// A rate fails when it is below a percentage of [`fps_expected`], so the
/// threshold rounds up: at 8 fps expected and 70 %, 5 fps fails and the
/// threshold is 6, never 5. A failing rate is always strictly below it,
/// including where the quantisation slack ([`FPS_QUANTISATION_SLACK`]) or the
/// critical floor ([`FPS_CRITICAL_MIN_SHORTFALL`]) lets a rate pass sooner.
#[must_use]
pub fn fps_threshold(sample: &QosSample, targets: &QosTargets, state: HealthState) -> Option<u32> {
    let critical = state == HealthState::Critical;
    let percent = if critical {
        targets.fps_critical_percent
    } else {
        targets.fps_degraded_percent
    };
    fps_expected(sample).map(|expected| {
        let by_percent = u64::from(expected)
            .saturating_mul(u64::from(percent))
            .div_ceil(100);
        let silent = silent_window(sample);
        let noise = if silent {
            // A silent window is judged on the quantisation slack alone.
            per_streams(sample, FPS_QUANTISATION_SLACK)
        } else {
            per_streams(sample, FPS_DEGRADED_MIN_SHORTFALL).saturating_sub(1)
        };
        let threshold = u32::try_from(by_percent)
            .unwrap_or(u32::MAX)
            .min(expected.saturating_sub(noise));
        if stalled_stream(sample) {
            // Judged on the stalled stream ([`fps_value`]): any frame passes.
            return 1;
        }
        let threshold = if critical && !silent {
            // Critical needs a shortfall of the floor or more: a rate of
            // `expected - floor` fails, one frame more does not.
            threshold.min(
                expected
                    .saturating_sub(per_streams(sample, FPS_CRITICAL_MIN_SHORTFALL))
                    .saturating_add(1),
            )
        } else {
            threshold
        };
        // A rate of zero is a silent window, which fails whenever the target
        // is more than the quantisation slack, however small the shortfall.
        threshold.max(u32::from(
            expected > per_streams(sample, FPS_QUANTISATION_SLACK),
        ))
    })
}

/// Whole frames per second, per stream, of a window's shortfall that is
/// counting, not delivery: the part of [`FPS_DEGRADED_MIN_SHORTFALL`] that
/// also applies to a window that delivered nothing.
///
/// Rates are integer frames per window, and content and sent frames are not
/// counted at the same instant: at two changed frames a second, a frame
/// captured just before a window boundary and sent just after it reads as one
/// sent against two offered. One frame a second is that quantisation, not a
/// shortfall. Each stream has its own boundary, so a two-monitor session
/// has two frames of it.
pub const FPS_QUANTISATION_SLACK: u32 = 1;

/// Fewest whole frames per second, per stream, a window that still
/// delivers must fall short of [`fps_expected`] by to be judged at all.
///
/// Keel-gated streams send on change, and the content and sent counts of a
/// window are taken at different instants: a burst that lands across a
/// window boundary, or two changes inside one frame interval (the newer
/// supersedes the older, by design), reads as one or two frames short per
/// stream. Seen live on a still Grading desktop, such windows raised
/// `HEALTH_DEGRADED fps` about forty times an hour, two thirds of them less
/// than five frames short ("27 against 28" on two monitors). At the usual
/// content rates this changes nothing real: 24 fps content that delivers 21
/// is three short and below 90 %, as before; at 60 the 90 % rule (six short)
/// still decides first. A window that delivers nothing is judged without it.
pub const FPS_DEGRADED_MIN_SHORTFALL: u32 = 3;

/// Fewest whole frames per second, per stream, a window that still
/// delivers must fall short of [`fps_expected`] by to be judged critical; a
/// smaller shortfall is at most degraded.
///
/// Critical means the session is not working acceptably. A low-motion
/// window (a caret, a scrolling list, a still image being retouched) that
/// shows 3 of 5 changed frames, or 13 of 20 on two monitors, is uneven, not
/// broken; seen live, such windows raised `HEALTH_CRITICAL` dozens of times a
/// day on a mostly still Grading desktop. Moving content that loses five
/// frames a second or more on a stream, and a window that delivers nothing at
/// all, are still critical.
pub const FPS_CRITICAL_MIN_SHORTFALL: u32 = 5;

/// Whether a stream sent nothing while its content changed
/// ([`QosSample::fps_stalled_streams`]).
fn stalled_stream(sample: &QosSample) -> bool {
    sample
        .fps_stalled_streams
        .is_some_and(|stalled| stalled > 0)
}

fn assess_fps(sample: &QosSample, targets: &QosTargets, side: &mut SideAccumulator) {
    if sample.fps_warmup {
        return;
    }
    let Some(actual) = sample.fps_actual else {
        return;
    };
    let Some(expected) = fps_expected(sample) else {
        return;
    };
    let silent = silent_window(sample);
    if stalled_stream(sample) {
        side.observe(HealthState::Critical, HealthCause::Fps);
        return;
    }
    let within_noise =
        expected.saturating_sub(actual) < per_streams(sample, FPS_DEGRADED_MIN_SHORTFALL);
    if actual.saturating_add(per_streams(sample, FPS_QUANTISATION_SLACK)) >= expected
        || (!silent && (within_noise || idle_content(sample)))
    {
        side.observe(HealthState::Ok, HealthCause::Fps);
        return;
    }
    let percent = u64::from(actual).saturating_mul(100) / u64::from(expected);
    let shortfall_counts =
        silent || expected - actual >= per_streams(sample, FPS_CRITICAL_MIN_SHORTFALL);
    let state = if percent < u64::from(targets.fps_critical_percent) && shortfall_counts {
        HealthState::Critical
    } else if percent < u64::from(targets.fps_degraded_percent) {
        HealthState::Degraded
    } else {
        HealthState::Ok
    };
    side.observe(state, HealthCause::Fps);
}

fn assess_drop(
    frames: Option<u64>,
    dropped: Option<u64>,
    targets: &QosTargets,
    side: &mut SideAccumulator,
) {
    let (Some(frames), Some(dropped)) = (frames, dropped) else {
        return;
    };
    let total = frames.saturating_add(dropped);
    if total == 0 {
        return;
    }
    let basis_points = dropped.saturating_mul(10_000) / total;
    let state = if basis_points > u64::from(targets.drop_critical_basis_points) {
        HealthState::Critical
    } else if basis_points >= u64::from(targets.drop_degraded_basis_points) {
        HealthState::Degraded
    } else {
        HealthState::Ok
    };
    side.observe(state, HealthCause::Loss);
}

/// Decoded frames a window may leave unpresented before supersession counts.
///
/// Decoded frames are counted up to the client's last look at its
/// presenters ([`QosSample::frames_decoded`]), but at that look a frame
/// just decoded is still on its way to the presenter, and a presenter on a
/// composed display keeps a second or third picture in flight
/// (`arcen_media::presentation::NewestPresentDepth`). Both Decks report
/// the frames their presenters hold, so those count in the window that
/// learns their outcome; this allowance covers the hand-over to the
/// presenter. On a busy stream those
/// frames are noise; on a still desktop sending three frames a window one of
/// them read as a third of the stream lost, and raised a critical
/// presentation alarm on sessions that presented every frame.
const PRESENTATION_IN_FLIGHT_FRAMES: u64 = 2;

/// Fewest decoded frames in a window for which a presentation shortfall is
/// judged at all: two a second over the Deck's five-second window.
///
/// Supersession means a newer frame arrived before the last one reached the
/// screen. A still desktop sends a keepalive a second, so that cannot happen;
/// what a shortfall measures there is the client's presentation accounting
/// trailing its decode count by a frame or two at the window boundary. Seen
/// live: a Deck that put every keepalive on glass reported two of five
/// unpresented, and the Pier's view of it went critical. A client that
/// presents nothing at all is still caught, by the frame-rate rule.
const PRESENTATION_MIN_DECODED: u64 = 10;

/// Frames dropped for a newer one before they reached the compositor (a
/// newest-wins pacer, a media-worker slot replaced) that count as handled,
/// in basis points of the frames decoded; the rest are lost.
///
/// A 60 fps stream whose frames arrive bunched on a 120 Hz display has a
/// frame replaced now and then (seen live: 8 of 300, under 3 %). A
/// presenter that sheds a steady tenth of moving content is losing it,
/// whatever replaced it, and reads critical as it did before supersession
/// was counted.
pub const NEWEST_WINS_EXCUSED_BASIS_POINTS: u64 = 300;

/// Decoded frames that never reached the screen, in basis points of the
/// frames decoded: frames lost inside the client's presentation path.
///
/// Drawables the compositor returned without a timestamp
/// ([`QosSample::frames_submitted_untimed`]) are handled, not lost: the
/// screen showed a later one or kept the same picture. Other superseded
/// frames ([`QosSample::frames_superseded`]) are handled only up to
/// [`NEWEST_WINS_EXCUSED_BASIS_POINTS`] of the window. Whether the screen
/// kept up with the content is the frame-rate rule's to judge. Judged only on windows of at least [`PRESENTATION_MIN_DECODED`]
/// frames whose content is not idle ([`IDLE_CONTENT_FPS`]), after allowing
/// the frames legitimately still in flight at the window boundary.
///
/// **This is not transport loss**, despite feeding [`HealthCause::Loss`]:
/// every frame counted here arrived intact and decoded. Reporters call it
/// `unpresented`; see the note on [`HealthCause::Loss`].
#[must_use]
pub fn unpresented_basis_points(sample: &QosSample) -> Option<u32> {
    let (Some(decoded), Some(presented)) = (sample.frames_decoded, sample.frames_presented) else {
        return None;
    };
    if decoded == 0 {
        return (presented != 0).then_some(0);
    }
    if decoded < PRESENTATION_MIN_DECODED || idle_content(sample) {
        return Some(0);
    }
    let superseded = sample.frames_superseded.unwrap_or(0);
    let untimed = sample.frames_submitted_untimed.unwrap_or(0).min(superseded);
    let newest_wins = superseded
        .saturating_sub(untimed)
        .min(decoded.saturating_mul(NEWEST_WINS_EXCUSED_BASIS_POINTS) / 10_000);
    let missed = decoded
        .saturating_sub(presented)
        .saturating_sub(untimed)
        .saturating_sub(newest_wins)
        .saturating_sub(PRESENTATION_IN_FLIGHT_FRAMES);
    Some(u32::try_from(missed.saturating_mul(10_000) / decoded).unwrap_or(u32::MAX))
}

/// Client-side presentation supersession, reported as [`HealthCause::Loss`].
///
/// The denominator is `frames_decoded`, so a reporter must resolve this cause
/// from the client counters rather than from host delivery — see the note on
/// [`HealthCause::Loss`].
fn assess_presentation_drop(sample: &QosSample, targets: &QosTargets, side: &mut SideAccumulator) {
    let Some(basis_points) = unpresented_basis_points(sample) else {
        return;
    };
    let state = if basis_points > u32::from(targets.drop_critical_basis_points) {
        HealthState::Critical
    } else if basis_points >= u32::from(targets.drop_degraded_basis_points) {
        HealthState::Degraded
    } else {
        HealthState::Ok
    };
    side.observe(state, HealthCause::Loss);
}

fn assess_latency(sample: &QosSample, targets: &QosTargets, side: &mut SideAccumulator) {
    if let Some(rtt) = sample.rtt_ms {
        let state = if rtt > targets.rtt_critical_ms {
            HealthState::Critical
        } else if rtt > targets.rtt_degraded_ms {
            HealthState::Degraded
        } else {
            HealthState::Ok
        };
        side.observe(state, HealthCause::Rtt);
    }
    if let Some(input) = sample.input_latency_ms {
        let state = if input > targets.input_critical_ms {
            HealthState::Critical
        } else if input > targets.input_degraded_ms {
            HealthState::Degraded
        } else {
            HealthState::Ok
        };
        side.observe(state, HealthCause::InputLatency);
    }
    if let Some(misses) = sample.heartbeat_misses {
        let state = if misses >= targets.heartbeat_critical_misses {
            HealthState::Critical
        } else if misses > 0 {
            HealthState::Degraded
        } else {
            HealthState::Ok
        };
        side.observe(state, HealthCause::Heartbeat);
    }
}

/// One committed two-window health transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HealthTransition {
    /// Previous state, absent for initial establishment.
    pub previous: Option<HealthState>,
    /// Newly committed state.
    pub current: HealthState,
    /// Caller-provided transition time.
    pub timestamp_ms: u64,
}

/// Deterministic two-consecutive-window hysteresis tracker.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HealthTracker {
    current: Option<HealthState>,
    pending: Option<HealthState>,
    pending_windows: u8,
    last_timestamp_ms: Option<u64>,
}

impl HealthTracker {
    /// Returns the committed state.
    #[must_use]
    pub const fn current(self) -> Option<HealthState> {
        self.current
    }

    /// Applies an assessment using the caller's monotonic clock.
    ///
    /// Missing health resets a pending transition and never means `Ok`.
    ///
    /// # Errors
    ///
    /// Returns an error when the caller clock moves backwards.
    pub fn update(
        &mut self,
        timestamp_ms: u64,
        assessment: &HealthAssessment,
    ) -> Result<Option<HealthTransition>, HealthTrackerError> {
        if self
            .last_timestamp_ms
            .is_some_and(|previous| timestamp_ms < previous)
        {
            return Err(HealthTrackerError::ClockMovedBackwards);
        }
        self.last_timestamp_ms = Some(timestamp_ms);
        let Some(candidate) = assessment.overall else {
            self.pending = None;
            self.pending_windows = 0;
            return Ok(None);
        };
        if self.current == Some(candidate) {
            self.pending = None;
            self.pending_windows = 0;
            return Ok(None);
        }
        if self.pending == Some(candidate) {
            self.pending_windows = self.pending_windows.saturating_add(1);
        } else {
            self.pending = Some(candidate);
            self.pending_windows = 1;
        }
        if self.pending_windows < 2 {
            return Ok(None);
        }
        let transition = HealthTransition {
            previous: self.current,
            current: candidate,
            timestamp_ms,
        };
        self.current = Some(candidate);
        self.pending = None;
        self.pending_windows = 0;
        Ok(Some(transition))
    }
}

/// Hysteresis tracker input error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthTrackerError {
    /// Caller-provided monotonic clock decreased.
    ClockMovedBackwards,
}

impl Display for HealthTrackerError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("health tracker clock moved backwards")
    }
}

impl Error for HealthTrackerError {}

/// A host's cumulative delivery counters at one health tick.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostCounterTotals {
    /// Frames sent since the session started.
    pub frames_sent: u64,
    /// Frames dropped since the session started.
    pub frames_dropped: u64,
    /// Media bytes sent since the session started.
    pub bytes_sent: u64,
    /// Input events applied since the session started.
    pub input_events: u64,
    /// Frames carrying changed content the capture source offered since the
    /// session started, for a damage-driven source that can prove it. The
    /// window's rate becomes [`QosSample::fps_content`], so a still desktop
    /// is judged against what changed rather than the target alone.
    pub frames_offered: Option<u64>,
}

/// One health window: what changed since the previous tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostWindow {
    /// The window's host-side sample: frame and input counts are deltas,
    /// `fps_actual` is the frames sent per second over the window,
    /// `fps_target` the contract and `fps_content` the offered rate (see
    /// [`HostCounterTotals::frames_offered`]); [`fps_expected`] combines them.
    pub sample: QosSample,
    /// Media bytes sent over the window, in megabits per second.
    pub bandwidth_mbps: f64,
    /// The window's length in milliseconds.
    pub elapsed_ms: u64,
}

/// Collects a capture loop's per-second content proofs over one health
/// window, for [`QosSample::fps_content`].
///
/// Capture loops report about once a second; health windows are longer. Only
/// the latest second would let a busy second the pipeline fell behind in,
/// followed by an idle one, read as healthy. So every second in the window
/// is recorded, and the window proves a content rate only when **every**
/// second did (each showed spare capacity: the source, not the pipeline, set
/// its pace); the rate is then the mean of their content counts.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ContentWindow {
    seconds: u32,
    unproven: u32,
    frames: u64,
}

impl ContentWindow {
    /// Records one stats second: `Some(frames)` when it proved the source set
    /// the pace and that many changed frames were offered, `None` otherwise.
    pub fn record(&mut self, content: Option<u32>) {
        self.seconds = self.seconds.saturating_add(1);
        match content {
            Some(frames) => self.frames = self.frames.saturating_add(u64::from(frames)),
            None => self.unproven = self.unproven.saturating_add(1),
        }
    }

    /// The window's proven content rate, and starts the next window. `None`
    /// when any second was unproven, or when no second was reported at all.
    pub fn take_fps(&mut self) -> Option<u32> {
        let window = std::mem::take(self);
        (window.seconds > 0 && window.unproven == 0)
            .then(|| u32::try_from(window.frames / u64::from(window.seconds)).unwrap_or(u32::MAX))
    }
}

/// What a damage-driven capture source has reported so far, cumulative
/// since it started: a source that delivers a buffer only when the screen
/// changed, and now and then one that says it did not (macOS
/// `ScreenCaptureKit`'s `SCFrameStatus::Idle`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DamageSourceReports {
    /// Buffers the source delivered, of any kind.
    pub delivered: u64,
    /// Positive reports that nothing changed: buffers the source marked
    /// unchanged, and frames the pipeline compared and found unchanged.
    pub unchanged: u64,
    /// Whether the last buffer the source delivered said the screen was
    /// still. Any other buffer (changed content, a blank or suspended
    /// stream) clears it.
    pub last_still: bool,
}

/// Proves, one health window at a time, that a damage-driven capture source
/// set its own pace, for [`QosSample::fps_content`].
///
/// A window is proven when the source said the screen was still in it, or
/// when it delivered nothing at all and the last thing it said was that the
/// screen was still. The second case is a still desktop: `ScreenCaptureKit`
/// reports `Idle` once after the screen stops changing and then delivers
/// nothing until it changes again, so a window of a still desktop holds no
/// buffer at all. Judged as unproven, such a window owed the full target and
/// a desktop sending its keepalive read as a stall, and went critical about
/// once a minute.
///
/// A source that falls behind a busy screen still delivers changed frames,
/// which clear the latch until it reports still again; one that stops
/// delivering in the middle of motion left changed content as its last word,
/// and stays unproven, so both are still judged against the target.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DamageSourceIdle {
    last: DamageSourceReports,
}

impl DamageSourceIdle {
    /// Consumes one window, given the source's reports so far.
    pub fn proven(&mut self, now: DamageSourceReports) -> bool {
        let reported_still = now.unchanged > self.last.unchanged;
        let quiet_since_still = now.delivered == self.last.delivered && now.last_still;
        self.last = now;
        reported_still || quiet_since_still
    }
}

/// What a window owes across every output a host captures, each output
/// judged against its own target ([`outputs_content`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutputsContent {
    /// The window's whole target: the sum of every output's own, for
    /// [`QosSample::fps_target`]. A multi-monitor session serves each
    /// monitor at its own Deck display's rate, so a 30 Hz monitor beside a
    /// 120 Hz one owes 30, not the primary's rate.
    pub fps_target: u32,
    /// The rate the window had to deliver, for [`QosSample::fps_content`]:
    /// `None` when no output proved anything (the whole target is owed) or
    /// there are no outputs.
    pub fps_content: Option<u32>,
}

/// Judges each output a host captures on its own target and evidence:
/// `outputs` yields one `(target, proven)` per output, `proven` being its
/// capture's content rate (`Some`, see [`ContentWindow::take_fps`]) or
/// `None`. An output that proved its content rate owes that rate, up to its
/// target; one that proved nothing owes its full target. A still second
/// display therefore no longer makes a busy first one look idle, nor does a
/// busy one make a still one look stalled, and a fast display is judged at
/// its own rate rather than the primary's.
///
/// Every rate is consumed, so a caller may pass each output's
/// `take_fps()` directly and every window still starts afresh.
#[must_use]
pub fn outputs_content(outputs: impl IntoIterator<Item = (u32, Option<u32>)>) -> OutputsContent {
    let mut proven = false;
    let mut owed = 0_u32;
    let mut target = 0_u32;
    for (output_target, rate) in outputs {
        proven |= rate.is_some();
        target = target.saturating_add(output_target);
        owed =
            owed.saturating_add(rate.map_or(output_target, |content| content.min(output_target)));
    }
    OutputsContent {
        fps_target: target,
        fps_content: proven.then_some(owed),
    }
}

/// Turns a host's cumulative counters into per-window samples, so every host
/// reports the window its `sample_window_secs` declares rather than session
/// totals.
#[derive(Debug, Clone, Copy, Default)]
pub struct HostWindowTracker {
    previous: HostCounterTotals,
    previous_ms: Option<u64>,
    first_ms: Option<u64>,
}

/// How long after a host's first health window its frame rate is not judged:
/// a stream ramps up after start, resume and recovery.
pub const HOST_FPS_WARMUP_MS: u64 = 10_000;

impl HostWindowTracker {
    /// Observes `totals` at the caller's monotonic `timestamp_ms`. The first
    /// window is taken to be `nominal_window_ms` long; a clock that did not
    /// advance counts as one millisecond.
    #[must_use]
    pub fn observe(
        &mut self,
        timestamp_ms: u64,
        fps_target: u32,
        totals: HostCounterTotals,
        nominal_window_ms: u64,
    ) -> HostWindow {
        let elapsed_ms = self
            .previous_ms
            .map_or(nominal_window_ms.max(1), |previous| {
                timestamp_ms.saturating_sub(previous).max(1)
            });
        let previous = self.previous;
        let first_ms = *self.first_ms.get_or_insert(timestamp_ms);
        let sent = totals.frames_sent.saturating_sub(previous.frames_sent);
        let bytes = totals.bytes_sent.saturating_sub(previous.bytes_sent);
        let offered_fps = totals.frames_offered.map(|offered| {
            let delta = offered.saturating_sub(previous.frames_offered.unwrap_or(0));
            u32::try_from(delta.saturating_mul(1_000) / elapsed_ms).unwrap_or(u32::MAX)
        });
        self.previous = totals;
        self.previous_ms = Some(timestamp_ms);
        // Bounded to u32 so the conversion is exact: 4 GB in one window is
        // far beyond any link this measures.
        let bandwidth_mbps = f64::from(u32::try_from(bytes).unwrap_or(u32::MAX)) * 8.0
            / (f64::from(u32::try_from(elapsed_ms).unwrap_or(u32::MAX)) * 1_000.0);
        HostWindow {
            sample: QosSample {
                timestamp_ms,
                fps_actual: u32::try_from(sent.saturating_mul(1_000) / elapsed_ms).ok(),
                fps_target: Some(fps_target),
                fps_content: offered_fps,
                fps_warmup: timestamp_ms.saturating_sub(first_ms) < HOST_FPS_WARMUP_MS,
                frames_sent: Some(sent),
                frames_dropped: Some(
                    totals
                        .frames_dropped
                        .saturating_sub(previous.frames_dropped),
                ),
                input_events: Some(totals.input_events.saturating_sub(previous.input_events)),
                ..QosSample::default()
            },
            bandwidth_mbps,
            elapsed_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_content_window_is_proven_only_when_every_second_was() {
        let mut window = ContentWindow::default();
        assert_eq!(window.take_fps(), None, "no stats line, no proof");
        // Two still seconds.
        window.record(Some(1));
        window.record(Some(3));
        assert_eq!(window.take_fps(), Some(2));
        // A busy second the pipeline fell behind in, then an idle one: the
        // idle second must not excuse the busy one.
        window.record(None);
        window.record(Some(0));
        assert_eq!(window.take_fps(), None);
        let sample = QosSample {
            fps_actual: Some(15),
            fps_target: Some(60),
            fps_content: window.take_fps(),
            frames_sent: Some(30),
            frames_dropped: Some(0),
            ..QosSample::default()
        };
        assert_eq!(
            assess_health(&sample, &QosTargets::default())
                .host_delivery
                .state,
            Some(HealthState::Critical)
        );
        // Taking starts the next window.
        window.record(Some(4));
        assert_eq!(window.take_fps(), Some(4));
    }

    #[test]
    fn a_damage_source_quiet_since_it_said_still_proves_a_still_desktop() {
        let judged = |content: Option<u32>, sent: u64| {
            let sample = QosSample {
                // One keepalive a second over a two-second window.
                fps_actual: u32::try_from(sent / 2).ok(),
                fps_target: Some(60),
                fps_content: content,
                frames_sent: Some(sent),
                frames_dropped: Some(0),
                ..QosSample::default()
            };
            assess_health(&sample, &QosTargets::default())
                .host_delivery
                .state
        };
        let mut idle = DamageSourceIdle::default();
        let mut source = DamageSourceReports::default();
        assert!(!idle.proven(source), "nothing reported yet");
        // Motion: changed frames only, then the source says still once.
        source.delivered += 60;
        assert!(!idle.proven(source), "busy: no proof");
        source.delivered += 1;
        source.unchanged += 1;
        source.last_still = true;
        assert!(idle.proven(source));
        // The still desktop as `ScreenCaptureKit` serves it (seen live on a
        // macOS Pier): nothing more for minutes. Each window is proven, owes
        // the content that changed (none) and is ok on its keepalives.
        for _ in 0..30 {
            let proven = idle.proven(source);
            assert!(proven);
            assert_eq!(judged(proven.then_some(0), 2), Some(HealthState::Ok));
        }
        // Before the latch, the same windows owed the target and went
        // critical.
        assert_eq!(judged(None, 2), Some(HealthState::Critical));
        // A still window that sent nothing at all is still a stall.
        assert_eq!(judged(Some(0), 0), Some(HealthState::Critical));
        // The screen changes again: the changed frames clear the latch...
        source.delivered += 3;
        source.last_still = false;
        assert!(!idle.proven(source));
        // ...and a source that stops delivering in the middle of motion
        // stays unproven, judged against the target.
        assert!(!idle.proven(source));
        assert_eq!(judged(None, 2), Some(HealthState::Critical));
        // A source falling behind a busy screen keeps delivering changed
        // frames and proves nothing either.
        source.delivered += 16;
        assert!(!idle.proven(source));
        // A blank or suspended buffer after the still report clears it too.
        source.delivered += 1;
        source.unchanged += 1;
        source.last_still = true;
        assert!(idle.proven(source));
        source.delivered += 1;
        source.last_still = false;
        assert!(!idle.proven(source));
        assert!(!idle.proven(source));
    }

    #[test]
    fn every_output_owes_only_what_it_proved() {
        let judged = |sent: u64, rates: [Option<u32>; 2]| {
            let content = outputs_content(rates.map(|rate| (60, rate)));
            let sample = QosSample {
                fps_actual: u32::try_from(sent / 2).ok(),
                fps_target: Some(content.fps_target),
                fps_content: content.fps_content,
                frames_sent: Some(sent),
                frames_dropped: Some(0),
                ..QosSample::default()
            };
            assess_health(&sample, &QosTargets::default())
                .host_delivery
                .state
        };
        // Two still displays sending their keepalives: nothing owed.
        assert_eq!(judged(4, [Some(0), Some(1)]), Some(HealthState::Ok));
        // A still display beside one that proved nothing still owes the
        // busy one's whole target.
        assert_eq!(judged(4, [Some(0), None]), Some(HealthState::Critical));
        // A display whose content outran its target owes only the target.
        assert_eq!(judged(240, [Some(90), Some(60)]), Some(HealthState::Ok));
        // Moving content the pipeline fell behind on is still caught.
        assert_eq!(
            judged(120, [Some(60), Some(60)]),
            Some(HealthState::Critical)
        );
        assert_eq!(outputs_content([(60, None), (60, None)]).fps_content, None);
        assert_eq!(outputs_content([]), OutputsContent::default());
    }

    #[test]
    fn each_output_is_judged_at_its_own_rate() {
        let judged = |sent: u64, outputs: [(u32, Option<u32>); 2]| {
            let content = outputs_content(outputs);
            let sample = QosSample {
                fps_actual: u32::try_from(sent / 2).ok(),
                fps_target: Some(content.fps_target),
                fps_content: content.fps_content,
                frames_sent: Some(sent),
                frames_dropped: Some(0),
                ..QosSample::default()
            };
            (
                content.fps_target,
                assess_health(&sample, &QosTargets::default())
                    .host_delivery
                    .state,
            )
        };
        // A 30 Hz and a 120 Hz monitor, both moving: 150 a second is owed.
        // At the primary's rate (30 each) the 120 Hz one's shortfall to 60
        // was invisible; at its own it is caught.
        assert_eq!(
            judged(2 * 150, [(30, Some(30)), (120, Some(120))]),
            (150, Some(HealthState::Ok))
        );
        assert_eq!(
            judged(2 * 90, [(30, Some(30)), (120, Some(120))]).1,
            Some(HealthState::Critical)
        );
        // A still fast monitor owes nothing beyond its keepalive.
        assert_eq!(
            judged(2 * 31, [(30, Some(30)), (120, Some(1))]).1,
            Some(HealthState::Ok)
        );
    }

    #[test]
    fn host_windows_report_deltas_over_the_elapsed_window() {
        let mut tracker = HostWindowTracker::default();
        let first = tracker.observe(
            10_000,
            60,
            HostCounterTotals {
                frames_sent: 120,
                frames_dropped: 2,
                bytes_sent: 1_000_000,
                input_events: 10,
                frames_offered: None,
            },
            2_000,
        );
        assert_eq!(first.elapsed_ms, 2_000);
        assert!(first.sample.fps_warmup);
        assert_eq!(first.sample.fps_actual, Some(60));
        assert_eq!(first.sample.frames_sent, Some(120));
        assert!((first.bandwidth_mbps - 4.0).abs() < 1e-9);
        let second = tracker.observe(
            14_000,
            60,
            HostCounterTotals {
                frames_sent: 240,
                frames_dropped: 5,
                bytes_sent: 1_500_000,
                input_events: 10,
                frames_offered: None,
            },
            2_000,
        );
        assert_eq!(second.elapsed_ms, 4_000);
        assert_eq!(second.sample.fps_actual, Some(30));
        assert_eq!(second.sample.frames_sent, Some(120));
        assert_eq!(second.sample.frames_dropped, Some(3));
        assert_eq!(second.sample.input_events, Some(0));
        assert!((second.bandwidth_mbps - 1.0).abs() < 1e-9);
        // Past the warm-up a stalled host reads as zero frames: critical.
        let stalled = tracker.observe(
            22_000,
            60,
            HostCounterTotals {
                frames_sent: 240,
                frames_dropped: 5,
                bytes_sent: 1_500_000,
                input_events: 10,
                frames_offered: None,
            },
            2_000,
        );
        assert!(!stalled.sample.fps_warmup);
        assert_eq!(stalled.sample.fps_actual, Some(0));
        assert_eq!(
            assess_health(&stalled.sample, &QosTargets::default())
                .host_delivery
                .state,
            Some(HealthState::Critical)
        );
    }

    #[test]
    fn a_still_damage_driven_desktop_is_not_a_delivery_fault() {
        let mut tracker = HostWindowTracker::default();
        let totals = |sent: u64, offered: u64| HostCounterTotals {
            frames_sent: sent,
            frames_offered: Some(offered),
            ..HostCounterTotals::default()
        };
        let _ = tracker.observe(0, 60, totals(10, 10), 2_000);
        // Past the warm-up: two frames offered, two sent.
        let still = tracker.observe(20_000, 60, totals(12, 12), 2_000);
        assert_eq!(still.sample.fps_target, Some(60));
        assert_eq!(still.sample.fps_content, Some(0));
        assert_eq!(fps_expected(&still.sample), Some(0));
        assert_eq!(
            assess_health(&still.sample, &QosTargets::default())
                .host_delivery
                .state,
            Some(HealthState::Ok)
        );
        // The desktop offered 60 fps and the host sent 10: a real shortfall.
        let behind = tracker.observe(21_000, 60, totals(22, 72), 2_000);
        assert_eq!(fps_expected(&behind.sample), Some(60));
        assert_eq!(
            assess_health(&behind.sample, &QosTargets::default())
                .host_delivery
                .state,
            Some(HealthState::Critical)
        );
    }

    fn client_sample(rtt_ms: u32) -> QosSample {
        QosSample {
            frames_decoded: Some(100),
            frames_presented: Some(100),
            rtt_ms: Some(rtt_ms),
            ..QosSample::default()
        }
    }

    #[test]
    fn missing_metrics_are_unavailable_not_healthy() {
        assert_eq!(
            assess_health(&QosSample::default(), &QosTargets::default()),
            HealthAssessment::default()
        );
    }

    #[test]
    fn host_client_and_overall_use_worst_available_state() {
        let sample = QosSample {
            fps_actual: Some(59),
            fps_target: Some(60),
            frames_sent: Some(1_000),
            frames_dropped: Some(0),
            frames_decoded: Some(100),
            frames_presented: Some(100),
            rtt_ms: Some(151),
            ..QosSample::default()
        };
        let assessment = assess_health(&sample, &QosTargets::default());
        assert_eq!(assessment.host_delivery.state, Some(HealthState::Ok));
        assert_eq!(
            assessment.client_experience.state,
            Some(HealthState::Critical)
        );
        assert_eq!(assessment.overall, Some(HealthState::Critical));
    }

    #[test]
    fn thresholds_cover_fps_loss_latency_and_heartbeats() {
        let targets = QosTargets::default();
        let cases = [
            (client_sample(60), HealthState::Ok),
            (client_sample(61), HealthState::Degraded),
            (client_sample(151), HealthState::Critical),
            (
                QosSample {
                    frames_sent: Some(950),
                    frames_dropped: Some(50),
                    ..QosSample::default()
                },
                HealthState::Degraded,
            ),
            (
                QosSample {
                    frames_decoded: Some(1),
                    frames_presented: Some(1),
                    heartbeat_misses: Some(3),
                    ..QosSample::default()
                },
                HealthState::Critical,
            ),
        ];
        for (sample, expected) in cases {
            assert_eq!(assess_health(&sample, &targets).overall, Some(expected));
        }
    }

    #[test]
    fn fps_warmup_suppresses_startup_ramp_degradation() {
        let sample = QosSample {
            fps_actual: Some(2),
            fps_target: Some(30),
            fps_warmup: true,
            frames_sent: Some(4),
            frames_dropped: Some(0),
            ..QosSample::default()
        };
        let assessment = assess_health(&sample, &QosTargets::default());
        assert_eq!(assessment.host_delivery.state, Some(HealthState::Ok));
        assert_eq!(
            assessment.host_delivery.dominant_cause,
            Some(HealthCause::Loss)
        );
    }

    #[test]
    fn real_fps_drop_after_warmup_still_goes_critical() {
        let sample = QosSample {
            fps_actual: Some(2),
            fps_target: Some(30),
            frames_sent: Some(4),
            frames_dropped: Some(0),
            ..QosSample::default()
        };
        let assessment = assess_health(&sample, &QosTargets::default());
        assert_eq!(
            assessment.host_delivery.dominant_cause,
            Some(HealthCause::Fps)
        );
        assert_eq!(assessment.host_delivery.state, Some(HealthState::Critical));
    }

    fn host_sample(actual: u32, target: u32, content: Option<u32>) -> QosSample {
        QosSample {
            fps_actual: Some(actual),
            fps_target: Some(target),
            fps_content: content,
            frames_sent: Some(u64::from(actual) * 2),
            frames_dropped: Some(0),
            ..QosSample::default()
        }
    }

    fn host_state(sample: &QosSample) -> (Option<HealthState>, Option<HealthCause>) {
        let side = assess_health(sample, &QosTargets::default()).host_delivery;
        (side.state, side.dominant_cause)
    }

    #[test]
    fn an_idle_desktop_that_sent_every_change_is_healthy() {
        // The reported session: a still macOS desktop, 8 fps of keepalives
        // and cursor frames against a target of 30, nothing dropped.
        assert_eq!(
            host_state(&host_sample(8, 30, Some(8))),
            (Some(HealthState::Ok), Some(HealthCause::Fps))
        );
        // Nothing changed at all: only the once-a-second keepalive went out.
        assert_eq!(
            host_state(&host_sample(1, 30, Some(0))).0,
            Some(HealthState::Ok)
        );
        // Not even a keepalive: a stall, however still the desktop.
        assert_eq!(
            host_state(&host_sample(0, 30, Some(0))),
            (Some(HealthState::Critical), Some(HealthCause::Fps))
        );
        // One keepalive in a two-second window floors to a rate of zero; it
        // is still a keepalive, not silence (seen live on an Xorg Pier).
        let one_keepalive = QosSample {
            frames_sent: Some(1),
            ..host_sample(0, 30, Some(0))
        };
        assert_eq!(host_state(&one_keepalive).0, Some(HealthState::Ok));
        // Without content evidence the same rate is still a shortfall.
        assert_eq!(
            host_state(&host_sample(8, 30, None)),
            (Some(HealthState::Critical), Some(HealthCause::Fps))
        );
    }

    #[test]
    fn a_small_low_motion_shortfall_is_degraded_never_critical() {
        let targets = QosTargets::default();
        // Seen live (#463): 3 sent of 5 changed frames, critical at a
        // threshold of 4. Two frames short is counting noise (#500); three
        // short is uneven, not broken.
        let three_of_five = host_sample(3, 30, Some(5));
        assert_eq!(
            host_state(&three_of_five),
            (Some(HealthState::Ok), Some(HealthCause::Fps))
        );
        let two_of_five = host_sample(2, 30, Some(5));
        assert_eq!(
            host_state(&two_of_five),
            (Some(HealthState::Degraded), Some(HealthCause::Fps))
        );
        assert_eq!(
            fps_threshold(&two_of_five, &targets, HealthState::Critical),
            Some(1)
        );
        // Moving content that loses five frames a second or more still is.
        assert_eq!(
            host_state(&host_sample(15, 30, Some(30))).0,
            Some(HealthState::Critical)
        );
        let threshold = fps_threshold(
            &host_sample(15, 30, Some(30)),
            &targets,
            HealthState::Critical,
        );
        assert_eq!(threshold, Some(21));
        // A window that sends nothing is a stall whatever the content.
        assert_eq!(
            host_state(&host_sample(0, 30, Some(4))).0,
            Some(HealthState::Critical)
        );
        assert_eq!(
            fps_threshold(
                &host_sample(0, 30, Some(4)),
                &targets,
                HealthState::Critical
            ),
            Some(21)
        );
    }

    #[test]
    fn a_stalled_monitor_beside_one_sending_keepalives_is_critical() {
        let targets = QosTargets::default();
        // Review of #472: one monitor at 0 of 4 to 10 changed frames, the
        // other on its keepalive. The totals read ok or degraded; the
        // stalled monitor makes the window critical, as a silent single
        // monitor is.
        for content in 4..=10 {
            let pair = QosSample {
                fps_streams: Some(2),
                fps_stalled_streams: Some(1),
                ..host_sample(1, 60, Some(content))
            };
            assert_eq!(
                host_state(&pair),
                (Some(HealthState::Critical), Some(HealthCause::Fps)),
                "0 of {content} beside a keepalive"
            );
            // Reported as the stalled monitor's rate against the one frame
            // that would have passed (#500), never the pair's total.
            assert_eq!(fps_rule(&pair), Some(FpsRule::StalledStream));
            let threshold = fps_threshold(&pair, &targets, HealthState::Critical).expect("judged");
            assert_eq!((fps_value(&pair), threshold), (0, 1));
            let unstalled = QosSample {
                fps_stalled_streams: Some(0),
                ..pair
            };
            assert_ne!(host_state(&unstalled).0, Some(HealthState::Critical));
        }
        // During the warm-up a stall is not judged either.
        let warming = QosSample {
            fps_streams: Some(2),
            fps_stalled_streams: Some(1),
            fps_warmup: true,
            ..host_sample(1, 60, Some(6))
        };
        assert_ne!(host_state(&warming).0, Some(HealthState::Critical));
    }

    /// #500: `HEALTH_DEGRADED fps value 27 threshold 28` about forty times an
    /// hour on a still two-monitor Grading desktop: two frames a second short
    /// per stream, the counting noise of Keel-gated streams.
    #[test]
    fn counting_noise_is_not_degradation_and_real_shortfalls_still_are() {
        let two = |actual, content| QosSample {
            fps_streams: Some(2),
            ..host_sample(actual, 60, Some(content))
        };
        assert_eq!(host_state(&two(27, 31)).0, Some(HealthState::Ok));
        assert_eq!(host_state(&two(25, 31)).0, Some(HealthState::Degraded));
        // One stream: film-rate judder and a 60 fps shortfall keep their
        // thresholds (90 %, three and six frames short).
        assert_eq!(
            host_state(&host_sample(21, 24, Some(24))).0,
            Some(HealthState::Degraded)
        );
        assert_eq!(
            host_state(&host_sample(22, 24, Some(24))).0,
            Some(HealthState::Ok)
        );
        assert_eq!(
            host_state(&host_sample(53, 60, Some(60))).0,
            Some(HealthState::Degraded)
        );
        assert_eq!(
            host_state(&host_sample(26, 30, None)).0,
            Some(HealthState::Degraded)
        );
        assert_eq!(fps_rule(&host_sample(26, 30, None)), Some(FpsRule::Target));
        assert_eq!(
            fps_rule(&host_sample(8, 30, Some(10))),
            Some(FpsRule::Content)
        );
        assert_eq!(
            fps_rule(&host_sample(0, 30, Some(10))),
            Some(FpsRule::Silent)
        );
    }

    #[test]
    fn a_two_monitor_session_is_judged_per_stream() {
        let streams = |actual, content| QosSample {
            fps_streams: Some(2),
            ..host_sample(actual, 60, Some(content))
        };
        // Seen live (#463) on two 30 fps monitors: 3 of 5 and 13 of 20
        // changed frames raised `HEALTH_CRITICAL` on a mostly still desktop.
        assert_eq!(host_state(&streams(3, 5)).0, Some(HealthState::Ok));
        assert_eq!(host_state(&streams(13, 20)).0, Some(HealthState::Degraded));
        // Two still monitors each send their keepalive and a caret.
        assert_eq!(host_state(&streams(2, 4)).0, Some(HealthState::Ok));
        // Half the moving content lost on both monitors is still critical.
        assert_eq!(host_state(&streams(11, 22)).0, Some(HealthState::Critical));
        assert_eq!(host_state(&streams(24, 40)).0, Some(HealthState::Critical));
        // The thresholds reported are the ones applied.
        let targets = QosTargets::default();
        for actual in 0..40 {
            for content in [5, 20, 22, 40, 60] {
                let sample = streams(actual, content);
                let state = host_state(&sample).0;
                for judged in [HealthState::Degraded, HealthState::Critical] {
                    let threshold =
                        fps_threshold(&sample, &targets, judged).expect("frame rate is judged");
                    assert_eq!(
                        state.is_some_and(|state| state >= judged),
                        actual < threshold,
                        "{actual} of {content} judged {judged:?} against {threshold}"
                    );
                }
            }
        }
    }

    #[test]
    fn one_changed_frame_a_second_is_healthy_across_window_edges() {
        assert_eq!(
            host_state(&host_sample(1, 60, Some(1))).0,
            Some(HealthState::Ok)
        );
        // One frame was captured before the window closed and sent after it.
        assert_eq!(
            host_state(&host_sample(1, 60, Some(2))).0,
            Some(HealthState::Ok)
        );
        // Keepalives on top of the changes are never a shortfall.
        assert_eq!(
            host_state(&host_sample(3, 60, Some(1))).0,
            Some(HealthState::Ok)
        );
    }

    #[test]
    fn content_changing_faster_than_it_is_sent_is_still_flagged() {
        // Sixty changes a second, fifteen sent: an encoder or network backlog.
        assert_eq!(
            host_state(&host_sample(15, 60, Some(60))),
            (Some(HealthState::Critical), Some(HealthCause::Fps))
        );
        // The content rate never raises the bar above the target.
        assert_eq!(
            host_state(&host_sample(15, 30, Some(60))),
            (Some(HealthState::Critical), Some(HealthCause::Fps))
        );
        assert_eq!(
            host_state(&host_sample(50, 60, Some(60))),
            (Some(HealthState::Degraded), Some(HealthCause::Fps))
        );
        // A partly busy desktop is judged against what changed.
        assert_eq!(
            host_state(&host_sample(10, 60, Some(20))),
            (Some(HealthState::Critical), Some(HealthCause::Fps))
        );
        let sample = host_sample(10, 60, Some(20));
        let targets = QosTargets::default();
        assert_eq!(fps_expected(&sample), Some(20));
        assert_eq!(
            fps_threshold(&sample, &targets, HealthState::Critical),
            Some(14)
        );
        assert_eq!(
            fps_threshold(&sample, &targets, HealthState::Degraded),
            Some(18)
        );
    }

    /// Seen live: `HEALTH_CRITICAL fps value 5 threshold 5`, because the
    /// threshold rounded 5.6 down.
    #[test]
    fn a_failing_frame_rate_is_reported_below_its_threshold() {
        let targets = QosTargets::default();
        let critical = host_sample(11, 30, Some(18));
        assert_eq!(fps_expected(&critical), Some(18));
        assert_eq!(
            host_state(&critical),
            (Some(HealthState::Critical), Some(HealthCause::Fps))
        );
        assert_eq!(
            fps_threshold(&critical, &targets, HealthState::Critical),
            Some(13)
        );
        let degraded = host_sample(12, 30, Some(15));
        assert_eq!(
            host_state(&degraded),
            (Some(HealthState::Degraded), Some(HealthCause::Fps))
        );
        assert_eq!(
            fps_threshold(&degraded, &targets, HealthState::Degraded),
            Some(13)
        );
    }

    #[test]
    fn the_fps_threshold_is_the_lowest_rate_that_passes() {
        let targets = QosTargets::default();
        for expected in 1..=120 {
            for state in [HealthState::Degraded, HealthState::Critical] {
                let threshold = fps_threshold(
                    &host_sample(expected, expected, Some(expected)),
                    &targets,
                    state,
                )
                .expect("a judged rate has a threshold");
                for actual in 0..=expected {
                    let judged = host_state(&host_sample(actual, expected, Some(expected)))
                        .0
                        .expect("frame rate is judged");
                    assert_eq!(
                        judged >= state,
                        actual < threshold,
                        "{actual} of {expected} fps judged {judged:?}, {state:?} threshold {threshold}"
                    );
                }
            }
        }
    }

    #[test]
    fn drops_on_an_idle_desktop_are_still_flagged() {
        let sample = QosSample {
            frames_sent: Some(9),
            frames_dropped: Some(1),
            ..host_sample(5, 30, Some(5))
        };
        assert_eq!(
            host_state(&sample),
            (Some(HealthState::Critical), Some(HealthCause::Loss))
        );
        let sample = QosSample {
            frames_sent: Some(1_990),
            frames_dropped: Some(10),
            ..host_sample(1, 60, Some(0))
        };
        assert_eq!(
            host_state(&sample),
            (Some(HealthState::Degraded), Some(HealthCause::Loss))
        );
    }

    #[test]
    fn the_client_judges_presentation_against_what_it_received() {
        let client = |presented: u32, received: u32| QosSample {
            fps_actual: Some(presented),
            fps_target: Some(60),
            fps_content: Some(received),
            frames_decoded: Some(u64::from(received) * 5),
            frames_presented: Some(u64::from(presented) * 5),
            ..QosSample::default()
        };
        let state = |sample: &QosSample| {
            assess_health(sample, &QosTargets::default())
                .client_experience
                .state
        };
        assert_eq!(state(&client(3, 3)), Some(HealthState::Ok));
        assert_eq!(state(&client(30, 60)), Some(HealthState::Critical));
    }

    #[test]
    fn presentation_accounting_lag_is_not_unpresented() {
        let sample = |decoded: u64, presented: u64| QosSample {
            frames_decoded: Some(decoded),
            frames_presented: Some(presented),
            ..QosSample::default()
        };
        let state = |sample: &QosSample| {
            assess_health(sample, &QosTargets::default())
                .client_experience
                .state
        };
        // Sixty frames, fifty-nine on screen and one about to be.
        assert_eq!(unpresented_basis_points(&sample(60, 59)), Some(0));
        assert_eq!(state(&sample(60, 59)), Some(HealthState::Ok));
        // Ten of forty lost is a real presentation problem.
        assert_eq!(unpresented_basis_points(&sample(40, 30)), Some(2_000));
        assert_eq!(state(&sample(40, 30)), Some(HealthState::Critical));
        // A still desktop's five keepalives, three accounted on screen by the
        // window's end (the live case): accounting lag, not supersession.
        assert_eq!(unpresented_basis_points(&sample(5, 3)), Some(0));
        assert_eq!(state(&sample(5, 3)), Some(HealthState::Ok));
        assert_eq!(unpresented_basis_points(&sample(0, 0)), None);
        assert_eq!(unpresented_basis_points(&sample(0, 2)), Some(0));
    }

    /// A Deck's five-second window: `decoded` frames arrived at `content`
    /// frames a second, `presented` reached the glass with a timestamp and
    /// `superseded` were dropped for newer ones before they reached the
    /// compositor (a newest-wins pacer, a replaced worker slot).
    fn deck_window(decoded: u64, presented: u64, superseded: u64, content: u32) -> QosSample {
        QosSample {
            fps_actual: Some(u32::try_from(presented.div_ceil(5)).unwrap()),
            fps_target: Some(60),
            fps_content: Some(content),
            frames_decoded: Some(decoded),
            frames_presented: Some(presented),
            frames_superseded: Some(superseded),
            frames_submitted_untimed: Some(0),
            rtt_ms: Some(10),
            ..QosSample::default()
        }
    }

    /// As [`deck_window`], but the `untimed` superseded frames reached the
    /// compositor and came back without a presentation time.
    fn untimed_window(decoded: u64, presented: u64, untimed: u64, content: u32) -> QosSample {
        QosSample {
            frames_submitted_untimed: Some(untimed),
            ..deck_window(decoded, presented, untimed, content)
        }
    }

    fn client_state(sample: &QosSample) -> (Option<HealthState>, Option<HealthCause>) {
        let side = assess_health(sample, &QosTargets::default()).client_experience;
        (side.state, side.dominant_cause)
    }

    #[test]
    fn an_idle_desktop_sending_keepalives_is_healthy() {
        // The live macOS Deck on a still Wayland desktop: five keepalives,
        // none with a presentation time (the picture did not change).
        // Before: "silent", judged against 60 fps, `fps 0 < 42` critical.
        let none_timestamped = untimed_window(5, 0, 5, 1);
        assert_eq!(fps_expected(&none_timestamped), Some(1));
        assert_eq!(client_state(&none_timestamped).0, Some(HealthState::Ok));
        // The live Windows-host case: eleven frames at two a second (a caret,
        // keepalives), eight timestamped. Before: 1,818 "unpresented".
        let caret = deck_window(11, 8, 0, 2);
        assert_eq!(unpresented_basis_points(&caret), Some(0));
        assert_eq!(client_state(&caret).0, Some(HealthState::Ok));
        // Two a second, none timestamped: a rate of 0 against 2.
        assert_eq!(
            client_state(&untimed_window(10, 0, 10, 2)).0,
            Some(HealthState::Ok)
        );
        // The Pier's view of the same Deck: integer rates over five seconds.
        let pier_view = QosSample {
            fps_actual: Some(0),
            ..untimed_window(9, 2, 7, 1)
        };
        assert_eq!(client_state(&pier_view).0, Some(HealthState::Ok));
        // A host whose capture proved two changed frames a second and sent
        // one in a two-second window.
        assert_eq!(
            host_state(&QosSample {
                frames_sent: Some(1),
                ..host_sample(0, 60, Some(2))
            }),
            (Some(HealthState::Ok), Some(HealthCause::Fps))
        );
    }

    #[test]
    fn motion_at_the_full_rate_is_healthy() {
        // Sixty frames a second, every one on the glass bar the two in
        // flight at the window's end.
        assert_eq!(
            client_state(&deck_window(300, 298, 0, 60)).0,
            Some(HealthState::Ok)
        );
        // A newest-wins presenter keeping up with bunched arrivals on a
        // 120 Hz display: frames replaced by newer ones are not lost.
        let bunched = deck_window(300, 292, 8, 60);
        assert_eq!(unpresented_basis_points(&bunched), Some(0));
        assert_eq!(client_state(&bunched).0, Some(HealthState::Ok));
        // The same at 120 frames a second on a 120 Hz display.
        let bunched_120 = QosSample {
            fps_target: Some(120),
            ..deck_window(600, 585, 15, 120)
        };
        assert_eq!(unpresented_basis_points(&bunched_120), Some(0));
        assert_eq!(client_state(&bunched_120).0, Some(HealthState::Ok));
        // Moving content the compositor showed later drawables of: the
        // untimestamped ones are handled, however many.
        assert_eq!(
            unpresented_basis_points(&untimed_window(300, 280, 20, 60)),
            Some(0)
        );
        assert_eq!(
            host_state(&QosSample {
                frames_sent: Some(120),
                ..host_sample(60, 60, Some(60))
            }),
            (Some(HealthState::Ok), Some(HealthCause::Fps))
        );
    }

    #[test]
    fn real_drops_and_stalls_are_still_flagged() {
        // Motion, one decoded frame in fifteen never shown and nothing newer
        // in its place: lost in the presentation path.
        assert_eq!(
            client_state(&deck_window(300, 280, 0, 60)),
            (Some(HealthState::Critical), Some(HealthCause::Loss))
        );
        // A few percent lost: degraded.
        assert_eq!(
            client_state(&deck_window(300, 290, 0, 60)),
            (Some(HealthState::Degraded), Some(HealthCause::Loss))
        );
        // Motion the presenter hands on but the glass shows a third of:
        // superseded frames are not lost, and the frame rate says it.
        assert_eq!(
            client_state(&deck_window(300, 100, 200, 60)),
            (Some(HealthState::Critical), Some(HealthCause::Fps))
        );
        // A compositor that showed four in five of the drawables it got:
        // degraded, by the frame rate.
        assert_eq!(
            client_state(&untimed_window(300, 240, 60, 60)),
            (Some(HealthState::Degraded), Some(HealthCause::Fps))
        );
        // A newest-wins pacer shedding a steady 9 % of moving content: the
        // frame rate passes, the loss is critical, as it was before
        // supersession was counted.
        let shedding = deck_window(300, 273, 27, 60);
        assert_eq!(unpresented_basis_points(&shedding), Some(533));
        assert_eq!(
            client_state(&shedding),
            (Some(HealthState::Critical), Some(HealthCause::Loss))
        );
        // A fifth shed that way is lost, not a frame-rate shortfall.
        assert_eq!(
            client_state(&deck_window(300, 240, 60, 60)),
            (Some(HealthState::Critical), Some(HealthCause::Loss))
        );
        // A presenter that handles nothing while frames arrive is silent,
        // judged against the target even on a still desktop.
        let dead = deck_window(5, 0, 0, 1);
        assert_eq!(fps_expected(&dead), Some(60));
        assert_eq!(
            client_state(&dead),
            (Some(HealthState::Critical), Some(HealthCause::Fps))
        );
        // A dead presenter whose worker slot and pacer keep replacing the
        // keepalives: superseded, but nothing reached the compositor.
        let wedged = deck_window(5, 0, 5, 1);
        assert_eq!(fps_expected(&wedged), Some(60));
        assert_eq!(
            client_state(&wedged),
            (Some(HealthState::Critical), Some(HealthCause::Fps))
        );
        // A client that does not report superseded frames: its keepalives
        // decoded is not silence, nothing decoded still is.
        let legacy = |decoded| QosSample {
            frames_superseded: None,
            frames_submitted_untimed: None,
            ..deck_window(decoded, 0, 0, 1)
        };
        assert_eq!(client_state(&legacy(5)).0, Some(HealthState::Ok));
        assert_eq!(
            client_state(&QosSample {
                fps_content: Some(0),
                ..legacy(0)
            }),
            (Some(HealthState::Critical), Some(HealthCause::Fps))
        );
        // Nothing sent at all from a host is a stall, whatever the content.
        assert_eq!(
            host_state(&QosSample {
                frames_sent: Some(0),
                ..host_sample(0, 60, Some(0))
            }),
            (Some(HealthState::Critical), Some(HealthCause::Fps))
        );
    }

    #[test]
    fn tracker_requires_two_consecutive_windows_and_does_not_flap() {
        let targets = QosTargets::default();
        let mut tracker = HealthTracker::default();
        let ok = assess_health(&client_sample(20), &targets);
        let degraded = assess_health(&client_sample(100), &targets);
        assert_eq!(tracker.update(1, &ok), Ok(None));
        assert_eq!(
            tracker.update(2, &ok),
            Ok(Some(HealthTransition {
                previous: None,
                current: HealthState::Ok,
                timestamp_ms: 2,
            }))
        );
        assert_eq!(tracker.update(3, &degraded), Ok(None));
        assert_eq!(tracker.update(4, &ok), Ok(None));
        assert_eq!(tracker.update(5, &degraded), Ok(None));
        assert_eq!(
            tracker.update(6, &degraded),
            Ok(Some(HealthTransition {
                previous: Some(HealthState::Ok),
                current: HealthState::Degraded,
                timestamp_ms: 6,
            }))
        );
    }

    #[test]
    fn missing_data_resets_pending_and_clock_must_be_monotonic() {
        let targets = QosTargets::default();
        let mut tracker = HealthTracker::default();
        let critical = assess_health(&client_sample(200), &targets);
        assert_eq!(tracker.update(10, &critical), Ok(None));
        assert_eq!(tracker.update(11, &HealthAssessment::default()), Ok(None));
        assert_eq!(tracker.update(12, &critical), Ok(None));
        assert_eq!(
            tracker.update(11, &critical),
            Err(HealthTrackerError::ClockMovedBackwards)
        );
    }

    #[test]
    fn qos_targets_deserialize_with_defaults_and_validate() {
        let targets: QosTargets =
            serde_json::from_str(r#"{"rtt_degraded_ms":80,"rtt_critical_ms":200}"#)
                .expect("valid partial targets");
        assert_eq!(targets.rtt_degraded_ms(), 80);
        assert_eq!(targets.fps_degraded_percent(), 90);
        assert!(
            serde_json::from_str::<QosTargets>(r#"{"rtt_degraded_ms":200,"rtt_critical_ms":100}"#)
                .is_err()
        );
    }
}
