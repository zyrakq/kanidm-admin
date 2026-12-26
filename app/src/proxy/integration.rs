// app/src/proxy/integration.rs
//
// Docker-gated integration tests: the real auth + proxy router against a
// real, ephemeral Kanidm container (the same dev chain the dev testcontainer
// mode runs). Each test starts its own container, signs in through the real
// headless OIDC flow — `GET /api/auth/login` → Kanidm's authorization
// endpoint with the user's Kanidm session UAT → `GET /api/auth/oidc/callback`
// → session cookie — and exercises the proxy pipeline end-to-end with REAL
// TLS verification via the container's generated CA. Proxied `/v1` calls
// authenticate upstream with the provisioned service-account API token (the
// OAuth2 access token is not accepted by Kanidm's `/v1`).
//
// Ignored by default (needs Docker); run explicitly with
// `cargo test -p kanidm-admin proxy::integration -- --ignored --test-threads=1`.

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use axum::Router;
use serde_json::Value;
use tower::ServiceExt;
use url::Url;

use crate::auth;
use crate::proxy;
use crate::settings::kanidm::KanidmSettings;
use crate::settings::oidc::OidcSettings;
use crate::settings::testcontainer::TestcontainerSettings;
use crate::testcontainer::{
    start_containers, DevCredentials, TestcontainersHandle, ADMIN_USERNAME, IDM_ADMIN_USERNAME,
};

/// Minimal valid 1x1 PNG (70 bytes) for the image upload roundtrip.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0x64, 0x60, 0xf8, 0x5f,
    0x0f, 0x00, 0x02, 0x87, 0x01, 0x80, 0xeb, 0x47, 0xba, 0x92, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

/// The dev chain's OIDC state cookie name (set by `GET /api/auth/login`).
const STATE_COOKIE_NAME: &str = "__Host-kadmin_oidc_state";
/// The app's session cookie name.
const SESSION_COOKIE_NAME: &str = "__Host-kadmin_session";

/// A test fixture: the fresh container chain, the provisioned effective
/// settings, the router under test and a CA-pinned HTTP client for the
/// Kanidm authorization endpoint (real TLS, no redirect following).
struct TestEnv {
    router: Router,
    /// Keeps the containers and the temp CA file alive for the test.
    _handle: TestcontainersHandle,
    /// Recovered built-in dev credentials (fresh per container).
    credentials: DevCredentials,
    /// Effective `[kanidm]` settings, including the provisioned API token.
    kanidm: KanidmSettings,
    /// Effective `[oidc]` settings, including the provisioned client secret.
    oidc: OidcSettings,
    /// CA-pinned client for Kanidm's authorization endpoint.
    http: reqwest::Client,
}

/// Start a fresh Kanidm container, provision sign-in and build the full
/// router under test: the auth routes merged with the proxy catch-all, over
/// the production `AppState` built from the container's effective `[kanidm]`
/// and `[oidc]` settings (real TLS verification via the temp CA).
///
/// `write_window_secs` overrides the recent-authentication window so the
/// expiry test does not have to wait out the default.
async fn test_env(write_window_secs: u64) -> TestEnv {
    // Only the kanidm container is needed here — the mail chain
    // stays disabled (these tests do not exercise it).
    let mut settings = TestcontainerSettings::default();
    settings.kanidm.enabled = true;
    let oidc_base = OidcSettings {
        write_window_secs,
        ..OidcSettings::default()
    };

    let (kanidm, oidc, handle) = start_containers(&settings, &oidc_base)
        .await
        .expect("container should start and provision");

    let (credentials, ca_path) = match &handle {
        TestcontainersHandle::Containers { kanidm, .. } => (
            kanidm.credentials.clone(),
            kanidm
                .effective
                .ca_path
                .clone()
                .expect("the effective settings carry the temp CA path"),
        ),
        TestcontainersHandle::Disabled => panic!("container mode must return Containers"),
    };

    let state = auth::app_state_from_settings(&kanidm, &oidc)
        .expect("the provisioned effective settings must build the app state");
    let router = auth::handlers::routes()
        .merge(proxy::handler::routes())
        .with_state(state);
    let http = ca_pinned_client(&ca_path);

    TestEnv {
        router,
        _handle: handle,
        credentials,
        kanidm,
        oidc,
        http,
    }
}

