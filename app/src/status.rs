// app/src/status.rs
//
// GET /api/status — Kanidm server version and reachability for the
// footer and the version banner. The backend is the only party allowed
// to talk to Kanidm (the proxy architecture keeps TLS/CA config in
// [kanidm] settings), so this module pings the server with a raw HTTP
// request, reads the `X-KANIDM-VERSION` response header (the same
// mechanism kanidm_client's expect_version uses), compares it with the
// compile-time client version and resolves a version state: `alive`
// inside the advertised compatibility band, otherwise a non-blocking
// `version_warning` (same major, drifted minor) or `version_conflict`
// (different major). Always answers 200 JSON — the payload carries the
// outcome, including `unreachable`.
//
// The response carries `kanidmUrl` — the effective Kanidm base URL as
// resolved at startup (container mode rewrites the configured value) —
// ONLY when the request presents a session cookie whose id resolves to a
// valid, active server-side session (store lookup; no Kanidm call). The
// signed-in UI needs it to build credential-reset links (the proxy does
// not forward generic /ui/* pages, so those links must point at the
// Kanidm server origin directly), but the endpoint is unauthenticated, so
// anonymous callers must not learn the Kanidm URL (KA-11). The probe
// result is cached for a few seconds (KA-30) so unauthenticated callers
// cannot fan out one upstream probe per request.
//
// /api/health stays a plain "OK" liveness probe and is not touched.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::State;
use axum::http::{header, HeaderMap};
use axum::Json;
use serde::Serialize;

use crate::auth::cookie::extract_session_token;
use crate::auth::session::{now_unix, SessionStore};
use crate::settings::kanidm::KanidmSettings;

/// Total ping timeout. /api/status must answer in ~3s even when Kanidm
/// is unresponsive, so the footer never hangs on a dead server.
const PING_TIMEOUT_SECS: u64 = 3;

/// How long a probe outcome is cached before a new upstream probe is
/// made. Unauthenticated callers share one cached result instead of
/// triggering a probe each (KA-11 / KA-30).
const PROBE_CACHE_TTL: Duration = Duration::from_secs(5);

/// `X-KANIDM-VERSION` header that Kanidm's version middleware sets on
/// every response, carrying its server version (e.g. `1.11.2`). Header
/// names are case-insensitive; reqwest stores them lowercase.
const KVERSION_HEADER: &str = "x-kanidm-version";

/// Fallback for the compile-time client version when build.rs could not
/// extract it from Cargo.lock. Keep in sync with the kanidm_client
/// version in the workspace Cargo.toml.
const FALLBACK_CLIENT_VERSION: &str = "1.12.4";

/// Compile-time kanidm_client version (from Cargo.lock via build.rs).
pub fn client_version() -> &'static str {
    match option_env!("KANIDM_CLIENT_VERSION") {
        Some(version) if !version.is_empty() => version,
        _ => FALLBACK_CLIENT_VERSION,
    }
}

// ---------------------------------------------------------------------------
// Version parsing and the compatibility rule (pure functions, unit-tested)
// ---------------------------------------------------------------------------

/// Parsed `major.minor.patch` version — the X-KANIDM-VERSION format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

/// Parse a strict `major.minor.patch` string. Anything else — missing or
/// extra parts, non-numeric components, a `v` prefix, pre-release
/// suffixes — yields None; a malformed header is treated as "version
/// unknown" and never as an error.
pub fn parse_version(value: &str) -> Option<Version> {
    let value = value.trim();
    let mut parts = value.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Version {
        major,
        minor,
        patch,
    })
}

/// Half-width of the advertised compatibility band, in Kanidm minor
/// versions, around the compile-time kanidm_client version. A build
/// pinned to kanidm_client 1.12 therefore treats server minors 1.11–1.13
/// as the tested range. Bump the pinned client in Cargo.toml, verify the
/// app against the server versions it claims to cover, and only then
/// widen this span.
const SUPPORTED_MINOR_SPAN: u64 = 1;

