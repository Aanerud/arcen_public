// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! [`EmulatedHidDevice`]: emulated USB HID devices that are not pen tablets
//! (ADR 0030), so lab runs prove HID device forwarding end to end without
//! hardware. They are presented through the same [`crate::SyntheticDevice`],
//! [`crate::UsbExporter::forwarded`] admission, HID view and wire path as a
//! captured device.
//!
//! - [`EmulatedHidDevice::gamepad`]: a generic HID game pad (Generic Desktop
//!   Gamepad: 16 buttons, X, Y, Z and Rz, a hat switch) on one interface, in
//!   the lab identity `ffff:a2d1` (the reserved lab vendor id,
//!   [`crate::ARCEN_LAB_VENDOR_ID`]). Its report descriptor is authored from
//!   the HID Usage Tables for Arcen's tests.
//! - [`EmulatedHidDevice::resolve_panel`]: the colour grading panel's
//!   composite device (`1edb:da0f`), whose device and configuration
//!   descriptors are the device's own as a public capture records them
//!   (vendor interface, DFU interface, HID interface), with the authored
//!   vendor-page report descriptor of
//!   [`crate::descriptor_fixtures::COLOUR_PANEL_REPORT_ITEMS`]. The HID view
//!   hides its vendor and DFU interfaces.
//! - [`EmulatedHidDevice::dualsense_ids`]: a lab game pad that carries a
//!   `DualSense`'s vendor and product ids (`054c:0ce6`) and nothing else of
//!   it: its report layout is Arcen's own, so software that reads a
//!   `DualSense` by its ids misreads it. The ids are what a host matches its
//!   drivers on, and they are all this device is for: macOS binds
//!   `IOHIDEventDummyService` to them, not an event driver, so it proves the
//!   macOS Pier's keep path (ADR 0030 decision 6).
//!
//! All answer the standard and HID class requests a host sends while it
//! enumerates and binds a HID driver, carry a serial number string, and
//! play a scripted input sequence ([`EmulatedHidDevice::script`]).

use crate::descriptor_fixtures::{
    COLOUR_PANEL_CONFIGURATION_DESCRIPTOR, COLOUR_PANEL_DEVICE_DESCRIPTOR,
    COLOUR_PANEL_REPORT_ITEMS,
};
use crate::{
    ARCEN_LAB_VENDOR_ID, AlternateSetting, CapturedDeviceFacts, ControlResponse, DescriptorError,
    DeviceSnapshot, EmulatedUsbFunction, EndpointAddress, InterfaceNumber,
    InterfaceReportDescriptor, RawDescriptors, SetupPacket, UsbDeviceId, UsbSpeed,
    parse_configuration_descriptor,
};

