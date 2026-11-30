// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The USB/IP op phase: what a TCP USB/IP client (Windows' usbip-win2, or
//! Linux's `usbip attach`) says before the URB phase.
//!
//! Written from the kernel's public `Documentation/usb/usbip_protocol.rst`.
//! Every op message starts with an 8-byte big-endian `op_common`: the
//! protocol version (0x0111, v1.1.1), a code and a status.
//!
//! - `OP_REQ_DEVLIST` (0x8005) is answered with `OP_REP_DEVLIST` (0x0005),
//!   and the connection then closes.
//! - `OP_REQ_IMPORT` (0x8003) carries a 32-byte NUL-terminated busid. It is
//!   answered with `OP_REP_IMPORT` (0x0003): status 0 and the 312-byte
//!   `usbip_usb_device`, after which the same connection carries URBs; or
//!   status 1 and nothing else, after which it closes.
//!
//! [`UsbipOpEndpoint`] is the server's side of that, sans I/O: it says how
//! many bytes to read next, takes them, and returns what to send and whether
//! the connection enters the URB phase ([`UsbipOpStep::Imported`], with a
//! fresh [`UsbipServerState`]) or closes. It exports exactly one device under
//! a busid the caller chooses ([`UsbipBusId::from_nonce`] gives a fresh one per
//! attach, so a client that reconnects by itself to a later listener finds no
//! device). Anything else is refused: another version, an unknown code, a
//! non-zero request status, a malformed or unknown busid.
//!
//! The adapter owns the socket: it binds loopback, accepts one connection,
//! and closes it if the op phase takes longer than [`USBIP_OP_PHASE_TIMEOUT`].

use crate::{ParsedConfiguration, UsbSpeed, UsbipServerState};
use std::fmt::{Display, Formatter};
use std::time::Duration;

/// The protocol version every op message carries (v1.1.1).
pub const USBIP_VERSION: u16 = 0x0111;
/// Bytes of `op_common`.
pub const USBIP_OP_COMMON_BYTES: usize = 8;
/// Bytes of a busid field, including its NUL terminator.
pub const USBIP_BUSID_BYTES: usize = 32;
/// Bytes of a path field, including its NUL terminator.
pub const USBIP_PATH_BYTES: usize = 256;
/// Bytes of `usbip_usb_device` in `OP_REP_DEVLIST` and `OP_REP_IMPORT`.
pub const USBIP_USB_DEVICE_BYTES: usize = USBIP_PATH_BYTES + USBIP_BUSID_BYTES + 24;
/// How long an adapter lets a client take over the op phase before it closes
/// the connection. A client sends its request at once after connecting.
pub const USBIP_OP_PHASE_TIMEOUT: Duration = Duration::from_secs(5);

const OP_REQ_DEVLIST: u16 = 0x8005;
const OP_REP_DEVLIST: u16 = 0x0005;
const OP_REQ_IMPORT: u16 = 0x8003;
const OP_REP_IMPORT: u16 = 0x0003;
const STATUS_OK: u32 = 0;
/// "1 for error" in `OP_REP_IMPORT`.
const STATUS_ERROR: u32 = 1;
const DEVICE_DESCRIPTOR_LENGTH: usize = 18;
const DESCRIPTOR_DEVICE: u8 = 1;
const USB_CLASS_HID: u8 = 0x03;

/// Why an op-phase value was refused or an endpoint misused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsbipOpError {
    /// A busid that is empty, longer than 31 bytes, or not printable ASCII.
    InvalidBusId,
    /// A device descriptor that is not 18 bytes of type 1.
    InvalidDeviceDescriptor,
    /// A configuration with no interface, or more than 255.
    InvalidConfiguration,
    /// [`UsbipOpEndpoint::feed`] got a different number of bytes than
    /// [`UsbipOpEndpoint::wanted`] asked for.
    WrongLength { expected: usize, actual: usize },
    /// [`UsbipOpEndpoint::feed`] after the op phase ended.
    Finished,
}

