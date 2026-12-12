// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The session's devices: Settings › USB forwarding holds this Deck's
//! default, and a session starts from it and changes it for itself through
//! its Devices menu. A tick there means the device is on the host; no tick,
//! on this computer. A session's change never reaches Settings, and lasts
//! through reconnects until the session ends.
//!
//! This module decides the menu's rows, the notices and the commands; the
//! shells draw the rows (the Mac's menu bar, a PC's menu bar and
//! connection bar) and carry out the commands. It draws nothing.

use std::collections::BTreeMap;

use arcen_protocol::messages::{UsbDeviceResultMsg, UsbHidForward};
use arcen_usb_bridge::{DeckPlatform, DeviceAdmission};

use crate::hid_devices::{
    AttachedDevice, ComponentStage, ForwardChoice, ForwardPhase, ForwardSession, ForwardTick,
    RowInk, device_note,
};

/// The error a Deck's services give for a device they cannot capture at all
/// ([`crate::DeckServices::start_usb_device_responder`]'s default).
pub const CAPTURE_UNSUPPORTED: &str = "this Deck forwards tablets only";
/// The start of a capture error that says another application on this
/// computer holds the device.
pub const CAPTURE_IN_USE_PREFIX: &str = "in use:";

/// How long a notice about a move stays, in seconds.
pub const MOVE_NOTICE_SECONDS: f64 = 2.5;
/// How long a refusal, or a device in use, stays, in seconds.
pub const ATTENTION_NOTICE_SECONDS: f64 = 6.0;

/// Why this Deck did not send a device the session ticked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotSent {
    /// This computer's component cannot capture this kind of device yet.
    Unsupported,
    /// Another application on this computer holds it.
    InUse,
    /// The host takes devices only when connecting (a Pier without the
    /// per-device records).
    HostNeedsUpdate,
    /// A tablet this host's Pier refused before, with the Pier's reason
    /// ([`crate::tablet_refusals`]): it stays here and the pen uses Tablet
    /// support, without asking again.
    RefusedBefore(String),
    /// Anything else, with the reason for the log.
    Failed(String),
}

impl NotSent {
    /// The kind of a capture error from a Deck's services.
    #[must_use]
    pub fn from_capture_error(error: &str) -> Self {
        if error == CAPTURE_UNSUPPORTED {
            Self::Unsupported
        } else if error.starts_with(CAPTURE_IN_USE_PREFIX) {
            Self::InUse
        } else {
            Self::Failed(error.to_owned())
        }
    }
}

/// What a session learnt about one device, in the order it happened: the
/// host's answer, or this Deck not sending it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsbDeviceNews {
    /// This Deck asked the host to attach `tick` as device `handle`: the
    /// host's records for it name that handle.
    Asked { tick: ForwardTick, handle: u16 },
    /// The host's record for one device: on the host, refused, or stopped.
    HostResult(UsbDeviceResultMsg),
    /// This Deck did not send `tick`.
    NotSent { tick: ForwardTick, why: NotSent },
}

/// What the shell does for a change in the Devices menu, or a device
/// plugged in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceCommand {
    /// Capture the device and attach it on the host.
    Use(ForwardTick),
    /// Give the device back to this computer.
    GiveBack(ForwardTick),
    /// Prepare the device once (Windows asks for an administrator), then
    /// tick it again.
    Prepare { key: String },
}

impl DeviceCommand {
    /// The session engine's command, with `reason` for the Pier's log.
    #[cfg(feature = "runtime")]
    #[must_use]
    pub fn session_command(&self) -> Option<crate::runtime::session::SessionCommand> {
        use crate::runtime::session::{SessionCommand, UsbDeviceCommand};
        Some(SessionCommand::UsbDevice(match self {
            Self::Use(tick) => UsbDeviceCommand::Use {
                tick: tick.clone(),
                reason: "ticked in the Devices menu".to_owned(),
            },
            Self::GiveBack(ForwardTick::Device {
                vendor_id,
                product_id,
                serial,
                ..
            }) => UsbDeviceCommand::GiveBack {
                vendor_id: *vendor_id,
                product_id: *product_id,
                serial: serial.clone(),
                reason: "unticked in the Devices menu".to_owned(),
            },
            Self::GiveBack(ForwardTick::FirstTablet) | Self::Prepare { .. } => return None,
        }))
    }
}

/// A notice: one sentence, an optional second line, and how long it stays.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceNotice {
    /// The sentence.
    pub text: String,
    /// The line under it.
    pub detail: Option<String>,
    /// How long it stays, in seconds.
    pub seconds: f64,
}

impl DeviceNotice {
    fn moved(text: String) -> Self {
        Self {
            text,
            detail: None,
            seconds: MOVE_NOTICE_SECONDS,
        }
    }

    fn moved_with(text: String, detail: String) -> Self {
        Self {
            text,
            detail: Some(detail),
            seconds: MOVE_NOTICE_SECONDS,
        }
    }

    fn attention(text: String, detail: String) -> Self {
        Self {
            text,
            detail: Some(detail),
            seconds: ATTENTION_NOTICE_SECONDS,
        }
    }
}

/// One check box of the Devices menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuDevice {
    /// The session's handle for it ([`crate::screens`]' `SetDevice`).
    pub id: u16,
    /// Its name.
    pub name: String,
    /// On the host (or moving there).
    pub ticked: bool,
    /// Whether the box can be changed now.
    pub enabled: bool,
    /// The short line under the name.
    pub line: Option<String>,
    /// How the line reads.
    pub ink: RowInk,
}

/// The Devices menu: its first line, then one box per device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevicesMenu {
    /// "A ticked device is on Grade 1.", or how to install the component.
    pub lead: String,
    /// The boxes.
    pub devices: Vec<MenuDevice>,
}

/// The Devices menu's only line outside a session.
pub const NOT_CONNECTED_LINE: &str = "Connect to a host to use your devices there.";

/// The Devices menu's line when the component is not installed.
#[must_use]
pub fn install_line() -> &'static str {
    "To use devices on a host, install the Arcen USB component before you connect."
}

/// The Devices menu's line when this system cannot use the component, or
/// it is not qualified here yet.
#[must_use]
pub fn unavailable_line() -> &'static str {
    "This computer cannot use devices on a host. Settings › USB forwarding says why."
}

/// The Devices menu's line when the component is installed but not running.
#[must_use]
pub fn start_component_line() -> &'static str {
    "To use devices on a host, start the Arcen USB component before you connect."
}

/// "A", "A and B", "A, B and C".
fn names_list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// The host administrator's reason, as the host gave it, when it turned
/// USB passthrough off for every device
/// ([`crate::hid_devices::HostFacts::passthrough_disabled`]).
fn passthrough_disabled(connection: Option<&ForwardSession>) -> Option<&str> {
    let facts = connection?.host.as_ref()?;
    Some(facts.passthrough_disabled.as_deref()?.trim_end_matches('.'))
}

/// A plugged-in device the user may tick: admitted, a tablet or a HID
/// device, on a cable.
#[must_use]
pub fn compatible(device: &AttachedDevice) -> bool {
    device_note(device).is_none()
}

/// The quiet line on Connecting: the ticked devices that are plugged in,
/// and that this Deck can send, move to `host` (`forwards_devices`: it can
/// send devices that are not pen tablets). `None` when there are none.
#[must_use]
pub fn connecting_line(
    choice: &ForwardChoice,
    devices: &[AttachedDevice],
    host: &str,
    forwards_devices: bool,
) -> Option<String> {
    let choice = choice.resolve(devices);
    let names: Vec<String> = devices
        .iter()
        .filter(|device| {
            compatible(device)
                && choice.matches(device)
                && (forwards_devices || matches!(device.admission, DeviceAdmission::Tablet(_)))
        })
        .map(|device| device.name.clone())
        .collect();
    let verb = if names.len() == 1 { "moves" } else { "move" };
    (!names.is_empty()).then(|| format!("{} {verb} to {host}.", names_list(&names)))
}

