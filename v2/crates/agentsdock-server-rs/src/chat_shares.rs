//! Public Static Chat Shares (`E-03`): immutable SQLite v3 snapshot ledger (`shares/snapshots.sqlite3`)
//! with post-seal immutability triggers, 2 MiB paginated pages, `preview-v2` digest, native admin CRUD
//! (`201 Created`, `{"revoked": true}`), and static HTML/JSON viewers with SHA-256 CSP & cookie unlock.

use crate::auth_middleware::{constant_time_eq, require_native_admin_control};
use crate::shared_media::{b64_std_encode, canonical_origin, is_valid_token_43, random_hex_32, random_urlsafe_token_43};
use crate::store::ServerStore;
use crate::surfaces_folders::{default_state_dir, json_error, load_all_events_asc};
use crate::unified_db::UnifiedMetaDb;
use axum::{
    extract::{Path as AxumPath, Query, RawQuery, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use chrono::Utc;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const TARGET_SNAPSHOT_PAGE_BYTES: usize = 2 * 1024 * 1024;
pub const TARGET_SNAPSHOT_PAGE_MESSAGES: usize = 100;
pub const MAX_TITLE_CHARS: usize = 256;
pub const SNAPSHOT_COOKIE: &str = "__Secure-AgentsDock-View";
pub const HTTP_SNAPSHOT_COOKIE: &str = "AgentsDock-View";
pub const SHARE_WARNING: &str = "Anyone with this link and its access token can read and copy this snapshot. Review it for secrets before sharing. Revocation cannot erase copies already saved.";

const PUBLIC_STYLE: &str = "html{color-scheme:light dark;--bg:#f7f8fa;--card:#fff;--ink:#222831;--muted:#69727e;--line:#e4e7eb;--accent:#287346}body{margin:0;background:var(--bg);color:var(--ink);font:15px/1.6 -apple-system,BlinkMacSystemFont,sans-serif}main{max-width:864px;margin:0 auto;padding:36px 24px}.msg{padding:16px 20px;margin:16px 0;border:1px solid var(--line);border-radius:12px;background:var(--card)}.msg.user{border-color:#c6e2cf}.card{max-width:480px;margin:48px auto;padding:28px;border:1px solid var(--line);border-radius:16px;background:var(--card)}input,button{width:100%;padding:10px 12px;margin-top:10px;border-radius:8px;border:1px solid var(--line)}button{background:var(--accent);color:#fff;font-weight:600;cursor:pointer}";

pub fn style_csp_sha256() -> String { b64_std_encode(&Sha256::digest(PUBLIC_STYLE.as_bytes())) }

pub fn public_chat_share_headers(allow_unlock_form: bool) -> HeaderMap {
    let mut h = HeaderMap::new();
    let hash = style_csp_sha256();
    let tail = if allow_unlock_form {
        "form-action 'self'; frame-ancestors 'none'; sandbox allow-forms allow-same-origin"
    } else {
        "form-action 'none'; frame-ancestors 'none'; sandbox allow-same-origin"
    };
    let csp = format!("default-src 'none'; script-src 'none'; style-src 'sha256-{hash}'; img-src 'none'; media-src 'self'; connect-src 'none'; base-uri 'none'; {tail}");
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_str(&csp).unwrap());
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static(if allow_unlock_form { "same-origin" } else { "no-referrer" }));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::HeaderName::from_static("x-robots-tag"), HeaderValue::from_static("noindex, nofollow, noarchive"));
    h
}

