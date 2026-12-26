// app/src/testcontainer/oidc.rs
//
// OIDC + API-token provisioning for the dev Kanidm container.
//
// The app signs users in through Kanidm's OIDC provider and talks to the
// Kanidm `/v1` REST API with a service-account API token (Kanidm does not
// accept OAuth2 access tokens there). Neither exists in a fresh dev
// container, so the dev chain creates them with an `idm_admin` session
// over real TLS (CA-pinned to the container's generated CA) right after
// the server is ready:
//
//   1. confidential OAuth2 client `kanidm-admin` (basic, strict redirect,
//      landing = redirect_uri origin);
//   2. the redirect URL (`idm_oauth2_client_add_origin` — the call that
//      adds redirect URLs; `idm_oauth2_rs_update` does not);
//   3. the scope map for every effective `[oidc] admin_groups` entry;
//   4. consent prompt disabled;
//   5. the basic client secret read back;
//   6. service account `kanidm-admin-api` (managed by, and member of, the
//      admin group) with a read-write API token;
//   7. a live smoke check that the token really works against `/v1/self`
//      and an admin read (`/v1/group`).
//
// Every step is idempotent: a fresh container makes duplicates rare, but
// an existing client/origin/member is tolerated instead of aborting, and
// an existing API-token label is replaced with a fresh token (never a
// silently reused stale value).
//
// The client secret and the API token are secrets: they are handed to the
// effective settings and never logged. Only the client id, redirect URI,
// admin groups, scopes and service-account name are logged.

use std::time::Duration;

use kanidm_client::{ClientError, KanidmClient};
use tracing::{info, warn};
use url::Url;

use crate::auth::ops::client_builder_from_settings;
use crate::settings::kanidm::KanidmSettings;
use crate::settings::oidc::OidcSettings;
use crate::settings::secret::SecretString;

/// Dev default OAuth2 client id (the `[oidc] client_id` used when the
/// configuration leaves it empty).
pub(crate) const DEV_CLIENT_ID: &str = "kanidm-admin";

/// Display name of the dev OAuth2 client.
pub(crate) const DEV_CLIENT_DISPLAYNAME: &str = "Kanidm Admin";

/// Dev default redirect URI: the local dev app's OIDC callback.
pub(crate) const DEV_REDIRECT_URI: &str = "http://localhost:4000/api/auth/oidc/callback";

/// Service account the app's Kanidm API token belongs to.
pub(crate) const DEV_SERVICE_ACCOUNT: &str = "kanidm-admin-api";

/// Display name of the dev service account.
pub(crate) const DEV_SERVICE_ACCOUNT_DISPLAYNAME: &str = "Kanidm Admin API";

/// Label of the generated read-write API token.
const DEV_API_TOKEN_LABEL: &str = "kanidm-admin-dev";

/// Bounded retry for the API-token smoke check: the token is valid as
/// soon as Kanidm has stored it, but a moment of eventual consistency
/// after the generation call is cheap to wait out.
const SMOKE_ATTEMPTS: u32 = 10;
const SMOKE_BASE_DELAY_MS: u64 = 250;

/// Provisioned secrets handed to the effective runtime settings.
pub(crate) struct ProvisionedSecrets {
    /// Basic secret of the dev OAuth2 client.
    pub(crate) client_secret: SecretString,
    /// Read-write API token of the dev service account.
    pub(crate) api_token: SecretString,
}

/// Fill in the dev defaults for `[oidc]`: the effective settings the app
/// runs with in the dev container chain. Everything the operator
/// configured is preserved (admin groups, scopes, the write window, the
/// session cap, and any explicit client id / redirect URI); only the
/// values a dev config leaves empty are defaulted here.
///
/// Returns the effective settings or a validation error naming the
/// offending `[oidc]` key (the same gate startup uses).
pub(crate) fn effective_settings(base: &OidcSettings) -> Result<OidcSettings, String> {
    let mut effective = base.clone();
    if effective.client_id.trim().is_empty() {
        effective.client_id = DEV_CLIENT_ID.to_string();
    }
    if effective.redirect_uri.trim().is_empty() {
        effective.redirect_uri = DEV_REDIRECT_URI.to_string();
    }
    // The client secret does not exist until provisioning creates the
    // OAuth2 client, so validate the rest with a placeholder. Startup
    // (`app_state_from_settings`) re-validates the real provisioned value.
    let mut for_validation = effective.clone();
    if for_validation.client_secret.is_empty() {
        for_validation.client_secret = SecretString::from("provisioned-at-runtime");
    }
    for_validation
        .validate()
        .map_err(|message| format!("effective dev [oidc] settings are invalid: {message}"))?;
    Ok(effective)
}

