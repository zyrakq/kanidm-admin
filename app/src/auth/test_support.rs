// app/src/auth/test_support.rs
//
// Shared `#[cfg(test)]` helpers for handler, proxy, bulk, customization
// and status tests: a test `AppState` (dummy OIDC provider or a
// `MockOidc`), a session store pre-seeded with deterministic sessions
// (live write window, read-only, stale write window, expired) and helpers
// to seed additional sessions/pending logins.
//
// Tests that need the real OIDC protocol flow build the state from a
// `MockOidc` (auth::oidc::test_support) so the provider points at the
// loopback mock. Tests that only exercise session gating use the dummy
// provider, which never performs a network call for sessions whose
// `id_token_exp` is in the future.

use std::sync::Arc;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;

use super::oidc::OidcProvider;
use super::session::{now_unix, PendingLogin, Session, SessionStore, SessionUser};
use super::AppState;
use crate::proxy::forwarder::Forwarder;
use crate::settings::oidc::OidcSettings;
use crate::settings::secret::SecretString;

/// Configured service-account API token used by test AppStates so proxy
/// and bulk tests can assert the upstream bearer is this value (never the
/// session cookie value).
pub const TEST_API_TOKEN: &str = "test-kanidm-api-token";

/// Valid `[oidc]` settings for the dummy provider.
pub fn test_oidc_settings() -> OidcSettings {
    OidcSettings {
        client_id: "kanidm-admin".to_string(),
        client_secret: SecretString::from("test-client-secret"),
        redirect_uri: "http://localhost:4000/api/auth/oidc/callback".to_string(),
        ..Default::default()
    }
}

/// An OIDC provider that needs no running provider for sessions that do
/// not trigger a refresh (discovery is lazy). Never call it in a test
/// that expects a refresh unless the state was built from `MockOidc`.
pub fn dummy_provider() -> OidcProvider {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .expect("test HTTP client");
    OidcProvider::with_parts("https://kanidm.example.com", &test_oidc_settings(), http)
        .expect("dummy OIDC provider builds")
}

fn token_with_fill(seed: u8) -> String {
    URL_SAFE_NO_PAD.encode([seed; 32])
}

/// Deterministic 43-character session ids used by the shared seeded
/// store. They are valid random-token shapes so the strict cookie parser
/// accepts them.
pub fn live_write_session_id() -> String {
    token_with_fill(0x11)
}

pub fn read_only_session_id() -> String {
    token_with_fill(0x22)
}

pub fn stale_write_session_id() -> String {
    token_with_fill(0x33)
}

pub fn expired_session_id() -> String {
    token_with_fill(0x44)
}

/// `Cookie` header value carrying a session id.
pub fn session_cookie(session_id: &str) -> String {
    format!("{}={session_id}", super::cookie::SESSION_COOKIE_NAME)
}

/// Standard admin test user session: live write window (+10 min),
/// active for an hour, ID token valid for 15 minutes, no refresh token.
pub fn admin_session(now: i64) -> Session {
    Session {
        user: SessionUser {
            id: "0f8e1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b".to_string(),
            username: "idm_admin".to_string(),
            display_name: "Idm Admin".to_string(),
            email: None,
        },
        groups: vec!["idm_admins".to_string()],
        write_until: Some(now + 600),
        session_expires_at: now + 3_600,
        refresh_token: None,
        id_token_exp: now + 900,
        created_at: now,
        last_seen: now,
    }
}

/// A session store pre-seeded with the four standard test sessions.
/// Insert order matters: the expired entry is inserted last so the
/// insertion-time prune does not drop it before a test can exercise the
/// expiry path.
pub fn default_session_store() -> Arc<SessionStore> {
    let now = now_unix();
    let store = Arc::new(SessionStore::new());

    let mut live = admin_session(now);
    live.write_until = Some(now + 600);
    store.insert(live_write_session_id(), live);

    let mut read_only = admin_session(now);
    read_only.write_until = None;
    store.insert(read_only_session_id(), read_only);

    let mut stale = admin_session(now);
    stale.write_until = Some(now - 300);
    store.insert(stale_write_session_id(), stale);

    let mut expired = admin_session(now);
    expired.write_until = Some(now - 600);
    expired.session_expires_at = now - 300;
    expired.id_token_exp = now - 400;
    store.insert(expired_session_id(), expired);

    store
}

/// AppState with a dummy OIDC provider and the shared seeded session
/// store (for proxy/bulk/customization/status-style tests).
pub fn app_state_with_forwarder(forwarder: Arc<dyn Forwarder>) -> AppState {
    AppState::for_test(
        dummy_provider(),
        test_oidc_settings(),
        forwarder,
        TEST_API_TOKEN,
        default_session_store(),
    )
}

/// AppState wired to a `MockOidc` provider with an empty session store
/// (handler tests seed sessions as needed).
pub fn app_state_for_mock(
    mock: &super::oidc::test_support::MockOidc,
    forwarder: Arc<dyn Forwarder>,
) -> AppState {
    app_state_for_mock_with_sessions(mock, forwarder, Arc::new(SessionStore::new()))
}

/// AppState wired to a `MockOidc` provider with a caller-supplied store.
pub fn app_state_for_mock_with_sessions(
    mock: &super::oidc::test_support::MockOidc,
    forwarder: Arc<dyn Forwarder>,
    sessions: Arc<SessionStore>,
) -> AppState {
    AppState::for_test(
        mock.provider(),
        mock.oidc_settings(),
        forwarder,
        TEST_API_TOKEN,
        sessions,
    )
}

/// Seed a session under a fresh random id and return that id.
pub fn seed_session(state: &AppState, session: Session) -> String {
    let id = super::oidc::random_token();
    state.sessions.insert(id.clone(), session);
    id
}

/// Seed a pending login under a fresh random state and return the state.
pub fn seed_pending(state: &AppState, pending: PendingLogin) -> String {
    let state_token = super::oidc::random_token();
    state.pending.insert(state_token.clone(), pending);
    state_token
}
