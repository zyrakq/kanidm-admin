// app/src/auth/cookie.rs
//
// Construction and parsing of the auth cookies:
//
//   * `__Host-kadmin_session`     — the opaque server-side session id
//     (why a session store exists: the OIDC refresh token never leaves
//     the server, so the browser only carries a random, revocable id);
//   * `__Host-kadmin_oidc_state`  — the OIDC `state` binding for one
//     in-flight login/step-up flow;
//   * `__Host-kadmin_oidc_popup`  — a short-lived `1` marker for a popup
//     step-up so callback failures land on `/reauth-complete`.
//
// Handled manually (no cookie crate). The `__Host-` prefix makes
// browsers only accept the cookies when they are Secure, have Path=/
// and carry no Domain attribute. That pins each cookie to the exact
// host (a sibling subdomain cannot shadow it with a more specific
// path); there is intentionally no Domain here.
//
// The session cookie is `SameSite=Strict`; the state cookie is
// `SameSite=Lax` because the OIDC provider redirects the browser back to
// the callback with a top-level GET navigation from another site. Both
// are HttpOnly so page scripts never see the session id.
//
// Parsing is deliberately strict: a duplicated cookie, an empty value,
// a value outside the base64url alphabet, or anything that is not a
// 43-character random token (32 bytes, see auth::oidc::random_token) is
// treated as "absent" instead of guessing which copy the browser meant.
// The callback compares the state cookie to the query state in constant
// time (see auth::session::state_matches).

use super::oidc::decode_random_token;

/// HttpOnly session cookie: opaque 43-character random session id.
pub const SESSION_COOKIE_NAME: &str = "__Host-kadmin_session";

/// HttpOnly cookie binding an in-flight OIDC flow to the browser that
/// started it (the OIDC `state` value).
pub const STATE_COOKIE_NAME: &str = "__Host-kadmin_oidc_state";

/// HttpOnly marker cookie set by a popup step-up (`/api/auth/reauth?popup=1`)
/// so callback failures that happen before the pending login resolves
/// still land on `/reauth-complete` instead of loading the whole app in
/// the popup. Cleared on every callback outcome and by a normal login.
pub const POPUP_COOKIE_NAME: &str = "__Host-kadmin_oidc_popup";

/// Lifetime of the state cookie in seconds. Matches the server-side
/// pending-login TTL (10 minutes).
pub const STATE_COOKIE_MAX_AGE_SECS: i64 = 600;

/// Lifetime of the popup marker cookie in seconds (same as the state
/// cookie / pending-login TTL).
pub const POPUP_COOKIE_MAX_AGE_SECS: i64 = 600;

/// The only accepted popup marker value (presence, not a secret).
const POPUP_COOKIE_VALUE: &str = "1";

/// True when `value` has the shape of a random token produced by
/// [`super::oidc::random_token`]: 43 base64url characters decoding to
/// exactly 32 bytes. Rejecting anything else before a lookup means a
/// bogus cookie value cannot be used to probe the session/pending maps.
fn is_random_token(value: &str) -> bool {
    if value.len() != 43 {
        return false;
    }
    matches!(decode_random_token(value), Ok(bytes) if bytes.len() == 32)
}

/// Build the Set-Cookie header value for the session cookie.
///
/// `max_age_secs`: remaining session seconds (the cookie
/// garbage-collects in sync with the server-side session). A negative
/// value is clamped to zero.
///
/// `__Host-` requires Secure, Path=/ and no Domain attribute; there is
/// intentionally no Domain here.
pub fn build_set_cookie(session_id: &str, max_age_secs: Option<i64>) -> String {
    let mut cookie =
        format!("{SESSION_COOKIE_NAME}={session_id}; HttpOnly; Secure; SameSite=Strict; Path=/");
    if let Some(secs) = max_age_secs {
        cookie.push_str("; Max-Age=");
        cookie.push_str(&secs.max(0).to_string());
    }
    cookie
}

/// Build the Set-Cookie header value that clears the session cookie.
pub fn build_clear_cookie() -> String {
    format!("{SESSION_COOKIE_NAME}=; HttpOnly; Secure; SameSite=Strict; Path=/; Max-Age=0")
}

/// Build the Set-Cookie header value for the OIDC state cookie.
///
/// `SameSite=Lax`: the provider sends the browser back to the callback
/// with a cross-site top-level GET, which a `Strict` cookie would not
/// accompany. `Max-Age` is the pending-login TTL (10 minutes).
pub fn build_set_state_cookie(state: &str) -> String {
    format!(
        "{STATE_COOKIE_NAME}={state}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={STATE_COOKIE_MAX_AGE_SECS}"
    )
}

