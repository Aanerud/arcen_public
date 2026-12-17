// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Native tablet seam: the platform's captured USB devices, as the session
//! engine drives them (ADR 0011, ADR 0030; macOS: the privileged helper;
//! Windows: the optional Arcen USB component), and the set of devices one
//! session holds, each with its own lifecycle ([`UsbDevices`]).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arcen_input::PenEvent;
use arcen_protocol::UsbUrbSubmitHeader;
use arcen_protocol::messages::{
    HELLO_USB_DEVICE, UsbDeviceAttachMsg, UsbDeviceDetachMsg, UsbDeviceResultMsg, UsbHardDeviceMsg,
};
use arcen_usb_bridge::AttachmentGeneration;

/// A boxed, sendable future, so the seam stays object-safe.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What submitting one URB produced.
#[derive(Debug)]
pub enum UsbSubmitResult {
    /// The completion frame, ready to send.
    Immediate(Vec<u8>),
    /// The completion arrives later through
    /// [`UsbTabletResponder::next_completion`].
    Pending,
}

/// The captured tablet that answers the Pier's URBs.
pub trait UsbTabletResponder: Send {
    /// The device the hello advertises (ids, speed, HID report descriptors).
    fn device(&self) -> UsbHardDeviceMsg;

    /// Feeds a typed pen sample to a synthetic (lab) device; real devices
    /// ignore it.
    fn update_pen(&mut self, event: PenEvent);

    /// Submits one URB from the Pier.
    ///
    /// # Errors
    ///
    /// A reason for the log; the session drops the bridge.
    fn submit<'a>(
        &'a mut self,
        header: UsbUrbSubmitHeader,
        payload: &'a [u8],
    ) -> BoxFuture<'a, Result<UsbSubmitResult, String>>;

    /// Cancels an outstanding URB; an immediate completion when the device
    /// answers synchronously.
    ///
    /// # Errors
    ///
    /// A reason for the log.
    fn cancel(
        &mut self,
        generation: arcen_usb_bridge::AttachmentGeneration,
        urb_id: arcen_usb_bridge::UrbId,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>>;

    /// Whether completions arrive asynchronously.
    fn has_async_completions(&self) -> bool;

    /// The next asynchronous completion frame (pending forever when there
    /// are none).
    ///
    /// # Errors
    ///
    /// The capture ended.
    fn next_completion(&mut self) -> BoxFuture<'_, Result<Vec<u8>, String>>;

    /// Releases the device back to the operating system.
    fn shutdown(self: Box<Self>) -> BoxFuture<'static, ()>;

    /// Gets the device ready to wait, still captured, for the next
    /// connection after this one was lost: in-flight transfers are dropped
    /// and the next connection's host enumerates it afresh. `false` when it
    /// cannot wait; the session then gives it back.
    fn hold(&mut self) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }

    /// An already scheduled responder survives a reconnect without adding
    /// another worker or another pending queue around the same device.
    fn is_worker(&self) -> bool {
        false
    }
}

const DEVICE_WORK_CAP: usize = arcen_usb_bridge::MAX_HID_FORWARD_DEVICES as usize;
const DEVICE_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
// A disconnected attachment cannot keep its responder while old work is
// still running; use the existing two-second outbound write budget.
const DEVICE_HOLD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

enum DeviceWork {
    Submit(UsbUrbSubmitHeader, Vec<u8>),
    Cancel(AttachmentGeneration, arcen_usb_bridge::UrbId),
    Hold(
        tokio::sync::oneshot::Sender<bool>,
        tokio::sync::mpsc::Sender<Result<Vec<u8>, String>>,
    ),
}

/// One optional device's bounded serial command queue. The original
/// responder lives on its own task, so a stalled USB component cannot
/// suspend session control or another device's commands.
struct WorkerResponder {
    device: UsbHardDeviceMsg,
    commands: tokio::sync::mpsc::Sender<DeviceWork>,
    results: tokio::sync::mpsc::Receiver<Result<Vec<u8>, String>>,
    cancel: tokio::sync::watch::Sender<bool>,
    task: Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    queued: Arc<AtomicUsize>,
    quiet: Arc<tokio::sync::Notify>,
}

impl Drop for WorkerResponder {
    fn drop(&mut self) {
        self.cancel.send_replace(true);
        if let Some(task) = self
            .task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
    }
}

struct AbortWorkerOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortWorkerOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl WorkerResponder {
    fn attach(slot: &mut UsbDeviceSlot) {
        let (commands, requests) = tokio::sync::mpsc::channel(DEVICE_WORK_CAP);
        let (results, replies) = tokio::sync::mpsc::channel(DEVICE_WORK_CAP);
        let (cancel, stopped) = tokio::sync::watch::channel(false);
        let queued = Arc::new(AtomicUsize::new(0));
        let quiet = Arc::new(tokio::sync::Notify::new());
        let task_slot = Arc::new(std::sync::Mutex::new(None));
        let proxy = Self {
            device: slot.device.clone(),
            commands,
            results: replies,
            cancel,
            task: Arc::clone(&task_slot),
            queued: Arc::clone(&queued),
            quiet: Arc::clone(&quiet),
        };
        let responder = std::mem::replace(&mut slot.responder, Box::new(proxy));
        let task = tokio::spawn(async move {
            run_device_worker(responder, requests, results, stopped, queued, quiet).await;
        });
        *task_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(task);
    }
}

async fn run_device_worker(
    mut responder: Box<dyn UsbTabletResponder>,
    mut requests: tokio::sync::mpsc::Receiver<DeviceWork>,
    mut results: tokio::sync::mpsc::Sender<Result<Vec<u8>, String>>,
    mut stopped: tokio::sync::watch::Receiver<bool>,
    queued: Arc<AtomicUsize>,
    quiet: Arc<tokio::sync::Notify>,
) {
    loop {
        if *stopped.borrow() {
            break;
        }
        let mut counted = false;
        let next = tokio::select! {
            _ = stopped.changed() => break,
            request = requests.recv() => {
                match request {
                    Some(DeviceWork::Submit(header, payload)) => {
                        counted = true;
                        let result = tokio::select! {
                            biased;
                            _ = stopped.changed() => break,
                            result = responder.submit(header, &payload) => result,
                        };
                        match result {
                            Ok(UsbSubmitResult::Immediate(frame)) => Some(Ok(frame)),
                            Ok(UsbSubmitResult::Pending) => None,
                            Err(reason) => Some(Err(reason)),
                        }
                    }
                    Some(DeviceWork::Cancel(generation, urb_id)) => {
                        counted = true;
                        let result = tokio::select! {
                            biased;
                            _ = stopped.changed() => break,
                            result = responder.cancel(generation, urb_id) => result,
                        };
                        match result {
                            Ok(frame) => frame.map(Ok),
                            Err(reason) => Some(Err(reason)),
                        }
                    }
                    Some(DeviceWork::Hold(reply, new_results)) => {
                        let held = tokio::select! {
                            biased;
                            _ = stopped.changed() => break,
                            held = responder.hold() => held,
                        };
                        results = new_results;
                        let _ = reply.send(held);
                        None
                    }
                    None => break,
                }
            }
            result = responder.next_completion(), if responder.has_async_completions() => {
                Some(result)
            }
        };
        if let Some(result) = next {
            let failed = result.is_err();
            let delivered = tokio::select! {
                biased;
                _ = stopped.changed() => false,
                sent = results.send(result) => sent.is_ok(),
            };
            if !delivered || failed {
                break;
            }
        }
        if counted {
            queued.fetch_sub(1, Ordering::AcqRel);
            quiet.notify_one();
        }
    }
    responder.shutdown().await;
}

