//! Registry reads: the OS build, microphone privacy and the capability
//! consent store.
//!
//! The consent store layout (`CapabilityAccessManager\ConsentStore`, its
//! `Value` strings and the `NonPackaged` subkeys with `LastUsedTimeStart` /
//! `LastUsedTimeStop`) is not documented by Microsoft. It is read only as a
//! cross-check (ADR 0044 (As built, P2-07)): privacy is decided by the activation result
//! (`E_ACCESSDENIED`), and "another app records" by audio sessions.

use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER,
    HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_QWORD, RRF_RT_REG_SZ,
};

use crate::model::MicPrivacy;
use crate::rules;

const CONSENT: &str =
    r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone";
const NON_PACKAGED: &str = r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone\NonPackaged";
const VERSION: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";

fn string(root: HKEY, key: &str, value: &str) -> Option<String> {
    let key = HSTRING::from(key);
    let value = HSTRING::from(value);
    let mut buffer = [0_u16; 256];
    let mut len = u32::try_from(size_of_val(&buffer)).unwrap_or(0);
    // SAFETY: `buffer` holds `len` writable bytes; the key and value names
    // are NUL-terminated HSTRINGs that outlive the call.
    let status = unsafe {
        RegGetValueW(
            root,
            &key,
            &value,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&raw mut len),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let units = (len as usize / 2).min(buffer.len());
    let end = buffer[..units].iter().position(|&unit| unit == 0).unwrap_or(units);
    Some(String::from_utf16_lossy(&buffer[..end]))
}

fn qword(root: HKEY, key: &str, value: &str) -> Option<u64> {
    let key = HSTRING::from(key);
    let value = HSTRING::from(value);
    let mut data = 0_u64;
    let mut len = u32::try_from(size_of::<u64>()).unwrap_or(0);
    // SAFETY: `data` holds `len` writable bytes.
    let status = unsafe {
        RegGetValueW(
            root,
            &key,
            &value,
            RRF_RT_REG_QWORD,
            None,
            Some((&raw mut data).cast()),
            Some(&raw mut len),
        )
    };
    (status == ERROR_SUCCESS).then_some(data)
}

/// The OS build (`CurrentBuildNumber`), 0 when unreadable. Read from the
/// registry because `GetVersionEx` reports what the manifest declares.
pub(crate) fn build() -> u32 {
    string(HKEY_LOCAL_MACHINE, VERSION, "CurrentBuildNumber")
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

/// Microphone privacy: the device-wide switch, the user's switch and the
/// desktop-apps switch.
pub(crate) fn mic_privacy() -> MicPrivacy {
    let machine = string(HKEY_LOCAL_MACHINE, CONSENT, "Value");
    let user = string(HKEY_CURRENT_USER, CONSENT, "Value");
    let desktop = string(HKEY_CURRENT_USER, NON_PACKAGED, "Value");
    rules::privacy(&[machine.as_deref(), user.as_deref(), desktop.as_deref()])
}

/// Desktop apps the consent store shows recording now.
pub(crate) fn consent_in_use() -> Vec<String> {
    let mut entries = Vec::new();
    let mut key = HKEY::default();
    let path = HSTRING::from(NON_PACKAGED);
    // SAFETY: `key` receives an open handle, closed below.
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, &path, None, KEY_READ, &raw mut key) }
        != ERROR_SUCCESS
    {
        return Vec::new();
    }
    let mut name = [0_u16; 512];
    for index in 0..1_024_u32 {
        let mut len = u32::try_from(name.len()).unwrap_or(0);
        // SAFETY: `name` holds `len` UTF-16 units; the class and time out
        // pointers are not asked for.
        let status = unsafe {
            RegEnumKeyExW(
                key,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &raw mut len,
                None,
                Some(PWSTR::null()),
                None,
                None,
            )
        };
        if status != ERROR_SUCCESS {
            break;
        }
        let subkey = String::from_utf16_lossy(&name[..(len as usize).min(name.len())]);
        let full = format!(r"{NON_PACKAGED}\{subkey}");
        let start = qword(HKEY_CURRENT_USER, &full, "LastUsedTimeStart").unwrap_or(0);
        let stop = qword(HKEY_CURRENT_USER, &full, "LastUsedTimeStop").unwrap_or(0);
        entries.push((subkey, start, stop));
    }
    // SAFETY: `key` was opened above and is closed once.
    let _ = unsafe { RegCloseKey(key) };
    rules::consent_in_use(&entries)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_build_is_read() {
        assert!(super::build() >= 17_763, "a supported Windows build");
        let _ = super::mic_privacy();
        let _ = super::consent_in_use();
    }
}
