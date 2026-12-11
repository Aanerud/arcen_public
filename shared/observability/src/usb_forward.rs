// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Writes the USB forwarding records (`arcen_telemetry::usb_forward`) the
//! same way on every Deck and Pier.
//!
//! A platform makes one [`UsbForwardLog`] per attachment and hands it every
//! URB frame that crosses its bridge boundary ([`UsbForwardLog::frame`]),
//! whichever way it goes. The shared [`ForwardTracer`] keeps the counters;
//! this module picks each record's level and writes it.
//!
//! Level 3 must never slow the bridge or a video thread. A frame record is
//! formatted and written on one background thread, fed through a bounded
//! queue; when the log cannot keep up the record is dropped and counted,
//! and the count appears as `trace_dropped` in the detach summary. With
//! Level 3 off nothing is copied or queued: the frame costs a counter
//! update.

use std::fmt::{Display, Write as _};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Instant;

use arcen_protocol::messages::{HELLO_USB_DEVICE, UsbHardDeviceMsg};
use arcen_protocol::{
    FrameType, UsbUrbCompletionHeader, UsbUrbSubmitHeader, decode_usb_urb_cancel,
    decode_usb_urb_complete, decode_usb_urb_submit,
};
use arcen_telemetry::OperationalProfile;
use arcen_telemetry::usb_forward::{TARGET, UsbForwardEvent, field};
use arcen_usb_bridge::device_lifecycle::{AttachRefusal, PierDevices};
pub use arcen_usb_bridge::forward_trace::{
    ForwardCounters, ForwardDirection, ForwardRoute, ForwardSide, FrameObserver,
};
use arcen_usb_bridge::forward_trace::{
    ForwardRecord, ForwardTracer, status_is_expected, status_token, transfer_token,
};
use arcen_usb_bridge::{
    AttachmentGeneration, UrbId, UrbStatus, UrbSubmission, UsbDeviceId, UsbipError, UsbipOpOutcome,
    UsbipOpRefusal, UsbipRefusedSubmit, UsbipSubmitRefusal,
};
use tracing::Dispatch;

mod admission_log;

pub use admission_log::{
    classified_claims, classified_device, descriptor_error_token, forward_refusal_token,
    forward_refused, guard_violation_token, hid_devices_config_refused, hid_refusal_token,
    hidden_target_token, input_path_token, publish_refusal_token, view_error_token,
};

/// Level 3 records waiting for the log writer before new ones are dropped.
pub const TRACE_QUEUE_CAPACITY: usize = 4_096;
/// Longest free text a record carries.
pub const MAX_REASON_CHARS: usize = 240;

/// The pen button bits [`PenButtonLog`] follows.
const PEN_LEFT: u8 = 1;
const PEN_RIGHT: u8 = 2;
const PEN_MIDDLE: u8 = 4;
const PEN_ERASER: u8 = 8;
/// Wire bits of `PenEventMsg::buttons`.
const WIRE_RIGHT_CLICK: u16 = 1;
const WIRE_MIDDLE_CLICK: u16 = 2;

/// Writes one record at its level.
fn emit(event: UsbForwardEvent, line: &str) {
    match event.profile() {
        OperationalProfile::Critical => tracing::error!(target: TARGET, "{line}"),
        OperationalProfile::Error => tracing::warn!(target: TARGET, "{line}"),
        OperationalProfile::Info => tracing::info!(target: TARGET, "{line}"),
        OperationalProfile::Debug => tracing::debug!(target: TARGET, "{line}"),
    }
}

/// Whether Level 3 records reach any log right now.
fn level_3_on() -> bool {
    tracing::enabled!(target: TARGET, tracing::Level::DEBUG)
}

/// One record's message: the event name, then `key=value` tokens.
struct Line(String);

impl Line {
    fn new(event: UsbForwardEvent) -> Self {
        let mut line = String::with_capacity(160);
        line.push_str(event.name());
        Self(line)
    }

    fn kv(mut self, key: &str, value: impl Display) -> Self {
        let _ = write!(self.0, " {key}={value}");
        self
    }

    fn device(self, device: UsbDeviceId) -> Self {
        self.kv(field::VENDOR, format_args!("{:04x}", device.vendor_id))
            .kv(field::PRODUCT, format_args!("{:04x}", device.product_id))
    }

    fn generation(self, generation: Option<u64>) -> Self {
        match generation {
            Some(generation) => self.kv(field::GENERATION, generation),
            None => self.kv(field::GENERATION, '-'),
        }
    }

    /// Free text, quoted, always last.
    fn reason(mut self, reason: &str) -> Self {
        let _ = write!(self.0, " {}=\"", field::REASON);
        for character in reason.chars().take(MAX_REASON_CHARS) {
            self.0.push(match character {
                '"' => '\'',
                character if character.is_control() => ' ',
                character => character,
            });
        }
        self.0.push('"');
        self
    }

    fn emit(self, event: UsbForwardEvent) {
        emit(event, &self.0);
    }
}

fn optional(value: Option<impl Display>) -> String {
    value.map_or_else(|| "-".to_owned(), |value| value.to_string())
}

fn interfaces(list: &[u8]) -> String {
    if list.is_empty() {
        return "-".to_owned();
    }
    list.iter().map(u8::to_string).collect::<Vec<_>>().join(",")
}

