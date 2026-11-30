// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The HID view of a composite device (ADR 0030 §8): the device and
//! configuration descriptors a host sees when only the admitted HID
//! interfaces of a forwarded device reach it.
//!
//! A colour panel, for example, has a vendor interface without endpoints, a
//! DFU (firmware update) interface and one HID interface. Forwarded whole,
//! the host would see all three. [`HidView::build`] keeps the configuration
//! header, the kept interfaces with every descriptor that follows them (HID
//! class descriptor, endpoints, alternate settings) in order, and drops the
//! rest:
//!
//! - every other interface, with its alternate settings, class-specific
//!   descriptors and endpoints (a DFU functional descriptor shares type
//!   `0x21` with the HID descriptor, so it must leave with its interface);
//! - every interface association: the kept interfaces are HID, and a host
//!   binds HID per interface, so an association only ever named the hidden
//!   function (`EF/02/01` exists to announce associations);
//! - any other configuration-level descriptor.
//!
//! `wTotalLength` and `bNumInterfaces` are recomputed, and a device class of
//! `EF/02/01` becomes `00/00/00`, so [`crate::BridgedDeviceGuard`] sees what it
//! sees for a tablet. Interface numbers are kept or renumbered from zero
//! ([`InterfaceNumbering`]); [`HidView::route_control`] translates the
//! interface field of every request and stalls, locally, every request whose
//! recipient is a hidden interface or one of its endpoints. When the view
//! differs from the device at all, requests to the device itself pass an
//! allow-list (enumeration only), so a class or vendor request addressed to
//! the device cannot reach a hidden function by its `wIndex`.

use crate::{DescriptorError, EndpointAddress};
use crate::{
    InterfaceReportDescriptor, MAX_CONFIGURATION_DESCRIPTOR_BYTES, MAX_INTERFACES, SetupPacket,
    parse_configuration_descriptor,
};
use std::collections::BTreeSet;
use std::fmt::{Display, Formatter};

const DESCRIPTOR_DEVICE: u8 = 0x01;
const DESCRIPTOR_CONFIGURATION: u8 = 0x02;
const DESCRIPTOR_INTERFACE: u8 = 0x04;
const DESCRIPTOR_ENDPOINT: u8 = 0x05;
const DESCRIPTOR_STRING: u8 = 0x03;
const DESCRIPTOR_DEVICE_QUALIFIER: u8 = 0x06;
const DESCRIPTOR_OTHER_SPEED_CONFIGURATION: u8 = 0x07;
const DESCRIPTOR_BOS: u8 = 0x0F;

/// The BOS descriptor a rewritten USB 2.x device answers with: the header
/// (`wTotalLength` 12, one capability) and a USB 2.0 Extension capability
/// without LPM.
pub const MINIMAL_USB2_BOS: [u8; 12] = [5, 0x0F, 12, 0, 1, 7, 0x10, 0x02, 0, 0, 0, 0];

