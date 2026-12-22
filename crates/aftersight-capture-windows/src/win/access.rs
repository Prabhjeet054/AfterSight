//! Whether Windows lets this user's processes use Windows.Graphics.Capture,
//! and the Settings pages onboarding links to.
//!
//! Capture runs as the signed-in user, with that user's rights; there is no
//! service. Windows 11 has screen-capture privacy toggles under Settings >
//! Privacy & security, opened directly by the documented URIs
//! `ms-settings:privacy-graphicscaptureprogrammatic` and
//! `ms-settings:privacy-graphicscapturewithoutborder` (the page's visible
//! label is not relied on). Where the page does not exist (Windows 10) the
//! link opens Settings' home page. The consent-store registry layout is not
//! documented, so it is never read: denial is detected from the API
//! (`RequestAccessAsync`, or `E_ACCESSDENIED` from a grab) and capture fails
//! closed.

use windows::core::{w, HSTRING, PCWSTR};
use windows::Graphics::Capture::{
    GraphicsCaptureAccess, GraphicsCaptureAccessKind, GraphicsCaptureSession,
};
use windows::Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

/// The Windows 11 privacy page for programmatic screen capture.
pub const PROGRAMMATIC_SETTINGS_URI: &str = "ms-settings:privacy-graphicscaptureprogrammatic";
/// The same page's "without border" toggle. Windows 11.
pub const BORDERLESS_SETTINGS_URI: &str = "ms-settings:privacy-graphicscapturewithoutborder";

/// Onboarding text for the Windows permission step.
pub const ONBOARDING_EXPLANATION: &str = "Aftersight captures as you, with your Windows account's \
rights, and never as a service. Windows may draw a yellow border around a window while it is \
being captured. If screen capture for apps is turned off in Settings > Privacy & security, \
Aftersight cannot capture and stays paused until you turn it back on.";

/// What Windows says about capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccessState {
    /// Capture is supported and not denied.
    Allowed,
    /// The user or policy denied it. Capture fails closed.
    Denied,
    /// Windows.Graphics.Capture is not supported here (Windows older than
    /// 1903, Server Core, a session without a desktop).
    Unsupported,
    /// No answer (`RequestAccessAsync` is missing before build 20348, or
    /// the app is unpackaged). The grab then decides: `E_ACCESSDENIED`
    /// there also fails closed.
    Unknown,
}

/// Both answers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureAccess {
    /// Programmatic capture (no picker).
    pub programmatic: AccessState,
    /// Capture without the yellow border.
    pub borderless: AccessState,
}

fn ask(kind: GraphicsCaptureAccessKind) -> AccessState {
    let Ok(operation) = GraphicsCaptureAccess::RequestAccessAsync(kind) else {
        return AccessState::Unknown;
    };
    match operation.join() {
        Ok(AppCapabilityAccessStatus::Allowed) => AccessState::Allowed,
        Ok(AppCapabilityAccessStatus::DeniedByUser | AppCapabilityAccessStatus::DeniedBySystem) => {
            AccessState::Denied
        }
        _ => AccessState::Unknown,
    }
}

/// Asks Windows. Blocking; may show nothing (no prompt is ever raised for
/// programmatic access from a desktop app).
#[must_use]
pub fn capture_access() -> CaptureAccess {
    if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
        return CaptureAccess {
            programmatic: AccessState::Unsupported,
            borderless: AccessState::Unsupported,
        };
    }
    CaptureAccess {
        programmatic: ask(GraphicsCaptureAccessKind::Programmatic),
        borderless: ask(GraphicsCaptureAccessKind::Borderless),
    }
}

/// Asks for borderless capture once; true when granted. The grab sets
/// `IsBorderRequired = false` only after this.
#[must_use]
pub fn request_borderless() -> bool {
    ask(GraphicsCaptureAccessKind::Borderless) == AccessState::Allowed
}

/// Opens a Settings page. Only the two URIs above are accepted: `false`
/// for another URI or when the shell refused.
#[must_use]
pub fn open_settings(uri: &str) -> bool {
    if uri != PROGRAMMATIC_SETTINGS_URI && uri != BORDERLESS_SETTINGS_URI {
        return false;
    }
    let target = HSTRING::from(uri);
    // SAFETY: both strings are NUL-terminated and outlive the call; no
    // window, parameters or directory.
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecute returns a value above 32 on success.
    result.0 as isize > 32
}

#[cfg(test)]
mod tests {
    use super::{capture_access, open_settings, AccessState};

    #[test]
    fn access_answers_without_a_prompt_and_only_known_pages_open() {
        let access = capture_access();
        assert_ne!(access.programmatic, AccessState::Denied, "CI runners do not deny capture");
        assert!(!open_settings("ms-settings:privacy-webcam"), "not one of ours");
        assert!(!open_settings("https://example.org"));
    }
}
