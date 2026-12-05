use crate::store::ServerStore;
use agentsdock_proto::{Backend, Job, Surface};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tower_http::compression::CompressionLayer;

pub fn build_router(store: Arc<ServerStore>) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route(
            "/api/sessions/:session_id",
            get(get_session).patch(patch_session).delete(delete_session),
        )
        .route("/api/sessions/:session_id/turns", post(create_turn))
        .route("/api/sessions/:session_id/stop", post(stop_session))
        .route("/api/sessions/:session_id/rewind", post(rewind_session))
        .route("/api/sessions/:session_id/fork", post(fork_session))
        .route("/api/sessions/:session_id/events", get(session_events_ws))
        .route(
            "/api/sessions/:session_id/terminal/ws",
            get(session_terminal_ws),
        )
        .route("/api/sessions/:session_id/terminal/resize", post(resize_terminal_route))
        .route("/api/sessions/:session_id/terminal/windows", get(terminal_windows_route))
        .route("/api/sessions/:session_id/terminal/action", post(terminal_action_route))
        .route("/api/sessions/:session_id/terminal", delete(delete_terminal_route))
        .route("/api/sessions/:session_id/tmux", get(list_tmux_panes_route))
        .route("/api/sessions/:session_id/tmux/capture", get(capture_tmux_pane_route))
        .route(
            "/api/sessions/:session_id/ports/:remote_port/tunnel/ws",
            get(port_tunnel_ws),
        )
        .route("/api/session-summaries/events", get(session_summaries_ws))
        .route("/api/blobs/:sha256", get(get_blob))
        .route("/api/search", get(search_history))
        .route("/api/jobs", get(list_jobs).post(create_job))
        .route("/api/surfaces", get(list_surfaces).post(create_surface))
        .route("/api/surfaces/order", axum::routing::put(reorder_surfaces))
        .route(
            "/api/surfaces/:surface_id",
            axum::routing::patch(patch_surface).delete(delete_surface),
        )
        .route("/api/group-chats", get(list_group_chats))
        .route("/api/sessions/:session_id/pins", get(list_pins))
        .route(
            "/api/sessions/:session_id/pins/:pin_id",
            axum::routing::put(put_pin).delete(delete_pin),
        )
        .route("/api/sessions/:session_id/files", get(list_session_files))
        .route("/api/sessions/:session_id/read", post(mark_session_read_route))
        .route("/api/sessions/:session_id/unread", post(mark_session_unread_route))
        .route("/api/sessions/:session_id/emergency/acknowledge", post(ack_emergency_route))
        .route("/api/sessions/:session_id/queue", get(list_queue))
        .route("/api/sessions/:session_id/queue/:queued_id", delete(delete_queue_item))
        .route("/api/sessions/:session_id/timeline-index", get(session_timeline_index))
        .route("/api/sessions/:session_id/side-chat", get(get_side_chat))
        .route("/api/sessions/:session_id/canvases", get(list_session_canvases))
        .route("/api/sessions/:session_id/workspace", get(session_workspace_info))
        .route("/api/sessions/:session_id/workspace/entries", get(session_workspace_entries))
        .route("/api/sessions/:session_id/workspace/file", get(session_workspace_file))
        .route("/api/sessions/:session_id/workspace/git/status", get(session_workspace_git_status))
        .route("/api/sessions/:session_id/workspace/git/diff", get(session_workspace_git_diff))
        .route("/api/folders/order", get(get_folder_order).put(put_folder_order))
        .route("/api/runtime/catalog", get(runtime_catalog))
        .route("/api/runtime-catalog", get(runtime_catalog))
        .route("/api/admin/remote-servers", get(list_remote_servers).post(upsert_remote_server))
        .route("/api/admin/remote-servers/:remote_id", delete(delete_remote_server))
        .route("/api/local-sessions", get(list_local_sessions))
        .layer(CompressionLayer::new().gzip(true).zstd(true))
        .with_state(store)
}

fn decode_base64url_utf8(input: &str) -> Option<String> {
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => continue,
            _ => return None,
        };
        buf = (buf << 6) | (v as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    String::from_utf8(out).ok()
}

fn extract_token(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers.get("x-agentsdock-token").and_then(|v| v.to_str().ok()) {
        return Some(v.to_string());
    }
    if let Some(v) = headers.get("x-zenithdock-token").and_then(|v| v.to_str().ok()) {
        return Some(v.to_string());
    }
    if let Some(v) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if let Some(tok) = v.strip_prefix("Bearer ") {
            return Some(tok.to_string());
        }
    }
    if let Some(protos) = headers
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
    {
        for p in protos.split(',').map(|s| s.trim()) {
            if let Some(tok) = p.strip_prefix("agentsdock-token.") {
                return Some(decode_base64url_utf8(tok).unwrap_or_else(|| tok.to_string()));
            }
        }
    }
    None
}

fn check_auth(store: &ServerStore, headers: &HeaderMap) -> Result<(), StatusCode> {
    if let Some(protos) = headers
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
    {
        for p in protos.split(',').map(|s| s.trim()) {
            if let Some(raw) = p.strip_prefix("agentsdock-token.") {
                if store.authorize_token(Some(raw)) {
                    return Ok(());
                }
                if let Some(decoded) = decode_base64url_utf8(raw) {
                    if store.authorize_token(Some(&decoded)) {
                        return Ok(());
                    }
                }
            }
        }
    }
    let tok = extract_token(headers);
    if store.authorize_token(tok.as_deref()) {
        Ok(())
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

fn json_with_etag(headers: &HeaderMap, value: &impl serde::Serialize) -> Response {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let etag = format!("W/\"{}\"", hex::encode(&Sha256::digest(&body)[..16]));
    if let Some(inm) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    {
        if inm.split(',').any(|t| t.trim() == etag) {
            return (
                StatusCode::NOT_MODIFIED,
                [
                    (header::ETAG, HeaderValue::from_str(&etag).unwrap()),
                    (
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("private, no-cache"),
                    ),
                ],
            )
                .into_response();
        }
    }
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
            (header::ETAG, HeaderValue::from_str(&etag).unwrap()),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-cache"),
            ),
        ],
        body,
    )
        .into_response()
}