/// The vendor-defined string descriptor index Windows probes for an OS
/// descriptor.
const MS_OS_STRING_INDEX: u8 = 0xEE;
const DESCRIPTOR_INTERFACE_ASSOCIATION: u8 = 0x0B;
const DEVICE_DESCRIPTOR_LENGTH: usize = 18;
const CONFIGURATION_HEADER_LENGTH: usize = 9;
const REQUEST_GET_STATUS: u8 = 0x00;
const REQUEST_GET_DESCRIPTOR: u8 = 0x06;
const REQUEST_GET_CONFIGURATION: u8 = 0x08;
const REQUEST_SET_CONFIGURATION: u8 = 0x09;
const REQUEST_TYPE_STANDARD_DEVICE_IN: u8 = 0x80;
const REQUEST_TYPE_STANDARD_DEVICE_OUT: u8 = 0x00;
const RECIPIENT_DEVICE: u8 = 0x00;
const REQUEST_KIND_MASK: u8 = 0x60;
const REQUEST_KIND_STANDARD: u8 = 0x00;
const REQUEST_KIND_CLASS: u8 = 0x20;
/// HID class requests to an interface, each only in its own direction
/// (`bmRequestType`, `bRequest`): `GET_REPORT`, `GET_IDLE`, `GET_PROTOCOL`
/// device-to-host (`0xA1`), `SET_REPORT`, `SET_IDLE`, `SET_PROTOCOL`
/// host-to-device (`0x21`). So a DFU `DNLOAD` (`0x21`/`0x01`) never reaches
/// a kept interface; `0xA1`/`0x02` and `0xA1`/`0x03` are `GET_IDLE` and
/// `GET_PROTOCOL`, which a HID host sends, and the DFU interface whose
/// `UPLOAD` and `GETSTATUS` share those codes is never shown.
const HID_CLASS_REQUESTS: [(u8, u8); 6] = [
    (0xA1, 0x01),
    (0xA1, 0x02),
    (0xA1, 0x03),
    (0x21, 0x09),
    (0x21, 0x0A),
    (0x21, 0x0B),
];
/// `bInterfaceClass` application-specific with `bInterfaceSubClass` DFU:
/// a firmware-update interface, which a view never shows.
const DFU_INTERFACE: (u8, u8) = (0xFE, 0x01);
const RECIPIENT_MASK: u8 = 0x1F;
const RECIPIENT_INTERFACE: u8 = 0x01;
const RECIPIENT_ENDPOINT: u8 = 0x02;

/// Most interface descriptors (alternate settings included) read from one
/// device before anything is hidden. A game pad's audio function alone has
/// several alternate settings; the view itself stays within
/// [`MAX_INTERFACES`].
pub const MAX_RAW_INTERFACE_DESCRIPTORS: usize = 64;

/// How the view numbers the interfaces it keeps.
///
/// Phase 0 of ADR 0030 decides which a host needs; both are exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterfaceNumbering {
    /// The device's own numbers (the panel's HID interface stays `2`), so a
    /// host application that looks for that number still finds it. The
    /// numbers then have gaps, which Linux reports as a notice.
    Keep,
    /// `0..n` in descriptor order, as USB 2.0 §9.6.5 expects; every request
    /// to an interface is translated back to the device's number.
    Renumber,
}

/// One interface descriptor (one alternate setting) of the device as read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawInterface {
    /// `bInterfaceNumber`.
    pub number: u8,
    /// `bAlternateSetting`.
    pub alternate_setting: u8,
    /// `bInterfaceClass`.
    pub class: u8,
    /// `bInterfaceSubClass`.
    pub subclass: u8,
    /// `bInterfaceProtocol`.
    pub protocol: u8,
}

/// Why a device's descriptors cannot be given a HID view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HidViewError {
    /// The device descriptor is not exactly 18 bytes of type `0x01`.
    DeviceDescriptor,
    /// The device has more than one configuration.
    ConfigurationCount(u8),
    /// Larger than [`MAX_CONFIGURATION_DESCRIPTOR_BYTES`].
    TooLarge(usize),
    /// Wrong header, short `wTotalLength`, or a descriptor that runs past
    /// it.
    Malformed {
        /// Offset of the offending descriptor.
        offset: usize,
    },
    /// More than [`MAX_RAW_INTERFACE_DESCRIPTORS`] interface descriptors.
    TooManyInterfaces,
    /// The kept set names no interface, one the device lacks, or a
    /// firmware-update (DFU) interface.
    KeptInterfaces,
    /// The view fails the bridge's own configuration parser (a kept
    /// interface with a bulk or isochronous endpoint, too many endpoints).
    Unparseable(DescriptorError),
    /// A report descriptor is claimed for an interface the view hides, or
    /// a kept interface has none.
    Claims,
    /// A rewritten device that reports USB 3 (`bcdUSB` ≥ 0x0300). Its BOS
    /// descriptor must carry a USB 3 capability the view cannot vouch
    /// for, and the bridge carries low, full and high speed only.
    SuperSpeed(u16),
}

