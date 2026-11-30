// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Which bridged USB devices Native tablet carries (ADR 0030 §7): one
//! classifier for every Deck and every Pier.
//!
//! [`classify_claimed_device`] answers "what is this device" from the facts a
//! Pier receives (the device class and every HID interface's report
//! descriptor); [`classify_captured_device`] answers it where the device is
//! held, from its own device and configuration descriptors, and builds the
//! [`HidView`] that hides the interfaces a host must not see. The outcome is
//! one of four:
//!
//! | Outcome | Recognised by | Route |
//! | --- | --- | --- |
//! | [`DeviceAdmission::InputPath`] | a keyboard, keypad, mouse, pointer, system-control or pen collection; a physical or logical keyboard or keypad anywhere, or pointer or mouse, or relative X/Y/Wheel motion outside a game controller; a key or system-control input | Arcen's keyboard and pointer, Tablet support; never forwarded |
//! | [`DeviceAdmission::Tablet`] | [`crate::authorize_hard_usb_tablet`] succeeds, exactly as before | Native tablet, unchanged |
//! | [`DeviceAdmission::AdmittedHid`] | every application collection is a game controller, multi-axis controller, consumer control or vendor-defined | forwarded, when the Pier's administrator allows it ([`HidForwardPolicy`]) |
//! | [`DeviceAdmission::Refused`] | any other class or collection, an Xbox control interface, a touch digitizer, a power device, an unparseable or out-of-bounds descriptor, a position axis a host may divide by zero on | never |
//!
//! Vendor and product ids play no part in the outcome: they only select
//! among admitted devices in the administrator's policy.
//!
//! A position axis (absolute Generic Desktop X or Y in a digitizer or
//! pointer collection) whose logical range or declared physical extent is
//! empty, or which declares a unit without an extent, is refused on every
//! route ([`position_axis_fault`]); [`crate::BridgedDeviceGuard`] repeats the
//! check on every report descriptor the device serves. A route whose host
//! pointer stack divides by an undeclared extent (Windows) presents no
//! digitizer or pointer at all ([`ForwardRoute::WindowsUsbip`],
//! [`crate::HidPublishPolicy::NoPointers`]).
//!
//! Nothing here logs: every decision is a typed value its caller reports.

use crate::hid_digitizer::parse_with_inputs;
use crate::hid_view::{ConfigurationLayout, RawInterface};
use crate::{
    CollectionClass, HardUsbTabletDenial, HidDescriptorError, HidPublishPolicy, HidView,
    HidViewError, InterfaceNumbering, InterfaceReportDescriptor, NotPenTablet, PenTabletProfile,
    PositionAxisDefect, PublishRefusal, TopLevelCollection, USAGE_PAGE_DIGITIZER,
    USAGE_PAGE_GENERIC_DESKTOP, USAGE_PAGE_VENDOR_DEFINED_MIN, USAGE_PAGE_VENDOR_DIGITIZER,
    authorize_hard_usb_tablet, parse_report_descriptor, publishable,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt::{Display, Formatter};
use std::str::FromStr;

const USAGE_PAGE_SIMULATION: u16 = 0x02;
const USAGE_PAGE_GAME: u16 = 0x05;
const USAGE_PAGE_KEYBOARD: u16 = 0x07;
const USAGE_PAGE_CONSUMER: u16 = 0x0C;
const USAGE_PAGE_POWER_DEVICE: u16 = 0x84;
const USAGE_PAGE_BATTERY_SYSTEM: u16 = 0x85;
const GENERIC_DESKTOP_POINTER: u16 = 0x01;
const GENERIC_DESKTOP_MOUSE: u16 = 0x02;
const GENERIC_DESKTOP_JOYSTICK: u16 = 0x04;
const GENERIC_DESKTOP_GAMEPAD: u16 = 0x05;
const GENERIC_DESKTOP_KEYBOARD: u16 = 0x06;
const GENERIC_DESKTOP_KEYPAD: u16 = 0x07;
const GENERIC_DESKTOP_MULTI_AXIS: u16 = 0x08;
const GENERIC_DESKTOP_SYSTEM_CONTROL: u16 = 0x80;
/// Generic Desktop system controls an input may carry: power down, sleep,
/// wake, the system menus and restarts (`0x81..=0x8F`), dock, setup,
/// debugger breaks, mute and hibernate, and the display controls
/// (`0xA0..=0xB7`).
const SYSTEM_CONTROL_INPUTS: [std::ops::RangeInclusive<u16>; 2] = [0x81..=0x8F, 0xA0..=0xB7];
const USB_CLASS_AUDIO: u8 = 0x01;
const USB_CLASS_HID: u8 = 0x03;
const USB_CLASS_APPLICATION_SPECIFIC: u8 = 0xFE;
const USB_SUBCLASS_DFU: u8 = 0x01;
const USB_CLASS_VENDOR: u8 = 0xFF;
/// Xbox One and Series control interface (GIP).
const XBOX_GIP: (u8, u8, u8) = (0xFF, 0x47, 0xD0);
/// Xbox 360 control interface (XUSB).
const XBOX_XUSB: (u8, u8, u8) = (0xFF, 0x5D, 0x01);

/// Most entries in one of the policy's lists.
pub const MAX_HID_FORWARD_RULES: usize = 64;
/// Most USB devices a Pier carries at once over the bridge, and the most one
/// connection offers: a resource bound (each device holds a virtual host
/// controller port, a helper process and a seat rule), not a product limit.
/// The default of `usb.hid_devices.max_devices`, and its ceiling.
pub const MAX_HID_FORWARD_DEVICES: u8 = 16;

/// The session input a device would duplicate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum InputPathKind {
    /// A pen digitizer that is not admitted as a Native tablet.
    Pen,
    /// A keyboard or keypad, or key inputs.
    Keyboard,
    /// Power, sleep, wake and the other system controls.
    SystemControl,
    /// A mouse or pointer.
    Pointer,
}

