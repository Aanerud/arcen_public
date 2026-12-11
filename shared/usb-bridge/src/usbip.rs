// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The USB/IP wire protocol, as spoken between a USB/IP client (the in-tree
//! `vhci-hcd` virtual host controller, or a TCP client such as Windows'
//! usbip-win2) and the server that plays the device.
//!
//! Written from the public protocol description (the kernel's
//! `Documentation/usb/usbip_protocol.rst`): every PDU starts with a 48-byte
//! big-endian header whose first 20 bytes (`command`, `seqnum`, `devid`,
//! `direction`, `ep`) are common. `CMD_SUBMIT` carries the OUT payload after
//! the header; `RET_SUBMIT` carries the IN payload after its header. A TCP
//! client first runs the op phase ([`crate::UsbipOpEndpoint`]); `vhci-hcd`
//! attached through sysfs starts here.
//!
//! The codec is pure and bounded: a header that claims more than
//! [`MAX_ISO_PACKETS`] packets or a payload over [`crate::MAX_TRANSFER_BYTES`],
//! an unknown command or an out-of-range endpoint is refused before any
//! payload is read. A well-formed submit the bridge does not carry (an
//! isochronous transfer, a transfer flag it cannot honour) is
//! [`UsbipCommand::Refused`]: it gets its own error `RET_SUBMIT` and the
//! connection stays up. An isochronous IN carries no payload, so it is refused
//! that way at any length; an isochronous OUT whose payload exceeds the bound
//! ends the connection. A hub port reset is [`UsbipCommand::PortReset`],
//! answered by the server and never sent to the device. [`UsbipServerState`] holds the per-connection bookkeeping a server
//! needs to answer the client exactly once per URB (duplicate sequence
//! numbers are refused; an unlink of an URB already answered is acknowledged
//! with status 0, and nothing is ever answered after its unlink), and
//! [`VhciStatus`] parses the controller's sysfs `status` table to choose a
//! free port.
//!
//! Status codes on the wire are Linux errno values, because the protocol is
//! defined with Linux's URB status codes (`Documentation/driver-api/usb/error-codes.rst`).
//! [`linux_urb_status`] and [`linux_errno`] give every Pier the same numbers,
//! whatever its own C library calls them.

use crate::{
    MAX_IN_FLIGHT_URBS, MAX_TRANSFER_BYTES, SetupPacket, TransferDirection, TransferKind, UrbStatus,
};
use std::collections::BTreeMap;
use std::fmt::{Display, Formatter};

/// Linux errno values, as USB/IP carries them.
///
/// The numbers are Linux's (`include/uapi/asm-generic/errno-base.h` and
/// `errno.h`). Another OS's C library numbers some of them differently (the
/// Windows CRT has `ECONNRESET` 108 and `ETIMEDOUT` 138), so a Pier never
/// takes them from its own `libc`.
pub mod linux_errno {
    /// I/O error.
    pub const EIO: i32 = 5;
    /// No such device.
    pub const ENODEV: i32 = 19;
    /// Invalid argument; usbcore's code for a transfer type it does not
    /// support.
    pub const EINVAL: i32 = 22;
    /// Broken pipe: the endpoint stalled.
    pub const EPIPE: i32 = 32;
    /// Protocol error.
    pub const EPROTO: i32 = 71;
    /// Value too large: the device sent more than the buffer holds.
    pub const EOVERFLOW: i32 = 75;
    /// Connection reset: the URB was unlinked.
    pub const ECONNRESET: i32 = 104;
    /// Timed out.
    pub const ETIMEDOUT: i32 = 110;
    /// Remote I/O error: a short IN transfer under `URB_SHORT_NOT_OK`.
    pub const EREMOTEIO: i32 = 121;
}

/// The URB status a Linux host USB core (and so the USB/IP wire) expects for
/// `status`: 0 or a negative [`linux_errno`] value.
#[must_use]
pub const fn linux_urb_status(status: UrbStatus) -> i32 {
    match status {
        UrbStatus::Success => 0,
        UrbStatus::Cancelled => -linux_errno::ECONNRESET,
        UrbStatus::TimedOut => -linux_errno::ETIMEDOUT,
        UrbStatus::Stall => -linux_errno::EPIPE,
        UrbStatus::Disconnected => -linux_errno::ENODEV,
        UrbStatus::Protocol => -linux_errno::EPROTO,
        UrbStatus::Io | UrbStatus::Undelivered => -linux_errno::EIO,
    }
}

