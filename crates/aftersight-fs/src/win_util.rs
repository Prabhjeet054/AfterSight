//! The Windows versions of the `unix_util.rs` functions.
//!
//! - "Mode `0700` / `0600`" is a protected DACL (no inheritance from the
//!   parent) granting full control to the current user and SYSTEM, the same
//!   descriptor `aftersight-platform`'s `WindowsPerms` applies
//!   (`docs/adr/0042-windows-keystore.md`). Directories carry it as
//!   inheritable, so files created inside start private.
//! - "Owned by the current user" is the owner SID being the process user, or
//!   the token's default owner (an elevated administrator's files are owned
//!   by `BUILTIN\Administrators`).
//! - `O_NOFOLLOW` is `FILE_FLAG_OPEN_REPARSE_POINT`: the link itself opens,
//!   and the caller's `is_symlink`/`is_file` checks refuse it.
//! - A directory cannot be flushed on Windows; NTFS journals the rename.

use std::fs::{self, File, Metadata};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use aftersight_core::CoreError;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, LocalFree, ERROR_SUCCESS, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    GetNamedSecurityInfoW, GetSecurityInfo, SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    AclSizeInformation, GetAce, GetAclInformation, GetSecurityDescriptorDacl, GetTokenInformation,
    TokenOwner, TokenUser, ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION,
    DACL_SECURITY_INFORMATION, INHERITED_ACE, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_OWNER, TOKEN_QUERY,
    TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// `LocalSystem`.
const SYSTEM_SID: &str = "S-1-5-18";
/// `FILE_FLAG_OPEN_REPARSE_POINT`.
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
/// `DRIVE_REMOTE` from `GetDriveTypeW`.
const DRIVE_REMOTE: u32 = 4;
/// `ACCESS_ALLOWED_ACE_TYPE` and `ACCESS_DENIED_ACE_TYPE`.
const ACCESS_ALLOWED: u8 = 0;
const ACCESS_DENIED: u8 = 1;

pub(crate) fn io_err(err: io::Error) -> CoreError {
    CoreError::from_io(&err)
}

/// A NUL-terminated UTF-16 copy of a path. `None` when it holds a NUL.
fn wide(path: &Path) -> Option<Vec<u16>> {
    let mut units: Vec<u16> = path.as_os_str().encode_wide().collect();
    if units.contains(&0) {
        return None;
    }
    units.push(0);
    Some(units)
}

/// Frees a `LocalAlloc` buffer on drop.
struct Local(*mut core::ffi::c_void);

impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from a Windows call documented to
            // allocate with LocalAlloc, and is freed exactly once.
            let _ = unsafe { LocalFree(Some(HLOCAL(self.0))) };
        }
    }
}

fn sid_string(sid: PSID) -> Option<String> {
    if sid.0.is_null() {
        return None;
    }
    let mut text = windows::core::PWSTR::null();
    // SAFETY: `sid` points at a valid SID owned by the caller's buffer;
    // `text` receives a LocalAlloc'd string freed below.
    unsafe { ConvertSidToStringSidW(sid, &raw mut text) }.ok()?;
    let _free = Local(text.0.cast());
    // SAFETY: on success `text` is a NUL-terminated UTF-16 string.
    unsafe { text.to_string() }.ok()
}

