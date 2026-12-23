//! `IpcTransport` over a Unix domain socket (moved from `aftersight-api` in P2-04).
//!
//! The socket is created mode `0600` in a `0700` directory, and the accept
//! loop drops a peer whose effective uid is not ours before reading a byte.
//! A second user is therefore kept out twice. Switching users is a manual
//! check: `sudo -u otheruser nc -U aftersight.sock` must fail before any HTTP
//! response.

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use tokio::net::{UnixListener, UnixStream};

use crate::ipc::{
    BoxFuture, IpcError, IpcListener, IpcStream, IpcTransport, PeerIdentity, RawListener, UserId,
};

/// Longest socket path: `sun_path` is 104 bytes on macOS and 108 on Linux,
/// including the terminating NUL.
const MAX_PATH: usize = 103;

/// A Unix-socket transport whose endpoints live in one private directory.
#[derive(Clone, Debug)]
pub struct UnixIpc {
    dir: PathBuf,
}

impl UnixIpc {
    /// Endpoints are sockets named `<dir>/<name>`. `dir` is created mode `0700`
    /// on bind.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn path(&self, name: &str) -> Result<PathBuf, IpcError> {
        let plain = !name.is_empty()
            && name.len() <= 64
            && name != "."
            && name != ".."
            && !name.bytes().any(|byte| byte == b'/' || byte == 0);
        if !plain {
            return Err(IpcError::BadName);
        }
        let path = self.dir.join(name);
        if path.as_os_str().len() > MAX_PATH {
            return Err(IpcError::BadName);
        }
        Ok(path)
    }
}

fn me() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn io(err: std::io::Error) -> IpcError {
    IpcError::Io(err)
}

/// Clears the way for a bind: nothing there, or a stale socket of ours that
/// no process answers on. A live listener is never displaced.
fn clear_stale(path: &Path) -> Result<(), IpcError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(io(err)),
    };
    if meta.file_type().is_symlink() {
        return Err(IpcError::Unsafe("the endpoint is a symlink"));
    }
    if !meta.file_type().is_socket() {
        return Err(IpcError::Unsafe("the endpoint path is not a socket"));
    }
    if meta.uid() != me() {
        return Err(IpcError::Unsafe("the endpoint is owned by another user"));
    }
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_live) => Err(IpcError::InUse),
        Err(err) if err.kind() == ErrorKind::ConnectionRefused => {
            fs::remove_file(path).or_else(|err| match err.kind() {
                ErrorKind::NotFound => Ok(()),
                _ => Err(io(err)),
            })
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io(err)),
    }
}

impl IpcTransport for UnixIpc {
    fn bind(&self, name: &str) -> Result<IpcListener, IpcError> {
        let path = self.path(name)?;
        aftersight_fs::ensure_private_dir(&self.dir)
            .map_err(|_| IpcError::Unsafe("the endpoint directory could not be made private"))?;
        clear_stale(&path)?;
        let listener = UnixListener::bind(&path).map_err(|err| match err.kind() {
            // Another process bound between the check and the bind.
            ErrorKind::AddrInUse => IpcError::InUse,
            _ => io(err),
        })?;
        // `chmod` after the bind, not a `umask` around it: `umask` is
        // process-wide, and other threads creating directories meanwhile
        // would get them without the search bit. Until the chmod the socket
        // is reachable only through the `0700` directory checked above, so
        // only this user can connect (and the accept loop checks the uid).
        let meta = fs::symlink_metadata(&path).map_err(io)?;
        if !meta.file_type().is_socket() || meta.uid() != me() {
            return Err(IpcError::Unsafe("the endpoint changed during the bind"));
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(io)?;
        let meta = fs::symlink_metadata(&path).map_err(io)?;
        if !meta.file_type().is_socket() || meta.permissions().mode() & 0o777 != 0o600 {
            let _ = fs::remove_file(&path);
            return Err(IpcError::Unsafe("the socket was not created mode 0600"));
        }
        let endpoint = path.display().to_string();
        let raw = UnixRaw { listener, path, inode: (meta.dev(), meta.ino()), uid: me() };
        Ok(IpcListener::new(raw, endpoint))
    }

    fn connect<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<IpcStream, IpcError>> {
        Box::pin(async move {
            let path = self.path(name)?;
            let stream = UnixStream::connect(&path).await.map_err(|err| match err.kind() {
                ErrorKind::NotFound | ErrorKind::ConnectionRefused => IpcError::NotListening,
                _ => io(err),
            })?;
            let peer = identity(&stream);
            Ok(IpcStream::new(stream, peer))
        })
    }
}

/// The peer's uid, pid and executable, read from the kernel when the
/// connection was made. `None` when the kernel did not answer.
fn identity(stream: &UnixStream) -> Option<PeerIdentity> {
    let cred = stream.peer_cred().ok()?;
    let pid = cred.pid().and_then(|pid| u32::try_from(pid).ok());
    let exe_path = pid.and_then(crate::sys::exe_path);
    Some(PeerIdentity { user: UserId::Uid(cred.uid()), pid, exe_path })
}

struct UnixRaw {
    listener: UnixListener,
    path: PathBuf,
    inode: (u64, u64),
    uid: u32,
}

impl RawListener for UnixRaw {
    fn accept(&self) -> BoxFuture<'_, Result<IpcStream, IpcError>> {
        Box::pin(async move {
            loop {
                let (stream, _addr) = self.listener.accept().await.map_err(io)?;
                // A credential lookup failure is a rejection, like another uid.
                match identity(&stream) {
                    Some(peer) if peer.user == UserId::Uid(self.uid) => {
                        return Ok(IpcStream::new(stream, Some(peer)));
                    }
                    Some(PeerIdentity { user: UserId::Uid(uid), pid, .. }) => {
                        // Recorded for audit; nothing was read from it.
                        tracing::warn!(peer_uid = uid, peer_pid = ?pid, "refused a connection from another user");
                    }
                    _ => {
                        tracing::warn!("refused a connection whose peer the kernel did not report")
                    }
                }
                drop(stream);
            }
        })
    }
}

impl Drop for UnixRaw {
    /// Removes the socket file, but only if it is still the one this listener
    /// created.
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.path) {
            if (meta.dev(), meta.ino()) == self.inode {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}
