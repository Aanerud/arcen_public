// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A deterministic microphone for headless smoke tests.
//!
//! [`ToneMicrophone`] stands in for platform capture: it opens no device,
//! asks for no permission and records no room. It delivers a fixed
//! [`TONE_FREQUENCY_HZ`] sine as v1 frames on the 20 ms capture clock, with
//! the same sequence, timestamp, stop and finish behaviour as a platform
//! capture, so a Pier's microphone endpoint can be read back and checked for
//! exactly this tone. Only a smoke command may choose it; a Deck's window and
//! settings never do.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::{
    CapturedMicrophoneFrame, MICROPHONE_V1_FRAME_SAMPLES, MicrophoneCancel, MicrophoneCaptureError,
    MicrophoneFrameSink, MicrophoneStream,
};

/// The tone's frequency, the one a Pier's `probe-microphone` listens for.
/// 960 samples at 48 kHz hold exactly 20 periods, so every frame is the same
/// and the waveform is continuous across frames.
pub const TONE_FREQUENCY_HZ: u32 = arcen_media::audio::tone_check::PROBE_TONE_HZ;
/// The tone's peak, about 12 dB below full scale.
pub const TONE_PEAK: i16 = 8_192;

const SAMPLE_RATE_HZ: u32 = 48_000;
const FRAME_PERIOD: Duration = Duration::from_millis(20);
const STOP_POLL: Duration = Duration::from_millis(5);

/// One frame of the tone.
#[must_use]
pub fn tone_frame() -> [i16; MICROPHONE_V1_FRAME_SAMPLES] {
    let mut samples = [0; MICROPHONE_V1_FRAME_SAMPLES];
    for (index, sample) in (0_u32..).zip(samples.iter_mut()) {
        let phase = std::f64::consts::TAU * f64::from(TONE_FREQUENCY_HZ) * f64::from(index)
            / f64::from(SAMPLE_RATE_HZ);
        // The product lies within ±TONE_PEAK, so the cast cannot truncate.
        #[allow(clippy::cast_possible_truncation)]
        let value = (phase.sin() * f64::from(TONE_PEAK)).round() as i16;
        *sample = value;
    }
    samples
}

/// A running tone, paced like a capture device.
#[derive(Debug)]
pub struct ToneMicrophone {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ToneMicrophone {
    /// Starts delivering the tone into `sink` until `cancel` is set or
    /// [`MicrophoneStream::stop`] is called.
    ///
    /// # Errors
    ///
    /// [`MicrophoneCaptureError::Cancelled`] when already cancelled;
    /// [`MicrophoneCaptureError::EngineStartFailed`] when no thread starts.
    pub fn start(
        sink: Arc<dyn MicrophoneFrameSink>,
        cancel: MicrophoneCancel,
    ) -> Result<Self, MicrophoneCaptureError> {
        Self::start_paced(sink, cancel, FRAME_PERIOD)
    }