pub fn is_valid_share_id(s: &str) -> bool {
    s.strip_prefix("share_").is_some_and(|hex| hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

pub fn preview_v2_digest(source_digest: &[u8], projected_digest: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(b"agentsdock-public-chat-preview-v2\x00");
    h.update(source_digest);
    h.update(b"\x00");
    h.update(projected_digest);
    hex::encode(h.finalize())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectedMessage { pub role: String, pub text: String, #[serde(skip_serializing_if = "Option::is_none")] pub timestamp: Option<f64> }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareMetadata {
    pub share_id: String, pub session_id: String, pub title: String, pub created_at: f64,
    pub expires_at: Option<f64>, pub revoked_at: Option<f64>, pub message_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotPage { pub snapshot: Value, pub page: usize, pub page_count: usize, pub message_count: usize }

const CHAT_SHARES_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS public_chat_shares (share_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, token_hash BLOB NOT NULL UNIQUE CHECK(length(token_hash)=32), title TEXT NOT NULL, created_at REAL NOT NULL, expires_at REAL, message_count INTEGER NOT NULL CHECK(message_count>=1), snapshot_json BLOB NOT NULL, snapshot_sha256 BLOB NOT NULL CHECK(length(snapshot_sha256)=32));
CREATE TABLE IF NOT EXISTS public_chat_share_revocations (share_id TEXT PRIMARY KEY REFERENCES public_chat_shares(share_id), revoked_at REAL NOT NULL);
CREATE TABLE IF NOT EXISTS public_chat_share_pages (share_id TEXT NOT NULL REFERENCES public_chat_shares(share_id) DEFERRABLE INITIALLY DEFERRED, page_index INTEGER NOT NULL CHECK(page_index>=1), snapshot_json BLOB NOT NULL, snapshot_sha256 BLOB NOT NULL CHECK(length(snapshot_sha256)=32), PRIMARY KEY(share_id, page_index));
CREATE INDEX IF NOT EXISTS public_chat_shares_session ON public_chat_shares(session_id, created_at DESC);
CREATE TRIGGER IF NOT EXISTS public_chat_shares_no_update BEFORE UPDATE ON public_chat_shares BEGIN SELECT RAISE(ABORT, 'Public chat shares are immutable'); END;
CREATE TRIGGER IF NOT EXISTS public_chat_shares_no_delete BEFORE DELETE ON public_chat_shares BEGIN SELECT RAISE(ABORT, 'Public chat shares are immutable'); END;
CREATE TRIGGER IF NOT EXISTS public_chat_share_revocations_no_update BEFORE UPDATE ON public_chat_share_revocations BEGIN SELECT RAISE(ABORT, 'Public chat shares are immutable'); END;
CREATE TRIGGER IF NOT EXISTS public_chat_share_revocations_no_delete BEFORE DELETE ON public_chat_share_revocations BEGIN SELECT RAISE(ABORT, 'Public chat shares are immutable'); END;
CREATE TRIGGER IF NOT EXISTS public_chat_share_pages_no_update BEFORE UPDATE ON public_chat_share_pages BEGIN SELECT RAISE(ABORT, 'Public chat shares are immutable'); END;
CREATE TRIGGER IF NOT EXISTS public_chat_share_pages_no_delete BEFORE DELETE ON public_chat_share_pages BEGIN SELECT RAISE(ABORT, 'Public chat shares are immutable'); END;
";
const CHAT_SHARES_TABLES: &[&str] = &[
    "public_chat_shares",
    "public_chat_share_revocations",
    "public_chat_share_pages",
];

pub struct ChatShareService {
    pub store: Arc<ServerStore>,
    pub db_path: PathBuf,
    db: Arc<UnifiedMetaDb>,
}

impl ChatShareService {
    pub fn new(store: Arc<ServerStore>, shares_root: &Path) -> anyhow::Result<Self> {
        let db_path = shares_root.join("snapshots.sqlite3");
        let db = UnifiedMetaDb::open_at_path(&db_path)?;
        db.init_subsystem_once("chat_shares", |conn| conn.execute_batch(CHAT_SHARES_SCHEMA_SQL))?;
        Ok(Self { store, db_path, db })
    }

    pub fn from_store(store: Arc<ServerStore>) -> anyhow::Result<Self> {
        let state_dir = default_state_dir(&store);
        let db = UnifiedMetaDb::open_for_state_dir(&state_dir)?;
        db.init_subsystem_once("chat_shares", |conn| conn.execute_batch(CHAT_SHARES_SCHEMA_SQL))?;
        db.migrate_legacy_file_once(
            "chat_shares",
            &state_dir.join("shares").join("snapshots.sqlite3"),
            CHAT_SHARES_TABLES,
        )?;
        let db_path = db.db_path().to_path_buf();
        Ok(Self { store, db_path, db })
    }

    pub fn unified_db(&self) -> &Arc<UnifiedMetaDb> { &self.db }

    pub fn project_session_transcript(&self, session_id: &str) -> Result<(Vec<ProjectedMessage>, usize, String), (StatusCode, String)> {
        let events = load_all_events_asc(&self.store, session_id).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let mut src_hash = Sha256::new();
        let mut proj_hash = Sha256::new();
        proj_hash.update(b"[");
        let mut messages = Vec::new();
        let mut through_bytes = 0usize;
        for ev in events {
            let line = serde_json::to_vec(&ev).unwrap_or_default();
            through_bytes += line.len() + 1;
            src_hash.update(&line);
            src_hash.update(b"\n");
            if ev.server_internal { continue; }
            let (role, text_opt) = match ev.event_type.as_str() {
                "turn_started" | "turn_steered" => ("user", ev.prompt.as_deref()),
                "assistant_text" => ("assistant", ev.text.as_deref()),
                "turn_finished" => ("assistant", ev.result_text.as_deref()),
                _ => continue,
            };
            let Some(text) = text_opt.filter(|t| !t.trim().is_empty()) else { continue };
            let ts = chrono::DateTime::parse_from_rfc3339(&ev.ts).ok().map(|dt| dt.timestamp() as f64);
            let msg = ProjectedMessage { role: role.into(), text: text.to_string(), timestamp: ts };
            if !messages.is_empty() { proj_hash.update(b","); }
            proj_hash.update(serde_json::to_vec(&msg).unwrap_or_default());
            messages.push(msg);
        }
        if messages.is_empty() {
            return Err((StatusCode::CONFLICT, "This chat has no shareable conversation text".into()));
        }
        proj_hash.update(b"]");
        let digest = preview_v2_digest(&src_hash.finalize(), &proj_hash.finalize());
        Ok((messages, through_bytes, digest))
    }

    pub fn create_share(
        &self,
        session_id: &str,
        messages: &[ProjectedMessage],
        title: Option<&str>,
        expires_at: Option<f64>,
    ) -> Result<(ShareMetadata, String), (StatusCode, String)> {
        let title = title.unwrap_or("Shared conversation").trim();
        if title.is_empty() || title.chars().count() > MAX_TITLE_CHARS {
            return Err((StatusCode::BAD_REQUEST, "title must contain 1 to 256 characters.".into()));
        }
        if messages.is_empty() {
            return Err((StatusCode::BAD_REQUEST, "messages must contain at least one item.".into()));
        }
        let now = Utc::now().timestamp_millis() as f64 / 1000.0;
        if let Some(exp) = expires_at {
            if !exp.is_finite() || exp <= now { return Err((StatusCode::BAD_REQUEST, "expires_at must be in the future.".into())); }
        }
        let share_id = format!("share_{}", random_hex_32());
        let token = random_urlsafe_token_43();
        let token_hash = Sha256::digest(token.as_bytes()).to_vec();

        // Paginate into <= 2 MiB / 100-message chunks.
        let mut pages: Vec<Vec<u8>> = Vec::new();
        let mut cur: Vec<&ProjectedMessage> = Vec::new();
        let mut cur_bytes = 0usize;
        for m in messages {
            let sz = serde_json::to_vec(m).map(|v| v.len()).unwrap_or(0);
            if !cur.is_empty() && (cur.len() >= TARGET_SNAPSHOT_PAGE_MESSAGES || cur_bytes + sz + 128 > TARGET_SNAPSHOT_PAGE_BYTES) {
                pages.push(serde_json::to_vec(&json!({ "title": title, "created_at": now, "messages": cur })).unwrap());
                cur.clear();
                cur_bytes = 0;
            }
            cur.push(m);
            cur_bytes += sz;
        }
        if !cur.is_empty() {
            pages.push(serde_json::to_vec(&json!({ "title": title, "created_at": now, "messages": cur })).unwrap());
        }
        let first_page = &pages[0];
        let first_sha = Sha256::digest(first_page).to_vec();

        self.db.write(|db| {
            let tx = db.transaction().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            tx.execute(
                "INSERT INTO public_chat_shares (share_id, session_id, token_hash, title, created_at, expires_at, message_count, snapshot_json, snapshot_sha256)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![share_id, session_id, token_hash, title, now, expires_at, messages.len() as i64, first_page, first_sha],
            ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            for (idx, pbytes) in pages.iter().enumerate().skip(1) {
                let psha = Sha256::digest(pbytes).to_vec();
                tx.execute(
                    "INSERT INTO public_chat_share_pages (share_id, page_index, snapshot_json, snapshot_sha256) VALUES (?1,?2,?3,?4)",
                    params![share_id, idx as i64, pbytes, psha],
                ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            }
            tx.commit().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
        })?;
        let meta = ShareMetadata {
            share_id, session_id: session_id.to_string(), title: title.to_string(),
            created_at: now, expires_at, revoked_at: None, message_count: messages.len(),
        };
        Ok((meta, token))
    }

    pub fn list_shares(&self, session_filter: Option<&str>) -> Vec<ShareMetadata> {
        self.db.read(|db| {
            let sql = if session_filter.is_some() {
                "SELECT s.share_id, s.session_id, s.title, s.created_at, s.expires_at, r.revoked_at, s.message_count
                 FROM public_chat_shares s LEFT JOIN public_chat_share_revocations r USING(share_id)
                 WHERE s.session_id=?1 ORDER BY s.created_at DESC, s.share_id DESC LIMIT 100"
            } else {
                "SELECT s.share_id, s.session_id, s.title, s.created_at, s.expires_at, r.revoked_at, s.message_count
                 FROM public_chat_shares s LEFT JOIN public_chat_share_revocations r USING(share_id)
                 ORDER BY s.created_at DESC, s.share_id DESC LIMIT 100"
            };
            let Ok(mut stmt) = db.prepare(sql) else { return Vec::new(); };
            let map_row = |r: &rusqlite::Row| -> rusqlite::Result<ShareMetadata> {
                Ok(ShareMetadata {
                    share_id: r.get(0)?, session_id: r.get(1)?, title: r.get(2)?, created_at: r.get(3)?,
                    expires_at: r.get(4)?, revoked_at: r.get(5)?, message_count: r.get::<_, i64>(6)?.max(0) as usize,
                })
            };
            if let Some(sid) = session_filter {
                stmt.query_map(params![sid], map_row).ok().map(|it| it.filter_map(Result::ok).collect()).unwrap_or_default()
            } else {
                stmt.query_map([], map_row).ok().map(|it| it.filter_map(Result::ok).collect()).unwrap_or_default()
            }
        })
    }

    pub fn get_metadata(&self, share_id: &str) -> Option<ShareMetadata> {
        self.db.read(|db| {
            db.query_row(
                "SELECT s.share_id, s.session_id, s.title, s.created_at, s.expires_at, r.revoked_at, s.message_count
                 FROM public_chat_shares s LEFT JOIN public_chat_share_revocations r USING(share_id) WHERE s.share_id=?1",
                params![share_id],
                |r| Ok(ShareMetadata {
                    share_id: r.get(0)?, session_id: r.get(1)?, title: r.get(2)?, created_at: r.get(3)?,
                    expires_at: r.get(4)?, revoked_at: r.get(5)?, message_count: r.get::<_, i64>(6)?.max(0) as usize,
                }),
            ).optional().ok().flatten()
        })
    }

    pub fn revoke_share(&self, share_id: &str, session_id: Option<&str>) -> bool {
        if !is_valid_share_id(share_id) { return false; }
        let now = Utc::now().timestamp_millis() as f64 / 1000.0;
        self.db.write(|db| {
            let exists: Option<i64> = if let Some(sid) = session_id {
                db.query_row("SELECT 1 FROM public_chat_shares WHERE share_id=?1 AND session_id=?2", params![share_id, sid], |r| r.get(0)).optional().ok().flatten()
            } else {
                db.query_row("SELECT 1 FROM public_chat_shares WHERE share_id=?1", params![share_id], |r| r.get(0)).optional().ok().flatten()
            };
            if exists.is_none() { return false; }
            db.execute("INSERT OR IGNORE INTO public_chat_share_revocations (share_id, revoked_at) VALUES (?1,?2)", params![share_id, now]).is_ok()
        })
    }

    pub fn get_snapshot_page(&self, token: &str, share_id: Option<&str>, page: Option<usize>) -> Option<SnapshotPage> {
        if !is_valid_token_43(token) || share_id.is_some_and(|s| !is_valid_share_id(s)) { return None; }
        let token_hash = Sha256::digest(token.as_bytes()).to_vec();
        let now = Utc::now().timestamp_millis() as f64 / 1000.0;
        let (msg_count, page_idx, page_count, encoded, expected_sha) = self.db.read(|db| {
            let (sid, msg_count, first_json, first_sha): (String, i64, Vec<u8>, Vec<u8>) = db.query_row(
                "SELECT s.share_id, s.message_count, s.snapshot_json, s.snapshot_sha256
                 FROM public_chat_shares s
                 WHERE s.token_hash=?1 AND (?2 IS NULL OR s.share_id=?2)
                   AND (s.expires_at IS NULL OR s.expires_at > ?3)
                   AND NOT EXISTS (SELECT 1 FROM public_chat_share_revocations r WHERE r.share_id = s.share_id)",
                params![token_hash, share_id, now],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            ).optional().ok()??;
            let extra_pages: i64 = db.query_row("SELECT count(*) FROM public_chat_share_pages WHERE share_id=?1", params![&sid], |r| r.get(0)).unwrap_or(0);
            let page_count = 1 + extra_pages.max(0) as usize;
            let page_idx = page.unwrap_or(page_count - 1);
            if page_idx >= page_count { return None; }
            let (encoded, expected_sha) = if page_idx == 0 {
                (first_json, first_sha)
            } else {
                db.query_row(
                    "SELECT snapshot_json, snapshot_sha256 FROM public_chat_share_pages WHERE share_id=?1 AND page_index=?2",
                    params![&sid, page_idx as i64],
                    |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?)),
                ).optional().ok()??
            };
            Some((msg_count, page_idx, page_count, encoded, expected_sha))
        })?;
        if !constant_time_eq(&Sha256::digest(&encoded), &expected_sha) { return None; }
        let snapshot: Value = serde_json::from_slice(&encoded).ok()?;
        Some(SnapshotPage { snapshot, page: page_idx, page_count, message_count: msg_count.max(0) as usize })
    }
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

pub fn render_unlock_html(share_id: &str, invalid: bool) -> String {
    let err = if invalid { "<p role=\"alert\">The token is invalid or this shared chat is no longer available.</p>" } else { "" };
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Open shared chat · AgentsDock</title><style>{PUBLIC_STYLE}</style></head><body><main><section class=\"card\"><h1>Open your shared chat</h1>{err}<form method=\"post\" action=\"/shared-chat/{share_id}/unlock\"><input name=\"access_token\" type=\"password\" required minlength=\"43\" maxlength=\"43\" autocomplete=\"off\"><button type=\"submit\">Open shared chat</button></form></section></main></body></html>"
    )
}

pub fn render_snapshot_html(page: &SnapshotPage, nav_base: &str) -> String {
    let title = escape_html(page.snapshot.get("title").and_then(Value::as_str).unwrap_or("Shared conversation"));
    let mut body = String::new();
    if let Some(msgs) = page.snapshot.get("messages").and_then(Value::as_array) {
        for m in msgs {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("assistant");
            let label = if role == "user" { "User" } else { "Assistant" };
            let text = escape_html(m.get("text").and_then(Value::as_str).unwrap_or(""));
            body.push_str(&format!("<section class=\"msg {role}\"><h2>{label}</h2><pre>{text}</pre></section>"));
        }
    }
    let nav = if page.page_count > 1 {
        let prev = if page.page > 0 { format!("<a href=\"{nav_base}?page={}\">Older</a> ", page.page - 1) } else { String::new() };
        let next = if page.page + 1 < page.page_count { format!(" <a href=\"{nav_base}?page={}\">Newer</a>", page.page + 1) } else { String::new() };
        format!("<nav>{prev}<span>Page {} of {}</span>{next}</nav>", page.page + 1, page.page_count)
    } else { String::new() };
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>{title} · AgentsDock</title><style>{PUBLIC_STYLE}</style></head><body><main><h1>{title}</h1>{nav}{body}<div id=\"conversation-end\"></div></main></body></html>"
    )
}

fn html_resp(status: StatusCode, allow_form: bool, body: String, head_only: bool) -> Response {
    let mut resp = (status, if head_only { String::new() } else { body }).into_response();
    *resp.headers_mut() = public_chat_share_headers(allow_form);
    resp
}

fn cookie_token_from_headers(headers: &HeaderMap) -> Option<String> {
    let mut found = Vec::new();
    for hdr in headers.get_all(header::COOKIE) {
        let Ok(raw) = hdr.to_str() else { continue };
        for part in raw.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                let k = k.trim();
                if k == SNAPSHOT_COOKIE || k == HTTP_SNAPSHOT_COOKIE { found.push(v.trim().to_string()); }
            }
        }
    }
    if found.len() == 1 && is_valid_token_43(&found[0]) { Some(found.remove(0)) } else { None }
}

fn parse_form_unlock(raw: &[u8]) -> Option<(String, bool)> {
    let s = std::str::from_utf8(raw).ok()?;
    if let Ok(v) = serde_json::from_str::<Value>(s) {
        let tok = v.get("access_token").and_then(Value::as_str)?.to_string();
        let rem = v.get("remember").and_then(Value::as_bool).unwrap_or(false);
        return Some((tok, rem));
    }
    let mut tok = None;
    let mut rem = false;
    for pair in s.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=')?;
        if k == "access_token" { tok = Some(v.to_string()); }
        else if k == "remember" && v == "1" { rem = true; }
        else { return None; }
    }
    tok.map(|t| (t, rem))
}

