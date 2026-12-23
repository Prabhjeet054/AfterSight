//! Locked memory for the passphrase-derived key, and core-dump hardening.
//!
//! The key-encryption key that Argon2id derives from the passphrase lives in
//! one anonymous page that is `mlock`ed (never written to swap), marked
//! `MADV_DONTDUMP` (left out of core dumps), zeroed on drop, then unlocked
//! and unmapped. Mapping or locking failures fail closed: no key is derived
//! into ordinary memory instead (ADR 0043).

use std::ffi::c_void;
use std::ptr::NonNull;

use rustix::mm::{Advice, MapFlags, ProtFlags};

/// The size of the protected buffer: one key.
pub(crate) const KEY_LEN: usize = 32;

/// 32 bytes in their own `mlock`ed, `MADV_DONTDUMP` page.
pub(crate) struct LockedKey {
    page: NonNull<c_void>,
    len: usize,
}

// SAFETY: `LockedKey` owns its private mapping exclusively; nothing else
// holds the pointer, so moving it to another thread is sound.
unsafe impl Send for LockedKey {}
// SAFETY: shared access only reads through `&self` (`as_bytes`); writes need
// `&mut self`.
unsafe impl Sync for LockedKey {}

impl LockedKey {
    /// A zeroed, locked page.
    ///
    /// # Errors
    ///
    /// The page could not be mapped or locked (`RLIMIT_MEMLOCK`).
    pub(crate) fn new() -> Result<Self, &'static str> {
        let len = rustix::param::page_size().max(KEY_LEN);
        // SAFETY: a fresh private anonymous mapping with a null hint aliases
        // no existing memory; the result is checked before use.
        let page = unsafe {
            rustix::mm::mmap_anonymous(
                std::ptr::null_mut(),
                len,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::PRIVATE,
            )
        }
        .map_err(|_| "memory for the key could not be mapped")?;
        let page = NonNull::new(page).ok_or("memory for the key could not be mapped")?;
        let locked = Self { page, len };
        // SAFETY: `page..page+len` is the mapping created above, owned by
        // `locked` and still mapped.
        unsafe { rustix::mm::mlock(locked.page.as_ptr(), locked.len) }
            .map_err(|_| "memory for the key could not be locked (RLIMIT_MEMLOCK)")?;
        // SAFETY: as above. DONTDUMP only changes what a core dump contains.
        // Best effort: core dumps are also disabled process-wide.
        let _ =
            unsafe { rustix::mm::madvise(locked.page.as_ptr(), locked.len, Advice::LinuxDontDump) };
        Ok(locked)
    }

    /// The key bytes.
    pub(crate) fn as_bytes(&self) -> &[u8; KEY_LEN] {
        // SAFETY: the mapping is at least KEY_LEN bytes, readable, aligned to
        // a page (so to 1), and lives as long as `self`.
        unsafe { &*self.page.as_ptr().cast::<[u8; KEY_LEN]>() }
    }

    /// The key bytes, to fill.
    pub(crate) fn as_mut_bytes(&mut self) -> &mut [u8; KEY_LEN] {
        // SAFETY: as `as_bytes`, writable, and `&mut self` makes this the
        // only reference.
        unsafe { &mut *self.page.as_ptr().cast::<[u8; KEY_LEN]>() }
    }
}

impl Drop for LockedKey {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(self.as_mut_bytes());
        // SAFETY: the mapping created in `new`, unlocked and unmapped exactly
        // once, here; nothing refers to it after drop.
        unsafe {
            let _ = rustix::mm::munlock(self.page.as_ptr(), self.len);
            let _ = rustix::mm::munmap(self.page.as_ptr(), self.len);
        }
    }
}

/// Makes this process non-dumpable (`PR_SET_DUMPABLE 0`: no core dump, and
/// no `ptrace` attach or `/proc/<pid>/mem` read by other same-user processes
/// that lack `CAP_SYS_PTRACE`) and sets `RLIMIT_CORE` to 0.
///
/// The daemon calls this at startup on Linux; the passphrase store calls it
/// again before a passphrase is used.
///
/// # Errors
///
/// `prctl` failed. A failed `setrlimit` alone is not an error: the
/// non-dumpable flag already prevents the dump.
pub fn disable_core_dumps() -> std::io::Result<()> {
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)?;
    let _ = rustix::process::setrlimit(
        rustix::process::Resource::Core,
        rustix::process::Rlimit { current: Some(0), maximum: Some(0) },
    );
    Ok(())
}

/// Whether this process is non-dumpable now.
#[must_use]
pub fn core_dumps_disabled() -> bool {
    rustix::process::dumpable_behavior()
        .is_ok_and(|behavior| behavior == rustix::process::DumpableBehavior::NotDumpable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_locked_key_page_holds_32_bytes_and_is_locked() {
        let mut key = LockedKey::new().expect("one locked page fits any RLIMIT_MEMLOCK");
        assert_eq!(key.as_bytes(), &[0; KEY_LEN]);
        key.as_mut_bytes()[0] = 7;
        assert_eq!(key.as_bytes()[0], 7);
        let status = std::fs::read_to_string("/proc/self/status").expect("status");
        let locked_kib: u64 = status
            .lines()
            .find_map(|line| line.strip_prefix("VmLck:"))
            .and_then(|rest| rest.trim().trim_end_matches("kB").trim().parse().ok())
            .expect("VmLck");
        assert!(locked_kib >= 4, "the page is mlocked: VmLck {locked_kib} kB");
    }
}
