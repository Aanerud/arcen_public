// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

#![allow(unsafe_code)]

//! The macOS Pier's adapter for the shared mirror rule
//! (`arcen_outputs::display_mirror`, #842): a display this Pier created is
//! never another display's mirror.
//!
//! macOS keys a person's Mirror choice by a display's vendor, product and
//! serial, which this Pier's displays always share (`virtual_display`), and
//! WindowServer applies the saved mirror set to a new display about 10 ms
//! after it is created, from a store it keeps in memory (editing the
//! `com.apple.windowserver.displays` preferences changes nothing until it
//! restarts). A mirror's slave is not listed by `ScreenCaptureKit`, so every
//! later session ended "not capturable" with no frame.
//!
//! This reads the mirror set with `CGDisplayMirrorsDisplay` and takes the
//! Pier's display out of it with one display-configuration transaction
//! (`CGConfigureDisplayMirrorOfDisplay` to `kCGNullDirectDisplay`),
//! completed with `kCGConfigurePermanently` on purpose: that rewrites the
//! saved mirror set, so the next display created with this identity is not
//! put back into it. It runs in the console user's session (the agent and
//! its display child), before capture ([`keep_extended`]) and, every
//! [`WATCH_INTERVAL`], while a session runs ([`MirrorWatch`]). A display
//! that is the master of a mirror set (a physical display showing the
//! Deck's picture) is its own and left alone; physical displays are never
//! taken out here.

use std::time::{Duration, Instant};

use arcen_outputs::display_mirror::{MirrorRepair, MirrorRole, MirrorStep, MirroredDisplay};
use arcen_outputs::display_truth::DisplayTruthReason;

const MEDIA: &str = arcen_telemetry::names::target::MEDIA;

/// How long a display taken out of a mirror set may take to read back.
const SETTLE: Duration = Duration::from_millis(250);
/// How long a display just created may take to come online before its
/// mirror set is read.
const ONLINE_DEADLINE: Duration = Duration::from_secs(3);
/// How often a running session's displays are read.
pub const WATCH_INTERVAL: Duration = Duration::from_millis(500);

/// Where `display_id` stands in a mirror set now. A display that is not
/// online, or not read on this OS, reads as its own.
#[must_use]
pub fn role(display_id: u32) -> MirrorRole {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: takes a display id by value and returns a display id;
        // `kCGNullDirectDisplay` (0) for one that mirrors nothing or is gone.
        MirrorRole::from_master(unsafe { native::CGDisplayMirrorsDisplay(display_id) })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = display_id;
        MirrorRole::Own
    }
}

/// Whether `display_id` is one of this Pier's own virtual displays, by the
/// vendor and product every one of them carries.
#[must_use]
pub fn is_pier_display(display_id: u32) -> bool {
    #[cfg(test)]
    if let Some(pier) = crate::attached_desk::fake::is_pier(display_id) {
        return pier;
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: both take a display id by value and return plain values;
        // an id that is gone reads 0, which is no Pier display.
        let (vendor, product) = unsafe {
            (
                native::CGDisplayVendorNumber(display_id),
                native::CGDisplayModelNumber(display_id),
            )
        };
        crate::desk_privacy::is_pier_virtual_display(vendor, product)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = display_id;
        false
    }
}

/// Takes `display_id`, a display this Pier just created, out of any mirror
/// set macOS put it in as a mirror, and reads it back, before anything
/// captures it. `Ok(true)` when it had to.
///
/// # Errors
///
/// The display, and the display it still mirrors, after every attempt the
/// shared rule allows: the session is refused with
/// [`DisplayTruthReason::DisplayMirrored`].
pub fn keep_extended(display_id: u32) -> Result<bool, MirroredDisplay> {
    wait_online(display_id, ONLINE_DEADLINE);
    let mut repair = MirrorRepair::new();
    let mut last_master = 0;
    loop {
        match repair.observe(role(display_id)) {
            MirrorStep::Own { recovered } => {
                if recovered {
                    tracing::info!(
                        target: MEDIA,
                        display_id,
                        master = last_master,
                        "the display was taken out of the mirror set macOS put it in, and reads \
                         back as its own"
                    );
                }
                return Ok(recovered);
            }
            MirrorStep::TakeOut { attempt, master } => {
                last_master = master;
                tracing::warn!(
                    target: MEDIA,
                    display_id,
                    master,
                    attempt,
                    "macOS made the display created for the Deck a mirror of another display; \
                     taking it out of the mirror set"
                );
                if let Err(error) = take_out(display_id) {
                    tracing::warn!(target: MEDIA, display_id, %error, "taking the display out of the mirror set failed");
                }
                std::thread::sleep(SETTLE);
            }
            MirrorStep::GiveUp { master } => return Err(refused(display_id, master)),
            MirrorStep::Spent => return Err(refused(display_id, last_master)),
        }
    }
}

