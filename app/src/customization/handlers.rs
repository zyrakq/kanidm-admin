// app/src/customization/handlers.rs
//
// Customization HTTP surface. Registered before the SPA fallback so the
// routes behave identically in disk and embedded serving modes.
//
//   GET    /api/customization               — manifest (slots + theme section)
//   GET    /customization/{slot}            — serve an image override
//          (both always mounted, regardless of the page flag: the site
//          header logo, login page and favicon resolve their overrides
//          through the manifest)
//   PUT    /api/customization/{slot}        — image slot upload (field `file`)
//   DELETE /api/customization/{slot}        — remove image override
//   POST   /api/customization/themes/{mode}       — theme variant upload (field `file`)
//   PUT    /api/customization/theme/{mode}  — set/clear the stored selection
//   DELETE /api/customization/themes/{mode}/{name} — remove a theme variant
//          (the mutating /api/customization* routes above are mounted
//          only when [customization] page.enabled is on)
//   GET    /customization/theme-light|dark[.css] — serve the effective
//            variant CSS; `/* custom styles */` placeholder when none
//
// Unset theme modes serve a `/* custom styles */` placeholder instead
// of 404: theme-override-loader.ts appends the override <link> elements
// on every page load and they must never fail (or log console errors).
// Image slots keep the 404.
//
// Authentication (KA-01): every mutating handler is gated by
// `require_write_privilege` — a valid, active session cookie (401
// `session_expired` envelope + cookie clear otherwise) and an active
// write window in that session's purpose (403 `reauth_required`), the
// same precheck the proxy applies to writes. The read-only manifest and
// the asset-serving routes stay public: the site header logo, login
// page, favicon and theme-override <link> elements resolve their
// overrides on every page load without a session.
//
// The management router also caps the request body at
// `max_size_bytes + 64 KiB` (`DefaultBodyLimit`) and the upload
// handlers read the multipart field in chunks bounded by
// `max_size_bytes`, so an oversized upload is rejected early instead
// of being buffered (KA-08).

use std::sync::Arc;