impl Display for InputPathKind {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Pen => "a pen",
            Self::Keyboard => "a keyboard",
            Self::SystemControl => "a system control",
            Self::Pointer => "a pointer",
        })
    }
}

/// What a forwarded HID device is, as an administrator names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AdmittedHidClass {
    /// Joystick or game pad (Generic Desktop `0x04`, `0x05`), or a
    /// Simulation or Game Controls collection: `game_controller`.
    GameController,
    /// Multi-axis controller (Generic Desktop `0x08`), a 3D mouse:
    /// `multi_axis`.
    MultiAxis,
    /// Consumer control (page `0x0C`): `consumer`.
    Consumer,
    /// Vendor-defined (`0xFF00`–`0xFFFF`), a colour panel or button box:
    /// `vendor`.
    Vendor,
}

impl AdmittedHidClass {
    /// Every class, in policy order.
    pub const ALL: [Self; 4] = [
        Self::GameController,
        Self::MultiAxis,
        Self::Consumer,
        Self::Vendor,
    ];

    /// The name an administrator writes in `usb.hid_devices`.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::GameController => "game_controller",
            Self::MultiAxis => "multi_axis",
            Self::Consumer => "consumer",
            Self::Vendor => "vendor",
        }
    }

    /// Parses [`Self::token`].
    #[must_use]
    pub fn from_token(token: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|class| class.token() == token)
    }
}

/// A device the classifier admits for forwarding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedHidDevice {
    classes: Vec<AdmittedHidClass>,
}

impl AdmittedHidDevice {
    /// Its classes, each once, in policy order.
    #[must_use]
    pub fn classes(&self) -> &[AdmittedHidClass] {
        &self.classes
    }
}

/// An absolute X or Y in a digitizer or pointer collection that a host may
/// divide by zero on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PositionAxisFault {
    /// Interface whose descriptor declares it.
    pub interface: u8,
    /// Usage page of the application collection.
    pub usage_page: u16,
    /// Usage of the application collection.
    pub usage: u16,
    /// Generic Desktop usage of the axis (`0x30` X, `0x31` Y).
    pub axis: u16,
    /// What is wrong with it.
    pub defect: PositionAxisDefect,
}

impl Display for PositionAxisFault {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "interface {}: the {} axis of collection {:#06x}:{:#04x}: {}",
            self.interface,
            if self.axis == 0x30 { "X" } else { "Y" },
            self.usage_page,
            self.usage,
            self.defect
        )
    }
}

/// Why a device is never forwarded, nor bridged as a tablet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HidRefusal {
    /// The device-level class is not per-interface, HID or an interface
    /// association.
    DeviceClass(u8),
    /// An interface of a class that is never forwarded (storage, video,
    /// hub, smart card, communications, wireless…).
    Interface(RawInterface),
    /// An Xbox control interface (GIP or XUSB): not HID. Whether to admit it
    /// is an open decision (ADR 0030 §17).
    XboxController {
        /// Its interface number.
        interface: u8,
    },
    /// Only vendor, firmware-update or audio interfaces: nothing HID to
    /// forward.
    NoHidInterface,
    /// The report descriptors break a bound (none, too many, duplicated, one
    /// or all too large).
    Bounds(HardUsbTabletDenial),
    /// A report descriptor cannot be parsed with bounds.
    Malformed {
        /// Its interface.
        interface: u8,
        /// The parser's reason, when it gave one.
        error: Option<HidDescriptorError>,
    },
    /// The device or configuration descriptor cannot be read, or the HID
    /// view cannot be built.
    Configuration(HidViewError),
    /// A digitizer or pointer axis a host may divide by zero on.
    PositionAxis(PositionAxisFault),
    /// A touch or other digitizer that is not a pen.
    Digitizer {
        /// Its interface.
        interface: u8,
        /// Its usage.
        usage: u16,
    },
    /// A power device or battery system, which can shut a host down.
    PowerDevice {
        /// Its interface.
        interface: u8,
        /// Its usage page.
        usage_page: u16,
    },
    /// An application collection this classifier does not admit.
    Unrecognised {
        /// Its interface.
        interface: u8,
        /// Its usage page.
        usage_page: u16,
        /// Its usage.
        usage: u16,
    },
    /// A report descriptor with no application collection.
    NoCollection {
        /// Its interface.
        interface: u8,
    },
}

