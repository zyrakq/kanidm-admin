// app/src/auth/profile.rs
//
// GET /api/auth/profile — the signed-in user plus their group names.
//
// Both come from the server-side session (the ID token `groups` claim,
// captured at login and re-checked/updated on every token refresh).
// The profile response keeps the frontend shape
// `{user, groups: [{uuid, name}]}`; the group `uuid` is always "" because
// the OIDC `groups_name` scope yields group names, not UUIDs, and the UI
// only uses names. No Kanidm roundtrip is needed per request.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;

use super::session::{clear_cookie_error_response, load_session, SessionUser};
use super::AppState;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/auth/profile", get(profile))
}

/// One group in the profile response.
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileGroup {
    /// Always empty: group names come from the ID token, not UUIDs.
    pub uuid: String,
    pub name: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileResponse {
    pub user: SessionUser,
    pub groups: Vec<ProfileGroup>,
}

/// GET /api/auth/profile — session required; 401 `session_expired`
/// clears the stale cookie (via `load_session` failure handling).
pub async fn profile(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let session = match load_session(&state, &headers).await {
        Ok(session) => session,
        Err(error) => return clear_cookie_error_response(error),
    };
    let groups = session
        .groups
        .iter()
        .map(|name| ProfileGroup {
            uuid: String::new(),
            name: name.clone(),
        })
        .collect();
    (
        StatusCode::OK,
        Json(ProfileResponse {
            user: session.user,
            groups,
        }),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Tests (mock OIDC provider + seeded sessions; no live Kanidm)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::oidc::test_support::MockOidc;
    use crate::auth::test_support as ts;
    use crate::proxy::forwarder::test_support::MockForwarder;
    use axum::body::{to_bytes, Body};
    use axum::http::{header, Request};
    use std::sync::Arc;
    use tower::ServiceExt;

    fn router_with_mock(mock: &MockOidc) -> (Router, AppState) {
        let state = ts::app_state_for_mock(mock, Arc::new(MockForwarder::default()));
        (routes().with_state(state.clone()), state)
    }

    fn get_with_cookie(uri: &str, cookie: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .expect("build request")
    }

    async fn json_body(response: Response) -> serde_json::Value {
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        serde_json::from_slice(&bytes).expect("parse json")
    }

    fn has_clear_cookie(response: &Response) -> bool {
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|cookie| cookie.contains("Max-Age=0"))
    }

    #[tokio::test]
    async fn profile_returns_user_and_group_names_from_session() {
        let mock = MockOidc::start().await;
        let (app, state) = router_with_mock(&mock);
        let mut session = ts::admin_session(crate::auth::session::now_unix());
        session.groups = vec!["idm_admins".to_string(), "idm_people_admins".to_string()];
        let session_id = ts::seed_session(&state, session);

        let response = app
            .oneshot(get_with_cookie(
                "/api/auth/profile",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("profile call");
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(body["user"]["id"], "0f8e1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b");
        assert_eq!(body["user"]["username"], "idm_admin");
        assert_eq!(body["user"]["displayName"], "Idm Admin");
        assert_eq!(
            body["groups"],
            serde_json::json!([
                { "uuid": "", "name": "idm_admins" },
                { "uuid": "", "name": "idm_people_admins" }
            ])
        );
    }

    #[tokio::test]
    async fn profile_without_cookie_returns_401_and_clear_cookie() {
        let mock = MockOidc::start().await;
        let (app, _) = router_with_mock(&mock);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/auth/profile")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("profile call");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(has_clear_cookie(&response));
        let body = json_body(response).await;
        assert_eq!(body["error"]["code"], "session_expired");
    }

    #[tokio::test]
    async fn profile_with_expired_session_returns_401_and_removes_session() {
        let mock = MockOidc::start().await;
        let (app, state) = router_with_mock(&mock);
        let mut session = ts::admin_session(crate::auth::session::now_unix());
        session.session_expires_at = crate::auth::session::now_unix() - 5;
        let session_id = ts::seed_session(&state, session);

        let response = app
            .oneshot(get_with_cookie(
                "/api/auth/profile",
                &ts::session_cookie(&session_id),
            ))
            .await
            .expect("profile call");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(has_clear_cookie(&response));
        assert!(state.sessions.get(&session_id).is_none());
        let body = json_body(response).await;
        assert_eq!(body["error"]["code"], "session_expired");
    }

    #[tokio::test]
    async fn profile_with_garbage_cookie_returns_401() {
        let mock = MockOidc::start().await;
        let (app, _) = router_with_mock(&mock);
        for cookie in [
            "theme=dark".to_string(),
            format!("{}=junk", crate::auth::cookie::SESSION_COOKIE_NAME),
            format!("{}=abc", crate::auth::cookie::SESSION_COOKIE_NAME),
        ] {
            let response = app
                .clone()
                .oneshot(get_with_cookie("/api/auth/profile", &cookie))
                .await
                .expect("profile call");
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "cookie {cookie:?}"
            );
            assert!(has_clear_cookie(&response));
        }
    }
}
