// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! Portable verdict on a wide stream's path to the output.
//!
//! A ten-bit surface proves only the presenter. Native adapters independently
//! supply scanout depth and whether their compositor/direct path preserves it.
//! macOS layer format is not proof of compositor or glass precision; Windows
//! Advanced Color and direct presentation are distinct ways to prove its path.

use super::PresenterPipeline;

/// What the currently shown presenter actually renders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentedDepth {
    Eight,
    TenOrMore,
}

/// Evidence about the route from the presenter's surface to scanout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrecisionPath {
    /// The OS proves this path preserves at least ten bits.
    PreservesTenBits,
    /// The OS proves this path reduces the surface to eight bits.
    ReducesToEightBits,
    /// No usable path evidence, not proof of either result.
    Unknown,
}

/// Independent native facts about one window's *current* output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputDepthEvidence {
    /// `None` while no actual presenter has been established.
    pub presented: Option<PresentedDepth>,
    /// Bits per colour of the window's current output; `None` if unreadable.
    pub scanout_bits_per_color: Option<u32>,
    pub path: PrecisionPath,
}

/// Why an actual wide picture is reduced to eight bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepthReduction {
    PresenterEightBit,
    ScanoutBits(u32),
    CompositorEightBit,
}

/// Which missing fact prevents a positive ten-bit claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepthEvidenceGap {
    Presenter,
    Scanout,
    Path,
}

/// Effective output depth, including the distinction between *unknown*
/// and an observed eight-bit result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputDepthVerdict {
    EightBitContract,
    ProvenTenBit,
    ReducedToEightBit(DepthReduction),
    Unproven(DepthEvidenceGap),
}

impl OutputDepthVerdict {
    /// A wide session warns both when reduced and when its output is unproven.
    #[must_use]
    pub const fn warns(self) -> bool {
        matches!(self, Self::ReducedToEightBit(_) | Self::Unproven(_))
    }
}

/// Derives only what the supplied independent facts establish. A ten-bit
/// contract can be Grading SDR or proven PQ HDR; depth never determines transfer.
#[must_use]
pub const fn effective_output_depth(
    contract: PresenterPipeline,
    evidence: OutputDepthEvidence,
) -> OutputDepthVerdict {
    if matches!(contract, PresenterPipeline::EightBit) {
        return OutputDepthVerdict::EightBitContract;
    }
    if matches!(evidence.presented, Some(PresentedDepth::Eight)) {
        return OutputDepthVerdict::ReducedToEightBit(DepthReduction::PresenterEightBit);
    }
    if let Some(bits) = evidence.scanout_bits_per_color
        && bits > 0
        && bits < 10
    {
        return OutputDepthVerdict::ReducedToEightBit(DepthReduction::ScanoutBits(bits));
    }
    if matches!(evidence.path, PrecisionPath::ReducesToEightBits) {
        return OutputDepthVerdict::ReducedToEightBit(DepthReduction::CompositorEightBit);
    }
    if evidence.presented.is_none() {
        return OutputDepthVerdict::Unproven(DepthEvidenceGap::Presenter);
    }
    if !matches!(evidence.scanout_bits_per_color, Some(10..)) {
        return OutputDepthVerdict::Unproven(DepthEvidenceGap::Scanout);
    }
    if !matches!(evidence.path, PrecisionPath::PreservesTenBits) {
        return OutputDepthVerdict::Unproven(DepthEvidenceGap::Path);
    }
    OutputDepthVerdict::ProvenTenBit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_surface_is_not_proof_of_glass_precision() {
        let mac_layer = OutputDepthEvidence {
            presented: Some(PresentedDepth::TenOrMore),
            scanout_bits_per_color: None,
            path: PrecisionPath::Unknown,
        };
        assert_eq!(
            effective_output_depth(PresenterPipeline::TenBit, mac_layer),
            OutputDepthVerdict::Unproven(DepthEvidenceGap::Scanout)
        );
        assert_eq!(
            effective_output_depth(
                PresenterPipeline::TenBit,
                OutputDepthEvidence {
                    scanout_bits_per_color: Some(10),
                    ..mac_layer
                }
            ),
            OutputDepthVerdict::Unproven(DepthEvidenceGap::Path)
        );
        assert!(effective_output_depth(PresenterPipeline::TenBit, mac_layer).warns());
        assert!(!effective_output_depth(PresenterPipeline::EightBit, mac_layer).warns());
    }

    #[test]
    fn known_reduction_and_unknown_are_different_verdicts() {
        let evidence = OutputDepthEvidence {
            presented: Some(PresentedDepth::TenOrMore),
            scanout_bits_per_color: Some(8),
            path: PrecisionPath::Unknown,
        };
        assert_eq!(
            effective_output_depth(PresenterPipeline::TenBit, evidence),
            OutputDepthVerdict::ReducedToEightBit(DepthReduction::ScanoutBits(8))
        );
        assert_eq!(
            effective_output_depth(
                PresenterPipeline::TenBit,
                OutputDepthEvidence {
                    scanout_bits_per_color: Some(0),
                    ..evidence
                }
            ),
            OutputDepthVerdict::Unproven(DepthEvidenceGap::Scanout)
        );
        assert_eq!(
            effective_output_depth(
                PresenterPipeline::TenBit,
                OutputDepthEvidence {
                    presented: Some(PresentedDepth::Eight),
                    ..evidence
                }
            ),
            OutputDepthVerdict::ReducedToEightBit(DepthReduction::PresenterEightBit)
        );
    }

    #[test]
    fn proven_windows_paths_do_not_equate_with_mac_compositor_facts() {
        let composed_without_advanced_color = OutputDepthEvidence {
            presented: Some(PresentedDepth::TenOrMore),
            scanout_bits_per_color: Some(10),
            path: PrecisionPath::ReducesToEightBits,
        };
        assert_eq!(
            effective_output_depth(PresenterPipeline::TenBit, composed_without_advanced_color),
            OutputDepthVerdict::ReducedToEightBit(DepthReduction::CompositorEightBit)
        );
        assert_eq!(
            effective_output_depth(
                PresenterPipeline::TenBit,
                OutputDepthEvidence {
                    path: PrecisionPath::PreservesTenBits,
                    ..composed_without_advanced_color
                }
            ),
            OutputDepthVerdict::ProvenTenBit
        );
        assert_eq!(
            effective_output_depth(
                PresenterPipeline::TenBit,
                OutputDepthEvidence {
                    path: PrecisionPath::Unknown,
                    ..composed_without_advanced_color
                }
            ),
            OutputDepthVerdict::Unproven(DepthEvidenceGap::Path)
        );
    }
}
