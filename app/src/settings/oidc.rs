// app/src/settings/oidc.rs
//
// [oidc] section: sign-in and session policy for the Kanidm OIDC
// provider the app delegates authentication to. Every field is
// defaulted so the config layer deserializes in dev/testcontainer mode,
// where the container provisioning fills client_id / client_secret in
// at runtime; `OidcSettings::validate` is the mandatory startup gate
// that rejects an incomplete or unsafe configuration with a message
// naming the offending `[oidc]` key.

use std::fmt;

use serde::Deserialize;
use url::Url;

use super::secret::SecretString;

/// Path the OIDC provider redirects the browser back to. The
/// configured `[oidc] redirect_uri` must use exactly this path.
pub const CALLBACK_PATH: &str = "/api/auth/oidc/callback";

/// Default admin group names: a user must be a member of at least one
/// of these Kanidm groups to be allowed in.
pub const DEFAULT_ADMIN_GROUPS: &[&str] = &["idm_admins"];

/// Default scope list. `openid` is required for OIDC; `groups_name`
/// makes the `groups` claim carry group *names* (the `groups` scope
/// would yield uuid/spn values instead) which the admin gate needs.
pub const DEFAULT_SCOPES: &[&str] = &["openid", "profile", "groups_name"];

/// Default recent-authentication window for writes, in seconds.
pub const DEFAULT_WRITE_WINDOW_SECS: u64 = 600;

/// Default absolute session lifetime, in seconds (12 hours).
pub const DEFAULT_SESSION_MAX_AGE_SECS: u64 = 43_200;

/// Upper bound for `[oidc] write_window_secs`.
pub const MAX_WRITE_WINDOW_SECS: u64 = 3_600;

/// Upper bound for `[oidc] session_max_age_secs` (7 days).
pub const MAX_SESSION_MAX_AGE_SECS: u64 = 604_800;

/// `[oidc]` configuration section.
#[derive(Clone, Deserialize)]
pub struct OidcSettings {
    /// OAuth2 client id of the confidential Kanidm OAuth2 client.
    /// Also part of the derived discovery URL and expected issuer.
    #[serde(default)]
    pub client_id: String,
    /// OAuth2 client secret (Basic auth at the token endpoint).
    /// Secret: redacted in `Debug`, never logged or echoed.
    #[serde(default)]
    pub client_secret: SecretString,
    /// Absolute callback URL registered with the OAuth2 client, e.g.
    /// `https://admin.example.com/api/auth/oidc/callback`. Must be
    /// https, or http on a loopback host for development, with no
    /// fragment and the path [`CALLBACK_PATH`].
    #[serde(default)]
    pub redirect_uri: String,
    /// Kanidm groups whose members may sign in. Non-empty; the login
    /// and every token refresh check the ID token `groups` claim
    /// against this list.
    #[serde(default = "default_admin_groups")]
    pub admin_groups: Vec<String>,
    /// Scopes requested at the authorization endpoint. Must contain
    /// `openid` and `groups_name`.
    #[serde(default = "default_scopes")]
    pub scopes: Vec<String>,
    /// Recent-authentication window for writes: a write is allowed
    /// while `now < auth_time + write_window_secs`. 1..=3600.
    #[serde(default = "default_write_window_secs")]
    pub write_window_secs: u64,
    /// Absolute session lifetime in seconds, independent of refreshes.
    /// >= `write_window_secs` and <= 604800.
    #[serde(default = "default_session_max_age_secs")]
    pub session_max_age_secs: u64,
}

impl Default for OidcSettings {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            client_secret: SecretString::default(),
            redirect_uri: String::new(),
            admin_groups: default_admin_groups(),
            scopes: default_scopes(),
            write_window_secs: DEFAULT_WRITE_WINDOW_SECS,
            session_max_age_secs: DEFAULT_SESSION_MAX_AGE_SECS,
        }
    }
}

impl fmt::Debug for OidcSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OidcSettings")
            .field("client_id", &self.client_id)
            // `SecretString`'s Debug prints `***`.
            .field("client_secret", &self.client_secret)
            .field("redirect_uri", &self.redirect_uri)
            .field("admin_groups", &self.admin_groups)
            .field("scopes", &self.scopes)
            .field("write_window_secs", &self.write_window_secs)
            .field("session_max_age_secs", &self.session_max_age_secs)
            .finish()
    }
}

