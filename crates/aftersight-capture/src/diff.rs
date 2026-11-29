//! Perceptual hash. The grayscale samples live on the stack, not the heap.

/// Side of the downsample grid, in pixels.
pub const DIFF_WIDTH: u32 = 64;
/// Side of the downsample grid, in pixels.
pub const DIFF_HEIGHT: u32 = 36;
/// Frames at or below this Hamming distance are the same picture.
pub const SAME_DISTANCE: u32 = 4;

/// 64-bit dHash of an RGBA buffer.
///
/// The image is sampled down to 64×36 grayscale on the stack, then to a 9×8
/// grid whose horizontal neighbors become the bits. `None` means the buffer
/// does not contain `width * height * 4` bytes.
#[must_use]
pub fn perceptual_hash(rgba: &[u8], width: u32, height: u32) -> Option<u64> {
    if width == 0 || height == 0 {
        return None;
    }
    let pixels = usize::try_from(width).ok()?.checked_mul(usize::try_from(height).ok()?)?;
    let bytes = pixels.checked_mul(4)?;
    if rgba.len() < bytes {
        return None;
    }
    let mut gray = [0_u8; (DIFF_WIDTH as usize) * (DIFF_HEIGHT as usize)];
    for y in 0..DIFF_HEIGHT {
        let source_y = (y * height) / DIFF_HEIGHT;
        for x in 0..DIFF_WIDTH {
            let source_x = (x * width) / DIFF_WIDTH;
            let offset = (usize::try_from(source_y).ok()? * usize::try_from(width).ok()?
                + usize::try_from(source_x).ok()?)
                * 4;
            let red = u16::from(rgba[offset]);
            let green = u16::from(rgba[offset + 1]);
            let blue = u16::from(rgba[offset + 2]);
            gray[usize::try_from(y).unwrap_or(0) * usize::try_from(DIFF_WIDTH).unwrap_or(0)
                + usize::try_from(x).unwrap_or(0)] =
                u8::try_from((red * 54 + green * 183 + blue * 19) >> 8).unwrap_or(0);
        }
    }
    let mut bits = 0_u64;
    let mut bit = 0_u32;
    for y in 0..8_u32 {
        let row = usize::try_from(y * (DIFF_HEIGHT / 8)).unwrap_or(0)
            * usize::try_from(DIFF_WIDTH).unwrap_or(0);
        let mut previous = gray[row];
        for x in 1..9_u32 {
            let sample_x = x * (DIFF_WIDTH / 9);
            let sample = gray[row + usize::try_from(sample_x).unwrap_or(0)];
            if sample > previous {
                bits |= 1_u64 << bit;
            }
            bit += 1;
            previous = sample;
        }
    }
    let _ = bit;
    Some(bits)
}

/// Hamming distance between two hashes.
#[must_use]
pub const fn hamming(left: u64, right: u64) -> u32 {
    (left ^ right).count_ones()
}

/// Grabs one frame into the pool and reports whether the picture changed.
///
/// The buffer returns to the pool before this function returns. After a
/// warm-up grab of the same size, the body does not allocate.
///
/// # Errors
///
/// Returns the backend error when capture fails, the deadline has passed, or
/// the buffer is too small for its dimensions.
pub fn grab_and_diff(
    screen: &dyn crate::ScreenSource,
    pool: &std::sync::Arc<crate::BufferPool>,
    previous: &mut Option<u64>,
    monitor_id: i64,
    deadline: std::time::Instant,
) -> Result<bool, aftersight_core::CoreError> {
    let mut pooled = pool.checkout();
    let buffer = pooled.get_mut();
    screen.capture(monitor_id, deadline, buffer)?;
    let hash = perceptual_hash(buffer.bytes(), buffer.width(), buffer.height())
        .ok_or_else(crate::CaptureError::backend_error)?;
    let changed = match *previous {
        None => true,
        Some(prior) => hamming(prior, hash) > SAME_DISTANCE,
    };
    *previous = Some(hash);
    Ok(changed)
}
