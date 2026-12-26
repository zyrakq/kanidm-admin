// app/src/auth/oidc.rs
//
// Kanidm OIDC protocol client: discovery, Authorization Code + PKCE
// (S256) URL construction, code exchange, refresh-token grant, best-
// effort refresh-token revocation, and ES256 ID token verification
// against the provider JWKS.
//
// Security model (see .orchestrator/DESIGN-OIDC.md for the settled
// architecture):
// - The OAuth2 client is confidential: the client secret is sent only
//   as HTTP Basic auth to the token/revocation endpoints, never in a
//   URL, a log line or a response body.
// - The browser only ever sees the authorization URL (state, nonce,
//   PKCE challenge, redirect_uri, scope). The PKCE verifier and the
//   refresh token stay server-side.
// - Discovery endpoints must be same-origin with the Kanidm base URL;
//   redirects are never followed; every response body is size-capped.
// - The ID token must be signed with ES256 by a key from the provider
//   JWKS and must satisfy iss/aud/azp/exp/iat/nbf/nonce/sub checks.
// - `groups` claim values are cleaned to plain names: UUID-shaped values
//   are dropped, a `name@realm` value is kept only when its realm matches
//   the realm part of `preferred_username` (case-insensitive), and with
//   no username realm only bare group names are kept. The admin gate
//   reads those cleaned names.
//
// `#[cfg(test)] pub mod test_support` provides a loopback mock provider
// (discovery + JWKS + authorize + token + revoke) that handler tests can
// drive end to end: see the module docs there.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::{DecodeError, Engine as _};
use compact_jwt::compact::EcCurve;
use compact_jwt::traits::JwsVerifier;
use compact_jwt::{JwaAlg, Jwk, JwkKeySet, JwkUse, JwsCompact, JwsEs256Verifier};
use rand::RngCore;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;
use url::Url;

use crate::settings::kanidm::KanidmSettings;
use crate::settings::oidc::{is_loopback_host, looks_like_uuid, OidcSettings};

#[cfg(test)]
pub mod test_support;

/// Total timeout for one OIDC HTTP request (discovery, JWKS, token,
/// revocation).
const HTTP_TIMEOUT_SECS: u64 = 30;

/// Body caps: a discovery document, a JWKS document and a token
/// response are all small; anything larger is rejected without being
/// buffered.
const MAX_DISCOVERY_BYTES: usize = 64 * 1024;
const MAX_JWKS_BYTES: usize = 256 * 1024;
const MAX_TOKEN_BYTES: usize = 128 * 1024;
/// Error bodies (4xx) are read only to extract the OAuth `error` code.
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;

/// Clock-skew leeway for the ID token `exp` claim.
const EXP_LEEWAY_SECS: i64 = 30;
/// Clock-skew leeway for `iat` / `nbf` (a token from a server whose
/// clock is slightly ahead must still be accepted).
const FUTURE_LEEWAY_SECS: i64 = 60;

/// Length of a base64url-encoded 32-byte random value (PKCE verifier,
/// state, nonce, session id): 43 characters.
const RANDOM_TOKEN_LEN: usize = 43;

/// A failure from the OIDC protocol client. Messages never contain the
/// client secret, the PKCE verifier, the refresh token or the raw ID
/// token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OidcError {
    /// Transport-level failure or 5xx from the provider: the request
    /// may not have reached (or been processed by) the provider.
    Unreachable(String),
    /// A response arrived but was unusable: unexpected status,
    /// oversized or malformed body, unusable discovery/JWKS document.
    InvalidResponse(String),
    /// The token endpoint refused the grant (4xx): the code/refresh
    /// token is invalid or expired, or the client credentials are wrong.
    TokenRejected(String),
    /// The ID token failed signature or claim validation.
    InvalidToken(String),
}

impl OidcError {
    /// True when the failure does not prove the grant was rejected, so
    /// a session whose refresh failed this way may be kept until its
    /// absolute lifetime cap and retried on the next request.
    ///
    /// `Unreachable` (connect/TLS/timeout/5xx) and `InvalidResponse`
    /// (malformed or oversized 200 response — e.g. a proxy or portal
    /// page in front of a restarting Kanidm) are transport-ish.
    /// `TokenRejected` (4xx) and `InvalidToken` are protocol failures
    /// and must invalidate the session.
    pub fn is_transport_failure(&self) -> bool {
        matches!(self, Self::Unreachable(_) | Self::InvalidResponse(_))
    }
}

impl fmt::Display for OidcError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable(message) => write!(formatter, "OIDC provider unreachable: {message}"),
            Self::InvalidResponse(message) => {
                write!(formatter, "invalid OIDC provider response: {message}")
            }
            Self::TokenRejected(message) => {
                write!(formatter, "OIDC token request rejected: {message}")
            }
            Self::InvalidToken(message) => write!(formatter, "OIDC ID token rejected: {message}"),
        }
    }
}

impl std::error::Error for OidcError {}

/// Result of a successful login (code exchange) or token refresh.
///
/// `user_id` is the ID token `sub` (Kanidm user UUID); `username` is
/// `preferred_username`; `display_name` is `name` with the username as
/// fallback; `groups` are the *cleaned* group names from the `groups`
/// claim. `refresh_token` is the token to keep server-side.
#[derive(Clone, PartialEq, Eq)]
pub struct OidcLogin {
    pub user_id: String,
    pub username: String,
    pub display_name: String,
    pub email: Option<String>,
    pub groups: Vec<String>,
    pub auth_time: Option<i64>,
    pub id_token_exp: i64,
    pub id_token_iat: i64,
    pub refresh_token: Option<String>,
}

impl fmt::Debug for OidcLogin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OidcLogin")
            .field("user_id", &self.user_id)
            .field("username", &self.username)
            .field("display_name", &self.display_name)
            .field("email", &self.email)
            .field("groups", &self.groups)
            .field("auth_time", &self.auth_time)
            .field("id_token_exp", &self.id_token_exp)
            .field("id_token_iat", &self.id_token_iat)
            // Never print the refresh token.
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "***"))
            .finish()
    }
}

/// PKCE (RFC 7636) verifier/challenge pair, S256 method.
#[derive(Clone, PartialEq, Eq)]
pub struct PkcePair {
    /// 43-character base64url secret kept server-side until the code
    /// exchange.
    pub verifier: String,
    /// `base64url(SHA-256(verifier))`, sent in the authorization request.
    pub challenge: String,
}

impl fmt::Debug for PkcePair {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The verifier is a secret (it is the proof of possession), so
        // only the challenge is shown.
        formatter
            .debug_struct("PkcePair")
            .field("verifier", &"***")
            .field("challenge", &self.challenge)
            .finish()
    }
}

/// Generate a fresh PKCE verifier/challenge pair (S256).
///
/// The verifier is a 43-character base64url string from 32 random bytes
/// (RFC 7636 allows 43..=128 characters from the unreserved set, which
/// base64url without padding satisfies).
pub fn generate_pkce() -> PkcePair {
    let verifier = random_token();
    let challenge = pkce_challenge(&verifier);
    PkcePair {
        verifier,
        challenge,
    }
}

/// S256 PKCE challenge for a verifier: base64url(SHA-256(verifier)),
/// no padding. Exposed so tests (and the mock provider) can check the
/// verifier against a recorded challenge.
pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Generate an opaque random token: 32 bytes of CSPRNG output as a
/// 43-character base64url string (no padding). Used for OIDC `state`,
/// `nonce` and session ids by the handlers.
pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Decode a base64url (no padding) random token produced by
/// [`random_token`]/[`generate_pkce`]. A 43-character token is 32 bytes;
/// handlers use this to check the shape of a value handed back by the
/// browser before comparing it to the server-side pending entry.
pub fn decode_random_token(value: &str) -> Result<Vec<u8>, DecodeError> {
    URL_SAFE_NO_PAD.decode(value)
}

/// One validated OIDC discovery document (endpoints checked against
/// the Kanidm base URL).
#[derive(Debug, Clone)]
struct Discovery {
    authorization_endpoint: Url,
    token_endpoint: Url,
    jwks_uri: Url,
    revocation_endpoint: Option<Url>,
}

/// Raw discovery JSON shape; every field is optional so a document that
/// is missing something produces a precise validation error.
#[derive(Debug, Deserialize)]
struct DiscoveryDocument {
    #[serde(default)]
    issuer: Option<String>,
    #[serde(default)]
    authorization_endpoint: Option<String>,
    #[serde(default)]
    token_endpoint: Option<String>,
    #[serde(default)]
    jwks_uri: Option<String>,
    #[serde(default)]
    revocation_endpoint: Option<String>,
}