/// Compatibility decision between the pinned client version and the
/// live server, expressed as states instead of a boolean conflict:
///
/// - same major, minor within `SUPPORTED_MINOR_SPAN` of the client →
///   `Alive` — the advertised, tested band. Patch differences are
///   irrelevant.
/// - same major, minor outside the band → `VersionWarning`: the server
///   drifted past the tested range, but Kanidm's v1 JSON API is stable
///   across minors, so the app keeps working. A banner-worth warning,
///   never a block.
/// - different major → `VersionConflict`: the API contract can break
///   across majors and the pinned client cannot know what changed.
pub fn version_state(client: &Version, server: &Version) -> StatusState {
    if client.major != server.major {
        return StatusState::VersionConflict;
    }
    let minor_diff = (client.minor as i64 - server.minor as i64).unsigned_abs();
    if minor_diff <= SUPPORTED_MINOR_SPAN {
        StatusState::Alive
    } else {
        StatusState::VersionWarning
    }
}

/// The advertised band as a human-readable string, e.g. "1.11 – 1.13"
/// for a pinned client on 1.12.x. Rendered by the UI's version banner
/// so operators can see which server range this build claims to cover.
/// Clamped at minor 0 when the pinned client sits on the first minor.
pub fn supported_range(client: &Version) -> String {
    let min_minor = client.minor.saturating_sub(SUPPORTED_MINOR_SPAN);
    let max_minor = client.minor + SUPPORTED_MINOR_SPAN;
    format!(
        "{}.{} – {}.{}",
        client.major, min_minor, client.major, max_minor
    )
}

// ---------------------------------------------------------------------------
// Response shape
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusState {
    Alive,
    Unreachable,
    /// Server version drifted past the advertised band — informative
    /// banner, never a block.
    VersionWarning,
    VersionConflict,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusResponse {
    pub state: StatusState,
    pub server_version: Option<String>,
    pub client_version: String,
    /// Advertised compatibility range around the pinned client version
    /// (e.g. "1.10 – 1.12"); present whenever both the server and the
    /// client versions are known, i.e. the comparison actually happened.
    pub supported_range: Option<String>,
    /// Effective Kanidm base URL, e.g. `https://idm.example.com:8443`.
    /// Included ONLY when the request carries a valid, active session
    /// cookie (the signed-in SPA needs it for credential-reset links);
    /// omitted from the JSON entirely for anonymous callers so the
    /// unauthenticated endpoint does not disclose the Kanidm origin.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kanidm_url: Option<String>,
    /// Whether the standalone customization page is enabled
    /// ([customization.page.enabled]). The SPA reads it to show the
    /// footer "Design" link and to guard the /design route.
    pub customization_page: bool,
}

// ---------------------------------------------------------------------------
// Kanidm probe
// ---------------------------------------------------------------------------

/// Result of one Kanidm ping.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProbeOutcome {
    /// false = network error or timeout — no HTTP response at all.
    pub reachable: bool,
    /// Parsed X-KANIDM-VERSION header; None = header absent or malformed.
    pub server_version: Option<Version>,
}

/// Probe abstraction so the handler is unit-testable without a live
/// Kanidm server (kept as a trait so the handler is unit-testable).
#[async_trait]
pub trait KanidmStatusProbe: Send + Sync {
    async fn probe(&self) -> ProbeOutcome;

    /// Effective Kanidm base URL (after any container-mode rewrite) the
    /// probe connects to; exposed via the status response so the SPA can
    /// build links to Kanidm pages (e.g. credential reset).
    fn kanidm_url(&self) -> &str;
}

/// Production probe: unauthenticated GET to the Kanidm URL root.
pub struct KanidmHttpProbe {
    client: reqwest::Client,
    url: String,
}

