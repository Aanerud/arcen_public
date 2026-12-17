// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Settings › USB forwarding's device list (ADR 0030 §6.1): every device
//! this Deck sees, with the shared classifier's outcome and whether it may
//! be ticked (this Deck's default for every host), and what happens to each
//! ticked one in a connection. The session's own Devices menu is
//! [`crate::session_devices`].
//!
//! A platform reports the devices it sees, each already classified
//! ([`arcen_usb_bridge::classify_claimed_device`]); this module decides the
//! wording and the rules (any number of devices, one pen tablet among them,
//! a tablet is forwarded only when ticked, a Pier that takes none). It
//! draws nothing.

use arcen_protocol::messages::{
    HostPlatform, ServerHelloMsg, TabletModeMsg, TabletModeResultMsg, UsbDeviceResultMsg,
    UsbHardDeviceMsg, UsbHidForward,
};
use arcen_usb_bridge::{
    AdmittedHidClass, DeckPlatform, DeviceAdmission, HidRefusal, HidViewError, InputPathKind,
};

/// The list's heading: "Devices on this Mac".
#[must_use]
pub fn device_list_title(platform: DeckPlatform) -> String {
    format!("Devices on {}", platform.this_computer())
}

/// The page's first line.
#[must_use]
pub fn usb_forwarding_intro(platform: DeckPlatform) -> String {
    format!(
        "Use a device on {} on the host. While you're connected, it works only there. \
         The host gets the same access as if it were plugged in there, so forward only \
         devices you'd plug into it.",
        platform.this_computer()
    )
}

/// The component group's heading.
pub const COMPONENT_HEADING: &str = "Arcen USB component";
/// The list's footer.
pub const DEVICE_LIST_FOOTER: &str =
    "During a session, the Devices menu changes them for that session only.";
/// The line under the list's heading once the component runs.
pub const DEVICE_LIST_LINE: &str =
    "Ticked devices move to the host when you connect, and come back when you disconnect.";
/// The prepare button on a device row (Windows: once per tablet model).
pub const PREPARE_DEVICE: &str = "Prepare this device…";
/// The retry button under a list that could not be read.
pub const TRY_AGAIN: &str = "Try again";
/// What a Deck without device forwarding shows on the page.
pub const NO_FORWARDING_IN_BUILD: &str = "This build has no USB forwarding.";
/// A row the Deck cannot forward because it is not on a cable.
const WIRELESS_NOTE: &str = "Connected by Bluetooth. Connect it with a cable to forward it.";
const INPUT_PATH_NOTE: &str = "Reaches the host through Input.";
const TABLET_NOTE: &str = "Your pen works without this. Forward the tablet for the host's own \
                           tablet driver, touch and keys.";
const XBOX_NOTE: &str = "Arcen doesn't forward Xbox controllers yet.";
const UNREADABLE_NOTE: &str = "Arcen can't read this device's description safely.";
const OTHER_KIND_NOTE: &str = "Arcen doesn't forward this kind of device.";
const CONNECTING: &str = "Connecting…";
const NEEDS_PREPARING: &str = "Needs preparing once, with an administrator.";
const PEN_INSTEAD: &str = "Your pen works as a pen instead.";

/// One ticked entry of [`ForwardChoice`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ForwardTick {
    /// The first pen tablet attached: a saved Native tablet from before
    /// the device list, resolved to that tablet's ids the first time the
    /// list sees one ([`ForwardChoice::resolve`]).
    FirstTablet,
    /// One device, by its USB ids and, when it has one, its serial number
    /// (so two identical pads are told apart). A tick without a serial
    /// number names every attached device with those ids.
    Device {
        vendor_id: u16,
        product_id: u16,
        serial: Option<String>,
        /// Whether the classifier admitted it as a pen tablet.
        tablet: bool,
    },
}

impl ForwardTick {
    /// The tick for `device`.
    #[must_use]
    pub fn of(device: &AttachedDevice) -> Self {
        Self::Device {
            vendor_id: device.vendor_id,
            product_id: device.product_id,
            serial: device.serial.clone(),
            tablet: matches!(device.admission, DeviceAdmission::Tablet(_)),
        }
    }

    /// Whether it is a pen tablet.
    #[must_use]
    pub const fn is_tablet(&self) -> bool {
        matches!(self, Self::FirstTablet | Self::Device { tablet: true, .. })
    }

    /// Whether `device` is this one: a tablet for [`Self::FirstTablet`];
    /// otherwise the ids, and the serial number when the tick has one (a
    /// tick saved without one, by a version 3 Deck or for a device that has
    /// none, names every device with those ids).
    #[must_use]
    pub fn matches(&self, device: &AttachedDevice) -> bool {
        match self {
            Self::FirstTablet => matches!(device.admission, DeviceAdmission::Tablet(_)),
            // The list reads serial numbers the way the tick was made, so a
            // listed device without one is another device.
            Self::Device { serial, .. } => {
                self.same_ids(device.vendor_id, device.product_id)
                    && serial
                        .as_deref()
                        .is_none_or(|ticked| device.serial.as_deref() == Some(ticked))
            }
        }
    }

    /// Whether a device a component captured, or a Pier answered for, is
    /// this one: its ids, and its serial number when both sides have one. A
    /// capture that carries no serial number (the components' hello does
    /// not yet) is unknown there, not another device.
    #[must_use]
    pub fn names(&self, vendor_id: u16, product_id: u16, serial: Option<&str>) -> bool {
        match self {
            Self::FirstTablet => true,
            Self::Device {
                serial: ticked_serial,
                ..
            } => {
                self.same_ids(vendor_id, product_id)
                    && match (ticked_serial.as_deref(), serial) {
                        (Some(ticked), Some(serial)) => ticked == serial,
                        _ => true,
                    }
            }
        }
    }

    fn same_ids(&self, vendor_id: u16, product_id: u16) -> bool {
        matches!(
            self,
            Self::Device { vendor_id: ticked_vendor, product_id: ticked_product, .. }
                if *ticked_vendor == vendor_id && *ticked_product == product_id
        )
    }

    /// The `settings.json` value of this tick.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::FirstTablet => serde_json::json!({ "first_tablet": true }),
            Self::Device {
                vendor_id,
                product_id,
                serial,
                tablet,
            } => {
                let mut value = serde_json::json!({
                    "vendor_id": vendor_id,
                    "product_id": product_id,
                    "tablet": tablet,
                });
                if let Some(serial) = serial {
                    value["serial"] = serde_json::Value::from(serial.as_str());
                }
                value
            }
        }
    }

    /// Reads [`Self::to_json`]'s value (a version 3 `usb_forward` too);
    /// `None` for anything else.
    #[must_use]
    pub fn from_json(value: &serde_json::Value) -> Option<Self> {
        if value
            .get("first_tablet")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            return Some(Self::FirstTablet);
        }
        let id = |key: &str| {
            value
                .get(key)
                .and_then(serde_json::Value::as_u64)
                .and_then(|id| u16::try_from(id).ok())
        };
        let serial = value
            .get("serial")
            .and_then(serde_json::Value::as_str)
            .filter(|serial| {
                let count = serial.chars().count();
                (1..=arcen_protocol::messages::MAX_USB_SERIAL_CHARS).contains(&count)
                    && !serial.chars().any(char::is_control)
            })
            .map(str::to_owned);
        Some(Self::Device {
            vendor_id: id("vendor_id")?,
            product_id: id("product_id")?,
            serial,
            tablet: value.get("tablet").and_then(serde_json::Value::as_bool) == Some(true),
        })
    }
}

/// Most devices one choice ticks: the bridge's resource bound
/// ([`arcen_usb_bridge::MAX_HID_FORWARD_DEVICES`]), not a product limit.
pub const MAX_TICKED_DEVICES: usize = arcen_usb_bridge::MAX_HID_FORWARD_DEVICES as usize;

/// What the user ticked, one set for every connection: any number of
/// devices up to [`MAX_TICKED_DEVICES`], at most one of them a pen tablet
/// (the pen has one route). Persisted as `usb_forward_devices` in
/// `settings.json`, with its first tick (the tablet's when there is one) as
/// the version 3 `usb_forward` an older Deck reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForwardChoice {
    ticks: Vec<ForwardTick>,
}

impl ForwardChoice {
    /// Nothing is forwarded; the pen uses Tablet support.
    #[must_use]
    pub const fn nothing() -> Self {
        Self { ticks: Vec::new() }
    }

    /// The first pen tablet attached ([`ForwardTick::FirstTablet`]).
    #[must_use]
    pub fn first_tablet() -> Self {
        Self::nothing().with(ForwardTick::FirstTablet)
    }

    /// One device by its ids.
    #[must_use]
    pub fn device(vendor_id: u16, product_id: u16, serial: Option<String>, tablet: bool) -> Self {
        Self::nothing().with(ForwardTick::Device {
            vendor_id,
            product_id,
            serial,
            tablet,
        })
    }

    /// The choice ticking `device` alone.
    #[must_use]
    pub fn of(device: &AttachedDevice) -> Self {
        Self::nothing().with(ForwardTick::of(device))
    }

    /// The choice with `tick` added: a tablet replaces the tablet ticked
    /// before, a tick already present stays once, and nothing is added past
    /// [`MAX_TICKED_DEVICES`].
    #[must_use]
    pub fn with(mut self, tick: ForwardTick) -> Self {
        if tick.is_tablet() {
            self.ticks.retain(|ticked| !ticked.is_tablet());
        }
        if !self.ticks.contains(&tick) && self.ticks.len() < MAX_TICKED_DEVICES {
            // The tablet first: it is the one a version 3 reader sees.
            if tick.is_tablet() {
                self.ticks.insert(0, tick);
            } else {
                self.ticks.push(tick);
            }
        }
        self
    }

    /// The choice without the ticks that name `device`.
    #[must_use]
    pub fn without(mut self, device: &AttachedDevice) -> Self {
        self.ticks.retain(|tick| !tick.matches(device));
        self
    }

    /// The choice without `tick`.
    #[must_use]
    pub fn without_tick(mut self, tick: &ForwardTick) -> Self {
        self.ticks.retain(|ticked| ticked != tick);
        self
    }

    /// The choice without its pen tablet.
    #[must_use]
    pub fn without_tablet(mut self) -> Self {
        self.ticks.retain(|tick| !tick.is_tablet());
        self
    }

    /// Every tick, the tablet's first.
    #[must_use]
    pub fn ticks(&self) -> &[ForwardTick] {
        &self.ticks
    }

    /// Whether nothing is ticked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ticks.is_empty()
    }

    /// The ticked pen tablet, if any.
    #[must_use]
    pub fn tablet(&self) -> Option<&ForwardTick> {
        self.ticks.iter().find(|tick| tick.is_tablet())
    }

    /// The ticked devices that are not pen tablets.
    pub fn devices(&self) -> impl Iterator<Item = &ForwardTick> {
        self.ticks.iter().filter(|tick| !tick.is_tablet())
    }

    /// Whether a pen tablet is ticked.
    #[must_use]
    pub fn is_tablet(&self) -> bool {
        self.tablet().is_some()
    }

    /// The tablet mode a connection asks for: the bridge for a ticked
    /// tablet, Tablet support otherwise (also while other devices are
    /// forwarded, ADR 0030 §6). Mouse compatibility is never asked for.
    #[must_use]
    pub fn tablet_mode(&self) -> TabletModeMsg {
        if self.is_tablet() {
            TabletModeMsg::UsbTabletBridge
        } else {
            TabletModeMsg::LocalTermination
        }
    }

    /// Whether `device` is ticked.
    #[must_use]
    pub fn matches(&self, device: &AttachedDevice) -> bool {
        self.ticks.iter().any(|tick| tick.matches(device))
    }

    /// [`ForwardTick::FirstTablet`] becomes the first tablet in `devices`,
    /// once one is attached; every other tick is kept.
    #[must_use]
    pub fn resolve(&self, devices: &[AttachedDevice]) -> Self {
        let mut resolved = Self::nothing();
        for tick in &self.ticks {
            let tick = match tick {
                ForwardTick::FirstTablet => devices
                    .iter()
                    .find(|device| tick.matches(device))
                    .map_or(ForwardTick::FirstTablet, ForwardTick::of),
                ForwardTick::Device { .. } => tick.clone(),
            };
            resolved = resolved.with(tick);
        }
        resolved
    }

    /// The version 3 `usb_forward` value an older Deck reads: the first
    /// tick (the tablet's when there is one); `None` for nothing.
    #[must_use]
    pub fn to_json(&self) -> Option<serde_json::Value> {
        self.ticks.first().map(ForwardTick::to_json)
    }

    /// The `usb_forward_devices` value: every tick.
    #[must_use]
    pub fn to_json_list(&self) -> serde_json::Value {
        serde_json::Value::Array(self.ticks.iter().map(ForwardTick::to_json).collect())
    }

    /// Reads [`Self::to_json_list`]'s array, or a version 3 `usb_forward`
    /// object (one tick); anything unreadable is left out.
    #[must_use]
    pub fn from_json(value: &serde_json::Value) -> Self {
        let mut choice = Self::nothing();
        match value {
            serde_json::Value::Array(ticks) => {
                for tick in ticks.iter().filter_map(ForwardTick::from_json) {
                    choice = choice.with(tick);
                }
            }
            single => {
                if let Some(tick) = ForwardTick::from_json(single) {
                    choice = choice.with(tick);
                }
            }
        }
        choice
    }
}

