//! `aftersight-frame://localhost/<id>`: frame images for `<img>` tags.
//!
//! The handler checks the method, the host, and the id format, asks the daemon
//! for the image (the daemon decrypts it on demand), and returns it with
//! `Cache-Control: no-store` so the webview keeps no copy on disk. Errors carry
//! no body.

use std::sync::Arc;

use tauri::http::{header, Method, Request, Response, StatusCode};
use tauri::{Manager, Runtime, UriSchemeContext, UriSchemeResponder};

use crate::daemon::Daemon;
use crate::validate::frame_id_text;

/// The scheme name registered with the webview.
pub const SCHEME: &str = "aftersight-frame";

/// What a request asks for, decided before anything touches the daemon.
#[derive(Debug, PartialEq, Eq)]
pub enum FrameRequest {
    /// A well-formed request for this frame id.
    Image(i64),
    /// Anything else, with the status to answer.
    Refused(StatusCode),
}

/// Parses `GET aftersight-frame://localhost/<id>` with no query or fragment.
#[must_use]
pub fn parse(request: &Request<Vec<u8>>) -> FrameRequest {
    if request.method() != Method::GET {
        return FrameRequest::Refused(StatusCode::METHOD_NOT_ALLOWED);
    }
    let uri = request.uri();
    // The whole authority, so a port or `user@` cannot ride along.
    let authority = uri.authority().map(tauri::http::uri::Authority::as_str);
    if uri.scheme_str() != Some(SCHEME) || authority != Some("localhost") {
        return FrameRequest::Refused(StatusCode::BAD_REQUEST);
    }
    if uri.query().is_some() {
        return FrameRequest::Refused(StatusCode::BAD_REQUEST);
    }
    let Some(id) = uri.path().strip_prefix('/').and_then(frame_id_text) else {
        return FrameRequest::Refused(StatusCode::BAD_REQUEST);
    };
    FrameRequest::Image(id)
}

/// The protocol handler. Runs the daemon call off the webview's thread.
pub fn handle<R: Runtime>(
    context: UriSchemeContext<'_, R>,
    request: Request<Vec<u8>>,
    responder: UriSchemeResponder,
) {
    let id = match parse(&request) {
        FrameRequest::Image(id) => id,
        FrameRequest::Refused(status) => {
            responder.respond(empty(status));
            return;
        }
    };
    let daemon = Arc::clone(context.app_handle().state::<Arc<Daemon>>().inner());
    tauri::async_runtime::spawn(async move {
        let response =
            match daemon.call(move |client| async move { client.frame_image(id).await }).await {
                Ok(bytes) => image(bytes),
                Err(error) if error.code == "not_found" => empty(StatusCode::NOT_FOUND),
                Err(_) => empty(StatusCode::SERVICE_UNAVAILABLE),
            };
        responder.respond(response);
    });
}

fn image(bytes: Vec<u8>) -> Response<Vec<u8>> {
    with_headers(Response::builder().status(StatusCode::OK))
        .header(header::CONTENT_TYPE, "image/jpeg")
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
    use tauri::http::{Method, Request, StatusCode};

    use super::{empty, image, parse, FrameRequest};

    fn get(uri: &str) -> FrameRequest {
        parse(&Request::builder().uri(uri).body(Vec::new()).expect("request"))
    }

    #[test]
    fn only_a_plain_get_for_one_id_is_accepted() {
        assert_eq!(get("aftersight-frame://localhost/42"), FrameRequest::Image(42));
        let bad = FrameRequest::Refused(StatusCode::BAD_REQUEST);
        for uri in [
            "aftersight-frame://localhost/0",
            "aftersight-frame://localhost/-1",
            "aftersight-frame://localhost/42/x",
            "aftersight-frame://localhost/42?x=1",
            "aftersight-frame://localhost/../42",
            "aftersight-frame://localhost/",
            "aftersight-frame://evil.example/42",
            "aftersight-frame://localhost:8080/42",
            "https://localhost/42",
            "aftersight-frame://localhost/99999999999999999999",
        ] {
            assert_eq!(get(uri), bad, "{uri}");
        }
        let post = Request::builder()
            .method(Method::POST)
            .uri("aftersight-frame://localhost/42")
            .body(Vec::new())
            .expect("request");
        assert_eq!(parse(&post), FrameRequest::Refused(StatusCode::METHOD_NOT_ALLOWED));
    }

    /// The URI as the webview would deliver it, or `None` when it is not even a
    /// valid URI (the webview cannot deliver those to the handler at all).
    fn delivered(uri: &str) -> Option<FrameRequest> {
        Request::builder().uri(uri).body(Vec::new()).ok().map(|request| parse(&request))
    }

    #[test]
    fn traversal_and_non_numeric_ids_are_refused() {
        let bad = Some(FrameRequest::Refused(StatusCode::BAD_REQUEST));
        for uri in [
            "aftersight-frame://../../etc/passwd",
            "aftersight-frame://..%2f..%2fetc%2fpasswd",
            "aftersight-frame://localhost/../../etc/passwd",
            "aftersight-frame://localhost/..%2f..%2fetc%2fpasswd",
            "aftersight-frame://localhost/%2e%2e/etc/passwd",
            "aftersight-frame://localhost//etc/passwd",
            "aftersight-frame://localhost/etc/passwd",
            "aftersight-frame://localhost/abc",
            "aftersight-frame://localhost/12a",
            "aftersight-frame://localhost/0x10",
            "aftersight-frame://localhost/1e3",
            "aftersight-frame://localhost/%31%32",
            "aftersight-frame://localhost/1%00",
            "aftersight-frame://localhost/ 1",
            "aftersight-frame://user@localhost/1",
            "aftersight-frame:/etc/passwd",
            "aftersight-frame:///1",
        ] {
            let outcome = delivered(uri);
            assert!(outcome.is_none() || outcome == bad, "{uri}: {outcome:?}");
        }
        // A fragment is never part of the request, so it cannot change the id.
        assert_eq!(delivered("aftersight-frame://localhost/7#../x"), Some(FrameRequest::Image(7)));
    }

    #[test]
    fn every_response_is_no_store() {
        for response in [image(vec![1, 2]), empty(StatusCode::NOT_FOUND)] {
            assert_eq!(response.headers()["cache-control"], "no-store");
            assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        }
        assert_eq!(image(Vec::new()).headers()["content-type"], "image/jpeg");
    }
}
