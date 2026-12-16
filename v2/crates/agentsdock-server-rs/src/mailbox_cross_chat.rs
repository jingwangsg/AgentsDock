//! Cross-chat mailbox, handoff routes, live exchanges, handover template & digest (`F-04`).
//!
//! Persists into `<state_dir>/cross_chat.sqlite3` (`0700`/`0600`, WAL, `PRAGMA trusted_schema=OFF`).

use crate::agent_authority::{
    peer_addr_from_request, registry_for_store, AgentAuthorityRegistry, AgentScope,
    AGENT_NEW_CHATS_PER_RUN,
};
use crate::auth_middleware::ApiError;
use crate::store::ServerStore;
use crate::surfaces_folders::{check_auth, default_state_dir, load_all_events_asc};
use crate::unified_db::UnifiedMetaDb;
use agentsdock_core::storage::EventPageFilter;
use agentsdock_proto::{Backend, Event};
use anyhow::Result;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::{Mutex, RwLock};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, watch, Notify};
use uuid::Uuid;

pub const LIVE_HEARTBEAT_SECONDS: u64 = 20;
pub const MAX_PAGE_ITEMS: i64 = 25;
pub const HANDOVER_TEMPLATE_MAX_CHARS: usize = 32_000;
pub const MAX_MAILBOX_BODY_CHARS: usize = 16_000;
pub const MAX_MAILBOX_BODY_BYTES: usize = 64 * 1024;
pub const MAX_MAILBOX_ATTACHMENTS: usize = 16;
pub const MAX_MAILBOX_ATTACHMENT_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const LIVE_WAITER_TTL_SECS: u64 = 15 * 60;

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS cross_chat_envelopes (
    id TEXT PRIMARY KEY, source_session_id TEXT NOT NULL, target_session_id TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT 'instruction', delivery_mode TEXT NOT NULL DEFAULT 'mailbox',
    status TEXT NOT NULL DEFAULT 'stored', authorization_kind TEXT NOT NULL DEFAULT 'configured_route',
    authorization_pair_id TEXT NOT NULL, source_run_id TEXT NOT NULL DEFAULT '', target_run_id TEXT,
    body TEXT NOT NULL, target_body TEXT, message_revision INTEGER NOT NULL DEFAULT 0,
    reply_to_message_id TEXT, source_user_instruction TEXT, source_user_delegation_action TEXT,
    attachments_json TEXT, error TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS chat_mailbox_reads (
    id TEXT PRIMARY KEY, target_session_id TEXT NOT NULL, source_session_id TEXT NOT NULL,
    reader_run_id TEXT NOT NULL, request_id TEXT NOT NULL, snapshot_seq INTEGER NOT NULL,
    page_limit INTEGER NOT NULL, created_at TEXT NOT NULL,
    UNIQUE(target_session_id, reader_run_id, request_id)
);
CREATE TABLE IF NOT EXISTS chat_mailbox_messages (
    mailbox_seq INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id TEXT NOT NULL UNIQUE REFERENCES cross_chat_envelopes(id) ON DELETE CASCADE,
    source_session_id TEXT NOT NULL, target_session_id TEXT NOT NULL, pair_id TEXT NOT NULL,
    stored_at TEXT NOT NULL, in_reply_to_message_id TEXT, read_id TEXT REFERENCES chat_mailbox_reads(id),
    read_at TEXT, excluded_at TEXT, excluded_reason TEXT,
    read_event_published INTEGER NOT NULL DEFAULT 0 CHECK(read_event_published IN (0,1))
);
CREATE TABLE IF NOT EXISTS chat_mailbox_read_pages (
    read_id TEXT NOT NULL REFERENCES chat_mailbox_reads(id) ON DELETE CASCADE,
    after_seq INTEGER NOT NULL, end_seq INTEGER NOT NULL, has_more INTEGER NOT NULL CHECK(has_more IN (0,1)),
    message_ids_json TEXT NOT NULL, PRIMARY KEY(read_id, after_seq)
);
CREATE TABLE IF NOT EXISTS chat_mailbox_wakes (
    target_session_id TEXT PRIMARY KEY, last_attempt_seq INTEGER NOT NULL DEFAULT 0,
    suppressed_seq INTEGER NOT NULL DEFAULT 0, claim_id TEXT UNIQUE, through_seq INTEGER NOT NULL DEFAULT 0,
    state TEXT CHECK(state IN ('reserved','admitted','failed')), run_id TEXT,
    failure_status TEXT, updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS agent_handoff_routes (
    route_id TEXT PRIMARY KEY, source_session_id TEXT NOT NULL, target_session_id TEXT NOT NULL,
    pair_id TEXT NOT NULL, alias TEXT NOT NULL, actions_json TEXT NOT NULL,
    revision_num INTEGER NOT NULL DEFAULT 1, handover_and_archive INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL, updated_at TEXT NOT NULL, revoked_at TEXT
);
CREATE TABLE IF NOT EXISTS cross_chat_exchanges (
    id TEXT PRIMARY KEY, source_session_id TEXT NOT NULL, target_session_id TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'open', live_response_requested INTEGER NOT NULL DEFAULT 0,
    live_response_lease TEXT, inbound_leg_id TEXT NOT NULL, response_body TEXT,
    created_at TEXT NOT NULL, updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS handover_preferences (
    key TEXT PRIMARY KEY, template TEXT, updated_at TEXT
);
";

const MAILBOX_CROSS_CHAT_TABLES: &[&str] = &[
    "cross_chat_envelopes",
    "chat_mailbox_reads",
    "chat_mailbox_messages",
    "chat_mailbox_read_pages",
    "chat_mailbox_wakes",
    "agent_handoff_routes",
    "cross_chat_exchanges",
    "handover_preferences",
];

fn db_err(e: impl std::fmt::Display) -> ApiError { ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()) }
fn res_json(r: Result<Value, ApiError>) -> Response { match r { Ok(v) => (StatusCode::OK, Json(v)).into_response(), Err(e) => e.into_response() } }
fn new_id(prefix: &str, len: usize) -> String { format!("{prefix}_{}", &Uuid::new_v4().simple().to_string()[..len]) }

fn is_valid_manual_alias(alias: &str) -> bool {
    let bytes = alias.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

fn sanitize_auto_alias(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in raw.trim().chars() {
        let low = ch.to_ascii_lowercase();
        if low.is_ascii_lowercase() || low.is_ascii_digit() {
            out.push(low);
            prev_sep = false;
        } else if (low == '_' || low == '-' || ch.is_whitespace()) && !out.is_empty() && !prev_sep {
            out.push(if low == '_' { '_' } else { '-' });
            prev_sep = true;
        }
        if out.len() >= 26 {
            break;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '_').to_string();
    let base = if trimmed.is_empty() || !trimmed.as_bytes()[0].is_ascii_lowercase() {
        "chat".to_string()
    } else {
        trimmed
    };
    base.chars().take(26).collect()
}

fn is_valid_route_action(action: &str) -> bool {
    matches!(action, "instruction" | "request_reply")
}

fn normalize_route_actions(raw: Vec<String>, allow_empty_default: bool) -> Result<Vec<String>, ApiError> {
    if raw.is_empty() {
        return if allow_empty_default {
            Ok(vec!["instruction".to_string()])
        } else {
            Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "actions must not be empty"))
        };
    }
    let mut out = Vec::new();
    for a in raw {
        let clean = a.trim().to_string();
        if !is_valid_route_action(&clean) {
            return Err(ApiError::detail(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("unsupported route action: {clean}"),
            ));
        }
        if !out.contains(&clean) {
            out.push(clean);
        }
    }
    Ok(out)
}

fn check_session_handoff_eligible(
    sess: &agentsdock_proto::Session,
) -> Result<(), (&'static str, StatusCode, &'static str)> {
    if sess.archived {
        return Err(("target_archived", StatusCode::CONFLICT, "target session is archived"));
    }
    if sess.extra.get("_fork_initializing").and_then(Value::as_bool) == Some(true) {
        return Err((
            "target_initializing",
            StatusCode::CONFLICT,
            "target session is still initializing",
        ));
    }
    if sess.extra.get("_group_chat_internal").and_then(Value::as_bool) == Some(true) {
        return Err((
            "target_internal",
            StatusCode::CONFLICT,
            "internal group chat sessions cannot be handoff targets",
        ));
    }
    if sess.backend == Backend::OpenCode {
        return Err((
            "unsupported_backend",
            StatusCode::CONFLICT,
            "target session backend does not support cross-chat handoffs",
        ));
    }
    Ok(())
}

fn parse_cross_server_sender_key(raw: &str) -> Option<(String, String)> {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix("cross_server:") {
        if let Some((srv, sid)) = rest.split_once(':') {
            if !srv.is_empty() && !sid.is_empty() {
                return Some((srv.to_string(), sid.to_string()));
            }
        }
    }
    if let Some((srv, sid)) = s.split_once('/') {
        if !srv.is_empty() && !sid.is_empty() && !srv.contains(':') {
            return Some((srv.to_string(), sid.to_string()));
        }
    }
    None
}

fn canonical_sender_key(raw: &str) -> String {
    if let Some((srv, sid)) = parse_cross_server_sender_key(raw) {
        format!("{srv}/{sid}")
    } else {
        raw.trim().to_string()
    }
}

fn is_protected_attachment_path(path: &FsPath, state_dir: &FsPath) -> bool {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Ok(sd) = std::fs::canonicalize(state_dir) {
        if canon.starts_with(&sd) {
            // Allow files stored inside a session's own files dir only if not crossing private metadata;
            // reject raw state_dir internals (db, authority, ssh, secure-peers).
            let rel = canon.strip_prefix(&sd).ok();
            let in_session_files = rel.is_some_and(|r| {
                let mut comps = r.components();
                matches!(comps.next().and_then(|c| c.as_os_str().to_str()), Some("sessions"))
                    && comps.next().is_some()
                    && matches!(comps.next().and_then(|c| c.as_os_str().to_str()), Some("files"))
            });
            if !in_session_files {
                return true;
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for sub in [".ssh", ".aws", ".gnupg", ".kube", ".docker"] {
            if let Ok(p) = std::fs::canonicalize(home.join(sub)) {
                if canon.starts_with(&p) {
                    return true;
                }
            }
        }
    }
    for sys in ["/etc/shadow", "/etc/sudoers", "/private/etc/master.passwd"] {
        if canon == FsPath::new(sys) {
            return true;
        }
    }
    false
}

fn validate_attachment_paths(raw_paths: &[String], state_dir: &FsPath) -> Result<Vec<(PathBuf, u64)>, ApiError> {
    if raw_paths.len() > MAX_MAILBOX_ATTACHMENTS {
        return Err(ApiError::detail(
            StatusCode::BAD_REQUEST,
            format!("too many attachments (max {MAX_MAILBOX_ATTACHMENTS})"),
        ));
    }
    let mut out = Vec::with_capacity(raw_paths.len());
    let mut total_bytes = 0u64;
    for raw in raw_paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ApiError::detail(StatusCode::BAD_REQUEST, "empty attachment path"));
        }
        let p = PathBuf::from(trimmed);
        if !p.is_absolute() {
            return Err(ApiError::detail(
                StatusCode::BAD_REQUEST,
                format!("attachment path must be absolute: {trimmed}"),
            ));
        }
        if is_protected_attachment_path(&p, state_dir) {
            return Err(ApiError::detail(
                StatusCode::FORBIDDEN,
                format!("attachment path is in a protected directory: {trimmed}"),
            ));
        }
        let meta = std::fs::metadata(&p).map_err(|_| {
            ApiError::detail(StatusCode::NOT_FOUND, format!("attachment file not found: {trimmed}"))
        })?;
        if !meta.is_file() {
            return Err(ApiError::detail(
                StatusCode::BAD_REQUEST,
                format!("attachment must be a regular file: {trimmed}"),
            ));
        }
        total_bytes = total_bytes.saturating_add(meta.len());
        if total_bytes > MAX_MAILBOX_ATTACHMENT_TOTAL_BYTES {
            return Err(ApiError::detail(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("total attachment size exceeds {MAX_MAILBOX_ATTACHMENT_TOTAL_BYTES} bytes"),
            ));
        }
        out.push((p, meta.len()));
    }
    Ok(out)
}

fn validate_handoff_body(body: &str) -> Result<(), ApiError> {
    if body.trim().is_empty() {
        return Err(ApiError::detail(StatusCode::BAD_REQUEST, "message body must not be empty"));
    }
    if body.chars().count() > MAX_MAILBOX_BODY_CHARS || body.len() > MAX_MAILBOX_BODY_BYTES {
        return Err(ApiError::detail(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "message body exceeds limit ({MAX_MAILBOX_BODY_CHARS} chars / {MAX_MAILBOX_BODY_BYTES} bytes)"
            ),
        ));
    }
    Ok(())
}

pub type MailboxWakeLauncher =
    Arc<dyn Fn(Arc<ServerStore>, String, String, String) -> std::result::Result<(), String> + Send + Sync>;

pub struct CrossChatMailbox {
    store: Arc<ServerStore>,
    registry: Arc<AgentAuthorityRegistry>,
    state_dir: PathBuf,
    db: Arc<UnifiedMetaDb>,
    live_waiters: Mutex<HashMap<(String, String), (watch::Sender<Option<Value>>, Instant)>>,
    new_chat_dedup: Mutex<HashMap<(String, String, String), Value>>,
    pub wake_notify: Arc<Notify>,
    wake_launcher: RwLock<Option<MailboxWakeLauncher>>,
    launching_wakes: Mutex<HashSet<(String, String)>>,
    cross_server_mail: RwLock<Option<Arc<crate::cross_server_mail::CrossServerMailService>>>,
}

impl CrossChatMailbox {
    pub fn open(store: Arc<ServerStore>, registry: Arc<AgentAuthorityRegistry>, state_dir: PathBuf) -> Result<Arc<Self>> {
        let db = UnifiedMetaDb::open_for_state_dir(&state_dir)?;
        db.init_subsystem_once("mailbox_cross_chat", |conn| {
            conn.execute_batch(SCHEMA_SQL)?;
            for stmt in [
                "ALTER TABLE agent_handoff_routes ADD COLUMN handover_and_archive_mode TEXT",
                "ALTER TABLE cross_chat_envelopes ADD COLUMN idempotency_key TEXT",
                "ALTER TABLE cross_chat_envelopes ADD COLUMN exchange_id TEXT",
                "ALTER TABLE cross_chat_envelopes ADD COLUMN inbound_leg_id TEXT",
            ] {
                let _ = conn.execute(stmt, []);
            }
            Ok(())
        })?;
        db.migrate_legacy_file_once(
            "mailbox_cross_chat",
            &state_dir.join("cross_chat.sqlite3"),
            MAILBOX_CROSS_CHAT_TABLES,
        )?;
        // Ensure additive columns exist even after migrating an older legacy cross_chat.sqlite3.
        db.write(|conn| {
            for stmt in [
                "ALTER TABLE agent_handoff_routes ADD COLUMN handover_and_archive_mode TEXT",
                "ALTER TABLE cross_chat_envelopes ADD COLUMN idempotency_key TEXT",
                "ALTER TABLE cross_chat_envelopes ADD COLUMN exchange_id TEXT",
                "ALTER TABLE cross_chat_envelopes ADD COLUMN inbound_leg_id TEXT",
            ] {
                let _ = conn.execute(stmt, []);
            }
        });
        Ok(Arc::new(Self {
            store,
            registry,
            state_dir,
            db,
            live_waiters: Mutex::new(HashMap::new()),
            new_chat_dedup: Mutex::new(HashMap::new()),
            wake_notify: Arc::new(Notify::new()),
            wake_launcher: RwLock::new(None),
            launching_wakes: Mutex::new(HashSet::new()),
            cross_server_mail: RwLock::new(None),
        }))
    }

    pub fn set_wake_launcher(&self, launcher: MailboxWakeLauncher) {
        *self.wake_launcher.write() = Some(launcher);
    }

    pub fn set_cross_server_mail(&self, cs: Arc<crate::cross_server_mail::CrossServerMailService>) {
        *self.cross_server_mail.write() = Some(cs);
    }

