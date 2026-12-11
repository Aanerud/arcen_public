// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Whether a recording holds the smoke-test microphone tone.
//!
//! The headless Deck smoke can send a fixed [`PROBE_TONE_HZ`] sine instead of
//! a capture (`arcen_deck_core::microphone::tone`). A Pier's
//! `probe-microphone` records its Arcen Microphone endpoint as a recording
//! application does and feeds the samples here. [`ToneCheck`] splits them into
//! 20 ms blocks and counts, per block, silence, the tone, or other sound. A
//! block holds the tone when the tone's bin carries nearly all of the block's
//! energy, so speech, noise or a different tone never pass, and a level change
//! from encoding does not matter.

/// The smoke-test tone's frequency. Every rate this check accepts holds a
/// whole number of its periods in a 20 ms block.
pub const PROBE_TONE_HZ: u32 = 1_000;

/// A block quieter than this RMS (−60 dBFS) is silence.
const SILENCE_RMS: f64 = 0.001;
/// The share of a block's energy the tone's bin must carry.
const TONE_ENERGY_SHARE: f64 = 0.8;
const BLOCKS_PER_SECOND: u32 = 50;

/// Why a [`ToneCheck`] cannot run at a sample rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToneCheckError {
    /// The rate does not divide into 20 ms blocks or is below twice the tone.
    UnsupportedRate(u32),
}

/// Running 20 ms block classification of one mono recording.
#[derive(Debug, Clone)]
pub struct ToneCheck {
    sample_rate_hz: u32,
    coefficient: f64,
    block: Vec<f32>,
    block_len: usize,
    report: ToneReport,
}

/// What a recording held, by 20 ms block.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ToneReport {
    pub sample_rate_hz: u32,
    pub samples: u64,
    pub blocks: u64,
    pub silent_blocks: u64,
    pub tone_blocks: u64,
    pub other_blocks: u64,
    /// Largest absolute sample, full scale 1.0.
    pub peak: f32,
    /// Largest block RMS among tone blocks, full scale 1.0.
    pub tone_rms: f32,
}

/// The verdict on a recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToneVerdict {
    /// At least the required number of blocks held the tone.
    Heard,
    /// Nothing but silence (or too little sound to judge).
    Silent,
    /// Sound arrived, but not enough of it was the tone.
    NotTheTone,
}

impl ToneCheck {
    /// A check for a recording at `sample_rate_hz`.
    ///
    /// # Errors
    ///
    /// [`ToneCheckError::UnsupportedRate`] unless the rate is a multiple of
    /// 50 Hz and at least twice [`PROBE_TONE_HZ`].
    pub fn new(sample_rate_hz: u32) -> Result<Self, ToneCheckError> {
        if sample_rate_hz % BLOCKS_PER_SECOND != 0 || sample_rate_hz < 2 * PROBE_TONE_HZ {
            return Err(ToneCheckError::UnsupportedRate(sample_rate_hz));
        }
        let block_len = usize::try_from(sample_rate_hz / BLOCKS_PER_SECOND)
            .map_err(|_| ToneCheckError::UnsupportedRate(sample_rate_hz))?;
        let omega = std::f64::consts::TAU * f64::from(PROBE_TONE_HZ) / f64::from(sample_rate_hz);
        Ok(Self {
            sample_rate_hz,
            coefficient: 2.0 * omega.cos(),
            block: Vec::with_capacity(block_len),
            block_len,
            report: ToneReport {
                sample_rate_hz,
                ..ToneReport::default()
            },
        })
    }

    /// Adds mono samples, full scale ±1.0.
    pub fn push(&mut self, samples: &[f32]) {
        for &sample in samples {
            self.report.samples = self.report.samples.saturating_add(1);
            self.report.peak = self.report.peak.max(sample.abs());
            self.block.push(sample);
            if self.block.len() == self.block_len {
                self.classify_block();
                self.block.clear();
            }
        }
    }

    /// The blocks so far; a trailing partial block is not counted.
    #[must_use]
    pub const fn report(&self) -> ToneReport {
        self.report
    }

