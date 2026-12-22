//! Per-monitor DPI awareness v2, so window, monitor and UI Automation
//! rectangles and WGC frames all share physical pixels.

use std::sync::OnceLock;

use windows::Win32::UI::HiDpi::{
    GetAwarenessFromDpiAwarenessContext, GetThreadDpiAwarenessContext,
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    DPI_AWARENESS_PER_MONITOR_AWARE,
};

/// Makes the process per-monitor DPI aware (v2) once. True when it is,
/// including when a manifest or an earlier call already set it (the set
/// call then fails with access denied).
pub fn ensure_per_monitor_v2() -> bool {
    static AWARE: OnceLock<bool> = OnceLock::new();
    *AWARE.get_or_init(|| {
        // SAFETY: plain call with a predefined context handle.
        if unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
            .is_ok()
        {
            return true;
        }
        // SAFETY: plain calls; the context handle is the thread's own.
        let awareness =
            unsafe { GetAwarenessFromDpiAwarenessContext(GetThreadDpiAwarenessContext()) };
        awareness == DPI_AWARENESS_PER_MONITOR_AWARE
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_process_ends_up_per_monitor_aware() {
        assert!(super::ensure_per_monitor_v2());
        assert!(super::ensure_per_monitor_v2(), "idempotent");
    }
}
