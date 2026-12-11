// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! One Pier-side microphone receiver: wire frame, decoded jitter queue, one
//! fixed 20 ms frame per tick, offered to a bound sink.
//!
//! The receiver owns the media decisions every Pier shares: parsing,
//! decoding, ordering, exact silence, counters and the stop latch. It owns no
//! clock, thread, device or credential. A Pier keeps its native sink (who may
//! hear the PCM, how it is queued, how teardown is proved) and reports each
//! write as a typed [`SinkWrite`] or [`SinkFault`], keeping its own native
//! error alongside for action and logs.

use std::num::NonZeroU32;

use arcen_protocol::{AudioCodec, MICROPHONE_HEADER_SIZE, MICROPHONE_PCM_BYTES};

use super::{
    MicrophoneDecodeError, MicrophoneFrameDecision, MicrophoneFrameOrder, MicrophoneIngestOutcome,
    ResolvedMicrophoneStream,
};

/// A negotiated stream already bound to a native owner's generation.
///
/// The owner issues and authorizes the generation; this type only proves the
/// negotiated stream names the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveMic {
    stream: ResolvedMicrophoneStream,
    generation: NonZeroU32,
}

impl ActiveMic {
    /// Pair a resolved stream with the generation its native owner bound.
    ///
    /// # Errors
    ///
    /// [`StartError::GenerationMismatch`] when the stream names another
    /// generation; [`StartError::Disabled`] when no codec was negotiated.
    pub const fn from_binding(
        stream: ResolvedMicrophoneStream,
        bound: NonZeroU32,
    ) -> Result<Self, StartError> {
        if stream.generation != bound.get() {
            return Err(StartError::GenerationMismatch);
        }
        if !stream.is_enabled() {
            return Err(StartError::Disabled);
        }
        Ok(Self {
            stream,
            generation: bound,
        })
    }

    #[must_use]
    pub const fn generation(&self) -> NonZeroU32 {
        self.generation
    }

    #[must_use]
    pub const fn stream(&self) -> ResolvedMicrophoneStream {
        self.stream
    }
}

/// Why a receiver could not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartError {
    Disabled,
    GenerationMismatch,
    Decoder(MicrophoneDecodeError),
}

/// Why one wire frame was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// The microphone-v1 envelope did not parse.
    Malformed,
    /// The payload did not decode for the negotiated codec.
    Decode(MicrophoneDecodeError),
    /// The receiver is stopping or stopped; nothing more is decoded.
    Closed,
}

/// What the sink did with an offered frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkWrite {
    /// The sink queued the frame.
    Queued,
    /// The sink's bounded queue was full; this frame is dropped, not replayed.
    FullDrop,
    /// The sink was full, discarded its own stale audio and wrote again; the
    /// retry is not proof that this frame was written. Counted as a backend
    /// timeout every time.
    RetriedAfterPressure,
}

/// A sink failure, in the terms every Pier shares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkFault {
    /// The sink did not answer within its deadline.
    TimedOut,
    /// The device is not there.
    Unavailable,
    /// The device went away.
    Removed,
    /// The sink no longer accepts this owner or generation.
    BindingLost,
    /// The sink's teardown could not be proved.
    UnsafeCleanup,
    /// Writing to the sink failed outright.
    IoFailure,
}

/// A sink failure with the Pier's own error kept for action and logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SinkError<E> {
    pub fault: SinkFault,
    pub native: E,
}

/// One tick that produced a frame and offered it to the sink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickEvent {
    pub output: super::MicrophoneFrameOutput,
    pub write: SinkWrite,
}

/// Why one tick did not complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickError<E> {
    Decode(MicrophoneDecodeError),
    Sink(SinkError<E>),
    /// The receiver is stopping or stopped; nothing was offered to the sink.
    Closed,
}

/// How a driver-backed Pier microphone device reports a write, clear or
/// stop. The macOS HAL sender and the Windows driver feeder report in these
/// terms; a Pier whose sink fails differently uses [`SinkError`] directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicrophoneDeviceError {
    InvalidBinding,
    AccessDenied,
    StaleGeneration,
    Backpressure,
    Timeout,
    WorkerFailed,
    DeviceUnavailable,
    DeviceRemoved,
    FatalCleanup,
}

impl MicrophoneDeviceError {
    /// Whether the device's teardown could not be proved, so its owner must
    /// not bind another attachment around it.
    #[must_use]
    pub const fn is_fatal_cleanup(self) -> bool {
        matches!(self, Self::WorkerFailed | Self::FatalCleanup)
    }

    /// The receiver's view of this error: a full mailbox is an ordinary
    /// drop, everything else a sink fault.
    ///
    /// # Errors
    ///
    /// The [`SinkFault`] for every error except [`Self::Backpressure`].
    pub const fn sink_outcome(self) -> Result<SinkWrite, SinkFault> {
        match self {
            Self::Backpressure => Ok(SinkWrite::FullDrop),
            Self::Timeout => Err(SinkFault::TimedOut),
            Self::DeviceUnavailable => Err(SinkFault::Unavailable),
            Self::DeviceRemoved => Err(SinkFault::Removed),
            Self::InvalidBinding | Self::AccessDenied | Self::StaleGeneration => {
                Err(SinkFault::BindingLost)
            }
            Self::WorkerFailed | Self::FatalCleanup => Err(SinkFault::UnsafeCleanup),
        }
    }
}

