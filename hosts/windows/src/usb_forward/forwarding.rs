// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! One attachment's forwarded devices in the session agent: the Deck's
//! per-device records (`usb_device_attach`, `usb_device_detach`) in, a
//! `usb_device_result` for each out, the shared lifecycle
//! (`device_lifecycle::PierDevices`), the input gate between the Deck's
//! answers and usbip-win2, the console watch, and every decision at
//! Level 2 (`usb.forward.*`).

use std::collections::{BTreeSet, HashMap};
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;

use arcen_observability::usb_forward::{self, DeviceRequest};
use arcen_protocol::messages::{UsbDeviceResultMsg, UsbHardDeviceMsg, HELLO_USB_DEVICE};
use arcen_usb_bridge::device_lifecycle::{
    AttachFinish, AttachRefusal, DetachOutcome, GateRefusal, GateStep, InputGate, PierDevices,
};
use arcen_usb_bridge::forward_trace::{ForwardRoute as TraceRoute, ForwardSide};
use arcen_usb_bridge::{AttachmentGeneration, ForwardRequest, ForwardRoute};
use tokio::sync::{mpsc, oneshot};

use super::device::{self, Device, DeviceEvent};
use super::{ForwardPlan, UsbipAction, UsbipReply, UsbipRequest};

/// Longest the agent waits for the service to run one `usbip.exe` command.
const BROKER_TIMEOUT: Duration = Duration::from_secs(30);
/// How often an attachment with devices checks it still owns the console.
const CONSOLE_CHECK: Duration = Duration::from_secs(1);

/// What the agent sends: to the Deck (records and URB frames), or to the
/// service (`usbip.exe` requests); the service keeps its own.
#[derive(Debug)]
pub(crate) enum Outbound {
    Text(String),
    Binary(Vec<u8>),
}

/// Asks the LocalSystem service to run `usbip.exe` (usbip-win2's controller
/// is administrators-only), and matches its answers.
#[derive(Clone)]
pub(crate) struct BrokerClient {
    requests: mpsc::Sender<String>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<UsbipReply>>>>,
    next: Arc<AtomicU64>,
}

impl BrokerClient {
    /// Runs `action` through the service: an attach's hub port.
    ///
    /// # Errors
    ///
    /// The service refused or failed it, or did not answer in time.
    pub(crate) async fn call(&self, action: UsbipAction) -> Result<Option<u16>, String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (answer, reply) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, answer);
        let text = serde_json::to_string(&UsbipRequest::new(id, action))
            .map_err(|error| error.to_string())?;
        self.requests
            .send(text)
            .await
            .map_err(|_| "the attachment ended".to_owned())?;
        let reply = tokio::time::timeout(BROKER_TIMEOUT, reply).await;
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        match reply {
            Ok(Ok(reply)) => reply.error.map_or(Ok(reply.port), Err),
            Ok(Err(_)) => Err("the attachment ended".to_owned()),
            Err(_) => Err("the Pier service did not run usbip in time".to_owned()),
        }
    }

    fn deliver(&self, reply: UsbipReply) {
        if let Some(answer) = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&reply.id)
        {
            let _ = answer.send(reply);
        }
    }
}

type Attached = (u16, UsbHardDeviceMsg, Result<Box<Device>, String>);

/// What happened.
#[derive(Debug)]
pub(crate) enum ForwardEvent {
    Attached(Attached),
    Device(u16, DeviceEvent),
    Request(String),
    Console,
}

impl std::fmt::Debug for BrokerClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("BrokerClient")
    }
}

/// One attachment's forwarded devices.
pub(crate) struct DeviceForwarding {
    plan: ForwardPlan,
    devices: PierDevices<Box<Device>>,
    broker: BrokerClient,
    requests: mpsc::Receiver<String>,
    done_tx: mpsc::Sender<Attached>,
    done_rx: mpsc::Receiver<Attached>,
    /// Every generation this connection gave a device: a late answer for
    /// one is dropped here, never handed to Native tablet.
    issued: BTreeSet<u64>,
    console: tokio::time::Interval,
    /// Devices attach only while the session owns the console (off only in
    /// the lab harness, which runs outside any desktop).
    console_required: bool,
}

