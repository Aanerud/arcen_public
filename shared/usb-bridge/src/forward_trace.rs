// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The forwarding trace: one record per URB frame that crosses a bridge
//! boundary, and the per-attachment counters, the same on every Deck and
//! Pier.
//!
//! A Pier submits and cancels URBs; the Deck answers each with a completion.
//! Every frame carries the attachment generation and the URB id the Pier
//! chose (`arcen_protocol::UsbUrbSubmitHeader`), so the pair
//! `(generation, seq)` names the same transfer on both sides. A Deck log and
//! a Pier log of one attachment therefore line up record for record, and
//! their counters must agree when nothing was lost between them
//! (`scripts/usb-forward-trace-diff.py`).
//!
//! [`ForwardTracer`] is sans-I/O and never logs: the platform feeds it the
//! frames it sends and receives, and hands the records to
//! `arcen_observability::usb_forward`, which decides the level and keeps the
//! hot path free of formatting and of a slow log sink.

use crate::{
    AttachmentGeneration, EndpointAddress, SetupPacket, TransferDirection, TransferKind, UrbId,
    UrbStatus, UrbSubmission, UsbDeviceId, parse_configuration_descriptor,
};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Payload bytes a record keeps; the rest is counted, not copied.
pub const TRACE_PAYLOAD_BYTES: usize = 64;
/// In-flight transfers the tracer follows. The bridge itself admits far
/// fewer ([`crate::MAX_IN_FLIGHT_URBS`]); a peer that exceeds it is counted
/// as untracked rather than allowed to grow the map.
pub const MAX_TRACKED_URBS: usize = 1_024;

const REQUEST_GET_DESCRIPTOR: u8 = 0x06;
const DESCRIPTOR_CONFIGURATION: u8 = 0x02;
const HID_CLASS_OUT: u8 = 0x21;
const HID_CLASS_IN: u8 = 0xA1;
const HID_SET_REPORT: u8 = 0x09;
const HID_GET_REPORT: u8 = 0x01;
const RECIPIENT_MASK: u8 = 0x1F;
const RECIPIENT_INTERFACE: u8 = 0x01;
const RECIPIENT_ENDPOINT: u8 = 0x02;

/// Which end of the bridge wrote the record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ForwardSide {
    /// The client that holds the device.
    Deck,
    /// The host the device is forwarded to.
    Pier,
}

impl ForwardSide {
    /// The log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Deck => "deck",
            Self::Pier => "pier",
        }
    }
}

/// Which way the frame travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ForwardDirection {
    /// Submissions and cancellations.
    PierToDeck,
    /// Completions.
    DeckToPier,
}

impl ForwardDirection {
    /// The log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::PierToDeck => "pier_to_deck",
            Self::DeckToPier => "deck_to_pier",
        }
    }
}

/// What the frame is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ForwardPhase {
    Submit,
    Cancel,
    Complete,
}

impl ForwardPhase {
    /// The log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Submit => "submit",
            Self::Cancel => "cancel",
            Self::Complete => "complete",
        }
    }

    /// The direction every frame of this phase travels.
    #[must_use]
    pub const fn direction(self) -> ForwardDirection {
        match self {
            Self::Submit | Self::Cancel => ForwardDirection::PierToDeck,
            Self::Complete => ForwardDirection::DeckToPier,
        }
    }
}

/// How the device reaches the other side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ForwardRoute {
    /// Linux Pier: the in-tree `vhci-hcd`; the host's own driver binds.
    Vhci,
    /// Windows Pier: an operator-installed usbip-win2 controller.
    UsbipWin2,
    /// macOS Pier: one `IOHIDUserDevice` per published HID interface.
    IoHidUserDevice,
    /// A Pier that reads the pen itself and publishes nothing.
    HostRead,
    /// macOS Deck: the root helper's `IOUSBHost` capture.
    IoUsbHost,
    /// macOS Deck: the root helper's libusb capture.
    Libusb,
    /// Windows Deck: the USB component's `WinUSB` capture.
    WinUsb,
    /// A lab device that exists only in software.
    Synthetic,
}

