use crate::store::{ServerStore, SessionOrder};
use crate::surfaces_folders::{
    check_auth, default_state_dir, json_error, load_all_events_asc,
};
use agentsdock_proto::{Backend, Event};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

pub const MAX_LOCAL_SESSION_LIST_ITEMS: usize = 500;
pub const MAX_BULK_IMPORT_ITEMS: usize = 100;
pub const CLAUDE_SUBAGENT_LIMIT_MIN_VERSION: (u32, u32, u32) = (2, 1, 217);

#[derive(Debug, Clone)]
pub struct LocalSessionRoots {
    pub claude_projects: PathBuf,
    pub codex_sessions: PathBuf,
    pub codex_session_index: PathBuf,
    pub cursor_chats: PathBuf,
    pub gemini_conversations: PathBuf,
}

impl LocalSessionRoots {
    pub fn from_home() -> Self {
        let home = std::env::var("HOME").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("/tmp"));
        Self::from_base(&home)
    }
    pub fn from_base(home: &FsPath) -> Self {
        Self {
            claude_projects: home.join(".claude").join("projects"),
            codex_sessions: home.join(".codex").join("sessions"),
            codex_session_index: home.join(".codex").join("session_index.jsonl"),
            cursor_chats: home.join(".cursor").join("chats"),
            gemini_conversations: home.join(".gemini").join("antigravity-cli").join("conversations"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalSessionCandidate {
    pub provider_session_id: String,
    pub backend: String,
    pub label: String,
    pub updated_at: String,
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SubagentLimitControl {
    pub supported: bool,
    pub scope: String,
    pub mode: String,
    pub applies_to: String,
    pub reason: Option<String>,
    pub message: String,
}

/// Projects `subagent_limit_control` matching Python's `session_subagent_limit_control`
/// (including the Claude `>= 2.1.217` gate and `applies_to: "next_idle_provider_start"`).
pub fn project_subagent_limit_control(backend: Backend, claude_version: Option<&str>) -> SubagentLimitControl {
    match backend {
        Backend::Claude => {
            let reason = match claude_version.and_then(parse_semver_triple) {
                None => Some("claude_version_unknown".to_string()),
                Some(v) if v < CLAUDE_SUBAGENT_LIMIT_MIN_VERSION => Some("claude_version_unsupported".to_string()),
                Some(_) => None,
            };
            let message = if reason.is_some() {
                "Per-chat subagent limits require a detected Claude Code version of 2.1.217 or newer. Refresh provider status after updating Claude.".to_string()
            } else {
                "Applies when this chat next starts an idle Claude provider process. Current work keeps its setting. Claude native exceptions may exceed this value.".to_string()
            };
            SubagentLimitControl {
                supported: reason.is_none(),
                scope: "chat".into(),
                mode: "native_concurrent".into(),
                applies_to: "next_idle_provider_start".into(),
                reason,
                message,
            }
        }
        Backend::Codex => SubagentLimitControl {
            supported: true, scope: "chat".into(), mode: "native_concurrent".into(),
            applies_to: "new_or_reloaded_threads".into(), reason: None,
            message: "Applies to new or reloaded Codex threads. Reload provider when this chat is idle; saving does not interrupt current work.".into(),
        },
        _ => SubagentLimitControl {
            supported: false, scope: "chat".into(), mode: "native_concurrent".into(),
            applies_to: "new_or_reloaded_threads".into(), reason: Some("unsupported_backend".into()),
            message: "This provider does not support a per-chat subagent limit.".into(),
        },
    }
}

/// Validates a `subagent_limit` value against backend & Claude version support.
pub fn validate_session_subagent_limit(backend: Backend, claude_version: Option<&str>, value: Option<i64>) -> Result<Option<u32>, (StatusCode, String)> {
    let Some(v) = value else { return Ok(None); };
    if v < 1 || v > u32::MAX as i64 { return Err((StatusCode::UNPROCESSABLE_ENTITY, "subagent_limit must be a positive whole number or null".into())); }
    let ctrl = project_subagent_limit_control(backend, claude_version);
    if !ctrl.supported { return Err((StatusCode::CONFLICT, ctrl.message)); }
    Ok(Some(v as u32))
}

fn parse_semver_triple(raw: &str) -> Option<(u32, u32, u32)> {
    let bytes = raw.as_bytes();
    for i in 0..bytes.len() {
        if !bytes[i].is_ascii_digit() { continue; }
        let slice = &raw[i..];
        let token: String = slice.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() >= 3 {
            if let (Ok(a), Ok(b), Ok(c)) = (parts[0].parse(), parts[1].parse(), parts[2].parse()) {
                return Some((a, b, c));
            }
        }
    }
    None
}

pub struct LocalSessionsState {
    store: Arc<ServerStore>,
    roots: LocalSessionRoots,
}

impl LocalSessionsState {
    pub fn new(store: Arc<ServerStore>, state_dir: PathBuf, roots: LocalSessionRoots) -> Self {
        let orders: BTreeMap<String, i64> = std::fs::read_to_string(state_dir.join("session_orders.json"))
            .ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        if !orders.is_empty() {
            if let Err(err) = store.apply_session_order(SessionOrder::Legacy(&orders)) {
                tracing::warn!(%err, "Could not restore session order");
            }
        }
        Self { store, roots }
    }

    pub fn from_store(store: Arc<ServerStore>) -> Self {
        let state_dir = default_state_dir(&store);
        Self::new(store, state_dir, LocalSessionRoots::from_home())
    }

    fn owned_provider_keys(&self) -> HashSet<(String, String)> {
        let mut keys = HashSet::new();
        for s in self.store.list_sessions().unwrap_or_default() {
            let b = s.backend.as_str().to_string();
            if let Some(pid) = s.provider_session_id.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                keys.insert((b.clone(), pid.to_string()));
            }
            for (k, bk) in [
                ("claude_session_id", "claude"),
                ("codex_thread_id", "codex"),
                ("cursor_session_id", "cursor"),
                ("gemini_session_id", "gemini"),
            ] {
                if let Some(pid) = s.extra.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|v| !v.is_empty()) {
                    keys.insert((bk.to_string(), pid.to_string()));
                }
            }
        }
        keys
    }

    pub fn scan_local_sessions(
        &self,
        limit: usize,
        backend_filter: Option<&str>,
        include_cursor: bool,
        include_gemini: bool,
    ) -> Vec<LocalSessionCandidate> {
        let owned = self.owned_provider_keys();
        let mut out = Vec::new();
        if backend_filter.is_none() || backend_filter == Some("claude") {
            out.extend(scan_claude_projects(&self.roots.claude_projects, &owned));
        }
        if backend_filter.is_none() || backend_filter == Some("codex") {
            out.extend(scan_codex_sessions(&self.roots.codex_sessions, &self.roots.codex_session_index, &owned));
        }
        if (include_cursor || backend_filter == Some("cursor")) && (backend_filter.is_none() || backend_filter == Some("cursor")) {
            out.extend(scan_dir_sessions(&self.roots.cursor_chats, "cursor", &owned));
        }
        if (include_gemini || backend_filter == Some("gemini")) && (backend_filter.is_none() || backend_filter == Some("gemini")) {
            out.extend(scan_dir_sessions(&self.roots.gemini_conversations, "gemini", &owned));
        }
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.provider_session_id.cmp(&b.provider_session_id)));
        out.truncate(limit.clamp(1, MAX_LOCAL_SESSION_LIST_ITEMS));
        out
    }

    fn import_transcript_events(&self, session_id: &str, backend: Backend, provider_id: &str, force: bool, limit: Option<usize>) -> (usize, usize, Option<String>) {
        let path = find_transcript_path(&self.roots, backend, provider_id);
        let Some(p) = path else { return (0, 0, None); };
        let parsed = parse_transcript_messages(&p, backend);
        let existing_keys: HashSet<(String, String)> = if force {
            HashSet::new()
        } else {
            load_all_events_asc(&self.store, session_id).unwrap_or_default().into_iter()
                .map(|e| (e.event_type, e.prompt.or(e.text).unwrap_or_default()))
                .collect()
        };
        let mut imported = 0usize;
        let mut skipped = 0usize;
        let max_items = limit.unwrap_or(usize::MAX);
        for (ev_type, text, ts) in parsed {
            if imported >= max_items { break; }
            let text = if ev_type == "turn_started" {
                crate::gemini_history::strip_chat_route_blocks(&text)
            } else {
                text
            };
            if !force && existing_keys.contains(&(ev_type.clone(), text.clone())) {
                skipped += 1;
                continue;
            }
            let ev = if ev_type == "turn_started" {
                Event { event_type: ev_type, ts, backend: Some(backend), prompt: Some(text), imported: true, ..Default::default() }
            } else {
                Event { event_type: ev_type, ts, backend: Some(backend), text: Some(text), imported: true, ..Default::default() }
            };
            if self.store.append_event(session_id, ev, 4096).is_ok() {
                imported += 1;
            }
        }
        (imported, skipped, Some(p.to_string_lossy().to_string()))
    }
}