impl KanidmHttpProbe {
    /// Builds the reqwest client once; a broken CA configuration fails
    /// fast at startup, mirroring the auth client builder behavior.
    pub fn new(
        settings: &KanidmSettings,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Self {
            client: build_reqwest_client(settings)?,
            url: settings.url.clone(),
        })
    }
}

fn build_reqwest_client(
    settings: &KanidmSettings,
) -> Result<reqwest::Client, Box<dyn std::error::Error + Send + Sync>> {
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(PING_TIMEOUT_SECS))
        // Do not follow upstream redirects (KA-06 / KA-30): the probe only
        // needs to see the status of the configured URL, and following a
        // redirect from an unauthenticated route would let the app server
        // be used as an SSRF pivot to an internal host.
        .redirect(reqwest::redirect::Policy::none())
        // verify_ca = false is a development-only escape hatch, the same
        // as in auth::ops::client_builder_from_settings.
        .danger_accept_invalid_certs(!settings.verify_ca);

    if let Some(path) = settings.ca_path.as_deref() {
        if !path.is_empty() {
            let pem = std::fs::read(path)
                .map_err(|error| format!("failed to read kanidm CA file {path}: {error}"))?;
            let certificate = reqwest::Certificate::from_pem(&pem)
                .map_err(|error| format!("invalid kanidm CA file {path}: {error}"))?;
            builder = builder.add_root_certificate(certificate);
        }
    }

    Ok(builder.build()?)
}

