// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS
//! The largest picture a Deck decodes, before it asks a decoder for surfaces
//! or allocates a copy (#715, R5-18).
//!
//! A picture's size comes from the Pier's own sequence header (an SPS or an
//! AV1 sequence header), so a Deck that sized its surfaces and its RGBA copy
//! from it alone let the sender choose how much native and process memory
//! one frame takes. The budget is the highest level of every codec a Deck
//! decodes: H.264 level 6.2 (`MaxFS` 139,264 macroblocks), HEVC level 6.2
//! (`MaxLumaPs`) and AV1 level 6.3 (`MaxPicSize`) all stop at 35,651,584
//! luma samples, one 8192x4352 picture. No Pier encodes more; NVENC and
//! `VideoToolbox` stop at 8192 on an edge. The longest edge follows HEVC's
//! level rule, `sqrt(MaxLumaPs * 8)`.

use std::fmt::{Display, Formatter};

/// Most luma samples one decoded picture may carry.
pub const MAX_DECODED_PICTURE_PIXELS: u64 = 35_651_584;

/// Longest edge a decoded picture may have.
pub const MAX_DECODED_PICTURE_EDGE: u64 = 16_888;

/// Why a coded or decoded picture size is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodedPictureError {
    /// A zero or negative edge.
    Empty { width: i64, height: i64 },
    /// More than [`MAX_DECODED_PICTURE_EDGE`] on an edge or
    /// [`MAX_DECODED_PICTURE_PIXELS`] in all.
    TooLarge { width: i64, height: i64 },
}

impl Display for DecodedPictureError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty { width, height } => {
                write!(formatter, "the stream's picture is {width}x{height}")
            }
            Self::TooLarge { width, height } => write!(
                formatter,
                "the stream's {width}x{height} picture exceeds the decoded-picture budget \
                 ({MAX_DECODED_PICTURE_PIXELS} pixels, {MAX_DECODED_PICTURE_EDGE} on an edge)"
            ),
        }
    }
}

impl std::error::Error for DecodedPictureError {}

/// Admits a `width`x`height` picture, as a decoder or a format description
/// reports it, before anything is allocated for it.
///
/// # Errors
///
/// [`DecodedPictureError`] for an empty or over-budget picture.
pub fn admit_decoded_picture(
    width: impl Into<i64>,
    height: impl Into<i64>,
) -> Result<(), DecodedPictureError> {
    let (width, height) = (width.into(), height.into());
    let (Ok(w), Ok(h)) = (u64::try_from(width), u64::try_from(height)) else {
        return Err(DecodedPictureError::Empty { width, height });
    };
    if w == 0 || h == 0 {
        return Err(DecodedPictureError::Empty { width, height });
    }
    if w > MAX_DECODED_PICTURE_EDGE
        || h > MAX_DECODED_PICTURE_EDGE
        || w.saturating_mul(h) > MAX_DECODED_PICTURE_PIXELS
    {
        return Err(DecodedPictureError::TooLarge { width, height });
    }
    Ok(())
}

/// Bytes of a tightly packed four-byte-per-pixel (RGBA) copy of an admitted
/// picture.
///
/// # Errors
///
/// [`DecodedPictureError`] when the picture is not admitted.
pub fn decoded_rgba_bytes(width: usize, height: usize) -> Result<usize, DecodedPictureError> {
    let as_i64 = |edge: usize| i64::try_from(edge).unwrap_or(i64::MAX);
    admit_decoded_picture(as_i64(width), as_i64(height))?;
    // Admitted: at most 35,651,584 pixels, so four bytes each fit any usize
    // of 32 bits or more.
    Ok(width * height * 4)
}

/// How far a coded picture may exceed its stream's negotiated size on an
/// edge: the largest codec block (an HEVC coding tree block or an AV1
/// superblock, 64 luma samples), which also covers the even padding and the
/// conformance cropping a Pier adds.
pub const CODED_ALIGNMENT_SLACK: u32 = 64;

/// Why a stream's picture is refused before a decoder allocates for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamPictureError {
    /// Outside the decoded-picture budget.
    Picture(DecodedPictureError),
    /// Larger than the picture the Pier negotiated for the stream.
    BeyondStream {
        width: u32,
        height: u32,
        stream_width: u32,
        stream_height: u32,
    },
}

impl Display for StreamPictureError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Picture(error) => error.fmt(formatter),
            Self::BeyondStream {
                width,
                height,
                stream_width,
                stream_height,
            } => write!(
                formatter,
                "the stream's {width}x{height} picture exceeds the {stream_width}x{stream_height} \
                 the Pier negotiated for it"
            ),
        }
    }
}