fn admin_guard(svc: &ChatShareService, method: &Method, headers: &HeaderMap, raw_query: Option<&str>) -> Result<(), Response> {
    require_native_admin_control(&svc.store, method, headers, raw_query).map_err(|e| e.into_response())
}

fn no_store_json(status: StatusCode, val: impl Serialize) -> Response {
    (status, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(val)).into_response()
}

pub fn router(store: Arc<ServerStore>) -> Router {
    let svc = Arc::new(ChatShareService::from_store(store).expect("open snapshots.sqlite3"));
    router_with_state(svc)
}

pub fn router_with_state(state: Arc<ChatShareService>) -> Router {
    Router::new()
        .route("/api/admin/chat-shares", get(admin_list_all).post(admin_create_general))
        .route("/api/admin/chat-shares/:id", get(admin_get_or_list_session).post(admin_create_for_session).patch(admin_patch_share).delete(admin_delete_share))
        .route("/api/admin/chat-shares/:session_id/preview", post(admin_preview_session))
        .route("/api/admin/chat-shares/:session_id/:share_id", delete(admin_delete_session_share))
        .route("/shared-chat/:share_id", get(public_shared_chat).head(public_shared_chat))
        .route("/shared-chat/:share_id/unlock", post(public_unlock))
        .route("/shared-chat/:share_id/pages/:page", get(public_shared_chat_page_json))
        .route("/share/:token", get(public_bearer_view).head(public_bearer_view))
        .route("/share/:token/pages/:page", get(public_bearer_page_json))
        .with_state(state)
}