/// A device the session ticked, unplugged meanwhile, or not sent.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Local {
    /// Asked for; this Deck is capturing it or the host has not answered.
    Moving { plugged_in: bool },
    /// It was ticked and is not plugged in.
    Unplugged,
    /// Another application holds it.
    InUse,
    /// This computer cannot send it yet.
    CantSend,
    /// The host takes no device during a session.
    HostNeedsUpdate,
    /// Being prepared (Windows).
    Preparing,
}

/// The session's devices: what the session ticked, what is plugged in,
/// and what became of each.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionDevices {
    platform: DeckPlatform,
    host: String,
    /// Settings › USB forwarding's ticks, for a device plugged in during the
    /// session.
    default: ForwardChoice,
    /// The session's own ticks: on the host, moving there, or unplugged.
    ticks: ForwardChoice,
    attached: Option<Vec<AttachedDevice>>,
    component: ComponentStage,
    forwards_devices: bool,
    local: Vec<(ForwardTick, Local)>,
    ids: BTreeMap<String, u16>,
    names: Vec<(ForwardTick, String)>,
    /// The keys of the devices this Deck's component captured
    /// ([`crate::hid_devices::HeldDevices::captured_keys`]).
    captured: Vec<String>,
    notices: Vec<DeviceNotice>,
    /// The host's answers seen, so each move is told once.
    told: Vec<(ForwardTick, ToldPhase)>,
    /// The hello's verdict has been told.
    hello_told: bool,
    stage: Stage,
}

/// Where the session's connection stands, for what a notice says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Connected, or connecting the first time.
    Live,
    /// Lost; the Deck retries and the devices wait.
    Reconnecting,
    /// A resume: what arrives is "back on".
    Resumed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToldPhase {
    Active,
    Refused,
    Ended,
}

impl SessionDevices {
    /// A session to `host` starting from this Deck's `default`.
    /// `forwards_devices` says whether this Deck can capture a device that
    /// is not a pen tablet ([`crate::DeckServices::forwards_usb_devices`]).
    #[must_use]
    pub fn new(
        platform: DeckPlatform,
        host: &str,
        default: ForwardChoice,
        forwards_devices: bool,
    ) -> Self {
        Self {
            platform,
            host: host.to_owned(),
            ticks: default.clone(),
            default,
            attached: None,
            component: ComponentStage::Running,
            forwards_devices,
            local: Vec::new(),
            ids: BTreeMap::new(),
            names: Vec::new(),
            captured: Vec::new(),
            notices: Vec::new(),
            told: Vec::new(),
            hello_told: false,
            stage: Stage::Live,
        }
    }

    /// The host's name.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The session's own ticks.
    #[must_use]
    pub const fn ticks(&self) -> &ForwardChoice {
        &self.ticks
    }

    /// The quiet line on Connecting for this session ([`connecting_line`]).
    #[must_use]
    pub fn connecting_line(&self, devices: &[AttachedDevice]) -> Option<String> {
        connecting_line(&self.ticks, devices, &self.host, self.forwards_devices)
    }

    /// The devices a connection (the first, or a resume) asks for: the
    /// session's ticks that are plugged in (every tick while the devices
    /// are not read yet), and that this computer can send.
    #[must_use]
    pub fn connection_choice(&self) -> ForwardChoice {
        let mut choice = ForwardChoice::nothing();
        for tick in self.ticks.ticks() {
            let plugged_in = self
                .attached
                .as_ref()
                .is_none_or(|devices| devices.iter().any(|device| tick.matches(device)));
            if plugged_in && (tick.is_tablet() || self.forwards_devices) {
                choice = choice.with(tick.clone());
            }
        }
        choice
    }

    /// The session's ticks this Deck's component captured for `connection`:
    /// on the host, or asked for under a handle (asked only once captured).
    /// A tick only requested is not held.
    #[must_use]
    pub fn held(&self, connection: &ForwardSession) -> Vec<ForwardTick> {
        let held = |tick: &&ForwardTick| match connection.phase_of_tick(tick) {
            Some(ForwardPhase::Active { .. }) => true,
            Some(ForwardPhase::Connecting) => connection
                .devices
                .iter()
                .any(|device| device.tick == **tick && device.handle.is_some()),
            _ => false,
        };
        self.ticks.ticks().iter().filter(held).cloned().collect()
    }

    /// The keys of the devices this Deck's component captured, as listed.
    pub fn set_captured(&mut self, keys: Vec<String>) {
        self.captured = keys;
    }

    /// Where the component stands.
    pub fn set_component(&mut self, component: ComponentStage) {
        self.component = component;
    }

    /// Takes the notices to show, oldest first.
    pub fn take_notices(&mut self) -> Vec<DeviceNotice> {
        std::mem::take(&mut self.notices)
    }

