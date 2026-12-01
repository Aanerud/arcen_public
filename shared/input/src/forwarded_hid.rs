// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A forwarded HID device on a Pier that publishes it as HID devices of its
//! own (the macOS Pier's `IOHIDUserDevice`s, ADR 0030 decision 6): the
//! shared USB host driver ([`arcen_usb_bridge::HidHostAdapter`]) over the
//! URB bridge, as wire frames in and out. Everything but the OS calls.
//!
//! The host's input reports cannot reach a published device before the
//! platform says it was checked: the adapter submits no interrupt transfer —
//! the only transfer that carries input — until [`ForwardedHidSession::devices_created`],
//! which a platform calls only once its post-publish driver check passed
//! ([`arcen_usb_bridge::bound_driver_verdict`]). Until then there is no input
//! report to hold.

use arcen_protocol::messages::UsbHardDeviceMsg;
use arcen_protocol::{decode_usb_urb_complete, encode_usb_urb_cancel};
use arcen_usb_bridge::forward_trace::FrameObserver;
use arcen_usb_bridge::{
    AttachmentGeneration, BridgedHidDevice, HidHostAdapter, HidHostOutput, HidHostPhase,
    HidHostStats, HidPublishPolicy, HidReportFailure, HidReportRequest, InterfaceReportDescriptor,
    PublishRefusal, UsbDeviceId,
};
use std::sync::Arc;
use std::time::Instant;

/// How often a session polls a forwarded device ([`ForwardedHidSession::poll`]).
pub use crate::bridged_pen::BRIDGED_PEN_POLL as FORWARDED_HID_POLL;

/// A forwarded device a Pier agreed to publish: the Deck's facts and its
/// claimed report descriptors, admitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedForward {
    /// The Deck's facts, for its answers.
    pub device: UsbHardDeviceMsg,
    /// Its claimed identity; logged, never trusted.
    pub identity: UsbDeviceId,
    /// Every HID interface's report descriptor, as admitted.
    pub report_descriptors: Vec<InterfaceReportDescriptor>,
}

impl AuthorizedForward {
    /// `device` with its decoded claims.
    ///
    /// # Errors
    ///
    /// Why its report descriptors cannot be read.
    pub fn new(device: &UsbHardDeviceMsg) -> Result<Self, String> {
        let report_descriptors = device
            .report_descriptors()
            .map_err(|error| format!("the Deck's HID report descriptors are malformed: {error}"))?;
        Ok(Self {
            device: device.clone(),
            identity: UsbDeviceId {
                vendor_id: device.vendor_id,
                product_id: device.product_id,
                bcd_device: device.bcd_device,
            },
            report_descriptors,
        })
    }
}

/// What a Pier must do after one step.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ForwardedHidStep {
    /// Wire frames for the Deck's bulk lane, in order.
    pub frames: Vec<Vec<u8>>,
    /// Publish these devices, check the drivers the host bound, then call
    /// [`ForwardedHidSession::devices_created`].
    pub publish: Option<Vec<BridgedHidDevice>>,
    /// Input reports for published devices.
    pub device_reports: Vec<(u8, Vec<u8>)>,
    /// Answers to published devices' report requests.
    pub device_replies: Vec<(u32, Result<Vec<u8>, HidReportFailure>)>,
}

/// One forwarded device as wire frames.
#[derive(Debug)]
pub struct ForwardedHidSession {
    adapter: HidHostAdapter,
    /// Sees every frame in and out, once (the platform's forwarding log).
    observer: Option<Arc<dyn FrameObserver>>,
}

impl ForwardedHidSession {
    /// Starts enumerating `forward` for a host publishing what `policy`
    /// allows; returns the first frames for the Deck.
    ///
    /// # Errors
    ///
    /// Why the device could not start.
    pub fn start(
        forward: &AuthorizedForward,
        policy: HidPublishPolicy,
        generation: AttachmentGeneration,
        now: Instant,
        observer: Option<Arc<dyn FrameObserver>>,
    ) -> Result<(Self, ForwardedHidStep), String> {
        let adapter = HidHostAdapter::new(
            forward.identity,
            forward.report_descriptors.clone(),
            generation,
        )
        .with_publish_policy(policy);
        if let Some(observer) = &observer {
            let interfaces: Vec<u8> = forward
                .report_descriptors
                .iter()
                .map(|claim| claim.interface)
                .collect();
            observer.attached(generation, &interfaces, &[]);
        }
        let mut session = Self { adapter, observer };
        let outputs = session
            .adapter
            .start(now)
            .map_err(|error| session.failure(&error))?;
        let step = session.step(outputs)?;
        Ok((session, step))
    }

    /// The generation every URB of this device carries.
    #[must_use]
    pub const fn generation(&self) -> AttachmentGeneration {
        self.adapter.generation()
    }

    /// Where the host driver is.
    #[must_use]
    pub const fn phase(&self) -> HidHostPhase {
        self.adapter.phase()
    }

    /// Counters so far.
    #[must_use]
    pub const fn stats(&self) -> HidHostStats {
        self.adapter.stats()
    }

    /// Interfaces the publish policy withheld, and why.
    #[must_use]
    pub fn withheld(&self) -> &[(u8, PublishRefusal)] {
        self.adapter.withheld()
    }

