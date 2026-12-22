//! The Windows calls: WASAPI (`IMMDeviceEnumerator`, `IAudioClient`,
//! `IAudioCaptureClient`, `ActivateAudioInterfaceAsync`), audio sessions,
//! Toolhelp, the registry and top-level windows. Builds on Windows only.
//! API names and signatures (windows 0.101) are recorded in ADR 0044,
//! "As built (P2-07)".

mod com;
mod endpoints;
mod notify;
mod os;
mod processes;
mod registry;
mod sessions;
mod stream;
mod windows_list;

pub use notify::DeviceNotifier;
pub use os::{WinAudioOs, WinStream};