pub fn router(store: Arc<ServerStore>) -> Router {
    let state_dir = default_state_dir(&store);
    router_with_state(Arc::new(LocalSessionsState::new(store, state_dir, LocalSessionRoots::from_home())))
}

pub fn router_with_state(state: Arc<LocalSessionsState>) -> Router {
    Router::new()
        .route("/api/local-sessions", get(list_local_sessions_route))
        .route("/api/sessions/bulk-import", post(bulk_import_route))
        .route("/api/sessions/:session_id/import-history", post(import_history_route))
        .route("/api/sessions/:session_id/history/prune-duplicates", post(prune_duplicates_route))
        .route("/api/sessions/:session_id/history/reload", post(reload_history_route))
        .route("/api/sessions/:session_id/order", post(reorder_session_route))
        .with_state(state)
}

#[derive(Deserialize)]
struct LocalSessionsQuery { #[serde(default = "default_local_limit")] limit: usize, backend: Option<String>, #[serde(default)] include_cursor: bool, #[serde(default)] include_gemini: bool }
fn default_local_limit() -> usize { 200 }
#[derive(Deserialize)]
struct BulkImportItem { backend: String, provider_session_id: String, #[serde(default)] cwd: Option<String>, #[serde(default)] title: Option<String> }
#[derive(Deserialize)]
struct BulkImportBody { items: Vec<BulkImportItem> }
#[derive(Deserialize, Default)]
struct ImportHistoryBody { #[serde(default)] force: bool, #[serde(default)] limit: Option<usize> }
#[derive(Deserialize)]
struct PruneBody { #[serde(default = "default_true")] dry_run: bool }
fn default_true() -> bool { true }
#[derive(Deserialize, Default)]
struct ReorderSessionBody { #[serde(default)] direction: Option<String>, #[serde(default)] target_id: Option<String>, #[serde(default)] placement: Option<String>, #[serde(default)] target_folder: Option<String> }

async fn list_local_sessions_route(
    State(st): State<Arc<LocalSessionsState>>,
    Query(q): Query<LocalSessionsQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    let backend = q.backend.as_deref().map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
    if let Some(ref b) = backend {
        if !matches!(b.as_str(), "claude" | "codex" | "cursor" | "gemini") {
            return json_error(StatusCode::BAD_REQUEST, "Unsupported local session backend filter.");
        }
    }
    let sessions = st.scan_local_sessions(q.limit, backend.as_deref(), q.include_cursor, q.include_gemini);
    Json(serde_json::json!({ "sessions": sessions })).into_response()
}

async fn bulk_import_route(
    State(st): State<Arc<LocalSessionsState>>,
    headers: HeaderMap,
    payload: Result<Json<BulkImportBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    let Json(body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    if body.items.is_empty() || body.items.len() > MAX_BULK_IMPORT_ITEMS {
        return json_error(StatusCode::BAD_REQUEST, format!("items must contain 1..={} entries", MAX_BULK_IMPORT_ITEMS));
    }
    let mut owned = st.owned_provider_keys();
    let mut seen_req = HashSet::new();
    let mut results = Vec::with_capacity(body.items.len());
    for item in body.items {
        let bk_str = item.backend.trim().to_ascii_lowercase();
        let key = (bk_str.clone(), item.provider_session_id.clone());
        if !seen_req.insert(key.clone()) {
            results.push(serde_json::json!({ "provider_session_id": item.provider_session_id, "backend": bk_str, "session_id": null, "ok": false, "imported": 0, "code": "duplicate_request", "error": "Duplicate item in request." }));
            continue;
        }
        if owned.contains(&key) {
            results.push(serde_json::json!({ "provider_session_id": item.provider_session_id, "backend": bk_str, "session_id": null, "ok": false, "imported": 0, "code": "already_imported", "error": "This local session is already present in AgentsDock." }));
            continue;
        }
        let Some(backend) = parse_backend(&bk_str) else {
            results.push(serde_json::json!({ "provider_session_id": item.provider_session_id, "backend": bk_str, "session_id": null, "ok": false, "imported": 0, "code": "invalid_backend", "error": "Unsupported backend." }));
            continue;
        };
        if find_transcript_path(&st.roots, backend, &item.provider_session_id).is_none() {
            results.push(serde_json::json!({ "provider_session_id": item.provider_session_id, "backend": bk_str, "session_id": null, "ok": false, "imported": 0, "code": "not_found", "error": "The selected local transcript is no longer available." }));
            continue;
        }
        let title = item.title.unwrap_or_else(|| format!("Imported {} chat", bk_str));
        match st.store.create_session(None, title, backend, None, item.cwd, None, None) {
            Ok(sess) => {
                let _ = st.store.record_provider_session_id(&sess.id, backend, &item.provider_session_id);
                let (imported, _, _) = st.import_transcript_events(&sess.id, backend, &item.provider_session_id, false, None);
                if imported == 0 {
                    let _ = st.store.delete_session(&sess.id);
                    results.push(serde_json::json!({
                        "provider_session_id": item.provider_session_id,
                        "backend": bk_str,
                        "session_id": null,
                        "ok": false,
                        "imported": 0,
                        "code": "empty_transcript",
                        "error": "The selected local transcript contains no importable messages.",
                    }));
                } else {
                    owned.insert(key);
                    results.push(serde_json::json!({ "provider_session_id": item.provider_session_id, "backend": bk_str, "session_id": sess.id, "ok": true, "imported": imported }));
                }
            }
            Err(e) => {
                results.push(serde_json::json!({ "provider_session_id": item.provider_session_id, "backend": bk_str, "session_id": null, "ok": false, "imported": 0, "code": "import_failed", "error": e.to_string() }));
            }
        }
    }
    Json(serde_json::json!({ "results": results })).into_response()
}

async fn import_history_route(
    State(st): State<Arc<LocalSessionsState>>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    payload: Option<Json<ImportHistoryBody>>,
) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    let Some(sess) = st.store.get_session(&session_id).ok().flatten() else { return json_error(StatusCode::NOT_FOUND, "session not found"); };
    if sess.running { return json_error(StatusCode::CONFLICT, "wait for the active operation to finish before importing provider history"); }
    let body = payload.map(|Json(b)| b).unwrap_or_default();
    let Some(pid) = sess.provider_session_id.as_deref() else {
        return Json(serde_json::json!({ "ok": true, "imported": 0, "skipped": 0, "source_path": null })).into_response();
    };
    let (imported, skipped, src) = st.import_transcript_events(&session_id, sess.backend, pid, body.force, body.limit);
    Json(serde_json::json!({ "ok": true, "imported": imported, "skipped": skipped, "source_path": src })).into_response()
}

async fn prune_duplicates_route(
    State(st): State<Arc<LocalSessionsState>>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    payload: Option<Json<PruneBody>>,
) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    let Some(sess) = st.store.get_session(&session_id).ok().flatten() else { return json_error(StatusCode::NOT_FOUND, "session not found"); };
    if sess.running { return json_error(StatusCode::CONFLICT, "wait for the active turn to finish before pruning history"); }
    let dry_run = payload.map(|Json(b)| b.dry_run).unwrap_or(true);
    let events = load_all_events_asc(&st.store, &session_id).unwrap_or_default();
    let mut seen: HashSet<(String, String, String)> = HashSet::new();
    let mut dup_seqs = Vec::new();
    for ev in &events {
        if !ev.imported { continue; }
        let body = ev.prompt.clone().or_else(|| ev.text.clone()).unwrap_or_default();
        if !seen.insert((ev.event_type.clone(), body, ev.ts.clone())) {
            dup_seqs.push(ev.seq);
        }
    }
    Json(serde_json::json!({ "ok": true, "dry_run": dry_run, "duplicate_count": dup_seqs.len(), "removed_seqs": dup_seqs })).into_response()
}

async fn reload_history_route(
    State(st): State<Arc<LocalSessionsState>>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    let Some(sess) = st.store.get_session(&session_id).ok().flatten() else { return json_error(StatusCode::NOT_FOUND, "session not found"); };
    if sess.running { return json_error(StatusCode::CONFLICT, "wait for the active turn to finish before reloading history"); }
    let imported = match sess.provider_session_id.as_deref() {
        Some(pid) => st.import_transcript_events(&session_id, sess.backend, pid, false, None).0,
        None => 0,
    };
    let latest = st.store.get_session(&session_id).ok().flatten().unwrap_or(sess);
    Json(serde_json::json!({ "ok": true, "session": latest, "imported": imported, "removed": [] })).into_response()
}

async fn reorder_session_route(
    State(st): State<Arc<LocalSessionsState>>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    payload: Result<Json<ReorderSessionBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(r) = check_auth(&st.store, &headers) { return r; }
    let Json(body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    match tokio::task::spawn_blocking(move || {
        match st.store.apply_session_order(SessionOrder::Move {
            id: &session_id,
            target_id: body.target_id.as_deref(),
            after: body.placement.as_deref() == Some("after"),
            direction: body.direction.as_deref(),
            folder: body.target_folder.as_deref(),
        }) {
            Ok(Some(sessions)) => Json(serde_json::json!({ "sessions": sessions })).into_response(),
            Ok(None) => json_error(StatusCode::NOT_FOUND, "session not found"),
            Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    }).await {
        Ok(response) => response,
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

fn parse_backend(s: &str) -> Option<Backend> {
    match s {
        "claude" => Some(Backend::Claude), "codex" => Some(Backend::Codex),
        "cursor" => Some(Backend::Cursor), "gemini" => Some(Backend::Gemini), "opencode" => Some(Backend::OpenCode),
        _ => None,
    }
}

fn collect_jsonl_files(root: &FsPath, excluded_dir: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else { return; };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if p.file_name().and_then(|n| n.to_str()) != Some(excluded_dir) {
                collect_jsonl_files(&p, excluded_dir, out);
            }
        } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            out.push(p);
        }
    }
}

fn file_mtime_iso(path: &FsPath) -> String {
    path.metadata().ok().and_then(|m| m.modified().ok())
        .map(|t| DateTime::<Utc>::from(t).to_rfc3339())
        .unwrap_or_else(|| Utc::now().to_rfc3339())
}

fn scan_claude_projects(root: &FsPath, owned: &HashSet<(String, String)>) -> Vec<LocalSessionCandidate> {
    let mut files = Vec::new();
    collect_jsonl_files(root, "subagents", &mut files);
    let mut out = Vec::new();
    for path in files {
        let Some(pid) = path.file_stem().and_then(|s| s.to_str()).map(str::trim).filter(|s| !s.is_empty()) else { continue };
        if owned.contains(&("claude".into(), pid.to_string())) { continue; }
        let (mut cwd, mut label, mut is_sidechain) = (None, None, false);
        if let Ok(f) = File::open(&path) {
            for line in BufReader::new(f).lines().take(120).flatten() {
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                if v.get("isSidechain").and_then(|x| x.as_bool()) == Some(true) { is_sidechain = true; break; }
                if cwd.is_none() { cwd = v.get("cwd").and_then(|x| x.as_str()).map(ToString::to_string); }
                if label.is_none() && v.get("type").and_then(|x| x.as_str()) == Some("user") {
                    label = extract_text_field(v.get("message").and_then(|m| m.get("content")).or_else(|| v.get("content")));
                }
            }
        }
        if is_sidechain { continue; }
        out.push(LocalSessionCandidate {
            provider_session_id: pid.to_string(),
            backend: "claude".into(),
            label: label.unwrap_or_else(|| format!("Claude chat {}", &pid[..pid.len().min(8)])),
            updated_at: file_mtime_iso(&path),
            cwd,
            transcript_path: Some(path.to_string_lossy().to_string()),
        });
    }
    out
}

fn scan_codex_sessions(root: &FsPath, index_path: &FsPath, owned: &HashSet<(String, String)>) -> Vec<LocalSessionCandidate> {
    let mut names: HashMap<String, String> = HashMap::new();
    if let Ok(f) = File::open(index_path) {
        for line in BufReader::new(f).lines().take(5000).flatten() {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if let (Some(id), Some(name)) = (v.get("id").and_then(|x| x.as_str()), v.get("thread_name").and_then(|x| x.as_str())) {
                    names.insert(id.to_string(), name.trim().to_string());
                }
            }
        }
    }
    let mut files = Vec::new();
    collect_jsonl_files(root, "archived_sessions", &mut files);
    let mut out = Vec::new();
    for path in files {
        let (mut pid, mut cwd, mut preview, mut subagent) = (None, None, None, false);
        if let Ok(f) = File::open(&path) {
            for line in BufReader::new(f).lines().take(200).flatten() {
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                if v.get("type").and_then(|x| x.as_str()) == Some("session_meta") {
                    if let Some(p) = v.get("payload").and_then(|x| x.as_object()) {
                        if p.get("parent_thread_id").and_then(|x| x.as_str()).is_some() { subagent = true; break; }
                        pid = p.get("id").or_else(|| p.get("session_id")).and_then(|x| x.as_str()).map(ToString::to_string);
                        cwd = p.get("cwd").and_then(|x| x.as_str()).map(ToString::to_string);
                    }
                } else if preview.is_none() && v.get("type").and_then(|x| x.as_str()) == Some("response_item") {
                    if v.get("payload").and_then(|p| p.get("role")).and_then(|r| r.as_str()) == Some("user") {
                        preview = extract_text_field(v.get("payload").and_then(|p| p.get("content")));
                    }
                }
            }
        }
        if subagent { continue; }
        let Some(pid) = pid else { continue };
        if owned.contains(&("codex".into(), pid.clone())) { continue; }
        let label = names.get(&pid).cloned().or(preview).unwrap_or_else(|| format!("Codex chat {}", &pid[..pid.len().min(8)]));
        out.push(LocalSessionCandidate {
            provider_session_id: pid, backend: "codex".into(), label,
            updated_at: file_mtime_iso(&path), cwd, transcript_path: Some(path.to_string_lossy().to_string()),
        });
    }
    out
}

fn scan_dir_sessions(root: &FsPath, backend: &str, owned: &HashSet<(String, String)>) -> Vec<LocalSessionCandidate> {
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new(); };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        let pid = p.file_stem().and_then(|s| s.to_str()).unwrap_or("").trim().to_string();
        if pid.is_empty() || pid.starts_with('.') || owned.contains(&(backend.into(), pid.clone())) { continue; }
        out.push(LocalSessionCandidate {
            provider_session_id: pid.clone(),
            backend: backend.into(),
            label: format!("{} chat {}", backend, &pid[..pid.len().min(8)]),
            updated_at: file_mtime_iso(&p),
            cwd: None,
            transcript_path: Some(p.to_string_lossy().to_string()),
        });
    }
    out
}

fn find_transcript_path(roots: &LocalSessionRoots, backend: Backend, provider_id: &str) -> Option<PathBuf> {
    match backend {
        Backend::Claude => {
            let mut files = Vec::new();
            collect_jsonl_files(&roots.claude_projects, "subagents", &mut files);
            files.into_iter().find(|p| p.file_stem().and_then(|s| s.to_str()) == Some(provider_id))
        }
        Backend::Codex => {
            let mut files = Vec::new();
            collect_jsonl_files(&roots.codex_sessions, "archived_sessions", &mut files);
            files.into_iter().find(|p| p.to_string_lossy().contains(provider_id))
        }
        Backend::Cursor => std::fs::read_dir(&roots.cursor_chats).ok()?.flatten().map(|e| e.path()).find(|p| p.file_stem().and_then(|s| s.to_str()) == Some(provider_id)),
        Backend::Gemini => std::fs::read_dir(&roots.gemini_conversations).ok()?.flatten().map(|e| e.path()).find(|p| p.file_stem().and_then(|s| s.to_str()) == Some(provider_id)),
        Backend::OpenCode => None,
    }
}

fn parse_transcript_messages(path: &FsPath, backend: Backend) -> Vec<(String, String, String)> {
    let Ok(f) = File::open(path) else { return Vec::new(); };
    let mut out = Vec::new();
    for line in BufReader::new(f).lines().flatten() {
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        let ts = v.get("timestamp").and_then(|x| x.as_str()).map(ToString::to_string).unwrap_or_else(|| Utc::now().to_rfc3339());
        match backend {
            Backend::Claude => match v.get("type").and_then(|x| x.as_str()) {
                Some("user") => if let Some(t) = extract_text_field(v.get("message").and_then(|m| m.get("content")).or_else(|| v.get("content"))) {
                    out.push(("turn_started".into(), t, ts));
                },
                Some("assistant") => if let Some(t) = extract_text_field(v.get("message").and_then(|m| m.get("content"))) {
                    out.push(("assistant_text".into(), t, ts));
                },
                _ => {}
            },
            Backend::Codex => if v.get("type").and_then(|x| x.as_str()) == Some("response_item") {
                if let Some(p) = v.get("payload") {
                    let role = p.get("role").and_then(|r| r.as_str());
                    if let Some(t) = extract_text_field(p.get("content")) {
                        if role == Some("user") { out.push(("turn_started".into(), t, ts)); }
                        else if role == Some("assistant") { out.push(("assistant_text".into(), t, ts)); }
                    }
                }
            },
            _ => {}
        }
    }
    out
}

fn extract_text_field(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) => { let t = s.trim(); (!t.is_empty()).then(|| t.chars().take(4000).collect()) }
        Value::Array(arr) => {
            let joined: Vec<&str> = arr.iter().filter_map(|item| item.get("text").and_then(|t| t.as_str())).collect();
            let s = joined.join("\n");
            let t = s.trim();
            (!t.is_empty()).then(|| t.chars().take(4000).collect())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_order_file_restores_once_without_replacing_newer_patches() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("existing.db");
        let open = || Arc::new(ServerStore::open_isolated(db.to_str().unwrap(), "test".into(), String::new()).unwrap());
        let store = open();
        let chat = store.create_session(None, "existing".into(), Backend::Codex, None, None, None, None).unwrap();
        let path = dir.path().join("session_orders.json");
        crate::surfaces_folders::atomic_write_json(&path, &BTreeMap::from([(chat.id.clone(), 42)])).unwrap();
        let original = std::fs::read(&path).unwrap();
        let _ = LocalSessionsState::from_store(store.clone());
        assert_eq!(store.get_session(&chat.id).unwrap().unwrap().sort_order, 42);
        store.patch_session(&chat.id, &serde_json::json!({"sort_order": 5})).unwrap();
        drop(store);
        let reopened = open();
        let _ = LocalSessionsState::from_store(reopened.clone());
        assert_eq!(reopened.get_session(&chat.id).unwrap().unwrap().sort_order, 5);
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[tokio::test]
    async fn failed_order_rolls_back_folder_ranks_and_revision_even_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("order.db");
        let open = || Arc::new(ServerStore::open_isolated(db.to_str().unwrap(), "test".into(), String::new()).unwrap());
        let store = open();
        let chats = ["A", "B", "C"].map(|name| {
            store.create_session(None, name.into(), Backend::Codex, None, None, None, None).unwrap()
        });
        let state = Arc::new(LocalSessionsState::from_store(store.clone()));
        let before = store.list_sessions_summary_http_cached().unwrap();
        let lsn = store.global_lsn();
        let mut changes = store.subscribe_session_changes();
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TRIGGER fail_sort BEFORE UPDATE ON sessions WHEN NEW.sort_order = 20
            BEGIN SELECT RAISE(ABORT, 'test sort failure'); END;").unwrap();
        let result = reorder_session_route(State(state), Path(chats[2].id.clone()), HeaderMap::new(), Ok(Json(ReorderSessionBody {
            target_folder: Some("moved".into()), target_id: Some(chats[0].id.clone()), ..Default::default()
        }))).await;
        assert_eq!(result.status(), StatusCode::INTERNAL_SERVER_ERROR);
        conn.execute_batch("DROP TRIGGER fail_sort").unwrap();
        assert_eq!(store.global_lsn(), lsn);
        assert_eq!(store.list_sessions_summary_http_cached().unwrap(), before);
        assert!(changes.try_recv().is_err());
        drop(store);
        let reopened = open();
        let _ = LocalSessionsState::from_store(reopened.clone());
        assert_eq!(reopened.list_sessions_summary_http_cached().unwrap(), before);
        assert_eq!(reopened.global_lsn(), lsn);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn concurrent_summary_reads_never_cache_a_partially_reordered_list() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open_isolated(
            dir.path().join("order.db").to_str().unwrap(), "test".into(), "token".into(),
        ).unwrap());
        let chats: Vec<_> = (0..96).map(|n| {
            store.create_session(None, format!("Chat {n}"), Backend::Codex, None, None, None, None).unwrap()
        }).collect();
        let mut changes = store.subscribe_summaries();
        let batch = store.subscribe_session_changes();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api/sessions", listener.local_addr().unwrap());
        let app = crate::http_compat::build_router(store.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let list = || async {
            let result: Value = client.get(format!("{url}?summary=true")).bearer_auth("token")
                .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
            result["sessions"].as_array().unwrap().iter()
                .map(|s| s["sort_order"].as_i64().unwrap()).collect::<Vec<_>>()
        };
        let initial = list().await;
        let ordered: Vec<_> = (1..=chats.len() as i64).map(|n| n * 10).collect();
        let reader = || async {
            for _ in 0..6 {
                let ranks = list().await;
                assert!(ranks == initial || ranks == ordered, "partial reorder: {ranks:?}");
            }
        };
        let drag = client.post(format!("{url}/{}/order", chats.last().unwrap().id)).bearer_auth("token")
            .json(&serde_json::json!({"target_id": chats[0].id, "placement": "before"})).send();
        let (result, _, _) = tokio::join!(drag, reader(), reader());
        result.unwrap().error_for_status().unwrap();
        assert_eq!(list().await, ordered);
        assert_eq!(batch.len(), 1);
        for _ in &chats {
            let session = changes.try_recv().unwrap();
            assert_eq!(session.sort_order, store.get_session(&session.id).unwrap().unwrap().sort_order);
        }
        server.abort();
    }

