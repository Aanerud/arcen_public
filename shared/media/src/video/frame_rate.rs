// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The frame rate a session is served at, and why.
//!
//! Auto and Speed follow the Deck display's refresh: a 60 Hz display gets
//! 60 fps, a 120 Hz one 120, capped only by what the host proves (the
//! encoder's limits, the capture source, an administrator's `video.fps`) and
//! lowered at run time when the host cannot hold it
//! ([`HostRateGovernor`]) or the link cannot carry it (the rate
//! controller's Detail shedding). Grading and HDR keep their fixed fidelity
//! rate.
//!
//! A Pier sends a frame only when its content changed (Keel's damage gate,
//! with a keepalive at least once a second), so a rate below the session's is
//! the expected state of a still or slowly changing desktop, and an uneven
//! capture cadence (Windows.Graphics.Capture delivers in bursts) reads as a
//! few frames short in any one second. Neither is the host failing: the
//! governor lowers the rate only on proof that the encode loop itself is the
//! bottleneck ([`EncoderLoad`]), never on frame counts alone.
//!
//! Every Pier resolves the rate here, so the same Deck on the same display
//! gets the same answer from every host, and the answer carries its reason
//! ([`FrameRateBasis`]) into READY, the hello and the stream-start record.
//!
//! A Deck keeps sending the preset's legacy rate (`PipelineContract::max_fps`:
//! 30 for Auto, 60 for Speed) in `QualitySettings.max_fps`, so a Pier that
//! predates display-following serves exactly what it did. A current Pier
//! reads a follow-display preset's request as a ceiling only when it is
//! below that legacy rate: an explicit "less, please" (a metered link, a
//! command-line `--max-fps`).

use super::{PipelineId, pipeline_contract};

/// The rate assumed for a Deck that named no display refresh.
pub const DISPLAY_REFRESH_FALLBACK_HZ: u32 = 60;

/// The highest session rate any contract serves (the wire's own bound on
/// `QualitySettings.max_fps`).
pub const MAX_SESSION_FPS: u32 = 240;

/// The most a copying capture route without a rate measurement serves a
/// follow-display contract at: the rate Auto was always served at there.
/// Above it, the host's own qualification must prove the route
/// (`capture_admission`'s `copy_path_not_rate_qualified`).
pub const UNQUALIFIED_COPY_FPS: u32 = 30;

/// How a pipeline contract chooses its frame rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameRatePolicy {
    /// The Deck display's refresh, raised to `floor_fps` and lowered to
    /// `ceiling_fps`.
    FollowDisplay { floor_fps: u32, ceiling_fps: u32 },
    /// A fixed rate (the fidelity contracts and the software fallback).
    Fixed { fps: u32 },
}

impl FrameRatePolicy {
    /// The highest rate this policy ever serves.
    #[must_use]
    pub const fn ceiling_fps(self) -> u32 {
        match self {
            Self::FollowDisplay { ceiling_fps, .. } => ceiling_fps,
            Self::Fixed { fps } => fps,
        }
    }

    /// The lowest rate this policy serves before an explicit request, a host
    /// limit or the link lowers it.
    #[must_use]
    pub const fn floor_fps(self) -> u32 {
        match self {
            Self::FollowDisplay { floor_fps, .. } => floor_fps,
            Self::Fixed { fps } => fps,
        }
    }

    /// Whether the rate follows the Deck display.
    #[must_use]
    pub const fn follows_display(self) -> bool {
        matches!(self, Self::FollowDisplay { .. })
    }
}

/// What decided a session's frame rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameRateBasis {
    /// The Deck display's refresh.
    Display,
    /// The Deck named no refresh; [`DISPLAY_REFRESH_FALLBACK_HZ`] assumed.
    DisplayUnknown,
    /// Speed's motion floor raised a slower display's rate.
    MotionFloor,
    /// The contract's own rate (fixed) or ceiling.
    Contract,
    /// The Deck asked for less than the contract.
    Request,
    /// The administrator's `video.fps`.
    Administrator,
    /// The encoder backend's limit at this size.
    Encoder,
    /// What the capture source proves it delivers (a refresh it can be
    /// created at, a qualification measurement).
    CaptureSource,
    /// The host encoded below the rate while the source delivered it
    /// ([`HostRateGovernor`]).
    HostShortfall,
}

impl FrameRateBasis {
    /// Every basis, in a stable order.
    pub const ALL: &'static [Self] = &[
        Self::Display,
        Self::DisplayUnknown,
        Self::MotionFloor,
        Self::Contract,
        Self::Request,
        Self::Administrator,
        Self::Encoder,
        Self::CaptureSource,
        Self::HostShortfall,
    ];

    /// Stable log and wire token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Display => "display",
            Self::DisplayUnknown => "display_unknown",
            Self::MotionFloor => "motion_floor",
            Self::Contract => "contract",
            Self::Request => "request",
            Self::Administrator => "administrator",
            Self::Encoder => "encoder",
            Self::CaptureSource => "capture_source",
            Self::HostShortfall => "host_shortfall",
        }
    }

    /// Parses a stable token.
    #[must_use]
    pub fn from_token(value: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|basis| basis.token() == value)
    }

    /// Whether a host limit (not the display, the contract or the Deck)
    /// holds the rate down.
    #[must_use]
    pub const fn is_host_limit(self) -> bool {
        matches!(
            self,
            Self::Administrator | Self::Encoder | Self::CaptureSource | Self::HostShortfall
        )
    }

    /// A short phrase for a Deck's statistics ("limited by …").
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::Display => "your display's refresh",
            Self::DisplayUnknown => "an assumed 60 Hz display",
            Self::MotionFloor => "Speed's 60 fps floor",
            Self::Contract => "the preset",
            Self::Request => "this Deck's request",
            Self::Administrator => "the host administrator's limit",
            Self::Encoder => "the host's encoder",
            Self::CaptureSource => "the host's capture",
            Self::HostShortfall => "the host keeping up",
        }
    }
}

