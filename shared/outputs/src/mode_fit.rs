// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Which listed display size to try, in order, when the size a Deck asked
//! for cannot be set.
//!
//! A ranking of sizes, nothing else: which sizes are eligible (an even
//! width, the encoder's limits, a padded stream that must not overlap a
//! neighbour) is the caller's; the exact size is tried first, by the caller,
//! never through this ranking; refresh within a size, rotation, timing and
//! what the Deck is told are not decided here.
//!
//! Two orders are in use, named for what they serve ([`FitProfile`]):
//!
//! - [`FitProfile::Calibrated`], for the one display a single-display session
//!   is served on: the score `4 × |ln(aspect ratio)| + |ln(area ratio)|`,
//!   plus [`EXCEEDS_REQUEST_PENALTY`] when either edge is larger than the
//!   request. A smaller score is closer; ties prefer the larger area, then
//!   the smaller width and height. At most [`MAX_ALTERNATIVES`] sizes are
//!   returned ([`ranked_alternatives`]).
//! - [`FitProfile::ShapeThenFit`], for each display of a shown Match My
//!   Layout: the shape first, in whole percent, then a size not larger than
//!   the request, then the nearer area ([`shape_then_fit`]). A larger size
//!   never beats a fitting one of the same shape, so a monitor is not shown
//!   bigger than the Deck's beside its neighbours.
//!
//! They disagree on purpose and are tested side by side: a 1792x1120 request
//! offered 1280x800 and 1920x1200 is served 1920x1200 alone and 1280x800 in
//! a shown layout.

use arcen_media::AppliedSize;

/// The most alternative sizes worth trying.
pub const MAX_ALTERNATIVES: usize = 8;

/// How much worse a size larger than the request is treated.
///
/// A size that fits inside the request can be presented pixel for pixel, so
/// it is preferred while it stays competitive, but a much smaller desktop is
/// worse than a slightly larger one. The value is calibrated so both known
/// cases stay right: it must be under 0.535, so a 1792x1120 request prefers
/// 1920x1200 (score 0.138 + penalty) to 1280x800 (0.673), and over 0.284, so
/// a 3600x2338 request keeps the fitting 2560x1600 over the larger,
/// wronger-shaped 3840x2160. On the score's own scale 0.40 is roughly a 1.5x
/// area difference.
pub const EXCEEDS_REQUEST_PENALTY: f64 = 0.40;

/// Which order a caller ranks listed sizes in; see the module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitProfile {
    /// [`ranked_alternatives`]: the calibrated score.
    Calibrated,
    /// [`shape_then_fit`]: shape, then fitting, then area.
    ShapeThenFit,
}

/// The [`FitProfile::ShapeThenFit`] order of `candidate` for `requested`;
/// smaller is closer. In order: the shapes' difference in whole percent
/// (within 1 % is the same shape), whether either the area is larger than
/// the request's, and the area's distance from the request's.
#[must_use]
pub fn shape_then_fit(requested: AppliedSize, candidate: AppliedSize) -> (u64, bool, u64) {
    let across = u64::from(candidate.width()) * u64::from(requested.height());
    let down = u64::from(requested.width()) * u64::from(candidate.height());
    let shape_cost = across.abs_diff(down) * 100 / down.max(1);
    let (wanted, offered) = (area(requested), area(candidate));
    (shape_cost, offered > wanted, wanted.abs_diff(offered))
}

/// The alternatives to `requested` among `eligible`, closest first: the
/// request itself excluded, each size once, at most [`MAX_ALTERNATIVES`].
#[must_use]
pub fn ranked_alternatives(
    requested: AppliedSize,
    eligible: impl IntoIterator<Item = AppliedSize>,
) -> Vec<AppliedSize> {
    let mut candidates: Vec<AppliedSize> = eligible
        .into_iter()
        .filter(|size| *size != requested)
        .collect();
    candidates.sort_by_key(|size| (size.width(), size.height()));
    candidates.dedup();
    candidates.sort_by(|left, right| {
        score(requested, *left)
            .total_cmp(&score(requested, *right))
            .then_with(|| area(*right).cmp(&area(*left)))
    });
    candidates.truncate(MAX_ALTERNATIVES);
    candidates
}

/// How far `candidate` is from `requested`; smaller is closer.
#[must_use]
pub fn score(requested: AppliedSize, candidate: AppliedSize) -> f64 {
    let penalty = if exceeds(requested, candidate) {
        EXCEEDS_REQUEST_PENALTY
    } else {
        0.0
    };
    shape_and_area(requested, candidate) + penalty
}

/// Whether either edge of `candidate` is larger than the request's.
#[must_use]
pub const fn exceeds(requested: AppliedSize, candidate: AppliedSize) -> bool {
    candidate.width() > requested.width() || candidate.height() > requested.height()
}

