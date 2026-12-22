//! macOS meeting signals: Core Audio process and device state through the
//! control threads, and apps and window titles from the window server.
//!
//! The front app is the owner of the frontmost on-screen window (as in
//! screen capture: `NSWorkspace` reports `loginwindow` without a window
//! server connection). Window titles need Screen Recording permission,
//! which screen capture already holds; without it titles are absent and
//! detection falls back to apps and the microphone. Titles are not logged.

use std::collections::HashMap;
use std::ptr::NonNull;
use std::time::Instant;

use objc2_app_kit::{NSRunningApplication, NSWorkspace};
use objc2_core_foundation::{
    CFDictionary, CFGetTypeID, CFNumber, CFNumberType, CFString, CFType, ConcreteType,
};
use objc2_core_graphics::{
    kCGNullWindowID, kCGWindowLayer, kCGWindowName, kCGWindowOwnerPID, CGWindowListCopyWindowInfo,
    CGWindowListOption,
};

use aftersight_audio::WindowSignal;

use aftersight_audio::engine::mic::MicPlatform;
use aftersight_audio::engine::signals::{AppUse, AudioUse, MeetingPlatform};
use aftersight_audio::engine::system::SystemPlatform;

/// Most windows read from one window list.
const MAX_LISTED: usize = 512;

/// The macOS [`MeetingPlatform`]. Core Audio is read only through the two
/// platforms' snapshot queries (their control threads and deadlines), which
/// open nothing and cannot prompt; the daemon passes the microphone and
/// system-audio backends it already created after consent.
pub struct MacMeetingPlatform<M, S> {
    mic: M,
    system: S,
}

impl<M: MicPlatform, S: SystemPlatform> MacMeetingPlatform<M, S> {
    /// Reads Core Audio through `mic`'s and `system`'s snapshots.
    #[must_use]
    pub const fn new(mic: M, system: S) -> Self {
        Self { mic, system }
    }
}

impl<M: MicPlatform + 'static, S: SystemPlatform + 'static> MeetingPlatform
    for MacMeetingPlatform<M, S>
{
    fn audio(&self, deadline: Instant) -> AudioUse {
        let system = self.system.snapshot(deadline);
        let mic = self.mic.snapshot(deadline);
        AudioUse {
            processes: system.as_ref().map_or_else(Vec::new, |found| found.processes.clone()),
            own_pid: system.map_or(-1, |found| found.own_pid),
            default_input_running: mic.and_then(|found| found.default_input_running),
        }
    }

    fn apps(&self) -> AppUse {
        let mut bundles = HashMap::new();
        let mut bundle_of = |pid: i32| -> Option<String> {
            bundles.entry(pid).or_insert_with(|| bundle_for_pid(pid)).clone()
        };
        let mut frontmost = None;
        let mut windows = Vec::new();
        for (pid, layer, title) in on_screen_windows() {
            let Some(bundle) = bundle_of(pid) else {
                continue;
            };
            if layer != 0 {
                continue;
            }
            if frontmost.is_none() {
                frontmost = Some(bundle.clone());
            }
            if let Some(title) = title.filter(|title| !title.is_empty()) {
                windows.push(WindowSignal { bundle, title });
            }
        }
        let mut running: Vec<String> = NSWorkspace::sharedWorkspace()
            .runningApplications()
            .iter()
            .filter_map(|app| app.bundleIdentifier().map(|id| id.to_string()))
            .collect();
        running.extend(bundles.into_values().flatten());
        AppUse { frontmost, running, windows }
    }
}

fn bundle_for_pid(pid: i32) -> Option<String> {
    let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
    app.bundleIdentifier().map(|id| id.to_string())
}

/// `(owner pid, layer, title)` of on-screen windows, front to back.
fn on_screen_windows() -> Vec<(i32, i32, Option<String>)> {
    // SAFETY: the keys are process-lifetime Core Graphics constants.
    // `CGWindowListCopyWindowInfo` copies the list; the owner pid, the
    // layer, and the title are read from it. Nothing is logged.
    let (layer_key, pid_key, name_key) =
        unsafe { (kCGWindowLayer, kCGWindowOwnerPID, kCGWindowName) };
    let Some(info) = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        kCGNullWindowID,
    ) else {
        return Vec::new();
    };
    let mut windows = Vec::new();
    let count = info.count().min(MAX_LISTED.try_into().unwrap_or(isize::MAX));
    for index in 0..count {
        // SAFETY: `index` is inside `0..count`, which is at most the list's
        // length. The pointer is borrowed from `info` for this iteration.
        let raw = unsafe { info.value_at_index(index) };
        let Some(ptr) = NonNull::new(raw.cast_mut()) else {
            continue;
        };
        // SAFETY: `ptr` is a non-null CF object borrowed from `info`, which is alive for this loop.
        let cf = unsafe { ptr.cast::<CFType>().as_ref() };
        if CFGetTypeID(Some(cf)) != CFDictionary::type_id() {
            continue;
        }
        // SAFETY: the type id check above proved this object is a `CFDictionary`.
        let dict = unsafe { ptr.cast::<CFDictionary>().as_ref() };
        let (Some(pid), Some(layer)) = (dict_i32(dict, pid_key), dict_i32(dict, layer_key)) else {
            continue;
        };
        windows.push((pid, layer, dict_string(dict, name_key)));
    }
    windows
}

fn dict_value<'a>(dict: &'a CFDictionary, key: &CFString) -> Option<&'a CFType> {
    // SAFETY: `key` is a live `CFString`. The returned pointer is borrowed
    // from `dict`, which outlives the returned reference.
    let raw = unsafe { dict.value(std::ptr::from_ref(key).cast()) };
    let ptr = NonNull::new(raw.cast_mut())?;
    // SAFETY: `ptr` is a non-null CF object borrowed from `dict`.
    Some(unsafe { ptr.cast::<CFType>().as_ref() })
}

fn dict_i32(dict: &CFDictionary, key: &CFString) -> Option<i32> {
    let value = dict_value(dict, key)?;
    if CFGetTypeID(Some(value)) != CFNumber::type_id() {
        return None;
    }
    // SAFETY: the type id check above proved this object is a `CFNumber`.
    let number = unsafe { &*std::ptr::from_ref(value).cast::<CFNumber>() };
    let mut out = 0_i32;
    // SAFETY: `out` is a writable `i32`. `SInt32Type` matches that layout.
    // The call only writes `out` when it returns true.
    let ok = unsafe { number.value(CFNumberType::SInt32Type, std::ptr::from_mut(&mut out).cast()) };
    ok.then_some(out)
}

fn dict_string(dict: &CFDictionary, key: &CFString) -> Option<String> {
    let value = dict_value(dict, key)?;
    if CFGetTypeID(Some(value)) != CFString::type_id() {
        return None;
    }
    // SAFETY: the type id check above proved this object is a `CFString`.
    let text = unsafe { &*std::ptr::from_ref(value).cast::<CFString>() };
    Some(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads the window list and the running apps: no prompt (titles are
    /// simply absent without Screen Recording), nothing printed but counts.
    #[test]
    fn the_window_list_reads_without_a_prompt() {
        let windows = on_screen_windows();
        assert!(windows.len() <= MAX_LISTED);
        let running = NSWorkspace::sharedWorkspace().runningApplications().count();
        assert!(running > 0, "this test process runs among others");
    }
}