impl Display for UsbipOpError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidBusId => formatter.write_str("invalid USB/IP busid"),
            Self::InvalidDeviceDescriptor => {
                formatter.write_str("invalid device descriptor for USB/IP export")
            }
            Self::InvalidConfiguration => {
                formatter.write_str("invalid configuration for USB/IP export")
            }
            Self::WrongLength { expected, actual } => write!(
                formatter,
                "USB/IP op phase wanted {expected} bytes, got {actual}"
            ),
            Self::Finished => formatter.write_str("USB/IP op phase already ended"),
        }
    }
}

impl std::error::Error for UsbipOpError {}

/// The busid a device is exported under: 1–31 bytes of printable ASCII.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UsbipBusId(String);

impl UsbipBusId {
    /// Validates a busid.
    ///
    /// # Errors
    ///
    /// [`UsbipOpError::InvalidBusId`] when it is empty, longer than 31 bytes
    /// or holds anything but printable, non-space ASCII.
    pub fn new(busid: &str) -> Result<Self, UsbipOpError> {
        let valid = !busid.is_empty()
            && busid.len() < USBIP_BUSID_BYTES
            && busid.bytes().all(|byte| byte.is_ascii_graphic());
        if valid {
            Ok(Self(busid.to_owned()))
        } else {
            Err(UsbipOpError::InvalidBusId)
        }
    }

    /// A busid in the conventional `<bus>-<port>` shape, derived from a
    /// caller's random `nonce` (this crate draws no randomness itself). Use a
    /// fresh nonce for every attach.
    #[must_use]
    pub fn from_nonce(nonce: u64) -> Self {
        let bus = (nonce >> 48) % 0xFFFF + 1;
        let port = (nonce & 0xFFFF_FFFF_FFFF) % 0xFFFF_FFFF + 1;
        Self(format!("{bus}-{port}"))
    }

    /// The busid text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for UsbipBusId {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The kernel's `usb_device_speed` value the op phase reports.
#[must_use]
pub const fn usbip_speed(speed: UsbSpeed) -> u32 {
    match speed {
        UsbSpeed::Low => 1,
        UsbSpeed::Full => 2,
        UsbSpeed::High => 3,
    }
}

/// `bInterfaceClass`, `bInterfaceSubClass` and `bInterfaceProtocol` of one
/// interface, as `OP_REP_DEVLIST` lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbipInterfaceClass {
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
}

/// The one device an endpoint exports, as the op phase describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbipExportedDevice {
    busid: UsbipBusId,
    busnum: u16,
    devnum: u16,
    speed: UsbSpeed,
    vendor_id: u16,
    product_id: u16,
    bcd_device: u16,
    class: u8,
    subclass: u8,
    protocol: u8,
    configuration_value: u8,
    configurations: u8,
    interfaces: Vec<UsbipInterfaceClass>,
}

impl UsbipExportedDevice {
    /// Describes a device from its 18-byte device descriptor and its parsed
    /// active configuration (alternate setting 0 of each interface).
    ///
    /// `busnum` and `devnum` are what the client folds into `devid`
    /// (`busnum << 16 | devnum`) and echoes in every URB header.
    ///
    /// # Errors
    ///
    /// [`UsbipOpError::InvalidDeviceDescriptor`] or
    /// [`UsbipOpError::InvalidConfiguration`].
    pub fn from_descriptors(
        busid: UsbipBusId,
        busnum: u16,
        devnum: u16,
        speed: UsbSpeed,
        device_descriptor: &[u8],
        configuration: &ParsedConfiguration,
    ) -> Result<Self, UsbipOpError> {
        if device_descriptor.len() != DEVICE_DESCRIPTOR_LENGTH
            || usize::from(device_descriptor[0]) != DEVICE_DESCRIPTOR_LENGTH
            || device_descriptor[1] != DESCRIPTOR_DEVICE
        {
            return Err(UsbipOpError::InvalidDeviceDescriptor);
        }
        let word = |offset: usize| {
            u16::from_le_bytes([device_descriptor[offset], device_descriptor[offset + 1]])
        };
        let interfaces: Vec<_> = configuration
            .interfaces
            .iter()
            .filter(|interface| interface.alternate_setting.0 == 0)
            .map(|interface| UsbipInterfaceClass {
                class: interface.class,
                subclass: interface.subclass,
                protocol: interface.protocol,
            })
            .collect();
        if interfaces.is_empty() || u8::try_from(interfaces.len()).is_err() {
            return Err(UsbipOpError::InvalidConfiguration);
        }
        Ok(Self {
            busid,
            busnum,
            devnum,
            speed,
            vendor_id: word(8),
            product_id: word(10),
            bcd_device: word(12),
            class: device_descriptor[4],
            subclass: device_descriptor[5],
            protocol: device_descriptor[6],
            configuration_value: configuration.configuration_value,
            configurations: device_descriptor[17],
            interfaces,
        })
    }

