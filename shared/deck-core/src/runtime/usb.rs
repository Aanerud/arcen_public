// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Native tablet seam: the platform's captured USB devices, as the session
//! engine drives them (ADR 0011, ADR 0030; macOS: the privileged helper;
//! Windows: the optional Arcen USB component), and the set of devices one
//! session holds, each with its own lifecycle ([`UsbDevices`]).

use std::future::Future;
use std::pin::Pin;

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
    let _ = std::thread::Builder::new()
        .name("arcen-usb-release".to_owned())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async move {
                for responder in held {
                    responder.shutdown().await;
                }
            });
        });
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
        let waiting: Vec<_> = self
            .slots
            .iter_mut()
            .filter(|slot| slot.responder.has_async_completions())
            .map(|slot| {
                let handle = slot.handle;
                Box::pin(async move {
                    slot.responder
                        .next_completion()
                        .await
                        .map_err(|reason| UsbDeviceFailure { handle, reason })
                })
            })
            .collect();
        if waiting.is_empty() {
            return std::future::pending().await;
        }
        let frame = futures_util::future::select_all(waiting).await.0?;
        Ok(self.for_pier(frame))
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
    /// Queues `tick` for capture, because of `reason`.
    pub fn push(&mut self, tick: crate::hid_devices::ForwardTick, reason: String) {
        self.queue.push_back((tick, reason));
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
}
