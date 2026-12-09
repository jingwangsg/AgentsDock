//! Cross-server mail relay, 5 client routes, 14 admin routes, 64 MiB streaming attachments
//! with SHA-256 verification, title/receipt sync, and backup-restore unread redelivery (`F-05`).

use crate::auth_middleware::{require_native_admin_control, ApiError};
use crate::store::ServerStore;
use crate::surfaces_folders::{check_auth, default_state_dir};
use crate::unified_db::UnifiedMetaDb;
use agentsdock_proto::{Backend, Event};
use anyhow::Result;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use futures_util::StreamExt;
use parking_lot::Mutex;
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use uuid::Uuid;

pub const MAX_CROSS_SERVER_ATTACHMENT_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_ATTACHMENT_SLOTS: usize = 16;
pub const OUTBOX_WAIT_MAX_SECS: f64 = 55.0;
pub const CROSS_SERVER_STATE_VERSION: i64 = 2;
const TITLE_OUTBOX_TTL_HOURS: i64 = 24;
const PEER_CACHE_TTL_SECS: u64 = 30;
const RECONCILE_INTERVAL_SECS: u64 = 30;

fn attachment_transfer_timeout(size_bytes: u64) -> Duration {
    Duration::from_secs(15u64.saturating_add(size_bytes / 32_768).min(3600))
}

fn outbox_backoff_secs(attempts: u32) -> f64 {
    (15u64.saturating_mul(1u64 << attempts.min(6))).min(600) as f64
}

fn check_local_session_cross_server_eligible(sess: &agentsdock_proto::Session) -> Result<(), ApiError> {
    if sess.archived {
        return Err(ApiError::detail(StatusCode::CONFLICT, "session is archived"));
    }
    if sess.extra.get("_fork_initializing").and_then(Value::as_bool) == Some(true) {
        return Err(ApiError::detail(StatusCode::CONFLICT, "session is still initializing"));
    }
    if sess.extra.get("_group_chat_internal").and_then(Value::as_bool) == Some(true) {
        return Err(ApiError::detail(StatusCode::CONFLICT, "internal group chat sessions cannot be paired"));
    }
    if sess.backend == Backend::OpenCode {
        return Err(ApiError::detail(StatusCode::CONFLICT, "opencode sessions do not support cross-server mail"));
    }
    Ok(())
}

fn parse_rfc3339_ms(raw: Option<&str>) -> i64 {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0)
}

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS cross_server_routes (
    route_id TEXT PRIMARY KEY, pair_id TEXT NOT NULL, session_id TEXT NOT NULL, alias TEXT NOT NULL,
    peer_server_identity TEXT NOT NULL, peer_server_name TEXT NOT NULL DEFAULT '',
    peer_session_id TEXT NOT NULL, peer_title TEXT NOT NULL, created_at TEXT NOT NULL,
    peer_archived INTEGER NOT NULL DEFAULT 0, UNIQUE(pair_id, session_id)
);
CREATE TABLE IF NOT EXISTS cross_server_outbox (
    id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK(kind IN ('mail','read','title')),
    pair_id TEXT NOT NULL, route_id TEXT NOT NULL, source_session_id TEXT NOT NULL,
    source_title TEXT NOT NULL DEFAULT '', source_run_id TEXT NOT NULL DEFAULT '',
    idempotency_key TEXT NOT NULL, target_server_identity TEXT NOT NULL,
    target_session_id TEXT NOT NULL, body TEXT NOT NULL, reply_to_message_id TEXT,
    message_id TEXT NOT NULL, created_at TEXT NOT NULL, next_attempt_at TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL CHECK(state IN ('pending','delivered','failed')),
    error TEXT, finished_at TEXT, read_at TEXT, attachments_json TEXT,
    UNIQUE(source_run_id, idempotency_key)
);
CREATE INDEX IF NOT EXISTS cross_server_outbox_due ON cross_server_outbox(state, next_attempt_at);
CREATE TABLE IF NOT EXISTS cross_server_pairs (
    pair_id TEXT PRIMARY KEY, a_server_identity TEXT NOT NULL, a_session_id TEXT NOT NULL, a_route_id TEXT NOT NULL,
    b_server_identity TEXT NOT NULL, b_session_id TEXT NOT NULL, b_route_id TEXT NOT NULL, created_at TEXT NOT NULL,
    UNIQUE(a_server_identity, a_session_id, b_server_identity, b_session_id)
);
CREATE TABLE IF NOT EXISTS cross_server_pending_uninstalls (
    pair_id TEXT NOT NULL, server_identity TEXT NOT NULL, created_at TEXT NOT NULL,
    PRIMARY KEY (pair_id, server_identity)
);
CREATE TABLE IF NOT EXISTS cross_server_inbox (
    message_id TEXT PRIMARY KEY, pair_id TEXT NOT NULL, source_server_identity TEXT NOT NULL,
    source_server_name TEXT NOT NULL DEFAULT '', source_session_id TEXT NOT NULL,
    target_session_id TEXT NOT NULL, body TEXT NOT NULL, attachments_json TEXT,
    read_at TEXT, excluded INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS cross_server_chat_creations (
    client_request_id TEXT PRIMARY KEY, server_identity TEXT NOT NULL, session_json TEXT NOT NULL, created_at TEXT NOT NULL
);
";

const CROSS_SERVER_MAIL_TABLES: &[&str] = &[
    "cross_server_routes",
    "cross_server_outbox",
    "cross_server_pairs",
    "cross_server_pending_uninstalls",
    "cross_server_inbox",
    "cross_server_chat_creations",
];

fn db_err(e: impl std::fmt::Display) -> ApiError { ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()) }
fn res_json(r: Result<Value, ApiError>) -> Response { match r { Ok(v) => (StatusCode::OK, Json(v)).into_response(), Err(e) => e.into_response() } }
fn new_id(prefix: &str) -> String { format!("{prefix}_{}", Uuid::new_v4().simple()) }

fn safe_segment(raw: &str) -> Result<String, ApiError> {
    if raw.is_empty() || raw.len() > 128 || !raw.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) || raw.contains("..") {
        return Err(ApiError::detail(StatusCode::BAD_REQUEST, "invalid identifier"));
    }
    Ok(raw.to_string())
}

pub struct RelaySupervisorHandle {
    running: Arc<AtomicBool>,
    wake: Arc<Notify>,
    ticks: Arc<AtomicU64>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl RelaySupervisorHandle {
    pub fn spawn(service: Arc<CrossServerMailService>, poll_interval: Duration) -> Self {
        let (tx, rx) = tokio::sync::broadcast::channel(1);
        drop(tx);
        Self::spawn_inner(service, poll_interval, Some(rx))
    }

    pub fn spawn_with_shutdown(
        service: Arc<CrossServerMailService>,
        poll_interval: Duration,
        shutdown_rx: tokio::sync::broadcast::Receiver<()>,
    ) -> Self {
        Self::spawn_inner(service, poll_interval, Some(shutdown_rx))
    }

    /// Spawns the event-driven QUIC-first cross-server mail relay task directly as a `JoinHandle<()>`
    /// owned by `RunningServer` (shuts down cleanly on `shutdown_rx`).
    pub fn spawn_task(
        service: Arc<CrossServerMailService>,
        poll_interval: Duration,
        mut shutdown_rx: tokio::sync::broadcast::Receiver<()>,
    ) -> tokio::task::JoinHandle<()> {
        let wake = service.relay_notify.clone();
        tokio::spawn(async move {
            loop {
                let _ = service.deliver_due_outbox_once().await;
                tokio::select! {
                    _ = shutdown_rx.recv() => break,
                    _ = wake.notified() => {}
                    _ = tokio::time::sleep(poll_interval) => {}
                }
            }
        })
    }

    fn spawn_inner(
        service: Arc<CrossServerMailService>,
        poll_interval: Duration,
        mut shutdown_rx: Option<tokio::sync::broadcast::Receiver<()>>,
    ) -> Self {
        let running = Arc::new(AtomicBool::new(true));
        let wake = service.relay_notify.clone();
        let ticks = Arc::new(AtomicU64::new(0));
        let (r_flag, w_flag, t_cnt) = (running.clone(), wake.clone(), ticks.clone());
        let handle = tokio::spawn(async move {
            while r_flag.load(Ordering::Acquire) {
                t_cnt.fetch_add(1, Ordering::AcqRel);
                let _ = service.deliver_due_outbox_once().await;
                if let Some(ref mut srx) = shutdown_rx {
                    tokio::select! {
                        res = srx.recv() => {
                            if res.is_ok() {
                                break;
                            }
                            shutdown_rx = None;
                        }
                        _ = w_flag.notified() => {}
                        _ = tokio::time::sleep(poll_interval) => {}
                    }
                } else {
                    tokio::select! {
                        _ = w_flag.notified() => {}
                        _ = tokio::time::sleep(poll_interval) => {}
                    }
                }
            }
        });
        Self { running, wake, ticks, task: Mutex::new(Some(handle)) }
    }

    pub fn wake(&self) { self.wake.notify_one(); }
    pub fn tick_count(&self) -> u64 { self.ticks.load(Ordering::Acquire) }

    pub fn shutdown(&self) {
        self.running.store(false, Ordering::Release);
        self.wake.notify_one();
        if let Some(h) = self.task.lock().take() { h.abort(); }
    }
}

impl Drop for RelaySupervisorHandle {
    fn drop(&mut self) { self.shutdown(); }
}

#[derive(Debug, Clone)]
pub struct RemotePeerInfo {
    pub server_identity: String,
    pub default_cwd: String,
    pub group_chats_supported: bool,
    pub cross_server_mail_supported: bool,
    pub attachments_supported: bool,
    pub probed_at: Instant,
}

#[derive(Debug, Clone)]
pub struct CrossServerRouteRow {
    pub route_id: String,
    pub pair_id: String,
    pub session_id: String,
    pub alias: String,
    pub peer_server_identity: String,
    pub peer_server_name: String,
    pub peer_session_id: String,
    pub peer_title: String,
    pub peer_archived: bool,
}

pub struct CrossServerMailService {
    store: Arc<ServerStore>,
    state_dir: PathBuf,
    db: Arc<UnifiedMetaDb>,
    pub outbox_notify: Arc<Notify>,
    // load-bearing: dedicated single-consumer Notify using notify_one() so wakeups triggered
    // while RelaySupervisorHandle is busy in deliver_due_outbox_once() are stored as a permit
    // instead of dropped by notify_waiters() (which serves multi-consumer HTTP long-pollers).
    relay_notify: Arc<Notify>,
    state_version: AtomicU64,
    remote_mgr: parking_lot::RwLock<Option<Arc<crate::remote_servers_api::RemoteServerManager>>>,
    mailbox: parking_lot::RwLock<Option<Arc<crate::mailbox_cross_chat::CrossChatMailbox>>>,
    peer_cache: parking_lot::RwLock<HashMap<String, RemotePeerInfo>>,
    peer_chats_cache: parking_lot::RwLock<HashMap<String, (Vec<Value>, Instant)>>,
    hub_skip_map: Mutex<HashMap<String, HashSet<String>>>,
    chat_create_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    last_reconcile_at: Mutex<Option<Instant>>,
    http: reqwest::Client,
}

impl CrossServerMailService {
    pub fn open(store: Arc<ServerStore>, state_dir: PathBuf) -> Result<Arc<Self>> {
        let db = UnifiedMetaDb::open_for_state_dir(&state_dir)?;
        db.init_subsystem_once("cross_server_mail", |conn| {
            conn.execute_batch(SCHEMA_SQL)?;
            for stmt in [
                "ALTER TABLE cross_server_outbox ADD COLUMN source_user_instruction TEXT",
                "ALTER TABLE cross_server_outbox ADD COLUMN source_user_delegation_action TEXT",
                "ALTER TABLE cross_server_chat_creations ADD COLUMN request_hash TEXT",
            ] {
                let _ = conn.execute(stmt, []);
            }
            Ok(())
        })?;
        db.migrate_legacy_file_once(
            "cross_server_mail",
            &state_dir.join("cross_server_mail.sqlite3"),
            CROSS_SERVER_MAIL_TABLES,
        )?;
        db.write(|conn| {
            for stmt in [
                "ALTER TABLE cross_server_outbox ADD COLUMN source_user_instruction TEXT",
                "ALTER TABLE cross_server_outbox ADD COLUMN source_user_delegation_action TEXT",
                "ALTER TABLE cross_server_chat_creations ADD COLUMN request_hash TEXT",
            ] {
                let _ = conn.execute(stmt, []);
            }
        });
        Ok(Arc::new(Self {
            store,
            state_dir,
            db,
            outbox_notify: Arc::new(Notify::new()),
            relay_notify: Arc::new(Notify::new()),
            state_version: AtomicU64::new(CROSS_SERVER_STATE_VERSION as u64),
            remote_mgr: parking_lot::RwLock::new(None),
            mailbox: parking_lot::RwLock::new(None),
            peer_cache: parking_lot::RwLock::new(HashMap::new()),
            peer_chats_cache: parking_lot::RwLock::new(HashMap::new()),
            hub_skip_map: Mutex::new(HashMap::new()),
            chat_create_locks: Mutex::new(HashMap::new()),
            last_reconcile_at: Mutex::new(None),
            http: reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
        }))
    }

    pub fn bump_state_version(&self) -> u64 {
        let next = self.state_version.fetch_add(1, Ordering::AcqRel) + 1;
        self.hub_skip_map.lock().clear();
        self.outbox_notify.notify_waiters();
        self.relay_notify.notify_one();
        next
    }

    pub fn current_state_version(&self) -> i64 {
        self.state_version.load(Ordering::Acquire) as i64
    }

    pub fn set_remote_manager(&self, mgr: Arc<crate::remote_servers_api::RemoteServerManager>) {
        *self.remote_mgr.write() = Some(mgr);
    }

    pub fn set_mailbox(&self, mailbox: Arc<crate::mailbox_cross_chat::CrossChatMailbox>) {
        *self.mailbox.write() = Some(mailbox);
    }

    pub fn from_store(store: Arc<ServerStore>) -> Result<Arc<Self>> {
        let dir = default_state_dir(&store);
        Self::open(store, dir)
    }

    pub fn unified_db(&self) -> &Arc<UnifiedMetaDb> { &self.db }

    fn attachment_path(&self, bucket: &str, id: &str, index: usize) -> Result<PathBuf, ApiError> {
        if index >= MAX_ATTACHMENT_SLOTS { return Err(ApiError::detail(StatusCode::NOT_FOUND, "attachment was not found")); }
        let clean_id = safe_segment(id)?;
        Ok(self.state_dir.join("cross_server_attachments").join(bucket).join(clean_id).join(format!("{index}.bin")))
    }

    pub fn cleanup_outbox_attachments(&self, item_id: &str) {
        if let Ok(clean) = safe_segment(item_id) {
            let _ = fs::remove_dir_all(self.state_dir.join("cross_server_attachments").join("outbox").join(clean));
        }
    }

    fn cleanup_inbox_attachments(&self, msg_id: &str) {
        if let Ok(clean) = safe_segment(msg_id) {
            let _ = fs::remove_dir_all(self.state_dir.join("cross_server_attachments").join("inbox").join(clean));
        }
    }

