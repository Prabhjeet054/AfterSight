//! Unix socket and loopback TCP accept loops.
//!
//! A second macOS user is rejected by the socket mode and by the peer uid.
//! Switching users is a manual check: `sudo -u otheruser nc -U aftersight.sock`
//! must fail before any HTTP response. Automated tests cover the mode and the
//! uid predicate in this process.

use std::fs;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aftersight_config::ApiSettings;
use aftersight_core::CoreError;
use aftersight_fs::ensure_private_dir;
use axum::body::Body;
use axum::extract::Request;
use axum::http::Method;
use axum::middleware;
use axum::response::Response;
use axum::routing::MethodRouter;
use axum::Router;
use governor::Quota;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use rustix::fs::Mode;
use rustix::process::{umask, Uid};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tower::ServiceExt;
use tower_http::limit::RequestBodyLimitLayer;

use crate::handlers::{dispatch, unknown};
use crate::middleware::{
    audit, authorize, map_payload_errors, require_loopback, security_headers, tcp_defenses,
    time_limit, Transport,
};
use crate::route::{
    RouteSpec, BODY_LIMIT, CONCURRENCY_LIMIT, HEADER_READ_TIMEOUT, RATE_BURST, RATE_PER_SECOND,
};
use crate::state::{ApiDeps, AppState, Limiter};

/// Socket file name under the runtime directory.
pub const SOCKET_NAME: &str = "aftersight.sock";

/// Listeners and keys for [`serve`].
pub struct ApiConfig {
    /// Parent of `aftersight.sock`. It is created mode `0700`.
    pub runtime_dir: PathBuf,
    /// Bind the Unix socket.
    pub uds_enabled: bool,
    /// Bind `127.0.0.1`.
    pub tcp_enabled: bool,
    /// TCP port. `0` asks the kernel for an ephemeral port and is for tests.
    pub tcp_port: u16,
}

impl ApiConfig {
    /// Copies the API settings. The port must already be in `1..=65535` or `0`.
    ///
    /// # Errors
    ///
    /// [`CoreError`] when `tcp_port` does not fit in a `u16`.
    pub fn from_settings(runtime_dir: PathBuf, settings: &ApiSettings) -> Result<Self, CoreError> {
        let tcp_port = u16::try_from(settings.tcp_port)
            .map_err(|_| CoreError::config("the api tcp port is invalid"))?;
        Ok(Self {
            runtime_dir,
            uds_enabled: settings.uds_enabled,
            tcp_enabled: settings.tcp_enabled,
            tcp_port,
        })
    }
}

/// A running server. Dropping it does not stop the accept loops; call [`shutdown`](Self::shutdown).
pub struct RunningApi {
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<Result<(), CoreError>>,
    socket_path: Option<PathBuf>,
    tcp_port: Option<u16>,
}

impl RunningApi {
    /// Unix socket path, when that listener is on.
    #[must_use]
    pub fn socket_path(&self) -> Option<&Path> {
        self.socket_path.as_deref()
    }

    /// Bound TCP port, when that listener is on.
    #[must_use]
    pub const fn tcp_port(&self) -> Option<u16> {
        self.tcp_port
    }

    /// Stops accepting and waits for the accept loops to finish.
    ///
    /// # Errors
    ///
    /// [`CoreError`] when an accept loop failed before the stop.
    pub async fn shutdown(self) -> Result<(), CoreError> {
        let _ = self.shutdown_tx.send(true);
        match self.task.await {
            Ok(result) => result,
            Err(_join) => Err(CoreError::api("the api server stopped")),
        }
    }
}

