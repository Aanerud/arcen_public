// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The local boundary between a Deck and its privileged USB component.
//!
//! The component (the macOS helper, ADR 0011; the Windows service) captures
//! the tablet and the unprivileged Deck forwards URBs to it. This module is
//! the whole framing of that boundary, shared so every component and every
//! Deck parse the same bytes under the same bounds:
//!
//! - one frame is `u32` little-endian length (tag byte + payload), a tag
//!   byte, then the payload; a length of zero or above [`MAX_FRAME_BYTES`] is
//!   refused before anything is allocated;
//! - URB payloads ([`TAG_SUBMIT`], [`TAG_CANCEL`], [`TAG_COMPLETE`]) are the
//!   existing `arcen-protocol` frames, forwarded verbatim, so the boundary adds
//!   no second URB format;
//! - the component opens with [`TAG_HELLO`] (the captured device and the HID
//!   report descriptors that made it admissible) and one [`TAG_INFO`].
//!
//! **Which device (version 2).** A current Deck names the device it wants
//! before anything is captured: its first frame is [`TAG_SELECT`], a
//! [`CaptureRequest`] (a pen tablet or another admitted HID device, its
//! vendor and product ids, and its serial number when it has one). A current
//! component waits up to [`SELECT_WAIT`] for it and captures only a device
//! the request names ([`CaptureRequest::names`]); its info frame then says
//! `select=1` ([`ComponentInfo`]). A Deck that sends nothing (an older one)
//! is served as a component's [`SilentDeck`] policy says: refused, or, where
//! an operator chose compatibility, given the tablet the component picks
//! itself, as before. The macOS helper and the Windows USB service follow
//! that policy (#712 R5-09, #791). An older component
//! never says `select=1`: a current Deck then lets that capture go, and for
//! a tablet asks again the old way and keeps it only if it is the ticked
//! one; it never asks an older component for another kind of device.
//! A component that can keep a device captured across a lost connection
//! says `hold=1`; the Deck then asks with [`TAG_HOLD`], and the component
//! answers [`TAG_HELD`] once every transfer in flight has ended.
//!
//! **Written counts.** Before the [`TAG_COMPLETE`] of an OUT transfer
//! with a data stage, a current component sends [`TAG_OUT_WRITTEN`]: the
//! same completion carrying the count of bytes the device took. A current
//! Deck forwards that form to a Pier that reads it, and the plain one to any
//! other; an older Deck skips the tag, as it skips every tag it does not
//! know after the handshake.
//!
//! **Which version (version 3).** A Deck may instead open with
//! [`TAG_QUERY`]: a current component answers one [`TAG_INFO`] carrying its
//! `version=`, captures nothing, and closes ([`read_opening`],
//! [`read_query_answer`]). An older component answers anything else (an
//! error, or a tablet's hello), which reads as no version; the Deck decides
//! with [`ComponentVersion::check`] whether the component it runs is the
//! one it ships with.
//!
//! Every byte that arrives here comes from the other side of a privilege
//! boundary: the component reads what a Deck sends, and a Deck reads what
//! something claiming to be the component sends. Nothing is trusted beyond
//! these bounds; the device itself is re-checked by the shared admission.

use std::io::{Read, Write};

use crate::{MAX_HID_REPORT_DESCRIPTOR_BYTES, MAX_INTERFACES, MAX_TRANSFER_BYTES, UsbSpeed};

/// Component → Deck: the captured device's identity.
pub const TAG_HELLO: u8 = 0x01;
/// Deck → component: an `arcen-protocol` `usb_urb_submit` frame, verbatim.
pub const TAG_SUBMIT: u8 = 0x02;
/// Deck → component: an `arcen-protocol` `usb_urb_cancel` frame, verbatim.
pub const TAG_CANCEL: u8 = 0x03;
/// Component → Deck: an `arcen-protocol` `usb_urb_complete` frame, verbatim.
pub const TAG_COMPLETE: u8 = 0x04;
/// Component → Deck: a bounded UTF-8 diagnostic (a refusal or a failure).
pub const TAG_ERROR: u8 = 0x05;
/// Component → Deck: facts about the component, sent once right after
/// [`TAG_HELLO`] (see [`encode_info`]). A Deck that predates it skips the
/// frame.
pub const TAG_INFO: u8 = 0x06;
/// Deck → component, version 2: the device to capture ([`CaptureRequest`]),
/// the Deck's first frame.
pub const TAG_SELECT: u8 = 0x07;
/// Deck → component: drop every transfer in flight and keep the device
/// captured for the next connection; answered with [`TAG_HELD`].
pub const TAG_HOLD: u8 = 0x08;
/// Component → Deck: the device waits, with nothing in flight.
pub const TAG_HELD: u8 = 0x09;
/// Deck → component, version 3, as its first frame: report [`TAG_INFO`]
/// with the component's version, capture nothing, and close.
pub const TAG_QUERY: u8 = 0x0A;
/// Component → Deck, just before the [`TAG_COMPLETE`] of an OUT transfer
/// with a data stage: the same completion in the form that carries the
/// bytes the device took (#718 R1-05). A Deck that predates it skips the
/// unknown tag and forwards the plain completion, as before.
pub const TAG_OUT_WRITTEN: u8 = 0x0B;
/// Component → Deck, after the Deck's [`TAG_SELECT`] and before anything is
/// captured: a [`PROOF_NONCE_BYTES`] nonce the Deck proves it holds by sending
/// it itself, over a channel the kernel attributes to the sender (macOS: a
/// Mach message to [`PROOF_MACH_SERVICE`] whose audit trailer names the
/// signed Deck; #712 R5-09). A component sends it only when it can check
/// that proof; a Deck that cannot give one ends the handshake.
pub const TAG_PROVE: u8 = 0x0C;
/// Bytes in a [`TAG_PROVE`] nonce.
pub const PROOF_NONCE_BYTES: usize = 16;
/// How long a component waits for the proof of a [`TAG_PROVE`] nonce.
pub const PROOF_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// The macOS Mach service a Deck proves a [`TAG_PROVE`] nonce to: the
/// helper's launchd `MachServices` name.
pub const PROOF_MACH_SERVICE: &str = "tech.arcen.deck.usbhelper";
/// The Mach message id of a proof: the header, then the nonce.
pub const PROOF_MACH_MESSAGE_ID: i32 = 0x4155_5001;
/// Why a Deck that did not prove its identity was refused.
pub const PROOF_REFUSED: &str = "this Deck did not prove it is the signed Arcen Deck of this \
     user, and this computer's USB component captures only for it";

/// The payload of a [`TAG_PROVE`].
#[must_use]
pub fn encode_prove(nonce: [u8; PROOF_NONCE_BYTES]) -> Vec<u8> {
    nonce.to_vec()
}

