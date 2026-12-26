// app/src/proxy/allowlist.rs
//
// Path/method allowlist for the reverse proxy, plus normalization of the
// raw upstream request target. Anything not explicitly allowed is
// rejected with 403 access_denied BEFORE any upstream call.

use axum::http::Method;

/// Dummy origin used only to parse/relativize the incoming request target.
/// Never contacted; its only job is to make `url::Url` normalize the path
/// exactly the way the upstream URL would be normalized later.
const DUMMY_BASE: &str = "https://kanidm.invalid";

/// A parsed, normalized upstream request target: path and optional query,
/// both derived from `url::Url` rather than from the raw string. The
/// forwarder concatenates this onto the Kanidm base URL; the raw request
/// target is never re-used after normalization (KA-04).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamTarget {
    pub path: String,
    pub query: Option<String>,
}

impl UpstreamTarget {
    /// `path` or `path?query`, the exact form handed to the forwarder.
    pub fn path_and_query(&self) -> String {
        match &self.query {
            Some(query) => format!("{}?{}", self.path, query),
            None => self.path.clone(),
        }
    }
}

/// Parse and normalize the raw request target (the request URI after the
/// `/api/kanidm` prefix has been stripped) into the exact path+query that
/// will be allowlisted and forwarded.
///
/// Rejection rules (all fail closed -> caller answers 403 access_denied):
/// - the raw target is not an absolute path starting with `/`
/// - parsing would change the origin (scheme/host/port) — e.g. `//host/x`
/// - the raw path or the normalized path contains a backslash or a
///   NUL/control character (`url` turns `\` into `/` for special schemes,
///   so both sides are checked)
/// - the normalized path contains an empty segment (`//`)
/// - the raw path or normalized path contains a percent-encoded slash or
///   backslash (`%2f`, `%2F`, `%5c`, `%5C`), which `url` leaves encoded and
///   which upstream servers may decode into a different path
///
/// Query strings are preserved verbatim apart from `url`'s own query
/// escaping; the raw path is never forwarded.
pub fn normalize_upstream_target(raw: &str) -> Result<UpstreamTarget, ()> {
    if !raw.starts_with('/') {
        return Err(());
    }
    let raw_path = raw.split(['?', '#']).next().unwrap_or("");
    if has_forbidden_path_bytes(raw_path) {
        return Err(());
    }

    let base = url::Url::parse(DUMMY_BASE).expect("static dummy base URL");
    let parsed = base.join(raw).map_err(|_| ())?;

    // Parsing must not move us off the configured Kanidm origin.
    if parsed.scheme() != base.scheme()
        || parsed.host_str() != base.host_str()
        || parsed.port() != base.port()
    {
        return Err(());
    }

    let path = parsed.path().to_string();
    if has_forbidden_path_bytes(&path) || path.contains("//") {
        return Err(());
    }

    Ok(UpstreamTarget {
        path,
        query: parsed.query().map(str::to_string),
    })
}

