//! Native QUIC mTLS `MuxTunnel` Federation Transport (`ADKF` v1) for Hub-to-Hub
//! Remote HTTP Proxying, Cross-Server Mail, Secure Peers, and SHA-256 Verified Blob Relay.
//!
//! Federation streams share the Hub's existing ADK2 QUIC UDP listener without breaking
//! existing ADK2 client streams:
//! - ADK2 client streams begin with `b"ADK2"`.
//! - Federation streams begin with `b"ADKF"` (`FEDERATION_STREAM_MAGIC`) followed by:
//!   `version: u8 (1)`, `op: u8 (0x01 = FedHttpProxy | 0x02 = FedBlobRelay)`,
//!   `meta_len: u32 BE (<= 64 KiB pre-auth)`, JSON metadata, and exact-length raw payload.

use crate::auth_middleware::constant_time_eq_str;
use crate::store::ServerStore;
use agentsdock_proto::{Priority, QuicClient};
use anyhow::{anyhow, bail, Result};
use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderName, HeaderValue, Method, Request, StatusCode, Uri};
use axum::response::Response;
use axum::Router;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub const FEDERATION_STREAM_MAGIC: [u8; 4] = *b"ADKF";
pub const FEDERATION_PROTO_VERSION: u8 = 1;
pub const OP_FED_HTTP_PROXY: u8 = 0x01;
pub const OP_FED_BLOB_RELAY: u8 = 0x02;
pub const OP_FED_TUNNEL_STREAM: u8 = 0x03;

/// Strict pre-authentication metadata ceiling (anti-OOM DoS before token verification).
pub const MAX_FED_PRE_AUTH_META_BYTES: usize = 64 * 1024;
/// Maximum HTTP request/response payload carried over a single `FedHttpProxy` stream.
pub const MAX_FED_HTTP_BODY_BYTES: usize = 64 * 1024 * 1024;
/// Maximum attachment payload carried over a single `FedBlobRelay` stream.
pub const MAX_FED_BLOB_BYTES: usize = 64 * 1024 * 1024;

const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const DEFAULT_FED_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_SERVER_NAME: &str = "agentsdock.local";

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct QuicFederationTarget {
    pub quic_addr: String,
    pub cert_fingerprint_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
}

impl QuicFederationTarget {
    pub fn new(
        quic_addr: impl Into<String>,
        cert_fingerprint_sha256: impl Into<String>,
    ) -> Self {
        Self {
            quic_addr: quic_addr.into(),
            cert_fingerprint_sha256: cert_fingerprint_sha256.into(),
            server_name: None,
        }
    }

    pub fn with_server_name(mut self, server_name: impl Into<String>) -> Self {
        self.server_name = Some(server_name.into());
        self
    }