    pub fn enable_default_wake_launcher(&self) {
        let mb_db = self.db.clone();
        self.set_wake_launcher(Arc::new(move |store, target_sid, run_id, prompt| {
            let sess = store
                .get_session(&target_sid)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "target session not found".to_string())?;
            let (claim_id, through_seq, exchange_ctx) = mb_db.read(|conn| {
                let wake_meta = conn
                    .query_row(
                        "SELECT claim_id, through_seq FROM chat_mailbox_wakes WHERE target_session_id=?1",
                        [&target_sid],
                        |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?)),
                    )
                    .optional()
                    .unwrap_or(None)
                    .unwrap_or((None, 1));
                let ex_ctx: Option<(String, String)> = conn
                    .query_row(
                        "SELECT e.exchange_id, e.source_session_id FROM chat_mailbox_messages m \
                         JOIN cross_chat_envelopes e ON e.id = m.message_id \
                         WHERE m.target_session_id=?1 AND m.excluded_at IS NULL AND m.read_at IS NULL \
                           AND e.exchange_id IS NOT NULL \
                         ORDER BY m.mailbox_seq DESC LIMIT 1",
                        [&target_sid],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )
                    .optional()
                    .unwrap_or(None);
                let resp_route: Option<String> = ex_ctx.as_ref().and_then(|(_, src_sid)| {
                    conn.query_row(
                        "SELECT route_id FROM agent_handoff_routes WHERE source_session_id=?1 AND target_session_id=?2 AND revoked_at IS NULL LIMIT 1",
                        params![&target_sid, src_sid],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                    .unwrap_or(None)
                });
                (
                    wake_meta.0.unwrap_or_else(|| new_id("mailwake", 32)),
                    wake_meta.1.max(1),
                    ex_ctx.map(|(eid, _)| (eid, resp_route)),
                )
            });
            let prompt_sha256 = hex::encode(Sha256::digest(prompt.as_bytes()));
            let mut extra = BTreeMap::from([
                ("mailbox_wake_through_seq".into(), json!(through_seq)),
                ("provider_input_sha256".into(), json!(prompt_sha256)),
            ]);
            if let Some((ex_id, resp_route_id)) = exchange_ctx {
                extra.insert("cross_chat_exchange_id".into(), json!(ex_id));
                if let Some(rr) = resp_route_id {
                    extra.insert("response_route_id".into(), json!(rr));
                }
            }
            store
                .append_event(
                    &target_sid,
                    Event {
                        event_type: "turn_started".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(sess.backend),
                        prompt: Some(String::new()),
                        provider_generated: true,
                        mailbox_wake_id: Some(claim_id),
                        purpose: Some("chat_mailbox_wake".into()),
                        extra,
                        ..Default::default()
                    },
                    4096,
                )
                .map_err(|e| e.to_string())?;
            crate::providers::spawn_provider_turn(store, sess, run_id, prompt);
            Ok(())
        }));
    }

    /// Single-row SQL route lookup avoiding full `list_routes` + N+1 `get_session` on every handoff.
    pub fn resolve_route_by_id(&self, source_sid: &str, route_id: &str) -> Result<Option<(String, String, bool)>, ApiError> {
        self.db.read(|conn| {
            conn.query_row(
                "SELECT target_session_id, pair_id, handover_and_archive FROM agent_handoff_routes \
                 WHERE route_id=?1 AND source_session_id=?2 AND revoked_at IS NULL",
                params![route_id, source_sid],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? != 0)),
            )
            .optional()
            .map_err(db_err)
        })
    }

    /// Single-row SQL route lookup returning `(target_session_id, alias, handover_and_archive)` for job snapshots.
    pub fn resolve_route_meta_by_id(&self, source_sid: &str, route_id: &str) -> Result<Option<(String, String, bool)>, ApiError> {
        self.db.read(|conn| {
            conn.query_row(
                "SELECT target_session_id, alias, handover_and_archive FROM agent_handoff_routes \
                 WHERE route_id=?1 AND source_session_id=?2 AND revoked_at IS NULL",
                params![route_id, source_sid],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? != 0)),
            )
            .optional()
            .map_err(db_err)
        })
    }

    /// Read-only lookup of an existing active route from `source_sid` to `target_sid`.
    pub fn find_active_route(&self, source_sid: &str, target_sid: &str) -> Result<Option<Value>, ApiError> {
        self.db.read(|conn| {
            conn.query_row(
                "SELECT route_id, pair_id, alias, actions_json, revision_num, handover_and_archive, handover_and_archive_mode \
                 FROM agent_handoff_routes \
                 WHERE source_session_id=?1 AND target_session_id=?2 AND revoked_at IS NULL LIMIT 1",
                params![source_sid, target_sid],
                |r| {
                    let actions_j: String = r.get(3)?;
                    let actions: Vec<String> = serde_json::from_str(&actions_j).unwrap_or_else(|_| vec!["instruction".into()]);
                    let ha = r.get::<_, i64>(5)? != 0;
                    let ha_mode: Option<String> = r.get(6)?;
                    Ok(json!({
                        "route_id": r.get::<_, String>(0)?,
                        "source_session_id": source_sid,
                        "target_session_id": target_sid,
                        "pair_id": r.get::<_, String>(1)?,
                        "alias": r.get::<_, String>(2)?,
                        "actions": actions,
                        "revision": r.get::<_, u64>(4)?.to_string(),
                        "handover_and_archive": ha,
                        "handover_and_archive_mode": ha_mode,
                    }))
                },
            )
            .optional()
            .map_err(db_err)
        })
    }

    fn active_pair_ids_for_session(&self, conn: &rusqlite::Connection, session_id: &str) -> HashSet<String> {
        let mut pairs = HashSet::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT pair_id FROM agent_handoff_routes \
             WHERE (source_session_id=?1 OR target_session_id=?1) AND revoked_at IS NULL",
        ) {
            if let Ok(rows) = stmt.query_map([session_id], |r| r.get::<_, String>(0)) {
                for pid in rows.flatten() {
                    pairs.insert(pid);
                }
            }
        }
        if let Some(cs) = self.cross_server_mail.read().clone() {
            pairs.extend(cs.active_pair_ids_for_session(session_id));
        }
        pairs
    }

    fn evict_expired_live_waiters(&self) {
        let ttl = Duration::from_secs(LIVE_WAITER_TTL_SECS);
        let mut map = self.live_waiters.lock();
        map.retain(|_, (_, created)| created.elapsed() < ttl);
    }

    /// Reserve a coalesced wake for an external (e.g. cross-server) mail delivery into `target_sid`
    /// only when unread mail exists for that session.
    pub fn notify_external_mail_wake(&self, target_sid: &str) {
        let now = Utc::now().to_rfc3339();
        let reserved = self.db.write(|conn| {
            let max_unread: Option<i64> = conn
                .query_row(
                    "SELECT MAX(mailbox_seq) FROM chat_mailbox_messages \
                     WHERE target_session_id=?1 AND excluded_at IS NULL AND read_at IS NULL",
                    [target_sid],
                    |r| r.get(0),
                )
                .ok()
                .flatten();
            let Some(seq) = max_unread else {
                return false;
            };
            let _ = conn.execute(
                "INSERT INTO chat_mailbox_wakes (target_session_id,last_attempt_seq,suppressed_seq,through_seq,claim_id,state,updated_at) \
                 VALUES (?1,0,0,?2,?3,'reserved',?4) \
                 ON CONFLICT(target_session_id) DO UPDATE SET \
                   through_seq=MAX(through_seq, excluded.through_seq), \
                   state=CASE WHEN state='admitted' THEN state WHEN excluded.through_seq > MAX(last_attempt_seq, suppressed_seq) THEN 'reserved' ELSE state END, \
                   failure_status=CASE WHEN state='admitted' THEN failure_status WHEN excluded.through_seq > MAX(last_attempt_seq, suppressed_seq) THEN NULL ELSE failure_status END, \
                   updated_at=excluded.updated_at",
                params![target_sid, seq, new_id("mailwake", 32), now],
            );
            true
        });
        if reserved {
            self.wake_notify.notify_one();
        }
    }

    /// Reserve a coalesced wake for an external mail delivery only if `msg_id` is still unread & non-excluded.
    pub fn notify_external_mail_wake_if_unread(&self, target_sid: &str, msg_id: &str) {
        let unread_seq: Option<i64> = self.db.read(|conn| {
            conn.query_row(
                "SELECT mailbox_seq FROM chat_mailbox_messages \
                 WHERE target_session_id=?1 AND message_id=?2 AND excluded_at IS NULL AND read_at IS NULL",
                params![target_sid, msg_id],
                |r| r.get(0),
            )
            .optional()
            .unwrap_or(None)
        });
        if unread_seq.is_some() {
            self.notify_external_mail_wake(target_sid);
        }
    }

    pub fn from_store(store: Arc<ServerStore>) -> Result<Arc<Self>> {
        let dir = default_state_dir(&store);
        let reg = registry_for_store(&store);
        Self::open(store, reg, dir)
    }

    pub fn unified_db(&self) -> &Arc<UnifiedMetaDb> { &self.db }

    fn effective_handover_and_archive(&self, _target_sid: &str, route_flag: bool) -> bool {
        // load-bearing: handover_and_archive authority belongs strictly to the individual route row,
        // never inherited across unrelated routes targeting the same session.
        route_flag
    }

    fn sync_target_handover_flag(&self, target_sid: &str) {
        let any_active_ha = self.db.read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM agent_handoff_routes \
                 WHERE target_session_id=?1 AND revoked_at IS NULL AND handover_and_archive != 0",
                [target_sid],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
                > 0
        });
        if let Ok(Some(sess)) = self.store.get_session(target_sid) {
            if sess.handover_and_archive != any_active_ha {
                let _ = self
                    .store
                    .patch_session(target_sid, &json!({ "handover_and_archive": any_active_ha }));
            }
        }
    }

    pub fn clear_handover_for_target(&self, target_sid: &str) {
        let now = Utc::now().to_rfc3339();
        self.db.write(|conn| {
            let _ = conn.execute(
                "UPDATE agent_handoff_routes \
                 SET handover_and_archive=0, handover_and_archive_mode=NULL, updated_at=?1 \
                 WHERE target_session_id=?2 AND revoked_at IS NULL AND handover_and_archive != 0",
                params![now, target_sid],
            );
        });
    }

    fn is_launching_wake(&self, target_sid: &str, run_id: Option<&str>) -> bool {
        let Some(rid) = run_id else {
            return false;
        };
        self.launching_wakes
            .lock()
            .contains(&(target_sid.to_string(), rid.to_string()))
    }

    pub fn suppress_wakes_for_stop(&self, target_sid: &str) {
        let now = Utc::now().to_rfc3339();
        self.db.write(|conn| {
            let max_seq: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(mailbox_seq), 0) FROM chat_mailbox_messages \
                     WHERE target_session_id=?1 AND excluded_at IS NULL",
                    [target_sid],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let clear_stale_admitted = conn
                .query_row(
                    "SELECT state, run_id FROM chat_mailbox_wakes WHERE target_session_id=?1",
                    [target_sid],
                    |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)),
                )
                .optional()
                .unwrap_or(None)
                .is_some_and(|(st, rid)| {
                    st.as_deref() == Some("admitted")
                        && !rid.as_deref().is_some_and(|r| self.store.is_run_active(target_sid, r))
                        && !self.is_launching_wake(target_sid, rid.as_deref())
                });
            let _ = conn.execute(
                "INSERT INTO chat_mailbox_wakes (target_session_id,last_attempt_seq,suppressed_seq,through_seq,claim_id,state,run_id,updated_at) \
                 VALUES (?1,0,?2,?2,NULL,NULL,NULL,?3) \
                 ON CONFLICT(target_session_id) DO UPDATE SET \
                   suppressed_seq=MAX(suppressed_seq, excluded.suppressed_seq), \
                   state=CASE WHEN state='reserved' OR (?4 != 0 AND state='admitted') THEN NULL ELSE state END, \
                   run_id=CASE WHEN state='reserved' OR (?4 != 0 AND state='admitted') THEN NULL ELSE run_id END, \
                   updated_at=excluded.updated_at",
                params![target_sid, max_seq, now, i64::from(clear_stale_admitted)],
            );
        });
    }

    pub fn recover_wakes_on_startup(&self) -> usize {
        let now = Utc::now().to_rfc3339();
        let rows: Vec<(String, Option<String>)> = self.db.read(|conn| {
            let Ok(mut stmt) = conn.prepare(
                "SELECT target_session_id, run_id FROM chat_mailbox_wakes WHERE state='admitted'",
            ) else {
                return Vec::new();
            };
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))
                .ok()
                .map(|rs| rs.filter_map(Result::ok).collect())
                .unwrap_or_default()
        });
        let mut recovered = 0usize;
        for (sid, run_id) in rows {
            if run_id.as_deref().is_some_and(|rid| self.store.is_run_active(&sid, rid)) {
                continue;
            }
            // Distinguish legacy Python/completed `'admitted'` wake rows from interrupted/crashed
            // wakes: completed runs only re-wake for newer unread mail (`> last_attempt_seq`),
            // while interrupted/crashed wakes retry unread mail above `suppressed_seq`.
            let run_completed_cleanly = run_id.as_deref().is_some_and(|rid| {
                self.store
                    .load_events_page_filtered(&sid, 0, None, 256, true, true, EventPageFilter::Compact)
                    .unwrap_or_default()
                    .iter()
                    .any(|ev| {
                        ev.run_id.as_deref() == Some(rid)
                            && (ev.event_type == "turn_finished"
                                || (ev.event_type == "turn_stopped"
                                    && ev.recovered_after_restart != Some(true)))
                    })
            });
            let (changed, has_unread) = self.db.write(|conn| {
                let current: Option<(Option<String>, Option<String>, i64, i64)> = conn
                    .query_row(
                        "SELECT state, run_id, last_attempt_seq, suppressed_seq FROM chat_mailbox_wakes WHERE target_session_id=?1",
                        [&sid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()
                    .unwrap_or(None);
                let Some((cur_state, cur_run_id, cur_last_attempt, suppressed)) = current else {
                    return (false, false);
                };
                if cur_state.as_deref() != Some("admitted") || cur_run_id != run_id {
                    return (false, false);
                }
                let active_pairs = self.active_pair_ids_for_session(conn, &sid);
                let cutoff = if run_completed_cleanly {
                    cur_last_attempt.max(suppressed)
                } else {
                    suppressed
                };
                let mut stmt = match conn.prepare(
                    "SELECT mailbox_seq, pair_id FROM chat_mailbox_messages \
                     WHERE target_session_id=?1 AND excluded_at IS NULL AND read_at IS NULL AND mailbox_seq>?2",
                ) {
                    Ok(s) => s,
                    Err(_) => return (false, false),
                };
                let max_eligible: Option<i64> = stmt
                    .query_map(params![&sid, cutoff], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                    })
                    .ok()
                    .map(|rs| {
                        rs.filter_map(Result::ok)
                            .filter(|(_, pid)| active_pairs.contains(pid))
                            .map(|(seq, _)| seq)
                            .max()
                    })
                    .flatten();
                if let Some(seq) = max_eligible {
                    let next_last_attempt = if run_completed_cleanly {
                        cur_last_attempt
                    } else {
                        cur_last_attempt.min(seq.saturating_sub(1)).max(0)
                    };
                    let updated = conn
                        .execute(
                            "UPDATE chat_mailbox_wakes \
                             SET state='reserved', run_id=NULL, failure_status=NULL, \
                                 through_seq=MAX(through_seq, ?1), last_attempt_seq=?2, updated_at=?3 \
                             WHERE target_session_id=?4 AND state='admitted' AND run_id IS ?5",
                            params![seq, next_last_attempt, now, &sid, run_id.as_deref()],
                        )
                        .unwrap_or(0);
                    (updated > 0, updated > 0)
                } else {
                    let updated = conn
                        .execute(
                            "UPDATE chat_mailbox_wakes \
                             SET state=NULL, run_id=NULL, failure_status=NULL, updated_at=?1 \
                             WHERE target_session_id=?2 AND state='admitted' AND run_id IS ?3",
                            params![now, &sid, run_id.as_deref()],
                        )
                        .unwrap_or(0);
                    (updated > 0, false)
                }
            });
            if changed {
                recovered += 1;
            }
            if has_unread {
                self.wake_notify.notify_one();
            }
        }
        recovered
    }

    pub fn import_legacy_routes_from_store(&self) -> usize {
        let Ok(sessions) = self.store.list_sessions() else {
            return 0;
        };
        let now = Utc::now().to_rfc3339();
        let mut imported = 0usize;
        self.db.write(|conn| {
            for sess in &sessions {
                let Some(routes) = sess.extra.get("provider_cross_chat_routes").and_then(Value::as_array) else {
                    continue;
                };
                for r in routes {
                    if r.get("revoked_at").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()) {
                        continue;
                    }
                    let Some(route_id) = r.get("route_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    let Some(target_sid) = r.get("target_session_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    if target_sid == sess.id {
                        continue;
                    }
                    let pair_id = r
                        .get("pair_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| new_id("pair", 32));
                    let raw_alias = r
                        .get("alias")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("chat");
                    let alias = if is_valid_manual_alias(raw_alias) {
                        raw_alias.to_string()
                    } else {
                        sanitize_auto_alias(raw_alias)
                    };
                    let acts: Vec<String> = r
                        .get("actions")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .filter(|a| is_valid_route_action(a))
                                .map(ToString::to_string)
                                .collect()
                        })
                        .filter(|v: &Vec<String>| !v.is_empty())
                        .unwrap_or_else(|| vec!["instruction".to_string(), "request_reply".to_string()]);
                    let acts_json = serde_json::to_string(&acts).unwrap_or_else(|_| "[\"instruction\"]".into());
                    let rev = r
                        .get("revision")
                        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok())))
                        .unwrap_or(1)
                        .max(1);
                    let ha = r.get("handover_and_archive").and_then(Value::as_bool).unwrap_or(false);
                    let ha_mode = r
                        .get("handover_and_archive_mode")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let ca = r.get("created_at").and_then(Value::as_str).unwrap_or(&now);
                    let ua = r.get("updated_at").and_then(Value::as_str).unwrap_or(ca);
                    let exists: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM agent_handoff_routes WHERE route_id=?1 OR (source_session_id=?2 AND target_session_id=?3 AND revoked_at IS NULL)",
                            params![route_id, &sess.id, target_sid],
                            |row| row.get(0),
                        )
                        .unwrap_or(0);
                    if exists > 0 {
                        continue;
                    }
                    if conn
                        .execute(
                            "INSERT OR IGNORE INTO agent_handoff_routes (route_id,source_session_id,target_session_id,pair_id,alias,actions_json,revision_num,handover_and_archive,handover_and_archive_mode,created_at,updated_at) \
                             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                            params![route_id, &sess.id, target_sid, pair_id, alias, acts_json, rev, i64::from(ha), ha_mode, ca, ua],
                        )
                        .unwrap_or(0)
                        > 0
                    {
                        imported += 1;
                    }
                }
            }
        });
        imported
    }

    pub fn update_envelope_target_body(&self, envelope_id: &str, target_body: &str, message_revision: u64) {
        let now = Utc::now().to_rfc3339();
        self.db.write(|conn| {
            let _ = conn.execute(
                "UPDATE cross_chat_envelopes SET target_body=?1, message_revision=?2, updated_at=?3 WHERE id=?4",
                params![target_body, message_revision as i64, now, envelope_id],
            );
        });
    }

    pub fn on_session_deleted(&self, session_id: &str) {
        let now = Utc::now().to_rfc3339();
        let (cancelled_exchanges, affected_targets) = self.db.write(|conn| {
            let pair_ids: Vec<String> = conn
                .prepare("SELECT DISTINCT pair_id FROM agent_handoff_routes WHERE (source_session_id=?1 OR target_session_id=?1) AND revoked_at IS NULL")
                .ok()
                .and_then(|mut s| {
                    s.query_map([session_id], |r| r.get::<_, String>(0))
                        .ok()
                        .map(|rs| rs.filter_map(Result::ok).collect())
                })
                .unwrap_or_default();
            let mut targets = HashSet::new();
            for pid in &pair_ids {
                if let Ok(mut s) = conn.prepare("SELECT target_session_id FROM agent_handoff_routes WHERE pair_id=?1 AND revoked_at IS NULL") {
                    if let Ok(rs) = s.query_map([pid], |r| r.get::<_, String>(0)) {
                        for t in rs.flatten() {
                            if t != session_id {
                                targets.insert(t);
                            }
                        }
                    }
                }
                let _ = conn.execute(
                    "UPDATE agent_handoff_routes SET revoked_at=?1, handover_and_archive=0, handover_and_archive_mode=NULL, updated_at=?1 WHERE pair_id=?2 AND revoked_at IS NULL",
                    params![now, pid],
                );
            }
            let _ = conn.execute(
                "UPDATE chat_mailbox_messages SET excluded_at=?1, excluded_reason='session_deleted' \
                 WHERE (target_session_id=?2 OR source_session_id=?2) AND excluded_at IS NULL",
                params![now, session_id],
            );
            let _ = conn.execute("DELETE FROM chat_mailbox_wakes WHERE target_session_id=?1", [session_id]);
            let exs: Vec<(String, String)> = conn
                .prepare("SELECT id, inbound_leg_id FROM cross_chat_exchanges WHERE (source_session_id=?1 OR target_session_id=?1) AND status='open'")
                .ok()
                .and_then(|mut s| {
                    s.query_map([session_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                        .ok()
                        .map(|rs| rs.filter_map(Result::ok).collect())
                })
                .unwrap_or_default();
            let _ = conn.execute(
                "UPDATE cross_chat_exchanges SET status='cancelled', updated_at=?1 WHERE (source_session_id=?2 OR target_session_id=?2) AND status='open'",
                params![now, session_id],
            );
            (exs, targets)
        });
        for (ex_id, leg_id) in cancelled_exchanges {
            if let Some((tx, _)) = self.live_waiters.lock().remove(&(ex_id.clone(), leg_id.clone())) {
                let _ = tx.send(Some(json!({
                    "exchange_id": ex_id,
                    "inbound_leg_id": leg_id,
                    "status": "cancelled",
                    "reason": "session_deleted",
                })));
            }
        }
        for t in affected_targets {
            self.sync_target_handover_flag(&t);
        }
    }

    fn route_target_projection(&self, target_sid: &str) -> Value {
        match self.store.get_session(target_sid).ok().flatten() {
            Some(sess) => {
                let (available, unavailable_reason) = match check_session_handoff_eligible(&sess) {
                    Ok(()) => (true, None),
                    Err((reason, _, _)) => (false, Some(reason)),
                };
                json!({
                    "session_id": target_sid,
                    "title": sess.title,
                    "folder": sess.folder,
                    "backend": sess.backend.as_str(),
                    "archived": sess.archived,
                    "available": available,
                    "unavailable_reason": unavailable_reason,
                })
            }
            None => json!({
                "session_id": target_sid,
                "title": Value::Null,
                "folder": Value::Null,
                "backend": Value::Null,
                "archived": false,
                "available": false,
                "unavailable_reason": "target_missing",
            }),
        }
    }

    fn format_route_row(
        &self,
        source_sid: &str,
        source_archived: bool,
        rid: &str,
        target: &str,
        pair: &str,
        alias: &str,
        actions_j: &str,
        rev: u64,
        ha: i64,
        ha_mode: Option<&str>,
        ca: &str,
        ua: &str,
    ) -> Value {
        let actions: Vec<String> = serde_json::from_str(actions_j).unwrap_or_else(|_| vec!["instruction".into()]);
        let effective_ha = self.effective_handover_and_archive(target, ha != 0);
        let mut target_obj = self.route_target_projection(target);
        let title = target_obj["title"].as_str().map(ToString::to_string).unwrap_or_else(|| target.to_string());
        let mut available = target_obj["available"].as_bool().unwrap_or(false);
        if source_archived && available {
            available = false;
            target_obj["available"] = json!(false);
            target_obj["unavailable_reason"] = json!("source_archived");
        }
        json!({
            "route_id": rid,
            "source_session_id": source_sid,
            "target_session_id": target,
            "pair_id": pair,
            "alias": alias,
            "title": title,
            "actions": actions,
            "revision": rev.to_string(),
            "handover_and_archive": effective_ha,
            "handover_and_archive_mode": if effective_ha { ha_mode.map(|s| json!(s)).unwrap_or(Value::Null) } else { Value::Null },
            "available": available,
            "target": target_obj,
            "created_at": ca,
            "updated_at": ua,
        })
    }

    pub fn list_routes(&self, source_sid: &str) -> Result<Vec<Value>, ApiError> {
        let Some(src_sess) = self.store.get_session(source_sid).map_err(db_err)? else {
            return Err(ApiError::detail(StatusCode::NOT_FOUND, "session not found"));
        };
        let rows: Vec<(String, String, String, String, String, u64, i64, Option<String>, String, String)> = self.db.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT route_id,target_session_id,pair_id,alias,actions_json,revision_num,handover_and_archive,handover_and_archive_mode,created_at,updated_at \
                 FROM agent_handoff_routes WHERE source_session_id=?1 AND revoked_at IS NULL ORDER BY created_at ASC",
            ).map_err(db_err)?;
            let out: Vec<_> = stmt
                .query_map([source_sid], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?))
                })
                .map_err(db_err)?
                .filter_map(Result::ok)
                .collect();
            Ok::<_, ApiError>(out)
        })?;
        Ok(rows
            .into_iter()
            .map(|(rid, target, pair, alias, actions_j, rev, ha, ha_mode, ca, ua)| {
                self.format_route_row(
                    source_sid,
                    src_sess.archived,
                    &rid,
                    &target,
                    &pair,
                    &alias,
                    &actions_j,
                    rev,
                    ha,
                    ha_mode.as_deref(),
                    &ca,
                    &ua,
                )
            })
            .collect())
    }

    pub fn create_route(&self, source_sid: &str, target_sid: &str, alias: &str, actions: Vec<String>, handover_and_archive: bool) -> Result<Value, ApiError> {
        if source_sid == target_sid {
            return Err(ApiError::detail(StatusCode::BAD_REQUEST, "a chat cannot route to itself"));
        }
        let Some(src_sess) = self.store.get_session(source_sid).map_err(db_err)? else {
            return Err(ApiError::detail(StatusCode::NOT_FOUND, "session not found"));
        };
        if src_sess.archived {
            return Err(ApiError::detail(StatusCode::CONFLICT, "source session is archived"));
        }
        let Some(tgt_sess) = self.store.get_session(target_sid).map_err(db_err)? else {
            return Err(ApiError::detail(StatusCode::NOT_FOUND, "session not found"));
        };
        if let Err((_, status, msg)) = check_session_handoff_eligible(&tgt_sess) {
            return Err(ApiError::detail(status, msg));
        }
        let clean_alias = alias.trim();
        if !is_valid_manual_alias(clean_alias) {
            return Err(ApiError::detail(
                StatusCode::UNPROCESSABLE_ENTITY,
                "alias must match ^[a-z][a-z0-9_-]{0,31}$",
            ));
        }
        let acts = normalize_route_actions(actions, true)?;
        let mut sorted_req_acts = acts.clone();
        sorted_req_acts.sort();
        let (rid, pair_id, now) = (new_id("route", 32), new_id("pair", 32), Utc::now().to_rfc3339());
        let acts_json = serde_json::to_string(&acts).unwrap_or_else(|_| "[\"instruction\"]".into());
        let existing_same: Option<(String, String, String, String, u64, i64, Option<String>, String, String)> = self.db.write(|conn| {
            if let Some(ex) = conn
                .query_row(
                    "SELECT route_id,pair_id,alias,actions_json,revision_num,handover_and_archive,handover_and_archive_mode,created_at,updated_at \
                     FROM agent_handoff_routes WHERE source_session_id=?1 AND target_session_id=?2 AND revoked_at IS NULL",
                    params![source_sid, target_sid],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, u64>(4)?, r.get::<_, i64>(5)?, r.get::<_, Option<String>>(6)?, r.get::<_, String>(7)?, r.get::<_, String>(8)?)),
                )
                .optional()
                .map_err(db_err)?
            {
                let mut ex_acts: Vec<String> = serde_json::from_str(&ex.3).unwrap_or_default();
                ex_acts.sort();
                if ex.2 == clean_alias && ex_acts == sorted_req_acts && (ex.5 != 0) == handover_and_archive {
                    return Ok(Some(ex));
                }
                return Err(ApiError::detail(StatusCode::CONFLICT, "target chat is already configured"));
            }
            let dup_alias: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM agent_handoff_routes WHERE source_session_id=?1 AND alias=?2 AND revoked_at IS NULL",
                    params![source_sid, clean_alias],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            if dup_alias > 0 {
                return Err(ApiError::detail(StatusCode::CONFLICT, "route alias is already configured"));
            }
            let ha_mode: Option<&str> = handover_and_archive.then_some("menu");
            conn.execute(
                "INSERT INTO agent_handoff_routes (route_id,source_session_id,target_session_id,pair_id,alias,actions_json,revision_num,handover_and_archive,handover_and_archive_mode,created_at,updated_at) \
                 VALUES (?1,?2,?3,?4,?5,?6,1,?7,?8,?9,?9)",
                params![rid, source_sid, target_sid, pair_id, clean_alias, acts_json, i64::from(handover_and_archive), ha_mode, now],
            )
            .map_err(db_err)?;
            Ok(None)
        })?;
        if let Some((ex_rid, ex_pair, ex_alias, ex_acts_j, ex_rev, ex_ha, ex_ha_mode, ex_ca, ex_ua)) = existing_same {
            return Ok(self.format_route_row(
                source_sid,
                src_sess.archived,
                &ex_rid,
                target_sid,
                &ex_pair,
                &ex_alias,
                &ex_acts_j,
                ex_rev,
                ex_ha,
                ex_ha_mode.as_deref(),
                &ex_ca,
                &ex_ua,
            ));
        }
        if handover_and_archive {
            self.sync_target_handover_flag(target_sid);
        }
        let extra = BTreeMap::from([
            ("route_id".into(), json!(rid)),
            ("revision".into(), json!("1")),
            ("alias".into(), json!(clean_alias)),
            ("actions".into(), json!(acts)),
            ("handover_and_archive".into(), json!(handover_and_archive)),
        ]);
        let _ = self.store.append_event(
            source_sid,
            Event {
                event_type: "agent_handoff_route_created".into(),
                target_session_id: Some(target_sid.to_string()),
                target_title: Some(tgt_sess.title.clone()),
                message: Some(format!("Granted cross-chat route to {}", tgt_sess.title)),
                extra,
                ..Default::default()
            },
            4096,
        );
        Ok(self.format_route_row(
            source_sid,
            src_sess.archived,
            &rid,
            target_sid,
            &pair_id,
            clean_alias,
            &acts_json,
            1,
            i64::from(handover_and_archive),
            handover_and_archive.then_some("menu"),
            &now,
            &now,
        ))
    }

    /// Idempotently ensure a durable cross-chat handoff route exists for an `@Chat` reference
    /// (and optionally its reciprocal reply route sharing the same `pair_id`).
    pub fn ensure_chat_reference_route(
        &self,
        source_sid: &str,
        target_sid: &str,
        alias_hint: &str,
        grant_reciprocal: bool,
    ) -> Result<Value, ApiError> {
        self.ensure_chat_reference_route_with_handover(
            source_sid,
            target_sid,
            alias_hint,
            grant_reciprocal,
            false,
            None,
        )
    }

    pub fn ensure_chat_reference_route_with_handover(
        &self,
        source_sid: &str,
        target_sid: &str,
        alias_hint: &str,
        grant_reciprocal: bool,
        handover_and_archive: bool,
        handover_and_archive_mode: Option<&str>,
    ) -> Result<Value, ApiError> {
        if source_sid == target_sid {
            return Err(ApiError::detail(StatusCode::BAD_REQUEST, "a chat cannot route to itself"));
        }
        let Some(src_sess) = self.store.get_session(source_sid).map_err(db_err)? else {
            return Err(ApiError::detail(StatusCode::NOT_FOUND, "source session not found"));
        };
        if src_sess.archived {
            return Err(ApiError::detail(StatusCode::CONFLICT, "source session is archived"));
        }
        let Some(tgt_sess) = self.store.get_session(target_sid).map_err(db_err)? else {
            return Err(ApiError::detail(StatusCode::NOT_FOUND, "target session not found"));
        };
        if let Err((_, status, msg)) = check_session_handoff_eligible(&tgt_sess) {
            return Err(ApiError::detail(status, msg));
        }
        let clean_mode: Option<String> = if handover_and_archive {
            match handover_and_archive_mode.map(str::trim).filter(|s| !s.is_empty()) {
                Some("new_agent") => Some("new_agent".to_string()),
                Some("menu") | None => Some("menu".to_string()),
                Some(other) => {
                    return Err(ApiError::detail(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        format!("unsupported handover_and_archive_mode: {other}"),
                    ));
                }
            }
        } else {
            None
        };
        let now = Utc::now().to_rfc3339();
        let default_acts_json = "[\"instruction\",\"request_reply\"]";
        let (route_id, pair_id, alias, rev, final_ha, final_mode, created_forward, updated_ha) = self.db.write(|conn| {
            let existing: Option<(String, String, String, u64, i64, Option<String>)> = conn
                .query_row(
                    "SELECT route_id, pair_id, alias, revision_num, handover_and_archive, handover_and_archive_mode \
                     FROM agent_handoff_routes \
                     WHERE source_session_id=?1 AND target_session_id=?2 AND revoked_at IS NULL",
                    params![source_sid, target_sid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .optional()
                .map_err(db_err)?;

            let pick_unique_alias = |conn: &rusqlite::Connection, owner_sid: &str, base_raw: &str| -> String {
                let base = sanitize_auto_alias(base_raw);
                let mut candidate = base.clone();
                let mut suffix = 2u32;
                while conn
                    .query_row(
                        "SELECT COUNT(*) FROM agent_handoff_routes WHERE source_session_id=?1 AND alias=?2 AND revoked_at IS NULL",
                        params![owner_sid, candidate],
                        |r| r.get::<_, i64>(0),
                    )
                    .unwrap_or(0)
                    > 0
                {
                    let suf = format!("-{suffix}");
                    let max_prefix = 32usize.saturating_sub(suf.len());
                    let prefix: String = base.chars().take(max_prefix).collect();
                    candidate = format!("{prefix}{suf}");
                    suffix += 1;
                }
                candidate
            };

            let (rid, pair_id, alias, rev, ha, ha_mode, created_forward, updated_ha) =
                if let Some((rid, pair_id, alias, cur_rev, cur_ha, cur_mode)) = existing {
                    let cur_ha_bool = cur_ha != 0;
                    if handover_and_archive && (!cur_ha_bool || cur_mode != clean_mode) {
                        let next_rev = cur_rev + 1;
                        let next_mode = clean_mode.clone().or(cur_mode);
                        conn.execute(
                            "UPDATE agent_handoff_routes SET handover_and_archive=1, handover_and_archive_mode=?1, revision_num=?2, updated_at=?3 WHERE route_id=?4",
                            params![next_mode, next_rev, now, rid],
                        )
                        .map_err(db_err)?;
                        (rid, pair_id, alias, next_rev, true, next_mode, false, true)
                    } else {
                        (rid, pair_id, alias, cur_rev, cur_ha_bool, cur_mode, false, false)
                    }
                } else {
                    let rid = new_id("route", 32);
                    let pair_id = new_id("pair", 32);
                    let base_alias = if alias_hint.trim().is_empty() {
                        tgt_sess.title.as_str()
                    } else {
                        alias_hint
                    };
                    let alias = pick_unique_alias(conn, source_sid, base_alias);
                    conn.execute(
                        "INSERT INTO agent_handoff_routes (route_id,source_session_id,target_session_id,pair_id,alias,actions_json,revision_num,handover_and_archive,handover_and_archive_mode,created_at,updated_at) \
                         VALUES (?1,?2,?3,?4,?5,?6,1,?7,?8,?9,?9)",
                        params![rid, source_sid, target_sid, pair_id, alias, default_acts_json, i64::from(handover_and_archive), clean_mode, now],
                    )
                    .map_err(db_err)?;
                    (rid, pair_id, alias, 1, handover_and_archive, clean_mode.clone(), true, handover_and_archive)
                };

            if grant_reciprocal {
                let rev_exists: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM agent_handoff_routes WHERE source_session_id=?1 AND target_session_id=?2 AND revoked_at IS NULL",
                        params![target_sid, source_sid],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                if rev_exists == 0 {
                    let rev_rid = new_id("route", 32);
                    let rev_alias = pick_unique_alias(conn, target_sid, &src_sess.title);
                    let _ = conn.execute(
                        "INSERT INTO agent_handoff_routes (route_id,source_session_id,target_session_id,pair_id,alias,actions_json,revision_num,handover_and_archive,handover_and_archive_mode,created_at,updated_at) \
                         VALUES (?1,?2,?3,?4,?5,?6,1,0,NULL,?7,?7)",
                        params![rev_rid, target_sid, source_sid, pair_id, rev_alias, default_acts_json, now],
                    );
                }
            }

            Ok::<_, ApiError>((rid, pair_id, alias, rev, ha, ha_mode, created_forward, updated_ha))
        })?;
        if updated_ha {
            self.sync_target_handover_flag(target_sid);
        }
        if created_forward {
            let extra = BTreeMap::from([
                ("route_id".into(), json!(route_id)),
                ("revision".into(), json!(rev.to_string())),
                ("alias".into(), json!(alias)),
                ("actions".into(), json!(["instruction", "request_reply"])),
                ("handover_and_archive".into(), json!(final_ha)),
                ("handover_and_archive_mode".into(), json!(final_mode)),
            ]);
            let _ = self.store.append_event(
                source_sid,
                Event {
                    event_type: "agent_handoff_route_created".into(),
                    target_session_id: Some(target_sid.to_string()),
                    target_title: Some(tgt_sess.title.clone()),
                    message: Some(format!("Granted cross-chat route to {}", tgt_sess.title)),
                    extra,
                    ..Default::default()
                },
                4096,
            );
        }
        Ok(json!({
            "route_id": route_id,
            "source_session_id": source_sid,
            "target_session_id": target_sid,
            "pair_id": pair_id,
            "alias": alias,
            "revision": rev.to_string(),
            "handover_and_archive": final_ha,
            "handover_and_archive_mode": final_mode,
        }))
    }

    pub fn patch_route(&self, source_sid: &str, route_id: &str, expected_rev: u64, alias: Option<String>, actions: Option<Vec<String>>, handover_and_archive: Option<bool>) -> Result<Value, ApiError> {
        if alias.is_none() && actions.is_none() && handover_and_archive.is_none() {
            return Err(ApiError::detail(
                StatusCode::BAD_REQUEST,
                "patch_route requires at least one of alias, actions, or handover_and_archive",
            ));
        }
        let validated_alias = match alias {
            Some(a) => {
                let clean = a.trim().to_string();
                if !is_valid_manual_alias(&clean) {
                    return Err(ApiError::detail(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "alias must match ^[a-z][a-z0-9_-]{0,31}$",
                    ));
                }
                Some(clean)
            }
            None => None,
        };
        let validated_actions = match actions {
            Some(acts) => Some(normalize_route_actions(acts, false)?),
            None => None,
        };
        let src_archived = self
            .store
            .get_session(source_sid)
            .ok()
            .flatten()
            .is_some_and(|s| s.archived);

        enum PatchOutcome {
            Updated {
                target: String,
                pair_id: String,
                next_alias: String,
                next_acts: Vec<String>,
                next_acts_j: String,
                next_rev: u64,
                next_ha: bool,
                next_ha_mode: Option<String>,
                created_at: String,
                now: String,
            },
            Missing,
            RevisionMismatch {
                cur_rev: u64,
                target: String,
                pair_id: String,
                cur_alias: String,
                cur_acts_j: String,
                cur_ha: i64,
                cur_ha_mode: Option<String>,
                created_at: String,
                updated_at: String,
            },
        }

        let outcome = self.db.write(|conn| {
            let row = conn
                .query_row(
                    "SELECT target_session_id,pair_id,alias,actions_json,revision_num,handover_and_archive,handover_and_archive_mode,created_at,updated_at \
                     FROM agent_handoff_routes WHERE route_id=?1 AND source_session_id=?2 AND revoked_at IS NULL",
                    params![route_id, source_sid],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, u64>(4)?,
                            r.get::<_, i64>(5)?,
                            r.get::<_, Option<String>>(6)?,
                            r.get::<_, String>(7)?,
                            r.get::<_, String>(8)?,
                        ))
                    },
                )
                .optional()
                .map_err(db_err)?;
            let Some((target, pair_id, cur_alias, cur_acts_j, cur_rev, cur_ha, cur_ha_mode, created_at, updated_at)) = row else {
                return Ok(PatchOutcome::Missing);
            };
            if cur_rev != expected_rev {
                return Ok(PatchOutcome::RevisionMismatch {
                    cur_rev,
                    target,
                    pair_id,
                    cur_alias,
                    cur_acts_j,
                    cur_ha,
                    cur_ha_mode,
                    created_at,
                    updated_at,
                });
            }
            let next_alias = validated_alias.unwrap_or(cur_alias);
            let dup_alias: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM agent_handoff_routes WHERE source_session_id=?1 AND alias=?2 AND route_id!=?3 AND revoked_at IS NULL",
                    params![source_sid, next_alias, route_id],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            if dup_alias > 0 {
                return Err(ApiError::detail(StatusCode::CONFLICT, "route alias is already configured"));
            }
            let next_acts = validated_actions
                .unwrap_or_else(|| serde_json::from_str(&cur_acts_j).unwrap_or_else(|_| vec!["instruction".into()]));
            let next_acts_j = serde_json::to_string(&next_acts).unwrap_or_else(|_| "[\"instruction\"]".into());
            let next_ha = handover_and_archive.unwrap_or(cur_ha != 0);
            let next_ha_mode = if next_ha {
                cur_ha_mode.or_else(|| Some("menu".to_string()))
            } else {
                None
            };
            let (next_rev, now) = (cur_rev + 1, Utc::now().to_rfc3339());
            conn.execute(
                "UPDATE agent_handoff_routes SET alias=?1, actions_json=?2, revision_num=?3, handover_and_archive=?4, handover_and_archive_mode=?5, updated_at=?6 WHERE route_id=?7",
                params![next_alias, next_acts_j, next_rev, i64::from(next_ha), next_ha_mode, now, route_id],
            )
            .map_err(db_err)?;
            Ok(PatchOutcome::Updated {
                target,
                pair_id,
                next_alias,
                next_acts,
                next_acts_j,
                next_rev,
                next_ha,
                next_ha_mode,
                created_at,
                now,
            })
        })?;

        match outcome {
            PatchOutcome::Missing => Err(ApiError::route_revision_conflict_with_route(expected_rev, None, Value::Null)),
            PatchOutcome::RevisionMismatch {
                cur_rev,
                target,
                pair_id,
                cur_alias,
                cur_acts_j,
                cur_ha,
                cur_ha_mode,
                created_at,
                updated_at,
            } => {
                let current_route = self.format_route_row(
                    source_sid,
                    src_archived,
                    route_id,
                    &target,
                    &pair_id,
                    &cur_alias,
                    &cur_acts_j,
                    cur_rev,
                    cur_ha,
                    cur_ha_mode.as_deref(),
                    &created_at,
                    &updated_at,
                );
                Err(ApiError::route_revision_conflict_with_route(
                    expected_rev,
                    Some(cur_rev),
                    current_route,
                ))
            }
            PatchOutcome::Updated {
                target,
                pair_id,
                next_alias,
                next_acts,
                next_acts_j,
                next_rev,
                next_ha,
                next_ha_mode,
                created_at,
                now,
            } => {
                self.sync_target_handover_flag(&target);
                let extra = BTreeMap::from([
                    ("route_id".into(), json!(route_id)),
                    ("revision".into(), json!(next_rev.to_string())),
                    ("alias".into(), json!(next_alias)),
                    ("actions".into(), json!(next_acts)),
                    ("handover_and_archive".into(), json!(next_ha)),
                ]);
                let _ = self.store.append_event(
                    source_sid,
                    Event {
                        event_type: "agent_handoff_route_updated".into(),
                        target_session_id: Some(target.clone()),
                        message: Some(format!("Updated cross-chat route {next_alias}")),
                        extra,
                        ..Default::default()
                    },
                    4096,
                );
                Ok(self.format_route_row(
                    source_sid,
                    src_archived,
                    route_id,
                    &target,
                    &pair_id,
                    &next_alias,
                    &next_acts_j,
                    next_rev,
                    i64::from(next_ha),
                    next_ha_mode.as_deref(),
                    &created_at,
                    &now,
                ))
            }
        }
    }

    pub fn revoke_route(&self, source_sid: &str, route_id: &str) -> Result<Value, ApiError> {
        self.revoke_route_with_revision(source_sid, route_id, None)
    }

    pub fn revoke_route_with_revision(&self, source_sid: &str, route_id: &str, expected_rev: Option<u64>) -> Result<Value, ApiError> {
        let src_archived = self
            .store
            .get_session(source_sid)
            .ok()
            .flatten()
            .is_some_and(|s| s.archived);

        enum RevokeOutcome {
            Revoked {
                target_sid: String,
                pair_id: String,
                alias: String,
                cur_rev: u64,
                actions: Vec<String>,
            },
            Missing,
            Mismatch {
                expected: u64,
                cur_rev: u64,
                target: String,
                pair_id: String,
                alias: String,
                actions_j: String,
                ha: i64,
                ha_mode: Option<String>,
                created_at: String,
                updated_at: String,
            },
        }

        let now = Utc::now().to_rfc3339();
        let outcome = self.db.write(|conn| {
            let row = conn
                .query_row(
                    "SELECT target_session_id, pair_id, alias, actions_json, revision_num, handover_and_archive, handover_and_archive_mode, created_at, updated_at \
                     FROM agent_handoff_routes WHERE route_id=?1 AND source_session_id=?2 AND revoked_at IS NULL",
                    params![route_id, source_sid],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, u64>(4)?,
                            r.get::<_, i64>(5)?,
                            r.get::<_, Option<String>>(6)?,
                            r.get::<_, String>(7)?,
                            r.get::<_, String>(8)?,
                        ))
                    },
                )
                .optional()
                .map_err(db_err)?;
            let Some((target, pair_id, alias, actions_j, cur_rev, ha, ha_mode, created_at, updated_at)) = row else {
                return Ok(RevokeOutcome::Missing);
            };
            if let Some(exp) = expected_rev {
                if cur_rev != exp {
                    return Ok(RevokeOutcome::Mismatch {
                        expected: exp,
                        cur_rev,
                        target,
                        pair_id,
                        alias,
                        actions_j,
                        ha,
                        ha_mode,
                        created_at,
                        updated_at,
                    });
                }
            }
            // load-bearing: revoke BOTH paired directions sharing `pair_id` atomically and exclude
            // all mailbox messages on that pair so revoked mail is neither readable nor wakeable.
            conn.execute(
                "UPDATE agent_handoff_routes SET revoked_at=?1, handover_and_archive=0, handover_and_archive_mode=NULL, updated_at=?1 \
                 WHERE pair_id=?2 AND revoked_at IS NULL",
                params![now, pair_id],
            )
            .map_err(db_err)?;
            let _ = conn.execute(
                "UPDATE chat_mailbox_messages SET excluded_at=?1, excluded_reason='revoked' \
                 WHERE pair_id=?2 AND excluded_at IS NULL",
                params![now, pair_id],
            );
            let actions: Vec<String> = serde_json::from_str(&actions_j).unwrap_or_else(|_| vec!["instruction".into()]);
            Ok(RevokeOutcome::Revoked {
                target_sid: target,
                pair_id,
                alias,
                cur_rev,
                actions,
            })
        })?;

        match outcome {
            RevokeOutcome::Missing => {
                if let Some(exp) = expected_rev {
                    Err(ApiError::route_revision_conflict_with_route(exp, None, Value::Null))
                } else {
                    Err(ApiError::detail(StatusCode::NOT_FOUND, "agent handoff route was not found"))
                }
            }
            RevokeOutcome::Mismatch {
                expected,
                cur_rev,
                target,
                pair_id,
                alias,
                actions_j,
                ha,
                ha_mode,
                created_at,
                updated_at,
            } => {
                let current_route = self.format_route_row(
                    source_sid,
                    src_archived,
                    route_id,
                    &target,
                    &pair_id,
                    &alias,
                    &actions_j,
                    cur_rev,
                    ha,
                    ha_mode.as_deref(),
                    &created_at,
                    &updated_at,
                );
                Err(ApiError::route_revision_conflict_with_route(
                    expected,
                    Some(cur_rev),
                    current_route,
                ))
            }
            RevokeOutcome::Revoked {
                target_sid,
                pair_id,
                alias,
                cur_rev,
                actions,
            } => {
                self.sync_target_handover_flag(&target_sid);
                self.sync_target_handover_flag(source_sid);
                let extra = BTreeMap::from([
                    ("route_id".into(), json!(route_id)),
                    ("pair_id".into(), json!(pair_id)),
                    ("revision".into(), json!(cur_rev.to_string())),
                    ("alias".into(), json!(alias)),
                    ("actions".into(), json!(actions)),
                ]);
                let _ = self.store.append_event(
                    source_sid,
                    Event {
                        event_type: "agent_handoff_route_deleted".into(),
                        target_session_id: Some(target_sid),
                        message: Some(format!("Revoked cross-chat route {alias}")),
                        extra,
                        ..Default::default()
                    },
                    4096,
                );
                Ok(json!({ "ok": true, "deleted": true, "route_id": route_id }))
            }
        }
    }

    pub fn store_mailbox_envelope(&self, source_sid: &str, target_sid: &str, pair_id: &str, run_id: &str, body: &str, reply_to: Option<&str>) -> Result<Value, ApiError> {
        self.store_mailbox_envelope_full(
            source_sid,
            target_sid,
            pair_id,
            run_id,
            "instruction",
            body,
            reply_to,
            None,
            None,
            None,
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn store_mailbox_envelope_full(
        &self,
        source_sid: &str,
        target_sid: &str,
        pair_id: &str,
        run_id: &str,
        kind: &str,
        body: &str,
        reply_to: Option<&str>,
        idempotency_key: Option<&str>,
        attachments: Option<&[Value]>,
        exchange_id: Option<&str>,
        inbound_leg_id: Option<&str>,
        source_user_instruction: Option<&str>,
        source_user_delegation_action: Option<&str>,
    ) -> Result<Value, ApiError> {
        if let Some(ikey) = idempotency_key.map(str::trim).filter(|s| !s.is_empty()) {
            let existing: Option<(String, i64, String, String)> = self.db.read(|conn| {
                conn.query_row(
                    "SELECT e.id, COALESCE(m.mailbox_seq, 0), e.status, e.created_at \
                     FROM cross_chat_envelopes e \
                     LEFT JOIN chat_mailbox_messages m ON m.message_id = e.id \
                     WHERE e.source_session_id=?1 AND e.source_run_id=?2 AND e.idempotency_key=?3 LIMIT 1",
                    params![source_sid, run_id, ikey],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .unwrap_or(None)
            });
            if let Some((eid, seq, status, created_at)) = existing {
                return Ok(json!({
                    "message_id": eid,
                    "mailbox_seq": seq,
                    "source_session_id": source_sid,
                    "target_session_id": target_sid,
                    "pair_id": pair_id,
                    "status": status,
                    "delivery_mode": "mailbox",
                    "stored_at": created_at,
                    "duplicate": true,
                }));
            }
        }
        let (env_id, now) = (new_id("mail", 32), Utc::now().to_rfc3339());
        let clean_ikey = idempotency_key.map(str::trim).filter(|s| !s.is_empty());
        let att_json = attachments
            .filter(|a| !a.is_empty())
            .map(|a| serde_json::to_string(a).unwrap_or_default());
        let seq = self.db.write(|conn| {
            conn.execute(
                "INSERT INTO cross_chat_envelopes (id,source_session_id,target_session_id,kind,delivery_mode,status,authorization_kind,authorization_pair_id,source_run_id,body,reply_to_message_id,source_user_instruction,source_user_delegation_action,attachments_json,idempotency_key,exchange_id,inbound_leg_id,created_at,updated_at) \
                 VALUES (?1,?2,?3,?4,'mailbox','stored','configured_route',?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?15)",
                params![env_id, source_sid, target_sid, kind, pair_id, run_id, body, reply_to, source_user_instruction, source_user_delegation_action, att_json, clean_ikey, exchange_id, inbound_leg_id, now],
            ).map_err(db_err)?;
            conn.execute(
                "INSERT INTO chat_mailbox_messages (message_id,source_session_id,target_session_id,pair_id,stored_at,in_reply_to_message_id) \
                 VALUES (?1,?2,?3,?4,?5,?6)",
                params![env_id, source_sid, target_sid, pair_id, now, reply_to],
            ).map_err(db_err)?;
            let seq = conn.last_insert_rowid();
            // Durable coalesced wake reservation for target session (only waking when seq > max(last_attempt_seq, suppressed_seq)).
            let _ = conn.execute(
                "INSERT INTO chat_mailbox_wakes (target_session_id,last_attempt_seq,suppressed_seq,through_seq,claim_id,state,updated_at) \
                 VALUES (?1,0,0,?2,?3,'reserved',?4) \
                 ON CONFLICT(target_session_id) DO UPDATE SET \
                   through_seq=MAX(through_seq,excluded.through_seq), \
                   state=CASE WHEN state='admitted' THEN state WHEN excluded.through_seq > MAX(last_attempt_seq, suppressed_seq) THEN 'reserved' ELSE state END, \
                   failure_status=CASE WHEN state='admitted' THEN failure_status WHEN excluded.through_seq > MAX(last_attempt_seq, suppressed_seq) THEN NULL ELSE failure_status END, \
                   updated_at=excluded.updated_at",
                params![target_sid, seq, new_id("mailwake", 32), now],
            );
            Ok::<_, ApiError>(seq)
        })?;
        self.wake_notify.notify_one();
        // Publish durable timeline cards so both source and target chats render the DM immediately.
        let src_title = self
            .store
            .get_session(source_sid)
            .ok()
            .flatten()
            .map(|s| s.title)
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| source_sid.to_string());
        let tgt_title = self
            .store
            .get_session(target_sid)
            .ok()
            .flatten()
            .map(|s| s.title)
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| target_sid.to_string());
        let preview: String = body.chars().take(4096).collect();
        let body_chars = body.chars().count();
        let body_sha256 = hex::encode(Sha256::digest(body.as_bytes()));
        let mut base_extra = BTreeMap::from([
            ("cross_chat_envelope_id".into(), json!(env_id)),
            ("message_id".into(), json!(env_id)),
            ("conversation_id".into(), json!(pair_id)),
            ("conversation_mode".into(), json!("async_route_v1")),
            ("inbox_state".into(), json!("unread")),
            ("handoff_action".into(), json!(kind)),
            ("action".into(), json!(kind)),
            ("kind".into(), json!(kind)),
            ("handoff_preview".into(), json!(preview)),
            ("message_body".into(), json!(body)),
            ("message_revision".into(), json!(0)),
            ("message_edited_by_user".into(), json!(false)),
            ("handoff_body_chars".into(), json!(body_chars)),
            ("handoff_body_sha256".into(), json!(body_sha256)),
            ("handoff_body_truncated".into(), json!(body_chars > 4096)),
            ("mailbox_seq".into(), json!(seq)),
            ("stored_at".into(), json!(now)),
            ("reply_to_message_id".into(), json!(reply_to)),
        ]);
        if let Some(atts) = attachments.filter(|a| !a.is_empty()) {
            base_extra.insert("attachments".into(), json!(atts));
        }
        if let Some(ex_id) = exchange_id {
            base_extra.insert("exchange_id".into(), json!(ex_id));
        }
        let _ = self.store.append_event(
            source_sid,
            Event {
                event_type: "chat_conversation_message_registered".into(),
                run_id: (!run_id.is_empty()).then(|| run_id.to_string()),
                message: Some("Agent mail stored in the chat inbox.".into()),
                source_session_id: Some(source_sid.to_string()),
                target_session_id: Some(target_sid.to_string()),
                source_title: Some(src_title.clone()),
                target_title: Some(tgt_title.clone()),
                handoff_id: Some(env_id.clone()),
                handoff_status: Some("stored".into()),
                delivery_mode: Some("mailbox".into()),
                extra: base_extra.clone(),
                ..Default::default()
            },
            8192,
        );
        let _ = self.store.append_event(
            target_sid,
            Event {
                event_type: "chat_conversation_message_received".into(),
                message: Some("Agent mail stored in the chat inbox.".into()),
                source_session_id: Some(source_sid.to_string()),
                target_session_id: Some(target_sid.to_string()),
                source_title: Some(src_title),
                target_title: Some(tgt_title),
                handoff_id: Some(env_id.clone()),
                handoff_status: Some("stored".into()),
                delivery_mode: Some("mailbox".into()),
                extra: base_extra,
                ..Default::default()
            },
            8192,
        );
        Ok(json!({
            "message_id": env_id,
            "mailbox_seq": seq,
            "source_session_id": source_sid,
            "target_session_id": target_sid,
            "pair_id": pair_id,
            "status": "stored",
            "delivery_mode": "mailbox",
            "stored_at": now,
            "duplicate": false,
            "attachments": attachments.map(|a| a.len()).unwrap_or(0),
        }))
    }

    /// Persists an inbound cross-server mail into this session's mailbox, publishes the
    /// timeline card, and reserves a coalesced wake so the target agent receives & reads it.
    pub fn record_cross_server_inbox_message(
        &self,
        msg_id: &str,
        pair_id: &str,
        source_server_identity: &str,
        source_server_name: &str,
        source_sid: &str,
        source_title: &str,
        target_sid: &str,
        body: &str,
    ) -> Result<i64, ApiError> {
        self.record_cross_server_inbox_message_full(
            msg_id,
            pair_id,
            source_server_identity,
            source_server_name,
            source_sid,
            source_title,
            target_sid,
            body,
            None,
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_cross_server_inbox_message_full(
        &self,
        msg_id: &str,
        pair_id: &str,
        source_server_identity: &str,
        source_server_name: &str,
        source_sid: &str,
        source_title: &str,
        target_sid: &str,
        body: &str,
        reply_to: Option<&str>,
        attachments: Option<&[Value]>,
        source_user_instruction: Option<&str>,
        source_user_delegation_action: Option<&str>,
    ) -> Result<i64, ApiError> {
        let sender_key = format!("{source_server_identity}/{source_sid}");
        let now = Utc::now().to_rfc3339();
        let att_json = attachments
            .filter(|a| !a.is_empty())
            .map(|a| serde_json::to_string(a).unwrap_or_default());
        let seq = self.db.write(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO cross_chat_envelopes (id,source_session_id,target_session_id,kind,delivery_mode,status,authorization_kind,authorization_pair_id,source_run_id,body,reply_to_message_id,source_user_instruction,source_user_delegation_action,attachments_json,created_at,updated_at) \
                 VALUES (?1,?2,?3,'instruction','mailbox','stored','cross_server_route',?4,'',?5,?6,?7,?8,?9,?10,?10)",
                params![msg_id, sender_key, target_sid, pair_id, body, reply_to, source_user_instruction, source_user_delegation_action, att_json, now],
            ).map_err(db_err)?;
            let inserted = conn.execute(
                "INSERT OR IGNORE INTO chat_mailbox_messages (message_id,source_session_id,target_session_id,pair_id,stored_at,in_reply_to_message_id) \
                 VALUES (?1,?2,?3,?4,?5,?6)",
                params![msg_id, sender_key, target_sid, pair_id, now, reply_to],
            ).map_err(db_err)?;
            let seq: i64 = if inserted > 0 {
                conn.last_insert_rowid()
            } else {
                conn.query_row(
                    "SELECT mailbox_seq FROM chat_mailbox_messages WHERE message_id=?1",
                    [msg_id],
                    |r| r.get(0),
                ).unwrap_or(0)
            };
            if inserted > 0 {
                let _ = conn.execute(
                    "INSERT INTO chat_mailbox_wakes (target_session_id,last_attempt_seq,suppressed_seq,through_seq,claim_id,state,updated_at) \
                     VALUES (?1,0,0,?2,?3,'reserved',?4) \
                     ON CONFLICT(target_session_id) DO UPDATE SET \
                       through_seq=MAX(through_seq,excluded.through_seq), \
                       state=CASE WHEN state='admitted' THEN state WHEN excluded.through_seq > MAX(last_attempt_seq, suppressed_seq) THEN 'reserved' ELSE state END, \
                       failure_status=CASE WHEN state='admitted' THEN failure_status WHEN excluded.through_seq > MAX(last_attempt_seq, suppressed_seq) THEN NULL ELSE failure_status END, \
                       updated_at=excluded.updated_at",
                    params![target_sid, seq, new_id("mailwake", 32), now],
                );
            }
            Ok::<_, ApiError>((seq, inserted > 0))
        })?;
        if seq.1 {
            self.wake_notify.notify_one();
            let tgt_title = self
                .store
                .get_session(target_sid)
                .ok()
                .flatten()
                .map(|s| s.title)
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| target_sid.to_string());
            let src_label = if source_server_name.trim().is_empty() {
                source_title.to_string()
            } else {
                format!("{source_title} ({source_server_name})")
            };
            let preview: String = body.chars().take(4096).collect();
            let body_chars = body.chars().count();
            let body_sha256 = hex::encode(Sha256::digest(body.as_bytes()));
            let mut extra = BTreeMap::from([
                ("cross_chat_envelope_id".into(), json!(msg_id)),
                ("message_id".into(), json!(msg_id)),
                ("conversation_id".into(), json!(pair_id)),
                ("conversation_mode".into(), json!("async_route_v1")),
                ("inbox_state".into(), json!("unread")),
                ("handoff_action".into(), json!("instruction")),
                ("action".into(), json!("instruction")),
                ("kind".into(), json!("instruction")),
                ("handoff_preview".into(), json!(preview)),
                ("message_body".into(), json!(body)),
                ("message_revision".into(), json!(0)),
                ("message_edited_by_user".into(), json!(false)),
                ("handoff_body_chars".into(), json!(body_chars)),
                ("handoff_body_sha256".into(), json!(body_sha256)),
                ("handoff_body_truncated".into(), json!(body_chars > 4096)),
                ("mailbox_seq".into(), json!(seq.0)),
                ("stored_at".into(), json!(now)),
                ("reply_to_message_id".into(), json!(reply_to)),
                ("source_server_identity".into(), json!(source_server_identity)),
                ("source_server_name".into(), json!(source_server_name)),
            ]);
            if let Some(atts) = attachments.filter(|a| !a.is_empty()) {
                extra.insert("attachments".into(), json!(atts));
            }
            let _ = self.store.append_event(
                target_sid,
                Event {
                    event_type: "chat_conversation_message_received".into(),
                    message: Some("Cross-server agent mail stored in the chat inbox.".into()),
                    source_session_id: Some(sender_key),
                    target_session_id: Some(target_sid.to_string()),
                    source_title: Some(src_label),
                    target_title: Some(tgt_title),
                    handoff_id: Some(msg_id.to_string()),
                    handoff_status: Some("stored".into()),
                    delivery_mode: Some("mailbox".into()),
                    extra,
                    ..Default::default()
                },
                8192,
            );
        }
        Ok(seq.0)
    }

    pub fn record_cross_server_sent_event(
        &self,
        source_sid: &str,
        run_id: &str,
        msg_id: &str,
        pair_id: &str,
        target_server_identity: &str,
        target_server_name: &str,
        target_sid: &str,
        target_title: &str,
        body: &str,
    ) {
        self.record_cross_server_sent_event_with_meta(
            source_sid,
            run_id,
            msg_id,
            pair_id,
            target_server_identity,
            target_server_name,
            target_sid,
            target_title,
            body,
            None,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_cross_server_sent_event_with_meta(
        &self,
        source_sid: &str,
        run_id: &str,
        msg_id: &str,
        pair_id: &str,
        target_server_identity: &str,
        target_server_name: &str,
        target_sid: &str,
        target_title: &str,
        body: &str,
        reply_to: Option<&str>,
        attachments: Option<&[Value]>,
    ) {
        let src_title = self
            .store
            .get_session(source_sid)
            .ok()
            .flatten()
            .map(|s| s.title)
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| source_sid.to_string());
        let tgt_label = if target_server_name.trim().is_empty() {
            target_title.to_string()
        } else {
            format!("{target_title} ({target_server_name})")
        };
        let preview: String = body.chars().take(4096).collect();
        let body_chars = body.chars().count();
        let body_sha256 = hex::encode(Sha256::digest(body.as_bytes()));
        let mut extra = BTreeMap::from([
            ("cross_chat_envelope_id".into(), json!(msg_id)),
            ("message_id".into(), json!(msg_id)),
            ("conversation_id".into(), json!(pair_id)),
            ("conversation_mode".into(), json!("async_route_v1")),
            ("inbox_state".into(), json!("unread")),
            ("handoff_action".into(), json!("instruction")),
            ("action".into(), json!("instruction")),
            ("kind".into(), json!("instruction")),
            ("handoff_preview".into(), json!(preview)),
            ("message_body".into(), json!(body)),
            ("message_revision".into(), json!(0)),
            ("message_edited_by_user".into(), json!(false)),
            ("handoff_body_chars".into(), json!(body_chars)),
            ("handoff_body_sha256".into(), json!(body_sha256)),
            ("handoff_body_truncated".into(), json!(body_chars > 4096)),
            ("target_server_identity".into(), json!(target_server_identity)),
            ("target_server_name".into(), json!(target_server_name)),
            ("reply_to_message_id".into(), json!(reply_to)),
            ("stored_at".into(), json!(Utc::now().to_rfc3339())),
        ]);
        if let Some(atts) = attachments.filter(|a| !a.is_empty()) {
            extra.insert("attachments".into(), json!(atts));
        }
        let _ = self.store.append_event(
            source_sid,
            Event {
                event_type: "chat_conversation_message_registered".into(),
                run_id: (!run_id.is_empty()).then(|| run_id.to_string()),
                message: Some("Cross-server agent mail queued for delivery.".into()),
                source_session_id: Some(source_sid.to_string()),
                target_session_id: Some(format!("{target_server_identity}/{target_sid}")),
                source_title: Some(src_title),
                target_title: Some(tgt_label),
                handoff_id: Some(msg_id.to_string()),
                handoff_status: Some("stored".into()),
                delivery_mode: Some("mailbox".into()),
                extra,
                ..Default::default()
            },
            8192,
        );
    }

    fn list_wake_candidates(&self, limit: i64) -> Vec<(String, i64, bool, Option<String>)> {
        self.db.read(|conn| {
            let Ok(mut stmt) = conn.prepare(
                "SELECT target_session_id, through_seq, state='admitted', run_id \
                 FROM chat_mailbox_wakes \
                 WHERE state='reserved' \
                    OR (state='admitted' AND through_seq > MAX(last_attempt_seq, suppressed_seq)) \
                 ORDER BY updated_at ASC LIMIT ?1",
            ) else {
                return Vec::new();
            };
            stmt.query_map([limit.clamp(1, 64)], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })
            .ok()
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default()
        })
    }

    /// Reconciles a stale `'admitted'` wake row at runtime once the target session is proven idle
    /// and the prior `run_id` is no longer active (e.g. legacy Python `'admitted'` row or missed
    /// `complete_wake`), returning the updated `through_seq` if new unread mail merits a wake.
    fn reconcile_stale_admitted_wake(&self, target_sid: &str, stale_run_id: Option<&str>) -> Option<i64> {
        if self.store.is_session_running(target_sid)
            || self.store.is_session_rewinding(target_sid)
            || stale_run_id.is_some_and(|rid| self.store.is_run_active(target_sid, rid))
            || self.is_launching_wake(target_sid, stale_run_id)
        {
            return None;
        }
        if let Some(queue) = self.store.queue_owner.read().upgrade() {
            if queue.has_any_queued_turn_or_fence(target_sid) {
                return None;
            }
        }
        let now = Utc::now().to_rfc3339();
        self.db.write(|conn| {
            let current: Option<(Option<String>, Option<String>, i64, i64)> = conn
                .query_row(
                    "SELECT state, run_id, last_attempt_seq, suppressed_seq FROM chat_mailbox_wakes WHERE target_session_id=?1",
                    [target_sid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .unwrap_or(None);
            let Some((cur_state, cur_run_id, last_attempt, suppressed)) = current else {
                return None;
            };
            if cur_state.as_deref() != Some("admitted") || cur_run_id.as_deref() != stale_run_id {
                return None;
            }
            let active_pairs = self.active_pair_ids_for_session(conn, target_sid);
            let cutoff = last_attempt.max(suppressed);
            let Ok(mut stmt) = conn.prepare(
                "SELECT mailbox_seq, pair_id FROM chat_mailbox_messages \
                 WHERE target_session_id=?1 AND excluded_at IS NULL AND read_at IS NULL AND mailbox_seq>?2",
            ) else {
                return None;
            };
            let max_eligible = stmt
                .query_map(params![target_sid, cutoff], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })
                .ok()
                .map(|rs| {
                    rs.filter_map(Result::ok)
                        .filter(|(_, pid)| active_pairs.contains(pid))
                        .map(|(seq, _)| seq)
                        .max()
                })
                .flatten();
            if let Some(seq) = max_eligible {
                let updated = conn
                    .execute(
                        "UPDATE chat_mailbox_wakes \
                         SET state='reserved', run_id=NULL, failure_status=NULL, \
                             through_seq=MAX(through_seq, ?1), updated_at=?2 \
                         WHERE target_session_id=?3 AND state='admitted' AND run_id IS ?4",
                        params![seq, now, target_sid, stale_run_id],
                    )
                    .unwrap_or(0);
                (updated > 0).then_some(seq)
            } else {
                let _ = conn.execute(
                    "UPDATE chat_mailbox_wakes \
                     SET state=NULL, run_id=NULL, failure_status=NULL, updated_at=?1 \
                     WHERE target_session_id=?2 AND state='admitted' AND run_id IS ?3",
                    params![now, target_sid, stale_run_id],
                );
                None
            }
        })
    }

    pub fn list_reserved_wakes(&self, limit: i64) -> Vec<(String, i64)> {
        self.db.read(|conn| {
            let Ok(mut stmt) = conn.prepare(
                "SELECT target_session_id, through_seq FROM chat_mailbox_wakes WHERE state='reserved' ORDER BY updated_at ASC LIMIT ?1",
            ) else {
                return Vec::new();
            };
            stmt.query_map([limit.clamp(1, 64)], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .ok()
                .map(|rows| rows.filter_map(Result::ok).collect())
                .unwrap_or_default()
        })
    }

    pub fn complete_wake(&self, target_sid: &str, run_id: &str) {
        let has_newer = self.db.write(|conn| {
            let row = conn
                .query_row(
                    "SELECT last_attempt_seq, through_seq, suppressed_seq FROM chat_mailbox_wakes WHERE target_session_id=?1 AND run_id=?2",
                    params![target_sid, run_id],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
                )
                .optional()
                .unwrap_or(None);
            let Some((attempted, through, suppressed)) = row else {
                return false;
            };
            let now = Utc::now().to_rfc3339();
            if through > attempted && through > suppressed {
                let _ = conn.execute(
                    "UPDATE chat_mailbox_wakes SET state='reserved', run_id=NULL, updated_at=?1 WHERE target_session_id=?2",
                    params![now, target_sid],
                );
                true
            } else {
                let _ = conn.execute(
                    "UPDATE chat_mailbox_wakes SET state=NULL, run_id=NULL, updated_at=?1 WHERE target_session_id=?2 AND run_id=?3",
                    params![now, target_sid, run_id],
                );
                false
            }
        });
        if has_newer {
            self.wake_notify.notify_one();
        }
    }

    /// Returns `(total_unread_active, max_seq_above_cutoff)` where `cutoff = max(last_attempt_seq, suppressed_seq)`.
    /// A new wake requires `max_seq_above_cutoff > 0`, while the wake prompt reports `total_unread_active`.
    fn count_eligible_unread_for_wake(&self, target_sid: &str) -> (i64, i64) {
        self.db.read(|conn| {
            let active_pairs = self.active_pair_ids_for_session(conn, target_sid);
            let (last_attempt, suppressed): (i64, i64) = conn
                .query_row(
                    "SELECT last_attempt_seq, suppressed_seq FROM chat_mailbox_wakes WHERE target_session_id=?1",
                    [target_sid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap_or((0, 0));
            let cutoff = last_attempt.max(suppressed);
            let Ok(mut stmt) = conn.prepare(
                "SELECT mailbox_seq, pair_id FROM chat_mailbox_messages \
                 WHERE target_session_id=?1 AND excluded_at IS NULL AND read_at IS NULL",
            ) else {
                return (0, 0);
            };
            let mut total_unread = 0i64;
            let mut max_new_seq = 0i64;
            if let Ok(rows) = stmt.query_map([target_sid], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            }) {
                for (seq, pid) in rows.flatten() {
                    if active_pairs.contains(&pid) {
                        total_unread += 1;
                        if seq > cutoff && seq > max_new_seq {
                            max_new_seq = seq;
                        }
                    }
                }
            }
            (total_unread, max_new_seq)
        })
    }

    fn clear_reserved_wake(&self, target_sid: &str) {
        let now = Utc::now().to_rfc3339();
        self.db.write(|conn| {
            let _ = conn.execute(
                "UPDATE chat_mailbox_wakes SET state=NULL, run_id=NULL, updated_at=?1 WHERE target_session_id=?2 AND state='reserved'",
                params![now, target_sid],
            );
        });
    }

    fn try_dispatch_single_wake(
        self: &Arc<Self>,
        launcher: &MailboxWakeLauncher,
        target_sid: &str,
        through_seq: i64,
    ) -> bool {
        let Some(sess) = self.store.get_session(target_sid).ok().flatten() else {
            self.record_wake_failure(target_sid, "session_not_found");
            return false;
        };
        if let Err((reason, _, _)) = check_session_handoff_eligible(&sess) {
            if reason == "target_initializing" {
                return false;
            }
            self.record_wake_failure(target_sid, reason);
            return false;
        }
        if sess
            .extra
            .get("codex_goal_time_budget_exhausted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return false;
        }
        if self.store.is_session_running(target_sid) || self.store.is_session_rewinding(target_sid) {
            return false;
        }
        if let Some(queue) = self.store.queue_owner.read().upgrade() {
            if queue.has_any_queued_turn_or_fence(target_sid) {
                return false;
            }
        }
        let (unread_count, eligible_max_seq) = self.count_eligible_unread_for_wake(target_sid);
        if unread_count <= 0 || eligible_max_seq <= 0 {
            self.clear_reserved_wake(target_sid);
            return false;
        }
        let eff_through = through_seq.max(eligible_max_seq);
        let run_id = format!("run_{}", &Uuid::new_v4().simple().to_string()[..12]);
        struct LaunchingWakeGuard<'a> {
            set: &'a Mutex<HashSet<(String, String)>>,
            key: (String, String),
        }
        impl Drop for LaunchingWakeGuard<'_> {
            fn drop(&mut self) {
                self.set.lock().remove(&self.key);
            }
        }
        let launch_key = (target_sid.to_string(), run_id.clone());
        self.launching_wakes.lock().insert(launch_key.clone());
        let _launching_guard = LaunchingWakeGuard {
            set: &self.launching_wakes,
            key: launch_key,
        };
        let Ok(Some(_claim)) = self.claim_coalesced_wake_through(target_sid, &run_id, eff_through) else {
            return false;
        };
        let prompt = format!(
            "You have {unread_count} unread peer mail message(s) in your AgentsDock mailbox (through_seq={eff_through}). \
             Inspect unread senders with your AgentsDock `chats` tool (`chats inbox`), read them with \
             `chats read --sender <source_session_id>`, and reply via `chats list` + `chats send --route <route_id> --message \"...\"` \
             (or `chats respond-current --message \"...\"` when answering a live exchange) using your configured \
             AgentsDock provider MCP `run` tool (`helper: \"chats\"`) or the `chats` helper. \
             If this chat was created for a delegated task, name it after that task with `chats title \"<title>\"` \
             once the task is clear. Do not resume a paused goal or repeat completed work merely because mail arrived."
        );
        let mut rx = self.store.subscribe_session(target_sid);
        match launcher(self.store.clone(), target_sid.to_string(), run_id.clone(), prompt) {
            Ok(()) => {
                // `store.finish_active_run` calls `complete_wake` directly for real provider turns.
                // Keep a lightweight fallback listener for custom/test launchers that emit `turn_finished`
                // without registering an active run, never breaking early on non-terminal `"error"` events.
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    let mb = Arc::clone(self);
                    let sid = target_sid.to_string();
                    let rid = run_id.clone();
                    rt.spawn(async move {
                        loop {
                            match tokio::time::timeout(Duration::from_secs(60), rx.recv()).await {
                                Ok(Ok(ev))
                                    if ev.run_id.as_deref() == Some(rid.as_str())
                                        && matches!(ev.event_type.as_str(), "turn_finished" | "turn_stopped") =>
                                {
                                    break;
                                }
                                Ok(Ok(_)) => continue,
                                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                                Ok(Err(broadcast::error::RecvError::Closed)) => break,
                                Err(_) => {
                                    // If a real run is still active, keep waiting; otherwise exit cleanly.
                                    if mb.store.is_run_active(&sid, &rid) {
                                        continue;
                                    }
                                    // Check if wake row was already completed by `finish_active_run`.
                                    let still_admitted = mb.db.read(|conn| {
                                        conn.query_row(
                                            "SELECT state, run_id FROM chat_mailbox_wakes WHERE target_session_id=?1",
                                            [&sid],
                                            |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)),
                                        )
                                        .optional()
                                        .unwrap_or(None)
                                        .is_some_and(|(st, r)| st.as_deref() == Some("admitted") && r.as_deref() == Some(rid.as_str()))
                                    });
                                    if !still_admitted {
                                        return;
                                    }
                                    // Run is no longer active yet the wake row remained admitted
                                    // (e.g. missed broadcast or non-registered launcher exit):
                                    // break out to run `complete_wake` instead of spinning forever.
                                    break;
                                }
                            }
                        }
                        mb.complete_wake(&sid, &rid);
                    });
                }
                true
            }
            Err(err) => {
                self.record_wake_failure(target_sid, &err);
                false
            }
        }
    }

    fn dispatch_wake_candidate(
        self: &Arc<Self>,
        launcher: &MailboxWakeLauncher,
        target_sid: &str,
        through_seq: i64,
        is_admitted: bool,
        run_id: Option<&str>,
    ) -> bool {
        let effective_through = if is_admitted {
            let Some(seq) = self.reconcile_stale_admitted_wake(target_sid, run_id) else {
                return false;
            };
            through_seq.max(seq)
        } else {
            through_seq
        };
        self.try_dispatch_single_wake(launcher, target_sid, effective_through)
    }

    /// Processes all coalesced `'reserved'` mailbox wakes (and stale idle `'admitted'` wakes
    /// with newer unread mail) whose target sessions are idle.
    pub fn process_pending_wakes_once(self: &Arc<Self>) -> usize {
        let Some(launcher) = self.wake_launcher.read().clone() else {
            return 0;
        };
        let mut dispatched = 0usize;
        for (target_sid, through_seq, is_admitted, run_id) in self.list_wake_candidates(32) {
            if self.dispatch_wake_candidate(
                &launcher,
                &target_sid,
                through_seq,
                is_admitted,
                run_id.as_deref(),
            ) {
                dispatched += 1;
            }
        }
        dispatched
    }

    /// Async wake processor that serializes admission with `QueueCoordinator::admission_lock`
    /// so mailbox wakes never race user-turn admission or `drain_next_queued_turn`.
    pub async fn process_pending_wakes_once_async(self: &Arc<Self>) -> usize {
        let Some(launcher) = self.wake_launcher.read().clone() else {
            return 0;
        };
        let candidates = self.list_wake_candidates(32);
        let mut dispatched = 0usize;
        for (target_sid, through_seq, is_admitted, run_id) in candidates {
            let queue = self.store.queue_owner.read().upgrade();
            if let Some(q) = queue {
                let Ok(lock) = q.admission_lock(&target_sid) else {
                    continue;
                };
                let _guard = lock.lock().await;
                if self.dispatch_wake_candidate(
                    &launcher,
                    &target_sid,
                    through_seq,
                    is_admitted,
                    run_id.as_deref(),
                ) {
                    dispatched += 1;
                }
            } else if self.dispatch_wake_candidate(
                &launcher,
                &target_sid,
                through_seq,
                is_admitted,
                run_id.as_deref(),
            ) {
                dispatched += 1;
            }
        }
        dispatched
    }

    /// Spawns the event-driven mailbox wake dispatcher reacting instantly to new peer DMs
    /// and to EventBus session summary transitions (when busy sessions become idle).
    pub fn spawn_wake_dispatcher(
        self: Arc<Self>,
        mut shutdown_rx: broadcast::Receiver<()>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut summaries_rx = self.store.subscribe_session_changes();
            let mut sweep = tokio::time::interval(Duration::from_secs(5));
            loop {
                let _ = self.process_pending_wakes_once_async().await;
                tokio::select! {
                    _ = shutdown_rx.recv() => break,
                    _ = self.wake_notify.notified() => {}
                    res = summaries_rx.recv() => {
                        match res {
                            Ok(crate::store::SessionChangeEvent::Summary(sess)) if !sess.running => {}
                            Ok(_) => continue,
                            Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                    _ = sweep.tick() => {}
                }
            }
        })
    }

    /// Durable coalesced `chat_mailbox_wake` claim/admit + failure-status wake leg recording.
    pub fn claim_coalesced_wake(&self, target_sid: &str, run_id: &str) -> Result<Option<Value>, ApiError> {
        self.claim_coalesced_wake_through(target_sid, run_id, 0)
    }

    fn claim_coalesced_wake_through(
        &self,
        target_sid: &str,
        run_id: &str,
        min_through_seq: i64,
    ) -> Result<Option<Value>, ApiError> {
        self.db.write(|conn| {
            let row = conn
                .query_row(
                    "SELECT through_seq, state FROM chat_mailbox_wakes WHERE target_session_id=?1",
                    [target_sid],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)),
                )
                .optional()
                .map_err(db_err)?;
            let Some((through_seq, state)) = row else { return Ok(None); };
            if state.as_deref() == Some("admitted") { return Ok(None); }
            let eff_through = through_seq.max(min_through_seq);
            let now = Utc::now().to_rfc3339();
            let cid = new_id("mailwake", 32);
            let _ = conn.execute(
                "UPDATE chat_mailbox_wakes \
                 SET state='admitted', run_id=?1, through_seq=MAX(through_seq, ?2), \
                     last_attempt_seq=MAX(last_attempt_seq, ?2), claim_id=?3, \
                     failure_status=NULL, updated_at=?4 \
                 WHERE target_session_id=?5",
                params![run_id, eff_through, cid, now, target_sid],
            );
            Ok(Some(json!({
                "target_session_id": target_sid,
                "claim_id": cid,
                "through_seq": eff_through,
                "run_id": run_id,
                "purpose": "chat_mailbox_wake",
            })))
        })
    }

    pub fn record_wake_failure(&self, target_sid: &str, status: &str) {
        self.db.write(|conn| {
            let _ = conn.execute(
                "UPDATE chat_mailbox_wakes SET state='failed', run_id=NULL, failure_status=?1, updated_at=?2 WHERE target_session_id=?3",
                params![status, Utc::now().to_rfc3339(), target_sid],
            );
        });
    }

    fn resolve_sender_title(&self, target_sid: &str, sender_key: &str) -> String {
        if let Some((srv, peer_sid)) = parse_cross_server_sender_key(sender_key) {
            if let Some(cs) = self.cross_server_mail.read().clone() {
                if let Some(r) = cs.find_route_by_peer(target_sid, Some(&srv), &peer_sid) {
                    let title = r.peer_title.trim();
                    if !title.is_empty() {
                        return if r.peer_server_name.trim().is_empty() {
                            title.to_string()
                        } else {
                            format!("{title} ({})", r.peer_server_name.trim())
                        };
                    }
                }
            }
            return peer_sid;
        }
        self.store
            .get_session(sender_key)
            .ok()
            .flatten()
            .map(|s| s.title)
            .unwrap_or_default()
    }

    pub fn list_inbox(&self, session_id: &str, cursor: i64, limit: i64, unread_only: bool) -> Result<Value, ApiError> {
        if self.store.get_session(session_id).map_err(db_err)?.is_none() {
            return Err(ApiError::detail(StatusCode::NOT_FOUND, "chat was not found"));
        }
        let cap = limit.clamp(1, MAX_PAGE_ITEMS);
        let (raw_msgs, raw_senders) = self.db.read(|conn| {
            let active_pairs = self.active_pair_ids_for_session(conn, session_id);
            let sql = if unread_only {
                "SELECT m.mailbox_seq,m.message_id,m.source_session_id,m.pair_id,e.body,e.target_body,e.message_revision,e.created_at,m.stored_at,m.read_at,m.in_reply_to_message_id,e.attachments_json,e.source_user_instruction,e.source_user_delegation_action,e.exchange_id \
                 FROM chat_mailbox_messages m JOIN cross_chat_envelopes e ON e.id=m.message_id \
                 WHERE m.target_session_id=?1 AND m.excluded_at IS NULL AND m.read_at IS NULL AND m.mailbox_seq>?2 \
                 ORDER BY m.mailbox_seq ASC"
            } else {
                "SELECT m.mailbox_seq,m.message_id,m.source_session_id,m.pair_id,e.body,e.target_body,e.message_revision,e.created_at,m.stored_at,m.read_at,m.in_reply_to_message_id,e.attachments_json,e.source_user_instruction,e.source_user_delegation_action,e.exchange_id \
                 FROM chat_mailbox_messages m JOIN cross_chat_envelopes e ON e.id=m.message_id \
                 WHERE m.target_session_id=?1 AND m.excluded_at IS NULL AND m.mailbox_seq>?2 \
                 ORDER BY m.mailbox_seq ASC"
            };
            let mut stmt = conn.prepare(sql).map_err(db_err)?;
            let msgs: Vec<_> = stmt
                .query_map(params![session_id, cursor], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, Option<String>>(10)?,
                        r.get::<_, Option<String>>(11)?,
                        r.get::<_, Option<String>>(12)?,
                        r.get::<_, Option<String>>(13)?,
                        r.get::<_, Option<String>>(14)?,
                    ))
                })
                .map_err(db_err)?
                .filter_map(Result::ok)
                .filter(|row| active_pairs.contains(&row.3))
                .take((cap + 1) as usize)
                .collect();

            let mut sstmt = conn
                .prepare(
                    "SELECT source_session_id, pair_id, read_at, mailbox_seq, stored_at \
                     FROM chat_mailbox_messages WHERE target_session_id=?1 AND excluded_at IS NULL \
                     ORDER BY mailbox_seq ASC",
                )
                .map_err(db_err)?;
            let mut by_sender: BTreeMap<String, (i64, i64, i64, String)> = BTreeMap::new();
            for row in sstmt
                .query_map([session_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                })
                .map_err(db_err)?
                .filter_map(Result::ok)
            {
                if !active_pairs.contains(&row.1) {
                    continue;
                }
                let key = canonical_sender_key(&row.0);
                let entry = by_sender.entry(key).or_insert((0, 0, 0, String::new()));
                entry.0 += 1;
                if row.2.is_none() {
                    entry.1 += 1;
                }
                if row.3 >= entry.2 {
                    entry.2 = row.3;
                    entry.3 = row.4;
                }
            }
            let senders: Vec<(String, i64, i64, i64, String)> = by_sender
                .into_iter()
                .filter(|(_, (_, unread, _, _))| !unread_only || *unread > 0)
                .map(|(k, (cnt, unread, seq, latest_at))| (k, cnt, unread, seq, latest_at))
                .collect();
            Ok::<_, ApiError>((msgs, senders))
        })?;
        let mut title_cache: HashMap<String, String> = HashMap::new();
        let mut resolve_title = |sid: &str| -> String {
            if let Some(t) = title_cache.get(sid) {
                return t.clone();
            }
            let title = self.resolve_sender_title(session_id, sid);
            title_cache.insert(sid.to_string(), title.clone());
            title
        };
        let has_more = raw_msgs.len() as i64 > cap;
        let selected: Vec<_> = raw_msgs.into_iter().take(cap as usize).collect();
        let next_cursor = if has_more { selected.last().map(|m| m.0.to_string()) } else { None };
        let msgs: Vec<Value> = selected
            .into_iter()
            .map(
                |(
                    seq,
                    mid,
                    src_sid,
                    pair_id,
                    body,
                    target_body,
                    msg_rev,
                    created_at,
                    stored_at,
                    read_at,
                    reply_to,
                    att_j,
                    deleg_instr,
                    deleg_act,
                    ex_id,
                )| {
                    let canon_src = canonical_sender_key(&src_sid);
                    let source_title = resolve_title(&canon_src);
                    let state = if read_at.is_some() { "read" } else { "unread" };
                    let effective_body = if msg_rev > 0 {
                        target_body.as_deref().unwrap_or(&body)
                    } else {
                        &body
                    };
                    let body_chars = effective_body.chars().count();
                    let body_sha256 = hex::encode(Sha256::digest(effective_body.as_bytes()));
                    let attachments: Value = att_j
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or_else(|| json!([]));
                    let user_delegation = deleg_instr.map(|instr| {
                        json!({
                            "instruction": instr,
                            "action": deleg_act.unwrap_or_else(|| "route".into()),
                        })
                    });
                    json!({
                        "mailbox_seq": seq,
                        "message_id": mid,
                        "source_session_id": canon_src,
                        "source_title": source_title,
                        "target_session_id": session_id,
                        "conversation_id": pair_id,
                        "conversation_mode": "async_route_v1",
                        "delivery_mode": "mailbox",
                        "state": state,
                        "body": body,
                        "target_body": target_body,
                        "message_edited_by_user": msg_rev > 0,
                        "body_chars": body_chars,
                        "message_revision": msg_rev.max(0),
                        "body_sha256": body_sha256,
                        "created_at": created_at,
                        "received_at": stored_at,
                        "stored_at": stored_at,
                        "read_at": read_at,
                        "reply_to_message_id": reply_to,
                        "in_reply_to_message_id": reply_to,
                        "attachments": attachments,
                        "user_delegation": user_delegation,
                        "exchange_id": ex_id,
                    })
                },
            )
            .collect();
        let senders: Vec<Value> = raw_senders
            .into_iter()
            .map(|(src_sid, msg_count, unread_count, latest_seq, latest_created_at)| {
                let source_title = resolve_title(&src_sid);
                json!({
                    "source_session_id": src_sid,
                    "source_title": source_title,
                    "message_count": msg_count,
                    "unread_count": unread_count.max(0),
                    "latest_seq": latest_seq,
                    "latest_created_at": latest_created_at,
                })
            })
            .collect();
        Ok(json!({
            "session_id": session_id,
            "messages": msgs,
            "has_more": has_more,
            "next_cursor": next_cursor,
            "senders": senders,
        }))
    }

    pub fn list_agent_inbox_senders(
        &self,
        session_id: &str,
        cursor: Option<&str>,
        limit: i64,
        route_id_filter: Option<&str>,
    ) -> Result<Value, ApiError> {
        if self.store.get_session(session_id).map_err(db_err)?.is_none() {
            return Err(ApiError::detail(StatusCode::NOT_FOUND, "chat was not found"));
        }
        let cap = limit.clamp(1, MAX_PAGE_ITEMS) as usize;
        let offset: usize = cursor.and_then(|c| c.trim().parse::<usize>().ok()).unwrap_or(0);
        let pair_filter: Option<String> = route_id_filter
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|rid| {
                self.resolve_route_by_id(session_id, rid)
                    .ok()
                    .flatten()
                    .map(|(_, pair_id, _)| pair_id)
                    .or_else(|| {
                        self.cross_server_mail
                            .read()
                            .clone()
                            .and_then(|cs| cs.find_route_by_id(session_id, rid).map(|r| r.pair_id))
                    })
            });
        let raw_senders = self.db.read(|conn| {
            let active_pairs = self.active_pair_ids_for_session(conn, session_id);
            let mut stmt = conn
                .prepare(
                    "SELECT source_session_id, pair_id, mailbox_seq, stored_at \
                     FROM chat_mailbox_messages \
                     WHERE target_session_id=?1 AND excluded_at IS NULL AND read_at IS NULL \
                     ORDER BY mailbox_seq ASC",
                )
                .map_err(db_err)?;
            let mut by_sender: BTreeMap<String, (i64, i64, String)> = BTreeMap::new();
            for row in stmt
                .query_map([session_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })
                .map_err(db_err)?
                .filter_map(Result::ok)
            {
                if !active_pairs.contains(&row.1) {
                    continue;
                }
                if let Some(ref pf) = pair_filter {
                    if &row.1 != pf {
                        continue;
                    }
                }
                let key = canonical_sender_key(&row.0);
                let entry = by_sender.entry(key).or_insert((0, 0, String::new()));
                entry.0 += 1;
                if row.2 >= entry.1 {
                    entry.1 = row.2;
                    entry.2 = row.3;
                }
            }
            Ok::<_, ApiError>(by_sender)
        })?;
        let all_senders: Vec<Value> = raw_senders
            .into_iter()
            .map(|(src_sid, (unread_count, latest_seq, latest_created_at))| {
                let source_title = self.resolve_sender_title(session_id, &src_sid);
                json!({
                    "source_session_id": src_sid,
                    "source_title": source_title,
                    "unread_count": unread_count,
                    "latest_seq": latest_seq,
                    "latest_created_at": latest_created_at,
                })
            })
            .collect();
        let total_unread: i64 = all_senders
            .iter()
            .filter_map(|s| s.get("unread_count").and_then(Value::as_i64))
            .sum();
        let page: Vec<Value> = all_senders.iter().skip(offset).take(cap).cloned().collect();
        let has_more = offset + page.len() < all_senders.len();
        let next_cursor = if has_more {
            Some((offset + page.len()).to_string())
        } else {
            None
        };
        Ok(json!({
            "session_id": session_id,
            "delivery_mode": "mailbox",
            "wake_policy": "idle_only",
            "automatic_execution": true,
            "total_unread": total_unread,
            "senders": page,
            "has_more": has_more,
            "next_cursor": next_cursor,
        }))
    }

    fn reply_routes_for_sender(&self, target_sid: &str, canonical_source: &str) -> Vec<Value> {
        let mut out = Vec::new();
        if let Some((srv, peer_sid)) = parse_cross_server_sender_key(canonical_source) {
            if let Some(cs) = self.cross_server_mail.read().clone() {
                for r in cs.list_session_routes(target_sid) {
                    if r["target_server_identity"].as_str() == Some(srv.as_str())
                        && r["target_session_id"].as_str() == Some(peer_sid.as_str())
                        && r["available"].as_bool() == Some(true)
                    {
                        out.push(r);
                    }
                }
            }
        } else if let Ok(local_routes) = self.list_routes(target_sid) {
            for r in local_routes {
                if r["target_session_id"].as_str() == Some(canonical_source)
                    && r["available"].as_bool() == Some(true)
                {
                    out.push(r);
                }
            }
        }
        out
    }

    pub fn read_sender_inbox(
        &self,
        target_sid: &str,
        source_sid: &str,
        reader_run_id: &str,
        request_id: &str,
        after_seq: i64,
        limit: i64,
    ) -> Result<Value, ApiError> {
        let cap = limit.clamp(1, MAX_PAGE_ITEMS);
        let now = Utc::now().to_rfc3339();
        let canon_src = canonical_sender_key(source_sid);
        let legacy_src = parse_cross_server_sender_key(&canon_src)
            .map(|(srv, sid)| format!("cross_server:{srv}:{sid}"));
        let sender_matches = |stored: &str| -> bool {
            stored == canon_src || legacy_src.as_deref() == Some(stored)
        };

        struct ReadRow {
            seq: i64,
            mid: String,
            pair: String,
            body: String,
            target_body: Option<String>,
            msg_rev: i64,
            stored_at: String,
            read_at: String,
            reply_to: Option<String>,
            att_j: Option<String>,
            deleg_instr: Option<String>,
            deleg_act: Option<String>,
            ex_id: Option<String>,
            newly_read: bool,
        }

        let (read_id, snapshot_seq, replayed, has_more, unavailable_count, unread_left, rows) =
            self.db.write(|conn| {
                let active_pairs = self.active_pair_ids_for_session(conn, target_sid);
                let existing_read: Option<(String, String, i64, i64)> = conn
                    .query_row(
                        "SELECT id, source_session_id, snapshot_seq, page_limit FROM chat_mailbox_reads \
                         WHERE target_session_id=?1 AND reader_run_id=?2 AND request_id=?3",
                        params![target_sid, reader_run_id, request_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()
                    .map_err(db_err)?;

                let (read_id, snapshot_seq, is_existing) = if let Some((eid, ex_src, ex_snap, ex_lim)) = existing_read {
                    if canonical_sender_key(&ex_src) != canon_src || ex_lim != cap {
                        return Err(ApiError::detail(
                            StatusCode::CONFLICT,
                            "request_id was already used with a different sender or limit",
                        ));
                    }
                    (eid, ex_snap, true)
                } else {
                    let mut snap_stmt = conn
                        .prepare(
                            "SELECT mailbox_seq, source_session_id, pair_id FROM chat_mailbox_messages \
                             WHERE target_session_id=?1 AND excluded_at IS NULL AND read_at IS NULL",
                        )
                        .map_err(db_err)?;
                    let snap_seq = snap_stmt
                        .query_map([target_sid], |r| {
                            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                        })
                        .map_err(db_err)?
                        .filter_map(Result::ok)
                        .filter(|(_, src, pid)| sender_matches(src) && active_pairs.contains(pid))
                        .map(|(seq, _, _)| seq)
                        .max()
                        .unwrap_or(after_seq);
                    let new_rid = new_id("mailread", 32);
                    conn.execute(
                        "INSERT INTO chat_mailbox_reads (id,target_session_id,source_session_id,reader_run_id,request_id,snapshot_seq,page_limit,created_at) \
                         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                        params![new_rid, target_sid, canon_src, reader_run_id, request_id, snap_seq, cap, now],
                    )
                    .map_err(db_err)?;
                    (new_rid, snap_seq, false)
                };

                // Check for a previously recorded page snapshot for exact replay.
                if is_existing {
                    let cached_page: Option<(i64, i64, String)> = conn
                        .query_row(
                            "SELECT end_seq, has_more, message_ids_json FROM chat_mailbox_read_pages \
                             WHERE read_id=?1 AND after_seq=?2",
                            params![&read_id, after_seq],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .optional()
                        .map_err(db_err)?;
                    if let Some((_end_seq, hm, mids_j)) = cached_page {
                        let mids: Vec<String> = serde_json::from_str(&mids_j).unwrap_or_default();
                        let mut replayed_rows = Vec::with_capacity(mids.len());
                        let mut unavailable = 0i64;
                        for mid in mids {
                            let row = conn
                                .query_row(
                                    "SELECT m.mailbox_seq,m.message_id,m.pair_id,e.body,e.target_body,e.message_revision,m.stored_at,m.read_at,m.excluded_at,m.in_reply_to_message_id,e.attachments_json,e.source_user_instruction,e.source_user_delegation_action,e.exchange_id \
                                     FROM chat_mailbox_messages m JOIN cross_chat_envelopes e ON e.id=m.message_id \
                                     WHERE m.message_id=?1 AND m.target_session_id=?2",
                                    params![&mid, target_sid],
                                    |r| {
                                        Ok((
                                            r.get::<_, i64>(0)?,
                                            r.get::<_, String>(1)?,
                                            r.get::<_, String>(2)?,
                                            r.get::<_, String>(3)?,
                                            r.get::<_, Option<String>>(4)?,
                                            r.get::<_, i64>(5)?,
                                            r.get::<_, String>(6)?,
                                            r.get::<_, Option<String>>(7)?,
                                            r.get::<_, Option<String>>(8)?,
                                            r.get::<_, Option<String>>(9)?,
                                            r.get::<_, Option<String>>(10)?,
                                            r.get::<_, Option<String>>(11)?,
                                            r.get::<_, Option<String>>(12)?,
                                            r.get::<_, Option<String>>(13)?,
                                        ))
                                    },
                                )
                                .optional()
                                .unwrap_or(None);
                            match row {
                                Some((seq, mid, pair, body, tb, rev, stored_at, read_at, excluded_at, reply_to, att_j, di, da, ex_id))
                                    if excluded_at.is_none() && active_pairs.contains(&pair) =>
                                {
                                    replayed_rows.push(ReadRow {
                                        seq,
                                        mid,
                                        pair,
                                        body,
                                        target_body: tb,
                                        msg_rev: rev,
                                        stored_at,
                                        read_at: read_at.unwrap_or_else(|| now.clone()),
                                        reply_to,
                                        att_j,
                                        deleg_instr: di,
                                        deleg_act: da,
                                        ex_id,
                                        newly_read: false,
                                    });
                                }
                                _ => unavailable += 1,
                            }
                        }
                        let unread_left: i64 = {
                            let mut ustmt = conn
                                .prepare("SELECT pair_id FROM chat_mailbox_messages WHERE target_session_id=?1 AND excluded_at IS NULL AND read_at IS NULL")
                                .map_err(db_err)?;
                            let count = ustmt
                                .query_map([target_sid], |r| r.get::<_, String>(0))
                                .map_err(db_err)?
                                .filter_map(Result::ok)
                                .filter(|p| active_pairs.contains(p))
                                .count() as i64;
                            count
                        };
                        return Ok::<_, ApiError>((read_id, snapshot_seq, true, hm != 0, unavailable, unread_left, replayed_rows));
                    }
                }

                // Fetch unread messages up to snapshot_seq for this sender and active pair.
                let mut stmt = conn
                    .prepare(
                        "SELECT m.mailbox_seq,m.message_id,m.source_session_id,m.pair_id,e.body,e.target_body,e.message_revision,m.stored_at,m.in_reply_to_message_id,e.attachments_json,e.source_user_instruction,e.source_user_delegation_action,e.exchange_id \
                         FROM chat_mailbox_messages m JOIN cross_chat_envelopes e ON e.id=m.message_id \
                         WHERE m.target_session_id=?1 AND m.excluded_at IS NULL AND m.read_at IS NULL \
                           AND m.mailbox_seq>?2 AND m.mailbox_seq<=?3 \
                         ORDER BY m.mailbox_seq ASC",
                    )
                    .map_err(db_err)?;
                let eligible: Vec<_> = stmt
                    .query_map(params![target_sid, after_seq, snapshot_seq], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, i64>(6)?,
                            r.get::<_, String>(7)?,
                            r.get::<_, Option<String>>(8)?,
                            r.get::<_, Option<String>>(9)?,
                            r.get::<_, Option<String>>(10)?,
                            r.get::<_, Option<String>>(11)?,
                            r.get::<_, Option<String>>(12)?,
                        ))
                    })
                    .map_err(db_err)?
                    .filter_map(Result::ok)
                    .filter(|row| sender_matches(&row.2) && active_pairs.contains(&row.3))
                    .take((cap + 1) as usize)
                    .collect();

                let has_more = eligible.len() as i64 > cap;
                let selected: Vec<_> = eligible.into_iter().take(cap as usize).collect();
                let end_seq = selected.last().map(|r| r.0).unwrap_or(after_seq);
                let mids: Vec<String> = selected.iter().map(|r| r.1.clone()).collect();
                let mids_json = serde_json::to_string(&mids).unwrap_or_else(|_| "[]".into());
                let _ = conn.execute(
                    "INSERT OR REPLACE INTO chat_mailbox_read_pages (read_id,after_seq,end_seq,has_more,message_ids_json) VALUES (?1,?2,?3,?4,?5)",
                    params![&read_id, after_seq, end_seq, i64::from(has_more), mids_json],
                );
                let mut rows = Vec::with_capacity(selected.len());
                for (seq, mid, _src, pair, body, tb, rev, stored_at, reply_to, att_j, di, da, ex_id) in selected {
                    let _ = conn.execute(
                        "UPDATE chat_mailbox_messages SET read_id=COALESCE(read_id,?1), read_at=COALESCE(read_at,?2) WHERE message_id=?3",
                        params![&read_id, &now, &mid],
                    );
                    rows.push(ReadRow {
                        seq,
                        mid,
                        pair,
                        body,
                        target_body: tb,
                        msg_rev: rev,
                        stored_at,
                        read_at: now.clone(),
                        reply_to,
                        att_j,
                        deleg_instr: di,
                        deleg_act: da,
                        ex_id,
                        newly_read: true,
                    });
                }
                let unread_left: i64 = {
                    let mut ustmt = conn
                        .prepare("SELECT pair_id FROM chat_mailbox_messages WHERE target_session_id=?1 AND excluded_at IS NULL AND read_at IS NULL")
                        .map_err(db_err)?;
                    let count = ustmt
                        .query_map([target_sid], |r| r.get::<_, String>(0))
                        .map_err(db_err)?
                        .filter_map(Result::ok)
                        .filter(|p| active_pairs.contains(p))
                        .count() as i64;
                    count
                };
                Ok::<_, ApiError>((read_id, snapshot_seq, false, has_more, 0, unread_left, rows))
            })?;

        // Publish read receipts for newly read messages before setting read_event_published = 1.
        let cs_peer = parse_cross_server_sender_key(&canon_src);
        let mut published_mids = Vec::new();
        for r in &rows {
            if !r.newly_read {
                continue;
            }
            let extra = BTreeMap::from([
                ("cross_chat_envelope_id".into(), json!(r.mid)),
                ("message_id".into(), json!(r.mid)),
                ("conversation_id".into(), json!(r.pair)),
                ("conversation_mode".into(), json!("async_route_v1")),
                ("inbox_state".into(), json!("read")),
                ("read_id".into(), json!(read_id)),
                ("read_at".into(), json!(r.read_at)),
            ]);
            let _ = self.store.append_event(
                target_sid,
                Event {
                    event_type: "chat_conversation_message_read".into(),
                    run_id: (!reader_run_id.is_empty()).then(|| reader_run_id.to_string()),
                    source_session_id: Some(canon_src.clone()),
                    target_session_id: Some(target_sid.to_string()),
                    handoff_id: Some(r.mid.clone()),
                    handoff_status: Some("read".into()),
                    delivery_mode: Some("mailbox".into()),
                    extra: extra.clone(),
                    ..Default::default()
                },
                4096,
            );
            if let Some((ref peer_srv, ref peer_sid)) = cs_peer {
                if let Some(cs) = self.cross_server_mail.read().clone() {
                    cs.mark_inbox_read(&r.mid, &r.read_at);
                    let route_id = cs
                        .find_route_by_peer(target_sid, Some(peer_srv), peer_sid)
                        .map(|rt| rt.route_id)
                        .unwrap_or_default();
                    let ikey = format!("read_{}", r.mid);
                    let _ = cs.enqueue_outbox_with_meta(
                        "read",
                        &r.pair,
                        &route_id,
                        target_sid,
                        "",
                        reader_run_id,
                        peer_srv,
                        peer_sid,
                        &r.read_at,
                        Some(&ikey),
                        None,
                        None,
                        None,
                        None,
                        Some(&r.mid),
                    );
                }
            } else {
                let _ = self.store.append_event(
                    &canon_src,
                    Event {
                        event_type: "chat_conversation_message_read".into(),
                        source_session_id: Some(canon_src.clone()),
                        target_session_id: Some(target_sid.to_string()),
                        handoff_id: Some(r.mid.clone()),
                        handoff_status: Some("read".into()),
                        delivery_mode: Some("mailbox".into()),
                        extra,
                        ..Default::default()
                    },
                    4096,
                );
            }
            published_mids.push(r.mid.clone());
        }
        if !published_mids.is_empty() {
            self.db.write(|conn| {
                for mid in &published_mids {
                    let _ = conn.execute(
                        "UPDATE chat_mailbox_messages SET read_event_published=1 WHERE message_id=?1",
                        [mid],
                    );
                }
            });
        }

        let next_after_seq = rows.last().map(|r| r.seq).unwrap_or(after_seq);
        let msgs: Vec<Value> = rows
            .into_iter()
            .map(|r| {
                let effective_body = if r.msg_rev > 0 {
                    r.target_body.clone().unwrap_or_else(|| r.body.clone())
                } else {
                    r.body.clone()
                };
                let attachments: Value = r
                    .att_j
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_else(|| json!([]));
                let user_delegation = r.deleg_instr.map(|instr| {
                    json!({
                        "instruction": instr,
                        "action": r.deleg_act.unwrap_or_else(|| "route".into()),
                    })
                });
                json!({
                    "mailbox_seq": r.seq,
                    "message_id": r.mid,
                    "source_session_id": canon_src,
                    "target_session_id": target_sid,
                    "conversation_id": r.pair,
                    "body": effective_body,
                    "message_revision": r.msg_rev.max(0),
                    "message_edited_by_user": r.msg_rev > 0,
                    "stored_at": r.stored_at,
                    "read_id": read_id,
                    "read_at": r.read_at,
                    "in_reply_to_message_id": r.reply_to,
                    "reply_to_message_id": r.reply_to,
                    "attachments": attachments,
                    "user_delegation": user_delegation,
                    "exchange_id": r.ex_id,
                })
            })
            .collect();

        let reply_routes = self.reply_routes_for_sender(target_sid, &canon_src);
        let mut resp = json!({
            "read_id": read_id,
            "messages": msgs,
            "has_more": has_more,
            "next_after_seq": next_after_seq,
            "snapshot_seq": snapshot_seq,
            "replayed": replayed,
            "unavailable_count": unavailable_count,
            "mail_pending": unread_left > 0,
            "reply_routes": reply_routes,
            "automatic_reply": false,
        });
        if let Some(hr) = reply_routes.iter().find(|r| r["handover_and_archive"].as_bool() == Some(true)) {
            let rid = hr["route_id"].as_str().unwrap_or("");
            let mode = hr["handover_and_archive_mode"].as_str().unwrap_or("menu");
            let tpl = self.get_handover_template();
            let custom_tpl = tpl["template"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let base_notice = if mode == "new_agent" {
                format!(
                    "Handover and archive (new_agent mode) is explicitly authorized for session {canon_src} (route {rid}). \
                     Once you have verified the handover is complete, archive the previous chat via `chats archive --route {rid}`."
                )
            } else {
                format!(
                    "Handover and archive is explicitly authorized for session {canon_src} (route {rid}). \
                     Archive via `chats archive --route {rid}` once verified."
                )
            };
            let full_notice = match custom_tpl {
                Some(t) => format!("{base_notice}\n\nHandover template:\n{t}"),
                None => base_notice,
            };
            resp["handover_and_archive_notice"] = json!(full_notice);
        }
        Ok(resp)
    }

    fn cleanup_copied_attachments(&self, target_sid: &str, att_json: Option<&str>) {
        let Some(raw) = att_json else { return; };
        let Ok(atts) = serde_json::from_str::<Vec<Value>>(raw) else { return; };
        let files_store = crate::files_api::FilesStore::new(self.store.clone(), self.state_dir.clone());
        for a in atts {
            if let Some(fid) = a.get("file_id").or_else(|| a.get("id")).and_then(Value::as_str) {
                files_store.remove_session_file(target_sid, fid);
            }
        }
    }

    pub fn delete_inbox_message(&self, session_id: &str, message_id: &str) -> Result<Value, ApiError> {
        let now = Utc::now().to_rfc3339();
        let meta: Option<(String, String, Option<String>)> = self.db.write(|conn| {
            let row = conn
                .query_row(
                    "SELECT m.source_session_id, m.pair_id, e.attachments_json \
                     FROM chat_mailbox_messages m JOIN cross_chat_envelopes e ON e.id=m.message_id \
                     WHERE m.target_session_id=?1 AND m.message_id=?2 AND m.excluded_at IS NULL",
                    params![session_id, message_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)),
                )
                .optional()
                .map_err(db_err)?;
            let Some(meta) = row else {
                return Ok::<_, ApiError>(None);
            };
            conn.execute(
                "UPDATE chat_mailbox_messages SET excluded_at=?1, excluded_reason='deleted' \
                 WHERE target_session_id=?2 AND message_id=?3 AND excluded_at IS NULL",
                params![now, session_id, message_id],
            )
            .map_err(db_err)?;
            Ok(Some(meta))
        })?;
        let Some((src_sid, pair_id, att_json)) = meta else {
            return Err(ApiError::detail(StatusCode::NOT_FOUND, "mailbox message was not found"));
        };
        let canon_src = canonical_sender_key(&src_sid);
        self.cleanup_copied_attachments(session_id, att_json.as_deref());
        if parse_cross_server_sender_key(&canon_src).is_some() {
            if let Some(cs) = self.cross_server_mail.read().clone() {
                cs.mark_inbox_excluded(message_id);
            }
        }
        let extra = BTreeMap::from([
            ("cross_chat_envelope_id".into(), json!(message_id)),
            ("message_id".into(), json!(message_id)),
            ("conversation_id".into(), json!(pair_id)),
            ("conversation_mode".into(), json!("async_route_v1")),
            ("inbox_state".into(), json!("deleted")),
        ]);
        let _ = self.store.append_event(
            session_id,
            Event {
                event_type: "chat_conversation_message_deleted".into(),
                source_session_id: Some(canon_src.clone()),
                target_session_id: Some(session_id.to_string()),
                handoff_id: Some(message_id.to_string()),
                handoff_status: Some("deleted".into()),
                delivery_mode: Some("mailbox".into()),
                extra: extra.clone(),
                ..Default::default()
            },
            4096,
        );
        if parse_cross_server_sender_key(&canon_src).is_none() {
            let _ = self.store.append_event(
                &canon_src,
                Event {
                    event_type: "chat_conversation_message_deleted".into(),
                    source_session_id: Some(canon_src.clone()),
                    target_session_id: Some(session_id.to_string()),
                    handoff_id: Some(message_id.to_string()),
                    handoff_status: Some("deleted".into()),
                    delivery_mode: Some("mailbox".into()),
                    extra,
                    ..Default::default()
                },
                4096,
            );
        }
        Ok(json!({ "ok": true, "session_id": session_id, "message_id": message_id, "state": "deleted" }))
    }

    pub fn cancel_handoff_envelope(&self, env_id: &str) -> Result<Value, ApiError> {
        let now = Utc::now().to_rfc3339();
        enum CancelRes {
            NotFound,
            AlreadyReadOrHandled,
            Cancelled {
                source_sid: String,
                target_sid: String,
                pair_id: String,
                att_json: Option<String>,
            },
        }
        let res = self.db.write(|conn| {
            let row = conn
                .query_row(
                    "SELECT e.source_session_id, e.target_session_id, e.authorization_pair_id, e.status, e.attachments_json, m.read_at, m.excluded_at \
                     FROM cross_chat_envelopes e \
                     LEFT JOIN chat_mailbox_messages m ON m.message_id = e.id \
                     WHERE e.id=?1",
                    [env_id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, Option<String>>(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(db_err)?;
            let Some((src_sid, tgt_sid, pair_id, status, att_json, read_at, excluded_at)) = row else {
                return Ok::<_, ApiError>(CancelRes::NotFound);
            };
            if status != "stored" || read_at.is_some() || excluded_at.is_some() {
                return Ok(CancelRes::AlreadyReadOrHandled);
            }
            conn.execute(
                "UPDATE cross_chat_envelopes SET status='cancelled', updated_at=?1 WHERE id=?2 AND status='stored'",
                params![now, env_id],
            )
            .map_err(db_err)?;
            let _ = conn.execute(
                "UPDATE chat_mailbox_messages SET excluded_at=?1, excluded_reason='cancelled' WHERE message_id=?2 AND excluded_at IS NULL",
                params![now, env_id],
            );
            Ok(CancelRes::Cancelled {
                source_sid: src_sid,
                target_sid: tgt_sid,
                pair_id,
                att_json,
            })
        })?;
        match res {
            CancelRes::NotFound => Err(ApiError::detail(StatusCode::NOT_FOUND, "cross-chat handoff was not found")),
            CancelRes::AlreadyReadOrHandled => Err(ApiError::detail(
                StatusCode::CONFLICT,
                "cross-chat handoff was already read or handled",
            )),
            CancelRes::Cancelled {
                source_sid,
                target_sid,
                pair_id,
                att_json,
            } => {
                let canon_src = canonical_sender_key(&source_sid);
                self.cleanup_copied_attachments(&target_sid, att_json.as_deref());
                if parse_cross_server_sender_key(&canon_src).is_some() {
                    if let Some(cs) = self.cross_server_mail.read().clone() {
                        cs.mark_inbox_excluded(env_id);
                    }
                }
                let extra = BTreeMap::from([
                    ("cross_chat_envelope_id".into(), json!(env_id)),
                    ("message_id".into(), json!(env_id)),
                    ("conversation_id".into(), json!(pair_id)),
                    ("conversation_mode".into(), json!("async_route_v1")),
                    ("inbox_state".into(), json!("cancelled")),
                ]);
                let _ = self.store.append_event(
                    &target_sid,
                    Event {
                        event_type: "chat_conversation_message_cancelled".into(),
                        source_session_id: Some(canon_src.clone()),
                        target_session_id: Some(target_sid.clone()),
                        handoff_id: Some(env_id.to_string()),
                        handoff_status: Some("cancelled".into()),
                        delivery_mode: Some("mailbox".into()),
                        extra: extra.clone(),
                        ..Default::default()
                    },
                    4096,
                );
                if parse_cross_server_sender_key(&canon_src).is_none() {
                    let _ = self.store.append_event(
                        &canon_src,
                        Event {
                            event_type: "chat_conversation_message_cancelled".into(),
                            source_session_id: Some(canon_src.clone()),
                            target_session_id: Some(target_sid),
                            handoff_id: Some(env_id.to_string()),
                            handoff_status: Some("cancelled".into()),
                            delivery_mode: Some("mailbox".into()),
                            extra,
                            ..Default::default()
                        },
                        4096,
                    );
                }
                Ok(json!({ "handoff": { "id": env_id, "message_id": env_id, "status": "cancelled" } }))
            }
        }
    }

    pub fn create_exchange(&self, source_sid: &str, target_sid: &str, live: bool) -> Result<Value, ApiError> {
        self.evict_expired_live_waiters();
        let (ex_id, leg_id, now) = (new_id("exchange", 32), new_id("leg", 32), Utc::now().to_rfc3339());
        let lease = live.then(|| new_id("lease", 32));
        self.db.write(|conn| {
            conn.execute(
                "INSERT INTO cross_chat_exchanges (id,source_session_id,target_session_id,status,live_response_requested,live_response_lease,inbound_leg_id,created_at,updated_at) \
                 VALUES (?1,?2,?3,'open',?4,?5,?6,?7,?7)",
                params![ex_id, source_sid, target_sid, i64::from(live), lease, leg_id, now],
            )
        }).map_err(db_err)?;
        if live {
            self.live_waiters
                .lock()
                .insert((ex_id.clone(), leg_id.clone()), (watch::channel(None).0, Instant::now()));
        }
        let extra = BTreeMap::from([
            ("exchange_id".into(), json!(ex_id)),
            ("inbound_leg_id".into(), json!(leg_id)),
            ("live_response_requested".into(), json!(live)),
        ]);
        let _ = self.store.append_event(
            source_sid,
            Event {
                event_type: "cross_chat_exchange_started".into(),
                source_session_id: Some(source_sid.to_string()),
                target_session_id: Some(target_sid.to_string()),
                handoff_status: Some("open".into()),
                extra,
                ..Default::default()
            },
            4096,
        );
        Ok(json!({
            "exchange_id": ex_id,
            "inbound_leg_id": leg_id,
            "lease_id": lease,
            "wait_lease_id": lease,
            "status": "open",
            "source_session_id": source_sid,
            "target_session_id": target_sid,
            "live_response_requested": live,
        }))
    }

    pub fn respond_exchange(&self, exchange_id: &str, body: &str) -> Result<Value, ApiError> {
        self.respond_exchange_checked(exchange_id, body, None, "")
    }

    pub fn respond_exchange_checked(
        &self,
        exchange_id: &str,
        body: &str,
        caller_session_id: Option<&str>,
        caller_run_id: &str,
    ) -> Result<Value, ApiError> {
        validate_handoff_body(body)?;
        let now = Utc::now().to_rfc3339();
        let (source_sid, target_sid, leg_id) = self.db.write(|conn| {
            let row = conn
                .query_row(
                    "SELECT source_session_id, target_session_id, inbound_leg_id, status FROM cross_chat_exchanges WHERE id=?1",
                    [exchange_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)),
                )
                .optional()
                .map_err(db_err)?;
            let Some((src, tgt, leg, status)) = row else {
                return Err(ApiError::detail(StatusCode::NOT_FOUND, "cross-chat exchange was not found"));
            };
            if let Some(caller) = caller_session_id {
                if caller != tgt {
                    return Err(ApiError::detail(
                        StatusCode::FORBIDDEN,
                        "only the exchange target session can respond to this exchange",
                    ));
                }
            }
            if status != "open" {
                return Err(ApiError::detail(
                    StatusCode::CONFLICT,
                    "cross-chat exchange is already closed",
                ));
            }
            conn.execute(
                "UPDATE cross_chat_exchanges SET status='responded', response_body=?1, updated_at=?2 WHERE id=?3",
                params![body, now, exchange_id],
            )
            .map_err(db_err)?;
            Ok((src, tgt, leg))
        })?;
        let resp_val = json!({
            "ok": true,
            "exchange_id": exchange_id,
            "inbound_leg_id": leg_id,
            "status": "responded",
            "pending": false,
            "body": body,
            "responded_at": now,
        });
        let waiter_notified = if let Some((tx, _)) = self.live_waiters.lock().remove(&(exchange_id.to_string(), leg_id.clone())) {
            let had_receivers = tx.receiver_count() > 0;
            let _ = tx.send(Some(resp_val.clone()));
            had_receivers
        } else {
            false
        };
        let extra = BTreeMap::from([
            ("exchange_id".into(), json!(exchange_id)),
            ("inbound_leg_id".into(), json!(leg_id)),
            ("async_fallback".into(), json!(!waiter_notified)),
        ]);
        let _ = self.store.append_event(
            &source_sid,
            Event {
                event_type: "cross_chat_exchange_responded".into(),
                source_session_id: Some(target_sid.clone()),
                target_session_id: Some(source_sid.clone()),
                handoff_status: Some("responded".into()),
                extra,
                ..Default::default()
            },
            4096,
        );
        // Async fallback when no live waiter is attached (timeout, caller disconnect, or server restart).
        if !waiter_notified {
            if let Ok(Some(route)) = self.find_active_route(&target_sid, &source_sid) {
                if let Some(pair_id) = route["pair_id"].as_str() {
                    let _ = self.store_mailbox_envelope_full(
                        &target_sid,
                        &source_sid,
                        pair_id,
                        caller_run_id,
                        "instruction",
                        body,
                        None,
                        Some(&format!("exresp_{exchange_id}")),
                        None,
                        Some(exchange_id),
                        Some(&leg_id),
                        None,
                        None,
                    );
                }
            }
        }
        Ok(resp_val)
    }

    pub fn cancel_exchange_internal(&self, ex_id: &str) -> Result<Value, ApiError> {
        let now = Utc::now().to_rfc3339();
        let row: Option<(String, String, String)> = self.db.write(|conn| {
            let info = conn
                .query_row(
                    "SELECT source_session_id, target_session_id, inbound_leg_id FROM cross_chat_exchanges WHERE id=?1",
                    [ex_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
                )
                .optional()
                .unwrap_or(None);
            let changed = conn
                .execute(
                    "UPDATE cross_chat_exchanges SET status='cancelled', updated_at=?1 WHERE id=?2",
                    params![now, ex_id],
                )
                .unwrap_or(0);
            if changed > 0 { info } else { None }
        });
        let Some((src_sid, tgt_sid, leg)) = row else {
            return Err(ApiError::detail(StatusCode::NOT_FOUND, "cross-chat exchange was not found"));
        };
        if let Some((tx, _)) = self.live_waiters.lock().remove(&(ex_id.to_string(), leg.clone())) {
            let _ = tx.send(Some(json!({
                "ok": true,
                "exchange_id": ex_id,
                "inbound_leg_id": leg,
                "status": "cancelled",
                "pending": false,
            })));
        }
        let extra = BTreeMap::from([
            ("exchange_id".into(), json!(ex_id)),
            ("inbound_leg_id".into(), json!(leg)),
        ]);
        let _ = self.store.append_event(
            &src_sid,
            Event {
                event_type: "cross_chat_exchange_cancelled".into(),
                source_session_id: Some(src_sid.clone()),
                target_session_id: Some(tgt_sid),
                handoff_status: Some("cancelled".into()),
                extra,
                ..Default::default()
            },
            4096,
        );
        Ok(json!({ "exchange": { "id": ex_id, "status": "cancelled" } }))
    }

    pub fn live_waiter_count(&self) -> usize {
        self.evict_expired_live_waiters();
        self.live_waiters.lock().len()
    }

    pub async fn wait_live_response(&self, exchange_id: &str, leg_id: &str, lease_id: &str, timeout_secs: u64) -> Result<Value, ApiError> {
        self.wait_live_response_checked(exchange_id, leg_id, lease_id, timeout_secs, None).await
    }

    pub async fn wait_live_response_checked(
        &self,
        exchange_id: &str,
        leg_id: &str,
        lease_id: &str,
        timeout_secs: u64,
        caller_session_id: Option<&str>,
    ) -> Result<Value, ApiError> {
        self.evict_expired_live_waiters();
        let (source_sid, stored_lease, status, body): (String, Option<String>, String, Option<String>) = self
            .db
            .read(|conn| {
                conn.query_row(
                    "SELECT source_session_id, live_response_lease, status, response_body \
                     FROM cross_chat_exchanges WHERE id=?1 AND inbound_leg_id=?2",
                    params![exchange_id, leg_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
            })
            .map_err(db_err)?
            .ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "live waiter not found"))?;
        if let Some(caller) = caller_session_id {
            if caller != source_sid {
                return Err(ApiError::detail(
                    StatusCode::FORBIDDEN,
                    "only the exchange requester can wait on this exchange",
                ));
            }
        }
        if stored_lease.as_deref() != Some(lease_id) {
            return Err(ApiError::detail(StatusCode::FORBIDDEN, "invalid live response lease"));
        }
        if status != "open" {
            return Ok(json!({
                "ok": true,
                "exchange_id": exchange_id,
                "inbound_leg_id": leg_id,
                "status": status,
                "pending": false,
                "body": body,
            }));
        }
        let mut rx = {
            let mut map = self.live_waiters.lock();
            let entry = map
                .entry((exchange_id.to_string(), leg_id.to_string()))
                .or_insert_with(|| (watch::channel(None).0, Instant::now()));
            entry.1 = Instant::now();
            entry.0.subscribe()
        };
        let wait_dur = Duration::from_secs(timeout_secs.clamp(1, LIVE_HEARTBEAT_SECONDS));
        let out = match tokio::time::timeout(wait_dur, rx.wait_for(|v| v.is_some())).await {
            Ok(Ok(val)) => {
                self.live_waiters.lock().remove(&(exchange_id.to_string(), leg_id.to_string()));
                Ok(val.clone().unwrap_or_else(|| json!({ "ok": true, "status": "responded", "pending": false })))
            }
            _ => Ok(json!({
                "ok": true,
                "exchange_id": exchange_id,
                "inbound_leg_id": leg_id,
                "status": "waiting",
                "pending": true,
                "heartbeat": true,
                "heartbeat_seconds": wait_dur.as_secs(),
            })),
        };
        out
    }

    pub fn get_handover_template(&self) -> Value {
        let row = self.db.read(|conn| {
            conn.query_row("SELECT template, updated_at FROM handover_preferences WHERE key='default'", [], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?))).optional().unwrap_or(None)
        });
        match row {
            Some((t, u)) => json!({ "template": t, "updated_at": u }),
            None => json!({ "template": Value::Null, "updated_at": Value::Null }),
        }
    }

    pub fn put_handover_template(&self, template: Option<String>) -> Result<Value, ApiError> {
        let cleaned = template.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
        if cleaned.as_ref().is_some_and(|t| t.chars().count() > HANDOVER_TEMPLATE_MAX_CHARS) {
            return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "handover template exceeds max length"));
        }
        let updated_at = cleaned.as_ref().map(|_| Utc::now().to_rfc3339());
        self.db.write(|conn| {
            conn.execute("INSERT INTO handover_preferences (key,template,updated_at) VALUES ('default',?1,?2) ON CONFLICT(key) DO UPDATE SET template=excluded.template, updated_at=excluded.updated_at", params![cleaned, updated_at])
        }).map_err(db_err)?;
        Ok(json!({ "template": cleaned, "updated_at": updated_at }))
    }

    pub fn build_digest(&self, session_id: &str, detail: Option<&str>, user_prompt: Option<&str>) -> Result<Value, ApiError> {
        let sess = self.store.get_session(session_id).map_err(db_err)?.ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "session not found"))?;
        let events = load_all_events_asc(&self.store, session_id).unwrap_or_default();
        let lines: Vec<String> = events.iter().rev().take(20).rev().filter_map(|e| e.text.as_deref().or(e.prompt.as_deref()).or(e.message.as_deref()).map(|t| format!("[{}] {}", e.event_type, t))).collect();
        let digest = format!("Digest for {} ({}):\n{}\n{}", sess.title, detail.unwrap_or("standard"), user_prompt.unwrap_or(""), lines.join("\n"));
        Ok(json!({ "ok": true, "session_id": session_id, "detail": detail.unwrap_or("standard"), "digest": digest.trim(), "event_count": events.len() }))
    }
}

