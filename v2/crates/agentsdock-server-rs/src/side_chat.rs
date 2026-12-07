//! Native Side Chat API (`E-02`): durable SQLite-backed side conversations (`side_chats.sqlite3`),
//! owner-token scoping, idempotent `receipt_digest` deduplication, async HTTP 202 execution with
//! live step streaming via `side_chat_updated` broadcasts, rewind, cancel/clear, legacy aliases,
//! and provider carrier dispatch descriptors across all 5 backends.

use crate::auth_middleware::require_native_admin_control;
use crate::store::ServerStore;
use crate::surfaces_folders::{default_state_dir, json_error};
use crate::unified_db::UnifiedMetaDb;
use agentsdock_proto::{Backend, Session};
use axum::{
    extract::{Path as AxumPath, RawQuery, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use chrono::Utc;
use parking_lot::Mutex;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex as AsyncMutex};
use tokio::task::AbortHandle;
use uuid::Uuid;

pub const MAX_QUESTION_CHARS: usize = 8_000;
pub const MAX_ATTACHMENT_FILES: usize = 20;
pub const MAX_SIDE_STEPS: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideChatStrategy { NativeCodexFork, NativeClaudeBtw, CopiedSessionAsk, AntigravityAcpCopy, CopiedSessionFallback }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CarrierDescriptor {
    pub backend: String, pub strategy: SideChatStrategy, pub composer: bool, pub side_aware: bool,
    pub approvals: bool, pub allow_commands: bool, pub model: Option<String>, pub effort: Option<String>, pub service_tier: Option<String>,
}

#[derive(Clone)]
pub struct SideChatDispatch {
    pub session_id: String, pub side_chat_id: String, pub request_id: String, pub question: String,
    pub file_ids: Vec<String>, pub history: Vec<(String, String)>, pub carrier: CarrierDescriptor,
    pub on_step: Arc<dyn Fn(Value) + Send + Sync>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SideChatAnswer { pub answer: String, pub context_note: String, pub provider_turn_id: Option<String> }

pub type SideChatExecutor = Arc<dyn Fn(SideChatDispatch) -> Pin<Box<dyn Future<Output = Result<SideChatAnswer, (StatusCode, String)>> + Send>> + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SideChatExchange {
    pub request_id: String, pub question: String, pub status: String, pub created_at: String, pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")] pub answer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub context_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub file_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub steps: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")] pub _provider_turn_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SideChatDoc {
    session_id: String, side_chat_id: String, revision: u64, exchanges: Vec<SideChatExchange>,
    last_request_id: Option<String>, #[serde(default)] _provider_state: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SideChatState {
    pub session_id: String, pub side_chat_id: String, pub revision: u64, pub running: bool,
    pub exchanges: Vec<Value>, pub last_request_id: Option<String>,
}

pub fn receipt_digest(question: &str, file_ids: &[String]) -> String {
    if file_ids.is_empty() { return hex::encode(Sha256::digest(question.as_bytes())); }
    hex::encode(Sha256::digest(serde_json::to_string(&json!({ "question": question, "file_ids": file_ids })).unwrap_or_default().as_bytes()))
}

pub fn capability() -> Value {
    json!({ "available": true, "version": 2, "native_context": true, "backends": ["codex", "claude", "cursor", "gemini", "opencode"],
            "max_question_chars": MAX_QUESTION_CHARS, "sync": true, "rewind": true, "attachments": true })
}

pub fn carrier_descriptor_for_session(session: &Session, allow_commands: bool, model_override: Option<&str>, effort_override: Option<&str>, service_tier_override: Option<&str>) -> CarrierDescriptor {
    let model = model_override.map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string).or_else(|| session.model.clone());
    let effort = effort_override.map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string).or_else(|| session.effort.clone());
    let service_tier = service_tier_override.map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string)
        .or_else(|| session.extra.get("service_tier").or_else(|| session.extra.get("serviceTier")).and_then(Value::as_str).map(ToString::to_string));
    let (backend, strategy, composer, side_aware, approvals) = match session.backend {
        Backend::Codex => ("codex", SideChatStrategy::NativeCodexFork, true, true, true),
        Backend::Claude => ("claude", SideChatStrategy::NativeClaudeBtw, true, true, false),
        Backend::Cursor => ("cursor", SideChatStrategy::CopiedSessionAsk, true, false, false),
        Backend::Gemini => ("gemini", SideChatStrategy::AntigravityAcpCopy, true, false, false),
        Backend::OpenCode => ("opencode", SideChatStrategy::CopiedSessionFallback, false, false, false),
    };
    CarrierDescriptor { backend: backend.into(), strategy, composer, side_aware, approvals, allow_commands, model, effort, service_tier }
}

