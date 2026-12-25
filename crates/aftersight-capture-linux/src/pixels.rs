//! Pixel arithmetic: the raw layouts a `PipeWire` stream or an X11 image
//! delivers, converted to packed RGBA at the size the pipeline wants, in
//! one pass (area average when shrinking).

/// A 4-byte-per-pixel layout, as `PipeWire` names them (byte order in
/// memory). X11 `ZPixmap` at depth 24/32 on a little-endian server is
/// `Bgrx`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PixelFormat {
    /// B, G, R, padding.
    Bgrx,
    /// B, G, R, alpha.
    Bgra,
    /// R, G, B, padding.
    Rgbx,
    /// R, G, B, alpha.
    Rgba,
    /// Padding, R, G, B.
    Xrgb,
    /// Padding, B, G, R.
    Xbgr,
}

impl PixelFormat {
    /// Byte offsets of R, G and B within a pixel.
    const fn offsets(self) -> (usize, usize, usize) {
        match self {
            Self::Bgrx | Self::Bgra => (2, 1, 0),
            Self::Rgbx | Self::Rgba => (0, 1, 2),
            Self::Xrgb => (1, 2, 3),
            Self::Xbgr => (3, 2, 1),
        }
    }
}

/// The size whose longest edge is at most `max_edge`, keeping the aspect
/// ratio (as `aftersight_capture::engine::screen::fit_longest_edge`).
#[must_use]
pub fn fit(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    if width == 0 || height == 0 || max_edge == 0 {
        return (0, 0);
    }
    let long = width.max(height);
    if long <= max_edge {
        return (width, height);
    }
    let scale = |side: u32| {
        u32::try_from(u64::from(side) * u64::from(max_edge) / u64::from(long)).unwrap_or(1).max(1)
    };
    (scale(width), scale(height))
}

/// Converts `src` (`stride` bytes per row, `format`) to opaque RGBA at
/// `(out_w, out_h)`, which must be no larger than the source. Each output
/// pixel is the average of the source pixels it covers. `None` when the
/// source is shorter than its stated size or a size is zero.
#[must_use]
#[allow(clippy::many_single_char_names)]
pub fn to_rgba(
    src: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    format: PixelFormat,
    out_w: u32,
    out_h: u32,
) -> Option<Vec<u8>> {
    let (w, h) = (usize::try_from(width).ok()?, usize::try_from(height).ok()?);
    let (ow, oh) = (usize::try_from(out_w).ok()?, usize::try_from(out_h).ok()?);
    if w == 0 || h == 0 || ow == 0 || oh == 0 || ow > w || oh > h || stride < w * 4 {
        return None;
    }
    if src.len() < stride.checked_mul(h - 1)?.checked_add(w * 4)? {
        return None;
    }
    let (ro, go, bo) = format.offsets();
    let mut out = vec![0_u8; ow.checked_mul(oh)?.checked_mul(4)?];
    // Source column span of each output column, computed once.
    let columns: Vec<(usize, usize)> =
        (0..ow).map(|x| (x * w / ow, ((x + 1) * w / ow).max(x * w / ow + 1))).collect();
    for oy in 0..oh {
        let (y0, y1) = (oy * h / oh, ((oy + 1) * h / oh).max(oy * h / oh + 1));
        for (ox, &(x0, x1)) in columns.iter().enumerate() {
            let (mut r, mut g, mut b, mut n) = (0_u32, 0_u32, 0_u32, 0_u32);
            for y in y0..y1 {
                let row = &src[y * stride..];
                for x in x0..x1 {
                    let px = &row[x * 4..x * 4 + 4];
                    r += u32::from(px[ro]);
                    g += u32::from(px[go]);
                    b += u32::from(px[bo]);
                    n += 1;
                }
            }
            let at = (oy * ow + ox) * 4;
            let n = n.max(1);
            out[at] = u8::try_from(r / n).unwrap_or(u8::MAX);
            out[at + 1] = u8::try_from(g / n).unwrap_or(u8::MAX);
            out[at + 2] = u8::try_from(b / n).unwrap_or(u8::MAX);
            out[at + 3] = u8::MAX;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::{fit, to_rgba, PixelFormat};

    #[test]
    fn fit_keeps_the_aspect_ratio_under_the_cap() {
        assert_eq!(fit(3840, 2160, 1920), (1920, 1080));
        assert_eq!(fit(800, 600, 1920), (800, 600));
        assert_eq!(fit(10_000, 1, 100), (100, 1));
        assert_eq!(fit(0, 10, 100), (0, 0));
    }

    #[test]
    fn every_layout_swizzles_to_rgba_and_shrinking_averages() {
        // One pixel R=10, G=20, B=30 in each layout, padded rows.
        for (format, px) in [
            (PixelFormat::Bgrx, [30, 20, 10, 0]),
            (PixelFormat::Bgra, [30, 20, 10, 255]),
            (PixelFormat::Rgbx, [10, 20, 30, 0]),
            (PixelFormat::Rgba, [10, 20, 30, 9]),
            (PixelFormat::Xrgb, [0, 10, 20, 30]),
            (PixelFormat::Xbgr, [0, 30, 20, 10]),
        ] {
            let mut src = px.to_vec();
            src.extend([7; 4]); // stride padding
            assert_eq!(
                to_rgba(&src, 1, 1, 8, format, 1, 1).expect("converted"),
                vec![10, 20, 30, 255]
            );
        }
        // 2x2 to 1x1: the average.
        let src = [0, 0, 0, 0, 100, 100, 100, 0, 200, 200, 200, 0, 100, 100, 100, 0];
        assert_eq!(
            to_rgba(&src, 2, 2, 8, PixelFormat::Bgrx, 1, 1).expect("converted"),
            vec![100, 100, 100, 255]
        );
        // Short buffers and growing are refused.
        assert!(to_rgba(&src[..12], 2, 2, 8, PixelFormat::Bgrx, 1, 1).is_none());
        assert!(to_rgba(&src, 2, 2, 8, PixelFormat::Bgrx, 3, 3).is_none());
        assert!(to_rgba(&src, 2, 2, 4, PixelFormat::Bgrx, 1, 1).is_none(), "stride below width");
    }
}