pub fn router(store: Arc<ServerStore>) -> Router {
    let mb = CrossChatMailbox::from_store(store).expect("open cross_chat.sqlite3");
    router_with_mailbox(mb)
}

pub fn router_with_mailbox(mb: Arc<CrossChatMailbox>) -> Router {
    Router::new()
        .route("/api/sessions/:id/inbox", get(get_inbox_h))
        .route("/api/sessions/:id/inbox/:message_id", delete(delete_inbox_msg_h))
        .route("/api/agent/cross-chat/inbox", get(agent_get_inbox_h))
        .route("/api/agent/cross-chat/inbox/read", post(agent_read_inbox_h))
        .route("/api/sessions/:id/agent-handoff-routes", get(list_routes_h).post(create_route_h))
        .route("/api/sessions/:id/agent-handoff-routes/:route_id", patch(patch_route_h).delete(delete_route_h))
        .route("/api/agent/cross-chat/routes", get(agent_list_routes_h))
        .route("/api/agent/cross-chat/routes/:route_id/handoffs", post(agent_route_handoff_h))
        .route("/api/cross-chat/handoffs", post(post_handoff_h))
        .route("/api/agent/cross-chat/handoffs", post(post_handoff_h))
        .route("/api/cross-chat/handoffs/:envelope_id", get(get_handoff_h))
        .route("/api/cross-chat/handoffs/:envelope_id/cancel", post(cancel_handoff_h))
        .route("/api/cross-chat/exchanges/:exchange_id/responses", post(post_exchange_resp_h))
        .route("/api/agent/cross-chat/exchanges/:exchange_id/responses", post(post_exchange_resp_h))
        .route("/api/agent/cross-chat/exchanges/:exchange_id/legs/:inbound_leg_id/live-response", get(live_response_h))
        .route("/api/cross-chat/exchanges/:exchange_id", get(get_exchange_h))
        .route("/api/cross-chat/exchanges/:exchange_id/cancel", post(cancel_exchange_h))
        .route("/api/agent/cross-chat/title", post(agent_title_h))
        .route("/api/agent/cross-chat/chat-action", post(agent_chat_action_h))
        .route("/api/agent/cross-chat/new-chat", post(agent_new_chat_h))
        .route("/api/preferences/handover-template", get(get_handover_tpl_h).put(put_handover_tpl_h))
        .route("/api/sessions/:id/digest", post(create_digest_h))
        .route("/api/sessions/:id/digest/send", post(send_digest_h))
        .with_state(mb)
}

