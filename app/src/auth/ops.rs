// app/src/auth/ops.rs
//
// Shared Kanidm client construction from the `[kanidm]` settings.
//
// The old password-based auth abstraction (KanidmAuthOps) lived here;
// OIDC sign-in now goes through `auth::oidc::OidcProvider`, and the
// `/v1` proxy/bulk paths use the configured service-account API token via
// `proxy::forwarder`. The `kanidm_client` builder is still used by the
// dev testcontainer provisioning modules (Wave 3), so the helper stays.

use std::sync::Once;

use kanidm_client::{ClientError, KanidmClientBuilder};

use crate::settings::kanidm::KanidmSettings;

/// Let a debug build talk to a dev Kanidm server whose version does not
/// match the `kanidm_client` crate exactly.
///
/// `kanidm_client` compares the server's `x-kanidm-version` header with
/// its own crate version on the first response and — in debug builds
/// only (`#[cfg(debug_assertions)]`) calls `std::process::exit(1)` on a
/// mismatch unless `KANIDM_DEV_YOLO=1` is set. The dev/testcontainer
/// image is pinned to `kanidm/server:1.11.2` while the workspace uses
/// `kanidm_client` 1.12.4, so every in-process client would kill the
/// process on its first call. Release builds are unaffected (the check
/// does not exist there), which is why this is gated to debug builds.
///
/// Dev/testcontainer-only by construction: the variable is set once,
/// before the first client is built (`std::env::set_var` is safe in
/// edition 2021 and happens on a single thread), and never overrides an
/// operator-provided value.
fn allow_dev_server_version_mismatch() {
    if !cfg!(debug_assertions) {
        return;
    }
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("KANIDM_DEV_YOLO").is_none() {
            std::env::set_var("KANIDM_DEV_YOLO", "1");
        }
    });
}

/// Build a `kanidm_client` builder from the `[kanidm]` settings: the
/// configured URL plus the CA file / `verify_ca` options.
///
/// Every in-process `kanidm_client` use (dev testcontainer provisioning,
/// smokes, Docker-gated tests) goes through here, so this is also where
/// the debug-only `KANIDM_DEV_YOLO` guard is applied.
pub fn client_builder_from_settings(
    settings: &KanidmSettings,
) -> Result<KanidmClientBuilder, ClientError> {
    allow_dev_server_version_mismatch();
    let builder = KanidmClientBuilder::new().address(settings.url.clone());

    let builder = match settings.ca_path.as_deref() {
        Some(path) if !path.is_empty() => builder.add_root_certificate_filepath(path)?,
        _ => builder,
    };

    // danger_accept_invalid_certs(accept) sets verify_ca = !accept,
    // so this honors verify_ca = false from settings.
    Ok(builder.danger_accept_invalid_certs(!settings.verify_ca))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_server_version_mismatch_guard_is_idempotent() {
        allow_dev_server_version_mismatch();
        #[cfg(debug_assertions)]
        assert_eq!(
            std::env::var("KANIDM_DEV_YOLO").as_deref(),
            Ok("1"),
            "debug builds must allow a dev server version mismatch"
        );
        // A second call must be a no-op (std::sync::Once) and never
        // panic, even when the variable is already set.
        allow_dev_server_version_mismatch();
    }

    #[test]
    fn client_builder_honors_the_settings() {
        let settings = KanidmSettings {
            url: "https://kanidm.invalid".to_string(),
            ca_path: None,
            verify_ca: true,
            api_token: Default::default(),
        };
        assert!(client_builder_from_settings(&settings).is_ok());
    }
}
