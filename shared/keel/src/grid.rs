// SPDX-License-Identifier: AGPL-3.0-only WITH LicenseRef-Arcen-Store-Exception
// Copyright (C) 2026 TUTTIFRUTTI AS

use core::fmt;
use core::ops::Range;

use crate::PixelRect;

pub const BLOCK_SIZE: usize = 16;
const BGRA_BYTES_PER_PIXEL: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockGrid {
    width: usize,
    height: usize,
    blocks_wide: usize,
    blocks_tall: usize,
    block_count: usize,
}

impl BlockGrid {
    /// Creates checked 16x16 block geometry.
    ///
    /// # Errors
    ///
    /// Returns [`KeelError::ZeroDimension`] for an empty frame or
    /// [`KeelError::GeometryOverflow`] when the block count cannot fit `usize`.
    pub fn new(width: usize, height: usize) -> Result<Self, KeelError> {
        if width == 0 || height == 0 {
            return Err(KeelError::ZeroDimension);
        }
        let blocks_wide = width.div_ceil(BLOCK_SIZE);
        let blocks_tall = height.div_ceil(BLOCK_SIZE);
        let block_count = blocks_wide
            .checked_mul(blocks_tall)
            .ok_or(KeelError::GeometryOverflow)?;
        Ok(Self {
            width,
            height,
            blocks_wide,
            blocks_tall,
            block_count,
        })
    }

    #[must_use]
    pub const fn width(self) -> usize {
        self.width
    }

    #[must_use]
    pub const fn height(self) -> usize {
        self.height
    }

    #[must_use]
    pub const fn blocks_wide(self) -> usize {
        self.blocks_wide
    }

    #[must_use]
    pub const fn blocks_tall(self) -> usize {
        self.blocks_tall
    }

    #[must_use]
    pub const fn block_count(self) -> usize {
        self.block_count
    }

    #[must_use]
    pub fn block_index(self, block_x: usize, block_y: usize) -> Option<usize> {
        if block_x >= self.blocks_wide || block_y >= self.blocks_tall {
            return None;
        }
        block_y
            .checked_mul(self.blocks_wide)
            .and_then(|row| row.checked_add(block_x))
    }

    #[must_use]
    pub fn block_bounds(self, index: usize) -> Option<BlockBounds> {
        if index >= self.block_count {
            return None;
        }
        let block_x = index % self.blocks_wide;
        let block_y = index / self.blocks_wide;
        let x = block_x * BLOCK_SIZE;
        let y = block_y * BLOCK_SIZE;
        Some(BlockBounds {
            x,
            y,
            width: BLOCK_SIZE.min(self.width - x),
            height: BLOCK_SIZE.min(self.height - y),
        })
    }

    #[must_use]
    pub fn block_row_pixels(self, block_row: usize) -> Option<Range<usize>> {
        if block_row >= self.blocks_tall {
            return None;
        }
        let start = block_row * BLOCK_SIZE;
        Some(start..(start + BLOCK_SIZE).min(self.height))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockBounds {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct BgraFrame<'a> {
    pixels: &'a [u8],
    grid: BlockGrid,
    stride: usize,
}

impl<'a> BgraFrame<'a> {
    /// Creates a borrowed view over active BGRA pixels.
    ///
    /// # Errors
    ///
    /// Returns an error for zero/overflowing geometry, a stride smaller than
    /// `width * 4`, or storage shorter than `stride * height`.
    pub fn new(
        pixels: &'a [u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> Result<Self, KeelError> {
        let grid = BlockGrid::new(width, height)?;
        let active_row_bytes = width
            .checked_mul(BGRA_BYTES_PER_PIXEL)
            .ok_or(KeelError::GeometryOverflow)?;
        if stride < active_row_bytes {
            return Err(KeelError::StrideTooSmall {
                stride,
                minimum: active_row_bytes,
            });
        }
        let required = stride
            .checked_mul(height)
            .ok_or(KeelError::GeometryOverflow)?;
        if pixels.len() < required {
            return Err(KeelError::BufferTooSmall {
                actual: pixels.len(),
                required,
            });
        }
        Ok(Self {
            pixels,
            grid,
            stride,
        })
    }

    #[must_use]
    pub const fn grid(self) -> BlockGrid {
        self.grid
    }

    #[must_use]
    pub const fn stride(self) -> usize {
        self.stride
    }

    #[must_use]
    pub const fn pixels(self) -> &'a [u8] {
        self.pixels
    }

    #[must_use]
    pub fn active_row(self, row: usize) -> Option<&'a [u8]> {
        if row >= self.grid.height {
            return None;
        }
        let start = row * self.stride;
        let end = start + self.grid.width * BGRA_BYTES_PER_PIXEL;
        Some(&self.pixels[start..end])
    }

    pub(crate) fn block_row_segment(self, pixel_row: usize, bounds: BlockBounds) -> &'a [u8] {
        let row_start = pixel_row * self.stride;
        let start = row_start + bounds.x * BGRA_BYTES_PER_PIXEL;
        let end = start + bounds.width * BGRA_BYTES_PER_PIXEL;
        &self.pixels[start..end]
    }
}

