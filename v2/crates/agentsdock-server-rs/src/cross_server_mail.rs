//! Cross-server mail relay, 5 client routes, 14 admin routes, 64 MiB streaming attachments
//! with SHA-256 verification, title/receipt sync, and backup-restore unread redelivery (`F-05`).

use crate::auth_middleware::{require_native_admin_control, ApiError};
use crate::store::ServerStore;
use crate::surfaces_folders::{check_auth, default_state_dir};
use crate::unified_db::UnifiedMetaDb;
use agentsdock_proto::Backend;
use anyhow::Result;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use chrono::{Duration as ChronoDuration, Utc};
use futures_util::StreamExt;
use parking_lot::Mutex;
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use uuid::Uuid;

pub const MAX_CROSS_SERVER_ATTACHMENT_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_ATTACHMENT_SLOTS: usize = 16;
pub const OUTBOX_WAIT_MAX_SECS: f64 = 55.0;
pub const CROSS_SERVER_STATE_VERSION: i64 = 2;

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
        let wake = service.outbox_notify.clone();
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
        let wake = service.outbox_notify.clone();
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

    pub fn wake(&self) { self.wake.notify_waiters(); }
    pub fn tick_count(&self) -> u64 { self.ticks.load(Ordering::Acquire) }

    pub fn shutdown(&self) {
        self.running.store(false, Ordering::Release);
        self.wake.notify_waiters();
        if let Some(h) = self.task.lock().take() { h.abort(); }
    }
}

impl Drop for RelaySupervisorHandle {
    fn drop(&mut self) { self.shutdown(); }
}

pub struct CrossServerMailService {
    store: Arc<ServerStore>,
    state_dir: PathBuf,
    db: Arc<UnifiedMetaDb>,
    pub outbox_notify: Arc<Notify>,
    remote_mgr: parking_lot::RwLock<Option<Arc<crate::remote_servers_api::RemoteServerManager>>>,
    mailbox: parking_lot::RwLock<Option<Arc<crate::mailbox_cross_chat::CrossChatMailbox>>>,
}

