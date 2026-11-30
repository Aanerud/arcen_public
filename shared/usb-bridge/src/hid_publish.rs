// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Which interfaces of an authorized device a host may publish as HID
//! devices of its own (ADR 0022 §5, ADR 0030 decision 6).
//!
//! The Linux Pier presents a bridged tablet on a private seat (ADR 0021):
//! its keyboard, keypad and mouse interfaces reach that seat's session and no
//! other. A host that publishes `IOHIDUserDevice`s has no such isolation: a
//! published device is system-wide, so a keyboard interface would be a real
//! keyboard for whatever is on the console — another user's session after a
//! Fast User Switch, or the login window — beyond the reach of secure input.
//! [`HidPublishPolicy::PenAndVendorOnly`] therefore publishes only interfaces
//! that are pen digitizers or the tablet's own vendor-defined interfaces, and
//! whose inputs are pen axes, buttons, digitizer usages or usages on the
//! interface's own vendor page.
//!
//! "Vendor-defined" is not the same as "inert": macOS's `IOHIDEventDriver`
//! gives meaning to Apple's own vendor pages. `0xFF01` (Apple vendor
//! keyboard) is Spotlight, Launchpad, Fn, brightness and more; `0xFF00`
//! carries Apple vendor-message and Touch Bar collections; others are mouse,
//! motion, multitouch and filtered events (values from Apple's open-source
//! `IOHIDFamily` `AppleHIDUsageTables.h`). For a tablet those pages are
//! refused outright, in collections and in inputs ([`APPLE_EVENT_PAGES`]).
//! Newer Apple pages whose values Apple no longer publishes (sensor,
//! HID-event phases) cannot be named here; a vendor-page input must therefore
//! be on the page of the application collection it belongs to — the
//! tablet's own page — and the keyboard-like Apple pages act only on devices
//! that carry Apple's `AppleVendorSupported` property, which a host
//! publishing bridged devices never sets.
//!
//! A forwarded device on macOS ([`HidPublishPolicy::GameAndVendorOnly`],
//! ADR 0030 decision 6) is judged by the drivers macOS binds to it, not by
//! a page: macOS places no usage-page limit on `IOHIDUserDevice`. On page
//! `0xFF00` only the collection usages Apple's own drivers match are
//! refused ([`APPLE_COLLECTION_USAGES`]: a colour sensor, the Touch Bar,
//! vendor messages — whose NX event usage `0x17` becomes pointer events);
//! other vendor data inside an admitted collection is allowed. Joystick and
//! Gamepad collections are admitted with any inputs, because Apple binds a
//! dummy game-controller service to them that makes no keyboard or pointer
//! events. Multi-axis controllers are refused, because macOS turns them into
//! pointer motion, scroll and clicks. After publishing, the host reads which
//! driver bound each device and keeps it only when [`bound_driver_verdict`]
//! does.

use crate::hid_digitizer::{
    CollectionUsage, InputUsage, parse_with_collections, parse_with_inputs,
};
use crate::parse_report_descriptor;
use std::fmt::{Display, Formatter};
use std::time::{Duration, Instant};

const PAGE_GENERIC_DESKTOP: u16 = 0x01;
const PAGE_BUTTON: u16 = 0x09;
const PAGE_DIGITIZER: u16 = 0x0D;
const PAGE_VENDOR_FIRST: u16 = 0xFF00;
/// Apple vendor pages macOS's HID event driver turns into events: vendor
/// (messages, Touch Bar), vendor keyboard (Spotlight, Launchpad, Fn,
/// brightness, Mission Control), vendor mouse, motion, Touch Bar and its
/// brightness, filtered events, multitouch, and the top case (Fn,
/// brightness, keyboard illumination).
pub const APPLE_EVENT_PAGES: [u16; 9] = [
    0xFF00, 0xFF01, 0xFF02, 0xFF0C, 0xFF11, 0xFF12, 0xFF50, 0xFF60, 0x00FF,
];
/// Generic Desktop X, Y, Z, Rx, Ry, Rz, Slider, Dial and Wheel: axes only.
const GENERIC_DESKTOP_AXES: std::ops::RangeInclusive<u16> = 0x30..=0x38;
const PAGE_KEYBOARD: u16 = 0x07;
const PAGE_TELEPHONY: u16 = 0x0B;
const PAGE_CONSUMER: u16 = 0x0C;
const GENERIC_DESKTOP_JOYSTICK: u16 = 0x04;
const GENERIC_DESKTOP_GAMEPAD: u16 = 0x05;
const GENERIC_DESKTOP_MULTI_AXIS: u16 = 0x08;
/// Generic Desktop system controls (power, sleep, wake, menus, dock,
/// display controls): `0x80..=0xB7`.
const GENERIC_DESKTOP_SYSTEM_CONTROLS: std::ops::RangeInclusive<u16> = 0x80..=0xB7;
/// Apple's vendor page.
pub const APPLE_VENDOR_PAGE: u16 = 0xFF00;
/// The `0xFF00` collection usages Apple's own drivers bind to, refused on a
/// macOS route for a forwarded device: `0x04` (an ambient-light and colour
/// sensor), `0x16` (the Touch Bar) and `0x23` (vendor messages, whose NX
/// event usage `0x17` macOS turns into pointer events).
pub const APPLE_COLLECTION_USAGES: [u16; 3] = [0x04, 0x16, 0x23];
/// The services macOS binds to a published device that make no keyboard,
/// pointer or scroll events: Apple's dummy event services, which it binds
/// to game controllers.
pub const INERT_DRIVER_CLASSES: [&str; 2] =
    ["IOHIDEventDummyService", "AppleGCHIDEventDummyService"];

