// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

#![allow(unsafe_code)]

//! macOS input injection through `CoreGraphics` events.
//!
//! This is the native adapter only. Ordering, accumulation, attribution and
//! coordinate transforms live in `arcen-input`; this module turns already
//! validated shared events into `CGEvent`s and posts them.
//!
//! The controller tracks what it has pressed. That is not bookkeeping for its
//! own sake: if a session drops while a key or button is held, the physical
//! desktop is left stuck until someone walks over to it. [`release_all`]
//! exists so disconnect, lock and teardown can always hand the machine back in
//! a clean state, and it is the input half of the readiness evidence a Pier
//! needs before it may advertise a usable session.

#[cfg(feature = "native-tablet")]
pub mod bridged_hid;
pub mod keymap;
pub mod layout;
pub mod pen;
pub mod virtual_keyboard;

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use arcen_input::host_scroll::HostScroll;
use arcen_input::{
    KeyboardEvent, PenEdge, PenTool, PenToolState, PointerButton, PointerMotion, PointerMotionMode,
    PointerScroll,
};
use arcen_protocol::messages::{
    GestureMagnifyMsg, GestureRotateMsg, GestureSmartZoomMsg, GestureSwipeMsg, PenEventMsg,
    SwipeDirectionMsg,
};
use serde::Serialize;

/// Opaque `CoreGraphics` event source.
type CGEventSourceRef = *mut c_void;
/// Opaque `CoreGraphics` event.
type CGEventRef = *mut c_void;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NativePoint {
    pub x: f64,
    pub y: f64,
}

type CGPoint = NativePoint;

// Event source states. `HIDSystemState` makes injected events observe the same
// modifier and lock state the physical keyboard does.
const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM: i32 = 1;

// Event tap locations. `HID` places events at the bottom of the stack, so the
// window server treats them as though they came from hardware.
const K_CG_HID_EVENT_TAP: u32 = 0;

// Event types.
const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;

// Mouse buttons.
const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
const K_CG_MOUSE_BUTTON_CENTER: u32 = 2;

/// The side buttons are posted as "other" buttons whose numbers macOS reads as
/// 3 (back) and 4 (forward); the wire numbers them 4 and 5.
const K_CG_MOUSE_BUTTON_BACK: u32 = 3;
const K_CG_MOUSE_BUTTON_FORWARD: u32 = 4;

// Event fields.
const K_CG_MOUSE_EVENT_BUTTON_NUMBER: u32 = 3;
/// `kCGMouseEventClickState`: which click of a sequence this is. A synthetic
/// event gets none from the system, so an application reads every press as a
/// single click unless it is set here.
const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;

/// How far, in points, a press may land from the previous one and still be
/// the next click of its sequence.
const CLICK_SLOP_POINTS: f64 = 4.0;

// Scroll units.
//
// Line, not pixel. The wire delta is a count of wheel notches — the Deck
// accumulates trackpad travel and divides by the same 120 units per notch that
// every other host in this protocol reads it as — so posting it as a pixel
// count scrolled one pixel per notch, which is indistinguishable from
// scrolling being broken and was reported as exactly that.
//
// A line is what a notch means. Applications size it themselves, the way they
// do for a real wheel, rather than this host inventing a pixels-per-notch
// figure that would be wrong in some application or other.
const K_CG_SCROLL_EVENT_UNIT_LINE: u32 = 1;
/// `kCGScrollEventUnitPixel`: continuous travel, as a trackpad produces.
const K_CG_SCROLL_EVENT_UNIT_PIXEL: u32 = 0;
/// `kCGScrollWheelEventIsContinuous`.
const K_CG_SCROLL_WHEEL_EVENT_IS_CONTINUOUS: u32 = 88;
/// `kCGScrollWheelEventScrollPhase`.
const K_CG_SCROLL_WHEEL_EVENT_SCROLL_PHASE: u32 = 99;
/// `CGScrollPhase` values.
const K_CG_SCROLL_PHASE_BEGAN: i64 = 1;
const K_CG_SCROLL_PHASE_CHANGED: i64 = 2;
const K_CG_SCROLL_PHASE_ENDED: i64 = 4;
const K_CG_SCROLL_PHASE_CANCELLED: i64 = 8;

// Modifier flags.
const K_CG_EVENT_FLAG_MASK_ALPHA_SHIFT: u64 = 0x0001_0000;
const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;
const K_CG_EVENT_FLAG_MASK_NUMERIC_PAD: u64 = 0x0020_0000;
const K_CG_EVENT_FLAG_MASK_SECONDARY_FN: u64 = 0x0080_0000;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
    fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        mouse_type: u32,
        position: CGPoint,
        button: u32,
    ) -> CGEventRef;
    /// The non-variadic form, and deliberately so.
    ///
    /// Apple declares `CGEventCreateScrollWheelEvent` as
    /// `(..., int32_t wheel1, ...)` — variadic. Declaring its second wheel as
    /// an ordinary parameter compiles and links, and is wrong on Apple
    /// silicon: variadic arguments are passed on the stack there while a
    /// fixed parameter goes in a register, so the horizontal delta arrived as
    /// whatever happened to be on the stack. Vertical scrolling looked fine,
    /// which is why it survived.
    ///
    /// `CGEventCreateScrollWheelEvent2` takes all three wheels as fixed
    /// arguments and has existed since 10.13, so there is no reason to
    /// negotiate a variadic ABI at all.
    fn CGEventCreateScrollWheelEvent2(
        source: CGEventSourceRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> CGEventRef;
    fn CGEventPost(tap: u32, event: CGEventRef);
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    #[cfg(test)]
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    #[cfg(test)]
    fn CGEventGetType(event: CGEventRef) -> u32;
    fn CGEventSetDoubleValueField(event: CGEventRef, field: u32, value: f64);
    fn CGEventSetType(event: CGEventRef, event_type: u32);
    fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGWarpMouseCursorPosition(new_position: CGPoint) -> i32;
    fn CGAssociateMouseAndMouseCursorPosition(connected: bool) -> i32;
    fn CGEventSourceKeyState(state_id: i32, key: u16) -> bool;
    fn CGEventSourceFlagsState(state_id: i32) -> u64;
    fn CGEventKeyboardSetUnicodeString(event: CGEventRef, length: usize, string: *const u16);
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

/// Whether an application holds Secure Event Input (a password field, the
/// lock screen): system-wide, read per call.
#[must_use]
pub fn secure_event_input() -> bool {
    // SAFETY: no arguments, reads system state.
    unsafe { IsSecureEventInputEnabled() != 0 }
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(reference: *const c_void);
}

/// Releases a Core Foundation object; a null reference (a create call that
/// failed) is ignored rather than handed to `CFRelease`, which aborts on it.
///
/// Exposed so the rest of this crate never declares `CFRelease` a second time.
/// Two declarations of one symbol that disagree about their signature is
/// undefined behaviour rather than an inconsistency, and the compiler only
/// warns about it.
///
/// # Safety
///
/// `reference` must be null, or an object this caller owns a retain count
/// on. The count is consumed.
pub(crate) unsafe fn release_core_foundation(reference: *const c_void) {
    if reference.is_null() {
        return;
    }
    // SAFETY: the caller guarantees an owned reference, checked non-null
    // above, which is exactly what `CFRelease` requires.
    unsafe { CFRelease(reference) }
}

/// Why input could not be injected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "detail")]
pub enum InputError {
    /// `CoreGraphics` refused to create an event source. Without Accessibility
    /// consent this is what a denied grant looks like.
    SourceUnavailable,
    /// `CoreGraphics` refused to create an event.
    EventCreationFailed(&'static str),
    /// The desktop bounds are empty, so no absolute position can be mapped.
    NoDesktopBounds,
    /// Input may only go through the virtual HID devices here, and they are
    /// not available.
    VirtualHidUnavailable,
    /// A gesture message was malformed or outside the host's supported set.
    InvalidGesture(&'static str),
    /// This gesture cannot be injected by the current adapter.
    Unsupported,
    /// A pointer button no held-button mask carries (shared
    /// `held_button_bit`); refused before anything is posted.
    UnsupportedButton(u8),
}

impl std::fmt::Display for InputError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SourceUnavailable => {
                formatter.write_str("could not create a CoreGraphics event source")
            }
            Self::EventCreationFailed(what) => {
                write!(formatter, "could not create a {what} event")
            }
            Self::NoDesktopBounds => formatter.write_str("desktop bounds are empty"),
            Self::VirtualHidUnavailable => formatter
                .write_str("input here goes only through virtual HID, which is unavailable"),
            Self::InvalidGesture(what) => write!(formatter, "invalid {what} gesture"),
            Self::Unsupported => formatter.write_str("input gesture is unsupported"),
            Self::UnsupportedButton(button) => {
                write!(formatter, "pointer button {button} is unsupported")
            }
        }
    }
}

impl std::error::Error for InputError {}

/// Counters describing what the controller has injected.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct InputStats {
    /// Key transitions posted.
    pub key_events: u64,
    /// Pointer moves posted.
    pub pointer_moves: u64,
    /// Pointer button transitions posted.
    pub pointer_buttons: u64,
    /// Scroll events posted.
    pub scroll_events: u64,
    /// Times every held key and button was released.
    pub releases: u64,
    /// Key identifiers this host has no mapping for.
    pub unmapped_keys: u64,
    /// Pen samples injected with their tablet surface intact.
    pub pen_samples: u64,
    /// Pen proximity transitions posted.
    pub pen_proximity_edges: u64,
    /// Committed-text characters typed.
    pub text_chars: u64,
    /// User activity declared before a key into this session's hidden lock
    /// screen field.
    pub lock_screen_wakes: u64,
    /// User activity declared after a submit at this session's lock screen.
    pub lock_screen_submits: u64,
}

/// What became of a key edge ([`InputController::key_event`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum KeyOutcome {
    /// Posted, or counted and dropped (unmapped).
    Applied,
    /// Nothing posted: user activity was declared to bring this session's
    /// lock screen field up, and the caller holds this key and everything
    /// after it for [`LOCK_SCREEN_WAKE_SETTLE`], then posts it with
    /// [`InputController::key_event_after_wake`].
    ///
    /// [`LOCK_SCREEN_WAKE_SETTLE`]: arcen_input::keyboard::LOCK_SCREEN_WAKE_SETTLE
    HoldForWake,
}

/// The pixel rectangle that normalized coordinates map onto.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct DesktopBounds {
    /// Left edge in global display space.
    pub origin_x: f64,
    /// Top edge in global display space.
    pub origin_y: f64,
    /// Width in pixels.
    pub width: f64,
    /// Height in pixels.
    pub height: f64,
}

impl DesktopBounds {
    /// Creates bounds from a display snapshot.
    #[must_use]
    pub const fn new(origin_x: f64, origin_y: f64, width: f64, height: f64) -> Self {
        Self {
            origin_x,
            origin_y,
            width,
            height,
        }
    }

    /// Returns whether these bounds can map a coordinate at all.
    #[must_use]
    pub fn is_usable(self) -> bool {
        self.width > 0.0 && self.height > 0.0
    }

    /// Maps a normalized coordinate onto the desktop, clamped to its edges.
    ///
    /// Clamping rather than rejecting matters: a client whose pointer leaves
    /// the shared region should stop at the edge, not jump somewhere else or
    /// drop the event.
    #[must_use]
    pub fn to_global(self, x: f64, y: f64) -> NativePoint {
        let clamped_x = x.clamp(0.0, 1.0);
        let clamped_y = y.clamp(0.0, 1.0);
        // The far edge is the last point *on* the display. `origin + width`
        // is the first point of whatever lies beyond it, which in global
        // space is the neighbouring display: dragging past the Deck window's
        // right edge put the host cursor on the monitor to the right.
        let last_x = self.origin_x + (self.width - 1.0).max(0.0);
        let last_y = self.origin_y + (self.height - 1.0).max(0.0);
        NativePoint {
            x: (self.origin_x + clamped_x * self.width).min(last_x),
            y: (self.origin_y + clamped_y * self.height).min(last_y),
        }
    }
}

/// A key event, owned by the caller (`CFRelease`), or `None` when
/// `CoreGraphics` refuses one. `CGEventCreateKeyboardEvent` gives the event
/// the string its key code types with no modifier, and `CGEventSetFlags`
/// does not change it (Shift+C carries `c`); `text`, when given, replaces
/// that string.
fn key_event(
    source: CGEventSourceRef,
    code: u16,
    pressed: bool,
    flags: u64,
    text: Option<&[u16]>,
) -> Option<CGEventRef> {
    // SAFETY: `source` is a live event source or null, which the call takes.
    let event = unsafe { CGEventCreateKeyboardEvent(source, code, pressed) };
    if event.is_null() {
        return None;
    }
    // SAFETY: `event` is a live event we own; `text` outlives the call, which
    // copies the string into the event.
    unsafe {
        CGEventSetFlags(event, flags);
        if let Some(text) = text {
            CGEventKeyboardSetUnicodeString(event, text.len(), text.as_ptr());
        }
    }
    Some(event)
}

/// A button event carrying its click count, owned by the caller
/// (`CFRelease`), or `None` when `CoreGraphics` refuses one.
fn button_event(
    source: CGEventSourceRef,
    button: u8,
    pressed: bool,
    point: CGPoint,
    clicks: u32,
) -> Option<CGEventRef> {
    let number = button_number(button);
    // SAFETY: `source` is a live event source or null, which the call takes.
    let event = unsafe {
        CGEventCreateMouseEvent(source, button_event_type(button, pressed), point, number)
    };
    if event.is_null() {
        return None;
    }
    // SAFETY: `event` is a live event we own.
    unsafe {
        if !matches!(button, 1 | 3) {
            CGEventSetIntegerValueField(event, K_CG_MOUSE_EVENT_BUTTON_NUMBER, i64::from(number));
        }
        CGEventSetIntegerValueField(event, K_CG_MOUSE_EVENT_CLICK_STATE, i64::from(clicks));
    }
    Some(event)
}

/// The user's double-click interval (`+[NSEvent doubleClickInterval]`), or
/// the shared default when `AppKit` cannot say.
fn double_click_interval() -> Duration {
    let Some(class) = objc2::runtime::AnyClass::get(c"NSEvent") else {
        return arcen_input::click_sequence::DEFAULT_CLICK_INTERVAL;
    };
    // SAFETY: `doubleClickInterval` is a class property of `NSEvent` that
    // returns an `NSTimeInterval` (a double) and has no preconditions.
    let seconds: f64 = unsafe { objc2::msg_send![class, doubleClickInterval] };
    if seconds.is_finite() && seconds > 0.0 {
        Duration::try_from_secs_f64(seconds)
            .unwrap_or(arcen_input::click_sequence::DEFAULT_CLICK_INTERVAL)
    } else {
        arcen_input::click_sequence::DEFAULT_CLICK_INTERVAL
    }
}