/// Reads a [`TAG_PROVE`] payload: exactly [`PROOF_NONCE_BYTES`] bytes.
#[must_use]
pub fn decode_prove(payload: &[u8]) -> Option<[u8; PROOF_NONCE_BYTES]> {
    payload.try_into().ok()
}
/// How long a Deck waits for the answer to a [`TAG_QUERY`].
pub const QUERY_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
/// Longest version a [`ComponentInfo`] carries.
pub const MAX_VERSION_CHARS: usize = 32;
/// Upper bound for a [`TAG_INFO`] payload.
pub const MAX_INFO_BYTES: usize = 768;
/// How long a component waits for a Deck's [`TAG_SELECT`] before it serves
/// the Deck as an older one ([`SilentDeck`]). A current Deck writes it the
/// moment it connects.
pub const SELECT_WAIT: std::time::Duration = std::time::Duration::from_millis(1_500);

/// What a component does for a Deck that names no device within
/// [`SELECT_WAIT`]: a Deck from before device requests, which waits for the
/// hello and takes whatever the component picks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SilentDeck {
    /// Refused ([`SILENT_DECK_REFUSED`]): the component captures only a
    /// device a Deck named (#712 R5-09).
    #[default]
    Refused,
    /// The first attached tablet, as components before device requests did:
    /// an operator's explicit choice, for a Deck that cannot be updated.
    FirstTablet,
}

/// Why a Deck that named no device was refused.
pub const SILENT_DECK_REFUSED: &str = "this Deck named no USB device to capture, and this \
     computer's USB component captures only a device a Deck names; update Arcen Deck";

impl SilentDeck {
    /// The capture a Deck that named no device gets.
    ///
    /// # Errors
    ///
    /// [`SILENT_DECK_REFUSED`], unless the operator chose
    /// [`Self::FirstTablet`].
    pub fn request(self) -> Result<CaptureRequest, &'static str> {
        match self {
            Self::Refused => Err(SILENT_DECK_REFUSED),
            Self::FirstTablet => Ok(CaptureRequest::tablet(None, None)),
        }
    }
}
/// The start of a component's refusal that says another application on
/// this computer holds the device.
pub const IN_USE_PREFIX: &str = "in use:";
/// Most characters of a serial number (a USB string descriptor holds 126).
pub const MAX_SERIAL_CHARS: usize = 126;
const SELECT_VERSION: u8 = 1;
/// Upper bound for a [`TAG_ERROR`] payload.
pub const MAX_ERROR_BYTES: usize = 1024;

/// Upper bound for one frame (tag byte + payload).
///
/// [`MAX_TRANSFER_BYTES`] plus the largest protocol header, rounded up. Never
/// raised: older Decks and helpers enforce the same number.
pub const MAX_FRAME_BYTES: usize = MAX_TRANSFER_BYTES + 1024;

/// Bytes of the fixed device identity at the start of a hello.
const HELLO_IDENTITY_BYTES: usize = 8;

// The aggregate descriptor bound a host and the component enforce must fit
// one frame with every interface present (`<`: the frame also carries the tag).
const _: () = assert!(
    HELLO_IDENTITY_BYTES + 1 + 3 * MAX_INTERFACES + crate::MAX_CLAIMED_REPORT_DESCRIPTOR_BYTES
        < MAX_FRAME_BYTES
);

/// Why a frame could not be read or written.
#[derive(Debug)]
pub enum FrameError {
    /// The stream failed or ended.
    Io(std::io::Error),
    /// The declared or requested length is above [`MAX_FRAME_BYTES`].
    Oversized(usize),
    /// A frame with no tag byte.
    Empty,
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "USB component frame io: {error}"),
            Self::Oversized(len) => {
                write!(
                    formatter,
                    "USB component frame of {len} bytes exceeds bound"
                )
            }
            Self::Empty => formatter.write_str("USB component frame is empty"),
        }
    }
}

impl std::error::Error for FrameError {}

impl From<std::io::Error> for FrameError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// One frame as it goes on the wire.
///
/// # Errors
///
/// [`FrameError::Oversized`] when the payload does not fit [`MAX_FRAME_BYTES`].
pub fn encode_frame(tag: u8, payload: &[u8]) -> Result<Vec<u8>, FrameError> {
    let len = payload.len().saturating_add(1);
    if len > MAX_FRAME_BYTES {
        return Err(FrameError::Oversized(len));
    }
    let header = u32::try_from(len).map_err(|_| FrameError::Oversized(len))?;
    let mut frame = Vec::with_capacity(4 + len);
    frame.extend_from_slice(&header.to_le_bytes());
    frame.push(tag);
    frame.extend_from_slice(payload);
    Ok(frame)
}

/// Writes one frame and flushes.
///
/// # Errors
///
/// [`FrameError::Oversized`] for a payload beyond the bound, or the stream's
/// error.
pub fn write_frame(writer: &mut impl Write, tag: u8, payload: &[u8]) -> Result<(), FrameError> {
    writer.write_all(&encode_frame(tag, payload)?)?;
    writer.flush()?;
    Ok(())
}

/// Reads one frame from a blocking stream.
///
/// # Errors
///
/// [`FrameError::Oversized`] when the declared length is beyond the bound
/// (checked before allocating), [`FrameError::Empty`] for a frame with no tag,
/// or the stream's error (including its end).
pub fn read_frame(reader: &mut impl Read) -> Result<(u8, Vec<u8>), FrameError> {
    let mut header = [0_u8; 4];
    reader.read_exact(&mut header)?;
    let len = declared_len(header)?;
    let mut tag = [0_u8; 1];
    reader.read_exact(&mut tag)?;
    let mut payload = vec![0_u8; len - 1];
    reader.read_exact(&mut payload)?;
    Ok((tag[0], payload))
}

fn declared_len(header: [u8; 4]) -> Result<usize, FrameError> {
    let len = usize::try_from(u32::from_le_bytes(header)).unwrap_or(usize::MAX);
    if len == 0 {
        return Err(FrameError::Empty);
    }
    if len > MAX_FRAME_BYTES {
        return Err(FrameError::Oversized(len));
    }
    Ok(len)
}

/// Takes one whole frame from the front of `buffer`, or `None` when more bytes
/// are needed (and then consumes nothing).
///
/// The sans-I/O half for readers that may be cancelled mid-frame: keep every
/// received byte in `buffer`, and call this until it returns `None`.
///
/// # Errors
///
/// [`FrameError::Empty`] or [`FrameError::Oversized`] as soon as the length is
/// known; the stream is then unusable.
pub fn take_frame(buffer: &mut Vec<u8>) -> Result<Option<(u8, Vec<u8>)>, FrameError> {
    let Some(header) = buffer.get(..4) else {
        return Ok(None);
    };
    let len = declared_len([header[0], header[1], header[2], header[3]])?;
    if buffer.len() < 4 + len {
        return Ok(None);
    }
    let tag = buffer[4];
    let payload = buffer[5..4 + len].to_vec();
    buffer.drain(..4 + len);
    Ok(Some((tag, payload)))
}