/// A session's frame rate with its reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionFrameRate {
    /// Frames per second the session is served at.
    pub fps: u32,
    /// The Deck display's refresh the rate followed, when the Deck named one.
    pub display_refresh_hz: Option<u32>,
    /// What decided `fps`.
    pub basis: FrameRateBasis,
}

impl SessionFrameRate {
    /// The rate at most `cap` (never below one), naming `basis` when `cap`
    /// lowers it.
    #[must_use]
    pub fn narrow(self, cap: u32, basis: FrameRateBasis) -> Self {
        let cap = cap.max(1);
        if cap < self.fps {
            Self {
                fps: cap,
                basis,
                ..self
            }
        } else {
            self
        }
    }

    /// The rate a hello states (`ServerHelloMsg::stream_rate`).
    #[must_use]
    pub fn wire(self) -> arcen_protocol::messages::StreamRateMsg {
        arcen_protocol::messages::StreamRateMsg {
            fps: self.fps,
            display_refresh_hz: self.display_refresh_hz,
            basis: self.basis.token().to_owned(),
            follows_display_moves: false,
        }
    }

    /// Whether the session runs below the Deck display's refresh.
    #[must_use]
    pub fn below_display(&self) -> bool {
        self.display_refresh_hz
            .is_some_and(|refresh| self.fps < refresh)
    }
}

/// The inputs of [`resolve_session_frame_rate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRateRequest {
    /// The named pipeline the Deck asked for; `None` for exact/custom axes.
    pub pipeline: Option<PipelineId>,
    /// The Deck's `QualitySettings.max_fps`.
    pub requested_fps: u32,
    /// The served Deck display's refresh (`AuthResponse::display_refresh_hz`).
    pub display_refresh_hz: Option<u32>,
    /// The administrator's `video.fps`, when one is configured.
    pub administrator_max_fps: Option<u32>,
}

/// The frame rate a session starts at, before the host narrows it to what
/// its encoder and capture prove ([`SessionFrameRate::narrow`]).
#[must_use]
pub fn resolve_session_frame_rate(request: FrameRateRequest) -> SessionFrameRate {
    let requested = request.requested_fps.clamp(1, MAX_SESSION_FPS);
    let display = request
        .display_refresh_hz
        .filter(|refresh| *refresh > 0)
        .map(|refresh| refresh.min(MAX_SESSION_FPS));
    let contract = request.pipeline.map(pipeline_contract);
    let resolved = match contract {
        Some(contract) => match contract.frame_rate {
            FrameRatePolicy::FollowDisplay {
                floor_fps,
                ceiling_fps,
            } => {
                let (fps, basis) = display.map_or(
                    (DISPLAY_REFRESH_FALLBACK_HZ, FrameRateBasis::DisplayUnknown),
                    |refresh| (refresh, FrameRateBasis::Display),
                );
                let (fps, basis) = if fps < floor_fps {
                    (floor_fps, FrameRateBasis::MotionFloor)
                } else {
                    (fps, basis)
                };
                let followed = SessionFrameRate {
                    fps,
                    display_refresh_hz: display,
                    basis,
                }
                .narrow(ceiling_fps, FrameRateBasis::Contract);
                if requested < contract.max_fps {
                    followed.narrow(requested, FrameRateBasis::Request)
                } else {
                    followed
                }
            }
            FrameRatePolicy::Fixed { fps } => SessionFrameRate {
                fps,
                display_refresh_hz: display,
                basis: FrameRateBasis::Contract,
            }
            .narrow(requested, FrameRateBasis::Request),
        },
        None => SessionFrameRate {
            fps: requested,
            display_refresh_hz: display,
            basis: FrameRateBasis::Request,
        },
    };
    match request.administrator_max_fps {
        Some(ceiling) => resolved.narrow(ceiling, FrameRateBasis::Administrator),
        None => resolved,
    }
}

