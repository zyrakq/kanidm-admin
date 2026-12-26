mod auth;
#[cfg(feature = "customization")]
mod customization;
mod frontend;
mod frontend_assets;
mod logging;
mod preflight;
mod proxy;
mod routes;
mod security;
mod settings;
mod status;
#[cfg(feature = "testcontainer")]
mod testcontainer;

use settings::loader::Settings;
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::TcpListener;
use tracing::info;

/// True when a configured bind address only accepts loopback connections.
/// Accepts socket addresses (`127.0.0.1:4000`, `[::1]:4000`) and the
/// hostname form (`localhost:4000`); anything else — including a failed
/// parse — is treated as non-loopback so the operator gets the warning.
fn is_loopback_bind(address: &str) -> bool {
    if let Ok(addr) = address.parse::<std::net::SocketAddr>() {
        return addr.ip().is_loopback();
    }
    let host = address
        .rsplit_once(':')
        .map(|(host, _)| host)
        .unwrap_or(address);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let _ = dotenvy::dotenv();

    logging::init();

    let settings = Settings::load()?;
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    let _frontend_handle = frontend::start(&settings.frontend, &manifest_dir)?;

    #[cfg(feature = "testcontainer")]
    let (kanidm_settings, oidc_settings, _testcontainers_handle) = {
        // Container mode turns on only when the [testcontainer]
        // enabled master switch is set (see testcontainer::start);
        // otherwise the configured [kanidm] and [oidc] settings pass
        // through unchanged. In container mode the dev chain provisions
        // the OAuth2 client secret and the service-account API token
        // into the effective settings.
        testcontainer::start(&settings).await?
    };
    // Without the feature the configured [kanidm] and [oidc] settings
    // always pass through unchanged.
    #[cfg(not(feature = "testcontainer"))]
    let (kanidm_settings, oidc_settings) = (settings.kanidm.clone(), settings.oidc.clone());

    // KA-16: fail fast on a malformed or plain-http Kanidm URL before any
    // HTTP client is built. The API token is sent to this origin, so
    // cleartext http would expose it.
    kanidm_settings
        .validated_url()
        .map_err(|message| -> Box<dyn std::error::Error + Send + Sync> { message.into() })?;
    if !kanidm_settings.verify_ca {
        tracing::warn!(
            "[kanidm] verify_ca = false: TLS certificate chain and hostname verification are DISABLED for all Kanidm clients. Use only in development."
        );
    }

    // Validate [oidc] + [kanidm] api_token and build the OIDC client,
    // session store and proxy forwarder (no network calls at startup;
    // OIDC discovery/JWKS are fetched lazily). A broken configuration
    // fails here with a message naming the offending key.
    let state = auth::app_state_from_settings(&kanidm_settings, &oidc_settings)?;
    let sessions = state.sessions.clone();
    let status_probe = status::probe_from_settings(&kanidm_settings)?;

    #[cfg(feature = "customization")]
    let customization_state = customization::CustomizationState::new(
        std::sync::Arc::new(customization::CustomizationStore::new(
            settings.customization.effective_dir(&manifest_dir),
            settings.customization.max_size_bytes,
            settings.customization.theme.light.clone(),
            settings.customization.theme.dark.clone(),
        )),
        state.clone(),
    );

    #[cfg(feature = "customization")]
    let customization_page = settings.customization.page.enabled;
    #[cfg(not(feature = "customization"))]
    let customization_page = false;

    // The status API contract keeps the field in every feature
    // combination; without the subsystem it is simply false.
    let status_state = status::StatusAppState::new(status_probe, customization_page, sessions);

    let listener = TcpListener::bind(&settings.server.address).await?;

    #[cfg(feature = "customization")]
    let router = {
        // Asset serving is unconditional: the site header logo, login
        // page and theme overrides request /customization/{slot} on
        // every page.
        let mut router = routes::build(
            state,
            status_state,
            customization::serving_router(customization_state.clone()),
        );
        // Mutating management endpoints mount only when the standalone
        // page is enabled; disabled means a 404 by absence for them.
        // The read-only manifest stays mounted with asset serving so
        // logo/favicon overrides keep resolving with the page off.
        if settings.customization.page.enabled {
            router = router.merge(customization::management_router(customization_state));
        }
        router
    };
    #[cfg(not(feature = "customization"))]
    let router = routes::build(state, status_state);

    let router = routes::mount_fallback(router, &settings.frontend, &manifest_dir);

    // KA-28: bound per-request work (60s timeout, 256 in-flight requests).
    // KA-05/KA-14: the security middleware must be the outermost layer so
    // that security headers also land on timeout responses and the CSRF
    // check runs before any handler. Router::layer applies outermost last.
    let router = router
        .layer(tower_http::timeout::TimeoutLayer::with_status_code(
            axum::http::StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(60),
        ))
        .layer(tower::limit::ConcurrencyLimitLayer::new(256))
        .layer(axum::middleware::from_fn(security::security_middleware));

    info!("Server running at http://{}", settings.server.address);
    info!("Kanidm at {}", kanidm_settings.url);
    // Unlike the two URLs above, the mailpit URL is logged only
    // when the mailpit testcontainer actually runs.
    #[cfg(feature = "testcontainer")]
    if let Some(url) = _testcontainers_handle.mailpit_url() {
        info!("Mailpit at {url}");
    }
    // Dev sign-in hint: with the dev container chain the app has no
    // password form — sign-in goes through the dev Kanidm's own login
    // page with the account credentials recovered at startup (logged at
    // debug level, never at info).
    #[cfg(feature = "testcontainer")]
    if let Some(kanidm_url) = _testcontainers_handle.dev_kanidm_url() {
        info!(
            "Dev sign-in: open http://localhost:4000, click \"Sign in with Kanidm\", and log in at {kanidm_url} as idm_admin (the recovered password is logged at debug level: RUST_LOG=debug). Admin groups: {:?}",
            oidc_settings.admin_groups
        );
    }

    // KA-21: the process serves plain HTTP; a non-loopback bind exposes
    // credentials to the network unless a TLS reverse proxy terminates in
    // front of it.
    if !is_loopback_bind(&settings.server.address) {
        tracing::warn!(
            "Binding to non-loopback address {} over plain HTTP: browser traffic (including login credentials and session cookies) is not encrypted. Terminate TLS with a reverse proxy in front of this server.",
            settings.server.address
        );
    }

    // into_make_service_with_connect_info gives the auth rate limiter
    // access to the peer address via ConnectInfo<SocketAddr> (KA-07).
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_loopback_bind;

    #[test]
    fn loopback_bind_addresses_are_detected() {
        assert!(is_loopback_bind("127.0.0.1:4000"));
        assert!(is_loopback_bind("[::1]:4000"));
        assert!(is_loopback_bind("localhost:4000"));
    }

    #[test]
    fn non_loopback_bind_addresses_are_detected() {
        assert!(!is_loopback_bind("0.0.0.0:4000"));
        assert!(!is_loopback_bind("192.168.1.10:4000"));
        assert!(!is_loopback_bind("::0:4000"));
        assert!(!is_loopback_bind("admin.example.com:4000"));
    }
}
