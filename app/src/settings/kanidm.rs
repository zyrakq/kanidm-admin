// app/src/settings/kanidm.rs
//
// [kanidm] section: connection settings for the Kanidm server the
// admin panel proxies to. Required section — the panel is useless
// without a Kanidm instance.

use serde::Deserialize;
use url::Url;

use super::secret::SecretString;

// Clone: testcontainer::start returns an owned copy of these
// settings in the disabled (non-container) path.
#[derive(Debug, Clone, Deserialize)]
pub struct KanidmSettings {
    /// Base URL of the Kanidm server, e.g. `https://idm.example.com:8443`.
    ///
    /// Deserialization accepts any string (so configuration errors are
    /// reported by [`KanidmSettings::validated_url`] at startup with a
    /// clear message); the app requires an `https://` URL because the
    /// user password and bearer token are sent to this origin.
    pub url: String,
    /// Optional PEM file with the CA certificate that signed the Kanidm
    /// server certificate (for servers with a self-hosted CA).
    /// Empty string is treated as unset.
    ///
    /// The certificate is ADDED to the client's trust roots; it does not
    /// replace the system CA store, so certificates chaining to a public
    /// system root keep verifying alongside the configured CA.
    pub ca_path: Option<String>,
    /// Verify the server TLS certificate against the system CA store or
    /// `ca_path`. Defaults to `true`; disable only for development — it
    /// disables both chain and hostname verification in every HTTP client.
    #[serde(default = "default_verify_ca")]
    pub verify_ca: bool,
    /// Kanidm API token of the dedicated service account the app uses
    /// for `/v1` REST calls (the OAuth2 access token is not accepted by
    /// `/v1`). Secret: redacted in `Debug`, never logged or echoed;
    /// env override `APP_KANIDM__API_TOKEN`. Required non-empty when the
    /// app builds its auth state (validated at startup).
    #[serde(default)]
    pub api_token: SecretString,
}

impl KanidmSettings {
    /// Parse and validate the configured Kanidm base URL (KA-16).
    ///
    /// Requires the `https` scheme: a plain `http://` URL would send the
    /// user's password and the bearer session token to Kanidm in
    /// cleartext. Returns a human-readable error string suitable for a
    /// startup failure message.
    pub fn validated_url(&self) -> Result<Url, String> {
        let parsed = Url::parse(&self.url)
            .map_err(|error| format!("[kanidm] url {:?} is not a valid URL: {error}", self.url))?;
        match parsed.scheme() {
            "https" => Ok(parsed),
            "http" => Err(format!(
                "[kanidm] url {:?} uses plain http: credentials and bearer tokens would be sent in cleartext; use an https:// URL",
                self.url
            )),
            other => Err(format!(
                "[kanidm] url {:?} uses unsupported scheme {other:?}; only https is allowed",
                self.url
            )),
        }
    }
}

fn default_verify_ca() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(url: &str) -> KanidmSettings {
        KanidmSettings {
            url: url.to_string(),
            ca_path: None,
            verify_ca: true,
            api_token: SecretString::default(),
        }
    }

    #[test]
    fn validated_url_accepts_https() {
        let parsed = settings("https://idm.example.com:8443")
            .validated_url()
            .expect("https URL must validate");
        assert_eq!(parsed.scheme(), "https");
        assert_eq!(parsed.host_str(), Some("idm.example.com"));
        assert_eq!(parsed.port(), Some(8443));
    }

    #[test]
    fn validated_url_accepts_plain_https_default_port() {
        assert!(settings("https://kanidm.example.com")
            .validated_url()
            .is_ok());
    }

    #[test]
    fn validated_url_rejects_plain_http() {
        let error = settings("http://idm.example.com:8443")
            .validated_url()
            .expect_err("http URL must be rejected");
        assert!(
            error.contains("plain http") && error.contains("cleartext"),
            "error should explain the cleartext risk: {error}"
        );
    }

    #[test]
    fn validated_url_rejects_garbage() {
        for value in ["", "not a url", "://missing-scheme", "https://"] {
            assert!(
                settings(value).validated_url().is_err(),
                "value {value:?} must be rejected"
            );
        }
    }

    #[test]
    fn validated_url_rejects_other_schemes() {
        for value in ["ftp://idm.example.com", "file:///etc/passwd"] {
            assert!(
                settings(value).validated_url().is_err(),
                "value {value:?} must be rejected"
            );
        }
    }

    #[test]
    fn api_token_defaults_to_empty() {
        assert!(settings("https://idm.example.com").api_token.is_empty());
    }

    #[test]
    fn debug_redacts_the_api_token() {
        let mut kanidm = settings("https://idm.example.com");
        kanidm.api_token = SecretString::from("kanidm-api-token-value");
        let rendered = format!("{kanidm:?}");
        assert!(rendered.contains("https://idm.example.com"));
        assert!(rendered.contains("***"));
        assert!(!rendered.contains("kanidm-api-token-value"), "{rendered}");
    }
}