async fn runtime_catalog(State(store): State<Arc<ServerStore>>, headers: HeaderMap) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let discovered = crate::providers::discover_installed_providers();
    let cat = agentsdock_proto::RuntimeCatalogSnapshot::default();
    let checked_at = chrono::Utc::now().to_rfc3339();
    let mut backends = serde_json::Map::new();
    for b in cat.backends {
        let probe = discovered.get(b.backend.as_str());
        let available = probe.map(|p| p.available).unwrap_or(b.available);
        let version = probe.and_then(|p| p.version.clone());
        let executable = probe.and_then(|p| p.executable.clone());
        let (label, model_source, effort_source, perm_modes, default_perm) = match b.backend.as_str() {
            "claude" => ("Claude Code", "Claude CLI", "claude --help", None, None),
            "codex" => ("Codex", "codex CLI", "codex CLI", None, None),
            "cursor" => (
                "Cursor",
                "cursor-agent --list-models",
                "none",
                Some(vec!["default", "full_access", "plan"]),
                Some("full_access"),
            ),
            "gemini" => (
                "Antigravity CLI",
                "NVIDIA Inference Hub",
                "none",
                Some(vec!["default", "accept_edits", "plan", "full_access"]),
                Some("full_access"),
            ),
            _ => (
                "OpenCode",
                if available { "opencode CLI" } else { "OpenCode runtime unavailable" },
                "none",
                Some(vec!["default", "full_access", "plan"]),
                Some("full_access"),
            ),
        };
        let mut diagnostic = serde_json::json!({
            "backend": b.backend,
            "status": if available { "ready" } else { "missing" },
            "available": available,
            "installed": available,
            "authenticated": available,
            "version": version,
            "message": if available {
                format!("{label} is installed and ready.")
            } else {
                format!("{label} is not installed or is not available to the agent server.")
            },
            "action": if available {
                serde_json::Value::Null
            } else {
                serde_json::Value::String(format!("Install {label} on PATH, then recheck runtimes."))
            },
            "checked_at": checked_at,
            "last_error": serde_json::Value::Null,
            "last_error_at": serde_json::Value::Null,
        });
        if b.backend == "claude" {
            if let Some(obj) = diagnostic.as_object_mut() {
                obj.insert(
                    "oauth_token_configured".into(),
                    serde_json::Value::Bool(available),
                );
            }
        }
        let mut entry = serde_json::json!({
            "available": available,
            "executable": executable,
            "version": version,
            "model_source": model_source,
            "effort_source": effort_source,
            "default_model": b.default_model,
            "default_effort": b.default_effort,
            "models": if available { b.models } else { Vec::new() },
            "efforts": if available { b.efforts } else { Vec::new() },
            "diagnostic": diagnostic,
        });
        if let (Some(modes), Some(def_mode)) = (perm_modes, default_perm) {
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("permission_modes".into(), serde_json::json!(modes));
                obj.insert("default_permission_mode".into(), serde_json::json!(def_mode));
            }
        }
        backends.insert(b.backend.clone(), entry);
    }
    json_with_etag(
        &headers,
        &serde_json::json!({
            "backends": backends,
            "generated_at": checked_at
        }),
    )
}

async fn get_folder_order(State(store): State<Arc<ServerStore>>, headers: HeaderMap) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let order = store.get_folder_order().unwrap_or_default();
    json_with_etag(&headers, &serde_json::json!({ "order": order, "revision": 1 }))
}

#[derive(Deserialize)]
struct FolderOrderBody {
    order: Vec<String>,
}

async fn put_folder_order(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Json(body): Json<FolderOrderBody>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let _ = store.set_folder_order(&body.order);
    Json(serde_json::json!({ "order": body.order, "revision": 1 })).into_response()
}

async fn list_remote_servers(State(store): State<Arc<ServerStore>>, headers: HeaderMap) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let servers = store.list_remote_servers();
    Json(serde_json::json!({ "servers": servers, "running_job_id": null })).into_response()
}