/// `kVK_Return` and `kVK_ANSI_KeypadEnter`: the keys that submit a password.
const KEY_CODE_RETURN: u16 = 0x24;
const KEY_CODE_KEYPAD_ENTER: u16 = 0x4C;

/// Declares user activity [`LOCK_SCREEN_SUBMIT_DELAY`] from now, off the
/// input thread: an idle macOS lock screen checks a submitted password only
/// once the power manager reports a person active (`loginwindow` waits five
/// seconds, then fails it as `INCORRECT password`: `The user did not become
/// active for authentication`, measured on macOS 26.5), and a posted
/// Return is not a person's.
///
/// [`LOCK_SCREEN_SUBMIT_DELAY`]: arcen_input::keyboard::LOCK_SCREEN_SUBMIT_DELAY
fn declare_lock_screen_activity_after_submit() {
    let spawned = std::thread::Builder::new()
        .name("arcen-lock-screen-submit".into())
        .spawn(|| {
            std::thread::sleep(arcen_input::keyboard::LOCK_SCREEN_SUBMIT_DELAY);
            if !crate::power::declare_user_activity() {
                tracing::warn!(
                    target: arcen_telemetry::names::target::HID,
                    "the power manager refused a user-activity declaration for the lock screen"
                );
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(
            target: arcen_telemetry::names::target::HID,
            %error,
            "could not declare user activity after a submit at the lock screen"
        );
    }
}

/// Translates a shared modifier mask into `CoreGraphics` event flags.
#[must_use]
pub const fn modifier_flags(modifiers: u32, caps_lock_on: Option<bool>) -> u64 {
    let mut flags = 0_u64;
    if modifiers & keymap::MOD_SHIFT != 0 {
        flags |= K_CG_EVENT_FLAG_MASK_SHIFT;
    }
    if modifiers & keymap::MOD_CTRL != 0 {
        flags |= K_CG_EVENT_FLAG_MASK_CONTROL;
    }
    if modifiers & keymap::MOD_ALT != 0 {
        flags |= K_CG_EVENT_FLAG_MASK_ALTERNATE;
    }
    if modifiers & keymap::MOD_META != 0 {
        flags |= K_CG_EVENT_FLAG_MASK_COMMAND;
    }
    if modifiers & keymap::MOD_KEYPAD != 0 {
        flags |= K_CG_EVENT_FLAG_MASK_NUMERIC_PAD;
    }
    if let Some(true) = caps_lock_on {
        flags |= K_CG_EVENT_FLAG_MASK_ALPHA_SHIFT;
    }
    flags
}

/// The modifier state a key event leaves, as a click sequence compares it
/// (`ClickSequence::modifiers`): Shift, Control, Option, Command and Caps
/// Lock, never a key's own flags such as the keypad's.
fn click_modifiers(event: &KeyboardEvent) -> u64 {
    modifier_flags(
        event.modifiers.0
            & (keymap::MOD_SHIFT | keymap::MOD_CTRL | keymap::MOD_ALT | keymap::MOD_META),
        event.caps_lock_on,
    )
}

/// The flags a Mac keyboard puts on a key's own events whatever is held:
/// Fn (`kCGEventFlagMaskSecondaryFn`) on the arrows, the navigation cluster
/// and F1-F12, and numeric pad on the arrows. The system's own shortcuts
/// are matched against them: macOS stores "Move left/right a space" and
/// Mission Control (`com.apple.symbolichotkeys`, ids 79, 81, 32, 33) as
/// Control + Fn + the arrow, so a posted ⌃→ that carries only Control is
/// an ordinary key to the frontmost application and never changes Space.
#[must_use]
pub const fn key_own_flags(code: u16) -> u64 {
    match code {
        // Left, Right, Down, Up.
        0x7B..=0x7E => K_CG_EVENT_FLAG_MASK_NUMERIC_PAD | K_CG_EVENT_FLAG_MASK_SECONDARY_FN,
        // Home, Page Up, Forward Delete, End, Page Down.
        0x73 | 0x74 | 0x75 | 0x77 | 0x79 => K_CG_EVENT_FLAG_MASK_SECONDARY_FN,
        // F1-F12.
        0x7A | 0x78 | 0x63 | 0x76 | 0x60 | 0x61 | 0x62 | 0x64 | 0x65 | 0x6D | 0x67 | 0x6F => {
            K_CG_EVENT_FLAG_MASK_SECONDARY_FN
        }
        _ => 0,
    }
}

/// The ⌃ + arrow chord a trackpad swipe becomes (Spaces and Mission
/// Control), with the arrow's own flags so it matches the system shortcut
/// as a keyboard's ⌃ + arrow does.
#[must_use]
pub const fn swipe_shortcut(direction: SwipeDirectionMsg) -> (u16, u64) {
    let key = match direction {
        SwipeDirectionMsg::Left => 0x7B,
        SwipeDirectionMsg::Right => 0x7C,
        SwipeDirectionMsg::Up => 0x7E,
        SwipeDirectionMsg::Down => 0x7D,
    };
    (key, K_CG_EVENT_FLAG_MASK_CONTROL | key_own_flags(key))
}

/// Maps a shared pointer button to a `CoreGraphics` button number.
///
/// Wire buttons 1..=3 are the physical left, middle and right. The wire's
/// back (4) and forward (5) are posted as "other" buttons numbered 3 and 4,
/// which is how macOS carries them: posting wire number 4 as `CoreGraphics` 4
/// made a back button forward. Anything above is refused before this point
/// (`held_after`), and keeps its own number if asked.
#[must_use]
pub const fn button_number(button: u8) -> u32 {
    match button {
        1 => K_CG_MOUSE_BUTTON_LEFT,
        2 => K_CG_MOUSE_BUTTON_CENTER,
        3 => K_CG_MOUSE_BUTTON_RIGHT,
        4 => K_CG_MOUSE_BUTTON_BACK,
        5 => K_CG_MOUSE_BUTTON_FORWARD,
        other => other as u32,
    }
}

/// Chooses the event type for a button transition.
#[must_use]
const fn button_event_type(button: u8, pressed: bool) -> u32 {
    match (button, pressed) {
        (1, true) => K_CG_EVENT_LEFT_MOUSE_DOWN,
        (1, false) => K_CG_EVENT_LEFT_MOUSE_UP,
        (3, true) => K_CG_EVENT_RIGHT_MOUSE_DOWN,
        (3, false) => K_CG_EVENT_RIGHT_MOUSE_UP,
        (_, true) => K_CG_EVENT_OTHER_MOUSE_DOWN,
        (_, false) => K_CG_EVENT_OTHER_MOUSE_UP,
    }
}

/// Returns the `NX_TABLET_POINTER_*` value for a shared tool.
#[must_use]
const fn pen_pointer_type(tool: PenTool) -> i64 {
    match tool {
        PenTool::Tip => pen::NX_TABLET_POINTER_PEN,
        PenTool::Eraser => pen::NX_TABLET_POINTER_ERASER,
    }
}

/// Maps a barrel button index onto a mouse button: the wire names what a
/// button does (`PenEventMsg::buttons`, `pen_button_actions`), bit 0 the
/// right click and bit 1 the middle click.
///
/// Returns `None` for indices with no agreed meaning, so an unusual pen
/// reports fewer buttons rather than inventing clicks the user did not make.
#[must_use]
const fn barrel_button(index: u8) -> Option<u8> {
    match index {
        0 => Some(3),
        1 => Some(2),
        _ => None,
    }
}

/// Applies tablet point annotations to an event.
///
/// # Safety
///
/// `event` must be a live `CGEventRef` the caller owns.
unsafe fn annotate_tablet_point(event: CGEventRef, point: pen::TabletPoint) {
    // SAFETY: delegated to this function's contract on `event`.
    unsafe {
        CGEventSetIntegerValueField(
            event,
            pen::K_CG_MOUSE_EVENT_SUBTYPE,
            pen::K_CG_MOUSE_SUBTYPE_TABLET_POINT,
        );
        CGEventSetIntegerValueField(
            event,
            pen::K_CG_TABLET_EVENT_DEVICE_ID,
            pen::ARCEN_TABLET_DEVICE_ID,
        );
        CGEventSetIntegerValueField(event, pen::K_CG_TABLET_EVENT_POINT_BUTTONS, point.buttons);
        CGEventSetDoubleValueField(event, pen::K_CG_TABLET_EVENT_POINT_PRESSURE, point.pressure);
        CGEventSetDoubleValueField(event, pen::K_CG_TABLET_EVENT_TILT_X, point.tilt_x);
        CGEventSetDoubleValueField(event, pen::K_CG_TABLET_EVENT_TILT_Y, point.tilt_y);
        CGEventSetDoubleValueField(
            event,
            pen::K_CG_TABLET_EVENT_ROTATION,
            point.rotation_degrees,
        );
        // What `-[NSEvent pressure]` reads. Left alone it is 1.0 on every
        // press and drag, which made every stroke full pressure. The window
        // server keeps 8 bits and truncates: posted as the middle of the
        // nearest step, 0.25 reads 64/255 rather than 63/255.
        CGEventSetDoubleValueField(
            event,
            pen::K_CG_MOUSE_EVENT_PRESSURE,
            arcen_input::pen_axes::appkit_mouse_pressure(point.pressure),
        );
    }
}

/// Chooses the motion event type for the currently held buttons, and the
/// `CoreGraphics` number of the button it drags ([`dragged_button`]).
///
/// macOS distinguishes a move from a drag. Posting a plain move while a button
/// is down breaks text selection and window dragging, so the held set decides.
#[must_use]
fn motion_event_type(held: u32) -> (u32, u32) {
    match dragged_button(held) {
        Some(1) => (K_CG_EVENT_LEFT_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_LEFT),
        Some(3) => (K_CG_EVENT_RIGHT_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_RIGHT),
        Some(button) => (K_CG_EVENT_OTHER_MOUSE_DRAGGED, button_number(button)),
        None => (K_CG_EVENT_MOUSE_MOVED, K_CG_MOUSE_BUTTON_LEFT),
    }
}

/// `held` once `button` is pressed or released, or the refusal of a button
/// the mask cannot carry (shared `held_button_bit`): decided before any event
/// is created, so a button above the mask never stands in for another.
fn held_after(held: u32, button: u8, pressed: bool) -> Result<u32, InputError> {
    let bit = arcen_input::held_button_bit(button).ok_or(InputError::UnsupportedButton(button))?;
    Ok(if pressed { held | bit } else { held & !bit })
}

/// The held button a drag stands for: the left, else the right, else the
/// lowest other held button. Its event type, its button number and its
/// click count all follow from it ([`motion_event`]).
fn dragged_button(held: u32) -> Option<u8> {
    if held & (1 << 1) != 0 {
        Some(1)
    } else if held & (1 << 3) != 0 {
        Some(3)
    } else if held != 0 {
        u8::try_from(held.trailing_zeros()).ok()
    } else {
        None
    }
}

/// A move, or a drag of the held button [`dragged_button`] picks, carrying
/// that button's number and its press's click count; owned by the caller
/// (`CFRelease`), or `None` when `CoreGraphics` refuses one.
fn motion_event(
    source: CGEventSourceRef,
    held: u32,
    point: CGPoint,
    clicks: &arcen_input::click_sequence::ClickSequence,
) -> Option<CGEventRef> {
    let (event_type, number) = motion_event_type(held);
    // SAFETY: `source` is a live event source or null, which the call takes.
    let event = unsafe { CGEventCreateMouseEvent(source, event_type, point, number) };
    if event.is_null() {
        return None;
    }
    if let Some(button) = dragged_button(held) {
        // SAFETY: `event` is a live event we own.
        unsafe {
            if !matches!(button, 1 | 3) {
                CGEventSetIntegerValueField(
                    event,
                    K_CG_MOUSE_EVENT_BUTTON_NUMBER,
                    i64::from(number),
                );
            }
            if let Some(count) = clicks.held_count(button) {
                CGEventSetIntegerValueField(event, K_CG_MOUSE_EVENT_CLICK_STATE, i64::from(count));
            }
        }
    }
    Some(event)
}

/// Where input is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputBackend {
    /// `CGEvent` posting for everything.
    CoreGraphics,
    /// Keys through the virtual HID keyboard owned by the injector child at
    /// this path, the pointer through `CGEvent`, which places it exactly. A
    /// keyboard that cannot start degrades to `CGEvent`.
    VirtualKeyboard(&'static str),
    /// Everything through the injector child's devices, and `CoreGraphics`
    /// event calls never made. The login window's backend: there, creating a
    /// mouse event blocked forever inside `SkyLight` and froze the session.
    VirtualHidOnly(&'static str),
}

static INPUT_BACKEND: std::sync::OnceLock<InputBackend> = std::sync::OnceLock::new();

/// Chooses the input backend for every controller this process creates.
///
/// Set once, by the process that serves the desktop, before any session.
/// Anything that never sets it — tests, probes, `serve` — posts `CGEvent`s.
pub fn set_input_backend(backend: InputBackend) {
    let _ = INPUT_BACKEND.set(backend);
}

/// Whether committed text can be typed in this process: the backend posts
/// `CGEvent`s (the login window's does not) and the process holds the
/// Accessibility grant that keyboard events need.
#[must_use]
pub fn text_injection_available() -> bool {
    !matches!(input_backend(), InputBackend::VirtualHidOnly(_))
        && crate::permissions::probe().capabilities().keyboard_input
}

/// The input backend this process chose (`CoreGraphics` unless set).
#[must_use]
pub fn input_backend() -> InputBackend {
    INPUT_BACKEND
        .get()
        .copied()
        .unwrap_or(InputBackend::CoreGraphics)
}

/// Injects keyboard and pointer input into the local desktop.
pub struct InputController {
    /// Null when the backend is [`InputBackend::VirtualHidOnly`].
    source: CGEventSourceRef,
    bounds: DesktopBounds,
    /// The virtual HID devices, when this session uses them.
    virtual_keyboard: Option<virtual_keyboard::VirtualHid>,
    /// Whether every event goes through `virtual_keyboard`.
    hid_only: bool,
    /// The whole desktop in points, which the virtual pointer's absolute
    /// coordinates span. Only read in HID-only mode.
    hid_desktop: DesktopBounds,
    held_keys: BTreeSet<u16>,
    held_buttons: u32,
    /// Which click of a sequence each posted press is (shared): `CoreGraphics`
    /// derives no count for a synthetic event.
    clicks: arcen_input::click_sequence::ClickSequence,
    /// Fractions of a notch or a pixel not yet posted.
    scroll: ScrollGather,
    last_position: CGPoint,
    pen: PenToolState,
    /// Level 3 pen button edges.
    pen_buttons: arcen_observability::usb_forward::PenButtonLog,
    stats: InputStats,
    /// What the session's layout types at each printable position (the
    /// `keymap-watch` notices), for keys posted under Secure Event Input.
    host_keys: Option<arcen_input::text::HostKeyPositions>,
    /// Which posted keys need their own characters (shared: Shift chords
    /// only, never the key after a dead key).
    posted_text: arcen_input::text::PostedKeyText,
    /// Whether the last key posted under Secure Event Input carried the
    /// layout's characters (logged on each change, never per key).
    secure_key_text: bool,
    /// When keys posted into this session's own lock screen need the user
    /// activity a person's keys would have made (shared).
    lock_screen: arcen_input::keyboard::LockScreenActivity,
}

// SAFETY: a `CGEventSource` is an immutable CF object and the controller owns
// its only reference. All mutation is behind `&mut self`.
unsafe impl Send for InputController {}

impl std::fmt::Debug for InputController {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InputController")
            .field("bounds", &self.bounds)
            .field("held_keys", &self.held_keys.len())
            .field("held_buttons", &self.held_buttons)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl InputController {
    /// Creates a controller that maps normalized coordinates onto `bounds`.
    ///
    /// # Errors
    ///
    /// Returns [`InputError::NoDesktopBounds`] for an empty desktop and
    /// [`InputError::SourceUnavailable`] when `CoreGraphics` refuses an event
    /// source, which is how a missing Accessibility grant presents.
    pub fn new(bounds: DesktopBounds) -> Result<Self, InputError> {
        if !bounds.is_usable() {
            return Err(InputError::NoDesktopBounds);
        }
        let backend = input_backend();
        let hid_only = matches!(backend, InputBackend::VirtualHidOnly(_));
        if let InputBackend::VirtualHidOnly(program) = backend {
            let devices = virtual_keyboard::VirtualHid::spawn(std::path::Path::new(program))
                .map_err(|error| {
                    tracing::warn!(
                        target: arcen_telemetry::names::target::HID,
                        %error,
                        "no virtual HID devices, and this desktop takes no other input"
                    );
                    InputError::VirtualHidUnavailable
                })?;
            tracing::info!(
                target: arcen_telemetry::names::target::HID,
                "keyboard and pointer input go through virtual HID devices"
            );
            return Ok(Self::with(
                std::ptr::null_mut(),
                bounds,
                Some(devices),
                hid_only,
            ));
        }
        // SAFETY: creating an event source has no preconditions.
        let source = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM) };
        if source.is_null() {
            return Err(InputError::SourceUnavailable);
        }
        let virtual_keyboard = match backend {
            InputBackend::CoreGraphics | InputBackend::VirtualHidOnly(_) => None,
            InputBackend::VirtualKeyboard(program) => {
                match virtual_keyboard::VirtualHid::spawn(std::path::Path::new(program)) {
                    Ok(keyboard) => {
                        tracing::info!(
                            target: arcen_telemetry::names::target::HID,
                            "keyboard input goes through a virtual HID keyboard"
                        );
                        Some(keyboard)
                    }
                    // Degraded, not refused: a session that cannot have the
                    // virtual keyboard still types through CGEvent.
                    Err(error) => {
                        tracing::warn!(
                            target: arcen_telemetry::names::target::HID,
                            %error,
                            "no virtual HID keyboard; keyboard input uses CGEvent"
                        );
                        None
                    }
                }
            }
        };
        Ok(Self::with(source, bounds, virtual_keyboard, false))
    }

    fn with(
        source: CGEventSourceRef,
        bounds: DesktopBounds,
        virtual_keyboard: Option<virtual_keyboard::VirtualHid>,
        hid_only: bool,
    ) -> Self {
        Self {
            source,
            bounds,
            virtual_keyboard,
            hid_only,
            hid_desktop: if hid_only {
                whole_desktop(bounds)
            } else {
                bounds
            },
            held_keys: BTreeSet::new(),
            held_buttons: 0,
            // The login window's virtual pointer is a HID device whose
            // clicks the system counts itself, and AppKit is not asked there.
            clicks: arcen_input::click_sequence::ClickSequence::new(
                arcen_input::click_sequence::ClickRules::new(
                    if hid_only {
                        arcen_input::click_sequence::DEFAULT_CLICK_INTERVAL
                    } else {
                        double_click_interval()
                    },
                    CLICK_SLOP_POINTS,
                ),
            ),
            scroll: ScrollGather::default(),
            last_position: NativePoint {
                x: bounds.origin_x + bounds.width / 2.0,
                y: bounds.origin_y + bounds.height / 2.0,
            },
            pen: PenToolState::default(),
            pen_buttons: arcen_observability::usb_forward::PenButtonLog::new(
                arcen_usb_bridge::forward_trace::ForwardSide::Pier,
                "cgevent",
            ),
            stats: InputStats::default(),
            host_keys: None,
            posted_text: arcen_input::text::PostedKeyText::default(),
            secure_key_text: false,
            lock_screen: arcen_input::keyboard::LockScreenActivity::default(),
        }
    }

    /// Takes the session layout's latest `host_keymap` notice: what a key
    /// posted under Secure Event Input types.
    pub fn set_host_keymap(&mut self, notice: &arcen_protocol::messages::HostKeymapMsg) {
        let positions = arcen_input::text::HostKeyPositions::from_message(notice);
        self.host_keys = positions.describes_keys().then_some(positions);
    }

    /// The characters a key posted now must carry itself: under Secure
    /// Event Input (the lock screen, a password field) the focused field
    /// reads the event's string rather than translating the key code and
    /// flags, and `CGEventCreateKeyboardEvent` computes that string from the
    /// key code alone (Shift+C carries `c`; measured). Secure Event Input is
    /// system-wide (Secure Keyboard Entry, password managers), so only what
    /// that string gets wrong is given (shared `PostedKeyText`): a Shift
    /// chord whose Shift level differs, never a key with no modifier and
    /// never the key after a dead key, which the system must compose. `None`
    /// also outside Secure Event Input, without a layout notice and with
    /// Caps Lock on (the notice describes it off): the key code alone, as
    /// before.
    fn secure_key_text(&mut self, event: &KeyboardEvent) -> Option<Vec<u16>> {
        let secure = event.pressed && self.host_keys.is_some() && secure_event_input();
        // SAFETY: a plain read of the HID system's modifier state.
        let caps_lock = secure
            && (event.caps_lock_on == Some(true)
                || unsafe { CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM) }
                    & K_CG_EVENT_FLAG_MASK_ALPHA_SHIFT
                    != 0);
        let text = self
            .posted_text
            .key(
                self.host_keys.as_ref(),
                event.key_id,
                event.modifiers.0,
                event.pressed,
                secure && !caps_lock,
            )
            .map(|text| text.encode_utf16().collect::<Vec<u16>>());
        if !event.pressed {
            return text;
        }
        if secure != self.secure_key_text {
            self.secure_key_text = secure;
            if secure {
                tracing::info!(
                    target: arcen_telemetry::names::target::HID,
                    caps_lock,
                    "Secure Event Input is held: Shift chords carry the session layout's characters"
                );
            } else {
                tracing::info!(
                    target: arcen_telemetry::names::target::HID,
                    "Secure Event Input released: Shift chords are key codes alone again"
                );
            }
        }
        text
    }

    /// The virtual devices, which must exist in HID-only mode.
    fn devices(&mut self) -> Result<&mut virtual_keyboard::VirtualHid, InputError> {
        self.virtual_keyboard
            .as_mut()
            .ok_or(InputError::VirtualHidUnavailable)
    }

    /// Records that the injector child has gone. In HID-only mode that is the
    /// end of input for this session, and the error ends it, so the next one
    /// starts a fresh child.
    fn devices_failed(&mut self, error: &virtual_keyboard::VirtualKeyboardError) -> InputError {
        tracing::warn!(
            target: arcen_telemetry::names::target::HID,
            %error,
            "virtual HID devices failed"
        );
        self.virtual_keyboard = None;
        InputError::VirtualHidUnavailable
    }

    /// Places the virtual pointer at a position normalized to the session's
    /// display, remembering where it is in global terms.
    ///
    /// The device's coordinates span the whole desktop, so the position goes
    /// through global points first. With one display the two rectangles are
    /// the same; with several, the mapping assumes macOS spreads an absolute
    /// pointer across all of them, which has not been measured.
    fn hid_move(&mut self, x: f64, y: f64) -> Result<(), InputError> {
        let point = self.bounds.to_global(x, y);
        let desktop = self.hid_desktop;
        let (x, y) = (
            (point.x - desktop.origin_x) / desktop.width,
            (point.y - desktop.origin_y) / desktop.height,
        );
        let result = self.devices()?.move_pointer(x, y);
        result.map_err(|error| self.devices_failed(&error))?;
        self.last_position = point;
        Ok(())
    }

    fn hid_button(&mut self, button: u8, pressed: bool) -> Result<(), InputError> {
        let result = self.devices()?.pointer_button(button, pressed);
        result.map_err(|error| self.devices_failed(&error))
    }

    /// Returns the injection counters.
    #[must_use]
    pub const fn stats(&self) -> InputStats {
        self.stats
    }

    /// Whether keyboard input goes through the virtual HID keyboard.
    #[must_use]
    pub const fn uses_virtual_keyboard(&self) -> bool {
        self.virtual_keyboard.is_some()
    }

    /// Returns how many keys are currently held.
    #[must_use]
    pub fn held_key_count(&self) -> usize {
        self.held_keys.len()
    }

    /// Returns whether any pointer button is currently held.
    #[must_use]
    pub const fn has_held_buttons(&self) -> bool {
        self.held_buttons != 0
    }

    /// Replaces the desktop rectangle normalized coordinates map onto.
    ///
    /// # Errors
    ///
    /// Returns [`InputError::NoDesktopBounds`] for an empty desktop.
    pub fn set_bounds(&mut self, bounds: DesktopBounds) -> Result<(), InputError> {
        if !bounds.is_usable() {
            return Err(InputError::NoDesktopBounds);
        }
        self.bounds = bounds;
        if self.hid_only {
            self.hid_desktop = whole_desktop(bounds);
        }
        Ok(())
    }

    /// Injects a key transition.
    ///
    /// # Errors
    ///
    /// Returns [`InputError::EventCreationFailed`] when `CoreGraphics` refuses
    /// the event. An unmapped key is counted and ignored rather than pressing
    /// something else.
    pub fn key_event(&mut self, event: &KeyboardEvent) -> Result<KeyOutcome, InputError> {
        self.key_event_deciding(event, true)
    }

    /// Posts a key [`Self::key_event`] held with [`KeyOutcome::HoldForWake`],
    /// once the lock screen has had [`LOCK_SCREEN_WAKE_SETTLE`]: as
    /// `key_event`, without asking whether to wake it again.
    ///
    /// # Errors
    ///
    /// As [`Self::key_event`].
    ///
    /// [`LOCK_SCREEN_WAKE_SETTLE`]: arcen_input::keyboard::LOCK_SCREEN_WAKE_SETTLE
    pub fn key_event_after_wake(&mut self, event: &KeyboardEvent) -> Result<(), InputError> {
        self.key_event_deciding(event, false).map(|_| ())
    }

    fn key_event_deciding(
        &mut self,
        event: &KeyboardEvent,
        decide: bool,
    ) -> Result<KeyOutcome, InputError> {
        // A change of modifiers ends a click sequence (shared), whichever
        // device posts the key.
        self.clicks.modifiers(click_modifiers(event));
        let Some(code) = keymap::qt_key_to_macos(event.key_id, event.modifiers.0) else {
            self.stats.unmapped_keys += 1;
            return Ok(KeyOutcome::Applied);
        };
        if let Some(keyboard) = self.virtual_keyboard.as_mut() {
            let Some(usage) = virtual_keyboard::macos_key_to_hid_usage(code) else {
                self.stats.unmapped_keys += 1;
                return Ok(KeyOutcome::Applied);
            };
            match keyboard.set(usage, event.pressed) {
                Ok(()) => {
                    self.stats.key_events += 1;
                    return Ok(KeyOutcome::Applied);
                }
                // A seventh held key. The key is refused, as an unmapped one
                // is, and the device carries on.
                Err(virtual_keyboard::VirtualKeyboardError::Rollover) => {
                    self.stats.unmapped_keys += 1;
                    return Ok(KeyOutcome::Applied);
                }
                Err(error) if self.hid_only => return Err(self.devices_failed(&error)),
                // The child went away. Everything it held was released when
                // its input closed; the rest of the session types through
                // CGEvent rather than into nothing.
                Err(error) => {
                    tracing::warn!(
                        target: arcen_telemetry::names::target::HID,
                        %error,
                        "virtual HID keyboard failed; switching to CGEvent"
                    );
                    self.virtual_keyboard = None;
                }
            }
        }
        if self.hid_only {
            return Err(InputError::VirtualHidUnavailable);
        }
        let lock_screen = if decide {
            self.lock_screen_step(code, event.pressed)
        } else {
            arcen_input::keyboard::LockScreenStep::Post
        };
        if lock_screen == arcen_input::keyboard::LockScreenStep::WakeThenHold {
            return Ok(KeyOutcome::HoldForWake);
        }
        let flags = modifier_flags(event.modifiers.0, event.caps_lock_on) | key_own_flags(code);
        let text = self.secure_key_text(event);
        self.post_key(code, event.pressed, flags, text.as_deref())?;
        if lock_screen == arcen_input::keyboard::LockScreenStep::PostThenDeclare {
            self.stats.lock_screen_submits += 1;
            declare_lock_screen_activity_after_submit();
        }
        if event.pressed {
            self.held_keys.insert(code);
        } else {
            self.held_keys.remove(&code);
        }
        self.stats.key_events += 1;
        Ok(KeyOutcome::Applied)
    }

    /// What this key edge needs at the session's own lock screen (shared
    /// `LockScreenActivity`), declaring user activity at once when it must
    /// first be woken (the caller holds the key: nothing here waits). A
    /// posted key is not a person's, and an idle lock screen neither focuses
    /// its field for it nor checks a password until it sees one active.
    fn lock_screen_step(
        &mut self,
        code: u16,
        pressed: bool,
    ) -> arcen_input::keyboard::LockScreenStep {
        use arcen_input::keyboard::{LockScreenFacts, LockScreenStep};
        let step = self.lock_screen.key(
            pressed,
            matches!(code, KEY_CODE_RETURN | KEY_CODE_KEYPAD_ENTER),
            std::time::Instant::now(),
            || LockScreenFacts {
                locked_on_console: crate::screen_lock::locked_on_console() == Some(true),
                secure_input: secure_event_input(),
            },
        );
        if step == LockScreenStep::WakeThenHold {
            self.stats.lock_screen_wakes += 1;
            if !crate::power::declare_user_activity() {
                tracing::warn!(
                    target: arcen_telemetry::names::target::HID,
                    "the power manager refused a user-activity declaration for the lock screen"
                );
            }
        }
        step
    }

    fn post_key(
        &self,
        code: u16,
        pressed: bool,
        flags: u64,
        text: Option<&[u16]>,
    ) -> Result<(), InputError> {
        let event = key_event(self.source, code, pressed, flags, text)
            .ok_or(InputError::EventCreationFailed("keyboard"))?;
        // SAFETY: `event` is a live event we own.
        unsafe {
            CGEventPost(K_CG_HID_EVENT_TAP, event);
            CFRelease(event.cast_const());
        }
        Ok(())
    }

    /// Whether committed text can be typed: it goes as `CGEvent`s, which the
    /// HID-only login window cannot create.
    #[must_use]
    pub const fn types_text(&self) -> bool {
        !self.hid_only && !self.source.is_null()
    }

    /// Types committed text (already validated as a commit) as Unicode key
    /// events: each string of at most [`MAX_UTF16_CHUNK_UNITS`] UTF-16 units
    /// rides one key press and release, posted where every key is posted.
    /// The host's layout and the keys held do not change the characters, and
    /// no key-event state (held keys) is touched. Never logs the text.
    ///
    /// Returns the characters typed.
    ///
    /// # Errors
    ///
    /// Returns [`InputError::VirtualHidUnavailable`] where only virtual HID
    /// may be used, and [`InputError::EventCreationFailed`] when
    /// `CoreGraphics` refuses an event.
    ///
    /// [`MAX_UTF16_CHUNK_UNITS`]: arcen_input::text::MAX_UTF16_CHUNK_UNITS
    pub fn text_commit(&mut self, text: &str) -> Result<usize, InputError> {
        if !self.types_text() {
            return Err(InputError::VirtualHidUnavailable);
        }
        let mut typed = 0;
        for chunk in arcen_input::text::utf16_chunks(text, arcen_input::text::MAX_UTF16_CHUNK_UNITS)
        {
            let units: Vec<u16> = chunk.encode_utf16().collect();
            self.post_unicode(&units)?;
            typed += chunk.chars().count();
        }
        self.stats.text_chars += u64::try_from(typed).unwrap_or(u64::MAX);
        Ok(typed)
    }

    fn post_unicode(&self, units: &[u16]) -> Result<(), InputError> {
        for pressed in [true, false] {
            // SAFETY: the source is live for the controller's lifetime.
            let event = unsafe { CGEventCreateKeyboardEvent(self.source, 0, pressed) };
            if event.is_null() {
                return Err(InputError::EventCreationFailed("text"));
            }
            // SAFETY: `event` is a live event we own; `units` outlives the
            // call, which copies the string into the event.
            unsafe {
                // No modifiers: a held Command or Control would turn the
                // characters into a shortcut.
                CGEventSetFlags(event, 0);
                CGEventKeyboardSetUnicodeString(event, units.len(), units.as_ptr());
                CGEventPost(K_CG_HID_EVENT_TAP, event);
                CFRelease(event.cast_const());
            }
        }
        Ok(())
    }

    /// Injects absolute pointer motion.
    ///
    /// # Errors
    ///
    /// Returns [`InputError::EventCreationFailed`] when `CoreGraphics` refuses
    /// the event.
    pub fn pointer_motion(&mut self, motion: &PointerMotion) -> Result<(), InputError> {
        if self.hid_only {
            self.hid_move(motion.x, motion.y)?;
            self.stats.pointer_moves += 1;
            return Ok(());
        }
        let point = self.bounds.to_global(motion.x, motion.y);
        self.post_native_motion(point)?;
        self.stats.pointer_moves += 1;
        Ok(())
    }

    pub fn post_native_motion(&mut self, point: NativePoint) -> Result<(), InputError> {
        // Absolute placement has to be exact. Posting a mouse event alone goes
        // through the HID system's pointer acceleration, which lands the
        // cursor near the requested point rather than on it, so the remote
        // pointer drifts away from where the client drew it. Warping sets the
        // position exactly; the event that follows is what makes applications
        // see a move or a drag.
        // SAFETY: warping takes a plain point and has no preconditions.
        unsafe {
            CGWarpMouseCursorPosition(point);
            // Warping breaks the association between the hardware mouse and
            // the cursor until it is restored.
            CGAssociateMouseAndMouseCursorPosition(true);
        }
        self.clicks.motion((point.x, point.y));
        let event = motion_event(self.source, self.held_buttons, point, &self.clicks)
            .ok_or(InputError::EventCreationFailed("pointer motion"))?;
        // SAFETY: `event` is a live event we own.
        unsafe {
            CGEventPost(K_CG_HID_EVENT_TAP, event);
            CFRelease(event.cast_const());
        }
        self.last_position = point;
        Ok(())
    }

    /// Injects a pointer button transition.
    ///
    /// # Errors
    ///
    /// Returns [`InputError::EventCreationFailed`] when `CoreGraphics` refuses
    /// the event.
    pub fn pointer_button(&mut self, button: &PointerButton) -> Result<(), InputError> {
        if self.hid_only {
            if prepends_absolute_position(button.motion_mode) {
                self.hid_move(button.position.x, button.position.y)?;
            }
            self.hid_button(button.button, button.pressed)?;
            self.stats.pointer_buttons += 1;
            return Ok(());
        }
        let current_position = current_pointer_point().unwrap_or(self.last_position);
        let point = button_position(
            button.motion_mode,
            self.bounds,
            button.position,
            current_position,
        );
        self.post_button(button.button, button.pressed, point)?;
        self.stats.pointer_buttons += 1;
        Ok(())
    }

    fn post_button(&mut self, button: u8, pressed: bool, point: CGPoint) -> Result<(), InputError> {
        let held = held_after(self.held_buttons, button, pressed)?;
        let clicks = self
            .clicks
            .transition(button, pressed, (point.x, point.y), Instant::now());
        let event = button_event(self.source, button, pressed, point, clicks)
            .ok_or(InputError::EventCreationFailed("pointer button"))?;
        // SAFETY: `event` is a live event we own.
        unsafe {
            CGEventPost(K_CG_HID_EVENT_TAP, event);
            CFRelease(event.cast_const());
        }
        self.held_buttons = held;
        self.last_position = point;
        Ok(())
    }

    /// Injects a pointer button transition at an already mapped native point.
    ///
    /// # Errors
    ///
    /// Returns [`InputError::EventCreationFailed`] when `CoreGraphics` refuses
    /// the event.
    pub fn native_pointer_button(
        &mut self,
        button: u8,
        pressed: bool,
        point: NativePoint,
    ) -> Result<(), InputError> {
        self.post_button(button, pressed, point)
    }

    /// Injects a scroll sample at an already mapped native point. `scroll`
    /// is what the shared `HostScrollTranslator` decided from the wire.
    ///
    /// # Errors
    ///
    /// Returns [`InputError::EventCreationFailed`] when `CoreGraphics` refuses
    /// the event.
    pub fn native_pointer_scroll(
        &mut self,
        point: NativePoint,
        scroll: HostScroll,
    ) -> Result<(), InputError> {
        if scroll_places_pointer(scroll) {
            self.post_native_motion(point)?;
        }
        self.inject_scroll(scroll)
    }

    /// Forgets every fraction of a notch or pixel gathered so far: the pointer
    /// is leaving for another screen, or the Deck reset its input, and travel
    /// left over from one place must never be posted at another.
    pub fn clear_scroll(&mut self) {
        self.scroll.clear();
    }

    /// What a `pixel` scroll becomes on this controller, for the hello and
    /// for the shared translator: `Native` through `CoreGraphics`, which
    /// posts logical content pixels with their phase, and `Emulated` through
    /// the virtual pointer, which has only a wheel (the login window).
    #[must_use]
    pub const fn pixel_scroll_route(&self) -> arcen_protocol::messages::GestureRouteMsg {
        pixel_scroll_route(self.hid_only)
    }

    /// Posts what the shared translator decided: whole notches for wheel
    /// travel (its fraction kept), continuous pixels with their phase for
    /// native pixels. Native pixels are never injected as wheel travel.
    fn inject_scroll(&mut self, scroll: HostScroll) -> Result<(), InputError> {
        let phase = scroll.phase();
        if self.hid_only {
            let HostScroll::Wheel {
                horizontal,
                vertical,
                ..
            } = scroll
            else {
                // Never offered: the login window's route is `Emulated`.
                tracing::warn!(
                    target: arcen_telemetry::names::target::HID,
                    "native pixel scroll refused: the virtual pointer has only a wheel"
                );
                return Ok(());
            };
            let Some((wheel, pan)) = self.scroll.detents(horizontal, vertical, phase) else {
                return Ok(());
            };
            // The wire's horizontal is positive to the right, as HID's pan.
            let result = self.devices()?.scroll(wheel, pan);
            result.map_err(|error| self.devices_failed(&error))?;
            self.stats.scroll_events += 1;
            return Ok(());
        }
        let (cg_unit, vertical, horizontal, phase) = match scroll {
            HostScroll::Wheel {
                horizontal,
                vertical,
                ..
            } => {
                let Some((vertical, horizontal)) = self.scroll.notches(horizontal, vertical, phase)
                else {
                    return Ok(());
                };
                (K_CG_SCROLL_EVENT_UNIT_LINE, vertical, horizontal, None)
            }
            HostScroll::NativePixels {
                horizontal,
                vertical,
                phase,
            } => {
                let (vertical, horizontal) = self.scroll.pixels(horizontal, vertical, phase);
                let boundary = !matches!(
                    phase,
                    arcen_input::ScrollPhase::None | arcen_input::ScrollPhase::Changed
                );
                if vertical == 0 && horizontal == 0 && !boundary {
                    return Ok(());
                }
                (
                    K_CG_SCROLL_EVENT_UNIT_PIXEL,
                    vertical,
                    horizontal,
                    Some(phase),
                )
            }
        };
        // `CoreGraphics` reads a positive horizontal delta as a scroll left;
        // the wire's is positive to the right.
        let horizontal = horizontal.saturating_neg();
        // SAFETY: the source is live for the controller's lifetime.
        let event = unsafe {
            CGEventCreateScrollWheelEvent2(self.source, cg_unit, 2, vertical, horizontal, 0)
        };
        if event.is_null() {
            return Err(InputError::EventCreationFailed("scroll"));
        }
        if let Some(phase) = phase {
            let phase = match phase {
                arcen_input::ScrollPhase::None => 0,
                arcen_input::ScrollPhase::Began => K_CG_SCROLL_PHASE_BEGAN,
                arcen_input::ScrollPhase::Changed => K_CG_SCROLL_PHASE_CHANGED,
                arcen_input::ScrollPhase::Ended => K_CG_SCROLL_PHASE_ENDED,
                arcen_input::ScrollPhase::Cancelled => K_CG_SCROLL_PHASE_CANCELLED,
            };
            // SAFETY: `event` is a live scroll event we own; these are
            // documented `CGEventField`s for scroll-wheel events.
            unsafe {
                CGEventSetIntegerValueField(event, K_CG_SCROLL_WHEEL_EVENT_IS_CONTINUOUS, 1);
                if phase != 0 {
                    CGEventSetIntegerValueField(event, K_CG_SCROLL_WHEEL_EVENT_SCROLL_PHASE, phase);
                }
            }
        }
        // SAFETY: `event` is a live event we own.
        unsafe {
            CGEventPost(K_CG_HID_EVENT_TAP, event);
            CFRelease(event.cast_const());
        }
        self.stats.scroll_events += 1;
        Ok(())
    }

    /// Injects a pen sample with its tablet surface intact.
    ///
    /// This is Basic Tablet termination: the Deck's own tablet driver has
    /// already read the pen, so this host turns a finished sample into the mouse
    /// events macOS uses to carry tablet data. Edges — proximity, tip, barrel
    /// buttons — come from the shared planner so that a tool leaving the
    /// tablet cannot strand a press, and the annotations ride on every sample
    /// so pressure and tilt stay live while drawing.
    ///
    /// # Errors
    ///
    /// Returns [`InputError::EventCreationFailed`] when `CoreGraphics` refuses
    /// an event.
    pub fn pen_event(&mut self, event: &PenEventMsg) -> Result<(), InputError> {
        self.pen_buttons.observe(
            event.buttons,
            event.touching,
            event.tool == arcen_protocol::messages::PenToolMsg::Eraser,
        );
        if self.hid_only {
            return self.hid_pen_event(event);
        }
        let point = self.bounds.to_global(event.x, event.y);
        let (edges, next) = pen::plan(self.pen, event);
        let annotations = pen::tablet_point(event);

        self.post_pen_edges(&edges, point, annotations)?;

        // A sample away from the tablet has nowhere to land: posting motion
        // for it would move the pointer to wherever the pen last hovered.
        if next.in_proximity {
            self.post_pen_motion(point, annotations)?;
        }
        self.pen = next;
        self.stats.pen_samples += 1;
        Ok(())
    }

    /// Injects a pen sample at an already mapped native point.
    ///
    /// # Errors
    ///
    /// Returns [`InputError::EventCreationFailed`] when `CoreGraphics` refuses
    /// an event.
    pub fn native_pen_event(
        &mut self,
        event: &PenEventMsg,
        point: NativePoint,
    ) -> Result<(), InputError> {
        if self.hid_only {
            return self.hid_pen_event(event);
        }
        let (edges, next) = pen::plan(self.pen, event);
        let annotations = pen::tablet_point(event);
        self.post_pen_edges(&edges, point, annotations)?;
        if next.in_proximity {
            self.post_pen_motion(point, annotations)?;
        }
        self.pen = next;
        self.stats.pen_samples += 1;
        Ok(())
    }

    /// A pen as a plain pointer: the virtual device carries position and
    /// buttons, not pressure or tilt, which is all the login window needs.
    fn hid_pen_event(&mut self, event: &PenEventMsg) -> Result<(), InputError> {
        let (edges, next) = pen::plan(self.pen, event);
        if next.in_proximity {
            self.hid_move(event.x, event.y)?;
        }
        for edge in edges {
            match edge {
                PenEdge::ToolIn(_) | PenEdge::ToolOut(_) => {}
                PenEdge::TipDown => self.hid_button(1, true)?,
                PenEdge::TipUp => self.hid_button(1, false)?,
                PenEdge::Barrel { index, pressed } => {
                    if let Some(button) = barrel_button(index) {
                        self.hid_button(button, pressed)?;
                    }
                }
            }
        }
        self.pen = next;
        self.stats.pen_samples += 1;
        Ok(())
    }

    /// Scrolls through the virtual pointer's wheel, in whole detents.
    fn hid_scroll(&mut self, scroll: &PointerScroll, host: HostScroll) -> Result<(), InputError> {
        if prepends_absolute_position(scroll.motion_mode) && scroll_places_pointer(host) {
            self.hid_move(scroll.position.x, scroll.position.y)?;
        }
        self.inject_scroll(host)
    }

    /// Posts one planned set of pen edges.
    fn post_pen_edges(
        &mut self,
        edges: &[PenEdge],
        point: CGPoint,
        annotations: pen::TabletPoint,
    ) -> Result<(), InputError> {
        for edge in edges {
            match *edge {
                PenEdge::ToolIn(tool) => {
                    for carrier in pen::proximity_carriers(true) {
                        self.post_pen_proximity(point, pen_pointer_type(tool), true, *carrier)?;
                    }
                }
                PenEdge::ToolOut(tool) => {
                    for carrier in pen::proximity_carriers(false) {
                        self.post_pen_proximity(point, pen_pointer_type(tool), false, *carrier)?;
                    }
                }
                PenEdge::TipDown => self.post_pen_button(1, true, point, annotations)?,
                PenEdge::TipUp => self.post_pen_button(1, false, point, annotations)?,
                PenEdge::Barrel { index, pressed } => {
                    // Bit 0 is the right click and bit 1 the middle click
                    // (the wire's meaning). Further buttons have no agreed
                    // meaning, so they are dropped rather than assigned an
                    // invented one.
                    if let Some(button) = barrel_button(index) {
                        self.post_pen_button(button, pressed, point, annotations)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Takes the pen off the tablet, releasing whatever it was holding.
    ///
    /// Planned through the shared planner rather than written out here: asking
    /// it for a sample out of proximity produces the releases and the
    /// `ToolOut` in the order a physical tablet reports them, which is the
    /// same code path a real lift uses.
    ///
    /// Without this, an abrupt disconnect left the tool logically in
    /// proximity. The ordinary button releases that `release_all` does post
    /// carry no tablet annotations, so an application that had seen a pen
    /// enter never saw it leave and went on believing the tablet was live.
    fn release_pen(&mut self) -> Result<(), InputError> {
        if !self.pen.in_proximity {
            return Ok(());
        }
        let (edges, next) = arcen_input::plan_pen_edges(self.pen, self.pen.tool, false, false, 0);
        let point = self.last_position;
        let annotations = pen::tablet_point_away(pen_pointer_type(self.pen.tool));
        self.post_pen_edges(&edges, point, annotations)?;
        self.pen = next;
        Ok(())
    }

    fn post_pen_motion(
        &mut self,
        point: CGPoint,
        annotations: pen::TabletPoint,
    ) -> Result<(), InputError> {
        // Absolute placement, for the same reason as the pointer: without the
        // warp the HID system's acceleration lands the tip near the requested
        // point rather than on it, and a drawing application records the drift.
        // SAFETY: warping takes a plain point and has no preconditions.
        unsafe {
            CGWarpMouseCursorPosition(point);
            CGAssociateMouseAndMouseCursorPosition(true);
        }
        self.clicks.motion((point.x, point.y));
        let event = motion_event(self.source, self.held_buttons, point, &self.clicks)
            .ok_or(InputError::EventCreationFailed("pen motion"))?;
        // SAFETY: `event` is a live event we own and release below.
        unsafe {
            annotate_tablet_point(event, annotations);
            CGEventPost(K_CG_HID_EVENT_TAP, event);
            CFRelease(event.cast_const());
        }
        self.last_position = point;
        Ok(())
    }

    fn post_pen_button(
        &mut self,
        button: u8,
        pressed: bool,
        point: CGPoint,
        annotations: pen::TabletPoint,
    ) -> Result<(), InputError> {
        let held = held_after(self.held_buttons, button, pressed)?;
        let clicks = self
            .clicks
            .transition(button, pressed, (point.x, point.y), Instant::now());
        let event = button_event(self.source, button, pressed, point, clicks)
            .ok_or(InputError::EventCreationFailed("pen button"))?;
        // SAFETY: `event` is a live event we own and release below.
        unsafe {
            annotate_tablet_point(event, annotations);
            CGEventPost(K_CG_HID_EVENT_TAP, event);
            CFRelease(event.cast_const());
        }
        self.held_buttons = held;
        self.last_position = point;
        Ok(())
    }

    fn post_pen_proximity(
        &mut self,
        point: CGPoint,
        pointer_type: i64,
        entering: bool,
        carrier: pen::ProximityCarrier,
    ) -> Result<(), InputError> {
        self.clicks.motion((point.x, point.y));
        // SAFETY: the source is live for the controller's lifetime.
        let event = unsafe {
            CGEventCreateMouseEvent(
                self.source,
                K_CG_EVENT_MOUSE_MOVED,
                point,
                K_CG_MOUSE_BUTTON_LEFT,
            )
        };
        if event.is_null() {
            return Err(InputError::EventCreationFailed("pen proximity"));
        }
        // SAFETY: `event` is a live event we own and release below.
        unsafe {
            // A proximity edge is its own event type. Posted as a mouse move
            // with the proximity subtype, AppKit delivered it as a plain move
            // and `tabletProximity:` never ran. The mouse move is posted as
            // well when the pen leaves (`pen::proximity_carriers`).
            if carrier == pen::ProximityCarrier::TabletProximity {
                CGEventSetType(event, pen::K_CG_EVENT_TABLET_PROXIMITY);
            }
            CGEventSetIntegerValueField(
                event,
                pen::K_CG_MOUSE_EVENT_SUBTYPE,
                pen::K_CG_MOUSE_SUBTYPE_TABLET_PROXIMITY,
            );
            CGEventSetIntegerValueField(
                event,
                pen::K_CG_TABLET_PROXIMITY_EVENT_VENDOR_ID,
                pen::ARCEN_TABLET_VENDOR_ID,
            );
            CGEventSetIntegerValueField(
                event,
                pen::K_CG_TABLET_PROXIMITY_EVENT_DEVICE_ID,
                pen::ARCEN_TABLET_DEVICE_ID,
            );
            CGEventSetIntegerValueField(
                event,
                pen::K_CG_TABLET_PROXIMITY_EVENT_SYSTEM_TABLET_ID,
                pen::ARCEN_TABLET_DEVICE_ID,
            );
            CGEventSetIntegerValueField(
                event,
                pen::K_CG_TABLET_PROXIMITY_EVENT_TABLET_ID,
                pen::ARCEN_TABLET_DEVICE_ID,
            );
            CGEventSetIntegerValueField(
                event,
                pen::K_CG_TABLET_PROXIMITY_EVENT_POINTER_ID,
                pen::ARCEN_TABLET_DEVICE_ID,
            );
            // Without it a toolkit that sizes its tablet support from
            // `-[NSEvent capabilityMask]` sees a pen with no pressure or tilt.
            CGEventSetIntegerValueField(
                event,
                pen::K_CG_TABLET_PROXIMITY_EVENT_CAPABILITY_MASK,
                pen::TABLET_CAPABILITIES,
            );
            CGEventSetIntegerValueField(
                event,
                pen::K_CG_TABLET_PROXIMITY_EVENT_POINTER_TYPE,
                pointer_type,
            );
            CGEventSetIntegerValueField(
                event,
                pen::K_CG_TABLET_PROXIMITY_EVENT_ENTER_PROXIMITY,
                i64::from(entering),
            );
            CGEventPost(K_CG_HID_EVENT_TAP, event);
            CFRelease(event.cast_const());
        }
        // One edge, however many events carry it.
        if carrier == pen::ProximityCarrier::TabletProximity {
            self.stats.pen_proximity_edges += 1;
        }
        Ok(())
    }

    /// Injects a scroll event.
    ///
    /// # Errors
    ///
    /// Returns [`InputError::EventCreationFailed`] when `CoreGraphics` refuses
    /// the event.
    pub fn pointer_scroll(
        &mut self,
        scroll: &PointerScroll,
        host: HostScroll,
    ) -> Result<(), InputError> {
        if self.hid_only {
            return self.hid_scroll(scroll, host);
        }
        if scroll_places_pointer(host) {
            if let Some(point) = scroll_position(scroll.motion_mode, self.bounds, scroll.position) {
                self.post_native_motion(point)?;
            }
        }
        self.inject_scroll(host)
    }

    /// Best-available gesture injection for macOS today.
    ///
    /// The reference stack uses CGEvent for pointer/scroll and reserves
    /// IOHIDUserDevice for HID devices. AppKit exposes no public CGEvent
    /// constructor for pinch/rotate/swipe, so magnify/smart-zoom degrade to
    /// the conventional Control-scroll zoom gesture and swipe degrades to the
    /// platform shortcut most apps/Spaces already consume.
    ///
    /// Whether a zoom scroll was posted: `Ok(false)` for a gesture this host
    /// declines, which the session counts as unsupported, not applied.
    pub fn gesture_magnify(&mut self, message: &GestureMagnifyMsg) -> Result<bool, InputError> {
        message
            .validate()
            .map_err(|_| InputError::InvalidGesture("magnify"))?;
        self.post_control_scroll((message.scale_delta * 240.0).round() as i32)
    }

    /// Rotation has no public CGEvent equivalent, and a remote session must
    /// not end because a Deck sent a gesture this host can only decline: it
    /// is `Ok(false)`, declined, never applied.
    pub fn gesture_rotate(&mut self, message: &GestureRotateMsg) -> Result<bool, InputError> {
        message
            .validate()
            .map_err(|_| InputError::InvalidGesture("rotate"))?;
        tracing::debug!(
            target: arcen_telemetry::names::target::HID,
            degrees = message.degrees_delta,
            "rotate gesture declined: no public macOS injection"
        );
        Ok(false)
    }

    pub fn gesture_smart_zoom(
        &mut self,
        message: &GestureSmartZoomMsg,
    ) -> Result<bool, InputError> {
        message
            .validate()
            .map_err(|_| InputError::InvalidGesture("smart_zoom"))?;
        self.post_control_scroll(120)
    }

    pub fn gesture_swipe(&mut self, message: &GestureSwipeMsg) -> Result<bool, InputError> {
        message
            .validate()
            .map_err(|_| InputError::InvalidGesture("swipe"))?;
        let (key, flags) = swipe_shortcut(message.direction);
        self.post_shortcut(key, flags)
    }

    /// Whether a zoom scroll was posted: nothing is for a zero step, and
    /// the login window creates no `CGEvent` at all (it froze the session):
    /// its offer refuses every gesture, and one that comes anyway is
    /// declined here.
    fn post_control_scroll(&mut self, vertical: i32) -> Result<bool, InputError> {
        if vertical == 0 || self.hid_only {
            return Ok(false);
        }
        let event = unsafe {
            CGEventCreateScrollWheelEvent2(
                self.source,
                K_CG_SCROLL_EVENT_UNIT_LINE,
                1,
                vertical,
                0,
                0,
            )
        };
        if event.is_null() {
            return Err(InputError::EventCreationFailed("gesture_zoom_scroll"));
        }
        unsafe {
            CGEventSetFlags(event, K_CG_EVENT_FLAG_MASK_CONTROL);
            CGEventPost(K_CG_HID_EVENT_TAP, event);
            CFRelease(event.cast_const());
        }
        self.stats.scroll_events += 1;
        Ok(true)
    }

    /// Whether a shortcut was posted: the login window creates no `CGEvent`.
    fn post_shortcut(&mut self, key: u16, flags: u64) -> Result<bool, InputError> {
        if self.hid_only {
            return Ok(false);
        }
        for pressed in [true, false] {
            let event = unsafe { CGEventCreateKeyboardEvent(self.source, key, pressed) };
            if event.is_null() {
                return Err(InputError::EventCreationFailed("gesture_shortcut"));
            }
            unsafe {
                CGEventSetFlags(event, flags);
                CGEventPost(K_CG_HID_EVENT_TAP, event);
                CFRelease(event.cast_const());
            }
        }
        Ok(true)
    }

    /// Releases every key and pointer button this controller is holding.
    ///
    /// This is what keeps a dropped session from leaving the physical desktop
    /// with a modifier or mouse button stuck down. It is safe to call more than
    /// once and reports the first failure while still attempting the rest, so
    /// one refused event cannot strand the others.
    ///
    /// # Errors
    ///
    /// Returns the first [`InputError`] encountered, after attempting every
    /// release.
    pub fn release_all(&mut self) -> Result<(), InputError> {
        let mut first_error = None;
        // Travel gathered for a gesture the Deck has stopped sending belongs
        // to no one.
        self.scroll.clear();

        if let Some(keyboard) = self.virtual_keyboard.as_mut() {
            if keyboard.release_all().is_err() {
                self.virtual_keyboard = None;
            }
        }
        if self.hid_only {
            // The child releases everything itself when its input closes, so
            // a failure here has already been made good.
            self.held_buttons = 0;
            self.pen = PenToolState::default();
            self.stats.releases += 1;
            return Ok(());
        }

        // The pen first. Its tip and barrel are held buttons too, and a pen
        // release posts them as tablet events — tip or barrel up, then the
        // tool leaving proximity, in the order an application expects. Plain
        // mouse-ups for those bits first sent every one twice: once without
        // the tablet subtype while the tool was still in proximity, then again
        // unmatched. `release_pen` clears the bits it releases, so the loop
        // below only sees buttons the pen did not own.
        if let Err(error) = self.release_pen() {
            first_error.get_or_insert(error);
        }

        let buttons: Vec<u8> = (0..32)
            .filter(|bit| self.held_buttons & (1 << bit) != 0)
            .filter_map(|bit| u8::try_from(bit).ok())
            .collect();
        let point = self.last_position;
        for button in buttons {
            if let Err(error) = self.post_button(button, false, point) {
                first_error.get_or_insert(error);
            }
        }
        self.held_buttons = 0;

        let keys: Vec<u16> = self.held_keys.iter().copied().collect();
        for code in keys {
            if let Err(error) = self.post_key(code, false, key_own_flags(code), None) {
                first_error.get_or_insert(error);
            }
        }
        self.held_keys.clear();

        // Modifiers are released unconditionally. A modifier can be latched by
        // a key press this controller never saw the release for, and a stuck
        // Command key makes the machine unusable for whoever is sitting at it.
        for code in keymap::MODIFIER_CODES {
            if let Err(error) = self.post_key(code, false, 0, None) {
                first_error.get_or_insert(error);
            }
        }
        self.clicks.modifiers(0);

        self.stats.releases += 1;
        first_error.map_or(Ok(()), Err)
    }
}

/// The rectangle spanning every active display, or `fallback` when the
/// displays cannot be read.
fn whole_desktop(fallback: DesktopBounds) -> DesktopBounds {
    crate::displays::desktop_point_bounds()
        .map(|(x, y, width, height)| DesktopBounds::new(x, y, width, height))
        .filter(|desktop| desktop.is_usable())
        .unwrap_or(fallback)
}

/// Reads the current pointer position in global display coordinates.
///
/// Returns `None` when `CoreGraphics` will not report a location.
#[must_use]
pub fn current_pointer_position() -> Option<(f64, f64)> {
    current_pointer_point().map(|point| (point.x, point.y))
}

/// Puts the pointer at a global position without posting an event.
///
/// For probes that need the pointer on a particular display first: macOS maps
/// an absolute digitizer onto whichever display the pointer is on.
pub fn warp_pointer(position: (f64, f64)) {
    // SAFETY: warping takes a plain point and has no preconditions.
    unsafe {
        CGWarpMouseCursorPosition(NativePoint {
            x: position.0,
            y: position.1,
        });
        CGAssociateMouseAndMouseCursorPosition(true);
    }
}

/// Posts one pointer move to where the pointer already is, as this process
/// (`probe-desk-privacy` checks the window server attributes it here).
pub(crate) fn post_pointer_nudge() -> bool {
    let Some(point) = current_pointer_point() else {
        return false;
    };
    // SAFETY: creating an event source has no preconditions.
    let source = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM) };
    if source.is_null() {
        return false;
    }
    // SAFETY: a live source; the event and the source are released once.
    unsafe {
        let event = CGEventCreateMouseEvent(source, K_CG_EVENT_MOUSE_MOVED, point, 0);
        let posted = !event.is_null();
        if posted {
            CGEventPost(K_CG_HID_EVENT_TAP, event);
            CFRelease(event.cast_const());
        }
        CFRelease(source.cast_const());
        posted
    }
}

fn current_pointer_point() -> Option<CGPoint> {
    // SAFETY: a null source is the documented way to snapshot current state.
    let event = unsafe { CGEventCreate(std::ptr::null_mut()) };
    if event.is_null() {
        return None;
    }
    // SAFETY: `event` is a live event we own.
    let point = unsafe {
        let point = CGEventGetLocation(event);
        CFRelease(event.cast_const());
        point
    };
    Some(point)
}

/// What an input probe observed.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InputProbeReport {
    /// Whether an event source could be created at all.
    pub source_available: bool,
    /// Pointer position before the probe moved anything.
    pub original_position: Option<(f64, f64)>,
    /// Position the probe asked for.
    pub requested_position: Option<(f64, f64)>,
    /// Position observed after the move.
    pub observed_position: Option<(f64, f64)>,
    /// Whether the observed position matched the request within a pixel.
    pub motion_took_effect: bool,
    /// Whether the original position was restored afterwards.
    pub restored: bool,
    /// Whether this run proves usable input injection.
    pub usable: bool,
    /// Why the run is not usable, when it is not.
    pub refusal: Option<String>,
}

/// Proves pointer injection reaches the window server.
///
/// This deliberately moves only the pointer and puts it back. It never
/// synthesises key presses, because a probe that types into whatever window
/// happens to be focused is not something anyone should run on a live desktop.
///
/// # Errors
///
/// Returns [`InputError`] when no event source or desktop rectangle is
/// available.
/// Moves the pointer as a real mouse would, for diagnostics only.
///
/// Warps *and* posts the move event, which is what the session path does. The
/// distinction is not academic: a warp alone moves the pointer without telling
/// anybody, so no application processes a mouse-moved event, so no application
/// calls `NSCursor::set`, so the cursor shape never changes. A probe built on
/// warping alone concludes the shape cannot be read, and would be measuring
/// its own omission.
pub fn move_pointer_for_probe(position: (f64, f64)) {
    let point = NativePoint {
        x: position.0,
        y: position.1,
    };
    // SAFETY: warping takes a plain point and has no preconditions.
    unsafe {
        CGWarpMouseCursorPosition(point);
        CGAssociateMouseAndMouseCursorPosition(true);
    }
    // SAFETY: a null event source is valid and means "no specific source".
    let event = unsafe {
        CGEventCreateMouseEvent(
            std::ptr::null_mut(),
            K_CG_EVENT_MOUSE_MOVED,
            point,
            K_CG_MOUSE_BUTTON_LEFT,
        )
    };
    if event.is_null() {
        return;
    }
    // SAFETY: `event` is non-null and owned here; posting then releasing it is
    // the documented lifecycle.
    unsafe {
        CGEventPost(K_CG_HID_EVENT_TAP, event);
        release_core_foundation(event.cast_const().cast());
    }
}

/// Places the pointer at known points and reads back where it landed.
///
/// Proves that this host can move the pointer at all, and that it lands where
/// it was asked to rather than near it, which is the difference between a
/// remote pointer that tracks the hand and one that drifts.
///
/// Restores the pointer to where it started, because a probe that leaves the
/// pointer somewhere else is a probe somebody has to clean up after.
///
/// # Errors
///
/// Returns [`InputError`] when the event source cannot be created or
/// `CoreGraphics` refuses an event.
pub fn probe(bounds: DesktopBounds) -> Result<InputProbeReport, InputError> {
    let original = current_pointer_position();
    let mut controller = match InputController::new(bounds) {
        Ok(controller) => controller,
        Err(InputError::SourceUnavailable) => {
            return Ok(InputProbeReport {
                source_available: false,
                original_position: original,
                requested_position: None,
                observed_position: None,
                motion_took_effect: false,
                restored: false,
                usable: false,
                refusal: Some(
                    "CoreGraphics refused an event source; Accessibility consent is missing"
                        .to_owned(),
                ),
            });
        }
        Err(error) => return Err(error),
    };

    // A point a quarter into the desktop: safely inside any real display and
    // far enough from the edges that clamping cannot mask a failed move.
    let target = bounds.to_global(0.25, 0.25);
    let motion = PointerMotion {
        x: 0.25,
        y: 0.25,
        server_x: None,
        server_y: None,
        metadata: arcen_input::LowLatencyMetadata::default(),
    };
    controller.pointer_motion(&motion)?;
    // `CGEventPost` is asynchronous: the window server applies the move on its
    // own turn, so read back with a bounded poll rather than once immediately.
    let observed = settled_position(target);
    let took_effect =
        observed.is_some_and(|(x, y)| (x - target.x).abs() <= 1.0 && (y - target.y).abs() <= 1.0);

    let mut restored = false;
    if let Some((x, y)) = original {
        if bounds.is_usable() {
            let back = PointerMotion {
                x: ((x - bounds.origin_x) / bounds.width).clamp(0.0, 1.0),
                y: ((y - bounds.origin_y) / bounds.height).clamp(0.0, 1.0),
                server_x: None,
                server_y: None,
                metadata: arcen_input::LowLatencyMetadata::default(),
            };
            restored = controller.pointer_motion(&back).is_ok();
        }
    }

    let refusal = if took_effect {
        None
    } else {
        Some("pointer did not move to the requested position".to_owned())
    };
    Ok(InputProbeReport {
        source_available: true,
        original_position: original,
        requested_position: Some((target.x, target.y)),
        observed_position: observed,
        motion_took_effect: took_effect,
        restored,
        usable: refusal.is_none(),
        refusal,
    })
}

/// Reports whether the system currently sees `key` as held down.
///
/// This reads the HID system's own key state, which is what makes a delivery
/// test possible without a focused window to type into.
#[must_use]
pub fn key_is_down(virtual_key: u16) -> bool {
    // SAFETY: a nullary system query over a plain key code.
    unsafe { CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM, virtual_key) }
}

/// What a keyboard probe observed.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyboardProbeReport {
    /// Whether an event source could be created.
    pub source_available: bool,
    /// The virtual key code used for the test.
    pub probe_key: u16,
    /// Whether the key was already held before the probe ran.
    pub key_down_before: bool,
    /// Whether the system saw the key go down after injection.
    pub press_observed: bool,
    /// Whether the system reports the key up after the release.
    ///
    /// Only meaningful when `press_observed` is true: if the press never
    /// landed, the key was already up and this is trivially true.
    pub release_observed: bool,
    /// Whether this run proves keyboard injection is delivered.
    pub usable: bool,
    /// Why the run is not usable, when it is not.
    pub refusal: Option<String>,
}

/// Proves synthetic key events are delivered to the system.
///
/// F13 is used deliberately. It has no default action on a Mac and produces no
/// text, so the probe cannot type into whatever window happens to be focused
/// or trigger a system shortcut. Delivery is confirmed by reading the HID
/// system's key state rather than by looking for characters somewhere.
///
/// The key is released even when the check fails, because leaving a key down
/// is exactly the condition [`InputController::release_all`] exists to prevent.
///
/// # Errors
///
/// Returns [`InputError`] when `CoreGraphics` refuses to create the events.
pub fn probe_keyboard() -> Result<KeyboardProbeReport, InputError> {
    /// F13: present on the layout, no default action, emits no text.
    const PROBE_KEY: u16 = 0x69;

    // SAFETY: creating an event source has no preconditions.
    let source = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM) };
    if source.is_null() {
        return Ok(KeyboardProbeReport {
            source_available: false,
            probe_key: PROBE_KEY,
            key_down_before: false,
            press_observed: false,
            release_observed: false,
            usable: false,
            refusal: Some(
                "CoreGraphics refused an event source; Accessibility consent is missing".to_owned(),
            ),
        });
    }

    let key_down_before = key_is_down(PROBE_KEY);
    let post = |pressed: bool| -> Result<(), InputError> {
        // SAFETY: the source is live for this function's scope.
        let event = unsafe { CGEventCreateKeyboardEvent(source, PROBE_KEY, pressed) };
        if event.is_null() {
            return Err(InputError::EventCreationFailed("keyboard"));
        }
        // SAFETY: `event` is a live event we own.
        unsafe {
            CGEventSetFlags(event, 0);
            CGEventPost(K_CG_HID_EVENT_TAP, event);
            CFRelease(event.cast_const());
        }
        Ok(())
    };

    let press_result = post(true);
    let press_observed = press_result.is_ok() && settled_key_state(PROBE_KEY, true);

    // Always attempt the release, even if the press failed or was not seen.
    let release_result = post(false);
    let release_observed = release_result.is_ok() && settled_key_state(PROBE_KEY, false);

    // SAFETY: we own the only reference to the source.
    unsafe { CFRelease(source.cast_const()) };

    press_result?;
    release_result?;

    let refusal = if key_down_before {
        Some(
            "the probe key was already held before the test, so the result is meaningless"
                .to_owned(),
        )
    } else if !press_observed {
        Some("the system did not observe the injected key press".to_owned())
    } else if !release_observed {
        Some("the injected key was not released".to_owned())
    } else {
        None
    };

    Ok(KeyboardProbeReport {
        source_available: true,
        probe_key: PROBE_KEY,
        key_down_before,
        press_observed,
        release_observed,
        usable: refusal.is_none(),
        refusal,
    })
}