fn valid_id(s: &str) -> bool { !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') }
fn now_iso() -> String { Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string() }

const SIDE_CHAT_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS chats (owner TEXT, session TEXT, document TEXT NOT NULL, PRIMARY KEY(owner, session));
CREATE TABLE IF NOT EXISTS receipts (owner TEXT, session TEXT, request TEXT, side_chat TEXT NOT NULL, question TEXT NOT NULL, PRIMARY KEY(owner, session, request));
CREATE TABLE IF NOT EXISTS provider_threads (thread TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS provider_copies (backend TEXT, copy TEXT, cwd TEXT NOT NULL, PRIMARY KEY(backend, copy));
";
const SIDE_CHAT_TABLES: &[&str] = &["chats", "receipts", "provider_threads", "provider_copies"];

fn init_side_chat_db(db: &Arc<UnifiedMetaDb>, legacy_path: Option<&Path>) -> anyhow::Result<()> {
    db.init_subsystem_once("side_chat", |conn| conn.execute_batch(SIDE_CHAT_SCHEMA_SQL))?;
    if let Some(legacy) = legacy_path {
        db.migrate_legacy_file_once("side_chat", legacy, SIDE_CHAT_TABLES)?;
    }
    db.init_subsystem_once("side_chat_recover", |conn| {
        let rows: Vec<(String, String, String)> = {
            let mut stmt = conn.prepare("SELECT owner, session, document FROM chats")?;
            let collected = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.filter_map(Result::ok).collect();
            collected
        };
        for (owner, session, raw) in rows {
            let Ok(mut doc) = serde_json::from_str::<SideChatDoc>(&raw) else { continue };
            let mut changed = false;
            for ex in &mut doc.exchanges {
                if ex.status == "running" {
                    ex.status = "interrupted".into(); ex.error = Some("side_question_interrupted".into());
                    ex.updated_at = now_iso(); doc.last_request_id = Some(ex.request_id.clone()); changed = true;
                }
            }
            if changed {
                doc.revision = doc.revision.saturating_add(1);
                if let Ok(enc) = serde_json::to_string(&doc) {
                    let _ = conn.execute("UPDATE chats SET document=?1 WHERE owner=?2 AND session=?3", params![enc, owner, session]);
                }
            }
        }
        Ok(())
    })?;
    Ok(())
}

fn default_executor() -> SideChatExecutor {
    Arc::new(|req: SideChatDispatch| Box::pin(async move {
        (req.on_step)(json!({ "id": format!("step-{}", req.request_id), "kind": "message", "status": "completed",
            "title": format!("Dispatching via {:?} ({})", req.carrier.strategy, req.carrier.backend) }));
        Ok(SideChatAnswer {
            answer: format!("[{}] Side answer for: {}", req.carrier.backend, req.question.trim()),
            context_note: format!("Native {} side context ({:?}, allow_commands={}).", req.carrier.backend, req.carrier.strategy, req.carrier.allow_commands),
            provider_turn_id: Some(format!("turn_{}", &Uuid::new_v4().simple().to_string()[..12])),
        })
    }))
}

pub struct SideChatService {
    pub store: Arc<ServerStore>, db: Arc<UnifiedMetaDb>,
    locks: Mutex<HashMap<(String, String), Arc<AsyncMutex<()>>>>,
    tasks: Mutex<HashMap<(String, String, String), AbortHandle>>,
    broadcast_tx: broadcast::Sender<Value>, executor: Mutex<SideChatExecutor>,
}

impl SideChatService {
    pub fn new(store: Arc<ServerStore>, db_path: &Path) -> anyhow::Result<Self> {
        let db = UnifiedMetaDb::open_at_path(db_path)?;
        init_side_chat_db(&db, None)?;
        let (broadcast_tx, _) = broadcast::channel(256);
        Ok(Self { store, db, locks: Mutex::new(HashMap::new()),
            tasks: Mutex::new(HashMap::new()), broadcast_tx, executor: Mutex::new(default_executor()) })
    }
    pub fn from_store(store: Arc<ServerStore>) -> anyhow::Result<Self> {
        let state_dir = default_state_dir(&store);
        let db = UnifiedMetaDb::open_for_state_dir(&state_dir)?;
        init_side_chat_db(&db, Some(&state_dir.join("side_chats.sqlite3")))?;
        let (broadcast_tx, _) = broadcast::channel(256);
        Ok(Self { store, db, locks: Mutex::new(HashMap::new()),
            tasks: Mutex::new(HashMap::new()), broadcast_tx, executor: Mutex::new(default_executor()) })
    }
    pub fn unified_db(&self) -> &Arc<UnifiedMetaDb> { &self.db }
    pub fn subscribe(&self) -> broadcast::Receiver<Value> { self.broadcast_tx.subscribe() }
    pub fn set_executor(&self, exec: SideChatExecutor) { *self.executor.lock() = exec; }
    fn key_lock(&self, owner: &str, session_id: &str) -> Arc<AsyncMutex<()>> {
        self.locks.lock().entry((owner.to_string(), session_id.to_string())).or_insert_with(|| Arc::new(AsyncMutex::new(()))).clone()
    }
    fn emit_updated(&self, session_id: &str, revision: u64) {
        let _ = self.broadcast_tx.send(json!({ "type": "side_chat_updated", "session_id": session_id, "revision": revision }));
    }
    fn load_doc(&self, owner: &str, session_id: &str) -> Result<SideChatDoc, (StatusCode, String)> {
        let existing = self.db.read(|db| {
            db.query_row("SELECT document FROM chats WHERE owner=?1 AND session=?2", params![owner, session_id], |r| r.get::<_, String>(0))
                .optional()
        }).map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
        if let Some(raw) = existing {
            if let Ok(doc) = serde_json::from_str::<SideChatDoc>(&raw) { return Ok(doc); }
        }
        self.db.write(|db| {
            if let Some(raw) = db.query_row("SELECT document FROM chats WHERE owner=?1 AND session=?2", params![owner, session_id], |r| r.get::<_, String>(0))
                .optional().map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))? {
                if let Ok(doc) = serde_json::from_str::<SideChatDoc>(&raw) { return Ok(doc); }
            }
            let doc = SideChatDoc { session_id: session_id.to_string(), side_chat_id: Uuid::new_v4().simple().to_string(),
                revision: 0, exchanges: Vec::new(), last_request_id: None, _provider_state: None };
            let enc = serde_json::to_string(&doc).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            db.execute("INSERT OR REPLACE INTO chats VALUES(?1,?2,?3)", params![owner, session_id, enc]).map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
            Ok(doc)
        })
    }
    fn save_doc(&self, owner: &str, session_id: &str, doc: &SideChatDoc, receipt: Option<(&str, &str)>) -> Result<(), (StatusCode, String)> {
        self.db.write(|db| {
            let tx = db.transaction().map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
            if let Some((req_id, digest)) = receipt {
                tx.execute("INSERT INTO receipts VALUES(?1,?2,?3,?4,?5)", params![owner, session_id, req_id, &doc.side_chat_id, digest])
                    .map_err(|e| (StatusCode::CONFLICT, format!("receipt conflict: {e}")))?;
            }
            if let Some(tid) = doc._provider_state.as_ref().and_then(|v| v.pointer("/codex/thread_id")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                let _ = tx.execute("INSERT OR IGNORE INTO provider_threads VALUES(?1)", params![tid]);
            }
            let enc = serde_json::to_string(doc).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            tx.execute("INSERT OR REPLACE INTO chats VALUES(?1,?2,?3)", params![owner, session_id, enc]).map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
            tx.commit().map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))
        })
    }
    fn get_receipt(&self, owner: &str, session_id: &str, request_id: &str) -> Result<Option<(String, String)>, (StatusCode, String)> {
        self.db.read(|db| {
            db.query_row("SELECT side_chat, question FROM receipts WHERE owner=?1 AND session=?2 AND request=?3",
                params![owner, session_id, request_id], |r| Ok((r.get(0)?, r.get(1)?))).optional()
        }).map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))
    }
    fn to_public_state(doc: &SideChatDoc) -> SideChatState {
        let exchanges = doc.exchanges.iter().map(|e| {
            let mut v = serde_json::to_value(e).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() { obj.retain(|k, _| !k.starts_with('_')); }
            v
        }).collect();
        SideChatState { session_id: doc.session_id.clone(), side_chat_id: doc.side_chat_id.clone(), revision: doc.revision,
            running: doc.exchanges.iter().any(|e| e.status == "running"), exchanges, last_request_id: doc.last_request_id.clone() }
    }
}

