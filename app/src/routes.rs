// app/src/routes.rs
//
// Custom API routes and static file serving for the application.
// Disk mode uses tower-http ServeDir; embedded mode serves rust-embed
// assets with cache headers. mount_fallback picks between them so
// main.rs stays free of conditionals.

use std::path::Path;

use axum::{
    body::Body,
    http::{header, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{any, get},
    Json, Router,
};
use tower_http::services::{ServeDir, ServeFile};

use crate::auth::error::{ApiError, ApiErrorCode};
use crate::auth::handlers::routes as auth_routes;
use crate::auth::AppState;
use crate::frontend_assets::Assets;
use crate::settings::frontend::FrontendSettings;
use crate::status::{self, StatusAppState};

/// Build the custom API router.
///
/// Routes:
///   GET  /api/health        — liveness probe
///   GET  /api/hello         — example JSON endpoint
///   GET  /api/status        — Kanidm server version & state for the footer
///   GET  /api/auth/login    — start OIDC login (302 to the provider)
///   GET  /api/auth/oidc/callback — OIDC redirect target (sets session cookie)
///   GET  /api/auth/reauth   — recent-authentication step-up (prompt=login)
///   GET  /api/auth/session  — server-side session state
///   GET  /api/auth/profile  — signed-in user plus their OIDC group names
///   POST /api/auth/logout   — remove session, revoke refresh token, clear cookie
///   ANY  /api/kanidm/{*path} — authenticated proxy to the Kanidm server
///   GET/PUT/DELETE /api/customization[/{slot}] — customization management
///                 (merged by main.rs only when the page flag is on)
///   GET  /customization/{slot}   — serve an uploaded customization file
///
/// The `customization_routes` parameter exists only under the
/// `customization` feature; without it the customization routes are
/// compiled out and `build` takes two arguments.
#[cfg(feature = "customization")]
pub fn build(
    state: AppState,
    status_state: StatusAppState,
    customization_routes: Router,
) -> Router {
    build_core(state, status_state).merge(customization_routes)
}

/// Feature-off variant of [`build`]: identical core routes, no
/// customization merge.
#[cfg(not(feature = "customization"))]
pub fn build(state: AppState, status_state: StatusAppState) -> Router {
    build_core(state, status_state)
}

/// Core routes shared by both `build` variants.
fn build_core(state: AppState, status_state: StatusAppState) -> Router {
    Router::new()
        .route("/api/health", get(health_check))
        .route("/api/hello", get(hello_handler))
        .route(
            "/api/status",
            get(status::status_handler).with_state(status_state),
        )
        .merge(auth_routes())
        .merge(crate::proxy::bulk::routes())
        .merge(crate::proxy::handler::routes())
        // KA-23: unknown /api/* paths must return a JSON 404 instead of
        // falling through to the SPA index.html. The catch-all is a normal
        // route, so it wins over the static/embedded fallback (which only
        // handles requests no route matched) while more specific routes
        // such as /api/health, /api/auth/*, /api/kanidm/{*path} and the
        // customization routes still take precedence.
        .route("/api", any(api_not_found))
        .route("/api/{*rest}", any(api_not_found))
        .with_state(state)
}

/// JSON 404 for any `/api` path that no real API route matched.
async fn api_not_found() -> Response {
    let error = ApiError::new(ApiErrorCode::NotFound, "Unknown API endpoint.");
    (error.code.status(), Json(error.body())).into_response()
}

/// Attach the SPA fallback service chosen by `frontend.serve_from`.
///
/// - `"disk"`:     `ServeDir` over the resolved public dir with an
///                 `index.html` fallback file (dev hot reload).
/// - `"embedded"`: embedded asset handler with SPA fallback and cache
///                 headers (prod single binary).
///
/// Any other value has already been rejected by `frontend::start`, which
/// runs before this in `main`; the disk arm is the safe default.
pub fn mount_fallback(router: Router, settings: &FrontendSettings, manifest_dir: &Path) -> Router {
    match settings.effective_serve_from() {
        "embedded" => router.fallback_service(get(embedded_static_handler)),
        _ => router.fallback_service(static_files(settings, manifest_dir)),
    }
}

/// Build the static file service that serves the SPA with an index.html fallback.
///
/// HTML responses get `Cache-Control: no-cache` so a stale index.html
/// (pointing at old hashed bundles) can never be pinned by the browser's
/// heuristic cache across deploys; hashed assets keep normal caching.
pub fn static_files(settings: &FrontendSettings, manifest_dir: &Path) -> Router {
    let public_dir = settings.resolve_public_dir(manifest_dir);
    let svc = tower::ServiceBuilder::new()
        .layer(axum::middleware::from_fn(no_cache_html))
        .service(
            ServeDir::new(&public_dir).fallback(ServeFile::new(public_dir.join("index.html"))),
        );
    Router::new().fallback_service(svc)
}

/// Add `Cache-Control: no-cache` to `text/html` responses.
async fn no_cache_html(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let mut res = next.run(req).await;
    let is_html = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.starts_with("text/html"))
        .unwrap_or(false);
    if is_html {
        res.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-cache"),
        );
    }
    res
}

