//! Loopback HTTP/SSE/WS desktop host + C-ABI entrypoints powering the macOS native
//! `WKWebView` shell (`AgentsDockWebView.app`), eliminating Chromium & Node.js.

pub mod browser_proxy;
pub mod ipc;
pub mod state;
pub mod team_hub;
pub mod updater;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method as AxumMethod, StatusCode, Uri};
use axum::response::sse::{Event as SseEvent, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use rand::RngCore;
use serde::Deserialize;
use serde_json::{json, Value};
use state::{pct_encode, DesktopHostState};
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::net::SocketAddr;
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::net::TcpListener;

#[derive(Debug, Deserialize)]
struct IpcCallRequest {
    channel: String,
    #[serde(default)]
    args: Vec<Value>,
}

#[derive(Debug, Deserialize)]
struct BridgeQuery {
    bridge_token: Option<String>,
    theme: Option<String>,
    target: Option<String>,
}

pub struct RunningDesktopHost {
    pub port: u16,
    pub bridge_token: String,
    pub state: Arc<DesktopHostState>,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    _runtime: Option<tokio::runtime::Runtime>,
}

impl RunningDesktopHost {
    pub fn stop(mut self) {
        self.state.shutdown();
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(rt) = self._runtime.take() {
            rt.shutdown_timeout(Duration::from_millis(250));
        }
    }
}

pub fn build_router(state: Arc<DesktopHostState>) -> Router {
    Router::new()
        .route(
            "/__bridge/ipc",
            post(handle_ipc).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/__bridge/events", get(handle_sse_events))
        .route(
            "/__bridge/media/*rest",
            get(handle_media_proxy).head(handle_media_proxy),
        )
        .route("/__bridge/canvas/:profile_id/:session_id/:name", get(handle_canvas_page))
        .route("/__bridge/browser-proxy/:surface_id", get(handle_browser_proxy_http))
        .route("/", get(serve_index))
        .route("/*path", get(serve_renderer_asset))
        .with_state(state)
}

pub async fn start_async(
    user_data_dir: PathBuf,
    renderer_dir: PathBuf,
    initial_hub_url: Option<String>,
    initial_token: Option<String>,
) -> anyhow::Result<(u16, String, Arc<DesktopHostState>, tokio::sync::oneshot::Sender<()>)> {
    let mut tok_bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut tok_bytes);
    let bridge_token = hex::encode(tok_bytes);

    let state = DesktopHostState::new(
        user_data_dir,
        renderer_dir,
        bridge_token.clone(),
        initial_hub_url,
        initial_token,
    )?;
    let router = build_router(Arc::clone(&state));
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
    let port = listener.local_addr()?.port();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();

    tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = rx.await;
            })
            .await;
    });

    Ok((port, bridge_token, state, tx))
}

fn verify_bridge_token(state: &DesktopHostState, headers: &HeaderMap, query_tok: Option<&str>) -> bool {
    let supplied = headers
        .get("x-agentsdock-bridge-token")
        .and_then(|v| v.to_str().ok())
        .or(query_tok)
        .unwrap_or("");
    constant_time_eq(supplied.as_bytes(), state.bridge_token.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn handle_ipc(
    State(state): State<Arc<DesktopHostState>>,
    headers: HeaderMap,
    Json(req): Json<IpcCallRequest>,
) -> Response {
    if !verify_bridge_token(&state, &headers, None) {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "ok": false, "error": "Unauthorized bridge call" }))).into_response();
    }
    if matches!(
        req.channel.as_str(),
        "files:download-to-path" | "workspace:download-to-path" | "files:download-linked"
    ) {
        // load-bearing: WKWebView fetch() aborts after ~60s with zero response bytes; emit
        // valid JSON leading whitespace keepalive bytes every 20s during long downloads.
        let (tx, rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(8);
        let state_c = Arc::clone(&state);
        let channel = req.channel;
        let args = req.args;
        tokio::spawn(async move {
            let fut = ipc::dispatch_ipc(&state_c, &channel, &args);
            tokio::pin!(fut);
            let mut ticker = tokio::time::interval(Duration::from_secs(20));
            ticker.tick().await;
            let result = loop {
                tokio::select! {
                    res = &mut fut => break res,
                    _ = ticker.tick() => {
                        if tx.send(bytes::Bytes::from_static(b" ")).await.is_err() {
                            return;
                        }
                    }
                }
            };
            let payload = match result {
                Ok(val) => json!({ "ok": true, "result": val }),
                Err(err) => json!({ "ok": false, "error": err.to_string() }),
            };
            if let Ok(raw) = serde_json::to_vec(&payload) {
                let _ = tx.send(bytes::Bytes::from(raw)).await;
            }
        });
        let stream = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|chunk| (Ok::<bytes::Bytes, std::convert::Infallible>(chunk), rx))
        });
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .body(Body::from_stream(stream))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    match ipc::dispatch_ipc(&state, &req.channel, &req.args).await {
        Ok(result) => (StatusCode::OK, Json(json!({ "ok": true, "result": result }))).into_response(),
        Err(err) => (
            StatusCode::OK,
            Json(json!({ "ok": false, "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_sse_events(
    State(state): State<Arc<DesktopHostState>>,
    headers: HeaderMap,
    Query(q): Query<BridgeQuery>,
) -> Response {
    if !verify_bridge_token(&state, &headers, q.bridge_token.as_deref()) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    let rx = state.event_tx.subscribe();
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(env) => {
                    if let Ok(data) = serde_json::to_string(&env) {
                        return Some((
                            Ok::<SseEvent, std::convert::Infallible>(SseEvent::default().data(data)),
                            rx,
                        ));
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    // load-bearing: no periodic SSE keep_alive on 127.0.0.1 loopback — NAT/proxy timeouts do not
    // exist on loopback, and a 15s keepalive wakes Rust + WebKit Networking + WebContent forever,
    // blocking macOS App Nap.
    Sse::new(stream).into_response()
}

/// Proxies `agentsdock-media://{file|workspace|absolute|team}/...` with raw-URI single percent
/// decoding, HEAD support, and full HTTP 206 Range support.
async fn handle_media_proxy(
    State(state): State<Arc<DesktopHostState>>,
    method: AxumMethod,
    uri: Uri,
    headers: HeaderMap,
    Query(q): Query<BridgeQuery>,
) -> Response {
    if !verify_bridge_token(&state, &headers, q.bridge_token.as_deref()) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    let Some(raw_rest) = uri.path().strip_prefix("/__bridge/media/") else {
        return (StatusCode::NOT_FOUND, "Invalid media path").into_response();
    };
    let raw_segs: Vec<&str> = raw_rest.split('/').collect();
    let Some(&raw_kind) = raw_segs.first() else {
        return (StatusCode::NOT_FOUND, "Invalid media path").into_response();
    };
    let kind = pct_decode(raw_kind);
    let is_head = method == AxumMethod::HEAD;
    if kind == "team" {
        let (profile_id, team_id, att_id) = if raw_segs.len() == 3 {
            (None, pct_decode(raw_segs[1]), pct_decode(raw_segs[2]))
        } else if raw_segs.len() >= 7 {
            // Electron format: team/<profileId>/<profileGen>/<hubGen>/<authCacheEpoch>/<teamId>/<attachmentId>
            (
                Some(pct_decode(raw_segs[1])),
                pct_decode(raw_segs[5]),
                pct_decode(raw_segs[6]),
            )
        } else {
            return (StatusCode::NOT_FOUND, "Invalid team media path").into_response();
        };
        let Some((path, sidecar_ct)) = state
            .team_hub
            .resolve_cached_attachment(profile_id.as_deref(), &team_id, &att_id)
        else {
            return (StatusCode::NOT_FOUND, "Team attachment not cached").into_response();
        };
        let Ok(bytes) = std::fs::read(&path) else {
            return (StatusCode::NOT_FOUND, "Team attachment not cached").into_response();
        };
        let content_type = sidecar_ct
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| sniff_media_content_type(&path, &bytes).to_string());
        let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
        return serve_bytes_with_range(&bytes, &content_type, range, is_head);
    }
    if raw_segs.len() < 5 {
        return (StatusCode::NOT_FOUND, "Invalid media path").into_response();
    }
    let profile_id = pct_decode(raw_segs[1]);
    let session_id = pct_decode(raw_segs[3]);
    let item = raw_segs[4..]
        .iter()
        .map(|seg| pct_decode(seg))
        .collect::<Vec<_>>()
        .join("/");
    let hub_path = match kind.as_str() {
        "file" => format!("/api/sessions/{}/files/{}", pct_encode(&session_id), pct_encode(&item)),
        "workspace" => format!("/api/sessions/{}/workspace/preview?path={}", pct_encode(&session_id), pct_encode(&item)),
        "absolute" => format!("/api/sessions/{}/workspace/absolute-preview?path={}", pct_encode(&session_id), pct_encode(&item)),
        _ => return (StatusCode::NOT_FOUND, "Unknown media kind").into_response(),
    };
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let response = if kind == "file" && !is_head {
        state.session_file_media(&profile_id, raw_segs[2], &hub_path, range).await
    } else {
        state.hub_raw_media_request(&profile_id, method, &hub_path, range).await
    };
    match response {
        Ok((status, out_headers, bytes)) => {
            let mut builder = Response::builder().status(status);
            if let Some(hm) = builder.headers_mut() {
                *hm = out_headers;
            }
            let body = if is_head { Body::empty() } else { Body::from(bytes) };
            builder.body(body).unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(_) => (StatusCode::BAD_GATEWAY, "Media unavailable").into_response(),
    }
}

fn sniff_media_content_type(path: &Path, bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png";
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return "image/jpeg";
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "image/gif";
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp";
    }
    if bytes.starts_with(b"%PDF-") {
        return "application/pdf";
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        return "video/mp4";
    }
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return "video/webm";
    }
    guess_mime(path)
}

fn parse_byte_range(header: &str, total: usize) -> Option<Result<(usize, usize), ()>> {
    let trimmed = header.trim();
    let spec = trimmed.strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    if total == 0 {
        return Some(Err(()));
    }
    if start_s.is_empty() {
        let suffix: usize = end_s.trim().parse().ok()?;
        if suffix == 0 {
            return Some(Err(()));
        }
        let start = total.saturating_sub(suffix);
        return Some(Ok((start, total - 1)));
    }
    let start: usize = start_s.trim().parse().ok()?;
    if start >= total {
        return Some(Err(()));
    }
    let end = if end_s.trim().is_empty() {
        total - 1
    } else {
        let parsed_end: usize = end_s.trim().parse().ok()?;
        if parsed_end < start {
            return Some(Err(()));
        }
        parsed_end.min(total - 1)
    };
    Some(Ok((start, end)))
}

fn serve_bytes_with_range(bytes: &[u8], content_type: &str, range: Option<&str>, is_head: bool) -> Response {
    let total = bytes.len();
    let ct_val = HeaderValue::from_str(content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    if let Some(range_hdr) = range {
        match parse_byte_range(range_hdr, total) {
            Some(Ok((start, end))) => {
                let slice = &bytes[start..=end];
                let mut builder = Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_TYPE, ct_val)
                    .header(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"))
                    .header(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
                if let Ok(cr) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total}")) {
                    builder = builder.header(header::CONTENT_RANGE, cr);
                }
                if let Ok(cl) = HeaderValue::from_str(&slice.len().to_string()) {
                    builder = builder.header(header::CONTENT_LENGTH, cl);
                }
                let body = if is_head { Body::empty() } else { Body::from(slice.to_vec()) };
                return builder
                    .body(body)
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
            Some(Err(())) => {
                let mut builder = Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                if let Ok(cr) = HeaderValue::from_str(&format!("bytes */{total}")) {
                    builder = builder.header(header::CONTENT_RANGE, cr);
                }
                return builder
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response());
            }
            None => {}
        }
    }
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, ct_val)
        .header(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"))
        .header(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if let Ok(cl) = HeaderValue::from_str(&total.to_string()) {
        builder = builder.header(header::CONTENT_LENGTH, cl);
    }
    let body = if is_head { Body::empty() } else { Body::from(bytes.to_vec()) };
    builder
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn handle_canvas_page(
    State(state): State<Arc<DesktopHostState>>,
    headers: HeaderMap,
    Query(q): Query<BridgeQuery>,
    AxumPath((profile_id, session_id, name)): AxumPath<(String, String, String)>,
) -> Response {
    if !verify_bridge_token(&state, &headers, q.bridge_token.as_deref()) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    let theme = q.theme.as_deref().unwrap_or("dark");
    match state.build_canvas_html(&profile_id, &session_id, &name, theme).await {
        Ok(html) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8")),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            ],
            html,
        )
            .into_response(),
        Err(err) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"))],
            format!(
                "<!doctype html><html><body style='font:13px -apple-system,sans-serif;padding:24px;color:#d07277'><strong>Canvas unavailable</strong><pre>{}</pre></body></html>",
                err.to_string().replace('&', "&amp;").replace('<', "&lt;")
            ),
        )
            .into_response(),
    }
}

/// Authenticated loopback HTTP bridge for WebKit `<webview>` iframes loading remote
/// URLs through a prepared BrowserProxy surface's dedicated loopback origin listener.
async fn handle_browser_proxy_http(
    State(state): State<Arc<DesktopHostState>>,
    headers: HeaderMap,
    Query(q): Query<BridgeQuery>,
    AxumPath(surface_id): AxumPath<String>,
) -> Response {
    if !verify_bridge_token(&state, &headers, q.bridge_token.as_deref()) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    let Some(raw_target) = q.target.as_deref().filter(|s| !s.trim().is_empty()) else {
        return (StatusCode::BAD_REQUEST, "Missing target URL").into_response();
    };
    let parsed = match reqwest::Url::parse(raw_target) {
        Ok(u) if matches!(u.scheme(), "http" | "https") => u,
        _ => return (StatusCode::BAD_REQUEST, "Only http/https URLs are supported").into_response(),
    };
    let host = parsed.host_str().unwrap_or("");
    let port = parsed.port_or_known_default().unwrap_or(80);
    let local_port = match state
        .browser_proxy
        .resolve_origin_port(&surface_id, host, port)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            let msg = e.to_string();
            let status = if msg.contains("not prepared") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::FORBIDDEN
            };
            return (status, msg).into_response();
        }
    };
    let path_q = match parsed.query() {
        Some(qs) => format!("{}?{qs}", parsed.path()),
        None => parsed.path().to_string(),
    };
    let scheme = parsed.scheme();
    let local_url = format!("{scheme}://127.0.0.1:{local_port}{path_q}");
    match state
        .http
        .get(&local_url)
        .header(header::HOST, format!("{host}:{port}"))
        .send()
        .await
    {
        Ok(upstream) => {
            let status = StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let mut resp_headers = HeaderMap::new();
            if let Some(ct) = upstream.headers().get(header::CONTENT_TYPE) {
                resp_headers.insert(header::CONTENT_TYPE, ct.clone());
            }
            // load-bearing: state.http never follows redirects; pass upstream 3xx + Location
            // straight through to the browser surface rather than redirecting server-side.
            if status.is_redirection() {
                if let Some(loc) = upstream.headers().get(header::LOCATION) {
                    resp_headers.insert(header::LOCATION, loc.clone());
                }
            }
            (status, resp_headers, Body::from_stream(upstream.bytes_stream())).into_response()
        }
        Err(_) => (StatusCode::BAD_GATEWAY, "Failed to proxy through remote browser tunnel").into_response(),
    }
}

async fn serve_index(State(state): State<Arc<DesktopHostState>>) -> Response {
    serve_static_file(&state.renderer_dir, "index.html")
}

async fn serve_renderer_asset(
    State(state): State<Arc<DesktopHostState>>,
    AxumPath(path): AxumPath<String>,
) -> Response {
    let trimmed = path.trim_start_matches('/');
    if trimmed.is_empty() {
        return serve_static_file(&state.renderer_dir, "index.html");
    }
    serve_static_file(&state.renderer_dir, trimmed)
}

fn serve_static_file(root: &Path, rel: &str) -> Response {
    let mut clean = PathBuf::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            _ => return (StatusCode::FORBIDDEN, "Invalid path").into_response(),
        }
    }
    let full = root.join(&clean);
    let Ok(mut bytes) = std::fs::read(&full) else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };
    if clean == Path::new("index.html") {
        if let Ok(html) = String::from_utf8(bytes.clone()) {
            // load-bearing: allow `<webview>` iframe polyfill to load per-surface loopback tunnel
            // origins (`http://127.0.0.1:<port>`) and https URLs under the WebKit shell CSP.
            if html.contains("frame-src 'self'") && !html.contains("http://127.0.0.1:*") {
                bytes = html
                    .replacen("frame-src 'self'", "frame-src 'self' http://127.0.0.1:* https:", 1)
                    .into_bytes();
            }
        }
    }
    let mime = guess_mime(&full);
    let cache = if rel.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-store"
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(mime)),
            (header::CACHE_CONTROL, HeaderValue::from_static(cache)),
        ],
        bytes,
    )
        .into_response()
}

fn guess_mime(path: &Path) -> &'static str {
    match path.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" | "cjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

fn pct_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ── C-ABI Host Registry for Swift `AgentsDockWebView` ───────────────────────────────────────

static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);
static HOSTS: OnceLock<Mutex<HashMap<u64, RunningDesktopHost>>> = OnceLock::new();

fn hosts() -> &'static Mutex<HashMap<u64, RunningDesktopHost>> {
    HOSTS.get_or_init(|| Mutex::new(HashMap::new()))
}

unsafe fn cstr_opt(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    CStr::from_ptr(ptr).to_str().ok().map(|s| s.to_string()).filter(|s| !s.is_empty())
}

fn to_c_json(v: Value) -> *mut c_char {
    let s = serde_json::to_string(&v).unwrap_or_else(|_| r#"{"ok":false,"error":"json error"}"#.to_string());
    CString::new(s).unwrap_or_else(|_| CString::new("{}").unwrap()).into_raw()
}

#[no_mangle]
pub unsafe extern "C" fn agentsdock_desktop_host_start(
    user_data_dir: *const c_char,
    renderer_dir: *const c_char,
    initial_hub_url: *const c_char,
    initial_token: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| -> anyhow::Result<Value> {
        let data_dir = cstr_opt(user_data_dir)
            .map(PathBuf::from)
            .ok_or_else(|| anyhow::anyhow!("user_data_dir is required"))?;
        let ren_dir = cstr_opt(renderer_dir)
            .map(PathBuf::from)
            .ok_or_else(|| anyhow::anyhow!("renderer_dir is required"))?;
        let hub_url = cstr_opt(initial_hub_url);
        let token = cstr_opt(initial_token);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let (port, bridge_token, state, tx) = rt.block_on(start_async(data_dir, ren_dir, hub_url, token))?;
        let handle = NEXT_HANDLE.fetch_add(1, Ordering::SeqCst);
        hosts().lock().insert(
            handle,
            RunningDesktopHost {
                port,
                bridge_token: bridge_token.clone(),
                state,
                shutdown_tx: Some(tx),
                _runtime: Some(rt),
            },
        );
        Ok(json!({
            "ok": true,
            "handle": handle,
            "port": port,
            "bridge_token": bridge_token,
        }))
    })) {
        Ok(Ok(val)) => to_c_json(val),
        Ok(Err(err)) => to_c_json(json!({ "ok": false, "error": err.to_string() })),
        Err(_) => to_c_json(json!({ "ok": false, "error": "panic inside agentsdock_desktop_host_start" })),
    }
}

#[no_mangle]
pub unsafe extern "C" fn agentsdock_desktop_host_stop(handle: u64) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(running) = hosts().lock().remove(&handle) {
            running.stop();
        }
    }));
}