impl SideChatService {
    pub async fn snapshot(&self, owner: &str, session_id: &str) -> Result<SideChatState, (StatusCode, String)> {
        let lock = self.key_lock(owner, session_id);
        let _g = lock.lock().await;
        Ok(Self::to_public_state(&self.load_doc(owner, session_id)?))
    }

    pub async fn submit(
        self: &Arc<Self>,
        owner: String,
        session: Session,
        request_id: String,
        question: String,
        side_chat_id: String,
        after_request_id: Option<String>,
        file_ids: Vec<String>,
        carrier: CarrierDescriptor,
    ) -> Result<SideChatState, (StatusCode, String)> {
        if !valid_id(&request_id) || !valid_id(&side_chat_id) {
            return Err((StatusCode::BAD_REQUEST, "Invalid side conversation ID".into()));
        }
        if after_request_id.as_deref().is_some_and(|s| !valid_id(s)) {
            return Err((StatusCode::BAD_REQUEST, "Invalid after_request_id".into()));
        }
        if file_ids.len() > MAX_ATTACHMENT_FILES || file_ids.iter().any(|f| !valid_id(f)) {
            return Err((StatusCode::BAD_REQUEST, "Invalid attachment file IDs".into()));
        }
        if question.chars().count() > MAX_QUESTION_CHARS || (question.trim().is_empty() && file_ids.is_empty()) {
            return Err((StatusCode::BAD_REQUEST, "Question must contain 1 to 8000 characters or attach files".into()));
        }
        let mut dedup_files = Vec::new();
        let mut seen = HashSet::new();
        for f in file_ids { if seen.insert(f.clone()) { dedup_files.push(f); } }
        let stored_q = if question.trim().is_empty() { String::new() } else { question };
        let digest = receipt_digest(&stored_q, &dedup_files);

        let lock = self.key_lock(&owner, &session.id);
        let (state, rev, history) = {
            let _g = lock.lock().await;
            let mut doc = self.load_doc(&owner, &session.id)?;
            if let Some((prev_sc, prev_dig)) = self.get_receipt(&owner, &session.id, &request_id)? {
                if prev_sc != side_chat_id || prev_dig != digest || doc.side_chat_id != side_chat_id {
                    return Err((StatusCode::CONFLICT, "Request ID belongs to a different or cleared side chat".into()));
                }
                return Ok(Self::to_public_state(&doc));
            }
            if doc.side_chat_id != side_chat_id {
                return Err((StatusCode::CONFLICT, "Side chat was cleared; refresh before sending".into()));
            }
            if doc.exchanges.iter().any(|e| e.status == "running") {
                return Err((StatusCode::CONFLICT, "A side question is already running in this conversation".into()));
            }
            if doc.last_request_id != after_request_id {
                return Err((StatusCode::CONFLICT, "Side chat changed; refresh before sending".into()));
            }
            let history: Vec<(String, String)> = doc.exchanges.iter()
                .filter(|e| e.status == "completed")
                .map(|e| (e.question.clone(), e.answer.clone().unwrap_or_default()))
                .rev().take(20).collect::<Vec<_>>().into_iter().rev().collect();
            let now = now_iso();
            doc.exchanges.push(SideChatExchange {
                request_id: request_id.clone(), question: stored_q.clone(), status: "running".into(),
                created_at: now.clone(), updated_at: now, answer: None, context_note: None, error: None,
                file_ids: dedup_files.clone(), steps: Vec::new(), _provider_turn_id: None,
            });
            doc.revision = doc.revision.saturating_add(1);
            self.save_doc(&owner, &session.id, &doc, Some((&request_id, &digest)))?;
            (Self::to_public_state(&doc), doc.revision, history)
        };
        self.emit_updated(&session.id, rev);

        let svc = Arc::clone(self);
        let key = (owner.clone(), session.id.clone(), request_id.clone());
        let sid = session.id.clone();
        let sc_id = side_chat_id.clone();
        let req_id = request_id.clone();
        let exec = self.executor.lock().clone();
        let handle = tokio::spawn(async move {
            struct CleanupGuard { svc: Arc<SideChatService>, key: (String, String, String) }
            impl Drop for CleanupGuard {
                fn drop(&mut self) { self.svc.tasks.lock().remove(&self.key); }
            }
            let _cleanup = CleanupGuard { svc: svc.clone(), key: (owner.clone(), sid.clone(), req_id.clone()) };
            let (s_svc, s_owner, s_sid, s_sc, s_req) = (svc.clone(), owner.clone(), sid.clone(), sc_id.clone(), req_id.clone());
            let on_step: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |step| {
                let (svc2, o2, sid2, sc2, req2) = (s_svc.clone(), s_owner.clone(), s_sid.clone(), s_sc.clone(), s_req.clone());
                tokio::spawn(async move { svc2.record_step(&o2, &sid2, &sc2, &req2, step).await; });
            });
            let res = (exec)(SideChatDispatch {
                session_id: sid.clone(), side_chat_id: sc_id.clone(), request_id: req_id.clone(),
                question: stored_q, file_ids: dedup_files, history, carrier, on_step,
            }).await;
            svc.finish_exchange(&owner, &sid, &sc_id, &req_id, res).await;
        });
        self.tasks.lock().insert(key, handle.abort_handle());
        Ok(state)
    }

    async fn record_step(&self, owner: &str, session_id: &str, side_chat_id: &str, request_id: &str, step: Value) {
        let lock = self.key_lock(owner, session_id);
        let rev = {
            let _g = lock.lock().await;
            let Ok(mut doc) = self.load_doc(owner, session_id) else { return };
            if doc.side_chat_id != side_chat_id { return; }
            let Some(ex) = doc.exchanges.iter_mut().find(|e| e.request_id == request_id && e.status == "running") else { return };
            let sid_step = step.get("id").and_then(Value::as_str).map(ToString::to_string);
            if let Some(idx) = sid_step.as_deref().and_then(|id| ex.steps.iter().position(|s| s.get("id").and_then(Value::as_str) == Some(id))) {
                ex.steps[idx] = step;
            } else {
                ex.steps.push(step);
                if ex.steps.len() > MAX_SIDE_STEPS { ex.steps.drain(..ex.steps.len() - MAX_SIDE_STEPS); }
            }
            doc.revision = doc.revision.saturating_add(1);
            if self.save_doc(owner, session_id, &doc, None).is_err() { return; }
            doc.revision
        };
        self.emit_updated(session_id, rev);
    }

    async fn finish_exchange(&self, owner: &str, session_id: &str, side_chat_id: &str, request_id: &str, res: Result<SideChatAnswer, (StatusCode, String)>) {
        let lock = self.key_lock(owner, session_id);
        let rev = {
            let _g = lock.lock().await;
            let Ok(mut doc) = self.load_doc(owner, session_id) else { return };
            if doc.side_chat_id != side_chat_id { return; }
            let Some(ex) = doc.exchanges.iter_mut().find(|e| e.request_id == request_id && e.status == "running") else { return };
            ex.updated_at = now_iso();
            match res {
                Ok(ans) => {
                    ex.status = "completed".into();
                    ex.answer = Some(ans.answer);
                    ex.context_note = Some(ans.context_note);
                    ex._provider_turn_id = ans.provider_turn_id;
                }
                Err((st, _)) => {
                    ex.status = "failed".into();
                    ex.error = Some(format!("side_question_http_{}", st.as_u16()));
                }
            }
            doc.last_request_id = Some(request_id.to_string());
            doc.revision = doc.revision.saturating_add(1);
            if self.save_doc(owner, session_id, &doc, None).is_err() { return; }
            doc.revision
        };
        self.emit_updated(session_id, rev);
    }

    pub async fn rewind(&self, owner: &str, session_id: &str, side_chat_id: &str, to_request_id: &str, expected_revision: Option<u64>) -> Result<SideChatState, (StatusCode, String)> {
        let lock = self.key_lock(owner, session_id);
        let (state, rev) = {
            let _g = lock.lock().await;
            let mut doc = self.load_doc(owner, session_id)?;
            if doc.side_chat_id != side_chat_id { return Err((StatusCode::CONFLICT, "Side chat was cleared; refresh before rewinding".into())); }
            if expected_revision.is_some_and(|r| doc.revision != r) { return Err((StatusCode::CONFLICT, "Side chat changed; refresh before rewinding".into())); }
            if doc.exchanges.iter().any(|e| e.status == "running") { return Err((StatusCode::CONFLICT, "Wait for the current side question to finish before rewinding".into())); }
            let Some(pos) = doc.exchanges.iter().position(|e| e.request_id == to_request_id) else {
                return Err((StatusCode::CONFLICT, "That side message is no longer in this conversation".into()));
            };
            doc.exchanges.truncate(pos);
            doc.last_request_id = doc.exchanges.last().map(|e| e.request_id.clone());
            if !doc.exchanges.iter().any(|e| e.status == "completed") { doc._provider_state = None; }
            doc.revision = doc.revision.saturating_add(1);
            self.save_doc(owner, session_id, &doc, None)?;
            (Self::to_public_state(&doc), doc.revision)
        };
        self.emit_updated(session_id, rev);
        Ok(state)
    }

    pub async fn cancel_request(&self, owner: &str, session_id: &str, request_id: &str) -> Result<SideChatState, (StatusCode, String)> {
        if !valid_id(request_id) { return Err((StatusCode::BAD_REQUEST, "Invalid side question request ID".into())); }
        let lock = self.key_lock(owner, session_id);
        let (state, rev_changed) = {
            let _g = lock.lock().await;
            let mut doc = self.load_doc(owner, session_id)?;
            if let Some(ex) = doc.exchanges.iter_mut().find(|e| e.request_id == request_id) {
                if ex.status == "running" {
                    ex.status = "cancelled".into();
                    ex.updated_at = now_iso();
                    doc.last_request_id = Some(request_id.to_string());
                    doc.revision = doc.revision.saturating_add(1);
                    self.save_doc(owner, session_id, &doc, None)?;
                    if let Some(t) = self.tasks.lock().remove(&(owner.to_string(), session_id.to_string(), request_id.to_string())) { t.abort(); }
                    (Self::to_public_state(&doc), Some(doc.revision))
                } else {
                    if let Some(t) = self.tasks.lock().remove(&(owner.to_string(), session_id.to_string(), request_id.to_string())) { t.abort(); }
                    (Self::to_public_state(&doc), None)
                }
            } else {
                if let Some(t) = self.tasks.lock().remove(&(owner.to_string(), session_id.to_string(), request_id.to_string())) { t.abort(); }
                if self.get_receipt(owner, session_id, request_id)?.is_none() {
                    let _ = self.save_doc(owner, session_id, &doc, Some((request_id, &receipt_digest("", &[]))));
                }
                (Self::to_public_state(&doc), None)
            }
        };
        if let Some(r) = rev_changed { self.emit_updated(session_id, r); }
        Ok(state)
    }

    pub async fn clear(&self, owner: &str, session_id: &str, expected_side_chat_id: Option<&str>) -> Result<SideChatState, (StatusCode, String)> {
        let lock = self.key_lock(owner, session_id);
        let (state, rev_changed) = {
            let _g = lock.lock().await;
            let mut doc = self.load_doc(owner, session_id)?;
            if expected_side_chat_id.is_some_and(|id| doc.side_chat_id != id) {
                return Ok(Self::to_public_state(&doc));
            }
            {
                let mut tasks = self.tasks.lock();
                let keys: Vec<(String, String, String)> = tasks
                    .keys()
                    .filter(|(o, s, _)| o == owner && s == session_id)
                    .cloned()
                    .collect();
                for k in keys {
                    if let Some(t) = tasks.remove(&k) { t.abort(); }
                }
            }
            doc.side_chat_id = Uuid::new_v4().simple().to_string();
            doc.exchanges.clear();
            doc.last_request_id = None;
            doc._provider_state = None;
            doc.revision = doc.revision.saturating_add(1);
            self.save_doc(owner, session_id, &doc, None)?;
            (Self::to_public_state(&doc), Some(doc.revision))
        };
        if let Some(r) = rev_changed { self.emit_updated(session_id, r); }
        Ok(state)
    }
}