/// The emulated game pad's product id under the lab vendor id.
pub const EMULATED_GAMEPAD_PRODUCT_ID: u16 = 0xA2D1;
/// The emulated game pad's serial number.
pub const EMULATED_GAMEPAD_SERIAL: &str = "ARCEN-LAB-GAMEPAD-1";
/// The emulated panel's serial number.
pub const EMULATED_PANEL_SERIAL: &str = "ARCEN-LAB-PANEL-1";
/// The game pad's interrupt IN endpoint.
pub const EMULATED_GAMEPAD_IN: EndpointAddress = EndpointAddress(0x81);
/// The panel's interrupt IN endpoint (on its HID interface, 2).
pub const EMULATED_PANEL_IN: EndpointAddress = EndpointAddress(0x81);
/// The panel's interrupt OUT endpoint (output reports: lamps).
pub const EMULATED_PANEL_OUT: EndpointAddress = EndpointAddress(0x01);
/// The game pad's hat switch value for "not pressed" (outside 0–7).
pub const GAMEPAD_HAT_NULL: u8 = 8;
/// The game pad's report descriptor: Generic Desktop Gamepad with 16
/// buttons, X, Y, Z and Rz (0–255), and an eight-way hat switch with a null
/// state, padded to a byte. Report (7 bytes, no report id):
/// `[buttons 1–8, buttons 9–16, x, y, z, rz, hat]`.
pub const EMULATED_GAMEPAD_REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x05, // Usage (Gamepad)
    0xA1, 0x01, // Collection (Application)
    0x05, 0x09, //   Usage Page (Button)
    0x19, 0x01, //   Usage Minimum (1)
    0x29, 0x10, //   Usage Maximum (16)
    0x15, 0x00, //   Logical Minimum (0)
    0x25, 0x01, //   Logical Maximum (1)
    0x75, 0x01, //   Report Size (1)
    0x95, 0x10, //   Report Count (16)
    0x81, 0x02, //   Input (Data,Var,Abs)
    0x05, 0x01, //   Usage Page (Generic Desktop)
    0x09, 0x30, //   Usage (X)
    0x09, 0x31, //   Usage (Y)
    0x09, 0x32, //   Usage (Z)
    0x09, 0x35, //   Usage (Rz)
    0x15, 0x00, //   Logical Minimum (0)
    0x26, 0xFF, 0x00, //   Logical Maximum (255)
    0x75, 0x08, //   Report Size (8)
    0x95, 0x04, //   Report Count (4)
    0x81, 0x02, //   Input (Data,Var,Abs)
    0x09, 0x39, //   Usage (Hat switch)
    0x15, 0x00, //   Logical Minimum (0)
    0x25, 0x07, //   Logical Maximum (7)
    0x35, 0x00, //   Physical Minimum (0)
    0x46, 0x3B, 0x01, //   Physical Maximum (315)
    0x65, 0x14, //   Unit (degrees)
    0x75, 0x04, //   Report Size (4)
    0x95, 0x01, //   Report Count (1)
    0x81, 0x42, //   Input (Data,Var,Abs,Null)
    0x65, 0x00, //   Unit (none)
    0x45, 0x00, //   Physical Maximum (0)
    0x75, 0x04, //   Report Size (4)
    0x95, 0x01, //   Report Count (1)
    0x81, 0x03, //   Input (Const): padding
    0xC0, // End Collection
];

/// The lab pad with `DualSense` ids: its vendor id (a `DualSense`'s).
pub const EMULATED_DUALSENSE_VENDOR_ID: u16 = 0x054C;
/// Its product id (a `DualSense`'s).
pub const EMULATED_DUALSENSE_PRODUCT_ID: u16 = 0x0CE6;
/// Its serial number.
pub const EMULATED_DUALSENSE_SERIAL: &str = "ARCEN-LAB-DUALSENSE-IDS-1";
/// Its interrupt IN endpoint.
pub const EMULATED_DUALSENSE_IN: EndpointAddress = EndpointAddress(0x81);
/// Its input report's length, the report id included.
pub const EMULATED_DUALSENSE_REPORT_LEN: usize = 64;
/// Its vendor usage page (Arcen's lab page; not Apple's `0xFF00`).
pub const EMULATED_LAB_VENDOR_PAGE: u16 = 0xFF42;