    /// Describes a device from what a Deck claimed for it before any URB:
    /// its ids, device class and speed, and one HID interface per claimed
    /// report descriptor (`hid_interfaces`). The device's own descriptors
    /// reach the client later through URBs. A client uses the busid, the
    /// `devid` and the speed of the reply; the rest is what `usbip port`
    /// shows. The configuration value is 1, the one configuration a bridged
    /// device serves.
    ///
    /// # Errors
    ///
    /// [`UsbipOpError::InvalidConfiguration`] with no interface, or more
    /// than 255.
    #[allow(clippy::too_many_arguments)]
    pub fn from_claim(
        busid: UsbipBusId,
        busnum: u16,
        devnum: u16,
        speed: UsbSpeed,
        vendor_id: u16,
        product_id: u16,
        bcd_device: u16,
        device_class: u8,
        hid_interfaces: usize,
    ) -> Result<Self, UsbipOpError> {
        if hid_interfaces == 0 || u8::try_from(hid_interfaces).is_err() {
            return Err(UsbipOpError::InvalidConfiguration);
        }
        let hid = UsbipInterfaceClass {
            class: USB_CLASS_HID,
            subclass: 0,
            protocol: 0,
        };
        Ok(Self {
            busid,
            busnum,
            devnum,
            speed,
            vendor_id,
            product_id,
            bcd_device,
            class: device_class,
            subclass: 0,
            protocol: 0,
            configuration_value: 1,
            configurations: 1,
            interfaces: vec![hid; hid_interfaces],
        })
    }

    /// The busid it is exported under.
    #[must_use]
    pub fn busid(&self) -> &UsbipBusId {
        &self.busid
    }

    /// The `devid` the client puts in every URB header.
    #[must_use]
    pub fn devid(&self) -> u32 {
        u32::from(self.busnum) << 16 | u32::from(self.devnum)
    }

    /// The interfaces `OP_REP_DEVLIST` lists.
    #[must_use]
    pub fn interfaces(&self) -> &[UsbipInterfaceClass] {
        &self.interfaces
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(USBIP_USB_DEVICE_BYTES);
        put_text(
            &mut out,
            &format!("/arcen/usbip/{}", self.busid),
            USBIP_PATH_BYTES,
        );
        put_text(&mut out, self.busid.as_str(), USBIP_BUSID_BYTES);
        out.extend_from_slice(&u32::from(self.busnum).to_be_bytes());
        out.extend_from_slice(&u32::from(self.devnum).to_be_bytes());
        out.extend_from_slice(&usbip_speed(self.speed).to_be_bytes());
        out.extend_from_slice(&self.vendor_id.to_be_bytes());
        out.extend_from_slice(&self.product_id.to_be_bytes());
        out.extend_from_slice(&self.bcd_device.to_be_bytes());
        #[allow(
            clippy::cast_possible_truncation,
            reason = "bounded to 255 at construction"
        )]
        let interfaces = self.interfaces.len() as u8;
        out.extend_from_slice(&[
            self.class,
            self.subclass,
            self.protocol,
            self.configuration_value,
            self.configurations,
            interfaces,
        ]);
        out
    }
}