/// How a device reaches this Deck.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DeviceLink {
    /// A USB cable: the component can take it.
    #[default]
    Usb,
    /// Bluetooth: the components capture USB only.
    Wireless,
}

/// One device this Deck sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedDevice {
    /// Stable key while the device stays plugged in (its location).
    pub key: String,
    /// The name it gives itself, or the platform's.
    pub name: String,
    /// The shared classifier's outcome.
    pub admission: DeviceAdmission,
    /// Its USB vendor id.
    pub vendor_id: u16,
    /// Its USB product id.
    pub product_id: u16,
    /// Its serial number, when it has one and the platform read it.
    pub serial: Option<String>,
    /// How it is connected.
    pub link: DeviceLink,
    /// Whether it needs preparing once before the component can take it
    /// (Windows: a tablet model without its `WinUSB` package).
    pub needs_preparing: bool,
}

/// One HID interface a platform read unprivileged (macOS: the I/O
/// Registry's `IOHIDDevice` properties). Nothing is opened to read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidInterfaceFacts {
    pub vendor_id: u16,
    pub product_id: u16,
    /// The product name it publishes.
    pub name: Option<String>,
    /// Its transport as the system names it (`USB`, `Bluetooth`, `SPI`…).
    pub transport: Option<String>,
    /// Its serial number, when it publishes one.
    pub serial: Option<String>,
    /// Its verbatim HID report descriptor.
    pub report_descriptor: Vec<u8>,
}

/// The devices behind `interfaces`, one per vendor id, product id and
/// serial number, classified on all their report descriptors together. This computer's own
/// built-in devices (an internal keyboard or trackpad on a non-USB, non
/// wireless transport) are left out; a wireless one is listed, greyed.
#[must_use]
pub fn devices_from_hid_interfaces(interfaces: &[HidInterfaceFacts]) -> Vec<AttachedDevice> {
    let mut devices: Vec<(
        AttachedDevice,
        Vec<arcen_usb_bridge::InterfaceReportDescriptor>,
    )> = Vec::new();
    for facts in interfaces {
        let link = match facts.transport.as_deref().map(str::to_ascii_lowercase) {
            None => DeviceLink::Usb,
            Some(transport) if transport == "usb" => DeviceLink::Usb,
            Some(transport) if transport.starts_with("bluetooth") => DeviceLink::Wireless,
            Some(_) => continue,
        };
        if facts.vendor_id == 0 && facts.product_id == 0 {
            continue;
        }
        let serial = facts
            .serial
            .as_deref()
            .map(str::trim)
            .filter(|serial| {
                let count = serial.chars().count();
                (1..=arcen_protocol::messages::MAX_USB_SERIAL_CHARS).contains(&count)
                    && !serial.chars().any(char::is_control)
            })
            .map(str::to_owned);
        let key = match &serial {
            Some(serial) => format!("{:04x}:{:04x}:{serial}", facts.vendor_id, facts.product_id),
            None => format!("{:04x}:{:04x}", facts.vendor_id, facts.product_id),
        };
        let index = if let Some(index) = devices.iter().position(|(device, _)| device.key == key) {
            index
        } else {
            let name = facts
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map_or_else(
                    || format!("Device {:04X}:{:04X}", facts.vendor_id, facts.product_id),
                    str::to_owned,
                );
            devices.push((
                AttachedDevice {
                    key,
                    name,
                    admission: DeviceAdmission::Refused(HidRefusal::NoHidInterface),
                    vendor_id: facts.vendor_id,
                    product_id: facts.product_id,
                    serial,
                    link,
                    needs_preparing: false,
                },
                Vec::new(),
            ));
            devices.len() - 1
        };
        let claims = &mut devices[index].1;
        let interface = u8::try_from(claims.len()).unwrap_or(u8::MAX);
        claims.push(arcen_usb_bridge::InterfaceReportDescriptor {
            interface,
            descriptor: facts.report_descriptor.clone(),
        });
    }
    devices
        .into_iter()
        .map(|(mut device, claims)| {
            device.admission = arcen_usb_bridge::classify_claimed_device(0, &claims);
            device
        })
        .collect()
}

/// One top-level HID collection a platform found without reading its report
/// descriptor (the Windows Deck: a HID interface's usage page and usage),
/// and the USB device it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedHidCollection {
    /// The USB device's stable key while plugged in (its instance ID).
    pub key: String,
    pub vendor_id: u16,
    pub product_id: u16,
    /// The product name it publishes.
    pub name: Option<String>,
    /// Its serial number, when the platform read one.
    pub serial: Option<String>,
    /// The collection's usage page.
    pub usage_page: u16,
    /// The collection's usage.
    pub usage: u16,
}

/// The devices behind `collections`, one per key. A device with a pen
/// digitizer collection is listed as a tablet ([`scanned_tablet`]); any
/// other is classified by the shared classifier on its collections alone
/// (each as an application collection with no fields). The list only says
/// what to offer: the component classifies the descriptors it reads itself
/// before anything is forwarded.
#[must_use]
pub fn devices_from_collections(collections: &[ScannedHidCollection]) -> Vec<AttachedDevice> {
    let mut keys: Vec<&str> = Vec::new();
    for collection in collections {
        if !keys.contains(&collection.key.as_str()) {
            keys.push(&collection.key);
        }
    }
    keys.into_iter()
        .map(|key| {
            let mine: Vec<&ScannedHidCollection> = collections
                .iter()
                .filter(|collection| collection.key == key)
                .collect();
            let first = mine[0];
            let serial = first
                .serial
                .as_deref()
                .map(str::trim)
                .filter(|serial| arcen_usb_bridge::component_ipc::valid_serial(serial))
                .map(str::to_owned);
            let name = first
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned);
            if mine.iter().any(|collection| {
                arcen_usb_bridge::names_pen_digitizer(collection.usage_page, collection.usage)
            }) {
                let mut tablet =
                    scanned_tablet(key.to_owned(), first.vendor_id, first.product_id, false);
                tablet.serial = serial;
                if let Some(name) = name {
                    tablet.name = name;
                }
                return tablet;
            }
            let claims: Vec<arcen_usb_bridge::InterfaceReportDescriptor> = mine
                .iter()
                .zip(0_u8..)
                .map(
                    |(collection, interface)| arcen_usb_bridge::InterfaceReportDescriptor {
                        interface,
                        descriptor: collection_descriptor(collection.usage_page, collection.usage),
                    },
                )
                .collect();
            AttachedDevice {
                key: key.to_owned(),
                name: name.unwrap_or_else(|| {
                    format!("Device {:04X}:{:04X}", first.vendor_id, first.product_id)
                }),
                admission: arcen_usb_bridge::classify_claimed_device(0, &claims),
                vendor_id: first.vendor_id,
                product_id: first.product_id,
                serial,
                link: DeviceLink::Usb,
                needs_preparing: false,
            }
        })
        .collect()
}

/// An application collection with this usage page and usage, and no fields.
fn collection_descriptor(usage_page: u16, usage: u16) -> Vec<u8> {
    let [page_lo, page_hi] = usage_page.to_le_bytes();
    let [usage_lo, usage_hi] = usage.to_le_bytes();
    vec![
        0x06, page_lo, page_hi, 0x0A, usage_lo, usage_hi, 0xA1, 0x01, 0xC0,
    ]
}

/// A pen tablet a platform found without reading its report descriptors
/// (the Windows Deck's scan of HID collections that name a pen
/// digitizer). Listed as a tablet; the component decides admission on the
/// descriptors it reads itself when it takes the tablet.
#[must_use]
pub fn scanned_tablet(
    key: String,
    vendor_id: u16,
    product_id: u16,
    needs_preparing: bool,
) -> AttachedDevice {
    AttachedDevice {
        key,
        name: format!("Tablet {vendor_id:04X}:{product_id:04X}"),
        admission: DeviceAdmission::Tablet(Box::new(arcen_usb_bridge::PenTabletProfile {
            evidence: arcen_usb_bridge::PenTabletEvidence::DigitizerPen,
            capabilities: arcen_usb_bridge::PenCapabilities::default(),
        })),
        vendor_id,
        product_id,
        serial: None,
        link: DeviceLink::Usb,
        needs_preparing,
    }
}

/// What kind of device it is, in a word or two.
#[must_use]
pub fn device_kind(admission: &DeviceAdmission) -> &'static str {
    match admission {
        DeviceAdmission::Tablet(_) | DeviceAdmission::InputPath(InputPathKind::Pen) => "Pen tablet",
        DeviceAdmission::InputPath(InputPathKind::Keyboard) => "Keyboard",
        DeviceAdmission::InputPath(InputPathKind::Pointer) => "Mouse or pointer",
        DeviceAdmission::InputPath(InputPathKind::SystemControl) => "System controls",
        DeviceAdmission::AdmittedHid(device) => match device.classes().first() {
            Some(AdmittedHidClass::GameController) => "Game controller",
            Some(AdmittedHidClass::MultiAxis) => "3D mouse",
            Some(AdmittedHidClass::Consumer) => "Media keys",
            Some(AdmittedHidClass::Vendor) | None => "Control panel",
        },
        DeviceAdmission::Refused(reason) => refused_kind(reason),
    }
}

const fn class_kind(class: u8) -> &'static str {
    match class {
        0x01 => "Audio device",
        0x06 | 0x0E => "Camera",
        0x07 => "Printer",
        0x08 => "Storage",
        0x0B => "Smart card reader",
        _ => "USB device",
    }
}

const fn refused_kind(reason: &HidRefusal) -> &'static str {
    match reason {
        HidRefusal::DeviceClass(class) => class_kind(*class),
        HidRefusal::Interface(raw) => class_kind(raw.class),
        HidRefusal::XboxController { .. } => "Game controller",
        HidRefusal::Digitizer { .. } => "Touch screen",
        HidRefusal::PowerDevice { .. } => "Power supply",
        _ => "USB device",
    }
}

/// Why the classifier keeps a device, in the row's words; `None` for a
/// device that may be ticked.
#[must_use]
pub fn admission_note(admission: &DeviceAdmission) -> Option<&'static str> {
    match admission {
        DeviceAdmission::AdmittedHid(_) | DeviceAdmission::Tablet(_) => None,
        DeviceAdmission::InputPath(_) => Some(INPUT_PATH_NOTE),
        DeviceAdmission::Refused(reason) => Some(refusal_note(reason)),
    }
}

