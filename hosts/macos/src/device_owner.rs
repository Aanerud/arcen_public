// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The entitled `hid-injector` child that owns one attachment's published
//! `IOHIDUserDevice`s (ADR 0022 §9), seen from the session: started with its
//! pipes, fed frames without ever blocking the session, read on its own
//! thread, and reaped off the session's thread when it is dropped. A Native
//! tablet and every forwarded device each have one.

use arcen_usb_bridge::hid_device_ipc::HidDeviceFrame;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::time::{Duration, Instant};

/// Frames waiting for the child; a child that falls this far behind ends
/// its attachment rather than losing a report.
const CHILD_BACKLOG: usize = 512;
/// How long the child gets to exit after its input closes.
const CHILD_EXIT: Duration = Duration::from_millis(500);

/// What the child did.
#[derive(Debug)]
pub enum ChildEvent {
    /// A frame from it.
    Frame(HidDeviceFrame),
    /// It went away, and why.
    Gone(String),
}

/// One running device owner.
#[derive(Debug)]
pub struct DeviceOwner {
    child: Option<Child>,
    to_child: Option<SyncSender<HidDeviceFrame>>,
}

impl DeviceOwner {
    /// Starts `program hid-injector <args>`; its frames arrive on `events`,
    /// each tagged with `tag`. Called inside the attachment it serves, so
    /// the child is given that attachment's grant first (#777).
    ///
    /// # Errors
    ///
    /// Why it could not start.
    pub fn spawn(
        program: &Path,
        args: &[&str],
        tag: u64,
        events: tokio::sync::mpsc::Sender<(u64, ChildEvent)>,
    ) -> Result<Self, String> {
        let grant = crate::hid_grant::for_child();
        let mut child = Command::new(program)
            .arg("hid-injector")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|error| format!("could not start the device owner: {error}"))?;
        let input = child.stdin.take();
        let output = child.stdout.take();
        let (Some(mut input), Some(mut output)) = (input, output) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("the device owner has no pipes".to_owned());
        };
        let (to_child, queue) = sync_channel::<HidDeviceFrame>(CHILD_BACKLOG);
        std::thread::Builder::new()
            .name("arcen-hid-owner-writer".to_owned())
            .spawn(move || {
                if crate::hid_grant::write_preamble(&mut input, grant).is_err() {
                    return;
                }
                while let Ok(frame) = queue.recv() {
                    if frame.write_to(&mut input).is_err() {
                        return;
                    }
                }
                // The queue closed: dropping `input` closes the child's
                // standard input, which is its signal to cancel the devices
                // and exit.
            })
            .map_err(|error| format!("could not start the device writer: {error}"))?;
        std::thread::Builder::new()
            .name("arcen-hid-owner-reader".to_owned())
            .spawn(move || {
                loop {
                    let event = match HidDeviceFrame::read_from(&mut output) {
                        Ok(Some(frame)) => ChildEvent::Frame(frame),
                        Ok(None) => ChildEvent::Gone("the device owner exited".to_owned()),
                        Err(error) => ChildEvent::Gone(format!("the device owner: {error}")),
                    };
                    let gone = matches!(event, ChildEvent::Gone(_));
                    if events.blocking_send((tag, event)).is_err() || gone {
                        return;
                    }
                }
            })
            .map_err(|error| format!("could not start the device reader: {error}"))?;
        Ok(Self {
            child: Some(child),
            to_child: Some(to_child),
        })
    }

    /// Queues one frame for the child, never waiting.
    ///
    /// # Errors
    ///
    /// The child fell behind or stopped.
    pub fn send(&self, frame: HidDeviceFrame) -> Result<(), String> {
        let sender = self
            .to_child
            .as_ref()
            .ok_or_else(|| "the device owner is not running".to_owned())?;
        sender.try_send(frame).map_err(|error| match error {
            TrySendError::Full(_) => "the device owner fell behind".to_owned(),
            TrySendError::Disconnected(_) => "the device owner stopped".to_owned(),
        })
    }

    /// Kills the child now (by its pid, through its handle): the kernel
    /// destroys its devices with it, and no report still queued for it is
    /// delivered.
    pub fn kill(&mut self) {
        drop(self.to_child.take());
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
        }
    }
}

impl Drop for DeviceOwner {
    fn drop(&mut self) {
        drop(self.to_child.take());
        if let Some(mut child) = self.child.take() {
            // Off the session's thread: the child normally exits within
            // milliseconds of its input closing.
            let _ = std::thread::Builder::new()
                .name("arcen-hid-owner-reaper".to_owned())
                .spawn(move || {
                    let deadline = Instant::now() + CHILD_EXIT;
                    while Instant::now() < deadline {
                        if child.try_wait().is_ok_and(|status| status.is_some()) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                });
        }
    }
}