#[derive(Deserialize)]
struct ListQuery { session_id: Option<String> }

#[derive(Deserialize)]
struct PageQuery { page: Option<usize>, format: Option<String> }

async fn admin_list_all(State(svc): State<Arc<ChatShareService>>, Query(q): Query<ListQuery>, method: Method, headers: HeaderMap, RawQuery(rq): RawQuery) -> Response {
    if let Err(r) = admin_guard(&svc, &method, &headers, rq.as_deref()) { return r; }
    no_store_json(StatusCode::OK, json!({ "shares": svc.list_shares(q.session_id.as_deref()) }))
}

async fn admin_get_or_list_session(State(svc): State<Arc<ChatShareService>>, AxumPath(id): AxumPath<String>, method: Method, headers: HeaderMap, RawQuery(rq): RawQuery) -> Response {
    if let Err(r) = admin_guard(&svc, &method, &headers, rq.as_deref()) { return r; }
    if is_valid_share_id(&id) {
        return match svc.get_metadata(&id) { Some(m) => no_store_json(StatusCode::OK, m), None => json_error(StatusCode::NOT_FOUND, "Share not found") };
    }
    no_store_json(StatusCode::OK, json!({ "shares": svc.list_shares(Some(&id)) }))
}

async fn admin_preview_session(State(svc): State<Arc<ChatShareService>>, AxumPath(sid): AxumPath<String>, method: Method, headers: HeaderMap, RawQuery(rq): RawQuery) -> Response {
    if let Err(r) = admin_guard(&svc, &method, &headers, rq.as_deref()) { return r; }
    if svc.store.get_session(&sid).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "Chat not found"); }
    match svc.project_session_transcript(&sid) {
        Ok((messages, through_bytes, digest)) => no_store_json(StatusCode::OK, json!({ "messages": messages, "through_bytes": through_bytes, "digest": digest, "warning": SHARE_WARNING })),
        Err((st, msg)) => json_error(st, msg),
    }
}