/// Bytes in every USB/IP URB header.
pub const USBIP_HEADER_BYTES: usize = 48;

const CMD_SUBMIT: u32 = 0x0000_0001;
const CMD_UNLINK: u32 = 0x0000_0002;
const RET_SUBMIT: u32 = 0x0000_0003;
const RET_UNLINK: u32 = 0x0000_0004;
const DIRECTION_OUT: u32 = 0;
const DIRECTION_IN: u32 = 1;
/// Linux sends 0 for a non-isochronous transfer; the protocol description
/// says `0xffffffff`. Both mean "not isochronous".
const NON_ISO_PACKETS: [u32; 2] = [0, u32::MAX];
const MAX_ENDPOINT_NUMBER: u32 = 15;

/// Bound on the packets of one isochronous `CMD_SUBMIT`. Such a submit is
/// refused, but its payload and packet descriptors must still be read off the
/// stream; a header that claims more ends the connection instead. 1,024
/// descriptors are 16 KiB, the order of [`crate::MAX_TRANSFER_BYTES`].
pub const MAX_ISO_PACKETS: u32 = 1_024;
/// Bytes of one `usbip_iso_packet_descriptor`: `offset`, `length`,
/// `actual_length` and `status`, four big-endian 32-bit words.
pub const USBIP_ISO_DESCRIPTOR_BYTES: usize = 16;

/// The `transfer_flags` of a `CMD_SUBMIT`, with the values of the kernel's
/// `include/uapi/linux/usbip.h` (`USBIP_URB_*`), which
/// `usbip_protocol.rst` names as their definition.
///
/// Every defined bit has an explicit meaning for the bridge:
///
/// | Flag | What the server does |
/// | --- | --- |
/// | `SHORT_NOT_OK` | IN: honoured, a short successful reply becomes `-EREMOTEIO` with its data. OUT: no meaning, the flag governs reads |
/// | `ZERO_PACKET` | Interrupt OUT with data: refused (`-EINVAL`), the bridge cannot append the zero-length packet. Elsewhere: no meaning |
/// | `ISO_ASAP` | Isochronous: the URB is refused anyway. Otherwise: no meaning |
/// | `DIR_IN` | Must agree with the `direction` field, which is authoritative; usbip-win2 leaves it clear on IN, Linux sets it |
/// | `NO_INTERRUPT` | A completion-timing hint for the client's own controller: no effect here |
/// | `NO_TRANSFER_DMA_MAP`, `FREE_BUFFER`, `DMA_MAP_*`, `MAP_LOCAL`, `SETUP_MAP_*`, `DMA_SG_COMBINED`, `ALIGNED_TEMP_BUFFER` | The client's own buffer management: no effect here |
///
/// Any other bit refuses the URB (`-EINVAL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UsbipTransferFlags(u32);

impl UsbipTransferFlags {
    /// `USBIP_URB_SHORT_NOT_OK`: a short IN transfer is an error.
    pub const SHORT_NOT_OK: u32 = 0x0000_0001;
    /// `USBIP_URB_ISO_ASAP`: schedule an isochronous URB at once.
    pub const ISO_ASAP: u32 = 0x0000_0002;
    /// `USBIP_URB_NO_TRANSFER_DMA_MAP`.
    pub const NO_TRANSFER_DMA_MAP: u32 = 0x0000_0004;
    /// `USBIP_URB_ZERO_PACKET`: end an OUT transfer with a zero-length packet.
    pub const ZERO_PACKET: u32 = 0x0000_0040;
    /// `USBIP_URB_NO_INTERRUPT`.
    pub const NO_INTERRUPT: u32 = 0x0000_0080;
    /// `USBIP_URB_FREE_BUFFER`.
    pub const FREE_BUFFER: u32 = 0x0000_0100;
    /// `USBIP_URB_DIR_IN`.
    pub const DIR_IN: u32 = 0x0000_0200;
    /// `USBIP_URB_DMA_MAP_SINGLE` through `USBIP_URB_ALIGNED_TEMP_BUFFER`
    /// (`0x0001_0000`–`0x0080_0000`): DMA mapping state of the client's URB.
    pub const CLIENT_DMA_STATE: u32 = 0x00FF_0000;
    /// Bits that only describe the client's own buffers and completion.
    const CLIENT_LOCAL: u32 =
        Self::NO_TRANSFER_DMA_MAP | Self::NO_INTERRUPT | Self::FREE_BUFFER | Self::CLIENT_DMA_STATE;
    /// Every bit the protocol defines.
    pub const DEFINED: u32 =
        Self::SHORT_NOT_OK | Self::ISO_ASAP | Self::ZERO_PACKET | Self::DIR_IN | Self::CLIENT_LOCAL;