impl DeviceForwarding {
    pub(crate) fn new(plan: ForwardPlan) -> Self {
        let (requests_tx, requests) = mpsc::channel(32);
        let (done_tx, done_rx) = mpsc::channel(8);
        let mut console = tokio::time::interval(CONSOLE_CHECK);
        console.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self {
            devices: PierDevices::new(plan.others),
            plan,
            broker: BrokerClient {
                requests: requests_tx,
                pending: Arc::default(),
                next: Arc::new(AtomicU64::new(1)),
            },
            requests,
            done_tx,
            done_rx,
            issued: BTreeSet::new(),
            console,
            console_required: true,
        }
    }

    /// The lab harness's forwarding, which runs in no desktop session.
    #[cfg(feature = "usb-forward-lab")]
    pub(crate) fn lab_without_console(mut self) -> Self {
        self.console_required = false;
        self
    }

    fn console(&self) -> Result<(), String> {
        if self.console_required {
            console_live()
        } else {
            Ok(())
        }
    }

    /// The hello's device, when it is a forwarded one, attaches as device 0.
    pub(crate) async fn start(&mut self) -> Vec<Outbound> {
        match self.plan.hello_device.take() {
            Some(device) => {
                self.attach(HELLO_USB_DEVICE, device, "offered in the hello")
                    .await
            }
            None => Vec::new(),
        }
    }

    /// The service answered a `usbip.exe` request.
    pub(crate) fn deliver(&self, reply: UsbipReply) {
        self.broker.deliver(reply);
    }

    fn result(&self, record: &UsbDeviceResultMsg) -> Vec<Outbound> {
        if !self.plan.records {
            return Vec::new();
        }
        serde_json::to_string(record)
            .map(|text| vec![Outbound::Text(text)])
            .unwrap_or_default()
    }

    fn refuse(&self, handle: u16, device: &UsbHardDeviceMsg, reason: &str) -> Vec<Outbound> {
        tracing::info!(target: crate::logging::INPUT, handle, %reason, "forwarded device refused; the session goes on");
        self.result(&UsbDeviceResultMsg::refused(handle, device, reason))
    }

    /// Decides `device` for this route and this session; every step is
    /// written at Level 2.
    fn authorize(
        &self,
        handle: u16,
        device: &UsbHardDeviceMsg,
    ) -> Result<device::Authorized, String> {
        let identity = usb_forward::offered_identity(device);
        if let Some(reason) = &self.plan.unavailable {
            usb_forward::refused(ForwardSide::Pier, Some(identity), reason);
            return Err(reason.clone());
        }
        let session = self.console();
        usb_forward::session(
            ForwardSide::Pier,
            Some(identity),
            Some(handle),
            "console",
            "usbip-win2",
            session.as_ref().map(|_| ()).map_err(String::as_str),
        );
        session?;
        let interfaces: Vec<u8> = device
            .hid_report_descriptors
            .iter()
            .map(|claim| claim.interface)
            .collect();
        usb_forward::device_seen(ForwardSide::Pier, identity, &interfaces);
        let claims = device.report_descriptors().map_err(|error| {
            let reason = format!("the Deck's HID report descriptors are malformed: {error}");
            usb_forward::refused(ForwardSide::Pier, Some(identity), &reason);
            reason
        })?;
        let admission = arcen_usb_bridge::classify_claimed_device(device.device_class, &claims);
        usb_forward::classified_device(ForwardSide::Pier, identity, &admission);
        let decision = arcen_usb_bridge::admit_forwarded_device(&ForwardRequest {
            vendor_id: device.vendor_id,
            product_id: device.product_id,
            admission: &admission,
            claims: &claims,
            deck_forwards: self.plan.deck_forwards,
            policy: &self.plan.policy,
            route: ForwardRoute::WindowsUsbip,
            attached: self.devices.counted(),
        });
        if let Err(refusal) = decision {
            usb_forward::forward_refused(
                ForwardSide::Pier,
                TraceRoute::UsbipWin2,
                identity,
                &refusal,
            );
            return Err(refusal.to_string());
        }
        // Nothing the node proof would refuse is ever attached.
        if let Err(refusal) = arcen_usb_bridge::windows_usbip::check_before_attach(&claims) {
            let reason = refusal.to_string();
            usb_forward::refused(ForwardSide::Pier, Some(identity), &reason);
            return Err(reason);
        }
        usb_forward::admitted(ForwardSide::Pier, TraceRoute::UsbipWin2, identity);
        Ok(device::Authorized {
            device: device.clone(),
            claims,
        })
    }

