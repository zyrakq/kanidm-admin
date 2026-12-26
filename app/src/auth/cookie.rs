// app/src/auth/cookie.rs
//
// Construction and parsing of the `__Host-kadmin_session` cookie. Handled
// manually (no cookie crate): there is exactly one cookie, and a pure
// string builder is trivially unit-testable. The Kanidm JWS token uses
// only base64url characters plus '.', all cookie-value safe, so no
// quoting is required.
//
// The cookie uses the `__Host-` prefix, which browsers only accept when
// the cookie is Secure, has Path=/ and carries no Domain attribute.
// That pins the cookie to the exact host (a sibling subdomain cannot
// shadow it with a more specific path). Parsing is deliberately strict:
// an ambiguous (duplicate) cookie or a value outside the JWS compact
// alphabet is treated as "no session" instead of guessing which copy
// the browser meant.

pub const SESSION_COOKIE_NAME: &str = "__Host-kadmin_session";

/// Build the Set-Cookie header value for the session token.
///
/// `max_age_secs`: remaining session seconds (cookie garbage-collects in
/// sync with the Kanidm session). `None` omits Max-Age entirely — the
/// cookie then lives for the browser session (token without expiry).
///
/// `__Host-` requires Secure, Path=/ and no Domain attribute; there is
/// intentionally no Domain here.
pub fn build_set_cookie(token: &str, max_age_secs: Option<i64>) -> String {
    let mut cookie =
        format!("{SESSION_COOKIE_NAME}={token}; HttpOnly; Secure; SameSite=Strict; Path=/");
    if let Some(secs) = max_age_secs {
        cookie.push_str("; Max-Age=");
        cookie.push_str(&secs.to_string());
    }
    cookie
}

/// Build the Set-Cookie header value that clears the session cookie.
pub fn build_clear_cookie() -> String {
    format!("{SESSION_COOKIE_NAME}=; HttpOnly; Secure; SameSite=Strict; Path=/; Max-Age=0")
}

/// True for the characters allowed in a JWS compact serialization value:
/// base64url (`A-Za-z0-9-_`) plus the `.` segment separators.
fn is_session_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' || byte == b'.'
}

/// Extract the session token from a Cookie header value.
///
/// Strict parsing:
/// - only pairs whose trimmed name equals [`SESSION_COOKIE_NAME`] count;
/// - if the session cookie appears more than once the header is
///   ambiguous and `None` is returned (no first-match guessing);
/// - the trimmed value must be non-empty and contain only base64url
///   characters and `.` (JWS compact serialization); anything else is
///   treated as absent.
///
/// Returns None when the cookie is absent, ambiguous, or malformed.
pub fn extract_session_token(cookie_header: &str) -> Option<&str> {
    let mut found: Option<&str> = None;

    for pair in cookie_header.split(';') {
        let pair = pair.trim();
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        if name.trim() != SESSION_COOKIE_NAME {
            continue;
        }
        if found.is_some() {
            // Duplicate session cookie: refuse to guess which one wins.
            return None;
        }
        let value = value.trim();
        if value.is_empty() || !value.bytes().all(is_session_token_byte) {
            return None;
        }
        found = Some(value);
    }

    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_name_has_host_prefix() {
        assert_eq!(SESSION_COOKIE_NAME, "__Host-kadmin_session");
    }

    #[test]
    fn set_cookie_contains_all_attributes() {
        let cookie = build_set_cookie("abc.def_ghi-jkl", Some(3600));
        assert!(
            cookie.starts_with("__Host-kadmin_session=abc.def_ghi-jkl;"),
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
    fn set_cookie_without_max_age_omits_attribute() {
        let cookie = build_set_cookie("tok", None);
        assert!(!cookie.contains("Max-Age"), "cookie: {cookie}");
    }

    #[test]
    fn clear_cookie_zeroes_max_age() {
        let cookie = build_clear_cookie();
        assert!(
            cookie.starts_with("__Host-kadmin_session=;"),
            "cookie: {cookie}"
        );
        assert!(cookie.contains("Max-Age=0"));
        assert!(cookie.contains("Path=/"));
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("Secure"));
        assert!(!cookie.contains("Domain="), "cookie: {cookie}");
    }

    #[test]
    fn extract_token_from_multi_cookie_header() {
        let header = "theme=dark; __Host-kadmin_session=abc.def; other=x";
        assert_eq!(extract_session_token(header), Some("abc.def"));
    }

    #[test]
    fn extract_token_sole_cookie() {
        assert_eq!(
            extract_session_token("__Host-kadmin_session=tok"),
            Some("tok")
        );
    }

    #[test]
    fn extract_token_trims_name_and_value_whitespace() {
        assert_eq!(
            extract_session_token("  __Host-kadmin_session =  abc.def  ; other=1"),
            Some("abc.def")
        );
    }

    #[test]
    fn extract_token_missing_returns_none() {
        assert_eq!(extract_session_token("theme=dark"), None);
    }

    #[test]
    fn extract_token_old_plain_name_is_not_accepted() {
        assert_eq!(extract_session_token("kadmin_session=abc.def"), None);
    }

    #[test]
    fn extract_token_empty_value_returns_none() {
        assert_eq!(extract_session_token("__Host-kadmin_session="), None);
        assert_eq!(extract_session_token("__Host-kadmin_session=   "), None);
    }

    #[test]
    fn extract_token_empty_header_returns_none() {
        assert_eq!(extract_session_token(""), None);
        assert_eq!(extract_session_token("   "), None);
    }

    #[test]
    fn extract_token_duplicate_cookie_returns_none() {
        // Shadowing attempt: two session cookies -> ambiguous -> None.
        let header = "__Host-kadmin_session=first.tok; __Host-kadmin_session=second.tok";
        assert_eq!(extract_session_token(header), None);

        // Even identical duplicates are treated as ambiguous rather than
        // first-match.
        let identical = "__Host-kadmin_session=same.tok; __Host-kadmin_session=same.tok";
        assert_eq!(extract_session_token(identical), None);
    }

    #[test]
    fn extract_token_rejects_bad_charset() {
        for bad in [
            "__Host-kadmin_session=tok en",
            "__Host-kadmin_session=tok\nen",
            "__Host-kadmin_session=tok\\en",
            "__Host-kadmin_session=tok\"en",
            "__Host-kadmin_session=tok%20en",
            "__Host-kadmin_session=tok=padding",
            "__Host-kadmin_session=tok/ok",
            "__Host-kadmin_session=tok+ok",
        ] {
            assert_eq!(extract_session_token(bad), None, "header: {bad:?}");
        }
    }

    #[test]
    fn extract_token_accepts_full_jws_alphabet() {
        let token = "eyJhbGciOiJFUzI1NiJ9.a-b_C.0123456789";
        let header = format!("__Host-kadmin_session={token}");
        assert_eq!(extract_session_token(&header), Some(token));
    }
}
