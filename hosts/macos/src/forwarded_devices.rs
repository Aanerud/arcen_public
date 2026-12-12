// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Forwarded HID devices on the macOS Pier (ADR 0030 decision 6): a Deck's
//! admitted game controllers and vendor devices, each published as
//! `IOHIDUserDevice`s by its own `hid-injector --bridged-usb --forwarded`
//! child, for as long as the Deck keeps it here and this session's account
//! holds the console.
//!
//! The decisions are shared: the classifier and the administrator's policy
//! (`arcen_usb_bridge::admit_forwarded_device` on
//! `ForwardRoute::MacosHidUserDevice`, whose publish policy is
//! `GameAndVendorOnly`), each device's lifecycle on the connection
//! (`arcen_usb_bridge::device_lifecycle::PierDevices`), the USB host driver
//! as wire frames (`arcen_input::forwarded_hid::ForwardedHidSession`) and the
//! driver check (`arcen_usb_bridge::bound_driver_verdict`, run by the child).
//! This module reads the records, starts and ends the children, sends every
//! `usb_device_result` ahead of a device's first URB, and writes each
//! decision at Level 2.

use arcen_protocol::messages::UsbHardDeviceMsg;
use arcen_usb_bridge::HidForwardPolicy;

/// The session's account on this Mac's console: the one "seat" a macOS
/// Pier gives a forwarded device (`usb.forward.session`).
pub const SEAT: &str = "aqua_console";
/// How long a child may take to publish a device and check its drivers.
#[cfg(feature = "native-tablet")]
const READY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(8);

/// What the handshake settled about device forwarding for one connection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForwardingTerms {
    /// This Pier forwards devices now: virtual HID is available here and
    /// the administrator has not turned forwarding off.
    pub offered: bool,
    /// The Deck reads `usb_device_result` (`usb_hard_devices_v1`).
    pub records: bool,
    /// The Deck offered `usb_hid_forward_v1`.
    pub deck_forwards: bool,
    /// The forwarding policy `usb.passthrough` gives (on unless disabled).
    pub policy: HidForwardPolicy,
    /// The hello's device, when it is a forwarded device rather than a
    /// tablet: attached as device 0 at the start of the stream.
    pub hello_device: Option<UsbHardDeviceMsg>,
    /// Why forwarding is not offered, for the Deck.
    pub unavailable: Option<String>,
}

/// Whether the Deck's offered device is a forwarded HID device (the shared
/// classifier admits it as one), not a tablet or anything else.
#[must_use]
pub fn is_forwardable(device: &UsbHardDeviceMsg) -> bool {
    device.report_descriptors().is_ok_and(|claims| {
        matches!(
            arcen_usb_bridge::classify_claimed_device(device.device_class, &claims),
            arcen_usb_bridge::DeviceAdmission::AdmittedHid(_)
        )
    })
}

/// One record for the Deck's bulk lane, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outbound {
    /// A `usb_device_result`.
    Text(String),
    /// A URB frame.
    Binary(Vec<u8>),
}

#[cfg(feature = "native-tablet")]
pub use attached::ForwardedDevices;

#[cfg(feature = "native-tablet")]
mod attached {
    use super::{ForwardingTerms, Outbound, READY_DEADLINE, SEAT};
    use std::path::PathBuf;
    use std::time::Instant;

    use arcen_input::forwarded_hid::{AuthorizedForward, ForwardedHidSession, ForwardedHidStep};
    use arcen_observability::usb_forward::{self, DeviceRequest};
    use arcen_protocol::messages::{
        DeckUsbDeviceRecord, HELLO_USB_DEVICE, UsbDeviceResultMsg, UsbHardDeviceMsg,
    };
    use arcen_usb_bridge::device_lifecycle::{AttachFinish, DetachOutcome, PierDevices};
    use arcen_usb_bridge::forward_trace::{ForwardRoute as TraceRoute, ForwardSide};
    use arcen_usb_bridge::hid_device_ipc::HidDeviceFrame;
    use arcen_usb_bridge::{
        AttachmentGeneration, ForwardRequest, ForwardRoute, HidReportKind, HidReportRequest,
    };

    use crate::device_owner::{ChildEvent, DeviceOwner};
    use arcen_input::bridged_pen::EndingLog;

    /// Ending logs kept at once; past it the oldest reports at once.
    const MAX_ENDING: usize = 16;

