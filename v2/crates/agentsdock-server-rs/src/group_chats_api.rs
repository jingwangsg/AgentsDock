//! Cross-server multi-agent Group Chats: SQLite persistence, serial dispatch pump,
//! hidden `_group_chat_internal` member sessions, client REST/WS API, and admin target API (`F-03`).

use crate::auth_middleware::{
    extract_ws_subprotocol_token, require_native_admin_control, select_ws_subprotocol, ApiError,
};
use crate::store::ServerStore;
use crate::surfaces_folders::{check_auth, default_state_dir};
use crate::unified_db::UnifiedMetaDb;
use crate::ws_close::{
    close_ws_with_handshake, reject_ws_after_upgrade_owned, WS_CLOSE_NORMAL, WS_CLOSE_NOT_FOUND,
    WS_CLOSE_UNAUTHORIZED,
};
use agentsdock_proto::Backend;
use anyhow::Result;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::Utc;
use futures_util::future::join_all;
use parking_lot::{Mutex, RwLock};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, Notify};
use uuid::Uuid;

pub const DISPATCH_PURPOSE: &str = "group_chat_broadcast";
pub const DEFAULT_MAX_RELAY_ROUNDS: i64 = 3;
pub const MAX_MAX_RELAY_ROUNDS: i64 = 10;
pub const MAX_WAVE_AUTO_RELAYS_HARD_CAP: i64 = 30;
pub const COALESCE_DELAY: Duration = Duration::from_millis(250);
pub const MAX_EVENTS_PAGE_LIMIT: i64 = 500;
pub const MAX_GROUP_MEMBERS: usize = 64;

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS group_chats (id TEXT PRIMARY KEY, home_server_identity TEXT NOT NULL, home_server_name TEXT NOT NULL DEFAULT '', entry_server_identity TEXT NOT NULL, folder TEXT NOT NULL DEFAULT 'General', title TEXT NOT NULL, max_relay_rounds INTEGER NOT NULL DEFAULT 3, current_wave_id INTEGER NOT NULL DEFAULT 0, stop_epoch INTEGER NOT NULL DEFAULT 0, latest_seq INTEGER NOT NULL DEFAULT 0, last_read_seq INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, latest_event_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS group_memberships (membership_id TEXT PRIMARY KEY, group_id TEXT NOT NULL REFERENCES group_chats(id) ON DELETE CASCADE, server_identity TEXT NOT NULL, server_name TEXT NOT NULL DEFAULT '', session_id TEXT NOT NULL, member_key TEXT NOT NULL, title TEXT NOT NULL, backend TEXT NOT NULL DEFAULT 'claude', joined_seq INTEGER NOT NULL, removed_seq INTEGER, last_delivered_seq INTEGER NOT NULL DEFAULT 0, joined_at TEXT NOT NULL, removed_at TEXT);
CREATE UNIQUE INDEX IF NOT EXISTS idx_group_active_member ON group_memberships(group_id, member_key) WHERE removed_seq IS NULL;
CREATE TABLE IF NOT EXISTS group_events (group_id TEXT NOT NULL REFERENCES group_chats(id) ON DELETE CASCADE, seq INTEGER NOT NULL, event_id TEXT UNIQUE NOT NULL, type TEXT NOT NULL, wave_id INTEGER NOT NULL DEFAULT 0, relay_round INTEGER NOT NULL DEFAULT 0, sender_kind TEXT NOT NULL, sender_membership_id TEXT, sender_server_identity TEXT, sender_server_name TEXT, sender_session_id TEXT, sender_title TEXT, sender_backend TEXT, text TEXT NOT NULL DEFAULT '', dispatch_id TEXT UNIQUE, client_request_id TEXT, metadata_json TEXT NOT NULL DEFAULT '{}', ts TEXT NOT NULL, PRIMARY KEY (group_id, seq));
CREATE UNIQUE INDEX IF NOT EXISTS idx_group_events_client_req ON group_events(group_id, client_request_id) WHERE client_request_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS group_event_recipients (group_id TEXT NOT NULL, seq INTEGER NOT NULL, membership_id TEXT NOT NULL REFERENCES group_memberships(membership_id) ON DELETE CASCADE, PRIMARY KEY (group_id, seq, membership_id), FOREIGN KEY (group_id, seq) REFERENCES group_events(group_id, seq) ON DELETE CASCADE);
CREATE TABLE IF NOT EXISTS group_dispatches (dispatch_id TEXT PRIMARY KEY, group_id TEXT NOT NULL REFERENCES group_chats(id) ON DELETE CASCADE, membership_id TEXT NOT NULL REFERENCES group_memberships(membership_id) ON DELETE CASCADE, server_identity TEXT NOT NULL, session_id TEXT NOT NULL, wave_id INTEGER NOT NULL, relay_round INTEGER NOT NULL, stop_epoch INTEGER NOT NULL, from_seq INTEGER NOT NULL, to_seq INTEGER NOT NULL, prompt TEXT NOT NULL, display_prompt TEXT NOT NULL, state TEXT NOT NULL, target_acked INTEGER NOT NULL DEFAULT 0, send_attempted INTEGER NOT NULL DEFAULT 0, cancel_requested INTEGER NOT NULL DEFAULT 0, cancel_confirmed INTEGER NOT NULL DEFAULT 0, remote_run_id TEXT, remote_queued_id TEXT, reply_seq INTEGER, error_message TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, finished_at TEXT);
CREATE TABLE IF NOT EXISTS group_agent_creations (client_request_id TEXT PRIMARY KEY, server_identity TEXT NOT NULL, payload_hash TEXT NOT NULL, session_json TEXT NOT NULL, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS group_exec_contexts (home_server_identity TEXT NOT NULL, group_id TEXT NOT NULL, member_session_id TEXT NOT NULL, membership_id TEXT NOT NULL, exec_session_id TEXT UNIQUE NOT NULL, created_at TEXT NOT NULL, retired_at TEXT, PRIMARY KEY (home_server_identity, group_id, member_session_id, membership_id));
CREATE TABLE IF NOT EXISTS group_target_dispatches (dispatch_id TEXT PRIMARY KEY, payload_hash TEXT NOT NULL, home_server_identity TEXT NOT NULL, group_id TEXT NOT NULL, member_session_id TEXT NOT NULL, membership_id TEXT NOT NULL, exec_session_id TEXT NOT NULL, queued_id TEXT, run_id TEXT, status TEXT NOT NULL, reply_text TEXT, error_message TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, finished_at TEXT);
";

const GROUP_CHAT_TABLES: &[&str] = &[
    "group_chats",
    "group_memberships",
    "group_events",
    "group_event_recipients",
    "group_dispatches",
    "group_agent_creations",
    "group_exec_contexts",
    "group_target_dispatches",
];

fn db_err(e: impl std::fmt::Display) -> ApiError { ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()) }
fn res_json(r: Result<Value, ApiError>) -> Response { match r { Ok(v) => (StatusCode::OK, Json(v)).into_response(), Err(e) => e.into_response() } }

/// True ONLY for the exact structured JSON sentinel `{"agentsdock_group_action":"no_reply"}`.
pub fn is_structured_no_reply(text: &str) -> bool {
    let raw = text.trim();
    if raw.is_empty() { return false; }
    let candidate = if let Some(rest) = raw.strip_prefix("```") {
        let after_lang = rest.split_once('\n').map(|(_, r)| r).unwrap_or("");
        after_lang.strip_suffix("```").map(str::trim).unwrap_or("")
    } else {
        raw
    };
    if !candidate.starts_with('{') || !candidate.ends_with('}') { return false; }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(candidate) else { return false; };
    map.len() == 1 && map.get("agentsdock_group_action").and_then(Value::as_str) == Some("no_reply")
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn new_id(prefix: &str, hex_len: usize) -> String {
    format!("{prefix}_{}", &Uuid::new_v4().simple().to_string()[..hex_len])
}

fn payload_sha256(val: &Value) -> String {
    hex::encode(Sha256::digest(serde_json::to_vec(val).unwrap_or_default()))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MemberSpec {
    #[serde(default)]
    pub server_identity: Option<String>,
    pub session_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
}

pub struct GroupChatManager {
    store: Arc<ServerStore>,
    db: Arc<UnifiedMetaDb>,
    revision: AtomicU64,
    group_hubs: Mutex<HashMap<String, broadcast::Sender<Value>>>,
    pump_wake: Arc<Notify>,
    remote_mgr: RwLock<Option<Arc<crate::remote_servers_api::RemoteServerManager>>>,
}

impl GroupChatManager {
    pub fn open(store: Arc<ServerStore>, state_dir: PathBuf) -> Result<Arc<Self>> {
        let db = UnifiedMetaDb::open_for_state_dir(&state_dir)?;
        db.init_subsystem_once("group_chats", |conn| conn.execute_batch(SCHEMA_SQL))?;
        db.migrate_legacy_file_once("group_chats", &state_dir.join("group_chats.db"), GROUP_CHAT_TABLES)?;
        Ok(Arc::new(Self {
            store,
            db,
            revision: AtomicU64::new(1),
            group_hubs: Mutex::new(HashMap::new()),
            pump_wake: Arc::new(Notify::new()),
            remote_mgr: RwLock::new(None),
        }))
    }

    pub fn set_remote_manager(&self, mgr: Arc<crate::remote_servers_api::RemoteServerManager>) {
        *self.remote_mgr.write() = Some(mgr);
    }

    pub fn from_store(store: Arc<ServerStore>) -> Result<Arc<Self>> {
        let dir = default_state_dir(&store);
        Self::open(store, dir)
    }

    pub fn unified_db(&self) -> &Arc<UnifiedMetaDb> { &self.db }

    pub fn revision(&self) -> u64 { self.revision.load(Ordering::Acquire) }
    fn bump_revision(&self) -> u64 { self.revision.fetch_add(1, Ordering::AcqRel) + 1 }

    pub fn subscribe(&self, group_id: &str) -> broadcast::Receiver<Value> {
        let mut map = self.group_hubs.lock();
        map.entry(group_id.to_string()).or_insert_with(|| broadcast::channel(128).0).subscribe()
    }

    fn emit(&self, group_id: &str, pkt: Value) {
        if let Some(tx) = self.group_hubs.lock().get(group_id) {
            let _ = tx.send(pkt);
        }
    }

    fn project_event_row(group_id: &str, r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
        let seq: i64 = r.get(0)?;
        let eid: String = r.get(1)?;
        let ev_type: String = r.get(2)?;
        let wave_id: i64 = r.get(3)?;
        let relay_round: i64 = r.get(4)?;
        let sender_kind: String = r.get(5)?;
        let sender_membership_id: Option<String> = r.get(6)?;
        let sender_server_identity: Option<String> = r.get(7)?;
        let sender_server_name: Option<String> = r.get(8)?;
        let sender_session_id: Option<String> = r.get(9)?;
        let sender_title: Option<String> = r.get(10)?;
        let sender_backend: Option<String> = r.get(11)?;
        let text: String = r.get(12)?;
        let dispatch_id: Option<String> = r.get(13)?;
        let client_request_id: Option<String> = r.get(14)?;
        let meta_raw: String = r.get(15)?;
        let ts: String = r.get(16)?;
        let metadata: Value = serde_json::from_str(&meta_raw).ok().filter(Value::is_object).unwrap_or_else(|| json!({}));
        Ok(json!({
            "group_id": group_id,
            "seq": seq,
            "id": eid,
            "event_id": eid,
            "type": ev_type,
            "wave_id": wave_id,
            "relay_round": relay_round,
            "sender_kind": sender_kind,
            "sender_membership_id": sender_membership_id,
            "sender_server_identity": sender_server_identity,
            "sender_server_name": sender_server_name,
            "sender_session_id": sender_session_id,
            "sender_title": sender_title,
            "sender_backend": sender_backend,
            "text": text,
            "dispatch_id": dispatch_id,
            "client_request_id": client_request_id,
            "metadata": metadata,
            "ts": ts,
        }))
    }

    fn build_event_json(
        group_id: &str,
        seq: i64,
        event_id: &str,
        ev_type: &str,
        wave_id: i64,
        relay_round: i64,
        sender_kind: &str,
        sender_membership_id: Option<&str>,
        sender_server_identity: Option<&str>,
        sender_server_name: Option<&str>,
        sender_session_id: Option<&str>,
        sender_title: Option<&str>,
        sender_backend: Option<&str>,
        text: &str,
        dispatch_id: Option<&str>,
        client_request_id: Option<&str>,
        metadata: Value,
        ts: &str,
    ) -> Value {
        json!({
            "group_id": group_id,
            "seq": seq,
            "id": event_id,
            "event_id": event_id,
            "type": ev_type,
            "wave_id": wave_id,
            "relay_round": relay_round,
            "sender_kind": sender_kind,
            "sender_membership_id": sender_membership_id,
            "sender_server_identity": sender_server_identity,
            "sender_server_name": sender_server_name,
            "sender_session_id": sender_session_id,
            "sender_title": sender_title,
            "sender_backend": sender_backend,
            "text": text,
            "dispatch_id": dispatch_id,
            "client_request_id": client_request_id,
            "metadata": if metadata.is_object() { metadata } else { json!({}) },
            "ts": ts,
        })
    }

    fn project_group(conn: &Connection, group_id: &str) -> Result<Option<Value>, ApiError> {
        let row = conn.query_row(
            "SELECT id,home_server_identity,home_server_name,entry_server_identity,folder,title,max_relay_rounds,current_wave_id,stop_epoch,latest_seq,last_read_seq,created_at,updated_at,latest_event_at FROM group_chats WHERE id=?1",
            [group_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, i64>(6)?, r.get::<_, i64>(7)?, r.get::<_, i64>(8)?, r.get::<_, i64>(9)?, r.get::<_, i64>(10)?, r.get::<_, String>(11)?, r.get::<_, String>(12)?, r.get::<_, String>(13)?)),
        ).optional().map_err(db_err)?;
        let Some((id, home_srv, home_name, entry_srv, folder, title, max_relay, wave_id, stop_epoch, latest_seq, last_read_seq, created_at, updated_at, latest_event_at)) = row else { return Ok(None); };
        let mut stmt = conn.prepare("SELECT membership_id,server_identity,server_name,session_id,member_key,title,backend,joined_seq,last_delivered_seq,joined_at FROM group_memberships WHERE group_id=?1 AND removed_seq IS NULL ORDER BY joined_seq ASC, membership_id ASC").map_err(db_err)?;
        let members: Vec<Value> = stmt.query_map([group_id], |r| {
            let member_key: String = r.get(4)?;
            Ok(json!({
                "membership_id": r.get::<_, String>(0)?,
                "key": member_key,
                "member_key": member_key,
                "server_identity": r.get::<_, String>(1)?,
                "server_name": r.get::<_, String>(2)?,
                "session_id": r.get::<_, String>(3)?,
                "title": r.get::<_, String>(5)?,
                "backend": r.get::<_, String>(6)?,
                "joined_seq": r.get::<_, i64>(7)?,
                "last_delivered_seq": r.get::<_, i64>(8)?,
                "joined_at": r.get::<_, String>(9)?,
            }))
        }).map_err(db_err)?.filter_map(Result::ok).collect();
        let mut act = conn.prepare(
            "SELECT d.dispatch_id,d.membership_id,d.state,d.wave_id,d.relay_round,d.remote_run_id,d.remote_queued_id,d.created_at
             FROM group_dispatches d
             JOIN group_memberships m ON m.membership_id = d.membership_id
             WHERE d.group_id=?1 AND d.state IN ('pending','sending','running')
               AND d.cancel_requested = 0 AND m.removed_seq IS NULL
             ORDER BY d.created_at ASC"
        ).map_err(db_err)?;
        let mut active_members: BTreeMap<String, Value> = BTreeMap::new();
        for row in act.query_map([group_id], |r| Ok((
            r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?, r.get::<_, i64>(4)?, r.get::<_, Option<String>>(5)?,
            r.get::<_, Option<String>>(6)?, r.get::<_, String>(7)?,
        ))).map_err(db_err)?.filter_map(Result::ok) {
            let (did, mid, raw_state, wid, rr, run_id, qid, started_at) = row;
            let state = if raw_state == "running" { "running" } else { "queued" };
            active_members.insert(mid.clone(), json!({
                "dispatch_id": did,
                "membership_id": mid,
                "state": state,
                "wave_id": wid,
                "relay_round": rr,
                "run_id": run_id,
                "queued_id": qid,
                "started_at": started_at,
            }));
        }
        let mut cstmt = conn.prepare(
            "SELECT d.dispatch_id,d.membership_id,COALESCE(m.member_key, d.server_identity || '/' || d.session_id),d.server_identity,d.session_id,COALESCE(m.title, d.session_id),d.state
             FROM group_dispatches d LEFT JOIN group_memberships m ON m.membership_id=d.membership_id
             WHERE d.group_id=?1 AND d.cancel_requested=1 AND d.cancel_confirmed=0 ORDER BY d.created_at ASC"
        ).map_err(db_err)?;
        let pending_cancels: Vec<Value> = cstmt.query_map([group_id], |r| Ok(json!({
            "dispatch_id": r.get::<_, String>(0)?,
            "membership_id": r.get::<_, String>(1)?,
            "member_key": r.get::<_, String>(2)?,
            "server_identity": r.get::<_, String>(3)?,
            "session_id": r.get::<_, String>(4)?,
            "title": r.get::<_, String>(5)?,
            "state": r.get::<_, String>(6)?,
        }))).map_err(db_err)?.filter_map(Result::ok).collect();
        Ok(Some(json!({
            "id": id, "home_server_identity": home_srv, "home_server_name": home_name, "entry_server_identity": entry_srv, "folder": folder, "title": title,
            "max_relay_rounds": max_relay, "wave_id": wave_id, "stop_epoch": stop_epoch, "latest_seq": latest_seq, "last_read_seq": last_read_seq,
            "unread": latest_seq > last_read_seq, "member_count": members.len(), "members": members, "active_members": active_members,
            "pending_cancellations": pending_cancels, "running": !active_members.is_empty(), "created_at": created_at, "updated_at": updated_at, "latest_event_at": latest_event_at,
        })))
    }

    pub fn list_groups(&self) -> Result<Vec<Value>, ApiError> {
        self.db.read(|conn| {
            let mut stmt = conn.prepare("SELECT id FROM group_chats ORDER BY latest_event_at DESC, created_at DESC").map_err(db_err)?;
            let ids: Vec<String> = stmt.query_map([], |r| r.get(0)).map_err(db_err)?.filter_map(Result::ok).collect();
            let mut out = Vec::with_capacity(ids.len());
            for id in ids { if let Some(g) = Self::project_group(conn, &id)? { out.push(g); } }
            Ok(out)
        })
    }

    pub fn create_group(&self, title: Option<String>, folder: Option<String>, entry_server: Option<String>, members: Vec<MemberSpec>, max_relay: Option<i64>) -> Result<Value, ApiError> {
        let relay = max_relay.unwrap_or(DEFAULT_MAX_RELAY_ROUNDS);
        if !(0..=MAX_MAX_RELAY_ROUNDS).contains(&relay) { return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, format!("max_relay_rounds must be 0..={MAX_MAX_RELAY_ROUNDS}"))); }
        if members.len() > MAX_GROUP_MEMBERS { return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "too many members")); }
        let clean_title: String = title.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("New Group Chat").chars().take(160).collect();
        let clean_folder: String = folder.as_deref().map(|s| s.trim().trim_matches('/')).filter(|s| !s.is_empty()).unwrap_or("General").chars().take(240).collect();
        let home_srv = self.store.server_identity().to_string();
        let entry_srv = entry_server.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| home_srv.clone());
        let (gid, now) = (new_id("grp", 16), Utc::now().to_rfc3339());
        let group = self.db.write(|conn| {
            conn.execute("INSERT INTO group_chats (id,home_server_identity,home_server_name,entry_server_identity,folder,title,max_relay_rounds,created_at,updated_at,latest_event_at) VALUES (?1,?2,'',?3,?4,?5,?6,?7,?7,?7)", params![gid, home_srv, entry_srv, clean_folder, clean_title, relay, now]).map_err(db_err)?;
            for m in members { let _ = self.insert_member_locked(conn, &gid, &m, 0, &now)?; }
            Self::project_group(conn, &gid)?.ok_or_else(ApiError::not_found)
        })?;
        self.bump_revision();
        Ok(group)
    }

    fn insert_member_locked(&self, conn: &Connection, group_id: &str, m: &MemberSpec, seq: i64, now: &str) -> Result<(Value, bool), ApiError> {
        let sid = m.session_id.trim();
        if sid.is_empty() { return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "member session_id is required")); }
        let srv = m.server_identity.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or_else(|| self.store.server_identity());
        let mkey = format!("{srv}/{sid}");
        if let Some((mid, sname, title, backend, jseq, ldseq, jat)) = conn.query_row(
            "SELECT membership_id,server_name,title,backend,joined_seq,last_delivered_seq,joined_at FROM group_memberships WHERE group_id=?1 AND member_key=?2 AND removed_seq IS NULL",
            params![group_id, mkey],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?, r.get::<_, i64>(5)?, r.get::<_, String>(6)?)),
        ).optional().unwrap_or(None) {
            return Ok((json!({
                "membership_id": mid,
                "key": mkey,
                "member_key": mkey,
                "server_identity": srv,
                "server_name": sname,
                "session_id": sid,
                "title": title,
                "backend": backend,
                "joined_seq": jseq,
                "last_delivered_seq": ldseq,
                "joined_at": jat,
            }), false));
        }
        let local_sess = if srv == self.store.server_identity() { self.store.get_session(sid).ok().flatten() } else { None };
        let title = m.title.clone().or_else(|| local_sess.as_ref().map(|s| s.title.clone())).unwrap_or_else(|| sid.to_string());
        let backend = m.backend.clone().or_else(|| local_sess.as_ref().map(|s| format!("{:?}", s.backend).to_ascii_lowercase())).unwrap_or_else(|| "claude".into());
        let mid = new_id("gmem", 16);
        conn.execute("INSERT INTO group_memberships (membership_id,group_id,server_identity,server_name,session_id,member_key,title,backend,joined_seq,joined_at) VALUES (?1,?2,?3,'',?4,?5,?6,?7,?8,?9)", params![mid, group_id, srv, sid, mkey, title, backend, seq, now]).map_err(db_err)?;
        Ok((json!({
            "membership_id": mid,
            "key": mkey,
            "member_key": mkey,
            "server_identity": srv,
            "server_name": "",
            "session_id": sid,
            "title": title,
            "backend": backend,
            "joined_seq": seq,
            "last_delivered_seq": 0,
            "joined_at": now,
        }), true))
    }

    pub fn get_group(&self, group_id: &str, after: Option<i64>, before: Option<i64>, limit: i64) -> Result<Value, ApiError> {
        let cap = limit.clamp(1, MAX_EVENTS_PAGE_LIMIT);
        self.db.read(|conn| {
            let group = Self::project_group(conn, group_id)?.ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "group chat not found"))?;
            let (sql, bound): (&str, Vec<rusqlite::types::Value>) = if let Some(a) = after {
                ("SELECT seq,event_id,type,wave_id,relay_round,sender_kind,sender_membership_id,sender_server_identity,sender_server_name,sender_session_id,sender_title,sender_backend,text,dispatch_id,client_request_id,metadata_json,ts FROM group_events WHERE group_id=?1 AND seq>?2 ORDER BY seq ASC LIMIT ?3", vec![group_id.to_string().into(), a.into(), (cap + 1).into()])
            } else if let Some(b) = before {
                ("SELECT seq,event_id,type,wave_id,relay_round,sender_kind,sender_membership_id,sender_server_identity,sender_server_name,sender_session_id,sender_title,sender_backend,text,dispatch_id,client_request_id,metadata_json,ts FROM group_events WHERE group_id=?1 AND seq<?2 ORDER BY seq DESC LIMIT ?3", vec![group_id.to_string().into(), b.into(), (cap + 1).into()])
            } else {
                ("SELECT seq,event_id,type,wave_id,relay_round,sender_kind,sender_membership_id,sender_server_identity,sender_server_name,sender_session_id,sender_title,sender_backend,text,dispatch_id,client_request_id,metadata_json,ts FROM group_events WHERE group_id=?1 ORDER BY seq DESC LIMIT ?2", vec![group_id.to_string().into(), (cap + 1).into()])
            };
            let mut stmt = conn.prepare(sql).map_err(db_err)?;
            let mut events: Vec<Value> = stmt.query_map(rusqlite::params_from_iter(bound), |r| Self::project_event_row(group_id, r)).map_err(db_err)?.filter_map(Result::ok).collect();
            let has_more = events.len() as i64 > cap;
            events.truncate(cap as usize);
            if after.is_none() { events.reverse(); }
            Ok(json!({ "group": group, "events": events, "has_more": has_more, "latest_seq": group["latest_seq"].as_i64().unwrap_or(0) }))
        })
    }

    pub fn update_group(&self, group_id: &str, title: Option<String>, folder: Option<String>, max_relay: Option<i64>) -> Result<Value, ApiError> {
        let group = self.db.write(|conn| {
            if Self::project_group(conn, group_id)?.is_none() { return Err(ApiError::detail(StatusCode::NOT_FOUND, "group chat not found")); }
            let now = Utc::now().to_rfc3339();
            if let Some(r) = max_relay {
                if !(0..=MAX_MAX_RELAY_ROUNDS).contains(&r) { return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid max_relay_rounds")); }
                let _ = conn.execute("UPDATE group_chats SET max_relay_rounds=?1, updated_at=?2 WHERE id=?3", params![r, now, group_id]);
            }
            if let Some(t) = title.as_deref().map(str::trim).filter(|s| !s.is_empty()) { let _ = conn.execute("UPDATE group_chats SET title=?1, updated_at=?2 WHERE id=?3", params![truncate_utf8_bytes(t, 160), now, group_id]); }
            if let Some(f) = folder.as_deref().map(|s| s.trim().trim_matches('/')).filter(|s| !s.is_empty()) { let _ = conn.execute("UPDATE group_chats SET folder=?1, updated_at=?2 WHERE id=?3", params![truncate_utf8_bytes(f, 240), now, group_id]); }
            Self::project_group(conn, group_id)?.ok_or_else(ApiError::not_found)
        })?;
        self.bump_revision();
        self.emit(group_id, json!({ "type": "group_state", "server_identity": self.store.server_identity(), "group_id": group_id, "group": group }));
        Ok(group)
    }

    pub fn delete_group(&self, group_id: &str) -> Result<(), ApiError> {
        let changed = self.db.write(|conn| conn.execute("DELETE FROM group_chats WHERE id=?1", [group_id])).map_err(db_err)?;
        if changed == 0 { return Err(ApiError::detail(StatusCode::NOT_FOUND, "group chat not found")); }
        self.bump_revision();
        Ok(())
    }

    pub fn add_members(&self, group_id: &str, members: Vec<MemberSpec>) -> Result<Value, ApiError> {
        let (group, added, events) = self.db.write(|conn| {
            let (mut latest_seq, wave_id): (i64, i64) = conn.query_row("SELECT latest_seq, current_wave_id FROM group_chats WHERE id=?1", [group_id], |r| Ok((r.get(0)?, r.get(1)?))).optional().map_err(db_err)?.ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "group chat not found"))?;
            let now = Utc::now().to_rfc3339();
            let mut added = Vec::new();
            let mut events = Vec::new();
            for m in members {
                let next_seq = latest_seq + 1;
                let (mem, inserted) = self.insert_member_locked(conn, group_id, &m, next_seq, &now)?;
                if !inserted {
                    continue;
                }
                latest_seq = next_seq;
                let eid = new_id("gevt", 16);
                let title = mem["title"].as_str().unwrap_or("");
                let text = format!("{title} joined the group");
                let mid = mem["membership_id"].as_str();
                let srv = mem["server_identity"].as_str();
                let sname = mem["server_name"].as_str();
                let sid = mem["session_id"].as_str();
                let backend = mem["backend"].as_str();
                conn.execute(
                    "INSERT INTO group_events (group_id,seq,event_id,type,wave_id,relay_round,sender_kind,sender_membership_id,sender_server_identity,sender_server_name,sender_session_id,sender_title,sender_backend,text,ts) VALUES (?1,?2,?3,'group_member_joined',?4,0,'system',?5,?6,?7,?8,?9,?10,?11,?12)",
                    params![group_id, latest_seq, eid, wave_id, mid, srv, sname, sid, title, backend, text, now],
                ).map_err(db_err)?;
                events.push(Self::build_event_json(group_id, latest_seq, &eid, "group_member_joined", wave_id, 0, "system", mid, srv, sname, sid, Some(title), backend, &text, None, None, json!({}), &now));
                added.push(mem);
            }
            if !events.is_empty() {
                let _ = conn.execute("UPDATE group_chats SET latest_seq=?1, updated_at=?2, latest_event_at=?2 WHERE id=?3", params![latest_seq, now, group_id]);
            }
            let group = Self::project_group(conn, group_id)?.ok_or_else(ApiError::not_found)?;
            Ok::<_, ApiError>((group, added, events))
        })?;
        if !events.is_empty() {
            self.bump_revision();
            for evt in &events {
                self.emit(group_id, json!({ "type": "group_event", "server_identity": self.store.server_identity(), "group_id": group_id, "event": evt, "group": group }));
            }
            self.emit(group_id, json!({ "type": "group_state", "server_identity": self.store.server_identity(), "group_id": group_id, "group": group }));
        }
        Ok(json!({ "group": group, "added": added, "events": events }))
    }

    pub fn remove_member(&self, group_id: &str, server_identity: Option<&str>, session_or_member_id: &str) -> Result<Value, ApiError> {
        let srv = server_identity.map(str::trim).filter(|s| !s.is_empty()).unwrap_or_else(|| self.store.server_identity());
        let (group, evt) = self.db.write(|conn| {
            let (latest_seq, wave_id): (i64, i64) = conn.query_row("SELECT latest_seq, current_wave_id FROM group_chats WHERE id=?1", [group_id], |r| Ok((r.get(0)?, r.get(1)?))).optional().map_err(db_err)?.ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "group chat not found"))?;
            let found: Option<(String, String, String, String, String, String)> = conn.query_row(
                "SELECT membership_id,server_identity,server_name,session_id,title,backend FROM group_memberships WHERE group_id=?1 AND removed_seq IS NULL AND (membership_id=?2 OR (server_identity=?3 AND session_id=?2))",
                params![group_id, session_or_member_id, srv],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            ).optional().map_err(db_err)?;
            let Some((mid, msrv, msname, msid, mtitle, mbackend)) = found else {
                return Err(ApiError::detail(StatusCode::NOT_FOUND, "group member not found"));
            };
            let now = Utc::now().to_rfc3339();
            let next_seq = latest_seq + 1;
            let eid = new_id("gevt", 16);
            let text = format!("{mtitle} left the group");
            conn.execute("UPDATE group_memberships SET removed_seq=?1, removed_at=?2 WHERE membership_id=?3", params![next_seq, now, mid]).map_err(db_err)?;
            conn.execute(
                "UPDATE group_dispatches SET state='stopped', cancel_requested=1, cancel_confirmed=1, updated_at=?1, finished_at=?1 \
                 WHERE group_id=?2 AND membership_id=?3 AND state IN ('pending','sending','running')",
                params![now, group_id, mid],
            ).map_err(db_err)?;
            conn.execute(
                "INSERT INTO group_events (group_id,seq,event_id,type,wave_id,relay_round,sender_kind,sender_membership_id,sender_server_identity,sender_server_name,sender_session_id,sender_title,sender_backend,text,ts) VALUES (?1,?2,?3,'group_member_removed',?4,0,'system',?5,?6,?7,?8,?9,?10,?11,?12)",
                params![group_id, next_seq, eid, wave_id, mid, msrv, msname, msid, mtitle, mbackend, text, now],
            ).map_err(db_err)?;
            let _ = conn.execute("UPDATE group_chats SET latest_seq=?1, updated_at=?2, latest_event_at=?2 WHERE id=?3", params![next_seq, now, group_id]);
            let group = Self::project_group(conn, group_id)?.ok_or_else(ApiError::not_found)?;
            let evt = Self::build_event_json(group_id, next_seq, &eid, "group_member_removed", wave_id, 0, "system", Some(&mid), Some(&msrv), Some(&msname), Some(&msid), Some(&mtitle), Some(&mbackend), &text, None, None, json!({}), &now);
            Ok::<_, ApiError>((group, evt))
        })?;
        self.bump_revision();
        self.emit(group_id, json!({ "type": "group_event", "server_identity": self.store.server_identity(), "group_id": group_id, "event": evt, "group": group }));
        Ok(json!({ "group": group, "event": evt, "removed": true }))
    }

    pub fn send_user_message(&self, group_id: &str, text: &str, add_members: Vec<MemberSpec>, client_request_id: Option<String>) -> Result<Value, ApiError> {
        let clean = text.trim();
        if clean.is_empty() || clean.chars().count() > 64_000 { return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "message text must be 1..=64000 chars")); }
        let (emitted, resp) = self.db.write(|conn| {
            let (latest_seq, wave_id, stop_epoch): (i64, i64, i64) = conn.query_row("SELECT latest_seq, current_wave_id, stop_epoch FROM group_chats WHERE id=?1", [group_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional().map_err(db_err)?.ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "group chat not found"))?;
            if let Some(ref cid) = client_request_id {
                if let Some(existing_evt) = conn.query_row(
                    "SELECT seq,event_id,type,wave_id,relay_round,sender_kind,sender_membership_id,sender_server_identity,sender_server_name,sender_session_id,sender_title,sender_backend,text,dispatch_id,client_request_id,metadata_json,ts FROM group_events WHERE group_id=?1 AND client_request_id=?2",
                    params![group_id, cid],
                    |r| Self::project_event_row(group_id, r),
                ).optional().unwrap_or(None) {
                    let group = Self::project_group(conn, group_id)?.ok_or_else(ApiError::not_found)?;
                    return Ok((None, json!({ "group": group, "event": existing_evt, "added_members": [], "deduplicated": true, "duplicate": true })));
                }
            }
            let now = Utc::now().to_rfc3339();
            let mut added_members = Vec::new();
            for m in add_members {
                let (mem, inserted) = self.insert_member_locked(conn, group_id, &m, latest_seq, &now)?;
                if inserted {
                    added_members.push(mem);
                }
            }
            let (seq, next_wave, event_id) = (latest_seq + 1, wave_id + 1, new_id("gevt", 16));
            conn.execute("INSERT INTO group_events (group_id,seq,event_id,type,wave_id,relay_round,sender_kind,text,client_request_id,ts) VALUES (?1,?2,?3,'group_user_message',?4,0,'user',?5,?6,?7)", params![group_id, seq, event_id, next_wave, clean, client_request_id, now]).map_err(db_err)?;
            let mut mstmt = conn.prepare("SELECT membership_id,server_identity,session_id FROM group_memberships WHERE group_id=?1 AND removed_seq IS NULL").map_err(db_err)?;
            let active: Vec<(String, String, String)> = mstmt.query_map([group_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(db_err)?.filter_map(Result::ok).collect();
            for (mid, srv, sid) in &active {
                let _ = conn.execute("INSERT OR IGNORE INTO group_event_recipients (group_id,seq,membership_id) VALUES (?1,?2,?3)", params![group_id, seq, mid]);
                let _ = conn.execute("INSERT INTO group_dispatches (dispatch_id,group_id,membership_id,server_identity,session_id,wave_id,relay_round,stop_epoch,from_seq,to_seq,prompt,display_prompt,state,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,0,?7,?8,?8,?9,?9,'pending',?10,?10)", params![new_id("gdsp", 24), group_id, mid, srv, sid, next_wave, stop_epoch, seq, clean, now]);
            }
            let _ = conn.execute("UPDATE group_chats SET latest_seq=?1, last_read_seq=?1, current_wave_id=?2, updated_at=?3, latest_event_at=?3 WHERE id=?4", params![seq, next_wave, now, group_id]);
            let group = Self::project_group(conn, group_id)?.ok_or_else(ApiError::not_found)?;
            let evt = Self::build_event_json(group_id, seq, &event_id, "group_user_message", next_wave, 0, "user", None, None, None, None, None, None, clean, None, client_request_id.as_deref(), json!({}), &now);
            Ok((Some((group.clone(), evt.clone())), json!({ "group": group, "event": evt, "added_members": added_members, "deduplicated": false })))
        })?;
        if let Some((group, evt)) = emitted {
            self.bump_revision();
            self.emit(group_id, json!({ "type": "group_event", "server_identity": self.store.server_identity(), "group_id": group_id, "event": evt, "group": group }));
            self.pump_wake.notify_one();
        }
        Ok(resp)
    }

    pub fn stop_group(&self, group_id: &str) -> Result<Value, ApiError> {
        let (group, cancelled, evt) = self.db.write(|conn| {
            let (latest_seq, wave_id): (i64, i64) = conn.query_row("SELECT latest_seq, current_wave_id FROM group_chats WHERE id=?1", [group_id], |r| Ok((r.get(0)?, r.get(1)?))).optional().map_err(db_err)?.ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "group chat not found"))?;
            let now = Utc::now().to_rfc3339();
            let cancelled = conn.execute("UPDATE group_dispatches SET state='stopped', cancel_requested=1, cancel_confirmed=1, updated_at=?1, finished_at=?1 WHERE group_id=?2 AND state IN ('pending','sending','running')", params![now, group_id]).unwrap_or(0);
            let next_seq = latest_seq + 1;
            let eid = new_id("gevt", 16);
            let text = "Group chat stopped";
            conn.execute(
                "INSERT INTO group_events (group_id,seq,event_id,type,wave_id,relay_round,sender_kind,text,ts) VALUES (?1,?2,?3,'group_stopped',?4,0,'system',?5,?6)",
                params![group_id, next_seq, eid, wave_id, text, now],
            ).map_err(db_err)?;
            let _ = conn.execute("UPDATE group_chats SET stop_epoch=stop_epoch+1, latest_seq=?1, updated_at=?2, latest_event_at=?2 WHERE id=?3", params![next_seq, now, group_id]);
            let group = Self::project_group(conn, group_id)?.ok_or_else(ApiError::not_found)?;
            let evt = Self::build_event_json(group_id, next_seq, &eid, "group_stopped", wave_id, 0, "system", None, None, None, None, None, None, text, None, None, json!({ "cancelled_count": cancelled }), &now);
            Ok::<_, ApiError>((group, cancelled, evt))
        })?;
        self.bump_revision();
        self.emit(group_id, json!({ "type": "group_event", "server_identity": self.store.server_identity(), "group_id": group_id, "event": evt, "group": group }));
        Ok(json!({ "group": group, "event": evt, "cancelled_count": cancelled, "cancelled": cancelled }))
    }

    pub fn mark_read(&self, group_id: &str, seq: Option<i64>) -> Result<Value, ApiError> {
        let group = self.db.write(|conn| {
            let latest_seq: i64 = conn.query_row("SELECT latest_seq FROM group_chats WHERE id=?1", [group_id], |r| r.get(0)).optional().map_err(db_err)?.ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "group chat not found"))?;
            let _ = conn.execute("UPDATE group_chats SET last_read_seq=MAX(last_read_seq, ?1) WHERE id=?2", params![seq.unwrap_or(latest_seq).min(latest_seq).max(0), group_id]);
            Self::project_group(conn, group_id)?.ok_or_else(ApiError::not_found)
        })?;
        self.bump_revision();
        Ok(group)
    }

    pub fn recover_on_startup(&self) -> usize {
        let (recovered, has_pending) = self.db.write(|conn| {
            let recovered = conn.execute("UPDATE group_dispatches SET state='pending', send_attempted=0, updated_at=?1 WHERE state='sending' AND send_attempted=1 AND target_acked=0", [Utc::now().to_rfc3339()]).unwrap_or(0);
            let pending = conn.query_row("SELECT COUNT(*) FROM group_dispatches WHERE state='pending'", [], |r| r.get::<_, i64>(0)).unwrap_or(0) > 0;
            (recovered, pending)
        });
        if has_pending { self.pump_wake.notify_one(); }
        recovered
    }

    /// Executes pending wave dispatches **concurrently** across distinct `(server_identity, session_id)`
    /// targets while preserving FIFO order within each member session.
    pub async fn run_dispatch_pump_concurrent_once<F, Fut>(self: &Arc<Self>, runner: F) -> usize
    where
        F: Fn(String, String, String, String, String, String, i64) -> Fut + Send + Sync,
        Fut: std::future::Future<Output = Result<String, String>> + Send,
    {
        tokio::time::sleep(COALESCE_DELAY).await;
        let db = self.db.clone();
        let pending: Vec<(String, String, String, String, String, i64, i64, String)> =
            tokio::task::spawn_blocking(move || {
                db.read(|conn| {
                    let mut stmt = conn.prepare(
                        "SELECT d.dispatch_id,d.group_id,d.membership_id,d.server_identity,d.session_id,d.wave_id,d.relay_round,d.prompt \
                         FROM group_dispatches d JOIN group_chats g ON g.id=d.group_id \
                         JOIN group_memberships m ON m.membership_id=d.membership_id \
                         WHERE d.state='pending' AND d.stop_epoch=g.stop_epoch AND d.cancel_requested=0 AND m.removed_seq IS NULL ORDER BY d.created_at ASC LIMIT 32",
                    ).unwrap();
                    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))
                        .unwrap()
                        .filter_map(Result::ok)
                        .collect()
                })
            })
            .await
            .unwrap_or_default();
        if pending.is_empty() {
            return 0;
        }
        let mut by_member: BTreeMap<(String, String), Vec<(String, String, String, String, String, i64, i64, String)>> = BTreeMap::new();
        for item in pending {
            by_member.entry((item.3.clone(), item.4.clone())).or_default().push(item);
        }
        let runner_ref = &runner;
        let bucket_futs = by_member.into_values().map(|bucket| async move {
            let mut count = 0usize;
            for (did, gid, mid, srv_id, sid, wave_id, relay_round, prompt) in bucket {
                let (max_relay, wave_relays): (i64, i64) = self.db.write(|conn| {
                    let mr = conn.query_row("SELECT max_relay_rounds FROM group_chats WHERE id=?1", [&gid], |r| r.get(0)).unwrap_or(DEFAULT_MAX_RELAY_ROUNDS);
                    let wr = conn.query_row("SELECT COUNT(*) FROM group_dispatches WHERE group_id=?1 AND wave_id=?2 AND relay_round>0", params![gid, wave_id], |r| r.get(0)).unwrap_or(0);
                    let _ = conn.execute("UPDATE group_dispatches SET state='sending', send_attempted=1, updated_at=?1 WHERE dispatch_id=?2", params![Utc::now().to_rfc3339(), did]);
                    (mr, wr)
                });
                if relay_round > max_relay || wave_relays >= MAX_WAVE_AUTO_RELAYS_HARD_CAP {
                    self.db.write(|conn| {
                        let _ = conn.execute("UPDATE group_dispatches SET state='dropped', updated_at=?1, finished_at=?1 WHERE dispatch_id=?2", params![Utc::now().to_rfc3339(), did]);
                    });
                    continue;
                }
                match runner_ref(did.clone(), gid.clone(), mid.clone(), srv_id, sid.clone(), prompt, relay_round).await {
                    Ok(reply) if is_structured_no_reply(&reply) => {
                        self.db.write(|conn| {
                            let _ = conn.execute("UPDATE group_dispatches SET state='no_reply', target_acked=1, updated_at=?1, finished_at=?1 WHERE dispatch_id=?2", params![Utc::now().to_rfc3339(), did]);
                        });
                    }
                    Ok(reply) => {
                        let emitted = self.db.write(|conn| {
                            let next_seq: i64 = conn.query_row("SELECT latest_seq+1 FROM group_chats WHERE id=?1", [&gid], |r| r.get(0)).unwrap_or(1);
                            let (eid, ts) = (new_id("gevt", 16), Utc::now().to_rfc3339());
                            let meta: Option<(String, String, String, String)> = conn.query_row(
                                "SELECT server_identity,server_name,title,backend FROM group_memberships WHERE membership_id=?1",
                                [&mid],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                            ).optional().unwrap_or(None);
                            let (msrv, msname, mtitle, mbackend) = meta.unwrap_or_else(|| (self.store.server_identity().to_string(), String::new(), sid.clone(), "claude".into()));
                            let _ = conn.execute("INSERT INTO group_events (group_id,seq,event_id,type,wave_id,relay_round,sender_kind,sender_membership_id,sender_server_identity,sender_server_name,sender_session_id,sender_title,sender_backend,text,dispatch_id,ts) VALUES (?1,?2,?3,'group_agent_message',?4,?5,'agent',?6,?7,?8,?9,?10,?11,?12,?13,?14)", params![gid, next_seq, eid, wave_id, relay_round, mid, msrv, msname, sid, mtitle, mbackend, reply, did, ts]);
                            let _ = conn.execute("UPDATE group_chats SET latest_seq=?1, updated_at=?2, latest_event_at=?2 WHERE id=?3", params![next_seq, ts, gid]);
                            let _ = conn.execute("UPDATE group_dispatches SET state='completed', target_acked=1, reply_seq=?1, updated_at=?2, finished_at=?2 WHERE dispatch_id=?3", params![next_seq, ts, did]);
                            let evt = Self::build_event_json(&gid, next_seq, &eid, "group_agent_message", wave_id, relay_round, "agent", Some(&mid), Some(&msrv), Some(&msname), Some(&sid), Some(&mtitle), Some(&mbackend), &reply, Some(&did), None, json!({}), &ts);
                            Self::project_group(conn, &gid).ok().flatten().map(|group| (evt, group))
                        });
                        if let Some((evt, group)) = emitted {
                            self.emit(&gid, json!({ "type": "group_event", "server_identity": self.store.server_identity(), "group_id": gid, "event": evt, "group": group }));
                        }
                    }
                    Err(err) => {
                        self.db.write(|conn| {
                            let _ = conn.execute("UPDATE group_dispatches SET state='failed', error_message=?1, updated_at=?2, finished_at=?2 WHERE dispatch_id=?3", params![err, Utc::now().to_rfc3339(), did]);
                        });
                    }
                }
                count += 1;
            }
            count
        });
        join_all(bucket_futs).await.into_iter().sum()
    }

    async fn execute_member_dispatch(
        self: &Arc<Self>,
        dispatch_id: String,
        group_id: String,
        membership_id: String,
        server_identity: String,
        session_id: String,
        prompt: String,
    ) -> Result<String, String> {
        let local_id = self.store.server_identity().to_string();
        if server_identity.is_empty() || server_identity == local_id {
            let sess = self
                .store
                .get_session(&session_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "member session not found".to_string())?;
            let run_id = format!("run_{}", &Uuid::new_v4().simple().to_string()[..12]);
            let mut rx = self.store.subscribe_session(&session_id);
            self.store
                .append_event(
                    &session_id,
                    agentsdock_proto::Event {
                        event_type: "turn_started".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(sess.backend),
                        prompt: Some(prompt.clone()),
                        extra: BTreeMap::from([
                            ("purpose".into(), json!(DISPATCH_PURPOSE)),
                            ("group_id".into(), json!(group_id)),
                            ("dispatch_id".into(), json!(dispatch_id)),
                        ]),
                        ..Default::default()
                    },
                    4096,
                )
                .map_err(|e| e.to_string())?;
            crate::providers::spawn_provider_turn(self.store.clone(), sess, run_id.clone(), prompt);

            let deadline = tokio::time::Instant::now() + Duration::from_secs(10 * 60);
            let mut collected = String::new();
            loop {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() {
                    return Err("group dispatch timed out".into());
                }
                match tokio::time::timeout(rem, rx.recv()).await {
                    Ok(Ok(ev)) => {
                        if ev.run_id.as_deref() != Some(run_id.as_str()) {
                            continue;
                        }
                        match ev.event_type.as_str() {
                            "assistant_text" | "assistant_message" => {
                                if let Some(t) = ev.text.as_deref() {
                                    if ev.delta == Some(true) {
                                        collected.push_str(t);
                                    } else if !t.is_empty() {
                                        collected = t.to_string();
                                    }
                                }
                            }
                            "result" => {
                                if let Some(t) = ev.result_text.as_deref().or(ev.text.as_deref()) {
                                    if !t.is_empty() {
                                        collected = t.to_string();
                                    }
                                }
                            }
                            "turn_finished" => {
                                if let Some(t) = ev.result_text.as_deref().or(ev.text.as_deref()) {
                                    if !t.is_empty() {
                                        collected = t.to_string();
                                    }
                                }
                                return Ok(if collected.trim().is_empty() {
                                    r#"{"agentsdock_group_action":"no_reply"}"#.to_string()
                                } else {
                                    collected
                                });
                            }
                            "turn_stopped" => return Err("member turn stopped".into()),
                            "error" => {
                                return Err(ev.message.or(ev.text).unwrap_or_else(|| "member turn failed".into()));
                            }
                            _ => {}
                        }
                    }
                    Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                    _ => return Err("member event channel closed".into()),
                }
            }
        }

        // Remote member dispatch over pooled QUIC MuxTunnel (transparent HTTP fallback).
        let remote_mgr = self
            .remote_mgr
            .read()
            .clone()
            .ok_or_else(|| "remote server manager unavailable".to_string())?;
        let remote = remote_mgr
            .find_by_server_identity(&server_identity)
            .ok_or_else(|| format!("unknown remote server {server_identity}"))?;
        let quic_target = remote.quic_federation_target();
        let base_http = remote_mgr.target_base_http(&remote);
        let payload = json!({
            "dispatch_id": dispatch_id,
            "home_server_identity": local_id,
            "group_id": group_id,
            "member_session_id": session_id,
            "membership_id": membership_id,
            "prompt": prompt,
        });
        let body = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
        let headers = vec![
            ("content-type".into(), "application/json".into()),
            ("x-agentsdock-token".into(), remote.token.clone()),
        ];
        let (status, resp_bytes) = crate::federation_quic::FederationQuicPool::global()
            .post_json_or_http(
                quic_target.as_ref(),
                &format!("{base_http}/api/admin/group-chats/dispatches"),
                &headers,
                &body,
            )
            .await
            .map_err(|e| e.to_string())?;
        if !(200..300).contains(&status) {
            return Err(format!(
                "remote dispatch rejected ({status}): {}",
                String::from_utf8_lossy(&resp_bytes)
            ));
        }
        let val: Value = serde_json::from_slice(&resp_bytes).unwrap_or_default();
        if let Some(reply) = val
            .get("receipt")
            .and_then(|r| r.get("reply_text"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Ok(reply.to_string());
        }
        Ok(r#"{"agentsdock_group_action":"no_reply"}"#.to_string())
    }

    /// Spawns the live concurrent Group Chat dispatch pump reacting immediately to `pump_wake`.
    pub fn spawn_dispatch_pump(
        self: Arc<Self>,
        mut shutdown_rx: broadcast::Receiver<()>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut sweep = tokio::time::interval(Duration::from_secs(3));
            loop {
                let mgr = Arc::clone(&self);
                let _ = mgr
                    .run_dispatch_pump_concurrent_once(|did, gid, mid, srv, sid, prompt, _rr| {
                        let m = Arc::clone(&mgr);
                        async move { m.execute_member_dispatch(did, gid, mid, srv, sid, prompt).await }
                    })
                    .await;
                tokio::select! {
                    _ = shutdown_rx.recv() => break,
                    _ = self.pump_wake.notified() => {}
                    _ = sweep.tick() => {}
                }
            }
        })
    }

    pub async fn run_dispatch_pump_once<F>(&self, mut runner: F) -> usize where F: FnMut(&str, &str, i64) -> Result<String, String> {
        tokio::time::sleep(COALESCE_DELAY).await;
        let pending: Vec<(String, String, String, String, i64, i64, String)> = self.db.read(|conn| {
            let mut stmt = conn.prepare("SELECT d.dispatch_id,d.group_id,d.membership_id,d.session_id,d.wave_id,d.relay_round,d.prompt FROM group_dispatches d JOIN group_chats g ON g.id=d.group_id JOIN group_memberships m ON m.membership_id=d.membership_id WHERE d.state='pending' AND d.stop_epoch=g.stop_epoch AND d.cancel_requested=0 AND m.removed_seq IS NULL ORDER BY d.created_at ASC LIMIT 32").unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))).unwrap().filter_map(Result::ok).collect()
        });
        let mut processed = 0usize;
        for (did, gid, mid, sid, wave_id, relay_round, prompt) in pending {
            let (max_relay, wave_relays): (i64, i64) = self.db.write(|conn| {
                let mr = conn.query_row("SELECT max_relay_rounds FROM group_chats WHERE id=?1", [&gid], |r| r.get(0)).unwrap_or(DEFAULT_MAX_RELAY_ROUNDS);
                let wr = conn.query_row("SELECT COUNT(*) FROM group_dispatches WHERE group_id=?1 AND wave_id=?2 AND relay_round>0", params![gid, wave_id], |r| r.get(0)).unwrap_or(0);
                let _ = conn.execute("UPDATE group_dispatches SET state='sending', send_attempted=1, updated_at=?1 WHERE dispatch_id=?2", params![Utc::now().to_rfc3339(), did]);
                (mr, wr)
            });
            if relay_round > max_relay || wave_relays >= MAX_WAVE_AUTO_RELAYS_HARD_CAP {
                self.db.write(|conn| {
                    let _ = conn.execute("UPDATE group_dispatches SET state='dropped', updated_at=?1, finished_at=?1 WHERE dispatch_id=?2", params![Utc::now().to_rfc3339(), did]);
                });
                continue;
            }
            match runner(&sid, &prompt, relay_round) {
                Ok(reply) if is_structured_no_reply(&reply) => {
                    self.db.write(|conn| {
                        let _ = conn.execute("UPDATE group_dispatches SET state='no_reply', target_acked=1, updated_at=?1, finished_at=?1 WHERE dispatch_id=?2", params![Utc::now().to_rfc3339(), did]);
                    });
                }
                Ok(reply) => {
                    let emitted = self.db.write(|conn| {
                        let next_seq: i64 = conn.query_row("SELECT latest_seq+1 FROM group_chats WHERE id=?1", [&gid], |r| r.get(0)).unwrap_or(1);
                        let (eid, ts) = (new_id("gevt", 16), Utc::now().to_rfc3339());
                        let meta: Option<(String, String, String, String)> = conn.query_row(
                            "SELECT server_identity,server_name,title,backend FROM group_memberships WHERE membership_id=?1",
                            [&mid],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        ).optional().unwrap_or(None);
                        let (msrv, msname, mtitle, mbackend) = meta.unwrap_or_else(|| (self.store.server_identity().to_string(), String::new(), sid.clone(), "claude".into()));
                        let _ = conn.execute("INSERT INTO group_events (group_id,seq,event_id,type,wave_id,relay_round,sender_kind,sender_membership_id,sender_server_identity,sender_server_name,sender_session_id,sender_title,sender_backend,text,dispatch_id,ts) VALUES (?1,?2,?3,'group_agent_message',?4,?5,'agent',?6,?7,?8,?9,?10,?11,?12,?13,?14)", params![gid, next_seq, eid, wave_id, relay_round, mid, msrv, msname, sid, mtitle, mbackend, reply, did, ts]);
                        let _ = conn.execute("UPDATE group_chats SET latest_seq=?1, updated_at=?2, latest_event_at=?2 WHERE id=?3", params![next_seq, ts, gid]);
                        let _ = conn.execute("UPDATE group_dispatches SET state='completed', target_acked=1, reply_seq=?1, updated_at=?2, finished_at=?2 WHERE dispatch_id=?3", params![next_seq, ts, did]);
                        let evt = Self::build_event_json(&gid, next_seq, &eid, "group_agent_message", wave_id, relay_round, "agent", Some(&mid), Some(&msrv), Some(&msname), Some(&sid), Some(&mtitle), Some(&mbackend), &reply, Some(&did), None, json!({}), &ts);
                        Self::project_group(conn, &gid).ok().flatten().map(|group| (evt, group))
                    });
                    if let Some((evt, group)) = emitted {
                        self.emit(&gid, json!({ "type": "group_event", "server_identity": self.store.server_identity(), "group_id": gid, "event": evt, "group": group }));
                    }
                }
                Err(err) => {
                    self.db.write(|conn| {
                        let _ = conn.execute("UPDATE group_dispatches SET state='failed', error_message=?1, updated_at=?2, finished_at=?2 WHERE dispatch_id=?3", params![err, Utc::now().to_rfc3339(), did]);
                    });
                }
            }
            processed += 1;
        }
        processed
    }

    pub fn accept_target_dispatch(&self, payload: Value) -> Result<Value, ApiError> {
        let did = payload.get("dispatch_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "dispatch_id required"))?.to_string();
        let (home_srv, gid, member_sid, mid) = (payload.get("home_server_identity").and_then(Value::as_str).unwrap_or("").to_string(), payload.get("group_id").and_then(Value::as_str).unwrap_or("").to_string(), payload.get("member_session_id").and_then(Value::as_str).unwrap_or("").to_string(), payload.get("membership_id").and_then(Value::as_str).unwrap_or("").to_string());
        let phash = payload_sha256(&payload);
        self.db.write(|conn| {
            if let Some((eh, exec_sid, status, reply, err)) = conn.query_row("SELECT payload_hash,exec_session_id,status,reply_text,error_message FROM group_target_dispatches WHERE dispatch_id=?1", [&did], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, Option<String>>(4)?))).optional().unwrap_or(None) {
                if eh != phash { return Err(ApiError::detail(StatusCode::CONFLICT, "dispatch_id reused with different payload")); }
                return Ok(json!({ "dispatch_id": did, "exec_session_id": exec_sid, "status": status, "reply_text": reply, "error_message": err }));
            }
            let now = Utc::now().to_rfc3339();
            let exec_sid = match conn.query_row("SELECT exec_session_id FROM group_exec_contexts WHERE home_server_identity=?1 AND group_id=?2 AND member_session_id=?3 AND membership_id=?4", params![home_srv, gid, member_sid, mid], |r| r.get::<_, String>(0)).optional().unwrap_or(None) {
                Some(existing) => existing,
                None => {
                    let sess = self.store.create_session(Some(new_id("gexec", 16)), format!("_group_chat_internal:{gid}"), Backend::Claude, Some("_group_chat_internal".into()), None, None, None).map_err(db_err)?;
                    let _ = conn.execute("INSERT INTO group_exec_contexts (home_server_identity,group_id,member_session_id,membership_id,exec_session_id,created_at) VALUES (?1,?2,?3,?4,?5,?6)", params![home_srv, gid, member_sid, mid, sess.id, now]);
                    sess.id
                }
            };
            let run_id = new_id("run", 16);
            let _ = conn.execute("INSERT INTO group_target_dispatches (dispatch_id,payload_hash,home_server_identity,group_id,member_session_id,membership_id,exec_session_id,run_id,status,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'running',?9,?9)", params![did, phash, home_srv, gid, member_sid, mid, exec_sid, run_id, now]);
            Ok(json!({ "dispatch_id": did, "exec_session_id": exec_sid, "run_id": run_id, "status": "running", "_group_chat_internal": true }))
        })
    }

    pub fn get_target_dispatch(&self, dispatch_id: &str) -> Option<Value> {
        self.db.read(|conn| {
            conn.query_row("SELECT dispatch_id,exec_session_id,run_id,status,reply_text,error_message FROM group_target_dispatches WHERE dispatch_id=?1", [dispatch_id], |r| Ok(json!({ "dispatch_id": r.get::<_, String>(0)?, "exec_session_id": r.get::<_, String>(1)?, "run_id": r.get::<_, Option<String>>(2)?, "status": r.get::<_, String>(3)?, "reply_text": r.get::<_, Option<String>>(4)?, "error_message": r.get::<_, Option<String>>(5)? }))).optional().unwrap_or(None)
        })
    }

    pub fn cancel_target_dispatch(&self, dispatch_id: &str) -> Value {
        let changed = self.db.write(|conn| {
            conn.execute("UPDATE group_target_dispatches SET status='cancelled', updated_at=?1, finished_at=?1 WHERE dispatch_id=?2 AND status NOT IN ('completed','no_reply','stopped','failed','cancelled')", params![Utc::now().to_rfc3339(), dispatch_id]).unwrap_or(0)
        });
        json!({ "ok": true, "dispatch_id": dispatch_id, "cancelled": changed > 0 })
    }

    pub fn retire_target_context(&self, home_srv: &str, gid: &str, member_sid: &str, mid: &str) {
        self.db.write(|conn| {
            let _ = conn.execute("UPDATE group_exec_contexts SET retired_at=?1 WHERE home_server_identity=?2 AND group_id=?3 AND member_session_id=?4 AND membership_id=?5", params![Utc::now().to_rfc3339(), home_srv, gid, member_sid, mid]);
        });
    }
}