    /// Wraps raw `transfer_flags`.
    #[must_use]
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    /// The raw value.
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Whether every bit of `flag` is set.
    #[must_use]
    pub const fn contains(self, flag: u32) -> bool {
        self.0 & flag == flag
    }

    /// Why a non-isochronous submit with these flags cannot be carried, if it
    /// cannot.
    const fn refusal(
        self,
        direction: TransferDirection,
        control: bool,
        length: usize,
    ) -> Option<UsbipSubmitRefusal> {
        if self.0 & !Self::DEFINED != 0 {
            return Some(UsbipSubmitRefusal::UnknownTransferFlags(
                self.0 & !Self::DEFINED,
            ));
        }
        if self.contains(Self::DIR_IN) && matches!(direction, TransferDirection::Out) {
            return Some(UsbipSubmitRefusal::DirectionFlagMismatch);
        }
        if self.contains(Self::ZERO_PACKET)
            && matches!(direction, TransferDirection::Out)
            && !control
            && length > 0
        {
            return Some(UsbipSubmitRefusal::ZeroPacket);
        }
        None
    }
}

/// Why the server answers a well-formed `CMD_SUBMIT` with an error itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbipSubmitRefusal {
    /// An isochronous transfer (an audio or video function); the bridge
    /// carries control and interrupt transfers only.
    Isochronous {
        /// `number_of_packets` of the submit.
        packets: u32,
    },
    /// `transfer_flags` bits the protocol does not define.
    UnknownTransferFlags(u32),
    /// `URB_DIR_IN` on an OUT transfer.
    DirectionFlagMismatch,
    /// `URB_ZERO_PACKET` on an interrupt OUT with data: the bridge relays a
    /// transfer, not its packets, and cannot add the zero-length packet.
    ZeroPacket,
    /// A hub port reset with a data stage or an IN direction.
    MalformedPortReset,
}

impl UsbipSubmitRefusal {
    /// The `RET_SUBMIT` status: `-EINVAL`, usbcore's code for an invalid or
    /// unsupported transfer type and "various other cases"
    /// (`Documentation/driver-api/usb/error-codes.rst`).
    #[must_use]
    pub const fn status(self) -> i32 {
        -linux_errno::EINVAL
    }
}

impl Display for UsbipSubmitRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Isochronous { packets } => write!(
                formatter,
                "isochronous USB/IP transfer ({packets} packets) is not bridged"
            ),
            Self::UnknownTransferFlags(bits) => {
                write!(formatter, "undefined USB/IP transfer flags {bits:#x}")
            }
            Self::DirectionFlagMismatch => {
                formatter.write_str("USB/IP transfer flags say IN on an OUT transfer")
            }
            Self::ZeroPacket => {
                formatter.write_str("a zero-length packet after an interrupt OUT is not bridged")
            }
            Self::MalformedPortReset => formatter.write_str("malformed USB/IP port reset"),
        }
    }
}

/// Why a USB/IP header or exchange was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbipError {
    /// The command code is not `CMD_SUBMIT` or `CMD_UNLINK`.
    UnknownCommand(u32),
    /// The direction field is neither 0 (OUT) nor 1 (IN).
    InvalidDirection(u32),
    /// The endpoint number exceeds 15.
    InvalidEndpoint(u32),
    /// The transfer length exceeds [`crate::MAX_TRANSFER_BYTES`] or is negative.
    TransferTooLarge(u32),
    /// An isochronous transfer claims more than [`MAX_ISO_PACKETS`] packets.
    TooManyIsoPackets(u32),
    /// The client reused a sequence number that is still in flight.
    DuplicateSeqnum(u32),
    /// More URBs are in flight than [`crate::MAX_IN_FLIGHT_URBS`].
    TooManyInFlight,
    /// A reply payload exceeds the transfer length the client asked for.
    ReplyTooLong { requested: usize, actual: usize },
    /// The bytes read after a refused submit are not the ones it announced.
    TrailingLength { expected: usize, actual: usize },
}

