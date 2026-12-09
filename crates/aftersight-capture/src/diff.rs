//! 64×36 grayscale diff. The sample buffer is caller-owned. The compare loop
//! does not allocate.

/// Width of the downsample grid, in pixels.
pub const DIFF_WIDTH: u32 = 64;
/// Height of the downsample grid, in pixels.
pub const DIFF_HEIGHT: u32 = 36;
/// Bytes in the grayscale grid.
pub const GRAY_LEN: usize = (DIFF_WIDTH as usize) * (DIFF_HEIGHT as usize);
/// Frames at or below this Hamming distance are the same picture.
pub const SAME_DISTANCE: u32 = 4;

/// Last picture kept for one monitor.
///
/// `gray` is the 64×36 grid the next comparison reads in place. The first
/// insert lives with the caller. Later grabs overwrite it.
#[derive(Clone, Copy)]
pub struct PixelDigest {
    /// 64-bit dHash of `gray`.
    pub hash: u64,
    /// Mean absolute difference against the previous grid, 0 through 255.
    ///
    /// Zero on the first frame. The skip decision does not use this value.
    pub mean_abs_diff: u32,
    gray: [u8; GRAY_LEN],
}

impl PixelDigest {
    /// The grayscale grid, 64 by 36, row-major.
    #[must_use]
    pub fn gray(&self) -> &[u8; GRAY_LEN] {
        &self.gray
    }
}

/// Writes a 64×36 grayscale downsample into `gray` and returns its dHash.
///
/// Each destination cell is the average luma of the source rectangle it
/// covers. `None` means the buffer is empty or shorter than `width * height * 4`.
#[must_use]
pub fn hash_into(rgba: &[u8], width: u32, height: u32, gray: &mut [u8; GRAY_LEN]) -> Option<u64> {
    if !fill_gray(rgba, width, height, gray) {
        return None;
    }
    Some(dhash(gray))
}

/// 64-bit dHash of an RGBA buffer.
///
/// The image is downsampled to 64×36 grayscale on the stack. `None` means the
/// buffer does not contain `width * height * 4` bytes.
#[must_use]
pub fn perceptual_hash(rgba: &[u8], width: u32, height: u32) -> Option<u64> {
    let mut gray = [0_u8; GRAY_LEN];
    hash_into(rgba, width, height, &mut gray)
}

/// Hamming distance between two hashes.
#[must_use]
pub const fn hamming(left: u64, right: u64) -> u32 {
    (left ^ right).count_ones()
}

/// Mean absolute difference of two grayscale grids, rounded down, 0 through 255.
#[must_use]
pub fn mean_abs_diff(left: &[u8; GRAY_LEN], right: &[u8; GRAY_LEN]) -> u32 {
    let mut sum = 0_u64;
    for (left, right) in left.iter().zip(right.iter()) {
        sum += u64::from(left.abs_diff(*right));
    }
    let cells = u64::try_from(GRAY_LEN).unwrap_or(1);
    u32::try_from(sum / cells).unwrap_or(u32::MAX)
}

/// True when the picture is close enough to skip, if the text hash also matches.
///
/// The skip is both conditions. A small Hamming distance does not skip a frame
/// whose accessibility text changed, and a large brightness gap with a stable
/// dHash does not force a store on its own.
#[must_use]
pub const fn same_picture(distance: u32) -> bool {
    distance <= SAME_DISTANCE
}

/// Grabs one frame into the pool and reports whether the picture changed.
///
/// The buffer returns to the pool before this function returns. After a
/// warm-up grab of the same size, the body does not allocate. `previous` is
/// updated in place, including when the picture did not change. The pipeline
/// keeps one digest per monitor and updates it only after a frame is stored.
///
/// # Errors
///
/// Returns the backend error when capture fails, the deadline has passed, or
/// the buffer is too small for its dimensions.
pub fn grab_and_diff(
    screen: &dyn crate::ScreenSource,
    pool: &std::sync::Arc<crate::BufferPool>,
    previous: &mut Option<PixelDigest>,
    monitor_id: i64,
    deadline: std::time::Instant,
) -> Result<bool, aftersight_core::CoreError> {
    let mut pooled = pool.checkout();
    let buffer = pooled.get_mut();
    screen.capture(monitor_id, deadline, buffer)?;
    let mut gray = [0_u8; GRAY_LEN];
    let hash = hash_into(buffer.bytes(), buffer.width(), buffer.height(), &mut gray)
        .ok_or_else(crate::CaptureError::backend_error)?;
    let changed = match previous.as_mut() {
        None => {
            *previous = Some(PixelDigest { hash, mean_abs_diff: 0, gray });
            true
        }
        Some(prior) => {
            let distance = hamming(prior.hash, hash);
            let mad = mean_abs_diff(&prior.gray, &gray);
            prior.hash = hash;
            prior.mean_abs_diff = mad;
            prior.gray = gray;
            !same_picture(distance)
        }
    };
    Ok(changed)
}