/// Binds the configured listeners and serves until [`RunningApi::shutdown`].
///
/// # Errors
///
/// [`CoreError`] when a listener cannot be bound, the socket is not mode `0600`,
/// or the TCP address is not `127.0.0.1`.
pub async fn serve(config: ApiConfig, deps: ApiDeps) -> Result<RunningApi, CoreError> {
    if !config.uds_enabled && !config.tcp_enabled {
        return Err(CoreError::config("the api has no listener"));
    }
    let limiter = Arc::new(Limiter::keyed(rate_quota()));
    let state = AppState::new(deps, limiter);
    let app = router(state);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (socket_path, unix_listener) = if config.uds_enabled {
        let (listener, path) = bind_unix(&config.runtime_dir)?;
        (Some(path), Some(listener))
    } else {
        (None, None)
    };
    let (tcp_port, tcp_listener) = if config.tcp_enabled {
        let listener = bind_tcp(config.tcp_port).await?;
        let port = listener.local_addr().map_err(|err| CoreError::from_io(&err))?.port();
        (Some(port), Some(listener))
    } else {
        (None, None)
    };
    let task = tokio::spawn(run(app, unix_listener, tcp_listener, tcp_port, shutdown_rx));
    Ok(RunningApi { shutdown_tx, task, socket_path, tcp_port })
}

fn router(state: AppState) -> Router {
    let mut paths: Vec<&str> = crate::route::ROUTES.iter().map(|spec| spec.path).collect();
    paths.sort_unstable();
    paths.dedup();
    let mut router = Router::new();
    for path in paths {
        let specs: Vec<&RouteSpec> =
            crate::route::ROUTES.iter().filter(|spec| spec.path == path).collect();
        router = router.route(path, methods(&specs));
    }
    router
        .fallback(unknown)
        .layer(middleware::from_fn(time_limit))
        .layer(middleware::from_fn_with_state(state.clone(), authorize))
        .layer(middleware::from_fn_with_state(state.clone(), audit))
        .layer(middleware::from_fn(tcp_defenses))
        .layer(RequestBodyLimitLayer::new(BODY_LIMIT))
        .layer(middleware::from_fn(map_payload_errors))
        .layer(tower::limit::ConcurrencyLimitLayer::new(CONCURRENCY_LIMIT))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

fn methods(specs: &[&RouteSpec]) -> MethodRouter<AppState> {
    let mut route = MethodRouter::new();
    for spec in specs {
        route = match *spec.method {
            Method::GET => route.get(dispatch),
            Method::POST => route.post(dispatch),
            Method::PUT => route.put(dispatch),
            Method::PATCH => route.patch(dispatch),
            Method::DELETE => route.delete(dispatch),
            _ => route,
        };
    }
    route
}

async fn run(
    app: Router,
    unix_listener: Option<UnixListener>,
    tcp_listener: Option<TcpListener>,
    tcp_port: Option<u16>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), CoreError> {
    let uid = current_uid();
    let mut tasks = tokio::task::JoinSet::new();
    if let Some(listener) = unix_listener {
        let app = app.clone();
        let stop = shutdown.clone();
        tasks.spawn(async move { accept_unix(Some(listener), app, uid, stop).await });
    }
    if let Some(listener) = tcp_listener {
        let app = app.clone();
        let stop = shutdown.clone();
        let port = tcp_port.unwrap_or(0);
        tasks.spawn(async move { accept_tcp(Some(listener), app, port, stop).await });
    }
    tokio::select! {
        _ = shutdown.changed() => Ok(()),
        joined = tasks.join_next() => match joined {
            Some(Ok(result)) => result,
            Some(Err(_join)) => Err(CoreError::api("the api server stopped")),
            None => Ok(()),
        },
    }
}

async fn accept_unix(
    listener: Option<UnixListener>,
    app: Router,
    uid: u32,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), CoreError> {
    let Some(listener) = listener else {
        return Ok(());
    };
    loop {
        tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            accepted = listener.accept() => {
                let (stream, _addr) = accepted.map_err(|err| CoreError::from_io(&err))?;
                if !peer_uid_allowed(&stream, uid) {
                    drop(stream);
                    continue;
                }
                spawn_http(stream, app.clone(), Transport::Unix);
            }
        }
    }
}