impl Display for HidViewError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeviceDescriptor => formatter.write_str("the device descriptor is malformed"),
            Self::ConfigurationCount(count) => {
                write!(
                    formatter,
                    "the device has {count} configurations; one is bridged"
                )
            }
            Self::TooLarge(length) => write!(
                formatter,
                "the configuration descriptor is {length} bytes; at most \
                 {MAX_CONFIGURATION_DESCRIPTOR_BYTES} are read"
            ),
            Self::Malformed { offset } => write!(
                formatter,
                "the configuration descriptor is malformed at offset {offset}"
            ),
            Self::TooManyInterfaces => formatter.write_str("the device has too many interfaces"),
            Self::KeptInterfaces => formatter.write_str("no admitted interface to show"),
            Self::Unparseable(error) => write!(formatter, "the admitted interfaces: {error}"),
            Self::Claims => formatter
                .write_str("the report descriptors do not match the admitted HID interfaces"),
            Self::SuperSpeed(bcd) => write!(
                formatter,
                "the device reports USB {}.{}; a composite device is forwarded only as USB 2",
                bcd >> 8,
                (bcd >> 4) & 0x0F
            ),
        }
    }
}

impl std::error::Error for HidViewError {}

#[derive(Debug, Clone, Copy)]
enum Item {
    Interface {
        raw: RawInterface,
        start: usize,
        end: usize,
    },
    Association,
    Other,
}

/// A configuration descriptor split into interface blocks, bounded.
#[derive(Debug, Clone)]
pub(crate) struct ConfigurationLayout<'a> {
    bytes: &'a [u8],
    items: Vec<Item>,
}

impl<'a> ConfigurationLayout<'a> {
    pub(crate) fn parse(bytes: &'a [u8]) -> Result<Self, HidViewError> {
        if bytes.len() > MAX_CONFIGURATION_DESCRIPTOR_BYTES {
            return Err(HidViewError::TooLarge(bytes.len()));
        }
        if bytes.len() < CONFIGURATION_HEADER_LENGTH
            || usize::from(bytes[0]) != CONFIGURATION_HEADER_LENGTH
            || bytes[1] != DESCRIPTOR_CONFIGURATION
        {
            return Err(HidViewError::Malformed { offset: 0 });
        }
        let total = usize::from(u16::from_le_bytes([bytes[2], bytes[3]]));
        if total < CONFIGURATION_HEADER_LENGTH || total > bytes.len() {
            return Err(HidViewError::Malformed { offset: 2 });
        }
        let bytes = &bytes[..total];
        let mut items: Vec<Item> = Vec::new();
        let mut interfaces = 0_usize;
        let mut offset = CONFIGURATION_HEADER_LENGTH;
        while offset < total {
            let length = usize::from(bytes[offset]);
            if length < 2 || offset + length > total {
                return Err(HidViewError::Malformed { offset });
            }
            match bytes[offset + 1] {
                DESCRIPTOR_INTERFACE => {
                    if length < 9 {
                        return Err(HidViewError::Malformed { offset });
                    }
                    interfaces += 1;
                    if interfaces > MAX_RAW_INTERFACE_DESCRIPTORS {
                        return Err(HidViewError::TooManyInterfaces);
                    }
                    items.push(Item::Interface {
                        raw: RawInterface {
                            number: bytes[offset + 2],
                            alternate_setting: bytes[offset + 3],
                            class: bytes[offset + 5],
                            subclass: bytes[offset + 6],
                            protocol: bytes[offset + 7],
                        },
                        start: offset,
                        end: offset + length,
                    });
                }
                DESCRIPTOR_INTERFACE_ASSOCIATION => {
                    if length < 8 {
                        return Err(HidViewError::Malformed { offset });
                    }
                    items.push(Item::Association);
                }
                DESCRIPTOR_CONFIGURATION | DESCRIPTOR_DEVICE => {
                    return Err(HidViewError::Malformed { offset });
                }
                kind => match items.last_mut() {
                    // Class-specific and endpoint descriptors belong to the
                    // interface they follow.
                    Some(Item::Interface { end, .. }) => *end = offset + length,
                    _ if kind == DESCRIPTOR_ENDPOINT => {
                        return Err(HidViewError::Malformed { offset });
                    }
                    _ => items.push(Item::Other),
                },
            }
            offset += length;
        }
        Ok(Self { bytes, items })
    }