impl UsbTabletResponder for WorkerResponder {
    fn device(&self) -> UsbHardDeviceMsg {
        self.device.clone()
    }

    fn update_pen(&mut self, _event: PenEvent) {
        // Only optional devices use this worker; pen events belong to the
        // hello's native tablet, which remains synchronous on its own path.
    }

    fn submit<'a>(
        &'a mut self,
        header: UsbUrbSubmitHeader,
        payload: &'a [u8],
    ) -> BoxFuture<'a, Result<UsbSubmitResult, String>> {
        self.queued.fetch_add(1, Ordering::AcqRel);
        let queued = self
            .commands
            .try_send(DeviceWork::Submit(header, payload.to_vec()))
            .map_err(|error| format!("device work unavailable: {error}"));
        if queued.is_err() {
            self.queued.fetch_sub(1, Ordering::AcqRel);
        }
        Box::pin(async move { queued.map(|()| UsbSubmitResult::Pending) })
    }

    fn cancel(
        &mut self,
        generation: AttachmentGeneration,
        urb_id: arcen_usb_bridge::UrbId,
    ) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
        self.queued.fetch_add(1, Ordering::AcqRel);
        let queued = self
            .commands
            .try_send(DeviceWork::Cancel(generation, urb_id))
            .map_err(|error| format!("device work unavailable: {error}"));
        if queued.is_err() {
            self.queued.fetch_sub(1, Ordering::AcqRel);
        }
        Box::pin(async move { queued.map(|()| None) })
    }

    fn has_async_completions(&self) -> bool {
        true
    }

    fn next_completion(&mut self) -> BoxFuture<'_, Result<Vec<u8>, String>> {
        Box::pin(async {
            self.results
                .recv()
                .await
                .unwrap_or_else(|| Err("device worker ended".to_owned()))
        })
    }

    fn shutdown(self: Box<Self>) -> BoxFuture<'static, ()> {
        self.cancel.send_replace(true);
        let task = self
            .task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .map(AbortWorkerOnDrop);
        Box::pin(async move {
            if let Some(mut task) = task
                && tokio::time::timeout(DEVICE_SHUTDOWN_TIMEOUT, &mut task.0)
                    .await
                    .is_err()
            {
                tracing::warn!(
                    target: crate::log_target::USB,
                    "USB responder shutdown exceeded its cleanup budget; worker aborted"
                );
            }
        })
    }

    fn hold(&mut self) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            while self.queued.load(Ordering::Acquire) != 0 {
                let ready = self.quiet.notified();
                if self.queued.load(Ordering::Acquire) == 0 {
                    break;
                }
                if tokio::time::timeout(DEVICE_HOLD_TIMEOUT, ready)
                    .await
                    .is_err()
                {
                    return false;
                }
            }
            if !self.results.is_empty() {
                return false;
            }
            let (reply, held) = tokio::sync::oneshot::channel();
            let (results, next_results) = tokio::sync::mpsc::channel(DEVICE_WORK_CAP);
            self.results.close();
            self.results = next_results;
            if self
                .commands
                .try_send(DeviceWork::Hold(reply, results))
                .is_err()
            {
                return false;
            }
            tokio::time::timeout(DEVICE_HOLD_TIMEOUT, held)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(false)
        })
    }

    fn is_worker(&self) -> bool {
        true
    }
}

/// The devices waiting, still captured, while the Deck reconnects (a Deck
/// holds one session at a time, so one set), and the release count: a
/// session ending after the shell gave its devices back holds nothing.
struct Held {
    released: u64,
    devices: Vec<Box<dyn UsbTabletResponder>>,
}

static HELD: std::sync::Mutex<Held> = std::sync::Mutex::new(Held {
    released: 0,
    devices: Vec::new(),
});

/// The release count now: a session notes it when it starts, and may hold
/// its devices at its end only while no release came since
/// ([`hold_or_release`]).
#[must_use]
pub fn hold_epoch() -> u64 {
    HELD.lock().map_or(u64::MAX, |held| held.released)
}

/// After a lost connection: keeps `responder` captured for the next
/// connection when it can wait ([`UsbTabletResponder::hold`]) and the shell
/// has not given the session's devices back since `epoch`
/// ([`hold_epoch`], [`release_held_devices`]); else gives it back.
pub async fn hold_or_release(mut responder: Box<dyn UsbTabletResponder>, epoch: u64) {
    if !responder.hold().await {
        responder.shutdown().await;
        return;
    }
    let mut responder = Some(responder);
    if let Ok(mut held) = HELD.lock()
        && held.released == epoch
        && let Some(kept) = responder.take()
    {
        held.devices.push(kept);
    }
    if let Some(responder) = responder {
        responder.shutdown().await;
    }
}

/// The same handover during attachment teardown: a stalled hold or shutdown
/// cannot delay control departure past its existing cleanup deadline.
pub async fn hold_or_release_bounded(
    mut responder: Box<dyn UsbTabletResponder>,
    epoch: u64,
    deadline: tokio::time::Instant,
) {
    let keep = tokio::time::timeout_at(deadline, responder.hold())
        .await
        .unwrap_or(false);
    let mut responder = Some(responder);
    if keep
        && let Ok(mut held) = HELD.lock()
        && held.released == epoch
        && let Some(kept) = responder.take()
    {
        held.devices.push(kept);
    }
    if let Some(responder) = responder
        && tokio::time::timeout_at(deadline, responder.shutdown())
            .await
            .is_err()
    {
        tracing::warn!(
            target: crate::log_target::USB,
            "USB responder release exceeded the session cleanup deadline"
        );
    }
}

/// The held device `wanted` picks, out of the held set.
fn take_held(wanted: impl Fn(&UsbHardDeviceMsg) -> bool) -> Option<Box<dyn UsbTabletResponder>> {
    let mut held = HELD.lock().ok()?;
    let index = held
        .devices
        .iter()
        .position(|responder| wanted(&responder.device()))?;
    Some(held.devices.remove(index))
}

/// How many devices wait for the next connection.
#[must_use]
pub fn held_count() -> usize {
    HELD.lock().map_or(0, |held| held.devices.len())
}

/// The device with these ids (and serial number, when given): a held one,
/// or a new capture.
#[must_use]
pub fn held_or_captured_device(
    services: &dyn crate::DeckServices,
    vendor_id: u16,
    product_id: u16,
    serial: Option<String>,
) -> BoxFuture<'static, Result<Box<dyn UsbTabletResponder>, String>> {
    let held = take_held(|device| {
        device.vendor_id == vendor_id
            && device.product_id == product_id
            && (serial.is_none() || device.serial() == serial.as_deref())
    });
    match held {
        Some(responder) => Box::pin(async move { Ok(responder) }),
        None => services.start_usb_device_responder(vendor_id, product_id, serial),
    }
}

/// The tablet: a held one that `choice` names, or a new capture.
#[must_use]
pub fn held_or_captured_tablet(
    services: &dyn crate::DeckServices,
    choice: &crate::hid_devices::ForwardChoice,
) -> BoxFuture<'static, Result<Box<dyn UsbTabletResponder>, String>> {
    match take_held(|device| crate::hid_devices::captured_is_chosen(choice, device)) {
        Some(responder) => Box::pin(async move { Ok(responder) }),
        None => services.start_usb_tablet_responder(tablet_request(choice)),
    }
}

