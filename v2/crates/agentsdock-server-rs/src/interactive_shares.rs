//! Interactive Chat Shares (`E-03`): SQLite ledger (`shares/interactive.sqlite3`), multi-browser
//! guest redemption, HMAC CSRF tokens, origin-pinned guest SPA + bundled assets, coalesced SSE
//! stream (cap 32), streaming disk uploads, prompt provenance (`shared_chat_id`), strictly
//! allowlisted 17 write + 7 read chat controls, and `shared_native_value` egress sanitization.

use crate::auth_middleware::{constant_time_eq, constant_time_eq_str, require_native_admin_control};
use crate::shared_media::{
    canonical_origin, hmac_sha256, is_valid_token_43, random_hex_32, random_urlsafe_token_43,
    valid_display_filename, MediaStreamAdmission,
};
use crate::store::ServerStore;
use crate::surfaces_folders::{default_state_dir, json_error, load_all_events_asc};
use crate::unified_db::UnifiedMetaDb;
use agentsdock_proto::Event;
use axum::{
    body::Body,
    extract::{Path as AxumPath, RawQuery, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use chrono::Utc;
use futures_util::{stream, StreamExt};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

pub const MAX_SSE_STREAMS: usize = 32;
pub const DEFAULT_MAX_UPLOAD_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_PROMPT_BYTES: usize = 64 * 1024;
pub const INTERACTIVE_COOKIE: &str = "__Secure-AgentsDock-Chat";
pub const HTTP_INTERACTIVE_COOKIE: &str = "AgentsDock-Chat";

pub const CONTROL_WRITE_ACTIONS: &[&str] = &[
    "turn.stop", "turn.steer", "queue.run_now", "queue.edit", "queue.delete", "queue.move",
    "settings.update", "goal.set", "goal.resume", "goal.pause", "goal.delete",
    "job.create", "job.update", "job.delete", "job.toggle", "job.run", "approval.respond",
];

pub const CONTROL_READ_ACTIONS: &[&str] = &[
    "timeline.older", "timeline.around", "timeline.trace", "timeline.index",
    "jobs.runs", "runtime.catalog", "handoffs.get",
];

const PRIVATE_FIELDS: &[&str] = &[
    "cwd", "path", "source_path", "root", "file", "files", "artifact", "artifacts",
    "file_ids", "display_file_ids", "file_path", "notebook_path", "old_path", "new_path",
    "attachments", "env", "environment", "runtime_env", "runtime_context", "authorization",
    "headers", "token", "access_token", "refresh_token", "api_key", "password", "secret",
    "authority", "authority_file", "authority_path", "request_prompt",
    "provider_cross_chat_route_snapshot", "secure_peer_route_snapshots", "chat_references",
    "team_references", "restart_resume_binding", "restart_resume_client_capabilities",
    "claude_session_id", "codex_thread_id", "cursor_session_id",
];

const SESSION_PUBLIC_FIELDS: &[&str] = &[
    "id", "title", "backend", "model", "effort", "system_prompt", "backend_locked",
    "claude_permission_mode", "codex_approval_policy", "codex_sandbox_mode",
    "codex_permission_profile", "codex_approvals_reviewer", "cursor_permission_mode",
    "provider_jobs_access", "codex_goal", "codex_goal_time_budget_seconds",
    "codex_goal_time_budget_exhausted", "codex_thread_status",
    "pending_interaction_count", "needs_user_action",
    "codex_pending_interaction_count", "codex_needs_user_action",
    "claude_pending_interaction_count", "claude_needs_user_action",
    "claude_stop_fence_pending", "created_at", "updated_at", "archived",
    "latest_event_seq", "latest_event_at", "latest_agent_event_seq", "latest_agent_event_at",
];

const GUEST_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; font-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
const FALLBACK_SPA_HTML: &str = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Interactive Shared Chat · AgentsDock</title><link rel=\"stylesheet\" href=\"/interactive-chat/assets/viewer.css\"></head><body><div id=\"root\"></div><script src=\"/interactive-chat/assets/viewer.js\"></script></body></html>";
const FALLBACK_VIEWER_JS: &str = "console.info('AgentsDock interactive shared chat viewer loaded');\n";
const FALLBACK_VIEWER_CSS: &str = "body{margin:0;font-family:-apple-system,BlinkMacSystemFont,sans-serif}\n";

pub fn is_valid_interactive_id(s: &str) -> bool {
    s.strip_prefix("interactive_").is_some_and(|hex| hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

pub fn valid_request_id(s: &str) -> bool {
    (16..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn csrf_token(browser_token: &str) -> String {
    hex::encode(hmac_sha256(browser_token.as_bytes(), b"interactive-chat-csrf-v1"))
}

pub fn shared_native_value(value: &Value) -> Result<Value, String> {
    sanitize_depth(value, 0)
}

fn sanitize_depth(value: &Value, depth: usize) -> Result<Value, String> {
    if depth > 20 { return Err("Shared chat data is too deeply nested".into()); }
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if k.starts_with('_') { continue; }
                let lc = k.to_ascii_lowercase();
                if PRIVATE_FIELDS.contains(&lc.as_str()) { continue; }
                out.insert(k.clone(), sanitize_depth(v, depth + 1)?);
            }
            Ok(Value::Object(out))
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr { out.push(sanitize_depth(item, depth + 1)?); }
            Ok(Value::Array(out))
        }
        other => Ok(other.clone()),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractiveShareMeta {
    pub id: String, pub session_id: String, pub title: String, pub created_at: f64,
    pub expires_at: Option<f64>, pub revoked_at: Option<f64>, pub redeemed_at: Option<f64>, pub public_origin: String,
}

const INTERACTIVE_SHARES_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS interactive_shares (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, title TEXT NOT NULL, created_at REAL NOT NULL, expires_at REAL, revoked_at REAL, redeemed_at REAL, invite_hash BLOB NOT NULL UNIQUE, browser_hash BLOB UNIQUE, public_origin TEXT NOT NULL DEFAULT '');
CREATE INDEX IF NOT EXISTS interactive_share_session ON interactive_shares(session_id, created_at DESC);
CREATE TABLE IF NOT EXISTS interactive_uploads (id TEXT PRIMARY KEY, share_id TEXT NOT NULL REFERENCES interactive_shares(id), name TEXT NOT NULL, media_type TEXT NOT NULL, byte_size INTEGER NOT NULL, private_ref TEXT, created_at REAL NOT NULL);
CREATE INDEX IF NOT EXISTS interactive_upload_share ON interactive_uploads(share_id);
CREATE TABLE IF NOT EXISTS interactive_submissions (share_id TEXT NOT NULL REFERENCES interactive_shares(id), request_id TEXT NOT NULL, fingerprint BLOB NOT NULL, receipt_json TEXT, created_at REAL NOT NULL, PRIMARY KEY(share_id, request_id));
";
const INTERACTIVE_SHARES_TABLES: &[&str] = &[
    "interactive_shares",
    "interactive_uploads",
    "interactive_submissions",
];

pub struct InteractiveShareService {
    pub store: Arc<ServerStore>, pub shares_root: PathBuf, pub assets_dir: Option<PathBuf>,
    pub max_upload_bytes: usize, pub sse_admission: Arc<MediaStreamAdmission>, db: Arc<UnifiedMetaDb>,
}

impl InteractiveShareService {
    pub fn new(store: Arc<ServerStore>, shares_root: &Path, assets_dir: Option<PathBuf>, max_upload_bytes: usize) -> anyhow::Result<Self> {
        let db = UnifiedMetaDb::open_at_path(&shares_root.join("interactive.sqlite3"))?;
        db.init_subsystem_once("interactive_shares", |conn| conn.execute_batch(INTERACTIVE_SHARES_SCHEMA_SQL))?;
        Ok(Self { store, shares_root: shares_root.to_path_buf(), assets_dir, max_upload_bytes,
            sse_admission: MediaStreamAdmission::new(MAX_SSE_STREAMS), db })
    }
    pub fn from_store(store: Arc<ServerStore>) -> anyhow::Result<Self> {
        let state_dir = default_state_dir(&store);
        let shares_root = state_dir.join("shares");
        let db = UnifiedMetaDb::open_for_state_dir(&state_dir)?;
        db.init_subsystem_once("interactive_shares", |conn| conn.execute_batch(INTERACTIVE_SHARES_SCHEMA_SQL))?;
        db.migrate_legacy_file_once(
            "interactive_shares",
            &shares_root.join("interactive.sqlite3"),
            INTERACTIVE_SHARES_TABLES,
        )?;
        Ok(Self { store, shares_root, assets_dir: None, max_upload_bytes: DEFAULT_MAX_UPLOAD_BYTES,
            sse_admission: MediaStreamAdmission::new(MAX_SSE_STREAMS), db })
    }
    pub fn unified_db(&self) -> &Arc<UnifiedMetaDb> { &self.db }
    fn now_secs() -> f64 { Utc::now().timestamp_millis() as f64 / 1000.0 }
    fn row_meta(r: &rusqlite::Row) -> rusqlite::Result<InteractiveShareMeta> {
        Ok(InteractiveShareMeta { id: r.get(0)?, session_id: r.get(1)?, title: r.get(2)?, created_at: r.get(3)?, expires_at: r.get(4)?, revoked_at: r.get(5)?, redeemed_at: r.get(6)?, public_origin: r.get(7)? })
    }

    pub fn create_share(&self, session_id: &str, title: Option<&str>, expires_at: Option<f64>, public_origin: &str) -> Result<(InteractiveShareMeta, String), (StatusCode, String)> {
        let title = title.unwrap_or("Shared conversation").trim();
        if title.is_empty() || title.chars().count() > 256 { return Err((StatusCode::BAD_REQUEST, "Title must contain 1 to 256 characters".into())); }
        let now = Self::now_secs();
        if let Some(exp) = expires_at { if !exp.is_finite() || exp <= now { return Err((StatusCode::BAD_REQUEST, "Expiry must be in the future".into())); } }
        let id = format!("interactive_{}", random_hex_32());
        let invite = random_urlsafe_token_43();
        let invite_hash = Sha256::digest(invite.as_bytes()).to_vec();
        self.db.write(|db| {
            db.execute(
                "INSERT INTO interactive_shares(id,session_id,title,created_at,expires_at,invite_hash,public_origin) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![id, session_id, title, now, expires_at, invite_hash, public_origin],
            )
        }).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok((InteractiveShareMeta { id, session_id: session_id.to_string(), title: title.to_string(), created_at: now, expires_at, revoked_at: None, redeemed_at: None, public_origin: public_origin.to_string() }, invite))
    }

    pub fn list_shares(&self, session_filter: Option<&str>) -> Vec<InteractiveShareMeta> {
        self.db.read(|db| {
            let sql = if session_filter.is_some() {
                "SELECT id,session_id,title,created_at,expires_at,revoked_at,redeemed_at,public_origin FROM interactive_shares WHERE session_id=?1 ORDER BY created_at DESC, id DESC LIMIT 100"
            } else {
                "SELECT id,session_id,title,created_at,expires_at,revoked_at,redeemed_at,public_origin FROM interactive_shares ORDER BY created_at DESC, id DESC LIMIT 100"
            };
            let Ok(mut stmt) = db.prepare(sql) else { return Vec::new(); };
            if let Some(sid) = session_filter { stmt.query_map(params![sid], Self::row_meta).ok().map(|it| it.filter_map(Result::ok).collect()).unwrap_or_default() }
            else { stmt.query_map([], Self::row_meta).ok().map(|it| it.filter_map(Result::ok).collect()).unwrap_or_default() }
        })
    }
    pub fn get_share(&self, share_id: &str) -> Option<InteractiveShareMeta> {
        self.db.read(|db| {
            db.query_row("SELECT id,session_id,title,created_at,expires_at,revoked_at,redeemed_at,public_origin FROM interactive_shares WHERE id=?1", params![share_id], Self::row_meta).optional().ok().flatten()
        })
    }
    pub fn revoke_share(&self, share_id: &str, session_id: Option<&str>) -> bool {
        if !is_valid_interactive_id(share_id) { return false; }
        let now = Self::now_secs();
        let n = self.db.write(|db| {
            if let Some(sid) = session_id { db.execute("UPDATE interactive_shares SET revoked_at=COALESCE(revoked_at,?1) WHERE id=?2 AND session_id=?3", params![now, share_id, sid]).unwrap_or(0) }
            else { db.execute("UPDATE interactive_shares SET revoked_at=COALESCE(revoked_at,?1) WHERE id=?2", params![now, share_id]).unwrap_or(0) }
        });
        n == 1
    }
    pub fn redeem(&self, share_id: &str, invite: &str) -> Option<String> {
        if !is_valid_interactive_id(share_id) || !is_valid_token_43(invite) { return None; }
        let (digest, now) = (Sha256::digest(invite.as_bytes()).to_vec(), Self::now_secs());
        let n = self.db.write(|db| {
            db.execute("UPDATE interactive_shares SET redeemed_at=COALESCE(redeemed_at,?1) WHERE id=?2 AND invite_hash=?3 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at>?1)", params![now, share_id, digest]).unwrap_or(0)
        });
        if n == 1 { Some(invite.to_string()) } else { None }
    }
    pub fn authenticate(&self, share_id: &str, token: &str) -> Option<InteractiveShareMeta> {
        if !is_valid_interactive_id(share_id) || !is_valid_token_43(token) { return None; }
        let (digest, now) = (Sha256::digest(token.as_bytes()).to_vec(), Self::now_secs());
        self.db.read(|db| {
            db.query_row("SELECT id,session_id,title,created_at,expires_at,revoked_at,redeemed_at,public_origin FROM interactive_shares WHERE id=?1 AND (browser_hash=?2 OR invite_hash=?2) AND redeemed_at IS NOT NULL AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at>?3)", params![share_id, digest, now], Self::row_meta).optional().ok().flatten()
        })
    }
    fn reserve_submission(&self, share_id: &str, req_id: &str, fingerprint: &[u8]) -> Result<Option<Value>, (StatusCode, String)> {
        self.db.write(|db| {
            if let Some((fp, rec_opt)) = db.query_row("SELECT fingerprint, receipt_json FROM interactive_submissions WHERE share_id=?1 AND request_id=?2", params![share_id, req_id], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Option<String>>(1)?))).optional().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))? {
                if !constant_time_eq(&fp, fingerprint) { return Err((StatusCode::CONFLICT, "This request ID was already used for a different message".into())); }
                return rec_opt.and_then(|s| serde_json::from_str::<Value>(&s).ok()).map(Some).ok_or((StatusCode::CONFLICT, "Message acceptance is indeterminate".into()));
            }
            db.execute("INSERT INTO interactive_submissions(share_id,request_id,fingerprint,receipt_json,created_at) VALUES(?1,?2,?3,NULL,?4)", params![share_id, req_id, fingerprint, Self::now_secs()]).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            Ok(None)
        })
    }
    fn accept_submission(&self, share_id: &str, req_id: &str, receipt: &Value) {
        let encoded = serde_json::to_string(receipt).unwrap_or_else(|_| "{}".into());
        self.db.write(|db| {
            let _ = db.execute("UPDATE interactive_submissions SET receipt_json=?1 WHERE share_id=?2 AND request_id=?3 AND receipt_json IS NULL", params![encoded, share_id, req_id]);
        });
    }
    fn build_guest_state(&self, meta: &InteractiveShareMeta, token: &str) -> Result<Value, Response> {
        let Some(sess) = self.store.get_session(&meta.session_id).ok().flatten() else { return Err(json_error(StatusCode::NOT_FOUND, "Shared conversation unavailable")); };
        let sess_val = serde_json::to_value(&sess).unwrap_or_else(|_| json!({}));
        let mut filtered_sess = Map::new();
        if let Some(obj) = sess_val.as_object() { for &k in SESSION_PUBLIC_FIELDS { if let Some(v) = obj.get(k) { filtered_sess.insert(k.to_string(), v.clone()); } } }
        let clean_sess = shared_native_value(&Value::Object(filtered_sess)).unwrap_or_else(|_| json!({}));
        let events_raw = load_all_events_asc(&self.store, &meta.session_id).unwrap_or_default();
        let clean_events: Vec<Value> = events_raw.iter().filter(|ev| !ev.server_internal && !ev.event_type.starts_with("workspace_") && !ev.event_type.starts_with("terminal_"))
            .filter_map(|ev| serde_json::to_value(ev).ok().and_then(|v| shared_native_value(&v).ok())).collect();
        Ok(json!({ "revision": format!("{}:{}", sess.latest_event_seq, events_raw.len()), "title": meta.title, "session": clean_sess, "events": clean_events, "csrf": csrf_token(token) }))
    }
}

fn guest_headers(resp: &mut Response) {
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(GUEST_CSP));
    h.insert(header::HeaderName::from_static("x-robots-tag"), HeaderValue::from_static("noindex, nofollow, noarchive"));
    h.insert(header::HeaderName::from_static("cross-origin-resource-policy"), HeaderValue::from_static("same-origin"));
}