/// A NUL-terminated, zero-filled text field. The busid is at most 31 bytes;
/// a path is cut to fit.
fn put_text(out: &mut Vec<u8>, text: &str, width: usize) {
    let bytes = text.as_bytes();
    let take = bytes.len().min(width - 1);
    out.extend_from_slice(&bytes[..take]);
    out.resize(out.len() + width - take, 0);
}

/// Whether `OP_REQ_DEVLIST` names the exported device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbipDevlistPolicy {
    /// Answer with an empty list. The busid stays known only to whoever the
    /// adapter told it, so another local process cannot learn it by asking.
    /// usbip-win2 attaches with `OP_REQ_IMPORT` alone.
    Hidden,
    /// List the device and its interfaces.
    Listed,
}

/// Why the op phase ended without an import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsbipOpRefusal {
    /// `op_common` carries another protocol version.
    Version(u16),
    /// A code that is not `OP_REQ_DEVLIST` or `OP_REQ_IMPORT`.
    UnknownCode(u16),
    /// A request whose status field is not 0.
    RequestStatus(u32),
    /// An import busid with no NUL terminator in its 32 bytes, or not
    /// printable ASCII.
    MalformedBusId,
    /// An import of a busid this endpoint does not export.
    UnknownBusId(String),
}

impl Display for UsbipOpRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Version(version) => write!(formatter, "USB/IP version {version:#06x}"),
            Self::UnknownCode(code) => write!(formatter, "unknown USB/IP op code {code:#06x}"),
            Self::RequestStatus(status) => {
                write!(formatter, "USB/IP op request with status {status}")
            }
            Self::MalformedBusId => formatter.write_str("malformed USB/IP busid"),
            Self::UnknownBusId(busid) => write!(formatter, "no exported USB/IP busid {busid:?}"),
        }
    }
}

/// How the op phase of one connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsbipOpOutcome {
    /// `OP_REQ_DEVLIST` was answered.
    Listed,
    /// The request was refused.
    Refused(UsbipOpRefusal),
}

/// What the adapter does after [`UsbipOpEndpoint::feed`].
#[derive(Debug)]
pub enum UsbipOpStep {
    /// Read exactly [`UsbipOpEndpoint::wanted`] more bytes and feed them.
    Read,
    /// Send `reply`. From the next byte on, the connection carries URBs:
    /// decode them with [`crate::decode_command`] against `state`.
    Imported {
        reply: Vec<u8>,
        state: UsbipServerState,
    },
    /// Send `reply`, if any, then close the connection.
    Close {
        reply: Option<Vec<u8>>,
        outcome: UsbipOpOutcome,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Header,
    ImportBusId,
    Ended,
}

/// The server side of one TCP connection's op phase, exporting one device.
#[derive(Debug, Clone)]
pub struct UsbipOpEndpoint {
    device: UsbipExportedDevice,
    devlist: UsbipDevlistPolicy,
    phase: Phase,
}

impl UsbipOpEndpoint {
    /// An endpoint for a new connection.
    #[must_use]
    pub fn new(device: UsbipExportedDevice, devlist: UsbipDevlistPolicy) -> Self {
        Self {
            device,
            devlist,
            phase: Phase::Header,
        }
    }

    /// The device this endpoint exports.
    #[must_use]
    pub fn device(&self) -> &UsbipExportedDevice {
        &self.device
    }

    /// Bytes to read before the next [`Self::feed`]; 0 once the op phase has
    /// ended.
    #[must_use]
    pub fn wanted(&self) -> usize {
        match self.phase {
            Phase::Header => USBIP_OP_COMMON_BYTES,
            Phase::ImportBusId => USBIP_BUSID_BYTES,
            Phase::Ended => 0,
        }
    }

