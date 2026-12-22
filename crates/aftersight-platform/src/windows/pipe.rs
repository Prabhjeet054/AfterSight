//! The local API endpoint on Windows: a named pipe
//! `\\.\pipe\aftersight-<hash of the user SID>-<name>`.
//!
//! - Created with `FILE_FLAG_FIRST_PIPE_INSTANCE`: if anyone already holds the
//!   name, `bind` fails with `InUse` (squatting defense, T52) instead of
//!   sharing it.
//! - `PIPE_REJECT_REMOTE_CLIENTS`, and a protected DACL that denies the
//!   NETWORK logon SID and allows only the current user.
//! - The server records each client's pid, user and image for audit and drops
//!   any client whose user is not ours.
//! - The client checks the server before any byte is sent: same user, image
//!   in the install folder, and the same Authenticode publisher as the client
//!   (both unsigned in a dev build). A fake server is refused before the
//!   bearer token leaves the client. The token stays the credential (S3).
//! - Clients connect with tokio's default `SECURITY_IDENTIFICATION` quality
//!   of service: the server can identify, never impersonate, the client.

use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId};

use super::process::{file_signer, image_path};
use super::util::{current_user_sid, process_user_sid, Local, Wide};
use crate::ipc::{
    BoxFuture, IpcError, IpcListener, IpcStream, IpcTransport, PeerIdentity, RawListener, UserId,
};

const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_PIPE_BUSY: i32 = 231;
/// The client closed its end before the server finished connecting.
const ERROR_NO_DATA: i32 = 232;
/// How long a client waits for a free instance.
const BUSY_WAIT: Duration = Duration::from_secs(2);

/// The named-pipe transport.
#[derive(Clone, Debug, Default)]
pub struct PipeIpc {
    /// Where a genuine server's image must live. `None`: the folder of this
    /// process's own image (the CLI, the daemon and the desktop app ship side
    /// by side).
    install_dir: Option<PathBuf>,
}

impl PipeIpc {
    /// Servers must run from this process's own folder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Servers must run from `dir`.
    #[must_use]
    pub fn with_install_dir(dir: &Path) -> Self {
        Self { install_dir: Some(dir.to_path_buf()) }
    }
}

/// `name` as Unix sockets accept it: short, no separators, no dots-only.
fn valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name != "."
        && name != ".."
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn sid() -> Result<String, IpcError> {
    current_user_sid().ok_or(IpcError::Unsafe("the current user could not be read"))
}

/// `\\.\pipe\aftersight-<16 hex of SHA-256(user SID)>-<name>`.
pub(crate) fn pipe_path(name: &str) -> Result<String, IpcError> {
    if !valid(name) {
        return Err(IpcError::BadName);
    }
    let digest = Sha256::digest(sid()?.as_bytes());
    let hash: String = digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(r"\\.\pipe\aftersight-{hash}-{name}"))
}

