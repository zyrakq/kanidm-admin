// app/src/auth/oidc/test_support.rs
//
// In-process mock Kanidm OIDC provider for tests: a loopback axum
// server that serves a discovery document, a JWKS (from a generated
// `JwsEs256Signer`), a real `GET /oauth2/authorise` (issues a code and
// 302s back to the configured redirect_uri), `POST /oauth2/token`
// (authorization_code + refresh_token grants, HTTP Basic client auth,
// PKCE S256 verifier check) and `POST /oauth2/token/revoke`.
//
// Everything is configurable at start (`MockConfig`) or through handle
// methods after start, and every request is recorded so tests can assert
// what the provider saw.
//
// Usable from any `#[cfg(test)]` module in the crate:
//
// ```ignore
// use crate::auth::oidc::test_support::{MockConfig, MockIdentity, MockOidc, NonceMode};
//
// let mock = MockOidc::start().await;                 // or start_with(MockConfig { .. })
// let provider = mock.provider();                     // OidcProvider against this mock
// let pkce = crate::auth::oidc::generate_pkce();
// let authorize_url = provider.authorization_url("state", "nonce", &pkce.challenge, false).await?;
// let location = mock.authorize(&authorize_url).await?;  // 302 Location: redirect_uri?code=..&state=..
// // ... hand the code+state to the app callback, or call
// let login = provider.exchange_code(&code, &pkce.verifier, "nonce").await?;
//
// mock.set_identity(MockIdentity { groups: vec!["idm_people".into()], ..Default::default() });
// mock.rotate_key();                                  // new signing key, JWKS serves only the new key
// mock.requests_to("/oauth2/token");                  // recorded requests
// ```
//
// `MockConfig` fields cover: client id/secret, redirect_uri, the
// identity claims (sub/username/display_name/email/groups/auth_time),
// nonce behaviour (`NonceMode`), refresh-token rotation, ID token TTL /
// iat offset, issuer/audience/azp overrides, injected token-endpoint
// status or raw body, revocation endpoint presence, and an optional
// `nonce` claim on refreshed ID tokens.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use compact_jwt::jws::JwsBuilder;
use compact_jwt::traits::JwsSigner;
use compact_jwt::{Jwk, JwsEs256Signer};
use serde_json::{json, Value};
use tokio::task::JoinHandle;
use url::Url;

use super::{now_unix, pkce_challenge, random_token, OidcProvider};
use crate::settings::oidc::OidcSettings;
use crate::settings::secret::SecretString;

/// How the mock treats the `nonce` claim in ID tokens issued by a code
/// exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NonceMode {
    /// Echo the nonce from the authorization request (correct behaviour).
    #[default]
    Echo,
    /// Omit the `nonce` claim entirely.
    Omit,
    /// Emit a nonce that differs from the one sent.
    Wrong,
}

/// Identity claims the mock puts into issued ID tokens. The *current*
/// identity is used for both code exchanges and refreshes, so a test can
/// change it between calls (e.g. to drop the admin group before a
/// refresh).
#[derive(Clone, Debug)]
pub struct MockIdentity {
    pub sub: String,
    pub username: String,
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub groups: Vec<String>,
    pub auth_time: Option<i64>,
}

impl Default for MockIdentity {
    fn default() -> Self {
        Self {
            sub: "0f8e1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b".to_string(),
            username: "idm_admin".to_string(),
            display_name: Some("Idm Admin".to_string()),
            email: None,
            groups: vec!["idm_admins".to_string()],
            auth_time: Some(now_unix()),
        }
    }
}

/// Mock provider configuration. `Default` is a working provider that
/// accepts the app's default dev redirect URI.
#[derive(Clone, Debug)]
pub struct MockConfig {
    /// OAuth2 client id the mock serves discovery/JWKS under and the
    /// token endpoint expects.
    pub client_id: String,
    /// OAuth2 client secret the token/revocation endpoints require.
    pub client_secret: String,
    /// Redirect URI the authorize endpoint requires and redirects to.
    pub redirect_uri: String,
    /// Identity claims for issued ID tokens.
    pub identity: MockIdentity,
    /// `nonce` behaviour for code exchanges.
    pub nonce_mode: NonceMode,
    /// Rotate the refresh token on every refresh grant.
    pub refresh_rotation: bool,
    /// Lifetime of the issued ID token in seconds relative to now.
    /// Negative values make an already-expired token.
    pub id_token_ttl_secs: i64,
    /// Offset applied to the ID token `iat` claim (to test the future
    /// `iat` leeway).
    pub id_token_iat_offset_secs: i64,
    /// Overrides the `issuer` the discovery document advertises.
    pub discovery_issuer_override: Option<String>,
    /// Overrides the ID token `iss` claim.
    pub id_token_issuer_override: Option<String>,
    /// Overrides the ID token `aud` claim.
    pub audience_override: Option<String>,
    /// Overrides the ID token `azp` claim.
    pub azp_override: Option<String>,
    /// When set, the token endpoint answers with this HTTP status and an
    /// `invalid_grant` error body.
    pub token_status_override: Option<u16>,
    /// When set, the token endpoint answers 200 with this raw body.
    pub token_body_override: Option<String>,
    /// Whether the discovery document advertises `revocation_endpoint`.
    pub include_revocation_endpoint: bool,
    /// When set, refreshed ID tokens carry this `nonce` claim (the app
    /// must ignore `nonce` on refresh).
    pub refresh_nonce_override: Option<String>,
}