#[derive(Deserialize, Default)]
struct InboxQuery { cursor: Option<i64>, limit: Option<i64> }
#[derive(Deserialize, Default)]
struct AgentInboxQuery { cursor: Option<String>, limit: Option<i64>, route_id: Option<String> }
#[derive(Deserialize, Default)]
struct AgentRoutesQuery { cursor: Option<String>, route_id: Option<String> }
#[derive(Deserialize)]
struct ReadInboxBody { source_session_id: String, request_id: String, #[serde(default)] after_seq: i64, #[serde(default = "default_limit")] limit: i64 }
fn default_limit() -> i64 { MAX_PAGE_ITEMS }
#[derive(Deserialize)]
struct CreateRouteBody { target_session_id: String, alias: String, #[serde(default)] actions: Vec<String>, #[serde(default)] handover_and_archive: bool }
#[derive(Deserialize)]
#[serde(untagged)]
enum ExpectedRev {
    Num(u64),
    Str(String),
}
impl ExpectedRev {
    fn parse(&self) -> Result<u64, ApiError> {
        match self {
            ExpectedRev::Num(n) => Ok(*n),
            ExpectedRev::Str(s) => s.trim().parse::<u64>().map_err(|_| ApiError::detail(StatusCode::BAD_REQUEST, "invalid expected_revision")),
        }
    }
}
#[derive(Deserialize)]
struct PatchRouteBody { expected_revision: ExpectedRev, alias: Option<String>, actions: Option<Vec<String>>, handover_and_archive: Option<bool> }
#[derive(Deserialize, Default)]
struct DeleteRouteQuery { #[serde(default)] expected_revision: Option<String> }
#[derive(Deserialize)]
struct HandoffBody {
    body: String,
    #[serde(default)]
    target_session_id: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    reply_to_message_id: Option<String>,
    #[serde(default)]
    wait_for_response: bool,
    #[serde(default)]
    idempotency_key: Option<String>,
    #[serde(default)]
    attachments: Vec<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    response_timeout_seconds: Option<u64>,
}
#[derive(Deserialize)]
struct ExchangeRespBody { body: String }
#[derive(Deserialize)]
struct LiveWaitQuery { lease_id: String, #[serde(default = "default_hb")] timeout_seconds: u64 }
fn default_hb() -> u64 { LIVE_HEARTBEAT_SECONDS }
#[derive(Deserialize)]
struct AgentTitleBody { title: String, route_id: Option<String> }
#[derive(Deserialize)]
struct AgentChatActionBody { action: String, route_id: Option<String>, folder: Option<String> }
#[derive(Deserialize)]
struct AgentNewChatBody {
    title: String,
    backend: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    cwd: Option<String>,
    folder: Option<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
}
#[derive(Deserialize)]
struct HandoverTemplateBody { template: Option<String> }
#[derive(Deserialize, Default)]
struct DigestBody { detail: Option<String>, user_prompt: Option<String>, target_session_id: Option<String> }

async fn parse_json<T: for<'de> Deserialize<'de>>(req: Request) -> Result<(Option<std::net::SocketAddr>, HeaderMap, T), Response> {
    let (peer, headers) = (peer_addr_from_request(&req), req.headers().clone());
    let bytes = axum::body::to_bytes(req.into_body(), 2 * 1024 * 1024).await.map_err(|_| ApiError::detail(StatusCode::BAD_REQUEST, "invalid body").into_response())?;
    let val = serde_json::from_slice(&bytes).map_err(|e| ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, format!("invalid json: {e}")).into_response())?;
    Ok((peer, headers, val))
}

async fn get_inbox_h(State(mb): State<Arc<CrossChatMailbox>>, Path(id): Path<String>, Query(q): Query<InboxQuery>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&mb.store, &h) { return r; }
    res_json(mb.list_inbox(&id, q.cursor.unwrap_or(0), q.limit.unwrap_or(MAX_PAGE_ITEMS), false))
}

async fn delete_inbox_msg_h(State(mb): State<Arc<CrossChatMailbox>>, Path((id, mid)): Path<(String, String)>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&mb.store, &h) { return r; }
    res_json(mb.delete_inbox_message(&id, &mid))
}

async fn agent_get_inbox_h(State(mb): State<Arc<CrossChatMailbox>>, Query(q): Query<AgentInboxQuery>, req: Request) -> Response {
    let cap = match mb.registry.authorize(peer_addr_from_request(&req), req.headers(), AgentScope::Chats, None) { Ok(c) => c, Err(e) => return e.into_response() };
    res_json(mb.list_agent_inbox_senders(
        &cap.session_id,
        q.cursor.as_deref(),
        q.limit.unwrap_or(MAX_PAGE_ITEMS),
        q.route_id.as_deref(),
    ))
}

async fn agent_read_inbox_h(State(mb): State<Arc<CrossChatMailbox>>, req: Request) -> Response {
    let (peer, headers, body) = match parse_json::<ReadInboxBody>(req).await { Ok(x) => x, Err(r) => return r };
    let cap = match mb.registry.authorize(peer, &headers, AgentScope::Chats, None) { Ok(c) => c, Err(e) => return e.into_response() };
    res_json(mb.read_sender_inbox(&cap.session_id, &body.source_session_id, &cap.run_id, &body.request_id, body.after_seq, body.limit))
}

#[derive(Deserialize, Default)]
struct ListRoutesQuery {
    #[serde(default)]
    unlimited_routes: Option<bool>,
}

async fn list_routes_h(
    State(mb): State<Arc<CrossChatMailbox>>,
    Path(id): Path<String>,
    Query(q): Query<ListRoutesQuery>,
    h: HeaderMap,
) -> Response {
    if let Err(r) = check_auth(&mb.store, &h) { return r; }
    let max_routes = if q.unlimited_routes == Some(true) {
        Value::Null
    } else {
        json!(16)
    };
    res_json(mb.list_routes(&id).map(|routes| json!({ "routes": routes, "max_routes": max_routes })))
}

async fn create_route_h(State(mb): State<Arc<CrossChatMailbox>>, Path(id): Path<String>, h: HeaderMap, Json(b): Json<CreateRouteBody>) -> Response {
    if let Err(r) = check_auth(&mb.store, &h) { return r; }
    res_json(mb.create_route(&id, &b.target_session_id, &b.alias, b.actions, b.handover_and_archive).map(|route| json!({ "route": route })))
}

async fn patch_route_h(State(mb): State<Arc<CrossChatMailbox>>, Path((id, rid)): Path<(String, String)>, h: HeaderMap, Json(b): Json<PatchRouteBody>) -> Response {
    if let Err(r) = check_auth(&mb.store, &h) { return r; }
    let exp = match b.expected_revision.parse() { Ok(v) => v, Err(e) => return e.into_response() };
    res_json(mb.patch_route(&id, &rid, exp, b.alias, b.actions, b.handover_and_archive).map(|route| json!({ "route": route })))
}

async fn delete_route_h(State(mb): State<Arc<CrossChatMailbox>>, Path((id, rid)): Path<(String, String)>, Query(q): Query<DeleteRouteQuery>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&mb.store, &h) { return r; }
    let exp = match q.expected_revision.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => match s.parse::<u64>() {
            Ok(v) => v,
            Err(_) => return ApiError::detail(StatusCode::BAD_REQUEST, "invalid expected_revision").into_response(),
        },
        None => return ApiError::detail(StatusCode::BAD_REQUEST, "expected_revision is required").into_response(),
    };
    res_json(mb.revoke_route_with_revision(&id, &rid, Some(exp)))
}