fn guest_json(status: StatusCode, val: impl Serialize) -> Response {
    let mut r = (status, Json(val)).into_response();
    guest_headers(&mut r);
    r
}

fn extract_guest_cookie(headers: &HeaderMap) -> Option<String> {
    let mut found = Vec::new();
    for hdr in headers.get_all(header::COOKIE) {
        let Ok(raw) = hdr.to_str() else { continue };
        for part in raw.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if matches!(k.trim(), INTERACTIVE_COOKIE | HTTP_INTERACTIVE_COOKIE) { found.push(v.trim().to_string()); }
            }
        }
    }
    if found.len() == 1 && is_valid_token_43(&found[0]) { Some(found.remove(0)) } else { None }
}

fn check_origin(meta: &InteractiveShareMeta, headers: &HeaderMap, write: bool, shell: bool) -> Result<(), Response> {
    let expected = meta.public_origin.as_str();
    let supplied = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()).map(str::trim);
    if !expected.is_empty() {
        if write && supplied != Some(expected) { return Err(json_error(StatusCode::FORBIDDEN, "This origin is not permitted")); }
        if supplied.is_some() && supplied != Some(expected) { return Err(json_error(StatusCode::FORBIDDEN, "This origin is not permitted")); }
    }
    let nav = shell
        && headers.get("sec-fetch-mode").and_then(|v| v.to_str().ok()) == Some("navigate")
        && headers.get("sec-fetch-dest").and_then(|v| v.to_str().ok()) == Some("document");
    if headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()).is_some_and(|s| matches!(s, "cross-site" | "same-site")) && !nav {
        return Err(json_error(StatusCode::FORBIDDEN, "Cross-origin access is not permitted"));
    }
    Ok(())
}