#[async_trait]
impl KanidmStatusProbe for KanidmHttpProbe {
    async fn probe(&self) -> ProbeOutcome {
        // Any HTTP response — 401, 404, 5xx included — proves the server
        // is alive; only network errors and timeouts mean unreachable.
        match self.client.get(&self.url).send().await {
            Ok(response) => ProbeOutcome {
                reachable: true,
                server_version: response
                    .headers()
                    .get(KVERSION_HEADER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(parse_version),
            },
            Err(_) => ProbeOutcome::default(),
        }
    }

    fn kanidm_url(&self) -> &str {
        &self.url
    }
}

/// Build the production probe from the [kanidm] settings; called once in
/// main so a broken CA configuration fails fast at startup.
pub fn probe_from_settings(
    settings: &KanidmSettings,
) -> Result<Arc<dyn KanidmStatusProbe>, Box<dyn std::error::Error + Send + Sync>> {
    Ok(Arc::new(KanidmHttpProbe::new(settings)?))
}

// ---------------------------------------------------------------------------
// Handler
// ---------------------------------------------------------------------------

/// State for the status handler: the Kanidm probe, the static feature
/// flags resolved from settings at startup, the session store (for the
/// `kanidmUrl` visibility check) and a short-lived cache of the last
/// probe outcome.
#[derive(Clone)]
pub struct StatusAppState {
    pub probe: Arc<dyn KanidmStatusProbe>,
    /// [customization] page.enabled, resolved once in main.
    pub customization_page: bool,
    /// Server-side sessions; a valid active session unlocks `kanidmUrl`.
    pub sessions: Arc<SessionStore>,
    /// Last probe outcome plus the instant it was taken; shared across
    /// requests so unauthenticated callers cannot trigger one upstream
    /// probe each (KA-11 / KA-30).
    pub cache: Arc<tokio::sync::Mutex<Option<(Instant, ProbeOutcome)>>>,
}

impl StatusAppState {
    pub fn new(
        probe: Arc<dyn KanidmStatusProbe>,
        customization_page: bool,
        sessions: Arc<SessionStore>,
    ) -> Self {
        Self {
            probe,
            customization_page,
            sessions,
            cache: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }
}

/// Run the probe at most once per [`PROBE_CACHE_TTL`]. The mutex is held
/// across the await so concurrent callers wait for a single in-flight
/// probe instead of each issuing their own.
async fn cached_probe(state: &StatusAppState) -> ProbeOutcome {
    let mut guard = state.cache.lock().await;
    if let Some((taken_at, outcome)) = *guard {
        if taken_at.elapsed() < PROBE_CACHE_TTL {
            return outcome;
        }
    }
    let outcome = state.probe.probe().await;
    *guard = Some((Instant::now(), outcome));
    outcome
}

/// True when the request carries a session cookie whose opaque id
/// resolves to a still-active session in the server-side store. No
/// Kanidm (and no OIDC refresh) call is made — the stored absolute
/// expiry is enough to decide whether to include the Kanidm URL in the
/// status payload.
fn request_has_active_session(sessions: &SessionStore, headers: &HeaderMap) -> bool {
    let Some(session_id) = headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(extract_session_token)
    else {
        return false;
    };
    sessions
        .get(session_id)
        .map(|session| session.is_active(now_unix()))
        .unwrap_or(false)
}

/// GET /api/status — always 200; the `state` field carries the outcome.
/// `kanidmUrl` is included only for callers with a valid, active session.
pub async fn status_handler(
    State(state): State<StatusAppState>,
    headers: HeaderMap,
) -> Json<StatusResponse> {
    let outcome = cached_probe(&state).await;
    let include_url = request_has_active_session(&state.sessions, &headers);
    Json(compute_response(
        client_version(),
        outcome,
        include_url.then(|| state.probe.kanidm_url()),
        state.customization_page,
    ))
}

/// Pure decision logic, kept out of the handler so the full design table
/// is unit-testable with arbitrary client versions (the compiled-in env
/// version cannot be controlled from tests).
fn compute_response(
    client_version: &str,
    outcome: ProbeOutcome,
    kanidm_url: Option<&str>,
    customization_page: bool,
) -> StatusResponse {
    let client_version = client_version.to_string();
    let kanidm_url = kanidm_url.map(str::to_string);

    if !outcome.reachable {
        return StatusResponse {
            state: StatusState::Unreachable,
            server_version: None,
            client_version,
            supported_range: None,
            kanidm_url,
            customization_page,
        };
    }

    let Some(server) = outcome.server_version else {
        // Alive but version unknown (absent or malformed X-KANIDM-VERSION):
        // no comparison is possible.
        return StatusResponse {
            state: StatusState::Alive,
            server_version: None,
            client_version,
            supported_range: None,
            kanidm_url,
            customization_page,
        };
    };

    // An unknown client version (env var missing AND fallback malformed)
    // also disables the comparison rather than guessing a mismatch.
    let parsed_client = parse_version(&client_version);
    let state = parsed_client
        .map(|client| version_state(&client, &server))
        .unwrap_or(StatusState::Alive);

    StatusResponse {
        state,
        server_version: Some(format!(
            "{}.{}.{}",
            server.major, server.minor, server.patch
        )),
        client_version,
        supported_range: parsed_client.map(|client| supported_range(&client)),
        kanidm_url,
        customization_page,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

// The Cargo.lock parser lives in build.rs (build scripts have no test
// target of their own), so the file is included here as a module to unit
// test the pure function. Top-level placement keeps the #[path] relative
// to src/, where ../build.rs is the real file.
#[cfg(test)]
#[path = "../build.rs"]
#[allow(dead_code)]
mod build_script;

#[cfg(test)]
mod tests {
    use super::build_script::extract_kanidm_client_version;
    use super::{
        client_version, compute_response, parse_version, status_handler, supported_range,
        version_state, KanidmStatusProbe, ProbeOutcome, StatusAppState, StatusState, Version,
    };
    use async_trait::async_trait;
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use axum::Router;
    use indoc::indoc;
    use serde_json::json;
    use std::sync::Arc;
    use tower::ServiceExt;

    // -- parse_version ------------------------------------------------------

    #[test]
    fn parse_version_accepts_strict_semver() {
        assert_eq!(
            parse_version("1.11.1"),
            Some(Version {
                major: 1,
                minor: 11,
                patch: 1
            })
        );
    }

    #[test]
    fn parse_version_tolerates_surrounding_whitespace() {
        assert_eq!(parse_version(" 1.11.1\n"), parse_version("1.11.1"));
    }

    #[test]
    fn parse_version_rejects_malformed_values() {
        for value in [
            "",
            "1",
            "1.11",
            "1.11.1.1",
            "v1.11.1",
            "1.11.x",
            "1.11.1-rc.1",
            "1..1",
        ] {
            assert_eq!(parse_version(value), None, "value: {value:?}");
        }
    }

    // -- version_state: the design table ------------------------------------

    /// The advertised band: same major and minor within ±1 of the pinned
    /// client — patch differences are irrelevant. Outside the band is a
    /// warning; a different major is a conflict in both directions.
    #[test]
    fn version_state_matches_the_design_table() {
        let v = |major, minor, patch| Version {
            major,
            minor,
            patch,
        };

        // identical versions: alive
        assert_eq!(
            version_state(&v(1, 11, 1), &v(1, 11, 1)),
            StatusState::Alive
        );
        // same major, different patch: alive in both directions
        assert_eq!(
            version_state(&v(1, 11, 1), &v(1, 11, 0)),
            StatusState::Alive
        );
        assert_eq!(
            version_state(&v(1, 11, 1), &v(1, 11, 2)),
            StatusState::Alive
        );
        // same major, ±1 minor: alive in both directions
        assert_eq!(
            version_state(&v(1, 11, 1), &v(1, 10, 9)),
            StatusState::Alive
        );
        assert_eq!(
            version_state(&v(1, 11, 1), &v(1, 12, 0)),
            StatusState::Alive
        );
        // same major, beyond the band: warning
        assert_eq!(
            version_state(&v(1, 11, 1), &v(1, 9, 9)),
            StatusState::VersionWarning
        );
        assert_eq!(
            version_state(&v(1, 11, 1), &v(1, 13, 0)),
            StatusState::VersionWarning
        );
        // different major: conflict, regardless of direction
        assert_eq!(
            version_state(&v(2, 0, 0), &v(1, 11, 1)),
            StatusState::VersionConflict
        );
        assert_eq!(
            version_state(&v(1, 11, 1), &v(2, 0, 0)),
            StatusState::VersionConflict
        );
    }

    // -- supported_range ----------------------------------------------------

    #[test]
    fn supported_range_spans_one_minor_each_way() {
        let v = |major, minor, patch| Version {
            major,
            minor,
            patch,
        };

        assert_eq!(supported_range(&v(1, 11, 1)), "1.10 – 1.12");
        // clamped at minor 0 when the pinned client sits on the first one
        assert_eq!(supported_range(&v(1, 0, 0)), "1.0 – 1.1");
        assert_eq!(supported_range(&v(2, 3, 0)), "2.2 – 2.4");
    }

    // -- compute_response ---------------------------------------------------

    /// Fixed URL for pure-function tests — compute_response must copy it
    /// verbatim into the response.
    const TEST_KANIDM_URL: &str = "https://kanidm.test:8443";

    fn outcome(reachable: bool, server: Option<&str>) -> ProbeOutcome {
        ProbeOutcome {
            reachable,
            server_version: server.and_then(parse_version),
        }
    }

    #[test]
    fn compute_response_unreachable() {
        let response = compute_response(
            "1.11.1",
            outcome(false, Some("1.11.1")),
            Some(TEST_KANIDM_URL),
            true,
        );
        assert_eq!(response.state, StatusState::Unreachable);
        assert_eq!(response.server_version, None);
        assert_eq!(response.client_version, "1.11.1");
        assert_eq!(response.kanidm_url.as_deref(), Some(TEST_KANIDM_URL));
    }

    #[test]
    fn compute_response_alive_without_header_skips_version_check() {
        let response = compute_response("1.11.1", outcome(true, None), Some(TEST_KANIDM_URL), true);
        assert_eq!(response.state, StatusState::Alive);
        assert_eq!(response.server_version, None);
        assert_eq!(response.supported_range, None);
        assert_eq!(response.kanidm_url.as_deref(), Some(TEST_KANIDM_URL));
    }

    #[test]
    fn compute_response_alive_when_server_inside_band() {
        let response = compute_response(
            "1.11.1",
            outcome(true, Some("1.11.0")),
            Some(TEST_KANIDM_URL),
            true,
        );
        assert_eq!(response.state, StatusState::Alive);
        assert_eq!(response.server_version.as_deref(), Some("1.11.0"));
        assert_eq!(response.supported_range.as_deref(), Some("1.10 – 1.12"));
    }

    #[test]
    fn compute_response_alive_when_server_one_minor_ahead() {
        let response = compute_response(
            "1.11.1",
            outcome(true, Some("1.12.0")),
            Some(TEST_KANIDM_URL),
            true,
        );
        assert_eq!(response.state, StatusState::Alive);
    }

    #[test]
    fn compute_response_warning_when_server_beyond_band() {
        let response = compute_response(
            "1.11.1",
            outcome(true, Some("1.13.0")),
            Some(TEST_KANIDM_URL),
            true,
        );
        assert_eq!(response.state, StatusState::VersionWarning);
        assert_eq!(response.server_version.as_deref(), Some("1.13.0"));
        assert_eq!(response.client_version, "1.11.1");
        assert_eq!(response.supported_range.as_deref(), Some("1.10 – 1.12"));
    }

    #[test]
    fn compute_response_conflict_when_major_differs() {
        let response = compute_response(
            "2.0.0",
            outcome(true, Some("1.11.1")),
            Some(TEST_KANIDM_URL),
            true,
        );
        assert_eq!(response.state, StatusState::VersionConflict);
        // the band is reported even on conflict so the UI can show it
        assert_eq!(response.supported_range.as_deref(), Some("2.0 – 2.1"));
    }

    #[test]
    fn compute_response_conflict_when_server_major_differs() {
        let response = compute_response(
            "1.11.1",
            outcome(true, Some("2.0.0")),
            Some(TEST_KANIDM_URL),
            true,
        );
        assert_eq!(response.state, StatusState::VersionConflict);
    }

    #[test]
    fn compute_response_unknown_client_version_disables_comparison() {
        let response = compute_response(
            "unknown",
            outcome(true, Some("1.11.2")),
            Some(TEST_KANIDM_URL),
            true,
        );
        assert_eq!(response.state, StatusState::Alive);
        assert_eq!(response.client_version, "unknown");
        // client version unparseable: no comparison, no advertised range
        assert_eq!(response.supported_range, None);
    }

    // -- handler wiring (mock probe, no live Kanidm) ------------------------

    struct MockProbe {
        outcome: ProbeOutcome,
        url: String,
    }

    #[async_trait]
    impl KanidmStatusProbe for MockProbe {
        async fn probe(&self) -> ProbeOutcome {
            self.outcome
        }

        fn kanidm_url(&self) -> &str {
            &self.url
        }
    }

    fn router_with(outcome: ProbeOutcome) -> Router {
        Router::new().route(
            "/api/status",
            get(status_handler).with_state(StatusAppState::new(
                Arc::new(MockProbe {
                    outcome,
                    url: TEST_KANIDM_URL.to_string(),
                }),
                true,
                crate::auth::test_support::default_session_store(),
            )),
        )
    }

    async fn get_status_with_cookie(
        outcome: ProbeOutcome,
        cookie: Option<&str>,
    ) -> serde_json::Value {
        let mut builder = Request::builder().uri("/api/status");
        if let Some(cookie) = cookie {
            builder = builder.header(axum::http::header::COOKIE, cookie);
        }
        let response = router_with(outcome)
            .oneshot(builder.body(Body::empty()).expect("build request"))
            .await
            .expect("router call");
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        serde_json::from_slice(&bytes).expect("parse json body")
    }

    async fn get_status(outcome: ProbeOutcome) -> serde_json::Value {
        get_status_with_cookie(outcome, None).await
    }

    #[tokio::test]
    async fn handler_returns_alive_with_camel_case_fields() {
        // A server exactly on the pinned client version is alive; the
        // expected server string is derived at runtime because
        // KANIDM_CLIENT_VERSION is compiled in and can change with
        // dependency bumps.
        let client = parse_version(client_version()).expect("client version parses");
        let server = format!("{}.{}.{}", client.major, client.minor, client.patch);
        let expected_range = format!(
            "{}.{} – {}.{}",
            client.major,
            client.minor.saturating_sub(1),
            client.major,
            client.minor + 1
        );
        let body = get_status(outcome(true, Some(&server))).await;
        assert_eq!(body["state"], json!("alive"));
        assert_eq!(body["serverVersion"], json!(server));
        assert_eq!(body["supportedRange"], json!(expected_range));
        // Anonymous request: the Kanidm URL must NOT be disclosed.
        assert!(
            body.get("kanidmUrl").is_none(),
            "anonymous status response must omit kanidmUrl: {body}"
        );
        assert_eq!(body["customizationPage"], json!(true));
        assert!(
            body["clientVersion"]
                .as_str()
                .is_some_and(|v| !v.is_empty()),
            "clientVersion must be a non-empty string: {body}"
        );
    }

    #[tokio::test]
    async fn handler_includes_kanidm_url_for_valid_session_cookie() {
        let cookie = crate::auth::test_support::session_cookie(
            &crate::auth::test_support::live_write_session_id(),
        );
        let body = get_status_with_cookie(outcome(true, Some("1.11.1")), Some(&cookie)).await;
        assert_eq!(body["kanidmUrl"], json!(TEST_KANIDM_URL));
    }

    #[tokio::test]
    async fn handler_omits_kanidm_url_for_expired_or_garbage_cookie() {
        let name = crate::auth::cookie::SESSION_COOKIE_NAME;
        for cookie in [
            crate::auth::test_support::session_cookie(
                &crate::auth::test_support::expired_session_id(),
            ),
            format!("{name}=not-a-token"),
            format!("{name}={}", "z".repeat(43)),
            format!("{name}=short"),
            "other_cookie=xyz".to_string(),
            // Duplicate session cookies are ambiguous -> no session.
            format!(
                "{name}={}; {name}={}",
                crate::auth::test_support::live_write_session_id(),
                crate::auth::test_support::live_write_session_id()
            ),
        ] {
            let body = get_status_with_cookie(outcome(true, Some("1.11.1")), Some(&cookie)).await;
            assert!(
                body.get("kanidmUrl").is_none(),
                "cookie {cookie:?} must not yield kanidmUrl: {body}"
            );
        }
    }

    #[tokio::test]
    async fn probe_result_is_cached_across_requests() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingProbe {
            calls: AtomicUsize,
        }

        #[async_trait]
        impl KanidmStatusProbe for CountingProbe {
            async fn probe(&self) -> ProbeOutcome {
                self.calls.fetch_add(1, Ordering::SeqCst);
                outcome(true, Some("1.11.1"))
            }

            fn kanidm_url(&self) -> &str {
                TEST_KANIDM_URL
            }
        }

        let probe = Arc::new(CountingProbe {
            calls: AtomicUsize::new(0),
        });
        let router = Router::new().route(
            "/api/status",
            get(status_handler).with_state(StatusAppState::new(
                probe.clone(),
                true,
                crate::auth::test_support::default_session_store(),
            )),
        );

        for _ in 0..3 {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/status")
                        .body(Body::empty())
                        .expect("build request"),
                )
                .await
                .expect("router call");
            assert_eq!(response.status(), StatusCode::OK);
        }
        assert_eq!(
            probe.calls.load(Ordering::SeqCst),
            1,
            "three requests within the TTL must trigger a single upstream probe"
        );
    }

    #[tokio::test]
    async fn handler_reports_customization_page_flag() {
        // Same router as router_with but with the flag off: the response
        // must carry the setting verbatim so the SPA can hide the link.
        let response = Router::new()
            .route(
                "/api/status",
                get(status_handler).with_state(StatusAppState::new(
                    Arc::new(MockProbe {
                        outcome: outcome(true, Some("1.11.1")),
                        url: TEST_KANIDM_URL.to_string(),
                    }),
                    false,
                    crate::auth::test_support::default_session_store(),
                )),
            )
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .body(Body::empty())
                    .expect("build request"),
            )
            .await
            .expect("router call");
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("parse json body");
        assert_eq!(body["customizationPage"], json!(false));
    }