fn refused(display_id: u32, master: u32) -> MirroredDisplay {
    let refused = MirroredDisplay { display_id, master };
    tracing::error!(
        target: MEDIA,
        reason_code = DisplayTruthReason::DisplayMirrored.code(),
        detail = %refused.message(),
        "the display created for the Deck stays a mirror of another display; set it to \
         Extended in Displays settings"
    );
    refused
}

/// Keeps a running session's displays out of mirror sets: someone choosing
/// Mirror during the session, or macOS applying a saved one at a display
/// reconfiguration. Each display is read every [`WATCH_INTERVAL`] and taken
/// out as [`keep_extended`] does; one that stays a mirror is reported once
/// and the session goes on (#842). Dropping it closes the watch's channel
/// and returns at once: the thread is detached, so an async caller never
/// waits on a display transaction, and it stops before its next reading
/// or display. The hand-back stops it first ([`Self::signal_stop`]) and
/// joins it ([`Self::stop_and_join`]) on its blocking teardown thread
/// before the desk is restored and the displays go, so no repair runs
/// while the topology is being torn down.
#[derive(Debug)]
pub struct MirrorWatch {
    stop: std::sync::mpsc::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

impl MirrorWatch {
    /// Starts watching `displays`, the ones this Pier created for the
    /// session. `None` when there are none, or the watch could not start
    /// (logged; the session goes on as before the watch existed).
    #[must_use]
    pub fn start(displays: Vec<u32>) -> Option<Self> {
        if displays.is_empty() {
            return None;
        }
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        match std::thread::Builder::new()
            .name("display-mirror-watch".to_owned())
            .spawn(move || watch(&displays, &stopped))
        {
            // Dropped, the handle detaches: dropping never waits for the
            // thread; only `stop_and_join` does.
            Ok(thread) => Some(Self { stop, thread }),
            Err(error) => {
                tracing::warn!(
                    target: MEDIA,
                    %error,
                    "the display mirror watch could not start; a Mirror chosen during the \
                     session is not undone"
                );
                None
            }
        }
    }
}

impl MirrorWatch {
    /// Tells the watch to stop before its next reading or display, without
    /// waiting: safe on an async executor.
    pub fn signal_stop(&self) {
        // A watch that already returned has dropped its receiver; nothing
        // is left to stop.
        let _ = self.stop.send(());
    }

    /// Stops the watch and waits for its thread, including a display
    /// transaction it is in the middle of. Blocking: call it only from a
    /// thread that may wait (the hand-back's teardown worker), never on an
    /// async executor.
    pub fn stop_and_join(self) {
        let Self { stop, thread } = self;
        let _ = stop.send(());
        drop(stop);
        if thread.join().is_err() {
            tracing::warn!(target: MEDIA, "the display mirror watch panicked");
        }
    }
}

fn watch(displays: &[u32], stopped: &std::sync::mpsc::Receiver<()>) {
    use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
    let mut repairs = vec![MirrorRepair::new(); displays.len()];
    loop {
        match stopped.recv_timeout(WATCH_INTERVAL) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
        }
        for (&display_id, repair) in displays.iter().zip(repairs.iter_mut()) {
            // The session ended (the sender dropped) while the last display
            // was handled: touch no other.
            if !matches!(stopped.try_recv(), Err(TryRecvError::Empty)) {
                return;
            }
            match repair.observe(role(display_id)) {
                MirrorStep::Own { recovered: false } | MirrorStep::Spent => {}
                MirrorStep::Own { recovered: true } => tracing::info!(
                    target: MEDIA,
                    display_id,
                    "the session's display shows its own picture again"
                ),
                MirrorStep::TakeOut { attempt, master } => {
                    tracing::warn!(
                        target: MEDIA,
                        display_id,
                        master,
                        attempt,
                        "the session's display became a mirror of another display; taking it out \
                         of the mirror set"
                    );
                    if let Err(error) = take_out(display_id) {
                        tracing::warn!(target: MEDIA, display_id, %error, "taking the display out of the mirror set failed");
                    }
                }
                MirrorStep::GiveUp { master } => {
                    let _ = refused(display_id, master);
                }
            }
        }
    }
}

