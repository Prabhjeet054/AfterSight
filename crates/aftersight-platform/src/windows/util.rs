//! Small Windows helpers: NUL-terminated UTF-16 strings, owned handles, and
//! the SID of a token's user.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TokenUser, PSID, TOKEN_QUERY, TOKEN_USER};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// A NUL-terminated UTF-16 copy of a string, for `PCWSTR` parameters.
pub(crate) struct Wide(Vec<u16>);

impl Wide {
    /// `None` when `text` holds a NUL, which Windows would read as the end.
    pub(crate) fn new(text: impl AsRef<OsStr>) -> Option<Self> {
        let mut units: Vec<u16> = text.as_ref().encode_wide().collect();
        if units.contains(&0) {
            return None;
        }
        units.push(0);
        Some(Self(units))
    }

    /// Valid while `self` lives.
    pub(crate) fn pcwstr(&self) -> PCWSTR {
        PCWSTR(self.0.as_ptr())
    }

    /// The UTF-16 units with the trailing NUL, as bytes (for `REG_SZ`).
    pub(crate) fn as_bytes_with_nul(&self) -> Vec<u8> {
        self.0.iter().flat_map(|unit| unit.to_le_bytes()).collect()
    }
}

/// A kernel handle closed on drop.
pub(crate) struct Handle(pub(crate) HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            // SAFETY: this value owns the handle (every constructor takes a
            // fresh handle from an Open* call) and it is closed exactly once.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Frees a `LocalAlloc` result on drop.
pub(crate) struct Local(pub(crate) *mut core::ffi::c_void);

impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from an API documented to allocate with
            // LocalAlloc (ConvertSidToStringSidW, the security descriptor APIs,
            // CryptProtectData) and is freed exactly once.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0)));
            }
        }
    }
}

/// The string form (`S-1-5-21-...`) of `sid`.
pub(crate) fn sid_string(sid: PSID) -> Option<String> {
    if sid.0.is_null() {
        return None;
    }
    let mut text = PWSTR::null();
    // SAFETY: `sid` points to a valid SID for the duration of the call (the
    // caller holds the buffer it lives in); `text` receives a LocalAlloc'd
    // string that `Local` frees.
    unsafe { ConvertSidToStringSidW(sid, &raw mut text) }.ok()?;
    let _free = Local(text.0.cast());
    // SAFETY: on success `text` is a NUL-terminated UTF-16 string that stays
    // allocated until `_free` drops after this read.
    unsafe { text.to_string() }.ok()
}

/// The SID string of the user a token belongs to.
fn token_user_sid(token: &Handle) -> Option<String> {
    let mut needed = 0_u32;
    // SAFETY: a size query: no buffer and length 0 are allowed; Windows writes
    // the required size to `needed` and fails with ERROR_INSUFFICIENT_BUFFER.
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &raw mut needed) };
    if needed == 0 || needed > 4096 {
        return None;
    }
    // u64 units keep the buffer 8-byte aligned for TOKEN_USER.
    let mut buffer = vec![0_u64; (needed as usize).div_ceil(8)];
    // SAFETY: `buffer` holds at least `needed` writable, aligned bytes.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            needed,
            &raw mut needed,
        )
    }
    .ok()?;
    // SAFETY: on success the buffer starts with a TOKEN_USER whose SID pointer
    // points into the same buffer, which outlives this read.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    sid_string(user.User.Sid)
}

/// The SID string of the user this process runs as.
pub(crate) fn current_user_sid() -> Option<String> {
    let mut token = HANDLE::default();
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no close;
    // `token` receives a new handle that `Handle` closes.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) }.ok()?;
    token_user_sid(&Handle(token))
}

/// The SID string of the user `pid` runs as. `None` when the process is gone
/// or belongs to someone we may not query.
pub(crate) fn process_user_sid(pid: u32) -> Option<String> {
    // SAFETY: plain call; the returned handle is owned by `Handle`.
    let process =
        Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    let mut token = HANDLE::default();
    // SAFETY: `process` is a live handle with query rights; `token` receives
    // a new handle that `Handle` closes.
    unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &raw mut token) }.ok()?;
    token_user_sid(&Handle(token))
}

/// The SID string of a SID in a buffer that starts at `start` (the
/// `SidStart` field of an ACE).
pub(crate) fn ace_sid(start: *const u32) -> Option<String> {
    sid_string(PSID(start.cast_mut().cast()))
}

/// The user's Local AppData folder (`FOLDERID_LocalAppData`), never Roaming.
pub(crate) fn local_app_data() -> Option<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    // SAFETY: a known-folder GUID and no token (the current user); the
    // returned string is copied and freed with CoTaskMemFree as documented.
    unsafe {
        let folder = FOLDERID_LocalAppData;
        let path = SHGetKnownFolderPath(&raw const folder, KF_FLAG_DEFAULT, None).ok()?;
        let copy = std::ffi::OsString::from_wide(path.as_wide());
        CoTaskMemFree(Some(path.0.cast_const().cast()));
        Some(std::path::PathBuf::from(copy))
    }
}

#[cfg(test)]
mod tests {
    use super::{current_user_sid, process_user_sid, Wide};

    #[test]
    fn wide_strings_end_in_one_nul_and_refuse_inner_nuls() {
        let wide = Wide::new("ab").expect("plain");
        assert_eq!(wide.as_bytes_with_nul(), vec![b'a', 0, b'b', 0, 0, 0]);
        assert!(Wide::new("a\0b").is_none());
    }

    #[test]
    fn this_process_runs_as_the_current_user() {
        let me = current_user_sid().expect("own SID");
        assert!(me.starts_with("S-1-"), "{me}");
        assert_eq!(process_user_sid(std::process::id()), Some(me));
        assert_eq!(process_user_sid(u32::MAX - 3), None, "no such process");
    }
}
