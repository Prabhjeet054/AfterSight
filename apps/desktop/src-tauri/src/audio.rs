//! `aftersight-audio://localhost/<id>`: decrypted audio for `<audio>` tags.
//!
//! The handler checks the method, the host, and the id format, asks the daemon
//! for the chunk (the daemon decrypts it and audits the read), and returns it
//! with `Cache-Control: no-store`. Errors carry no body. The webview never
//! fetches this URL itself.

use std::sync::Arc;

use tauri::http::{header, Method, Request, Response, StatusCode};
use tauri::{Manager, Runtime, UriSchemeContext, UriSchemeResponder};

use crate::daemon::Daemon;
use crate::validate::frame_id_text;

/// The scheme name registered with the webview.
pub const SCHEME: &str = "aftersight-audio";

/// What a request asks for, decided before anything touches the daemon.
#[derive(Debug, PartialEq, Eq)]
pub enum AudioRequest {
    /// A well-formed request for this chunk id.
    Chunk(i64),
    /// Anything else, with the status to answer.
    Refused(StatusCode),
}

/// Parses `GET aftersight-audio://localhost/<id>` with no query or fragment.
#[must_use]
pub fn parse(request: &Request<Vec<u8>>) -> AudioRequest {
    if request.method() != Method::GET {
        return AudioRequest::Refused(StatusCode::METHOD_NOT_ALLOWED);
    }
    let uri = request.uri();
    let authority = uri.authority().map(tauri::http::uri::Authority::as_str);
    if uri.scheme_str() != Some(SCHEME) || authority != Some("localhost") {
        return AudioRequest::Refused(StatusCode::BAD_REQUEST);
    }
    if uri.query().is_some() {
        return AudioRequest::Refused(StatusCode::BAD_REQUEST);
    }
    let Some(id) = uri.path().strip_prefix('/').and_then(frame_id_text) else {
        return AudioRequest::Refused(StatusCode::BAD_REQUEST);
    };
    AudioRequest::Chunk(id)
}

/// The protocol handler. Runs the daemon call off the webview's thread.
pub fn handle<R: Runtime>(
    context: UriSchemeContext<'_, R>,
    request: Request<Vec<u8>>,
    responder: UriSchemeResponder,
) {
    let id = match parse(&request) {
        AudioRequest::Chunk(id) => id,
        AudioRequest::Refused(status) => {
            responder.respond(empty(status));
            return;
        }
    };
    let daemon = Arc::clone(context.app_handle().state::<Arc<Daemon>>().inner());
    tauri::async_runtime::spawn(async move {
        let response =
            match daemon.call(move |client| async move { client.audio_chunk(id).await }).await {
                Ok(bytes) => audio(bytes),
                Err(error) if error.code == "not_found" => empty(StatusCode::NOT_FOUND),
                Err(_) => empty(StatusCode::SERVICE_UNAVAILABLE),
            };
        responder.respond(response);
    });
}

fn audio(bytes: Vec<u8>) -> Response<Vec<u8>> {
    with_headers(Response::builder().status(StatusCode::OK))
        .header(header::CONTENT_TYPE, "audio/ogg")
        .body(bytes)
        .unwrap_or_else(|_| empty(StatusCode::INTERNAL_SERVER_ERROR))
}

fn empty(status: StatusCode) -> Response<Vec<u8>> {
    let mut response = Response::new(Vec::new());
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, header::HeaderValue::from_static("nosniff"));
    response
}

fn with_headers(builder: tauri::http::response::Builder) -> tauri::http::response::Builder {
    builder
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header("Cross-Origin-Resource-Policy", "same-origin")
}

#[cfg(test)]
mod tests {
    use tauri::http::{header, Method, Request, StatusCode};

    use super::{audio, empty, parse, AudioRequest};

    fn get(uri: &str) -> AudioRequest {
        parse(&Request::builder().uri(uri).body(Vec::new()).expect("request"))
    }

    #[test]
    fn only_a_plain_get_for_one_id_is_accepted() {
        assert_eq!(get("aftersight-audio://localhost/42"), AudioRequest::Chunk(42));
        let bad = AudioRequest::Refused(StatusCode::BAD_REQUEST);
        for uri in [
            "aftersight-audio://localhost/0",
            "aftersight-audio://localhost/-1",
            "aftersight-audio://localhost/42/x",
            "aftersight-audio://localhost/42?x=1",
            "aftersight-audio://localhost/../42",
            "aftersight-audio://localhost/../../etc/passwd",
            "aftersight-audio://../../etc/passwd",
            "aftersight-audio://localhost/",
            "aftersight-audio://localhost/abc",
            "aftersight-audio://evil.example/42",
            "aftersight-audio://localhost:8080/42",
            "https://localhost/42",
            "aftersight-audio://user@localhost/42",
        ] {
            assert_eq!(get(uri), bad, "{uri}");
        }
        let posted = Request::builder()
            .method(Method::POST)
            .uri("aftersight-audio://localhost/42")
            .body(Vec::new())
            .expect("request");
        assert_eq!(parse(&posted), AudioRequest::Refused(StatusCode::METHOD_NOT_ALLOWED));
    }

    #[test]
    fn responses_are_ogg_and_uncached() {
        let ok = audio(vec![1, 2, 3]);
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(ok.headers().get(header::CONTENT_TYPE).unwrap(), "audio/ogg");
        assert_eq!(ok.headers().get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(ok.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
        assert_eq!(ok.headers().get("Cross-Origin-Resource-Policy").unwrap(), "same-origin");
        let missing = empty(StatusCode::NOT_FOUND);
        assert_eq!(missing.body().as_slice(), b"" as &[u8]);
        assert_eq!(missing.headers().get(header::CACHE_CONTROL).unwrap(), "no-store");
    }
}