impl ForwardRoute {
    /// The log token.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Vhci => "vhci",
            Self::UsbipWin2 => "usbip-win2",
            Self::IoHidUserDevice => "iohiduserdevice",
            Self::HostRead => "host-read",
            Self::IoUsbHost => "iousbhost",
            Self::Libusb => "libusb",
            Self::WinUsb => "winusb",
            Self::Synthetic => "synthetic",
        }
    }

    /// The route a Deck's USB component names in its info frame
    /// (`component_ipc::info_backend`); `None` for one this build does not
    /// know.
    #[must_use]
    pub fn from_component_backend(backend: &str) -> Option<Self> {
        match backend {
            "iousbhost" => Some(Self::IoUsbHost),
            "libusb" => Some(Self::Libusb),
            "winusb" => Some(Self::WinUsb),
            "emulated" | "synthetic" => Some(Self::Synthetic),
            _ => None,
        }
    }
}

/// The log token of a transfer type.
#[must_use]
pub const fn transfer_token(kind: TransferKind) -> &'static str {
    match kind {
        TransferKind::Control => "control",
        TransferKind::Interrupt => "interrupt",
    }
}

/// The log token of a completion status.
#[must_use]
pub const fn status_token(status: UrbStatus) -> &'static str {
    match status {
        UrbStatus::Success => "success",
        UrbStatus::Cancelled => "cancelled",
        UrbStatus::TimedOut => "timed_out",
        UrbStatus::Stall => "stall",
        UrbStatus::Disconnected => "disconnected",
        UrbStatus::Protocol => "protocol",
        UrbStatus::Io => "io",
        UrbStatus::Undelivered => "undelivered",
    }
}

/// Whether a completion status is part of normal operation. Success and
/// Cancelled always are; a stalled control request is how a device refuses
/// one it does not support (HID `SET_IDLE` often), and an interrupt
/// endpoint that stalls is recovered by a clear-halt. Everything else is
/// unexpected and logged at Level 1.
#[must_use]
pub const fn status_is_expected(status: UrbStatus) -> bool {
    matches!(
        status,
        UrbStatus::Success | UrbStatus::Cancelled | UrbStatus::Stall
    )
}

/// A bounded copy of a frame's payload.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TracePayload {
    bytes: Vec<u8>,
    total: usize,
}

impl TracePayload {
    /// Keeps at most [`TRACE_PAYLOAD_BYTES`] of `data`.
    #[must_use]
    pub fn capture(data: &[u8]) -> Self {
        Self {
            bytes: data[..data.len().min(TRACE_PAYLOAD_BYTES)].to_vec(),
            total: data.len(),
        }
    }

    /// A payload that was not copied (Level 3 is off).
    #[must_use]
    pub const fn uncaptured(total: usize) -> Self {
        Self {
            bytes: Vec::new(),
            total,
        }
    }

    /// The bytes kept.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The payload's full length.
    #[must_use]
    pub const fn total(&self) -> usize {
        self.total
    }

    /// Whether fewer bytes were kept than the payload had.
    #[must_use]
    pub fn truncated(&self) -> bool {
        self.bytes.len() < self.total
    }

    /// The kept bytes in lowercase hexadecimal, `-` when none.
    #[must_use]
    pub fn hex(&self) -> String {
        use std::fmt::Write as _;
        if self.bytes.is_empty() {
            return "-".to_owned();
        }
        let mut out = String::with_capacity(self.bytes.len() * 2);
        for byte in &self.bytes {
            let _ = write!(out, "{byte:02x}");
        }
        out
    }
}