    fn start_paced(
        sink: Arc<dyn MicrophoneFrameSink>,
        cancel: MicrophoneCancel,
        period: Duration,
    ) -> Result<Self, MicrophoneCaptureError> {
        if cancel.is_cancelled() {
            return Err(MicrophoneCaptureError::Cancelled);
        }
        let stop = Arc::clone(&cancel.stop);
        let thread = std::thread::Builder::new()
            .name("arcen-microphone-tone".to_owned())
            .spawn(move || deliver(sink.as_ref(), &cancel, period))
            .map_err(|_| MicrophoneCaptureError::EngineStartFailed)?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl MicrophoneStream for ToneMicrophone {
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for ToneMicrophone {
    fn drop(&mut self) {
        // The thread notices within one poll and ends by itself.
        self.stop.store(true, Ordering::Release);
    }
}

fn deliver(sink: &dyn MicrophoneFrameSink, cancel: &MicrophoneCancel, period: Duration) {
    let started = Instant::now();
    let frame = tone_frame();
    let mut delivered: u32 = 0;
    let mut sequence: u32 = 1;
    let mut timestamp_ms: u32 = 0;
    loop {
        if cancel.is_cancelled() {
            sink.finish(Ok(()));
            return;
        }
        let due = started + period.saturating_mul(delivered);
        let now = Instant::now();
        if now < due {
            std::thread::sleep((due - now).min(STOP_POLL));
            continue;
        }
        sink.push(CapturedMicrophoneFrame {
            samples: frame,
            sequence,
            timestamp_ms,
        });
        delivered = delivered.wrapping_add(1);
        sequence = match sequence.wrapping_add(1) {
            0 => 1,
            next => next,
        };
        timestamp_ms = timestamp_ms.wrapping_add(20);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    type Delivered = (u32, u32, [i16; MICROPHONE_V1_FRAME_SAMPLES]);

    #[derive(Default)]
    struct Recorder {
        frames: Mutex<Vec<Delivered>>,
        finished: Mutex<Vec<Result<(), MicrophoneCaptureError>>>,
    }

    impl MicrophoneFrameSink for Recorder {
        fn push(&self, frame: CapturedMicrophoneFrame) {
            self.frames
                .lock()
                .unwrap()
                .push((frame.sequence, frame.timestamp_ms, frame.samples));
        }

        fn finish(&self, result: Result<(), MicrophoneCaptureError>) {
            self.finished.lock().unwrap().push(result);
        }
    }

    fn cancel() -> MicrophoneCancel {
        MicrophoneCancel {
            stop: Arc::new(AtomicBool::new(false)),
            session_closed: Arc::new(AtomicBool::new(false)),
        }
    }

    fn sink(recorder: &Arc<Recorder>) -> Arc<dyn MicrophoneFrameSink> {
        Arc::clone(recorder) as Arc<dyn MicrophoneFrameSink>
    }

    #[test]
    fn the_frame_is_a_continuous_sine_at_the_tone_frequency() {
        let frame = tone_frame();
        assert_eq!(frame[0], 0);
        assert_eq!(frame[12], TONE_PEAK);
        assert_eq!(frame[36], -TONE_PEAK);
        assert_eq!(frame.iter().max(), Some(&TONE_PEAK));
        assert_eq!(frame.iter().min(), Some(&-TONE_PEAK));
        // Twenty whole periods: the next frame's first sample continues it.
        assert_eq!(frame[..48], frame[912..]);
        let rising = frame
            .windows(2)
            .filter(|pair| pair[0] < 0 && pair[1] >= 0)
            .count();
        assert_eq!(rising, 19);
    }

    #[test]
    fn frames_are_numbered_like_a_capture_and_finish_on_stop() {
        let recorder = Arc::new(Recorder::default());
        let cancel = cancel();
        let mut tone =
            ToneMicrophone::start_paced(sink(&recorder), cancel.clone(), Duration::from_millis(1))
                .unwrap();
        while recorder.frames.lock().unwrap().len() < 4 {
            std::thread::sleep(Duration::from_millis(1));
        }
        tone.stop();
        assert!(cancel.stop.load(Ordering::Acquire));
        let frames = recorder.frames.lock().unwrap();
        for (index, (sequence, timestamp_ms, samples)) in (0_u32..).zip(frames.iter()) {
            assert_eq!(*sequence, index + 1);
            assert_eq!(*timestamp_ms, index * 20);
            assert_eq!(*samples, tone_frame());
        }
        assert_eq!(*recorder.finished.lock().unwrap(), [Ok(())]);
    }

    #[test]
    fn a_closed_session_ends_the_tone_and_a_cancelled_one_never_starts() {
        let recorder = Arc::new(Recorder::default());
        let cancel = cancel();
        let mut tone =
            ToneMicrophone::start_paced(sink(&recorder), cancel.clone(), Duration::from_millis(1))
                .unwrap();
        cancel.session_closed.store(true, Ordering::Release);
        tone.stop();
        assert_eq!(*recorder.finished.lock().unwrap(), [Ok(())]);

        assert_eq!(
            ToneMicrophone::start(sink(&recorder), cancel).err(),
            Some(MicrophoneCaptureError::Cancelled)
        );
    }

    #[test]
    fn frames_are_paced_on_the_capture_clock() {
        let recorder = Arc::new(Recorder::default());
        let started = Instant::now();
        let mut tone = ToneMicrophone::start(sink(&recorder), cancel()).unwrap();
        while recorder.frames.lock().unwrap().len() < 6 {
            std::thread::sleep(Duration::from_millis(2));
        }
        tone.stop();
        // Six frames are due at 0, 20, ... 100 ms, never sooner.
        assert!(started.elapsed() >= Duration::from_millis(100));
    }
}