async fn agent_list_routes_h(
    State(mb): State<Arc<CrossChatMailbox>>,
    Query(q): Query<AgentRoutesQuery>,
    req: Request,
) -> Response {
    let cap = match mb.registry.authorize(peer_addr_from_request(&req), req.headers(), AgentScope::Chats, None) {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    let local_routes = match mb.list_routes(&cap.session_id) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let mut projected: Vec<Value> = Vec::new();
    for r in local_routes {
        if r["available"].as_bool() != Some(true) {
            continue;
        }
        let rid = r["route_id"].as_str().unwrap_or("");
        let target_sid = r["target_session_id"].as_str().unwrap_or("");
        let mentioned = cap.mentioned_targets.contains(rid) || cap.mentioned_targets.contains(target_sid);
        projected.push(json!({
            "route_id": rid,
            "alias": r["alias"],
            "title": r["title"],
            "backend": r["target"]["backend"],
            "allowed_actions": r["actions"],
            "available": true,
            "reason": Value::Null,
            "mode": "async_route_v1",
            "handover_and_archive": r["handover_and_archive"],
            "handover_and_archive_mode": r["handover_and_archive_mode"],
            "mentioned": mentioned,
        }));
    }
    if let Some(cs) = mb.cross_server_mail.read().clone() {
        for mut r in cs.list_session_routes(&cap.session_id) {
            if r["available"].as_bool() != Some(true) {
                continue;
            }
            let rid = r["route_id"].as_str().unwrap_or("").to_string();
            let srv = r["target_server_identity"].as_str().unwrap_or("").to_string();
            let peer_sid = r["target_session_id"].as_str().unwrap_or("").to_string();
            let mentioned = cap.mentioned_targets.contains(&rid)
                || (!srv.is_empty() && cap.mentioned_targets.contains(&format!("{srv}/{peer_sid}")));
            if let Some(obj) = r.as_object_mut() {
                obj.remove("pair_id");
                obj.insert("mentioned".into(), json!(mentioned));
            }
            projected.push(r);
        }
    }
    if let Some(rid_filter) = q.route_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        projected.retain(|r| r["route_id"].as_str() == Some(rid_filter));
    }
    let offset: usize = q.cursor.as_deref().and_then(|c| c.trim().parse::<usize>().ok()).unwrap_or(0);
    let cap_n = MAX_PAGE_ITEMS as usize;
    let page: Vec<Value> = projected.iter().skip(offset).take(cap_n).cloned().collect();
    let next_cursor = if offset + page.len() < projected.len() {
        Some((offset + page.len()).to_string())
    } else {
        None
    };
    (StatusCode::OK, Json(json!({ "routes": page, "next_cursor": next_cursor }))).into_response()
}