impl Display for HidRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeviceClass(class) => {
                write!(formatter, "device class {class:#04x} is never forwarded")
            }
            Self::Interface(raw) => write!(
                formatter,
                "interface {} is class {:02x}/{:02x}/{:02x}, which is never forwarded",
                raw.number, raw.class, raw.subclass, raw.protocol
            ),
            Self::XboxController { interface } => write!(
                formatter,
                "interface {interface} is an Xbox controller interface, which is not HID and \
                 not forwarded yet"
            ),
            Self::NoHidInterface => formatter.write_str("the device has no HID interface"),
            Self::Bounds(denial) => Display::fmt(denial, formatter),
            Self::Malformed { interface, error } => match error {
                Some(error) => write!(formatter, "interface {interface}: {error}"),
                None => write!(
                    formatter,
                    "interface {interface}: the HID report descriptor cannot be read"
                ),
            },
            Self::Configuration(error) => Display::fmt(error, formatter),
            Self::PositionAxis(fault) => {
                write!(formatter, "{fault}; a host could divide by zero on it")
            }
            Self::Digitizer { interface, usage } => write!(
                formatter,
                "interface {interface} is a digitizer ({usage:#04x}) without a pen"
            ),
            Self::PowerDevice {
                interface,
                usage_page,
            } => write!(
                formatter,
                "interface {interface} is a power device (page {usage_page:#06x})"
            ),
            Self::Unrecognised {
                interface,
                usage_page,
                usage,
            } => write!(
                formatter,
                "interface {interface} has a {usage_page:#06x}:{usage:#04x} collection, which \
                 is never forwarded"
            ),
            Self::NoCollection { interface } => write!(
                formatter,
                "interface {interface} declares no application collection"
            ),
        }
    }
}

impl std::error::Error for HidRefusal {}

/// What a bridged device is, and so which route it takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceAdmission {
    /// The session's own input: never forwarded.
    InputPath(InputPathKind),
    /// A pen tablet for Native tablet, exactly as
    /// [`crate::authorize_hard_usb_tablet`] decides.
    Tablet(Box<PenTabletProfile>),
    /// A HID device that may be forwarded.
    AdmittedHid(AdmittedHidDevice),
    /// Never bridged.
    Refused(HidRefusal),
}

impl DeviceAdmission {
    /// The admitted device, when it may be forwarded.
    #[must_use]
    pub const fn forwardable(&self) -> Option<&AdmittedHidDevice> {
        match self {
            Self::AdmittedHid(device) => Some(device),
            _ => None,
        }
    }
}

/// Whether a collection is one a host pointer stack takes: a digitizer (the
/// Digitizers page or its vendor mirror) or a Generic Desktop pointer or
/// mouse.
#[must_use]
pub const fn is_pointer_like(usage_page: u16, usage: u16) -> bool {
    usage_page == USAGE_PAGE_DIGITIZER
        || usage_page == USAGE_PAGE_VENDOR_DIGITIZER
        || (usage_page == USAGE_PAGE_GENERIC_DESKTOP
            && matches!(usage, GENERIC_DESKTOP_POINTER | GENERIC_DESKTOP_MOUSE))
}

/// The first position axis in a digitizer or pointer collection of
/// `descriptor` that a host may divide by zero on; with
/// `require_declared_extent`, an undeclared physical extent counts too.
///
/// # Errors
///
/// Returns [`HidDescriptorError`] for a malformed or oversized descriptor.
pub fn position_axis_fault(
    interface: u8,
    descriptor: &[u8],
    require_declared_extent: bool,
) -> Result<Option<PositionAxisFault>, HidDescriptorError> {
    let summary = parse_report_descriptor(descriptor)?;
    Ok(summary
        .collections
        .iter()
        .filter(|collection| is_pointer_like(collection.usage_page, collection.usage))
        .find_map(|collection| {
            let found = collection.position.unsafe_axis.or_else(|| {
                require_declared_extent
                    .then_some(collection.position.undeclared_axis)
                    .flatten()
                    .map(|axis| (axis, PositionAxisDefect::UndeclaredPhysicalExtent))
            })?;
            Some(PositionAxisFault {
                interface,
                usage_page: collection.usage_page,
                usage: collection.usage,
                axis: found.0,
                defect: found.1,
            })
        }))
}

enum CollectionVerdict {
    Input(InputPathKind),
    Refuse(HidRefusal),
    Admit(AdmittedHidClass),
}

fn collection_verdict(
    interface: u8,
    page: u16,
    usage: u16,
    class: CollectionClass,
) -> CollectionVerdict {
    use CollectionVerdict::{Admit, Input, Refuse};
    match page {
        USAGE_PAGE_DIGITIZER | USAGE_PAGE_VENDOR_DIGITIZER => match class {
            CollectionClass::Pen | CollectionClass::VendorDigitizer => Input(InputPathKind::Pen),
            _ => Refuse(HidRefusal::Digitizer { interface, usage }),
        },
        USAGE_PAGE_GENERIC_DESKTOP => match usage {
            GENERIC_DESKTOP_POINTER | GENERIC_DESKTOP_MOUSE => Input(InputPathKind::Pointer),
            GENERIC_DESKTOP_KEYBOARD | GENERIC_DESKTOP_KEYPAD => Input(InputPathKind::Keyboard),
            GENERIC_DESKTOP_SYSTEM_CONTROL => Input(InputPathKind::SystemControl),
            GENERIC_DESKTOP_JOYSTICK | GENERIC_DESKTOP_GAMEPAD => {
                Admit(AdmittedHidClass::GameController)
            }
            GENERIC_DESKTOP_MULTI_AXIS => Admit(AdmittedHidClass::MultiAxis),
            _ => Refuse(HidRefusal::Unrecognised {
                interface,
                usage_page: page,
                usage,
            }),
        },
        USAGE_PAGE_KEYBOARD => Input(InputPathKind::Keyboard),
        USAGE_PAGE_SIMULATION | USAGE_PAGE_GAME => Admit(AdmittedHidClass::GameController),
        USAGE_PAGE_CONSUMER => Admit(AdmittedHidClass::Consumer),
        USAGE_PAGE_POWER_DEVICE | USAGE_PAGE_BATTERY_SYSTEM => Refuse(HidRefusal::PowerDevice {
            interface,
            usage_page: page,
        }),
        page if page >= USAGE_PAGE_VENDOR_DEFINED_MIN => Admit(AdmittedHidClass::Vendor),
        _ => Refuse(HidRefusal::Unrecognised {
            interface,
            usage_page: page,
            usage,
        }),
    }
}

