//! The local API endpoint: the `IpcTransport` trait, its listener and stream.
//!
//! The transport keeps other users out (socket mode and peer uid on POSIX; a
//! DACL on Windows). [`PeerIdentity`] is recorded for audit only: the bearer
//! token stays the credential (S3).

use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// An IPC failure. Messages contain no path.
#[derive(Debug)]
pub enum IpcError {
    /// The name is empty, too long, or not a single path component.
    BadName,
    /// Another live listener owns this name (squatting defense: never taken over).
    InUse,
    /// The endpoint exists but is not one of ours (wrong type, symlink, owner).
    Unsafe(&'static str),
    /// No listener answers on this name.
    NotListening,
    /// The OS refused.
    Io(io::Error),
    /// This OS has no implementation yet.
    Unsupported(&'static str),
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadName => f.write_str("the endpoint name is invalid"),
            Self::InUse => f.write_str("another process is listening on this endpoint"),
            Self::Unsafe(what) | Self::Unsupported(what) => f.write_str(what),
            Self::NotListening => f.write_str("nothing is listening on this endpoint"),
            Self::Io(err) => write!(f, "endpoint i/o failed: {}", err.kind()),
        }
    }
}

impl std::error::Error for IpcError {}

/// The OS account of a peer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UserId {
    /// POSIX effective uid.
    Uid(u32),
    /// Windows security identifier, `S-1-5-...`.
    Sid(String),
}

/// Who is on the other end of a stream. For audit only.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PeerIdentity {
    /// The peer's account.
    pub user: UserId,
    /// The peer's process id, when the OS reports it.
    pub pid: Option<u32>,
    /// The peer's executable, when it could be read.
    pub exe_path: Option<PathBuf>,
}

impl PeerIdentity {
    /// True when the peer runs as the same account as this process.
    #[must_use]
    pub fn is_current_user(&self) -> bool {
        Some(&self.user) == crate::current_user().as_ref()
    }
}

/// The byte stream under a transport. Implemented by each OS module.
pub(crate) trait RawStream: AsyncRead + AsyncWrite + Send + Unpin + 'static {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> RawStream for T {}

/// One connection. Read and write it like any tokio stream.
pub struct IpcStream {
    inner: Box<dyn RawStream>,
    peer: Option<PeerIdentity>,
}

impl IpcStream {
    // Built by the OS modules; Windows has none until P2-05.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn new(inner: impl RawStream, peer: Option<PeerIdentity>) -> Self {
        Self { inner: Box::new(inner), peer }
    }

    pub(crate) fn peer(&self) -> Option<&PeerIdentity> {
        self.peer.as_ref()
    }
}

impl std::fmt::Debug for IpcStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IpcStream").field("peer", &self.peer).finish_non_exhaustive()
    }
}

impl AsyncRead for IpcStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for IpcStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut *self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_shutdown(cx)
    }
}

/// A boxed future, for the object-safe traits below.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Accepts connections. Implemented by each OS module.
pub(crate) trait RawListener: Send + Sync + 'static {
    fn accept(&self) -> BoxFuture<'_, Result<IpcStream, IpcError>>;
}

/// A bound endpoint. Dropping it stops listening and removes the endpoint.
pub struct IpcListener {
    inner: Box<dyn RawListener>,
    endpoint: String,
}

impl IpcListener {
    // Built by the OS modules; Windows has none until P2-05.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn new(inner: impl RawListener, endpoint: String) -> Self {
        Self { inner: Box::new(inner), endpoint }
    }

    /// The next connection from the current user. Peers of another account
    /// are dropped before any byte is read and are never returned.
    ///
    /// # Errors
    ///
    /// The OS accept failed.
    pub async fn accept(&self) -> Result<IpcStream, IpcError> {
        self.inner.accept().await
    }

    /// The endpoint for logs and `doctor` (a socket path or a pipe name).
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
}

impl std::fmt::Debug for IpcListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IpcListener").field("endpoint", &self.endpoint).finish_non_exhaustive()
    }
}

/// The local IPC transport (a Unix socket or a named pipe).
///
/// Every implementation must pass `tests/conformance.rs`: only the same user
/// can connect, a second listener on a live name fails, and the peer identity
/// of a connection from this process is this process.
pub trait IpcTransport: Send + Sync {
    /// Binds `name`, which is one path component such as `aftersight.sock`.
    ///
    /// A stale endpoint left by a crashed process is replaced; one another
    /// process is still listening on is not ([`IpcError::InUse`]).
    ///
    /// # Errors
    ///
    /// The name is invalid or in use, the endpoint is unsafe, or the OS refused.
    fn bind(&self, name: &str) -> Result<IpcListener, IpcError>;

    /// Connects to `name`.
    ///
    /// # Errors
    ///
    /// Nothing listens, or the OS refused.
    fn connect<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<IpcStream, IpcError>>;

    /// The account, pid and executable on the other end of `stream`.
    ///
    /// # Errors
    ///
    /// The OS did not report the peer.
    fn peer_identity(&self, stream: &IpcStream) -> Result<PeerIdentity, IpcError> {
        stream.peer().cloned().ok_or(IpcError::Unsupported("the peer identity is not available"))
    }
}