fn fill_gray(rgba: &[u8], width: u32, height: u32, gray: &mut [u8; GRAY_LEN]) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let Some(width_px) = usize::try_from(width).ok() else {
        return false;
    };
    let Some(pixels) = width_px.checked_mul(usize::try_from(height).unwrap_or(0)) else {
        return false;
    };
    let Some(bytes) = pixels.checked_mul(4) else {
        return false;
    };
    if rgba.len() < bytes {
        return false;
    }
    for y in 0..DIFF_HEIGHT {
        let y0 = (y * height) / DIFF_HEIGHT;
        let y1 = (((y + 1) * height) / DIFF_HEIGHT).max(y0.saturating_add(1)).min(height);
        for x in 0..DIFF_WIDTH {
            let x0 = (x * width) / DIFF_WIDTH;
            let x1 = (((x + 1) * width) / DIFF_WIDTH).max(x0.saturating_add(1)).min(width);
            let mut sum = 0_u64;
            let mut count = 0_u64;
            for sy in y0..y1 {
                let row = usize::try_from(sy).unwrap_or(0).saturating_mul(width_px);
                for sx in x0..x1 {
                    let offset = (row + usize::try_from(sx).unwrap_or(0)).saturating_mul(4);
                    let red = u64::from(rgba[offset]);
                    let green = u64::from(rgba[offset + 1]);
                    let blue = u64::from(rgba[offset + 2]);
                    sum += (red * 54 + green * 183 + blue * 19) >> 8;
                    count += 1;
                }
            }
            let luma = sum.checked_div(count).unwrap_or(0);
            let cell = usize::try_from(y).unwrap_or(0) * usize::try_from(DIFF_WIDTH).unwrap_or(0)
                + usize::try_from(x).unwrap_or(0);
            gray[cell] = u8::try_from(luma).unwrap_or(u8::MAX);
        }
    }
    true
}

fn dhash(gray: &[u8; GRAY_LEN]) -> u64 {
    let mut bits = 0_u64;
    let mut bit = 0_u32;
    for y in 0..8_u32 {
        let row = usize::try_from(y * (DIFF_HEIGHT / 8)).unwrap_or(0)
            * usize::try_from(DIFF_WIDTH).unwrap_or(0);
        let mut previous = gray[row];
        for x in 1..9_u32 {
            let sample_x = usize::try_from(x * (DIFF_WIDTH / 9)).unwrap_or(0);
            let sample = gray[row + sample_x];
            if sample > previous {
                bits |= 1_u64 << bit;
            }
            bit += 1;
            previous = sample;
        }
    }
    let _ = bit;
    bits
}

#[cfg(test)]
mod tests {
    use super::{
        dhash, fill_gray, hamming, hash_into, mean_abs_diff, same_picture, PixelDigest, GRAY_LEN,
        SAME_DISTANCE,
    };

    fn rgba(width: u32, height: u32, paint: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        let mut bytes = vec![0_u8; usize::try_from(width * height * 4).unwrap_or(0)];
        for y in 0..height {
            for x in 0..width {
                let pixel = paint(x, y);
                let offset = usize::try_from((y * width + x) * 4).unwrap_or(0);
                bytes[offset..offset + 4].copy_from_slice(&pixel);
            }
        }
        bytes
    }

    fn digest(bytes: &[u8], width: u32, height: u32) -> PixelDigest {
        let mut gray = [0_u8; GRAY_LEN];
        let hash = hash_into(bytes, width, height, &mut gray).expect("hash");
        PixelDigest { hash, mean_abs_diff: 0, gray }
    }