async fn accept_tcp(
    listener: Option<TcpListener>,
    app: Router,
    port: u16,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), CoreError> {
    let Some(listener) = listener else {
        return Ok(());
    };
    loop {
        tokio::select! {
            _ = shutdown.changed() => return Ok(()),
            accepted = listener.accept() => {
                let (stream, _addr) = accepted.map_err(|err| CoreError::from_io(&err))?;
                spawn_http(stream, app.clone(), Transport::Tcp { port });
            }
        }
    }
}

fn spawn_http<I>(io: I, app: Router, transport: Transport)
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let service = service_fn(move |incoming: hyper::Request<Incoming>| {
            let app = app.clone();
            let transport = transport;
            async move { Ok::<_, hyper::Error>(serve_request(app, incoming, transport).await) }
        });
        let io = TokioIo::new(io);
        let connection = http1::Builder::new()
            .timer(TokioTimer::default())
            .header_read_timeout(HEADER_READ_TIMEOUT)
            .max_buf_size(16 * 1024)
            .serve_connection(io, service)
            .with_upgrades();
        let _ = connection.await;
    });
}

async fn serve_request(
    app: Router,
    incoming: hyper::Request<Incoming>,
    transport: Transport,
) -> Response {
    let (parts, body) = incoming.into_parts();
    let mut request = Request::from_parts(parts, Body::new(body));
    request.extensions_mut().insert(transport);
    app.oneshot(request).await.unwrap_or_else(|err| match err {})
}

/// True when the socket peer's effective uid is `uid`.
///
/// A credential lookup failure is a rejection.
#[must_use]
pub fn peer_uid_allowed(stream: &UnixStream, uid: u32) -> bool {
    match stream.peer_cred() {
        Ok(cred) => cred.uid() == uid,
        Err(_err) => false,
    }
}

/// Effective uid of this process.
#[must_use]
pub fn current_uid() -> u32 {
    Uid::as_raw(rustix::process::geteuid())
}

fn bind_unix(runtime_dir: &Path) -> Result<(UnixListener, PathBuf), CoreError> {
    // `umask` applies to the whole process. Overlapping binds would restore it
    // before the other `bind` and create a socket that is not mode `0600`.
    static UMASK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _umask_guard = UMASK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    ensure_private_dir(runtime_dir)?;
    let path = runtime_dir.join(SOCKET_NAME);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(CoreError::io("the api socket is a symlink"));
        }
        Ok(meta) if meta.file_type().is_socket() => {
            fs::remove_file(&path).map_err(|err| CoreError::from_io(&err))?;
        }
        Ok(_) => return Err(CoreError::io("the api socket path is not a socket")),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(CoreError::from_io(&err)),
    }
    let previous = umask(Mode::from_raw_mode(0o177));
    let bound = UnixListener::bind(&path);
    let _ = umask(previous);
    let listener = bound.map_err(|err| CoreError::from_io(&err))?;
    let mode =
        fs::symlink_metadata(&path).map_err(|err| CoreError::from_io(&err))?.permissions().mode()
            & 0o777;
    if mode != 0o600 {
        let _ = fs::remove_file(&path);
        return Err(CoreError::io("the api socket was not created mode 0600"));
    }
    Ok((listener, path))
}

async fn bind_tcp(port: u16) -> Result<TcpListener, CoreError> {
    let addr = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    require_loopback(addr)?;
    let listener = TcpListener::bind(addr).await.map_err(|err| CoreError::from_io(&err))?;
    let local = listener.local_addr().map_err(|err| CoreError::from_io(&err))?;
    require_loopback(local)?;
    Ok(listener)
}

fn rate_quota() -> Quota {
    // Both constants are non-zero, so `NonZeroU32::new` succeeds.
    let per_second = NonZeroU32::new(RATE_PER_SECOND).expect("rate is non-zero");
    let burst = NonZeroU32::new(RATE_BURST).expect("burst is non-zero");
    Quota::per_second(per_second).allow_burst(burst)
}
