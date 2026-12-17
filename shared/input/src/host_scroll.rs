// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! One host scroll conversion for both the single-display and region wires.
//! Pixel wheel fallback carries one high-resolution wheel unit per logical
//! content pixel, not one notch per pixel. Native Pixel leaves fixed-point
//! pixel travel untouched. OS-specific axis, detent and injection policy stays
//! in the Pier.

use arcen_protocol::messages::{GestureRouteMsg, MouseScrollMsg};

use crate::deck_wheel::{RegionScrollFraction, WheelScroll};
use crate::{ScrollPhase, ScrollUnit};

/// What a Pier must inject; a Pixel route can never silently become wheel
/// injection without an explicit `Emulated` capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostScroll {
    /// Signed high-resolution wheel units (120 per notch). `source` says
    /// whether the message was a notch, native wheel, or Pixel fallback.
    Wheel {
        horizontal: i64,
        vertical: i64,
        source: ScrollUnit,
        phase: ScrollPhase,
    },
    /// Signed fixed-point logical content pixels (120 units per pixel).
    NativePixels {
        horizontal: i64,
        vertical: i64,
        phase: ScrollPhase,
    },
}

impl HostScroll {
    #[must_use]
    pub const fn is_still(self) -> bool {
        match self {
            Self::Wheel {
                horizontal,
                vertical,
                ..
            }
            | Self::NativePixels {
                horizontal,
                vertical,
                ..
            } => horizontal == 0 && vertical == 0,
        }
    }

    #[must_use]
    pub const fn phase(self) -> ScrollPhase {
        match self {
            Self::Wheel { phase, .. } | Self::NativePixels { phase, .. } => phase,
        }
    }
}

/// A refused route or a malformed/out-of-range input sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostScrollError {
    InvalidDelta,
    PixelRouteUnavailable(GestureRouteMsg),
}

impl std::fmt::Display for HostScrollError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidDelta => formatter.write_str("scroll delta is non-finite or out of range"),
            Self::PixelRouteUnavailable(route) => write!(
                formatter,
                "pixel scroll route is {route:?}; native or emulated capability is required"
            ),
        }
    }
}

impl std::error::Error for HostScrollError {}

/// Per-session host scroll state. Each axis retains less than one pixel of
/// fallback travel. Reversals cancel that fraction. A new gesture, ended or
/// cancelled gesture, route/unit switch, focus loss or region/topology change
/// clears it. Rejected samples leave *all* prior state untouched.
#[derive(Debug, Clone, Default)]
pub struct HostScrollTranslator {
    single: RegionScrollFraction,
    pixel_remainder: [i64; 2],
    source: Option<(ScrollUnit, GestureRouteMsg)>,
}

impl HostScrollTranslator {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// A single-display `mouse_scroll`: encode its f64 deltas as bounded
    /// region units, then use exactly the same conversion as region input.
    ///
    /// # Errors
    ///
    /// A refused Pixel route or invalid two-axis input leaves state unchanged.
    pub fn single(
        &mut self,
        message: &MouseScrollMsg,
        pixel_route: GestureRouteMsg,
    ) -> Result<HostScroll, HostScrollError> {
        let unit = message.unit.into();
        let phase = message.phase.into();
        Self::check_route(unit, pixel_route)?;
        let mut next = self.clone();
        if phase == ScrollPhase::Began {
            next.clear();
        }
        next.clear_single_on_pixel_route_change(unit, pixel_route);
        let (horizontal, vertical) = next
            .single
            .encode(WheelScroll {
                dx: message.dx,
                dy: message.dy,
                unit: message.unit,
                phase,
            })
            .ok_or(HostScrollError::InvalidDelta)?;
        let output = next.convert(unit, phase, horizontal, vertical, pixel_route);
        *self = next;
        Ok(output)
    }

    /// A `region_pointer_scroll`, already expressed in the declared
    /// fixed-point region units. This route shares the single path's
    /// per-axis fraction and lifecycle, but not its f64 encoding.
    ///
    /// # Errors
    ///
    /// A refused Pixel route or out-of-range two-axis input leaves state
    /// unchanged.
    pub fn region(
        &mut self,
        unit: ScrollUnit,
        phase: ScrollPhase,
        horizontal: i64,
        vertical: i64,
        pixel_route: GestureRouteMsg,
    ) -> Result<HostScroll, HostScrollError> {
        Self::check_route(unit, pixel_route)?;
        if [horizontal, vertical]
            .iter()
            .any(|value| i32::try_from(*value).is_err())
        {
            return Err(HostScrollError::InvalidDelta);
        }
        let mut next = self.clone();
        if phase == ScrollPhase::Began {
            next.clear();
        }
        next.clear_single_on_pixel_route_change(unit, pixel_route);
        let output = next.convert(unit, phase, horizontal, vertical, pixel_route);
        *self = next;
        Ok(output)
    }