/// One frame that crossed the bridge, as this side saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardRecord {
    pub side: ForwardSide,
    pub phase: ForwardPhase,
    pub generation: u64,
    /// The URB id on the wire: the same number on both sides.
    pub seq: u32,
    pub device: UsbDeviceId,
    /// The USB interface, when the setup packet or the configuration
    /// descriptor names it.
    pub interface: Option<u8>,
    /// `None` for a cancellation or completion of a transfer this side
    /// never saw submitted.
    pub endpoint: Option<EndpointAddress>,
    pub transfer: Option<TransferKind>,
    pub setup: Option<SetupPacket>,
    /// Completions only.
    pub status: Option<UrbStatus>,
    /// Submit: the length asked for; completion: the length returned.
    pub length: u32,
    /// Submit: the OUT data; completion: the IN data.
    pub payload: TracePayload,
    /// Completions of a transfer this side saw submitted: how long it was
    /// outstanding here.
    pub latency: Option<Duration>,
}

impl ForwardRecord {
    /// Which way the frame travelled.
    #[must_use]
    pub const fn direction(&self) -> ForwardDirection {
        self.phase.direction()
    }
}

/// Per-attachment counters. On a healthy bridge every field but the
/// latencies, `max_in_flight` and `trace_dropped` is equal on the Deck and
/// the Pier.
///
/// `max_in_flight` is each side's own window: a transfer is outstanding on
/// the Pier from the submit it sends to the completion it receives, which
/// always contains the Deck's window (submit received to completion
/// produced), so with control and interrupt traffic overlapping the Pier
/// may see one more.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ForwardCounters {
    pub submits: u64,
    pub cancels: u64,
    pub completions: u64,
    /// Interrupt OUT transfers and HID `SET_REPORT` requests.
    pub reports_pier_to_deck: u64,
    /// Interrupt IN transfers that returned data, and HID `GET_REPORT`
    /// answers.
    pub reports_deck_to_pier: u64,
    /// OUT data carried by submissions.
    pub bytes_pier_to_deck: u64,
    /// IN data carried by completions.
    pub bytes_deck_to_pier: u64,
    /// Submissions this side could not forward, and those still without a
    /// completion when the attachment ended.
    pub drops_pier_to_deck: u64,
    /// Completions this side refused or could not forward.
    pub drops_deck_to_pier: u64,
    /// Completions of a transfer that was not outstanding: the second
    /// answer to a transfer cancelled after it completed, or a stray one.
    pub unmatched: u64,
    /// Completions with an unexpected status ([`status_is_expected`]).
    pub errors: u64,
    pub stalls: u64,
    pub in_flight: u64,
    /// Informational, per side (see the type's docs).
    pub max_in_flight: u64,
    /// Longest control or interrupt OUT transfer, in microseconds.
    pub max_latency_us: u64,
    /// Longest interrupt IN transfer, in microseconds. An idle device holds
    /// one for as long as it has nothing to report.
    pub max_in_hold_us: u64,
    /// Submissions beyond [`MAX_TRACKED_URBS`].
    pub untracked: u64,
    /// Level 3 records the log could not keep up with.
    pub trace_dropped: u64,
}

