// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! `arcen-pier-macos probe-microphone`: records the Arcen Microphone device
//! as a recording application does and says whether it holds the headless
//! Deck smoke's tone (`arcen_media::audio::tone_check`).
//!
//! Run it from the Aqua session of the account being served, while a Deck
//! streams `media-smoke --microphone-tone`. Recording an input device needs
//! the Microphone permission for the recording process; without it macOS
//! delivers silence, so a `silent` verdict from a process that was never
//! granted it proves nothing. Over SSH the request is attributed to `sshd`.

// Core Audio's C API: each unsafe block states the contract it relies on.
#![allow(unsafe_code)]

use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arcen_media::audio::tone_check::{ProbeRequest, ToneCheck};
use block2::RcBlock;
use objc2_core_audio::{
    AudioDeviceCreateIOProcIDWithBlock, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID,
    AudioDeviceStart, AudioDeviceStop, AudioObjectGetPropertyData, AudioObjectID,
    AudioObjectPropertyAddress, kAudioDevicePropertyNominalSampleRate,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal,
};
use objc2_core_audio_types::{AudioBufferList, AudioTimeStamp};

/// Samples the callback may hold before the probe drains them (two seconds
/// at 48 kHz); more is dropped and reported, never allocated.
const STAGING_CAPACITY: usize = 96_000;
const DRAIN_EVERY: Duration = Duration::from_millis(20);

/// Records, prints the shared result line and returns the exit status: 0
/// heard, 3 silent, 4 other sound, 2 when nothing could be recorded.
pub fn run(request: ProbeRequest) -> i32 {
    match record(request) {
        Ok((check, dropped)) => {
            let (line, status) = request.outcome("Arcen Microphone", &check.report());
            println!("{line} dropped_samples={dropped}");
            status
        }
        Err(error) => {
            eprintln!("probe-microphone: {error}");
            2
        }
    }
}

/// What the callback hands the probe: samples under a lock it only tries,
/// and a count of the samples it could not hand over, outside that lock so
/// a busy lock is counted too.
struct Staging {
    samples: Mutex<Vec<f32>>,
    dropped: AtomicU64,
}

fn record(request: ProbeRequest) -> Result<(ToneCheck, u64), String> {
    let device = crate::microphone_input::hal_device()
        .ok_or("Core Audio does not publish the Arcen Microphone device")?;
    let rate = nominal_rate(device)?;
    let mut check = ToneCheck::new(rate).map_err(|error| format!("{error:?}"))?;
    let staging = Arc::new(Staging {
        samples: Mutex::new(Vec::with_capacity(STAGING_CAPACITY)),
        dropped: AtomicU64::new(0),
    });
    let callback_staging = Arc::clone(&staging);
    let block = RcBlock::new(
        move |_now: NonNull<AudioTimeStamp>,
              input: NonNull<AudioBufferList>,
              _input_time: NonNull<AudioTimeStamp>,
              _output: NonNull<AudioBufferList>,
              _output_time: NonNull<AudioTimeStamp>| {
            // SAFETY: Core Audio guarantees `input` is a valid buffer list for
            // the duration of this call; it is only read here.
            unsafe { stage_first_channel(input, &callback_staging) };
        },
    );
    let mut proc_id: AudioDeviceIOProcID = None;
    // SAFETY: `proc_id` is a live local the call fills in; `block` outlives
    // the IO proc, which is destroyed before this function returns. A null
    // queue runs the block on Core Audio's real-time thread.
    let status = unsafe {
        AudioDeviceCreateIOProcIDWithBlock(
            NonNull::from(&mut proc_id),
            device,
            None,
            RcBlock::as_ptr(&block),
        )
    };
    if status != 0 {
        return Err(format!(
            "attach an IO proc to the device: OSStatus {status}"
        ));
    }
    // SAFETY: `device` and `proc_id` are live; the proc was just created.
    let status = unsafe { AudioDeviceStart(device, proc_id) };
    if status != 0 {
        // SAFETY: the proc exists and was never started.
        unsafe { AudioDeviceDestroyIOProcID(device, proc_id) };
        return Err(format!("start the device: OSStatus {status}"));
    }
    let until = Instant::now() + request.duration();
    let mut drained = Vec::with_capacity(STAGING_CAPACITY);
    while Instant::now() < until {
        std::thread::sleep(DRAIN_EVERY);
        drain(&staging, &mut drained);
        check.push(&drained);
    }
    // SAFETY: both were started above; stop before destroying, the
    // documented order.
    unsafe {
        AudioDeviceStop(device, proc_id);
        AudioDeviceDestroyIOProcID(device, proc_id);
    }
    drain(&staging, &mut drained);
    check.push(&drained);
    Ok((check, staging.dropped.load(Ordering::Relaxed)))
}