    fn check_route(unit: ScrollUnit, route: GestureRouteMsg) -> Result<(), HostScrollError> {
        if unit == ScrollUnit::Pixel && !route.accepted() {
            Err(HostScrollError::PixelRouteUnavailable(route))
        } else {
            Ok(())
        }
    }

    fn clear_single_on_pixel_route_change(&mut self, unit: ScrollUnit, route: GestureRouteMsg) {
        if unit == ScrollUnit::Pixel
            && self
                .source
                .is_some_and(|(previous, old)| previous == unit && old != route)
        {
            self.single.clear();
        }
    }

    fn convert(
        &mut self,
        unit: ScrollUnit,
        phase: ScrollPhase,
        horizontal: i64,
        vertical: i64,
        pixel_route: GestureRouteMsg,
    ) -> HostScroll {
        let route = if unit == ScrollUnit::Pixel {
            pixel_route
        } else {
            GestureRouteMsg::Unknown
        };
        if self.source != Some((unit, route)) {
            self.pixel_remainder = [0; 2];
        }
        self.source = Some((unit, route));
        let output = match (unit, route) {
            (ScrollUnit::Pixel, GestureRouteMsg::Native) => HostScroll::NativePixels {
                horizontal,
                vertical,
                phase,
            },
            (ScrollUnit::Pixel, GestureRouteMsg::Emulated) => HostScroll::Wheel {
                horizontal: pixel_wheel_units(&mut self.pixel_remainder[0], horizontal),
                vertical: pixel_wheel_units(&mut self.pixel_remainder[1], vertical),
                source: unit,
                phase,
            },
            _ => HostScroll::Wheel {
                horizontal,
                vertical,
                source: unit,
                phase,
            },
        };
        if matches!(phase, ScrollPhase::Ended | ScrollPhase::Cancelled) {
            self.clear();
        }
        output
    }
}