impl std::error::Error for StreamPictureError {}

/// Admits a stream's coded picture (its decoder surfaces' size, from the
/// Pier's own parameter set) before a decoder is created or replaced for it
/// (#715, R6-04): within the decoded-picture budget, and, when the Deck
/// knows the picture the Pier negotiated for the stream (`stream`, as
/// `VideoDecoderBackend::set_stream_geometry` gives it), within that size
/// plus [`CODED_ALIGNMENT_SLACK`] on each edge. A Pier that changes formats
/// mid-stream is admitted again each time, so a legitimate resize within the
/// negotiated size goes on and a larger one is refused.
///
/// # Errors
///
/// [`StreamPictureError`].
pub fn admit_stream_picture(
    coded_width: u32,
    coded_height: u32,
    stream: Option<(u32, u32)>,
) -> Result<(), StreamPictureError> {
    admit_decoded_picture(coded_width, coded_height).map_err(StreamPictureError::Picture)?;
    if let Some((stream_width, stream_height)) = stream
        && (coded_width > stream_width.saturating_add(CODED_ALIGNMENT_SLACK)
            || coded_height > stream_height.saturating_add(CODED_ALIGNMENT_SLACK))
    {
        return Err(StreamPictureError::BeyondStream {
            width: coded_width,
            height: coded_height,
            stream_width,
            stream_height,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_is_admitted_within_its_stream_and_one_block_of_alignment() {
        // A 1920x1080 stream codes 1920x1088 (H.264) or 1920x1152 (HEVC,
        // 64-sample blocks); an odd 1919x1079 monitor is padded to even.
        for (coded, stream) in [
            ((1920, 1088), (1920, 1080)),
            ((1920, 1144), (1920, 1080)),
            ((1920, 1080), (1919, 1079)),
            ((3840, 2160), (3840, 2160)),
        ] {
            assert_eq!(
                admit_stream_picture(coded.0, coded.1, Some(stream)),
                Ok(()),
                "{coded:?} in {stream:?}"
            );
        }
        // A Pier that negotiated 1920x1080 and sends a 7680x4320 SPS.
        assert_eq!(
            admit_stream_picture(7680, 4320, Some((1920, 1080))),
            Err(StreamPictureError::BeyondStream {
                width: 7680,
                height: 4320,
                stream_width: 1920,
                stream_height: 1080,
            })
        );
        assert!(admit_stream_picture(1920 + 65, 1080, Some((1920, 1080))).is_err());
        assert!(admit_stream_picture(1920, 1080 + 65, Some((1920, 1080))).is_err());
        // Without a negotiated size only the decoded-picture budget holds.
        assert_eq!(admit_stream_picture(7680, 4320, None), Ok(()));
        assert!(matches!(
            admit_stream_picture(8192, 8192, None),
            Err(StreamPictureError::Picture(
                DecodedPictureError::TooLarge { .. }
            ))
        ));
        assert!(matches!(
            admit_stream_picture(0, 1080, Some((1920, 1080))),
            Err(StreamPictureError::Picture(
                DecodedPictureError::Empty { .. }
            ))
        ));
    }

    #[test]
    fn every_picture_a_pier_sends_is_admitted() {
        for (width, height) in [
            (1, 1),
            (1920, 1080),
            (3840, 2160),
            (6016, 3384),
            (8192, 4352),
        ] {
            assert_eq!(
                admit_decoded_picture(width, height),
                Ok(()),
                "{width}x{height}"
            );
        }
        assert_eq!(decoded_rgba_bytes(3840, 2160), Ok(3840 * 2160 * 4));
    }

    #[test]
    fn a_picture_beyond_every_codecs_highest_level_is_refused() {
        // More pixels than the level allows, though each edge is legal.
        assert_eq!(
            admit_decoded_picture(8192, 8192),
            Err(DecodedPictureError::TooLarge {
                width: 8192,
                height: 8192
            })
        );
        // A long thin picture: few pixels, an edge past the level's.
        assert!(admit_decoded_picture(16_889, 16).is_err());
        assert!(admit_decoded_picture(16, 16_889).is_err());
        assert!(admit_decoded_picture(i64::from(u32::MAX), i64::from(u32::MAX)).is_err());
        assert!(decoded_rgba_bytes(usize::MAX, 2).is_err());
    }

    #[test]
    fn an_empty_or_negative_picture_is_refused() {
        assert!(matches!(
            admit_decoded_picture(0, 1080),
            Err(DecodedPictureError::Empty { .. })
        ));
        assert!(matches!(
            admit_decoded_picture(-1920, 1080),
            Err(DecodedPictureError::Empty { .. })
        ));
    }
}
