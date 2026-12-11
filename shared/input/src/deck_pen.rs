// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! A Deck's own pen samples to the typed pen wire ([`PenEvent`]).
//!
//! A Deck reads its pen from the operating system (`AppKit` tablet events on
//! a Mac, `WM_POINTER` with `POINTER_PEN_INFO` on Windows) and sends the
//! vendor-neutral sample every host accepts: a position normalized into the
//! video's image rectangle, pressure `0..=1`, tilt in degrees, rotation
//! `0..360`, pen or eraser, proximity, contact and barrel buttons. This
//! module holds everything about that which does not need the operating
//! system, so the two Decks send the same pen by construction (ED-0001):
//! the image-rectangle normalization, [`DeckPen`] (one sample model,
//! [`DeckPenSample`], to the wire), [`PenClock`], the mouse rule while a
//! pen is in range ([`route_mouse_while_pen`]), and both readings of the
//! operating system's pen: Windows Ink ([`WindowsInkSample`], Microsoft's
//! published ranges) and `AppKit` ([`AppKitPenPoint`],
//! [`AppKitPenProximity`], Apple's documented conventions), converted
//! through [`crate::pen_axes`]. A platform adapter only reads its event
//! into one of those.

use crate::pen_axes::{
    WINDOWS_INK_PRESSURE_RANGE, normalize_logical, tilt_logical_to_degrees, wrap_rotation_degrees,
};
use crate::pen_buttons::{DriverClick, PenButtonMap, PenButtonsHeld};
use crate::{LowLatencyMetadata, PenEvent, PenTool};

/// Where the video is drawn in the window, top-left origin, in the same
/// units as the samples (points on a Mac, client pixels on Windows).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImageRect {
    /// Left edge.
    pub left: f64,
    /// Top edge.
    pub top: f64,
    /// Width; positive.
    pub width: f64,
    /// Height; positive.
    pub height: f64,
}

impl ImageRect {
    /// A window-relative point (top-left origin) as a normalized position in
    /// the image, clamped to its edges as the mouse is. `None` for a
    /// degenerate rectangle or a non-finite point.
    #[must_use]
    pub fn normalize(self, x: f64, y: f64) -> Option<(f64, f64)> {
        let valid = [self.left, self.top, self.width, self.height, x, y]
            .iter()
            .all(|value| value.is_finite())
            && self.width > 0.0
            && self.height > 0.0;
        if !valid {
            return None;
        }
        Some((
            ((x - self.left) / self.width).clamp(0.0, 1.0),
            ((y - self.top) / self.height).clamp(0.0, 1.0),
        ))
    }
}

/// `POINTER_FLAG_INRANGE`.
pub const POINTER_FLAG_INRANGE: u32 = 0x0000_0002;
/// `POINTER_FLAG_INCONTACT`.
pub const POINTER_FLAG_INCONTACT: u32 = 0x0000_0004;
/// `POINTER_FLAG_SECONDBUTTON`: a pen's barrel button, in contact.
pub const POINTER_FLAG_SECONDBUTTON: u32 = 0x0000_0020;
/// `PEN_FLAG_BARREL`.
pub const PEN_FLAG_BARREL: u32 = 0x0000_0001;
/// `PEN_FLAG_INVERTED`: the eraser end is towards the screen.
pub const PEN_FLAG_INVERTED: u32 = 0x0000_0002;
/// `PEN_FLAG_ERASER`: the eraser is pressed to the screen.
pub const PEN_FLAG_ERASER: u32 = 0x0000_0004;
/// `PEN_MASK_PRESSURE`.
pub const PEN_MASK_PRESSURE: u32 = 0x0000_0001;
/// `PEN_MASK_ROTATION`.
pub const PEN_MASK_ROTATION: u32 = 0x0000_0002;
/// `PEN_MASK_TILT_X`.
pub const PEN_MASK_TILT_X: u32 = 0x0000_0004;
/// `PEN_MASK_TILT_Y`.
pub const PEN_MASK_TILT_Y: u32 = 0x0000_0008;

/// Windows Ink's tilt range, whole degrees `-90..=90`.
const WINDOWS_INK_TILT_RANGE: crate::pen_axes::LogicalRange =
    match crate::pen_axes::LogicalRange::new(-90, 90) {
        Some(range) => range,
        None => panic!("tilt range"),
    };

/// Pressure for a pen in contact whose operating system reports no pressure
/// axis, as the W3C Pointer Events default for a pressed button without
/// pressure support. A pressure the operating system does report, zero
/// included, is sent as it is.
pub const CONTACT_WITHOUT_PRESSURE: f32 = 0.5;

/// The side buttons an operating system reports by position for one
/// sample (what they do is [`PenButtonMap`]'s).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools, reason = "independent switches")]
pub struct PenSideButtons {
    /// The Windows Ink barrel button.
    pub barrel: bool,
    /// The side switch nearer the tip.
    pub lower: bool,
    /// The side switch further from the tip.
    pub upper: bool,
}