impl CrossServerMailService {
    pub fn open(store: Arc<ServerStore>, state_dir: PathBuf) -> Result<Arc<Self>> {
        let db = UnifiedMetaDb::open_for_state_dir(&state_dir)?;
        db.init_subsystem_once("cross_server_mail", |conn| conn.execute_batch(SCHEMA_SQL))?;
        db.migrate_legacy_file_once(
            "cross_server_mail",
            &state_dir.join("cross_server_mail.sqlite3"),
            CROSS_SERVER_MAIL_TABLES,
        )?;
        Ok(Arc::new(Self {
            store,
            state_dir,
            db,
            outbox_notify: Arc::new(Notify::new()),
            remote_mgr: parking_lot::RwLock::new(None),
            mailbox: parking_lot::RwLock::new(None),
        }))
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

    pub fn enqueue_outbox(&self, kind: &str, pair_id: &str, route_id: &str, source_sid: &str, target_srv: &str, target_sid: &str, body: &str, idempotency_key: Option<&str>, attachments: Option<Vec<Value>>) -> Result<Value, ApiError> {
        if !matches!(kind, "mail" | "read" | "title") { return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid outbox kind")); }
        let (id, now) = (new_id(if kind == "title" { "title" } else { "handoff" }), Utc::now().to_rfc3339());
        let ikey = idempotency_key.unwrap_or(&id);
        let att_json = attachments.as_ref().filter(|a| !a.is_empty()).map(|a| serde_json::to_string(a).unwrap_or_default());
        self.db.write(|conn| {
            if kind == "title" {
                let _ = conn.execute("UPDATE cross_server_outbox SET state='failed', error='replaced by a newer title', finished_at=?1 WHERE kind='title' AND route_id=?2 AND state='pending'", params![now, route_id]);
            }
            conn.execute("INSERT INTO cross_server_outbox (id,kind,pair_id,route_id,source_session_id,source_title,source_run_id,idempotency_key,target_server_identity,target_session_id,body,message_id,created_at,next_attempt_at,state,attachments_json) VALUES (?1,?2,?3,?4,?5,'','',?6,?7,?8,?9,?1,?10,?10,'pending',?11)", params![id, kind, pair_id, route_id, source_sid, ikey, target_srv, target_sid, body, now, att_json])
        }).map_err(db_err)?;
        self.outbox_notify.notify_waiters();
        Ok(json!({ "id": id, "message_id": id, "kind": kind, "pair_id": pair_id, "route_id": route_id, "state": "pending", "created_at": now }))
    }

    pub fn stage_outbox_attachment(&self, item_id: &str, index: usize, data: &[u8]) -> Result<String, ApiError> {
        if data.len() as u64 > MAX_CROSS_SERVER_ATTACHMENT_BYTES { return Err(ApiError::detail(StatusCode::PAYLOAD_TOO_LARGE, "the attachment is too large")); }
        let path = self.attachment_path("outbox", item_id, index)?;
        if let Some(p) = path.parent() { fs::create_dir_all(p).map_err(db_err)?; }
        fs::write(&path, data).map_err(db_err)?;
        Ok(hex::encode(Sha256::digest(data)))
    }

    pub fn due_outbox(&self, limit: i64, with_attachments: bool) -> Vec<Value> {
        let now = Utc::now().to_rfc3339();
        self.db.read(|conn| {
            let sql = if with_attachments {
                "SELECT id,kind,pair_id,route_id,source_session_id,target_server_identity,target_session_id,body,message_id,attempts,created_at,next_attempt_at,attachments_json FROM cross_server_outbox WHERE state='pending' AND next_attempt_at<=?1 ORDER BY next_attempt_at ASC, created_at ASC LIMIT ?2"
            } else {
                "SELECT id,kind,pair_id,route_id,source_session_id,target_server_identity,target_session_id,body,message_id,attempts,created_at,next_attempt_at,attachments_json FROM cross_server_outbox WHERE state='pending' AND attachments_json IS NULL AND next_attempt_at<=?1 ORDER BY next_attempt_at ASC, created_at ASC LIMIT ?2"
            };
            let Ok(mut stmt) = conn.prepare(sql) else { return Vec::new(); };
            stmt.query_map(params![now, limit.clamp(1, 100)], |r| {
                let att: Value = r.get::<_, Option<String>>(12)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!([]));
                Ok(json!({ "id": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?, "pair_id": r.get::<_, String>(2)?, "route_id": r.get::<_, String>(3)?, "source_session_id": r.get::<_, String>(4)?, "target_server_identity": r.get::<_, String>(5)?, "target_session_id": r.get::<_, String>(6)?, "body": r.get::<_, String>(7)?, "message_id": r.get::<_, String>(8)?, "attempts": r.get::<_, i64>(9)?, "created_at": r.get::<_, String>(10)?, "next_attempt_at": r.get::<_, String>(11)?, "attachments": att }))
            }).ok().map(|rows| rows.filter_map(Result::ok).collect()).unwrap_or_default()
        })
    }

    pub fn wake_outbox(&self, target_srv: &str) -> usize {
        let now = Utc::now().to_rfc3339();
        let n = self.db.write(|conn| {
            conn.execute("UPDATE cross_server_outbox SET next_attempt_at=?1 WHERE state='pending' AND target_server_identity=?2 AND next_attempt_at>?1", params![now, target_srv]).unwrap_or(0)
        });
        if n > 0 { self.outbox_notify.notify_waiters(); }
        n
    }

    pub fn unconfirmed_delivered_mail(&self, target_srv: &str, pair_ids: Option<&[String]>) -> Vec<Value> {
        let rows: Vec<Value> = self.db.read(|conn| {
            let Ok(mut stmt) = conn.prepare("SELECT id,pair_id,route_id,source_session_id,target_session_id,body,message_id,created_at,attachments_json FROM cross_server_outbox WHERE kind='mail' AND state='delivered' AND read_at IS NULL AND target_server_identity=?1 ORDER BY created_at ASC, id ASC LIMIT 500") else { return Vec::new(); };
            stmt.query_map([target_srv], |r| {
                let pid = r.get::<_, String>(1)?;
                let att: Value = r.get::<_, Option<String>>(8)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!([]));
                Ok(json!({ "id": r.get::<_, String>(0)?, "pair_id": pid, "route_id": r.get::<_, String>(2)?, "source_session_id": r.get::<_, String>(3)?, "target_session_id": r.get::<_, String>(4)?, "body": r.get::<_, String>(5)?, "message_id": r.get::<_, String>(6)?, "created_at": r.get::<_, String>(7)?, "attachments": att }))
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
        self.db.write(|conn| {
            let exists: Option<String> = conn.query_row("SELECT state FROM cross_server_outbox WHERE id=?1", [item_id], |r| r.get(0)).optional().map_err(db_err)?;
            if exists.as_deref() != Some("pending") { return Ok(()); }
            let now = Utc::now();
            match state {
                "pending" => {
                    let due = (now + ChronoDuration::milliseconds((retry_after.max(0.0) * 1000.0) as i64)).to_rfc3339();
                    conn.execute("UPDATE cross_server_outbox SET attempts=attempts+1, next_attempt_at=?1, error=?2 WHERE id=?3", params![due, error, item_id]).map_err(db_err)?;
                }
                "delivered" | "failed" => {
                    conn.execute("UPDATE cross_server_outbox SET state=?1, error=?2, finished_at=?3 WHERE id=?4", params![state, error, now.to_rfc3339(), item_id]).map_err(db_err)?;
                }
                _ => return Err(ApiError::detail(StatusCode::BAD_REQUEST, "Invalid outbox result")),
            }
            Ok(())
        })
    }

    pub fn deliver_inbox(&self, msg_id: &str, pair_id: &str, src_srv: &str, src_name: &str, src_sid: &str, dst_sid: &str, body: &str, attachments: Option<&[Value]>) -> Result<(), ApiError> {
        if self.store.get_session(dst_sid).map_err(db_err)?.is_none() { return Err(ApiError::detail(StatusCode::NOT_FOUND, "target session not found")); }
        if let Some(atts) = attachments {
            for (idx, att) in atts.iter().enumerate() {
                if let Some(expected_sha) = att.get("sha256").and_then(Value::as_str) {
                    let path = self.attachment_path("inbox", msg_id, idx)?;
                    let bytes = fs::read(&path).map_err(|_| ApiError::detail(StatusCode::CONFLICT, "missing uploaded attachment"))?;
                    let actual = hex::encode(Sha256::digest(&bytes));
                    if !actual.eq_ignore_ascii_case(expected_sha) {
                        return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "attachment sha256 mismatch"));
                    }
                }
            }
        }
        let att_json = attachments.filter(|a| !a.is_empty()).map(|a| serde_json::to_string(a).unwrap_or_default());
        self.db.write(|conn| {
            conn.execute("INSERT OR IGNORE INTO cross_server_inbox (message_id,pair_id,source_server_identity,source_server_name,source_session_id,target_session_id,body,attachments_json,created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)", params![msg_id, pair_id, src_srv, src_name, src_sid, dst_sid, body, att_json, Utc::now().to_rfc3339()])
        }).map_err(db_err)?;
        // Immediately reserve & notify a coalesced wake on the destination session mailbox.
        if let Some(mb) = self.mailbox.read().clone() {
            mb.notify_external_mail_wake(dst_sid);
        }
        Ok(())
    }

    pub fn accept_receipt(&self, message_id: &str, read_at: &str) -> Result<(), ApiError> {
        let changed = self.db.write(|conn| conn.execute("UPDATE cross_server_outbox SET read_at=COALESCE(read_at,?1) WHERE id=?2 AND kind='mail'", params![read_at, message_id])).map_err(db_err)?;
        if changed == 0 { return Err(ApiError::detail(StatusCode::NOT_FOUND, "No message with this id was sent from this server")); }
        Ok(())
    }

    pub fn accept_title(&self, session_id: &str, title: &str, route_id: Option<&str>) -> Result<(), ApiError> {
        let clean = title.trim();
        if clean.is_empty() { return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "empty title")); }
        let _ = self.store.patch_session(session_id, &json!({ "title": clean })).map_err(|_| ApiError::detail(StatusCode::NOT_FOUND, "session not found"))?;
        if let Some(rid) = route_id {
            self.db.write(|conn| {
                let _ = conn.execute("UPDATE cross_server_routes SET peer_title=?1 WHERE route_id=?2", params![clean, rid]);
            });
        }
        Ok(())
    }