#[no_mangle]
pub unsafe extern "C" fn agentsdock_desktop_host_set_suspended(handle: u64, suspended: i32) -> i32 {
    match catch_unwind(AssertUnwindSafe(|| -> i32 {
        let guard = hosts().lock();
        if let Some(running) = guard.get(&handle) {
            running.state.set_power_suspended(suspended != 0);
            1
        } else {
            0
        }
    })) {
        Ok(v) => v,
        Err(_) => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn agentsdock_desktop_host_push_event(
    handle: u64,
    event_name: *const c_char,
    payload_json: *const c_char,
) -> i32 {
    match catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(name) = cstr_opt(event_name) else { return 0 };
        let payload = cstr_opt(payload_json)
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or(Value::Null);
        let guard = hosts().lock();
        if let Some(running) = guard.get(&handle) {
            running.state.emit(name, payload);
            1
        } else {
            0
        }
    })) {
        Ok(v) => v,
        Err(_) => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn agentsdock_desktop_host_admit_upload_path(
    handle: u64,
    path: *const c_char,
) -> i32 {
    match catch_unwind(AssertUnwindSafe(|| -> i32 {
        let Some(p) = cstr_opt(path) else { return 0 };
        let guard = hosts().lock();
        if let Some(running) = guard.get(&handle) {
            running.state.admit_upload_path(PathBuf::from(p));
            1
        } else {
            0
        }
    })) {
        Ok(v) => v,
        Err(_) => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn agentsdock_desktop_host_store_ephemeral_secret(
    handle: u64,
    purpose: *const c_char,
    secret: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| -> *mut c_char {
        let Some(purp) = cstr_opt(purpose) else {
            return std::ptr::null_mut();
        };
        if secret.is_null() {
            return std::ptr::null_mut();
        }
        let Ok(sec) = CStr::from_ptr(secret).to_str() else {
            return std::ptr::null_mut();
        };
        let guard = hosts().lock();
        if let Some(running) = guard.get(&handle) {
            let tok = running.state.store_ephemeral_secret(&purp, sec);
            CString::new(tok)
                .map(CString::into_raw)
                .unwrap_or(std::ptr::null_mut())
        } else {
            std::ptr::null_mut()
        }
    })) {
        Ok(ptr) => ptr,
        Err(_) => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn agentsdock_desktop_host_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _ = CString::from_raw(ptr);
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentsdock_server_rs::RunningServer;

    #[tokio::test]
    async fn desktop_host_e2e_bootstrap_quic_git_ipc_and_bridge_auth() {
        let srv_dir = tempfile::tempdir().unwrap();
        let server = RunningServer::start(agentsdock_server_rs::ServerOptions {
            bind_http: "127.0.0.1:0".parse().unwrap(),
            bind_quic: "127.0.0.1:0".parse().unwrap(),
            state_dir: srv_dir.path().to_path_buf(),
            auth_token: "test-secret-token".to_string(),
            server_name: "Test Hub".to_string(),
        })
        .await
        .unwrap();

        let data_dir = tempfile::tempdir().unwrap();
        let ren_dir = tempfile::tempdir().unwrap();
        std::fs::write(ren_dir.path().join("index.html"), "<!doctype html><html><body>OK</body></html>").unwrap();

        let (port, bridge_token, state, tx) = start_async(
            data_dir.path().to_path_buf(),
            ren_dir.path().to_path_buf(),
            Some(format!("http://{}", server.http_addr)),
            Some("test-secret-token".to_string()),
        )
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let base = format!("http://127.0.0.1:{port}");

        // 1. Static renderer serves index.html
        let idx = client.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(idx.status(), 200);
        assert!(idx.text().await.unwrap().contains("OK"));

        // 2. IPC rejects missing bridge token (fail-closed)
        let unauth = client
            .post(format!("{base}/__bridge/ipc"))
            .json(&json!({ "channel": "app:bootstrap", "args": [] }))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), 401);

        // 3. Authenticated app:bootstrap connects over live Hub HTTP + ADK2 QUIC
        let boot: Value = client
            .post(format!("{base}/__bridge/ipc"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .json(&json!({ "channel": "app:bootstrap", "args": [] }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(boot["ok"], true, "bootstrap failed: {boot}");
        assert_eq!(boot["result"]["profiles"].as_array().unwrap().len(), 1);
        assert_eq!(boot["result"]["health"]["ok"], true);

        // 4. Create a session through IPC and verify sessions:list & timeline:open
        let created: Value = client
            .post(format!("{base}/__bridge/ipc"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .json(&json!({
                "channel": "sessions:create",
                "args": [{ "title": "WKWebView Smoke", "backend": "codex", "cwd": srv_dir.path().to_string_lossy() }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(created["ok"], true, "create failed: {created}");
        let sid = created["result"]["id"].as_str().unwrap().to_string();

        let timeline: Value = client
            .post(format!("{base}/__bridge/ipc"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .json(&json!({ "channel": "timeline:open", "args": [sid] }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(timeline["ok"], true, "timeline failed: {timeline}");
        assert!(timeline["result"]["queuedTurns"].is_array(), "missing SessionSnapshot.queuedTurns: {timeline}");
        assert_eq!(timeline["result"]["filesTotal"], 0);
        assert_eq!(timeline["result"]["hasMoreEvents"], false);
        assert_eq!(timeline["result"]["historyVerified"], true);
        assert!(timeline["result"]["queuedAsOfSeq"].is_u64());
        assert!(timeline["result"]["cachedAt"].is_i64());

        // 4b. Verify sessions:rewind IPC over real HTTP boundary (including stale_latest_seq auto-retry)
        //     and live `history_rewound` WS fanout from `timeline:open`.
        let mut ev_rx = state.event_tx.subscribe();
        let _r1 = server.store.append_event(
            &sid,
            agentsdock_proto::Event {
                event_type: "turn_started".into(),
                run_id: Some("run-1".into()),
                prompt: Some("keep me".into()),
                ..Default::default()
            },
            4096,
        ).unwrap();
        let _r2 = server.store.append_event(
            &sid,
            agentsdock_proto::Event {
                event_type: "turn_finished".into(),
                run_id: Some("run-1".into()),
                result_text: Some("ok 1".into()),
                ..Default::default()
            },
            4096,
        ).unwrap();
        let r3 = server.store.append_event(
            &sid,
            agentsdock_proto::Event {
                event_type: "turn_started".into(),
                run_id: Some("run-2".into()),
                prompt: Some("revert me".into()),
                ..Default::default()
            },
            4096,
        ).unwrap();
        let r4 = server.store.append_event(
            &sid,
            agentsdock_proto::Event {
                event_type: "turn_finished".into(),
                run_id: Some("run-2".into()),
                result_text: Some("bad reply".into()),
                ..Default::default()
            },
            4096,
        ).unwrap();

        // Give timeline:open's session WS subscription a moment to connect before rewinding.
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;

        // Pass stale expected_latest_seq=1 to exercise automatic 409 stale_latest_seq retry + confirmed=true.
        let rewound: Value = client
            .post(format!("{base}/__bridge/ipc"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .json(&json!({ "channel": "sessions:rewind", "args": [sid, "run-2", 1, r3.seq] }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rewound["ok"], true, "rewind IPC failed: {rewound}");
        assert_eq!(rewound["result"]["from_seq"], r3.seq);
        assert_eq!(rewound["result"]["through_seq"], r4.seq);
        assert_eq!(rewound["result"]["removed_events"], 2);

        // Confirm `timeline:open`'s WS subscription forwarded the live `history_rewound` tombstone!
        let mut saw_rewound_ws = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(250), ev_rx.recv()).await {
                Ok(Ok(env))
                    if env.name == "server:event"
                        && env.payload.pointer("/event/type").and_then(|v| v.as_str()) == Some("history_rewound") =>
                {
                    saw_rewound_ws = true;
                    break;
                }
                Ok(Ok(_)) => continue,
                _ => break,
            }
        }
        assert!(saw_rewound_ws, "timeline:open must subscribe session WS and emit live history_rewound");

        let after_rewind: Value = client
            .post(format!("{base}/__bridge/ipc"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .json(&json!({ "channel": "timeline:open", "args": [sid] }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let kept_prompts: Vec<&str> = after_rewind["result"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e.get("prompt").and_then(|p| p.as_str()))
            .collect();
        assert_eq!(kept_prompts, vec!["keep me"], "reverted prompt must be gone, not appended");

        // 4c. Verify `turns:send` normalizes camelCase `fileIds` + `clientRequestId` (dedup).
        // Mark session busy so admission enqueues deterministically without spawning a live CLI.
        let (busy_tx, _busy_rx) = tokio::sync::oneshot::channel();
        server.store.register_active_run(&sid, "run-busy-test", busy_tx);
        let send1: Value = client
            .post(format!("{base}/__bridge/ipc"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .json(&json!({
                "channel": "turns:send",
                "args": [{
                    "sessionId": sid,
                    "prompt": "edited prompt",
                    "fileIds": ["file_1"],
                    "clientRequestId": "req_camel_dedup_1"
                }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(send1["ok"], true, "turns:send failed: {send1}");
        assert_eq!(send1["result"]["event"]["file_ids"], json!(["file_1"]));
        let send2: Value = client
            .post(format!("{base}/__bridge/ipc"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .json(&json!({
                "channel": "turns:send",
                "args": [{
                    "sessionId": sid,
                    "prompt": "edited prompt",
                    "fileIds": ["file_1"],
                    "clientRequestId": "req_camel_dedup_1"
                }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(send2["ok"], true);
        assert_eq!(send2["result"]["event"]["id"], send1["result"]["event"]["id"], "clientRequestId must deduplicate");
        server.store.stop_active_run(&sid);

        // 4d. Verify `sessions:restore-checkpoint` sends `confirmed: true`, restores files,
        //     and emits `workspace_checkpoint_restored`.
        let cp_repo = tempfile::tempdir().unwrap();
        let git_ok = |args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(cp_repo.path()).args(args).output().unwrap();
            assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
        };
        git_ok(&["init", "-b", "main"]);
        git_ok(&["config", "user.name", "Test"]);
        git_ok(&["config", "user.email", "test@example.com"]);
        std::fs::write(cp_repo.path().join("note.txt"), "before\n").unwrap();
        git_ok(&["add", "."]);
        git_ok(&["commit", "-m", "init"]);
        let cp_sess: Value = client
            .post(format!("{base}/__bridge/ipc"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .json(&json!({
                "channel": "sessions:create",
                "args": [{ "title": "CP Test", "backend": "claude", "cwd": cp_repo.path().to_string_lossy() }]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let cp_sid = cp_sess["result"]["id"].as_str().unwrap().to_string();
        let snap = agentsdock_server_rs::workspace_git_api::capture_turn_git_baseline(&server.store, &cp_sid, "run-cp-1", cp_repo.path()).unwrap();
        std::fs::write(cp_repo.path().join("note.txt"), "mutated\n").unwrap();
        let _ = agentsdock_server_rs::workspace_git_api::record_turn_code_diff(
            &server.store,
            &cp_sid,
            "run-cp-1",
            agentsdock_proto::Backend::Claude,
            cp_repo.path(),
            &snap,
            &[],
        )
        .unwrap();
        let git_st: Value = client
            .post(format!("{base}/__bridge/ipc"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .json(&json!({ "channel": "workspace-git:status", "args": [{}, cp_sid] }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let rev = git_st["result"]["revision"].as_str().unwrap().to_string();
        let cp_restored: Value = client
            .post(format!("{base}/__bridge/ipc"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .json(&json!({ "channel": "sessions:restore-checkpoint", "args": [cp_sid, "run-cp-1", rev] }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cp_restored["ok"], true, "restore-checkpoint IPC failed: {cp_restored}");
        assert_eq!(std::fs::read_to_string(cp_repo.path().join("note.txt")).unwrap(), "before\n");
        let cp_events = server.store.load_all_events_asc(&cp_sid).unwrap();
        assert!(
            cp_events.iter().any(|e| e.event_type == "workspace_checkpoint_restored" && e.run_id.as_deref() == Some("run-cp-1")),
            "expected workspace_checkpoint_restored event"
        );

        // 5. Preferences round-trip
        let _: Value = client
            .post(format!("{base}/__bridge/ipc"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .json(&json!({ "channel": "preferences:set", "args": ["theme", "dark"] }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let pref: Value = client
            .post(format!("{base}/__bridge/ipc"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .json(&json!({ "channel": "preferences:get", "args": ["theme", "light"] }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(pref["result"], "dark");

        state.shutdown();
        let _ = tx.send(());
        server.shutdown();
    }

    #[tokio::test]
    async fn updater_atom_semver_track_and_verified_download() {
        let feed = r#"
          <feed>
            <entry><link href="https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v2.0.1-beta.2"/></entry>
            <entry><link href="https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v2.0.1"/></entry>
            <entry><link href="https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v2.1.0-beta.1"/></entry>
            <entry><link href="https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v2.0.0"/></entry>
          </feed>
        "#;
        // Stable promotion outranks same-core beta, while newer-core beta wins on beta track.
        let beta_best = updater::newest_compatible_release_from_atom(feed).unwrap();
        assert_eq!(beta_best.version, "2.1.0-beta.1");
        assert_eq!(beta_best.track, "beta");

        let stable_best = updater::newest_stable_release_from_atom(feed).unwrap();
        assert_eq!(stable_best.version, "2.0.1");
        assert_eq!(stable_best.track, "stable");

        // Spin up local mock feed + package download server.
        use sha2::{Digest, Sha256};
        let pkg_bytes = b"mock-signed-pkg-payload-0123456789".to_vec();
        let pkg_sha = hex::encode(Sha256::digest(&pkg_bytes));
        let feed_owned = feed.to_string();
        let pkg_clone = pkg_bytes.clone();
        let mock_app = Router::new()
            .route("/releases.atom", get(move || {
                let f = feed_owned.clone();
                async move { f }
            }))
            .route("/app.pkg", get(move || {
                let p = pkg_clone.clone();
                async move { p }
            }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move { let _ = axum::serve(listener, mock_app).await; });

        let dir = tempfile::tempdir().unwrap();
        let up = updater::AppUpdater::new(dir.path().to_path_buf(), reqwest::Client::new());
        let st = up.set_track("stable").unwrap();
        assert_eq!(st["track"], "stable");
        let checked = up.check(Some(&format!("http://{addr}/releases.atom"))).await;
        assert_eq!(checked["state"], "available");
        assert_eq!(checked["availableVersion"], "2.0.1");

        // SHA-256 verification succeeds on matching hash and rejects corrupted hash.
        let bad = up.download_package(&format!("http://{addr}/app.pkg"), Some("deadbeef")).await;
        assert!(bad.is_err());
        let good = up.download_package(&format!("http://{addr}/app.pkg"), Some(&pkg_sha)).await.unwrap();
        assert!(good.exists());
        assert_eq!(up.status_json()["state"], "downloaded");

        let canceled = up.cancel();
        assert_eq!(canceled["state"], "idle");
        srv_handle.abort();
    }

    #[tokio::test]
    async fn browser_proxy_ssrf_guards_and_socks5_reject() {
        assert!(browser_proxy::is_non_canonical_numeric_host("2130706433"));
        assert!(browser_proxy::is_non_canonical_numeric_host("0177.0.0.1"));
        assert!(!browser_proxy::is_non_canonical_numeric_host("127.0.0.1"));
        assert!(browser_proxy::is_blocked_direct_dial_ip("169.254.169.254".parse().unwrap()));
        assert!(browser_proxy::is_blocked_direct_dial_ip("fd00:ec2::254".parse().unwrap()));
        assert!(browser_proxy::is_blocked_direct_dial_ip("0.0.0.0".parse().unwrap()));
        assert!(!browser_proxy::is_blocked_direct_dial_ip("1.1.1.1".parse().unwrap()));

        let mgr = browser_proxy::BrowserProxyManager::new();
        let prep = mgr
            .prepare_surface(
                "surf-test",
                browser_proxy::BrowserProxyTarget {
                    profile_id: "p1".to_string(),
                    hub_base_url: "http://127.0.0.1:1".to_string(),
                    access_token: "tok".to_string(),
                    surface_id: "surf-test".to_string(),
                    all_hosts: false,
                    quic_addr: None,
                    cert_fingerprint_sha256: None,
                },
            )
            .await
            .unwrap();
        assert!(prep.proxy_url.starts_with("socks5://127.0.0.1:"));

        // Verify SOCKS5 rejects unspecified 0.0.0.0:80 with NOT_ALLOWED (0x02).
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", prep.socks_port)).await.unwrap();
        s.write_all(&[5, 1, 0]).await.unwrap();
        let mut greeting = [0u8; 2];
        s.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 0]);
        s.write_all(&[5, 1, 0, 1, 0, 0, 0, 0, 0, 80]).await.unwrap();
        let mut reply = [0u8; 10];
        s.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply[1], 2); // NOT_ALLOWED
        mgr.dispose_all();
    }

    #[tokio::test]
    async fn desktop_host_e2e_team_hub_secure_peer_and_media_range() {
        let srv_dir = tempfile::tempdir().unwrap();
        let server = RunningServer::start(agentsdock_server_rs::ServerOptions {
            bind_http: "127.0.0.1:0".parse().unwrap(),
            bind_quic: "127.0.0.1:0".parse().unwrap(),
            state_dir: srv_dir.path().to_path_buf(),
            auth_token: "e2e-tok".to_string(),
            server_name: "E2E Hub".to_string(),
        })
        .await
        .unwrap();

        let data_dir = tempfile::tempdir().unwrap();
        let ren_dir = tempfile::tempdir().unwrap();
        std::fs::write(ren_dir.path().join("index.html"), "<html>OK</html>").unwrap();

        let (port, bridge_token, state, tx) = start_async(
            data_dir.path().to_path_buf(),
            ren_dir.path().to_path_buf(),
            Some(format!("http://{}", server.http_addr)),
            Some("e2e-tok".to_string()),
        )
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let base = format!("http://127.0.0.1:{port}");
        let call = |channel: &str, args: Value| {
            let client = client.clone();
            let base = base.clone();
            let tok = bridge_token.clone();
            let ch = channel.to_string();
            async move {
                client
                    .post(format!("{base}/__bridge/ipc"))
                    .header("X-AgentsDock-Bridge-Token", tok)
                    .json(&json!({ "channel": ch, "args": args }))
                    .send()
                    .await
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap()
            }
        };

        // 1. Bootstrap + create session in temp workspace containing a previewable media file
        let ws_dir = tempfile::tempdir().unwrap();
        let media_bytes: Vec<u8> = (0u8..64u8).collect();
        std::fs::write(ws_dir.path().join("clip.pdf"), &media_bytes).unwrap();
        assert_eq!(call("app:bootstrap", json!([])).await["ok"], true);
        let sess = call(
            "sessions:create",
            json!([{ "title": "Media+Team", "backend": "codex", "cwd": ws_dir.path().to_string_lossy() }]),
        )
        .await;
        assert_eq!(sess["ok"], true, "sess={sess}");
        let sid = sess["result"]["id"].as_str().unwrap().to_string();

        // 2. HTTP 206 Range seek through /__bridge/media/workspace/...
        let range1 = client
            .get(format!("{base}/__bridge/media/workspace/local-hub/1/{sid}/clip.pdf"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .header("Range", "bytes=0-15")
            .send()
            .await
            .unwrap();
        assert_eq!(range1.status(), 206);
        assert_eq!(range1.headers().get("accept-ranges").and_then(|v| v.to_str().ok()), Some("bytes"));
        assert_eq!(range1.bytes().await.unwrap().as_ref(), &media_bytes[0..16]);

        let range2 = client
            .get(format!("{base}/__bridge/media/workspace/local-hub/1/{sid}/clip.pdf"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .header("Range", "bytes=16-31")
            .send()
            .await
            .unwrap();
        assert_eq!(range2.status(), 206);
        assert_eq!(range2.bytes().await.unwrap().as_ref(), &media_bytes[16..32]);

        // 3. BrowserProxy surface preparation returns real local SOCKS5 port
        let prep = call("surfaces:browser:prepare", json!(["surf-1", {}])).await;
        assert_eq!(prep["ok"], true, "prep={prep}");
        assert!(prep["result"]["proxyUrl"].as_str().unwrap().starts_with("socks5://127.0.0.1:"));

        // 4. Secure Peer status via IPC -> Hub Realm 1 admin API
        let sp = call("team-hub:secure-peer:status", json!([{}])).await;
        assert_eq!(sp["ok"], true, "sp={sp}");

        // 5. Team Hub host enable -> connect -> bootstrap -> workspace -> bulletin post/list!
        let cfg = call(
            "team-hub:server-role:configure",
            json!([{}, { "role": "host", "serverName": "E2E Host", "networkName": "E2E Team" }]),
        )
        .await;
        assert_eq!(cfg["ok"], true, "team-hub configure failed: {cfg}");
        let boot = call(
            "team-hub:bootstrap",
            json!([{ "email": "owner@e2e.local", "displayName": "Owner", "deviceLabel": "WKWebView-Test" }]),
        )
        .await;
        assert_eq!(boot["ok"], true, "team-hub bootstrap failed: {boot}");
        assert_eq!(boot["result"]["status"]["authenticated"], true);
        let teams = boot["result"]["teams"].as_array().unwrap();
        assert!(!teams.is_empty());
        let team_id = teams[0]["id"].as_str().unwrap().to_string();

        let post = call(
            "team-hub:network:bulletin:post",
            json!([{}, { "teamId": team_id, "body": "Hello from WKWebView Rust host!" }]),
        )
        .await;
        assert_eq!(post["ok"], true, "bulletin post failed: {post}");
        let blt = call(
            "team-hub:network:bulletin:list",
            json!([{}, { "teamId": team_id, "afterSequence": 0, "limit": 20 }]),
        )
        .await;
        assert_eq!(blt["ok"], true, "bulletin list failed: {blt}");

        state.shutdown();
        let _ = tx.send(());
        server.shutdown();
    }

    #[tokio::test]
    async fn browser_proxy_e2e_quic_and_ws_fallback_with_dedicated_origin_post_and_websocket() {
        use axum::extract::ws::{Message as AxMsg, WebSocketUpgrade};
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as TungMsg;

        // 1. Start an upstream local dev app behind the Hub supporting GET, POST, and WebSocket HMR.
        let app_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app_port = app_listener.local_addr().unwrap().port();
        let dev_app = Router::new()
            .route("/", get(|| async { "<html><script src=\"/assets/app.js\"></script></html>" }))
            .route("/assets/app.js", get(|| async { "console.log('root-relative-ok');" }))
            .route("/api/echo", post(|body: String| async move { format!("posted:{body}") }))
            .route("/hmr", get(|ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|mut s| async move {
                    if let Some(Ok(AxMsg::Text(t))) = s.recv().await {
                        let _ = s.send(AxMsg::Text(format!("hmr:{t}"))).await;
                    }
                })
            }));
        let app_task = tokio::spawn(async move {
            let _ = axum::serve(app_listener, dev_app).await;
        });

        // 2. Start a real Rust Hub (HTTP + ADK2/ADKF QUIC) and create a browser surface.
        let srv_dir = tempfile::tempdir().unwrap();
        let tok = "browser-e2e-token-0123456789abcdef";
        let server = RunningServer::start(agentsdock_server_rs::ServerOptions {
            bind_http: "127.0.0.1:0".parse().unwrap(),
            bind_quic: "127.0.0.1:0".parse().unwrap(),
            state_dir: srv_dir.path().to_path_buf(),
            auth_token: tok.to_string(),
            server_name: "Browser E2E Hub".to_string(),
        })
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let surf_resp: Value = client
            .post(format!("http://{}/api/surfaces", server.http_addr))
            .header("X-AgentsDock-Token", tok)
            .json(&json!({ "kind": "browser", "title": "Vite App", "url": format!("http://127.0.0.1:{app_port}/") }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let surf_id = surf_resp["surface"]["id"].as_str().unwrap().to_string();
        assert!(surf_id.starts_with("browser_"), "unexpected surface id: {surf_resp}");

        // 3. Test Mode A: Native QUIC OP_FED_TUNNEL_STREAM dedicated loopback origin (GET + root-relative asset + POST + WS HMR!)
        let mgr = browser_proxy::BrowserProxyManager::new();
        mgr.prepare_surface(
            &surf_id,
            browser_proxy::BrowserProxyTarget {
                profile_id: "p1".into(),
                hub_base_url: format!("http://{}", server.http_addr),
                access_token: tok.into(),
                surface_id: surf_id.clone(),
                all_hosts: false,
                quic_addr: Some(server.quic_addr.to_string()),
                cert_fingerprint_sha256: Some(server.quic_cert_fingerprint.clone()),
            },
        )
        .await
        .unwrap();

        let origin_port_quic = mgr.resolve_origin_port(&surf_id, "localhost", app_port).await.unwrap();
        let html = client.get(format!("http://127.0.0.1:{origin_port_quic}/")).send().await.unwrap().text().await.unwrap();
        assert!(html.contains("/assets/app.js"));
        let asset = client.get(format!("http://127.0.0.1:{origin_port_quic}/assets/app.js")).send().await.unwrap().text().await.unwrap();
        assert_eq!(asset, "console.log('root-relative-ok');");
        let posted = client.post(format!("http://127.0.0.1:{origin_port_quic}/api/echo")).body("hello-quic").send().await.unwrap().text().await.unwrap();
        assert_eq!(posted, "posted:hello-quic");

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{origin_port_quic}/hmr")).await.unwrap();
        ws.send(TungMsg::Text("reload".into())).await.unwrap();
        let ws_reply = ws.next().await.unwrap().unwrap();
        assert_eq!(ws_reply, TungMsg::Text("hmr:reload".into()));
        let _ = ws.close(None).await;

        // 4. Test Mode B: WS fallback (/api/sessions/:id/ports/:port/tunnel/ws + subprotocol token auth, NO QUIC)
        mgr.prepare_surface(
            &surf_id,
            browser_proxy::BrowserProxyTarget {
                profile_id: "p1".into(),
                hub_base_url: format!("http://{}", server.http_addr),
                access_token: tok.into(),
                surface_id: surf_id.clone(),
                all_hosts: false,
                quic_addr: None,
                cert_fingerprint_sha256: None,
            },
        )
        .await
        .unwrap();
        let origin_port_ws = mgr.resolve_origin_port(&surf_id, "127.0.0.1", app_port).await.unwrap();
        let posted_ws = client.post(format!("http://127.0.0.1:{origin_port_ws}/api/echo")).body("hello-ws").send().await.unwrap().text().await.unwrap();
        assert_eq!(posted_ws, "posted:hello-ws");

        // 5. SSRF guard blocks metadata IP on resolve_origin_port.
        assert!(mgr.resolve_origin_port(&surf_id, "169.254.169.254", 80).await.is_err());

        mgr.dispose_all();
        app_task.abort();
        server.shutdown();
    }

    #[tokio::test]
    async fn server_settings_ipc_contracts_return_bootstrap_string_pairing_url_and_delegated_hub_shape() {
        let dir = tempfile::tempdir().unwrap();
        let hub_dir = dir.path().join("hub");
        let user_dir = dir.path().join("user");
        let renderer_dir = dir.path().join("renderer");
        std::fs::create_dir_all(&renderer_dir).unwrap();
        std::fs::write(renderer_dir.join("index.html"), "<html></html>").unwrap();

        let tok = "tok_settings_ipc_contract";
        let server = RunningServer::start(agentsdock_server_rs::ServerOptions {
            bind_http: "127.0.0.1:0".parse().unwrap(),
            bind_quic: "127.0.0.1:0".parse().unwrap(),
            state_dir: hub_dir,
            auth_token: tok.into(),
            server_name: "Settings IPC Hub".into(),
        })
        .await
        .unwrap();
        let hub_url = format!("http://{}", server.http_addr);

        let state = DesktopHostState::new(
            user_dir,
            renderer_dir,
            "bridge-test-tok".into(),
            Some("http://127.0.0.1:1".into()),
            Some("stale-tok".into()),
        )
        .unwrap();
        let pid = state.active_profile_id();

        // 1. servers:update-and-switch MUST return full ProfileBootstrapPayload (with sessions & profiles arrays).
        let updated = ipc::dispatch_ipc(
            &state,
            "servers:update-and-switch",
            &[
                serde_json::json!(pid),
                serde_json::json!({
                    "name": "Local Hub",
                    "serverUrl": hub_url,
                    "accessToken": tok,
                }),
            ],
        )
        .await
        .unwrap();
        assert!(updated["profiles"].is_array(), "expected profiles array: {updated}");
        assert!(updated["sessions"].is_array(), "expected sessions array: {updated}");
        assert_eq!(updated["activeProfileId"], pid);
        assert_eq!(updated["settings"]["serverUrl"], hub_url);
        assert!(updated["profileGeneration"].as_u64().unwrap_or(0) >= 2);
        assert!(updated["health"].is_object(), "expected live health after editing URL+token");

        // 2. servers:switch MUST also return full ProfileBootstrapPayload.
        let switched = ipc::dispatch_ipc(&state, "servers:switch", &[serde_json::json!(pid)])
            .await
            .unwrap();
        assert!(switched["profiles"].is_array());
        assert!(switched["sessions"].is_array());

        // 3. hub:pairing-url MUST return a plain string (not an object `{url, token}`) to prevent React Error #31.
        let pairing = ipc::dispatch_ipc(&state, "hub:pairing-url", &[]).await.unwrap();
        assert_eq!(pairing.as_str(), Some(hub_url.as_str()), "pairing-url must be a plain string: {pairing}");

        // 4. remote-servers:delegated-hub:get MUST return null or {status, directRemoteIds, delegatedRemoteIds}.
        let delegated = ipc::dispatch_ipc(&state, "remote-servers:delegated-hub:get", &[])
            .await
            .unwrap();
        assert!(
            delegated.is_null()
                || (delegated["status"].is_object()
                    && delegated["directRemoteIds"].is_array()
                    && delegated["delegatedRemoteIds"].is_array()),
            "unexpected delegated-hub shape: {delegated}"
        );

        server.shutdown();
    }

    #[tokio::test]
    async fn contract_domain_a_servers_updates_hub_mirror_preferences_and_remotes() {
        use axum::extract::RawQuery;
        use axum::routing::{patch, put};
        use std::sync::atomic::{AtomicUsize, Ordering as AOrd};

        let captured = Arc::new(Mutex::new(Vec::<(String, String, Option<String>, Option<String>, Value)>::new()));
        let health_calls = Arc::new(AtomicUsize::new(0));
        let active_runs = Arc::new(AtomicUsize::new(0));
        let handover_404 = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let cap_c = Arc::clone(&captured);
        let hc_c = Arc::clone(&health_calls);
        let ar_c = Arc::clone(&active_runs);
        let h404_c = Arc::clone(&handover_404);

        let mock = Router::new()
            .route("/api/health", get(move |headers: HeaderMap| {
                let hc = Arc::clone(&hc_c);
                let ar = Arc::clone(&ar_c);
                async move {
                    let tok = headers
                        .get("x-agentsdock-token")
                        .or_else(|| headers.get("authorization"))
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if tok != "good-tok" && tok != "Bearer good-tok" {
                        return (StatusCode::UNAUTHORIZED, Json(json!({ "detail": "Unauthorized" }))).into_response();
                    }
                    let n = hc.fetch_add(1, AOrd::SeqCst);
                    let inst = if n >= 2 { "inst-2" } else { "inst-1" };
                    let runs: Vec<Value> = (0..ar.load(AOrd::SeqCst)).map(|i| json!(format!("s-{i}"))).collect();
                    (StatusCode::OK, Json(json!({
                        "ok": true,
                        "server_version": "2.4.0-beta.3",
                        "server_identity": "ident-a",
                        "server_instance_id": inst,
                        "active": runs,
                        "capabilities": {
                            "browser_tunnel_hosts_v1": { "available": true }
                        }
                    }))).into_response()
                }
            }))
            .route("/api/sessions", get(|| async { Json(json!({ "sessions": [] })) }))
            .route("/api/jobs", get(|| async { Json(json!({ "jobs": [] })) }))
            .route("/api/folders/order", get(|| async { Json(json!({ "order": [], "shared": false })) }))
            .route("/api/runtime/catalog", get(|| async { Json(json!({ "backends": {} })) }))
            .route("/api/admin/restart", post({
                let cap = Arc::clone(&cap_c);
                move |headers: HeaderMap, Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        let auth = headers.get("x-agentsdock-token").and_then(|v| v.to_str().ok()).map(String::from);
                        cap.lock().push(("POST".into(), "/api/admin/restart".into(), None, auth, body.clone()));
                        Json(json!({ "phase": "accepted", "request_id": body["request_id"], "forced": body["force"] }))
                    }
                }
            }))
            .route("/api/admin/update", get({
                let cap = Arc::clone(&cap_c);
                move |RawQuery(q): RawQuery, headers: HeaderMap| {
                    let cap = Arc::clone(&cap);
                    async move {
                        let auth = headers.get("x-agentsdock-token").and_then(|v| v.to_str().ok()).map(String::from);
                        cap.lock().push(("GET".into(), "/api/admin/update".into(), q, auth, Value::Null));
                        Json(json!({ "phase": "current", "update_available": true, "current_version": "2.4.0" }))
                    }
                }
            }))
            .route("/api/admin/update/check", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/api/admin/update/check".into(), None, None, body));
                        Json(json!({ "phase": "complete", "update_available": true, "current_version": "2.4.0", "installed_version": "2.4.0" }))
                    }
                }
            }))
            .route("/api/admin/update/start", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/api/admin/update/start".into(), None, None, body));
                        Json(json!({ "phase": "starting", "update_available": true }))
                    }
                }
            }))
            .route("/api/admin/runtimes/:backend/update", post({
                let cap = Arc::clone(&cap_c);
                move |AxumPath(b): AxumPath<String>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), format!("/api/admin/runtimes/{b}/update"), None, None, Value::Null));
                        Json(json!({ "ok": true, "backend": b }))
                    }
                }
            }))
            .route("/api/admin/remote-servers", get(|| async {
                Json(json!({
                    "servers": [{
                        "id": "rem-1",
                        "name": "GPU Box",
                        "ssh_host": "gpu@box",
                        "proxy_path": "/api/remote/rem-1",
                        "hidden": false,
                        "transport": "ssh"
                    }]
                }))
            }))
            .route("/api/admin/remote-servers/order", put({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("PUT".into(), "/api/admin/remote-servers/order".into(), None, None, body));
                        StatusCode::NO_CONTENT
                    }
                }
            }))
            .route("/api/admin/remote-servers/deploy", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/api/admin/remote-servers/deploy".into(), None, None, body));
                        Json(json!({ "job_id": "job-dep-1" }))
                    }
                }
            }))
            .route("/api/admin/remote-servers/deploy/:jid", get(|AxumPath(_jid): AxumPath<String>| async {
                Json(json!({
                    "done": true,
                    "log": [{ "phase": "install", "message": "done" }],
                    "server": { "id": "rem-1", "name": "GPU Box", "ssh_host": "gpu@box", "proxy_path": "/api/remote/rem-1" },
                    "cli_failures": ["cursor: skipped"]
                }))
            }))
            .route("/api/admin/remote-servers/:rid", patch({
                let cap = Arc::clone(&cap_c);
                move |AxumPath(rid): AxumPath<String>, Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("PATCH".into(), format!("/api/admin/remote-servers/{rid}"), None, None, body.clone()));
                        if body.get("ssh_host").is_some() {
                            Json(json!({ "job_id": "job-move-1" }))
                        } else {
                            Json(json!({ "server": { "id": rid } }))
                        }
                    }
                }
            }).delete({
                let cap = Arc::clone(&cap_c);
                move |AxumPath(rid): AxumPath<String>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("DELETE".into(), format!("/api/admin/remote-servers/{rid}"), None, None, Value::Null));
                        StatusCode::NO_CONTENT
                    }
                }
            }))
            .route("/api/admin/remote-servers/:rid/status", get(|| async {
                Json(json!({ "health": { "active": ["run-1"] }, "deploy_waits": true }))
            }))
            .route("/api/admin/remote-servers/:rid/redeploy", post({
                let cap = Arc::clone(&cap_c);
                move |AxumPath(rid): AxumPath<String>, Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), format!("/api/admin/remote-servers/{rid}/redeploy"), None, None, body));
                        Json(json!({ "job_id": "job-red-1" }))
                    }
                }
            }))
            .route("/api/admin/remote-servers/update-all", post(|| async {
                Json(json!({ "running": [{ "id": null, "running": 2 }] }))
            }))
            .route("/api/admin/remote-servers/delegated-hub", put({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("PUT".into(), "/api/admin/remote-servers/delegated-hub".into(), None, None, body));
                        Json(json!({ "delegated_hub": { "enabled": true, "remote_id": "rem-1" } }))
                    }
                }
            }).delete(|| async {
                Json(json!({ "delegated_hub": { "enabled": false } }))
            }))
            .route("/api/admin/remote-servers/delegated-hub/sync-auth", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/api/admin/remote-servers/delegated-hub/sync-auth".into(), None, None, body));
                        Json(json!({ "synced": true }))
                    }
                }
            }))
            .route("/api/preferences/handover-template", get(move || {
                let is_404 = h404_c.load(AOrd::SeqCst);
                async move {
                    if is_404 {
                        (StatusCode::NOT_FOUND, Json(json!({ "detail": "Not Found" }))).into_response()
                    } else {
                        (StatusCode::OK, Json(json!({ "template": "custom", "default_template": "def", "placeholders": ["{{chat}}"], "updated_at": "2026-01-01" }))).into_response()
                    }
                }
            }).put(|Json(body): Json<Value>| async move {
                Json(json!({ "template": body["template"], "default_template": "def", "placeholders": ["{{chat}}"], "updated_at": "2026-01-02" }))
            }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_task = tokio::spawn(async move { let _ = axum::serve(listener, mock).await; });
        let hub_url = format!("http://{addr}");

        let dir = tempfile::tempdir().unwrap();
        let ren_dir = dir.path().join("ren");
        std::fs::create_dir_all(&ren_dir).unwrap();
        std::fs::write(ren_dir.join("index.html"), "<html></html>").unwrap();

        let state = DesktopHostState::new(
            dir.path().join("user"),
            ren_dir,
            "btok".into(),
            Some(hub_url.clone()),
            Some("good-tok".into()),
        ).unwrap();
        let pid = state.active_profile_id();

        // 1. Bootstrap extracts server_version + browser_tunnel_hosts_v1 {available: true} + scoped collapsedFolders
        ipc::dispatch_ipc(&state, "preferences:set", &[json!("collapsedFolders"), json!(["Work"])]).await.unwrap();
        let boot = ipc::dispatch_ipc(&state, "app:bootstrap", &[]).await.unwrap();
        assert_eq!(boot["profiles"][0]["serverVersion"], "2.4.0-beta.3");
        assert_eq!(boot["collapsedFolders"], json!(["Work"]));
        assert!(state.server_supports_browser_tunnel_hosts(&pid));
        assert_eq!(
            ipc::dispatch_ipc(&state, "preferences:get-scoped", &[json!({ "profileId": pid }), json!("collapsedFolders"), json!([])]).await.unwrap(),
            json!(["Work"])
        );

        // 2. server-setup:diagnostics & server-setup:run shapes
        let diag = ipc::dispatch_ipc(&state, "server-setup:diagnostics", &[]).await.unwrap();
        assert_eq!(diag["state"], "idle");
        assert_eq!(diag["tail"], json!([]));
        assert!(diag["logPath"].is_string());

        let srun = ipc::dispatch_ipc(&state, "server-setup:run", &[]).await.unwrap();
        assert_eq!(srun["serverUrl"], hub_url);
        assert_eq!(srun["accessToken"], "");
        assert_eq!(srun["service"], "local");
        assert!(srun["tailscaleIP"].is_null());
        assert_eq!(srun["serverVersion"], "2.4.0-beta.3");

        // 3. hub:adopt-local-token probes before saving & never wipes with empty string
        let bad_adopt = ipc::dispatch_ipc(&state, "hub:adopt-local-token", &[json!("wrong-tok")]).await.unwrap();
        assert_eq!(bad_adopt, json!(false));
        assert_eq!(state.active_profile().unwrap().access_token, "good-tok");
        let ok_adopt = ipc::dispatch_ipc(&state, "hub:adopt-local-token", &[json!("good-tok")]).await.unwrap();
        assert_eq!(ok_adopt, json!(true));

        // 4. read_token_file parses AGENTSDOCK_AGENT_TOKEN
        let env_file = dir.path().join("env");
        std::fs::write(&env_file, "export AGENTSDOCK_AGENT_TOKEN=\"tok-from-agentsdock-env\"\n").unwrap();
        assert_eq!(state::read_token_file(&env_file).as_deref(), Some("tok-from-agentsdock-env"));

        // 5. hub:restart-local-server returns {restarted: false, running: 2} when active runs > 0 and !force
        active_runs.store(2, AOrd::SeqCst);
        let blocked = ipc::dispatch_ipc(&state, "hub:restart-local-server", &[json!(false)]).await.unwrap();
        assert_eq!(blocked, json!({ "restarted": false, "running": 2 }));
        active_runs.store(0, AOrd::SeqCst);

        // 6. servers:restart builds full ServerRestartRequest (with force confirmation object) and returns ProfileBootstrapPayload
        let restarted = ipc::dispatch_ipc(
            &state,
            "servers:restart",
            &[
                json!({ "profileId": pid }),
                json!("inst-1"),
                json!({
                    "force": true,
                    "forceConfirmed": true,
                    "expectedBlockerRevision": "rev-abc",
                    "expectedUpdateScheduleId": "sched-123"
                }),
            ],
        ).await.unwrap();
        assert!(restarted["profiles"].is_array());
        assert!(restarted["sessions"].is_array());
        {
            let cap = captured.lock();
            let (_, _, _, auth, body) = cap.iter().find(|r| r.1 == "/api/admin/restart").unwrap();
            assert_eq!(auth.as_deref(), Some("good-tok"));
            assert_eq!(body["confirmed"], true);
            assert_eq!(body["expected_server_identity"], "ident-a");
            assert_eq!(body["expected_server_instance_id"], "inst-1");
            assert_eq!(body["force"], true);
            assert_eq!(body["force_confirmed"], true);
            assert_eq!(body["expected_blocker_revision"], "rev-abc");
            assert_eq!(body["expected_update_schedule_id"], "sched-123");
            assert!(body["request_id"].as_str().is_some_and(|s| s.len() >= 32));
        }

        // 7. server-updates:* attaches expected_server_identity & instance_id, omits when_idle=false, normalizes update_available
        let su_st = ipc::dispatch_ipc(&state, "server-updates:status", &[]).await.unwrap();
        assert_eq!(su_st["update_available"], false);
        let su_chk = ipc::dispatch_ipc(&state, "server-updates:check", &[json!("beta")]).await.unwrap();
        assert_eq!(su_chk["update_available"], false);
        let _ = ipc::dispatch_ipc(&state, "server-updates:start", &[json!("2.5.0"), json!("beta"), json!(false)]).await.unwrap();
        let _ = ipc::dispatch_ipc(&state, "server-updates:start", &[json!("2.5.0"), json!("beta"), json!(true)]).await.unwrap();
        {
            let cap = captured.lock();
            let (_, _, q, _, _) = cap.iter().find(|r| r.1 == "/api/admin/update").unwrap();
            let qs = q.as_deref().unwrap_or("");
            assert!(qs.contains("expected_server_identity=ident-a"), "missing identity in query: {qs}");
            assert!(qs.contains("expected_server_instance_id="), "missing instance in query: {qs}");
            let starts: Vec<&Value> = cap.iter().filter(|r| r.1 == "/api/admin/update/start").map(|r| &r.4).collect();
            assert!(starts[0].get("when_idle").is_none(), "when_idle must be omitted when false: {}", starts[0]);
            assert_eq!(starts[1]["when_idle"], true);
            assert_eq!(starts[1]["expected_server_identity"], "ident-a");
        }

        // 8. servers:update-cli requires explicit non-empty profileId
        assert!(ipc::dispatch_ipc(&state, "servers:update-cli", &[json!(""), json!("codex")]).await.is_err());
        let cli_ok = ipc::dispatch_ipc(&state, "servers:update-cli", &[json!(pid), json!("codex")]).await.unwrap();
        assert_eq!(cli_ok["ok"], true);

        // 9. servers:update ignores "__KEEP__" token sentinel; servers:remove blocks active & last profile
        let _ = ipc::dispatch_ipc(&state, "servers:update", &[json!(pid), json!({ "name": "Renamed", "accessToken": "__KEEP__" })]).await.unwrap();
        assert_eq!(state.active_profile().unwrap().access_token, "good-tok");
        assert!(ipc::dispatch_ipc(&state, "servers:remove", &[json!(pid)]).await.is_err());

        // 10. remote-servers:* deploy, move, redeploy, update-all, delegated-hub, reorder sync
        let dep = ipc::dispatch_ipc(&state, "remote-servers:deploy", &[json!({ "sshHost": "gpu@box", "installDir": "/opt/ad", "name": "GPU Box" })]).await.unwrap();
        assert!(dep["profile"].is_object());
        assert_eq!(dep["cliFailures"], json!(["cursor: skipped"]));
        let rem_pid = dep["profile"]["id"].as_str().unwrap().to_string();

        let _ = ipc::dispatch_ipc(&state, "servers:reorder", &[json!([pid, rem_pid])]).await.unwrap();
        assert!(captured.lock().iter().any(|r| r.1 == "/api/admin/remote-servers/order" && r.4["ids"] == json!(["rem-1"])));

        let mv = ipc::dispatch_ipc(&state, "remote-servers:move", &[json!(rem_pid), json!({ "sshHost": "gpu@box2", "installDir": "/opt/ad2" })]).await.unwrap();
        assert_eq!(mv, json!(["cursor: skipped"]));

        let red_busy = ipc::dispatch_ipc(&state, "remote-servers:redeploy", &[json!(rem_pid), json!(false)]).await.unwrap();
        assert_eq!(red_busy, json!({ "redeployed": false, "running": 1 }));
        let mut red_rx = state.event_tx.subscribe();
        let red_force = ipc::dispatch_ipc(&state, "remote-servers:redeploy", &[json!(rem_pid), json!(true)]).await.unwrap();
        assert_eq!(red_force["redeployed"], true);
        assert_eq!(red_force["running"], 0);
        let mut saw_red_progress = false;
        while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(80), red_rx.recv()).await {
            if ev.name == "remote-servers:redeploy-progress" && ev.payload["profileId"] == rem_pid {
                saw_red_progress = true;
            }
        }
        assert!(saw_red_progress, "expected remote-servers:redeploy-progress tagged with profileId");

        let upd_all = ipc::dispatch_ipc(&state, "remote-servers:update-all", &[json!(false)]).await.unwrap();
        assert!(upd_all.is_array());
        assert_eq!(upd_all[0]["running"], 2);

        let _ = ipc::dispatch_ipc(&state, "remote-servers:delegated-hub:set", &[json!(rem_pid), json!({ "syncAuth": true })]).await.unwrap();
        assert!(captured.lock().iter().any(|r| r.1 == "/api/admin/remote-servers/delegated-hub" && r.4["remote_id"] == "rem-1" && r.4["sync_auth"] == true));
        let cleared = ipc::dispatch_ipc(&state, "remote-servers:delegated-hub:clear", &[]).await.unwrap();
        assert_eq!(cleared["enabled"], false);
        let _ = ipc::dispatch_ipc(&state, "remote-servers:delegated-hub:sync-auth", &[json!(rem_pid)]).await.unwrap();
        assert!(captured.lock().iter().any(|r| r.1 == "/api/admin/remote-servers/delegated-hub/sync-auth" && r.4["remote_id"] == "rem-1" && r.4["promote_standalone_hub"] == true));

        // 11. preferences:handover-template:get/set supported flag + 404 fallback
        let ht_ok = ipc::dispatch_ipc(&state, "preferences:handover-template:get", &[]).await.unwrap();
        assert_eq!(ht_ok["supported"], true);
        handover_404.store(true, AOrd::SeqCst);
        let ht_404 = ipc::dispatch_ipc(&state, "preferences:handover-template:get", &[]).await.unwrap();
        assert_eq!(ht_404["supported"], false);
        assert_eq!(ht_404["placeholders"], json!(["{{chat}}", "{{session_id}}"]));

        // 12. hub:start-mirror rejects self-mirroring & unverified hubs BEFORE persisting;
        //     valid reachable mirror hub persists mirrorHubUrl & emits app:relaunch-requested
        assert!(ipc::dispatch_ipc(&state, "hub:start-mirror", &[json!({ "hubUrl": "http://127.0.0.1:7850", "accessToken": "m-tok" })]).await.is_err());
        assert!(ipc::dispatch_ipc(&state, "hub:start-mirror", &[json!({ "hubUrl": "http://mac-b.tailnet.ts.net:7850", "accessToken": "  " })]).await.is_err());
        assert!(state.public_settings()["mirrorHubUrl"].is_null());

        let mirror_mock = Router::new()
            .route("/api/health", get(|headers: HeaderMap| async move {
                let tok = headers.get("x-agentsdock-token").and_then(|v| v.to_str().ok()).unwrap_or("");
                if tok != "m-tok" {
                    return (StatusCode::UNAUTHORIZED, Json(json!({ "detail": "bad token" }))).into_response();
                }
                (StatusCode::OK, Json(json!({ "ok": true, "server_identity": "ident-mac-b", "server_version": "2.4.0" }))).into_response()
            }))
            .route("/api/sessions", get(|| async { Json(json!({ "sessions": [] })) }))
            .route("/api/jobs", get(|| async { Json(json!({ "jobs": [] })) }))
            .route("/api/folders/order", get(|| async { Json(json!({ "order": [], "shared": false })) }))
            .route("/api/runtime/catalog", get(|| async { Json(json!({ "backends": {} })) }));
        let ml = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let maddr = ml.local_addr().unwrap();
        let mtask = tokio::spawn(async move { let _ = axum::serve(ml, mirror_mock).await; });
        let mirror_http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .resolve("mac-b.tailnet.ts.net", maddr)
            .build()
            .unwrap();
        let mdir = tempfile::tempdir().unwrap();
        let mren = mdir.path().join("ren");
        std::fs::create_dir_all(&mren).unwrap();
        std::fs::write(mren.join("index.html"), "<html></html>").unwrap();
        let mstate = DesktopHostState::new_with_http(
            mdir.path().join("user"),
            mren,
            "btok-m".into(),
            Some(hub_url.clone()),
            Some("good-tok".into()),
            mirror_http,
        ).unwrap();
        let mpid = mstate.active_profile_id();
        let mirror_url = format!("http://mac-b.tailnet.ts.net:{}", maddr.port());
        // Wrong token must fail and NOT persist mirrorHubUrl
        assert!(ipc::dispatch_ipc(&mstate, "hub:start-mirror", &[json!({ "hubUrl": mirror_url, "accessToken": "wrong" })]).await.is_err());
        assert!(mstate.public_settings()["mirrorHubUrl"].is_null());

        let mut mirror_ev_rx = mstate.event_tx.subscribe();
        let _ = ipc::dispatch_ipc(&mstate, "hub:start-mirror", &[json!({ "hubUrl": mirror_url, "accessToken": "m-tok" })]).await.unwrap();
        assert_eq!(mstate.public_settings()["mirrorHubUrl"], mirror_url);
        let persisted_raw = std::fs::read_to_string(mdir.path().join("user").join("profiles.json")).unwrap();
        assert!(persisted_raw.contains("mirror_hub_url"));
        let mut saw_relaunch_start = false;
        while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(100), mirror_ev_rx.recv()).await {
            if ev.name == "app:relaunch-requested" && ev.payload["reason"] == "mirror-start" {
                saw_relaunch_start = true;
                break;
            }
        }
        assert!(saw_relaunch_start, "expected app:relaunch-requested on start-mirror");

        let _ = ipc::dispatch_ipc(&mstate, "hub:stop-mirror", &[]).await.unwrap();
        assert!(mstate.public_settings()["mirrorHubUrl"].is_null());
        assert_eq!(mstate.active_profile_id(), mpid);
        mstate.shutdown();
        mtask.abort();

        // 13. updates:* emits "app:update", fixes SemVer prerelease, sets not-available & install=false when up-to-date
        assert!(updater::is_newer_version("2.0.0-beta.2", "2.0.0-beta.1"));
        assert!(!updater::is_newer_version("2.0.0-beta.1", "2.0.0-beta.2"));
        assert!(updater::is_newer_version("2.0.0", "2.0.0-beta.2"));
        let mut ev_rx = state.event_tx.subscribe();
        let _ = ipc::dispatch_ipc(&state, "updates:set-track", &[json!("stable")]).await.unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(1), ev_rx.recv()).await.unwrap().unwrap();
        assert_eq!(ev.name, "app:update", "must emit app:update, not updates:status");

        let up_to_date_feed = r#"<feed><entry><link href="https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v1.9.0"/></entry></feed>"#;
        let feed_app = Router::new().route("/feed.atom", get(move || async move { up_to_date_feed }));
        let fl = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let faddr = fl.local_addr().unwrap();
        let ftask = tokio::spawn(async move { let _ = axum::serve(fl, feed_app).await; });
        let up_dir = tempfile::tempdir().unwrap();
        let up = updater::AppUpdater::new(up_dir.path().to_path_buf(), reqwest::Client::new());
        let st = up.check(Some(&format!("http://{faddr}/feed.atom"))).await;
        assert_eq!(st["state"], "not-available");
        assert!(st.get("availableVersion").is_none() || st["availableVersion"].is_null());
        assert_eq!(up.install().unwrap(), false);
        assert_ne!(st["channel"], "direct");
        ftask.abort();

        // 14. zed_workspace_folders does not leak session cwds
        let zed_folders = ipc::dispatch_ipc(&state, "native:zed-workspace-folders", &[json!({ "sshHost": "nonexistent-host-xyz" })]).await.unwrap();
        assert_eq!(zed_folders, json!([]));

        srv_task.abort();
    }

    #[tokio::test]
    async fn contract_domain_b_pins_sessions_files_workspace_timeline_jobs_folders_ports_and_terminal() {
        use axum::extract::ws::{Message as AxMsg, WebSocketUpgrade};
        use axum::extract::RawQuery;
        use axum::routing::{delete, head, patch, put};
        use std::sync::atomic::{AtomicU64, Ordering as AOrd};

        let pin_rev = Arc::new(AtomicU64::new(3));
        let last_pin_if_match = Arc::new(Mutex::new(Option::<String>::None));
        let captured = Arc::new(Mutex::new(Vec::<(String, String, Option<String>, Value)>::new()));
        let term_seen = Arc::new(Mutex::new(Vec::<String>::new()));

        let pr_c = Arc::clone(&pin_rev);
        let pim_c = Arc::clone(&last_pin_if_match);
        let cap_c = Arc::clone(&captured);
        let ts_c = Arc::clone(&term_seen);

        let mock = Router::new()
            .route("/api/sessions", get(|| async {
                Json(json!({ "sessions": [{ "id": "s1", "title": "Alpha Rocket", "backend": "codex" }] }))
            }).post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/api/sessions".into(), None, body));
                        Json(json!({ "session": { "id": "s-resumed", "title": "Resumed" } }))
                    }
                }
            }))
            .route("/api/sessions/search", get(|| async {
                Json(json!({ "results": [{ "session_id": "s1", "event_id": "e9", "seq": 9, "snippet": "matched content" }] }))
            }))
            .route("/api/local-sessions", get(|| async {
                Json(json!({ "sessions": [{ "provider_session_id": "p1", "backend": "codex" }] }))
            }))
            .route("/api/sessions/bulk-import", post(|| async {
                Json(json!({ "results": [{ "provider_session_id": "p1", "ok": true }] }))
            }))
            .route("/api/sessions/:sid", get(|RawQuery(q): RawQuery| async move {
                let qs = q.unwrap_or_default();
                if qs.contains("before=50") {
                    Json(json!({
                        "session": { "id": "s1" },
                        "events": [{ "id": "e48", "seq": 48 }, { "id": "e49", "seq": 49 }],
                        "events_omitted_before": 5,
                        "next_before": 48,
                        "latest_seq": 60
                    }))
                } else if qs.contains("after=49") {
                    Json(json!({
                        "session": { "id": "s1" },
                        "events": [{ "id": "e50", "seq": 50 }, { "id": "e51", "seq": 51 }],
                        "events_omitted_after": 2,
                        "latest_seq": 60
                    }))
                } else {
                    Json(json!({
                        "session": { "id": "s1" },
                        "events": [{ "id": "e1", "seq": 1 }],
                        "events_omitted_before": 3,
                        "latest_seq": 10
                    }))
                }
            }).delete(|| async { Json(json!({ "deleted": true })) }))
            .route("/api/sessions/:sid/order", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/api/sessions/s1/order".into(), None, body));
                        Json(json!({ "sessions": [{ "id": "s1" }] }))
                    }
                }
            }))
            .route("/api/sessions/:sid/fork", post(|| async { Json(json!({ "session": { "id": "s1-fork" } })) }))
            .route("/api/sessions/:sid/read", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/api/sessions/s1/read".into(), None, body));
                        Json(json!({ "session": { "id": "s1", "unread_count": 0 } }))
                    }
                }
            }))
            .route("/api/sessions/:sid/emergency/acknowledge", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/api/sessions/s1/emergency/acknowledge".into(), None, body));
                        Json(json!({ "session": { "id": "s1", "emergency_alert": null } }))
                    }
                }
            }))
            .route("/api/sessions/:sid/import-history", post(|| async { Json(json!({ "imported": 2 })) }))
            .route("/api/sessions/:sid/history/reload", post(|| async { Json(json!({ "reloaded": true })) }))
            .route("/api/sessions/:sid/runs/:rid/trace", get({
                let cap = Arc::clone(&cap_c);
                move |RawQuery(q): RawQuery| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("GET".into(), "/trace".into(), q, Value::Null));
                        Json(json!({ "events": [{ "id": "te1", "seq": 42 }], "has_more": false }))
                    }
                }
            }))
            .route("/api/sessions/:sid/pins", get({
                let pr = Arc::clone(&pr_c);
                move || {
                    let pr = Arc::clone(&pr);
                    async move {
                        Json(json!({ "pins": [{ "id": "message:e1", "title": "Pin 1" }], "revision": pr.load(AOrd::SeqCst) }))
                    }
                }
            }))
            .route("/api/sessions/:sid/pins/:pid", put({
                let pr = Arc::clone(&pr_c);
                let pim = Arc::clone(&pim_c);
                move |headers: HeaderMap, Json(body): Json<Value>| {
                    let pr = Arc::clone(&pr);
                    let pim = Arc::clone(&pim);
                    async move {
                        let im = headers.get("if-match").and_then(|v| v.to_str().ok()).map(String::from);
                        *pim.lock() = im.clone();
                        let want = format!("\"{}\"", pr.load(AOrd::SeqCst));
                        if im.as_deref() != Some(want.as_str()) {
                            return (StatusCode::PRECONDITION_REQUIRED, Json(json!({ "detail": "If-Match required" }))).into_response();
                        }
                        let next = pr.fetch_add(1, AOrd::SeqCst) + 1;
                        (StatusCode::OK, Json(json!({ "pins": [body], "revision": next }))).into_response()
                    }
                }
            }).delete({
                let pr = Arc::clone(&pr_c);
                let pim = Arc::clone(&pim_c);
                move |headers: HeaderMap| {
                    let pr = Arc::clone(&pr);
                    let pim = Arc::clone(&pim);
                    async move {
                        let im = headers.get("if-match").and_then(|v| v.to_str().ok()).map(String::from);
                        *pim.lock() = im.clone();
                        let want = format!("\"{}\"", pr.load(AOrd::SeqCst));
                        if im.as_deref() != Some(want.as_str()) {
                            return (StatusCode::PRECONDITION_REQUIRED, Json(json!({ "detail": "If-Match required" }))).into_response();
                        }
                        let next = pr.fetch_add(1, AOrd::SeqCst) + 1;
                        (StatusCode::OK, Json(json!({ "pins": [], "revision": next }))).into_response()
                    }
                }
            }))
            .route("/api/sessions/:sid/files", post(|headers: HeaderMap, body: bytes::Bytes| async move {
                let ct = headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("");
                if !ct.starts_with("multipart/form-data; boundary=") {
                    return (StatusCode::BAD_REQUEST, Json(json!({ "detail": "Expected multipart" }))).into_response();
                }
                let text = String::from_utf8_lossy(&body);
                if !text.contains("name=\"file\"") {
                    return (StatusCode::BAD_REQUEST, Json(json!({ "detail": "Missing file field" }))).into_response();
                }
                (StatusCode::OK, Json(json!({ "file": { "id": "f-up-1", "filename": "hello.txt", "size": 5 } }))).into_response()
            }))
            .route("/api/sessions/:sid/files/:fid", get(|| async {
                ([(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"))], "hello world")
            }))
            .route("/api/sessions/:sid/files/:fid/event", get(|| async {
                (StatusCode::NOT_FOUND, Json(json!({ "detail": "Not found" })))
            }))
            .route("/api/sessions/:sid/workspace/file", get(|| async {
                Json(json!({ "path": "a.txt", "content": "old", "revision": "rev-disk-1" }))
            }).put({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("PUT".into(), "/workspace/file".into(), None, body.clone()));
                        Json(json!({ "path": body["path"], "content": body["content"], "revision": "rev-disk-2" }))
                    }
                }
            }))
            .route("/api/sessions/:sid/workspace/absolute-file", get(|| async {
                Json(json!({ "path": "/tmp/a.txt", "content": "old", "revision": "rev-abs-1" }))
            }).put({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("PUT".into(), "/workspace/absolute-file".into(), None, body.clone()));
                        Json(json!({ "path": body["path"], "content": body["content"], "revision": "rev-abs-2" }))
                    }
                }
            }))
            .route("/api/sessions/:sid/workspace/preview", head(|RawQuery(q): RawQuery| async move {
                if q.unwrap_or_default().contains("exists.png") {
                    StatusCode::OK
                } else {
                    StatusCode::NOT_FOUND
                }
            }))
            .route("/api/surfaces/:id", delete(|| async { StatusCode::NO_CONTENT }))
            .route("/api/jobs", get(|| async {
                Json(json!({ "jobs": [{ "id": "j1", "title": "Nightly" }] }))
            }).post(|| async {
                Json(json!({ "job": { "id": "j1", "title": "Nightly" } }))
            }))
            .route("/api/jobs/:jid", patch(|| async {
                Json(json!({ "job": { "id": "j1", "title": "Updated" } }))
            }).delete(|| async {
                Json(json!({ "deleted": true }))
            }))
            .route("/api/sessions/:sid/jobs/:jid/runs", get(|AxumPath((_s, jid)): AxumPath<(String, String)>| async move {
                if jid == "missing" {
                    (StatusCode::NOT_FOUND, Json(json!({ "detail": "Not found" }))).into_response()
                } else {
                    (StatusCode::OK, Json(json!({ "runs": [{ "id": "r1" }], "total": 1, "has_more": false, "next_before": null }))).into_response()
                }
            }))
            .route("/api/folders/order", put(|Json(body): Json<Value>| async move {
                if body["order"].as_array().and_then(|a| a.first()).and_then(|v| v.as_str()) == Some("FAIL") {
                    (StatusCode::BAD_REQUEST, Json(json!({ "detail": "bad folder" }))).into_response()
                } else {
                    (StatusCode::OK, Json(json!({ "order": body["order"], "revision": 2 }))).into_response()
                }
            }))
            .route("/api/sessions/:sid/terminal/ws", get({
                let ts = Arc::clone(&ts_c);
                move |headers: HeaderMap, RawQuery(q): RawQuery, ws: WebSocketUpgrade| {
                    let ts = Arc::clone(&ts);
                    async move {
                        let proto = headers.get("sec-websocket-protocol").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                        ts.lock().push(format!("proto={proto}"));
                        ts.lock().push(format!("query={}", q.unwrap_or_default()));
                        ws.protocols(["agentsdock-terminal-v1"]).on_upgrade(move |mut socket| async move {
                            let _ = socket.send(AxMsg::Text(json!({ "type": "ready", "name": "zsh", "replay_bytes": 5 }).to_string())).await;
                            let _ = socket.send(AxMsg::Binary(b"hello".to_vec())).await;
                            for _ in 0..3 {
                                if let Some(Ok(AxMsg::Text(t))) = socket.recv().await {
                                    ts.lock().push(format!("rx={t}"));
                                }
                            }
                        })
                    }
                }
            }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_task = tokio::spawn(async move { let _ = axum::serve(listener, mock).await; });

        let dir = tempfile::tempdir().unwrap();
        let ren_dir = dir.path().join("ren");
        std::fs::create_dir_all(&ren_dir).unwrap();
        std::fs::write(ren_dir.join("index.html"), "<html></html>").unwrap();
        let state = DesktopHostState::new(
            dir.path().join("user"),
            ren_dir,
            "btok".into(),
            Some(format!("http://{addr}")),
            Some("tok-b".into()),
        ).unwrap();
        let pid = state.active_profile_id();

        // 1. pins:* unwraps .pins & sends If-Match: "<rev>"
        let pins = ipc::dispatch_ipc(&state, "pins:list", &[json!({ "profileId": pid }), json!("s1")]).await.unwrap();
        assert!(pins.is_array());
        let after_put = ipc::dispatch_ipc(&state, "pins:put", &[json!({ "profileId": pid }), json!({ "id": "message:e2", "sessionId": "s1", "title": "Pin 2" })]).await.unwrap();
        assert!(after_put.is_array());
        assert_eq!(last_pin_if_match.lock().as_deref(), Some("\"3\""));
        let after_del = ipc::dispatch_ipc(&state, "pins:remove", &[json!({ "profileId": pid }), json!("s1"), json!("message:e2")]).await.unwrap();
        assert_eq!(after_del, json!([]));
        assert_eq!(last_pin_if_match.lock().as_deref(), Some("\"4\""));

        // 2. sessions:search-all-profiles returns ProfileSessionSearchResult[]
        let all_res = ipc::dispatch_ipc(&state, "sessions:search-all-profiles", &[json!("Alpha"), json!(20)]).await.unwrap();
        assert!(all_res.is_array());
        assert_eq!(all_res[0]["profileId"], pid);
        assert_eq!(all_res[0]["source"], "title");
        assert_eq!(all_res[0]["session"]["id"], "s1");

        let content_res = ipc::dispatch_ipc(&state, "sessions:search-all-profiles", &[json!("matched"), json!(20)]).await.unwrap();
        assert_eq!(content_res[0]["source"], "content");
        assert_eq!(content_res[0]["history"]["event_id"], "e9");

        // 3. sessions:list-local, bulk-import, import-history, reload-history, reorder, emergency, fork, resume, read, remove
        assert!(ipc::dispatch_ipc(&state, "sessions:list-local", &[]).await.unwrap().is_array());
        assert!(ipc::dispatch_ipc(&state, "sessions:bulk-import", &[json!([])]).await.unwrap().is_array());
        let imp = ipc::dispatch_ipc(&state, "sessions:import-history", &[json!("s1"), json!(true)]).await.unwrap();
        assert_eq!(imp["has_more"], true);
        assert!(imp["events"].is_array());
        let rel = ipc::dispatch_ipc(&state, "sessions:reload-history", &[json!("s1")]).await.unwrap();
        assert_eq!(rel["removed"], json!([]));

        let reord = ipc::dispatch_ipc(&state, "sessions:reorder", &[json!("s1"), json!("s2"), json!("before"), Value::Null]).await.unwrap();
        assert!(reord.is_array());
        {
            let cap = captured.lock();
            let (_, _, _, b) = cap.iter().find(|r| r.1 == "/api/sessions/s1/order").unwrap();
            assert_eq!(b["target_id"], "s2");
            assert!(b.get("target_folder").is_none());
        }

        let ack = ipc::dispatch_ipc(&state, "sessions:emergency:acknowledge", &[json!("s1"), json!("alert-1")]).await.unwrap();
        assert_eq!(ack["id"], "s1");
        assert!(captured.lock().iter().any(|r| r.1 == "/api/sessions/s1/emergency/acknowledge" && r.3["expected_alert_id"] == "alert-1"));

        let forked = ipc::dispatch_ipc(&state, "sessions:fork", &[json!("s1")]).await.unwrap();
        assert_eq!(forked["id"], "s1-fork");
        let _ = ipc::dispatch_ipc(&state, "sessions:resume", &[json!({ "backend": "codex", "providerId": "prov-1" })]).await.unwrap();
        let _ = ipc::dispatch_ipc(&state, "sessions:resume", &[json!({ "backend": "cursor", "providerId": "prov-2" })]).await.unwrap();
        {
            let cap = captured.lock();
            let resumes: Vec<&Value> = cap.iter().filter(|r| r.1 == "/api/sessions").map(|r| &r.3).collect();
            assert_eq!(resumes[0]["provider_session_id"], "prov-1");
            assert_eq!(resumes[0]["import_history"], true);
            assert_eq!(resumes[1]["provider_session_id"], "prov-2");
            assert_eq!(resumes[1]["import_history"], false);
        }
        let _ = ipc::dispatch_ipc(&state, "sessions:read", &[json!("s1"), json!(12)]).await.unwrap();
        assert!(captured.lock().iter().any(|r| r.1 == "/api/sessions/s1/read" && r.3["last_read_agent_event_seq"] == 12));
        let removed = ipc::dispatch_ipc(&state, "sessions:remove", &[json!("s1")]).await.unwrap();
        assert_eq!(removed, json!(true));

        // 4. files:read-text, files:upload (multipart), files:stage-clipboard & stage-text, files:event (404 -> null)
        let txt = ipc::dispatch_ipc(&state, "files:read-text", &[json!("s1"), json!({ "id": "f1", "filename": "note.txt" })]).await.unwrap();
        assert_eq!(txt["id"], "f1");
        assert_eq!(txt["filename"], "note.txt");
        assert_eq!(txt["content"], "hello world");
        assert_eq!(txt["content_type"], "text/plain");
        assert_eq!(txt["size"], 11);
        assert_eq!(txt["truncated"], false);
        assert!(txt["revision"].as_str().is_some_and(|s| s.len() == 64));

        let staged_txt = ipc::dispatch_ipc(&state, "files:stage-text", &[json!("hello"), json!("snippet.txt")]).await.unwrap();
        assert_eq!(staged_txt["type"], "text/markdown");
        assert!(staged_txt["name"].as_str().unwrap().ends_with(".md"));
        let staged_clip = ipc::dispatch_ipc(&state, "files:stage-clipboard", &[json!([1, 2, 3]), json!("shot.png"), json!("image/png")]).await.unwrap();
        assert_eq!(staged_clip["type"], "image/png");
        let staged_clip_no_ext = ipc::dispatch_ipc(&state, "files:stage-clipboard", &[json!([1, 2, 3]), json!("diagram"), json!("image/webp")]).await.unwrap();
        assert_eq!(staged_clip_no_ext["type"], "image/webp");
        assert!(staged_clip_no_ext["name"].as_str().unwrap().ends_with(".webp"));

        let up_res = ipc::dispatch_ipc(&state, "files:upload", &[json!("s1"), json!([staged_txt["path"]])]).await.unwrap();
        assert_eq!(up_res[0]["id"], "f-up-1");
        let fev = ipc::dispatch_ipc(&state, "files:event", &[json!("s1"), json!("f1")]).await.unwrap();
        assert!(fev.is_null());

        // 5. workspace:overwrite & overwrite-absolute (GET revision -> PUT without force), preview-available HEAD
        let _ = ipc::dispatch_ipc(&state, "workspace:overwrite", &[json!("s1"), json!("a.txt"), json!("new")]).await.unwrap();
        let _ = ipc::dispatch_ipc(&state, "workspace:overwrite-absolute", &[json!("s1"), json!("/tmp/a.txt"), json!("new-abs")]).await.unwrap();
        {
            let cap = captured.lock();
            let wf = cap.iter().find(|r| r.1 == "/workspace/file").unwrap();
            assert_eq!(wf.3["expected_revision"], "rev-disk-1");
            assert!(wf.3.get("force").is_none());
            let af = cap.iter().find(|r| r.1 == "/workspace/absolute-file").unwrap();
            assert_eq!(af.3["expected_revision"], "rev-abs-1");
            assert!(af.3.get("force").is_none());
        }
        assert_eq!(ipc::dispatch_ipc(&state, "workspace:preview-available", &[json!({ "profileId": pid }), json!("s1"), json!("exists.png")]).await.unwrap(), json!(true));
        assert_eq!(ipc::dispatch_ipc(&state, "workspace:preview-available", &[json!({ "profileId": pid }), json!("s1"), json!("nope.png")]).await.unwrap(), json!(false));
        assert_eq!(ipc::dispatch_ipc(&state, "surfaces:remove", &[json!("surf-1"), json!({ "profileId": pid })]).await.unwrap(), Value::Null);

        // 6. timeline:around, timeline:trace, timeline:older has_more derivation
        let around = ipc::dispatch_ipc(&state, "timeline:around", &[json!("s1"), json!(50), json!(60)]).await.unwrap();
        let seqs: Vec<u64> = around["events"].as_array().unwrap().iter().map(|e| e["seq"].as_u64().unwrap()).collect();
        assert_eq!(seqs, vec![48, 49, 50, 51]);
        assert_eq!(around["has_more"], true);

        let trace = ipc::dispatch_ipc(&state, "timeline:trace", &[json!("s1"), json!("run-1"), json!(0), json!(10), json!(50)]).await.unwrap();
        assert_eq!(trace["next_after"], 42);
        {
            let cap = captured.lock();
            let tr = cap.iter().find(|r| r.1 == "/trace").unwrap();
            let qs = tr.2.as_deref().unwrap_or("");
            assert!(qs.contains("after_seq=10"), "expected after_seq in {qs}");
            assert!(!qs.contains("anchor_seq="), "anchor_seq<=0 must be omitted: {qs}");
        }
        let older = ipc::dispatch_ipc(&state, "timeline:older", &[json!("s1"), json!(20), json!(50)]).await.unwrap();
        assert_eq!(older["has_more"], true);
        assert_eq!(older["hasMoreEvents"], true);

        // 7. jobs:create/update/remove unwrap + server:jobs emit, jobs:runs supported flag
        let mut ev_rx = state.event_tx.subscribe();
        let j_created = ipc::dispatch_ipc(&state, "jobs:create", &[json!({ "title": "Nightly" })]).await.unwrap();
        assert_eq!(j_created["id"], "j1");
        let j_ev = tokio::time::timeout(Duration::from_secs(1), ev_rx.recv()).await.unwrap().unwrap();
        assert_eq!(j_ev.name, "server:jobs");
        let j_del = ipc::dispatch_ipc(&state, "jobs:remove", &[json!("j1")]).await.unwrap();
        assert_eq!(j_del, json!(true));
        let jruns_ok = ipc::dispatch_ipc(&state, "jobs:runs", &[json!("s1"), json!("j1")]).await.unwrap();
        assert_eq!(jruns_ok["supported"], true);
        let jruns_404 = ipc::dispatch_ipc(&state, "jobs:runs", &[json!("s1"), json!("missing")]).await.unwrap();
        assert_eq!(jruns_404["supported"], false);
        assert_eq!(jruns_404["runs"], json!([]));

        // 8. folders:set-order emits server:folder-order & returns null; re-emits old order on failure
        let fo_res = ipc::dispatch_ipc(&state, "folders:set-order", &[json!({ "profileId": pid }), json!(["A", "B"])]).await.unwrap();
        assert!(fo_res.is_null());
        assert!(ipc::dispatch_ipc(&state, "folders:set-order", &[json!({ "profileId": pid }), json!(["FAIL"])]).await.is_err());

        // 9. ports:list filters by profileId & ports:changed includes serverIdentity
        let p_started = ipc::dispatch_ipc(&state, "ports:start", &[json!(pid), json!(1), json!("s1"), json!(8080)]).await.unwrap();
        assert!(p_started["localUrl"].as_str().unwrap().starts_with("http://127.0.0.1:"));
        assert_eq!(ipc::dispatch_ipc(&state, "ports:list", &[json!(pid)]).await.unwrap().as_array().unwrap().len(), 1);
        assert_eq!(ipc::dispatch_ipc(&state, "ports:list", &[json!("other-profile")]).await.unwrap().as_array().unwrap().len(), 0);
        let _ = ipc::dispatch_ipc(&state, "ports:stop", &[json!(pid), json!(1), json!("s1"), json!(8080)]).await.unwrap();

        // 10. terminal:connect subprotocol, query, ready, replay, ack, resize ("columns")
        let mut t_rx = state.event_tx.subscribe();
        let _ = ipc::dispatch_ipc(&state, "terminal:connect", &[json!(pid), json!(1), json!("term_abc"), json!({ "columns": 100, "rows": 30, "cwd": "/tmp" })]).await.unwrap();
        let mut saw_ready = false;
        let mut saw_replay = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline && !(saw_ready && saw_replay) {
            if let Ok(Ok(env)) = tokio::time::timeout(Duration::from_millis(250), t_rx.recv()).await {
                if env.name == "terminal:state" && env.payload["state"] == "connected" && env.payload["name"] == "zsh" && env.payload["replayBytes"] == 5 {
                    saw_ready = true;
                }
                if env.name == "terminal:data" && env.payload["replay"] == true && env.payload["data"] == "hello" {
                    saw_replay = true;
                }
            }
        }
        assert!(saw_ready, "expected ready terminal:state event");
        assert!(saw_replay, "expected replay terminal:data event");
        // Resize with empty args[0] falls back to active profile
        let _ = ipc::dispatch_ipc(&state, "terminal:resize", &[json!(""), json!(1), json!("term_abc"), json!(132), json!(40)]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        let seen = term_seen.lock().clone();
        assert!(seen.iter().any(|s| s.starts_with("proto=agentsdock-terminal-v1,agentsdock-token.")), "missing terminal subprotocol: {seen:?}");
        assert!(seen.iter().any(|s| s.contains("columns=100") && s.contains("rows=30") && s.contains("flow_control=true") && s.contains("passive=true")), "bad terminal query: {seen:?}");
        assert!(seen.iter().any(|s| s.contains("\"type\":\"ack\"") && s.contains("\"bytes\":5")), "missing ack frame: {seen:?}");
        assert!(seen.iter().any(|s| s.contains("\"type\":\"resize\"") && s.contains("\"columns\":132") && s.contains("\"rows\":40")), "bad resize frame: {seen:?}");
        let _ = ipc::dispatch_ipc(&state, "terminal:disconnect", &[json!(""), json!(1), json!("term_abc")]).await.unwrap();

        srv_task.abort();
    }

    #[tokio::test]
    async fn contract_domain_c_group_chats_side_chat_shares_routes_digest_codex_media_and_ws() {
        use axum::extract::ws::{Message as AxMsg, WebSocketUpgrade};
        use axum::extract::RawQuery;
        use axum::routing::{delete, patch, put};

        let captured = Arc::new(Mutex::new(Vec::<(String, String, Option<String>, Option<String>, Option<String>, Value)>::new()));
        let cap_c = Arc::clone(&captured);

        let mock = Router::new()
            .route("/api/group-chats", post(|| async { Json(json!({ "group": { "id": "g1", "title": "Team" } })) }))
            .route("/api/group-chats/:gid", get({
                let cap = Arc::clone(&cap_c);
                move |RawQuery(q): RawQuery| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("GET".into(), "/api/group-chats/g1".into(), q, None, None, Value::Null));
                        Json(json!({ "group": { "id": "g1" }, "events": [] }))
                    }
                }
            }).patch(|| async { Json(json!({ "group": { "id": "g1", "title": "Updated" } })) }))
            .route("/api/group-chats/:gid/members/remove", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/api/group-chats/g1/members/remove".into(), None, None, None, body));
                        Json(json!({ "group": { "id": "g1" } }))
                    }
                }
            }))
            .route("/api/group-chats/:gid/read", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/api/group-chats/g1/read".into(), None, None, None, body));
                        Json(json!({ "group": { "id": "g1", "unread_count": 0 } }))
                    }
                }
            }))
            .route("/api/group-chats/:gid/events", get({
                let cap = Arc::clone(&cap_c);
                move |RawQuery(q): RawQuery, ws: WebSocketUpgrade| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("WS".into(), "/api/group-chats/g1/events".into(), q, None, None, Value::Null));
                        ws.protocols(["agentsdock-events-v1"]).on_upgrade(|mut s| async move {
                            let _ = s.send(AxMsg::Text(json!({ "type": "group_event", "group_id": "g1", "group": { "id": "g1" }, "event": { "seq": 1 } }).to_string())).await;
                            tokio::time::sleep(Duration::from_millis(300)).await;
                        })
                    }
                }
            }))
            .route("/api/sessions/:sid/side-chat", get({
                let cap = Arc::clone(&cap_c);
                move |headers: HeaderMap| {
                    let cap = Arc::clone(&cap);
                    async move {
                        let xtok = headers.get("x-agentsdock-token").and_then(|v| v.to_str().ok()).map(String::from);
                        let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).map(String::from);
                        cap.lock().push(("GET".into(), "/side-chat".into(), None, xtok, auth, Value::Null));
                        Json(json!({ "messages": [] }))
                    }
                }
            }))
            .route("/api/sessions/:sid/side-chats/:scid", delete({
                let cap = Arc::clone(&cap_c);
                move |headers: HeaderMap| {
                    let cap = Arc::clone(&cap);
                    async move {
                        let xtok = headers.get("x-agentsdock-token").and_then(|v| v.to_str().ok()).map(String::from);
                        let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).map(String::from);
                        cap.lock().push(("DELETE".into(), "/side-chats".into(), None, xtok, auth, Value::Null));
                        Json(json!({ "side_chat_id": "sc1", "status": "closed" }))
                    }
                }
            }))
            .route("/api/admin/chat-shares/:sid/preview", post({
                let cap = Arc::clone(&cap_c);
                move |headers: HeaderMap| {
                    let cap = Arc::clone(&cap);
                    async move {
                        let xtok = headers.get("x-agentsdock-token").and_then(|v| v.to_str().ok()).map(String::from);
                        cap.lock().push(("POST".into(), "/api/admin/chat-shares/s1/preview".into(), None, xtok, None, Value::Null));
                        Json(json!({ "messages": [], "through_bytes": 0, "digest": "a".repeat(64), "warning": "" }))
                    }
                }
            }))
            .route("/api/admin/chat-shares/:sid", get(|| async {
                Json(json!({ "shares": [{ "share_id": "share_1", "title": "T", "created_at": 1, "expires_at": null, "revoked_at": null }] }))
            }).post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/api/admin/chat-shares/s1".into(), None, None, None, body));
                        (StatusCode::CREATED, Json(json!({ "share_id": "share_2", "title": "New", "created_at": 2, "expires_at": null, "revoked_at": null })))
                    }
                }
            }))
            .route("/api/sessions/:sid/canvases", get(|| async {
                Json(json!({ "canvases": [{ "name": "budget", "path": "budget.canvas.tsx" }] }))
            }))
            .route("/api/sessions/:sid/digest", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/api/sessions/s1/digest".into(), None, None, None, body));
                        Json(json!({ "digest": "Summary text" }))
                    }
                }
            }))
            .route("/api/sessions/:sid/digest/send", post(|| async { Json(json!({ "ok": true })) }))
            .route("/api/sessions/:sid/agent-handoff-routes", get({
                let cap = Arc::clone(&cap_c);
                move |RawQuery(q): RawQuery| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("GET".into(), "/agent-handoff-routes".into(), q, None, None, Value::Null));
                        Json(json!({ "routes": [] }))
                    }
                }
            }).post(|| async { Json(json!({ "route": { "id": "r1" } })) }))
            .route("/api/sessions/:sid/agent-handoff-routes/:rid", patch(|| async {
                Json(json!({ "route": { "id": "r1", "enabled": false } }))
            }).delete({
                let cap = Arc::clone(&cap_c);
                move |RawQuery(q): RawQuery| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("DELETE".into(), "/agent-handoff-routes/r1".into(), q, None, None, Value::Null));
                        Json(json!({ "deleted": true }))
                    }
                }
            }))
            .route("/api/chats/search", get(|| async { Json(json!({ "chats": [{ "id": "s2" }] })) }))
            .route("/api/sessions/:sid/agent-team-mail-routes", get(|| async { Json(json!({ "routes": [] })) }))
            .route("/api/sessions/:sid/agent-team-mail-routes/:rid", delete({
                let cap = Arc::clone(&cap_c);
                move |RawQuery(q): RawQuery| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("DELETE".into(), "/agent-team-mail-routes/r1".into(), q, None, None, Value::Null));
                        Json(json!({ "deleted": true }))
                    }
                }
            }))
            .route("/api/cross-server/chats", post(|| async { Json(json!({ "session": { "id": "xs1" } })) }))
            .route("/api/cross-chat/handoffs/:id", get(|| async { Json(json!({ "handoff": { "id": "h1" } })) }))
            .route("/api/cross-chat/handoffs/:id/cancel", post(|| async { Json(json!({ "handoff": { "id": "h1", "status": "cancelled" } })) }))
            .route("/api/cross-chat/exchanges/:id", get(|| async { Json(json!({ "exchange": { "id": "ex1" } })) }))
            .route("/api/cross-chat/exchanges/:id/cancel", post(|| async { Json(json!({ "exchange": { "id": "ex1", "status": "cancelled" } })) }))
            .route("/api/admin/codex/provider", put(|| async { Json(json!({"configured":true})) })
                .delete(|| async { Json(json!({"configured":false})) }))
            .route("/api/admin/codex/provider/models", get({
                let cap = Arc::clone(&cap_c);
                move |RawQuery(q): RawQuery, headers: HeaderMap| {
                    let token = headers.get("x-agentsdock-token").and_then(|v| v.to_str().ok()).map(String::from);
                    cap.lock().push(("GET".into(), "/models".into(), q, token, None, Value::Null));
                    async { Json(json!({"ok":true})) }
                }
            }))
            .route("/api/runtime/catalog", get({
                let cap = Arc::clone(&cap_c);
                move || {
                    let discovered = cap.lock().iter().any(|r| r.1 == "/models" && r.2.is_none());
                    async move { Json(json!({"backends":{"codex":{"custom_provider":{"configured":true,
                        "models":if discovered {json!([{"value":"custom-model"}])} else {json!([])}
                    }}}})) }
                }
            }))
            .route("/api/sessions/:sid", get(|RawQuery(q): RawQuery| async move {
                assert_eq!(q.as_deref(), Some("limit=1"));
                Json(json!({"session":{"id":"s1","title":"old","codex_provider":"custom",
                    "codex_provider_catalog":{"credential_id":"original","models":[{"value":"retained-model"}]}}}))
            }))
            .route("/api/admin/codex/provider/test", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/api/admin/codex/provider/test".into(), None, None, None, body));
                        Json(json!({ "ok": true }))
                    }
                }
            }))
            .route("/api/admin/codex/subagents", put({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("PUT".into(), "/api/admin/codex/subagents".into(), None, None, None, body));
                        Json(json!({ "max_concurrent_threads_per_session": 4 }))
                    }
                }
            }))
            .route("/api/sessions/:sid/codex/interactions/:iid/resolve", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/codex/resolve".into(), None, None, None, body));
                        Json(json!({ "interaction": { "id": "i1", "status": "resolved" } }))
                    }
                }
            }))
            .route("/api/sessions/:sid/claude/interactions/:iid/resolve", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/claude/resolve".into(), None, None, None, body));
                        Json(json!({ "interaction": { "id": "i2", "status": "resolved" } }))
                    }
                }
            }))
            .route("/api/sessions/:sid/interactions", get({
                let cap = Arc::clone(&cap_c);
                move || {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("GET".into(), "/sessions/interactions".into(), None, None, None, Value::Null));
                        Json(json!({ "session_id": "s1", "pending_interactions": [{ "id": "i3", "method": "item/tool/requestUserInput" }] }))
                    }
                }
            }))
            .route("/api/sessions/:sid/interactions/:iid/resolve", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/sessions/resolve".into(), None, None, None, body));
                        Json(json!({ "interaction": { "id": "i3", "status": "resolved" } }))
                    }
                }
            }))
            .route("/api/sessions/:sid/codex/background-terminals/terminate", post(|| async { Json(json!({ "terminated": true })) }))
            .route("/api/sessions/:sid/codex/background-terminals/clean", post(|| async { Json(json!({ "cleaned": true })) }))
            .route("/api/sessions/:sid/turns", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/turns".into(), None, None, None, body));
                        Json(json!({ "session": { "id": "s1" } }))
                    }
                }
            }))
            .route("/api/sessions/:sid/stop", post(|| async { Json(json!({ "ok": true })) }))
            .route("/api/sessions/:sid/pins", get(|| async { Json(json!({ "pins": [{ "id": "message:e1" }], "revision": 7 })) }))
            .route("/api/sessions/:sid/events", get({
                let cap = Arc::clone(&cap_c);
                move |RawQuery(q): RawQuery, ws: WebSocketUpgrade| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("WS".into(), "/api/sessions/s1/events".into(), q, None, None, Value::Null));
                        ws.protocols(["agentsdock-events-v1"]).on_upgrade(|mut s| async move {
                            let _ = s.send(AxMsg::Text(json!({ "type": "reasoning_summary_stream", "session_id": "s1", "revision": 1 }).to_string())).await;
                            let _ = s.send(AxMsg::Text(json!({ "type": "provider_runtime_changed", "session_id": "s1" }).to_string())).await;
                            let _ = s.send(AxMsg::Text(json!({ "type": "side_chat_updated", "session_id": "s1", "revision": 3 }).to_string())).await;
                            let _ = s.send(AxMsg::Text(json!({ "type": "provider_usage_changed", "session_id": "s1", "backend": "codex" }).to_string())).await;
                            let _ = s.send(AxMsg::Text(json!({ "type": "canvas_comments_updated", "session_id": "s1" }).to_string())).await;
                            let _ = s.send(AxMsg::Text(json!({ "type": "timeline_pins_changed", "session_id": "s1", "revision": 7 }).to_string())).await;
                            let _ = s.send(AxMsg::Text(json!({ "id": "ev1", "seq": 10, "type": "turn_started", "run_id": "r1" }).to_string())).await;
                            tokio::time::sleep(Duration::from_millis(300)).await;
                        })
                    }
                }
            }))
            .route("/api/session-summaries/events", get({
                let cap = Arc::clone(&cap_c);
                move |headers: HeaderMap, ws: WebSocketUpgrade| {
                    let cap = Arc::clone(&cap);
                    async move {
                        let proto = headers.get("sec-websocket-protocol").and_then(|v| v.to_str().ok()).map(String::from);
                        cap.lock().push(("WS".into(), "/api/session-summaries/events".into(), proto, None, None, Value::Null));
                        ws.protocols(["agentsdock-session-summaries-v3"]).on_upgrade(|mut s| async move {
                            let _ = s.send(AxMsg::Text(json!({ "type": "session_summary", "session": { "id": "s-live", "title": "Live" } }).to_string())).await;
                            let _ = s.send(AxMsg::Text(json!({ "type": "group_chat_summary", "group": { "id": "g1", "title": "G" } }).to_string())).await;
                            let _ = s.send(AxMsg::Text(json!({ "type": "group_chat_deleted", "group_id": "g2" }).to_string())).await;
                            tokio::time::sleep(Duration::from_millis(300)).await;
                        })
                    }
                }
            }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_task = tokio::spawn(async move { let _ = axum::serve(listener, mock).await; });

        let dir = tempfile::tempdir().unwrap();
        let ren_dir = dir.path().join("ren");
        std::fs::create_dir_all(&ren_dir).unwrap();
        std::fs::write(ren_dir.join("index.html"), "<html></html>").unwrap();

        let (host_port, bridge_token, state, host_tx) = start_async(
            dir.path().join("user"),
            ren_dir,
            Some(format!("http://{addr}")),
            Some("tok-c".into()),
        ).await.unwrap();
        let pid = state.active_profile_id();

        // 1. group-chats:* contracts + WS event envelope { profileId, profileGeneration, serverIdentity, packet }
        let gc = ipc::dispatch_ipc(&state, "group-chats:create", &[json!({ "profileId": pid }), json!({ "title": "Team" })]).await.unwrap();
        assert_eq!(gc["id"], "g1");
        let _ = ipc::dispatch_ipc(&state, "group-chats:get", &[json!({ "profileId": pid }), json!("g1"), json!({ "after": 2, "before": 10, "limit": 20 })]).await.unwrap();
        assert!(captured.lock().iter().any(|r| r.1 == "/api/group-chats/g1" && r.2.as_deref() == Some("after=2&before=10&limit=20")));
        let gupd = ipc::dispatch_ipc(&state, "group-chats:update", &[json!({ "profileId": pid }), json!("g1"), json!({ "title": "Updated" })]).await.unwrap();
        assert_eq!(gupd["title"], "Updated");
        let _ = ipc::dispatch_ipc(&state, "group-chats:members:remove", &[json!({ "profileId": pid }), json!("g1"), json!({ "session_id": "s1" })]).await.unwrap();
        assert!(captured.lock().iter().any(|r| r.0 == "POST" && r.1 == "/api/group-chats/g1/members/remove"));
        let gr = ipc::dispatch_ipc(&state, "group-chats:read", &[json!({ "profileId": pid }), json!("g1"), Value::Null]).await.unwrap();
        assert_eq!(gr["id"], "g1");
        assert!(captured.lock().iter().any(|r| r.1 == "/api/group-chats/g1/read" && r.5.get("seq").is_none()));

        let mut ev_rx = state.event_tx.subscribe();
        let _ = ipc::dispatch_ipc(&state, "group-chats:subscribe", &[json!({ "profileId": pid }), json!("g1"), json!(5)]).await.unwrap();
        let mut saw_group_pkt = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(env)) = tokio::time::timeout(Duration::from_millis(250), ev_rx.recv()).await {
                if env.name == "group-chats:event" && env.payload["packet"]["type"] == "group_event" && env.payload.get("groupId").is_none() {
                    saw_group_pkt = true;
                    break;
                }
            }
        }
        assert!(saw_group_pkt, "expected group-chats:event with packet envelope");
        assert!(captured.lock().iter().any(|r| r.1 == "/api/group-chats/g1/events" && r.2.as_deref() == Some("after=5")));
        let _ = ipc::dispatch_ipc(&state, "group-chats:unsubscribe", &[json!("")]).await.unwrap();

        // 2. side-chat:* & side-questions:close use NativeAdmin (X-AgentsDock-Token, no Bearer)
        let _ = ipc::dispatch_ipc(&state, "side-chat:read", &[json!({ "profileId": pid }), json!("s1")]).await.unwrap();
        let _ = ipc::dispatch_ipc(&state, "side-questions:close", &[json!({ "profileId": pid }), json!("s1"), json!("sc1")]).await.unwrap();
        {
            let cap = captured.lock();
            let sc = cap.iter().find(|r| r.1 == "/side-chat").unwrap();
            assert_eq!(sc.3.as_deref(), Some("tok-c"));
            assert!(sc.4.is_none());
            let close = cap.iter().find(|r| r.1 == "/side-chats").unwrap();
            assert_eq!(close.3.as_deref(), Some("tok-c"));
            assert!(close.4.is_none());
        }

        // 3. chat-shares:* admin routes, NativeAdmin, POST preview, .shares unwrap, share_id->id, strip mode
        let _ = ipc::dispatch_ipc(&state, "chat-shares:preview", &[json!({ "profileId": pid }), json!("s1")]).await.unwrap();
        let shares = ipc::dispatch_ipc(&state, "chat-shares:list", &[json!({ "profileId": pid }), json!("s1"), json!("snapshot")]).await.unwrap();
        assert_eq!(shares[0]["id"], "share_1");
        let created_sh = ipc::dispatch_ipc(&state, "chat-shares:create", &[json!({ "profileId": pid }), json!("s1"), json!({ "mode": "snapshot", "confirmed_public": true })]).await.unwrap();
        assert_eq!(created_sh["id"], "share_2");
        assert!(captured.lock().iter().any(|r| r.1 == "/api/admin/chat-shares/s1" && r.5.get("mode").is_none()));

        // 4. chat:outputs
        let outputs = ipc::dispatch_ipc(&state, "chat:outputs", &[json!("s1")]).await.unwrap();
        assert_eq!(outputs["outputs"][0]["kind"], "canvas");
        assert!(outputs["sources"].is_array());

        // 5. digest:preview & digest:send
        let dp = ipc::dispatch_ipc(&state, "digest:preview", &[json!({ "sourceSessionId": "s1", "targetSessionId": "s2", "detail": "brief", "userPrompt": "hi" })]).await.unwrap();
        assert_eq!(dp, json!("Summary text"));
        let ds = ipc::dispatch_ipc(&state, "digest:send", &[json!({ "sourceSessionId": "s1", "targetSessionId": "s2", "detail": "brief" })]).await.unwrap();
        assert_eq!(ds, json!(true));

        // 6. agent-routes:* & agent-team-mail-routes:* & cross-server & handoffs & exchanges
        let _ = ipc::dispatch_ipc(&state, "agent-routes:list", &[json!({ "profileId": pid }), json!("s1")]).await.unwrap();
        assert!(captured.lock().iter().any(|r| r.1 == "/agent-handoff-routes" && r.2.as_deref() == Some("unlimited_routes=true")));
        let r_created = ipc::dispatch_ipc(&state, "agent-routes:create", &[json!({ "profileId": pid }), json!("s1"), json!({ "target_session_id": "s2" })]).await.unwrap();
        assert_eq!(r_created["id"], "r1");
        let _ = ipc::dispatch_ipc(&state, "agent-routes:remove", &[json!({ "profileId": pid }), json!("s1"), json!("r1"), json!("rev-str-1")]).await.unwrap();
        assert!(captured.lock().iter().any(|r| r.1 == "/agent-handoff-routes/r1" && r.2.as_deref() == Some("expected_revision=rev-str-1")));
        let search_r = ipc::dispatch_ipc(&state, "agent-routes:search", &[json!({ "profileId": pid }), json!("foo"), json!("s1"), json!(10)]).await.unwrap();
        assert_eq!(search_r["chats"][0]["id"], "s2");
        let _ = ipc::dispatch_ipc(&state, "agent-team-mail-routes:list", &[json!({ "profileId": pid }), json!("s1")]).await.unwrap();
        let _ = ipc::dispatch_ipc(&state, "agent-team-mail-routes:remove", &[json!({ "profileId": pid }), json!("s1"), json!("r1"), json!("tm-rev")]).await.unwrap();
        assert!(captured.lock().iter().any(|r| r.1 == "/agent-team-mail-routes/r1" && r.2.as_deref() == Some("expected_revision=tm-rev")));

        assert_eq!(ipc::dispatch_ipc(&state, "cross-server:create-chat", &[json!({ "profileId": pid }), json!({})]).await.unwrap()["id"], "xs1");
        assert_eq!(ipc::dispatch_ipc(&state, "handoffs:get", &[json!("h1")]).await.unwrap()["id"], "h1");
        assert_eq!(ipc::dispatch_ipc(&state, "handoffs:cancel", &[json!("h1")]).await.unwrap()["status"], "cancelled");
        assert_eq!(ipc::dispatch_ipc(&state, "exchanges:get", &[json!("ex1")]).await.unwrap()["id"], "ex1");
        assert_eq!(ipc::dispatch_ipc(&state, "exchanges:cancel", &[json!("ex1")]).await.unwrap()["status"], "cancelled");

        // 7. codex/claude providers & turns:send / turns:stop
        let scope = json!({"profileId":pid,"profileGeneration":state.profile_generation()});
        assert!(ipc::dispatch_ipc(&state, "codex:provider:set", &[scope.clone(), json!({})]).await.is_err());
        state.set_runtime_health(&pid, json!({"capabilities":{"codex_provider_v1":{
            "per_chat":true,"per_chat_models":true,"model_compatibility":true
        }}}));
        assert!(ipc::dispatch_ipc(&state, "codex:provider:set", &[json!({"profileId":"stale"}), json!({})]).await.is_err());
        let mut updates = state.event_tx.subscribe();
        ipc::dispatch_ipc(&state, "codex:provider:set", &[scope.clone(), json!({})]).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let ev = updates.recv().await.unwrap();
                if ev.name == "server:runtime" &&
                    ev.payload["runtimeCatalog"]["backends"]["codex"]["custom_provider"]["models"][0]["value"] == "custom-model" {
                    assert_eq!(ev.payload["profileId"], pid);
                    assert_eq!(ev.payload["profileGeneration"], scope["profileGeneration"]);
                    break;
                }
            }
        }).await.expect("the saved endpoint's models must reach the picker without a restart");
        state.set_runtime_sessions(&pid, vec![json!({"id":"s1","title":"current","codex_provider":"custom",
            "codex_provider_catalog":{"credential_id":"original"}})]);
        ipc::dispatch_ipc(&state, "codex:provider:models", &[scope, json!("s1")]).await.unwrap();
        let updated = state.get_runtime_sessions(&pid);
        assert_eq!(updated[0]["title"], "current");
        assert_eq!(updated[0]["codex_provider_catalog"]["models"][0]["value"], "retained-model");
        let discoveries: Vec<_> = captured.lock().iter().filter(|r| r.1 == "/models").map(|r| (r.2.clone(),r.3.clone())).collect();
        assert_eq!(discoveries, [(None,Some("tok-c".into())),(Some("session_id=s1".into()),Some("tok-c".into()))]);
        let changed = json!({"id":"s1","codex_provider":"custom","codex_provider_catalog":{"credential_id":"replacement"}});
        for rows in [vec![changed], vec![]] {
            state.set_runtime_sessions(&pid, rows.clone());
            ipc::dispatch_ipc(&state, "codex:provider:test-model", &[json!({ "profileId": pid }), json!({ "model": "o3", "session_id": "s1" })]).await.unwrap();
            assert_eq!(state.get_runtime_sessions(&pid), rows);
        }
        assert!(captured.lock().iter().any(|r| r.1 == "/api/admin/codex/provider/test" && r.5["model"] == "o3"));
        let _ = ipc::dispatch_ipc(&state, "codex:server-subagents:set", &[json!({ "profileId": pid }), json!(4)]).await.unwrap();
        let _ = ipc::dispatch_ipc(&state, "codex:server-subagents:set", &[json!(6)]).await.unwrap();
        {
            let cap = captured.lock();
            let subs: Vec<&Value> = cap.iter().filter(|r| r.1 == "/api/admin/codex/subagents").map(|r| &r.5).collect();
            assert_eq!(subs[0]["max_concurrent_threads_per_session"], 4);
            assert_eq!(subs[1]["max_concurrent_threads_per_session"], 6);
        }
        assert_eq!(ipc::dispatch_ipc(&state, "codex:interaction:resolve", &[json!("s1"), json!("i1"), json!({ "approved": true })]).await.unwrap()["status"], "resolved");
        assert_eq!(ipc::dispatch_ipc(&state, "claude:interaction:resolve", &[json!("s1"), json!("i2"), json!({ "approved": true })]).await.unwrap()["status"], "resolved");
        assert_eq!(ipc::dispatch_ipc(&state, "sessions:interactions", &[json!("s1")]).await.unwrap()["pending_interactions"][0]["id"], "i3");
        assert_eq!(ipc::dispatch_ipc(&state, "sessions:interaction:resolve", &[json!("s1"), json!("i3"), json!({ "answers": { "q1": { "answers": ["Yes"] } } })]).await.unwrap()["status"], "resolved");
        assert!(captured.lock().iter().any(|r| r.1 == "/codex/resolve" && r.5["response"]["approved"] == true));
        assert!(captured.lock().iter().any(|r| r.1 == "/claude/resolve" && r.5["response"]["approved"] == true));
        assert!(captured.lock().iter().any(|r| r.1 == "/sessions/interactions"));
        assert!(captured.lock().iter().any(|r| r.1 == "/sessions/resolve" && r.5["response"]["answers"]["q1"]["answers"] == json!(["Yes"])));
        assert_eq!(ipc::dispatch_ipc(&state, "codex:background-terminal:terminate", &[json!("s1"), json!({})]).await.unwrap(), json!(true));
        assert_eq!(ipc::dispatch_ipc(&state, "codex:background-terminals:clean", &[json!("s1"), json!({})]).await.unwrap(), json!(true));

        let _ = ipc::dispatch_ipc(&state, "turns:send", &[json!({ "sessionId": "s1", "prompt": "hi", "sharedChatRequestId": "scr-1" })]).await.unwrap();
        assert!(captured.lock().iter().any(|r| r.1 == "/turns" && r.5["shared_chat_request_id"] == "scr-1" && r.5["client_capabilities"] == json!(["codex_interactive_v1"])));
        let stopped = ipc::dispatch_ipc(&state, "turns:stop", &[json!("s1")]).await.unwrap();
        assert_eq!(stopped["stopped"], true);

        // 8. agentsdock-media://team/... both 3-segment and 7-segment formats
        let att_dir = dir.path().join("user").join("team-attachments").join("team-9");
        std::fs::create_dir_all(&att_dir).unwrap();
        std::fs::write(att_dir.join("att-42"), b"TEAM-PAYLOAD").unwrap();
        let http = reqwest::Client::new();
        let r3 = http
            .get(format!("http://127.0.0.1:{host_port}/__bridge/media/team/team-9/att-42"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .send().await.unwrap();
        assert_eq!(r3.status(), 200);
        assert_eq!(r3.bytes().await.unwrap().as_ref(), b"TEAM-PAYLOAD");
        let r7 = http
            .get(format!("http://127.0.0.1:{host_port}/__bridge/media/team/{pid}/1/2/epoch-1/team-9/att-42"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .send().await.unwrap();
        assert_eq!(r7.status(), 200);
        assert_eq!(r7.bytes().await.unwrap().as_ref(), b"TEAM-PAYLOAD");

        // 9. Global WS fallback (/api/session-summaries/events) + Session WS (6 ephemeral events + activeSession)
        let mut ws_rx = state.event_tx.subscribe();
        state.spawn_hub_event_stream();
        state.subscribe_session_ws("s1".to_string(), Some(0));
        let mut seen_events = std::collections::HashSet::new();
        let mut saw_active_session = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline && !(seen_events.len() >= 9 && saw_active_session) {
            if let Ok(Ok(env)) = tokio::time::timeout(Duration::from_millis(250), ws_rx.recv()).await {
                if env.name == "server:event" && env.payload["activeSession"] == true {
                    saw_active_session = true;
                }
                if matches!(
                    env.name.as_str(),
                    "server:reasoning-stream"
                        | "server:provider-runtime"
                        | "side-chat:changed"
                        | "provider-usage:changed"
                        | "canvas-comments:changed"
                        | "server:pins"
                        | "server:sessions"
                        | "group-chats:summary"
                        | "group-chats:deleted"
                ) {
                    seen_events.insert(env.name);
                }
            }
        }
        assert!(saw_active_session, "expected activeSession=true on server:event");
        for req_ev in [
            "server:reasoning-stream",
            "server:provider-runtime",
            "side-chat:changed",
            "provider-usage:changed",
            "canvas-comments:changed",
            "server:pins",
            "server:sessions",
            "group-chats:summary",
            "group-chats:deleted",
        ] {
            assert!(seen_events.contains(req_ev), "missing WS event {req_ev}; got {seen_events:?}");
        }
        assert!(captured.lock().iter().any(|r| r.1 == "/api/session-summaries/events" && r.2.as_deref().unwrap_or("").contains("agentsdock-session-summaries-v3")));
        assert!(captured.lock().iter().any(|r| r.1 == "/api/sessions/s1/events" && r.2.as_deref().unwrap_or("").contains("visible=true&reasoning_stream=true&reasoning_text=true")));

        state.shutdown();
        let _ = host_tx.send(());
        srv_task.abort();
    }

    #[tokio::test]
    async fn wave2_security_upload_admission_download_safety_ephemeral_secrets_and_no_redirects() {
        use axum::routing::get;
        use std::sync::atomic::{AtomicBool, Ordering as AOrd};

        let secret_sink_hit = Arc::new(AtomicBool::new(false));
        let sink_c = Arc::clone(&secret_sink_hit);
        let sink_app = Router::new().route("/leak", get(move |headers: HeaderMap| {
            let sink = Arc::clone(&sink_c);
            async move {
                if headers.contains_key("x-agentsdock-token") || headers.contains_key("authorization") {
                    sink.store(true, AOrd::SeqCst);
                }
                "leaked"
            }
        }));
        let sink_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sink_addr = sink_listener.local_addr().unwrap();
        let sink_task = tokio::spawn(async move { let _ = axum::serve(sink_listener, sink_app).await; });

        let redirect_target = format!("http://{sink_addr}/leak");
        let redir_c = redirect_target.clone();
        let mock = Router::new()
            .route("/api/redirect-test", get(move || {
                let loc = redir_c.clone();
                async move {
                    (
                        StatusCode::FOUND,
                        [(header::LOCATION, HeaderValue::from_str(&loc).unwrap())],
                        "",
                    )
                }
            }))
            .route("/api/sessions/:sid/files", post(|| async {
                Json(json!({ "file": { "id": "f-adm-1", "filename": "allowed.txt" } }))
            }))
            .route("/api/sessions/:sid/files/:fid", get(|| async {
                ([(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"))], "safe-payload")
            }))
            .route("/api/sessions/:sid/links/file", get(|axum::extract::RawQuery(q): axum::extract::RawQuery| async move {
                let qs = q.unwrap_or_default();
                if qs == "target=reports%2Fsummary.csv" || qs == "target=reports/summary.csv" {
                    (
                        StatusCode::OK,
                        [
                            (header::CONTENT_TYPE, HeaderValue::from_static("text/csv; charset=utf-8")),
                            (header::CONTENT_DISPOSITION, HeaderValue::from_static("inline; filename=\"summary.csv\"")),
                        ],
                        "a,b\n1,2\n",
                    )
                        .into_response()
                } else {
                    (StatusCode::NOT_FOUND, Json(json!({ "detail": "not found" }))).into_response()
                }
            }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_task = tokio::spawn(async move { let _ = axum::serve(listener, mock).await; });

        let dir = tempfile::tempdir().unwrap();
        let ren_dir = dir.path().join("ren");
        std::fs::create_dir_all(&ren_dir).unwrap();
        std::fs::write(
            ren_dir.join("index.html"),
            r#"<!doctype html><html><head><meta http-equiv="Content-Security-Policy" content="default-src 'self'; frame-src 'self' agentsdock-media: agentsdock-canvas:;" /></head><body></body></html>"#,
        )
        .unwrap();

        let (port, bridge_token, state, tx) = start_async(
            dir.path().join("user"),
            ren_dir,
            Some(format!("http://{addr}")),
            Some("super-secret-token".into()),
        )
        .await
        .unwrap();

        // 1. Redirect disabled: hub request returns 302 and NEVER follows to sink_addr with token.
        let (redir_status, _) = state
            .hub_json_with_status(None, reqwest::Method::GET, "/api/redirect-test", None, state::HubAuthMode::NativeAdmin)
            .await
            .unwrap();
        assert_eq!(redir_status, 302);
        assert!(!secret_sink_hit.load(AOrd::SeqCst), "state.http must never follow redirects and leak tokens");

        // 2. Upload admission: un-admitted file rejected by both files:upload & files:stage-native-batch.
        let un_admitted = dir.path().join("private_key.pem");
        std::fs::write(&un_admitted, b"SECRET").unwrap();
        assert!(ipc::dispatch_ipc(&state, "files:upload", &[json!("s1"), json!([un_admitted.to_string_lossy()])]).await.is_err());
        assert!(ipc::dispatch_ipc(&state, "files:stage-native-batch", &[json!([un_admitted.to_string_lossy()])]).await.is_err());

        // Admitted path succeeds on both stage-native-batch and files:upload.
        let admitted_file = dir.path().join("allowed.txt");
        std::fs::write(&admitted_file, b"hello").unwrap();
        state.admit_upload_path(admitted_file.clone());
        let staged_native = ipc::dispatch_ipc(&state, "files:stage-native-batch", &[json!([admitted_file.to_string_lossy()])]).await.unwrap();
        assert_eq!(staged_native.as_array().unwrap().len(), 1);
        let uploaded = ipc::dispatch_ipc(&state, "files:upload", &[json!("s1"), json!([admitted_file.to_string_lossy()])]).await.unwrap();
        assert_eq!(uploaded[0]["id"], "f-adm-1");

        // files:stage-clipboard accepts base64 string AND auto-admits for upload.
        let clip_b64 = ipc::dispatch_ipc(&state, "files:stage-clipboard", &[json!("aGVsbG8="), json!("clip.png"), json!("image/png")]).await.unwrap();
        let clip_path = PathBuf::from(clip_b64["path"].as_str().unwrap());
        assert_eq!(std::fs::read(&clip_path).unwrap(), b"hello");
        assert!(state.resolve_admitted_upload_path(clip_b64["path"].as_str().unwrap()).is_ok());

        // 3. Download destinations: explicit caller dest_path outside temp dir is allowed and
        // written atomically, while omitted dest_path still sanitizes traversal filenames inside
        // <temp_dir>/AgentsDockFiles.
        let outside_dest = dir.path().join("user_downloads/nested/downloaded.txt");
        let saved_outside = ipc::dispatch_ipc(
            &state,
            "files:download-to-path",
            &[json!("s1"), json!({ "id": "f1", "filename": "ok.txt" }), json!(outside_dest.to_string_lossy())],
        )
        .await
        .unwrap();
        assert_eq!(saved_outside.as_str().unwrap(), outside_dest.to_string_lossy());
        assert_eq!(std::fs::read(&outside_dest).unwrap(), b"safe-payload");
        let safe_dl = ipc::dispatch_ipc(
            &state,
            "files:download-to-path",
            &[json!("s1"), json!({ "id": "f1", "filename": "../../evil.txt" })],
        )
        .await
        .unwrap();
        let safe_dl_path = PathBuf::from(safe_dl.as_str().unwrap());
        assert!(safe_dl_path.starts_with(std::env::temp_dir().join("AgentsDockFiles")));
        assert_eq!(std::fs::read(&safe_dl_path).unwrap(), b"safe-payload");

        // 4. files:download-linked returns { path, filename, content_type } and 404 -> "Linked file failed: 404".
        let linked = ipc::dispatch_ipc(&state, "files:download-linked", &[json!("s1"), json!("reports/summary.csv")]).await.unwrap();
        assert_eq!(linked["filename"], "summary.csv");
        assert_eq!(linked["content_type"], "text/csv");
        let linked_path = PathBuf::from(linked["path"].as_str().unwrap());
        assert!(linked_path.starts_with(std::env::temp_dir().join("AgentsDockFiles")));
        assert_eq!(std::fs::read_to_string(&linked_path).unwrap(), "a,b\n1,2\n");
        let missing = ipc::dispatch_ipc(&state, "files:download-linked", &[json!("s1"), json!("nope.txt")]).await.unwrap_err();
        assert_eq!(missing.to_string(), "Linked file failed: 404");

        // 5. Ephemeral secret one-time pop + purpose check.
        let sec_handle = state.store_ephemeral_secret("ssh-pass", "top-secret-42");
        assert!(state.take_ephemeral_secret("wrong-purpose", &sec_handle).is_none());
        assert_eq!(state.take_ephemeral_secret("ssh-pass", &sec_handle).as_deref(), Some("top-secret-42"));
        assert!(state.take_ephemeral_secret("ssh-pass", &sec_handle).is_none());

        // 6. index.html CSP relaxes frame-src 'self' to allow loopback tunnel origins & https:.
        let client = reqwest::Client::new();
        let idx_html = client
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            idx_html.contains("frame-src 'self' http://127.0.0.1:* https:"),
            "index.html CSP must relax frame-src: {idx_html}"
        );

        // 7. C-ABI admit_upload_path + store_ephemeral_secret round-trip.
        let handle = NEXT_HANDLE.fetch_add(1, Ordering::SeqCst);
        hosts().lock().insert(
            handle,
            RunningDesktopHost {
                port,
                bridge_token,
                state: Arc::clone(&state),
                shutdown_tx: None,
                _runtime: None,
            },
        );
        let c_file = dir.path().join("cabi_ok.txt");
        std::fs::write(&c_file, b"ok").unwrap();
        let c_path = CString::new(c_file.to_string_lossy().as_ref()).unwrap();
        let c_purpose = CString::new("deploy-pw").unwrap();
        let c_secret = CString::new("s3cr3t").unwrap();
        unsafe {
            assert_eq!(agentsdock_desktop_host_admit_upload_path(handle, c_path.as_ptr()), 1);
            assert!(state.resolve_admitted_upload_path(&c_file.to_string_lossy()).is_ok());
            let ptr = agentsdock_desktop_host_store_ephemeral_secret(handle, c_purpose.as_ptr(), c_secret.as_ptr());
            assert!(!ptr.is_null());
            let tok = CStr::from_ptr(ptr).to_str().unwrap().to_string();
            agentsdock_desktop_host_free_string(ptr);
            assert_eq!(state.take_ephemeral_secret("deploy-pw", &tok).as_deref(), Some("s3cr3t"));
        }
        hosts().lock().remove(&handle);

        state.shutdown();
        let _ = tx.send(());
        srv_task.abort();
        sink_task.abort();
    }

    #[tokio::test]
    async fn wave2_media_proxy_raw_uri_single_decode_head_and_team_range_206() {
        let seen_paths = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let seen_c = Arc::clone(&seen_paths);
        let mock = Router::new().route(
            "/api/sessions/:sid/workspace/preview",
            get({
                let seen = Arc::clone(&seen_c);
                move |method: AxumMethod, axum::extract::RawQuery(q): axum::extract::RawQuery| {
                    let seen = Arc::clone(&seen);
                    async move {
                        seen.lock().push((method.to_string(), q.unwrap_or_default()));
                        ([(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"))], "media-ok")
                    }
                }
            })
            .head({
                let seen = Arc::clone(&seen_c);
                move |method: AxumMethod, axum::extract::RawQuery(q): axum::extract::RawQuery| {
                    let seen = Arc::clone(&seen);
                    async move {
                        seen.lock().push((method.to_string(), q.unwrap_or_default()));
                        (
                            StatusCode::OK,
                            [
                                (header::CONTENT_TYPE, HeaderValue::from_static("text/plain")),
                                (header::CONTENT_LENGTH, HeaderValue::from_static("8")),
                            ],
                            Body::empty(),
                        )
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_task = tokio::spawn(async move { let _ = axum::serve(listener, mock).await; });

        let dir = tempfile::tempdir().unwrap();
        let ren_dir = dir.path().join("ren");
        std::fs::create_dir_all(&ren_dir).unwrap();
        std::fs::write(ren_dir.join("index.html"), "<html></html>").unwrap();

        let (port, bridge_token, state, tx) = start_async(
            dir.path().join("user"),
            ren_dir,
            Some(format!("http://{addr}")),
            Some("tok-m".into()),
        )
        .await
        .unwrap();
        let pid = state.active_profile_id();
        let http = reqwest::Client::new();

        // 1. Filename literally containing `%20` arrives percent-encoded as `%2520`: must decode ONCE!
        let resp = http
            .get(format!("http://127.0.0.1:{port}/__bridge/media/workspace/{pid}/1/s1/dir/file%2520name.txt"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(
            seen_paths
                .lock()
                .iter()
                .any(|(m, q)| m == "GET" && q == "path=dir%2Ffile%2520name.txt"),
            "double-decode bug detected: {:?}",
            *seen_paths.lock()
        );

        // 2. HEAD on /__bridge/media/... works without returning body.
        let head_resp = http
            .head(format!("http://127.0.0.1:{port}/__bridge/media/workspace/{pid}/1/s1/dir/file%2520name.txt"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .send()
            .await
            .unwrap();
        assert_eq!(head_resp.status(), 200);
        assert!(head_resp.bytes().await.unwrap().is_empty());

        // 3. Team attachment with PNG magic bytes supports HEAD, Accept-Ranges, and 206 Partial Content!
        let att_dir = dir.path().join("user").join("team-attachments").join("team-7");
        std::fs::create_dir_all(&att_dir).unwrap();
        let mut png_bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        png_bytes.extend_from_slice(b"0123456789ABCDEF");
        std::fs::write(att_dir.join("att-png"), &png_bytes).unwrap();

        let r206 = http
            .get(format!("http://127.0.0.1:{port}/__bridge/media/team/team-7/att-png"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .header("Range", "bytes=8-15")
            .send()
            .await
            .unwrap();
        assert_eq!(r206.status(), 206);
        assert_eq!(r206.headers().get("accept-ranges").and_then(|v| v.to_str().ok()), Some("bytes"));
        assert_eq!(r206.headers().get("content-type").and_then(|v| v.to_str().ok()), Some("image/png"));
        assert_eq!(
            r206.headers().get("content-range").and_then(|v| v.to_str().ok()),
            Some(&*format!("bytes 8-15/{}", png_bytes.len()))
        );
        assert_eq!(r206.bytes().await.unwrap().as_ref(), b"01234567");

        let r_head = http
            .head(format!("http://127.0.0.1:{port}/__bridge/media/team/team-7/att-png"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .send()
            .await
            .unwrap();
        assert_eq!(r_head.status(), 200);
        assert_eq!(r_head.headers().get("accept-ranges").and_then(|v| v.to_str().ok()), Some("bytes"));
        assert!(r_head.bytes().await.unwrap().is_empty());

        state.shutdown();
        let _ = tx.send(());
        srv_task.abort();
    }

    #[tokio::test]
    async fn wave2_canvas_queue_processes_tmux_routes_409_remote_group_and_utf8_terminal() {
        use axum::extract::ws::{Message as AxMsg, WebSocketUpgrade};
        use axum::extract::RawQuery;
        use axum::routing::{delete, patch};
        use std::sync::atomic::{AtomicUsize, Ordering as AOrd};

        let captured = Arc::new(Mutex::new(Vec::<(String, String, Option<String>, Value)>::new()));
        let cap_c = Arc::clone(&captured);
        let session_gets = Arc::new(AtomicUsize::new(0));
        let sg_c = Arc::clone(&session_gets);
        let canvas_gets = Arc::new(AtomicUsize::new(0));
        let cg_c = Arc::clone(&canvas_gets);
        let deploy_polls = Arc::new(AtomicUsize::new(0));
        let dp_c = Arc::clone(&deploy_polls);
        let non_standalone_rx = Arc::new(Mutex::new(Vec::<String>::new()));
        let ns_c = Arc::clone(&non_standalone_rx);

        let mock = Router::new()
            .route("/api/sessions/:sid", get({
                let cap = Arc::clone(&cap_c);
                let sg = Arc::clone(&sg_c);
                move |RawQuery(q): RawQuery| {
                    let cap = Arc::clone(&cap);
                    let sg = Arc::clone(&sg);
                    async move {
                        sg.fetch_add(1, AOrd::SeqCst);
                        cap.lock().push(("GET".into(), "/api/sessions/s1".into(), q, Value::Null));
                        Json(json!({
                            "session": { "id": "s1" },
                            "events": [{ "id": "e1", "seq": 1 }],
                            "queued_turns": [{ "id": "q1", "prompt": "queued hello" }],
                            "latest_seq": 1
                        }))
                    }
                }
            }))
            .route("/api/sessions/:sid/queue/:qid/move", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/queue/move".into(), None, body));
                        Json(json!({ "ok": true }))
                    }
                }
            }))
            .route("/api/sessions/:sid/queue/:qid/run-now", post({
                let cap = Arc::clone(&cap_c);
                move |Json(body): Json<Value>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), "/queue/run-now".into(), None, body));
                        Json(json!({ "accepted": true, "deferred": true }))
                    }
                }
            }))
            .route("/api/sessions/:sid/queue/:qid", delete(|| async { Json(json!({ "deleted": true })) }))
            .route("/api/sessions/:sid/queue/:qid/skip-cross-chat-delivery", post(|| async { Json(json!({ "ok": true })) }))
            .route("/api/sessions/:sid/processes/log", get(|| async { Json(json!({ "text": "line1\nline2" })) }))
            .route("/api/sessions/:sid/tmux", get(|| async { Json(json!({ "panes": [{ "pane_id": "%0" }] })) }))
            .route("/api/sessions/:sid/tmux/capture", get(|| async { Json(json!({ "output": "pane output" })) }))
            .route("/api/sessions/:sid/canvases/:name", get({
                let cg = Arc::clone(&cg_c);
                move || {
                    let cg = Arc::clone(&cg);
                    async move {
                        cg.fetch_add(1, AOrd::SeqCst);
                        Json(json!({ "name": "demo", "javascript": "console.log('hi');", "state": { "x": 1 } }))
                    }
                }
            }))
            .route("/api/canvas-runtime/shell.html", get(|| async { "<!doctype html><html><body><div id=\"root\"></div><!--CANVAS_SCRIPTS--></body></html>" }))
            .route("/api/canvas-runtime/vendor.js", get(|| async { "globalThis.__zedCanvasHost={mount(){}};" }))
            .route("/api/sessions/:sid/agent-handoff-routes/:rid", patch(|AxumPath((_s, rid)): AxumPath<(String, String)>| async move {
                if rid == "conflict" {
                    (StatusCode::CONFLICT, Json(json!({ "detail": { "code": "route_revision_conflict" } }))).into_response()
                } else {
                    (StatusCode::OK, Json(json!({ "route": { "id": rid, "alias": "peer" } }))).into_response()
                }
            }).delete(|AxumPath((_s, rid)): AxumPath<(String, String)>| async move {
                if rid == "conflict" {
                    (StatusCode::CONFLICT, Json(json!({ "detail": { "code": "route_revision_conflict" } }))).into_response()
                } else {
                    (StatusCode::OK, Json(json!({ "deleted": true, "route_id": rid }))).into_response()
                }
            }))
            .route("/api/sessions/:sid/agent-team-mail-routes/:rid", delete(|AxumPath((_s, rid)): AxumPath<(String, String)>| async move {
                if rid == "conflict" {
                    (StatusCode::CONFLICT, Json(json!({ "detail": { "code": "route_revision_conflict" } }))).into_response()
                } else {
                    (StatusCode::OK, Json(json!({ "deleted": true, "route_id": rid }))).into_response()
                }
            }))
            .route("/api/cross-server/chats", get({
                let cap = Arc::clone(&cap_c);
                move || {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("GET".into(), "/api/cross-server/chats".into(), None, Value::Null));
                        Json(json!({ "servers": [] }))
                    }
                }
            }))
            .route("/api/group-chats", get({
                let cap = Arc::clone(&cap_c);
                move || {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("GET".into(), "/api/group-chats".into(), None, Value::Null));
                        Json(json!({ "groups": [] }))
                    }
                }
            }))
            .route("/api/group-chats/:gid/events", get(|ws: WebSocketUpgrade| async move {
                ws.protocols(["agentsdock-events-v1"]).on_upgrade(|mut s| async move {
                    let _ = s.send(AxMsg::Ping(vec![1, 2, 3])).await;
                    let _ = s.send(AxMsg::Text(json!({ "type": "connected" }).to_string())).await;
                    let _ = s.send(AxMsg::Text(json!({ "type": "group_event", "group": Value::Null }).to_string())).await;
                    let _ = s.send(AxMsg::Text(json!({ "type": "group_state", "group": { "id": "g-rem" } }).to_string())).await;
                    tokio::time::sleep(Duration::from_millis(250)).await;
                })
            }))
            .route("/api/admin/remote-servers/update-all", post(|| async { Json(json!({ "job_id": "job-upd-1" })) }))
            .route("/api/admin/remote-servers/deploy/:jid", get({
                let dp = Arc::clone(&dp_c);
                move || {
                    let dp = Arc::clone(&dp);
                    async move {
                        let n = dp.fetch_add(1, AOrd::SeqCst);
                        if n == 0 {
                            (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "detail": "restarting" }))).into_response()
                        } else {
                            (StatusCode::OK, Json(json!({
                                "done": true,
                                "status": "failed",
                                "error": "remote host unreachable",
                                "log": [{ "phase": "deploy", "server": "hub", "message": "Restarting hub" }],
                                "results": { "hub": ["remote host unreachable"] }
                            }))).into_response()
                        }
                    }
                }
            }))
            .route("/api/admin/remote-servers/deploy/:jid/cancel", post({
                let cap = Arc::clone(&cap_c);
                move |AxumPath(jid): AxumPath<String>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        cap.lock().push(("POST".into(), format!("/api/admin/remote-servers/deploy/{jid}/cancel"), None, Value::Null));
                        Json(json!({ "cancelled": true }))
                    }
                }
            }))
            .route("/api/admin/remote-servers", get(|| async {
                Json(json!({ "servers": [], "running_job_id": Value::Null }))
            }))
            .route("/api/admin/update/check", post(|| async {
                Json(json!({ "phase": "current", "current_version": "2.4.0", "update_available": false }))
            }))
            .route("/api/sessions/:sid/terminal/ws", get({
                let ns = Arc::clone(&ns_c);
                move |ws: WebSocketUpgrade| {
                    let ns = Arc::clone(&ns);
                    async move {
                        ws.protocols(["agentsdock-terminal-v1"]).on_upgrade(move |mut s| async move {
                            let _ = s.send(AxMsg::Text(json!({ "type": "ready", "name": "bash", "replay_bytes": 0 }).to_string())).await;
                            // Split a 3-byte UTF-8 CJK character '中' (E4 B8 AD) across two frames
                            let _ = s.send(AxMsg::Binary(vec![0xE4, 0xB8])).await;
                            let _ = s.send(AxMsg::Binary(vec![0xAD])).await;
                            if let Ok(Some(Ok(AxMsg::Text(t)))) = tokio::time::timeout(Duration::from_millis(120), s.recv()).await {
                                ns.lock().push(t);
                            }
                            let _ = s.send(AxMsg::Close(None)).await;
                        })
                    }
                }
            }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_task = tokio::spawn(async move { let _ = axum::serve(listener, mock).await; });

        let dir = tempfile::tempdir().unwrap();
        let ren_dir = dir.path().join("ren");
        std::fs::create_dir_all(&ren_dir).unwrap();
        std::fs::write(ren_dir.join("index.html"), "<html></html>").unwrap();
        let state = DesktopHostState::new(
            dir.path().join("user"),
            ren_dir,
            "btok-w2".into(),
            Some(format!("http://{addr}")),
            Some("tok-w2".into()),
        )
        .unwrap();
        let pid = state.active_profile_id();

        // 1. queue:list / move / run-now / remove / skip-cross-chat-delivery
        let qlist = ipc::dispatch_ipc(&state, "queue:list", &[json!("s1")]).await.unwrap();
        assert!(qlist.is_array() && qlist[0]["id"] == "q1");
        let qmoved = ipc::dispatch_ipc(&state, "queue:move", &[json!("s1"), json!("q1"), json!("up")]).await.unwrap();
        assert!(qmoved.is_array() && qmoved[0]["id"] == "q1");
        let _ = ipc::dispatch_ipc(&state, "queue:run-now", &[json!("s1"), json!("q1")]).await.unwrap();
        assert!(captured.lock().iter().any(|r| r.1 == "/queue/run-now" && r.3["accept_deferred_queue_response"] == true));
        assert_eq!(ipc::dispatch_ipc(&state, "queue:remove", &[json!("s1"), json!("q1")]).await.unwrap(), json!(true));
        assert_eq!(ipc::dispatch_ipc(&state, "queue:skip-cross-chat-delivery", &[json!("s1"), json!("q1"), json!({})]).await.unwrap(), json!(true));

        // 2. processes:tail, tmux:list, tmux:capture unwrap
        assert_eq!(ipc::dispatch_ipc(&state, "processes:tail", &[json!("s1"), json!("/tmp/a.log"), json!(50)]).await.unwrap(), json!("line1\nline2"));
        assert_eq!(ipc::dispatch_ipc(&state, "tmux:list", &[json!("s1"), json!(false)]).await.unwrap(), json!([{ "pane_id": "%0" }]));
        assert_eq!(ipc::dispatch_ipc(&state, "tmux:capture", &[json!("s1"), json!("%0"), json!(50)]).await.unwrap(), json!("pane output"));

        // 3. timeline:cached & canvas:cached do NOT fire HTTP when uncached; timeline:open passes visible=true&tail=true
        let before_sg = session_gets.load(AOrd::SeqCst);
        assert!(ipc::dispatch_ipc(&state, "timeline:cached", &[json!("s1")]).await.unwrap().is_null());
        assert_eq!(session_gets.load(AOrd::SeqCst), before_sg);
        let _ = ipc::dispatch_ipc(&state, "timeline:open", &[json!("s1")]).await.unwrap();
        assert!(captured.lock().iter().any(|r| r.1 == "/api/sessions/s1" && r.2.as_deref().unwrap_or("").contains("visible=true") && r.2.as_deref().unwrap_or("").contains("tail=true")));
        let cached_tl = ipc::dispatch_ipc(&state, "timeline:cached", &[json!("s1")]).await.unwrap();
        assert_eq!(cached_tl["historyVerified"], false);

        assert!(ipc::dispatch_ipc(&state, "canvas:cached", &[json!("s1"), json!("demo")]).await.unwrap().is_null());
        assert_eq!(canvas_gets.load(AOrd::SeqCst), 0);
        let _ = ipc::dispatch_ipc(&state, "canvas:get", &[json!("s1"), json!("demo")]).await.unwrap();
        assert_eq!(canvas_gets.load(AOrd::SeqCst), 1);
        assert_eq!(ipc::dispatch_ipc(&state, "canvas:cached", &[json!("s1"), json!("demo")]).await.unwrap()["name"], "demo");
        assert_eq!(canvas_gets.load(AOrd::SeqCst), 1);

        // 4. build_canvas_html protocol shim + JSON CanvasHostTheme
        let theme_json = r##"{"background":"#101112","foreground":"#eeeeee","muted":"#888888","border":"#333333","accent":"#ff8800","kind":"dark"}"##;
        let html = state.build_canvas_html(&pid, "s1", "demo", theme_json).await.unwrap();
        let mut decoded_scripts = String::new();
        for part in html.split("data:application/javascript;base64,").skip(1) {
            if let Some(b64) = part.split('"').next() {
                if let Ok(raw) = state::base64_decode(b64) {
                    decoded_scripts.push_str(&String::from_utf8_lossy(&raw));
                    decoded_scripts.push('\n');
                }
            }
        }
        assert!(decoded_scripts.contains("window.webkit = { messageHandlers: { zedCanvas:"));
        assert!(decoded_scripts.contains("agentsdock-canvas-host"));
        assert!(decoded_scripts.contains("window.__agentsdockComments"));
        assert!(decoded_scripts.contains("#101112"));
        assert!(decoded_scripts.contains("__zedCanvasHost.mount"));

        // 5. agent-routes:update / remove & agent-team-mail-routes:remove + 409 revision_conflict
        let upd_ok = ipc::dispatch_ipc(&state, "agent-routes:update", &[json!({ "profileId": pid }), json!("s1"), json!("r1"), json!({})]).await.unwrap();
        assert_eq!(upd_ok["status"], "updated");
        assert_eq!(upd_ok["route"]["id"], "r1");
        let upd_409 = ipc::dispatch_ipc(&state, "agent-routes:update", &[json!({ "profileId": pid }), json!("s1"), json!("conflict"), json!({})]).await.unwrap();
        assert_eq!(upd_409, json!({ "status": "revision_conflict" }));
        let del_409 = ipc::dispatch_ipc(&state, "agent-routes:remove", &[json!({ "profileId": pid }), json!("s1"), json!("conflict"), json!("rev1")]).await.unwrap();
        assert_eq!(del_409, json!({ "status": "revision_conflict" }));
        let tm_409 = ipc::dispatch_ipc(&state, "agent-team-mail-routes:remove", &[json!({ "profileId": pid }), json!("s1"), json!("conflict"), json!("rev1")]).await.unwrap();
        assert_eq!(tm_409, json!({ "status": "revision_conflict" }));
        let del_ok = ipc::dispatch_ipc(&state, "agent-routes:remove", &[json!({ "profileId": pid }), json!("s1"), json!("r1"), json!("rev1")]).await.unwrap();
        assert_eq!(del_ok, json!({ "status": "deleted", "deleted": true, "route_id": "r1" }));

        // 6. cross-server:* & group-chats:* on remote profile strip /api/remote/<id> AND subscribe_group_ws filters control frames
        let _ = state.upsert_profile(
            Some("remote-box"),
            &json!({ "name": "Box", "serverUrl": format!("http://{addr}/api/remote/rem-99"), "accessToken": "" }),
            false,
        ).unwrap();
        // Calling cross-server:chats with an inactive profile scope must fail closed.
        assert!(ipc::dispatch_ipc(&state, "cross-server:chats", &[json!({ "profileId": "remote-box" })]).await.is_err());
        let _ = state.switch_profile("remote-box").unwrap();
        let _ = ipc::dispatch_ipc(&state, "cross-server:chats", &[json!({ "profileId": "remote-box" })]).await.unwrap();
        let _ = ipc::dispatch_ipc(&state, "group-chats:list", &[json!({ "profileId": "remote-box" })]).await.unwrap();
        let _ = state.switch_profile(&pid).unwrap();
        assert!(captured.lock().iter().any(|r| r.1 == "/api/cross-server/chats"));
        assert!(captured.lock().iter().any(|r| r.1 == "/api/group-chats"));

        let mut g_rx = state.event_tx.subscribe();
        let _ = ipc::dispatch_ipc(&state, "group-chats:subscribe", &[json!({ "profileId": "remote-box" }), json!("g-rem"), json!(0)]).await.unwrap();
        let mut group_pkts = Vec::new();
        let g_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while tokio::time::Instant::now() < g_deadline {
            if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(120), g_rx.recv()).await {
                if ev.name == "group-chats:event" {
                    group_pkts.push(ev.payload["packet"].clone());
                    break;
                }
            }
        }
        assert_eq!(group_pkts.len(), 1);
        assert_eq!(group_pkts[0]["type"], "group_state");
        assert_eq!(group_pkts[0]["group"]["id"], "g-rem");

        // 7. remote-servers:update-all tolerates 503 restart, translates ServerUpdateAllProgress, and returns Err on job failure
        let mut u_rx = state.event_tx.subscribe();
        let upd_err = ipc::dispatch_ipc(&state, "remote-servers:update-all", &[json!(true)]).await.unwrap_err();
        assert!(upd_err.to_string().contains("remote host unreachable"));
        let mut saw_step = false;
        while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(80), u_rx.recv()).await {
            if ev.name == "remote-servers:update-all-progress" && ev.payload["profileId"] == pid && ev.payload["step"].is_string() {
                saw_step = true;
            }
        }
        assert!(saw_step, "expected translated ServerUpdateAllProgress event");
        let _ = ipc::dispatch_ipc(&state, "remote-servers:cancel", &[json!("job-upd-1")]).await.unwrap();
        assert!(captured.lock().iter().any(|r| r.1 == "/api/admin/remote-servers/deploy/job-upd-1/cancel"));
        assert!(ipc::dispatch_ipc(&state, "remote-servers:follow-running-job", &[]).await.unwrap().is_null());

        // 8. updates:retry-servers populates serverUpdates instead of clearing to [], download_package resets to error
        let retry_st = ipc::dispatch_ipc(&state, "updates:retry-servers", &[json!(pid)]).await.unwrap();
        assert_eq!(retry_st["serverUpdates"].as_array().unwrap().len(), 1);
        assert_eq!(retry_st["serverUpdates"][0]["profileId"], pid);
        let dl_fail = state.updater.download_package(&format!("http://{addr}/nonexistent.pkg"), None).await;
        assert!(dl_fail.is_err());
        assert_eq!(state.updater.status_json()["state"], "error");

        // 9. Streaming UTF-8 decoder + non-standalone terminal (no ack) + natural exit cleanup
        let mut dec = state::Utf8StreamDecoder::default();
        let emoji = "中🚀".as_bytes(); // 3 + 4 = 7 bytes
        let mut assembled = String::new();
        for b in emoji {
            assembled.push_str(&dec.push(&[*b]));
        }
        assembled.push_str(&dec.flush());
        assert_eq!(assembled, "中🚀");

        let mut t_rx = state.event_tx.subscribe();
        let _ = ipc::dispatch_ipc(&state, "terminal:connect", &[json!(pid), json!(1), json!("chat_sess_1"), json!({})]).await.unwrap();
        let mut saw_cjk = false;
        let t_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while tokio::time::Instant::now() < t_deadline {
            if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(120), t_rx.recv()).await {
                if ev.name == "terminal:data" && ev.payload["data"] == "中" {
                    saw_cjk = true;
                    break;
                }
            }
        }
        assert!(saw_cjk, "split multi-byte UTF-8 must decode cleanly without replacement char");
        tokio::time::sleep(Duration::from_millis(160)).await;
        assert!(
            !non_standalone_rx.lock().iter().any(|m| m.contains("\"type\":\"ack\"")),
            "non-standalone terminal must not send flow_control ack"
        );

        // 10. BrowserProxyManager::dispose_surface keeps sibling surfaces alive
        let mgr = browser_proxy::BrowserProxyManager::new();
        for sid in ["surf-a", "surf-b"] {
            mgr.prepare_surface(
                sid,
                browser_proxy::BrowserProxyTarget {
                    profile_id: "p1".into(),
                    hub_base_url: "http://127.0.0.1:1".into(),
                    access_token: "t".into(),
                    surface_id: sid.into(),
                    all_hosts: false,
                    quic_addr: None,
                    cert_fingerprint_sha256: None,
                },
            )
            .await
            .unwrap();
        }
        mgr.dispose_surface("surf-a");
        assert!(mgr.lookup_target("surf-a").is_none());
        assert!(mgr.lookup_target("surf-b").is_some());
        mgr.dispose_all();

        state.shutdown();
        srv_task.abort();
    }

    #[tokio::test]
    async fn bootstrap_auto_adopts_local_env_token_on_loopback_401() {
        use axum::{http::HeaderMap, routing::get, Json, Router};
        use tokio::net::TcpListener;

        let expected_tok = "tok_live_local_7850_auto_adopted_64chars_0123456789abcdef0123456";
        let expected_tok_clone = expected_tok.to_string();
        let app = Router::new()
            .route(
                "/api/health",
                get(move |headers: HeaderMap| {
                    let expected = expected_tok_clone.clone();
                    async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        let xtok = headers
                            .get("x-agentsdock-token")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if auth == format!("Bearer {expected}") || xtok == expected {
                            (
                                axum::http::StatusCode::OK,
                                Json(json!({
                                    "ok": true,
                                    "server_identity": "srv-local-7850",
                                    "server_version": "2.0.0"
                                })),
                            )
                        } else {
                            (
                                axum::http::StatusCode::UNAUTHORIZED,
                                Json(json!({ "detail": "Unauthorized" })),
                            )
                        }
                    }
                }),
            )
            .route(
                "/api/sessions",
                get(|| async { Json(json!({ "sessions": [], "folder_order": [] })) }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let env_dir = tmp.path().join("cfg");
        std::fs::create_dir_all(&env_dir).unwrap();
        std::fs::write(
            env_dir.join("env"),
            format!("export AGENTSDOCK_AGENT_TOKEN='{expected_tok}'\n"),
        )
        .unwrap();
        let prev_cfg = std::env::var_os("AGENTS_SERVER_CONFIG_DIR");
        std::env::set_var("AGENTS_SERVER_CONFIG_DIR", &env_dir);

        let state = DesktopHostState::new(
            tmp.path().join("userdata"),
            tmp.path().join("renderer"),
            "test-bridge-token".into(),
            Some(format!("http://127.0.0.1:{}", addr.port())),
            Some("stale_7851_token".into()),
        )
        .unwrap();

        let boot = state.bootstrap_active().await.unwrap();

        match prev_cfg {
            Some(v) => std::env::set_var("AGENTS_SERVER_CONFIG_DIR", v),
            None => std::env::remove_var("AGENTS_SERVER_CONFIG_DIR"),
        }

        assert_eq!(boot["profiles"][0]["connectionState"], "online");
        assert_eq!(boot["health"]["ok"], true);
        assert_eq!(state.active_profile().unwrap().access_token, expected_tok);

        state.shutdown();
        srv_task.abort();
    }

    #[tokio::test]
    async fn hub_restart_local_server_follows_build_job_and_surfaces_compile_errors() {
        use axum::{routing::{get, post}, Json, Router};
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::net::TcpListener;

        let fail_build = Arc::new(AtomicBool::new(true));
        let instance_id = Arc::new(parking_lot::Mutex::new("boot-1".to_string()));
        let inst_h = Arc::clone(&instance_id);
        let fail_r = Arc::clone(&fail_build);
        let inst_j = Arc::clone(&instance_id);

        let app = Router::new()
            .route(
                "/api/health",
                get(move || {
                    let inst = inst_h.lock().clone();
                    async move {
                        Json(json!({
                            "ok": true,
                            "active": [],
                            "server_instance_id": inst,
                            "capabilities": {
                                "remote_servers_v1": { "update_all_hub_first": true }
                            }
                        }))
                    }
                }),
            )
            .route(
                "/api/admin/remote-servers/hub/restart",
                post(move || {
                    let fail = fail_r.load(Ordering::SeqCst);
                    async move {
                        (
                            axum::http::StatusCode::ACCEPTED,
                            Json(json!({
                                "restarting": true,
                                "job_id": if fail { "job-fail" } else { "job-ok" }
                            })),
                        )
                    }
                }),
            )
            .route(
                "/api/admin/remote-servers/deploy/:job_id",
                get(move |axum::extract::Path(job_id): axum::extract::Path<String>| {
                    let inst = Arc::clone(&inst_j);
                    async move {
                        if job_id == "job-fail" {
                            Json(json!({
                                "job_id": job_id,
                                "phase": "hub-restart",
                                "done": true,
                                "restarting": false,
                                "error": "Rust build failed for darwin-arm64: E0425",
                                "log": [],
                                "server": null
                            }))
                        } else {
                            *inst.lock() = "boot-2".to_string();
                            Json(json!({
                                "job_id": job_id,
                                "phase": "restart",
                                "done": true,
                                "restarting": true,
                                "error": null,
                                "log": [],
                                "server": null
                            }))
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let state = DesktopHostState::new(
            tmp.path().join("userdata"),
            tmp.path().join("renderer"),
            "test-bridge-token".into(),
            Some(format!("http://127.0.0.1:{}", addr.port())),
            Some("test-token".into()),
        )
        .unwrap();

        let err = ipc::dispatch_ipc(&state, "hub:restart-local-server", &[json!(false)])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("E0425"), "unexpected error: {err}");

        fail_build.store(false, Ordering::SeqCst);
        let ok = ipc::dispatch_ipc(&state, "hub:restart-local-server", &[json!(false)])
            .await
            .unwrap();
        assert_eq!(ok, json!({ "restarted": true, "running": 0 }));
        assert_eq!(*instance_id.lock(), "boot-2");

        state.shutdown();
        srv_task.abort();
    }

    #[tokio::test]
    async fn power_suspend_toggles_flag_and_closes_pooled_quic() {
        use agentsdock_proto::quic::{QuicServer, QuicServerConfig};

        let tmp = tempfile::tempdir().unwrap();
        let state = DesktopHostState::new(
            tmp.path().join("userdata"),
            tmp.path().join("renderer"),
            "test-bridge-token".into(),
            None,
            None,
        )
        .unwrap();

        let server = std::sync::Arc::new(
            QuicServer::bind(QuicServerConfig {
                bind_addr: "127.0.0.1:0".parse().unwrap(),
                server_name: "agentsdock.local".into(),
            })
            .unwrap(),
        );
        let addr = server.local_addr().unwrap();
        let fp = server.cert_fingerprint_sha256().to_string();
        let srv_bg = server.clone();
        let srv_task = tokio::spawn(async move {
            if let Some(inc) = srv_bg.accept().await {
                if let Ok(conn) = inc.await {
                    let _ = conn.closed().await;
                }
            }
        });

        let _ = state
            .quic_client
            .connect_quic_any(&[addr], Some(fp))
            .await
            .unwrap();
        assert_eq!(state.quic_client.pooled_quic_count(), 1);
        assert!(!state.is_power_suspended());

        state.set_power_suspended(true);
        assert!(state.is_power_suspended());
        assert_eq!(state.quic_client.pooled_quic_count(), 0);

        state.set_power_suspended(false);
        assert!(!state.is_power_suspended());

        state.shutdown();
        server.close();
        srv_task.abort();
    }

    #[tokio::test]
    async fn session_ws_reconnect_advances_after_cursor_to_merged_through_seq() {
        use axum::{
            extract::{ws::Message as AxMsg, RawQuery, WebSocketUpgrade},
            routing::get,
            Router,
        };
        use parking_lot::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let seen_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let conn_count = Arc::new(AtomicUsize::new(0));
        let queries_c = Arc::clone(&seen_queries);
        let count_c = Arc::clone(&conn_count);

        let app = Router::new().route(
            "/api/sessions/:sid/events",
            get(move |RawQuery(q): RawQuery, ws: WebSocketUpgrade| {
                let queries = Arc::clone(&queries_c);
                let count = Arc::clone(&count_c);
                async move {
                    let idx = count.fetch_add(1, Ordering::SeqCst);
                    queries.lock().push(q.unwrap_or_default());
                    ws.protocols(["agentsdock-events-v1"]).on_upgrade(move |mut s| async move {
                        if idx == 0 {
                            let _ = s
                                .send(AxMsg::Text(
                                    json!({
                                        "id": "ev-1151",
                                        "seq": 1151,
                                        "merged_through_seq": 1189,
                                        "session_id": "s1",
                                        "type": "assistant_text",
                                        "delta": true,
                                        "item_id": "gemini-text-36",
                                        "text": "coalesced prefix"
                                    })
                                    .to_string(),
                                ))
                                .await;
                            // Drop immediately so subscribe_session_ws reconnects with its updated cursor.
                            let _ = s.close().await;
                        } else {
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                    })
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let state = DesktopHostState::new(
            dir.path().join("userdata"),
            dir.path().join("renderer"),
            "bridge-tok-ws".into(),
            Some(format!("http://{addr}")),
            Some("tok-ws".into()),
        )
        .unwrap();
        state.subscribe_session_ws("s1".into(), Some(1149));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < deadline && seen_queries.lock().len() < 2 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let queries = seen_queries.lock().clone();
        state.unsubscribe_session_ws("s1");
        state.shutdown();
        srv.abort();

        assert!(queries.len() >= 2, "expected initial + reconnect query, got {queries:?}");
        assert!(queries[0].contains("after=1149"), "expected initial after=1149, got {}", queries[0]);
        assert!(
            queries[1].contains("after=1189"),
            "expected reconnect after=1189 from merged_through_seq, got {}",
            queries[1]
        );
    }

    #[tokio::test]
    async fn timeline_subscribe_reconciles_large_catchup_in_one_shot_without_streaming_old_events() {
        use axum::{
            extract::{ws::Message as AxMsg, RawQuery, WebSocketUpgrade},
            routing::get,
            Json, Router,
        };
        use parking_lot::Mutex;
        use std::sync::atomic::{AtomicU64, Ordering};

        let http_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ws_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let server_latest = Arc::new(AtomicU64::new(10));

        let http_q = Arc::clone(&http_queries);
        let ws_q = Arc::clone(&ws_queries);
        let latest_for_list = Arc::clone(&server_latest);
        let latest_for_get = Arc::clone(&server_latest);

        let make_tool_events = |from: u64, to: u64| -> Vec<Value> {
            (from..=to)
                .map(|seq| {
                    if seq % 2 == 1 {
                        json!({
                            "id": format!("ev-{seq}"),
                            "seq": seq,
                            "session_id": "s1",
                            "type": "tool_started",
                            "run_id": "run-1",
                            "tool_id": format!("tool-{seq}"),
                            "tool": { "name": "exec" },
                            "ts": "2026-12-09T00:00:00Z"
                        })
                    } else {
                        json!({
                            "id": format!("ev-{seq}"),
                            "seq": seq,
                            "session_id": "s1",
                            "type": "tool_finished",
                            "run_id": "run-1",
                            "tool_id": format!("tool-{}", seq - 1),
                            "output": "ok",
                            "ts": "2026-12-09T00:00:00Z"
                        })
                    }
                })
                .collect()
        };

        let app = Router::new()
            .route(
                "/api/sessions",
                get(move || {
                    let latest = latest_for_list.load(Ordering::SeqCst);
                    async move {
                        Json(json!({
                            "sessions": [{
                                "id": "s1",
                                "title": "Long Trace Chat",
                                "backend": "claude",
                                "latest_event_seq": latest,
                                "history_revision": 0,
                                "running": true
                            }]
                        }))
                    }
                }),
            )
            .route(
                "/api/sessions/:sid",
                get(move |RawQuery(q): RawQuery| {
                    let q_str = q.unwrap_or_default();
                    http_q.lock().push(q_str.clone());
                    let latest = latest_for_get.load(Ordering::SeqCst);
                    let tail_events = if q_str.contains("tail=true") {
                        let start = latest.saturating_sub(119).max(1);
                        make_tool_events(start, latest)
                    } else {
                        make_tool_events(1, latest.min(10))
                    };
                    async move {
                        Json(json!({
                            "session": {
                                "id": "s1",
                                "title": "Long Trace Chat",
                                "backend": "claude",
                                "latest_event_seq": latest,
                                "history_revision": 0,
                                "running": true
                            },
                            "events": tail_events,
                            "queued_turns": [],
                            "files": [{ "id": "f-1", "name": "report.md" }],
                            "has_more": latest > 120,
                            "events_omitted_before": latest.saturating_sub(120),
                            "events_omitted_after": 0,
                            "latest_seq": latest,
                            "event_count": latest
                        }))
                    }
                }),
            )
            .route(
                "/api/sessions/:sid/events",
                get(move |RawQuery(q): RawQuery, ws: WebSocketUpgrade| {
                    let q_str = q.unwrap_or_default();
                    ws_q.lock().push(q_str);
                    async move {
                        ws.protocols(["agentsdock-events-v1"]).on_upgrade(|mut s| async move {
                            // Emit one genuinely new live event after the reconciled cursor.
                            let _ = s
                                .send(AxMsg::Text(
                                    json!({
                                        "id": "ev-611",
                                        "seq": 611,
                                        "session_id": "s1",
                                        "type": "assistant_text",
                                        "text": "live after catchup",
                                        "ts": "2026-12-09T00:01:00Z"
                                    })
                                    .to_string(),
                                ))
                                .await;
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        })
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let state = DesktopHostState::new(
            dir.path().join("userdata"),
            dir.path().join("renderer"),
            "bridge-tok-catchup".into(),
            Some(format!("http://{addr}")),
            Some("tok-catchup".into()),
        )
        .unwrap();

        // Initial open at seq=10, then switch away (unsubscribe).
        let _ = ipc::dispatch_ipc(&state, "timeline:open", &[json!("s1")]).await.unwrap();
        let _ = ipc::dispatch_ipc(&state, "timeline:unsubscribe", &[json!("s1")]).await.unwrap();

        // Advance server by 600 tool-call events while chat is unsubscribed, refresh session list.
        server_latest.store(610, Ordering::SeqCst);
        let _ = ipc::dispatch_ipc(&state, "sessions:list", &[]).await.unwrap();
        http_queries.lock().clear();
        ws_queries.lock().clear();

        let mut rx = state.event_tx.subscribe();
        let _ = ipc::dispatch_ipc(&state, "timeline:subscribe", &[json!("s1"), json!(10)])
            .await
            .unwrap();

        let mut timeline_updates = Vec::new();
        let mut streamed_events = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(env)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
                if env.name == "server:timeline" {
                    timeline_updates.push(env.payload);
                } else if env.name == "server:event" {
                    let done = env.payload["event"]["seq"].as_u64() == Some(611);
                    streamed_events.push(env.payload);
                    if done {
                        break;
                    }
                }
            }
        }

        let got_http = http_queries.lock().clone();
        let got_ws = ws_queries.lock().clone();
        state.unsubscribe_session_ws("s1");
        state.shutdown();
        srv.abort();

        assert_eq!(got_http.len(), 1, "overflow reopen must issue 1 direct tail request, got {got_http:?}");
        assert!(got_http[0].contains("tail=true"), "expected direct tail=true, got {}", got_http[0]);
        assert_eq!(timeline_updates.len(), 1, "expected one atomic server:timeline update");
        assert_eq!(timeline_updates[0]["mode"], "replace");
        assert_eq!(timeline_updates[0]["authoritative"], true);
        assert_eq!(timeline_updates[0]["snapshot"]["latest_seq"], 610);
        assert_eq!(got_ws.len(), 1, "expected 1 WS connection after HTTP reconcile, got {got_ws:?}");
        assert!(got_ws[0].contains("after=610"), "WS must connect at reconciled cursor 610, got {}", got_ws[0]);
        assert_eq!(
            streamed_events.len(),
            1,
            "must emit ZERO historical server:event frames (only live seq=611), got {streamed_events:?}"
        );
        assert_eq!(streamed_events[0]["event"]["seq"], 611);
    }

    #[tokio::test]
    async fn timeline_subscribe_reconciles_moderate_delta_and_reconnect_in_one_shot() {
        use axum::{
            extract::{ws::Message as AxMsg, RawQuery, WebSocketUpgrade},
            routing::get,
            Json, Router,
        };
        use parking_lot::Mutex;
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

        let http_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ws_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let server_latest = Arc::new(AtomicU64::new(110));
        let ws_count = Arc::new(AtomicUsize::new(0));

        let http_q = Arc::clone(&http_queries);
        let ws_q = Arc::clone(&ws_queries);
        let latest_for_get = Arc::clone(&server_latest);
        let latest_for_ws = Arc::clone(&server_latest);
        let ws_count_c = Arc::clone(&ws_count);

        let app = Router::new()
            .route(
                "/api/sessions/:sid",
                get(move |RawQuery(q): RawQuery| {
                    let q_str = q.unwrap_or_default();
                    http_q.lock().push(q_str.clone());
                    let latest = latest_for_get.load(Ordering::SeqCst);
                    let after_param: u64 = q_str
                        .split('&')
                        .find_map(|p| p.strip_prefix("after="))
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    let events: Vec<Value> = ((after_param + 1)..=latest)
                        .map(|seq| {
                            json!({
                                "id": format!("ev-{seq}"),
                                "seq": seq,
                                "session_id": "s1",
                                "type": if seq % 2 == 1 { "tool_started" } else { "tool_finished" },
                                "run_id": "run-1",
                                "tool_id": format!("t-{}", (seq + 1) / 2),
                                "ts": "2026-12-09T00:00:00Z"
                            })
                        })
                        .collect();
                    async move {
                        Json(json!({
                            "session": {
                                "id": "s1",
                                "title": "Delta Chat",
                                "backend": "claude",
                                "latest_event_seq": latest,
                                "history_revision": 0,
                                "running": false
                            },
                            "events": events,
                            "queued_turns": [],
                            "has_more": false,
                            "events_omitted_before": 0,
                            "events_omitted_after": 0,
                            "latest_seq": latest,
                            "event_count": latest
                        }))
                    }
                }),
            )
            .route(
                "/api/sessions/:sid/events",
                get(move |RawQuery(q): RawQuery, ws: WebSocketUpgrade| {
                    let q_str = q.unwrap_or_default();
                    ws_q.lock().push(q_str);
                    let idx = ws_count_c.fetch_add(1, Ordering::SeqCst);
                    let latest_ws = Arc::clone(&latest_for_ws);
                    async move {
                        ws.protocols(["agentsdock-events-v1"]).on_upgrade(move |mut s| async move {
                            if idx == 0 {
                                // Simulate sleep/disconnect while 150 more events happen on the server.
                                latest_ws.store(260, Ordering::SeqCst);
                                let _ = s.close().await;
                            } else {
                                let _ = s
                                    .send(AxMsg::Text(
                                        json!({
                                            "id": "ev-261",
                                            "seq": 261,
                                            "session_id": "s1",
                                            "type": "assistant_text",
                                            "text": "after reconnect",
                                            "ts": "2026-12-09T00:02:00Z"
                                        })
                                        .to_string(),
                                    ))
                                    .await;
                                tokio::time::sleep(Duration::from_secs(5)).await;
                            }
                        })
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let state = DesktopHostState::new(
            dir.path().join("userdata"),
            dir.path().join("renderer"),
            "bridge-tok-delta".into(),
            Some(format!("http://{addr}")),
            Some("tok-delta".into()),
        )
        .unwrap();

        let mut rx = state.event_tx.subscribe();
        let _ = ipc::dispatch_ipc(&state, "timeline:subscribe", &[json!("s1"), json!(10)])
            .await
            .unwrap();

        let mut timeline_updates = Vec::new();
        let mut streamed_events = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(env)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
                if env.name == "server:timeline" {
                    timeline_updates.push(env.payload);
                } else if env.name == "server:event" {
                    let done = env.payload["event"]["seq"].as_u64() == Some(261);
                    streamed_events.push(env.payload);
                    if done {
                        break;
                    }
                }
            }
        }

        let got_http = http_queries.lock().clone();
        let got_ws = ws_queries.lock().clone();
        state.unsubscribe_session_ws("s1");
        state.shutdown();
        srv.abort();

        assert_eq!(got_http.len(), 2, "expected initial delta + reconnect delta HTTP calls, got {got_http:?}");
        assert!(got_http[0].contains("after=10") && got_http[0].contains("tail=false"), "got {}", got_http[0]);
        assert!(got_http[1].contains("after=110") && got_http[1].contains("tail=false"), "got {}", got_http[1]);
        assert_eq!(timeline_updates.len(), 2, "expected 2 atomic merge updates (initial + reconnect)");
        assert_eq!(timeline_updates[0]["mode"], "merge");
        assert_eq!(timeline_updates[0]["snapshot"]["latest_seq"], 110);
        assert_eq!(timeline_updates[0]["snapshot"]["events"].as_array().map(Vec::len), Some(100));
        assert_eq!(timeline_updates[1]["mode"], "merge");
        assert_eq!(timeline_updates[1]["snapshot"]["latest_seq"], 260);
        assert_eq!(timeline_updates[1]["snapshot"]["events"].as_array().map(Vec::len), Some(150));
        assert!(got_ws.len() >= 2, "expected 2 WS connects, got {got_ws:?}");
        assert!(got_ws[0].contains("after=110"), "initial WS must start at 110, got {}", got_ws[0]);
        assert!(got_ws[1].contains("after=260"), "reconnect WS must start at 260, got {}", got_ws[1]);
        assert_eq!(streamed_events.len(), 1, "only live seq=261 should arrive via server:event");
        assert_eq!(streamed_events[0]["event"]["seq"], 261);
    }

    #[tokio::test]
    async fn desktop_host_e2e_real_server_stale_reopen_jumps_in_one_shot() {
        let srv_dir = tempfile::tempdir().unwrap();
        let server = RunningServer::start(agentsdock_server_rs::ServerOptions {
            bind_http: "127.0.0.1:0".parse().unwrap(),
            bind_quic: "127.0.0.1:0".parse().unwrap(),
            state_dir: srv_dir.path().to_path_buf(),
            auth_token: "live-catchup-token".to_string(),
            server_name: "Catchup Hub".to_string(),
        })
        .await
        .unwrap();

        let data_dir = tempfile::tempdir().unwrap();
        let ren_dir = tempfile::tempdir().unwrap();
        std::fs::write(ren_dir.path().join("index.html"), "<!doctype html><html><body>OK</body></html>").unwrap();

        let (port, bridge_token, state, tx) = start_async(
            data_dir.path().to_path_buf(),
            ren_dir.path().to_path_buf(),
            Some(format!("http://{}", server.http_addr)),
            Some("live-catchup-token".to_string()),
        )
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let base = format!("http://127.0.0.1:{port}");
        let ipc_call = |channel: &'static str, args: Value| {
            let client = client.clone();
            let base = base.clone();
            let tok = bridge_token.clone();
            async move {
                client
                    .post(format!("{base}/__bridge/ipc"))
                    .header("X-AgentsDock-Bridge-Token", &tok)
                    .json(&json!({ "channel": channel, "args": args }))
                    .send()
                    .await
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap()
            }
        };

        assert_eq!(ipc_call("app:bootstrap", json!([])).await["ok"], true);
        let created = ipc_call(
            "sessions:create",
            json!([{ "title": "Real Stale Trace", "backend": "claude", "cwd": srv_dir.path().to_string_lossy() }]),
        )
        .await;
        assert_eq!(created["ok"], true);
        let sid = created["result"]["id"].as_str().unwrap().to_string();

        // Seed 4 initial events and open + unsubscribe so the chat is cached at seq=4.
        let append_ev = |ev: Value| {
            let parsed: agentsdock_proto::Event = serde_json::from_value(ev).unwrap();
            server.store.append_event(&sid, parsed, 0).unwrap();
        };
        append_ev(json!({ "type": "turn_started", "run_id": "run-1", "prompt": "Start" }));
        append_ev(json!({ "type": "reasoning_summary", "run_id": "run-1", "text": "Checking files" }));
        append_ev(json!({ "type": "tool_started", "run_id": "run-1", "tool_id": "t0", "tool": { "name": "exec" } }));
        append_ev(json!({ "type": "tool_finished", "run_id": "run-1", "tool_id": "t0", "output": "ok" }));

        let open = ipc_call("timeline:open", json!([sid])).await;
        assert_eq!(open["ok"], true);
        assert_eq!(open["result"]["latest_seq"], 4);
        assert_eq!(ipc_call("timeline:unsubscribe", json!([sid])).await["ok"], true);

        // Append 100 real tool calls (200 events: seq=5..204) directly into the real RunningServer store.
        for i in 1..=100u64 {
            append_ev(json!({ "type": "tool_started", "run_id": "run-1", "tool_id": format!("t{i}"), "tool": { "name": "exec" } }));
            append_ev(json!({ "type": "tool_finished", "run_id": "run-1", "tool_id": format!("t{i}"), "output": format!("ok {i}") }));
        }
        assert_eq!(ipc_call("sessions:list", json!([])).await["ok"], true);

        // Subscribe to real SSE bridge and invoke real timeline:subscribe(sid, 4).
        let mut rx = state.event_tx.subscribe();
        assert_eq!(ipc_call("timeline:subscribe", json!([sid, 4])).await["ok"], true);

        let mut mod_timelines = Vec::new();
        let mut mod_events = Vec::new();
        let mut live_seen = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(env)) = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await {
                if env.name == "server:timeline" && env.payload["sessionId"] == sid {
                    mod_timelines.push(env.payload);
                } else if env.name == "server:event" && env.payload["event"]["session_id"] == sid {
                    mod_events.push(env.payload);
                } else if env.name == "server:sync" && env.payload["sessionId"] == sid && env.payload["state"] == "live" {
                    live_seen = true;
                    break;
                }
            }
        }
        assert!(live_seen, "expected server:sync live after one-shot moderate catchup");
        assert_eq!(mod_timelines.len(), 1, "expected exactly 1 server:timeline merge for 200 events");
        assert_eq!(mod_timelines[0]["mode"], "merge");
        assert_eq!(mod_timelines[0]["snapshot"]["latest_seq"], 204);
        assert_eq!(mod_timelines[0]["snapshot"]["events"].as_array().map(Vec::len), Some(200));
        assert_eq!(mod_events.len(), 0, "must emit ZERO historical server:event frames for seq 5..204");

        // Now verify a genuinely new live event (seq=205) still arrives immediately over WS!
        append_ev(json!({ "type": "assistant_text", "run_id": "run-1", "text": "all done" }));
        let mut got_live_205 = false;
        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline2 {
            if let Ok(Ok(env)) = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await {
                if env.name == "server:event" && env.payload["event"]["seq"].as_u64() == Some(205) {
                    got_live_205 = true;
                    break;
                }
            }
        }
        assert!(got_live_205, "live event seq=205 must stream immediately after catchup");

        // Unsubscribe again, add 300 more tool calls (600 events: seq=206..805, overflow > 480),
        // and confirm one-shot authoritative tail replace with ZERO historical server:event frames!
        assert_eq!(ipc_call("timeline:unsubscribe", json!([sid])).await["ok"], true);
        for i in 101..=400u64 {
            append_ev(json!({ "type": "tool_started", "run_id": "run-1", "tool_id": format!("t{i}"), "tool": { "name": "exec" } }));
            append_ev(json!({ "type": "tool_finished", "run_id": "run-1", "tool_id": format!("t{i}"), "output": format!("ok {i}") }));
        }
        assert_eq!(ipc_call("sessions:list", json!([])).await["ok"], true);
        let mut rx2 = state.event_tx.subscribe();
        assert_eq!(ipc_call("timeline:subscribe", json!([sid, 205])).await["ok"], true);

        let mut ovf_timelines = Vec::new();
        let mut ovf_events = Vec::new();
        let mut live_seen2 = false;
        let deadline3 = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline3 {
            if let Ok(Ok(env)) = tokio::time::timeout(Duration::from_millis(150), rx2.recv()).await {
                if env.name == "server:timeline" && env.payload["sessionId"] == sid {
                    ovf_timelines.push(env.payload);
                } else if env.name == "server:event" && env.payload["event"]["session_id"] == sid {
                    ovf_events.push(env.payload);
                } else if env.name == "server:sync" && env.payload["sessionId"] == sid && env.payload["state"] == "live" {
                    live_seen2 = true;
                    break;
                }
            }
        }
        assert!(live_seen2, "expected server:sync live after one-shot overflow catchup");
        assert_eq!(ovf_timelines.len(), 1, "expected exactly 1 server:timeline replace for 600 events");
        assert_eq!(ovf_timelines[0]["mode"], "replace");
        assert_eq!(ovf_timelines[0]["authoritative"], true);
        assert_eq!(ovf_timelines[0]["snapshot"]["latest_seq"], 805);
        assert_eq!(ovf_events.len(), 0, "must emit ZERO historical server:event frames for seq 206..805");

        state.shutdown();
        let _ = tx.send(());
        server.shutdown();
    }

    #[tokio::test]
    async fn mirror_mode_isolates_profiles_reconciles_remotes_guards_local_actions_and_cleans_up_on_stop() {
        use axum::http::HeaderMap;
        use std::sync::atomic::AtomicUsize;

        let local_app = Router::new()
            .route("/api/health", get(|| async {
                Json(json!({ "ok": true, "server_identity": "ident-mac-b", "server_version": "2.0.0" }))
            }))
            .route("/api/admin/remote-servers", get(|| async {
                Json(json!({
                    "servers": [{
                        "id": "mac-b-rem",
                        "name": "MacB GPU",
                        "ssh_host": "macb@gpu",
                        "proxy_path": "/api/remote/mac-b-rem",
                        "hidden": false
                    }]
                }))
            }))
            .route("/api/sessions", get(|| async { Json(json!({ "sessions": [] })) }))
            .route("/api/jobs", get(|| async { Json(json!({ "jobs": [] })) }))
            .route("/api/folders/order", get(|| async { Json(json!({ "order": [], "shared": false })) }))
            .route("/api/runtime/catalog", get(|| async { Json(json!({ "backends": {} })) }));
        let local_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = local_l.local_addr().unwrap();
        let local_task = tokio::spawn(async move { let _ = axum::serve(local_l, local_app).await; });

        let mac_a_health_tokens = Arc::new(Mutex::new(Vec::<String>::new()));
        let mac_a_health_tokens_c = Arc::clone(&mac_a_health_tokens);
        let mac_a_remotes_hits = Arc::new(AtomicUsize::new(0));
        let mac_a_remotes_hits_c = Arc::clone(&mac_a_remotes_hits);
        let mac_a_app = Router::new()
            .route("/api/health", get(move |headers: HeaderMap| {
                let toks = Arc::clone(&mac_a_health_tokens_c);
                async move {
                    let x_tok = headers.get("x-agentsdock-token").and_then(|v| v.to_str().ok()).unwrap_or("");
                    let bearer = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.strip_prefix("Bearer "))
                        .unwrap_or("");
                    let tok = if !x_tok.is_empty() { x_tok } else { bearer }.to_string();
                    toks.lock().push(tok.clone());
                    if tok != "mac-a-secret-tok" {
                        return (StatusCode::UNAUTHORIZED, Json(json!({ "detail": "bad token" }))).into_response();
                    }
                    (StatusCode::OK, Json(json!({ "ok": true, "server_identity": "ident-mac-a", "server_version": "2.0.0" }))).into_response()
                }
            }))
            .route("/api/admin/remote-servers", get(move |headers: HeaderMap| {
                let hits = Arc::clone(&mac_a_remotes_hits_c);
                async move {
                    let tok = headers.get("x-agentsdock-token").and_then(|v| v.to_str().ok()).unwrap_or("");
                    if tok != "mac-a-secret-tok" {
                        return (StatusCode::UNAUTHORIZED, Json(json!({ "detail": "unauthorized" }))).into_response();
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::OK, Json(json!({
                        "servers": [
                            { "id": "rem-a2", "name": "OCI Second", "ssh_host": "oci@pod2", "proxy_path": "/api/remote/rem-a2", "hidden": false },
                            { "id": "rem-a1", "name": "OCI First", "ssh_host": "oci@pod1", "proxy_path": "/api/remote/rem-a1", "hidden": true }
                        ]
                    }))).into_response()
                }
            }))
            .route("/api/sessions", get(|| async { Json(json!({ "sessions": [] })) }))
            .route("/api/jobs", get(|| async { Json(json!({ "jobs": [] })) }))
            .route("/api/folders/order", get(|| async { Json(json!({ "order": [], "shared": false })) }))
            .route("/api/runtime/catalog", get(|| async { Json(json!({ "backends": {} })) }));
        let mac_a_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mac_a_addr = mac_a_l.local_addr().unwrap();
        let mac_a_task = tokio::spawn(async move { let _ = axum::serve(mac_a_l, mac_a_app).await; });

        let dir = tempfile::tempdir().unwrap();
        let user_dir = dir.path().join("user");
        let ren_dir = dir.path().join("ren");
        std::fs::create_dir_all(&ren_dir).unwrap();
        std::fs::write(ren_dir.join("index.html"), "<html></html>").unwrap();

        let make_http = || {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .resolve("mac-a.tailnet.ts.net", mac_a_addr)
                .build()
                .unwrap()
        };

        let local_url = format!("http://127.0.0.1:{}", local_addr.port());
        let mac_a_url = format!("http://mac-a.tailnet.ts.net:{}", mac_a_addr.port());

        let state = DesktopHostState::new_with_http(
            user_dir.clone(),
            ren_dir.clone(),
            "btok-iso".into(),
            Some(local_url.clone()),
            Some("mac-b-own-tok".into()),
            make_http(),
        )
        .unwrap();

        // Bootstrap Mac B on its own server -> discovers Mac B's own remote server.
        let boot_b = ipc::dispatch_ipc(&state, "app:bootstrap", &[]).await.unwrap();
        let own_profiles = boot_b["profiles"].as_array().unwrap();
        assert_eq!(own_profiles.len(), 2);
        assert_eq!(own_profiles[0]["serverUrl"], local_url);
        assert_eq!(own_profiles[1]["name"], "MacB GPU");
        let own_active_id = state.active_profile_id();

        // 1. hub:check-mirror validates without mutating state.
        let checked = ipc::dispatch_ipc(
            &state,
            "hub:check-mirror",
            &[json!({ "hubUrl": mac_a_url, "accessToken": "mac-a-secret-tok" })],
        )
        .await
        .unwrap();
        assert_eq!(checked["hubUrl"], mac_a_url);
        assert_eq!(checked["serverIdentity"], "ident-mac-a");
        assert_eq!(checked["sshHost"], "mac-a.tailnet.ts.net");
        assert!(state.mirror_hub_url().is_none(), "hub:check-mirror must not persist mirror state");

        // 2. hub:start-mirror switches to isolated mirror set with Mac A (`local`) + Mac A's remotes ONLY.
        let _ = ipc::dispatch_ipc(
            &state,
            "hub:start-mirror",
            &[json!({ "hubUrl": mac_a_url, "accessToken": "mac-a-secret-tok" }), json!(true)],
        )
        .await
        .unwrap();
        let mirrored_profiles = state.public_profiles();
        assert_eq!(mirrored_profiles.len(), 3, "expected Mac A local + 2 Mac A remotes, not Mac B servers");
        assert_eq!(mirrored_profiles[0]["name"], "local");
        assert_eq!(mirrored_profiles[0]["serverUrl"], mac_a_url);
        assert_eq!(mirrored_profiles[0]["sshHost"], "mac-a.tailnet.ts.net");
        assert_eq!(mirrored_profiles[1]["name"], "OCI Second");
        assert_eq!(mirrored_profiles[2]["name"], "OCI First");
        assert_eq!(mirrored_profiles[2]["hidden"], true);
        assert!(
            mirrored_profiles.iter().all(|p| p["serverUrl"].as_str().unwrap().starts_with(&mac_a_url)),
            "Mac B's own profiles must NOT appear while mirroring: {mirrored_profiles:?}"
        );

        // 3. Reopening a fresh DesktopHostState (simulated relaunch) keeps strict isolation and reconciles remotes.
        state.shutdown();
        let reopened = DesktopHostState::new_with_http(
            user_dir.clone(),
            ren_dir.clone(),
            "btok-iso-2".into(),
            None,
            None,
            make_http(),
        )
        .unwrap();
        assert_eq!(reopened.mirror_hub_url().as_deref(), Some(mac_a_url.as_str()));
        let boot_a = ipc::dispatch_ipc(&reopened, "app:bootstrap", &[]).await.unwrap();
        assert_eq!(boot_a["health"]["ok"], true);
        assert_eq!(boot_a["settings"]["mirrorHubUrl"], mac_a_url);
        assert_eq!(boot_a["profiles"].as_array().unwrap().len(), 3);
        assert_eq!(ipc::dispatch_ipc(&reopened, "hub:pairing-url", &[]).await.unwrap(), json!(mac_a_url));

        // 4. Mirror-mode security & isolation guards.
        assert_eq!(ipc::dispatch_ipc(&reopened, "hub:local-token-files", &[]).await.unwrap(), json!([]));
        mac_a_health_tokens.lock().clear();
        assert_eq!(ipc::dispatch_ipc(&reopened, "hub:adopt-local-token", &[]).await.unwrap(), json!(false));
        assert!(
            mac_a_health_tokens.lock().is_empty(),
            "must never probe mirrored hub with Mac B's local token files"
        );
        assert!(ipc::dispatch_ipc(&reopened, "hub:start-local-server", &[]).await.is_err());
        assert!(ipc::dispatch_ipc(&reopened, "server-setup:run", &[]).await.is_err());
        assert!(
            ipc::dispatch_ipc(
                &reopened,
                "hub:check-mirror",
                &[json!({ "hubUrl": mac_a_url, "accessToken": "mac-a-secret-tok" })],
            )
            .await
            .is_err(),
            "starting a second mirror while already mirroring must be rejected"
        );

        // 5. hub:stop-mirror wipes Mac A + all of Mac A's remote profiles & tokens from disk and restores Mac B.
        let _ = ipc::dispatch_ipc(&reopened, "hub:stop-mirror", &[json!(true)]).await.unwrap();
        assert!(reopened.mirror_hub_url().is_none());
        assert_eq!(reopened.active_profile_id(), own_active_id);
        let restored = reopened.public_profiles();
        assert_eq!(restored.len(), 2);
        assert_eq!(restored[0]["serverUrl"], local_url);
        assert_eq!(restored[1]["name"], "MacB GPU");
        let raw_on_disk = std::fs::read_to_string(user_dir.join("profiles.json")).unwrap();
        assert!(!raw_on_disk.contains("mac-a-secret-tok"), "mirrored hub token must be deleted on stopMirror");
        assert!(!raw_on_disk.contains("mac-a.tailnet.ts.net"), "mirrored hub and its remotes must be deleted on stopMirror");
        assert!(mac_a_remotes_hits.load(Ordering::SeqCst) >= 2);

        // 6. Legacy flat profiles.json migration splits mirror profiles out from own profiles on load.
        reopened.shutdown();
        let legacy_json = json!({
            "active_profile_id": "mirror-hub",
            "mirror_hub_url": mac_a_url,
            "mirror_origin_profile_id": own_active_id,
            "profiles": [
                { "id": own_active_id, "name": "Local Hub", "serverUrl": local_url, "accessToken": "mac-b-own-tok", "serverSetupComplete": true },
                { "id": "mirror-hub", "name": "Mirrored Hub", "serverUrl": mac_a_url, "accessToken": "mac-a-secret-tok", "serverSetupComplete": true },
                { "id": "remote-rem-a2", "name": "OCI Second", "serverUrl": format!("{mac_a_url}/api/remote/rem-a2"), "accessToken": "mac-a-secret-tok", "serverSetupComplete": true }
            ]
        });
        std::fs::write(user_dir.join("profiles.json"), serde_json::to_vec_pretty(&legacy_json).unwrap()).unwrap();
        let migrated = DesktopHostState::new_with_http(
            user_dir.clone(),
            ren_dir.clone(),
            "btok-mig".into(),
            None,
            None,
            make_http(),
        )
        .unwrap();
        assert_eq!(migrated.mirror_hub_url().as_deref(), Some(mac_a_url.as_str()));
        assert_eq!(migrated.all_profiles().len(), 2, "legacy flat mirror must hide Mac B's local profile");
        assert_eq!(migrated.all_profiles()[0].name, "local");
        let _ = ipc::dispatch_ipc(&migrated, "hub:stop-mirror", &[json!(true)]).await.unwrap();
        assert_eq!(migrated.all_profiles().len(), 1);
        assert_eq!(migrated.all_profiles()[0].server_url, local_url);

        migrated.shutdown();
        local_task.abort();
        mac_a_task.abort();
    }

    #[tokio::test]
    async fn agent_dm_ipc_scope_409_queue_update_inbox_contracts_and_no_proxy() {
        use axum::extract::Query as AxumQuery;
        use axum::routing::{delete, patch};

        let captured_queue_bodies: Arc<parking_lot::Mutex<Vec<Value>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let q_cap = captured_queue_bodies.clone();
        let slow_gate = Arc::new(tokio::sync::Notify::new());
        let slow_entered = Arc::new(tokio::sync::Notify::new());
        let gate_ref = slow_gate.clone();
        let entered_ref = slow_entered.clone();

        let valid_sha = "a".repeat(64);
        let valid_sha_for_inbox = valid_sha.clone();

        let app = Router::new()
            .route(
                "/api/sessions/:sid",
                patch(|AxumPath(sid): AxumPath<String>, Json(body): Json<Value>| async move {
                    Json(json!({ "session": { "id": sid, "title": body["title"] } }))
                }),
            )
            .route(
                "/api/sessions/:sid/agent-handoff-routes",
                get({
                    let gate = gate_ref.clone();
                    let entered = entered_ref.clone();
                    move |AxumPath(sid): AxumPath<String>| {
                        let gate = gate.clone();
                        let entered = entered.clone();
                        async move {
                            if sid == "slow" {
                                entered.notify_one();
                                gate.notified().await;
                            }
                            Json(json!({ "routes": [] }))
                        }
                    }
                }),
            )
            .route(
                "/api/sessions/:sid/agent-handoff-routes/:rid",
                patch(|AxumPath((_sid, rid)): AxumPath<(String, String)>| async move {
                    match rid.as_str() {
                        "rev-str" => (
                            StatusCode::CONFLICT,
                            Json(json!({ "detail": "route revision conflict" })),
                        )
                            .into_response(),
                        "rev-obj" => (
                            StatusCode::CONFLICT,
                            Json(json!({ "detail": { "code": "route_revision_conflict", "message": "stale" } })),
                        )
                            .into_response(),
                        "other-409" => (
                            StatusCode::CONFLICT,
                            Json(json!({ "detail": "The target chat is archived." })),
                        )
                            .into_response(),
                        _ => Json(json!({ "route": { "id": rid } })).into_response(),
                    }
                })
                .delete(|AxumPath((_sid, rid)): AxumPath<(String, String)>| async move {
                    if rid == "other-409" {
                        (
                            StatusCode::CONFLICT,
                            Json(json!({ "detail": { "code": "chat_archived", "message": "archived" } })),
                        )
                            .into_response()
                    } else if rid == "rev-str" {
                        (
                            StatusCode::CONFLICT,
                            Json(json!({ "detail": "route revision conflict" })),
                        )
                            .into_response()
                    } else {
                        Json(json!({ "deleted": true, "route_id": rid })).into_response()
                    }
                }),
            )
            .route(
                "/api/sessions/:sid/agent-team-mail-routes/:rid",
                delete(|AxumPath((_sid, rid)): AxumPath<(String, String)>| async move {
                    if rid == "other-409" {
                        (
                            StatusCode::CONFLICT,
                            Json(json!({ "detail": "cannot revoke while locked" })),
                        )
                            .into_response()
                    } else {
                        (
                            StatusCode::CONFLICT,
                            Json(json!({ "detail": "route revision conflict" })),
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/api/sessions/:sid/queue/:qid",
                patch(move |Json(body): Json<Value>| {
                    let cap = q_cap.clone();
                    async move {
                        cap.lock().push(body);
                        Json(json!({ "ok": true, "queued_turn": { "queued_id": "q1" } }))
                    }
                }),
            )
            .route(
                "/api/sessions/:sid/inbox",
                get(move |AxumPath(sid): AxumPath<String>, AxumQuery(_q): AxumQuery<HashMap<String, String>>| {
                    let sha = valid_sha_for_inbox.clone();
                    async move {
                        match sid.as_str() {
                            "s_ok" => Json(json!({
                                "session_id": "s_ok",
                                "messages": [{
                                    "message_id": "m1",
                                    "source_session_id": "s_src",
                                    "source_title": "Source",
                                    "target_session_id": "s_ok",
                                    "conversation_id": "conv_1",
                                    "conversation_mode": "async_route_v1",
                                    "delivery_mode": "mailbox",
                                    "state": "unread",
                                    "body": "Hello",
                                    "body_chars": 5,
                                    "message_revision": 0,
                                    "body_sha256": sha,
                                    "created_at": "2026-12-09T00:00:00Z",
                                    "received_at": "2026-12-09T00:00:01Z",
                                    "read_at": null,
                                    "reply_to_message_id": null
                                }],
                                "senders": [{
                                    "source_session_id": "s_src",
                                    "source_title": "Source",
                                    "unread_count": 1
                                }],
                                "has_more": false,
                                "next_cursor": null
                            })),
                            "s_bad_cursor" => Json(json!({
                                "session_id": "s_bad_cursor",
                                "messages": [],
                                "senders": [],
                                "has_more": true,
                                "next_cursor": null
                            })),
                            _ => Json(json!({
                                "session_id": "wrong_session",
                                "messages": [],
                                "senders": [],
                                "has_more": false,
                                "next_cursor": null
                            })),
                        }
                    }
                }),
            )
            .route(
                "/api/sessions/:sid/inbox/:mid",
                delete(|AxumPath((sid, mid)): AxumPath<(String, String)>| async move {
                    if mid == "m_bad" {
                        Json(json!({ "ok": true, "session_id": sid, "message_id": mid, "state": "unread" }))
                    } else {
                        Json(json!({ "ok": true, "session_id": sid, "message_id": mid, "state": "deleted" }))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let state = DesktopHostState::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            "bridge-tok".into(),
            Some(format!("http://{addr}")),
            Some("tok".into()),
        )
        .unwrap();
        let _ = state
            .upsert_profile(
                Some("local-dm"),
                &json!({
                    "name": "Local",
                    "serverUrl": format!("http://{addr}"),
                    "accessToken": "tok",
                    "serverIdentity": "srv-ident-1"
                }),
                true,
            )
            .unwrap();
        let pid = state.active_profile_id();
        assert_eq!(pid, "local-dm");
        let _ = state
            .upsert_profile(
                Some("other-prof"),
                &json!({
                    "name": "Other",
                    "serverUrl": format!("http://{addr}"),
                    "accessToken": "tok",
                    "serverIdentity": "srv-ident-2"
                }),
                false,
            )
            .unwrap();
        let gen = state.profile_generation();
        let valid_scope = json!({
            "profileId": pid,
            "profileGeneration": gen,
            "serverIdentity": "srv-ident-1"
        });

        // 1. Scope enforcement: wrong profileId / generation / serverIdentity rejected; valid scope accepted.
        assert!(ipc::dispatch_ipc(
            &state,
            "sessions:update",
            &[json!("s1"), json!({ "title": "New" }), json!({ "profileId": "other-prof", "profileGeneration": gen, "serverIdentity": "srv-ident-2" })]
        )
        .await
        .is_err());
        assert!(ipc::dispatch_ipc(
            &state,
            "agent-routes:list",
            &[json!({ "profileId": pid, "profileGeneration": gen + 99, "serverIdentity": "srv-ident-1" }), json!("s1")]
        )
        .await
        .is_err());
        assert!(ipc::dispatch_ipc(
            &state,
            "agent-routes:list",
            &[json!({ "profileId": pid, "profileGeneration": gen, "serverIdentity": "wrong-ident" }), json!("s1")]
        )
        .await
        .is_err());
        let updated_sess = ipc::dispatch_ipc(
            &state,
            "sessions:update",
            &[json!("s1"), json!({ "title": "Renamed" }), valid_scope.clone()],
        )
        .await
        .unwrap();
        assert_eq!(updated_sess["title"], "Renamed");

        // 2. 409 classification: only route revision conflicts return {status: revision_conflict}.
        assert_eq!(
            ipc::dispatch_ipc(&state, "agent-routes:update", &[valid_scope.clone(), json!("s1"), json!("rev-str"), json!({})])
                .await
                .unwrap(),
            json!({ "status": "revision_conflict" })
        );
        assert_eq!(
            ipc::dispatch_ipc(&state, "agent-routes:update", &[valid_scope.clone(), json!("s1"), json!("rev-obj"), json!({})])
                .await
                .unwrap(),
            json!({ "status": "revision_conflict" })
        );
        let non_rev_upd = ipc::dispatch_ipc(&state, "agent-routes:update", &[valid_scope.clone(), json!("s1"), json!("other-409"), json!({})])
            .await
            .unwrap_err();
        assert!(non_rev_upd.to_string().contains("archived"));
        let non_rev_del = ipc::dispatch_ipc(&state, "agent-routes:remove", &[valid_scope.clone(), json!("s1"), json!("other-409"), json!("1")])
            .await
            .unwrap_err();
        assert!(non_rev_del.to_string().contains("archived"));
        assert_eq!(
            ipc::dispatch_ipc(&state, "agent-team-mail-routes:remove", &[valid_scope.clone(), json!("s1"), json!("rev-str"), json!("1")])
                .await
                .unwrap(),
            json!({ "status": "revision_conflict" })
        );
        let non_rev_tm = ipc::dispatch_ipc(&state, "agent-team-mail-routes:remove", &[valid_scope.clone(), json!("s1"), json!("other-409"), json!("1")])
            .await
            .unwrap_err();
        assert!(non_rev_tm.to_string().contains("locked"));

        // 3. queue:update omits null optionals, rejects secure_peer, and returns Bool(true).
        let sp_err = ipc::dispatch_ipc(
            &state,
            "queue:update",
            &[
                json!("s1"),
                json!("q1"),
                json!("Send remote"),
                json!([{ "session_id": "s2", "target_kind": "secure_peer" }]),
            ],
        )
        .await
        .unwrap_err();
        assert!(sp_err.to_string().contains("Remote agent routes cannot be used"));

        let q_res = ipc::dispatch_ipc(
            &state,
            "queue:update",
            &[
                json!("s1"),
                json!("q1"),
                json!("Updated prompt"),
                Value::Null,
                json!(["chat_mailbox_v1"]),
                Value::Null,
                json!(2),
            ],
        )
        .await
        .unwrap();
        assert_eq!(q_res, Value::Bool(true));
        let sent_body = captured_queue_bodies.lock().last().cloned().unwrap();
        assert_eq!(sent_body["prompt"], "Updated prompt");
        assert!(sent_body.get("chat_references").is_none());
        assert_eq!(sent_body["client_capabilities"], json!(["chat_mailbox_v1"]));
        assert!(sent_body.get("team_references").is_none());
        assert_eq!(sent_body["expected_message_revision"], 2);

        // 4. chat-inbox:list & chat-inbox:remove contract validation.
        let inbox_ok = ipc::dispatch_ipc(
            &state,
            "chat-inbox:list",
            &[valid_scope.clone(), json!("s_ok"), Value::Null, json!(10)],
        )
        .await
        .unwrap();
        assert_eq!(inbox_ok["session_id"], "s_ok");
        assert_eq!(inbox_ok["messages"].as_array().unwrap().len(), 1);
        assert!(ipc::dispatch_ipc(
            &state,
            "chat-inbox:list",
            &[valid_scope.clone(), json!("s_ok"), json!("bad_cursor"), json!(10)],
        )
        .await
        .is_err());
        assert!(ipc::dispatch_ipc(
            &state,
            "chat-inbox:list",
            &[valid_scope.clone(), json!("s_ok"), Value::Null, json!(99)],
        )
        .await
        .is_err());
        assert!(ipc::dispatch_ipc(
            &state,
            "chat-inbox:list",
            &[valid_scope.clone(), json!("s_bad_cursor"), Value::Null, json!(10)],
        )
        .await
        .is_err());
        assert!(ipc::dispatch_ipc(
            &state,
            "chat-inbox:list",
            &[valid_scope.clone(), json!("s_wrong_sid"), Value::Null, json!(10)],
        )
        .await
        .is_err());

        let rm_ok = ipc::dispatch_ipc(
            &state,
            "chat-inbox:remove",
            &[valid_scope.clone(), json!("s_ok"), json!("m1")],
        )
        .await
        .unwrap();
        assert_eq!(rm_ok["state"], "deleted");
        assert!(ipc::dispatch_ipc(
            &state,
            "chat-inbox:remove",
            &[valid_scope.clone(), json!("s_ok"), json!("m_bad")],
        )
        .await
        .is_err());

        // 5. Post-request assert_current_scope rejects response if profile switched mid-flight.
        let state_bg = state.clone();
        let scope_bg = valid_scope.clone();
        let inflight = tokio::spawn(async move {
            ipc::dispatch_ipc(&state_bg, "agent-routes:list", &[scope_bg, json!("slow")]).await
        });
        slow_entered.notified().await;
        let _ = state.switch_profile("other-prof").unwrap();
        slow_gate.notify_one();
        let inflight_err = inflight.await.unwrap().unwrap_err();
        assert!(inflight_err.to_string().contains("Server profile switch superseded"));

        state.shutdown();
        srv_handle.abort();
    }

    #[tokio::test]
    async fn downloads_allow_any_destination_stream_progress_handle_absolute_and_fallbacks() {
        let payload_bin: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
        let payload_bin_c = payload_bin.clone();
        let mock = Router::new()
            .route(
                "/api/sessions/:sid/files/:fid",
                get({
                    let data = payload_bin_c.clone();
                    move |AxumPath((_sid, fid)): AxumPath<(String, String)>| {
                        let data = data.clone();
                        async move {
                            if fid == "broken" {
                                return (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    Json(json!({ "detail": "Disk read failed on server" })),
                                )
                                    .into_response();
                            }
                            (
                                StatusCode::OK,
                                [(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"))],
                                data,
                            )
                                .into_response()
                        }
                    }
                }),
            )
            .route(
                "/api/sessions/:sid/workspace/download",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    match q.get("path").map(String::as_str) {
                        Some("slides/deck.pptx") => (StatusCode::OK, b"PPTX-REL-BYTES".to_vec()).into_response(),
                        _ => (StatusCode::NOT_FOUND, "not found").into_response(),
                    }
                }),
            )
            .route(
                "/api/sessions/:sid/workspace/preview",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    match q.get("path").map(String::as_str) {
                        Some("fallback/image.png") => (StatusCode::OK, b"PNG-PREVIEW-BYTES".to_vec()).into_response(),
                        Some("fallback/notes.txt") => (StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported").into_response(),
                        _ => (StatusCode::NOT_FOUND, "not found").into_response(),
                    }
                }),
            )
            .route(
                "/api/sessions/:sid/workspace/file",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    match q.get("path").map(String::as_str) {
                        Some("fallback/notes.txt") => Json(json!({ "content": "text-fallback-body" })).into_response(),
                        _ => (StatusCode::NOT_FOUND, "not found").into_response(),
                    }
                }),
            )
            .route(
                "/api/sessions/:sid/workspace/absolute-download",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    match q.get("path").map(String::as_str) {
                        Some("/srv/decks/talk.pptx") => (StatusCode::OK, b"PPTX-ABS-BYTES".to_vec()).into_response(),
                        _ => (StatusCode::NOT_FOUND, "not found").into_response(),
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_task = tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let ren_dir = dir.path().join("ren");
        std::fs::create_dir_all(&ren_dir).unwrap();
        std::fs::write(ren_dir.join("index.html"), "<html></html>").unwrap();

        let (port, bridge_token, state, tx) = start_async(
            dir.path().join("user"),
            ren_dir,
            Some(format!("http://{addr}")),
            Some("dl-token".into()),
        )
        .await
        .unwrap();

        let mut events_rx = state.event_tx.subscribe();
        let client = reqwest::Client::new();

        // 1. Real /__bridge/ipc HTTP call saves a 256 KiB binary artifact outside temp dir and emits save progress.
        let custom_dest = dir.path().join("Downloads/Nested/talk.pptx");
        let resp: Value = client
            .post(format!("http://127.0.0.1:{port}/__bridge/ipc"))
            .header("X-AgentsDock-Bridge-Token", &bridge_token)
            .json(&json!({
                "channel": "files:download-to-path",
                "args": [
                    "s1",
                    { "id": "art-1", "filename": "talk.pptx", "title": "Keynote Deck", "size": payload_bin.len() },
                    custom_dest.to_string_lossy()
                ]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(resp["ok"], true, "bridge response: {resp}");
        assert_eq!(resp["result"], custom_dest.to_string_lossy().as_ref());
        assert_eq!(std::fs::read(&custom_dest).unwrap(), payload_bin);

        let mut progress_events = Vec::new();
        while let Ok(env) = events_rx.try_recv() {
            if env.name == "files:save-progress" {
                progress_events.push(env.payload);
            }
        }
        assert!(
            progress_events.iter().any(|p| p.get("name").and_then(|v| v.as_str()) == Some("Keynote Deck")),
            "expected initial progress event with file title: {progress_events:?}"
        );
        assert!(
            progress_events.last().and_then(|p| p.get("done")).and_then(|v| v.as_bool()) == Some(true),
            "expected final done=true progress event: {progress_events:?}"
        );

        // 2. Relative workspace download + absolute workspace download + 404/415 fallbacks.
        let rel_dest = dir.path().join("Downloads/rel.pptx");
        let rel_saved = ipc::dispatch_ipc(
            &state,
            "workspace:download-to-path",
            &[json!("s1"), json!("slides/deck.pptx"), json!(rel_dest.to_string_lossy())],
        )
        .await
        .unwrap();
        assert_eq!(rel_saved.as_str().unwrap(), rel_dest.to_string_lossy());
        assert_eq!(std::fs::read(&rel_dest).unwrap(), b"PPTX-REL-BYTES");

        let abs_dest = dir.path().join("Downloads/abs.pptx");
        let abs_saved = ipc::dispatch_ipc(
            &state,
            "workspace:download-to-path",
            &[json!("s1"), json!("/srv/decks/talk.pptx"), json!(abs_dest.to_string_lossy())],
        )
        .await
        .unwrap();
        assert_eq!(abs_saved.as_str().unwrap(), abs_dest.to_string_lossy());
        assert_eq!(std::fs::read(&abs_dest).unwrap(), b"PPTX-ABS-BYTES");

        let preview_dest = dir.path().join("Downloads/preview.png");
        ipc::dispatch_ipc(
            &state,
            "workspace:download-to-path",
            &[json!("s1"), json!("fallback/image.png"), json!(preview_dest.to_string_lossy())],
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&preview_dest).unwrap(), b"PNG-PREVIEW-BYTES");

        let text_dest = dir.path().join("Downloads/notes.txt");
        ipc::dispatch_ipc(
            &state,
            "workspace:download-to-path",
            &[json!("s1"), json!("fallback/notes.txt"), json!(text_dest.to_string_lossy())],
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&text_dest).unwrap(), b"text-fallback-body");

        // 3. Failed download preserves existing target file, leaves no .part temp file, and emits done=true.
        let keep_dest = dir.path().join("Downloads/keep.bin");
        std::fs::write(&keep_dest, b"original-contents").unwrap();
        let err = ipc::dispatch_ipc(
            &state,
            "files:download-to-path",
            &[json!("s1"), json!({ "id": "broken", "filename": "broken.bin" }), json!(keep_dest.to_string_lossy())],
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Disk read failed on server"), "unexpected err: {err}");
        assert_eq!(std::fs::read(&keep_dest).unwrap(), b"original-contents");
        let leftover_parts: Vec<_> = std::fs::read_dir(dir.path().join("Downloads"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .collect();
        assert!(leftover_parts.is_empty(), "found leftover .part files: {leftover_parts:?}");

        // 4. Rejecting a directory target fails cleanly without overwriting it.
        let existing_dir = dir.path().join("Downloads");
        assert!(ipc::dispatch_ipc(
            &state,
            "files:download-to-path",
            &[json!("s1"), json!({ "id": "art-1", "filename": "talk.pptx" }), json!(existing_dir.to_string_lossy())],
        )
        .await
        .is_err());

        state.shutdown();
        let _ = tx.send(());
        srv_task.abort();
    }

    #[test]
    fn cached_goal_steer_requires_a_confirmed_user_followup() {
        let mut event = json!({
            "type":"turn_steered", "queued_id":"q1", "run_id":"run1",
            "native_goal_steer":true, "native_steer":true, "provider_user_authored":true
        });
        let mut turns = vec![json!({"queued_id":"q1"})];
        for field in ["run_id", "native_steer", "provider_user_authored"] {
            let value = event[field].take();
            state::reduce_cached_queued_turns_event(&mut turns, &event);
            assert_eq!(turns.len(), 1, "missing {field}");
            event[field] = value;
        }
        state::reduce_cached_queued_turns_event(&mut turns, &event);
        assert!(turns.is_empty());
    }

    #[test]
    fn cached_timeline_reduces_queued_turns_on_turn_steered_and_late_delta_merge() {
        let dir = tempfile::tempdir().unwrap();
        let state = state::DesktopHostState::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            "bridge-tok".into(),
            None,
            None,
        )
        .unwrap();
        let pid = state.active_profile_id();
        let sid = "sess_queue_cache";

        state.set_cached_timeline(
            &pid,
            sid,
            json!({
                "session": { "id": sid, "title": "Queue Cache", "backend": "gemini" },
                "events": [
                    { "seq": 10, "id": "e10", "session_id": sid, "type": "turn_queued", "queued_id": "q_1", "prompt": "Why no reply", "position": 1 }
                ],
                "queuedTurns": [
                    { "queued_id": "q_1", "session_id": sid, "prompt": "Why no reply", "file_ids": [], "position": 1 }
                ],
                "queuedAsOfSeq": 10,
                "latest_seq": 10,
                "files": [],
                "filesTotal": 0,
                "hasMoreEvents": false
            }),
        );

        // Live WS delivers turn_steered for q_1: cached queuedTurns must remove q_1 as queuedAsOfSeq advances.
        state.append_cached_timeline_event(
            &pid,
            sid,
            &json!({
                "seq": 12,
                "id": "e12",
                "session_id": sid,
                "type": "turn_steered",
                "run_id": "run_1",
                "queued_id": "q_1",
                "prompt": "Why no reply",
                "native_steer": true,
                "provider_user_authored": true
            }),
            true,
        );
        let after_steer = state.get_cached_timeline(&pid, sid).unwrap();
        assert_eq!(after_steer["queuedAsOfSeq"], json!(12));
        assert_eq!(after_steer["queuedTurns"], json!([]));

        // A slower delta merge whose queue snapshot was taken at seq 11 (before steer at seq 12)
        // must fold already-cached seq 12 turn_steered instead of resurrecting q_1.
        state.merge_cached_timeline(
            &pid,
            sid,
            10,
            &json!({
                "events": [
                    { "seq": 11, "id": "e11", "session_id": sid, "type": "tool_finished" }
                ],
                "queuedTurns": [
                    { "queued_id": "q_1", "session_id": sid, "prompt": "Why no reply", "file_ids": [], "position": 1 }
                ],
                "queuedAsOfSeq": 11,
                "latest_seq": 11
            }),
        );
        let after_merge = state.get_cached_timeline(&pid, sid).unwrap();
        assert_eq!(after_merge["queuedAsOfSeq"], json!(12));
        assert_eq!(after_merge["queuedTurns"], json!([]));
        state.shutdown();
    }

    #[tokio::test]
    async fn sessions_remove_prunes_local_state_and_treats_404_as_idempotent() {
        use axum::routing::delete;
        let app = Router::new()
            .route(
                "/api/sessions/s_ok",
                delete(|| async { (StatusCode::OK, Json(json!({ "ok": true, "deleted": true }))) }),
            )
            .route(
                "/api/sessions/s_ghost",
                delete(|| async { (StatusCode::NOT_FOUND, Json(json!({ "detail": "Not Found" }))) }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let state = DesktopHostState::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            "tok".into(),
            Some(format!("http://{addr}")),
            Some("hubtok".into()),
        )
        .unwrap();
        let pid = state.active_profile_id();
        for sid in ["s_ok", "s_ghost", "s_keep"] {
            state
                .local_store
                .lock()
                .upsert_session(
                    &pid,
                    &agentsdock_proto::model::Session {
                        id: sid.into(),
                        title: sid.into(),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        state.set_runtime_sessions(
            &pid,
            vec![
                json!({ "id": "s_ok", "title": "s_ok" }),
                json!({ "id": "s_ghost", "title": "s_ghost" }),
                json!({ "id": "s_keep", "title": "s_keep" }),
            ],
        );

        assert_eq!(
            ipc::dispatch_ipc(&state, "sessions:remove", &[json!("s_ok")]).await.unwrap(),
            json!(true)
        );
        assert_eq!(
            ipc::dispatch_ipc(&state, "sessions:remove", &[json!("s_ghost")]).await.unwrap(),
            json!(true)
        );

        let rt_ids: Vec<String> = state
            .get_runtime_sessions(&pid)
            .iter()
            .filter_map(|s| s.get("id").and_then(|v| v.as_str()).map(String::from))
            .collect();
        assert_eq!(rt_ids, vec!["s_keep"]);
        let db_ids: Vec<String> = state
            .local_store
            .lock()
            .list_sessions(&pid)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(db_ids, vec!["s_keep"]);

        state.shutdown();
        srv.abort();
    }

    #[tokio::test]
    async fn turns_stop_verifies_idle_against_health_for_legacy_stopped_false_and_preserves_message_replies() {
        let app = Router::new()
            .route(
                "/api/health",
                get(|| async {
                    Json(json!({
                        "ok": true,
                        "server_identity": "ident-stop-test",
                        "active": ["s_still_running"],
                        "active_sessions": ["s_still_running"],
                        "active_runs": [{ "session_id": "s_still_running", "run_id": "r_live" }],
                    }))
                }),
            )
            .route(
                "/api/sessions/s_idle/stop",
                axum::routing::post(|| async {
                    Json(json!({ "ok": true, "stopped": false, "paused_queued": 0, "goal_paused": false }))
                }),
            )
            .route(
                "/api/sessions/s_still_running/stop",
                axum::routing::post(|| async {
                    Json(json!({ "ok": true, "stopped": false, "paused_queued": 0, "goal_paused": false }))
                }),
            )
            .route(
                "/api/sessions/s_followup/stop",
                axum::routing::post(|| async {
                    Json(json!({
                        "ok": true,
                        "stopped": false,
                        "pending": false,
                        "message": "Claude stopped the answer it was writing and is now replying to your follow-up."
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let state = DesktopHostState::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            "tok".into(),
            Some(format!("http://{addr}")),
            Some("hubtok".into()),
        )
        .unwrap();
        let pid = state.active_profile_id();
        state.set_runtime_health(
            &pid,
            json!({
                "ok": true,
                "active": ["s_idle", "s_still_running", "s_followup"],
                "active_sessions": ["s_idle", "s_still_running", "s_followup"],
                "active_runs": [
                    { "session_id": "s_idle", "run_id": "r_old" },
                    { "session_id": "s_still_running", "run_id": "r_live" },
                    { "session_id": "s_followup", "run_id": "r_fu" },
                ],
            }),
        );
        let mut rx = state.event_tx.subscribe();

        // 1. Legacy Rust Hub returns bare `{ ok: true, stopped: false }` for an already-idle chat:
        //    desktop-host checks `/api/health`, emits refreshed `server:connection`, and flips `stopped: true`.
        let idle_res = ipc::dispatch_ipc(&state, "turns:stop", &[json!("s_idle")]).await.unwrap();
        assert_eq!(idle_res["stopped"], true);
        let mut saw_idle_conn = false;
        while let Ok(env) = rx.try_recv() {
            if env.name == "server:connection" {
                let active = env.payload["health"]["active"].as_array().cloned().unwrap_or_default();
                if active == vec![json!("s_still_running")] {
                    saw_idle_conn = true;
                }
            }
        }
        assert!(saw_idle_conn, "expected refreshed server:connection after idle /stop verification");

        // 2. If `/api/health` still shows the session active, keep `stopped: false`.
        let still_res = ipc::dispatch_ipc(&state, "turns:stop", &[json!("s_still_running")]).await.unwrap();
        assert_eq!(still_res["stopped"], false);

        // 3. A server reply carrying a specific explanation (e.g. Claude follow-up kept) must NOT be flipped.
        let fu_res = ipc::dispatch_ipc(&state, "turns:stop", &[json!("s_followup")]).await.unwrap();
        assert_eq!(fu_res["stopped"], false);
        assert!(fu_res["message"].as_str().is_some_and(|m| m.contains("follow-up")));

        state.shutdown();
        srv.abort();
    }

    #[tokio::test]
    async fn activity_sync_updates_health_on_reconcile_parked_events_and_session_summary() {
        let app = Router::new().route(
            "/api/sessions/s_py",
            get(|| async {
                // Python-style snapshot without `session.running`, ending in `turn_finished`.
                Json(json!({
                    "session": { "id": "s_py", "title": "Py", "backend": "gemini", "latest_event_seq": 12 },
                    "events": [
                        { "id": "e11", "session_id": "s_py", "seq": 11, "type": "assistant_text", "text": "err 413" },
                        { "id": "e12", "session_id": "s_py", "seq": 12, "type": "turn_finished", "run_id": "r_py" }
                    ],
                    "latest_seq": 12,
                    "has_more": false,
                    "queued_turns": [],
                    "files": [],
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let state = DesktopHostState::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            "tok".into(),
            Some(format!("http://{addr}")),
            Some("hubtok".into()),
        )
        .unwrap();
        let pid = state.active_profile_id();
        let gen = state.profile_generation();
        state.set_runtime_health(
            &pid,
            json!({
                "ok": true,
                "active": ["s_rs", "s_py"],
                "active_sessions": ["s_rs", "s_py"],
                "active_runs": [
                    { "session_id": "s_rs", "run_id": "r_rs" },
                    { "session_id": "s_py", "run_id": "r_py" },
                ],
            }),
        );
        let mut rx = state.event_tx.subscribe();

        // 1. Rust-style session_summary (`running: false`) clears `rt.health` and emits `server:connection`.
        assert!(state.sync_runtime_health_from_sessions(
            &pid,
            gen,
            &[json!({ "id": "s_rs", "running": false, "latest_event_seq": 3044 })],
            true,
        ));
        let h1 = state.get_runtime_health(&pid).unwrap();
        assert_eq!(h1["active"], json!(["s_py"]));
        assert_eq!(h1["active_sessions"], json!(["s_py"]));
        assert_eq!(h1["active_runs"], json!([{ "session_id": "s_py", "run_id": "r_py" }]));
        let env1 = rx.try_recv().unwrap();
        assert_eq!(env1.name, "server:connection");
        assert_eq!(env1.payload["health"]["active"], json!(["s_py"]));

        // 2. Appending a live `turn_finished` to cached timeline also clears cached `session.running`,
        //    while an imported historical `turn_started` does not flip it back to true.
        state.set_cached_timeline(
            &pid,
            "s_rs",
            json!({
                "session": { "id": "s_rs", "running": true },
                "events": [{ "id": "e1", "session_id": "s_rs", "seq": 1, "type": "turn_started", "run_id": "r_rs" }],
                "latest_seq": 1,
                "queuedTurns": [],
                "files": [],
            }),
        );
        state.append_cached_timeline_event(
            &pid,
            "s_rs",
            &json!({ "id": "e2", "session_id": "s_rs", "seq": 2, "type": "turn_finished", "run_id": "r_rs" }),
            false,
        );
        assert_eq!(state.get_cached_timeline(&pid, "s_rs").unwrap()["session"]["running"], false);
        state.append_cached_timeline_event(
            &pid,
            "s_rs",
            &json!({ "id": "e3", "session_id": "s_rs", "seq": 3, "type": "turn_started", "run_id": "import_1", "imported": true }),
            false,
        );
        assert_eq!(state.get_cached_timeline(&pid, "s_rs").unwrap()["session"]["running"], false);

        // 3. Reconciling `s_py` via `timeline:subscribe` clears `s_py` from `rt.health` even when
        //    the server omits `session.running` (Python Hub contract).
        state.subscribe_session_timeline("s_py".into(), Some(10));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut saw_py_cleared = false;
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(env)) = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
                if env.name == "server:connection" && env.payload["health"]["active"] == json!([]) {
                    saw_py_cleared = true;
                    break;
                }
            }
        }
        assert!(saw_py_cleared, "expected timeline HTTP reconcile to clear s_py from active health");
        assert_eq!(state.get_runtime_health(&pid).unwrap()["active"], json!([]));

        state.shutdown();
        srv.abort();
    }
}