/// The message of one frame record.
#[must_use]
pub fn urb_line(record: &ForwardRecord, route: ForwardRoute) -> String {
    let setup = record.setup.map(|setup| {
        let mut hex = String::with_capacity(16);
        let [value_low, value_high] = setup.value.to_le_bytes();
        let [index_low, index_high] = setup.index.to_le_bytes();
        let [length_low, length_high] = setup.length.to_le_bytes();
        for byte in [
            setup.request_type,
            setup.request,
            value_low,
            value_high,
            index_low,
            index_high,
            length_low,
            length_high,
        ] {
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    });
    Line::new(UsbForwardEvent::Urb)
        .kv(field::SIDE, record.side.token())
        .kv(field::ROUTE, route.token())
        .kv(field::GENERATION, record.generation)
        .kv(field::SEQ, record.seq)
        .kv(field::DIRECTION, record.direction().token())
        .kv(field::PHASE, record.phase.token())
        .device(record.device)
        .kv(field::INTERFACE, optional(record.interface))
        .kv(
            field::ENDPOINT,
            optional(
                record
                    .endpoint
                    .map(|endpoint| format!("0x{:02x}", endpoint.0)),
            ),
        )
        .kv(
            field::TRANSFER,
            optional(record.transfer.map(transfer_token)),
        )
        .kv(field::SETUP, optional(setup))
        .kv(field::STATUS, optional(record.status.map(status_token)))
        .kv(field::LENGTH, record.length)
        .kv(
            field::LATENCY_US,
            optional(
                record
                    .latency
                    .map(|latency| u64::try_from(latency.as_micros()).unwrap_or(u64::MAX)),
            ),
        )
        .kv(field::DATA, record.payload.hex())
        .kv(field::TRUNCATED, u8::from(record.payload.truncated()))
        .0
}

enum Pending {
    Urb {
        record: ForwardRecord,
        route: ForwardRoute,
    },
    Line(String),
}

struct Queued {
    dispatch: Dispatch,
    pending: Pending,
}

/// The bounded hand-off from the bridge to the Level 3 writer.
#[derive(Debug)]
pub struct TraceQueue {
    sender: SyncSender<Queued>,
}

impl TraceQueue {
    /// The process's queue and its writer thread, started on first use.
    fn global() -> Arc<Self> {
        static QUEUE: OnceLock<Arc<TraceQueue>> = OnceLock::new();
        Arc::clone(QUEUE.get_or_init(|| {
            let (queue, receiver) = Self::bounded(TRACE_QUEUE_CAPACITY);
            // Without its writer the queue fills and every record is counted
            // as dropped; the bridge is never held up either way.
            let _ = std::thread::Builder::new()
                .name("arcen-usb-trace".to_owned())
                .spawn(move || while drain_one(&receiver) {});
            Arc::new(queue)
        }))
    }

    fn bounded(capacity: usize) -> (Self, Receiver<Queued>) {
        let (sender, receiver) = std::sync::mpsc::sync_channel(capacity);
        (Self { sender }, receiver)
    }

    /// Queues a record for the writer, in the caller's log context. `false`
    /// when the writer is behind and the record was dropped.
    fn push(&self, pending: Pending) -> bool {
        let dispatch = tracing::dispatcher::get_default(Dispatch::clone);
        self.sender.try_send(Queued { dispatch, pending }).is_ok()
    }
}

/// Writes one queued record; `false` once every sender is gone.
fn drain_one(receiver: &Receiver<Queued>) -> bool {
    let Ok(queued) = receiver.recv() else {
        return false;
    };
    let line = match queued.pending {
        Pending::Urb { record, route } => urb_line(&record, route),
        Pending::Line(line) => line,
    };
    tracing::dispatcher::with_default(&queued.dispatch, || {
        emit(UsbForwardEvent::Urb, &line);
    });
    true
}

struct State {
    tracer: ForwardTracer,
    /// Unexpected statuses already reported at Level 1, one bit each.
    reported: u8,
    ended: bool,
}

/// One attachment's USB forwarding log on one side (see the module docs).
///
/// Safe to share between the thread that sends frames and the one that
/// receives them. Dropped without [`Self::detached`], it writes the detach
/// summary with the reason `dropped`.
pub struct UsbForwardLog {
    side: ForwardSide,
    route: ForwardRoute,
    device: UsbDeviceId,
    handle: Option<u16>,
    started: Instant,
    state: Mutex<State>,
    queue: Arc<TraceQueue>,
}

impl std::fmt::Debug for UsbForwardLog {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("UsbForwardLog")
            .field("side", &self.side)
            .field("route", &self.route)
            .field("device", &self.device)
            .finish_non_exhaustive()
    }
}

impl UsbForwardLog {
    /// A log for `device` forwarded by `route`, written on `side`.
    #[must_use]
    pub fn new(side: ForwardSide, route: ForwardRoute, device: UsbDeviceId) -> Self {
        Self::with_queue(side, route, device, TraceQueue::global())
    }