    #[tokio::test]
    async fn handler_returns_unreachable_on_network_failure() {
        let body = get_status(outcome(false, None)).await;
        assert_eq!(body["state"], json!("unreachable"));
        assert_eq!(body["serverVersion"], json!(null));
        assert_eq!(body["supportedRange"], json!(null));
    }

    #[tokio::test]
    async fn handler_returns_conflict_for_ancient_server() {
        // Server 0.0.0 has a different major than any realistic modern
        // client, so this is a conflict regardless of the compiled-in
        // client version.
        let body = get_status(outcome(true, Some("0.0.0"))).await;
        assert_eq!(body["state"], json!("version_conflict"));
    }

    #[tokio::test]
    async fn handler_returns_warning_beyond_band() {
        // Two minors ahead of the pinned client: same major, outside the
        // advertised band — a warning, not a conflict. Derived at runtime
        // for independence from the compiled-in client version.
        let client = parse_version(client_version()).expect("client version parses");
        let server = format!("{}.{}.0", client.major, client.minor + 2);
        let expected_range = format!(
            "{}.{} – {}.{}",
            client.major,
            client.minor.saturating_sub(1),
            client.major,
            client.minor + 1
        );
        let body = get_status(outcome(true, Some(&server))).await;
        assert_eq!(body["state"], json!("version_warning"));
        assert_eq!(body["supportedRange"], json!(expected_range));
    }