    pub fn stage_outbox_attachment_from_path(
        &self,
        item_id: &str,
        index: usize,
        source_path: &Path,
        max_bytes: u64,
    ) -> Result<(u64, String), ApiError> {
        let path = self.attachment_path("outbox", item_id, index)?;
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).map_err(db_err)?;
        }
        let mut src = File::open(source_path).map_err(|_| {
            ApiError::detail(StatusCode::NOT_FOUND, format!("attachment file not found: {}", source_path.display()))
        })?;
        let mut dst = File::create(&path).map_err(db_err)?;
        let (mut hasher, mut buf, mut total) = (Sha256::new(), [0u8; 64 * 1024], 0u64);
        loop {
            let n = src.read(&mut buf).map_err(db_err)?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > max_bytes.min(MAX_CROSS_SERVER_ATTACHMENT_BYTES) {
                let _ = fs::remove_file(&path);
                return Err(ApiError::detail(StatusCode::PAYLOAD_TOO_LARGE, "the attachment is too large"));
            }
            hasher.update(&buf[..n]);
            dst.write_all(&buf[..n]).map_err(db_err)?;
        }
        Ok((total, hex::encode(hasher.finalize())))
    }

    pub fn active_pair_ids_for_session(&self, session_id: &str) -> HashSet<String> {
        self.db.read(|conn| {
            let Ok(mut stmt) = conn.prepare("SELECT pair_id FROM cross_server_routes WHERE session_id=?1") else {
                return HashSet::new();
            };
            stmt.query_map([session_id], |r| r.get::<_, String>(0))
                .ok()
                .map(|rs| rs.filter_map(Result::ok).collect())
                .unwrap_or_default()
        })
    }

    pub fn mark_inbox_read(&self, message_id: &str, read_at: &str) {
        self.db.write(|conn| {
            let _ = conn.execute(
                "UPDATE cross_server_inbox SET read_at=COALESCE(read_at, ?1) WHERE message_id=?2",
                params![read_at, message_id],
            );
        });
    }

    pub fn mark_inbox_excluded(&self, message_id: &str) {
        self.db.write(|conn| {
            let _ = conn.execute(
                "UPDATE cross_server_inbox SET excluded=1 WHERE message_id=?1",
                [message_id],
            );
        });
    }

    pub fn has_available_inbox_message(&self, pair_id: &str, target_sid: &str, message_id: &str) -> bool {
        self.db.read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM cross_server_inbox WHERE message_id=?1 AND pair_id=?2 AND target_session_id=?3 AND excluded=0",
                params![message_id, pair_id, target_sid],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
                > 0
        })
    }

    pub fn find_outbox_by_idempotency(&self, source_run_id: &str, idempotency_key: &str) -> Option<Value> {
        self.db.read(|conn| {
            conn.query_row(
                "SELECT id,kind,pair_id,route_id,state,created_at,message_id FROM cross_server_outbox WHERE source_run_id=?1 AND idempotency_key=?2 LIMIT 1",
                params![source_run_id, idempotency_key],
                |r| {
                    let id: String = r.get(0)?;
                    let mid: String = r.get(6)?;
                    Ok(json!({
                        "id": id,
                        "message_id": mid,
                        "kind": r.get::<_, String>(1)?,
                        "pair_id": r.get::<_, String>(2)?,
                        "route_id": r.get::<_, String>(3)?,
                        "state": r.get::<_, String>(4)?,
                        "created_at": r.get::<_, String>(5)?,
                        "duplicate": true,
                    }))
                },
            )
            .optional()
            .unwrap_or(None)
        })
    }

    pub fn get_outbox_handoff(&self, message_id: &str) -> Option<Value> {
        self.db.read(|conn| {
            conn.query_row(
                "SELECT id,pair_id,source_session_id,target_server_identity,target_session_id,body,reply_to_message_id,state,read_at,attachments_json,created_at,finished_at \
                 FROM cross_server_outbox WHERE (id=?1 OR message_id=?1) AND kind='mail' LIMIT 1",
                [message_id],
                |r| {
                    let id: String = r.get(0)?;
                    let pair_id: String = r.get(1)?;
                    let src_sid: String = r.get(2)?;
                    let dst_srv: String = r.get(3)?;
                    let dst_sid: String = r.get(4)?;
                    let body: String = r.get(5)?;
                    let reply_to: Option<String> = r.get(6)?;
                    let state: String = r.get(7)?;
                    let read_at: Option<String> = r.get(8)?;
                    let att_j: Option<String> = r.get(9)?;
                    let created_at: String = r.get(10)?;
                    let finished_at: Option<String> = r.get(11)?;
                    let attachments: Value = att_j
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or_else(|| json!([]));
                    let inbox_state = if read_at.is_some() {
                        "read"
                    } else if state == "failed" {
                        "failed"
                    } else {
                        "unread"
                    };
                    Ok(json!({
                        "id": id,
                        "message_id": id,
                        "source_session_id": src_sid,
                        "target_session_id": format!("{dst_srv}/{dst_sid}"),
                        "conversation_id": pair_id,
                        "conversation_mode": "async_route_v1",
                        "kind": "instruction",
                        "delivery_mode": "mailbox",
                        "status": state,
                        "inbox_state": inbox_state,
                        "body": body,
                        "target_body": Value::Null,
                        "message_revision": 0,
                        "message_edited_by_user": false,
                        "reply_to_message_id": reply_to,
                        "attachments": attachments,
                        "created_at": created_at,
                        "updated_at": finished_at.unwrap_or(created_at),
                    }))
                },
            )
            .optional()
            .unwrap_or(None)
        })
    }

    pub fn on_session_archive_changed(&self, session_id: &str, archived: bool) {
        if archived {
            let now = Utc::now().to_rfc3339();
            self.db.write(|conn| {
                let _ = conn.execute(
                    "UPDATE cross_server_outbox SET state='failed', error='Source session was archived.', finished_at=?1 \
                     WHERE source_session_id=?2 AND kind='title' AND state='pending'",
                    params![now, session_id],
                );
            });
        }
        *self.last_reconcile_at.lock() = None;
        self.bump_state_version();
    }

    pub fn on_session_deleted(&self, session_id: &str) {
        let local_id = self.store.server_identity().to_string();
        let now = Utc::now().to_rfc3339();
        let failed_ids: Vec<String> = self.db.write(|conn| {
            let ids: Vec<String> = conn
                .prepare("SELECT id FROM cross_server_outbox WHERE source_session_id=?1 AND state='pending'")
                .ok()
                .and_then(|mut s| {
                    s.query_map([session_id], |r| r.get::<_, String>(0))
                        .ok()
                        .map(|rs| rs.filter_map(Result::ok).collect())
                })
                .unwrap_or_default();
            let _ = conn.execute(
                "UPDATE cross_server_outbox SET state='failed', error='Source session was deleted.', finished_at=?1 \
                 WHERE source_session_id=?2 AND state='pending'",
                params![now, session_id],
            );
            let _ = conn.execute(
                "UPDATE cross_server_inbox SET excluded=1 WHERE target_session_id=?1",
                [session_id],
            );
            let _ = conn.execute(
                "DELETE FROM cross_server_routes WHERE session_id=?1",
                [session_id],
            );
            let pairs: Vec<(String, String, String)> = conn
                .prepare(
                    "SELECT pair_id, a_server_identity, b_server_identity FROM cross_server_pairs \
                     WHERE (a_server_identity=?1 AND a_session_id=?2) OR (b_server_identity=?1 AND b_session_id=?2)",
                )
                .ok()
                .and_then(|mut s| {
                    s.query_map(params![&local_id, session_id], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                    })
                    .ok()
                    .map(|rs| rs.filter_map(Result::ok).collect())
                })
                .unwrap_or_default();
            for (pid, a_srv, b_srv) in pairs {
                let _ = conn.execute("DELETE FROM cross_server_pairs WHERE pair_id=?1", [&pid]);
                for peer_srv in [a_srv, b_srv] {
                    if peer_srv != local_id {
                        let _ = conn.execute(
                            "INSERT OR IGNORE INTO cross_server_pending_uninstalls (pair_id,server_identity,created_at) VALUES (?1,?2,?3)",
                            params![pid, peer_srv, now],
                        );
                    }
                }
            }
            ids
        });
        for id in failed_ids {
            self.cleanup_outbox_attachments(&id);
        }
        *self.last_reconcile_at.lock() = None;
        self.bump_state_version();
    }

    pub fn on_remote_deleted(&self, remote_id: &str) {
        let removed_info = self.peer_cache.write().remove(remote_id);
        self.peer_chats_cache.write().remove(remote_id);
        if let Some(info) = removed_info {
            let still_known = self
                .peer_cache
                .read()
                .values()
                .any(|v| v.server_identity == info.server_identity);
            if !still_known {
                let now = Utc::now().to_rfc3339();
                let failed_ids: Vec<String> = self.db.write(|conn| {
                    let ids: Vec<String> = conn
                        .prepare("SELECT id FROM cross_server_outbox WHERE target_server_identity=?1 AND state='pending'")
                        .ok()
                        .and_then(|mut s| {
                            s.query_map([&info.server_identity], |r| r.get::<_, String>(0))
                                .ok()
                                .map(|rs| rs.filter_map(Result::ok).collect())
                        })
                        .unwrap_or_default();
                    let _ = conn.execute(
                        "UPDATE cross_server_outbox SET state='failed', error='Remote server was removed.', finished_at=?1 \
                         WHERE target_server_identity=?2 AND state='pending'",
                        params![now, &info.server_identity],
                    );
                    let _ = conn.execute(
                        "DELETE FROM cross_server_routes WHERE peer_server_identity=?1",
                        [&info.server_identity],
                    );
                    let _ = conn.execute(
                        "DELETE FROM cross_server_pairs WHERE a_server_identity=?1 OR b_server_identity=?1",
                        [&info.server_identity],
                    );
                    let _ = conn.execute(
                        "DELETE FROM cross_server_pending_uninstalls WHERE server_identity=?1",
                        [&info.server_identity],
                    );
                    ids
                });
                for id in failed_ids {
                    self.cleanup_outbox_attachments(&id);
                }
            }
        }
        self.bump_state_version();
    }

    pub fn enqueue_outbox(&self, kind: &str, pair_id: &str, route_id: &str, source_sid: &str, target_srv: &str, target_sid: &str, body: &str, idempotency_key: Option<&str>, attachments: Option<Vec<Value>>) -> Result<Value, ApiError> {
        let src_title = self
            .store
            .get_session(source_sid)
            .ok()
            .flatten()
            .map(|s| s.title)
            .unwrap_or_default();
        self.enqueue_outbox_with_meta(
            kind,
            pair_id,
            route_id,
            source_sid,
            &src_title,
            "",
            target_srv,
            target_sid,
            body,
            idempotency_key,
            None,
            attachments,
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_outbox_with_meta(
        &self,
        kind: &str,
        pair_id: &str,
        route_id: &str,
        source_sid: &str,
        source_title: &str,
        source_run_id: &str,
        target_srv: &str,
        target_sid: &str,
        body: &str,
        idempotency_key: Option<&str>,
        reply_to_message_id: Option<&str>,
        attachments: Option<Vec<Value>>,
        source_user_instruction: Option<&str>,
        source_user_delegation_action: Option<&str>,
        preallocated_id: Option<&str>,
    ) -> Result<Value, ApiError> {
        if !matches!(kind, "mail" | "read" | "title") {
            return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid outbox kind"));
        }
        let now = Utc::now().to_rfc3339();
        let (id, msg_id) = match (kind, preallocated_id) {
            ("read", Some(receipt_mid)) => (new_id("receipt"), receipt_mid.to_string()),
            (_, Some(pre)) => (pre.to_string(), pre.to_string()),
            ("title", None) => {
                let id = new_id("title");
                (id.clone(), id)
            }
            ("read", None) => {
                let id = new_id("receipt");
                (id.clone(), id)
            }
            _ => {
                let id = new_id("handoff");
                (id.clone(), id)
            }
        };
        let ikey = idempotency_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id);
        let att_json = attachments
            .as_ref()
            .filter(|a| !a.is_empty())
            .map(|a| serde_json::to_string(a).unwrap_or_default());
        let read_at_col = (kind == "read").then(|| body.to_string());
        self.db.write(|conn| {
            if kind == "title" {
                let _ = conn.execute(
                    "UPDATE cross_server_outbox SET state='failed', error='replaced by a newer title', finished_at=?1 \
                     WHERE kind='title' AND route_id=?2 AND state='pending'",
                    params![now, route_id],
                );
            }
            conn.execute(
                "INSERT INTO cross_server_outbox \
                 (id,kind,pair_id,route_id,source_session_id,source_title,source_run_id,idempotency_key,target_server_identity,target_session_id,body,reply_to_message_id,message_id,created_at,next_attempt_at,state,read_at,attachments_json,source_user_instruction,source_user_delegation_action) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?14,'pending',?15,?16,?17,?18)",
                params![
                    id,
                    kind,
                    pair_id,
                    route_id,
                    source_sid,
                    source_title,
                    source_run_id,
                    ikey,
                    target_srv,
                    target_sid,
                    body,
                    reply_to_message_id,
                    msg_id,
                    now,
                    read_at_col,
                    att_json,
                    source_user_instruction,
                    source_user_delegation_action
                ],
            )
        }).map_err(db_err)?;
        self.outbox_notify.notify_waiters();
        self.relay_notify.notify_one();
        Ok(json!({
            "id": id,
            "message_id": msg_id,
            "kind": kind,
            "pair_id": pair_id,
            "route_id": route_id,
            "state": "pending",
            "created_at": now,
        }))
    }

    pub fn stage_outbox_attachment(&self, item_id: &str, index: usize, data: &[u8]) -> Result<String, ApiError> {
        if data.len() as u64 > MAX_CROSS_SERVER_ATTACHMENT_BYTES { return Err(ApiError::detail(StatusCode::PAYLOAD_TOO_LARGE, "the attachment is too large")); }
        let path = self.attachment_path("outbox", item_id, index)?;
        if let Some(p) = path.parent() { fs::create_dir_all(p).map_err(db_err)?; }
        fs::write(&path, data).map_err(db_err)?;
        Ok(hex::encode(Sha256::digest(data)))
    }

    fn due_outbox_from_db(db: &UnifiedMetaDb, limit: i64, with_attachments: bool, paired_here_only: bool) -> Vec<Value> {
        let now = Utc::now();
        let now_s = now.to_rfc3339();
        let title_cutoff = (now - ChronoDuration::hours(TITLE_OUTBOX_TTL_HOURS)).to_rfc3339();
        // Expire stale pending title sync items after 24h.
        db.write(|conn| {
            let _ = conn.execute(
                "UPDATE cross_server_outbox SET state='failed', error='title sync expired after 24h', finished_at=?1 \
                 WHERE kind='title' AND state='pending' AND created_at<?2",
                params![now_s, title_cutoff],
            );
        });
        db.read(|conn| {
            let att_clause = if with_attachments { "" } else { " AND attachments_json IS NULL" };
            let pair_clause = if paired_here_only {
                " AND pair_id IN (SELECT pair_id FROM cross_server_pairs)"
            } else {
                ""
            };
            let sql = format!(
                "SELECT id,kind,pair_id,route_id,source_session_id,source_title,source_run_id,idempotency_key,target_server_identity,target_session_id,body,reply_to_message_id,message_id,attempts,created_at,next_attempt_at,read_at,attachments_json,source_user_instruction,source_user_delegation_action \
                 FROM cross_server_outbox \
                 WHERE state='pending' AND next_attempt_at<=?1{att_clause}{pair_clause} \
                 ORDER BY next_attempt_at ASC, created_at ASC LIMIT ?2"
            );
            let Ok(mut stmt) = conn.prepare(&sql) else { return Vec::new(); };
            stmt.query_map(params![now_s, limit.clamp(1, 100)], |r| {
                let att: Value = r.get::<_, Option<String>>(17)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!([]));
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "kind": r.get::<_, String>(1)?,
                    "pair_id": r.get::<_, String>(2)?,
                    "route_id": r.get::<_, String>(3)?,
                    "source_session_id": r.get::<_, String>(4)?,
                    "source_title": r.get::<_, String>(5)?,
                    "source_run_id": r.get::<_, String>(6)?,
                    "idempotency_key": r.get::<_, String>(7)?,
                    "target_server_identity": r.get::<_, String>(8)?,
                    "target_session_id": r.get::<_, String>(9)?,
                    "body": r.get::<_, String>(10)?,
                    "reply_to_message_id": r.get::<_, Option<String>>(11)?,
                    "message_id": r.get::<_, String>(12)?,
                    "attempts": r.get::<_, i64>(13)?,
                    "created_at": r.get::<_, String>(14)?,
                    "next_attempt_at": r.get::<_, String>(15)?,
                    "read_at": r.get::<_, Option<String>>(16)?,
                    "attachments": att,
                    "source_user_instruction": r.get::<_, Option<String>>(18)?,
                    "source_user_delegation_action": r.get::<_, Option<String>>(19)?,
                }))
            }).ok().map(|rows| rows.filter_map(Result::ok).collect()).unwrap_or_default()
        })
    }

    pub fn due_outbox(&self, limit: i64, with_attachments: bool) -> Vec<Value> {
        Self::due_outbox_from_db(&self.db, limit, with_attachments, false)
    }

    pub fn wake_outbox(&self, target_srv: &str) -> usize {
        let now = Utc::now().to_rfc3339();
        self.hub_skip_map.lock().clear();
        let n = self.db.write(|conn| {
            conn.execute("UPDATE cross_server_outbox SET next_attempt_at=?1 WHERE state='pending' AND target_server_identity=?2 AND next_attempt_at>?1", params![now, target_srv]).unwrap_or(0)
        });
        if n > 0 {
            self.outbox_notify.notify_waiters();
            self.relay_notify.notify_one();
        }
        n
    }

    pub fn unconfirmed_delivered_mail(&self, target_srv: &str, pair_ids: Option<&[String]>) -> Vec<Value> {
        let rows: Vec<Value> = self.db.read(|conn| {
            let Ok(mut stmt) = conn.prepare(
                "SELECT id,pair_id,route_id,source_session_id,source_title,source_run_id,idempotency_key,target_session_id,body,reply_to_message_id,message_id,created_at,attachments_json,source_user_instruction,source_user_delegation_action \
                 FROM cross_server_outbox WHERE kind='mail' AND state='delivered' AND read_at IS NULL AND target_server_identity=?1 \
                 ORDER BY created_at ASC, id ASC LIMIT 500",
            ) else { return Vec::new(); };
            stmt.query_map([target_srv], |r| {
                let pid = r.get::<_, String>(1)?;
                let att: Value = r.get::<_, Option<String>>(12)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!([]));
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "pair_id": pid,
                    "route_id": r.get::<_, String>(2)?,
                    "source_session_id": r.get::<_, String>(3)?,
                    "source_title": r.get::<_, String>(4)?,
                    "source_run_id": r.get::<_, String>(5)?,
                    "idempotency_key": r.get::<_, String>(6)?,
                    "target_session_id": r.get::<_, String>(7)?,
                    "body": r.get::<_, String>(8)?,
                    "reply_to_message_id": r.get::<_, Option<String>>(9)?,
                    "message_id": r.get::<_, String>(10)?,
                    "created_at": r.get::<_, String>(11)?,
                    "attachments": att,
                    "source_user_instruction": r.get::<_, Option<String>>(13)?,
                    "source_user_delegation_action": r.get::<_, Option<String>>(14)?,
                }))
            }).ok().map(|rs| rs.filter_map(Result::ok).collect()).unwrap_or_default()
        });
        match pair_ids {
            Some(filter) => rows.into_iter().filter(|item| filter.iter().any(|p| item["pair_id"].as_str() == Some(p.as_str()))).collect(),
            None => rows,
        }
    }

    pub fn inspect_inbox(&self, message_ids: &[String]) -> Value {
        self.db.read(|conn| {
            let mut out = serde_json::Map::new();
            for mid in message_ids {
                let row = conn.query_row("SELECT read_at, excluded FROM cross_server_inbox WHERE message_id=?1", [mid], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?))).optional().unwrap_or(None);
                let entry = match row {
                    Some((read_at, excl)) => json!({ "present": true, "read_at": if excl != 0 { Value::Null } else { json!(read_at) }, "excluded": excl != 0 }),
                    None => json!({ "present": false, "read_at": Value::Null, "excluded": false }),
                };
                out.insert(mid.clone(), entry);
            }
            Value::Object(out)
        })
    }

    pub fn record_outbox_result(&self, item_id: &str, state: &str, error: Option<&str>, retry_after: f64) -> Result<(), ApiError> {
        self.record_outbox_result_with_hub(item_id, state, error, retry_after, None)
    }

    pub fn record_outbox_result_with_hub(
        &self,
        item_id: &str,
        state: &str,
        error: Option<&str>,
        retry_after: f64,
        hub: Option<&str>,
    ) -> Result<(), ApiError> {
        // Python hub skip semantics: when `hub` is passed with `state == "pending"`, record the
        // item in the per-hub skip map without incrementing SQLite attempts or persisting an error.
        if state == "pending" {
            if let Some(hub_id) = hub.map(str::trim).filter(|s| !s.is_empty()) {
                self.hub_skip_map
                    .lock()
                    .entry(hub_id.to_string())
                    .or_default()
                    .insert(item_id.to_string());
                return Ok(());
            }
        }
        let meta = self.db.write(|conn| {
            let row: Option<(String, String, String, String, String, String, String, String, String)> = conn
                .query_row(
                    "SELECT state, kind, pair_id, route_id, source_session_id, target_server_identity, target_session_id, body, message_id \
                     FROM cross_server_outbox WHERE id=?1",
                    [item_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                        ))
                    },
                )
                .optional()
                .map_err(db_err)?;
            let Some((cur_state, kind, pair_id, route_id, src_sid, dst_srv, dst_sid, body, msg_id)) = row else {
                return Ok::<_, ApiError>(None);
            };
            if cur_state != "pending" {
                return Ok(None);
            }
            let now = Utc::now();
            match state {
                "pending" => {
                    let due = (now + ChronoDuration::milliseconds((retry_after.max(0.0) * 1000.0) as i64)).to_rfc3339();
                    conn.execute(
                        "UPDATE cross_server_outbox SET attempts=attempts+1, next_attempt_at=?1, error=?2 WHERE id=?3",
                        params![due, error, item_id],
                    )
                    .map_err(db_err)?;
                    Ok(None)
                }
                "delivered" => {
                    conn.execute(
                        "UPDATE cross_server_outbox SET state='delivered', error=?1, finished_at=?2 WHERE id=?3",
                        params![error, now.to_rfc3339(), item_id],
                    )
                    .map_err(db_err)?;
                    if kind == "title" {
                        let _ = conn.execute(
                            "UPDATE cross_server_routes SET peer_title=?1 WHERE route_id=?2",
                            params![body, route_id],
                        );
                    }
                    Ok(None)
                }
                "failed" => {
                    conn.execute(
                        "UPDATE cross_server_outbox SET state='failed', error=?1, finished_at=?2 WHERE id=?3",
                        params![error, now.to_rfc3339(), item_id],
                    )
                    .map_err(db_err)?;
                    Ok(Some((kind, pair_id, src_sid, dst_srv, dst_sid, msg_id)))
                }
                _ => Err(ApiError::detail(StatusCode::BAD_REQUEST, "Invalid outbox result")),
            }
        })?;
        if let Some((kind, pair_id, src_sid, dst_srv, dst_sid, msg_id)) = meta {
            self.cleanup_outbox_attachments(item_id);
            if kind == "mail" {
                let extra = BTreeMap::from([
                    ("cross_chat_envelope_id".into(), json!(msg_id)),
                    ("message_id".into(), json!(msg_id)),
                    ("conversation_id".into(), json!(pair_id)),
                    ("conversation_mode".into(), json!("async_route_v1")),
                    ("inbox_state".into(), json!("failed")),
                    ("target_server_identity".into(), json!(dst_srv)),
                    ("error".into(), json!(error.unwrap_or("delivery failed"))),
                ]);
                let _ = self.store.append_event(
                    &src_sid,
                    Event {
                        event_type: "chat_conversation_message_failed".into(),
                        message: Some(error.unwrap_or("Cross-server mail delivery failed.").to_string()),
                        source_session_id: Some(src_sid.clone()),
                        target_session_id: Some(format!("{dst_srv}/{dst_sid}")),
                        handoff_id: Some(msg_id),
                        handoff_status: Some("failed".into()),
                        delivery_mode: Some("mailbox".into()),
                        extra,
                        ..Default::default()
                    },
                    4096,
                );
            }
        }
        Ok(())
    }

    pub fn deliver_inbox(&self, msg_id: &str, pair_id: &str, src_srv: &str, src_name: &str, src_sid: &str, dst_sid: &str, body: &str, attachments: Option<&[Value]>) -> Result<(), ApiError> {
        self.deliver_inbox_full(
            msg_id,
            pair_id,
            src_srv,
            src_name,
            src_sid,
            None,
            dst_sid,
            body,
            None,
            attachments,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn deliver_inbox_full(
        &self,
        msg_id: &str,
        pair_id: &str,
        src_srv: &str,
        src_name: &str,
        src_sid: &str,
        source_title_opt: Option<&str>,
        dst_sid: &str,
        body: &str,
        reply_to: Option<&str>,
        attachments: Option<&[Value]>,
        source_user_instruction: Option<&str>,
        source_user_delegation_action: Option<&str>,
    ) -> Result<(), ApiError> {
        let Some(dst_sess) = self.store.get_session(dst_sid).map_err(db_err)? else {
            return Err(ApiError::detail(StatusCode::NOT_FOUND, "target session not found"));
        };
        check_local_session_cross_server_eligible(&dst_sess)?;
        // load-bearing: return 409 CONFLICT (not 403) on missing route so Python Hub `_reconcile_pair`
        // treats this as a `Refused` signal and heals any missing route half.
        let route_peer_title: Option<String> = self.db.read(|conn| {
            conn.query_row(
                "SELECT peer_title FROM cross_server_routes \
                 WHERE pair_id=?1 AND session_id=?2 AND peer_server_identity=?3 AND peer_session_id=?4",
                params![pair_id, dst_sid, src_srv, src_sid],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)
        })?;
        let Some(route_peer_title) = route_peer_title else {
            return Err(ApiError::detail(
                StatusCode::CONFLICT,
                "no matching cross-server route is installed for this pair",
            ));
        };
        // Verify staged inbox attachments (503 Service Unavailable when missing so hubs re-upload).
        let mut staged_paths: Vec<(PathBuf, Option<String>, Option<String>)> = Vec::new();
        if let Some(atts) = attachments {
            for (idx, att) in atts.iter().enumerate() {
                let path = self.attachment_path("inbox", msg_id, idx)?;
                let meta = fs::metadata(&path).map_err(|_| {
                    ApiError::detail(StatusCode::SERVICE_UNAVAILABLE, "missing uploaded attachment")
                })?;
                if let Some(expected_size) = att.get("size").and_then(Value::as_u64) {
                    if meta.len() != expected_size {
                        return Err(ApiError::detail(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            "attachment size mismatch",
                        ));
                    }
                }
                if let Some(expected_sha) = att.get("sha256").and_then(Value::as_str) {
                    let mut f = File::open(&path).map_err(|_| {
                        ApiError::detail(StatusCode::SERVICE_UNAVAILABLE, "missing uploaded attachment")
                    })?;
                    let (mut hasher, mut buf) = (Sha256::new(), [0u8; 64 * 1024]);
                    loop {
                        let n = f.read(&mut buf).map_err(db_err)?;
                        if n == 0 {
                            break;
                        }
                        hasher.update(&buf[..n]);
                    }
                    let actual = hex::encode(hasher.finalize());
                    if !actual.eq_ignore_ascii_case(expected_sha) {
                        return Err(ApiError::detail(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            "attachment sha256 mismatch",
                        ));
                    }
                }
                let fname = att
                    .get("filename")
                    .or_else(|| att.get("name"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let ctype = att
                    .get("content_type")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                staged_paths.push((path, fname, ctype));
            }
        }
        // Check if already inserted before copying attachments into destination session files.
        let already_present = self.db.read(|conn| {
            conn.query_row(
                "SELECT 1 FROM cross_server_inbox WHERE message_id=?1",
                [msg_id],
                |_| Ok(()),
            )
            .optional()
            .unwrap_or(None)
            .is_some()
        });
        let mut copied_atts: Vec<Value> = Vec::new();
        if !already_present && !staged_paths.is_empty() {
            let files_store = crate::files_api::FilesStore::new(self.store.clone(), self.state_dir.clone());
            for (src_path, fname, ctype) in &staged_paths {
                match files_store.store_mailbox_attachment(
                    dst_sid,
                    src_path,
                    fname.as_deref(),
                    ctype.as_deref(),
                    MAX_CROSS_SERVER_ATTACHMENT_BYTES,
                ) {
                    Ok(meta) => {
                        copied_atts.push(json!({
                            "file_id": meta.id,
                            "filename": meta.name,
                            "content_type": meta.mime_type,
                            "size": meta.size,
                            "sha256": meta.sha256,
                            "path": meta.path,
                        }));
                    }
                    Err((st, msg)) => {
                        for a in &copied_atts {
                            if let Some(fid) = a.get("file_id").and_then(Value::as_str) {
                                files_store.remove_session_file(dst_sid, fid);
                            }
                        }
                        return Err(ApiError::detail(st, msg));
                    }
                }
            }
        }
        let stored_atts_slice: Option<&[Value]> = if !copied_atts.is_empty() {
            Some(copied_atts.as_slice())
        } else {
            attachments.filter(|a| !a.is_empty())
        };
        let att_json = stored_atts_slice.map(|a| serde_json::to_string(a).unwrap_or_default());
        let inserted: usize = self.db.write(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO cross_server_inbox (message_id,pair_id,source_server_identity,source_server_name,source_session_id,target_session_id,body,attachments_json,created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![msg_id, pair_id, src_srv, src_name, src_sid, dst_sid, body, att_json, Utc::now().to_rfc3339()],
            )
        }).map_err(db_err)?;
        if !staged_paths.is_empty() {
            self.cleanup_inbox_attachments(msg_id);
        }
        if let Some(mb) = self.mailbox.read().clone() {
            if inserted > 0 {
                let src_title = source_title_opt
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        let t = route_peer_title.trim();
                        (!t.is_empty()).then_some(t)
                    })
                    .unwrap_or(src_sid);
                let _ = mb.record_cross_server_inbox_message_full(
                    msg_id,
                    pair_id,
                    src_srv,
                    src_name,
                    src_sid,
                    src_title,
                    dst_sid,
                    body,
                    reply_to,
                    stored_atts_slice,
                    source_user_instruction,
                    source_user_delegation_action,
                );
            } else {
                // Only wake on duplicate delivery if this message is still unread and not excluded.
                mb.notify_external_mail_wake_if_unread(dst_sid, msg_id);
            }
        }
        Ok(())
    }

    pub fn accept_receipt(&self, message_id: &str, read_at: &str) -> Result<(), ApiError> {
        let effective_read_at = if read_at.trim().is_empty() {
            Utc::now().to_rfc3339()
        } else {
            read_at.trim().to_string()
        };
        let meta = self.db.write(|conn| {
            let row: Option<(String, String, String, String, String, Option<String>)> = conn
                .query_row(
                    "SELECT id, pair_id, source_session_id, target_server_identity, target_session_id, read_at \
                     FROM cross_server_outbox WHERE (id=?1 OR message_id=?1) AND kind='mail' LIMIT 1",
                    [message_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .optional()
                .map_err(db_err)?;
            let Some((item_id, pair_id, src_sid, dst_srv, dst_sid, prev_read)) = row else {
                return Err(ApiError::detail(
                    StatusCode::NOT_FOUND,
                    "No message with this id was sent from this server",
                ));
            };
            conn.execute(
                "UPDATE cross_server_outbox SET read_at=COALESCE(read_at,?1) WHERE id=?2 AND kind='mail'",
                params![effective_read_at, item_id],
            )
            .map_err(db_err)?;
            Ok((item_id, pair_id, src_sid, dst_srv, dst_sid, prev_read.is_none()))
        })?;
        let (item_id, pair_id, src_sid, dst_srv, dst_sid, newly_read) = meta;
        self.cleanup_outbox_attachments(&item_id);
        if newly_read {
            let extra = BTreeMap::from([
                ("cross_chat_envelope_id".into(), json!(message_id)),
                ("message_id".into(), json!(message_id)),
                ("conversation_id".into(), json!(pair_id)),
                ("conversation_mode".into(), json!("async_route_v1")),
                ("inbox_state".into(), json!("read")),
                ("read_at".into(), json!(effective_read_at)),
                ("target_server_identity".into(), json!(dst_srv)),
            ]);
            let _ = self.store.append_event(
                &src_sid,
                Event {
                    event_type: "chat_conversation_message_read".into(),
                    source_session_id: Some(src_sid.clone()),
                    target_session_id: Some(format!("{dst_srv}/{dst_sid}")),
                    handoff_id: Some(message_id.to_string()),
                    handoff_status: Some("read".into()),
                    delivery_mode: Some("mailbox".into()),
                    extra,
                    ..Default::default()
                },
                4096,
            );
        }
        Ok(())
    }

    pub fn accept_title(&self, session_id: &str, title: &str, route_id: Option<&str>) -> Result<(), ApiError> {
        self.accept_title_checked(session_id, title, route_id, None, None, None)
    }

    pub fn accept_title_checked(
        &self,
        session_id: &str,
        title: &str,
        route_id: Option<&str>,
        pair_id: Option<&str>,
        source_server_identity: Option<&str>,
        source_session_id: Option<&str>,
    ) -> Result<(), ApiError> {
        let Some(clean) = crate::session_titles::clean_agent_title(title) else {
            return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "empty title"));
        };
        let Some(sess) = self.store.get_session(session_id).map_err(db_err)? else {
            return Err(ApiError::detail(StatusCode::NOT_FOUND, "session not found"));
        };
        if sess.archived {
            return Err(ApiError::detail(StatusCode::CONFLICT, "target session is archived"));
        }
        if let (Some(pid), Some(src_srv), Some(src_sid)) = (pair_id, source_server_identity, source_session_id) {
            let authorized = self.db.read(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM cross_server_routes \
                     WHERE pair_id=?1 AND session_id=?2 AND peer_server_identity=?3 AND peer_session_id=?4",
                    params![pid, session_id, src_srv, src_sid],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                    > 0
            });
            if !authorized {
                return Err(ApiError::detail(
                    StatusCode::CONFLICT,
                    "no matching cross-server route is installed for this title update",
                ));
            }
        }
        let (stored, _) = self.store.adopt_agent_title(session_id, &clean)?;
        if let Some(rid) = route_id {
            self.db.write(|conn| {
                let _ = conn.execute("UPDATE cross_server_routes SET peer_title=?1 WHERE route_id=?2", params![stored, rid]);
            });
        }
        Ok(())
    }

    pub fn install_route(&self, route_id: &str, pair_id: &str, session_id: &str, peer_srv: &str, peer_name: &str, peer_sid: &str, peer_title: &str, peer_archived: bool) -> Result<(), ApiError> {
        let Some(sess) = self.store.get_session(session_id).map_err(db_err)? else {
            return Err(ApiError::detail(StatusCode::NOT_FOUND, "session not found"));
        };
        let changed = self.db.write(|conn| {
            if let Some(existing) = conn.query_row("SELECT route_id FROM cross_server_routes WHERE pair_id=?1 AND session_id=?2", params![pair_id, session_id], |r| r.get::<_, String>(0)).optional().map_err(db_err)? {
                if existing != route_id { return Err(ApiError::detail(StatusCode::CONFLICT, "This chat already has another route for the pair")); }
                conn.execute("UPDATE cross_server_routes SET peer_title=?1, peer_server_name=?2, peer_archived=?3 WHERE route_id=?4", params![peer_title, peer_name, i64::from(peer_archived), route_id]).map_err(db_err)?;
                return Ok(true);
            }
            check_local_session_cross_server_eligible(&sess)?;
            let used: HashSet<String> = conn
                .prepare("SELECT alias FROM cross_server_routes WHERE session_id=?1")
                .map_err(db_err)?
                .query_map([session_id], |r| r.get::<_, String>(0))
                .map_err(db_err)?
                .filter_map(Result::ok)
                .collect();
            let mut idx = 1usize;
            let alias = loop {
                let cand = format!("remote{idx}");
                if !used.contains(&cand) {
                    break cand;
                }
                idx += 1;
            };
            conn.execute("INSERT INTO cross_server_routes (route_id,pair_id,session_id,alias,peer_server_identity,peer_server_name,peer_session_id,peer_title,created_at,peer_archived) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)", params![route_id, pair_id, session_id, alias, peer_srv, peer_name, peer_sid, peer_title, Utc::now().to_rfc3339(), i64::from(peer_archived)]).map_err(db_err)?;
            Ok(true)
        })?;
        if changed {
            self.bump_state_version();
        }
        Ok(())
    }

    pub fn uninstall_pair_routes(&self, pair_id: &str) {
        let failed_ids: Vec<String> = self.db.write(|conn| {
            let ids: Vec<String> = conn
                .prepare("SELECT id FROM cross_server_outbox WHERE pair_id=?1 AND state='pending'")
                .ok()
                .and_then(|mut s| {
                    s.query_map([pair_id], |r| r.get::<_, String>(0))
                        .ok()
                        .map(|rs| rs.filter_map(Result::ok).collect())
                })
                .unwrap_or_default();
            let _ = conn.execute("DELETE FROM cross_server_routes WHERE pair_id=?1", [pair_id]);
            let _ = conn.execute("UPDATE cross_server_outbox SET state='failed', error='This chat pair was removed.', finished_at=?1 WHERE pair_id=?2 AND state='pending'", params![Utc::now().to_rfc3339(), pair_id]);
            ids
        });
        for id in failed_ids {
            self.cleanup_outbox_attachments(&id);
        }
        self.bump_state_version();
    }

    pub fn list_session_routes(&self, session_id: &str) -> Vec<Value> {
        self.db.read(|conn| {
            let Ok(mut stmt) = conn.prepare(
                "SELECT route_id,pair_id,alias,peer_server_identity,peer_server_name,peer_session_id,peer_title,peer_archived FROM cross_server_routes WHERE session_id=?1 ORDER BY created_at ASC",
            ) else {
                return Vec::new();
            };
            stmt.query_map([session_id], |r| {
                let peer_name: String = r.get(4)?;
                let peer_archived = r.get::<_, i64>(7).unwrap_or(0) != 0;
                Ok(json!({
                    "route_id": r.get::<_, String>(0)?,
                    "pair_id": r.get::<_, String>(1)?,
                    "alias": r.get::<_, String>(2)?,
                    "target_server_identity": r.get::<_, String>(3)?,
                    "server": if peer_name.trim().is_empty() { "hub" } else { peer_name.as_str() },
                    "target_session_id": r.get::<_, String>(5)?,
                    "title": r.get::<_, String>(6)?,
                    "target_kind": "cross_server",
                    "backend": "unknown",
                    "allowed_actions": ["instruction"],
                    "available": !peer_archived,
                    "reason": if peer_archived { Value::String("target chat is archived".into()) } else { Value::Null },
                    "mode": "async_route_v1",
                }))
            })
            .ok()
            .map(|rs| rs.filter_map(Result::ok).collect())
            .unwrap_or_default()
        })
    }

    pub fn find_route_by_id(&self, session_id: &str, route_id: &str) -> Option<CrossServerRouteRow> {
        self.db.read(|conn| {
            conn.query_row(
                "SELECT route_id,pair_id,session_id,alias,peer_server_identity,peer_server_name,peer_session_id,peer_title,peer_archived FROM cross_server_routes WHERE session_id=?1 AND route_id=?2",
                params![session_id, route_id],
                |r| {
                    Ok(CrossServerRouteRow {
                        route_id: r.get(0)?,
                        pair_id: r.get(1)?,
                        session_id: r.get(2)?,
                        alias: r.get(3)?,
                        peer_server_identity: r.get(4)?,
                        peer_server_name: r.get(5)?,
                        peer_session_id: r.get(6)?,
                        peer_title: r.get(7)?,
                        peer_archived: r.get::<_, i64>(8).unwrap_or(0) != 0,
                    })
                },
            )
            .optional()
            .unwrap_or(None)
        })
    }

    pub fn find_route_by_peer(
        &self,
        session_id: &str,
        peer_server_identity: Option<&str>,
        peer_session_id: &str,
    ) -> Option<CrossServerRouteRow> {
        self.db.read(|conn| {
            let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<CrossServerRouteRow> {
                Ok(CrossServerRouteRow {
                    route_id: r.get(0)?,
                    pair_id: r.get(1)?,
                    session_id: r.get(2)?,
                    alias: r.get(3)?,
                    peer_server_identity: r.get(4)?,
                    peer_server_name: r.get(5)?,
                    peer_session_id: r.get(6)?,
                    peer_title: r.get(7)?,
                    peer_archived: r.get::<_, i64>(8).unwrap_or(0) != 0,
                })
            };
            if let Some(srv) = peer_server_identity.filter(|s| !s.trim().is_empty()) {
                conn.query_row(
                    "SELECT route_id,pair_id,session_id,alias,peer_server_identity,peer_server_name,peer_session_id,peer_title,peer_archived FROM cross_server_routes WHERE session_id=?1 AND peer_server_identity=?2 AND peer_session_id=?3",
                    params![session_id, srv, peer_session_id],
                    map_row,
                )
                .optional()
                .unwrap_or(None)
            } else {
                conn.query_row(
                    "SELECT route_id,pair_id,session_id,alias,peer_server_identity,peer_server_name,peer_session_id,peer_title,peer_archived FROM cross_server_routes WHERE session_id=?1 AND peer_session_id=?2 LIMIT 1",
                    params![session_id, peer_session_id],
                    map_row,
                )
                .optional()
                .unwrap_or(None)
            }
        })
    }

    fn remote_http_request_inner<'a>(
        &'a self,
        remote_mgr: &'a crate::remote_servers_api::RemoteServerManager,
        remote: &'a crate::remote_servers_api::RemoteServerRecord,
        method: &'a str,
        path_and_query: &'a str,
        body: Option<Vec<u8>>,
        timeout: Duration,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(u16, Vec<u8>), (bool, ApiError)>> + Send + 'a>> {
        Box::pin(async move {
        let quic_target = remote.quic_federation_target();
        let base_http = remote_mgr.target_base_http(remote);
        if let Some(ref qt) = quic_target {
            let mut headers = vec![("x-agentsdock-token".to_string(), remote.token.clone())];
            if body.is_some() {
                headers.push(("content-type".to_string(), "application/json".to_string()));
            }
            if let Ok(resp) = crate::federation_quic::FederationQuicPool::global()
                .proxy_http_with_timeout(
                    qt,
                    crate::federation_quic::FedHttpRequest {
                        auth_token: remote.token.clone(),
                        method: method.to_string(),
                        path_and_query: path_and_query.to_string(),
                        headers,
                        priority: agentsdock_proto::Priority::P2Metadata as u8,
                        body: body.clone().unwrap_or_default(),
                    },
                    timeout,
                )
                .await
            {
                return Ok((resp.status, resp.body));
            }
        }
        let parsed_method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|e| (false, ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())))?;
        let mut req = self
            .http
            .request(parsed_method, format!("{base_http}{path_and_query}"))
            .header("X-AgentsDock-Token", &remote.token)
            .timeout(timeout);
        if let Some(bytes) = body {
            req = req.header("Content-Type", "application/json").body(bytes);
        }
        let resp = req.send().await.map_err(|e| {
            let is_timeout = e.is_timeout();
            let status = if is_timeout { StatusCode::GATEWAY_TIMEOUT } else { StatusCode::BAD_GATEWAY };
            (is_timeout, ApiError::detail(status, format!("remote request failed: {e}")))
        })?;
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.map_err(|e| {
            let is_timeout = e.is_timeout();
            let st = if is_timeout { StatusCode::GATEWAY_TIMEOUT } else { StatusCode::BAD_GATEWAY };
            (is_timeout, ApiError::detail(st, format!("remote body failed: {e}")))
        })?;
        Ok((status, bytes.to_vec()))
        })
    }

    async fn remote_http_request(
        &self,
        remote_mgr: &crate::remote_servers_api::RemoteServerManager,
        remote: &crate::remote_servers_api::RemoteServerRecord,
        method: &str,
        path_and_query: &str,
        body: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<(u16, Vec<u8>), ApiError> {
        self.remote_http_request_inner(remote_mgr, remote, method, path_and_query, body, timeout)
            .await
            .map_err(|(_, e)| e)
    }

    async fn probe_remote_health(
        &self,
        remote_mgr: &crate::remote_servers_api::RemoteServerManager,
        remote: &crate::remote_servers_api::RemoteServerRecord,
    ) -> Option<RemotePeerInfo> {
        let (status, body) = match self
            .remote_http_request_inner(remote_mgr, remote, "GET", "/api/health", None, Duration::from_secs(3))
            .await
        {
            Ok(v) => v,
            Err((true, _)) => {
                // Read timeout on a known-live remote: preserve cached peer info (up to 5m) so slow
                // remotes do not vanish from the `@` picker, whereas connection refused drops immediately.
                return self
                    .peer_cache
                    .read()
                    .get(&remote.id)
                    .filter(|info| info.probed_at.elapsed() < Duration::from_secs(300))
                    .cloned();
            }
            Err((false, _)) => {
                self.peer_cache.write().remove(&remote.id);
                return None;
            }
        };
        if status != 200 {
            self.peer_cache.write().remove(&remote.id);
            return None;
        }
        let parsed: Value = serde_json::from_slice(&body).ok()?;
        let server_identity = parsed
            .get("server_identity")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?
            .to_string();
        // Reject self-identity spoofing and duplicate identities across distinct live remotes.
        if server_identity == self.store.server_identity() {
            tracing::warn!(remote_id = %remote.id, "Ignoring remote claiming hub's own server_identity");
            self.peer_cache.write().remove(&remote.id);
            return None;
        }
        {
            let cache = self.peer_cache.read();
            if cache
                .iter()
                .any(|(rid, info)| rid != &remote.id && info.server_identity == server_identity && info.probed_at.elapsed() < Duration::from_secs(120))
            {
                tracing::warn!(remote_id = %remote.id, %server_identity, "Ignoring remote with duplicate server_identity");
                return None;
            }
        }
        let default_cwd = parsed
            .get("default_cwd")
            .and_then(Value::as_str)
            .or_else(|| parsed.get("cwd").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        let caps = parsed.get("capabilities");
        let group_chats_supported = caps
            .and_then(|c| c.get("group_chats_v1"))
            .and_then(|g| g.get("available"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let csm_cap = caps.and_then(|c| c.get("cross_server_mail_v1"));
        let cross_server_mail_supported = csm_cap
            .and_then(|m| m.get("available"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let attachments_supported = cross_server_mail_supported
            && csm_cap
                .and_then(|m| m.get("attachments"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
        let info = RemotePeerInfo {
            server_identity,
            default_cwd,
            group_chats_supported,
            cross_server_mail_supported,
            attachments_supported,
            probed_at: Instant::now(),
        };
        self.peer_cache.write().insert(remote.id.clone(), info.clone());
        Some(info)
    }

    pub async fn resolve_remote_by_identity(
        &self,
        identity: &str,
    ) -> Option<(crate::remote_servers_api::RemoteServerRecord, RemotePeerInfo)> {
        let target = identity.trim();
        if target.is_empty() {
            return None;
        }
        let remote_mgr = self.remote_mgr.read().clone()?;
        let records = remote_mgr.list_records();
        {
            let cache = self.peer_cache.read();
            for rec in &records {
                if let Some(info) = cache.get(&rec.id) {
                    if info.server_identity == target
                        && info.probed_at.elapsed() <= Duration::from_secs(PEER_CACHE_TTL_SECS)
                    {
                        return Some((rec.clone(), info.clone()));
                    }
                }
            }
        }
        let to_probe: Vec<_> = {
            let cache = self.peer_cache.read();
            records
                .iter()
                .filter(|r| {
                    cache
                        .get(&r.id)
                        .is_none_or(|info| info.probed_at.elapsed() > Duration::from_secs(PEER_CACHE_TTL_SECS))
                })
                .cloned()
                .collect()
        };
        if !to_probe.is_empty() {
            let probed = futures_util::future::join_all(to_probe.iter().map(|rec| {
                let mgr = remote_mgr.clone();
                let r = rec.clone();
                async move { (r.clone(), self.probe_remote_health(&mgr, &r).await) }
            }))
            .await;
            for (rec, info_opt) in probed {
                if let Some(info) = info_opt {
                    if info.server_identity == target {
                        return Some((rec, info));
                    }
                }
            }
        }
        // Fallback to any matching recently-cached entry if probe was skipped above.
        let cache = self.peer_cache.read();
        for rec in &records {
            if let Some(info) = cache.get(&rec.id) {
                if info.server_identity == target {
                    return Some((rec.clone(), info.clone()));
                }
            }
        }
        None
    }

    async fn describe_endpoint_session(&self, server_identity: &str, session_id: &str) -> Result<(String, String), ApiError> {
        if server_identity == self.store.server_identity() {
            let sess = self
                .store
                .get_session(session_id)
                .map_err(db_err)?
                .ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "session not found"))?;
            check_local_session_cross_server_eligible(&sess)?;
            let title = if sess.title.trim().is_empty() { "Untitled".to_string() } else { sess.title };
            return Ok((String::new(), title));
        }
        let Some(remote_mgr) = self.remote_mgr.read().clone() else {
            return Err(ApiError::detail(StatusCode::CONFLICT, "that server is unreachable or does not support cross-server mail"));
        };
        let Some((remote, info)) = self.resolve_remote_by_identity(server_identity).await else {
            return Err(ApiError::detail(StatusCode::BAD_GATEWAY, "that server is unreachable or does not support cross-server mail"));
        };
        if !info.cross_server_mail_supported {
            return Err(ApiError::detail(StatusCode::CONFLICT, "that server does not support cross-server mail"));
        }
        let (status, body) = self
            .remote_http_request(
                &remote_mgr,
                &remote,
                "GET",
                &format!("/api/admin/cross-server/sessions/{session_id}"),
                None,
                Duration::from_secs(6),
            )
            .await?;
        if !(200..300).contains(&status) {
            let detail = serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|v| v.get("detail").and_then(Value::as_str).map(ToString::to_string))
                .unwrap_or_else(|| format!("HTTP {status}"));
            let mapped = if matches!(status, 404 | 409 | 422) { StatusCode::CONFLICT } else { StatusCode::BAD_GATEWAY };
            return Err(ApiError::detail(mapped, detail));
        }
        let parsed: Value = serde_json::from_slice(&body)
            .map_err(|e| ApiError::detail(StatusCode::BAD_GATEWAY, e.to_string()))?;
        if parsed.get("archived").and_then(Value::as_bool) == Some(true) {
            return Err(ApiError::detail(StatusCode::CONFLICT, "session is archived"));
        }
        let title = parsed
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Untitled")
            .to_string();
        Ok((remote.name, title))
    }

    async fn install_endpoint_route(
        &self,
        server_identity: &str,
        route_id: &str,
        pair_id: &str,
        session_id: &str,
        peer_server_identity: &str,
        peer_server_name: &str,
        peer_session_id: &str,
        peer_title: &str,
    ) -> Result<(), ApiError> {
        self.install_endpoint_route_with_archived(
            server_identity,
            route_id,
            pair_id,
            session_id,
            peer_server_identity,
            peer_server_name,
            peer_session_id,
            peer_title,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn install_endpoint_route_with_archived(
        &self,
        server_identity: &str,
        route_id: &str,
        pair_id: &str,
        session_id: &str,
        peer_server_identity: &str,
        peer_server_name: &str,
        peer_session_id: &str,
        peer_title: &str,
        peer_archived: bool,
    ) -> Result<(), ApiError> {
        if server_identity == self.store.server_identity() {
            return self.install_route(
                route_id,
                pair_id,
                session_id,
                peer_server_identity,
                peer_server_name,
                peer_session_id,
                peer_title,
                peer_archived,
            );
        }
        let Some(remote_mgr) = self.remote_mgr.read().clone() else {
            return Err(ApiError::detail(StatusCode::CONFLICT, "that server is unreachable or does not support cross-server mail"));
        };
        let Some((remote, _)) = self.resolve_remote_by_identity(server_identity).await else {
            return Err(ApiError::detail(StatusCode::BAD_GATEWAY, "that server is unreachable or does not support cross-server mail"));
        };
        let payload = json!({
            "route_id": route_id,
            "pair_id": pair_id,
            "session_id": session_id,
            "peer_server_identity": peer_server_identity,
            "peer_server_name": peer_server_name,
            "peer_session_id": peer_session_id,
            "peer_title": peer_title,
            "peer_archived": peer_archived,
        });
        let bytes = serde_json::to_vec(&payload).map_err(db_err)?;
        let (status, body) = self
            .remote_http_request(
                &remote_mgr,
                &remote,
                "POST",
                "/api/admin/cross-server/routes",
                Some(bytes),
                Duration::from_secs(6),
            )
            .await?;
        if !(200..300).contains(&status) {
            let detail = serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|v| v.get("detail").and_then(Value::as_str).map(ToString::to_string))
                .unwrap_or_else(|| format!("HTTP {status}"));
            let mapped = if matches!(status, 404 | 409 | 422) { StatusCode::CONFLICT } else { StatusCode::BAD_GATEWAY };
            return Err(ApiError::detail(mapped, detail));
        }
        Ok(())
    }

    async fn uninstall_endpoint_pair(&self, server_identity: &str, pair_id: &str) -> Result<(), ApiError> {
        if server_identity == self.store.server_identity() {
            self.uninstall_pair_routes(pair_id);
            return Ok(());
        }
        let Some(remote_mgr) = self.remote_mgr.read().clone() else {
            return Err(ApiError::detail(StatusCode::BAD_GATEWAY, "remote manager unavailable"));
        };
        let Some((remote, _)) = self.resolve_remote_by_identity(server_identity).await else {
            return Err(ApiError::detail(StatusCode::BAD_GATEWAY, "remote unreachable"));
        };
        let (status, _) = self
            .remote_http_request(
                &remote_mgr,
                &remote,
                "DELETE",
                &format!("/api/admin/cross-server/pairs/{pair_id}"),
                None,
                Duration::from_secs(5),
            )
            .await?;
        if (200..300).contains(&status) || status == 404 {
            Ok(())
        } else {
            Err(ApiError::detail(StatusCode::BAD_GATEWAY, format!("remote uninstall HTTP {status}")))
        }
    }

    /// Delivers a cross-server mail payload over the pooled QUIC mTLS `MuxTunnel` when the peer
    /// advertises ADK2 QUIC, falling back transparently to plain HTTP for legacy Python Hubs.
    pub fn deliver_via_federation<'a>(
        &'a self,
        quic_target: Option<&'a crate::federation_quic::QuicFederationTarget>,
        http_url: &'a str,
        remote_token: &'a str,
        payload: &'a Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(u16, Vec<u8>), ApiError>> + Send + 'a>> {
        Box::pin(async move {
        let body = serde_json::to_vec(payload).map_err(|e| ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("x-agentsdock-token".to_string(), remote_token.to_string()),
        ];
        crate::federation_quic::FederationQuicPool::global()
            .post_json_or_http(quic_target, http_url, &headers, &body)
            .await
            .map_err(|e| ApiError::detail(StatusCode::BAD_GATEWAY, format!("cross-server delivery failed: {e}")))
        })
    }

    /// Relays a binary attachment over the pooled QUIC `FedBlobRelay` stream with SHA-256 verification.
    pub async fn relay_attachment_via_quic(
        &self,
        quic_target: &crate::federation_quic::QuicFederationTarget,
        auth_token: &str,
        bytes: &[u8],
        mime_type: Option<&str>,
    ) -> Result<String, ApiError> {
        crate::federation_quic::FederationQuicPool::global()
            .relay_blob(quic_target, auth_token, bytes, mime_type)
            .await
            .map_err(|e| ApiError::detail(StatusCode::BAD_GATEWAY, format!("cross-server blob relay failed: {e}")))
    }

    fn upload_attachment_to_remote<'a>(
        &'a self,
        remote_mgr: &'a crate::remote_servers_api::RemoteServerManager,
        remote: &'a crate::remote_servers_api::RemoteServerRecord,
        msg_id: &'a str,
        idx: usize,
        bytes: Vec<u8>,
        expected_sha: Option<&'a str>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), (bool, String)>> + Send + 'a>> {
        Box::pin(async move {
        let timeout = attachment_transfer_timeout(bytes.len() as u64);
        let att_path = format!("/api/admin/cross-server/inbox/{msg_id}/attachments/{idx}");
        let base_http = remote_mgr.target_base_http(remote);
        if let Some(qt) = remote.quic_federation_target() {
            let mut headers = vec![
                ("content-type".into(), "application/octet-stream".into()),
                ("x-agentsdock-token".into(), remote.token.clone()),
            ];
            if let Some(sha) = expected_sha {
                headers.push(("x-agentsdock-sha256".into(), sha.to_string()));
            }
            if let Ok(resp) = crate::federation_quic::FederationQuicPool::global()
                .proxy_http_with_timeout(
                    &qt,
                    crate::federation_quic::FedHttpRequest {
                        auth_token: remote.token.clone(),
                        method: "PUT".into(),
                        path_and_query: att_path.clone(),
                        headers,
                        priority: agentsdock_proto::Priority::P4BackgroundBulk as u8,
                        body: bytes.clone(),
                    },
                    timeout,
                )
                .await
            {
                if (200..300).contains(&resp.status) {
                    return Ok(());
                }
                if matches!(resp.status, 400 | 413 | 422) {
                    return Err((true, format!("attachment rejected ({})", resp.status)));
                }
            }
            // Fall through to HTTP PUT fallback when QUIC upload fails or times out.
        }
        let mut req = self
            .http
            .put(format!("{base_http}{att_path}"))
            .header("X-AgentsDock-Token", &remote.token)
            .header("Content-Type", "application/octet-stream")
            .timeout(timeout)
            .body(bytes);
        if let Some(sha) = expected_sha {
            req = req.header("X-AgentsDock-Sha256", sha);
        }
        match req.send().await {
            Ok(r) if r.status().is_success() => Ok(()),
            Ok(r) if matches!(r.status().as_u16(), 400 | 413 | 422) => {
                Err((true, format!("attachment rejected ({})", r.status().as_u16())))
            }
            Ok(r) => Err((false, format!("attachment upload error ({})", r.status().as_u16()))),
            Err(e) => Err((false, format!("attachment upload failed: {e}"))),
        }
        })
    }

    async fn drain_pending_uninstalls_once(&self) -> usize {
        let rows: Vec<(String, String)> = self.db.read(|conn| {
            let Ok(mut stmt) = conn.prepare("SELECT pair_id, server_identity FROM cross_server_pending_uninstalls LIMIT 32") else {
                return Vec::new();
            };
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .ok()
                .map(|rs| rs.filter_map(Result::ok).collect())
                .unwrap_or_default()
        });
        let mut drained = 0usize;
        for (pair_id, srv_id) in rows {
            if self.uninstall_endpoint_pair(&srv_id, &pair_id).await.is_ok() {
                self.db.write(|conn| {
                    let _ = conn.execute(
                        "DELETE FROM cross_server_pending_uninstalls WHERE pair_id=?1 AND server_identity=?2",
                        params![pair_id, srv_id],
                    );
                });
                drained += 1;
            }
        }
        drained
    }

    async fn inspect_endpoint_pairs(
        &self,
        remote_mgr: &crate::remote_servers_api::RemoteServerManager,
        server_identity: &str,
        entries: &[(String, String)],
    ) -> Option<HashMap<String, Value>> {
        if entries.is_empty() {
            return Some(HashMap::new());
        }
        if server_identity == self.store.server_identity() {
            let mut map = HashMap::new();
            self.db.read(|conn| {
                for (pair_id, sid) in entries {
                    map.insert(pair_id.clone(), self.build_inspect_pair_entry(conn, pair_id, sid));
                }
            });
            return Some(map);
        }
        let (remote, info) = self.resolve_remote_by_identity(server_identity).await?;
        if !info.cross_server_mail_supported {
            return None;
        }
        let payload = json!({
            "entries": entries.iter().map(|(pid, sid)| json!({ "pair_id": pid, "session_id": sid })).collect::<Vec<_>>(),
        });
        let bytes = serde_json::to_vec(&payload).ok()?;
        let (status, body) = self
            .remote_http_request(
                remote_mgr,
                &remote,
                "POST",
                "/api/admin/cross-server/inspect",
                Some(bytes),
                Duration::from_secs(5),
            )
            .await
            .ok()?;
        if !(200..300).contains(&status) {
            return None;
        }
        let parsed: Value = serde_json::from_slice(&body).ok()?;
        let mut out = HashMap::new();
        if let Some(obj) = parsed.get("pairs").and_then(Value::as_object) {
            for (k, v) in obj {
                out.insert(k.clone(), v.clone());
            }
        }
        Some(out)
    }

    fn build_inspect_pair_entry(&self, conn: &rusqlite::Connection, pair_id: &str, session_id: &str) -> Value {
        let (session_state, title) = match self.store.get_session(session_id).ok().flatten() {
            None => ("missing", String::new()),
            Some(s) if s.archived => ("archived", s.title),
            Some(s) => ("active", s.title),
        };
        let route_row: Option<(i64, String, String)> = conn
            .query_row(
                "SELECT peer_archived, peer_title, peer_server_name FROM cross_server_routes WHERE pair_id=?1 AND session_id=?2",
                params![pair_id, session_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .unwrap_or(None);
        match route_row {
            Some((pa, pt, psn)) => json!({
                "session_state": session_state,
                "has_route": true,
                "peer_archived": pa != 0,
                "supports_peer_archived": true,
                "peer_title": pt,
                "peer_server_name": psn,
                "title": title,
            }),
            None => json!({
                "session_state": session_state,
                "has_route": false,
                "peer_archived": false,
                "supports_peer_archived": true,
                "peer_title": "",
                "peer_server_name": "",
                "title": title,
            }),
        }
    }

    async fn reconcile_pairs_once(
        &self,
        remote_mgr: &crate::remote_servers_api::RemoteServerManager,
    ) {
        {
            let mut last = self.last_reconcile_at.lock();
            if last.is_some_and(|t| t.elapsed() < Duration::from_secs(RECONCILE_INTERVAL_SECS)) {
                return;
            }
            *last = Some(Instant::now());
        }
        let pairs: Vec<(String, String, String, String, String, String, String)> = self.db.read(|conn| {
            let Ok(mut stmt) = conn.prepare(
                "SELECT pair_id,a_server_identity,a_session_id,a_route_id,b_server_identity,b_session_id,b_route_id FROM cross_server_pairs",
            ) else {
                return Vec::new();
            };
            stmt.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
            })
            .ok()
            .map(|rs| rs.filter_map(Result::ok).collect())
            .unwrap_or_default()
        });
        if pairs.is_empty() {
            return;
        }
        let mut by_server: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for (pid, a_srv, a_sid, _, b_srv, b_sid, _) in &pairs {
            by_server.entry(a_srv.clone()).or_default().push((pid.clone(), a_sid.clone()));
            by_server.entry(b_srv.clone()).or_default().push((pid.clone(), b_sid.clone()));
        }
        let mut inspections: HashMap<String, HashMap<String, Value>> = HashMap::new();
        for (srv, entries) in &by_server {
            if let Some(map) = self.inspect_endpoint_pairs(remote_mgr, srv, entries).await {
                inspections.insert(srv.clone(), map);
            }
        }
        let local_id = self.store.server_identity();
        let remote_names: HashMap<String, String> = {
            let cache = self.peer_cache.read();
            remote_mgr
                .list_records()
                .into_iter()
                .filter_map(|r| cache.get(&r.id).map(|i| (i.server_identity.clone(), r.name)))
                .collect()
        };
        for (pid, a_srv, a_sid, a_rid, b_srv, b_sid, b_rid) in pairs {
            let (Some(a_map), Some(b_map)) = (inspections.get(&a_srv), inspections.get(&b_srv)) else {
                continue;
            };
            let (Some(a_info), Some(b_info)) = (a_map.get(&pid), b_map.get(&pid)) else {
                continue;
            };
            let a_state = a_info["session_state"].as_str().unwrap_or("active");
            let b_state = b_info["session_state"].as_str().unwrap_or("active");
            if a_state == "missing" || b_state == "missing" {
                self.db.write(|conn| {
                    let _ = conn.execute("DELETE FROM cross_server_pairs WHERE pair_id=?1", [&pid]);
                });
                let now = Utc::now().to_rfc3339();
                for srv in [&a_srv, &b_srv] {
                    if self.uninstall_endpoint_pair(srv, &pid).await.is_err() {
                        self.db.write(|conn| {
                            let _ = conn.execute(
                                "INSERT OR IGNORE INTO cross_server_pending_uninstalls (pair_id,server_identity,created_at) VALUES (?1,?2,?3)",
                                params![pid, srv, now],
                            );
                        });
                    }
                }
                continue;
            }
            let a_archived = a_state == "archived";
            let b_archived = b_state == "archived";
            let a_title = a_info["title"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or("Untitled");
            let b_title = b_info["title"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or("Untitled");
            let a_srv_name = if a_srv == local_id { "" } else { remote_names.get(&a_srv).map(String::as_str).unwrap_or("") };
            let b_srv_name = if b_srv == local_id { "" } else { remote_names.get(&b_srv).map(String::as_str).unwrap_or("") };
            // Propagate peer_archived or heal missing route half on A.
            let a_has_route = a_info["has_route"].as_bool().unwrap_or(false);
            let a_peer_arch = a_info["peer_archived"].as_bool().unwrap_or(false);
            if !a_has_route || a_peer_arch != b_archived {
                let peer_title = a_info["peer_title"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or(b_title);
                let _ = self
                    .install_endpoint_route_with_archived(
                        &a_srv, &a_rid, &pid, &a_sid, &b_srv, b_srv_name, &b_sid, peer_title, b_archived,
                    )
                    .await;
            }
            // Propagate peer_archived or heal missing route half on B.
            let b_has_route = b_info["has_route"].as_bool().unwrap_or(false);
            let b_peer_arch = b_info["peer_archived"].as_bool().unwrap_or(false);
            if !b_has_route || b_peer_arch != a_archived {
                let peer_title = b_info["peer_title"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or(a_title);
                let _ = self
                    .install_endpoint_route_with_archived(
                        &b_srv, &b_rid, &pid, &b_sid, &a_srv, a_srv_name, &a_sid, peer_title, a_archived,
                    )
                    .await;
            }
        }
    }

    /// Actively pushes due outbox entries from the hub AND relays due outbox entries from
    /// reachable remotes (local -> remote, remote -> local, and remote -> remote).
    pub fn deliver_due_outbox_once(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>> {
        Box::pin(async move {
            let Some(remote_mgr) = self.remote_mgr.read().clone() else {
                return 0;
            };
            // Suspend local relay while delegated to an upstream hub.
            if remote_mgr.delegated_hub_record().is_some() {
                return 0;
            }
            let _ = Box::pin(self.drain_pending_uninstalls_once()).await;
            Box::pin(self.reconcile_pairs_once(&remote_mgr)).await;
            let local_sent = Box::pin(self.relay_local_outbox_once(&remote_mgr)).await;
            let remote_sent = Box::pin(self.relay_remote_outboxes_once(&remote_mgr)).await;
            local_sent + remote_sent
        })
    }

    async fn relay_local_outbox_once(
        &self,
        remote_mgr: &crate::remote_servers_api::RemoteServerManager,
    ) -> usize {
        let mut delivered = 0usize;

        // 1. Drain this hub's own local outbox to remote targets (scoped to pairs owned here).
        let db = self.db.clone();
        let items = tokio::task::spawn_blocking(move || Self::due_outbox_from_db(&db, 20, true, true))
            .await
            .unwrap_or_default();
        for item in items {
            let item_id = item["id"].as_str().unwrap_or("").to_string();
            let kind = item["kind"].as_str().unwrap_or("mail");
            let target_srv = item["target_server_identity"].as_str().unwrap_or("");
            let attempts = item["attempts"].as_i64().unwrap_or(0).max(0) as u32;
            let Some((remote, info)) = self.resolve_remote_by_identity(target_srv).await else {
                let backoff = outbox_backoff_secs(attempts);
                let _ = self.record_outbox_result(&item_id, "pending", Some("target server unreachable"), backoff);
                continue;
            };
            let quic_target = remote.quic_federation_target();
            let base_http = remote_mgr.target_base_http(&remote);
            let msg_id = item["message_id"].as_str().unwrap_or(&item_id);

            // Upload any staged binary attachments before delivering the mail envelope.
            let atts_arr = item["attachments"].as_array().cloned().unwrap_or_default();
            if !atts_arr.is_empty() && !info.attachments_supported {
                let _ = self.record_outbox_result(
                    &item_id,
                    "failed",
                    Some("target server does not support cross-server attachments"),
                    0.0,
                );
                continue;
            }
            let mut att_err: Option<(bool, String)> = None;
            for (idx, att) in atts_arr.iter().enumerate() {
                let path = match self.attachment_path("outbox", &item_id, idx) {
                    Ok(p) => p,
                    Err(e) => {
                        att_err = Some((true, format!("{e:?}")));
                        break;
                    }
                };
                let bytes = match fs::read(&path) {
                    Ok(b) => b,
                    Err(_) => {
                        att_err = Some((true, "staged local outbox attachment file is missing".into()));
                        break;
                    }
                };
                let sha = att.get("sha256").and_then(Value::as_str);
                if let Err(e) = self
                    .upload_attachment_to_remote(remote_mgr, &remote, msg_id, idx, bytes, sha)
                    .await
                {
                    att_err = Some(e);
                    break;
                }
            }
            if let Some((permanent, msg)) = att_err {
                if permanent {
                    let _ = self.record_outbox_result(&item_id, "failed", Some(&msg), 0.0);
                } else {
                    let backoff = outbox_backoff_secs(attempts);
                    let _ = self.record_outbox_result(&item_id, "pending", Some(&msg), backoff);
                }
                continue;
            }

            let src_run = item["source_run_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("run_cross_server");
            let ikey = item["idempotency_key"]
                .as_str()
                .map(str::trim)
                .filter(|s| s.len() >= 8)
                .unwrap_or(msg_id);
            let (path, payload) = match kind {
                "read" => {
                    let preserved_read_at = item["read_at"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| item["body"].as_str().filter(|s| !s.trim().is_empty()))
                        .or_else(|| item["created_at"].as_str().filter(|s| !s.trim().is_empty()))
                        .unwrap_or("");
                    (
                        "/api/admin/cross-server/receipts",
                        json!({
                            "message_id": msg_id,
                            "read_at": preserved_read_at,
                        }),
                    )
                }
                "title" => (
                    "/api/admin/cross-server/titles",
                    json!({
                        "pair_id": item["pair_id"],
                        "source_server_identity": self.store.server_identity(),
                        "source_session_id": item["source_session_id"],
                        "target_session_id": item["target_session_id"],
                        "title": item["body"],
                    }),
                ),
                _ => (
                    "/api/admin/cross-server/inbox",
                    json!({
                        "message_id": msg_id,
                        "pair_id": item["pair_id"],
                        "source_server_identity": self.store.server_identity(),
                        "source_server_name": "",
                        "source_session_id": item["source_session_id"],
                        "source_title": item["source_title"],
                        "source_run_id": src_run,
                        "idempotency_key": ikey,
                        "target_session_id": item["target_session_id"],
                        "body": item["body"],
                        "reply_to_message_id": item["reply_to_message_id"],
                        "attachments": item["attachments"],
                        "source_user_instruction": item["source_user_instruction"],
                        "source_user_delegation_action": item["source_user_delegation_action"],
                    }),
                ),
            };
            let url = format!("{base_http}{path}");
            match self
                .deliver_via_federation(quic_target.as_ref(), &url, &remote.token, &payload)
                .await
            {
                Ok((status, _)) if (200..300).contains(&status) => {
                    let _ = self.record_outbox_result(&item_id, "delivered", None, 0.0);
                    delivered += 1;
                }
                Ok((status, body)) if (400..500).contains(&status) && !matches!(status, 401 | 408 | 429) => {
                    let msg = format!("peer rejected ({status}): {}", String::from_utf8_lossy(&body));
                    let _ = self.record_outbox_result(&item_id, "failed", Some(&msg), 0.0);
                }
                Ok((status, body)) => {
                    let backoff = outbox_backoff_secs(attempts);
                    let msg = format!("peer temporary error ({status}): {}", String::from_utf8_lossy(&body));
                    let _ = self.record_outbox_result(&item_id, "pending", Some(&msg), backoff);
                }
                Err(e) => {
                    let backoff = outbox_backoff_secs(attempts);
                    let _ = self.record_outbox_result(&item_id, "pending", Some(&format!("{e:?}")), backoff);
                }
            }
        }
        delivered
    }

    async fn relay_single_remote_outbox(
        &self,
        remote_mgr: &crate::remote_servers_api::RemoteServerManager,
        remote: crate::remote_servers_api::RemoteServerRecord,
        local_id: String,
    ) -> usize {
        let mut delivered = 0usize;
        let cached = self.peer_cache.read().get(&remote.id).cloned();
        let peer_info = match cached {
            Some(info) if info.probed_at.elapsed() <= Duration::from_secs(PEER_CACHE_TTL_SECS) => info,
            _ => match self.probe_remote_health(remote_mgr, &remote).await {
                Some(info) => info,
                None => return 0,
            },
        };
        if !peer_info.cross_server_mail_supported {
            return 0;
        }
        let src_srv = peer_info.server_identity.clone();
        let outbox_path = format!("/api/admin/cross-server/outbox?wait=0&attachments=true&hub={local_id}");
        let Ok((200, body)) = self
            .remote_http_request(remote_mgr, &remote, "GET", &outbox_path, None, Duration::from_secs(4))
            .await
        else {
            return 0;
        };
        let Ok(parsed) = serde_json::from_slice::<Value>(&body) else { return 0; };
        // Verify server_identity matches the probed remote identity before relaying anything.
        if parsed
            .get("server_identity")
            .and_then(Value::as_str)
            .is_some_and(|sid| !sid.trim().is_empty() && sid.trim() != src_srv)
        {
            tracing::warn!(remote_id = %remote.id, expected = %src_srv, "Remote outbox server_identity mismatch; skipping");
            self.peer_cache.write().remove(&remote.id);
            return 0;
        }
        let Some(rem_items) = parsed.get("items").and_then(Value::as_array) else { return 0; };
        for item in rem_items {
            let item_id = item["id"].as_str().unwrap_or("");
            let pair_id = item["pair_id"].as_str().unwrap_or("");
            let src_sid = item["source_session_id"].as_str().unwrap_or("");
            let kind = item["kind"].as_str().unwrap_or("mail");
            let msg_id = item["message_id"].as_str().unwrap_or(item_id);
            let body_str = item["body"].as_str().unwrap_or("");
            let attempts = item["attempts"].as_i64().unwrap_or(0).max(0) as u32;
            if item_id.is_empty() || pair_id.is_empty() {
                continue;
            }
            let dest: Option<(String, String)> = self.db.read(|conn| {
                conn.query_row(
                    "SELECT a_server_identity,a_session_id,b_server_identity,b_session_id FROM cross_server_pairs WHERE pair_id=?1",
                    [pair_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)),
                )
                .optional()
                .unwrap_or(None)
                .and_then(|(a_srv, a_sid, b_srv, b_sid)| {
                    if a_srv == src_srv && (src_sid.is_empty() || a_sid == src_sid) {
                        Some((b_srv, b_sid))
                    } else if b_srv == src_srv && (src_sid.is_empty() || b_sid == src_sid) {
                        Some((a_srv, a_sid))
                    } else {
                        None
                    }
                })
            });
            let Some((dst_srv, dst_sid)) = dest else {
                // Unknown pair to this hub: report skip with `"hub": local_id` per protocol.
                let skip_payload = json!({ "state": "pending", "error": "", "retry_after": 0.0, "hub": local_id });
                if let Ok(bytes) = serde_json::to_vec(&skip_payload) {
                    let _ = self
                        .remote_http_request(
                            remote_mgr,
                            &remote,
                            "POST",
                            &format!("/api/admin/cross-server/outbox/{item_id}/result"),
                            Some(bytes),
                            Duration::from_secs(4),
                        )
                        .await;
                }
                continue;
            };
            let classify_api_err = |e: ApiError| -> (bool, String) {
                let permanent = matches!(
                    e.status,
                    StatusCode::BAD_REQUEST
                        | StatusCode::NOT_FOUND
                        | StatusCode::CONFLICT
                        | StatusCode::PAYLOAD_TOO_LARGE
                        | StatusCode::UNPROCESSABLE_ENTITY
                );
                (permanent, format!("{e:?}"))
            };
            let preserved_read_at = item["read_at"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| (!body_str.trim().is_empty()).then_some(body_str))
                .or_else(|| item["created_at"].as_str().filter(|s| !s.trim().is_empty()))
                .unwrap_or("");
            let deliver_res: Result<(), (bool, String)> = if dst_srv == local_id {
                match kind {
                    "read" => self.accept_receipt(msg_id, preserved_read_at).map_err(classify_api_err),
                    "title" => self
                        .accept_title_checked(&dst_sid, body_str, None, Some(pair_id), Some(&src_srv), Some(src_sid))
                        .map_err(classify_api_err),
                    _ => {
                        let atts = item.get("attachments").and_then(Value::as_array).cloned();
                        let mut att_err = None;
                        if let Some(ref arr) = atts {
                            for (idx, att) in arr.iter().enumerate() {
                                let att_size = att.get("size").and_then(Value::as_u64).unwrap_or(0);
                                let get_path = format!("/api/admin/cross-server/outbox/{item_id}/attachments/{idx}");
                                match self
                                    .remote_http_request(
                                        remote_mgr,
                                        &remote,
                                        "GET",
                                        &get_path,
                                        None,
                                        attachment_transfer_timeout(att_size),
                                    )
                                    .await
                                {
                                    Ok((200, bytes)) => {
                                        if let Ok(dst_path) = self.attachment_path("inbox", msg_id, idx) {
                                            if let Some(p) = dst_path.parent() {
                                                let _ = fs::create_dir_all(p);
                                            }
                                            if let Err(e) = fs::write(&dst_path, &bytes) {
                                                att_err = Some((false, e.to_string()));
                                                break;
                                            }
                                        }
                                    }
                                    Ok((404, _)) => {
                                        att_err = Some((true, "source attachment missing".into()));
                                        break;
                                    }
                                    _ => {
                                        att_err = Some((false, "attachment download failed".into()));
                                        break;
                                    }
                                }
                            }
                        }
                        if let Some(e) = att_err {
                            Err(e)
                        } else {
                            self.deliver_inbox_full(
                                msg_id,
                                pair_id,
                                &src_srv,
                                &remote.name,
                                src_sid,
                                item["source_title"].as_str(),
                                &dst_sid,
                                body_str,
                                item["reply_to_message_id"].as_str(),
                                atts.as_deref(),
                                item["source_user_instruction"].as_str(),
                                item["source_user_delegation_action"].as_str(),
                            )
                            .map_err(classify_api_err)
                        }
                    }
                }
            } else if let Some((dst_remote, dst_info)) = self.resolve_remote_by_identity(&dst_srv).await {
                // RemoteA -> RemoteB relay (including attachments!).
                let dst_base = remote_mgr.target_base_http(&dst_remote);
                let dst_qt = dst_remote.quic_federation_target();
                let atts_arr = item.get("attachments").and_then(Value::as_array).cloned().unwrap_or_default();
                let mut att_relay_err: Option<(bool, String)> = None;
                if kind == "mail" && !atts_arr.is_empty() {
                    if !dst_info.attachments_supported {
                        att_relay_err = Some((true, "target server does not support cross-server attachments".into()));
                    } else {
                        for (idx, att) in atts_arr.iter().enumerate() {
                            let att_size = att.get("size").and_then(Value::as_u64).unwrap_or(0);
                            let get_path = format!("/api/admin/cross-server/outbox/{item_id}/attachments/{idx}");
                            match self
                                .remote_http_request(
                                    remote_mgr,
                                    &remote,
                                    "GET",
                                    &get_path,
                                    None,
                                    attachment_transfer_timeout(att_size),
                                )
                                .await
                            {
                                Ok((200, bytes)) => {
                                    let sha = att.get("sha256").and_then(Value::as_str);
                                    if let Err(e) = self
                                        .upload_attachment_to_remote(remote_mgr, &dst_remote, msg_id, idx, bytes, sha)
                                        .await
                                    {
                                        att_relay_err = Some(e);
                                        break;
                                    }
                                }
                                Ok((404, _)) => {
                                    att_relay_err = Some((true, "source attachment missing".into()));
                                    break;
                                }
                                _ => {
                                    att_relay_err = Some((false, "attachment download failed".into()));
                                    break;
                                }
                            }
                        }
                    }
                }
                if let Some(e) = att_relay_err {
                    Err(e)
                } else {
                    let src_run = item["source_run_id"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("run_cross_server");
                    let ikey = item["idempotency_key"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| s.len() >= 8)
                        .unwrap_or(msg_id);
                    let (path, payload) = match kind {
                        "read" => (
                            "/api/admin/cross-server/receipts",
                            json!({ "message_id": msg_id, "read_at": preserved_read_at }),
                        ),
                        "title" => (
                            "/api/admin/cross-server/titles",
                            json!({
                                "pair_id": pair_id,
                                "source_server_identity": src_srv,
                                "source_session_id": src_sid,
                                "target_session_id": dst_sid,
                                "title": body_str,
                            }),
                        ),
                        _ => (
                            "/api/admin/cross-server/inbox",
                            json!({
                                "message_id": msg_id,
                                "pair_id": pair_id,
                                "source_server_identity": src_srv,
                                "source_server_name": remote.name,
                                "source_session_id": src_sid,
                                "source_title": item["source_title"],
                                "source_run_id": src_run,
                                "idempotency_key": ikey,
                                "target_session_id": dst_sid,
                                "body": body_str,
                                "reply_to_message_id": item["reply_to_message_id"],
                                "attachments": item.get("attachments").cloned().unwrap_or_else(|| json!([])),
                                "source_user_instruction": item["source_user_instruction"],
                                "source_user_delegation_action": item["source_user_delegation_action"],
                            }),
                        ),
                    };
                    match self
                        .deliver_via_federation(dst_qt.as_ref(), &format!("{dst_base}{path}"), &dst_remote.token, &payload)
                        .await
                    {
                        Ok((st, _)) if (200..300).contains(&st) => Ok(()),
                        Ok((st, b)) if (400..500).contains(&st) && !matches!(st, 401 | 408 | 429) => {
                            Err((true, format!("peer rejected ({st}): {}", String::from_utf8_lossy(&b))))
                        }
                        Ok((st, b)) => Err((false, format!("peer error ({st}): {}", String::from_utf8_lossy(&b)))),
                        Err(e) => Err((false, format!("{e:?}"))),
                    }
                }
            } else {
                Err((false, "target server unreachable".into()))
            };
            // load-bearing: omit `"hub"` on normal transient `"pending"` failures so Python remotes
            // update `attempts`/`next_attempt_at`/`error` instead of treating it as a hub-skip signal.
            let result_payload = match deliver_res {
                Ok(()) => {
                    delivered += 1;
                    json!({ "state": "delivered", "error": "", "retry_after": 0.0 })
                }
                Err((true, msg)) => {
                    json!({ "state": "failed", "error": msg, "retry_after": 0.0 })
                }
                Err((false, msg)) => {
                    json!({ "state": "pending", "error": msg, "retry_after": outbox_backoff_secs(attempts) })
                }
            };
            if let Ok(bytes) = serde_json::to_vec(&result_payload) {
                let _ = self
                    .remote_http_request(
                        remote_mgr,
                        &remote,
                        "POST",
                        &format!("/api/admin/cross-server/outbox/{item_id}/result"),
                        Some(bytes),
                        Duration::from_secs(4),
                    )
                    .await;
            }
        }
        delivered
    }

    async fn relay_remote_outboxes_once(
        &self,
        remote_mgr: &crate::remote_servers_api::RemoteServerManager,
    ) -> usize {
        let has_pairs: bool = self.db.read(|conn| {
            conn.query_row("SELECT COUNT(*) FROM cross_server_pairs", [], |r| r.get::<_, i64>(0))
                .unwrap_or(0)
                > 0
        });
        if !has_pairs {
            return 0;
        }
        let local_id = self.store.server_identity().to_string();
        let remotes = remote_mgr.list_records();
        let futs = remotes.into_iter().map(|remote| {
            let lid = local_id.clone();
            Box::pin(async move { self.relay_single_remote_outbox(remote_mgr, remote, lid).await })
        });
        futures_util::future::join_all(futs).await.into_iter().sum()
    }
}

pub fn router(store: Arc<ServerStore>) -> Router {
    let svc = CrossServerMailService::from_store(store).expect("open cross_server_mail.sqlite3");
    router_with_service(svc)
}

pub fn router_with_service(svc: Arc<CrossServerMailService>) -> Router {
    Router::new()
        .route("/api/cross-server/chats", get(client_list_chats_h).post(client_create_chat_h))
        .route("/api/cross-server/pairs", get(client_list_pairs_h).post(client_create_pair_h))
        .route("/api/cross-server/pairs/:pair_id", delete(client_delete_pair_h))
        .route("/api/admin/cross-server/outbox", get(admin_get_outbox_h))
        .route("/api/admin/cross-server/outbox/wake", post(admin_wake_outbox_h))
        .route("/api/admin/cross-server/outbox/delivered", post(admin_delivered_outbox_h))
        .route("/api/admin/cross-server/inbox/inspect", post(admin_inspect_inbox_h))
        .route("/api/admin/cross-server/outbox/:item_id/attachments/:index", get(admin_get_outbox_att_h))
        .route("/api/admin/cross-server/inbox/:message_id/attachments/:index", put(admin_put_inbox_att_h))
        .route("/api/admin/cross-server/outbox/:item_id/result", post(admin_post_result_h))
        .route("/api/admin/cross-server/inbox", post(admin_post_inbox_h))
        .route("/api/admin/cross-server/receipts", post(admin_post_receipt_h))
        .route("/api/admin/cross-server/titles", post(admin_post_title_h))
        .route("/api/admin/cross-server/sessions/:session_id", get(admin_get_session_h))
        .route("/api/admin/cross-server/routes", post(admin_post_route_h))
        .route("/api/admin/cross-server/inspect", post(admin_post_inspect_h))
        .route("/api/admin/cross-server/pairs/:pair_id", delete(admin_delete_pair_h))
        .with_state(svc)
}

fn de_lossy_bool_opt<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawBool {
        Bool(bool),
        Int(i64),
        Str(String),
    }
    match Option::<RawBool>::deserialize(deserializer)? {
        None => Ok(false),
        Some(RawBool::Bool(b)) => Ok(b),
        Some(RawBool::Int(n)) => Ok(n != 0),
        Some(RawBool::Str(s)) => Ok(matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")),
    }
}

#[derive(Deserialize, Default)]
struct OutboxQuery {
    #[serde(default)]
    wait: f64,
    #[serde(default, deserialize_with = "de_lossy_bool_opt")]
    attachments: bool,
    #[serde(default)]
    hub: Option<String>,
}
#[derive(Deserialize)]
struct WakeBody { target_server_identity: String }
#[derive(Deserialize)]
struct DeliveredBody { target_server_identity: String, #[serde(default)] pair_ids: Option<Vec<String>> }
#[derive(Deserialize)]
struct InboxInspectBody { message_ids: Vec<String> }
#[derive(Deserialize)]
struct ResultBody {
    state: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    retry_after: f64,
    #[serde(default)]
    hub: Option<String>,
}
#[derive(Deserialize)]
struct DeliveryBody {
    message_id: String,
    pair_id: String,
    source_server_identity: String,
    #[serde(default)]
    source_server_name: String,
    source_session_id: String,
    #[serde(default)]
    source_title: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    source_run_id: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    idempotency_key: Option<String>,
    target_session_id: String,
    body: String,
    #[serde(default)]
    reply_to_message_id: Option<String>,
    #[serde(default)]
    attachments: Option<Vec<Value>>,
    #[serde(default)]
    source_user_instruction: Option<String>,
    #[serde(default)]
    source_user_delegation_action: Option<String>,
}
#[derive(Deserialize)]
struct ReceiptBody { message_id: String, read_at: String }
#[derive(Deserialize)]
struct TitleBody {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    target_session_id: Option<String>,
    #[serde(default)]
    pair_id: Option<String>,
    #[serde(default)]
    source_server_identity: Option<String>,
    #[serde(default)]
    source_session_id: Option<String>,
    title: String,
    #[serde(default)]
    route_id: Option<String>,
}
#[derive(Deserialize)]
struct RouteBody { route_id: String, pair_id: String, session_id: String, peer_server_identity: String, #[serde(default)] peer_server_name: String, peer_session_id: String, peer_title: String, #[serde(default)] peer_archived: bool }
#[derive(Deserialize)]
struct InspectEntry { pair_id: String, session_id: String }
#[derive(Deserialize)]
struct InspectBody { entries: Vec<InspectEntry> }
#[derive(Deserialize)]
struct CreateChatBody { server_identity: String, title: String, folder: Option<String>, cwd: Option<String>, backend: Option<String>, model: Option<String>, effort: Option<String>, client_request_id: Option<String> }
#[derive(Deserialize)]
struct CreatePairBody {
    source_server_identity: String,
    source_session_id: String,
    target_server_identity: String,
    target_session_id: String,
    #[serde(default)]
    target_label: Option<String>,
}
#[derive(Deserialize)]
struct ListPairsQuery { server_identity: String, session_id: String }

async fn json_admin<T: for<'de> Deserialize<'de>>(svc: &CrossServerMailService, req: Request) -> Result<T, Response> {
    if let Err(e) = require_native_admin_control(&svc.store, req.method(), req.headers(), req.uri().query()) { return Err(e.into_response()); }
    let bytes = axum::body::to_bytes(req.into_body(), 2 * 1024 * 1024).await.map_err(|_| ApiError::detail(StatusCode::BAD_REQUEST, "invalid body").into_response())?;
    serde_json::from_slice(&bytes).map_err(|e| ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, format!("invalid json: {e}")).into_response())
}

fn format_local_cross_server_chat(c: &agentsdock_proto::Session) -> Value {
    let title = if c.title.trim().is_empty() { "Untitled" } else { c.title.as_str() };
    let handoff_ok = matches!(c.backend, Backend::Claude | Backend::Codex | Backend::Cursor | Backend::Gemini);
    json!({
        "id": c.id,
        "title": title,
        "folder": c.folder,
        "cwd": c.cwd,
        "backend": c.backend.as_str(),
        "provider_session_id": c.effective_provider_session_id(),
        "cross_chat_handoff_supported": handoff_ok,
        "updated_at": c.latest_event_at.as_deref().or(c.updated_at.as_deref()).or(c.created_at.as_deref()),
    })
}

fn format_remote_session_as_chat(c: &Value) -> Option<Value> {
    if c.get("archived").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    let id = c.get("id")?.as_str()?;
    let backend = c.get("backend").and_then(Value::as_str).unwrap_or("codex");
    let handoff_ok = c
        .get("cross_chat_handoff_supported")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| matches!(backend, "claude" | "codex" | "cursor" | "gemini"));
    let backend_key = match backend.trim().to_ascii_lowercase().as_str() {
        "claude" => Some("claude_session_id"),
        "codex" => Some("codex_thread_id"),
        "cursor" => Some("cursor_session_id"),
        "gemini" => Some("gemini_session_id"),
        "opencode" => Some("opencode_session_id"),
        _ => None,
    };
    let non_empty = |key: &str| {
        c.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let provider_session_id = non_empty("provider_session_id")
        .or_else(|| backend_key.and_then(non_empty))
        .or_else(|| non_empty("session_id"))
        .map(|s| Value::String(s.to_string()))
        .unwrap_or(Value::Null);
    let updated_at = non_empty("latest_event_at")
        .or_else(|| non_empty("updated_at"))
        .or_else(|| non_empty("created_at"))
        .map(|s| Value::String(s.to_string()))
        .unwrap_or(Value::Null);
    Some(json!({
        "id": id,
        "title": c.get("title").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).unwrap_or("Untitled"),
        "folder": c.get("folder").cloned().unwrap_or(Value::Null),
        "cwd": c.get("cwd").cloned().unwrap_or(Value::Null),
        "backend": backend,
        "provider_session_id": provider_session_id,
        "cross_chat_handoff_supported": handoff_ok,
        "updated_at": updated_at,
    }))
}

fn sort_chats_newest_first(chats: &mut [Value]) {
    chats.sort_by(|a, b| {
        let ta = parse_rfc3339_ms(a.get("updated_at").and_then(Value::as_str));
        let tb = parse_rfc3339_ms(b.get("updated_at").and_then(Value::as_str));
        tb.cmp(&ta).then_with(|| {
            let na = a.get("title").and_then(Value::as_str).unwrap_or("");
            let nb = b.get("title").and_then(Value::as_str).unwrap_or("");
            na.to_ascii_lowercase().cmp(&nb.to_ascii_lowercase())
        })
    });
}

fn build_local_server_entry(s: &CrossServerMailService) -> Value {
    let local_identity = s.store.server_identity().to_string();
    let local_default_cwd = s.store.default_cwd().to_string_lossy().into_owned();
    let mut local_sessions: Vec<_> = s
        .store
        .list_sessions()
        .unwrap_or_default()
        .into_iter()
        .filter(crate::search_export::is_session_searchable)
        .collect();
    local_sessions.sort_by(|a, b| {
        crate::search_export::session_activity_ms(b)
            .cmp(&crate::search_export::session_activity_ms(a))
            .then_with(|| a.title.to_ascii_lowercase().cmp(&b.title.to_ascii_lowercase()))
    });
    let local_chats: Vec<Value> = local_sessions.iter().map(format_local_cross_server_chat).collect();
    json!({
        "server_identity": local_identity,
        "name": "",
        "chats": local_chats,
        "hidden": false,
        "group_chats_supported": true,
        "default_cwd": local_default_cwd,
    })
}

fn pct_encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

async fn forward_delegated_json(
    s: &CrossServerMailService,
    method: &str,
    path_and_query: &str,
    body: Option<Vec<u8>>,
    timeout: Duration,
) -> Option<Result<(u16, Vec<u8>, String), ApiError>> {
    let remote_mgr = s.remote_mgr.read().clone()?;
    let delegated = remote_mgr.delegated_hub_record()?;
    let name = delegated.name.clone();
    match s
        .remote_http_request(&remote_mgr, &delegated, method, path_and_query, body, timeout)
        .await
    {
        Ok((st, bytes)) => Some(Ok((st, bytes, name))),
        Err(e) => Some(Err(e)),
    }
}

fn raw_upstream_response(status: u16, body: Vec<u8>) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut resp = (code, Body::from(body)).into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    resp
}

async fn client_list_chats_h(State(s): State<Arc<CrossServerMailService>>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&s.store, &h) { return r; }
    if let Some(res) = forward_delegated_json(&s, "GET", "/api/cross-server/chats", None, Duration::from_secs(8)).await {
        match res {
            Ok((200, body, delegated_name)) => {
                if let Ok(mut parsed) = serde_json::from_slice::<Value>(&body) {
                    if let Some(servers) = parsed.get_mut("servers").and_then(Value::as_array_mut) {
                        for srv in servers {
                            if srv.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("").is_empty()
                                && srv.get("server_identity").and_then(Value::as_str) != Some(s.store.server_identity())
                            {
                                srv["name"] = json!(delegated_name);
                            }
                        }
                    }
                    return (StatusCode::OK, Json(parsed)).into_response();
                }
                return raw_upstream_response(200, body);
            }
            Ok((st, body, _)) if !matches!(st, 502 | 503 | 504) => {
                return raw_upstream_response(st, body);
            }
            _ => {
                // Delegated hub unreachable (502/504/transport): fall back to local chats with flag.
                let local_entry = build_local_server_entry(&s);
                return (
                    StatusCode::OK,
                    Json(json!({
                        "servers": [local_entry],
                        "create_chats": true,
                        "delegated_hub_offline": true,
                    })),
                )
                    .into_response();
            }
        }
    }

    let local_identity = s.store.server_identity().to_string();
    let local_entry = build_local_server_entry(&s);
    let mut servers: Vec<Value> = Vec::new();
    let mut seen = HashSet::from([local_identity]);

    let remote_mgr = s.remote_mgr.read().clone();
    if let Some(remote_mgr) = remote_mgr {
        let remotes = remote_mgr.list_records();
        let futs = remotes.into_iter().map(|remote| {
            let svc = s.clone();
            let mgr = remote_mgr.clone();
            async move {
                // Probe /api/health (for real server_identity + capabilities) and /api/chats/search in parallel.
                let (health_opt, search_res) = tokio::join!(
                    svc.probe_remote_health(&mgr, &remote),
                    svc.remote_http_request_inner(&mgr, &remote, "GET", "/api/chats/search?limit=500", None, Duration::from_secs(4)),
                );
                let peer_info = health_opt?;
                if !peer_info.cross_server_mail_supported {
                    return None;
                }
                let mut chats: Vec<Value> = match search_res {
                    Ok((200, body)) => {
                        let parsed: Vec<Value> = serde_json::from_slice::<Value>(&body)
                            .ok()
                            .and_then(|v| v.get("chats").and_then(Value::as_array).cloned())
                            .map(|arr| arr.iter().filter_map(format_remote_session_as_chat).collect())
                            .unwrap_or_default();
                        svc.peer_chats_cache
                            .write()
                            .insert(remote.id.clone(), (parsed.clone(), Instant::now()));
                        parsed
                    }
                    Ok((404, _)) => match svc
                        .remote_http_request(&mgr, &remote, "GET", "/api/sessions?summary=true", None, Duration::from_secs(3))
                        .await
                    {
                        Ok((200, body)) => {
                            let parsed: Vec<Value> = serde_json::from_slice::<Value>(&body)
                                .ok()
                                .and_then(|v| {
                                    v.get("sessions")
                                        .and_then(Value::as_array)
                                        .or_else(|| v.as_array())
                                        .cloned()
                                })
                                .map(|arr| arr.iter().filter_map(format_remote_session_as_chat).collect())
                                .unwrap_or_default();
                            svc.peer_chats_cache
                                .write()
                                .insert(remote.id.clone(), (parsed.clone(), Instant::now()));
                            parsed
                        }
                        _ => Vec::new(),
                    },
                    Err((true, _)) => {
                        // Read timeout on a known-live remote: reuse recently cached chats or empty list
                        // so clients on that remote keep their server_identity match.
                        svc.peer_chats_cache
                            .read()
                            .get(&remote.id)
                            .filter(|(_, ts)| ts.elapsed() < Duration::from_secs(300))
                            .map(|(c, _)| c.clone())
                            .unwrap_or_default()
                    }
                    _ => Vec::new(),
                };
                sort_chats_newest_first(&mut chats);
                Some(json!({
                    "server_identity": peer_info.server_identity,
                    "remote_id": remote.id,
                    "name": remote.name,
                    "chats": chats,
                    "hidden": remote.hidden,
                    "group_chats_supported": peer_info.group_chats_supported,
                    "default_cwd": peer_info.default_cwd,
                }))
            }
        });
        for entry in futures_util::future::join_all(futs).await.into_iter().flatten() {
            if let Some(id) = entry.get("server_identity").and_then(Value::as_str) {
                if seen.insert(id.to_string()) {
                    servers.push(entry);
                }
            }
        }
    }
    // Append Hub entry last (matching Python `cross_server_mail.py:723`).
    servers.push(local_entry);
    (StatusCode::OK, Json(json!({ "servers": servers, "create_chats": true }))).into_response()
}

async fn client_create_chat_h(State(s): State<Arc<CrossServerMailService>>, h: HeaderMap, Json(b): Json<CreateChatBody>) -> Response {
    if let Err(r) = check_auth(&s.store, &h) { return r; }
    let norm_cwd = b.cwd.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(ToString::to_string);
    let norm_folder = b.folder.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(ToString::to_string);
    let norm_backend = b.backend.as_deref().map(|v| v.trim().to_ascii_lowercase()).filter(|v| !v.is_empty());
    let norm_model = b.model.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(ToString::to_string);
    let norm_effort = b.effort.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(ToString::to_string);
    let clean_cid = b.client_request_id.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(ToString::to_string);

    let is_delegated = {
        s.remote_mgr
            .read()
            .as_ref()
            .is_some_and(|mgr| mgr.delegated_hub_record().is_some())
    };
    if is_delegated {
        let mut fwd = serde_json::Map::new();
        fwd.insert("server_identity".into(), json!(b.server_identity));
        fwd.insert("title".into(), json!(b.title));
        if let Some(ref f) = norm_folder { fwd.insert("folder".into(), json!(f)); }
        if let Some(ref c) = norm_cwd { fwd.insert("cwd".into(), json!(c)); }
        if let Some(ref bk) = norm_backend { fwd.insert("backend".into(), json!(bk)); }
        if let Some(ref m) = norm_model { fwd.insert("model".into(), json!(m)); }
        if let Some(ref e) = norm_effort { fwd.insert("effort".into(), json!(e)); }
        if let Some(ref cid) = clean_cid { fwd.insert("client_request_id".into(), json!(cid)); }
        let bytes = match serde_json::to_vec(&Value::Object(fwd)) {
            Ok(v) => v,
            Err(e) => return db_err(e).into_response(),
        };
        if let Some(res) = forward_delegated_json(&s, "POST", "/api/cross-server/chats", Some(bytes), Duration::from_secs(12)).await {
            return match res {
                Ok((st, body, _)) => raw_upstream_response(st, body),
                Err(e) => e.into_response(),
            };
        }
    }

    let req_hash = {
        let mut h = Sha256::new();
        h.update(b.server_identity.as_bytes());
        h.update(b"\0");
        h.update(b.title.trim().as_bytes());
        h.update(b"\0");
        h.update(norm_folder.as_deref().unwrap_or("").as_bytes());
        h.update(b"\0");
        h.update(norm_cwd.as_deref().unwrap_or("").as_bytes());
        h.update(b"\0");
        h.update(norm_backend.as_deref().unwrap_or("").as_bytes());
        h.update(b"\0");
        h.update(norm_model.as_deref().unwrap_or("").as_bytes());
        h.update(b"\0");
        h.update(norm_effort.as_deref().unwrap_or("").as_bytes());
        hex::encode(h.finalize())
    };
    // Serialize concurrent requests sharing the same client_request_id.
    let _cid_guard = if let Some(ref cid) = clean_cid {
        let lock = s
            .chat_create_locks
            .lock()
            .entry(cid.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        Some(lock.lock_owned().await)
    } else {
        None
    };

    if let Some(ref cid) = clean_cid {
        let existing: Option<(String, String, Option<String>)> = s.db.read(|conn| {
            conn.query_row(
                "SELECT server_identity, session_json, request_hash FROM cross_server_chat_creations WHERE client_request_id=?1",
                [cid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .unwrap_or(None)
        });
        if let Some((ex_srv, existing_json, ex_hash)) = existing {
            if ex_srv != b.server_identity || ex_hash.as_deref().is_some_and(|h| h != req_hash) {
                return ApiError::detail(
                    StatusCode::CONFLICT,
                    "client_request_id was already used for a different chat creation request",
                )
                .into_response();
            }
            if let Ok(sess) = serde_json::from_str::<Value>(&existing_json) {
                return (StatusCode::OK, Json(json!({ "session": sess, "deduplicated": true }))).into_response();
            }
        }
    }

    let val = if b.server_identity == s.store.server_identity() {
        let backend = match norm_backend.as_deref() {
            None | Some("claude") => Backend::Claude,
            Some("codex") => Backend::Codex,
            Some("gemini") | Some("antigravity") => Backend::Gemini,
            Some("cursor") => Backend::Cursor,
            Some("opencode") => {
                return ApiError::detail(
                    StatusCode::CONFLICT,
                    "opencode backend does not support cross-server mail",
                )
                .into_response();
            }
            Some(other) => {
                return ApiError::detail(StatusCode::BAD_REQUEST, format!("unsupported backend: {other}")).into_response();
            }
        };
        let resolved_cwd = match norm_cwd {
            Some(ref raw) => {
                if !Path::new(raw).is_dir() {
                    return ApiError::detail(StatusCode::BAD_REQUEST, format!("cwd does not exist: {raw}")).into_response();
                }
                Some(raw.clone())
            }
            None => Some(s.store.default_cwd().to_string_lossy().into_owned()),
        };
        if let Some(ref f) = norm_folder {
            let surfaces = crate::surfaces_folders::SurfacesFoldersStore::new(s.store.clone(), s.state_dir.clone());
            let _ = surfaces.remember_folder(Some(f.as_str()));
        }
        let sess = match s.store.create_session(None, b.title, backend, norm_folder, resolved_cwd, norm_model, norm_effort) {
            Ok(c) => c,
            Err(e) => return db_err(e).into_response(),
        };
        serde_json::to_value(&sess).unwrap_or_else(|_| json!({ "id": sess.id }))
    } else {
        if norm_backend.as_deref() == Some("opencode") {
            return ApiError::detail(StatusCode::CONFLICT, "opencode backend does not support cross-server mail").into_response();
        }
        let Some(remote_mgr) = s.remote_mgr.read().clone() else {
            return ApiError::detail(StatusCode::CONFLICT, "that server is unreachable or does not support cross-server mail").into_response();
        };
        let Some((remote, info)) = s.resolve_remote_by_identity(&b.server_identity).await else {
            return ApiError::detail(StatusCode::CONFLICT, "that server is unreachable or does not support cross-server mail").into_response();
        };
        if !info.cross_server_mail_supported {
            return ApiError::detail(StatusCode::CONFLICT, "that server is unreachable or does not support cross-server mail").into_response();
        }
        let mut req_obj = serde_json::Map::new();
        req_obj.insert("title".into(), Value::String(b.title));
        if let Some(f) = norm_folder { req_obj.insert("folder".into(), Value::String(f)); }
        if let Some(c) = norm_cwd { req_obj.insert("cwd".into(), Value::String(c)); }
        if let Some(bk) = norm_backend { req_obj.insert("backend".into(), Value::String(bk)); }
        if let Some(m) = norm_model { req_obj.insert("model".into(), Value::String(m)); }
        if let Some(e) = norm_effort { req_obj.insert("effort".into(), Value::String(e)); }
        let bytes = match serde_json::to_vec(&Value::Object(req_obj)) { Ok(v) => v, Err(e) => return db_err(e).into_response() };
        match s.remote_http_request(&remote_mgr, &remote, "POST", "/api/sessions", Some(bytes), Duration::from_secs(10)).await {
            Ok((st, body)) if (200..300).contains(&st) => {
                let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                parsed.get("session").cloned().unwrap_or(parsed)
            }
            Ok((st, body)) => {
                let detail = serde_json::from_slice::<Value>(&body)
                    .ok()
                    .and_then(|v| v.get("detail").and_then(Value::as_str).map(ToString::to_string))
                    .unwrap_or_else(|| format!("HTTP {st}"));
                let mapped = if st == 400 || st == 409 || st == 422 { StatusCode::CONFLICT } else { StatusCode::BAD_GATEWAY };
                return ApiError::detail(mapped, detail).into_response();
            }
            Err(e) => return e.into_response(),
        }
    };
    if let Some(ref cid) = clean_cid {
        s.db.write(|conn| {
            let _ = conn.execute(
                "INSERT OR IGNORE INTO cross_server_chat_creations (client_request_id,server_identity,session_json,request_hash,created_at) VALUES (?1,?2,?3,?4,?5)",
                params![cid, b.server_identity, val.to_string(), req_hash, Utc::now().to_rfc3339()],
            );
        });
    }
    (StatusCode::OK, Json(json!({ "session": val }))).into_response()
}

async fn client_create_pair_h(State(s): State<Arc<CrossServerMailService>>, h: HeaderMap, Json(b): Json<CreatePairBody>) -> Response {
    if let Err(r) = check_auth(&s.store, &h) { return r; }
    let is_delegated = {
        s.remote_mgr
            .read()
            .as_ref()
            .is_some_and(|mgr| mgr.delegated_hub_record().is_some())
    };
    if is_delegated {
        let bytes = match serde_json::to_vec(&json!({
            "source_server_identity": b.source_server_identity,
            "source_session_id": b.source_session_id,
            "target_server_identity": b.target_server_identity,
            "target_session_id": b.target_session_id,
            "target_label": b.target_label,
        })) {
            Ok(v) => v,
            Err(e) => return db_err(e).into_response(),
        };
        if let Some(res) = forward_delegated_json(&s, "POST", "/api/cross-server/pairs", Some(bytes), Duration::from_secs(12)).await {
            return match res {
                Ok((st, body, _)) => raw_upstream_response(st, body),
                Err(e) => e.into_response(),
            };
        }
    }
    if b.source_server_identity == b.target_server_identity { return ApiError::detail(StatusCode::BAD_REQUEST, "chats on the same server use @Chat routes").into_response(); }

    let has_remote_mgr = s.remote_mgr.read().is_some();
    let endpoints = if has_remote_mgr {
        let (src_res, dst_res) = tokio::join!(
            s.describe_endpoint_session(&b.source_server_identity, &b.source_session_id),
            s.describe_endpoint_session(&b.target_server_identity, &b.target_session_id),
        );
        match (src_res, dst_res) {
            (Ok(src), Ok(dst)) => Some((src, dst)),
            (Err(e), _) | (_, Err(e)) => {
                // Only tolerate transient network/gateway errors on an existing pair; propagate 404/409 refusals.
                let is_transient = matches!(
                    e.status,
                    StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT
                );
                if is_transient {
                    let existing: Option<Value> = s.db.read(|conn| {
                        conn.query_row(
                            "SELECT pair_id,a_server_identity,a_session_id,a_route_id,b_server_identity,b_session_id,b_route_id FROM cross_server_pairs WHERE (a_server_identity=?1 AND a_session_id=?2 AND b_server_identity=?3 AND b_session_id=?4) OR (a_server_identity=?3 AND a_session_id=?4 AND b_server_identity=?1 AND b_session_id=?2)",
                            params![b.source_server_identity, b.source_session_id, b.target_server_identity, b.target_session_id],
                            |r| Ok(json!({ "pair_id": r.get::<_, String>(0)?, "a_server_identity": r.get::<_, String>(1)?, "a_session_id": r.get::<_, String>(2)?, "a_route_id": r.get::<_, String>(3)?, "b_server_identity": r.get::<_, String>(4)?, "b_session_id": r.get::<_, String>(5)?, "b_route_id": r.get::<_, String>(6)? })),
                        ).optional().unwrap_or(None)
                    });
                    if let Some(pair) = existing {
                        return (StatusCode::OK, Json(json!({ "pair": pair, "created": false }))).into_response();
                    }
                }
                return e.into_response();
            }
        }
    } else {
        None
    };

    let res: Result<(Value, bool), ApiError> = s.db.write(|conn| {
        let existing = conn.query_row("SELECT pair_id,a_server_identity,a_session_id,a_route_id,b_server_identity,b_session_id,b_route_id FROM cross_server_pairs WHERE (a_server_identity=?1 AND a_session_id=?2 AND b_server_identity=?3 AND b_session_id=?4) OR (a_server_identity=?3 AND a_session_id=?4 AND b_server_identity=?1 AND b_session_id=?2)", params![b.source_server_identity, b.source_session_id, b.target_server_identity, b.target_session_id], |r| Ok(json!({ "pair_id": r.get::<_, String>(0)?, "a_server_identity": r.get::<_, String>(1)?, "a_session_id": r.get::<_, String>(2)?, "a_route_id": r.get::<_, String>(3)?, "b_server_identity": r.get::<_, String>(4)?, "b_session_id": r.get::<_, String>(5)?, "b_route_id": r.get::<_, String>(6)? }))).optional().unwrap_or(None);
        if let Some(pair) = existing { return Ok((pair, false)); }
        let (pid, a_rid, b_rid, now) = (new_id("pair"), new_id("route"), new_id("route"), Utc::now().to_rfc3339());
        conn.execute("INSERT INTO cross_server_pairs (pair_id,a_server_identity,a_session_id,a_route_id,b_server_identity,b_session_id,b_route_id,created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)", params![pid, b.source_server_identity, b.source_session_id, a_rid, b.target_server_identity, b.target_session_id, b_rid, now]).map_err(db_err)?;
        let pair = json!({ "pair_id": pid, "a_server_identity": b.source_server_identity, "a_session_id": b.source_session_id, "a_route_id": a_rid, "b_server_identity": b.target_server_identity, "b_session_id": b.target_session_id, "b_route_id": b_rid, "created_at": now });
        Ok((pair, true))
    });
    let (pair, created) = match res {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    if let Some(((src_name, src_title), (dst_name, dst_title))) = endpoints {
        let pair_id = pair["pair_id"].as_str().unwrap_or("");
        let (src_route_id, dst_route_id) = if pair["a_server_identity"].as_str() == Some(b.source_server_identity.as_str())
            && pair["a_session_id"].as_str() == Some(b.source_session_id.as_str())
        {
            (pair["a_route_id"].as_str().unwrap_or(""), pair["b_route_id"].as_str().unwrap_or(""))
        } else {
            (pair["b_route_id"].as_str().unwrap_or(""), pair["a_route_id"].as_str().unwrap_or(""))
        };
        let explicit_label = b.target_label.as_deref().map(str::trim).filter(|v| !v.is_empty());
        let dst_label = explicit_label.unwrap_or(&dst_title);

        // target_label collision cleanup: revert older pairs on the same (source, target_server)
        // whose label matches the newly requested target_label (e.g. "New agent") to their real titles.
        if let Some(label) = explicit_label {
            let older_pairs: Vec<(String, String, String)> = s.db.read(|conn| {
                let Ok(mut stmt) = conn.prepare(
                    "SELECT pair_id, a_server_identity, a_session_id, a_route_id, b_server_identity, b_session_id, b_route_id \
                     FROM cross_server_pairs WHERE pair_id != ?1",
                ) else {
                    return Vec::new();
                };
                stmt.query_map([pair_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                    ))
                })
                .ok()
                .map(|rs| {
                    rs.filter_map(Result::ok)
                        .filter_map(|(pid, a_srv, a_sid, a_rid, b_srv, b_sid, b_rid)| {
                            if a_srv == b.source_server_identity
                                && a_sid == b.source_session_id
                                && b_srv == b.target_server_identity
                            {
                                Some((pid, a_rid, b_sid))
                            } else if b_srv == b.source_server_identity
                                && b_sid == b.source_session_id
                                && a_srv == b.target_server_identity
                            {
                                Some((pid, b_rid, a_sid))
                            } else {
                                None
                            }
                        })
                        .collect()
                })
                .unwrap_or_default()
            });
            for (old_pid, old_src_rid, old_target_sid) in older_pairs {
                if let Ok((_, real_title)) = s.describe_endpoint_session(&b.target_server_identity, &old_target_sid).await {
                    if real_title != label {
                        let _ = s
                            .install_endpoint_route(
                                &b.source_server_identity,
                                &old_src_rid,
                                &old_pid,
                                &b.source_session_id,
                                &b.target_server_identity,
                                &dst_name,
                                &old_target_sid,
                                &real_title,
                            )
                            .await;
                    }
                }
            }
        }

        // Install target half first so the sender never sees an active route before the receiver accepts it.
        let install_res = match s
            .install_endpoint_route(
                &b.target_server_identity,
                dst_route_id,
                pair_id,
                &b.target_session_id,
                &b.source_server_identity,
                &src_name,
                &b.source_session_id,
                &src_title,
            )
            .await
        {
            Ok(()) => {
                s.install_endpoint_route(
                    &b.source_server_identity,
                    src_route_id,
                    pair_id,
                    &b.source_session_id,
                    &b.target_server_identity,
                    &dst_name,
                    &b.target_session_id,
                    dst_label,
                )
                .await
            }
            Err(e) => Err(e),
        };
        if let Err(e) = install_res {
            if created {
                let _ = s.db.write(|conn| conn.execute("DELETE FROM cross_server_pairs WHERE pair_id=?1", [pair_id]));
                let _ = s.uninstall_endpoint_pair(&b.target_server_identity, pair_id).await;
                let _ = s.uninstall_endpoint_pair(&b.source_server_identity, pair_id).await;
                return e.into_response();
            }
            if matches!(e.status, StatusCode::CONFLICT | StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY) {
                return e.into_response();
            }
        }
    }
    (StatusCode::OK, Json(json!({ "pair": pair, "created": created }))).into_response()
}

async fn client_list_pairs_h(State(s): State<Arc<CrossServerMailService>>, Query(q): Query<ListPairsQuery>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&s.store, &h) { return r; }
    let fwd_path = format!(
        "/api/cross-server/pairs?server_identity={}&session_id={}",
        pct_encode_query(&q.server_identity),
        pct_encode_query(&q.session_id)
    );
    if let Some(res) = forward_delegated_json(&s, "GET", &fwd_path, None, Duration::from_secs(8)).await {
        return match res {
            Ok((st, body, _)) => raw_upstream_response(st, body),
            Err(e) => e.into_response(),
        };
    }
    let pairs: Vec<Value> = s.db.read(|conn| {
        let Ok(mut stmt) = conn.prepare("SELECT pair_id,a_server_identity,a_session_id,a_route_id,b_server_identity,b_session_id,b_route_id,created_at FROM cross_server_pairs WHERE (a_server_identity=?1 AND a_session_id=?2) OR (b_server_identity=?1 AND b_session_id=?2) ORDER BY created_at ASC") else { return Vec::new(); };
        stmt.query_map(params![q.server_identity, q.session_id], |r| Ok(json!({ "pair_id": r.get::<_, String>(0)?, "a_server_identity": r.get::<_, String>(1)?, "a_session_id": r.get::<_, String>(2)?, "a_route_id": r.get::<_, String>(3)?, "b_server_identity": r.get::<_, String>(4)?, "b_session_id": r.get::<_, String>(5)?, "b_route_id": r.get::<_, String>(6)?, "created_at": r.get::<_, String>(7)? }))).ok().map(|rs| rs.filter_map(Result::ok).collect()).unwrap_or_default()
    });
    (StatusCode::OK, Json(json!({ "pairs": pairs }))).into_response()
}

async fn client_delete_pair_h(State(s): State<Arc<CrossServerMailService>>, AxumPath(pair_id): AxumPath<String>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&s.store, &h) { return r; }
    let fwd_path = format!("/api/cross-server/pairs/{}", pct_encode_query(&pair_id));
    if let Some(res) = forward_delegated_json(&s, "DELETE", &fwd_path, None, Duration::from_secs(10)).await {
        return match res {
            Ok((st, body, _)) => raw_upstream_response(st, body),
            Err(e) => e.into_response(),
        };
    }
    let existing: Option<(String, String)> = s.db.write(|conn| {
        let row = conn
            .query_row(
                "SELECT a_server_identity,b_server_identity FROM cross_server_pairs WHERE pair_id=?1",
                [&pair_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .unwrap_or(None);
        if row.is_some() {
            let _ = conn.execute("DELETE FROM cross_server_pairs WHERE pair_id=?1", [&pair_id]);
        }
        row
    });
    let Some((a_srv, b_srv)) = existing else {
        return ApiError::detail(StatusCode::NOT_FOUND, "chat pair was not found").into_response();
    };
    let mut unreachable = Vec::new();
    if s.remote_mgr.read().is_some() {
        for srv in [a_srv, b_srv] {
            if s.uninstall_endpoint_pair(&srv, &pair_id).await.is_err() {
                let _ = s.db.write(|conn| {
                    conn.execute(
                        "INSERT OR IGNORE INTO cross_server_pending_uninstalls (pair_id,server_identity,created_at) VALUES (?1,?2,?3)",
                        params![pair_id, srv, Utc::now().to_rfc3339()],
                    )
                });
                unreachable.push(srv);
            }
        }
    } else {
        s.uninstall_pair_routes(&pair_id);
    }
    (StatusCode::OK, Json(json!({ "ok": true, "pair_id": pair_id, "unreachable_server_identities": unreachable }))).into_response()
}

async fn admin_get_outbox_h(State(s): State<Arc<CrossServerMailService>>, Query(q): Query<OutboxQuery>, req: Request) -> Response {
    if let Err(e) = require_native_admin_control(&s.store, req.method(), req.headers(), req.uri().query()) { return e.into_response(); }
    let filter_skipped = |items: Vec<Value>| -> Vec<Value> {
        let Some(hub) = q.hub.as_deref().map(str::trim).filter(|h| !h.is_empty()) else {
            return items;
        };
        let skips = s.hub_skip_map.lock();
        let Some(skipped_ids) = skips.get(hub) else {
            return items;
        };
        items
            .into_iter()
            .filter(|it| it["id"].as_str().is_none_or(|id| !skipped_ids.contains(id)))
            .collect()
    };
    let mut items = filter_skipped(s.due_outbox(20, q.attachments));
    if items.is_empty() && q.wait > 0.0 {
        let dur = Duration::from_secs_f64(q.wait.clamp(0.0, OUTBOX_WAIT_MAX_SECS));
        let _ = tokio::time::timeout(dur, s.outbox_notify.notified()).await;
        items = filter_skipped(s.due_outbox(20, q.attachments));
    }
    (StatusCode::OK, Json(json!({ "items": items, "state_version": s.current_state_version(), "server_identity": s.store.server_identity() }))).into_response()
}

async fn admin_wake_outbox_h(State(s): State<Arc<CrossServerMailService>>, req: Request) -> Response {
    let b = match json_admin::<WakeBody>(&s, req).await { Ok(v) => v, Err(r) => return r };
    (StatusCode::OK, Json(json!({ "ok": true, "woken": s.wake_outbox(&b.target_server_identity) }))).into_response()
}

async fn admin_delivered_outbox_h(State(s): State<Arc<CrossServerMailService>>, req: Request) -> Response {
    let b = match json_admin::<DeliveredBody>(&s, req).await { Ok(v) => v, Err(r) => return r };
    (StatusCode::OK, Json(json!({ "items": s.unconfirmed_delivered_mail(&b.target_server_identity, b.pair_ids.as_deref()) }))).into_response()
}

async fn admin_inspect_inbox_h(State(s): State<Arc<CrossServerMailService>>, req: Request) -> Response {
    let b = match json_admin::<InboxInspectBody>(&s, req).await { Ok(v) => v, Err(r) => return r };
    (StatusCode::OK, Json(json!({ "messages": s.inspect_inbox(&b.message_ids) }))).into_response()
}

async fn admin_get_outbox_att_h(State(s): State<Arc<CrossServerMailService>>, AxumPath((item_id, idx)): AxumPath<(String, usize)>, req: Request) -> Response {
    if let Err(e) = require_native_admin_control(&s.store, req.method(), req.headers(), req.uri().query()) { return e.into_response(); }
    let path = match s.attachment_path("outbox", &item_id, idx) { Ok(p) => p, Err(e) => return e.into_response() };
    let Ok(bytes) = fs::read(&path) else { return ApiError::detail(StatusCode::NOT_FOUND, "attachment was not found").into_response(); };
    let sha = hex::encode(Sha256::digest(&bytes));
    let mut resp = (StatusCode::OK, Body::from(bytes)).into_response();
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    if let Ok(v) = HeaderValue::from_str(&sha) { resp.headers_mut().insert("x-agentsdock-sha256", v); }
    resp
}

async fn admin_put_inbox_att_h(State(s): State<Arc<CrossServerMailService>>, AxumPath((msg_id, idx)): AxumPath<(String, usize)>, req: Request) -> Response {
    if let Err(e) = require_native_admin_control(&s.store, req.method(), req.headers(), req.uri().query()) { return e.into_response(); }
    let expected_sha = req.headers().get("x-agentsdock-sha256").and_then(|v| v.to_str().ok()).map(|x| x.trim().to_ascii_lowercase());
    let path = match s.attachment_path("inbox", &msg_id, idx) { Ok(p) => p, Err(e) => return e.into_response() };
    if let Some(p) = path.parent() { if let Err(e) = fs::create_dir_all(p) { return db_err(e).into_response(); } }
    let tmp = path.with_extension(format!("part.{}", Uuid::new_v4().simple()));
    let mut file = match File::create(&tmp) { Ok(f) => f, Err(e) => return db_err(e).into_response() };
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut stream = req.into_body().into_data_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(bytes) = chunk else { let _ = fs::remove_file(&tmp); return ApiError::detail(StatusCode::BAD_REQUEST, "stream read error").into_response(); };
        size = size.saturating_add(bytes.len() as u64);
        if size > MAX_CROSS_SERVER_ATTACHMENT_BYTES {
            let _ = fs::remove_file(&tmp);
            return ApiError::detail(StatusCode::PAYLOAD_TOO_LARGE, "the attachment is too large").into_response();
        }
        hasher.update(&bytes);
        if let Err(e) = file.write_all(&bytes) { let _ = fs::remove_file(&tmp); return db_err(e).into_response(); }
    }
    let _ = file.sync_all();
    drop(file);
    let actual_sha = hex::encode(hasher.finalize());
    if let Some(exp) = expected_sha {
        if !exp.is_empty() && actual_sha != exp {
            let _ = fs::remove_file(&tmp);
            return ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "attachment sha256 mismatch").into_response();
        }
    }
    if let Err(e) = fs::rename(&tmp, &path) { let _ = fs::remove_file(&tmp); return db_err(e).into_response(); }
    (StatusCode::OK, Json(json!({ "ok": true, "size": size, "sha256": actual_sha }))).into_response()
}

async fn admin_post_result_h(State(s): State<Arc<CrossServerMailService>>, AxumPath(item_id): AxumPath<String>, req: Request) -> Response {
    let b = match json_admin::<ResultBody>(&s, req).await { Ok(v) => v, Err(r) => return r };
    res_json(
        s.record_outbox_result_with_hub(&item_id, &b.state, b.error.as_deref(), b.retry_after, b.hub.as_deref())
            .map(|()| json!({ "ok": true })),
    )
}

async fn admin_post_inbox_h(State(s): State<Arc<CrossServerMailService>>, req: Request) -> Response {
    let b = match json_admin::<DeliveryBody>(&s, req).await { Ok(v) => v, Err(r) => return r };
    res_json(
        s.deliver_inbox_full(
            &b.message_id,
            &b.pair_id,
            &b.source_server_identity,
            &b.source_server_name,
            &b.source_session_id,
            b.source_title.as_deref(),
            &b.target_session_id,
            &b.body,
            b.reply_to_message_id.as_deref(),
            b.attachments.as_deref(),
            b.source_user_instruction.as_deref(),
            b.source_user_delegation_action.as_deref(),
        )
        .map(|()| json!({ "ok": true })),
    )
}

async fn admin_post_receipt_h(State(s): State<Arc<CrossServerMailService>>, req: Request) -> Response {
    let b = match json_admin::<ReceiptBody>(&s, req).await { Ok(v) => v, Err(r) => return r };
    res_json(s.accept_receipt(&b.message_id, &b.read_at).map(|()| json!({ "ok": true })))
}

async fn admin_post_title_h(State(s): State<Arc<CrossServerMailService>>, req: Request) -> Response {
    let b = match json_admin::<TitleBody>(&s, req).await { Ok(v) => v, Err(r) => return r };
    let Some(target_sid) = b
        .target_session_id
        .as_deref()
        .or(b.session_id.as_deref())
        .map(str::trim)
        .filter(|v| !v.is_empty())
    else {
        return ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "target_session_id is required").into_response();
    };
    res_json(
        s.accept_title_checked(
            target_sid,
            &b.title,
            b.route_id.as_deref(),
            b.pair_id.as_deref(),
            b.source_server_identity.as_deref(),
            b.source_session_id.as_deref(),
        )
        .map(|()| json!({ "ok": true })),
    )
}

async fn admin_get_session_h(State(s): State<Arc<CrossServerMailService>>, AxumPath(sid): AxumPath<String>, req: Request) -> Response {
    if let Err(e) = require_native_admin_control(&s.store, req.method(), req.headers(), req.uri().query()) { return e.into_response(); }
    match s.store.get_session(&sid) {
        Ok(Some(c)) => {
            if let Err(e) = check_local_session_cross_server_eligible(&c) {
                return e.into_response();
            }
            (
                StatusCode::OK,
                Json(json!({
                    "id": c.id,
                    "title": c.title,
                    "backend": c.backend.as_str(),
                    "archived": c.archived,
                    "server_identity": s.store.server_identity(),
                })),
            )
                .into_response()
        }
        Ok(None) => ApiError::detail(StatusCode::NOT_FOUND, "session not found").into_response(),
        Err(e) => db_err(e).into_response(),
    }
}

async fn admin_post_route_h(State(s): State<Arc<CrossServerMailService>>, req: Request) -> Response {
    let b = match json_admin::<RouteBody>(&s, req).await { Ok(v) => v, Err(r) => return r };
    res_json(s.install_route(&b.route_id, &b.pair_id, &b.session_id, &b.peer_server_identity, &b.peer_server_name, &b.peer_session_id, &b.peer_title, b.peer_archived).map(|()| json!({ "ok": true })))
}

async fn admin_post_inspect_h(State(s): State<Arc<CrossServerMailService>>, req: Request) -> Response {
    let b = match json_admin::<InspectBody>(&s, req).await { Ok(v) => v, Err(r) => return r };
    // Wire-compatible dict keyed by `pair_id` (required by Python `cross_server_mail.py:607`).
    let mut pairs = serde_json::Map::new();
    s.db.read(|conn| {
        for e in &b.entries {
            pairs.insert(e.pair_id.clone(), s.build_inspect_pair_entry(conn, &e.pair_id, &e.session_id));
        }
    });
    (StatusCode::OK, Json(json!({ "pairs": Value::Object(pairs) }))).into_response()
}

async fn admin_delete_pair_h(State(s): State<Arc<CrossServerMailService>>, AxumPath(pair_id): AxumPath<String>, req: Request) -> Response {
    if let Err(e) = require_native_admin_control(&s.store, req.method(), req.headers(), req.uri().query()) { return e.into_response(); }
    s.uninstall_pair_routes(&pair_id);
    (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn client_admin_routes_streaming_sha256_relay_and_backup_restore_ledger() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(ServerStore::open(tmp.path().join("cs.sqlite3").to_str().unwrap(), "cs".into(), "admin-tok".into()).unwrap());
        let sess = store.create_session(Some("s_local".into()), "Local".into(), Backend::Claude, None, None, None, None).unwrap();
        let svc = CrossServerMailService::open(store.clone(), tmp.path().to_path_buf()).unwrap();
        let relay = RelaySupervisorHandle::spawn(svc.clone(), Duration::from_millis(50));

        let app = router_with_service(svc.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        // Client routes: chats + pair creation
        let chats: Value = client.get(format!("{base}/api/cross-server/chats")).header("x-agentsdock-token", "admin-tok").send().await.unwrap().json().await.unwrap();
        assert_eq!(chats["create_chats"], true);
        let pair: Value = client.post(format!("{base}/api/cross-server/pairs")).header("x-agentsdock-token", "admin-tok")
            .json(&json!({"source_server_identity": store.server_identity(), "source_session_id": sess.id, "target_server_identity": "srv_remote", "target_session_id": "s_rem"})).send().await.unwrap().json().await.unwrap();
        let pid = pair["pair"]["pair_id"].as_str().unwrap().to_string();

        // Install matching local route half before inbox delivery / title sync
        assert_eq!(
            client
                .post(format!("{base}/api/admin/cross-server/routes"))
                .header("x-agentsdock-token", "admin-tok")
                .json(&json!({
                    "route_id": "route_1",
                    "pair_id": pid,
                    "session_id": sess.id,
                    "peer_server_identity": "srv_remote",
                    "peer_server_name": "Remote",
                    "peer_session_id": "s_rem",
                    "peer_title": "Remote Chat"
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );

        // Verify /api/admin/cross-server/inspect returns a dict keyed by pair_id
        let pair_insp: Value = client
            .post(format!("{base}/api/admin/cross-server/inspect"))
            .header("x-agentsdock-token", "admin-tok")
            .json(&json!({"entries": [{"pair_id": pid, "session_id": sess.id}]}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(pair_insp["pairs"][&pid]["session_state"], "active");
        assert_eq!(pair_insp["pairs"][&pid]["has_route"], true);
        assert_eq!(pair_insp["pairs"][&pid]["supports_peer_archived"], true);

        // Admin route install, outbox enqueue, result delivery, backup-restore unread redelivery ledger
        let item = svc.enqueue_outbox("mail", &pid, "route_1", &sess.id, "srv_remote", "s_rem", "hi remote", None, None).unwrap();
        let iid = item["id"].as_str().unwrap().to_string();
        let att_sha = svc.stage_outbox_attachment(&iid, 0, b"payload-bytes").unwrap();
        let got_att = client.get(format!("{base}/api/admin/cross-server/outbox/{iid}/attachments/0")).header("x-agentsdock-token", "admin-tok").send().await.unwrap();
        assert_eq!(got_att.status(), StatusCode::OK);
        assert_eq!(got_att.headers().get("x-agentsdock-sha256").unwrap(), att_sha.as_str());

        // Mark delivered, then query unconfirmed delivered ledger, then apply receipt
        let _ = client.post(format!("{base}/api/admin/cross-server/outbox/{iid}/result")).header("x-agentsdock-token", "admin-tok")
            .json(&json!({"state": "delivered"})).send().await.unwrap();
        let redeliv: Value = client.post(format!("{base}/api/admin/cross-server/outbox/delivered")).header("x-agentsdock-token", "admin-tok")
            .json(&json!({"target_server_identity": "srv_remote", "pair_ids": [pid]})).send().await.unwrap().json().await.unwrap();
        assert_eq!(redeliv["items"].as_array().unwrap().len(), 1);
        assert_eq!(client.post(format!("{base}/api/admin/cross-server/receipts")).header("x-agentsdock-token", "admin-tok").json(&json!({"message_id": iid, "read_at": "2026-12-06T00:00:00Z"})).send().await.unwrap().status(), StatusCode::OK);

        // Streaming inbox attachment upload with SHA-256 verification (mismatch -> 422, match -> 200)
        let bad = client.put(format!("{base}/api/admin/cross-server/inbox/handoff_1/attachments/0")).header("x-agentsdock-token", "admin-tok").header("x-agentsdock-sha256", "0000").body("hello").send().await.unwrap();
        assert_eq!(bad.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let good_sha = hex::encode(Sha256::digest(b"hello"));
        let good = client.put(format!("{base}/api/admin/cross-server/inbox/handoff_1/attachments/0")).header("x-agentsdock-token", "admin-tok").header("x-agentsdock-sha256", &good_sha).body("hello").send().await.unwrap();
        assert_eq!(good.status(), StatusCode::OK);

        // Inbox delivery + inspect + title sync
        assert_eq!(client.post(format!("{base}/api/admin/cross-server/inbox")).header("x-agentsdock-token", "admin-tok")
            .json(&json!({"message_id": "handoff_1", "pair_id": pid, "source_server_identity": "srv_remote", "source_session_id": "s_rem", "target_session_id": sess.id, "body": "yo", "attachments": [{"filename": "hello.txt", "size": 5, "sha256": good_sha}]})).send().await.unwrap().status(), StatusCode::OK);
        let insp: Value = client.post(format!("{base}/api/admin/cross-server/inbox/inspect")).header("x-agentsdock-token", "admin-tok").json(&json!({"message_ids": ["handoff_1"]})).send().await.unwrap().json().await.unwrap();
        assert_eq!(insp["messages"]["handoff_1"]["present"], true);
        assert_eq!(client.post(format!("{base}/api/admin/cross-server/titles")).header("x-agentsdock-token", "admin-tok").json(&json!({"pair_id": pid, "source_server_identity": "srv_remote", "source_session_id": "s_rem", "target_session_id": sess.id, "title": "Synced Title"})).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(store.get_session(&sess.id).unwrap().unwrap().title, "Synced Title");

        relay.wake();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(relay.tick_count() >= 1);
        relay.shutdown();
        srv.abort();
    }

    #[tokio::test]
    async fn cross_server_chats_exposes_legacy_extra_provider_session_ids() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("cs_sid.sqlite3");
        {
            let local = agentsdock_core::storage::LocalStore::open(db.to_str().unwrap()).unwrap();
            let mut legacy_extra = std::collections::BTreeMap::new();
            legacy_extra.insert("claude_session_id".into(), json!("4c841ea8-d82d-4fc3-bff0-4f6f3168602d"));
            local
                .upsert_session(
                    "server",
                    &agentsdock_proto::Session {
                        id: "sess_00000000000000a1".into(),
                        title: "Legacy Claude".into(),
                        folder: Some("Work".into()),
                        backend: Backend::Claude,
                        provider_session_id: None,
                        extra: legacy_extra,
                        ..Default::default()
                    },
                )
                .unwrap();

            let mut internal_extra = std::collections::BTreeMap::new();
            internal_extra.insert("_group_chat_internal".into(), json!(true));
            local
                .upsert_session(
                    "server",
                    &agentsdock_proto::Session {
                        id: "sess_00000000000000a2".into(),
                        title: "Internal".into(),
                        backend: Backend::Codex,
                        extra: internal_extra,
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "cs".into(), "admin-tok".into()).unwrap());

        let svc = CrossServerMailService::open(store.clone(), tmp.path().to_path_buf()).unwrap();
        let app = router_with_service(svc);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let client = reqwest::Client::new();

        let resp: Value = client
            .get(format!("http://{addr}/api/cross-server/chats"))
            .header("x-agentsdock-token", "admin-tok")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let local_chats = resp["servers"][0]["chats"].as_array().unwrap();
        assert_eq!(local_chats.len(), 1);
        assert_eq!(local_chats[0]["id"], "sess_00000000000000a1");
        assert_eq!(local_chats[0]["provider_session_id"], "4c841ea8-d82d-4fc3-bff0-4f6f3168602d");

        // Remote payload fallback when only backend-specific session id key is present.
        let remote_formatted = format_remote_session_as_chat(&json!({
            "id": "sess_remote_1",
            "title": "Remote Cursor",
            "backend": "cursor",
            "cursor_session_id": "4c841ea8-d82d-4fc3-bff0-4f6f3168602d",
        }))
        .unwrap();
        assert_eq!(remote_formatted["provider_session_id"], "4c841ea8-d82d-4fc3-bff0-4f6f3168602d");

        srv.abort();
    }

    #[tokio::test]
    async fn cross_server_wire_parity_guards_skip_semantics_and_idempotency() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(ServerStore::open(tmp.path().join("cs2.sqlite3").to_str().unwrap(), "cs2".into(), "admin-tok".into()).unwrap());
        let active_sess = store.create_session(Some("s_act".into()), "Active".into(), Backend::Claude, None, None, None, None).unwrap();
        let arch_sess = store.create_session(Some("s_arch".into()), "Archived".into(), Backend::Claude, None, None, None, None).unwrap();
        store.patch_session(&arch_sess.id, &json!({"archived": true})).unwrap();
        let _oc_sess = store.create_session(Some("s_oc".into()), "OC".into(), Backend::OpenCode, None, None, None, None).unwrap();
        let svc = CrossServerMailService::open(store.clone(), tmp.path().to_path_buf()).unwrap();

        let app = router_with_service(svc.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        // 1. admin_get_session_h rejects archived & OpenCode with 409, exposes backend on active
        assert_eq!(client.get(format!("{base}/api/admin/cross-server/sessions/s_arch")).header("x-agentsdock-token", "admin-tok").send().await.unwrap().status(), StatusCode::CONFLICT);
        assert_eq!(client.get(format!("{base}/api/admin/cross-server/sessions/s_oc")).header("x-agentsdock-token", "admin-tok").send().await.unwrap().status(), StatusCode::CONFLICT);
        let ok_s: Value = client.get(format!("{base}/api/admin/cross-server/sessions/s_act")).header("x-agentsdock-token", "admin-tok").send().await.unwrap().json().await.unwrap();
        assert_eq!(ok_s["backend"], "claude");

        // 2. deliver_inbox returns 409 (not 403) when route is missing, 503 when attachment missing
        let missing_route = client
            .post(format!("{base}/api/admin/cross-server/inbox"))
            .header("x-agentsdock-token", "admin-tok")
            .json(&json!({"message_id": "m_noroute", "pair_id": "p_none", "source_server_identity": "srv_x", "source_session_id": "sx", "target_session_id": active_sess.id, "body": "hi"}))
            .send()
            .await
            .unwrap();
        assert_eq!(missing_route.status(), StatusCode::CONFLICT);

        svc.install_route("rt_1", "pair_x", &active_sess.id, "srv_x", "PeerX", "sx", "Peer Chat", false).unwrap();
        let missing_att = client
            .post(format!("{base}/api/admin/cross-server/inbox"))
            .header("x-agentsdock-token", "admin-tok")
            .json(&json!({"message_id": "m_noatt", "pair_id": "pair_x", "source_server_identity": "srv_x", "source_session_id": "sx", "target_session_id": active_sess.id, "body": "hi", "attachments": [{"filename": "a.bin", "size": 4, "sha256": "deadbeef"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(missing_att.status(), StatusCode::SERVICE_UNAVAILABLE);

        // 3. Outbox query accepts attachments=1; hub skip semantics don't increment attempts; failed emits timeline event
        let item = svc.enqueue_outbox("mail", "pair_x", "rt_1", &active_sess.id, "srv_x", "sx", "hello", None, None).unwrap();
        let iid = item["id"].as_str().unwrap().to_string();
        let ob_1: Value = client.get(format!("{base}/api/admin/cross-server/outbox?attachments=1&hub=hub_other")).header("x-agentsdock-token", "admin-tok").send().await.unwrap().json().await.unwrap();
        assert_eq!(ob_1["items"].as_array().unwrap().len(), 1);
        assert_eq!(
            client.post(format!("{base}/api/admin/cross-server/outbox/{iid}/result"))
                .header("x-agentsdock-token", "admin-tok")
                .json(&json!({"state": "pending", "hub": "hub_other", "error": "", "retry_after": 0.0}))
                .send().await.unwrap().status(),
            StatusCode::OK
        );
        let ob_skipped: Value = client.get(format!("{base}/api/admin/cross-server/outbox?attachments=1&hub=hub_other")).header("x-agentsdock-token", "admin-tok").send().await.unwrap().json().await.unwrap();
        assert_eq!(ob_skipped["items"].as_array().unwrap().len(), 0, "skipped item must be hidden from that hub");
        let ob_owner: Value = client.get(format!("{base}/api/admin/cross-server/outbox?attachments=1&hub=hub_real")).header("x-agentsdock-token", "admin-tok").send().await.unwrap().json().await.unwrap();
        assert_eq!(ob_owner["items"].as_array().unwrap().len(), 1);
        assert_eq!(ob_owner["items"][0]["attempts"], 0, "hub skip must not increment attempts");

        let _ = client.post(format!("{base}/api/admin/cross-server/outbox/{iid}/result"))
            .header("x-agentsdock-token", "admin-tok")
            .json(&json!({"state": "failed", "error": "permanent reject"}))
            .send().await.unwrap();
        let evs = store.load_all_events_asc(&active_sess.id).unwrap();
        assert!(evs.iter().any(|e| e.event_type == "chat_conversation_message_failed" && e.handoff_id.as_deref() == Some(iid.as_str())));

        // 4. POST /api/cross-server/chats normalizes cwd: "", rejects opencode, checks client_request_id hash
        let c1: Value = client.post(format!("{base}/api/cross-server/chats")).header("x-agentsdock-token", "admin-tok")
            .json(&json!({"server_identity": store.server_identity(), "title": "NewLocal", "cwd": "", "backend": "claude", "client_request_id": "cid_001"}))
            .send().await.unwrap().json().await.unwrap();
        assert!(!c1["session"]["cwd"].as_str().unwrap_or("").is_empty(), "empty cwd must resolve to default_cwd");
        let c1_mismatch = client.post(format!("{base}/api/cross-server/chats")).header("x-agentsdock-token", "admin-tok")
            .json(&json!({"server_identity": store.server_identity(), "title": "DifferentTitle", "cwd": "", "backend": "claude", "client_request_id": "cid_001"}))
            .send().await.unwrap();
        assert_eq!(c1_mismatch.status(), StatusCode::CONFLICT);
        let c_oc = client.post(format!("{base}/api/cross-server/chats")).header("x-agentsdock-token", "admin-tok")
            .json(&json!({"server_identity": store.server_identity(), "title": "BadOC", "backend": "opencode"}))
            .send().await.unwrap();
        assert_eq!(c_oc.status(), StatusCode::CONFLICT);

        srv.abort();
    }
}