/// Copies the active pixels of a strided BGRA picture into `packed`, whose
/// rows are `width * 4` bytes apart.
///
/// `source` need not pad its last row: `stride * (height - 1) + width * 4`
/// bytes suffice, the layout a capture producer such as `PipeWire` may
/// deliver. `rects` of `None` copies the whole picture; `Some` copies only
/// those rectangles, clipped to the picture, and leaves the rest of `packed`
/// as it was, which is right only when `packed` already holds the previous
/// picture and the rectangles cover every change since.
///
/// # Errors
///
/// [`KeelError::ZeroDimension`], [`KeelError::GeometryOverflow`],
/// [`KeelError::StrideTooSmall`], or [`KeelError::BufferTooSmall`] when
/// `source` ends before its last active byte or `packed` is shorter than
/// `width * height * 4`. Every check runs before the first byte is copied.
pub fn copy_bgra_into_packed(
    source: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    packed: &mut [u8],
    rects: Option<&[PixelRect]>,
) -> Result<(), KeelError> {
    if width == 0 || height == 0 {
        return Err(KeelError::ZeroDimension);
    }
    let row_bytes = width
        .checked_mul(BGRA_BYTES_PER_PIXEL)
        .ok_or(KeelError::GeometryOverflow)?;
    if stride < row_bytes {
        return Err(KeelError::StrideTooSmall {
            stride,
            minimum: row_bytes,
        });
    }
    let source_needed = stride
        .checked_mul(height - 1)
        .and_then(|bytes| bytes.checked_add(row_bytes))
        .ok_or(KeelError::GeometryOverflow)?;
    if source.len() < source_needed {
        return Err(KeelError::BufferTooSmall {
            actual: source.len(),
            required: source_needed,
        });
    }
    let packed_needed = row_bytes
        .checked_mul(height)
        .ok_or(KeelError::GeometryOverflow)?;
    if packed.len() < packed_needed {
        return Err(KeelError::BufferTooSmall {
            actual: packed.len(),
            required: packed_needed,
        });
    }
    let Some(rects) = rects else {
        if stride == row_bytes {
            packed[..packed_needed].copy_from_slice(&source[..packed_needed]);
        } else {
            for (row, target) in packed[..packed_needed]
                .chunks_exact_mut(row_bytes)
                .enumerate()
            {
                let start = row * stride;
                target.copy_from_slice(&source[start..start + row_bytes]);
            }
        }
        return Ok(());
    };
    for rect in rects {
        let right = rect.right().min(width);
        let bottom = rect.bottom().min(height);
        if rect.x >= right || rect.y >= bottom {
            continue;
        }
        let left_byte = rect.x * BGRA_BYTES_PER_PIXEL;
        let right_byte = right * BGRA_BYTES_PER_PIXEL;
        for row in rect.y..bottom {
            let from = row * stride;
            let to = row * row_bytes;
            packed[to + left_byte..to + right_byte]
                .copy_from_slice(&source[from + left_byte..from + right_byte]);
        }
    }
    Ok(())
}

/// Whether patching `rects` into a retained picture is cheaper than copying
/// the whole `width`x`height` picture: they cover, overlaps counted twice, at
/// most half of it.
#[must_use]
pub fn patch_is_cheaper(rects: &[PixelRect], width: usize, height: usize) -> bool {
    let whole = width.saturating_mul(height);
    let mut covered = 0usize;
    for rect in rects {
        let clipped_width = rect.right().min(width).saturating_sub(rect.x);
        let clipped_height = rect.bottom().min(height).saturating_sub(rect.y);
        covered = covered.saturating_add(clipped_width.saturating_mul(clipped_height));
    }
    covered.saturating_mul(2) <= whole
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KeelError {
    ZeroDimension,
    GeometryOverflow,
    StrideTooSmall {
        stride: usize,
        minimum: usize,
    },
    BufferTooSmall {
        actual: usize,
        required: usize,
    },
    GeometryChanged {
        expected: BlockGrid,
        actual: BlockGrid,
    },
    ExternalBlockSizeZero,
    ExternalMapGeometry {
        expected_wide: usize,
        expected_tall: usize,
        actual_wide: usize,
        actual_tall: usize,
    },
    ExternalMapTooSmall {
        actual: usize,
        required: usize,
    },
    /// Motion search needs [`crate::DamageTracker::retain_row_hashes`].
    RowHashesNotRetained,
}

impl fmt::Display for KeelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroDimension => formatter.write_str("frame dimensions must be non-zero"),
            Self::GeometryOverflow => formatter.write_str("frame geometry overflowed usize"),
            Self::StrideTooSmall { stride, minimum } => {
                write!(formatter, "BGRA stride {stride} is smaller than {minimum}")
            }
            Self::BufferTooSmall { actual, required } => {
                write!(
                    formatter,
                    "BGRA buffer has {actual} bytes, requires {required}"
                )
            }
            Self::GeometryChanged { expected, actual } => write!(
                formatter,
                "frame geometry changed from {}x{} to {}x{}",
                expected.width, expected.height, actual.width, actual.height
            ),
            Self::ExternalBlockSizeZero => {
                formatter.write_str("external damage block size must be non-zero")
            }
            Self::ExternalMapGeometry {
                expected_wide,
                expected_tall,
                actual_wide,
                actual_tall,
            } => write!(
                formatter,
                "external damage map is {actual_wide}x{actual_tall}, expected \
                 {expected_wide}x{expected_tall}"
            ),
            Self::ExternalMapTooSmall { actual, required } => write!(
                formatter,
                "external damage map has {actual} bytes, requires {required}"
            ),
            Self::RowHashesNotRetained => {
                formatter.write_str("the damage tracker does not retain row hashes")
            }
        }
    }
}