/// The session input a key or system-control *input* duplicates, whatever
/// collection it sits in.
fn input_field_path(page: u16, first: u16, last: u16) -> Option<InputPathKind> {
    if page == USAGE_PAGE_KEYBOARD {
        return Some(InputPathKind::Keyboard);
    }
    (page == USAGE_PAGE_GENERIC_DESKTOP
        && SYSTEM_CONTROL_INPUTS
            .iter()
            .any(|range| first <= *range.end() && *range.start() <= last))
    .then_some(InputPathKind::SystemControl)
}

const fn is_controller_collection(collection: &TopLevelCollection) -> bool {
    collection.usage_page == USAGE_PAGE_GENERIC_DESKTOP
        && matches!(
            collection.usage,
            GENERIC_DESKTOP_JOYSTICK | GENERIC_DESKTOP_GAMEPAD | GENERIC_DESKTOP_MULTI_AXIS
        )
}

/// The session input a collection's *contents* duplicate, whatever its own
/// usage: a physical or logical Keyboard or Keypad anywhere, and a physical
/// or logical Pointer or Mouse, or relative X, Y or Wheel motion, outside a
/// joystick, game pad or multi-axis controller. Linux makes a mouse or
/// keyboard of such a collection inside any application (a physical
/// Pointer qualifies the device for `hid-input`, and its buttons become
/// mouse buttons).
fn nested_input_path(collection: &TopLevelCollection) -> Option<InputPathKind> {
    match collection.nested_input_usage {
        Some(GENERIC_DESKTOP_KEYBOARD | GENERIC_DESKTOP_KEYPAD) => {
            return Some(InputPathKind::Keyboard);
        }
        Some(_) if !is_controller_collection(collection) => return Some(InputPathKind::Pointer),
        _ => {}
    }
    (collection.relative_motion_usage.is_some() && !is_controller_collection(collection))
        .then_some(InputPathKind::Pointer)
}

/// Whether a host's pointer stack would take this collection: a digitizer
/// or pointer application, or pointer contents (a nested Pointer or Mouse,
/// relative motion) outside a game controller.
#[must_use]
pub(crate) fn is_pointer_collection(collection: &TopLevelCollection) -> bool {
    is_pointer_like(collection.usage_page, collection.usage)
        || matches!(nested_input_path(collection), Some(InputPathKind::Pointer))
}

fn classify_collections(claims: &[InterfaceReportDescriptor]) -> DeviceAdmission {
    let mut input_path: Option<InputPathKind> = None;
    let mut refusal: Option<HidRefusal> = None;
    let mut classes = BTreeSet::new();
    for claim in claims {
        let interface = claim.interface;
        let (summary, inputs) = match parse_with_inputs(&claim.descriptor) {
            Ok(parsed) => parsed,
            Err(error) => {
                return DeviceAdmission::Refused(HidRefusal::Malformed {
                    interface,
                    error: Some(error),
                });
            }
        };
        if summary.collections.is_empty() {
            refusal.get_or_insert(HidRefusal::NoCollection { interface });
        }
        for collection in &summary.collections {
            match collection_verdict(
                interface,
                collection.usage_page,
                collection.usage,
                collection.class,
            ) {
                CollectionVerdict::Input(kind) => {
                    input_path = Some(input_path.map_or(kind, |earlier| earlier.min(kind)));
                }
                CollectionVerdict::Refuse(reason) => {
                    refusal.get_or_insert(reason);
                }
                CollectionVerdict::Admit(class) => {
                    classes.insert(class);
                }
            }
            if let Some(kind) = nested_input_path(collection) {
                input_path = Some(input_path.map_or(kind, |earlier| earlier.min(kind)));
            }
        }
        for input in inputs {
            if let Some(kind) = input_field_path(input.page, input.first, input.last) {
                input_path = Some(input_path.map_or(kind, |earlier| earlier.min(kind)));
            }
        }
    }
    if let Some(kind) = input_path {
        return DeviceAdmission::InputPath(kind);
    }
    if let Some(reason) = refusal {
        return DeviceAdmission::Refused(reason);
    }
    DeviceAdmission::AdmittedHid(AdmittedHidDevice {
        classes: classes.into_iter().collect(),
    })
}

fn first_position_axis_fault(
    claims: &[InterfaceReportDescriptor],
) -> Result<Option<PositionAxisFault>, HidRefusal> {
    for claim in claims {
        match position_axis_fault(claim.interface, &claim.descriptor, false) {
            Ok(Some(fault)) => return Ok(Some(fault)),
            Ok(None) => {}
            Err(error) => {
                return Err(HidRefusal::Malformed {
                    interface: claim.interface,
                    error: Some(error),
                });
            }
        }
    }
    Ok(None)
}