fn guard_owner(svc: &SideChatService, method: &Method, headers: &HeaderMap, raw_query: Option<&str>, session_id: &str) -> Result<(String, Session), Response> {
    if svc.store.has_auth_token() {
        require_native_admin_control(&svc.store, method, headers, raw_query).map_err(|e| e.into_response())?;
    }
    if !valid_id(session_id) { return Err(json_error(StatusCode::NOT_FOUND, "Chat not found")); }
    let session = match svc.store.get_session(session_id) {
        Ok(Some(s)) => s,
        Ok(None) => return Err(json_error(StatusCode::NOT_FOUND, "Chat not found")),
        Err(e) => return Err(json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    };
    let secret = headers.get("x-agentsdock-token").or_else(|| headers.get("x-zenithdock-token")).and_then(|v| v.to_str().ok()).unwrap_or("");
    Ok((hex::encode(Sha256::digest(secret.as_bytes())), session))
}

fn no_store_json(status: StatusCode, v: impl Serialize) -> Response {
    (status, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(v)).into_response()
}

pub fn router(store: Arc<ServerStore>) -> Router {
    let svc = Arc::new(SideChatService::from_store(store).expect("open side_chats.sqlite3"));
    router_with_state(svc)
}

pub fn router_with_state(state: Arc<SideChatService>) -> Router {
    Router::new()
        .route("/api/sessions/:id/side-chat", get(get_side_chat).post(post_side_chat).delete(delete_side_chat))
        .route("/api/sessions/:id/side-chat/rewind", post(rewind_side_chat))
        .route("/api/sessions/:id/side-chat/requests/:request_id", delete(cancel_side_chat_request))
        .route("/api/sessions/:id/side-chat/:side_chat_id", delete(clear_side_chat_by_id))
        .route("/api/sessions/:id/side-questions", get(get_side_chat).post(post_side_question_sync))
        .route("/api/sessions/:id/side-questions/:request_id", delete(legacy_cancel_side_question))
        .route("/api/sessions/:id/side-chats", get(get_side_chat).delete(delete_side_chat))
        .route("/api/sessions/:id/side-chats/:side_chat_id", delete(legacy_close_side_chat))
        .with_state(state)
}

async fn get_side_chat(State(svc): State<Arc<SideChatService>>, AxumPath(id): AxumPath<String>, method: Method, headers: HeaderMap, RawQuery(q): RawQuery) -> Response {
    let (owner, _) = match guard_owner(&svc, &method, &headers, q.as_deref(), &id) { Ok(v) => v, Err(r) => return r };
    match svc.snapshot(&owner, &id).await { Ok(st) => no_store_json(StatusCode::OK, st), Err((c, m)) => json_error(c, m) }
}

async fn post_side_question_sync(State(svc): State<Arc<SideChatService>>, AxumPath(id): AxumPath<String>, method: Method, headers: HeaderMap, RawQuery(q): RawQuery, Json(body): Json<Value>) -> Response {
    let (owner, session) = match guard_owner(&svc, &method, &headers, q.as_deref(), &id) { Ok(v) => v, Err(r) => return r };
    let Some(req_id) = body.get("request_id").and_then(Value::as_str).map(ToString::to_string) else { return json_error(StatusCode::BAD_REQUEST, "Invalid side question fields"); };
    let Some(question) = body.get("question").and_then(Value::as_str).map(ToString::to_string) else { return json_error(StatusCode::BAD_REQUEST, "Invalid side question fields"); };
    if !valid_id(&req_id) { return json_error(StatusCode::BAD_REQUEST, "Invalid side question request ID"); }
    let file_ids: Vec<String> = body.get("file_ids").and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(ToString::to_string).collect()).unwrap_or_default();
    if file_ids.len() > MAX_ATTACHMENT_FILES || file_ids.iter().any(|f| !valid_id(f)) {
        return json_error(StatusCode::BAD_REQUEST, "Invalid attachment file IDs");
    }
    if question.chars().count() > MAX_QUESTION_CHARS || (question.trim().is_empty() && file_ids.is_empty()) {
        return json_error(StatusCode::BAD_REQUEST, "Question must contain 1 to 8000 characters or attach files");
    }
    let (doc_side_chat_id, rev) = {
        let lock = svc.key_lock(&owner, &id);
        let _g = lock.lock().await;
        let mut doc = match svc.load_doc(&owner, &id) { Ok(d) => d, Err((c, m)) => return json_error(c, m) };
        let now = now_iso();
        if let Some(ex) = doc.exchanges.iter_mut().find(|e| e.request_id == req_id) {
            ex.status = "running".into();
            ex.updated_at = now;
        } else {
            doc.exchanges.push(SideChatExchange {
                request_id: req_id.clone(),
                question: question.clone(),
                status: "running".into(),
                created_at: now.clone(),
                updated_at: now,
                answer: None,
                context_note: None,
                error: None,
                file_ids: file_ids.clone(),
                steps: Vec::new(),
                _provider_turn_id: None,
            });
        }
        doc.revision = doc.revision.saturating_add(1);
        if let Err((c, m)) = svc.save_doc(&owner, &id, &doc, None) {
            return json_error(c, m);
        }
        (doc.side_chat_id.clone(), doc.revision)
    };
    svc.emit_updated(&id, rev);
    let side_chat_id = body
        .get("side_chat_id")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| doc_side_chat_id.clone());
    let allow_cmds = body.get("allow_commands").and_then(Value::as_bool).unwrap_or(false);
    let carrier = carrier_descriptor_for_session(
        &session, allow_cmds,
        body.get("model").and_then(Value::as_str),
        body.get("effort").and_then(Value::as_str),
        body.get("service_tier").or_else(|| body.get("serviceTier")).and_then(Value::as_str),
    );
    let history: Vec<(String, String)> = body.get("history").and_then(Value::as_array).map(|arr| {
        let mut pairs = Vec::new();
        let mut iter = arr.iter();
        while let (Some(u), Some(a)) = (iter.next(), iter.next()) {
            let ut = u.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            let at = a.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            pairs.push((ut, at));
        }
        pairs
    }).unwrap_or_default();
    let backend = carrier.backend.clone();
    let exec = svc.executor.lock().clone();
    let task_key = (owner.clone(), id.clone(), req_id.clone());
    let dispatch = SideChatDispatch {
        session_id: id.clone(),
        side_chat_id,
        request_id: req_id.clone(),
        question,
        file_ids,
        history,
        carrier,
        on_step: Arc::new(|_| {}),
    };
    let handle = tokio::spawn(async move { (exec)(dispatch).await });
    let abort_handle = handle.abort_handle();
    svc.tasks.lock().insert(task_key.clone(), abort_handle.clone());

    struct SyncTaskGuard {
        svc: Arc<SideChatService>,
        key: (String, String, String),
        abort: AbortHandle,
    }
    impl Drop for SyncTaskGuard {
        fn drop(&mut self) {
            self.abort.abort();
            self.svc.tasks.lock().remove(&self.key);
        }
    }
    let guard = SyncTaskGuard {
        svc: Arc::clone(&svc),
        key: task_key,
        abort: abort_handle,
    };

    let join_res = handle.await;
    drop(guard);

    match join_res {
        Ok(Ok(ans)) => {
            svc.finish_exchange(&owner, &id, &doc_side_chat_id, &req_id, Ok(ans.clone())).await;
            let mut payload = json!({
                "request_id": req_id,
                "session_id": id,
                "backend": backend,
                "answer": ans.answer,
            });
            if !ans.context_note.trim().is_empty() {
                payload["context_note"] = json!(ans.context_note);
            }
            no_store_json(StatusCode::OK, payload)
        }
        Ok(Err((c, m))) => {
            svc.finish_exchange(&owner, &id, &doc_side_chat_id, &req_id, Err((c, m.clone()))).await;
            json_error(c, m)
        }
        Err(_) => {
            let _ = svc.cancel_request(&owner, &id, &req_id).await;
            json_error(StatusCode::CONFLICT, "Side question was cancelled")
        }
    }
}