    #[test]
    fn identical_frames_have_zero_distance_and_zero_mad() {
        let frame = rgba(32, 18, |x, _y| [u8::try_from(x).unwrap_or(0), 10, 20, 255]);
        let left = digest(&frame, 32, 18);
        let mut gray = [0_u8; GRAY_LEN];
        let hash = hash_into(&frame, 32, 18, &mut gray).expect("hash");
        assert_eq!(hamming(left.hash, hash), 0);
        assert_eq!(mean_abs_diff(left.gray(), &gray), 0);
        assert!(same_picture(0));
    }

    #[test]
    fn a_one_level_shift_stays_within_the_skip_distance() {
        let left_bytes =
            rgba(64, 36, |x, _y| if x < 32 { [0, 0, 0, 255] } else { [255, 255, 255, 255] });
        let right_bytes =
            rgba(64, 36, |x, _y| if x < 32 { [8, 8, 8, 255] } else { [255, 255, 255, 255] });
        let left = digest(&left_bytes, 64, 36);
        let mut gray = [0_u8; GRAY_LEN];
        let hash = hash_into(&right_bytes, 64, 36, &mut gray).expect("hash");
        let distance = hamming(left.hash, hash);
        assert!(distance <= SAME_DISTANCE, "distance {distance}");
        assert!(mean_abs_diff(left.gray(), &gray) > 0);
        assert!(same_picture(distance));
    }

    #[test]
    fn inverting_the_halves_moves_the_hash() {
        let left_bytes =
            rgba(64, 36, |x, _y| if x < 32 { [0, 0, 0, 255] } else { [255, 255, 255, 255] });
        let right_bytes =
            rgba(64, 36, |x, _y| if x < 32 { [255, 255, 255, 255] } else { [0, 0, 0, 255] });
        let left = digest(&left_bytes, 64, 36);
        let right = digest(&right_bytes, 64, 36);
        assert!(hamming(left.hash, right.hash) > SAME_DISTANCE);
        assert!(!same_picture(hamming(left.hash, right.hash)));
    }

    #[test]
    fn mean_abs_diff_is_the_average_gap() {
        let mut left = [0_u8; GRAY_LEN];
        let mut right = [10_u8; GRAY_LEN];
        right[0] = 0;
        left[0] = 0;
        assert_eq!(mean_abs_diff(&left, &right), 9);
    }

    #[test]
    fn downsample_overwrites_the_caller_buffer() {
        let mut gray = [7_u8; GRAY_LEN];
        let frame = rgba(8, 8, |_x, _y| [0, 0, 0, 255]);
        assert!(fill_gray(&frame, 8, 8, &mut gray));
        assert!(gray.iter().all(|sample| *sample == 0));
        assert_eq!(dhash(&gray), 0);
    }

    #[test]
    fn two_digests_keep_separate_hashes() {
        let dark = digest(&rgba(16, 16, |_x, _y| [0, 0, 0, 255]), 16, 16);
        let split = digest(
            &rgba(16, 16, |x, _y| if x < 8 { [0, 0, 0, 255] } else { [255, 255, 255, 255] }),
            16,
            16,
        );
        assert_ne!(dark.hash, split.hash);
    }

    #[test]
    fn a_short_buffer_is_rejected() {
        let mut gray = [0_u8; GRAY_LEN];
        assert!(hash_into(&[0, 0, 0, 0], 2, 2, &mut gray).is_none());
    }

    fn fill(bytes: &mut [u8], width: u32, x: u32, y: i32, w: u32, h: u32, ink: u8) {
        let height =
            i32::try_from(bytes.len() / (usize::try_from(width).unwrap_or(1) * 4)).unwrap_or(0);
        let y0 = y.max(0);
        let y1 = (y.saturating_add(i32::try_from(h).unwrap_or(0))).min(height);
        let x1 = x.saturating_add(w).min(width);
        for row in y0..y1 {
            for col in x..x1 {
                let offset = (usize::try_from(row).unwrap_or(0)
                    * usize::try_from(width).unwrap_or(0)
                    + usize::try_from(col).unwrap_or(0))
                    * 4;
                bytes[offset] = ink;
                bytes[offset + 1] = ink;
                bytes[offset + 2] = ink;
                bytes[offset + 3] = 255;
            }
        }
    }