pub fn router(store: Arc<ServerStore>) -> Router {
    let mgr = GroupChatManager::from_store(store).expect("open group_chats.db");
    router_with_manager(mgr)
}

pub fn router_with_manager(mgr: Arc<GroupChatManager>) -> Router {
    Router::new()
        .route("/api/group-chats", get(list_groups_h).post(create_group_h))
        .route("/api/group-chats/:id", get(get_group_h).patch(patch_group_h).delete(delete_group_h))
        .route("/api/group-chats/:id/members", post(add_members_h))
        .route("/api/group-chats/:id/members/remove", post(remove_member_post_h))
        .route("/api/group-chats/:id/members/:member_id", delete(remove_member_delete_h))
        .route("/api/group-chats/:id/messages", post(send_message_h))
        .route("/api/group-chats/:id/stop", post(stop_group_h))
        .route("/api/group-chats/:id/read", post(read_group_h))
        .route("/api/group-chats/:id/events", get(group_events_ws_h))
        .route("/api/admin/group-chats/members/:session_id", get(admin_describe_member_h))
        .route("/api/admin/group-chats/dispatches", post(admin_accept_dispatch_h))
        .route("/api/admin/group-chats/dispatches/:dispatch_id", get(admin_get_dispatch_h))
        .route("/api/admin/group-chats/dispatches/:dispatch_id/cancel", post(admin_cancel_dispatch_h))
        .route("/api/admin/group-chats/contexts/retire", post(admin_retire_context_h))
        .with_state(mgr)
}

