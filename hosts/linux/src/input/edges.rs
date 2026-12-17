// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Key, button and scroll planning shared by every Linux injector.
//!
//! Both the Xorg uinput devices and the session-bound Wayland injector speak
//! evdev codes, so the decisions that do not depend on a device — which key
//! and modifier edges a Deck key event produces, which releases a reset
//! needs, how a scroll becomes 120-unit wheel steps — live here once
//! and compile and test on every platform.

use std::collections::HashSet;

use arcen_input::host_scroll::{HostScroll, HostScrollError, HostScrollTranslator};
use arcen_input::{ScrollPhase, ScrollUnit};
use arcen_protocol::messages::{
    GestureRouteMsg, InputCapabilityAvailability, MouseButtonsMsg, MouseScrollMsg,
};

use super::keymap::{MODIFIER_CODES, MOD_ALT, MOD_CTRL, MOD_META, MOD_SHIFT};
use super::InputError;

/// evdev `BTN_LEFT`.
pub const BTN_LEFT: u16 = 0x110;
/// evdev `BTN_RIGHT`.
pub const BTN_RIGHT: u16 = 0x111;
/// evdev `BTN_MIDDLE`.
pub const BTN_MIDDLE: u16 = 0x112;

/// evdev `BTN_SIDE`: the back button.
pub const BTN_SIDE: u16 = 0x113;
/// evdev `BTN_EXTRA`: the forward button.
pub const BTN_EXTRA: u16 = 0x114;

/// Hi-res wheel units per legacy detent.
pub const WHEEL_UNITS_PER_DETENT: i64 = 120;

/// The evdev button for a protocol mouse button (1 left, 2 middle, 3 right,
/// 4 back, 5 forward).
///
/// # Errors
///
/// [`InputError::InvalidButton`] for any other button.
pub fn mouse_button_code(button: u8) -> Result<u16, InputError> {
    match button {
        1 => Ok(BTN_LEFT),
        2 => Ok(BTN_MIDDLE),
        3 => Ok(BTN_RIGHT),
        4 => Ok(BTN_SIDE),
        5 => Ok(BTN_EXTRA),
        button => Err(InputError::InvalidButton(button)),
    }
}

/// The buttons this host injects, as the hello states them: exactly those
/// [`mouse_button_code`] accepts, so the offer cannot drift from the
/// injector.
#[must_use]
pub fn accepted_mouse_buttons() -> MouseButtonsMsg {
    let state = |button| {
        if mouse_button_code(button).is_ok() {
            InputCapabilityAvailability::Available
        } else {
            InputCapabilityAvailability::Unavailable
        }
    };
    MouseButtonsMsg {
        left: state(1),
        middle: state(2),
        right: state(3),
        back: state(4),
        forward: state(5),
    }
}

/// The key edges one Deck key event produces: the modifier mask reconciled
/// first (synthesising or releasing Shift, Ctrl, Alt and Meta), then the key
/// itself. Every edge is idempotent against `held`, which it updates.
pub fn plan_key_edges(
    held: &mut HashSet<u16>,
    code: u16,
    pressed: bool,
    modifiers: u32,
) -> Vec<(u16, bool)> {
    if is_modifier(code) {
        let mut edges = Vec::with_capacity(1);
        append_idempotent_edge(held, &mut edges, code, pressed);
        return edges;
    }
    let mut edges = plan_modifier_edges(held, modifiers);
    append_idempotent_edge(held, &mut edges, code, pressed);
    edges
}

/// Whether `held` contains either Control key (evdev `KEY_LEFTCTRL` 29,
/// `KEY_RIGHTCTRL` 97).
#[must_use]
pub fn control_held(held: &HashSet<u16>) -> bool {
    held.contains(&29) || held.contains(&97)
}

/// The Shift, Ctrl, Alt and Meta edges that make `held` agree with a
/// compact wire modifier mask.
pub fn plan_modifier_edges(held: &mut HashSet<u16>, modifiers: u32) -> Vec<(u16, bool)> {
    let mut edges = Vec::with_capacity(5);
    for (bit, modifier_code) in [
        (MOD_SHIFT, 42),
        (MOD_CTRL, 29),
        (MOD_ALT, 56),
        (MOD_META, 125),
    ] {
        append_idempotent_edge(held, &mut edges, modifier_code, modifiers & bit != 0);
    }
    edges
}