/// Landing URL of the dev OAuth2 client: the origin of the effective
/// redirect URI (for the dev default `http://localhost:4000`).
fn landing_url(redirect_uri: &str) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let url = Url::parse(redirect_uri)
        .map_err(|error| format!("[oidc] redirect_uri is not a URL: {error}"))?;
    let host = url
        .host_str()
        .ok_or("[oidc] redirect_uri has no host to use as the client landing URL")?;
    Ok(match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    })
}

/// True when the error is Kanidm's "already exists" answer (HTTP 409).
/// Used for the idempotent create steps.
fn is_conflict(error: &ClientError) -> bool {
    matches!(error, ClientError::Http(status, _, _) if *status == reqwest::StatusCode::CONFLICT)
}

/// Build the provisioning client: the same CA-pinned, verifying client the
/// app uses, authenticated as the recovered `idm_admin` dev account.
async fn idm_admin_client(
    kanidm: &KanidmSettings,
    idm_admin_password: &str,
) -> Result<KanidmClient, Box<dyn std::error::Error + Send + Sync>> {
    let client = client_builder_from_settings(kanidm)
        .map_err(|error| format!("failed to build the dev provisioning client: {error:?}"))?
        .build()
        .map_err(|error| format!("failed to build the dev provisioning client: {error:?}"))?;
    client
        .auth_simple_password(super::kanidm::IDM_ADMIN_USERNAME, idm_admin_password)
        .await
        .map_err(|error| {
            format!("dev provisioning could not authenticate as idm_admin: {error:?}")
        })?;
    Ok(client)
}

/// Provision the dev OAuth2 client and the service-account API token.
///
/// `kanidm` must be the effective container settings (real TLS via the
/// generated CA); `oidc` must be the effective `[oidc]` settings (see
/// [`effective_settings`]). Logs the non-secret provisioning facts and
/// returns the secrets for the effective settings.
pub(crate) async fn provision(
    kanidm: &KanidmSettings,
    idm_admin_password: &str,
    oidc: &OidcSettings,
) -> Result<ProvisionedSecrets, Box<dyn std::error::Error + Send + Sync>> {
    let client = idm_admin_client(kanidm, idm_admin_password).await?;

    let landing = landing_url(&oidc.redirect_uri)?;
    let redirect = Url::parse(&oidc.redirect_uri)
        .map_err(|error| format!("[oidc] redirect_uri is not a URL: {error}"))?;

    info!(
        client_id = %oidc.client_id,
        redirect_uri = %oidc.redirect_uri,
        admin_groups = ?oidc.admin_groups,
        scopes = ?oidc.scopes,
        "provisioning the dev OAuth2 client"
    );

    // 1. Confidential (basic) OAuth2 client. Conflict = it already
    // exists (a re-run against the same container).
    match client
        .idm_oauth2_rs_basic_create(&oidc.client_id, DEV_CLIENT_DISPLAYNAME, &landing)
        .await
    {
        Ok(()) => {}
        Err(error) if is_conflict(&error) => {
            warn!("dev OAuth2 client already exists, continuing with the existing entry");
        }
        Err(error) => {
            return Err(format!("failed to create the dev OAuth2 client: {error:?}").into())
        }
    }

    // 2. The redirect URL. `idm_oauth2_client_add_origin` is the call
    // that appends a redirect URI to `oauth2_rs_origin`.
    match client
        .idm_oauth2_client_add_origin(&oidc.client_id, &redirect)
        .await
    {
        Ok(()) => {}
        Err(error) if is_conflict(&error) => {
            warn!("dev OAuth2 redirect URI already registered, continuing");
        }
        Err(error) => {
            return Err(format!("failed to register the OIDC redirect URI: {error:?}").into())
        }
    }

    // 3. Scope map per admin group: this is what lets a member of the
    // group obtain a code at the authorization endpoint.
    for group in &oidc.admin_groups {
        let scopes: Vec<&str> = oidc.scopes.iter().map(String::as_str).collect();
        if let Err(error) = client
            .idm_oauth2_rs_update_scope_map(&oidc.client_id, group, scopes)
            .await
        {
            return Err(format!(
                "failed to set the dev OAuth2 scope map for group {group}: {error:?}"
            )
            .into());
        }
    }

    // 4. No consent prompt: the dev chain is a single-user loopback flow.
    client
        .idm_oauth2_rs_disable_consent_prompt(&oidc.client_id)
        .await
        .map_err(|error| format!("failed to disable the dev OAuth2 consent prompt: {error:?}"))?;

    // 5. The basic secret is generated with the client; read it back.
    let client_secret = match client.idm_oauth2_rs_get_basic_secret(&oidc.client_id).await {
        Ok(Some(secret)) if !secret.is_empty() => secret,
        Ok(_) => {
            return Err(format!(
                "Kanidm returned no basic secret for the dev OAuth2 client {}",
                oidc.client_id
            )
            .into())
        }
        Err(error) => {
            return Err(format!("failed to read the dev OAuth2 client secret: {error:?}").into())
        }
    };

    // 6. Service account for the app's `/v1` API token, managed by and
    // member of the first admin group (idm_admin may generate a token for
    // an account whose `entry_managed_by` includes its own group).
    let manager_group = oidc
        .admin_groups
        .first()
        .ok_or("[oidc] admin_groups must not be empty")?
        .clone();
    info!(
        service_account = DEV_SERVICE_ACCOUNT,
        manager_group = %manager_group,
        "provisioning the dev Kanidm API service account"
    );
    match client
        .idm_service_account_create(
            DEV_SERVICE_ACCOUNT,
            DEV_SERVICE_ACCOUNT_DISPLAYNAME,
            &manager_group,
        )
        .await
    {
        Ok(()) => {}
        Err(error) if is_conflict(&error) => {
            warn!("dev service account already exists, continuing with the existing entry");
        }
        Err(error) => {
            return Err(format!("failed to create the dev service account: {error:?}").into())
        }
    }
    for group in &oidc.admin_groups {
        match client
            .idm_group_add_members(group, &[DEV_SERVICE_ACCOUNT])
            .await
        {
            Ok(()) => {}
            Err(error) if is_conflict(&error) => {}
            Err(error) => {
                return Err(format!(
                    "failed to add the dev service account to group {group}: {error:?}"
                )
                .into())
            }
        }
    }

    // 7. Read-write API token. A conflicting label means a token from an
    // earlier run exists: generate a fresh one under a unique label
    // instead of risking a stale value.
    let api_token = generate_api_token(&client).await?;

    Ok(ProvisionedSecrets {
        client_secret: SecretString::from(client_secret),
        api_token: SecretString::from(api_token),
    })
}