    fn fresh_generation(&self) -> AttachmentGeneration {
        loop {
            let mut bytes = [0_u8; 8];
            let _ = getrandom::getrandom(&mut bytes);
            let value = u64::from_le_bytes(bytes) >> 1;
            if let Some(value) = NonZeroU64::new(value) {
                if !self.issued.contains(&value.get()) {
                    return AttachmentGeneration::new(value);
                }
            }
        }
    }

    /// The Deck asks for `device` as `handle` because of `reason`: refused
    /// at once (the answer goes out now), or attached off the loop
    /// ([`Self::next_event`] brings the outcome).
    pub(crate) async fn attach(
        &mut self,
        handle: u16,
        device: UsbHardDeviceMsg,
        reason: &str,
    ) -> Vec<Outbound> {
        usb_forward::request(
            ForwardSide::Pier,
            DeviceRequest::Attach,
            handle,
            Some(&device),
            ForwardSide::Deck,
            reason,
        );
        let checked = self.devices.check(
            handle,
            handle == HELLO_USB_DEVICE,
            device.vendor_id,
            device.product_id,
        );
        if let Err(refusal @ AttachRefusal::RefusedEarlier { .. }) = &checked {
            usb_forward::refused(
                ForwardSide::Pier,
                Some(usb_forward::offered_identity(&device)),
                &refusal.to_string(),
            );
        }
        let authorized = checked
            .map_err(|refusal| refusal.to_string())
            .and_then(|()| self.authorize(handle, &device));
        let authorized = match authorized {
            Ok(authorized) => authorized,
            Err(reason) => return self.refuse(handle, &device, &reason),
        };
        self.devices.begin(handle);
        let generation = self.fresh_generation();
        self.issued.insert(generation.get());
        let broker = self.broker.clone();
        let done = self.done_tx.clone();
        tokio::spawn(async move {
            let result = device::attach(authorized, handle, generation, broker)
                .await
                .map(Box::new);
            let _ = done.send((handle, device, result)).await;
        });
        Vec::new()
    }

    /// The Deck gives `handle` back.
    pub(crate) async fn detach(&mut self, handle: u16, reason: &str) -> Vec<Outbound> {
        usb_forward::request(
            ForwardSide::Pier,
            DeviceRequest::Detach,
            handle,
            None,
            ForwardSide::Deck,
            reason,
        );
        if let DetachOutcome::Detached(device) = self.devices.detach(handle) {
            let record = device.device.clone();
            device
                .stop(&format!("given back to the Deck: {reason}"), true)
                .await;
            return self.result(&UsbDeviceResultMsg::refused(
                handle,
                &record,
                "given back to the Deck",
            ));
        }
        Vec::new()
    }