#[derive(Deserialize, Default)]
struct CreateGroupBody { title: Option<String>, folder: Option<String>, entry_server_identity: Option<String>, #[serde(default)] members: Vec<MemberSpec>, max_relay_rounds: Option<i64> }
#[derive(Deserialize, Default)]
struct UpdateGroupBody { title: Option<String>, folder: Option<String>, max_relay_rounds: Option<i64> }
#[derive(Deserialize, Default)]
struct GroupPageQuery { after: Option<i64>, before: Option<i64>, limit: Option<i64>, token: Option<String> }
#[derive(Deserialize)]
struct AddMembersBody { members: Vec<MemberSpec> }
#[derive(Deserialize)]
struct RemoveMemberBody { #[serde(default)] server_identity: Option<String>, session_id: String }
#[derive(Deserialize)]
struct SendMessageBody { text: String, #[serde(default)] add_members: Vec<MemberSpec>, client_request_id: Option<String> }
#[derive(Deserialize, Default)]
struct ReadGroupBody { seq: Option<i64> }
#[derive(Deserialize)]
struct RetireContextBody { home_server_identity: String, group_id: String, member_session_id: String, membership_id: String }

async fn list_groups_h(State(m): State<Arc<GroupChatManager>>, h: HeaderMap) -> Response { if let Err(r) = check_auth(&m.store, &h) { return r; } res_json(m.list_groups().map(|g| json!({ "groups": g, "server_identity": m.store.server_identity(), "revision": m.revision() }))) }
async fn create_group_h(State(m): State<Arc<GroupChatManager>>, h: HeaderMap, Json(b): Json<CreateGroupBody>) -> Response { if let Err(r) = check_auth(&m.store, &h) { return r; } res_json(m.create_group(b.title, b.folder, b.entry_server_identity, b.members, b.max_relay_rounds).map(|g| json!({ "group": g }))) }
async fn get_group_h(State(m): State<Arc<GroupChatManager>>, Path(id): Path<String>, Query(q): Query<GroupPageQuery>, h: HeaderMap) -> Response { if let Err(r) = check_auth(&m.store, &h) { return r; } res_json(m.get_group(&id, q.after, q.before, q.limit.unwrap_or(100))) }
async fn patch_group_h(State(m): State<Arc<GroupChatManager>>, Path(id): Path<String>, h: HeaderMap, Json(b): Json<UpdateGroupBody>) -> Response { if let Err(r) = check_auth(&m.store, &h) { return r; } res_json(m.update_group(&id, b.title, b.folder, b.max_relay_rounds).map(|g| json!({ "group": g }))) }
async fn delete_group_h(State(m): State<Arc<GroupChatManager>>, Path(id): Path<String>, h: HeaderMap) -> Response { if let Err(r) = check_auth(&m.store, &h) { return r; } res_json(m.delete_group(&id).map(|()| json!({ "ok": true, "group_id": id }))) }
async fn add_members_h(State(m): State<Arc<GroupChatManager>>, Path(id): Path<String>, h: HeaderMap, Json(b): Json<AddMembersBody>) -> Response { if let Err(r) = check_auth(&m.store, &h) { return r; } res_json(m.add_members(&id, b.members)) }
async fn remove_member_post_h(State(m): State<Arc<GroupChatManager>>, Path(id): Path<String>, h: HeaderMap, Json(b): Json<RemoveMemberBody>) -> Response { if let Err(r) = check_auth(&m.store, &h) { return r; } res_json(m.remove_member(&id, b.server_identity.as_deref(), &b.session_id)) }
async fn remove_member_delete_h(State(m): State<Arc<GroupChatManager>>, Path((id, mid)): Path<(String, String)>, h: HeaderMap) -> Response { if let Err(r) = check_auth(&m.store, &h) { return r; } res_json(m.remove_member(&id, None, &mid)) }
async fn send_message_h(State(m): State<Arc<GroupChatManager>>, Path(id): Path<String>, h: HeaderMap, Json(b): Json<SendMessageBody>) -> Response { if let Err(r) = check_auth(&m.store, &h) { return r; } res_json(m.send_user_message(&id, &b.text, b.add_members, b.client_request_id)) }
async fn stop_group_h(State(m): State<Arc<GroupChatManager>>, Path(id): Path<String>, h: HeaderMap) -> Response { if let Err(r) = check_auth(&m.store, &h) { return r; } res_json(m.stop_group(&id)) }
async fn read_group_h(State(m): State<Arc<GroupChatManager>>, Path(id): Path<String>, h: HeaderMap, Json(b): Json<ReadGroupBody>) -> Response { if let Err(r) = check_auth(&m.store, &h) { return r; } res_json(m.mark_read(&id, b.seq).map(|g| json!({ "group": g }))) }

async fn group_events_ws_h(State(m): State<Arc<GroupChatManager>>, Path(id): Path<String>, Query(q): Query<GroupPageQuery>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    let selected = select_ws_subprotocol(&headers, Some("agentsdock-events-v1"), None);
    let authorized = !m.store.has_auth_token()
        || check_auth(&m.store, &headers).is_ok()
        || extract_ws_subprotocol_token(&headers).is_some_and(|(_, t)| m.store.authorize_token(Some(&t)))
        || q.token.as_deref().is_some_and(|t| m.store.authorize_token(Some(t)));
    if !authorized {
        return reject_ws_after_upgrade_owned(ws, WS_CLOSE_UNAUTHORIZED, "unauthorized".into(), selected);
    }
    let snapshot = match m.get_group(&id, q.after, None, MAX_EVENTS_PAGE_LIMIT) {
        Ok(s) => s,
        Err(_) => return reject_ws_after_upgrade_owned(ws, WS_CLOSE_NOT_FOUND, "group chat not found".into(), selected),
    };
    let ws = match selected { Some(p) => ws.protocols([p]), None => ws };
    ws.on_upgrade(move |socket| serve_group_ws(socket, m, id, snapshot, q.after.is_some()))
}

async fn serve_group_ws(mut socket: WebSocket, m: Arc<GroupChatManager>, group_id: String, snapshot: Value, replay: bool) {
    let mut rx = m.subscribe(&group_id);
    if replay {
        if let Some(evts) = snapshot["events"].as_array() {
            for ev in evts {
                let pkt = json!({ "type": "group_event", "server_identity": m.store.server_identity(), "group_id": group_id, "event": ev, "group": snapshot["group"] });
                if socket.send(Message::Text(pkt.to_string())).await.is_err() { return; }
            }
        }
    }
    let state_pkt = json!({ "type": "group_state", "server_identity": m.store.server_identity(), "group_id": group_id, "group": snapshot["group"] });
    if socket.send(Message::Text(state_pkt.to_string())).await.is_err() { return; }
    loop {
        tokio::select! {
            msg = rx.recv() => match msg {
                Ok(pkt) => if socket.send(Message::Text(pkt.to_string())).await.is_err() { break; },
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            },
            inbound = socket.recv() => match inbound {
                Some(Ok(Message::Close(_))) | None => { close_ws_with_handshake(socket, WS_CLOSE_NORMAL, "bye").await; return; }
                Some(Ok(Message::Ping(p))) => if socket.send(Message::Pong(p)).await.is_err() { break; },
                Some(Ok(_)) => {}
                Some(Err(_)) => break,
            }
        }
    }
}

async fn admin_describe_member_h(State(m): State<Arc<GroupChatManager>>, Path(session_id): Path<String>, req: Request) -> Response {
    if let Err(e) = require_native_admin_control(&m.store, req.method(), req.headers(), req.uri().query()) { return e.into_response(); }
    match m.store.get_session(&session_id) {
        Ok(Some(s)) => (StatusCode::OK, Json(json!({ "server_identity": m.store.server_identity(), "session_id": s.id, "title": s.title, "backend": format!("{:?}", s.backend).to_ascii_lowercase() }))).into_response(),
        Ok(None) => ApiError::detail(StatusCode::NOT_FOUND, "member session not found").into_response(),
        Err(e) => ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn admin_accept_dispatch_h(State(m): State<Arc<GroupChatManager>>, req: Request) -> Response {
    if let Err(e) = require_native_admin_control(&m.store, req.method(), req.headers(), req.uri().query()) { return e.into_response(); }
    let Ok(bytes) = axum::body::to_bytes(req.into_body(), 2 * 1024 * 1024).await else { return ApiError::detail(StatusCode::BAD_REQUEST, "invalid body").into_response(); };
    let Ok(payload) = serde_json::from_slice::<Value>(&bytes) else { return ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid json").into_response(); };
    match m.accept_target_dispatch(payload) { Ok(r) => (StatusCode::OK, Json(json!({ "receipt": r }))).into_response(), Err(e) => e.into_response() }
}

async fn admin_get_dispatch_h(State(m): State<Arc<GroupChatManager>>, Path(dispatch_id): Path<String>, req: Request) -> Response {
    if let Err(e) = require_native_admin_control(&m.store, req.method(), req.headers(), req.uri().query()) { return e.into_response(); }
    match m.get_target_dispatch(&dispatch_id) {
        Some(r) => (StatusCode::OK, Json(json!({ "receipt": r }))).into_response(),
        None => ApiError::detail(StatusCode::NOT_FOUND, "dispatch not found").into_response(),
    }
}

async fn admin_cancel_dispatch_h(State(m): State<Arc<GroupChatManager>>, Path(dispatch_id): Path<String>, req: Request) -> Response {
    if let Err(e) = require_native_admin_control(&m.store, req.method(), req.headers(), req.uri().query()) { return e.into_response(); }
    (StatusCode::OK, Json(m.cancel_target_dispatch(&dispatch_id))).into_response()
}

async fn admin_retire_context_h(State(m): State<Arc<GroupChatManager>>, req: Request) -> Response {
    if let Err(e) = require_native_admin_control(&m.store, req.method(), req.headers(), req.uri().query()) { return e.into_response(); }
    let Ok(bytes) = axum::body::to_bytes(req.into_body(), 256 * 1024).await else { return ApiError::detail(StatusCode::BAD_REQUEST, "invalid body").into_response(); };
    let Ok(body) = serde_json::from_slice::<RetireContextBody>(&bytes) else { return ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid json").into_response(); };
    m.retire_target_context(&body.home_server_identity, &body.group_id, &body.member_session_id, &body.membership_id);
    (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn test_mgr(tmp: &TempDir) -> (Arc<ServerStore>, Arc<GroupChatManager>) {
        let store = Arc::new(ServerStore::open(tmp.path().join("s.sqlite3").to_str().unwrap(), "g".into(), "adm-tok".into()).unwrap());
        let mgr = GroupChatManager::open(store.clone(), tmp.path().to_path_buf()).unwrap();
        (store, mgr)
    }

    #[test]
    fn no_reply_sentinel_and_sqlite_tables_and_lost_ack_recovery() {
        assert!(is_structured_no_reply(r#"{"agentsdock_group_action":"no_reply"}"#));
        assert!(is_structured_no_reply("```json\n{\"agentsdock_group_action\":\"no_reply\"}\n```"));
        assert!(!is_structured_no_reply("NO_REPLY"));
        assert!(!is_structured_no_reply("PASS"));

        let tmp = TempDir::new().unwrap();
        let (store, mgr) = test_mgr(&tmp);
        let s1 = store.create_session(Some("sess_a".into()), "A".into(), Backend::Claude, None, None, None, None).unwrap();
        let g = mgr.create_group(Some("Team".into()), None, None, vec![MemberSpec { server_identity: None, session_id: s1.id.clone(), title: None, backend: None }], Some(2)).unwrap();
        let gid = g["id"].as_str().unwrap();
        let _ = mgr.send_user_message(gid, "hello team", vec![], Some("req1".into())).unwrap();
        mgr.db.write(|conn| {
            let tables: i64 = conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name LIKE 'group_%'", [], |r| r.get(0)).unwrap();
            assert_eq!(tables, 8);
            conn.execute("UPDATE group_dispatches SET state='sending', send_attempted=1, target_acked=0", []).unwrap();
        });
        assert_eq!(mgr.recover_on_startup(), 1);
    }

    #[tokio::test]
    async fn client_admin_routes_pump_and_ws_4401_4404_events() {
        let tmp = TempDir::new().unwrap();
        let (store, mgr) = test_mgr(&tmp);
        let s1 = store.create_session(Some("sess_1".into()), "Agent1".into(), Backend::Claude, None, None, None, None).unwrap();
        let s2 = store.create_session(Some("sess_2".into()), "Agent2".into(), Backend::Codex, None, None, None, None).unwrap();

        let app = router_with_manager(mgr.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        // Create, list, patch, members, message, pump, read, stop
        let created: Value = client.post(format!("{base}/api/group-chats")).header("x-agentsdock-token", "adm-tok")
            .json(&json!({"title": "Eng", "members": [{"session_id": s1.id}]})).send().await.unwrap().json().await.unwrap();
        let gid = created["group"]["id"].as_str().unwrap().to_string();

        let listed: Value = client.get(format!("{base}/api/group-chats")).header("x-agentsdock-token", "adm-tok")
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(listed["groups"].as_array().unwrap().len(), 1);
        assert_eq!(listed["server_identity"], store.server_identity());

        let _ = client.post(format!("{base}/api/group-chats/{gid}/members")).header("x-agentsdock-token", "adm-tok")
            .json(&json!({"members": [{"session_id": s2.id}]})).send().await.unwrap();
        let _ = client.post(format!("{base}/api/group-chats/{gid}/messages")).header("x-agentsdock-token", "adm-tok")
            .json(&json!({"text": "kickoff", "client_request_id": "c1"})).send().await.unwrap();

        // Pump processes both dispatches: s1 replies, s2 sends no_reply sentinel
        let n = mgr.run_dispatch_pump_once(|sid, _, _| {
            if sid == "sess_1" { Ok("On it!".into()) } else { Ok(r#"{"agentsdock_group_action":"no_reply"}"#.into()) }
        }).await;
        assert_eq!(n, 2);

        // Admin target routes under native admin auth
        let adm_m = client.get(format!("{base}/api/admin/group-chats/members/{}", s1.id)).header("x-agentsdock-token", "adm-tok").send().await.unwrap();
        assert_eq!(adm_m.status(), StatusCode::OK);
        let adm_d: Value = client.post(format!("{base}/api/admin/group-chats/dispatches")).header("x-agentsdock-token", "adm-tok")
            .json(&json!({"dispatch_id": "gdsp_001", "home_server_identity": "srv_h", "group_id": gid, "member_session_id": s1.id, "membership_id": "m1"}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(adm_d["receipt"]["_group_chat_internal"], true);
        assert_eq!(client.get(format!("{base}/api/admin/group-chats/dispatches/gdsp_001")).header("x-agentsdock-token", "adm-tok").send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.post(format!("{base}/api/admin/group-chats/dispatches/gdsp_001/cancel")).header("x-agentsdock-token", "adm-tok").send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.post(format!("{base}/api/admin/group-chats/contexts/retire")).header("x-agentsdock-token", "adm-tok")
            .json(&json!({"home_server_identity": "srv_h", "group_id": gid, "member_session_id": s1.id, "membership_id": "m1"})).send().await.unwrap().status(), StatusCode::OK);

        // WS 4401 and 4404 accept-then-close
        for (path, hdr, expect_code) in [
            (format!("/api/group-chats/{gid}/events"), "", 4401u16),
            ("/api/group-chats/grp_missing/events".to_string(), "X-AgentsDock-Token: adm-tok\r\n", 4404u16),
        ] {
            let mut st = TcpStream::connect(addr).await.unwrap();
            let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{hdr}\r\n");
            st.write_all(req.as_bytes()).await.unwrap();
            let mut hbuf = Vec::new();
            let mut b = [0u8; 1];
            while !hbuf.ends_with(b"\r\n\r\n") { st.read_exact(&mut b).await.unwrap(); hbuf.push(b[0]); }
            assert!(String::from_utf8(hbuf).unwrap().starts_with("HTTP/1.1 101"));
            let mut fh = [0u8; 2];
            st.read_exact(&mut fh).await.unwrap();
            assert_eq!(fh[0] & 0x0f, 0x8);
            let mut fp = vec![0u8; (fh[1] & 0x7f) as usize];
            st.read_exact(&mut fp).await.unwrap();
            assert_eq!(u16::from_be_bytes([fp[0], fp[1]]), expect_code);
        }

        srv.abort();
    }
}
