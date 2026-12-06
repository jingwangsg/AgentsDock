//! Loopback HTTP/SSE/WS desktop host + C-ABI entrypoints powering the macOS native
//! `WKWebView` shell (`AgentsDockWebView.app`), eliminating Chromium & Node.js.

pub mod ipc;
pub mod state;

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
}