/// Which authorized interfaces a host publishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HidPublishPolicy {
    /// Every authorized interface (a host that isolates the device, as the
    /// Linux Pier does with a private seat).
    #[default]
    AllAuthorized,
    /// Pen digitizers and vendor-defined interfaces only (a host whose
    /// published devices are system-wide, as `IOHIDUserDevice` is on macOS).
    PenAndVendorOnly,
    /// None: a host that reads the pen itself and has no device of its own
    /// to publish (the Windows Pier injects the pen through Windows Ink;
    /// Windows offers no virtual HID device without a kernel driver). Only
    /// the host-read interface is polled.
    Nothing,
    /// Game controllers and vendor-defined interfaces only, judged by the
    /// drivers a host binds by usage (a forwarded device published as an
    /// `IOHIDUserDevice` on macOS, ADR 0030 decision 6): Joystick and
    /// Gamepad collections with any inputs, vendor collections except
    /// Apple's own `0xFF00` ones ([`APPLE_COLLECTION_USAGES`]); never a
    /// Multi-axis controller, an Apple event page other than `0xFF00`, or a
    /// keyboard, consumer, telephony or system-control input.
    GameAndVendorOnly,
    /// Every authorized interface except a digitizer or a pointer: a host
    /// whose own pointer stack would take one (a forwarded device played to
    /// a Windows Pier through a USB/IP client). Windows' pointer stack
    /// divides by a digitizer's physical extent and bugchecks when a
    /// descriptor leaves it undeclared; tablets keep their own route there,
    /// so nothing pointer-like is ever presented.
    NoPointers,
}

/// Why an interface is not published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishRefusal {
    /// The report descriptor cannot be read with bounds.
    Malformed,
    /// An application collection is neither a digitizer nor vendor-defined
    /// (a keyboard, keypad, mouse, consumer control, system control…).
    Collection { usage_page: u16, usage: u16 },
    /// An input declares a usage outside pen axes, buttons, digitizer and
    /// the collection's own vendor page (a key, consumer, system-control or
    /// Apple vendor usage).
    Input { usage_page: u16, usage: u16 },
    /// An Apple vendor page that macOS turns into events
    /// ([`APPLE_EVENT_PAGES`]).
    ApplePage { usage_page: u16, usage: u16 },
    /// The host publishes no device at all ([`HidPublishPolicy::Nothing`]).
    HostPublishesNone,
    /// A Multi-axis Controller (Generic Desktop `0x08`), as an application
    /// collection or inside one: macOS turns it into pointer motion, scroll
    /// and clicks ([`HidPublishPolicy::GameAndVendorOnly`]).
    MultiAxis { usage_page: u16, usage: u16 },
    /// A digitizer or pointer collection, or pointer contents (a nested
    /// Pointer or Mouse, relative motion) outside a game controller, on a
    /// host that presents none ([`HidPublishPolicy::NoPointers`]). The
    /// collection named is the application around it.
    Pointer { usage_page: u16, usage: u16 },
}

impl Display for PublishRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed => formatter.write_str("its report descriptor cannot be read"),
            Self::Collection { usage_page, usage } => write!(
                formatter,
                "it is a {usage_page:#06x}:{usage:#04x} device, which this host does not publish"
            ),
            Self::Input { usage_page, usage } => write!(
                formatter,
                "it reports usage {usage_page:#06x}:{usage:#04x}, which this host does not publish"
            ),
            Self::MultiAxis { usage_page, usage } => write!(
                formatter,
                "it is a {usage_page:#06x}:{usage:#04x} multi-axis controller, which macOS turns \
                 into pointer motion, scroll and clicks"
            ),
            Self::ApplePage { usage_page, usage } => write!(
                formatter,
                "it uses Apple vendor usage {usage_page:#06x}:{usage:#04x}, which macOS turns into \
                 events"
            ),
            Self::HostPublishesNone => {
                formatter.write_str("this host reads the pen itself and publishes no device")
            }
            Self::Pointer { usage_page, usage } => write!(
                formatter,
                "it is a {usage_page:#06x}:{usage:#04x} pen or pointer, which this host's route \
                 never presents"
            ),
        }
    }
}

/// Whether `policy` lets a host publish an interface with this report
/// descriptor.
///
/// # Errors
///
/// Why not.
pub fn publishable(policy: HidPublishPolicy, descriptor: &[u8]) -> Result<(), PublishRefusal> {
    match policy {
        HidPublishPolicy::AllAuthorized => Ok(()),
        HidPublishPolicy::PenAndVendorOnly => pen_or_vendor(descriptor),
        HidPublishPolicy::GameAndVendorOnly => game_or_vendor(descriptor),
        HidPublishPolicy::Nothing => Err(PublishRefusal::HostPublishesNone),
        HidPublishPolicy::NoPointers => no_pointers(descriptor),
    }
}

fn no_pointers(descriptor: &[u8]) -> Result<(), PublishRefusal> {
    let summary = parse_report_descriptor(descriptor).map_err(|_| PublishRefusal::Malformed)?;
    if summary.collections.is_empty() {
        return Err(PublishRefusal::Malformed);
    }
    match summary
        .collections
        .iter()
        .find(|collection| crate::hid_admission::is_pointer_collection(collection))
    {
        Some(collection) => Err(PublishRefusal::Pointer {
            usage_page: collection.usage_page,
            usage: collection.usage,
        }),
        None => Ok(()),
    }
}

const fn vendor(page: u16) -> bool {
    page >= PAGE_VENDOR_FIRST
}

fn pen_or_vendor(descriptor: &[u8]) -> Result<(), PublishRefusal> {
    let summary = parse_report_descriptor(descriptor).map_err(|_| PublishRefusal::Malformed)?;
    if summary.collections.is_empty() {
        return Err(PublishRefusal::Malformed);
    }
    for collection in &summary.collections {
        if APPLE_EVENT_PAGES.contains(&collection.usage_page) {
            return Err(PublishRefusal::ApplePage {
                usage_page: collection.usage_page,
                usage: collection.usage,
            });
        }
        if collection.usage_page != PAGE_DIGITIZER && !vendor(collection.usage_page) {
            return Err(PublishRefusal::Collection {
                usage_page: collection.usage_page,
                usage: collection.usage,
            });
        }
    }
    for InputUsage {
        page,
        first,
        last,
        application,
    } in input_usages(descriptor)?
    {
        if APPLE_EVENT_PAGES.contains(&page) {
            return Err(PublishRefusal::ApplePage {
                usage_page: page,
                usage: first,
            });
        }
        let allowed = (vendor(page) && Some(page) == application)
            || page == PAGE_DIGITIZER
            || page == PAGE_BUTTON
            || (page == PAGE_GENERIC_DESKTOP
                && GENERIC_DESKTOP_AXES.contains(&first)
                && GENERIC_DESKTOP_AXES.contains(&last));
        if !allowed {
            return Err(PublishRefusal::Input {
                usage_page: page,
                usage: first,
            });
        }
    }
    Ok(())
}

