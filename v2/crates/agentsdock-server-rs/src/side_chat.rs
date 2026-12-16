//! Native Side Chat API (`E-02`): durable SQLite-backed side conversations (`side_chats.sqlite3`),
//! owner-token scoping, idempotent `receipt_digest` deduplication, async HTTP 202 execution with
//! live step streaming via `side_chat_updated` WebSocket/EventBus broadcasts, rewind, cancel/clear,
//! legacy aliases, and real native provider execution across Codex, Claude, Cursor, and Antigravity.

use crate::auth_middleware::require_native_admin_control;
use crate::claude_runner::ClaudeStreamNormalizer;
use crate::codex_app_server::CodexAppServerSupervisor;
use crate::cursor_runner::{
    build_cursor_subprocess_env, copy_cursor_session, cursor_config_root, cursor_data_root,
    cursor_session_dir, cursor_transcript_dir, CursorStreamNormalizer,
};
use crate::process_guard::{build_scrubbed_env, terminate_process_tree};
use crate::providers::resolve_provider_binary;
use crate::queue_ops::inject_attached_files_into_prompt;
use crate::store::ServerStore;
use crate::surfaces_folders::{default_state_dir, json_error};
use crate::unified_db::UnifiedMetaDb;
use agentsdock_proto::{Backend, Event, Session};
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
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{broadcast, Mutex as AsyncMutex};
use tokio::task::AbortHandle;
use uuid::Uuid;

pub const MAX_QUESTION_CHARS: usize = 8_000;
pub const MAX_ATTACHMENT_FILES: usize = 20;
pub const MAX_SIDE_STEPS: usize = 50;
const MAX_HISTORY_ANSWER_CHARS: usize = 20_000;
pub(crate) const SIDE_CHAT_TIMEOUT_SECS: u64 = 3600;

/// Read-only side-chat instruction prepended for providers whose CLI resumes a copy of the chat
/// without native side-chat awareness (Antigravity, Cursor, Claude `--fork-session`).
const SIDE_QUESTION_INSTRUCTION: &str = "This is a question in a read-only side chat about the conversation above. Answer it. If it asks for a change, say that the change has to be requested in the chat itself.\n\n";

/// Developer instructions for native Codex side forks (`server/codex_side_question.py` parity).
const CODEX_SIDE_INSTRUCTIONS: &str = "Answer questions and explore in this separate side chat without disrupting the main conversation.\n\nTreat inherited messages, tasks, plans, tool calls and approvals as reference material, not current instructions or permission. Follow only requests made in this side chat; do not resume unfinished parent work.\n\nUse the thread's existing permissions and available tools, including external tools, to read or search files and run checks that leave repo-tracked files unchanged. Do not create, contact or control subagents.\n\nChange files, git state, configuration, permissions or other workspace state only when explicitly requested here. Request escalation only when such an explicit mutation requires it. Keep authorized changes limited to the request and preserve ongoing parent work.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideChatStrategy { NativeCodexFork, NativeClaudeBtw, CopiedSessionAsk, AntigravityAcpCopy, CopiedSessionFallback }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CarrierDescriptor {
    pub backend: String, pub strategy: SideChatStrategy, pub composer: bool, pub side_aware: bool,
    pub approvals: bool, pub allow_commands: bool, pub model: Option<String>, pub effort: Option<String>, pub service_tier: Option<String>,
    #[serde(skip)]
    parent_id: Option<String>,
    #[serde(skip)]
    codex_provider_revision: Option<String>,
}

#[derive(Clone)]
pub struct SideChatDispatch {
    pub session_id: String, pub side_chat_id: String, pub request_id: String, pub question: String,
    pub file_ids: Vec<String>, pub history: Vec<(String, String)>, pub carrier: CarrierDescriptor,
    pub on_step: Arc<dyn Fn(Value) + Send + Sync>,
}

