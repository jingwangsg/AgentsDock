//! Loopback HTTP/SSE/WS desktop host + C-ABI entrypoints powering the macOS native
//! `WKWebView` shell (`AgentsDockWebView.app`), eliminating Chromium & Node.js.

pub mod browser_proxy;
pub mod ipc;
pub mod state;
pub mod team_hub;
pub mod updater;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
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
        .route("/__bridge/ipc", post(handle_ipc))
        .route("/__bridge/events", get(handle_sse_events))
        .route("/__bridge/media/*rest", get(handle_media_proxy))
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
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

/// Proxies `agentsdock-media://{file|workspace|absolute|team}/...` with full HTTP 206 Range support.
async fn handle_media_proxy(
    State(state): State<Arc<DesktopHostState>>,
    headers: HeaderMap,
    Query(q): Query<BridgeQuery>,
    AxumPath(rest): AxumPath<String>,
) -> Response {
    if !verify_bridge_token(&state, &headers, q.bridge_token.as_deref()) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    let segs: Vec<&str> = rest.split('/').collect();
    if segs.len() < 5 {
        return (StatusCode::NOT_FOUND, "Invalid media path").into_response();
    }
    let kind = segs[0];
    if kind == "team" && segs.len() >= 3 {
        let team_id = pct_decode(segs[1]);
        let att_id = pct_decode(segs[2]);
        let safe_t: String = team_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
        let safe_a: String = att_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
        let path = state.user_data_dir.join("team-attachments").join(safe_t).join(safe_a);
        return match std::fs::read(&path) {
            Ok(bytes) => (
                StatusCode::OK,
                [(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"))],
                bytes,
            )
                .into_response(),
            Err(_) => (StatusCode::NOT_FOUND, "Team attachment not cached").into_response(),
        };
    }
    let profile_id = pct_decode(segs[1]);
    let session_id = pct_decode(segs[3]);
    let item = pct_decode(&segs[4..].join("/"));
    let hub_path = match kind {
        "file" => format!("/api/sessions/{}/files/{}", pct_encode(&session_id), pct_encode(&item)),
        "workspace" => format!("/api/sessions/{}/workspace/preview?path={}", pct_encode(&session_id), pct_encode(&item)),
        "absolute" => format!("/api/sessions/{}/workspace/absolute-preview?path={}", pct_encode(&session_id), pct_encode(&item)),
        _ => return (StatusCode::NOT_FOUND, "Unknown media kind").into_response(),
    };
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    match state.hub_raw_media(&profile_id, &hub_path, range).await {
        Ok((status, out_headers, bytes)) => {
            let mut builder = Response::builder().status(status);
            if let Some(hm) = builder.headers_mut() {
                for (k, v) in out_headers.iter() {
                    hm.insert(k.clone(), v.clone());
                }
            }
            builder.body(Body::from(bytes)).unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(_) => (StatusCode::BAD_GATEWAY, "Media unavailable").into_response(),
    }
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
    let Ok(bytes) = std::fs::read(&full) else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };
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
}