impl Display for UsbipError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownCommand(code) => write!(formatter, "unknown USB/IP command {code:#x}"),
            Self::InvalidDirection(value) => write!(formatter, "invalid USB/IP direction {value}"),
            Self::InvalidEndpoint(value) => write!(formatter, "invalid USB/IP endpoint {value}"),
            Self::TransferTooLarge(length) => {
                write!(
                    formatter,
                    "USB/IP transfer of {length} bytes exceeds the bound"
                )
            }
            Self::TooManyIsoPackets(packets) => write!(
                formatter,
                "isochronous USB/IP transfer of {packets} packets exceeds the bound"
            ),
            Self::DuplicateSeqnum(seqnum) => {
                write!(
                    formatter,
                    "USB/IP sequence number {seqnum} reused while in flight"
                )
            }
            Self::TooManyInFlight => formatter.write_str("too many USB/IP URBs in flight"),
            Self::ReplyTooLong { requested, actual } => write!(
                formatter,
                "USB/IP reply of {actual} bytes exceeds the requested {requested}"
            ),
            Self::TrailingLength { expected, actual } => write!(
                formatter,
                "refused USB/IP submit announced {expected} trailing bytes, got {actual}"
            ),
        }
    }
}

impl std::error::Error for UsbipError {}

/// One decoded `CMD_SUBMIT` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbipSubmit {
    /// The kernel's sequence number; the reply carries it back.
    pub seqnum: u32,
    /// Endpoint address with the direction bit (0x80 for IN).
    pub endpoint_address: u8,
    /// Transfer direction.
    pub direction: TransferDirection,
    /// `transfer_buffer_length`, bounded by [`crate::MAX_TRANSFER_BYTES`].
    pub length: usize,
    /// The URB interval as the client reported it.
    pub interval: i32,
    /// The setup packet (meaningful on endpoint 0 only).
    pub setup: SetupPacket,
    /// `transfer_flags`, already checked: every bit set is one the server
    /// honours or that has no effect on it.
    pub transfer_flags: UsbipTransferFlags,
}

impl UsbipSubmit {
    /// Bytes of OUT payload that follow this header on the stream.
    #[must_use]
    pub const fn out_payload_len(&self) -> usize {
        match self.direction {
            TransferDirection::Out => self.length,
            TransferDirection::In => 0,
        }
    }

    /// USB/IP carries no transfer type: endpoint 0 is the control pipe, and
    /// every other endpoint of a bridged device is an interrupt pipe (the
    /// guard and the Deck's exporter refuse anything else; an isochronous
    /// submit is [`UsbipCommand::Refused`] before it gets here).
    #[must_use]
    pub const fn transfer_kind(&self) -> TransferKind {
        if matches!(self.endpoint_address, 0x00 | 0x80) {
            TransferKind::Control
        } else {
            TransferKind::Interrupt
        }
    }
}

/// One decoded command from the USB/IP client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbipCommand {
    /// `CMD_SUBMIT`: a new URB for the device.
    Submit(UsbipSubmit),
    /// `CMD_SUBMIT` the server answers with an error itself: read
    /// [`UsbipRefusedSubmit::trailing_bytes`] off the stream, then send
    /// [`UsbipServerState::refuse`]'s reply. The connection stays up.
    Refused(UsbipRefusedSubmit),
    /// `CMD_SUBMIT` of `SET_FEATURE(PORT_RESET)` to the device's hub port
    /// (`bmRequestType` 0x23). A USB/IP client sends it to reset the remote
    /// device; it is addressed to a hub, so the device itself would stall it.
    /// Send [`UsbipServerState::answer_port_reset`]'s reply. The client
    /// re-enumerates afterwards, and the standard requests it sends then are
    /// answered as usual (`SET_CONFIGURATION` locally).
    PortReset {
        /// Sequence number of the submit; the reply carries it.
        seqnum: u32,
    },
    /// `CMD_UNLINK`: cancel the URB with `target`.
    Unlink {
        /// Sequence number of this unlink request; the reply carries it.
        seqnum: u32,
        /// Sequence number of the URB to cancel.
        target: u32,
    },
}

/// A `CMD_SUBMIT` the server refuses on its own, and what follows it on the
/// stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbipRefusedSubmit {
    /// Sequence number of the submit; the reply carries it.
    pub seqnum: u32,
    /// Why it is refused.
    pub reason: UsbipSubmitRefusal,
    out_payload: usize,
    iso_packets: u32,
}

impl UsbipRefusedSubmit {
    /// Bytes that follow the header on the stream: the OUT payload, then one
    /// [`USBIP_ISO_DESCRIPTOR_BYTES`] descriptor per isochronous packet.
    #[must_use]
    pub const fn trailing_bytes(&self) -> usize {
        self.out_payload + self.iso_packets as usize * USBIP_ISO_DESCRIPTOR_BYTES
    }
}