impl OidcSettings {
    /// Validate the section; called at startup once the effective
    /// configuration is known. Every error string names the offending
    /// `[oidc]` key.
    pub fn validate(&self) -> Result<(), String> {
        validate_client_id(&self.client_id)?;
        validate_client_secret(&self.client_secret)?;
        validate_redirect_uri(&self.redirect_uri)?;
        validate_admin_groups(&self.admin_groups)?;
        validate_scopes(&self.scopes)?;

        if self.write_window_secs == 0 || self.write_window_secs > MAX_WRITE_WINDOW_SECS {
            return Err(format!(
                "[oidc] write_window_secs is {} but must be between 1 and {MAX_WRITE_WINDOW_SECS}",
                self.write_window_secs
            ));
        }
        if self.session_max_age_secs < self.write_window_secs {
            return Err(format!(
                "[oidc] session_max_age_secs ({}) must be >= [oidc] write_window_secs ({})",
                self.session_max_age_secs, self.write_window_secs
            ));
        }
        if self.session_max_age_secs > MAX_SESSION_MAX_AGE_SECS {
            return Err(format!(
                "[oidc] session_max_age_secs is {} but must be <= {MAX_SESSION_MAX_AGE_SECS}",
                self.session_max_age_secs
            ));
        }
        Ok(())
    }

    /// Space-separated scope string for the authorization request.
    pub fn scope_string(&self) -> String {
        self.scopes.join(" ")
    }

    /// Derived discovery URL:
    /// `{kanidm_url}/oauth2/openid/{client_id}/.well-known/openid-configuration`.
    ///
    /// `client_id` must have passed [`OidcSettings::validate`] (its
    /// charset keeps it safe as a URL path segment).
    pub fn discovery_url(&self, kanidm_url: &str) -> String {
        format!(
            "{}/.well-known/openid-configuration",
            self.expected_issuer(kanidm_url)
        )
    }

    /// Expected ID token `issuer` (and the `issuer` the discovery
    /// document must advertise): `{kanidm_url}/oauth2/openid/{client_id}`,
    /// no trailing slash.
    pub fn expected_issuer(&self, kanidm_url: &str) -> String {
        format!(
            "{}/oauth2/openid/{}",
            kanidm_url.trim_end_matches('/'),
            self.client_id
        )
    }

    /// True when `name` names one of the configured `[oidc] admin_groups`.
    ///
    /// Matching is case-insensitive, tolerates a `name@realm` value by
    /// comparing the local part only, and ignores values shaped like a
    /// hyphenated UUID (the `groups` claim can carry uuid/spn values
    /// depending on the granted scopes).
    pub fn is_admin_group(&self, name: &str) -> bool {
        let Some(candidate) = clean_group_name(name) else {
            return false;
        };
        self.admin_groups
            .iter()
            .any(|admin| group_local_part(admin).eq_ignore_ascii_case(&candidate))
    }
}

/// Local part of a `name@realm` group value (the whole value when there
/// is no `@`).
pub(crate) fn group_local_part(value: &str) -> &str {
    value.split('@').next().unwrap_or(value)
}

/// True when `value` looks like a hyphenated (8-4-4-4-12) hex UUID.
pub(crate) fn looks_like_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(index, byte)| match index {
        8 | 13 | 18 | 23 => *byte == b'-',
        _ => byte.is_ascii_hexdigit(),
    })
}

/// Clean a `groups` claim value for storage/comparison: strip a
/// `@realm` suffix and drop values that look like a hyphenated UUID.
/// Returns `None` when the value carries no group *name*.
pub(crate) fn clean_group_name(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let local = group_local_part(trimmed);
    if local.is_empty() || looks_like_uuid(local) {
        return None;
    }
    Some(local.to_string())
}

fn validate_client_id(value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err("[oidc] client_id must not be empty".to_string());
    }
    if value.len() > 128 {
        return Err("[oidc] client_id must be at most 128 characters".to_string());
    }
    if value == "." || value == ".." {
        return Err(format!("[oidc] client_id {value:?} is not allowed"));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
    {
        return Err(format!(
            "[oidc] client_id {value:?} contains characters outside [A-Za-z0-9_.-] (it becomes part of the discovery URL path)"
        ));
    }
    Ok(())
}