/// Generate the read-write API token for the dev service account,
/// tolerating an already-used label by falling back to a unique one.
async fn generate_api_token(
    client: &KanidmClient,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    match client
        .idm_service_account_generate_api_token(
            DEV_SERVICE_ACCOUNT,
            DEV_API_TOKEN_LABEL,
            None,
            true,
            false,
        )
        .await
    {
        Ok(token) if !token.is_empty() => Ok(token),
        Ok(_) => Err("Kanidm returned an empty dev API token".into()),
        Err(error) if is_conflict(&error) => {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or_default();
            let label = format!("{DEV_API_TOKEN_LABEL}-{nanos}");
            warn!(
                "a dev API token with the default label already exists; generating a fresh token under a unique label"
            );
            client
                .idm_service_account_generate_api_token(
                    DEV_SERVICE_ACCOUNT,
                    &label,
                    None,
                    true,
                    false,
                )
                .await
                .map_err(|error| format!("failed to generate the dev API token: {error:?}").into())
        }
        Err(error) => Err(format!("failed to generate the dev API token: {error:?}").into()),
    }
}

/// Smoke check that the provisioned API token really works, with real TLS
/// verification and bounded retry: `/v1/self` (authenticated identity) plus
/// an admin read (`/v1/group`), which proves the service account carries
/// the admin privileges the proxy depends on.
pub(crate) async fn smoke_api_token(
    kanidm: &KanidmSettings,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if kanidm.api_token.is_empty() {
        return Err("the dev API-token smoke check needs a provisioned token".into());
    }
    let client = client_builder_from_settings(kanidm)
        .map_err(|error| format!("failed to build the API-token smoke client: {error:?}"))?
        .build()
        .map_err(|error| format!("failed to build the API-token smoke client: {error:?}"))?;
    client
        .set_token(kanidm.api_token.expose().to_string())
        .await;

    let mut last_error = String::from("no attempt made");
    for attempt in 0..SMOKE_ATTEMPTS {
        match client.whoami().await {
            Ok(_) => {}
            Err(error) => {
                last_error = format!("API token /v1/self failed: {error:?}");
                warn!(
                    "dev API token smoke attempt {} failed: {}",
                    attempt + 1,
                    last_error
                );
                tokio::time::sleep(smoke_delay(attempt)).await;
                continue;
            }
        }
        match client.idm_group_list().await {
            Ok(_) => {
                info!("dev Kanidm API token smoke succeeded (real TLS verification)");
                return Ok(());
            }
            Err(error) => {
                last_error = format!("API token /v1/group failed: {error:?}");
                warn!(
                    "dev API token smoke attempt {} failed: {}",
                    attempt + 1,
                    last_error
                );
                tokio::time::sleep(smoke_delay(attempt)).await;
            }
        }
    }
    Err(format!(
        "the dev API token did not work after {SMOKE_ATTEMPTS} attempts: {last_error} \
         (full container logs are captured under logs/testcontainers/kanidm-server/)"
    )
    .into())
}

