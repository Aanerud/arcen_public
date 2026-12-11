// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Portable, pure pen/tablet mapping and idempotent tablet-tool state machine.
//!
//! Kept free of any `evdev`/uinput dependency: `evdev` is a Linux-only Cargo
//! dependency (`[target.'cfg(target_os = "linux")'.dependencies]` in
//! `Cargo.toml`), so a module that imported it could not be unit tested on a
//! non-Linux development machine. `uinput.rs` (Linux-only) owns the real
//! `evdev::uinput::VirtualDevice` and converts the plain `(code, pressed)`
//! edges and mapped axis integers this module returns into real
//! `evdev::InputEvent`s; its own Linux-gated test module proves the local
//! `BTN_*`/`ABS_*` code constants below equal the real `evdev` constants.
//!
//! Every function here operates on an already [`PenEventMsg::validate`]d
//! sample — callers must validate before calling into this module (and
//! before advancing the shared [`arcen_input::InputSequenceTracker`]), so the
//! mapping functions clamp defensively but never need to reject input.

use arcen_input::{PenTool, RegionPenSample};
use arcen_protocol::messages::{PenEventMsg, PenToolMsg};

/// Inclusive maximum of the virtual pen's `ABS_PRESSURE` axis: the shared
/// vendor-neutral typed-pen resolution
/// ([`arcen_input::pen_axes::TYPED_PEN_PRESSURE_RANGE`], 16 bits). The wire
/// carries normalized pressure, so the device does not adopt any one tablet
/// maker's range; libinput normalizes `ABS_PRESSURE` by its declared extent.
pub const PRESSURE_MAX: i32 = 65_535;

const _: () = assert!(
    arcen_input::pen_axes::TYPED_PEN_PRESSURE_RANGE.max() == 65_535
        && arcen_input::pen_axes::TYPED_PEN_PRESSURE_RANGE.min() == 0
);

/// Contact floor of the tablet device on an X server Arcen launched: its
/// libinput quirk (`arcen_input::virtual_device::libinput_quirks`) sets the
/// contact thresholds at the bottom of the pressure range. A joined console's
/// X server reads no Arcen quirk and gets [`SEAT_PEN_CONTACT_FLOOR`]
/// (`x_server_contact_floor`).
pub const XORG_TABLET_CONTACT_FLOOR: i32 =
    arcen_input::virtual_device::x_server_contact_floor(false, PRESSURE_MAX);

/// Contact floor of the Wayland lab seat pen: the compositor's libinput reads
/// only the system's quirks, so its default threshold (5 % of the range)
/// decides contact.
pub const SEAT_PEN_CONTACT_FLOOR: i32 =
    arcen_input::virtual_device::libinput_default_contact_pressure(PRESSURE_MAX);

/// Whole-degree tilt bounds. `uinput.rs` declares the `ABS_TILT_X`/
/// `ABS_TILT_Y` `AbsInfo` with this exact range, so the wire's `-90.0..=90.0`
/// degree convention passes straight through as whole evdev units instead of
/// inventing a new scale.
pub const TILT_MIN_DEGREES: i32 = -90;
pub const TILT_MAX_DEGREES: i32 = 90;

// evdev key codes for the tablet-tool device. Kept as local, documented
// constants (not imported from `evdev::KeyCode`) so this module stays
// portable; see the module doc comment above.
/// `BTN_TOOL_PEN` (0x140): tip tool in proximity.
pub const BTN_TOOL_PEN: u16 = 0x140;
/// `BTN_TOOL_RUBBER` (0x141): eraser tool in proximity.
pub const BTN_TOOL_RUBBER: u16 = 0x141;
/// `BTN_TOUCH` (0x14a): tip/eraser touching the surface.
pub const BTN_TOUCH: u16 = 0x14a;
/// `BTN_STYLUS` (0x14b): the stylus button every Linux desktop makes a
/// middle click (X button 2 in xf86-input-libinput and xf86-input-wacom,
/// GNOME's and KDE's default).
pub const BTN_STYLUS: u16 = 0x14b;
/// `BTN_STYLUS2` (0x14c): the stylus button every Linux desktop makes a
/// right click (X button 3).
pub const BTN_STYLUS2: u16 = 0x14c;