/// The rate one monitor of a multi-monitor session is served at.
///
/// `session` is the session's rate, resolved for its fastest Deck display
/// (`AuthResponse::display_refresh_hz`) and narrowed by the host's own
/// limits. A follow-display contract lowers it to the monitor's own Deck
/// display, `monitor_refresh_hz` (`AuthResponse::monitor_display_refresh_hz`,
/// raised to the contract's floor), so every monitor gets its own display's
/// rate and a slow display never caps a fast one. Never raises the session
/// rate; a fixed contract, an exact stream and an unknown refresh keep it.
#[must_use]
pub fn monitor_frame_rate(
    session: SessionFrameRate,
    pipeline: Option<PipelineId>,
    monitor_refresh_hz: Option<u32>,
) -> SessionFrameRate {
    let Some(refresh) = monitor_refresh_hz
        .filter(|refresh| *refresh > 0)
        .map(|refresh| refresh.min(MAX_SESSION_FPS))
    else {
        return session;
    };
    let session = SessionFrameRate {
        display_refresh_hz: Some(refresh),
        ..session
    };
    match pipeline.map(|pipeline| pipeline_contract(pipeline).frame_rate) {
        Some(FrameRatePolicy::FollowDisplay { floor_fps, .. }) => {
            if refresh < floor_fps {
                session.narrow(floor_fps, FrameRateBasis::MotionFloor)
            } else {
                session.narrow(refresh, FrameRateBasis::Display)
            }
        }
        Some(FrameRatePolicy::Fixed { .. }) | None => session,
    }
}

/// The stream rate a host states once its encoder or capture admitted
/// `served_fps`: the resolved `frame_rate` lowered to it, naming `basis`
/// when that lowers it. A session without a resolved request (an exact
/// developer stream) states the served rate as the Deck's request.
#[must_use]
pub fn served_stream_rate(
    frame_rate: Option<SessionFrameRate>,
    served_fps: u32,
    basis: FrameRateBasis,
) -> SessionFrameRate {
    frame_rate.map_or(
        SessionFrameRate {
            fps: served_fps.max(1),
            display_refresh_hz: None,
            basis: FrameRateBasis::Request,
        },
        |rate| rate.narrow(served_fps, basis),
    )
}

/// Seconds a [`HostRateGovernor`] judges before it decides.
pub const GOVERNOR_WINDOWS: u32 = 5;

/// Of those, how many encoded below the rate make it step down.
pub const GOVERNOR_SHORT_WINDOWS: u32 = 3;

/// Seconds at a lowered rate before the first probe back up.
pub const GOVERNOR_FIRST_HOLD_SECS: u32 = 20;

/// The longest hold between probes after repeated failures.
pub const GOVERNOR_MAX_HOLD_SECS: u32 = 320;

/// The lowest rate the governor steps an Auto session down to.
pub const GOVERNOR_MIN_FPS: u32 = 10;

/// The lowest rate the governor steps a Software session down to: a CPU
/// encoder at a large size may hold only a few pictures a second, and an
/// even rate it holds beats an uneven one it misses.
pub const GOVERNOR_SOFTWARE_MIN_FPS: u32 = 5;

/// The share of a rate a source must deliver for a second to be judged at
/// all: below it the content, not the host, set the pace.
const HOLD_PERCENT: u32 = 95;

const fn held_floor(fps: u32) -> u32 {
    fps.saturating_mul(HOLD_PERCENT).div_ceil(100)
}

/// The share of a rate an encoder must hold for a second to count as
/// holding it, the same share at which a capture loop reads as at its
/// contract (`classify_frame_rate`): 27 of 30 is holding it.
fn encoded_floor(fps: u32) -> u32 {
    let floor = u64::from(fps).saturating_mul(super::fps_limiter::NEARLY_ALL_PERCENT);
    u32::try_from(floor.div_ceil(100)).unwrap_or(u32::MAX)
}

/// What one stats second proves about the encode loop's own work, for
/// [`HostRateGovernor::observe`]: the proof that the encoder, not the
/// content or the capture cadence, kept the rate down.
///
/// A loop is the bottleneck when it worked through nearly all of the second
/// (`busy_ms`), or, paced, reached fewer than nearly all of its deadlines
/// because it was still busy with the last one: the same 90 % at which a
/// capture loop's own verdict reads `pipeline` (`classify_frame_rate`). A
/// loop that encodes 26 of 31 delivered frames in 150 ms of work is waiting
/// for frames, however unevenly they came, and lowering its rate would only
/// lose more of them. Every Pier fills it from its own counts; one that
/// reports neither proves nothing, and its rate is never lowered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncoderLoad {
    /// Wall time the loop spent capturing, converting, uploading and
    /// encoding in the second, in milliseconds (`busy_ms`).
    pub busy_ms: Option<u32>,
    /// A paced loop's deadlines that second (`target_fps`, `ticks_due`).
    pub pacing: Option<SerialPacing>,
    /// The loop's own time budget refused work that second: a CPU canvas
    /// whose budget could not fit every wanted surface. Proof by itself.
    pub budget_bound: bool,
}

impl EncoderLoad {
    /// Whether the second proves the encode loop was the bottleneck.
    #[must_use]
    pub fn proves_busy(&self) -> bool {
        let nearly_all = super::fps_limiter::NEARLY_ALL_PERCENT;
        let busy = self
            .busy_ms
            .is_some_and(|busy| u64::from(busy) * 100 >= 1_000 * nearly_all);
        let late = self.pacing.is_some_and(|pacing| {
            pacing.target_fps > 0
                && u64::from(pacing.ticks_due) * 100 < u64::from(pacing.target_fps) * nearly_all
        });
        busy || late || self.budget_bound
    }
}

/// Why a [`HostRateGovernor`] moved the rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GovernorReason {
    /// The source delivered at the rate and the encoder, proven busy, did
    /// not keep up.
    Shortfall {
        /// Lowest encoded rate among the short seconds.
        encoded_fps: u32,
        /// Delivered rate in that second.
        source_fps: u32,
        /// The loop's working time in that second, where it reports it.
        busy_ms: Option<u32>,
    },
    /// The lowered rate held long enough to try the next one up.
    Probe,
}