const fn class_note(class: u8) -> &'static str {
    match class {
        0x01 => "Arcen forwards controllers and tablets, not audio devices.",
        0x06 | 0x0E => "Arcen forwards controllers and tablets, not cameras.",
        0x07 => "Arcen forwards controllers and tablets, not printers.",
        0x08 => "Arcen forwards controllers and tablets, not storage.",
        0x0B => "Arcen forwards controllers and tablets, not smart cards.",
        _ => OTHER_KIND_NOTE,
    }
}

const fn refusal_note(reason: &HidRefusal) -> &'static str {
    match reason {
        HidRefusal::DeviceClass(class) => class_note(*class),
        HidRefusal::Interface(raw) => class_note(raw.class),
        HidRefusal::XboxController { .. } => XBOX_NOTE,
        HidRefusal::Configuration(HidViewError::SuperSpeed(_)) => {
            "Arcen doesn't forward USB 3 devices with more than one function."
        }
        HidRefusal::Bounds(_)
        | HidRefusal::Malformed { .. }
        | HidRefusal::Configuration(_)
        | HidRefusal::PositionAxis(_) => UNREADABLE_NOTE,
        HidRefusal::Digitizer { .. } => {
            "Arcen forwards controllers and tablets, not touch screens."
        }
        HidRefusal::PowerDevice { .. } => {
            "Arcen forwards controllers and tablets, not power supplies."
        }
        HidRefusal::NoHidInterface
        | HidRefusal::Unrecognised { .. }
        | HidRefusal::NoCollection { .. } => OTHER_KIND_NOTE,
    }
}

/// Why `device` cannot be ticked at all, whatever the host: the
/// classifier's reason, or a wireless link.
#[must_use]
pub fn device_note(device: &AttachedDevice) -> Option<&'static str> {
    admission_note(&device.admission).or(match device.link {
        DeviceLink::Wireless => Some(WIRELESS_NOTE),
        DeviceLink::Usb => None,
    })
}

/// What the connected host said in its hello, and its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostFacts {
    /// The connection's name, as the user knows it.
    pub name: String,
    /// The host's operating system.
    pub platform: HostPlatform,
    /// The Pier offered the tablet bridge for this desktop (`usb_hard_v1`).
    pub takes_tablets: bool,
    /// The Pier's device-forwarding answer (`usb_hid_forward_v1`).
    pub forwarding: UsbHidForward,
    /// The host takes a typed pen (input protocol v3, pen `Available`).
    pub takes_typed_pen: bool,
    /// The administrator's reason when the host turned USB passthrough off
    /// (`usb_passthrough_disabled`): the one reason for tablets and every
    /// other device.
    pub passthrough_disabled: Option<String>,
}

impl HostFacts {
    /// The facts in `hello`, for the connection named `name`.
    #[must_use]
    pub fn from_hello(name: &str, hello: &ServerHelloMsg) -> Self {
        Self {
            name: name.to_owned(),
            platform: hello.host_platform(),
            takes_tablets: hello.usb_hard_v1,
            forwarding: hello.usb_hid_forward(),
            takes_typed_pen: crate::settings::host_takes_typed_pen(hello),
            passthrough_disabled: hello.usb_passthrough_disabled().map(str::to_owned),
        }
    }

    /// Why this host does not take `device` (`None`: it does).
    #[must_use]
    pub fn refusal(&self, device_is_tablet: bool) -> Option<String> {
        let host = &self.name;
        if let Some(reason) = &self.passthrough_disabled {
            return Some(format!("{host}: {reason}"));
        }
        if device_is_tablet {
            return (!self.takes_tablets).then(|| format!("{host} can't take USB devices."));
        }
        match self.forwarding {
            UsbHidForward::On => None,
            UsbHidForward::Off => Some(format!(
                "{host} hasn't turned on USB forwarding. Ask its administrator."
            )),
            UsbHidForward::Unknown if self.takes_tablets => Some(format!(
                "Update Arcen on {host} to forward this. It takes only tablets."
            )),
            UsbHidForward::Unknown => Some(format!("{host} can't take USB devices.")),
        }
    }

    /// The line above the list while connected.
    #[must_use]
    pub fn line(&self) -> String {
        let kind = match self.platform {
            HostPlatform::Linux => Some("Linux"),
            HostPlatform::Windows => Some("Windows"),
            HostPlatform::MacOs => Some("Mac"),
            HostPlatform::Unknown => None,
        };
        match kind {
            Some(kind) => format!("Connected to {}, a {kind} host.", self.name),
            None => format!("Connected to {}.", self.name),
        }
    }
}

/// What became of the ticked device in the current connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardPhase {
    /// Asked for; the host has not answered.
    Connecting,
    /// On the host. `notice` is the host's own word on it (how it reads a
    /// tablet's pen), possibly empty.
    Active { notice: String },
    /// The host's hello shows it cannot take the device, so it was not
    /// asked for.
    HostCannot,
    /// The host refused it, with its reason.
    Refused { reason: String },
    /// This Deck's component did not take it, so it was not asked for.
    NotCaptured,
    /// It was on the host and the host stopped it.
    Ended,
}

/// What became of one ticked device that is not a tablet, in one
/// connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevicePhase {
    /// The tick.
    pub tick: ForwardTick,
    /// The handle the engine attached it under, once it asked the host
    /// ([`crate::session_devices::UsbDeviceNews::Asked`]).
    pub handle: Option<u16>,
    /// What became of it.
    pub phase: ForwardPhase,
}

/// The ticked devices in one connection: what was asked for, what the host
/// is, and what became of each. A shell starts one per connection and feeds
/// it the hello, every tablet-mode result and every device result; it
/// decides nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardSession {
    /// The choice the connection was made with.
    pub asked: ForwardChoice,
    /// The host, once its hello arrived.
    pub host: Option<HostFacts>,
    /// The ticked tablet's state.
    pub phase: ForwardPhase,
    /// Every other ticked device's state, in tick order.
    pub devices: Vec<DevicePhase>,
    last_result: Option<(TabletModeMsg, TabletModeMsg, bool, String)>,
}

impl ForwardSession {
    /// A connection made with `choice` and `tablet_mode`, as the session
    /// engine reads them ([`effective_choice`]): a shell and the engine see
    /// the same devices and mode.
    #[must_use]
    pub fn for_connection(choice: ForwardChoice, tablet_mode: TabletModeMsg) -> Self {
        Self::start(effective_choice(choice, tablet_mode))
    }

    /// A connection asking for `asked`.
    #[must_use]
    pub fn start(asked: ForwardChoice) -> Self {
        let devices = asked
            .devices()
            .map(|tick| DevicePhase {
                tick: tick.clone(),
                handle: None,
                phase: ForwardPhase::Connecting,
            })
            .collect();
        Self {
            asked,
            host: None,
            phase: ForwardPhase::Connecting,
            devices,
            last_result: None,
        }
    }

    /// The tablet mode this connection was made with. A shell matches the
    /// host's answers and runs the pen against it, never against the live
    /// setting, which applies from the next connection.
    #[must_use]
    pub fn tablet_mode(&self) -> TabletModeMsg {
        self.asked.tablet_mode()
    }

    /// Whether `result` answers this connection
    /// ([`crate::settings::tablet_result_answers`]).
    #[must_use]
    pub fn answers(&self, result: &TabletModeResultMsg) -> bool {
        crate::settings::tablet_result_answers(self.tablet_mode(), result.requested)
    }

    /// The pen mode in force for this connection
    /// ([`crate::settings::session_pen_mode`]).
    #[must_use]
    pub fn pen_mode(
        &self,
        hello: &ServerHelloMsg,
        result: Option<&TabletModeResultMsg>,
    ) -> TabletModeMsg {
        crate::settings::session_pen_mode(self.tablet_mode(), hello, result)
    }

    /// The host's hello.
    pub fn on_hello(&mut self, host: HostFacts) {
        if matches!(self.phase, ForwardPhase::Connecting)
            && self.asked.is_tablet()
            && host.refusal(true).is_some()
        {
            self.phase = ForwardPhase::HostCannot;
        }
        if host.refusal(false).is_some() {
            for device in &mut self.devices {
                if matches!(device.phase, ForwardPhase::Connecting) {
                    device.phase = ForwardPhase::HostCannot;
                }
            }
        }
        self.host = Some(host);
    }

    /// A tablet-mode result, the first and any later one. Repeating the
    /// same result changes nothing.
    pub fn on_tablet_result(&mut self, result: &TabletModeResultMsg) {
        let key = (
            result.requested,
            result.active,
            result.accepted,
            result.reason.as_str().to_owned(),
        );
        if self.last_result.as_ref() == Some(&key) || !self.asked.is_tablet() {
            return;
        }
        self.last_result = Some(key);
        let forwarded = result.accepted && result.active == TabletModeMsg::UsbTabletBridge;
        self.phase = match (&self.phase, forwarded) {
            (_, true) => ForwardPhase::Active {
                notice: result.reason.as_str().to_owned(),
            },
            (ForwardPhase::Active { .. } | ForwardPhase::Ended, false) => ForwardPhase::Ended,
            (ForwardPhase::HostCannot, false) => ForwardPhase::HostCannot,
            // The Deck kept a tablet this host refused before and asked for
            // Tablet support (`on_refused_before`).
            (ForwardPhase::Refused { reason }, false)
                if result.requested != TabletModeMsg::UsbTabletBridge =>
            {
                ForwardPhase::Refused {
                    reason: reason.clone(),
                }
            }
            // The Deck asked for Tablet support instead: its component
            // could not take the tablet.
            (_, false) if result.requested != TabletModeMsg::UsbTabletBridge => {
                ForwardPhase::NotCaptured
            }
            (_, false) => ForwardPhase::Refused {
                reason: result.reason.as_str().to_owned(),
            },
        };
    }

    /// A Pier's record for one device ([`UsbDeviceResultMsg`]): it is on
    /// the host, the host refused it, or it stopped. It is matched by the
    /// handle the engine attached the device under, exactly as the engine
    /// matches it ([`crate::runtime`]'s `UsbDevices::on_result`), never by
    /// its ids: a record for a handle this connection did not ask for is
    /// ignored. The tablet's own answer is its tablet-mode result.
    pub fn on_device_result(&mut self, result: &UsbDeviceResultMsg) {
        let Some(device) = self
            .devices
            .iter_mut()
            .find(|device| device.handle == Some(result.device))
        else {
            tracing::trace!(
                target: crate::log_target::USB,
                handle = result.device,
                "host answered for a device handle this connection did not ask for; ignored"
            );
            return;
        };
        device.phase = match (&device.phase, result.accepted) {
            (_, true) => ForwardPhase::Active {
                notice: String::new(),
            },
            (ForwardPhase::Active { .. }, false) => ForwardPhase::Ended,
            (_, false) => ForwardPhase::Refused {
                reason: result.reason.as_str().to_owned(),
            },
        };
    }

    /// This Deck's component did not take the ticked device `tick`, so it
    /// was not asked for.
    pub fn on_not_captured(&mut self, tick: &ForwardTick) {
        if let Some(device) = self
            .devices
            .iter_mut()
            .find(|device| device.tick == *tick && matches!(device.phase, ForwardPhase::Connecting))
        {
            device.phase = ForwardPhase::NotCaptured;
        }
    }

    /// This Deck kept the ticked tablet `tick` because the host refused it
    /// before, for `reason` ([`crate::tablet_refusals`]): it is refused, and
    /// the Tablet support answer that follows keeps it so.
    pub fn on_refused_before(&mut self, tick: &ForwardTick, reason: &str) {
        if tick.is_tablet() && self.asked.is_tablet() {
            self.phase = ForwardPhase::Refused {
                reason: reason.to_owned(),
            };
        }
    }

    /// The session asked for `tick` after the hello (the Devices menu, or a
    /// ticked device plugged in): it waits for the host's answer.
    pub fn on_use(&mut self, tick: &ForwardTick) {
        if tick.is_tablet() {
            return;
        }
        match self.devices.iter_mut().find(|device| device.tick == *tick) {
            Some(device) => {
                device.phase = ForwardPhase::Connecting;
                device.handle = None;
            }
            None => self.devices.push(DevicePhase {
                tick: tick.clone(),
                handle: None,
                phase: ForwardPhase::Connecting,
            }),
        }
    }

