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
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, watch, Notify};
use uuid::Uuid;

pub const LIVE_HEARTBEAT_SECONDS: u64 = 20;
pub const MAX_PAGE_ITEMS: i64 = 25;
pub const HANDOVER_TEMPLATE_MAX_CHARS: usize = 32_000;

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

pub type MailboxWakeLauncher =
    Arc<dyn Fn(Arc<ServerStore>, String, String, String) -> std::result::Result<(), String> + Send + Sync>;

pub struct CrossChatMailbox {
    store: Arc<ServerStore>,
    registry: Arc<AgentAuthorityRegistry>,
    db: Arc<UnifiedMetaDb>,
    live_waiters: Mutex<HashMap<(String, String), watch::Sender<Option<Value>>>>,
    pub wake_notify: Arc<Notify>,
    wake_launcher: RwLock<Option<MailboxWakeLauncher>>,
    cross_server_mail: RwLock<Option<Arc<crate::cross_server_mail::CrossServerMailService>>>,
}

impl CrossChatMailbox {
    pub fn open(store: Arc<ServerStore>, registry: Arc<AgentAuthorityRegistry>, state_dir: PathBuf) -> Result<Arc<Self>> {
        let db = UnifiedMetaDb::open_for_state_dir(&state_dir)?;
        db.init_subsystem_once("mailbox_cross_chat", |conn| conn.execute_batch(SCHEMA_SQL))?;
        db.migrate_legacy_file_once(
            "mailbox_cross_chat",
            &state_dir.join("cross_chat.sqlite3"),
            MAILBOX_CROSS_CHAT_TABLES,
        )?;
        Ok(Arc::new(Self {
            store, registry, db,
            live_waiters: Mutex::new(HashMap::new()),
            wake_notify: Arc::new(Notify::new()),
            wake_launcher: RwLock::new(None),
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
        self.set_wake_launcher(Arc::new(|store, target_sid, run_id, prompt| {
            let sess = store
                .get_session(&target_sid)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "target session not found".to_string())?;
            store
                .append_event(
                    &target_sid,
                    Event {
                        event_type: "turn_started".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(sess.backend),
                        prompt: Some(prompt.clone()),
                        purpose: Some("chat_mailbox_wake".into()),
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

    /// Reserve a coalesced wake for an external (e.g. cross-server) mail delivery into `target_sid`.
    pub fn notify_external_mail_wake(&self, target_sid: &str) {
        let now = Utc::now().to_rfc3339();
        self.db.write(|conn| {
            let _ = conn.execute(
                "INSERT INTO chat_mailbox_wakes (target_session_id,last_attempt_seq,through_seq,claim_id,state,updated_at) \
                 VALUES (?1,0,1,?2,'reserved',?3) \
                 ON CONFLICT(target_session_id) DO UPDATE SET \
                   through_seq=MAX(through_seq + 1, 1), \
                   state=CASE WHEN state='admitted' THEN state ELSE 'reserved' END, \
                   updated_at=excluded.updated_at",
                params![target_sid, new_id("wake", 16), now],
            );
        });
        self.wake_notify.notify_one();
    }

    pub fn from_store(store: Arc<ServerStore>) -> Result<Arc<Self>> {
        let dir = default_state_dir(&store);
        let reg = registry_for_store(&store);
        Self::open(store, reg, dir)
    }

    pub fn unified_db(&self) -> &Arc<UnifiedMetaDb> { &self.db }

    fn effective_handover_and_archive(&self, target_sid: &str, route_flag: bool) -> bool {
        route_flag || self.store.get_session(target_sid).ok().flatten().is_some_and(|s| s.handover_and_archive)
    }

    fn route_target_projection(&self, target_sid: &str) -> Value {
        match self.store.get_session(target_sid).ok().flatten() {
            Some(sess) => {
                let archived = sess.archived;
                let available = !archived;
                let unavailable_reason = if archived { Some("target_archived") } else { None };
                json!({
                    "session_id": target_sid,
                    "title": sess.title,
                    "folder": sess.folder,
                    "backend": format!("{:?}", sess.backend).to_ascii_lowercase(),
                    "archived": archived,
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

    pub fn list_routes(&self, source_sid: &str) -> Result<Vec<Value>, ApiError> {
        if self.store.get_session(source_sid).map_err(db_err)?.is_none() { return Err(ApiError::detail(StatusCode::NOT_FOUND, "session not found")); }
        let rows: Vec<(String, String, String, String, String, u64, i64, String, String)> = self.db.read(|conn| {
            let mut stmt = conn.prepare("SELECT route_id,target_session_id,pair_id,alias,actions_json,revision_num,handover_and_archive,created_at,updated_at FROM agent_handoff_routes WHERE source_session_id=?1 AND revoked_at IS NULL ORDER BY created_at ASC").map_err(db_err)?;
            let out: Vec<_> = stmt.query_map([source_sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?))).map_err(db_err)?.filter_map(Result::ok).collect();
            Ok::<_, ApiError>(out)
        })?;
        Ok(rows.into_iter().map(|(rid, target, pair, alias, actions_j, rev, ha, ca, ua)| {
            let actions: Vec<String> = serde_json::from_str(&actions_j).unwrap_or_else(|_| vec!["instruction".into()]);
            let effective_ha = self.effective_handover_and_archive(&target, ha != 0);
            let target_obj = self.route_target_projection(&target);
            let title = target_obj["title"].as_str().map(ToString::to_string).unwrap_or_else(|| target.clone());
            let available = target_obj["available"].as_bool().unwrap_or(false);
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
                "available": available,
                "target": target_obj,
                "created_at": ca,
                "updated_at": ua,
            })
        }).collect())
    }

    pub fn create_route(&self, source_sid: &str, target_sid: &str, alias: &str, actions: Vec<String>, handover_and_archive: bool) -> Result<Value, ApiError> {
        if source_sid == target_sid { return Err(ApiError::detail(StatusCode::BAD_REQUEST, "a chat cannot route to itself")); }
        if self.store.get_session(source_sid).map_err(db_err)?.is_none() || self.store.get_session(target_sid).map_err(db_err)?.is_none() {
            return Err(ApiError::detail(StatusCode::NOT_FOUND, "session not found"));
        }
        let clean_alias = alias.trim();
        if clean_alias.is_empty() { return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "alias is required")); }
        let acts = if actions.is_empty() { vec!["instruction".to_string()] } else { actions };
        let (rid, pair_id, now) = (new_id("route", 32), new_id("pair", 32), Utc::now().to_rfc3339());
        let acts_json = serde_json::to_string(&acts).unwrap_or_else(|_| "[\"instruction\"]".into());
        self.db.write(|conn| {
            let dup_alias: i64 = conn.query_row("SELECT COUNT(*) FROM agent_handoff_routes WHERE source_session_id=?1 AND alias=?2 AND revoked_at IS NULL", params![source_sid, clean_alias], |r| r.get(0)).unwrap_or(0);
            if dup_alias > 0 { return Err(ApiError::detail(StatusCode::CONFLICT, "route alias is already configured")); }
            let dup_target: i64 = conn.query_row("SELECT COUNT(*) FROM agent_handoff_routes WHERE source_session_id=?1 AND target_session_id=?2 AND revoked_at IS NULL", params![source_sid, target_sid], |r| r.get(0)).unwrap_or(0);
            if dup_target > 0 { return Err(ApiError::detail(StatusCode::CONFLICT, "target chat is already configured")); }
            conn.execute("INSERT INTO agent_handoff_routes (route_id,source_session_id,target_session_id,pair_id,alias,actions_json,revision_num,handover_and_archive,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,1,?7,?8,?8)", params![rid, source_sid, target_sid, pair_id, clean_alias, acts_json, i64::from(handover_and_archive), now]).map_err(db_err)?;
            Ok(())
        })?;
        let effective_ha = self.effective_handover_and_archive(target_sid, handover_and_archive);
        let target_obj = self.route_target_projection(target_sid);
        Ok(json!({
            "route_id": rid,
            "source_session_id": source_sid,
            "target_session_id": target_sid,
            "pair_id": pair_id,
            "alias": clean_alias,
            "actions": acts,
            "revision": "1",
            "handover_and_archive": effective_ha,
            "target": target_obj,
            "created_at": now,
            "updated_at": now,
        }))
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
        if source_sid == target_sid {
            return Err(ApiError::detail(StatusCode::BAD_REQUEST, "a chat cannot route to itself"));
        }
        let Some(src_sess) = self.store.get_session(source_sid).map_err(db_err)? else {
            return Err(ApiError::detail(StatusCode::NOT_FOUND, "source session not found"));
        };
        let Some(tgt_sess) = self.store.get_session(target_sid).map_err(db_err)? else {
            return Err(ApiError::detail(StatusCode::NOT_FOUND, "target session not found"));
        };
        if tgt_sess.archived {
            return Err(ApiError::detail(StatusCode::CONFLICT, "target session is archived"));
        }
        let now = Utc::now().to_rfc3339();
        let default_acts_json = "[\"instruction\",\"request_reply\"]";
        let (route_id, pair_id, alias, handover_and_archive, created_forward) = self.db.write(|conn| {
            let existing: Option<(String, String, String, i64)> = conn
                .query_row(
                    "SELECT route_id, pair_id, alias, handover_and_archive FROM agent_handoff_routes \
                     WHERE source_session_id=?1 AND target_session_id=?2 AND revoked_at IS NULL",
                    params![source_sid, target_sid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(db_err)?;

            let pick_unique_alias = |conn: &rusqlite::Connection, owner_sid: &str, base_raw: &str| -> String {
                let base = base_raw.trim();
                let base = if base.is_empty() { "chat" } else { base };
                let mut candidate = base.to_string();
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
                    candidate = format!("{base}-{suffix}");
                    suffix += 1;
                }
                candidate
            };

            let (rid, pair_id, alias, ha, created_forward) = if let Some((rid, pair_id, alias, ha)) = existing {
                (rid, pair_id, alias, ha != 0, false)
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
                    "INSERT INTO agent_handoff_routes (route_id,source_session_id,target_session_id,pair_id,alias,actions_json,revision_num,handover_and_archive,created_at,updated_at) \
                     VALUES (?1,?2,?3,?4,?5,?6,1,0,?7,?7)",
                    params![rid, source_sid, target_sid, pair_id, alias, default_acts_json, now],
                )
                .map_err(db_err)?;
                (rid, pair_id, alias, false, true)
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
                        "INSERT INTO agent_handoff_routes (route_id,source_session_id,target_session_id,pair_id,alias,actions_json,revision_num,handover_and_archive,created_at,updated_at) \
                         VALUES (?1,?2,?3,?4,?5,?6,1,0,?7,?7)",
                        params![rev_rid, target_sid, source_sid, pair_id, rev_alias, default_acts_json, now],
                    );
                }
            }

            Ok::<_, ApiError>((rid, pair_id, alias, ha, created_forward))
        })?;
        if created_forward {
            let extra = BTreeMap::from([
                ("route_id".into(), json!(route_id)),
                ("alias".into(), json!(alias)),
                ("actions".into(), json!(["instruction", "request_reply"])),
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
            "handover_and_archive": self.effective_handover_and_archive(target_sid, handover_and_archive),
        }))
    }

    pub fn patch_route(&self, source_sid: &str, route_id: &str, expected_rev: u64, alias: Option<String>, actions: Option<Vec<String>>, handover_and_archive: Option<bool>) -> Result<Value, ApiError> {
        let (target, pair_id, next_alias, next_acts, next_rev, next_ha, created_at, now) = self.db.write(|conn| {
            let row = conn.query_row("SELECT target_session_id,pair_id,alias,actions_json,revision_num,handover_and_archive,created_at FROM agent_handoff_routes WHERE route_id=?1 AND source_session_id=?2 AND revoked_at IS NULL", params![route_id, source_sid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, u64>(4)?, r.get::<_, i64>(5)?, r.get::<_, String>(6)?))).optional().map_err(db_err)?;
            let Some((target, pair_id, cur_alias, cur_acts, cur_rev, cur_ha, created_at)) = row else { return Err(ApiError::detail(StatusCode::NOT_FOUND, "agent handoff route was not found")); };
            if cur_rev != expected_rev { return Err(ApiError::route_revision_conflict(expected_rev, cur_rev)); }
            let next_alias = alias.map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).unwrap_or(cur_alias);
            let next_acts = actions.unwrap_or_else(|| serde_json::from_str(&cur_acts).unwrap_or_else(|_| vec!["instruction".into()]));
            let next_ha = handover_and_archive.unwrap_or(cur_ha != 0);
            let (next_rev, now) = (cur_rev + 1, Utc::now().to_rfc3339());
            conn.execute("UPDATE agent_handoff_routes SET alias=?1, actions_json=?2, revision_num=?3, handover_and_archive=?4, updated_at=?5 WHERE route_id=?6", params![next_alias, serde_json::to_string(&next_acts).unwrap_or_default(), next_rev, i64::from(next_ha), now, route_id]).map_err(db_err)?;
            Ok((target, pair_id, next_alias, next_acts, next_rev, next_ha, created_at, now))
        })?;
        let target_obj = self.route_target_projection(&target);
        Ok(json!({
            "route_id": route_id,
            "source_session_id": source_sid,
            "target_session_id": target,
            "pair_id": pair_id,
            "alias": next_alias,
            "actions": next_acts,
            "revision": next_rev.to_string(),
            "handover_and_archive": self.effective_handover_and_archive(&target, next_ha),
            "target": target_obj,
            "created_at": created_at,
            "updated_at": now,
        }))
    }

    pub fn revoke_route(&self, source_sid: &str, route_id: &str) -> Result<Value, ApiError> {
        self.revoke_route_with_revision(source_sid, route_id, None)
    }

    pub fn revoke_route_with_revision(&self, source_sid: &str, route_id: &str, expected_rev: Option<u64>) -> Result<Value, ApiError> {
        self.db.write(|conn| {
            let cur_rev: Option<u64> = conn
                .query_row(
                    "SELECT revision_num FROM agent_handoff_routes WHERE route_id=?1 AND source_session_id=?2 AND revoked_at IS NULL",
                    params![route_id, source_sid],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            let Some(cur_rev) = cur_rev else {
                return Err(ApiError::detail(StatusCode::NOT_FOUND, "agent handoff route was not found"));
            };
            if let Some(exp) = expected_rev {
                if cur_rev != exp {
                    return Err(ApiError::route_revision_conflict(exp, cur_rev));
                }
            }
            conn.execute(
                "UPDATE agent_handoff_routes SET revoked_at=?1, updated_at=?1 WHERE route_id=?2 AND source_session_id=?3 AND revoked_at IS NULL",
                params![Utc::now().to_rfc3339(), route_id, source_sid],
            )
            .map_err(db_err)?;
            Ok(())
        })?;
        Ok(json!({ "ok": true, "deleted": true, "route_id": route_id }))
    }

    pub fn store_mailbox_envelope(&self, source_sid: &str, target_sid: &str, pair_id: &str, run_id: &str, body: &str, reply_to: Option<&str>) -> Result<Value, ApiError> {
        let (env_id, now) = (new_id("mail", 32), Utc::now().to_rfc3339());
        let seq = self.db.write(|conn| {
            conn.execute("INSERT INTO cross_chat_envelopes (id,source_session_id,target_session_id,kind,delivery_mode,status,authorization_kind,authorization_pair_id,source_run_id,body,reply_to_message_id,created_at,updated_at) VALUES (?1,?2,?3,'instruction','mailbox','stored','configured_route',?4,?5,?6,?7,?8,?8)", params![env_id, source_sid, target_sid, pair_id, run_id, body, reply_to, now]).map_err(db_err)?;
            conn.execute("INSERT INTO chat_mailbox_messages (message_id,source_session_id,target_session_id,pair_id,stored_at,in_reply_to_message_id) VALUES (?1,?2,?3,?4,?5,?6)", params![env_id, source_sid, target_sid, pair_id, now, reply_to]).map_err(db_err)?;
            let seq = conn.last_insert_rowid();
            // Durable coalesced wake reservation for target session.
            let _ = conn.execute("INSERT INTO chat_mailbox_wakes (target_session_id,last_attempt_seq,through_seq,claim_id,state,updated_at) VALUES (?1,0,?2,?3,'reserved',?4) ON CONFLICT(target_session_id) DO UPDATE SET through_seq=MAX(through_seq,excluded.through_seq), state=CASE WHEN state='admitted' THEN state ELSE 'reserved' END, updated_at=excluded.updated_at", params![target_sid, seq, new_id("wake", 16), now]);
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
        let base_extra = BTreeMap::from([
            ("cross_chat_envelope_id".into(), json!(env_id)),
            ("message_id".into(), json!(env_id)),
            ("conversation_id".into(), json!(pair_id)),
            ("conversation_mode".into(), json!("async_route_v1")),
            ("inbox_state".into(), json!("unread")),
            ("handoff_action".into(), json!("instruction")),
            ("action".into(), json!("instruction")),
            ("kind".into(), json!("instruction")),
            ("handoff_preview".into(), json!(preview)),
            ("message_body".into(), json!(body)),
            ("handoff_body_chars".into(), json!(body_chars)),
            ("handoff_body_sha256".into(), json!(body_sha256)),
            ("handoff_body_truncated".into(), json!(body_chars > 4096)),
            ("mailbox_seq".into(), json!(seq)),
            ("stored_at".into(), json!(now)),
        ]);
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
        Ok(json!({ "message_id": env_id, "mailbox_seq": seq, "source_session_id": source_sid, "target_session_id": target_sid, "pair_id": pair_id, "status": "stored", "delivery_mode": "mailbox", "stored_at": now }))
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
        let sender_key = format!("cross_server:{source_server_identity}:{source_sid}");
        let now = Utc::now().to_rfc3339();
        let seq = self.db.write(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO cross_chat_envelopes (id,source_session_id,target_session_id,kind,delivery_mode,status,authorization_kind,authorization_pair_id,source_run_id,body,reply_to_message_id,created_at,updated_at) VALUES (?1,?2,?3,'instruction','mailbox','stored','cross_server_route',?4,'',?5,NULL,?6,?6)",
                params![msg_id, sender_key, target_sid, pair_id, body, now],
            ).map_err(db_err)?;
            let inserted = conn.execute(
                "INSERT OR IGNORE INTO chat_mailbox_messages (message_id,source_session_id,target_session_id,pair_id,stored_at,in_reply_to_message_id) VALUES (?1,?2,?3,?4,?5,NULL)",
                params![msg_id, sender_key, target_sid, pair_id, now],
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
                    "INSERT INTO chat_mailbox_wakes (target_session_id,last_attempt_seq,through_seq,claim_id,state,updated_at) VALUES (?1,0,?2,?3,'reserved',?4) ON CONFLICT(target_session_id) DO UPDATE SET through_seq=MAX(through_seq,excluded.through_seq), state=CASE WHEN state='admitted' THEN state ELSE 'reserved' END, updated_at=excluded.updated_at",
                    params![target_sid, seq, new_id("wake", 16), now],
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
            let extra = BTreeMap::from([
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
                ("handoff_body_chars".into(), json!(body_chars)),
                ("handoff_body_sha256".into(), json!(body_sha256)),
                ("handoff_body_truncated".into(), json!(body_chars > 4096)),
                ("mailbox_seq".into(), json!(seq.0)),
                ("stored_at".into(), json!(now)),
                ("source_server_identity".into(), json!(source_server_identity)),
                ("source_server_name".into(), json!(source_server_name)),
            ]);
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
        let extra = BTreeMap::from([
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
            ("handoff_body_chars".into(), json!(body_chars)),
            ("handoff_body_sha256".into(), json!(body_sha256)),
            ("handoff_body_truncated".into(), json!(body_chars > 4096)),
            ("target_server_identity".into(), json!(target_server_identity)),
            ("target_server_name".into(), json!(target_server_name)),
            ("stored_at".into(), json!(Utc::now().to_rfc3339())),
        ]);
        let _ = self.store.append_event(
            source_sid,
            Event {
                event_type: "chat_conversation_message_registered".into(),
                run_id: (!run_id.is_empty()).then(|| run_id.to_string()),
                message: Some("Cross-server agent mail queued for delivery.".into()),
                source_session_id: Some(source_sid.to_string()),
                target_session_id: Some(format!("cross_server:{target_server_identity}:{target_sid}")),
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
                    "SELECT last_attempt_seq, through_seq FROM chat_mailbox_wakes WHERE target_session_id=?1 AND run_id=?2",
                    params![target_sid, run_id],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
                .unwrap_or(None);
            let Some((attempted, through)) = row else {
                return false;
            };
            if through > attempted {
                let _ = conn.execute(
                    "UPDATE chat_mailbox_wakes SET state='reserved', run_id=NULL, updated_at=?1 WHERE target_session_id=?2",
                    params![Utc::now().to_rfc3339(), target_sid],
                );
                true
            } else {
                let _ = conn.execute(
                    "DELETE FROM chat_mailbox_wakes WHERE target_session_id=?1 AND run_id=?2",
                    params![target_sid, run_id],
                );
                false
            }
        });
        if has_newer {
            self.wake_notify.notify_one();
        }
    }

    /// Processes all coalesced `'reserved'` mailbox wakes whose target sessions are idle.
    pub fn process_pending_wakes_once(self: &Arc<Self>) -> usize {
        let Some(launcher) = self.wake_launcher.read().clone() else {
            return 0;
        };
        let mut dispatched = 0usize;
        for (target_sid, through_seq) in self.list_reserved_wakes(32) {
            let Some(sess) = self.store.get_session(&target_sid).ok().flatten() else {
                self.record_wake_failure(&target_sid, "session_not_found");
                continue;
            };
            if sess.archived {
                self.record_wake_failure(&target_sid, "session_archived");
                continue;
            }
            if self.store.is_session_running(&target_sid) {
                // Target is busy; will wake immediately when EventBus emits turn_finished/turn_stopped.
                continue;
            }
            let run_id = format!("run_{}", &Uuid::new_v4().simple().to_string()[..12]);
            let Ok(Some(_claim)) = self.claim_coalesced_wake(&target_sid, &run_id) else {
                continue;
            };
            let unread_count = self.db.read(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM chat_mailbox_messages WHERE target_session_id=?1 AND excluded_at IS NULL AND read_at IS NULL",
                    [&target_sid],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
            });
            let prompt = format!(
                "You have {} unread peer mail message(s) in your AgentsDock mailbox (through_seq={}). \
                 Read them with `\"$AGENTSDOCK_HELPER_BIN\" helper chats inbox` (and use `chats list` + \
                 `chats send --route <route_id> --message \"...\"` to reply) and respond as needed. \
                 If this chat was created for the delegated task, name it after that task with \
                 `chats title \"<title>\"` once the task is clear, and update the title when the work's focus changes.",
                unread_count.max(1),
                through_seq
            );
            let mut rx = self.store.subscribe_session(&target_sid);
            match launcher(self.store.clone(), target_sid.clone(), run_id.clone(), prompt) {
                Ok(()) => {
                    dispatched += 1;
                    if let Ok(rt) = tokio::runtime::Handle::try_current() {
                        let mb = Arc::clone(self);
                        let sid = target_sid.clone();
                        let rid = run_id.clone();
                        rt.spawn(async move {
                            let deadline = tokio::time::Instant::now() + Duration::from_secs(30 * 60);
                            loop {
                                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                                if rem.is_zero() {
                                    break;
                                }
                                match tokio::time::timeout(rem, rx.recv()).await {
                                    Ok(Ok(ev))
                                        if ev.run_id.as_deref() == Some(rid.as_str())
                                            && matches!(ev.event_type.as_str(), "turn_finished" | "turn_stopped" | "error") =>
                                    {
                                        break;
                                    }
                                    Ok(Ok(_)) => continue,
                                    Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                                    _ => break,
                                }
                            }
                            mb.complete_wake(&sid, &rid);
                        });
                    }
                }
                Err(err) => {
                    self.record_wake_failure(&target_sid, &err);
                }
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
            let mut summaries_rx = self.store.subscribe_summaries();
            let mut sweep = tokio::time::interval(Duration::from_secs(5));
            loop {
                let this = Arc::clone(&self);
                let _ = tokio::task::spawn_blocking(move || this.process_pending_wakes_once()).await;
                tokio::select! {
                    _ = shutdown_rx.recv() => break,
                    _ = self.wake_notify.notified() => {}
                    res = summaries_rx.recv() => {
                        match res {
                            Ok(sess) if !sess.running => {}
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
        self.db.write(|conn| {
            let row = conn.query_row("SELECT through_seq, state, claim_id FROM chat_mailbox_wakes WHERE target_session_id=?1", [target_sid], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?))).optional().map_err(db_err)?;
            let Some((through_seq, state, claim_id)) = row else { return Ok(None); };
            if state.as_deref() == Some("admitted") { return Ok(None); }
            let now = Utc::now().to_rfc3339();
            let cid = claim_id.unwrap_or_else(|| new_id("wake", 16));
            let _ = conn.execute("UPDATE chat_mailbox_wakes SET state='admitted', run_id=?1, last_attempt_seq=?2, claim_id=?3, updated_at=?4 WHERE target_session_id=?5", params![run_id, through_seq, cid, now, target_sid]);
            Ok(Some(json!({ "target_session_id": target_sid, "claim_id": cid, "through_seq": through_seq, "run_id": run_id, "purpose": "chat_mailbox_wake" })))
        })
    }

    pub fn record_wake_failure(&self, target_sid: &str, status: &str) {
        self.db.write(|conn| {
            let _ = conn.execute("UPDATE chat_mailbox_wakes SET state='failed', failure_status=?1, updated_at=?2 WHERE target_session_id=?3", params![status, Utc::now().to_rfc3339(), target_sid]);
        });
    }

    pub fn list_inbox(&self, session_id: &str, cursor: i64, limit: i64, unread_only: bool) -> Result<Value, ApiError> {
        if self.store.get_session(session_id).map_err(db_err)?.is_none() { return Err(ApiError::detail(StatusCode::NOT_FOUND, "chat was not found")); }
        let cap = limit.clamp(1, MAX_PAGE_ITEMS);
        let (raw_msgs, raw_senders) = self.db.read(|conn| {
            let sql = if unread_only {
                "SELECT m.mailbox_seq,m.message_id,m.source_session_id,m.pair_id,e.body,e.message_revision,e.created_at,m.stored_at,m.read_at,m.in_reply_to_message_id FROM chat_mailbox_messages m JOIN cross_chat_envelopes e ON e.id=m.message_id WHERE m.target_session_id=?1 AND m.excluded_at IS NULL AND m.read_at IS NULL AND m.mailbox_seq>?2 ORDER BY m.mailbox_seq ASC LIMIT ?3"
            } else {
                "SELECT m.mailbox_seq,m.message_id,m.source_session_id,m.pair_id,e.body,e.message_revision,e.created_at,m.stored_at,m.read_at,m.in_reply_to_message_id FROM chat_mailbox_messages m JOIN cross_chat_envelopes e ON e.id=m.message_id WHERE m.target_session_id=?1 AND m.excluded_at IS NULL AND m.mailbox_seq>?2 ORDER BY m.mailbox_seq ASC LIMIT ?3"
            };
            let mut stmt = conn.prepare(sql).map_err(db_err)?;
            let msgs: Vec<(i64, String, String, String, String, i64, String, String, Option<String>, Option<String>)> = stmt
                .query_map(params![session_id, cursor, cap + 1], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?))
                })
                .map_err(db_err)?
                .filter_map(Result::ok)
                .collect();
            let mut sstmt = conn.prepare("SELECT source_session_id, COUNT(*), SUM(CASE WHEN read_at IS NULL THEN 1 ELSE 0 END), MAX(mailbox_seq) FROM chat_mailbox_messages WHERE target_session_id=?1 AND excluded_at IS NULL GROUP BY source_session_id ORDER BY source_session_id ASC").map_err(db_err)?;
            let senders: Vec<(String, i64, i64, i64)> = sstmt
                .query_map([session_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .map_err(db_err)?
                .filter_map(Result::ok)
                .collect();
            Ok::<_, ApiError>((msgs, senders))
        })?;
        let mut title_cache: HashMap<String, String> = HashMap::new();
        let mut resolve_title = |sid: &str| -> String {
            if let Some(t) = title_cache.get(sid) {
                return t.clone();
            }
            let title = self.store.get_session(sid).ok().flatten().map(|s| s.title).unwrap_or_default();
            title_cache.insert(sid.to_string(), title.clone());
            title
        };
        let has_more = raw_msgs.len() as i64 > cap;
        let selected: Vec<_> = raw_msgs.into_iter().take(cap as usize).collect();
        let next_cursor = if has_more { selected.last().map(|m| m.0.to_string()) } else { None };
        let msgs: Vec<Value> = selected
            .into_iter()
            .map(|(seq, mid, src_sid, pair_id, body, msg_rev, created_at, stored_at, read_at, reply_to)| {
                let source_title = resolve_title(&src_sid);
                let state = if read_at.is_some() { "read" } else { "unread" };
                let body_chars = body.chars().count();
                let body_sha256 = hex::encode(Sha256::digest(body.as_bytes()));
                json!({
                    "mailbox_seq": seq,
                    "message_id": mid,
                    "source_session_id": src_sid,
                    "source_title": source_title,
                    "target_session_id": session_id,
                    "conversation_id": pair_id,
                    "conversation_mode": "async_route_v1",
                    "delivery_mode": "mailbox",
                    "state": state,
                    "body": body,
                    "body_chars": body_chars,
                    "message_revision": msg_rev.max(0),
                    "body_sha256": body_sha256,
                    "created_at": created_at,
                    "received_at": stored_at,
                    "stored_at": stored_at,
                    "read_at": read_at,
                    "reply_to_message_id": reply_to,
                    "in_reply_to_message_id": reply_to,
                })
            })
            .collect();
        let senders: Vec<Value> = raw_senders
            .into_iter()
            .map(|(src_sid, msg_count, unread_count, latest_seq)| {
                let source_title = resolve_title(&src_sid);
                json!({
                    "source_session_id": src_sid,
                    "source_title": source_title,
                    "message_count": msg_count,
                    "unread_count": unread_count.max(0),
                    "latest_seq": latest_seq,
                })
            })
            .collect();
        Ok(json!({ "session_id": session_id, "messages": msgs, "has_more": has_more, "next_cursor": next_cursor, "senders": senders }))
    }

    pub fn read_sender_inbox(&self, target_sid: &str, source_sid: &str, reader_run_id: &str, request_id: &str, after_seq: i64, limit: i64) -> Result<Value, ApiError> {
        let cap = limit.clamp(1, MAX_PAGE_ITEMS);
        let now = Utc::now().to_rfc3339();
        let read_id = new_id("mailread", 32);
        let (msgs, has_more, unread_left) = self.db.write(|conn| {
            let rows: Vec<(i64, String, String, String, String, Option<String>)> = {
                let mut stmt = conn.prepare("SELECT m.mailbox_seq,m.message_id,m.pair_id,e.body,m.stored_at,m.in_reply_to_message_id FROM chat_mailbox_messages m JOIN cross_chat_envelopes e ON e.id=m.message_id WHERE m.target_session_id=?1 AND m.source_session_id=?2 AND m.excluded_at IS NULL AND m.mailbox_seq>?3 ORDER BY m.mailbox_seq ASC LIMIT ?4").map_err(db_err)?;
                let out: Vec<_> = stmt.query_map(params![target_sid, source_sid, after_seq, cap + 1], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))).map_err(db_err)?.filter_map(Result::ok).collect();
                out
            };
            let has_more = rows.len() as i64 > cap;
            let selected: Vec<_> = rows.into_iter().take(cap as usize).collect();
            let snap_seq = selected.last().map(|r| r.0).unwrap_or(after_seq);
            let _ = conn.execute("INSERT OR IGNORE INTO chat_mailbox_reads (id,target_session_id,source_session_id,reader_run_id,request_id,snapshot_seq,page_limit,created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)", params![read_id, target_sid, source_sid, reader_run_id, request_id, snap_seq, cap, now]);
            let mut msgs = Vec::with_capacity(selected.len());
            for (seq, mid, pair, body, stored_at, reply_to) in selected {
                let _ = conn.execute("UPDATE chat_mailbox_messages SET read_id=COALESCE(read_id,?1), read_at=COALESCE(read_at,?2), read_event_published=1 WHERE message_id=?3", params![read_id, now, mid]);
                msgs.push(json!({ "mailbox_seq": seq, "message_id": mid, "source_session_id": source_sid, "target_session_id": target_sid, "conversation_id": pair, "body": body, "stored_at": stored_at, "read_id": read_id, "read_at": now, "in_reply_to_message_id": reply_to }));
            }
            let unread_left: i64 = conn.query_row("SELECT COUNT(*) FROM chat_mailbox_messages WHERE target_session_id=?1 AND excluded_at IS NULL AND read_at IS NULL", [target_sid], |r| r.get(0)).unwrap_or(0);
            Ok::<_, ApiError>((msgs, has_more, unread_left))
        })?;
        let reply_routes: Vec<Value> = self.list_routes(target_sid).unwrap_or_default().into_iter().filter(|r| r["target_session_id"].as_str() == Some(source_sid)).collect();
        let mut resp = json!({ "read_id": read_id, "messages": msgs, "has_more": has_more, "mail_pending": unread_left > 0, "reply_routes": reply_routes, "automatic_reply": false });
        if let Some(hr) = reply_routes.iter().find(|r| r["handover_and_archive"].as_bool() == Some(true)) {
            let rid = hr["route_id"].as_str().unwrap_or("");
            resp["handover_and_archive_notice"] = json!(format!("Handover and archive is explicitly authorized for session {source_sid} (route {rid}). Archive via `chats archive --route {rid}` once verified."));
        }
        Ok(resp)
    }

    pub fn delete_inbox_message(&self, session_id: &str, message_id: &str) -> Result<Value, ApiError> {
        let changed = self.db.write(|conn| conn.execute("UPDATE chat_mailbox_messages SET excluded_at=?1, excluded_reason='deleted' WHERE target_session_id=?2 AND message_id=?3 AND excluded_at IS NULL", params![Utc::now().to_rfc3339(), session_id, message_id])).map_err(db_err)?;
        if changed == 0 { return Err(ApiError::detail(StatusCode::NOT_FOUND, "mailbox message was not found")); }
        Ok(json!({ "ok": true, "session_id": session_id, "message_id": message_id, "state": "deleted" }))
    }

    pub fn create_exchange(&self, source_sid: &str, target_sid: &str, live: bool) -> Result<Value, ApiError> {
        let (ex_id, leg_id, now) = (new_id("xchg", 24), new_id("leg", 24), Utc::now().to_rfc3339());
        let lease = live.then(|| new_id("lease", 32));
        self.db.write(|conn| {
            conn.execute("INSERT INTO cross_chat_exchanges (id,source_session_id,target_session_id,status,live_response_requested,live_response_lease,inbound_leg_id,created_at,updated_at) VALUES (?1,?2,?3,'open',?4,?5,?6,?7,?7)", params![ex_id, source_sid, target_sid, i64::from(live), lease, leg_id, now])
        }).map_err(db_err)?;
        if live {
            self.live_waiters.lock().insert((ex_id.clone(), leg_id.clone()), watch::channel(None).0);
        }
        Ok(json!({ "exchange_id": ex_id, "inbound_leg_id": leg_id, "lease_id": lease, "status": "open", "source_session_id": source_sid, "target_session_id": target_sid, "live_response_requested": live }))
    }

    pub fn respond_exchange(&self, exchange_id: &str, body: &str) -> Result<Value, ApiError> {
        let now = Utc::now().to_rfc3339();
        let leg_id = self.db.write(|conn| {
            let leg_id: Option<String> = conn.query_row("SELECT inbound_leg_id FROM cross_chat_exchanges WHERE id=?1 AND status='open'", [exchange_id], |r| r.get(0)).optional().map_err(db_err)?;
            let Some(leg_id) = leg_id else { return Err(ApiError::detail(StatusCode::NOT_FOUND, "cross-chat exchange was not found or already closed")); };
            conn.execute("UPDATE cross_chat_exchanges SET status='responded', response_body=?1, updated_at=?2 WHERE id=?3", params![body, now, exchange_id]).map_err(db_err)?;
            Ok(leg_id)
        })?;
        let resp_val = json!({ "exchange_id": exchange_id, "inbound_leg_id": leg_id, "status": "responded", "body": body, "responded_at": now });
        // Remove the waiter sender on completion so `live_waiters` never leaks closed exchanges.
        if let Some(tx) = self.live_waiters.lock().remove(&(exchange_id.to_string(), leg_id)) {
            let _ = tx.send(Some(resp_val.clone()));
        }
        Ok(resp_val)
    }

    pub fn live_waiter_count(&self) -> usize {
        self.live_waiters.lock().len()
    }

    pub async fn wait_live_response(&self, exchange_id: &str, leg_id: &str, lease_id: &str, timeout_secs: u64) -> Result<Value, ApiError> {
        let (stored_lease, status, body): (Option<String>, String, Option<String>) = self.db.read(|conn| {
            conn.query_row("SELECT live_response_lease, status, response_body FROM cross_chat_exchanges WHERE id=?1 AND inbound_leg_id=?2", params![exchange_id, leg_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()
        }).map_err(db_err)?.ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "live waiter not found"))?;
        if stored_lease.as_deref() != Some(lease_id) { return Err(ApiError::detail(StatusCode::FORBIDDEN, "invalid live response lease")); }
        if status != "open" { return Ok(json!({ "exchange_id": exchange_id, "inbound_leg_id": leg_id, "status": status, "body": body })); }
        let mut rx = {
            let mut map = self.live_waiters.lock();
            map.entry((exchange_id.to_string(), leg_id.to_string())).or_insert_with(|| watch::channel(None).0).subscribe()
        };
        let wait_dur = Duration::from_secs(timeout_secs.clamp(1, LIVE_HEARTBEAT_SECONDS));
        let res = match tokio::time::timeout(wait_dur, rx.wait_for(|v| v.is_some())).await {
            Ok(Ok(val)) => {
                self.live_waiters.lock().remove(&(exchange_id.to_string(), leg_id.to_string()));
                Ok(val.clone().unwrap_or_else(|| json!({ "status": "responded" })))
            }
            _ => Ok(json!({ "exchange_id": exchange_id, "inbound_leg_id": leg_id, "status": "waiting", "heartbeat": true, "heartbeat_seconds": wait_dur.as_secs() })),
        };
        res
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
struct HandoffBody { body: String, #[serde(default)] target_session_id: Option<String>, #[serde(default)] action: Option<String>, #[serde(default)] reply_to_message_id: Option<String>, #[serde(default)] wait_for_response: bool }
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
struct AgentNewChatBody { title: String, backend: Option<String>, model: Option<String>, effort: Option<String>, cwd: Option<String>, folder: Option<String> }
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

async fn agent_get_inbox_h(State(mb): State<Arc<CrossChatMailbox>>, req: Request) -> Response {
    let cap = match mb.registry.authorize(peer_addr_from_request(&req), req.headers(), AgentScope::Chats, None) { Ok(c) => c, Err(e) => return e.into_response() };
    res_json(mb.list_inbox(&cap.session_id, 0, MAX_PAGE_ITEMS, true).map(|mut v| { v["delivery_mode"] = json!("mailbox"); v["wake_policy"] = json!("idle_only"); v }))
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
    let exp = match q.expected_revision.as_deref() {
        Some(s) => match s.trim().parse::<u64>() {
            Ok(v) => Some(v),
            Err(_) => return ApiError::detail(StatusCode::BAD_REQUEST, "invalid expected_revision").into_response(),
        },
        None => None,
    };
    res_json(mb.revoke_route_with_revision(&id, &rid, exp))
}

async fn agent_list_routes_h(State(mb): State<Arc<CrossChatMailbox>>, req: Request) -> Response {
    let cap = match mb.registry.authorize(peer_addr_from_request(&req), req.headers(), AgentScope::Chats, None) { Ok(c) => c, Err(e) => return e.into_response() };
    let mut routes = match mb.list_routes(&cap.session_id) { Ok(r) => r, Err(e) => return e.into_response() };
    if let Some(cs) = mb.cross_server_mail.read().clone() {
        routes.extend(cs.list_session_routes(&cap.session_id));
    }
    (StatusCode::OK, Json(json!({ "routes": routes, "next_cursor": Value::Null }))).into_response()
}

async fn agent_route_handoff_h(State(mb): State<Arc<CrossChatMailbox>>, Path(route_id): Path<String>, req: Request) -> Response {
    let (peer, headers, body) = match parse_json::<HandoffBody>(req).await { Ok(x) => x, Err(r) => return r };
    let cap = match mb.registry.authorize(peer, &headers, AgentScope::Chats, None) { Ok(c) => c, Err(e) => return e.into_response() };
    if let Ok(Some((target, pair, _))) = mb.resolve_route_by_id(&cap.session_id, &route_id) {
        let env = match mb.store_mailbox_envelope(&cap.session_id, &target, &pair, &cap.run_id, &body.body, body.reply_to_message_id.as_deref()) { Ok(e) => e, Err(e) => return e.into_response() };
        let exchange = if body.wait_for_response { mb.create_exchange(&cap.session_id, &target, true).ok() } else { None };
        return (StatusCode::OK, Json(json!({ "ok": true, "accepted": true, "route_id": route_id, "message_id": env["message_id"], "handoff": env, "exchange": exchange }))).into_response();
    }
    if let Some(cs) = mb.cross_server_mail.read().clone() {
        if let Some(r) = cs.find_route_by_id(&cap.session_id, &route_id) {
            let env = match cs.enqueue_outbox(
                "mail",
                &r.pair_id,
                &r.route_id,
                &cap.session_id,
                &r.peer_server_identity,
                &r.peer_session_id,
                &body.body,
                None,
                None,
            ) {
                Ok(e) => e,
                Err(e) => return e.into_response(),
            };
            let msg_id = env["message_id"].as_str().unwrap_or("");
            mb.record_cross_server_sent_event(
                &cap.session_id,
                &cap.run_id,
                msg_id,
                &r.pair_id,
                &r.peer_server_identity,
                &r.peer_server_name,
                &r.peer_session_id,
                &r.peer_title,
                &body.body,
            );
            return (StatusCode::OK, Json(json!({ "ok": true, "accepted": true, "route_id": route_id, "message_id": msg_id, "handoff": env }))).into_response();
        }
    }
    ApiError::detail(StatusCode::FORBIDDEN, "agent handoff route is not authorized").into_response()
}

async fn post_handoff_h(State(mb): State<Arc<CrossChatMailbox>>, req: Request) -> Response {
    let (peer, headers, body) = match parse_json::<HandoffBody>(req).await { Ok(x) => x, Err(r) => return r };
    let cap = match mb.registry.authorize(peer, &headers, AgentScope::Chats, None) { Ok(c) => c, Err(e) => return e.into_response() };
    let target = body.target_session_id.as_deref().unwrap_or("");
    let route = mb.list_routes(&cap.session_id).ok().and_then(|rs| rs.into_iter().find(|r| r["target_session_id"].as_str() == Some(target)));
    let pair = route.as_ref().and_then(|r| r["pair_id"].as_str()).map(ToString::to_string).unwrap_or_else(|| new_id("pair", 32));
    if target.is_empty() || mb.store.get_session(target).ok().flatten().is_none() { return ApiError::detail(StatusCode::NOT_FOUND, "target session not found").into_response(); }
    let env = match mb.store_mailbox_envelope(&cap.session_id, target, &pair, &cap.run_id, &body.body, body.reply_to_message_id.as_deref()) { Ok(e) => e, Err(e) => return e.into_response() };
    let exchange = if body.wait_for_response { mb.create_exchange(&cap.session_id, target, true).ok() } else { None };
    (StatusCode::OK, Json(json!({ "ok": true, "action": body.action.unwrap_or_else(|| "instruction".into()), "accepted": true, "handoff": env, "exchange": exchange }))).into_response()
}

async fn get_handoff_h(State(mb): State<Arc<CrossChatMailbox>>, Path(env_id): Path<String>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&mb.store, &h) { return r; }
    let row = mb.db.read(|conn| {
        conn.query_row("SELECT id,source_session_id,target_session_id,kind,delivery_mode,status,body,created_at,updated_at FROM cross_chat_envelopes WHERE id=?1", [&env_id], |r| Ok(json!({ "id": r.get::<_, String>(0)?, "source_session_id": r.get::<_, String>(1)?, "target_session_id": r.get::<_, String>(2)?, "kind": r.get::<_, String>(3)?, "delivery_mode": r.get::<_, String>(4)?, "status": r.get::<_, String>(5)?, "body": r.get::<_, String>(6)?, "created_at": r.get::<_, String>(7)?, "updated_at": r.get::<_, String>(8)? }))).optional().unwrap_or(None)
    });
    match row { Some(handoff) => (StatusCode::OK, Json(json!({ "handoff": handoff }))).into_response(), None => ApiError::detail(StatusCode::NOT_FOUND, "cross-chat handoff was not found").into_response() }
}

async fn cancel_handoff_h(State(mb): State<Arc<CrossChatMailbox>>, Path(env_id): Path<String>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&mb.store, &h) { return r; }
    let now = Utc::now().to_rfc3339();
    let changed = mb.db.write(|conn| {
        let changed = conn.execute("UPDATE cross_chat_envelopes SET status='cancelled', updated_at=?1 WHERE id=?2", params![now, env_id]).unwrap_or(0);
        if changed > 0 {
            let _ = conn.execute("UPDATE chat_mailbox_messages SET excluded_at=?1, excluded_reason='cancelled' WHERE message_id=?2 AND excluded_at IS NULL", params![now, env_id]);
        }
        changed
    });
    if changed == 0 { return ApiError::detail(StatusCode::NOT_FOUND, "cross-chat handoff was not found").into_response(); }
    (StatusCode::OK, Json(json!({ "handoff": { "id": env_id, "status": "cancelled" } }))).into_response()
}

async fn post_exchange_resp_h(State(mb): State<Arc<CrossChatMailbox>>, Path(ex_id): Path<String>, req: Request) -> Response {
    let (peer, headers, body) = match parse_json::<ExchangeRespBody>(req).await { Ok(x) => x, Err(r) => return r };
    if let Err(e) = mb.registry.authorize(peer, &headers, AgentScope::Chats, None) { return e.into_response(); }
    res_json(mb.respond_exchange(&ex_id, &body.body).map(|r| json!({ "ok": true, "response": r })))
}

async fn live_response_h(State(mb): State<Arc<CrossChatMailbox>>, Path((ex_id, leg_id)): Path<(String, String)>, Query(q): Query<LiveWaitQuery>, req: Request) -> Response {
    if let Err(e) = mb.registry.authorize(peer_addr_from_request(&req), req.headers(), AgentScope::Chats, None) { return e.into_response(); }
    res_json(mb.wait_live_response(&ex_id, &leg_id, &q.lease_id, q.timeout_seconds).await)
}

async fn get_exchange_h(State(mb): State<Arc<CrossChatMailbox>>, Path(ex_id): Path<String>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&mb.store, &h) { return r; }
    let row = mb.db.read(|conn| {
        conn.query_row("SELECT id,source_session_id,target_session_id,status,inbound_leg_id,response_body,created_at,updated_at FROM cross_chat_exchanges WHERE id=?1", [&ex_id], |r| Ok(json!({ "id": r.get::<_, String>(0)?, "source_session_id": r.get::<_, String>(1)?, "target_session_id": r.get::<_, String>(2)?, "status": r.get::<_, String>(3)?, "inbound_leg_id": r.get::<_, String>(4)?, "response_body": r.get::<_, Option<String>>(5)?, "created_at": r.get::<_, String>(6)?, "updated_at": r.get::<_, String>(7)? }))).optional().unwrap_or(None)
    });
    match row { Some(exchange) => (StatusCode::OK, Json(json!({ "exchange": exchange }))).into_response(), None => ApiError::detail(StatusCode::NOT_FOUND, "cross-chat exchange was not found").into_response() }
}

async fn cancel_exchange_h(State(mb): State<Arc<CrossChatMailbox>>, Path(ex_id): Path<String>, h: HeaderMap) -> Response {
    if let Err(r) = check_auth(&mb.store, &h) { return r; }
    let leg_id: Option<String> = mb.db.write(|conn| {
        let leg: Option<String> = conn
            .query_row("SELECT inbound_leg_id FROM cross_chat_exchanges WHERE id=?1", [&ex_id], |r| r.get(0))
            .optional()
            .unwrap_or(None);
        let changed = conn.execute("UPDATE cross_chat_exchanges SET status='cancelled', updated_at=?1 WHERE id=?2", params![Utc::now().to_rfc3339(), ex_id]).unwrap_or(0);
        if changed > 0 { leg } else { None }
    });
    let Some(leg) = leg_id else {
        return ApiError::detail(StatusCode::NOT_FOUND, "cross-chat exchange was not found").into_response();
    };
    if let Some(tx) = mb.live_waiters.lock().remove(&(ex_id.clone(), leg)) {
        let _ = tx.send(Some(json!({ "exchange_id": ex_id, "status": "cancelled" })));
    }
    (StatusCode::OK, Json(json!({ "exchange": { "id": ex_id, "status": "cancelled" } }))).into_response()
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
                    return match cs.enqueue_outbox(
                        "title",
                        &cs_route.pair_id,
                        rid,
                        &cap.session_id,
                        &cs_route.peer_server_identity,
                        &cs_route.peer_session_id,
                        &title,
                        Some(&ikey),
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
            match mb.list_routes(&cap.session_id).ok().and_then(|rs| rs.into_iter().find(|r| r["route_id"].as_str() == Some(rid))) {
                Some(r) => r["target_session_id"].as_str().unwrap_or("").to_string(),
                None => return ApiError::detail(StatusCode::FORBIDDEN, "agent handoff route is no longer authorized").into_response(),
            }
        }
    };
    match mb.store.adopt_agent_title(&target, &title) {
        Ok((stored, changed)) => (StatusCode::OK, Json(json!({ "ok": true, "title": stored, "changed": changed, "route_id": body.route_id }))).into_response(),
        Err(e) => e.into_response(),
    }
}

async fn agent_chat_action_h(State(mb): State<Arc<CrossChatMailbox>>, req: Request) -> Response {
    let (peer, headers, body) = match parse_json::<AgentChatActionBody>(req).await { Ok(x) => x, Err(r) => return r };
    let cap = match mb.registry.authorize(peer, &headers, AgentScope::Chats, None) { Ok(c) => c, Err(e) => return e.into_response() };
    let (target, handover_ok) = match body.route_id.as_deref() {
        None => {
            if matches!(body.action.as_str(), "archive" | "delete") {
                return ApiError::detail(StatusCode::CONFLICT, "a chat cannot archive or delete itself while its turn runs").into_response();
            }
            (cap.session_id.clone(), false)
        }
        Some(rid) => match mb.list_routes(&cap.session_id).ok().and_then(|rs| rs.into_iter().find(|r| r["route_id"].as_str() == Some(rid))) {
            Some(r) => (r["target_session_id"].as_str().unwrap_or("").to_string(), r["handover_and_archive"].as_bool() == Some(true)),
            None => return ApiError::detail(StatusCode::FORBIDDEN, "agent handoff route is no longer authorized").into_response(),
        },
    };
    let patch = match body.action.as_str() {
        "pin" => json!({ "pinned": true }), "unpin" => json!({ "pinned": false }),
        "archive" => json!({ "archived": true }), "unarchive" => json!({ "archived": false }),
        "mark-unread" => json!({ "manual_unread": true }), "mark-read" => json!({ "manual_unread": false }),
        "move" => json!({ "folder": body.folder.as_deref().unwrap_or("General"), "archived": false }),
        "delete" => return match mb.store.delete_session(&target) { Ok(()) => (StatusCode::OK, Json(json!({ "ok": true, "action": "delete", "deleted": true }))).into_response(), Err(e) => db_err(e).into_response() },
        _ => return ApiError::detail(StatusCode::BAD_REQUEST, "unsupported chat action").into_response(),
    };
    let updated = match mb.store.patch_session(&target, &patch) { Ok(s) => s, Err(e) => return db_err(e).into_response() };
    if body.action == "archive" && body.route_id.is_some() {
        let extra = BTreeMap::from([("route_id".into(), json!(body.route_id)), ("target_session_id".into(), json!(target)), ("handover_and_archive".into(), json!(handover_ok))]);
        let _ = mb.store.append_event(&cap.session_id, Event { event_type: "agent_handoff_chat_archived".into(), extra, ..Default::default() }, 32 * 1024);
    }
    (StatusCode::OK, Json(json!({ "ok": true, "action": body.action, "route_id": body.route_id, "chat": { "title": updated.title, "folder": updated.folder, "pinned": updated.pinned, "archived": updated.archived } }))).into_response()
}

async fn agent_new_chat_h(State(mb): State<Arc<CrossChatMailbox>>, req: Request) -> Response {
    let (peer, headers, body) = match parse_json::<AgentNewChatBody>(req).await { Ok(x) => x, Err(r) => return r };
    let cap = match mb.registry.authorize(peer, &headers, AgentScope::Chats, None) { Ok(c) => c, Err(e) => return e.into_response() };
    if let Err(e) = mb.registry.increment_new_chats(&headers, AGENT_NEW_CHATS_PER_RUN) { return e.into_response(); }
    let title: String = body.title.trim().trim_start_matches('@').trim().chars().take(120).collect();
    if title.is_empty() { return ApiError::detail(StatusCode::BAD_REQUEST, "the title is empty").into_response(); }
    let backend = match body.backend.as_deref().unwrap_or("claude") { "codex" => Backend::Codex, "gemini" => Backend::Gemini, "cursor" => Backend::Cursor, "opencode" => Backend::OpenCode, _ => Backend::Claude };
    let chat = match mb.store.create_session(None, title.clone(), backend, body.folder, body.cwd, body.model, body.effort) { Ok(s) => s, Err(e) => return db_err(e).into_response() };
    let route = match mb.create_route(&cap.session_id, &chat.id, &title, vec!["instruction".into()], false) { Ok(r) => r, Err(e) => return e.into_response() };
    (StatusCode::OK, Json(json!({ "ok": true, "route": route, "chat": { "chat_id": chat.id, "title": chat.title, "folder": chat.folder } }))).into_response()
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
}