impl ForwardCounters {
    /// Every counter of a detach summary, in the order the log line
    /// carries them (`arcen_observability::usb_forward`, and
    /// `scripts/usb-forward-trace-diff.py` reads them back).
    #[must_use]
    pub const fn fields(&self) -> [(&'static str, u64); 18] {
        [
            ("submits", self.submits),
            ("cancels", self.cancels),
            ("completions", self.completions),
            ("reports_p2d", self.reports_pier_to_deck),
            ("reports_d2p", self.reports_deck_to_pier),
            ("bytes_p2d", self.bytes_pier_to_deck),
            ("bytes_d2p", self.bytes_deck_to_pier),
            ("drops_p2d", self.drops_pier_to_deck),
            ("drops_d2p", self.drops_deck_to_pier),
            ("unmatched", self.unmatched),
            ("errors", self.errors),
            ("stalls", self.stalls),
            ("in_flight", self.in_flight),
            ("max_in_flight", self.max_in_flight),
            ("max_lat_us", self.max_latency_us),
            ("max_in_hold_us", self.max_in_hold_us),
            ("untracked", self.untracked),
            ("trace_dropped", self.trace_dropped),
        ]
    }

    /// The counters as `key=value` tokens, for a component's own log.
    #[must_use]
    pub fn tokens(&self) -> String {
        self.fields()
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[derive(Debug, Clone, Copy)]
struct InFlight {
    endpoint: EndpointAddress,
    transfer: TransferKind,
    setup: Option<SetupPacket>,
    started: Instant,
}

/// Follows one attachment's frames on one side (see the module docs).
#[derive(Debug)]
pub struct ForwardTracer {
    side: ForwardSide,
    device: UsbDeviceId,
    generation: Option<AttachmentGeneration>,
    /// Endpoint address to interface number, from the configuration
    /// descriptor the device served.
    interfaces: BTreeMap<u8, u8>,
    in_flight: BTreeMap<(u64, u32), InFlight>,
    counters: ForwardCounters,
    finished: bool,
}

impl ForwardTracer {
    /// A tracer for `device` on `side`.
    #[must_use]
    pub const fn new(side: ForwardSide, device: UsbDeviceId) -> Self {
        Self {
            side,
            device,
            generation: None,
            interfaces: BTreeMap::new(),
            in_flight: BTreeMap::new(),
            counters: ForwardCounters {
                submits: 0,
                cancels: 0,
                completions: 0,
                reports_pier_to_deck: 0,
                reports_deck_to_pier: 0,
                bytes_pier_to_deck: 0,
                bytes_deck_to_pier: 0,
                drops_pier_to_deck: 0,
                drops_deck_to_pier: 0,
                unmatched: 0,
                errors: 0,
                stalls: 0,
                in_flight: 0,
                max_in_flight: 0,
                max_latency_us: 0,
                max_in_hold_us: 0,
                untracked: 0,
                trace_dropped: 0,
            },
            finished: false,
        }
    }

    /// The side this tracer records.
    #[must_use]
    pub const fn side(&self) -> ForwardSide {
        self.side
    }

    /// The device this tracer records.
    #[must_use]
    pub const fn device(&self) -> UsbDeviceId {
        self.device
    }

    /// The generation of the first frame seen.
    #[must_use]
    pub const fn generation(&self) -> Option<AttachmentGeneration> {
        self.generation
    }

    /// Learns which interface each endpoint belongs to. The tracer also
    /// learns it by itself from the configuration descriptor the device
    /// serves; this is for a side that read it some other way. Returns
    /// whether the descriptor was usable.
    pub fn learn_configuration(&mut self, descriptor: &[u8]) -> bool {
        let Ok(parsed) = parse_configuration_descriptor(descriptor) else {
            return false;
        };
        if parsed.interfaces.is_empty() {
            return false;
        }
        self.interfaces.clear();
        for interface in parsed.interfaces {
            for endpoint in interface.endpoints {
                self.interfaces
                    .entry(endpoint.address.0)
                    .or_insert(interface.number.0);
            }
        }
        true
    }

    /// One submission. `capture` copies the bounded payload into the record
    /// (Level 3 is on).
    pub fn submit(
        &mut self,
        submission: &UrbSubmission,
        payload: &[u8],
        now: Instant,
        capture: bool,
    ) -> ForwardRecord {
        self.generation.get_or_insert(submission.generation);
        let counters = &mut self.counters;
        counters.submits += 1;
        counters.bytes_pier_to_deck += len_u64(payload.len());
        if is_out_report(submission) {
            counters.reports_pier_to_deck += 1;
        }
        let key = (submission.generation.get(), submission.urb_id.get());
        if self.in_flight.len() >= MAX_TRACKED_URBS && !self.in_flight.contains_key(&key) {
            self.counters.untracked += 1;
        } else {
            self.in_flight.insert(
                key,
                InFlight {
                    endpoint: submission.endpoint,
                    transfer: submission.transfer_kind,
                    setup: submission.setup,
                    started: now,
                },
            );
            self.note_in_flight();
        }
        ForwardRecord {
            side: self.side,
            phase: ForwardPhase::Submit,
            generation: key.0,
            seq: key.1,
            device: self.device,
            interface: self.interface_of(submission.endpoint, submission.setup),
            endpoint: Some(submission.endpoint),
            transfer: Some(submission.transfer_kind),
            setup: submission.setup,
            status: None,
            length: submission.declared_length,
            payload: payload_of(payload, capture),
            latency: None,
        }
    }

    /// One cancellation. The transfer stays outstanding until its answer.
    pub fn cancel(&mut self, generation: AttachmentGeneration, urb: UrbId) -> ForwardRecord {
        self.generation.get_or_insert(generation);
        self.counters.cancels += 1;
        let key = (generation.get(), urb.get());
        let known = self.in_flight.get(&key).copied();
        ForwardRecord {
            side: self.side,
            phase: ForwardPhase::Cancel,
            generation: key.0,
            seq: key.1,
            device: self.device,
            interface: known.and_then(|entry| self.interface_of(entry.endpoint, entry.setup)),
            endpoint: known.map(|entry| entry.endpoint),
            transfer: known.map(|entry| entry.transfer),
            setup: known.and_then(|entry| entry.setup),
            status: None,
            length: 0,
            payload: TracePayload::default(),
            latency: None,
        }
    }

    /// One completion.
    pub fn complete(
        &mut self,
        generation: AttachmentGeneration,
        urb: UrbId,
        status: UrbStatus,
        payload: &[u8],
        now: Instant,
        capture: bool,
    ) -> ForwardRecord {
        self.generation.get_or_insert(generation);
        let key = (generation.get(), urb.get());
        let entry = self.in_flight.remove(&key);
        let counters = &mut self.counters;
        counters.completions += 1;
        counters.bytes_deck_to_pier += len_u64(payload.len());
        counters.in_flight = len_u64(self.in_flight.len());
        if !status_is_expected(status) {
            counters.errors += 1;
        }
        if status == UrbStatus::Stall {
            counters.stalls += 1;
        }
        let latency = entry.map(|entry| now.saturating_duration_since(entry.started));
        match entry {
            None => counters.unmatched += 1,
            Some(entry) => {
                let micros = latency.map_or(0, |latency| {
                    u64::try_from(latency.as_micros()).unwrap_or(u64::MAX)
                });
                let interrupt_in = entry.transfer == TransferKind::Interrupt
                    && entry.endpoint.direction() == TransferDirection::In;
                if interrupt_in {
                    counters.max_in_hold_us = counters.max_in_hold_us.max(micros);
                } else {
                    counters.max_latency_us = counters.max_latency_us.max(micros);
                }
                if status == UrbStatus::Success && is_in_report(&entry, payload) {
                    counters.reports_deck_to_pier += 1;
                }
                if status == UrbStatus::Success && is_configuration_request(entry.setup) {
                    self.learn_configuration(payload);
                }
            }
        }
        let interface = entry.and_then(|entry| self.interface_of(entry.endpoint, entry.setup));
        ForwardRecord {
            side: self.side,
            phase: ForwardPhase::Complete,
            generation: key.0,
            seq: key.1,
            device: self.device,
            interface,
            endpoint: entry.map(|entry| entry.endpoint),
            transfer: entry.map(|entry| entry.transfer),
            setup: entry.and_then(|entry| entry.setup),
            status: Some(status),
            length: u32::try_from(payload.len()).unwrap_or(u32::MAX),
            payload: payload_of(payload, capture),
            latency,
        }
    }

    /// A frame this side refused or could not forward: a malformed frame, a
    /// guard violation, a failed write.
    pub fn refused(&mut self, direction: ForwardDirection) {
        match direction {
            ForwardDirection::PierToDeck => self.counters.drops_pier_to_deck += 1,
            ForwardDirection::DeckToPier => self.counters.drops_deck_to_pier += 1,
        }
    }

    /// Level 3 records the log could not keep up with.
    pub fn note_trace_dropped(&mut self, count: u64) {
        self.counters.trace_dropped = self.counters.trace_dropped.saturating_add(count);
    }

    /// The counters so far.
    #[must_use]
    pub const fn counters(&self) -> ForwardCounters {
        self.counters
    }

    /// Transfers submitted and not yet answered.
    #[must_use]
    pub fn outstanding(&self) -> u64 {
        len_u64(self.in_flight.len())
    }

    /// Ends the attachment: transfers still outstanding count as dropped.
    /// Calling it again changes nothing.
    pub fn finish(&mut self) -> ForwardCounters {
        if !self.finished {
            self.finished = true;
            self.counters.drops_pier_to_deck += len_u64(self.in_flight.len());
            self.in_flight.clear();
            self.counters.in_flight = 0;
        }
        self.counters
    }

    fn note_in_flight(&mut self) {
        let current = len_u64(self.in_flight.len());
        self.counters.in_flight = current;
        self.counters.max_in_flight = self.counters.max_in_flight.max(current);
    }

    fn interface_of(&self, endpoint: EndpointAddress, setup: Option<SetupPacket>) -> Option<u8> {
        match setup {
            Some(setup) => {
                let target = setup.index.to_le_bytes()[0];
                match setup.request_type & RECIPIENT_MASK {
                    RECIPIENT_INTERFACE => Some(target),
                    RECIPIENT_ENDPOINT => self.interfaces.get(&target).copied(),
                    _ => None,
                }
            }
            None => self.interfaces.get(&endpoint.0).copied(),
        }
    }
}

/// Where a sans-I/O bridge engine reports the frames it produces and takes
/// in, so a platform's forwarding log sees each one exactly once without
/// the engine logging anything itself. `arcen_observability::usb_forward::
/// UsbForwardLog` implements it.
pub trait FrameObserver: Send + Sync + std::fmt::Debug {
    /// The bridge is up; `kept` are the interfaces the host uses, `hidden`
    /// the ones it does not.
    fn attached(&self, generation: AttachmentGeneration, kept: &[u8], hidden: &[u8]);
    /// A URB frame sent or received, in order.
    fn frame(&self, frame: &[u8]);
    /// The attachment ended; `failure` when a forwarding failure ended it.
    fn ended(&self, reason: &str, failure: bool);
    /// Transfers seen submitted and not yet answered: what an attachment
    /// that ended while the other side is still there waits for before it
    /// reports [`Self::ended`].
    fn outstanding(&self) -> u64;
    /// An authorized interface the host's publish policy does not present.
    fn withheld(&self, interface: u8, refusal: &crate::PublishRefusal) {
        let _ = (interface, refusal);
    }
    /// A descriptor the device served contradicts its authorization; the
    /// attachment ends.
    fn guard_violation(&self, violation: &crate::BridgedDeviceViolation) {
        let _ = violation;
    }
}

fn len_u64(length: usize) -> u64 {
    u64::try_from(length).unwrap_or(u64::MAX)
}

fn payload_of(data: &[u8], capture: bool) -> TracePayload {
    if capture {
        TracePayload::capture(data)
    } else {
        TracePayload::uncaptured(data.len())
    }
}

fn is_out_report(submission: &UrbSubmission) -> bool {
    match submission.setup {
        Some(setup) => setup.request_type == HID_CLASS_OUT && setup.request == HID_SET_REPORT,
        None => {
            submission.transfer_kind == TransferKind::Interrupt
                && submission.endpoint.direction() == TransferDirection::Out
        }
    }
}

fn is_in_report(entry: &InFlight, payload: &[u8]) -> bool {
    if payload.is_empty() {
        return false;
    }
    match entry.setup {
        Some(setup) => setup.request_type == HID_CLASS_IN && setup.request == HID_GET_REPORT,
        None => {
            entry.transfer == TransferKind::Interrupt
                && entry.endpoint.direction() == TransferDirection::In
        }
    }
}

fn is_configuration_request(setup: Option<SetupPacket>) -> bool {
    setup.is_some_and(|setup| {
        setup.request_type == 0x80
            && setup.request == REQUEST_GET_DESCRIPTOR
            && setup.descriptor_type() == DESCRIPTOR_CONFIGURATION
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::{NonZeroU32, NonZeroU64};

    const DEVICE: UsbDeviceId = UsbDeviceId {
        vendor_id: 0x056a,
        product_id: 0x0374,
        bcd_device: 0x0100,
    };

    fn generation() -> AttachmentGeneration {
        AttachmentGeneration::new(NonZeroU64::new(7).unwrap())
    }

    fn urb(id: u32) -> UrbId {
        UrbId::new(NonZeroU32::new(id).unwrap())
    }

    fn interrupt_in(id: u32) -> UrbSubmission {
        UrbSubmission {
            generation: generation(),
            urb_id: urb(id),
            endpoint: EndpointAddress(0x81),
            transfer_kind: TransferKind::Interrupt,
            timeout_ms: 0,
            declared_length: 10,
            setup: None,
        }
    }

    fn control(id: u32, setup: SetupPacket) -> UrbSubmission {
        UrbSubmission {
            generation: generation(),
            urb_id: urb(id),
            endpoint: EndpointAddress(if setup.request_type & 0x80 == 0 {
                0x00
            } else {
                0x80
            }),
            transfer_kind: TransferKind::Control,
            timeout_ms: 1_000,
            declared_length: u32::from(setup.length),
            setup: Some(setup),
        }
    }

    /// One configuration, interface 0 (HID, endpoint 0x81), interface 1
    /// (HID, endpoints 0x82 and 0x02).
    fn configuration() -> Vec<u8> {
        let mut bytes = vec![9, 2, 0, 0, 2, 1, 0, 0x80, 50];
        bytes.extend_from_slice(&[9, 4, 0, 0, 1, 3, 0, 0, 0]);
        bytes.extend_from_slice(&[7, 5, 0x81, 3, 10, 0, 4]);
        bytes.extend_from_slice(&[9, 4, 1, 0, 2, 3, 0, 0, 0]);
        bytes.extend_from_slice(&[7, 5, 0x82, 3, 64, 0, 4]);
        bytes.extend_from_slice(&[7, 5, 0x02, 3, 64, 0, 4]);
        let total = u16::try_from(bytes.len()).unwrap().to_le_bytes();
        bytes[2] = total[0];
        bytes[3] = total[1];
        bytes
    }

    #[test]
    fn both_sides_produce_the_same_records_and_counters() {
        let start = Instant::now();
        let mut deck = ForwardTracer::new(ForwardSide::Deck, DEVICE);
        let mut pier = ForwardTracer::new(ForwardSide::Pier, DEVICE);
        for tracer in [&mut deck, &mut pier] {
            let submit = tracer.submit(&interrupt_in(3), &[], start, true);
            let complete = tracer.complete(
                generation(),
                urb(3),
                UrbStatus::Success,
                &[1, 2, 3],
                start + Duration::from_millis(4),
                true,
            );
            assert_eq!((submit.generation, submit.seq), (7, 3));
            assert_eq!(submit.direction(), ForwardDirection::PierToDeck);
            assert_eq!(complete.direction(), ForwardDirection::DeckToPier);
            assert_eq!(complete.endpoint, Some(EndpointAddress(0x81)));
            assert_eq!(complete.payload.hex(), "010203");
            assert_eq!(complete.latency, Some(Duration::from_millis(4)));
        }
        let mut deck_counters = deck.finish();
        let pier_counters = pier.finish();
        assert_eq!(deck_counters.reports_deck_to_pier, 1);
        assert_eq!(deck_counters.bytes_deck_to_pier, 3);
        assert_eq!(deck_counters.max_in_hold_us, 4_000);
        deck_counters.max_in_hold_us = pier_counters.max_in_hold_us;
        assert_eq!(deck_counters, pier_counters);
    }

    #[test]
    fn interfaces_come_from_the_served_configuration() {
        let start = Instant::now();
        let mut tracer = ForwardTracer::new(ForwardSide::Pier, DEVICE);
        let descriptor = configuration();
        let request = SetupPacket {
            request_type: 0x80,
            request: REQUEST_GET_DESCRIPTOR,
            value: 0x0200,
            index: 0,
            length: u16::try_from(descriptor.len()).unwrap(),
        };
        assert_eq!(
            tracer
                .submit(&control(1, request), &[], start, true)
                .interface,
            None
        );
        tracer.complete(
            generation(),
            urb(1),
            UrbStatus::Success,
            &descriptor,
            start,
            true,
        );

        let mut out = interrupt_in(2);
        out.endpoint = EndpointAddress(0x02);
        let set_report = SetupPacket {
            request_type: HID_CLASS_OUT,
            request: HID_SET_REPORT,
            value: 0x0302,
            index: 1,
            length: 2,
        };
        assert_eq!(tracer.submit(&out, &[9, 9], start, true).interface, Some(1));
        assert_eq!(
            tracer.submit(&interrupt_in(4), &[], start, true).interface,
            Some(0)
        );
        let record = tracer.submit(&control(5, set_report), &[2, 1], start, true);
        assert_eq!(record.interface, Some(1));
        assert_eq!(tracer.counters().reports_pier_to_deck, 2);
        assert_eq!(tracer.counters().bytes_pier_to_deck, 4);
    }

    #[test]
    fn payload_is_bounded_and_uncaptured_when_level_3_is_off() {
        let start = Instant::now();
        let mut tracer = ForwardTracer::new(ForwardSide::Deck, DEVICE);
        let data = vec![0xAB; TRACE_PAYLOAD_BYTES + 10];
        tracer.submit(&interrupt_in(1), &[], start, true);
        let kept = tracer.complete(generation(), urb(1), UrbStatus::Success, &data, start, true);
        assert_eq!(kept.payload.bytes().len(), TRACE_PAYLOAD_BYTES);
        assert_eq!(kept.payload.total(), data.len());
        assert!(kept.payload.truncated());
        tracer.submit(&interrupt_in(2), &[], start, false);
        let skipped = tracer.complete(
            generation(),
            urb(2),
            UrbStatus::Success,
            &data,
            start,
            false,
        );
        assert!(skipped.payload.bytes().is_empty());
        assert_eq!(skipped.payload.hex(), "-");
        assert_eq!(skipped.length, u32::try_from(data.len()).unwrap());
    }

    #[test]
    fn cancels_late_answers_errors_and_outstanding_transfers_are_counted() {
        let start = Instant::now();
        let mut tracer = ForwardTracer::new(ForwardSide::Pier, DEVICE);
        tracer.submit(&interrupt_in(1), &[], start, false);
        tracer.submit(&interrupt_in(2), &[], start, false);
        tracer.submit(&interrupt_in(3), &[], start, false);
        assert_eq!(tracer.counters().max_in_flight, 3);
        let cancel = tracer.cancel(generation(), urb(1));
        assert_eq!(cancel.endpoint, Some(EndpointAddress(0x81)));
        tracer.complete(generation(), urb(1), UrbStatus::Success, &[1], start, false);
        tracer.complete(
            generation(),
            urb(1),
            UrbStatus::Cancelled,
            &[],
            start,
            false,
        );
        tracer.complete(generation(), urb(2), UrbStatus::Io, &[], start, false);
        tracer.refused(ForwardDirection::DeckToPier);
        let counters = tracer.finish();
        assert_eq!(counters.cancels, 1);
        assert_eq!(counters.unmatched, 1);
        assert_eq!(counters.errors, 1);
        assert_eq!(counters.drops_deck_to_pier, 1);
        assert_eq!(counters.drops_pier_to_deck, 1, "urb 3 never answered");
        assert_eq!(counters.in_flight, 0);
        assert_eq!(tracer.finish(), counters, "finishing twice changes nothing");
    }

    #[test]
    fn the_tracker_is_bounded() {
        let start = Instant::now();
        let mut tracer = ForwardTracer::new(ForwardSide::Deck, DEVICE);
        let count = u32::try_from(MAX_TRACKED_URBS).unwrap() + 5;
        for id in 1..=count {
            tracer.submit(&interrupt_in(id), &[], start, false);
        }
        assert_eq!(tracer.counters().untracked, 5);
        assert_eq!(tracer.counters().in_flight, len_u64(MAX_TRACKED_URBS));
    }
}