fn append_idempotent_edge(
    held: &mut HashSet<u16>,
    edges: &mut Vec<(u16, bool)>,
    code: u16,
    pressed: bool,
) {
    let changed = if pressed {
        held.insert(code)
    } else {
        held.remove(&code)
    };
    if changed {
        edges.push((code, pressed));
    }
}

/// The button edge to emit, or `None` when `held` already agrees.
#[must_use]
pub fn plan_button_edge(held: &HashSet<u16>, code: u16, pressed: bool) -> Option<(u16, bool)> {
    (held.contains(&code) != pressed).then_some((code, pressed))
}

/// Records a button edge that was emitted.
pub fn commit_button_edge(held: &mut HashSet<u16>, code: u16, pressed: bool) {
    if pressed {
        held.insert(code);
    } else {
        held.remove(&code);
    }
}

/// Every key and button to release on a full reset, plus every modifier.
#[must_use]
pub fn plan_reset_releases(held_keys: &HashSet<u16>, held_buttons: &HashSet<u16>) -> Vec<u16> {
    let mut codes: Vec<u16> = held_keys
        .iter()
        .chain(held_buttons.iter())
        .copied()
        .collect();
    for code in MODIFIER_CODES {
        if !codes.contains(&code) {
            codes.push(code);
        }
    }
    codes
}

/// Every key to release on a keyboard-only reset, plus every modifier,
/// sorted. Buttons are never part of it.
#[must_use]
pub fn plan_keyboard_reset_releases(held_keys: &HashSet<u16>) -> Vec<u16> {
    let mut codes = held_keys.iter().copied().collect::<Vec<_>>();
    for code in MODIFIER_CODES {
        if !codes.contains(&code) {
            codes.push(code);
        }
    }
    codes.sort_unstable();
    codes
}

/// Whether `code` is one of the eight modifier keys.
#[must_use]
pub fn is_modifier(code: u16) -> bool {
    MODIFIER_CODES.contains(&code)
}

/// Adds `hi_res_units` to `remainder` and returns the whole legacy detents
/// it completes, keeping the rest.
pub fn split_legacy_detents(remainder: &mut i64, hi_res_units: i64) -> i32 {
    let total = remainder.saturating_add(hi_res_units);
    let detents = total / WHEEL_UNITS_PER_DETENT;
    *remainder = total % WHEEL_UNITS_PER_DETENT;
    i32::try_from(detents).unwrap_or(if detents.is_negative() {
        i32::MIN
    } else {
        i32::MAX
    })
}

/// Hi-res wheel units clamped to an evdev value.
#[must_use]
pub fn saturating_hi_res_units(value: i64) -> i32 {
    if value == 0 {
        return 0;
    }
    i32::try_from(value).unwrap_or(if value.is_negative() {
        i32::MIN
    } else {
        i32::MAX
    })
}

/// The Pixel route this Pier offers and applies: the evdev wheel and
/// Mutter's continuous axis cannot place logical content pixels, so a pixel
/// is the wheel fallback (`Emulated`), never `Native`. The hello states
/// this same constant, and only where an injector exists.
pub const PIXEL_SCROLL_ROUTE: GestureRouteMsg = GestureRouteMsg::Emulated;

/// One scroll sample as a Linux injector applies it: the shared
/// [`HostScroll`] wheel travel with this Pier's native legacy detents.
/// Both the single-display and the region wire reach this one shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WheelTravel {
    /// What the sample measured on the wire; it picks the Mutter route
    /// (whole detents for `Line`, continuous scroll otherwise).
    pub unit: ScrollUnit,
    /// Where the sample is in its gesture.
    pub phase: ScrollPhase,
    /// Vertical travel in high-resolution wheel units (120 per notch),
    /// positive up.
    pub vertical: i64,
    /// Horizontal travel in high-resolution wheel units, positive right.
    pub horizontal: i64,
    /// Whole legacy detents the vertical travel completed (positive up).
    pub vertical_detents: i32,
    /// Whole legacy detents the horizontal travel completed (positive right).
    pub horizontal_detents: i32,
}

impl WheelTravel {
    /// Whether the sample moves nothing (a phase-only boundary).
    #[must_use]
    pub const fn is_still(&self) -> bool {
        self.vertical == 0 && self.horizontal == 0
    }

