use config::{Config, ConfigError, Environment, File};
use serde::Deserialize;

#[cfg(feature = "customization")]
use super::customization::CustomizationSettings;
use super::frontend::FrontendSettings;
use super::kanidm::KanidmSettings;
use super::oidc::OidcSettings;
use super::server::ServerSettings;
#[cfg(feature = "testcontainer")]
use super::testcontainer::TestcontainerSettings;

#[derive(Debug, Deserialize)]
pub struct Settings {
    pub server: ServerSettings,
    pub frontend: FrontendSettings,
    pub kanidm: KanidmSettings,
    /// Optional: OIDC sign-in and session policy. Every field is
    /// defaulted so config loading works before container provisioning
    /// fills the client credentials in; `[oidc]` is validated at startup
    /// via `OidcSettings::validate`.
    #[serde(default)]
    pub oidc: OidcSettings,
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
                    .try_parsing(true)
                    // Comma-separated list values for the two list-valued
                    // `[oidc]` keys (APP_OIDC__ADMIN_GROUPS=idm_admins,ops_admins).
                    // `with_list_parse_key` keeps every other string env
                    // override a scalar instead of turning it into a
                    // one-element array; TOML arrays are unaffected. Note
                    // `try_parsing(true)` parses booleans/integers/floats
                    // and lowercases boolean-like values (an env value
                    // literally equal to TRUE/FALSE becomes false/true).
                    .list_separator(",")
                    .with_list_parse_key("oidc.admin_groups")
                    .with_list_parse_key("oidc.scopes"),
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
    use super::{validate_app_env, Settings};
    use config::ConfigError;
    use std::ffi::OsString;
    use std::sync::Mutex;

    /// Serializes tests that mutate the process environment. Only tests
    /// in this module that set `APP_*` variables take it; everything else
    /// uses the injected-env helper in `settings/tests.rs`.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Sets `APP_*` variables for one test and restores the previous
    /// values (or removes them) on drop, even if the test panics.
    struct EnvVarGuard {
        saved: Vec<(&'static str, Option<OsString>)>,
    }

    impl EnvVarGuard {
        fn set(vars: &[(&'static str, &str)]) -> Self {
            let mut saved = Vec::with_capacity(vars.len());
            for (key, value) in vars {
                saved.push((*key, std::env::var_os(key)));
                std::env::set_var(key, value);
            }
            Self { saved }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            for (key, previous) in self.saved.drain(..).rev() {
                match previous {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[test]
    fn load_parses_comma_separated_oidc_lists_and_keeps_scalars() {
        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _env = EnvVarGuard::set(&[
            ("APP_OIDC__ADMIN_GROUPS", "idm_admins,ops_admins"),
            // Non-default order proves the env value is really parsed as
            // a list instead of falling back to the TOML default.
            ("APP_OIDC__SCOPES", "profile,openid,groups_name"),
            ("APP_SERVER__ADDRESS", "127.0.0.1:9999"),
            ("APP_KANIDM__URL", "https://idm.example.com:8443"),
            ("APP_OIDC__WRITE_WINDOW_SECS", "900"),
        ]);

        let settings = Settings::load().expect("settings load with env overrides");
        assert_eq!(
            settings.oidc.admin_groups,
            vec!["idm_admins".to_string(), "ops_admins".to_string()],
            "APP_OIDC__ADMIN_GROUPS must deserialize as a comma-separated list"
        );
        assert_eq!(
            settings.oidc.scopes,
            vec![
                "profile".to_string(),
                "openid".to_string(),
                "groups_name".to_string()
            ],
            "APP_OIDC__SCOPES must deserialize as a comma-separated list"
        );
        // Scalar env overrides still work with the list separator set.
        assert_eq!(settings.server.address, "127.0.0.1:9999");
        assert_eq!(settings.kanidm.url, "https://idm.example.com:8443");
        assert_eq!(settings.oidc.write_window_secs, 900);
    }

    #[test]
    fn load_accepts_the_documented_list_env_examples() {
        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _env = EnvVarGuard::set(&[
            ("APP_OIDC__ADMIN_GROUPS", "idm_admins,ops_admins"),
            ("APP_OIDC__SCOPES", "openid,profile,groups_name"),
        ]);

        let settings = Settings::load().expect("settings load with documented env examples");
        assert_eq!(
            settings.oidc.admin_groups,
            vec!["idm_admins".to_string(), "ops_admins".to_string()]
        );
        assert_eq!(
            settings.oidc.scopes,
            vec![
                "openid".to_string(),
                "profile".to_string(),
                "groups_name".to_string()
            ]
        );
    }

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
