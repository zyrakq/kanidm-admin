// app/src/auth/session.rs
//
// Server-side session state for OIDC sign-in.
//
// Why a session store instead of a browser token: identity comes from the
// OIDC ID token, but Kanidm's `/v1` REST API does not accept OAuth2 access
// tokens, so proxied API calls use the configured service-account API
// token while the user's authorization (admin group + recent
// re-authentication window) is enforced from this server-side session.
// The OIDC refresh token therefore never leaves the server: the browser
// only carries an opaque random session id in an HttpOnly `__Host-`
// cookie, and every lookup maps it to the stored claims.
//
// Security invariants implemented here:
// - session ids are 43-character random tokens; a malformed/duplicate
//   cookie never resolves to a session;
// - sessions expire absolutely (`session_expires_at`); the ID token is
//   refreshed via the refresh-token grant shortly before it expires, and
//   a protocol rejection invalidates the session while a transport
//   failure keeps it until the absolute cap;
// - the admin group gate is re-evaluated on every refresh;
// - refresh operations are serialized with an async mutex, and the
//   in-memory store lock is never held across an `.await`;
// - pending logins (state + nonce + PKCE verifier + return_to + popup)
//   are one-shot, TTL-bounded and consumed by the callback.
//
// All maps are bounded so an attacker cannot grow process memory without
// limit. Cleanup is lazy (on insert/lookup) and evicts expired entries
// first, then entries that will expire soonest (sessions) / are oldest
// (pending logins).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::SystemTime;

use axum::http::{header, HeaderMap};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use super::cookie::{build_clear_cookie, extract_session_token};
use super::error::ApiError;
use super::oidc::{decode_random_token, OidcLogin};
use super::AppState;
use crate::settings::oidc::OidcSettings;

/// Hard cap on stored sessions.
pub const MAX_SESSIONS: usize = 10_000;

/// Hard cap on in-flight pending logins (login + reauth starts).
pub const MAX_PENDING_LOGINS: usize = 4096;

/// Lifetime of a pending login entry in seconds (matches the state
/// cookie's Max-Age).
pub const PENDING_LOGIN_TTL_SECS: i64 = 600;

/// Refresh the ID token this many seconds before its `exp` claim.
pub const ID_TOKEN_REFRESH_LEEWAY_SECS: i64 = 30;

/// Current Unix time in seconds.
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Comparison without early exit, for secrets/state tokens of equal
/// length. Length differences are not secret (both sides are 32 bytes
/// after decoding).
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        difference |= a ^ b;
    }
    difference == 0
}

/// True when `value` is a well-formed random token (43 base64url
/// characters decoding to 32 bytes).
pub fn is_valid_state_token(value: &str) -> bool {
    matches!(decode_random_token(value), Ok(bytes) if bytes.len() == 32)
}

/// Constant-time check that the state cookie matches the query state and
/// that both are 32-byte random tokens.
pub fn state_matches(query_state: &str, cookie_state: &str) -> bool {
    let (Ok(query_bytes), Ok(cookie_bytes)) = (
        decode_random_token(query_state),
        decode_random_token(cookie_state),
    ) else {
        return false;
    };
    if query_bytes.len() != 32 || cookie_bytes.len() != 32 {
        return false;
    }
    constant_time_eq(&query_bytes, &cookie_bytes)
}

/// The user projection returned by `/api/auth/session` and
/// `/api/auth/profile` and stored in the session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUser {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub email: Option<String>,
}