fn create_share_impl(svc: &ChatShareService, session_id: &str, body: &Value) -> Response {
    if body.get("confirmed_public").and_then(Value::as_bool) != Some(true) {
        return json_error(StatusCode::BAD_REQUEST, "Public sharing must be explicitly confirmed");
    }
    if svc.store.get_session(session_id).ok().flatten().is_none() {
        return json_error(StatusCode::NOT_FOUND, "Chat not found");
    }
    let base = match body.get("base_url").and_then(Value::as_str) {
        Some(raw) => match canonical_origin(raw) { Ok(o) => o, Err(e) => return json_error(StatusCode::BAD_REQUEST, e) },
        None => "http://127.0.0.1".into(),
    };
    let messages: Vec<ProjectedMessage> = if let Some(arr) = body.get("messages").and_then(Value::as_array) {
        match serde_json::from_value(Value::Array(arr.clone())) {
            Ok(v) => v,
            Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid messages"),
        }
    } else {
        match svc.project_session_transcript(session_id) {
            Ok((msgs, _, digest)) => {
                if let Some(expected_digest) = body.get("digest").and_then(Value::as_str) {
                    if !constant_time_eq(digest.as_bytes(), expected_digest.as_bytes()) {
                        return json_error(StatusCode::CONFLICT, "Chat changed; preview it again");
                    }
                }
                msgs
            }
            Err((st, msg)) => return json_error(st, msg),
        }
    };
    match svc.create_share(session_id, &messages, body.get("title").and_then(Value::as_str), body.get("expires_at").and_then(Value::as_f64)) {
        Ok((meta, token)) => {
            let path = format!("/shared-chat/{}", meta.share_id);
            no_store_json(StatusCode::CREATED, json!({
                "share_id": meta.share_id, "title": meta.title, "created_at": meta.created_at,
                "expires_at": meta.expires_at, "revoked_at": meta.revoked_at, "message_count": meta.message_count,
                "path": path, "url": format!("{base}{path}"), "access_token": token,
                "token_url": format!("{base}/share/{token}"), "warning": SHARE_WARNING,
            }))
        }
        Err((st, msg)) => json_error(st, msg),
    }
}