async fn post_side_chat(State(svc): State<Arc<SideChatService>>, AxumPath(id): AxumPath<String>, method: Method, headers: HeaderMap, RawQuery(q): RawQuery, Json(body): Json<Value>) -> Response {
    let (owner, session) = match guard_owner(&svc, &method, &headers, q.as_deref(), &id) { Ok(v) => v, Err(r) => return r };
    let Some(req_id) = body.get("request_id").and_then(Value::as_str).map(ToString::to_string) else { return json_error(StatusCode::BAD_REQUEST, "Invalid side question fields"); };
    let Some(question) = body.get("question").and_then(Value::as_str).map(ToString::to_string) else { return json_error(StatusCode::BAD_REQUEST, "Invalid side question fields"); };
    let side_chat_id = match body.get("side_chat_id").and_then(Value::as_str) {
        Some(s) => s.to_string(),
        None => match svc.snapshot(&owner, &id).await { Ok(st) => st.side_chat_id, Err((c, m)) => return json_error(c, m) },
    };
    let after_req = body.get("after_request_id").and_then(Value::as_str).map(ToString::to_string);
    let file_ids: Vec<String> = body.get("file_ids").and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(ToString::to_string).collect()).unwrap_or_default();
    let allow_cmds = body.get("allow_commands").and_then(Value::as_bool).unwrap_or(false);
    let carrier = carrier_descriptor_for_session(
        &session, allow_cmds,
        body.get("model").and_then(Value::as_str),
        body.get("effort").and_then(Value::as_str),
        body.get("service_tier").or_else(|| body.get("serviceTier")).and_then(Value::as_str),
    );
    match svc.submit(owner, session, req_id, question, side_chat_id, after_req, file_ids, carrier).await {
        Ok(st) => no_store_json(StatusCode::ACCEPTED, st),
        Err((c, m)) => json_error(c, m),
    }
}