/// One pen reading as a Deck's operating system reports it, decoded by the
/// platform adapter ([`WindowsInkSample::deck_sample`],
/// [`AppKitPenPoint::deck_sample`], [`AppKitPenProximity::deck_sample`]);
/// [`DeckPen`] turns it into the wire the same way on every Deck.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeckPenSample {
    /// Window X, top-left origin, in the units of the [`ImageRect`].
    pub x: f64,
    /// Window Y, top-left origin.
    pub y: f64,
    /// The pen is within the digitizer's range.
    pub in_range: bool,
    /// Which end of the pen.
    pub tool: PenTool,
    /// The operating system's tip switch.
    pub contact: bool,
    /// `0..=1`; `None` when the operating system reports no pressure axis.
    pub pressure: Option<f32>,
    /// Degrees `-90..=90` (W3C `tiltX`); `None`: not reported.
    pub tilt_x_degrees: Option<f32>,
    /// Degrees `-90..=90` (W3C `tiltY`, towards the user); `None`: not
    /// reported.
    pub tilt_y_degrees: Option<f32>,
    /// Degrees `0..360`; `None`: not reported.
    pub rotation_degrees: Option<f32>,
    /// Side buttons by position.
    pub side: PenSideButtons,
    /// A right or middle click the tablet driver performed with this
    /// reading (pressed or released); `None` when it says nothing.
    pub driver_click: Option<(DriverClick, bool)>,
}

/// A Deck's pen: [`DeckPenSample`]s to [`PenEvent`]s, with the state one
/// sample cannot carry.
///
/// - A sample in range is in proximity; the first one out of range (or
///   [`Self::leave`], for a window losing the pen) is one clean zeroed leave
///   at its position. Nothing is sent for a leave with nothing in range.
/// - Contact is the tip switch, or a positive pressure. A pen in contact
///   whose system reports no pressure axis presses at
///   [`CONTACT_WITHOUT_PRESSURE`]; a reported pressure is sent unchanged.
/// - Barrel buttons go through the session's [`PenButtonMap`]: buttons by
///   position (`side`), and a right or middle click the tablet driver
///   performs, carried by a sample or as a mouse click while the pen is in
///   range ([`Self::on_driver_click`]), held until the driver releases it
///   or the pen leaves. Entering range, or a change of tool, starts with
///   nothing held.
///
/// Sequence, `coalescable` and the timestamp come from the caller's
/// metadata; the session's send path ([`PenClock`],
/// `arcen_deck_core::input::pen_path`) owns them.
#[derive(Debug, Clone, Copy)]
pub struct DeckPen {
    in_proximity: bool,
    tool: PenTool,
    map: PenButtonMap,
    held: PenButtonsHeld,
    last: Option<PenEvent>,
    last_position: (f64, f64),
}

impl Default for DeckPen {
    fn default() -> Self {
        Self {
            in_proximity: false,
            tool: PenTool::Tip,
            map: PenButtonMap::default(),
            held: PenButtonsHeld::default(),
            last: None,
            last_position: (0.5, 0.5),
        }
    }
}

impl DeckPen {
    /// A pen with nothing in range and the default button mapping.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A pen with the session's button mapping.
    #[must_use]
    pub fn with_button_map(map: PenButtonMap) -> Self {
        Self {
            map,
            ..Self::default()
        }
    }

    /// The session's button mapping (its settings and its host); a pen in
    /// range keeps what it holds.
    pub const fn set_button_map(&mut self, map: PenButtonMap) {
        self.map = map;
    }

    /// The session's button mapping.
    #[must_use]
    pub const fn button_map(&self) -> PenButtonMap {
        self.map
    }

    /// Whether a pen is in range.
    #[must_use]
    pub const fn in_proximity(&self) -> bool {
        self.in_proximity
    }

    /// The end of the pen last in range.
    #[must_use]
    pub const fn tool(&self) -> PenTool {
        self.tool
    }

    /// Whether the pen in range touches the surface.
    #[must_use]
    pub fn touching(&self) -> bool {
        self.in_proximity && self.last.is_some_and(|event| event.touching)
    }

    /// Whether the driver's `click` is held on the pen.
    #[must_use]
    pub const fn driver_held(&self, click: DriverClick) -> bool {
        match click {
            DriverClick::Right => self.held.driver_right,
            DriverClick::Middle => self.held.driver_middle,
        }
    }

    /// Whether the pen holds any click its tablet driver performed.
    #[must_use]
    pub const fn holds_driver_click(&self) -> bool {
        self.held.driver_right || self.held.driver_middle
    }

    /// One sample; `None` when it cannot be placed or is invalid, or when an
    /// out-of-range sample follows nothing in range.
    pub fn on_sample(
        &mut self,
        sample: DeckPenSample,
        image: ImageRect,
        metadata: LowLatencyMetadata,
    ) -> Option<PenEvent> {
        let (x, y) = image.normalize(sample.x, sample.y)?;
        self.last_position = (x, y);
        if !sample.in_range {
            return self.leave_at(x, y, metadata);
        }
        if !self.in_proximity || self.tool != sample.tool {
            self.held = PenButtonsHeld::default();
        }
        self.in_proximity = true;
        self.tool = sample.tool;
        let pressure = match sample.pressure {
            Some(pressure) => pressure,
            None if sample.contact => CONTACT_WITHOUT_PRESSURE,
            None => 0.0,
        };
        self.held.barrel = sample.side.barrel;
        self.held.lower = sample.side.lower;
        self.held.upper = sample.side.upper;
        match sample.driver_click {
            Some((DriverClick::Right, held)) => self.held.driver_right = held,
            Some((DriverClick::Middle, held)) => self.held.driver_middle = held,
            None => {}
        }
        let event = PenEvent {
            x,
            y,
            pressure,
            tilt_x_degrees: sample.tilt_x_degrees.unwrap_or(0.0),
            tilt_y_degrees: sample.tilt_y_degrees.unwrap_or(0.0),
            rotation_degrees: sample.rotation_degrees.unwrap_or(0.0),
            tool: self.tool,
            in_proximity: true,
            touching: sample.contact || sample.pressure.is_some_and(|pressure| pressure > 0.0),
            buttons: self.map.wire_buttons(self.held),
            metadata,
        };
        event.validate().ok()?;
        self.last = Some(event);
        Some(event)
    }