/// `bmRequestType` of a class request to a hub port (`USB_RT_PORT`).
const REQUEST_TYPE_PORT: u8 = 0x23;
const REQUEST_SET_FEATURE: u8 = 0x03;
const PORT_FEATURE_RESET: u16 = 4;

fn be_u32(header: &[u8; USBIP_HEADER_BYTES], offset: usize) -> u32 {
    u32::from_be_bytes([
        header[offset],
        header[offset + 1],
        header[offset + 2],
        header[offset + 3],
    ])
}

fn put_be(out: &mut [u8; USBIP_HEADER_BYTES], offset: usize, value: u32) {
    out[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

/// Decodes one command header from the USB/IP client.
///
/// # Errors
///
/// [`UsbipError`] for an unknown command, an invalid direction or endpoint,
/// an oversized transfer or an isochronous transfer over
/// [`MAX_ISO_PACKETS`]: the stream cannot be trusted past such a header.
///
/// An isochronous IN is refused per URB at any `transfer_buffer_length`: no
/// payload follows it, only its packet descriptors. An isochronous OUT is
/// refused per URB up to [`crate::MAX_TRANSFER_BYTES`] of payload; a larger
/// one is [`UsbipError::TransferTooLarge`] like any other transfer, because
/// the server never reads an unbounded payload off the stream.
pub fn decode_command(header: &[u8; USBIP_HEADER_BYTES]) -> Result<UsbipCommand, UsbipError> {
    let command = be_u32(header, 0);
    let seqnum = be_u32(header, 4);
    match command {
        CMD_SUBMIT => {
            let direction = match be_u32(header, 12) {
                DIRECTION_OUT => TransferDirection::Out,
                DIRECTION_IN => TransferDirection::In,
                other => return Err(UsbipError::InvalidDirection(other)),
            };
            let endpoint = be_u32(header, 16);
            if endpoint > MAX_ENDPOINT_NUMBER {
                return Err(UsbipError::InvalidEndpoint(endpoint));
            }
            let packets = be_u32(header, 32);
            let isochronous = !NON_ISO_PACKETS.contains(&packets);
            if isochronous && packets > MAX_ISO_PACKETS {
                return Err(UsbipError::TooManyIsoPackets(packets));
            }
            let refused = |reason, out_payload, iso_packets| {
                UsbipCommand::Refused(UsbipRefusedSubmit {
                    seqnum,
                    reason,
                    out_payload,
                    iso_packets,
                })
            };
            let iso_refusal = UsbipSubmitRefusal::Isochronous { packets };
            if isochronous && direction == TransferDirection::In {
                return Ok(refused(iso_refusal, 0, packets));
            }
            let raw_length = be_u32(header, 24);
            let length = usize::try_from(raw_length)
                .ok()
                .filter(|length| *length <= MAX_TRANSFER_BYTES)
                .ok_or(UsbipError::TransferTooLarge(raw_length))?;
            let out_payload = match direction {
                TransferDirection::Out => length,
                TransferDirection::In => 0,
            };
            if isochronous {
                return Ok(refused(iso_refusal, out_payload, packets));
            }
            let control = endpoint == 0;
            let transfer_flags = UsbipTransferFlags::from_bits(be_u32(header, 20));
            if let Some(reason) = transfer_flags.refusal(direction, control, length) {
                return Ok(refused(reason, out_payload, 0));
            }
            #[allow(
                clippy::cast_possible_wrap,
                reason = "the field is a signed 32-bit integer"
            )]
            let interval = be_u32(header, 36) as i32;
            let setup = SetupPacket {
                request_type: header[40],
                request: header[41],
                value: u16::from_le_bytes([header[42], header[43]]),
                index: u16::from_le_bytes([header[44], header[45]]),
                length: u16::from_le_bytes([header[46], header[47]]),
            };
            if control
                && setup.request_type == REQUEST_TYPE_PORT
                && setup.request == REQUEST_SET_FEATURE
                && setup.value == PORT_FEATURE_RESET
            {
                if length != 0 || setup.length != 0 || direction == TransferDirection::In {
                    return Ok(refused(
                        UsbipSubmitRefusal::MalformedPortReset,
                        out_payload,
                        0,
                    ));
                }
                return Ok(UsbipCommand::PortReset { seqnum });
            }
            #[allow(clippy::cast_possible_truncation, reason = "bounded to 15 above")]
            let number = endpoint as u8;
            let endpoint_address = match direction {
                TransferDirection::In => number | 0x80,
                TransferDirection::Out => number,
            };
            Ok(UsbipCommand::Submit(UsbipSubmit {
                seqnum,
                endpoint_address,
                direction,
                length,
                interval,
                setup,
                transfer_flags,
            }))
        }
        CMD_UNLINK => Ok(UsbipCommand::Unlink {
            seqnum,
            target: be_u32(header, 20),
        }),
        other => Err(UsbipError::UnknownCommand(other)),
    }
}