    fn with_queue(
        side: ForwardSide,
        route: ForwardRoute,
        device: UsbDeviceId,
        queue: Arc<TraceQueue>,
    ) -> Self {
        Self {
            side,
            route,
            device,
            handle: None,
            started: Instant::now(),
            state: Mutex::new(State {
                tracer: ForwardTracer::new(side, device),
                reported: 0,
                ended: false,
            }),
            queue,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The same log for the device a connection knows as `handle`
    /// ([`arcen_protocol::messages::USB_HARD_DEVICES_CAPABILITY`]): every
    /// Level 2 record names it.
    #[must_use]
    pub const fn with_handle(mut self, handle: u16) -> Self {
        self.handle = Some(handle);
        self
    }

    fn line(&self, event: UsbForwardEvent) -> Line {
        let line = Line::new(event)
            .kv(field::SIDE, self.side.token())
            .kv(field::ROUTE, self.route.token());
        match self.handle {
            Some(handle) => line.kv(field::HANDLE, handle),
            None => line,
        }
    }

    /// Level 2: the bridge is up. `kept` are the interfaces the other side
    /// gets, `hidden` the ones it does not.
    pub fn attached(&self, generation: Option<AttachmentGeneration>, kept: &[u8], hidden: &[u8]) {
        self.line(UsbForwardEvent::Attached)
            .generation(generation.map(AttachmentGeneration::get))
            .device(self.device)
            .kv("kept", interfaces(kept))
            .kv("hidden", interfaces(hidden))
            .emit(UsbForwardEvent::Attached);
    }

    /// The frame this side sent or received: a URB submission,
    /// cancellation or completion. Anything else, or a frame that does not
    /// decode, is ignored (the platform's own decoder reports it).
    pub fn frame(&self, frame: &[u8]) {
        match frame.first().copied() {
            Some(byte) if byte == FrameType::UsbBridgeUrbSubmit as u8 => {
                if let Ok((header, payload)) = decode_usb_urb_submit(frame) {
                    self.submit(&header, payload);
                }
            }
            Some(byte) if byte == FrameType::UsbBridgeUrbCancel as u8 => {
                if let Ok((generation, urb)) = decode_usb_urb_cancel(frame) {
                    self.cancel(generation, urb);
                }
            }
            Some(byte) if byte == FrameType::UsbBridgeUrbComplete as u8 => {
                if let Ok((header, payload)) = decode_usb_urb_complete(frame) {
                    self.completion(&header, payload);
                }
            }
            _ => {}
        }
    }

    /// Every frame of a batch, in order.
    pub fn frames<'a>(&self, frames: impl IntoIterator<Item = &'a Vec<u8>>) {
        for frame in frames {
            self.frame(frame);
        }
    }

    /// One URB submission.
    pub fn submit(&self, header: &UsbUrbSubmitHeader, payload: &[u8]) {
        let submission = UrbSubmission {
            generation: header.generation,
            urb_id: header.urb_id,
            endpoint: header.endpoint,
            transfer_kind: header.transfer_kind,
            timeout_ms: header.timeout_ms,
            declared_length: header.declared_length,
            setup: header.setup,
        };
        let capture = level_3_on();
        let record = self
            .state()
            .tracer
            .submit(&submission, payload, Instant::now(), capture);
        if capture {
            self.queue_record(record);
        }
    }

    /// One URB cancellation.
    pub fn cancel(&self, generation: AttachmentGeneration, urb: UrbId) {
        let capture = level_3_on();
        let record = self.state().tracer.cancel(generation, urb);
        if capture {
            self.queue_record(record);
        }
    }

    /// One URB completion.
    pub fn completion(&self, header: &UsbUrbCompletionHeader, payload: &[u8]) {
        let capture = level_3_on();
        let (record, first_of_kind) = {
            let mut state = self.state();
            let record = state.tracer.complete(
                header.generation,
                header.urb_id,
                header.status,
                payload,
                Instant::now(),
                capture,
            );
            let bit = status_bit(header.status);
            let first = !status_is_expected(header.status) && state.reported & bit == 0;
            state.reported |= bit;
            (record, first)
        };
        if first_of_kind {
            self.line(UsbForwardEvent::UnexpectedStatus)
                .kv(field::GENERATION, record.generation)
                .kv(field::SEQ, record.seq)
                .device(self.device)
                .kv(
                    field::ENDPOINT,
                    optional(
                        record
                            .endpoint
                            .map(|endpoint| format!("0x{:02x}", endpoint.0)),
                    ),
                )
                .kv(
                    field::TRANSFER,
                    optional(record.transfer.map(transfer_token)),
                )
                .kv(field::STATUS, status_token(header.status))
                .reason("further completions with this status are counted in the summary")
                .emit(UsbForwardEvent::UnexpectedStatus);
        }
        if capture {
            self.queue_record(record);
        }
    }

    /// A frame this side refused or could not pass on; counted as dropped.
    pub fn refused(&self, direction: ForwardDirection) {
        self.state().tracer.refused(direction);
    }

    /// Level 0: a descriptor the device served contradicts what was
    /// admitted; the completion carrying it was dropped.
    pub fn guard_violation(&self, reason: &str) {
        self.guard_violation_with(None, reason);
    }

    /// [`Self::guard_violation`] with the violation's tokens.
    fn guard_violation_with(&self, tokens: Option<(&str, Option<&str>)>, reason: &str) {
        let generation = {
            let mut state = self.state();
            state.tracer.refused(ForwardDirection::DeckToPier);
            state.tracer.generation().map(AttachmentGeneration::get)
        };
        let mut line = self
            .line(UsbForwardEvent::GuardViolation)
            .generation(generation)
            .device(self.device);
        if let Some((violation, unsafe_report)) = tokens {
            line = line.kv("violation", violation);
            if let Some(unsafe_report) = unsafe_report {
                line = line.kv("unsafe", unsafe_report);
            }
        }
        line.reason(reason).emit(UsbForwardEvent::GuardViolation);
    }

    fn generation_value(&self) -> Option<u64> {
        self.state()
            .tracer
            .generation()
            .map(AttachmentGeneration::get)
    }

    /// Queues a preformatted Level 3 line, counting it when the writer is
    /// behind.
    fn queue_line(&self, line: String) {
        if !self.queue.push(Pending::Line(line)) {
            self.state().tracer.note_trace_dropped(1);
        }
    }

    /// Level 0: forwarding failed and ends the device or the bridge.
    pub fn failed(&self, reason: &str) {
        let generation = self
            .state()
            .tracer
            .generation()
            .map(AttachmentGeneration::get);
        self.line(UsbForwardEvent::ForwardFailed)
            .generation(generation)
            .device(self.device)
            .reason(reason)
            .emit(UsbForwardEvent::ForwardFailed);
    }

    /// Level 2: the bridge ended, then the detach summary. Only the first
    /// call writes.
    pub fn detached(&self, reason: &str) {
        let (counters, generation) = {
            let mut state = self.state();
            if state.ended {
                return;
            }
            state.ended = true;
            let generation = state.tracer.generation().map(AttachmentGeneration::get);
            (state.tracer.finish(), generation)
        };
        self.line(UsbForwardEvent::Detached)
            .generation(generation)
            .device(self.device)
            .reason(reason)
            .emit(UsbForwardEvent::Detached);
        let mut line = self
            .line(UsbForwardEvent::Summary)
            .generation(generation)
            .device(self.device);
        for (name, value) in counters.fields() {
            line = line.kv(name, value);
        }
        line.kv("seconds", self.started.elapsed().as_secs())
            .reason(reason)
            .emit(UsbForwardEvent::Summary);
    }

    /// The device this log records.
    #[must_use]
    pub const fn device(&self) -> UsbDeviceId {
        self.device
    }

    /// The counters so far.
    #[must_use]
    pub fn counters(&self) -> ForwardCounters {
        self.state().tracer.counters()
    }

    fn queue_record(&self, record: ForwardRecord) {
        let route = self.route;
        if !self.queue.push(Pending::Urb { record, route }) {
            self.state().tracer.note_trace_dropped(1);
        }
    }
}

impl Drop for UsbForwardLog {
    fn drop(&mut self) {
        self.detached("dropped");
    }
}

impl FrameObserver for UsbForwardLog {
    fn attached(&self, generation: AttachmentGeneration, kept: &[u8], hidden: &[u8]) {
        Self::attached(self, Some(generation), kept, hidden);
    }