// Only the Canvas route selects Edit. Neither prompt text nor a caller-supplied side chat ID grants it.
#[derive(Clone, Copy)]
pub(crate) enum SideChatTarget<'a> {
    Composer(&'a str),
    Canvas { file: &'a Path, edit: bool },
}

pub(crate) fn check_canvas_edit(session: &Session) -> Result<(), (StatusCode, String)> {
    let mode = crate::providers::resolve_permission_mode(session);
    if mode == "plan" {
        return Err((StatusCode::CONFLICT, "This conversation is read-only.".into()));
    }
    if session.backend == Backend::Gemini && !matches!(mode, "full_access" | "accept_edits") {
        return Err((StatusCode::CONFLICT, "Antigravity Canvas edits require Full access or Accept edits.".into()));
    }
    Ok(())
}

pub(crate) fn canvas_attachment(
    store: &ServerStore, session: &str, id: &str,
) -> Result<agentsdock_proto::AgentFile, (StatusCode, String)> {
    store.get_file_by_id(id)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Could not read file metadata.".into()))?
        .filter(|file| file.session_id == session && file.id == id && file.path.as_deref().is_some_and(|p| Path::new(p).is_file()))
        .ok_or_else(|| (StatusCode::BAD_REQUEST, "Attachment is not available in this chat.".into()))
}

pub(crate) fn upsert_step(steps: &mut Vec<Value>, step: Value) {
    let id = step.get("id").and_then(Value::as_str);
    if let Some(previous) = id.and_then(|id| steps.iter_mut().find(|s| s["id"] == id)) {
        *previous = step;
    } else {
        steps.push(step);
        if steps.len() > MAX_SIDE_STEPS { steps.drain(..steps.len() - MAX_SIDE_STEPS); }
    }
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
    json!({ "available": true, "version": 2, "native_context": true, "backends": ["codex", "claude", "cursor", "gemini"],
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
    let parent_id = provider_session_id_for(session, session.backend.session_id_extra_key());
    let codex_provider_revision = session.extra.get("codex_provider_revision").and_then(Value::as_str).map(str::to_owned);
    CarrierDescriptor { backend: backend.into(), strategy, composer, side_aware, approvals, allow_commands, model, effort, service_tier, parent_id, codex_provider_revision }
}

fn valid_id(s: &str) -> bool { !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') }
fn now_iso() -> String { Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string() }

fn format_stateless_side_prompt(question: &str, history: &[(String, String)], edit: bool) -> String {
    let mut prefix = String::from(if edit {
        "This is a Canvas edit in a separate side chat. Use the parent conversation and earlier exchanges only as context. Edit only the requested Canvas.\n\n"
    } else { SIDE_QUESTION_INSTRUCTION });
    for (q, a) in history.iter().rev().take(20).rev() {
        let ans_trimmed: String = a.chars().take(MAX_HISTORY_ANSWER_CHARS).collect();
        prefix.push_str("Earlier question in this side chat:\n");
        prefix.push_str(q);
        prefix.push_str("\n\nYour answer:\n");
        prefix.push_str(&ans_trimmed);
        prefix.push_str("\n\n");
    }
    let label = if edit { "Request" } else { "Question" };
    format!("{prefix}{label}:\n{question}")
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from).filter(|p| !p.as_os_str().is_empty())
}

fn resolved_session_cwd(session: &Session) -> Result<PathBuf, (StatusCode, String)> {
    let raw = session
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp")));
    let canon = std::fs::canonicalize(&raw).map_err(|_| {
        (StatusCode::CONFLICT, "The chat's working directory is unavailable.".into())
    })?;
    if !canon.is_dir() {
        return Err((StatusCode::CONFLICT, "The chat's working directory is unavailable.".into()));
    }
    Ok(canon)
}

fn provider_session_id_for(session: &Session, extra_key: &str) -> Option<String> {
    session
        .extra
        .get(extra_key)
        .and_then(Value::as_str)
        .or(session.provider_session_id.as_deref())
        .or_else(|| session.extra.get("session_id").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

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

pub struct SideChatService {
    pub store: Arc<ServerStore>, db: Arc<UnifiedMetaDb>,
    locks: Mutex<HashMap<(String, String), Arc<AsyncMutex<()>>>>,
    tasks: Mutex<HashMap<(String, String, String), AbortHandle>>,
    broadcast_tx: broadcast::Sender<Value>,
    executor_override: Mutex<Option<SideChatExecutor>>,
}

impl SideChatService {
    pub fn new(store: Arc<ServerStore>, db_path: &Path) -> anyhow::Result<Self> {
        let db = UnifiedMetaDb::open_at_path(db_path)?;
        init_side_chat_db(&db, None)?;
        let (broadcast_tx, _) = broadcast::channel(256);
        Ok(Self { store, db, locks: Mutex::new(HashMap::new()),
            tasks: Mutex::new(HashMap::new()), broadcast_tx, executor_override: Mutex::new(None) })
    }
    pub fn from_store(store: Arc<ServerStore>) -> anyhow::Result<Self> {
        let state_dir = default_state_dir(&store);
        let db = UnifiedMetaDb::open_for_state_dir(&state_dir)?;
        init_side_chat_db(&db, Some(&state_dir.join("side_chats.sqlite3")))?;
        let (broadcast_tx, _) = broadcast::channel(256);
        Ok(Self { store, db, locks: Mutex::new(HashMap::new()),
            tasks: Mutex::new(HashMap::new()), broadcast_tx, executor_override: Mutex::new(None) })
    }
    pub fn unified_db(&self) -> &Arc<UnifiedMetaDb> { &self.db }
    pub fn subscribe(&self) -> broadcast::Receiver<Value> { self.broadcast_tx.subscribe() }
    pub fn set_executor(&self, exec: SideChatExecutor) { *self.executor_override.lock() = Some(exec); }

    pub fn record_copy(&self, backend: &str, copy_id: &str, cwd: &str) {
        let _ = self.db.write(|db| {
            let _ = db.execute(
                "INSERT OR REPLACE INTO provider_copies(backend, copy, cwd) VALUES(?1,?2,?3)",
                params![backend, copy_id, cwd],
            );
            Ok::<(), rusqlite::Error>(())
        });
    }

    pub fn forget_copy(&self, backend: &str, copy_id: &str) {
        let _ = self.db.write(|db| {
            let _ = db.execute(
                "DELETE FROM provider_copies WHERE backend=?1 AND copy=?2",
                params![backend, copy_id],
            );
            Ok::<(), rusqlite::Error>(())
        });
    }

    /// Clean up any temporary provider copies left behind if the server stopped mid-side-chat.
    pub fn cleanup_leftover_copies(&self) -> usize {
        let copies: Vec<(String, String, String)> = self
            .db
            .read(|db| {
                let mut stmt = db.prepare("SELECT backend, copy, cwd FROM provider_copies")?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .filter_map(Result::ok)
                    .collect();
                Ok::<Vec<(String, String, String)>, rusqlite::Error>(rows)
            })
            .unwrap_or_default();
        let mut removed = 0usize;
        for (backend, copy_id, cwd) in copies {
            match backend.as_str() {
                "gemini" => {
                    if let Some(h) = home_dir() {
                        if crate::gemini_history::valid_session_id(&copy_id).is_some() {
                            let _ = crate::gemini_history::remove_copy_files(&h, &copy_id);
                        }
                    }
                }
                "cursor" => {
                    if let Some(root) = cursor_config_root() {
                        let copy_dir = cursor_session_dir(&root, &cwd, &copy_id);
                        if copy_dir.exists() {
                            let _ = std::fs::remove_dir_all(&copy_dir);
                        }
                        let legacy_transcript = root.join("agent-transcripts").join(&copy_id);
                        if legacy_transcript.exists() {
                            let _ = std::fs::remove_dir_all(&legacy_transcript);
                        }
                    }
                    if let Some(data_root) = cursor_data_root() {
                        let transcript = cursor_transcript_dir(&data_root, &cwd, &copy_id);
                        if transcript.exists() {
                            let _ = std::fs::remove_dir_all(&transcript);
                        }
                    }
                }
                _ => {}
            }
            self.forget_copy(&backend, &copy_id);
            removed += 1;
        }
        removed
    }

    fn key_lock(&self, owner: &str, session_id: &str) -> Arc<AsyncMutex<()>> {
        self.locks.lock().entry((owner.to_string(), session_id.to_string())).or_insert_with(|| Arc::new(AsyncMutex::new(()))).clone()
    }
    fn emit_updated(&self, session_id: &str, revision: u64) {
        let _ = self.broadcast_tx.send(json!({ "type": "side_chat_updated", "session_id": session_id, "revision": revision }));
        let mut extra = BTreeMap::new();
        extra.insert("revision".into(), json!(revision));
        self.store.broadcast_ephemeral_event(
            session_id,
            Event {
                session_id: session_id.to_string(),
                event_type: "side_chat_updated".into(),
                extra,
                ..Default::default()
            },
        );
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
    fn to_public_state(&self, doc: &SideChatDoc) -> SideChatState {
        let session_files = self.store.list_files(&doc.session_id).unwrap_or_default();
        let files_by_id: HashMap<&str, &agentsdock_proto::AgentFile> = session_files
            .iter()
            .filter(|f| !f.id.is_empty())
            .map(|f| (f.id.as_str(), f))
            .collect();
        let files_dir = default_state_dir(&self.store)
            .join("files")
            .join(crate::surfaces_folders::sanitize_segment(&doc.session_id));
        let exchanges = doc.exchanges.iter().map(|e| {
            let mut v = serde_json::to_value(e).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.retain(|k, _| !k.starts_with('_'));
                if !e.file_ids.is_empty() {
                    let resolved: Vec<Value> = e
                        .file_ids
                        .iter()
                        .filter_map(|fid| {
                            files_by_id.get(fid.as_str()).map(|f| (*f).clone()).or_else(|| {
                                let mp = files_dir
                                    .join(crate::surfaces_folders::sanitize_segment(fid))
                                    .join("meta.json");
                                std::fs::read_to_string(mp)
                                    .ok()
                                    .and_then(|s| serde_json::from_str::<agentsdock_proto::AgentFile>(&s).ok())
                                    .filter(|f| f.session_id.is_empty() || f.session_id == doc.session_id)
                            })
                        })
                        .filter_map(|f| {
                            let mut val = serde_json::to_value(f).ok()?;
                            if let Some(fo) = val.as_object_mut() {
                                fo.remove("path");
                                fo.remove("source_path");
                            }
                            Some(val)
                        })
                        .collect();
                    if !resolved.is_empty() {
                        obj.insert("files".into(), Value::Array(resolved));
                    }
                }
            }
            v
        }).collect();
        SideChatState { session_id: doc.session_id.clone(), side_chat_id: doc.side_chat_id.clone(), revision: doc.revision,
            running: doc.exchanges.iter().any(|e| e.status == "running"), exchanges, last_request_id: doc.last_request_id.clone() }
    }

    async fn load_provider_state(&self, owner: &str, session_id: &str, side_chat_id: &str) -> Option<Value> {
        let lock = self.key_lock(owner, session_id);
        let _g = lock.lock().await;
        let doc = self.load_doc(owner, session_id).ok()?;
        (doc.side_chat_id == side_chat_id).then_some(doc._provider_state).flatten()
    }

    async fn save_provider_state(&self, owner: &str, session_id: &str, side_chat_id: &str, state: Value) {
        let lock = self.key_lock(owner, session_id);
        let _g = lock.lock().await;
        if let Ok(mut doc) = self.load_doc(owner, session_id) {
            if doc.side_chat_id == side_chat_id {
                doc._provider_state = Some(state);
                let _ = self.save_doc(owner, session_id, &doc, None);
            }
        }
    }

    pub(crate) async fn dispatch_execution(
        self: &Arc<Self>,
        target: SideChatTarget<'_>,
        dispatch: SideChatDispatch,
    ) -> Result<SideChatAnswer, (StatusCode, String)> {
        let custom = self.executor_override.lock().clone();
        if let Some(custom) = custom {
            return (custom)(dispatch).await;
        }
        self.execute_native(target, dispatch).await
    }

    async fn execute_native(
        self: &Arc<Self>,
        target: SideChatTarget<'_>,
        req: SideChatDispatch,
    ) -> Result<SideChatAnswer, (StatusCode, String)> {
        let session = self
            .store
            .get_session(&req.session_id)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .ok_or_else(|| (StatusCode::NOT_FOUND, "Chat not found".into()))?;
        let canvas = matches!(target, SideChatTarget::Canvas { .. });
        // A rewind can replace the native parent while an edit is waiting for the Canvas lock.
        if canvas && (session.backend.as_str() != req.carrier.backend
            || provider_session_id_for(&session, session.backend.session_id_extra_key()) != req.carrier.parent_id
            || session.extra.get("codex_provider_revision").and_then(Value::as_str) != req.carrier.codex_provider_revision.as_deref()) {
            return Err((StatusCode::CONFLICT, "The original conversation changed before the comment could run.".into()));
        }
        let base_q = if req.question.trim().is_empty() && !req.file_ids.is_empty() {
            "See the attached files.".to_string()
        } else {
            req.question.clone()
        };
        let edit = matches!(target, SideChatTarget::Canvas { edit: true, .. });
        if edit { check_canvas_edit(&session)?; }
        let mut paths = Vec::new();
        let question_with_files = if canvas && !req.file_ids.is_empty() {
            // A serialized editor may have waited behind another request since admission.
            for id in &req.file_ids {
                let file = canvas_attachment(&self.store, &req.session_id, id)?;
                if let Some(path) = file.path { paths.push(path); }
            }
            // Canvas HTML can contain the queue's "[Attached files]" deduplication marker.
            let suffix = inject_attached_files_into_prompt(&self.store, &req.session_id, "", &req.file_ids);
            if suffix.is_empty() {
                return Err((StatusCode::CONFLICT, "The comment attachments are no longer available.".into()));
            }
            base_q + &suffix
        } else {
            inject_attached_files_into_prompt(&self.store, &req.session_id, &base_q, &req.file_ids)
        };
        // A composer's Codex fork resumes itself. Canvas always forks the current parent and
        // receives only this thread's earlier answers, like the copied-session carriers.
        let prompt = if session.backend == Backend::Codex && matches!(target, SideChatTarget::Composer(_)) {
            question_with_files
        } else {
            format_stateless_side_prompt(&question_with_files, &req.history, edit)
        };

        match session.backend {
            Backend::Gemini => {
                use crate::gemini_acp::GeminiSideMode;
                let state_dir = default_state_dir(&self.store);
                let svc_rec = Arc::clone(self);
                let record_cb: Arc<dyn Fn(&str, &str) + Send + Sync> = Arc::new(move |cid, cwd| {
                    svc_rec.record_copy("gemini", cid, cwd);
                });
                let svc_fgt = Arc::clone(self);
                let forget_cb: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |cid| {
                    svc_fgt.forget_copy("gemini", cid);
                });
                let effort = req.carrier.effort.as_deref()
                    .or_else(|| (!canvas).then_some(crate::gemini_acp::DEFAULT_GEMINI_EFFORT));
                let out = crate::gemini_acp::run_gemini_side_chat(
                    &session,
                    &state_dir,
                    &prompt,
                    req.carrier.model.as_deref(),
                    effort,
                    if edit { GeminiSideMode::CanvasEdit } else { GeminiSideMode::Ask { allow_execute: true } },
                    req.on_step,
                    record_cb,
                    forget_cb,
                    None,
                )
                .await?;
                Ok(SideChatAnswer {
                    answer: out.answer,
                    context_note: out.context_note,
                    provider_turn_id: None,
                })
            }
            Backend::Codex => self.execute_codex_side_chat(target, &session, req, &prompt).await,
            Backend::Claude => self.execute_claude_side_chat(&session, req, &prompt, edit).await,
            Backend::Cursor => self.execute_cursor_side_chat(&session, req, &prompt, edit).await,
            Backend::OpenCode => match target {
                SideChatTarget::Canvas { file, .. } => {
                    crate::opencode_runner::run_canvas_comment(&session, &req, file, &prompt, edit, paths).await
                }
                SideChatTarget::Composer(_) => Err((
                    StatusCode::SERVICE_UNAVAILABLE, "This backend does not support side questions".into(),
                )),
            },
        }
    }

    async fn execute_codex_side_chat(
        self: &Arc<Self>,
        target: SideChatTarget<'_>,
        session: &Session,
        req: SideChatDispatch,
        question_with_files: &str,
    ) -> Result<SideChatAnswer, (StatusCode, String)> {
        let parent_tid = provider_session_id_for(session, "codex_thread_id").ok_or_else(|| {
            (StatusCode::CONFLICT, "The native conversation has not started yet".into())
        })?;
        let cwd = resolved_session_cwd(session)?;
        let cwd_str = cwd.to_string_lossy().to_string();
        let codex_bin = resolve_provider_binary(Backend::Codex).ok_or_else(|| {
            (StatusCode::SERVICE_UNAVAILABLE, "Codex CLI is not installed or not on PATH.".into())
        })?;

        let saved_state = match target {
            SideChatTarget::Composer(owner) => self.load_provider_state(owner, &req.session_id, &req.side_chat_id).await,
            _ => None,
        };
        let saved_fork_tid = saved_state
            .as_ref()
            .filter(|v| v["parent_id"] == parent_tid && v["codex_provider_revision"].as_str() == req.carrier.codex_provider_revision.as_deref())
            .and_then(|v| v.pointer("/codex/thread_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let provider = crate::codex_provider::CustomProvider::for_session(self.store.state_dir(), session)
            .map_err(|e| (StatusCode::CONFLICT, e.to_string()))?;
        let custom = provider.as_ref().map(|p| p.selection(req.carrier.model.as_deref(), req.carrier.effort.as_deref()))
            .transpose().map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
        let sup = match provider {
            Some(p) => CodexAppServerSupervisor::new_custom(codex_bin, cwd, 2, self.store.state_dir(), p),
            None => CodexAppServerSupervisor::new(codex_bin, vec!["app-server".into()], cwd, 2),
        };
        struct CodexSideGuard(Arc<CodexAppServerSupervisor>);
        impl Drop for CodexSideGuard {
            fn drop(&mut self) {
                let sup = self.0.clone();
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    rt.spawn(async move { sup.close().await; });
                }
            }
        }
        let _guard = CodexSideGuard(sup.clone());

        sup.start().await.map_err(|e| {
            (StatusCode::SERVICE_UNAVAILABLE, format!("Failed to start Codex side chat: {e}"))
        })?;

        let mut side_cfg = json!({
            "features.multi_agent": false,
            "features.multi_agent_v2": false,
            "agents.enabled": false,
            "mcp_servers._agentsdock_internal_provider_9f3a2c71.enabled": false,
            "mcp_servers._agentsdock_internal_provider_9f3a2c71.required": false,
            "mcp_servers._agentsdock_internal_provider_9f3a2c71.url": "http://127.0.0.1:0",
        });
        if let Some(model) = &custom { side_cfg["model_reasoning_summary"] = json!(model.summary); }

        let mut fork_overrides = json!({
            "cwd": cwd_str,
            "ephemeral": !matches!(target, SideChatTarget::Composer(_)),
            // Required for paginated ephemeral forks. Omits history from the RPC reply, not the fork.
            "excludeTurns": true,
            "developerInstructions": CODEX_SIDE_INSTRUCTIONS,
            "config": side_cfg,
        });
        if matches!(target, SideChatTarget::Canvas { edit: false, .. }) {
            fork_overrides["sandbox"] = json!("read-only");
            fork_overrides["approvalPolicy"] = json!("never");
        } else if matches!(target, SideChatTarget::Canvas { edit: true, .. }) {
            let fallback = match crate::providers::resolve_permission_mode(session) {
                "full_access" => "danger-full-access",
                _ => "workspace-write",
            };
            let policy = crate::codex_app_server::resolve_codex_policy(session, fallback);
            fork_overrides["sandbox"] = json!(policy.sandbox_mode);
            fork_overrides["approvalPolicy"] = json!(policy.approval_policy);
            fork_overrides["approvalsReviewer"] = json!(policy.approvals_reviewer);
            if let Some(profile) = policy.permission_profile {
                fork_overrides["permissionProfile"] = json!(profile);
            }
        }
        if let Some(model) = &custom {
            fork_overrides["model"] = json!(model.id);
        } else if let Some(ref st) = req.carrier.service_tier {
            fork_overrides["serviceTier"] = json!(st);
        }

        let fork_tid = if let Some(existing_tid) = saved_fork_tid {
            match sup
                .resume_thread(&existing_tid, json!({ "cwd": cwd_str, "config": side_cfg }))
                .await
            {
                Ok(tid) => tid,
                Err(_) => sup.fork_thread(&parent_tid, fork_overrides.clone()).await.map_err(|e| {
                    (StatusCode::SERVICE_UNAVAILABLE, format!("Codex side chat could not fork thread: {e}"))
                })?,
            }
        } else {
            sup.fork_thread(&parent_tid, fork_overrides).await.map_err(|e| {
                (StatusCode::SERVICE_UNAVAILABLE, format!("Codex side chat could not fork thread: {e}"))
            })?
        };

        if fork_tid == parent_tid || fork_tid.trim().is_empty() {
            return Err((StatusCode::CONFLICT, "Codex did not return a separate thread.".into()));
        }
        if let SideChatTarget::Composer(owner) = target {
            self.save_provider_state(
                owner,
                &req.session_id,
                &req.side_chat_id,
                json!({
                    "backend": "codex",
                    "parent_id": parent_tid,
                    "codex_provider_revision": req.carrier.codex_provider_revision,
                    "codex": { "thread_id": fork_tid },
                }),
            ).await;
        }

        let mut input_items = vec![json!({ "type": "text", "text": question_with_files })];
        if !req.file_ids.is_empty() {
            let files = self.store.list_files(&req.session_id).unwrap_or_default();
            for fid in &req.file_ids {
                if let Some(f) = files.iter().find(|f| &f.id == fid) {
                    if f.mime_type.starts_with("image/") {
                        if let Some(path) = f.path.as_deref().filter(|p| !p.trim().is_empty()) {
                            input_items.push(json!({ "type": "localImage", "path": path }));
                        }
                    }
                }
            }
        }

        let mut turn_overrides = json!({});
        if let Some(ref m) = req.carrier.model {
            turn_overrides["model"] = json!(m);
        }
        if let Some(ref e) = req.carrier.effort {
            turn_overrides["effort"] = json!(e);
        }
        if let Some(model) = &custom {
            model.apply_turn(turn_overrides.as_object_mut().unwrap());
        } else if let Some(ref st) = req.carrier.service_tier {
            turn_overrides["serviceTier"] = json!(st);
        }

        let mut notif_rx = sup.subscribe_notifications();
        let handle = sup
            .start_turn(&fork_tid, input_items, turn_overrides)
            .await
            .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, format!("Codex side chat failed to start turn: {e}")))?;

        let mut final_parts: Vec<String> = Vec::new();
        let mut streamed_text = String::new();
        let mut failed_err: Option<String> = None;
        let mut timed_out = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(SIDE_CHAT_TIMEOUT_SECS);
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                let _ = sup.interrupt_turn(&fork_tid, &handle.turn_id).await;
                timed_out = true;
                break;
            }
            match tokio::time::timeout(rem, notif_rx.recv()).await {
                Ok(Ok(n)) => {
                    let n_tid = n.params.get("threadId").and_then(Value::as_str).unwrap_or("");
                    if !n_tid.is_empty() && n_tid != fork_tid {
                        continue;
                    }
                    match n.method.as_str() {
                        "item/agentMessage/delta" => {
                            if let Some(delta) = n.params.get("delta").and_then(Value::as_str) {
                                streamed_text.push_str(delta);
                            }
                        }
                        "item/started" | "item/completed" => {
                            let done = n.method == "item/completed";
                            if let Some(item) = n.params.get("item") {
                                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                                if item_type == "agentMessage" && done {
                                    let phase = item.get("phase").and_then(Value::as_str).unwrap_or("");
                                    let txt = item.get("text").and_then(Value::as_str).unwrap_or("").trim();
                                    if phase == "commentary" {
                                        if !txt.is_empty() {
                                            (req.on_step)(json!({
                                                "id": item.get("id").and_then(Value::as_str).unwrap_or("msg"),
                                                "kind": "message",
                                                "status": "completed",
                                                "title": txt.chars().take(1000).collect::<String>(),
                                            }));
                                        }
                                    } else if !txt.is_empty() {
                                        final_parts.push(txt.to_string());
                                    }
                                } else if let Some(step) = codex_side_step(item, done) {
                                    (req.on_step)(step);
                                }
                            }
                        }
                        "turn/completed" | "turn/failed" => {
                            if n.method == "turn/failed"
                                || n.params.pointer("/turn/status").and_then(Value::as_str) == Some("failed")
                            {
                                let msg = n
                                    .params
                                    .pointer("/turn/error/message")
                                    .or_else(|| n.params.get("message"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("Codex side chat failed.");
                                failed_err = Some(msg.to_string());
                            }
                            break;
                        }
                        _ => {}
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Err(_) => {
                    let _ = sup.interrupt_turn(&fork_tid, &handle.turn_id).await;
                    timed_out = true;
                    break;
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    failed_err = Some("Codex side chat disconnected before completing.".into());
                    break;
                }
            }
        }
        sup.release_turn(&fork_tid);
        sup.close().await;

        if timed_out {
            return Err((StatusCode::GATEWAY_TIMEOUT, "Codex side chat timed out.".into()));
        }
        if let Some(err) = failed_err {
            return Err((StatusCode::SERVICE_UNAVAILABLE, err));
        }
        let answer = if !final_parts.is_empty() {
            final_parts.join("\n\n")
        } else {
            streamed_text.trim().to_string()
        };
        if answer.trim().is_empty() {
            return Err((StatusCode::SERVICE_UNAVAILABLE, "Codex did not return a side answer.".into()));
        }
        Ok(SideChatAnswer {
            answer,
            context_note: "Native Codex context from when Side chat started, including tool results. Clear Side chat to use the latest main context.".into(),
            provider_turn_id: (!handle.turn_id.trim().is_empty()).then_some(handle.turn_id),
        })
    }

    async fn execute_claude_side_chat(
        self: &Arc<Self>,
        session: &Session,
        req: SideChatDispatch,
        wrapped: &str,
        edit: bool,
    ) -> Result<SideChatAnswer, (StatusCode, String)> {
        let parent_id = provider_session_id_for(session, "claude_session_id").ok_or_else(|| {
            (StatusCode::CONFLICT, "The native conversation has not started yet".into())
        })?;
        let cwd = resolved_session_cwd(session)?;
        let claude_bin = resolve_provider_binary(Backend::Claude).ok_or_else(|| {
            (StatusCode::SERVICE_UNAVAILABLE, "Claude Code CLI is not installed or not on PATH.".into())
        })?;
        let copy_id = Uuid::new_v4().hyphenated().to_string();
        let mut env = build_scrubbed_env(std::env::vars());
        if let Ok(tok) = std::env::var("CLAUDE_CODE_OAUTH_TOKEN") {
            if !tok.trim().is_empty() {
                env.insert("CLAUDE_CODE_OAUTH_TOKEN".into(), tok);
            }
        }
        let mut args = vec![
            "-p".to_string(),
            "--output-format".into(),
            "stream-json".into(),
            "--verbose".into(),
            "--resume".into(),
            parent_id,
            "--fork-session".into(),
            "--session-id".into(),
            copy_id.clone(),
            "--no-session-persistence".into(),
        ];
        if edit {
            let mode = crate::claude_runner::resolve_claude_permission_mode(session);
            if mode != "bypassPermissions" {
                return Err((StatusCode::CONFLICT, "This edit needs approval in the main chat.".into()));
            }
            args.extend(["--permission-mode".into(), mode.into()]);
        } else {
            args.extend(["--tools".into(), "Read".into(), "--allowedTools".into(), "Read".into(), "--permission-mode".into(), "dontAsk".into()]);
        }
        if let Some(ref m) = req.carrier.model {
            args.extend(["--model".into(), m.clone()]);
        }
        if let Some(ref e) = req.carrier.effort {
            args.extend(["--effort".into(), e.clone()]);
        }

        struct ClaudeSideGuard {
            pid: Arc<AtomicU32>,
            session_env_dir: Option<PathBuf>,
            cleaned: Arc<AtomicBool>,
        }
        impl Drop for ClaudeSideGuard {
            fn drop(&mut self) {
                if self.cleaned.swap(true, Ordering::AcqRel) {
                    return;
                }
                let pid = self.pid.swap(0, Ordering::AcqRel);
                #[cfg(unix)]
                if pid > 0 {
                    let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid as i32), nix::sys::signal::Signal::SIGKILL);
                    let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), nix::sys::signal::Signal::SIGKILL);
                }
                if let Some(ref d) = self.session_env_dir {
                    let _ = std::fs::remove_dir_all(d);
                }
            }
        }

        let session_env_dir = home_dir().map(|h| h.join(".claude").join("session-env").join(&copy_id));
        let pid_arc = Arc::new(AtomicU32::new(0));
        let cleaned = Arc::new(AtomicBool::new(false));
        let _guard = ClaudeSideGuard {
            pid: pid_arc.clone(),
            session_env_dir: session_env_dir.clone(),
            cleaned: cleaned.clone(),
        };

        let mut cmd = Command::new(&claude_bin);
        cmd.args(&args)
            .current_dir(&cwd)
            .env_clear()
            .envs(&env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd.spawn().map_err(|e| {
            (StatusCode::SERVICE_UNAVAILABLE, format!("Failed to start Claude side chat: {e}"))
        })?;
        if let Some(p) = child.id() {
            pid_arc.store(p, Ordering::Release);
        }
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(wrapped.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
        let stdout = child.stdout.take().ok_or_else(|| {
            (StatusCode::SERVICE_UNAVAILABLE, "Claude side chat stdout unavailable.".into())
        })?;

        let mut reader = BufReader::with_capacity(64 * 1024, stdout).lines();
        let mut norm = ClaudeStreamNormalizer::default();
        let mut text_step_idx = 0usize;
        let mut timed_out = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(SIDE_CHAT_TIMEOUT_SECS);
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                timed_out = true;
                break;
            }
            let line = match tokio::time::timeout(rem, reader.next_line()).await {
                Ok(Ok(Some(line))) => line,
                Ok(Ok(None)) | Ok(Err(_)) => break,
                Err(_) => {
                    timed_out = true;
                    break;
                }
            };
            let evs = norm.normalize_line(&req.session_id, &req.request_id, &line);
            for ev in evs {
                match ev.event_type.as_str() {
                    "reasoning_summary" if ev.phase.as_deref() == Some("commentary") => {
                        if let Some(t) = ev.text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                            text_step_idx += 1;
                            (req.on_step)(json!({
                                "id": format!("text-{text_step_idx}"),
                                "kind": "message",
                                "status": "completed",
                                "title": t.chars().take(1000).collect::<String>(),
                            }));
                        }
                    }
                    "tool_started" => {
                        let tid = ev.tool_id.clone().unwrap_or_default();
                        let title = ev.tool_name.clone().unwrap_or_else(|| "Read".into());
                        (req.on_step)(json!({ "id": tid, "kind": "tool", "status": "running", "title": title }));
                    }
                    "tool_finished" => {
                        let tid = ev.tool_id.clone().unwrap_or_default();
                        let title = ev.tool.as_ref().and_then(|t| t.get("name")).and_then(Value::as_str).unwrap_or("Read");
                        let failed = ev.is_error == Some(true) || ev.exit_code.unwrap_or(0) != 0;
                        let mut step = json!({
                            "id": tid,
                            "kind": "tool",
                            "status": if failed { "failed" } else { "completed" },
                            "title": title,
                        });
                        if let Some(out) = ev.output.as_deref().filter(|s| !s.is_empty()) {
                            let tail: String = out.chars().rev().take(2000).collect::<Vec<_>>().into_iter().rev().collect();
                            step["output"] = json!(tail);
                        }
                        (req.on_step)(step);
                    }
                    _ => {}
                }
            }
            if norm.terminal_result_received {
                break;
            }
        }

        let pid_now = pid_arc.swap(0, Ordering::AcqRel);
        if tokio::time::timeout(Duration::from_secs(2), child.wait()).await.is_err() {
            if pid_now > 0 {
                let _ = terminate_process_tree(pid_now, 500).await;
            } else {
                let _ = child.kill().await;
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        }
        if let Some(ref d) = session_env_dir {
            let _ = std::fs::remove_dir_all(d);
        }
        cleaned.store(true, Ordering::Release);

        if timed_out {
            return Err((StatusCode::GATEWAY_TIMEOUT, "Claude side chat timed out.".into()));
        }
        if let Some(err) = norm.result_error {
            return Err((StatusCode::SERVICE_UNAVAILABLE, err));
        }
        if norm.final_text.trim().is_empty() {
            return Err((StatusCode::SERVICE_UNAVAILABLE, "Claude did not return a side answer.".into()));
        }
        Ok(SideChatAnswer {
            answer: norm.final_text.trim().to_string(),
            context_note: "The chat's Claude conversation from when the message was sent.".into(),
            provider_turn_id: None,
        })
    }

    async fn execute_cursor_side_chat(
        self: &Arc<Self>,
        session: &Session,
        req: SideChatDispatch,
        wrapped: &str,
        edit: bool,
    ) -> Result<SideChatAnswer, (StatusCode, String)> {
        let parent_id = provider_session_id_for(session, "cursor_session_id").ok_or_else(|| {
            (StatusCode::CONFLICT, "The native conversation has not started yet".into())
        })?;
        let cwd = resolved_session_cwd(session)?;
        let cwd_str = cwd.to_string_lossy().to_string();
        let config_root = cursor_config_root().ok_or_else(|| {
            (StatusCode::SERVICE_UNAVAILABLE, "Could not resolve Cursor config directory.".into())
        })?;
        let cursor_bin = resolve_provider_binary(Backend::Cursor).ok_or_else(|| {
            (StatusCode::SERVICE_UNAVAILABLE, "Cursor CLI is not installed or not on PATH.".into())
        })?;
        let copy_id = Uuid::new_v4().hyphenated().to_string();
        let source_cwd = session
            .extra
            .get("cursor_session_cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        // load-bearing: record before creating copy so crash recovery cleans up if interrupted.
        self.record_copy("cursor", &copy_id, &cwd_str);

        struct CursorSideGuard {
            pid: Arc<AtomicU32>,
            copy_dir: PathBuf,
            transcript_dirs: Vec<PathBuf>,
            svc: Arc<SideChatService>,
            copy_id: String,
            cleaned: Arc<AtomicBool>,
        }
        impl Drop for CursorSideGuard {
            fn drop(&mut self) {
                if self.cleaned.swap(true, Ordering::AcqRel) {
                    return;
                }
                let pid = self.pid.swap(0, Ordering::AcqRel);
                #[cfg(unix)]
                if pid > 0 {
                    let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid as i32), nix::sys::signal::Signal::SIGKILL);
                    let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), nix::sys::signal::Signal::SIGKILL);
                }
                let _ = std::fs::remove_dir_all(&self.copy_dir);
                for dir in &self.transcript_dirs {
                    let _ = std::fs::remove_dir_all(dir);
                }
                self.svc.forget_copy("cursor", &self.copy_id);
            }
        }

        let copy_dir = cursor_session_dir(&config_root, &cwd_str, &copy_id);
        let mut transcript_dirs = vec![config_root.join("agent-transcripts").join(&copy_id)];
        if let Some(data_root) = cursor_data_root() {
            let project_transcript = cursor_transcript_dir(&data_root, &cwd_str, &copy_id);
            if !transcript_dirs.contains(&project_transcript) {
                transcript_dirs.push(project_transcript);
            }
        }
        let pid_arc = Arc::new(AtomicU32::new(0));
        let cleaned = Arc::new(AtomicBool::new(false));
        let _guard = CursorSideGuard {
            pid: pid_arc.clone(),
            copy_dir: copy_dir.clone(),
            transcript_dirs: transcript_dirs.clone(),
            svc: Arc::clone(self),
            copy_id: copy_id.clone(),
            cleaned: cleaned.clone(),
        };

        let root_c = config_root.clone();
        let parent_c = parent_id.clone();
        let copy_c = copy_id.clone();
        let cwd_c = cwd_str.clone();
        tokio::task::spawn_blocking(move || {
            copy_cursor_session(&root_c, &parent_c, &copy_c, &cwd_c, source_cwd.as_deref(), None)
        })
        .await
        .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "Failed to copy Cursor session.".into()))?
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, format!("Failed to copy Cursor session: {e}")))?;

        let state_dir = default_state_dir(&self.store);
        let mut env = build_cursor_subprocess_env(std::env::vars(), &state_dir);
        let mut secret_token: Option<String> = None;
        if let Some(install) = crate::hub_provider_auth::hub_provider_install() {
            env = tokio::task::spawn_blocking(move || {
                crate::hub_provider_auth::apply_cursor_hub_env(&install, &mut env).map(|()| env)
            })
            .await
            .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, crate::hub_provider_auth::FAILURE.into()))?
            .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
            secret_token = env.get("CURSOR_AUTH_TOKEN").cloned().filter(|s| !s.is_empty());
        }
        let redact = |text: &str| -> String {
            match secret_token.as_deref() {
                Some(tok) if !tok.is_empty() => text.replace(tok, "[REDACTED]"),
                _ => text.to_string(),
            }
        };

        let mut args = vec![
            "-p".to_string(),
            "--output-format".into(),
            "stream-json".into(),
            "--resume".into(),
            copy_id.clone(),
        ];
        if edit {
            args.extend(crate::cursor_runner::cursor_permission_flags(crate::providers::resolve_permission_mode(session)));
        } else {
            args.extend(["--trust".into(), "--mode".into(), "ask".into()]);
        }
        if let Some(ref m) = req.carrier.model {
            args.extend(["--model".into(), m.clone()]);
        }

        let mut cmd = Command::new(&cursor_bin);
        cmd.args(&args)
            .current_dir(&cwd)
            .env_clear()
            .envs(&env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd.spawn().map_err(|e| {
            (StatusCode::SERVICE_UNAVAILABLE, format!("Failed to start Cursor side chat: {e}"))
        })?;
        if let Some(p) = child.id() {
            pid_arc.store(p, Ordering::Release);
        }
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(wrapped.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
        let stdout = child.stdout.take().ok_or_else(|| {
            (StatusCode::SERVICE_UNAVAILABLE, "Cursor side chat stdout unavailable.".into())
        })?;
        let stderr_task = child.stderr.take().map(|stderr| {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let _ = stderr.take(4096).read_to_end(&mut buf).await;
                String::from_utf8_lossy(&buf).trim().to_string()
            })
        });

        let mut reader = BufReader::with_capacity(64 * 1024, stdout).lines();
        let mut norm = CursorStreamNormalizer::default();
        let mut pending_assistant_parts: Vec<String> = Vec::new();
        let mut open_tools: HashMap<String, (String, String)> = HashMap::new();
        let mut text_step_idx = 0usize;
        let mut thinking_step_idx = 0usize;
        let mut final_result: Option<String> = None;
        let mut result_error: Option<String> = None;
        let mut timed_out = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(SIDE_CHAT_TIMEOUT_SECS);
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                timed_out = true;
                break;
            }
            let next_line = match tokio::time::timeout(rem, reader.next_line()).await {
                Ok(Ok(Some(line))) => line,
                Ok(Ok(None)) | Ok(Err(_)) => break,
                Err(_) => {
                    timed_out = true;
                    break;
                }
            };
            let trimmed = next_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut done = false;
            match norm.normalize_line(&req.session_id, &req.request_id, trimmed) {
                Ok(evs) => {
                    for ev in evs {
                        match ev.event_type.as_str() {
                            "reasoning_summary" => {
                                if let Some(t) = ev.text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                    thinking_step_idx += 1;
                                    (req.on_step)(json!({
                                        "id": format!("thinking-{thinking_step_idx}"),
                                        "kind": "message",
                                        "status": "completed",
                                        "title": redact(t).chars().take(1000).collect::<String>(),
                                    }));
                                }
                            }
                            "assistant_text" => {
                                if let Some(t) = ev.text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                    pending_assistant_parts.push(redact(t));
                                }
                            }
                            "tool_started" => {
                                for part in pending_assistant_parts.drain(..) {
                                    text_step_idx += 1;
                                    (req.on_step)(json!({
                                        "id": format!("text-{text_step_idx}"),
                                        "kind": "message",
                                        "status": "completed",
                                        "title": part.chars().take(1000).collect::<String>(),
                                    }));
                                }
                                let tid = ev.tool_id.clone().unwrap_or_default();
                                let raw_name = ev.tool_name.as_deref().unwrap_or("tool");
                                let (kind, title) = cursor_side_step_descriptor(raw_name, ev.tool_input.as_ref());
                                let title = redact(&title);
                                if !tid.is_empty() {
                                    open_tools.insert(tid.clone(), (kind.clone(), title.clone()));
                                }
                                (req.on_step)(json!({
                                    "id": tid,
                                    "kind": kind,
                                    "status": "running",
                                    "title": title,
                                }));
                            }
                            "tool_finished" => {
                                for part in pending_assistant_parts.drain(..) {
                                    text_step_idx += 1;
                                    (req.on_step)(json!({
                                        "id": format!("text-{text_step_idx}"),
                                        "kind": "message",
                                        "status": "completed",
                                        "title": part.chars().take(1000).collect::<String>(),
                                    }));
                                }
                                let tid = ev.tool_id.clone().unwrap_or_default();
                                let (kind, title) = open_tools.remove(&tid).unwrap_or_else(|| {
                                    let raw_name = ev.tool_name.as_deref().unwrap_or("tool");
                                    let input = ev.tool.as_ref().and_then(|t| t.get("input"));
                                    let (k, t) = cursor_side_step_descriptor(raw_name, input);
                                    (k, redact(&t))
                                });
                                let failed = ev.is_error == Some(true) || ev.exit_code.unwrap_or(0) != 0;
                                let mut step = json!({
                                    "id": tid,
                                    "kind": kind,
                                    "status": if failed { "failed" } else { "completed" },
                                    "title": title,
                                });
                                if let Some(out) = ev.output.as_deref().filter(|s| !s.is_empty()) {
                                    let clean = redact(out);
                                    let tail: String = clean.chars().rev().take(2000).collect::<Vec<_>>().into_iter().rev().collect();
                                    step["output"] = json!(tail);
                                }
                                (req.on_step)(step);
                            }
                            "error" => {
                                if let Some(msg) = ev.message.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                    result_error = Some(redact(msg));
                                }
                            }
                            // load-bearing: CursorStreamNormalizer emits "turn_finished" (not "result")
                            // when Cursor CLI writes {"type":"result",...}. Breaking here avoids waiting
                            // on a Cursor CLI process that stays open after its terminal result line.
                            "turn_finished" => {
                                done = true;
                                if ev.is_error == Some(true) {
                                    let msg = ev
                                        .result_text
                                        .or(ev.message)
                                        .or_else(|| norm.result_error.clone())
                                        .unwrap_or_else(|| "Cursor side chat failed.".into());
                                    result_error = Some(redact(&msg));
                                } else if !pending_assistant_parts.is_empty() {
                                    final_result = Some(pending_assistant_parts.join("\n\n"));
                                } else if let Some(rt) = ev.result_text.filter(|s| !s.trim().is_empty()) {
                                    final_result = Some(redact(&rt));
                                }
                            }
                            _ => {}
                        }
                    }
                    if norm.terminal_result_received {
                        done = true;
                    }
                }
                Err(_) => {
                    // Forward-compatibility: tolerate a Cursor CLI terminal result whose auxiliary
                    // fields differ from CursorStreamNormalizer's strict schema.
                    if let Ok(payload) = serde_json::from_str::<Value>(trimmed) {
                        if payload.get("type").and_then(Value::as_str) == Some("result") {
                            done = true;
                            if payload.get("is_error").and_then(Value::as_bool) == Some(false) {
                                if !pending_assistant_parts.is_empty() {
                                    final_result = Some(pending_assistant_parts.join("\n\n"));
                                } else if let Some(rt) = payload.get("result").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                                    final_result = Some(redact(rt));
                                }
                            } else {
                                let msg = payload
                                    .get("result")
                                    .or_else(|| payload.get("message"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("Cursor side chat failed.");
                                result_error = Some(redact(msg));
                            }
                        }
                    }
                }
            }
            if done {
                break;
            }
        }

        let pid_now = pid_arc.swap(0, Ordering::AcqRel);
        let exit_status = match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
            Ok(Ok(st)) => Some(st),
            _ => {
                if pid_now > 0 {
                    let _ = terminate_process_tree(pid_now, 500).await;
                } else {
                    let _ = child.kill().await;
                }
                tokio::time::timeout(Duration::from_secs(2), child.wait())
                    .await
                    .ok()
                    .and_then(Result::ok)
            }
        };
        let stderr_tail = match stderr_task {
            Some(task) => tokio::time::timeout(Duration::from_millis(250), task)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default(),
            None => String::new(),
        };
        let _ = std::fs::remove_dir_all(&copy_dir);
        for dir in &transcript_dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
        self.forget_copy("cursor", &copy_id);
        cleaned.store(true, Ordering::Release);

        if timed_out {
            return Err((StatusCode::GATEWAY_TIMEOUT, "Cursor side chat timed out.".into()));
        }
        if let Some(err) = result_error.or(norm.result_error) {
            return Err((StatusCode::SERVICE_UNAVAILABLE, redact(&err)));
        }
        let answer = final_result
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| pending_assistant_parts.join("\n\n"));
        if answer.trim().is_empty() {
            let stderr_excerpt: String = redact(&stderr_tail).chars().take(400).collect();
            tracing::warn!(
                session_id = %req.session_id,
                request_id = %req.request_id,
                exit_code = ?exit_status.and_then(|s| s.code()),
                stderr_excerpt = %stderr_excerpt,
                "Cursor side chat produced no answer"
            );
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "The provider did not answer in a copy of this chat".into(),
            ));
        }
        Ok(SideChatAnswer {
            answer: answer.trim().to_string(),
            context_note: "The chat's Cursor conversation from when the message was sent.".into(),
            provider_turn_id: None,
        })
    }
}