/// Polls the system key state until it reaches `expected` or the budget ends.
fn settled_key_state(virtual_key: u16, expected: bool) -> bool {
    for _ in 0..50 {
        if key_is_down(virtual_key) == expected {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    false
}

/// Polls the pointer position until it reaches `target` or the budget expires.
///
/// Returns the last observed position either way, so a failure reports where
/// the pointer actually ended up rather than nothing at all.
fn settled_position(target: CGPoint) -> Option<(f64, f64)> {
    let mut last = current_pointer_position();
    for _ in 0..50 {
        if let Some((x, y)) = last {
            if (x - target.x).abs() <= 1.0 && (y - target.y).abs() <= 1.0 {
                return last;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        last = current_pointer_position();
    }
    last
}

const fn prepends_absolute_position(mode: PointerMotionMode) -> bool {
    matches!(mode, PointerMotionMode::Absolute)
}

/// Whether a scroll puts the pointer at its position first. A gesture's
/// begin, end or cancel carries no travel: it is posted where the pointer
/// already is, so a boundary never moves the cursor, and the native phase
/// end still goes out (it is what lets the application start its momentum).
#[must_use]
const fn scroll_places_pointer(scroll: HostScroll) -> bool {
    !scroll.is_still()
}

/// What a `pixel` scroll becomes on this host (the hello's `pixel_scroll`):
/// `CoreGraphics` posts logical content pixels with their phase (`Native`),
/// while the login window's virtual pointer has only a wheel, so there a
/// pixel is an explicit wheel fallback (`Emulated`) under the OS's own
/// wheel policy.
#[must_use]
pub const fn pixel_scroll_route(hid_only: bool) -> arcen_protocol::messages::GestureRouteMsg {
    if hid_only {
        arcen_protocol::messages::GestureRouteMsg::Emulated
    } else {
        arcen_protocol::messages::GestureRouteMsg::Native
    }
}

/// The part of a scroll the injector keeps between events: what the shared
/// `HostScrollTranslator` decided is exact travel in 120ths of a notch or of
/// a pixel, and these are the fractions an OS call cannot take yet.
#[derive(Debug, Clone, Copy, Default)]
struct ScrollGather {
    /// Notch travel (120ths) not yet whole.
    wheel: arcen_input::deck_wheel::WheelAccumulator,
    /// Native pixel travel (120 units a pixel) not yet whole, horizontal then
    /// vertical.
    pixel_units: [i64; 2],
}

impl ScrollGather {
    fn clear(&mut self) {
        *self = Self::default();
    }

    /// Whole notches `(vertical, horizontal)` from wheel travel in 120ths,
    /// positive up and right; the rest waits for the next sample.
    fn notches(
        &mut self,
        horizontal: i64,
        vertical: i64,
        phase: arcen_input::ScrollPhase,
    ) -> Option<(i32, i32)> {
        self.pixel_units = [0; 2];
        if phase == arcen_input::ScrollPhase::Began {
            self.wheel.clear();
        }
        #[allow(clippy::cast_precision_loss, reason = "bounded by i32 at the wire")]
        let whole = self
            .wheel
            .travel_xy(horizontal as f64, vertical as f64)
            .and_then(|scroll| scroll.whole_lines());
        if matches!(
            phase,
            arcen_input::ScrollPhase::Ended | arcen_input::ScrollPhase::Cancelled
        ) {
            self.wheel.clear();
        }
        let (horizontal, vertical) = whole?;
        Some((vertical, horizontal))
    }

    /// The same, as the virtual pointer's wheel report, bounded to it.
    fn detents(
        &mut self,
        horizontal: i64,
        vertical: i64,
        phase: arcen_input::ScrollPhase,
    ) -> Option<(i8, i8)> {
        let (vertical, horizontal) = self.notches(horizontal, vertical, phase)?;
        let bound = |value: i32| -> i8 {
            // Clamped inside `i8` first, so the cast is exact.
            #[allow(clippy::cast_possible_truncation)]
            {
                value.clamp(-127, 127) as i8
            }
        };
        Some((bound(vertical), bound(horizontal)))
    }

    /// Whole native pixels `(vertical, horizontal)` from fixed-point travel,
    /// positive up and right; the fraction waits until the gesture ends.
    fn pixels(
        &mut self,
        horizontal: i64,
        vertical: i64,
        phase: arcen_input::ScrollPhase,
    ) -> (i32, i32) {
        self.wheel.clear();
        if phase == arcen_input::ScrollPhase::Began {
            self.pixel_units = [0; 2];
        }
        let total = [
            self.pixel_units[0].saturating_add(horizontal),
            self.pixel_units[1].saturating_add(vertical),
        ];
        let whole = |units: i64| -> i32 {
            // Bounded first; `CoreGraphics` takes whole pixels.
            #[allow(clippy::cast_possible_truncation)]
            {
                (units / 120).clamp(-100_000, 100_000) as i32
            }
        };
        self.pixel_units = [total[0] % 120, total[1] % 120];
        if matches!(
            phase,
            arcen_input::ScrollPhase::Ended | arcen_input::ScrollPhase::Cancelled
        ) {
            self.pixel_units = [0; 2];
        }
        (whole(total[1]), whole(total[0]))
    }
}

fn button_position(
    mode: PointerMotionMode,
    bounds: DesktopBounds,
    position: PointerMotion,
    current_position: CGPoint,
) -> CGPoint {
    if prepends_absolute_position(mode) {
        bounds.to_global(position.x, position.y)
    } else {
        current_position
    }
}

fn scroll_position(
    mode: PointerMotionMode,
    bounds: DesktopBounds,
    position: PointerMotion,
) -> Option<CGPoint> {
    prepends_absolute_position(mode).then(|| bounds.to_global(position.x, position.y))
}

impl Drop for InputController {
    fn drop(&mut self) {
        // Never leave the desktop with something held down.
        let _ = self.release_all();
        if !self.source.is_null() {
            // SAFETY: we own the only reference to the source.
            unsafe { CFRelease(self.source.cast_const()) };
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn ending_a_session_takes_the_pen_off_the_tablet() {
        if !crate::desktop_tests_allowed() {
            return;
        }
        // release_all released keys and buttons but left the tool logically in
        // proximity, and the button releases it did post carried no tablet
        // annotations. An application that had seen a pen enter never saw it
        // leave, so an abrupt disconnect left it believing the tablet was
        // still live.
        let Ok(mut controller) = InputController::new(DesktopBounds::new(0.0, 0.0, 1920.0, 1080.0))
        else {
            // No event source on this machine; nothing to assert about.
            return;
        };
        let sample = arcen_protocol::messages::PenEventMsg {
            msg_type: "pen_event".to_owned(),
            x: 0.5,
            y: 0.5,
            pressure: 0.8,
            tilt_x_degrees: 0.0,
            tilt_y_degrees: 0.0,
            rotation_degrees: 0.0,
            buttons: 0,
            in_proximity: true,
            touching: true,
            tool: arcen_protocol::messages::PenToolMsg::Tip,
            sequence: 1,
            timestamp_ns: 0,
            coalescable: false,
            server_x: 0,
            server_y: 0,
        };
        controller.pen_event(&sample).expect("inject");
        assert!(controller.pen.in_proximity, "the pen must be on the tablet");
        assert!(controller.pen.touching, "the tip must be down");

        controller.release_all().expect("release");
        assert!(
            !controller.pen.in_proximity,
            "the tool must have left proximity",
        );
        assert!(!controller.pen.touching, "the tip must have been released");
    }

    #[test]
    fn normalized_coordinates_map_onto_the_desktop_rectangle() {
        let bounds = DesktopBounds::new(100.0, 50.0, 1920.0, 1080.0);
        let top_left = bounds.to_global(0.0, 0.0);
        assert!((top_left.x - 100.0).abs() < f64::EPSILON);
        assert!((top_left.y - 50.0).abs() < f64::EPSILON);
        let bottom_right = bounds.to_global(1.0, 1.0);
        assert!(
            (bottom_right.x - 2019.0).abs() < f64::EPSILON,
            "the far edge stays on this display, not the next one"
        );
        assert!((bottom_right.y - 1129.0).abs() < f64::EPSILON);
    }

    #[test]
    fn coordinates_outside_the_region_clamp_to_its_edge() {
        // A pointer leaving the shared region must stop at the edge rather
        // than jump to an unrelated part of the desktop.
        let bounds = DesktopBounds::new(0.0, 0.0, 800.0, 600.0);
        let over = bounds.to_global(5.0, -3.0);
        assert!((over.x - 799.0).abs() < f64::EPSILON);
        assert!((over.y - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn empty_bounds_are_refused() {
        assert!(!DesktopBounds::new(0.0, 0.0, 0.0, 1080.0).is_usable());
        assert!(!DesktopBounds::new(0.0, 0.0, 1920.0, 0.0).is_usable());
        assert!(DesktopBounds::new(0.0, 0.0, 1920.0, 1080.0).is_usable());
    }

    #[test]
    fn a_shifted_key_carries_the_layout_text_it_is_given() {
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGEventKeyboardGetUnicodeString(
                event: CGEventRef,
                max_length: usize,
                actual_length: *mut usize,
                string: *mut u16,
            );
        }
        let string = |modifiers: u32, text: Option<&[u16]>| {
            // SAFETY: creating an event source has no preconditions.
            let source = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM) };
            assert!(!source.is_null());
            let flags = modifier_flags(modifiers, None);
            let event = key_event(source, 0x08, true, flags, text).expect("key event");
            let mut units = [0_u16; 8];
            let mut length = 0_usize;
            // SAFETY: a live event; the buffer holds 8 units.
            unsafe {
                CGEventKeyboardGetUnicodeString(event, 8, &raw mut length, units.as_mut_ptr());
                release_core_foundation(event.cast_const());
                release_core_foundation(source.cast_const());
            }
            String::from_utf16_lossy(&units[..length.min(8)])
        };
        // The key code alone: Shift is a flag the string ignores (`c` on a
        // Latin layout), which is what a field holding Secure Event Input
        // types.
        assert_eq!(string(keymap::MOD_SHIFT, None), string(0, None));
        let shifted: Vec<u16> = "C".encode_utf16().collect();
        assert_eq!(string(keymap::MOD_SHIFT, Some(&shifted)), "C");
    }

    #[test]
    fn modifier_masks_become_core_graphics_flags() {
        let flags = modifier_flags(keymap::MOD_SHIFT | keymap::MOD_META, None);
        assert_eq!(
            flags & K_CG_EVENT_FLAG_MASK_SHIFT,
            K_CG_EVENT_FLAG_MASK_SHIFT
        );
        assert_eq!(
            flags & K_CG_EVENT_FLAG_MASK_COMMAND,
            K_CG_EVENT_FLAG_MASK_COMMAND
        );
        assert_eq!(flags & K_CG_EVENT_FLAG_MASK_CONTROL, 0);
    }

    #[test]
    fn arrows_and_function_keys_carry_the_flags_a_mac_keyboard_gives_them() {
        // ⌃→ as the Spaces shortcut is stored: Control + Fn on the arrow.
        let control_right = modifier_flags(keymap::MOD_CTRL, None) | key_own_flags(0x7C);
        assert_eq!(
            control_right & (K_CG_EVENT_FLAG_MASK_CONTROL | K_CG_EVENT_FLAG_MASK_SECONDARY_FN),
            K_CG_EVENT_FLAG_MASK_CONTROL | K_CG_EVENT_FLAG_MASK_SECONDARY_FN
        );
        for arrow in 0x7B..=0x7E {
            assert_eq!(
                key_own_flags(arrow),
                K_CG_EVENT_FLAG_MASK_NUMERIC_PAD | K_CG_EVENT_FLAG_MASK_SECONDARY_FN,
                "{arrow:#x}"
            );
        }
        for fn_key in [0x73, 0x74, 0x75, 0x77, 0x79, 0x7A, 0x60, 0x6F] {
            assert_eq!(
                key_own_flags(fn_key),
                K_CG_EVENT_FLAG_MASK_SECONDARY_FN,
                "{fn_key:#x}"
            );
        }
        // Letters, Return and the modifier keys themselves carry nothing.
        for plain in [0x00, 0x08, 0x24, 0x31, 0x38, 0x3B, 0x37] {
            assert_eq!(key_own_flags(plain), 0, "{plain:#x}");
        }
    }

    #[test]
    fn a_swipe_posts_the_chord_a_keyboard_control_arrow_posts() {
        for (direction, arrow) in [
            (SwipeDirectionMsg::Left, 0x7B),
            (SwipeDirectionMsg::Right, 0x7C),
            (SwipeDirectionMsg::Down, 0x7D),
            (SwipeDirectionMsg::Up, 0x7E),
        ] {
            let keyboard = modifier_flags(keymap::MOD_CTRL, None) | key_own_flags(arrow);
            assert_eq!(
                swipe_shortcut(direction),
                (arrow, keyboard),
                "{direction:?}"
            );
            assert_ne!(
                swipe_shortcut(direction).1 & K_CG_EVENT_FLAG_MASK_SECONDARY_FN,
                0,
                "{direction:?}"
            );
        }
    }

    #[test]
    fn caps_lock_is_reported_only_when_the_client_knows_it() {
        assert_eq!(
            modifier_flags(0, None) & K_CG_EVENT_FLAG_MASK_ALPHA_SHIFT,
            0
        );
        assert_eq!(
            modifier_flags(0, Some(false)) & K_CG_EVENT_FLAG_MASK_ALPHA_SHIFT,
            0
        );
        assert_eq!(
            modifier_flags(0, Some(true)) & K_CG_EVENT_FLAG_MASK_ALPHA_SHIFT,
            K_CG_EVENT_FLAG_MASK_ALPHA_SHIFT
        );
    }

    #[test]
    fn a_gesture_boundary_never_moves_the_pointer_but_is_still_a_scroll() {
        use arcen_input::ScrollPhase::{Began, Changed, Ended};
        let still = |phase| HostScroll::NativePixels {
            horizontal: 0,
            vertical: 0,
            phase,
        };
        assert!(!scroll_places_pointer(still(Began)));
        assert!(!scroll_places_pointer(still(Ended)));
        assert!(scroll_places_pointer(HostScroll::NativePixels {
            horizontal: 0,
            vertical: 120,
            phase: Changed,
        }));
        assert!(scroll_places_pointer(HostScroll::Wheel {
            horizontal: 30,
            vertical: 0,
            source: arcen_input::ScrollUnit::Wheel,
            phase: Changed,
        }));
        // The native end of a gesture is posted with no travel.
        let mut gather = ScrollGather::default();
        assert_eq!(gather.pixels(0, 0, Ended), (0, 0));
    }

    #[test]
    fn wheel_travel_is_whole_notches_and_its_fraction_is_kept() {
        use arcen_input::ScrollPhase::None as NoPhase;
        let mut gather = ScrollGather::default();
        // A full notch is 120 units; a quarter of one is 30.
        assert_eq!(gather.notches(0, 120, NoPhase), Some((1, 0)));
        assert_eq!(gather.notches(-240, -360, NoPhase), Some((-3, -2)));
        for _ in 0..3 {
            assert_eq!(gather.notches(0, 30, NoPhase), None);
        }
        assert_eq!(gather.notches(0, 30, NoPhase), Some((1, 0)));
        // Travel back cancels travel forward exactly.
        assert_eq!(gather.notches(0, 100, NoPhase), None);
        assert_eq!(gather.notches(0, -100, NoPhase), None);
        assert_eq!(gather.notches(0, 119, NoPhase), None);
        assert_eq!(gather.notches(0, 1, NoPhase), Some((1, 0)));
    }

    #[test]
    fn native_pixels_are_whole_pixels_with_the_fraction_kept_until_the_gesture_ends() {
        use arcen_input::ScrollPhase::{Began, Cancelled, Changed, Ended};
        let mut gather = ScrollGather::default();
        // 120 fixed-point units are one pixel.
        assert_eq!(gather.pixels(0, 0, Began), (0, 0));
        assert_eq!(gather.pixels(-240, 360, Changed), (3, -2));
        assert_eq!(gather.pixels(0, 60, Changed), (0, 0));
        assert_eq!(gather.pixels(0, 60, Changed), (1, 0));
        // Content travel and wheel travel never share a remainder.
        assert_eq!(gather.pixels(0, 100, Changed), (0, 0));
        assert_eq!(gather.notches(0, 100, arcen_input::ScrollPhase::None), None);
        assert_eq!(
            gather.pixels(0, 20, Changed),
            (0, 0),
            "the 100 units before the wheel sample are gone: 120 would be a pixel"
        );
        // The end drops what a gesture left, and carries no travel itself.
        assert_eq!(gather.pixels(0, 0, Ended), (0, 0));
        assert_eq!(gather.pixels(0, 100, Changed), (0, 0));
        assert_eq!(gather.pixels(0, 0, Cancelled), (0, 0));
        assert_eq!(gather.pixels(0, 100, Changed), (0, 0));
        // An absurd delta is bounded, not wrapped.
        assert_eq!(gather.pixels(0, i64::MAX, Changed), (100_000, 0));
    }

    #[test]
    fn the_virtual_pointer_takes_detents_bounded_to_its_report() {
        use arcen_input::ScrollPhase::None as NoPhase;
        let mut gather = ScrollGather::default();
        assert_eq!(gather.detents(120, -240, NoPhase), Some((-2, 1)));
        assert_eq!(gather.detents(0, 60, NoPhase), None);
        assert_eq!(gather.detents(0, 60, NoPhase), Some((1, 0)));
        assert_eq!(gather.detents(0, 120 * 1_000, NoPhase), Some((127, 0)));
    }

    #[test]
    fn a_pixel_route_is_native_through_core_graphics_and_emulated_through_the_wheel() {
        use arcen_protocol::messages::GestureRouteMsg::{Emulated, Native};
        assert_eq!(pixel_scroll_route(false), Native);
        assert_eq!(pixel_scroll_route(true), Emulated);
    }

    #[test]
    fn physical_buttons_map_to_core_graphics_numbers() {
        assert_eq!(button_number(1), K_CG_MOUSE_BUTTON_LEFT);
        assert_eq!(button_number(2), K_CG_MOUSE_BUTTON_CENTER);
        assert_eq!(button_number(3), K_CG_MOUSE_BUTTON_RIGHT);
        // The wire's back and forward are macOS's other buttons 3 and 4,
        // never colliding with one of the three physical buttons.
        assert_eq!(button_number(4), 3);
        assert_eq!(button_number(5), 4);
    }

    #[test]
    fn button_transitions_pick_the_right_event_type() {
        assert_eq!(button_event_type(1, true), K_CG_EVENT_LEFT_MOUSE_DOWN);
        assert_eq!(button_event_type(1, false), K_CG_EVENT_LEFT_MOUSE_UP);
        assert_eq!(button_event_type(3, true), K_CG_EVENT_RIGHT_MOUSE_DOWN);
        assert_eq!(button_event_type(4, true), K_CG_EVENT_OTHER_MOUSE_DOWN);
        assert_eq!(button_event_type(4, false), K_CG_EVENT_OTHER_MOUSE_UP);
    }

    #[test]
    fn motion_becomes_a_drag_while_a_button_is_held() {
        // Posting a plain move while a button is down breaks selection and
        // window dragging on macOS.
        assert_eq!(motion_event_type(0).0, K_CG_EVENT_MOUSE_MOVED);
        assert_eq!(motion_event_type(1 << 1).0, K_CG_EVENT_LEFT_MOUSE_DRAGGED);
        assert_eq!(motion_event_type(1 << 3).0, K_CG_EVENT_RIGHT_MOUSE_DRAGGED);
        assert_eq!(motion_event_type(1 << 4).0, K_CG_EVENT_OTHER_MOUSE_DRAGGED);
    }

    #[test]
    fn a_drag_stands_for_the_button_its_event_type_names() {
        assert_eq!(dragged_button(0), None);
        assert_eq!(dragged_button((1 << 1) | (1 << 3)), Some(1));
        assert_eq!(dragged_button(1 << 3), Some(3));
        assert_eq!(dragged_button((1 << 2) | (1 << 5)), Some(2));
    }

    /// b1 re-review R4-09: a button above the held mask is refused before
    /// any event is made, never folded into button 31's bit. A drag stands
    /// for the button actually held, and only its own release clears it.
    #[test]
    fn a_button_above_the_mask_is_refused_and_never_stands_for_another() {
        use arcen_input::click_sequence::{ClickRules, ClickSequence, DEFAULT_CLICK_INTERVAL};
        let top = arcen_input::MAX_POINTER_BUTTON;
        assert_eq!(
            held_after(0, top + 1, true),
            Err(InputError::UnsupportedButton(top + 1))
        );
        assert_eq!(
            held_after(0, 0, true),
            Err(InputError::UnsupportedButton(0))
        );
        let held = held_after(0, top, true).expect("the top button is carried");
        assert_eq!(
            held_after(held, 40, true),
            Err(InputError::UnsupportedButton(40))
        );
        assert_eq!(
            held_after(held, 40, false),
            Err(InputError::UnsupportedButton(40))
        );
        // Created and read back, never posted: nothing reaches the desktop.
        // SAFETY: creating an event source has no preconditions.
        let source = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM) };
        assert!(!source.is_null());
        let point = NativePoint { x: 10.0, y: 20.0 };
        let clicks = ClickSequence::new(ClickRules::new(DEFAULT_CLICK_INTERVAL, 4.0));
        let event = motion_event(source, held, point, &clicks).expect("drag event");
        // SAFETY: a live event we own, released after the reads; then the
        // source we created above.
        unsafe {
            assert_eq!(CGEventGetType(event), K_CG_EVENT_OTHER_MOUSE_DRAGGED);
            assert_eq!(
                CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_BUTTON_NUMBER),
                i64::from(top)
            );
            release_core_foundation(event.cast_const());
            release_core_foundation(source.cast_const());
        }
        assert_eq!(held_after(held, top, false), Ok(0));
    }

    /// b1 re-review R3-15: a drag is one held button's: its event type,
    /// its button number and its press's click count, a side button's
    /// included, never the centre button standing in for it.
    #[test]
    fn a_drag_carries_its_own_button_and_count() {
        use arcen_input::click_sequence::{ClickRules, ClickSequence, DEFAULT_CLICK_INTERVAL};
        // Created and read back, never posted: nothing reaches the desktop.
        // SAFETY: creating an event source has no preconditions.
        let source = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM) };
        assert!(!source.is_null());
        let point = NativePoint { x: 10.0, y: 20.0 };
        let start = Instant::now();
        for (button, event_type) in [
            (1_u8, K_CG_EVENT_LEFT_MOUSE_DRAGGED),
            (3, K_CG_EVENT_RIGHT_MOUSE_DRAGGED),
            (2, K_CG_EVENT_OTHER_MOUSE_DRAGGED),
            (4, K_CG_EVENT_OTHER_MOUSE_DRAGGED),
            (5, K_CG_EVENT_OTHER_MOUSE_DRAGGED),
        ] {
            let mut clicks = ClickSequence::new(ClickRules::new(DEFAULT_CLICK_INTERVAL, 4.0));
            clicks.transition(button, true, (point.x, point.y), start);
            clicks.transition(button, false, (point.x, point.y), start);
            let second = start + Duration::from_millis(100);
            assert_eq!(
                clicks.transition(button, true, (point.x, point.y), second),
                2
            );
            let held = 1_u32 << button;
            let event = motion_event(source, held, point, &clicks).expect("drag event");
            // SAFETY: a live event we own, released after the reads.
            unsafe {
                assert_eq!(CGEventGetType(event), event_type, "button {button}");
                // The left and right drags name their button by their type.
                if !matches!(button, 1 | 3) {
                    assert_eq!(
                        CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_BUTTON_NUMBER),
                        i64::from(button_number(button)),
                        "button {button}"
                    );
                }
                assert_eq!(
                    CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_CLICK_STATE),
                    2,
                    "button {button}"
                );
                release_core_foundation(event.cast_const());
            }
        }
        let moved = motion_event(
            source,
            0,
            point,
            &ClickSequence::new(ClickRules::new(DEFAULT_CLICK_INTERVAL, 4.0)),
        )
        .expect("move event");
        // SAFETY: a live event we own, released after the read; then the
        // source we created above.
        unsafe {
            assert_eq!(CGEventGetType(moved), K_CG_EVENT_MOUSE_MOVED);
            release_core_foundation(moved.cast_const());
            release_core_foundation(source.cast_const());
        }
    }

    /// b1 re-review R3-14: a click sequence compares the modifier state a
    /// key leaves (Shift, Control, Option, Command, Caps Lock), never a
    /// key's own flags.
    #[test]
    fn a_click_sequence_sees_the_modifiers_a_key_leaves() {
        let key = |modifiers: u32, caps_lock_on: Option<bool>| KeyboardEvent {
            key_id: 0x41,
            pressed: true,
            modifiers: arcen_input::ModifierMask(modifiers),
            caps_lock_on,
            num_lock_on: None,
            scroll_lock_on: None,
            metadata: arcen_input::LowLatencyMetadata::default(),
        };
        assert_eq!(click_modifiers(&key(0, None)), 0);
        assert_eq!(click_modifiers(&key(keymap::MOD_KEYPAD, Some(false))), 0);
        assert_eq!(
            click_modifiers(&key(keymap::MOD_SHIFT | keymap::MOD_KEYPAD, None)),
            K_CG_EVENT_FLAG_MASK_SHIFT
        );
        assert_ne!(click_modifiers(&key(0, Some(true))), 0);
        assert_ne!(
            click_modifiers(&key(keymap::MOD_META, None)),
            click_modifiers(&key(keymap::MOD_CTRL, None))
        );
    }

    #[test]
    fn button_events_carry_their_click_count() {
        // Created and read back, never posted: nothing reaches the desktop.
        // SAFETY: creating an event source has no preconditions.
        let source = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM) };
        assert!(!source.is_null());
        let point = NativePoint { x: 10.0, y: 20.0 };
        for (button, pressed, clicks) in [(1, true, 2), (1, false, 2), (3, true, 3), (4, false, 1)]
        {
            let event = button_event(source, button, pressed, point, clicks).expect("button event");
            // SAFETY: a live event we own, released after the reads.
            unsafe {
                assert_eq!(
                    CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_CLICK_STATE),
                    i64::from(clicks)
                );
                if button == 4 {
                    assert_eq!(
                        CGEventGetIntegerValueField(event, K_CG_MOUSE_EVENT_BUTTON_NUMBER),
                        i64::from(K_CG_MOUSE_BUTTON_BACK)
                    );
                }
                release_core_foundation(event.cast_const());
            }
        }
        // SAFETY: the source we created above.
        unsafe { release_core_foundation(source.cast_const()) };
    }

    #[test]
    fn relative_button_edges_do_not_reinterpret_deltas_as_absolute_points() {
        let bounds = DesktopBounds::new(100.0, 50.0, 800.0, 600.0);
        let last_position = NativePoint { x: 640.0, y: 360.0 };
        let relative_delta = PointerMotion {
            x: -12.0,
            y: 7.0,
            server_x: None,
            server_y: None,
            metadata: arcen_input::LowLatencyMetadata::default(),
        };

        let point = button_position(
            PointerMotionMode::Relative,
            bounds,
            relative_delta,
            last_position,
        );

        assert!((point.x - last_position.x).abs() < f64::EPSILON);
        assert!((point.y - last_position.y).abs() < f64::EPSILON);
    }

    #[test]
    fn scroll_absolute_position_is_preserved_for_the_native_event() {
        let bounds = DesktopBounds::new(100.0, 50.0, 800.0, 600.0);
        let position = PointerMotion {
            x: 0.75,
            y: 0.25,
            server_x: None,
            server_y: None,
            metadata: arcen_input::LowLatencyMetadata::default(),
        };

        let Some(point) = scroll_position(PointerMotionMode::Absolute, bounds, position) else {
            panic!("absolute scroll position");
        };

        assert!((point.x - 700.0).abs() < f64::EPSILON);
        assert!((point.y - 200.0).abs() < f64::EPSILON);
        assert!(scroll_position(PointerMotionMode::Relative, bounds, position).is_none());
    }
}