use axum::{
    extract::{
        multipart::{Field, MultipartError},
        DefaultBodyLimit, Multipart, Path, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::auth::error::ApiError;
use crate::auth::session::{clear_cookie_error_response, load_session, now_unix};
use crate::auth::AppState;
use crate::customization::store::{
    self, CustomizationStore, Slot, SlotEntry, StoreError, ThemeMode,
};

/// State shared by the customization routers: the on-disk store plus the
/// application auth state (server-side session store + OIDC provider)
/// used by the write-window gate on mutating endpoints. `Deref` to
/// `CustomizationStore` keeps the store method calls concise.
#[derive(Clone)]
pub struct CustomizationState {
    store: Arc<CustomizationStore>,
    app: AppState,
}

impl CustomizationState {
    pub fn new(store: Arc<CustomizationStore>, app: AppState) -> Self {
        Self { store, app }
    }
}

impl std::ops::Deref for CustomizationState {
    type Target = CustomizationStore;

    fn deref(&self) -> &CustomizationStore {
        &self.store
    }
}

/// Body served for unset theme modes — upstream Kanidm's `override.css`
/// convention. Keeps the cascade order stable and the console clean.
const CSS_PLACEHOLDER: &str = "/* custom styles */";

/// Mutating management endpoints (`/api/customization*`): image slot
/// upload/remove, theme variant upload/delete/selection. Mounted only
/// when `[customization] page.enabled` is on — the standalone page is
/// the only consumer, so a disabled page means a 404 by absence.
/// The read-only manifest is NOT here: it lives in `serving_router`
/// because image overrides resolve through it on every page load.
pub fn management_router(store: CustomizationState) -> Router {
    // Multipart framing (boundary, part headers) needs headroom beyond
    // the upload bytes themselves; 64 KiB is far more than the few
    // hundred bytes a single `file` part adds.
    let body_limit =
        (store.max_size_bytes().max(0) as usize).saturating_add(BODY_LIMIT_SLACK_BYTES);
    Router::new()
        .route(
            "/api/customization/{slot}",
            put(upload_handler).delete(delete_handler),
        )
        .route(
            "/api/customization/themes/{mode}",
            post(upload_variant_handler),
        )
        .route(
            "/api/customization/themes/{mode}/{name}",
            delete(delete_variant_handler),
        )
        .route(
            "/api/customization/theme/{mode}",
            put(select_variant_handler),
        )
        // Reject oversized bodies early (413) before any parsing: the
        // per-field streaming limit below still applies to the payload.
        .layer(DefaultBodyLimit::max(body_limit))
        .with_state(store)
}

/// Extra request-body headroom over the per-upload size limit, for
/// multipart framing.
const BODY_LIMIT_SLACK_BYTES: usize = 64 * 1024;

/// Session + write-privilege gate shared by every mutating handler
/// (KA-01). Returns the response to send when the request is not
/// authorized:
///
/// * no cookie / malformed id / expired or invalidated session → the
///   shared 401 `session_expired` envelope with the stale cookie cleared
///   (`auth::session::clear_cookie_error_response`), so the SPA's 401
///   handling kicks in (the session lookup may refresh the ID token);
/// * active session without a live write window → 403
///   `reauth_required`, the same shape the proxy returns for writes,
///   so the SPA's step-up modal runs.
///
/// Kanidm remains the authorization authority for what the session may
/// do; this gate closes the previously unauthenticated write surface.
async fn require_write_privilege(
    state: &CustomizationState,
    headers: &HeaderMap,
) -> Result<(), Response> {
    let session = match load_session(&state.app, headers).await {
        Ok(session) => session,
        Err(error) => return Err(clear_cookie_error_response(error)),
    };
    if !session.write_privilege(now_unix()) {
        return Err(ApiError::reauth_required().into_response());
    }
    Ok(())
}

/// Read one multipart field in chunks, enforcing `limit` bytes without
/// buffering more than that (KA-08). `StoreError::TooLarge` (→ 400) is
/// returned as soon as the accumulated size would exceed the limit.
async fn read_field_limited(
    field: &mut Field<'_>,
    limit: i64,
) -> Result<Vec<u8>, CustomizationApiError> {
    let limit = limit.max(0) as usize;
    let mut data: Vec<u8> = Vec::new();
    loop {
        let chunk = field
            .chunk()
            .await
            .map_err(CustomizationApiError::from_multipart_error)?;
        let Some(chunk) = chunk else {
            break;
        };
        let new_len = data.len().saturating_add(chunk.len());
        if new_len > limit {
            return Err(StoreError::TooLarge {
                size: new_len,
                limit: limit as i64,
            }
            .into());
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

/// Asset-serving endpoints: `GET /customization/{slot}` and the
/// read-only `GET /api/customization` manifest. Always mounted,
/// regardless of the page flag — the site header logo, login page,
/// favicon and theme-override <link> elements resolve their overrides
/// on every page load, and the image slots need the manifest's
/// `present` flags to know which overrides exist.
pub fn serving_router(store: CustomizationState) -> Router {
    Router::new()
        .route("/api/customization", get(manifest_handler))
        .route("/customization/{slot}", get(serve_handler))
        .with_state(store)
}

/// API error following the backend JSON convention
/// `{ "error": { "code", "message" } }` consumed by `http-client.ts`.
struct CustomizationApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl CustomizationApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "validation_error",
            message: message.into(),
        }
    }

    /// Map a multipart read error. A body-limit failure (the
    /// `DefaultBodyLimit` layer on the management router, i.e. a request
    /// larger than `max_size_bytes + 64 KiB`) keeps its 413 status so the
    /// client sees an early Payload Too Large; every other framing error
    /// is a 400.
    fn from_multipart_error(err: MultipartError) -> Self {
        let status = err.status();
        let message = if status == StatusCode::PAYLOAD_TOO_LARGE {
            "Upload request body is too large.".to_string()
        } else {
            "Malformed multipart body.".to_string()
        };
        Self {
            status,
            code: "validation_error",
            message,
        }
    }

    fn not_found() -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: "not_found",
            message: "Unknown customization slot.".to_string(),
        }
    }
}

impl IntoResponse for CustomizationApiError {
    fn into_response(self) -> Response {
        let body = serde_json::json!({
            "error": { "code": self.code, "message": self.message }
        });
        (self.status, Json(body)).into_response()
    }
}

impl From<StoreError> for CustomizationApiError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::InvalidType { content_type, allowed } => Self::bad_request(format!(
                "Unsupported content type '{content_type}'. Allowed: {}.",
                allowed.join(", ")
            )),
            StoreError::TooLarge { size, limit } => Self::bad_request(format!(
                "Upload is {size} bytes; the limit is {limit} bytes."
            )),
            StoreError::InvalidName { name, reason } => Self::bad_request(format!(
                "Invalid theme variant name '{name}' ({reason}). Use a file name like 'corporate.css'."
            )),
            StoreError::AlreadyExists { name } => Self::bad_request(format!(
                "A theme variant named '{name}' already exists (delete it first)."
            )),
            StoreError::UnknownVariant { name } => Self {
                status: StatusCode::NOT_FOUND,
                code: "not_found",
                message: format!("Unknown theme variant '{name}'."),
            },
            StoreError::InvalidSvg { message } => Self::bad_request(format!(
                "SVG upload rejected: {message}"
            )),
            StoreError::InvalidImage { message } => Self::bad_request(message),
            StoreError::VariantLimit { mode, limit } => Self::bad_request(format!(
                "The {mode} theme already has {limit} variants; delete one before uploading another."
            )),
            StoreError::Io(e) => {
                tracing::error!("customization storage failure: {e}");
                Self {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    code: "kanidm_error",
                    message: "Customization storage is unavailable.".to_string(),
                }
            }
        }
    }
}

#[derive(Serialize)]
struct SlotEntryDto {
    present: bool,
    content_type: Option<String>,
    updated_at: Option<i64>,
}

impl From<SlotEntry> for SlotEntryDto {
    fn from(e: SlotEntry) -> Self {
        Self {
            present: e.present,
            content_type: e.content_type,
            updated_at: e.updated_at,
        }
    }
}

