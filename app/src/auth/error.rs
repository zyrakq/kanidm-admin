// app/src/auth/error.rs
//
// The API error convention: every error response is
// { "error": { "code", "message" } } with a stable machine-readable
// code the frontend localizes messages by.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiErrorCode {
    SessionExpired,
    ReauthRequired,
    KanidmUnreachable,
    ValidationError,
    AccessDenied,
    NotFound,
    Conflict,
    KanidmBadRequest,
    KanidmRejected,
    KanidmError,
    TooManyRequests,
}

impl ApiErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SessionExpired => "session_expired",
            Self::ReauthRequired => "reauth_required",
            Self::KanidmUnreachable => "kanidm_unreachable",
            Self::ValidationError => "validation_error",
            Self::AccessDenied => "access_denied",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::KanidmBadRequest => "kanidm_bad_request",
            Self::KanidmRejected => "kanidm_rejected",
            Self::KanidmError => "kanidm_error",
            Self::TooManyRequests => "too_many_requests",
        }
    }

    pub fn status(self) -> StatusCode {
        match self {
            Self::SessionExpired => StatusCode::UNAUTHORIZED,
            Self::ReauthRequired => StatusCode::FORBIDDEN,
            Self::KanidmUnreachable => StatusCode::BAD_GATEWAY,
            Self::ValidationError => StatusCode::BAD_REQUEST,
            Self::AccessDenied => StatusCode::FORBIDDEN,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Conflict => StatusCode::CONFLICT,
            Self::KanidmBadRequest => StatusCode::BAD_REQUEST,
            Self::KanidmRejected => StatusCode::UNPROCESSABLE_ENTITY,
            Self::KanidmError => StatusCode::INTERNAL_SERVER_ERROR,
            Self::TooManyRequests => StatusCode::TOO_MANY_REQUESTS,
        }
    }
}

#[derive(Debug)]
pub struct ApiError {
    pub code: ApiErrorCode,
    pub message: String,
}

impl ApiError {
    pub fn new(code: ApiErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn session_expired() -> Self {
        Self::new(
            ApiErrorCode::SessionExpired,
            "Your session has expired. Please sign in again.",
        )
    }

    /// The session is valid but its recent-authentication (write) window
    /// has elapsed; the frontend starts the step-up flow.
    pub fn reauth_required() -> Self {
        Self::new(
            ApiErrorCode::ReauthRequired,
            "This operation requires elevated privileges. Re-authenticate to continue.",
        )
    }

    pub fn kanidm_unreachable() -> Self {
        Self::new(
            ApiErrorCode::KanidmUnreachable,
            "The Kanidm server is unreachable.",
        )
    }

    pub fn validation_error(message: impl Into<String>) -> Self {
        Self::new(ApiErrorCode::ValidationError, message)
    }

    /// App-level rate limit hit on login / reauth start / callback.
    /// Handlers attach the `Retry-After` header separately (seconds until
    /// the next allowed attempt).
    pub fn too_many_requests() -> Self {
        Self::new(
            ApiErrorCode::TooManyRequests,
            "Too many attempts. Please try again later.",
        )
    }

    /// JSON body in the shared error convention, usable when a response
    /// needs extra headers beyond what `into_response` attaches.
    pub fn body(&self) -> ErrorBody {
        ErrorBody {
            error: ErrorDetail {
                code: self.code.as_str().to_string(),
                message: self.message.clone(),
            },
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ErrorBody {
    pub error: ErrorDetail,
}

#[derive(Debug, Serialize)]
pub struct ErrorDetail {
    pub code: String,
    pub message: String,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.code.status(), Json(self.body())).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn api_error_renders_json_error_body() {
        let response = ApiError::reauth_required().into_response();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("parse body");
        assert_eq!(body["error"]["code"], "reauth_required");
        assert!(body["error"]["message"].is_string());
    }

    #[test]
    fn session_expired_code_and_status() {
        let error = ApiError::session_expired();
        assert_eq!(error.code, ApiErrorCode::SessionExpired);
        assert_eq!(error.code.as_str(), "session_expired");
        assert_eq!(error.code.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn kanidm_unreachable_code_and_status() {
        let error = ApiError::kanidm_unreachable();
        assert_eq!(error.code, ApiErrorCode::KanidmUnreachable);
        assert_eq!(error.code.as_str(), "kanidm_unreachable");
        assert_eq!(error.code.status(), StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn too_many_requests_code_and_status() {
        let error = ApiError::too_many_requests();
        assert_eq!(error.code, ApiErrorCode::TooManyRequests);
        assert_eq!(error.code.as_str(), "too_many_requests");
        assert_eq!(error.code.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[test]
    fn validation_error_has_400_status() {
        let error = ApiError::validation_error("bad");
        assert_eq!(error.code, ApiErrorCode::ValidationError);
        assert_eq!(error.code.status(), StatusCode::BAD_REQUEST);
    }
}