async fn admin_create_general(State(svc): State<Arc<ChatShareService>>, method: Method, headers: HeaderMap, RawQuery(rq): RawQuery, Json(body): Json<Value>) -> Response {
    if let Err(r) = admin_guard(&svc, &method, &headers, rq.as_deref()) { return r; }
    let Some(sid) = body.get("session_id").and_then(Value::as_str) else { return json_error(StatusCode::BAD_REQUEST, "session_id is required"); };
    create_share_impl(&svc, sid, &body)
}

async fn admin_create_for_session(State(svc): State<Arc<ChatShareService>>, AxumPath(sid): AxumPath<String>, method: Method, headers: HeaderMap, RawQuery(rq): RawQuery, Json(body): Json<Value>) -> Response {
    if let Err(r) = admin_guard(&svc, &method, &headers, rq.as_deref()) { return r; }
    create_share_impl(&svc, &sid, &body)
}

async fn admin_patch_share(State(svc): State<Arc<ChatShareService>>, AxumPath(share_id): AxumPath<String>, method: Method, headers: HeaderMap, RawQuery(rq): RawQuery, Json(body): Json<Value>) -> Response {
    if let Err(r) = admin_guard(&svc, &method, &headers, rq.as_deref()) { return r; }
    if body.get("revoked").and_then(Value::as_bool) == Some(true) {
        return if svc.revoke_share(&share_id, None) { no_store_json(StatusCode::OK, json!({ "revoked": true })) }
        else { json_error(StatusCode::NOT_FOUND, "Share not found") };
    }
    json_error(StatusCode::CONFLICT, "Public chat shares are immutable")
}

async fn admin_delete_share(State(svc): State<Arc<ChatShareService>>, AxumPath(share_id): AxumPath<String>, method: Method, headers: HeaderMap, RawQuery(rq): RawQuery) -> Response {
    if let Err(r) = admin_guard(&svc, &method, &headers, rq.as_deref()) { return r; }
    if svc.revoke_share(&share_id, None) { no_store_json(StatusCode::OK, json!({ "revoked": true })) }
    else { json_error(StatusCode::NOT_FOUND, "Share not found") }
}