/// Encodes a `RET_SUBMIT` header followed by the IN payload (empty for OUT).
///
/// `status` is 0 or a negative Linux errno.
///
/// # Errors
///
/// [`UsbipError::TransferTooLarge`] when `data` exceeds the bound.
pub fn encode_ret_submit(seqnum: u32, status: i32, data: &[u8]) -> Result<Vec<u8>, UsbipError> {
    encode_ret_submit_with_actual(seqnum, status, data.len(), data)
}

fn encode_ret_submit_with_actual(
    seqnum: u32,
    status: i32,
    actual: usize,
    data: &[u8],
) -> Result<Vec<u8>, UsbipError> {
    let actual = u32::try_from(actual)
        .ok()
        .filter(|_| actual <= MAX_TRANSFER_BYTES && data.len() <= MAX_TRANSFER_BYTES)
        .ok_or(UsbipError::TransferTooLarge(u32::MAX))?;
    let mut header = [0_u8; USBIP_HEADER_BYTES];
    put_be(&mut header, 0, RET_SUBMIT);
    put_be(&mut header, 4, seqnum);
    #[allow(clippy::cast_sign_loss, reason = "two's-complement wire encoding")]
    put_be(&mut header, 20, status as u32);
    put_be(&mut header, 24, actual);
    let mut pdu = Vec::with_capacity(USBIP_HEADER_BYTES + data.len());
    pdu.extend_from_slice(&header);
    pdu.extend_from_slice(data);
    Ok(pdu)
}

/// Encodes a `RET_UNLINK` header. `status` is `-ECONNRESET` when the URB was
/// cancelled, or 0 when it had already completed.
#[must_use]
pub fn encode_ret_unlink(seqnum: u32, status: i32) -> [u8; USBIP_HEADER_BYTES] {
    let mut header = [0_u8; USBIP_HEADER_BYTES];
    put_be(&mut header, 0, RET_UNLINK);
    put_be(&mut header, 4, seqnum);
    #[allow(clippy::cast_sign_loss, reason = "two's-complement wire encoding")]
    put_be(&mut header, 20, status as u32);
    header
}

/// What a server must do with a decoded `CMD_UNLINK`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnlinkAction {
    /// The URB is still in flight: cancel it, answer `RET_UNLINK` with
    /// `-ECONNRESET`, and never answer its `RET_SUBMIT`.
    Cancel,
    /// The URB was already answered (or never existed): answer `RET_UNLINK`
    /// with status 0 and do nothing else.
    AlreadyDone,
}

/// Per-connection URB bookkeeping for a USB/IP server.
///
/// Guarantees that each submitted sequence number is answered at most once,
/// that nothing is answered for an URB after its unlink (a client treats a
/// `RET_SUBMIT` for an unknown sequence number as a connection error), and
/// that no reply carries more bytes than the client's buffer holds. A fresh
/// state starts every URB phase: on `vhci-hcd` at attach, on a TCP connection
/// when [`crate::UsbipOpEndpoint`] imports the device.
#[derive(Debug, Default)]
pub struct UsbipServerState {
    in_flight: BTreeMap<u32, InFlight>,
}

#[derive(Debug, Clone, Copy)]
struct InFlight {
    direction: TransferDirection,
    requested: usize,
    short_not_ok: bool,
}

impl UsbipServerState {
    /// Records a new URB.
    ///
    /// # Errors
    ///
    /// A reused sequence number, or more than [`crate::MAX_IN_FLIGHT_URBS`].
    pub fn submit(&mut self, submit: &UsbipSubmit) -> Result<(), UsbipError> {
        self.check_fresh(submit.seqnum)?;
        if self.in_flight.len() >= MAX_IN_FLIGHT_URBS {
            return Err(UsbipError::TooManyInFlight);
        }
        self.in_flight.insert(
            submit.seqnum,
            InFlight {
                direction: submit.direction,
                requested: submit.length,
                short_not_ok: submit
                    .transfer_flags
                    .contains(UsbipTransferFlags::SHORT_NOT_OK),
            },
        );
        Ok(())
    }