/// One signed-in user's server-side session. The refresh token is a
/// secret: `Debug` redacts it.
#[derive(Clone)]
pub struct Session {
    pub user: SessionUser,
    /// Group names from the ID token `groups` claim (cleaned by the OIDC
    /// client: realm suffix stripped, UUID-shaped values dropped).
    pub groups: Vec<String>,
    /// Epoch seconds until which writes are allowed
    /// (`min(auth_time, now) + write_window_secs`; a future `auth_time` is
    /// clamped to now so clock skew cannot extend the window), `None` when
    /// the ID token had no `auth_time` (no write window).
    pub write_until: Option<i64>,
    /// Absolute session expiry (login time + `session_max_age_secs`).
    pub session_expires_at: i64,
    /// OIDC refresh token; server-side only, never sent to the browser.
    pub refresh_token: Option<String>,
    /// ID token `exp` (epoch seconds); drives the refresh trigger.
    pub id_token_exp: i64,
    pub created_at: i64,
    pub last_seen: i64,
}

impl Session {
    /// True while the absolute session lifetime has not elapsed.
    pub fn is_active(&self, now: i64) -> bool {
        now < self.session_expires_at
    }

    /// True while recent re-authentication still permits writes.
    pub fn write_privilege(&self, now: i64) -> bool {
        self.write_until.map(|until| now < until).unwrap_or(false)
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Session")
            .field("user", &self.user)
            .field("groups", &self.groups)
            .field("write_until", &self.write_until)
            .field("session_expires_at", &self.session_expires_at)
            // Never print the refresh token.
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "***"))
            .field("id_token_exp", &self.id_token_exp)
            .field("created_at", &self.created_at)
            .field("last_seen", &self.last_seen)
            .finish()
    }
}

/// Build a session from a successful code exchange or refresh.
///
/// `write_until` is `min(auth_time, now) + write_window_secs` (`None` when
/// the ID token had no `auth_time`): clamping a future `auth_time` to
/// `now` means provider clock skew ahead of this app cannot extend the
/// write window. `session_expires_at` is an absolute cap from the login
/// instant, unaffected by refreshes.
pub fn session_from_login(login: &OidcLogin, now: i64, oidc: &OidcSettings) -> Session {
    Session {
        user: SessionUser {
            id: login.user_id.clone(),
            username: login.username.clone(),
            display_name: login.display_name.clone(),
            email: login.email.clone(),
        },
        groups: login.groups.clone(),
        write_until: login.auth_time.map(|auth_time| {
            auth_time
                .min(now)
                .saturating_add(oidc.write_window_secs as i64)
        }),
        session_expires_at: now.saturating_add(oidc.session_max_age_secs as i64),
        refresh_token: login.refresh_token.clone(),
        id_token_exp: login.id_token_exp,
        created_at: now,
        last_seen: now,
    }
}

/// In-memory session store keyed by opaque session id.
///
/// `std::sync::Mutex` guards a map of plain data; every method locks,
/// clones/inserts and releases. No lock is ever held across an `.await`
/// (callers copy the `Session` out and write updates back).
pub struct SessionStore {
    inner: Mutex<HashMap<String, Session>>,
}