fn deliver_local_route_handoff(
    mb: &CrossChatMailbox,
    source_sid: &str,
    run_id: &str,
    route_id: &str,
    target_sid: &str,
    pair_id: &str,
    allowed_actions: &[String],
    body: &HandoffBody,
) -> Result<Value, ApiError> {
    validate_handoff_body(&body.body)?;
    let Some(tgt_sess) = mb.store.get_session(target_sid).map_err(db_err)? else {
        return Err(ApiError::detail(StatusCode::NOT_FOUND, "target session not found"));
    };
    if let Err((_, status, msg)) = check_session_handoff_eligible(&tgt_sess) {
        return Err(ApiError::detail(status, msg));
    }
    let requested_action = body.action.as_deref().unwrap_or("instruction").trim();
    let required_perm = match requested_action {
        "request_reply" => "request_reply",
        _ => "instruction",
    };
    if !allowed_actions.iter().any(|a| a == required_perm) {
        return Err(ApiError::detail(
            StatusCode::FORBIDDEN,
            format!("route does not authorize action {requested_action}"),
        ));
    }
    if let Some(ref reply_mid) = body.reply_to_message_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let valid_reply = mb.db.read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM chat_mailbox_messages WHERE message_id=?1 AND pair_id=?2 AND excluded_at IS NULL",
                params![reply_mid, pair_id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
                > 0
        });
        if !valid_reply {
            return Err(ApiError::detail(
                StatusCode::CONFLICT,
                "reply_to_message_id does not reference an available message in this pair",
            ));
        }
    }
    let validated_atts = validate_attachment_paths(&body.attachments, &mb.state_dir)?;
    // Check idempotency BEFORE copying attachments so retries never leak files.
    if let Some(ikey) = body.idempotency_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let existing = mb.db.read(|conn| {
            conn.query_row(
                "SELECT e.id, COALESCE(m.mailbox_seq, 0), e.status, e.created_at, e.exchange_id, e.inbound_leg_id \
                 FROM cross_chat_envelopes e \
                 LEFT JOIN chat_mailbox_messages m ON m.message_id = e.id \
                 WHERE e.source_session_id=?1 AND e.source_run_id=?2 AND e.idempotency_key=?3 LIMIT 1",
                params![source_sid, run_id, ikey],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))
                },
            )
            .optional()
            .unwrap_or(None)
        });
        if let Some((eid, seq, status, created_at, ex_id, leg_id)) = existing {
            let env = json!({
                "message_id": eid,
                "mailbox_seq": seq,
                "source_session_id": source_sid,
                "target_session_id": target_sid,
                "pair_id": pair_id,
                "status": status,
                "delivery_mode": "mailbox",
                "stored_at": created_at,
                "duplicate": true,
            });
            return Ok(json!({
                "ok": true,
                "accepted": true,
                "duplicate": true,
                "route_id": route_id,
                "action": requested_action,
                "message_id": eid,
                "handoff": env,
                "exchange_id": ex_id,
                "inbound_leg_id": leg_id,
            }));
        }
    }
    // Copy same-server attachments into target session's private files store; clean up on error.
    let mut stored_atts: Vec<Value> = Vec::with_capacity(validated_atts.len());
    let files_store = crate::files_api::FilesStore::new(mb.store.clone(), mb.state_dir.clone());
    for (src_path, _) in &validated_atts {
        match files_store.store_mailbox_attachment(
            target_sid,
            src_path,
            None,
            None,
            MAX_MAILBOX_ATTACHMENT_TOTAL_BYTES,
        ) {
            Ok(meta) => {
                stored_atts.push(json!({
                    "file_id": meta.id,
                    "filename": meta.name,
                    "content_type": meta.mime_type,
                    "size": meta.size,
                    "sha256": meta.sha256,
                    "path": meta.path,
                }));
            }
            Err((st, msg)) => {
                for a in &stored_atts {
                    if let Some(fid) = a.get("file_id").and_then(Value::as_str) {
                        files_store.remove_session_file(target_sid, fid);
                    }
                }
                return Err(ApiError::detail(st, msg));
            }
        }
    }
    let exchange = if body.wait_for_response {
        Some(mb.create_exchange(source_sid, target_sid, true)?)
    } else {
        None
    };
    let ex_id = exchange.as_ref().and_then(|x| x["exchange_id"].as_str());
    let leg_id = exchange.as_ref().and_then(|x| x["inbound_leg_id"].as_str());
    let lease_id = exchange.as_ref().and_then(|x| x["lease_id"].as_str());
    let kind = if requested_action == "question" || requested_action == "request_reply" {
        "question"
    } else {
        "instruction"
    };
    let env_res = mb.store_mailbox_envelope_full(
        source_sid,
        target_sid,
        pair_id,
        run_id,
        kind,
        &body.body,
        body.reply_to_message_id.as_deref(),
        body.idempotency_key.as_deref(),
        (!stored_atts.is_empty()).then_some(stored_atts.as_slice()),
        ex_id,
        leg_id,
        None,
        None,
    );
    let env = match env_res {
        Ok(e) => e,
        Err(e) => {
            for a in &stored_atts {
                if let Some(fid) = a.get("file_id").and_then(Value::as_str) {
                    files_store.remove_session_file(target_sid, fid);
                }
            }
            return Err(e);
        }
    };
    Ok(json!({
        "ok": true,
        "accepted": true,
        "duplicate": env["duplicate"].as_bool().unwrap_or(false),
        "route_id": route_id,
        "action": requested_action,
        "message_id": env["message_id"],
        "attachments": stored_atts.len(),
        "handoff": env,
        "exchange": exchange,
        "exchange_id": ex_id,
        "inbound_leg_id": leg_id,
        "wait_lease_id": lease_id,
    }))
}

async fn agent_route_handoff_h(State(mb): State<Arc<CrossChatMailbox>>, Path(route_id): Path<String>, req: Request) -> Response {
    let (peer, headers, body) = match parse_json::<HandoffBody>(req).await { Ok(x) => x, Err(r) => return r };
    let cap = match mb.registry.authorize(peer, &headers, AgentScope::Chats, None) { Ok(c) => c, Err(e) => return e.into_response() };
    let local_route: Option<(String, String, Vec<String>)> = mb.db.read(|conn| {
        conn.query_row(
            "SELECT target_session_id, pair_id, actions_json FROM agent_handoff_routes \
             WHERE route_id=?1 AND source_session_id=?2 AND revoked_at IS NULL",
            params![&route_id, &cap.session_id],
            |r| {
                let acts_j: String = r.get(2)?;
                let acts: Vec<String> = serde_json::from_str(&acts_j).unwrap_or_else(|_| vec!["instruction".into()]);
                Ok((r.get(0)?, r.get(1)?, acts))
            },
        )
        .optional()
        .unwrap_or(None)
    });
    if let Some((target, pair, allowed_actions)) = local_route {
        return res_json(deliver_local_route_handoff(
            &mb,
            &cap.session_id,
            &cap.run_id,
            &route_id,
            &target,
            &pair,
            &allowed_actions,
            &body,
        ));
    }
    if let Some(cs) = mb.cross_server_mail.read().clone() {
        if let Some(r) = cs.find_route_by_id(&cap.session_id, &route_id) {
            if let Err(e) = validate_handoff_body(&body.body) {
                return e.into_response();
            }
            if r.peer_archived {
                return ApiError::detail(StatusCode::CONFLICT, "The target cross-server chat is archived.").into_response();
            }
            if body.wait_for_response && body.mode.as_deref() != Some("async_route_v1") {
                return ApiError::detail(
                    StatusCode::CONFLICT,
                    "Live synchronous exchanges are not supported on cross-server routes; send async mail instead.",
                )
                .into_response();
            }
            if let Some(reply_mid) = body.reply_to_message_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if !cs.has_available_inbox_message(&r.pair_id, &cap.session_id, reply_mid) {
                    return ApiError::detail(
                        StatusCode::CONFLICT,
                        "reply_to_message_id does not match an available inbound message for this cross-server pair",
                    )
                    .into_response();
                }
            }
            let validated_atts = match validate_attachment_paths(&body.attachments, &mb.state_dir) {
                Ok(v) => v,
                Err(e) => return e.into_response(),
            };
            // Check idempotency BEFORE staging attachment files to avoid leaking orphan dirs.
            if let Some(ikey) = body.idempotency_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if let Some(existing) = cs.find_outbox_by_idempotency(&cap.run_id, ikey) {
                    let msg_id = existing["message_id"].as_str().unwrap_or("");
                    return (
                        StatusCode::OK,
                        Json(json!({
                            "ok": true,
                            "accepted": true,
                            "duplicate": true,
                            "route_id": route_id,
                            "message_id": msg_id,
                            "handoff": existing,
                        })),
                    )
                        .into_response();
                }
            }
            let pre_msg_id = format!("handoff_{}", Uuid::new_v4().simple());
            let mut att_metas: Vec<Value> = Vec::with_capacity(validated_atts.len());
            for (idx, (src_path, _)) in validated_atts.iter().enumerate() {
                match cs.stage_outbox_attachment_from_path(
                    &pre_msg_id,
                    idx,
                    src_path,
                    MAX_MAILBOX_ATTACHMENT_TOTAL_BYTES,
                ) {
                    Ok((size, sha256)) => {
                        let filename = src_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("attachment.bin");
                        att_metas.push(json!({
                            "filename": filename,
                            "content_type": "application/octet-stream",
                            "size": size,
                            "sha256": sha256,
                        }));
                    }
                    Err(e) => {
                        cs.cleanup_outbox_attachments(&pre_msg_id);
                        return e.into_response();
                    }
                }
            }
            let src_title = mb
                .store
                .get_session(&cap.session_id)
                .ok()
                .flatten()
                .map(|s| s.title)
                .unwrap_or_default();
            let env = match cs.enqueue_outbox_with_meta(
                "mail",
                &r.pair_id,
                &r.route_id,
                &cap.session_id,
                &src_title,
                &cap.run_id,
                &r.peer_server_identity,
                &r.peer_session_id,
                &body.body,
                body.idempotency_key.as_deref(),
                body.reply_to_message_id.as_deref(),
                (!att_metas.is_empty()).then_some(att_metas.clone()),
                None,
                None,
                Some(&pre_msg_id),
            ) {
                Ok(e) => e,
                Err(e) => {
                    cs.cleanup_outbox_attachments(&pre_msg_id);
                    return e.into_response();
                }
            };
            let msg_id = env["message_id"].as_str().unwrap_or(&pre_msg_id);
            mb.record_cross_server_sent_event_with_meta(
                &cap.session_id,
                &cap.run_id,
                msg_id,
                &r.pair_id,
                &r.peer_server_identity,
                &r.peer_server_name,
                &r.peer_session_id,
                &r.peer_title,
                &body.body,
                body.reply_to_message_id.as_deref(),
                (!att_metas.is_empty()).then_some(att_metas.as_slice()),
            );
            return (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "accepted": true,
                    "duplicate": false,
                    "route_id": route_id,
                    "message_id": msg_id,
                    "attachments": att_metas.len(),
                    "handoff": env,
                })),
            )
                .into_response();
        }
    }
    ApiError::detail(StatusCode::FORBIDDEN, "agent handoff route is not authorized").into_response()
}

async fn post_handoff_h(State(mb): State<Arc<CrossChatMailbox>>, req: Request) -> Response {
    let (peer, headers, body) = match parse_json::<HandoffBody>(req).await { Ok(x) => x, Err(r) => return r };
    let cap = match mb.registry.authorize(peer, &headers, AgentScope::Chats, None) { Ok(c) => c, Err(e) => return e.into_response() };
    let target = body.target_session_id.as_deref().unwrap_or("").trim();
    if target.is_empty() {
        return ApiError::detail(StatusCode::BAD_REQUEST, "target_session_id is required").into_response();
    }
    if target == cap.session_id {
        return ApiError::detail(StatusCode::BAD_REQUEST, "a chat cannot send mail to itself").into_response();
    }
    // load-bearing: default-deny enforcement — NEVER fabricate an unauthorized pair_id for local chats.
    let active_route: Option<(String, String, Vec<String>)> = mb.db.read(|conn| {
        conn.query_row(
            "SELECT route_id, pair_id, actions_json FROM agent_handoff_routes \
             WHERE source_session_id=?1 AND target_session_id=?2 AND revoked_at IS NULL LIMIT 1",
            params![&cap.session_id, target],
            |r| {
                let acts_j: String = r.get(2)?;
                let acts: Vec<String> = serde_json::from_str(&acts_j).unwrap_or_else(|_| vec!["instruction".into()]);
                Ok((r.get(0)?, r.get(1)?, acts))
            },
        )
        .optional()
        .unwrap_or(None)
    });
    let Some((route_id, pair_id, allowed_actions)) = active_route else {
        return ApiError::detail(
            StatusCode::FORBIDDEN,
            "default-deny: an explicit cross-chat route grant is required to message this chat",
        )
        .into_response();
    };
    res_json(deliver_local_route_handoff(
        &mb,
        &cap.session_id,
        &cap.run_id,
        &route_id,
        target,
        &pair_id,
        &allowed_actions,
        &body,
    ))
}