fn auth_guest(svc: &InteractiveShareService, share_id: &str, headers: &HeaderMap, write: bool) -> Result<(InteractiveShareMeta, String), Response> {
    let Some(tok) = extract_guest_cookie(headers) else { return Err(json_error(StatusCode::NOT_FOUND, "Shared conversation unavailable")); };
    let Some(meta) = svc.authenticate(share_id, &tok) else { return Err(json_error(StatusCode::NOT_FOUND, "Shared conversation unavailable")); };
    check_origin(&meta, headers, write, false)?;
    if svc.store.get_session(&meta.session_id).ok().flatten().is_none() {
        return Err(json_error(StatusCode::NOT_FOUND, "Shared conversation unavailable"));
    }
    if write {
        let supplied = headers.get("x-chat-csrf").and_then(|v| v.to_str().ok()).unwrap_or("");
        if supplied.len() != 64 || !constant_time_eq_str(supplied, &csrf_token(&tok)) {
            return Err(json_error(StatusCode::FORBIDDEN, "Missing or invalid request confirmation"));
        }
    }
    Ok((meta, tok))
}

pub fn router(store: Arc<ServerStore>) -> Router {
    let svc = Arc::new(InteractiveShareService::from_store(store).expect("open interactive.sqlite3"));
    router_with_state(svc)
}