/// What the component is asked for when `choice`'s tablet is captured: its
/// ids and serial number, or any tablet for one ticked before the device
/// list.
#[must_use]
pub fn tablet_request(
    choice: &crate::hid_devices::ForwardChoice,
) -> arcen_usb_bridge::component_ipc::CaptureRequest {
    use crate::hid_devices::ForwardTick;
    match choice.tablet() {
        Some(ForwardTick::Device {
            vendor_id,
            product_id,
            serial,
            ..
        }) => arcen_usb_bridge::component_ipc::CaptureRequest::tablet(
            Some((*vendor_id, *product_id)),
            serial.clone(),
        ),
        Some(ForwardTick::FirstTablet) | None => {
            arcen_usb_bridge::component_ipc::CaptureRequest::tablet(None, None)
        }
    }
}

/// Gives every held device back to this computer: the Deck gave up
/// reconnecting, or the user disconnected. Runs on its own thread.
pub fn release_held_devices() {
    let held = HELD
        .lock()
        .map(|mut held| {
            held.released = held.released.wrapping_add(1);
            std::mem::take(&mut held.devices)
        })
        .unwrap_or_default();
    if held.is_empty() {
        return;
    }
    if let Err(error) = std::thread::Builder::new()
        .name("arcen-usb-release".to_owned())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                tracing::warn!(
                    target: crate::log_target::USB,
                    "USB release runtime unavailable; held responders dropped"
                );
                return;
            };
            runtime.block_on(async move {
                let deadline = tokio::time::Instant::now() + DEVICE_SHUTDOWN_TIMEOUT;
                for responder in held {
                    if tokio::time::timeout_at(deadline, responder.shutdown())
                        .await
                        .is_err()
                    {
                        tracing::warn!(
                            target: crate::log_target::USB,
                            "held USB responder exceeded the release deadline"
                        );
                    }
                }
            });
        })
    {
        tracing::warn!(
            target: crate::log_target::USB,
            %error,
            "USB release thread unavailable; held responders dropped"
        );
    }
}

/// One captured device in a session, by its handle on the connection
/// ([`arcen_protocol::messages::USB_HARD_DEVICES_CAPABILITY`]).
#[allow(
    missing_debug_implementations,
    reason = "holds a platform responder, which has no Debug"
)]
pub struct UsbDeviceSlot {
    /// [`HELLO_USB_DEVICE`] for the hello's device, from 1 for the rest.
    pub handle: u16,
    /// The device as offered.
    pub device: UsbHardDeviceMsg,
    /// The generation the Pier named for it, once it is attached.
    pub generation: Option<AttachmentGeneration>,
    responder: Box<dyn UsbTabletResponder>,
}

/// Why a device left the set while serving a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDeviceFailure {
    /// The device's handle.
    pub handle: u16,
    /// What failed, for the log.
    pub reason: String,
}

/// Every device one session captured, each with its own lifecycle
/// (ADR 0030): the hello's device, and with a Pier that speaks the
/// per-device records every device attached after the hello. URB frames
/// reach the device whose generation they carry; with a Pier that does not,
/// every frame reaches the one hello device, as before.
pub struct UsbDevices {
    slots: Vec<UsbDeviceSlot>,
    per_device: bool,
    /// Whether the Pier reads OUT written counts
    /// ([`arcen_protocol::messages::USB_OUT_WRITTEN_CAPABILITY`]).
    out_written: bool,
    next_handle: u16,
}

impl std::fmt::Debug for UsbDevices {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("UsbDevices")
            .field("handles", &self.handles())
            .field("per_device", &self.per_device)
            .field("out_written", &self.out_written)
            .field("next_handle", &self.next_handle)
            .finish_non_exhaustive()
    }
}

impl Default for UsbDevices {
    fn default() -> Self {
        Self::new(false)
    }
}

impl UsbDevices {
    /// An empty set; `per_device` when the Pier speaks the per-device
    /// records.
    #[must_use]
    pub const fn new(per_device: bool) -> Self {
        Self {
            slots: Vec::new(),
            per_device,
            out_written: false,
            next_handle: HELLO_USB_DEVICE + 1,
        }
    }

    /// The same set, for a Pier that reads OUT written counts when
    /// `out_written` ([`arcen_protocol::messages::ServerHelloMsg::usb_out_written_v1`]).
    /// Every other Pier gets the completion a Deck always sent
    /// ([`arcen_protocol::wire::usb_urb_completion_for_pier`]).
    #[must_use]
    pub const fn with_out_written(mut self, out_written: bool) -> Self {
        self.out_written = out_written;
        self
    }

    /// A completion frame as this session's Pier reads it.
    fn for_pier(&self, frame: Vec<u8>) -> Vec<u8> {
        arcen_protocol::wire::usb_urb_completion_for_pier(frame, self.out_written)
    }

    /// Whether the Pier speaks the per-device records.
    #[must_use]
    pub const fn per_device(&self) -> bool {
        self.per_device
    }

    /// Whether no device is captured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// The handles of every captured device.
    #[must_use]
    pub fn handles(&self) -> Vec<u16> {
        self.slots.iter().map(|slot| slot.handle).collect()
    }

    /// The device of `handle`.
    #[must_use]
    pub fn slot(&self, handle: u16) -> Option<&UsbDeviceSlot> {
        self.slots.iter().find(|slot| slot.handle == handle)
    }

    /// Puts `responder` in as the hello's device.
    pub fn insert_hello(&mut self, responder: Box<dyn UsbTabletResponder>) {
        let device = responder.device();
        self.slots.retain(|slot| slot.handle != HELLO_USB_DEVICE);
        self.slots.insert(
            0,
            UsbDeviceSlot {
                handle: HELLO_USB_DEVICE,
                device,
                generation: None,
                responder,
            },
        );
    }

    /// The hello's device, as the hello offers it.
    #[must_use]
    pub fn hello_device(&self) -> Option<UsbHardDeviceMsg> {
        self.slot(HELLO_USB_DEVICE).map(|slot| slot.device.clone())
    }

    /// Puts in a device attached after the hello and returns the record
    /// that asks the Pier for it; `None` (and the responder back) for a Pier
    /// that does not speak the records, or when the set holds the most a
    /// connection offers.
    ///
    /// # Errors
    ///
    /// The responder, which the caller releases.
    pub fn attach(
        &mut self,
        responder: Box<dyn UsbTabletResponder>,
        reason: &str,
    ) -> Result<UsbDeviceAttachMsg, Box<dyn UsbTabletResponder>> {
        if !self.per_device
            || self.slots.len() >= usize::from(arcen_usb_bridge::MAX_HID_FORWARD_DEVICES)
            || self.next_handle == u16::MAX
        {
            return Err(responder);
        }
        let handle = self.next_handle;
        self.next_handle += 1;
        let device = responder.device();
        self.slots.push(UsbDeviceSlot {
            handle,
            device: device.clone(),
            generation: None,
            responder,
        });
        Ok(UsbDeviceAttachMsg::new(handle, device, reason))
    }

    /// Moves an optional attached responder to its own bounded worker.
    /// The hello's tablet stays synchronous to preserve immediate pen input.
    pub fn start_optional_worker(&mut self, handle: u16) {
        if handle != HELLO_USB_DEVICE
            && let Some(slot) = self.slots.iter_mut().find(|slot| slot.handle == handle)
            && !slot.responder.is_worker()
        {
            WorkerResponder::attach(slot);
        }
    }