async fn get_handoff_h(State(mb): State<Arc<CrossChatMailbox>>, Path(env_id): Path<String>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&mb.store, &h) { return r; }
    let row = mb.db.read(|conn| {
        conn.query_row(
            "SELECT e.id,e.source_session_id,e.target_session_id,e.authorization_pair_id,e.kind,e.delivery_mode,e.status,e.body,e.target_body,e.message_revision,e.reply_to_message_id,e.attachments_json,e.created_at,e.updated_at,m.read_at,m.excluded_reason \
             FROM cross_chat_envelopes e \
             LEFT JOIN chat_mailbox_messages m ON m.message_id = e.id \
             WHERE e.id=?1",
            [&env_id],
            |r| {
                let id: String = r.get(0)?;
                let src_sid: String = r.get(1)?;
                let tgt_sid: String = r.get(2)?;
                let pair_id: String = r.get(3)?;
                let kind: String = r.get(4)?;
                let delivery_mode: String = r.get(5)?;
                let status: String = r.get(6)?;
                let body: String = r.get(7)?;
                let target_body: Option<String> = r.get(8)?;
                let msg_rev: i64 = r.get(9)?;
                let reply_to: Option<String> = r.get(10)?;
                let att_j: Option<String> = r.get(11)?;
                let created_at: String = r.get(12)?;
                let updated_at: String = r.get(13)?;
                let read_at: Option<String> = r.get(14)?;
                let excl_reason: Option<String> = r.get(15)?;
                let inbox_state = if let Some(ref er) = excl_reason {
                    er.as_str()
                } else if read_at.is_some() {
                    "read"
                } else if status == "cancelled" {
                    "cancelled"
                } else {
                    "unread"
                };
                let attachments: Value = att_j
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_else(|| json!([]));
                Ok(json!({
                    "id": id,
                    "message_id": id,
                    "source_session_id": canonical_sender_key(&src_sid),
                    "target_session_id": tgt_sid,
                    "conversation_id": pair_id,
                    "conversation_mode": "async_route_v1",
                    "kind": kind,
                    "delivery_mode": delivery_mode,
                    "status": status,
                    "inbox_state": inbox_state,
                    "body": body,
                    "target_body": target_body,
                    "message_revision": msg_rev.max(0),
                    "message_edited_by_user": msg_rev > 0,
                    "reply_to_message_id": reply_to,
                    "attachments": attachments,
                    "created_at": created_at,
                    "updated_at": updated_at,
                }))
            },
        )
        .optional()
        .unwrap_or(None)
    });
    if let Some(handoff) = row {
        return (StatusCode::OK, Json(json!({ "handoff": handoff }))).into_response();
    }
    if let Some(cs) = mb.cross_server_mail.read().clone() {
        if let Some(handoff) = cs.get_outbox_handoff(&env_id) {
            return (StatusCode::OK, Json(json!({ "handoff": handoff }))).into_response();
        }
    }
    ApiError::detail(StatusCode::NOT_FOUND, "cross-chat handoff was not found").into_response()
}

async fn cancel_handoff_h(State(mb): State<Arc<CrossChatMailbox>>, Path(env_id): Path<String>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&mb.store, &h) { return r; }
    res_json(mb.cancel_handoff_envelope(&env_id))
}

async fn post_exchange_resp_h(State(mb): State<Arc<CrossChatMailbox>>, Path(ex_id): Path<String>, req: Request) -> Response {
    let (peer, headers, body) = match parse_json::<ExchangeRespBody>(req).await { Ok(x) => x, Err(r) => return r };
    let cap = match mb.registry.authorize(peer, &headers, AgentScope::Chats, None) { Ok(c) => c, Err(e) => return e.into_response() };
    res_json(
        mb.respond_exchange_checked(&ex_id, &body.body, Some(&cap.session_id), &cap.run_id)
            .map(|r| json!({ "ok": true, "response": r })),
    )
}

async fn live_response_h(State(mb): State<Arc<CrossChatMailbox>>, Path((ex_id, leg_id)): Path<(String, String)>, Query(q): Query<LiveWaitQuery>, req: Request) -> Response {
    let cap = match mb.registry.authorize(peer_addr_from_request(&req), req.headers(), AgentScope::Chats, None) { Ok(c) => c, Err(e) => return e.into_response() };
    res_json(
        mb.wait_live_response_checked(&ex_id, &leg_id, &q.lease_id, q.timeout_seconds, Some(&cap.session_id))
            .await,
    )
}

async fn get_exchange_h(State(mb): State<Arc<CrossChatMailbox>>, Path(ex_id): Path<String>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&mb.store, &h) { return r; }
    let row = mb.db.read(|conn| {
        conn.query_row(
            "SELECT id,source_session_id,target_session_id,status,live_response_requested,inbound_leg_id,response_body,created_at,updated_at FROM cross_chat_exchanges WHERE id=?1",
            [&ex_id],
            |r| {
                let id: String = r.get(0)?;
                let leg_id: String = r.get(5)?;
                let status: String = r.get(3)?;
                let resp_body: Option<String> = r.get(6)?;
                Ok(json!({
                    "id": id,
                    "exchange_id": id,
                    "source_session_id": r.get::<_, String>(1)?,
                    "target_session_id": r.get::<_, String>(2)?,
                    "status": status,
                    "live_response_requested": r.get::<_, i64>(4)? != 0,
                    "inbound_leg_id": leg_id,
                    "response_body": resp_body,
                    "legs": [{ "leg_id": leg_id, "status": status, "response_body": resp_body }],
                    "created_at": r.get::<_, String>(7)?,
                    "updated_at": r.get::<_, String>(8)?,
                }))
            },
        )
        .optional()
        .unwrap_or(None)
    });
    match row {
        Some(exchange) => (StatusCode::OK, Json(json!({ "exchange": exchange }))).into_response(),
        None => ApiError::detail(StatusCode::NOT_FOUND, "cross-chat exchange was not found").into_response(),
    }
}

async fn cancel_exchange_h(State(mb): State<Arc<CrossChatMailbox>>, Path(ex_id): Path<String>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&mb.store, &h) { return r; }
    res_json(mb.cancel_exchange_internal(&ex_id))
}

async fn agent_title_h(State(mb): State<Arc<CrossChatMailbox>>, req: Request) -> Response {
    let (peer, headers, body) = match parse_json::<AgentTitleBody>(req).await { Ok(x) => x, Err(r) => return r };
    let cap = match mb.registry.authorize(peer, &headers, AgentScope::Chats, None) { Ok(c) => c, Err(e) => return e.into_response() };
    let Some(title) = crate::session_titles::clean_agent_title(&body.title) else {
        return ApiError::detail(StatusCode::BAD_REQUEST, "the title is empty").into_response();
    };
    let target = match body.route_id.as_deref() {
        None => cap.session_id.clone(),
        Some(rid) => {
            if let Some(cs) = mb.cross_server_mail.read().clone() {
                if let Some(cs_route) = cs.find_route_by_id(&cap.session_id, rid) {
                    if cs_route.peer_archived {
                        return ApiError::detail(StatusCode::CONFLICT, "The target chat is archived.").into_response();
                    }
                    let ikey = new_id("title", 16);
                    return match cs.enqueue_outbox_with_meta(
                        "title",
                        &cs_route.pair_id,
                        rid,
                        &cap.session_id,
                        "",
                        &cap.run_id,
                        &cs_route.peer_server_identity,
                        &cs_route.peer_session_id,
                        &title,
                        Some(&ikey),
                        None,
                        None,
                        None,
                        None,
                        None,
                    ) {
                        Ok(_) => (
                            StatusCode::OK,
                            Json(json!({ "ok": true, "title": title, "route_id": rid, "state": "queued" })),
                        )
                            .into_response(),
                        Err(e) => e.into_response(),
                    };
                }
            }
            let local = mb.db.read(|conn| {
                conn.query_row(
                    "SELECT target_session_id, actions_json FROM agent_handoff_routes \
                     WHERE route_id=?1 AND source_session_id=?2 AND revoked_at IS NULL",
                    params![rid, &cap.session_id],
                    |r| {
                        let acts_j: String = r.get(1)?;
                        let acts: Vec<String> = serde_json::from_str(&acts_j).unwrap_or_default();
                        Ok((r.get::<_, String>(0)?, acts))
                    },
                )
                .optional()
                .unwrap_or(None)
            });
            let Some((tgt_sid, acts)) = local else {
                return ApiError::detail(StatusCode::FORBIDDEN, "agent handoff route is no longer authorized").into_response();
            };
            if !acts.iter().any(|a| a == "instruction") {
                return ApiError::detail(StatusCode::FORBIDDEN, "route does not authorize instruction title updates").into_response();
            }
            if mb.store.get_session(&tgt_sid).ok().flatten().is_some_and(|s| s.archived) {
                return ApiError::detail(StatusCode::CONFLICT, "The target chat is archived.").into_response();
            }
            tgt_sid
        }
    };
    match mb.store.adopt_agent_title(&target, &title) {
        Ok((stored, changed)) => (StatusCode::OK, Json(json!({ "ok": true, "title": stored, "changed": changed, "route_id": body.route_id }))).into_response(),
        Err(e) => e.into_response(),
    }
}

#[derive(Clone)]
pub(crate) struct HandoverArchive {
    owner: String,
    route_id: String,
    revision: i64,
}

impl CrossChatMailbox {
    pub(crate) async fn archive_handover(
        &self,
        target: &str,
        request: HandoverArchive,
        finished_run: Option<&str>,
    ) -> Result<Value, ApiError> {
        // Serialize the final idle check and patch with turn admission and queue draining.
        let queue = self.store.queue_owner.read().upgrade();
        let _admission = if let Some(queue) = &queue {
            let lock = queue.admission_lock(target).map_err(|(status, body)| ApiError::detail_value(status, body))?;
            let guard = lock.lock_owned().await;
            if queue.has_any_queued_turn_or_fence(target) {
                return Err(ApiError::detail(StatusCode::CONFLICT, "cannot handover-archive target chat while it has queued messages"));
            }
            Some(guard)
        } else {
            None
        };
        let session = self.store.get_session(target).map_err(db_err)?.ok_or_else(ApiError::not_found)?;
        if let Some(run_id) = finished_run {
            if session.archived || session.running || self.store.is_session_running(target) || self.store.is_session_rewinding(target) {
                return Err(ApiError::detail(StatusCode::CONFLICT, "handover target is no longer idle"));
            }
            // A dropped provider guard also fires after failure, stop or panic. Only a durable
            // successful terminal for this exact run permits the previously requested action.
            let events = self.store.load_session_events_by_types(
                target, &["turn_started", "turn_finished", "turn_stopped", "turn_interrupted"],
            ).map_err(db_err)?;
            if !events.last().is_some_and(|e| {
                e.run_id.as_deref() == Some(run_id) && e.event_type == "turn_finished"
                    && e.is_error != Some(true) && e.exit_code.unwrap_or(0) == 0
                    && e.extra.get("stopped") != Some(&Value::Bool(true))
                    && e.extra.get("status").and_then(Value::as_str) != Some("failed")
            }) {
                return Err(ApiError::detail(StatusCode::CONFLICT, "handover turn did not finish successfully"));
            }
        }
        let unread = self.db.read(|conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM chat_mailbox_messages m WHERE m.pair_id=r.pair_id \
                 AND m.excluded_at IS NULL AND m.read_at IS NULL) FROM agent_handoff_routes r \
                 WHERE r.route_id=?1 AND r.source_session_id=?2 AND r.target_session_id=?3 \
                 AND r.revision_num=?4 AND r.revoked_at IS NULL AND r.handover_and_archive=1",
                params![request.route_id, request.owner, target, request.revision],
                |row| row.get::<_, bool>(0),
            ).optional()
        }).map_err(db_err)?.ok_or_else(ApiError::forbidden)?;
        if unread {
            return Err(ApiError::detail(StatusCode::CONFLICT, "cannot handover-archive target chat while unread mailbox messages remain on the pair"));
        }
        if session.running {
            // A persisted busy flag alone is not a live run to which we can bind an archive.
            if queue.as_ref().and_then(|q| q.mailbox()).is_none()
                || !self.store.defer_handover_archive(target, &request)
            {
                return Err(ApiError::detail(StatusCode::CONFLICT, "cannot bind handover archive to a live turn"));
            }
            return Ok(json!({
                "ok": true, "action": "archive", "route_id": request.route_id, "deferred": true,
                "message": "Archive requested. The chat will be archived after its current turn finishes successfully if the handover is still authorized and there are no queued or unread messages.",
                "chat": { "title": session.title, "folder": session.folder, "pinned": session.pinned, "archived": false }
            }));
        }
        self.archive_via_route(&request.owner, &request.route_id, target, true)
    }

    fn archive_via_route(&self, owner: &str, route_id: &str, target: &str, handover: bool) -> Result<Value, ApiError> {
        let updated = self.store.patch_session(target, &json!({"archived": true})).map_err(db_err)?;
        let _ = self.store.append_event(owner, Event {
            event_type: "agent_handoff_chat_archived".into(),
            target_session_id: Some(target.into()),
            target_title: Some(updated.title.clone()),
            extra: BTreeMap::from([
                ("route_id".into(), json!(route_id)),
                ("handover_and_archive".into(), json!(handover)),
            ]),
            ..Default::default()
        }, 32 * 1024);
        Ok(json!({ "ok": true, "action": "archive", "route_id": route_id,
            "chat": { "title": updated.title, "folder": updated.folder, "pinned": updated.pinned, "archived": updated.archived } }))
    }
}

async fn agent_chat_action_h(State(mb): State<Arc<CrossChatMailbox>>, req: Request) -> Response {
    let (peer, headers, body) = match parse_json::<AgentChatActionBody>(req).await { Ok(x) => x, Err(r) => return r };
    let cap = match mb.registry.authorize(peer, &headers, AgentScope::Chats, None) { Ok(c) => c, Err(e) => return e.into_response() };
    let source_is_user_turn = cap.purpose.is_none();
    let (target, handover_ok, revision) = match body.route_id.as_deref() {
        None => {
            if matches!(body.action.as_str(), "archive" | "delete") {
                return ApiError::detail(StatusCode::CONFLICT, "a chat cannot archive or delete itself while its turn runs").into_response();
            }
            (cap.session_id.clone(), false, 0)
        }
        Some(rid) => {
            if body.action == "delete" {
                return ApiError::detail(StatusCode::FORBIDDEN, "deleting another chat via a route is not allowed").into_response();
            }
            let local = mb.db.read(|conn| {
                conn.query_row(
                    "SELECT target_session_id, revision_num, handover_and_archive FROM agent_handoff_routes \
                     WHERE route_id=?1 AND source_session_id=?2 AND revoked_at IS NULL",
                    params![rid, &cap.session_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)? != 0)),
                )
                .optional()
                .unwrap_or(None)
            });
            match local {
                Some((tgt, rev, ha)) => (tgt, ha, rev),
                None => return ApiError::detail(StatusCode::FORBIDDEN, "agent handoff route is no longer authorized").into_response(),
            }
        }
    };
    if let ("archive", Some(route_id)) = (body.action.as_str(), body.route_id.as_deref()) {
        if handover_ok {
            let request = HandoverArchive { owner: cap.session_id, route_id: route_id.into(), revision };
            return res_json(mb.archive_handover(&target, request, None).await);
        }
        if !source_is_user_turn {
            return ApiError::detail(
                StatusCode::FORBIDDEN,
                "archiving another chat requires explicit handover_and_archive authorization or a user turn",
            ).into_response();
        }
        return res_json(mb.archive_via_route(&cap.session_id, route_id, &target, false));
    }
    if body.action == "delete" {
        if !source_is_user_turn {
            return ApiError::detail(StatusCode::FORBIDDEN, "only user-initiated turns may delete chats").into_response();
        }
        let queue_opt = { mb.store.queue_owner.read().upgrade() };
        if let Some(queue) = queue_opt {
            let _ = queue.stop_session_fenced(&target).await;
        }
        return match mb.store.delete_session(&target) {
            Ok(()) => (StatusCode::OK, Json(json!({ "ok": true, "action": "delete", "deleted": true }))).into_response(),
            Err(e) => db_err(e).into_response(),
        };
    }
    let patch = match body.action.as_str() {
        "pin" => json!({ "pinned": true }),
        "unpin" => json!({ "pinned": false }),
        "unarchive" => json!({ "archived": false }),
        "mark-unread" => json!({ "manual_unread": true }),
        "mark-read" => json!({ "manual_unread": false }),
        "move" => {
            let Some(folder) = body.folder.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                return ApiError::detail(StatusCode::BAD_REQUEST, "move requires a non-empty folder name").into_response();
            };
            json!({ "folder": folder, "archived": false })
        }
        _ => return ApiError::detail(StatusCode::BAD_REQUEST, "unsupported chat action").into_response(),
    };
    let updated = match mb.store.patch_session(&target, &patch) { Ok(s) => s, Err(e) => return db_err(e).into_response() };
    (StatusCode::OK, Json(json!({ "ok": true, "action": body.action, "route_id": body.route_id, "chat": { "title": updated.title, "folder": updated.folder, "pinned": updated.pinned, "archived": updated.archived } }))).into_response()
}

async fn agent_new_chat_h(State(mb): State<Arc<CrossChatMailbox>>, req: Request) -> Response {
    let (peer, headers, body) = match parse_json::<AgentNewChatBody>(req).await { Ok(x) => x, Err(r) => return r };
    let cap = match mb.registry.authorize(peer, &headers, AgentScope::Chats, None) { Ok(c) => c, Err(e) => return e.into_response() };
    if cap.purpose.is_some() {
        return ApiError::detail(
            StatusCode::FORBIDDEN,
            "chats new is only permitted during user-initiated turns",
        )
        .into_response();
    }
    let title: String = body.title.trim().trim_start_matches('@').trim().chars().take(120).collect();
    if title.is_empty() {
        return ApiError::detail(StatusCode::BAD_REQUEST, "the title is empty").into_response();
    }
    let src_sess = match mb.store.get_session(&cap.session_id) {
        Ok(Some(s)) => s,
        Ok(None) => return ApiError::detail(StatusCode::NOT_FOUND, "source session not found").into_response(),
        Err(e) => return db_err(e).into_response(),
    };
    let backend = match body.backend.as_deref().map(|s| s.trim().to_ascii_lowercase()) {
        None => {
            if src_sess.backend == Backend::OpenCode {
                return ApiError::detail(
                    StatusCode::CONFLICT,
                    "opencode backend does not support cross-chat handoffs",
                )
                .into_response();
            }
            src_sess.backend
        }
        Some(ref b) if b.is_empty() => src_sess.backend,
        Some(ref b) if b == "claude" => Backend::Claude,
        Some(ref b) if b == "codex" => Backend::Codex,
        Some(ref b) if b == "gemini" || b == "antigravity" => Backend::Gemini,
        Some(ref b) if b == "cursor" => Backend::Cursor,
        Some(ref b) if b == "opencode" => {
            return ApiError::detail(
                StatusCode::CONFLICT,
                "opencode backend does not support cross-chat handoffs",
            )
            .into_response();
        }
        Some(other) => {
            return ApiError::detail(
                StatusCode::BAD_REQUEST,
                format!("unsupported backend: {other}"),
            )
            .into_response();
        }
    };
    let resolved_cwd: Option<String> = match body.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let p = PathBuf::from(raw);
            let abs = if p.is_absolute() {
                p
            } else {
                src_sess
                    .cwd
                    .as_deref()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| mb.store.default_cwd())
                    .join(p)
            };
            if !abs.is_dir() {
                return ApiError::detail(
                    StatusCode::BAD_REQUEST,
                    format!("cwd directory does not exist: {}", abs.display()),
                )
                .into_response();
            }
            Some(abs.to_string_lossy().into_owned())
        }
        None => src_sess.cwd.clone(),
    };
    let folder = body
        .folder
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| src_sess.folder.clone());
    let model = body
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| (backend == src_sess.backend).then(|| src_sess.model.clone()).flatten());
    let effort = body
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| (backend == src_sess.backend).then(|| src_sess.effort.clone()).flatten());

    // Idempotent retry dedup within the same run BEFORE consuming quota or creating a session.
    let dedup_token = body
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|k| format!("k:{k}"))
        .unwrap_or_else(|| format!("t:{}", title.to_ascii_lowercase()));
    let dedup_key = (cap.session_id.clone(), cap.run_id.clone(), dedup_token);
    if let Some(prev) = mb.new_chat_dedup.lock().get(&dedup_key).cloned() {
        let mut resp = prev;
        resp["deduplicated"] = json!(true);
        return (StatusCode::OK, Json(resp)).into_response();
    }

    if let Err(e) = mb.registry.increment_new_chats(&headers, AGENT_NEW_CHATS_PER_RUN) {
        return e.into_response();
    }
    let chat = match mb.store.create_session(None, title.clone(), backend, folder, resolved_cwd, model, effort) {
        Ok(s) => s,
        Err(e) => return db_err(e).into_response(),
    };
    let route = match mb.ensure_chat_reference_route_with_handover(
        &cap.session_id,
        &chat.id,
        &title,
        true,
        false,
        None,
    ) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let resp = json!({
        "ok": true,
        "deduplicated": false,
        "route": route,
        "chat": {
            "chat_id": chat.id,
            "title": chat.title,
            "folder": chat.folder,
            "backend": chat.backend.as_str(),
            "cwd": chat.cwd,
        },
    });
    mb.new_chat_dedup.lock().insert(dedup_key, resp.clone());
    (StatusCode::OK, Json(resp)).into_response()
}

async fn get_handover_tpl_h(State(mb): State<Arc<CrossChatMailbox>>, h: HeaderMap) -> Response { if let Err(r) = check_auth(&mb.store, &h) { return r; } (StatusCode::OK, Json(mb.get_handover_template())).into_response() }
async fn put_handover_tpl_h(State(mb): State<Arc<CrossChatMailbox>>, h: HeaderMap, Json(b): Json<HandoverTemplateBody>) -> Response { if let Err(r) = check_auth(&mb.store, &h) { return r; } res_json(mb.put_handover_template(b.template)) }
async fn create_digest_h(State(mb): State<Arc<CrossChatMailbox>>, Path(id): Path<String>, h: HeaderMap, Json(b): Json<DigestBody>) -> Response { if let Err(r) = check_auth(&mb.store, &h) { return r; } res_json(mb.build_digest(&id, b.detail.as_deref(), b.user_prompt.as_deref())) }

