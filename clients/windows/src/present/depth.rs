// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Ten bits at the glass are measured, not assumed.
//!
//! A ten-bit swapchain is necessary but not sufficient. DWM composes a
//! windowed swapchain at the desktop's depth unless Windows advanced colour
//! (HDR or Auto Color Management) is on or the swapchain is promoted to
//! independent flip / an overlay plane; and an 8-bit output scans out eight
//! bits whatever DWM composed. This module only maps those native facts onto
//! the shared evidence ([`arcen_deck_core::present::depth`]), which decides
//! the verdict and, with `screens::statistics::output_depth_row`, the
//! wording both Decks use; a fact that is not known stays unknown and is
//! never read as proof. Bit depth never implies HDR.

use super::swapchain::PresentMode;
use arcen_deck_core::present::PresenterPipeline;
use arcen_deck_core::present::depth::{
    OutputDepthEvidence, OutputDepthVerdict, PrecisionPath, PresentedDepth, effective_output_depth,
};

/// How DWM showed the last presents (`DXGI_FRAME_STATISTICS_MEDIA`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompositionPath {
    /// Composed by DWM into the desktop.
    Composed,
    /// Independent flip or a hardware overlay plane: DWM does not touch
    /// the pixels.
    Direct,
    /// Statistics unavailable (DWM reported them disjoint or unsupported).
    Unknown,
}

/// What the presenter and Windows state about the path from swapchain to
/// glass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DepthFacts {
    /// The sink's contract: eight-bit (Auto, Speed) or ten-bit (Grading,
    /// HDR).
    pub pipeline: PresenterPipeline,
    /// The mode presented (its swapchain format); `None` until a picture
    /// has been presented.
    pub mode: Option<PresentMode>,
    /// `IDXGIOutput6::GetDesc1().BitsPerColor` of the window's output;
    /// `None` or zero when it could not be read.
    pub output_bits_per_color: Option<u32>,
    /// `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO`: advanced colour (HDR or
    /// ACM) enabled on the target, when known.
    pub advanced_color_enabled: Option<bool>,
    /// Composition path of the last presents.
    pub composition: CompositionPath,
}

impl DepthFacts {
    /// The shared evidence these facts establish. Direct presentation or
    /// advanced colour preserves ten bits; a composed window with advanced
    /// colour known to be off reduces them; any other mix proves nothing.
    #[must_use]
    pub fn evidence(self) -> OutputDepthEvidence {
        let path = if self.composition == CompositionPath::Direct
            || self.advanced_color_enabled == Some(true)
        {
            PrecisionPath::PreservesTenBits
        } else if self.composition == CompositionPath::Composed
            && self.advanced_color_enabled == Some(false)
        {
            PrecisionPath::ReducesToEightBits
        } else {
            PrecisionPath::Unknown
        };
        OutputDepthEvidence {
            presented: self.mode.map(|mode| {
                if mode == PresentMode::Sdr8 {
                    PresentedDepth::Eight
                } else {
                    PresentedDepth::TenOrMore
                }
            }),
            scanout_bits_per_color: self.output_bits_per_color.filter(|bits| *bits > 0),
            path,
        }
    }

    /// The verdict on what reaches the glass.
    #[must_use]
    pub fn verdict(self) -> OutputDepthVerdict {
        effective_output_depth(self.pipeline, self.evidence())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcen_deck_core::present::depth::{DepthEvidenceGap, DepthReduction};

    fn facts(
        mode: PresentMode,
        bits: Option<u32>,
        advanced: Option<bool>,
        path: CompositionPath,
    ) -> DepthFacts {
        DepthFacts {
            pipeline: if mode == PresentMode::Sdr8 {
                PresenterPipeline::EightBit
            } else {
                PresenterPipeline::TenBit
            },
            mode: Some(mode),
            output_bits_per_color: bits,
            advanced_color_enabled: advanced,
            composition: path,
        }
    }

    #[test]
    fn the_lab_vgpu_is_an_eight_bit_output() {
        // A virtual-GPU display: 8 bpc, advanced colour unsupported.
        let lab = facts(
            PresentMode::Grading10,
            Some(8),
            Some(false),
            CompositionPath::Unknown,
        );
        assert_eq!(
            lab.verdict(),
            OutputDepthVerdict::ReducedToEightBit(DepthReduction::ScanoutBits(8))
        );
        assert!(lab.verdict().warns());
    }

    #[test]
    fn a_ten_bit_panel_needs_advanced_colour_or_a_direct_path() {
        let composed = facts(
            PresentMode::Grading10,
            Some(10),
            Some(false),
            CompositionPath::Composed,
        );
        assert_eq!(
            composed.verdict(),
            OutputDepthVerdict::ReducedToEightBit(DepthReduction::CompositorEightBit)
        );
        let acm = DepthFacts {
            advanced_color_enabled: Some(true),
            ..composed
        };
        assert_eq!(acm.verdict(), OutputDepthVerdict::ProvenTenBit);
        let direct = DepthFacts {
            composition: CompositionPath::Direct,
            ..composed
        };
        assert_eq!(direct.verdict(), OutputDepthVerdict::ProvenTenBit);
    }

    #[test]
    fn unknown_facts_are_unproven_not_reduced_and_not_proven() {
        let composed_unknown_colour = facts(
            PresentMode::Grading10,
            Some(10),
            None,
            CompositionPath::Composed,
        );
        assert_eq!(
            composed_unknown_colour.verdict(),
            OutputDepthVerdict::Unproven(DepthEvidenceGap::Path)
        );
        let no_statistics = facts(
            PresentMode::Grading10,
            Some(10),
            Some(false),
            CompositionPath::Unknown,
        );
        assert_eq!(
            no_statistics.verdict(),
            OutputDepthVerdict::Unproven(DepthEvidenceGap::Path)
        );
        // A zero or absent output depth is unknown, never 8 bits.
        for bits in [None, Some(0)] {
            let unread = facts(
                PresentMode::Grading10,
                bits,
                Some(true),
                CompositionPath::Direct,
            );
            assert_eq!(
                unread.verdict(),
                OutputDepthVerdict::Unproven(DepthEvidenceGap::Scanout)
            );
        }
        let before_first_picture = DepthFacts {
            mode: None,
            ..facts(
                PresentMode::Grading10,
                Some(10),
                Some(true),
                CompositionPath::Direct,
            )
        };
        assert_eq!(
            before_first_picture.verdict(),
            OutputDepthVerdict::Unproven(DepthEvidenceGap::Presenter)
        );
    }

    #[test]
    fn eight_bit_contracts_never_warn() {
        let auto = facts(
            PresentMode::Sdr8,
            Some(8),
            Some(false),
            CompositionPath::Composed,
        );
        assert_eq!(auto.verdict(), OutputDepthVerdict::EightBitContract);
        assert!(!auto.verdict().warns());
    }
}