/// The user SID and the default owner SID of this process's token.
fn token_sids() -> Option<(String, String)> {
    let mut token = HANDLE::default();
    // SAFETY: the pseudo-handle needs no close; `token` is closed below.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) }.ok()?;
    let read = |class| -> Option<Vec<u8>> {
        let mut needed = 0_u32;
        // SAFETY: a size query with no buffer; it fails and sets `needed`.
        let _ = unsafe { GetTokenInformation(token, class, None, 0, &raw mut needed) };
        let mut buffer = vec![0_u8; needed as usize];
        // SAFETY: `buffer` holds `needed` writable bytes.
        unsafe {
            GetTokenInformation(
                token,
                class,
                Some(buffer.as_mut_ptr().cast()),
                needed,
                &raw mut needed,
            )
        }
        .ok()?;
        Some(buffer)
    };
    let user = read(TokenUser);
    let owner = read(TokenOwner);
    // SAFETY: `token` was opened above and is closed once.
    let _ = unsafe { CloseHandle(token) };
    let (user, owner) = (user?, owner?);
    // SAFETY: on success each buffer starts with the requested structure,
    // whose SID pointer points into the same buffer, alive for these reads.
    let user = unsafe { sid_string((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid) }?;
    // SAFETY: as above, for TOKEN_OWNER.
    let owner = unsafe { sid_string((*owner.as_ptr().cast::<TOKEN_OWNER>()).Owner) }?;
    Some((user, owner))
}

/// A security descriptor read from a path or a handle, freed on drop.
struct Security {
    _descriptor: Local,
    owner: PSID,
    dacl: *mut ACL,
}

impl Security {
    fn of_path(path: &Path) -> Option<Self> {
        let wide = wide(path)?;
        let (mut owner, mut dacl, mut descriptor) =
            (PSID::default(), std::ptr::null_mut(), PSECURITY_DESCRIPTOR::default());
        // SAFETY: `wide` outlives the call and the out pointers are valid;
        // `owner` and `dacl` point into `descriptor`, freed with them.
        let status = unsafe {
            GetNamedSecurityInfoW(
                PCWSTR(wide.as_ptr()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                Some(&raw mut owner),
                None,
                Some(&raw mut dacl),
                None,
                &raw mut descriptor,
            )
        };
        (status == ERROR_SUCCESS).then(|| Self { _descriptor: Local(descriptor.0), owner, dacl })
    }

    fn of_file(file: &File) -> Option<Self> {
        let (mut owner, mut dacl, mut descriptor) =
            (PSID::default(), std::ptr::null_mut(), PSECURITY_DESCRIPTOR::default());
        // SAFETY: the handle belongs to `file`, open for this call; out
        // pointers as in `of_path`.
        let status = unsafe {
            GetSecurityInfo(
                HANDLE(file.as_raw_handle()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                Some(&raw mut owner),
                None,
                Some(&raw mut dacl),
                None,
                Some(&raw mut descriptor),
            )
        };
        (status == ERROR_SUCCESS).then(|| Self { _descriptor: Local(descriptor.0), owner, dacl })
    }

    fn owned_by_user(&self) -> bool {
        let (Some(owner), Some((user, default_owner))) = (sid_string(self.owner), token_sids())
        else {
            return false;
        };
        owner == user || owner == default_owner
    }

    /// True unless every entry is a non-inherited allow for the user or
    /// SYSTEM (or a deny). A NULL DACL or an unknown entry type is loose.
    fn loose(&self) -> bool {
        let Some((user, _)) = token_sids() else { return true };
        if self.dacl.is_null() {
            return true;
        }
        let mut size = ACL_SIZE_INFORMATION::default();
        let Ok(bytes) = u32::try_from(std::mem::size_of::<ACL_SIZE_INFORMATION>()) else {
            return true;
        };
        // SAFETY: `dacl` points into the live descriptor; `size` is a
        // correctly sized out buffer for AclSizeInformation.
        if unsafe {
            GetAclInformation(self.dacl, (&raw mut size).cast(), bytes, AclSizeInformation)
        }
        .is_err()
        {
            return true;
        }
        for index in 0..size.AceCount {
            let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
            // SAFETY: `index` is below the ACE count of this live DACL.
            if unsafe { GetAce(self.dacl, index, &raw mut ace) }.is_err() {
                return true;
            }
            // SAFETY: every ACE starts with an ACE_HEADER.
            let header = unsafe { &*ace.cast::<ACE_HEADER>() };
            match header.AceType {
                ACCESS_DENIED => {}
                ACCESS_ALLOWED => {
                    if u32::from(header.AceFlags) & INHERITED_ACE.0 != 0 {
                        return true;
                    }
                    // SAFETY: the type says ACCESS_ALLOWED_ACE; its SID
                    // starts at `SidStart` inside the ACE.
                    let allowed = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
                    let sid = sid_string(PSID((&raw const allowed.SidStart).cast_mut().cast()));
                    if !sid.is_some_and(|sid| sid == user || sid == SYSTEM_SID) {
                        return true;
                    }
                }
                _ => return true,
            }
        }
        false
    }
}

/// True when the current user (or the token's default owner) owns `path`.
pub(crate) fn current_user_owns(path: &Path, _meta: &Metadata) -> bool {
    Security::of_path(path).is_some_and(|security| security.owned_by_user())
}

/// [`current_user_owns`] for an open file.
pub(crate) fn current_user_owns_file(file: &File, _meta: &Metadata) -> bool {
    Security::of_file(file).is_some_and(|security| security.owned_by_user())
}

/// True when anyone but the user and SYSTEM is granted access, or access is
/// inherited from the parent.
pub(crate) fn looser_than_private_dir(path: &Path, _meta: &Metadata) -> bool {
    Security::of_path(path).is_none_or(|security| security.loose())
}

/// Applies the protected user-and-SYSTEM DACL.
fn apply_private(path: &Path, directory: bool) -> Result<(), CoreError> {
    let (user, _) = token_sids().ok_or(CoreError::io("the current user could not be read"))?;
    let inherit = if directory { "OICI" } else { "" };
    let sddl = format!("D:P(A;{inherit};FA;;;{user})(A;{inherit};FA;;;SY)");
    let sddl = wide(Path::new(&sddl)).ok_or(CoreError::io("bad security descriptor"))?;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` outlives the call; the descriptor is LocalAlloc'd and
    // freed by `_free` after the DACL inside it is used.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &raw mut descriptor,
            None,
        )
    }
    .map_err(|_| CoreError::io("the private security descriptor could not be built"))?;
    let _free = Local(descriptor.0);
    let (mut present, mut defaulted) =
        (windows::core::BOOL::default(), windows::core::BOOL::default());
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `descriptor` is live; the out pointers are valid.
    unsafe {
        GetSecurityDescriptorDacl(descriptor, &raw mut present, &raw mut dacl, &raw mut defaulted)
    }
    .map_err(|_| CoreError::io("the private access list could not be read"))?;
    let target = wide(path).ok_or(CoreError::io("the path holds a NUL"))?;
    // SAFETY: `target` outlives the call and `dacl` points into the live
    // descriptor. PROTECTED_DACL stops inheritance from the parent.
    let status = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(target.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl),
            None,
        )
    };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(CoreError::io("Windows refused the private access list"))
    }
}

/// The Windows `0700`: a protected, inheritable user-and-SYSTEM DACL.
pub(crate) fn make_private_dir(path: &Path) -> Result<(), CoreError> {
    apply_private(path, true)
}

/// The Windows `0600`: a protected user-and-SYSTEM DACL.
pub(crate) fn make_private_file(path: &Path) -> Result<(), CoreError> {
    apply_private(path, false)
}

/// A plain `DirBuilder`; [`make_private_dir`] runs right after creation.
pub(crate) fn private_dir_builder() -> fs::DirBuilder {
    fs::DirBuilder::new()
}

/// Opens a final link itself instead of its target. A new file inherits the
/// private parent's DACL and [`make_private_file`] runs before commit.
pub(crate) fn no_follow(options: &mut fs::OpenOptions, _create: bool) {
    use std::os::windows::fs::OpenOptionsExt;
    options.custom_flags(OPEN_REPARSE_POINT);
}

/// Windows cannot flush a directory; NTFS journals the rename itself.
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn sync_dir(_dir: &Path) -> Result<(), CoreError> {
    Ok(())
}

/// Fills `bytes` from the system RNG (`ProcessPrng`).
pub(crate) fn random_bytes(bytes: &mut [u8]) -> Result<(), CoreError> {
    getrandom::fill(bytes).map_err(|_| CoreError::io("the system random source failed"))
}

/// Free bytes available to this user (`GetDiskFreeSpaceExW`).
pub(crate) fn free_bytes(path: &Path) -> Result<u64, CoreError> {
    let target = wide(path).ok_or(CoreError::io("the path holds a NUL"))?;
    let mut available = 0_u64;
    // SAFETY: `target` outlives the call; one valid out pointer.
    unsafe { GetDiskFreeSpaceExW(PCWSTR(target.as_ptr()), Some(&raw mut available), None, None) }
        .map_err(|_| CoreError::io("free disk space could not be read"))?;
    Ok(available)
}

/// True when `path` is on a mapped network drive.
pub(crate) fn is_remote_drive(path: &Path) -> bool {
    let Some(std::path::Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let mut root = prefix.as_os_str().to_os_string();
    root.push("\\");
    let Some(root) = wide(Path::new(&root)) else { return false };
    // SAFETY: `root` is a NUL-terminated drive root that outlives the call.
    unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) == DRIVE_REMOTE }
}

#[cfg(test)]
mod tests {
    use super::{
        current_user_owns, current_user_owns_file, free_bytes, looser_than_private_dir,
        make_private_dir, make_private_file, random_bytes, token_sids,
    };

    #[test]
    fn private_dacls_owners_and_free_space() {
        assert!(token_sids().is_some());
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("private");
        std::fs::create_dir(&path).expect("create");
        let meta = std::fs::metadata(&path).expect("meta");
        assert!(current_user_owns(&path, &meta));
        assert!(looser_than_private_dir(&path, &meta), "a temp dir inherits its parent's DACL");
        make_private_dir(&path).expect("private");
        assert!(!looser_than_private_dir(&path, &meta));
        let file = path.join("f");
        std::fs::write(&file, b"x").expect("write");
        make_private_file(&file).expect("private file");
        let opened = std::fs::File::open(&file).expect("open");
        assert!(current_user_owns_file(&opened, &opened.metadata().expect("meta")));
        assert!(free_bytes(dir.path()).expect("free") > 0);
        let mut bytes = [0_u8; 16];
        random_bytes(&mut bytes).expect("random");
        assert_ne!(bytes, [0_u8; 16]);
    }
}