    /// Every interface descriptor, in order.
    pub(crate) fn interfaces(&self) -> impl Iterator<Item = RawInterface> + '_ {
        self.items.iter().filter_map(|item| match item {
            Item::Interface { raw, .. } => Some(*raw),
            _ => None,
        })
    }
}

/// What a host's control request becomes under the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewRequest {
    /// Answered from the view, never sent to the device: the bytes to
    /// return.
    Answer(Vec<u8>),
    /// Sent to the device, with the interface field in the device's
    /// numbering.
    Forward(SetupPacket),
    /// Stalled locally: the device never sees it.
    Stall(HiddenTarget),
}

/// What a stalled request addressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HiddenTarget {
    /// An interface the view hides (host numbering).
    Interface(u8),
    /// An endpoint of a hidden interface.
    Endpoint(u8),
    /// A configuration other than the one the view shows, or the
    /// other-speed configuration, which would show the hidden interfaces.
    Configuration,
    /// The device qualifier of a rewritten device, which would carry its
    /// original class.
    DeviceQualifier,
    /// A request to the device, the Other recipient or a reserved one that
    /// the view's allow-list does not hold (class and vendor requests to the
    /// device, a BOS or vendor string descriptor, features).
    Request {
        /// `bmRequestType`.
        request_type: u8,
        /// `bRequest`.
        request: u8,
    },
}

/// The device and configuration descriptors a host sees for a forwarded
/// composite device, and the request rules that keep the rest hidden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidView {
    device: [u8; DEVICE_DESCRIPTOR_LENGTH],
    configuration: Vec<u8>,
    /// `(host number, device number)` per kept interface, in host order.
    interfaces: Vec<(u8, u8)>,
    endpoints: BTreeSet<u8>,
    hidden: Vec<RawInterface>,
    rewritten: bool,
}