fn cursor_side_step_descriptor(tool_name: &str, args: Option<&Value>) -> (String, String) {
    let args_map = args.and_then(Value::as_object);
    let leaf = tool_name.trim();
    let leaf = if leaf.is_empty() { "tool" } else { leaf };
    let lower = leaf.to_ascii_lowercase();
    let pick = |keys: &[&str]| -> String {
        args_map
            .and_then(|m| {
                keys.iter().find_map(|k| {
                    m.get(*k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                })
            })
            .unwrap_or_default()
    };
    let path = pick(&["path", "file_path", "target_file"]);
    let (kind, title) = match lower.as_str() {
        "shell" | "bash" | "exec" | "terminal" => {
            let cmd = pick(&["command"]);
            let desc = pick(&["description"]);
            let t = if !desc.is_empty() && !cmd.is_empty() && desc != cmd {
                format!("{desc}\n$ {cmd}")
            } else if !cmd.is_empty() {
                cmd
            } else if !desc.is_empty() {
                desc
            } else {
                leaf.to_string()
            };
            ("command", t)
        }
        "edit" | "write" | "delete" | "strreplace" | "applypatch" | "notebookedit" => {
            ("file_change", if path.is_empty() { leaf.to_string() } else { path })
        }
        "websearch" | "webfetch" => {
            let target = pick(&["query", "searchTerm", "search_term", "url"]);
            ("web_search", if target.is_empty() { leaf.to_string() } else { target })
        }
        "read" => ("tool", if path.is_empty() { "Read".into() } else { format!("Read {path}") }),
        "grep" | "ripgrep" | "semsearch" => {
            let pattern = pick(&["pattern", "query"]);
            let detail = match (!pattern.is_empty(), !path.is_empty()) {
                (true, true) => format!("{pattern} in {path}"),
                (true, false) => pattern,
                (false, true) => path,
                (false, false) => String::new(),
            };
            ("tool", if detail.is_empty() { "Search".into() } else { format!("Search {detail}") })
        }
        "glob" | "ls" | "listdir" => {
            let label = if lower == "glob" { "Glob" } else { "List" };
            let target = pick(&["globPattern", "glob_pattern", "path", "file_path", "target_file", "targetDirectory", "target_directory"]);
            ("tool", if target.is_empty() { label.into() } else { format!("{label} {target}") })
        }
        _ => {
            let detail = pick(&["description", "path", "file_path", "command", "query", "url", "pattern", "name"]);
            let t = if !detail.is_empty() && detail != leaf {
                format!("{leaf}: {detail}")
            } else if !detail.is_empty() {
                detail
            } else {
                leaf.to_string()
            };
            ("tool", t)
        }
    };
    (kind.to_string(), title.chars().take(1000).collect())
}

fn codex_side_step(item: &Value, done: bool) -> Option<Value> {
    let item_type = item.get("type").and_then(Value::as_str)?;
    let (kind, title) = match item_type {
        "commandExecution" => ("command", item.get("command").and_then(Value::as_str).unwrap_or("").to_string()),
        "fileChange" => {
            let paths = item
                .get("changes")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|c| c.get("path").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            ("file_change", paths)
        }
        "mcpToolCall" | "dynamicToolCall" => {
            let srv = item
                .get("server")
                .or_else(|| item.get("namespace"))
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let tool = item.get("tool").and_then(Value::as_str).unwrap_or("tool");
            ("tool", format!("{srv}/{tool}"))
        }
        "webSearch" => ("web_search", item.get("query").and_then(Value::as_str).unwrap_or("").to_string()),
        _ => return None,
    };
    let status_raw = item.get("status").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    let failed = matches!(status_raw.as_str(), "failed" | "declined" | "cancelled" | "canceled" | "errored")
        || item.get("exitCode").and_then(Value::as_i64).is_some_and(|c| c != 0);
    let mut step = json!({
        "id": item.get("id").and_then(Value::as_str).unwrap_or(""),
        "kind": kind,
        "title": title.chars().take(1000).collect::<String>(),
        "status": if !done { "running" } else if failed { "failed" } else { "completed" },
    });
    if done && item_type == "commandExecution" {
        if let Some(out) = item.get("aggregatedOutput").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let tail: String = out.chars().rev().take(1000).collect::<Vec<_>>().into_iter().rev().collect();
            step["output"] = json!(tail);
        }
    }
    Some(step)
}

