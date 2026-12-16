//! A one-request HTTP/1.1 client over a TCP connection to the pinned address.
//!
//! No pool, no resolver, no proxy (proxy environment variables are never
//! read: there is no code here that could use them), no redirects (a 3xx
//! status is an error). The connection task is aborted when the response is
//! dropped, which closes the socket.

use std::time::Duration;

use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::endpoint::Endpoint;
use crate::error::{LlmError, TimeoutKind};

/// Aborts the connection task, closing the socket, when dropped.
pub(crate) struct Connection(JoinHandle<()>);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs a connection step within the connect budget.
async fn within_connect<T, E>(
    limit: Duration,
    addr: std::net::SocketAddr,
    step: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, LlmError> {
    tokio::time::timeout(limit, step)
        .await
        .map_err(|_| LlmError::Timeout(TimeoutKind::Connect))?
        .map_err(|_| LlmError::Connect(addr))
}

/// Something accepts a TCP connection at `endpoint`'s pinned address within
/// `limit`. Nothing is sent; the socket is closed at once. The daemon's
/// health probe uses this to tell "nothing is listening" from a listener
/// that is not Ollama.
pub async fn reachable(endpoint: &Endpoint, limit: Duration) -> bool {
    matches!(tokio::time::timeout(limit, TcpStream::connect(endpoint.addr())).await, Ok(Ok(_)))
}

/// Opens a connection to `endpoint` (within `connect`), sends one request
/// and waits for the response head until `head_deadline`.
pub(crate) async fn send(
    endpoint: Endpoint,
    method: Method,
    path: &str,
    body: Option<Vec<u8>>,
    connect: Duration,
    head_deadline: Instant,
    head_timeout: TimeoutKind,
) -> Result<(Response<Incoming>, Connection), LlmError> {
    let addr = endpoint.addr();
    let stream = within_connect(connect, addr, TcpStream::connect(addr)).await?;
    let _ = stream.set_nodelay(true);
    let (mut sender, connection) = within_connect(
        connect,
        addr,
        hyper::client::conn::http1::handshake::<_, Full<Bytes>>(hyper_util::rt::TokioIo::new(
            stream,
        )),
    )
    .await?;
    let connection = Connection(tokio::spawn(async move {
        let _ = connection.await;
    }));
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(http::header::HOST, endpoint.host_header())
        .header(http::header::ACCEPT, "application/json, application/x-ndjson");
    if body.is_some() {
        builder = builder.header(http::header::CONTENT_TYPE, "application/json");
    }
    let request = builder
        .body(Full::new(Bytes::from(body.unwrap_or_default())))
        .map_err(|_| LlmError::Protocol)?;
    let response = tokio::time::timeout_at(head_deadline, sender.send_request(request))
        .await
        .map_err(|_| LlmError::Timeout(head_timeout))?
        .map_err(|_| LlmError::Protocol)?;
    if response.status().is_redirection() {
        return Err(LlmError::Redirect);
    }
    Ok((response, connection))
}

/// Maps a non-success status.
pub(crate) fn status_error(status: StatusCode) -> LlmError {
    if status == StatusCode::NOT_FOUND {
        LlmError::ModelMissing
    } else {
        LlmError::Status(status.as_u16())
    }
}

/// Reads a whole body of at most `cap` bytes before `deadline`.
pub(crate) async fn read_body(
    mut body: Incoming,
    cap: usize,
    deadline: Instant,
) -> Result<Vec<u8>, LlmError> {
    let mut out = Vec::new();
    loop {
        let frame = tokio::time::timeout_at(deadline, body.frame())
            .await
            .map_err(|_| LlmError::Timeout(TimeoutKind::Response))?;
        match frame {
            None => return Ok(out),
            Some(Err(_)) => return Err(LlmError::Protocol),
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    if out.len() + data.len() > cap {
                        return Err(LlmError::Protocol);
                    }
                    out.extend_from_slice(&data);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::*;

    /// A loopback connect cannot be made to hang on macOS (a full backlog
    /// is reset, not dropped), so the budget is tested on a step that never
    /// finishes, as a SYN to a black hole would.
    #[tokio::test]
    async fn a_connect_step_that_never_finishes_times_out_at_the_budget() {
        let addr = SocketAddr::from(([127, 0, 0, 1], 11434));
        let started = std::time::Instant::now();
        let outcome = within_connect(
            Duration::from_millis(200),
            addr,
            std::future::pending::<Result<(), std::io::Error>>(),
        )
        .await;
        assert_eq!(outcome, Err(LlmError::Timeout(TimeoutKind::Connect)));
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(200) && took < Duration::from_secs(1), "{took:?}");
        let refused = within_connect(Duration::from_secs(1), addr, async {
            Err::<(), _>(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
        })
        .await;
        assert_eq!(refused, Err(LlmError::Connect(addr)));
    }
}