    /// The engine asked the host to attach `tick` as device `handle`.
    pub fn on_asked(&mut self, tick: &ForwardTick, handle: u16) {
        if let Some(device) = self.devices.iter_mut().find(|device| device.tick == *tick) {
            device.handle = Some(handle);
        }
    }

    /// The session gave `tick` back to this computer: it is no longer asked
    /// for in this connection.
    pub fn on_give_back(&mut self, tick: &ForwardTick) {
        self.devices.retain(|device| device.tick != *tick);
    }

    /// What became of the ticked device `tick`, when it was asked for.
    #[must_use]
    pub fn phase_of_tick(&self, tick: &ForwardTick) -> Option<&ForwardPhase> {
        if tick.is_tablet() {
            return self
                .asked
                .tablet()
                .is_some_and(|asked| asked == tick || *asked == ForwardTick::FirstTablet)
                .then_some(&self.phase);
        }
        self.devices
            .iter()
            .find(|device| device.tick == *tick)
            .map(|device| &device.phase)
    }

    /// What became of `device` in this connection, when it was asked for.
    #[must_use]
    pub fn phase_of(&self, device: &AttachedDevice) -> Option<&ForwardPhase> {
        if matches!(device.admission, DeviceAdmission::Tablet(_)) {
            return self
                .asked
                .tablet()
                .is_some_and(|tick| tick.matches(device))
                .then_some(&self.phase);
        }
        self.devices
            .iter()
            .find(|phase| phase.tick.matches(device))
            .map(|phase| &phase.phase)
    }

    fn host_name(&self) -> &str {
        self.host
            .as_ref()
            .map_or("The host", |host| host.name.as_str())
    }

    fn pen_instead(&self, tablet: bool) -> bool {
        tablet && self.host.as_ref().is_some_and(|host| host.takes_typed_pen)
    }

    /// The ticked tablet's line and its ink.
    #[must_use]
    pub fn row_line(&self, platform: DeckPlatform) -> (String, RowInk) {
        self.line_for(&self.phase, self.asked.is_tablet(), platform)
    }

    /// The line of a ticked device in `phase`, and its ink.
    #[must_use]
    pub fn line_for(
        &self,
        phase: &ForwardPhase,
        tablet: bool,
        platform: DeckPlatform,
    ) -> (String, RowInk) {
        let here = platform.this_computer();
        let host = self.host_name();
        let pen = if self.pen_instead(tablet) {
            format!(" {PEN_INSTEAD}")
        } else {
            String::new()
        };
        match phase {
            ForwardPhase::Connecting => (CONNECTING.to_owned(), RowInk::Quiet),
            ForwardPhase::Active { notice } => {
                let notice = if notice.is_empty() {
                    String::new()
                } else {
                    format!(" {notice}")
                };
                (
                    format!("On {host} until you disconnect.{notice}"),
                    RowInk::Ok,
                )
            }
            ForwardPhase::HostCannot => {
                let why = self
                    .host
                    .as_ref()
                    .and_then(|facts| facts.refusal(tablet))
                    .unwrap_or_else(|| format!("{host} can't take USB devices."));
                (format!("{why} It stays on {here}.{pen}"), RowInk::Note)
            }
            ForwardPhase::Refused { reason } => {
                let reason = reason.trim_end_matches('.');
                (
                    format!("{host} refused it: {reason}. It's back on {here}.{pen}"),
                    RowInk::Error,
                )
            }
            ForwardPhase::NotCaptured => (
                format!("The Arcen USB component didn't take it, so it stays on {here}.{pen}"),
                RowInk::Note,
            ),
            ForwardPhase::Ended => (
                format!("Stopped on {host}. It's back on {here}."),
                RowInk::Note,
            ),
        }
    }

    /// The status line a Deck shows when the host refused a forwarded
    /// tablet; `None` otherwise.
    #[must_use]
    pub fn refusal_status(&self, platform: DeckPlatform) -> Option<String> {
        matches!(
            self.phase,
            ForwardPhase::Refused { .. }
                | ForwardPhase::HostCannot
                | ForwardPhase::NotCaptured
                | ForwardPhase::Ended
        )
        .then(|| self.row_line(platform).0)
    }
}

/// How a row's line reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowInk {
    /// An explanation.
    Quiet,
    /// It works.
    Ok,
    /// Something to know or do.
    Note,
    /// It failed.
    Error,
}

/// What a row's button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowAction {
    /// Prepare the device once (Windows).
    Prepare,
}

/// One row of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRow {
    /// [`AttachedDevice::key`] (empty for a ticked device not plugged in).
    pub key: String,
    /// [`AttachedDevice::name`].
    pub name: String,
    /// [`device_kind`].
    pub kind: &'static str,
    /// Whether it is ticked.
    pub ticked: bool,
    /// Whether the user may tick (or untick) it now.
    pub tickable: bool,
    /// The line under it, if any.
    pub note: Option<String>,
    /// How the line reads.
    pub ink: RowInk,
    /// Its button, if any.
    pub action: Option<RowAction>,
}

/// What a platform read of the devices gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceListing {
    /// A read is still running.
    Loading,
    /// The devices, in the platform's order.
    Listed(Vec<AttachedDevice>),
    /// The read failed, with the platform's reason (logged, not shown).
    Failed(String),
}

/// Where the component stands, as the list needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentStage {
    /// This system cannot use the component, or it is not qualified here
    /// yet; the component's own line says which.
    Unavailable,
    /// Not installed.
    NotInstalled,
    /// Installed and not running (or waiting for an approval).
    NotRunning,
    /// Running.
    Running,
}

/// Everything the list is built from. Settings can't be opened during a
/// session, so the list is this Deck's default for any host
/// ([`crate::session_devices`] has the session's own).
#[derive(Debug, Clone, Copy)]
pub struct ListContext<'a> {
    /// The saved choice.
    pub choice: &'a ForwardChoice,
    /// Where the component stands.
    pub component: ComponentStage,
    /// The Deck's platform.
    pub platform: DeckPlatform,
    /// Whether this Deck can send a device that is not a pen tablet
    /// ([`crate::DeckServices::forwards_usb_devices`]).
    pub forwards_devices: bool,
    /// The devices this Deck's component holds for a session.
    pub held: &'a HeldDevices,
}

/// A Settings row's note for a device this Deck's component holds.
pub const ON_THE_HOST: &str = "On the host while you're connected.";

/// This computer's devices with the ones this Deck's component captured for
/// a session kept. Capturing a device can take it out of the system's
/// listing (macOS unloads its HID driver), so a captured device is listed
/// as it was last seen: named and plugged in, never "Not plugged in".
/// Each held tick is bound to the one device it captured, only on evidence
/// of the capture: the one device it named in a listing while it was
/// ticked and not yet held (before capture began), the one of those that
/// has left the listing since, or the one that leaves the listing while it
/// is held. Without it (two devices with its ids) the capture is unnamed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeldDevices {
    listed: Vec<AttachedDevice>,
    /// Each ticked device and the devices it named before capture began.
    before: Vec<(ForwardTick, Vec<AttachedDevice>)>,
    held: Vec<(ForwardTick, Option<AttachedDevice>)>,
}

impl HeldDevices {
    /// The session ticks `ticked`, and the component holds the devices
    /// `held` ticks now; any other device it held is let go.
    pub fn hold(&mut self, ticked: &[ForwardTick], held: Vec<ForwardTick>) {
        self.before.retain(|(tick, _)| ticked.contains(tick));
        for tick in ticked.iter().filter(|tick| !held.contains(tick)) {
            let named = self.listed.iter().filter(|d| tick.matches(d));
            if !self.before.iter().any(|(known, _)| known == tick) && named.clone().count() > 0 {
                self.before.push((tick.clone(), named.cloned().collect()));
            }
        }
        let next = held
            .into_iter()
            .map(|tick| {
                let kept = self.held.iter().find(|(known, _)| *known == tick);
                let device = kept.map_or_else(|| self.captured_of(&tick), |(_, d)| d.clone());
                (tick, device)
            })
            .collect();
        self.held = next;
    }

    /// The device `tick` captured, on evidence from before the capture: the
    /// one it named then, or the one of those that has left the listing.
    fn captured_of(&self, tick: &ForwardTick) -> Option<AttachedDevice> {
        let (_, named) = self.before.iter().find(|(known, _)| known == tick)?;
        let gone: Vec<_> = (named.iter())
            .filter(|device| self.listed.iter().all(|now| now.key != device.key))
            .cloned()
            .collect();
        only(named, tick).or_else(|| only(&gone, tick))
    }

    /// Whether `device` is a captured device, by its key: two devices
    /// without serial numbers have the same tick.
    #[must_use]
    pub fn holds(&self, device: &AttachedDevice) -> bool {
        self.held
            .iter()
            .any(|(_, held)| held.as_ref().is_some_and(|held| held.key == device.key))
    }

    /// The keys of the captured devices that are known.
    #[must_use]
    pub fn captured_keys(&self) -> Vec<String> {
        let keys = self.held.iter().filter_map(|(_, device)| device.as_ref());
        keys.map(|device| device.key.clone()).collect()
    }

    /// Whether `tick` is held and the device it captured is not known: an
    /// unnamed capture.
    #[must_use]
    pub fn holds_unnamed(&self, tick: &ForwardTick) -> bool {
        self.held
            .iter()
            .any(|(held, device)| held == tick && device.is_none())
    }

    /// `listed`, with each captured device it lacks added as last seen.
    #[must_use]
    pub fn complete(&mut self, listed: Vec<AttachedDevice>) -> Vec<AttachedDevice> {
        let gone: Vec<AttachedDevice> = (self.listed.iter())
            .filter(|seen| !listed.iter().any(|device| device.key == seen.key))
            .cloned()
            .collect();
        for (tick, device) in &mut self.held {
            if device.is_none() {
                *device = only(&gone, tick);
            }
        }
        self.listed.clone_from(&listed);
        let mut listed = listed;
        for device in self.held.iter().filter_map(|(_, device)| device.as_ref()) {
            if !listed.iter().any(|d| d.key == device.key) {
                listed.push(device.clone());
            }
        }
        listed
    }
}

/// The one device in `devices` that `tick` names, if exactly one.
fn only(devices: &[AttachedDevice], tick: &ForwardTick) -> Option<AttachedDevice> {
    let mut named = devices.iter().filter(|device| tick.matches(device));
    match (named.next(), named.next()) {
        (Some(device), None) => Some(device.clone()),
        _ => None,
    }
}

/// The list as Settings › USB forwarding shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceList {
    /// [`device_list_title`].
    pub title: String,
    /// The line under the heading.
    pub line: String,
    /// The rows; empty for a list in another state.
    pub rows: Vec<DeviceRow>,
    /// The line where rows would be: loading, empty, failed.
    pub placeholder: Option<String>,
    /// Whether the placeholder offers [`TRY_AGAIN`].
    pub retry: bool,
    /// Whether the list is still loading (skeleton rows).
    pub loading: bool,
    /// The footer.
    pub footer: &'static str,
}

/// The line under the list's heading.
#[must_use]
pub const fn list_line(component: ComponentStage) -> &'static str {
    match component {
        ComponentStage::Unavailable => {
            "This computer cannot forward devices; the line above says why."
        }
        ComponentStage::NotInstalled => "Install the component above to forward a device.",
        ComponentStage::NotRunning => "Forwarding starts once the component above is running.",
        ComponentStage::Running => DEVICE_LIST_LINE,
    }
}

/// Why this computer cannot send a device that is not a pen tablet yet.
#[must_use]
pub fn cant_send_yet(platform: DeckPlatform) -> String {
    let here = platform.this_computer();
    let mut chars = here.chars();
    let here = chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect::<String>())
        .unwrap_or_default();
    format!("{here} can't send this device yet.")
}