    fn frame(&self, frame: &[u8]) {
        Self::frame(self, frame);
    }

    fn ended(&self, reason: &str, failure: bool) {
        if failure {
            self.failed(reason);
        }
        self.detached(reason);
    }

    fn outstanding(&self) -> u64 {
        self.state().tracer.outstanding()
    }

    fn withheld(&self, interface: u8, refusal: &arcen_usb_bridge::PublishRefusal) {
        Self::withheld(self, interface, refusal);
    }

    fn guard_violation(&self, violation: &arcen_usb_bridge::BridgedDeviceViolation) {
        self.guard_refused(violation);
    }
}

const fn status_bit(status: UrbStatus) -> u8 {
    match status {
        UrbStatus::Success => 1,
        UrbStatus::Cancelled => 2,
        UrbStatus::TimedOut => 4,
        UrbStatus::Stall => 8,
        UrbStatus::Disconnected => 16,
        UrbStatus::Protocol => 32,
        UrbStatus::Io => 64,
        UrbStatus::Undelivered => 128,
    }
}

/// Level 2: a device was offered for forwarding.
pub fn device_seen(side: ForwardSide, device: UsbDeviceId, interface_numbers: &[u8]) {
    Line::new(UsbForwardEvent::DeviceSeen)
        .kv(field::SIDE, side.token())
        .device(device)
        .kv("interfaces", interfaces(interface_numbers))
        .emit(UsbForwardEvent::DeviceSeen);
}

/// Level 2: what the shared classifier made of a device; `reason` says why
/// when it is not admissible.
pub fn classified(side: ForwardSide, device: UsbDeviceId, outcome: &str, reason: Option<&str>) {
    let line = Line::new(UsbForwardEvent::Classified)
        .kv(field::SIDE, side.token())
        .device(device)
        .kv("outcome", outcome);
    match reason {
        Some(reason) => line.reason(reason),
        None => line,
    }
    .emit(UsbForwardEvent::Classified);
}

/// Level 2: admission let the device through on `route`.
pub fn admitted(side: ForwardSide, route: ForwardRoute, device: UsbDeviceId) {
    Line::new(UsbForwardEvent::Admitted)
        .kv(field::SIDE, side.token())
        .kv(field::ROUTE, route.token())
        .device(device)
        .emit(UsbForwardEvent::Admitted);
}

/// Level 2: admission refused the device.
pub fn refused(side: ForwardSide, device: Option<UsbDeviceId>, reason: &str) {
    let line = Line::new(UsbForwardEvent::Refused).kv(field::SIDE, side.token());
    match device {
        Some(device) => line.device(device),
        None => line,
    }
    .reason(reason)
    .emit(UsbForwardEvent::Refused);
}

/// Level 2: a Pier's effective device-forwarding policy, at start:
/// whether it is on, whether `usb.hid_devices` was written (`config`) or
/// absent (`default`, which is on), how many `allow` entries (`all` when
/// none are written) and `deny` entries, and the most devices at once.
pub fn policy(enabled: bool, configured: bool, allow: Option<usize>, deny: usize, max: u8) {
    Line::new(UsbForwardEvent::Policy)
        .kv(field::SIDE, ForwardSide::Pier.token())
        .kv("enabled", u8::from(enabled))
        .kv("source", if configured { "config" } else { "default" })
        .kv(
            "allow",
            allow.map_or_else(|| "all".to_owned(), |count| count.to_string()),
        )
        .kv("deny", deny)
        .kv("max", max)
        .emit(UsbForwardEvent::Policy);
}

/// Level 2: whether the session (`seat`, a
/// `arcen_usb_bridge::HardUsbSessionSeat` token) may take a device by
/// `path` (`tablet_bridge`, `host_decoded` or `forwarded`), and why not.
pub fn session(
    side: ForwardSide,
    device: Option<UsbDeviceId>,
    handle: Option<u16>,
    seat: &str,
    path: &str,
    decision: Result<(), &str>,
) {
    let mut line = Line::new(UsbForwardEvent::Session).kv(field::SIDE, side.token());
    if let Some(handle) = handle {
        line = line.kv(field::HANDLE, handle);
    }
    if let Some(device) = device {
        line = line.device(device);
    }
    let line = line.kv("seat", seat).kv("path", path);
    match decision {
        Ok(()) => line.kv("decision", "admitted"),
        Err(reason) => line.kv("decision", "refused").reason(reason),
    }
    .emit(UsbForwardEvent::Session);
}

/// What a lifecycle request asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceRequest {
    /// Attach the device.
    Attach,
    /// Detach it.
    Detach,
}