    /// The Pier's record for one device: an attached device takes its
    /// generation; a refused or stopped one leaves the set, and its
    /// responder is returned for the caller to release. The hello's tablet
    /// stays until its tablet-mode result says otherwise.
    pub fn on_result(
        &mut self,
        result: &UsbDeviceResultMsg,
    ) -> Option<Box<dyn UsbTabletResponder>> {
        let index = self
            .slots
            .iter()
            .position(|slot| slot.handle == result.device)?;
        match (result.accepted, result.generation) {
            (true, Some(generation)) => {
                let generation = AttachmentGeneration::new(generation);
                // A generation is one device's: a Pier never names it twice.
                if self
                    .slots
                    .iter()
                    .any(|slot| slot.handle != result.device && slot.generation == Some(generation))
                {
                    return Some(self.slots.remove(index).responder);
                }
                self.slots[index].generation = Some(generation);
                None
            }
            _ => Some(self.slots.remove(index).responder),
        }
    }

    /// Takes the device of `handle` out of the set (given back, or its
    /// bridge ended), with the record that tells the Pier, when it speaks
    /// the records.
    pub fn detach(
        &mut self,
        handle: u16,
        reason: &str,
    ) -> Option<(Option<UsbDeviceDetachMsg>, Box<dyn UsbTabletResponder>)> {
        let index = self.slots.iter().position(|slot| slot.handle == handle)?;
        let slot = self.slots.remove(index);
        let record = self
            .per_device
            .then(|| UsbDeviceDetachMsg::new(handle, reason));
        Some((record, slot.responder))
    }

    /// The handle of the device a Deck names by its ids and serial number
    /// (the first such device that is not the hello's tablet).
    #[must_use]
    pub fn find(&self, vendor_id: u16, product_id: u16, serial: Option<&str>) -> Option<u16> {
        self.slots
            .iter()
            .find(|slot| {
                slot.handle != HELLO_USB_DEVICE
                    && slot.device.vendor_id == vendor_id
                    && slot.device.product_id == product_id
                    && (serial.is_none() || slot.device.serial() == serial)
            })
            .map(|slot| slot.handle)
    }

    /// Takes every attached device with these ids (and serial number, when
    /// given) out of the set, the hello's tablet aside, each with the
    /// record that tells the Pier, for the caller to release.
    pub fn give_back(
        &mut self,
        vendor_id: u16,
        product_id: u16,
        serial: Option<&str>,
        reason: &str,
    ) -> Vec<(Option<UsbDeviceDetachMsg>, Box<dyn UsbTabletResponder>)> {
        let mut given = Vec::new();
        while let Some(handle) = self.find(vendor_id, product_id, serial) {
            match self.detach(handle, reason) {
                Some(detached) => given.push(detached),
                None => break,
            }
        }
        given
    }

    /// Every device, out of the set, for the caller to release.
    pub fn take_all(&mut self) -> Vec<Box<dyn UsbTabletResponder>> {
        self.slots.drain(..).map(|slot| slot.responder).collect()
    }

    /// The hello's device out of the set, for the caller to release.
    pub fn take_hello(&mut self) -> Option<Box<dyn UsbTabletResponder>> {
        let index = self
            .slots
            .iter()
            .position(|slot| slot.handle == HELLO_USB_DEVICE)?;
        Some(self.slots.remove(index).responder)
    }

    /// Feeds a typed pen sample to the hello's device (a synthetic lab
    /// tablet).
    pub fn update_pen(&mut self, event: PenEvent) {
        if let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.handle == HELLO_USB_DEVICE)
        {
            slot.responder.update_pen(event);
        }
    }

    /// The device a URB frame of `generation` is for: the one the Pier named
    /// it for (the hello's device too: a Pier that speaks the records names
    /// it ahead of its first URB); with a Pier that does not, the hello's
    /// device whatever the generation (it binds the first itself).
    fn route(&mut self, generation: AttachmentGeneration) -> Option<&mut UsbDeviceSlot> {
        if self.per_device {
            self.slots
                .iter_mut()
                .find(|slot| slot.generation == Some(generation))
        } else {
            self.slots.first_mut()
        }
    }

    /// The device that owns a Pier generation, or the hello's sole device
    /// on a Pier without per-device records.
    #[must_use]
    pub fn handle_for_generation(&self, generation: AttachmentGeneration) -> Option<u16> {
        if self.per_device {
            self.slots
                .iter()
                .find(|slot| slot.generation == Some(generation))
        } else {
            self.slots.first()
        }
        .map(|slot| slot.handle)
    }

    /// Submits one URB to the device it is for. `Ok(None)` when no device
    /// in the set has that generation (it was given back): the caller
    /// answers it as disconnected.
    ///
    /// # Errors
    ///
    /// The device that failed, which the caller detaches.
    pub async fn submit(
        &mut self,
        header: UsbUrbSubmitHeader,
        payload: &[u8],
    ) -> Result<Option<UsbSubmitResult>, UsbDeviceFailure> {
        let Some(slot) = self.route(header.generation) else {
            return Ok(None);
        };
        let handle = slot.handle;
        let result = slot
            .responder
            .submit(header, payload)
            .await
            .map_err(|reason| UsbDeviceFailure { handle, reason })?;
        Ok(Some(match result {
            UsbSubmitResult::Immediate(frame) => UsbSubmitResult::Immediate(self.for_pier(frame)),
            UsbSubmitResult::Pending => UsbSubmitResult::Pending,
        }))
    }

    /// Cancels one URB on the device it is for; `Ok(None)` when no device
    /// has that generation or the completion comes later.
    ///
    /// # Errors
    ///
    /// The device that failed.
    pub async fn cancel(
        &mut self,
        generation: AttachmentGeneration,
        urb_id: arcen_usb_bridge::UrbId,
    ) -> Result<Option<Vec<u8>>, UsbDeviceFailure> {
        let Some(slot) = self.route(generation) else {
            return Ok(None);
        };
        let handle = slot.handle;
        let frame = slot
            .responder
            .cancel(generation, urb_id)
            .await
            .map_err(|reason| UsbDeviceFailure { handle, reason })?;
        Ok(frame.map(|frame| self.for_pier(frame)))
    }

    /// The next asynchronous completion of any device (pending forever
    /// when none has any). Cancel-safe as each responder's is.
    ///
    /// # Errors
    ///
    /// The device whose capture ended.
    pub async fn next_completion(&mut self) -> Result<Vec<u8>, UsbDeviceFailure> {
        self.next_completion_with_handle()
            .await
            .map(|(_, frame)| frame)
    }

    /// The next completion and the exact device responsible for it, so a
    /// saturated optional device can be released without affecting others.
    ///
    /// # Errors
    ///
    /// The device whose capture ended.
    pub async fn next_completion_with_handle(
        &mut self,
    ) -> Result<(u16, Vec<u8>), UsbDeviceFailure> {
        let per_device = self.per_device;
        let waiting: Vec<_> = self
            .slots
            .iter_mut()
            .filter(|slot| slot.responder.has_async_completions())
            .map(|slot| {
                let handle = slot.handle;
                Box::pin(async move {
                    for _ in 0..DEVICE_WORK_CAP {
                        let frame = slot
                            .responder
                            .next_completion()
                            .await
                            .map_err(|reason| UsbDeviceFailure { handle, reason })?;
                        if per_device {
                            let (header, _) = arcen_protocol::decode_usb_urb_complete(&frame)
                                .map_err(|error| UsbDeviceFailure {
                                    handle,
                                    reason: format!("invalid device completion: {error:?}"),
                                })?;
                            if slot.generation != Some(header.generation) {
                                tracing::warn!(
                                    target: crate::log_target::USB,
                                    handle,
                                    "stale USB completion ignored across device generations"
                                );
                                continue;
                            }
                        }
                        return Ok((handle, frame));
                    }
                    Err(UsbDeviceFailure {
                        handle,
                        reason: "device produced too many stale completions".to_owned(),
                    })
                })
            })
            .collect();
        if waiting.is_empty() {
            return std::future::pending().await;
        }
        let (handle, frame) = futures_util::future::select_all(waiting).await.0?;
        Ok((handle, self.for_pier(frame)))
    }
}