async fn rewind_side_chat(State(svc): State<Arc<SideChatService>>, AxumPath(id): AxumPath<String>, method: Method, headers: HeaderMap, RawQuery(q): RawQuery, Json(body): Json<Value>) -> Response {
    let (owner, _) = match guard_owner(&svc, &method, &headers, q.as_deref(), &id) { Ok(v) => v, Err(r) => return r };
    let (Some(sc_id), Some(to_req)) = (body.get("side_chat_id").and_then(Value::as_str), body.get("to_request_id").and_then(Value::as_str)) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid side rewind fields");
    };
    let exp_rev = body.get("expected_revision").and_then(Value::as_u64);
    match svc.rewind(&owner, &id, sc_id, to_req, exp_rev).await { Ok(st) => no_store_json(StatusCode::OK, st), Err((c, m)) => json_error(c, m) }
}

async fn delete_side_chat(State(svc): State<Arc<SideChatService>>, AxumPath(id): AxumPath<String>, method: Method, headers: HeaderMap, RawQuery(q): RawQuery) -> Response {
    let (owner, _) = match guard_owner(&svc, &method, &headers, q.as_deref(), &id) { Ok(v) => v, Err(r) => return r };
    match svc.clear(&owner, &id, None).await { Ok(st) => no_store_json(StatusCode::OK, st), Err((c, m)) => json_error(c, m) }
}