/// CA-pinned HTTP client for direct calls to Kanidm's authorization
/// endpoint: real TLS verification against the container CA and NO redirect
/// following (the code arrives in the 303's `Location`).
fn ca_pinned_client(ca_path: &str) -> reqwest::Client {
    let pem = std::fs::read(ca_path).expect("temp CA file readable");
    let certificate = reqwest::Certificate::from_pem(&pem).expect("container CA parses");
    reqwest::Client::builder()
        .add_root_certificate(certificate)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build the CA-pinned authorize client")
}

/// Obtain a Kanidm session UAT for `username` through the real Kanidm API
/// (CA-pinned, real TLS) — the headless equivalent of a browser login at
/// Kanidm's login page. The built-in `idm_admin` and `admin` accounts are
/// not persons, so the simple password auth applies to them.
async fn kanidm_uat(kanidm: &KanidmSettings, username: &str, password: &str) -> String {
    let client = crate::auth::ops::client_builder_from_settings(kanidm)
        .expect("build the Kanidm client")
        .build()
        .expect("build the Kanidm client");
    client
        .auth_simple_password(username, password)
        .await
        .unwrap_or_else(|error| panic!("Kanidm password auth for {username} failed: {error:?}"));
    client
        .get_token()
        .await
        .expect("a successful Kanidm auth yields a session token")
}

/// Step 1 of the flow: call the app's `GET /api/auth/login` and return the
/// authorize URL it redirects to plus the state cookie value it set.
async fn start_login(router: &Router) -> (String, String) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/auth/login?return_to=%2F")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("login start");
    assert_eq!(
        response.status(),
        StatusCode::FOUND,
        "GET /api/auth/login must redirect to the Kanidm authorization endpoint"
    );
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .expect("authorize Location header")
        .to_string();
    let state_cookie = cookie_value(&response, STATE_COOKIE_NAME)
        .expect("the login start must set the OIDC state cookie");
    (location, state_cookie)
}

/// Step 2 of the flow: authorize the pending request at Kanidm's
/// authorization endpoint as `uat`'s user. Returns the raw response so the
/// refusal case can be asserted without following anything.
async fn kanidm_authorize(env: &TestEnv, authorize_url: &str, uat: &str) -> reqwest::Response {
    env.http
        .get(authorize_url)
        .header(header::AUTHORIZATION, format!("Bearer {uat}"))
        .send()
        .await
        .expect("Kanidm authorization endpoint reachable over real TLS")
}

/// Extract `code` and `state` from the authorization endpoint's redirect
/// `Location` (`<redirect_uri>?code=...&state=...`).
fn code_from_redirect(location: &str, expected_redirect_uri: &str) -> (String, String) {
    let url = Url::parse(location).unwrap_or_else(|error| panic!("Location is not a URL: {error}"));
    let base = format!(
        "{}://{}{}",
        url.scheme(),
        url.host_str().expect("redirect host"),
        url.port()
            .map(|port| format!(":{port}"))
            .unwrap_or_default()
    );
    let redirect = Url::parse(expected_redirect_uri).expect("effective redirect_uri is a URL");
    assert_eq!(url.path(), redirect.path(), "callback path in Location");
    assert_eq!(
        base,
        format!(
            "{}://{}{}",
            redirect.scheme(),
            redirect.host_str().expect("redirect host"),
            redirect
                .port()
                .map(|port| format!(":{port}"))
                .unwrap_or_default()
        ),
        "the code must be delivered to the configured redirect_uri"
    );
    let mut code = None;
    let mut state = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "code" => code = Some(value.into_owned()),
            "state" => state = Some(value.into_owned()),
            _ => {}
        }
    }
    (
        code.expect("authorization redirect carries a code"),
        state.expect("authorization redirect carries a state"),
    )
}