    #[must_use]
    pub const fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    fn classify_block(&mut self) {
        let (mut previous, mut before) = (0.0_f64, 0.0_f64);
        let mut energy = 0.0_f64;
        for &sample in &self.block {
            let sample = f64::from(sample);
            energy += sample * sample;
            let current = sample + self.coefficient * previous - before;
            before = previous;
            previous = current;
        }
        let bin_power =
            previous * previous + before * before - self.coefficient * previous * before;
        let len = f64::from(u32::try_from(self.block_len).unwrap_or(u32::MAX));
        let rms = (energy / len).sqrt();
        self.report.blocks = self.report.blocks.saturating_add(1);
        if rms < SILENCE_RMS {
            self.report.silent_blocks = self.report.silent_blocks.saturating_add(1);
            return;
        }
        // A whole-period sine on the bin gives 2·|X|² / (N·Σx²) = 1.
        let share = 2.0 * bin_power / (len * energy);
        if share >= TONE_ENERGY_SHARE {
            self.report.tone_blocks = self.report.tone_blocks.saturating_add(1);
            #[allow(clippy::cast_possible_truncation)]
            let rms = rms as f32;
            self.report.tone_rms = self.report.tone_rms.max(rms);
        } else {
            self.report.other_blocks = self.report.other_blocks.saturating_add(1);
        }
    }
}

impl ToneReport {
    /// [`ToneVerdict::Heard`] when at least `min_tone_blocks` blocks held the
    /// tone; otherwise silence or other sound, whichever there was.
    #[must_use]
    pub const fn verdict(&self, min_tone_blocks: u64) -> ToneVerdict {
        if self.tone_blocks >= min_tone_blocks && min_tone_blocks > 0 {
            ToneVerdict::Heard
        } else if self.tone_blocks == 0 && self.other_blocks == 0 {
            ToneVerdict::Silent
        } else {
            ToneVerdict::NotTheTone
        }
    }

    /// The peak in dBFS (`-inf` for digital silence).
    #[must_use]
    pub fn peak_dbfs(&self) -> f32 {
        20.0 * self.peak.log10()
    }

    /// The loudest tone block's RMS in dBFS (`-inf` when there was none).
    #[must_use]
    pub fn tone_rms_dbfs(&self) -> f32 {
        20.0 * self.tone_rms.log10()
    }
}

/// What `probe-microphone` was asked to do, the same on every Pier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeRequest {
    /// How long to record.
    pub seconds: u32,
    /// How much of the recording must be the tone for [`ToneVerdict::Heard`].
    pub min_tone_ms: u32,
}

/// The probe's usage line.
pub const PROBE_USAGE: &str = "probe-microphone [--seconds N (1-600, default 10)] [--min-tone-ms MS (20-600000, default 1000)]";

impl Default for ProbeRequest {
    fn default() -> Self {
        Self {
            seconds: 10,
            min_tone_ms: 1_000,
        }
    }
}

impl ProbeRequest {
    /// Parses the arguments after `probe-microphone`.
    ///
    /// # Errors
    ///
    /// An unknown argument, a missing or out-of-range value, or a minimum
    /// longer than the recording.
    pub fn parse(arguments: &[String]) -> Result<Self, String> {
        let mut request = Self::default();
        let mut arguments = arguments.iter();
        while let Some(argument) = arguments.next() {
            let mut value = |name: &str, range: std::ops::RangeInclusive<u32>| {
                arguments
                    .next()
                    .and_then(|value| value.parse::<u32>().ok())
                    .filter(|value| range.contains(value))
                    .ok_or_else(|| {
                        format!(
                            "{name} needs a number from {} to {}",
                            range.start(),
                            range.end()
                        )
                    })
            };
            match argument.as_str() {
                "--seconds" => request.seconds = value("--seconds", 1..=600)?,
                "--min-tone-ms" => request.min_tone_ms = value("--min-tone-ms", 20..=600_000)?,
                other => return Err(format!("unknown probe-microphone argument: {other}")),
            }
        }
        if u64::from(request.min_tone_ms) > u64::from(request.seconds) * 1_000 {
            return Err("--min-tone-ms is longer than the recording".to_string());
        }
        Ok(request)
    }

    /// How long to record.
    #[must_use]
    pub fn duration(&self) -> std::time::Duration {
        std::time::Duration::from_secs(u64::from(self.seconds))
    }