/// The lab pad with `DualSense` ids: its report descriptor, Arcen's own,
/// written from the HID Usage Tables' Generic Desktop, Button and Hat
/// switch items. Input report 1, 64 bytes with its id:
/// `[1, buttons 1–8, buttons 9–16, hat | padding, x, y, rx, ry, z, rz,
/// sequence (u16 LE), 52 bytes of constant padding]`. No output or feature
/// report.
pub const EMULATED_DUALSENSE_REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x05, // Usage (Gamepad)
    0xA1, 0x01, // Collection (Application)
    0x85, 0x01, //   Report ID (1)
    0x05, 0x09, //   Usage Page (Button)
    0x19, 0x01, //   Usage Minimum (1)
    0x29, 0x10, //   Usage Maximum (16)
    0x15, 0x00, //   Logical Minimum (0)
    0x25, 0x01, //   Logical Maximum (1)
    0x75, 0x01, //   Report Size (1)
    0x95, 0x10, //   Report Count (16)
    0x81, 0x02, //   Input (Data,Var,Abs)
    0x05, 0x01, //   Usage Page (Generic Desktop)
    0x09, 0x39, //   Usage (Hat switch)
    0x25, 0x07, //   Logical Maximum (7)
    0x75, 0x04, //   Report Size (4)
    0x95, 0x01, //   Report Count (1)
    0x81, 0x42, //   Input (Data,Var,Abs,Null)
    0x81, 0x03, //   Input (Const): 4 bits of padding
    0x09, 0x30, //   Usage (X)
    0x09, 0x31, //   Usage (Y)
    0x09, 0x33, //   Usage (Rx)
    0x09, 0x34, //   Usage (Ry)
    0x09, 0x32, //   Usage (Z)
    0x09, 0x35, //   Usage (Rz)
    0x26, 0xFF, 0x00, //   Logical Maximum (255)
    0x75, 0x08, //   Report Size (8)
    0x95, 0x06, //   Report Count (6)
    0x81, 0x02, //   Input (Data,Var,Abs)
    0x06, 0x42, 0xFF, //   Usage Page (Arcen lab vendor page 0xFF42)
    0x09, 0x01, //   Usage (1): report sequence
    0x27, 0xFF, 0xFF, 0x00, 0x00, //   Logical Maximum (65535)
    0x75, 0x10, //   Report Size (16)
    0x95, 0x01, //   Report Count (1)
    0x81, 0x02, //   Input (Data,Var,Abs)
    0x75, 0x08, //   Report Size (8)
    0x95, 0x34, //   Report Count (52)
    0x81, 0x03, //   Input (Const): padding to 64 bytes
    0xC0, // End Collection
];

const REQUEST_GET_STATUS: u8 = 0x00;
const REQUEST_CLEAR_FEATURE: u8 = 0x01;
const REQUEST_SET_FEATURE: u8 = 0x03;
const REQUEST_SET_ADDRESS: u8 = 0x05;
const REQUEST_GET_DESCRIPTOR: u8 = 0x06;
const REQUEST_GET_CONFIGURATION: u8 = 0x08;
const REQUEST_SET_CONFIGURATION: u8 = 0x09;
const REQUEST_GET_INTERFACE: u8 = 0x0A;
const REQUEST_SET_INTERFACE: u8 = 0x0B;
const HID_GET_REPORT: u8 = 0x01;
const HID_GET_IDLE: u8 = 0x02;
const HID_GET_PROTOCOL: u8 = 0x03;
const HID_SET_REPORT: u8 = 0x09;
const HID_SET_IDLE: u8 = 0x0A;
const HID_SET_PROTOCOL: u8 = 0x0B;
const DESCRIPTOR_DEVICE: u8 = 0x01;
const DESCRIPTOR_CONFIGURATION: u8 = 0x02;
const DESCRIPTOR_STRING: u8 = 0x03;
const DESCRIPTOR_INTERFACE: u8 = 0x04;
const DESCRIPTOR_HID: u8 = 0x21;
const DESCRIPTOR_REPORT: u8 = 0x22;
const USB_CLASS_HID: u8 = 0x03;

/// Which emulated device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EmulatedHidKind {
    /// [`EmulatedHidDevice::gamepad`].
    Gamepad,
    /// [`EmulatedHidDevice::resolve_panel`].
    ResolvePanel,
    /// [`EmulatedHidDevice::dualsense_ids`].
    DualSenseIds,
}

impl EmulatedHidKind {
    /// Every one, in order.
    pub const ALL: [Self; 3] = [Self::Gamepad, Self::ResolvePanel, Self::DualSenseIds];