/// Level 2: a device's attach or detach was asked for, by `by` (`deck` or
/// `pier`), with `reason`. The serial number is never written, only
/// whether the device has one.
pub fn request(
    side: ForwardSide,
    action: DeviceRequest,
    handle: u16,
    device: Option<&UsbHardDeviceMsg>,
    by: ForwardSide,
    reason: &str,
) {
    let mut line = Line::new(UsbForwardEvent::Request)
        .kv(field::SIDE, side.token())
        .kv(
            "action",
            match action {
                DeviceRequest::Attach => "attach",
                DeviceRequest::Detach => "detach",
            },
        )
        .kv(field::HANDLE, handle)
        .kv("by", by.token());
    if let Some(device) = device {
        line = line.device(offered_identity(device)).kv(
            "serial",
            if device.serial().is_some() {
                "yes"
            } else {
                "no"
            },
        );
    }
    line.reason(reason).emit(UsbForwardEvent::Request);
}

/// A Pier's first step for the Deck's attach request: records it
/// ([`request`]), checks it against this connection's devices
/// ([`PierDevices::check`]; the hello's handle is the hello's device) and
/// records a device refused earlier on this connection ([`refused`]).
///
/// # Errors
///
/// The refusal, as the Deck is told it.
pub fn pier_attach_request<B>(
    devices: &PierDevices<B>,
    handle: u16,
    device: &UsbHardDeviceMsg,
    reason: &str,
) -> Result<(), String> {
    request(
        ForwardSide::Pier,
        DeviceRequest::Attach,
        handle,
        Some(device),
        ForwardSide::Deck,
        reason,
    );
    let checked = devices.check(
        handle,
        handle == HELLO_USB_DEVICE,
        device.vendor_id,
        device.product_id,
    );
    if let Err(refusal @ AttachRefusal::RefusedEarlier { .. }) = &checked {
        refused(
            ForwardSide::Pier,
            Some(offered_identity(device)),
            &refusal.to_string(),
        );
    }
    checked.map_err(|refusal| refusal.to_string())
}

/// Level 2: one admission decision as a whole: the device a Deck offered,
/// what the shared classifier made of it ([`classified_claims`]: tablet,
/// input path, admitted HID device or refused, with the typed reason), and
/// whether this route admitted it or refused it (`Err` carries the reason). With nothing offered only the
/// refusal is written.
pub fn admission(
    side: ForwardSide,
    route: ForwardRoute,
    device: Option<&UsbHardDeviceMsg>,
    outcome: Result<(), &str>,
) {
    let Some(device) = device else {
        if let Err(reason) = outcome {
            refused(side, None, reason);
        }
        return;
    };
    let identity = offered_identity(device);
    let interface_numbers: Vec<u8> = device
        .hid_report_descriptors
        .iter()
        .map(|claim| claim.interface)
        .collect();
    device_seen(side, identity, &interface_numbers);
    classified_claims(side, identity, device.device_class, || {
        device.report_descriptors()
    });
    match outcome {
        Ok(()) => admitted(side, route, identity),
        Err(reason) => refused(side, Some(identity), reason),
    }
}

/// The identity a Deck's offer claims.
#[must_use]
pub const fn offered_identity(device: &UsbHardDeviceMsg) -> UsbDeviceId {
    UsbDeviceId {
        vendor_id: device.vendor_id,
        product_id: device.product_id,
        bcd_device: device.bcd_device,
    }
}

/// Level 1: a device could not be attached.
pub fn attach_failed(
    side: ForwardSide,
    route: ForwardRoute,
    device: Option<UsbDeviceId>,
    reason: &str,
) {
    failure(
        UsbForwardEvent::AttachFailed,
        side,
        Some(route),
        device,
        reason,
    );
}

/// Level 1: a device could not be detached cleanly.
pub fn detach_failed(side: ForwardSide, route: ForwardRoute, device: UsbDeviceId, reason: &str) {
    failure(
        UsbForwardEvent::DetachFailed,
        side,
        Some(route),
        Some(device),
        reason,
    );
}

/// Level 1: a Deck could not capture the device.
pub fn capture_failed(side: ForwardSide, route: Option<ForwardRoute>, reason: &str) {
    failure(UsbForwardEvent::CaptureFailed, side, route, None, reason);
}

fn failure(
    event: UsbForwardEvent,
    side: ForwardSide,
    route: Option<ForwardRoute>,
    device: Option<UsbDeviceId>,
    reason: &str,
) {
    let mut line = Line::new(event).kv(field::SIDE, side.token());
    if let Some(route) = route {
        line = line.kv(field::ROUTE, route.token());
    }
    if let Some(device) = device {
        line = line.device(device);
    }
    line.reason(reason).emit(event);
}

/// Longest record line [`relay_line`] passes on.
pub const MAX_RELAYED_LINE_BYTES: usize = 1_024;

/// Writes a record line another Arcen process produced (a bridge helper's
/// standard error) at its record's level. `false` when the line is not a
/// USB forwarding record; the caller keeps it as a plain diagnostic.
pub fn relay_line(line: &str) -> bool {
    let line = line.trim_end();
    let Some(event) = line.split(' ').next().and_then(UsbForwardEvent::from_name) else {
        return false;
    };
    let mut end = line.len().min(MAX_RELAYED_LINE_BYTES);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    let bounded: String = line[..end]
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    emit(event, &bounded);
    true
}