/// Classifies a device from the facts a Pier receives: its device-level
/// class and every HID interface's report descriptor.
///
/// A pen tablet is decided by [`crate::authorize_hard_usb_tablet`] exactly as
/// before; only a position axis a host may divide by zero on now refuses
/// one. Everything that is not a tablet is classified by its collections and
/// inputs.
#[must_use]
pub fn classify_claimed_device(
    device_class: u8,
    claims: &[InterfaceReportDescriptor],
) -> DeviceAdmission {
    let denial = match authorize_hard_usb_tablet(device_class, claims) {
        Ok(profile) => {
            return match first_position_axis_fault(claims) {
                Ok(None) => DeviceAdmission::Tablet(Box::new(profile)),
                Ok(Some(fault)) => DeviceAdmission::Refused(HidRefusal::PositionAxis(fault)),
                Err(refusal) => DeviceAdmission::Refused(refusal),
            };
        }
        Err(denial) => denial,
    };
    match denial {
        HardUsbTabletDenial::DeviceClass(class) => {
            return DeviceAdmission::Refused(HidRefusal::DeviceClass(class));
        }
        HardUsbTabletDenial::NotPenTablet(NotPenTablet::Malformed(error)) => {
            let interface = claims
                .iter()
                .find(|claim| parse_report_descriptor(&claim.descriptor).is_err())
                .map_or(0, |claim| claim.interface);
            return DeviceAdmission::Refused(HidRefusal::Malformed {
                interface,
                error: Some(error),
            });
        }
        HardUsbTabletDenial::NotPenTablet(
            NotPenTablet::NoDescriptors | NotPenTablet::TooManyDescriptors,
        )
        | HardUsbTabletDenial::NoDescriptors
        | HardUsbTabletDenial::TooManyDescriptors
        | HardUsbTabletDenial::DuplicateInterface(_)
        | HardUsbTabletDenial::DescriptorTooLarge(_)
        | HardUsbTabletDenial::DescriptorsTooLarge { .. } => {
            return DeviceAdmission::Refused(HidRefusal::Bounds(denial));
        }
        HardUsbTabletDenial::NotPenTablet(_) | HardUsbTabletDenial::ForwardsNonPenInput { .. } => {}
    }
    classify_collections(claims)
}

/// A device classified where it is held, with what the host is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedClassification {
    /// What the device is.
    pub admission: DeviceAdmission,
    /// For an admitted device, the view the host sees.
    pub view: Option<HidView>,
    /// The report descriptors to claim, in the host's interface numbering:
    /// for a tablet the claims as read, for an admitted device the view's.
    pub host_claims: Vec<InterfaceReportDescriptor>,
}

impl CapturedClassification {
    fn refused(reason: HidRefusal) -> Self {
        Self {
            admission: DeviceAdmission::Refused(reason),
            view: None,
            host_claims: Vec::new(),
        }
    }
}

const fn is_xbox_interface(raw: RawInterface) -> bool {
    let triple = (raw.class, raw.subclass, raw.protocol);
    (triple.0 == XBOX_GIP.0 && triple.1 == XBOX_GIP.1 && triple.2 == XBOX_GIP.2)
        || (triple.0 == XBOX_XUSB.0 && triple.1 == XBOX_XUSB.1 && triple.2 == XBOX_XUSB.2)
}

/// Interfaces the HID view hides rather than refusing the device: vendor
/// interfaces, firmware update (DFU) and audio (a game pad's speaker and
/// microphone).
const fn is_hideable(raw: RawInterface) -> bool {
    raw.class == USB_CLASS_VENDOR
        || raw.class == USB_CLASS_AUDIO
        || (raw.class == USB_CLASS_APPLICATION_SPECIFIC && raw.subclass == USB_SUBCLASS_DFU)
}

/// Classifies a device where it is held, from its own device and
/// configuration descriptors and the report descriptor of every HID
/// interface (`claims`, in the device's numbering), and builds the
/// [`HidView`] for an admitted device.
///
/// Xbox control interfaces refuse the device; vendor, DFU and audio
/// interfaces are hidden; any other non-HID interface refuses it.
#[must_use]
pub fn classify_captured_device(
    device: &[u8],
    configuration: &[u8],
    claims: &[InterfaceReportDescriptor],
    numbering: InterfaceNumbering,
) -> CapturedClassification {
    let Some(&device_class) = device.get(4).filter(|_| device.len() == 18) else {
        return CapturedClassification::refused(HidRefusal::Configuration(
            HidViewError::DeviceDescriptor,
        ));
    };
    let layout = match ConfigurationLayout::parse(configuration) {
        Ok(layout) => layout,
        Err(error) => return CapturedClassification::refused(HidRefusal::Configuration(error)),
    };
    if let Some(raw) = layout.interfaces().find(|raw| is_xbox_interface(*raw)) {
        return CapturedClassification::refused(HidRefusal::XboxController {
            interface: raw.number,
        });
    }
    if authorize_hard_usb_tablet(device_class, claims).is_ok() {
        return CapturedClassification {
            admission: classify_claimed_device(device_class, claims),
            view: None,
            host_claims: claims.to_vec(),
        };
    }
    if !matches!(device_class, 0x00 | 0x03) && device[4..7] != [0xEF, 0x02, 0x01] {
        return CapturedClassification::refused(HidRefusal::DeviceClass(device_class));
    }
    let mut keep = BTreeSet::new();
    let mut hidden = BTreeSet::new();
    for raw in layout.interfaces() {
        if raw.class == USB_CLASS_HID {
            keep.insert(raw.number);
        } else if is_hideable(raw) {
            hidden.insert(raw.number);
        } else {
            return CapturedClassification::refused(HidRefusal::Interface(raw));
        }
    }
    if let Some(raw) = layout
        .interfaces()
        .find(|raw| keep.contains(&raw.number) && hidden.contains(&raw.number))
    {
        return CapturedClassification::refused(HidRefusal::Interface(raw));
    }
    if keep.is_empty() {
        return CapturedClassification::refused(HidRefusal::NoHidInterface);
    }
    let view = match HidView::build(device, configuration, &keep, numbering) {
        Ok(view) => view,
        // Keyboards, pointers and pens are named as such even when the
        // view could not be built for them: that is the reason that holds.
        Err(error @ HidViewError::SuperSpeed(_)) => {
            let admission = match classify_claimed_device(0x00, claims) {
                DeviceAdmission::Tablet(_) => DeviceAdmission::InputPath(InputPathKind::Pen),
                admission @ DeviceAdmission::InputPath(_) => admission,
                _ => DeviceAdmission::Refused(HidRefusal::Configuration(error)),
            };
            return CapturedClassification {
                admission,
                view: None,
                host_claims: Vec::new(),
            };
        }
        Err(error) => return CapturedClassification::refused(HidRefusal::Configuration(error)),
    };
    let host_claims = match view.host_claims(claims) {
        Ok(claims) => claims,
        Err(error) => return CapturedClassification::refused(HidRefusal::Configuration(error)),
    };
    match classify_claimed_device(view.device_class(), &host_claims) {
        // A tablet that only the view made one is not today's tablet: pens
        // are never forwarded.
        DeviceAdmission::Tablet(_) => CapturedClassification {
            admission: DeviceAdmission::InputPath(InputPathKind::Pen),
            view: None,
            host_claims: Vec::new(),
        },
        admission @ DeviceAdmission::AdmittedHid(_) => CapturedClassification {
            admission,
            view: Some(view),
            host_claims,
        },
        admission => CapturedClassification {
            admission,
            view: None,
            host_claims: Vec::new(),
        },
    }
}

