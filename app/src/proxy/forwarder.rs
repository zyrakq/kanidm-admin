// app/src/proxy/forwarder.rs
//
// The single seam the proxy handler talks to Kanidm through. A trait so
// the handler is unit-testable without a server (mirrors KanidmAuthOps);
// the production impl is a shared reqwest client with a 30 s timeout.
// Bodies are buffered (10 MB route limit) which keeps the trait
// trivially mockable.

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::{Method, StatusCode};
use std::time::Duration;

use crate::settings::kanidm::KanidmSettings;

/// Hard cap on a buffered upstream response body (KA-28). Anything larger
/// is aborted mid-stream and surfaced as a transport failure (the handler
/// maps that to 502 kanidm_unreachable without leaking internals).
pub(crate) const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

/// Everything needed to replay one request against Kanidm.
#[derive(Debug, Clone)]
pub struct ForwardRequest {
    pub method: Method,
    /// Path + query exactly as received after the /api/kanidm prefix,
    /// e.g. "/v1/person" or "/v1/person?_search=abc".
    pub path_and_query: String,
    /// Content-Type verbatim (None for bodyless requests). Multipart
    /// boundaries MUST survive unchanged.
    pub content_type: Option<String>,
    pub body: Bytes,
    /// Session token for the Authorization: Bearer header.
    pub bearer_token: String,
}

/// A buffered upstream response.
#[derive(Debug, Clone)]
pub struct ForwardResponse {
    pub status: StatusCode,
    pub content_type: Option<String>,
    pub body: Bytes,
}

/// Transport-level failure (connect/DNS/TLS/timeout).
#[derive(Debug)]
pub struct ForwardTransportError(pub String);

impl Clone for ForwardTransportError {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

#[async_trait]
pub trait Forwarder: Send + Sync {
    async fn forward(
        &self,
        request: ForwardRequest,
    ) -> Result<ForwardResponse, ForwardTransportError>;
}

/// Production forwarder: one shared reqwest client (connection pool,
/// 30 s total timeout) pointed at the configured Kanidm URL.
pub struct ReqwestForwarder {
    client: reqwest::Client,
    /// Base URL without trailing slash, e.g. "https://localhost:8443".
    base_url: String,
}

impl ReqwestForwarder {
    /// Build from the [kanidm] settings, honoring verify_ca / ca_path the
    /// same way auth::ops::client_builder_from_settings does.
    pub fn from_settings(settings: &KanidmSettings) -> Result<Self, String> {
        let client = build_client(settings.verify_ca, settings.ca_path.as_deref())?;
        let base_url = settings.url.trim_end_matches('/').to_string();
        Ok(Self { client, base_url })
    }
}

/// The single reqwest client builder used by the proxy: 30 s timeout,
/// TLS options from settings, and NO redirect following (KA-06). With
/// `Policy::none()` a 3xx upstream response is returned as-is (status,
/// content-type, body) instead of reqwest chasing the `Location` from the
/// app server (an SSRF pivot).
fn build_client(verify_ca: bool, ca_path: Option<&str>) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none());

    if !verify_ca {
        builder = builder
            .danger_accept_invalid_certs(true)
            .danger_accept_invalid_hostnames(true);
    }
    if let Some(ca_path) = ca_path.filter(|p| !p.is_empty()) {
        let pem = std::fs::read(ca_path)
            .map_err(|e| format!("failed to read kanidm CA {ca_path}: {e}"))?;
        let cert = reqwest::Certificate::from_pem(&pem)
            .map_err(|e| format!("invalid kanidm CA {ca_path}: {e}"))?;
        builder = builder.add_root_certificate(cert);
    }

    builder
        .build()
        .map_err(|e| format!("failed to build proxy client: {e}"))
}