/// The tag of the whole frame at the front of `buffer`, if one is there.
#[must_use]
pub fn whole_frame_tag(buffer: &[u8]) -> Option<u8> {
    let header = buffer.get(..4)?;
    let len = declared_len([header[0], header[1], header[2], header[3]]).ok()?;
    (buffer.len() >= 4 + len).then(|| buffer[4])
}

/// Numeric encoding of [`UsbSpeed`] in the hello.
#[must_use]
pub const fn speed_code(speed: UsbSpeed) -> u8 {
    match speed {
        UsbSpeed::Low => 0,
        UsbSpeed::Full => 1,
        UsbSpeed::High => 2,
    }
}

/// The [`UsbSpeed`] a hello's speed code names; `None` for any other code.
#[must_use]
pub const fn speed_from_code(code: u8) -> Option<UsbSpeed> {
    match code {
        0 => Some(UsbSpeed::Low),
        1 => Some(UsbSpeed::Full),
        2 => Some(UsbSpeed::High),
        _ => None,
    }
}

/// The captured device, as the component announces it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentHello {
    /// `idVendor`.
    pub vendor_id: u16,
    /// `idProduct`.
    pub product_id: u16,
    /// `bcdDevice`.
    pub bcd_device: u16,
    /// `bDeviceClass`.
    pub device_class: u8,
    /// Bus speed.
    pub speed: UsbSpeed,
    /// `(interface, HID report descriptor)` for the interfaces that made the
    /// device admissible.
    pub report_descriptors: Vec<(u8, Vec<u8>)>,
}

/// Bytes of a hello payload carrying descriptors of these lengths.
#[must_use]
pub fn hello_len(descriptor_lengths: impl IntoIterator<Item = usize>) -> usize {
    descriptor_lengths
        .into_iter()
        .fold(HELLO_IDENTITY_BYTES + 1, |total, length| {
            total.saturating_add(3).saturating_add(length)
        })
}

/// Whether a hello carrying these descriptors fits one frame. A component
/// asks this before it seizes the device.
#[must_use]
pub fn hello_fits(descriptor_lengths: impl IntoIterator<Item = usize>) -> bool {
    hello_len(descriptor_lengths).saturating_add(1) <= MAX_FRAME_BYTES
}

/// Encodes a [`TAG_HELLO`] payload.
///
/// Layout: vendor `u16`, product `u16`, bcdDevice `u16`, device class `u8`,
/// speed code `u8` (little-endian), then descriptor count `u8` and per
/// descriptor interface `u8`, length `u16`, bytes. A Deck that predates the
/// descriptors reads only the first eight bytes.
///
/// # Errors
///
/// Returns a message for more than [`MAX_INTERFACES`] descriptors or one
/// longer than [`MAX_HID_REPORT_DESCRIPTOR_BYTES`]: a Deck refuses both.
pub fn encode_hello(hello: &ComponentHello) -> Result<Vec<u8>, String> {
    if hello.report_descriptors.len() > MAX_INTERFACES {
        return Err("too many HID report descriptors for the component handshake".to_owned());
    }
    let mut out = Vec::with_capacity(hello_len(
        hello
            .report_descriptors
            .iter()
            .map(|(_, bytes)| bytes.len()),
    ));
    out.extend_from_slice(&hello.vendor_id.to_le_bytes());
    out.extend_from_slice(&hello.product_id.to_le_bytes());
    out.extend_from_slice(&hello.bcd_device.to_le_bytes());
    out.push(hello.device_class);
    out.push(speed_code(hello.speed));
    out.push(u8::try_from(hello.report_descriptors.len()).unwrap_or(u8::MAX));
    for (interface, descriptor) in &hello.report_descriptors {
        if descriptor.len() > MAX_HID_REPORT_DESCRIPTOR_BYTES {
            return Err("HID report descriptor too long for the component handshake".to_owned());
        }
        let length = u16::try_from(descriptor.len())
            .map_err(|_| "HID report descriptor too long for the component handshake")?;
        out.push(*interface);
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(descriptor);
    }
    Ok(out)
}

/// Decodes a [`TAG_HELLO`] payload, refusing anything out of bounds.
///
/// Exactly eight bytes (an older helper) decode with no descriptors. An
/// unknown speed code, more than [`MAX_INTERFACES`] descriptors, one longer
/// than [`MAX_HID_REPORT_DESCRIPTOR_BYTES`], a truncated descriptor or
/// trailing bytes are refused.
#[must_use]
pub fn decode_hello(payload: &[u8]) -> Option<ComponentHello> {
    let identity = payload.get(..HELLO_IDENTITY_BYTES)?;
    let speed = speed_from_code(identity[7])?;
    let mut report_descriptors = Vec::new();
    if let Some((&count, mut rest)) = payload[HELLO_IDENTITY_BYTES..].split_first() {
        if usize::from(count) > MAX_INTERFACES {
            return None;
        }
        for _ in 0..count {
            let (&interface, after) = rest.split_first()?;
            let length = usize::from(u16::from_le_bytes([*after.first()?, *after.get(1)?]));
            if length > MAX_HID_REPORT_DESCRIPTOR_BYTES {
                return None;
            }
            let bytes = after.get(2..2 + length)?;
            report_descriptors.push((interface, bytes.to_vec()));
            rest = &after[2 + length..];
        }
        if !rest.is_empty() {
            return None;
        }
    }
    Some(ComponentHello {
        vendor_id: u16::from_le_bytes([identity[0], identity[1]]),
        product_id: u16::from_le_bytes([identity[2], identity[3]]),
        bcd_device: u16::from_le_bytes([identity[4], identity[5]]),
        device_class: identity[6],
        speed,
        report_descriptors,
    })
}

/// Encodes the [`TAG_INFO`] payload of an older component: `backend=<name>`
/// alone (see [`ComponentInfo::encode`]).
#[must_use]
pub fn encode_info(backend: &str) -> Vec<u8> {
    ComponentInfo::legacy(backend).encode()
}

/// What kind of device a Deck asks a component for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureKind {
    /// A pen tablet, for Native tablet.
    Tablet,
    /// Another device the shared classifier admits for forwarding.
    Device,
}

/// The device a Deck asks its component to capture ([`TAG_SELECT`]): what
/// the user ticked, never anything else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureRequest {
    /// Tablet or another device.
    pub kind: CaptureKind,
    /// Vendor and product ids. `None` only for a tablet ticked before the
    /// device list existed ("the first tablet attached").
    pub ids: Option<(u16, u16)>,
    /// Its serial number, when the tick has one: then only the device with
    /// that serial number is captured. Without one, the first device with
    /// the ids that the component does not hold already is captured
    /// (identical devices without serial numbers are interchangeable).
    pub serial: Option<String>,
}

/// Whether a serial number is one this boundary carries: 1 to
/// [`MAX_SERIAL_CHARS`] characters and at most 255 UTF-8 bytes (its length
/// travels in one byte), none a control character. A request whose serial
/// number this refuses names its device by the ids alone.
#[must_use]
pub fn valid_serial(serial: &str) -> bool {
    let count = serial.chars().count();
    (1..=MAX_SERIAL_CHARS).contains(&count)
        && u8::try_from(serial.len()).is_ok()
        && !serial.chars().any(char::is_control)
}

