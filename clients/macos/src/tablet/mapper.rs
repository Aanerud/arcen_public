// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Pure AppKit-sample → [`arcen_input::PenEvent`] adapter.
//!
//! This is deliberately free of any AppKit/objc2 dependency so it can be unit
//! tested with synthetic samples — no display, tablet, or `NSApplication`
//! required. [`super::monitor`] (macOS only) is the only caller that touches
//! live `NSEvent`s; it fills in [`super::sample::NativeTabletPoint`] and
//! [`super::sample::NativeTabletProximity`] and hands them to this adapter.
//!
//! What a sample means (tool, contact, pressure, buttons, proximity, the
//! unit conversions) is shared with the Windows Deck
//! (`arcen_input::deck_pen`, ED-0001); this module only places a sample in
//! the window's video rectangle.
#![forbid(unsafe_code)]

use arcen_input::deck_pen::{AppKitPenPoint, AppKitPenProximity, DeckPen, ImageRect};
use arcen_input::pen_buttons::PenButtonMap;
use arcen_input::{LowLatencyMetadata, PenEvent, PenTool};

use super::sample::{NativeTabletPoint, NativeTabletProximity, NativeTabletTool};

/// The target area a native AppKit window-space point is normalized into.
///
/// AppKit delivers `locationInWindow` in the window's own native coordinate
/// space: origin bottom-left, Y increasing upward, in points (already
/// resolution-independent of Retina backing scale — a 2x backing scale
/// changes physical pixels per point, not the point value itself, so no
/// separate backing-scale factor is needed as long as every quantity here
/// stays in points). Deck's video is drawn into `image_rect`, a centered
/// aspect-fit **sub-rectangle** of the window content (the same rectangle
/// `ui/app.rs::viewer_input_surface` computes for mouse input, accounting
/// for letterboxing and fullscreen transitions every frame) in egui's
/// top-left-origin point space. [`ViewSize::within_window`] captures exactly
/// the two pieces of information needed to map one into the other: the
/// window's total content height (for the bottom-left → top-left flip) and
/// `image_rect`'s bounds within that same flipped space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewSize {
    /// AppKit window content height in points, used only to flip
    /// `window_y` from bottom-left to top-left origin.
    window_height: f64,
    /// `image_rect.left()` in the window's top-left-origin point space.
    image_left: f64,
    /// `image_rect.top()` in the window's top-left-origin point space.
    image_top: f64,
    image_width: f64,
    image_height: f64,
}

impl ViewSize {
    /// A mapping target that *is* the whole window (no letterboxing): the
    /// simple case used before `image_rect`-aware mapping existed, kept for
    /// callers/tests that only care about a bare width/height area.
    #[must_use]
    pub const fn new(width: f64, height: f64) -> Self {
        Self {
            window_height: height,
            image_left: 0.0,
            image_top: 0.0,
            image_width: width,
            image_height: height,
        }
    }

    /// The real integration mapping: `image_rect` (Deck's current
    /// letterboxed video sub-rectangle, in egui's top-left-origin point
    /// space) positioned within a window of `window_height` points.
    #[must_use]
    pub const fn within_window(
        window_height: f64,
        image_left: f64,
        image_top: f64,
        image_width: f64,
        image_height: f64,
    ) -> Self {
        Self {
            window_height,
            image_left,
            image_top,
            image_width,
            image_height,
        }
    }

    /// Whether an AppKit window point (bottom-left origin) is on the
    /// picture.
    #[must_use]
    pub fn contains(self, window_x: f64, window_y: f64) -> bool {
        let top_left_y = self.window_height - window_y;
        (self.image_left..=self.image_left + self.image_width).contains(&window_x)
            && (self.image_top..=self.image_top + self.image_height).contains(&top_left_y)
    }

    fn is_valid(self) -> bool {
        self.window_height.is_finite()
            && self.window_height > 0.0
            && self.image_left.is_finite()
            && self.image_top.is_finite()
            && self.image_width.is_finite()
            && self.image_height.is_finite()
            && self.image_width > 0.0
            && self.image_height > 0.0
    }
}

