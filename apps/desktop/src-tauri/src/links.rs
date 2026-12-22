//! External links. The webview names a link; this module owns the URL.
//!
//! The webview can never pass a URL, so it cannot open an arbitrary address or
//! a `file:` path. Each URL is fixed at compile time and opened in the default
//! browser or in the system settings: with `/usr/bin/open` on macOS, with
//! `%SystemRoot%\explorer.exe` on Windows (which hands `ms-settings:` and
//! `https:` to their registered handlers).

use serde::Deserialize;

/// The links the UI may open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Link {
    /// System Settings > Privacy & Security > Screen & System Audio Recording.
    /// Windows: Settings > Privacy & security, screen capture for apps.
    ScreenRecordingSettings,
    /// System Settings > Privacy & Security > Accessibility. Windows has no
    /// such grant (UI Automation needs none): the same privacy page as
    /// screen capture.
    AccessibilitySettings,
    /// System Settings > Privacy & Security > Microphone. Windows:
    /// Settings > Privacy & security > Microphone.
    MicrophoneSettings,
    /// The recording-consent table, `docs/LEGAL_AUDIO.md`.
    AudioLaw,
    /// The privacy page in the source repository.
    PrivacyPolicy,
    /// The project home page.
    Project,
    /// Ollama's site, for installing a local chat model.
    Ollama,
}

impl Link {
    /// Every link, for tests.
    pub const ALL: [Self; 7] = [
        Self::ScreenRecordingSettings,
        Self::AccessibilitySettings,
        Self::MicrophoneSettings,
        Self::AudioLaw,
        Self::PrivacyPolicy,
        Self::Project,
        Self::Ollama,
    ];

    /// The fixed URL for this link.
    #[must_use]
    pub const fn url(self) -> &'static str {
        match self {
            #[cfg(not(windows))]
            Self::ScreenRecordingSettings => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
            }
            #[cfg(not(windows))]
            Self::AccessibilitySettings => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            }
            #[cfg(not(windows))]
            Self::MicrophoneSettings => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
            }
            // The page the capture adapter opens too
            // (aftersight-capture-windows `PROGRAMMATIC_SETTINGS_URI`).
            #[cfg(windows)]
            Self::ScreenRecordingSettings | Self::AccessibilitySettings => {
                "ms-settings:privacy-graphicscaptureprogrammatic"
            }
            #[cfg(windows)]
            Self::MicrophoneSettings => "ms-settings:privacy-microphone",
            Self::AudioLaw => {
                "https://github.com/Prabhjeet054/AfterSight/blob/main/docs/LEGAL_AUDIO.md"
            }
            Self::PrivacyPolicy => {
                "https://github.com/Prabhjeet054/AfterSight/blob/main/docs/PRIVACY.md"
            }
            Self::Project => "https://github.com/Prabhjeet054/AfterSight",
            Self::Ollama => "https://ollama.com",
        }
    }
}

/// Opens `link` outside the app.
///
/// # Errors
///
/// A fixed sentence when `open` cannot be run or fails.
#[cfg(not(windows))]
pub fn open(link: Link) -> Result<(), crate::error::CommandError> {
    let status = std::process::Command::new("/usr/bin/open")
        .arg("--")
        .arg(link.url())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    match status {
        Ok(status) if status.success() => Ok(()),
        _ => Err(crate::error::CommandError::service("the link could not be opened")),
    }
}

/// Opens `link` outside the app, through `%SystemRoot%\explorer.exe` by full
/// path: never through `PATH` or `cmd /c start`, so nothing parses the URL as
/// a command line.
///
/// # Errors
///
/// A fixed sentence when explorer cannot be started. Its exit status says
/// nothing (it is 1 even when the target opened), so it is not read.
#[cfg(windows)]
pub fn open(link: Link) -> Result<(), crate::error::CommandError> {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let spawned = std::process::Command::new(std::path::Path::new(&root).join("explorer.exe"))
        .arg(link.url())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match spawned {
        Ok(_) => Ok(()),
        Err(_) => Err(crate::error::CommandError::service("the link could not be opened")),
    }
}

#[cfg(test)]
mod tests {
    use super::Link;

    #[test]
    fn links_are_https_or_system_settings_only() {
        for link in Link::ALL {
            let url = link.url();
            assert!(
                url.starts_with("https://github.com/Prabhjeet054/AfterSight")
                    || url.starts_with("x-apple.systempreferences:com.apple.preference.security?")
                    || url.starts_with("ms-settings:privacy-")
                    || url == "https://ollama.com",
                "{url}"
            );
            assert!(!url.contains(char::is_whitespace));
        }
    }

    #[test]
    fn the_webview_names_links_and_cannot_send_urls() {
        let named: Link = serde_json::from_str(r#""privacy_policy""#).expect("named");
        assert_eq!(named, Link::PrivacyPolicy);
        assert!(serde_json::from_str::<Link>(r#""https://evil.example""#).is_err());
    }
}