impl GovernorReason {
    /// The encoded and delivered counts a shortfall was judged on.
    #[must_use]
    pub const fn counts(self) -> Option<(u32, u32)> {
        match self {
            Self::Shortfall {
                encoded_fps,
                source_fps,
                ..
            } => Some((encoded_fps, source_fps)),
            Self::Probe => None,
        }
    }

    /// The encode loop's working time in the second a shortfall was judged
    /// on, where the loop reports it.
    #[must_use]
    pub const fn busy_ms(self) -> Option<u32> {
        match self {
            Self::Shortfall { busy_ms, .. } => busy_ms,
            Self::Probe => None,
        }
    }

    /// Stable log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Shortfall { .. } => "host_shortfall",
            Self::Probe => "probe",
        }
    }
}

/// A rate change the governor asks the encoder for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GovernorStep {
    pub fps: u32,
    pub previous_fps: u32,
    pub reason: GovernorReason,
}

/// One stats second of a serial capture loop's pacing: a loop that looks at
/// the screen only between its own encodes (Xorg `XShm`, software H.264), so
/// the frames it captured cannot tell a slow encoder from a still screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SerialPacing {
    /// The rate the loop paced to.
    pub target_fps: u32,
    /// Deadlines the loop reached (`ticks_due`); a late loop skips the rest.
    pub ticks_due: u32,
    /// Of those, deadlines that found new content (`fresh_frames`).
    pub fresh_frames: u32,
}

/// What one second of a capture loop proves its source delivered, for
/// [`HostRateGovernor::observe`]. Every Pier fills it from its own counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SourceEvidence {
    /// Frames the source delivered that the loop took: an asynchronous
    /// source's own count (compositor buffers, `ScreenCaptureKit` samples), or
    /// a grab loop's grabs that returned a new frame.
    pub delivered: Option<u32>,
    /// Frames the source produced that a grab loop never took because it
    /// was away encoding (`NvFBC`'s missed frames, Desktop Duplication's
    /// accumulated presents, Windows.Graphics.Capture frames superseded in
    /// its pool).
    pub behind: Option<u32>,
    /// A serial loop's pacing, for a loop that can count neither.
    pub pacing: Option<SerialPacing>,
}

impl SourceEvidence {
    /// The source's rate this second, or `None` when nothing proves it.
    ///
    /// Delivered plus behind where the loop counts them. A serial loop that
    /// counts neither proves its source by its pacing: deadlines it reached
    /// found new content in `fresh / due` of them, and the deadlines it
    /// skipped while away encoding are assumed to have found the same share.
    /// A loop that looked at every deadline and found the screen still
    /// proves a still screen; a loop that reached 8 of 30 deadlines and found
    /// new content at every one proves a source at 30 and an encoder at 8.
    #[must_use]
    pub fn source_fps(&self) -> Option<u32> {
        if let Some(delivered) = self.delivered {
            return Some(delivered.saturating_add(self.behind.unwrap_or(0)));
        }
        let pacing = self.pacing?;
        if pacing.ticks_due == 0 {
            return None;
        }
        let fresh = pacing.fresh_frames.min(pacing.ticks_due);
        let skipped = pacing.target_fps.saturating_sub(pacing.ticks_due);
        let skipped_fresh = u64::from(skipped) * u64::from(fresh) / u64::from(pacing.ticks_due);
        Some(fresh.saturating_add(u32::try_from(skipped_fresh).unwrap_or(u32::MAX)))
    }
}

/// Holds a follow-display session at the rate the host proves it encodes,
/// on the host's own once-a-second counts (encoded access units and the
/// frames the capture source delivered), never on what a Deck received.
///
/// Only seconds in which the source delivered at least 95 % of the rate the
/// encoder was asked for are judged: a still desktop or a 24 fps video is
/// content, not a slow host, and a rate the link's Detail shedding lowered is
/// the link's. A judged second is short when the host encoded below 90 % of
/// the rate *and* the encode loop proved it was the bottleneck
/// ([`EncoderLoad::proves_busy`]); a loop that had time to spare missed
/// frames to an uneven capture cadence, which a lower rate would not mend.
/// When three of five judged seconds are short, the rate steps down to the
/// next even divisor of the session rate (60 → 30 → 20, 120 → 60 → 40) at or
/// below what the host encoded, so pacing stays even.
/// After a hold it probes one step back up; a probe that fails doubles the
/// hold (up to [`GOVERNOR_MAX_HOLD_SECS`]), one that holds resets it.
#[derive(Debug, Clone)]
pub struct HostRateGovernor {
    session_fps: u32,
    floor_fps: u32,
    current_fps: u32,
    judged: u32,
    short: u32,
    lowest: Option<(u32, u32, Option<u32>)>,
    hold_secs: u32,
    held_for: u32,
    probing: bool,
    last_asked: Option<u32>,
}