/// ID token claims we rely on. Unknown claims are ignored.
#[derive(Debug, Deserialize)]
struct IdTokenClaims {
    iss: String,
    sub: String,
    aud: Audience,
    #[serde(default)]
    azp: Option<String>,
    exp: i64,
    iat: i64,
    #[serde(default)]
    nbf: Option<i64>,
    #[serde(default)]
    nonce: Option<String>,
    #[serde(default)]
    preferred_username: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default, deserialize_with = "deserialize_groups")]
    groups: Vec<String>,
    #[serde(default)]
    auth_time: Option<i64>,
}

/// The ID token `aud` claim: a single string or an array of strings.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

impl Audience {
    fn contains(&self, client_id: &str) -> bool {
        match self {
            Self::One(audience) => audience == client_id,
            Self::Many(audiences) => audiences.iter().any(|audience| audience == client_id),
        }
    }
}

/// `groups` must be an array (missing -> empty, handled by the serde
/// default); non-string entries are skipped so an unexpected element
/// cannot fail the whole login.
fn deserialize_groups<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Array(items) => Ok(items
            .into_iter()
            .filter_map(|item| match item {
                serde_json::Value::String(group) => Some(group),
                _ => None,
            })
            .collect()),
        _ => Err(serde::de::Error::custom("groups claim must be an array")),
    }
}

/// Clean the raw `groups` claim values into the plain group names the
/// admin gate matches against.
///
/// - values shaped like a hyphenated UUID are dropped;
/// - a bare name (no `@`) is kept as its trimmed local part;
/// - a `name@realm` value is kept (realm stripped) only when
///   `preferred_username` itself carries a realm part and it equals the
///   group's realm case-insensitively. If the username has no realm part,
///   realm-suffixed claim values are ignored so a foreign-realm group
///   cannot satisfy the admin gate.
///
/// Local part comparisons against the configured `[oidc] admin_groups`
/// stay case-insensitive in [`OidcSettings::is_admin_group`].
fn clean_groups(groups: &[String], username: &str) -> Vec<String> {
    let expected_realm = username
        .split_once('@')
        .map(|(_, realm)| realm.trim())
        .filter(|realm| !realm.is_empty());

    groups
        .iter()
        .filter_map(|raw| {
            let trimmed = raw.trim();
            let (local, realm) = match trimmed.split_once('@') {
                Some((local, realm)) => (local, Some(realm.trim())),
                None => (trimmed, None),
            };
            if local.is_empty() || looks_like_uuid(local) {
                return None;
            }
            if let Some(realm) = realm {
                let expected = expected_realm?;
                if realm.is_empty() || !realm.eq_ignore_ascii_case(expected) {
                    return None;
                }
            }
            Some(local.to_string())
        })
        .collect()
}

/// OIDC protocol client for one Kanidm OAuth2 client.
///
/// Holds the HTTP client (30 s timeout, no redirects, TLS options from
/// `[kanidm]`), the validated `[oidc]` settings snapshot, and the
/// lazily fetched discovery/JWKS caches.
pub struct OidcProvider {
    http: reqwest::Client,
    /// Validated Kanidm base URL the endpoints must be same-origin with.
    base: Url,
    /// Validated `[oidc]` settings snapshot (client id/secret,
    /// redirect_uri, admin groups, scopes).
    settings: OidcSettings,
    /// Expected `iss` value: `{base}/oauth2/openid/{client_id}`.
    issuer: String,
    discovery_url: Url,
    discovery: RwLock<Option<Arc<Discovery>>>,
    jwks: RwLock<Option<Arc<JwkKeySet>>>,
}

impl OidcProvider {
    /// Production constructor: builds the HTTP client honoring
    /// `[kanidm] verify_ca` / `ca_path` and validates the `[kanidm]`
    /// URL and the `[oidc]` section.
    pub fn new(kanidm: &KanidmSettings, oidc: &OidcSettings) -> Result<Self, String> {
        let base = kanidm.validated_url()?;
        validate_base_url_extras(&base)?;
        oidc.validate()?;
        let http = build_http_client(kanidm.verify_ca, kanidm.ca_path.as_deref())?;
        Self::from_parts(base, oidc, http)
    }

    /// Test-friendly constructor: takes the base URL and an HTTP client
    /// explicitly (tests point it at a loopback mock provider, whose
    /// base is plain http on 127.0.0.1). Crate-visible for handler and
    /// protocol tests.
    pub(crate) fn with_parts(
        base_url: &str,
        oidc: &OidcSettings,
        http: reqwest::Client,
    ) -> Result<Self, String> {
        let base = parse_base_url(base_url)?;
        oidc.validate()?;
        Self::from_parts(base, oidc, http)
    }

    fn from_parts(base: Url, oidc: &OidcSettings, http: reqwest::Client) -> Result<Self, String> {
        let base_str = base.as_str().trim_end_matches('/');
        let issuer = oidc.expected_issuer(base_str);
        let discovery_url = Url::parse(&oidc.discovery_url(base_str))
            .map_err(|error| format!("[oidc] derived discovery URL is invalid: {error}"))?;
        Ok(Self {
            http,
            base,
            settings: oidc.clone(),
            issuer,
            discovery_url,
            discovery: RwLock::new(None),
            jwks: RwLock::new(None),
        })
    }

    /// The expected `iss` value (also what discovery must advertise).
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// True when `name` names one of the configured `[oidc] admin_groups`
    /// (case-insensitive, `name@realm` tolerant, UUID-shaped values
    /// ignored). Login/refresh callers pass values already cleaned by
    /// [`clean_groups`], which enforces the realm-match rule for
    /// realm-suffixed `groups` claim values.
    pub fn is_admin_group(&self, name: &str) -> bool {
        self.settings.is_admin_group(name)
    }

    /// True when any of the user's (cleaned) group names satisfies the
    /// admin gate. An empty group list is never admin.
    pub fn is_admin(&self, groups: &[String]) -> bool {
        groups.iter().any(|group| self.is_admin_group(group))
    }