    /// The name lab tools use (`--usb-emulate gamepad`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Gamepad => "gamepad",
            Self::ResolvePanel => "resolve-panel",
            Self::DualSenseIds => "dualsense-ids",
        }
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }

    /// Its USB identity.
    #[must_use]
    pub fn identity(self) -> UsbDeviceId {
        let device = match self {
            Self::Gamepad => gamepad_device_descriptor().to_vec(),
            Self::ResolvePanel => COLOUR_PANEL_DEVICE_DESCRIPTOR.to_vec(),
            Self::DualSenseIds => dualsense_device_descriptor().to_vec(),
        };
        UsbDeviceId {
            vendor_id: u16::from_le_bytes([device[8], device[9]]),
            product_id: u16::from_le_bytes([device[10], device[11]]),
            bcd_device: u16::from_le_bytes([device[12], device[13]]),
        }
    }

    /// Its serial number string.
    #[must_use]
    pub const fn serial(self) -> &'static str {
        match self {
            Self::Gamepad => EMULATED_GAMEPAD_SERIAL,
            Self::ResolvePanel => EMULATED_PANEL_SERIAL,
            Self::DualSenseIds => EMULATED_DUALSENSE_SERIAL,
        }
    }

    /// The interrupt IN endpoint its scripted reports arrive on.
    #[must_use]
    pub const fn input_endpoint(self) -> EndpointAddress {
        match self {
            Self::Gamepad => EMULATED_GAMEPAD_IN,
            Self::ResolvePanel => EMULATED_PANEL_IN,
            Self::DualSenseIds => EMULATED_DUALSENSE_IN,
        }
    }

    /// The device emulating it.
    #[must_use]
    pub fn device(self) -> EmulatedHidDevice {
        match self {
            Self::Gamepad => EmulatedHidDevice::gamepad(),
            Self::ResolvePanel => EmulatedHidDevice::resolve_panel(),
            Self::DualSenseIds => EmulatedHidDevice::dualsense_ids(),
        }
    }

    /// Its scripted input sequence (see [`EmulatedHidDevice::script`]).
    #[must_use]
    pub fn script(self) -> Vec<EmulatedHidReport> {
        match self {
            Self::Gamepad => gamepad_scripted_sequence(),
            Self::ResolvePanel => panel_scripted_sequence(),
            Self::DualSenseIds => dualsense_ids_scripted_sequence(),
        }
    }
}

/// One game pad state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GamepadState {
    /// Buttons 1–16, bit 0 is button 1.
    pub buttons: u16,
    pub x: u8,
    pub y: u8,
    pub z: u8,
    pub rz: u8,
    /// 0 (north) to 7 clockwise; [`GAMEPAD_HAT_NULL`] when released.
    pub hat: u8,
}

impl Default for GamepadState {
    fn default() -> Self {
        Self {
            buttons: 0,
            x: 0x80,
            y: 0x80,
            z: 0x80,
            rz: 0x80,
            hat: GAMEPAD_HAT_NULL,
        }
    }
}

impl GamepadState {
    /// The 7-byte input report.
    #[must_use]
    pub fn encode(self) -> [u8; 7] {
        let [low, high] = self.buttons.to_le_bytes();
        [low, high, self.x, self.y, self.z, self.rz, self.hat & 0x0F]
    }

    /// The lab pad with `DualSense` ids' input report 1
    /// ([`EMULATED_DUALSENSE_REPORT_DESCRIPTOR`]): Rx and Ry centred,
    /// `sequence` after the axes, the padding zero.
    #[must_use]
    pub fn encode_dualsense_ids(self, sequence: u16) -> Vec<u8> {
        let mut report = vec![0_u8; EMULATED_DUALSENSE_REPORT_LEN];
        let [low, high] = self.buttons.to_le_bytes();
        let [sequence_low, sequence_high] = sequence.to_le_bytes();
        report[..12].copy_from_slice(&[
            1,
            low,
            high,
            self.hat & 0x0F,
            self.x,
            self.y,
            0x80,
            0x80,
            self.z,
            self.rz,
            sequence_low,
            sequence_high,
        ]);
        report
    }
}

/// One step of a scripted input sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmulatedHidReport {
    /// What the step shows, for logs.
    pub phase: &'static str,
    /// The input report, as the device sends it.
    pub report: Vec<u8>,
}

/// The game pad's scripted sequence: centred; buttons 1–4 pressed and
/// released one at a time; the hat round the four directions; X and Y to
/// both ends; Z and Rz to both ends; centred again.
#[must_use]
pub fn gamepad_scripted_sequence() -> Vec<EmulatedHidReport> {
    gamepad_steps()
        .into_iter()
        .map(|(phase, state)| EmulatedHidReport {
            phase,
            report: state.encode().to_vec(),
        })
        .collect()
}

