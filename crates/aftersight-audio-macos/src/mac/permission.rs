//! Microphone permission through `AVCaptureDevice`.
//!
//! [`microphone_permission`] reads the status and never prompts; the
//! supervisor polls it. [`request_microphone_access`] shows the system prompt
//! and is for the audio consent button only (Prompt 12): nothing in this crate
//! calls it, and the daemon must not call it at startup.

use aftersight_core::CoreError;
use block2::RcBlock;
use objc2::runtime::Bool;
use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};

use aftersight_audio::engine::mic::MicPermission;

/// The microphone permission, without prompting. An unknown status is treated
/// as `Denied`, which never opens the microphone.
#[must_use]
pub fn microphone_permission() -> MicPermission {
    // SAFETY: `AVMediaTypeAudio` is an immutable framework constant, read
    // after AVFoundation is linked; it is `Some` on every supported macOS.
    let Some(audio) = (unsafe { AVMediaTypeAudio }) else {
        return MicPermission::Denied;
    };
    // SAFETY: the class method accepts AVMediaTypeAudio (it throws only for
    // other media types), has no side effects, and does not show UI.
    let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(audio) };
    match status {
        AVAuthorizationStatus::Authorized => MicPermission::Authorized,
        AVAuthorizationStatus::NotDetermined => MicPermission::NotDetermined,
        AVAuthorizationStatus::Restricted => MicPermission::Restricted,
        _ => MicPermission::Denied,
    }
}

/// Shows the microphone prompt when the status is `NotDetermined`; otherwise
/// answers with the stored decision. `done` runs on an arbitrary queue.
///
/// Call this from the audio consent button only (Prompt 12).
///
/// # Errors
///
/// [`CoreError::permission`] when the `AVFoundation` media type is missing.
pub fn request_microphone_access(
    done: impl Fn(bool) + Send + Sync + 'static,
) -> Result<(), CoreError> {
    // SAFETY: as in `microphone_permission`.
    let Some(audio) = (unsafe { AVMediaTypeAudio }) else {
        return Err(CoreError::permission("the microphone media type is unavailable"));
    };
    let block = RcBlock::new(move |granted: Bool| done(granted.as_bool()));
    // SAFETY: AVMediaTypeAudio is an accepted media type, and the block is a
    // heap block AVFoundation copies and may call once from any queue; it
    // captures only `Send + Sync` state.
    unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(audio, &block) };
    Ok(())
}