fn pixel_wheel_units(remainder: &mut i64, fixed_pixels: i64) -> i64 {
    let total = *remainder + fixed_pixels;
    *remainder = total % 120;
    total / 120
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

    fn wheel(travel: HostScroll) -> (i64, i64) {
        match travel {
            HostScroll::Wheel {
                horizontal,
                vertical,
                ..
            } => (horizontal, vertical),
            other => panic!("expected wheel fallback: {other:?}"),
        }
    }

    #[test]
    fn wheel_notch_wheel_fraction_and_pixel_fallback_have_distinct_scales() {
        let mut host = HostScrollTranslator::new();
        assert_eq!(
            wheel(
                host.single(
                    &single(ScrollUnitMsg::Line, ScrollPhaseMsg::None, 0.0, 1.0),
                    GestureRouteMsg::Unknown
                )
                .unwrap()
            ),
            (0, 120)
        );
        assert_eq!(
            wheel(
                host.single(
                    &single(ScrollUnitMsg::Wheel, ScrollPhaseMsg::None, -30.0, 45.0),
                    GestureRouteMsg::Refused
                )
                .unwrap()
            ),
            (-30, 45)
        );
        assert_eq!(
            wheel(
                host.single(
                    &single(ScrollUnitMsg::Pixel, ScrollPhaseMsg::None, -2.0, 3.0),
                    GestureRouteMsg::Emulated
                )
                .unwrap()
            ),
            (-2, 3)
        );
        assert_eq!(
            wheel(
                host.single(
                    &single(ScrollUnitMsg::Line, ScrollPhaseMsg::None, 0.0, -0.5),
                    GestureRouteMsg::Refused,
                )
                .unwrap()
            ),
            (0, -60)
        );
    }

    #[test]
    fn native_pixels_do_not_pass_through_a_wheel_injector() {
        let mut host = HostScrollTranslator::new();
        assert_eq!(
            host.region(
                ScrollUnit::Pixel,
                ScrollPhase::Began,
                -240,
                360,
                GestureRouteMsg::Native
            ),
            Ok(HostScroll::NativePixels {
                horizontal: -240,
                vertical: 360,
                phase: ScrollPhase::Began
            })
        );
        assert!(
            host.region(
                ScrollUnit::Pixel,
                ScrollPhase::Ended,
                0,
                0,
                GestureRouteMsg::Native
            )
            .unwrap()
            .is_still()
        );
        for route in [GestureRouteMsg::Unknown, GestureRouteMsg::Refused] {
            assert_eq!(
                host.region(ScrollUnit::Pixel, ScrollPhase::None, 120, 0, route),
                Err(HostScrollError::PixelRouteUnavailable(route))
            );
        }
    }

    #[test]
    fn one_display_and_region_produce_the_same_fractional_totals() {
        let mut legacy = HostScrollTranslator::new();
        let mut region = HostScrollTranslator::new();
        let samples = [(0.25, -0.75); 10];
        let mut legacy_total = (0, 0);
        let mut region_total = (0, 0);
        for (x, y) in samples {
            let a = wheel(
                legacy
                    .single(
                        &single(ScrollUnitMsg::Pixel, ScrollPhaseMsg::Changed, x, y),
                        GestureRouteMsg::Emulated,
                    )
                    .unwrap(),
            );
            let b = wheel(
                region
                    .region(
                        ScrollUnit::Pixel,
                        ScrollPhase::Changed,
                        30,
                        -90,
                        GestureRouteMsg::Emulated,
                    )
                    .unwrap(),
            );
            legacy_total.0 += a.0;
            legacy_total.1 += a.1;
            region_total.0 += b.0;
            region_total.1 += b.1;
        }

        assert_eq!(legacy_total, (2, -7));
        assert_eq!(legacy_total, region_total);
    }

    #[test]
    fn windows_partition_sizes_and_fractional_wheel_steps_conserve_totals() {
        let mut whole = HostScrollTranslator::new();
        let expected = wheel(
            whole
                .region(
                    ScrollUnit::Pixel,
                    ScrollPhase::None,
                    1200,
                    -1200,
                    GestureRouteMsg::Emulated,
                )
                .unwrap(),
        );
        assert_eq!(expected, (10, -10));
        for piece in [1_i64, 7, 30, 119, 400] {
            let mut translator = HostScrollTranslator::new();
            let (mut remaining, mut total) = (1200_i64, (0, 0));
            while remaining != 0 {
                let part = piece.min(remaining);
                let (x, y) = wheel(
                    translator
                        .region(
                            ScrollUnit::Pixel,
                            ScrollPhase::None,
                            part,
                            -part,
                            GestureRouteMsg::Emulated,
                        )
                        .unwrap(),
                );
                total.0 += x;
                total.1 += y;
                remaining -= part;
            }
            assert_eq!(total, expected, "partition {piece}");
        }
        let mut translator = HostScrollTranslator::new();
        for _ in 0..3 {
            assert_eq!(
                wheel(
                    translator
                        .single(
                            &single(ScrollUnitMsg::Pixel, ScrollPhaseMsg::None, 0.0, -0.25),
                            GestureRouteMsg::Emulated,
                        )
                        .unwrap()
                ),
                (0, 0)
            );
        }
        assert_eq!(
            wheel(
                translator
                    .single(
                        &single(ScrollUnitMsg::Pixel, ScrollPhaseMsg::None, 0.0, -0.25),
                        GestureRouteMsg::Emulated,
                    )
                    .unwrap()
            ),
            (0, -1)
        );
    }

    #[test]
    fn reversals_phase_boundaries_and_route_switches_reset_only_as_declared() {
        let mut host = HostScrollTranslator::new();
        let mut send = |phase, dy| {
            wheel(
                host.single(
                    &single(ScrollUnitMsg::Pixel, phase, 0.0, dy),
                    GestureRouteMsg::Emulated,
                )
                .unwrap(),
            )
            .1
        };
        assert_eq!(send(ScrollPhaseMsg::Began, 0.0), 0);
        assert_eq!(send(ScrollPhaseMsg::Changed, 0.4), 0);
        assert_eq!(send(ScrollPhaseMsg::Changed, -0.1), 0);
        assert_eq!(send(ScrollPhaseMsg::Changed, 0.8), 1);
        assert_eq!(send(ScrollPhaseMsg::Ended, 0.0), 0);
        assert_eq!(send(ScrollPhaseMsg::Began, 0.5), 0);
        assert_eq!(send(ScrollPhaseMsg::Changed, 0.5), 1);
        assert_eq!(send(ScrollPhaseMsg::Cancelled, 0.0), 0);
        assert_eq!(send(ScrollPhaseMsg::Changed, 0.5), 0);
        drop(send);
        host.clear();
        assert_eq!(
            wheel(
                host.region(
                    ScrollUnit::Pixel,
                    ScrollPhase::Changed,
                    60,
                    0,
                    GestureRouteMsg::Emulated
                )
                .unwrap()
            ),
            (0, 0)
        );
        assert!(matches!(
            host.region(
                ScrollUnit::Pixel,
                ScrollPhase::Changed,
                60,
                0,
                GestureRouteMsg::Native
            ),
            Ok(HostScroll::NativePixels { .. })
        ));
        assert_eq!(
            wheel(
                host.region(
                    ScrollUnit::Pixel,
                    ScrollPhase::Changed,
                    60,
                    0,
                    GestureRouteMsg::Emulated
                )
                .unwrap()
            ),
            (0, 0),
            "native route cannot leak a previous fallback fraction"
        );
    }

    #[test]
    fn malformed_or_refused_samples_cannot_poison_either_axis() {
        let mut host = HostScrollTranslator::new();
        let sample = |x, y| single(ScrollUnitMsg::Pixel, ScrollPhaseMsg::Changed, x, y);
        assert_eq!(
            wheel(
                host.single(&sample(0.5, 0.25), GestureRouteMsg::Emulated)
                    .unwrap()
            ),
            (0, 0)
        );
        for bad in [
            sample(f64::NAN, 1.0),
            sample(1.0, f64::INFINITY),
            sample(f64::MAX, 1.0),
        ] {
            assert_eq!(
                host.single(&bad, GestureRouteMsg::Emulated),
                Err(HostScrollError::InvalidDelta)
            );
        }
        assert_eq!(
            host.region(
                ScrollUnit::Pixel,
                ScrollPhase::Began,
                0,
                0,
                GestureRouteMsg::Refused
            ),
            Err(HostScrollError::PixelRouteUnavailable(
                GestureRouteMsg::Refused
            ))
        );
        assert_eq!(
            host.region(
                ScrollUnit::Pixel,
                ScrollPhase::Changed,
                i64::MAX,
                0,
                GestureRouteMsg::Emulated
            ),
            Err(HostScrollError::InvalidDelta)
        );
        assert_eq!(
            wheel(
                host.single(&sample(0.75, 0.8), GestureRouteMsg::Emulated)
                    .unwrap()
            ),
            (1, 1)
        );
    }

    #[test]
    fn single_pixel_route_change_cannot_carry_subunit_fraction_into_native_pixel() {
        let mut host = HostScrollTranslator::new();
        let sample = |dy, phase| single(ScrollUnitMsg::Pixel, phase, 0.0, dy);
        assert_eq!(
            wheel(
                host.single(
                    &sample(0.005, ScrollPhaseMsg::Changed),
                    GestureRouteMsg::Emulated
                )
                .unwrap()
            ),
            (0, 0),
        );
        assert_eq!(
            host.single(
                &sample(0.005, ScrollPhaseMsg::Changed),
                GestureRouteMsg::Native
            ),
            Ok(HostScroll::NativePixels {
                horizontal: 0,
                vertical: 0,
                phase: ScrollPhase::Changed,
            }),
            "two 0.6-fixed-unit samples on different routes must not combine"
        );
        assert_eq!(
            host.single(
                &sample(f64::NAN, ScrollPhaseMsg::Began),
                GestureRouteMsg::Emulated
            ),
            Err(HostScrollError::InvalidDelta)
        );
        assert_eq!(
            wheel(
                host.single(
                    &sample(0.005, ScrollPhaseMsg::Changed),
                    GestureRouteMsg::Emulated
                )
                .unwrap()
            ),
            (0, 0),
        );
        host.clear();
        assert_eq!(
            wheel(
                host.single(
                    &sample(0.005, ScrollPhaseMsg::Changed),
                    GestureRouteMsg::Emulated
                )
                .unwrap()
            ),
            (0, 0),
        );
        assert!(matches!(
            host.region(
                ScrollUnit::Pixel,
                ScrollPhase::Changed,
                0,
                0,
                GestureRouteMsg::Native
            ),
            Ok(HostScroll::NativePixels { .. })
        ));
        assert_eq!(
            host.single(
                &sample(0.005, ScrollPhaseMsg::Changed),
                GestureRouteMsg::Native
            ),
            Ok(HostScroll::NativePixels {
                horizontal: 0,
                vertical: 0,
                phase: ScrollPhase::Changed,
            }),
        );
    }
}
