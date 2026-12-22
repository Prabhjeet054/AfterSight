//! macOS-only system-audio facts: the first macOS with process taps.

use aftersight_audio::engine::system::Unavailable;

/// The first macOS with Core Audio process taps.
pub const SYSTEM_AUDIO_MIN_MACOS: (u32, u32) = (14, 2);

/// Whether taps can run, from the OS version and whether the tap symbols resolved.
///
/// # Errors
///
/// The [`Unavailable`] reason.
pub fn availability(major: u32, minor: u32, tap_api: bool) -> Result<(), Unavailable> {
    if (major, minor) < SYSTEM_AUDIO_MIN_MACOS {
        return Err(Unavailable::OsTooOld { major, minor });
    }
    if !tap_api {
        return Err(Unavailable::TapApiMissing);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taps_need_macos_14_2_and_the_symbols() {
        assert_eq!(availability(14, 1, true), Err(Unavailable::OsTooOld { major: 14, minor: 1 }));
        assert_eq!(availability(13, 6, true), Err(Unavailable::OsTooOld { major: 13, minor: 6 }));
        assert_eq!(availability(14, 2, false), Err(Unavailable::TapApiMissing));
        assert_eq!(availability(14, 2, true), Ok(()));
        assert_eq!(availability(15, 0, true), Ok(()));
    }
}