impl CaptureRequest {
    /// A ticked pen tablet; `ids` `None` for the first tablet attached.
    #[must_use]
    pub fn tablet(ids: Option<(u16, u16)>, serial: Option<String>) -> Self {
        Self {
            kind: CaptureKind::Tablet,
            ids,
            serial: serial.filter(|serial| valid_serial(serial)),
        }
    }

    /// A ticked device that is not a tablet.
    #[must_use]
    pub fn device(vendor_id: u16, product_id: u16, serial: Option<String>) -> Self {
        Self {
            kind: CaptureKind::Device,
            ids: Some((vendor_id, product_id)),
            serial: serial.filter(|serial| valid_serial(serial)),
        }
    }

    /// Whether a device with these ids and serial number is the one asked
    /// for: the ids when the request has them, and the serial number when
    /// the request has one (a device without one is then another device).
    #[must_use]
    pub fn names(&self, vendor_id: u16, product_id: u16, serial: Option<&str>) -> bool {
        self.ids.is_none_or(|ids| ids == (vendor_id, product_id))
            && self
                .serial
                .as_deref()
                .is_none_or(|wanted| serial == Some(wanted))
    }

    /// Whether a device a component captured is the one asked for, when the
    /// component may not report serial numbers (an older one never does):
    /// an unreported serial number is unknown, not another device
    /// (`ForwardTick::names` in the Deck), so the ids alone decide then.
    #[must_use]
    pub fn names_reported(&self, vendor_id: u16, product_id: u16, serial: Option<&str>) -> bool {
        match serial {
            Some(_) => self.names(vendor_id, product_id, serial),
            None => self.ids.is_none_or(|ids| ids == (vendor_id, product_id)),
        }
    }

    /// A short form for logs: kind, ids, and whether a serial number was
    /// given (never the number).
    #[must_use]
    pub fn describe(&self) -> String {
        let kind = match self.kind {
            CaptureKind::Tablet => "tablet",
            CaptureKind::Device => "device",
        };
        let ids = self.ids.map_or_else(
            || "first".to_owned(),
            |(vendor, product)| format!("{vendor:04x}:{product:04x}"),
        );
        format!(
            "{kind} {ids} serial={}",
            if self.serial.is_some() { "yes" } else { "no" }
        )
    }
}

/// Encodes a [`TAG_SELECT`] payload: version `u8`, kind `u8` (0 tablet,
/// 1 device), flags `u8` (bit 0 ids, bit 1 serial), vendor `u16`, product
/// `u16` (little-endian), serial length `u8`, serial UTF-8 bytes.
#[must_use]
pub fn encode_select(request: &CaptureRequest) -> Vec<u8> {
    let serial = request
        .serial
        .as_deref()
        .filter(|serial| valid_serial(serial))
        .map(str::as_bytes);
    let (vendor, product) = request.ids.unwrap_or((0, 0));
    let mut out = vec![
        SELECT_VERSION,
        match request.kind {
            CaptureKind::Tablet => 0,
            CaptureKind::Device => 1,
        },
        u8::from(request.ids.is_some()) | (u8::from(serial.is_some()) << 1),
    ];
    out.extend_from_slice(&vendor.to_le_bytes());
    out.extend_from_slice(&product.to_le_bytes());
    let serial = serial.unwrap_or_default();
    out.push(u8::try_from(serial.len()).unwrap_or(0));
    if out.last() != Some(&0) {
        out.extend_from_slice(serial);
    }
    out
}

/// Decodes a [`TAG_SELECT`] payload, refusing anything malformed: another
/// version, an unknown kind or flag, a device without ids, a serial number
/// that is not valid UTF-8 or [`valid_serial`], trailing bytes.
#[must_use]
pub fn decode_select(payload: &[u8]) -> Option<CaptureRequest> {
    let (&[version, kind, flags], rest) = payload.split_first_chunk::<3>()?;
    if version != SELECT_VERSION || flags & !0b11 != 0 {
        return None;
    }
    let kind = match kind {
        0 => CaptureKind::Tablet,
        1 => CaptureKind::Device,
        _ => return None,
    };
    let (&[v0, v1, p0, p1, length], serial) = rest.split_first_chunk::<5>()?;
    if serial.len() != usize::from(length) {
        return None;
    }
    let ids =
        (flags & 1 != 0).then(|| (u16::from_le_bytes([v0, v1]), u16::from_le_bytes([p0, p1])));
    if ids.is_none() && (kind == CaptureKind::Device || v0 | v1 | p0 | p1 != 0) {
        return None;
    }
    let serial = match (flags & 0b10 != 0, serial.is_empty()) {
        (false, true) => None,
        (true, false) => Some(
            std::str::from_utf8(serial)
                .ok()
                .filter(|serial| valid_serial(serial))?
                .to_owned(),
        ),
        _ => return None,
    };
    Some(CaptureRequest { kind, ids, serial })
}

/// Reads a current Deck's first frame, which must be [`TAG_SELECT`]. A
/// component calls it once bytes have arrived within [`SELECT_WAIT`];
/// without any, the Deck is an older one.
///
/// # Errors
///
/// A refusal to send the Deck when the frame cannot be read, is another
/// tag, or is malformed.
pub fn read_select(reader: &mut impl Read) -> Result<CaptureRequest, String> {
    match read_frame(reader) {
        Ok((TAG_SELECT, payload)) => {
            decode_select(&payload).ok_or_else(|| "the device request is malformed".to_owned())
        }
        Ok((tag, _)) => Err(format!(
            "expected a device request, not frame tag {tag:#04x}"
        )),
        Err(error) => Err(format!("read the device request: {error}")),
    }
}

/// The facts a component's [`TAG_INFO`] carries, as `key=value` lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentInfo {
    /// The capture backend (`iousbhost`, `winusb`, `emulated`…).
    pub backend: String,
    /// The component captured the device a [`TAG_SELECT`] named.
    pub select: bool,
    /// The component can keep the device across a lost connection
    /// ([`TAG_HOLD`]).
    pub hold: bool,
    /// The captured device's serial number, when it has one.
    pub serial: Option<String>,
    /// The component's own version (`CARGO_PKG_VERSION`), when it reports
    /// one ([`TAG_QUERY`]).
    pub version: Option<String>,
}

impl ComponentInfo {
    /// An older component's info: the backend alone.
    #[must_use]
    pub fn legacy(backend: &str) -> Self {
        Self {
            backend: backend.to_owned(),
            select: false,
            hold: false,
            serial: None,
            version: None,
        }
    }

