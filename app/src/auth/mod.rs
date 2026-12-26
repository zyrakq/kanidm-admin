// app/src/auth/mod.rs
//
// OIDC authentication state and the session proxy endpoints.
//
// Identity comes from the Kanidm OIDC provider (authorization code +
// PKCE, ID token validated by `oidc`). The browser only ever holds an
// opaque random session id in an HttpOnly `__Host-` cookie; the user's
// claims, groups, refresh token and recent-authentication window live
// server-side in `session::SessionStore`. Proxied Kanidm `/v1` API calls
// authenticate with the configured service-account API token (Kanidm does
// not accept OAuth2 access tokens on `/v1`), never with the session
// cookie value and never with the OIDC refresh token.

pub mod cookie;
pub mod error;
pub mod handlers;
pub mod oidc;
pub mod ops;
pub mod profile;
pub mod ratelimit;
pub mod session;

#[cfg(test)]
pub mod test_support;

use std::sync::Arc;

use crate::proxy::forwarder::{Forwarder, ReqwestForwarder};
use crate::settings::kanidm::KanidmSettings;
use crate::settings::oidc::OidcSettings;
use crate::settings::secret::SecretString;

/// Shared axum state for the auth endpoints, proxy, bulk delete,
/// customization management and status:
/// - the OIDC protocol client and the validated `[oidc]` settings;
/// - the in-memory session store and pending-login store;
/// - the proxy forwarder (upstream calls authenticate with `api_token`);
/// - the process-wide auth rate limiter;
/// - the configured Kanidm service-account API token (secret);
/// - an async mutex that serializes ID-token refreshes.
#[derive(Clone)]
pub struct AppState {
    pub oidc: Arc<oidc::OidcProvider>,
    pub oidc_settings: Arc<OidcSettings>,
    pub sessions: Arc<session::SessionStore>,
    pub pending: Arc<session::PendingLogins>,
    pub proxy: Arc<dyn Forwarder>,
    /// Shared across every request so the rate-limit buckets persist for
    /// the process lifetime.
    pub(crate) rate_limit: Arc<ratelimit::AuthRateLimiter>,
    /// Kanidm API token for the dedicated service account (`[kanidm]
    /// api_token`). Secret: only exposed when attaching the upstream
    /// `Authorization: Bearer` header.
    pub api_token: SecretString,
    /// Serializes refresh-token grants across requests (the refresh token
    /// rotates; two concurrent refreshes with the same token would make
    /// one fail with `invalid_grant`).
    pub(crate) refresh_lock: Arc<tokio::sync::Mutex<()>>,
}

impl AppState {
    /// Test constructor: no real Kanidm configuration is required. The
    /// provider may point at a `MockOidc` loopback server; sessions are
    /// seeded directly into the supplied store by tests.
    #[cfg(test)]
    pub(crate) fn for_test(
        oidc: oidc::OidcProvider,
        oidc_settings: OidcSettings,
        proxy: Arc<dyn Forwarder>,
        api_token: &str,
        sessions: Arc<session::SessionStore>,
    ) -> Self {
        Self {
            oidc: Arc::new(oidc),
            oidc_settings: Arc::new(oidc_settings),
            sessions,
            pending: Arc::new(session::PendingLogins::new()),
            proxy,
            rate_limit: Arc::new(ratelimit::AuthRateLimiter::new()),
            api_token: SecretString::from(api_token),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }
}

/// Build the application state from the effective `[kanidm]` and `[oidc]`
/// settings; called once in main so a broken configuration fails fast at
/// startup with a clear message.
///
/// Validation performed here (no network calls; OIDC discovery and JWKS
/// are fetched lazily on first use):
/// - `[oidc]` must pass `OidcSettings::validate()` (names the bad key);
/// - `[kanidm] api_token` must be non-empty — the app calls `/v1` with a
///   service-account API token because Kanidm does not accept OAuth2
///   access tokens there;
/// - the Kanidm URL must be https and all clients (OIDC provider, proxy
///   forwarder) build with the configured CA/TLS options.
pub fn app_state_from_settings(
    kanidm: &KanidmSettings,
    oidc: &OidcSettings,
) -> Result<AppState, Box<dyn std::error::Error + Send + Sync>> {
    oidc.validate()
        .map_err(|message| -> Box<dyn std::error::Error + Send + Sync> {
            format!("OIDC configuration error: {message}").into()
        })?;
    if kanidm.api_token.is_empty() {
        return Err(
            "[kanidm] api_token is required and must not be empty: the app authorizes /v1 API calls with a Kanidm service-account API token (the OAuth2 access token is not accepted there). Set it in appsettings or via APP_KANIDM__API_TOKEN."
                .into(),
        );
    }
    let provider = oidc::OidcProvider::new(kanidm, oidc).map_err(
        |message| -> Box<dyn std::error::Error + Send + Sync> {
            format!("OIDC client configuration error: {message}").into()
        },
    )?;
    let forwarder = ReqwestForwarder::from_settings(kanidm).map_err(
        |error| -> Box<dyn std::error::Error + Send + Sync> {
            format!("Kanidm proxy configuration error: {error}").into()
        },
    )?;
    Ok(AppState {
        oidc: Arc::new(provider),
        oidc_settings: Arc::new(oidc.clone()),
        sessions: Arc::new(session::SessionStore::new()),
        pending: Arc::new(session::PendingLogins::new()),
        proxy: Arc::new(forwarder),
        rate_limit: Arc::new(ratelimit::AuthRateLimiter::new()),
        api_token: kanidm.api_token.clone(),
        refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::test_support as ts;

    fn kanidm_settings(api_token: &str) -> KanidmSettings {
        KanidmSettings {
            url: "https://kanidm.invalid".to_string(),
            ca_path: None,
            verify_ca: true,
            api_token: SecretString::from(api_token),
        }
    }

    #[test]
    fn app_state_from_settings_requires_valid_oidc_settings() {
        // Default OidcSettings has an empty client_id, so startup fails
        // with a message naming the offending `[oidc]` key.
        let error = app_state_from_settings(&kanidm_settings("token"), &OidcSettings::default())
            .err()
            .expect("empty [oidc] must fail startup");
        let message = error.to_string();
        assert!(
            message.contains("[oidc]") && message.contains("client_id"),
            "message: {message}"
        );
    }

    #[test]
    fn app_state_from_settings_requires_non_empty_api_token() {
        let oidc = ts::test_oidc_settings();
        let error = app_state_from_settings(&kanidm_settings(""), &oidc)
            .err()
            .expect("empty api_token must fail startup");
        let message = error.to_string();
        assert!(
            message.contains("[kanidm] api_token"),
            "message must name the setting: {message}"
        );
        // The message must not echo any secret value.
        assert!(!message.contains("test-client-secret"), "{message}");
    }

    #[test]
    fn app_state_from_settings_builds_without_network_access() {
        // `.invalid` is a reserved TLD that never resolves; building the
        // state must succeed because discovery/JWKS are fetched lazily.
        let oidc = ts::test_oidc_settings();
        let state = app_state_from_settings(&kanidm_settings("secret-token"), &oidc)
            .expect("valid settings build");
        assert!(state.sessions.is_empty());
        assert!(state.pending.is_empty());
        assert_eq!(state.api_token.expose(), "secret-token");
        assert_eq!(state.oidc_settings.client_id, "kanidm-admin");
        // Debug output of the stored API token never leaks the secret.
        let rendered = format!("{:?}", state.api_token);
        assert!(!rendered.contains("secret-token"), "{rendered}");
    }
}
