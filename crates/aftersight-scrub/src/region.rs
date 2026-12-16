//! Painting over image regions whose text held a redacted span (ADR 0028).
//!
//! Every box is filled with one opaque colour, padded by
//! [`REDACTION_PADDING_PX`] on each side, widened to the JPEG block grid
//! ([`REDACTION_ALIGN_PX`]) and clipped to the image. The
//! original pixels are overwritten in place, before the frame is encoded or
//! encrypted. Nothing here softens, scales, mixes or keeps the pixels it
//! covers, and no label is drawn: the box does not say what it hides.

use std::fmt;

/// Pixels added around each box on every side, so anti-aliased glyph edges
/// and the encoder's block boundaries do not leave a readable fringe.
pub const REDACTION_PADDING_PX: u32 = 4;

/// Painted rectangles are widened outward to multiples of this many pixels
/// from the image's top-left corner: a 4:2:0 JPEG's 16 × 16 block grid. Every
/// block that touches a box is then entirely fill, and a uniform block
/// decodes to exactly the fill, so the stored image shows one flat value over
/// the box instead of ringing from neighbouring pixels.
pub const REDACTION_ALIGN_PX: u32 = 16;

/// The fill: opaque black, `[r, g, b, a]`.
pub const REDACTION_FILL: [u8; 4] = [0, 0, 0, 255];

/// A rectangle in image coordinates normalized to 0 through 1, origin at the
/// top left, `y` growing downward.
#[derive(Clone, Copy, PartialEq)]
pub struct NormalizedBox {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width.
    pub width: f32,
    /// Height.
    pub height: f32,
}

impl fmt::Debug for NormalizedBox {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NormalizedBox")
            .field("x", &self.x)
            .field("y", &self.y)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish()
    }
}

impl NormalizedBox {
    /// Whether the box is finite, has an area, and overlaps the unit square.
    #[must_use]
    pub fn usable(&self) -> bool {
        let finite = [self.x, self.y, self.width, self.height].iter().all(|v| v.is_finite());
        finite
            && self.width > 0.0
            && self.height > 0.0
            && self.x < 1.0
            && self.y < 1.0
            && self.x + self.width > 0.0
            && self.y + self.height > 0.0
    }
}

/// A rectangle in pixels: columns `x0..x1`, rows `y0..y1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelRect {
    /// First column.
    pub x0: u32,
    /// First row.
    pub y0: u32,
    /// One past the last column.
    pub x1: u32,
    /// One past the last row.
    pub y1: u32,
}

/// Why [`RegionRedactor::paint`] refused. The caller must then not store
/// the image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RegionError {
    /// The buffer is not `width * height * 4` bytes.
    #[error("the image buffer does not match its size")]
    Buffer,
    /// A box is not finite, has no area, or lies outside the image.
    #[error("a redaction box is not usable")]
    Box,
}

/// Paints solid rectangles over regions of a packed RGBA image.
#[derive(Clone, Copy, Debug, Default)]
pub struct RegionRedactor;

impl RegionRedactor {
    /// The pixel rectangle `region` covers in a `width` × `height` image:
    /// outward to whole pixels, padded by [`REDACTION_PADDING_PX`], widened
    /// to multiples of [`REDACTION_ALIGN_PX`], clipped.
    ///
    /// # Errors
    ///
    /// [`RegionError::Box`] when `region` is not usable.
    pub fn pixel_rect(
        region: &NormalizedBox,
        width: u32,
        height: u32,
    ) -> Result<PixelRect, RegionError> {
        if !region.usable() || width == 0 || height == 0 {
            return Err(RegionError::Box);
        }
        let span = |start: f32, extent: f32, size: u32| -> (u32, u32) {
            let size_f = f64::from(size);
            let grid = f64::from(REDACTION_ALIGN_PX);
            let low = (f64::from(start) * size_f).floor() - f64::from(REDACTION_PADDING_PX);
            let high =
                (f64::from(start + extent) * size_f).ceil() + f64::from(REDACTION_PADDING_PX);
            let (low, high) = ((low / grid).floor() * grid, (high / grid).ceil() * grid);
            (clip(low, size), clip(high, size))
        };
        let (x0, x1) = span(region.x, region.width, width);
        let (y0, y1) = span(region.y, region.height, height);
        if x0 >= x1 || y0 >= y1 {
            return Err(RegionError::Box);
        }
        Ok(PixelRect { x0, y0, x1, y1 })
    }