/// Build the Set-Cookie header value that clears the OIDC state cookie.
pub fn build_clear_state_cookie() -> String {
    format!("{STATE_COOKIE_NAME}=; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=0")
}

/// Build the Set-Cookie header value for the popup step-up marker cookie.
///
/// `SameSite=Lax` like the state cookie (the provider redirects back with
/// a cross-site top-level GET); `Max-Age` matches the pending-login TTL.
pub fn build_set_popup_cookie() -> String {
    format!(
        "{POPUP_COOKIE_NAME}={POPUP_COOKIE_VALUE}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={POPUP_COOKIE_MAX_AGE_SECS}"
    )
}

/// Build the Set-Cookie header value that clears the popup marker cookie.
pub fn build_clear_popup_cookie() -> String {
    format!("{POPUP_COOKIE_NAME}=; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=0")
}

/// Extract one cookie's value from a `Cookie` header with strict rules.
///
/// - only pairs whose trimmed name equals `name` count;
/// - if `name` appears more than once the header is ambiguous and `None`
///   is returned (no first-match guessing);
/// - the trimmed value must be a well-formed 43-character random token.
///
/// Returns `None` when the cookie is absent, ambiguous, or malformed.
fn extract_cookie<'a>(cookie_header: &'a str, name: &str) -> Option<&'a str> {
    let mut found: Option<&str> = None;

    for pair in cookie_header.split(';') {
        let pair = pair.trim();
        let Some((pair_name, value)) = pair.split_once('=') else {
            continue;
        };
        if pair_name.trim() != name {
            continue;
        }
        if found.is_some() {
            // Duplicate cookie: refuse to guess which one wins.
            return None;
        }
        let value = value.trim();
        if !is_random_token(value) {
            return None;
        }
        found = Some(value);
    }

    found
}

/// Extract the session id from a `Cookie` header value.
pub fn extract_session_token(cookie_header: &str) -> Option<&str> {
    extract_cookie(cookie_header, SESSION_COOKIE_NAME)
}

/// Extract the OIDC state cookie value from a `Cookie` header value.
pub fn extract_state_token(cookie_header: &str) -> Option<&str> {
    extract_cookie(cookie_header, STATE_COOKIE_NAME)
}

/// Extract one exact-value marker cookie with strict rules: only pairs
/// whose trimmed name equals `name` count; duplicates are ambiguous
/// (`None`, no first-match guessing); the trimmed value must equal
/// `expected` exactly.
fn extract_marker_cookie<'a>(
    cookie_header: &'a str,
    name: &str,
    expected: &str,
) -> Option<&'a str> {
    let mut found: Option<&str> = None;

    for pair in cookie_header.split(';') {
        let pair = pair.trim();
        let Some((pair_name, value)) = pair.split_once('=') else {
            continue;
        };
        if pair_name.trim() != name {
            continue;
        }
        if found.is_some() {
            return None;
        }
        let value = value.trim();
        if value != expected {
            return None;
        }
        found = Some(value);
    }

    found
}