    pub fn install_route(&self, route_id: &str, pair_id: &str, session_id: &str, peer_srv: &str, peer_name: &str, peer_sid: &str, peer_title: &str, peer_archived: bool) -> Result<(), ApiError> {
        self.db.write(|conn| {
            if let Some(existing) = conn.query_row("SELECT route_id FROM cross_server_routes WHERE pair_id=?1 AND session_id=?2", params![pair_id, session_id], |r| r.get::<_, String>(0)).optional().map_err(db_err)? {
                if existing != route_id { return Err(ApiError::detail(StatusCode::CONFLICT, "This chat already has another route for the pair")); }
                conn.execute("UPDATE cross_server_routes SET peer_title=?1, peer_server_name=?2, peer_archived=?3 WHERE route_id=?4", params![peer_title, peer_name, i64::from(peer_archived), route_id]).map_err(db_err)?;
                return Ok(());
            }
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM cross_server_routes WHERE session_id=?1", [session_id], |r| r.get(0)).unwrap_or(0);
            let alias = format!("remote{}", count + 1);
            conn.execute("INSERT INTO cross_server_routes (route_id,pair_id,session_id,alias,peer_server_identity,peer_server_name,peer_session_id,peer_title,created_at,peer_archived) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)", params![route_id, pair_id, session_id, alias, peer_srv, peer_name, peer_sid, peer_title, Utc::now().to_rfc3339(), i64::from(peer_archived)]).map_err(db_err)?;
            Ok(())
        })
    }

