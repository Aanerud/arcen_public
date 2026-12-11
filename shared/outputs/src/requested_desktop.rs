// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The desktop a Deck asked for, kept apart from the mode a display can
//! show and the picture a Pier will capture.
//!
//! Pure classification and arithmetic, the same on every Pier: whether a
//! request names a size ([`RequestedDesktop`]), whether a size is inside a
//! Pier's limits ([`validate_size`] with that Pier's own [`SizeLimits`]),
//! whether the display a Pier already has serves the request
//! ([`choose_display`]), and the capture size that keeps the desktop's
//! shape and never scales up ([`RequestedDesktop::fit_capture`]). Which
//! fields a request is read from, a Pier's own alignment (the Linux
//! NV-CONTROL route's width to four), creating or changing a display, and
//! encoder budgets stay with the Pier.

use arcen_media::PhysicalSize;

use crate::display_truth::{ModeTruth, mode_already_serves};

/// What a Deck asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestedDesktop {
    /// The Deck named nothing usable, so the host's own geometry stands.
    HostChoice,
    /// The Deck named this size.
    Exact(PhysicalSize),
}

impl RequestedDesktop {
    /// A request read from the legacy auth fields: a zero edge means the
    /// Deck enumerated no display, and an edge above `max_edge` is not a
    /// size to serve; both leave the choice to the host rather than refuse.
    #[must_use]
    pub fn from_legacy_ceiling(width: u32, height: u32, max_edge: u32) -> Self {
        if width > max_edge || height > max_edge {
            return Self::HostChoice;
        }
        match PhysicalSize::new(width, height) {
            Ok(size) => Self::Exact(size),
            Err(_) => Self::HostChoice,
        }
    }

    /// The size asked for, when one was.
    #[must_use]
    pub const fn size(self) -> Option<(u32, u32)> {
        match self {
            Self::Exact(size) => Some((size.width(), size.height())),
            Self::HostChoice => None,
        }
    }

    /// The size to capture a desktop of `observed` at: the request sets a
    /// ceiling and the desktop its shape. Never larger than the desktop,
    /// the desktop's own aspect, each edge rounded to even pixels and at
    /// least two (chroma siting is two pixels). The desktop as it is for
    /// [`RequestedDesktop::HostChoice`] or an observed zero edge.
    #[must_use]
    pub fn fit_capture(self, observed: (u32, u32)) -> (u32, u32) {
        let (host_width, host_height) = observed;
        let Self::Exact(size) = self else {
            return observed;
        };
        if host_width == 0 || host_height == 0 {
            return observed;
        }
        let fit = (f64::from(size.width()) / f64::from(host_width))
            .min(f64::from(size.height()) / f64::from(host_height))
            .min(1.0);
        if fit <= 0.0 {
            return observed;
        }
        let scaled = |edge: u32| -> u32 {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "fit is in (0, 1], so the product is within the edge's own range"
            )]
            let value = (f64::from(edge) * fit).round() as u32;
            value.max(2) & !1
        };
        (scaled(host_width), scaled(host_height))
    }
}

/// Which edges must be even.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AxisAlignment {
    Any,
    /// An even width (a native encoder's row pitch); any height.
    EvenWidth,
    EvenBoth,
}

/// The sizes a Pier route can drive, inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeLimits {
    pub min_width: u32,
    pub min_height: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub alignment: AxisAlignment,
}

impl SizeLimits {
    /// 320x240 through 16384x8640, the range the Linux NV-CONTROL and the
    /// Windows single-display routes share.
    #[must_use]
    pub const fn desktop(alignment: AxisAlignment) -> Self {
        Self {
            min_width: 320,
            min_height: 240,
            max_width: 16_384,
            max_height: 8_640,
            alignment,
        }
    }
}

/// Why a size is outside a route's limits, in the order they are checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeError {
    TooSmall,
    TooLarge,
    OddWidth,
    OddHeight,
}

/// Whether `width`x`height` is inside `limits`.
///
/// # Errors
///
/// [`SizeError`]: below the minimum first, then above the maximum, then an
/// odd edge the alignment forbids.
pub fn validate_size(
    width: u32,
    height: u32,
    limits: SizeLimits,
) -> Result<PhysicalSize, SizeError> {
    if width < limits.min_width || height < limits.min_height {
        return Err(SizeError::TooSmall);
    }
    if width > limits.max_width || height > limits.max_height {
        return Err(SizeError::TooLarge);
    }
    let even_width = matches!(
        limits.alignment,
        AxisAlignment::EvenWidth | AxisAlignment::EvenBoth
    );
    if even_width && width % 2 != 0 {
        return Err(SizeError::OddWidth);
    }
    if limits.alignment == AxisAlignment::EvenBoth && height % 2 != 0 {
        return Err(SizeError::OddHeight);
    }
    PhysicalSize::new(width, height).map_err(|_| SizeError::TooSmall)
}