    /// One attached device.
    struct Forwarded {
        handle: u16,
        device: UsbHardDeviceMsg,
        session: ForwardedHidSession,
        owner: Option<DeviceOwner>,
        /// Until the child answered `Ready` (published and checked).
        ready_by: Option<Instant>,
        published: usize,
    }

    impl std::fmt::Debug for Forwarded {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter
                .debug_struct("Forwarded")
                .field("handle", &self.handle)
                .field("generation", &self.session.generation().get())
                .field("published", &self.published)
                .finish_non_exhaustive()
        }
    }

    /// The forwarded devices of one connection.
    #[derive(Debug)]
    pub struct ForwardedDevices {
        devices: PierDevices<Forwarded>,
        terms: ForwardingTerms,
        program: Option<PathBuf>,
        events_tx: tokio::sync::mpsc::Sender<(u64, ChildEvent)>,
        events_rx: tokio::sync::mpsc::Receiver<(u64, ChildEvent)>,
        tick: tokio::time::Interval,
        next_generation: fn() -> AttachmentGeneration,
        /// The forwarding logs of devices that ended while the Deck is still
        /// there, until the Deck answered their last frames.
        ending: Vec<(AttachmentGeneration, EndingLog)>,
        /// The account whose desktop must be on the console, and who holds
        /// it: read again when a child stops, which may be the child seeing
        /// the console leave before this session does (#712 R5-08).
        watch: crate::bridged_tablet::ConsoleWatch,
        holder: fn() -> arcen_session::agent_relay::ConsoleHolder,
    }

    impl ForwardedDevices {
        /// The devices of a connection with `terms`, whose children run
        /// `program`; `tablet` says whether the hello's tablet is on it.
        /// `watch` and `holder` read whether this session's account still
        /// holds the console.
        #[must_use]
        pub fn new(
            terms: ForwardingTerms,
            program: Option<PathBuf>,
            tablet: bool,
            next_generation: fn() -> AttachmentGeneration,
            watch: crate::bridged_tablet::ConsoleWatch,
            holder: fn() -> arcen_session::agent_relay::ConsoleHolder,
        ) -> Self {
            let (events_tx, events_rx) = tokio::sync::mpsc::channel(64);
            let mut tick = tokio::time::interval(arcen_input::forwarded_hid::FORWARDED_HID_POLL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            Self {
                devices: PierDevices::new(usize::from(tablet)),
                terms,
                program,
                events_tx,
                events_rx,
                tick,
                next_generation,
                ending: Vec::new(),
                watch,
                holder,
            }
        }

        /// Whether any device is attached.
        #[must_use]
        pub fn active(&self) -> bool {
            self.devices.active()
        }

        /// Whether [`Self::next`] has anything to wait for: an attached
        /// device, or the log of one that ended.
        #[must_use]
        pub fn needs_next(&self) -> bool {
            self.devices.active() || !self.ending.is_empty()
        }

        /// A completion for a device that is gone (given back, stopped,
        /// revoked): its ending log takes it, or it is dropped. It never
        /// reaches another bridge.
        pub fn late_frame(&mut self, generation: AttachmentGeneration, bytes: &[u8]) {
            if let Some(position) = self
                .ending
                .iter()
                .position(|(ended, _)| *ended == generation)
            {
                if self.ending[position].1.on_deck_frame(bytes, Instant::now()) {
                    self.ending.remove(position);
                }
                return;
            }
            tracing::trace!(
                target: arcen_telemetry::names::target::HID,
                generation = generation.get(),
                "a late completion for a forwarded device that is gone was dropped"
            );
        }

        /// The hello's tablet ended: it no longer counts.
        pub fn tablet_ended(&mut self) {
            self.devices.other_ended();
        }

        /// Whether a completion carrying `generation` is one of these devices'.
        #[must_use]
        pub fn owns(&self, generation: AttachmentGeneration) -> bool {
            self.devices
                .iter()
                .any(|(_, device)| device.session.generation() == generation)
        }

        /// Attaches the hello's forwarded device as device 0, if there is
        /// one; `console` says whether this session's account holds the
        /// console.
        pub fn start(&mut self, console: Result<(), &str>) -> Vec<Outbound> {
            let Some(device) = self.terms.hello_device.take() else {
                return Vec::new();
            };
            match console {
                Ok(()) => self.attach(HELLO_USB_DEVICE, &device, "offered in the hello"),
                Err(reason) => self.refuse(HELLO_USB_DEVICE, &device, reason),
            }
        }

        /// `result`, for a Deck that reads the records.
        #[must_use]
        pub fn answer(&self, result: &UsbDeviceResultMsg) -> Vec<Outbound> {
            self.result(result)
        }

        /// One per-device record from the Deck.
        pub fn on_record(&mut self, record: DeckUsbDeviceRecord) -> Vec<Outbound> {
            match record {
                DeckUsbDeviceRecord::Attach(attach) => {
                    self.attach(attach.device, &attach.usb_device, attach.reason.as_str())
                }
                DeckUsbDeviceRecord::Detach(detach) => {
                    self.detach(detach.device, detach.reason.as_str())
                }
                DeckUsbDeviceRecord::Malformed => {
                    tracing::warn!(
                        target: arcen_telemetry::names::target::HID,
                        "malformed USB device record from the Deck ignored"
                    );
                    Vec::new()
                }
            }
        }

        fn result(&self, result: &UsbDeviceResultMsg) -> Vec<Outbound> {
            if !self.terms.records {
                return Vec::new();
            }
            serde_json::to_string(result)
                .map(|text| vec![Outbound::Text(text)])
                .unwrap_or_default()
        }

        fn refuse(&self, handle: u16, device: &UsbHardDeviceMsg, reason: &str) -> Vec<Outbound> {
            tracing::info!(
                target: arcen_telemetry::names::target::HID,
                handle,
                %reason,
                "forwarded device refused; the session goes on"
            );
            self.result(&UsbDeviceResultMsg::refused(handle, device, reason))
        }

        /// Classifies and admits `device` for this Pier's route, with every step
        /// written at Level 2.
        fn authorize(
            &self,
            handle: u16,
            device: &UsbHardDeviceMsg,
        ) -> Result<AuthorizedForward, String> {
            let identity = usb_forward::offered_identity(device);
            let session = match &self.terms.unavailable {
                Some(reason) if !self.terms.offered => Err(reason.clone()),
                _ if !self.terms.offered => Err("device forwarding is not offered here".to_owned()),
                _ => Ok(()),
            };
            usb_forward::session(
                ForwardSide::Pier,
                Some(identity),
                Some(handle),
                SEAT,
                "forwarded",
                session.as_ref().map(|&()| ()).map_err(String::as_str),
            );
            session?;
            let outcome = AuthorizedForward::new(device).and_then(|forward| {
                let admission = arcen_usb_bridge::classify_claimed_device(
                    device.device_class,
                    &forward.report_descriptors,
                );
                arcen_usb_bridge::admit_forwarded_device(&ForwardRequest {
                    vendor_id: device.vendor_id,
                    product_id: device.product_id,
                    admission: &admission,
                    claims: &forward.report_descriptors,
                    deck_forwards: self.terms.deck_forwards,
                    policy: &self.terms.policy,
                    route: ForwardRoute::MacosHidUserDevice,
                    attached: self.devices.counted(),
                })
                .map(|()| forward)
                .map_err(|refusal| refusal.to_string())
            });
            usb_forward::admission(
                ForwardSide::Pier,
                TraceRoute::IoHidUserDevice,
                Some(device),
                outcome.as_ref().map(|_| ()).map_err(String::as_str),
            );
            outcome
        }

        /// Asks for `device` as `handle`, because of `reason`: refused at once,
        /// or attached and enumerating (its answer goes out ahead of its first
        /// URB).
        pub fn attach(
            &mut self,
            handle: u16,
            device: &UsbHardDeviceMsg,
            reason: &str,
        ) -> Vec<Outbound> {
            usb_forward::request(
                ForwardSide::Pier,
                DeviceRequest::Attach,
                handle,
                Some(device),
                ForwardSide::Deck,
                reason,
            );
            if let Err(refusal) = self.devices.check(
                handle,
                handle == HELLO_USB_DEVICE,
                device.vendor_id,
                device.product_id,
            ) {
                usb_forward::refused(
                    ForwardSide::Pier,
                    Some(usb_forward::offered_identity(device)),
                    &refusal.to_string(),
                );
                return self.refuse(handle, device, &refusal.to_string());
            }
            let forward = match self.authorize(handle, device) {
                Ok(forward) => forward,
                Err(reason) => return self.refuse(handle, device, &reason),
            };
            if self.program.is_none() {
                return self.refuse(handle, device, crate::bridged_tablet::NO_PROGRAM);
            }
            self.devices.begin(handle);
            let generation = (self.next_generation)();
            let log: std::sync::Arc<dyn arcen_usb_bridge::forward_trace::FrameObserver> =
                std::sync::Arc::new(
                    arcen_observability::usb_forward::UsbForwardLog::new(
                        ForwardSide::Pier,
                        TraceRoute::IoHidUserDevice,
                        forward.identity,
                    )
                    .with_handle(handle),
                );
            let started = arcen_input::bridged_pen::contained(|| {
                ForwardedHidSession::start(
                    &forward,
                    ForwardRoute::MacosHidUserDevice.publish_policy(),
                    generation,
                    Instant::now(),
                    Some(log),
                )
            });
            let (session, step) = match started {
                Ok(started) => started,
                Err(reason) => {
                    let _ = self.devices.finish(handle, Err(reason.clone()));
                    return self.refuse(handle, device, &reason);
                }
            };
            let forwarded = Forwarded {
                handle,
                device: device.clone(),
                session,
                owner: None,
                ready_by: None,
                published: 0,
            };
            let mut forwarded = match self.devices.finish(handle, Ok(forwarded)) {
                AttachFinish::Keep(forwarded) => forwarded,
                AttachFinish::GivenBack(forwarded) => {
                    return self.end_quietly(forwarded, "given back to the Deck", false);
                }
                AttachFinish::Failed(reason) => return self.refuse(handle, device, &reason),
            };
            let mut out = self.result(&UsbDeviceResultMsg::attached(
                handle,
                device,
                std::num::NonZeroU64::new(generation.get()).unwrap_or(std::num::NonZeroU64::MIN),
            ));
            tracing::info!(
                target: arcen_telemetry::names::target::HID,
                handle,
                generation = generation.get(),
                vendor_id = device.vendor_id,
                product_id = device.product_id,
                "forwarded device: enumerating"
            );
            match self.apply(&mut forwarded, step) {
                Ok(frames) => {
                    out.extend(frames);
                    self.devices.insert(handle, forwarded);
                }
                Err(reason) => {
                    out.extend(self.end(forwarded, &reason, true));
                }
            }
            out
        }

        /// The Deck gives `handle` back: it ends at once, and the answer says
        /// so. Every other device goes on.
        pub fn detach(&mut self, handle: u16, reason: &str) -> Vec<Outbound> {
            usb_forward::request(
                ForwardSide::Pier,
                DeviceRequest::Detach,
                handle,
                None,
                ForwardSide::Deck,
                reason,
            );
            match self.devices.detach(handle) {
                DetachOutcome::Detached(mut forwarded) => {
                    // The Deck released it already: nothing outstanding is
                    // cancelled on the wire, as on the Linux and Windows
                    // Piers.
                    forwarded.session.released("given back to the Deck");
                    self.result(&UsbDeviceResultMsg::refused(
                        handle,
                        &forwarded.device,
                        "given back to the Deck",
                    ))
                }
                DetachOutcome::WhenAttached | DetachOutcome::Unknown => Vec::new(),
            }
        }

        /// One completion from the Deck for the device with `generation`.
        pub fn on_deck_frame(
            &mut self,
            generation: AttachmentGeneration,
            bytes: &[u8],
        ) -> Vec<Outbound> {
            let Some(handle) = self.handle_of(generation) else {
                return Vec::new();
            };
            self.step(handle, |device| {
                arcen_input::bridged_pen::contained(|| {
                    device.session.on_deck_frame(bytes, Instant::now())
                })
            })
        }

        /// Waits for the next thing a device must act on (a child's frame, a
        /// child going away, a deadline); never resolves while none is attached.
        pub async fn next(&mut self) -> Vec<Outbound> {
            if !self.needs_next() {
                return std::future::pending().await;
            }
            tokio::select! {
                event = self.events_rx.recv() => match event {
                    Some((tag, event)) => self.on_child(tag, event),
                    None => Vec::new(),
                },
                _ = self.tick.tick() => self.on_tick(),
            }
        }

        /// Ends every device because the console left this session's account:
        /// the children are killed at once, so their devices vanish before
        /// another queued report reaches them.
        pub fn revoke(&mut self, reason: &str) -> Vec<Outbound> {
            let mut out = Vec::new();
            for (handle, mut forwarded) in self.devices.drain() {
                if let Some(owner) = forwarded.owner.as_mut() {
                    owner.kill();
                }
                usb_forward::request(
                    ForwardSide::Pier,
                    DeviceRequest::Detach,
                    handle,
                    Some(&forwarded.device),
                    ForwardSide::Pier,
                    reason,
                );
                let device = forwarded.device.clone();
                out.extend(self.end_quietly(forwarded, reason, false));
                out.extend(self.result(&UsbDeviceResultMsg::refused(handle, &device, reason)));
            }
            out
        }

        /// Ends every device with the session; nothing more is sent.
        pub fn shutdown(&mut self) {
            self.ending.clear();
            for (_, mut forwarded) in self.devices.drain() {
                forwarded.session.released("the session ended");
            }
        }

        fn handle_of(&self, generation: AttachmentGeneration) -> Option<u16> {
            self.devices
                .iter()
                .find(|(_, device)| device.session.generation() == generation)
                .map(|(handle, _)| handle)
        }

        /// Runs one step on `handle`; a failure stops that device alone.
        fn step(
            &mut self,
            handle: u16,
            run: impl FnOnce(&mut Forwarded) -> Result<ForwardedHidStep, String>,
        ) -> Vec<Outbound> {
            let Some(mut forwarded) = self.devices.remove(handle) else {
                return Vec::new();
            };
            let result = run(&mut forwarded).and_then(|step| self.apply(&mut forwarded, step));
            match result {
                Ok(out) => {
                    self.devices.insert(handle, forwarded);
                    out
                }
                Err(reason) => self.end(forwarded, &reason, true),
            }
        }

        fn on_child(&mut self, tag: u64, event: ChildEvent) -> Vec<Outbound> {
            let Some(handle) = std::num::NonZeroU64::new(tag)
                .map(AttachmentGeneration::new)
                .and_then(|generation| self.handle_of(generation))
            else {
                // A device that ended already.
                return Vec::new();
            };
            // A child that stopped may have seen the console leave this
            // account before the session did (it watches too). That is the
            // console's end, as `revoke`: nothing is remembered against the
            // device, which may be ticked again once the account is back.
            if matches!(
                event,
                ChildEvent::Gone(_) | ChildEvent::Frame(HidDeviceFrame::Refused { .. })
            ) {
                if let Err(reason) = self.watch.check((self.holder)()) {
                    return self.revoke(reason);
                }
            }
            match event {
                ChildEvent::Gone(reason) => {
                    let forwarded = self.devices.remove(handle);
                    forwarded.map_or_else(Vec::new, |forwarded| self.end(forwarded, &reason, true))
                }
                ChildEvent::Frame(frame) => {
                    self.step(handle, |device| on_child_frame(device, frame))
                }
            }
        }

        fn on_tick(&mut self) -> Vec<Outbound> {
            let now = Instant::now();
            self.ending.retain_mut(|(_, log)| !log.poll(now));
            let handles: Vec<u16> = self.devices.iter().map(|(handle, _)| handle).collect();
            let mut out = Vec::new();
            for handle in handles {
                out.extend(self.step(handle, |device| {
                    if device.ready_by.is_some_and(|deadline| now > deadline) {
                        return Err(
                            "this Mac did not publish and check the device in time".to_owned()
                        );
                    }
                    arcen_input::bridged_pen::contained(|| device.session.poll(now))
                }));
            }
            out
        }

        /// Acts on one shared step: reports and replies go to the child, a plan
        /// to a new child; the wire frames are returned.
        fn apply(
            &self,
            forwarded: &mut Forwarded,
            step: ForwardedHidStep,
        ) -> Result<Vec<Outbound>, String> {
            for (index, report) in step.device_reports {
                owner_of(forwarded)?.send(HidDeviceFrame::Report { index, report })?;
            }
            for (token, result) in step.device_replies {
                let (ok, data) = result.map_or_else(|_| (false, Vec::new()), |data| (true, data));
                owner_of(forwarded)?.send(HidDeviceFrame::ReportReply { token, ok, data })?;
            }
            if let Some(plan) = step.publish {
                self.publish(forwarded, plan)?;
            }
            Ok(step.frames.into_iter().map(Outbound::Binary).collect())
        }

        fn publish(
            &self,
            forwarded: &mut Forwarded,
            plan: Vec<arcen_usb_bridge::BridgedHidDevice>,
        ) -> Result<(), String> {
            let program = self
                .program
                .as_deref()
                .ok_or_else(|| crate::bridged_tablet::NO_PROGRAM.to_owned())?;
            for device in &plan {
                tracing::info!(
                    target: arcen_telemetry::names::target::HID,
                    handle = forwarded.handle,
                    interface = device.interface,
                    usage_page = device.primary_usage_page,
                    usage = device.primary_usage,
                    location_id = device.location_id,
                    "forwarded device: publishing a HID interface; its drivers are checked before any input"
                );
            }
            let owner = DeviceOwner::spawn(
                program,
                &["--bridged-usb", "--forwarded"],
                forwarded.session.generation().get(),
                self.events_tx.clone(),
            )?;
            forwarded.published = plan.len();
            for device in plan {
                owner.send(HidDeviceFrame::Create(device))?;
            }
            owner.send(HidDeviceFrame::Activate)?;
            forwarded.owner = Some(owner);
            forwarded.ready_by = Some(Instant::now() + READY_DEADLINE);
            Ok(())
        }

        /// Ends a device this Pier stopped: the cancellations, then the answer;
        /// its ids are refused for the rest of the connection when `remember`.
        fn end(&mut self, forwarded: Forwarded, reason: &str, remember: bool) -> Vec<Outbound> {
            let handle = forwarded.handle;
            let device = forwarded.device.clone();
            if remember {
                self.devices
                    .remember_refusal(device.vendor_id, device.product_id);
            }
            usb_forward::request(
                ForwardSide::Pier,
                DeviceRequest::Detach,
                handle,
                Some(&device),
                ForwardSide::Pier,
                reason,
            );
            tracing::warn!(
                target: arcen_telemetry::names::target::HID,
                handle,
                %reason,
                "forwarded device stopped; the session goes on"
            );
            let mut out = self.end_quietly(forwarded, reason, true);
            out.extend(self.result(&UsbDeviceResultMsg::refused(handle, &device, reason)));
            out
        }

        /// The cancellations of a device that ends (`failure` when this Pier
        /// stopped it); dropping its child closes the child's input, which
        /// cancels the devices.
        fn end_quietly(
            &mut self,
            mut forwarded: Forwarded,
            reason: &str,
            failure: bool,
        ) -> Vec<Outbound> {
            let frames = forwarded.session.end();
            let generation = forwarded.session.generation();
            if let Some(log) = forwarded
                .session
                .ending_log(reason, failure, Instant::now())
            {
                if self.ending.len() >= MAX_ENDING {
                    // Dropping the oldest reports its end with what is
                    // still unanswered.
                    self.ending.remove(0);
                }
                self.ending.push((generation, log));
            }
            frames.into_iter().map(Outbound::Binary).collect()
        }
    }

    fn owner_of(forwarded: &Forwarded) -> Result<&DeviceOwner, String> {
        forwarded
            .owner
            .as_ref()
            .ok_or_else(|| "the device owner is not running".to_owned())
    }

    /// One frame from a device's child.
    fn on_child_frame(
        forwarded: &mut Forwarded,
        frame: HidDeviceFrame,
    ) -> Result<ForwardedHidStep, String> {
        let now = Instant::now();
        match frame {
            HidDeviceFrame::Ready { devices } if forwarded.ready_by.is_some() => {
                if usize::from(devices) != forwarded.published {
                    return Err("the device owner published the wrong devices".to_owned());
                }
                forwarded.ready_by = None;
                usb_forward::session(
                    ForwardSide::Pier,
                    Some(usb_forward::offered_identity(&forwarded.device)),
                    Some(forwarded.handle),
                    SEAT,
                    "published",
                    Ok(()),
                );
                arcen_input::bridged_pen::contained(|| forwarded.session.devices_created(now))
            }
            // The driver check refused, at once or later: the devices go, and
            // with them the device.
            HidDeviceFrame::Refused { reason } => {
                usb_forward::session(
                    ForwardSide::Pier,
                    Some(usb_forward::offered_identity(&forwarded.device)),
                    Some(forwarded.handle),
                    SEAT,
                    "published",
                    Err(reason.as_str()),
                );
                if let Some(owner) = forwarded.owner.as_mut() {
                    owner.kill();
                }
                Err(reason)
            }
            HidDeviceFrame::GetReport {
                token,
                index,
                kind,
                report_id,
                length,
            } => report_call(forwarded, token, kind, |kind| HidReportRequest::Get {
                index,
                kind,
                report_id,
                length,
            }),
            HidDeviceFrame::SetReport {
                token,
                index,
                kind,
                report_id,
                data,
            } => report_call(forwarded, token, kind, |kind| HidReportRequest::Set {
                index,
                kind,
                report_id,
                data,
            }),
            _ => Err("the device owner broke its contract".to_owned()),
        }
    }

    fn report_call(
        forwarded: &mut Forwarded,
        token: u32,
        kind: u8,
        request: impl FnOnce(HidReportKind) -> HidReportRequest,
    ) -> Result<ForwardedHidStep, String> {
        match HidReportKind::from_request(kind) {
            Some(kind) => forwarded
                .session
                .device_request(token, request(kind), Instant::now()),
            None => Ok(ForwardedHidStep {
                device_replies: vec![(token, Err(arcen_usb_bridge::HidReportFailure::Invalid))],
                ..ForwardedHidStep::default()
            }),
        }
    }

    #[cfg(test)]
    #[allow(clippy::unwrap_used, clippy::expect_used)]
    mod tests {
        use super::*;
        use arcen_protocol::messages::UsbHidReportDescriptorMsg;
        use arcen_usb_bridge::HidForwardPolicy;

        fn watch() -> crate::bridged_tablet::ConsoleWatch {
            crate::bridged_tablet::ConsoleWatch::for_uid(501)
        }

        fn held() -> arcen_session::agent_relay::ConsoleHolder {
            arcen_session::agent_relay::ConsoleHolder::User(501)
        }

        fn generation() -> AttachmentGeneration {
            AttachmentGeneration::new(std::num::NonZeroU64::new(0x4d).unwrap())
        }

        fn pad() -> UsbHardDeviceMsg {
            UsbHardDeviceMsg {
                vendor_id: 0x1209,
                product_id: 0x0042,
                bcd_device: 0x0100,
                device_class: 0,
                speed: arcen_usb_bridge::UsbSpeed::Full,
                hid_report_descriptors: vec![UsbHidReportDescriptorMsg::new(
                    0,
                    arcen_usb_bridge::descriptor_fixtures::GAMEPAD,
                )],
                serial_number: None,
            }
        }

        fn terms(offered: bool) -> ForwardingTerms {
            ForwardingTerms {
                offered,
                records: true,
                deck_forwards: true,
                policy: HidForwardPolicy::default(),
                hello_device: None,
                unavailable: (!offered).then(|| "virtual HID is unavailable".to_owned()),
            }
        }

        fn answer(out: &[Outbound]) -> UsbDeviceResultMsg {
            let text = out
                .iter()
                .find_map(|record| match record {
                    Outbound::Text(text) => Some(text),
                    Outbound::Binary(_) => None,
                })
                .expect("an answer");
            serde_json::from_str(text).unwrap()
        }

        #[tokio::test]
        async fn a_pad_is_attached_before_its_first_urb_and_given_back_on_request() {
            let mut devices = ForwardedDevices::new(
                terms(true),
                Some(PathBuf::from("/nonexistent/arcen-pier-macos")),
                false,
                generation,
                watch(),
                held,
            );
            let out = devices.attach(1, &pad(), "ticked for this host");
            let result = answer(&out);
            assert!(result.accepted, "{}", result.reason.as_str());
            assert_eq!(result.generation.map(std::num::NonZeroU64::get), Some(0x4d));
            // The answer first, then the enumeration's first request.
            assert!(matches!(out.first(), Some(Outbound::Text(_))));
            assert!(matches!(out.get(1), Some(Outbound::Binary(_))));
            assert!(devices.owns(generation()));
            // Given back: the Deck released its transfer already, so the
            // answer alone goes out, no cancellation.
            let out = devices.detach(1, "unticked");
            assert_eq!(out.len(), 1);
            assert!(!answer(&out).accepted);
            assert!(!devices.active());
        }

        #[tokio::test]
        async fn a_device_is_refused_when_this_mac_offers_no_forwarding_or_it_is_not_admitted() {
            let mut devices =
                ForwardedDevices::new(terms(false), None, false, generation, watch(), held);
            let refused = answer(&devices.attach(1, &pad(), "ticked"));
            assert!(!refused.accepted);
            assert_eq!(refused.reason.as_str(), "virtual HID is unavailable");
            // A multi-axis controller is admitted by the classifier and refused
            // by this route.
            let mut devices = ForwardedDevices::new(
                terms(true),
                Some(PathBuf::from("/nonexistent")),
                false,
                generation,
                watch(),
                held,
            );
            let mut multi_axis = pad();
            multi_axis.hid_report_descriptors = vec![UsbHidReportDescriptorMsg::new(
                0,
                arcen_usb_bridge::descriptor_fixtures::MULTI_AXIS_CONTROLLER,
            )];
            let refused = answer(&devices.attach(2, &multi_axis, "ticked"));
            assert!(!refused.accepted);
            assert!(
                refused.reason.as_str().contains("multi-axis"),
                "{}",
                refused.reason.as_str()
            );
            assert!(!devices.active());
            // A Deck that does not read the records hears nothing.
            let mut quiet = ForwardedDevices::new(
                ForwardingTerms {
                    records: false,
                    ..terms(false)
                },
                None,
                false,
                generation,
                watch(),
                held,
            );
            assert!(quiet.attach(1, &pad(), "ticked").is_empty());
        }

        #[tokio::test]
        async fn a_device_whose_drivers_were_refused_is_not_attached_again_on_the_connection() {
            let mut devices = ForwardedDevices::new(
                terms(true),
                Some(PathBuf::from("/nonexistent")),
                false,
                generation,
                watch(),
                held,
            );
            assert!(answer(&devices.attach(1, &pad(), "ticked")).accepted);
            // The child's driver check refused it.
            let out = devices.on_child(
                generation().get(),
                ChildEvent::Frame(HidDeviceFrame::Refused {
                    reason: "interface 0: this host bound IOHIDEventDriver to it".to_owned(),
                }),
            );
            let stopped = answer(&out);
            assert!(!stopped.accepted);
            assert!(stopped.reason.as_str().contains("IOHIDEventDriver"));
            assert!(!devices.active());
            let again = answer(&devices.attach(2, &pad(), "plugged in"));
            assert!(!again.accepted);
            assert!(again.reason.as_str().contains("refused on this connection"));
        }
        /// A child that stops because the console left this account, seen
        /// by the child first, ends every device as the console's loss: the
        /// device is not remembered as refused, so once the account is back
        /// it may be ticked again (#712 R5-08).
        #[tokio::test]
        async fn a_child_that_saw_the_console_leave_is_not_a_refused_device() {
            use std::sync::atomic::{AtomicU32, Ordering};
            static HOLDER: AtomicU32 = AtomicU32::new(501);
            fn holder() -> arcen_session::agent_relay::ConsoleHolder {
                arcen_session::agent_relay::ConsoleHolder::User(HOLDER.load(Ordering::SeqCst))
            }
            let mut devices = ForwardedDevices::new(
                terms(true),
                Some(PathBuf::from("/nonexistent")),
                false,
                generation,
                watch(),
                holder,
            );
            for event in [
                ChildEvent::Frame(HidDeviceFrame::Refused {
                    reason: crate::bridged_tablet::CONSOLE_TO_OTHER_USER.to_owned(),
                }),
                ChildEvent::Gone("the device owner exited".to_owned()),
            ] {
                HOLDER.store(501, Ordering::SeqCst);
                assert!(answer(&devices.attach(1, &pad(), "ticked")).accepted);
                // Fast User Switch: the child noticed first.
                HOLDER.store(502, Ordering::SeqCst);
                let stopped = answer(&devices.on_child(generation().get(), event));
                assert!(!stopped.accepted);
                assert_eq!(
                    stopped.reason.as_str(),
                    crate::bridged_tablet::CONSOLE_TO_OTHER_USER
                );
                assert!(!devices.active());
                // Switched back: the same controller is attached again.
                HOLDER.store(501, Ordering::SeqCst);
                let again = answer(&devices.attach(2, &pad(), "plugged in"));
                assert!(again.accepted, "{}", again.reason.as_str());
                let _ = devices.detach(2, "unticked");
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use arcen_protocol::messages::UsbHidReportDescriptorMsg;

    fn pad() -> UsbHardDeviceMsg {
        UsbHardDeviceMsg {
            vendor_id: 0x1209,
            product_id: 0x0042,
            bcd_device: 0x0100,
            device_class: 0,
            speed: arcen_usb_bridge::UsbSpeed::Full,
            hid_report_descriptors: vec![UsbHidReportDescriptorMsg::new(
                0,
                arcen_usb_bridge::descriptor_fixtures::GAMEPAD,
            )],
            serial_number: None,
        }
    }

    #[test]
    fn only_a_device_the_classifier_admits_for_forwarding_takes_this_path() {
        assert!(is_forwardable(&pad()));
        let mut tablet = pad();
        tablet.hid_report_descriptors = vec![UsbHidReportDescriptorMsg::new(
            0,
            arcen_usb_bridge::INTUOS5_PEN_REPORT_DESCRIPTOR,
        )];
        assert!(!is_forwardable(&tablet));
    }
}