impl HostRateGovernor {
    /// A governor for a session served at `session_fps` that never steps
    /// below `floor_fps` (Speed keeps its motion floor; Auto passes
    /// [`GOVERNOR_MIN_FPS`]).
    #[must_use]
    pub fn new(session_fps: u32, floor_fps: u32) -> Self {
        let session_fps = session_fps.max(1);
        Self {
            session_fps,
            floor_fps: floor_fps.clamp(1, session_fps),
            current_fps: session_fps,
            judged: 0,
            short: 0,
            lowest: None,
            hold_secs: GOVERNOR_FIRST_HOLD_SECS,
            held_for: 0,
            probing: false,
            last_asked: None,
        }
    }

    /// The governor of a session served under `pipeline` at `session_fps`,
    /// or `None` for a fidelity contract (Grading, HDR), whose fixed rate is
    /// part of what it promises. Software follows the display like Auto and
    /// steps further down ([`GOVERNOR_SOFTWARE_MIN_FPS`]): its rate is
    /// whatever the CPU encodes.
    #[must_use]
    pub fn for_pipeline(pipeline: PipelineId, session_fps: u32) -> Option<Self> {
        let policy = pipeline_contract(pipeline).frame_rate;
        if !policy.follows_display() {
            return None;
        }
        let floor = match pipeline {
            PipelineId::Speed => policy.floor_fps(),
            PipelineId::Software => GOVERNOR_SOFTWARE_MIN_FPS,
            _ => GOVERNOR_MIN_FPS,
        };
        Some(Self::new(session_fps, floor))
    }

    /// The rate the encoder should run at now.
    #[must_use]
    pub const fn fps(&self) -> u32 {
        self.current_fps
    }

    /// Whether the governor holds the session below its rate.
    #[must_use]
    pub const fn lowered(&self) -> bool {
        self.current_fps < self.session_fps
    }

