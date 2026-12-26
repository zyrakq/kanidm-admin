// app/src/auth/handlers.rs
//
// HTTP handlers for OIDC sign-in and the session endpoints.
//
// Flow:
//   GET  /api/auth/login            — create pending login (state, nonce,
//                                     PKCE verifier, return_to), set the
//                                     state cookie, 302 to the provider.
//   GET  /api/auth/oidc/callback    — consume the pending login, verify
//                                     the state cookie, exchange the code
//                                     (Basic client auth + PKCE verifier),
//                                     validate the ID token + admin gate,
//                                     create a server-side session, set the
//                                     session cookie, 302 back to return_to.
//   GET  /api/auth/reauth           — step-up: like login but requires an
//                                     active session and authorizes with
//                                     `prompt=login`; popup flows finish
//                                     at /reauth-complete.
//   GET  /api/auth/session          — session JSON or 401 + cookie clear.
//   GET  /api/auth/profile          — user + group names or 401.
//   POST /api/auth/logout           — remove session, best-effort revoke
//                                     the refresh token, clear cookie.
//
// Security invariants:
// - The browser never sees the refresh token, the client secret or the
//   Kanidm API token; only the opaque session id cookie and safe JSON.
// - `return_to` is a validated local path (never an absolute URL); an
//   invalid value falls back to `/` (consistent reject-or-default
//   choice — a browser navigation should not dead-end on a bad path).
// - The OIDC `state` must match the pending entry AND the state cookie
//   in constant time; pending entries are one-shot and TTL-bounded.
// - Error redirects use an allowlist of codes (`access_denied`,
//   `state_expired`, `auth_failed`, `not_admin`), never user input.
// - Logs never contain secrets; OIDC error messages are secret-free.

use std::time::Duration;

use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use axum::Router;
use serde::{Deserialize, Serialize};

use super::cookie::{
    build_clear_cookie, build_clear_popup_cookie, build_clear_state_cookie, build_set_cookie,
    build_set_popup_cookie, build_set_state_cookie, extract_popup_marker, extract_state_token,
};
use super::error::{ApiError, ApiErrorCode};
use super::oidc::{generate_pkce, random_token};
use super::ratelimit::ClientAddr;
use super::session::{
    clear_cookie_error_response, is_valid_state_token, load_session, now_unix, session_from_login,
    session_id_from_headers, state_matches, PendingLogin, Session, SessionUser,
};
use super::AppState;

/// Auth sub-router; merged into the application router in routes.rs.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/auth/login", get(login_start))
        .route("/api/auth/oidc/callback", get(callback))
        .route("/api/auth/reauth", get(reauth_start))
        .route("/api/auth/session", get(session))
        .route("/api/auth/logout", post(logout))
        .merge(super::profile::routes())
}

// ---------------------------------------------------------------------------
// Request / response shapes
// ---------------------------------------------------------------------------

/// Upper bound on the authorization code query value accepted from the
/// provider (Kanidm codes are ~630-char JWEs; anything huge is rejected
/// before it reaches the token endpoint).
const MAX_AUTHORIZATION_CODE_LEN: usize = 8_192;