    /// Whether the gesture ended or was interrupted with this sample.
    #[must_use]
    pub const fn closes_gesture(&self) -> bool {
        matches!(self.phase, ScrollPhase::Ended | ScrollPhase::Cancelled)
    }
}

/// The scroll adapter of a Linux Pier, for uinput and Mutter alike: the
/// shared [`HostScrollTranslator`] converts (units, sign, phase, fractions,
/// the Pixel wheel fallback), and this adds only what is native here, the
/// whole legacy detents an evdev wheel and a Mutter discrete step need.
///
/// Clear it on focus loss, region or monitor switch, topology replacement
/// and reset; a rejected sample changes nothing, detents included.
#[derive(Debug, Clone, Default)]
pub struct LinuxScroll {
    host: HostScrollTranslator,
    /// High-resolution units kept below one legacy detent.
    detent_remainder: [i64; 2],
}

impl LinuxScroll {
    /// Forgets every kept fraction.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// A single-display `mouse_scroll`.
    ///
    /// # Errors
    ///
    /// [`InputError::InvalidScroll`] for a non-finite or out-of-range sample.
    pub fn single(&mut self, message: &MouseScrollMsg) -> Result<WheelTravel, InputError> {
        let scroll = self.host.single(message, PIXEL_SCROLL_ROUTE)?;
        self.native(scroll)
    }

    /// A region `region_pointer_scroll`, already fixed point.
    ///
    /// # Errors
    ///
    /// [`InputError::InvalidScroll`] for an out-of-range sample.
    pub fn region(
        &mut self,
        unit: ScrollUnit,
        phase: ScrollPhase,
        horizontal: i64,
        vertical: i64,
    ) -> Result<WheelTravel, InputError> {
        let scroll = self
            .host
            .region(unit, phase, horizontal, vertical, PIXEL_SCROLL_ROUTE)?;
        self.native(scroll)
    }

    fn native(&mut self, scroll: HostScroll) -> Result<WheelTravel, InputError> {
        let HostScroll::Wheel {
            horizontal,
            vertical,
            source,
            phase,
        } = scroll
        else {
            // Never wheel travel in disguise: this injector offers no
            // native pixels.
            return Err(InputError::PixelScrollUnavailable);
        };
        if phase == ScrollPhase::Began {
            self.detent_remainder = [0; 2];
        }
        let travel = WheelTravel {
            unit: source,
            phase,
            vertical,
            horizontal,
            vertical_detents: split_legacy_detents(&mut self.detent_remainder[1], vertical),
            horizontal_detents: split_legacy_detents(&mut self.detent_remainder[0], horizontal),
        };
        if travel.closes_gesture() {
            self.detent_remainder = [0; 2];
        }
        Ok(travel)
    }
}