/// The lab pad with `DualSense` ids' scripted sequence: the game pad's
/// ([`gamepad_scripted_sequence`]) in its report 1, numbered.
#[must_use]
pub fn dualsense_ids_scripted_sequence() -> Vec<EmulatedHidReport> {
    gamepad_steps()
        .into_iter()
        .zip(0_u16..)
        .map(|((phase, state), sequence)| EmulatedHidReport {
            phase,
            report: state.encode_dualsense_ids(sequence),
        })
        .collect()
}

fn gamepad_steps() -> Vec<(&'static str, GamepadState)> {
    let step = |phase, state: GamepadState| (phase, state);
    let neutral = GamepadState::default();
    let mut steps = vec![step("centred", neutral)];
    for (phase, button) in [
        ("button 1", 0),
        ("button 2", 1),
        ("button 3", 2),
        ("button 4", 3),
    ] {
        steps.push(step(
            phase,
            GamepadState {
                buttons: 1 << button,
                ..neutral
            },
        ));
        steps.push(step("released", neutral));
    }
    for (phase, hat) in [
        ("hat north", 0),
        ("hat east", 2),
        ("hat south", 4),
        ("hat west", 6),
    ] {
        steps.push(step(phase, GamepadState { hat, ..neutral }));
    }
    steps.push(step("hat released", neutral));
    for (phase, x, y) in [
        ("stick left", 0x00, 0x80),
        ("stick right", 0xFF, 0x80),
        ("stick up", 0x80, 0x00),
        ("stick down", 0x80, 0xFF),
    ] {
        steps.push(step(phase, GamepadState { x, y, ..neutral }));
    }
    for (phase, z, rz) in [
        ("z low", 0x00, 0x80),
        ("z high", 0xFF, 0x80),
        ("rz low", 0x80, 0x00),
        ("rz high", 0x80, 0xFF),
    ] {
        steps.push(step(phase, GamepadState { z, rz, ..neutral }));
    }
    steps.push(step("centred", neutral));
    steps
}

/// The panel's scripted sequence on its 8-byte input report 2: each of its
/// first four bytes set and cleared in turn, then idle.
#[must_use]
pub fn panel_scripted_sequence() -> Vec<EmulatedHidReport> {
    let report = |byte: Option<usize>| {
        let mut report = vec![0_u8; 9];
        report[0] = 2;
        if let Some(byte) = byte {
            report[1 + byte] = 0x01;
        }
        report
    };
    let mut steps = vec![EmulatedHidReport {
        phase: "idle",
        report: report(None),
    }];
    for (phase, byte) in [
        ("control 1", 0),
        ("control 2", 1),
        ("control 3", 2),
        ("control 4", 3),
    ] {
        steps.push(EmulatedHidReport {
            phase,
            report: report(Some(byte)),
        });
        steps.push(EmulatedHidReport {
            phase: "released",
            report: report(None),
        });
    }
    steps
}

fn gamepad_device_descriptor() -> [u8; 18] {
    let [vid_lo, vid_hi] = ARCEN_LAB_VENDOR_ID.to_le_bytes();
    let [pid_lo, pid_hi] = EMULATED_GAMEPAD_PRODUCT_ID.to_le_bytes();
    [
        18, 1, 0x00, 0x02, 0, 0, 0, 64, vid_lo, vid_hi, pid_lo, pid_hi, 0x00, 0x01, 1, 2, 3, 1,
    ]
}

fn dualsense_device_descriptor() -> [u8; 18] {
    let [vid_lo, vid_hi] = EMULATED_DUALSENSE_VENDOR_ID.to_le_bytes();
    let [pid_lo, pid_hi] = EMULATED_DUALSENSE_PRODUCT_ID.to_le_bytes();
    [
        18, 1, 0x00, 0x02, 0, 0, 0, 64, vid_lo, vid_hi, pid_lo, pid_hi, 0x00, 0x01, 1, 2, 3, 1,
    ]
}

fn dualsense_configuration_descriptor() -> Vec<u8> {
    let [report_lo, report_hi] = u16::try_from(EMULATED_DUALSENSE_REPORT_DESCRIPTOR.len())
        .unwrap_or(u16::MAX)
        .to_le_bytes();
    vec![
        9, 2, 34, 0, 1, 1, 0, 0x80, 250, // configuration
        9, 4, 0, 0, 1, 3, 0, 0, 0, // HID interface, no boot protocol
        9, 0x21, 0x11, 0x01, 0, 1, 0x22, report_lo, report_hi, // HID 1.11
        7, 5, 0x81, 3, 64, 0, 4, // interrupt IN 1, 64 bytes, 4 ms
    ]
}

