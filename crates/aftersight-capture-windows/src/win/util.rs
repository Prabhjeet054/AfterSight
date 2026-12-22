//! Small helpers: handles as integers, process image names, the COM
//! apartment guard, product versions.

use std::os::windows::ffi::OsStringExt;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, RPC_E_CHANGED_MODE};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, VS_FIXEDFILEINFO,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// An `HWND` as the integer the portable layer carries.
pub(crate) fn hwnd_id(hwnd: HWND) -> u64 {
    hwnd.0 as usize as u64
}

/// The `HWND` for an integer from [`hwnd_id`].
pub(crate) fn hwnd_from(id: u64) -> HWND {
    HWND(usize::try_from(id).unwrap_or(0) as *mut core::ffi::c_void)
}

/// The full image path of `pid`, or `None` (gone, or not queryable).
pub(crate) fn image_path(pid: u32) -> Option<String> {
    // SAFETY: plain call; the handle is closed below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buffer = vec![0_u16; 32_768];
    let mut len = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
    // SAFETY: `process` has query rights; `buffer` holds `len` UTF-16 units
    // and Windows writes the length used back to `len`.
    let read = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &raw mut len,
        )
    };
    // SAFETY: `process` came from OpenProcess above and is closed once.
    let _ = unsafe { CloseHandle(process) };
    read.ok()?;
    buffer.truncate(len as usize);
    Some(std::ffi::OsString::from_wide(&buffer).to_string_lossy().into_owned())
}

/// The product major version of the file at `path` (`VS_FIXEDFILEINFO`).
pub(crate) fn product_major(path: &str) -> Option<u32> {
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is NUL-terminated and outlives the call.
    let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(wide.as_ptr()), None) };
    if size == 0 || size > 1 << 20 {
        return None;
    }
    let mut data = vec![0_u8; size as usize];
    // SAFETY: `data` holds `size` writable bytes.
    unsafe { GetFileVersionInfoW(PCWSTR(wide.as_ptr()), None, size, data.as_mut_ptr().cast()) }
        .ok()?;
    let mut info: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut len = 0_u32;
    let root: Vec<u16> = "\\".encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `data` is the version block just read; `info` receives a
    // pointer into it, valid while `data` lives.
    let found = unsafe {
        VerQueryValueW(data.as_ptr().cast(), PCWSTR(root.as_ptr()), &raw mut info, &raw mut len)
    };
    if !found.as_bool()
        || info.is_null()
        || (len as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>()
    {
        return None;
    }
    // SAFETY: Windows returned at least one VS_FIXEDFILEINFO at `info`,
    // inside `data`; read_unaligned copes with any alignment.
    let fixed = unsafe { std::ptr::read_unaligned(info.cast::<VS_FIXEDFILEINFO>()) };
    Some(fixed.dwProductVersionMS >> 16)
}

/// Joins the multithreaded COM apartment for this thread (WinRT, UI
/// Automation, Direct3D interop) and leaves it on drop when it joined.
pub struct ComApartment {
    joined: bool,
}

impl ComApartment {
    /// Joins the MTA. A thread already in an STA keeps it (and this guard
    /// then does nothing on drop).
    #[must_use]
    pub fn mta() -> Self {
        // SAFETY: plain call with no reserved pointer.
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self { joined: result.is_ok() && result != RPC_E_CHANGED_MODE }
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.joined {
            // SAFETY: balances the successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{hwnd_from, hwnd_id, image_path, product_major, ComApartment};

    #[test]
    fn handles_round_trip_and_this_process_has_an_image_and_a_version_or_none() {
        assert_eq!(hwnd_id(hwnd_from(0x1234)), 0x1234);
        let me = image_path(std::process::id()).expect("own image");
        assert!(me.to_lowercase().ends_with(".exe"), "{me}");
        assert!(image_path(u32::MAX - 3).is_none());
        let system = std::env::var("SystemRoot").expect("SystemRoot");
        assert!(product_major(&format!(r"{system}\System32\notepad.exe"))
            .is_some_and(|major| major >= 10));
        let _com = ComApartment::mta();
    }
}