/// One entry of an allow or deny list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidForwardRule {
    /// Every device of a class: `game_controller`, `multi_axis`,
    /// `consumer`, `vendor`.
    Class(AdmittedHidClass),
    /// One product, `vvvv:pppp`, or every product of a vendor, `vvvv:*`
    /// (four hexadecimal digits each).
    Device {
        /// USB vendor id.
        vendor_id: u16,
        /// USB product id; `None` for every product of the vendor.
        product_id: Option<u16>,
    },
}

impl HidForwardRule {
    fn matches(self, vendor_id: u16, product_id: u16, classes: &[AdmittedHidClass]) -> bool {
        match self {
            Self::Class(class) => classes.contains(&class),
            Self::Device {
                vendor_id: vendor,
                product_id: product,
            } => vendor == vendor_id && product.is_none_or(|product| product == product_id),
        }
    }
}

impl Display for HidForwardRule {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Class(class) => formatter.write_str(class.token()),
            Self::Device {
                vendor_id,
                product_id: Some(product_id),
            } => write!(formatter, "{vendor_id:04x}:{product_id:04x}"),
            Self::Device {
                vendor_id,
                product_id: None,
            } => write!(formatter, "{vendor_id:04x}:*"),
        }
    }
}

fn hex_id(text: &str) -> Option<u16> {
    (text.len() == 4 && text.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| u16::from_str_radix(text, 16).ok())
        .flatten()
}

impl FromStr for HidForwardRule {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if let Some(class) = AdmittedHidClass::from_token(text) {
            return Ok(Self::Class(class));
        }
        let (vendor, product) = text.split_once(':').ok_or(())?;
        Ok(Self::Device {
            vendor_id: hex_id(vendor).ok_or(())?,
            product_id: match product {
                "*" => None,
                product => Some(hex_id(product).ok_or(())?),
            },
        })
    }
}

/// Why `usb.hid_devices` was refused at load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HidForwardPolicyError {
    /// `allow` is present and names nothing, so it would forward nothing;
    /// leave `allow` out to forward every admitted device, or set
    /// `enabled` to `false` to turn forwarding off.
    EmptyAllow,
    /// A list holds more than [`MAX_HID_FORWARD_RULES`] entries.
    TooManyRules(&'static str),
    /// An entry is neither a class nor `vvvv:pppp` or `vvvv:*`.
    Entry {
        /// `allow` or `deny`.
        list: &'static str,
        /// The entry as written, cut to 32 characters.
        entry: String,
    },
    /// `max_devices` is outside `1..=MAX_HID_FORWARD_DEVICES`.
    MaxDevices(u64),
}

impl Display for HidForwardPolicyError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyAllow => formatter.write_str(
                "usb.hid_devices.allow names no device or class; leave allow out to forward \
                 every admitted device, or set usb.hid_devices.enabled to false to turn device \
                 forwarding off",
            ),
            Self::TooManyRules(list) => write!(
                formatter,
                "usb.hid_devices.{list} has more than {MAX_HID_FORWARD_RULES} entries"
            ),
            Self::Entry { list, entry } => write!(
                formatter,
                "usb.hid_devices.{list}: \"{entry}\" is not game_controller, multi_axis, \
                 consumer, vendor, vvvv:pppp or vvvv:*"
            ),
            Self::MaxDevices(value) => write!(
                formatter,
                "usb.hid_devices.max_devices is {value}; it must be 1 to {MAX_HID_FORWARD_DEVICES}"
            ),
        }
    }
}

impl std::error::Error for HidForwardPolicyError {}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct HidForwardPolicyFile {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allow: Option<Vec<String>>,
    #[serde(default)]
    deny: Vec<String>,
    #[serde(default)]
    max_devices: Option<u64>,
}