    /// Encodes the one `RET_SUBMIT` for `seqnum`, or `None` when the URB is
    /// no longer in flight (it was unlinked, or already answered) and must
    /// not be answered at all.
    ///
    /// For an IN transfer `data` is the payload and its length the actual
    /// length; for an OUT transfer `out_actual` bytes were consumed and no
    /// payload follows. A successful IN shorter than requested under
    /// `URB_SHORT_NOT_OK` is answered `-EREMOTEIO` with its data, as a Linux
    /// host controller completes it.
    ///
    /// # Errors
    ///
    /// [`UsbipError::ReplyTooLong`] when the reply exceeds the requested
    /// length; the URB stays in flight so the caller can fail it instead.
    pub fn reply(
        &mut self,
        seqnum: u32,
        status: i32,
        out_actual: usize,
        data: &[u8],
    ) -> Result<Option<Vec<u8>>, UsbipError> {
        let Some(&urb) = self.in_flight.get(&seqnum) else {
            return Ok(None);
        };
        let (actual, payload) = match urb.direction {
            TransferDirection::In => (data.len(), data),
            TransferDirection::Out => (out_actual, &[][..]),
        };
        if actual > urb.requested {
            return Err(UsbipError::ReplyTooLong {
                requested: urb.requested,
                actual,
            });
        }
        let short = urb.direction == TransferDirection::In && actual < urb.requested;
        let status = if status == 0 && short && urb.short_not_ok {
            -linux_errno::EREMOTEIO
        } else {
            status
        };
        let pdu = encode_ret_submit_with_actual(seqnum, status, actual, payload)?;
        self.in_flight.remove(&seqnum);
        Ok(Some(pdu))
    }

    /// Encodes the error `RET_SUBMIT` for a refused submit, given the
    /// `trailing` bytes read after its header. The URB is answered at once
    /// and never enters the in-flight table, so a later unlink of it is
    /// [`UnlinkAction::AlreadyDone`].
    ///
    /// An isochronous refusal echoes `number_of_packets` and every packet's
    /// `offset` and `length`, each with `actual_length` 0 and the refusal's
    /// status, so the client finds the descriptors it expects.
    ///
    /// # Errors
    ///
    /// [`UsbipError::TrailingLength`] when `trailing` is not the announced
    /// length, or [`UsbipError::DuplicateSeqnum`] when the sequence number is
    /// still in flight.
    pub fn refuse(
        &mut self,
        refused: &UsbipRefusedSubmit,
        trailing: &[u8],
    ) -> Result<Vec<u8>, UsbipError> {
        if trailing.len() != refused.trailing_bytes() {
            return Err(UsbipError::TrailingLength {
                expected: refused.trailing_bytes(),
                actual: trailing.len(),
            });
        }
        self.check_fresh(refused.seqnum)?;
        let status = refused.reason.status();
        let mut pdu = encode_ret_submit_with_actual(refused.seqnum, status, 0, &[])?;
        if refused.iso_packets > 0 {
            pdu[32..36].copy_from_slice(&refused.iso_packets.to_be_bytes());
            pdu[36..40].copy_from_slice(&refused.iso_packets.to_be_bytes());
            #[allow(clippy::cast_sign_loss, reason = "two's-complement wire encoding")]
            let status = (status as u32).to_be_bytes();
            for descriptor in
                trailing[refused.out_payload..].chunks_exact(USBIP_ISO_DESCRIPTOR_BYTES)
            {
                pdu.extend_from_slice(&descriptor[0..8]);
                pdu.extend_from_slice(&[0; 4]);
                pdu.extend_from_slice(&status);
            }
        }
        Ok(pdu)
    }

    /// Encodes the successful `RET_SUBMIT` for a [`UsbipCommand::PortReset`].
    ///
    /// # Errors
    ///
    /// [`UsbipError::DuplicateSeqnum`] when the sequence number is still in
    /// flight.
    pub fn answer_port_reset(&mut self, seqnum: u32) -> Result<Vec<u8>, UsbipError> {
        self.check_fresh(seqnum)?;
        encode_ret_submit_with_actual(seqnum, 0, 0, &[])
    }

    /// Resolves an unlink against what is still in flight.
    pub fn unlink(&mut self, target: u32) -> UnlinkAction {
        if self.in_flight.remove(&target).is_some() {
            UnlinkAction::Cancel
        } else {
            UnlinkAction::AlreadyDone
        }
    }