/// The devices a session attaches after its hello, one capture at a time,
/// and what a give-back does to them before they are attached: a queued
/// device leaves the queue, and the device being captured is given back the
/// moment its capture finishes, never attached.
#[derive(Debug, Default)]
pub struct UsbCaptures {
    queue: std::collections::VecDeque<(crate::hid_devices::ForwardTick, String)>,
    capturing: Option<crate::hid_devices::ForwardTick>,
    given_back: bool,
}

impl UsbCaptures {
    /// Queues `tick` for capture; returns `false` when the per-connection
    /// device limit is already waiting or being captured.
    pub fn push(&mut self, tick: crate::hid_devices::ForwardTick, reason: String) -> bool {
        if self.queue.len() + usize::from(self.capturing.is_some())
            >= usize::from(arcen_usb_bridge::MAX_HID_FORWARD_DEVICES)
        {
            return false;
        }
        self.queue.push_back((tick, reason));
        true
    }

    /// Forgets every queued device and the one being captured (whose
    /// capture the caller drops).
    pub fn clear(&mut self) {
        self.queue.clear();
        self.capturing = None;
        self.given_back = false;
    }

    /// The next device to capture, when none is being captured.
    pub fn start_next(&mut self) -> Option<(crate::hid_devices::ForwardTick, String)> {
        if self.capturing.is_some() {
            return None;
        }
        let (tick, reason) = self.queue.pop_front()?;
        self.capturing = Some(tick.clone());
        self.given_back = false;
        Some((tick, reason))
    }

    /// The user gave the device with these ids back before it was
    /// attached. Returns whether it was queued or being captured.
    pub fn give_back(&mut self, vendor_id: u16, product_id: u16, serial: Option<&str>) -> bool {
        let before = self.queue.len();
        self.queue
            .retain(|(tick, _)| !tick.names(vendor_id, product_id, serial));
        let capturing = self
            .capturing
            .as_ref()
            .is_some_and(|tick| tick.names(vendor_id, product_id, serial));
        if capturing {
            self.given_back = true;
        }
        capturing || self.queue.len() != before
    }

    /// The capture finished: whether its device may be attached (`false`:
    /// it was given back meanwhile and goes back to this computer).
    pub fn finished(&mut self) -> bool {
        self.capturing = None;
        !std::mem::take(&mut self.given_back)
    }
}