/// Whether a Pier keeps the display it has or arranges one for the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayChoice {
    KeepCurrent,
    Arrange(PhysicalSize),
}

/// Keep the display a Pier already has when it shows the size asked for now
/// (its current mode, never a mode it merely lists; refresh not compared)
/// and can show the panel asked for (`can_serve_panel`: SDR, or HDR with
/// headroom measured); otherwise arrange one of the requested size. A
/// [`RequestedDesktop::HostChoice`] keeps what there is.
#[must_use]
pub fn choose_display(
    ask: RequestedDesktop,
    current: (u32, u32),
    can_serve_panel: bool,
) -> DisplayChoice {
    let RequestedDesktop::Exact(size) = ask else {
        return DisplayChoice::KeepCurrent;
    };
    if can_serve_panel
        && mode_already_serves(
            ModeTruth::at_hz(size.width(), size.height(), 0),
            ModeTruth::at_hz(current.0, current.1, 0),
            false,
        )
    {
        DisplayChoice::KeepCurrent
    } else {
        DisplayChoice::Arrange(size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exact(width: u32, height: u32) -> RequestedDesktop {
        RequestedDesktop::Exact(PhysicalSize::new(width, height).expect("size"))
    }

    #[test]
    fn a_zero_or_absurd_edge_leaves_the_choice_to_the_host() {
        assert_eq!(
            RequestedDesktop::from_legacy_ceiling(0, 1080, 16_384),
            RequestedDesktop::HostChoice
        );
        assert_eq!(
            RequestedDesktop::from_legacy_ceiling(1920, 0, 16_384),
            RequestedDesktop::HostChoice
        );
        assert_eq!(
            RequestedDesktop::from_legacy_ceiling(16_385, 1080, 16_384),
            RequestedDesktop::HostChoice
        );
        assert_eq!(
            RequestedDesktop::from_legacy_ceiling(16_384, 16_384, 16_384),
            exact(16_384, 16_384)
        );
    }

    #[test]
    fn the_capture_keeps_the_desktops_shape_and_never_scales_up() {
        assert_eq!(exact(1920, 1200).fit_capture((2560, 1440)), (1920, 1080));
        assert_eq!(exact(2560, 1440).fit_capture((1920, 1080)), (1920, 1080));
        assert_eq!(exact(3600, 2338).fit_capture((1800, 1169)), (1800, 1168));
        assert_eq!(
            RequestedDesktop::HostChoice.fit_capture((1801, 1169)),
            (1801, 1169)
        );
        assert_eq!(exact(1920, 1080).fit_capture((0, 0)), (0, 0));
        // A one-pixel ask still fits to two: "never exceeds" is not a rule
        // of the smallest sizes.
        assert_eq!(exact(1, 1).fit_capture((1920, 1080)), (2, 2));
    }

    #[test]
    fn limits_are_checked_in_order_with_each_routes_alignment() {
        let both = SizeLimits::desktop(AxisAlignment::EvenBoth);
        let width = SizeLimits::desktop(AxisAlignment::EvenWidth);
        assert_eq!(validate_size(318, 240, both), Err(SizeError::TooSmall));
        assert_eq!(validate_size(16_386, 1080, both), Err(SizeError::TooLarge));
        assert_eq!(validate_size(1367, 768, both), Err(SizeError::OddWidth));
        assert_eq!(validate_size(1366, 767, both), Err(SizeError::OddHeight));
        assert!(validate_size(1366, 767, width).is_ok());
        assert_eq!(validate_size(1367, 767, width), Err(SizeError::OddWidth));
        assert!(validate_size(1367, 767, SizeLimits::desktop(AxisAlignment::Any)).is_ok());
    }

    #[test]
    fn the_current_display_is_kept_only_when_it_shows_the_size_and_the_panel() {
        assert_eq!(
            choose_display(exact(1920, 1080), (1920, 1080), true),
            DisplayChoice::KeepCurrent
        );
        let wanted = PhysicalSize::new(1920, 1080).expect("size");
        assert_eq!(
            choose_display(exact(1920, 1080), (1920, 1080), false),
            DisplayChoice::Arrange(wanted)
        );
        assert_eq!(
            choose_display(exact(1920, 1080), (2560, 1440), true),
            DisplayChoice::Arrange(wanted)
        );
        assert_eq!(
            choose_display(RequestedDesktop::HostChoice, (2560, 1440), false),
            DisplayChoice::KeepCurrent
        );
    }
}