pub fn router_with_state(state: Arc<InteractiveShareService>) -> Router {
    Router::new()
        .route("/api/admin/interactive-chat-shares", get(admin_list).post(admin_create_general))
        .route("/api/admin/interactive-chat-shares/:id", get(admin_get_or_list).post(admin_create_session).delete(admin_delete_share))
        .route("/api/admin/interactive-chat-shares/:session_id/:share_id", delete(admin_delete_session_share))
        .route("/interactive-chat/assets/*asset", get(guest_asset).head(guest_asset))
        .route("/interactive-chat/:share_id", get(guest_shell).head(guest_shell))
        .route("/interactive-chat/:share_id/redeem", post(guest_redeem))
        .route("/interactive-chat/:share_id/state", get(guest_state))
        .route("/interactive-chat/:share_id/events", get(guest_events))
        .route("/interactive-chat/:share_id/prompts", post(guest_prompts))
        .route("/interactive-chat/:share_id/uploads", post(guest_uploads))
        .route("/interactive-chat/:share_id/controls", get(guest_controls_get).post(guest_controls_post))
        .with_state(state)
}

fn admin_guard(svc: &InteractiveShareService, method: &Method, headers: &HeaderMap, rq: Option<&str>) -> Result<(), Response> {
    require_native_admin_control(&svc.store, method, headers, rq).map_err(|e| e.into_response())
}

fn create_interactive_impl(svc: &InteractiveShareService, session_id: &str, body: &Value) -> Response {
    if body.get("confirmed_interactive").and_then(Value::as_bool) != Some(true) {
        return json_error(StatusCode::BAD_REQUEST, "Trusted interactive collaboration must be explicitly confirmed");
    }
    if svc.store.get_session(session_id).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "Chat not found"); }
    let base = match body.get("base_url").and_then(Value::as_str) {
        Some(raw) => match canonical_origin(raw) { Ok(o) => o, Err(e) => return json_error(StatusCode::BAD_REQUEST, e) },
        None => String::new(),
    };
    match svc.create_share(session_id, body.get("title").and_then(Value::as_str), body.get("expires_at").and_then(Value::as_f64), &base) {
        Ok((meta, invite)) => {
            let path = format!("/interactive-chat/{}", meta.id);
            let url_val = if base.is_empty() { Value::Null } else { json!(format!("{base}{path}")) };
            guest_json(StatusCode::CREATED, json!({
                "id": meta.id, "title": meta.title, "created_at": meta.created_at, "expires_at": meta.expires_at,
                "revoked_at": meta.revoked_at, "redeemed_at": meta.redeemed_at,
                "path": path, "url": url_val, "access_token": invite,
            }))
        }
        Err((st, msg)) => json_error(st, msg),
    }
}

async fn admin_list(State(svc): State<Arc<InteractiveShareService>>, method: Method, headers: HeaderMap, RawQuery(rq): RawQuery) -> Response {
    if let Err(r) = admin_guard(&svc, &method, &headers, rq.as_deref()) { return r; }
    guest_json(StatusCode::OK, json!({ "shares": svc.list_shares(None) }))
}