impl Default for SessionStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Session>> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Insert a session. When the store is at its cap, expired sessions
    /// are pruned first; if it is still full the session expiring soonest
    /// is evicted (bounded memory without logging everyone out at once).
    pub fn insert(&self, id: String, session: Session) {
        let now = now_unix();
        let mut map = self.lock();
        if !map.contains_key(&id) && map.len() >= MAX_SESSIONS {
            map.retain(|_, stored| stored.is_active(now));
            if map.len() >= MAX_SESSIONS {
                if let Some(victim) = map
                    .iter()
                    .min_by_key(|(_, stored)| stored.session_expires_at)
                    .map(|(key, _)| key.clone())
                {
                    map.remove(&victim);
                }
            }
        }
        map.insert(id, session);
    }

    /// Clone the session for `id`, if present.
    pub fn get(&self, id: &str) -> Option<Session> {
        self.lock().get(id).cloned()
    }

    /// Remove and return the session for `id`, if present.
    pub fn remove(&self, id: &str) -> Option<Session> {
        self.lock().remove(id)
    }

    /// Replace an existing session's data. Returns `false` when the id
    /// is no longer present (a concurrent expiry/logout won; the caller
    /// must not resurrect the session).
    ///
    /// Whole-record write: only the refresh path (serialized by
    /// `state.refresh_lock`) may use this. Non-refreshing requests must
    /// use [`SessionStore::touch_last_seen`] so a stale clone cannot
    /// clobber a concurrent refresh's groups/refresh token.
    pub fn update(&self, id: &str, session: Session) -> bool {
        let mut map = self.lock();
        if let Some(slot) = map.get_mut(id) {
            *slot = session;
            true
        } else {
            false
        }
    }

    /// Update only `last_seen` for an existing session under the store
    /// lock and return the updated clone (`None` when the id is gone).
    ///
    /// Field-scoped so the non-refreshing request path cannot overwrite a
    /// concurrent refresh's rotated refresh token, refreshed groups or
    /// `write_until` with a stale whole-record copy.
    pub fn touch_last_seen(&self, id: &str, now: i64) -> Option<Session> {
        let mut map = self.lock();
        let session = map.get_mut(id)?;
        session.last_seen = now;
        Some(session.clone())
    }

    // Introspection used by tests and future observability; the request
    // path looks sessions up by id instead.
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One in-flight OIDC flow created by `/api/auth/login` or
/// `/api/auth/reauth` and consumed by the callback.
#[derive(Debug, Clone)]
pub struct PendingLogin {
    /// OIDC `nonce` bound into the ID token at the code exchange.
    pub nonce: String,
    /// PKCE S256 verifier; server-side only.
    pub code_verifier: String,
    /// Validated local path to return to after a non-popup login.
    pub return_to: String,
    /// Popup step-up flow: finish at `/reauth-complete` and ignore
    /// `return_to`.
    pub popup: bool,
    /// Step-up flow: authorize with `prompt=login`.
    pub prompt_login: bool,
    /// Session id that started a step-up (`/api/auth/reauth`), removed
    /// when the callback creates the replacement session so the old
    /// server-side session does not stay valid. `None` for a normal login.
    pub parent_session_id: Option<String>,
    pub created_at: i64,
}

impl PendingLogin {
    fn is_expired(&self, now: i64) -> bool {
        now.saturating_sub(self.created_at) > PENDING_LOGIN_TTL_SECS
    }
}

/// In-memory one-shot store of pending logins keyed by OIDC `state`.
pub struct PendingLogins {
    inner: Mutex<HashMap<String, PendingLogin>>,
}

impl Default for PendingLogins {
    fn default() -> Self {
        Self::new()
    }
}

impl PendingLogins {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, PendingLogin>> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Insert a pending login. At the cap, expired entries are pruned
    /// first, then the oldest entry is evicted.
    pub fn insert(&self, state: String, pending: PendingLogin) {
        let now = now_unix();
        let mut map = self.lock();
        if !map.contains_key(&state) && map.len() >= MAX_PENDING_LOGINS {
            map.retain(|_, stored| !stored.is_expired(now));
            if map.len() >= MAX_PENDING_LOGINS {
                if let Some(victim) = map
                    .iter()
                    .min_by_key(|(_, stored)| stored.created_at)
                    .map(|(key, _)| key.clone())
                {
                    map.remove(&victim);
                }
            }
        }
        map.insert(state, pending);
    }