    /// A right or middle click the tablet driver performed as a mouse click
    /// (`WM_RBUTTONDOWN`, a right-mouse event without tablet data, ...)
    /// while the pen is in range: the last sample again, with the click on
    /// the pen. `None` when no pen is in range (the click is the mouse's) or
    /// nothing changed.
    pub fn on_driver_click(
        &mut self,
        click: DriverClick,
        pressed: bool,
        metadata: LowLatencyMetadata,
    ) -> Option<PenEvent> {
        if !self.in_proximity {
            return None;
        }
        let held = match click {
            DriverClick::Right => &mut self.held.driver_right,
            DriverClick::Middle => &mut self.held.driver_middle,
        };
        if *held == pressed {
            return None;
        }
        *held = pressed;
        let mut event = self.last?;
        event.buttons = self.map.wire_buttons(self.held);
        event.metadata = metadata;
        self.last = Some(event);
        Some(event)
    }

    /// The pen left at its last position (the window lost it, focus loss,
    /// a disconnect); `None` when none was in range.
    pub fn leave(&mut self, metadata: LowLatencyMetadata) -> Option<PenEvent> {
        let (x, y) = self.last_position;
        self.leave_at(x, y, metadata)
    }

    /// The pen left at a normalized position; `None` when none was in
    /// range.
    pub fn leave_at(&mut self, x: f64, y: f64, metadata: LowLatencyMetadata) -> Option<PenEvent> {
        if !self.in_proximity {
            return None;
        }
        self.in_proximity = false;
        self.held = PenButtonsHeld::default();
        self.last = None;
        let event = PenEvent {
            x,
            y,
            pressure: 0.0,
            tilt_x_degrees: 0.0,
            tilt_y_degrees: 0.0,
            rotation_degrees: 0.0,
            tool: self.tool,
            in_proximity: false,
            touching: false,
            buttons: 0,
            metadata,
        };
        event.validate().ok()?;
        Some(event)
    }
}

/// Timestamps for a Deck's pen samples: nanoseconds of the Unix epoch at
/// which the operating system saw the sample (now, less how long it waited
/// to be dispatched), strictly increasing so no sample is ever stamped
/// before the one it follows.
#[derive(Debug, Clone, Copy, Default)]
pub struct PenClock {
    last_ns: u64,
}

impl PenClock {
    /// The timestamp of a sample dispatched at `now_epoch_ns` that waited
    /// `age_ns` before it.
    pub fn stamp(&mut self, now_epoch_ns: u64, age_ns: u64) -> u64 {
        let stamp = now_epoch_ns
            .saturating_sub(age_ns)
            .max(self.last_ns.saturating_add(1));
        self.last_ns = stamp;
        stamp
    }
}

/// One pen sample as `GetPointerPenInfo` (or each entry of
/// `GetPointerPenInfoHistory`, oldest first) reports it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowsInkSample {
    /// Client-area X (top-left origin), in pixels; fractional when the
    /// adapter refined it from the `HIMETRIC` location.
    pub x: f64,
    /// Client-area Y.
    pub y: f64,
    /// `POINTER_INFO::pointerFlags`.
    pub pointer_flags: u32,
    /// `POINTER_PEN_INFO::penFlags`.
    pub pen_flags: u32,
    /// `POINTER_PEN_INFO::penMask`: which of the axes below are valid.
    pub pen_mask: u32,
    /// `0..=1024`.
    pub pressure: u32,
    /// Degrees, `0..=359`.
    pub rotation: u32,
    /// Degrees, `-90..=90`.
    pub tilt_x: i32,
    /// Degrees, `-90..=90`.
    pub tilt_y: i32,
}

impl WindowsInkSample {
    /// The Windows Ink reading as a [`DeckPenSample`]: in range is
    /// `POINTER_FLAG_INRANGE`, contact `POINTER_FLAG_INCONTACT`, the eraser
    /// the pen inverted or erasing, the barrel `PEN_FLAG_BARREL` (or the
    /// second button in contact, which is how Windows reports the barrel
    /// then), and each axis only where `penMask` says it is valid.
    #[must_use]
    pub fn deck_sample(self) -> DeckPenSample {
        let has = |mask| self.pen_mask & mask != 0;
        let tilt = |mask, raw: i32| {
            has(mask).then(|| tilt_logical_to_degrees(i64::from(raw), WINDOWS_INK_TILT_RANGE, None))
        };
        DeckPenSample {
            x: self.x,
            y: self.y,
            in_range: self.pointer_flags & POINTER_FLAG_INRANGE != 0,
            tool: if self.pen_flags & (PEN_FLAG_INVERTED | PEN_FLAG_ERASER) != 0 {
                PenTool::Eraser
            } else {
                PenTool::Tip
            },
            contact: self.pointer_flags & POINTER_FLAG_INCONTACT != 0,
            pressure: has(PEN_MASK_PRESSURE)
                .then(|| normalize_logical(i64::from(self.pressure), WINDOWS_INK_PRESSURE_RANGE)),
            tilt_x_degrees: tilt(PEN_MASK_TILT_X, self.tilt_x),
            tilt_y_degrees: tilt(PEN_MASK_TILT_Y, self.tilt_y),
            rotation_degrees: has(PEN_MASK_ROTATION)
                .then(|| wrap_rotation_degrees(f64::from(self.rotation))),
            side: PenSideButtons {
                barrel: self.pen_flags & PEN_FLAG_BARREL != 0
                    || self.pointer_flags & POINTER_FLAG_SECONDBUTTON != 0,
                ..PenSideButtons::default()
            },
            driver_click: None,
        }
    }
}