    fn this_computer(&self) -> &'static str {
        self.platform.this_computer()
    }

    fn id_for(&mut self, key: &str) -> u16 {
        let next = u16::try_from(self.ids.len()).unwrap_or(u16::MAX);
        *self.ids.entry(key.to_owned()).or_insert(next)
    }

    fn name_of(&self, tick: &ForwardTick) -> String {
        if let Some((_, name)) = self.names.iter().find(|(named, _)| named == tick) {
            return name.clone();
        }
        match tick {
            ForwardTick::FirstTablet => "Your tablet".to_owned(),
            ForwardTick::Device {
                vendor_id,
                product_id,
                tablet,
                ..
            } => format!(
                "{} {vendor_id:04X}:{product_id:04X}",
                if *tablet { "Tablet" } else { "USB device" }
            ),
        }
    }

    fn local_of(&self, tick: &ForwardTick) -> Option<&Local> {
        self.local
            .iter()
            .find(|(local, _)| local == tick)
            .map(|(_, state)| state)
    }

    fn set_local(&mut self, tick: &ForwardTick, state: Option<Local>) {
        self.local.retain(|(local, _)| local != tick);
        if let Some(state) = state {
            self.local.push((tick.clone(), state));
        }
    }

    fn tick_for(&self, device: &AttachedDevice) -> ForwardTick {
        self.ticks
            .ticks()
            .iter()
            .find(|tick| tick.matches(device))
            .cloned()
            .unwrap_or_else(|| ForwardTick::of(device))
    }

    /// The devices this computer sees now (read when the session starts and
    /// every few seconds during it). A device ticked in Settings and
    /// plugged in during the session goes to the host, as does a device the
    /// session ticked and that was plugged in again; a ticked device that
    /// went away is "not plugged in". Returns what the shell must do.
    pub fn on_devices(
        &mut self,
        devices: &[AttachedDevice],
        connection: Option<&mut ForwardSession>,
    ) -> Vec<DeviceCommand> {
        let first_read = self.attached.is_none();
        let before = self.attached.take().unwrap_or_default();
        self.ticks = self.ticks.resolve(devices);
        self.default = self.default.resolve(devices);
        for device in devices {
            let tick = ForwardTick::of(device);
            self.names.retain(|(named, _)| *named != tick);
            self.names.push((tick, device.name.clone()));
            let _ = self.id_for(&device.key);
        }
        let mut commands = Vec::new();
        let takes_live = connection
            .as_deref()
            .and_then(|session| session.host.as_ref())
            .is_some_and(|host| host.forwarding == UsbHidForward::On);
        // Gone: a ticked device that went away.
        for device in &before {
            if devices.iter().any(|now| now.key == device.key) || !self.ticks.matches(device) {
                continue;
            }
            let tick = self.tick_for(device);
            self.set_local(&tick, Some(Local::Unplugged));
            if !first_read && self.stage != Stage::Reconnecting {
                let host = self.host.clone();
                self.notices.push(DeviceNotice::moved_with(
                    format!("{} was unplugged.", device.name),
                    format!("Plug it in again and it goes back to {host}."),
                ));
            }
        }
        let mut connection = connection;
        // New: plugged in since the last read.
        if !first_read {
            for device in devices {
                if before.iter().any(|then| then.key == device.key) || !compatible(device) {
                    continue;
                }
                let ticked = self.ticks.matches(device);
                let by_default = !ticked && self.default.matches(device);
                if !(ticked || by_default) {
                    continue;
                }
                let tick = self.tick_for(device);
                if tick.is_tablet() {
                    // The pen's route is chosen when connecting.
                    if ticked {
                        self.set_local(&tick, None);
                    }
                    continue;
                }
                if by_default {
                    self.ticks = self.ticks.clone().with(tick.clone());
                }
                if takes_live && self.forwards_devices && self.stage != Stage::Reconnecting {
                    self.set_local(&tick, Some(Local::Moving { plugged_in: true }));
                    if let Some(session) = connection.as_deref_mut() {
                        session.on_use(&tick);
                    }
                    self.told.retain(|(told, _)| *told != tick);
                    commands.push(DeviceCommand::Use(tick));
                } else {
                    self.set_local(&tick, None);
                }
            }
        }
        self.attached = Some(devices.to_vec());
        for tick in self.ticks.ticks().to_vec() {
            if !devices.iter().any(|device| tick.matches(device)) {
                let key = Self::unplugged_key(&tick);
                let _ = self.id_for(&key);
            }
        }
        commands
    }

    /// The Devices menu's box `id` was clicked, to `on` (on the host) or
    /// off (on this computer). Returns what the shell must do; nothing when
    /// the box cannot change.
    pub fn set(
        &mut self,
        id: u16,
        on: bool,
        connection: Option<&mut ForwardSession>,
    ) -> Option<DeviceCommand> {
        let menu = self.menu(connection.as_deref());
        let row = menu.devices.iter().find(|row| row.id == id)?;
        if !row.enabled || row.ticked == on {
            return None;
        }
        let key = self
            .ids
            .iter()
            .find(|(_, known)| **known == id)
            .map(|(key, _)| key.clone())?;
        let device = self
            .attached
            .as_ref()
            .and_then(|devices| devices.iter().find(|device| device.key == key))
            .cloned()?;
        let tick = self.tick_for(&device);
        if on {
            if device.needs_preparing {
                self.set_local(&tick, Some(Local::Preparing));
                self.notices.push(DeviceNotice::attention(
                    format!("Preparing {}…", device.name),
                    "Windows asks for an administrator once.".to_owned(),
                ));
                return Some(DeviceCommand::Prepare { key });
            }
            self.ticks = self.ticks.clone().with(tick.clone());
            self.set_local(&tick, Some(Local::Moving { plugged_in: false }));
            self.told.retain(|(told, _)| *told != tick);
            if let Some(session) = connection {
                session.on_use(&tick);
            }
            Some(DeviceCommand::Use(tick))
        } else {
            let name = self.name_of(&tick);
            self.ticks = self.ticks.clone().without_tick(&tick);
            let was_on_host = !matches!(self.local_of(&tick), Some(Local::Unplugged));
            self.set_local(&tick, None);
            self.told.retain(|(told, _)| *told != tick);
            if let Some(session) = connection {
                session.on_give_back(&tick);
            }
            if was_on_host {
                self.notices.push(DeviceNotice::moved(format!(
                    "{name} is back on {}.",
                    self.this_computer()
                )));
            }
            Some(DeviceCommand::GiveBack(tick))
        }
    }

    /// The device keyed `key` was prepared (`Ok`) or not: it is ticked and
    /// sent when the host takes it.
    pub fn on_prepared(
        &mut self,
        key: &str,
        result: Result<(), String>,
        connection: Option<&mut ForwardSession>,
    ) -> Option<DeviceCommand> {
        let device = self
            .attached
            .as_ref()?
            .iter()
            .find(|device| device.key == key)?
            .clone();
        let tick = self.tick_for(&device);
        self.set_local(&tick, None);
        if let Err(error) = result {
            self.notices.push(DeviceNotice::attention(
                format!("{} wasn't prepared.", device.name),
                format!("{error}. It stays on {}.", self.this_computer()),
            ));
            return None;
        }
        if let Some(attached) = self.attached.as_mut()
            && let Some(prepared) = attached.iter_mut().find(|device| device.key == key)
        {
            prepared.needs_preparing = false;
        }
        let id = self.id_for(key);
        self.set(id, true, connection)
    }

    /// The session's engine or the host said something about a device.
    pub fn on_news(&mut self, news: &UsbDeviceNews, connection: &mut ForwardSession) {
        match news {
            UsbDeviceNews::Asked { tick, handle } => connection.on_asked(tick, *handle),
            UsbDeviceNews::HostResult(result) => connection.on_device_result(result),
            UsbDeviceNews::NotSent {
                tick,
                why: NotSent::RefusedBefore(reason),
            } => {
                connection.on_refused_before(tick, reason);
                self.ticks = self.ticks.clone().without_tick(tick);
                self.set_local(tick, None);
                self.told.retain(|(told, _)| told != tick);
                self.told.push((tick.clone(), ToldPhase::Refused));
                // Said briefly: the host said why before, and nothing waits
                // on it now.
                let name = self.name_of(tick);
                self.notices.push(DeviceNotice::moved_with(
                    format!("{name} stays on {}.", self.this_computer()),
                    format!(
                        "{} can't read it as a Native tablet, so your pen works as a pen there.",
                        self.host
                    ),
                ));
            }
            UsbDeviceNews::NotSent { tick, why } => {
                connection.on_not_captured(tick);
                connection.on_give_back(tick);
                self.ticks = self.ticks.clone().without_tick(tick);
                let name = self.name_of(tick);
                let here = self.this_computer();
                let (state, notice) = match why {
                    NotSent::InUse => (
                        Local::InUse,
                        DeviceNotice::attention(
                            format!("Another app on {here} is using {name}."),
                            "Quit that app, then tick it again.".to_owned(),
                        ),
                    ),
                    NotSent::Unsupported => (
                        Local::CantSend,
                        DeviceNotice::attention(
                            format!("{} can't send {name} yet.", capitalised(here)),
                            format!("It stays on {here}."),
                        ),
                    ),
                    NotSent::HostNeedsUpdate => (
                        Local::HostNeedsUpdate,
                        DeviceNotice::attention(
                            format!("{} takes devices only when you connect.", self.host),
                            format!("Update Arcen on {} to move {name} now.", self.host),
                        ),
                    ),
                    NotSent::Failed(_) | NotSent::RefusedBefore(_) => (
                        Local::CantSend,
                        DeviceNotice::attention(
                            format!("{name} couldn't be sent to {}.", self.host),
                            format!("It stays on {here}."),
                        ),
                    ),
                };
                self.set_local(tick, Some(state));
                self.notices.push(notice);
            }
        }
        self.tell(connection);
    }

    /// The host's hello arrived (`connection` has it), or the connection's
    /// tablet result: tells what became of the ticked devices.
    pub fn on_connection_news(&mut self, connection: &ForwardSession) {
        self.tell(connection);
    }

    /// What the hello says about the ticked devices that are not tablets,
    /// once per connection.
    fn tell_hello(&mut self, connection: &ForwardSession) {
        let Some(host) = connection.host.as_ref() else {
            return;
        };
        if self.hello_told {
            return;
        }
        self.hello_told = true;
        let waiting: Vec<String> = self
            .ticks
            .devices()
            .filter(|tick| !matches!(self.local_of(tick), Some(Local::Unplugged)))
            .map(|tick| self.name_of(tick))
            .collect();
        if waiting.is_empty() {
            return;
        }
        let host_name = self.host.clone();
        let here = self.this_computer();
        let they = if waiting.len() == 1 {
            "It stays"
        } else {
            "They stay"
        };
        self.notices.push(match host.forwarding {
            UsbHidForward::Unknown => DeviceNotice::attention(
                format!("{host_name} can't take USB devices yet."),
                format!("Your devices stay on {here}."),
            ),
            UsbHidForward::Off => DeviceNotice::attention(
                format!("{host_name} doesn't allow USB devices."),
                format!("Your devices stay on {here}."),
            ),
            UsbHidForward::On if !self.forwards_devices => DeviceNotice::attention(
                format!(
                    "{} can't send {} yet.",
                    capitalised(here),
                    names_list(&waiting)
                ),
                format!("{they} on {here}."),
            ),
            UsbHidForward::On => return,
        });
    }

    /// The connection was lost and the Deck retries: the devices wait.
    pub fn on_reconnecting(&mut self) {
        self.stage = Stage::Reconnecting;
    }

    /// Whether a device is on the host, so the reconnect overlay says they
    /// wait.
    #[must_use]
    pub fn any_on_host(&self, connection: Option<&ForwardSession>) -> bool {
        connection.is_some_and(|session| {
            self.ticks.ticks().iter().any(|tick| {
                matches!(
                    session.phase_of_tick(tick),
                    Some(ForwardPhase::Active { .. })
                )
            })
        })
    }

    /// The line on the reconnect overlay while devices wait.
    #[must_use]
    pub fn waiting_line(&self) -> String {
        format!(
            "Your devices wait for {}. If the connection doesn't come back, they return to {}.",
            self.host,
            self.this_computer()
        )
    }

    /// The line on the reconnect overlay when this computer could not keep
    /// the devices captured while it retries: they come back meanwhile and
    /// return to the host with the session.
    #[must_use]
    pub fn back_meanwhile_line(&self) -> String {
        format!(
            "Your devices are on {} until the connection comes back.",
            self.this_computer()
        )
    }

    /// A new connection after a loss: what it was told is told again only
    /// as "back on".
    pub fn on_resumed(&mut self) {
        self.hello_told = false;
        self.told.clear();
        for (_, state) in &mut self.local {
            if matches!(state, Local::Moving { .. }) {
                *state = Local::Moving { plugged_in: false };
            }
        }
        self.stage = Stage::Resumed;
    }

    fn tell(&mut self, connection: &ForwardSession) {
        if connection.host.is_none() {
            return;
        }
        self.tell_hello(connection);
        let host_name = self.host.clone();
        let here = self.this_computer();
        let mut arrived = Vec::new();
        let mut plugged = Vec::new();
        for tick in self.ticks.ticks().to_vec() {
            let Some(phase) = connection.phase_of_tick(&tick) else {
                continue;
            };
            let told = match phase {
                ForwardPhase::Active { .. } => ToldPhase::Active,
                ForwardPhase::Refused { .. } | ForwardPhase::HostCannot => ToldPhase::Refused,
                ForwardPhase::Ended => ToldPhase::Ended,
                ForwardPhase::NotCaptured if tick.is_tablet() => ToldPhase::Refused,
                ForwardPhase::Connecting | ForwardPhase::NotCaptured => continue,
            };
            if self.told.contains(&(tick.clone(), told)) {
                continue;
            }
            self.told.retain(|(known, _)| *known != tick);
            self.told.push((tick.clone(), told));
            let name = self.name_of(&tick);
            let local = self.local_of(&tick).cloned();
            match (told, phase) {
                (ToldPhase::Active, _) => {
                    self.set_local(&tick, None);
                    if tick.is_tablet() && self.stage != Stage::Resumed {
                        self.notices.push(DeviceNotice::moved_with(
                            format!("{name} is on {host_name}."),
                            "Its own tablet driver has it.".to_owned(),
                        ));
                    } else if matches!(local, Some(Local::Moving { plugged_in: true })) {
                        plugged.push(name);
                    } else {
                        arrived.push(name);
                    }
                }
                (ToldPhase::Refused, phase) => {
                    self.set_local(&tick, None);
                    self.ticks = self.ticks.clone().without_tick(&tick);
                    if matches!(phase, ForwardPhase::NotCaptured) {
                        self.notices.push(DeviceNotice::attention(
                            format!("{} couldn't send {name}.", capitalised(here)),
                            "Your pen works as a pen instead.".to_owned(),
                        ));
                    } else if tick.is_tablet() {
                        self.notices.push(DeviceNotice::attention(
                            format!("{host_name} can't take {name}."),
                            "Your pen works as a pen there instead.".to_owned(),
                        ));
                    } else if let ForwardPhase::Refused { reason } = phase {
                        let reason = reason.trim().trim_end_matches('.');
                        let detail = if reason.is_empty() {
                            format!("It stays on {here}.")
                        } else {
                            format!("{}. It stays on {here}.", capitalised(reason))
                        };
                        self.notices.push(DeviceNotice::attention(
                            format!("{host_name} didn't take {name}."),
                            detail,
                        ));
                    }
                }
                (ToldPhase::Ended, _) => {
                    self.ticks = self.ticks.clone().without_tick(&tick);
                    self.notices.push(DeviceNotice::moved(format!(
                        "{host_name} stopped {name}. It's back on {here}."
                    )));
                }
            }
        }
        if !arrived.is_empty() {
            let verb = if arrived.len() == 1 { "is" } else { "are" };
            self.notices
                .push(DeviceNotice::moved(if self.stage == Stage::Resumed {
                    format!("Back on {host_name} with {}.", names_list(&arrived))
                } else {
                    format!("{} {verb} on {host_name}.", names_list(&arrived))
                }));
            self.stage = Stage::Live;
        }
        for name in plugged {
            self.notices.push(DeviceNotice::moved(format!(
                "{name} is plugged in and on {host_name}."
            )));
        }
    }

    fn unplugged_key(tick: &ForwardTick) -> String {
        match tick {
            ForwardTick::FirstTablet => "unplugged:tablet".to_owned(),
            ForwardTick::Device {
                vendor_id,
                product_id,
                serial,
                ..
            } => format!(
                "unplugged:{vendor_id:04x}:{product_id:04x}:{}",
                serial.as_deref().unwrap_or_default()
            ),
        }
    }

    /// The Devices menu now.
    #[must_use]
    pub fn menu(&self, connection: Option<&ForwardSession>) -> DevicesMenu {
        let lead = match self.component {
            ComponentStage::Unavailable => {
                return DevicesMenu {
                    lead: unavailable_line().to_owned(),
                    devices: Vec::new(),
                };
            }
            ComponentStage::NotInstalled => {
                return DevicesMenu {
                    lead: install_line().to_owned(),
                    devices: Vec::new(),
                };
            }
            ComponentStage::NotRunning => {
                return DevicesMenu {
                    lead: start_component_line().to_owned(),
                    devices: Vec::new(),
                };
            }
            ComponentStage::Running => format!("A ticked device is on {}.", self.host),
        };
        let mut devices = Vec::new();
        let Some(attached) = self.attached.as_deref() else {
            return DevicesMenu { lead, devices };
        };
        // The tablet the component captured, by its key: a tick without a
        // serial number names every tablet of that model.
        let ticked = |device: &&AttachedDevice| {
            matches!(device.admission, DeviceAdmission::Tablet(_)) && self.ticks.matches(device)
        };
        let ticked_tablet = (attached.iter().filter(ticked))
            .find(|device| self.captured.contains(&device.key))
            .or_else(|| attached.iter().find(ticked));
        let held = connection.map_or_else(Vec::new, |session| self.held(session));
        // A captured tablet whose device is not known: no named tablet is it.
        let unnamed = |tick: &ForwardTick| {
            tick.is_tablet()
                && held.contains(tick)
                && !(attached.iter()).any(|d| tick.matches(d) && self.captured.contains(&d.key))
        };
        for device in attached.iter().filter(|device| compatible(device)) {
            let tick = self.tick_for(device);
            let id = self.ids.get(&device.key).copied().unwrap_or(u16::MAX);
            let other_tablet = unnamed(&tick)
                || ticked_tablet.is_some_and(|tablet| tick.is_tablet() && tablet.key != device.key);
            let mut row = if tick.is_tablet() {
                self.tablet_row(&tick, other_tablet, connection)
            } else {
                self.device_row(&tick, device, connection)
            };
            row.id = id;
            row.name.clone_from(&device.name);
            devices.push(row);
        }
        // Ticked and not plugged in.
        for tick in self.ticks.ticks() {
            if !unnamed(tick) && attached.iter().any(|device| tick.matches(device)) {
                continue;
            }
            let key = Self::unplugged_key(tick);
            let id = self.ids.get(&key).copied().unwrap_or(u16::MAX);
            // An unnamed capture says no device's name.
            let name = self.name_of(if unnamed(tick) {
                &ForwardTick::FirstTablet
            } else {
                tick
            });
            let held = held.contains(tick);
            devices.push(MenuDevice {
                id,
                name,
                ticked: true,
                enabled: false,
                line: Some(if held {
                    format!("On {}.", self.host)
                } else {
                    "Not plugged in.".to_owned()
                }),
                ink: if held { RowInk::Quiet } else { RowInk::Note },
            });
        }
        DevicesMenu { lead, devices }
    }

    /// A pen tablet's box: it moves only when connecting (the pen's route
    /// is chosen then), so in a session it says what became of it.
    fn tablet_row(
        &self,
        tick: &ForwardTick,
        other_tablet: bool,
        connection: Option<&ForwardSession>,
    ) -> MenuDevice {
        let host = &self.host;
        let here = self.this_computer();
        let phase = connection.and_then(|session| session.phase_of_tick(tick));
        if let Some(reason) = passthrough_disabled(connection) {
            let line = format!("{reason}. Your pen works as a pen.");
            return menu_row(false, false, Some(line), RowInk::Note);
        }
        if other_tablet {
            return menu_row(
                false,
                false,
                Some("One tablet at a time.".to_owned()),
                RowInk::Note,
            );
        }
        match phase {
            Some(ForwardPhase::Active { .. }) => menu_row(
                true,
                false,
                Some(format!("Your pen works on {host} either way.")),
                RowInk::Quiet,
            ),
            Some(ForwardPhase::NotCaptured) => menu_row(
                false,
                false,
                Some(format!(
                    "{} couldn't send it. Your pen works as a pen.",
                    capitalised(here)
                )),
                RowInk::Note,
            ),
            Some(ForwardPhase::Refused { .. } | ForwardPhase::HostCannot | ForwardPhase::Ended) => {
                menu_row(
                    false,
                    false,
                    Some(format!("{host} can't take it. Your pen works as a pen.")),
                    RowInk::Note,
                )
            }
            Some(ForwardPhase::Connecting) => menu_row(
                true,
                false,
                Some(format!("Moving to {host}…")),
                RowInk::Quiet,
            ),
            None => menu_row(
                false,
                false,
                Some(format!(
                    "It moves when you connect. Your pen works on {host} either way."
                )),
                RowInk::Quiet,
            ),
        }
    }

    /// Why a device that is not a tablet cannot move now, if it can't:
    /// this computer, or the host.
    fn blocked_line(
        &self,
        tick: &ForwardTick,
        connection: Option<&ForwardSession>,
    ) -> Option<MenuDevice> {
        let host = &self.host;
        let here = self.this_computer();
        let line =
            |enabled: bool, text: String| Some(menu_row(false, enabled, Some(text), RowInk::Note));
        match self.local_of(tick) {
            Some(Local::InUse) => return line(true, format!("Another app on {here} is using it.")),
            Some(Local::CantSend) => {
                return line(
                    false,
                    format!("{} can't send this device yet.", capitalised(here)),
                );
            }
            Some(Local::HostNeedsUpdate) => {
                return line(false, format!("Update Arcen on {host} to use it there."));
            }
            Some(Local::Preparing) => {
                return Some(menu_row(
                    true,
                    false,
                    Some("Preparing…".to_owned()),
                    RowInk::Quiet,
                ));
            }
            Some(Local::Moving { .. } | Local::Unplugged) | None => {}
        }
        if let Some(reason) = passthrough_disabled(connection) {
            return line(false, format!("{reason}."));
        }
        match connection
            .and_then(|session| session.host.as_ref())
            .map(|facts| facts.forwarding)
        {
            Some(UsbHidForward::Off) => return line(false, format!("{host} doesn't allow it.")),
            Some(UsbHidForward::Unknown) => {
                return line(false, format!("Update Arcen on {host} to use it there."));
            }
            Some(UsbHidForward::On) | None => {}
        }
        (!self.forwards_devices)
            .then(|| {
                line(
                    false,
                    format!("{} can't send this device yet.", capitalised(here)),
                )
            })
            .flatten()
    }

    /// The box of a device that is not a tablet.
    fn device_row(
        &self,
        tick: &ForwardTick,
        device: &AttachedDevice,
        connection: Option<&ForwardSession>,
    ) -> MenuDevice {
        if let Some(row) = self.blocked_line(tick, connection) {
            return row;
        }
        let host = &self.host;
        let ticked = self.ticks.matches(device);
        match connection.and_then(|session| session.phase_of_tick(tick)) {
            Some(ForwardPhase::Active { .. }) => menu_row(true, true, None, RowInk::Ok),
            Some(ForwardPhase::Connecting) => menu_row(
                true,
                false,
                Some(format!("Moving to {host}…")),
                RowInk::Quiet,
            ),
            Some(ForwardPhase::Refused { .. } | ForwardPhase::HostCannot) => menu_row(
                false,
                false,
                Some(format!("{host} didn't take it.")),
                RowInk::Note,
            ),
            Some(ForwardPhase::Ended) => menu_row(
                false,
                true,
                Some(format!("{host} stopped it.")),
                RowInk::Note,
            ),
            Some(ForwardPhase::NotCaptured) | None if device.needs_preparing => menu_row(
                false,
                true,
                Some("Needs preparing once. Ticking it asks for an administrator.".to_owned()),
                RowInk::Note,
            ),
            Some(ForwardPhase::NotCaptured) | None => {
                menu_row(ticked && connection.is_none(), true, None, RowInk::Quiet)
            }
        }
    }
}

