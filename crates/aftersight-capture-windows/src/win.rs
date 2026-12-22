//! The Windows calls. Depends on the `windows` crate only, so it builds on
//! the Windows CI leg without `aftersight-capture`. API names and
//! signatures (windows 0.101) are recorded in ADR 0044 "As built".

mod access;
mod affinity;
mod dpi;
#[cfg(feature = "capture")]
mod governor;
mod hooks;
mod jpeg;
mod ocr;
mod screen;
mod uia;
mod util;
mod wgc;
mod windows_list;

pub use access::{
    capture_access, open_settings, request_borderless, AccessState, CaptureAccess,
    BORDERLESS_SETTINGS_URI, ONBOARDING_EXPLANATION, PROGRAMMATIC_SETTINGS_URI,
};
pub use affinity::{exclude_own_windows, set_exclude_from_capture};
pub use dpi::ensure_per_monitor_v2;
#[cfg(feature = "capture")]
pub use governor::governor_sources;
pub use hooks::WinHooks;
pub use jpeg::{decode_jpeg, DECODE_MAX_EDGE};
pub use ocr::WinOcr;
pub use screen::WinScreen;
pub use uia::UiaReader;
pub use util::ComApartment;
