// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use arcen_protocol::messages::{
    ClientQosSampleMsg, ClientTelemetrySnapshotMsg, HealthStateMsg, SampleWindowSecs,
};
use arcen_telemetry::{HealthAssessment, HealthState, QosSample, QosTargets, assess_health};

const FPS_WARMUP: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub struct ClientTelemetry {
    session_started: Instant,
    media_started: Mutex<Option<Instant>>,
    frames_received: AtomicU64,
    frames_decoded: AtomicU64,
    frames_presented: AtomicU64,
    /// Frames the presenters handed on without showing (see
    /// [`arcen_telemetry::QosSample::frames_superseded`]).
    presenter_superseded: AtomicU64,
    /// The part of `presenter_superseded` that reached the compositor and
    /// came back without a timestamp (see
    /// [`arcen_telemetry::QosSample::frames_submitted_untimed`]).
    presenter_untimed: AtomicU64,
    /// Frames the media worker replaced before a presenter took them,
    /// cumulative as the worker counts them.
    worker_superseded: AtomicU64,
    /// Decoded frames that reached a further window of a multi-window
    /// session while it could not be seen
    /// ([`Self::record_hidden_window_frames`]).
    frames_hidden: AtomicU64,
    /// The part of `frames_hidden` the media worker had already counted
    /// in `worker_superseded` (a further window's frame it replaced before
    /// the window took it): taken out of the superseded frames once, so a
    /// hidden frame is never also an excused one.
    hidden_worker_superseded: AtomicU64,
    /// Frames the presenters held without an outcome at the coming look
    /// ([`Self::note_frames_in_flight`]); taken by that look.
    frames_in_flight: AtomicU64,
    /// The frame counts as of the last time the Deck observed its
    /// presenters ([`PresentationPass`]).
    presentation_pass: Mutex<PresentationPass>,
    /// Whether the video's window cannot be seen now
    /// ([`Self::note_video_hidden`]).
    video_hidden: AtomicBool,
    /// Whether it could not be seen at some time since the last health
    /// window ended; taken by the next one.
    video_hidden_in_window: AtomicBool,
    frames_dropped: AtomicU64,
    decode_time_ms: AtomicU32,
    display_time_ms: AtomicU32,
    input_send_time_ms: AtomicU32,
    rtt_ms: AtomicU32,
    media_observed: AtomicBool,
    presentation_observed: AtomicBool,
    input_observed: AtomicBool,
    rtt_observed: AtomicBool,
    rtt_sum_ms: AtomicU64,
    rtt_samples: AtomicU64,
    worst_health: AtomicU32,
    reconnects: AtomicU64,
    /// The Pier's wire clock against this Deck's (ADR 0026), from the
    /// health ping/pong.
    pier_clock: Mutex<arcen_media::timeline::PierClockSync>,
    /// Recent decode-time frame ages ([`Self::record_capture_age`]).
    capture_ages: Mutex<CaptureAges>,
}

/// Frames the age median is taken over: about a second at 60 fps.
const CAPTURE_AGE_WINDOW: usize = 60;
/// A frame-age sample older than this is not shown: decoding has stalled, and
/// a stall must not leave the last figure on the screen.
pub const CAPTURE_AGE_MAX_AGE: Duration = Duration::from_secs(3);

/// Frame ages with the instant each was taken, and the share they were taken
/// under ([`crate::frame_clock::share_key`]).
#[derive(Debug, Default)]
struct CaptureAges {
    key: Option<String>,
    samples: std::collections::VecDeque<(Instant, i32)>,
}

impl Default for ClientTelemetry {
    fn default() -> Self {
        Self {
            session_started: Instant::now(),
            media_started: Mutex::new(None),
            frames_received: AtomicU64::new(0),
            frames_decoded: AtomicU64::new(0),
            frames_presented: AtomicU64::new(0),
            presenter_superseded: AtomicU64::new(0),
            presenter_untimed: AtomicU64::new(0),
            worker_superseded: AtomicU64::new(0),
            frames_hidden: AtomicU64::new(0),
            hidden_worker_superseded: AtomicU64::new(0),
            frames_in_flight: AtomicU64::new(0),
            presentation_pass: Mutex::new(PresentationPass::default()),
            video_hidden: AtomicBool::new(false),
            video_hidden_in_window: AtomicBool::new(false),
            frames_dropped: AtomicU64::new(0),
            decode_time_ms: AtomicU32::new(0),
            display_time_ms: AtomicU32::new(0),
            input_send_time_ms: AtomicU32::new(0),
            rtt_ms: AtomicU32::new(0),
            media_observed: AtomicBool::new(false),
            presentation_observed: AtomicBool::new(false),
            input_observed: AtomicBool::new(false),
            rtt_observed: AtomicBool::new(false),
            rtt_sum_ms: AtomicU64::new(0),
            rtt_samples: AtomicU64::new(0),
            worst_health: AtomicU32::new(0),
            reconnects: AtomicU64::new(0),
            pier_clock: Mutex::new(arcen_media::timeline::PierClockSync::default()),
            capture_ages: Mutex::new(CaptureAges::default()),
        }
    }
}

/// The frame counts when the Deck last observed what its root presenters
/// did (a UI pass that took their outcomes, or a frame it presented
/// itself): what a health window judges.
///
/// The presenters' outcomes reach the telemetry only when the Deck looks:
/// the Windows Deck takes them a few times a second, in batches of a dozen
/// frames at 60 fps. Frames decoded after that look have had no chance to
/// be counted as presented. A health window that compared every frame
/// decoded up to its end with the frames presented up to the last look read
/// a steady stream as 295 of 300 presented, then 309 of 300: "unpresented"
/// one window in two. Counting decoded, presented, superseded and untimed
/// frames up to the same look counts each frame in the window that saw its
/// outcome; a frame decoded after it counts in the next.
///
/// Only a whole look counts as one: a multi-window session's further
/// windows report their frames at every media wake, between the root's
/// looks. A look marked there counted the root's frames decoded since its
/// last look, frames nobody had yet looked for; and the further windows'
/// frames reported after the root's last look are counted with the next.
#[derive(Debug, Default, Clone, Copy)]
struct PresentationPass {
    /// Looks so far, so a window can tell whether it saw one.
    passes: u64,
    frames_decoded: u64,
    frames_presented: u64,
    /// Presenter- and worker-superseded frames.
    frames_superseded: u64,
    frames_untimed: u64,
    /// Frames of further windows that could not be seen.
    frames_hidden: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct TelemetryWindow {
    timestamp_ms: u64,
    frames_received: u64,
    /// Decoded, presented, superseded and untimed frames counted so far: up
    /// to the last presentation pass, or all of them when the window saw no
    /// pass ([`PresentationPass`]).
    frames_decoded: u64,
    presentation_passes: u64,
    frames_presented: u64,
    frames_superseded: u64,
    frames_untimed: u64,
    frames_hidden: u64,
    frames_dropped: u64,
    ever_streamed: bool,
    stalled_windows: u32,
    /// Whether the last window's video could not be seen at some time
    /// ([`ClientTelemetry::note_video_hidden`]).
    video_hidden: bool,
    /// Frames the last window left out because a further window could not
    /// be seen ([`ClientTelemetry::record_hidden_window_frames`]).
    hidden_frames_in_window: u64,
}

impl TelemetryWindow {
    /// Whether the window just judged had its video hidden at some time,
    /// so its presentation was not judged
    /// ([`ClientTelemetry::note_video_hidden`]).
    #[must_use]
    pub const fn video_hidden(&self) -> bool {
        self.video_hidden
    }