    /// Build the authorization URL for the login redirect.
    ///
    /// Includes `response_type=code`, `client_id`, `redirect_uri`,
    /// `scope`, `state`, `nonce`, `code_challenge` and
    /// `code_challenge_method=S256`; `prompt=login` only when
    /// `prompt_login` (step-up re-authentication). The client secret is
    /// never part of the URL.
    pub async fn authorization_url(
        &self,
        state: &str,
        nonce: &str,
        code_challenge: &str,
        prompt_login: bool,
    ) -> Result<Url, OidcError> {
        let discovery = self.discovery().await?;
        let mut url = discovery.authorization_endpoint.clone();
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("response_type", "code");
            query.append_pair("client_id", &self.settings.client_id);
            query.append_pair("redirect_uri", &self.settings.redirect_uri);
            query.append_pair("scope", &self.settings.scope_string());
            query.append_pair("state", state);
            query.append_pair("nonce", nonce);
            query.append_pair("code_challenge", code_challenge);
            query.append_pair("code_challenge_method", "S256");
            if prompt_login {
                query.append_pair("prompt", "login");
            }
        }
        Ok(url)
    }

    /// Exchange an authorization code for tokens (confidential client:
    /// HTTP Basic auth, plus the PKCE verifier) and verify the returned
    /// ID token, including the `nonce` binding.
    pub async fn exchange_code(
        &self,
        code: &str,
        code_verifier: &str,
        expected_nonce: &str,
    ) -> Result<OidcLogin, OidcError> {
        let form = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", self.settings.redirect_uri.as_str()),
            ("code_verifier", code_verifier),
        ];
        let response = self.post_token_form(&form).await?;
        let id_token = token_response_field(&response, "id_token").ok_or_else(|| {
            OidcError::InvalidResponse("OIDC token response has no id_token".to_string())
        })?;
        let refresh_token = token_response_field(&response, "refresh_token");
        let mut login = self
            .verify_id_token(&id_token, Some(expected_nonce))
            .await?;
        login.refresh_token = refresh_token;
        Ok(login)
    }

    /// Refresh the ID token via the refresh-token grant.
    ///
    /// No `nonce` is required on refresh (an ID token `nonce` claim, if
    /// present, is ignored). `OidcLogin.refresh_token` is the new
    /// refresh token when the response rotated one, else `None` — the
    /// caller keeps the old token.
    pub async fn refresh(&self, refresh_token: &str) -> Result<OidcLogin, OidcError> {
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ];
        let response = self.post_token_form(&form).await?;
        let id_token = token_response_field(&response, "id_token").ok_or_else(|| {
            OidcError::InvalidResponse("OIDC token response has no id_token".to_string())
        })?;
        let rotated_refresh_token = token_response_field(&response, "refresh_token");
        let mut login = self.verify_id_token(&id_token, None).await?;
        login.refresh_token = rotated_refresh_token;
        Ok(login)
    }

    /// Best-effort refresh-token revocation at the provider. Returns
    /// `Ok(())` when the discovery document advertises no
    /// `revocation_endpoint` (nothing to call).
    pub async fn revoke_refresh_token(&self, refresh_token: &str) -> Result<(), OidcError> {
        let discovery = self.discovery().await?;
        let Some(endpoint) = discovery.revocation_endpoint.clone() else {
            return Ok(());
        };
        let response = self
            .http
            .post(endpoint)
            .header(reqwest::header::ACCEPT, "application/json")
            .basic_auth(
                &self.settings.client_id,
                Some(self.settings.client_secret.expose()),
            )
            .form(&[
                ("token", refresh_token),
                ("token_type_hint", "refresh_token"),
            ])
            .send()
            .await
            .map_err(|error| {
                OidcError::Unreachable(format!("OIDC revocation request failed: {error}"))
            })?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        if status.is_server_error() {
            return Err(OidcError::Unreachable(format!(
                "OIDC revocation endpoint returned {status}"
            )));
        }
        if status.is_client_error() {
            let code = oauth_error_code(response).await;
            let detail = match code {
                Some(code) => format!("{status} ({code})"),
                None => status.to_string(),
            };
            return Err(OidcError::TokenRejected(format!(
                "OIDC revocation endpoint returned {detail}"
            )));
        }
        Err(OidcError::InvalidResponse(format!(
            "OIDC revocation endpoint returned unexpected status {status}"
        )))
    }

    /// Cached discovery document; fetched on first use.
    async fn discovery(&self) -> Result<Arc<Discovery>, OidcError> {
        let cached = self.discovery.read().await.clone();
        if let Some(discovery) = cached {
            return Ok(discovery);
        }
        let fetched = Arc::new(self.fetch_discovery().await?);
        *self.discovery.write().await = Some(fetched.clone());
        Ok(fetched)
    }

    async fn fetch_discovery(&self) -> Result<Discovery, OidcError> {
        let value = self
            .fetch_json(&self.discovery_url, MAX_DISCOVERY_BYTES, "OIDC discovery")
            .await?;
        let document: DiscoveryDocument = serde_json::from_value(value).map_err(|_| {
            OidcError::InvalidResponse("discovery document has an unexpected shape".to_string())
        })?;
        validate_discovery_document(&self.base, &self.issuer, document)
    }

    /// Cached JWKS; fetched on first use.
    async fn jwks(&self) -> Result<Arc<JwkKeySet>, OidcError> {
        let cached = self.jwks.read().await.clone();
        if let Some(keys) = cached {
            return Ok(keys);
        }
        self.refetch_jwks().await
    }

    /// Fetch the JWKS again and replace the cache. Used on first use and
    /// when an ID token's `kid` is not in the cached key set.
    async fn refetch_jwks(&self) -> Result<Arc<JwkKeySet>, OidcError> {
        let discovery = self.discovery().await?;
        let keyset = Arc::new(self.fetch_jwks(&discovery.jwks_uri).await?);
        *self.jwks.write().await = Some(keyset.clone());
        Ok(keyset)
    }

    async fn fetch_jwks(&self, jwks_uri: &Url) -> Result<JwkKeySet, OidcError> {
        let value = self
            .fetch_json(jwks_uri, MAX_JWKS_BYTES, "OIDC JWKS")
            .await?;
        let Some(items) = value.get("keys").and_then(|keys| keys.as_array()) else {
            return Err(OidcError::InvalidResponse(
                "JWKS document has no keys array".to_string(),
            ));
        };
        // Keep the keys we understand (EC P-256 / RSA JWK shapes); an
        // unknown key type from a future provider must not break login.
        let keys: Vec<Jwk> = items
            .iter()
            .filter_map(|item| serde_json::from_value::<Jwk>(item.clone()).ok())
            .collect();
        if keys.is_empty() {
            return Err(OidcError::InvalidResponse(
                "JWKS document contains no usable keys".to_string(),
            ));
        }
        Ok(JwkKeySet { keys })
    }

    /// GET a JSON document with a size cap. Transport failures and 5xx
    /// map to `Unreachable`; everything else unexpected maps to
    /// `InvalidResponse`.
    async fn fetch_json(
        &self,
        url: &Url,
        max_bytes: usize,
        what: &str,
    ) -> Result<serde_json::Value, OidcError> {
        let response = self
            .http
            .get(url.clone())
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| OidcError::Unreachable(format!("{what} request failed: {error}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(if status.is_server_error() {
                OidcError::Unreachable(format!("{what} endpoint returned {status}"))
            } else {
                OidcError::InvalidResponse(format!(
                    "{what} endpoint returned unexpected status {status}"
                ))
            });
        }
        let body = read_body_capped(response, max_bytes, what).await?;
        serde_json::from_slice(&body)
            .map_err(|_| OidcError::InvalidResponse(format!("{what} response is not valid JSON")))
    }

    /// POST a form to the token endpoint with HTTP Basic client auth.
    ///
    /// Status mapping: 4xx -> `TokenRejected` (the grant was refused),
    /// 5xx -> `Unreachable`, 2xx with a malformed/oversized body ->
    /// `InvalidResponse`, anything else (1xx/3xx — redirects are not
    /// followed) -> `InvalidResponse`.
    async fn post_token_form(&self, form: &[(&str, &str)]) -> Result<serde_json::Value, OidcError> {
        let discovery = self.discovery().await?;
        let response = self
            .http
            .post(discovery.token_endpoint.clone())
            .header(reqwest::header::ACCEPT, "application/json")
            .basic_auth(
                &self.settings.client_id,
                Some(self.settings.client_secret.expose()),
            )
            .form(form)
            .send()
            .await
            .map_err(|error| {
                OidcError::Unreachable(format!("OIDC token request failed: {error}"))
            })?;
        let status = response.status();
        if status.is_success() {
            let body = read_body_capped(response, MAX_TOKEN_BYTES, "OIDC token").await?;
            return serde_json::from_slice(&body).map_err(|_| {
                OidcError::InvalidResponse("OIDC token response is not valid JSON".to_string())
            });
        }
        if status.is_client_error() {
            let code = oauth_error_code(response).await;
            let detail = match code {
                Some(code) => format!("{status} ({code})"),
                None => status.to_string(),
            };
            return Err(OidcError::TokenRejected(format!(
                "OIDC token endpoint rejected the request: {detail}"
            )));
        }
        if status.is_server_error() {
            return Err(OidcError::Unreachable(format!(
                "OIDC token endpoint returned {status}"
            )));
        }
        Err(OidcError::InvalidResponse(format!(
            "OIDC token endpoint returned unexpected status {status} (redirects are not followed)"
        )))
    }

    /// Verify an ID token: ES256 signature by a JWKS key, then the
    /// claim checks. `expected_nonce` is required for a code exchange
    /// and `None` for a refresh.
    async fn verify_id_token(
        &self,
        id_token: &str,
        expected_nonce: Option<&str>,
    ) -> Result<OidcLogin, OidcError> {
        let compact = JwsCompact::from_str(id_token)
            .map_err(|_| invalid_token("ID token is not a compact JWS"))?;
        if compact.header().alg != JwaAlg::ES256 {
            return Err(invalid_token("ID token alg is not ES256"));
        }
        let kid = compact.header().kid.as_deref();

        let cached = self.jwks().await?;
        let payload = match verify_with_jwks(&cached, &compact, kid) {
            Some(payload) => payload,
            None => {
                // The provider may have rotated its signing key: refetch
                // the JWKS once and try again.
                let refreshed = self.refetch_jwks().await?;
                verify_with_jwks(&refreshed, &compact, kid).ok_or_else(|| {
                    invalid_token("no provider JWKS key verified the ID token signature")
                })?
            }
        };

        let claims: IdTokenClaims = serde_json::from_slice(&payload)
            .map_err(|_| invalid_token("ID token payload is not a valid claims object"))?;
        self.validate_claims(claims, expected_nonce)
    }

    fn validate_claims(
        &self,
        claims: IdTokenClaims,
        expected_nonce: Option<&str>,
    ) -> Result<OidcLogin, OidcError> {
        let now = now_unix();

        if claims.iss.trim_end_matches('/') != self.issuer.trim_end_matches('/') {
            return Err(invalid_token(
                "ID token issuer does not match the expected issuer",
            ));
        }
        if !claims.aud.contains(&self.settings.client_id) {
            return Err(invalid_token(
                "ID token audience does not include the client_id",
            ));
        }
        if let Some(azp) = claims.azp.as_deref() {
            if azp != self.settings.client_id {
                return Err(invalid_token("ID token azp does not match the client_id"));
            }
        }
        if claims.exp <= now - EXP_LEEWAY_SECS {
            return Err(invalid_token("ID token is expired"));
        }
        if claims.iat > now + FUTURE_LEEWAY_SECS {
            return Err(invalid_token("ID token iat is too far in the future"));
        }
        if let Some(nbf) = claims.nbf {
            if nbf > now + FUTURE_LEEWAY_SECS {
                return Err(invalid_token("ID token is not valid yet (nbf)"));
            }
        }
        if let Some(expected_nonce) = expected_nonce {
            match claims.nonce.as_deref() {
                Some(nonce) if nonce == expected_nonce => {}
                Some(_) => {
                    return Err(invalid_token(
                        "ID token nonce does not match the pending login",
                    ))
                }
                None => return Err(invalid_token("ID token is missing the nonce claim")),
            }
        }

        let user_id = claims.sub.trim().to_string();
        if user_id.is_empty() {
            return Err(invalid_token("ID token sub claim is empty"));
        }
        let username = claims
            .preferred_username
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        if username.is_empty() {
            return Err(invalid_token(
                "ID token preferred_username claim is missing or empty",
            ));
        }
        let display_name = claims
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(username.as_str())
            .to_string();
        let email = claims
            .email
            .as_deref()
            .map(str::trim)
            .filter(|email| !email.is_empty())
            .map(str::to_string);
        let groups: Vec<String> = clean_groups(&claims.groups, &username);

        Ok(OidcLogin {
            user_id,
            username,
            display_name,
            email,
            groups,
            auth_time: claims.auth_time,
            id_token_exp: claims.exp,
            id_token_iat: claims.iat,
            refresh_token: None,
        })
    }
}

