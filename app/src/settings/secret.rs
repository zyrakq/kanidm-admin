// app/src/settings/secret.rs
//
// `SecretString`: a small newtype for configuration secrets (Kanidm API
// token, OIDC client secret). It exists for one reason — `Debug` must
// never print the value — so any settings struct that holds a secret
// can keep `#[derive(Debug)]` without leaking the secret into logs or
// error reports.
//
// Deliberately NOT `Serialize`: settings are only ever read, and a
// missing `Serialize` impl means a future refactor cannot accidentally
// echo a secret into a response body.

use std::fmt;

use serde::Deserialize;

/// A configuration secret whose `Debug` output is redacted.
///
/// Deserialization is transparent (any string becomes a secret), the
/// value is read explicitly through [`SecretString::expose`], and
/// `Debug` prints `***` instead of the value.
#[derive(Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    /// Wrap a value as a secret.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Read the secret value. Callers must not log the returned string.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// True when the secret is the empty string (unset or blank config).
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("***")
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_the_secret() {
        let secret = SecretString::from("super-secret-value");
        let rendered = format!("{secret:?}");
        assert_eq!(rendered, "***");
        assert!(!rendered.contains("super-secret-value"));
    }

    #[test]
    fn nested_debug_redacts_the_secret() {
        #[derive(Debug)]
        struct Holder {
            name: &'static str,
            #[allow(dead_code)]
            secret: SecretString,
        }
        let holder = Holder {
            name: "kanidm",
            secret: SecretString::from("s3cr3t-token"),
        };
        let rendered = format!("{holder:?}");
        assert!(rendered.contains("kanidm"));
        assert!(rendered.contains("***"));
        assert!(!rendered.contains("s3cr3t-token"));
    }

    #[test]
    fn expose_returns_the_value() {
        assert_eq!(SecretString::from("abc").expose(), "abc");
        assert_eq!(SecretString::new("def").expose(), "def");
    }

    #[test]
    fn defaults_to_empty() {
        let secret = SecretString::default();
        assert!(secret.is_empty());
        assert_eq!(secret.expose(), "");
        assert!(SecretString::from("").is_empty());
        assert!(!SecretString::from("x").is_empty());
    }

    #[test]
    fn deserializes_transparently_from_a_string() {
        let secret: SecretString =
            serde_json::from_str("\"token-value\"").expect("string should deserialize");
        assert_eq!(secret.expose(), "token-value");
    }
}