    /// Stops `handle` on this side; a refused device (`remember`) is not
    /// attached again on this connection.
    async fn stop(&mut self, handle: u16, reason: &str, remember: bool) -> Vec<Outbound> {
        let Some(mut device) = self.devices.remove(handle) else {
            return Vec::new();
        };
        let dropped = device.gate.refuse();
        let record = device.device.clone();
        if remember {
            self.devices
                .remember_refusal(record.vendor_id, record.product_id);
        }
        if dropped > 0 {
            tracing::info!(target: crate::logging::INPUT, handle, dropped, "the refused device's held input reports were dropped; none reached the host");
        }
        usb_forward::request(
            ForwardSide::Pier,
            DeviceRequest::Detach,
            handle,
            Some(&record),
            ForwardSide::Pier,
            reason,
        );
        tracing::warn!(target: crate::logging::INPUT, handle, %reason, "forwarded device stopped; the session goes on");
        device.stop(reason, true).await;
        self.result(&UsbDeviceResultMsg::refused(handle, &record, reason))
    }

    /// The next thing to act on (pending forever while there is none).
    /// Cancel-safe.
    pub(crate) async fn next_event(&mut self) -> ForwardEvent {
        let active = self.devices.active();
        let devices = &mut self.devices;
        tokio::select! {
            Some(attached) = self.done_rx.recv() => ForwardEvent::Attached(attached),
            Some(request) = self.requests.recv() => ForwardEvent::Request(request),
            _ = self.console.tick(), if active => ForwardEvent::Console,
            (handle, event) = std::future::poll_fn(|context| {
                for (handle, device) in devices.iter_mut() {
                    if let Poll::Ready(Some(event)) = device.events.poll_recv(context) {
                        return Poll::Ready((handle, event));
                    }
                }
                Poll::Pending
            }) => ForwardEvent::Device(handle, event),
        }
    }

    /// Acts on `event`.
    pub(crate) async fn handle(&mut self, event: ForwardEvent) -> Vec<Outbound> {
        match event {
            ForwardEvent::Request(text) => vec![Outbound::Text(text)],
            ForwardEvent::Attached((handle, device, result)) => {
                match self.devices.finish(handle, result) {
                    AttachFinish::Keep(attached) => {
                        let generation =
                            NonZeroU64::new(attached.generation.get()).unwrap_or(NonZeroU64::MIN);
                        // The answer goes ahead of the device's first URB.
                        let out =
                            self.result(&UsbDeviceResultMsg::attached(handle, &device, generation));
                        self.devices.insert(handle, attached);
                        out
                    }
                    AttachFinish::GivenBack(attached) => {
                        attached
                            .stop("given back to the Deck while attaching", true)
                            .await;
                        self.result(&UsbDeviceResultMsg::refused(
                            handle,
                            &device,
                            "given back to the Deck",
                        ))
                    }
                    AttachFinish::Failed(reason) => self.refuse(handle, &device, &reason),
                }
            }
            ForwardEvent::Device(handle, DeviceEvent::Frame(frame)) => {
                let followed = self
                    .devices
                    .get_mut(handle)
                    .map_or(Ok(()), |device| follow_outbound(&mut device.gate, &frame));
                match followed {
                    Ok(()) => vec![Outbound::Binary(frame)],
                    Err(refusal) => self.stop(handle, &refusal.to_string(), true).await,
                }
            }
            ForwardEvent::Device(handle, DeviceEvent::Verdict(Ok(()))) => {
                self.proved(handle).await;
                Vec::new()
            }
            ForwardEvent::Device(handle, DeviceEvent::Verdict(Err(reason))) => {
                self.stop(handle, &reason, true).await
            }
            ForwardEvent::Device(handle, DeviceEvent::Ended { reason, remember }) => {
                let Some(mut device) = self.devices.remove(handle) else {
                    return Vec::new();
                };
                device.gate.refuse();
                if remember {
                    self.devices
                        .remember_refusal(device.device.vendor_id, device.device.product_id);
                }
                let record = device.device.clone();
                device.log.detached(&reason);
                tracing::warn!(target: crate::logging::INPUT, handle, %reason, "forwarded device ended; the session goes on");
                self.result(&UsbDeviceResultMsg::refused(handle, &record, &reason))
            }
            ForwardEvent::Console => match self.console() {
                Ok(()) => Vec::new(),
                Err(reason) => {
                    let handles: Vec<u16> = self.devices.iter().map(|(handle, _)| handle).collect();
                    let mut out = Vec::new();
                    for handle in handles {
                        out.extend(self.stop(handle, &reason, false).await);
                    }
                    out
                }
            },
        }
    }