fn wait_online(display_id: u32, within: Duration) {
    let deadline = Instant::now() + within;
    while !is_online(display_id) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn is_online(display_id: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: takes a display id by value and returns a boolean.
        unsafe { native::CGDisplayIsOnline(display_id) != 0 }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = display_id;
        true
    }
}

/// One display-configuration transaction that makes `display_id` mirror
/// nothing, saved (`kCGConfigurePermanently`) so macOS forgets the mirror set
/// for this display's identity.
fn take_out(display_id: u32) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        native::unmirror_permanently(display_id)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = display_id;
        Err("display mirror sets are changed on macOS only".to_owned())
    }
}

#[cfg(target_os = "macos")]
mod native {
    type CGDisplayConfigRef = *mut std::ffi::c_void;

    /// `kCGNullDirectDisplay`: mirror nothing.
    const K_CG_NULL_DIRECT_DISPLAY: u32 = 0;
    /// `kCGConfigurePermanently`.
    const K_CG_CONFIGURE_PERMANENTLY: u32 = 2;

    pub(super) fn unmirror_permanently(display_id: u32) -> Result<(), String> {
        let mut config: CGDisplayConfigRef = std::ptr::null_mut();
        // SAFETY: CoreGraphics writes one opaque configuration handle to
        // `config`, which outlives the call.
        let begin = unsafe { CGBeginDisplayConfiguration(&raw mut config) };
        if begin != 0 {
            return Err(format!("CGBeginDisplayConfiguration failed: {begin}"));
        }
        // SAFETY: `config` is the live handle begun above, not yet completed
        // or cancelled; the display ids are plain values.
        let error = unsafe {
            CGConfigureDisplayMirrorOfDisplay(config, display_id, K_CG_NULL_DIRECT_DISPLAY)
        };
        if error != 0 {
            // SAFETY: cancels the live handle once; it is not used again.
            unsafe { CGCancelDisplayConfiguration(config) };
            return Err(format!(
                "CGConfigureDisplayMirrorOfDisplay failed for display {display_id}: {error}"
            ));
        }
        // SAFETY: completes the live handle once, which releases it; it is
        // not used again.
        let complete =
            unsafe { CGCompleteDisplayConfiguration(config, K_CG_CONFIGURE_PERMANENTLY) };
        if complete == 0 {
            Ok(())
        } else {
            Err(format!("CGCompleteDisplayConfiguration failed: {complete}"))
        }
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        pub(super) fn CGDisplayMirrorsDisplay(display: u32) -> u32;
        pub(super) fn CGDisplayIsOnline(display: u32) -> u32;
        pub(super) fn CGDisplayVendorNumber(display: u32) -> u32;
        pub(super) fn CGDisplayModelNumber(display: u32) -> u32;
        fn CGBeginDisplayConfiguration(config: *mut CGDisplayConfigRef) -> i32;
        fn CGConfigureDisplayMirrorOfDisplay(
            config: CGDisplayConfigRef,
            display: u32,
            master: u32,
        ) -> i32;
        fn CGCompleteDisplayConfiguration(config: CGDisplayConfigRef, option: u32) -> i32;
        fn CGCancelDisplayConfiguration(config: CGDisplayConfigRef) -> i32;
    }
}