    /// The even divisors of the session rate the governor may run at,
    /// highest first, never below the floor.
    fn steps(&self) -> impl Iterator<Item = u32> + '_ {
        (1..=12)
            .map(|divisor| self.session_fps / divisor)
            .filter(|fps| *fps >= self.floor_fps && *fps > 0)
    }

    fn step_below(&self, encoded: u32) -> u32 {
        self.steps()
            .find(|fps| *fps < self.current_fps && *fps <= encoded.max(1))
            .or_else(|| self.steps().filter(|fps| *fps < self.current_fps).last())
            .unwrap_or(self.current_fps)
    }

    fn step_above(&self) -> u32 {
        self.steps()
            .filter(|fps| *fps > self.current_fps)
            .last()
            .unwrap_or(self.current_fps)
    }

    fn reset_window(&mut self) {
        self.judged = 0;
        self.short = 0;
        self.lowest = None;
    }

    /// Counts one second; returns a step when the rate should change.
    ///
    /// `asked_fps` is the rate the encoder was last asked to run at: the
    /// link's Detail shedding may ask for less than the governor allows, and
    /// an encoder that encodes what it was asked is holding. A host's counts
    /// for a second need not line up with its requests, so the second is
    /// judged against the lower of this and the previous request: a rate
    /// the link just raised is not yet the host's to keep.
    ///
    /// `load` is the second's proof of who kept the rate down: a short
    /// second counts only when it proves the encode loop busy.
    pub fn observe(
        &mut self,
        encoded_fps: u32,
        source_fps: Option<u32>,
        asked_fps: u32,
        load: EncoderLoad,
    ) -> Option<GovernorStep> {
        if self.lowered() && !self.probing {
            self.held_for = self.held_for.saturating_add(1);
            if self.held_for >= self.hold_secs {
                let previous = self.current_fps;
                self.current_fps = self.step_above();
                self.held_for = 0;
                self.probing = true;
                self.reset_window();
                return Some(GovernorStep {
                    fps: self.current_fps,
                    previous_fps: previous,
                    reason: GovernorReason::Probe,
                });
            }
        }
        let asked = asked_fps.max(1);
        let judged_rate = self.last_asked.map_or(asked, |last| last.min(asked));
        self.last_asked = Some(asked);
        let source = source_fps?;
        let rate = self.current_fps.min(judged_rate);
        if source < held_floor(rate) {
            return None;
        }
        self.judged += 1;
        if encoded_fps < encoded_floor(rate) && load.proves_busy() {
            self.short += 1;
            if self
                .lowest
                .is_none_or(|(lowest, _, _)| encoded_fps < lowest)
            {
                self.lowest = Some((encoded_fps, source, load.busy_ms));
            }
        }
        if self.short >= GOVERNOR_SHORT_WINDOWS {
            let (encoded, source, busy_ms) =
                self.lowest.unwrap_or((encoded_fps, source, load.busy_ms));
            let next = self.step_below(encoded);
            if self.probing {
                self.hold_secs = self.hold_secs.saturating_mul(2).min(GOVERNOR_MAX_HOLD_SECS);
            }
            self.probing = false;
            self.held_for = 0;
            self.reset_window();
            if next == self.current_fps {
                return None;
            }
            let previous = self.current_fps;
            self.current_fps = next;
            return Some(GovernorStep {
                fps: next,
                previous_fps: previous,
                reason: GovernorReason::Shortfall {
                    encoded_fps: encoded,
                    source_fps: source,
                    busy_ms,
                },
            });
        }
        if self.judged >= GOVERNOR_WINDOWS {
            if self.probing {
                self.probing = false;
                self.hold_secs = GOVERNOR_FIRST_HOLD_SECS;
            }
            self.reset_window();
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(
        pipeline: Option<PipelineId>,
        requested: u32,
        display: Option<u32>,
    ) -> FrameRateRequest {
        FrameRateRequest {
            pipeline,
            requested_fps: requested,
            display_refresh_hz: display,
            administrator_max_fps: None,
        }
    }

    #[test]
    fn auto_follows_the_deck_display_whatever_legacy_rate_it_sent() {
        for (display, fps) in [(60, 60), (120, 120), (144, 144), (30, 30), (24, 24)] {
            let rate =
                resolve_session_frame_rate(request(Some(PipelineId::Auto), 30, Some(display)));
            assert_eq!(rate.fps, fps, "{display} Hz");
            assert_eq!(rate.basis, FrameRateBasis::Display);
            assert!(!rate.below_display());
        }
        let unknown = resolve_session_frame_rate(request(Some(PipelineId::Auto), 30, None));
        assert_eq!(unknown.fps, DISPLAY_REFRESH_FALLBACK_HZ);
        assert_eq!(unknown.basis, FrameRateBasis::DisplayUnknown);
    }

    #[test]
    fn each_monitor_follows_its_own_display_and_never_the_slowest() {
        // A 30 Hz primary and a 120 Hz display: the session follows the
        // fastest, each monitor its own.
        let session = resolve_session_frame_rate(request(Some(PipelineId::Auto), 30, Some(120)));
        assert_eq!(session.fps, 120);
        let slow = monitor_frame_rate(session, Some(PipelineId::Auto), Some(30));
        assert_eq!((slow.fps, slow.basis), (30, FrameRateBasis::Display));
        assert_eq!(slow.display_refresh_hz, Some(30));
        let fast = monitor_frame_rate(session, Some(PipelineId::Auto), Some(120));
        assert_eq!((fast.fps, fast.basis), (120, FrameRateBasis::Display));
        // A host limit on the session stays: a monitor is never raised.
        let capped = session.narrow(60, FrameRateBasis::Encoder);
        let fast = monitor_frame_rate(capped, Some(PipelineId::Auto), Some(120));
        assert_eq!((fast.fps, fast.basis), (60, FrameRateBasis::Encoder));
        assert!(fast.below_display());
        // Speed keeps its floor on a slow display.
        let speed = resolve_session_frame_rate(request(Some(PipelineId::Speed), 60, Some(144)));
        let slow = monitor_frame_rate(speed, Some(PipelineId::Speed), Some(30));
        assert_eq!((slow.fps, slow.basis), (60, FrameRateBasis::MotionFloor));
        // A fixed contract, an exact stream and an unknown refresh keep the
        // session rate.
        let grading = resolve_session_frame_rate(request(Some(PipelineId::Grading), 30, Some(120)));
        assert_eq!(
            monitor_frame_rate(grading, Some(PipelineId::Grading), Some(24)).fps,
            30
        );
        assert_eq!(monitor_frame_rate(session, None, Some(30)).fps, 120);
        assert_eq!(
            monitor_frame_rate(session, Some(PipelineId::Auto), None),
            session
        );
    }

    #[test]
    fn speed_keeps_its_sixty_fps_floor_and_follows_faster_displays() {
        let slow = resolve_session_frame_rate(request(Some(PipelineId::Speed), 60, Some(30)));
        assert_eq!((slow.fps, slow.basis), (60, FrameRateBasis::MotionFloor));
        let fast = resolve_session_frame_rate(request(Some(PipelineId::Speed), 60, Some(144)));
        assert_eq!((fast.fps, fast.basis), (144, FrameRateBasis::Display));
    }

    #[test]
    fn an_explicit_lower_request_and_the_administrator_still_cap() {
        let metered = resolve_session_frame_rate(request(Some(PipelineId::Auto), 15, Some(60)));
        assert_eq!((metered.fps, metered.basis), (15, FrameRateBasis::Request));
        assert!(metered.below_display());
        let capped = resolve_session_frame_rate(FrameRateRequest {
            administrator_max_fps: Some(60),
            ..request(Some(PipelineId::Auto), 30, Some(120))
        });
        assert_eq!(
            (capped.fps, capped.basis),
            (60, FrameRateBasis::Administrator)
        );
        let encoder = capped.narrow(30, FrameRateBasis::Encoder);
        assert_eq!((encoder.fps, encoder.basis), (30, FrameRateBasis::Encoder));
        assert_eq!(encoder.narrow(45, FrameRateBasis::CaptureSource), encoder);
    }

    #[test]
    fn fidelity_and_custom_requests_keep_their_rates() {
        let grading = resolve_session_frame_rate(request(Some(PipelineId::Grading), 30, Some(120)));
        assert_eq!((grading.fps, grading.basis), (30, FrameRateBasis::Contract));
        let custom = resolve_session_frame_rate(request(None, 50, Some(120)));
        assert_eq!((custom.fps, custom.basis), (50, FrameRateBasis::Request));
        let over = resolve_session_frame_rate(request(None, 500, None));
        assert_eq!(over.fps, MAX_SESSION_FPS);
    }

    #[test]
    fn basis_tokens_round_trip() {
        for basis in FrameRateBasis::ALL {
            assert_eq!(FrameRateBasis::from_token(basis.token()), Some(*basis));
        }
    }

    /// A loop that worked through the whole second: the encoder is the
    /// bottleneck.
    const BUSY: EncoderLoad = EncoderLoad {
        busy_ms: Some(990),
        pacing: None,
        budget_bound: false,
    };

    fn run(
        governor: &mut HostRateGovernor,
        seconds: u32,
        encoded: u32,
        source: u32,
    ) -> Vec<GovernorStep> {
        run_with(governor, seconds, encoded, source, BUSY)
    }

    fn run_with(
        governor: &mut HostRateGovernor,
        seconds: u32,
        encoded: u32,
        source: u32,
        load: EncoderLoad,
    ) -> Vec<GovernorStep> {
        (0..seconds)
            .filter_map(|_| {
                let asked = governor.fps();
                governor.observe(encoded, Some(source), asked, load)
            })
            .collect()
    }

    #[test]
    fn a_host_that_cannot_encode_the_rate_steps_to_an_even_divisor_and_probes_back() {
        let mut governor = HostRateGovernor::new(60, GOVERNOR_MIN_FPS);
        let steps = run(&mut governor, 3, 41, 60);
        assert_eq!(
            steps,
            vec![GovernorStep {
                fps: 30,
                previous_fps: 60,
                reason: GovernorReason::Shortfall {
                    encoded_fps: 41,
                    source_fps: 60,
                    busy_ms: Some(990),
                }
            }]
        );
        assert!(governor.lowered());
        // Holding 30 while the source still offers 60: no change until the hold ends.
        assert!(run(&mut governor, GOVERNOR_FIRST_HOLD_SECS - 1, 30, 60).is_empty());
        let probe = governor.observe(30, Some(60), 30, BUSY).expect("probe");
        assert_eq!((probe.fps, probe.reason), (60, GovernorReason::Probe));
        // The probe fails again (its first second is judged at the rate it
        // left): back to 30, and the next hold is longer.
        let again = run(&mut governor, 4, 40, 60);
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].fps, 30);
        assert!(run(&mut governor, GOVERNOR_FIRST_HOLD_SECS * 2 - 1, 30, 60).is_empty());
        assert_eq!(
            governor
                .observe(30, Some(60), 30, BUSY)
                .map(|step| step.fps),
            Some(60)
        );
        // This time it holds: five judged seconds at the rate keep it.
        assert!(run(&mut governor, GOVERNOR_WINDOWS * 4, 60, 60).is_empty());
        assert!(!governor.lowered());
    }

    #[test]
    fn still_content_and_a_holding_host_change_nothing() {
        let mut governor = HostRateGovernor::new(120, GOVERNOR_MIN_FPS);
        assert!(run(&mut governor, 30, 5, 5).is_empty());
        assert!(run(&mut governor, 30, 118, 120).is_empty());
        assert!(governor.observe(0, None, 120, BUSY).is_none());
        // The link asked for 40: encoding 40 of a 120 source is holding.
        assert!(
            (0..10)
                .filter_map(|_| governor.observe(40, Some(120), 40, BUSY))
                .next()
                .is_none()
        );
        assert_eq!(governor.fps(), 120);
        let steps = run(&mut governor, 4, 70, 120);
        assert_eq!(steps.last().map(|step| step.fps), Some(60));
    }

    #[test]
    fn a_link_raising_the_rate_is_not_a_host_shortfall() {
        let mut governor = HostRateGovernor::new(60, GOVERNOR_MIN_FPS);
        // Detail climbs back 20 -> 30 -> 40 -> 50 -> 60; each second's
        // counts still show the previous request's rate.
        let mut encoded = 20;
        for asked in [30, 40, 50, 60, 60, 60, 60, 60] {
            assert_eq!(
                governor.observe(encoded, Some(60), asked, BUSY),
                None,
                "{asked}"
            );
            encoded = asked;
        }
        assert!(!governor.lowered());
    }

    #[test]
    fn speed_never_steps_below_its_floor_and_fidelity_contracts_are_not_governed() {
        let mut speed = HostRateGovernor::for_pipeline(PipelineId::Speed, 60).expect("speed");
        assert!(run(&mut speed, 10, 20, 60).is_empty());
        assert_eq!(speed.fps(), 60);
        let mut fast = HostRateGovernor::for_pipeline(PipelineId::Speed, 120).expect("speed");
        assert_eq!(
            run(&mut fast, 3, 20, 120).last().map(|step| step.fps),
            Some(60)
        );
        assert!(HostRateGovernor::for_pipeline(PipelineId::Grading, 30).is_none());
        assert!(HostRateGovernor::for_pipeline(PipelineId::Hdr, 30).is_none());
        // Software steps to what the CPU encodes, below Auto's floor.
        let mut software =
            HostRateGovernor::for_pipeline(PipelineId::Software, 30).expect("software");
        assert_eq!(
            run(&mut software, 3, 8, 30).last().map(|step| step.fps),
            Some(7)
        );
        let mut slow = HostRateGovernor::for_pipeline(PipelineId::Software, 60).expect("software");
        assert_eq!(
            run(&mut slow, 3, 2, 60).last().map(|step| step.fps),
            Some(GOVERNOR_SOFTWARE_MIN_FPS)
        );
        let mut auto = HostRateGovernor::for_pipeline(PipelineId::Auto, 60).expect("auto");
        assert_eq!(
            run(&mut auto, 3, 3, 60).last().map(|step| step.fps),
            Some(GOVERNOR_MIN_FPS)
        );
    }

    #[test]
    fn a_serial_loop_proves_a_slow_encoder_by_the_deadlines_it_missed() {
        let serial = |ticks_due, fresh_frames| SourceEvidence {
            pacing: Some(SerialPacing {
                target_fps: 30,
                ticks_due,
                fresh_frames,
            }),
            ..SourceEvidence::default()
        };
        // Software H.264 over XShm on moving content: 8 deadlines reached,
        // all new. The source kept 30; the encoder 8.
        assert_eq!(serial(8, 8).source_fps(), Some(30));
        // A still screen: every deadline reached, none new.
        assert_eq!(serial(30, 0).source_fps(), Some(0));
        // Typing: every deadline reached, a few new.
        assert_eq!(serial(30, 6).source_fps(), Some(6));
        // Busy and half-moving: half of the skipped ones count.
        assert_eq!(serial(10, 5).source_fps(), Some(15));
        assert_eq!(serial(0, 0).source_fps(), None);
        // The governor steps the slow encoder down, never the still screen.
        let mut governor = HostRateGovernor::new(30, GOVERNOR_MIN_FPS);
        // The loop's own deadlines are its proof of load: it reached 8 of 30
        // because it was still encoding.
        let load = |evidence: SourceEvidence| EncoderLoad {
            busy_ms: None,
            pacing: evidence.pacing,
            budget_bound: false,
        };
        let still: Vec<_> = (0..10)
            .filter_map(|_| {
                let evidence = serial(30, 0);
                governor.observe(0, evidence.source_fps(), 30, load(evidence))
            })
            .collect();
        assert!(still.is_empty());
        let step = (0..GOVERNOR_SHORT_WINDOWS)
            .find_map(|_| {
                let evidence = serial(8, 8);
                governor.observe(8, evidence.source_fps(), 30, load(evidence))
            })
            .expect("a slow serial encoder steps down");
        assert_eq!((step.previous_fps, step.fps), (30, 10));
    }

    /// Field, Windows Pier Auto over Windows.Graphics.Capture on an RTX 5090:
    /// 26 of 31 delivered frames encoded took 30 fps to 15, then 10.
    #[test]
    fn an_uneven_capture_cadence_on_an_idle_encoder_keeps_the_rate() {
        let idle = EncoderLoad {
            busy_ms: Some(150),
            pacing: None,
            budget_bound: false,
        };
        let mut governor = HostRateGovernor::for_pipeline(PipelineId::Auto, 30).expect("auto");
        for encoded in [26, 27, 25, 26, 27, 26] {
            assert!(run_with(&mut governor, 10, encoded, 31, idle).is_empty());
        }
        // Without any proof of load the rate is never lowered either.
        assert!(run_with(&mut governor, 30, 20, 31, EncoderLoad::default()).is_empty());
        assert_eq!(governor.fps(), 30);
        // A busy encoder that holds 27 of 30 holds the rate.
        assert!(run(&mut governor, 30, 27, 30).is_empty());
        assert_eq!(governor.fps(), 30);
        // A paced loop that reached nearly all of its deadlines was not late.
        let paced = EncoderLoad {
            busy_ms: None,
            pacing: Some(SerialPacing {
                target_fps: 30,
                ticks_due: 28,
                fresh_frames: 20,
            }),
            budget_bound: false,
        };
        assert!(run_with(&mut governor, 30, 20, 30, paced).is_empty());
        assert!(!paced.proves_busy());
        assert!(BUSY.proves_busy());
    }

    #[test]
    fn a_saturated_encoder_still_steps_down_and_recovers_when_it_frees_up() {
        let mut governor = HostRateGovernor::for_pipeline(PipelineId::Auto, 30).expect("auto");
        let steps = run(&mut governor, GOVERNOR_SHORT_WINDOWS, 20, 31);
        assert_eq!(steps.len(), 1);
        assert_eq!((steps[0].previous_fps, steps[0].fps), (30, 15));
        assert_eq!(steps[0].reason.busy_ms(), Some(990));
        // The load goes away (another program stopped encoding): the probe
        // after the hold finds the encoder holding 30 and keeps it.
        let freed = EncoderLoad {
            busy_ms: Some(300),
            pacing: None,
            budget_bound: false,
        };
        let probe = run_with(&mut governor, GOVERNOR_FIRST_HOLD_SECS, 15, 31, freed);
        assert_eq!(probe.len(), 1);
        assert_eq!((probe[0].fps, probe[0].reason), (30, GovernorReason::Probe));
        assert!(run_with(&mut governor, GOVERNOR_WINDOWS * 6, 30, 31, freed).is_empty());
        assert!(!governor.lowered());
    }

    #[test]
    fn a_grab_loop_counts_the_frames_it_was_away_for() {
        let grab = SourceEvidence {
            delivered: Some(9),
            behind: Some(51),
            pacing: None,
        };
        assert_eq!(grab.source_fps(), Some(60));
        let asynchronous = SourceEvidence {
            delivered: Some(60),
            ..SourceEvidence::default()
        };
        assert_eq!(asynchronous.source_fps(), Some(60));
        assert_eq!(SourceEvidence::default().source_fps(), None);
    }
}