impl Default for MockConfig {
    fn default() -> Self {
        Self {
            client_id: "kanidm-admin".to_string(),
            client_secret: "mock-client-secret".to_string(),
            redirect_uri: "http://localhost:4000/api/auth/oidc/callback".to_string(),
            identity: MockIdentity::default(),
            nonce_mode: NonceMode::Echo,
            refresh_rotation: true,
            id_token_ttl_secs: 900,
            id_token_iat_offset_secs: 0,
            discovery_issuer_override: None,
            id_token_issuer_override: None,
            audience_override: None,
            azp_override: None,
            token_status_override: None,
            token_body_override: None,
            include_revocation_endpoint: true,
            refresh_nonce_override: None,
        }
    }
}

impl MockConfig {
    /// Valid `[oidc]` settings matching this mock (client id/secret,
    /// redirect_uri, defaults for the rest) — pass to
    /// `OidcProvider::with_parts` / an app state in handler tests.
    pub fn oidc_settings(&self) -> OidcSettings {
        OidcSettings {
            client_id: self.client_id.clone(),
            client_secret: SecretString::from(self.client_secret.clone()),
            redirect_uri: self.redirect_uri.clone(),
            ..Default::default()
        }
    }
}

/// One request the mock received.
#[derive(Clone, Debug, Default)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub form: HashMap<String, String>,
    /// For token/revoke requests: whether the HTTP Basic client
    /// credentials matched the configured client id/secret (`None` when
    /// no parseable Basic header was present).
    pub basic_auth_ok: Option<bool>,
}

struct PendingCode {
    nonce: String,
    challenge: String,
    redirect_uri: String,
}

struct MockInner {
    config: MockConfig,
    base_url: String,
    signer: JwsEs256Signer,
    served_keys: Vec<Jwk>,
    pending_codes: HashMap<String, PendingCode>,
    refresh_tokens: Vec<String>,
    requests: Vec<RecordedRequest>,
}

/// Handle to the running mock provider. The server task is aborted on
/// drop.
pub struct MockOidc {
    base_url: String,
    state: Arc<Mutex<MockInner>>,
    handle: JoinHandle<()>,
}

impl Drop for MockOidc {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockOidc {
    /// Start a mock with the default working configuration.
    pub async fn start() -> Self {
        Self::start_with(MockConfig::default()).await
    }

    /// Start a mock on an ephemeral loopback port with custom settings.
    pub async fn start_with(config: MockConfig) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock OIDC listener");
        let address = listener.local_addr().expect("mock OIDC address");
        let base_url = format!("http://{address}");
        let signer = JwsEs256Signer::generate_es256().expect("generate mock ES256 signer");
        let served_keys = vec![signer.public_key_as_jwk().expect("mock public jwk")];
        let client_id = config.client_id.clone();
        let state = Arc::new(Mutex::new(MockInner {
            config,
            base_url: base_url.clone(),
            signer,
            served_keys,
            pending_codes: HashMap::new(),
            refresh_tokens: Vec::new(),
            requests: Vec::new(),
        }));

        let router = Router::new()
            .route(
                &format!("/oauth2/openid/{client_id}/.well-known/openid-configuration"),
                get(handle_discovery),
            )
            .route(
                &format!("/oauth2/openid/{client_id}/public_key.jwk"),
                get(handle_jwks),
            )
            .route("/oauth2/authorise", get(handle_authorize))
            .route("/oauth2/token", post(handle_token))
            .route("/oauth2/token/revoke", post(handle_revoke))
            .with_state(state.clone());
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        Self {
            base_url,
            state,
            handle,
        }
    }