impl std::error::Error for KeelError {}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn grid_handles_tail_blocks() {
        let grid = BlockGrid::new(33, 17).unwrap();
        assert_eq!(grid.blocks_wide(), 3);
        assert_eq!(grid.blocks_tall(), 2);
        assert_eq!(grid.block_count(), 6);
        assert_eq!(
            grid.block_bounds(5),
            Some(BlockBounds {
                x: 32,
                y: 16,
                width: 1,
                height: 1,
            })
        );
    }

    #[test]
    fn frame_rejects_stride_and_length_errors() {
        assert!(matches!(
            BgraFrame::new(&[0; 64], 16, 1, 63),
            Err(KeelError::StrideTooSmall { .. })
        ));
        assert!(matches!(
            BgraFrame::new(&[0; 63], 16, 1, 64),
            Err(KeelError::BufferTooSmall { .. })
        ));
    }

    /// A 3x2 picture with 4 bytes of row padding and an unpadded last row;
    /// pixel (x, y) is four bytes of `10 * y + x + 1`.
    fn padded_source() -> Vec<u8> {
        let stride = 16;
        let mut source = vec![0xEE; stride + 12];
        for y in 0..2 {
            for x in 0..3 {
                let value = u8::try_from(10 * y + x + 1).unwrap();
                source[y * stride + x * 4..y * stride + x * 4 + 4].fill(value);
            }
        }
        source
    }

    #[test]
    fn packed_copy_accepts_a_tight_last_row_and_drops_padding() {
        let source = padded_source();
        assert_eq!(source.len(), 16 + 12, "the last row ends at its pixels");
        let mut packed = vec![0; 24];
        copy_bgra_into_packed(&source, 3, 2, 16, &mut packed, None).unwrap();
        let expected: Vec<u8> = [1u8, 2, 3, 11, 12, 13]
            .iter()
            .flat_map(|value| [*value; 4])
            .collect();
        assert_eq!(packed, expected);
        // One byte short of the last pixel is refused before anything is copied.
        let mut untouched = vec![0; 24];
        assert!(matches!(
            copy_bgra_into_packed(&source[..27], 3, 2, 16, &mut untouched, None),
            Err(KeelError::BufferTooSmall { .. })
        ));
        assert_eq!(untouched, vec![0; 24]);
        assert!(matches!(
            copy_bgra_into_packed(&source, 3, 2, 8, &mut untouched, None),
            Err(KeelError::StrideTooSmall { .. })
        ));
        assert!(matches!(
            copy_bgra_into_packed(&source, 3, 2, 16, &mut [0; 23], None),
            Err(KeelError::BufferTooSmall { .. })
        ));
    }

    #[test]
    fn packed_patch_copies_only_the_clipped_rectangles() {
        let source = padded_source();
        let mut packed = vec![0; 24];
        let rects = [
            PixelRect {
                x: 1,
                y: 1,
                width: 8,
                height: 8,
            },
            PixelRect {
                x: 5,
                y: 0,
                width: 1,
                height: 1,
            },
        ];
        copy_bgra_into_packed(&source, 3, 2, 16, &mut packed, Some(&rects)).unwrap();
        let expected: Vec<u8> = [0u8, 0, 0, 0, 12, 13]
            .iter()
            .flat_map(|value| [*value; 4])
            .collect();
        assert_eq!(packed, expected);
    }

    #[test]
    fn a_patch_is_cheaper_only_up_to_half_the_picture() {
        let rect = |width, height| PixelRect {
            x: 0,
            y: 0,
            width,
            height,
        };
        assert!(patch_is_cheaper(&[rect(10, 5)], 10, 10));
        assert!(!patch_is_cheaper(&[rect(10, 6)], 10, 10));
        assert!(!patch_is_cheaper(&[rect(10, 3), rect(10, 3)], 10, 10));
        // Clipped to the picture before it is counted.
        assert!(patch_is_cheaper(
            &[PixelRect {
                x: 8,
                y: 0,
                width: 1000,
                height: 10,
            }],
            10,
            10
        ));
    }
}