/// Extract the popup step-up marker cookie from a `Cookie` header value.
///
/// Strict: a duplicate marker, or a marker with any value other than the
/// exact `1`, is treated as absent (never a "truthy" guess).
pub fn extract_popup_marker(cookie_header: &str) -> Option<&str> {
    extract_marker_cookie(cookie_header, POPUP_COOKIE_NAME, POPUP_COOKIE_VALUE)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A valid 43-character random-token-shaped value for positive cases.
    fn token(seed: u8) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([seed; 32])
    }

    #[test]
    fn cookie_names_have_host_prefix() {
        assert_eq!(SESSION_COOKIE_NAME, "__Host-kadmin_session");
        assert_eq!(STATE_COOKIE_NAME, "__Host-kadmin_oidc_state");
    }

    #[test]
    fn session_set_cookie_contains_all_attributes() {
        let id = token(0x11);
        let cookie = build_set_cookie(&id, Some(3600));
        assert!(
            cookie.starts_with(&format!("__Host-kadmin_session={id};")),
            "cookie: {cookie}"
        );
        for attribute in [
            "HttpOnly",
            "Secure",
            "SameSite=Strict",
            "Path=/",
            "Max-Age=3600",
        ] {
            assert!(
                cookie.contains(attribute),
                "missing {attribute} in {cookie}"
            );
        }
        // __Host- prefix rules: Path=/ and no Domain attribute.
        assert!(!cookie.contains("Path=/api"), "cookie: {cookie}");
        assert!(!cookie.contains("Domain="), "cookie: {cookie}");
    }

    #[test]
    fn session_set_cookie_without_max_age_omits_attribute() {
        let cookie = build_set_cookie(&token(1), None);
        assert!(!cookie.contains("Max-Age"), "cookie: {cookie}");
    }

    #[test]
    fn session_clear_cookie_zeroes_max_age() {
        let cookie = build_clear_cookie();
        assert!(
            cookie.starts_with("__Host-kadmin_session=;"),
            "cookie: {cookie}"
        );
        assert!(cookie.contains("Max-Age=0"));
        assert!(cookie.contains("Path=/"));
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("Secure"));
        assert!(cookie.contains("SameSite=Strict"));
        assert!(!cookie.contains("Domain="), "cookie: {cookie}");
    }

    #[test]
    fn state_set_cookie_is_lax_and_ten_minutes() {
        let state = token(0x22);
        let cookie = build_set_state_cookie(&state);
        assert!(
            cookie.starts_with(&format!("__Host-kadmin_oidc_state={state};")),
            "cookie: {cookie}"
        );
        for attribute in [
            "HttpOnly",
            "Secure",
            "SameSite=Lax",
            "Path=/",
            "Max-Age=600",
        ] {
            assert!(cookie.contains(attribute), "missing {attribute}: {cookie}");
        }
        assert!(!cookie.contains("Domain="), "cookie: {cookie}");
        assert!(!cookie.contains("SameSite=Strict"), "cookie: {cookie}");
    }

    #[test]
    fn state_clear_cookie_zeroes_max_age() {
        let cookie = build_clear_state_cookie();
        assert!(
            cookie.starts_with("__Host-kadmin_oidc_state=;"),
            "cookie: {cookie}"
        );
        assert!(cookie.contains("Max-Age=0"));
        assert!(cookie.contains("SameSite=Lax"));
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("Secure"));
        assert!(cookie.contains("Path=/"));
        assert!(!cookie.contains("Domain="), "cookie: {cookie}");
    }

    #[test]
    fn extract_session_from_multi_cookie_header() {
        let id = token(3);
        let header = format!("theme=dark; {SESSION_COOKIE_NAME}={id}; other=x");
        assert_eq!(extract_session_token(&header), Some(id.as_str()));
    }

    #[test]
    fn extract_session_sole_cookie() {
        let id = token(4);
        assert_eq!(
            extract_session_token(&format!("{SESSION_COOKIE_NAME}={id}")),
            Some(id.as_str())
        );
    }

    #[test]
    fn extract_trims_name_and_value_whitespace() {
        let id = token(5);
        let header = format!("  {SESSION_COOKIE_NAME} =  {id}  ; other=1");
        assert_eq!(extract_session_token(&header), Some(id.as_str()));
    }

    #[test]
    fn extract_missing_returns_none() {
        assert_eq!(extract_session_token("theme=dark"), None);
    }

    #[test]
    fn old_plain_name_is_not_accepted() {
        let id = token(6);
        assert_eq!(extract_session_token(&format!("kadmin_session={id}")), None);
    }

    #[test]
    fn state_cookie_and_session_cookie_are_not_interchangeable() {
        let state = token(7);
        let session = token(8);
        let header = format!("{STATE_COOKIE_NAME}={state}; {SESSION_COOKIE_NAME}={session}");
        assert_eq!(extract_state_token(&header), Some(state.as_str()));
        assert_eq!(extract_session_token(&header), Some(session.as_str()));

        let state_only = format!("{STATE_COOKIE_NAME}={state}");
        assert_eq!(extract_session_token(&state_only), None);
        let session_only = format!("{SESSION_COOKIE_NAME}={session}");
        assert_eq!(extract_state_token(&session_only), None);
    }

    #[test]
    fn empty_value_returns_none() {
        assert_eq!(extract_session_token("__Host-kadmin_session="), None);
        assert_eq!(extract_session_token("__Host-kadmin_session=   "), None);
        assert_eq!(extract_state_token("__Host-kadmin_oidc_state="), None);
    }

    #[test]
    fn empty_header_returns_none() {
        assert_eq!(extract_session_token(""), None);
        assert_eq!(extract_session_token("   "), None);
        assert_eq!(extract_state_token(""), None);
    }

    #[test]
    fn duplicate_cookie_returns_none() {
        // Shadowing attempt: two session cookies -> ambiguous -> None.
        let first = token(9);
        let second = token(10);
        let header = format!("{SESSION_COOKIE_NAME}={first}; {SESSION_COOKIE_NAME}={second}");
        assert_eq!(extract_session_token(&header), None);

        // Even identical duplicates are treated as ambiguous rather than
        // first-match.
        let identical = format!("{SESSION_COOKIE_NAME}={first}; {SESSION_COOKIE_NAME}={first}");
        assert_eq!(extract_session_token(&identical), None);

        let state_header = format!("{STATE_COOKIE_NAME}={first}; {STATE_COOKIE_NAME}={second}");
        assert_eq!(extract_state_token(&state_header), None);
    }

    #[test]
    fn rejects_bad_charset_and_short_values() {
        for bad in [
            "__Host-kadmin_session=tok en",
            "__Host-kadmin_session=tok\nen",
            "__Host-kadmin_session=tok\\en",
            "__Host-kadmin_session=tok\"en",
            "__Host-kadmin_session=tok%20en",
            "__Host-kadmin_session=tok=padding",
            "__Host-kadmin_session=tok/ok",
            "__Host-kadmin_session=tok+ok",
            // Old JWS-shaped value (dots are not part of a random token).
            "__Host-kadmin_session=eyJhbGciOiJFUzI1NiJ9.a-b_C.0123456789",
            // 43 characters but invalid base64url length/decoding.
            "__Host-kadmin_session=short",
        ] {
            assert_eq!(extract_session_token(bad), None, "header: {bad:?}");
        }
    }

    #[test]
    fn accepts_random_token_shape() {
        let id = token(11);
        assert_eq!(id.len(), 43);
        let header = format!("{SESSION_COOKIE_NAME}={id}");
        assert_eq!(extract_session_token(&header), Some(id.as_str()));
    }

    #[test]
    fn popup_set_cookie_contains_all_attributes() {
        let cookie = build_set_popup_cookie();
        assert!(
            cookie.starts_with("__Host-kadmin_oidc_popup=1;"),
            "cookie: {cookie}"
        );
        for attribute in [
            "HttpOnly",
            "Secure",
            "SameSite=Lax",
            "Path=/",
            "Max-Age=600",
        ] {
            assert!(cookie.contains(attribute), "missing {attribute}: {cookie}");
        }
        assert!(!cookie.contains("Domain="), "cookie: {cookie}");
        assert!(!cookie.contains("SameSite=Strict"), "cookie: {cookie}");
    }

    #[test]
    fn popup_clear_cookie_zeroes_max_age() {
        let cookie = build_clear_popup_cookie();
        assert!(
            cookie.starts_with("__Host-kadmin_oidc_popup=;"),
            "cookie: {cookie}"
        );
        assert!(cookie.contains("Max-Age=0"));
        assert!(cookie.contains("SameSite=Lax"));
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("Secure"));
        assert!(cookie.contains("Path=/"));
        assert!(!cookie.contains("Domain="), "cookie: {cookie}");
    }

    #[test]
    fn popup_marker_extraction_is_strict() {
        assert_eq!(
            extract_popup_marker("__Host-kadmin_oidc_popup=1"),
            Some("1")
        );
        assert_eq!(
            extract_popup_marker("theme=dark; __Host-kadmin_oidc_popup=1; other=x"),
            Some("1")
        );
        // Missing, empty header, or any value other than exactly 1.
        assert_eq!(extract_popup_marker(""), None);
        assert_eq!(extract_popup_marker("theme=dark"), None);
        for header in [
            "__Host-kadmin_oidc_popup=",
            "__Host-kadmin_oidc_popup=0",
            "__Host-kadmin_oidc_popup=true",
            "__Host-kadmin_oidc_popup=yes",
            "__Host-kadmin_oidc_popup=2",
            "__Host-kadmin_oidc_popup=11",
            "__Host-kadmin_oidc_popup=1x",
            "__Host-kadmin_oidc_popup=1; __Host-kadmin_oidc_popup=1",
            "__Host-kadmin_oidc_popup=1; __Host-kadmin_oidc_popup=0",
            "__Host-kadmin_oidc_popup=0; __Host-kadmin_oidc_popup=1",
        ] {
            assert_eq!(extract_popup_marker(header), None, "header: {header:?}");
        }
    }
}