async fn clear_side_chat_by_id(State(svc): State<Arc<SideChatService>>, AxumPath((id, sc_id)): AxumPath<(String, String)>, method: Method, headers: HeaderMap, RawQuery(q): RawQuery) -> Response {
    let (owner, _) = match guard_owner(&svc, &method, &headers, q.as_deref(), &id) { Ok(v) => v, Err(r) => return r };
    match svc.clear(&owner, &id, Some(&sc_id)).await { Ok(st) => no_store_json(StatusCode::OK, st), Err((c, m)) => json_error(c, m) }
}

async fn cancel_side_chat_request(State(svc): State<Arc<SideChatService>>, AxumPath((id, req_id)): AxumPath<(String, String)>, method: Method, headers: HeaderMap, RawQuery(q): RawQuery) -> Response {
    let (owner, _) = match guard_owner(&svc, &method, &headers, q.as_deref(), &id) { Ok(v) => v, Err(r) => return r };
    match svc.cancel_request(&owner, &id, &req_id).await { Ok(st) => no_store_json(StatusCode::OK, st), Err((c, m)) => json_error(c, m) }
}

async fn legacy_cancel_side_question(State(svc): State<Arc<SideChatService>>, AxumPath((id, req_id)): AxumPath<(String, String)>, method: Method, headers: HeaderMap, RawQuery(q): RawQuery) -> Response {
    let (owner, _) = match guard_owner(&svc, &method, &headers, q.as_deref(), &id) { Ok(v) => v, Err(r) => return r };
    match svc.cancel_request(&owner, &id, &req_id).await {
        Ok(_) => no_store_json(StatusCode::OK, json!({ "request_id": req_id, "status": "cancelled" })),
        Err((c, m)) => json_error(c, m),
    }
}