/// Why a driver-backed Pier's microphone ingress refused a start, a frame or
/// a tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicrophoneIngressError {
    MalformedFrame,
    Decode(MicrophoneDecodeError),
    Device(MicrophoneDeviceError),
    /// The ingress is stopping or stopped.
    Closed,
}

impl From<StartError> for MicrophoneIngressError {
    fn from(error: StartError) -> Self {
        match error {
            StartError::GenerationMismatch => Self::Device(MicrophoneDeviceError::StaleGeneration),
            StartError::Disabled => Self::Decode(MicrophoneDecodeError::Disabled),
            StartError::Decoder(error) => Self::Decode(error),
        }
    }
}

impl From<FrameError> for MicrophoneIngressError {
    fn from(error: FrameError) -> Self {
        match error {
            FrameError::Malformed => Self::MalformedFrame,
            FrameError::Decode(error) => Self::Decode(error),
            FrameError::Closed => Self::Closed,
        }
    }
}

impl From<TickError<MicrophoneDeviceError>> for MicrophoneIngressError {
    fn from(error: TickError<MicrophoneDeviceError>) -> Self {
        match error {
            TickError::Decode(error) => Self::Decode(error),
            TickError::Sink(error) => Self::Device(error.native),
            TickError::Closed => Self::Closed,
        }
    }
}

/// What a strict receiver did with one wire frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngressEvent {
    /// An ordinary outcome: queued, a counted drop, or a bounded gap.
    Observed(MicrophoneIngestOutcome),
    /// The stream must stop; the frame was neither decoded nor queued.
    Stop(StopCause),
}

/// Why a strict receiver asks its Pier to stop the microphone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCause {
    /// An implausible ordering jump: the order is not rebased on it.
    Discontinuity,
}

/// Why a decode-free [`MicrophonePreflight`] refused a wire frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflightRejection {
    /// Larger than any microphone-v1 frame, or the envelope did not parse.
    Malformed,
    /// A codec other than the negotiated one.
    Codec,
    /// Not first, on time or a bounded gap.
    Sequence(MicrophoneFrameDecision),
}

impl PreflightRejection {
    /// Whether the stream must end: only an ordering discontinuity does.
    #[must_use]
    pub const fn terminates_stream(self) -> bool {
        matches!(self, Self::Sequence(MicrophoneFrameDecision::Discontinuity))
    }
}

/// A decode-free check of microphone-v1 envelopes, with its own ordering
/// anchor, for a Pier that forwards frames to a decoder it does not own (the
/// Linux Pier's network service, before its per-user helper). Only first,
/// on-time and bounded-gap frames pass and advance the anchor; a rejected
/// discontinuity never rebases it. It holds no audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MicrophonePreflight {
    codec: AudioCodec,
    order: MicrophoneFrameOrder,
}

impl MicrophonePreflight {
    #[must_use]
    pub const fn new(codec: AudioCodec, generation: u32) -> Self {
        Self {
            codec,
            order: MicrophoneFrameOrder::new(generation),
        }
    }

    /// Checks one wire frame and, when it passes, advances the anchor.
    ///
    /// # Errors
    ///
    /// Why the frame must not be forwarded.
    pub fn check(&mut self, wire: &[u8]) -> Result<(), PreflightRejection> {
        if wire.len() > MICROPHONE_HEADER_SIZE + MICROPHONE_PCM_BYTES {
            return Err(PreflightRejection::Malformed);
        }
        let (header, _payload) = arcen_protocol::decode_microphone_frame(wire)
            .map_err(|_| PreflightRejection::Malformed)?;
        if header.codec != self.codec {
            return Err(PreflightRejection::Codec);
        }
        let mut provisional = self.order;
        let decision = provisional.observe(header);
        if matches!(
            decision,
            MicrophoneFrameDecision::First
                | MicrophoneFrameDecision::OnTime
                | MicrophoneFrameDecision::Gap { .. }
        ) {
            self.order = provisional;
            Ok(())
        } else {
            Err(PreflightRejection::Sequence(decision))
        }
    }
}

/// What a driver-backed Pier tells [`MicIngress::finish_stop`] about the
/// teardown it ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeederContext<'a> {
    pub pier: arcen_telemetry::microphone::MicrophoneFeederPier,
    pub sid: &'a str,
    pub duration_ms: u64,
    /// Frames queued when the stop began (the clear request's depth).
    pub pre_clear_depth: usize,
    pub stop_reason: &'a str,
}

/// The single clear a stopping receiver asks of its sink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "the sink still owes its clear"]
pub struct ClearRequest {
    /// Frames queued when the stop began, before they were discarded.
    pub pre_clear_depth: usize,
}

#[cfg(feature = "audio-opus")]
pub use receiver::MicIngress;

#[cfg(feature = "audio-opus")]
mod receiver {
    use arcen_protocol::decode_microphone_frame;
    use zeroize::Zeroize;

    use super::{
        ActiveMic, ClearRequest, FrameError, IngressEvent, MicrophoneDeviceError,
        MicrophoneIngressError, SinkError, SinkFault, SinkWrite, StartError, StopCause, TickError,
        TickEvent,
    };
    use arcen_telemetry::microphone::{MicrophoneFeederEnd, MicrophoneFeederSummary};