impl ViewSize {
    /// `image_rect` in the window's top-left-origin point space.
    const fn image_rect(self) -> ImageRect {
        ImageRect {
            left: self.image_left,
            top: self.image_top,
            width: self.image_width,
            height: self.image_height,
        }
    }
}

/// The macOS Deck's adapter onto the shared pen model: it reads one native
/// sample into the shared `AppKit` reading
/// ([`arcen_input::deck_pen::AppKitPenPoint`],
/// [`arcen_input::deck_pen::AppKitPenProximity`]) and hands it to
/// [`DeckPen`], the pen model the Windows Deck uses too (ED-0001). The
/// caller supplies sequencing/timestamp metadata, so this type has no
/// wall-clock or global-counter dependency and stays deterministic in tests.
///
/// Only a pen or an eraser is a pen: cursor/puck and unknown sources
/// (including macOS trackpad tablet-shaped events) are refused rather than
/// mislabeled as a pen and taking input authority.
#[derive(Debug, Clone, Copy, Default)]
pub struct TabletMapper {
    pen: DeckPen,
}

impl TabletMapper {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A mapper with the session's pen-button mapping.
    #[must_use]
    pub fn with_button_map(buttons: PenButtonMap) -> Self {
        Self {
            pen: DeckPen::with_button_map(buttons),
        }
    }

    /// The session's pen-button mapping.
    pub const fn set_button_map(&mut self, buttons: PenButtonMap) {
        self.pen.set_button_map(buttons);
    }

    #[must_use]
    pub const fn in_proximity(&self) -> bool {
        self.pen.in_proximity()
    }

    #[must_use]
    pub const fn tool(&self) -> PenTool {
        self.pen.tool()
    }

    /// The shared pen model, for the session's driver clicks and leaves.
    pub const fn pen_mut(&mut self) -> &mut DeckPen {
        &mut self.pen
    }

    /// A proximity transition (`NSEventTypeTabletProximity`): a clean zeroed
    /// sample on enter and on leave. `None` when it cannot be placed or is
    /// not a pen, or for a leave with nothing in range.
    pub fn on_proximity(
        &mut self,
        sample: NativeTabletProximity,
        view: ViewSize,
        metadata: LowLatencyMetadata,
    ) -> Option<PenEvent> {
        let reading = AppKitPenProximity {
            window_x: sample.window_x,
            window_y: sample.window_y,
            entering: sample.entering,
            tool: pen_tool(sample.tool)?,
        };
        if !view.is_valid() {
            return None;
        }
        self.pen.on_sample(
            reading.deck_sample(view.window_height),
            view.image_rect(),
            metadata,
        )
    }

    /// A point/motion sample (`NSEventTypeTabletPoint`, or a mouse event
    /// carrying one), which `AppKit` only delivers in proximity.
    pub fn on_point(
        &mut self,
        sample: NativeTabletPoint,
        view: ViewSize,
        metadata: LowLatencyMetadata,
    ) -> Option<PenEvent> {
        let reading = AppKitPenPoint {
            window_x: sample.window_x,
            window_y: sample.window_y,
            pressure: sample.pressure,
            tilt_x: sample.tilt_x,
            tilt_y: sample.tilt_y,
            rotation_degrees: sample.rotation_degrees,
            button_mask: sample.buttons.0,
            driver_click: sample.driver_click,
            tool: pen_tool(sample.tool)?,
        };
        if !view.is_valid() {
            return None;
        }
        self.pen.on_sample(
            reading.deck_sample(view.window_height),
            view.image_rect(),
            metadata,
        )
    }
}