    /// URBs still awaiting an answer.
    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.in_flight.len()
    }

    fn check_fresh(&self, seqnum: u32) -> Result<(), UsbipError> {
        if self.in_flight.contains_key(&seqnum) {
            Err(UsbipError::DuplicateSeqnum(seqnum))
        } else {
            Ok(())
        }
    }
}

/// Root-hub kind of one `vhci_hcd` port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VhciHub {
    /// The USB 2 root hub (low, full and high speed).
    High,
    /// The USB 3 root hub.
    Super,
}

/// One row of `/sys/devices/platform/vhci_hcd.N/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VhciPortRow {
    /// Which root hub the port belongs to.
    pub hub: VhciHub,
    /// Controller-wide port number, as `attach`/`detach` expect it.
    pub port: u32,
    /// `usbip_device_status` of the port (4 = free).
    pub status: u32,
}

impl VhciPortRow {
    /// The kernel's `VDEV_ST_NULL`: nothing attached.
    pub const FREE: u32 = 4;

    /// Whether nothing is attached to this port.
    #[must_use]
    pub const fn is_free(&self) -> bool {
        self.status == Self::FREE
    }
}

/// Bound on the rows read from one `status` file (the kernel's maximum is
/// 2 × 15 ports per controller).
pub const MAX_VHCI_STATUS_ROWS: usize = 64;

/// The parsed `status` table of one `vhci_hcd` controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VhciStatus {
    rows: Vec<VhciPortRow>,
}

impl VhciStatus {
    /// Parses `status` (`hub port sta spd dev sockfd local_busid` rows).
    ///
    /// Unknown or malformed rows are skipped; at most
    /// [`MAX_VHCI_STATUS_ROWS`] rows are kept.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let rows = text
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let hub = match fields.next()? {
                    "hs" => VhciHub::High,
                    "ss" => VhciHub::Super,
                    _ => return None,
                };
                let port = fields.next()?.parse().ok()?;
                let status = fields.next()?.parse().ok()?;
                Some(VhciPortRow { hub, port, status })
            })
            .take(MAX_VHCI_STATUS_ROWS)
            .collect();
        Self { rows }
    }

    /// Every parsed row.
    #[must_use]
    pub fn rows(&self) -> &[VhciPortRow] {
        &self.rows
    }

    /// The row for `port`, if present.
    #[must_use]
    pub fn row(&self, port: u32) -> Option<VhciPortRow> {
        self.rows.iter().copied().find(|row| row.port == port)
    }

    /// Free ports on the USB 2 root hub (the one a low-, full- or high-speed
    /// device attaches to), lowest first.
    pub fn free_high_speed_ports(&self) -> impl Iterator<Item = u32> + '_ {
        self.rows
            .iter()
            .filter(|row| row.hub == VhciHub::High && row.is_free())
            .map(|row| row.port)
    }

    /// The 1-based root-hub port index of a USB 2 `port`: the device appears
    /// at `<bus>-<index>`. USB 2 ports come first in the controller's
    /// numbering, so the index is the port's rank among USB 2 rows plus one.
    #[must_use]
    pub fn high_speed_root_index(&self, port: u32) -> Option<u32> {
        let row = self.row(port)?;
        if row.hub != VhciHub::High {
            return None;
        }
        let rank = self
            .rows
            .iter()
            .filter(|candidate| candidate.hub == VhciHub::High && candidate.port < port)
            .count();
        u32::try_from(rank).ok().map(|rank| rank + 1)
    }
}

/// The sysfs device path every node of the device on `root_index` of the USB 2
/// root hub `bus` lives under (`/devices/platform/<controller>/usb<B>/<B>-<P>`).
///
/// `controller` is the platform device name (`vhci_hcd.0`). The result has no
/// trailing slash; a match must accept this path exactly or followed by `/`
/// or `:` (so `<B>-<P>` never matches `<B>-<P>0`).
#[must_use]
pub fn port_devpath_prefix(controller: &str, bus: u32, root_index: u32) -> String {
    format!("/devices/platform/{controller}/usb{bus}/{bus}-{root_index}")
}

/// Whether `devpath` is the device at `prefix` or one of its descendants.
#[must_use]
pub fn devpath_under(devpath: &str, prefix: &str) -> bool {
    devpath
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with(':'))
}

#[cfg(test)]
#[path = "usbip_tests.rs"]
mod tests;