/// Linear backoff for the bounded smoke retries: 250ms, 500ms, ... capped
/// at 2s.
fn smoke_delay(attempt: u32) -> Duration {
    let millis = (SMOKE_BASE_DELAY_MS * u64::from(attempt + 1)).min(2000);
    Duration::from_millis(millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_settings_fill_dev_defaults_and_keep_the_rest() {
        let base = OidcSettings {
            write_window_secs: 3600,
            ..OidcSettings::default()
        };
        let effective = effective_settings(&base).expect("dev defaults are valid");
        assert_eq!(effective.client_id, DEV_CLIENT_ID);
        assert_eq!(effective.redirect_uri, DEV_REDIRECT_URI);
        assert_eq!(effective.admin_groups, vec!["idm_admins".to_string()]);
        assert_eq!(
            effective.scopes,
            vec![
                "openid".to_string(),
                "profile".to_string(),
                "groups_name".to_string()
            ]
        );
        assert_eq!(effective.write_window_secs, 3600, "window is preserved");
        assert!(
            effective.client_secret.is_empty(),
            "the client secret is filled in by provisioning, not by the defaults"
        );
    }

    #[test]
    fn effective_settings_keep_configured_values() {
        let base = OidcSettings {
            client_id: "custom-client".to_string(),
            redirect_uri: "https://admin.example.com/api/auth/oidc/callback".to_string(),
            admin_groups: vec!["operators".to_string()],
            scopes: vec![
                "openid".to_string(),
                "groups_name".to_string(),
                "email".to_string(),
            ],
            write_window_secs: 120,
            ..OidcSettings::default()
        };
        let effective = effective_settings(&base).expect("configured values are valid");
        assert_eq!(effective.client_id, "custom-client");
        assert_eq!(
            effective.redirect_uri,
            "https://admin.example.com/api/auth/oidc/callback"
        );
        assert_eq!(effective.admin_groups, vec!["operators".to_string()]);
        assert_eq!(effective.scopes.len(), 3);
        assert_eq!(effective.write_window_secs, 120);
    }

    #[test]
    fn effective_settings_reject_an_invalid_configuration() {
        let base = OidcSettings {
            admin_groups: Vec::new(),
            ..OidcSettings::default()
        };
        let error = effective_settings(&base).expect_err("empty admin_groups is invalid");
        assert!(error.contains("admin_groups"), "message: {error}");
    }

    /// The dev overlays must grant the maximum write window (a recovered
    /// generated-password dev session cannot complete a step-up), while
    /// the base config keeps the 600 s default.
    #[test]
    fn shipped_dev_overlays_widen_the_write_window() {
        use crate::settings::loader::Settings;
        let manifest_dir = env!("CARGO_MANIFEST_DIR");
        let load = |env_overlay: Option<&str>| -> Settings {
            let mut builder = config::Config::builder().add_source(
                config::File::with_name(&format!("{manifest_dir}/appsettings")).required(true),
            );
            if let Some(overlay) = env_overlay {
                builder = builder.add_source(
                    config::File::with_name(&format!("{manifest_dir}/appsettings.{overlay}"))
                        .required(true),
                );
            }
            builder
                .build()
                .expect("shipped config builds")
                .try_deserialize()
                .expect("shipped config deserializes")
        };

        assert_eq!(
            load(None).oidc.write_window_secs,
            600,
            "the base config keeps the default write window"
        );
        for overlay in ["development", "docker"] {
            let settings = load(Some(overlay));
            assert_eq!(
                settings.oidc.write_window_secs, 3600,
                "the {overlay} overlay grants the maximum write window"
            );
            assert_eq!(
                settings.oidc.redirect_uri, "http://localhost:4000/api/auth/oidc/callback",
                "the {overlay} overlay pins the loopback OIDC callback"
            );
            // Credentials come from the dev provisioning, never from config.
            assert!(settings.oidc.client_secret.is_empty());
            assert!(settings.kanidm.api_token.is_empty());
        }
    }

    #[test]
    fn landing_url_is_the_redirect_uri_origin() {
        assert_eq!(
            landing_url("http://localhost:4000/api/auth/oidc/callback").expect("dev default"),
            "http://localhost:4000"
        );
        assert_eq!(
            landing_url("https://admin.example.com/api/auth/oidc/callback").expect("https"),
            "https://admin.example.com"
        );
    }

    #[test]
    fn landing_url_rejects_a_non_url() {
        assert!(landing_url("not-a-url").is_err());
    }
}
