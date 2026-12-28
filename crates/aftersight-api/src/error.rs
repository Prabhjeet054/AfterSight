//! JSON errors. Messages are fixed strings.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

/// Every code the API returns. The `OpenAPI` document and the TypeScript client
/// are generated from this list, so a new code is a contract change.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, utoipa::ToSchema)]
pub enum ErrorCode {
    /// The query, path, or body failed validation.
    #[serde(rename = "AS-API-400")]
    BadRequest,
    /// Missing, malformed, wrong, or revoked token.
    #[serde(rename = "AS-API-401")]
    Unauthorized,
    /// The token scope or the request origin is not allowed.
    #[serde(rename = "AS-API-403")]
    Forbidden,
    /// Unknown route or record.
    #[serde(rename = "AS-API-404")]
    NotFound,
    /// The request ran past its deadline.
    #[serde(rename = "AS-API-408")]
    Timeout,
    /// A settings change would weaken privacy without `confirm_weaken`.
    #[serde(rename = "AS-API-409")]
    Conflict,
    /// The body, or a decrypted frame image, is too large.
    #[serde(rename = "AS-API-413")]
    PayloadTooLarge,
    /// TCP only: the content type is not `application/json`.
    #[serde(rename = "AS-API-415")]
    UnsupportedMediaType,
    /// TCP only: the `Host` header is not `127.0.0.1:<port>` or `localhost:<port>`.
    #[serde(rename = "AS-API-421")]
    Misdirected,
    /// The token's rate limit, or its single image slot, is exhausted.
    #[serde(rename = "AS-API-429")]
    RateLimited,
    /// The request failed inside the daemon.
    #[serde(rename = "AS-API-500")]
    Internal,
    /// The route is declared but not served by this build.
    #[serde(rename = "AS-API-501")]
    NotImplemented,
    /// A dependency such as the database or capture control is unavailable.
    #[serde(rename = "AS-API-503")]
    Unavailable,
}

impl ErrorCode {
    /// Every code, in status order.
    pub const ALL: [Self; 13] = [
        Self::BadRequest,
        Self::Unauthorized,
        Self::Forbidden,
        Self::NotFound,
        Self::Timeout,
        Self::Conflict,
        Self::PayloadTooLarge,
        Self::UnsupportedMediaType,
        Self::Misdirected,
        Self::RateLimited,
        Self::Internal,
        Self::NotImplemented,
        Self::Unavailable,
    ];

    /// The wire spelling, such as `AS-API-401`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BadRequest => "AS-API-400",
            Self::Unauthorized => "AS-API-401",
            Self::Forbidden => "AS-API-403",
            Self::NotFound => "AS-API-404",
            Self::Timeout => "AS-API-408",
            Self::Conflict => "AS-API-409",
            Self::PayloadTooLarge => "AS-API-413",
            Self::UnsupportedMediaType => "AS-API-415",
            Self::Misdirected => "AS-API-421",
            Self::RateLimited => "AS-API-429",
            Self::Internal => "AS-API-500",
            Self::NotImplemented => "AS-API-501",
            Self::Unavailable => "AS-API-503",
        }
    }

    /// The HTTP status that carries this code. Each code has exactly one.
    #[must_use]
    pub const fn status(self) -> StatusCode {
        match self {
            Self::BadRequest => StatusCode::BAD_REQUEST,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Timeout => StatusCode::REQUEST_TIMEOUT,
            Self::Conflict => StatusCode::CONFLICT,
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::UnsupportedMediaType => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::Misdirected => StatusCode::MISDIRECTED_REQUEST,
            Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            Self::NotImplemented => StatusCode::NOT_IMPLEMENTED,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    /// The code an HTTP status carries, if the API uses that status for errors.
    #[must_use]
    pub fn from_status(status: u16) -> Option<Self> {
        Self::ALL.into_iter().find(|code| code.status().as_u16() == status)
    }
}

/// Longest fixed error message. The schema bounds `message` with it.
pub const MAX_MESSAGE_LEN: usize = 128;

/// What the user can do about an error, when the code alone does not say.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorHint {
    /// Chat is turned off (`llm.enabled = false`): turn it on in settings.
    EnableChat,
    /// No chat model is chosen: choose one in settings.
    ChooseModel,
}

/// Body of every error response.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ErrorBody {
    /// Stable code such as `AS-API-401`.
    pub code: ErrorCode,
    /// Fixed sentence. It does not include a path, SQL, or captured text.
    #[schema(min_length = 1, max_length = 128)]
    pub message: &'static str,
    /// Stable next step, on the errors that have one (the chat routes' 409).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<ErrorHint>,
    /// The stable cloud error code (`cloud_auth`, `cloud_offline`, ...) on
    /// the cloud provider routes' 409 (P2-13).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(max_length = 32)]
    pub cloud_code: Option<&'static str>,
}

