// app/src/proxy/handler.rs
//
// The catch-all reverse proxy: /api/kanidm/{*path} -> {kanidm}/{path}.
// Pipeline: session cookie -> server-side session lookup (401 envelope +
// cookie clear; may refresh the ID token) -> normalize the upstream
// target + allowlist the normalized path (403; traversal, `//`,
// backslashes, control chars and %2f/%5c are rejected) -> write-window
// precheck from the session for write methods AND the state-changing GET
// endpoints `_credential/_update_intent[/ttl]` and `_message/_send_test`
// (403 reauth_required, BEFORE any upstream call, so withStepUp works
// for every proxied write) -> forward (upstream Bearer is the configured
// Kanidm API token — never the session cookie value or the OIDC tokens;
// content-type verbatim, buffered body, normalized path+query) -> map
// response (status preserved, error envelope, capped upstream text).

use axum::body::{to_bytes, Body, Bytes};
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Json, Router};

use super::allowlist::{is_allowed, normalize_upstream_target};
use super::error_map::map_upstream_error;
use super::forwarder::ForwardRequest;
use crate::auth::error::{ApiError, ApiErrorCode};
use crate::auth::session::{clear_cookie_error_response, load_session, now_unix};
use crate::auth::AppState;

/// Body limit for proxied requests (image uploads are the largest
/// payloads; 10 MB is generous).
const MAX_BODY_BYTES: usize = 10 * 1024 * 1024;

/// Proxy sub-router; merged into the application router in routes.rs.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/kanidm/{*path}", any(proxy))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
}

pub async fn proxy(State(state): State<AppState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let method = parts.method;
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_default();
    // Strip the /api/kanidm prefix. Everything after this point works
    // from the normalized target, never from this raw string (KA-04).
    let raw_upstream_target = path_and_query
        .strip_prefix("/api/kanidm")
        .unwrap_or(&path_and_query)
        .to_string();

    // 1. Server-side session lookup (401 + clear cookie when absent,
    //    expired or invalidated; may refresh the ID token via the
    //    provider before returning).
    let session = match load_session(&state, &parts.headers).await {
        Ok(session) => session,
        Err(error) => return clear_cookie_error_response(error),
    };

    // 2. Parse + normalize the upstream target, THEN allowlist it, and
    //    forward exactly the parsed path+query (never the raw string).
    //    Rejects dot-segment traversal, `//`, backslashes, control chars
    //    and percent-encoded separators with 403 access_denied.
    let upstream_target = match normalize_upstream_target(&raw_upstream_target) {
        Ok(target) => target,
        Err(()) => {
            return ApiError::new(ApiErrorCode::AccessDenied, "Path not allowed.").into_response();
        }
    };
    if !is_allowed(&method, &upstream_target.path) {
        return ApiError::new(ApiErrorCode::AccessDenied, "Path not allowed.").into_response();
    }

    // 3. Write-privilege precheck for mutating requests: write methods
    //    and the state-changing GET endpoints
    //    `_credential/_update_intent[/<ttl>]` and `_message/_send_test`
    //    require an active write window (KA-27). Read-only `_`-prefixed
    //    GETs (attribute, image, status, token views, ...) stay allowed.
    if requires_write_window(&method, &upstream_target.path) && !session.write_privilege(now_unix())
    {
        return ApiError::reauth_required().into_response();
    }

    // 4. Buffer the body (DELETE-with-body must survive: system badlist
    //    removal sends a JSON array in a DELETE).
    let body = match to_bytes(body, MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            // Body could not be buffered: in practice this is the
            // DefaultBodyLimit / to_bytes length limit firing on an
            // oversized body. axum's convention for that is 413
            // Payload Too Large; we mirror it with our error envelope.
            // Accepted behavior: no nicer envelope is warranted here.
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(ApiError::validation_error("Request body too large or malformed.").body()),
            )
                .into_response();
        }
    };

    // 5. Forward.
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let forward_request = ForwardRequest {
        method: method.clone(),
        path_and_query: upstream_target.path_and_query(),
        content_type,
        body,
        // Upstream /v1 calls authenticate with the configured service-
        // account API token. The session cookie id and the OIDC tokens
        // never leave this process.
        bearer_token: state.api_token.expose().to_string(),
    };

    match state.proxy.forward(forward_request).await {
        Ok(upstream) => match upstream.status.is_success() {
            true => passthrough(upstream.status, upstream.content_type, upstream.body),
            false => upstream_error(upstream.status, &upstream.body),
        },
        Err(_) => ApiError::kanidm_unreachable().into_response(),
    }
}