async fn admin_delete_session_share(State(svc): State<Arc<ChatShareService>>, AxumPath((sid, share_id)): AxumPath<(String, String)>, method: Method, headers: HeaderMap, RawQuery(rq): RawQuery) -> Response {
    if let Err(r) = admin_guard(&svc, &method, &headers, rq.as_deref()) { return r; }
    if svc.revoke_share(&share_id, Some(&sid)) { no_store_json(StatusCode::OK, json!({ "revoked": true })) }
    else { json_error(StatusCode::NOT_FOUND, "Share not found") }
}

async fn public_shared_chat(State(svc): State<Arc<ChatShareService>>, AxumPath(share_id): AxumPath<String>, Query(q): Query<PageQuery>, method: Method, headers: HeaderMap) -> Response {
    let head = method == Method::HEAD;
    if !is_valid_share_id(&share_id) { return html_resp(StatusCode::NOT_FOUND, false, "Shared conversation unavailable.".into(), head); }
    let Some(tok) = cookie_token_from_headers(&headers) else {
        return html_resp(StatusCode::OK, true, render_unlock_html(&share_id, false), head);
    };
    let Some(page) = svc.get_snapshot_page(&tok, Some(&share_id), q.page) else {
        return html_resp(StatusCode::OK, true, render_unlock_html(&share_id, false), head);
    };
    if q.format.as_deref() == Some("json") { return no_store_json(StatusCode::OK, page); }
    if q.page.is_none() {
        let mut resp = StatusCode::SEE_OTHER.into_response();
        *resp.headers_mut() = public_chat_share_headers(false);
        resp.headers_mut().insert(header::LOCATION, HeaderValue::from_str(&format!("/shared-chat/{share_id}?page={}#conversation-end", page.page)).unwrap());
        return resp;
    }
    html_resp(StatusCode::OK, false, render_snapshot_html(&page, &format!("/shared-chat/{share_id}")), head)
}

async fn public_unlock(State(svc): State<Arc<ChatShareService>>, AxumPath(share_id): AxumPath<String>, headers: HeaderMap, body: bytes::Bytes) -> Response {
    if !is_valid_share_id(&share_id) || body.len() > 1024 { return html_resp(StatusCode::NOT_FOUND, false, "Shared conversation unavailable.".into(), false); }
    if headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()).is_some_and(|s| matches!(s, "cross-site" | "same-site")) {
        return html_resp(StatusCode::FORBIDDEN, true, render_unlock_html(&share_id, true), false);
    }
    let Some((tok, remember)) = parse_form_unlock(&body) else {
        return html_resp(StatusCode::FORBIDDEN, true, render_unlock_html(&share_id, true), false);
    };
    let Some(page) = svc.get_snapshot_page(&tok, Some(&share_id), None) else {
        return html_resp(StatusCode::FORBIDDEN, true, render_unlock_html(&share_id, true), false);
    };
    let path = format!("/shared-chat/{share_id}");
    let mut resp = StatusCode::SEE_OTHER.into_response();
    *resp.headers_mut() = public_chat_share_headers(false);
    resp.headers_mut().insert(header::LOCATION, HeaderValue::from_str(&format!("{path}?page={}#conversation-end", page.page)).unwrap());
    let max_age = if remember { "; Max-Age=2592000" } else { "" };
    let cookie = format!("{HTTP_SNAPSHOT_COOKIE}={tok}; Path={path}; HttpOnly; SameSite=Strict{max_age}");
    resp.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&cookie).unwrap());
    resp
}

async fn public_shared_chat_page_json(State(svc): State<Arc<ChatShareService>>, AxumPath((share_id, page)): AxumPath<(String, usize)>, headers: HeaderMap) -> Response {
    let Some(tok) = cookie_token_from_headers(&headers) else { return json_error(StatusCode::NOT_FOUND, "Shared conversation unavailable"); };
    match svc.get_snapshot_page(&tok, Some(&share_id), Some(page)) {
        Some(p) => no_store_json(StatusCode::OK, p),
        None => json_error(StatusCode::NOT_FOUND, "Shared conversation unavailable"),
    }
}

async fn public_bearer_view(State(svc): State<Arc<ChatShareService>>, AxumPath(token): AxumPath<String>, Query(q): Query<PageQuery>, method: Method) -> Response {
    let head = method == Method::HEAD;
    let Some(page) = svc.get_snapshot_page(&token, None, q.page) else {
        return html_resp(StatusCode::NOT_FOUND, false, "Shared conversation unavailable.".into(), head);
    };
    if q.format.as_deref() == Some("json") { return no_store_json(StatusCode::OK, page); }
    if q.page.is_none() {
        let mut resp = StatusCode::SEE_OTHER.into_response();
        *resp.headers_mut() = public_chat_share_headers(false);
        resp.headers_mut().insert(header::LOCATION, HeaderValue::from_str(&format!("/share/{token}?page={}#conversation-end", page.page)).unwrap());
        return resp;
    }
    html_resp(StatusCode::OK, false, render_snapshot_html(&page, &format!("/share/{token}")), head)
}