fn gamepad_configuration_descriptor() -> Vec<u8> {
    let [report_lo, report_hi] = u16::try_from(EMULATED_GAMEPAD_REPORT_DESCRIPTOR.len())
        .unwrap_or(u16::MAX)
        .to_le_bytes();
    vec![
        9, 2, 34, 0, 1, 1, 0, 0x80, 50, // configuration
        9, 4, 0, 0, 1, 3, 0, 0, 0, // HID interface, no boot protocol
        9, 0x21, 0x11, 0x01, 0, 1, 0x22, report_lo, report_hi, // HID 1.11
        7, 5, 0x81, 3, 8, 0, 4, // interrupt IN 1, 8 bytes, 4 ms
    ]
}

/// The panel's configuration descriptor with its HID descriptor declaring
/// the unpadded report descriptor's length.
fn panel_configuration_descriptor() -> Vec<u8> {
    let mut configuration = COLOUR_PANEL_CONFIGURATION_DESCRIPTOR.to_vec();
    let [report_lo, report_hi] = u16::try_from(COLOUR_PANEL_REPORT_ITEMS.len())
        .unwrap_or(u16::MAX)
        .to_le_bytes();
    for (_, hid) in hid_descriptors(&configuration) {
        configuration[hid + 7] = report_lo;
        configuration[hid + 8] = report_hi;
    }
    configuration
}

/// `(interface, offset)` of every HID class descriptor in a configuration.
fn hid_descriptors(configuration: &[u8]) -> Vec<(u8, usize)> {
    let mut found = Vec::new();
    let mut interface: Option<(u8, u8)> = None;
    let mut offset = 0;
    while offset + 2 <= configuration.len() {
        let length = usize::from(configuration[offset]);
        if length < 2 || offset + length > configuration.len() {
            break;
        }
        match configuration[offset + 1] {
            DESCRIPTOR_INTERFACE if length >= 9 => {
                interface = Some((configuration[offset + 2], configuration[offset + 5]));
            }
            DESCRIPTOR_HID if length >= 9 => {
                if let Some((number, USB_CLASS_HID)) = interface {
                    found.push((number, offset));
                }
            }
            _ => {}
        }
        offset += length;
    }
    found
}

