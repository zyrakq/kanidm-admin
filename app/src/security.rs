// app/src/security.rs
//
// HTTP security hardening applied once to the final router in main.rs so
// every response — API JSON, static/embedded SPA fallback and served
// customization assets — carries it:
//
//   - KA-05: response security headers (CSP, nosniff, X-Frame-Options,
//            Referrer-Policy, Permissions-Policy, HSTS) plus a sandbox CSP
//            appended on /customization/* upload responses.
//   - KA-14: Origin / Sec-Fetch-Site validation on mutating requests.
//
// Both live in one middleware function so the header pass also covers the
// synthesized 403 CSRF rejection and timeout responses.

use axum::extract::Request;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::auth::error::{ApiError, ApiErrorCode};

/// Base64 SHA-256 of the exact text content of the inline classic
/// anti-FART `<script>` block in app/ui/index.html (KA-24). The CSP
/// allow-lists that script by hash; the unit test at the bottom of this
/// file fails if the script drifts from this value.
pub const INLINE_SCRIPT_HASH: &str = "kFEnzQQF2yRVXiKcELolK5D/oCAWuAGYaFBM+We3fIs=";

/// CSP applied to every response. `style-src` allows inline styles
/// because the UI sets `<style>` / inline style attributes for themes;
/// `img-src` allows `data:` for the QR-code SVG. The inline anti-FART
/// classic script is allow-listed by its exact SHA-256 hash.
fn content_security_policy() -> HeaderValue {
    HeaderValue::from_str(&format!(
        "default-src 'self'; script-src 'self' 'sha256-{}'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'self'; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
        INLINE_SCRIPT_HASH
    ))
    .expect("CSP header value is valid ASCII")
}

/// Sandbox CSP appended on `/customization/*` responses. Multiple CSP
/// headers combine (the effective policy is their intersection), so the
/// general policy above still applies and this one additionally forbids
/// scripts and network access — a directly opened uploaded SVG can
/// neither execute script nor load anything.
const SANDBOX_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; sandbox";

/// Write the full security-header set onto a response.
fn apply_security_headers(res: &mut Response, path: &str) {
    let headers = res.headers_mut();
    headers.insert(header::CONTENT_SECURITY_POLICY, content_security_policy());
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    headers.insert(
        header::STRICT_TRANSPORT_SECURITY,
        HeaderValue::from_static("max-age=31536000"),
    );

    // API responses carry session state, session views and upstream data;
    // keep browsers and shared caches from storing them (KA-15).
    if path.starts_with("/api/") {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }

    if path.starts_with("/customization/") {
        // Appended as a second CSP header (HeaderMap supports repeated
        // values); it combines with the general policy rather than
        // replacing it.
        headers.append(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(SANDBOX_CSP),
        );
    }
}

/// The single hardening middleware, applied once to the final router.
///
/// Mutating requests are validated for CSRF first (KA-14); whatever the
/// outcome, the security headers (KA-05) are applied to the response.
pub async fn security_middleware(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();

    if is_mutating(req.method()) {
        if let Some(reason) = csrf_violation(req.headers()) {
            let error = ApiError::new(ApiErrorCode::AccessDenied, reason);
            let mut response = (error.code.status(), Json(error.body())).into_response();
            apply_security_headers(&mut response, &path);
            return response;
        }
    }

    let mut response = next.run(req).await;
    apply_security_headers(&mut response, &path);
    response
}

fn is_mutating(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

/// Returns the rejection reason when the request fails the CSRF origin
/// check, or `None` when it is allowed.
///
/// Rules (mutating methods only):
///   - `Sec-Fetch-Site`, when present, must be `same-origin` or `none`
///     (`cross-site` / `same-site` are rejected).
///   - `Origin`, when present, must be `http`/`https` and its host:port
///     must equal the request `Host` header. The first value of
///     `X-Forwarded-Host` is accepted as well, because a reverse proxy
///     that rewrites `Host` would otherwise make legitimate same-origin
///     SPA requests look cross-origin.
///   - If neither header is present the request is allowed: non-browser
///     clients (curl, tests) send neither.
fn csrf_violation(headers: &HeaderMap) -> Option<&'static str> {
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        let site = site.trim();
        let allowed = site.eq_ignore_ascii_case("same-origin") || site.eq_ignore_ascii_case("none");
        if !allowed {
            return Some("Cross-site request rejected: Sec-Fetch-Site is not same-origin.");
        }
    }

    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        // No Origin header. Sec-Fetch-Site (if present) already passed.
        return None;
    };

    let mut allowed_hosts: Vec<&str> = Vec::new();
    if let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
        let host = host.trim();
        if !host.is_empty() {
            allowed_hosts.push(host);
        }
    }
    if let Some(forwarded) = headers
        .get("x-forwarded-host")
        .and_then(|v| v.to_str().ok())
    {
        if let Some(first) = forwarded.split(',').next() {
            let first = first.trim();
            if !first.is_empty() {
                allowed_hosts.push(first);
            }
        }
    }

    if allowed_hosts
        .iter()
        .any(|host| origin_matches_host(origin, host))
    {
        None
    } else {
        Some("Cross-origin request rejected: Origin does not match Host.")
    }
}