fn drain(staging: &Staging, into: &mut Vec<f32>) {
    into.clear();
    if let Ok(mut samples) = staging.samples.lock() {
        std::mem::swap(&mut *samples, into);
    }
}

/// Copies the first channel of `list` into `staging` without blocking or
/// allocating: samples a busy or full staging buffer cannot take are
/// dropped and counted.
///
/// # Safety
///
/// `list` must be a valid `AudioBufferList` whose buffers hold Float32
/// samples, as Core Audio passes to an input IO proc of the Arcen
/// Microphone: its first-party HAL driver publishes one Float32 input
/// stream (`hosts/macos/microphone-driver`). Nothing here can panic, so no
/// unwind crosses the Core Audio callback.
unsafe fn stage_first_channel(list: NonNull<AudioBufferList>, staging: &Staging) {
    // SAFETY: the caller guarantees `list` is valid.
    let header = unsafe { list.as_ref() };
    let count = header.mNumberBuffers as usize;
    if count == 0 {
        return;
    }
    // SAFETY: `mNumberBuffers` describes the buffers laid out after the
    // header, Core Audio's documented layout.
    let buffers = unsafe { std::slice::from_raw_parts(header.mBuffers.as_ptr(), count) };
    let first = &buffers[0];
    let channels = first.mNumberChannels.max(1) as usize;
    let Some(data) = NonNull::new(first.mData.cast::<f32>()) else {
        return;
    };
    let samples = first.mDataByteSize as usize / size_of::<f32>();
    // SAFETY: the buffer holds `mDataByteSize` bytes of Float32 samples for
    // the duration of the callback.
    let samples = unsafe { std::slice::from_raw_parts(data.as_ptr(), samples) };
    let frames = samples.chunks_exact(channels);
    let Ok(mut staged) = staging.samples.try_lock() else {
        staging.dropped.fetch_add(
            u64::try_from(frames.len()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        return;
    };
    let mut dropped = 0_u64;
    for frame in frames {
        if staged.len() == staged.capacity() {
            dropped += 1;
        } else {
            staged.push(frame[0]);
        }
    }
    drop(staged);
    if dropped > 0 {
        staging.dropped.fetch_add(dropped, Ordering::Relaxed);
    }
}

fn nominal_rate(device: AudioObjectID) -> Result<u32, String> {
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyNominalSampleRate,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut rate = 0.0f64;
    let mut size = u32::try_from(size_of::<f64>()).unwrap_or(0);
    // SAFETY: the pointers address live locals and `size` is the exact size
    // of the one Float64 the property holds.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut rate).cast(),
        )
    };
    if status != 0 {
        return Err(format!("read the device's sample rate: OSStatus {status}"));
    }
    if !(1.0..=768_000.0).contains(&rate) || rate.fract() != 0.0 {
        return Err(format!("unexpected device sample rate {rate}"));
    }
    // A whole number of hertz, checked above, so the cast is exact.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let rate = rate as u32;
    Ok(rate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_audio_types::AudioBuffer;

    #[test]
    fn the_callback_keeps_the_first_channel_and_counts_what_does_not_fit() {
        let mut interleaved = [1.0_f32, -1.0, 2.0, -2.0, 3.0, -3.0];
        let mut list = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: 2,
                mDataByteSize: u32::try_from(size_of_val(&interleaved)).unwrap(),
                mData: interleaved.as_mut_ptr().cast(),
            }],
        };
        let staging = Staging {
            samples: Mutex::new(Vec::with_capacity(2)),
            dropped: AtomicU64::new(0),
        };
        // SAFETY: `list` describes `interleaved`, six Float32 samples that
        // outlive the call.
        unsafe { stage_first_channel(NonNull::from(&mut list), &staging) };
        assert_eq!(*staging.samples.lock().unwrap(), [1.0, 2.0]);
        assert_eq!(staging.dropped.load(Ordering::Relaxed), 1);

        // A busy staging buffer drops the whole callback, counted.
        let held = staging.samples.lock().unwrap();
        // SAFETY: as above.
        unsafe { stage_first_channel(NonNull::from(&mut list), &staging) };
        drop(held);
        assert_eq!(staging.dropped.load(Ordering::Relaxed), 4);
    }
}
