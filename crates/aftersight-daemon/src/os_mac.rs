//! The macOS half of the desktop boot ([`crate::desktop`]): `ScreenCaptureKit`
//! capture, the Accessibility text source, Vision OCR, the `CGEvent` and
//! workspace trigger source, Core Graphics JPEG decoding, and the TCC
//! prompts. `os_win.rs` has the same items for Windows.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use aftersight_api::{PermissionGrants, PermissionKind};
use aftersight_capture::{OcrEngine, ScreenSource, SystemState, TextSource, Trigger};
use aftersight_capture_macos::{
    accessibility_trusted, preflight_screen_recording, prompt_accessibility,
    request_screen_recording, AllowedMonitors, MacOcrEngine, MacScreenSource, MacTextSource,
    MacTriggerSource, ScreenOptions,
};
use aftersight_config::{Monitors, Settings};
use aftersight_core::CoreError;
use futures_core::Stream;

/// Bundle id of the desktop app. Its windows are never captured.
pub(crate) const OWN_APP_IDS: &[&str] = &["com.aftersight.app"];

/// Keychain service override for the planted-fixture test
/// (`tests/key_missing.rs`). Only in `test-keystore` builds, which a release
/// build refuses to compile; the shipped daemon always uses
/// `com.aftersight.master`. Not an `AFTERSIGHT_*` name: the settings loader
/// refuses unknown ones.
#[cfg(feature = "test-keystore")]
const TEST_KEYCHAIN_SERVICE_ENV: &str = "AFTERSIGHTD_TEST_KEYCHAIN_SERVICE";

/// The login keychain item for this data directory.
pub(crate) fn keystore(data_dir: &std::path::Path) -> Arc<dyn aftersight_platform::KeyStore> {
    #[cfg(feature = "test-keystore")]
    if let Some(service) = std::env::var(TEST_KEYCHAIN_SERVICE_ENV)
        .ok()
        .filter(|service| service.starts_with("com.aftersight.test."))
    {
        return Arc::new(aftersight_platform::MacKeychain::with_service(&service));
    }
    aftersight_platform::keystore(data_dir)
}

/// Capture triggers plus lock, sleep and the macOS pause signals.
pub(crate) struct Triggers(Arc<MacTriggerSource>);

impl Triggers {
    pub(crate) fn start(settings: &Settings) -> Self {
        Self(Arc::new(MacTriggerSource::start(Duration::from_secs(u64::from(
            settings.capture.idle_capture_interval_secs,
        )))))
    }

    pub(crate) fn set_idle_captures(&self, enabled: bool) {
        self.0.set_idle_captures(enabled);
    }

    pub(crate) fn request_stop(&self) {
        self.0.request_stop();
    }

    pub(crate) fn stream(&self) -> Pin<Box<dyn Stream<Item = Trigger> + Send>> {
        Box::pin(MacTriggerSource::trigger_stream(&self.0))
    }
}

impl SystemState for Triggers {
    fn is_screen_locked(&self) -> bool {
        self.0.is_screen_locked()
    }

    fn is_paused(&self) -> bool {
        self.0.is_paused()
    }

    fn is_sleeping(&self) -> bool {
        self.0.is_sleeping()
    }
}

/// What the supervisor samples each second. Never prompts.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Status {
    pub(crate) screen_recording: bool,
    pub(crate) accessibility: bool,
    pub(crate) ocr_language: bool,
}

/// Screen, text and OCR sources for one pipeline.
pub(crate) struct ScreenKit {
    pub(crate) screen: Arc<dyn ScreenSource>,
    pub(crate) text: Arc<dyn TextSource>,
    pub(crate) ocr: Arc<dyn OcrEngine>,
}

impl ScreenKit {
    pub(crate) fn new(settings: &Settings) -> Self {
        let allowed = match &settings.capture.monitors {
            Monitors::All => AllowedMonitors::All,
            Monitors::List(ids) => AllowedMonitors::List(ids.clone()),
        };
        Self {
            screen: Arc::new(MacScreenSource::new(ScreenOptions {
                max_frame_dimension: settings.capture.max_frame_dimension,
                excluded_bundles: settings.privacy.excluded_bundle_ids.clone(),
                own_bundles: own_app_ids(),
                allowed,
                ..ScreenOptions::default()
            })),
            text: Arc::new(MacTextSource::start()),
            ocr: Arc::new(MacOcrEngine::new()),
        }
    }

    /// TCC grants are per process, not per source.
    #[allow(clippy::unused_self)]
    pub(crate) fn status(&self) -> Status {
        Status {
            screen_recording: preflight_screen_recording(),
            accessibility: accessibility_trusted(),
            ocr_language: true,
        }
    }
}

pub(crate) fn own_app_ids() -> Vec<String> {
    OWN_APP_IDS.iter().map(|&id| id.to_owned()).collect()
}

/// Screen Recording and Accessibility, with no prompt.
pub(crate) fn grants() -> PermissionGrants {
    PermissionGrants {
        screen_recording: preflight_screen_recording(),
        accessibility: accessibility_trusted(),
    }
}

/// Shows the TCC prompt for `kind`. Only the onboarding route calls this.
pub(crate) fn request(kind: PermissionKind) {
    match kind {
        PermissionKind::ScreenRecording => {
            let _ = request_screen_recording();
        }
        PermissionKind::Accessibility => {
            let _ = prompt_accessibility();
        }
    }
}

/// OCR for the stored-image backfill.
pub(crate) fn backfill_ocr() -> Arc<dyn OcrEngine> {
    Arc::new(MacOcrEngine::new())
}

/// Core Graphics JPEG decoding for the backfill.
pub(crate) fn decode_jpeg(jpeg: &[u8]) -> Result<(Vec<u8>, u32, u32), CoreError> {
    aftersight_capture_macos::decode_jpeg(jpeg)
}

/// `ScreenCaptureKit`, no notices.
pub(crate) fn platform_health(_settings: &Settings) -> aftersight_core::PlatformHealth {
    aftersight_core::PlatformHealth {
        os: "macos",
        capture_backend: Some("sck"),
        notices: Vec::new(),
        new_backend: false,
    }
}

/// `platform_info.os_version`: `ProductVersion` from `SystemVersion.plist`.
pub(crate) fn os_version() -> String {
    let plist = std::fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist")
        .unwrap_or_default();
    let version = plist
        .split("<key>ProductVersion</key>")
        .nth(1)
        .and_then(|rest| rest.split("<string>").nth(1))
        .and_then(|rest| rest.split("</string>").next())
        .map(str::trim)
        .filter(|version| !version.is_empty() && version.len() <= 32);
    version.map_or_else(|| "macOS".to_owned(), |version| format!("macOS {version}"))
}

/// Core Audio, `AVCaptureDevice` and the process tap.
pub(crate) fn audio_backend() -> Arc<dyn crate::phase1::AudioBackend> {
    Arc::new(crate::audio_runtime::MacAudioBackend)
}