    /// Takes exactly [`Self::wanted`] bytes read from the client.
    ///
    /// # Errors
    ///
    /// [`UsbipOpError::WrongLength`] for any other number of bytes, and
    /// [`UsbipOpError::Finished`] once the op phase has ended. Neither is the
    /// client's doing; a client's mistakes end in [`UsbipOpStep::Close`].
    pub fn feed(&mut self, bytes: &[u8]) -> Result<UsbipOpStep, UsbipOpError> {
        let expected = self.wanted();
        if expected == 0 {
            return Err(UsbipOpError::Finished);
        }
        if bytes.len() != expected {
            return Err(UsbipOpError::WrongLength {
                expected,
                actual: bytes.len(),
            });
        }
        match self.phase {
            Phase::Header => Ok(self.header(bytes)),
            Phase::ImportBusId => Ok(self.import(bytes)),
            Phase::Ended => Err(UsbipOpError::Finished),
        }
    }

    fn header(&mut self, bytes: &[u8]) -> UsbipOpStep {
        let version = u16::from_be_bytes([bytes[0], bytes[1]]);
        let code = u16::from_be_bytes([bytes[2], bytes[3]]);
        let status = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let refusal = if version != USBIP_VERSION {
            Some(UsbipOpRefusal::Version(version))
        } else if code != OP_REQ_DEVLIST && code != OP_REQ_IMPORT {
            Some(UsbipOpRefusal::UnknownCode(code))
        } else if status != STATUS_OK {
            Some(UsbipOpRefusal::RequestStatus(status))
        } else {
            None
        };
        if let Some(refusal) = refusal {
            self.phase = Phase::Ended;
            return UsbipOpStep::Close {
                reply: None,
                outcome: UsbipOpOutcome::Refused(refusal),
            };
        }
        if code == OP_REQ_IMPORT {
            self.phase = Phase::ImportBusId;
            return UsbipOpStep::Read;
        }
        self.phase = Phase::Ended;
        UsbipOpStep::Close {
            reply: Some(self.devlist_reply()),
            outcome: UsbipOpOutcome::Listed,
        }
    }

    fn import(&mut self, bytes: &[u8]) -> UsbipOpStep {
        self.phase = Phase::Ended;
        let requested = bytes
            .iter()
            .position(|byte| *byte == 0)
            .and_then(|end| std::str::from_utf8(&bytes[..end]).ok());
        let refusal = match requested {
            Some(busid) if busid == self.device.busid.as_str() => None,
            Some(busid) if UsbipBusId::new(busid).is_ok() => {
                Some(UsbipOpRefusal::UnknownBusId(busid.to_owned()))
            }
            _ => Some(UsbipOpRefusal::MalformedBusId),
        };
        if let Some(refusal) = refusal {
            return UsbipOpStep::Close {
                reply: Some(op_common(OP_REP_IMPORT, STATUS_ERROR).to_vec()),
                outcome: UsbipOpOutcome::Refused(refusal),
            };
        }
        let mut reply = op_common(OP_REP_IMPORT, STATUS_OK).to_vec();
        reply.extend_from_slice(&self.device.encode());
        UsbipOpStep::Imported {
            reply,
            state: UsbipServerState::default(),
        }
    }

    fn devlist_reply(&self) -> Vec<u8> {
        let mut reply = op_common(OP_REP_DEVLIST, STATUS_OK).to_vec();
        match self.devlist {
            UsbipDevlistPolicy::Hidden => reply.extend_from_slice(&0_u32.to_be_bytes()),
            UsbipDevlistPolicy::Listed => {
                reply.extend_from_slice(&1_u32.to_be_bytes());
                reply.extend_from_slice(&self.device.encode());
                for interface in &self.device.interfaces {
                    reply.extend_from_slice(&[
                        interface.class,
                        interface.subclass,
                        interface.protocol,
                        0,
                    ]);
                }
            }
        }
        reply
    }
}

fn op_common(code: u16, status: u32) -> [u8; USBIP_OP_COMMON_BYTES] {
    let mut out = [0_u8; USBIP_OP_COMMON_BYTES];
    out[0..2].copy_from_slice(&USBIP_VERSION.to_be_bytes());
    out[2..4].copy_from_slice(&code.to_be_bytes());
    out[4..8].copy_from_slice(&status.to_be_bytes());
    out
}

#[cfg(test)]
#[path = "usbip_op_tests.rs"]
mod tests;