/// Read the upstream body chunk-by-chunk, refusing to buffer more than
/// `max_bytes` (KA-28). `Content-Length` is checked up front when present;
/// the running total is enforced on every chunk so a lying/absent
/// Content-Length cannot bypass the cap.
async fn read_body_capped(
    response: &mut reqwest::Response,
    max_bytes: usize,
) -> Result<Bytes, ForwardTransportError> {
    if let Some(length) = response.content_length() {
        if length > max_bytes as u64 {
            return Err(ForwardTransportError(format!(
                "kanidm response exceeded {max_bytes} bytes"
            )));
        }
    }
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| ForwardTransportError(format!("kanidm body read failed: {e}")))?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ForwardTransportError(format!(
                "kanidm response exceeded {max_bytes} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(body))
}

#[async_trait]
impl Forwarder for ReqwestForwarder {
    async fn forward(
        &self,
        request: ForwardRequest,
    ) -> Result<ForwardResponse, ForwardTransportError> {
        let url = format!("{}{}", self.base_url, request.path_and_query);
        let method = reqwest::Method::from_bytes(request.method.as_str().as_bytes())
            .map_err(|e| ForwardTransportError(format!("invalid method: {e}")))?;

        let mut upstream = self.client.request(method, url);
        if let Some(content_type) = &request.content_type {
            upstream = upstream.header(reqwest::header::CONTENT_TYPE, content_type);
        }
        if !request.body.is_empty() {
            upstream = upstream.body(request.body.to_vec());
        }
        // The bearer token is always attached, including /ui/images GETs.
        let upstream = upstream.bearer_auth(&request.bearer_token);

        let mut response = upstream
            .send()
            .await
            .map_err(|e| ForwardTransportError(format!("kanidm request failed: {e}")))?;

        let status = StatusCode::from_u16(response.status().as_u16())
            .map_err(|e| ForwardTransportError(format!("upstream status: {e}")))?;
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body = read_body_capped(&mut response, MAX_RESPONSE_BYTES).await?;

        Ok(ForwardResponse {
            status,
            content_type,
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Minimal one-shot HTTP/1.1 server on 127.0.0.1 that answers every
    /// connection with `response` and closes. Returns the base URL.
    async fn spawn_server(response: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                loop {
                    match socket.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => {
                            request.extend_from_slice(&buf[..n]);
                            if request.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let _ = socket.write_all(&response).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    fn ok_response(body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .into_bytes()
    }

    fn forwarder_for(base_url: String) -> ReqwestForwarder {
        ReqwestForwarder {
            client: build_client(true, None).expect("build client"),
            base_url,
        }
    }

    fn forward_request(token: &str) -> ForwardRequest {
        ForwardRequest {
            method: Method::GET,
            path_and_query: "/v1/person".to_string(),
            content_type: None,
            body: Bytes::new(),
            bearer_token: token.to_string(),
        }
    }

    #[tokio::test]
    async fn response_body_within_cap_is_buffered() {
        let base_url = spawn_server(ok_response("12345678")).await;
        let forwarder = forwarder_for(base_url);
        let response = forwarder
            .forward(forward_request("tok"))
            .await
            .expect("forward ok");
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(response.body.as_ref(), b"12345678");
        assert_eq!(response.content_type.as_deref(), Some("application/json"));
    }

    #[tokio::test]
    async fn response_body_over_cap_is_rejected_as_transport_error() {
        let base_url = spawn_server(ok_response("123456789")).await;
        let client = build_client(true, None).expect("build client");
        let mut response = client
            .get(format!("{base_url}/v1/person"))
            .send()
            .await
            .expect("send");
        let result = read_body_capped(&mut response, 8).await;
        assert!(result.is_err(), "9 bytes must not fit the 8-byte cap");
    }

    #[tokio::test]
    async fn redirect_is_not_followed_and_status_is_preserved() {
        // 302 pointing at a path the one-shot server would also answer;
        // with Policy::none the 302 itself must come back.
        let response_bytes = b"HTTP/1.1 302 Found\r\nLocation: /v1/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        let base_url = spawn_server(response_bytes).await;
        let forwarder = forwarder_for(base_url);
        let response = forwarder
            .forward(forward_request("tok"))
            .await
            .expect("forward ok");
        assert_eq!(response.status, StatusCode::FOUND);
    }
}

/// Mock used by the handler tests. Records the last request;
/// returns a configured response or a transport error.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    pub(crate) struct MockForwarder {
        pub last_request: Mutex<Option<ForwardRequest>>,
        /// Response to return; None -> transport error.
        pub response: Mutex<Option<Result<ForwardResponse, ForwardTransportError>>>,
        /// Scripted responses, consumed one per call (bulk fan-out
        /// tests). Overrides `response`; when empty, `response` is used.
        pub queue: Mutex<std::collections::VecDeque<ForwardResponse>>,
        pub call_count: Mutex<usize>,
    }

    impl MockForwarder {
        pub fn with_response(response: ForwardResponse) -> Self {
            Self {
                response: Mutex::new(Some(Ok(response))),
                ..Default::default()
            }
        }

        pub fn with_responses(responses: Vec<ForwardResponse>) -> Self {
            Self {
                queue: Mutex::new(responses.into_iter().collect()),
                ..Default::default()
            }
        }

        pub fn transport_error() -> Self {
            Self {
                response: Mutex::new(Some(Err(ForwardTransportError(
                    "mock transport failure".to_string(),
                )))),
                ..Default::default()
            }
        }

        pub fn calls(&self) -> usize {
            *self.call_count.lock().expect("call count lock")
        }

        pub fn last_request(&self) -> Option<ForwardRequest> {
            self.last_request.lock().expect("last request lock").clone()
        }
    }

    #[async_trait]
    impl Forwarder for MockForwarder {
        async fn forward(
            &self,
            request: ForwardRequest,
        ) -> Result<ForwardResponse, ForwardTransportError> {
            *self.call_count.lock().expect("call count lock") += 1;
            *self.last_request.lock().expect("last request lock") = Some(request);
            if let Some(scripted) = self.queue.lock().expect("response queue lock").pop_front() {
                return Ok(scripted);
            }
            self.response
                .lock()
                .expect("response lock")
                .clone()
                .unwrap_or_else(|| Err(ForwardTransportError("unconfigured mock".to_string())))
        }
    }

    /// Test helper: a 200 JSON forward response.
    pub(crate) fn ok_json_response(body: &'static [u8]) -> ForwardResponse {
        ForwardResponse {
            status: StatusCode::OK,
            content_type: Some("application/json".to_string()),
            body: Bytes::from_static(body),
        }
    }
}