    // -- compile-time client version pipeline --------------------------------

    #[test]
    fn client_version_is_always_valid_semver() {
        // build.rs emits KANIDM_CLIENT_VERSION before its early returns,
        // so under cargo test the env var is set and must parse; the
        // fallback constant must parse too.
        let version = client_version();
        assert!(
            parse_version(version).is_some(),
            "client version {version:?} must be major.minor.patch"
        );
    }

    // -- build.rs Cargo.lock parser ------------------------------------------

    #[test]
    fn lockfile_parser_extracts_kanidm_client_version() {
        let lock = indoc! {r#"
            version = 4

            [[package]]
            name = "server"
            version = "0.1.0"

            [[package]]
            name = "kanidm_client"
            version = "1.11.1"
            source = "registry+https://github.com/rust-lang/crates.io-index"

            [[package]]
            name = "kanidm_proto"
            version = "1.11.1"
        "#};
        assert_eq!(
            extract_kanidm_client_version(lock),
            Some("1.11.1".to_string())
        );
    }

    #[test]
    fn lockfile_parser_ignores_top_level_lockfile_version() {
        // The top-level `version = 4` is the lockfile format version, not
        // a package version — it must never be picked up.
        let lock = indoc! {r#"
            version = 4
        "#};
        assert_eq!(extract_kanidm_client_version(lock), None);
    }

    #[test]
    fn lockfile_parser_returns_none_without_kanidm_client() {
        let lock = indoc! {r#"
            [[package]]
            name = "serde"
            version = "1.0.219"
        "#};
        assert_eq!(extract_kanidm_client_version(lock), None);
    }
}