    pub fn server_name_or_default(&self) -> &str {
        self.server_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_SERVER_NAME)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FedHttpRequest {
    pub auth_token: String,
    pub method: String,
    pub path_and_query: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub priority: u8,
    #[serde(default)]
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FedHttpResponse {
    pub status: u16,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FedBlobRelayResponse {
    pub ok: bool,
    #[serde(default)]
    pub status: u16,
    pub sha256: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederationPoolStats {
    pub active_connections: usize,
    pub streams_sent: u64,
    pub fallback_count: u64,
    pub bytes_transferred: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FedHttpReqMeta {
    auth_token: String,
    method: String,
    path_and_query: String,
    #[serde(default)]
    headers: Vec<(String, String)>,
    #[serde(default)]
    priority: u8,
    #[serde(default)]
    body_len: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FedHttpRespMeta {
    status: u16,
    #[serde(default)]
    headers: Vec<(String, String)>,
    #[serde(default)]
    body_len: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FedBlobReqMeta {
    auth_token: String,
    sha256: String,
    #[serde(default)]
    mime_type: Option<String>,
    total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FedTunnelReqMeta {
    pub auth_token: String,
    /// `"port_tunnel"` (validated session/browser port tunnel) or `"local_http_raw"` (authenticated local HTTP/WS upgrade stream).
    pub mode: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub priority: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FedTunnelRespMeta {
    pub ok: bool,
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Adapts a QUIC `(RecvStream, SendStream)` pair into a single `tokio::io::AsyncRead + AsyncWrite`
/// stream so `tokio-tungstenite` and `copy_bidirectional` operate natively over QUIC `MuxTunnel`.
pub struct QuicBiStream {
    pub recv: quinn::RecvStream,
    pub send: quinn::SendStream,
}

impl tokio::io::AsyncRead for QuicBiStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        tokio::io::AsyncRead::poll_read(std::pin::Pin::new(&mut self.recv), cx, buf)
    }
}

impl tokio::io::AsyncWrite for QuicBiStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        tokio::io::AsyncWrite::poll_write(std::pin::Pin::new(&mut self.send), cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        tokio::io::AsyncWrite::poll_flush(std::pin::Pin::new(&mut self.send), cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        tokio::io::AsyncWrite::poll_shutdown(std::pin::Pin::new(&mut self.send), cx)
    }
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_hop_by_hop(lower: &str) -> bool {
    matches!(
        lower,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn normalize_path_and_query(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "/".to_string()
    } else if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    }
}

fn has_auth_credential(headers: &[(String, String)], path_and_query: &str) -> bool {
    if headers.iter().any(|(k, _)| {
        matches!(
            k.to_ascii_lowercase().as_str(),
            "authorization" | "x-agentsdock-token" | "x-zenithdock-token"
        )
    }) {
        return true;
    }
    path_and_query
        .split_once('?')
        .map(|(_, q)| q.split('&').any(|p| p.split('=').next() == Some("token")))
        .unwrap_or(false)
}

fn extract_auth_token(headers: &[(String, String)], path_and_query: &str) -> String {
    for (k, v) in headers {
        let lower = k.to_ascii_lowercase();
        if lower == "authorization" {
            let trimmed = v.trim();
            if let Some(tok) = trimmed
                .strip_prefix("Bearer ")
                .or_else(|| trimmed.strip_prefix("bearer "))
            {
                let t = tok.trim();
                if !t.is_empty() {
                    return t.to_string();
                }
            }
        } else if lower == "x-agentsdock-token" || lower == "x-zenithdock-token" {
            let t = v.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    if let Some((_, q)) = path_and_query.split_once('?') {
        for part in q.split('&') {
            if let Some((k, v)) = part.split_once('=') {
                if k == "token" && !v.is_empty() {
                    return v.to_string();
                }
            }
        }
    }
    String::new()
}

fn extract_path_and_query_from_url(http_url: &str) -> Result<String> {
    let uri: Uri = http_url
        .parse()
        .map_err(|e| anyhow!("invalid HTTP URL for federation request '{http_url}': {e}"))?;
    Ok(uri
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string()))
}

async fn read_bounded_exact(
    recv: &mut quinn::RecvStream,
    expected_len: usize,
    max_len: usize,
) -> Result<Vec<u8>> {
    if expected_len > max_len {
        bail!("federation payload length {expected_len} exceeds limit {max_len}");
    }
    let mut out = Vec::with_capacity(expected_len.min(256 * 1024));
    let mut chunk = [0u8; STREAM_CHUNK_BYTES];
    while out.len() < expected_len {
        let remaining = expected_len - out.len();
        let to_read = remaining.min(chunk.len());
        match recv.read(&mut chunk[..to_read]).await? {
            Some(0) => continue,
            Some(n) => out.extend_from_slice(&chunk[..n]),
            None => bail!(
                "truncated federation payload: expected {expected_len} bytes, got {}",
                out.len()
            ),
        }
    }
    Ok(out)
}

async fn write_chunked(send: &mut quinn::SendStream, data: &[u8]) -> Result<()> {
    for chunk in data.chunks(STREAM_CHUNK_BYTES) {
        send.write_all(chunk).await?;
    }
    Ok(())
}

async fn write_prefix_and_meta<T: Serialize>(
    send: &mut quinn::SendStream,
    prefix: Option<&[u8]>,
    meta: &T,
) -> Result<usize> {
    let json = serde_json::to_vec(meta)?;
    if json.len() > MAX_FED_PRE_AUTH_META_BYTES {
        bail!(
            "federation metadata exceeds {} byte limit: {}",
            MAX_FED_PRE_AUTH_META_BYTES,
            json.len()
        );
    }
    let prefix_len = prefix.map_or(0, <[u8]>::len);
    let mut frame = Vec::with_capacity(prefix_len + 4 + json.len());
    if let Some(p) = prefix {
        frame.extend_from_slice(p);
    }
    frame.extend_from_slice(&(json.len() as u32).to_be_bytes());
    frame.extend_from_slice(&json);
    send.write_all(&frame).await?;
    Ok(frame.len())
}

async fn write_meta_frame<T: Serialize>(send: &mut quinn::SendStream, meta: &T) -> Result<usize> {
    write_prefix_and_meta(send, None, meta).await
}

async fn read_meta_bytes(recv: &mut quinn::RecvStream, max_len: usize) -> Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let meta_len = u32::from_be_bytes(len_buf) as usize;
    if meta_len > max_len {
        bail!("federation metadata length {meta_len} exceeds {max_len} byte limit");
    }
    let mut buf = vec![0u8; meta_len];
    if meta_len > 0 {
        recv.read_exact(&mut buf).await?;
    }
    Ok(buf)
}

async fn write_http_response(
    send: &mut quinn::SendStream,
    status: u16,
    headers: Vec<(String, String)>,
    body: &[u8],
) -> Result<()> {
    let meta = FedHttpRespMeta {
        status,
        headers,
        body_len: body.len() as u64,
    };
    if body.len() <= STREAM_CHUNK_BYTES {
        let json = serde_json::to_vec(&meta)?;
        if json.len() > MAX_FED_PRE_AUTH_META_BYTES {
            bail!(
                "federation response metadata exceeds {} byte limit: {}",
                MAX_FED_PRE_AUTH_META_BYTES,
                json.len()
            );
        }
        let mut frame = Vec::with_capacity(4 + json.len() + body.len());
        frame.extend_from_slice(&(json.len() as u32).to_be_bytes());
        frame.extend_from_slice(&json);
        frame.extend_from_slice(body);
        send.write_all(&frame).await?;
    } else {
        write_meta_frame(send, &meta).await?;
        write_chunked(send, body).await?;
    }
    send.finish()?;
    Ok(())
}

async fn write_http_json_error(
    send: &mut quinn::SendStream,
    status: u16,
    detail: &str,
) -> Result<()> {
    let body = serde_json::json!({ "detail": detail }).to_string();
    write_http_response(
        send,
        status,
        vec![("content-type".into(), "application/json".into())],
        body.as_bytes(),
    )
    .await
}

fn loopback_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(DEFAULT_FED_REQUEST_TIMEOUT)
            .build()
            .expect("build loopback federation reqwest client")
    })
}

/// Invokes an `axum::Router` directly in-process via `axum::ServiceExt`'s `Service` supertrait,
/// avoiding a loopback TCP hop and requiring no extra `tower` dependency.
async fn invoke_axum_router(router: Router, req: Request<Body>) -> Response {
    async fn oneshot_service<S>(
        mut svc: S,
        req: Request<Body>,
    ) -> std::result::Result<S::Response, S::Error>
    where
        S: axum::ServiceExt<Request<Body>>,
    {
        futures_util::future::poll_fn(|cx| svc.poll_ready(cx)).await?;
        svc.call(req).await
    }

    match oneshot_service(router.into_service::<Body>(), req).await {
        Ok(resp) => resp,
        Err(infallible) => match infallible {},
    }
}

async fn dispatch_http_via_router(
    router: Router,
    method: Method,
    path_and_query: &str,
    headers: &[(String, String)],
    auth_token: &str,
    body: Vec<u8>,
) -> Result<(u16, Vec<(String, String)>, Vec<u8>)> {
    let uri: Uri = path_and_query
        .parse()
        .map_err(|e| anyhow!("invalid URI '{path_and_query}': {e}"))?;
    let mut builder = Request::builder().method(method).uri(uri);
    let mut saw_content_length = false;
    for (k, v) in headers {
        let lower = k.to_ascii_lowercase();
        if lower == "host" || is_hop_by_hop(&lower) {
            continue;
        }
        if lower == "content-length" {
            saw_content_length = true;
            builder = builder.header(header::CONTENT_LENGTH, body.len().to_string());
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            builder = builder.header(hn, hv);
        }
    }
    if !saw_content_length && !body.is_empty() {
        builder = builder.header(header::CONTENT_LENGTH, body.len().to_string());
    }
    if !auth_token.is_empty() && !has_auth_credential(headers, path_and_query) {
        if let Ok(hv) = HeaderValue::from_str(auth_token) {
            builder = builder.header("x-agentsdock-token", hv);
        }
    }
    let req = builder
        .body(Body::from(body))
        .map_err(|e| anyhow!("failed to build local HTTP request: {e}"))?;
    let resp = invoke_axum_router(router, req).await;
    let status = resp.status().as_u16();
    let mut resp_headers = Vec::new();
    for (k, v) in resp.headers() {
        let lower = k.as_str().to_ascii_lowercase();
        if is_hop_by_hop(&lower) {
            continue;
        }
        if let Ok(vs) = v.to_str() {
            resp_headers.push((k.as_str().to_string(), vs.to_string()));
        }
    }
    let body_bytes = to_bytes(resp.into_body(), MAX_FED_HTTP_BODY_BYTES)
        .await
        .map_err(|e| anyhow!("local router response body read failed: {e}"))?;
    Ok((status, resp_headers, body_bytes.to_vec()))
}

async fn dispatch_http_via_loopback(
    store: &ServerStore,
    method: Method,
    path_and_query: &str,
    headers: &[(String, String)],
    auth_token: &str,
    body: Vec<u8>,
) -> Result<(u16, Vec<(String, String)>, Vec<u8>)> {
    let url = format!("{}{}", store.http_origin(), path_and_query);
    let req_method = reqwest::Method::from_bytes(method.as_str().as_bytes())
        .map_err(|e| anyhow!("invalid HTTP method: {e}"))?;
    let mut rb = loopback_http_client().request(req_method, url);
    for (k, v) in headers {
        let lower = k.to_ascii_lowercase();
        if lower == "host" || lower == "content-length" || is_hop_by_hop(&lower) {
            continue;
        }
        rb = rb.header(k.as_str(), v.as_str());
    }
    if !auth_token.is_empty() && !has_auth_credential(headers, path_and_query) {
        rb = rb.header("X-AgentsDock-Token", auth_token);
    }
    if !body.is_empty() && !matches!(method, Method::GET | Method::HEAD) {
        rb = rb.body(body);
    }
    let resp = rb.send().await?;
    let status = resp.status().as_u16();
    let mut resp_headers = Vec::new();
    for (k, v) in resp.headers() {
        let lower = k.as_str().to_ascii_lowercase();
        if is_hop_by_hop(&lower) {
            continue;
        }
        if let Ok(vs) = v.to_str() {
            resp_headers.push((k.as_str().to_string(), vs.to_string()));
        }
    }
    let bytes = resp.bytes().await?;
    if bytes.len() > MAX_FED_HTTP_BODY_BYTES {
        bail!(
            "loopback response body exceeds {} byte limit",
            MAX_FED_HTTP_BODY_BYTES
        );
    }
    Ok((status, resp_headers, bytes.to_vec()))
}

/// Handles an accepted QUIC bidirectional federation stream whose 4-byte `b"ADKF"` magic
/// header has already been consumed by `quic_api`.
pub async fn handle_federation_stream(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    store: Arc<ServerStore>,
    local_http_router: Option<Router>,
) -> Result<()> {
    let mut hdr = [0u8; 2];
    recv.read_exact(&mut hdr).await?;
    let version = hdr[0];
    let op = hdr[1];
    if version != FEDERATION_PROTO_VERSION {
        bail!("unsupported ADKF federation version: {version}");
    }

    // Strict pre-authentication metadata ceiling (64 KiB) BEFORE allocating larger buffers.
    let meta_bytes = read_meta_bytes(&mut recv, MAX_FED_PRE_AUTH_META_BYTES).await?;

    match op {
        OP_FED_HTTP_PROXY => {
            let meta: FedHttpReqMeta = match serde_json::from_slice(&meta_bytes) {
                Ok(m) => m,
                Err(e) => {
                    write_http_json_error(&mut send, StatusCode::BAD_REQUEST.as_u16(), &format!("invalid request metadata: {e}")).await?;
                    return Ok(());
                }
            };

            // Constant-time auth check BEFORE reading/allocating request body > 64 KiB.
            if !store.authorize_token(Some(&meta.auth_token)) {
                write_http_json_error(&mut send, StatusCode::UNAUTHORIZED.as_u16(), "unauthorized").await?;
                return Ok(());
            }

            if meta.body_len as usize > MAX_FED_HTTP_BODY_BYTES {
                write_http_json_error(
                    &mut send,
                    StatusCode::PAYLOAD_TOO_LARGE.as_u16(),
                    "request body exceeds 64 MiB limit",
                )
                .await?;
                return Ok(());
            }

            let body = read_bounded_exact(&mut recv, meta.body_len as usize, MAX_FED_HTTP_BODY_BYTES).await?;
            let method = match Method::from_bytes(meta.method.as_bytes()) {
                Ok(m) => m,
                Err(_) => {
                    write_http_json_error(&mut send, StatusCode::BAD_REQUEST.as_u16(), "invalid HTTP method").await?;
                    return Ok(());
                }
            };
            let path_and_query = normalize_path_and_query(&meta.path_and_query);

            let res = if let Some(router) = local_http_router {
                dispatch_http_via_router(
                    router,
                    method,
                    &path_and_query,
                    &meta.headers,
                    &meta.auth_token,
                    body,
                )
                .await
            } else {
                dispatch_http_via_loopback(
                    &store,
                    method,
                    &path_and_query,
                    &meta.headers,
                    &meta.auth_token,
                    body,
                )
                .await
            };

            match res {
                Ok((status, headers, resp_body)) => {
                    write_http_response(&mut send, status, headers, &resp_body).await?;
                }
                Err(e) => {
                    write_http_json_error(
                        &mut send,
                        StatusCode::BAD_GATEWAY.as_u16(),
                        &format!("local dispatch failed: {e}"),
                    )
                    .await?;
                }
            }
            Ok(())
        }

        OP_FED_BLOB_RELAY => {
            let meta: FedBlobReqMeta = match serde_json::from_slice(&meta_bytes) {
                Ok(m) => m,
                Err(e) => {
                    write_meta_frame(
                        &mut send,
                        &FedBlobRelayResponse {
                            ok: false,
                            status: 400,
                            sha256: String::new(),
                            bytes: 0,
                            error: Some(format!("invalid blob metadata: {e}")),
                        },
                    )
                    .await?;
                    send.finish()?;
                    return Ok(());
                }
            };

            // Constant-time auth check BEFORE reading/allocating blob bytes.
            if !store.authorize_token(Some(&meta.auth_token)) {
                write_meta_frame(
                    &mut send,
                    &FedBlobRelayResponse {
                        ok: false,
                        status: 401,
                        sha256: String::new(),
                        bytes: 0,
                        error: Some("unauthorized".into()),
                    },
                )
                .await?;
                send.finish()?;
                return Ok(());
            }

            if !meta.sha256.is_empty() && !is_valid_sha256_hex(&meta.sha256) {
                write_meta_frame(
                    &mut send,
                    &FedBlobRelayResponse {
                        ok: false,
                        status: 400,
                        sha256: String::new(),
                        bytes: 0,
                        error: Some("invalid sha256".into()),
                    },
                )
                .await?;
                send.finish()?;
                return Ok(());
            }

            if meta.total_bytes as usize > MAX_FED_BLOB_BYTES {
                write_meta_frame(
                    &mut send,
                    &FedBlobRelayResponse {
                        ok: false,
                        status: 413,
                        sha256: String::new(),
                        bytes: 0,
                        error: Some("blob exceeds 64 MiB limit".into()),
                    },
                )
                .await?;
                send.finish()?;
                return Ok(());
            }

            let expected_len = meta.total_bytes as usize;
            let mut buf = Vec::with_capacity(expected_len.min(256 * 1024));
            let mut hasher = Sha256::new();
            let mut chunk = [0u8; STREAM_CHUNK_BYTES];
            while buf.len() < expected_len {
                let to_read = (expected_len - buf.len()).min(chunk.len());
                match recv.read(&mut chunk[..to_read]).await? {
                    Some(0) => continue,
                    Some(n) => {
                        hasher.update(&chunk[..n]);
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    None => {
                        write_meta_frame(
                            &mut send,
                            &FedBlobRelayResponse {
                                ok: false,
                                status: 400,
                                sha256: String::new(),
                                bytes: buf.len() as u64,
                                error: Some("truncated blob relay stream".into()),
                            },
                        )
                        .await?;
                        send.finish()?;
                        return Ok(());
                    }
                }
            }

            let actual_sha = hex::encode(hasher.finalize());
            if !meta.sha256.is_empty()
                && !constant_time_eq_str(&actual_sha, &meta.sha256.to_ascii_lowercase())
            {
                write_meta_frame(
                    &mut send,
                    &FedBlobRelayResponse {
                        ok: false,
                        status: 400,
                        sha256: actual_sha,
                        bytes: buf.len() as u64,
                        error: Some("blob sha256 mismatch".into()),
                    },
                )
                .await?;
                send.finish()?;
                return Ok(());
            }

            let reply = match store.put_blob(&buf, meta.mime_type.as_deref()) {
                Ok(stored_sha) => FedBlobRelayResponse {
                    ok: true,
                    status: 200,
                    sha256: stored_sha,
                    bytes: buf.len() as u64,
                    error: None,
                },
                Err(e) => FedBlobRelayResponse {
                    ok: false,
                    status: 500,
                    sha256: actual_sha,
                    bytes: buf.len() as u64,
                    error: Some(e.to_string()),
                },
            };
            write_meta_frame(&mut send, &reply).await?;
            send.finish()?;
            Ok(())
        }

        OP_FED_TUNNEL_STREAM => {
            let meta: FedTunnelReqMeta = match serde_json::from_slice(&meta_bytes) {
                Ok(m) => m,
                Err(e) => {
                    write_meta_frame(
                        &mut send,
                        &FedTunnelRespMeta {
                            ok: false,
                            status: 400,
                            error: Some(format!("invalid tunnel metadata: {e}")),
                        },
                    )
                    .await?;
                    let _ = send.finish();
                    return Ok(());
                }
            };

            if !store.authorize_token(Some(&meta.auth_token)) {
                write_meta_frame(
                    &mut send,
                    &FedTunnelRespMeta {
                        ok: false,
                        status: 401,
                        error: Some("unauthorized".into()),
                    },
                )
                .await?;
                let _ = send.finish();
                return Ok(());
            }

            match meta.mode.as_str() {
                "port_tunnel" => {
                    let Some(session_id) = meta.session_id.as_deref().filter(|s| !s.is_empty()) else {
                        write_meta_frame(
                            &mut send,
                            &FedTunnelRespMeta {
                                ok: false,
                                status: 400,
                                error: Some("session_id is required for port_tunnel".into()),
                            },
                        )
                        .await?;
                        let _ = send.finish();
                        return Ok(());
                    };
                    let Some(port) = meta.port else {
                        write_meta_frame(
                            &mut send,
                            &FedTunnelRespMeta {
                                ok: false,
                                status: 400,
                                error: Some("port is required for port_tunnel".into()),
                            },
                        )
                        .await?;
                        let _ = send.finish();
                        return Ok(());
                    };
                    let (mut tcp, _slot_guard, mut retire_rx) = match crate::port_tunnel::open_validated_port_tunnel(
                        &store,
                        session_id,
                        &port.to_string(),
                        meta.host.as_deref(),
                    )
                    .await
                    {
                        Ok(ok) => ok,
                        Err((code, msg)) => {
                            let status = match code {
                                crate::port_tunnel::CLOSE_UNAUTHORIZED => 401,
                                crate::port_tunnel::CLOSE_NOT_FOUND => 404,
                                crate::port_tunnel::CLOSE_ARCHIVED => 409,
                                crate::port_tunnel::CLOSE_LIMIT => 429,
                                crate::port_tunnel::CLOSE_UNREACHABLE => 502,
                                _ => 400,
                            };
                            write_meta_frame(
                                &mut send,
                                &FedTunnelRespMeta {
                                    ok: false,
                                    status,
                                    error: Some(msg),
                                },
                            )
                            .await?;
                            let _ = send.finish();
                            return Ok(());
                        }
                    };

                    write_meta_frame(
                        &mut send,
                        &FedTunnelRespMeta {
                            ok: true,
                            status: 200,
                            error: None,
                        },
                    )
                    .await?;
                    let mut quic_io = QuicBiStream { recv, send };
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut quic_io, &mut tcp) => {}
                        _ = retire_rx.changed() => {}
                    }
                    let _ = quic_io.send.finish();
                    Ok(())
                }

                "local_http_raw" => {
                    let http_port = store.http_port();
                    if http_port == 0 {
                        write_meta_frame(
                            &mut send,
                            &FedTunnelRespMeta {
                                ok: false,
                                status: 503,
                                error: Some("local HTTP port is not bound".into()),
                            },
                        )
                        .await?;
                        let _ = send.finish();
                        return Ok(());
                    }
                    let tcp_res = tokio::time::timeout(
                        Duration::from_secs(5),
                        tokio::net::TcpStream::connect(("127.0.0.1", http_port)),
                    )
                    .await;
                    let mut tcp = match tcp_res {
                        Ok(Ok(s)) => {
                            let _ = s.set_nodelay(true);
                            s
                        }
                        _ => {
                            write_meta_frame(
                                &mut send,
                                &FedTunnelRespMeta {
                                    ok: false,
                                    status: 502,
                                    error: Some("local HTTP listener unreachable".into()),
                                },
                            )
                            .await?;
                            let _ = send.finish();
                            return Ok(());
                        }
                    };
                    write_meta_frame(
                        &mut send,
                        &FedTunnelRespMeta {
                            ok: true,
                            status: 200,
                            error: None,
                        },
                    )
                    .await?;
                    let mut quic_io = QuicBiStream { recv, send };
                    let _ = tokio::io::copy_bidirectional(&mut quic_io, &mut tcp).await;
                    let _ = quic_io.send.finish();
                    Ok(())
                }

                other => {
                    write_meta_frame(
                        &mut send,
                        &FedTunnelRespMeta {
                            ok: false,
                            status: 400,
                            error: Some(format!("unsupported tunnel mode: {other}")),
                        },
                    )
                    .await?;
                    let _ = send.finish();
                    Ok(())
                }
            }
        }

        other => bail!("unknown ADKF federation op: 0x{other:02x}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PoolKey {
    quic_addr: String,
    cert_fingerprint_sha256: String,
}

struct PooledConn {
    client: Arc<QuicClient>,
    connection: quinn::Connection,
}

struct PoolSlot {
    connect_lock: tokio::sync::Mutex<()>,
    conn: RwLock<Option<PooledConn>>,
}

impl PoolSlot {
    fn new() -> Self {
        Self {
            connect_lock: tokio::sync::Mutex::new(()),
            conn: RwLock::new(None),
        }
    }
}

/// Persistent pinned-certificate QUIC connection pool for Hub-to-Hub federation.
/// Multiplexes concurrent HTTP proxy calls and SHA-256 blob relays over one QUIC UDP
/// connection per `(quic_addr, cert_fingerprint_sha256)` peer.
pub struct FederationQuicPool {
    slots: Mutex<HashMap<PoolKey, Arc<PoolSlot>>>,
    http: reqwest::Client,
    streams_sent: AtomicU64,
    fallback_count: AtomicU64,
    bytes_transferred: AtomicU64,
}

impl FederationQuicPool {
    pub fn new() -> Arc<Self> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(DEFAULT_FED_REQUEST_TIMEOUT)
            .build()
            .expect("build federation fallback reqwest client");
        Arc::new(Self {
            slots: Mutex::new(HashMap::new()),
            http,
            streams_sent: AtomicU64::new(0),
            fallback_count: AtomicU64::new(0),
            bytes_transferred: AtomicU64::new(0),
        })
    }

    pub fn global() -> Arc<Self> {
        static GLOBAL: OnceLock<Arc<FederationQuicPool>> = OnceLock::new();
        GLOBAL.get_or_init(Self::new).clone()
    }

    pub fn record_fallback(&self) {
        self.fallback_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn stats(&self) -> FederationPoolStats {
        let slots: Vec<Arc<PoolSlot>> = self.slots.lock().values().cloned().collect();
        let active_connections = slots
            .iter()
            .filter(|slot| {
                slot.conn
                    .read()
                    .as_ref()
                    .is_some_and(|pc| pc.connection.close_reason().is_none())
            })
            .count();
        FederationPoolStats {
            active_connections,
            streams_sent: self.streams_sent.load(Ordering::Relaxed),
            fallback_count: self.fallback_count.load(Ordering::Relaxed),
            bytes_transferred: self.bytes_transferred.load(Ordering::Relaxed),
        }
    }

    pub fn close_all(&self) {
        let slots: Vec<Arc<PoolSlot>> = self.slots.lock().drain().map(|(_, v)| v).collect();
        for slot in slots {
            if let Some(pc) = slot.conn.write().take() {
                pc.connection.close(0u32.into(), b"pool_close");
                pc.client.close();
            }
        }
    }

    fn slot_for(&self, target: &QuicFederationTarget) -> Arc<PoolSlot> {
        let key = PoolKey {
            quic_addr: target.quic_addr.trim().to_string(),
            cert_fingerprint_sha256: target
                .cert_fingerprint_sha256
                .trim()
                .strip_prefix("sha256:")
                .unwrap_or(target.cert_fingerprint_sha256.trim())
                .trim()
                .to_ascii_lowercase(),
        };
        let mut map = self.slots.lock();
        map.entry(key)
            .or_insert_with(|| Arc::new(PoolSlot::new()))
            .clone()
    }

    async fn resolve_quic_addr(addr: &str) -> Result<SocketAddr> {
        let trimmed = addr.trim();
        if let Ok(sock) = trimmed.parse::<SocketAddr>() {
            return Ok(sock);
        }
        let mut addrs = tokio::net::lookup_host(trimmed)
            .await
            .map_err(|e| anyhow!("failed to resolve QUIC address '{trimmed}': {e}"))?;
        addrs
            .next()
            .ok_or_else(|| anyhow!("no socket addresses resolved for QUIC target '{trimmed}'"))
    }

    async fn get_or_connect(&self, target: &QuicFederationTarget) -> Result<quinn::Connection> {
        let slot = self.slot_for(target);
        if let Some(ref pc) = *slot.conn.read() {
            if pc.connection.close_reason().is_none() {
                return Ok(pc.connection.clone());
            }
        }

        // Single-flight connect per peer key so N concurrent cold requests share 1 QUIC connection.
        let _guard = slot.connect_lock.lock().await;
        if let Some(ref pc) = *slot.conn.read() {
            if pc.connection.close_reason().is_none() {
                return Ok(pc.connection.clone());
            }
        }

        let old = slot.conn.write().take();
        if let Some(stale) = old {
            stale.connection.close(0u32.into(), b"reconnect");
            stale.client.close();
        }

        let sock_addr = Self::resolve_quic_addr(&target.quic_addr).await?;
        let client = Arc::new(QuicClient::new_pinned(&target.cert_fingerprint_sha256)?);
        let connection = client
            .connect(sock_addr, target.server_name_or_default())
            .await?;
        *slot.conn.write() = Some(PooledConn {
            client,
            connection: connection.clone(),
        });
        Ok(connection)
    }

    fn evict_if_same(&self, target: &QuicFederationTarget, stale_id: usize) {
        let slot = self.slot_for(target);
        let mut guard = slot.conn.write();
        if guard
            .as_ref()
            .is_some_and(|pc| pc.connection.stable_id() == stale_id)
        {
            if let Some(pc) = guard.take() {
                pc.connection.close(0u32.into(), b"evicted");
                pc.client.close();
            }
        }
    }

    async fn open_bi_with_retry(
        &self,
        target: &QuicFederationTarget,
    ) -> Result<(quinn::SendStream, quinn::RecvStream)> {
        let conn = self.get_or_connect(target).await?;
        match conn.open_bi().await {
            Ok(pair) => Ok(pair),
            Err(first_err) => {
                self.evict_if_same(target, conn.stable_id());
                let fresh = self.get_or_connect(target).await.map_err(|reconn_err| {
                    anyhow!(
                        "QUIC stream open failed ({first_err}) and reconnect failed ({reconn_err})"
                    )
                })?;
                fresh.open_bi().await.map_err(Into::into)
            }
        }
    }

    pub async fn proxy_http(
        &self,
        target: &QuicFederationTarget,
        req: FedHttpRequest,
    ) -> Result<FedHttpResponse> {
        self.proxy_http_with_timeout(target, req, DEFAULT_FED_REQUEST_TIMEOUT)
            .await
    }

    pub async fn proxy_http_with_timeout(
        &self,
        target: &QuicFederationTarget,
        req: FedHttpRequest,
        timeout: Duration,
    ) -> Result<FedHttpResponse> {
        if req.body.len() > MAX_FED_HTTP_BODY_BYTES {
            bail!(
                "federation HTTP request body exceeds {} byte limit",
                MAX_FED_HTTP_BODY_BYTES
            );
        }

        let (mut send, mut recv) = self.open_bi_with_retry(target).await?;
        let _ = send.set_priority(Priority::from_u8(req.priority).quic_priority());

        let meta = FedHttpReqMeta {
            auth_token: req.auth_token,
            method: req.method,
            path_and_query: normalize_path_and_query(&req.path_and_query),
            headers: req.headers,
            priority: req.priority,
            body_len: req.body.len() as u64,
        };

        let exchange = async {
            let mut prefix = [0u8; 6];
            prefix[0..4].copy_from_slice(&FEDERATION_STREAM_MAGIC);
            prefix[4] = FEDERATION_PROTO_VERSION;
            prefix[5] = OP_FED_HTTP_PROXY;
            let header_wire = write_prefix_and_meta(&mut send, Some(&prefix), &meta).await?;
            if !req.body.is_empty() {
                write_chunked(&mut send, &req.body).await?;
            }
            send.finish()?;

            self.streams_sent.fetch_add(1, Ordering::Relaxed);
            let sent_bytes = (header_wire + req.body.len()) as u64;

            let resp_meta_bytes = read_meta_bytes(&mut recv, MAX_FED_PRE_AUTH_META_BYTES).await?;
            let resp_meta: FedHttpRespMeta = serde_json::from_slice(&resp_meta_bytes)?;
            let resp_body = read_bounded_exact(
                &mut recv,
                resp_meta.body_len as usize,
                MAX_FED_HTTP_BODY_BYTES,
            )
            .await?;

            let recv_bytes = (4 + resp_meta_bytes.len() + resp_body.len()) as u64;
            self.bytes_transferred
                .fetch_add(sent_bytes + recv_bytes, Ordering::Relaxed);

            Ok::<FedHttpResponse, anyhow::Error>(FedHttpResponse {
                status: resp_meta.status,
                headers: resp_meta.headers,
                body: resp_body,
            })
        };

        match tokio::time::timeout(timeout, exchange).await {
            Ok(res) => res,
            Err(_) => {
                let _ = send.reset(0u32.into());
                bail!("QUIC federation HTTP request timed out after {:?}", timeout)
            }
        }
    }

    pub async fn relay_blob(
        &self,
        target: &QuicFederationTarget,
        auth_token: &str,
        data: &[u8],
        mime_type: Option<&str>,
    ) -> Result<String> {
        if data.len() > MAX_FED_BLOB_BYTES {
            bail!("blob exceeds {} byte limit", MAX_FED_BLOB_BYTES);
        }
        let expected_sha = hex::encode(Sha256::digest(data));
        let (mut send, mut recv) = self.open_bi_with_retry(target).await?;
        let _ = send.set_priority(Priority::P4BackgroundBulk.quic_priority());

        let meta = FedBlobReqMeta {
            auth_token: auth_token.to_string(),
            sha256: expected_sha.clone(),
            mime_type: mime_type.map(ToString::to_string),
            total_bytes: data.len() as u64,
        };

        let mut prefix = [0u8; 6];
        prefix[0..4].copy_from_slice(&FEDERATION_STREAM_MAGIC);
        prefix[4] = FEDERATION_PROTO_VERSION;
        prefix[5] = OP_FED_BLOB_RELAY;
        let header_wire = write_prefix_and_meta(&mut send, Some(&prefix), &meta).await?;
        if !data.is_empty() {
            write_chunked(&mut send, data).await?;
        }
        send.finish()?;

        self.streams_sent.fetch_add(1, Ordering::Relaxed);
        let sent_bytes = (header_wire + data.len()) as u64;

        let resp_bytes = read_meta_bytes(&mut recv, MAX_FED_PRE_AUTH_META_BYTES).await?;
        let resp: FedBlobRelayResponse = serde_json::from_slice(&resp_bytes)?;
        self.bytes_transferred
            .fetch_add(sent_bytes + 4 + resp_bytes.len() as u64, Ordering::Relaxed);

        if !resp.ok {
            bail!(
                "QUIC blob relay rejected (status {}): {}",
                resp.status,
                resp.error.unwrap_or_else(|| "unknown error".into())
            );
        }
        if !constant_time_eq_str(&resp.sha256.to_ascii_lowercase(), &expected_sha) {
            bail!(
                "QUIC blob relay sha256 mismatch: expected {expected_sha}, got {}",
                resp.sha256
            );
        }
        Ok(resp.sha256)
    }

    /// Opens a raw bidirectional QUIC tunnel stream (`OP_FED_TUNNEL_STREAM = 0x03`) over the
    /// pooled federation connection (native QUIC flow control, zero TCP-over-TCP or JSON ACK window).
    pub async fn open_tunnel_stream(
        &self,
        target: &QuicFederationTarget,
        meta: FedTunnelReqMeta,
    ) -> Result<QuicBiStream> {
        let (mut send, mut recv) = self.open_bi_with_retry(target).await?;
        let _ = send.set_priority(Priority::from_u8(meta.priority).quic_priority());

        let mut prefix = [0u8; 6];
        prefix[0..4].copy_from_slice(&FEDERATION_STREAM_MAGIC);
        prefix[4] = FEDERATION_PROTO_VERSION;
        prefix[5] = OP_FED_TUNNEL_STREAM;
        let header_wire = write_prefix_and_meta(&mut send, Some(&prefix), &meta).await?;
        self.streams_sent.fetch_add(1, Ordering::Relaxed);
        self.bytes_transferred
            .fetch_add(header_wire as u64, Ordering::Relaxed);

        let resp_bytes = tokio::time::timeout(
            Duration::from_secs(10),
            read_meta_bytes(&mut recv, MAX_FED_PRE_AUTH_META_BYTES),
        )
        .await
        .map_err(|_| anyhow!("QUIC tunnel handshake timed out"))??;
        let resp: FedTunnelRespMeta = serde_json::from_slice(&resp_bytes)?;
        if !resp.ok {
            let _ = send.reset(0u32.into());
            bail!(
                "QUIC tunnel rejected (status {}): {}",
                resp.status,
                resp.error.unwrap_or_else(|| "unknown error".into())
            );
        }
        Ok(QuicBiStream { recv, send })
    }

    /// Tries QUIC `MuxTunnel` first when `quic_target` is present; transparently falls back
    /// to HTTP (`reqwest`) when `quic_target` is absent or unreachable (e.g. legacy Python Hub).
    pub async fn post_json_or_http(
        &self,
        quic_target: Option<&QuicFederationTarget>,
        http_url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<(u16, Vec<u8>)> {
        let mut norm_headers = headers.to_vec();
        if !norm_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        {
            norm_headers.push(("Content-Type".into(), "application/json".into()));
        }

        if let Some(target) = quic_target {
            if let Ok(path_and_query) = extract_path_and_query_from_url(http_url) {
                let auth_token = extract_auth_token(&norm_headers, &path_and_query);
                let req = FedHttpRequest {
                    auth_token,
                    method: "POST".into(),
                    path_and_query,
                    headers: norm_headers.clone(),
                    priority: Priority::P2Metadata as u8,
                    body: body.to_vec(),
                };
                match self.proxy_http(target, req).await {
                    Ok(resp) => return Ok((resp.status, resp.body)),
                    Err(e) => {
                        self.record_fallback();
                        tracing::debug!(
                            "QUIC federation POST to {} failed ({}); falling back to HTTP {}",
                            target.quic_addr,
                            e,
                            http_url
                        );
                    }
                }
            } else {
                self.record_fallback();
            }
        }

        let mut rb = self.http.post(http_url).body(body.to_vec());
        for (k, v) in &norm_headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        let resp = rb.send().await?;
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await?.to_vec();
        Ok((status, bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_compat::build_router;
    use crate::quic_api::serve_quic_with_router;
    use agentsdock_proto::{QuicServer, QuicServerConfig};
    use axum::routing::post;
    use axum::Json;
    use serde_json::{json, Value};
    use std::time::Instant;
    use tokio::net::TcpListener;

    struct TestHub {
        store: Arc<ServerStore>,
        quic_addr: SocketAddr,
        quic_fp: String,
        http_addr: SocketAddr,
        quic_task: tokio::task::JoinHandle<()>,
        http_task: tokio::task::JoinHandle<()>,
        quic_server: Arc<QuicServer>,
        _dir: tempfile::TempDir,
    }

    impl TestHub {
        async fn start(name: &str, token: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("hub.sqlite3");
            let store = Arc::new(
                ServerStore::open(
                    db_path.to_str().unwrap(),
                    name.to_string(),
                    token.to_string(),
                )
                .unwrap(),
            );
            let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let http_addr = http_listener.local_addr().unwrap();
            store.set_http_port(http_addr.port());

            let router = build_router(store.clone());
            let router_for_quic = router.clone();
            let http_task = tokio::spawn(async move {
                let _ = axum::serve(http_listener, router).await;
            });

            let quic_server = Arc::new(
                QuicServer::bind(QuicServerConfig {
                    bind_addr: "127.0.0.1:0".parse().unwrap(),
                    server_name: DEFAULT_SERVER_NAME.into(),
                })
                .unwrap(),
            );
            let quic_addr = quic_server.local_addr().unwrap();
            let quic_fp = quic_server.cert_fingerprint_sha256().to_string();
            store.set_quic_port(quic_addr.port());
            store.set_quic_cert_fingerprint(quic_fp.clone());

            let quic_task = tokio::spawn(serve_quic_with_router(
                quic_server.clone(),
                store.clone(),
                Some(db_path),
                Some(router_for_quic),
            ));

            Self {
                store,
                quic_addr,
                quic_fp,
                http_addr,
                quic_task,
                http_task,
                quic_server,
                _dir: dir,
            }
        }

        fn quic_target(&self) -> QuicFederationTarget {
            QuicFederationTarget::new(self.quic_addr.to_string(), self.quic_fp.clone())
        }

        fn shutdown(self) {
            self.quic_server.close();
            self.quic_task.abort();
            self.http_task.abort();
        }
    }

    #[tokio::test]
    async fn fifty_concurrent_multiplexed_http_requests_and_sha256_blob_relay_over_one_connection() {
        let tok_b = "hub-b-secret-token-0123456789abcdef01";
        let hub_b = TestHub::start("Hub B", tok_b).await;
        let target = hub_b.quic_target();
        let pool = FederationQuicPool::new();

        // 1. Run 50 concurrent multiplexed HTTP requests over ONE pooled QUIC connection.
        let started = Instant::now();
        let mut join_set = tokio::task::JoinSet::new();
        for i in 0..50usize {
            let pool_c = pool.clone();
            let target_c = target.clone();
            let tok = tok_b.to_string();
            join_set.spawn(async move {
                let req = if i % 5 == 0 {
                    FedHttpRequest {
                        auth_token: tok.clone(),
                        method: "POST".into(),
                        path_and_query: "/api/sessions".into(),
                        headers: vec![
                            ("X-AgentsDock-Token".into(), tok),
                            ("Content-Type".into(), "application/json".into()),
                        ],
                        priority: Priority::P1ActiveStream as u8,
                        body: serde_json::to_vec(&json!({
                            "title": format!("Mux Session {i}"),
                            "backend": "claude"
                        }))
                        .unwrap(),
                    }
                } else {
                    FedHttpRequest {
                        auth_token: tok.clone(),
                        method: "GET".into(),
                        path_and_query: "/api/health".into(),
                        headers: vec![("X-AgentsDock-Token".into(), tok)],
                        priority: Priority::P2Metadata as u8,
                        body: Vec::new(),
                    }
                };
                pool_c.proxy_http(&target_c, req).await
            });
        }

        let mut ok_count = 0usize;
        while let Some(res) = join_set.join_next().await {
            let resp = res.unwrap().unwrap();
            assert!(
                resp.status == 200 || resp.status == 201,
                "unexpected status: {}",
                resp.status
            );
            ok_count += 1;
        }
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(ok_count, 50);

        let st = pool.stats();
        assert_eq!(
            st.active_connections, 1,
            "all 50 concurrent streams must multiplex over exactly 1 QUIC connection"
        );
        assert!(st.streams_sent >= 50);
        assert!(st.bytes_transferred > 0);
        eprintln!(
            "[R5 bench] 50 concurrent multiplexed QUIC HTTP requests over 1 connection: {:.2} ms ({:.0} req/s), bytes_transferred={}",
            elapsed_ms,
            50.0 / (elapsed_ms / 1000.0).max(0.0001),
            st.bytes_transferred
        );

        // 2. Verify SHA-256 verified FedBlobRelay over the exact same pooled connection.
        let payload: Vec<u8> = (0..(512 * 1024))
            .map(|i| ((i * 37 + 13) % 251) as u8)
            .collect();
        let expected_sha = hex::encode(Sha256::digest(&payload));
        let blob_start = Instant::now();
        let stored_sha = pool
            .relay_blob(&target, tok_b, &payload, Some("application/octet-stream"))
            .await
            .unwrap();
        let blob_ms = blob_start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(stored_sha, expected_sha);
        assert_eq!(hub_b.store.get_blob(&stored_sha).unwrap().unwrap(), payload);
        let st_after = pool.stats();
        assert_eq!(st_after.active_connections, 1);
        assert!(st_after.streams_sent >= 51);
        eprintln!(
            "[R5 bench] 512 KiB SHA-256 FedBlobRelay over pooled QUIC: {:.2} ms ({:.1} MiB/s)",
            blob_ms,
            (payload.len() as f64 / (1024.0 * 1024.0)) / (blob_ms / 1000.0).max(0.0001)
        );

        // 2b. Warm 50-concurrent multiplexed GET /api/health burst over the already-pooled 1 QUIC connection.
        let warm_start = Instant::now();
        let mut warm_set = tokio::task::JoinSet::new();
        for _ in 0..50usize {
            let pool_c = pool.clone();
            let target_c = target.clone();
            let tok = tok_b.to_string();
            warm_set.spawn(async move {
                pool_c
                    .proxy_http(
                        &target_c,
                        FedHttpRequest {
                            auth_token: tok.clone(),
                            method: "GET".into(),
                            path_and_query: "/api/health".into(),
                            headers: vec![("X-AgentsDock-Token".into(), tok)],
                            priority: Priority::P2Metadata as u8,
                            body: Vec::new(),
                        },
                    )
                    .await
            });
        }
        while let Some(res) = warm_set.join_next().await {
            assert_eq!(res.unwrap().unwrap().status, 200);
        }
        let warm_ms = warm_start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(pool.stats().active_connections, 1);
        assert!(pool.stats().streams_sent >= 101);
        eprintln!(
            "[R5 bench] Warm 50 concurrent multiplexed GET /api/health over 1 QUIC conn: {:.2} ms ({:.2} ms/req amortized, {:.0} req/s)",
            warm_ms,
            warm_ms / 50.0,
            50.0 / (warm_ms / 1000.0).max(0.0001)
        );

        // 3. Reject bad token on both FedHttpProxy (401) and FedBlobRelay (error).
        let unauth = pool
            .proxy_http(
                &target,
                FedHttpRequest {
                    auth_token: "wrong-token".into(),
                    method: "GET".into(),
                    path_and_query: "/api/health".into(),
                    headers: vec![("X-AgentsDock-Token".into(), "wrong-token".into())],
                    priority: 0,
                    body: Vec::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(unauth.status, 401);
        assert!(pool
            .relay_blob(&target, "wrong-token", b"denied", None)
            .await
            .is_err());

        pool.close_all();
        hub_b.shutdown();
    }

    #[tokio::test]
    async fn pre_auth_metadata_cap_rejects_oversized_unauthenticated_federation_stream() {
        let hub = TestHub::start("Cap Hub", "secret-cap-token-0123456789abcdef").await;
        let client = QuicClient::new_pinned(&hub.quic_fp).unwrap();
        let conn = client.connect(hub.quic_addr, DEFAULT_SERVER_NAME).await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();

        // Claim 128 KiB metadata (> 64 KiB pre-auth limit) before any auth check.
        let mut prefix = Vec::with_capacity(10);
        prefix.extend_from_slice(&FEDERATION_STREAM_MAGIC);
        prefix.push(FEDERATION_PROTO_VERSION);
        prefix.push(OP_FED_HTTP_PROXY);
        prefix.extend_from_slice(&(128u32 * 1024).to_be_bytes());
        send.write_all(&prefix).await.unwrap();
        let _ = send.finish();

        let res = read_meta_bytes(&mut recv, MAX_FED_PRE_AUTH_META_BYTES).await;
        assert!(
            res.is_err(),
            "oversized pre-auth federation metadata must be rejected immediately"
        );
        conn.close(0u32.into(), b"done");
        client.close();
        hub.shutdown();
    }

    #[tokio::test]
    async fn post_json_or_http_prefers_quic_and_falls_back_transparently_to_http() {
        // 1. Live QUIC hub: post_json_or_http routes over QUIC with zero fallbacks.
        let tok = "hub-post-secret-token-0123456789abcdef";
        let hub = TestHub::start("Post Hub", tok).await;
        let pool = FederationQuicPool::new();
        let target = hub.quic_target();
        let http_url = format!("http://{}/api/sessions", hub.http_addr);
        let body = serde_json::to_vec(&json!({ "title": "Over QUIC", "backend": "claude" })).unwrap();
        let headers = vec![("X-AgentsDock-Token".into(), tok.to_string())];

        let (status, resp_bytes) = pool
            .post_json_or_http(Some(&target), &http_url, &headers, &body)
            .await
            .unwrap();
        assert!(status == 200 || status == 201, "status={status}");
        let parsed: Value = serde_json::from_slice(&resp_bytes).unwrap();
        assert_eq!(parsed["session"]["title"], "Over QUIC");
        assert_eq!(pool.stats().streams_sent, 1);
        assert_eq!(pool.stats().fallback_count, 0);

        // 2. Unreachable QUIC target + live legacy HTTP endpoint -> seamless fallback!
        let legacy_app = Router::new().route(
            "/api/legacy-echo",
            post(|Json(v): Json<Value>| async move { Json(json!({ "transport": "legacy_http", "echo": v })) }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let legacy_addr = listener.local_addr().unwrap();
        let legacy_srv = tokio::spawn(async move {
            let _ = axum::serve(listener, legacy_app).await;
        });

        // Wrong fingerprint against live QUIC server fails handshake fast (immediate TLS reject!)
        // and triggers transparent fallback to the HTTP URL.
        let bad_target = QuicFederationTarget::new(hub.quic_addr.to_string(), "00".repeat(32));
        let legacy_url = format!("http://{legacy_addr}/api/legacy-echo");
        let (fb_status, fb_bytes) = pool
            .post_json_or_http(Some(&bad_target), &legacy_url, &[], br#"{"hello":"fallback"}"#)
            .await
            .unwrap();
        assert_eq!(fb_status, 200);
        let fb_json: Value = serde_json::from_slice(&fb_bytes).unwrap();
        assert_eq!(fb_json["transport"], "legacy_http");
        assert_eq!(fb_json["echo"]["hello"], "fallback");
        assert_eq!(pool.stats().fallback_count, 1);

        legacy_srv.abort();
        pool.close_all();
        hub.shutdown();
    }

    #[tokio::test]
    async fn serve_quic_with_db_dispatches_federation_via_loopback_when_router_is_none() {
        use crate::quic_api::serve_quic_with_db;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("loopback.sqlite3");
        let tok = "loopback-secret-token-0123456789abcdef";
        let store = Arc::new(
            ServerStore::open(db_path.to_str().unwrap(), "Loopback Hub".into(), tok.into()).unwrap(),
        );
        let http_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_l.local_addr().unwrap();
        store.set_http_port(http_addr.port());
        let http_task = tokio::spawn(async move {
            let _ = axum::serve(http_l, build_router(store.clone())).await;
        });

        let quic_srv = Arc::new(
            QuicServer::bind(QuicServerConfig {
                bind_addr: "127.0.0.1:0".parse().unwrap(),
                server_name: DEFAULT_SERVER_NAME.into(),
            })
            .unwrap(),
        );
        let quic_addr = quic_srv.local_addr().unwrap();
        let quic_fp = quic_srv.cert_fingerprint_sha256().to_string();
        let store_for_quic = Arc::new(
            ServerStore::open(db_path.to_str().unwrap(), "Loopback Hub".into(), tok.into()).unwrap(),
        );
        store_for_quic.set_http_port(http_addr.port());
        let quic_task = tokio::spawn(serve_quic_with_db(
            quic_srv.clone(),
            store_for_quic,
            Some(db_path),
        ));

        let pool = FederationQuicPool::new();
        let target = QuicFederationTarget::new(quic_addr.to_string(), quic_fp);
        let resp = pool
            .proxy_http(
                &target,
                FedHttpRequest {
                    auth_token: tok.into(),
                    method: "GET".into(),
                    path_and_query: "/api/health".into(),
                    headers: vec![("X-AgentsDock-Token".into(), tok.into())],
                    priority: Priority::P2Metadata as u8,
                    body: Vec::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.status, 200);
        let body: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body["server_name"], "Loopback Hub");

        pool.close_all();
        quic_srv.close();
        quic_task.abort();
        http_task.abort();
    }

    #[tokio::test]
    async fn quic_tunnel_stream_pipes_port_tunnel_and_local_ws_with_auth_and_ssrf_guards() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_tungstenite::tungstenite::Message as TungMsg;
        use futures_util::StreamExt;

        let tok = "tunnel-secret-token-0123456789abcdef";
        let hub = TestHub::start("Tunnel Hub", tok).await;
        let sess = hub
            .store
            .create_session(None, "Tunnel Sess".into(), agentsdock_proto::Backend::Claude, None, None, None, None)
            .unwrap();

        // Start a real loopback echo server behind the Hub.
        let echo_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_port = echo_l.local_addr().unwrap().port();
        let echo_task = tokio::spawn(async move {
            if let Ok((mut s, _)) = echo_l.accept().await {
                let mut buf = [0u8; 4096];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        });

        let pool = FederationQuicPool::new();
        let target = QuicFederationTarget::new(hub.quic_addr.to_string(), hub.quic_fp.clone());

        // 1. Unauthorized token is rejected before opening any TCP socket.
        let bad_auth = pool
            .open_tunnel_stream(
                &target,
                FedTunnelReqMeta {
                    auth_token: "wrong-token".into(),
                    mode: "port_tunnel".into(),
                    session_id: Some(sess.id.clone()),
                    port: Some(echo_port),
                    host: None,
                    priority: Priority::P2Metadata as u8,
                },
            )
            .await;
        assert!(bad_auth.is_err());

        // 2. SSRF metadata IP (169.254.169.254) is rejected on QUIC port_tunnel just like WS.
        let ssrf = pool
            .open_tunnel_stream(
                &target,
                FedTunnelReqMeta {
                    auth_token: tok.into(),
                    mode: "port_tunnel".into(),
                    session_id: Some(sess.id.clone()),
                    port: Some(echo_port),
                    host: Some("169.254.169.254".into()),
                    priority: Priority::P2Metadata as u8,
                },
            )
            .await;
        assert!(ssrf.is_err());

        // 3. Valid QUIC port_tunnel streams raw TCP payload bidirectionally with zero WS overhead.
        let mut tun = pool
            .open_tunnel_stream(
                &target,
                FedTunnelReqMeta {
                    auth_token: tok.into(),
                    mode: "port_tunnel".into(),
                    session_id: Some(sess.id.clone()),
                    port: Some(echo_port),
                    host: None,
                    priority: Priority::P2Metadata as u8,
                },
            )
            .await
            .unwrap();
        let payload = vec![0xABu8; 128 * 1024];
        tun.write_all(&payload).await.unwrap();
        let mut echoed = vec![0u8; payload.len()];
        tun.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, payload);
        drop(tun);

        // 4. `local_http_raw` carries a live RFC-6455 WebSocket upgrade over QUIC MuxTunnel!
        let ws_quic = pool
            .open_tunnel_stream(
                &target,
                FedTunnelReqMeta {
                    auth_token: tok.into(),
                    mode: "local_http_raw".into(),
                    session_id: None,
                    port: None,
                    host: None,
                    priority: Priority::P1ActiveStream as u8,
                },
            )
            .await
            .unwrap();
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut req = format!("ws://127.0.0.1/api/session-summaries/events?token={tok}")
            .into_client_request()
            .unwrap();
        req.headers_mut().insert("X-AgentsDock-Token", tok.parse().unwrap());
        let (mut ws, resp) = tokio_tungstenite::client_async(req, ws_quic).await.unwrap();
        assert_eq!(resp.status().as_u16(), 101);
        // Trigger a live summary mutation on the Hub and verify it streams over QUIC WS immediately.
        let live_sess = hub
            .store
            .create_session(None, "Live QUIC WS Event".into(), agentsdock_proto::Backend::Claude, None, None, None, None)
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        match first {
            TungMsg::Text(txt) => assert!(txt.contains(&live_sess.id), "unexpected frame: {txt}"),
            other => panic!("expected text frame, got {other:?}"),
        }
        let _ = ws.close(None).await;

        pool.close_all();
        echo_task.abort();
        hub.shutdown();
    }
}