/// `arcen_input::PenEvent` only models tip vs. eraser. Cursor/puck and unknown
/// sources (including macOS trackpad tablet-shaped events) fail closed rather
/// than being mislabeled as a pen and taking input authority.
fn pen_tool(native: NativeTabletTool) -> Option<PenTool> {
    match native {
        NativeTabletTool::Pen => Some(PenTool::Tip),
        NativeTabletTool::Eraser => Some(PenTool::Eraser),
        NativeTabletTool::Cursor | NativeTabletTool::Unknown => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tablet::sample::TabletButtonMask;
    use arcen_input::pen_buttons::DriverClick;

    fn metadata(sequence: u64) -> LowLatencyMetadata {
        LowLatencyMetadata {
            sequence,
            timestamp_ns: sequence,
            coalescable: false,
        }
    }

    fn view() -> ViewSize {
        ViewSize::new(1000.0, 500.0)
    }

    fn point(window_x: f64, window_y: f64, pressure: f32, buttons: u16) -> NativeTabletPoint {
        NativeTabletPoint {
            window_x,
            window_y,
            pressure,
            tilt_x: 0.0,
            tilt_y: 0.0,
            rotation_degrees: 0.0,
            buttons: TabletButtonMask::new(buttons),
            driver_click: None,
            device_id: 1,
            tool: NativeTabletTool::Pen,
            window_number: 1,
        }
    }

    fn proximity(entering: bool, tool: NativeTabletTool) -> NativeTabletProximity {
        NativeTabletProximity {
            window_x: 500.0,
            window_y: 250.0,
            entering,
            tool,
            vendor_id: 0x1234,
            tablet_id: 1,
            pointing_device_id: 1,
            system_tablet_id: 1,
            vendor_pointing_device_type: 0,
            unique_id: 1,
            capability_mask: 0,
            device_id: 1,
            window_number: 1,
        }
    }

    #[test]
    fn entering_proximity_with_pen_selects_tip_tool() {
        let mut mapper = TabletMapper::new();
        let event = mapper
            .on_proximity(proximity(true, NativeTabletTool::Pen), view(), metadata(1))
            .expect("valid proximity sample maps");
        assert_eq!(event.tool, PenTool::Tip);
        assert!(event.in_proximity);
        assert!(!event.touching);
        assert!(mapper.in_proximity());
        assert_eq!(mapper.tool(), PenTool::Tip);
    }

    #[test]
    fn entering_proximity_with_eraser_selects_eraser_tool() {
        let mut mapper = TabletMapper::new();
        let event = mapper
            .on_proximity(
                proximity(true, NativeTabletTool::Eraser),
                view(),
                metadata(1),
            )
            .expect("valid proximity sample maps");
        assert_eq!(event.tool, PenTool::Eraser);
    }

    #[test]
    fn leaving_proximity_clears_touching_and_proximity() {
        let mut mapper = TabletMapper::new();
        mapper
            .on_proximity(proximity(true, NativeTabletTool::Pen), view(), metadata(1))
            .unwrap();
        let event = mapper
            .on_proximity(proximity(false, NativeTabletTool::Pen), view(), metadata(2))
            .expect("valid leave-proximity sample maps");
        assert!(!event.in_proximity);
        assert!(!event.touching);
        assert_eq!(event.pressure, 0.0);
        assert!(!mapper.in_proximity());
    }

    #[test]
    fn point_sample_self_heals_proximity_state() {
        // No prior proximity sample was delivered — the point sample alone
        // is authoritative proof the tool is in range.
        let mut mapper = TabletMapper::new();
        assert!(!mapper.in_proximity());
        let event = mapper
            .on_point(point(100.0, 100.0, 0.5, 0), view(), metadata(1))
            .expect("valid point sample maps");
        assert!(event.in_proximity);
        assert!(mapper.in_proximity());
    }

    #[test]
    fn unknown_trackpad_shaped_point_never_takes_pen_authority() {
        let mut mapper = TabletMapper::new();
        let mut sample = point(100.0, 100.0, 0.5, 0);
        sample.tool = NativeTabletTool::Unknown;
        assert!(mapper.on_point(sample, view(), metadata(1)).is_none());
        assert!(!mapper.in_proximity());
    }

    #[test]
    fn cursor_and_unknown_proximity_never_take_pen_authority() {
        for tool in [NativeTabletTool::Cursor, NativeTabletTool::Unknown] {
            let mut mapper = TabletMapper::new();
            assert!(mapper
                .on_proximity(proximity(true, tool), view(), metadata(1))
                .is_none());
            assert!(!mapper.in_proximity());
        }
    }

    #[test]
    fn tip_button_bit_indicates_contact_even_with_zero_pressure() {
        let mut mapper = TabletMapper::new();
        let event = mapper
            .on_point(
                point(0.0, 0.0, 0.0, TabletButtonMask::TIP),
                view(),
                metadata(1),
            )
            .expect("valid point sample maps");
        assert!(event.touching);
    }

    #[test]
    fn positive_pressure_indicates_contact_even_without_tip_bit() {
        let mut mapper = TabletMapper::new();
        let event = mapper
            .on_point(point(0.0, 0.0, 0.2, 0), view(), metadata(1))
            .expect("valid point sample maps");
        assert!(event.touching);
    }

    #[test]
    fn hover_with_no_tip_bit_and_zero_pressure_is_not_touching() {
        let mut mapper = TabletMapper::new();
        let event = mapper
            .on_point(point(0.0, 0.0, 0.0, 0), view(), metadata(1))
            .expect("valid point sample maps");
        assert!(!event.touching);
    }

    #[test]
    fn barrel_buttons_are_forwarded_without_the_tip_bit() {
        let mut mapper = TabletMapper::new();
        let raw =
            TabletButtonMask::TIP | TabletButtonMask::LOWER_SIDE | TabletButtonMask::UPPER_SIDE;
        let event = mapper
            .on_point(point(0.0, 0.0, 0.3, raw), view(), metadata(1))
            .expect("valid point sample maps");
        // The wire's layout: bit 0 the first barrel button, bit 1 the second.
        assert_eq!(event.buttons, 0b11);
        assert!(event.touching);

        for (sequence, appkit, wire) in [
            (2, TabletButtonMask::LOWER_SIDE, 0b01),
            (3, TabletButtonMask::UPPER_SIDE, 0b10),
        ] {
            let event = mapper
                .on_point(point(0.0, 0.0, 0.0, appkit), view(), metadata(sequence))
                .expect("valid point sample maps");
            assert_eq!(event.buttons, wire);
            assert!(!event.touching);
        }
    }

    /// A Wacom side switch set to Right Click arrives as right-mouse events
    /// with tablet data; its driver's click is honoured whatever the
    /// position settings say, held across the drag, released by the up
    /// event or by leaving proximity.
    #[test]
    fn a_click_the_tablet_driver_performs_is_the_pens() {
        use arcen_input::pen_buttons::{PenButtonAction, PenButtonSettings};
        use arcen_protocol::messages::{PEN_BUTTON_MIDDLE_CLICK, PEN_BUTTON_RIGHT_CLICK};
        let mut mapper = TabletMapper::with_button_map(PenButtonMap {
            settings: PenButtonSettings {
                lower: PenButtonAction::MiddleClick,
                upper: PenButtonAction::Off,
                ..PenButtonSettings::default()
            },
            ..PenButtonMap::default()
        });
        let mut sample = |driver_click, buttons: u16| {
            let mut raw = point(0.0, 0.0, 0.0, buttons);
            raw.driver_click = driver_click;
            mapper
                .on_point(raw, view(), metadata(1))
                .expect("valid point sample maps")
                .buttons
        };
        // The driver's right click (its down event may still carry the side
        // switch's position bit: the driver's meaning wins).
        let down = Some((DriverClick::Right, true));
        assert_eq!(
            sample(down, TabletButtonMask::LOWER_SIDE),
            PEN_BUTTON_RIGHT_CLICK
        );
        assert_eq!(
            sample(None, 0),
            PEN_BUTTON_RIGHT_CLICK,
            "held across a plain sample"
        );
        assert_eq!(sample(Some((DriverClick::Right, false)), 0), 0);
        // With no driver click the position settings apply.
        assert_eq!(
            sample(None, TabletButtonMask::LOWER_SIDE),
            PEN_BUTTON_MIDDLE_CLICK
        );
        assert_eq!(sample(None, TabletButtonMask::UPPER_SIDE), 0);
        assert_eq!(
            sample(Some((DriverClick::Middle, true)), 0),
            PEN_BUTTON_MIDDLE_CLICK
        );
        // Leaving proximity forgets a click the driver never released.
        let _ = mapper.on_proximity(proximity(false, NativeTabletTool::Pen), view(), metadata(2));
        let _ = mapper.on_proximity(proximity(true, NativeTabletTool::Pen), view(), metadata(3));
        let event = mapper
            .on_point(point(0.0, 0.0, 0.0, 0), view(), metadata(4))
            .expect("valid point sample maps");
        assert_eq!(event.buttons, 0);
    }

    #[test]
    fn appkit_window_origin_maps_to_normalized_bottom_left() {
        // AppKit (0,0) is the bottom-left corner of the window; Deck's
        // normalized space keeps mouse's top-left, Y-down convention, so
        // AppKit's bottom-left corner is normalized (0, 1) — max Y.
        let mut mapper = TabletMapper::new();
        let event = mapper
            .on_point(point(0.0, 0.0, 0.1, 0), view(), metadata(1))
            .unwrap();
        assert_eq!(event.x, 0.0);
        assert_eq!(event.y, 1.0);
    }

    #[test]
    fn window_top_right_maps_to_normalized_top_right() {
        let mut mapper = TabletMapper::new();
        let event = mapper
            .on_point(point(1000.0, 500.0, 0.1, 0), view(), metadata(1))
            .unwrap();
        assert_eq!(event.x, 1.0);
        assert_eq!(event.y, 0.0);
    }

    #[test]
    fn out_of_bounds_window_coordinates_are_clamped_not_rejected() {
        let mut mapper = TabletMapper::new();
        let event = mapper
            .on_point(point(-50.0, 9000.0, 0.1, 0), view(), metadata(1))
            .expect("out-of-bounds but finite coordinates still clamp into range");
        assert_eq!(event.x, 0.0);
        assert_eq!(event.y, 0.0);
    }

    #[test]
    fn degenerate_view_size_rejects_the_sample() {
        let mut mapper = TabletMapper::new();
        let degenerate = ViewSize::new(0.0, 0.0);
        assert!(mapper
            .on_point(point(1.0, 1.0, 0.1, 0), degenerate, metadata(1))
            .is_none());
    }

    #[test]
    fn within_window_matches_whole_window_mapping_when_image_rect_fills_it() {
        // `within_window` with a zero-offset image_rect covering the whole
        // window must reproduce exactly the same result as `ViewSize::new`
        // (the simple whole-window case), proving the generalization is
        // behavior-preserving for every existing whole-window test above.
        let whole = ViewSize::new(1000.0, 500.0);
        let letterboxed = ViewSize::within_window(500.0, 0.0, 0.0, 1000.0, 500.0);
        let mut a = TabletMapper::new();
        let mut b = TabletMapper::new();
        let event_a = a.on_point(point(240.0, 360.0, 0.4, 0), whole, metadata(1));
        let event_b = b.on_point(point(240.0, 360.0, 0.4, 0), letterboxed, metadata(1));
        assert_eq!(event_a.map(|e| (e.x, e.y)), event_b.map(|e| (e.x, e.y)));
    }

    #[test]
    fn within_window_maps_through_a_letterboxed_sub_rect() {
        // A 1000x500-point window with a pillarboxed 500x500 video area
        // centered horizontally (image_rect left=250, top=0, 500x500).
        // AppKit (500, 0) is the window's bottom-center — inside the video
        // area at its bottom edge, horizontally centered.
        let mut mapper = TabletMapper::new();
        let view = ViewSize::within_window(500.0, 250.0, 0.0, 500.0, 500.0);
        let event = mapper
            .on_point(point(500.0, 0.0, 0.2, 0), view, metadata(1))
            .expect("point inside the letterboxed image_rect maps");
        assert_eq!(event.x, 0.5);
        assert_eq!(event.y, 1.0);
    }

    #[test]
    fn within_window_clamps_points_outside_the_letterboxed_sub_rect() {
        // AppKit (0, 0) — the window's true bottom-left corner — falls in
        // the left pillarbox bar, outside `image_rect` entirely. It must
        // still clamp into range rather than being rejected: a stylus can
        // physically hover over the letterbox bars.
        let mut mapper = TabletMapper::new();
        let view = ViewSize::within_window(500.0, 250.0, 0.0, 500.0, 500.0);
        let event = mapper
            .on_point(point(0.0, 0.0, 0.2, 0), view, metadata(1))
            .expect("out-of-image_rect but finite coordinates still clamp");
        assert_eq!(event.x, 0.0);
        assert_eq!(event.y, 1.0);
    }

    #[test]
    fn within_window_rejects_non_positive_window_height() {
        let mut mapper = TabletMapper::new();
        let degenerate = ViewSize::within_window(0.0, 0.0, 0.0, 500.0, 500.0);
        assert!(mapper
            .on_point(point(1.0, 1.0, 0.1, 0), degenerate, metadata(1))
            .is_none());
    }

    fn axes(tilt_x: f32, tilt_y: f32, rotation: f32) -> PenEvent {
        let mut sample = point(0.0, 0.0, 0.1, 0);
        sample.tilt_x = tilt_x;
        sample.tilt_y = tilt_y;
        sample.rotation_degrees = rotation;
        TabletMapper::new()
            .on_point(sample, view(), metadata(1))
            .expect("valid point sample maps")
    }

    #[test]
    fn tilt_extremes_map_to_plus_minus_ninety_degrees() {
        assert_eq!(axes(-1.0, 0.0, 0.0).tilt_x_degrees, -90.0);
        assert_eq!(axes(1.0, 0.0, 0.0).tilt_x_degrees, 90.0);
        assert_eq!(axes(0.0, 0.0, 0.0).tilt_x_degrees, 0.0);
    }

    #[test]
    fn appkit_tilt_y_toward_the_top_is_negative_wire_tilt() {
        assert_eq!(axes(0.0, 0.5, 0.0).tilt_y_degrees, -45.0);
        assert_eq!(axes(0.0, -1.0, 0.0).tilt_y_degrees, 90.0);
        assert_eq!(axes(0.0, 0.0, 0.0).tilt_y_degrees, 0.0);
        let mut sample = point(0.0, 0.0, 0.1, 0);
        sample.tilt_y = f32::NAN;
        assert!(TabletMapper::new()
            .on_point(sample, view(), metadata(1))
            .is_none());
    }

    #[test]
    fn tilt_beyond_documented_range_is_clamped() {
        assert_eq!(axes(-2.0, 0.0, 0.0).tilt_x_degrees, -90.0);
        assert_eq!(axes(2.0, 0.0, 0.0).tilt_x_degrees, 90.0);
    }

    #[test]
    fn rotation_wraps_negative_values_into_0_360() {
        assert_eq!(axes(0.0, 0.0, -90.0).rotation_degrees, 270.0);
        assert_eq!(axes(0.0, 0.0, -1.0).rotation_degrees, 359.0);
        assert_eq!(axes(0.0, 0.0, 0.0).rotation_degrees, 0.0);
        assert_eq!(axes(0.0, 0.0, 359.0).rotation_degrees, 359.0);
    }

    #[test]
    fn rotation_wraps_a_full_360_back_to_zero() {
        assert_eq!(axes(0.0, 0.0, 360.0).rotation_degrees, 0.0);
    }

    #[test]
    fn non_finite_pressure_is_rejected_not_synthesized() {
        let mut mapper = TabletMapper::new();
        assert!(mapper
            .on_point(point(0.0, 0.0, f32::NAN, 0), view(), metadata(1))
            .is_none());
    }

    #[test]
    fn non_finite_rotation_is_rejected_not_synthesized() {
        let mut mapper = TabletMapper::new();
        let mut sample = point(0.0, 0.0, 0.1, 0);
        sample.rotation_degrees = f32::INFINITY;
        assert!(mapper.on_point(sample, view(), metadata(1)).is_none());
    }

    #[test]
    fn sequential_samples_preserve_caller_supplied_metadata() {
        let mut mapper = TabletMapper::new();
        let first = mapper
            .on_point(point(0.0, 0.0, 0.1, 0), view(), metadata(7))
            .unwrap();
        let second = mapper
            .on_point(point(0.0, 0.0, 0.2, 0), view(), metadata(8))
            .unwrap();
        assert_eq!(first.metadata.sequence, 7);
        assert_eq!(second.metadata.sequence, 8);
    }
}