    /// Loopback base URL of the mock, e.g. `http://127.0.0.1:41234`.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Valid `[oidc]` settings pointing at this mock.
    pub fn oidc_settings(&self) -> OidcSettings {
        self.lock().config.oidc_settings()
    }

    /// `OidcProvider` configured against this mock with the mock's own
    /// `[oidc]` settings.
    pub fn provider(&self) -> OidcProvider {
        self.provider_with_settings(&self.oidc_settings())
    }

    /// `OidcProvider` configured against this mock with custom (but
    /// valid) `[oidc]` settings.
    pub fn provider_with_settings(&self, oidc: &OidcSettings) -> OidcProvider {
        OidcProvider::with_parts(&self.base_url, oidc, mock_http_client())
            .expect("provider against the mock must build")
    }

    /// Perform the authorize request (GET) without following redirects
    /// and return the `Location` header of the 302.
    pub async fn authorize(&self, authorize_url: &Url) -> Result<String, String> {
        let response = mock_http_client()
            .get(authorize_url.clone())
            .send()
            .await
            .map_err(|error| format!("mock authorize request failed: {error}"))?;
        let status = response.status();
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let body = response.text().await.unwrap_or_default();
        match (status.is_redirection(), location) {
            (true, Some(location)) => Ok(location),
            _ => Err(format!("mock authorize returned {status}: {body}")),
        }
    }

    /// Replace the identity claims used for subsequent code exchanges
    /// and refreshes.
    pub fn set_identity(&self, identity: MockIdentity) {
        self.lock().config.identity = identity;
    }

    /// Change the `nonce` behaviour for subsequent code exchanges.
    pub fn set_nonce_mode(&self, mode: NonceMode) {
        self.lock().config.nonce_mode = mode;
    }

    /// Inject (or clear) a token-endpoint HTTP status failure.
    pub fn set_token_status_override(&self, status: Option<u16>) {
        self.lock().config.token_status_override = status;
    }

    /// Replace the signing key and publish only the new public key in
    /// the JWKS (models a provider key rotation).
    pub fn rotate_key(&self) {
        let mut inner = self.lock();
        let signer = JwsEs256Signer::generate_es256().expect("generate mock ES256 signer");
        let jwk = signer.public_key_as_jwk().expect("mock public jwk");
        inner.signer = signer;
        inner.served_keys = vec![jwk];
    }

    /// Replace the signing key but keep serving the old JWKS (the new
    /// key's `kid` is unknown to the provider key set).
    pub fn rotate_signing_key_only(&self) {
        let mut inner = self.lock();
        inner.signer = JwsEs256Signer::generate_es256().expect("generate mock ES256 signer");
    }

    /// Every recorded request, in arrival order.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.lock().requests.clone()
    }

    /// Recorded requests for one exact path.
    pub fn requests_to(&self, path: &str) -> Vec<RecordedRequest> {
        self.lock()
            .requests
            .iter()
            .filter(|request| request.path == path)
            .cloned()
            .collect()
    }

    /// Number of recorded requests for one exact path.
    pub fn request_count(&self, path: &str) -> usize {
        self.lock()
            .requests
            .iter()
            .filter(|request| request.path == path)
            .count()
    }

    fn lock(&self) -> MutexGuard<'_, MockInner> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// HTTP client for test requests against the mock: short timeout and no
/// redirect following (the mock's authorize endpoint answers 302).
fn mock_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("mock test HTTP client")
}

fn record(
    inner: &mut MockInner,
    method: &str,
    path: &str,
    query: HashMap<String, String>,
    form: HashMap<String, String>,
    basic_auth_ok: Option<bool>,
) {
    inner.requests.push(RecordedRequest {
        method: method.to_string(),
        path: path.to_string(),
        query,
        form,
        basic_auth_ok,
    });
}

/// `Some(true)` when the Basic auth header carries the configured client
/// credentials, `Some(false)` when a parseable header carries others,
/// `None` when there is no usable Basic header.
fn basic_auth_status(headers: &HeaderMap, client_id: &str, client_secret: &str) -> Option<bool> {
    let header = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let encoded = header.strip_prefix("Basic ")?;
    let decoded = STANDARD.decode(encoded).ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    let (user, password) = decoded.split_once(':')?;
    Some(user == client_id && password == client_secret)
}

fn parse_form(body: &Bytes) -> HashMap<String, String> {
    url::form_urlencoded::parse(body.as_ref())
        .into_owned()
        .collect()
}