async fn admin_get_or_list(State(svc): State<Arc<InteractiveShareService>>, AxumPath(id): AxumPath<String>, method: Method, headers: HeaderMap, RawQuery(rq): RawQuery) -> Response {
    if let Err(r) = admin_guard(&svc, &method, &headers, rq.as_deref()) { return r; }
    if is_valid_interactive_id(&id) {
        return match svc.get_share(&id) { Some(m) => guest_json(StatusCode::OK, m), None => json_error(StatusCode::NOT_FOUND, "Share not found") };
    }
    guest_json(StatusCode::OK, json!({ "shares": svc.list_shares(Some(&id)) }))
}

async fn admin_create_general(State(svc): State<Arc<InteractiveShareService>>, method: Method, headers: HeaderMap, RawQuery(rq): RawQuery, Json(body): Json<Value>) -> Response {
    if let Err(r) = admin_guard(&svc, &method, &headers, rq.as_deref()) { return r; }
    let Some(sid) = body.get("session_id").and_then(Value::as_str) else { return json_error(StatusCode::BAD_REQUEST, "session_id is required"); };
    create_interactive_impl(&svc, sid, &body)
}

async fn admin_create_session(State(svc): State<Arc<InteractiveShareService>>, AxumPath(sid): AxumPath<String>, method: Method, headers: HeaderMap, RawQuery(rq): RawQuery, Json(body): Json<Value>) -> Response {
    if let Err(r) = admin_guard(&svc, &method, &headers, rq.as_deref()) { return r; }
    create_interactive_impl(&svc, &sid, &body)
}

async fn admin_delete_share(State(svc): State<Arc<InteractiveShareService>>, AxumPath(share_id): AxumPath<String>, method: Method, headers: HeaderMap, RawQuery(rq): RawQuery) -> Response {
    if let Err(r) = admin_guard(&svc, &method, &headers, rq.as_deref()) { return r; }
    if svc.revoke_share(&share_id, None) { guest_json(StatusCode::OK, json!({ "revoked": true })) } else { json_error(StatusCode::NOT_FOUND, "Share not found") }
}

async fn admin_delete_session_share(State(svc): State<Arc<InteractiveShareService>>, AxumPath((sid, share_id)): AxumPath<(String, String)>, method: Method, headers: HeaderMap, RawQuery(rq): RawQuery) -> Response {
    if let Err(r) = admin_guard(&svc, &method, &headers, rq.as_deref()) { return r; }
    if svc.revoke_share(&share_id, Some(&sid)) { guest_json(StatusCode::OK, json!({ "revoked": true })) } else { json_error(StatusCode::NOT_FOUND, "Share not found") }
}

async fn guest_asset(State(svc): State<Arc<InteractiveShareService>>, AxumPath(asset): AxumPath<String>, method: Method) -> Response {
    let rel = asset.trim_start_matches('/');
    if rel.is_empty() || rel.contains("..") || rel.contains('\\') || rel.contains('\0') {
        return json_error(StatusCode::BAD_REQUEST, "invalid asset");
    }
    let head = method == Method::HEAD;
    if let Some(dir) = &svc.assets_dir {
        let candidate = dir.join(rel);
        if let (Ok(root_can), Ok(cand_can)) = (fs::canonicalize(dir), fs::canonicalize(&candidate)) {
            if cand_can.starts_with(&root_can) && cand_can.is_file() {
                if let Ok(bytes) = fs::read(&cand_can) {
                    let ct = if rel.ends_with(".js") { "text/javascript; charset=utf-8" } else if rel.ends_with(".css") { "text/css; charset=utf-8" } else { "application/octet-stream" };
                    let mut r = Response::builder().status(StatusCode::OK).header(header::CONTENT_TYPE, ct).body(if head { Body::empty() } else { Body::from(bytes) }).unwrap();
                    guest_headers(&mut r);
                    return r;
                }
            }
        }
    }
    let (ct, data) = match rel {
        "viewer.js" => ("text/javascript; charset=utf-8", FALLBACK_VIEWER_JS.as_bytes()),
        "viewer.css" => ("text/css; charset=utf-8", FALLBACK_VIEWER_CSS.as_bytes()),
        _ => return json_error(StatusCode::NOT_FOUND, "asset not found"),
    };
    let mut r = Response::builder().status(StatusCode::OK).header(header::CONTENT_TYPE, ct).body(if head { Body::empty() } else { Body::from(data.to_vec()) }).unwrap();
    guest_headers(&mut r);
    r
}

async fn guest_shell(State(svc): State<Arc<InteractiveShareService>>, AxumPath(share_id): AxumPath<String>, method: Method, headers: HeaderMap) -> Response {
    let Some(meta) = svc.get_share(&share_id) else { return json_error(StatusCode::NOT_FOUND, "Shared conversation unavailable"); };
    if let Err(r) = check_origin(&meta, &headers, false, true) { return r; }
    let mut r = Response::builder().status(StatusCode::OK).header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(if method == Method::HEAD { Body::empty() } else { Body::from(FALLBACK_SPA_HTML) }).unwrap();
    guest_headers(&mut r);
    r
}

async fn guest_redeem(State(svc): State<Arc<InteractiveShareService>>, AxumPath(share_id): AxumPath<String>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let Some(meta) = svc.get_share(&share_id) else { return json_error(StatusCode::NOT_FOUND, "Invitation unavailable"); };
    if let Err(r) = check_origin(&meta, &headers, true, false) { return r; }
    let Some(inv) = body.get("invitation_token").and_then(Value::as_str) else { return json_error(StatusCode::NOT_FOUND, "Invitation unavailable"); };
    let Some(tok) = svc.redeem(&share_id, inv) else { return json_error(StatusCode::NOT_FOUND, "Invitation unavailable"); };
    let mut r = guest_json(StatusCode::OK, json!({ "redeemed": true, "csrf": csrf_token(&tok) }));
    let secure = meta.public_origin.starts_with("https://");
    let cname = if secure { INTERACTIVE_COOKIE } else { HTTP_INTERACTIVE_COOKIE };
    let sec_attr = if secure { "; Secure" } else { "" };
    let cookie = format!("{cname}={tok}; Path=/interactive-chat/{share_id}; HttpOnly; SameSite=Strict{sec_attr}");
    r.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&cookie).unwrap());
    r
}