async fn public_bearer_page_json(State(svc): State<Arc<ChatShareService>>, AxumPath((token, page)): AxumPath<(String, usize)>) -> Response {
    match svc.get_snapshot_page(&token, None, Some(page)) {
        Some(p) => no_store_json(StatusCode::OK, p),
        None => json_error(StatusCode::NOT_FOUND, "Shared conversation unavailable"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentsdock_proto::{Backend, Event};

    async fn spawn(app: Router) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(l, app).await; });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn chat_shares_strict_201_revoked_true_immutability_csp_and_cookie_unlock() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(dir.path().join("s.sqlite3").to_str().unwrap(), "test".into(), "admin-secret".into()).unwrap());
        let sess = store.create_session(None, "Demo".into(), Backend::Codex, None, None, None, None).unwrap();
        store.append_event(&sess.id, Event { event_type: "turn_started".into(), prompt: Some("Hello world".into()), ts: Utc::now().to_rfc3339(), ..Default::default() }, 0).unwrap();
        store.append_event(&sess.id, Event { event_type: "assistant_text".into(), text: Some("Hi there!".into()), ts: Utc::now().to_rfc3339(), ..Default::default() }, 0).unwrap();

        let svc = Arc::new(ChatShareService::new(store.clone(), &dir.path().join("shares")).unwrap());
        let base = spawn(router_with_state(svc.clone())).await;
        let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();

        // Preview v2 digest
        let prev: Value = client.post(format!("{base}/api/admin/chat-shares/{}/preview", sess.id))
            .header("x-agentsdock-token", "admin-secret").json(&json!({})).send().await.unwrap().json().await.unwrap();
        assert_eq!(prev["digest"].as_str().unwrap().len(), 64);

        // Strict HTTP 201 Created
        let created = client.post(format!("{base}/api/admin/chat-shares"))
            .header("x-agentsdock-token", "admin-secret")
            .json(&json!({ "session_id": sess.id, "confirmed_public": true, "title": "Snapshot 1", "digest": prev["digest"] }))
            .send().await.unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        let cbody: Value = created.json().await.unwrap();
        let share_id = cbody["share_id"].as_str().unwrap().to_string();
        let token = cbody["access_token"].as_str().unwrap().to_string();

        // Immutable SQLite triggers reject post-seal UPDATE & DELETE
        svc.db.write(|db| {
            assert!(db.execute("UPDATE public_chat_shares SET title='hacked' WHERE share_id=?1", params![&share_id]).is_err());
            assert!(db.execute("DELETE FROM public_chat_shares WHERE share_id=?1", params![&share_id]).is_err());
        });

        // Direct /share/:token?page=0 returns HTML with SHA-256 CSP header
        let view = client.get(format!("{base}/share/{token}?page=0")).send().await.unwrap();
        assert_eq!(view.status(), StatusCode::OK);
        let csp = view.headers().get("content-security-policy").unwrap().to_str().unwrap().to_string();
        assert!(csp.contains(&format!("'sha256-{}'", style_csp_sha256())));
        assert!(view.text().await.unwrap().contains("Hello world"));

        // Cookie unlock flow on /shared-chat/:share_id
        let locked = client.get(format!("{base}/shared-chat/{share_id}")).send().await.unwrap();
        assert_eq!(locked.status(), StatusCode::OK);
        assert!(locked.text().await.unwrap().contains("/unlock"));

        let unlock = client.post(format!("{base}/shared-chat/{share_id}/unlock"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("access_token={token}")).send().await.unwrap();
        assert_eq!(unlock.status(), StatusCode::SEE_OTHER);
        let set_cookie = unlock.headers().get("set-cookie").unwrap().to_str().unwrap().to_string();
        assert!(set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Strict"));
        let cookie_pair = set_cookie.split(';').next().unwrap().to_string();

        let unlocked = client.get(format!("{base}/shared-chat/{share_id}?page=0"))
            .header("cookie", &cookie_pair).send().await.unwrap();
        assert_eq!(unlocked.status(), StatusCode::OK);
        assert!(unlocked.text().await.unwrap().contains("Hi there!"));

        let page_json: Value = client.get(format!("{base}/shared-chat/{share_id}/pages/0"))
            .header("cookie", &cookie_pair).send().await.unwrap().json().await.unwrap();
        assert_eq!(page_json["message_count"], 2);

        // Strict {"revoked": true} on DELETE, then /share/:token returns 404
        let del = client.delete(format!("{base}/api/admin/chat-shares/{share_id}"))
            .header("x-agentsdock-token", "admin-secret").send().await.unwrap();
        assert_eq!(del.status(), StatusCode::OK);
        assert_eq!(del.json::<Value>().await.unwrap(), json!({ "revoked": true }));
        assert_eq!(client.get(format!("{base}/share/{token}?page=0")).send().await.unwrap().status(), StatusCode::NOT_FOUND);
    }
}