/// Failure helper for ID token validation errors.
fn invalid_token(message: &str) -> OidcError {
    OidcError::InvalidToken(message.to_string())
}

/// Current UNIX time in seconds (0 if the clock is before the epoch).
fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Read a response body chunk-by-chunk with a hard size cap. Transport
/// failures map to `Unreachable`, exceeding the cap to
/// `InvalidResponse`.
async fn read_body_capped(
    mut response: reqwest::Response,
    max_bytes: usize,
    what: &str,
) -> Result<Vec<u8>, OidcError> {
    if let Some(length) = response.content_length() {
        if length > max_bytes as u64 {
            return Err(OidcError::InvalidResponse(format!(
                "{what} response exceeded {max_bytes} bytes"
            )));
        }
    }
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| OidcError::Unreachable(format!("{what} response read failed: {error}")))?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(OidcError::InvalidResponse(format!(
                "{what} response exceeded {max_bytes} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Extract the OAuth `error` code from a 4xx body for the log message:
/// only the code, sanitized to a short identifier — never
/// `error_description`, never the token.
async fn oauth_error_code(response: reqwest::Response) -> Option<String> {
    let body = read_body_capped(response, MAX_ERROR_BODY_BYTES, "OIDC error")
        .await
        .ok()?;
    let value: serde_json::Value = serde_json::from_slice(&body).ok()?;
    let code = value.get("error")?.as_str()?;
    let sanitized: String = code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(48)
        .collect();
    if sanitized.is_empty() {
        None
    } else {
        Some(sanitized)
    }
}

/// Read an optional non-empty string field from a token response.
fn token_response_field(value: &serde_json::Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(|item| item.as_str())
        .map(str::to_string)
        .filter(|item| !item.is_empty())
}

/// The `kid` of a JWK, if it carries one.
fn jwk_kid(jwk: &Jwk) -> Option<&str> {
    match jwk {
        Jwk::EC { kid, .. } => kid.as_deref(),
        Jwk::RSA { kid, .. } => kid.as_deref(),
    }
}

/// True when the JWK is a candidate ES256 signing key (EC P-256, not
/// marked for encryption, not marked with another algorithm).
fn jwk_is_es256_signing_key(jwk: &Jwk) -> bool {
    match jwk {
        Jwk::EC {
            crv: EcCurve::P256,
            alg,
            use_,
            ..
        } => alg.is_none_or(|alg| alg == JwaAlg::ES256) && !matches!(use_, Some(JwkUse::Enc)),
        _ => false,
    }
}

/// Try every candidate key (by `kid` when the token header has one, else
/// every ES256 signing key) and return the verified payload of the first
/// key that verifies.
fn verify_with_jwks(jwks: &JwkKeySet, compact: &JwsCompact, kid: Option<&str>) -> Option<Vec<u8>> {
    for jwk in jwks.keys.iter().filter(|jwk| jwk_is_es256_signing_key(jwk)) {
        if let Some(expected_kid) = kid {
            if jwk_kid(jwk) != Some(expected_kid) {
                continue;
            }
        }
        let Ok(verifier) = JwsEs256Verifier::try_from(jwk) else {
            continue;
        };
        if let Ok(jws) = verifier.verify(compact) {
            return Some(jws.payload().to_vec());
        }
    }
    None
}

/// Parse and check the Kanidm base URL for the provider: https, or plain
/// http on a loopback host (tests only).
fn parse_base_url(raw: &str) -> Result<Url, String> {
    let parsed = Url::parse(raw).map_err(|error| format!("invalid base URL {raw:?}: {error}"))?;
    if parsed.host_str().is_none() {
        return Err(format!("base URL {raw:?} has no host"));
    }
    match parsed.scheme() {
        "https" => {}
        "http" if is_loopback_host(&parsed) => {}
        other => {
            return Err(format!(
                "base URL {raw:?} uses scheme {other:?}; https (or loopback http for tests) is required"
            ))
        }
    }
    validate_base_url_extras(&parsed)?;
    Ok(parsed)
}

/// A base URL must be an origin (+ optional path prefix): a query
/// string, a fragment or embedded credentials would end up inside the
/// derived issuer/discovery strings.
fn validate_base_url_extras(base: &Url) -> Result<(), String> {
    if base.query().is_some() || base.fragment().is_some() {
        return Err(format!(
            "base URL {base} must not contain a query string or fragment"
        ));
    }
    if !base.username().is_empty() || base.password().is_some() {
        return Err(format!("base URL {base} must not embed credentials"));
    }
    Ok(())
}

/// Build the OIDC HTTP client: 30 s timeout, TLS options from `[kanidm]`
/// (same semantics as the proxy/status clients), and no redirect
/// following (a redirect from a discovery/JWKS/token endpoint must fail
/// loudly instead of being chased to another origin).
fn build_http_client(verify_ca: bool, ca_path: Option<&str>) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none());

    if !verify_ca {
        builder = builder
            .danger_accept_invalid_certs(true)
            .danger_accept_invalid_hostnames(true);
    }
    if let Some(ca_path) = ca_path.filter(|path| !path.is_empty()) {
        let pem = std::fs::read(ca_path)
            .map_err(|error| format!("failed to read kanidm CA {ca_path}: {error}"))?;
        let certificate = reqwest::Certificate::from_pem(&pem)
            .map_err(|error| format!("invalid kanidm CA {ca_path}: {error}"))?;
        builder = builder.add_root_certificate(certificate);
    }

    builder
        .build()
        .map_err(|error| format!("failed to build OIDC HTTP client: {error}"))
}

/// Validate a parsed discovery document against the expected issuer and
/// the Kanidm base origin.
///
/// - `issuer` must match the expected issuer (trailing-slash tolerant);
/// - `authorization_endpoint`, `token_endpoint` and `jwks_uri` are
///   required; `revocation_endpoint` is optional;
/// - every endpoint must be same-origin with the base URL (so https
///   when the base is https, or loopback http when the base is loopback
///   http in tests), without embedded credentials or a fragment.
fn validate_discovery_document(
    base: &Url,
    expected_issuer: &str,
    document: DiscoveryDocument,
) -> Result<Discovery, OidcError> {
    let issuer = document.issuer.ok_or_else(|| {
        OidcError::InvalidResponse("discovery document has no issuer".to_string())
    })?;
    if issuer.trim_end_matches('/') != expected_issuer.trim_end_matches('/') {
        return Err(OidcError::InvalidResponse(
            "discovery issuer does not match the expected issuer".to_string(),
        ));
    }

    let authorization_endpoint = validate_endpoint(
        base,
        "authorization_endpoint",
        document.authorization_endpoint,
    )?;
    let token_endpoint = validate_endpoint(base, "token_endpoint", document.token_endpoint)?;
    let jwks_uri = validate_endpoint(base, "jwks_uri", document.jwks_uri)?;
    let revocation_endpoint = match document.revocation_endpoint {
        Some(raw) => Some(validate_endpoint(base, "revocation_endpoint", Some(raw))?),
        None => None,
    };

    Ok(Discovery {
        authorization_endpoint,
        token_endpoint,
        jwks_uri,
        revocation_endpoint,
    })
}

/// Validate one discovery endpoint: absolute, same origin as the base
/// URL, no credentials, no fragment.
fn validate_endpoint(base: &Url, key: &str, raw: Option<String>) -> Result<Url, OidcError> {
    let raw =
        raw.ok_or_else(|| OidcError::InvalidResponse(format!("discovery document has no {key}")))?;
    let url = Url::parse(&raw)
        .map_err(|_| OidcError::InvalidResponse(format!("discovery {key} is not a valid URL")))?;
    if url.host_str().is_none() {
        return Err(OidcError::InvalidResponse(format!(
            "discovery {key} is not an absolute URL"
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(OidcError::InvalidResponse(format!(
            "discovery {key} must not embed credentials"
        )));
    }
    if url.fragment().is_some() {
        return Err(OidcError::InvalidResponse(format!(
            "discovery {key} must not contain a fragment"
        )));
    }
    if !same_origin(&url, base) {
        return Err(OidcError::InvalidResponse(format!(
            "discovery {key} is not on the Kanidm origin"
        )));
    }
    Ok(url)
}

/// Same scheme + host + port (with default ports resolved for the
/// scheme). For an https base this requires an https endpoint; for a
/// loopback http test base it allows http on the same origin.
fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme().eq_ignore_ascii_case(right.scheme())
        && left.host_str().map(str::to_ascii_lowercase)
            == right.host_str().map(str::to_ascii_lowercase)
        && left.port_or_known_default() == right.port_or_known_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::oidc::test_support::{MockConfig, MockIdentity, MockOidc, NonceMode};
    use crate::settings::secret::SecretString;

    /// RFC 7636 Appendix B test vector.
    #[test]
    fn pkce_matches_rfc_7636_appendix_b_vector() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn generated_pkce_pair_is_well_formed() {
        let pair = generate_pkce();
        assert_eq!(pair.verifier.len(), RANDOM_TOKEN_LEN);
        assert_eq!(pair.challenge.len(), RANDOM_TOKEN_LEN);
        assert!(pair
            .verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        assert_eq!(pair.challenge, pkce_challenge(&pair.verifier));
        let other = generate_pkce();
        assert_ne!(pair.verifier, other.verifier);
        assert_ne!(pair.challenge, other.challenge);
    }

    #[test]
    fn random_token_is_43_base64url_chars_and_unique() {
        let first = random_token();
        let second = random_token();
        assert_eq!(first.len(), RANDOM_TOKEN_LEN);
        assert!(first
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        assert_ne!(first, second);
        assert_eq!(decode_random_token(&first).expect("decodes").len(), 32);
    }

    #[test]
    fn pkce_debug_redacts_the_verifier() {
        let pair = generate_pkce();
        let rendered = format!("{pair:?}");
        assert!(rendered.contains("***"), "{rendered}");
        assert!(!rendered.contains(&pair.verifier), "{rendered}");
    }

    fn discovery_document(issuer: &str, base: &str) -> DiscoveryDocument {
        DiscoveryDocument {
            issuer: Some(issuer.to_string()),
            authorization_endpoint: Some(format!("{base}/oauth2/authorise")),
            token_endpoint: Some(format!("{base}/oauth2/token")),
            jwks_uri: Some(format!("{base}/oauth2/openid/kanidm-admin/public_key.jwk")),
            revocation_endpoint: Some(format!("{base}/oauth2/token/revoke")),
        }
    }

    #[test]
    fn discovery_validation_accepts_a_matching_document() {
        let base = Url::parse("https://idm.example.com:8443").expect("base");
        let issuer = "https://idm.example.com:8443/oauth2/openid/kanidm-admin";
        let discovery = validate_discovery_document(
            &base,
            issuer,
            discovery_document(issuer, "https://idm.example.com:8443"),
        )
        .expect("valid discovery");
        assert_eq!(
            discovery.token_endpoint.as_str(),
            "https://idm.example.com:8443/oauth2/token"
        );
        assert!(discovery.revocation_endpoint.is_some());
    }

    #[test]
    fn discovery_validation_accepts_a_missing_revocation_endpoint() {
        let base = Url::parse("https://idm.example.com").expect("base");
        let issuer = "https://idm.example.com/oauth2/openid/kanidm-admin";
        let mut document = discovery_document(issuer, "https://idm.example.com");
        document.revocation_endpoint = None;
        let discovery = validate_discovery_document(&base, issuer, document).expect("valid");
        assert!(discovery.revocation_endpoint.is_none());
    }

    #[test]
    fn discovery_validation_rejects_wrong_issuer() {
        let base = Url::parse("https://idm.example.com").expect("base");
        let issuer = "https://idm.example.com/oauth2/openid/kanidm-admin";
        let document = discovery_document(
            "https://evil.example.com/oauth2/openid/kanidm-admin",
            "https://idm.example.com",
        );
        let error = validate_discovery_document(&base, issuer, document).expect_err("wrong issuer");
        assert!(matches!(error, OidcError::InvalidResponse(_)), "{error:?}");
        assert!(error.to_string().contains("issuer"), "{error}");
    }

    #[test]
    fn discovery_validation_rejects_non_https_endpoints() {
        let base = Url::parse("https://idm.example.com").expect("base");
        let issuer = "https://idm.example.com/oauth2/openid/kanidm-admin";
        let document = DiscoveryDocument {
            issuer: Some(issuer.to_string()),
            authorization_endpoint: Some("https://idm.example.com/oauth2/authorise".to_string()),
            token_endpoint: Some("http://idm.example.com/oauth2/token".to_string()),
            jwks_uri: Some(
                "https://idm.example.com/oauth2/openid/kanidm-admin/public_key.jwk".to_string(),
            ),
            revocation_endpoint: None,
        };
        let error = validate_discovery_document(&base, issuer, document).expect_err("http token");
        assert!(error.to_string().contains("token_endpoint"), "{error}");
    }

    #[test]
    fn discovery_validation_rejects_cross_origin_endpoints() {
        let base = Url::parse("https://idm.example.com:8443").expect("base");
        let issuer = "https://idm.example.com:8443/oauth2/openid/kanidm-admin";
        for (key, value) in [
            (
                "authorization_endpoint",
                "https://evil.example.com/oauth2/authorise",
            ),
            ("token_endpoint", "https://idm.example.com/oauth2/token"),
            ("jwks_uri", "https://idm.example.com:9443/jwks"),
        ] {
            let mut document = discovery_document(issuer, "https://idm.example.com:8443");
            match key {
                "authorization_endpoint" => {
                    document.authorization_endpoint = Some(value.to_string())
                }
                "token_endpoint" => document.token_endpoint = Some(value.to_string()),
                "jwks_uri" => document.jwks_uri = Some(value.to_string()),
                _ => unreachable!(),
            }
            let error = validate_discovery_document(&base, issuer, document).expect_err(key);
            assert!(error.to_string().contains(key), "{key}: {error}");
        }
    }

    #[test]
    fn discovery_validation_rejects_missing_endpoints_and_credentials_in_urls() {
        let base = Url::parse("https://idm.example.com").expect("base");
        let issuer = "https://idm.example.com/oauth2/openid/kanidm-admin";

        let mut document = discovery_document(issuer, "https://idm.example.com");
        document.token_endpoint = None;
        let error = validate_discovery_document(&base, issuer, document).expect_err("no token");
        assert!(error.to_string().contains("token_endpoint"), "{error}");

        let mut document = discovery_document(issuer, "https://idm.example.com");
        document.revocation_endpoint =
            Some("https://user:pw@idm.example.com/oauth2/token/revoke".to_string());
        let error = validate_discovery_document(&base, issuer, document).expect_err("credentials");
        assert!(error.to_string().contains("revocation_endpoint"), "{error}");

        let mut document = discovery_document(issuer, "https://idm.example.com");
        document.jwks_uri = Some("https://idm.example.com/jwks#frag".to_string());
        let error = validate_discovery_document(&base, issuer, document).expect_err("fragment");
        assert!(error.to_string().contains("jwks_uri"), "{error}");

        let mut document = discovery_document(issuer, "https://idm.example.com");
        document.issuer = None;
        let error = validate_discovery_document(&base, issuer, document).expect_err("no issuer");
        assert!(error.to_string().contains("issuer"), "{error}");
    }

    #[test]
    fn public_types_are_send_and_sync() {
        // The provider goes into the shared axum state (`Arc<OidcProvider>`),
        // so it must be Send + Sync; the value types are cloned/moved across
        // handler awaits.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<OidcProvider>();
        assert_send_sync::<OidcError>();
        assert_send_sync::<OidcLogin>();
        assert_send_sync::<PkcePair>();
    }

    #[test]
    fn error_classification_marks_only_transport_ish_failures() {
        assert!(OidcError::Unreachable("x".into()).is_transport_failure());
        assert!(OidcError::InvalidResponse("x".into()).is_transport_failure());
        assert!(!OidcError::TokenRejected("x".into()).is_transport_failure());
        assert!(!OidcError::InvalidToken("x".into()).is_transport_failure());
    }

    fn test_http_client() -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("test client")
    }

    #[tokio::test]
    async fn authorization_url_contains_required_params_and_no_secret() {
        let mock = MockOidc::start().await;
        let provider = mock.provider();
        let url = provider
            .authorization_url("state-1", "nonce-1", "challenge-1", false)
            .await
            .expect("authorize url");
        let query: std::collections::HashMap<String, String> =
            url.query_pairs().into_owned().collect();
        assert_eq!(query.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(
            query.get("client_id").map(String::as_str),
            Some("kanidm-admin")
        );
        assert_eq!(
            query.get("redirect_uri").map(String::as_str),
            Some("http://localhost:4000/api/auth/oidc/callback")
        );
        assert_eq!(
            query.get("scope").map(String::as_str),
            Some("openid profile groups_name")
        );
        assert_eq!(query.get("state").map(String::as_str), Some("state-1"));
        assert_eq!(query.get("nonce").map(String::as_str), Some("nonce-1"));
        assert_eq!(
            query.get("code_challenge").map(String::as_str),
            Some("challenge-1")
        );
        assert_eq!(
            query.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert!(!query.contains_key("prompt"), "no prompt on a plain login");
        assert!(
            !url.as_str().contains("mock-client-secret"),
            "client secret must never appear in the authorize URL"
        );
        assert_eq!(url.origin().ascii_serialization(), mock.base_url());
    }

    #[tokio::test]
    async fn authorization_url_adds_prompt_login_for_step_up() {
        let mock = MockOidc::start().await;
        let provider = mock.provider();
        let url = provider
            .authorization_url("state-2", "nonce-2", "challenge-2", true)
            .await
            .expect("authorize url");
        let query: std::collections::HashMap<String, String> =
            url.query_pairs().into_owned().collect();
        assert_eq!(query.get("prompt").map(String::as_str), Some("login"));

        // The mock records the authorize request exactly as the browser
        // would send it, including the prompt parameter.
        mock.authorize(&url).await.expect("authorize redirect");
        let authorize_requests = mock.requests_to("/oauth2/authorise");
        assert_eq!(authorize_requests.len(), 1);
        assert_eq!(authorize_requests[0].method, "GET");
        assert_eq!(
            authorize_requests[0]
                .query
                .get("prompt")
                .map(String::as_str),
            Some("login")
        );
        assert_eq!(
            authorize_requests[0]
                .query
                .get("client_id")
                .map(String::as_str),
            Some("kanidm-admin")
        );
    }

    /// Drive a full authorize + code exchange and return the login. The
    /// PKCE verifier is kept local (mirrors what the app handlers do).
    async fn authorize_and_exchange(
        mock: &MockOidc,
        provider: &OidcProvider,
        nonce: &str,
    ) -> Result<OidcLogin, OidcError> {
        let pkce = generate_pkce();
        let authorize_url = provider
            .authorization_url("state-x", nonce, &pkce.challenge, false)
            .await
            .expect("authorize url");
        let location = mock
            .authorize(&authorize_url)
            .await
            .expect("authorize redirect");
        let parsed = Url::parse(&location).expect("redirect location");
        let code = parsed
            .query_pairs()
            .find(|(key, _)| key == "code")
            .map(|(_, value)| value.into_owned())
            .expect("code in redirect");
        provider.exchange_code(&code, &pkce.verifier, nonce).await
    }

    #[tokio::test]
    async fn code_exchange_succeeds_and_cleans_claims() {
        let mock = MockOidc::start_with(MockConfig {
            identity: MockIdentity {
                username: "idm_admin".to_string(),
                display_name: Some("Idm Admin".to_string()),
                email: Some("admin@example.com".to_string()),
                groups: vec![
                    "idm_admins".to_string(),
                    "idm_people_admins".to_string(),
                    // Short username carries no realm part: a realm-suffixed
                    // claim value is ignored (cannot match the admin gate).
                    "idm_people_admins@idm.example.com".to_string(),
                    "0f8e1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b".to_string(),
                ],
                auth_time: Some(1_700_000_000),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        let login = authorize_and_exchange(&mock, &provider, "nonce-ok")
            .await
            .expect("login");

        assert_eq!(login.username, "idm_admin");
        assert_eq!(login.display_name, "Idm Admin");
        assert_eq!(login.email.as_deref(), Some("admin@example.com"));
        assert_eq!(login.auth_time, Some(1_700_000_000));
        assert_eq!(
            login.groups,
            vec!["idm_admins".to_string(), "idm_people_admins".to_string()],
            "bare names kept, realm-suffixed value ignored without a username realm, UUID dropped"
        );
        assert!(provider.is_admin(&login.groups));
        assert!(provider.is_admin_group("IDM_ADMINS@idm.example.com"));
        assert!(!provider.is_admin(&["idm_people".to_string()]));
        assert!(
            login.refresh_token.is_some(),
            "confidential client gets a refresh token"
        );
        assert!(login.id_token_exp > now_unix());
        assert!(!format!("{login:?}").contains(login.refresh_token.as_deref().unwrap_or("")));

        // The token request used Basic auth and PKCE, and the mock saw it.
        let token_requests = mock.requests_to("/oauth2/token");
        assert_eq!(token_requests.len(), 1);
        assert_eq!(token_requests[0].method, "POST");
        assert_eq!(token_requests[0].basic_auth_ok, Some(true));
        assert_eq!(
            token_requests[0].form.get("grant_type").map(String::as_str),
            Some("authorization_code")
        );
        assert!(token_requests[0].form.contains_key("code_verifier"));
        assert_eq!(
            mock.request_count("/oauth2/openid/kanidm-admin/.well-known/openid-configuration"),
            1
        );
        assert_eq!(
            mock.request_count("/oauth2/openid/kanidm-admin/public_key.jwk"),
            1
        );
    }

    #[test]
    fn group_cleaning_uses_the_preferred_username_realm() {
        let clean = |groups: &[&str], username: &str| {
            let raw: Vec<String> = groups.iter().map(|group| group.to_string()).collect();
            clean_groups(&raw, username)
        };

        // Realm-suffixed value accepted when the username realm matches
        // (case-insensitive); the stored group name is the local part.
        assert_eq!(
            clean(&["idm_admins@localhost"], "idm_admin@localhost"),
            vec!["idm_admins"]
        );
        assert_eq!(
            clean(&["IDM_ADMINS@LOCALHOST"], "idm_admin@localhost"),
            vec!["IDM_ADMINS"]
        );
        // A foreign realm is rejected.
        assert!(clean(&["idm_admins@evil"], "idm_admin@localhost").is_empty());
        // Bare group names are accepted regardless of the username shape.
        assert_eq!(
            clean(&["idm_admins"], "idm_admin@localhost"),
            vec!["idm_admins"]
        );
        assert_eq!(clean(&["idm_admins"], "idm_admin"), vec!["idm_admins"]);
        // Short username (no realm): realm-suffixed values are ignored.
        assert!(clean(&["idm_admins@localhost"], "idm_admin").is_empty());
        // UUID-shaped values remain dropped, bare or realm-suffixed.
        assert!(clean(
            &[
                "0f8e1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b",
                "0f8e1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b@localhost",
            ],
            "idm_admin@localhost"
        )
        .is_empty());
        // Empty realm parts are not a match.
        assert!(clean(&["idm_admins@"], "idm_admin@localhost").is_empty());
        assert!(clean(&["idm_admins@localhost"], "idm_admin@").is_empty());
    }

    #[tokio::test]
    async fn code_exchange_requires_matching_realm_and_accepts_bare_names() {
        let mock = MockOidc::start_with(MockConfig {
            identity: MockIdentity {
                username: "idm_admin@idm.example.com".to_string(),
                groups: vec![
                    "idm_admins@IDM.EXAMPLE.COM".to_string(),
                    "idm_admins@evil.example.com".to_string(),
                    "idm_people_admins".to_string(),
                ],
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        let login = authorize_and_exchange(&mock, &provider, "nonce-realm")
            .await
            .expect("login");
        assert_eq!(login.username, "idm_admin@idm.example.com");
        assert_eq!(
            login.groups,
            vec!["idm_admins".to_string(), "idm_people_admins".to_string()],
            "matching realm stripped, foreign realm dropped, bare name kept"
        );
        assert!(provider.is_admin(&login.groups));
    }

    #[tokio::test]
    async fn a_changed_identity_is_used_for_the_next_login() {
        // Handler tests switch the identity through the mock handle (e.g.
        // to log in as a non-admin user or to drop admin membership
        // before a refresh).
        let mock = MockOidc::start().await;
        let provider = mock.provider();
        let admin_login = authorize_and_exchange(&mock, &provider, "nonce-1")
            .await
            .expect("admin login");
        assert!(provider.is_admin(&admin_login.groups));

        mock.set_identity(MockIdentity {
            username: "regular_user".to_string(),
            display_name: None,
            groups: vec!["idm_people".to_string()],
            ..Default::default()
        });
        let user_login = authorize_and_exchange(&mock, &provider, "nonce-2")
            .await
            .expect("user login");
        assert_eq!(user_login.username, "regular_user");
        assert_eq!(
            user_login.display_name, "regular_user",
            "name falls back to the username when the claim is absent"
        );
        assert_eq!(user_login.groups, vec!["idm_people".to_string()]);
        assert!(!provider.is_admin(&user_login.groups));

        // A refresh re-reads the current identity, so dropping admin
        // membership is visible on the next refresh.
        mock.set_identity(MockIdentity {
            groups: Vec::new(),
            ..Default::default()
        });
        let refreshed = provider
            .refresh(admin_login.refresh_token.as_deref().expect("refresh token"))
            .await
            .expect("refresh");
        assert!(!provider.is_admin(&refreshed.groups));

        // All three token-endpoint calls are recorded in arrival order.
        let token_requests: Vec<_> = mock
            .requests()
            .into_iter()
            .filter(|request| request.path == "/oauth2/token")
            .collect();
        assert_eq!(token_requests.len(), 3);
        assert_eq!(
            token_requests[2].form.get("grant_type").map(String::as_str),
            Some("refresh_token")
        );
    }

    #[tokio::test]
    async fn nonce_mode_can_be_switched_after_start() {
        let mock = MockOidc::start().await;
        let provider = mock.provider();
        authorize_and_exchange(&mock, &provider, "nonce-1")
            .await
            .expect("first login");
        mock.set_nonce_mode(NonceMode::Wrong);
        let error = authorize_and_exchange(&mock, &provider, "nonce-2")
            .await
            .expect_err("wrong nonce after switch");
        assert!(matches!(error, OidcError::InvalidToken(_)), "{error:?}");
    }

    #[tokio::test]
    async fn token_status_override_can_be_injected_and_cleared() {
        let mock = MockOidc::start().await;
        let provider = mock.provider();
        let login = authorize_and_exchange(&mock, &provider, "nonce")
            .await
            .expect("login");
        let refresh_token = login.refresh_token.clone().expect("refresh token");

        mock.set_token_status_override(Some(502));
        let error = provider
            .refresh(&refresh_token)
            .await
            .expect_err("injected 502");
        assert!(matches!(error, OidcError::Unreachable(_)), "{error:?}");
        assert!(error.is_transport_failure());

        mock.set_token_status_override(None);
        provider
            .refresh(&refresh_token)
            .await
            .expect("refresh works again once the failure is cleared");
    }

    #[tokio::test]
    async fn code_exchange_rejects_a_wrong_nonce() {
        let mock = MockOidc::start_with(MockConfig {
            nonce_mode: NonceMode::Wrong,
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        let error = authorize_and_exchange(&mock, &provider, "nonce-expected")
            .await
            .expect_err("nonce mismatch");
        assert!(matches!(error, OidcError::InvalidToken(_)), "{error:?}");
        assert!(error.to_string().contains("nonce"), "{error}");
        assert!(!error.is_transport_failure());
    }

    #[tokio::test]
    async fn code_exchange_rejects_a_missing_nonce() {
        let mock = MockOidc::start_with(MockConfig {
            nonce_mode: NonceMode::Omit,
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        let error = authorize_and_exchange(&mock, &provider, "nonce-expected")
            .await
            .expect_err("missing nonce");
        assert!(matches!(error, OidcError::InvalidToken(_)), "{error:?}");
        assert!(error.to_string().contains("nonce"), "{error}");
    }

    #[tokio::test]
    async fn code_exchange_rejects_a_wrong_audience() {
        let mock = MockOidc::start_with(MockConfig {
            audience_override: Some("some-other-client".to_string()),
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        let error = authorize_and_exchange(&mock, &provider, "nonce")
            .await
            .expect_err("wrong audience");
        assert!(matches!(error, OidcError::InvalidToken(_)), "{error:?}");
        assert!(error.to_string().contains("audience"), "{error}");
    }

    #[tokio::test]
    async fn code_exchange_rejects_a_wrong_azp_and_issuer() {
        let mock = MockOidc::start_with(MockConfig {
            azp_override: Some("other-client".to_string()),
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        let error = authorize_and_exchange(&mock, &provider, "nonce")
            .await
            .expect_err("wrong azp");
        assert!(matches!(error, OidcError::InvalidToken(_)), "{error:?}");
        assert!(error.to_string().contains("azp"), "{error}");

        let mock = MockOidc::start_with(MockConfig {
            id_token_issuer_override: Some(
                "https://evil.example.com/oauth2/openid/kanidm-admin".to_string(),
            ),
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        let error = authorize_and_exchange(&mock, &provider, "nonce")
            .await
            .expect_err("wrong issuer");
        assert!(matches!(error, OidcError::InvalidToken(_)), "{error:?}");
        assert!(error.to_string().contains("issuer"), "{error}");
    }

    #[tokio::test]
    async fn authorization_url_rejects_a_discovery_with_a_wrong_issuer() {
        let mock = MockOidc::start_with(MockConfig {
            discovery_issuer_override: Some(
                "https://evil.example.com/oauth2/openid/kanidm-admin".to_string(),
            ),
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        let error = provider
            .authorization_url("state", "nonce", "challenge", false)
            .await
            .expect_err("discovery issuer mismatch must fail discovery");
        assert!(matches!(error, OidcError::InvalidResponse(_)), "{error:?}");
        assert!(error.to_string().contains("issuer"), "{error}");
        assert!(error.is_transport_failure());
    }

    #[tokio::test]
    async fn code_exchange_rejects_an_expired_id_token() {
        let mock = MockOidc::start_with(MockConfig {
            id_token_ttl_secs: -120,
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        let error = authorize_and_exchange(&mock, &provider, "nonce")
            .await
            .expect_err("expired token");
        assert!(matches!(error, OidcError::InvalidToken(_)), "{error:?}");
        assert!(error.to_string().contains("expired"), "{error}");
    }

    #[tokio::test]
    async fn code_exchange_rejects_an_iat_too_far_in_the_future() {
        let mock = MockOidc::start_with(MockConfig {
            id_token_iat_offset_secs: 600,
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        let error = authorize_and_exchange(&mock, &provider, "nonce")
            .await
            .expect_err("future iat");
        assert!(matches!(error, OidcError::InvalidToken(_)), "{error:?}");
        assert!(error.to_string().contains("iat"), "{error}");
    }

    #[tokio::test]
    async fn code_exchange_accepts_a_short_lived_token_within_leeway() {
        // exp 10 s in the past is still inside the 30 s leeway, and iat
        // 30 s in the future is inside the 60 s future leeway.
        let mock = MockOidc::start_with(MockConfig {
            id_token_ttl_secs: -10,
            id_token_iat_offset_secs: 30,
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        authorize_and_exchange(&mock, &provider, "nonce")
            .await
            .expect("leeway should accept this token");
    }

    #[tokio::test]
    async fn code_exchange_rejects_a_bad_pkce_verifier() {
        let mock = MockOidc::start().await;
        let provider = mock.provider();
        let pkce = generate_pkce();
        let authorize_url = provider
            .authorization_url("state-x", "nonce", &pkce.challenge, false)
            .await
            .expect("authorize url");
        let location = mock
            .authorize(&authorize_url)
            .await
            .expect("authorize redirect");
        let parsed = Url::parse(&location).expect("redirect location");
        let code = parsed
            .query_pairs()
            .find(|(key, _)| key == "code")
            .map(|(_, value)| value.into_owned())
            .expect("code");
        let error = provider
            .exchange_code(
                &code,
                "wrong-verifier-wrong-verifier-wrong-verifier",
                "nonce",
            )
            .await
            .expect_err("pkce mismatch");
        assert!(matches!(error, OidcError::TokenRejected(_)), "{error:?}");
        assert!(!error.is_transport_failure());
    }

    #[tokio::test]
    async fn unknown_kid_triggers_one_jwks_refetch() {
        let mock = MockOidc::start().await;
        let provider = mock.provider();
        let jwks_path = "/oauth2/openid/kanidm-admin/public_key.jwk";

        // First login primes the JWKS cache with key #1.
        authorize_and_exchange(&mock, &provider, "nonce-1")
            .await
            .expect("first login");
        assert_eq!(mock.request_count(jwks_path), 1);

        // Rotate: the provider now signs with key #2 and only serves key #2.
        mock.rotate_key();
        let login = authorize_and_exchange(&mock, &provider, "nonce-2")
            .await
            .expect("second login after rotation");
        assert_eq!(login.username, "idm_admin");
        assert_eq!(
            mock.request_count(jwks_path),
            2,
            "the unknown kid must trigger exactly one JWKS refetch"
        );
    }

    #[tokio::test]
    async fn token_signed_by_an_unlisted_key_is_rejected() {
        let mock = MockOidc::start().await;
        let provider = mock.provider();
        authorize_and_exchange(&mock, &provider, "nonce-1")
            .await
            .expect("first login");
        let jwks_path = "/oauth2/openid/kanidm-admin/public_key.jwk";

        // Sign with a fresh key that is NOT published in the JWKS.
        mock.rotate_signing_key_only();
        let error = authorize_and_exchange(&mock, &provider, "nonce-2")
            .await
            .expect_err("unlisted key");
        assert!(matches!(error, OidcError::InvalidToken(_)), "{error:?}");
        assert!(
            error.to_string().contains("signature") || error.to_string().contains("JWKS"),
            "{error}"
        );
        assert!(!error.is_transport_failure());
        assert!(
            mock.request_count(jwks_path) >= 2,
            "cached JWKS must be retried at most once more"
        );
        assert!(mock.request_count(jwks_path) <= 3);
    }

    #[tokio::test]
    async fn refresh_succeeds_and_returns_rotated_refresh_token() {
        let mock = MockOidc::start().await;
        let provider = mock.provider();
        let login = authorize_and_exchange(&mock, &provider, "nonce")
            .await
            .expect("login");
        let refresh_token = login.refresh_token.clone().expect("refresh token");

        let refreshed = provider.refresh(&refresh_token).await.expect("refresh");
        assert_eq!(refreshed.username, "idm_admin");
        assert!(refreshed.id_token_exp > now_unix());
        let rotated = refreshed
            .refresh_token
            .clone()
            .expect("rotation returns a new refresh token");
        assert_ne!(rotated, refresh_token);

        let token_requests = mock.requests_to("/oauth2/token");
        let refresh_request = token_requests
            .iter()
            .find(|request| {
                request.form.get("grant_type").map(String::as_str) == Some("refresh_token")
            })
            .expect("refresh request recorded");
        assert_eq!(refresh_request.basic_auth_ok, Some(true));
        assert_eq!(
            refresh_request
                .form
                .get("refresh_token")
                .map(String::as_str),
            Some(refresh_token.as_str())
        );
    }

    #[tokio::test]
    async fn refresh_without_rotation_returns_no_new_refresh_token() {
        let mock = MockOidc::start_with(MockConfig {
            refresh_rotation: false,
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        let login = authorize_and_exchange(&mock, &provider, "nonce")
            .await
            .expect("login");
        let refresh_token = login.refresh_token.clone().expect("refresh token");
        let refreshed = provider.refresh(&refresh_token).await.expect("refresh");
        assert_eq!(
            refreshed.refresh_token, None,
            "caller keeps the old token when the provider does not rotate"
        );
    }

    #[tokio::test]
    async fn refresh_with_an_unknown_token_is_rejected() {
        let mock = MockOidc::start().await;
        let provider = mock.provider();
        let error = provider
            .refresh("not-a-valid-refresh-token")
            .await
            .expect_err("rejected refresh");
        assert!(matches!(error, OidcError::TokenRejected(_)), "{error:?}");
        assert!(!error.is_transport_failure());
        assert!(error.to_string().contains("400"), "{error}");
        assert!(
            !error.to_string().contains("not-a-valid-refresh-token"),
            "error must not echo the refresh token: {error}"
        );
    }

    #[tokio::test]
    async fn refresh_ignores_a_nonce_claim() {
        // The mock emits a stale `nonce` claim on refreshed ID tokens: a
        // refresh must not require (or compare) it.
        let mock = MockOidc::start_with(MockConfig {
            refresh_nonce_override: Some("stale-nonce-from-login".to_string()),
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        let login = authorize_and_exchange(&mock, &provider, "nonce")
            .await
            .expect("login");
        let refreshed = provider
            .refresh(login.refresh_token.as_deref().expect("refresh token"))
            .await
            .expect("refresh ignores the nonce claim");
        assert_eq!(refreshed.username, "idm_admin");
    }

    #[tokio::test]
    async fn revoke_posts_token_and_hint_with_basic_auth() {
        let mock = MockOidc::start().await;
        let provider = mock.provider();
        let login = authorize_and_exchange(&mock, &provider, "nonce")
            .await
            .expect("login");
        let refresh_token = login.refresh_token.clone().expect("refresh token");
        provider
            .revoke_refresh_token(&refresh_token)
            .await
            .expect("revoke ok");
        let revoke_requests = mock.requests_to("/oauth2/token/revoke");
        assert_eq!(revoke_requests.len(), 1);
        assert_eq!(revoke_requests[0].basic_auth_ok, Some(true));
        assert_eq!(
            revoke_requests[0].form.get("token").map(String::as_str),
            Some(refresh_token.as_str())
        );
        assert_eq!(
            revoke_requests[0]
                .form
                .get("token_type_hint")
                .map(String::as_str),
            Some("refresh_token")
        );
    }

    #[tokio::test]
    async fn revoke_is_a_no_op_without_a_revocation_endpoint() {
        let mock = MockOidc::start_with(MockConfig {
            include_revocation_endpoint: false,
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        provider
            .revoke_refresh_token("whatever")
            .await
            .expect("no endpoint means nothing to call");
        assert_eq!(mock.request_count("/oauth2/token/revoke"), 0);
    }

    #[tokio::test]
    async fn token_endpoint_4xx_is_a_protocol_rejection() {
        let mock = MockOidc::start_with(MockConfig {
            token_status_override: Some(400),
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        let error = provider.refresh("rt").await.expect_err("4xx");
        assert!(matches!(error, OidcError::TokenRejected(_)), "{error:?}");
        assert!(!error.is_transport_failure());
        assert!(error.to_string().contains("invalid_grant"), "{error}");
    }

    #[tokio::test]
    async fn token_endpoint_5xx_is_a_transport_failure() {
        let mock = MockOidc::start_with(MockConfig {
            token_status_override: Some(503),
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        let error = provider.refresh("rt").await.expect_err("5xx");
        assert!(matches!(error, OidcError::Unreachable(_)), "{error:?}");
        assert!(error.is_transport_failure());
    }

    #[tokio::test]
    async fn token_endpoint_malformed_200_is_an_invalid_response() {
        let mock = MockOidc::start_with(MockConfig {
            token_body_override: Some("not json at all".to_string()),
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        let error = provider.refresh("rt").await.expect_err("malformed");
        assert!(matches!(error, OidcError::InvalidResponse(_)), "{error:?}");
        assert!(
            error.is_transport_failure(),
            "a malformed 200 does not prove the grant was rejected"
        );
    }

    #[tokio::test]
    async fn token_response_without_id_token_is_an_invalid_response() {
        let mock = MockOidc::start_with(MockConfig {
            token_body_override: Some("{\"access_token\":\"at\"}".to_string()),
            ..Default::default()
        })
        .await;
        let provider = mock.provider();
        let error = provider.refresh("rt").await.expect_err("no id_token");
        assert!(matches!(error, OidcError::InvalidResponse(_)), "{error:?}");
        assert!(error.to_string().contains("id_token"), "{error}");
    }

    #[tokio::test]
    async fn unreachable_provider_is_a_transport_failure() {
        // Bind then immediately drop a listener: the port is (almost
        // certainly) closed, so the request is refused.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);
        let settings = MockConfig::default().oidc_settings();
        let provider =
            OidcProvider::with_parts(&format!("http://{addr}"), &settings, test_http_client())
                .expect("provider");
        let error = provider
            .refresh("rt")
            .await
            .expect_err("connection refused");
        assert!(matches!(error, OidcError::Unreachable(_)), "{error:?}");
        assert!(error.is_transport_failure());
    }

    #[test]
    fn with_parts_rejects_non_loopback_http_and_invalid_settings() {
        let settings = MockConfig::default().oidc_settings();
        let error =
            OidcProvider::with_parts("http://idm.example.com", &settings, test_http_client())
                .err()
                .expect("plain http base outside loopback must be rejected");
        assert!(error.contains("https"), "{error}");

        let mut invalid = settings.clone();
        invalid.client_id = String::new();
        let error = OidcProvider::with_parts("http://127.0.0.1:1", &invalid, test_http_client())
            .err()
            .expect("invalid [oidc] settings must be rejected");
        assert!(error.contains("[oidc] client_id"), "{error}");
    }

    #[test]
    fn new_requires_an_https_kanidm_url_and_valid_oidc_settings() {
        let oidc = MockConfig::default().oidc_settings();
        let kanidm = KanidmSettings {
            url: "http://idm.example.com:8443".to_string(),
            ca_path: None,
            verify_ca: true,
            api_token: SecretString::default(),
        };
        let error = OidcProvider::new(&kanidm, &oidc)
            .err()
            .expect("plain http [kanidm] url must be rejected");
        assert!(error.contains("[kanidm] url"), "{error}");

        let kanidm = KanidmSettings {
            url: "https://idm.example.com:8443".to_string(),
            ca_path: None,
            verify_ca: true,
            api_token: SecretString::default(),
        };
        let mut invalid = oidc.clone();
        invalid.redirect_uri = "http://admin.example.com/api/auth/oidc/callback".to_string();
        let error = OidcProvider::new(&kanidm, &invalid)
            .err()
            .expect("invalid [oidc] redirect_uri must be rejected");
        assert!(error.contains("[oidc] redirect_uri"), "{error}");

        let provider = OidcProvider::new(&kanidm, &oidc).expect("valid production provider");
        assert_eq!(
            provider.issuer(),
            "https://idm.example.com:8443/oauth2/openid/kanidm-admin"
        );
    }
}
