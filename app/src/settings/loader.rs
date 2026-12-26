use config::{Config, ConfigError, Environment, File};
use serde::Deserialize;

#[cfg(feature = "customization")]
use super::customization::CustomizationSettings;
use super::frontend::FrontendSettings;
use super::kanidm::KanidmSettings;
use super::server::ServerSettings;
#[cfg(feature = "testcontainer")]
use super::testcontainer::TestcontainerSettings;

#[derive(Debug, Deserialize)]
pub struct Settings {
    pub server: ServerSettings,
    pub frontend: FrontendSettings,
    pub kanidm: KanidmSettings,
    /// Optional: uploaded customization files and theme variants.
    #[cfg(feature = "customization")]
    #[serde(default)]
    pub customization: CustomizationSettings,
    /// Optional: ephemeral dev containers (kanidm + the mail
    /// chain). An absent section means defaults (disabled); see
    /// settings/testcontainer.rs.
    #[cfg(feature = "testcontainer")]
    #[serde(default)]
    pub testcontainer: TestcontainerSettings,
}

impl Settings {
    /// Load layered configuration.
    ///
    /// Layer order (each overrides the previous):
    ///   1. `appsettings.toml`            - required base defaults
    ///   2. `appsettings.{APP_ENV}.toml`  - optional env-specific overrides
    ///   3. `appsettings.local.toml`     - optional personal overrides (gitignored)
    ///   4. `APP_*` environment variables - runtime overrides (`APP_SERVER__ADDRESS`)
    ///
    /// `APP_ENV` defaults to `"development"` when not set. It is
    /// validated to a safe filename charset before being interpolated
    /// into the layer-2 path (KA-30).
    ///
    /// Future optional sections should be added as `#[serde(default)]`
    /// fields here; required sections must stay present in the required
    /// base `appsettings.toml`.
    pub fn load() -> Result<Self, ConfigError> {
        let raw_env = std::env::var("APP_ENV").unwrap_or_else(|_| "development".to_string());
        let env = validate_app_env(&raw_env)?;
        let manifest_dir = env!("CARGO_MANIFEST_DIR");

        let config = Config::builder()
            // Layer 1: base defaults (required)
            .add_source(File::with_name(&format!("{manifest_dir}/appsettings")).required(true))
            // Layer 2: environment-specific overrides (optional)
            .add_source(
                File::with_name(&format!("{manifest_dir}/appsettings.{env}")).required(false),
            )
            // Layer 3: personal local overrides (optional, gitignored)
            .add_source(
                File::with_name(&format!("{manifest_dir}/appsettings.local")).required(false),
            )
            // Layer 4: environment variables  APP_SERVER__ADDRESS -> server.address
            .add_source(
                Environment::with_prefix("APP")
                    .prefix_separator("_")
                    .separator("__")
                    .try_parsing(true),
            )
            .build()?;

        config.try_deserialize()
    }
}

/// Validate the raw `APP_ENV` value before it is interpolated into the
/// config file path `appsettings.{env}.toml`.
///
/// Only ASCII `[A-Za-z0-9_-]`, non-empty and at most 64 characters are
/// accepted; anything else (path separators, dots, whitespace, `..`)
/// would let the variable select an arbitrary config file. Extracted
/// from [`Settings::load`] so it is unit-testable without mutating the
/// process environment.
fn validate_app_env(raw: &str) -> Result<&str, ConfigError> {
    const MAX_LEN: usize = 64;
    if raw.is_empty()
        || raw.len() > MAX_LEN
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(ConfigError::Message(format!(
            "invalid APP_ENV {raw:?}: only [A-Za-z0-9_-] are allowed (1-{MAX_LEN} characters)"
        )));
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::validate_app_env;
    use config::ConfigError;

    #[test]
    fn app_env_accepts_safe_names() {
        for value in ["development", "production", "staging-2", "dev_1", "A"] {
            assert_eq!(validate_app_env(value).expect(value), value);
        }
    }

    #[test]
    fn app_env_rejects_path_traversal_and_odd_characters() {
        for value in [
            "",
            "../prod",
            "prod/../dev",
            "prod.toml",
            "..",
            "a b",
            "prod\u{0000}",
            "prod\n",
            "/etc/passwd",
        ] {
            let err = validate_app_env(value).expect_err(value);
            match err {
                ConfigError::Message(message) => {
                    assert!(
                        message.contains("invalid APP_ENV"),
                        "message should name APP_ENV: {message}"
                    );
                }
                other => panic!("expected ConfigError::Message, got {other:?}"),
            }
        }
    }

    #[test]
    fn app_env_rejects_overlong_value() {
        let long = "a".repeat(65);
        assert!(validate_app_env(&long).is_err());
        let max = "a".repeat(64);
        assert!(validate_app_env(&max).is_ok());
    }
}
