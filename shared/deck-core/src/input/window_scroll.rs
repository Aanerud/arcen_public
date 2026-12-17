// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Portable per-window translation from content movement to region scroll.
//! Window systems supply event units, signed content translation and phases;
//! the same policy serves the root and every secondary window.

use arcen_input::deck_wheel::{RegionScrollFraction, WHEEL_DELTA, WheelAccumulator};
use arcen_input::touchpad::content_translation_to_scroll;
use arcen_input::{ScrollPhase, ScrollUnit};
use arcen_protocol::messages::GestureRouteMsg;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowWheelUnit {
    Point,
    Line,
    Page,
}

/// One window-system event, with content movement right/down in picture
/// points. The caller supplies the picture's host-pixels-per-point scale.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowWheelEvent {
    pub unit: WindowWheelUnit,
    pub content_x: f64,
    pub content_y: f64,
    pub phase: ScrollPhase,
}

/// One region scroll in the declared fixed-point unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionScroll {
    pub dx: i64,
    pub dy: i64,
    pub unit: ScrollUnit,
    pub phase: ScrollPhase,
}

/// Host pixels per picture point; an unproved or empty picture is one to one.
#[must_use]
pub fn host_picture_scale(width_px: Option<f64>, picture_width_points: f64) -> f64 {
    width_px
        .filter(|width| {
            width.is_finite()
                && *width > 0.0
                && picture_width_points.is_finite()
                && picture_width_points > 0.0
        })
        .map_or(1.0, |width| {
            let scale = width / picture_width_points;
            if scale.is_finite() && scale > 0.0 {
                scale
            } else {
                1.0
            }
        })
}

/// Independent wheel and fixed-point fractions for one Deck window.
#[derive(Debug, Clone, Copy, Default)]
pub struct WindowScroll {
    wheel: WheelAccumulator,
    fraction: RegionScrollFraction,
    pixels: bool,
}

impl WindowScroll {
    /// Host facts: the broad high-resolution wheel flag alone never proves
    /// the distinct Pixel route.
    #[must_use]
    pub fn for_host(precise_scroll: bool, pixel_route: GestureRouteMsg) -> Self {
        Self {
            wheel: WheelAccumulator::new(precise_scroll),
            fraction: RegionScrollFraction::new(),
            pixels: precise_scroll && pixel_route.accepted(),
        }
    }

    /// A further window starts with its own empty fractions and the same
    /// negotiated capabilities, never the first window's partial travel.
    #[must_use]
    pub fn fresh(&self) -> Self {
        Self {
            wheel: WheelAccumulator::new(self.wheel.precise_host()),
            fraction: RegionScrollFraction::new(),
            pixels: self.pixels,
        }
    }

    #[must_use]
    pub const fn precise_host(&self) -> bool {
        self.wheel.precise_host()
    }

    /// Focus loss, session reset or topology replacement.
    pub fn clear(&mut self) {
        self.wheel.clear();
        self.fraction.clear();
    }

    /// Converts the ordered events in one frame. Invalid picture scale
    /// leaves an unscaled movement; invalid event values never affect state.
    #[must_use]
    pub fn scrolls(&mut self, events: &[WindowWheelEvent], scale: f64) -> Vec<RegionScroll> {
        events
            .iter()
            .filter_map(|event| self.scroll(*event, scale))
            .collect()
    }