    /// The payload. An older Deck reads `backend=` alone.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut info = format!("backend={}", self.backend);
        if self.select {
            info.push_str("\nselect=1");
        }
        if self.hold {
            info.push_str("\nhold=1");
        }
        if let Some(serial) = self.serial.as_deref().filter(|serial| valid_serial(serial)) {
            info.push_str("\nserial=");
            info.push_str(serial);
        }
        if let Some(version) = self.version.as_deref().filter(|v| valid_version(v)) {
            info.push_str("\nversion=");
            info.push_str(version);
        }
        let mut info = info.into_bytes();
        info.truncate(MAX_INFO_BYTES);
        info
    }

    /// Reads a payload; unknown keys are skipped, and a value that breaks
    /// its key's rules is left out.
    #[must_use]
    pub fn decode(payload: &[u8]) -> Self {
        let text = std::str::from_utf8(payload).unwrap_or_default();
        let value = |key: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
        };
        Self {
            backend: info_backend(payload).unwrap_or_default(),
            select: value("select") == Some("1"),
            hold: value("hold") == Some("1"),
            serial: value("serial")
                .filter(|serial| valid_serial(serial))
                .map(str::to_owned),
            version: value("version")
                .filter(|version| valid_version(version))
                .map(str::to_owned),
        }
    }
}

/// A version a component may report: 1–[`MAX_VERSION_CHARS`] ASCII
/// letters, digits, `.`, `-` or `+`.
#[must_use]
pub fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= MAX_VERSION_CHARS
        && version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+'))
}

/// A Deck's first frame, as a component reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentOpening {
    /// Capture the device this names ([`TAG_SELECT`]).
    Select(CaptureRequest),
    /// Report the component's info and capture nothing ([`TAG_QUERY`]).
    Query,
}

/// Reads a current Deck's first frame: a device request or a version
/// query. Called where [`read_select`] would be.
///
/// # Errors
///
/// As [`read_select`].
pub fn read_opening(reader: &mut impl Read) -> Result<ComponentOpening, String> {
    match read_frame(reader) {
        Ok((TAG_QUERY, _)) => Ok(ComponentOpening::Query),
        Ok((TAG_SELECT, payload)) => decode_select(&payload)
            .map(ComponentOpening::Select)
            .ok_or_else(|| "the device request is malformed".to_owned()),
        Ok((tag, _)) => Err(format!(
            "expected a device request, not frame tag {tag:#04x}"
        )),
        Err(error) => Err(format!("read the device request: {error}")),
    }
}

/// Reads a component's answer to [`TAG_QUERY`]: its info, or `None` when
/// it answered anything else (an older component refuses the query, or
/// sends a tablet's hello) or nothing readable.
pub fn read_query_answer(reader: &mut impl Read) -> Option<ComponentInfo> {
    match read_frame(reader) {
        Ok((TAG_INFO, payload)) => Some(ComponentInfo::decode(&payload)),
        _ => None,
    }
}

/// How the component that runs compares with the one this Deck ships.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentVersion {
    /// It reports the bundled version.
    Current,
    /// It is newer than the bundled one (another, newer Deck registered
    /// it): left alone, never downgraded.
    Newer {
        /// The version it reported.
        running: String,
    },
    /// It is older, or too old to say (`running` is `None`, or a version
    /// that does not read as one): the system still runs the component
    /// from before an update.
    Outdated {
        /// The version it reported, if any.
        running: Option<String>,
    },
    /// No component this Deck can use answers (nothing listens, or what
    /// is left refuses this user), although the system reports it approved
    /// and turned on. Registered again once, like an older one; still
    /// absent after that, the system does not start it
    /// ([`crate::NativeUsbComponentState::NotStarting`]).
    Absent,
}

/// What a Deck does about the component it found
/// ([`ComponentVersion::restart`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentRestart {
    /// Nothing: it is current or newer.
    Nothing,
    /// Restart it, once for this bundled version: record the attempt first.
    Restart,
    /// It was restarted for this bundled version already and is still
    /// older or absent: say so, and leave it until the computer restarts.
    AlreadyTried,
}

impl ComponentVersion {
    /// Compares a [`TAG_QUERY`] answer with the bundled component's
    /// version by semantic-version precedence; a missing or unreadable
    /// version counts as older.
    #[must_use]
    pub fn check(answer: Option<&ComponentInfo>, bundled: &str) -> Self {
        let running = answer.and_then(|info| info.version.as_deref());
        match running.and_then(|running| compare_versions(running, bundled)) {
            Some(std::cmp::Ordering::Equal) => Self::Current,
            Some(std::cmp::Ordering::Greater) => Self::Newer {
                running: running.unwrap_or_default().to_owned(),
            },
            Some(std::cmp::Ordering::Less) | None => Self::Outdated {
                running: running.map(str::to_owned),
            },
        }
    }

    /// Whether to restart the component, given the bundled version a
    /// restart was last attempted for (persisted by the Deck, so an
    /// attempt that did not take is not repeated on every start).
    #[must_use]
    pub fn restart(&self, attempted_for: Option<&str>, bundled: &str) -> ComponentRestart {
        match self {
            Self::Current | Self::Newer { .. } => ComponentRestart::Nothing,
            Self::Outdated { .. } | Self::Absent if attempted_for == Some(bundled) => {
                ComponentRestart::AlreadyTried
            }
            Self::Outdated { .. } | Self::Absent => ComponentRestart::Restart,
        }
    }

    /// The state Settings › USB forwarding shows for a component the Deck
    /// could not bring up to date: an older or absent one, never a newer
    /// one.
    #[must_use]
    pub fn stuck_state(&self) -> Option<crate::NativeUsbComponentState> {
        match self {
            Self::Outdated { running } => Some(crate::NativeUsbComponentState::Outdated {
                running: running.clone(),
            }),
            Self::Absent => Some(crate::NativeUsbComponentState::NotStarting),
            Self::Current | Self::Newer { .. } => None,
        }
    }
}

/// Semantic-version precedence of `a` against `b` (`MAJOR.MINOR.PATCH`,
/// an optional `-pre-release`, build metadata after `+` ignored); `None`
/// when either does not read as one.
#[must_use]
pub fn compare_versions(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    let (a_core, a_pre) = version_parts(a)?;
    let (b_core, b_pre) = version_parts(b)?;
    Some(a_core.cmp(&b_core).then_with(|| match (a_pre, b_pre) {
        (None, None) => std::cmp::Ordering::Equal,
        // A pre-release precedes its release.
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(a), Some(b)) => compare_pre_release(a, b),
    }))
}

fn version_parts(version: &str) -> Option<([u64; 3], Option<&str>)> {
    let version = version
        .split_once('+')
        .map_or(version, |(version, _)| version);
    let (core, pre) = match version.split_once('-') {
        Some((core, pre)) if !pre.is_empty() => (core, Some(pre)),
        Some(_) => return None,
        None => (version, None),
    };
    let mut numbers = core.split('.').map(|part| {
        (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| part.parse::<u64>().ok())
            .flatten()
    });
    let core = [numbers.next()??, numbers.next()??, numbers.next()??];
    numbers.next().is_none().then_some((core, pre))
}