async fn upsert_remote_server(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.upsert_remote_server(body) {
        Ok(servers) => Json(serde_json::json!({ "ok": true, "servers": servers })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn delete_remote_server(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(remote_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.delete_remote_server(&remote_id) {
        Ok(servers) => Json(serde_json::json!({ "ok": true, "servers": servers })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn session_timeline_index(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let Ok(Some(sess)) = store.get_session(&session_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let events = store.load_events_page(&session_id, 0, None, 2000).unwrap_or_default();
    let landmarks: Vec<serde_json::Value> = events
        .iter()
        .filter(|e| matches!(e.event_type.as_str(), "turn_started" | "assistant_message" | "error"))
        .map(|e| {
            let (kind, title, raw) = match e.event_type.as_str() {
                "turn_started" => ("user", "User", e.prompt.as_deref().unwrap_or("")),
                "error" => ("error", "Error", e.message.as_deref().unwrap_or("")),
                _ => ("assistant", "Assistant", e.text.as_deref().unwrap_or("")),
            };
            serde_json::json!({
                "key": format!("{}:{}", kind, e.seq),
                "kind": kind,
                "start_seq": e.seq,
                "end_seq": e.seq,
                "title": title,
                "preview": raw.chars().take(120).collect::<String>(),
                "timestamp": e.ts,
            })
        })
        .collect();
    json_with_etag(
        &headers,
        &serde_json::json!({
            "session_id": session_id,
            "landmarks": landmarks,
            "latest_seq": sess.latest_event_seq,
            "event_count": events.len(),
            "generated_at": chrono::Utc::now().to_rfc3339()
        }),
    )
}

async fn get_side_chat(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    Json(serde_json::json!({
        "session_id": session_id,
        "revision": 0,
        "active_side_chat_id": null,
        "threads": []
    }))
    .into_response()
}

async fn list_session_canvases(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    Json(serde_json::json!({ "session_id": session_id, "canvases": [] })).into_response()
}

fn session_workspace_root(store: &ServerStore, session_id: &str) -> Option<std::path::PathBuf> {
    let cwd = store.get_session(session_id).ok().flatten()?.cwd?;
    let p = std::path::PathBuf::from(cwd);
    if p.is_dir() { Some(p) } else { None }
}

async fn session_workspace_info(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let Some(root) = session_workspace_root(&store, &session_id) else {
        return (StatusCode::NOT_FOUND, "workspace not found").into_response();
    };
    Json(serde_json::json!({
        "root": root.to_string_lossy(),
        "exists": true,
        "writable": true
    }))
    .into_response()
}

#[derive(Deserialize)]
struct WorkspaceEntriesQuery {
    #[serde(default)]
    path: String,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_entries_limit")]
    limit: usize,
}
fn default_entries_limit() -> usize { 200 }

async fn session_workspace_entries(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(q): Query<WorkspaceEntriesQuery>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let Some(root) = session_workspace_root(&store, &session_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let target = if q.path.is_empty() { root.clone() } else { root.join(&q.path) };
    let Ok(canon_root) = root.canonicalize() else { return StatusCode::NOT_FOUND.into_response(); };
    let Ok(canon_target) = target.canonicalize() else { return StatusCode::NOT_FOUND.into_response(); };
    if !canon_target.starts_with(&canon_root) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut entries = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&canon_target) {
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().to_string();
            let meta = item.metadata().ok();
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            let rel = if q.path.is_empty() { name.clone() } else { format!("{}/{}", q.path.trim_end_matches('/'), name) };
            entries.push(serde_json::json!({
                "name": name,
                "path": rel,
                "kind": if is_dir { "directory" } else { "file" },
                "size": meta.as_ref().map(|m| m.len()).unwrap_or(0)
            }));
        }
    }
    entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let total = entries.len();
    let page: Vec<_> = entries.into_iter().skip(q.offset).take(q.limit).collect();
    Json(serde_json::json!({ "path": q.path, "entries": page, "total": total })).into_response()
}

#[derive(Deserialize)]
struct WorkspaceFileQuery {
    path: String,
}

async fn session_workspace_file(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(q): Query<WorkspaceFileQuery>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let Some(root) = session_workspace_root(&store, &session_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(canon_root) = root.canonicalize() else { return StatusCode::NOT_FOUND.into_response(); };
    let Ok(canon_file) = root.join(&q.path).canonicalize() else { return StatusCode::NOT_FOUND.into_response(); };
    if !canon_file.starts_with(&canon_root) || !canon_file.is_file() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Ok(meta) = std::fs::metadata(&canon_file) {
        if meta.len() > 16 * 1024 * 1024 {
            return (StatusCode::PAYLOAD_TOO_LARGE, "file exceeds 16 MiB limit").into_response();
        }
    }
    match std::fs::read_to_string(&canon_file) {
        Ok(content) => Json(serde_json::json!({
            "path": q.path,
            "content": content,
            "revision": format!("{}", content.len())
        }))
        .into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn session_workspace_git_status(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let Some(root) = session_workspace_root(&store, &session_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match agentsdock_core::features::WorkspaceGitEngine::snapshot(&root) {
        Ok(snap) => Json(snap).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn session_workspace_git_diff(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(q): Query<WorkspaceFileQuery>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let Some(root) = session_workspace_root(&store, &session_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let out = std::process::Command::new("git")
        .args(["diff", "--", &q.path])
        .current_dir(&root)
        .output();
    let diff = out
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    Json(serde_json::json!({ "path": q.path, "diff": diff })).into_response()
}

async fn list_local_sessions(State(store): State<Arc<ServerStore>>, headers: HeaderMap) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    Json(serde_json::json!({ "candidates": [] })).into_response()
}

async fn list_session_files(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let files = store.list_files(&session_id).unwrap_or_default();
    let total = files.len();
    Json(serde_json::json!({ "files": files, "total": total })).into_response()
}

async fn put_pin(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path((session_id, pin_id)): Path<(String, String)>,
    Json(mut pin): Json<agentsdock_proto::PinnedItem>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    pin.session_id = session_id.clone();
    pin.id = pin_id;
    let _ = store.upsert_pin(&pin);
    let items = store.list_pins(&session_id).unwrap_or_default();
    let revision = if items.is_empty() { 0 } else { 1 };
    let updated_at = if items.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::String(chrono::Utc::now().to_rfc3339())
    };
    Json(serde_json::json!({
        "items": items,
        "pins": items,
        "revision": revision,
        "updatedAt": updated_at,
        "capabilityVersion": 1
    }))
    .into_response()
}

async fn delete_pin(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path((session_id, pin_id)): Path<(String, String)>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let _ = store.delete_pin(&session_id, &pin_id);
    let items = store.list_pins(&session_id).unwrap_or_default();
    let revision = if items.is_empty() { 0 } else { 1 };
    let updated_at = if items.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::String(chrono::Utc::now().to_rfc3339())
    };
    Json(serde_json::json!({
        "items": items,
        "pins": items,
        "revision": revision,
        "updatedAt": updated_at,
        "capabilityVersion": 1
    }))
    .into_response()
}

async fn mark_session_read_route(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let latest = store
        .get_session(&session_id)
        .ok()
        .flatten()
        .map(|s| s.latest_agent_event_seq)
        .unwrap_or(0);
    match store.patch_session(
        &session_id,
        &serde_json::json!({ "manual_unread": false, "last_read_agent_event_seq": latest }),
    ) {
        Ok(s) => Json(serde_json::json!({ "session": s })).into_response(),
        Err(e) => (StatusCode::NOT_FOUND, e.to_string()).into_response(),
    }
}

async fn mark_session_unread_route(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.patch_session(&session_id, &serde_json::json!({ "manual_unread": true })) {
        Ok(s) => Json(serde_json::json!({ "session": s })).into_response(),
        Err(e) => (StatusCode::NOT_FOUND, e.to_string()).into_response(),
    }
}

async fn ack_emergency_route(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.get_session(&session_id) {
        Ok(Some(s)) => Json(serde_json::json!({ "session": s })).into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn health(State(store): State<Arc<ServerStore>>, headers: HeaderMap) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.health() {
        Ok(h) => json_with_etag(&headers, &h),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct ListSessionsQuery {
    #[serde(default)]
    summary: bool,
}

async fn list_sessions(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Query(q): Query<ListSessionsQuery>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    if q.summary {
        match store.list_sessions_summary_http_cached() {
            Ok((body, etag)) => {
                if let Some(inm) = headers
                    .get(header::IF_NONE_MATCH)
                    .and_then(|v| v.to_str().ok())
                {
                    if inm.split(',').any(|t| t.trim() == etag) {
                        return (
                            StatusCode::NOT_MODIFIED,
                            [
                                (header::ETAG, HeaderValue::from_str(&etag).unwrap()),
                                (
                                    header::CACHE_CONTROL,
                                    HeaderValue::from_static("private, no-cache"),
                                ),
                            ],
                        )
                            .into_response();
                    }
                }
                return (
                    StatusCode::OK,
                    [
                        (
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("application/json"),
                        ),
                        (header::ETAG, HeaderValue::from_str(&etag).unwrap()),
                        (
                            header::CACHE_CONTROL,
                            HeaderValue::from_static("private, no-cache"),
                        ),
                    ],
                    body,
                )
                    .into_response();
            }
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    }
    match store.list_sessions() {
        Ok(sessions) => json_with_etag(&headers, &serde_json::json!({ "sessions": sessions })),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct CreateSessionBody {
    #[serde(default)]
    title: String,
    #[serde(default)]
    backend: Backend,
    #[serde(default)]
    folder: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
}

async fn create_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Json(body): Json<CreateSessionBody>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.create_session(
        None,
        body.title,
        body.backend,
        body.folder,
        body.cwd,
        body.model,
        body.effort,
    ) {
        Ok(s) => (StatusCode::OK, Json(serde_json::json!({ "session": s, "id": s.id }))).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct SessionPageQuery {
    #[serde(default)]
    after: i64,
    #[serde(default)]
    before: Option<i64>,
    #[serde(default = "default_limit")]
    limit: usize,
}
fn default_limit() -> usize {
    200
}

async fn get_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(q): Query<SessionPageQuery>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let Ok(Some(mut session)) = store.get_session(&session_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let latest_seq = session
        .latest_event_seq
        .max(store.max_event_seq(&session_id).unwrap_or(0));
    session.latest_event_seq = latest_seq;
    if q.after == 0 {
        let fetch_limit = q.limit.saturating_add(1);
        match store.load_events_page_raw_json(&session_id, q.before, fetch_limit) {
            Ok(mut raw_events) => {
                let mut has_more = raw_events.len() > q.limit;
                if has_more {
                    raw_events.remove(0);
                }
                let total = raw_events.len();
                let window_count = store
                    .count_events_window(&session_id, 0, q.before)
                    .unwrap_or(total + usize::from(has_more));
                let events_omitted_before = window_count.saturating_sub(total);
                has_more = events_omitted_before > 0;
                let sess_json = serde_json::to_string(&session).unwrap_or_else(|_| "{}".into());
                let queued_json = serde_json::to_string(&store.list_queued(&session_id).unwrap_or_default())
                    .unwrap_or_else(|_| "[]".into());
                let pins_json = serde_json::to_string(&store.list_pins(&session_id).unwrap_or_default())
                    .unwrap_or_else(|_| "[]".into());
                let mut out = String::with_capacity(sess_json.len() + raw_events.iter().map(|s| s.len() + 1).sum::<usize>() + 224);
                out.push_str(r#"{"session":"#);
                out.push_str(&sess_json);
                out.push_str(r#","events":["#);
                for (idx, ev) in raw_events.iter().enumerate() {
                    if idx > 0 {
                        out.push(',');
                    }
                    out.push_str(ev);
                }
                out.push_str(r#"],"total":"#);
                out.push_str(&total.to_string());
                out.push_str(r#","event_count":"#);
                out.push_str(&window_count.to_string());
                out.push_str(r#","events_omitted_before":"#);
                out.push_str(&events_omitted_before.to_string());
                out.push_str(r#","events_omitted_after":0,"has_more":"#);
                out.push_str(if has_more { "true" } else { "false" });
                out.push_str(r#","queued_turns":"#);
                out.push_str(&queued_json);
                out.push_str(r#","files":[],"pins":"#);
                out.push_str(&pins_json);
                out.push_str(r#","latest_seq":"#);
                out.push_str(&latest_seq.to_string());
                out.push('}');
                return (
                    StatusCode::OK,
                    [
                        (
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("application/json"),
                        ),
                        (
                            header::CACHE_CONTROL,
                            HeaderValue::from_static("private, no-cache"),
                        ),
                    ],
                    out,
                )
                    .into_response();
            }
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    }
    let fetch_limit = q.limit.saturating_add(1);
    match store.load_events_page(&session_id, q.after, q.before, fetch_limit) {
        Ok(mut events) => {
            let mut has_more = events.len() > q.limit;
            if has_more {
                events.truncate(q.limit);
            }
            let window_count = store
                .count_events_window(&session_id, q.after, q.before)
                .unwrap_or(events.len() + usize::from(has_more));
            let events_omitted_after = window_count.saturating_sub(events.len());
            has_more = events_omitted_after > 0;
            let queued_turns = store.list_queued(&session_id).unwrap_or_default();
            let pins = store.list_pins(&session_id).unwrap_or_default();
            json_with_etag(
                &headers,
                &serde_json::json!({
                    "session": session,
                    "events": events,
                    "total": events.len(),
                    "event_count": window_count,
                    "events_omitted_before": 0,
                    "events_omitted_after": events_omitted_after,
                    "has_more": has_more,
                    "queued_turns": queued_turns,
                    "files": [],
                    "pins": pins,
                    "latest_seq": latest_seq
                }),
            )
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn patch_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.patch_session(&session_id, &body) {
        Ok(s) => (StatusCode::OK, Json(serde_json::json!({ "session": s }))).into_response(),
        Err(e) => (StatusCode::NOT_FOUND, e.to_string()).into_response(),
    }
}

async fn delete_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.delete_session(&session_id) {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct TurnBody {
    prompt: String,
    #[serde(default)]
    client_request_id: Option<String>,
}

async fn create_turn(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Json(body): Json<TurnBody>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.admit_turn(&session_id, body.prompt, body.client_request_id.as_deref()) {
        Ok((run_id, deduplicated)) => (
            StatusCode::OK,
            Json(serde_json::json!({ "ok": true, "run_id": run_id, "deduplicated": deduplicated })),
        )
            .into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn stop_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let killed = store.stop_active_run(&session_id);
    if !killed {
        let _ = store.append_event(
            &session_id,
            agentsdock_proto::Event {
                event_type: "turn_stopped".into(),
                message: Some("Stopped".into()),
                ..Default::default()
            },
            4096,
        );
    }
    (StatusCode::OK, Json(serde_json::json!({ "ok": true, "stopped": true, "killed_process": killed }))).into_response()
}

#[derive(Deserialize)]
struct RewindBody {
    through_seq: i64,
}

async fn rewind_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Json(body): Json<RewindBody>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.rewind_session(&session_id, body.through_seq) {
        Ok(deleted) => (StatusCode::OK, Json(serde_json::json!({ "ok": true, "deleted": deleted }))).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct ForkBody {
    #[serde(default)]
    through_seq: Option<i64>,
    #[serde(default)]
    title: Option<String>,
}

async fn fork_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Json(body): Json<ForkBody>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.fork_session(&session_id, body.through_seq, body.title) {
        Ok(s) => (StatusCode::OK, Json(serde_json::json!({ "session": s }))).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn get_blob(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(sha256): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.get_blob(&sha256) {
        Ok(Some(bytes)) => (
            StatusCode::OK,
            [(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=31536000, immutable"),
            )],
            bytes,
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
    #[serde(default)]
    session_id: Option<String>,
}

async fn search_history(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Query(q): Query<SearchQuery>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.search_fts(&q.q, q.session_id.as_deref(), 50) {
        Ok(hits) => Json(serde_json::json!({ "results": hits })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn list_jobs(State(store): State<Arc<ServerStore>>, headers: HeaderMap) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    json_with_etag(&headers, &serde_json::json!({ "jobs": store.list_jobs().unwrap_or_default() }))
}

async fn create_job(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Json(job): Json<Job>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.upsert_job(&job) {
        Ok(()) => Json(serde_json::json!({ "job": job })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn list_surfaces(State(store): State<Arc<ServerStore>>, headers: HeaderMap) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    json_with_etag(
        &headers,
        &serde_json::json!({ "surfaces": store.list_surfaces().unwrap_or_default(), "revision": 1 }),
    )
}

#[derive(Deserialize)]
struct CreateSurfaceBody {
    #[serde(default)]
    id: Option<String>,
    kind: String,
    #[serde(default = "default_surface_folder")]
    folder: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    page_title: Option<String>,
}
fn default_surface_folder() -> String {
    "General".into()
}

async fn create_surface(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Json(body): Json<CreateSurfaceBody>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let now = chrono::Utc::now().to_rfc3339();
    let prefix = if body.kind == "terminal" { "term_" } else { "browser_" };
    let id = body.id.filter(|s| !s.is_empty()).unwrap_or_else(|| {
        format!("{}{}", prefix, &uuid::Uuid::new_v4().simple().to_string()[..12])
    });
    let surface = Surface {
        id,
        kind: body.kind,
        name: body.name,
        folder: body.folder,
        cwd: body.cwd,
        url: body.url,
        page_title: body.page_title,
        created_at: now.clone(),
        updated_at: now,
    };
    match store.upsert_surface(&surface) {
        Ok(()) => Json(serde_json::json!({ "surface": surface })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn patch_surface(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(surface_id): Path<String>,
    Json(patch): Json<serde_json::Value>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let surfaces = store.list_surfaces().unwrap_or_default();
    let Some(mut surf) = surfaces.into_iter().find(|s| s.id == surface_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(v) = patch.get("name") {
        surf.name = v.as_str().map(ToString::to_string);
    }
    if let Some(v) = patch.get("folder").and_then(|v| v.as_str()) {
        surf.folder = v.to_string();
    }
    if let Some(v) = patch.get("cwd") {
        surf.cwd = v.as_str().map(ToString::to_string);
    }
    if let Some(v) = patch.get("url") {
        surf.url = v.as_str().map(ToString::to_string);
    }
    if let Some(v) = patch.get("page_title") {
        surf.page_title = v.as_str().map(ToString::to_string);
    }
    surf.updated_at = chrono::Utc::now().to_rfc3339();
    match store.upsert_surface(&surf) {
        Ok(()) => Json(serde_json::json!({ "surface": surf })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn delete_surface(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(surface_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.delete_surface(&surface_id) {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn reorder_surfaces(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Json(_body): Json<serde_json::Value>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    Json(serde_json::json!({ "surfaces": store.list_surfaces().unwrap_or_default(), "revision": 1 })).into_response()
}

async fn list_group_chats(State(store): State<Arc<ServerStore>>, headers: HeaderMap) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    json_with_etag(
        &headers,
        &serde_json::json!({ "group_chats": store.list_group_chats().unwrap_or_default() }),
    )
}

async fn list_pins(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let items = store.list_pins(&session_id).unwrap_or_default();
    let revision = if items.is_empty() { 0 } else { 1 };
    let updated_at = if items.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::String(chrono::Utc::now().to_rfc3339())
    };
    Json(serde_json::json!({
        "items": items,
        "pins": items,
        "revision": revision,
        "updatedAt": updated_at,
        "capabilityVersion": 1
    }))
    .into_response()
}

async fn list_queue(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    Json(serde_json::json!({ "queue": store.list_queued(&session_id).unwrap_or_default() })).into_response()
}

async fn delete_queue_item(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path((_session_id, _queued_id)): Path<(String, String)>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    Json(serde_json::json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct EventsWsQuery {
    #[serde(default)]
    after: i64,
}

async fn session_events_ws(
    ws: WebSocketUpgrade,
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(q): Query<EventsWsQuery>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    ws.protocols(["agentsdock-events-v1"])
        .on_upgrade(move |socket| handle_events_ws(socket, store, session_id, q.after))
}

async fn handle_events_ws(
    mut socket: WebSocket,
    store: Arc<ServerStore>,
    session_id: String,
    after: i64,
) {
    let mut rx = store.subscribe_session(&session_id);
    if let Ok(catchup) = store.load_events_page(&session_id, after, None, 500) {
        for ev in catchup {
            if let Ok(txt) = serde_json::to_string(&ev) {
                if socket.send(Message::Text(txt)).await.is_err() {
                    return;
                }
            }
        }
    }
    while let Ok(ev) = rx.recv().await {
        if let Ok(txt) = serde_json::to_string(&ev) {
            if socket.send(Message::Text(txt)).await.is_err() {
                break;
            }
        }
    }
}

async fn session_summaries_ws(
    ws: WebSocketUpgrade,
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    ws.protocols([
        "agentsdock-session-summaries-v3",
        "agentsdock-session-summaries-v2",
        "agentsdock-session-summaries-v1",
    ])
    .on_upgrade(move |mut socket| async move {
        let server_identity = store.server_identity().to_string();
        let mut rx = store.subscribe_summaries();
        while let Ok(sess) = rx.recv().await {
            let summary = crate::store::project_session_summary(&sess);
            let pkt = serde_json::json!({
                "type": "session_summary",
                "server_identity": server_identity,
                "session": summary
            });
            if socket.send(Message::Text(pkt.to_string())).await.is_err() {
                break;
            }
        }
    })
}

#[derive(Deserialize)]
struct TerminalWsQuery {
    #[serde(default = "default_cols")]
    columns: u16,
    #[serde(default = "default_rows")]
    rows: u16,
    #[serde(default)]
    screen_diff: bool,
    #[serde(default)]
    cwd: Option<String>,
}
fn default_cols() -> u16 {
    120
}
fn default_rows() -> u16 {
    36
}

async fn session_terminal_ws(
    ws: WebSocketUpgrade,
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(q): Query<TerminalWsQuery>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let cwd = q
        .cwd
        .or_else(|| {
            store
                .get_session(&session_id)
                .ok()
                .flatten()
                .and_then(|s| s.cwd)
        })
        .or_else(|| {
            store
                .list_surfaces()
                .ok()
                .and_then(|list| list.into_iter().find(|s| s.id == session_id))
                .and_then(|s| s.cwd)
        });
    ws.protocols(["agentsdock-terminal-v1"])
        .on_upgrade(move |socket| {
            handle_terminal_ws(socket, store, session_id, cwd, q.columns, q.rows, q.screen_diff)
        })
}

async fn handle_terminal_ws(
    mut socket: WebSocket,
    store: Arc<ServerStore>,
    session_id: String,
    cwd: Option<String>,
    cols: u16,
    rows: u16,
    screen_diff: bool,
) {
    let Ok(pty) = store.get_or_spawn_pty(&session_id, cols, rows, cwd.as_deref()) else {
        return;
    };
    let mut raw_rx = pty.subscribe_raw();
    let replay = pty.scrollback_snapshot();
    let _ = socket
        .send(Message::Text(
            serde_json::json!({
                "type": "ready",
                "session_id": session_id,
                "name": session_id,
                "columns": cols,
                "rows": rows,
                "replay_bytes": replay.len(),
                "screen_diff": screen_diff
            })
            .to_string(),
        ))
        .await;

    if !screen_diff && !replay.is_empty() {
        let _ = socket.send(Message::Binary(replay)).await;
    }
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(50));
    if screen_diff {
        let initial = pty.take_screen_diff(true);
        if let Ok(txt) = serde_json::to_string(&initial) {
            let _ = socket.send(Message::Text(txt)).await;
        }
    }

    loop {
        tokio::select! {
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Binary(b))) => {
                        let _ = pty.write_input(&b);
                    }
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                            match v.get("type").and_then(|t| t.as_str()) {
                                Some("resize") => {
                                    let c = v.get("columns").and_then(|x| x.as_u64()).unwrap_or(cols as u64) as u16;
                                    let r = v.get("rows").and_then(|x| x.as_u64()).unwrap_or(rows as u64) as u16;
                                    let _ = pty.resize(c, r);
                                }
                                Some("input") => {
                                    if let Some(d) = v.get("data").and_then(|x| x.as_str()) {
                                        let _ = pty.write_input(d.as_bytes());
                                    }
                                }
                                Some("ack") => {}
                                _ => {}
                            }
                        }
                    }
                    _ => break,
                }
            }
            out = raw_rx.recv(), if !screen_diff => {
                match out {
                    Ok(bytes) => {
                        if socket.send(Message::Binary(bytes)).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let snap = pty.scrollback_snapshot();
                        let _ = socket.send(Message::Text(serde_json::json!({
                            "type": "resync",
                            "replay_bytes": snap.len()
                        }).to_string())).await;
                        if !snap.is_empty() {
                            let _ = socket.send(Message::Binary(snap)).await;
                        }
                    }
                    Err(_) => break,
                }
            }
            _ = tick.tick(), if screen_diff => {
                let diff = pty.take_screen_diff(false);
                if !diff.changed_rows.is_empty() {
                    if let Ok(txt) = serde_json::to_string(&diff) {
                        if socket.send(Message::Text(txt)).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }
}

#[derive(Deserialize)]
struct ResizeBody {
    columns: u16,
    rows: u16,
}

async fn resize_terminal_route(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Json(body): Json<ResizeBody>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    if let Some(pty) = store.get_pty(&session_id) {
        let _ = pty.resize(body.columns, body.rows);
    }
    Json(serde_json::json!({ "ok": true })).into_response()
}

async fn terminal_windows_route(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let alive = store.get_pty(&session_id).map(|p| p.is_alive()).unwrap_or(false);
    Json(serde_json::json!({
        "session_id": session_id,
        "windows": if alive {
            vec![serde_json::json!({ "index": 0, "id": "@0", "name": "shell", "active": true })]
        } else {
            Vec::new()
        }
    }))
    .into_response()
}

async fn terminal_action_route(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(_session_id): Path<String>,
    Json(_body): Json<serde_json::Value>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    Json(serde_json::json!({ "ok": true })).into_response()
}

async fn delete_terminal_route(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    store.close_pty(&session_id);
    Json(serde_json::json!({ "ok": true })).into_response()
}

async fn list_tmux_panes_route(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(_session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let mut panes = Vec::new();
    if let Ok(out) = std::process::Command::new("tmux")
        .args(["list-panes", "-a", "-F", "#{pane_id}\t#{session_name}\t#{window_name}\t#{pane_current_command}"])
        .output()
    {
        if out.status.success() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let parts: Vec<&str> = line.split('\t').collect();
                if parts.len() >= 4 {
                    panes.push(serde_json::json!({
                        "pane_id": parts[0],
                        "session_name": parts[1],
                        "window_name": parts[2],
                        "command": parts[3]
                    }));
                }
            }
        }
    }
    Json(serde_json::json!({ "panes": panes })).into_response()
}

#[derive(Deserialize)]
struct TmuxCaptureQuery {
    #[serde(default)]
    pane_id: Option<String>,
}

async fn capture_tmux_pane_route(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(_session_id): Path<String>,
    Query(q): Query<TmuxCaptureQuery>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let mut cmd = std::process::Command::new("tmux");
    cmd.args(["capture-pane", "-p"]);
    if let Some(pid) = q.pane_id.filter(|s| !s.is_empty()) {
        cmd.args(["-t", &pid]);
    }
    let output = cmd
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    Json(serde_json::json!({ "text": output, "output": output })).into_response()
}

#[derive(Deserialize)]
struct PortTunnelQuery {
    #[serde(default)]
    host: Option<String>,
}

/// Real bidirectional TCP-over-WebSocket tunnel powering Browser tabs (SOCKS5 proxy on Electron
/// & Android loopback) and Port Forwarding with `agentsdock-port-tunnel-v1`.
/// Enforces Python `agent_server.py` security parity:
/// - Requires non-empty configured server auth token.
/// - Restricts arbitrary `?host=` dialing strictly to verified existing `browser_*` surfaces.
/// - Requires non-browser `session_id` to exist and not be archived (ports >= 1024 or SSH 22).
/// - Enforces global (64) & per-session (16) active connection caps and 1 MiB client frame cap.
async fn port_tunnel_ws(
    ws: WebSocketUpgrade,
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path((session_id, remote_port)): Path<(String, u16)>,
    Query(q): Query<PortTunnelQuery>,
) -> Response {
    if !store.has_auth_token() {
        return (StatusCode::FORBIDDEN, "port tunneling requires server auth token").into_response();
    }
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    if remote_port == 0 {
        return (StatusCode::BAD_REQUEST, "invalid port").into_response();
    }
    let is_browser_surface = session_id.starts_with("browser_")
        && store
            .list_surfaces()
            .unwrap_or_default()
            .iter()
            .any(|s| s.id == session_id && s.kind == "browser");

    if !is_browser_surface {
        if remote_port < 1024 && remote_port != 22 {
            return (StatusCode::BAD_REQUEST, "port below 1024 requires browser surface or SSH 22").into_response();
        }
        match store.get_session(&session_id) {
            Ok(Some(sess)) if !sess.archived => {}
            Ok(Some(_)) => return (StatusCode::CONFLICT, "session is archived").into_response(),
            _ => return (StatusCode::NOT_FOUND, "session not found").into_response(),
        }
    }

    let requested_host = q.host.map(|h| h.trim().to_string()).filter(|h| !h.is_empty());
    let host = if let Some(h) = requested_host {
        let low = h.trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
        let is_loopback = low == "127.0.0.1" || low == "localhost" || low == "::1";
        if !is_loopback && !is_browser_surface {
            return (StatusCode::FORBIDDEN, "non-loopback host tunneling requires a verified browser surface").into_response();
        }
        // Block cloud-metadata, link-local, and unspecified targets even for browser surfaces.
        if low == "0.0.0.0"
            || low == "::"
            || low.starts_with("169.254.")
            || low.starts_with("fe80:")
            || low == "fd00:ec2::254"
            || low == "metadata.google.internal"
        {
            return (StatusCode::FORBIDDEN, "blocked link-local/metadata host").into_response();
        }
        h
    } else {
        "127.0.0.1".into()
    };

    if let Err(msg) = store.acquire_port_tunnel_slot(&session_id) {
        return (StatusCode::TOO_MANY_REQUESTS, msg).into_response();
    }

    let store_bg = store.clone();
    let sid_bg = session_id.clone();
    ws.max_message_size(1024 * 1024)
        .protocols(["agentsdock-port-tunnel-v1"])
        .on_upgrade(move |socket| async move {
            handle_port_tunnel_ws(socket, host, remote_port).await;
            store_bg.release_port_tunnel_slot(&sid_bg);
        })
}

async fn handle_port_tunnel_ws(mut socket: WebSocket, host: String, remote_port: u16) {
    const MAX_CLIENT_FRAME_BYTES: usize = 1024 * 1024;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let target = if host.contains(':') && !host.starts_with('[') {
        format!("[{}]:{}", host, remote_port)
    } else {
        format!("{}:{}", host, remote_port)
    };
    let stream = match tokio::net::TcpStream::connect(&target).await {
        Ok(s) => s,
        Err(_) => {
            let _ = socket.close().await;
            return;
        }
    };
    let _ = stream.set_nodelay(true);
    let (mut tcp_r, mut tcp_w) = stream.into_split();
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        tokio::select! {
            ws_msg = socket.recv() => {
                match ws_msg {
                    Some(Ok(Message::Binary(data))) => {
                        if data.len() > MAX_CLIENT_FRAME_BYTES {
                            break;
                        }
                        if tcp_w.write_all(&data).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
            tcp_res = tcp_r.read(&mut buf) => {
                match tcp_res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if socket.send(Message::Binary(buf[..n].to_vec())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }
    let _ = socket.close().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn get_session_reports_exact_omitted_counts_for_tail_and_delta_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.sqlite3");
        let store = Arc::new(
            ServerStore::open(
                db_path.to_str().unwrap(),
                "test-hub".into(),
                "tok-test".into(),
            )
            .unwrap(),
        );
        let sess = store
            .create_session(
                None,
                "Pagination Test".into(),
                agentsdock_proto::Backend::Claude,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        for i in 1..=10 {
            let ev: agentsdock_proto::Event = serde_json::from_value(serde_json::json!({
                "type": "assistant_text",
                "text": format!("msg {i}"),
            }))
            .unwrap();
            store.append_event(&sess.id, ev, 0).unwrap();
        }
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer tok-test"));

        // 1. Tail page (after=0, limit=4): returns seq 7..=10, 6 omitted before, 0 after.
        let resp = get_session(
            State(store.clone()),
            headers.clone(),
            Path(sess.id.clone()),
            Query(SessionPageQuery { after: 0, before: None, limit: 4 }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &to_bytes(resp.into_body(), 1024 * 1024).await.unwrap(),
        )
        .unwrap();
        assert_eq!(body["events"].as_array().unwrap().len(), 4);
        assert_eq!(body["events_omitted_before"], 6);
        assert_eq!(body["events_omitted_after"], 0);
        assert_eq!(body["event_count"], 10);
        assert_eq!(body["has_more"], true);
        assert_eq!(body["latest_seq"], 10);

        // 2. Delta overflow (after=2, limit=3): returns seq 3..=5, 0 omitted before, 5 omitted after.
        let resp = get_session(
            State(store.clone()),
            headers.clone(),
            Path(sess.id.clone()),
            Query(SessionPageQuery { after: 2, before: None, limit: 3 }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &to_bytes(resp.into_body(), 1024 * 1024).await.unwrap(),
        )
        .unwrap();
        assert_eq!(body["events"].as_array().unwrap().len(), 3);
        assert_eq!(body["events_omitted_before"], 0);
        assert_eq!(body["events_omitted_after"], 5);
        assert_eq!(body["event_count"], 8);
        assert_eq!(body["has_more"], true);
        assert_eq!(body["latest_seq"], 10);

        // 3. Delta complete (after=7, limit=10): returns seq 8..=10, 0 omitted after.
        let resp = get_session(
            State(store.clone()),
            headers,
            Path(sess.id.clone()),
            Query(SessionPageQuery { after: 7, before: None, limit: 10 }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &to_bytes(resp.into_body(), 1024 * 1024).await.unwrap(),
        )
        .unwrap();
        assert_eq!(body["events"].as_array().unwrap().len(), 3);
        assert_eq!(body["events_omitted_before"], 0);
        assert_eq!(body["events_omitted_after"], 0);
        assert_eq!(body["event_count"], 3);
        assert_eq!(body["has_more"], false);
    }
}