    /// One `UsbBridgeUrbComplete` frame from the Deck.
    ///
    /// # Errors
    ///
    /// Why the device ended.
    pub fn on_deck_frame(
        &mut self,
        bytes: &[u8],
        now: Instant,
    ) -> Result<ForwardedHidStep, String> {
        if let Some(observer) = &self.observer {
            observer.frame(bytes);
        }
        let (header, payload) = decode_usb_urb_complete(bytes)
            .map_err(|error| format!("malformed USB completion: {error:?}"))?;
        if header.generation != self.adapter.generation() {
            return Err("a USB completion for another device".to_owned());
        }
        let outputs = self
            .adapter
            .on_completion(header.urb_id, header.status, payload, now)
            .map_err(|error| self.failure(&error))?;
        self.step(outputs)
    }

    /// Deadlines and idle transfers; call it every [`FORWARDED_HID_POLL`].
    ///
    /// # Errors
    ///
    /// Why the device ended.
    pub fn poll(&mut self, now: Instant) -> Result<ForwardedHidStep, String> {
        let outputs = self
            .adapter
            .poll(now)
            .map_err(|error| self.failure(&error))?;
        self.step(outputs)
    }

    /// The host published every device of [`ForwardedHidStep::publish`] and
    /// its driver check passed: input starts now.
    ///
    /// # Errors
    ///
    /// Why the device ended.
    pub fn devices_created(&mut self, now: Instant) -> Result<ForwardedHidStep, String> {
        let outputs = self
            .adapter
            .devices_created(now)
            .map_err(|error| self.failure(&error))?;
        self.step(outputs)
    }

    /// A report request from a published device.
    ///
    /// # Errors
    ///
    /// Why the device ended.
    pub fn device_request(
        &mut self,
        token: u32,
        request: HidReportRequest,
        now: Instant,
    ) -> Result<ForwardedHidStep, String> {
        let outputs = self.adapter.request_report(token, request, now);
        self.step(outputs)
    }

    /// Ends the device: the cancellations of everything outstanding, for a
    /// Deck still there. Calling it again yields nothing.
    pub fn end(&mut self) -> Vec<Vec<u8>> {
        let generation = self.adapter.generation();
        let frames: Vec<Vec<u8>> = self
            .adapter
            .shutdown()
            .into_iter()
            .filter_map(|output| match output {
                HidHostOutput::Cancel(urb) => Some(encode_usb_urb_cancel(generation, urb).to_vec()),
                _ => None,
            })
            .collect();
        self.observe(&frames);
        frames
    }

    /// Ends a device the Deck no longer holds (it gave the device back, or
    /// the session ended): what is outstanding ends here, as it already
    /// ended on the Deck, with no cancellation on the wire or in the
    /// forwarding log, and the end is reported at once. Call it once,
    /// instead of [`Self::end`].
    pub fn released(&mut self, reason: &str) {
        let _ = self.adapter.shutdown();
        self.notify_ended(reason, false);
    }

    /// The forwarding log of a device [`Self::end`] ended while the Deck is
    /// still there: the end is reported now when nothing is outstanding,
    /// otherwise by the returned log once the Deck answered the last frames
    /// (or [`crate::bridged_pen::END_DRAIN`] passed).
    #[must_use]
    pub fn ending_log(
        &self,
        reason: &str,
        failure: bool,
        now: Instant,
    ) -> Option<crate::bridged_pen::EndingLog> {
        crate::bridged_pen::EndingLog::begin(self.observer.as_ref()?, reason, failure, now)
    }

    /// Tells the observer the device ended; `failure` when a forwarding
    /// failure ended it. Call it once, after the last frames.
    pub fn notify_ended(&self, reason: &str, failure: bool) {
        if let Some(observer) = &self.observer {
            observer.ended(reason, failure);
        }
    }

    fn failure(&self, error: &arcen_usb_bridge::HidHostError) -> String {
        if let (arcen_usb_bridge::HidHostError::Guard(violation), Some(observer)) =
            (error, &self.observer)
        {
            observer.guard_violation(violation);
        }
        error.to_string()
    }

    fn observe(&self, frames: &[Vec<u8>]) {
        if let Some(observer) = &self.observer {
            for frame in frames {
                observer.frame(frame);
            }
        }
    }

    fn step(&self, outputs: Vec<HidHostOutput>) -> Result<ForwardedHidStep, String> {
        let generation = self.adapter.generation();
        let mut step = ForwardedHidStep::default();
        for output in outputs {
            match output {
                HidHostOutput::Submit(urb) => step
                    .frames
                    .push(crate::bridged_pen::submit_frame(generation, &urb)?),
                HidHostOutput::Cancel(urb) => {
                    step.frames
                        .push(encode_usb_urb_cancel(generation, urb).to_vec());
                }
                HidHostOutput::CreateDevices(plan) => step.publish = Some(plan),
                HidHostOutput::Report { index, report } => {
                    step.device_reports.push((index, report));
                }
                HidHostOutput::ReportReply { token, result } => {
                    step.device_replies.push((token, result));
                }
            }
        }
        self.observe(&step.frames);
        Ok(step)
    }
}

#[cfg(test)]
#[path = "forwarded_hid_tests.rs"]
mod tests;