    /// A page of word-like bars. `scroll` shifts the bars. `caret` adds a blink.
    /// `dark` swaps the page to light text on a dark ground.
    fn page(scroll: i32, caret: bool, dark: bool) -> Vec<u8> {
        let width = 640_u32;
        let height = 360_u32;
        let bg = if dark { 16_u8 } else { 246 };
        let ink = if dark { 236_u8 } else { 18 };
        let mut bytes = vec![bg; usize::try_from(width * height * 4).unwrap_or(0)];
        for pixel in bytes.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
        let words: [(u32, u32); 6] =
            [(28, 72), (116, 44), (176, 96), (288, 52), (356, 128), (500, 64)];
        for line in 0..7_i32 {
            let y = 28 + line * 44 + scroll;
            for (x, w) in words {
                fill(&mut bytes, width, x, y, w, 14, ink);
            }
        }
        if caret {
            fill(&mut bytes, width, 572, 28 + 2 * 44, 2, 16, ink);
        }
        bytes
    }

    fn picture_distance(left: &[u8], right: &[u8], width: u32, height: u32) -> u32 {
        let left = digest(left, width, height);
        let right = digest(right, width, height);
        hamming(left.hash, right.hash)
    }

    #[test]
    fn fixture_pages_skip_a_blink_and_capture_scroll_and_theme() {
        let base = page(0, false, false);
        let identical = picture_distance(&base, &base, 640, 360);
        let blink = picture_distance(&base, &page(0, true, false), 640, 360);
        let scrolled = picture_distance(&base, &page(22, false, false), 640, 360);
        let theme = picture_distance(&base, &page(0, false, true), 640, 360);
        eprintln!("fixture distances identical={identical} blink={blink} scrolled={scrolled} theme={theme}");
        assert!(same_picture(identical), "identical distance {identical}");
        assert!(same_picture(blink), "cursor blink distance {blink}");
        assert!(!same_picture(scrolled), "scrolled distance {scrolled}");
        assert!(!same_picture(theme), "dark/light distance {theme}");
    }

    fn scale_channel(value: u8, factor_millis: u32) -> u8 {
        let scaled = u32::from(value) * factor_millis / 1_000;
        u8::try_from(scaled.min(255)).unwrap_or(255)
    }

    fn scale_brightness(src: &[u8], factor_millis: u32) -> Vec<u8> {
        let mut out = src.to_vec();
        for pixel in out.as_chunks_mut::<4>().0 {
            pixel[0] = scale_channel(pixel[0], factor_millis);
            pixel[1] = scale_channel(pixel[1], factor_millis);
            pixel[2] = scale_channel(pixel[2], factor_millis);
        }
        out
    }

    fn next_u32(state: &mut u64) -> u32 {
        *state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        u32::try_from(*state >> 33).unwrap_or(0)
    }

    #[test]
    fn brightness_within_two_percent_stays_inside_four_bits() {
        let width = 160_u32;
        let height = 96_u32;
        let mut state = 0xA11E_5EED_u64;
        let mut close = 0_u32;
        let mut cases = 0_u32;
        for _ in 0..200 {
            let mut image = vec![80_u8; usize::try_from(width * height * 4).unwrap_or(0)];
            for pixel in image.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
            for _ in 0..12 {
                let x = next_u32(&mut state) % width;
                let y = i32::try_from(next_u32(&mut state) % height).unwrap_or(0);
                let w = 8 + next_u32(&mut state) % 48;
                let h = 8 + next_u32(&mut state) % 32;
                let ink = u8::try_from(next_u32(&mut state) % 256).unwrap_or(0);
                fill(&mut image, width, x, y, w, h, ink);
            }
            for factor in [980_u32, 1_020] {
                let shifted = scale_brightness(&image, factor);
                let distance = picture_distance(&image, &shifted, width, height);
                if distance <= SAME_DISTANCE {
                    close += 1;
                }
                cases += 1;
            }
        }
        eprintln!("brightness {close} of {cases} within {SAME_DISTANCE} bits");
        assert!(close * 100 >= cases * 95, "{close} of {cases} stayed within {SAME_DISTANCE} bits");
    }
}