fn game_or_vendor(descriptor: &[u8]) -> Result<(), PublishRefusal> {
    let (summary, inputs, collections) =
        parse_with_collections(descriptor).map_err(|_| PublishRefusal::Malformed)?;
    if summary.collections.is_empty() {
        return Err(PublishRefusal::Malformed);
    }
    // Every collection, of any type and at any depth: Apple's drivers and
    // its vendor-message parser match a collection's usage wherever it is.
    for &CollectionUsage { page, usage, kind } in &collections {
        if page == APPLE_VENDOR_PAGE && APPLE_COLLECTION_USAGES.contains(&usage) {
            return Err(PublishRefusal::ApplePage {
                usage_page: page,
                usage,
            });
        }
        if page == PAGE_GENERIC_DESKTOP && usage == GENERIC_DESKTOP_MULTI_AXIS {
            return Err(PublishRefusal::MultiAxis {
                usage_page: page,
                usage,
            });
        }
        // macOS builds a device's `DeviceUsagePairs` from every Application
        // and Physical collection at any depth, and an event driver matches
        // any one pair: a pen, pointer, mouse, keyboard or consumer
        // collection nested in an admitted one would bind it, inside a game
        // controller too.
        let pairs = matches!(
            kind,
            CollectionUsage::APPLICATION | CollectionUsage::PHYSICAL
        );
        if pairs && !published_pair(page, usage) {
            return Err(if apple_event_page(page) {
                PublishRefusal::ApplePage {
                    usage_page: page,
                    usage,
                }
            } else {
                PublishRefusal::Collection {
                    usage_page: page,
                    usage,
                }
            });
        }
    }
    for collection in &summary.collections {
        let (page, usage) = (collection.usage_page, collection.usage);
        if apple_event_page(page) {
            return Err(PublishRefusal::ApplePage {
                usage_page: page,
                usage,
            });
        }
        if !published_pair(page, usage) {
            return Err(PublishRefusal::Collection {
                usage_page: page,
                usage,
            });
        }
    }
    for InputUsage {
        page, first, last, ..
    } in inputs
    {
        if apple_event_page(page) {
            return Err(PublishRefusal::ApplePage {
                usage_page: page,
                usage: first,
            });
        }
        let system_control = page == PAGE_GENERIC_DESKTOP
            && first <= *GENERIC_DESKTOP_SYSTEM_CONTROLS.end()
            && last >= *GENERIC_DESKTOP_SYSTEM_CONTROLS.start();
        if matches!(
            page,
            PAGE_KEYBOARD | PAGE_TELEPHONY | PAGE_CONSUMER | PAGE_DIGITIZER
        ) || system_control
        {
            return Err(PublishRefusal::Input {
                usage_page: page,
                usage: first,
            });
        }
    }
    Ok(())
}

/// Whether an Application or Physical collection with this usage may be in
/// a forwarded device macOS publishes: a Joystick or Gamepad, or a vendor
/// usage on a page Apple's event drivers do not read.
fn published_pair(page: u16, usage: u16) -> bool {
    (page == PAGE_GENERIC_DESKTOP
        && matches!(usage, GENERIC_DESKTOP_JOYSTICK | GENERIC_DESKTOP_GAMEPAD))
        || (vendor(page) && !apple_event_page(page))
}

/// Apple's event pages other than `0xFF00`, which a forwarded device's
/// collections are judged on usage by usage.
fn apple_event_page(page: u16) -> bool {
    page != APPLE_VENDOR_PAGE && APPLE_EVENT_PAGES.contains(&page)
}

/// A driver or service a host bound to a device it published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundDriver {
    /// The class the host names it by (for macOS, the registry class, or the
    /// `IOUserClass` of a driver extension's service).
    pub class: String,
}

/// Why a published device is not kept after its drivers bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundDriverRefusal {
    /// A driver that may make keyboard, pointer or scroll events took it.
    EventDriver { class: String },
}

impl Display for BoundDriverRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EventDriver { class } => write!(
                formatter,
                "this host bound {class} to it, which can make keyboard or pointer events"
            ),
        }
    }
}

impl std::error::Error for BoundDriverRefusal {}

/// Whether one read of the drivers a host bound to a published device lets
/// it stay: none, or only Apple's dummy game-controller services
/// ([`INERT_DRIVER_CLASSES`]). Anything else, known or not, fails closed.
///
/// One read proves nothing alone: an event driver's personality may defer
/// its matching (`IOMatchDefer`), so "nothing bound yet" reads the same as
/// "nothing bound". A platform keeps a device only through [`DriverGate`],
/// which needs inert reads for [`DRIVER_SETTLE`] while the host is quiet.
///
/// # Errors
///
/// The first driver that is not inert.
pub fn bound_driver_verdict(drivers: &[BoundDriver]) -> Result<(), BoundDriverRefusal> {
    match drivers
        .iter()
        .find(|driver| !INERT_DRIVER_CLASSES.contains(&driver.class.as_str()))
    {
        Some(driver) => Err(BoundDriverRefusal::EventDriver {
            class: driver.class.clone(),
        }),
        None => Ok(()),
    }
}

/// How long a published device must read inert, with the host's driver
/// matching quiet, before [`DriverGate`] keeps it.
pub const DRIVER_SETTLE: Duration = Duration::from_secs(1);
/// How long [`DriverGate`] waits for a verdict before it refuses the device.
pub const DRIVER_DEADLINE: Duration = Duration::from_secs(5);
/// Input reports a [`DriverGate`] holds before its verdict; past it the
/// device is refused.
pub const MAX_HELD_REPORTS: usize = 64;

/// One read of what the host bound to a published device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverRead {
    /// Every driver or service bound to it.
    pub drivers: Vec<BoundDriver>,
    /// Whether the host had finished matching drivers to it when it was
    /// read (on macOS, the service was not busy).
    pub quiet: bool,
}

/// What a [`DriverGate`] says now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverVerdict {
    /// Not decided: read again; no input report may reach the device.
    Pending,
    /// The device may stay, and its input flows; keep reading, since a driver
    /// may bind later.
    Keep,
    /// The device must go, now. Final.
    Refused(DriverRefusal),
}

/// Why a [`DriverGate`] refused a published device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverRefusal {
    /// A driver that is not inert bound it.
    Bound(BoundDriverRefusal),
    /// The host was still matching drivers, or a driver could not be ruled
    /// out, after [`DRIVER_DEADLINE`].
    Unsettled,
    /// More than [`MAX_HELD_REPORTS`] input reports arrived before the
    /// verdict.
    Overflow,
}