/// `PenEventMsg::buttons` carries what a button does (bit 0 right click,
/// bit 1 middle click), so the right click is `BTN_STYLUS2`. Before
/// `pen_button_actions` bit 0 was `BTN_STYLUS`, and a Windows Deck's barrel
/// button (Windows' right click) middle-clicked here.
const BUTTON_STYLUS2_BIT: u16 = arcen_protocol::messages::PEN_BUTTON_RIGHT_CLICK;
/// The middle click: `BTN_STYLUS`.
const BUTTON_STYLUS_BIT: u16 = arcen_protocol::messages::PEN_BUTTON_MIDDLE_CLICK;

/// Maps a normalized `0.0..=1.0` axis value onto a fixed device-space
/// integer raster. Shared by the absolute-mouse device and the tablet-tool
/// device so both stay consistent with the compositor's single coordinate
/// mapping (the fixed X11 raster `InputController` already uses for the
/// mouse) rather than inventing a second, disagreeing coordinate space.
#[must_use]
pub fn normalized_axis(value: f64, extent: u32) -> i32 {
    let maximum = f64::from(extent.saturating_sub(1));
    #[allow(clippy::cast_possible_truncation)]
    let mapped = (value.clamp(0.0, 1.0) * maximum).round() as i32;
    mapped
}

/// Maps validated `0.0..=1.0` wire pressure onto the virtual pen's
/// `0..=PRESSURE_MAX` axis through the shared normalisation.
#[must_use]
pub fn pressure_to_device(pressure: f32) -> i32 {
    let scaled = arcen_input::pen_axes::scale_unit(
        pressure,
        arcen_input::pen_axes::TYPED_PEN_PRESSURE_RANGE,
    );
    i32::try_from(scaled).map_or(PRESSURE_MAX, |value| value.clamp(0, PRESSURE_MAX))
}

/// Maps validated `-90.0..=90.0` degree tilt directly onto the whole-degree
/// `ABS_TILT_X`/`ABS_TILT_Y` axis declared with a matching `AbsInfo` range.
#[must_use]
pub fn tilt_to_evdev_degrees(tilt_degrees: f32) -> i32 {
    arcen_input::pen_axes::whole_tilt_degrees(tilt_degrees)
        .clamp(TILT_MIN_DEGREES, TILT_MAX_DEGREES)
}

/// Mapped tablet-tool absolute axis values ready for `EV_ABS` emission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PenAxes {
    pub x: i32,
    pub y: i32,
    pub pressure: i32,
    pub tilt_x: i32,
    pub tilt_y: i32,
}

impl PenAxes {
    /// Maps every tablet axis from one validated `PenEventMsg` and the fixed
    /// device raster `width`/`height`.
    ///
    /// libinput takes a pressure-capable tablet's contact from pressure, not
    /// `BTN_TOUCH`, so the pressure is `0` out of contact and at least
    /// `contact_floor` (the device's libinput contact threshold) in contact.
    #[must_use]
    pub fn from_event(event: &PenEventMsg, width: u32, height: u32, contact_floor: i32) -> Self {
        Self {
            x: normalized_axis(event.x, width),
            y: normalized_axis(event.y, height),
            pressure: arcen_input::virtual_device::contact_pressure(
                pressure_to_device(event.pressure),
                event.in_proximity && event.touching,
                contact_floor,
            ),
            tilt_x: tilt_to_evdev_degrees(event.tilt_x_degrees),
            tilt_y: tilt_to_evdev_degrees(event.tilt_y_degrees),
        }
    }