/// Serve a request from the compile-time embedded asset set.
///
/// - Exact asset lookup first (`Assets::get(path)`).
/// - Extension-less paths fall back to `index.html` (SPA client-side
///   routes); paths with an extension 404 so stale hashed names fail
///   loudly instead of returning the app shell.
/// - `index.html` is served with `no-cache`; hashed assets get a year of
///   immutable caching.
pub async fn embedded_static_handler(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };

    if let Some(file) = Assets::get(path) {
        return embedded_response(path, file);
    }

    if Path::new(path).extension().is_none() {
        if let Some(file) = Assets::get("index.html") {
            return embedded_response("index.html", file);
        }
    }

    not_found().await
}

fn embedded_response(path: &str, file: rust_embed::EmbeddedFile) -> Response {
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let cache_control = if path == "index.html" {
        "no-cache"
    } else {
        "public, max-age=31536000, immutable"
    };

    Response::builder()
        .header(header::CONTENT_TYPE, mime.as_ref())
        .header(header::CACHE_CONTROL, cache_control)
        .body(Body::from(file.data.into_owned()))
        .unwrap()
}

async fn not_found() -> Response {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(Body::from("404"))
        .unwrap()
}

async fn health_check() -> &'static str {
    "OK"
}

async fn hello_handler() -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({"message": "Hello!"}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::http::Request;
    use tower::ServiceExt;

    /// Mirrors the route precedence in `build_core`: specific API routes
    /// (static, prefixed wildcard and exact), the `/api` catch-alls, and an
    /// SPA fallback that answers HTML.
    fn test_router() -> Router {
        Router::new()
            .route("/api/health", get(health_check))
            .route("/api/kanidm/{*path}", any(|| async { "proxied" }))
            .route("/api/customization", get(|| async { "manifest" }))
            .route("/api/bulk-delete", any(|| async { "bulk" }))
            .route("/api", any(api_not_found))
            .route("/api/{*rest}", any(api_not_found))
            .fallback(|| async {
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/html")],
                    "<html>spa</html>",
                )
            })
    }

    async fn send_request(uri: &str) -> Response {
        test_router()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .body(Body::empty())
                    .expect("build request"),
            )
            .await
            .expect("router call")
    }

    #[tokio::test]
    async fn unknown_api_path_is_404_json() {
        let response = send_request("/api/nope").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.starts_with("application/json"),
            "content-type: {content_type}"
        );
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(body["error"]["code"], serde_json::json!("not_found"));
        assert!(body["error"]["message"].as_str().is_some());
    }

    #[tokio::test]
    async fn bare_api_path_is_404_json() {
        let response = send_request("/api").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(body["error"]["code"], serde_json::json!("not_found"));
    }

    #[tokio::test]
    async fn known_api_route_is_not_shadowed() {
        let response = send_request("/api/health").await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&bytes[..], b"OK");
    }

    #[tokio::test]
    async fn nested_and_static_api_routes_are_not_shadowed_by_catch_all() {
        for (uri, expected) in [
            ("/api/kanidm/v1/person", "proxied"),
            ("/api/customization", "manifest"),
            ("/api/bulk-delete", "bulk"),
        ] {
            let response = send_request(uri).await;
            assert_eq!(response.status(), StatusCode::OK, "uri: {uri}");
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert_eq!(&bytes[..], expected.as_bytes(), "uri: {uri}");
        }
    }

    #[tokio::test]
    async fn non_api_path_still_falls_back_to_spa() {
        let response = send_request("/some-spa-route").await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&bytes[..], b"<html>spa</html>");
    }
}