impl HidView {
    /// Builds the view that shows only the interfaces numbered in `keep`.
    ///
    /// # Errors
    ///
    /// Returns [`HidViewError`] for malformed or out-of-bounds descriptors,
    /// a `keep` set that names no interface of the device or names a DFU
    /// interface, or a view the bridge cannot carry.
    pub fn build(
        device: &[u8],
        configuration: &[u8],
        keep: &BTreeSet<u8>,
        numbering: InterfaceNumbering,
    ) -> Result<Self, HidViewError> {
        let mut device: [u8; DEVICE_DESCRIPTOR_LENGTH] = device
            .try_into()
            .map_err(|_| HidViewError::DeviceDescriptor)?;
        if usize::from(device[0]) != DEVICE_DESCRIPTOR_LENGTH || device[1] != DESCRIPTOR_DEVICE {
            return Err(HidViewError::DeviceDescriptor);
        }
        if device[17] != 1 {
            return Err(HidViewError::ConfigurationCount(device[17]));
        }
        let layout = ConfigurationLayout::parse(configuration)?;
        let present: BTreeSet<u8> = layout.interfaces().map(|raw| raw.number).collect();
        if keep.is_empty() || keep.len() > MAX_INTERFACES || !keep.is_subset(&present) {
            return Err(HidViewError::KeptInterfaces);
        }
        // Whatever the caller kept, a firmware-update interface (in any of
        // its alternate settings) is never shown.
        if layout
            .interfaces()
            .any(|raw| keep.contains(&raw.number) && (raw.class, raw.subclass) == DFU_INTERFACE)
        {
            return Err(HidViewError::KeptInterfaces);
        }
        let interfaces: Vec<(u8, u8)> = keep
            .iter()
            .zip(0_u8..)
            .map(|(&number, index)| match numbering {
                InterfaceNumbering::Keep => (number, number),
                InterfaceNumbering::Renumber => (index, number),
            })
            .collect();
        let host_number = |device_number: u8| {
            interfaces
                .iter()
                .find(|(_, number)| *number == device_number)
                .map(|(host, _)| *host)
        };

        let mut view = layout.bytes[..CONFIGURATION_HEADER_LENGTH].to_vec();
        let mut hidden = Vec::new();
        for item in &layout.items {
            let Item::Interface { raw, start, end } = *item else {
                continue;
            };
            match host_number(raw.number) {
                Some(number) => {
                    let block_start = view.len();
                    view.extend_from_slice(&layout.bytes[start..end]);
                    view[block_start + 2] = number;
                }
                None => hidden.push(raw),
            }
        }
        let total = u16::try_from(view.len()).map_err(|_| HidViewError::TooLarge(view.len()))?;
        view[2..4].copy_from_slice(&total.to_le_bytes());
        view[4] = u8::try_from(interfaces.len()).map_err(|_| HidViewError::KeptInterfaces)?;
        let parsed = parse_configuration_descriptor(&view).map_err(HidViewError::Unparseable)?;
        let endpoints = parsed
            .interfaces
            .iter()
            .flat_map(|interface| interface.endpoints.iter())
            .map(|endpoint| endpoint.address.0)
            .collect();

        let class_rewritten = device[4..7] == [0xEF, 0x02, 0x01];
        if class_rewritten {
            device[4..7].copy_from_slice(&[0x00, 0x00, 0x00]);
        }
        let rewritten = class_rewritten || !hidden.is_empty() || view != layout.bytes;
        let bcd_usb = u16::from_le_bytes([device[2], device[3]]);
        if rewritten && bcd_usb >= 0x0300 {
            return Err(HidViewError::SuperSpeed(bcd_usb));
        }
        Ok(Self {
            device,
            configuration: view,
            interfaces,
            endpoints,
            hidden,
            rewritten,
        })
    }

    /// The device descriptor the host sees.
    #[must_use]
    pub const fn device_descriptor(&self) -> &[u8; DEVICE_DESCRIPTOR_LENGTH] {
        &self.device
    }

    /// The configuration descriptor the host sees.
    #[must_use]
    pub fn configuration_descriptor(&self) -> &[u8] {
        &self.configuration
    }

    /// The device-level class the host sees.
    #[must_use]
    pub const fn device_class(&self) -> u8 {
        self.device[4]
    }

    /// The interface descriptors the view hides, in descriptor order.
    #[must_use]
    pub fn hidden_interfaces(&self) -> &[RawInterface] {
        &self.hidden
    }

    /// The host's number for a kept device interface.
    #[must_use]
    pub fn host_interface(&self, device_number: u8) -> Option<u8> {
        self.interfaces
            .iter()
            .find(|(_, number)| *number == device_number)
            .map(|(host, _)| *host)
    }

    /// The device's number for an interface the host sees.
    #[must_use]
    pub fn device_interface(&self, host_number: u8) -> Option<u8> {
        self.interfaces
            .iter()
            .find(|(host, _)| *host == host_number)
            .map(|(_, number)| *number)
    }

    /// Whether the host may address this endpoint (the default control pipe
    /// or an endpoint of a kept interface).
    #[must_use]
    pub fn shows_endpoint(&self, address: EndpointAddress) -> bool {
        address.number() == 0 || self.endpoints.contains(&address.0)
    }