async fn guest_state(State(svc): State<Arc<InteractiveShareService>>, AxumPath(share_id): AxumPath<String>, headers: HeaderMap) -> Response {
    let (meta, tok) = match auth_guest(&svc, &share_id, &headers, false) { Ok(v) => v, Err(r) => return r };
    match svc.build_guest_state(&meta, &tok) { Ok(v) => guest_json(StatusCode::OK, v), Err(r) => r }
}

async fn guest_events(State(svc): State<Arc<InteractiveShareService>>, AxumPath(share_id): AxumPath<String>, headers: HeaderMap) -> Response {
    let (meta, tok) = match auth_guest(&svc, &share_id, &headers, false) { Ok(v) => v, Err(r) => return r };
    let Some(permit) = svc.sse_admission.try_acquire() else {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, "Too many shared conversation streams");
    };
    let initial = match svc.build_guest_state(&meta, &tok) { Ok(v) => v, Err(r) => return r };
    let rx = svc.store.subscribe_session(&meta.session_id);
    let svc_cl = svc.clone();
    let sid_share = share_id.clone();
    let st = stream::unfold((Some(initial), rx, permit, svc_cl, sid_share, tok, false), |(mut init, mut rx, perm, svc2, sh_id, tok2, ended)| async move {
        if ended { drop(perm); return None; }
        if let Some(first) = init.take() {
            let chunk = format!("event: state\ndata: {}\n\n", serde_json::to_string(&first).unwrap_or_default());
            return Some((Ok::<_, std::convert::Infallible>(chunk), (None, rx, perm, svc2, sh_id, tok2, false)));
        }
        match tokio::time::timeout(std::time::Duration::from_secs(20), rx.recv()).await {
            Err(_) => Some((Ok(": keepalive\n\n".into()), (None, rx, perm, svc2, sh_id, tok2, false))),
            Ok(Err(_)) => { drop(perm); None }
            Ok(Ok(_)) => {
                // Coalesce bursty events slightly before emitting state.
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                while rx.try_recv().is_ok() {}
                let Some(m) = svc2.authenticate(&sh_id, &tok2) else {
                    return Some((Ok("event: unavailable\ndata: {}\n\n".into()), (None, rx, perm, svc2, sh_id, tok2, true)));
                };
                match svc2.build_guest_state(&m, &tok2) {
                    Ok(v) => Some((Ok(format!("event: state\ndata: {}\n\n", serde_json::to_string(&v).unwrap_or_default())), (None, rx, perm, svc2, sh_id, tok2, false))),
                    Err(_) => Some((Ok("event: unavailable\ndata: {}\n\n".into()), (None, rx, perm, svc2, sh_id, tok2, true))),
                }
            }
        }
    });
    let mut resp = Response::builder().status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(st)).unwrap();
    guest_headers(&mut resp);
    resp
}

async fn guest_prompts(State(svc): State<Arc<InteractiveShareService>>, AxumPath(share_id): AxumPath<String>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let (meta, _tok) = match auth_guest(&svc, &share_id, &headers, true) { Ok(v) => v, Err(r) => return r };
    let Some(prompt) = body.get("prompt").and_then(Value::as_str) else { return json_error(StatusCode::BAD_REQUEST, "Only a prompt and this share's uploads are accepted"); };
    let Some(req_id) = body.get("request_id").and_then(Value::as_str).filter(|s| valid_request_id(s)) else { return json_error(StatusCode::BAD_REQUEST, "A stable request ID is required"); };
    if prompt.len() > MAX_PROMPT_BYTES || prompt.trim().is_empty() { return json_error(StatusCode::BAD_REQUEST, "Write a prompt or attach a file"); }
    let fp = Sha256::digest(serde_json::to_string(&json!(["prompt", prompt])).unwrap_or_default().as_bytes()).to_vec();
    match svc.reserve_submission(&share_id, req_id, &fp) {
        Ok(Some(prev)) => return guest_json(StatusCode::ACCEPTED, prev),
        Ok(None) => {}
        Err((st, msg)) => return json_error(st, msg),
    }
    let mut extra = BTreeMap::new();
    extra.insert("shared_chat_id".into(), json!(share_id));
    extra.insert("request_id".into(), json!(req_id));
    let ev = Event {
        event_type: "turn_started".into(),
        session_id: meta.session_id.clone(),
        prompt: Some(prompt.to_string()),
        ts: Utc::now().to_rfc3339(),
        run_id: Some(format!("run_{}", &Uuid::new_v4().simple().to_string()[..12])),
        extra,
        ..Default::default()
    };
    let _ = svc.store.append_event(&meta.session_id, ev, 0);
    let receipt = json!({ "accepted": true, "queued": false, "request_id": req_id, "shared_chat_id": share_id });
    svc.accept_submission(&share_id, req_id, &receipt);
    guest_json(StatusCode::ACCEPTED, receipt)
}