    #[tokio::test]
    async fn reordered_chats_survive_refresh_summary_cache_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("order.db");
        let open = || Arc::new(ServerStore::open_isolated(db.to_str().unwrap(), "test".into(), "token".into()).unwrap());
        let seed = open();
        let [a, b, c] = ["A", "B", "C"].map(|name| {
            seed.create_session(None, name.into(), Backend::Codex, None, None, None, None).unwrap()
        });
        drop(seed);

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for restart in [false, true] {
            let store = open();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/api/sessions", listener.local_addr().unwrap());
            let app = crate::http_compat::build_router(store.clone());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let expected = [(&c.id, 10), (&a.id, 20), (&b.id, 30)];
            if !restart {
                let warm = client.get(format!("{url}?summary=true")).bearer_auth("token").send().await.unwrap();
                let etag = warm.headers()["etag"].clone();
                let order: Value = client.post(format!("{url}/{}/order", c.id)).bearer_auth("token")
                    .json(&serde_json::json!({"target_id": a.id, "placement": "before"}))
                    .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
                assert_eq!(order["sessions"][0]["id"], c.id);
                let refresh = client.get(format!("{url}?summary=true")).bearer_auth("token")
                    .header("If-None-Match", etag).send().await.unwrap();
                assert_eq!(refresh.status(), StatusCode::OK);
            }
            for query in ["?summary=true", ""] {
                let result: Value = client.get(format!("{url}{query}")).bearer_auth("token")
                    .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
                for (row, (id, rank)) in expected.iter().enumerate() {
                    assert_eq!(result["sessions"][row]["id"], **id);
                    assert_eq!(result["sessions"][row]["sort_order"], *rank);
                }
            }
            let detail: Value = client.get(format!("{url}/{}", c.id)).bearer_auth("token")
                .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
            assert_eq!(detail["session"]["sort_order"], 10);
            assert_eq!(detail["session"]["updated_at"], c.updated_at.as_deref().unwrap());
            server.abort();
            let _ = server.await;
        }
    }