/// Bounded best-effort refresh-token revocation timeout during logout.
const LOGOUT_REVOKE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Default, Deserialize)]
pub struct LoginQuery {
    #[serde(default)]
    pub return_to: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CallbackQuery {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ReauthQuery {
    #[serde(default)]
    pub return_to: Option<String>,
    /// `popup=1` marks a step-up flow started from the reauth modal.
    #[serde(default)]
    pub popup: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionResponse {
    pub user: SessionUser,
    pub session_expires_at: Option<i64>,
    pub write_until: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct LogoutResponse {
    pub ok: bool,
}

// ---------------------------------------------------------------------------
// return_to validation (open-redirect safety)
// ---------------------------------------------------------------------------

/// Longest accepted local return path.
pub(crate) const MAX_RETURN_TO_LEN: usize = 2_048;

/// Validate the `return_to` query value: only a safe local path is
/// accepted, anything else falls back to `/`.
pub(crate) fn validate_return_to(raw: Option<&str>) -> String {
    match raw {
        Some(value) if is_safe_local_path(value) => value.to_string(),
        _ => "/".to_string(),
    }
}

/// True for a path that stays on this origin when placed in `Location`.
///
/// Rejected: empty, non-`/` (absolute URLs, `javascript:`), protocol-
/// relative `//host`, backslashes (`/\evil` is treated as `//evil` by
/// browsers), control characters/CRLF/quotes/spaces, percent-encoded
/// backslash/CR/LF/NUL (`%5c`, `%0d`, `%0a`, `%00`), overly long values,
/// and paths that would bounce back into the auth endpoints (redirect
/// loops / JSON pages). The remaining value is printable ASCII starting
/// with exactly one `/`, so it cannot leave the origin.
fn is_safe_local_path(value: &str) -> bool {
    if value.is_empty() || value.len() > MAX_RETURN_TO_LEN {
        return false;
    }
    let bytes = value.as_bytes();
    if bytes[0] != b'/' {
        return false;
    }
    // `//host` is protocol-relative (off-site) to a browser.
    if bytes.len() >= 2 && bytes[1] == b'/' {
        return false;
    }
    // Printable ASCII without space; rejects control chars, CR/LF, quotes.
    if !bytes.iter().all(|byte| (0x21..=0x7e).contains(byte)) {
        return false;
    }
    if bytes
        .iter()
        .any(|byte| matches!(byte, b'\\' | b'"' | b'\'' | b'<' | b'>'))
    {
        return false;
    }
    // Percent-encoded forms of characters that could escape the path if
    // some intermediary decoded them again.
    let lower = value.to_ascii_lowercase();
    if lower.contains("%5c")
        || lower.contains("%0d")
        || lower.contains("%0a")
        || lower.contains("%00")
    {
        return false;
    }
    // Never redirect back into the auth API (login loop / JSON response).
    let path = value.split(['?', '#']).next().unwrap_or(value);
    if path == "/api/auth" || path.starts_with("/api/auth/") {
        return false;
    }
    true
}

/// Percent-encode a value for one query parameter.
fn encode_query_value(value: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("return_to", value)
        .finish()
}

// ---------------------------------------------------------------------------
// Response helpers
// ---------------------------------------------------------------------------

/// 302 with a `Location` header and any Set-Cookie headers (appended so
/// multiple cookies can be emitted on one response).
fn redirect_response(location: &str, cookies: &[String]) -> Response {
    let Ok(location_value) = HeaderValue::from_str(location) else {
        tracing::error!("could not encode redirect location as a header value");
        return ApiError::new(ApiErrorCode::KanidmError, "Could not build redirect.")
            .into_response();
    };
    let mut response = Response::new(axum::body::Body::empty());
    *response.status_mut() = StatusCode::FOUND;
    response
        .headers_mut()
        .insert(header::LOCATION, location_value);
    for cookie in cookies {
        if let Ok(value) = HeaderValue::from_str(cookie) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    response
}

/// 429 too_many_requests in the standard error envelope plus a
/// `Retry-After` header carrying the seconds until the next attempt.
fn rate_limited_response(retry_after_secs: u64) -> Response {
    let error = ApiError::too_many_requests();
    (
        error.code.status(),
        [(header::RETRY_AFTER, retry_after_secs.to_string())],
        Json(error.body()),
    )
        .into_response()
}

/// Allowlisted login/callback error codes shown as `?login_error=` or
/// `/reauth-complete?error=` (the frontend localizes these strings).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoginError {
    AccessDenied,
    StateExpired,
    AuthFailed,
    NotAdmin,
}

impl LoginError {
    fn as_str(self) -> &'static str {
        match self {
            Self::AccessDenied => "access_denied",
            Self::StateExpired => "state_expired",
            Self::AuthFailed => "auth_failed",
            Self::NotAdmin => "not_admin",
        }
    }
}

/// Redirect a failed callback to `/?login_error=<code>` (normal login)
/// or `/reauth-complete?error=<code>` (popup step-up), carrying the
/// state and popup cookie clears. The code is always one of the
/// allowlisted enum variants, never raw query input.
fn callback_error_redirect(code: LoginError, popup: bool, cookies: &[String]) -> Response {
    let location = if popup {
        format!("/reauth-complete?error={}", code.as_str())
    } else {
        format!("/?login_error={}", code.as_str())
    };
    redirect_response(&location, cookies)
}

/// Check the login-start rate limit (per client IP). `None` when the
/// attempt is allowed or no client address is available (unit tests and
/// non-TCP embeddings run unlimited).
fn check_login_rate_limit(state: &AppState, client: &ClientAddr) -> Option<Response> {
    let client_ip = client.0?.ip();
    match state.rate_limit.check_login(client_ip) {
        Ok(()) => None,
        Err(retry_after_secs) => Some(rate_limited_response(retry_after_secs)),
    }
}

fn check_reauth_rate_limit(state: &AppState, client: &ClientAddr) -> Option<Response> {
    let client_ip = client.0?.ip();
    match state.rate_limit.check_reauth(client_ip) {
        Ok(()) => None,
        Err(retry_after_secs) => Some(rate_limited_response(retry_after_secs)),
    }
}

fn check_callback_rate_limit(state: &AppState, client: &ClientAddr) -> Option<Response> {
    let client_ip = client.0?.ip();
    match state.rate_limit.check_callback(client_ip) {
        // A throttled callback must not destroy the flow: the state and
        // popup cookies stay in place so the same login can be retried
        // once the bucket refills.
        Ok(()) => None,
        Err(retry_after_secs) => Some(rate_limited_response(retry_after_secs)),
    }
}

/// Read the state cookie from the request headers (strict).
fn state_cookie_from_headers(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(extract_state_token)
}

/// True when the request carries the popup step-up marker cookie
/// (set by `/api/auth/reauth?popup=1`; strict, duplicate/invalid
/// values are treated as absent).
fn popup_cookie_present(headers: &HeaderMap) -> bool {
    headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(extract_popup_marker)
        .is_some()
}

fn session_response_body(session: &Session) -> SessionResponse {
    SessionResponse {
        user: session.user.clone(),
        session_expires_at: Some(session.session_expires_at),
        write_until: session.write_until,
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// GET /api/auth/login — start an OIDC login (browser navigation).
///
/// Creates a pending login (state, nonce, PKCE S256 verifier, validated
/// `return_to`), sets the state cookie and 302s to the provider's
/// authorization endpoint without `prompt`. A discovery/configuration
/// failure returns a 502 `kanidm_unreachable` JSON error (no secrets).
pub async fn login_start(
    State(state): State<AppState>,
    client: ClientAddr,
    query: Result<Query<LoginQuery>, QueryRejection>,
) -> Response {
    if let Some(response) = check_login_rate_limit(&state, &client) {
        return response;
    }
    let query = query.map(|Query(query)| query).unwrap_or_default();
    let return_to = validate_return_to(query.return_to.as_deref());

    let oidc_state = random_token();
    let nonce = random_token();
    let pkce = generate_pkce();

    let authorize_url = match state
        .oidc
        .authorization_url(&oidc_state, &nonce, &pkce.challenge, false)
        .await
    {
        Ok(url) => url,
        Err(error) => {
            // OidcError messages never contain secrets.
            tracing::warn!("OIDC login start failed: {error}");
            return ApiError::kanidm_unreachable().into_response();
        }
    };

    state.pending.insert(
        oidc_state.clone(),
        PendingLogin {
            nonce,
            code_verifier: pkce.verifier,
            return_to,
            popup: false,
            prompt_login: false,
            parent_session_id: None,
            created_at: now_unix(),
        },
    );

    redirect_response(
        authorize_url.as_str(),
        &[
            build_set_state_cookie(&oidc_state),
            // Clear any stale popup marker so a later normal login cannot
            // be misrouted to /reauth-complete on a callback failure.
            build_clear_popup_cookie(),
        ],
    )
}

/// GET /api/auth/oidc/callback — complete an OIDC login/step-up.
///
/// Ordering:
///  1. the query `state` shape is validated;
///  2. the state cookie is read and compared to the query state in
///     constant time;
///  3. only then is the pending entry consumed one-shot.
///
/// A callback without the matching state cookie therefore cannot burn a
/// live pending login. Both the state and popup cookies are cleared on
/// every outcome of this handler (success and failure); a 429 from the
/// rate limiter (returned before the handler body) leaves them alone.
/// Failures redirect to `/?login_error=<code>` or, for popup flows,
/// `/reauth-complete?error=<code>`; the popup mode comes from the pending
/// entry once it resolves and from the popup marker cookie before that.
pub async fn callback(
    State(state): State<AppState>,
    client: ClientAddr,
    headers: HeaderMap,
    query: Result<Query<CallbackQuery>, QueryRejection>,
) -> Response {
    if let Some(response) = check_callback_rate_limit(&state, &client) {
        return response;
    }
    let query = query.map(|Query(query)| query).unwrap_or_default();
    let clear_cookies = || [build_clear_state_cookie(), build_clear_popup_cookie()];
    // Before the pending entry resolves, a popup step-up is identified by
    // the marker cookie set at reauth start; afterwards the pending entry
    // is authoritative.
    let popup_before_pending = popup_cookie_present(&headers);

    // The query state must be a well-formed 32-byte random token before
    // it is used as a lookup key.
    let Some(query_state) = query
        .state
        .as_deref()
        .filter(|value| is_valid_state_token(value))
    else {
        return callback_error_redirect(
            LoginError::StateExpired,
            popup_before_pending,
            &clear_cookies(),
        );
    };

    // The state cookie must be present and equal the query state. This
    // check runs BEFORE the pending entry is consumed, so a leaked
    // `state` without the cookie cannot destroy a live pending login.
    let Some(cookie_state) = state_cookie_from_headers(&headers) else {
        return callback_error_redirect(
            LoginError::StateExpired,
            popup_before_pending,
            &clear_cookies(),
        );
    };
    if !state_matches(query_state, cookie_state) {
        return callback_error_redirect(
            LoginError::StateExpired,
            popup_before_pending,
            &clear_cookies(),
        );
    }

    // Consume the pending entry one-shot. Replay stays impossible: the
    // entry is gone after the first request that passes the cookie check,
    // and the provider authorization code is single-use.
    let Some(pending) = state.pending.take(query_state) else {
        return callback_error_redirect(
            LoginError::StateExpired,
            popup_before_pending,
            &clear_cookies(),
        );
    };
    let popup = pending.popup;
    // `prompt_login` records that this pending entry was created by the
    // step-up endpoint; it does not change the callback handling but is
    // logged so step-up exchanges are distinguishable in debug logs.
    if pending.prompt_login {
        tracing::debug!("OIDC callback for a step-up (prompt=login) request");
    }

    // Provider-reported error: only `access_denied` is distinguished; any
    // other value maps to the generic `auth_failed` code.
    if let Some(error) = query.error.as_deref() {
        let code = if error == "access_denied" {
            LoginError::AccessDenied
        } else {
            LoginError::AuthFailed
        };
        return callback_error_redirect(code, popup, &clear_cookies());
    }

    let Some(code) = query
        .code
        .as_deref()
        .filter(|value| !value.is_empty() && value.len() <= MAX_AUTHORIZATION_CODE_LEN)
    else {
        return callback_error_redirect(LoginError::AuthFailed, popup, &clear_cookies());
    };

    let login = match state
        .oidc
        .exchange_code(code, &pending.code_verifier, &pending.nonce)
        .await
    {
        Ok(login) => login,
        Err(error) => {
            tracing::warn!("OIDC code exchange failed: {error}");
            return callback_error_redirect(LoginError::AuthFailed, popup, &clear_cookies());
        }
    };

    // Mandatory admin group gate (also re-checked on every refresh).
    if !state.oidc.is_admin(&login.groups) {
        return callback_error_redirect(LoginError::NotAdmin, popup, &clear_cookies());
    }

    let now = now_unix();
    let session = session_from_login(&login, now, &state.oidc_settings);
    let session_id = random_token();
    let remaining = session.session_expires_at.saturating_sub(now);

    // A step-up (or any re-login) must not leave the previous server-side
    // session valid: drop the session recorded at reauth start and any
    // session id the request still carries before inserting the new one.
    // Removed sessions' refresh tokens simply become unreferenced
    // server-side; there is no need to revoke them synchronously (they can
    // no longer be reached by this app).
    if let Some(parent) = pending.parent_session_id.as_deref() {
        state.sessions.remove(parent);
    }
    if let Some(existing) = session_id_from_headers(&headers) {
        if existing != session_id {
            state.sessions.remove(&existing);
        }
    }

    state.sessions.insert(session_id.clone(), session);
    let cookies = [
        build_set_cookie(&session_id, Some(remaining)),
        build_clear_state_cookie(),
        build_clear_popup_cookie(),
    ];

    if popup {
        // Popup step-up ignores return_to; the frontend completes the
        // opener flow at /reauth-complete.
        return redirect_response("/reauth-complete?ok=1", &cookies);
    }
    // Re-validate the stored path (defense in depth; it was validated
    // when the pending entry was created).
    let return_to = validate_return_to(Some(pending.return_to.as_str()));
    redirect_response(&return_to, &cookies)
}

/// GET /api/auth/reauth — start a recent-authentication step-up.
///
/// Requires an active session; without one a normal login is started
/// (popup flows land on `/reauth-complete?error=auth_failed`). The
/// authorization request carries `prompt=login`.
pub async fn reauth_start(
    State(state): State<AppState>,
    client: ClientAddr,
    headers: HeaderMap,
    query: Result<Query<ReauthQuery>, QueryRejection>,
) -> Response {
    if let Some(response) = check_reauth_rate_limit(&state, &client) {
        return response;
    }
    let query = query.map(|Query(query)| query).unwrap_or_default();
    let popup = query.popup.as_deref() == Some("1");
    let return_to = validate_return_to(query.return_to.as_deref());

    // Step-up only makes sense for an existing session. If there is none
    // (or it expired / was invalidated), start a normal login instead.
    // The session id that started the step-up is kept on the pending entry
    // so the callback can remove it when the replacement session is
    // created (a step-up must not leave the old session valid).
    let parent_session_id = if load_session(&state, &headers).await.is_ok() {
        session_id_from_headers(&headers)
    } else {
        None
    };
    let Some(parent_session_id) = parent_session_id else {
        let clear_session = build_clear_cookie();
        let clear_popup = build_clear_popup_cookie();
        if popup {
            return redirect_response(
                "/reauth-complete?error=auth_failed",
                &[clear_session, clear_popup],
            );
        }
        let location = format!("/api/auth/login?{}", encode_query_value(&return_to));
        return redirect_response(&location, &[clear_session, clear_popup]);
    };

    let oidc_state = random_token();
    let nonce = random_token();
    let pkce = generate_pkce();

    let authorize_url = match state
        .oidc
        .authorization_url(&oidc_state, &nonce, &pkce.challenge, true)
        .await
    {
        Ok(url) => url,
        Err(error) => {
            tracing::warn!("OIDC reauth start failed: {error}");
            if popup {
                return redirect_response(
                    "/reauth-complete?error=auth_failed",
                    &[build_clear_state_cookie(), build_clear_popup_cookie()],
                );
            }
            return ApiError::kanidm_unreachable().into_response();
        }
    };

    state.pending.insert(
        oidc_state.clone(),
        PendingLogin {
            nonce,
            code_verifier: pkce.verifier,
            return_to,
            popup,
            prompt_login: true,
            parent_session_id: Some(parent_session_id),
            created_at: now_unix(),
        },
    );

    let popup_cookie = if popup {
        // Popup marker: callback failures that happen before the pending
        // entry resolves still land on /reauth-complete.
        build_set_popup_cookie()
    } else {
        // Non-popup reauth clears any stale marker.
        build_clear_popup_cookie()
    };
    redirect_response(
        authorize_url.as_str(),
        &[build_set_state_cookie(&oidc_state), popup_cookie],
    )
}

/// GET /api/auth/session — current user, write window and absolute
/// session expiry. Session lookup may refresh the ID token (see
/// `session::load_session`). 401 `session_expired` clears the cookie.
pub async fn session(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match load_session(&state, &headers).await {
        Ok(session) => (StatusCode::OK, Json(session_response_body(&session))).into_response(),
        Err(error) => clear_cookie_error_response(error),
    }
}

/// POST /api/auth/logout — remove the local session, best-effort revoke
/// the refresh token at the provider (bounded 5 s), always clear the
/// cookie and return `{"ok":true}`. Never fails on provider errors: the
/// local session is already gone, so the user is signed out here.
pub async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(session_id) = session_id_from_headers(&headers) {
        if let Some(session) = state.sessions.remove(&session_id) {
            if let Some(refresh_token) = session.refresh_token {
                let revoke = state.oidc.revoke_refresh_token(&refresh_token);
                match tokio::time::timeout(LOGOUT_REVOKE_TIMEOUT, revoke).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(
                            "OIDC refresh-token revocation failed during logout: {error}"
                        )
                    }
                    Err(_) => {
                        tracing::warn!("OIDC refresh-token revocation timed out during logout")
                    }
                }
            }
        }
    }
    (
        StatusCode::OK,
        [(header::SET_COOKIE, build_clear_cookie())],
        Json(LogoutResponse { ok: true }),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Tests (loopback mock OIDC provider; no live Kanidm)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::cookie::{POPUP_COOKIE_NAME, SESSION_COOKIE_NAME, STATE_COOKIE_NAME};
    use crate::auth::oidc::test_support::{MockIdentity, MockOidc};
    use crate::auth::oidc::OidcProvider;
    use crate::auth::session::{SessionStore, PENDING_LOGIN_TTL_SECS};
    use crate::auth::test_support as ts;
    use crate::proxy::forwarder::test_support::{ok_json_response, MockForwarder};
    use axum::body::{to_bytes, Body};
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use tower::ServiceExt;

    fn router_with_state(state: AppState) -> Router {
        routes().with_state(state)
    }

    fn get(uri: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .body(Body::empty())
            .expect("build request")
    }

    fn get_with_cookie(uri: &str, cookie: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .header("cookie", cookie)
            .body(Body::empty())
            .expect("build request")
    }

    fn post_with_cookie(uri: &str, cookie: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("cookie", cookie)
            .body(Body::empty())
            .expect("build request")
    }

    fn with_connect_info(mut request: Request<Body>, addr: &str) -> Request<Body> {
        let socket_addr: SocketAddr = addr.parse().expect("socket addr");
        request.extensions_mut().insert(ConnectInfo(socket_addr));
        request
    }

    async fn response_json(response: Response) -> serde_json::Value {
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        serde_json::from_slice(&bytes).expect("parse json body")
    }

    fn set_cookies(response: &Response) -> Vec<String> {
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok().map(str::to_string))
            .collect()
    }

    /// Extract the value of one named cookie from the Set-Cookie headers.
    fn cookie_value(cookies: &[String], name: &str) -> Option<String> {
        let prefix = format!("{name}=");
        cookies.iter().find_map(|cookie| {
            let pair = cookie.split(';').next()?;
            pair.strip_prefix(&prefix).map(str::to_string)
        })
    }

    fn location_header(response: &Response) -> String {
        response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .expect("location header")
            .to_string()
    }

    fn has_clear_state_cookie(cookies: &[String]) -> bool {
        cookies.iter().any(|cookie| {
            cookie.starts_with(&format!("{STATE_COOKIE_NAME}=;")) && cookie.contains("Max-Age=0")
        })
    }

    fn has_clear_popup_cookie(cookies: &[String]) -> bool {
        cookies.iter().any(|cookie| {
            cookie.starts_with(&format!("{POPUP_COOKIE_NAME}=;")) && cookie.contains("Max-Age=0")
        })
    }

    fn has_set_popup_cookie(cookies: &[String]) -> bool {
        cookies.iter().any(|cookie| {
            cookie.starts_with(&format!("{POPUP_COOKIE_NAME}=1;"))
                && cookie.contains("HttpOnly")
                && cookie.contains("Secure")
                && cookie.contains("SameSite=Lax")
                && cookie.contains("Path=/")
                && cookie.contains("Max-Age=600")
                && !cookie.contains("Domain=")
        })
    }

    /// Cookie header carrying the state cookie plus the popup marker.
    fn popup_cookie_header(state_cookie: &str) -> String {
        format!("{STATE_COOKIE_NAME}={state_cookie}; {POPUP_COOKIE_NAME}=1")
    }

    /// Start a login and return (authorize URL, state cookie value,
    /// state query value). Asserts the 302 + state cookie.
    async fn start_login(app: &Router, query: &str) -> (url::Url, String, String) {
        let response = app
            .clone()
            .oneshot(get(&format!("/api/auth/login{query}")))
            .await
            .expect("login start");
        assert_eq!(response.status(), StatusCode::FOUND);
        let authorize_url = url::Url::parse(&location_header(&response)).expect("authorize url");
        let cookies = set_cookies(&response);
        let state_cookie = cookie_value(&cookies, STATE_COOKIE_NAME).expect("state cookie");
        let state_param = authorize_url
            .query_pairs()
            .find(|(key, _)| key == "state")
            .map(|(_, value)| value.to_string())
            .expect("state query param");
        assert_eq!(state_cookie, state_param);
        (authorize_url, state_cookie, state_param)
    }

    /// Exercise the mock authorize endpoint and send the resulting
    /// callback request with the given state cookie.
    async fn complete_authorize(
        app: &Router,
        mock: &MockOidc,
        authorize_url: &url::Url,
        state_cookie: &str,
    ) -> Response {
        let callback_location = mock.authorize(authorize_url).await.expect("mock authorize");
        let parsed = url::Url::parse(&callback_location).expect("callback url");
        let uri = format!("{}?{}", parsed.path(), parsed.query().unwrap_or(""));
        let request = get_with_cookie(&uri, &format!("{STATE_COOKIE_NAME}={state_cookie}"));
        app.clone().oneshot(request).await.expect("callback")
    }

    /// Run a complete login flow and return the new session id.
    async fn login_to_session_id(app: &Router, mock: &MockOidc, query: &str) -> String {
        let (authorize_url, state_cookie, _) = start_login(app, query).await;
        let response = complete_authorize(app, mock, &authorize_url, &state_cookie).await;
        assert_eq!(response.status(), StatusCode::FOUND);
        let cookies = set_cookies(&response);
        cookie_value(&cookies, SESSION_COOKIE_NAME).expect("session cookie set")
    }

    fn mock_state(mock: &MockOidc) -> (AppState, Arc<MockForwarder>) {
        let forwarder = Arc::new(MockForwarder::with_response(ok_json_response(br#"[]"#)));
        let state = ts::app_state_for_mock(mock, forwarder.clone());
        (state, forwarder)
    }

    // ------------------------------------------------------------------
    // Login start
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn login_start_redirects_with_expected_params_and_state_cookie() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);

        let response = app.oneshot(get("/api/auth/login")).await.expect("call");
        assert_eq!(response.status(), StatusCode::FOUND);
        let location = location_header(&response);
        let authorize = url::Url::parse(&location).expect("authorize URL");
        assert!(
            location.starts_with(&format!("{}/oauth2/authorise?", mock.base_url())),
            "location: {location}"
        );
        let params: HashMap<String, String> = authorize.query_pairs().into_owned().collect();
        assert_eq!(
            params.get("response_type").map(String::as_str),
            Some("code")
        );
        assert_eq!(
            params.get("client_id").map(String::as_str),
            Some("kanidm-admin")
        );
        assert_eq!(
            params.get("redirect_uri").map(String::as_str),
            Some("http://localhost:4000/api/auth/oidc/callback")
        );
        assert_eq!(
            params.get("scope").map(String::as_str),
            Some("openid profile groups_name")
        );
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(
            params.get("code_challenge").map(String::len),
            Some(43),
            "S256 challenge is a 43-char base64url token"
        );
        assert_eq!(params.get("state").map(String::len), Some(43));
        assert_eq!(params.get("nonce").map(String::len), Some(43));
        assert!(
            !params.contains_key("prompt"),
            "login start must not prompt"
        );

        let cookies = set_cookies(&response);
        assert_eq!(
            cookies.len(),
            2,
            "state cookie + stale popup-marker clear: {cookies:?}"
        );
        assert!(
            has_clear_popup_cookie(&cookies),
            "login start must clear a stale popup marker: {cookies:?}"
        );
        let state_cookie = cookies
            .iter()
            .find(|cookie| cookie.starts_with(&format!("{STATE_COOKIE_NAME}=")))
            .expect("state cookie");
        let state_param = params.get("state").expect("state param");
        assert!(
            state_cookie.starts_with(&format!("{STATE_COOKIE_NAME}={state_param};")),
            "cookie: {state_cookie}"
        );
        for attribute in [
            "HttpOnly",
            "Secure",
            "SameSite=Lax",
            "Path=/",
            "Max-Age=600",
        ] {
            assert!(
                state_cookie.contains(attribute),
                "missing {attribute} in {state_cookie}"
            );
        }
        assert!(!state_cookie.contains("Domain="), "cookie: {state_cookie}");
        assert!(!state_cookie.contains("SameSite=Strict"));
    }

    #[tokio::test]
    async fn login_start_rate_limited_returns_429_with_retry_after() {
        use crate::auth::ratelimit::LOGIN_PER_IP_LIMIT;

        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);
        let client_addr = "203.0.113.5:41000";

        for attempt in 0..LOGIN_PER_IP_LIMIT {
            let response = app
                .clone()
                .oneshot(with_connect_info(get("/api/auth/login"), client_addr))
                .await
                .expect("call");
            assert_eq!(
                response.status(),
                StatusCode::FOUND,
                "attempt {attempt} should be allowed"
            );
        }
        let response = app
            .clone()
            .oneshot(with_connect_info(get("/api/auth/login"), client_addr))
            .await
            .expect("call");
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .expect("retry-after")
            .to_str()
            .expect("ascii")
            .parse::<u64>()
            .expect("numeric");
        assert!(
            (1..=60).contains(&retry_after),
            "retry-after: {retry_after}"
        );
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], "too_many_requests");

        // Another client IP is unaffected.
        let response = app
            .clone()
            .oneshot(with_connect_info(
                get("/api/auth/login"),
                "203.0.113.6:41001",
            ))
            .await
            .expect("call");
        assert_eq!(response.status(), StatusCode::FOUND);
    }