/// Step 3 of the flow: complete the login at the app's callback with the
/// code, the state and the state cookie; return the `name=value` session
/// cookie pair for subsequent requests.
async fn complete_login(router: &Router, code: &str, state: &str, state_cookie: &str) -> String {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("code", code)
        .append_pair("state", state)
        .finish();
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/auth/oidc/callback?{query}"))
                .header(
                    header::COOKIE,
                    format!("{STATE_COOKIE_NAME}={state_cookie}"),
                )
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("callback");
    assert_eq!(
        response.status(),
        StatusCode::FOUND,
        "the OIDC callback must redirect back to return_to on success"
    );
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        location, "/",
        "a successful login must land on the validated return_to"
    );
    cookie_pair(&response, SESSION_COOKIE_NAME)
        .expect("a successful callback must set the session cookie")
}

/// Full headless login for `username`/`password`: Kanidm UAT → app login →
/// Kanidm authorization → app callback. Returns the `name=value` session
/// cookie pair.
async fn login(env: &TestEnv, username: &str, password: &str) -> String {
    let uat = kanidm_uat(&env.kanidm, username, password).await;
    let (authorize_url, state_cookie) = start_login(&env.router).await;
    let response = kanidm_authorize(env, &authorize_url, &uat).await;
    let status = response.status();
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        status.is_redirection(),
        "the authorization endpoint must redirect with a code, got {status}: {location}"
    );
    let (code, state) = code_from_redirect(&location, &env.oidc.redirect_uri);
    assert_eq!(
        state, state_cookie,
        "the authorization round-trip must carry the app's state"
    );
    complete_login(&env.router, &code, &state, &state_cookie).await
}

/// The value of a `Set-Cookie` header (`name=value`) for `name`.
fn cookie_pair(response: &axum::response::Response, name: &str) -> Option<String> {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with(&format!("{name}=")))
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_string()
        })
}

/// The bare value of a `Set-Cookie` header for `name`.
fn cookie_value(response: &axum::response::Response, name: &str) -> Option<String> {
    cookie_pair(response, name)
        .and_then(|pair| pair.strip_prefix(&format!("{name}=")).map(str::to_string))
}

/// Issue a proxied/auth request with the session cookie attached.
fn request_with_cookie(method: &str, uri: &str, cookie: &str, body: Vec<u8>) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, cookie)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .expect("build request")
}

/// Call the router and return (status, content-type, set-cookie headers,
/// body bytes).
async fn call_full(
    router: &Router,
    request: Request<Body>,
) -> (StatusCode, Option<String>, Vec<String>, Vec<u8>) {
    let response = router.clone().oneshot(request).await.expect("router call");
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let cookies = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::to_string)
        .collect();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    (status, content_type, cookies, bytes.to_vec())
}

/// Call the router and return (status, content-type, body bytes).
async fn call(router: &Router, request: Request<Body>) -> (StatusCode, Option<String>, Vec<u8>) {
    let (status, content_type, _cookies, body) = call_full(router, request).await;
    (status, content_type, body)
}

/// Call and parse the body as JSON.
async fn call_json(router: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let (status, _, body) = call(router, request).await;
    let value = serde_json::from_slice(&body).unwrap_or_else(|error| {
        panic!(
            "response body is not JSON ({error}): {}",
            String::from_utf8_lossy(&body)
        )
    });
    (status, value)
}

// ---------------------------------------------------------------------------
// Test cases
// ---------------------------------------------------------------------------