impl From<HidForwardPolicy> for HidForwardPolicyFile {
    fn from(policy: HidForwardPolicy) -> Self {
        let text = |rules: &[HidForwardRule]| rules.iter().map(ToString::to_string).collect();
        Self {
            enabled: Some(policy.enabled),
            allow: policy.allow.as_deref().map(text),
            deny: text(&policy.deny),
            max_devices: Some(u64::from(policy.max_devices)),
        }
    }
}

/// The administrator's device-forwarding policy, `usb.hid_devices` in
/// `pier.json`. Absent: forwarding is **on** for every device the
/// classifier admits ([`Self::default`]); nothing needs to be set up.
///
/// A device is forwarded only when the classifier admits it
/// ([`DeviceAdmission::AdmittedHid`]), the policy is `enabled`, no `deny`
/// entry matches it, and, when `allow` is written, an `allow` entry names
/// its id or every one of its classes. Keyboards, mice, pens and refused
/// devices cannot be allowed: they never reach the policy.
/// It serializes back to the same shape, so a Pier can hand the effective
/// policy to another of its processes.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "HidForwardPolicyFile", into = "HidForwardPolicyFile")]
pub struct HidForwardPolicy {
    enabled: bool,
    /// `None`: every admitted class.
    allow: Option<Vec<HidForwardRule>>,
    deny: Vec<HidForwardRule>,
    max_devices: u8,
}

impl Default for HidForwardPolicy {
    /// Forwarding on, every admitted device, nothing denied, up to
    /// [`MAX_HID_FORWARD_DEVICES`] at once.
    fn default() -> Self {
        Self {
            enabled: true,
            allow: None,
            deny: Vec::new(),
            max_devices: MAX_HID_FORWARD_DEVICES,
        }
    }
}

impl TryFrom<HidForwardPolicyFile> for HidForwardPolicy {
    type Error = HidForwardPolicyError;

    fn try_from(file: HidForwardPolicyFile) -> Result<Self, Self::Error> {
        let rules = |list: &'static str, entries: &[String]| {
            if entries.len() > MAX_HID_FORWARD_RULES {
                return Err(HidForwardPolicyError::TooManyRules(list));
            }
            entries
                .iter()
                .map(|entry| {
                    entry.trim().to_ascii_lowercase().parse().map_err(|()| {
                        HidForwardPolicyError::Entry {
                            list,
                            entry: entry.chars().take(32).collect(),
                        }
                    })
                })
                .collect::<Result<Vec<_>, _>>()
        };
        let allow = file
            .allow
            .as_deref()
            .map(|entries| rules("allow", entries))
            .transpose()?;
        let deny = rules("deny", &file.deny)?;
        if allow.as_ref().is_some_and(Vec::is_empty) {
            return Err(HidForwardPolicyError::EmptyAllow);
        }
        let max_devices = match file.max_devices {
            None => MAX_HID_FORWARD_DEVICES,
            Some(value) => u8::try_from(value)
                .ok()
                .filter(|value| (1..=MAX_HID_FORWARD_DEVICES).contains(value))
                .ok_or(HidForwardPolicyError::MaxDevices(value))?,
        };
        Ok(Self {
            enabled: file.enabled.unwrap_or(true),
            allow,
            deny,
            max_devices,
        })
    }
}

impl HidForwardPolicy {
    /// The policy for `usb.hid_devices` as configured: the written one, or
    /// [`Self::default`] (on) when the key is absent.
    #[must_use]
    pub fn resolve(configured: Option<&Self>) -> Self {
        configured.cloned().unwrap_or_default()
    }

    /// Whether forwarding is on (`enabled`, default `true`).
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }

    /// The `allow` entries; `None` when `allow` is not written (every
    /// admitted class is allowed).
    #[must_use]
    pub fn allow(&self) -> Option<&[HidForwardRule]> {
        self.allow.as_deref()
    }

    /// The `deny` entries.
    #[must_use]
    pub fn deny(&self) -> &[HidForwardRule] {
        &self.deny
    }

    /// Most forwarded devices attached at once on this Pier (default and
    /// ceiling [`MAX_HID_FORWARD_DEVICES`]).
    #[must_use]
    pub const fn max_devices(&self) -> u8 {
        self.max_devices
    }

    /// Whether the policy forwards this admitted device.
    ///
    /// # Errors
    ///
    /// Returns [`ForwardRefusal::Disabled`], [`ForwardRefusal::Denied`] or
    /// [`ForwardRefusal::NotAllowed`].
    pub fn decide(
        &self,
        vendor_id: u16,
        product_id: u16,
        device: &AdmittedHidDevice,
    ) -> Result<(), ForwardRefusal> {
        if !self.enabled {
            return Err(ForwardRefusal::Disabled);
        }
        if let Some(rule) = self
            .deny
            .iter()
            .find(|rule| rule.matches(vendor_id, product_id, &device.classes))
        {
            return Err(ForwardRefusal::Denied(*rule));
        }
        let Some(allow) = self.allow.as_deref() else {
            return Ok(());
        };
        let named = allow.iter().any(|rule| {
            matches!(rule, HidForwardRule::Device { .. })
                && rule.matches(vendor_id, product_id, &device.classes)
        });
        let every_class = !device.classes.is_empty()
            && device
                .classes
                .iter()
                .all(|class| allow.contains(&HidForwardRule::Class(*class)));
        if named || every_class {
            Ok(())
        } else {
            Err(ForwardRefusal::NotAllowed)
        }
    }
}