/// `NSEventButtonMaskPenTip`.
pub const APPKIT_PEN_TIP: u16 = 1 << 0;
/// `NSEventButtonMaskPenLowerSide`.
pub const APPKIT_PEN_LOWER_SIDE: u16 = 1 << 1;
/// `NSEventButtonMaskPenUpperSide`.
pub const APPKIT_PEN_UPPER_SIDE: u16 = 1 << 2;

/// One `AppKit` tablet point (`NSEventTypeTabletPoint`, or a mouse event
/// carrying one), as `-[NSEvent ...]` reports it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AppKitPenPoint {
    /// `locationInWindow.x`, in points.
    pub window_x: f64,
    /// `locationInWindow.y`, in points, bottom-left origin.
    pub window_y: f64,
    /// `pressure`, `0..=1` (`AppKit` scales every tablet's range to it).
    pub pressure: f32,
    /// `tilt.x`, `-1..=1`.
    pub tilt_x: f32,
    /// `tilt.y`, `-1..=1`, positive away from the user.
    pub tilt_y: f32,
    /// `rotation`, degrees in either sign convention.
    pub rotation_degrees: f32,
    /// `buttonMask` ([`APPKIT_PEN_TIP`], [`APPKIT_PEN_LOWER_SIDE`],
    /// [`APPKIT_PEN_UPPER_SIDE`]).
    pub button_mask: u16,
    /// A right or middle click the tablet driver performed with this event
    /// (from its type: a right- or other-mouse event).
    pub driver_click: Option<(DriverClick, bool)>,
    /// Pen or eraser (`pointingDeviceType`).
    pub tool: PenTool,
}

impl AppKitPenPoint {
    /// The `AppKit` reading as a [`DeckPenSample`], in a window
    /// `window_height` points high: Y flipped to a top-left origin, tilt
    /// from `AppKit`'s unit range to degrees (`tilt.y` reversed to the W3C
    /// direction), rotation wrapped into `0..360`, contact the tip bit. A
    /// tablet point is only delivered in range, so it is proof of it.
    /// Non-finite axes are kept so [`PenEvent::validate`] rejects them.
    #[must_use]
    pub fn deck_sample(self, window_height: f64) -> DeckPenSample {
        let finite = |raw: f32, convert: fn(f64) -> f32| {
            if raw.is_finite() {
                convert(f64::from(raw))
            } else {
                raw
            }
        };
        DeckPenSample {
            x: self.window_x,
            y: window_height - self.window_y,
            in_range: true,
            tool: self.tool,
            contact: self.button_mask & APPKIT_PEN_TIP != 0,
            pressure: Some(finite(self.pressure, crate::pen_axes::clamp_pressure)),
            tilt_x_degrees: Some(finite(self.tilt_x, crate::pen_axes::tilt_unit_to_degrees)),
            tilt_y_degrees: Some(finite(self.tilt_y, crate::pen_axes::appkit_tilt_y_degrees)),
            rotation_degrees: Some(finite(self.rotation_degrees, wrap_rotation_degrees)),
            side: PenSideButtons {
                barrel: false,
                lower: self.button_mask & APPKIT_PEN_LOWER_SIDE != 0,
                upper: self.button_mask & APPKIT_PEN_UPPER_SIDE != 0,
            },
            driver_click: self.driver_click,
        }
    }
}

/// One `AppKit` proximity transition (`NSEventTypeTabletProximity`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AppKitPenProximity {
    /// `locationInWindow.x`, in points.
    pub window_x: f64,
    /// `locationInWindow.y`, in points, bottom-left origin.
    pub window_y: f64,
    /// `isEnteringProximity`.
    pub entering: bool,
    /// Pen or eraser (`pointingDeviceType`).
    pub tool: PenTool,
}

impl AppKitPenProximity {
    /// The transition as a [`DeckPenSample`] that carries no axes or
    /// buttons of its own (they arrive with tablet points).
    #[must_use]
    pub fn deck_sample(self, window_height: f64) -> DeckPenSample {
        DeckPenSample {
            x: self.window_x,
            y: window_height - self.window_y,
            in_range: self.entering,
            tool: self.tool,
            contact: false,
            pressure: None,
            tilt_x_degrees: None,
            tilt_y_degrees: None,
            rotation_degrees: None,
            side: PenSideButtons::default(),
            driver_click: None,
        }
    }
}