/// A URB a device given back never answers, answered as disconnected so the
/// Pier's request ends at once.
#[must_use]
pub fn disconnected_completion(
    generation: AttachmentGeneration,
    urb_id: arcen_usb_bridge::UrbId,
) -> Option<Vec<u8>> {
    arcen_protocol::encode_usb_urb_complete(
        arcen_protocol::UsbUrbCompletionHeader {
            generation,
            urb_id,
            status: arcen_usb_bridge::UrbStatus::Disconnected,
            actual_length: 0,
        },
        &[],
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_usb_bridge::{EndpointAddress, TransferKind, UrbId, UrbStatus, UsbSpeed};
    use std::num::{NonZeroU32, NonZeroU64};
    use std::sync::{Arc, Mutex};

    /// A device that answers every URB at once with its own product id.
    struct Fake {
        device: UsbHardDeviceMsg,
        seen: Arc<Mutex<Vec<u16>>>,
        fail: bool,
    }

    fn device(product_id: u16) -> UsbHardDeviceMsg {
        UsbHardDeviceMsg {
            vendor_id: 0x054C,
            product_id,
            bcd_device: 1,
            device_class: 0,
            speed: UsbSpeed::Full,
            hid_report_descriptors: Vec::new(),
            serial_number: Some(format!("S{product_id}")),
        }
    }

    impl UsbTabletResponder for Fake {
        fn device(&self) -> UsbHardDeviceMsg {
            self.device.clone()
        }
        fn update_pen(&mut self, _event: PenEvent) {}
        fn submit<'a>(
            &'a mut self,
            header: UsbUrbSubmitHeader,
            _payload: &'a [u8],
        ) -> BoxFuture<'a, Result<UsbSubmitResult, String>> {
            Box::pin(async move {
                if self.fail {
                    return Err("unplugged".to_owned());
                }
                self.seen.lock().unwrap().push(self.device.product_id);
                Ok(UsbSubmitResult::Immediate(
                    disconnected_completion(header.generation, header.urb_id).unwrap(),
                ))
            })
        }
        fn cancel(
            &mut self,
            _generation: AttachmentGeneration,
            _urb_id: UrbId,
        ) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
            Box::pin(async { Ok(None) })
        }
        fn has_async_completions(&self) -> bool {
            false
        }
        fn next_completion(&mut self) -> BoxFuture<'_, Result<Vec<u8>, String>> {
            Box::pin(std::future::pending())
        }
        fn shutdown(self: Box<Self>) -> BoxFuture<'static, ()> {
            Box::pin(async {})
        }
    }

    fn fake(product_id: u16, seen: &Arc<Mutex<Vec<u16>>>) -> Box<dyn UsbTabletResponder> {
        Box::new(Fake {
            device: device(product_id),
            seen: Arc::clone(seen),
            fail: false,
        })
    }

    fn header(generation: u64) -> UsbUrbSubmitHeader {
        UsbUrbSubmitHeader {
            generation: AttachmentGeneration::new(NonZeroU64::new(generation).unwrap()),
            urb_id: UrbId::new(NonZeroU32::MIN),
            endpoint: EndpointAddress(0x81),
            transfer_kind: TransferKind::Interrupt,
            timeout_ms: 0,
            declared_length: 8,
            setup: None,
        }
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    struct Stalled {
        started: Arc<tokio::sync::Notify>,
        released: Arc<std::sync::atomic::AtomicBool>,
    }
    impl UsbTabletResponder for Stalled {
        fn device(&self) -> UsbHardDeviceMsg {
            device(1)
        }
        fn update_pen(&mut self, _: PenEvent) {}
        fn submit<'a>(
            &'a mut self,
            _: UsbUrbSubmitHeader,
            _: &'a [u8],
        ) -> BoxFuture<'a, Result<UsbSubmitResult, String>> {
            Box::pin(async move {
                self.started.notify_one();
                std::future::pending().await
            })
        }
        fn cancel(
            &mut self,
            _: AttachmentGeneration,
            _: UrbId,
        ) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
            Box::pin(async { Ok(None) })
        }
        fn has_async_completions(&self) -> bool {
            false
        }
        fn next_completion(&mut self) -> BoxFuture<'_, Result<Vec<u8>, String>> {
            Box::pin(std::future::pending())
        }
        fn shutdown(self: Box<Self>) -> BoxFuture<'static, ()> {
            Box::pin(async move {
                self.released
                    .store(true, std::sync::atomic::Ordering::Release);
            })
        }
    }

    #[tokio::test]
    async fn stalled_optional_device_has_bounded_work_and_cancels_without_blocking_others() {
        let started = Arc::new(tokio::sync::Notify::new());
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut devices = UsbDevices::new(true);
        let slow = devices
            .attach(
                Box::new(Stalled {
                    started: Arc::clone(&started),
                    released: Arc::clone(&released),
                }),
                "test",
            )
            .ok()
            .unwrap();
        let fast = devices.attach(fake(2, &seen), "test").ok().unwrap();
        devices.start_optional_worker(slow.device);
        devices.start_optional_worker(fast.device);
        assert!(
            devices
                .on_result(&UsbDeviceResultMsg::attached(
                    slow.device,
                    &slow.usb_device,
                    NonZeroU64::new(1).unwrap()
                ))
                .is_none()
        );
        assert!(
            devices
                .on_result(&UsbDeviceResultMsg::attached(
                    fast.device,
                    &fast.usb_device,
                    NonZeroU64::new(2).unwrap()
                ))
                .is_none()
        );
        assert!(matches!(
            devices.submit(header(1), &[]).await.unwrap(),
            Some(UsbSubmitResult::Pending)
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        for _ in 0..DEVICE_WORK_CAP {
            assert!(matches!(
                devices.submit(header(1), &[]).await.unwrap(),
                Some(UsbSubmitResult::Pending)
            ));
        }
        assert_eq!(
            devices.submit(header(1), &[]).await.unwrap_err().handle,
            slow.device
        );
        assert!(matches!(
            devices.submit(header(2), &[]).await.unwrap(),
            Some(UsbSubmitResult::Pending)
        ));
        let (handle, _) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            devices.next_completion_with_handle(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(handle, fast.device);
        assert_eq!(*seen.lock().unwrap(), [2]);
        let (_, responder) = devices.detach(slow.device, "saturated").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), responder.shutdown())
            .await
            .unwrap();
        assert!(released.load(std::sync::atomic::Ordering::Acquire));
        for responder in devices.take_all() {
            responder.shutdown().await;
        }
    }

    #[tokio::test]
    async fn stale_optional_completion_cannot_cross_the_new_generation() {
        struct Queued {
            frames: std::collections::VecDeque<Vec<u8>>,
        }
        impl UsbTabletResponder for Queued {
            fn device(&self) -> UsbHardDeviceMsg {
                device(1)
            }
            fn update_pen(&mut self, _: PenEvent) {}
            fn submit<'a>(
                &'a mut self,
                _: UsbUrbSubmitHeader,
                _: &'a [u8],
            ) -> BoxFuture<'a, Result<UsbSubmitResult, String>> {
                Box::pin(async { Ok(UsbSubmitResult::Pending) })
            }
            fn cancel(
                &mut self,
                _: AttachmentGeneration,
                _: UrbId,
            ) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
                Box::pin(async { Ok(None) })
            }
            fn has_async_completions(&self) -> bool {
                true
            }
            fn next_completion(&mut self) -> BoxFuture<'_, Result<Vec<u8>, String>> {
                Box::pin(async move {
                    match self.frames.pop_front() {
                        Some(frame) => Ok(frame),
                        None => std::future::pending().await,
                    }
                })
            }
            fn shutdown(self: Box<Self>) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
        }

        let mut devices = UsbDevices::new(true);
        let record = devices
            .attach(
                Box::new(Queued {
                    frames: [
                        disconnected_completion(header(7).generation, header(7).urb_id).unwrap(),
                        disconnected_completion(header(9).generation, header(9).urb_id).unwrap(),
                    ]
                    .into(),
                }),
                "rebound",
            )
            .ok()
            .unwrap();
        devices.start_optional_worker(record.device);
        assert!(
            devices
                .on_result(&UsbDeviceResultMsg::attached(
                    record.device,
                    &record.usb_device,
                    NonZeroU64::new(9).unwrap(),
                ))
                .is_none()
        );
        let (_, frame) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            devices.next_completion_with_handle(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            arcen_protocol::decode_usb_urb_complete(&frame)
                .unwrap()
                .0
                .generation,
            header(9).generation
        );
        for responder in devices.take_all() {
            responder.shutdown().await;
        }
    }

    #[tokio::test]
    async fn a_hung_responder_shutdown_cannot_orphan_its_worker() {
        struct Hung {
            dropped: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Drop for Hung {
            fn drop(&mut self) {
                self.dropped
                    .store(true, std::sync::atomic::Ordering::Release);
            }
        }
        impl UsbTabletResponder for Hung {
            fn device(&self) -> UsbHardDeviceMsg {
                device(1)
            }
            fn update_pen(&mut self, _: PenEvent) {}
            fn submit<'a>(
                &'a mut self,
                _: UsbUrbSubmitHeader,
                _: &'a [u8],
            ) -> BoxFuture<'a, Result<UsbSubmitResult, String>> {
                Box::pin(std::future::pending())
            }
            fn cancel(
                &mut self,
                _: AttachmentGeneration,
                _: UrbId,
            ) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
                Box::pin(std::future::pending())
            }
            fn has_async_completions(&self) -> bool {
                false
            }
            fn next_completion(&mut self) -> BoxFuture<'_, Result<Vec<u8>, String>> {
                Box::pin(std::future::pending())
            }
            fn shutdown(self: Box<Self>) -> BoxFuture<'static, ()> {
                Box::pin(async move {
                    let _owned = self;
                    std::future::pending::<()>().await;
                })
            }
        }

        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut devices = UsbDevices::new(true);
        let record = devices
            .attach(
                Box::new(Hung {
                    dropped: Arc::clone(&dropped),
                }),
                "test",
            )
            .ok()
            .unwrap();
        devices.start_optional_worker(record.device);
        let (_, responder) = devices.detach(record.device, "test").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), responder.shutdown())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !dropped.load(std::sync::atomic::Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let unpolled_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let record = devices
            .attach(
                Box::new(Hung {
                    dropped: Arc::clone(&unpolled_dropped),
                }),
                "second",
            )
            .ok()
            .unwrap();
        devices.start_optional_worker(record.device);
        let (_, responder) = devices.detach(record.device, "cancel before poll").unwrap();
        drop(responder.shutdown());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !unpolled_dropped.load(std::sync::atomic::Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_hung_device_hold_falls_back_to_bounded_release() {
        struct HungHold {
            dropped: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Drop for HungHold {
            fn drop(&mut self) {
                self.dropped
                    .store(true, std::sync::atomic::Ordering::Release);
            }
        }
        impl UsbTabletResponder for HungHold {
            fn device(&self) -> UsbHardDeviceMsg {
                device(1)
            }
            fn update_pen(&mut self, _: PenEvent) {}
            fn submit<'a>(
                &'a mut self,
                _: UsbUrbSubmitHeader,
                _: &'a [u8],
            ) -> BoxFuture<'a, Result<UsbSubmitResult, String>> {
                Box::pin(std::future::pending())
            }
            fn cancel(
                &mut self,
                _: AttachmentGeneration,
                _: UrbId,
            ) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
                Box::pin(std::future::pending())
            }
            fn has_async_completions(&self) -> bool {
                false
            }
            fn next_completion(&mut self) -> BoxFuture<'_, Result<Vec<u8>, String>> {
                Box::pin(std::future::pending())
            }
            fn shutdown(self: Box<Self>) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
            fn hold(&mut self) -> BoxFuture<'_, bool> {
                Box::pin(std::future::pending())
            }
        }

        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            hold_or_release_bounded(
                Box::new(HungHold {
                    dropped: Arc::clone(&dropped),
                }),
                hold_epoch(),
                tokio::time::Instant::now(),
            ),
        )
        .await
        .unwrap();
        assert!(dropped.load(std::sync::atomic::Ordering::Acquire));
    }

    #[tokio::test]
    async fn cancellation_releases_a_worker_whose_completion_channel_is_full() {
        struct Completing {
            reached: Arc<tokio::sync::Notify>,
            released: Arc<std::sync::atomic::AtomicBool>,
        }
        impl UsbTabletResponder for Completing {
            fn device(&self) -> UsbHardDeviceMsg {
                device(1)
            }
            fn update_pen(&mut self, _: PenEvent) {}
            fn submit<'a>(
                &'a mut self,
                _: UsbUrbSubmitHeader,
                _: &'a [u8],
            ) -> BoxFuture<'a, Result<UsbSubmitResult, String>> {
                Box::pin(async { Ok(UsbSubmitResult::Pending) })
            }
            fn cancel(
                &mut self,
                _: AttachmentGeneration,
                _: UrbId,
            ) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
                Box::pin(async { Ok(None) })
            }
            fn has_async_completions(&self) -> bool {
                true
            }
            fn next_completion(&mut self) -> BoxFuture<'_, Result<Vec<u8>, String>> {
                Box::pin(async move {
                    self.reached.notify_one();
                    disconnected_completion(header(7).generation, header(7).urb_id)
                        .ok_or_else(|| "completion unavailable".to_owned())
                })
            }
            fn shutdown(self: Box<Self>) -> BoxFuture<'static, ()> {
                Box::pin(async move {
                    self.released
                        .store(true, std::sync::atomic::Ordering::Release);
                })
            }
        }
        let reached = Arc::new(tokio::sync::Notify::new());
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (_commands, requests) = tokio::sync::mpsc::channel(1);
        let (results, _inbox) = tokio::sync::mpsc::channel(1);
        results.try_send(Ok(vec![0])).unwrap();
        let (cancel, stopped) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(run_device_worker(
            Box::new(Completing {
                reached: Arc::clone(&reached),
                released: Arc::clone(&released),
            }),
            requests,
            results,
            stopped,
            Arc::new(AtomicUsize::new(0)),
            Arc::new(tokio::sync::Notify::new()),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), reached.notified())
            .await
            .unwrap();
        cancel.send_replace(true);
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert!(released.load(std::sync::atomic::Ordering::Acquire));
    }

    #[tokio::test]
    async fn a_held_optional_worker_rebinds_without_replaying_the_old_generation() {
        struct Reusable(Fake);
        impl UsbTabletResponder for Reusable {
            fn device(&self) -> UsbHardDeviceMsg {
                self.0.device()
            }
            fn update_pen(&mut self, event: PenEvent) {
                self.0.update_pen(event);
            }
            fn submit<'a>(
                &'a mut self,
                header: UsbUrbSubmitHeader,
                payload: &'a [u8],
            ) -> BoxFuture<'a, Result<UsbSubmitResult, String>> {
                self.0.submit(header, payload)
            }
            fn cancel(
                &mut self,
                generation: AttachmentGeneration,
                urb_id: UrbId,
            ) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
                self.0.cancel(generation, urb_id)
            }
            fn has_async_completions(&self) -> bool {
                false
            }
            fn next_completion(&mut self) -> BoxFuture<'_, Result<Vec<u8>, String>> {
                Box::pin(std::future::pending())
            }
            fn shutdown(self: Box<Self>) -> BoxFuture<'static, ()> {
                Box::pin(async {})
            }
            fn hold(&mut self) -> BoxFuture<'_, bool> {
                Box::pin(async { true })
            }
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let responder = Box::new(Reusable(Fake {
            device: device(4),
            seen: Arc::clone(&seen),
            fail: false,
        }));
        let mut first = UsbDevices::new(true);
        let old = first.attach(responder, "first").ok().unwrap();
        first.start_optional_worker(old.device);
        assert!(
            first
                .on_result(&UsbDeviceResultMsg::attached(
                    old.device,
                    &old.usb_device,
                    NonZeroU64::new(7).unwrap(),
                ))
                .is_none()
        );
        assert!(matches!(
            first.submit(header(7), &[]).await.unwrap(),
            Some(UsbSubmitResult::Pending)
        ));
        let (handle, old_frame) = first.next_completion_with_handle().await.unwrap();
        assert_eq!(handle, old.device);
        assert_eq!(
            arcen_protocol::decode_usb_urb_complete(&old_frame)
                .unwrap()
                .0
                .generation,
            header(7).generation
        );
        let (_, mut held) = first.detach(old.device, "reconnecting").unwrap();
        assert!(held.hold().await);
        let mut second = UsbDevices::new(true);
        let new = second.attach(held, "resumed").ok().unwrap();
        second.start_optional_worker(new.device);
        assert!(
            second
                .on_result(&UsbDeviceResultMsg::attached(
                    new.device,
                    &new.usb_device,
                    NonZeroU64::new(9).unwrap(),
                ))
                .is_none()
        );
        assert!(matches!(
            second.submit(header(9), &[]).await.unwrap(),
            Some(UsbSubmitResult::Pending)
        ));
        let (handle, new_frame) = second.next_completion_with_handle().await.unwrap();
        assert_eq!(handle, new.device);
        assert_eq!(
            arcen_protocol::decode_usb_urb_complete(&new_frame)
                .unwrap()
                .0
                .generation,
            header(9).generation
        );
        assert_eq!(*seen.lock().unwrap(), [4, 4]);
        for responder in second.take_all() {
            responder.shutdown().await;
        }
    }

    #[test]
    fn each_device_has_its_own_handle_generation_and_lifecycle() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut set = UsbDevices::new(true);
        let first = set
            .attach(fake(1, &seen), "ticked for this host")
            .ok()
            .unwrap();
        let second = set.attach(fake(2, &seen), "plugged in").ok().unwrap();
        assert_eq!((first.device, second.device), (1, 2));
        assert_eq!(second.usb_device.serial(), Some("S2"));
        assert_eq!(second.reason.as_str(), "plugged in");
        // Until the Pier names a generation, a URB reaches no device.
        assert_eq!(
            block_on(set.submit(header(7), &[])).unwrap().map(|_| ()),
            None
        );
        let generation = |value| NonZeroU64::new(value).unwrap();
        assert!(
            set.on_result(&UsbDeviceResultMsg::attached(1, &device(1), generation(7)))
                .is_none()
        );
        assert!(
            set.on_result(&UsbDeviceResultMsg::attached(2, &device(2), generation(9)))
                .is_none()
        );
        block_on(set.submit(header(9), &[])).unwrap().unwrap();
        block_on(set.submit(header(7), &[])).unwrap().unwrap();
        assert_eq!(*seen.lock().unwrap(), [2, 1]);
        // A Pier that names one generation twice loses the second device.
        let third = set.attach(fake(3, &seen), "x").ok().unwrap();
        assert!(
            set.on_result(&UsbDeviceResultMsg::attached(
                third.device,
                &device(3),
                generation(9)
            ))
            .is_some()
        );
        // Giving one back leaves the other attached.
        let handle = set.find(0x054C, 1, Some("S1")).unwrap();
        let (record, _responder) = set.detach(handle, "given back").unwrap();
        assert_eq!(record.unwrap().device, 1);
        assert_eq!(set.handles(), [2]);
        assert!(block_on(set.submit(header(7), &[])).unwrap().is_none());
        block_on(set.submit(header(9), &[])).unwrap().unwrap();
        // The Pier refusing or stopping a device takes it out alone.
        assert!(
            set.on_result(&UsbDeviceResultMsg::refused(2, &device(2), "denied"))
                .is_some()
        );
        assert!(set.is_empty());
    }

    #[test]
    fn an_older_pier_takes_the_hello_device_alone_whatever_its_generation() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut set = UsbDevices::new(false);
        set.insert_hello(fake(5, &seen));
        assert_eq!(set.hello_device().unwrap().product_id, 5);
        assert!(
            set.attach(fake(6, &seen), "x").is_err(),
            "no records for it"
        );
        block_on(set.submit(header(42), &[])).unwrap().unwrap();
        assert_eq!(*seen.lock().unwrap(), [5]);
        let (record, _) = set.detach(HELLO_USB_DEVICE, "ended").unwrap();
        assert!(record.is_none());
    }

    #[test]
    fn a_device_that_fails_is_named_so_it_alone_stops() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut set = UsbDevices::new(true);
        let record = set
            .attach(
                Box::new(Fake {
                    device: device(1),
                    seen: Arc::clone(&seen),
                    fail: true,
                }),
                "x",
            )
            .ok()
            .unwrap();
        set.on_result(&UsbDeviceResultMsg::attached(
            record.device,
            &device(1),
            NonZeroU64::new(3).unwrap(),
        ));
        let failure = block_on(set.submit(header(3), &[])).unwrap_err();
        assert_eq!(failure.handle, 1);
        let completion = disconnected_completion(header(3).generation, header(3).urb_id).unwrap();
        let (decoded, _) = arcen_protocol::decode_usb_urb_complete(&completion).unwrap();
        assert_eq!(decoded.status, UrbStatus::Disconnected);
    }

    /// A device that can wait for the next connection, and says when it
    /// is given back.
    struct Waiting {
        device: UsbHardDeviceMsg,
        released: Arc<std::sync::atomic::AtomicBool>,
    }

    impl UsbTabletResponder for Waiting {
        fn device(&self) -> UsbHardDeviceMsg {
            self.device.clone()
        }
        fn update_pen(&mut self, _event: PenEvent) {}
        fn submit<'a>(
            &'a mut self,
            _header: UsbUrbSubmitHeader,
            _payload: &'a [u8],
        ) -> BoxFuture<'a, Result<UsbSubmitResult, String>> {
            Box::pin(async { Err("not used".to_owned()) })
        }
        fn cancel(
            &mut self,
            _generation: AttachmentGeneration,
            _urb_id: UrbId,
        ) -> BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
            Box::pin(async { Ok(None) })
        }
        fn has_async_completions(&self) -> bool {
            false
        }
        fn next_completion(&mut self) -> BoxFuture<'_, Result<Vec<u8>, String>> {
            Box::pin(std::future::pending())
        }
        fn shutdown(self: Box<Self>) -> BoxFuture<'static, ()> {
            let released = Arc::clone(&self.released);
            Box::pin(async move {
                released.store(true, std::sync::atomic::Ordering::SeqCst);
            })
        }
        fn hold(&mut self) -> BoxFuture<'_, bool> {
            Box::pin(async { true })
        }
    }

    fn waiting(
        product_id: u16,
    ) -> (
        Box<dyn UsbTabletResponder>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        (
            Box::new(Waiting {
                device: device(product_id),
                released: Arc::clone(&released),
            }),
            released,
        )
    }

    fn released_soon(flag: &std::sync::atomic::AtomicBool) -> bool {
        for _ in 0..200 {
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    }

    // One test: the held set is the Deck's own, one per process.
    #[test]
    fn a_device_waits_only_until_the_shell_gives_the_sessions_devices_back() {
        let services = crate::services::test_support::UnavailableServices;
        // A lost connection: the device waits, and the resume takes it.
        let epoch = hold_epoch();
        let (responder, released) = waiting(41);
        block_on(hold_or_release(responder, epoch));
        assert_eq!(held_count(), 1);
        let resumed = block_on(held_or_captured_device(&services, 0x054C, 41, None)).ok();
        assert!(resumed.is_some() && held_count() == 0);
        assert!(!released.load(std::sync::atomic::Ordering::SeqCst));
        // The shell gives up: a held device goes back to this computer.
        let epoch = hold_epoch();
        let (responder, released) = waiting(42);
        block_on(hold_or_release(responder, epoch));
        release_held_devices();
        assert_eq!(held_count(), 0);
        assert!(released_soon(&released));
        // A session that ends after the shell gave its devices back (the
        // task finished late) holds nothing: its device goes back too.
        let epoch = hold_epoch();
        release_held_devices();
        let (responder, released) = waiting(43);
        block_on(hold_or_release(responder, epoch));
        assert_eq!(held_count(), 0);
        assert!(released.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn a_give_back_takes_every_device_the_tick_names_attached_or_not() {
        use crate::hid_devices::ForwardTick;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let identical = || -> Box<dyn UsbTabletResponder> {
            let mut device = device(5);
            device.serial_number = None;
            Box::new(Fake {
                device,
                seen: Arc::clone(&seen),
                fail: false,
            })
        };
        // Two identical pads without serial numbers are one tick: the first
        // is attached, the second plugged in and queued.
        let mut set = UsbDevices::new(true);
        set.attach(identical(), "ticked for this host")
            .ok()
            .unwrap();
        let mut captures = UsbCaptures::default();
        let tick = ForwardTick::Device {
            vendor_id: 0x054C,
            product_id: 5,
            serial: None,
            tablet: false,
        };
        captures.push(tick, "plugged in".to_owned());
        // Unticked: the queued one never goes, and the attached one comes
        // back, with the record that tells the Pier.
        assert!(captures.give_back(0x054C, 5, None));
        let given = set.give_back(0x054C, 5, None, "unticked");
        assert_eq!(given.len(), 1);
        assert!(given[0].0.is_some());
        assert!(set.is_empty());
        assert_eq!(captures.start_next(), None);
        // A tick without a serial number names an attached device that has
        // one, as everywhere else.
        set.attach(fake(6, &seen), "ticked").ok().unwrap();
        assert_eq!(set.give_back(0x054C, 6, None, "unticked").len(), 1);
        assert!(set.is_empty());
    }

    #[test]
    fn a_device_given_back_before_it_is_attached_never_is() {
        use crate::hid_devices::ForwardTick;
        let tick = |product_id| ForwardTick::Device {
            vendor_id: 0x054C,
            product_id,
            serial: None,
            tablet: false,
        };
        let mut captures = UsbCaptures::default();
        captures.push(tick(1), "ticked".to_owned());
        captures.push(tick(2), "ticked".to_owned());
        assert_eq!(captures.start_next().map(|(tick, _)| tick), Some(tick(1)));
        // One capture at a time.
        assert_eq!(captures.start_next(), None);
        // Unticked while its capture runs: released when it finishes.
        assert!(captures.give_back(0x054C, 1, None));
        assert!(!captures.finished());
        // Unticked while queued: never captured.
        assert!(captures.give_back(0x054C, 2, Some("S2")));
        assert_eq!(captures.start_next(), None);
        // Something else: not ours to give back here.
        assert!(!captures.give_back(0x054C, 3, None));
        captures.push(tick(3), "plugged in".to_owned());
        assert_eq!(captures.start_next().map(|(tick, _)| tick), Some(tick(3)));
        assert!(captures.finished());
    }

    #[test]
    fn a_full_capture_queue_refuses_new_work_without_discarding_accepted_devices() {
        use crate::hid_devices::ForwardTick;
        let tick = |product_id| ForwardTick::Device {
            vendor_id: 0x054C,
            product_id,
            serial: None,
            tablet: false,
        };
        let mut captures = UsbCaptures::default();
        for id in 0..u16::from(arcen_usb_bridge::MAX_HID_FORWARD_DEVICES) {
            assert!(captures.push(tick(id), "ticked".to_owned()));
        }
        assert!(!captures.push(tick(99), "over capacity".to_owned()));
        for id in 0..u16::from(arcen_usb_bridge::MAX_HID_FORWARD_DEVICES) {
            assert_eq!(captures.start_next().map(|(tick, _)| tick), Some(tick(id)));
            assert!(captures.finished());
        }
        assert_eq!(captures.start_next(), None);
        assert!(captures.push(tick(99), "now admitted".to_owned()));
    }
}