    /// Fills every region of `rgba` (packed RGBA, `width` × `height`) with
    /// [`REDACTION_FILL`]. Returns the pixel rectangles painted.
    ///
    /// All boxes are checked before any pixel changes, so a refusal leaves
    /// the buffer as it was; the caller then drops the image.
    ///
    /// # Errors
    ///
    /// [`RegionError::Buffer`] or [`RegionError::Box`].
    pub fn paint(
        &self,
        rgba: &mut [u8],
        width: u32,
        height: u32,
        regions: &[NormalizedBox],
    ) -> Result<Vec<PixelRect>, RegionError> {
        let expected = usize::try_from(width)
            .ok()
            .zip(usize::try_from(height).ok())
            .and_then(|(w, h)| w.checked_mul(h))
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or(RegionError::Buffer)?;
        if rgba.len() != expected || expected == 0 {
            return Err(RegionError::Buffer);
        }
        let rects = regions
            .iter()
            .map(|region| Self::pixel_rect(region, width, height))
            .collect::<Result<Vec<_>, _>>()?;
        let row = usize::try_from(width).map_err(|_| RegionError::Buffer)? * 4;
        for rect in &rects {
            for y in rect.y0..rect.y1 {
                let start = usize::try_from(y).map_err(|_| RegionError::Buffer)? * row;
                let from = start + usize::try_from(rect.x0).map_err(|_| RegionError::Buffer)? * 4;
                let to = start + usize::try_from(rect.x1).map_err(|_| RegionError::Buffer)? * 4;
                for pixel in rgba[from..to].as_chunks_mut::<4>().0 {
                    *pixel = REDACTION_FILL;
                }
            }
        }
        Ok(rects)
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // clamped to 0..=size
fn clip(value: f64, size: u32) -> u32 {
    if value.is_nan() {
        return 0;
    }
    value.clamp(0.0, f64::from(size)) as u32
}

#[cfg(test)]
mod tests {
    use super::{NormalizedBox, PixelRect, RegionError, RegionRedactor, REDACTION_FILL};

    fn image(width: u32, height: u32) -> Vec<u8> {
        (0..width * height)
            .flat_map(|i| {
                let v = u8::try_from(i % 251).unwrap_or(0);
                [v, v.wrapping_add(1), v.wrapping_add(2), 255]
            })
            .collect()
    }

    fn pixel(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let at = usize::try_from((y * width + x) * 4).expect("index");
        [rgba[at], rgba[at + 1], rgba[at + 2], rgba[at + 3]]
    }

    #[test]
    fn every_padded_pixel_is_the_fill_and_nothing_outside_changes() {
        let (w, h) = (200, 80);
        let original = image(w, h);
        let mut rgba = original.clone();
        let region = NormalizedBox { x: 0.25, y: 0.5, width: 0.125, height: 0.125 };
        let rects = RegionRedactor.paint(&mut rgba, w, h, &[region]).expect("paint");
        // Columns 50..75 and rows 40..50, padded by 4 to 46..79 and 36..54,
        // then widened to the 16 px grid.
        assert_eq!(rects, vec![PixelRect { x0: 32, y0: 32, x1: 80, y1: 64 }]);
        for y in 0..h {
            for x in 0..w {
                let inside = (32..80).contains(&x) && (32..64).contains(&y);
                let got = pixel(&rgba, w, x, y);
                if inside {
                    assert_eq!(got, REDACTION_FILL, "({x}, {y}) painted");
                } else {
                    assert_eq!(got, pixel(&original, w, x, y), "({x}, {y}) untouched");
                }
            }
        }
    }

    #[test]
    fn edges_are_clipped_and_bad_boxes_refuse_without_painting() {
        let (w, h) = (10, 10);
        let mut rgba = image(w, h);
        let corner = NormalizedBox { x: 0.875, y: -0.25, width: 0.5, height: 0.375 };
        let rects = RegionRedactor.paint(&mut rgba, w, h, &[corner]).expect("clipped");
        // Column 8.75 floors to 8, minus 4, down to the grid: 0. Row 1.25 ceils
        // to 2, plus 4, up to 16, clipped to 10.
        assert_eq!(rects, vec![PixelRect { x0: 0, y0: 0, x1: 10, y1: 10 }]);
        let before = rgba.clone();
        for bad in [
            NormalizedBox { x: f32::NAN, y: 0.0, width: 0.1, height: 0.1 },
            NormalizedBox { x: 0.1, y: 0.1, width: 0.0, height: 0.1 },
            NormalizedBox { x: 1.2, y: 0.1, width: 0.1, height: 0.1 },
            NormalizedBox { x: 0.1, y: 0.1, width: f32::INFINITY, height: 0.1 },
        ] {
            let good = NormalizedBox { x: 0.1, y: 0.1, width: 0.2, height: 0.2 };
            assert_eq!(RegionRedactor.paint(&mut rgba, w, h, &[good, bad]), Err(RegionError::Box));
            assert_eq!(rgba, before, "a refusal paints nothing");
        }
        assert_eq!(RegionRedactor.paint(&mut rgba[..12], w, h, &[]), Err(RegionError::Buffer));
    }
}