#[derive(Serialize)]
struct ThemeModeInfoDto {
    available: Vec<String>,
    selected: Option<String>,
    config_selected: Option<String>,
    source: String,
}

#[derive(Serialize)]
struct ThemeManifestDto {
    light: ThemeModeInfoDto,
    dark: ThemeModeInfoDto,
}

#[derive(Serialize)]
struct ManifestDto {
    version: String,
    slots: std::collections::BTreeMap<String, SlotEntryDto>,
    theme: ThemeManifestDto,
}

fn theme_mode_info_dto(info: &store::ThemeModeInfo) -> ThemeModeInfoDto {
    ThemeModeInfoDto {
        available: info.available.clone(),
        selected: info.selected.clone(),
        config_selected: info.config_selected.clone(),
        source: info.source.to_string(),
    }
}

async fn manifest_handler(State(store): State<CustomizationState>) -> Json<ManifestDto> {
    let m = store.manifest();
    Json(ManifestDto {
        version: m.version,
        slots: m
            .slots
            .into_iter()
            .map(|(name, e)| (name, e.into()))
            .collect(),
        theme: ThemeManifestDto {
            light: theme_mode_info_dto(&m.theme.light),
            dark: theme_mode_info_dto(&m.theme.dark),
        },
    })
}

async fn upload_handler(
    State(store): State<CustomizationState>,
    headers: HeaderMap,
    Path(slot): Path<String>,
    multipart: Multipart,
) -> Response {
    if let Err(response) = require_write_privilege(&store, &headers).await {
        return response;
    }
    match upload_slot(store, slot, multipart).await {
        Ok(entry) => Json(entry).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn upload_slot(
    store: CustomizationState,
    slot: String,
    mut multipart: Multipart,
) -> Result<SlotEntryDto, CustomizationApiError> {
    let slot = Slot::parse(&slot).ok_or_else(CustomizationApiError::not_found)?;
    let limit = store.max_size_bytes();

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(CustomizationApiError::from_multipart_error)?
    {
        if field.name() == Some("file") {
            let content_type = field.content_type().map(str::to_string).unwrap_or_default();
            let data = read_field_limited(&mut field, limit).await?;
            let entry = store.store(slot, &content_type, &data)?;
            return Ok(entry.into());
        }
    }

    Err(CustomizationApiError::bad_request(
        "Multipart field 'file' is required.",
    ))
}

async fn delete_handler(
    State(store): State<CustomizationState>,
    headers: HeaderMap,
    Path(slot): Path<String>,
) -> Response {
    if let Err(response) = require_write_privilege(&store, &headers).await {
        return response;
    }
    let result = (|| -> Result<StatusCode, CustomizationApiError> {
        let slot = Slot::parse(&slot).ok_or_else(CustomizationApiError::not_found)?;
        store.remove(slot)?;
        Ok(StatusCode::NO_CONTENT)
    })();
    match result {
        Ok(status) => status.into_response(),
        Err(error) => error.into_response(),
    }
}

#[derive(Serialize)]
struct VariantNameDto {
    name: String,
}

async fn upload_variant_handler(
    State(store): State<CustomizationState>,
    headers: HeaderMap,
    Path(mode): Path<String>,
    multipart: Multipart,
) -> Response {
    if let Err(response) = require_write_privilege(&store, &headers).await {
        return response;
    }
    match upload_variant(store, mode, multipart).await {
        Ok(name) => Json(name).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn upload_variant(
    store: CustomizationState,
    mode: String,
    mut multipart: Multipart,
) -> Result<VariantNameDto, CustomizationApiError> {
    let mode = ThemeMode::parse(&mode).ok_or_else(CustomizationApiError::not_found)?;
    let limit = store.max_size_bytes();
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(CustomizationApiError::from_multipart_error)?
    {
        if field.name() == Some("file") {
            let content_type = field.content_type().map(str::to_string).unwrap_or_default();
            let file_name = field.file_name().unwrap_or_default().to_string();
            let data = read_field_limited(&mut field, limit).await?;
            if file_name.is_empty() {
                return Err(CustomizationApiError::bad_request(
                    "Multipart field 'file' must carry a file name ending in '.css'.",
                ));
            }
            let name = store.store_variant(mode, &file_name, &content_type, &data)?;
            return Ok(VariantNameDto { name });
        }
    }

    Err(CustomizationApiError::bad_request(
        "Multipart field 'file' is required.",
    ))
}

#[derive(Deserialize)]
struct SelectBody {
    name: Option<String>,
}

async fn select_variant_handler(
    State(store): State<CustomizationState>,
    headers: HeaderMap,
    Path(mode): Path<String>,
    Json(body): Json<SelectBody>,
) -> Response {
    if let Err(response) = require_write_privilege(&store, &headers).await {
        return response;
    }
    let result = (|| -> Result<StatusCode, CustomizationApiError> {
        let mode = ThemeMode::parse(&mode).ok_or_else(CustomizationApiError::not_found)?;
        // Selecting a variant that is not on disk is a request-body
        // validation error (400), unlike deleting one (404).
        store.select_variant(mode, body.name).map_err(|e| match e {
            StoreError::UnknownVariant { name } => {
                CustomizationApiError::bad_request(format!("Unknown theme variant '{name}'."))
            }
            other => other.into(),
        })?;
        Ok(StatusCode::NO_CONTENT)
    })();
    match result {
        Ok(status) => status.into_response(),
        Err(error) => error.into_response(),
    }
}

async fn delete_variant_handler(
    State(store): State<CustomizationState>,
    headers: HeaderMap,
    Path((mode, name)): Path<(String, String)>,
) -> Response {
    if let Err(response) = require_write_privilege(&store, &headers).await {
        return response;
    }
    let result = (|| -> Result<StatusCode, CustomizationApiError> {
        let mode = ThemeMode::parse(&mode).ok_or_else(CustomizationApiError::not_found)?;
        store.remove_variant(mode, &name)?;
        Ok(StatusCode::NO_CONTENT)
    })();
    match result {
        Ok(status) => status.into_response(),
        Err(error) => error.into_response(),
    }
}

async fn serve_handler(
    State(store): State<CustomizationState>,
    Path(slot_name): Path<String>,
) -> Result<Response, CustomizationApiError> {
    // theme-override-loader.ts requests stylesheets with a .css suffix
    // (/customization/theme-light.css?v=…); strip it before parsing.
    let base = slot_name.strip_suffix(".css").unwrap_or(&slot_name);

    // Theme modes resolve to the effective variant; unset modes serve
    // the placeholder instead of a 404 (see module docs).
    let mode = match base {
        "theme-light" => Some(ThemeMode::Light),
        "theme-dark" => Some(ThemeMode::Dark),
        _ => None,
    };
    if let Some(mode) = mode {
        return match store.read_variant(mode)? {
            Some((content_type, bytes)) => Ok((
                [
                    (header::CONTENT_TYPE, content_type),
                    (header::CACHE_CONTROL, "no-cache".to_string()),
                ],
                bytes,
            )
                .into_response()),
            None => Ok((
                [
                    (header::CONTENT_TYPE, "text/css".to_string()),
                    (header::CACHE_CONTROL, "no-cache".to_string()),
                ],
                CSS_PLACEHOLDER.to_string(),
            )
                .into_response()),
        };
    }

    // Image slots keep the 404 behavior when unset.
    let slot = Slot::parse(base).ok_or_else(CustomizationApiError::not_found)?;
    let Some((content_type, bytes)) = store.read(slot)? else {
        return Err(CustomizationApiError {
            status: StatusCode::NOT_FOUND,
            code: "not_found",
            message: "No override for this slot.".to_string(),
        });
    };

    Ok((
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-cache".to_string()),
        ],
        bytes,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use crate::auth::cookie::SESSION_COOKIE_NAME;
    use crate::auth::test_support as auth_ts;

    /// A minimal valid PNG payload (the 8-byte signature).
    const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

    /// Session id with a live write window — the shape the SPA has after
    /// re-authentication (pre-seeded by the shared test session store).
    fn live_write_token() -> String {
        auth_ts::live_write_session_id()
    }

    /// Session id whose session is active but whose write window elapsed
    /// (write_privilege false → 403 reauth_required).
    fn stale_window_token() -> String {
        auth_ts::stale_write_session_id()
    }

    /// Read-only session id (no write window).
    fn read_only_token() -> String {
        auth_ts::read_only_session_id()
    }

    /// Session id that has already expired.
    fn expired_token() -> String {
        auth_ts::expired_session_id()
    }

    /// `Cookie` header value carrying the session id.
    fn session_cookie(token: &str) -> String {
        format!("{SESSION_COOKIE_NAME}={token}")
    }

    fn app() -> (Router, tempfile::TempDir) {
        app_with_config("", "")
    }

    fn app_with_config(light: &str, dark: &str) -> (Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(CustomizationStore::new(
            dir.path().to_path_buf(),
            1024,
            light.to_string(),
            dark.to_string(),
        ));
        let app_state = auth_ts::app_state_with_forwarder(Arc::new(
            crate::proxy::forwarder::test_support::MockForwarder::default(),
        ));
        let state = CustomizationState::new(store, app_state);
        // Same merge order as main.rs: serving always, management on top.
        (
            serving_router(state.clone()).merge(management_router(state)),
            dir,
        )
    }

    /// Build a minimal multipart body for one `file` field (image slots).
    fn multipart_body(content_type: &str, payload: &[u8]) -> (String, Body) {
        variant_multipart_body("override", content_type, payload)
    }

    /// Multipart body carrying a file name (theme variants). The payload
    /// is spliced in as raw bytes so binary uploads (PNG) survive
    /// byte-for-byte.
    fn variant_multipart_body(
        file_name: &str,
        content_type: &str,
        payload: &[u8],
    ) -> (String, Body) {
        let boundary = "customizationboundary";
        let mut body: Vec<u8> = Vec::with_capacity(payload.len() + 256);
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; \
                 filename=\"{file_name}\"\r\nContent-Type: {content_type}\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(payload);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let headers = format!("Content-Type: multipart/form-data; boundary={boundary}\r\n");
        (headers, Body::from(body))
    }

    fn req(method: &str, uri: &str) -> axum::http::Request<Body> {
        axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    }

    /// Request to a mutating endpoint carrying a live write-window cookie.
    fn req_auth(method: &str, uri: &str) -> axum::http::Request<Body> {
        axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("cookie", session_cookie(&live_write_token()))
            .body(Body::empty())
            .unwrap()
    }

    /// Multipart request; `cookie: None` sends no session cookie at all.
    async fn send_multipart_cookie(
        app: Router,
        method: &str,
        uri: &str,
        file_name: &str,
        content_type: &str,
        payload: &[u8],
        cookie: Option<&str>,
    ) -> axum::http::Response<axum::body::Body> {
        let (headers, body) = variant_multipart_body(file_name, content_type, payload);
        let mut builder = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(
                "content-type",
                headers.trim_start_matches("Content-Type: ").trim_end(),
            );
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", cookie);
        }
        app.oneshot(builder.body(body).unwrap()).await.unwrap()
    }

    /// Multipart request authenticated with a live write window.
    async fn send_multipart(
        app: Router,
        method: &str,
        uri: &str,
        file_name: &str,
        content_type: &str,
        payload: &[u8],
    ) -> axum::http::Response<axum::body::Body> {
        let cookie = session_cookie(&live_write_token());
        send_multipart_cookie(
            app,
            method,
            uri,
            file_name,
            content_type,
            payload,
            Some(&cookie),
        )
        .await
    }

    async fn put_json_cookie(
        app: Router,
        uri: &str,
        body: &str,
        cookie: Option<&str>,
    ) -> axum::http::Response<axum::body::Body> {
        let mut builder = axum::http::Request::builder()
            .method("PUT")
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", cookie);
        }
        app.oneshot(builder.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }

    /// JSON selection request authenticated with a live write window.
    async fn put_json(
        app: Router,
        uri: &str,
        body: &str,
    ) -> axum::http::Response<axum::body::Body> {
        let cookie = session_cookie(&live_write_token());
        put_json_cookie(app, uri, body, Some(&cookie)).await
    }

    async fn body_string(res: axum::http::Response<axum::body::Body>) -> String {
        String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
    }

    #[tokio::test]
    async fn manifest_starts_empty() {
        let (app, _dir) = app();
        let res = app.oneshot(req("GET", "/api/customization")).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let json: serde_json::Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(json["version"], "0");
        for name in ["logo-light", "logo-dark", "favicon-light", "favicon-dark"] {
            assert_eq!(json["slots"][name]["present"], false, "slot {name} absent");
        }
        assert_eq!(json["theme"]["light"]["available"], serde_json::json!([]));
        assert_eq!(json["theme"]["light"]["source"], "builtin");
        assert_eq!(json["theme"]["dark"]["selected"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn image_slot_roundtrip_unchanged() {
        let (app, _dir) = app();
        let res = send_multipart(
            app.clone(),
            "PUT",
            "/api/customization/logo-light",
            "override",
            "image/svg+xml",
            br#"<svg xmlns="http://www.w3.org/2000/svg" onload="alert(1)"><path d="M0 0"/></svg>"#,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        // Serve returns the sanitized SVG (event handler gone) with
        // no-cache; delete → 404.
        let res = app
            .clone()
            .oneshot(req("GET", "/customization/logo-light"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()["cache-control"], "no-cache");
        let served = body_string(res).await;
        assert_eq!(
            served,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><path d="M0 0"/></svg>"#
        );
        assert!(!served.contains("onload"));
        let res = app
            .clone()
            .oneshot(req_auth("DELETE", "/api/customization/logo-light"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
        let res = app
            .oneshot(req("GET", "/customization/logo-light"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn svg_upload_with_active_content_is_400() {
        let (app, _dir) = app();
        let res = send_multipart(
            app,
            "PUT",
            "/api/customization/logo-light",
            "override",
            "image/svg+xml",
            br#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#,
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let body = body_string(res).await;
        assert!(body.contains("script"), "body: {body}");
    }

    #[tokio::test]
    async fn png_upload_must_carry_png_magic_bytes() {
        let (app, _dir) = app();
        // A text payload claimed as PNG is rejected.
        let res = send_multipart(
            app.clone(),
            "PUT",
            "/api/customization/logo-light",
            "override",
            "image/png",
            b"<html>not png</html>",
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        // A real PNG signature is accepted and round-trips verbatim.
        let res = send_multipart(
            app.clone(),
            "PUT",
            "/api/customization/logo-light",
            "override",
            "image/png",
            PNG,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let res = app
            .oneshot(req("GET", "/customization/logo-light"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()["content-type"], "image/png");
        assert_eq!(
            res.into_body().collect().await.unwrap().to_bytes().as_ref(),
            PNG
        );
    }

    #[tokio::test]
    async fn theme_serves_placeholder_when_unset() {
        let (app, _dir) = app();
        for uri in [
            "/customization/theme-light",
            "/customization/theme-dark.css",
        ] {
            let res = app.clone().oneshot(req("GET", uri)).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{uri}");
            assert_eq!(res.headers()["content-type"], "text/css");
            assert_eq!(body_string(res).await, "/* custom styles */");
        }
        let res = app
            .oneshot(req("GET", "/customization/logo-light"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn variant_upload_select_serve_delete() {
        let (app, _dir) = app();
        // Upload (name is sanitized from the multipart filename).
        let res = send_multipart(
            app.clone(),
            "POST",
            "/api/customization/themes/light",
            "Corporate.CSS",
            "text/css; charset=utf-8",
            b":root { --x: 1; }",
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let json: serde_json::Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(json["name"], "corporate.css");

        // Select for light mode.
        let res = put_json(
            app.clone(),
            "/api/customization/theme/light",
            r#"{"name":"corporate.css"}"#,
        )
        .await;
        assert_eq!(res.status(), StatusCode::NO_CONTENT);

        // Manifest reports the selection.
        let res = app
            .clone()
            .oneshot(req("GET", "/api/customization"))
            .await
            .unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(
            json["theme"]["light"]["available"],
            serde_json::json!(["corporate.css"])
        );
        assert_eq!(json["theme"]["light"]["source"], "selection");
        assert_eq!(json["theme"]["light"]["selected"], "corporate.css");

        // Serve the effective variant (with and without .css suffix).
        for uri in [
            "/customization/theme-light",
            "/customization/theme-light.css?v=1",
        ] {
            let res = app.clone().oneshot(req("GET", uri)).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{uri}");
            assert_eq!(res.headers()["content-type"], "text/css");
            assert_eq!(res.headers()["cache-control"], "no-cache");
            assert_eq!(
                body_string(res).await,
                ":root { --x: 1; }",
                "CSS stored verbatim"
            );
        }

        // Clear → placeholder again.
        let res = put_json(
            app.clone(),
            "/api/customization/theme/light",
            r#"{"name":null}"#,
        )
        .await;
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
        let res = app
            .clone()
            .oneshot(req("GET", "/customization/theme-light"))
            .await
            .unwrap();
        assert_eq!(body_string(res).await, "/* custom styles */");

        // Delete the variant; deleting again is a 404.
        let res = app
            .clone()
            .oneshot(req_auth(
                "DELETE",
                "/api/customization/themes/light/corporate.css",
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
        let res = app
            .oneshot(req_auth(
                "DELETE",
                "/api/customization/themes/light/corporate.css",
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn variant_upload_invalid_type_and_name_are_400() {
        let (app, _dir) = app();
        let res = send_multipart(
            app.clone(),
            "POST",
            "/api/customization/themes/light",
            "x.css",
            "image/png",
            b"png",
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(body_string(res).await.contains("Allowed: text/css."));
        let res = send_multipart(
            app.clone(),
            "POST",
            "/api/customization/themes/light",
            "bad name!.css",
            "text/css",
            b":root{}",
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(body_string(res)
            .await
            .contains("Invalid theme variant name"));
        let res = send_multipart(
            app,
            "POST",
            "/api/customization/themes/light",
            "",
            "text/css",
            b":root{}",
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(body_string(res).await.contains("file name"));
    }

    #[tokio::test]
    async fn select_unknown_name_is_400_and_unknown_mode_is_404() {
        let (app, _dir) = app();
        let res = put_json(
            app.clone(),
            "/api/customization/theme/light",
            r#"{"name":"nope.css"}"#,
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let res = put_json(app, "/api/customization/theme/mode", r#"{"name":null}"#).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn deleting_selected_variant_clears_selection() {
        let (app, _dir) = app();
        let _ = send_multipart(
            app.clone(),
            "POST",
            "/api/customization/themes/light",
            "a.css",
            "text/css",
            b":root{}",
        )
        .await;
        let _ = put_json(
            app.clone(),
            "/api/customization/theme/light",
            r#"{"name":"a.css"}"#,
        )
        .await;
        let res = app
            .clone()
            .oneshot(req_auth("DELETE", "/api/customization/themes/light/a.css"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
        let res = app.oneshot(req("GET", "/api/customization")).await.unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(json["theme"]["light"]["selected"], serde_json::Value::Null);
        assert_eq!(json["theme"]["light"]["source"], "builtin");
    }

    #[tokio::test]
    async fn config_default_resolves_without_selection() {
        let (app, _dir) = app_with_config("corp.css", "");
        let _ = send_multipart(
            app.clone(),
            "POST",
            "/api/customization/themes/light",
            "corp.css",
            "text/css",
            b":root{}",
        )
        .await;
        let res = app
            .clone()
            .oneshot(req("GET", "/customization/theme-light"))
            .await
            .unwrap();
        assert_eq!(body_string(res).await, ":root{}");
        let res = app.oneshot(req("GET", "/api/customization")).await.unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(json["theme"]["light"]["source"], "config");
        assert_eq!(json["theme"]["light"]["config_selected"], "corp.css");
    }

    #[tokio::test]
    async fn unknown_slot_is_404() {
        let (app, _dir) = app();
        let (_headers, body) = multipart_body("image/png", PNG);
        let res = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/api/customization/nope")
                    .header(
                        "content-type",
                        "multipart/form-data; boundary=customizationboundary",
                    )
                    .header("cookie", session_cookie(&live_write_token()))
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::NOT_FOUND,
            "PUT /api/customization/nope"
        );
        // Theme slots no longer accept slot uploads either.
        let (_headers, body) = multipart_body("text/css", b":root{}");
        let res = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/api/customization/theme-light")
                    .header(
                        "content-type",
                        "multipart/form-data; boundary=customizationboundary",
                    )
                    .header("cookie", session_cookie(&live_write_token()))
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::NOT_FOUND,
            "PUT /api/customization/theme-light"
        );
        let res = app
            .oneshot(req("GET", "/customization/nope"))
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::NOT_FOUND,
            "GET /customization/nope"
        );
    }

    #[tokio::test]
    async fn oversized_upload_is_400() {
        let (app, _dir) = app();
        let res = send_multipart(
            app,
            "PUT",
            "/api/customization/logo-dark",
            "override",
            "image/png",
            &[b'x'; 2048],
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    /// A request body beyond `max_size_bytes + 64 KiB` is rejected by the
    /// router's `DefaultBodyLimit` layer with 413 (before the payload is
    /// streamed through the handler).
    #[tokio::test]
    async fn oversized_request_body_is_413() {
        let (app, _dir) = app();
        // Test store limit is 1024 bytes → body limit is 66_560 bytes.
        let payload = vec![b'x'; 70 * 1024];
        let res = send_multipart(
            app,
            "PUT",
            "/api/customization/logo-dark",
            "override",
            "image/png",
            &payload,
        )
        .await;
        assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let body = body_string(res).await;
        assert!(body.contains("too large"), "body: {body}");
    }

    #[tokio::test]
    async fn variant_folders_are_separate_namespaces() {
        let (app, _dir) = app();
        let _ = send_multipart(
            app.clone(),
            "POST",
            "/api/customization/themes/light",
            "a.css",
            "text/css",
            b":root{}",
        )
        .await;
        let _ = send_multipart(
            app.clone(),
            "POST",
            "/api/customization/themes/dark",
            "a.css",
            "text/css",
            b":root{--d:1}",
        )
        .await;
        let res = app
            .clone()
            .oneshot(req("GET", "/api/customization"))
            .await
            .unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(
            json["theme"]["light"]["available"],
            serde_json::json!(["a.css"])
        );
        assert_eq!(
            json["theme"]["dark"]["available"],
            serde_json::json!(["a.css"])
        );
        // Deleting the light copy leaves the dark copy intact.
        let res = app
            .clone()
            .oneshot(req_auth("DELETE", "/api/customization/themes/light/a.css"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
        let res = app.oneshot(req("GET", "/api/customization")).await.unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(json["theme"]["light"]["available"], serde_json::json!([]));
        assert_eq!(
            json["theme"]["dark"]["available"],
            serde_json::json!(["a.css"])
        );
    }

    #[tokio::test]
    async fn unknown_variant_mode_is_404() {
        let (app, _dir) = app();
        let res = send_multipart(
            app.clone(),
            "POST",
            "/api/customization/themes/mode",
            "a.css",
            "text/css",
            b":root{}",
        )
        .await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let res = app
            .oneshot(req_auth("DELETE", "/api/customization/themes/mode/a.css"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    /// With the page disabled, main.rs mounts only the serving router:
    /// mutating management routes must 404 by absence, while asset
    /// serving and the read-only manifest keep working.
    #[tokio::test]
    async fn flag_off_mount_keeps_serving_and_drops_management() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(CustomizationStore::new(
            dir.path().to_path_buf(),
            1024,
            String::new(),
            String::new(),
        ));
        let app_state = auth_ts::app_state_with_forwarder(Arc::new(
            crate::proxy::forwarder::test_support::MockForwarder::default(),
        ));
        let app = serving_router(CustomizationState::new(store, app_state));

        // Mutating management surface is gone.
        for (method, uri) in [
            ("DELETE", "/api/customization/logo-light"),
            ("PUT", "/api/customization/theme/light"),
        ] {
            let res = app.clone().oneshot(req(method, uri)).await.unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{method} {uri}");
        }

        // The read-only manifest stays available: image overrides resolve
        // through it even with the page disabled.
        let res = app
            .clone()
            .oneshot(req("GET", "/api/customization"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        // Asset serving is untouched: unset theme modes still serve the
        // placeholder instead of failing.
        let res = app
            .clone()
            .oneshot(req("GET", "/customization/theme-light.css"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()["content-type"], "text/css");
        assert_eq!(body_string(res).await, "/* custom styles */");
    }

    // -----------------------------------------------------------------------
    // KA-01: every mutating management handler requires a session with a
    // live write window.
    // -----------------------------------------------------------------------

    async fn json_body(res: axum::http::Response<axum::body::Body>) -> serde_json::Value {
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes())
            .expect("json body")
    }

    /// Send all five mutating requests with `cookie` (`None` = no cookie
    /// header at all) and return their responses.
    async fn all_management_calls(
        cookie: Option<&str>,
    ) -> Vec<(&'static str, axum::http::Response<axum::body::Body>)> {
        let (app, _dir) = app();
        let mut out = Vec::new();
        out.push((
            "PUT /api/customization/logo-light",
            send_multipart_cookie(
                app.clone(),
                "PUT",
                "/api/customization/logo-light",
                "override",
                "image/png",
                PNG,
                cookie,
            )
            .await,
        ));
        let mut builder = axum::http::Request::builder()
            .method("DELETE")
            .uri("/api/customization/logo-light");
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", cookie);
        }
        out.push((
            "DELETE /api/customization/logo-light",
            app.clone()
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap(),
        ));
        out.push((
            "POST /api/customization/themes/light",
            send_multipart_cookie(
                app.clone(),
                "POST",
                "/api/customization/themes/light",
                "a.css",
                "text/css",
                b":root{}",
                cookie,
            )
            .await,
        ));
        let mut builder = axum::http::Request::builder()
            .method("DELETE")
            .uri("/api/customization/themes/light/a.css");
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", cookie);
        }
        out.push((
            "DELETE /api/customization/themes/light/a.css",
            app.clone()
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap(),
        ));
        out.push((
            "PUT /api/customization/theme/light",
            put_json_cookie(
                app.clone(),
                "/api/customization/theme/light",
                r#"{"name":null}"#,
                cookie,
            )
            .await,
        ));
        out
    }

    #[tokio::test]
    async fn management_routes_require_a_session() {
        let responses = all_management_calls(None).await;
        for (label, res) in responses {
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{label}");
            // The 401 clears the stale cookie so the SPA's 401 handling
            // can navigate to the login page.
            let set_cookie = res
                .headers()
                .get("set-cookie")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            assert!(
                set_cookie.starts_with(&format!("{SESSION_COOKIE_NAME}=;")),
                "{label}: set-cookie {set_cookie:?}"
            );
            let body = json_body(res).await;
            assert_eq!(body["error"]["code"], "session_expired", "{label}");
            assert!(body["error"]["message"].is_string(), "{label}");
        }
    }

    #[tokio::test]
    async fn management_routes_reject_expired_and_malformed_tokens() {
        for token in [expired_token(), "not-a-jws".to_string(), "a.b".to_string()] {
            let cookie = session_cookie(&token);
            for (label, res) in all_management_calls(Some(&cookie)).await {
                assert_eq!(
                    res.status(),
                    StatusCode::UNAUTHORIZED,
                    "{label} with token {token}"
                );
                let body = json_body(res).await;
                assert_eq!(body["error"]["code"], "session_expired", "{label}");
            }
        }
    }

    #[tokio::test]
    async fn management_routes_require_a_live_write_window() {
        for token in [read_only_token(), stale_window_token()] {
            let cookie = session_cookie(&token);
            for (label, res) in all_management_calls(Some(&cookie)).await {
                assert_eq!(
                    res.status(),
                    StatusCode::FORBIDDEN,
                    "{label} with token {token}"
                );
                let body = json_body(res).await;
                assert_eq!(body["error"]["code"], "reauth_required", "{label}");
                assert!(
                    body["error"]["message"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("elevated privileges"),
                    "{label}: {body}"
                );
            }
        }
    }

    #[tokio::test]
    async fn unauthorized_writes_do_not_touch_the_store() {
        let (app, _dir) = app();
        // No cookie: the upload must not reach the store.
        let res = send_multipart_cookie(
            app.clone(),
            "PUT",
            "/api/customization/logo-light",
            "override",
            "image/png",
            PNG,
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        let res = send_multipart_cookie(
            app.clone(),
            "POST",
            "/api/customization/themes/light",
            "a.css",
            "text/css",
            b":root{}",
            Some(&session_cookie(&read_only_token())),
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        // Nothing was written.
        let res = app
            .clone()
            .oneshot(req("GET", "/api/customization"))
            .await
            .unwrap();
        let json = json_body(res).await;
        assert_eq!(json["slots"]["logo-light"]["present"], false);
        assert_eq!(json["theme"]["light"]["available"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn live_write_window_allows_every_mutating_route() {
        for (label, res) in all_management_calls(Some(&session_cookie(&live_write_token()))).await {
            assert!(
                res.status() == StatusCode::OK || res.status() == StatusCode::NO_CONTENT,
                "{label}: {}",
                res.status()
            );
        }
    }

    #[tokio::test]
    async fn serving_routes_stay_public() {
        let (app, _dir) = app();
        // The manifest and asset serving need no session.
        let res = app
            .clone()
            .oneshot(req("GET", "/api/customization"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = app
            .clone()
            .oneshot(req("GET", "/customization/theme-light.css"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let res = app
            .oneshot(req("GET", "/customization/logo-light"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }
}