/// True when the request needs an active write window: any write method,
/// plus the state-changing GET/HEAD endpoints Kanidm exposes (KA-27):
/// `.../_credential/_update_intent` (optionally followed by a numeric
/// TTL) and `.../_message/_send_test`. Read-only `_`-prefixed GETs
/// (`_attr`, `_image`, `_unix/_token`, `_status`, `_ready`, ...) stay
/// available to read-only sessions.
///
/// The precheck is advisory: Kanidm enforces its own AccessScope on
/// every forwarded call.
fn requires_write_window(method: &Method, path: &str) -> bool {
    if matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) {
        return true;
    }
    if method == Method::GET || method == Method::HEAD {
        return is_mutating_get_action(path);
    }
    false
}

/// The known state-changing endpoints whose HTTP method is GET (Kanidm
/// vendor actions). Anything else with a `_` segment is treated as a
/// read.
fn is_mutating_get_action(path: &str) -> bool {
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    for (index, pair) in segments.windows(2).enumerate() {
        if pair == ["_credential", "_update_intent"] {
            let rest = &segments[index + 2..];
            let trailing_ttl = rest.len() == 1
                && !rest[0].is_empty()
                && rest[0].bytes().all(|b| b.is_ascii_digit());
            if rest.is_empty() || trailing_ttl {
                return true;
            }
        }
    }
    segments.len() >= 2
        && segments[segments.len() - 2] == "_message"
        && segments[segments.len() - 1] == "_send_test"
}

/// 2xx passthrough: status + content-type + body verbatim.
fn passthrough(status: StatusCode, content_type: Option<String>, body: Bytes) -> Response {
    let mut response = Response::builder().status(status);
    if let Some(content_type) = content_type {
        response = response.header(header::CONTENT_TYPE, content_type);
    }
    response.body(Body::from(body)).unwrap()
}

/// Upstream error: original status + envelope; 401 also clears the cookie.
fn upstream_error(status: StatusCode, body: &[u8]) -> Response {
    let mapped = map_upstream_error(status, body);
    if mapped.status == StatusCode::UNAUTHORIZED {
        return (
            mapped.status,
            [(
                header::SET_COOKIE,
                crate::auth::cookie::build_clear_cookie(),
            )],
            Json(mapped.error.body()),
        )
            .into_response();
    }
    (mapped.status, Json(mapped.error.body())).into_response()
}