/// A box with no id and no name yet ([`SessionDevices::menu`] fills them).
fn menu_row(ticked: bool, enabled: bool, line: Option<String>, ink: RowInk) -> MenuDevice {
    MenuDevice {
        id: u16::MAX,
        name: String::new(),
        ticked,
        enabled,
        line,
        ink,
    }
}

fn capitalised(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid_devices::HostFacts;
    use arcen_protocol::messages::{HostPlatform, UsbHardDeviceMsg};

    const HOST: &str = "Grade 1";

    fn devices() -> Vec<AttachedDevice> {
        crate::hid_devices::tests::devices()
    }

    fn facts(forwarding: UsbHidForward) -> HostFacts {
        HostFacts {
            name: HOST.to_owned(),
            platform: HostPlatform::Linux,
            takes_tablets: true,
            forwarding,
            takes_typed_pen: true,
            passthrough_disabled: None,
        }
    }

    fn usb(device: &AttachedDevice) -> UsbHardDeviceMsg {
        UsbHardDeviceMsg {
            vendor_id: device.vendor_id,
            product_id: device.product_id,
            bcd_device: 0,
            device_class: 0,
            speed: arcen_usb_bridge::UsbSpeed::Full,
            hid_report_descriptors: Vec::new(),
            serial_number: None,
        }
    }

    /// The engine's handle for `device` in these tests.
    fn handle(device: &AttachedDevice) -> u16 {
        device.product_id
    }

    fn asked(device: &AttachedDevice) -> UsbDeviceNews {
        UsbDeviceNews::Asked {
            tick: ForwardTick::of(device),
            handle: handle(device),
        }
    }

    fn attached(device: &AttachedDevice) -> UsbDeviceNews {
        let generation = std::num::NonZeroU64::new(7).unwrap();
        UsbDeviceNews::HostResult(UsbDeviceResultMsg::attached(
            handle(device),
            &usb(device),
            generation,
        ))
    }

    fn refused(device: &AttachedDevice, reason: &str) -> UsbDeviceNews {
        UsbDeviceNews::HostResult(UsbDeviceResultMsg::refused(
            handle(device),
            &usb(device),
            reason,
        ))
    }

    /// The engine asks for `device` and the host takes it.
    fn take(
        session: &mut SessionDevices,
        connection: &mut ForwardSession,
        device: &AttachedDevice,
    ) {
        session.on_news(&asked(device), connection);
        session.on_news(&attached(device), connection);
    }

    /// A session to Grade 1 with the panel and the pad ticked by default, on
    /// a Deck that can send them, connected to a Pier that forwards.
    fn connected(forwarding: UsbHidForward) -> (SessionDevices, ForwardSession) {
        let devices = devices();
        let default = ForwardChoice::of(&devices[0]).with(ForwardTick::of(&devices[1]));
        let mut session = SessionDevices::new(DeckPlatform::MacOs, HOST, default, true);
        assert!(session.on_devices(&devices, None).is_empty());
        let mut connection = ForwardSession::start(session.connection_choice());
        connection.on_hello(facts(forwarding));
        session.on_connection_news(&connection);
        for device in &devices[..2] {
            session.on_news(&asked(device), &mut connection);
        }
        (session, connection)
    }

    fn row<'a>(menu: &'a DevicesMenu, name: &str) -> &'a MenuDevice {
        menu.devices
            .iter()
            .find(|device| device.name == name)
            .unwrap_or_else(|| panic!("{name}: {menu:?}"))
    }

    /// A host whose administrator turned USB passthrough off: every live
    /// row gives the administrator's reason, the tablet's with the pen note.
    #[test]
    fn every_menu_row_gives_the_administrators_reason() {
        const REASON: &str = "USB passthrough is turned off on this host.";
        let devices = devices();
        let default = ForwardChoice::of(&devices[3]).with(ForwardTick::of(&devices[0]));
        let mut session = SessionDevices::new(DeckPlatform::MacOs, HOST, default, true);
        session.on_devices(&devices, None);
        let mut connection = ForwardSession::start(session.connection_choice());
        connection.on_hello(HostFacts {
            passthrough_disabled: Some(REASON.to_owned()),
            ..facts(UsbHidForward::Off)
        });
        session.on_connection_news(&connection);
        let menu = session.menu(Some(&connection));
        assert_eq!(
            row(&menu, "Tablet").line.as_deref(),
            Some("USB passthrough is turned off on this host. Your pen works as a pen.")
        );
        for name in ["Colour panel", "Game pad"] {
            let device = row(&menu, name);
            assert_eq!(device.line.as_deref(), Some(REASON), "{name}");
            assert!(!device.enabled);
        }
        // No tablet ticked: the plugged-in tablet gives the reason too, not
        // "It moves when you connect".
        let mut session =
            SessionDevices::new(DeckPlatform::MacOs, HOST, ForwardChoice::nothing(), true);
        session.on_devices(&devices, None);
        let mut connection = ForwardSession::start(session.connection_choice());
        connection.on_hello(HostFacts {
            passthrough_disabled: Some(REASON.to_owned()),
            ..facts(UsbHidForward::Off)
        });
        let tablet = row(&session.menu(Some(&connection)), "Tablet").clone();
        assert_eq!(
            tablet.line.as_deref(),
            Some("USB passthrough is turned off on this host. Your pen works as a pen.")
        );
        assert!(!tablet.ticked && !tablet.enabled);
    }

    #[test]
    fn connecting_says_which_plugged_in_devices_move() {
        let devices = devices();
        let both = ForwardChoice::of(&devices[0]).with(ForwardTick::of(&devices[1]));
        assert_eq!(
            connecting_line(&both, &devices, HOST, true).as_deref(),
            Some("Colour panel and Game pad move to Grade 1.")
        );
        assert_eq!(
            connecting_line(&ForwardChoice::of(&devices[1]), &devices, HOST, true).as_deref(),
            Some("Game pad moves to Grade 1.")
        );
        // Nothing ticked is plugged in, or nothing is ticked: no line.
        assert_eq!(connecting_line(&both, &devices[2..], HOST, true), None);
        assert_eq!(
            connecting_line(&ForwardChoice::nothing(), &devices, HOST, true),
            None
        );
        // A Deck that sends tablets only (both components today) names the
        // tablet and never the panel or the pad.
        assert_eq!(connecting_line(&both, &devices, HOST, false), None);
        let with_tablet = both.with(ForwardTick::of(&devices[3]));
        let session = SessionDevices::new(DeckPlatform::MacOs, HOST, with_tablet, false);
        assert_eq!(
            session.connecting_line(&devices).as_deref(),
            Some("Tablet moves to Grade 1.")
        );
    }

    #[test]
    fn the_menu_shows_one_box_per_compatible_device_and_what_became_of_it() {
        let devices = devices();
        let (mut session, mut connection) = connected(UsbHidForward::On);
        let menu = session.menu(Some(&connection));
        assert_eq!(menu.lead, "A ticked device is on Grade 1.");
        // The keyboard and the card reader are not in the menu.
        let names: Vec<_> = menu
            .devices
            .iter()
            .map(|device| device.name.as_str())
            .collect();
        assert_eq!(names, ["Colour panel", "Game pad", "Tablet"]);
        let moving = row(&menu, "Colour panel");
        assert!(moving.ticked && !moving.enabled);
        assert_eq!(moving.line.as_deref(), Some("Moving to Grade 1…"));

        take(&mut session, &mut connection, &devices[0]);
        session.on_news(
            &refused(
                &devices[1],
                "the host's administrator denies game controllers",
            ),
            &mut connection,
        );
        let menu = session.menu(Some(&connection));
        let on_host = row(&menu, "Colour panel");
        assert!(on_host.ticked && on_host.enabled && on_host.line.is_none());
        let refused_pad = row(&menu, "Game pad");
        assert!(!refused_pad.ticked && !refused_pad.enabled);
        assert_eq!(refused_pad.line.as_deref(), Some("Grade 1 didn't take it."));
        let tablet = row(&menu, "Tablet");
        assert!(!tablet.ticked && !tablet.enabled);

        let notices = session.take_notices();
        assert_eq!(notices[0].text, "Colour panel is on Grade 1.");
        assert!((notices[0].seconds - MOVE_NOTICE_SECONDS).abs() < f64::EPSILON);
        assert_eq!(notices[1].text, "Grade 1 didn't take Game pad.");
        assert_eq!(
            notices[1].detail.as_deref(),
            Some("The host's administrator denies game controllers. It stays on this Mac.")
        );
        assert!((notices[1].seconds - ATTENTION_NOTICE_SECONDS).abs() < f64::EPSILON);
    }

    #[test]
    fn a_box_moves_its_device_for_this_session_only() {
        let devices = devices();
        let (mut session, mut connection) = connected(UsbHidForward::On);
        take(&mut session, &mut connection, &devices[0]);
        let _ = session.take_notices();
        let id = row(&session.menu(Some(&connection)), "Colour panel").id;
        // Unticked: back on this Mac.
        let command = session.set(id, false, Some(&mut connection));
        assert_eq!(
            command,
            Some(DeviceCommand::GiveBack(ForwardTick::of(&devices[0])))
        );
        assert_eq!(
            session.take_notices()[0].text,
            "Colour panel is back on this Mac."
        );
        let menu = session.menu(Some(&connection));
        assert!(!row(&menu, "Colour panel").ticked);
        // Ticked again: it moves, and the box waits for the host.
        let command = session.set(id, true, Some(&mut connection));
        assert_eq!(
            command,
            Some(DeviceCommand::Use(ForwardTick::of(&devices[0])))
        );
        let menu = session.menu(Some(&connection));
        assert_eq!(
            row(&menu, "Colour panel").line.as_deref(),
            Some("Moving to Grade 1…")
        );
        // A box that cannot change does nothing.
        let tablet = row(&menu, "Tablet").id;
        assert_eq!(session.set(tablet, true, Some(&mut connection)), None);
    }

    #[test]
    fn a_sessions_change_never_reaches_the_default() {
        let devices = devices();
        let (mut session, mut connection) = connected(UsbHidForward::On);
        take(&mut session, &mut connection, &devices[0]);
        let id = row(&session.menu(Some(&connection)), "Colour panel").id;
        session.set(id, false, Some(&mut connection));
        // The next connection after a loss asks for the session's ticks;
        // Settings' default is untouched.
        assert_eq!(session.connection_choice(), ForwardChoice::of(&devices[1]));
        assert_eq!(
            session.default,
            ForwardChoice::of(&devices[0]).with(ForwardTick::of(&devices[1]))
        );
    }

    #[test]
    fn a_device_the_component_holds_is_on_the_host_not_unplugged() {
        let devices = devices();
        let mut session = SessionDevices::new(
            DeckPlatform::MacOs,
            HOST,
            ForwardChoice::of(&devices[0]),
            true,
        );
        let mut connection = ForwardSession::start(session.connection_choice());
        connection.on_hello(facts(UsbHidForward::On));
        // Requested, not captured yet: nothing is held.
        assert!(session.held(&connection).is_empty());
        session.on_news(&asked(&devices[0]), &mut connection);
        assert_eq!(session.held(&connection), [ForwardTick::of(&devices[0])]);
        session.on_news(&attached(&devices[0]), &mut connection);
        assert_eq!(session.held(&connection), [ForwardTick::of(&devices[0])]);
        // Captured before this computer's devices were first read: it is
        // not listed, and it is on the host.
        session.on_devices(&devices[1..], Some(&mut connection));
        let menu = session.menu(Some(&connection));
        let held = row(&menu, "USB device 1234:0001");
        assert!(held.ticked);
        assert_eq!(held.line.as_deref(), Some("On Grade 1."));
        // The host stopped it: it is back here, held no longer.
        session.on_news(&refused(&devices[0], "stopped"), &mut connection);
        assert!(session.held(&connection).is_empty());
        let menu = session.menu(Some(&connection));
        assert!(
            menu.devices
                .iter()
                .all(|device| device.line.as_deref() != Some("On Grade 1.")),
            "{menu:?}"
        );
    }

    /// Two tablets of one model without serial numbers: the menu's tablet is
    /// the one the component captured, by its key.
    #[test]
    fn the_menu_marks_the_captured_twin_not_the_first_one() {
        let twin = |key: &str, name: &str| AttachedDevice {
            key: key.to_owned(),
            name: name.to_owned(),
            ..devices()[3].clone()
        };
        let (a, b) = (twin("a", "Tablet A"), twin("b", "Tablet B"));
        let mut session =
            SessionDevices::new(DeckPlatform::MacOs, HOST, ForwardChoice::of(&a), true);
        session.on_devices(&[a, b], None);
        let mut connection = ForwardSession::start(session.connection_choice());
        connection.on_hello(facts(UsbHidForward::On));
        connection.phase = ForwardPhase::Active {
            notice: String::new(),
        };
        session.set_captured(vec!["b".to_owned()]);
        let menu = session.menu(Some(&connection));
        let captured = row(&menu, "Tablet B");
        assert!(captured.ticked, "{menu:?}");
        assert_eq!(
            captured.line.as_deref(),
            Some("Your pen works on Grade 1 either way.")
        );
        let other = row(&menu, "Tablet A");
        assert!(!other.ticked);
        assert_eq!(other.line.as_deref(), Some("One tablet at a time."));
    }

    /// The captured twin is not known: neither named tablet is on the host;
    /// one unnamed row is.
    #[test]
    fn the_menu_marks_no_twin_when_the_capture_is_unnamed() {
        let twin = |key: &str, name: &str| AttachedDevice {
            key: key.to_owned(),
            name: name.to_owned(),
            ..devices()[3].clone()
        };
        let (a, b) = (twin("a", "Tablet A"), twin("b", "Tablet B"));
        let mut session =
            SessionDevices::new(DeckPlatform::MacOs, HOST, ForwardChoice::of(&a), true);
        session.on_devices(&[a, b], None);
        let mut connection = ForwardSession::start(session.connection_choice());
        connection.on_hello(facts(UsbHidForward::On));
        connection.phase = ForwardPhase::Active {
            notice: String::new(),
        };
        let menu = session.menu(Some(&connection));
        for name in ["Tablet A", "Tablet B"] {
            assert!(!row(&menu, name).ticked, "{menu:?}");
        }
        let unnamed = row(&menu, "Your tablet");
        assert!(unnamed.ticked);
        assert_eq!(unnamed.line.as_deref(), Some("On Grade 1."));
    }

    #[test]
    fn a_tablet_is_held_only_once_the_host_has_it() {
        let devices = devices();
        let session = SessionDevices::new(
            DeckPlatform::MacOs,
            HOST,
            ForwardChoice::of(&devices[3]),
            true,
        );
        let mut connection = ForwardSession::start(session.connection_choice());
        connection.on_hello(facts(UsbHidForward::On));
        assert_eq!(connection.phase, ForwardPhase::Connecting);
        assert!(session.held(&connection).is_empty());
        connection.phase = ForwardPhase::Active {
            notice: String::new(),
        };
        assert_eq!(session.held(&connection), [ForwardTick::of(&devices[3])]);
    }

    #[test]
    fn a_device_plugged_in_during_the_session_goes_only_when_ticked_in_settings() {
        let devices = devices();
        let default = ForwardChoice::of(&devices[0]);
        let mut session = SessionDevices::new(DeckPlatform::MacOs, HOST, default, true);
        // Nothing plugged in when connecting.
        session.on_devices(&devices[2..], None);
        let mut connection = ForwardSession::start(session.connection_choice());
        assert!(connection.devices.is_empty());
        connection.on_hello(facts(UsbHidForward::On));
        session.on_connection_news(&connection);
        let menu = session.menu(Some(&connection));
        let absent = row(&menu, "USB device 1234:0001");
        assert!(absent.ticked && !absent.enabled);
        assert_eq!(absent.line.as_deref(), Some("Not plugged in."));
        // The panel (ticked in Settings) and the pad (not) are plugged in.
        let commands = session.on_devices(&devices, Some(&mut connection));
        assert_eq!(commands, [DeviceCommand::Use(ForwardTick::of(&devices[0]))]);
        take(&mut session, &mut connection, &devices[0]);
        assert_eq!(
            session.take_notices()[0].text,
            "Colour panel is plugged in and on Grade 1."
        );
        let menu = session.menu(Some(&connection));
        assert!(row(&menu, "Colour panel").ticked);
        let pad = row(&menu, "Game pad");
        assert!(!pad.ticked && pad.enabled);
        // Unplugged: ticked, greyed, and it goes back when plugged in again.
        session.on_devices(&devices[1..], Some(&mut connection));
        let notice = &session.take_notices()[0];
        assert_eq!(notice.text, "Colour panel was unplugged.");
        assert_eq!(
            notice.detail.as_deref(),
            Some("Plug it in again and it goes back to Grade 1.")
        );
        let menu = session.menu(Some(&connection));
        let unplugged = row(&menu, "Colour panel");
        assert!(unplugged.ticked && !unplugged.enabled);
        let commands = session.on_devices(&devices, Some(&mut connection));
        assert_eq!(commands, [DeviceCommand::Use(ForwardTick::of(&devices[0]))]);
    }

    #[test]
    fn what_this_computer_or_the_host_cannot_do_is_said_in_the_row() {
        let devices = devices();
        // This Deck sends tablets only (both components today).
        let default = ForwardChoice::of(&devices[1]);
        let mut session = SessionDevices::new(DeckPlatform::MacOs, HOST, default, false);
        session.on_devices(&devices, None);
        assert!(session.connection_choice().is_empty());
        let mut connection = ForwardSession::start(session.connection_choice());
        connection.on_hello(facts(UsbHidForward::On));
        session.on_connection_news(&connection);
        let pad = row(&session.menu(Some(&connection)), "Game pad").clone();
        assert!(!pad.ticked && !pad.enabled);
        assert_eq!(
            pad.line.as_deref(),
            Some("This Mac can't send this device yet.")
        );
        assert_eq!(
            session.take_notices()[0].text,
            "This Mac can't send Game pad yet."
        );
        // An older Pier, and a Pier with forwarding off.
        for (forwarding, line, notice) in [
            (
                UsbHidForward::Unknown,
                "Update Arcen on Grade 1 to use it there.",
                "Grade 1 can't take USB devices yet.",
            ),
            (
                UsbHidForward::Off,
                "Grade 1 doesn't allow it.",
                "Grade 1 doesn't allow USB devices.",
            ),
        ] {
            let (mut session, connection) = connected(forwarding);
            let menu = session.menu(Some(&connection));
            assert_eq!(row(&menu, "Game pad").line.as_deref(), Some(line));
            assert!(!row(&menu, "Game pad").enabled);
            assert_eq!(session.take_notices()[0].text, notice);
        }
    }

    /// #461: a tablet this host refused before stays here without asking
    /// again; the Deck says so briefly once, the menu shows it unticked,
    /// and the Tablet support answer that follows keeps it refused.
    #[test]
    fn a_tablet_refused_before_stays_here_and_is_said_once() {
        let devices = devices();
        let tablet = ForwardTick::of(&devices[3]);
        let mut session = SessionDevices::new(
            DeckPlatform::Windows,
            HOST,
            ForwardChoice::of(&devices[3]),
            true,
        );
        assert!(session.on_devices(&devices, None).is_empty());
        let mut connection = ForwardSession::start(session.connection_choice());
        connection.on_hello(facts(UsbHidForward::On));
        session.on_connection_news(&connection);
        let reason = "this tablet (056a:0315) sends its pen in a vendor format";
        session.on_news(
            &UsbDeviceNews::NotSent {
                tick: tablet.clone(),
                why: NotSent::RefusedBefore(reason.to_owned()),
            },
            &mut connection,
        );
        let notices = session.take_notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].text, "Tablet stays on this PC.");
        assert!((notices[0].seconds - MOVE_NOTICE_SECONDS).abs() < f64::EPSILON);
        assert_eq!(
            connection.phase,
            ForwardPhase::Refused {
                reason: reason.to_owned()
            }
        );
        // The Pier answers the hello's Tablet support.
        connection.on_tablet_result(&arcen_protocol::messages::TabletModeResultMsg {
            requested: arcen_protocol::messages::TabletModeMsg::LocalTermination,
            active: arcen_protocol::messages::TabletModeMsg::LocalTermination,
            accepted: true,
            ..arcen_protocol::messages::TabletModeResultMsg::default()
        });
        session.on_connection_news(&connection);
        assert!(session.take_notices().is_empty());
        assert!(matches!(connection.phase, ForwardPhase::Refused { .. }));
        assert!(!row(&session.menu(Some(&connection)), "Tablet").ticked);
    }

    #[test]
    fn a_device_in_use_stays_tickable_and_a_second_tablet_is_greyed() {
        let devices = devices();
        let (mut session, mut connection) = connected(UsbHidForward::On);
        session.on_news(
            &UsbDeviceNews::NotSent {
                tick: ForwardTick::of(&devices[1]),
                why: NotSent::from_capture_error("in: use"),
            },
            &mut connection,
        );
        assert_eq!(
            session.take_notices()[0].text,
            "Game pad couldn't be sent to Grade 1."
        );
        session.on_news(
            &UsbDeviceNews::NotSent {
                tick: ForwardTick::of(&devices[0]),
                why: NotSent::from_capture_error("in use: held by another process"),
            },
            &mut connection,
        );
        let notice = &session.take_notices()[0];
        assert_eq!(
            notice.text,
            "Another app on this Mac is using Colour panel."
        );
        assert!((notice.seconds - ATTENTION_NOTICE_SECONDS).abs() < f64::EPSILON);
        let menu = session.menu(Some(&connection));
        let panel = row(&menu, "Colour panel");
        assert!(!panel.ticked && panel.enabled);
        assert_eq!(
            panel.line.as_deref(),
            Some("Another app on this Mac is using it.")
        );
        // A second tablet while one is ticked.
        let mut second = devices[3].clone();
        "tablet-2".clone_into(&mut second.key);
        "Second tablet".clone_into(&mut second.name);
        second.product_id = 9;
        let mut with_two = devices.clone();
        with_two.push(second);
        let tablet = ForwardChoice::of(&devices[3]);
        let mut session = SessionDevices::new(DeckPlatform::MacOs, HOST, tablet, true);
        session.on_devices(&with_two, None);
        let menu = session.menu(None);
        assert_eq!(
            row(&menu, "Second tablet").line.as_deref(),
            Some("One tablet at a time.")
        );
        assert_eq!(
            NotSent::from_capture_error(CAPTURE_UNSUPPORTED),
            NotSent::Unsupported
        );
    }

    #[test]
    fn a_resume_restores_the_sessions_own_ticks() {
        // In the shells' order: the loss (told on every pass while the Deck
        // retries), the resume's launch, then the resumed connection's
        // passes, news and answers.
        let devices = devices();
        let (mut session, mut connection) = connected(UsbHidForward::On);
        take(&mut session, &mut connection, &devices[0]);
        take(&mut session, &mut connection, &devices[1]);
        let id = row(&session.menu(Some(&connection)), "Game pad").id;
        session.set(id, false, Some(&mut connection));
        let _ = session.take_notices();
        assert!(session.any_on_host(Some(&connection)));
        session.on_reconnecting();
        session.on_reconnecting();
        assert_eq!(
            session.waiting_line(),
            "Your devices wait for Grade 1. If the connection doesn't come back, they return to \
             this Mac."
        );
        // The resume asks for what the session had, not the default.
        let choice = session.connection_choice();
        assert_eq!(choice, ForwardChoice::of(&devices[0]));
        session.on_resumed();
        let mut resumed = ForwardSession::start(choice);
        assert!(session.on_devices(&devices, Some(&mut resumed)).is_empty());
        resumed.on_hello(facts(UsbHidForward::On));
        session.on_connection_news(&resumed);
        take(&mut session, &mut resumed, &devices[0]);
        assert_eq!(
            session.take_notices()[0].text,
            "Back on Grade 1 with Colour panel."
        );
        // The session is live again: an unplug is told, and a device
        // plugged in again goes back to the host.
        session.on_devices(&devices[1..], Some(&mut resumed));
        assert_eq!(
            session.take_notices()[0].text,
            "Colour panel was unplugged."
        );
        assert_eq!(
            session.on_devices(&devices, Some(&mut resumed)),
            [DeviceCommand::Use(ForwardTick::of(&devices[0]))]
        );
    }

    #[test]
    fn a_host_answer_is_matched_by_handle_never_by_ids() {
        let devices = devices();
        let (mut session, mut connection) = connected(UsbHidForward::On);
        take(&mut session, &mut connection, &devices[0]);
        let _ = session.take_notices();
        // A refusal naming the panel's ids under a handle this session never
        // asked for changes nothing: the engine keeps the panel too.
        session.on_news(
            &UsbDeviceNews::HostResult(UsbDeviceResultMsg::refused(
                999,
                &usb(&devices[0]),
                "given back",
            )),
            &mut connection,
        );
        assert!(session.take_notices().is_empty());
        let panel = row(&session.menu(Some(&connection)), "Colour panel").clone();
        assert!(panel.ticked && panel.enabled);
        assert!(session.ticks().matches(&devices[0]));
        // Its own handle's answer does.
        session.on_news(&refused(&devices[0], "given back"), &mut connection);
        assert_eq!(
            session.take_notices()[0].text,
            "Grade 1 stopped Colour panel. It's back on this Mac."
        );
    }

    #[test]
    fn without_the_component_the_menu_says_how_to_install_it() {
        let (mut session, connection) = connected(UsbHidForward::On);
        session.set_component(ComponentStage::NotInstalled);
        let menu = session.menu(Some(&connection));
        assert_eq!(menu.lead, install_line());
        assert!(menu.devices.is_empty());
        // A system that cannot use it (an ARM64 PC)
        // offers nothing to install.
        session.set_component(ComponentStage::Unavailable);
        let menu = session.menu(Some(&connection));
        assert_eq!(menu.lead, unavailable_line());
        assert!(menu.devices.is_empty());
    }
}