    /// The device's nodes are proved: its held input reports go to
    /// usbip-win2, in order, and the rest pass from now on.
    async fn proved(&mut self, handle: u16) {
        let Some(device) = self.devices.get_mut(handle) else {
            return;
        };
        if device.gate.proved() {
            return;
        }
        let held = device.gate.prove();
        tracing::info!(target: crate::logging::INPUT, handle, held = held.len(), "forwarded device verified: Windows made only allowed nodes on its own HID drivers; its input reaches the host now");
        for frame in held {
            device.completion(frame).await;
        }
    }

    /// A completion from the Deck: `None` when it is not a forwarded
    /// device's (Native tablet's, or another frame).
    pub(crate) async fn deck_frame(&mut self, bytes: &[u8]) -> Option<Vec<Outbound>> {
        if bytes.first().copied()
            != Some(arcen_protocol::wire::FrameType::UsbBridgeUrbComplete as u8)
        {
            return None;
        }
        let (header, _) = arcen_protocol::decode_usb_urb_complete(bytes).ok()?;
        let generation = header.generation;
        let handle = self
            .devices
            .iter()
            .find(|(_, device)| device.generation == generation)
            .map(|(handle, _)| handle);
        let Some(handle) = handle else {
            // A device given back or stopped: its late answers end here.
            return self.issued.contains(&generation.get()).then(Vec::new);
        };
        let device = self.devices.get_mut(handle)?;
        match device.gate.completed(header.urb_id, bytes.to_vec()) {
            GateStep::Pass(frame) => {
                device.completion(frame).await;
                Some(Vec::new())
            }
            GateStep::Held => Some(Vec::new()),
            GateStep::Refused(refusal) => Some(self.stop(handle, &refusal.to_string(), true).await),
        }
    }

    /// Ends every device with the attachment. The service's leases detach
    /// them and stop the driver's reconnects; the agent only closes its
    /// endpoints.
    pub(crate) async fn shutdown(&mut self, reason: &str) {
        for (_, device) in self.devices.drain() {
            device.stop(reason, false).await;
        }
    }
}

/// Records a frame for the Deck at the device's gate: a submit, or a cancel.
fn follow_outbound(gate: &mut InputGate, frame: &[u8]) -> Result<(), GateRefusal> {
    if let Ok((header, _)) = arcen_protocol::decode_usb_urb_submit(frame) {
        return gate.submitted(header.urb_id, header.endpoint, header.transfer_kind);
    }
    if let Ok((_, urb_id)) = arcen_protocol::decode_usb_urb_cancel(frame) {
        gate.cancelled(urb_id);
    }
    Ok(())
}

/// Whether the agent's session is the console session and unlocked: a
/// usbip-win2 device is machine-wide, so it exists only then.
///
/// # Errors
///
/// Why not.
pub(crate) fn console_live() -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows::Win32::System::RemoteDesktop::{
            ProcessIdToSessionId, WTSGetActiveConsoleSessionId,
        };
        let mut own = 0_u32;
        // SAFETY: the out-parameter is valid; the id names this process.
        unsafe { ProcessIdToSessionId(std::process::id(), &mut own) }
            .map_err(|error| format!("read this session: {error}"))?;
        // SAFETY: no arguments, no failure side effects.
        let console = unsafe { WTSGetActiveConsoleSessionId() };
        if own != console {
            return Err("this session is not on the host's console".to_owned());
        }
        match crate::windows_session::own_session_locked() {
            Some(false) => Ok(()),
            Some(true) => Err("the session is locked".to_owned()),
            None => Err("the session's lock state is unreadable".to_owned()),
        }
    }
    #[cfg(not(windows))]
    {
        Err("USB device forwarding runs on Windows only".to_owned())
    }
}