/// True when `origin` is an http(s) URL whose host and port match the
/// given `Host` header authority.
fn origin_matches_host(origin: &str, host_header: &str) -> bool {
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(origin_host) = url.host_str() else {
        return false;
    };
    let Some(origin_port) = url.port_or_known_default() else {
        return false;
    };

    let (host, port) = split_host_port(host_header);
    if !origin_host.eq_ignore_ascii_case(host) {
        return false;
    }
    match port {
        Some(host_port) => host_port == origin_port,
        // Host without an explicit port: only matches when the origin's
        // port is the default for its scheme (http 80 / https 443).
        None => origin_port == default_port(url.scheme()),
    }
}

fn default_port(scheme: &str) -> u16 {
    match scheme {
        "http" => 80,
        "https" => 443,
        _ => 0,
    }
}

/// Split an HTTP `Host` header value into `(host, port)`. Handles IPv6
/// literals in brackets (`[::1]:4000`) and bare hosts (`example.com`).
/// The returned host keeps its brackets for IPv6 so it compares equal to
/// `url::Url::host_str`.
fn split_host_port(host_header: &str) -> (&str, Option<u16>) {
    let value = host_header.trim();
    if let Some(rest) = value.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let host = &value[..end + 2]; // "[" + "::1" + "]"
            let after = &rest[end + 1..];
            let port = after.strip_prefix(':').and_then(|p| p.parse().ok());
            return (host, port);
        }
    }
    match value.rsplit_once(':') {
        Some((host, port)) => match port.parse::<u16>() {
            Ok(port) => (host, Some(port)),
            Err(_) => (value, None),
        },
        None => (value, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::routing::{get, post};
    use axum::Router;
    use base64::Engine;
    use tower::ServiceExt;

    // --- minimal SHA-256 (the app has no hashing crate as a direct dep) ---

    fn sha256(data: &[u8]) -> [u8; 32] {
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        let mut h: [u32; 8] = [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
            0x5be0cd19,
        ];
        let bit_len = (data.len() as u64).wrapping_mul(8);
        let mut msg = data.to_vec();
        msg.push(0x80);
        while msg.len() % 64 != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bit_len.to_be_bytes());

        for chunk in msg.chunks_exact(64) {
            let mut w = [0u32; 64];
            for (i, word) in w.iter_mut().enumerate().take(16) {
                let base = i * 4;
                *word = u32::from_be_bytes([
                    chunk[base],
                    chunk[base + 1],
                    chunk[base + 2],
                    chunk[base + 3],
                ]);
            }
            for i in 16..64 {
                let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                w[i] = w[i - 16]
                    .wrapping_add(s0)
                    .wrapping_add(w[i - 7])
                    .wrapping_add(s1);
            }
            let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
                (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
            for i in 0..64 {
                let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                let ch = (e & f) ^ ((!e) & g);
                let temp1 = hh
                    .wrapping_add(s1)
                    .wrapping_add(ch)
                    .wrapping_add(K[i])
                    .wrapping_add(w[i]);
                let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                let maj = (a & b) ^ (a & c) ^ (b & c);
                let temp2 = s0.wrapping_add(maj);
                hh = g;
                g = f;
                f = e;
                e = d.wrapping_add(temp1);
                d = c;
                c = b;
                b = a;
                a = temp1.wrapping_add(temp2);
            }
            h[0] = h[0].wrapping_add(a);
            h[1] = h[1].wrapping_add(b);
            h[2] = h[2].wrapping_add(c);
            h[3] = h[3].wrapping_add(d);
            h[4] = h[4].wrapping_add(e);
            h[5] = h[5].wrapping_add(f);
            h[6] = h[6].wrapping_add(g);
            h[7] = h[7].wrapping_add(hh);
        }

        let mut out = [0u8; 32];
        for (i, word) in h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    // --- KA-24: CSP hash pinned to the inline script -----------------------

    #[test]
    fn inline_script_hash_matches_index_html() {
        let html = include_str!("../ui/index.html");
        // The first plain `<script>` block (no attributes) is the classic
        // anti-FART script; `<script type="module">` is not matched.
        let start = html
            .find("<script>")
            .expect("index.html must contain the classic <script> block");
        let after = &html[start + "<script>".len()..];
        let end = after
            .find("</script>")
            .expect("the classic <script> block must be closed");
        let content = &after[..end];
        let actual = base64::engine::general_purpose::STANDARD.encode(sha256(content.as_bytes()));
        assert_eq!(
            actual, INLINE_SCRIPT_HASH,
            "inline anti-FART script changed: update INLINE_SCRIPT_HASH and the CSP allow-list"
        );
    }

    #[test]
    fn sha256_known_vector() {
        // SHA-256("abc") — confirms the inline implementation before it is
        // trusted for the CSP-hash test above.
        let digest = sha256(b"abc");
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    // --- router fixtures ---------------------------------------------------

    fn layered_router() -> Router {
        Router::new()
            .route("/api/hello", get(|| async { "ok" }))
            .route("/api/mutate", post(|| async { "ok" }))
            .route("/customization/site-logo", get(|| async { "svg" }))
            .fallback(|| async { (axum::http::StatusCode::NOT_FOUND, "spa-fallback") })
            .layer(axum::middleware::from_fn(security_middleware))
    }

    async fn send(req: Request<Body>) -> Response {
        layered_router().oneshot(req).await.expect("router call")
    }

    fn assert_common_headers(res: &Response) {
        let headers = res.headers();
        let csp = headers
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .expect("Content-Security-Policy must be present");
        assert!(csp.contains("default-src 'self'"), "csp: {csp}");
        assert!(
            csp.contains(&format!("'sha256-{INLINE_SCRIPT_HASH}'")),
            "csp must allow the inline script by hash: {csp}"
        );
        assert!(csp.contains("frame-ancestors 'none'"), "csp: {csp}");
        assert!(csp.contains("object-src 'none'"), "csp: {csp}");
        assert_eq!(
            headers
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            headers
                .get(header::X_FRAME_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("DENY")
        );
        assert_eq!(
            headers
                .get(header::REFERRER_POLICY)
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        assert_eq!(
            headers
                .get("permissions-policy")
                .and_then(|v| v.to_str().ok()),
            Some("camera=(), microphone=(), geolocation=()")
        );
        assert_eq!(
            headers
                .get(header::STRICT_TRANSPORT_SECURITY)
                .and_then(|v| v.to_str().ok()),
            Some("max-age=31536000")
        );
    }

    #[tokio::test]
    async fn security_headers_on_api_response() {
        let res = send(
            Request::builder()
                .uri("/api/hello")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        assert_common_headers(&res);
        assert_eq!(
            res.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store"),
            "API responses must not be cached"
        );
        // Exact general CSP, with the pinned inline-script hash.
        let csp = res
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert_eq!(
            csp,
            format!(
                "default-src 'self'; script-src 'self' 'sha256-{}'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'self'; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
                INLINE_SCRIPT_HASH
            )
        );
    }

    #[tokio::test]
    async fn security_headers_on_404_response() {
        let res = send(
            Request::builder()
                .uri("/some-spa-route")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(res.status(), axum::http::StatusCode::NOT_FOUND);
        assert_common_headers(&res);
        assert!(
            res.headers().get(header::CACHE_CONTROL).is_none(),
            "non-API responses keep their own cache policy"
        );
    }

    #[tokio::test]
    async fn sandbox_csp_appended_on_customization_assets() {
        let res = send(
            Request::builder()
                .uri("/customization/site-logo")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        assert_common_headers(&res);
        let values: Vec<&str> = res
            .headers()
            .get_all(header::CONTENT_SECURITY_POLICY)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        assert_eq!(
            values.len(),
            2,
            "expected general + sandbox CSP: {values:?}"
        );
        assert!(
            values
                .iter()
                .any(|v| *v == "default-src 'none'; style-src 'unsafe-inline'; sandbox"),
            "sandbox CSP missing: {values:?}"
        );
    }

    // --- KA-14: CSRF origin checks ----------------------------------------

    fn mutate(origin: Option<&str>, sec_fetch_site: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/api/mutate")
            .header(header::HOST, "admin.example.com:4000");
        if let Some(origin) = origin {
            builder = builder.header(header::ORIGIN, origin);
        }
        if let Some(site) = sec_fetch_site {
            builder = builder.header("sec-fetch-site", site);
        }
        builder.body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn matching_origin_passes() {
        let res = send(mutate(Some("https://admin.example.com:4000"), None)).await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn mismatched_origin_is_rejected_with_json_error() {
        let res = send(mutate(Some("https://evil.example.com"), None)).await;
        assert_eq!(res.status(), axum::http::StatusCode::FORBIDDEN);
        // rejection responses still carry the security headers
        assert_common_headers(&res);
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], serde_json::json!("access_denied"));
        assert!(body["error"]["message"].as_str().is_some());
    }

    #[tokio::test]
    async fn sec_fetch_site_cross_site_is_rejected() {
        let res = send(mutate(None, Some("cross-site"))).await;
        assert_eq!(res.status(), axum::http::StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn sec_fetch_site_same_site_is_rejected() {
        let res = send(mutate(None, Some("same-site"))).await;
        assert_eq!(res.status(), axum::http::StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn absent_headers_pass() {
        let res = send(mutate(None, None)).await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn same_origin_sec_fetch_site_passes() {
        let res = send(mutate(
            Some("https://admin.example.com:4000"),
            Some("same-origin"),
        ))
        .await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn forwarded_host_is_accepted() {
        // Reverse proxy rewrites Host to the backend but preserves the
        // original host in X-Forwarded-Host.
        let req = Request::builder()
            .method("POST")
            .uri("/api/mutate")
            .header(header::HOST, "backend.internal:4000")
            .header("x-forwarded-host", "admin.example.com, proxy.internal")
            .header(header::ORIGIN, "https://admin.example.com")
            .body(Body::empty())
            .unwrap();
        let res = send(req).await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn get_is_not_subject_to_origin_check() {
        let req = Request::builder()
            .method("GET")
            .uri("/api/hello")
            .header(header::HOST, "admin.example.com:4000")
            .header(header::ORIGIN, "https://evil.example.com")
            .body(Body::empty())
            .unwrap();
        let res = send(req).await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);
    }

    #[tokio::test]
    async fn origin_with_non_http_scheme_is_rejected() {
        let res = send(mutate(Some("ftp://admin.example.com:4000"), None)).await;
        assert_eq!(res.status(), axum::http::StatusCode::FORBIDDEN);
    }

    #[test]
    fn origin_host_matching_rules() {
        assert!(origin_matches_host("https://example.com", "example.com"));
        assert!(origin_matches_host(
            "https://example.com:8443",
            "example.com:8443"
        ));
        assert!(origin_matches_host("http://example.com", "example.com"));
        assert!(!origin_matches_host(
            "https://example.com:8443",
            "example.com"
        ));
        assert!(!origin_matches_host(
            "https://example.com",
            "example.com:8443"
        ));
        assert!(!origin_matches_host(
            "https://example.com",
            "other.example.com"
        ));
        assert!(!origin_matches_host("not a url", "example.com"));
        assert!(!origin_matches_host("ftp://example.com", "example.com"));
    }

    // --- auth route composition: CSRF + headers on /api/auth/* ------------

    /// Routers as `main.rs` wires them: the auth sub-router layered with
    /// `security_middleware` (outermost), backed by a mock OIDC provider.
    async fn layered_auth_router() -> (
        Router,
        crate::auth::AppState,
        crate::auth::oidc::test_support::MockOidc,
    ) {
        use crate::auth::oidc::test_support::MockOidc;
        use crate::auth::test_support as ts;

        let mock = MockOidc::start().await;
        let forwarder = std::sync::Arc::new(
            crate::proxy::forwarder::test_support::MockForwarder::with_response(
                crate::proxy::forwarder::test_support::ok_json_response(br#"[]"#),
            ),
        );
        let state = ts::app_state_for_mock(&mock, forwarder);
        let router = crate::auth::handlers::routes()
            .with_state(state.clone())
            .layer(axum::middleware::from_fn(security_middleware));
        (router, state, mock)
    }

    #[tokio::test]
    async fn cross_site_logout_is_rejected_before_the_auth_handler_runs() {
        let (app, state, _mock) = layered_auth_router().await;
        let session_id = crate::auth::test_support::seed_session(
            &state,
            crate::auth::test_support::admin_session(crate::auth::session::now_unix()),
        );
        let cookie = crate::auth::test_support::session_cookie(&session_id);

        for (origin, sec_fetch_site) in [
            (Some("https://evil.example"), None),
            (None, Some("cross-site")),
        ] {
            let mut builder = Request::builder()
                .method("POST")
                .uri("/api/auth/logout")
                .header(header::HOST, "admin.example.com:4000")
                .header(header::COOKIE, &cookie);
            if let Some(origin) = origin {
                builder = builder.header(header::ORIGIN, origin);
            }
            if let Some(site) = sec_fetch_site {
                builder = builder.header("sec-fetch-site", site);
            }
            let res = app
                .clone()
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .expect("logout request");
            assert_eq!(res.status(), axum::http::StatusCode::FORBIDDEN);
            assert_common_headers(&res);
            assert_eq!(
                res.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store")
            );
            assert!(
                res.headers()
                    .get_all(header::SET_COOKIE)
                    .iter()
                    .next()
                    .is_none(),
                "CSRF rejection must not run logout's cookie clear"
            );
            let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"]["code"], serde_json::json!("access_denied"));
            // The handler never ran: the server-side session is intact.
            assert!(
                state.sessions.get(&session_id).is_some(),
                "rejected logout must not remove the session"
            );
        }

        // Same-origin Origin passes the CSRF check and the auth handler
        // runs: the session is removed and the logout envelope returned.
        let req = Request::builder()
            .method("POST")
            .uri("/api/auth/logout")
            .header(header::HOST, "admin.example.com:4000")
            .header(header::ORIGIN, "https://admin.example.com:4000")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let res = app.oneshot(req).await.expect("logout request");
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        assert_common_headers(&res);
        assert_eq!(
            res.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert!(state.sessions.get(&session_id).is_none());
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, serde_json::json!({ "ok": true }));
    }

    #[tokio::test]
    async fn auth_redirects_and_unauthenticated_session_carry_headers_and_no_store() {
        let (app, _state, mock) = layered_auth_router().await;
        let no_store = |res: &Response| {
            assert_eq!(
                res.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store")
            );
        };

        // Login 302 carries no-store + the standard headers.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/auth/login")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("login");
        assert_eq!(res.status(), axum::http::StatusCode::FOUND);
        assert_common_headers(&res);
        no_store(&res);
        let authorize_url = url::Url::parse(
            res.headers()
                .get(header::LOCATION)
                .expect("login location")
                .to_str()
                .unwrap(),
        )
        .expect("authorize url");
        let state_cookie = res
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find_map(|cookie| {
                cookie.split(';').next().and_then(|pair| {
                    pair.strip_prefix(&format!("{}=", crate::auth::cookie::STATE_COOKIE_NAME))
                        .map(str::to_string)
                })
            })
            .expect("state cookie");

        // Callback 302 (real mock authorize -> callback) carries no-store +
        // the standard headers.
        let callback_location = mock
            .authorize(&authorize_url)
            .await
            .expect("mock authorize");
        let parsed = url::Url::parse(&callback_location).expect("callback url");
        let uri = format!("{}?{}", parsed.path(), parsed.query().unwrap_or(""));
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&uri)
                    .header(
                        header::COOKIE,
                        format!("{}={state_cookie}", crate::auth::cookie::STATE_COOKIE_NAME),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("callback");
        assert_eq!(res.status(), axum::http::StatusCode::FOUND);
        assert_eq!(
            res.headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/")
        );
        assert_common_headers(&res);
        no_store(&res);

        // Unauthenticated GET /api/auth/session -> 401 no-store + headers.
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/auth/session")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("session");
        assert_eq!(res.status(), axum::http::StatusCode::UNAUTHORIZED);
        assert_common_headers(&res);
        no_store(&res);
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], serde_json::json!("session_expired"));
    }
}
