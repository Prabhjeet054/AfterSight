//! Pixel arithmetic for the WGC readback: which mip level the GPU reduces
//! to, the exact target size, and the final BGRA-to-RGBA box filter.
//!
//! The GPU halves the frame with `GenerateMips` until one more halving
//! would go below the target; the CPU then box-filters that level (at most
//! a 2x reduction) to exactly the `fit_longest_edge` size and swizzles BGRA
//! to RGBA in the same pass.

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

/// The deepest mip level whose longest edge is still at least the target's,
/// and that level's size. Level 0 is the frame itself.
#[must_use]
pub fn mip_for(width: u32, height: u32, target: (u32, u32)) -> (u32, u32, u32) {
    let (mut level, mut w, mut h) = (0_u32, width, height);
    while level < 15 {
        let (next_w, next_h) = ((w / 2).max(1), (h / 2).max(1));
        if next_w < target.0 || next_h < target.1 {
            break;
        }
        level += 1;
        w = next_w;
        h = next_h;
    }
    (level, w, h)
}

/// Box-filters a BGRA image (`stride` bytes per row) to `out` RGBA at
/// `(out_w, out_h)`, which must be no larger than the source. `None` when
/// the source is too short for its stated size.
#[must_use]
pub fn bgra_to_rgba_scaled(
    src: &[u8],
    width: u32,
    height: u32,
    stride: usize,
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
    let mut out = vec![0_u8; ow.checked_mul(oh)?.checked_mul(4)?];
    for oy in 0..oh {
        let (y0, y1) = (oy * h / oh, ((oy + 1) * h / oh).max(oy * h / oh + 1));
        for ox in 0..ow {
            let (x0, x1) = (ox * w / ow, ((ox + 1) * w / ow).max(ox * w / ow + 1));
            let mut sum = [0_u32; 4];
            for y in y0..y1 {
                let row = &src[y * stride..];
                for x in x0..x1 {
                    let px = &row[x * 4..x * 4 + 4];
                    for (total, byte) in sum.iter_mut().zip(px) {
                        *total += u32::from(*byte);
                    }
                }
            }
            let count = u32::try_from((y1 - y0) * (x1 - x0)).ok()?.max(1);
            let at = (oy * ow + ox) * 4;
            let avg = |i: usize| u8::try_from(sum[i] / count).unwrap_or(u8::MAX);
            out[at] = avg(2);
            out[at + 1] = avg(1);
            out[at + 2] = avg(0);
            out[at + 3] = avg(3);
        }
    }
    Some(out)
}

/// Box-filters packed RGBA to a smaller packed RGBA (`None` as
/// [`bgra_to_rgba_scaled`]). The swizzle there and the swap here cancel.
#[must_use]
pub fn scale_rgba(src: &[u8], width: u32, height: u32, out_w: u32, out_h: u32) -> Option<Vec<u8>> {
    let stride = usize::try_from(width).ok()?.checked_mul(4)?;
    bgra_to_rgba_scaled(src, width, height, stride, out_w, out_h).map(|out| rgba_to_bgra(&out))
}

/// Packed RGBA to packed BGRA, for `SoftwareBitmap` (OCR input).
#[must_use]
pub fn rgba_to_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut out = rgba.to_vec();
    for px in out.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{bgra_to_rgba_scaled, fit, mip_for, rgba_to_bgra, scale_rgba};

    #[test]
    fn the_target_fits_the_cap_and_the_mip_stays_at_or_above_it() {
        assert_eq!(fit(5120, 2880, 2560), (2560, 1440));
        assert_eq!(fit(800, 600, 2560), (800, 600));
        assert_eq!(fit(0, 5, 10), (0, 0));
        assert_eq!(mip_for(5120, 2880, (2560, 1440)), (1, 2560, 1440));
        assert_eq!(mip_for(3840, 2160, (2560, 1440)), (0, 3840, 2160));
        assert_eq!(mip_for(7680, 4320, (1000, 562)), (2, 1920, 1080));
        assert_eq!(mip_for(100, 100, (100, 100)), (0, 100, 100));
    }

    #[test]
    fn the_box_filter_averages_swizzles_and_skips_row_padding() {
        // 2x2 BGRA with 4 bytes of padding per row, to 1x1.
        let src = [
            10, 20, 30, 255, 30, 40, 50, 255, 0, 0, 0, 0, //
            50, 60, 70, 255, 70, 80, 90, 255, 0, 0, 0, 0,
        ];
        assert_eq!(bgra_to_rgba_scaled(&src, 2, 2, 12, 1, 1), Some(vec![60, 50, 40, 255]));
        let same = bgra_to_rgba_scaled(&src, 2, 2, 12, 2, 2).expect("1:1");
        assert_eq!(&same[..4], &[30, 20, 10, 255]);
        assert!(bgra_to_rgba_scaled(&src, 2, 2, 12, 3, 1).is_none(), "no upscaling");
        assert!(bgra_to_rgba_scaled(&src[..10], 2, 2, 12, 1, 1).is_none(), "short source");
        assert_eq!(rgba_to_bgra(&[1, 2, 3, 4]), vec![3, 2, 1, 4]);
        let rgba = [10, 20, 30, 255, 30, 40, 50, 255];
        assert_eq!(
            scale_rgba(&rgba, 2, 1, 1, 1),
            Some(vec![20, 30, 40, 255]),
            "channels stay in place"
        );
    }
}