impl From<HostScrollError> for InputError {
    fn from(error: HostScrollError) -> Self {
        match error {
            HostScrollError::InvalidDelta => Self::InvalidScroll,
            HostScrollError::PixelRouteUnavailable(_) => Self::PixelScrollUnavailable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_protocol::messages::{ScrollPhaseMsg, ScrollUnitMsg};

    fn single(unit: ScrollUnitMsg, phase: ScrollPhaseMsg, dx: f64, dy: f64) -> MouseScrollMsg {
        MouseScrollMsg {
            dx,
            dy,
            unit,
            phase,
            ..MouseScrollMsg::default()
        }
    }

    #[test]
    fn every_button_the_injector_takes_is_offered_and_no_other() {
        let offered = accepted_mouse_buttons();
        assert!((1..=5).all(|button| offered.accepts(button)));
        assert!(!offered.accepts(0) && !offered.accepts(6));
    }

    #[test]
    fn this_pier_offers_the_pixel_wheel_fallback_and_never_native_pixels() {
        assert_eq!(PIXEL_SCROLL_ROUTE, GestureRouteMsg::Emulated);
        // The adapter carries the shared fallback: one wheel unit per pixel,
        // the unit kept so Mutter and uinput choose their own routes.
        let mut scroll = LinuxScroll::default();
        let travel = scroll
            .single(&single(
                ScrollUnitMsg::Pixel,
                ScrollPhaseMsg::None,
                -2.0,
                3.0,
            ))
            .unwrap();
        assert_eq!(
            (travel.unit, travel.horizontal, travel.vertical),
            (ScrollUnit::Pixel, -2, 3)
        );
        // A region sample reaches the same totals.
        let region = LinuxScroll::default()
            .region(ScrollUnit::Pixel, ScrollPhase::None, -240, 360)
            .unwrap();
        assert_eq!((region.horizontal, region.vertical), (-2, 3));
        // Native pixels would not be a wheel: refused, not cast.
        let native = HostScroll::NativePixels {
            horizontal: 120,
            vertical: 0,
            phase: ScrollPhase::None,
        };
        assert!(matches!(
            LinuxScroll::default().native(native),
            Err(InputError::PixelScrollUnavailable)
        ));
    }

    #[test]
    fn a_rejected_sample_changes_neither_the_travel_nor_the_detents() {
        let mut scroll = LinuxScroll::default();
        let sample = |dx: f64, dy: f64| single(ScrollUnitMsg::Wheel, ScrollPhaseMsg::None, dx, dy);
        assert_eq!(scroll.single(&sample(0.0, 50.0)).unwrap().vertical, 50);
        for bad in [sample(f64::NAN, 10.0), sample(f64::MAX, 10.0)] {
            assert!(matches!(
                scroll.single(&bad),
                Err(InputError::InvalidScroll)
            ));
        }
        assert!(matches!(
            scroll.region(ScrollUnit::Wheel, ScrollPhase::None, 1 << 40, 0),
            Err(InputError::InvalidScroll)
        ));
        let next = scroll.single(&sample(3.0, 70.0)).unwrap();
        assert_eq!((next.horizontal, next.vertical), (3, 70));
        assert_eq!(
            next.vertical_detents, 1,
            "50 + 70 crosses one legacy detent"
        );
    }

    #[test]
    fn legacy_detents_come_from_the_same_travel_and_keep_their_remainder() {
        let mut scroll = LinuxScroll::default();
        let mut send = |dy: f64| {
            scroll
                .single(&single(ScrollUnitMsg::Wheel, ScrollPhaseMsg::None, 0.0, dy))
                .unwrap()
        };
        assert_eq!(send(100.0).vertical_detents, 0);
        let crossed = send(140.0);
        assert_eq!((crossed.vertical, crossed.vertical_detents), (140, 2));
        assert_eq!(send(-30.0).vertical_detents, 0);
    }

    #[test]
    fn a_gesture_boundary_and_a_clear_drop_the_kept_detent_fraction() {
        let mut scroll = LinuxScroll::default();
        let mut send = |phase, dy: f64| {
            scroll
                .single(&single(ScrollUnitMsg::Wheel, phase, 0.0, dy))
                .unwrap()
        };
        assert_eq!(send(ScrollPhaseMsg::Changed, 100.0).vertical_detents, 0);
        let ended = send(ScrollPhaseMsg::Ended, 0.0);
        assert!(ended.is_still() && ended.closes_gesture());
        // The 100 units kept before the end do not complete a detent.
        assert_eq!(send(ScrollPhaseMsg::Changed, 50.0).vertical_detents, 0);
        assert_eq!(send(ScrollPhaseMsg::Changed, 60.0).vertical_detents, 0);
        scroll.clear();
        assert_eq!(
            scroll
                .single(&single(
                    ScrollUnitMsg::Wheel,
                    ScrollPhaseMsg::Changed,
                    0.0,
                    70.0
                ))
                .unwrap()
                .vertical_detents,
            0,
            "after a clear, 70 alone is no detent"
        );
    }

    #[test]
    fn hi_res_scroll_accumulates_legacy_detents() {
        let mut remainder = 0;
        assert_eq!(split_legacy_detents(&mut remainder, 30), 0);
        assert_eq!(remainder, 30);
        assert_eq!(split_legacy_detents(&mut remainder, 89), 0);
        assert_eq!(remainder, 119);
        assert_eq!(split_legacy_detents(&mut remainder, 1), 1);
        assert_eq!(remainder, 0);
        assert_eq!(split_legacy_detents(&mut remainder, -180), -1);
        assert_eq!(remainder, -60);
        assert_eq!(split_legacy_detents(&mut remainder, -60), -1);
        assert_eq!(remainder, 0);
        assert_eq!(saturating_hi_res_units(i64::MAX), i32::MAX);
        assert_eq!(saturating_hi_res_units(i64::MIN), i32::MIN);
    }

    #[test]
    fn missing_ctrl_edge_is_synthesized_before_ctrl_a() {
        let mut held = HashSet::new();
        assert_eq!(
            plan_key_edges(&mut held, 30, true, MOD_CTRL),
            vec![(29, true), (30, true)]
        );
    }

    #[test]
    fn explicit_modifier_edges_are_idempotent() {
        let mut held = HashSet::new();
        assert_eq!(
            plan_key_edges(&mut held, 29, true, MOD_CTRL),
            vec![(29, true)]
        );
        assert!(plan_key_edges(&mut held, 29, true, MOD_CTRL).is_empty());
        assert_eq!(plan_key_edges(&mut held, 29, false, 0), vec![(29, false)]);
        assert!(plan_key_edges(&mut held, 29, false, 0).is_empty());
    }

    #[test]
    fn modifier_mask_reconciles_shift_alt_meta_and_releases_stale_state() {
        let mut held = HashSet::from([29]);
        assert_eq!(
            plan_key_edges(&mut held, 2, true, MOD_SHIFT | MOD_ALT | MOD_META),
            vec![(42, true), (29, false), (56, true), (125, true), (2, true)]
        );
    }

    #[test]
    fn cmd_to_ctrl_policy_arrives_as_compact_ctrl_and_synthesizes_ctrl() {
        let mut held = HashSet::new();
        assert_eq!(
            plan_key_edges(&mut held, 31, true, MOD_CTRL),
            vec![(29, true), (31, true)]
        );
    }

    #[test]
    fn a_repeated_press_of_a_held_key_emits_nothing() {
        let mut held = HashSet::new();
        assert_eq!(plan_key_edges(&mut held, 30, true, 0), vec![(30, true)]);
        assert!(plan_key_edges(&mut held, 30, true, 0).is_empty());
        assert_eq!(plan_key_edges(&mut held, 30, false, 0), vec![(30, false)]);
    }

    #[test]
    fn drag_focus_loss_releases_held_mouse_button_on_reset() {
        let held_keys = HashSet::new();
        let mut held_buttons = HashSet::new();
        assert_eq!(
            plan_button_edge(&held_buttons, BTN_LEFT, true),
            Some((BTN_LEFT, true))
        );
        commit_button_edge(&mut held_buttons, BTN_LEFT, true);
        assert!(plan_button_edge(&held_buttons, BTN_LEFT, true).is_none());
        assert!(plan_reset_releases(&held_keys, &held_buttons).contains(&BTN_LEFT));
    }

    #[test]
    fn keyboard_reset_never_releases_a_held_mouse_button() {
        let held_keys = HashSet::from([30]);
        let held_buttons = HashSet::from([BTN_LEFT]);
        let keyboard_releases = plan_keyboard_reset_releases(&held_keys);
        assert!(keyboard_releases.contains(&30));
        assert!(!keyboard_releases.contains(&BTN_LEFT));
        assert!(plan_reset_releases(&held_keys, &held_buttons).contains(&BTN_LEFT));
    }

    #[test]
    fn explicit_mouse_release_is_idempotent_and_clears_tracking() {
        let mut held = HashSet::new();
        assert_eq!(
            plan_button_edge(&held, BTN_RIGHT, true),
            Some((BTN_RIGHT, true))
        );
        commit_button_edge(&mut held, BTN_RIGHT, true);
        assert_eq!(
            plan_button_edge(&held, BTN_RIGHT, false),
            Some((BTN_RIGHT, false))
        );
        commit_button_edge(&mut held, BTN_RIGHT, false);
        assert!(plan_button_edge(&held, BTN_RIGHT, false).is_none());
        assert!(held.is_empty());
    }

    #[test]
    fn protocol_buttons_map_to_evdev_buttons() {
        assert_eq!(mouse_button_code(1).unwrap(), BTN_LEFT);
        assert_eq!(mouse_button_code(2).unwrap(), BTN_MIDDLE);
        assert_eq!(mouse_button_code(3).unwrap(), BTN_RIGHT);
        assert_eq!(mouse_button_code(4).unwrap(), BTN_SIDE);
        assert_eq!(mouse_button_code(5).unwrap(), BTN_EXTRA);
        assert!(mouse_button_code(0).is_err());
        assert!(mouse_button_code(6).is_err());
    }
}