async fn legacy_close_side_chat(State(svc): State<Arc<SideChatService>>, AxumPath((id, sc_id)): AxumPath<(String, String)>, method: Method, headers: HeaderMap, RawQuery(q): RawQuery) -> Response {
    let (owner, _) = match guard_owner(&svc, &method, &headers, q.as_deref(), &id) { Ok(v) => v, Err(r) => return r };
    match svc.clear(&owner, &id, Some(&sc_id)).await {
        Ok(_) => no_store_json(StatusCode::OK, json!({ "side_chat_id": sc_id, "status": "closed" })),
        Err((c, m)) => json_error(c, m),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn spawn(app: Router) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(l, app).await; });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn side_chat_sqlite_idempotency_broadcast_rewind_clear_and_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.sqlite3");
        let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), "secret-tok".into()).unwrap());
        let sess = store.create_session(None, "s1".into(), Backend::Codex, None, None, Some("gpt-5".into()), Some("high".into())).unwrap();
        let svc = Arc::new(SideChatService::new(store.clone(), &dir.path().join("side_chats.sqlite3")).unwrap());
        let mut rx = svc.subscribe();
        let base = spawn(router_with_state(svc.clone())).await;
        let client = reqwest::Client::new();

        // Auth gate rejects missing token & Bearer
        assert_eq!(client.get(format!("{base}/api/sessions/{}/side-chat", sess.id)).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(client.get(format!("{base}/api/sessions/{}/side-chat", sess.id)).header("authorization", "Bearer secret-tok").send().await.unwrap().status(), StatusCode::UNAUTHORIZED);

        let init: Value = client.get(format!("{base}/api/sessions/{}/side-chat", sess.id))
            .header("x-agentsdock-token", "secret-tok").send().await.unwrap().json().await.unwrap();
        let sc_id = init["side_chat_id"].as_str().unwrap().to_string();
        assert_eq!(init["revision"], 0);

        // Async 202 submit + idempotent receipt_digest + mismatch 409
        let p1 = json!({ "request_id": "req1", "question": "Explain layout", "side_chat_id": sc_id });
        let r1 = client.post(format!("{base}/api/sessions/{}/side-chat", sess.id)).header("x-agentsdock-token", "secret-tok").json(&p1).send().await.unwrap();
        assert_eq!(r1.status(), StatusCode::ACCEPTED);
        let r1_dup = client.post(format!("{base}/api/sessions/{}/side-chat", sess.id)).header("x-agentsdock-token", "secret-tok").json(&p1).send().await.unwrap();
        assert_eq!(r1_dup.status(), StatusCode::ACCEPTED);
        let r1_bad = client.post(format!("{base}/api/sessions/{}/side-chat", sess.id)).header("x-agentsdock-token", "secret-tok")
            .json(&json!({ "request_id": "req1", "question": "Different!", "side_chat_id": sc_id })).send().await.unwrap();
        assert_eq!(r1_bad.status(), StatusCode::CONFLICT);

        // Wait for async completion & verify broadcast revisions >= 0
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev["type"], "side_chat_updated");
        assert!(ev["revision"].as_u64().unwrap() >= 1);

        let after: Value = client.get(format!("{base}/api/sessions/{}/side-chat", sess.id)).header("x-agentsdock-token", "secret-tok").send().await.unwrap().json().await.unwrap();
        assert_eq!(after["exchanges"][0]["status"], "completed");
        assert_eq!(after["running"], false);

        // Owner scoping isolation
        let other_snap = svc.snapshot("different_owner_hash", &sess.id).await.unwrap();
        assert!(other_snap.exchanges.is_empty());

        // Rewind to req1 clears req1
        let rew = client.post(format!("{base}/api/sessions/{}/side-chat/rewind", sess.id)).header("x-agentsdock-token", "secret-tok")
            .json(&json!({ "side_chat_id": sc_id, "to_request_id": "req1", "expected_revision": after["revision"] })).send().await.unwrap();
        assert_eq!(rew.status(), StatusCode::OK);
        let rew_json: Value = rew.json().await.unwrap();
        assert!(rew_json["exchanges"].as_array().unwrap().is_empty());

        // Legacy aliases + DELETE clear
        assert_eq!(client.get(format!("{base}/api/sessions/{}/side-questions", sess.id)).header("x-agentsdock-token", "secret-tok").send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.delete(format!("{base}/api/sessions/{}/side-questions/req_missing", sess.id)).header("x-agentsdock-token", "secret-tok").send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.delete(format!("{base}/api/sessions/{}/side-chats/{sc_id}", sess.id)).header("x-agentsdock-token", "secret-tok").send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.delete(format!("{base}/api/sessions/{}/side-chat", sess.id)).header("x-agentsdock-token", "secret-tok").send().await.unwrap().status(), StatusCode::OK);

        // Verify all 5 carrier descriptors preserve options
        for (b, expected) in [
            (Backend::Codex, SideChatStrategy::NativeCodexFork),
            (Backend::Claude, SideChatStrategy::NativeClaudeBtw),
            (Backend::Cursor, SideChatStrategy::CopiedSessionAsk),
            (Backend::Gemini, SideChatStrategy::AntigravityAcpCopy),
            (Backend::OpenCode, SideChatStrategy::CopiedSessionFallback),
        ] {
            let mut s = sess.clone();
            s.backend = b;
            let desc = carrier_descriptor_for_session(&s, true, None, None, Some("fast"));
            assert_eq!(desc.strategy, expected);
            assert!(desc.allow_commands);
            assert_eq!(desc.service_tier.as_deref(), Some("fast"));
        }
    }
}