// ---------------------------------------------------------------------------
// Tests (mock-based, no live Kanidm)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::super::forwarder::ForwardResponse;
    use super::*;
    use crate::auth::cookie::SESSION_COOKIE_NAME;
    use crate::auth::test_support as auth_ts;
    use crate::proxy::forwarder::test_support::{ok_json_response, MockForwarder};
    use axum::http::Request;
    use std::sync::Arc;
    use tower::ServiceExt;

    /// Session ids pre-seeded into the test AppState by
    /// `app_state_with_forwarder`: live write window, read-only, expired.
    fn live_token() -> String {
        auth_ts::live_write_session_id()
    }

    fn readonly_token() -> String {
        auth_ts::read_only_session_id()
    }

    fn expired_token() -> String {
        auth_ts::expired_session_id()
    }

    fn router(forwarder: Arc<MockForwarder>) -> Router {
        routes().with_state(auth_ts::app_state_with_forwarder(forwarder))
    }

    fn request(method: &str, uri: &str, token: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("cookie", format!("{SESSION_COOKIE_NAME}={token}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("build request")
    }

    fn request_without_cookie(method: &str, uri: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("build request")
    }

    fn multipart_request(uri: &str, token: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("cookie", format!("{SESSION_COOKIE_NAME}={token}"))
            .header("content-type", "multipart/form-data; boundary=XYZ123")
            .body(Body::from(body.to_string()))
            .expect("build request")
    }

    fn upstream_response(status: StatusCode, body: &'static [u8]) -> ForwardResponse {
        ForwardResponse {
            status,
            content_type: Some("application/json".to_string()),
            body: Bytes::from_static(body),
        }
    }

    async fn json_body(response: Response) -> serde_json::Value {
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        serde_json::from_slice(&bytes).expect("parse json body")
    }

    fn set_cookie(response: &Response) -> Option<String> {
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .find_map(|value| value.to_str().ok().map(str::to_string))
    }

    #[tokio::test]
    async fn allowed_get_is_forwarded_with_api_token_bearer() {
        let token = live_token();
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"[]"#)));

        let response = router(Arc::clone(&forwarder))
            .oneshot(request("GET", "/api/kanidm/v1/person", &token, ""))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::OK);
        let forwarded = forwarder.last_request().expect("forwarded request");
        assert_eq!(forwarded.path_and_query, "/v1/person");
        // Upstream bearer is the configured API token, never the session
        // cookie id.
        assert_eq!(forwarded.bearer_token, auth_ts::TEST_API_TOKEN);
        assert_ne!(forwarded.bearer_token, token);
        assert_eq!(forwarder.calls(), 1);
    }

    #[tokio::test]
    async fn upstream_bearer_is_independent_of_the_session_cookie_value() {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"[]"#)));
        let app = router(Arc::clone(&forwarder));

        for cookie_id in [live_token(), readonly_token()] {
            let response = app
                .clone()
                .oneshot(request("GET", "/api/kanidm/v1/person", &cookie_id, ""))
                .await
                .expect("router call");
            assert_eq!(response.status(), StatusCode::OK);
            let forwarded = forwarder.last_request().expect("forwarded request");
            assert_eq!(
                forwarded.bearer_token,
                auth_ts::TEST_API_TOKEN,
                "cookie id {cookie_id} must not influence the upstream bearer"
            );
            assert_ne!(forwarded.bearer_token, cookie_id);
        }
    }

    #[tokio::test]
    async fn denied_path_returns_403_without_upstream_call() {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"[]"#)));

        let response = router(Arc::clone(&forwarder))
            .oneshot(request(
                "POST",
                "/api/kanidm/raw/search",
                &live_token(),
                "{}",
            ))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = json_body(response).await;
        assert_eq!(body["error"]["code"], "access_denied");
        assert_eq!(forwarder.calls(), 0);
    }

    #[tokio::test]
    async fn write_to_images_denied() {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"[]"#)));

        let response = router(Arc::clone(&forwarder))
            .oneshot(request(
                "POST",
                "/api/kanidm/ui/images/domain",
                &live_token(),
                "{}",
            ))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(forwarder.calls(), 0);
    }

    #[tokio::test]
    async fn get_images_forwarded() {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"png"#)));

        let response = router(Arc::clone(&forwarder))
            .oneshot(request(
                "GET",
                "/api/kanidm/ui/images/oauth2/rs",
                &live_token(),
                "",
            ))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::OK);
        let forwarded = forwarder.last_request().expect("forwarded request");
        assert_eq!(forwarded.path_and_query, "/ui/images/oauth2/rs");
        assert_eq!(forwarder.calls(), 1);
    }

    #[tokio::test]
    async fn missing_cookie_returns_401_and_clears_cookie() {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"[]"#)));

        let response = router(Arc::clone(&forwarder))
            .oneshot(request_without_cookie("GET", "/api/kanidm/v1/person", ""))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let cookie = set_cookie(&response).expect("set-cookie header");
        assert!(cookie.contains("Max-Age=0"), "cookie: {cookie}");
        let body = json_body(response).await;
        assert_eq!(body["error"]["code"], "session_expired");
        assert_eq!(forwarder.calls(), 0);
    }

    #[tokio::test]
    async fn expired_token_returns_401() {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"[]"#)));

        let response = router(Arc::clone(&forwarder))
            .oneshot(request(
                "GET",
                "/api/kanidm/v1/person",
                &expired_token(),
                "",
            ))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(forwarder.calls(), 0);
    }

    #[tokio::test]
    async fn write_with_readonly_token_short_circuits_to_reauth_required() {
        let forwarder = Arc::new(MockForwarder::default());
        let response = router(Arc::clone(&forwarder))
            .oneshot(request(
                "POST",
                "/api/kanidm/v1/person",
                &readonly_token(),
                r#"{"attrs":{"name":["test"]}}"#,
            ))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(body["error"]["code"], "reauth_required");
        assert_eq!(forwarder.calls(), 0, "precheck must fire before forwarding");
    }

    #[tokio::test]
    async fn write_with_live_window_forwarded() {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"{}"#)));

        let response = router(Arc::clone(&forwarder))
            .oneshot(request(
                "POST",
                "/api/kanidm/v1/person",
                &live_token(),
                r#"{"attrs":{"name":["test"]}}"#,
            ))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(forwarder.calls(), 1);
    }

    #[tokio::test]
    async fn multipart_content_type_forwarded_verbatim() {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"{}"#)));
        let body = "--XYZ123\r\ncontent-disposition: form-data; name=\"file\"\r\n\r\nbinary\r\n--XYZ123--\r\n";

        let response = router(Arc::clone(&forwarder))
            .oneshot(multipart_request(
                "/api/kanidm/v1/person",
                &live_token(),
                body,
            ))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::OK);
        let forwarded = forwarder.last_request().expect("forwarded request");
        assert_eq!(
            forwarded.content_type.as_deref(),
            Some("multipart/form-data; boundary=XYZ123")
        );
    }

    #[tokio::test]
    async fn upstream_200_passes_status_body_content_type() {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(
            br#"{"id":"x"}"#,
        )));

        let response = router(Arc::clone(&forwarder))
            .oneshot(request("GET", "/api/kanidm/v1/person", &live_token(), ""))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE),
            Some(&header::HeaderValue::from_static("application/json"))
        );
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(bytes.as_ref(), br#"{"id":"x"}"#);
    }

    #[tokio::test]
    async fn upstream_401_maps_to_session_expired_and_clears_cookie() {
        let forwarder = Arc::new(MockForwarder::with_response(upstream_response(
            StatusCode::UNAUTHORIZED,
            br#"{"error":"SessionExpired"}"#,
        )));

        let response = router(Arc::clone(&forwarder))
            .oneshot(request("GET", "/api/kanidm/v1/person", &live_token(), ""))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let cookie = set_cookie(&response).expect("set-cookie header");
        assert!(cookie.contains("Max-Age=0"), "cookie: {cookie}");
        let body = json_body(response).await;
        assert_eq!(body["error"]["code"], "session_expired");
    }

    #[tokio::test]
    async fn upstream_403_uses_error_field_message() {
        let forwarder = Arc::new(MockForwarder::with_response(upstream_response(
            StatusCode::FORBIDDEN,
            br#"{"error":"AccessDenied"}"#,
        )));

        let response = router(Arc::clone(&forwarder))
            .oneshot(request("GET", "/api/kanidm/v1/person", &live_token(), ""))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = json_body(response).await;
        assert_eq!(body["error"]["code"], "access_denied");
        assert_eq!(body["error"]["message"], "AccessDenied");
    }

    #[tokio::test]
    async fn upstream_404_maps_to_not_found() {
        let forwarder = Arc::new(MockForwarder::with_response(upstream_response(
            StatusCode::NOT_FOUND,
            br#"{}"#,
        )));

        let response = router(Arc::clone(&forwarder))
            .oneshot(request("GET", "/api/kanidm/v1/person", &live_token(), ""))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = json_body(response).await;
        assert_eq!(body["error"]["code"], "not_found");
    }

    #[tokio::test]
    async fn upstream_409_maps_to_conflict_envelope() {
        let forwarder = Arc::new(MockForwarder::with_response(upstream_response(
            StatusCode::CONFLICT,
            br#"{"error":"EntryAlreadyExists"}"#,
        )));

        let response = router(Arc::clone(&forwarder))
            .oneshot(request(
                "POST",
                "/api/kanidm/v1/person",
                &live_token(),
                r#"{"attrs":{"name":["test"]}}"#,
            ))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(body["error"]["code"], "conflict");
        assert_eq!(body["error"]["message"], "EntryAlreadyExists");
    }

    #[tokio::test]
    async fn upstream_400_humanizes_operation_error() {
        let forwarder = Arc::new(MockForwarder::with_response(upstream_response(
            StatusCode::BAD_REQUEST,
            br#"{"no_matching_entries":null}"#,
        )));

        let response = router(Arc::clone(&forwarder))
            .oneshot(request("GET", "/api/kanidm/v1/person", &live_token(), ""))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = json_body(response).await;
        assert_eq!(body["error"]["code"], "kanidm_bad_request");
        assert_eq!(body["error"]["message"], "No matching entries");
    }

    #[tokio::test]
    async fn upstream_422_preserves_status_as_kanidm_rejected() {
        let forwarder = Arc::new(MockForwarder::with_response(upstream_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            br#"{}"#,
        )));

        let response = router(Arc::clone(&forwarder))
            .oneshot(request("GET", "/api/kanidm/v1/person", &live_token(), ""))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = json_body(response).await;
        assert_eq!(body["error"]["code"], "kanidm_rejected");
    }

    #[tokio::test]
    async fn upstream_500_preserves_status_as_kanidm_error() {
        let forwarder = Arc::new(MockForwarder::with_response(upstream_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            br#"{}"#,
        )));

        let response = router(Arc::clone(&forwarder))
            .oneshot(request("GET", "/api/kanidm/v1/person", &live_token(), ""))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = json_body(response).await;
        assert_eq!(body["error"]["code"], "kanidm_error");
    }

    #[tokio::test]
    async fn transport_error_returns_502_kanidm_unreachable() {
        let forwarder = Arc::new(MockForwarder::transport_error());

        let response = router(Arc::clone(&forwarder))
            .oneshot(request("GET", "/api/kanidm/v1/person", &live_token(), ""))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = json_body(response).await;
        assert_eq!(body["error"]["code"], "kanidm_unreachable");
    }

    #[tokio::test]
    async fn delete_with_body_is_forwarded() {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"{}"#)));
        let body = r#"["password123"]"#;

        let response = router(Arc::clone(&forwarder))
            .oneshot(request(
                "DELETE",
                "/api/kanidm/v1/system/_attr/badlist_password",
                &live_token(),
                body,
            ))
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::OK);
        let forwarded = forwarder.last_request().expect("forwarded request");
        assert_eq!(forwarded.body, Bytes::from_static(br#"["password123"]"#));
        assert_eq!(forwarder.calls(), 1);
    }

    #[tokio::test]
    async fn oversized_body_rejected() {
        // Accepted behavior: a body over the 10 MB route limit is
        // rejected with 413 Payload Too Large (axum's DefaultBodyLimit
        // convention, mirrored by the handler's envelope mapping)
        // instead of a 500.
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"{}"#)));
        let oversized = Request::builder()
            .method("POST")
            .uri("/api/kanidm/v1/person")
            .header("cookie", format!("{SESSION_COOKIE_NAME}={}", live_token()))
            .header("content-type", "application/json")
            .body(Body::from(vec![b'a'; MAX_BODY_BYTES + 1]))
            .expect("build request");

        let response = router(Arc::clone(&forwarder))
            .oneshot(oversized)
            .await
            .expect("router call");

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(forwarder.calls(), 0);
    }

    // --- KA-04: path normalization before allowlist + forward ------------

    #[tokio::test]
    async fn traversal_paths_get_403_access_denied_without_upstream_call() {
        for uri in [
            "/api/kanidm/v1/../ui/login",
            "/api/kanidm/v1/%2e%2e/ui/login",
            "/api/kanidm/v1/%2e%2e/%2e%2e/oauth2/token",
            "/api/kanidm/v1/../..%2f..%2foauth2/token",
            "/api/kanidm/v1/..%5c..%5cui/login",
            "/api/kanidm/v1//person",
            "/api/kanidm//evil.example/v1/person",
        ] {
            let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"[]"#)));
            let response = router(Arc::clone(&forwarder))
                .oneshot(request("GET", uri, &live_token(), ""))
                .await
                .expect("router call");
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "uri: {uri}");
            let body = json_body(response).await;
            assert_eq!(body["error"]["code"], "access_denied", "uri: {uri}");
            assert_eq!(forwarder.calls(), 0, "uri: {uri}");
        }
    }

    #[tokio::test]
    async fn normalized_path_is_what_gets_forwarded() {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"[]"#)));
        let response = router(Arc::clone(&forwarder))
            .oneshot(request("GET", "/api/kanidm/v1/./person", &live_token(), ""))
            .await
            .expect("router call");
        assert_eq!(response.status(), StatusCode::OK);
        let forwarded = forwarder.last_request().expect("forwarded request");
        assert_eq!(forwarded.path_and_query, "/v1/person");
    }

    #[tokio::test]
    async fn query_string_with_traversal_text_is_forwarded_intact() {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"[]"#)));
        let response = router(Arc::clone(&forwarder))
            .oneshot(request(
                "GET",
                "/api/kanidm/v1/person?x=/../ui",
                &live_token(),
                "",
            ))
            .await
            .expect("router call");
        assert_eq!(response.status(), StatusCode::OK);
        let forwarded = forwarder.last_request().expect("forwarded request");
        assert_eq!(forwarded.path_and_query, "/v1/person?x=/../ui");
    }

    #[tokio::test]
    async fn image_get_allowed_post_still_denied() {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"png"#)));
        let response = router(Arc::clone(&forwarder))
            .oneshot(request("GET", "/api/kanidm/ui/images/x", &live_token(), ""))
            .await
            .expect("router call");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            forwarder
                .last_request()
                .expect("forwarded request")
                .path_and_query,
            "/ui/images/x"
        );

        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"{}"#)));
        let response = router(Arc::clone(&forwarder))
            .oneshot(request(
                "POST",
                "/api/kanidm/ui/images/x",
                &live_token(),
                "{}",
            ))
            .await
            .expect("router call");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(forwarder.calls(), 0);
    }

    // --- KA-27: GET action endpoints require a write window --------------

    #[tokio::test]
    async fn action_get_with_readonly_token_requires_step_up() {
        for uri in [
            "/api/kanidm/v1/person/abc/_credential/_update_intent",
            "/api/kanidm/scim/v1/Person/abc/_message/_send_test",
        ] {
            let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"{}"#)));
            let response = router(Arc::clone(&forwarder))
                .oneshot(request("GET", uri, &readonly_token(), ""))
                .await
                .expect("router call");
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "uri: {uri}");
            let body = json_body(response).await;
            assert_eq!(body["error"]["code"], "reauth_required", "uri: {uri}");
            assert_eq!(forwarder.calls(), 0, "uri: {uri}");
        }
    }

    #[tokio::test]
    async fn action_get_with_write_window_is_forwarded() {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"{}"#)));
        let response = router(Arc::clone(&forwarder))
            .oneshot(request(
                "GET",
                "/api/kanidm/v1/person/abc/_credential/_update_intent",
                &live_token(),
                "",
            ))
            .await
            .expect("router call");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(forwarder.calls(), 1);
        let forwarded = forwarder.last_request().expect("forwarded request");
        assert_eq!(
            forwarded.path_and_query,
            "/v1/person/abc/_credential/_update_intent"
        );
    }

    #[tokio::test]
    async fn action_get_with_ttl_requires_step_up() {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"{}"#)));
        let response = router(Arc::clone(&forwarder))
            .oneshot(request(
                "GET",
                "/api/kanidm/v1/person/abc/_credential/_update_intent/300",
                &readonly_token(),
                "",
            ))
            .await
            .expect("router call");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            json_body(response).await["error"]["code"],
            "reauth_required"
        );
        assert_eq!(forwarder.calls(), 0);
    }

    #[tokio::test]
    async fn readonly_underscore_gets_stay_available_to_readonly_sessions() {
        for uri in [
            "/api/kanidm/v1/group/abc/_attr/member",
            "/api/kanidm/v1/group/abc/_unix/_token",
            "/api/kanidm/v1/person/abc/_credential/_status",
            "/api/kanidm/v1/oauth2/rs/_image",
            "/api/kanidm/scim/v1/Message/_ready",
        ] {
            let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"{}"#)));
            let response = router(Arc::clone(&forwarder))
                .oneshot(request("GET", uri, &readonly_token(), ""))
                .await
                .expect("router call");
            assert_eq!(response.status(), StatusCode::OK, "uri: {uri}");
            assert_eq!(forwarder.calls(), 1, "uri: {uri}");
        }
    }

    #[tokio::test]
    async fn normal_get_with_readonly_token_is_forwarded() {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"[]"#)));
        let response = router(Arc::clone(&forwarder))
            .oneshot(request(
                "GET",
                "/api/kanidm/v1/person",
                &readonly_token(),
                "",
            ))
            .await
            .expect("router call");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(forwarder.calls(), 1);
    }
}