fn redirect_response(location: &str) -> Response {
    match HeaderValue::from_str(location) {
        Ok(value) => {
            let mut response = Response::new(axum::body::Body::empty());
            *response.status_mut() = StatusCode::FOUND;
            response.headers_mut().insert(header::LOCATION, value);
            response
        }
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "mock could not build a Location header",
        )
            .into_response(),
    }
}

async fn handle_discovery(State(state): State<Arc<Mutex<MockInner>>>) -> Response {
    let mut inner = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = format!(
        "/oauth2/openid/{}/.well-known/openid-configuration",
        inner.config.client_id
    );
    record(
        &mut inner,
        "GET",
        &path,
        HashMap::new(),
        HashMap::new(),
        None,
    );

    let base = inner.base_url.clone();
    let client_id = inner.config.client_id.clone();
    let issuer = inner
        .config
        .discovery_issuer_override
        .clone()
        .unwrap_or_else(|| format!("{base}/oauth2/openid/{client_id}"));
    let mut document = json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{base}/oauth2/authorise"),
        "token_endpoint": format!("{base}/oauth2/token"),
        "jwks_uri": format!("{base}/oauth2/openid/{client_id}/public_key.jwk"),
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"],
        "id_token_signing_alg_values_supported": ["ES256"],
        "scopes_supported": ["openid", "profile", "groups_name"],
    });
    if inner.config.include_revocation_endpoint {
        document["revocation_endpoint"] = json!(format!("{base}/oauth2/token/revoke"));
    }
    Json(document).into_response()
}

async fn handle_jwks(State(state): State<Arc<Mutex<MockInner>>>) -> Response {
    let mut inner = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = format!("/oauth2/openid/{}/public_key.jwk", inner.config.client_id);
    record(
        &mut inner,
        "GET",
        &path,
        HashMap::new(),
        HashMap::new(),
        None,
    );
    Json(json!({ "keys": inner.served_keys })).into_response()
}

async fn handle_authorize(
    State(state): State<Arc<Mutex<MockInner>>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let mut inner = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    record(
        &mut inner,
        "GET",
        "/oauth2/authorise",
        query.clone(),
        HashMap::new(),
        None,
    );

    let reject = |reason: &str| -> Response {
        (
            StatusCode::BAD_REQUEST,
            format!("mock authorize rejected the request: {reason}"),
        )
            .into_response()
    };
    if query.get("response_type").map(String::as_str) != Some("code") {
        return reject("response_type");
    }
    if query.get("client_id").map(String::as_str) != Some(inner.config.client_id.as_str()) {
        return reject("client_id");
    }
    let redirect_uri = query.get("redirect_uri").cloned().unwrap_or_default();
    if redirect_uri != inner.config.redirect_uri {
        return reject("redirect_uri");
    }
    let Some(state_param) = query.get("state").cloned() else {
        return reject("state");
    };
    let Some(nonce) = query.get("nonce").cloned() else {
        return reject("nonce");
    };
    let Some(challenge) = query.get("code_challenge").cloned() else {
        return reject("code_challenge");
    };
    if query.get("code_challenge_method").map(String::as_str) != Some("S256") {
        return reject("code_challenge_method");
    }
    // The admin gate needs group names, so the app must request both
    // scopes; the mock does not serve a scope map like Kanidm would.
    let scope = query.get("scope").cloned().unwrap_or_default();
    let scopes: Vec<&str> = scope.split(' ').collect();
    if !scopes.contains(&"openid") || !scopes.contains(&"groups_name") {
        return reject("scope");
    }

    let code = random_token();
    inner.pending_codes.insert(
        code.clone(),
        PendingCode {
            nonce,
            challenge,
            redirect_uri: redirect_uri.clone(),
        },
    );

    let Ok(mut location) = Url::parse(&redirect_uri) else {
        return reject("redirect_uri");
    };
    location
        .query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &state_param);
    redirect_response(location.as_str())
}