const fn submit_refusal_index(reason: UsbipSubmitRefusal) -> usize {
    match reason {
        UsbipSubmitRefusal::Isochronous { .. } => 0,
        UsbipSubmitRefusal::UnknownTransferFlags(_) => 1,
        UsbipSubmitRefusal::DirectionFlagMismatch => 2,
        UsbipSubmitRefusal::ZeroPacket => 3,
        UsbipSubmitRefusal::MalformedPortReset => 4,
    }
}

const SUBMIT_REFUSAL_TOKENS: [&str; 5] = [
    "isochronous",
    "unknown_transfer_flags",
    "direction_flag_mismatch",
    "zero_packet",
    "malformed_port_reset",
];

const fn op_refusal_token(refusal: &UsbipOpRefusal) -> &'static str {
    match refusal {
        UsbipOpRefusal::Version(_) => "version",
        UsbipOpRefusal::UnknownCode(_) => "unknown_code",
        UsbipOpRefusal::RequestStatus(_) => "request_status",
        UsbipOpRefusal::MalformedBusId => "malformed_busid",
        UsbipOpRefusal::UnknownBusId(_) => "unknown_busid",
    }
}

/// The record lines of a USB/IP server's own decisions, the same on every
/// Pier that plays a device over USB/IP (`vhci-hcd`, usbip-win2). A server
/// may run in a helper process without a log, so each record is returned as
/// its line: write it where [`relay_line`] reads it, or pass it to
/// [`relay_line`] directly.
///
/// A client may resubmit the same refused URB in a loop: only the first
/// refusal of each kind is a line, the rest are counted in
/// [`Self::summary`].
#[derive(Debug)]
pub struct UsbipNotes {
    side: ForwardSide,
    route: ForwardRoute,
    refused: [u64; 5],
    resets: u64,
}

impl UsbipNotes {
    /// Notes for the server on `side` serving `route`.
    #[must_use]
    pub const fn new(side: ForwardSide, route: ForwardRoute) -> Self {
        Self {
            side,
            route,
            refused: [0; 5],
            resets: 0,
        }
    }

    fn line(&self, event: UsbForwardEvent) -> Line {
        Line::new(event)
            .kv(field::SIDE, self.side.token())
            .kv(field::ROUTE, self.route.token())
    }

    /// Level 2: a client imported the device.
    #[must_use]
    pub fn imported(&self, busid: &str, devid: u32) -> String {
        self.line(UsbForwardEvent::UsbipImported)
            .kv("devid", format_args!("0x{devid:08x}"))
            .reason(busid)
            .0
    }

    /// Level 1: the op phase closed with a refusal; `None` for a device
    /// list, which is routine.
    #[must_use]
    pub fn op_closed(&self, outcome: &UsbipOpOutcome) -> Option<String> {
        let UsbipOpOutcome::Refused(refusal) = outcome else {
            return None;
        };
        Some(
            self.line(UsbForwardEvent::UsbipOpRefused)
                .kv("refusal", op_refusal_token(refusal))
                .reason(&refusal.to_string())
                .0,
        )
    }

    /// Level 1: one URB refused, the first of its kind; `None` for a repeat.
    pub fn submit_refused(&mut self, refused: &UsbipRefusedSubmit) -> Option<String> {
        let index = submit_refusal_index(refused.reason);
        self.refused[index] += 1;
        if self.refused[index] > 1 {
            return None;
        }
        let mut line = self
            .line(UsbForwardEvent::UsbipSubmitRefused)
            .kv("usbip_seq", refused.seqnum)
            .kv("refusal", SUBMIT_REFUSAL_TOKENS[index]);
        if let UsbipSubmitRefusal::Isochronous { packets } = refused.reason {
            line = line.kv("packets", packets);
        }
        Some(
            line.reason("further refusals of this kind are counted at the end")
                .0,
        )
    }

    /// Level 2: a port reset was answered.
    pub fn port_reset(&mut self, seqnum: u32) -> String {
        self.resets += 1;
        self.line(UsbForwardEvent::UsbipPortReset)
            .kv("usbip_seq", seqnum)
            .kv("count", self.resets)
            .0
    }

    /// Level 0: a protocol error ended the connection.
    #[must_use]
    pub fn error(&self, error: &UsbipError) -> String {
        self.line(UsbForwardEvent::UsbipError)
            .reason(&error.to_string())
            .0
    }

    /// Level 1, once at the end: how many URBs of each kind were refused,
    /// when any was refused more than once.
    #[must_use]
    pub fn summary(&self) -> Option<String> {
        if self.refused.iter().all(|count| *count <= 1) {
            return None;
        }
        let mut line = self
            .line(UsbForwardEvent::UsbipSubmitRefused)
            .kv("refusal", "total");
        for (token, count) in SUBMIT_REFUSAL_TOKENS.iter().zip(self.refused) {
            line = line.kv(token, count);
        }
        Some(line.0)
    }
}

/// Level 3: the pen button edges one pen produces, the same tokens on every
/// Deck and Pier.
///
/// `left` is the tip in contact, `right` the right-click barrel button
/// (wire bit 0; Windows Ink `PEN_FLAG_BARREL`), `middle` the middle-click
/// barrel button (wire bit 1) and `eraser` the eraser in contact. Only
/// changes are written, never positions or pressure.
#[derive(Debug)]
pub struct PenButtonLog {
    side: ForwardSide,
    path: &'static str,
    held: u8,
    dropped: u64,
    queue: Arc<TraceQueue>,
}

impl PenButtonLog {
    /// A log for one pen on `side`; `path` names the input path
    /// (`tablet_support` or `native_tablet`).
    #[must_use]
    pub fn new(side: ForwardSide, path: &'static str) -> Self {
        Self::with_queue(side, path, TraceQueue::global())
    }