    #[tokio::test]
    async fn local_sessions_scan_bulk_import_order_and_subagent_limit() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let roots = LocalSessionRoots::from_base(&home);
        std::fs::create_dir_all(roots.claude_projects.join("proj1")).unwrap();
        std::fs::write(
            roots.claude_projects.join("proj1").join("claude_abc123.jsonl"),
            concat!(
                r#"{"type":"user","cwd":"/tmp","timestamp":"2026-06-01T10:00:00Z","message":{"content":"Fix bug"}}"#, "\n",
                r#"{"type":"assistant","timestamp":"2026-06-01T10:01:00Z","message":{"content":[{"type":"text","text":"Fixed!"}]}}"#, "\n"
            ),
        ).unwrap();
        std::fs::create_dir_all(&roots.codex_sessions).unwrap();
        std::fs::write(
            roots.codex_sessions.join("rollout-codex_xyz789.jsonl"),
            r#"{"type":"session_meta","payload":{"id":"codex_xyz789","cwd":"/tmp"}}"#,
        ).unwrap();

        let store = Arc::new(ServerStore::open(dir.path().join("ls.sqlite3").to_str().unwrap(), "test".into(), String::new()).unwrap());
        let st = Arc::new(LocalSessionsState::new(store.clone(), dir.path().to_path_buf(), roots));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router_with_state(st);
        tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let (base, client) = (format!("http://{}", addr), reqwest::Client::new());