/// idm_admin's profile groups come from the ID token's `groups` claim: a
/// member of `idm_admins` is transitively a member of the nested admin
/// groups, so the profile must carry the real admin group names.
#[tokio::test]
#[ignore = "requires a running Docker daemon"]
async fn profile_idm_admin_includes_people_admins() {
    let env = test_env(600).await;
    let cookie = login(
        &env,
        IDM_ADMIN_USERNAME,
        &env.credentials.idm_admin_password,
    )
    .await;

    let (status, body) = call_json(
        &env.router,
        request_with_cookie("GET", "/api/auth/profile", &cookie, Vec::new()),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let groups = body["groups"].as_array().expect("groups array");
    let names: Vec<&str> = groups
        .iter()
        .filter_map(|group| group["name"].as_str())
        .map(|name| name.split('@').next().expect("non-empty name"))
        .collect();
    for expected in [
        "idm_admins",
        "idm_people_admins",
        "idm_group_admins",
        "idm_service_account_admins",
        "idm_oauth2_admins",
        "idm_application_admins",
    ] {
        assert!(
            names.contains(&expected),
            "idm_admin groups must contain {expected}, got: {names:?}"
        );
    }
    // The session's identity is the Kanidm `preferred_username` claim, which
    // Kanidm realm-suffixes.
    assert_eq!(
        body["user"]["username"].as_str(),
        Some("idm_admin@localhost"),
        "the session user must come from the ID token"
    );
}

/// Non-admin refusal: `admin` is not a member of the configured
/// `[oidc] admin_groups` (`idm_admins`), so Kanidm itself stops the
/// authorization — it answers with its "Access Denied" HTML page and never
/// redirects a code back to the app. (Kanidm 1.11.2 observed behavior:
/// HTTP 200 with the error page at `/ui/oauth2`.) Nothing to exchange, so
/// the app never creates a session.
#[tokio::test]
#[ignore = "requires a running Docker daemon"]
async fn non_admin_is_refused_at_kanidm_authorization() {
    let env = test_env(600).await;
    let uat = kanidm_uat(&env.kanidm, ADMIN_USERNAME, &env.credentials.admin_password).await;
    let (authorize_url, state_cookie) = start_login(&env.router).await;

    let response = kanidm_authorize(&env, &authorize_url, &uat).await;
    let status = response.status();
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let body = response.text().await.expect("authorization response body");

    assert!(
        location.is_none(),
        "a non-admin must not receive a code redirect, got Location {location:?}"
    );
    println!(
        "observed Kanidm non-admin authorization answer: status {status}, body starts: {:.60}",
        body.trim_start()
    );
    assert!(
        matches!(status.as_u16(), 200 | 403),
        "Kanidm must refuse the non-admin authorization (200 Access Denied page or 403), got {status}"
    );
    assert!(
        body.contains("Access Denied") || body.contains("AccessDenied") || body.is_empty(),
        "expected Kanidm's Access Denied answer, got: {body:.400}"
    );

    // No code reached the app, so no session exists: the callback with the
    // state alone (no code) must not produce a session cookie either.
    let (callback_status, _, cookies, _) = call_full(
        &env.router,
        Request::builder()
            .method("GET")
            .uri(format!("/api/auth/oidc/callback?state={state_cookie}"))
            .header(
                header::COOKIE,
                format!("{STATE_COOKIE_NAME}={state_cookie}"),
            )
            .body(Body::empty())
            .expect("build request"),
    )
    .await;
    assert_eq!(callback_status, StatusCode::FOUND);
    assert!(
        !cookies
            .iter()
            .any(|cookie| cookie.starts_with(&format!("{SESSION_COOKIE_NAME}="))),
        "no session cookie without a code, got: {cookies:?}"
    );
}

/// Full person lifecycle through the proxy with the idm_admin OIDC session:
/// create, list, get, delete — the upstream calls authenticate with the
/// provisioned service-account API token.
#[tokio::test]
#[ignore = "requires a running Docker daemon"]
async fn proxy_person_crud_roundtrip() {
    let env = test_env(600).await;
    let cookie = login(
        &env,
        IDM_ADMIN_USERNAME,
        &env.credentials.idm_admin_password,
    )
    .await;

    // POST /v1/person
    let create_body = serde_json::json!({
        "attrs": {"name": ["itperson"], "displayname": ["IT Person"]}
    });
    let (status, _) = call_json(
        &env.router,
        request_with_cookie(
            "POST",
            "/api/kanidm/v1/person",
            &cookie,
            create_body.to_string().into_bytes(),
        ),
    )
    .await;
    assert!(status.is_success(), "person create failed: {status}");

    // GET /v1/person — list contains it.
    let (status, body) = call_json(
        &env.router,
        request_with_cookie("GET", "/api/kanidm/v1/person", &cookie, Vec::new()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let listed = body
        .as_array()
        .expect("person list is an array")
        .iter()
        .any(|entry| entry["attrs"]["name"][0] == "itperson");
    assert!(listed, "person list must contain itperson");

    // GET /v1/person/itperson
    let (status, _) = call_json(
        &env.router,
        request_with_cookie("GET", "/api/kanidm/v1/person/itperson", &cookie, Vec::new()),
    )
    .await;
    assert!(status.is_success(), "person get failed: {status}");

    // PATCH /v1/person/itperson — the displayname change is visible.
    let (status, _, _) = call(
        &env.router,
        request_with_cookie(
            "PATCH",
            "/api/kanidm/v1/person/itperson",
            &cookie,
            serde_json::json!({"attrs": {"displayname": ["IT Person Renamed"]}})
                .to_string()
                .into_bytes(),
        ),
    )
    .await;
    assert!(status.is_success(), "person patch failed: {status}");
    let (status, body) = call_json(
        &env.router,
        request_with_cookie("GET", "/api/kanidm/v1/person/itperson", &cookie, Vec::new()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["attrs"]["displayname"][0], "IT Person Renamed",
        "the patch must reach Kanidm"
    );

    // DELETE /v1/person/itperson
    let (status, _, _) = call(
        &env.router,
        request_with_cookie(
            "DELETE",
            "/api/kanidm/v1/person/itperson",
            &cookie,
            Vec::new(),
        ),
    )
    .await;
    assert!(status.is_success(), "person delete failed: {status}");

    // No recycle-bin step here: the upstream identity is the provisioned
    // service account, which is a member of `idm_admins` only. Kanidm's
    // recycle bin belongs to `idm_recycle_bin_admins` (nested under
    // `domain_admins`), and `idm_admin` cannot add members there — so
    // `GET /v1/recycle_bin` answers 200 with an empty list. The old
    // password-login test could reach it only because the proxy forwarded
    // the *user's* session token; with an API token the effective
    // privileges are the service account's.
}

/// OAuth2 client + image roundtrip through the proxy: create a basic
/// resource server with the exact attr keys the vendored
/// idm_oauth2_rs_basic_create sends, upload a tiny PNG via a
/// hand-built multipart body (part name "image", mirroring the
/// vendored idm_oauth2_rs_update_image), fetch it back through
/// /ui/images, then delete the client — all with the OIDC session.
#[tokio::test]
#[ignore = "requires a running Docker daemon"]
async fn proxy_oauth2_image_roundtrip() {
    let env = test_env(600).await;
    let cookie = login(
        &env,
        IDM_ADMIN_USERNAME,
        &env.credentials.idm_admin_password,
    )
    .await;

    // POST /v1/oauth2/_basic — attr keys copied from the vendored
    // idm_oauth2_rs_basic_create.
    let create_body = serde_json::json!({
        "attrs": {
            "name": ["test_rs"],
            "displayname": ["Test RS"],
            "oauth2_rs_origin_landing": ["https://test.example.com"],
            "oauth2_strict_redirect_uri": ["true"]
        }
    });
    let (status, _, _) = call(
        &env.router,
        request_with_cookie(
            "POST",
            "/api/kanidm/v1/oauth2/_basic",
            &cookie,
            create_body.to_string().into_bytes(),
        ),
    )
    .await;
    assert!(status.is_success(), "oauth2 basic create failed: {status}");

    // POST /v1/oauth2/test_rs/_image — hand-built multipart body,
    // part name "image" (vendored idm_oauth2_rs_update_image).
    let boundary = "kanidmadminintegrationboundary";
    let mut multipart = Vec::new();
    multipart.extend_from_slice(
        format!(
            "--{boundary}\r\n\
             content-disposition: form-data; name=\"image\"; filename=\"logo.png\"\r\n\
             content-type: image/png\r\n\
             \r\n"
        )
        .as_bytes(),
    );
    multipart.extend_from_slice(TINY_PNG);
    multipart.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let (status, _, _) = call(
        &env.router,
        Request::builder()
            .method("POST")
            .uri("/api/kanidm/v1/oauth2/test_rs/_image")
            .header(header::COOKIE, &cookie)
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(multipart))
            .expect("build request"),
    )
    .await;
    assert!(status.is_success(), "oauth2 image upload failed: {status}");

    // GET /ui/images/oauth2/test_rs through the proxy — 2xx with an
    // image/ content type. The API token is attached by the forwarder
    // regardless; this also proves the session cookie path works for
    // /ui/images.
    let (status, content_type, body) = call(
        &env.router,
        request_with_cookie(
            "GET",
            "/api/kanidm/ui/images/oauth2/test_rs",
            &cookie,
            Vec::new(),
        ),
    )
    .await;
    assert!(status.is_success(), "oauth2 image fetch failed: {status}");
    let content_type = content_type.unwrap_or_default();
    assert!(
        content_type.starts_with("image/"),
        "image content type expected, got: {content_type}"
    );
    assert_eq!(body, TINY_PNG, "image bytes must round-trip verbatim");

    // DELETE /v1/oauth2/test_rs
    let (status, _, _) = call(
        &env.router,
        request_with_cookie(
            "DELETE",
            "/api/kanidm/v1/oauth2/test_rs",
            &cookie,
            Vec::new(),
        ),
    )
    .await;
    assert!(status.is_success(), "oauth2 delete failed: {status}");
}

/// Access enforcement: the service account is an `idm_admins` member, so it
/// must not modify the builtin admin account; Kanidm denies the write with
/// 403 and the proxy preserves the status, normalizing the envelope code to
/// access_denied.
#[tokio::test]
#[ignore = "requires a running Docker daemon"]
async fn proxy_access_enforcement_maps_403() {
    let env = test_env(600).await;
    let cookie = login(
        &env,
        IDM_ADMIN_USERNAME,
        &env.credentials.idm_admin_password,
    )
    .await;

    // idm_admins can read the builtin admin account but must not modify
    // it (that right belongs to domain_admins/system admins only).
    let (status, body) = call_json(
        &env.router,
        request_with_cookie(
            "PUT",
            "/api/kanidm/v1/person/admin/_attr/displayname",
            &cookie,
            serde_json::json!(["x"]).to_string().into_bytes(),
        ),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body["error"]["code"], "access_denied",
        "envelope must normalize to access_denied, got: {body}"
    );
}

/// The recent-authentication window is enforced live: with
/// `write_window_secs = 1` a write after the window returns 403
/// `reauth_required` while a read stays allowed, and `GET /api/auth/reauth`
/// starts a step-up (authorize redirect carrying `prompt=login`).
///
/// The step-up is NOT completed here: the dev account's recovered
/// generated password yields a Kanidm session that is not PrivilegeCapable,
/// so Kanidm answers the `prompt=login` authorize request with its
/// "SessionMayNotReauth" page (production accounts with a user-set
/// password/TOTP/passkey complete it).
#[tokio::test]
#[ignore = "requires a running Docker daemon"]
async fn write_window_expires_and_reauth_starts_prompt_login() {
    let env = test_env(1).await;
    let cookie = login(
        &env,
        IDM_ADMIN_USERNAME,
        &env.credentials.idm_admin_password,
    )
    .await;

    // Inside the window: a read works.
    let (status, _) = call_json(
        &env.router,
        request_with_cookie("GET", "/api/kanidm/v1/person", &cookie, Vec::new()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a read must be allowed while the session is valid"
    );

    // Let the 1 s write window lapse.
    tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;

    // A write is now refused with 403 reauth_required, BEFORE any upstream
    // call.
    let (status, body) = call_json(
        &env.router,
        request_with_cookie(
            "POST",
            "/api/kanidm/v1/group",
            &cookie,
            serde_json::json!({"attrs": {"name": ["itgroup"]}})
                .to_string()
                .into_bytes(),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a write past the window must be refused"
    );
    assert_eq!(
        body["error"]["code"], "reauth_required",
        "the refusal must be reauth_required, got: {body}"
    );

    // Meanwhile a read stays allowed.
    let (status, _, _) = call(
        &env.router,
        request_with_cookie("GET", "/api/kanidm/v1/person", &cookie, Vec::new()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "reads are not gated by the write window"
    );

    // Step-up start: 302 to the Kanidm authorization endpoint with
    // prompt=login plus a fresh state cookie.
    let response = env
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/auth/reauth?return_to=%2F")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("reauth start");
    assert_eq!(
        response.status(),
        StatusCode::FOUND,
        "reauth must redirect to the Kanidm authorization endpoint"
    );
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .expect("authorize Location header")
        .to_string();
    let authorize = Url::parse(&location).expect("reauth Location is a URL");
    let prompt: Vec<String> = authorize
        .query_pairs()
        .filter(|(key, _)| key == "prompt")
        .map(|(_, value)| value.into_owned())
        .collect();
    assert_eq!(
        prompt,
        vec!["login".to_string()],
        "step-up must ask Kanidm for prompt=login, got: {location}"
    );
    assert!(
        authorize.as_str().contains("response_type=code"),
        "the step-up must still be an authorization code request: {location}"
    );
}

/// Logout: `POST /api/auth/logout` removes the session server-side and
/// clears the cookie, so the session endpoint and the proxy both refuse the
/// old cookie afterwards.
#[tokio::test]
#[ignore = "requires a running Docker daemon"]
async fn logout_invalidates_session_and_cookie() {
    let env = test_env(600).await;
    let cookie = login(
        &env,
        IDM_ADMIN_USERNAME,
        &env.credentials.idm_admin_password,
    )
    .await;

    // The session works before logout.
    let (status, _) = call_json(
        &env.router,
        request_with_cookie("GET", "/api/kanidm/v1/group", &cookie, Vec::new()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the session must work before logout"
    );

    let (status, _, cookies, body) = call_full(
        &env.router,
        request_with_cookie("POST", "/api/auth/logout", &cookie, Vec::new()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "logout must succeed");
    let body: Value = serde_json::from_slice(&body).expect("logout JSON body");
    assert_eq!(body["ok"], true, "logout body must be {{\"ok\":true}}");
    assert!(
        cookies
            .iter()
            .any(|cookie| cookie.starts_with(&format!("{SESSION_COOKIE_NAME}=;"))),
        "logout must clear the session cookie, got: {cookies:?}"
    );

    // The session endpoint now reports no session.
    let (status, _, _) = call(
        &env.router,
        request_with_cookie("GET", "/api/auth/session", &cookie, Vec::new()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "the session endpoint must be 401 after logout"
    );

    // And the old cookie no longer works on the proxy.
    let (status, body) = call_json(
        &env.router,
        request_with_cookie("GET", "/api/kanidm/v1/group", &cookie, Vec::new()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "the old session cookie must not work on the proxy, got: {body}"
    );
}