    #[tokio::test]
    async fn login_start_without_connect_info_is_not_rate_limited() {
        use crate::auth::ratelimit::LOGIN_PER_IP_LIMIT;

        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);
        for attempt in 0..=LOGIN_PER_IP_LIMIT {
            let response = app
                .clone()
                .oneshot(get("/api/auth/login"))
                .await
                .expect("call");
            assert_eq!(
                response.status(),
                StatusCode::FOUND,
                "attempt {attempt} bypasses the limiter"
            );
        }
    }

    #[tokio::test]
    async fn login_start_with_unreachable_provider_returns_502_json() {
        // Bind an accept-and-close listener: the port stays reserved for
        // this test (no parallel test can steal it) while every HTTP
        // connection is closed without a response, so discovery fails
        // fast and deterministically as a transport error.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let closing = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });
        let oidc_settings = ts::test_oidc_settings();
        let provider = OidcProvider::with_parts(
            &format!("http://{addr}"),
            &oidc_settings,
            reqwest::Client::builder()
                .timeout(Duration::from_secs(2))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("client"),
        )
        .expect("provider");
        let state = AppState::for_test(
            provider,
            oidc_settings,
            Arc::new(MockForwarder::default()),
            ts::TEST_API_TOKEN,
            Arc::new(SessionStore::new()),
        );
        let app = router_with_state(state);
        let response = app.oneshot(get("/api/auth/login")).await.expect("call");
        closing.abort();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], "kanidm_unreachable");
    }

    // ------------------------------------------------------------------
    // return_to validation (open redirect safety)
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn bad_return_to_falls_back_to_root() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);

        let too_long = format!("/{}", "a".repeat(3000));
        let bad_values = [
            "//evil.example",
            "https://evil.example/",
            "/\\evil.example",
            "/%5Cevil.example",
            // A double-encoded backslash stays a same-origin path
            // (`/%255C...` is not a scheme-relative URL after any single
            // decode), so it is not in the reject list.
            "/foo\r\nX-Injected: 1",
            "/foo%0d%0aX-Injected:%201",
            "javascript:alert(1)",
            "/api/auth/login",
            "/api/auth/reauth?popup=1",
            "/api/auth",
            "/api/auth/session",
            "",
            too_long.as_str(),
        ];
        for value in bad_values {
            let query = encode_query_value(value);
            let (authorize_url, state_cookie, _) = start_login(&app, &format!("?{query}")).await;
            let response = complete_authorize(&app, &mock, &authorize_url, &state_cookie).await;
            assert_eq!(response.status(), StatusCode::FOUND, "value {value:?}");
            assert_eq!(
                location_header(&response),
                "/",
                "value {value:?} must fall back to /"
            );
        }
    }

    #[tokio::test]
    async fn valid_local_return_to_is_preserved() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);
        let return_to = "/groups?tab=1#members";
        let query = encode_query_value(return_to);
        let (authorize_url, state_cookie, _) = start_login(&app, &format!("?{query}")).await;
        let response = complete_authorize(&app, &mock, &authorize_url, &state_cookie).await;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(location_header(&response), return_to);
    }

    #[test]
    fn return_to_validator_accepts_local_paths_only() {
        for good in ["/", "/groups", "/groups?x=1", "/persons#id", "/a-b_c.d"] {
            assert_eq!(validate_return_to(Some(good)), good, "value {good:?}");
        }
        for bad in [
            "",
            "groups",
            "//evil",
            "https://evil",
            "/\\evil",
            "/\\evil/path",
            "/%5cevil",
            "/%0d%0a",
            "/%00",
            "/foo bar",
            "/foo\r\nbar",
            "javascript:alert(1)",
            "/api/auth",
            "/api/auth/login",
            "/api/auth/reauth",
            "/api/auth/",
        ] {
            assert_eq!(validate_return_to(Some(bad)), "/", "value {bad:?}");
        }
        assert_eq!(validate_return_to(None), "/");
        let long = format!("/{}", "a".repeat(MAX_RETURN_TO_LEN));
        assert_eq!(validate_return_to(Some(&long)), "/");
        let max = format!("/{}", "a".repeat(MAX_RETURN_TO_LEN - 1));
        assert_eq!(validate_return_to(Some(&max)), max);
    }

    // ------------------------------------------------------------------
    // Callback success / session / profile / proxy
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn callback_success_sets_session_cookie_and_session_profile_work() {
        let mock = MockOidc::start().await;
        let (state, forwarder) = mock_state(&mock);
        // Merge the proxy routes too: this test exercises the proxied
        // upstream bearer after an OIDC login.
        let app = routes()
            .merge(crate::proxy::handler::routes())
            .with_state(state.clone());

        let (authorize_url, state_cookie, _) = start_login(&app, "?return_to=%2Fgroups").await;
        let response = complete_authorize(&app, &mock, &authorize_url, &state_cookie).await;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(location_header(&response), "/groups");

        let cookies = set_cookies(&response);
        let session_id = cookie_value(&cookies, SESSION_COOKIE_NAME).expect("session cookie set");
        assert_eq!(session_id.len(), 43);
        let session_cookie = cookies
            .iter()
            .find(|cookie| cookie.starts_with(&format!("{SESSION_COOKIE_NAME}={session_id};")))
            .expect("session cookie header");
        for attribute in [
            "HttpOnly",
            "Secure",
            "SameSite=Strict",
            "Path=/",
            "Max-Age=",
        ] {
            assert!(
                session_cookie.contains(attribute),
                "missing {attribute} in {session_cookie}"
            );
        }
        assert!(!session_cookie.contains("Domain="), "{session_cookie}");
        assert!(
            has_clear_state_cookie(&cookies),
            "state cookie must be cleared: {cookies:?}"
        );

        // The token request carried Basic client auth and a PKCE verifier.
        let token_requests = mock.requests_to("/oauth2/token");
        assert_eq!(token_requests.len(), 1);
        assert_eq!(token_requests[0].basic_auth_ok, Some(true));
        assert_eq!(
            token_requests[0].form.get("grant_type").map(String::as_str),
            Some("authorization_code")
        );
        assert!(token_requests[0].form.contains_key("code_verifier"));

        // GET /api/auth/session reflects the ID token claims.
        let session_cookie_header = format!("{SESSION_COOKIE_NAME}={session_id}");
        let response = app
            .clone()
            .oneshot(get_with_cookie("/api/auth/session", &session_cookie_header))
            .await
            .expect("session");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["user"]["id"], "0f8e1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b");
        assert_eq!(body["user"]["username"], "idm_admin");
        assert_eq!(body["user"]["displayName"], "Idm Admin");
        assert_eq!(body["user"]["email"], serde_json::Value::Null);
        let now = crate::auth::session::now_unix();
        let write_until = body["writeUntil"].as_i64().expect("writeUntil");
        let session_expires_at = body["sessionExpiresAt"].as_i64().expect("sessionExpiresAt");
        assert!(session_expires_at > now + 40_000, "{session_expires_at}");
        assert!(session_expires_at <= now + 43_200, "{session_expires_at}");
        // Default write window is 600 s from the ID token auth_time (~now).
        assert!(write_until > now + 500, "writeUntil: {write_until}");
        assert!(write_until <= now + 601, "writeUntil: {write_until}");

        // GET /api/auth/profile: group names from the session, uuid "".
        let response = app
            .clone()
            .oneshot(get_with_cookie("/api/auth/profile", &session_cookie_header))
            .await
            .expect("profile");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["user"]["username"], "idm_admin");
        assert_eq!(
            body["groups"],
            serde_json::json!([{ "uuid": "", "name": "idm_admins" }])
        );

        // The proxied API call uses the configured API token, never the
        // session cookie value.
        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/kanidm/v1/person",
                &session_cookie_header,
            ))
            .await
            .expect("proxy");
        assert_eq!(response.status(), StatusCode::OK);
        let forwarded = forwarder.last_request().expect("forwarded request");
        assert_eq!(forwarded.bearer_token, ts::TEST_API_TOKEN);
        assert_ne!(forwarded.bearer_token, session_id);

        // Changing the session cookie to another valid session does not
        // change the upstream bearer.
        let other_id =
            ts::seed_session(&state, ts::admin_session(crate::auth::session::now_unix()));
        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/kanidm/v1/person",
                &format!("{SESSION_COOKIE_NAME}={other_id}"),
            ))
            .await
            .expect("proxy");
        assert_eq!(response.status(), StatusCode::OK);
        let forwarded = forwarder.last_request().expect("forwarded request");
        assert_eq!(forwarded.bearer_token, ts::TEST_API_TOKEN);
        assert_ne!(forwarded.bearer_token, other_id);
    }

    #[tokio::test]
    async fn callback_defaults_to_root_when_no_return_to() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);
        let session_id = login_to_session_id(&app, &mock, "").await;
        assert_eq!(session_id.len(), 43);
        // Complete flow already asserted the redirect in the helper; do a
        // second flow to assert the default location explicitly.
        let (authorize_url, state_cookie, _) = start_login(&app, "").await;
        let response = complete_authorize(&app, &mock, &authorize_url, &state_cookie).await;
        assert_eq!(location_header(&response), "/");
    }

    #[tokio::test]
    async fn callback_state_is_one_shot_and_replay_fails() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);

        let (authorize_url, state_cookie, state_param) = start_login(&app, "").await;
        let callback_location = mock.authorize(&authorize_url).await.expect("authorize");
        let parsed = url::Url::parse(&callback_location).expect("url");
        let uri = format!("{}?{}", parsed.path(), parsed.query().unwrap_or(""));
        let cookie = format!("{STATE_COOKIE_NAME}={state_cookie}");

        let first = app
            .clone()
            .oneshot(get_with_cookie(&uri, &cookie))
            .await
            .expect("first callback");
        assert_eq!(first.status(), StatusCode::FOUND);
        assert_eq!(location_header(&first), "/");

        // Replaying the same callback fails: the pending entry is gone.
        let replay = app
            .clone()
            .oneshot(get_with_cookie(&uri, &cookie))
            .await
            .expect("replay");
        assert_eq!(replay.status(), StatusCode::FOUND);
        assert_eq!(location_header(&replay), "/?login_error=state_expired");
        assert!(has_clear_state_cookie(&set_cookies(&replay)));
        // The original state param is still a valid shape.
        assert!(is_valid_state_token(&state_param));
    }

    #[tokio::test]
    async fn callback_without_state_cookie_does_not_consume_pending_entry() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());

        let (authorize_url, state_cookie, state_param) = start_login(&app, "").await;
        let callback_location = mock.authorize(&authorize_url).await.expect("authorize");
        let parsed = url::Url::parse(&callback_location).expect("url");
        let uri = format!("{}?{}", parsed.path(), parsed.query().unwrap_or(""));

        // Cookie-less callback with the leaked state: rejected, but the
        // pending entry is NOT consumed (F5).
        let probe = app
            .clone()
            .oneshot(get(&uri))
            .await
            .expect("cookie-less callback");
        assert_eq!(probe.status(), StatusCode::FOUND);
        assert_eq!(location_header(&probe), "/?login_error=state_expired");
        let cookies = set_cookies(&probe);
        assert!(has_clear_state_cookie(&cookies));
        assert!(has_clear_popup_cookie(&cookies));
        assert_eq!(
            state.pending.len(),
            1,
            "cookie-less callback must not burn the pending login"
        );

        // A mismatched state cookie also leaves the pending entry intact.
        let mismatch = app
            .clone()
            .oneshot(get_with_cookie(
                &uri,
                &format!("{STATE_COOKIE_NAME}={}", random_token()),
            ))
            .await
            .expect("mismatched callback");
        assert_eq!(location_header(&mismatch), "/?login_error=state_expired");
        assert_eq!(state.pending.len(), 1);

        // The real callback with the correct state cookie still succeeds.
        let success = app
            .clone()
            .oneshot(get_with_cookie(
                &uri,
                &format!("{STATE_COOKIE_NAME}={state_cookie}"),
            ))
            .await
            .expect("real callback");
        assert_eq!(success.status(), StatusCode::FOUND);
        assert_eq!(location_header(&success), "/");
        assert!(cookie_value(&set_cookies(&success), SESSION_COOKIE_NAME).is_some());
        assert_eq!(state.pending.len(), 0);
        assert!(is_valid_state_token(&state_param));
    }

    #[tokio::test]
    async fn normal_login_callback_error_lands_on_root_and_clears_stale_marker() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());

        // Normal login callback error with no popup marker: lands on `/`
        // and clears both auth cookies (including any stale popup marker).
        let (_, _, state_param) = start_login(&app, "").await;
        let uri = format!("/api/auth/oidc/callback?code=whatever&state={state_param}");
        let response = app.clone().oneshot(get(&uri)).await.expect("callback");
        assert_eq!(location_header(&response), "/?login_error=state_expired");
        let cookies = set_cookies(&response);
        assert!(has_clear_state_cookie(&cookies));
        assert!(
            has_clear_popup_cookie(&cookies),
            "callback error must clear a stale popup marker: {cookies:?}"
        );

        // Normal login start also clears a stale marker before any
        // callback can happen (so it cannot misroute a later failure).
        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/auth/login",
                &format!("{POPUP_COOKIE_NAME}=1"),
            ))
            .await
            .expect("login start");
        let cookies = set_cookies(&response);
        assert!(
            has_clear_popup_cookie(&cookies),
            "login start must clear a stale marker: {cookies:?}"
        );
        assert!(!has_set_popup_cookie(&cookies));

        // A normal (non-popup) reauth start clears it as well and does not
        // set a new one.
        let session_id =
            ts::seed_session(&state, ts::admin_session(crate::auth::session::now_unix()));
        let response = app
            .oneshot(get_with_cookie(
                "/api/auth/reauth",
                &format!("{}; {POPUP_COOKIE_NAME}=1", ts::session_cookie(&session_id)),
            ))
            .await
            .expect("reauth start");
        assert_eq!(response.status(), StatusCode::FOUND);
        let cookies = set_cookies(&response);
        assert!(has_clear_popup_cookie(&cookies));
        assert!(!has_set_popup_cookie(&cookies));
    }

    #[tokio::test]
    async fn normal_login_callback_replaces_the_existing_session_cookie_session() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());
        let old_session_id =
            ts::seed_session(&state, ts::admin_session(crate::auth::session::now_unix()));

        let (authorize_url, state_cookie, _) = start_login(&app, "").await;
        let callback_location = mock.authorize(&authorize_url).await.expect("authorize");
        let parsed = url::Url::parse(&callback_location).expect("url");
        let uri = format!("{}?{}", parsed.path(), parsed.query().unwrap_or(""));
        let cookie_header = format!(
            "{}; {STATE_COOKIE_NAME}={state_cookie}",
            ts::session_cookie(&old_session_id)
        );
        let response = app
            .clone()
            .oneshot(get_with_cookie(&uri, &cookie_header))
            .await
            .expect("callback");
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(location_header(&response), "/");
        let new_session_id =
            cookie_value(&set_cookies(&response), SESSION_COOKIE_NAME).expect("new session cookie");
        assert_ne!(new_session_id, old_session_id);

        // Only the new session remains; the old id no longer resolves.
        assert_eq!(state.sessions.len(), 1);
        assert!(state.sessions.get(&old_session_id).is_none());
        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/auth/session",
                &ts::session_cookie(&old_session_id),
            ))
            .await
            .expect("old session");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(state.sessions.get(&old_session_id).is_none());
        assert_eq!(state.sessions.len(), 1);
        let response = app
            .oneshot(get_with_cookie(
                "/api/auth/session",
                &ts::session_cookie(&new_session_id),
            ))
            .await
            .expect("new session");
        assert_eq!(response.status(), StatusCode::OK);
    }

    // ------------------------------------------------------------------
    // Callback failures
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn callback_state_cookie_mismatch_is_state_expired() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);

        let (_, _, state_param) = start_login(&app, "").await;
        let wrong_cookie = random_token();
        let uri = format!("/api/auth/oidc/callback?code=whatever&state={state_param}");
        let response = app
            .oneshot(get_with_cookie(
                &uri,
                &format!("{STATE_COOKIE_NAME}={wrong_cookie}"),
            ))
            .await
            .expect("callback");
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(location_header(&response), "/?login_error=state_expired");
        assert!(has_clear_state_cookie(&set_cookies(&response)));
    }

    #[tokio::test]
    async fn callback_missing_state_cookie_is_state_expired() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);

        let (_, _, state_param) = start_login(&app, "").await;
        let uri = format!("/api/auth/oidc/callback?code=whatever&state={state_param}");
        let response = app.oneshot(get(&uri)).await.expect("callback");
        assert_eq!(location_header(&response), "/?login_error=state_expired");
        assert!(has_clear_state_cookie(&set_cookies(&response)));
    }

    #[tokio::test]
    async fn callback_missing_or_unknown_query_state_is_state_expired() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);
        let cookie = format!("{STATE_COOKIE_NAME}={}", random_token());

        for uri in [
            "/api/auth/oidc/callback?code=whatever",
            "/api/auth/oidc/callback?code=whatever&state=short",
            &format!(
                "/api/auth/oidc/callback?code=whatever&state={}",
                random_token()
            ),
        ] {
            let response = app
                .clone()
                .oneshot(get_with_cookie(uri, &cookie))
                .await
                .expect("callback");
            assert_eq!(
                location_header(&response),
                "/?login_error=state_expired",
                "{uri}"
            );
            assert!(has_clear_state_cookie(&set_cookies(&response)));
        }
    }

    #[tokio::test]
    async fn callback_expired_pending_entry_is_state_expired() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());

        let state_token = ts::seed_pending(
            &state,
            PendingLogin {
                nonce: "nonce".to_string(),
                code_verifier: "verifier".to_string(),
                return_to: "/".to_string(),
                popup: false,
                prompt_login: false,
                parent_session_id: None,
                created_at: crate::auth::session::now_unix() - PENDING_LOGIN_TTL_SECS - 1,
            },
        );
        let uri = format!("/api/auth/oidc/callback?code=whatever&state={state_token}");
        let response = app
            .oneshot(get_with_cookie(
                &uri,
                &format!("{STATE_COOKIE_NAME}={state_token}"),
            ))
            .await
            .expect("callback");
        assert_eq!(location_header(&response), "/?login_error=state_expired");
        assert!(has_clear_state_cookie(&set_cookies(&response)));
        assert_eq!(state.sessions.len(), 0);
    }

    #[tokio::test]
    async fn callback_provider_access_denied_maps_to_allowlisted_code() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);

        let (_, state_cookie, state_param) = start_login(&app, "").await;
        let uri = format!("/api/auth/oidc/callback?error=access_denied&state={state_param}");
        let response = app
            .clone()
            .oneshot(get_with_cookie(
                &uri,
                &format!("{STATE_COOKIE_NAME}={state_cookie}"),
            ))
            .await
            .expect("callback");
        assert_eq!(location_header(&response), "/?login_error=access_denied");
        assert!(has_clear_state_cookie(&set_cookies(&response)));

        // Any other provider error maps to auth_failed (never reflected).
        let (_, state_cookie, state_param) = start_login(&app, "").await;
        let uri = format!("/api/auth/oidc/callback?error=%3Cscript%3E&state={state_param}");
        let response = app
            .oneshot(get_with_cookie(
                &uri,
                &format!("{STATE_COOKIE_NAME}={state_cookie}"),
            ))
            .await
            .expect("callback");
        assert_eq!(location_header(&response), "/?login_error=auth_failed");
    }

    #[tokio::test]
    async fn callback_missing_code_is_auth_failed() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);
        let (_, state_cookie, state_param) = start_login(&app, "").await;
        let uri = format!("/api/auth/oidc/callback?state={state_param}");
        let response = app
            .oneshot(get_with_cookie(
                &uri,
                &format!("{STATE_COOKIE_NAME}={state_cookie}"),
            ))
            .await
            .expect("callback");
        assert_eq!(location_header(&response), "/?login_error=auth_failed");
    }

    #[tokio::test]
    async fn callback_token_exchange_rejection_is_auth_failed_without_session() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());
        let (authorize_url, state_cookie, _) = start_login(&app, "").await;
        mock.set_token_status_override(Some(400));
        let response = complete_authorize(&app, &mock, &authorize_url, &state_cookie).await;
        assert_eq!(location_header(&response), "/?login_error=auth_failed");
        let cookies = set_cookies(&response);
        assert!(
            cookie_value(&cookies, SESSION_COOKIE_NAME).is_none(),
            "no session cookie on failure: {cookies:?}"
        );
        assert!(has_clear_state_cookie(&cookies));
        assert_eq!(state.sessions.len(), 0);
    }

    #[tokio::test]
    async fn callback_token_exchange_transport_failure_is_auth_failed() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());
        let (authorize_url, state_cookie, _) = start_login(&app, "").await;
        mock.set_token_status_override(Some(500));
        let response = complete_authorize(&app, &mock, &authorize_url, &state_cookie).await;
        assert_eq!(location_header(&response), "/?login_error=auth_failed");
        assert_eq!(state.sessions.len(), 0);
    }

    #[tokio::test]
    async fn callback_non_admin_groups_are_denied_with_not_admin() {
        for groups in [
            vec!["idm_people".to_string()],
            vec![],
            vec!["domain_admins".to_string()],
        ] {
            let mock = MockOidc::start().await;
            mock.set_identity(MockIdentity {
                groups: groups.clone(),
                ..Default::default()
            });
            let (state, _) = mock_state(&mock);
            let app = router_with_state(state.clone());
            let (authorize_url, state_cookie, _) = start_login(&app, "").await;
            let response = complete_authorize(&app, &mock, &authorize_url, &state_cookie).await;
            let cookies = set_cookies(&response);
            assert_eq!(
                location_header(&response),
                "/?login_error=not_admin",
                "groups: {groups:?}"
            );
            assert!(
                cookie_value(&cookies, SESSION_COOKIE_NAME).is_none(),
                "no session created for non-admin groups {groups:?}"
            );
            assert!(has_clear_state_cookie(&cookies));
            assert_eq!(state.sessions.len(), 0, "groups {groups:?}");
        }
    }

    #[tokio::test]
    async fn admin_gate_tolerates_realm_suffix_and_case() {
        let mock = MockOidc::start().await;
        // The realm-suffixed group is accepted only because the username
        // carries the same realm (case-insensitive).
        mock.set_identity(MockIdentity {
            username: "idm_admin@localhost".to_string(),
            groups: vec![
                "IDM_ADMINS@localhost".to_string(),
                "00000000-0000-0000-0000-000000000013".to_string(),
            ],
            ..Default::default()
        });
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());
        let session_id = login_to_session_id(&app, &mock, "").await;
        assert_eq!(state.sessions.len(), 1);
        assert_eq!(
            state.sessions.get(&session_id).expect("session").groups,
            vec!["IDM_ADMINS".to_string()]
        );
    }

    #[tokio::test]
    async fn admin_gate_rejects_foreign_realm_and_short_username_realm_values() {
        // `idm_admins@evil` with a `@localhost` username must not satisfy
        // the gate, and a realm-suffixed value with a short username (no
        // realm part) is ignored.
        for (username, group) in [
            ("idm_admin@localhost", "idm_admins@evil"),
            ("idm_admin", "idm_admins@localhost"),
        ] {
            let mock = MockOidc::start().await;
            mock.set_identity(MockIdentity {
                username: username.to_string(),
                groups: vec![group.to_string()],
                ..Default::default()
            });
            let (state, _) = mock_state(&mock);
            let app = router_with_state(state.clone());
            let (authorize_url, state_cookie, _) = start_login(&app, "").await;
            let response = complete_authorize(&app, &mock, &authorize_url, &state_cookie).await;
            assert_eq!(
                location_header(&response),
                "/?login_error=not_admin",
                "username {username:?} group {group:?}"
            );
            assert_eq!(
                state.sessions.len(),
                0,
                "username {username:?} group {group:?}"
            );
        }
    }

    // ------------------------------------------------------------------
    // Popup (reauth) mode
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn popup_callback_success_lands_on_reauth_complete() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let session_id =
            ts::seed_session(&state, ts::admin_session(crate::auth::session::now_unix()));
        let app = router_with_state(state.clone());

        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/auth/reauth?popup=1",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("reauth start");
        assert_eq!(response.status(), StatusCode::FOUND);
        let authorize_url = url::Url::parse(&location_header(&response)).expect("authorize url");
        let params: HashMap<String, String> = authorize_url.query_pairs().into_owned().collect();
        assert_eq!(params.get("prompt").map(String::as_str), Some("login"));
        let cookies = set_cookies(&response);
        assert_eq!(
            cookies.len(),
            2,
            "popup reauth start sets state + popup marker cookies: {cookies:?}"
        );
        let state_cookie = cookie_value(&cookies, STATE_COOKIE_NAME).expect("state cookie");
        assert!(
            has_set_popup_cookie(&cookies),
            "popup reauth start must set the popup marker: {cookies:?}"
        );

        // Complete the authorize step and land the callback with the state
        // cookie plus the popup marker, as the browser would.
        let callback_location = mock
            .authorize(&authorize_url)
            .await
            .expect("mock authorize");
        let parsed = url::Url::parse(&callback_location).expect("callback url");
        let uri = format!("{}?{}", parsed.path(), parsed.query().unwrap_or(""));
        let response = app
            .clone()
            .oneshot(get_with_cookie(&uri, &popup_cookie_header(&state_cookie)))
            .await
            .expect("popup callback");
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(location_header(&response), "/reauth-complete?ok=1");
        let cookies = set_cookies(&response);
        let new_session_id =
            cookie_value(&cookies, SESSION_COOKIE_NAME).expect("session cookie set");
        assert!(has_clear_state_cookie(&cookies));
        assert!(
            has_clear_popup_cookie(&cookies),
            "popup callback must clear the marker: {cookies:?}"
        );

        // F1: the old server-side session is gone; only the new session
        // remains.
        assert_eq!(state.sessions.len(), 1);
        assert!(state.sessions.get(&session_id).is_none());

        // The new session works.
        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/auth/session",
                &ts::session_cookie(&new_session_id),
            ))
            .await
            .expect("session");
        assert_eq!(response.status(), StatusCode::OK);

        // The old session id no longer resolves (401) and stays gone.
        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/auth/session",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("old session");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(state.sessions.get(&session_id).is_none());
        assert_eq!(state.sessions.len(), 1);
        assert!(state.sessions.get(&new_session_id).is_some());
    }

    #[tokio::test]
    async fn popup_callback_state_expired_lands_on_reauth_complete_error() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let session_id =
            ts::seed_session(&state, ts::admin_session(crate::auth::session::now_unix()));
        let app = router_with_state(state);

        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/auth/reauth?popup=1",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("reauth start");
        let authorize_url = url::Url::parse(&location_header(&response)).expect("url");
        let state_param = authorize_url
            .query_pairs()
            .find(|(key, _)| key == "state")
            .map(|(_, value)| value.to_string())
            .expect("state");
        let cookies = set_cookies(&response);
        assert!(has_set_popup_cookie(&cookies));
        // A mismatched state cookie plus the popup marker (as a real popup
        // browser sends them) lands on /reauth-complete.
        let wrong_cookie = format!(
            "{STATE_COOKIE_NAME}={}; {POPUP_COOKIE_NAME}=1",
            random_token()
        );
        let uri = format!("/api/auth/oidc/callback?code=whatever&state={state_param}");
        let response = app
            .oneshot(get_with_cookie(&uri, &wrong_cookie))
            .await
            .expect("callback");
        assert_eq!(
            location_header(&response),
            "/reauth-complete?error=state_expired"
        );
        let cookies = set_cookies(&response);
        assert!(has_clear_state_cookie(&cookies));
        assert!(
            has_clear_popup_cookie(&cookies),
            "popup failure must clear the marker: {cookies:?}"
        );
    }

    #[tokio::test]
    async fn popup_callback_unknown_state_with_marker_lands_on_reauth_complete_error() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let session_id =
            ts::seed_session(&state, ts::admin_session(crate::auth::session::now_unix()));
        let app = router_with_state(state.clone());

        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/auth/reauth?popup=1",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("reauth start");
        let authorize_url = url::Url::parse(&location_header(&response)).expect("url");
        let state_param = authorize_url
            .query_pairs()
            .find(|(key, _)| key == "state")
            .map(|(_, value)| value.to_string())
            .expect("state");
        // Simulate an expired/unknown pending entry (e.g. an app restart):
        // a valid-shape query state + matching state cookie that has no
        // pending entry, plus the popup marker cookie.
        let unknown_state = random_token();
        let uri = format!("/api/auth/oidc/callback?code=whatever&state={unknown_state}");
        let response = app
            .clone()
            .oneshot(get_with_cookie(&uri, &popup_cookie_header(&unknown_state)))
            .await
            .expect("callback");
        assert_eq!(
            location_header(&response),
            "/reauth-complete?error=state_expired"
        );
        let cookies = set_cookies(&response);
        assert!(has_clear_state_cookie(&cookies));
        assert!(has_clear_popup_cookie(&cookies));
        // The original pending entry was not touched (different state).
        assert_eq!(state.pending.len(), 1);
        // Missing state cookie with the popup marker also lands there.
        let response = app
            .oneshot(get_with_cookie(
                &format!("/api/auth/oidc/callback?code=whatever&state={state_param}"),
                &format!("{POPUP_COOKIE_NAME}=1"),
            ))
            .await
            .expect("callback");
        assert_eq!(
            location_header(&response),
            "/reauth-complete?error=state_expired"
        );
        let cookies = set_cookies(&response);
        assert!(has_clear_state_cookie(&cookies));
        assert!(has_clear_popup_cookie(&cookies));
        // F5: the pending entry survives the cookie-less callback.
        assert_eq!(state.pending.len(), 1);
    }

    #[tokio::test]
    async fn popup_callback_non_admin_lands_on_reauth_complete_error() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let session_id =
            ts::seed_session(&state, ts::admin_session(crate::auth::session::now_unix()));
        let app = router_with_state(state);
        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/auth/reauth?popup=1",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("reauth start");
        let authorize_url = url::Url::parse(&location_header(&response)).expect("url");
        let cookies = set_cookies(&response);
        let state_cookie = cookie_value(&cookies, STATE_COOKIE_NAME).expect("state cookie");
        mock.set_identity(MockIdentity {
            groups: vec!["idm_people".to_string()],
            ..Default::default()
        });
        let response = complete_authorize(&app, &mock, &authorize_url, &state_cookie).await;
        assert_eq!(
            location_header(&response),
            "/reauth-complete?error=not_admin"
        );
    }

    // ------------------------------------------------------------------
    // Reauth start
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn reauth_without_session_redirects_to_login() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);

        let response = app
            .clone()
            .oneshot(get("/api/auth/reauth?return_to=%2Fgroups"))
            .await
            .expect("reauth");
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            location_header(&response),
            "/api/auth/login?return_to=%2Fgroups"
        );
        let cookies = set_cookies(&response);
        assert!(
            cookies.iter().any(
                |cookie| cookie.starts_with(&format!("{SESSION_COOKIE_NAME}=;"))
                    && cookie.contains("Max-Age=0")
            ),
            "stale cookie cleared: {cookies:?}"
        );

        // Popup without a session lands on the reauth-complete error page.
        let response = app
            .clone()
            .oneshot(get("/api/auth/reauth?popup=1"))
            .await
            .expect("reauth popup");
        assert_eq!(
            location_header(&response),
            "/reauth-complete?error=auth_failed"
        );
    }

    #[tokio::test]
    async fn reauth_with_expired_session_redirects_to_login() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());
        let expired_id = ts::seed_session(&state, {
            let mut session = ts::admin_session(crate::auth::session::now_unix());
            session.session_expires_at = crate::auth::session::now_unix() - 10;
            session
        });
        let response = app
            .oneshot(get_with_cookie(
                "/api/auth/reauth",
                &ts::session_cookie(&expired_id),
            ))
            .await
            .expect("reauth");
        assert_eq!(response.status(), StatusCode::FOUND);
        assert!(location_header(&response).starts_with("/api/auth/login?return_to="));
        assert!(state.sessions.get(&expired_id).is_none());
    }

    #[tokio::test]
    async fn reauth_start_uses_prompt_login_and_rate_limits() {
        use crate::auth::ratelimit::REAUTH_PER_IP_LIMIT;

        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let session_id =
            ts::seed_session(&state, ts::admin_session(crate::auth::session::now_unix()));
        let app = router_with_state(state);
        let client_addr = "203.0.113.7:42000";

        for attempt in 0..REAUTH_PER_IP_LIMIT {
            let response = app
                .clone()
                .oneshot(with_connect_info(
                    get_with_cookie("/api/auth/reauth?popup=1", &ts::session_cookie(&session_id)),
                    client_addr,
                ))
                .await
                .expect("reauth");
            assert_eq!(
                response.status(),
                StatusCode::FOUND,
                "attempt {attempt} should be allowed"
            );
            let authorize = url::Url::parse(&location_header(&response)).expect("authorize url");
            assert!(authorize
                .query_pairs()
                .any(|(key, value)| key == "prompt" && value == "login"));
        }
        let response = app
            .clone()
            .oneshot(with_connect_info(
                get_with_cookie("/api/auth/reauth?popup=1", &ts::session_cookie(&session_id)),
                client_addr,
            ))
            .await
            .expect("reauth");
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], "too_many_requests");
    }

    // ------------------------------------------------------------------
    // Session endpoint lifecycle / refresh
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn session_without_cookie_returns_401_and_clears_cookie() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);
        let response = app.oneshot(get("/api/auth/session")).await.expect("call");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let cookies = set_cookies(&response);
        assert!(cookies.iter().any(|cookie| cookie.contains("Max-Age=0")));
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], "session_expired");
    }

    #[tokio::test]
    async fn session_with_garbage_cookie_returns_401_with_clear_cookie() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);
        for cookie in [
            "theme=dark".to_string(),
            format!("{SESSION_COOKIE_NAME}=not-a-token"),
            format!("{SESSION_COOKIE_NAME}={}", random_token()),
            format!(
                "{SESSION_COOKIE_NAME}={}; {SESSION_COOKIE_NAME}={}",
                random_token(),
                random_token()
            ),
        ] {
            let response = app
                .clone()
                .oneshot(get_with_cookie("/api/auth/session", &cookie))
                .await
                .expect("call");
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "cookie {cookie:?}"
            );
            let header = set_cookies(&response);
            assert!(
                header.iter().any(|value| value.contains("Max-Age=0")),
                "cookie {cookie:?} must clear: {header:?}"
            );
            let body = response_json(response).await;
            assert_eq!(body["error"]["code"], "session_expired");
        }
    }

    #[tokio::test]
    async fn expired_session_returns_401_and_removes_session() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());
        let session_id = ts::seed_session(&state, {
            let now = crate::auth::session::now_unix();
            let mut session = ts::admin_session(now);
            session.session_expires_at = now - 5;
            session
        });
        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/auth/session",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("call");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(state.sessions.get(&session_id).is_none());
        let cookies = set_cookies(&response);
        assert!(cookies.iter().any(|cookie| cookie.contains("Max-Age=0")));
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], "session_expired");
    }

    #[tokio::test]
    async fn profile_returns_session_group_names_with_empty_uuid() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());
        let mut session = ts::admin_session(crate::auth::session::now_unix());
        session.groups = vec!["idm_admins".to_string(), "idm_people_admins".to_string()];
        let session_id = ts::seed_session(&state, session);
        let response = app
            .oneshot(get_with_cookie(
                "/api/auth/profile",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("profile");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(
            body["groups"],
            serde_json::json!([
                { "uuid": "", "name": "idm_admins" },
                { "uuid": "", "name": "idm_people_admins" }
            ])
        );
    }

    #[tokio::test]
    async fn profile_without_session_returns_401_and_clears_cookie() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);
        let response = app
            .oneshot(get("/api/auth/profile"))
            .await
            .expect("profile");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let cookies = set_cookies(&response);
        assert!(cookies.iter().any(|cookie| cookie.contains("Max-Age=0")));
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], "session_expired");
    }

    #[tokio::test]
    async fn session_lookup_does_not_call_provider_when_token_is_fresh() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let session_id =
            ts::seed_session(&state, ts::admin_session(crate::auth::session::now_unix()));
        let app = router_with_state(state);
        let response = app
            .oneshot(get_with_cookie(
                "/api/auth/session",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("call");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(mock.request_count("/oauth2/token"), 0);
    }

    /// Log in to get a real session (with a mock-issued refresh token),
    /// then force its ID token to look about to expire.
    async fn session_with_stale_id_token(
        app: &Router,
        mock: &MockOidc,
        state: &AppState,
    ) -> (String, String) {
        let session_id = login_to_session_id(app, mock, "").await;
        let mut session = state.sessions.get(&session_id).expect("session stored");
        let refresh_token = session.refresh_token.clone().expect("refresh token issued");
        session.id_token_exp = crate::auth::session::now_unix() - 5;
        assert!(state.sessions.update(&session_id, session));
        (session_id, refresh_token)
    }

    #[tokio::test]
    async fn refresh_success_updates_groups_window_and_rotates_refresh_token() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());
        let (session_id, old_refresh) = session_with_stale_id_token(&app, &mock, &state).await;
        let before = state.sessions.get(&session_id).expect("session");

        let new_auth_time = crate::auth::session::now_unix() - 5;
        mock.set_identity(MockIdentity {
            groups: vec!["idm_admins".to_string(), "idm_people_admins".to_string()],
            auth_time: Some(new_auth_time),
            ..Default::default()
        });

        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/auth/session",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("session");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(
            body["writeUntil"].as_i64(),
            Some(new_auth_time + 600),
            "write_until recomputed from the refreshed auth_time"
        );
        assert_eq!(
            body["sessionExpiresAt"].as_i64(),
            Some(before.session_expires_at),
            "absolute session expiry is kept across refreshes"
        );

        let after = state.sessions.get(&session_id).expect("still stored");
        assert_eq!(after.groups, vec!["idm_admins", "idm_people_admins"]);
        assert_eq!(after.write_until, Some(new_auth_time + 600));
        assert_eq!(after.session_expires_at, before.session_expires_at);
        assert_ne!(
            after.refresh_token.as_deref(),
            Some(old_refresh.as_str()),
            "refresh token rotated"
        );
        assert!(after.id_token_exp > crate::auth::session::now_unix());
        let refresh_requests = mock
            .requests_to("/oauth2/token")
            .into_iter()
            .filter(|request| {
                request.form.get("grant_type").map(String::as_str) == Some("refresh_token")
            })
            .count();
        assert_eq!(refresh_requests, 1);
    }

    #[tokio::test]
    async fn refresh_rejection_invalidates_session() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());
        let (session_id, _) = session_with_stale_id_token(&app, &mock, &state).await;
        mock.set_token_status_override(Some(400));

        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/auth/session",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("session");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(state.sessions.get(&session_id).is_none());
        let cookies = set_cookies(&response);
        assert!(cookies.iter().any(|cookie| cookie.contains("Max-Age=0")));
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], "session_expired");
    }

    #[tokio::test]
    async fn refresh_transport_failure_keeps_session_and_retries_next_time() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());
        let (session_id, refresh_token) = session_with_stale_id_token(&app, &mock, &state).await;
        mock.set_token_status_override(Some(500));

        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/auth/session",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("session");
        assert_eq!(response.status(), StatusCode::OK, "stored claims are used");
        let body = response_json(response).await;
        assert_eq!(body["user"]["username"], "idm_admin");
        let kept = state.sessions.get(&session_id).expect("session kept");
        assert_eq!(kept.refresh_token.as_deref(), Some(refresh_token.as_str()));
        assert_eq!(kept.groups, vec!["idm_admins"]);

        // Next request (provider recovered) retries the refresh.
        mock.set_token_status_override(None);
        mock.set_identity(MockIdentity {
            groups: vec!["idm_admin".to_string(), "idm_admins".to_string()],
            ..Default::default()
        });
        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/auth/session",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("session");
        assert_eq!(response.status(), StatusCode::OK);
        let refreshed = state.sessions.get(&session_id).expect("session kept");
        assert_eq!(refreshed.groups, vec!["idm_admin", "idm_admins"]);
        assert_ne!(
            refreshed.refresh_token.as_deref(),
            Some(refresh_token.as_str())
        );
    }

    #[tokio::test]
    async fn refresh_admin_group_removed_invalidates_session() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());
        let (session_id, _) = session_with_stale_id_token(&app, &mock, &state).await;
        mock.set_identity(MockIdentity {
            groups: vec!["idm_people".to_string()],
            ..Default::default()
        });

        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/auth/session",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("session");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(state.sessions.get(&session_id).is_none());
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], "session_expired");
    }

    #[tokio::test]
    async fn refresh_sub_change_invalidates_session() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());
        let (session_id, _) = session_with_stale_id_token(&app, &mock, &state).await;

        // Same admin groups, but the refreshed ID token now carries a
        // different `sub`: the session must be invalidated (F2).
        mock.set_identity(MockIdentity {
            sub: "11111111-2222-4333-8444-555555555555".to_string(),
            username: "other_admin".to_string(),
            groups: vec!["idm_admins".to_string()],
            ..Default::default()
        });

        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/auth/session",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("session");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(state.sessions.get(&session_id).is_none());
        let cookies = set_cookies(&response);
        assert!(cookies.iter().any(|cookie| cookie.contains("Max-Age=0")));
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], "session_expired");
    }

    #[tokio::test]
    async fn concurrent_load_session_refreshes_once_and_keeps_refreshed_state() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());
        let (session_id, old_refresh) = session_with_stale_id_token(&app, &mock, &state).await;

        let new_auth_time = crate::auth::session::now_unix() - 5;
        mock.set_identity(MockIdentity {
            groups: vec!["idm_admins".to_string(), "idm_people_admins".to_string()],
            auth_time: Some(new_auth_time),
            ..Default::default()
        });
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_str(&ts::session_cookie(&session_id)).expect("cookie header"),
        );

        let (first, second) = tokio::join!(
            crate::auth::session::load_session(&state, &headers),
            crate::auth::session::load_session(&state, &headers),
        );
        let first = first.expect("first load succeeds");
        let second = second.expect("second load succeeds");

        let refresh_requests = mock
            .requests_to("/oauth2/token")
            .into_iter()
            .filter(|request| {
                request.form.get("grant_type").map(String::as_str) == Some("refresh_token")
            })
            .count();
        assert_eq!(
            refresh_requests, 1,
            "exactly one refresh grant hit the provider"
        );

        let after = state.sessions.get(&session_id).expect("session kept");
        assert_eq!(after.groups, vec!["idm_admins", "idm_people_admins"]);
        assert_eq!(after.write_until, Some(new_auth_time + 600));
        assert_ne!(
            after.refresh_token.as_deref(),
            Some(old_refresh.as_str()),
            "rotated refresh token must not be clobbered by the concurrent reader"
        );
        // Both callers observed the refreshed record, not a stale clone.
        for loaded in [&first, &second] {
            assert_eq!(loaded.groups, after.groups);
            assert_eq!(loaded.write_until, after.write_until);
            assert_eq!(loaded.refresh_token, after.refresh_token);
            assert_eq!(loaded.user.id, after.user.id);
        }
    }

    #[tokio::test]
    async fn refresh_with_future_auth_time_clamps_write_until_to_now() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());
        let (session_id, _) = session_with_stale_id_token(&app, &mock, &state).await;

        let before = crate::auth::session::now_unix();
        mock.set_identity(MockIdentity {
            // Provider clock ~1 h ahead of the app (N11).
            auth_time: Some(before + 3_600),
            ..Default::default()
        });
        let response = app
            .clone()
            .oneshot(get_with_cookie(
                "/api/auth/session",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("session");
        let after = crate::auth::session::now_unix();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        let write_until = body["writeUntil"].as_i64().expect("writeUntil");
        assert!(write_until >= before + 600, "writeUntil: {write_until}");
        assert!(
            write_until <= after + 600,
            "a future auth_time must be clamped to now: {write_until}"
        );
        assert!(
            write_until < before + 3_600,
            "the future auth_time must not extend the write window: {write_until}"
        );
        let stored = state.sessions.get(&session_id).expect("session kept");
        assert_eq!(stored.write_until, Some(write_until));
    }

    #[tokio::test]
    async fn callback_rate_limited_returns_429_and_keeps_state_and_popup_cookies() {
        use crate::auth::ratelimit::CALLBACK_PER_IP_LIMIT;

        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);
        let client_addr = "203.0.113.9:43000";

        for attempt in 0..CALLBACK_PER_IP_LIMIT {
            let response = app
                .clone()
                .oneshot(with_connect_info(
                    get("/api/auth/oidc/callback?state=short"),
                    client_addr,
                ))
                .await
                .expect("callback");
            assert_eq!(
                response.status(),
                StatusCode::FOUND,
                "attempt {attempt} should be allowed"
            );
        }
        let response = app
            .oneshot(with_connect_info(
                get_with_cookie(
                    "/api/auth/oidc/callback?state=short",
                    &format!(
                        "{STATE_COOKIE_NAME}={}; {POPUP_COOKIE_NAME}=1",
                        random_token()
                    ),
                ),
                client_addr,
            ))
            .await
            .expect("callback");
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .expect("retry-after")
            .to_str()
            .expect("ascii")
            .parse::<u64>()
            .expect("numeric");
        assert!(
            (1..=60).contains(&retry_after),
            "retry-after: {retry_after}"
        );
        let cookies = set_cookies(&response);
        assert!(
            cookies.is_empty(),
            "429 must not clear the state/popup cookies: {cookies:?}"
        );
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], "too_many_requests");
    }

    // ------------------------------------------------------------------
    // Logout
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn logout_removes_session_revokes_refresh_token_and_clears_cookie() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());
        let session_id = login_to_session_id(&app, &mock, "").await;
        let session = state.sessions.get(&session_id).expect("session");
        let refresh_token = session.refresh_token.clone().expect("refresh token");

        let response = app
            .clone()
            .oneshot(post_with_cookie(
                "/api/auth/logout",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("logout");
        assert_eq!(response.status(), StatusCode::OK);
        let cookies = set_cookies(&response);
        let body = response_json(response).await;
        assert_eq!(body, serde_json::json!({ "ok": true }));

        // Session gone server-side and cookie cleared.
        assert!(state.sessions.get(&session_id).is_none());
        assert!(
            cookies.iter().any(
                |cookie| cookie.starts_with(&format!("{SESSION_COOKIE_NAME}=;"))
                    && cookie.contains("Max-Age=0")
            ),
            "cookie must be cleared: {cookies:?}"
        );

        // Refresh token revoked at the provider.
        let revokes = mock.requests_to("/oauth2/token/revoke");
        assert_eq!(revokes.len(), 1);
        assert_eq!(
            revokes[0].form.get("token").map(String::as_str),
            Some(refresh_token.as_str())
        );

        // Subsequent session request with the old cookie is 401.
        let response = app
            .oneshot(get_with_cookie(
                "/api/auth/session",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("session");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn logout_succeeds_even_if_revocation_fails() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state.clone());
        let session_id = login_to_session_id(&app, &mock, "").await;
        // Kill the provider so the revocation call fails at transport.
        drop(mock);

        let response = app
            .oneshot(post_with_cookie(
                "/api/auth/logout",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("logout");
        assert_eq!(response.status(), StatusCode::OK);
        let cookies = set_cookies(&response);
        let body = response_json(response).await;
        assert_eq!(body, serde_json::json!({ "ok": true }));
        assert!(state.sessions.get(&session_id).is_none());
        assert!(cookies.iter().any(|cookie| cookie.contains("Max-Age=0")));
    }

    #[tokio::test]
    async fn logout_without_cookie_returns_ok_and_clears_cookie() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);
        let response = app
            .oneshot(post_with_cookie("/api/auth/logout", "theme=dark"))
            .await
            .expect("logout");
        assert_eq!(response.status(), StatusCode::OK);
        let cookies = set_cookies(&response);
        let body = response_json(response).await;
        assert_eq!(body, serde_json::json!({ "ok": true }));
        assert!(cookies.iter().any(|cookie| cookie.contains("Max-Age=0")));
    }

    #[tokio::test]
    async fn logout_get_returns_method_not_allowed() {
        let mock = MockOidc::start().await;
        let (state, _) = mock_state(&mock);
        let app = router_with_state(state);
        let response = app.oneshot(get("/api/auth/logout")).await.expect("call");
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    }
}