async fn send_digest_h(State(mb): State<Arc<CrossChatMailbox>>, Path(id): Path<String>, h: HeaderMap, Json(b): Json<DigestBody>) -> Response {
    if let Err(r) = check_auth(&mb.store, &h) { return r; }
    let target = b.target_session_id.as_deref().unwrap_or("");
    if target.is_empty() || target == id { return ApiError::detail(StatusCode::BAD_REQUEST, "target chat must be different from source chat").into_response(); }
    if mb.store.get_session(target).ok().flatten().is_none() { return ApiError::detail(StatusCode::NOT_FOUND, "target session not found").into_response(); }
    let digest = match mb.build_digest(&id, b.detail.as_deref(), b.user_prompt.as_deref()) { Ok(d) => d, Err(e) => return e.into_response() };
    let job_id = new_id("digest", 16);
    let ev = Event { event_type: "handoff_digest_started".into(), message: Some(digest["digest"].as_str().unwrap_or("").to_string()), ..Default::default() };
    let committed = match mb.store.append_event(&id, ev, 32 * 1024) { Ok(c) => c, Err(e) => return db_err(e).into_response() };
    (StatusCode::OK, Json(json!({ "ok": true, "digest_job_id": job_id, "queued": false, "event": committed, "digest": digest["digest"] }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_authority::{MintCapabilityRequest, PROVIDER_CAPABILITY_HEADER};
    use std::net::SocketAddr;
    use tempfile::TempDir;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn handover_archive_waits_for_the_verified_run_and_rechecks_authority_and_mail() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(ServerStore::open(tmp.path().join("archive.sqlite3").to_str().unwrap(), "mb".into(), "tok".into()).unwrap());
        let reg = Arc::new(AgentAuthorityRegistry::new(store.server_identity(), tmp.path()));
        let mb = CrossChatMailbox::open(store.clone(), reg.clone(), tmp.path().to_path_buf()).unwrap();
        let queue = Arc::new(crate::queue_ops::QueueCoordinator::from_store(store.clone()).with_launcher(Arc::new(|_, _, _, _| {})));
        queue.set_mailbox(mb.clone());
        *store.queue_owner.write() = Arc::downgrade(&queue);
        store.create_session(Some("owner".into()), "Owner".into(), Backend::Codex, None, None, None, None).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let url = format!("{base}/api/agent/cross-chat/chat-action");
        let mut req = MintCapabilityRequest::new("owner", "verify", [AgentScope::Chats]);
        req.server_origin = Some(base);
        req.purpose = Some("chat_mailbox_wake".into());
        let cap = reg.mint(req).unwrap();
        let app = router_with_mailbox(mb.clone());
        let srv = tokio::spawn(async move { axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap() });
        let client = reqwest::Client::new();

        for sid in ["success", "failed", "stop", "revoked", "regranted", "unread", "queued", "missing_terminal", "no_grant"] {
            store.create_session(Some(sid.into()), sid.into(), Backend::Cursor, None, None, None, None).unwrap();
            let route = mb.create_route("owner", sid, sid, vec!["instruction".into()], sid != "no_grant").unwrap();
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            let run = store.register_active_run_with_completion(sid, "old", tx);
            let archive = || client.post(&url).header(PROVIDER_CAPABILITY_HEADER, &cap.token)
                .json(&json!({"action":"archive","route_id":route["route_id"]})).send();
            if sid == "no_grant" {
                assert_eq!(archive().await.unwrap().status(), StatusCode::FORBIDDEN);
                continue;
            }
            if sid == "success" {
                let rid = route["route_id"].as_str().unwrap().to_owned();
                let env = HashMap::from([("AGENTSDOCK_PROVIDER_AUTHORITY_FILE".into(), cap.authority_file.to_string_lossy().into_owned())]);
                let out = tokio::task::spawn_blocking(move || crate::helper_cli::execute_helper_cli_with_io(
                    &["chats".into(), "archive".into(), "--route".into(), rid], &env, None,
                )).await.unwrap();
                assert_eq!(out.exit_code, 0, "{}", out.stderr);
                let reply: Value = serde_json::from_str(&out.stdout).unwrap();
                assert_eq!(reply["deferred"], true);
                assert_eq!(reply["chat"]["archived"], false);
            }
            {
                let res = archive().await.unwrap();
                let status = res.status();
                let body = res.json::<Value>().await.unwrap();
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(body["deferred"], true);
                assert_eq!(body["chat"]["archived"], false);
            }
            assert!(matches!(rx.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty)));
            assert!(!store.get_session(sid).unwrap().unwrap().archived);
            if sid == "revoked" {
                store.patch_session(sid, &json!({"handover_and_archive":false})).unwrap();
            }
            if sid == "regranted" {
                let rid = route["route_id"].as_str().unwrap();
                mb.patch_route("owner", rid, 1, None, None, Some(false)).unwrap();
                mb.patch_route("owner", rid, 2, None, None, Some(true)).unwrap();
            }
            if sid == "queued" {
                let receipt = queue.admit_turn(sid, crate::queue_ops::TurnRequest { prompt: "new work".into(), ..Default::default() }).await.unwrap();
                assert_eq!(receipt.status_code, 202);
                assert_eq!(archive().await.unwrap().status(), StatusCode::CONFLICT);
            }
            if sid == "unread" {
                mb.store_mailbox_envelope("owner", sid, route["pair_id"].as_str().unwrap(), "verify", "new question", None).unwrap();
                assert_eq!(archive().await.unwrap().status(), StatusCode::CONFLICT);
            }
            if sid != "missing_terminal" {
                store.append_event(sid, Event {
                    event_type: if sid == "stop" { "turn_stopped" } else { "turn_finished" }.into(),
                    run_id: Some("old".into()), is_error: Some(sid == "failed"), ..Default::default()
                }, 4096).unwrap();
            }
            drop(run);
            tokio::task::yield_now().await;
            let old = store.get_session(sid).unwrap().unwrap();
            assert_eq!(old.archived, sid == "success", "{sid}");
            if old.archived { assert!(!old.handover_and_archive); }
        }
        let receipts = store.load_session_events_by_types("owner", &["agent_handoff_chat_archived"]).unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].target_session_id.as_deref(), Some("success"));
        srv.abort();
    }

    #[tokio::test]
    async fn routes_cas_mailbox_wake_live_exchange_actions_template_and_digest() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(ServerStore::open(tmp.path().join("mb.sqlite3").to_str().unwrap(), "mb".into(), "tok".into()).unwrap());
        let reg = Arc::new(AgentAuthorityRegistry::new(store.server_identity(), tmp.path()));
        let mb = CrossChatMailbox::open(store.clone(), reg.clone(), tmp.path().to_path_buf()).unwrap();
        let s1 = store.create_session(Some("s1".into()), "Src".into(), Backend::Claude, None, None, None, None).unwrap();
        let s2 = store.create_session(Some("s2".into()), "Dst".into(), Backend::Claude, None, None, None, None).unwrap();
        let cap1 = reg.mint(MintCapabilityRequest::new(&s1.id, "run_1", [AgentScope::Chats])).unwrap();
        let cap2 = reg.mint(MintCapabilityRequest::new(&s2.id, "run_2", [AgentScope::Chats])).unwrap();

        let app = router_with_mailbox(mb.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await; });
        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        // Route CRUD + 409 CAS conflict
        let cr: Value = client.post(format!("{base}/api/sessions/s1/agent-handoff-routes")).header("x-agentsdock-token", "tok")
            .json(&json!({"target_session_id": "s2", "alias": "dst", "actions": ["instruction"], "handover_and_archive": true})).send().await.unwrap().json().await.unwrap();
        let rid = cr["route"]["route_id"].as_str().unwrap().to_string();
        let cas_fail = client.patch(format!("{base}/api/sessions/s1/agent-handoff-routes/{rid}")).header("x-agentsdock-token", "tok")
            .json(&json!({"expected_revision": 99, "alias": "dst2"})).send().await.unwrap();
        assert_eq!(cas_fail.status(), StatusCode::CONFLICT);
        assert_eq!(cas_fail.json::<Value>().await.unwrap()["detail"]["code"], "route_revision_conflict");

        // Handoff into mailbox + coalesced wake + agent inbox read
        let hf: Value = client.post(format!("{base}/api/agent/cross-chat/routes/{rid}/handoffs"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap1.token)
            .json(&json!({"body": "please verify", "wait_for_response": true})).send().await.unwrap().json().await.unwrap();
        assert_eq!(hf["ok"], true);
        let wake = mb.claim_coalesced_wake("s2", "run_2").unwrap().unwrap();
        assert_eq!(wake["purpose"], "chat_mailbox_wake");

        let read_res: Value = client.post(format!("{base}/api/agent/cross-chat/inbox/read"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap2.token)
            .json(&json!({"source_session_id": "s1", "request_id": "r1"})).send().await.unwrap().json().await.unwrap();
        assert_eq!(read_res["messages"].as_array().unwrap().len(), 1);

        // Foreground live waiter receives response immediately once s2 responds
        let ex_id = hf["exchange"]["exchange_id"].as_str().unwrap().to_string();
        let leg_id = hf["exchange"]["inbound_leg_id"].as_str().unwrap().to_string();
        let lease_id = hf["exchange"]["lease_id"].as_str().unwrap().to_string();
        let wait_client = client.clone();
        let wait_url = format!("{base}/api/agent/cross-chat/exchanges/{ex_id}/legs/{leg_id}/live-response?lease_id={lease_id}&timeout_seconds=3");
        let tok1 = cap1.token.clone();
        let waiter = tokio::spawn(async move {
            wait_client.get(wait_url).header(PROVIDER_CAPABILITY_HEADER, tok1).send().await.unwrap().json::<Value>().await.unwrap()
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = client.post(format!("{base}/api/agent/cross-chat/exchanges/{ex_id}/responses"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap2.token).json(&json!({"body": "verified!"})).send().await.unwrap();
        let live_out = waiter.await.unwrap();
        assert_eq!(live_out["status"], "responded");
        assert_eq!(live_out["body"], "verified!");

        // Agent title, chat-action, new-chat, handover template, digest
        assert_eq!(client.post(format!("{base}/api/agent/cross-chat/title")).header(PROVIDER_CAPABILITY_HEADER, &cap1.token).json(&json!({"title": "Renamed"})).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.post(format!("{base}/api/agent/cross-chat/chat-action")).header(PROVIDER_CAPABILITY_HEADER, &cap1.token).json(&json!({"action": "archive", "route_id": rid})).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.post(format!("{base}/api/agent/cross-chat/new-chat")).header(PROVIDER_CAPABILITY_HEADER, &cap1.token).json(&json!({"title": "Worker"})).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.put(format!("{base}/api/preferences/handover-template")).header("x-agentsdock-token", "tok").json(&json!({"template": "Custom handover"})).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.post(format!("{base}/api/sessions/s1/digest")).header("x-agentsdock-token", "tok").json(&json!({"detail": "brief"})).send().await.unwrap().status(), StatusCode::OK);

        srv.abort();
    }

    #[tokio::test]
    async fn dm_security_revocation_read_receipts_handover_isolation_and_hidden_wakes() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(ServerStore::open(tmp.path().join("mb2.sqlite3").to_str().unwrap(), "mb2".into(), "tok".into()).unwrap());
        let reg = Arc::new(AgentAuthorityRegistry::new(store.server_identity(), tmp.path()));
        let mb = CrossChatMailbox::open(store.clone(), reg.clone(), tmp.path().to_path_buf()).unwrap();
        let s1 = store.create_session(Some("s1".into()), "Alpha Chat".into(), Backend::Codex, Some("Work".into()), Some(tmp.path().to_string_lossy().into_owned()), None, None).unwrap();
        let s2 = store.create_session(Some("s2".into()), "Beta Chat".into(), Backend::Codex, None, None, None, None).unwrap();
        let s3 = store.create_session(Some("s3".into()), "Gamma Chat".into(), Backend::Codex, None, None, None, None).unwrap();
        let cap1 = reg.mint(MintCapabilityRequest::new(&s1.id, "run_1", [AgentScope::Chats])).unwrap();
        let cap2 = reg.mint(MintCapabilityRequest::new(&s2.id, "run_2", [AgentScope::Chats])).unwrap();
        let cap3 = reg.mint(MintCapabilityRequest::new(&s3.id, "run_3", [AgentScope::Chats])).unwrap();
        let mut wake_req = MintCapabilityRequest::new(&s2.id, "run_wake", [AgentScope::Chats]);
        wake_req.purpose = Some("chat_mailbox_wake".into());
        let cap_wake = reg.mint(wake_req).unwrap();

        let app = router_with_mailbox(mb.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await; });
        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        // 1. Default-deny: POST /api/agent/cross-chat/handoffs without route -> 403
        let denied = client
            .post(format!("{base}/api/agent/cross-chat/handoffs"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap1.token)
            .json(&json!({"target_session_id": "s2", "body": "sneaky"}))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);

        // 2. Handover isolation: s1 -> s2 has handover_and_archive=true, s3 -> s2 must NOT inherit it
        let r12 = mb.ensure_chat_reference_route_with_handover(&s1.id, &s2.id, "Beta Chat", true, true, Some("new_agent")).unwrap();
        let rid12 = r12["route_id"].as_str().unwrap().to_string();
        let r32 = mb.ensure_chat_reference_route_with_handover(&s3.id, &s2.id, "Beta Chat", true, false, None).unwrap();
        assert_eq!(r12["handover_and_archive"], true);
        assert_eq!(r32["handover_and_archive"], false);
        assert!(!r12["alias"].as_str().unwrap().contains(' '), "auto alias must not contain spaces");

        // 3. Send mail with attachment + idempotency key; verify protected-path guard + Electron GET /handoffs/{id} fields
        let protected_file = tmp.path().join("secret.txt");
        std::fs::write(&protected_file, b"inside state_dir").unwrap();
        let prot_resp = client
            .post(format!("{base}/api/agent/cross-chat/routes/{rid12}/handoffs"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap1.token)
            .json(&json!({"body": "bad attach", "attachments": [protected_file.to_string_lossy()]}))
            .send()
            .await
            .unwrap();
        assert_eq!(prot_resp.status(), StatusCode::FORBIDDEN);

        let att_tmp = TempDir::new().unwrap();
        let att_file = att_tmp.path().join("note.txt");
        std::fs::write(&att_file, b"hello attachment").unwrap();
        let send1: Value = client
            .post(format!("{base}/api/agent/cross-chat/routes/{rid12}/handoffs"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap1.token)
            .json(&json!({"body": "check this", "idempotency_key": "idem_12345678", "attachments": [att_file.to_string_lossy()]}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let mid = send1["message_id"].as_str().unwrap().to_string();
        assert_eq!(send1["attachments"], 1);
        let send1_dup: Value = client
            .post(format!("{base}/api/agent/cross-chat/routes/{rid12}/handoffs"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap1.token)
            .json(&json!({"body": "check this", "idempotency_key": "idem_12345678", "attachments": [att_file.to_string_lossy()]}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(send1_dup["duplicate"], true);
        assert_eq!(send1_dup["message_id"], mid);

        let hf_get: Value = client
            .get(format!("{base}/api/cross-chat/handoffs/{mid}"))
            .header("x-agentsdock-token", "tok")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(hf_get["handoff"]["message_id"], mid);
        assert_eq!(hf_get["handoff"]["conversation_mode"], "async_route_v1");
        assert_eq!(hf_get["handoff"]["inbox_state"], "unread");
        assert_eq!(hf_get["handoff"]["message_revision"], 0);
        assert_eq!(hf_get["handoff"]["attachments"].as_array().unwrap().len(), 1);

        // 4. Agent inbox returns body-free senders; read emits receipts, replays on same request_id, conflicts on mismatch, never re-reads on new request_id
        let ag_inbox: Value = client
            .get(format!("{base}/api/agent/cross-chat/inbox"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap2.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(ag_inbox.get("messages").is_none(), "agent inbox must be body-free");
        assert_eq!(ag_inbox["senders"][0]["source_session_id"], "s1");

        let read1: Value = client
            .post(format!("{base}/api/agent/cross-chat/inbox/read"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap2.token)
            .json(&json!({"source_session_id": "s1", "request_id": "req_00000001"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(read1["messages"].as_array().unwrap().len(), 1);
        assert_eq!(read1["replayed"], false);
        let src_evs = store.load_all_events_asc(&s1.id).unwrap();
        assert!(src_evs.iter().any(|e| e.event_type == "chat_conversation_message_read" && e.handoff_id.as_deref() == Some(mid.as_str())));

        let read1_replay: Value = client
            .post(format!("{base}/api/agent/cross-chat/inbox/read"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap2.token)
            .json(&json!({"source_session_id": "s1", "request_id": "req_00000001"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(read1_replay["replayed"], true);
        assert_eq!(read1_replay["messages"].as_array().unwrap().len(), 1);

        let read_conflict = client
            .post(format!("{base}/api/agent/cross-chat/inbox/read"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap2.token)
            .json(&json!({"source_session_id": "s3", "request_id": "req_00000001"}))
            .send()
            .await
            .unwrap();
        assert_eq!(read_conflict.status(), StatusCode::CONFLICT);

        let read2: Value = client
            .post(format!("{base}/api/agent/cross-chat/inbox/read"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap2.token)
            .json(&json!({"source_session_id": "s1", "request_id": "req_00000002"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(read2["messages"].as_array().unwrap().len(), 0, "new request_id must not re-read already-read mail");

        // Cancel on already-read message -> 409
        let cancel_read = client
            .post(format!("{base}/api/cross-chat/handoffs/{mid}/cancel"))
            .header("x-agentsdock-token", "tok")
            .send()
            .await
            .unwrap();
        assert_eq!(cancel_read.status(), StatusCode::CONFLICT);

        // 5. chats new rejects non-user wake turn, inherits backend/cwd/folder, creates bidirectional route, deduplicates retries
        let wake_new = client
            .post(format!("{base}/api/agent/cross-chat/new-chat"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap_wake.token)
            .json(&json!({"title": "Recursive"}))
            .send()
            .await
            .unwrap();
        assert_eq!(wake_new.status(), StatusCode::FORBIDDEN);

        let new1: Value = client
            .post(format!("{base}/api/agent/cross-chat/new-chat"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap1.token)
            .json(&json!({"title": "Helper Worker"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let child_id = new1["chat"]["chat_id"].as_str().unwrap().to_string();
        assert_eq!(new1["chat"]["backend"], "codex");
        assert_eq!(new1["chat"]["folder"], "Work");
        assert!(mb.find_active_route(&child_id, &s1.id).unwrap().is_some(), "chats new must create reciprocal reply route");
        let new1_dup: Value = client
            .post(format!("{base}/api/agent/cross-chat/new-chat"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap1.token)
            .json(&json!({"title": "Helper Worker"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(new1_dup["deduplicated"], true);
        assert_eq!(new1_dup["chat"]["chat_id"], child_id);

        // 6. Exchange ownership + async fallback when no live waiter is attached
        let ex = mb.create_exchange(&s1.id, &s2.id, true).unwrap();
        let ex_id = ex["exchange_id"].as_str().unwrap();
        let wrong_resp = client
            .post(format!("{base}/api/agent/cross-chat/exchanges/{ex_id}/responses"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap3.token)
            .json(&json!({"body": "spoofed"}))
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_resp.status(), StatusCode::FORBIDDEN);
        let ok_resp = client
            .post(format!("{base}/api/agent/cross-chat/exchanges/{ex_id}/responses"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap2.token)
            .json(&json!({"body": "async fallback answer"}))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let s1_inbox = mb.list_inbox(&s1.id, 0, 25, true).unwrap();
        assert_eq!(s1_inbox["messages"].as_array().unwrap().len(), 1, "respond_exchange with no live waiter must deliver async fallback mail");

        // 7. Revoking route revokes reciprocal half atomically and hides pair mail
        let cur_rev: u64 = mb.find_active_route(&s1.id, &s2.id).unwrap().unwrap()["revision"].as_str().unwrap().parse().unwrap();
        let rev_res = client
            .delete(format!("{base}/api/sessions/s1/agent-handoff-routes/{rid12}?expected_revision={cur_rev}"))
            .header("x-agentsdock-token", "tok")
            .send()
            .await
            .unwrap();
        assert_eq!(rev_res.status(), StatusCode::OK);
        assert!(mb.find_active_route(&s2.id, &s1.id).unwrap().is_none(), "reciprocal route must be revoked atomically");
        let s1_inbox_after = mb.list_inbox(&s1.id, 0, 25, false).unwrap();
        assert_eq!(s1_inbox_after["messages"].as_array().unwrap().len(), 0, "revoked pair mail must be hidden");

        // 8. Stop suppresses wakes; recover_wakes_on_startup resets stale admitted wakes
        mb.suppress_wakes_for_stop(&s2.id);
        assert!(mb.list_reserved_wakes(10).iter().all(|(sid, _)| sid != &s2.id));
        let r32_id = r32["route_id"].as_str().unwrap();
        let _ = client
            .post(format!("{base}/api/agent/cross-chat/routes/{r32_id}/handoffs"))
            .header(PROVIDER_CAPABILITY_HEADER, &cap3.token)
            .json(&json!({"body": "post-stop message"}))
            .send()
            .await
            .unwrap();
        let claim = mb.claim_coalesced_wake(&s2.id, "run_dead").unwrap().unwrap();
        assert!(claim["claim_id"].as_str().unwrap().starts_with("mailwake_"));
        assert_eq!(mb.recover_wakes_on_startup(), 1);
        assert!(mb.list_reserved_wakes(10).iter().any(|(sid, _)| sid == &s2.id));

        srv.abort();
    }

    #[tokio::test]
    async fn stale_admitted_wake_heals_at_runtime_without_restart_and_respects_active_runs() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(
            ServerStore::open(
                tmp.path().join("mb_stale.sqlite3").to_str().unwrap(),
                "remote_eval".into(),
                "tok".into(),
            )
            .unwrap(),
        );
        let reg = Arc::new(AgentAuthorityRegistry::new(store.server_identity(), tmp.path()));
        let mb = CrossChatMailbox::open(store.clone(), reg, tmp.path().to_path_buf()).unwrap();
        let cs = crate::cross_server_mail::CrossServerMailService::from_store(store.clone()).unwrap();
        mb.set_cross_server_mail(cs.clone());
        cs.set_mailbox(mb.clone());
        let queue = Arc::new(crate::queue_ops::QueueCoordinator::new(
            store.clone(),
            tmp.path().to_path_buf(),
        ));
        queue.set_mailbox(mb.clone());
        queue.set_cross_server_mail(cs.clone());
        *store.queue_owner.write() = Arc::downgrade(&queue);

        let target = store
            .create_session(Some("sess_mecha".into()), "Mechanistic".into(), Backend::Cursor, None, None, None, None)
            .unwrap();
        let pair_id = "pair_cross_mecha";
        let peer_srv = "1de9e3fb463a35eaaeb2f9f1";
        let peer_sid = "sess_stage3";
        cs.install_route(
            "route_remote1",
            pair_id,
            &target.id,
            peer_srv,
            "oci_posttrain_512g",
            peer_sid,
            "Stage 3 1128",
            false,
        )
        .unwrap();

        // Seed an earlier message + stale `'admitted'` wake row pointing to a dead run (exact production state).
        let seq1 = mb
            .record_cross_server_inbox_message(
                "handoff_old_1",
                pair_id,
                peer_srv,
                "oci_posttrain_512g",
                peer_sid,
                "Stage 3 1128",
                &target.id,
                "earlier dispatch",
            )
            .unwrap();
        let first_claim = mb.claim_coalesced_wake(&target.id, "run_dead_from_dec7").unwrap().unwrap();
        let old_claim_id = first_claim["claim_id"].as_str().unwrap().to_string();

        // Track launched wake runs.
        let launched: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let launched_cl = Arc::clone(&launched);
        mb.set_wake_launcher(Arc::new(move |_st, sid, rid, prompt| {
            launched_cl.lock().push((sid, format!("{rid}:{prompt}")));
            Ok(())
        }));

        // New cross-server DM arrives (`seq2 > seq1`) while `chat_mailbox_wakes` is wedged on stale `'admitted'`.
        let seq2 = mb
            .record_cross_server_inbox_message(
                "handoff_test_2",
                pair_id,
                peer_srv,
                "oci_posttrain_512g",
                peer_sid,
                "Stage 3 1128",
                &target.id,
                "test",
            )
            .unwrap();
        assert!(seq2 > seq1);

        // Runtime wake processor must self-heal without a server restart and dispatch exactly once.
        assert_eq!(mb.process_pending_wakes_once_async().await, 1);
        assert_eq!(launched.lock().len(), 1);
        let new_claim_id: String = mb.db.read(|conn| {
            conn.query_row(
                "SELECT claim_id FROM chat_mailbox_wakes WHERE target_session_id=?1",
                [&target.id],
                |r| r.get(0),
            )
            .unwrap()
        });
        assert_ne!(new_claim_id, old_claim_id, "each wake attempt must mint a distinct mailwake_ id");

        // Second sweep with no newer mail must NOT double-wake even though the message is still unread.
        assert_eq!(mb.process_pending_wakes_once_async().await, 0);
        assert_eq!(launched.lock().len(), 1);

        // When a real active run owns the admitted wake, new mail must NOT interrupt or double-launch it.
        let active_rid: String = mb.db.read(|conn| {
            conn.query_row(
                "SELECT run_id FROM chat_mailbox_wakes WHERE target_session_id=?1",
                [&target.id],
                |r| r.get(0),
            )
            .unwrap()
        });
        let (cancel_tx, _cancel_rx) = tokio::sync::oneshot::channel();
        store.register_active_run(&target.id, &active_rid, cancel_tx);
        let _seq3 = mb
            .record_cross_server_inbox_message(
                "handoff_while_busy_3",
                pair_id,
                peer_srv,
                "oci_posttrain_512g",
                peer_sid,
                "Stage 3 1128",
                &target.id,
                "arrived while busy",
            )
            .unwrap();
        assert_eq!(mb.process_pending_wakes_once_async().await, 0, "active wake run must not be interrupted");
        assert_eq!(launched.lock().len(), 1);

        // Once the active run finishes, `finish_active_run -> complete_wake` reserves the newer mail and dispatches it.
        store.finish_active_run(&target.id, &active_rid);
        assert_eq!(mb.process_pending_wakes_once_async().await, 1);
        assert_eq!(launched.lock().len(), 2);
    }

    #[tokio::test]
    async fn recover_wakes_on_startup_distinguishes_completed_vs_crashed_admitted_wakes() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(
            ServerStore::open(
                tmp.path().join("mb_recover.sqlite3").to_str().unwrap(),
                "rec".into(),
                "tok".into(),
            )
            .unwrap(),
        );
        let reg = Arc::new(AgentAuthorityRegistry::new(store.server_identity(), tmp.path()));
        let mb = CrossChatMailbox::open(store.clone(), reg, tmp.path().to_path_buf()).unwrap();

        let src = store.create_session(Some("src".into()), "Src".into(), Backend::Codex, None, None, None, None).unwrap();
        let done_idle = store.create_session(Some("done_idle".into()), "Done Idle".into(), Backend::Codex, None, None, None, None).unwrap();
        let done_newer = store.create_session(Some("done_newer".into()), "Done Newer".into(), Backend::Codex, None, None, None, None).unwrap();
        let crashed = store.create_session(Some("crashed".into()), "Crashed".into(), Backend::Cursor, None, None, None, None).unwrap();

        let r_a = mb.create_route(&src.id, &done_idle.id, "a", vec!["instruction".into()], false).unwrap();
        let r_b = mb.create_route(&src.id, &done_newer.id, "b", vec!["instruction".into()], false).unwrap();
        let r_c = mb.create_route(&src.id, &crashed.id, "c", vec!["instruction".into()], false).unwrap();

        // A: legacy completed `'admitted'` wake (`turn_finished` exists), unread seq 1, NO newer mail -> clear, do NOT re-wake.
        let _ = mb.store_mailbox_envelope(&src.id, &done_idle.id, r_a["pair_id"].as_str().unwrap(), "r0", "old unread", None).unwrap();
        let _ = mb.claim_coalesced_wake(&done_idle.id, "run_done_a").unwrap().unwrap();
        store.append_event(&done_idle.id, Event { event_type: "turn_finished".into(), run_id: Some("run_done_a".into()), ..Default::default() }, 4096).unwrap();

        // B: legacy completed `'admitted'` wake (`turn_finished` exists), WITH newer unread mail -> reserve & dispatch.
        let _ = mb.store_mailbox_envelope(&src.id, &done_newer.id, r_b["pair_id"].as_str().unwrap(), "r0", "old", None).unwrap();
        let _ = mb.claim_coalesced_wake(&done_newer.id, "run_done_b").unwrap().unwrap();
        store.append_event(&done_newer.id, Event { event_type: "turn_finished".into(), run_id: Some("run_done_b".into()), ..Default::default() }, 4096).unwrap();
        let _ = mb.store_mailbox_envelope(&src.id, &done_newer.id, r_b["pair_id"].as_str().unwrap(), "r1", "newer after done", None).unwrap();

        // C: restart-interrupted `'admitted'` wake (`recovered_after_restart: true`) -> reserve, roll back last_attempt_seq, & dispatch!
        let _ = mb.store_mailbox_envelope(&src.id, &crashed.id, r_c["pair_id"].as_str().unwrap(), "r0", "interrupted msg", None).unwrap();
        let _ = mb.claim_coalesced_wake(&crashed.id, "run_crashed_c").unwrap().unwrap();
        store.append_event(&crashed.id, Event {
            event_type: "turn_stopped".into(),
            run_id: Some("run_crashed_c".into()),
            recovered_after_restart: Some(true),
            ..Default::default()
        }, 4096).unwrap();

        assert_eq!(mb.recover_wakes_on_startup(), 3);
        let reserved: HashSet<String> = mb.list_reserved_wakes(10).into_iter().map(|(sid, _)| sid).collect();
        assert!(!reserved.contains(&done_idle.id), "completed wake with no newer mail must not spuriously re-wake");
        assert!(reserved.contains(&done_newer.id), "completed wake with newer unread mail must reserve");
        assert!(reserved.contains(&crashed.id), "restart-interrupted wake must reserve for retry");

        let woken: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let woken_cl = Arc::clone(&woken);
        mb.set_wake_launcher(Arc::new(move |_st, sid, _rid, _p| {
            woken_cl.lock().push(sid);
            Ok(())
        }));
        assert_eq!(mb.process_pending_wakes_once_async().await, 2);
        let woke_set: HashSet<String> = woken.lock().iter().cloned().collect();
        assert_eq!(woke_set, HashSet::from([done_newer.id.clone(), crashed.id.clone()]));
    }

    #[tokio::test]
    async fn stop_unwedges_non_completion_wake_and_stale_admitted_row_and_allows_future_mail() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(
            ServerStore::open(
                tmp.path().join("mb_stop.sqlite3").to_str().unwrap(),
                "stp".into(),
                "tok".into(),
            )
            .unwrap(),
        );
        let reg = Arc::new(AgentAuthorityRegistry::new(store.server_identity(), tmp.path()));
        let mb = CrossChatMailbox::open(store.clone(), reg, tmp.path().to_path_buf()).unwrap();
        let queue = Arc::new(crate::queue_ops::QueueCoordinator::new(
            store.clone(),
            tmp.path().to_path_buf(),
        ));
        queue.set_mailbox(mb.clone());
        *store.queue_owner.write() = Arc::downgrade(&queue);

        let src = store.create_session(Some("src".into()), "Src".into(), Backend::Claude, None, None, None, None).unwrap();
        let dst = store.create_session(Some("dst".into()), "Dst".into(), Backend::Claude, None, None, None, None).unwrap();
        let route = mb.create_route(&src.id, &dst.id, "dst", vec!["instruction".into()], false).unwrap();
        let pair_id = route["pair_id"].as_str().unwrap();

        let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let woken_cl = Arc::clone(&woken);
        mb.set_wake_launcher(Arc::new(move |_st, _sid, _rid, _p| {
            woken_cl.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }));

        // 1. Active wake registered without completion channel (`register_active_run`), then stopped via `stop_session_fenced`.
        let _ = mb.store_mailbox_envelope(&src.id, &dst.id, pair_id, "r1", "first", None).unwrap();
        let _ = mb.claim_coalesced_wake(&dst.id, "run_no_done_rx").unwrap().unwrap();
        let (cancel_tx, _cancel_rx) = tokio::sync::oneshot::channel();
        store.register_active_run(&dst.id, "run_no_done_rx", cancel_tx);
        let _ = queue.stop_session_fenced(&dst.id).await.unwrap();
        let state_after_stop: Option<String> = mb.db.read(|conn| {
            conn.query_row("SELECT state FROM chat_mailbox_wakes WHERE target_session_id=?1", [&dst.id], |r| r.get(0))
                .unwrap()
        });
        assert!(state_after_stop.is_none(), "stopping a non-completion active wake must clear admitted state");
        assert_eq!(mb.process_pending_wakes_once_async().await, 0, "pre-stop mail must stay suppressed");

        // Post-stop mail must wake cleanly.
        let _ = mb.store_mailbox_envelope(&src.id, &dst.id, pair_id, "r2", "after stop", None).unwrap();
        assert_eq!(mb.process_pending_wakes_once_async().await, 1);
        assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 2. Stale `'admitted'` row (idle session) cleared by `suppress_wakes_for_stop`, and subsequent mail still wakes.
        mb.suppress_wakes_for_stop(&dst.id);
        let state_after_stale_stop: Option<String> = mb.db.read(|conn| {
            conn.query_row("SELECT state FROM chat_mailbox_wakes WHERE target_session_id=?1", [&dst.id], |r| r.get(0))
                .unwrap()
        });
        assert!(state_after_stale_stop.is_none(), "suppress_wakes_for_stop must clear stale admitted state");
        let _ = mb.store_mailbox_envelope(&src.id, &dst.id, pair_id, "r3", "after second stop", None).unwrap();
        assert_eq!(mb.process_pending_wakes_once_async().await, 1);
        assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn duplicate_delivery_and_cancelled_mail_do_not_rewake_already_attempted_unread_mail() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(
            ServerStore::open(
                tmp.path().join("mb_dedup.sqlite3").to_str().unwrap(),
                "dedup".into(),
                "tok".into(),
            )
            .unwrap(),
        );
        let reg = Arc::new(AgentAuthorityRegistry::new(store.server_identity(), tmp.path()));
        let mb = CrossChatMailbox::open(store.clone(), reg, tmp.path().to_path_buf()).unwrap();
        let src = store.create_session(Some("src".into()), "Src".into(), Backend::Claude, None, None, None, None).unwrap();
        let dst = store.create_session(Some("dst".into()), "Dst".into(), Backend::Claude, None, None, None, None).unwrap();
        let route = mb.create_route(&src.id, &dst.id, "dst", vec!["instruction".into()], false).unwrap();
        let pair_id = route["pair_id"].as_str().unwrap();

        let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let woken_cl = Arc::clone(&woken);
        mb.set_wake_launcher(Arc::new(move |_st, _sid, _rid, _p| {
            woken_cl.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }));

        // Mail 1 arrives, wakes once, wake completes while Mail 1 stays unread.
        let m1 = mb.store_mailbox_envelope(&src.id, &dst.id, pair_id, "r1", "msg 1", None).unwrap();
        let m1_id = m1["message_id"].as_str().unwrap();
        assert_eq!(mb.process_pending_wakes_once_async().await, 1);
        let rid1: String = mb.db.read(|conn| {
            conn.query_row("SELECT run_id FROM chat_mailbox_wakes WHERE target_session_id=?1", [&dst.id], |r| r.get(0))
                .unwrap()
        });
        mb.complete_wake(&dst.id, &rid1);

        // Duplicate delivery notification for already-attempted Mail 1 must NOT re-wake.
        mb.notify_external_mail_wake_if_unread(&dst.id, m1_id);
        assert_eq!(mb.process_pending_wakes_once_async().await, 0);

        // Mail 2 arrives, then is cancelled before wake dispatches -> must NOT spuriously re-wake for Mail 1.
        let m2 = mb.store_mailbox_envelope(&src.id, &dst.id, pair_id, "r2", "msg 2 cancelled", None).unwrap();
        let m2_id = m2["message_id"].as_str().unwrap();
        let _ = mb.cancel_handoff_envelope(m2_id).unwrap();
        assert_eq!(mb.process_pending_wakes_once_async().await, 0);
        assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