fn compare_pre_release(a: &str, b: &str) -> std::cmp::Ordering {
    let mut a = a.split('.');
    let mut b = b.split('.');
    loop {
        match (a.next(), b.next()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) => {
                let order = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(x), Ok(y)) => x.cmp(&y),
                    // Numeric identifiers precede alphanumeric ones.
                    (Ok(_), Err(_)) => std::cmp::Ordering::Less,
                    (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
                    (Err(_), Err(_)) => x.cmp(y),
                };
                if order.is_ne() {
                    return order;
                }
            }
        }
    }
}

/// The `backend=<name>` of an info payload, if it names one plainly
/// (1–32 ASCII letters, digits or `-`).
#[must_use]
pub fn info_backend(payload: &[u8]) -> Option<String> {
    std::str::from_utf8(payload)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("backend="))
        .filter(|name| {
            !name.is_empty()
                && name.len() <= 32
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        .map(str::to_owned)
}

/// Encodes a [`TAG_ERROR`] payload, cut to [`MAX_ERROR_BYTES`] on a character
/// boundary.
#[must_use]
pub fn encode_error(message: &str) -> Vec<u8> {
    let mut end = message.len().min(MAX_ERROR_BYTES);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    message.as_bytes()[..end].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello(descriptors: Vec<(u8, Vec<u8>)>) -> ComponentHello {
        ComponentHello {
            vendor_id: 0x056a,
            product_id: 0x0317,
            bcd_device: 0x0100,
            device_class: 0,
            speed: UsbSpeed::Full,
            report_descriptors: descriptors,
        }
    }

    #[test]
    fn a_frame_round_trips_through_blocking_and_buffered_readers() {
        let mut stream = Vec::new();
        write_frame(&mut stream, TAG_SUBMIT, b"payload").expect("write");
        assert_eq!(
            read_frame(&mut stream.as_slice()).expect("read"),
            (TAG_SUBMIT, b"payload".to_vec())
        );
        let mut buffer = stream.clone();
        assert_eq!(whole_frame_tag(&buffer), Some(TAG_SUBMIT));
        assert_eq!(
            take_frame(&mut buffer).expect("valid"),
            Some((TAG_SUBMIT, b"payload".to_vec()))
        );
        assert!(buffer.is_empty());
    }

    #[test]
    fn a_hostile_length_is_refused_before_its_body_arrives() {
        for header in [u32::try_from(MAX_FRAME_BYTES + 1).expect("fits"), u32::MAX] {
            let mut buffer = header.to_le_bytes().to_vec();
            assert!(matches!(
                take_frame(&mut buffer),
                Err(FrameError::Oversized(_))
            ));
            assert!(matches!(
                read_frame(&mut header.to_le_bytes().as_slice()),
                Err(FrameError::Oversized(_))
            ));
            assert_eq!(whole_frame_tag(&buffer), None);
        }
        let mut empty = 0_u32.to_le_bytes().to_vec();
        assert!(matches!(take_frame(&mut empty), Err(FrameError::Empty)));
        assert!(matches!(
            read_frame(&mut 0_u32.to_le_bytes().as_slice()),
            Err(FrameError::Empty)
        ));
        assert!(matches!(
            encode_frame(TAG_COMPLETE, &vec![0; MAX_FRAME_BYTES]),
            Err(FrameError::Oversized(_))
        ));
        assert!(encode_frame(TAG_COMPLETE, &vec![0; MAX_FRAME_BYTES - 1]).is_ok());
    }

    #[test]
    fn split_and_coalesced_delivery_yields_every_frame_once() {
        let mut wire = encode_frame(TAG_COMPLETE, b"one").expect("frame");
        wire.extend(encode_frame(TAG_ERROR, b"two").expect("frame"));
        wire.extend(encode_frame(TAG_COMPLETE, b"").expect("frame"));
        let mut buffer = Vec::new();
        let mut seen = Vec::new();
        for byte in &wire {
            buffer.push(*byte);
            let before = buffer.clone();
            match take_frame(&mut buffer).expect("valid") {
                Some(frame) => seen.push(frame),
                None => assert_eq!(buffer, before, "a partial frame consumes nothing"),
            }
        }
        assert_eq!(
            seen,
            vec![
                (TAG_COMPLETE, b"one".to_vec()),
                (TAG_ERROR, b"two".to_vec()),
                (TAG_COMPLETE, Vec::new()),
            ]
        );
        assert!(buffer.is_empty());
    }

    #[test]
    fn a_hello_round_trips_with_report_descriptors() {
        let sent = hello(vec![
            (0, vec![0x05, 0x0d, 0x09, 0x02, 0xa1, 0x01, 0xc0]),
            (2, vec![0x05, 0x01]),
        ]);
        let encoded = encode_hello(&sent).expect("encodes");
        assert_eq!(encoded.len(), hello_len([7, 2]));
        assert_eq!(decode_hello(&encoded), Some(sent));
    }

    #[test]
    fn an_older_eight_byte_hello_decodes_without_descriptors() {
        let legacy = [0x6a, 0x05, 0x17, 0x03, 0x00, 0x01, 0x00, 0x01];
        assert_eq!(decode_hello(&legacy), Some(hello(Vec::new())));
    }

    #[test]
    fn a_malformed_hello_is_refused_rather_than_guessed() {
        assert_eq!(decode_hello(&[1, 2, 3]), None);
        let mut unknown_speed = encode_hello(&hello(Vec::new())).expect("encodes");
        unknown_speed[7] = 0xff;
        assert_eq!(decode_hello(&unknown_speed), None);
        let mut truncated = encode_hello(&hello(vec![(0, vec![1, 2, 3, 4])])).expect("encodes");
        truncated.pop();
        assert_eq!(decode_hello(&truncated), None);
        let mut trailing = encode_hello(&hello(vec![(0, vec![1])])).expect("encodes");
        trailing.push(9);
        assert_eq!(decode_hello(&trailing), None);
        let mut too_many = encode_hello(&hello(Vec::new())).expect("encodes");
        too_many[8] = u8::try_from(MAX_INTERFACES + 1).expect("fits");
        assert_eq!(decode_hello(&too_many), None);
        let mut too_long = encode_hello(&hello(Vec::new())).expect("encodes");
        too_long[8] = 1;
        too_long.push(0);
        too_long.extend_from_slice(
            &u16::try_from(MAX_HID_REPORT_DESCRIPTOR_BYTES + 1)
                .expect("fits")
                .to_le_bytes(),
        );
        too_long.extend(std::iter::repeat_n(0, MAX_HID_REPORT_DESCRIPTOR_BYTES + 1));
        assert_eq!(decode_hello(&too_long), None);
    }

    #[test]
    fn a_hello_the_deck_would_refuse_is_never_encoded() {
        assert!(encode_hello(&hello(vec![(0, vec![0]); MAX_INTERFACES + 1])).is_err());
        assert!(
            encode_hello(&hello(vec![(
                0,
                vec![0; MAX_HID_REPORT_DESCRIPTOR_BYTES + 1]
            )]))
            .is_err()
        );
    }

    /// The reviewed failure: five individually valid 4 KiB descriptors made a
    /// 20,505-byte hello that the frame refused only after the device had been
    /// seized.
    #[test]
    fn hello_size_is_known_before_any_device_is_seized() {
        assert!(!hello_fits([4000; 5]));
        assert_eq!(hello_len([4000; 5]), 9 + 5 * 4003);
        assert!(hello_fits([4000; 3]));
        let at_bound =
            vec![crate::MAX_CLAIMED_REPORT_DESCRIPTOR_BYTES / MAX_INTERFACES; MAX_INTERFACES];
        assert!(hello_fits(at_bound));
        let three = hello((0..3).map(|i| (i, vec![0_u8; 4000])).collect());
        let encoded = encode_hello(&three).expect("encodes");
        assert_eq!(encoded.len(), hello_len([4000; 3]));
        assert!(encode_frame(TAG_HELLO, &encoded).is_ok());
    }

    #[test]
    fn the_info_frame_names_a_plain_backend_only() {
        assert_eq!(
            info_backend(&encode_info("iousbhost")).as_deref(),
            Some("iousbhost")
        );
        assert_eq!(
            info_backend(b"x=1\nbackend=winusb").as_deref(),
            Some("winusb")
        );
        assert_eq!(info_backend(b"backend="), None);
        assert_eq!(info_backend(b"backend=a b"), None);
        assert_eq!(info_backend(&[0xff, 0xfe]), None);
        assert!(encode_info(&"x".repeat(1000)).len() <= MAX_INFO_BYTES);
    }

    /// A Deck that names nothing is refused unless the operator chose the
    /// old behaviour (#712 R5-09).
    #[test]
    fn a_deck_that_names_no_device_is_refused_unless_the_operator_chose_otherwise() {
        assert_eq!(SilentDeck::default(), SilentDeck::Refused);
        assert_eq!(SilentDeck::Refused.request(), Err(SILENT_DECK_REFUSED));
        assert_eq!(
            SilentDeck::FirstTablet.request(),
            Ok(CaptureRequest::tablet(None, None))
        );
    }

    /// A proof nonce is exactly its size, and its tag is new (#712 R5-09).
    #[test]
    fn a_proof_nonce_round_trips_and_has_its_own_tag() {
        let nonce = [7_u8; PROOF_NONCE_BYTES];
        assert_eq!(decode_prove(&encode_prove(nonce)), Some(nonce));
        assert_eq!(decode_prove(&[7; PROOF_NONCE_BYTES - 1]), None);
        assert_eq!(decode_prove(&[7; PROOF_NONCE_BYTES + 1]), None);
        for tag in [
            TAG_HELLO,
            TAG_SUBMIT,
            TAG_CANCEL,
            TAG_COMPLETE,
            TAG_ERROR,
            TAG_INFO,
            TAG_SELECT,
            TAG_HOLD,
            TAG_HELD,
            TAG_QUERY,
            TAG_OUT_WRITTEN,
        ] {
            assert_ne!(tag, TAG_PROVE);
        }
    }

    #[test]
    fn a_select_round_trips_and_names_only_the_ticked_device() {
        let pad = CaptureRequest::device(0x054c, 0x0ce6, Some("A1:B2".to_owned()));
        assert_eq!(decode_select(&encode_select(&pad)), Some(pad.clone()));
        assert!(pad.names(0x054c, 0x0ce6, Some("A1:B2")));
        assert!(!pad.names(0x054c, 0x0ce6, Some("other")));
        assert!(!pad.names(0x054c, 0x0ce6, None));
        assert!(!pad.names(0x054c, 0x0ce7, Some("A1:B2")));
        let any_pad = CaptureRequest::device(0x054c, 0x0ce6, None);
        assert_eq!(
            decode_select(&encode_select(&any_pad)),
            Some(any_pad.clone())
        );
        assert!(any_pad.names(0x054c, 0x0ce6, Some("whatever")));
        let first_tablet = CaptureRequest::tablet(None, None);
        assert_eq!(
            decode_select(&encode_select(&first_tablet)),
            Some(first_tablet.clone())
        );
        assert!(first_tablet.names(0x056a, 0x0317, None));
        let ticked = CaptureRequest::tablet(Some((0x056a, 0x0317)), None);
        assert!(!ticked.names(0x056a, 0x0318, None));
        assert_eq!(ticked.describe(), "tablet 056a:0317 serial=no");
    }

    #[test]
    fn a_malformed_select_is_refused() {
        let good = encode_select(&CaptureRequest::device(1, 2, Some("S".to_owned())));
        assert!(decode_select(&good).is_some());
        let mut bad_version = good.clone();
        bad_version[0] = 2;
        assert_eq!(decode_select(&bad_version), None);
        let mut bad_kind = good.clone();
        bad_kind[1] = 9;
        assert_eq!(decode_select(&bad_kind), None);
        let mut device_without_ids = good.clone();
        device_without_ids[2] &= !1;
        assert_eq!(decode_select(&device_without_ids), None);
        let mut trailing = good.clone();
        trailing.push(0);
        assert_eq!(decode_select(&trailing), None);
        assert_eq!(decode_select(&good[..good.len() - 1]), None);
        let mut control = good;
        let last = control.len() - 1;
        control[last] = b'\n';
        assert_eq!(decode_select(&control), None);
        // Serial numbers that this boundary would not carry are dropped.
        assert_eq!(
            CaptureRequest::device(1, 2, Some("x".repeat(MAX_SERIAL_CHARS + 1))).serial,
            None
        );
    }

    /// A serial number's length travels in one byte: the longest non-ASCII
    /// serial number that fits round-trips, and one over 255 UTF-8 bytes
    /// is dropped (the request then names its device by the ids) rather
    /// than encoded as a malformed select.
    #[test]
    fn a_serial_number_is_carried_only_when_its_bytes_fit_the_length_byte() {
        let fits = "é".repeat(MAX_SERIAL_CHARS);
        assert_eq!(fits.len(), 252);
        let request = CaptureRequest::device(1, 2, Some(fits.clone()));
        assert_eq!(decode_select(&encode_select(&request)), Some(request));
        let too_long = "€".repeat(MAX_SERIAL_CHARS);
        assert!(too_long.len() > 255);
        assert!(!valid_serial(&too_long));
        let request = CaptureRequest::device(1, 2, Some(too_long));
        assert_eq!(request.serial, None);
        assert_eq!(decode_select(&encode_select(&request)), Some(request));
    }

    #[test]
    fn the_info_frame_carries_select_hold_and_serial_for_a_current_deck() {
        let info = ComponentInfo {
            backend: "iousbhost".to_owned(),
            select: true,
            hold: true,
            serial: Some("ARCEN-1".to_owned()),
            version: Some("0.22.3".to_owned()),
        };
        let encoded = info.encode();
        assert_eq!(ComponentInfo::decode(&encoded), info);
        // An older Deck still finds its backend.
        assert_eq!(info_backend(&encoded).as_deref(), Some("iousbhost"));
        let legacy = ComponentInfo::decode(&encode_info("winusb"));
        assert_eq!(legacy, ComponentInfo::legacy("winusb"));
        assert!(!ComponentInfo::decode(b"backend=x\nselect=yes").select);
    }

    #[test]
    fn a_query_is_answered_with_the_version_and_an_older_answer_is_outdated() {
        // The component reads the query as its own opening, beside a select.
        let query = encode_frame(TAG_QUERY, &[]).expect("frame");
        assert_eq!(read_opening(&mut &query[..]), Ok(ComponentOpening::Query));
        let request = CaptureRequest::device(1, 2, None);
        let select = encode_frame(TAG_SELECT, &encode_select(&request)).expect("frame");
        assert_eq!(
            read_opening(&mut &select[..]),
            Ok(ComponentOpening::Select(request))
        );
        // An older component reads the query as a malformed request.
        assert!(read_select(&mut &query[..]).is_err());

        let answer = |info: &ComponentInfo| {
            let frame = encode_frame(TAG_INFO, &info.encode()).expect("frame");
            read_query_answer(&mut &frame[..])
        };
        let current = ComponentInfo {
            version: Some("0.22.3".to_owned()),
            ..ComponentInfo::legacy("iousbhost")
        };
        assert_eq!(
            ComponentVersion::check(answer(&current).as_ref(), "0.22.3"),
            ComponentVersion::Current
        );
        let older = ComponentInfo {
            version: Some("0.22.2".to_owned()),
            ..current.clone()
        };
        let outdated = ComponentVersion::check(answer(&older).as_ref(), "0.22.3");
        assert_eq!(
            outdated,
            ComponentVersion::Outdated {
                running: Some("0.22.2".to_owned())
            }
        );
        // A component from before the query refuses it, or captures a
        // tablet and says hello: no version, so outdated.
        for older in [
            encode_frame(TAG_ERROR, &encode_error("expected a device request")).expect("frame"),
            encode_frame(TAG_HELLO, &[0; 4]).expect("frame"),
            Vec::new(),
        ] {
            let answer = read_query_answer(&mut &older[..]);
            assert_eq!(answer, None);
            assert_eq!(
                ComponentVersion::check(answer.as_ref(), "0.22.3"),
                ComponentVersion::Outdated { running: None }
            );
        }
        // A version that breaks the rules is not carried.
        assert!(!valid_version("0.22.3\nselect=1"));
        assert!(!valid_version(&"1".repeat(MAX_VERSION_CHARS + 1)));
        assert_eq!(
            ComponentInfo::decode(b"backend=x\nversion=0 22").version,
            None
        );
    }

    #[test]
    fn versions_compare_by_semantic_version_precedence() {
        use std::cmp::Ordering::{Equal, Greater, Less};
        for (a, b, order) in [
            ("0.22.2", "0.22.3", Less),
            ("0.22.10", "0.22.9", Greater),
            ("0.23.0", "0.22.99", Greater),
            ("1.0.0", "0.99.99", Greater),
            ("0.22.3", "0.22.3", Equal),
            ("0.22.3+build7", "0.22.3", Equal),
            ("0.22.3-rc.1", "0.22.3", Less),
            ("0.22.3-rc.2", "0.22.3-rc.10", Less),
            ("0.22.3-rc.1", "0.22.3-rc", Greater),
            ("0.22.3-1", "0.22.3-alpha", Less),
        ] {
            assert_eq!(compare_versions(a, b), Some(order), "{a} vs {b}");
            assert_eq!(compare_versions(b, a), Some(order.reverse()), "{b} vs {a}");
        }
        for unreadable in [
            "", "0.22", "0.22.3.1", "v0.22.3", "0.22.x", "0.22.3-", "0..3",
        ] {
            assert_eq!(compare_versions(unreadable, "0.22.3"), None, "{unreadable}");
        }
    }

    #[test]
    fn only_an_older_or_unknown_component_is_restarted_and_once_per_bundled_version() {
        let info = |version: Option<&str>| ComponentInfo {
            version: version.map(str::to_owned),
            ..ComponentInfo::legacy("iousbhost")
        };
        let check = |version: Option<&str>| ComponentVersion::check(Some(&info(version)), "0.22.3");
        // A newer component (another Deck's) is never downgraded.
        let newer = check(Some("0.22.4"));
        assert_eq!(
            newer,
            ComponentVersion::Newer {
                running: "0.22.4".to_owned()
            }
        );
        assert_eq!(newer.restart(None, "0.22.3"), ComponentRestart::Nothing);
        assert_eq!(newer.stuck_state(), None, "no restart line for a newer one");
        assert_eq!(
            check(Some("0.22.3")).restart(None, "0.22.3"),
            ComponentRestart::Nothing
        );
        // An older, unreadable or silent one is restarted once per
        // bundled version.
        for older in [
            check(Some("0.22.2")),
            check(Some("0.22.3-rc.1")),
            check(Some("garbage")),
            check(None),
            ComponentVersion::check(None, "0.22.3"),
        ] {
            assert!(
                matches!(older, ComponentVersion::Outdated { .. }),
                "{older:?}"
            );
            assert_eq!(older.restart(None, "0.22.3"), ComponentRestart::Restart);
            assert_eq!(
                older.restart(Some("0.22.2"), "0.22.3"),
                ComponentRestart::Restart,
                "an attempt for an earlier update does not count"
            );
            assert_eq!(
                older.restart(Some("0.22.3"), "0.22.3"),
                ComponentRestart::AlreadyTried
            );
            assert!(older.stuck_state().is_some());
        }
    }

    #[test]
    fn an_absent_component_is_registered_again_once_then_reported_not_starting() {
        let absent = ComponentVersion::Absent;
        assert_eq!(absent.restart(None, "0.22.3"), ComponentRestart::Restart);
        assert_eq!(
            absent.restart(Some("0.22.2"), "0.22.3"),
            ComponentRestart::Restart
        );
        assert_eq!(
            absent.restart(Some("0.22.3"), "0.22.3"),
            ComponentRestart::AlreadyTried
        );
        let state = absent.stuck_state().expect("an absent component is stuck");
        assert_eq!(state, crate::NativeUsbComponentState::NotStarting);
        assert!(!state.is_running());
        let line = state.guidance(crate::DeckPlatform::MacOs);
        assert!(line.contains("sfltool resetbtm") && line.contains("Login Items"));
    }

    #[test]
    fn an_error_is_cut_on_a_character_boundary() {
        let long = "ø".repeat(MAX_ERROR_BYTES);
        let encoded = encode_error(&long);
        assert!(encoded.len() <= MAX_ERROR_BYTES);
        assert!(std::str::from_utf8(&encoded).is_ok());
        assert_eq!(encode_error("short"), b"short");
    }

    #[test]
    fn speed_codes_round_trip() {
        for speed in [UsbSpeed::Low, UsbSpeed::Full, UsbSpeed::High] {
            assert_eq!(speed_from_code(speed_code(speed)), Some(speed));
        }
        assert_eq!(speed_from_code(3), None);
    }
}