fn shape_and_area(requested: AppliedSize, candidate: AppliedSize) -> f64 {
    let (requested_width, requested_height) =
        (f64::from(requested.width()), f64::from(requested.height()));
    let (width, height) = (f64::from(candidate.width()), f64::from(candidate.height()));
    let aspect_error = ((width / height) / (requested_width / requested_height))
        .ln()
        .abs();
    let area_ratio = (width * height) / (requested_width * requested_height);
    aspect_error * 4.0 + area_ratio.ln().abs()
}

fn area(size: AppliedSize) -> u64 {
    u64::from(size.width()) * u64::from(size.height())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(width: u32, height: u32) -> AppliedSize {
        AppliedSize::new(width, height).expect("nonempty size")
    }

    /// A QEMU stdvga host, measured 2026-08-03: a 1792x1120 request served
    /// 1280x800 while the display ran 1920x1200 and offered it.
    #[test]
    fn a_slightly_larger_size_beats_a_much_smaller_one() {
        let listed = [
            size(640, 480),
            size(1024, 768),
            size(1280, 800),
            size(1600, 1200),
            size(1920, 1200),
            size(2560, 1600),
            size(3840, 2160),
        ];
        assert_eq!(
            ranked_alternatives(size(1792, 1120), listed).first(),
            Some(&size(1920, 1200))
        );
    }

    #[test]
    fn a_fitting_size_still_wins_while_it_is_competitive() {
        assert_eq!(
            ranked_alternatives(size(1920, 1200), [size(1680, 1050), size(2560, 1600)]).first(),
            Some(&size(1680, 1050))
        );
        assert_eq!(
            ranked_alternatives(size(3600, 2338), [size(3840, 2160), size(2560, 1600)]).first(),
            Some(&size(2560, 1600))
        );
    }

    #[test]
    fn the_request_is_excluded_each_size_listed_once_and_at_most_eight() {
        let listed = (1..=12)
            .flat_map(|step| [size(640 + step * 160, 480 + step * 90); 2])
            .chain([size(1920, 1080)]);
        let ranked = ranked_alternatives(size(1920, 1080), listed);
        assert_eq!(ranked.len(), MAX_ALTERNATIVES);
        assert!(!ranked.contains(&size(1920, 1080)));
        let mut unique = ranked.clone();
        unique.dedup();
        assert_eq!(unique.len(), ranked.len());
    }

    #[test]
    fn the_order_does_not_depend_on_the_order_listed() {
        let listed = [
            size(1280, 800),
            size(1920, 1200),
            size(1680, 1050),
            size(2560, 1440),
        ];
        let mut reversed = listed;
        reversed.reverse();
        assert_eq!(
            ranked_alternatives(size(1792, 1120), listed),
            ranked_alternatives(size(1792, 1120), reversed)
        );
    }

    #[test]
    fn an_odd_height_is_ranked_as_it_is_never_rounded() {
        let ranked = ranked_alternatives(size(3600, 2338), [size(3600, 2337), size(2560, 1600)]);
        assert_eq!(ranked.first(), Some(&size(3600, 2337)));
    }

    #[test]
    fn nothing_eligible_ranks_nothing() {
        assert!(ranked_alternatives(size(1920, 1080), []).is_empty());
        assert!(ranked_alternatives(size(1920, 1080), [size(1920, 1080)]).is_empty());
    }

    /// The two profiles' known disagreement, kept on purpose: alone, a
    /// 1792x1120 request takes the slightly larger 1920x1200; in a shown
    /// layout it takes the fitting 1280x800 of the same shape.
    #[test]
    fn the_two_profiles_disagree_on_purpose_for_a_same_shaped_pair() {
        let requested = size(1792, 1120);
        let listed = [size(1280, 800), size(1920, 1200)];
        assert_eq!(
            ranked_alternatives(requested, listed).first(),
            Some(&size(1920, 1200))
        );
        assert_eq!(
            listed
                .into_iter()
                .min_by_key(|candidate| shape_then_fit(requested, *candidate)),
            Some(size(1280, 800))
        );
    }

    #[test]
    fn shape_then_fit_orders_shape_then_fitting_then_area() {
        let requested = size(1920, 1080);
        let mut listed = vec![
            size(2560, 1440),
            size(1280, 720),
            size(1600, 900),
            size(1920, 1200),
            size(1366, 768),
        ];
        listed.sort_by_key(|candidate| shape_then_fit(requested, *candidate));
        assert_eq!(
            listed,
            [
                size(1600, 900),
                size(1366, 768),
                size(1280, 720),
                size(2560, 1440),
                size(1920, 1200),
            ],
            "16:9 first (1366x768 is within 1 %), fitting before larger, nearer area first"
        );
        assert_eq!(shape_then_fit(requested, requested), (0, false, 0));
    }

    #[test]
    fn exceeding_the_request_costs_exactly_the_penalty() {
        let requested = size(1792, 1120);
        let larger = size(1920, 1200);
        assert!(exceeds(requested, larger));
        assert!(!exceeds(requested, size(1280, 800)));
        assert!(
            (score(requested, larger)
                - shape_and_area(requested, larger)
                - EXCEEDS_REQUEST_PENALTY)
                .abs()
                < 1e-9
        );
    }
}