async fn handle_token(
    State(state): State<Arc<Mutex<MockInner>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let form = parse_form(&body);
    let mut inner = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let auth = basic_auth_status(
        &headers,
        &inner.config.client_id,
        &inner.config.client_secret,
    );
    record(
        &mut inner,
        "POST",
        "/oauth2/token",
        HashMap::new(),
        form.clone(),
        auth,
    );

    if auth != Some(true) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid_client" })),
        )
            .into_response();
    }
    if let Some(status) = inner.config.token_status_override {
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return (
            status,
            Json(json!({
                "error": "invalid_grant",
                "error_description": "injected mock failure",
            })),
        )
            .into_response();
    }
    if let Some(raw) = inner.config.token_body_override.clone() {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            raw,
        )
            .into_response();
    }

    let grant_type = form.get("grant_type").map(String::as_str).unwrap_or("");
    let (nonce_claim, issue_refresh_token) = match grant_type {
        "authorization_code" => {
            let code = form.get("code").cloned().unwrap_or_default();
            let Some(pending) = inner.pending_codes.remove(&code) else {
                return invalid_grant("unknown or already-used code");
            };
            let redirect_uri = form.get("redirect_uri").cloned().unwrap_or_default();
            if redirect_uri != pending.redirect_uri {
                return invalid_grant("redirect_uri mismatch");
            }
            let verifier = form.get("code_verifier").cloned().unwrap_or_default();
            if pkce_challenge(&verifier) != pending.challenge {
                return invalid_grant("PKCE verifier mismatch");
            }
            let nonce_claim = match inner.config.nonce_mode {
                NonceMode::Echo => Some(pending.nonce),
                NonceMode::Omit => None,
                NonceMode::Wrong => Some(format!("wrong-{}", pending.nonce)),
            };
            (nonce_claim, true)
        }
        "refresh_token" => {
            let token = form.get("refresh_token").cloned().unwrap_or_default();
            let Some(position) = inner
                .refresh_tokens
                .iter()
                .position(|known| *known == token)
            else {
                return invalid_grant("unknown refresh token");
            };
            let rotate = inner.config.refresh_rotation;
            if rotate {
                inner.refresh_tokens.remove(position);
            }
            (inner.config.refresh_nonce_override.clone(), rotate)
        }
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "unsupported_grant_type", "grant_type": other })),
            )
                .into_response()
        }
    };

    let refresh_token = if issue_refresh_token {
        let token = random_token();
        inner.refresh_tokens.push(token.clone());
        Some(token)
    } else {
        None
    };
    let id_token = build_id_token(&inner, nonce_claim);
    let mut response = json!({
        "access_token": random_token(),
        "token_type": "Bearer",
        "expires_in": 900,
        "id_token": id_token,
    });
    if let Some(token) = refresh_token {
        response["refresh_token"] = json!(token);
    }
    Json(response).into_response()
}

fn invalid_grant(reason: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": "invalid_grant", "error_description": reason })),
    )
        .into_response()
}

fn build_id_token(inner: &MockInner, nonce: Option<String>) -> String {
    let now = now_unix();
    let config = &inner.config;
    let identity = &config.identity;
    let issuer = config
        .id_token_issuer_override
        .clone()
        .unwrap_or_else(|| format!("{}/oauth2/openid/{}", inner.base_url, config.client_id));
    let audience = config
        .audience_override
        .clone()
        .unwrap_or_else(|| config.client_id.clone());
    let azp = config
        .azp_override
        .clone()
        .unwrap_or_else(|| config.client_id.clone());

    let mut claims = json!({
        "iss": issuer,
        "sub": identity.sub,
        "aud": audience,
        "azp": azp,
        "iat": now + config.id_token_iat_offset_secs,
        "exp": now + config.id_token_ttl_secs,
        "preferred_username": identity.username,
        "groups": identity.groups,
    });
    if let Some(name) = &identity.display_name {
        claims["name"] = json!(name);
    }
    if let Some(email) = &identity.email {
        claims["email"] = json!(email);
    }
    if let Some(auth_time) = identity.auth_time {
        claims["auth_time"] = json!(auth_time);
    }
    if let Some(nonce) = nonce {
        claims["nonce"] = json!(nonce);
    }

    let payload: Vec<u8> = serde_json::to_vec(&claims).expect("mock claims serialize");
    let jws = JwsBuilder::from(payload).set_typ(Some("JWT")).build();
    let signed = inner.signer.sign(&jws).expect("mock signs the ID token");
    signed.to_string()
}

async fn handle_revoke(
    State(state): State<Arc<Mutex<MockInner>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let form = parse_form(&body);
    let mut inner = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let auth = basic_auth_status(
        &headers,
        &inner.config.client_id,
        &inner.config.client_secret,
    );
    record(
        &mut inner,
        "POST",
        "/oauth2/token/revoke",
        HashMap::new(),
        form.clone(),
        auth,
    );
    if auth != Some(true) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid_client" })),
        )
            .into_response();
    }
    if let Some(token) = form.get("token") {
        inner.refresh_tokens.retain(|known| known != token);
    }
    StatusCode::OK.into_response()
}

/// Serialize a value as JSON for a mock response body (helper kept
/// crate-test-visible for handler tests that build their own mock
/// responses).
#[allow(dead_code)]
pub fn json_body(value: &Value) -> String {
    value.to_string()
}