impl Display for DriverRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bound(refusal) => Display::fmt(refusal, formatter),
            Self::Unsettled => {
                formatter.write_str("this host had not settled which driver takes it in time")
            }
            Self::Overflow => formatter.write_str(
                "it sent more input reports than are held before its drivers are checked",
            ),
        }
    }
}

impl std::error::Error for DriverRefusal {}

/// What a [`DriverGate`] does with one input report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldReport {
    /// Deliver it to the device now.
    Deliver(Vec<u8>),
    /// Held until the verdict.
    Held,
    /// Dropped: the device is refused.
    Dropped,
}

/// The post-publish driver check of one published device, sans-I/O: the
/// macOS form of the post-bind check (ADR 0030 decision 6, design §7.4).
///
/// The contract a platform follows:
/// 1. after publishing, read the drivers ([`DriverRead`]) and call
///    [`Self::observe`] until it is not [`DriverVerdict::Pending`], at least
///    every [`DRIVER_SETTLE`] / 4;
/// 2. pass every input report through [`Self::report`]: none reaches the
///    device while the verdict is pending, the same rule as the Linux
///    [`crate::device_lifecycle::InputGate`]; on [`DriverVerdict::Keep`]
///    deliver [`Self::release`]'s held reports, in order;
/// 3. keep observing while the device exists; a later
///    [`DriverVerdict::Refused`] removes it at once.
///
/// A non-inert driver refuses at once. The device is kept only after inert
/// reads with the host quiet spanning [`DRIVER_SETTLE`], so a driver whose
/// matching was deferred is seen first. No verdict by [`DRIVER_DEADLINE`]
/// refuses it.
#[derive(Debug)]
pub struct DriverGate {
    started: Instant,
    /// The first of the current run of quiet, inert reads.
    inert_since: Option<Instant>,
    verdict: DriverVerdict,
    held: Vec<(u8, Vec<u8>)>,
}

impl DriverGate {
    /// A gate for a device published at `now`.
    #[must_use]
    pub const fn new(now: Instant) -> Self {
        Self {
            started: now,
            inert_since: None,
            verdict: DriverVerdict::Pending,
            held: Vec::new(),
        }
    }

    /// The verdict now.
    #[must_use]
    pub const fn verdict(&self) -> &DriverVerdict {
        &self.verdict
    }

    /// One read of the host's drivers, at `now`.
    pub fn observe(&mut self, read: &DriverRead, now: Instant) -> &DriverVerdict {
        if matches!(self.verdict, DriverVerdict::Refused(_)) {
            return &self.verdict;
        }
        if let Err(refusal) = bound_driver_verdict(&read.drivers) {
            return self.refuse(DriverRefusal::Bound(refusal));
        }
        if self.verdict == DriverVerdict::Keep {
            return &self.verdict;
        }
        if read.quiet {
            let since = *self.inert_since.get_or_insert(now);
            if now.duration_since(since) >= DRIVER_SETTLE {
                self.verdict = DriverVerdict::Keep;
                return &self.verdict;
            }
        } else {
            self.inert_since = None;
        }
        if now.duration_since(self.started) >= DRIVER_DEADLINE {
            return self.refuse(DriverRefusal::Unsettled);
        }
        &self.verdict
    }

    /// An input report for the published device at `index`.
    pub fn report(&mut self, index: u8, report: Vec<u8>) -> HeldReport {
        match self.verdict {
            DriverVerdict::Keep => HeldReport::Deliver(report),
            DriverVerdict::Refused(_) => HeldReport::Dropped,
            DriverVerdict::Pending if self.held.len() >= MAX_HELD_REPORTS => {
                self.refuse(DriverRefusal::Overflow);
                HeldReport::Dropped
            }
            DriverVerdict::Pending => {
                self.held.push((index, report));
                HeldReport::Held
            }
        }
    }

    /// The reports held before [`DriverVerdict::Keep`], in order; empty
    /// before it.
    pub fn release(&mut self) -> Vec<(u8, Vec<u8>)> {
        if self.verdict == DriverVerdict::Keep {
            std::mem::take(&mut self.held)
        } else {
            Vec::new()
        }
    }

    fn refuse(&mut self, refusal: DriverRefusal) -> &DriverVerdict {
        self.held.clear();
        self.verdict = DriverVerdict::Refused(refusal);
        &self.verdict
    }
}