/// `WM_LBUTTONDOWN` and its neighbours: the mouse messages a tablet driver
/// sends for a pen button set to a mouse click.
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONDOWN: u32 = 0x0201;
#[cfg(test)]
const WM_LBUTTONUP: u32 = 0x0202;
const WM_LBUTTONDBLCLK: u32 = 0x0203;
const WM_RBUTTONDOWN: u32 = 0x0204;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_RBUTTONDBLCLK: u32 = 0x0206;
const WM_MBUTTONDOWN: u32 = 0x0207;
const WM_MBUTTONUP: u32 = 0x0208;
const WM_MBUTTONDBLCLK: u32 = 0x0209;

/// Where a mouse message goes while a pen is in range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PenMouseRoute {
    /// The tablet driver's click on a pen button: the pen's
    /// ([`DeckPen::on_driver_click`]).
    PenClick(DriverClick, bool),
    /// The mouse's, as without a pen.
    Mouse,
    /// Nothing: the pen owns the pointer.
    Drop,
}

/// Where a mouse message that arrives while `pen` is in range goes: the
/// rule every Deck follows (the session's region runtime applies the same
/// to every window, `arcen_deck_core::input::region_runtime`).
///
/// A right or middle click while the pen is in range is the tablet driver's
/// click for a pen button (a Wacom side switch set to Right Click or Middle
/// Click): it rides on the pen, so the host sees it from the pen at the pen.
/// Movement and a left press are the pen's own pointer (its tip is the left
/// button), so they are dropped. A release whose press the pen did not take
/// is the mouse's, so no button stays held on the host; so is the wheel (a
/// Wacom Pan/Scroll).
#[must_use]
pub fn route_mouse_while_pen(msg: u32, pen: &DeckPen) -> PenMouseRoute {
    let release = |click| {
        if pen.driver_held(click) {
            PenMouseRoute::PenClick(click, false)
        } else {
            PenMouseRoute::Mouse
        }
    };
    match msg {
        WM_RBUTTONDOWN | WM_RBUTTONDBLCLK => PenMouseRoute::PenClick(DriverClick::Right, true),
        WM_MBUTTONDOWN | WM_MBUTTONDBLCLK => PenMouseRoute::PenClick(DriverClick::Middle, true),
        WM_RBUTTONUP => release(DriverClick::Right),
        WM_MBUTTONUP => release(DriverClick::Middle),
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_MOUSEMOVE => PenMouseRoute::Drop,
        // A left release, the wheel, the side buttons.
        _ => PenMouseRoute::Mouse,
    }
}

/// The Deck's one-time hint when a pen tablet is attached but its pen
/// reaches the Deck as a mouse (a Wacom with "Use Windows Ink" off for the
/// Deck): Tablet support then sends no pen, and the host sees no pressure.
pub const TABLET_AS_MOUSE_HINT: &str = "Your tablet is sending mouse input, so pressure can't \
     reach the host. In Wacom Tablet Properties \u{203a} Mapping, turn on Use Windows Ink \
     for this app (or Other Programs).";

/// Whether to show [`TABLET_AS_MOUSE_HINT`]: Tablet support is chosen, the
/// computer has a pen digitizer (a HID pen or digitizer collection, or a
/// Wacom device), yet Windows lists no pen pointer device and no pen sample
/// arrived. Windows lists a pen exactly when the tablet's driver routes it
/// through Windows Ink, so a digitizer it does not list is one its driver
/// turns into a mouse.
#[must_use]
pub const fn tablet_sends_mouse(facts: TabletFacts) -> bool {
    facts.tablet_support
        && facts.digitizer_present
        && !facts.pen_pointer_listed
        && !facts.pen_observed
}

/// What [`tablet_sends_mouse`] judges.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools, reason = "four independent facts")]
pub struct TabletFacts {
    /// Tablet support is the chosen tablet mode.
    pub tablet_support: bool,
    /// A pen digitizer is attached ([`is_pen_digitizer_collection`]).
    pub digitizer_present: bool,
    /// The OS lists a pen pointer device.
    pub pen_pointer_listed: bool,
    /// A pen sample arrived this run.
    pub pen_observed: bool,
}