/// Creates one server instance with the owner-only security descriptor.
fn instance(path: &str, first: bool) -> std::io::Result<NamedPipeServer> {
    let user = current_user_sid().ok_or_else(|| std::io::Error::other("no user SID"))?;
    // Deny NETWORK logons outright, allow only this user; protected (P).
    let sddl = Wide::new(format!("D:P(D;;GA;;;NU)(A;;GA;;;{user})"))
        .ok_or_else(|| std::io::Error::other("bad descriptor"))?;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` outlives the call; `descriptor` receives a LocalAlloc'd
    // descriptor that `_free` releases after the pipe is created.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.pcwstr(),
            SDDL_REVISION_1,
            &raw mut descriptor,
            None,
        )
    }
    .map_err(|_| std::io::Error::other("the pipe security descriptor could not be built"))?;
    let _free = Local(descriptor.0);
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let mut options = ServerOptions::new();
    options
        .first_pipe_instance(first)
        .reject_remote_clients(true)
        .access_inbound(true)
        .access_outbound(true);
    // SAFETY: `attributes` is a valid SECURITY_ATTRIBUTES whose descriptor
    // stays allocated until `_free` drops after this call returns.
    unsafe { options.create_with_security_attributes_raw(path, (&raw mut attributes).cast()) }
}

fn raw(handle: &impl AsRawHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

fn client_pid(server: &NamedPipeServer) -> Option<u32> {
    let mut pid = 0_u32;
    // SAFETY: `server` is a connected pipe handle owned by tokio for this call.
    unsafe { GetNamedPipeClientProcessId(raw(server), &raw mut pid) }.ok()?;
    Some(pid)
}

fn identity(pid: u32) -> Option<PeerIdentity> {
    let user = process_user_sid(pid)?;
    Some(PeerIdentity { user: UserId::Sid(user), pid: Some(pid), exe_path: image_path(pid).ok() })
}

struct PipeListener {
    path: String,
    next: tokio::sync::Mutex<Option<NamedPipeServer>>,
}

impl RawListener for PipeListener {
    fn accept(&self) -> BoxFuture<'_, Result<IpcStream, IpcError>> {
        Box::pin(async move {
            let me = sid()?;
            let mut slot = self.next.lock().await;
            loop {
                if slot.is_none() {
                    *slot = Some(instance(&self.path, false).map_err(IpcError::Io)?);
                }
                // The waiting instance stays in the slot until a client is
                // connected: if this future is cancelled (shutdown, select!),
                // the name stays ours and the next accept reuses it.
                let waiting = slot.as_ref().ok_or(IpcError::NotListening)?;
                if let Err(err) = waiting.connect().await {
                    // The instance is unusable after a failed connect: replace
                    // it (the new one first, so the name never disappears).
                    let fresh = instance(&self.path, false).map_err(IpcError::Io)?;
                    *slot = Some(fresh);
                    // A client that left before the connect completed is
                    // routine; anything else ends this accept.
                    if err.raw_os_error() == Some(ERROR_NO_DATA) {
                        continue;
                    }
                    return Err(IpcError::Io(err));
                }
                // A new instance before this one is handed out, so the name
                // never disappears between clients.
                let fresh = instance(&self.path, false).map_err(IpcError::Io)?;
                let Some(server) = slot.replace(fresh) else { continue };
                match client_pid(&server).and_then(identity) {
                    Some(peer) if peer.user == UserId::Sid(me.clone()) => {
                        return Ok(IpcStream::new(server, Some(peer)));
                    }
                    _ => {
                        tracing::warn!("a pipe client of another or unknown user was dropped");
                    }
                }
            }
        })
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    let canon = |path: &Path| {
        std::fs::canonicalize(path).map(|path| path.to_string_lossy().to_lowercase()).ok()
    };
    matches!((canon(a), canon(b)), (Some(a), Some(b)) if a == b)
}

impl PipeIpc {
    /// The server must be ours before the client writes anything.
    fn check_server(&self, pid: u32) -> Result<PeerIdentity, IpcError> {
        let peer = identity(pid)
            .ok_or(IpcError::Unsafe("the endpoint's server could not be identified"))?;
        if peer.user != UserId::Sid(sid()?) {
            return Err(IpcError::Unsafe(
                "the endpoint is served by another user; refusing to send the token",
            ));
        }
        if pid == std::process::id() {
            return Ok(peer);
        }
        let own = std::env::current_exe()
            .map_err(|_| IpcError::Unsafe("this program's path is unknown"))?;
        let server =
            peer.exe_path.clone().ok_or(IpcError::Unsafe("the endpoint's program is unknown"))?;
        let install = self.install_dir.clone().or_else(|| own.parent().map(Path::to_path_buf));
        let in_install = match (install, server.parent()) {
            (Some(install), Some(parent)) => same_dir(&install, parent),
            _ => false,
        };
        if !in_install {
            return Err(IpcError::Unsafe(
                "the endpoint is not served from the Aftersight install folder; refusing to send the token",
            ));
        }
        // Publisher and issuing CA both: a display name alone could be
        // reused under another CA.
        if file_signer(&server) != file_signer(&own) {
            return Err(IpcError::Unsafe(
                "the endpoint's program is not signed by the Aftersight publisher; refusing to send the token",
            ));
        }
        Ok(peer)
    }
}

impl IpcTransport for PipeIpc {
    fn bind(&self, name: &str) -> Result<IpcListener, IpcError> {
        let path = pipe_path(name)?;
        let first = instance(&path, true).map_err(|err| match err.raw_os_error() {
            Some(ERROR_ACCESS_DENIED | ERROR_PIPE_BUSY) => IpcError::InUse,
            _ => IpcError::Io(err),
        })?;
        let listener =
            PipeListener { path: path.clone(), next: tokio::sync::Mutex::new(Some(first)) };
        Ok(IpcListener::new(listener, path))
    }

    fn connect<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<IpcStream, IpcError>> {
        Box::pin(async move {
            let path = pipe_path(name)?;
            let give_up = Instant::now() + BUSY_WAIT;
            let client = loop {
                match ClientOptions::new().open(&path) {
                    Ok(client) => break client,
                    Err(err) if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => {
                        return Err(IpcError::NotListening);
                    }
                    Err(err)
                        if err.raw_os_error() == Some(ERROR_PIPE_BUSY)
                            && Instant::now() < give_up =>
                    {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    Err(err) => return Err(IpcError::Io(err)),
                }
            };
            let mut pid = 0_u32;
            // SAFETY: `client` is an open pipe handle owned by tokio for this call.
            unsafe { GetNamedPipeServerProcessId(raw(&client), &raw mut pid) }
                .map_err(|_| IpcError::Unsafe("the endpoint's server could not be identified"))?;
            let peer = self.check_server(pid)?;
            Ok(IpcStream::new(client, Some(peer)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{pipe_path, valid};

    #[test]
    fn names_are_checked_and_pipes_are_per_user() {
        for bad in ["", ".", "..", "a/b", r"a\b", "a\0b", &"x".repeat(65)] {
            assert!(!valid(bad), "{bad:?}");
        }
        let path = pipe_path("aftersight.sock").expect("path");
        assert!(path.starts_with(r"\\.\pipe\aftersight-"), "{path}");
        assert!(path.ends_with("-aftersight.sock"));
        assert_eq!(path.len(), r"\\.\pipe\aftersight-".len() + 16 + "-aftersight.sock".len());
    }
}