/// Every usage that names an `Input` main item, with the page of the
/// Application collection it belongs to, from the shared descriptor walker.
pub(crate) fn input_usages(descriptor: &[u8]) -> Result<Vec<InputUsage>, PublishRefusal> {
    parse_with_inputs(descriptor)
        .map(|(_, inputs)| inputs)
        .map_err(|_| PublishRefusal::Malformed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{INTUOS5_PEN_REPORT_DESCRIPTOR, WacomIntuos5};

    const BOOT_KEYBOARD: &[u8] = &[
        0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00, 0x25,
        0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0xC0,
    ];
    /// A standard pen: Digitizer/Pen with tip, in-range, X/Y and pressure.
    const STANDARD_PEN: &[u8] = &[
        0x05, 0x0D, 0x09, 0x02, 0xA1, 0x01, 0x09, 0x20, 0xA1, 0x00, 0x09, 0x42, 0x09, 0x32, 0x15,
        0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x02, 0x81, 0x02, 0x95, 0x06, 0x81, 0x03, 0x05, 0x01,
        0x09, 0x30, 0x09, 0x31, 0x26, 0xFF, 0x7F, 0x75, 0x10, 0x95, 0x02, 0x81, 0x02, 0x05, 0x0D,
        0x09, 0x30, 0x26, 0xFF, 0x1F, 0x95, 0x01, 0x81, 0x02, 0xC0, 0xC0,
    ];

    #[test]
    fn a_host_without_seats_publishes_pens_and_vendor_interfaces_only() {
        let policy = HidPublishPolicy::PenAndVendorOnly;
        // The Intuos5: vendor pen (0xFF0D), touch on 0xFF00 (also Apple's
        // own vendor page, so withheld), boot mouse.
        assert_eq!(publishable(policy, INTUOS5_PEN_REPORT_DESCRIPTOR), Ok(()));
        assert_eq!(
            publishable(policy, WacomIntuos5::report_descriptor(1).unwrap()),
            Err(PublishRefusal::ApplePage {
                usage_page: 0xFF00,
                usage: 0x01
            })
        );
        assert_eq!(
            publishable(policy, WacomIntuos5::report_descriptor(2).unwrap()),
            Err(PublishRefusal::Collection {
                usage_page: 0x01,
                usage: 0x02
            })
        );
        assert_eq!(publishable(policy, STANDARD_PEN), Ok(()));
        assert_eq!(
            publishable(policy, BOOT_KEYBOARD),
            Err(PublishRefusal::Collection {
                usage_page: 0x01,
                usage: 0x06
            })
        );
        // A seat-isolating host publishes everything it authorized.
        assert_eq!(
            publishable(HidPublishPolicy::AllAuthorized, BOOT_KEYBOARD),
            Ok(())
        );
    }

    #[test]
    fn keys_hidden_inside_a_pen_or_vendor_collection_are_refused() {
        let policy = HidPublishPolicy::PenAndVendorOnly;
        // A digitizer collection whose input is the keyboard modifier range.
        let keys_in_pen = [
            0x05, 0x0D, 0x09, 0x02, 0xA1, 0x01, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x75, 0x01,
            0x95, 0x08, 0x81, 0x02, 0xC0,
        ];
        assert_eq!(
            publishable(policy, &keys_in_pen),
            Err(PublishRefusal::Input {
                usage_page: 0x07,
                usage: 0xE0
            })
        );
        // A vendor collection carrying a consumer usage as an extended usage.
        let consumer_in_vendor = [
            0x06, 0xA0, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x0B, 0xE9, 0x00, 0x0C, 0x00, 0x75, 0x01,
            0x95, 0x01, 0x81, 0x02, 0xC0,
        ];
        assert_eq!(
            publishable(policy, &consumer_in_vendor),
            Err(PublishRefusal::Input {
                usage_page: 0x0C,
                usage: 0xE9
            })
        );
        // System control (power, sleep) in a vendor collection.
        let system_in_vendor = [
            0x06, 0xA0, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x05, 0x01, 0x09, 0x82, 0x75, 0x01, 0x95,
            0x01, 0x81, 0x02, 0xC0,
        ];
        assert_eq!(
            publishable(policy, &system_in_vendor),
            Err(PublishRefusal::Input {
                usage_page: 0x01,
                usage: 0x82
            })
        );
        // Keyboard usages on a feature or output item inject nothing.
        let leds_in_vendor = [
            0x06, 0xA0, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x05, 0x08, 0x19, 0x01, 0x29, 0x05, 0x75,
            0x01, 0x95, 0x05, 0x91, 0x02, 0xC0,
        ];
        assert_eq!(publishable(policy, &leds_in_vendor), Ok(()));
        // Truncated and unbalanced descriptors are refused, not guessed at.
        assert_eq!(
            publishable(policy, &STANDARD_PEN[..STANDARD_PEN.len() - 1]),
            Err(PublishRefusal::Malformed)
        );
        assert_eq!(publishable(policy, &[0x05]), Err(PublishRefusal::Malformed));
    }

    #[test]
    fn apple_vendor_pages_that_macos_turns_into_events_are_refused() {
        let policy = HidPublishPolicy::PenAndVendorOnly;
        // An Apple vendor keyboard collection: Spotlight (0xFF01:0x01) …
        // Launchpad (0x04).
        let apple_keyboard = [
            0x06, 0x01, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x19, 0x01, 0x29, 0x04, 0x75, 0x01, 0x95,
            0x04, 0x81, 0x02, 0xC0,
        ];
        assert_eq!(
            publishable(policy, &apple_keyboard),
            Err(PublishRefusal::ApplePage {
                usage_page: 0xFF01,
                usage: 0x01
            })
        );
        // The same keys inside a tablet's own vendor collection (0xFF0D),
        // as a page switch and as an extended usage.
        let apple_keys_in_pen = [
            0x06, 0x0D, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x06, 0x01, 0xFF, 0x09, 0x04, 0x75, 0x01,
            0x95, 0x01, 0x81, 0x02, 0xC0,
        ];
        assert_eq!(
            publishable(policy, &apple_keys_in_pen),
            Err(PublishRefusal::ApplePage {
                usage_page: 0xFF01,
                usage: 0x04
            })
        );
        let extended_brightness = [
            0x06, 0x0D, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x0B, 0x20, 0x00, 0x01, 0xFF, 0x75, 0x01,
            0x95, 0x01, 0x81, 0x02, 0xC0,
        ];
        assert_eq!(
            publishable(policy, &extended_brightness),
            Err(PublishRefusal::ApplePage {
                usage_page: 0xFF01,
                usage: 0x20
            })
        );
        // Every listed page is refused as a collection.
        for page in APPLE_EVENT_PAGES {
            let [low, high] = page.to_le_bytes();
            let collection = [
                0x06, low, high, 0x09, 0x01, 0xA1, 0x01, 0x09, 0x01, 0x75, 0x08, 0x95, 0x01, 0x81,
                0x02, 0xC0,
            ];
            assert!(
                matches!(
                    publishable(policy, &collection),
                    Err(PublishRefusal::ApplePage { usage_page, .. }) if usage_page == page
                ),
                "{page:#06x}"
            );
        }
    }

    #[test]
    fn vendor_inputs_must_be_on_the_interface_s_own_vendor_page() {
        let policy = HidPublishPolicy::PenAndVendorOnly;
        // A tablet's vendor collection (0xFFA0) with inputs on its own page.
        let own_page = [
            0x06, 0xA0, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x09, 0x02, 0x75, 0x08, 0x95, 0x04, 0x81,
            0x02, 0xC0,
        ];
        assert_eq!(publishable(policy, &own_page), Ok(()));
        // The same collection reporting on another vendor page, which this
        // host cannot vouch for (an Apple page whose value is not public).
        let other_page = [
            0x06, 0xA0, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x06, 0xA1, 0xFF, 0x09, 0x02, 0x75, 0x08,
            0x95, 0x04, 0x81, 0x02, 0xC0,
        ];
        assert_eq!(
            publishable(policy, &other_page),
            Err(PublishRefusal::Input {
                usage_page: 0xFFA1,
                usage: 0x02
            })
        );
        // Vendor inputs inside a digitizer collection are not the tablet's
        // own page either.
        let vendor_in_pen = [
            0x05, 0x0D, 0x09, 0x02, 0xA1, 0x01, 0x06, 0xA0, 0xFF, 0x09, 0x02, 0x75, 0x08, 0x95,
            0x01, 0x81, 0x02, 0xC0,
        ];
        assert_eq!(
            publishable(policy, &vendor_in_pen),
            Err(PublishRefusal::Input {
                usage_page: 0xFFA0,
                usage: 0x02
            })
        );
    }

    /// Every tablet descriptor the tests know, under the tablet route's
    /// policy, as one line each: the macOS forwarding policy changes none.
    #[test]
    fn every_tablet_fixture_is_published_or_withheld_exactly_as_before() {
        use crate::descriptor_fixtures as fixtures;
        let mut cases: Vec<(String, &[u8])> = vec![
            ("intuos5-pen".to_owned(), INTUOS5_PEN_REPORT_DESCRIPTOR),
            ("standard-pen".to_owned(), STANDARD_PEN),
            (
                "style-pen".to_owned(),
                fixtures::INTUOS5_STYLE_PEN_INTERFACE,
            ),
            (
                "style-vendor-control".to_owned(),
                fixtures::INTUOS5_STYLE_VENDOR_CONTROL_INTERFACE,
            ),
            (
                "style-mouse".to_owned(),
                fixtures::INTUOS5_STYLE_MOUSE_INTERFACE,
            ),
            (
                "pen-without-extent".to_owned(),
                fixtures::PEN_WITHOUT_PHYSICAL_EXTENT,
            ),
            (
                "pen-empty-extent".to_owned(),
                fixtures::PEN_WITH_EMPTY_PHYSICAL_EXTENT,
            ),
            (
                "synthetic".to_owned(),
                crate::SyntheticTabletDevice::report_descriptor(),
            ),
        ];
        for interface in 0..3 {
            cases.push((
                format!("intuos5-{interface}"),
                WacomIntuos5::report_descriptor(interface).unwrap(),
            ));
        }
        for (label, descriptor) in fixtures::GENERIC_PEN_FIXTURES {
            cases.push(((*label).to_owned(), descriptor));
        }
        let replay: Vec<String> = cases
            .iter()
            .map(|(label, descriptor)| {
                format!(
                    "{label}: {:?}",
                    publishable(HidPublishPolicy::PenAndVendorOnly, descriptor)
                )
            })
            .collect();
        assert_eq!(replay.join("\n"), TABLET_REPLAY.trim());
    }

    /// [`every_tablet_fixture_is_published_or_withheld_exactly_as_before`]'s
    /// outcomes, recorded on 0.22.0 before the macOS forwarding policy.
    const TABLET_REPLAY: &str = "
intuos5-pen: Ok(())
standard-pen: Ok(())
style-pen: Ok(())
style-vendor-control: Err(ApplePage { usage_page: 65280, usage: 1 })
style-mouse: Err(Collection { usage_page: 1, usage: 2 })
pen-without-extent: Ok(())
pen-empty-extent: Ok(())
synthetic: Ok(())
intuos5-0: Ok(())
intuos5-1: Err(ApplePage { usage_page: 65280, usage: 1 })
intuos5-2: Err(Collection { usage_page: 1, usage: 2 })
huion-style: Ok(())
gaomon-style: Ok(())
xp-pen-style: Err(Collection { usage_page: 1, usage: 2 })
wacom-generic-style: Ok(())
windows-style: Ok(())
";

    /// A DualSense-shaped pad (structure only): one Gamepad collection with
    /// axes, a hat switch, buttons, triggers and `0xFF00` vendor bytes, a
    /// vendor output and a vendor feature report.
    const VENDOR_GAMEPAD: &[u8] = &[
        0x05, 0x01, 0x09, 0x05, 0xA1, 0x01, 0x85, 0x01, // Gamepad, report 1
        0x09, 0x30, 0x09, 0x31, 0x09, 0x32, 0x09, 0x35, 0x15, 0x00, 0x26, 0xFF, 0x00, 0x75, 0x08,
        0x95, 0x04, 0x81, 0x02, // X, Y, Z, Rz
        0x09, 0x39, 0x15, 0x00, 0x25, 0x07, 0x75, 0x04, 0x95, 0x01, 0x81, 0x42, // hat
        0x05, 0x09, 0x19, 0x01, 0x29, 0x0E, 0x25, 0x01, 0x75, 0x01, 0x95, 0x0E, 0x81, 0x02, 0x06,
        0x00, 0xFF, 0x09, 0x20, 0x75, 0x06, 0x95, 0x01, 0x25, 0x7F, 0x81, 0x02, // vendor
        0x05, 0x01, 0x09, 0x33, 0x09, 0x34, 0x26, 0xFF, 0x00, 0x75, 0x08, 0x95, 0x02, 0x81, 0x02,
        0x06, 0x00, 0xFF, 0x09, 0x21, 0x95, 0x36, 0x81, 0x02, // vendor bytes
        0x85, 0x05, 0x09, 0x22, 0x95, 0x1F, 0x91, 0x02, // vendor output
        0x06, 0x80, 0xFF, 0x85, 0x08, 0x09, 0x23, 0x95, 0x3F, 0xB1, 0x02, // vendor feature
        0xC0,
    ];

    fn vendor_collection(usage: u8) -> [u8; 16] {
        [
            0x06, 0x00, 0xFF, 0x09, usage, 0xA1, 0x01, 0x09, 0x01, 0x75, 0x08, 0x95, 0x01, 0x81,
            0x02, 0xC0,
        ]
    }

    #[test]
    fn a_forwarded_game_controller_or_vendor_device_is_published_on_macos() {
        use crate::descriptor_fixtures as fixtures;
        let policy = HidPublishPolicy::GameAndVendorOnly;
        assert_eq!(publishable(policy, VENDOR_GAMEPAD), Ok(()));
        assert_eq!(publishable(policy, fixtures::GAMEPAD), Ok(()));
        // A joystick with a hat switch.
        let joystick = [
            0x05, 0x01, 0x09, 0x04, 0xA1, 0x01, 0x09, 0x39, 0x25, 0x07, 0x75, 0x04, 0x95, 0x01,
            0x81, 0x42, 0x75, 0x04, 0x81, 0x03, 0xC0,
        ];
        assert_eq!(publishable(policy, &joystick), Ok(()));
        // The colour panel's vendor collection is `0xFF00:0x01`, not one of
        // Apple's.
        assert_eq!(
            publishable(policy, fixtures::COLOUR_PANEL_REPORT_DESCRIPTOR),
            Ok(())
        );
        // Vendor data on another vendor page inside a vendor collection, and
        // an NX event usage outside a vendor message collection.
        let other_vendor_page = [
            0x06, 0xA0, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x06, 0x00, 0xFF, 0x09, 0x17, 0x75, 0x08,
            0x95, 0x01, 0x81, 0x02, 0xC0,
        ];
        assert_eq!(publishable(policy, &other_vendor_page), Ok(()));
        // The tablet route keeps refusing the pad: a tablet stays as it was.
        assert!(publishable(HidPublishPolicy::PenAndVendorOnly, VENDOR_GAMEPAD).is_err());
    }

    #[test]
    fn apples_own_vendor_collections_are_refused_wherever_they_are() {
        let policy = HidPublishPolicy::GameAndVendorOnly;
        for usage in APPLE_COLLECTION_USAGES {
            assert_eq!(
                publishable(policy, &vendor_collection(u8::try_from(usage).unwrap())),
                Err(PublishRefusal::ApplePage {
                    usage_page: APPLE_VENDOR_PAGE,
                    usage
                }),
                "{usage:#04x}"
            );
        }
        // A vendor message collection inside an admitted one, with its NX
        // event usage.
        let nested_message = [
            0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x09, 0x23, 0xA1, 0x02, 0x09, 0x17, 0x75,
            0x08, 0x95, 0x01, 0x81, 0x02, 0xC0, 0xC0,
        ];
        assert_eq!(
            publishable(policy, &nested_message),
            Err(PublishRefusal::ApplePage {
                usage_page: APPLE_VENDOR_PAGE,
                usage: 0x23
            })
        );
        // Apple's other event pages stay refused, as collections and as
        // inputs inside a pad.
        assert_eq!(
            publishable(
                policy,
                &[
                    0x06, 0x01, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x09, 0x01, 0x75, 0x08, 0x95, 0x01,
                    0x81, 0x02, 0xC0,
                ]
            ),
            Err(PublishRefusal::ApplePage {
                usage_page: 0xFF01,
                usage: 0x01
            })
        );
        let apple_keys_in_pad = [
            0x05, 0x01, 0x09, 0x05, 0xA1, 0x01, 0x06, 0x01, 0xFF, 0x09, 0x04, 0x75, 0x01, 0x95,
            0x01, 0x81, 0x02, 0xC0,
        ];
        assert_eq!(
            publishable(policy, &apple_keys_in_pad),
            Err(PublishRefusal::ApplePage {
                usage_page: 0xFF01,
                usage: 0x04
            })
        );
    }

    #[test]
    fn a_multi_axis_controller_and_session_input_are_never_published_on_macos() {
        use crate::descriptor_fixtures as fixtures;
        let policy = HidPublishPolicy::GameAndVendorOnly;
        let multi_axis = PublishRefusal::MultiAxis {
            usage_page: 0x01,
            usage: 0x08,
        };
        assert_eq!(
            publishable(policy, fixtures::MULTI_AXIS_CONTROLLER),
            Err(multi_axis)
        );
        // Inside a vendor collection, as a physical collection.
        let nested = [
            0x06, 0xA0, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x05, 0x01, 0x09, 0x08, 0xA1, 0x00, 0x09,
            0x30, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02, 0xC0, 0xC0,
        ];
        assert_eq!(publishable(policy, &nested), Err(multi_axis));
        for (descriptor, page, usage) in [
            (fixtures::CONSUMER_CONTROL, 0x0C, 0x01),
            (BOOT_KEYBOARD, 0x01, 0x06),
            (STANDARD_PEN, 0x0D, 0x02),
        ] {
            assert_eq!(
                publishable(policy, descriptor),
                Err(PublishRefusal::Collection {
                    usage_page: page,
                    usage
                })
            );
        }
        // Keys, consumer and system-control inputs inside a pad.
        for (page_item, usage, page) in [
            ([0x05, 0x07], 0x04, 0x07),
            ([0x05, 0x0C], 0xE9, 0x0C),
            ([0x05, 0x0B], 0x20, 0x0B),
            ([0x05, 0x01], 0x82, 0x01),
        ] {
            let descriptor = [
                0x05,
                0x01,
                0x09,
                0x05,
                0xA1,
                0x01,
                page_item[0],
                page_item[1],
                0x09,
                usage,
                0x75,
                0x01,
                0x95,
                0x01,
                0x81,
                0x02,
                0xC0,
            ];
            assert_eq!(
                publishable(policy, &descriptor),
                Err(PublishRefusal::Input {
                    usage_page: page,
                    usage: u16::from(usage)
                }),
                "{page:#04x}:{usage:#04x}"
            );
        }
        assert_eq!(
            publishable(policy, &VENDOR_GAMEPAD[..VENDOR_GAMEPAD.len() - 1]),
            Err(PublishRefusal::Malformed)
        );
    }

    #[test]
    fn a_published_device_stays_only_with_no_driver_or_an_inert_one() {
        let bound = |classes: &[&str]| -> Vec<BoundDriver> {
            classes
                .iter()
                .map(|class| BoundDriver {
                    class: (*class).to_owned(),
                })
                .collect()
        };
        assert_eq!(bound_driver_verdict(&[]), Ok(()));
        assert_eq!(
            bound_driver_verdict(&bound(&["AppleGCHIDEventDummyService"])),
            Ok(())
        );
        assert_eq!(
            bound_driver_verdict(&bound(&["IOHIDEventDummyService"])),
            Ok(())
        );
        // An event driver, or anything this host cannot name as inert.
        for class in [
            "AppleUserHIDEventDriver",
            "IOHIDEventDriver",
            "AppleSPUCT7xx",
            "Unknown",
        ] {
            assert_eq!(
                bound_driver_verdict(&bound(&["IOHIDEventDummyService", class])),
                Err(BoundDriverRefusal::EventDriver {
                    class: class.to_owned()
                })
            );
        }
    }

    /// The reviewer's shape and its two variants: a pen, a pointer and a
    /// consumer control nested as Physical collections, which macOS adds to
    /// the device's usage pairs and an event driver matches.
    #[test]
    fn a_pen_pointer_or_consumer_nested_in_an_admitted_collection_is_refused_on_macos() {
        let policy = HidPublishPolicy::GameAndVendorOnly;
        let pen_in_vendor = [
            0x06, 0x80, 0xFF, 0x09, 0x01, 0xA1, 0x01, // vendor 0xFF80:1, Application
            0x05, 0x0D, 0x09, 0x02, 0xA1, 0x00, // Digitizer Pen, Physical
            0x09, 0x42, 0x09, 0x32, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x02, 0x81, 0x02,
            0x95, 0x06, 0x81, 0x03, // tip switch, in range
            0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x26, 0xFF, 0x7F, 0x75, 0x10, 0x95, 0x02, 0x81,
            0x02, // absolute X, Y
            0xC0, 0xC0,
        ];
        assert_eq!(
            publishable(policy, &pen_in_vendor),
            Err(PublishRefusal::Collection {
                usage_page: 0x0D,
                usage: 0x02
            })
        );
        let pointer_in_joystick = [
            0x05, 0x01, 0x09, 0x04, 0xA1, 0x01, // Joystick, Application
            0x09, 0x01, 0xA1, 0x00, // Pointer, Physical
            0x05, 0x09, 0x19, 0x01, 0x29, 0x03, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x03,
            0x81, 0x02, 0x95, 0x05, 0x81, 0x03, // buttons
            0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x26, 0xFF, 0x00, 0x75, 0x08, 0x95, 0x02, 0x81,
            0x02, 0xC0, 0xC0,
        ];
        assert_eq!(
            publishable(policy, &pointer_in_joystick),
            Err(PublishRefusal::Collection {
                usage_page: 0x01,
                usage: 0x01
            })
        );
        let consumer_in_pad = [
            0x05, 0x01, 0x09, 0x05, 0xA1, 0x01, // Gamepad, Application
            0x05, 0x0C, 0x09, 0x01, 0xA1, 0x00, // Consumer Control, Physical
            0x06, 0x00, 0xFF, 0x09, 0x20, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02, 0xC0, 0xC0,
        ];
        assert_eq!(
            publishable(policy, &consumer_in_pad),
            Err(PublishRefusal::Collection {
                usage_page: 0x0C,
                usage: 0x01
            })
        );
        // Digitizer inputs are refused on this route wherever they are.
        let digitizer_input = [
            0x06, 0x80, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x05, 0x0D, 0x09, 0x42, 0x75, 0x01, 0x95,
            0x01, 0x81, 0x02, 0xC0,
        ];
        assert_eq!(
            publishable(policy, &digitizer_input),
            Err(PublishRefusal::Input {
                usage_page: 0x0D,
                usage: 0x42
            })
        );
        // A Logical collection is not a usage pair: vendor data stays.
        let logical_in_pad = [
            0x05, 0x01, 0x09, 0x05, 0xA1, 0x01, 0x06, 0x00, 0xFF, 0x09, 0x30, 0xA1, 0x02, 0x09,
            0x31, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02, 0xC0, 0xC0,
        ];
        assert_eq!(publishable(policy, &logical_in_pad), Ok(()));
    }

    fn read(classes: &[&str], quiet: bool) -> DriverRead {
        DriverRead {
            drivers: classes
                .iter()
                .map(|class| BoundDriver {
                    class: (*class).to_owned(),
                })
                .collect(),
            quiet,
        }
    }

    #[test]
    fn a_device_is_kept_only_after_settled_inert_reads_and_its_input_waits_for_that() {
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let mut gate = DriverGate::new(start);
        assert_eq!(
            gate.observe(&read(&[], true), at(0)),
            &DriverVerdict::Pending
        );
        assert_eq!(gate.report(0, vec![1]), HeldReport::Held);
        // The host is matching again: the settle starts over.
        assert_eq!(
            gate.observe(&read(&[], false), at(600)),
            &DriverVerdict::Pending
        );
        assert_eq!(
            gate.observe(&read(&["AppleGCHIDEventDummyService"], true), at(900)),
            &DriverVerdict::Pending
        );
        assert_eq!(gate.release(), [], "nothing before the verdict");
        assert_eq!(gate.report(0, vec![2]), HeldReport::Held);
        assert_eq!(
            gate.observe(&read(&["AppleGCHIDEventDummyService"], true), at(1_900)),
            &DriverVerdict::Keep
        );
        assert_eq!(gate.release(), [(0, vec![1]), (0, vec![2])]);
        assert_eq!(gate.report(0, vec![3]), HeldReport::Deliver(vec![3]));
        // A driver that binds later removes it.
        assert!(matches!(
            gate.observe(&read(&["IOHIDEventDriver"], true), at(5_000)),
            DriverVerdict::Refused(DriverRefusal::Bound(_))
        ));
        assert_eq!(gate.report(0, vec![4]), HeldReport::Dropped);
    }

    #[test]
    fn a_deferred_event_driver_a_host_that_never_settles_or_a_flood_refuses_the_device() {
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        // Nothing bound at first, then a deferred event driver: refused,
        // and what was held never reaches the device.
        let mut gate = DriverGate::new(start);
        assert_eq!(
            gate.observe(&read(&[], true), at(0)),
            &DriverVerdict::Pending
        );
        assert_eq!(gate.report(0, vec![1]), HeldReport::Held);
        assert!(matches!(
            gate.observe(&read(&["AppleUserHIDEventDriver"], true), at(400)),
            DriverVerdict::Refused(DriverRefusal::Bound(_))
        ));
        assert_eq!(gate.release(), []);
        assert!(matches!(
            gate.observe(&read(&[], true), at(3_000)),
            DriverVerdict::Refused(_)
        ));
        // Still matching at the deadline.
        let mut gate = DriverGate::new(start);
        assert_eq!(
            gate.observe(&read(&[], false), at(4_000)),
            &DriverVerdict::Pending
        );
        assert_eq!(
            gate.observe(&read(&[], false), at(5_000)),
            &DriverVerdict::Refused(DriverRefusal::Unsettled)
        );
        // More reports than are held.
        let mut gate = DriverGate::new(start);
        for n in 0..MAX_HELD_REPORTS {
            assert_eq!(
                gate.report(0, vec![u8::try_from(n % 256).unwrap()]),
                HeldReport::Held
            );
        }
        assert_eq!(gate.report(0, vec![0]), HeldReport::Dropped);
        assert_eq!(
            gate.verdict(),
            &DriverVerdict::Refused(DriverRefusal::Overflow)
        );
    }
}