    /// Converts one event atomically and preserves each axis's fractions.
    /// A zero-distance begin/end/cancel remains a phase, not a fake step.
    pub fn scroll(&mut self, event: WindowWheelEvent, scale: f64) -> Option<RegionScroll> {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        if !event.content_x.is_finite() || !event.content_y.is_finite() {
            return None;
        }
        let mut next = *self;
        let fallback = event.unit == WindowWheelUnit::Point && !next.pixels;
        if fallback && event.phase == ScrollPhase::Began {
            next.clear();
        }
        let (x, y) = content_translation_to_scroll(event.content_x, event.content_y);
        let notch = f64::from(WHEEL_DELTA);
        let scroll = match event.unit {
            WindowWheelUnit::Point if next.pixels => {
                WheelAccumulator::pixels(x * scale, y * scale, event.phase)
            }
            WindowWheelUnit::Point => next.wheel.travel_xy(x, y),
            WindowWheelUnit::Line => next.wheel.notches_xy(x * notch, y * notch),
            WindowWheelUnit::Page => next.wheel.notches_xy(x * notch * 10.0, y * notch * 10.0),
        };
        let Some(scroll) = scroll else {
            if fallback && matches!(event.phase, ScrollPhase::Ended | ScrollPhase::Cancelled) {
                next.clear();
            }
            *self = next;
            return None;
        };
        let (dx, dy) = next.fraction.encode(scroll)?;
        if fallback && matches!(event.phase, ScrollPhase::Ended | ScrollPhase::Cancelled) {
            next.clear();
        }
        *self = next;
        if dx == 0 && dy == 0 && matches!(scroll.phase, ScrollPhase::None | ScrollPhase::Changed) {
            return None;
        }
        Some(RegionScroll {
            dx,
            dy,
            unit: scroll.unit.into(),
            phase: scroll.phase,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(unit: WindowWheelUnit, x: f64, y: f64, phase: ScrollPhase) -> WindowWheelEvent {
        WindowWheelEvent {
            unit,
            content_x: x,
            content_y: y,
            phase,
        }
    }

    #[test]
    fn content_direction_scale_and_phase_are_the_same_for_every_window() {
        let mut root = WindowScroll::for_host(true, GestureRouteMsg::Native);
        let mut second = root.fresh();
        let inputs = [
            event(WindowWheelUnit::Point, 2.0, 3.0, ScrollPhase::Began),
            event(WindowWheelUnit::Point, 0.0, 0.0, ScrollPhase::Ended),
        ];
        let expected = vec![
            RegionScroll {
                dx: -480,
                dy: 720,
                unit: ScrollUnit::Pixel,
                phase: ScrollPhase::Began,
            },
            RegionScroll {
                dx: 0,
                dy: 0,
                unit: ScrollUnit::Pixel,
                phase: ScrollPhase::Ended,
            },
        ];
        assert_eq!(root.scrolls(&inputs, 2.0), expected);
        assert_eq!(second.scrolls(&inputs, 2.0), expected);
    }

    #[test]
    fn wheel_fractions_page_units_and_missing_pixel_route_are_distinct() {
        let mut window = WindowScroll::for_host(true, GestureRouteMsg::Refused);
        assert_eq!(
            window.scroll(
                event(WindowWheelUnit::Point, 0.0, 2.0, ScrollPhase::Changed),
                10.0
            ),
            Some(RegionScroll {
                dx: 0,
                dy: 2,
                unit: ScrollUnit::Wheel,
                phase: ScrollPhase::None,
            })
        );
        for _ in 0..3 {
            assert_eq!(
                window.scroll(
                    event(WindowWheelUnit::Line, 0.0, 0.25, ScrollPhase::None),
                    1.0
                ),
                None
            );
        }
        assert_eq!(
            window
                .scroll(
                    event(WindowWheelUnit::Line, 0.0, 0.25, ScrollPhase::None),
                    1.0
                )
                .unwrap()
                .dy,
            120
        );
        assert_eq!(
            window
                .scroll(
                    event(WindowWheelUnit::Page, 0.0, -1.0, ScrollPhase::None),
                    1.0
                )
                .unwrap()
                .dy,
            -1200
        );
    }

    #[test]
    fn rejected_event_and_a_new_window_cannot_move_a_partial_notch() {
        let mut first = WindowScroll::for_host(false, GestureRouteMsg::Unknown);
        let partial = event(WindowWheelUnit::Line, 0.0, 0.6, ScrollPhase::None);
        assert!(first.scroll(partial, 1.0).is_none());
        assert!(
            first
                .scroll(
                    event(WindowWheelUnit::Line, f64::NAN, 1.0, ScrollPhase::None),
                    1.0
                )
                .is_none()
        );
        let mut second = first.fresh();
        assert!(second.scroll(partial, 1.0).is_none());
        assert_eq!(first.scroll(partial, 1.0).unwrap().dy, 120);
        first.clear();
        assert!(first.scroll(partial, 1.0).is_none());
    }

    #[test]
    fn invalid_or_empty_picture_has_no_invented_scale() {
        assert_eq!(
            host_picture_scale(Some(1920.0), 960.0).to_bits(),
            2.0_f64.to_bits()
        );
        for width in [None, Some(0.0), Some(f64::NAN), Some(f64::INFINITY)] {
            assert_eq!(
                host_picture_scale(width, 960.0).to_bits(),
                1.0_f64.to_bits()
            );
        }
        assert_eq!(
            host_picture_scale(Some(1920.0), 0.0).to_bits(),
            1.0_f64.to_bits()
        );
        assert_eq!(
            host_picture_scale(Some(1920.0), f64::NAN).to_bits(),
            1.0_f64.to_bits()
        );
        assert_eq!(
            host_picture_scale(Some(1e308), 1e-308).to_bits(),
            1.0_f64.to_bits()
        );
    }

    #[test]
    fn a_wheel_fallback_never_carries_one_gesture_fraction_into_the_next() {
        let mut window = WindowScroll::for_host(true, GestureRouteMsg::Refused);
        assert!(
            window
                .scroll(
                    event(WindowWheelUnit::Point, 0.0, 0.6, ScrollPhase::Began),
                    1.0,
                )
                .is_none()
        );
        assert!(
            window
                .scroll(
                    event(WindowWheelUnit::Point, 0.0, 0.0, ScrollPhase::Ended),
                    1.0,
                )
                .is_none()
        );
        assert!(
            window
                .scroll(
                    event(WindowWheelUnit::Point, 0.0, 0.6, ScrollPhase::Began),
                    1.0,
                )
                .is_none()
        );
        assert_eq!(
            window
                .scroll(
                    event(WindowWheelUnit::Point, 0.0, 0.4, ScrollPhase::Changed),
                    1.0,
                )
                .unwrap()
                .dy,
            1
        );
    }
}