fn validate_client_secret(secret: &SecretString) -> Result<(), String> {
    let value = secret.expose();
    if value.trim().is_empty() {
        return Err("[oidc] client_secret must not be empty".to_string());
    }
    if value.chars().any(char::is_control) {
        return Err("[oidc] client_secret must not contain control characters".to_string());
    }
    Ok(())
}

fn validate_redirect_uri(value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err("[oidc] redirect_uri must not be empty".to_string());
    }
    let parsed = Url::parse(value)
        .map_err(|error| format!("[oidc] redirect_uri {value:?} is not a valid URL: {error}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("[oidc] redirect_uri must not embed credentials".to_string());
    }
    if parsed.fragment().is_some() {
        return Err("[oidc] redirect_uri must not contain a fragment".to_string());
    }
    if parsed.host_str().is_none() {
        return Err("[oidc] redirect_uri must be an absolute URL with a host".to_string());
    }
    if parsed.path() != CALLBACK_PATH {
        return Err(format!(
            "[oidc] redirect_uri path must be exactly {CALLBACK_PATH} (got {:?})",
            parsed.path()
        ));
    }
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if is_loopback_host(&parsed) => Ok(()),
        "http" => Err(format!(
            "[oidc] redirect_uri {value:?} uses plain http on a non-loopback host; use https (http is allowed for localhost/127.0.0.1/[::1] development setups)"
        )),
        other => Err(format!(
            "[oidc] redirect_uri uses unsupported scheme {other:?}; only https (or loopback http) is allowed"
        )),
    }
}

/// True when the URL's host is a loopback host: `localhost`, an IPv4/IPv6
/// loopback literal.
pub(crate) fn is_loopback_host(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

fn validate_admin_groups(groups: &[String]) -> Result<(), String> {
    if groups.is_empty() {
        return Err("[oidc] admin_groups must not be empty".to_string());
    }
    for group in groups {
        if group.is_empty() || group.trim() != group {
            return Err(format!(
                "[oidc] admin_groups entry {group:?} must be non-empty without surrounding whitespace"
            ));
        }
        if group.len() > 256 {
            return Err("[oidc] admin_groups entries must be at most 256 characters".to_string());
        }
        if group.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(format!(
                "[oidc] admin_groups entry {group:?} must not contain whitespace or control characters"
            ));
        }
    }
    Ok(())
}

fn validate_scopes(scopes: &[String]) -> Result<(), String> {
    if scopes.is_empty() {
        return Err("[oidc] scopes must not be empty".to_string());
    }
    for scope in scopes {
        if scope.is_empty() {
            return Err("[oidc] scopes must not contain empty entries".to_string());
        }
        if !scope
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
        {
            return Err(format!(
                "[oidc] scopes entry {scope:?} contains characters outside [A-Za-z0-9_.:-]"
            ));
        }
    }
    if !scopes.iter().any(|scope| scope == "openid") {
        return Err("[oidc] scopes must contain \"openid\"".to_string());
    }
    if !scopes.iter().any(|scope| scope == "groups_name") {
        return Err(
            "[oidc] scopes must contain \"groups_name\" (the admin group gate reads group names from the ID token \"groups\" claim)"
                .to_string(),
        );
    }
    Ok(())
}

fn default_admin_groups() -> Vec<String> {
    DEFAULT_ADMIN_GROUPS
        .iter()
        .map(|group| group.to_string())
        .collect()
}

fn default_scopes() -> Vec<String> {
    DEFAULT_SCOPES
        .iter()
        .map(|scope| scope.to_string())
        .collect()
}

fn default_write_window_secs() -> u64 {
    DEFAULT_WRITE_WINDOW_SECS
}