fn string_descriptor(value: &str) -> Vec<u8> {
    let utf16: Vec<u16> = value.encode_utf16().collect();
    let total = 2 + utf16.len() * 2;
    let mut bytes = Vec::with_capacity(total);
    bytes.push(u8::try_from(total).unwrap_or(u8::MAX));
    bytes.push(DESCRIPTOR_STRING);
    for unit in utf16 {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

fn truncate(mut data: Vec<u8>, requested: u16) -> ControlResponse {
    data.truncate(usize::from(requested));
    ControlResponse::Data(data)
}

/// An emulated HID device that is not a pen tablet (see the module docs).
#[derive(Debug, Clone)]
pub struct EmulatedHidDevice {
    kind: EmulatedHidKind,
    device: Vec<u8>,
    configuration: Vec<u8>,
    /// `(interface, report descriptor)` of each HID interface.
    reports: Vec<(u8, &'static [u8])>,
    /// Manufacturer, product and serial number (string indexes 1–3).
    strings: [&'static str; 3],
    interrupt_in: Vec<EndpointAddress>,
    interrupt_out: Vec<EndpointAddress>,
    configuration_value: u8,
    idle_rate: u8,
    protocol: u8,
    last_input: Vec<u8>,
    outputs: usize,
}

impl EmulatedHidDevice {
    /// The generic HID game pad (see the module docs).
    #[must_use]
    pub fn gamepad() -> Self {
        Self {
            kind: EmulatedHidKind::Gamepad,
            device: gamepad_device_descriptor().to_vec(),
            configuration: gamepad_configuration_descriptor(),
            reports: vec![(0, EMULATED_GAMEPAD_REPORT_DESCRIPTOR)],
            strings: ["Arcen lab", "Game pad (lab)", EMULATED_GAMEPAD_SERIAL],
            interrupt_in: vec![EMULATED_GAMEPAD_IN],
            interrupt_out: Vec::new(),
            configuration_value: 0,
            idle_rate: 0,
            protocol: 1,
            last_input: GamepadState::default().encode().to_vec(),
            outputs: 0,
        }
    }

    /// The lab pad with `DualSense` ids (see the module docs).
    #[must_use]
    pub fn dualsense_ids() -> Self {
        Self {
            kind: EmulatedHidKind::DualSenseIds,
            device: dualsense_device_descriptor().to_vec(),
            configuration: dualsense_configuration_descriptor(),
            reports: vec![(0, EMULATED_DUALSENSE_REPORT_DESCRIPTOR)],
            strings: [
                "Arcen lab",
                "Pad with DualSense ids (lab)",
                EMULATED_DUALSENSE_SERIAL,
            ],
            interrupt_in: vec![EMULATED_DUALSENSE_IN],
            interrupt_out: Vec::new(),
            configuration_value: 0,
            idle_rate: 0,
            protocol: 1,
            last_input: GamepadState::default().encode_dualsense_ids(0),
            outputs: 0,
        }
    }

    /// The colour grading panel's composite device (see the module docs).
    #[must_use]
    pub fn resolve_panel() -> Self {
        Self {
            kind: EmulatedHidKind::ResolvePanel,
            device: COLOUR_PANEL_DEVICE_DESCRIPTOR.to_vec(),
            configuration: panel_configuration_descriptor(),
            reports: vec![(2, COLOUR_PANEL_REPORT_ITEMS)],
            strings: ["Arcen lab", "Colour panel (lab)", EMULATED_PANEL_SERIAL],
            interrupt_in: vec![EMULATED_PANEL_IN],
            interrupt_out: vec![EMULATED_PANEL_OUT],
            configuration_value: 0,
            idle_rate: 0,
            protocol: 1,
            last_input: panel_scripted_sequence()[0].report.clone(),
            outputs: 0,
        }
    }

    /// Which device this is.
    #[must_use]
    pub const fn kind(&self) -> EmulatedHidKind {
        self.kind
    }

    /// Output reports the host sent (interrupt OUT and `SET_REPORT`).
    #[must_use]
    pub const fn outputs(&self) -> usize {
        self.outputs
    }

    /// Remembers the input a `GET_REPORT(Input)` answers with.
    pub fn set_input(&mut self, report: &[u8]) {
        self.last_input = report.to_vec();
    }

    /// Its scripted input sequence.
    #[must_use]
    pub fn script(&self) -> Vec<EmulatedHidReport> {
        self.kind.script()
    }

    fn report_descriptor(&self, interface: u8) -> Option<&'static [u8]> {
        self.reports
            .iter()
            .find(|(number, _)| *number == interface)
            .map(|(_, descriptor)| *descriptor)
    }

    fn descriptor(&self, setup: SetupPacket) -> ControlResponse {
        let [interface, _] = setup.index.to_le_bytes();
        let data = match (setup.descriptor_type(), setup.descriptor_index()) {
            (DESCRIPTOR_DEVICE, 0) => self.device.clone(),
            (DESCRIPTOR_CONFIGURATION, 0) => self.configuration.clone(),
            (DESCRIPTOR_STRING, 0) => vec![4, 3, 0x09, 0x04],
            (DESCRIPTOR_STRING, index @ 1..=3) => {
                string_descriptor(self.strings[usize::from(index - 1)])
            }
            (DESCRIPTOR_HID, 0) => match hid_descriptors(&self.configuration)
                .into_iter()
                .find(|(number, _)| *number == interface)
            {
                Some((_, offset)) => self.configuration[offset..offset + 9].to_vec(),
                None => return ControlResponse::Stall,
            },
            (DESCRIPTOR_REPORT, 0) => match self.report_descriptor(interface) {
                Some(descriptor) => descriptor.to_vec(),
                None => return ControlResponse::Stall,
            },
            _ => return ControlResponse::Stall,
        };
        truncate(data, setup.length)
    }
}

impl EmulatedUsbFunction for EmulatedHidDevice {
    fn captured_facts(&self) -> Result<CapturedDeviceFacts, DescriptorError> {
        let identity = self.kind.identity();
        Ok(CapturedDeviceFacts {
            snapshot: DeviceSnapshot {
                id: identity,
                device_class: self.device[4],
                configuration: parse_configuration_descriptor(&self.configuration)?,
            },
            speed: UsbSpeed::Full,
            report_descriptors: self
                .reports
                .iter()
                .map(|(interface, descriptor)| InterfaceReportDescriptor {
                    interface: *interface,
                    descriptor: descriptor.to_vec(),
                })
                .collect(),
        })
    }

    fn control(&mut self, setup: SetupPacket, data: &[u8]) -> ControlResponse {
        let direction_in = setup.request_type & 0x80 != 0;
        let kind = (setup.request_type >> 5) & 0x03;
        let recipient = setup.request_type & 0x1F;
        let [interface, _] = setup.index.to_le_bytes();
        let hid_interface = recipient == 1 && self.report_descriptor(interface).is_some();
        match (kind, setup.request, direction_in, recipient) {
            (0, REQUEST_GET_STATUS, true, _) => truncate(vec![0, 0], setup.length),
            (0, REQUEST_CLEAR_FEATURE | REQUEST_SET_FEATURE, false, _)
            | (0, REQUEST_SET_ADDRESS, false, 0) => ControlResponse::Ack,
            (0, REQUEST_GET_DESCRIPTOR, true, _) => self.descriptor(setup),
            (0, REQUEST_GET_CONFIGURATION, true, 0) => {
                truncate(vec![self.configuration_value], setup.length)
            }
            (0, REQUEST_SET_CONFIGURATION, false, 0) if setup.value <= 1 => {
                self.configuration_value = u8::try_from(setup.value).unwrap_or_default();
                ControlResponse::Ack
            }
            (0, REQUEST_GET_INTERFACE, true, 1) => truncate(vec![0], setup.length),
            (0, REQUEST_SET_INTERFACE, false, 1) if setup.value == 0 => ControlResponse::Ack,
            (1, HID_GET_REPORT, true, 1) if hid_interface && setup.value >> 8 == 1 => {
                truncate(self.last_input.clone(), setup.length)
            }
            (1, HID_SET_REPORT, false, 1) if hid_interface => {
                self.outputs += 1;
                let _ = data;
                ControlResponse::Ack
            }
            (1, HID_GET_IDLE, true, 1) if hid_interface => {
                truncate(vec![self.idle_rate], setup.length)
            }
            (1, HID_GET_PROTOCOL, true, 1) if hid_interface => {
                truncate(vec![self.protocol], setup.length)
            }
            (1, HID_SET_IDLE, false, 1) if hid_interface => {
                self.idle_rate = setup.value.to_be_bytes()[0];
                ControlResponse::Ack
            }
            (1, HID_SET_PROTOCOL, false, 1) if hid_interface && setup.value <= 1 => {
                self.protocol = u8::try_from(setup.value).unwrap_or_default();
                ControlResponse::Ack
            }
            _ => ControlResponse::Stall,
        }
    }

    fn primary_interrupt_in(&self) -> EndpointAddress {
        self.kind.input_endpoint()
    }

    fn has_interrupt_in(&self, endpoint: EndpointAddress) -> bool {
        self.interrupt_in.contains(&endpoint)
    }

    fn has_alternate(&self, interface: InterfaceNumber, alternate: AlternateSetting) -> bool {
        alternate.0 == 0
            && hid_descriptors(&self.configuration)
                .iter()
                .any(|(number, _)| *number == interface.0)
    }

    fn raw_descriptors(&self) -> Option<RawDescriptors> {
        Some(RawDescriptors {
            device: self.device.clone(),
            configuration: self.configuration.clone(),
        })
    }

    fn interrupt_out(&mut self, endpoint: EndpointAddress, _data: &[u8]) -> bool {
        if self.interrupt_out.contains(&endpoint) {
            self.outputs += 1;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
#[path = "emulated_hid_tests.rs"]
mod tests;