/// Builds a JSON error response. The status comes from the code.
#[must_use]
pub fn json_error(code: ErrorCode, message: &'static str) -> Response {
    debug_assert!(!message.is_empty() && message.len() <= MAX_MESSAGE_LEN);
    (code.status(), Json(ErrorBody { code, message, hint: None, cloud_code: None })).into_response()
}

/// [`json_error`] with a stable cloud error code.
#[must_use]
pub fn json_error_cloud(
    code: ErrorCode,
    message: &'static str,
    cloud_code: &'static str,
) -> Response {
    debug_assert!(!message.is_empty() && message.len() <= MAX_MESSAGE_LEN);
    (code.status(), Json(ErrorBody { code, message, hint: None, cloud_code: Some(cloud_code) }))
        .into_response()
}

/// [`json_error`] with a [`ErrorHint`].
#[must_use]
pub fn json_error_hint(code: ErrorCode, message: &'static str, hint: ErrorHint) -> Response {
    debug_assert!(!message.is_empty() && message.len() <= MAX_MESSAGE_LEN);
    (code.status(), Json(ErrorBody { code, message, hint: Some(hint), cloud_code: None }))
        .into_response()
}

/// `AS-API-400`. Route handlers use this when a body fails validation.
#[must_use]
pub fn bad_request() -> Response {
    invalid("the request is invalid")
}

/// `AS-API-400` with a static message. The message must not contain request data.
#[must_use]
pub fn invalid(message: &'static str) -> Response {
    json_error(ErrorCode::BadRequest, message)
}

/// `AS-API-409`. Used when a settings change would weaken privacy.
#[must_use]
pub fn conflict(message: &'static str) -> Response {
    json_error(ErrorCode::Conflict, message)
}

/// `AS-API-401`. The same body is used for a missing, malformed, wrong, or revoked token.
#[must_use]
pub fn unauthorized() -> Response {
    json_error(ErrorCode::Unauthorized, "authentication required")
}

/// `AS-API-403`.
#[must_use]
pub fn forbidden() -> Response {
    json_error(ErrorCode::Forbidden, "the token does not allow this request")
}

/// `AS-API-403` for a foreign `Origin`.
#[must_use]
pub fn origin_rejected() -> Response {
    json_error(ErrorCode::Forbidden, "the request origin is not allowed")
}

/// `AS-API-404`.
#[must_use]
pub fn not_found() -> Response {
    missing("the route does not exist")
}

/// `AS-API-404` with a static message.
#[must_use]
pub fn missing(message: &'static str) -> Response {
    json_error(ErrorCode::NotFound, message)
}

/// `AS-API-408`.
#[must_use]
pub fn timed_out() -> Response {
    json_error(ErrorCode::Timeout, "the request timed out")
}

/// `AS-API-413`.
#[must_use]
pub fn payload_too_large() -> Response {
    json_error(ErrorCode::PayloadTooLarge, "the request body is too large")
}

/// `AS-API-415`.
#[must_use]
pub fn unsupported_media() -> Response {
    json_error(ErrorCode::UnsupportedMediaType, "the content type must be application/json")
}

/// `AS-API-421`.
#[must_use]
pub fn misdirected() -> Response {
    json_error(ErrorCode::Misdirected, "the host header is not allowed")
}

/// `AS-API-429`.
#[must_use]
pub fn too_many_requests() -> Response {
    json_error(ErrorCode::RateLimited, "the request rate is too high")
}

/// `AS-API-429` when this token already has an image request in flight.
#[must_use]
pub fn image_busy() -> Response {
    json_error(ErrorCode::RateLimited, "an image request is already in progress")
}

/// `AS-API-500`.
#[must_use]
pub fn internal() -> Response {
    json_error(ErrorCode::Internal, "the request failed")
}

/// `AS-API-501`.
#[must_use]
#[allow(dead_code)]
pub fn not_implemented() -> Response {
    json_error(ErrorCode::NotImplemented, "this route is not available")
}

/// `AS-API-503`.
#[must_use]
pub fn unavailable() -> Response {
    json_error(ErrorCode::Unavailable, "the service is unavailable")
}

#[cfg(test)]
mod tests {
    use super::{bad_request, internal, ErrorCode};

    #[test]
    fn client_and_server_codes_stay_stable() {
        let bad = bad_request();
        let failed = internal();
        assert_eq!(bad.status().as_u16(), 400);
        assert_eq!(failed.status().as_u16(), 500);
    }

    #[test]
    fn each_code_has_one_status_and_its_serde_name_matches() {
        for code in ErrorCode::ALL {
            let wire = serde_json::to_value(code).expect("code");
            assert_eq!(wire.as_str(), Some(code.as_str()));
            assert!(code.as_str().ends_with(code.status().as_str()), "{}", code.as_str());
            assert_eq!(ErrorCode::from_status(code.status().as_u16()), Some(code));
        }
    }
}