    use super::FeederContext;
    use crate::audio::{
        MICROPHONE_JITTER_MAX_FRAMES, MICROPHONE_JITTER_TARGET_FRAMES, MicrophoneFrameDecision,
    };
    use crate::audio::{
        MICROPHONE_V1_FRAME_SAMPLES, MicrophoneDecoder, MicrophoneFrameOutput,
        MicrophoneIngestOutcome, MicrophoneStats, MicrophoneStatsTracker, ResolvedMicrophoneStream,
    };

    /// Attachment-scoped Pier microphone receiver (PCM and Opus).
    pub struct MicIngress {
        active: ActiveMic,
        decoder: MicrophoneDecoder,
        output: [i16; MICROPHONE_V1_FRAME_SAMPLES],
        stats: MicrophoneStatsTracker,
        open: bool,
        terminal_fault_recorded: bool,
    }

    impl std::fmt::Debug for MicIngress {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter
                .debug_struct("MicIngress")
                .field("active", &self.active)
                .field("decoder", &self.decoder)
                .field("open", &self.open)
                .finish_non_exhaustive()
        }
    }

    impl MicIngress {
        /// Allocate the decoder for one bound stream.
        ///
        /// # Errors
        ///
        /// [`StartError::Decoder`] when the codec cannot be set up.
        pub fn start(active: ActiveMic) -> Result<Self, StartError> {
            let decoder = MicrophoneDecoder::new(active.stream()).map_err(StartError::Decoder)?;
            Ok(Self {
                active,
                decoder,
                output: [0; MICROPHONE_V1_FRAME_SAMPLES],
                stats: MicrophoneStatsTracker::default(),
                open: true,
                terminal_fault_recorded: false,
            })
        }

        /// Parse, decode and queue one microphone-v1 wire frame.
        ///
        /// Duplicate, late and wrong-generation frames and accepted resets are
        /// ordinary outcomes, not errors.
        ///
        /// # Errors
        ///
        /// [`FrameError::Malformed`] or [`FrameError::Decode`] (both counted
        /// as decoder errors), or [`FrameError::Closed`] after a stop began.
        pub fn ingest(&mut self, wire: &[u8]) -> Result<MicrophoneIngestOutcome, FrameError> {
            if !self.open {
                return Err(FrameError::Closed);
            }
            self.stats.record_received(wire.len());
            let Ok((header, payload)) = decode_microphone_frame(wire) else {
                self.stats.record_decoder_error();
                return Err(FrameError::Malformed);
            };
            match self.decoder.ingest(header, payload) {
                Ok(outcome) => {
                    self.stats.record_ingest(outcome, wire.len());
                    Ok(outcome)
                }
                Err(error) => {
                    self.stats.record_decoder_error();
                    Err(FrameError::Decode(error))
                }
            }
        }

        /// [`Self::ingest`], except that an implausible ordering jump stops the
        /// stream instead of resetting it: the frame is counted as a rejected
        /// discontinuity and is neither decoded nor queued, and the order is
        /// not rebased on it. The Pier then stops the receiver. A frame for
        /// another codec is refused as by [`Self::ingest`].
        ///
        /// # Errors
        ///
        /// As [`Self::ingest`].
        pub fn ingest_strict(&mut self, wire: &[u8]) -> Result<IngressEvent, FrameError> {
            if !self.open {
                return Err(FrameError::Closed);
            }
            if let Ok((header, _payload)) = decode_microphone_frame(wire)
                && Some(header.codec) == self.decoder.codec()
                && self.decoder.classify(header) == MicrophoneFrameDecision::Discontinuity
            {
                self.stats.record_received(wire.len());
                self.stats
                    .record_ingest(MicrophoneIngestOutcome::RejectedDiscontinuity, 0);
                return Ok(IngressEvent::Stop(StopCause::Discontinuity));
            }
            self.ingest(wire).map(IngressEvent::Observed)
        }

        /// Produce exactly one 20 ms frame, audio or exact silence, and offer
        /// it to the sink once. The frame is wiped after the offer whatever
        /// the sink answered.
        ///
        /// A full sink is a counted, ordinary drop. The first terminal fault
        /// is counted; later ones are returned but not counted again. A fault
        /// does not stop the receiver: the Pier decides whether to stop.
        ///
        /// # Errors
        ///
        /// [`TickError::Sink`] with the sink's fault and native error,
        /// [`TickError::Decode`], or [`TickError::Closed`] after a stop began
        /// (nothing is offered).
        pub fn tick<E>(
            &mut self,
            write: impl FnOnce(&[i16; MICROPHONE_V1_FRAME_SAMPLES]) -> Result<SinkWrite, SinkError<E>>,
        ) -> Result<TickEvent, TickError<E>> {
            if !self.open {
                return Err(TickError::Closed);
            }
            let output = match self.decoder.pop_into(&mut self.output) {
                Ok(output) => output,
                Err(error) => {
                    self.stats.record_decoder_error();
                    return Err(TickError::Decode(error));
                }
            };
            self.stats.record_output(output);
            let written = write(&self.output);
            self.output.zeroize();
            match written {
                Ok(SinkWrite::Queued) => Ok(TickEvent {
                    output,
                    write: SinkWrite::Queued,
                }),
                Ok(SinkWrite::FullDrop) => {
                    self.stats.record_transport_backpressure_drop();
                    Ok(TickEvent {
                        output,
                        write: SinkWrite::FullDrop,
                    })
                }
                Ok(SinkWrite::RetriedAfterPressure) => {
                    self.stats.record_backend_timeout();
                    Ok(TickEvent {
                        output,
                        write: SinkWrite::RetriedAfterPressure,
                    })
                }
                Err(error) => {
                    self.record_sink_fault(error.fault);
                    Err(TickError::Sink(error))
                }
            }
        }

        /// Start a receiver for a driver-backed device bound to `generation`.
        ///
        /// # Errors
        ///
        /// A zero or different generation is a stale binding; a disabled
        /// stream or a codec that cannot be set up is a decode error.
        pub fn start_bound(
            generation: u32,
            stream: ResolvedMicrophoneStream,
        ) -> Result<Self, MicrophoneIngressError> {
            let bound =
                std::num::NonZeroU32::new(generation).ok_or(StartError::GenerationMismatch)?;
            Ok(Self::start(ActiveMic::from_binding(stream, bound)?)?)
        }

        /// [`Self::tick`] for a driver-backed device: the device's own error
        /// is classified by [`MicrophoneDeviceError::sink_outcome`] and
        /// returned unchanged.
        ///
        /// # Errors
        ///
        /// As [`Self::tick`], with the device's error as
        /// [`MicrophoneIngressError::Device`].
        pub fn tick_device(
            &mut self,
            write: impl FnOnce(&[i16; MICROPHONE_V1_FRAME_SAMPLES]) -> Result<(), MicrophoneDeviceError>,
        ) -> Result<MicrophoneFrameOutput, MicrophoneIngressError> {
            self.tick(|frame| match write(frame) {
                Ok(()) => Ok(SinkWrite::Queued),
                Err(error) => error.sink_outcome().map_err(|fault| SinkError {
                    fault,
                    native: error,
                }),
            })
            .map(|event| event.output)
            .map_err(Into::into)
        }

        /// Count a sink fault met outside a tick, such as during teardown.
        /// Only the first terminal fault of the attachment is counted.
        pub fn record_sink_fault(&mut self, fault: SinkFault) {
            if self.terminal_fault_recorded {
                return;
            }
            self.terminal_fault_recorded = true;
            match fault {
                SinkFault::TimedOut => self.stats.record_backend_timeout(),
                SinkFault::Unavailable | SinkFault::Removed => self.stats.record_backend_failure(),
                SinkFault::IoFailure => self.stats.record_backend_underrun(),
                SinkFault::BindingLost | SinkFault::UnsafeCleanup => {}
            }
        }

        /// Stop decoding and ticking, wipe owned audio, and ask the sink for
        /// its one clear. Later calls return `None`.
        pub fn begin_stop(&mut self) -> Option<ClearRequest> {
            if !self.open {
                return None;
            }
            let pre_clear_depth = self.decoder.queued_frames();
            self.open = false;
            self.decoder.clear();
            self.output.zeroize();
            Some(ClearRequest { pre_clear_depth })
        }

        #[must_use]
        pub const fn is_open(&self) -> bool {
            self.open
        }

        #[must_use]
        pub const fn active(&self) -> ActiveMic {
            self.active
        }

        #[must_use]
        pub const fn queued_frames(&self) -> usize {
            self.decoder.queued_frames()
        }

        /// Totals since the receiver started.
        #[must_use]
        pub const fn total_stats(&self) -> MicrophoneStats {
            self.stats.total()
        }

        /// Ends a driver-backed attachment: counts its native teardown fault
        /// (once, with any fault met while ticking), stops the receiver if it
        /// is not stopped yet, and returns the summary to write. `teardown` is
        /// what the device's clear and stop returned.
        pub fn finish_stop<'a>(
            &mut self,
            teardown: &Result<(), MicrophoneIngressError>,
            context: FeederContext<'a>,
        ) -> MicrophoneFeederSummary<'a> {
            if let Err(MicrophoneIngressError::Device(error)) = teardown
                && let Err(fault) = error.sink_outcome()
            {
                self.record_sink_fault(fault);
            }
            let _ = self.begin_stop();
            let (end, cleanup_verified) = match teardown {
                Ok(()) => (MicrophoneFeederEnd::Stopped, true),
                Err(MicrophoneIngressError::Device(MicrophoneDeviceError::Timeout)) => {
                    (MicrophoneFeederEnd::TimedOut, true)
                }
                Err(MicrophoneIngressError::Device(MicrophoneDeviceError::DeviceRemoved)) => {
                    (MicrophoneFeederEnd::DeviceRemoved, true)
                }
                Err(MicrophoneIngressError::Device(error)) => {
                    (MicrophoneFeederEnd::Failed, !error.is_fatal_cleanup())
                }
                Err(_) => (MicrophoneFeederEnd::Failed, true),
            };
            MicrophoneFeederSummary {
                pier: context.pier,
                sid: context.sid,
                generation: self.active.generation().get(),
                duration_ms: context.duration_ms,
                counters: self.stats.total().feeder_counters(),
                jitter_depth: context.pre_clear_depth,
                jitter_target: MICROPHONE_JITTER_TARGET_FRAMES,
                jitter_max: MICROPHONE_JITTER_MAX_FRAMES,
                end,
                cleanup_verified,
                stop_reason: context.stop_reason,
                reason: teardown.is_err().then(|| format!("{teardown:?}")),
            }
        }

        /// Count telemetry the Pier could not deliver, so the loss is visible
        /// in the next snapshot.
        pub fn record_telemetry_drops(&mut self, count: u64) {
            self.stats.record_telemetry_drops(count);
        }

        /// Counters since the previous call; totals are unchanged.
        pub fn take_interval_stats(&mut self) -> MicrophoneStats {
            self.stats.take_interval()
        }
    }

    impl Drop for MicIngress {
        fn drop(&mut self) {
            self.decoder.clear();
            self.output.zeroize();
        }
    }

    #[cfg(test)]
    mod tests {
        use std::num::NonZeroU32;

        use arcen_protocol::messages::MicrophoneStreamReason;
        use arcen_protocol::{AudioCodec, MicrophoneHeader, encode_microphone_header};

        use super::*;
        use crate::audio::{
            AudioBitrateTier, MicrophoneDecodeError, MicrophoneFrameOutput,
            ResolvedMicrophoneStream,
        };

        fn pcm_stream(generation: u32) -> ResolvedMicrophoneStream {
            ResolvedMicrophoneStream {
                codec: Some(AudioCodec::Pcm),
                bitrate: AudioBitrateTier::Off,
                generation,
                reason: MicrophoneStreamReason::Enabled,
            }
        }

        fn bound(generation: u32) -> NonZeroU32 {
            NonZeroU32::new(generation).unwrap()
        }

        fn receiver() -> MicIngress {
            MicIngress::start(ActiveMic::from_binding(pcm_stream(7), bound(7)).unwrap()).unwrap()
        }

        fn pcm_frame(sequence: u32, generation: u32, value: i16) -> Vec<u8> {
            let header = encode_microphone_header(MicrophoneHeader {
                codec: AudioCodec::Pcm,
                sequence,
                timestamp_ms: (sequence - 1) * 20,
                generation,
            })
            .unwrap();
            [
                header.as_slice(),
                &value.to_le_bytes().repeat(MICROPHONE_V1_FRAME_SAMPLES),
            ]
            .concat()
        }

        /// A sink that records the first sample of each offered frame.
        fn sink<'a>(
            writes: &'a mut Vec<i16>,
            answer: Result<SinkWrite, SinkError<&'static str>>,
        ) -> impl FnOnce(
            &[i16; MICROPHONE_V1_FRAME_SAMPLES],
        ) -> Result<SinkWrite, SinkError<&'static str>>
        + 'a {
            move |frame| {
                assert!(frame.iter().all(|sample| *sample == frame[0]));
                writes.push(frame[0]);
                answer
            }
        }

        fn fault(fault: SinkFault) -> Result<SinkWrite, SinkError<&'static str>> {
            Err(SinkError {
                fault,
                native: "native",
            })
        }

        #[test]
        fn binding_is_checked_before_the_stream_is_enabled() {
            assert_eq!(
                ActiveMic::from_binding(pcm_stream(8), bound(7)),
                Err(StartError::GenerationMismatch)
            );
            let disabled =
                ResolvedMicrophoneStream::disabled(7, MicrophoneStreamReason::DisabledByClient);
            assert_eq!(
                ActiveMic::from_binding(disabled, bound(7)),
                Err(StartError::Disabled)
            );
            assert_eq!(
                ActiveMic::from_binding(
                    ResolvedMicrophoneStream::disabled(8, MicrophoneStreamReason::DisabledByClient),
                    bound(7)
                ),
                Err(StartError::GenerationMismatch)
            );
            let active = ActiveMic::from_binding(pcm_stream(7), bound(7)).unwrap();
            assert_eq!(active.generation(), bound(7));
            assert_eq!(active.stream(), pcm_stream(7));
        }

        /// The trace both Piers pinned before delegating here (#630).
        #[test]
        fn the_characterised_trace_is_reproduced() {
            let mut ingress = receiver();
            let mut writes = Vec::new();
            let frame_bytes = pcm_frame(1, 7, 1).len() as u64;
            let mut malformed = pcm_frame(6, 7, 6);
            malformed.pop();

            assert_eq!(
                ingress.tick(sink(&mut writes, Ok(SinkWrite::Queued))),
                Ok(TickEvent {
                    output: MicrophoneFrameOutput::Silence,
                    write: SinkWrite::Queued
                })
            );
            for sequence in 1..=3 {
                assert_eq!(
                    ingress.ingest(&pcm_frame(sequence, 7, i16::try_from(sequence).unwrap())),
                    Ok(MicrophoneIngestOutcome::Accepted)
                );
            }
            assert_eq!(
                ingress.ingest(&pcm_frame(3, 7, 3)),
                Ok(MicrophoneIngestOutcome::DroppedDuplicate)
            );
            assert_eq!(
                ingress.ingest(&pcm_frame(2, 7, 2)),
                Ok(MicrophoneIngestOutcome::DroppedLate)
            );
            assert_eq!(
                ingress.ingest(&pcm_frame(4, 8, 4)),
                Ok(MicrophoneIngestOutcome::DroppedWrongGeneration)
            );
            assert_eq!(ingress.ingest(&malformed), Err(FrameError::Malformed));
            assert_eq!(
                ingress.ingest(&pcm_frame(5, 7, 5)),
                Ok(MicrophoneIngestOutcome::AcceptedAfterGap { silence_frames: 1 })
            );
            assert_eq!(ingress.queued_frames(), 5);
            assert_eq!(
                ingress.ingest(&pcm_frame(40, 7, 40)),
                Ok(MicrophoneIngestOutcome::Reset)
            );
            assert_eq!(ingress.queued_frames(), 1);
            let silence = ingress.tick(sink(&mut writes, Ok(SinkWrite::Queued)));
            assert_eq!(silence.unwrap().output, MicrophoneFrameOutput::Silence);
            for sequence in 41..=42 {
                assert_eq!(
                    ingress.ingest(&pcm_frame(sequence, 7, i16::try_from(sequence).unwrap())),
                    Ok(MicrophoneIngestOutcome::Accepted)
                );
            }
            for _ in 0..3 {
                let audio = ingress.tick(sink(&mut writes, Ok(SinkWrite::Queued)));
                assert_eq!(audio.unwrap().output, MicrophoneFrameOutput::Audio);
            }
            let underflow = ingress.tick(sink(&mut writes, Ok(SinkWrite::Queued)));
            assert_eq!(underflow.unwrap().output, MicrophoneFrameOutput::Silence);
            assert_eq!(ingress.output, [0; MICROPHONE_V1_FRAME_SAMPLES]);
            assert_eq!(writes, [0, 0, 40, 41, 42, 0]);

            let expected = MicrophoneStats {
                received_frames: 11,
                received_bytes: 11 * frame_bytes - 1,
                accepted_frames: 7,
                accepted_bytes: 7 * frame_bytes,
                duplicate_frames: 1,
                late_frames: 1,
                wrong_generation_frames: 1,
                discontinuities: 1,
                silence_frames: 4,
                underflow_frames: 3,
                decoder_resets: 1,
                decoder_errors: 1,
                ..MicrophoneStats::default()
            };
            assert_eq!(ingress.take_interval_stats(), expected);
            assert_eq!(ingress.take_interval_stats(), MicrophoneStats::default());
            assert_eq!(ingress.total_stats(), expected);
        }

        #[test]
        fn sink_outcomes_count_a_full_drop_and_only_the_first_terminal_fault() {
            let mut ingress = receiver();
            let mut writes = Vec::new();
            for sequence in 1..=3 {
                ingress.ingest(&pcm_frame(sequence, 7, 5)).unwrap();
            }
            assert_eq!(
                ingress.tick(sink(&mut writes, Ok(SinkWrite::FullDrop))),
                Ok(TickEvent {
                    output: MicrophoneFrameOutput::Audio,
                    write: SinkWrite::FullDrop
                })
            );
            for terminal in [
                SinkFault::TimedOut,
                SinkFault::Removed,
                SinkFault::BindingLost,
            ] {
                assert_eq!(
                    ingress.tick(sink(&mut writes, fault(terminal))),
                    Err(TickError::Sink(SinkError {
                        fault: terminal,
                        native: "native"
                    }))
                );
                assert_eq!(ingress.output, [0; MICROPHONE_V1_FRAME_SAMPLES]);
            }
            ingress.record_sink_fault(SinkFault::Unavailable);
            assert!(ingress.is_open());
            let next = ingress.tick(sink(&mut writes, Ok(SinkWrite::Queued)));
            assert_eq!(next.unwrap().output, MicrophoneFrameOutput::Silence);
            assert_eq!(writes, [5, 5, 5, 0, 0]);

            let stats = ingress.total_stats();
            assert_eq!(stats.transport_backpressure_drops, 1);
            assert_eq!(stats.backend_timeouts, 1);
            assert_eq!(stats.backend_failures, 0);
            assert_eq!(stats.silence_frames, 2);
            assert_eq!(stats.underflow_frames, 2);
        }

        #[test]
        fn a_fault_during_teardown_is_counted_once_with_the_tick_faults() {
            for (first, expected_timeouts, expected_failures) in [
                (SinkFault::TimedOut, 1, 0),
                (SinkFault::Removed, 0, 1),
                (SinkFault::Unavailable, 0, 1),
                (SinkFault::UnsafeCleanup, 0, 0),
            ] {
                let mut ingress = receiver();
                ingress.record_sink_fault(first);
                ingress.record_sink_fault(SinkFault::TimedOut);
                ingress.record_sink_fault(SinkFault::Removed);
                let stats = ingress.total_stats();
                assert_eq!(stats.backend_timeouts, expected_timeouts);
                assert_eq!(stats.backend_failures, expected_failures);
            }
        }

        #[test]
        fn stop_reports_pre_clear_depth_once_and_closes_the_receiver() {
            let mut ingress = receiver();
            let mut writes = Vec::new();
            for sequence in 1..=4 {
                ingress.ingest(&pcm_frame(sequence, 7, 9)).unwrap();
            }
            assert_eq!(
                ingress.begin_stop(),
                Some(ClearRequest { pre_clear_depth: 4 })
            );
            assert_eq!(ingress.begin_stop(), None);
            assert!(!ingress.is_open());
            assert_eq!(ingress.queued_frames(), 0);
            assert_eq!(ingress.output, [0; MICROPHONE_V1_FRAME_SAMPLES]);

            let received = ingress.total_stats().received_frames;
            assert_eq!(ingress.ingest(&pcm_frame(5, 7, 9)), Err(FrameError::Closed));
            assert_eq!(
                ingress.tick(sink(&mut writes, Ok(SinkWrite::Queued))),
                Err(TickError::Closed)
            );
            assert!(writes.is_empty());
            assert_eq!(ingress.total_stats().received_frames, received);
        }

        #[test]
        fn a_driver_backed_device_keeps_its_error_and_counts_as_before() {
            let mut ingress = MicIngress::start_bound(7, pcm_stream(7)).unwrap();
            for sequence in 1..=3 {
                ingress.ingest(&pcm_frame(sequence, 7, 5)).unwrap();
            }
            assert_eq!(
                ingress.tick_device(|_| Err(MicrophoneDeviceError::Backpressure)),
                Ok(MicrophoneFrameOutput::Audio)
            );
            for error in [
                MicrophoneDeviceError::StaleGeneration,
                MicrophoneDeviceError::Timeout,
            ] {
                assert_eq!(
                    ingress.tick_device(|_| Err(error)),
                    Err(MicrophoneIngressError::Device(error))
                );
            }
            let stats = ingress.total_stats();
            assert_eq!(stats.transport_backpressure_drops, 1);
            // The binding fault came first and latched; the timeout is not counted.
            assert_eq!(stats.backend_timeouts, 0);
            assert_eq!(stats.backend_failures, 0);

            assert_eq!(
                MicIngress::start_bound(7, pcm_stream(8)).err(),
                Some(MicrophoneIngressError::Device(
                    MicrophoneDeviceError::StaleGeneration
                ))
            );
            assert_eq!(
                MicIngress::start_bound(0, pcm_stream(0)).err(),
                Some(MicrophoneIngressError::Device(
                    MicrophoneDeviceError::StaleGeneration
                ))
            );
            assert_eq!(
                MicIngress::start_bound(
                    7,
                    ResolvedMicrophoneStream::disabled(7, MicrophoneStreamReason::DisabledByClient)
                )
                .err(),
                Some(MicrophoneIngressError::Decode(
                    MicrophoneDecodeError::Disabled
                ))
            );
        }

        #[test]
        fn a_strict_receiver_stops_on_a_discontinuity_without_rebasing() {
            let mut ingress = receiver();
            for sequence in 1..=3 {
                ingress.ingest_strict(&pcm_frame(sequence, 7, 5)).unwrap();
            }
            let frame_bytes = pcm_frame(1, 7, 5).len() as u64;
            assert_eq!(
                ingress.ingest_strict(&pcm_frame(40, 7, 40)),
                Ok(IngressEvent::Stop(StopCause::Discontinuity))
            );
            assert_eq!(ingress.queued_frames(), 3);
            // The anchor is still frame 3: frame 4 is on time.
            assert_eq!(
                ingress.ingest_strict(&pcm_frame(4, 7, 5)),
                Ok(IngressEvent::Observed(MicrophoneIngestOutcome::Accepted))
            );
            let stats = ingress.total_stats();
            assert_eq!(stats.received_frames, 5);
            assert_eq!(stats.received_bytes, 5 * frame_bytes);
            assert_eq!(stats.accepted_frames, 4);
            assert_eq!(stats.rejected_discontinuities, 1);
            assert_eq!(stats.discontinuities, 0);
            assert_eq!(stats.decoder_resets, 0);

            // Another codec is refused as by `ingest`, even out of order.
            let header = encode_microphone_header(MicrophoneHeader {
                codec: AudioCodec::Opus,
                sequence: 90,
                timestamp_ms: 89 * 20,
                generation: 7,
            })
            .unwrap();
            assert_eq!(
                ingress.ingest_strict(&[header.as_slice(), &[1, 2, 3]].concat()),
                Err(FrameError::Decode(MicrophoneDecodeError::CodecMismatch))
            );
            assert_eq!(
                ingress.ingest_strict(&pcm_frame(1, 7, 5)[..10]),
                Err(FrameError::Malformed)
            );
            // A malformed envelope after a jump is a refusal, not a stop: the
            // envelope is checked before the order (#649 review).
            let mut short = pcm_frame(90, 7, 5);
            short.pop();
            assert_eq!(ingress.ingest_strict(&short), Err(FrameError::Malformed));
            assert_eq!(ingress.total_stats().rejected_discontinuities, 1);
        }

        #[test]
        fn a_retried_write_counts_a_timeout_each_time_and_a_failed_write_an_underrun_once() {
            let mut ingress = receiver();
            let mut writes = Vec::new();
            for _ in 0..2 {
                let retried = ingress.tick(sink(&mut writes, Ok(SinkWrite::RetriedAfterPressure)));
                assert_eq!(retried.unwrap().write, SinkWrite::RetriedAfterPressure);
            }
            for _ in 0..2 {
                assert!(
                    ingress
                        .tick(sink(&mut writes, fault(SinkFault::IoFailure)))
                        .is_err()
                );
            }
            ingress.record_telemetry_drops(3);
            let stats = ingress.total_stats();
            assert_eq!(stats.backend_timeouts, 2);
            assert_eq!(stats.backend_underruns, 1);
            assert_eq!(stats.telemetry_drops, 3);
            assert_eq!(writes.len(), 4);
        }

        #[test]
        fn finish_stop_counts_the_teardown_fault_once_and_states_the_cleanup() {
            use arcen_telemetry::microphone::MicrophoneFeederPier;
            let context = FeederContext {
                pier: MicrophoneFeederPier::Windows,
                sid: "session",
                duration_ms: 20,
                pre_clear_depth: 4,
                stop_reason: "test",
            };
            let mut clean = receiver();
            let summary = clean.finish_stop(&Ok(()), context);
            assert_eq!(summary.event(), "mic_windows_feeder_stopped");
            assert!(summary.cleanup_verified && summary.reason.is_none());
            assert_eq!((summary.generation, summary.jitter_depth), (7, 4));
            assert!(!clean.is_open());

            let mut timed_out = receiver();
            let timeout = Err(MicrophoneIngressError::Device(
                MicrophoneDeviceError::Timeout,
            ));
            let summary = timed_out.finish_stop(&timeout, context);
            assert_eq!(summary.event(), "mic_windows_feeder_timeout");
            assert_eq!(summary.counters.feeder_timeouts, 1);
            assert!(summary.cleanup_verified);
            assert_eq!(summary.reason.as_deref(), Some("Err(Device(Timeout))"));

            // A fault already met while ticking is the one counted.
            let mut faulted = receiver();
            faulted.record_sink_fault(SinkFault::Removed);
            let fatal = Err(MicrophoneIngressError::Device(
                MicrophoneDeviceError::FatalCleanup,
            ));
            let summary = faulted.finish_stop(&fatal, context);
            assert_eq!(summary.event(), "mic_windows_feeder_failure");
            assert!(!summary.cleanup_verified);
            assert_eq!(summary.counters.device_failures, 1);
            assert_eq!(summary.counters.feeder_timeouts, 0);
        }

        #[test]
        fn decode_failure_is_counted_and_reported() {
            let mut ingress = receiver();
            let header = encode_microphone_header(MicrophoneHeader {
                codec: AudioCodec::Opus,
                sequence: 1,
                timestamp_ms: 0,
                generation: 7,
            })
            .unwrap();
            assert_eq!(
                ingress.ingest(&[header.as_slice(), &[1, 2, 3]].concat()),
                Err(FrameError::Decode(MicrophoneDecodeError::CodecMismatch))
            );
            assert_eq!(ingress.total_stats().decoder_errors, 1);
            assert_eq!(ingress.total_stats().received_frames, 1);
        }
    }
}