    /// Frames the window just judged left out because they reached a
    /// further window that could not be seen
    /// ([`ClientTelemetry::record_hidden_window_frames`]), for the log.
    #[must_use]
    pub const fn hidden_frames(&self) -> u64 {
        self.hidden_frames_in_window
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionTelemetrySummary {
    pub frames_decoded: u64,
    pub frames_dropped: u64,
    pub avg_fps: u64,
    pub avg_rtt_ms: u64,
    pub worst_health: Option<HealthState>,
    pub reconnects: u64,
}

impl ClientTelemetry {
    /// The media worker's cumulative counts: frames received and decoded,
    /// packets dropped, and `superseded`, decoded frames a newer one
    /// replaced before a presenter took them.
    pub fn record_media(
        &self,
        received: u64,
        decoded: u64,
        dropped: u64,
        superseded: u64,
        decode: Duration,
    ) {
        if received != 0 || decoded != 0 {
            let mut media_started = self
                .media_started
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            media_started.get_or_insert_with(Instant::now);
        }
        self.frames_received.store(received, Ordering::Relaxed);
        self.frames_decoded.store(decoded, Ordering::Relaxed);
        let previous = self.worker_superseded.swap(superseded, Ordering::Relaxed);
        if superseded < previous {
            // A new media worker counts from zero: the hidden frames it
            // replaced were the old worker's.
            self.hidden_worker_superseded.store(0, Ordering::Relaxed);
        }
        self.frames_dropped.store(dropped, Ordering::Relaxed);
        self.decode_time_ms
            .store(duration_ms(decode), Ordering::Relaxed);
        self.media_observed.store(true, Ordering::Release);
    }

    pub fn record_presented(&self, display: Duration) {
        self.frames_presented.fetch_add(1, Ordering::Relaxed);
        self.display_time_ms
            .store(duration_ms(display), Ordering::Relaxed);
        self.presentation_observed.store(true, Ordering::Release);
        self.note_presentation_pass();
    }

    /// Frames a multi-window session's further windows put on screen. The
    /// decoded count covers every monitor's stream, so these count as
    /// presented too, or every multi-window session reads as unpresented.
    ///
    /// They are no look at the root presenters ([`PresentationPass`]).
    pub fn record_frames_presented(&self, frames: u64) {
        if frames == 0 {
            return;
        }
        self.frames_presented.fetch_add(frames, Ordering::Relaxed);
        self.presentation_observed.store(true, Ordering::Release);
    }

    /// What one pass of the dedicated presenters put on glass, counted the
    /// same way on both Decks
    /// ([`arcen_media::presentation::presented_frames_for_health`]):
    /// `confirmed` frames carry a presentation timestamp, `unconfirmed` ones
    /// do not and count only while `timestamp_ever_reported` is false: until
    /// a presenter has reported a timestamp, or on Windows while its frame
    /// statistics are not live
    /// ([`crate::present::confirmation::PresentStatisticsLive`]). Otherwise
    /// an unconfirmed frame is superseded, not lost: the compositor showed a
    /// later drawable, or kept the same picture (a still desktop's
    /// keepalives on macOS mostly come back this way).
    ///
    /// Call it as the outcomes are observed (every UI pass), not when they
    /// are logged: the health window compares them with frames decoded up
    /// to this look ([`PresentationPass`]). A pass that resolved nothing may
    /// call it with zeros: it still marks the look.
    pub fn record_presenter_frames(
        &self,
        confirmed: u64,
        unconfirmed: u64,
        timestamp_ever_reported: bool,
    ) {
        let presented = arcen_media::presentation::presented_frames_for_health(
            confirmed,
            unconfirmed,
            timestamp_ever_reported,
        );
        if timestamp_ever_reported && unconfirmed != 0 {
            self.record_presenter_superseded(unconfirmed);
            self.presenter_untimed
                .fetch_add(unconfirmed, Ordering::Relaxed);
        }
        if presented != 0 {
            self.frames_presented
                .fetch_add(presented, Ordering::Relaxed);
            self.display_time_ms.store(0, Ordering::Relaxed);
            self.presentation_observed.store(true, Ordering::Release);
        }
        self.note_presentation_pass();
    }

    /// Frames a presenter dropped for a newer one before submitting them
    /// (a newest-wins queue on bunched arrivals): handed on, and excused
    /// only as far as bunching explains
    /// ([`arcen_telemetry::NEWEST_WINS_EXCUSED_BASIS_POINTS`]); they are no
    /// proof the presenter reached the compositor. Report them as they are
    /// observed, like the presented frames (before
    /// [`Self::record_presenter_frames`], which marks the look).
    pub fn record_presenter_superseded(&self, frames: u64) {
        if frames != 0 {
            self.presenter_superseded
                .fetch_add(frames, Ordering::Relaxed);
        }
    }

    /// Frames the presenters hold, at the look about to be recorded, whose
    /// outcome is not known yet: one waiting to be presented, and presents
    /// still waiting for the frame statistics to say they were shown (up to
    /// `present::confirmation::PRESENT_CONFIRMATION_DEADLINE`). Call it
    /// just before [`Self::record_presenter_frames`]; that look counts them
    /// out of its decoded frames, so each counts in the window that learns
    /// its outcome ([`PresentationPass`]).
    ///
    /// Without it a window ending while more frames were in flight than at
    /// its start read the difference as lost: a Windows Deck whose DXGI
    /// statistics trailed its presents by a few frames more at one look
    /// than at the last (motion starting, a composition change) reported
    /// "unpresented" 0.6-3.8 % on a smooth 60 fps stream, 29 times in an
    /// 8-hour session (#466), and the next window's surplus hid nothing.
    /// A presenter that does not report it keeps the
    /// [`arcen_telemetry::unpresented_basis_points`] allowance alone.
    pub fn note_frames_in_flight(&self, frames: u64) {
        self.frames_in_flight.store(frames, Ordering::Relaxed);
    }

    /// Whether the video's window can be seen: `true` while it is
    /// minimised, hidden or fully occluded (as the platform tells), `false`
    /// once it shows again. Call it when that changes, on both Decks.
    ///
    /// A health window in which the video was hidden at any time does not
    /// judge presentation: the presenters skip what cannot be seen, so its
    /// frames are neither presented nor lost, and nothing on glass is no
    /// stall. Such a window reports frames presented, superseded and
    /// submitted untimed, and its frame rate, as unavailable (`None`, as
    /// [`arcen_telemetry::QosSample`] means absence), which is how the Pier
    /// learns it: a hidden Deck read as about 100 % "unpresented" and an
    /// fps stall, `HEALTH_DEGRADED` then `HEALTH_CRITICAL` on the Pier
    /// (#478). Decoding, latency and the network are judged as ever.
    pub fn note_video_hidden(&self, hidden: bool) {
        let was = self.video_hidden.swap(hidden, Ordering::Relaxed);
        // Shown again: it was hidden in this window, or at its start.
        if hidden || was {
            self.video_hidden_in_window.store(true, Ordering::Relaxed);
        }
    }

    /// Decoded frames that reached a further window of a multi-window
    /// session (one per monitor but the root's) while that window could not
    /// be seen: minimised, hidden or fully occluded, as the platform tells.
    /// Call it from the root window's pass, as the frames are handed to the
    /// window: a window that cannot be seen may run no pass of its own.
    ///
    /// Every monitor's frames count as decoded, and a window that cannot be
    /// seen presents none of its monitor's: on a two-monitor session that
    /// read as about half the frames lost, and the Pier went critical
    /// (#497: a macOS Deck at 42-48 % on mostly still desktops, reproduced
    /// at 49 % with the second window minimised). These frames are neither
    /// presented nor lost: they leave the decoded frames and the content a
    /// health window judges, so the windows that can be seen, the root's
    /// included, are judged as ever. A hidden root window is
    /// [`Self::note_video_hidden`].
    ///
    /// `worker_superseded` is the part of `frames` the media worker
    /// replaced before the window took them, which it already counts as
    /// superseded ([`Self::record_media`]): they leave the superseded
    /// frames too. Counted in both, each such frame left the decoded frames
    /// and stayed excused as superseded, and the excuse (up to
    /// [`arcen_telemetry::NEWEST_WINS_EXCUSED_BASIS_POINTS`]) hid as many
    /// of the root window's real losses.
    pub fn record_hidden_window_frames(&self, frames: u64, worker_superseded: u64) {
        if frames != 0 {
            self.frames_hidden.fetch_add(frames, Ordering::Relaxed);
            self.hidden_worker_superseded
                .fetch_add(worker_superseded.min(frames), Ordering::Relaxed);
        }
    }

    /// Whether the window ending now had its video hidden at some time;
    /// the next starts with the video as it is now.
    fn take_video_hidden(&self) -> bool {
        let during = self.video_hidden_in_window.swap(false, Ordering::Relaxed);
        during || self.video_hidden.load(Ordering::Relaxed)
    }

    /// The Deck has observed its presenters now: frames decoded so far
    /// have had their chance to be counted ([`PresentationPass`]), except
    /// those still in flight ([`Self::note_frames_in_flight`]).
    fn note_presentation_pass(&self) {
        let in_flight = self.frames_in_flight.swap(0, Ordering::Relaxed);
        let mut pass = self
            .presentation_pass
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let counts = self.frame_counts();
        // Not behind the last look because of frames in flight (a re-present
        // in flight is no decoded frame), but never above the count itself:
        // a resumed session's media worker counts again from zero, and a
        // floor at the old total would read every later window as nothing
        // decoded.
        let floor = pass.frames_decoded.min(counts.frames_decoded);
        *pass = PresentationPass {
            passes: pass.passes.saturating_add(1),
            frames_decoded: counts.frames_decoded.saturating_sub(in_flight).max(floor),
            ..counts
        };
    }

    /// The frame counts now, with no pass.
    fn frame_counts(&self) -> PresentationPass {
        PresentationPass {
            passes: 0,
            frames_decoded: self.frames_decoded.load(Ordering::Relaxed),
            frames_presented: self.frames_presented.load(Ordering::Relaxed),
            frames_superseded: self
                .presenter_superseded
                .load(Ordering::Relaxed)
                .saturating_add(
                    self.worker_superseded
                        .load(Ordering::Relaxed)
                        .saturating_sub(self.hidden_worker_superseded.load(Ordering::Relaxed)),
                ),
            frames_untimed: self.presenter_untimed.load(Ordering::Relaxed),
            frames_hidden: self.frames_hidden.load(Ordering::Relaxed),
        }
    }

    /// The frame counts a window ending now judges: as of the last
    /// presentation pass if one happened since `passes_seen`, else
    /// everything so far (a Deck that never observes a presenter, or one
    /// that stopped looking, is judged on all it decoded).
    fn judged_counts(&self, passes_seen: u64) -> PresentationPass {
        let pass = *self
            .presentation_pass
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pass.passes > passes_seen {
            pass
        } else {
            PresentationPass {
                passes: pass.passes,
                ..self.frame_counts()
            }
        }
    }

    pub fn record_input_send(&self, elapsed: Duration) {
        self.input_send_time_ms
            .store(duration_ms(elapsed), Ordering::Relaxed);
        self.input_observed.store(true, Ordering::Release);
    }

    pub fn record_rtt(&self, rtt: Duration) {
        let milliseconds = duration_ms(rtt);
        self.rtt_ms.store(milliseconds, Ordering::Relaxed);
        self.rtt_sum_ms
            .fetch_add(u64::from(milliseconds), Ordering::Relaxed);
        self.rtt_samples.fetch_add(1, Ordering::Relaxed);
        self.rtt_observed.store(true, Ordering::Release);
    }

    /// Records one health ping/pong as a clock sample: the ping left at
    /// this Deck's `deck_sent_ms` (epoch milliseconds), the Pier stamped
    /// its pong `pier_ms`, and the pong arrived `round_trip` after the ping.
    pub fn record_clock_sample(&self, deck_sent_ms: u64, pier_ms: u64, round_trip: Duration) {
        use arcen_media::timeline::wire_ms;
        if deck_sent_ms == 0 || pier_ms == 0 {
            return;
        }
        let estimate = self
            .pier_clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .observe(wire_ms(deck_sent_ms), wire_ms(pier_ms), round_trip);
        if let Some(estimate) = estimate {
            tracing::debug!(
                target: crate::log_target::HEALTH,
                offset_ms = estimate.offset_ms,
                round_trip_ms = estimate.round_trip_ms,
                samples = estimate.samples,
                "pier clock estimate"
            );
        }
    }

    /// Records the age of a frame the decoder just finished: this Deck's
    /// wire clock now minus the Pier's stamp in the frame's header
    /// (`timestamp_ms`, taken when the Pier received the encoded frame). It
    /// ends at decode completion; the encoder before the stamp and the
    /// presenter after the decoder are not in it. It is a latency only when
    /// the two clocks are shared ([`crate::frame_clock`]); the statistics
    /// decide whether to show it.
    pub fn record_capture_age(&self, frame_timestamp_ms: u32) {
        self.record_capture_age_at(
            Instant::now(),
            arcen_protocol::wire::now_wire_timestamp_ms(),
            frame_timestamp_ms,
        );
    }

    fn record_capture_age_at(&self, now: Instant, wire_now_ms: u32, frame_timestamp_ms: u32) {
        let age = arcen_media::timeline::wire_delta_ms(wire_now_ms, frame_timestamp_ms);
        let mut ages = self
            .capture_ages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ages.samples.len() >= CAPTURE_AGE_WINDOW {
            ages.samples.pop_front();
        }
        ages.samples.push_back((now, age));
    }

    /// The median recent frame age in milliseconds under the share `key`
    /// ([`crate::frame_clock::share_key`]); `None` before a fresh sample.
    ///
    /// A sample older than [`CAPTURE_AGE_MAX_AGE`] is dropped, and so is every
    /// sample when `key` differs from the last call's (the clocks stopped being
    /// comparable, or the server changed), so neither a stall nor a
    /// resynchronisation shows a figure taken before it.
    pub fn capture_age_ms(&self, key: Option<&str>) -> Option<i32> {
        self.capture_age_ms_at(Instant::now(), key)
    }

    fn capture_age_ms_at(&self, now: Instant, key: Option<&str>) -> Option<i32> {
        let mut ages = self
            .capture_ages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ages.key.as_deref() != key {
            ages.samples.clear();
            ages.key = key.map(str::to_owned);
        }
        ages.samples
            .retain(|(at, _)| now.saturating_duration_since(*at) <= CAPTURE_AGE_MAX_AGE);
        key?;
        let mut values: Vec<i32> = ages.samples.iter().map(|(_, age)| *age).collect();
        values.sort_unstable();
        values.get(values.len() / 2).copied()
    }

    /// The current estimate of the Pier's wire clock, once a ping/pong
    /// sample exists.
    pub fn pier_clock(&self) -> Option<arcen_media::timeline::PierClockEstimate> {
        self.pier_clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .estimate()
    }

    pub fn record_reconnect(&self) {
        self.reconnects.fetch_add(1, Ordering::Relaxed);
        self.reset_media_warmup();
    }

    pub fn reset_media_warmup(&self) {
        *self
            .media_started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    pub fn window(&self, timestamp_ms: u64) -> TelemetryWindow {
        let (received, decoded, presented, dropped) = self.counters();
        let judged = self.judged_counts(0);
        TelemetryWindow {
            timestamp_ms,
            frames_received: received,
            frames_decoded: judged.frames_decoded,
            presentation_passes: judged.passes,
            frames_presented: judged.frames_presented,
            frames_superseded: judged.frames_superseded,
            frames_untimed: judged.frames_untimed,
            frames_hidden: judged.frames_hidden,
            frames_dropped: dropped,
            ever_streamed: decoded != 0 || presented != 0,
            stalled_windows: 0,
            video_hidden: false,
            hidden_frames_in_window: 0,
        }
    }

    fn qos_sample(
        &self,
        window: &mut TelemetryWindow,
        timestamp_ms: u64,
        target_fps: u32,
        misses: u32,
    ) -> (QosSample, u64, u64) {
        let (received, raw_decoded, raw_presented, dropped) = self.counters();
        // Decoded, presented, superseded and untimed over the same frames:
        // up to the last time the Deck observed its presenters
        // ([`PresentationPass`]).
        let judged = self.judged_counts(window.presentation_passes);
        // Frames a further window could not show are no part of what is
        // judged: not decoded for the screen, and not content it owed
        // ([`Self::record_hidden_window_frames`]). Taken out once, here, of
        // the frames received too: the Pier reads its content rate from
        // this sample's `frames_received`, as this Deck does.
        let hidden_delta = judged.frames_hidden.saturating_sub(window.frames_hidden);
        let received_delta = received
            .saturating_sub(window.frames_received)
            .saturating_sub(hidden_delta);
        let decoded_delta = judged
            .frames_decoded
            .saturating_sub(window.frames_decoded)
            .saturating_sub(hidden_delta);
        let presented_delta = judged
            .frames_presented
            .saturating_sub(window.frames_presented);
        let superseded_delta = judged
            .frames_superseded
            .saturating_sub(window.frames_superseded);
        let untimed_delta = judged.frames_untimed.saturating_sub(window.frames_untimed);
        let dropped_delta = dropped.saturating_sub(window.frames_dropped);
        let elapsed_ms = timestamp_ms.saturating_sub(window.timestamp_ms).max(1);

        window.timestamp_ms = timestamp_ms;
        window.frames_received = received;
        window.frames_decoded = judged.frames_decoded;
        window.presentation_passes = judged.passes;
        window.frames_presented = judged.frames_presented;
        window.frames_superseded = judged.frames_superseded;
        window.frames_untimed = judged.frames_untimed;
        window.frames_hidden = judged.frames_hidden;
        window.hidden_frames_in_window = hidden_delta;
        window.frames_dropped = dropped;
        window.ever_streamed |= raw_decoded != 0 || raw_presented != 0;

        window.video_hidden = self.take_video_hidden();
        let experience_delta = if self.presentation_observed.load(Ordering::Acquire) {
            presented_delta
        } else {
            decoded_delta
        };
        // Presentation is not judged while the video could not be seen
        // ([`Self::note_video_hidden`]).
        let presentation_judged = window.ever_streamed && !window.video_hidden;
        let fps_actual = presentation_judged.then(|| window_rate(experience_delta, elapsed_ms));
        if fps_actual == Some(0) {
            window.stalled_windows = window.stalled_windows.saturating_add(1);
        } else {
            window.stalled_windows = 0;
        }

        // The host sends only what changed, so a still desktop arrives as a
        // keepalive a second. The client's own share of the experience is
        // whether it presented what arrived, not whether the host had
        // anything to send: a host that fell behind reports that itself, and
        // a window with nothing presented is still judged as a stall.
        let fps_content = window
            .ever_streamed
            .then(|| window_rate(received_delta, elapsed_ms));
        let sample = QosSample {
            timestamp_ms,
            fps_target: Some(target_fps),
            fps_actual,
            fps_content,
            fps_warmup: self
                .media_started
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some_and(|started| started.elapsed() < FPS_WARMUP),
            frames_decoded: window.ever_streamed.then_some(decoded_delta),
            frames_presented: presentation_judged.then_some(presented_delta),
            frames_superseded: presentation_judged.then_some(superseded_delta),
            frames_submitted_untimed: presentation_judged.then_some(untimed_delta),
            decode_time_ms: observed_nonzero(&self.media_observed, &self.decode_time_ms),
            display_time_ms: observed_nonzero(&self.presentation_observed, &self.display_time_ms),
            rtt_ms: observed_nonzero(&self.rtt_observed, &self.rtt_ms),
            input_latency_ms: observed_nonzero(&self.input_observed, &self.input_send_time_ms),
            heartbeat_misses: (misses != 0).then_some(misses),
            ..QosSample::default()
        };
        (sample, received_delta, dropped_delta)
    }

    pub fn snapshot(
        &self,
        window: &mut TelemetryWindow,
        network: Option<arcen_protocol::messages::ClientNetworkSnapshotMsg>,
        timestamp_ms: u64,
        target_fps: u32,
        misses: u32,
    ) -> (ClientTelemetrySnapshotMsg, HealthAssessment, QosSample) {
        let (sample, received_delta, dropped_delta) =
            self.qos_sample(window, timestamp_ms, target_fps, misses);
        let targets = QosTargets::default();
        let mut health = assess_health(&sample, &targets);
        if window.stalled_windows <= 2
            && sample.fps_actual == Some(0)
            && misses < targets.heartbeat_critical_misses()
            && health.client_experience.state == Some(HealthState::Critical)
            && health.client_experience.dominant_cause == Some(arcen_telemetry::HealthCause::Fps)
        {
            health.client_experience.state = Some(HealthState::Degraded);
            health.overall = Some(
                health
                    .host_delivery
                    .state
                    .unwrap_or(HealthState::Ok)
                    .max(HealthState::Degraded),
            );
        }
        let media_observed = self.media_observed.load(Ordering::Acquire);
        let qos = ClientQosSampleMsg {
            frames_received: media_observed.then_some(received_delta),
            frames_decoded: sample.frames_decoded,
            frames_presented: sample.frames_presented,
            frames_superseded: sample.frames_superseded,
            frames_submitted_untimed: sample.frames_submitted_untimed,
            frames_dropped: media_observed.then_some(dropped_delta),
            decode_time_ms: sample.decode_time_ms,
            display_time_ms: sample.display_time_ms,
            input_send_time_ms: sample.input_latency_ms,
            client_health: health.overall.map(health_state_msg),
            sample_window_secs: SampleWindowSecs::try_from(5).ok(),
            sample_age_ms: Some(0),
        };
        (
            ClientTelemetrySnapshotMsg {
                qos: Some(qos),
                network,
            },
            health,
            sample,
        )
    }

    pub fn summary(&self, duration: Duration) -> SessionTelemetrySummary {
        let (_, decoded, presented, dropped) = self.counters();
        let duration_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        let avg_fps = presented
            .saturating_mul(1_000)
            .checked_div(duration_ms)
            .unwrap_or(0);
        let rtt_samples = self.rtt_samples.load(Ordering::Relaxed);
        let avg_rtt_ms = self
            .rtt_sum_ms
            .load(Ordering::Relaxed)
            .checked_div(rtt_samples)
            .unwrap_or(0);
        SessionTelemetrySummary {
            frames_decoded: decoded,
            frames_dropped: dropped,
            avg_fps,
            avg_rtt_ms,
            worst_health: health_from_code(self.worst_health.load(Ordering::Relaxed)),
            reconnects: self.reconnects.load(Ordering::Relaxed),
        }
    }

    pub fn session_duration(&self) -> Duration {
        self.session_started.elapsed()
    }

    pub fn counters(&self) -> (u64, u64, u64, u64) {
        (
            self.frames_received.load(Ordering::Relaxed),
            self.frames_decoded.load(Ordering::Relaxed),
            self.frames_presented.load(Ordering::Relaxed),
            self.frames_dropped.load(Ordering::Relaxed),
        )
    }

    /// The session's committed health (after the two-window hysteresis),
    /// for the session summary's `worst_health`: one window outside its
    /// targets is not what the session was reported as, and the summary
    /// says what the `HEALTH_*` events said.
    pub fn record_committed_health(&self, state: Option<HealthState>) {
        if let Some(state) = state {
            self.worst_health
                .fetch_max(health_code(state), Ordering::Relaxed);
        }
    }
}

/// How long a further window of a committed multi-window layout may show
/// no picture before its frames stop counting as hidden
/// ([`further_window_frames_hidden`]): one health window.
pub const FIRST_PICTURE_GRACE: Duration = Duration::from_secs(5);

/// Whether the frames that reach a further window of a multi-window session
/// count as hidden ([`ClientTelemetry::record_hidden_window_frames`]) rather
/// than as frames the window owed the screen: while the platform does not
/// show the window (`window_hidden`), before the layout is committed
/// (`committed_for` is `None`; nothing is shown before every window is on
/// its display), and for [`FIRST_PICTURE_GRACE`] after it was committed
/// while the window has not shown its first picture. A window that still
/// shows nothing after that is reported, not excused.
#[must_use]
pub fn further_window_frames_hidden(
    window_hidden: bool,
    shows_picture: bool,
    committed_for: Option<Duration>,
) -> bool {
    window_hidden
        || (!shows_picture && committed_for.is_none_or(|since| since < FIRST_PICTURE_GRACE))
}

fn window_rate(frames: u64, elapsed_ms: u64) -> u32 {
    let rate = frames.saturating_mul(1_000).saturating_add(elapsed_ms / 2) / elapsed_ms;
    u32::try_from(rate).unwrap_or(u32::MAX)
}

const fn health_code(state: HealthState) -> u32 {
    match state {
        HealthState::Ok => 1,
        HealthState::Degraded => 2,
        HealthState::Critical => 3,
    }
}

const fn health_from_code(code: u32) -> Option<HealthState> {
    match code {
        1 => Some(HealthState::Ok),
        2 => Some(HealthState::Degraded),
        3 => Some(HealthState::Critical),
        _ => None,
    }
}

fn duration_ms(value: Duration) -> u32 {
    u32::try_from(value.as_millis()).unwrap_or(u32::MAX)
}

fn nonzero(value: u32) -> Option<u32> {
    (value != 0).then_some(value)
}

fn observed_nonzero(observed: &AtomicBool, value: &AtomicU32) -> Option<u32> {
    observed
        .load(Ordering::Acquire)
        .then(|| value.load(Ordering::Relaxed))
        .and_then(nonzero)
}

#[must_use]
pub fn health_state_msg(state: HealthState) -> HealthStateMsg {
    match state {
        HealthState::Ok => HealthStateMsg::Ok,
        HealthState::Degraded => HealthStateMsg::Degraded,
        HealthState::Critical => HealthStateMsg::Critical,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn warmed_telemetry() -> ClientTelemetry {
        ClientTelemetry {
            session_started: Instant::now() - FPS_WARMUP - Duration::from_secs(1),
            media_started: Mutex::new(Some(Instant::now() - FPS_WARMUP - Duration::from_secs(1))),
            ..ClientTelemetry::default()
        }
    }

    #[test]
    fn the_frame_age_is_the_median_of_recent_samples_under_one_share() {
        let telemetry = ClientTelemetry::default();
        let now = Instant::now();
        assert_eq!(telemetry.capture_age_ms_at(now, Some("t")), None);
        for ago in [40_u32, 41, 42, 900, 41] {
            telemetry.record_capture_age_at(now, 10_000, 10_000 - ago);
        }
        assert_eq!(telemetry.capture_age_ms_at(now, Some("t")), Some(41));
        // Not comparable: no figure, whatever was recorded.
        assert_eq!(telemetry.capture_age_ms_at(now, None), None);
    }

    #[test]
    fn a_stall_and_a_resynchronisation_never_show_an_earlier_figure() {
        let telemetry = ClientTelemetry::default();
        let start = Instant::now();
        // The share is established first: samples taken before it are not its.
        assert_eq!(telemetry.capture_age_ms_at(start, Some("t")), None);
        for _ in 0..5 {
            telemetry.record_capture_age_at(start, 10_000, 9_960);
        }
        assert_eq!(telemetry.capture_age_ms_at(start, Some("t")), Some(40));
        // Decoding stops while health continues: the figure expires.
        let stalled = start + CAPTURE_AGE_MAX_AGE + Duration::from_millis(1);
        assert_eq!(telemetry.capture_age_ms_at(stalled, Some("t")), None);
        // The clocks lose their share and regain it before any new sample:
        // the old figure does not come back.
        telemetry.record_capture_age_at(start, 10_000, 9_960);
        assert_eq!(telemetry.capture_age_ms_at(start, Some("t")), Some(40));
        assert_eq!(telemetry.capture_age_ms_at(start, None), None);
        assert_eq!(telemetry.capture_age_ms_at(start, Some("t")), None);
        // A different server is a different share.
        telemetry.record_capture_age_at(start, 10_000, 9_960);
        assert_eq!(telemetry.capture_age_ms_at(start, Some("u")), None);
    }

    #[test]
    fn hot_path_updates_are_atomic_and_snapshot_serializes() {
        let telemetry = warmed_telemetry();
        let mut window = telemetry.window(0);
        telemetry.record_media(10, 9, 1, 0, Duration::from_millis(7));
        telemetry.record_presented(Duration::from_millis(2));
        telemetry.record_input_send(Duration::from_millis(3));
        let (snapshot, _, sample) = telemetry.snapshot(&mut window, None, 5_000, 60, 0);
        let json = serde_json::to_value(snapshot).unwrap();
        assert_eq!(json["qos"]["frames_received"], 10);
        assert_eq!(json["qos"]["frames_decoded"], 9);
        assert_eq!(json["qos"]["frames_presented"], 1);
        assert_eq!(json["qos"]["frames_dropped"], 1);
        assert_eq!(json["qos"]["decode_time_ms"], 7);
        assert_eq!(json["qos"]["display_time_ms"], 2);
        assert_eq!(json["qos"]["input_send_time_ms"], 3);
        assert_eq!(json["qos"]["sample_window_secs"], 5);
        assert!(json.get("network").is_none());
        assert_eq!(sample.fps_actual, Some(0));
        assert_eq!(sample.fps_target, Some(60));
    }

    #[test]
    fn shared_health_thresholds_drive_client_state() {
        let telemetry = warmed_telemetry();
        let mut window = telemetry.window(0);
        telemetry.record_rtt(Duration::from_millis(151));
        let (snapshot, health, _) = telemetry.snapshot(&mut window, None, 5_000, 60, 0);
        assert_eq!(health.overall, Some(HealthState::Critical));
        assert_eq!(
            snapshot.qos.unwrap().client_health,
            Some(HealthStateMsg::Critical)
        );
    }

    #[test]
    fn unavailable_smoke_metrics_remain_absent() {
        let telemetry = ClientTelemetry::default();
        let mut window = telemetry.window(0);
        let (snapshot, health, _) = telemetry.snapshot(&mut window, None, 5_000, 60, 0);
        let qos = snapshot.qos.unwrap();
        assert_eq!(qos.frames_received, None);
        assert_eq!(qos.frames_decoded, None);
        assert_eq!(qos.frames_presented, None);
        assert_eq!(qos.frames_dropped, None);
        assert_eq!(qos.decode_time_ms, None);
        assert_eq!(qos.display_time_ms, None);
        assert_eq!(qos.input_send_time_ms, None);
        assert_eq!(qos.client_health, None);
        assert_eq!(health.overall, None);
    }

    #[test]
    fn further_windows_count_as_presented_in_a_multi_window_session() {
        // Seen live: two monitors decoded, only the root window counted,
        // every session critical with 40-89 % "unpresented".
        let telemetry = warmed_telemetry();
        let mut window = telemetry.window(0);
        telemetry.record_media(40, 40, 0, 0, Duration::from_millis(2));
        // The further window's frames are counted with the root's next
        // look ([`PresentationPass`]).
        for _ in 0..20 {
            telemetry.record_frames_presented(1);
            telemetry.record_presented(Duration::from_millis(1));
        }
        telemetry.record_frames_presented(0);
        let (_, _, sample) = telemetry.snapshot(&mut window, None, 5_000, 30, 0);
        assert_eq!(sample.frames_presented, Some(40));
        assert_eq!(arcen_telemetry::unpresented_basis_points(&sample), Some(0));
    }

    /// Thirty frames a second for twenty seconds, reported as each is
    /// presented, and the same stream reported in 1.175 s batches (as the
    /// macOS Deck once did with its log): every five-second window
    /// balances either way, because decoded frames are counted up to the
    /// same look that counted the presents.
    #[test]
    fn presents_reported_as_observed_balance_every_window() {
        let telemetry = warmed_telemetry();
        telemetry.record_presenter_frames(1, 0, true);
        let mut window = telemetry.window(0);
        let batched = warmed_telemetry();
        batched.record_presenter_frames(1, 0, true);
        let mut batched_window = batched.window(0);
        let (mut decoded, mut pending_batch) = (0_u64, 0_u64);
        for frame in 1..=600_u64 {
            let at_ms = frame * 1_000 / 30;
            decoded += 1;
            telemetry.record_media(decoded, decoded, 0, 0, Duration::from_millis(2));
            telemetry.record_presenter_frames(1, 0, true);
            batched.record_media(decoded, decoded, 0, 0, Duration::from_millis(2));
            pending_batch += 1;
            if at_ms % 1_175 < 1_000 / 30 {
                batched.record_presenter_frames(pending_batch, 0, true);
                pending_batch = 0;
            }
            if at_ms % 5_000 == 0 {
                let (_, health, sample) = telemetry.snapshot(&mut window, None, at_ms, 30, 0);
                assert_eq!(sample.frames_decoded, sample.frames_presented);
                assert_eq!(health.client_experience.state, Some(HealthState::Ok));
                let (_, health, sample) = batched.snapshot(&mut batched_window, None, at_ms, 30, 0);
                assert_eq!(sample.frames_decoded, sample.frames_presented);
                assert_eq!(health.client_experience.state, Some(HealthState::Ok));
            }
        }
    }

    /// One simulated Deck: the source sends `fps` frames a second, the
    /// media worker decodes each at once, and every `pass_ms` the UI takes
    /// the presenters' outcomes, which confirm frames `lag` frames behind
    /// the newest decoded (`present` says how many of them reached the
    /// glass). A health snapshot every five seconds, off the passes' phase,
    /// against a 60 fps target.
    struct Simulated {
        telemetry: ClientTelemetry,
        window: TelemetryWindow,
        decoded: u64,
        confirmed_through: u64,
    }

    impl Simulated {
        fn new() -> Self {
            let telemetry = warmed_telemetry();
            telemetry.record_presenter_frames(1, 0, true);
            let window = telemetry.window(0);
            Self {
                telemetry,
                window,
                decoded: 0,
                confirmed_through: 0,
            }
        }

        /// Runs `windows` five-second windows; returns each window's
        /// sample, health and the frames decoded in it by the old rule
        /// (everything up to the snapshot).
        fn run(
            &mut self,
            windows: u64,
            fps: u64,
            pass_ms: u64,
            lag: u64,
            present: impl Fn(u64) -> u64,
        ) -> Vec<(QosSample, HealthAssessment, u64)> {
            let mut out = Vec::new();
            let mut raw_at_snapshot = self.decoded;
            let start_ms = self.window.timestamp_ms;
            let mut next_pass = start_ms + pass_ms;
            let mut next_snapshot = start_ms + 5_000;
            let end_ms = start_ms + windows * 5_000;
            let mut next_frame = 0_u64;
            for at_ms in start_ms + 1..=end_ms {
                while (start_ms + next_frame * 1_000 / fps) < at_ms {
                    next_frame += 1;
                    self.decoded += 1;
                    self.telemetry.record_media(
                        self.decoded,
                        self.decoded,
                        0,
                        0,
                        Duration::from_millis(2),
                    );
                }
                if at_ms == next_pass {
                    next_pass += pass_ms;
                    let through = self.decoded.saturating_sub(lag);
                    let resolved = through.saturating_sub(self.confirmed_through);
                    self.confirmed_through = through;
                    let shown = present(resolved).min(resolved);
                    self.telemetry.record_presenter_superseded(0);
                    self.telemetry.record_presenter_frames(shown, 0, true);
                }
                if at_ms == next_snapshot {
                    next_snapshot += 5_000;
                    let (_, health, sample) =
                        self.telemetry
                            .snapshot(&mut self.window, None, at_ms + 7, 60, 0);
                    out.push((sample, health, self.decoded - raw_at_snapshot));
                    raw_at_snapshot = self.decoded;
                }
            }
            out
        }
    }

    /// The live Windows Deck at a steady 60 fps: its UI takes the
    /// presenters' outcomes about four times a second, so they arrive a
    /// dozen frames at a time. Counted against everything decoded up to
    /// the snapshot, two windows in three read 295 of 300 presented
    /// ("Degraded, unpresented 100") and the next 309. Counted up to the
    /// same look, every window balances.
    #[test]
    fn smooth_sixty_fps_seen_in_batches_is_healthy_every_window() {
        let mut deck = Simulated::new();
        let windows = deck.run(12, 60, 233, 2, |frames| frames);
        let mut old_rule_alarms = 0;
        for (sample, health, raw_decoded) in &windows[1..] {
            assert_eq!(arcen_telemetry::unpresented_basis_points(sample), Some(0));
            assert_eq!(health.client_experience.state, Some(HealthState::Ok));
            assert!(sample.fps_actual.is_some_and(|fps| fps >= 57));
            let old = QosSample {
                frames_decoded: Some(*raw_decoded),
                ..*sample
            };
            old_rule_alarms +=
                usize::from(arcen_telemetry::unpresented_basis_points(&old) >= Some(50));
        }
        assert!(old_rule_alarms > 0, "the batched looks misattribute frames");
        let decoded: u64 = windows
            .iter()
            .filter_map(|(s, _, _)| s.frames_decoded)
            .sum();
        let presented: u64 = windows
            .iter()
            .filter_map(|(s, _, _)| s.frames_presented)
            .sum();
        assert!(
            decoded.abs_diff(presented) <= 2 + 1,
            "{decoded} vs {presented}"
        );
    }

    /// #466: a smooth 60 fps stream whose presents wait a varying number
    /// of frames for the DXGI statistics: two at one look, a dozen at the
    /// next. Counted to the look, a window that ended with more frames in
    /// flight than it started with read the difference as unpresented
    /// (degraded at 50 basis points). Counting the frames in flight at each
    /// look into the window that learns their outcome balances every window.
    #[test]
    fn frames_still_in_flight_at_a_look_count_in_the_next_window() {
        let run = |report_in_flight: bool| {
            let telemetry = warmed_telemetry();
            telemetry.record_presenter_frames(1, 0, true);
            let mut window = telemetry.window(0);
            let (mut decoded, mut presented) = (0_u64, 0_u64);
            let mut worst = 0;
            for look in 1..=60_u64 {
                decoded += 15;
                telemetry.record_media(decoded, decoded, 0, 0, Duration::from_millis(2));
                // Statistics trail by 2 frames, by 12 at every tenth look.
                let in_flight = if look % 10 == 5 { 12 } else { 2 };
                let shown = decoded - in_flight - presented;
                presented += shown;
                telemetry.record_presenter_superseded(0);
                if report_in_flight {
                    telemetry.note_frames_in_flight(in_flight);
                }
                telemetry.record_presenter_frames(shown, 0, true);
                if look % 5 == 0 {
                    // Every other window ends at a look with 12 in flight.
                    let (_, _, sample) = telemetry.snapshot(&mut window, None, look * 250, 60, 0);
                    worst =
                        worst.max(arcen_telemetry::unpresented_basis_points(&sample).unwrap_or(0));
                }
            }
            worst
        };
        assert!(run(false) >= 50, "the old count reads the lag as lost");
        assert_eq!(run(true), 0);
    }

    /// A resumed session's media worker counts decoded frames again from
    /// zero on the same telemetry. The look after the reset follows the new
    /// count (only an in-flight dip is held at the last look), so later
    /// windows still judge what was decoded, and a presenter that loses
    /// frames still reads as losing them.
    #[test]
    fn a_resumed_session_counting_from_zero_is_judged_on_its_frames() {
        let telemetry = warmed_telemetry();
        telemetry.record_media(90_000, 90_000, 0, 0, Duration::from_millis(2));
        telemetry.note_frames_in_flight(3);
        telemetry.record_presenter_frames(89_997, 0, true);
        let mut window = telemetry.window(0);

        // Resume: the new worker's counts start again.
        telemetry.record_media(300, 300, 0, 0, Duration::from_millis(2));
        telemetry.note_frames_in_flight(2);
        telemetry.record_presenter_frames(298, 0, true);
        let _ = telemetry.snapshot(&mut window, None, 5_000, 60, 0);

        telemetry.record_media(600, 600, 0, 0, Duration::from_millis(2));
        telemetry.note_frames_in_flight(2);
        // A presenter that showed 240 of the 300 frames decoded since.
        telemetry.record_presenter_frames(240, 0, true);
        let (_, _, sample) = telemetry.snapshot(&mut window, None, 10_000, 60, 0);
        // 300 decoded since the last window, 2 of them still in flight.
        assert_eq!(sample.frames_decoded, Some(298));
        assert!(arcen_telemetry::unpresented_basis_points(&sample) >= Some(1_000));
    }

    /// Frames decoded but never shown still read as lost, however the
    /// looks are batched: a presenter that shows nine in ten, and one that
    /// shows nothing while the UI keeps looking.
    #[test]
    fn a_genuine_presentation_stall_is_still_degraded_or_critical() {
        let mut deck = Simulated::new();
        let lossy = deck.run(4, 60, 233, 2, |frames| frames * 9 / 10);
        for (sample, health, _) in &lossy[1..] {
            assert!(arcen_telemetry::unpresented_basis_points(sample) >= Some(500));
            assert_eq!(health.client_experience.state, Some(HealthState::Critical));
        }
        let stalled = deck.run(4, 60, 233, 2, |_| 0);
        for (sample, health, _) in &stalled[1..] {
            assert_eq!(sample.frames_presented, Some(0));
            // All but the two frames a window allows in flight.
            assert!(arcen_telemetry::unpresented_basis_points(sample) >= Some(9_900));
            // The first stalled windows are a short stall's grace
            // (`snapshot`); the state never reads Ok.
            assert!(health.client_experience.state >= Some(HealthState::Degraded));
        }
        assert_eq!(
            stalled
                .last()
                .and_then(|(_, health, _)| health.client_experience.state),
            Some(HealthState::Critical)
        );
    }

    /// #478: a minimised or hidden window shows nothing, so its presenters
    /// skip every frame. Judged, it read about 100 % "unpresented" and an
    /// fps stall (critical after a few windows). Told the video is hidden,
    /// the Deck judges no presentation for those windows and says so with
    /// absent presentation facts, while a window it can be seen in again is
    /// judged as ever.
    #[test]
    fn a_hidden_video_is_neither_unpresented_nor_a_stall() {
        let mut deck = Simulated::new();
        let shown = deck.run(2, 60, 233, 2, |frames| frames);
        deck.telemetry.note_video_hidden(true);
        let hidden = deck.run(4, 60, 233, 2, |_| 0);
        assert!(deck.window.video_hidden());
        for (sample, health, _) in &hidden {
            assert_eq!(sample.frames_presented, None);
            assert_eq!(sample.frames_superseded, None);
            assert_eq!(sample.frames_submitted_untimed, None);
            assert_eq!(sample.fps_actual, None);
            assert!(sample.frames_decoded >= Some(290), "decoding still counts");
            assert_eq!(arcen_telemetry::unpresented_basis_points(sample), None);
            assert!(
                health
                    .client_experience
                    .state
                    .is_none_or(|state| state == HealthState::Ok),
                "{health:?}"
            );
        }
        // What the Pier receives carries no presentation to judge.
        let (snapshot, _, _) = deck
            .telemetry
            .snapshot(&mut deck.window, None, 30_001, 60, 0);
        let qos = snapshot.qos.expect("qos");
        assert_eq!(qos.frames_presented, None);
        assert_eq!(qos.client_health, None);

        // Shown again: the window it shows in was hidden at its start and
        // is not judged; the next one is, as before it was hidden.
        deck.telemetry.note_video_hidden(false);
        let again = deck.run(3, 60, 233, 2, |frames| frames);
        assert_eq!(again[0].0.frames_presented, None);
        assert!(!deck.window.video_hidden());
        for (sample, health, _) in shown[1..].iter().chain(&again[1..]) {
            assert!(sample.frames_presented >= Some(290), "{sample:?}");
            assert_eq!(arcen_telemetry::unpresented_basis_points(sample), Some(0));
            assert_eq!(health.client_experience.state, Some(HealthState::Ok));
        }
    }

    /// Hidden only for a moment inside a window: that window is not judged,
    /// and neither window around it is affected.
    #[test]
    fn a_window_hidden_for_a_moment_is_not_judged() {
        let telemetry = warmed_telemetry();
        let mut window = telemetry.window(0);
        telemetry.record_media(300, 300, 0, 0, Duration::from_millis(2));
        telemetry.record_presenter_frames(300, 0, true);
        let (_, _, first) = telemetry.snapshot(&mut window, None, 5_000, 60, 0);
        assert_eq!(first.frames_presented, Some(300));
        assert!(!window.video_hidden());

        telemetry.note_video_hidden(true);
        telemetry.note_video_hidden(false);
        telemetry.record_media(600, 600, 0, 0, Duration::from_millis(2));
        telemetry.record_presenter_frames(150, 0, true);
        let (_, health, second) = telemetry.snapshot(&mut window, None, 10_000, 60, 0);
        assert!(window.video_hidden());
        assert_eq!(second.frames_presented, None);
        assert_eq!(second.fps_actual, None);
        assert_eq!(health.client_experience.state, None);

        telemetry.record_media(900, 900, 0, 0, Duration::from_millis(2));
        telemetry.record_presenter_frames(300, 0, true);
        let (_, _, third) = telemetry.snapshot(&mut window, None, 15_000, 60, 0);
        assert!(!window.video_hidden());
        assert_eq!(third.frames_presented, Some(300));
    }

    /// A two-monitor session on a mostly still desktop, as in the field
    /// (#497): the further window cannot be seen and presents none of its
    /// monitor's frames. Not told, the Deck reads two in five frames as lost
    /// and goes critical; told, those frames leave the judgement and the
    /// root's are judged alone: healthy while it presents them, a stall
    /// when it stops.
    #[test]
    fn a_hidden_further_window_leaves_the_root_judged() {
        // Two frames a second per monitor over a five-second window.
        let window_of = |telemetry: &ClientTelemetry,
                         window: &mut TelemetryWindow,
                         n: u64,
                         hidden: u64,
                         root_presented: u64| {
            telemetry.record_media(20 * n, 20 * n, 0, 0, Duration::from_millis(2));
            telemetry.record_hidden_window_frames(hidden, 0);
            telemetry.record_presenter_frames(root_presented, 0, true);
            telemetry.snapshot(window, None, 5_000 * n, 60, 0)
        };

        let telemetry = warmed_telemetry();
        let mut window = telemetry.window(0);
        let (_, health, sample) = window_of(&telemetry, &mut window, 1, 0, 10);
        assert_eq!(
            arcen_telemetry::unpresented_basis_points(&sample),
            Some(4_000)
        );
        assert_eq!(health.client_experience.state, Some(HealthState::Critical));

        let telemetry = warmed_telemetry();
        let mut window = telemetry.window(0);
        for n in 1..=3 {
            let (_, health, sample) = window_of(&telemetry, &mut window, n, 10, 10);
            assert_eq!(sample.frames_decoded, Some(10), "the root's frames alone");
            assert_eq!(sample.frames_presented, Some(10));
            assert_eq!(sample.fps_content, Some(2));
            assert_eq!(arcen_telemetry::unpresented_basis_points(&sample), Some(0));
            assert_eq!(health.client_experience.state, Some(HealthState::Ok));
        }
        // The window being watched stalls while the other is hidden: still
        // reported, as a stall.
        let (_, health, sample) = window_of(&telemetry, &mut window, 4, 10, 0);
        assert_eq!(sample.frames_decoded, Some(10));
        assert_eq!(sample.fps_actual, Some(0));
        assert!(
            health.client_experience.state >= Some(HealthState::Degraded),
            "{health:?}"
        );
        assert_eq!(
            health.client_experience.dominant_cause,
            Some(arcen_telemetry::HealthCause::Fps)
        );

        // Moving content: the root presents a third of its frames while the
        // other window is hidden. Unpresented, judged on the root's alone.
        let telemetry = warmed_telemetry();
        let mut window = telemetry.window(0);
        telemetry.record_media(300, 300, 0, 0, Duration::from_millis(2));
        telemetry.record_hidden_window_frames(150, 0);
        telemetry.record_presenter_frames(50, 0, true);
        let (_, health, sample) = telemetry.snapshot(&mut window, None, 5_000, 60, 0);
        assert_eq!(sample.frames_decoded, Some(150));
        assert_eq!(
            arcen_telemetry::unpresented_basis_points(&sample),
            Some(6_533)
        );
        assert_eq!(health.client_experience.state, Some(HealthState::Critical));
    }

    /// #497 review: a further window's frames the worker replaced before
    /// the window showed them are hidden, not also superseded. Counted in
    /// both, they stayed excused as superseded and hid the root window's
    /// real losses: 300 root frames, 291 presented, read 0 bp.
    #[test]
    fn hidden_worker_replaced_frames_do_not_excuse_root_losses() {
        let telemetry = warmed_telemetry();
        let mut window = telemetry.window(0);
        // 300 root frames and 30 of the further window's, all 30 replaced
        // by the worker before the layout was committed.
        telemetry.record_media(330, 330, 0, 30, Duration::from_millis(2));
        telemetry.record_hidden_window_frames(30, 30);
        telemetry.record_presenter_frames(291, 0, true);
        let (_, health, sample) = telemetry.snapshot(&mut window, None, 5_000, 60, 0);
        assert_eq!(sample.frames_decoded, Some(300));
        assert_eq!(sample.frames_superseded, Some(0));
        // 9 missed, 2 of them in flight at the boundary: 7 of 300.
        assert_eq!(
            arcen_telemetry::unpresented_basis_points(&sample),
            Some(233)
        );
        assert_eq!(health.client_experience.state, Some(HealthState::Degraded));

        // A new media worker counts from zero; its own replaced frames are
        // superseded as ever.
        telemetry.record_media(10, 10, 0, 1, Duration::from_millis(2));
        assert_eq!(telemetry.frame_counts().frames_superseded, 1);
    }

    /// A further window that never shows a picture is excused only for
    /// its first health window after the layout was committed; then its
    /// frames are owed and the Deck reports them.
    #[test]
    fn a_further_window_that_never_shows_a_picture_is_reported() {
        assert!(further_window_frames_hidden(false, false, None));
        assert!(further_window_frames_hidden(
            true,
            true,
            Some(Duration::from_secs(60))
        ));
        assert!(!further_window_frames_hidden(
            false,
            true,
            Some(Duration::ZERO)
        ));

        let telemetry = warmed_telemetry();
        let mut window = telemetry.window(0);
        let mut states = Vec::new();
        // Each window: 150 root frames, all presented, and 150 for a
        // further window that shows nothing.
        for n in 1..=3_u64 {
            telemetry.record_media(300 * n, 300 * n, 0, 0, Duration::from_millis(2));
            let committed_for = Duration::from_secs(5 * (n - 1));
            if further_window_frames_hidden(false, false, Some(committed_for)) {
                telemetry.record_hidden_window_frames(150, 0);
            }
            telemetry.record_presenter_frames(150, 0, true);
            let (_, health, sample) = telemetry.snapshot(&mut window, None, 5_000 * n, 60, 0);
            states.push((
                arcen_telemetry::unpresented_basis_points(&sample),
                health.client_experience.state,
            ));
        }
        assert_eq!(states[0], (Some(0), Some(HealthState::Ok)));
        for state in &states[1..] {
            assert_eq!(state.1, Some(HealthState::Critical), "{states:?}");
        }
    }

    /// The Pier judges the Deck's sample too, its content rate from
    /// `frames_received`: a hidden further window's moving content is no
    /// content the Deck owed there either, while a stall on the window
    /// being watched still goes critical on the Pier (#497).
    #[cfg(feature = "runtime")]
    #[test]
    fn the_pier_leaves_a_hidden_further_window_out_and_still_sees_a_stall() {
        use arcen_observability::session_health::{ContentEvidence, HostCounters, SessionHealth};

        // Five-second windows: `main` frames of the root's monitor arrive
        // and `presented` of them are shown; the hidden window's monitor
        // moves at ten changes a second.
        let pier_view = |main: u64, presented: u64| {
            let telemetry = warmed_telemetry();
            let mut window = telemetry.window(0);
            let mut pier = SessionHealth::new(QosTargets::default());
            let mut assessed = Vec::new();
            for n in 1..=3 {
                telemetry.record_media((main + 50) * n, (main + 50) * n, 0, 0, Duration::ZERO);
                telemetry.record_hidden_window_frames(50, 0);
                telemetry.record_presenter_frames(presented, 0, true);
                let (snapshot, _, _) = telemetry.snapshot(&mut window, None, 5_000 * n, 60, 0);
                assert_eq!(
                    snapshot.qos.as_ref().and_then(|qos| qos.frames_received),
                    Some(main),
                    "the hidden window's frames are taken out once"
                );
                pier.record_client_at(5_000 * n, Some(snapshot));
                let observation = pier.observe(
                    5_000 * n,
                    60,
                    HostCounters {
                        frames_sent: (main + 50) * n,
                        content: ContentEvidence::Rate(Some(
                            u32::try_from((main + 50) / 5).unwrap(),
                        )),
                        outputs: 2,
                        ..HostCounters::default()
                    },
                );
                assessed.push(observation.assessment.client_experience);
            }
            assessed
        };

        // A still root window (a keepalive a second, all shown).
        for side in pier_view(5, 5) {
            assert_eq!(side.state, Some(HealthState::Ok), "{side:?}");
        }
        // The root window's content moves and nothing of it is shown.
        for side in pier_view(50, 0) {
            assert_eq!(side.state, Some(HealthState::Critical), "{side:?}");
        }
    }

    /// An idle desktop's keepalive a second, seen in batches: healthy.
    #[test]
    fn an_idle_desktop_seen_in_batches_is_healthy() {
        let mut deck = Simulated::new();
        for (sample, health, _) in deck.run(6, 1, 233, 0, |frames| frames) {
            assert_eq!(arcen_telemetry::unpresented_basis_points(&sample), Some(0));
            assert_eq!(health.client_experience.state, Some(HealthState::Ok));
        }
    }

    /// A Deck that stops looking at its presenters is judged on every
    /// frame it decoded: a frozen UI pass is a stall, not a pass.
    #[test]
    fn a_deck_that_stops_looking_still_reads_as_a_stall() {
        let mut deck = Simulated::new();
        let _ = deck.run(2, 60, 233, 2, |frames| frames);
        let stopped = deck.run(4, 60, u64::MAX / 4, 2, |frames| frames);
        for (sample, health, raw_decoded) in &stopped[1..] {
            assert_eq!(sample.frames_decoded, Some(*raw_decoded));
            assert_eq!(sample.frames_presented, Some(0));
            assert!(health.client_experience.state >= Some(HealthState::Degraded));
        }
        assert_eq!(
            stopped
                .last()
                .and_then(|(_, health, _)| health.client_experience.state),
            Some(HealthState::Critical)
        );
    }

    /// Match My Layout on two displays at 60 fps: the further window
    /// reports each frame as it presents it (every media wake), the root's
    /// outcomes arrive a dozen frames at a time. Only the root's looks mark
    /// the decoded count; a look marked at a further window's report counted
    /// root frames nobody had looked for yet, and a smooth session read up
    /// to 14 of 600 frames unpresented ("Degraded") in some windows.
    #[test]
    fn further_window_reports_between_root_looks_keep_every_window_balanced() {
        let telemetry = warmed_telemetry();
        telemetry.record_presenter_frames(1, 0, true);
        let mut window = telemetry.window(0);
        let (mut decoded, mut root_decoded, mut root_confirmed) = (0_u64, 0_u64, 0_u64);
        let mut secondary_pending = 0_u64;
        let mut next_pass = 233_u64;
        let mut next_snapshot = 5_007_u64;
        let mut samples = Vec::new();
        let mut next_frame = 0_u64;
        for at_ms in 1..=60_000_u64 {
            // One frame per display every 1/60 s.
            while next_frame * 1_000 / 60 < at_ms {
                next_frame += 1;
                decoded += 2;
                root_decoded += 1;
                telemetry.record_media(decoded, decoded, 0, 0, Duration::from_millis(2));
                // The further window shows the frame decoded before.
                telemetry.record_frames_presented(secondary_pending);
                secondary_pending = 1;
            }
            if at_ms == next_pass {
                next_pass += 233;
                let through = root_decoded.saturating_sub(2);
                telemetry.record_presenter_superseded(0);
                telemetry.record_presenter_frames(through - root_confirmed, 0, true);
                root_confirmed = through;
            }
            if at_ms == next_snapshot {
                next_snapshot += 5_000;
                let (_, health, sample) = telemetry.snapshot(&mut window, None, at_ms, 60, 0);
                samples.push((sample, health));
            }
        }
        for (sample, health) in &samples[1..] {
            assert!(
                sample
                    .frames_decoded
                    .is_some_and(|frames| (560..=640).contains(&frames)),
                "{sample:?}"
            );
            assert_eq!(arcen_telemetry::unpresented_basis_points(sample), Some(0));
            assert_eq!(health.client_experience.state, Some(HealthState::Ok));
        }
    }

    /// The lab's Windows Deck: frame statistics confirm frames, then stop
    /// (its window flipped independently) while it goes on presenting 60
    /// frames a second; each present resolves unconfirmed at the shared
    /// deadline. Shown with their time unknown, they count as presented
    /// while the statistics are not live. Taken as superseded for good (the
    /// latch once set), the stream read 0 fps: "Critical".
    #[test]
    fn presents_without_statistics_count_while_the_statistics_are_not_live() {
        use crate::present::confirmation::PresentStatisticsLive;
        let live_telemetry = warmed_telemetry();
        let latched_telemetry = warmed_telemetry();
        let mut live = PresentStatisticsLive::default();
        let mut latched = false;
        let mut live_window = live_telemetry.window(0);
        let mut latched_window = latched_telemetry.window(0);
        let (mut decoded, mut resolved) = (0_u64, 0_u64);
        let mut states = (Vec::new(), Vec::new());
        for pass in 1..=130_u64 {
            let at_ms = pass * 233;
            decoded = at_ms * 60 / 1_000;
            // Confirmed for six seconds; then unconfirmed, a second late.
            let through = if at_ms <= 6_000 {
                decoded.saturating_sub(2)
            } else {
                decoded.saturating_sub(60)
            };
            let batch = through.saturating_sub(resolved);
            resolved = through;
            let (confirmed, unconfirmed) = if at_ms <= 6_000 {
                (batch, 0)
            } else {
                (0, batch)
            };
            for (telemetry, ever) in [
                (&live_telemetry, live.observe(confirmed, unconfirmed)),
                (&latched_telemetry, {
                    latched |= confirmed > 0;
                    latched
                }),
            ] {
                telemetry.record_media(decoded, decoded, 0, 0, Duration::from_millis(2));
                telemetry.record_presenter_superseded(0);
                telemetry.record_presenter_frames(confirmed, unconfirmed, ever);
            }
            if pass % 21 == 0 {
                let (_, health, sample) =
                    live_telemetry.snapshot(&mut live_window, None, at_ms + 7, 60, 0);
                states.0.push((sample, health));
                let (_, health, _) =
                    latched_telemetry.snapshot(&mut latched_window, None, at_ms + 7, 60, 0);
                states.1.push(health.client_experience.state);
            }
        }
        assert!(decoded > 1_800);
        // From the first whole window after the statistics stopped.
        for (sample, health) in &states.0[2..] {
            assert!(sample.fps_actual.is_some_and(|fps| fps >= 57), "{sample:?}");
            assert_eq!(arcen_telemetry::unpresented_basis_points(sample), Some(0));
            assert_eq!(health.client_experience.state, Some(HealthState::Ok));
        }
        assert_eq!(states.1.last(), Some(&Some(HealthState::Critical)));
    }

    /// Frames the worker replaced before a presenter took them are counted
    /// with the frames decoded at the same look: handled, and the window
    /// balances.
    #[test]
    fn worker_superseded_frames_are_counted_at_the_same_look() {
        let telemetry = warmed_telemetry();
        telemetry.record_presenter_frames(1, 0, true);
        let mut window = telemetry.window(0);
        // 300 decoded, 4 of them replaced in the worker's slot; the UI
        // looked after 296 were shown; 12 more decoded (2 replaced) since.
        telemetry.record_media(300, 300, 0, 4, Duration::from_millis(2));
        telemetry.record_presenter_frames(296, 0, true);
        telemetry.record_media(312, 312, 0, 6, Duration::from_millis(2));
        let (_, health, sample) = telemetry.snapshot(&mut window, None, 5_000, 60, 0);
        assert_eq!(sample.frames_decoded, Some(300));
        assert_eq!(sample.frames_superseded, Some(4));
        assert_eq!(arcen_telemetry::unpresented_basis_points(&sample), Some(0));
        assert_eq!(health.client_experience.state, Some(HealthState::Ok));
        // The next look counts the rest.
        telemetry.record_presenter_frames(10, 0, true);
        let (_, _, sample) = telemetry.snapshot(&mut window, None, 10_000, 60, 0);
        assert_eq!(sample.frames_decoded, Some(12));
        assert_eq!(sample.frames_superseded, Some(2));
        assert_eq!(sample.frames_presented, Some(10));
    }

    /// What is genuinely lost still raises the alarm, and a presenter that
    /// confirms nothing still reads as a stall.
    #[test]
    fn real_loss_and_a_silent_presenter_are_still_reported() {
        let telemetry = warmed_telemetry();
        telemetry.record_presenter_frames(1, 0, true);
        let mut window = telemetry.window(0);
        telemetry.record_media(150, 150, 0, 0, Duration::from_millis(2));
        telemetry.record_presenter_frames(130, 0, true);
        let (_, health, sample) = telemetry.snapshot(&mut window, None, 5_000, 30, 0);
        assert_eq!(sample.frames_decoded, Some(150));
        assert_eq!(health.client_experience.state, Some(HealthState::Critical));
        assert_eq!(
            health.client_experience.dominant_cause,
            Some(arcen_telemetry::HealthCause::Loss)
        );

        let mut decoded = 150;
        let mut last = None;
        for step in 2..=4_u64 {
            decoded += 150;
            telemetry.record_media(decoded, decoded, 0, 0, Duration::from_millis(2));
            telemetry.record_presenter_frames(0, 150, true);
            let (_, health, sample) = telemetry.snapshot(&mut window, None, step * 5_000, 30, 0);
            assert_eq!(sample.fps_actual, Some(0));
            last = health.client_experience.state;
        }
        assert_eq!(last, Some(HealthState::Critical));
    }

    #[test]
    fn startup_warmup_suppresses_client_fps_only() {
        let telemetry = ClientTelemetry::default();
        let mut window = telemetry.window(0);
        telemetry.record_media(1, 1, 0, 0, Duration::from_millis(2));
        let (_, health, sample) = telemetry.snapshot(&mut window, None, 5_000, 60, 0);
        assert!(sample.fps_warmup);
        assert_ne!(
            health.client_experience.dominant_cause,
            Some(arcen_telemetry::HealthCause::Fps)
        );
    }

    #[test]
    fn windowed_fps_stall_transitions_ok_degraded_critical_with_hysteresis() {
        let telemetry = warmed_telemetry();
        let mut window = telemetry.window(0);
        let mut tracker = arcen_telemetry::HealthTracker::default();

        telemetry.record_media(300, 300, 0, 0, Duration::from_millis(2));
        for _ in 0..300 {
            telemetry.record_presented(Duration::from_millis(1));
        }
        let (_, first, sample) = telemetry.snapshot(&mut window, None, 5_000, 60, 0);
        assert_eq!(sample.frames_decoded, Some(300));
        assert_eq!(sample.frames_presented, Some(300));
        assert_eq!(sample.fps_actual, Some(60));
        assert!(tracker.update(5_000, &first).unwrap().is_none());

        telemetry.record_media(600, 600, 0, 0, Duration::from_millis(2));
        for _ in 0..300 {
            telemetry.record_presented(Duration::from_millis(1));
        }
        let (_, healthy, _) = telemetry.snapshot(&mut window, None, 10_000, 60, 0);
        assert_eq!(
            tracker.update(10_000, &healthy).unwrap().unwrap().current,
            HealthState::Ok
        );

        let (_, stalled_one, sample) = telemetry.snapshot(&mut window, None, 15_000, 60, 0);
        assert_eq!(sample.fps_actual, Some(0));
        assert_eq!(stalled_one.overall, Some(HealthState::Degraded));
        assert!(tracker.update(15_000, &stalled_one).unwrap().is_none());
        let (_, stalled_two, _) = telemetry.snapshot(&mut window, None, 20_000, 60, 0);
        assert_eq!(
            tracker
                .update(20_000, &stalled_two)
                .unwrap()
                .unwrap()
                .current,
            HealthState::Degraded
        );
        let (_, stalled_three, _) = telemetry.snapshot(&mut window, None, 25_000, 60, 0);
        assert_eq!(stalled_three.overall, Some(HealthState::Critical));
        assert!(tracker.update(25_000, &stalled_three).unwrap().is_none());
        let (_, stalled_four, _) = telemetry.snapshot(&mut window, None, 30_000, 60, 0);
        assert_eq!(
            tracker
                .update(30_000, &stalled_four)
                .unwrap()
                .unwrap()
                .current,
            HealthState::Critical
        );
    }

    #[test]
    fn a_still_desktop_presenting_every_keepalive_is_healthy() {
        // The reported false alarm: a mostly idle desktop arrives at a few
        // frames a second against a target of thirty, all of them presented.
        let telemetry = warmed_telemetry();
        let mut window = telemetry.window(0);
        let mut tracker = arcen_telemetry::HealthTracker::default();
        let mut received = 0;
        for step in 1..=4_u64 {
            received += 15;
            telemetry.record_media(received, received, 0, 0, Duration::from_millis(2));
            for _ in 0..15 {
                telemetry.record_presented(Duration::from_millis(1));
            }
            let (_, health, sample) = telemetry.snapshot(&mut window, None, step * 5_000, 30, 0);
            assert_eq!(sample.fps_actual, Some(3));
            assert_eq!(sample.fps_content, Some(3));
            assert_eq!(health.client_experience.state, Some(HealthState::Ok));
            if let Some(transition) = tracker.update(step * 5_000, &health).unwrap() {
                assert_eq!(transition.current, HealthState::Ok);
            }
        }
        // Presenting far fewer than arrived is still the client's shortfall.
        telemetry.record_media(
            received + 150,
            received + 150,
            0,
            0,
            Duration::from_millis(2),
        );
        for _ in 0..50 {
            telemetry.record_presented(Duration::from_millis(1));
        }
        let (_, health, _) = telemetry.snapshot(&mut window, None, 25_000, 30, 0);
        assert_eq!(
            health.client_experience.dominant_cause,
            Some(arcen_telemetry::HealthCause::Fps)
        );
        assert_eq!(health.client_experience.state, Some(HealthState::Critical));
    }

    #[test]
    fn heartbeat_sample_and_session_summary_use_real_aggregates() {
        let telemetry = ClientTelemetry::default();
        let mut window = telemetry.window(0);
        telemetry.record_media(120, 120, 4, 0, Duration::from_millis(2));
        for _ in 0..120 {
            telemetry.record_presented(Duration::from_millis(1));
        }
        telemetry.record_rtt(Duration::from_millis(20));
        telemetry.record_rtt(Duration::from_millis(40));
        telemetry.record_reconnect();
        let (_, health, sample) = telemetry.snapshot(&mut window, None, 2_000, 60, 3);
        assert_eq!(sample.heartbeat_misses, Some(3));
        assert_eq!(health.overall, Some(HealthState::Critical));
        // One critical window is not the session's state until it commits.
        assert_eq!(telemetry.summary(Duration::from_secs(2)).worst_health, None);
        telemetry.record_committed_health(Some(HealthState::Ok));
        telemetry.record_committed_health(Some(HealthState::Critical));
        telemetry.record_committed_health(Some(HealthState::Ok));

        let summary = telemetry.summary(Duration::from_secs(2));
        assert_eq!(summary.frames_decoded, 120);
        assert_eq!(summary.frames_dropped, 4);
        assert_eq!(summary.avg_fps, 60);
        assert_eq!(summary.avg_rtt_ms, 30);
        assert_eq!(summary.worst_health, Some(HealthState::Critical));
        assert_eq!(summary.reconnects, 1);
    }

    #[test]
    fn presenter_frames_count_untimestamped_ones_only_until_a_timestamp_arrives() {
        let telemetry = ClientTelemetry::default();
        telemetry.record_presenter_frames(0, 0, false);
        assert_eq!(telemetry.counters().2, 0);
        assert!(!telemetry.presentation_observed.load(Ordering::Acquire));
        telemetry.record_presenter_frames(0, 30, false);
        assert_eq!(telemetry.counters().2, 30);
        telemetry.record_presenter_frames(20, 10, true);
        assert_eq!(telemetry.counters().2, 50);
        assert!(telemetry.presentation_observed.load(Ordering::Acquire));
        assert!(telemetry.summary(Duration::from_secs(10)).avg_fps > 0);
    }

    /// The live macOS Deck on a still desktop: keepalives handed to the
    /// compositor, most returned without a presentation time. They are
    /// superseded, not lost, and the window is not a stall.
    #[test]
    fn untimestamped_keepalives_on_a_still_desktop_are_superseded_not_lost() {
        let telemetry = warmed_telemetry();
        telemetry.record_presenter_frames(1, 0, true);
        let mut window = telemetry.window(0);
        let mut decoded = 0;
        for (step, confirmed) in (1..=4_u64).zip([0, 1, 0, 2]) {
            decoded += 5;
            telemetry.record_media(decoded, decoded, 0, 0, Duration::from_millis(2));
            telemetry.record_presenter_frames(confirmed, 5 - confirmed, true);
            let (snapshot, health, sample) =
                telemetry.snapshot(&mut window, None, step * 5_000, 60, 0);
            assert_eq!(sample.frames_superseded, Some(5 - confirmed));
            assert_eq!(sample.frames_submitted_untimed, Some(5 - confirmed));
            let qos = snapshot.qos.unwrap();
            assert_eq!(qos.frames_superseded, Some(5 - confirmed));
            assert_eq!(qos.frames_submitted_untimed, Some(5 - confirmed));
            assert_eq!(health.client_experience.state, Some(HealthState::Ok));
        }
        // A busy window on bunched arrivals: the newest-wins queue dropped
        // eight for newer frames and the worker replaced two.
        decoded += 300;
        telemetry.record_media(decoded, decoded, 0, 2, Duration::from_millis(2));
        telemetry.record_presenter_superseded(8);
        telemetry.record_presenter_frames(288, 2, true);
        let (_, health, sample) = telemetry.snapshot(&mut window, None, 25_000, 60, 0);
        assert_eq!(sample.frames_superseded, Some(12));
        assert_eq!(sample.frames_submitted_untimed, Some(2));
        assert_eq!(arcen_telemetry::unpresented_basis_points(&sample), Some(0));
        assert_eq!(health.client_experience.state, Some(HealthState::Ok));
    }

    /// A presenter that stopped on a still desktop: the media worker keeps
    /// replacing its slot with each keepalive, nothing reaches the
    /// compositor. Replaced frames are no proof of life: the window is a
    /// stall, critical once the stall outlasts the start-up grace.
    #[test]
    fn a_dead_presenter_on_a_still_desktop_is_a_stall() {
        let telemetry = warmed_telemetry();
        telemetry.record_presenter_frames(1, 0, true);
        let mut window = telemetry.window(0);
        let mut states = Vec::new();
        for step in 1..=3_u64 {
            telemetry.record_media(step * 5, step * 5, 0, step * 5, Duration::from_millis(2));
            let (_, health, sample) = telemetry.snapshot(&mut window, None, step * 5_000, 60, 0);
            assert_eq!(sample.frames_superseded, Some(5));
            assert_eq!(sample.frames_submitted_untimed, Some(0));
            states.push(health.client_experience.state);
        }
        assert_eq!(states.last(), Some(&Some(HealthState::Critical)));
    }
}