    /// Consume the pending entry for `state` (one-shot). Expired entries
    /// are removed and reported as `None`.
    pub fn take(&self, state: &str) -> Option<PendingLogin> {
        let now = now_unix();
        let pending = self.lock().remove(state)?;
        if pending.is_expired(now) {
            None
        } else {
            Some(pending)
        }
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    // Kept alongside `len` for the usual collection API; the handlers
    // use `take`/`len` directly.
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Extract the session id from the request's `Cookie` header (strict).
pub fn session_id_from_headers(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(extract_session_token)
        .map(str::to_string)
}

/// 401 envelope that also clears the stale session cookie. Every caller
/// that rejects a request because the session is gone uses this so the
/// browser drops the cookie it can no longer use.
pub fn clear_cookie_error_response(error: ApiError) -> Response {
    (
        error.code.status(),
        [(header::SET_COOKIE, build_clear_cookie())],
        Json(error.body()),
    )
        .into_response()
}

/// Load the session for the request, refreshing the ID token when it is
/// about to expire.
///
/// Failure semantics (all failures are `ApiError::session_expired`; the
/// caller attaches the cookie clear via [`clear_cookie_error_response`]):
/// - no/!malformed cookie, unknown session, or `now >=
///   session_expires_at`: the session is removed and the request is
///   unauthenticated;
/// - ID token expiring soon with a refresh token: refresh is serialized
///   by `state.refresh_lock`; after acquiring the lock the session is
///   re-read so a concurrent refresh is reused. On success the user,
///   groups, `id_token_exp`, rotated refresh token and `write_until`
///   (recomputed from the new `auth_time`, clamped to `now`) are updated,
///   keeping the absolute `session_expires_at`. The refreshed ID token
///   `sub` must equal the stored `user.id` (a different identity
///   invalidates the session), and the admin gate is re-checked: a user
///   who left the admin group is signed out.
/// - non-refreshing requests only update `last_seen` (`touch_last_seen`),
///   never the whole record, so they cannot clobber a concurrent refresh.
/// - refresh protocol rejection / invalid token: remove session -> 401;
/// - refresh transport failure (`Unreachable`/`InvalidResponse`): keep
///   the stored session and claims until the absolute cap; the next
///   request retries.
pub async fn load_session(state: &AppState, headers: &HeaderMap) -> Result<Session, ApiError> {
    let Some(session_id) = session_id_from_headers(headers) else {
        return Err(ApiError::session_expired());
    };

    let session = state
        .sessions
        .get(&session_id)
        .ok_or_else(ApiError::session_expired)?;

    let now = now_unix();
    if !session.is_active(now) {
        state.sessions.remove(&session_id);
        return Err(ApiError::session_expired());
    }

    let needs_refresh = session.refresh_token.is_some()
        && now
            >= session
                .id_token_exp
                .saturating_sub(ID_TOKEN_REFRESH_LEEWAY_SECS);

    if needs_refresh {
        // Serialize refreshes: two concurrent requests must not both
        // spend the same rotating refresh token. The guard is async; the
        // session store's mutex is only held inside its own methods.
        let _refresh_guard = state.refresh_lock.lock().await;

        // Re-read after acquiring the lock: another request may have
        // refreshed (or logged out) while we waited.
        let Some(current) = state.sessions.get(&session_id) else {
            return Err(ApiError::session_expired());
        };
        let now = now_unix();
        if !current.is_active(now) {
            state.sessions.remove(&session_id);
            return Err(ApiError::session_expired());
        }

        let stale = now
            >= current
                .id_token_exp
                .saturating_sub(ID_TOKEN_REFRESH_LEEWAY_SECS);
        if stale {
            if let Some(refresh_token) = current.refresh_token.clone() {
                match state.oidc.refresh(&refresh_token).await {
                    Ok(login) => {
                        // OIDC security BCP: the `sub` of a refreshed ID
                        // token must equal the session user. A different
                        // identity means the grant is not the one this
                        // session was created for; invalidate the session
                        // instead of silently converting it.
                        if login.user_id != current.user.id {
                            tracing::warn!(
                                "OIDC refresh: ID token sub does not match the session user; invalidating session"
                            );
                            state.sessions.remove(&session_id);
                            return Err(ApiError::session_expired());
                        }
                        if !state.oidc.is_admin(&login.groups) {
                            tracing::warn!(
                                "OIDC refresh: user is no longer in an admin group; invalidating session"
                            );
                            state.sessions.remove(&session_id);
                            return Err(ApiError::session_expired());
                        }
                        let mut updated = current;
                        updated.user = SessionUser {
                            id: login.user_id,
                            username: login.username,
                            display_name: login.display_name,
                            email: login.email,
                        };
                        updated.groups = login.groups;
                        updated.id_token_exp = login.id_token_exp;
                        // Rotation: keep the old token when the provider
                        // did not return a new one.
                        if login.refresh_token.is_some() {
                            updated.refresh_token = login.refresh_token;
                        }
                        // Clamp a future `auth_time` to now (N11): provider
                        // clock skew ahead of this app must not extend the
                        // write window.
                        updated.write_until = login.auth_time.map(|auth_time| {
                            auth_time
                                .min(now)
                                .saturating_add(state.oidc_settings.write_window_secs as i64)
                        });
                        updated.last_seen = now;
                        // Whole-record write is safe here: it runs under
                        // the global refresh lock, so no other refresh can
                        // interleave. A concurrent non-refreshing request
                        // only calls `touch_last_seen`, which cannot
                        // clobber this record.
                        state.sessions.update(&session_id, updated.clone());
                    }
                    Err(error) if error.is_transport_failure() => {
                        // Kanidm unreachable/5xx/malformed: the stored
                        // claims stay valid until the absolute session cap
                        // and the next request retries the refresh.
                        tracing::warn!(
                            "OIDC token refresh failed transiently; keeping session until its absolute expiry: {error}"
                        );
                    }
                    Err(error) => {
                        // Protocol rejection (invalid_grant/4xx) or an
                        // invalid ID token: the session cannot be trusted.
                        tracing::warn!(
                            "OIDC token refresh rejected; invalidating session: {error}"
                        );
                        state.sessions.remove(&session_id);
                        return Err(ApiError::session_expired());
                    }
                }
            }
        }
    }

    let now = now_unix();
    // Non-refreshing path: update only `last_seen` under the store lock so
    // a stale clone of this request can never overwrite a concurrent
    // refresh's rotated refresh token, refreshed groups or `write_until`.
    // `None` means the session vanished concurrently (logout) -> 401.
    let Some(touched) = state.sessions.touch_last_seen(&session_id, now) else {
        return Err(ApiError::session_expired());
    };
    Ok(touched)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_session(now: i64, write_until: Option<i64>, expires_at: i64) -> Session {
        Session {
            user: SessionUser {
                id: "0f8e1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b".to_string(),
                username: "idm_admin".to_string(),
                display_name: "Idm Admin".to_string(),
                email: None,
            },
            groups: vec!["idm_admins".to_string()],
            write_until,
            session_expires_at: expires_at,
            refresh_token: Some("refresh-secret".to_string()),
            id_token_exp: now + 900,
            created_at: now,
            last_seen: now,
        }
    }

    fn state_token(seed: u8) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([seed; 32])
    }

    #[test]
    fn session_activity_and_write_window() {
        let now = 1_000;
        let session = test_session(now, Some(1_600), 4_600);
        assert!(session.is_active(now));
        assert!(session.is_active(4_599));
        assert!(!session.is_active(4_600));
        assert!(session.write_privilege(now));
        assert!(session.write_privilege(1_599));
        assert!(!session.write_privilege(1_600));

        let no_window = test_session(now, None, 4_600);
        assert!(!no_window.write_privilege(now));
    }

    #[test]
    fn session_debug_redacts_refresh_token() {
        let rendered = format!("{:?}", test_session(1_000, Some(1_600), 4_600));
        assert!(!rendered.contains("refresh-secret"), "{rendered}");
        assert!(rendered.contains("***"), "{rendered}");
    }

    #[test]
    fn session_store_insert_get_remove_update() {
        let store = SessionStore::new();
        let now = now_unix();
        let id = "a".repeat(43);
        store.insert(id.clone(), test_session(now, Some(now + 600), now + 3600));
        assert_eq!(store.len(), 1);
        let mut loaded = store.get(&id).expect("session present");
        loaded.groups.push("extra".into());
        // get returns a clone: mutating it does not change the store.
        assert_eq!(store.get(&id).expect("still present").groups.len(), 1);

        let mut updated = loaded.clone();
        updated.write_until = None;
        assert!(store.update(&id, updated));
        assert_eq!(store.get(&id).expect("present").write_until, None);
        assert!(!store.update("missing-id", test_session(now, None, now + 1)));

        assert!(store.remove(&id).is_some());
        assert!(store.remove(&id).is_none());
        assert!(store.is_empty());
        assert!(store.get(&id).is_none());
    }

    #[test]
    fn touch_last_seen_updates_only_last_seen_and_returns_the_clone() {
        let store = SessionStore::new();
        let now = now_unix();
        let id = "t".repeat(43);
        let mut original = test_session(now, Some(now + 600), now + 3600);
        original.groups = vec!["idm_admins".to_string()];
        original.refresh_token = Some("rotated-refresh-token".to_string());
        store.insert(id.clone(), original.clone());

        let touched = store
            .touch_last_seen(&id, now + 5)
            .expect("existing session touched");
        assert_eq!(touched.last_seen, now + 5);
        assert_eq!(touched.groups, original.groups);
        assert_eq!(touched.refresh_token, original.refresh_token);
        assert_eq!(touched.write_until, original.write_until);
        assert_eq!(touched.id_token_exp, original.id_token_exp);

        let stored = store.get(&id).expect("still present");
        assert_eq!(stored.last_seen, now + 5);
        assert_eq!(stored.groups, original.groups);
        assert_eq!(stored.refresh_token, original.refresh_token);
        assert_eq!(stored.write_until, original.write_until);

        assert!(store.touch_last_seen("missing-id", now).is_none());
    }

    #[test]
    fn session_store_is_bounded() {
        let store = SessionStore::new();
        let now = now_unix();
        // Inserting MAX+1 sessions must not grow the map past the cap;
        // the entry expiring soonest is evicted.
        for index in 0..MAX_SESSIONS {
            let id = format!("{index:043}");
            store.insert(id, test_session(now, None, now + 10_000 + index as i64));
        }
        assert_eq!(store.len(), MAX_SESSIONS);
        store.insert("new".to_string(), test_session(now, None, now + 20_000));
        assert_eq!(store.len(), MAX_SESSIONS);
        // The soonest-expiring (index 0) was the victim.
        assert!(store.get(&format!("{:043}", 0)).is_none());
        assert!(store.get(&format!("{:043}", 1)).is_some());
    }

    #[test]
    fn session_store_prunes_expired_at_cap() {
        let store = SessionStore::new();
        let now = now_unix();
        for index in 0..MAX_SESSIONS {
            let expired = index == 0;
            store.insert(
                format!("{index:043}"),
                test_session(now, None, if expired { now - 10 } else { now + 10_000 }),
            );
        }
        // The expired entry is still present until the cap triggers a
        // prune on the next insert; then it is dropped without evicting a
        // live session.
        store.insert("new".to_string(), test_session(now, None, now + 20_000));
        assert_eq!(store.len(), MAX_SESSIONS);
        assert!(store.get(&format!("{:043}", 0)).is_none());
        assert!(store.get("new").is_some());
    }

    #[test]
    fn pending_login_is_one_shot_and_ttl_bounded() {
        let pending = PendingLogins::new();
        let now = now_unix();
        let entry = || PendingLogin {
            nonce: "nonce".to_string(),
            code_verifier: "verifier".to_string(),
            return_to: "/".to_string(),
            popup: false,
            prompt_login: false,
            parent_session_id: None,
            created_at: now,
        };
        let state = state_token(1);
        pending.insert(state.clone(), entry());
        assert_eq!(pending.len(), 1);
        assert!(pending.take(&state).is_some());
        assert!(pending.take(&state).is_none(), "consumed once");
        assert_eq!(pending.len(), 0);

        let expired_state = state_token(2);
        let mut expired = entry();
        expired.created_at = now - PENDING_LOGIN_TTL_SECS - 1;
        pending.insert(expired_state.clone(), expired);
        assert!(pending.take(&expired_state).is_none());
        assert_eq!(pending.len(), 0, "expired entry removed");
    }

    #[test]
    fn pending_logins_is_bounded_and_evicts_oldest() {
        let pending = PendingLogins::new();
        let now = now_unix();
        for index in 0..MAX_PENDING_LOGINS {
            let entry = PendingLogin {
                nonce: format!("nonce-{index}"),
                code_verifier: "verifier".to_string(),
                return_to: "/".to_string(),
                popup: false,
                prompt_login: false,
                parent_session_id: None,
                created_at: now + index as i64,
            };
            pending.insert(format!("state-{index:04}"), entry);
        }
        assert_eq!(pending.len(), MAX_PENDING_LOGINS);
        pending.insert(
            "new".to_string(),
            PendingLogin {
                nonce: "nonce-new".to_string(),
                code_verifier: "verifier".to_string(),
                return_to: "/".to_string(),
                popup: false,
                prompt_login: false,
                parent_session_id: None,
                created_at: now + MAX_PENDING_LOGINS as i64,
            },
        );
        assert_eq!(pending.len(), MAX_PENDING_LOGINS);
        // Oldest (index 0) was evicted; the newest is present.
        assert!(pending.take("state-0000").is_none());
        assert!(pending.take("new").is_some());
    }

    #[test]
    fn state_token_shape_and_matching() {
        let state = state_token(9);
        assert!(is_valid_state_token(&state));
        assert!(!is_valid_state_token("short"));
        assert!(!is_valid_state_token(&state[..42]));
        assert!(!is_valid_state_token(&format!("{state}=")));

        let other = state_token(10);
        assert!(state_matches(&state, &state));
        assert!(!state_matches(&state, &other));
        assert!(!state_matches(&state, "not-a-token"));
        assert!(!state_matches("", ""));
    }

    #[test]
    fn session_from_login_computes_window_and_absolute_expiry() {
        let settings = OidcSettings {
            write_window_secs: 600,
            session_max_age_secs: 43_200,
            ..Default::default()
        };
        let login = OidcLogin {
            user_id: "uid".to_string(),
            username: "idm_admin".to_string(),
            display_name: "Idm Admin".to_string(),
            email: Some("a@example.com".to_string()),
            groups: vec!["idm_admins".to_string()],
            auth_time: Some(1_000),
            id_token_exp: 1_900,
            id_token_iat: 1_000,
            refresh_token: Some("refresh".to_string()),
        };
        let session = session_from_login(&login, 1_050, &settings);
        assert_eq!(session.write_until, Some(1_600));
        assert_eq!(session.session_expires_at, 1_050 + 43_200);
        assert_eq!(session.refresh_token.as_deref(), Some("refresh"));
        assert_eq!(session.created_at, 1_050);
        assert_eq!(session.last_seen, 1_050);

        let no_auth_time = OidcLogin {
            auth_time: None,
            ..login.clone()
        };
        let session = session_from_login(&no_auth_time, 1_050, &settings);
        assert_eq!(session.write_until, None);

        // N11: a future `auth_time` (provider clock skew) is clamped to
        // `now` so it cannot extend the write window.
        let future_auth_time = OidcLogin {
            auth_time: Some(1_500),
            ..login.clone()
        };
        let session = session_from_login(&future_auth_time, 1_050, &settings);
        assert_eq!(
            session.write_until,
            Some(1_650),
            "future auth_time must be clamped to now"
        );
        let past_auth_time = OidcLogin {
            auth_time: Some(900),
            ..login.clone()
        };
        let session = session_from_login(&past_auth_time, 1_050, &settings);
        assert_eq!(
            session.write_until,
            Some(1_500),
            "a past auth_time keeps the original window"
        );
    }

    #[test]
    fn constant_time_eq_matches_normal_equality() {
        assert!(constant_time_eq(b"abcdef", b"abcdef"));
        assert!(!constant_time_eq(b"abcdef", b"abcdeg"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(constant_time_eq(b"", b""));
    }
}