/// Builds the list: any number of ticked devices, one tablet among them;
/// a refused class is greyed with its reason; every box is greyed until the
/// component runs.
#[must_use]
pub fn device_list(listing: &DeviceListing, context: ListContext<'_>) -> DeviceList {
    let platform = context.platform;
    let mut list = DeviceList {
        title: device_list_title(platform),
        line: list_line(context.component).to_owned(),
        rows: Vec::new(),
        placeholder: None,
        retry: false,
        loading: false,
        footer: DEVICE_LIST_FOOTER,
    };
    let devices = match listing {
        DeviceListing::Loading => {
            list.loading = true;
            list.placeholder = Some("Looking for devices…".to_owned());
            return list;
        }
        DeviceListing::Failed(_) => {
            list.placeholder = Some(format!(
                "Arcen couldn't read the USB devices on {}.",
                platform.this_computer()
            ));
            list.retry = true;
            return list;
        }
        DeviceListing::Listed(devices) => devices,
    };
    let choice = context.choice.resolve(devices);
    let ticked_tablet = ticked_tablet(devices, &choice);
    for device in devices {
        list.rows
            .push(device_row(device, &choice, ticked_tablet, context));
    }
    for tick in choice.ticks() {
        let ForwardTick::Device {
            vendor_id,
            product_id,
            tablet,
            ..
        } = tick
        else {
            continue;
        };
        let held = context.held.holds_unnamed(tick);
        if !held && devices.iter().any(|device| tick.matches(device)) {
            continue;
        }
        list.rows.push(DeviceRow {
            key: String::new(),
            name: format!("{vendor_id:04X}:{product_id:04X}"),
            kind: if *tablet { "Pen tablet" } else { "USB device" },
            ticked: true,
            tickable: context.component == ComponentStage::Running,
            note: Some(if held {
                ON_THE_HOST.to_owned()
            } else {
                "Not plugged in. It moves to the host once you plug it in.".to_owned()
            }),
            ink: if held { RowInk::Quiet } else { RowInk::Note },
            action: None,
        });
    }
    if list.rows.is_empty() {
        list.placeholder = Some(format!(
            "No USB devices on {}. Plug one in and it shows here.",
            platform.this_computer()
        ));
    }
    list
}

/// The attached pen tablet `choice` ticks, if any.
fn ticked_tablet<'a>(
    devices: &'a [AttachedDevice],
    choice: &ForwardChoice,
) -> Option<&'a AttachedDevice> {
    devices.iter().find(|device| {
        matches!(device.admission, DeviceAdmission::Tablet(_))
            && choice.tablet().is_some_and(|tick| tick.matches(device))
    })
}

fn device_row(
    device: &AttachedDevice,
    choice: &ForwardChoice,
    ticked_tablet: Option<&AttachedDevice>,
    context: ListContext<'_>,
) -> DeviceRow {
    let is_ticked = choice.matches(device);
    let is_tablet = matches!(device.admission, DeviceAdmission::Tablet(_));
    let blocked = device_note(device);
    // The pen has one route: a second tablet waits for the first to be
    // unticked. Every other device may be ticked beside the rest.
    let other_tablet = ticked_tablet.filter(|tablet| is_tablet && tablet.key != device.key);
    let ready = context.component == ComponentStage::Running;
    let mut row = DeviceRow {
        key: device.key.clone(),
        name: device.name.clone(),
        kind: device_kind(&device.admission),
        ticked: is_ticked,
        // A ticked device can always be unticked.
        tickable: ready && (is_ticked || (blocked.is_none() && other_tablet.is_none())),
        note: None,
        ink: RowInk::Quiet,
        action: None,
    };
    if context.held.holds(device) {
        row.note = Some(ON_THE_HOST.to_owned());
        return row;
    }
    if let Some(note) = blocked {
        row.note = Some(note.to_owned());
        return row;
    }
    if device.needs_preparing {
        row.note = Some(NEEDS_PREPARING.to_owned());
        row.action = ready.then_some(RowAction::Prepare);
        return row;
    }
    if let Some(other) = other_tablet {
        row.note = Some(one_tablet_at_a_time(&other.name));
        return row;
    }
    if !is_tablet && !context.forwards_devices {
        // Kept as this Deck's default for when it can; said plainly now.
        row.note = Some(cant_send_yet(context.platform));
        row.ink = RowInk::Note;
        return row;
    }
    if is_tablet && !is_ticked {
        row.note = Some(TABLET_NOTE.to_owned());
    }
    row
}

/// What ticking a second pen tablet asks of the user: the pen has one
/// route.
#[must_use]
pub fn one_tablet_at_a_time(ticked_name: &str) -> String {
    format!("One tablet at a time. Untick {ticked_name} first.")
}

/// The result of a tick or untick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TickChange {
    /// The new choice.
    Changed(ForwardChoice),
    /// Not changed, and why.
    Refused(String),
}

/// Toggles the device keyed `key`: any number of devices, one tablet among
/// them, up to [`MAX_TICKED_DEVICES`]. An empty key (a ticked row that is
/// not plugged in) unticks every device that is not plugged in.
#[must_use]
pub fn toggle(devices: &[AttachedDevice], choice: &ForwardChoice, key: &str) -> TickChange {
    let choice = choice.resolve(devices);
    if key.is_empty() {
        let mut kept = ForwardChoice::nothing();
        for tick in choice.ticks() {
            if devices.iter().any(|device| tick.matches(device)) {
                kept = kept.with(tick.clone());
            }
        }
        return TickChange::Changed(kept);
    }
    let Some(device) = devices.iter().find(|device| device.key == key) else {
        return TickChange::Refused(OTHER_KIND_NOTE.to_owned());
    };
    if choice.matches(device) {
        return TickChange::Changed(choice.without(device));
    }
    if let Some(note) = device_note(device) {
        return TickChange::Refused(note.to_owned());
    }
    if matches!(device.admission, DeviceAdmission::Tablet(_))
        && let Some(other) = ticked_tablet(devices, &choice)
    {
        return TickChange::Refused(one_tablet_at_a_time(&other.name));
    }
    if choice.ticks().len() >= MAX_TICKED_DEVICES {
        return TickChange::Refused(format!(
            "Arcen moves up to {MAX_TICKED_DEVICES} devices at once. Untick one first."
        ));
    }
    TickChange::Changed(choice.with(ForwardTick::of(device)))
}

/// Whether a Deck may put this device in `usb_hard_device` for a Pier that
/// said `host`: a tablet as before, an admitted HID device only to a Pier
/// that forwards them, nothing else ever.
#[must_use]
pub const fn may_offer(admission: &DeviceAdmission, host: UsbHidForward) -> bool {
    match admission {
        DeviceAdmission::Tablet(_) => true,
        DeviceAdmission::AdmittedHid(_) => matches!(host, UsbHidForward::On),
        DeviceAdmission::InputPath(_) | DeviceAdmission::Refused(_) => false,
    }
}

/// What a connection captures for the host, from its hello (ADR 0030 §6):
/// a ticked tablet when the Pier offers the bridge, the other ticked
/// devices when the Pier forwards devices, nothing otherwise. Devices that
/// are not tablets leave the pen on Tablet support.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForwardPlan {
    /// Capture the tablet, for the bridge (in the hello).
    pub tablet: bool,
    /// The other devices to capture, in tick order.
    pub devices: Vec<ForwardTick>,
    /// The Pier speaks the per-device records
    /// ([`arcen_protocol::messages::USB_HARD_DEVICES_CAPABILITY`]): the
    /// devices are attached one by one after the hello, each with its own
    /// lifecycle. Otherwise at most one device rides in the hello, and only
    /// without a tablet.
    pub per_device: bool,
}

/// The plan for `choice` against the Pier's `hello`: the tablet where the
/// Pier offers the bridge; every other ticked device, up to the most the
/// Pier holds at once, where it forwards devices and speaks the per-device
/// records; one device in the hello for a Pier that forwards but does not.
#[must_use]
pub fn forward_plan(choice: &ForwardChoice, hello: &ServerHelloMsg) -> ForwardPlan {
    let tablet = choice.is_tablet() && hello.usb_hard_v1;
    let per_device = hello.usb_hard_devices_v1();
    let devices = if hello.usb_hid_forward() == UsbHidForward::On {
        let room = if per_device {
            hello
                .usb_hard_devices_max()
                .saturating_sub(usize::from(tablet))
        } else {
            usize::from(!tablet)
        };
        choice.devices().take(room).cloned().collect()
    } else {
        Vec::new()
    };
    ForwardPlan {
        tablet,
        devices,
        per_device,
    }
}

/// The devices a connection forwards, from what it was made with: the
/// ticked ones, or the first tablet for a connection that asks for the
/// bridge without a device list (the command-line tools). The session
/// engine and every shell use this one rule.
#[must_use]
pub fn effective_choice(choice: ForwardChoice, tablet_mode: TabletModeMsg) -> ForwardChoice {
    if choice.is_empty() && tablet_mode == TabletModeMsg::UsbTabletBridge {
        ForwardChoice::first_tablet()
    } else {
        choice
    }
}

/// Whether the tablet a component captured is the one `choice` names: the
/// ticked tablet's ids (and serial number when ticked with one), or any
/// tablet for [`ForwardTick::FirstTablet`] (a choice not resolved yet, and
/// the command-line tools). A component that picked another tablet (the
/// ticked one unplugged, another attached) must let it go at once.
#[must_use]
pub fn captured_is_chosen(choice: &ForwardChoice, captured: &UsbHardDeviceMsg) -> bool {
    choice
        .tablet()
        .is_some_and(|tick| tick.names(captured.vendor_id, captured.product_id, captured.serial()))
}

