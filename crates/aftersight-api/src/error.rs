//! JSON errors. Messages are fixed strings.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

/// Body of every error response.
#[derive(Debug, Serialize)]
pub struct ErrorBody {
    /// Stable code such as `AS-API-401`.
    pub code: &'static str,
    /// Fixed sentence. It does not include a path, SQL, or captured text.
    pub message: &'static str,
}

/// Builds a JSON error response.
#[must_use]
pub fn json_error(status: StatusCode, code: &'static str, message: &'static str) -> Response {
    (status, Json(ErrorBody { code, message })).into_response()
}

/// `AS-API-400`. Route handlers use this when a body fails validation.
#[must_use]
pub fn bad_request() -> Response {
    invalid("the request is invalid")
}

/// `AS-API-400` with a static message. The message must not contain request data.
#[must_use]
pub fn invalid(message: &'static str) -> Response {
    json_error(StatusCode::BAD_REQUEST, "AS-API-400", message)
}

/// `AS-API-409`. Used when a settings change would weaken privacy.
#[must_use]
pub fn conflict(message: &'static str) -> Response {
    json_error(StatusCode::CONFLICT, "AS-API-409", message)
}

/// `AS-API-401`. The same body is used for a missing, malformed, wrong, or revoked token.
#[must_use]
pub fn unauthorized() -> Response {
    json_error(StatusCode::UNAUTHORIZED, "AS-API-401", "authentication required")
}

/// `AS-API-403`.
#[must_use]
pub fn forbidden() -> Response {
    json_error(StatusCode::FORBIDDEN, "AS-API-403", "the token does not allow this request")
}

/// `AS-API-403` for a foreign `Origin`.
#[must_use]
pub fn origin_rejected() -> Response {
    json_error(StatusCode::FORBIDDEN, "AS-API-403", "the request origin is not allowed")
}

/// `AS-API-404`.
#[must_use]
pub fn not_found() -> Response {
    missing("the route does not exist")
}

/// `AS-API-404` with a static message.
#[must_use]
pub fn missing(message: &'static str) -> Response {
    json_error(StatusCode::NOT_FOUND, "AS-API-404", message)
}

/// `AS-API-408`.
#[must_use]
pub fn timed_out() -> Response {
    json_error(StatusCode::REQUEST_TIMEOUT, "AS-API-408", "the request timed out")
}

/// `AS-API-413`.
#[must_use]
pub fn payload_too_large() -> Response {
    json_error(StatusCode::PAYLOAD_TOO_LARGE, "AS-API-413", "the request body is too large")
}

/// `AS-API-415`.
#[must_use]
pub fn unsupported_media() -> Response {
    json_error(
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "AS-API-415",
        "the content type must be application/json",
    )
}

/// `AS-API-421`.
#[must_use]
pub fn misdirected() -> Response {
    json_error(StatusCode::MISDIRECTED_REQUEST, "AS-API-421", "the host header is not allowed")
}

/// `AS-API-429`.
#[must_use]
pub fn too_many_requests() -> Response {
    json_error(StatusCode::TOO_MANY_REQUESTS, "AS-API-429", "the request rate is too high")
}

/// `AS-API-429` when this token already has an image request in flight.
#[must_use]
pub fn image_busy() -> Response {
    json_error(
        StatusCode::TOO_MANY_REQUESTS,
        "AS-API-429",
        "an image request is already in progress",
    )
}

/// `AS-API-500`.
#[must_use]
pub fn internal() -> Response {
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "AS-API-500", "the request failed")
}

/// `AS-API-501`.
#[must_use]
#[allow(dead_code)]
pub fn not_implemented() -> Response {
    json_error(StatusCode::NOT_IMPLEMENTED, "AS-API-501", "this route is not available")
}

/// `AS-API-503`.
#[must_use]
pub fn unavailable() -> Response {
    json_error(StatusCode::SERVICE_UNAVAILABLE, "AS-API-503", "the service is unavailable")
}

#[cfg(test)]
mod tests {
    use super::{bad_request, internal};

    #[test]
    fn client_and_server_codes_stay_stable() {
        let bad = bad_request();
        let failed = internal();
        assert_eq!(bad.status().as_u16(), 400);
        assert_eq!(failed.status().as_u16(), 500);
    }
}
