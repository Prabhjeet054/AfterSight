//! The Linux implementations of the platform traits.
//!
//! The only module of this crate, with its siblings for the other operating
//! systems, where `unsafe` is allowed. Each block has a `// SAFETY:` comment
//! and a test. Until P2-08 Linux has the shared POSIX permissions and Unix
//! socket, `/proc` executables, and fail-closed stand-ins for the rest (no
//! keystore, session reads as locked).

#![deny(unsafe_op_in_unsafe_fn)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::autostart::{Autostart, AutostartError};
use crate::ipc::IpcTransport;
use crate::keystore::KeyStore;
use crate::perms::SecurePerms;
use crate::posix::{PosixPerms, UnixIpc};
use crate::power::PowerSource;
use crate::process::{ProcessError, ProcessIdentity, SignerId};
use crate::session::SessionState;
use crate::unsupported::Unsupported;

const LATER: Unsupported = Unsupported::new("not implemented on Linux yet (Phase 2 Prompt 08)");

/// `statfs.f_type` magic numbers of network and user-space file systems.
const NETWORK_FS: [i64; 9] = [
    0x6969,      // NFS
    0x517B,      // SMB
    0xFF53_4D42, // CIFS
    0xFE53_4D42, // SMB2
    0x6573_5546, // FUSE
    0x7375_7245, // Coda
    0x5346_414F, // AFS
    0x00C3_6400, // Ceph
    0x0102_1997, // 9P
];

/// `Some(true)` when `path` is on a network or FUSE file system.
pub(crate) fn network_mount(path: &Path) -> Option<bool> {
    let existing = path.ancestors().find(|ancestor| ancestor.exists())?;
    let stat = rustix::fs::statfs(existing).ok()?;
    #[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
    let kind = stat.f_type as i64;
    Some(NETWORK_FS.contains(&kind))
}

/// The executable of `pid`, from `/proc/<pid>/exe`.
pub(crate) fn exe_path(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(PathBuf::from("/proc").join(pid.to_string()).join("exe")).ok()
}

/// `/proc` executables; no code signer on Linux; listeners in P2-08.
#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxProcess;

impl ProcessIdentity for LinuxProcess {
    fn exe_path(&self, pid: u32) -> Result<PathBuf, ProcessError> {
        exe_path(pid).ok_or(ProcessError::NotFound)
    }

    fn code_signer(&self, _pid: u32) -> Option<SignerId> {
        None
    }

    fn tcp_listeners(&self, _addr: std::net::SocketAddr) -> Result<Vec<u32>, ProcessError> {
        Err(ProcessError::Unsupported)
    }
}

pub(crate) fn keystore(_data_dir: &Path) -> Arc<dyn KeyStore> {
    Arc::new(LATER)
}

pub(crate) fn secure_perms() -> Arc<dyn SecurePerms> {
    Arc::new(PosixPerms)
}

pub(crate) fn ipc(dir: &Path) -> Arc<dyn IpcTransport> {
    Arc::new(UnixIpc::new(dir))
}

pub(crate) fn session_state() -> Arc<dyn SessionState> {
    Arc::new(LATER)
}

pub(crate) fn power_source() -> Arc<dyn PowerSource> {
    Arc::new(LATER)
}

pub(crate) fn process_identity() -> Arc<dyn ProcessIdentity> {
    Arc::new(LinuxProcess)
}

pub(crate) fn autostart(
    _label: &str,
    _program: &Path,
    _method: crate::AutostartMethod,
) -> Result<Arc<dyn Autostart>, AutostartError> {
    Ok(Arc::new(LATER))
}

pub(crate) fn current_user() -> Option<crate::ipc::UserId> {
    crate::posix::current_user()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_has_a_proc_exe_and_the_temp_dir_is_local() {
        let me = exe_path(std::process::id()).expect("/proc/self/exe");
        assert_eq!(
            std::fs::canonicalize(me).expect("canonical"),
            std::fs::canonicalize(std::env::current_exe().expect("exe")).expect("canonical")
        );
        let dir = tempfile::tempdir().expect("temp");
        assert_eq!(network_mount(dir.path()), Some(false));
    }
}