    /// Maps non-coordinate axes from a shared region pen sample while
    /// retaining the already-transformed Xorg raster position; pressure as in
    /// [`Self::from_event`].
    #[must_use]
    pub fn from_region_sample(
        sample: &RegionPenSample,
        x: i32,
        y: i32,
        contact_floor: i32,
    ) -> Self {
        Self {
            x,
            y,
            pressure: arcen_input::virtual_device::contact_pressure(
                pressure_to_device(sample.pressure),
                sample.in_proximity && sample.touching,
                contact_floor,
            ),
            tilt_x: tilt_to_evdev_degrees(sample.tilt_x_degrees),
            tilt_y: tilt_to_evdev_degrees(sample.tilt_y_degrees),
        }
    }
}

/// Idempotent tablet-tool key state: which tool is asserted in proximity (if
/// any), tip contact, and the two barrel-button bits. This is exactly the
/// state a full teardown/reset/drop must release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PenToolState {
    pub tool: Option<PenToolMsg>,
    pub touching: bool,
    pub stylus: bool,
    pub stylus2: bool,
}

impl PenToolState {
    /// Every `BTN_*` code this state currently holds high, in a defensive
    /// release order (buttons and contact before the tool bit itself), for a
    /// full teardown release on reset/drop.
    #[must_use]
    pub fn held_codes(self) -> Vec<u16> {
        let mut codes = Vec::with_capacity(4);
        if self.stylus {
            codes.push(BTN_STYLUS);
        }
        if self.stylus2 {
            codes.push(BTN_STYLUS2);
        }
        if self.touching {
            codes.push(BTN_TOUCH);
        }
        if let Some(code) = tool_code(self.tool) {
            codes.push(code);
        }
        codes
    }
}

const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;

/// The two frames (`(type, code, value)` events, each followed by a
/// `SYN_REPORT`) that disarm libinput's forced proximity-out on a virtual
/// tablet (`arcen_input::virtual_device::ProximityTimeoutDisarm`): a genuine
/// proximity-in at (`x`, `y`), then a genuine proximity-out.
///
/// Always the pen tool, whatever tool approaches first: libinput disables
/// the timeout only on a `BTN_TOOL_PEN` release (`evdev-tablet.c`
/// `tablet_update_tool_state` in 1.19; `FORCED_PROXOUT_TIMEOUT` in
/// `libinput-plugin-tablet-proximity-timer.c` from 1.30), so an eraser
/// in/out would leave the 50 ms timeout armed.
#[must_use]
pub fn proximity_prelude(x: i32, y: i32) -> [Vec<(u16, u16, i32)>; 2] {
    [
        vec![
            (EV_KEY, BTN_TOOL_PEN, 1),
            (EV_ABS, ABS_X, x),
            (EV_ABS, ABS_Y, y),
        ],
        vec![(EV_KEY, BTN_TOOL_PEN, 0)],
    ]
}

fn tool_code(tool: Option<PenToolMsg>) -> Option<u16> {
    match tool {
        Some(PenToolMsg::Tip) => Some(BTN_TOOL_PEN),
        Some(PenToolMsg::Eraser) => Some(BTN_TOOL_RUBBER),
        None => None,
    }
}

/// Plans the ordered, idempotent `EV_KEY` edges needed to move from
/// `previous` to the tool/contact/button truth carried by `event`, and
/// returns the new state to commit.
///
/// An out-of-proximity sample (`in_proximity = false`) is always treated as
/// fully released (no touch, no buttons) regardless of what a peer sent, so
/// a stale or malformed payload can never leave the tip or a barrel button
/// logically stuck once the tool has physically lifted away. Entering
/// proximity asserts the tool bit before any touch/button edge in the same
/// batch; leaving proximity releases touch/buttons before the tool bit, both
/// matching the order a physical tablet reports.
#[must_use]
pub fn plan_pen_edges(
    previous: PenToolState,
    event: &PenEventMsg,
) -> (Vec<(u16, bool)>, PenToolState) {
    plan_pen_edges_from_fields(
        previous,
        event.tool,
        event.in_proximity,
        event.touching,
        event.buttons,
    )
}