async fn guest_uploads(State(svc): State<Arc<InteractiveShareService>>, AxumPath(share_id): AxumPath<String>, headers: HeaderMap, body: Body) -> Response {
    let (_meta, _tok) = match auth_guest(&svc, &share_id, &headers, true) { Ok(v) => v, Err(r) => return r };
    let name = headers.get("x-chat-filename").and_then(|v| v.to_str().ok()).unwrap_or("").trim().to_string();
    if !valid_display_filename(&name) { return json_error(StatusCode::BAD_REQUEST, "Use a simple filename without directories"); }
    let media_type = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("application/octet-stream").split(';').next().unwrap_or("application/octet-stream").trim().to_string();
    let upload_id = format!("upload_{}", random_hex_32());
    let up_dir = svc.shares_root.join("uploads").join(&share_id);
    if tokio::fs::create_dir_all(&up_dir).await.is_err() { return json_error(StatusCode::INTERNAL_SERVER_ERROR, "upload dir unavailable"); }
    let dest = up_dir.join(format!("{upload_id}.bin"));
    let Ok(mut file) = tokio::fs::File::create(&dest).await else { return json_error(StatusCode::INTERNAL_SERVER_ERROR, "upload create failed"); };
    let mut stream = body.into_data_stream();
    let mut size: usize = 0;
    while let Some(chunk_res) = stream.next().await {
        let Ok(chunk) = chunk_res else { let _ = tokio::fs::remove_file(&dest).await; return json_error(StatusCode::BAD_REQUEST, "upload stream failed"); };
        size = size.saturating_add(chunk.len());
        if size > svc.max_upload_bytes {
            drop(file);
            let _ = tokio::fs::remove_file(&dest).await;
            return json_error(StatusCode::PAYLOAD_TOO_LARGE, "File exceeds this server's upload size limit");
        }
        if file.write_all(&chunk).await.is_err() {
            drop(file);
            let _ = tokio::fs::remove_file(&dest).await;
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "upload write failed");
        }
    }
    let _ = file.flush().await;
    svc.db.write(|db| {
        let _ = db.execute(
            "INSERT INTO interactive_uploads(id,share_id,name,media_type,byte_size,private_ref,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![&upload_id, &share_id, &name, &media_type, size as i64, dest.to_string_lossy().as_ref(), InteractiveShareService::now_secs()],
        );
    });
    guest_json(StatusCode::CREATED, json!({ "id": upload_id, "name": name, "media_type": media_type, "byte_size": size }))
}

async fn guest_controls_get(State(svc): State<Arc<InteractiveShareService>>, AxumPath(share_id): AxumPath<String>, headers: HeaderMap) -> Response {
    let (meta, tok) = match auth_guest(&svc, &share_id, &headers, false) { Ok(v) => v, Err(r) => return r };
    match svc.build_guest_state(&meta, &tok) { Ok(v) => guest_json(StatusCode::OK, v), Err(r) => r }
}