    /// The report descriptors as the host sees them: one per kept interface,
    /// in host numbering. `claims` are in the device's numbering and must
    /// cover exactly the kept interfaces.
    ///
    /// # Errors
    ///
    /// Returns [`HidViewError::Claims`] for a claim on a hidden interface, a
    /// duplicate, or a kept interface without one.
    pub fn host_claims(
        &self,
        claims: &[InterfaceReportDescriptor],
    ) -> Result<Vec<InterfaceReportDescriptor>, HidViewError> {
        let mut mapped = Vec::with_capacity(claims.len());
        for claim in claims {
            let interface = self
                .host_interface(claim.interface)
                .ok_or(HidViewError::Claims)?;
            if mapped
                .iter()
                .any(|earlier: &InterfaceReportDescriptor| earlier.interface == interface)
            {
                return Err(HidViewError::Claims);
            }
            mapped.push(InterfaceReportDescriptor {
                interface,
                descriptor: claim.descriptor.clone(),
            });
        }
        if mapped.len() != self.interfaces.len() {
            return Err(HidViewError::Claims);
        }
        mapped.sort_by_key(|claim| claim.interface);
        Ok(mapped)
    }

    /// Whether the host sees anything other than the device itself: a
    /// hidden interface, a rewritten class, a dropped association or a new
    /// number. Only then does [`Self::route_control`] allow-list requests;
    /// otherwise the view is the device and every request goes to it.
    #[must_use]
    pub const fn rewrites_device(&self) -> bool {
        self.rewritten
    }

    /// The `bcdUSB` the device (and the view) reports.
    #[must_use]
    pub const fn bcd_usb(&self) -> u16 {
        u16::from_le_bytes([self.device[2], self.device[3]])
    }