/// Posts a scroll and reports whether the desktop moved because of it.
///
/// Exists because the unit a scroll delta is posted in cannot be checked by
/// reading the code: both `kCGScrollEventUnitPixel` and
/// `kCGScrollEventUnitLine` compile, both post successfully, and one of them
/// scrolls one pixel per wheel notch, which looks exactly like scrolling being
/// broken. The only way to tell them apart is to scroll something and see.
///
/// # Errors
///
/// Returns [`InputError`] when the events cannot be created or posted.
pub fn probe_scroll(bounds: DesktopBounds, notches: i32) -> Result<ScrollProbeReport, InputError> {
    let mut controller = InputController::new(bounds)?;
    let before = mouse_location();
    for _ in 0..notches.abs() {
        controller.pointer_scroll(
            &PointerScroll {
                delta_x: 0.0,
                delta_y: f64::from(notches.signum()),
                unit: arcen_input::ScrollUnit::Line,
                phase: arcen_input::ScrollPhase::None,
                motion_mode: PointerMotionMode::Absolute,
                // Centre of the desktop, so the scroll lands somewhere scrollable
                // rather than wherever the pointer happened to be left.
                position: PointerMotion {
                    x: 0.5,
                    y: 0.5,
                    server_x: None,
                    server_y: None,
                    metadata: arcen_input::LowLatencyMetadata::default(),
                },
            },
            HostScroll::Wheel {
                horizontal: 0,
                vertical: i64::from(notches.signum()) * 120,
                source: arcen_input::ScrollUnit::Line,
                phase: arcen_input::ScrollPhase::None,
            },
        )?;
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    Ok(ScrollProbeReport {
        notches_posted: notches.abs(),
        scroll_events: controller.stats().scroll_events,
        pointer_stayed_put: mouse_location() == before,
    })
}

/// What a scroll probe observed.
#[derive(Debug, serde::Serialize)]
pub struct ScrollProbeReport {
    /// How many wheel notches were posted.
    pub notches_posted: i32,
    /// How many scroll events the controller reports posting.
    pub scroll_events: u64,
    /// Whether the pointer stayed where it was, which a scroll must not move.
    pub pointer_stayed_put: bool,
}

/// Reads the current pointer position.
fn mouse_location() -> (i64, i64) {
    // SAFETY: creating an event with a null source is valid and returns either
    // an owned event or null.
    let event = unsafe { CGEventCreate(std::ptr::null_mut()) };
    if event.is_null() {
        return (0, 0);
    }
    // SAFETY: `event` is a live event owned here and released below.
    let point = unsafe { CGEventGetLocation(event) };
    // SAFETY: released exactly once.
    unsafe { release_core_foundation(event.cast_const().cast()) };
    #[allow(clippy::cast_possible_truncation)]
    (point.x as i64, point.y as i64)
}