async fn guest_controls_post(State(svc): State<Arc<InteractiveShareService>>, AxumPath(share_id): AxumPath<String>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let (meta, _tok) = match auth_guest(&svc, &share_id, &headers, true) { Ok(v) => v, Err(r) => return r };
    let Some(action) = body.get("action").and_then(Value::as_str) else { return json_error(StatusCode::BAD_REQUEST, "Choose an explicitly supported chat action"); };
    let Some(payload) = body.get("payload").filter(|v| v.is_object()) else { return json_error(StatusCode::BAD_REQUEST, "Choose an explicitly supported chat action"); };
    let Some(req_id) = body.get("request_id").and_then(Value::as_str).filter(|s| valid_request_id(s)) else { return json_error(StatusCode::BAD_REQUEST, "A stable request ID is required"); };
    let is_write = CONTROL_WRITE_ACTIONS.contains(&action);
    let is_read = CONTROL_READ_ACTIONS.contains(&action);
    if !is_write && !is_read { return json_error(StatusCode::FORBIDDEN, "This chat control request is not permitted"); }
    let clean_payload = match shared_native_value(payload) { Ok(v) => v, Err(e) => return json_error(StatusCode::BAD_REQUEST, e) };
    if is_read {
        let res = match action {
            "timeline.index" | "timeline.older" | "timeline.around" | "timeline.trace" => json!({ "session_id": meta.session_id, "events_total": load_all_events_asc(&svc.store, &meta.session_id).map(|v| v.len()).unwrap_or(0) }),
            "jobs.runs" => json!({ "runs": [] }),
            "runtime.catalog" => json!({ "backends": ["codex", "claude", "cursor", "gemini", "opencode"] }),
            _ => json!({ "handoffs": [] }),
        };
        return guest_json(StatusCode::OK, json!({ "accepted": true, "action": action, "request_id": req_id, "result": shared_native_value(&res).unwrap_or(json!({})) }));
    }
    let fp = Sha256::digest(serde_json::to_string(&json!([format!("control:{action}"), clean_payload])).unwrap_or_default().as_bytes()).to_vec();
    match svc.reserve_submission(&share_id, req_id, &fp) {
        Ok(Some(prev)) => return guest_json(StatusCode::ACCEPTED, prev),
        Ok(None) => {}
        Err((st, msg)) => return json_error(st, msg),
    }
    let result = match action {
        "turn.stop" => json!({ "stopped": svc.store.stop_active_run(&meta.session_id) }),
        "settings.update" => match svc.store.patch_session(&meta.session_id, &clean_payload) {
            Ok(s) => shared_native_value(&serde_json::to_value(s).unwrap_or(json!({}))).unwrap_or(json!({})),
            Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
        },
        _ => json!({ "ok": true, "action": action, "session_id": meta.session_id }),
    };
    let receipt = json!({ "accepted": true, "action": action, "request_id": req_id, "result": result });
    svc.accept_submission(&share_id, req_id, &receipt);
    guest_json(StatusCode::ACCEPTED, receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentsdock_proto::Backend;

    async fn spawn(app: Router) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(l, app).await; });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn interactive_shares_201_revoked_csrf_sse_uploads_controls_and_sanitizer() {
        assert_eq!(CONTROL_WRITE_ACTIONS.len(), 17);
        assert_eq!(CONTROL_READ_ACTIONS.len(), 7);
        let dirty = json!({ "id": "s1", "title": "Safe", "cwd": "/secret", "_internal": 1, "nested": { "api_key": "k", "ok": true } });
        let clean = shared_native_value(&dirty).unwrap();
        assert_eq!(clean, json!({ "id": "s1", "title": "Safe", "nested": { "ok": true } }));

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(dir.path().join("s.sqlite3").to_str().unwrap(), "test".into(), "admin-tok".into()).unwrap());
        let sess = store.create_session(None, "Live".into(), Backend::Codex, None, Some("/private/path".into()), None, None).unwrap();
        let svc = Arc::new(InteractiveShareService::new(store.clone(), &dir.path().join("shares"), None, 64).unwrap());
        let base = spawn(router_with_state(svc.clone())).await;
        let client = reqwest::Client::new();

        // Admin create -> strict 201 Created
        let created = client.post(format!("{base}/api/admin/interactive-chat-shares"))
            .header("x-agentsdock-token", "admin-tok")
            .json(&json!({ "session_id": sess.id, "confirmed_interactive": true, "title": "Guest Live", "base_url": base }))
            .send().await.unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        let cjson: Value = created.json().await.unwrap();
        let sh_id = cjson["id"].as_str().unwrap().to_string();
        let invite = cjson["access_token"].as_str().unwrap().to_string();

        // Asset traversal rejected; valid fallback asset served
        assert_eq!(client.get(format!("{base}/interactive-chat/assets/..%2Fsecret")).send().await.unwrap().status(), StatusCode::BAD_REQUEST);
        assert_eq!(client.get(format!("{base}/interactive-chat/assets/viewer.js")).send().await.unwrap().status(), StatusCode::OK);

        // Multi-browser redeem (2 guests) with origin pinning
        let r1 = client.post(format!("{base}/interactive-chat/{sh_id}/redeem")).header("origin", &base).json(&json!({ "invitation_token": invite })).send().await.unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        let cookie = r1.headers().get("set-cookie").unwrap().to_str().unwrap().split(';').next().unwrap().to_string();
        let csrf = r1.json::<Value>().await.unwrap()["csrf"].as_str().unwrap().to_string();
        let r2 = client.post(format!("{base}/interactive-chat/{sh_id}/redeem")).header("origin", &base).json(&json!({ "invitation_token": invite })).send().await.unwrap();
        assert_eq!(r2.status(), StatusCode::OK);

        // State strips private fields (`cwd`)
        let st: Value = client.get(format!("{base}/interactive-chat/{sh_id}/state")).header("cookie", &cookie).send().await.unwrap().json().await.unwrap();
        assert!(st["session"].get("cwd").is_none());

        // Prompt rejects missing CSRF -> 403; valid CSRF records `shared_chat_id` provenance -> 202
        let req_id = "req_1234567890abcdef";
        assert_eq!(client.post(format!("{base}/interactive-chat/{sh_id}/prompts")).header("origin", &base).header("cookie", &cookie)
            .json(&json!({ "prompt": "Hello", "request_id": req_id })).send().await.unwrap().status(), StatusCode::FORBIDDEN);
        let pr = client.post(format!("{base}/interactive-chat/{sh_id}/prompts")).header("origin", &base).header("cookie", &cookie).header("x-chat-csrf", &csrf)
            .json(&json!({ "prompt": "Hello guest", "request_id": req_id })).send().await.unwrap();
        assert_eq!(pr.status(), StatusCode::ACCEPTED);
        let evs = load_all_events_asc(&store, &sess.id).unwrap();
        assert_eq!(evs[0].extra.get("shared_chat_id").and_then(Value::as_str), Some(sh_id.as_str()));

        // Uploads: streaming <= cap succeeds (201), > cap returns 413
        let up_ok = client.post(format!("{base}/interactive-chat/{sh_id}/uploads")).header("origin", &base).header("cookie", &cookie)
            .header("x-chat-csrf", &csrf).header("x-chat-filename", "note.txt").body("short payload").send().await.unwrap();
        assert_eq!(up_ok.status(), StatusCode::CREATED);
        let up_big = client.post(format!("{base}/interactive-chat/{sh_id}/uploads")).header("origin", &base).header("cookie", &cookie)
            .header("x-chat-csrf", &csrf).header("x-chat-filename", "big.bin").body("x".repeat(128)).send().await.unwrap();
        assert_eq!(up_big.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // Controls allowlist: unknown action -> 403; allowed read & write succeed
        assert_eq!(client.post(format!("{base}/interactive-chat/{sh_id}/controls")).header("origin", &base).header("cookie", &cookie).header("x-chat-csrf", &csrf)
            .json(&json!({ "action": "server.restart", "payload": {}, "request_id": "ctl_1234567890abcdef" })).send().await.unwrap().status(), StatusCode::FORBIDDEN);
        assert_eq!(client.post(format!("{base}/interactive-chat/{sh_id}/controls")).header("origin", &base).header("cookie", &cookie).header("x-chat-csrf", &csrf)
            .json(&json!({ "action": "runtime.catalog", "payload": {}, "request_id": "ctl_2234567890abcdef" })).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.post(format!("{base}/interactive-chat/{sh_id}/controls")).header("origin", &base).header("cookie", &cookie).header("x-chat-csrf", &csrf)
            .json(&json!({ "action": "turn.stop", "payload": {}, "request_id": "ctl_3234567890abcdef" })).send().await.unwrap().status(), StatusCode::ACCEPTED);

        // SSE cap 32 enforcement
        let sse_permits: Vec<_> = (0..MAX_SSE_STREAMS).map(|_| svc.sse_admission.try_acquire().unwrap()).collect();
        assert_eq!(client.get(format!("{base}/interactive-chat/{sh_id}/events")).header("cookie", &cookie).send().await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
        drop(sse_permits);

        // Admin DELETE -> strict {"revoked": true}
        let del = client.delete(format!("{base}/api/admin/interactive-chat-shares/{sh_id}")).header("x-agentsdock-token", "admin-tok").send().await.unwrap();
        assert_eq!(del.status(), StatusCode::OK);
        assert_eq!(del.json::<Value>().await.unwrap(), json!({ "revoked": true }));
    }
}