    fn with_queue(side: ForwardSide, path: &'static str, queue: Arc<TraceQueue>) -> Self {
        Self {
            side,
            path,
            held: 0,
            dropped: 0,
            queue,
        }
    }

    /// One pen sample: `buttons` are the wire bits (`PenEventMsg::buttons`),
    /// `eraser` whether the eraser end is the tool.
    pub fn observe(&mut self, buttons: u16, touching: bool, eraser: bool) {
        let mut held = 0;
        if touching {
            held |= if eraser { PEN_ERASER } else { PEN_LEFT };
        }
        if buttons & WIRE_RIGHT_CLICK != 0 {
            held |= PEN_RIGHT;
        }
        if buttons & WIRE_MIDDLE_CLICK != 0 {
            held |= PEN_MIDDLE;
        }
        let changed = held ^ self.held;
        self.held = held;
        if changed == 0 || !level_3_on() {
            return;
        }
        for (bit, name) in [
            (PEN_LEFT, "left"),
            (PEN_RIGHT, "right"),
            (PEN_MIDDLE, "middle"),
            (PEN_ERASER, "eraser"),
        ] {
            if changed & bit == 0 {
                continue;
            }
            let line = Line::new(UsbForwardEvent::PenButton)
                .kv(field::SIDE, self.side.token())
                .kv("path", self.path)
                .kv("button", name)
                .kv("pressed", u8::from(held & bit != 0))
                .kv("lost", self.dropped)
                .0;
            if !self.queue.push(Pending::Line(line)) {
                self.dropped += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_usb_bridge::{EndpointAddress, TransferKind};
    use std::io::Write;
    use std::num::{NonZeroU32, NonZeroU64};
    use tracing_subscriber::fmt::MakeWriter;

    pub(super) const DEVICE: UsbDeviceId = UsbDeviceId {
        vendor_id: 0x056a,
        product_id: 0x0374,
        bcd_device: 0x0100,
    };

    #[derive(Clone, Default)]
    pub(super) struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Captured {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    impl Captured {
        pub(super) fn lines(&self) -> Vec<String> {
            String::from_utf8(self.0.lock().unwrap().clone())
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect()
        }
    }

    pub(super) fn subscriber(
        level: tracing::Level,
        captured: &Captured,
    ) -> impl tracing::Subscriber {
        tracing_subscriber::fmt()
            .with_max_level(level)
            .with_ansi(false)
            .without_time()
            .with_writer(captured.clone())
            .finish()
    }

    fn generation() -> AttachmentGeneration {
        AttachmentGeneration::new(NonZeroU64::new(7).unwrap())
    }

    fn submit_frame(urb: u32) -> Vec<u8> {
        arcen_protocol::encode_usb_urb_submit(
            UsbUrbSubmitHeader {
                generation: generation(),
                urb_id: UrbId::new(NonZeroU32::new(urb).unwrap()),
                endpoint: EndpointAddress(0x81),
                transfer_kind: TransferKind::Interrupt,
                timeout_ms: 1_000,
                declared_length: 4,
                setup: None,
            },
            &[],
        )
        .unwrap()
    }

    fn complete_frame(urb: u32, status: UrbStatus, data: &[u8]) -> Vec<u8> {
        arcen_protocol::encode_usb_urb_complete(
            UsbUrbCompletionHeader {
                generation: generation(),
                urb_id: UrbId::new(NonZeroU32::new(urb).unwrap()),
                status,
                actual_length: u32::try_from(data.len()).unwrap(),
            },
            data,
        )
        .unwrap()
    }

    /// Runs `body` with a writer that is never drained, then drains it.
    pub(super) fn with_stalled_writer(
        capacity: usize,
        body: impl FnOnce(Arc<TraceQueue>),
    ) -> Receiver<Queued> {
        let (queue, receiver) = TraceQueue::bounded(capacity);
        body(Arc::new(queue));
        receiver
    }

    #[test]
    fn level_3_writes_every_frame_in_hex_and_the_summary_carries_the_counters() {
        let captured = Captured::default();
        tracing::subscriber::with_default(subscriber(tracing::Level::DEBUG, &captured), || {
            let receiver = with_stalled_writer(16, |queue| {
                let log =
                    UsbForwardLog::with_queue(ForwardSide::Pier, ForwardRoute::Vhci, DEVICE, queue);
                log.attached(Some(generation()), &[0], &[]);
                log.frame(&submit_frame(3));
                log.frame(&complete_frame(3, UrbStatus::Success, &[0xde, 0xad]));
                log.detached("deck closed");
            });
            while drain_one(&receiver) {}
        });
        let lines = captured.lines();
        let text = lines.join("\n");
        assert!(text.contains(
            "usb.forward.attached side=pier route=vhci gen=7 vid=056a pid=0374 kept=0 hidden=-"
        ));
        assert!(text.contains(
            "usb.forward.urb side=pier route=vhci gen=7 seq=3 dir=pier_to_deck phase=submit \
             vid=056a pid=0374 iface=- ep=0x81 xfer=interrupt setup=- status=- len=4"
        ));
        assert!(text.contains("phase=complete"));
        assert!(text.contains("status=success len=2"));
        assert!(text.contains("data=dead trunc=0"));
        assert!(text.contains(
            "usb.forward.summary side=pier route=vhci gen=7 vid=056a pid=0374 submits=1 \
             cancels=0 completions=1 reports_p2d=0 reports_d2p=1 bytes_p2d=0 bytes_d2p=2"
        ));
        assert!(text.contains("trace_dropped=0"));
        assert!(text.contains("reason=\"deck closed\""));
    }

    #[test]
    fn a_stalled_log_drops_level_3_records_and_counts_them() {
        let captured = Captured::default();
        tracing::subscriber::with_default(subscriber(tracing::Level::DEBUG, &captured), || {
            let _receiver = with_stalled_writer(2, |queue| {
                let log = UsbForwardLog::with_queue(
                    ForwardSide::Deck,
                    ForwardRoute::IoUsbHost,
                    DEVICE,
                    queue,
                );
                for urb in 1..=5 {
                    log.frame(&submit_frame(urb));
                }
                let counters = log.counters();
                assert_eq!(counters.submits, 5, "the bridge's own counts are exact");
                assert_eq!(counters.trace_dropped, 3);
                log.detached("closed");
            });
        });
        assert!(captured.lines().join("\n").contains("trace_dropped=3"));
    }

    #[test]
    fn each_level_writes_only_its_records() {
        let run = |level| {
            let captured = Captured::default();
            tracing::subscriber::with_default(subscriber(level, &captured), || {
                let receiver = with_stalled_writer(16, |queue| {
                    let log = UsbForwardLog::with_queue(
                        ForwardSide::Pier,
                        ForwardRoute::HostRead,
                        DEVICE,
                        queue,
                    );
                    log.frame(&submit_frame(1));
                    log.frame(&complete_frame(1, UrbStatus::Io, &[]));
                    log.frame(&submit_frame(2));
                    log.frame(&complete_frame(2, UrbStatus::Io, &[]));
                    log.guard_violation("interface 0 changed class");
                    log.detached("closed");
                });
                (receiver.try_iter().count(), captured.lines())
            })
        };
        let (queued, critical) = run(tracing::Level::ERROR);
        assert_eq!(queued, 0, "nothing is copied with Level 3 off");
        assert_eq!(critical.len(), 1);
        assert!(critical[0].contains("usb.forward.guard_violation"));
        let (_, error) = run(tracing::Level::WARN);
        assert_eq!(
            error
                .iter()
                .filter(|line| line.contains("usb.forward.unexpected_status"))
                .count(),
            1,
            "the first of each status only"
        );
        let (_, info) = run(tracing::Level::INFO);
        assert!(info.iter().any(|line| line.contains("errors=2")));
        let (queued, _) = run(tracing::Level::DEBUG);
        assert_eq!(queued, 4);
    }

    #[test]
    fn pen_button_edges_are_written_once_per_change() {
        let captured = Captured::default();
        tracing::subscriber::with_default(subscriber(tracing::Level::DEBUG, &captured), || {
            let receiver = with_stalled_writer(16, |queue| {
                let mut pen = PenButtonLog::with_queue(ForwardSide::Pier, "tablet_support", queue);
                pen.observe(0, false, false);
                pen.observe(WIRE_RIGHT_CLICK, false, false);
                pen.observe(WIRE_RIGHT_CLICK, false, false);
                pen.observe(0, true, false);
                pen.observe(0, true, true);
            });
            let lines: Vec<String> = receiver
                .try_iter()
                .map(|queued| match queued.pending {
                    Pending::Line(line) => line,
                    Pending::Urb { .. } => unreachable!(),
                })
                .collect();
            assert_eq!(
                lines,
                [
                    "pen.button side=pier path=tablet_support button=right pressed=1 lost=0",
                    "pen.button side=pier path=tablet_support button=left pressed=1 lost=0",
                    "pen.button side=pier path=tablet_support button=right pressed=0 lost=0",
                    "pen.button side=pier path=tablet_support button=left pressed=0 lost=0",
                    "pen.button side=pier path=tablet_support button=eraser pressed=1 lost=0",
                ]
            );
        });
    }

    /// An isochronous IN `CMD_SUBMIT` header (`usbip_protocol.rst`).
    fn iso_submit(seqnum: u32, packets: u32) -> [u8; arcen_usb_bridge::USBIP_HEADER_BYTES] {
        let mut header = [0_u8; arcen_usb_bridge::USBIP_HEADER_BYTES];
        for (offset, word) in [(0, 1), (4, seqnum), (8, 0x0001_0002), (12, 1), (16, 1)]
            .into_iter()
            .chain([(24, 192), (32, packets), (36, 1)])
        {
            header[offset..offset + 4].copy_from_slice(&u32::to_be_bytes(word));
        }
        header
    }

    #[test]
    fn a_refusal_loop_is_one_line_and_a_count_and_relayed_at_its_level() {
        let refused =
            |seqnum, packets| match arcen_usb_bridge::decode_command(&iso_submit(seqnum, packets))
                .unwrap()
            {
                arcen_usb_bridge::UsbipCommand::Refused(refused) => refused,
                other => panic!("{other:?}"),
            };
        let mut notes = UsbipNotes::new(ForwardSide::Pier, ForwardRoute::Vhci);
        let first = notes.submit_refused(&refused(1, 8)).unwrap();
        assert_eq!(
            first,
            "usb.forward.usbip_submit_refused side=pier route=vhci usbip_seq=1 \
             refusal=isochronous packets=8 reason=\"further refusals of this kind are counted \
             at the end\""
        );
        for seqnum in 2..=50 {
            assert!(notes.submit_refused(&refused(seqnum, 8)).is_none());
        }
        let summary = notes.summary().unwrap();
        assert!(summary.contains("refusal=total isochronous=50 unknown_transfer_flags=0"));

        let captured = Captured::default();
        tracing::subscriber::with_default(subscriber(tracing::Level::WARN, &captured), || {
            assert!(relay_line(&first));
            assert!(relay_line(&notes.port_reset(9)));
            assert!(!relay_line("usb-bridge-helper: detaching"));
        });
        let lines = captured.lines();
        assert_eq!(lines.len(), 1, "a port reset is Level 2: {lines:?}");
        assert!(lines[0].contains("WARN") && lines[0].contains("refusal=isochronous"));
    }
}