/// Characters/escape sequences that must never appear in a proxy path:
/// a backslash, a literal control char, or a percent-encoded separator
/// (`/`, `\`) or control byte (`%00`-`%1f`, `%7f`).
fn has_forbidden_path_bytes(path: &str) -> bool {
    if path.contains('\\') || path.chars().any(char::is_control) {
        return true;
    }
    let bytes = path.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'%' {
            if let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                let decoded = (hi << 4) | lo;
                if decoded == b'/' || decoded == b'\\' || decoded < 0x20 || decoded == 0x7f {
                    return true;
                }
                i += 3;
                continue;
            }
        }
        i += 1;
    }
    false
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// True when the method + path may be forwarded to Kanidm.
///
/// - any method under /v1/ or /scim/v1/ (the API surface)
/// - GET/HEAD under /ui/images/ (oauth2 + domain images)
///
/// `path` must be the normalized path from [`normalize_upstream_target`],
/// never the raw request target.
pub fn is_allowed(method: &Method, path: &str) -> bool {
    if path.starts_with("/v1/") || path.starts_with("/scim/v1/") {
        return true;
    }
    if path.starts_with("/ui/images/") && (method == Method::GET || method == Method::HEAD) {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn norm(raw: &str) -> Result<String, ()> {
        normalize_upstream_target(raw).map(|t| t.path_and_query())
    }

    #[test]
    fn v1_prefix_allowed_for_all_methods() {
        for method in [
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
        ] {
            assert!(is_allowed(&method, "/v1/person"), "{method}");
            assert!(is_allowed(&method, "/v1/oauth2/rs/_image"), "{method}");
        }
    }

    #[test]
    fn scim_prefix_allowed() {
        assert!(is_allowed(&Method::GET, "/scim/v1/Application"));
        assert!(is_allowed(&Method::POST, "/scim/v1/Application"));
    }

    #[test]
    fn images_allowed_for_get_and_head_only() {
        assert!(is_allowed(&Method::GET, "/ui/images/oauth2/rs"));
        assert!(is_allowed(&Method::HEAD, "/ui/images/domain"));
        assert!(!is_allowed(&Method::POST, "/ui/images/domain"));
        assert!(!is_allowed(&Method::DELETE, "/ui/images/oauth2/rs"));
    }

    #[test]
    fn everything_else_denied() {
        assert!(!is_allowed(&Method::GET, "/v1")); // bare /v1 (no slash)
        assert!(!is_allowed(&Method::GET, "/ui/login"));
        assert!(!is_allowed(&Method::POST, "/raw/create"));
        assert!(!is_allowed(&Method::GET, "/admin"));
        assert!(!is_allowed(&Method::GET, "/"));
    }

    // --- normalization (KA-04) -------------------------------------------

    #[test]
    fn normal_paths_are_unchanged() {
        assert_eq!(norm("/v1/person/x"), Ok("/v1/person/x".to_string()));
        assert_eq!(norm("/v1/person"), Ok("/v1/person".to_string()));
        assert_eq!(
            norm("/scim/v1/Application/x"),
            Ok("/scim/v1/Application/x".to_string())
        );
        assert_eq!(
            norm("/ui/images/oauth2/rs"),
            Ok("/ui/images/oauth2/rs".to_string())
        );
    }

    #[test]
    fn query_strings_are_preserved() {
        assert_eq!(norm("/v1/person/x?y=1"), Ok("/v1/person/x?y=1".to_string()));
        // A traversal-looking query must stay a query value, not a path.
        assert_eq!(
            norm("/v1/person?x=/../ui"),
            Ok("/v1/person?x=/../ui".to_string())
        );
        assert_eq!(
            norm("/v1/person/_search?s=a%20b&limit=5"),
            Ok("/v1/person/_search?s=a%20b&limit=5".to_string())
        );
    }

    #[test]
    fn dot_segments_are_resolved_before_allowlisting() {
        // Plain dot-segment traversal: normalized to /ui/login, which the
        // allowlist then rejects.
        assert_eq!(norm("/v1/../ui/login"), Ok("/ui/login".to_string()));
        assert!(!is_allowed(
            &Method::GET,
            &normalize_upstream_target("/v1/../ui/login")
                .expect("parses")
                .path
        ));

        // Percent-encoded dot segments: url resolves %2e%2e like ..
        assert_eq!(norm("/v1/%2e%2e/ui/login"), Ok("/ui/login".to_string()));
        assert_eq!(
            norm("/v1/%2e%2e/%2e%2e/oauth2/token"),
            Ok("/oauth2/token".to_string())
        );
        assert_eq!(norm("/v1/./person"), Ok("/v1/person".to_string()));
    }

    #[test]
    fn percent_encoded_separators_are_rejected() {
        for raw in [
            "/v1/../..%2f..%2foauth2/token",
            "/v1/%2fui/login",
            "/v1/%2Fui/login",
            "/v1/..%5c..%5cui/login",
            "/v1/..%5Cui/login",
            "/v1/person/%2e%2e%2f%2e%2e%2fui",
        ] {
            assert_eq!(norm(raw), Err(()), "raw: {raw}");
        }
    }

    #[test]
    fn backslash_control_and_double_slash_rejected() {
        for raw in [
            "/v1/..\\..\\ui/login",
            "/v1/\\../ui/login",
            "/v1/per\0son",
            "/v1/per\nson",
            "/v1/per%00son",
            "/v1//person",
            "/v1/person/..//ui",
        ] {
            assert_eq!(norm(raw), Err(()), "raw: {raw}");
        }
    }

    #[test]
    fn non_absolute_and_origin_changing_targets_rejected() {
        assert_eq!(norm(""), Err(()));
        assert_eq!(norm("v1/person"), Err(()));
        assert_eq!(norm("https://kanidm.invalid/v1/person"), Err(()));
        // Scheme-relative: starts with '/' but would change the host.
        assert_eq!(norm("//evil.example/v1/person"), Err(()));
        assert_eq!(norm("//evil.example"), Err(()));
        // Query-only doubles as origin change.
        assert_eq!(norm("//evil.example?x=/v1/"), Err(()));
    }

    #[test]
    fn image_get_allowed_post_denied() {
        let target = normalize_upstream_target("/ui/images/domain").expect("parses");
        assert!(is_allowed(&Method::GET, &target.path));
        assert!(!is_allowed(&Method::POST, &target.path));
    }
}