/// Plans Linux tablet-tool edges from the canonical shared region pen sample.
#[must_use]
pub fn plan_region_pen_edges(
    previous: PenToolState,
    sample: &RegionPenSample,
) -> (Vec<(u16, bool)>, PenToolState) {
    plan_pen_edges_from_fields(
        previous,
        wire_pen_tool(sample.tool),
        sample.in_proximity,
        sample.touching,
        sample.buttons,
    )
}

#[must_use]
pub const fn wire_pen_tool(tool: PenTool) -> PenToolMsg {
    match tool {
        PenTool::Tip => PenToolMsg::Tip,
        PenTool::Eraser => PenToolMsg::Eraser,
    }
}

fn plan_pen_edges_from_fields(
    previous: PenToolState,
    tool: PenToolMsg,
    in_proximity: bool,
    touching: bool,
    buttons: u16,
) -> (Vec<(u16, bool)>, PenToolState) {
    let requested_tool = in_proximity.then_some(tool);
    let (requested_touching, requested_stylus, requested_stylus2) = if in_proximity {
        (
            touching,
            buttons & BUTTON_STYLUS_BIT != 0,
            buttons & BUTTON_STYLUS2_BIT != 0,
        )
    } else {
        (false, false, false)
    };

    let entering = previous.tool.is_none() && requested_tool.is_some();
    let leaving = previous.tool.is_some() && requested_tool.is_none();
    let mut edges = Vec::with_capacity(4);

    if entering {
        if let Some(code) = tool_code(requested_tool) {
            edges.push((code, true));
        }
    } else if !leaving && previous.tool != requested_tool {
        // Tool swap without a proximity break (Tip <-> Eraser mid-hover).
        // Real hardware rarely does this, but stay idempotent and correct
        // regardless: release the old bit before asserting the new one.
        if let Some(code) = tool_code(previous.tool) {
            edges.push((code, false));
        }
        if let Some(code) = tool_code(requested_tool) {
            edges.push((code, true));
        }
    }

    if previous.stylus != requested_stylus {
        edges.push((BTN_STYLUS, requested_stylus));
    }
    if previous.stylus2 != requested_stylus2 {
        edges.push((BTN_STYLUS2, requested_stylus2));
    }
    if previous.touching != requested_touching {
        edges.push((BTN_TOUCH, requested_touching));
    }

    if leaving {
        if let Some(code) = tool_code(previous.tool) {
            edges.push((code, false));
        }
    }

    (
        edges,
        PenToolState {
            tool: requested_tool,
            touching: requested_touching,
            stylus: requested_stylus,
            stylus2: requested_stylus2,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prelude_is_always_the_pen_tool_even_for_an_eraser_first_approach() {
        let mut disarm = arcen_input::virtual_device::ProximityTimeoutDisarm::default();
        let eraser = sample(PenToolMsg::Eraser, true, false, 0);
        assert!(disarm.needs_prelude(false, eraser.in_proximity));
        let [entering, leaving] = proximity_prelude(10, 20);
        assert_eq!(
            entering,
            vec![
                (EV_KEY, BTN_TOOL_PEN, 1),
                (EV_ABS, ABS_X, 10),
                (EV_ABS, ABS_Y, 20)
            ]
        );
        assert_eq!(leaving, vec![(EV_KEY, BTN_TOOL_PEN, 0)]);
        assert!(entering
            .iter()
            .chain(&leaving)
            .all(|&(_, code, _)| code != BTN_TOOL_RUBBER));
        // The eraser itself is then asserted by the ordinary edge plan.
        let (edges, _) = plan_pen_edges(PenToolState::default(), &eraser);
        assert_eq!(edges.first(), Some(&(BTN_TOOL_RUBBER, true)));
    }

    fn sample(tool: PenToolMsg, in_proximity: bool, touching: bool, buttons: u16) -> PenEventMsg {
        PenEventMsg {
            tool,
            in_proximity,
            touching,
            buttons,
            ..PenEventMsg::default()
        }
    }

    #[test]
    fn pressure_maps_the_full_neutral_range_and_clamps_out_of_bounds() {
        assert_eq!(pressure_to_device(0.0), 0);
        assert_eq!(pressure_to_device(1.0), PRESSURE_MAX);
        assert_eq!(pressure_to_device(0.5), 32_768); // round(0.5 * 65535)
        assert_eq!(pressure_to_device(-1.0), 0);
        assert_eq!(pressure_to_device(2.0), PRESSURE_MAX);
        assert_eq!(pressure_to_device(f32::NAN), 0);
    }

    #[test]
    fn tilt_passes_through_whole_degrees_and_clamps() {
        assert_eq!(tilt_to_evdev_degrees(0.0), 0);
        assert_eq!(tilt_to_evdev_degrees(-90.0), -90);
        assert_eq!(tilt_to_evdev_degrees(90.0), 90);
        assert_eq!(tilt_to_evdev_degrees(45.4), 45);
        assert_eq!(tilt_to_evdev_degrees(45.6), 46);
        assert_eq!(tilt_to_evdev_degrees(-120.0), -90);
        assert_eq!(tilt_to_evdev_degrees(120.0), 90);
    }

    #[test]
    fn normalized_axis_clamps_to_device_extent() {
        assert_eq!(normalized_axis(-1.0, 1920), 0);
        assert_eq!(normalized_axis(0.5, 1920), 960);
        assert_eq!(normalized_axis(2.0, 1920), 1919);
    }

    #[test]
    fn axes_map_every_field_from_one_validated_event() {
        let event = PenEventMsg {
            x: 0.5,
            y: 0.25,
            pressure: 1.0,
            tilt_x_degrees: -45.0,
            tilt_y_degrees: 45.0,
            in_proximity: true,
            touching: true,
            ..PenEventMsg::default()
        };
        let axes = PenAxes::from_event(&event, 1920, 1080, XORG_TABLET_CONTACT_FLOOR);
        assert_eq!(axes.x, 960);
        assert_eq!(axes.y, 270);
        assert_eq!(axes.pressure, PRESSURE_MAX);
        assert_eq!(axes.tilt_x, -45);
        assert_eq!(axes.tilt_y, 45);
    }

    #[test]
    fn a_zero_pressure_tip_down_and_a_light_stroke_start_are_in_contact() {
        // The Deck reports the tip down with pressure 0 (an Apple Pencil tap,
        // a pen without pressure) or a stroke starting very lightly; libinput
        // ignores BTN_TOUCH on a pressure-capable tablet, so the device
        // pressure must cross its contact threshold.
        for floor in [XORG_TABLET_CONTACT_FLOOR, SEAT_PEN_CONTACT_FLOOR] {
            for pressure in [0.0, 0.0001, 0.02] {
                let event = PenEventMsg {
                    pressure,
                    ..sample(PenToolMsg::Tip, true, true, 0)
                };
                let axes = PenAxes::from_event(&event, 1920, 1080, floor);
                assert!(axes.pressure >= floor, "{pressure} -> {}", axes.pressure);
                let region = RegionPenSample {
                    position: arcen_input::RegionLogicalPosition {
                        region_id: arcen_media::RegionId::new(1).expect("nonzero"),
                        point: arcen_media::LogicalPoint { x: 0, y: 0 },
                    },
                    pressure,
                    tilt_x_degrees: 0.0,
                    tilt_y_degrees: 0.0,
                    rotation_degrees: 0.0,
                    tool: PenTool::Tip,
                    in_proximity: true,
                    touching: true,
                    buttons: 0,
                };
                assert!(PenAxes::from_region_sample(&region, 0, 0, floor).pressure >= floor);
            }
            // Hovering, or leaving: never in contact, whatever pressure is carried.
            let hover = PenEventMsg {
                pressure: 0.3,
                ..sample(PenToolMsg::Tip, true, false, 0)
            };
            assert_eq!(PenAxes::from_event(&hover, 1920, 1080, floor).pressure, 0);
            let away = PenEventMsg {
                pressure: 0.3,
                ..sample(PenToolMsg::Tip, false, true, 0)
            };
            assert_eq!(PenAxes::from_event(&away, 1920, 1080, floor).pressure, 0);
        }
        // Firm pressure passes through untouched.
        let firm = PenEventMsg {
            pressure: 0.5,
            ..sample(PenToolMsg::Tip, true, true, 0)
        };
        assert_eq!(
            PenAxes::from_event(&firm, 1920, 1080, SEAT_PEN_CONTACT_FLOOR).pressure,
            32_768
        );
        assert!(XORG_TABLET_CONTACT_FLOOR < SEAT_PEN_CONTACT_FLOOR);
    }

    /// A light stroke on a joined console's X server (libinput's default
    /// threshold) is raised to that threshold; on a desktop Arcen launched it
    /// passes through, and firm pressure passes through on both (#949).
    #[test]
    fn a_light_stroke_makes_contact_on_a_joined_x_server() {
        use arcen_input::virtual_device::x_server_contact_floor;
        let joined = x_server_contact_floor(true, PRESSURE_MAX);
        let launched = x_server_contact_floor(false, PRESSURE_MAX);
        assert_eq!(
            (joined, launched),
            (SEAT_PEN_CONTACT_FLOOR, XORG_TABLET_CONTACT_FLOOR)
        );
        let light = PenEventMsg {
            pressure: 0.02,
            ..sample(PenToolMsg::Tip, true, true, 0)
        };
        assert_eq!(
            PenAxes::from_event(&light, 1920, 1080, joined).pressure,
            joined
        );
        assert_eq!(
            PenAxes::from_event(&light, 1920, 1080, launched).pressure,
            1_311
        );
        let firm = PenEventMsg {
            pressure: 0.5,
            ..light
        };
        for floor in [joined, launched] {
            assert_eq!(
                PenAxes::from_event(&firm, 1920, 1080, floor).pressure,
                32_768
            );
        }
    }

    #[test]
    fn proximity_in_asserts_tool_before_touch_and_buttons() {
        let previous = PenToolState::default();
        let event = sample(PenToolMsg::Tip, true, true, 0b11);
        let (edges, state) = plan_pen_edges(previous, &event);
        assert_eq!(
            edges,
            vec![
                (BTN_TOOL_PEN, true),
                (BTN_STYLUS, true),
                (BTN_STYLUS2, true),
                (BTN_TOUCH, true),
            ]
        );
        assert_eq!(
            state,
            PenToolState {
                tool: Some(PenToolMsg::Tip),
                touching: true,
                stylus: true,
                stylus2: true,
            }
        );
    }

    #[test]
    fn proximity_out_releases_touch_and_buttons_before_tool() {
        let previous = PenToolState {
            tool: Some(PenToolMsg::Tip),
            touching: true,
            stylus: true,
            stylus2: true,
        };
        let event = sample(PenToolMsg::Tip, false, false, 0);
        let (edges, state) = plan_pen_edges(previous, &event);
        assert_eq!(
            edges,
            vec![
                (BTN_STYLUS, false),
                (BTN_STYLUS2, false),
                (BTN_TOUCH, false),
                (BTN_TOOL_PEN, false),
            ]
        );
        assert_eq!(state, PenToolState::default());
    }

    #[test]
    fn identical_repeated_sample_is_fully_idempotent() {
        let previous = PenToolState::default();
        let event = sample(PenToolMsg::Tip, true, true, 0b01);
        let (_, state) = plan_pen_edges(previous, &event);
        let (edges, state2) = plan_pen_edges(state, &event);
        assert!(edges.is_empty(), "unchanged sample must emit no edges");
        assert_eq!(state, state2);
    }

    #[test]
    fn eraser_tool_uses_the_rubber_tool_code() {
        let previous = PenToolState::default();
        let event = sample(PenToolMsg::Eraser, true, false, 0);
        let (edges, state) = plan_pen_edges(previous, &event);
        assert_eq!(edges, vec![(BTN_TOOL_RUBBER, true)]);
        assert_eq!(state.tool, Some(PenToolMsg::Eraser));
    }

    #[test]
    fn tool_swap_mid_hover_releases_old_tool_before_asserting_new_tool() {
        let previous = PenToolState {
            tool: Some(PenToolMsg::Tip),
            touching: false,
            stylus: false,
            stylus2: false,
        };
        let event = sample(PenToolMsg::Eraser, true, false, 0);
        let (edges, state) = plan_pen_edges(previous, &event);
        assert_eq!(edges, vec![(BTN_TOOL_PEN, false), (BTN_TOOL_RUBBER, true)]);
        assert_eq!(state.tool, Some(PenToolMsg::Eraser));
    }

    #[test]
    fn out_of_proximity_sample_ignores_touch_and_button_bits_it_still_carries() {
        // A stale/malformed peer could still set touching/buttons alongside
        // in_proximity=false; the planner must not honor them.
        let previous = PenToolState::default();
        let event = sample(PenToolMsg::Tip, false, true, 0b11);
        let (edges, state) = plan_pen_edges(previous, &event);
        assert!(
            edges.is_empty(),
            "never-entered proximity holds nothing to release"
        );
        assert_eq!(state, PenToolState::default());
    }

    #[test]
    fn button_edges_are_independently_idempotent() {
        let mut state = PenToolState::default();
        let (edges, next) = plan_pen_edges(state, &sample(PenToolMsg::Tip, true, false, 0b01));
        assert_eq!(edges, vec![(BTN_TOOL_PEN, true), (BTN_STYLUS2, true)]);
        state = next;

        let (edges, next) = plan_pen_edges(state, &sample(PenToolMsg::Tip, true, false, 0b11));
        assert_eq!(edges, vec![(BTN_STYLUS, true)]);
        state = next;

        let (edges, _) = plan_pen_edges(state, &sample(PenToolMsg::Tip, true, false, 0b11));
        assert!(edges.is_empty());
    }

    /// The field case: a Windows Deck's barrel button (Windows' right click)
    /// arrives as bit 0 and must be `BTN_STYLUS2`, which X and every Linux
    /// desktop make button 3; the middle click is `BTN_STYLUS` (button 2).
    #[test]
    fn the_right_click_bit_is_btn_stylus2_and_the_middle_click_btn_stylus() {
        use arcen_protocol::messages::{PEN_BUTTON_MIDDLE_CLICK, PEN_BUTTON_RIGHT_CLICK};
        let hover = plan_pen_edges(
            PenToolState::default(),
            &sample(PenToolMsg::Tip, true, false, 0),
        )
        .1;
        let (edges, _) = plan_pen_edges(
            hover,
            &sample(PenToolMsg::Tip, true, false, PEN_BUTTON_RIGHT_CLICK),
        );
        assert_eq!(edges, vec![(BTN_STYLUS2, true)]);
        let (edges, _) = plan_pen_edges(
            hover,
            &sample(PenToolMsg::Tip, true, false, PEN_BUTTON_MIDDLE_CLICK),
        );
        assert_eq!(edges, vec![(BTN_STYLUS, true)]);
    }

    #[test]
    fn held_codes_lists_every_asserted_bit_for_teardown() {
        let state = PenToolState {
            tool: Some(PenToolMsg::Eraser),
            touching: true,
            stylus: true,
            stylus2: false,
        };
        assert_eq!(
            state.held_codes(),
            vec![BTN_STYLUS, BTN_TOUCH, BTN_TOOL_RUBBER]
        );
        assert!(PenToolState::default().held_codes().is_empty());
    }
}