    pub fn uninstall_pair_routes(&self, pair_id: &str) {
        self.db.write(|conn| {
            let _ = conn.execute("DELETE FROM cross_server_routes WHERE pair_id=?1", [pair_id]);
            let _ = conn.execute("UPDATE cross_server_outbox SET state='failed', error='This chat pair was removed.', finished_at=?1 WHERE pair_id=?2 AND state='pending'", params![Utc::now().to_rfc3339(), pair_id]);
        });
    }

    /// Delivers a cross-server mail payload over the pooled QUIC mTLS `MuxTunnel` when the peer
    /// advertises ADK2 QUIC, falling back transparently to plain HTTP for legacy Python Hubs.
    pub async fn deliver_via_federation(
        &self,
        quic_target: Option<&crate::federation_quic::QuicFederationTarget>,
        http_url: &str,
        remote_token: &str,
        payload: &Value,
    ) -> Result<(u16, Vec<u8>), ApiError> {
        let body = serde_json::to_vec(payload).map_err(|e| ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("x-agentsdock-token".to_string(), remote_token.to_string()),
        ];
        crate::federation_quic::FederationQuicPool::global()
            .post_json_or_http(quic_target, http_url, &headers, &body)
            .await
            .map_err(|e| ApiError::detail(StatusCode::BAD_GATEWAY, format!("cross-server delivery failed: {e}")))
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

    /// Actively pushes due outbox entries to their target peer Hubs over QUIC `MuxTunnel`
    /// (falling back to HTTP automatically when the peer lacks QUIC).
    pub async fn deliver_due_outbox_once(&self) -> usize {
        let Some(remote_mgr) = self.remote_mgr.read().clone() else {
            return 0;
        };
        let items = self.due_outbox(20, true);
        let mut delivered = 0usize;
        for item in items {
            let item_id = item["id"].as_str().unwrap_or("").to_string();
            let kind = item["kind"].as_str().unwrap_or("mail");
            let target_srv = item["target_server_identity"].as_str().unwrap_or("");
            let attempts = item["attempts"].as_i64().unwrap_or(0).max(0) as u32;
            let Some(remote) = remote_mgr.find_by_server_identity(target_srv) else {
                continue;
            };
            let quic_target = remote.quic_federation_target();
            let base_http = remote_mgr.target_base_http(&remote);
            let msg_id = item["message_id"].as_str().unwrap_or(&item_id);

            // Upload any staged binary attachments before delivering the mail envelope.
            let mut att_failed = false;
            if let Some(atts) = item["attachments"].as_array() {
                for (idx, _att) in atts.iter().enumerate() {
                    if let Ok(path) = self.attachment_path("outbox", &item_id, idx) {
                        if let Ok(bytes) = fs::read(&path) {
                            let att_path = format!("/api/admin/cross-server/inbox/{msg_id}/attachments/{idx}");
                            let upload_ok = if let Some(ref qt) = quic_target {
                                crate::federation_quic::FederationQuicPool::global()
                                    .proxy_http(
                                        qt,
                                        crate::federation_quic::FedHttpRequest {
                                            auth_token: remote.token.clone(),
                                            method: "PUT".into(),
                                            path_and_query: att_path.clone(),
                                            headers: vec![
                                                ("content-type".into(), "application/octet-stream".into()),
                                                ("x-agentsdock-token".into(), remote.token.clone()),
                                            ],
                                            priority: agentsdock_proto::Priority::P4BackgroundBulk as u8,
                                            body: bytes.clone(),
                                        },
                                    )
                                    .await
                                    .is_ok_and(|r| (200..300).contains(&r.status))
                            } else {
                                reqwest::Client::new()
                                    .put(format!("{base_http}{att_path}"))
                                    .header("X-AgentsDock-Token", &remote.token)
                                    .body(bytes)
                                    .timeout(Duration::from_secs(15))
                                    .send()
                                    .await
                                    .is_ok_and(|r| r.status().is_success())
                            };
                            if !upload_ok {
                                att_failed = true;
                                break;
                            }
                        }
                    }
                }
            }
            if att_failed {
                let backoff = (2u64 << attempts.min(5)) as f64;
                let _ = self.record_outbox_result(&item_id, "pending", Some("attachment upload failed"), backoff);
                continue;
            }

            let (path, payload) = match kind {
                "read" => (
                    "/api/admin/cross-server/receipts",
                    json!({
                        "message_id": msg_id,
                        "read_at": Utc::now().to_rfc3339(),
                    }),
                ),
                "title" => (
                    "/api/admin/cross-server/titles",
                    json!({
                        "session_id": item["target_session_id"],
                        "title": item["body"],
                        "route_id": item["route_id"],
                    }),
                ),
                _ => (
                    "/api/admin/cross-server/inbox",
                    json!({
                        "message_id": msg_id,
                        "pair_id": item["pair_id"],
                        "source_server_identity": self.store.server_identity(),
                        "source_server_name": self.store.server_name(),
                        "source_session_id": item["source_session_id"],
                        "target_session_id": item["target_session_id"],
                        "body": item["body"],
                        "attachments": item["attachments"],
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
                    let backoff = (2u64 << attempts.min(5)) as f64;
                    let msg = format!("peer temporary error ({status}): {}", String::from_utf8_lossy(&body));
                    let _ = self.record_outbox_result(&item_id, "pending", Some(&msg), backoff);
                }
                Err(e) => {
                    let backoff = (2u64 << attempts.min(5)) as f64;
                    let _ = self.record_outbox_result(&item_id, "pending", Some(&format!("{e:?}")), backoff);
                }
            }
        }
        delivered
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

#[derive(Deserialize, Default)]
struct OutboxQuery { #[serde(default)] wait: f64, #[serde(default)] attachments: bool }
#[derive(Deserialize)]
struct WakeBody { target_server_identity: String }
#[derive(Deserialize)]
struct DeliveredBody { target_server_identity: String, #[serde(default)] pair_ids: Option<Vec<String>> }
#[derive(Deserialize)]
struct InboxInspectBody { message_ids: Vec<String> }
#[derive(Deserialize)]
struct ResultBody { state: String, #[serde(default)] error: Option<String>, #[serde(default)] retry_after: f64 }
#[derive(Deserialize)]
struct DeliveryBody { message_id: String, pair_id: String, source_server_identity: String, #[serde(default)] source_server_name: String, source_session_id: String, target_session_id: String, body: String, #[serde(default)] attachments: Option<Vec<Value>> }
#[derive(Deserialize)]
struct ReceiptBody { message_id: String, read_at: String }
#[derive(Deserialize)]
struct TitleBody { session_id: String, title: String, #[serde(default)] route_id: Option<String> }
#[derive(Deserialize)]
struct RouteBody { route_id: String, pair_id: String, session_id: String, peer_server_identity: String, #[serde(default)] peer_server_name: String, peer_session_id: String, peer_title: String, #[serde(default)] peer_archived: bool }
#[derive(Deserialize)]
struct InspectEntry { pair_id: String, session_id: String }
#[derive(Deserialize)]
struct InspectBody { entries: Vec<InspectEntry> }
#[derive(Deserialize)]
struct CreateChatBody { server_identity: String, title: String, folder: Option<String>, cwd: Option<String>, backend: Option<String>, model: Option<String>, effort: Option<String>, client_request_id: Option<String> }
#[derive(Deserialize)]
struct CreatePairBody { source_server_identity: String, source_session_id: String, target_server_identity: String, target_session_id: String }
#[derive(Deserialize)]
struct ListPairsQuery { server_identity: String, session_id: String }

async fn json_admin<T: for<'de> Deserialize<'de>>(svc: &CrossServerMailService, req: Request) -> Result<T, Response> {
    if let Err(e) = require_native_admin_control(&svc.store, req.method(), req.headers(), req.uri().query()) { return Err(e.into_response()); }
    let bytes = axum::body::to_bytes(req.into_body(), 2 * 1024 * 1024).await.map_err(|_| ApiError::detail(StatusCode::BAD_REQUEST, "invalid body").into_response())?;
    serde_json::from_slice(&bytes).map_err(|e| ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, format!("invalid json: {e}")).into_response())
}

async fn client_list_chats_h(State(s): State<Arc<CrossServerMailService>>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&s.store, &h) { return r; }
    let local_chats: Vec<Value> = s.store.list_sessions().unwrap_or_default().into_iter().map(|c| json!({ "id": c.id, "title": c.title, "folder": c.folder, "archived": c.archived })).collect();
    let mut servers = vec![json!({
        "server_identity": s.store.server_identity(),
        "name": s.store.server_name(),
        "chats": local_chats,
        "hidden": false,
        "group_chats_supported": true,
        "default_cwd": "",
    })];

    let remote_mgr = s.remote_mgr.read().clone();
    if let Some(remote_mgr) = remote_mgr {
        let remotes = remote_mgr.list_records();
        let futs = remotes.into_iter().map(|remote| {
            let base_http = remote_mgr.target_base_http(&remote);
            async move {
                let quic_target = remote.quic_federation_target();
                let resp_bytes = if let Some(ref qt) = quic_target {
                    crate::federation_quic::FederationQuicPool::global()
                        .proxy_http_with_timeout(
                            qt,
                            crate::federation_quic::FedHttpRequest {
                                auth_token: remote.token.clone(),
                                method: "GET".into(),
                                path_and_query: "/api/sessions".into(),
                                headers: vec![("x-agentsdock-token".into(), remote.token.clone())],
                                priority: agentsdock_proto::Priority::P2Metadata as u8,
                                body: Vec::new(),
                            },
                            Duration::from_secs(2),
                        )
                        .await
                        .ok()
                        .filter(|r| r.status == 200)
                        .map(|r| r.body)
                } else {
                    None
                };
                let body = match resp_bytes {
                    Some(b) => Some(b),
                    None => match reqwest::Client::new()
                        .get(format!("{base_http}/api/sessions"))
                        .header("X-AgentsDock-Token", &remote.token)
                        .timeout(Duration::from_secs(2))
                        .send()
                        .await
                    {
                        Ok(r) if r.status().is_success() => r.bytes().await.ok().map(|b| b.to_vec()),
                        _ => None,
                    },
                };
                let parsed: Value = body.and_then(|b| serde_json::from_slice(&b).ok())?;
                let raw_list = parsed
                    .get("sessions")
                    .and_then(Value::as_array)
                    .or_else(|| parsed.as_array())?;
                let chats: Vec<Value> = raw_list
                    .iter()
                    .filter_map(|c| {
                        let id = c.get("id")?.as_str()?;
                        Some(json!({
                            "id": id,
                            "title": c.get("title").and_then(Value::as_str).unwrap_or("Untitled"),
                            "folder": c.get("folder").cloned().unwrap_or(Value::Null),
                            "archived": c.get("archived").and_then(Value::as_bool).unwrap_or(false),
                        }))
                    })
                    .collect();
                let identity = remote
                    .peer_server_identity
                    .clone()
                    .unwrap_or_else(|| remote.id.clone());
                Some(json!({
                    "server_identity": identity,
                    "remote_id": remote.id,
                    "name": remote.name,
                    "chats": chats,
                    "hidden": remote.hidden,
                    "group_chats_supported": true,
                    "default_cwd": "",
                }))
            }
        });
        for entry in futures_util::future::join_all(futs).await.into_iter().flatten() {
            servers.push(entry);
        }
    }
    (StatusCode::OK, Json(json!({ "servers": servers, "create_chats": true }))).into_response()
}

async fn client_create_chat_h(State(s): State<Arc<CrossServerMailService>>, h: HeaderMap, Json(b): Json<CreateChatBody>) -> Response {
    if let Err(r) = check_auth(&s.store, &h) { return r; }
    if b.server_identity != s.store.server_identity() { return ApiError::detail(StatusCode::CONFLICT, "that server is unreachable or does not support cross-server mail").into_response(); }
    if let Some(ref cid) = b.client_request_id {
        let existing = s.db.read(|conn| {
            conn.query_row("SELECT session_json FROM cross_server_chat_creations WHERE client_request_id=?1", [cid], |r| r.get::<_, String>(0)).optional().unwrap_or(None)
        });
        if let Some(existing) = existing {
            if let Ok(sess) = serde_json::from_str::<Value>(&existing) { return (StatusCode::OK, Json(json!({ "session": sess, "deduplicated": true }))).into_response(); }
        }
    }
    let backend = match b.backend.as_deref().unwrap_or("claude") { "codex" => Backend::Codex, "gemini" => Backend::Gemini, "cursor" => Backend::Cursor, "opencode" => Backend::OpenCode, _ => Backend::Claude };
    let sess = match s.store.create_session(None, b.title, backend, b.folder, b.cwd, b.model, b.effort) { Ok(c) => c, Err(e) => return db_err(e).into_response() };
    let val = serde_json::to_value(&sess).unwrap_or_else(|_| json!({ "id": sess.id }));
    if let Some(ref cid) = b.client_request_id {
        s.db.write(|conn| {
            let _ = conn.execute("INSERT OR IGNORE INTO cross_server_chat_creations (client_request_id,server_identity,session_json,created_at) VALUES (?1,?2,?3,?4)", params![cid, b.server_identity, val.to_string(), Utc::now().to_rfc3339()]);
        });
    }
    (StatusCode::OK, Json(json!({ "session": val }))).into_response()
}

async fn client_create_pair_h(State(s): State<Arc<CrossServerMailService>>, h: HeaderMap, Json(b): Json<CreatePairBody>) -> Response {
    if let Err(r) = check_auth(&s.store, &h) { return r; }
    if b.source_server_identity == b.target_server_identity { return ApiError::detail(StatusCode::BAD_REQUEST, "chats on the same server use @Chat routes").into_response(); }
    let res: Result<(Value, bool), ApiError> = s.db.write(|conn| {
        let existing = conn.query_row("SELECT pair_id,a_server_identity,a_session_id,a_route_id,b_server_identity,b_session_id,b_route_id FROM cross_server_pairs WHERE (a_server_identity=?1 AND a_session_id=?2 AND b_server_identity=?3 AND b_session_id=?4) OR (a_server_identity=?3 AND a_session_id=?4 AND b_server_identity=?1 AND b_session_id=?2)", params![b.source_server_identity, b.source_session_id, b.target_server_identity, b.target_session_id], |r| Ok(json!({ "pair_id": r.get::<_, String>(0)?, "a_server_identity": r.get::<_, String>(1)?, "a_session_id": r.get::<_, String>(2)?, "a_route_id": r.get::<_, String>(3)?, "b_server_identity": r.get::<_, String>(4)?, "b_session_id": r.get::<_, String>(5)?, "b_route_id": r.get::<_, String>(6)? }))).optional().unwrap_or(None);
        if let Some(pair) = existing { return Ok((pair, false)); }
        let (pid, a_rid, b_rid, now) = (new_id("pair"), new_id("route"), new_id("route"), Utc::now().to_rfc3339());
        conn.execute("INSERT INTO cross_server_pairs (pair_id,a_server_identity,a_session_id,a_route_id,b_server_identity,b_session_id,b_route_id,created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)", params![pid, b.source_server_identity, b.source_session_id, a_rid, b.target_server_identity, b.target_session_id, b_rid, now]).map_err(db_err)?;
        let pair = json!({ "pair_id": pid, "a_server_identity": b.source_server_identity, "a_session_id": b.source_session_id, "a_route_id": a_rid, "b_server_identity": b.target_server_identity, "b_session_id": b.target_session_id, "b_route_id": b_rid, "created_at": now });
        Ok((pair, true))
    });
    match res {
        Ok((pair, created)) => (StatusCode::OK, Json(json!({ "pair": pair, "created": created }))).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn client_list_pairs_h(State(s): State<Arc<CrossServerMailService>>, Query(q): Query<ListPairsQuery>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&s.store, &h) { return r; }
    let pairs: Vec<Value> = s.db.read(|conn| {
        let Ok(mut stmt) = conn.prepare("SELECT pair_id,a_server_identity,a_session_id,a_route_id,b_server_identity,b_session_id,b_route_id,created_at FROM cross_server_pairs WHERE (a_server_identity=?1 AND a_session_id=?2) OR (b_server_identity=?1 AND b_session_id=?2) ORDER BY created_at ASC") else { return Vec::new(); };
        stmt.query_map(params![q.server_identity, q.session_id], |r| Ok(json!({ "pair_id": r.get::<_, String>(0)?, "a_server_identity": r.get::<_, String>(1)?, "a_session_id": r.get::<_, String>(2)?, "a_route_id": r.get::<_, String>(3)?, "b_server_identity": r.get::<_, String>(4)?, "b_session_id": r.get::<_, String>(5)?, "b_route_id": r.get::<_, String>(6)?, "created_at": r.get::<_, String>(7)? }))).ok().map(|rs| rs.filter_map(Result::ok).collect()).unwrap_or_default()
    });
    (StatusCode::OK, Json(json!({ "pairs": pairs }))).into_response()
}

async fn client_delete_pair_h(State(s): State<Arc<CrossServerMailService>>, AxumPath(pair_id): AxumPath<String>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&s.store, &h) { return r; }
    let deleted = s.db.write(|conn| conn.execute("DELETE FROM cross_server_pairs WHERE pair_id=?1", [&pair_id]).unwrap_or(0));
    if deleted == 0 { return ApiError::detail(StatusCode::NOT_FOUND, "chat pair was not found").into_response(); }
    s.uninstall_pair_routes(&pair_id);
    (StatusCode::OK, Json(json!({ "ok": true, "pair_id": pair_id, "unreachable_server_identities": [] }))).into_response()
}

async fn admin_get_outbox_h(State(s): State<Arc<CrossServerMailService>>, Query(q): Query<OutboxQuery>, req: Request) -> Response {
    if let Err(e) = require_native_admin_control(&s.store, req.method(), req.headers(), req.uri().query()) { return e.into_response(); }
    let mut items = s.due_outbox(20, q.attachments);
    if items.is_empty() && q.wait > 0.0 {
        let dur = Duration::from_secs_f64(q.wait.clamp(0.0, OUTBOX_WAIT_MAX_SECS));
        let _ = tokio::time::timeout(dur, s.outbox_notify.notified()).await;
        items = s.due_outbox(20, q.attachments);
    }
    (StatusCode::OK, Json(json!({ "items": items, "state_version": CROSS_SERVER_STATE_VERSION, "server_identity": s.store.server_identity() }))).into_response()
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
    res_json(s.record_outbox_result(&item_id, &b.state, b.error.as_deref(), b.retry_after).map(|()| json!({ "ok": true })))
}

async fn admin_post_inbox_h(State(s): State<Arc<CrossServerMailService>>, req: Request) -> Response {
    let b = match json_admin::<DeliveryBody>(&s, req).await { Ok(v) => v, Err(r) => return r };
    res_json(s.deliver_inbox(&b.message_id, &b.pair_id, &b.source_server_identity, &b.source_server_name, &b.source_session_id, &b.target_session_id, &b.body, b.attachments.as_deref()).map(|()| json!({ "ok": true })))
}

async fn admin_post_receipt_h(State(s): State<Arc<CrossServerMailService>>, req: Request) -> Response {
    let b = match json_admin::<ReceiptBody>(&s, req).await { Ok(v) => v, Err(r) => return r };
    res_json(s.accept_receipt(&b.message_id, &b.read_at).map(|()| json!({ "ok": true })))
}

async fn admin_post_title_h(State(s): State<Arc<CrossServerMailService>>, req: Request) -> Response {
    let b = match json_admin::<TitleBody>(&s, req).await { Ok(v) => v, Err(r) => return r };
    res_json(s.accept_title(&b.session_id, &b.title, b.route_id.as_deref()).map(|()| json!({ "ok": true })))
}

async fn admin_get_session_h(State(s): State<Arc<CrossServerMailService>>, AxumPath(sid): AxumPath<String>, req: Request) -> Response {
    if let Err(e) = require_native_admin_control(&s.store, req.method(), req.headers(), req.uri().query()) { return e.into_response(); }
    match s.store.get_session(&sid) {
        Ok(Some(c)) => (StatusCode::OK, Json(json!({ "id": c.id, "title": c.title, "archived": c.archived, "server_identity": s.store.server_identity() }))).into_response(),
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
    let pairs: Vec<Value> = s.db.read(|conn| {
        b.entries.iter().map(|e| {
            let present: bool = conn.query_row("SELECT COUNT(*) FROM cross_server_routes WHERE pair_id=?1 AND session_id=?2", params![e.pair_id, e.session_id], |r| r.get::<_, i64>(0)).unwrap_or(0) > 0;
            json!({ "pair_id": e.pair_id, "session_id": e.session_id, "present": present })
        }).collect()
    });
    (StatusCode::OK, Json(json!({ "pairs": pairs }))).into_response()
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
            .json(&json!({"message_id": "handoff_1", "pair_id": pid, "source_server_identity": "srv_remote", "source_session_id": "s_rem", "target_session_id": sess.id, "body": "yo", "attachments": [{"sha256": good_sha}]})).send().await.unwrap().status(), StatusCode::OK);
        let insp: Value = client.post(format!("{base}/api/admin/cross-server/inbox/inspect")).header("x-agentsdock-token", "admin-tok").json(&json!({"message_ids": ["handoff_1"]})).send().await.unwrap().json().await.unwrap();
        assert_eq!(insp["messages"]["handoff_1"]["present"], true);
        assert_eq!(client.post(format!("{base}/api/admin/cross-server/titles")).header("x-agentsdock-token", "admin-tok").json(&json!({"session_id": sess.id, "title": "Synced Title"})).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(store.get_session(&sess.id).unwrap().unwrap().title, "Synced Title");

        relay.wake();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(relay.tick_count() >= 1);
        relay.shutdown();
        srv.abort();
    }
}