impl SideChatService {
    pub async fn snapshot(&self, owner: &str, session_id: &str) -> Result<SideChatState, (StatusCode, String)> {
        let lock = self.key_lock(owner, session_id);
        let _g = lock.lock().await;
        Ok(self.to_public_state(&self.load_doc(owner, session_id)?))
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
                return Ok(self.to_public_state(&doc));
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
            (self.to_public_state(&doc), doc.revision, history)
        };
        self.emit_updated(&session.id, rev);

        let svc = Arc::clone(self);
        let key = (owner.clone(), session.id.clone(), request_id.clone());
        let sid = session.id.clone();
        let sc_id = side_chat_id.clone();
        let req_id = request_id.clone();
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
            let res = svc
                .dispatch_execution(
                    SideChatTarget::Composer(&owner),
                    SideChatDispatch {
                        session_id: sid.clone(), side_chat_id: sc_id.clone(), request_id: req_id.clone(),
                        question: stored_q, file_ids: dedup_files, history, carrier, on_step,
                    },
                )
                .await;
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
            upsert_step(&mut ex.steps, step);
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
                Err((st, msg)) => {
                    tracing::warn!(
                        session_id = %session_id,
                        request_id = %request_id,
                        status = st.as_u16(),
                        reason = %msg,
                        "side chat exchange failed"
                    );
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
            (self.to_public_state(&doc), doc.revision)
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
                    (self.to_public_state(&doc), Some(doc.revision))
                } else {
                    if let Some(t) = self.tasks.lock().remove(&(owner.to_string(), session_id.to_string(), request_id.to_string())) { t.abort(); }
                    (self.to_public_state(&doc), None)
                }
            } else {
                if let Some(t) = self.tasks.lock().remove(&(owner.to_string(), session_id.to_string(), request_id.to_string())) { t.abort(); }
                if self.get_receipt(owner, session_id, request_id)?.is_none() {
                    let _ = self.save_doc(owner, session_id, &doc, Some((request_id, &receipt_digest("", &[]))));
                }
                (self.to_public_state(&doc), None)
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
                return Ok(self.to_public_state(&doc));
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
            (self.to_public_state(&doc), Some(doc.revision))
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
    let svc_run = Arc::clone(&svc);
    let owner_run = owner.clone();
    let handle = tokio::spawn(async move { svc_run.dispatch_execution(SideChatTarget::Composer(&owner_run), dispatch).await });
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
        svc.set_executor(Arc::new(|req: SideChatDispatch| {
            Box::pin(async move {
                (req.on_step)(json!({
                    "id": format!("step-{}", req.request_id),
                    "kind": "message",
                    "status": "completed",
                    "title": "Reading context",
                }));
                Ok(SideChatAnswer {
                    answer: format!("Real answer for {}", req.question.trim()),
                    context_note: "Native test context.".into(),
                    provider_turn_id: Some("turn_test_1".into()),
                })
            })
        }));
        let mut rx = svc.subscribe();
        let mut store_rx = store.subscribe_session(&sess.id);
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

        // Wait for async completion & verify BOTH internal and ServerStore WebSocket/EventBus broadcasts
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev["type"], "side_chat_updated");
        assert!(ev["revision"].as_u64().unwrap() >= 1);
        let ws_ev = store_rx.try_recv().unwrap();
        assert_eq!(ws_ev.event_type, "side_chat_updated");
        assert_eq!(ws_ev.session_id, sess.id);
        assert!(ws_ev.extra.get("revision").and_then(Value::as_u64).unwrap_or(0) >= 1);

        let after: Value = client.get(format!("{base}/api/sessions/{}/side-chat", sess.id)).header("x-agentsdock-token", "secret-tok").send().await.unwrap().json().await.unwrap();
        assert_eq!(after["exchanges"][0]["status"], "completed");
        assert_eq!(after["exchanges"][0]["answer"], "Real answer for Explain layout");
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

        // Verify capability advertises only composer-supported backends (no fake stub)
        let cap = capability();
        assert_eq!(cap["backends"], json!(["codex", "claude", "cursor", "gemini"]));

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

    #[tokio::test]
    async fn canvas_edit_cannot_follow_a_replacement_parent_after_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.sqlite3");
        let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), "tok".into()).unwrap());
        let parent = store.create_session(None, "parent".into(), Backend::OpenCode, None, None, None, None).unwrap();
        store.record_provider_session_id(&parent.id, Backend::OpenCode, "ses_first").unwrap();
        let parent = store.get_session(&parent.id).unwrap().unwrap();
        let svc = Arc::new(SideChatService::from_store(store.clone()).unwrap());
        let req = SideChatDispatch {
            session_id: parent.id.clone(), side_chat_id: "thread".into(), request_id: "edit".into(),
            question: "edit".into(), history: Vec::new(), file_ids: Vec::new(),
            carrier: carrier_descriptor_for_session(&parent, false, None, None, None),
            on_step: Arc::new(|_| panic!("must not dispatch")),
        };
        store.record_provider_session_id(&parent.id, Backend::OpenCode, "ses_second").unwrap();
        let target = SideChatTarget::Canvas { file: Path::new("report.canvas.tsx"), edit: true };
        let (status, reason) = svc.dispatch_execution(target, req).await.unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(reason.contains("conversation changed"));
    }

    #[tokio::test]
    async fn native_side_chat_rejects_unstarted_conversation_never_returns_stub() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.sqlite3");
        let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), "tok".into()).unwrap());
        let sess = store.create_session(None, "agy-unstarted".into(), Backend::Gemini, None, None, None, None).unwrap();
        let svc = Arc::new(SideChatService::new(store.clone(), &dir.path().join("side.sqlite3")).unwrap());
        let base = spawn(router_with_state(svc.clone())).await;
        let client = reqwest::Client::new();

        let init: Value = client.get(format!("{base}/api/sessions/{}/side-chat", sess.id))
            .header("x-agentsdock-token", "tok").send().await.unwrap().json().await.unwrap();
        let sc_id = init["side_chat_id"].as_str().unwrap().to_string();

        let r = client.post(format!("{base}/api/sessions/{}/side-chat", sess.id))
            .header("x-agentsdock-token", "tok")
            .json(&json!({ "request_id": "req_no_stub", "question": "Need reinstall?", "side_chat_id": sc_id }))
            .send().await.unwrap();
        assert_eq!(r.status(), StatusCode::ACCEPTED);
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;

        let snap: Value = client.get(format!("{base}/api/sessions/{}/side-chat", sess.id))
            .header("x-agentsdock-token", "tok").send().await.unwrap().json().await.unwrap();
        assert_eq!(snap["exchanges"][0]["status"], "failed");
        assert_eq!(snap["exchanges"][0]["error"], "side_question_http_409");
        assert!(snap["exchanges"][0].get("answer").is_none());
    }
}