/// How a Pier brings a forwarded device into the desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardRoute {
    /// The Linux Pier: the shared USB/IP server into the in-tree `vhci-hcd`,
    /// on the session's seat.
    LinuxVhci,
    /// The Windows Pier: the shared USB/IP server into an
    /// operator-installed USB/IP client. The device is machine-wide and
    /// Windows' pointer stack divides by a digitizer's physical extent, so
    /// this route presents no digitizer or pointer.
    WindowsUsbip,
    /// The macOS Pier: an `IOHIDUserDevice` per HID interface.
    MacosHidUserDevice,
}

impl ForwardRoute {
    /// Which interfaces of a forwarded device this route presents.
    #[must_use]
    pub const fn publish_policy(self) -> HidPublishPolicy {
        match self {
            Self::LinuxVhci => HidPublishPolicy::AllAuthorized,
            Self::WindowsUsbip => HidPublishPolicy::NoPointers,
            Self::MacosHidUserDevice => HidPublishPolicy::GameAndVendorOnly,
        }
    }
}

/// Why a Pier does not forward a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardRefusal {
    /// A pen tablet: it takes Native tablet's own route.
    Tablet,
    /// The session's own input.
    InputPath(InputPathKind),
    /// Refused by the classifier.
    Refused(HidRefusal),
    /// The Deck did not offer `usb_hid_forward_v1`.
    DeckWithoutForwarding,
    /// `usb.hid_devices.enabled` is `false`: forwarding is off on this
    /// Pier.
    Disabled,
    /// A `deny` entry matches the device.
    Denied(HidForwardRule),
    /// No `allow` entry names the device or all of its classes.
    NotAllowed,
    /// `max_devices` are attached already.
    TooManyDevices {
        /// The administrator's limit.
        max: u8,
    },
    /// The route presents no such interface.
    Route {
        /// The interface (host numbering).
        interface: u8,
        /// Why.
        refusal: PublishRefusal,
    },
}

impl Display for ForwardRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tablet => formatter.write_str("pen tablets use Native tablet"),
            Self::InputPath(kind) => write!(
                formatter,
                "it is {kind}, which reaches the host through Arcen already"
            ),
            Self::Refused(reason) => Display::fmt(reason, formatter),
            Self::DeckWithoutForwarding => {
                formatter.write_str("this Deck does not forward devices")
            }
            Self::Disabled => formatter.write_str(
                "device forwarding is turned off on this host (usb.hid_devices.enabled is false \
                 in the Pier configuration)",
            ),
            Self::Denied(rule) => write!(
                formatter,
                "the host's administrator denies \"{rule}\" (usb.hid_devices.deny)"
            ),
            Self::NotAllowed => formatter.write_str(
                "the host's administrator has not allowed this device (usb.hid_devices.allow)",
            ),
            Self::TooManyDevices { max } => write!(
                formatter,
                "{max} forwarded device(s) are attached already, the host's limit"
            ),
            Self::Route { interface, refusal } => {
                write!(formatter, "interface {interface}: {refusal}")
            }
        }
    }
}

impl std::error::Error for ForwardRefusal {}

/// What a Pier knows when a Deck asks it to forward a device.
#[derive(Debug, Clone, Copy)]
pub struct ForwardRequest<'a> {
    /// Claimed USB vendor id.
    pub vendor_id: u16,
    /// Claimed USB product id.
    pub product_id: u16,
    /// The classifier's outcome on the claims
    /// ([`classify_claimed_device`]).
    pub admission: &'a DeviceAdmission,
    /// The claims themselves, in the host's numbering.
    pub claims: &'a [InterfaceReportDescriptor],
    /// Whether the Deck's hello offered `usb_hid_forward_v1`.
    pub deck_forwards: bool,
    /// The effective `usb.hid_devices` ([`HidForwardPolicy::resolve`]).
    pub policy: &'a HidForwardPolicy,
    /// This Pier's route.
    pub route: ForwardRoute,
    /// Forwarded devices attached on this Pier now.
    pub attached: usize,
}

/// Decides whether a Pier forwards a device.
///
/// # Errors
///
/// Returns [`ForwardRefusal`]: the first of the classifier, the Deck's
/// capability, the administrator's policy and limit, and the route that
/// refuses it.
pub fn admit_forwarded_device(request: &ForwardRequest<'_>) -> Result<(), ForwardRefusal> {
    let device = match request.admission {
        DeviceAdmission::AdmittedHid(device) => device,
        DeviceAdmission::Tablet(_) => return Err(ForwardRefusal::Tablet),
        DeviceAdmission::InputPath(kind) => return Err(ForwardRefusal::InputPath(*kind)),
        DeviceAdmission::Refused(reason) => return Err(ForwardRefusal::Refused(reason.clone())),
    };
    if !request.deck_forwards {
        return Err(ForwardRefusal::DeckWithoutForwarding);
    }
    let policy = request.policy;
    policy.decide(request.vendor_id, request.product_id, device)?;
    if request.attached >= usize::from(policy.max_devices) {
        return Err(ForwardRefusal::TooManyDevices {
            max: policy.max_devices,
        });
    }
    let publish = request.route.publish_policy();
    for claim in request.claims {
        publishable(publish, &claim.descriptor).map_err(|refusal| ForwardRefusal::Route {
            interface: claim.interface,
            refusal,
        })?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "hid_admission_tests.rs"]
mod tests;