/// Whether a HID top-level collection is a pen digitizer: the Digitizers
/// page's digitizer or pen usage, or any collection of a Wacom device (whose
/// driver may hide the standard one behind its own).
#[must_use]
pub const fn is_pen_digitizer_collection(vendor_id: u32, usage_page: u16, usage: u16) -> bool {
    const WACOM: u32 = 0x056A;
    const DIGITIZERS_PAGE: u16 = 0x0D;
    const DIGITIZER: u16 = 0x01;
    const PEN: u16 = 0x02;
    vendor_id == WACOM || (usage_page == DIGITIZERS_PAGE && matches!(usage, DIGITIZER | PEN))
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_tablet_whose_driver_makes_it_a_mouse_gets_the_windows_ink_hint() {
        // The field case: a Wacom with Use Windows Ink off for other
        // programs; Windows lists no pen, and none arrives.
        let field = TabletFacts {
            tablet_support: true,
            digitizer_present: true,
            ..TabletFacts::default()
        };
        assert!(tablet_sends_mouse(field));
        // Windows Ink on: Windows lists the pen (or one was seen).
        for ink in [
            TabletFacts {
                pen_pointer_listed: true,
                ..field
            },
            TabletFacts {
                pen_observed: true,
                ..field
            },
            // No tablet, or the user chose another tablet mode.
            TabletFacts {
                digitizer_present: false,
                ..field
            },
            TabletFacts {
                tablet_support: false,
                ..field
            },
        ] {
            assert!(!tablet_sends_mouse(ink), "{ink:?}");
        }
        assert!(is_pen_digitizer_collection(0x056A, 0xFF0D, 0x01));
        assert!(is_pen_digitizer_collection(0x045E, 0x0D, 0x02));
        // A touch screen is a digitizer page collection, not a pen.
        assert!(!is_pen_digitizer_collection(0x045E, 0x0D, 0x04));
        assert!(!is_pen_digitizer_collection(0x046D, 0x01, 0x02));
    }
    use super::*;
    use crate::pen_buttons::{HostPenButtons, PenButtonAction};
    use arcen_protocol::messages::{PEN_BUTTON_MIDDLE_CLICK, PEN_BUTTON_RIGHT_CLICK};

    const IMAGE: ImageRect = ImageRect {
        left: 100.0,
        top: 50.0,
        width: 800.0,
        height: 400.0,
    };

    fn metadata() -> LowLatencyMetadata {
        LowLatencyMetadata {
            sequence: 1,
            timestamp_ns: 1,
            coalescable: true,
        }
    }

    fn sample(pointer_flags: u32, pressure: u32) -> WindowsInkSample {
        WindowsInkSample {
            x: 500.0,
            y: 250.0,
            pointer_flags,
            pen_flags: 0,
            pen_mask: PEN_MASK_PRESSURE | PEN_MASK_ROTATION | PEN_MASK_TILT_X | PEN_MASK_TILT_Y,
            pressure,
            rotation: 0,
            tilt_x: 0,
            tilt_y: 0,
        }
    }

    const IN_RANGE: u32 = POINTER_FLAG_INRANGE;
    const IN_CONTACT: u32 = POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT;

    #[test]
    fn the_image_rectangle_places_the_pen_as_it_places_the_mouse() {
        assert_eq!(IMAGE.normalize(100.0, 50.0), Some((0.0, 0.0)));
        assert_eq!(IMAGE.normalize(500.0, 250.0), Some((0.5, 0.5)));
        assert_eq!(IMAGE.normalize(0.0, 1000.0), Some((0.0, 1.0)));
        let empty = ImageRect {
            width: 0.0,
            ..IMAGE
        };
        assert_eq!(empty.normalize(1.0, 1.0), None);
        assert_eq!(IMAGE.normalize(f64::NAN, 1.0), None);
    }

    #[test]
    fn windows_ink_axes_reach_the_wire_normalized() {
        let mut mapper = DeckPen::new();
        let mut raw = sample(IN_CONTACT, 1024);
        raw.tilt_x = -45;
        raw.tilt_y = 90;
        raw.rotation = 359;
        let event = mapper
            .on_sample(raw.deck_sample(), IMAGE, metadata())
            .expect("placed");
        assert!((event.pressure - 1.0).abs() < f32::EPSILON);
        assert!((event.tilt_x_degrees + 45.0).abs() < 0.01);
        assert!((event.tilt_y_degrees - 90.0).abs() < 0.01);
        assert!((event.rotation_degrees - 359.0).abs() < 0.01);
        assert!(event.touching && event.in_proximity);
        assert_eq!((event.x, event.y), (0.5, 0.5));
        let half = mapper
            .on_sample(sample(IN_CONTACT, 512).deck_sample(), IMAGE, metadata())
            .expect("placed");
        assert!((half.pressure - 0.5).abs() < 0.001);
    }

    #[test]
    fn hover_is_proximity_without_contact() {
        let mut mapper = DeckPen::new();
        let event = mapper
            .on_sample(sample(IN_RANGE, 0).deck_sample(), IMAGE, metadata())
            .expect("placed");
        assert!(event.in_proximity && !event.touching);
        assert_eq!(event.tool, PenTool::Tip);
    }

    #[test]
    fn leaving_range_is_one_clean_leave() {
        let mut mapper = DeckPen::new();
        mapper.on_sample(sample(IN_CONTACT, 300).deck_sample(), IMAGE, metadata());
        let leave = mapper
            .on_sample(sample(0, 300).deck_sample(), IMAGE, metadata())
            .expect("a leave");
        assert!(!leave.in_proximity && !leave.touching);
        assert!(leave.pressure.abs() < f32::EPSILON && leave.buttons == 0);
        assert_eq!(
            mapper.on_sample(sample(0, 0).deck_sample(), IMAGE, metadata()),
            None
        );
        assert_eq!(mapper.leave_at(0.5, 0.5, metadata()), None);
    }

    #[test]
    fn the_eraser_and_the_barrel_button() {
        let mut mapper = DeckPen::new();
        let mut raw = sample(IN_RANGE, 0);
        raw.pen_flags = PEN_FLAG_INVERTED;
        let event = mapper
            .on_sample(raw.deck_sample(), IMAGE, metadata())
            .expect("placed");
        assert_eq!(event.tool, PenTool::Eraser);
        raw.pen_flags = PEN_FLAG_BARREL;
        let event = mapper
            .on_sample(raw.deck_sample(), IMAGE, metadata())
            .expect("placed");
        assert_eq!(
            (event.tool, event.buttons),
            (PenTool::Tip, PEN_BUTTON_RIGHT_CLICK)
        );
        let leave = mapper.leave_at(0.0, 0.0, metadata()).expect("leave");
        assert_eq!(leave.tool, PenTool::Tip);
    }

    /// A fake `WM_POINTER` feed as a Wacom with Windows Ink on produces it:
    /// hover, the barrel (the side switch set to Right Click) pressed while
    /// hovering, then a tap with it held (`POINTER_FLAG_SECONDBUTTON`).
    #[test]
    fn the_windows_ink_barrel_is_a_right_click_on_every_host() {
        let mut barrel = sample(IN_RANGE, 0);
        barrel.pen_flags = PEN_FLAG_BARREL;
        let mut tap = sample(IN_CONTACT | POINTER_FLAG_SECONDBUTTON, 400);
        tap.pen_flags = PEN_FLAG_BARREL;
        let feed = [sample(IN_RANGE, 0), barrel, tap, sample(IN_RANGE, 0)];
        let run = |host| {
            let mut mapper = DeckPen::new();
            mapper.set_button_map(PenButtonMap {
                host,
                ..PenButtonMap::default()
            });
            feed.iter()
                .map(|raw| {
                    mapper
                        .on_sample(raw.deck_sample(), IMAGE, metadata())
                        .expect("placed")
                        .buttons
                })
                .collect::<Vec<_>>()
        };
        let right = PEN_BUTTON_RIGHT_CLICK;
        assert_eq!(run(HostPenButtons::Actions), [0, right, right, 0]);
        // A Linux Pier from before the meaning right-clicks bit 1.
        let legacy = PEN_BUTTON_MIDDLE_CLICK;
        assert_eq!(run(HostPenButtons::LinuxLegacy), [0, legacy, legacy, 0]);
    }

    #[test]
    fn the_barrel_follows_the_setting() {
        let mut mapper = DeckPen::new();
        let mut map = PenButtonMap::default();
        map.settings.barrel = PenButtonAction::MiddleClick;
        mapper.set_button_map(map);
        let mut raw = sample(IN_RANGE, 0);
        raw.pen_flags = PEN_FLAG_BARREL;
        let event = mapper
            .on_sample(raw.deck_sample(), IMAGE, metadata())
            .expect("placed");
        assert_eq!(event.buttons, PEN_BUTTON_MIDDLE_CLICK);
        map.settings.barrel = PenButtonAction::Off;
        mapper.set_button_map(map);
        let event = mapper
            .on_sample(raw.deck_sample(), IMAGE, metadata())
            .expect("placed");
        assert_eq!(event.buttons, 0);
    }

    /// A Wacom side switch set to Middle Click (or Right Click with Windows
    /// Ink's barrel left alone) arrives as `WM_MBUTTONDOWN`/`WM_RBUTTONDOWN`
    /// while the pen hovers: it is the pen's click, at the pen.
    #[test]
    fn a_click_the_driver_performs_rides_on_the_pen() {
        let mut mapper = DeckPen::new();
        assert_eq!(
            mapper.on_driver_click(DriverClick::Middle, true, metadata()),
            None,
            "no pen in range: the click is the mouse's"
        );
        let hover = mapper
            .on_sample(sample(IN_RANGE, 0).deck_sample(), IMAGE, metadata())
            .expect("placed");
        let down = mapper
            .on_driver_click(DriverClick::Middle, true, metadata())
            .expect("pen click");
        assert_eq!(down.buttons, PEN_BUTTON_MIDDLE_CLICK);
        assert_eq!(
            (down.x, down.y, down.in_proximity),
            (hover.x, hover.y, true)
        );
        assert_eq!(
            mapper.on_driver_click(DriverClick::Middle, true, metadata()),
            None,
            "a repeated press changes nothing"
        );
        // Later samples keep it held until the driver releases it.
        let moved = mapper
            .on_sample(sample(IN_RANGE, 0).deck_sample(), IMAGE, metadata())
            .expect("placed");
        assert_eq!(moved.buttons, PEN_BUTTON_MIDDLE_CLICK);
        let right = mapper
            .on_driver_click(DriverClick::Right, true, metadata())
            .expect("pen click");
        assert_eq!(
            right.buttons,
            PEN_BUTTON_MIDDLE_CLICK | PEN_BUTTON_RIGHT_CLICK
        );
        let up = mapper
            .on_driver_click(DriverClick::Middle, false, metadata())
            .expect("pen release");
        assert_eq!(up.buttons, PEN_BUTTON_RIGHT_CLICK);
        // Leaving range releases everything, and nothing stays held after.
        let leave = mapper.leave_at(0.5, 0.5, metadata()).expect("leave");
        assert_eq!(leave.buttons, 0);
        let back = mapper
            .on_sample(sample(IN_RANGE, 0).deck_sample(), IMAGE, metadata())
            .expect("placed");
        assert_eq!(back.buttons, 0);
    }

    #[test]
    fn mouse_clicks_while_the_pen_hovers_are_the_drivers_pen_buttons() {
        let mut pen = DeckPen::new();
        pen.on_sample(sample(IN_RANGE, 0).deck_sample(), IMAGE, metadata());
        assert_eq!(
            route_mouse_while_pen(WM_RBUTTONDOWN, &pen),
            PenMouseRoute::PenClick(DriverClick::Right, true)
        );
        assert_eq!(
            route_mouse_while_pen(WM_MBUTTONDBLCLK, &pen),
            PenMouseRoute::PenClick(DriverClick::Middle, true)
        );
        // A release the pen did not press is the mouse's (pressed before the
        // pen came into range).
        assert_eq!(
            route_mouse_while_pen(WM_RBUTTONUP, &pen),
            PenMouseRoute::Mouse
        );
        pen.on_driver_click(DriverClick::Right, true, metadata());
        assert_eq!(
            route_mouse_while_pen(WM_RBUTTONUP, &pen),
            PenMouseRoute::PenClick(DriverClick::Right, false)
        );
        // A left press is the pen's own pointer, hovering or not (ED-0001):
        // only its release may reach the mouse, so nothing stays held.
        assert_eq!(
            route_mouse_while_pen(WM_LBUTTONDOWN, &pen),
            PenMouseRoute::Drop
        );
        assert_eq!(
            route_mouse_while_pen(WM_LBUTTONUP, &pen),
            PenMouseRoute::Mouse
        );
        assert_eq!(
            route_mouse_while_pen(WM_MOUSEMOVE, &pen),
            PenMouseRoute::Drop
        );
        pen.on_sample(sample(IN_CONTACT, 300).deck_sample(), IMAGE, metadata());
        assert_eq!(
            route_mouse_while_pen(WM_LBUTTONDOWN, &pen),
            PenMouseRoute::Drop
        );
        // The wheel (a Wacom Pan/Scroll) stays the mouse's.
        assert_eq!(route_mouse_while_pen(0x020A, &pen), PenMouseRoute::Mouse);
    }

    /// One tip-without-pressure rule for every Deck: a pressure the system
    /// reports is sent as it is (zero included); only a missing pressure
    /// axis in contact presses at [`CONTACT_WITHOUT_PRESSURE`] (ED-0001).
    #[test]
    fn a_reported_pressure_is_kept_and_only_a_missing_one_is_supplied() {
        let tip = AppKitPenPoint {
            window_x: 500.0,
            window_y: 250.0,
            pressure: 0.0,
            tilt_x: 0.0,
            tilt_y: 0.0,
            rotation_degrees: 0.0,
            button_mask: APPKIT_PEN_TIP,
            driver_click: None,
            tool: PenTool::Tip,
        };
        let mut pen = DeckPen::new();
        let reported = pen
            .on_sample(tip.deck_sample(500.0), IMAGE, metadata())
            .expect("placed");
        assert!(reported.touching && reported.pressure.abs() < f32::EPSILON);
        let mut missing = tip.deck_sample(500.0);
        missing.pressure = None;
        let supplied = pen.on_sample(missing, IMAGE, metadata()).expect("placed");
        assert!((supplied.pressure - CONTACT_WITHOUT_PRESSURE).abs() < f32::EPSILON);
    }

    /// `AppKit`'s reading: bottom-left origin, unit tilt (`tilt.y` reversed
    /// to the W3C direction), side switches by position, the proximity
    /// event carrying no axes; a leave with nothing in range sends nothing.
    #[test]
    fn appkit_readings_reach_the_same_pen_model() {
        let image = ImageRect {
            left: 0.0,
            top: 0.0,
            width: 1000.0,
            height: 500.0,
        };
        let proximity = |entering| AppKitPenProximity {
            window_x: 250.0,
            window_y: 375.0,
            entering,
            tool: PenTool::Eraser,
        };
        let mut pen = DeckPen::new();
        assert_eq!(
            pen.on_sample(proximity(false).deck_sample(500.0), image, metadata()),
            None
        );
        let entered = pen
            .on_sample(proximity(true).deck_sample(500.0), image, metadata())
            .expect("placed");
        assert_eq!((entered.x, entered.y), (0.25, 0.25));
        assert_eq!(entered.tool, PenTool::Eraser);
        let point = AppKitPenPoint {
            window_x: 1000.0,
            window_y: 0.0,
            pressure: 0.5,
            tilt_x: 0.5,
            tilt_y: 0.5,
            rotation_degrees: -90.0,
            button_mask: APPKIT_PEN_TIP | APPKIT_PEN_UPPER_SIDE,
            driver_click: None,
            tool: PenTool::Eraser,
        };
        let event = pen
            .on_sample(point.deck_sample(500.0), image, metadata())
            .expect("placed");
        assert_eq!((event.x, event.y), (1.0, 1.0));
        assert!((event.tilt_x_degrees - 45.0).abs() < 1e-4);
        assert!((event.tilt_y_degrees + 45.0).abs() < 1e-4);
        assert!((event.rotation_degrees - 270.0).abs() < 1e-4);
        assert!(event.touching);
        assert_eq!(event.buttons, PEN_BUTTON_MIDDLE_CLICK);
    }

    #[test]
    fn missing_axes_are_neutral_and_contact_still_presses() {
        let mut mapper = DeckPen::new();
        let mut raw = sample(IN_CONTACT, 900);
        raw.pen_mask = 0;
        raw.tilt_x = 30;
        let event = mapper
            .on_sample(raw.deck_sample(), IMAGE, metadata())
            .expect("placed");
        assert!((event.pressure - 0.5).abs() < f32::EPSILON);
        assert!(event.tilt_x_degrees.abs() < f32::EPSILON && event.touching);
        raw.pointer_flags = IN_RANGE;
        let hover = mapper
            .on_sample(raw.deck_sample(), IMAGE, metadata())
            .expect("placed");
        assert!(!hover.touching && hover.pressure.abs() < f32::EPSILON);
    }
}