#[cfg(test)]
mod preflight_tests {
    use arcen_protocol::{
        AudioCodec, FrameType, MICROPHONE_PCM_BYTES, MicrophoneHeader, encode_microphone_header,
    };

    use super::{MicrophonePreflight, PreflightRejection};
    use crate::audio::MicrophoneFrameDecision;

    fn frame(codec: AudioCodec, sequence: u32, timestamp_ms: u32, generation: u32) -> Vec<u8> {
        let header = encode_microphone_header(MicrophoneHeader {
            codec,
            sequence,
            timestamp_ms,
            generation,
        })
        .unwrap();
        let payload_len = match codec {
            AudioCodec::Pcm => MICROPHONE_PCM_BYTES,
            AudioCodec::Opus => 32,
        };
        let mut frame = header.to_vec();
        frame.resize(frame.len() + payload_len, 0x5a);
        frame
    }

    #[test]
    fn oversized_malformed_and_other_codec_frames_are_refused() {
        let mut preflight = MicrophonePreflight::new(AudioCodec::Pcm, 41);
        assert_eq!(
            preflight.check(&vec![0; 64 * 1024]),
            Err(PreflightRejection::Malformed)
        );
        assert_eq!(
            preflight.check(&[FrameType::AudioUpstream as u8]),
            Err(PreflightRejection::Malformed)
        );
        assert_eq!(
            preflight.check(&frame(AudioCodec::Opus, 1, 20, 41)),
            Err(PreflightRejection::Codec)
        );
        assert!(preflight.check(&frame(AudioCodec::Pcm, 1, 20, 41)).is_ok());
    }