        // 1. Scan finds both Claude and Codex sessions
        let body: Value = client.get(format!("{}/api/local-sessions", base)).send().await.unwrap().json().await.unwrap();
        assert_eq!(body["sessions"].as_array().unwrap().len(), 2);

        // 2. Bulk import Claude session -> owned, disappears from scan!
        let imp: Value = client.post(format!("{}/api/sessions/bulk-import", base))
            .json(&serde_json::json!({"items": [{"backend": "claude", "provider_session_id": "claude_abc123"}]}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(imp["results"][0]["ok"], true);
        assert_eq!(imp["results"][0]["imported"], 2);
        let sid1 = imp["results"][0]["session_id"].as_str().unwrap().to_string();

        let body2: Value = client.get(format!("{}/api/local-sessions", base)).send().await.unwrap().json().await.unwrap();
        assert_eq!(body2["sessions"].as_array().unwrap().len(), 1);

        // 3. Reorder sessions via POST /api/sessions/:id/order
        let s2 = store.create_session(None, "Second".into(), Backend::Codex, None, None, None, None).unwrap();
        let ord: Value = client.post(format!("{}/api/sessions/{}/order", base, s2.id))
            .json(&serde_json::json!({"target_id": sid1, "placement": "before"}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(ord["sessions"][0]["id"], s2.id);

        // 4. Subagent limit version gate (>= 2.1.217)
        let old = project_subagent_limit_control(Backend::Claude, Some("2.1.216"));
        assert!(!old.supported);
        assert_eq!(old.reason.as_deref(), Some("claude_version_unsupported"));
        assert_eq!(old.applies_to, "next_idle_provider_start");
        assert_eq!(validate_session_subagent_limit(Backend::Claude, Some("2.1.216"), Some(4)).unwrap_err().0, StatusCode::CONFLICT);
        assert_eq!(validate_session_subagent_limit(Backend::Claude, Some("2.1.217"), Some(4)).unwrap(), Some(4));
        assert_eq!(validate_session_subagent_limit(Backend::Claude, Some("2.1.217"), Some(0)).unwrap_err().0, StatusCode::UNPROCESSABLE_ENTITY);
    }
}