/// The tablet mode a connection asks for once it knows what it captured:
/// the bridge only with the tablet in hand, Tablet support otherwise.
#[must_use]
pub const fn asked_tablet_mode(tablet_captured: bool) -> TabletModeMsg {
    if tablet_captured {
        TabletModeMsg::UsbTabletBridge
    } else {
        TabletModeMsg::LocalTermination
    }
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn scanned_collections_are_listed_by_what_they_are() {
        let collection = |key: &str, usage_page, usage| ScannedHidCollection {
            key: key.to_owned(),
            vendor_id: 0x054C,
            product_id: 0x0CE6,
            name: Some("Pad".to_owned()),
            serial: Some("A1".to_owned()),
            usage_page,
            usage,
        };
        let devices = devices_from_collections(&[
            collection("pad", 0x01, 0x05),
            collection("panel", 0xFF00, 0x01),
            collection("keyboard", 0x01, 0x06),
            collection("tablet", 0x0D, 0x02),
            collection("pad", 0x0C, 0x01),
        ]);
        assert_eq!(devices.len(), 4);
        assert!(
            matches!(devices[0].admission, DeviceAdmission::AdmittedHid(_)),
            "{:?}",
            devices[0].admission
        );
        assert_eq!(devices[0].serial.as_deref(), Some("A1"));
        assert!(
            matches!(devices[1].admission, DeviceAdmission::AdmittedHid(_)),
            "{:?}",
            devices[1].admission
        );
        assert!(matches!(
            devices[2].admission,
            DeviceAdmission::InputPath(InputPathKind::Keyboard)
        ));
        assert!(matches!(devices[3].admission, DeviceAdmission::Tablet(_)));
    }
    use arcen_protocol::messages::TabletModeReason;
    use arcen_usb_bridge::descriptor_fixtures::{
        BOOT_KEYBOARD, COLOUR_PANEL_CONFIGURATION_DESCRIPTOR, COLOUR_PANEL_DEVICE_DESCRIPTOR,
        COLOUR_PANEL_REPORT_DESCRIPTOR, GAMEPAD, GAMEPAD_DEVICE_DESCRIPTOR,
        STORAGE_CONFIGURATION_DESCRIPTOR,
    };
    use arcen_usb_bridge::{
        InterfaceNumbering, InterfaceReportDescriptor, SYNTHETIC_TABLET_REPORT_DESCRIPTOR,
        classify_captured_device, classify_claimed_device,
    };

    fn claim(interface: u8, descriptor: &[u8]) -> InterfaceReportDescriptor {
        InterfaceReportDescriptor {
            interface,
            descriptor: descriptor.to_vec(),
        }
    }

    fn device(key: &str, name: &str, id: u16, admission: DeviceAdmission) -> AttachedDevice {
        AttachedDevice {
            key: key.to_owned(),
            name: name.to_owned(),
            admission,
            vendor_id: 0x1234,
            product_id: id,
            link: DeviceLink::Usb,
            needs_preparing: false,
            serial: None,
        }
    }

    /// A colour panel, a game pad, a keyboard, a pen tablet and a card
    /// reader, all on USB.
    pub(crate) fn devices() -> Vec<AttachedDevice> {
        vec![
            device(
                "panel",
                "Colour panel",
                1,
                classify_captured_device(
                    COLOUR_PANEL_DEVICE_DESCRIPTOR,
                    COLOUR_PANEL_CONFIGURATION_DESCRIPTOR,
                    &[claim(2, COLOUR_PANEL_REPORT_DESCRIPTOR)],
                    InterfaceNumbering::Keep,
                )
                .admission,
            ),
            device(
                "pad",
                "Game pad",
                2,
                classify_claimed_device(0, &[claim(0, GAMEPAD)]),
            ),
            device(
                "keyboard",
                "Keyboard",
                3,
                classify_claimed_device(0, &[claim(0, BOOT_KEYBOARD)]),
            ),
            device(
                "tablet",
                "Tablet",
                4,
                classify_claimed_device(0, &[claim(0, SYNTHETIC_TABLET_REPORT_DESCRIPTOR)]),
            ),
            device(
                "reader",
                "Card reader",
                5,
                classify_captured_device(
                    GAMEPAD_DEVICE_DESCRIPTOR,
                    STORAGE_CONFIGURATION_DESCRIPTOR,
                    &[],
                    InterfaceNumbering::Keep,
                )
                .admission,
            ),
        ]
    }

    fn context(choice: &ForwardChoice) -> ListContext<'_> {
        ListContext {
            choice,
            component: ComponentStage::Running,
            platform: DeckPlatform::MacOs,
            forwards_devices: true,
            held: &NOTHING_HELD,
        }
    }

    static NOTHING_HELD: HeldDevices = HeldDevices {
        listed: Vec::new(),
        before: Vec::new(),
        held: Vec::new(),
    };

    fn host(forwarding: UsbHidForward, takes_tablets: bool) -> HostFacts {
        HostFacts {
            name: "Studio".to_owned(),
            platform: HostPlatform::Linux,
            takes_tablets,
            forwarding,
            takes_typed_pen: true,
            passthrough_disabled: None,
        }
    }

    fn notes(list: &DeviceList) -> Vec<(bool, bool, Option<&str>)> {
        list.rows
            .iter()
            .map(|row| (row.ticked, row.tickable, row.note.as_deref()))
            .collect()
    }

    fn result(active: TabletModeMsg, accepted: bool, reason: &str) -> TabletModeResultMsg {
        TabletModeResultMsg {
            requested: TabletModeMsg::UsbTabletBridge,
            active,
            accepted,
            reason: TabletModeReason::try_from(reason.to_owned()).unwrap(),
            reconnect_required: !accepted,
            ..TabletModeResultMsg::default()
        }
    }

    #[test]
    fn the_list_names_every_device_and_greys_what_cannot_be_forwarded() {
        let devices = devices();
        let list = device_list(
            &DeviceListing::Listed(devices.clone()),
            context(&ForwardChoice::nothing()),
        );
        assert_eq!(list.title, "Devices on this Mac");
        assert_eq!(list.line, DEVICE_LIST_LINE);
        assert_eq!(
            notes(&list),
            [
                (false, true, None),
                (false, true, None),
                (false, false, Some("Reaches the host through Input.")),
                (false, true, Some(TABLET_NOTE)),
                (
                    false,
                    false,
                    Some("Arcen forwards controllers and tablets, not storage.")
                ),
            ]
        );
        let kinds: Vec<_> = list.rows.iter().map(|row| row.kind).collect();
        assert_eq!(
            kinds,
            [
                "Control panel",
                "Game controller",
                "Keyboard",
                "Pen tablet",
                "Storage"
            ]
        );
        let mut wireless = devices[1].clone();
        wireless.link = DeviceLink::Wireless;
        assert_eq!(
            device_note(&wireless),
            Some("Connected by Bluetooth. Connect it with a cable to forward it.")
        );
        assert_eq!(list.footer, DEVICE_LIST_FOOTER);
    }

    #[test]
    fn the_boxes_wait_for_the_component_and_say_what_this_computer_cannot_send() {
        let devices = devices();
        let pad = ForwardChoice::of(&devices[1]);
        for stage in [
            ComponentStage::Unavailable,
            ComponentStage::NotInstalled,
            ComponentStage::NotRunning,
        ] {
            let list = device_list(
                &DeviceListing::Listed(devices.clone()),
                ListContext {
                    component: stage,
                    ..context(&pad)
                },
            );
            assert_eq!(list.line, list_line(stage));
            assert!(list.rows.iter().all(|row| !row.tickable), "{stage:?}");
        }
        // A Deck whose component takes tablets only: the pad stays this
        // Deck's default and says so; the tablet is unaffected.
        let list = device_list(
            &DeviceListing::Listed(devices),
            ListContext {
                forwards_devices: false,
                ..context(&pad)
            },
        );
        assert_eq!(
            list.rows[1].note.as_deref(),
            Some("This Mac can't send this device yet.")
        );
        assert!(list.rows[1].ticked && list.rows[1].tickable);
        assert_eq!(list.rows[3].note.as_deref(), Some(TABLET_NOTE));
        assert_eq!(list.footer, DEVICE_LIST_FOOTER);
    }

    #[test]
    fn ticking_takes_several_devices_and_one_tablet_among_them() {
        let devices = devices();
        let pad = ForwardChoice::of(&devices[1]);
        assert_eq!(
            toggle(&devices, &ForwardChoice::nothing(), "pad"),
            TickChange::Changed(pad.clone())
        );
        // No one-device limit: the panel joins the pad, and the tablet too.
        let TickChange::Changed(two) = toggle(&devices, &pad, "panel") else {
            panic!("the panel is ticked beside the pad");
        };
        assert_eq!(two.ticks().len(), 2);
        let TickChange::Changed(three) = toggle(&devices, &two, "tablet") else {
            panic!("the tablet is ticked beside them");
        };
        assert!(three.is_tablet());
        assert_eq!(three.tablet_mode(), TabletModeMsg::UsbTabletBridge);
        assert_eq!(
            three.ticks()[0],
            ForwardTick::of(&devices[3]),
            "the tablet first"
        );
        assert_eq!(three.devices().count(), 2);
        // A second tablet waits for the first to be unticked.
        let mut second = devices[3].clone();
        second.key = "tablet-2".to_owned();
        second.name = "Other tablet".to_owned();
        second.product_id = 9;
        let mut with_second = devices.clone();
        with_second.push(second);
        assert_eq!(
            toggle(&with_second, &three, "tablet-2"),
            TickChange::Refused("One tablet at a time. Untick Tablet first.".to_owned())
        );
        assert_eq!(
            toggle(&devices, &three, "pad"),
            TickChange::Changed(ForwardChoice::of(&devices[3]).with(ForwardTick::of(&devices[0])))
        );
        assert_eq!(
            toggle(&devices, &ForwardChoice::nothing(), "keyboard"),
            TickChange::Refused("Reaches the host through Input.".to_owned())
        );
        let list = device_list(&DeviceListing::Listed(devices), context(&two));
        assert_eq!(notes(&list)[..2], [(true, true, None), (true, true, None)]);
        assert_eq!(
            notes(&list)[3],
            (false, true, Some(TABLET_NOTE)),
            "a tablet beside other devices"
        );
        // Never more than the bridge's bound.
        let mut many = ForwardChoice::nothing();
        for id in 0..40 {
            many = many.with(ForwardTick::Device {
                vendor_id: 1,
                product_id: id,
                serial: None,
                tablet: false,
            });
        }
        assert_eq!(many.ticks().len(), MAX_TICKED_DEVICES);
    }

    #[test]
    fn a_serial_number_tells_two_identical_pads_apart() {
        let pad = |key: &str, serial: Option<&str>| {
            let mut pad = device(
                key,
                "Game pad",
                2,
                classify_claimed_device(0, &[claim(0, GAMEPAD)]),
            );
            pad.serial = serial.map(str::to_owned);
            pad
        };
        let devices = [pad("a", Some("PAD-A")), pad("b", Some("PAD-B"))];
        let TickChange::Changed(one) = toggle(&devices, &ForwardChoice::nothing(), "a") else {
            panic!("ticked");
        };
        assert!(one.matches(&devices[0]) && !one.matches(&devices[1]));
        let TickChange::Changed(both) = toggle(&devices, &one, "b") else {
            panic!("ticked");
        };
        assert_eq!(both.ticks().len(), 2);
        assert_eq!(ForwardChoice::from_json(&both.to_json_list()), both);
        // Without a serial number (a version 3 tick, or a device that has
        // none) the ids name every such device.
        let plain = ForwardChoice::device(0x1234, 2, None, false);
        assert!(plain.matches(&devices[0]) && plain.matches(&devices[1]));
        let interfaces = [Some("PAD-A"), Some("PAD-B"), None].map(|serial| HidInterfaceFacts {
            vendor_id: 0x1234,
            product_id: 2,
            name: None,
            transport: Some("USB".to_owned()),
            report_descriptor: GAMEPAD.to_vec(),
            serial: serial.map(str::to_owned),
        });
        let listed = devices_from_hid_interfaces(&interfaces);
        assert_eq!(listed.len(), 3, "{listed:?}");
        assert_eq!(listed[0].key, "1234:0002:PAD-A");
        assert_eq!(listed[2].key, "1234:0002");
    }

    #[test]
    fn a_saved_native_tablet_ticks_the_first_tablet_and_asks_for_the_bridge() {
        let devices = devices();
        let choice = ForwardChoice::first_tablet();
        assert_eq!(choice.tablet_mode(), TabletModeMsg::UsbTabletBridge);
        let resolved = choice.resolve(&devices);
        assert_eq!(resolved, ForwardChoice::device(0x1234, 4, None, true));
        assert_eq!(
            ForwardChoice::from_json(&resolved.to_json().unwrap()),
            resolved
        );
        assert_eq!(ForwardChoice::from_json(&choice.to_json().unwrap()), choice);
        assert_eq!(ForwardChoice::nothing().to_json(), None);
        assert_eq!(
            ForwardChoice::of(&devices[1]).tablet_mode(),
            TabletModeMsg::LocalTermination,
            "another device leaves the pen on Tablet support"
        );
        let list = device_list(&DeviceListing::Listed(devices.clone()), context(&choice));
        assert!(list.rows[3].ticked);
        // Not plugged in: the choice stays, with its own row.
        let list = device_list(
            &DeviceListing::Listed(devices[..3].to_vec()),
            context(&resolved),
        );
        let absent = list.rows.last().unwrap();
        assert!(absent.ticked && absent.tickable && absent.key.is_empty());
        assert_eq!(absent.name, "1234:0004");
    }

    #[test]
    fn a_device_the_component_holds_keeps_its_name_and_is_on_the_host() {
        let devices = devices();
        let choice = ForwardChoice::of(&devices[3]);
        let tick = ForwardTick::of(&devices[3]);
        let mut held = HeldDevices::default();
        assert_eq!(held.complete(devices.clone()), devices);
        // The bridge captured the tablet: the system lists it no more.
        capture(&mut held, &tick);
        let listed = held.complete(devices[..3].to_vec());
        assert_eq!(listed.last(), Some(&devices[3]));
        let list = device_list(
            &DeviceListing::Listed(listed),
            ListContext {
                held: &held,
                ..context(&choice)
            },
        );
        let row = list.rows.last().unwrap();
        assert_eq!(row.name, "Tablet");
        assert_eq!(row.key, "tablet");
        assert!(row.ticked);
        assert_eq!(row.note.as_deref(), Some(ON_THE_HOST));
        // Held but never listed: no name to keep, and still on the host.
        let mut unnamed = HeldDevices::default();
        unnamed.hold(std::slice::from_ref(&tick), vec![tick.clone()]);
        let list = device_list(
            &DeviceListing::Listed(devices[..3].to_vec()),
            ListContext {
                held: &unnamed,
                ..context(&choice)
            },
        );
        let row = list.rows.last().unwrap();
        assert_eq!(row.name, "1234:0004");
        assert_eq!(row.note.as_deref(), Some(ON_THE_HOST));
        assert_eq!(row.ink, RowInk::Quiet);
        // Given back and then unplugged: not plugged in.
        held.hold(&[], Vec::new());
        let listed = held.complete(devices[..3].to_vec());
        assert_eq!(listed.len(), 3);
        let list = device_list(&DeviceListing::Listed(listed), context(&choice));
        let row = list.rows.last().unwrap();
        assert_eq!(row.name, "1234:0004");
        assert!(row.note.as_deref().unwrap().starts_with("Not plugged in"));
    }

    /// The session asks for `tick` (this Deck has its listing), then the
    /// component captures it.
    fn capture(held: &mut HeldDevices, tick: &ForwardTick) {
        held.hold(std::slice::from_ref(tick), Vec::new());
        held.hold(std::slice::from_ref(tick), vec![tick.clone()]);
    }

    /// A scan after the capture began, before the hold, lists only the twin
    /// left behind: the capture is the one that left, never the one still
    /// listed; without a listing from before, it stays unnamed.
    #[test]
    fn a_scan_after_capture_never_binds_the_twin_left_behind() {
        let twin = |key: &str| AttachedDevice {
            key: key.to_owned(),
            ..devices()[3].clone()
        };
        let (a, b) = (twin("a"), twin("b"));
        let wildcard = model_tick(&a);
        let mut held = HeldDevices::default();
        let _ = held.complete(vec![a.clone(), b.clone()]);
        held.hold(std::slice::from_ref(&wildcard), Vec::new());
        let _ = held.complete(vec![a.clone()]);
        held.hold(std::slice::from_ref(&wildcard), vec![wildcard.clone()]);
        assert!(held.holds(&b) && !held.holds(&a));
        // No listing from before the capture: unnamed.
        let mut held = HeldDevices::default();
        let listed = held.complete(vec![a.clone()]);
        held.hold(std::slice::from_ref(&wildcard), vec![wildcard.clone()]);
        assert!(!held.holds(&a) && held.holds_unnamed(&wildcard));
        let choice = ForwardChoice::nothing().with(wildcard);
        let list = device_list(
            &DeviceListing::Listed(held.complete(listed)),
            ListContext {
                held: &held,
                ..context(&choice)
            },
        );
        assert_eq!(list.rows.len(), 2);
        assert_eq!(
            (list.rows[0].key.as_str(), list.rows[0].note.as_deref()),
            ("a", None)
        );
        assert_eq!(list.rows[1].note.as_deref(), Some(ON_THE_HOST));
        assert!(list.rows[1].key.is_empty());
    }

    fn model_tick(device: &AttachedDevice) -> ForwardTick {
        ForwardTick::Device {
            vendor_id: device.vendor_id,
            product_id: device.product_id,
            serial: None,
            tablet: true,
        }
    }

    /// A tick saved without a serial number names every tablet of that
    /// model: what is kept is the one tablet this session captured.
    #[test]
    fn a_held_tick_keeps_only_the_device_it_captured() {
        let tablet = |key: &str, serial: &str| AttachedDevice {
            key: key.to_owned(),
            name: format!("Tablet {serial}"),
            serial: Some(serial.to_owned()),
            ..devices()[3].clone()
        };
        let (a, b) = (tablet("a", "A"), tablet("b", "B"));
        let wildcard = model_tick(&a);
        let choice = ForwardChoice::nothing().with(wildcard.clone());
        let mut held = HeldDevices::default();
        // One session captures A; its release forgets it.
        let _ = held.complete(vec![a.clone()]);
        capture(&mut held, &wildcard);
        assert_eq!(
            held.complete(Vec::new()).as_slice(),
            std::slice::from_ref(&a)
        );
        held.hold(&[], Vec::new());
        assert!(held.complete(Vec::new()).is_empty());
        // A later session captures B: A's row does not come back.
        let _ = held.complete(vec![b.clone()]);
        capture(&mut held, &wildcard);
        assert_eq!(
            held.complete(Vec::new()).as_slice(),
            std::slice::from_ref(&b)
        );
        held.hold(&[], Vec::new());
        // Both plugged in: unknown until one leaves the listing. Neither
        // named row is on the host meanwhile; one unnamed row is.
        let both = held.complete(vec![a.clone(), b.clone()]);
        capture(&mut held, &wildcard);
        assert!(held.holds_unnamed(&wildcard));
        let unknown = ListContext {
            held: &held,
            ..context(&choice)
        };
        let list = device_list(&DeviceListing::Listed(both), unknown);
        let on_host: Vec<_> = (list.rows.iter())
            .filter(|row| row.note.as_deref() == Some(ON_THE_HOST))
            .collect();
        assert_eq!(on_host.len(), 1);
        assert!(on_host[0].key.is_empty());
        assert_eq!(held.complete(vec![a.clone()]), [a.clone(), b.clone()]);
        assert!(held.holds(&b) && !held.holds(&a) && !held.holds_unnamed(&wildcard));
        // Both leave at once: one unnamed row, on the host.
        held.hold(&[], Vec::new());
        let _ = held.complete(vec![a, b]);
        capture(&mut held, &wildcard);
        assert!(held.complete(Vec::new()).is_empty());
        let list = device_list(
            &DeviceListing::Listed(Vec::new()),
            ListContext {
                held: &held,
                ..context(&choice)
            },
        );
        assert_eq!(list.rows.len(), 1);
        assert_eq!(list.rows[0].name, "1234:0004");
        assert_eq!(list.rows[0].note.as_deref(), Some(ON_THE_HOST));
    }

    /// Two tablets of one model without serial numbers have the same tick:
    /// the captured one is told apart by its key.
    #[test]
    fn two_tablets_without_serial_numbers_stay_two_rows() {
        let tablet = |key: &str| AttachedDevice {
            key: key.to_owned(),
            ..devices()[3].clone()
        };
        let (a, b) = (tablet("a"), tablet("b"));
        let wildcard = model_tick(&a);
        assert_eq!(ForwardTick::of(&a), ForwardTick::of(&b));
        let mut held = HeldDevices::default();
        let _ = held.complete(vec![a.clone(), b.clone()]);
        capture(&mut held, &wildcard);
        // B is captured and leaves the listing; A stays.
        let listed = held.complete(vec![a.clone()]);
        assert_eq!(listed, [a.clone(), b.clone()]);
        assert!(held.holds(&b) && !held.holds(&a));
        let choice = ForwardChoice::nothing().with(wildcard);
        let list = device_list(
            &DeviceListing::Listed(listed),
            ListContext {
                held: &held,
                ..context(&choice)
            },
        );
        assert_eq!(list.rows.len(), 2);
        assert_eq!(
            (list.rows[0].key.as_str(), list.rows[0].note.as_deref()),
            ("a", None)
        );
        assert_eq!(
            (list.rows[1].key.as_str(), list.rows[1].note.as_deref()),
            ("b", Some(ON_THE_HOST))
        );
    }

    #[test]
    fn the_ticked_tablet_says_what_became_of_it_in_the_session() {
        let devices = devices();
        let tablet = ForwardChoice::of(&devices[3]);
        let line = |session: &ForwardSession| session.row_line(DeckPlatform::MacOs);
        let mut session = ForwardSession::start(tablet.clone());
        assert_eq!(line(&session).0, "Connecting…");
        session.on_hello(host(UsbHidForward::Unknown, true));
        session.on_tablet_result(&result(
            TabletModeMsg::UsbTabletBridge,
            true,
            "The host reads the pen itself.",
        ));
        assert_eq!(
            line(&session),
            (
                "On Studio until you disconnect. The host reads the pen itself.".to_owned(),
                RowInk::Ok,
            )
        );
        session.on_tablet_result(&result(
            TabletModeMsg::DisabledMouseCompat,
            false,
            "bulk stream failed",
        ));
        assert_eq!(
            line(&session),
            (
                "Stopped on Studio. It's back on this Mac.".to_owned(),
                RowInk::Note,
            )
        );

        let mut refused = ForwardSession::start(tablet.clone());
        refused.on_hello(host(UsbHidForward::Unknown, true));
        refused.on_tablet_result(&result(
            TabletModeMsg::DisabledMouseCompat,
            false,
            "the tablet is not on the allow-list.",
        ));
        assert_eq!(
            line(&refused),
            (
                "Studio refused it: the tablet is not on the allow-list. It's back on this Mac. \
                 Your pen works as a pen instead."
                    .to_owned(),
                RowInk::Error,
            )
        );
        assert!(refused.refusal_status(DeckPlatform::MacOs).is_some());

        let mut cannot = ForwardSession::start(tablet.clone());
        cannot.on_hello(host(UsbHidForward::Unknown, false));
        assert_eq!(cannot.phase, ForwardPhase::HostCannot);
        assert_eq!(
            line(&cannot).0,
            "Studio can't take USB devices. It stays on this Mac. Your pen works as a pen instead."
        );
    }

    #[test]
    fn a_connection_keeps_the_mode_it_was_made_with_after_an_untick() {
        let devices = devices();
        let tablet = ForwardChoice::of(&devices[3]);
        // Connected with the tablet ticked; the user unticks it now.
        let mut session = ForwardSession::start(tablet.clone());
        let live = ForwardChoice::nothing();
        assert_eq!(live.tablet_mode(), TabletModeMsg::LocalTermination);
        assert_eq!(session.tablet_mode(), TabletModeMsg::UsbTabletBridge);
        let mut hello: ServerHelloMsg = serde_json::from_value(serde_json::json!({
            "type": "server_hello",
            "input_protocol_version": arcen_protocol::messages::PEN_INPUT_PROTOCOL_VERSION,
            "input_capabilities": {"pen": "available"},
        }))
        .unwrap();
        hello.usb_hard_v1 = true;
        session.on_hello(host(UsbHidForward::Unknown, true));
        let active = result(TabletModeMsg::UsbTabletBridge, true, "");
        assert!(session.answers(&active));
        // While the bridge is on, the pen stays the bridge's, whatever the
        // live setting says.
        assert_eq!(
            session.pen_mode(&hello, Some(&active)),
            TabletModeMsg::UsbTabletBridge
        );
        // The host's later "bridge stopped" still answers this connection,
        // and the pen falls back to Tablet support.
        let stopped = result(
            TabletModeMsg::DisabledMouseCompat,
            false,
            "bulk stream failed",
        );
        assert!(session.answers(&stopped));
        session.on_tablet_result(&active);
        session.on_tablet_result(&stopped);
        assert_eq!(session.phase, ForwardPhase::Ended);
        assert_eq!(
            session.pen_mode(&hello, Some(&stopped)),
            TabletModeMsg::LocalTermination
        );
    }

    #[test]
    fn a_bridge_asked_for_without_a_device_list_is_the_first_tablet_everywhere() {
        // What the command-line tools send: the bridge, nothing ticked.
        let session = ForwardSession::for_connection(
            ForwardChoice::nothing(),
            TabletModeMsg::UsbTabletBridge,
        );
        assert_eq!(session.asked, ForwardChoice::first_tablet());
        assert_eq!(session.tablet_mode(), TabletModeMsg::UsbTabletBridge);
        assert!(session.answers(&result(TabletModeMsg::UsbTabletBridge, true, "")));
        let tablet_support = ForwardSession::for_connection(
            ForwardChoice::nothing(),
            TabletModeMsg::LocalTermination,
        );
        assert_eq!(tablet_support.asked, ForwardChoice::nothing());
        let panel = ForwardChoice::of(&devices()[0]);
        assert_eq!(
            effective_choice(panel.clone(), TabletModeMsg::LocalTermination),
            panel
        );
    }

    #[test]
    fn only_the_ticked_tablet_may_stay_captured() {
        let captured = |vendor_id, product_id| UsbHardDeviceMsg {
            vendor_id,
            product_id,
            bcd_device: 0,
            device_class: 0,
            speed: arcen_usb_bridge::UsbSpeed::Full,
            hid_report_descriptors: Vec::new(),
            serial_number: None,
        };
        let ticked_a = ForwardChoice::device(0x056A, 0x0001, None, true);
        // Tablet A is ticked and unplugged; the component took tablet B.
        assert!(!captured_is_chosen(&ticked_a, &captured(0x056A, 0x0002)));
        assert!(captured_is_chosen(&ticked_a, &captured(0x056A, 0x0001)));
        assert!(captured_is_chosen(
            &ForwardChoice::first_tablet(),
            &captured(0x256C, 0x006D)
        ));
        assert!(!captured_is_chosen(
            &ForwardChoice::nothing(),
            &captured(1, 1)
        ));
        // Ticked with its serial number, only that tablet stays.
        let serial = ForwardChoice::device(0x056A, 0x0001, Some("T1".to_owned()), true);
        let mut other = captured(0x056A, 0x0001);
        other.serial_number = Some("T2".to_owned());
        assert!(!captured_is_chosen(&serial, &other));
        other.serial_number = Some("T1".to_owned());
        assert!(captured_is_chosen(&serial, &other));
        // A capture without a serial number is not another tablet.
        other.serial_number = None;
        assert!(captured_is_chosen(&serial, &other));
        assert!(!captured_is_chosen(&serial, &captured(0x056A, 0x0002)));
    }

    #[test]
    fn interfaces_become_one_classified_device_each_and_built_ins_are_left_out() {
        let interface =
            |product_id, transport: Option<&str>, descriptor: &[u8]| HidInterfaceFacts {
                vendor_id: 0x1234,
                product_id,
                name: Some(" Panel ".to_owned()),
                transport: transport.map(str::to_owned),
                report_descriptor: descriptor.to_vec(),
                serial: None,
            };
        let devices = devices_from_hid_interfaces(&[
            interface(1, Some("USB"), GAMEPAD),
            interface(1, Some("USB"), BOOT_KEYBOARD),
            interface(2, Some("SPI"), BOOT_KEYBOARD),
            interface(3, Some("Bluetooth"), GAMEPAD),
            interface(4, None, SYNTHETIC_TABLET_REPORT_DESCRIPTOR),
        ]);
        assert_eq!(devices.len(), 3, "{devices:?}");
        assert_eq!(devices[0].name, "Panel");
        assert_eq!(devices[0].key, "1234:0001");
        assert_eq!(devices[1].link, DeviceLink::Wireless);
        assert!(matches!(devices[2].admission, DeviceAdmission::Tablet(_)));
        let scanned = scanned_tablet("USB\\VID_056A&PID_0027\\1".to_owned(), 0x056A, 0x27, true);
        assert_eq!(device_kind(&scanned.admission), "Pen tablet");
        assert!(scanned.needs_preparing);
    }

    #[test]
    fn loading_empty_and_failed_lists_say_so() {
        let loading = device_list(&DeviceListing::Loading, context(&ForwardChoice::nothing()));
        assert!(loading.loading && loading.rows.is_empty());
        let empty = device_list(
            &DeviceListing::Listed(Vec::new()),
            context(&ForwardChoice::nothing()),
        );
        assert_eq!(
            empty.placeholder.as_deref(),
            Some("No USB devices on this Mac. Plug one in and it shows here.")
        );
        let failed = device_list(
            &DeviceListing::Failed("registry".to_owned()),
            context(&ForwardChoice::nothing()),
        );
        assert!(failed.retry);
        assert_eq!(
            failed.placeholder.as_deref(),
            Some("Arcen couldn't read the USB devices on this Mac.")
        );
        for (stage, line) in [
            (
                ComponentStage::NotInstalled,
                "Install the component above to forward a device.",
            ),
            (
                ComponentStage::NotRunning,
                "Forwarding starts once the component above is running.",
            ),
        ] {
            assert_eq!(list_line(stage), line);
        }
        let mut prepare = devices()[3].clone();
        prepare.needs_preparing = true;
        let list = device_list(
            &DeviceListing::Listed(vec![prepare]),
            context(&ForwardChoice::nothing()),
        );
        assert_eq!(list.rows[0].action, Some(RowAction::Prepare));
    }

    #[test]
    fn a_connection_captures_a_device_only_for_a_pier_that_takes_it() {
        let devices = devices();
        let [panel, _, keyboard, tablet, reader] = devices.as_slice() else {
            unreachable!()
        };
        for host in [UsbHidForward::Unknown, UsbHidForward::Off] {
            assert!(!may_offer(&panel.admission, host));
            assert!(may_offer(&tablet.admission, host), "tablets as before");
        }
        assert!(may_offer(&panel.admission, UsbHidForward::On));
        assert!(!may_offer(&keyboard.admission, UsbHidForward::On));
        assert!(!may_offer(&reader.admission, UsbHidForward::On));

        let hello = |tablets: bool, forwarding: Option<bool>| {
            let mut hello: ServerHelloMsg =
                serde_json::from_str(r#"{"type":"server_hello","codec":"h264"}"#).unwrap();
            hello.usb_hard_v1 = tablets;
            if let Some(forwarding) = forwarding {
                hello = hello.with_usb_hid_forward(forwarding);
            }
            hello
        };
        let plan = |tablet: bool, devices: &[ForwardTick], per_device: bool| ForwardPlan {
            tablet,
            devices: devices.to_vec(),
            per_device,
        };
        let choice = ForwardChoice::of(tablet);
        assert_eq!(
            forward_plan(&choice, &hello(true, None)),
            plan(true, &[], false)
        );
        assert_eq!(
            forward_plan(&choice, &hello(false, None)),
            plan(false, &[], false)
        );
        let panel_tick = ForwardTick::of(panel);
        let panel = ForwardChoice::of(panel);
        assert_eq!(
            forward_plan(&panel, &hello(true, None)),
            plan(false, &[], false)
        );
        // A Pier that forwards one device, in the hello.
        assert_eq!(
            forward_plan(&panel, &hello(true, Some(true))),
            plan(false, std::slice::from_ref(&panel_tick), false)
        );
        let pad_tick = ForwardTick::of(&devices[1]);
        let all = ForwardChoice::of(tablet)
            .with(panel_tick.clone())
            .with(pad_tick.clone());
        assert_eq!(
            forward_plan(&all, &hello(true, Some(true))),
            plan(true, &[], false),
            "a tablet fills the one place an older Pier has"
        );
        // A Pier that speaks the per-device records takes every device, up
        // to the most it holds.
        let many = |max| hello(true, Some(true)).with_usb_hard_devices(max);
        assert_eq!(
            forward_plan(&all, &many(16)),
            plan(true, &[panel_tick.clone(), pad_tick.clone()], true)
        );
        assert_eq!(
            forward_plan(&all, &many(2)),
            plan(true, std::slice::from_ref(&panel_tick), true)
        );
        assert_eq!(
            forward_plan(&all, &hello(true, Some(false)).with_usb_hard_devices(16)),
            plan(true, &[], true),
            "forwarding off on the Pier leaves only the tablet"
        );
        assert_eq!(asked_tablet_mode(false), TabletModeMsg::LocalTermination);
        assert_eq!(asked_tablet_mode(true), TabletModeMsg::UsbTabletBridge);
    }

    #[test]
    fn each_ticked_device_says_what_became_of_it_on_its_own() {
        let devices = devices();
        let choice = ForwardChoice::of(&devices[3])
            .with(ForwardTick::of(&devices[0]))
            .with(ForwardTick::of(&devices[1]));
        let mut session = ForwardSession::start(choice.clone());
        assert_eq!(session.devices.len(), 2);
        session.on_hello(host(UsbHidForward::On, true));
        let usb = |index: usize| UsbHardDeviceMsg {
            vendor_id: devices[index].vendor_id,
            product_id: devices[index].product_id,
            bcd_device: 0,
            device_class: 0,
            speed: arcen_usb_bridge::UsbSpeed::Full,
            hid_report_descriptors: Vec::new(),
            serial_number: None,
        };
        let generation = std::num::NonZeroU64::new(5).unwrap();
        session.on_asked(&ForwardTick::of(&devices[0]), 1);
        session.on_asked(&ForwardTick::of(&devices[1]), 2);
        // Another handle's answer, with the panel's ids, changes nothing.
        session.on_device_result(&UsbDeviceResultMsg::refused(7, &usb(0), "bogus"));
        assert_eq!(session.devices[0].phase, ForwardPhase::Connecting);
        session.on_device_result(&UsbDeviceResultMsg::attached(1, &usb(0), generation));
        session.on_device_result(&UsbDeviceResultMsg::refused(
            2,
            &usb(1),
            "the host's administrator denies \"game_controller\"",
        ));
        let line = |index: usize| {
            let phase = session.phase_of(&devices[index]).unwrap();
            session.line_for(phase, index == 3, DeckPlatform::MacOs)
        };
        assert_eq!(line(0).0, "On Studio until you disconnect.");
        assert_eq!(line(1).1, RowInk::Error);
        assert!(
            line(1)
                .0
                .starts_with("Studio refused it: the host's administrator denies"),
            "{:?}",
            line(1)
        );
        assert_eq!(
            line(3).0,
            "Connecting…",
            "the tablet waits for its own answer"
        );
        // The panel stops on the host; the pad's refusal stays.
        session.on_device_result(&UsbDeviceResultMsg::refused(1, &usb(0), "given back"));
        assert_eq!(session.devices[0].phase, ForwardPhase::Ended);
        assert!(matches!(
            session.devices[1].phase,
            ForwardPhase::Refused { .. }
        ));
        session.on_not_captured(&ForwardTick::of(&devices[1]));
        assert!(matches!(
            session.devices[1].phase,
            ForwardPhase::Refused { .. }
        ));
        // A host that forwards nothing names every device at once.
        let mut off = ForwardSession::start(choice);
        off.on_hello(host(UsbHidForward::Off, true));
        assert!(
            off.devices
                .iter()
                .all(|device| device.phase == ForwardPhase::HostCannot)
        );
    }

    #[test]
    fn a_host_with_usb_passthrough_disabled_gives_its_reason_for_tablets_and_devices() {
        let reason = PIER_REASON;
        let hello =
            serde_json::from_str::<ServerHelloMsg>(r#"{"type":"server_hello","codec":"h264"}"#)
                .unwrap()
                .with_usb_hid_forward(false)
                .with_usb_passthrough_disabled(reason);
        let facts = HostFacts::from_hello("Studio", &hello);
        assert_eq!(facts.passthrough_disabled.as_deref(), Some(reason));
        let expected = format!("Studio: {reason}");
        assert_eq!(facts.refusal(true), Some(expected.clone()));
        assert_eq!(facts.refusal(false), Some(expected));
        // A host that did not say so keeps the Deck's own wording.
        let off = host(UsbHidForward::Off, false);
        assert!(
            off.refusal(false)
                .is_some_and(|line| line.contains("administrator"))
        );
        assert_eq!(
            off.refusal(true).as_deref(),
            Some("Studio can't take USB devices.")
        );
    }

    /// The words a Pier sends (`arcen_session::pier_config`).
    const PIER_REASON: &str = "USB passthrough is disabled on this host by its administrator \
         (usb.passthrough is \"disabled\" in the Pier configuration)";
}