    #[test]
    fn stale_generations_and_duplicates_are_refused() {
        let mut preflight = MicrophonePreflight::new(AudioCodec::Pcm, 9);
        assert_eq!(
            preflight.check(&frame(AudioCodec::Pcm, 1, 20, 8)),
            Err(PreflightRejection::Sequence(
                MicrophoneFrameDecision::WrongGeneration
            ))
        );
        assert!(preflight.check(&frame(AudioCodec::Pcm, 1, 20, 9)).is_ok());
        assert_eq!(
            preflight.check(&frame(AudioCodec::Pcm, 1, 20, 9)),
            Err(PreflightRejection::Sequence(
                MicrophoneFrameDecision::Duplicate
            ))
        );
        assert!(preflight.check(&frame(AudioCodec::Pcm, 3, 60, 9)).is_ok());
    }

    #[test]
    fn a_rejected_discontinuity_never_moves_the_anchor() {
        let mut preflight = MicrophonePreflight::new(AudioCodec::Pcm, 41);
        assert!(preflight.check(&frame(AudioCodec::Pcm, 1, 20, 41)).is_ok());
        let discontinuity = PreflightRejection::Sequence(MicrophoneFrameDecision::Discontinuity);
        assert_eq!(
            preflight.check(&frame(AudioCodec::Pcm, 100, 2_000, 41)),
            Err(discontinuity)
        );
        assert!(discontinuity.terminates_stream());
        assert_eq!(
            preflight.check(&frame(AudioCodec::Pcm, 101, 2_020, 41)),
            Err(discontinuity)
        );
        assert!(
            !PreflightRejection::Sequence(MicrophoneFrameDecision::WrongGeneration)
                .terminates_stream()
        );
        assert!(preflight.check(&frame(AudioCodec::Pcm, 2, 40, 41)).is_ok());
    }
}