    /// The tone blocks [`ToneVerdict::Heard`] needs.
    #[must_use]
    pub fn min_tone_blocks(&self) -> u64 {
        u64::from(self.min_tone_ms).div_ceil(u64::from(1_000 / BLOCKS_PER_SECOND))
    }

    /// The probe's result line and its exit status: 0 heard, 3 silent, 4 other
    /// sound. A probe that could not record exits 2 on its own.
    #[must_use]
    pub fn outcome(&self, endpoint: &str, report: &ToneReport) -> (String, i32) {
        let verdict = report.verdict(self.min_tone_blocks());
        let (word, status) = match verdict {
            ToneVerdict::Heard => ("heard", 0),
            ToneVerdict::Silent => ("silent", 3),
            ToneVerdict::NotTheTone => ("not_the_tone", 4),
        };
        let line = format!(
            "probe-microphone endpoint=\"{endpoint}\" verdict={word} tone_hz={PROBE_TONE_HZ} \
             sample_rate_hz={} seconds={} blocks={} tone_blocks={} silent_blocks={} \
             other_blocks={} min_tone_blocks={} peak_dbfs={:.1} tone_rms_dbfs={:.1}",
            report.sample_rate_hz,
            self.seconds,
            report.blocks,
            report.tone_blocks,
            report.silent_blocks,
            report.other_blocks,
            self.min_tone_blocks(),
            report.peak_dbfs(),
            report.tone_rms_dbfs(),
        );
        (line, status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, frequency: f64, peak: f64, samples: usize) -> Vec<f32> {
        (0..samples)
            .map(|index| {
                let t = f64::from(u32::try_from(index).unwrap()) / f64::from(rate);
                #[allow(clippy::cast_possible_truncation)]
                let value = (std::f64::consts::TAU * frequency * t).sin() * peak;
                value as f32
            })
            .collect()
    }

    #[test]
    fn the_tone_is_heard_at_every_supported_rate_and_level() {
        for rate in [16_000, 44_100, 48_000, 96_000] {
            for peak in [0.25, 0.02] {
                let mut check = ToneCheck::new(rate).unwrap();
                check.push(&sine(
                    rate,
                    f64::from(PROBE_TONE_HZ),
                    peak,
                    usize::try_from(rate).unwrap(),
                ));
                let report = check.report();
                assert_eq!(report.blocks, 50, "{rate} Hz");
                assert_eq!(report.tone_blocks, 50, "{rate} Hz at {peak}");
                assert_eq!(report.verdict(25), ToneVerdict::Heard);
            }
        }
    }

    #[test]
    fn silence_and_near_silence_are_silent() {
        let mut check = ToneCheck::new(48_000).unwrap();
        check.push(&[0.0; 48_000]);
        check.push(&sine(48_000, 1_000.0, 0.0005, 9_600));
        let report = check.report();
        assert_eq!(report.silent_blocks, 60);
        assert_eq!(report.tone_blocks, 0);
        assert_eq!(report.verdict(25), ToneVerdict::Silent);
        assert!(report.peak_dbfs() < -60.0);
    }

    #[test]
    fn another_tone_or_a_mixture_is_not_the_tone() {
        let mut other = ToneCheck::new(48_000).unwrap();
        other.push(&sine(48_000, 1_500.0, 0.25, 48_000));
        assert_eq!(other.report().other_blocks, 50);
        assert_eq!(other.report().verdict(25), ToneVerdict::NotTheTone);

        let tone = sine(48_000, 1_000.0, 0.25, 48_000);
        let interference = sine(48_000, 3_000.0, 0.25, 48_000);
        let mixed: Vec<f32> = tone.iter().zip(&interference).map(|(a, b)| a + b).collect();
        let mut mixture = ToneCheck::new(48_000).unwrap();
        mixture.push(&mixed);
        assert_eq!(mixture.report().tone_blocks, 0);
        assert_eq!(mixture.report().verdict(25), ToneVerdict::NotTheTone);
    }

    #[test]
    fn too_little_tone_is_not_heard_and_partial_blocks_wait() {
        let mut check = ToneCheck::new(48_000).unwrap();
        check.push(&sine(48_000, 1_000.0, 0.25, 960 * 10 + 500));
        let report = check.report();
        assert_eq!(report.blocks, 10);
        assert_eq!(report.samples, 960 * 10 + 500);
        assert_eq!(report.verdict(25), ToneVerdict::NotTheTone);
        assert_eq!(report.verdict(0), ToneVerdict::NotTheTone);
    }

    #[test]
    fn unsupported_rates_are_refused() {
        assert_eq!(
            ToneCheck::new(44_101).err(),
            Some(ToneCheckError::UnsupportedRate(44_101))
        );
        assert_eq!(
            ToneCheck::new(1_000).err(),
            Some(ToneCheckError::UnsupportedRate(1_000))
        );
    }

    fn arguments(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn the_probe_request_is_parsed_strictly() {
        assert_eq!(ProbeRequest::parse(&[]), Ok(ProbeRequest::default()));
        assert_eq!(ProbeRequest::default().min_tone_blocks(), 50);
        let request =
            ProbeRequest::parse(&arguments(&["--seconds", "30", "--min-tone-ms", "5010"])).unwrap();
        assert_eq!(request.duration(), std::time::Duration::from_secs(30));
        assert_eq!(request.min_tone_blocks(), 251);
        for bad in [
            &["--seconds"][..],
            &["--seconds", "0"],
            &["--seconds", "601"],
            &["--min-tone-ms", "19"],
            &["--seconds", "1", "--min-tone-ms", "1001"],
            &["--loud"],
        ] {
            assert!(ProbeRequest::parse(&arguments(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_probe_outcome_states_the_verdict_and_exits_by_it() {
        let request = ProbeRequest::default();
        let mut heard = ToneCheck::new(48_000).unwrap();
        heard.push(&sine(48_000, 1_000.0, 0.25, 48_000 * 2));
        let (line, status) = request.outcome("Arcen Microphone", &heard.report());
        assert_eq!(status, 0);
        assert!(line.contains("verdict=heard"), "{line}");
        assert!(line.contains("tone_blocks=100"), "{line}");
        assert!(line.contains("endpoint=\"Arcen Microphone\""), "{line}");

        let silent = ToneCheck::new(48_000).unwrap();
        assert_eq!(request.outcome("x", &silent.report()).1, 3);
        let mut other = ToneCheck::new(48_000).unwrap();
        other.push(&sine(48_000, 440.0, 0.25, 48_000));
        assert_eq!(request.outcome("x", &other.report()).1, 4);
    }

    #[cfg(feature = "audio-opus")]
    #[test]
    fn the_tone_survives_the_microphone_opus_codec() {
        use crate::audio::{
            AudioBitrateTier, AudioFrameSpec, MAX_OPUS_PACKET_BYTES, MICROPHONE_V1_FRAME_SAMPLES,
            OpusDecoder, OpusEncoder,
        };
        let spec = AudioFrameSpec::MICROPHONE_V1;
        let mut encoder = OpusEncoder::new_for_spec(spec, AudioBitrateTier::Kbps64).unwrap();
        let mut decoder = OpusDecoder::new_for_spec(spec).unwrap();
        let tone = sine(
            48_000,
            1_000.0,
            8_192.0 / 32_768.0,
            MICROPHONE_V1_FRAME_SAMPLES,
        );
        let frame: Vec<i16> = tone
            .iter()
            .map(|sample| {
                #[allow(clippy::cast_possible_truncation)]
                let value = (sample * 32_768.0).round() as i16;
                value
            })
            .collect();
        let mut check = ToneCheck::new(48_000).unwrap();
        let mut packet = [0; MAX_OPUS_PACKET_BYTES];
        let mut decoded = [0_i16; MICROPHONE_V1_FRAME_SAMPLES];
        for _ in 0..50 {
            let length = encoder.encode(&frame, &mut packet).unwrap();
            decoder.decode(&packet[..length], &mut decoded).unwrap();
            let samples: Vec<f32> = decoded
                .iter()
                .map(|sample| f32::from(*sample) / 32_768.0)
                .collect();
            check.push(&samples);
        }
        // The codec's first frames ramp up; the rest must be the tone.
        assert!(check.report().tone_blocks >= 45, "{:?}", check.report());
        assert_eq!(check.report().verdict(25), ToneVerdict::Heard);
    }
}