    /// What one control request from the host becomes.
    ///
    /// Device and configuration descriptors are answered from the view,
    /// another configuration and the other-speed configuration are stalled,
    /// interface requests are translated to the device's numbers or stalled
    /// for a hidden interface, and endpoint requests reach only the kept
    /// endpoints. When the view rewrites the device, the rest is an
    /// allow-list: of the requests to the device itself only `GET_STATUS`,
    /// `GET_CONFIGURATION`, `SET_CONFIGURATION` of the shown configuration and
    /// string descriptors reach it; a kept interface takes standard and HID
    /// class requests only, and an endpoint standard ones only. On every
    /// view, rewritten or not, the MS OS string `0xEE` is stalled and a
    /// class request to an interface passes only as a HID class request in
    /// its own direction. The device
    /// qualifier is stalled, as a device without another speed does,
    /// because it would describe the hidden device's class and an
    /// other-speed configuration the view does not show. Class and vendor
    /// requests to the device (a DFU detach or download addressed by
    /// `wIndex`), and every request to the Other or a reserved recipient,
    /// are stalled locally. The device's own BOS descriptor never reaches
    /// the host, because its platform capabilities (MS OS 2.0, `WebUSB`) can
    /// name hidden interfaces: a device reporting `bcdUSB` above 0x0200,
    /// from which Windows requires a BOS, gets [`MINIMAL_USB2_BOS`]; one
    /// reporting 0x0200 gets a stall, as such a device without one would.
    #[must_use]
    pub fn route_control(&self, setup: SetupPacket) -> ViewRequest {
        if setup.request_type == REQUEST_TYPE_STANDARD_DEVICE_IN
            && setup.request == REQUEST_GET_DESCRIPTOR
        {
            let answer = |bytes: &[u8]| {
                ViewRequest::Answer(bytes[..bytes.len().min(usize::from(setup.length))].to_vec())
            };
            match setup.descriptor_type() {
                // Windows' probe for an MS OS 1.0 descriptor, which names a
                // vendor request for the host to send: stalled on every
                // forwarded device, rewritten or not.
                DESCRIPTOR_STRING if setup.descriptor_index() == MS_OS_STRING_INDEX => {
                    return ViewRequest::Stall(HiddenTarget::Request {
                        request_type: setup.request_type,
                        request: setup.request,
                    });
                }
                DESCRIPTOR_DEVICE => return answer(&self.device),
                DESCRIPTOR_CONFIGURATION if setup.descriptor_index() == 0 => {
                    return answer(&self.configuration);
                }
                DESCRIPTOR_CONFIGURATION | DESCRIPTOR_OTHER_SPEED_CONFIGURATION => {
                    return ViewRequest::Stall(HiddenTarget::Configuration);
                }
                DESCRIPTOR_DEVICE_QUALIFIER if self.rewritten => {
                    return ViewRequest::Stall(HiddenTarget::DeviceQualifier);
                }
                DESCRIPTOR_BOS
                    if self.rewritten
                        && self.bcd_usb() > 0x0200
                        && setup.descriptor_index() == 0
                        && setup.index == 0 =>
                {
                    return answer(&MINIMAL_USB2_BOS);
                }
                _ => {}
            }
        }
        let [target, high] = setup.index.to_le_bytes();
        let request_kind = setup.request_type & REQUEST_KIND_MASK;
        let refused = ViewRequest::Stall(HiddenTarget::Request {
            request_type: setup.request_type,
            request: setup.request,
        });
        // Firmware that dispatches on wIndex alone would let a vendor or
        // other class request through a kept interface, or through an
        // endpoint, reach a hidden one: a rewritten view passes only
        // standard and HID class requests to interfaces, and standard ones
        // to endpoints.
        // Every interface a view shows is HID, rewritten or not: a class
        // request to one is a HID class request in its own direction, or
        // it is stalled.
        let hid_class = request_kind == REQUEST_KIND_CLASS
            && HID_CLASS_REQUESTS.contains(&(setup.request_type, setup.request));
        let interface_kind = request_kind == REQUEST_KIND_STANDARD || hid_class;
        match setup.request_type & RECIPIENT_MASK {
            RECIPIENT_INTERFACE => match self.device_interface(target) {
                None => ViewRequest::Stall(HiddenTarget::Interface(target)),
                Some(_) if request_kind == REQUEST_KIND_CLASS && !hid_class => refused,
                Some(_) if self.rewritten && !interface_kind => refused,
                Some(number) => ViewRequest::Forward(SetupPacket {
                    index: u16::from_le_bytes([number, high]),
                    ..setup
                }),
            },
            RECIPIENT_ENDPOINT if !self.shows_endpoint(EndpointAddress(target)) => {
                ViewRequest::Stall(HiddenTarget::Endpoint(target))
            }
            RECIPIENT_ENDPOINT if self.rewritten && request_kind != REQUEST_KIND_STANDARD => {
                refused
            }
            RECIPIENT_ENDPOINT => ViewRequest::Forward(setup),
            _ if !self.rewritten => ViewRequest::Forward(setup),
            RECIPIENT_DEVICE if self.allows_device_request(setup) => ViewRequest::Forward(setup),
            _ => refused,
        }
    }

    fn allows_device_request(&self, setup: SetupPacket) -> bool {
        let shown_configuration = u16::from(self.configuration[5]);
        match (setup.request_type, setup.request) {
            (REQUEST_TYPE_STANDARD_DEVICE_IN, REQUEST_GET_STATUS | REQUEST_GET_CONFIGURATION) => {
                setup.value == 0 && setup.index == 0
            }
            (REQUEST_TYPE_STANDARD_DEVICE_OUT, REQUEST_SET_CONFIGURATION) => {
                setup.value == shown_configuration && setup.index == 0
            }
            (REQUEST_TYPE_STANDARD_DEVICE_IN, REQUEST_GET_DESCRIPTOR) => {
                setup.descriptor_type() == DESCRIPTOR_STRING
                    && setup.descriptor_index() != MS_OS_STRING_INDEX
                    // String 0 is the language list; the others name a language.
                    && (setup.descriptor_index() != 0 || setup.index == 0)
            }
            _ => false,
        }
    }
}

#[cfg(test)]
#[path = "hid_view_tests.rs"]
mod tests;