fn default_session_max_age_secs() -> u64 {
    DEFAULT_SESSION_MAX_AGE_SECS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_settings() -> OidcSettings {
        OidcSettings {
            client_id: "kanidm-admin".to_string(),
            client_secret: SecretString::from("mock-client-secret"),
            redirect_uri: "https://admin.example.com/api/auth/oidc/callback".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn defaults_match_the_contract() {
        let settings = OidcSettings::default();
        assert_eq!(settings.client_id, "");
        assert!(settings.client_secret.is_empty());
        assert_eq!(settings.redirect_uri, "");
        assert_eq!(settings.admin_groups, vec!["idm_admins".to_string()]);
        assert_eq!(
            settings.scopes,
            vec![
                "openid".to_string(),
                "profile".to_string(),
                "groups_name".to_string()
            ]
        );
        assert_eq!(settings.write_window_secs, 600);
        assert_eq!(settings.session_max_age_secs, 43_200);
    }

    #[test]
    fn valid_settings_pass_validation() {
        valid_settings().validate().expect("valid settings");
    }

    #[test]
    fn validation_rejects_empty_client_id() {
        let mut settings = valid_settings();
        settings.client_id = String::new();
        let error = settings.validate().expect_err("empty client_id");
        assert!(error.contains("[oidc] client_id"), "{error}");
    }

    #[test]
    fn validation_rejects_client_id_path_characters() {
        for value in [
            "a/b",
            "a b",
            "a?b",
            "a#b",
            "%2e",
            "..",
            ".",
            "idm_admin@realm",
        ] {
            let mut settings = valid_settings();
            settings.client_id = value.to_string();
            let error = settings.validate().expect_err(value);
            assert!(error.contains("[oidc] client_id"), "{value}: {error}");
        }
    }

    #[test]
    fn validation_rejects_empty_or_control_client_secret() {
        let mut settings = valid_settings();
        settings.client_secret = SecretString::from("");
        let error = settings.validate().expect_err("empty secret");
        assert!(error.contains("[oidc] client_secret"), "{error}");

        let mut settings = valid_settings();
        settings.client_secret = SecretString::from("secret\r\nX-Evil: 1");
        let error = settings.validate().expect_err("control chars");
        assert!(error.contains("[oidc] client_secret"), "{error}");
        assert!(!error.contains("X-Evil"), "error must not leak the secret");
    }

    #[test]
    fn validation_rejects_empty_redirect_uri() {
        let mut settings = valid_settings();
        settings.redirect_uri = String::new();
        let error = settings.validate().expect_err("empty redirect_uri");
        assert!(error.contains("[oidc] redirect_uri"), "{error}");
    }

    #[test]
    fn validation_accepts_loopback_http_redirect_uri() {
        for uri in [
            "http://localhost:4000/api/auth/oidc/callback",
            "http://127.0.0.1:4000/api/auth/oidc/callback",
            "http://[::1]:4000/api/auth/oidc/callback",
        ] {
            let mut settings = valid_settings();
            settings.redirect_uri = uri.to_string();
            settings.validate().expect(uri);
        }
    }

    #[test]
    fn validation_rejects_non_loopback_http_redirect_uri() {
        let mut settings = valid_settings();
        settings.redirect_uri = "http://admin.example.com/api/auth/oidc/callback".to_string();
        let error = settings.validate().expect_err("plain http");
        assert!(error.contains("[oidc] redirect_uri"), "{error}");
    }

    #[test]
    fn validation_rejects_redirect_uri_wrong_path_fragment_scheme() {
        for uri in [
            "https://admin.example.com/api/auth/callback",
            "https://admin.example.com/api/auth/oidc/callback/extra",
            "https://admin.example.com/",
            "https://admin.example.com/api/auth/oidc/callback#frag",
            "ftp://admin.example.com/api/auth/oidc/callback",
            "https://user:pw@admin.example.com/api/auth/oidc/callback",
            "/api/auth/oidc/callback",
            "not a url",
        ] {
            let mut settings = valid_settings();
            settings.redirect_uri = uri.to_string();
            let error = settings.validate().expect_err(uri);
            assert!(error.contains("[oidc] redirect_uri"), "{uri}: {error}");
        }
    }

    #[test]
    fn validation_rejects_empty_admin_groups() {
        let mut settings = valid_settings();
        settings.admin_groups = Vec::new();
        let error = settings.validate().expect_err("empty admin_groups");
        assert!(error.contains("[oidc] admin_groups"), "{error}");
    }

    #[test]
    fn validation_rejects_blank_or_untrimmed_admin_groups() {
        for value in [
            "",
            " idm_admins",
            "idm_admins ",
            "idm admins",
            "idm_admins\n",
        ] {
            let mut settings = valid_settings();
            settings.admin_groups = vec![value.to_string()];
            let error = settings.validate().expect_err(value);
            assert!(error.contains("[oidc] admin_groups"), "{value:?}: {error}");
        }
    }

    #[test]
    fn validation_requires_openid_and_groups_name_scopes() {
        let mut settings = valid_settings();
        settings.scopes = vec!["profile".to_string(), "groups_name".to_string()];
        let error = settings.validate().expect_err("missing openid");
        assert!(
            error.contains("[oidc] scopes") && error.contains("openid"),
            "{error}"
        );

        let mut settings = valid_settings();
        settings.scopes = vec!["openid".to_string(), "profile".to_string()];
        let error = settings.validate().expect_err("missing groups_name");
        assert!(
            error.contains("[oidc] scopes") && error.contains("groups_name"),
            "{error}"
        );
    }

    #[test]
    fn validation_rejects_empty_scopes_and_bad_scope_charset() {
        let mut settings = valid_settings();
        settings.scopes = Vec::new();
        let error = settings.validate().expect_err("empty scopes");
        assert!(error.contains("[oidc] scopes"), "{error}");

        for scope in ["open id", "openid\t", "openid\"", "openid+groups_name"] {
            let mut settings = valid_settings();
            settings.scopes = vec![
                scope.to_string(),
                "openid".to_string(),
                "groups_name".to_string(),
            ];
            let error = settings.validate().expect_err(scope);
            assert!(error.contains("[oidc] scopes"), "{scope:?}: {error}");
        }
    }

    #[test]
    fn validation_bounds_write_window() {
        let mut settings = valid_settings();
        settings.write_window_secs = 0;
        let error = settings.validate().expect_err("zero window");
        assert!(error.contains("[oidc] write_window_secs"), "{error}");

        let mut settings = valid_settings();
        settings.write_window_secs = 3601;
        let error = settings.validate().expect_err("too long window");
        assert!(error.contains("[oidc] write_window_secs"), "{error}");

        let mut settings = valid_settings();
        settings.write_window_secs = 3600;
        settings.validate().expect("3600 is allowed");
    }

    #[test]
    fn validation_bounds_session_max_age() {
        let mut settings = valid_settings();
        settings.write_window_secs = 3600;
        settings.session_max_age_secs = 600;
        let error = settings.validate().expect_err("below window");
        assert!(
            error.contains("[oidc] session_max_age_secs") && error.contains("write_window_secs"),
            "{error}"
        );

        let mut settings = valid_settings();
        settings.session_max_age_secs = 604_801;
        let error = settings.validate().expect_err("above cap");
        assert!(error.contains("[oidc] session_max_age_secs"), "{error}");

        let mut settings = valid_settings();
        settings.session_max_age_secs = 604_800;
        settings.validate().expect("604800 is allowed");
    }

    #[test]
    fn debug_redacts_client_secret() {
        let mut settings = valid_settings();
        settings.client_secret = SecretString::from("top-secret-client-value");
        let rendered = format!("{settings:?}");
        assert!(rendered.contains("kanidm-admin"));
        assert!(rendered.contains("***"));
        assert!(!rendered.contains("top-secret-client-value"), "{rendered}");
    }

    #[test]
    fn scope_string_joins_with_spaces() {
        assert_eq!(
            valid_settings().scope_string(),
            "openid profile groups_name"
        );
    }

    #[test]
    fn discovery_url_and_issuer_are_derived_from_the_kanidm_url() {
        let settings = valid_settings();
        assert_eq!(
            settings.expected_issuer("https://idm.example.com:8443"),
            "https://idm.example.com:8443/oauth2/openid/kanidm-admin"
        );
        assert_eq!(
            settings.discovery_url("https://idm.example.com:8443/"),
            "https://idm.example.com:8443/oauth2/openid/kanidm-admin/.well-known/openid-configuration"
        );
        assert!(!settings
            .expected_issuer("https://idm.example.com")
            .ends_with('/'));
    }

    #[test]
    fn admin_group_matching_is_case_insensitive() {
        let settings = valid_settings();
        assert!(settings.is_admin_group("idm_admins"));
        assert!(settings.is_admin_group("IDM_ADMINS"));
        assert!(!settings.is_admin_group("idm_people_admins"));
        assert!(!settings.is_admin_group(""));
    }

    #[test]
    fn admin_group_matching_accepts_realm_suffix() {
        let settings = valid_settings();
        assert!(settings.is_admin_group("idm_admins@idm.example.com"));
        assert!(settings.is_admin_group("IDM_ADMINS@IDM.EXAMPLE.COM"));
        assert!(!settings.is_admin_group("idm_people@idm.example.com"));
    }

    #[test]
    fn admin_group_matching_ignores_uuid_shaped_values() {
        let settings = valid_settings();
        assert!(!settings.is_admin_group("00000000-0000-4000-8000-000000000000"));
        assert!(!settings.is_admin_group("1f1a5d2b-9c0a-4c8e-8c1a-0d3c6f9a7b21@idm.example.com"));
        // Not a UUID (wrong shape): treated as a normal group name, so it
        // is kept but simply does not match `idm_admins`.
        assert!(!settings.is_admin_group("idm_admin"));
        assert_eq!(
            clean_group_name("00000000-0000-4000-8000-00000000000@idm_admins").as_deref(),
            Some("00000000-0000-4000-8000-00000000000")
        );
        assert!(clean_group_name("00000000-0000-4000-8000-000000000000@idm_admins").is_none());
    }

    #[test]
    fn admin_group_matching_uses_the_configured_list() {
        let mut settings = valid_settings();
        settings.admin_groups = vec!["ops_admins".to_string(), "platform_admins".to_string()];
        assert!(settings.is_admin_group("ops_admins"));
        assert!(settings.is_admin_group("platform_admins@realm"));
        assert!(!settings.is_admin_group("idm_admins"));
    }

    #[test]
    fn a_partial_table_fills_in_the_defaults() {
        use config::{Config, File, FileFormat};
        let raw = indoc::indoc! {r#"
            client_id = "kanidm-admin"
            redirect_uri = "http://localhost:4000/api/auth/oidc/callback"
        "#};
        let settings: OidcSettings = Config::builder()
            .add_source(File::from_str(raw, FileFormat::Toml))
            .build()
            .expect("config builds")
            .try_deserialize()
            .expect("partial [oidc] table deserializes");
        assert_eq!(settings.client_id, "kanidm-admin");
        assert!(settings.client_secret.is_empty());
        assert_eq!(settings.admin_groups, vec!["idm_admins".to_string()]);
        assert_eq!(
            settings.scopes,
            vec![
                "openid".to_string(),
                "profile".to_string(),
                "groups_name".to_string()
            ]
        );
        assert_eq!(settings.write_window_secs, 600);
        assert_eq!(settings.session_max_age_secs, 43_200);
    }

    #[test]
    fn shipped_base_and_development_configs_parse() {
        use crate::settings::loader::Settings;
        use config::Config;
        let manifest_dir = env!("CARGO_MANIFEST_DIR");
        let settings: Settings = Config::builder()
            .add_source(
                config::File::with_name(&format!("{manifest_dir}/appsettings")).required(true),
            )
            .add_source(
                config::File::with_name(&format!("{manifest_dir}/appsettings.development"))
                    .required(false),
            )
            .build()
            .expect("shipped config builds")
            .try_deserialize()
            .expect("shipped config deserializes");
        assert_eq!(
            settings.oidc.redirect_uri,
            "http://localhost:4000/api/auth/oidc/callback"
        );
        assert_eq!(settings.oidc.admin_groups, vec!["idm_admins".to_string()]);
        assert_eq!(
            settings.oidc.scopes,
            vec![
                "openid".to_string(),
                "profile".to_string(),
                "groups_name".to_string()
            ]
        );
        // The development overlay widens the write window to the
        // validated maximum (3600): the dev account signs in with a
        // recovered generated password, and Kanidm does not let such a
        // session re-authenticate for the prompt=login step-up. The base
        // config keeps the 600 s default.
        assert_eq!(settings.oidc.write_window_secs, 3600);
        assert_eq!(settings.oidc.session_max_age_secs, 43_200);
        // Dev/testcontainer mode: credentials come from provisioning.
        assert!(settings.oidc.client_id.is_empty());
        assert!(settings.oidc.client_secret.is_empty());
        assert!(settings.oidc.validate().is_err());
        assert!(settings.kanidm.api_token.is_empty());
    }

    #[test]
    fn uuid_detection_helper() {
        assert!(looks_like_uuid("0f8e1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b"));
        assert!(looks_like_uuid("0F8E1A2B-3C4D-4E5F-8A9B-0C1D2E3F4A5B"));
        assert!(!looks_like_uuid("0f8e1a2b3c4d4e5f8a9b0c1d2e3f4a5b"));
        assert!(!looks_like_uuid("0f8e1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5g"));
        assert!(!looks_like_uuid("idm_admins"));
    }
}
