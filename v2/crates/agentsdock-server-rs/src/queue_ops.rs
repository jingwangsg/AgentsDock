use crate::store::ServerStore;
use crate::surfaces_folders::{
    atomic_write_json, check_auth, default_state_dir, json_error, sanitize_segment,
};
use agentsdock_core::features::reorder_queued_turns;
use agentsdock_proto::{Backend, ChatReference, Event, QueuedTurn, Session, TeamReference};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use uuid::Uuid;

pub const DEFAULT_STOP_TIMEOUT_SECS: u64 = 90;
const RUN_NOW_CACHE_TTL_SECS: u64 = 60;
const CHAT_REFERENCE_ROUTES_START: &str = "\n\n[AgentsDock chat reference routes]\n";
const CHAT_REFERENCE_ROUTES_END: &str = "\n[/AgentsDock chat reference routes]";

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct TurnRequest {
    #[serde(default)] pub prompt: String, #[serde(default)] pub backend: Option<Backend>,
    #[serde(default)] pub model: Option<String>, #[serde(default)] pub effort: Option<String>,
    #[serde(default)] pub file_ids: Vec<String>, #[serde(default)] pub skill_selection: Option<Value>,
    #[serde(default)] pub display_prompt: Option<String>, #[serde(default)] pub purpose: Option<String>,
    #[serde(default)] pub client_request_id: Option<String>, #[serde(default)] pub client_capabilities: Vec<String>,
    #[serde(default)] pub chat_references: Vec<ChatReference>, #[serde(default)] pub team_references: Vec<TeamReference>,
    #[serde(default)] pub shared_chat_id: Option<String>, #[serde(default)] pub job_id: Option<String>,
    #[serde(default)] pub digest_job_id: Option<String>, #[serde(default)] pub mode: Option<String>,
    #[serde(flatten)] pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnReceipt { pub status_code: u16, pub body: Value }

#[derive(Debug, Clone)]
pub enum ForceSendError { DeliveryUncertain(String), NotRetryable(String) }

pub type TurnLauncher = Arc<dyn Fn(Arc<ServerStore>, Session, String, String) + Send + Sync>;
pub type SteerHook = Arc<dyn Fn(&str, &QueuedTurn) -> Result<Value, ForceSendError> + Send + Sync>;

pub struct QueueCoordinator {
    store: Arc<ServerStore>,
    state_dir: PathBuf,
    admission_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    stop_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    stop_fences: Mutex<HashSet<String>>,
    queues: Mutex<HashMap<String, Vec<QueuedTurn>>>,
    receipts: Mutex<HashMap<(String, String), TurnReceipt>>,
    in_flight_run_now: Mutex<HashMap<String, (String, Arc<Notify>)>>,
    recent_run_now: Mutex<HashMap<(String, String), (Instant, TurnReceipt)>>,
    mailbox: RwLock<Option<Arc<crate::mailbox_cross_chat::CrossChatMailbox>>>,
    cross_server_mail: RwLock<Option<Arc<crate::cross_server_mail::CrossServerMailService>>>,
    provider_shared: RwLock<Option<Arc<crate::provider_shared::ProviderSharedState>>>,
    custom_launcher: Option<TurnLauncher>,
    steer_hook: Mutex<Option<SteerHook>>,
    stop_timeout: Duration,
}

impl QueueCoordinator {
    pub fn new(store: Arc<ServerStore>, state_dir: PathBuf) -> Self {
        Self {
            store, state_dir,
            admission_locks: Mutex::new(HashMap::new()), stop_locks: Mutex::new(HashMap::new()),
            stop_fences: Mutex::new(HashSet::new()), queues: Mutex::new(HashMap::new()),
            receipts: Mutex::new(HashMap::new()),
            in_flight_run_now: Mutex::new(HashMap::new()),
            recent_run_now: Mutex::new(HashMap::new()),
            mailbox: RwLock::new(None),
            cross_server_mail: RwLock::new(None),
            provider_shared: RwLock::new(None),
            custom_launcher: None, steer_hook: Mutex::new(None),
            stop_timeout: Duration::from_secs(DEFAULT_STOP_TIMEOUT_SECS),
        }
    }

    pub fn from_store(store: Arc<ServerStore>) -> Self { let sd = default_state_dir(&store); Self::new(store, sd) }
    pub fn with_launcher(mut self, launcher: TurnLauncher) -> Self { self.custom_launcher = Some(launcher); self }
    pub fn with_stop_timeout(mut self, timeout: Duration) -> Self { self.stop_timeout = timeout; self }
    pub fn set_steer_hook(&self, hook: Option<SteerHook>) { *self.steer_hook.lock() = hook; }
    pub fn set_mailbox(&self, mailbox: Arc<crate::mailbox_cross_chat::CrossChatMailbox>) {
        *self.mailbox.write() = Some(mailbox);
    }
    pub fn set_cross_server_mail(&self, cs: Arc<crate::cross_server_mail::CrossServerMailService>) {
        *self.cross_server_mail.write() = Some(cs);
    }
    pub fn set_provider_shared(&self, shared: Arc<crate::provider_shared::ProviderSharedState>) {
        *self.provider_shared.write() = Some(shared);
    }

    pub(crate) fn admission_lock(&self, sid: &str) -> Result<Arc<AsyncMutex<()>>, (StatusCode, Value)> {
        self.load_queue(sid).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Value::String(e.to_string())))?;
        Ok(self.admission_locks.lock().entry(sid.to_string()).or_insert_with(|| Arc::new(AsyncMutex::new(()))).clone())
    }
    fn stop_lock(&self, sid: &str) -> Arc<AsyncMutex<()>> {
        self.stop_locks.lock().entry(sid.to_string()).or_insert_with(|| Arc::new(AsyncMutex::new(()))).clone()
    }
    fn persist_queue(&self, sid: &str, items: &[QueuedTurn]) {
        self.store.set_session_queued_count(sid, items.len());
        let path = self.state_dir.join("queues").join(format!("{}.json", sanitize_segment(sid)));
        // An empty file takes precedence over an older imported SQLite queue on restart.
        if let Err(error) = atomic_write_json(&path, &items) {
            tracing::warn!(%sid, %error, "Could not persist the turn queue");
        }
    }

    pub fn list_queue(&self, session_id: &str) -> Vec<QueuedTurn> {
        self.queue_snapshot(session_id).unwrap_or_default()
    }

    pub(crate) fn queue_snapshot(&self, session_id: &str) -> anyhow::Result<Vec<QueuedTurn>> {
        self.load_queue(session_id)?;
        Ok(self.queues.lock().get(session_id).cloned().unwrap_or_default())
    }

    fn load_queue(&self, sid: &str) -> anyhow::Result<()> {
        let mut queues = self.queues.lock();
        if queues.contains_key(sid) { return Ok(()); }
        let path = self.state_dir.join("queues").join(format!("{}.json", sanitize_segment(sid)));
        let (mut rows, imported): (Vec<QueuedTurn>, _) = match std::fs::read(path) {
            Ok(bytes) => (serde_json::from_slice(&bytes)?, false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let rows = self.store.list_imported_queue(sid)?;
                if rows.is_empty() { return Ok(()); }
                (rows, true)
            }
            Err(e) => return Err(e.into()),
        };
        anyhow::ensure!(rows.iter().all(|r| r.session_id == sid && !r.id.is_empty()), "invalid saved turn queue for {sid}");
        if !rows.is_empty() {
            // A crash can leave a stale snapshot after the queued turn was durably consumed.
            let consumed: HashSet<_> = self.store.load_session_events_by_types(sid, &["turn_started", "turn_unqueued", "turn_steered"])?
                .into_iter().filter_map(|e| e.queued_id).collect();
            rows.retain(|r| !consumed.contains(&r.id));
            if imported {
                // SQLite-only rows used to be displayed but never dispatched. Require an explicit Run Now.
                for row in &mut rows {
                    row.paused = Some(true);
                    if row.pause_reason.is_none() { row.pause_reason = Some("imported".into()); }
                }
            }
            renumber_positions(&mut rows);
        }
        let count = rows.len();
        queues.insert(sid.to_owned(), rows);
        drop(queues);
        self.store.set_session_queued_count(sid, count);
        Ok(())
    }

    pub(crate) fn validate_session_admissible(&self, sess: &Session) -> Result<(), (StatusCode, Value)> {
        if sess.archived { return Err((StatusCode::CONFLICT, Value::String("archived chats cannot start turns".into()))); }
        if ["_fork_initializing", "_history_import_initializing"].iter().any(|k| sess.extra.get(*k).and_then(|v| v.as_bool()).unwrap_or(false)) {
            return Err((StatusCode::CONFLICT, Value::String("session is still initializing".into())));
        }
        if ["_reconfiguring", "_server_maintenance"].iter().any(|k| sess.extra.get(*k).and_then(|v| v.as_bool()).unwrap_or(false)) {
            return Err((StatusCode::CONFLICT, Value::String("session is currently reconfiguring".into())));
        }
        Ok(())
    }

    /// Serialized per-session turn admission: coalesces duplicate `client_request_id`,
    /// enqueues with HTTP 202 when busy or stop-fenced, starts immediately with HTTP 200 when idle.
    pub async fn admit_turn(&self, session_id: &str, req: TurnRequest) -> Result<TurnReceipt, (StatusCode, Value)> {
        self.admit_turn_inner(session_id, req, true).await
    }

    async fn admit_turn_inner(
        &self,
        session_id: &str,
        req: TurnRequest,
        kick_idle_drain: bool,
    ) -> Result<TurnReceipt, (StatusCode, Value)> {
        if req.purpose.as_deref() == Some(crate::store::RESTART_RESUME_PURPOSE) {
            return Err((StatusCode::BAD_REQUEST, Value::String("Restart recovery is admitted by the original server.".into())));
        }
        let lock = self.admission_lock(session_id)?;
        let _guard = lock.lock().await;

        if let Some(ref req_id) = req.client_request_id {
            if !req_id.trim().is_empty() {
                if let Some(existing) = self.receipts.lock().get(&(session_id.to_string(), req_id.clone())).cloned() {
                    return Ok(existing);
                }
            }
        }
        let sess = self.store.get_session(session_id)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Value::String(e.to_string())))?
            .ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("session not found".into())))?;
        self.validate_session_admissible(&sess)?;
        self.validate_and_admit_chat_references(&sess, &req)?;
        if self.store.is_session_rewinding(session_id) {
            return Err((
                StatusCode::CONFLICT,
                serde_json::json!({
                    "code": "rewind_provider_busy",
                    "retry_after_seconds": 2,
                    "message": "A rewind is already in progress for this chat.",
                }),
            ));
        }

        let is_fenced = self.stop_fences.lock().contains(session_id);
        let is_running = sess.running || self.store.is_session_running(session_id);
        if req.purpose.is_none() {
            self.store.clear_scheduled_job_stop_hold(session_id);
        }
        // load-bearing: paused-after-stop items remain parked in the queue shelf and must NOT
        // trap new user messages sent while the chat is idle.
        let has_active_queue = self
            .queues
            .lock()
            .get(session_id)
            .map(|list| list.iter().any(|t| !t.paused.unwrap_or(false)))
            .unwrap_or(false);
        // load-bearing: normal messages sent while a chat is busy stay queued in FIFO order
        // across all backends (including Antigravity/Gemini). Native mid-turn steering runs
        // only when the user explicitly requests "Run now" / "插队" (`run_queued_turn_now`)
        // or passes `mode == "steer"`.
        let explicit_steer = req.mode.as_deref() == Some("steer")
            && req.purpose.is_none()
            && !req.prompt.trim_start().starts_with('/')
            && self.steer_hook.lock().is_none()
            && ((sess.backend == Backend::Gemini && crate::gemini_acp::is_gemini_session_steerable(session_id))
                || (sess.backend == Backend::Codex && is_running));
        let receipt = if is_running || is_fenced || has_active_queue {
            self.enqueue_locked(&sess, req)?
        } else {
            self.start_locked(&sess, req, None, None)?
        };
        if let Some(req_id) = receipt.body.get("client_request_id").and_then(|v| v.as_str()) {
            let mut r = self.receipts.lock();
            if r.len() >= 2048 { r.clear(); }
            r.insert((session_id.to_string(), req_id.to_string()), receipt.clone());
        }
        let queued_id_for_steer = if explicit_steer
            && receipt.status_code == StatusCode::ACCEPTED.as_u16()
        {
            receipt
                .body
                .get("queued_id")
                .and_then(|v| v.as_str())
                .filter(|qid| {
                    // Treat this item as eligible for explicit steer when it is the first unpaused row,
                    // even if paused-after-stop items are parked ahead of it.
                    self.queues
                        .lock()
                        .get(session_id)
                        .and_then(|list| list.iter().find(|t| !t.paused.unwrap_or(false)))
                        .is_some_and(|first| first.id == *qid)
                })
                .map(ToString::to_string)
        } else {
            None
        };
        let should_kick_idle_drain = kick_idle_drain
            && !is_running
            && !is_fenced
            && receipt.status_code == StatusCode::ACCEPTED.as_u16()
            && queued_id_for_steer.is_none();
        drop(_guard);
        if let Some(qid) = queued_id_for_steer {
            if let Some(coord) = self.store.queue_owner.read().upgrade() {
                let sid = session_id.to_string();
                tokio::spawn(async move {
                    let _ = coord.run_queued_turn_now_inner(&sid, &qid, true).await;
                });
            }
        } else if should_kick_idle_drain {
            // load-bearing: if an idle session already had unpaused queued rows (for example,
            // legacy queue state behind a paused row), kick drain immediately so it cannot stall.
            let _ = self.drain_next_queued_turn(session_id).await;
        }
        Ok(receipt)
    }

    fn enqueue_locked(&self, sess: &Session, req: TurnRequest) -> Result<TurnReceipt, (StatusCode, Value)> {
        let queued_id = format!("q_{}", &Uuid::new_v4().simple().to_string()[..16]);
        let req_id = req.client_request_id.clone();
        let ex_str = |k: &str| req.extra.get(k).and_then(|v| v.as_str()).map(ToString::to_string);
        let position = {
            let mut q = self.queues.lock();
            let list = q.entry(sess.id.clone()).or_default();
            let pos = (list.len() + 1) as i64;
            list.push(QueuedTurn {
                id: queued_id.clone(), session_id: sess.id.clone(), prompt: req.prompt.clone(),
                file_ids: req.file_ids.clone(), chat_references: req.chat_references.clone(),
                team_references: req.team_references.clone(), position: pos,
                mode: req.mode.clone().unwrap_or_else(|| "queue".into()), created_at: Utc::now().to_rfc3339(),
                client_request_id: req.client_request_id.clone(), backend: req.backend.or(Some(sess.backend)),
                model: req.model.clone(), effort: req.effort.clone(), display_prompt: req.display_prompt.clone(),
                purpose: req.purpose.clone(), paused: None, pause_reason: None, promoted: None,
                skill_selection: req.skill_selection.clone(), job_id: req.job_id.clone(),
                job_title: ex_str("job_title"), job_scheduled_run_at: req.extra.get("job_scheduled_run_at").and_then(|v| v.as_f64()),
                digest_job_id: req.digest_job_id.clone(), source_session_id: ex_str("source_session_id"),
                target_session_id: ex_str("target_session_id"), source_title: ex_str("source_title"),
                cross_chat_envelope_id: ex_str("cross_chat_envelope_id"), cross_chat_exchange_id: ex_str("cross_chat_exchange_id"),
                secure_peer_envelope_id: ex_str("secure_peer_envelope_id"), conversation_mode: ex_str("conversation_mode"),
                message_body: ex_str("message_body"), message_edited_by_user: None, message_revision: Some(0),
                shared_chat_id: req.shared_chat_id.clone(), extra: req.extra,
            });
            self.persist_queue(&sess.id, list);
            pos
        };

        let mut ev_extra = BTreeMap::new();
        ev_extra.insert("position".into(), serde_json::json!(position));
        if let Some(ref dp) = req.display_prompt { ev_extra.insert("display_prompt".into(), Value::String(dp.clone())); }
        let ev = self.store.append_event(&sess.id, Event {
            event_type: "turn_queued".into(), queued_id: Some(queued_id.clone()),
            backend: req.backend.or(Some(sess.backend)), prompt: Some(req.prompt), purpose: req.purpose,
            file_ids: req.file_ids, chat_references: req.chat_references, team_references: req.team_references,
            extra: ev_extra, ..Default::default()
        }, 4096).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Value::String(e.to_string())))?;

        let updated_sess = self.store.get_session(&sess.id).ok().flatten().unwrap_or_else(|| sess.clone());
        let mut body = serde_json::json!({ "session": updated_sess, "event": ev, "queued": true, "queued_id": queued_id, "position": position });
        if let Some(cid) = req_id { body.as_object_mut().unwrap().insert("client_request_id".into(), Value::String(cid)); }
        Ok(TurnReceipt { status_code: StatusCode::ACCEPTED.as_u16(), body })
    }

    pub(crate) fn mailbox(&self) -> Option<Arc<crate::mailbox_cross_chat::CrossChatMailbox>> {
        self.mailbox.read().clone()
    }

    pub(crate) fn cross_server_mail(&self) -> Option<Arc<crate::cross_server_mail::CrossServerMailService>> {
        self.cross_server_mail.read().clone()
    }

    pub(crate) fn has_any_queued_turn_or_fence(&self, session_id: &str) -> bool {
        if self.stop_fences.lock().contains(session_id)
            || self.in_flight_run_now.lock().contains_key(session_id)
        {
            return true;
        }
        let _ = self.load_queue(session_id);
        self.queues
            .lock()
            .get(session_id)
            .map(|list| !list.is_empty())
            .unwrap_or(false)
    }

    /// Validate `@Chat` references at turn admission (both immediate and queued) and grant
    /// durable routes / handover-archive permissions ONLY for user-initiated turns.
    fn validate_and_admit_chat_references(
        &self,
        sess: &Session,
        req: &TurnRequest,
    ) -> Result<(), (StatusCode, Value)> {
        if req.chat_references.is_empty() {
            return Ok(());
        }
        let is_user_turn = req.purpose.is_none()
            && req.job_id.is_none()
            && req.shared_chat_id.is_none()
            && sess.extra.get("_group_chat_internal").and_then(Value::as_bool) != Some(true)
            && !crate::session_titles::is_scheduled_job_run(sess);
        let mb = self.mailbox.read().clone();
        let cs = self.cross_server_mail.read().clone();
        for chip in &req.chat_references {
            let target_sid = chip.session_id.trim();
            if target_sid.is_empty() {
                continue;
            }
            if chip.target_kind.as_deref() == Some("cross_server") {
                let Some(ref cs_svc) = cs else {
                    return Err((
                        StatusCode::CONFLICT,
                        Value::String("Cross-server mail is unavailable on this server.".into()),
                    ));
                };
                let cs_route = chip
                    .target_route_id
                    .as_deref()
                    .and_then(|rid| cs_svc.find_route_by_id(&sess.id, rid))
                    .or_else(|| {
                        cs_svc.find_route_by_peer(
                            &sess.id,
                            chip.target_server_identity.as_deref(),
                            target_sid,
                        )
                    });
                match cs_route {
                    Some(r) if r.peer_archived => {
                        return Err((
                            StatusCode::CONFLICT,
                            Value::String("The referenced cross-server chat is archived.".into()),
                        ));
                    }
                    Some(_) => {}
                    None => {
                        return Err((
                            StatusCode::CONFLICT,
                            Value::String("The referenced cross-server chat route is not paired or was revoked.".into()),
                        ));
                    }
                }
                continue;
            }
            if chip.target_kind.is_some() {
                continue;
            }
            let is_local_route = matches!(
                chip.action.as_deref(),
                None | Some("route" | "instruction" | "request_reply")
            );
            if !is_local_route {
                continue;
            }
            if target_sid == sess.id {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Value::String("A chat cannot reference itself.".into()),
                ));
            }
            let Some(target_sess) = self.store.get_session(target_sid).ok().flatten() else {
                return Err((
                    StatusCode::NOT_FOUND,
                    Value::String("The referenced target chat was not found.".into()),
                ));
            };
            if target_sess.archived {
                return Err((
                    StatusCode::CONFLICT,
                    Value::String("The referenced target chat is archived.".into()),
                ));
            }
            if target_sess.backend == Backend::OpenCode {
                return Err((
                    StatusCode::CONFLICT,
                    Value::String("The referenced target chat backend does not support cross-chat routes.".into()),
                ));
            }
            if let Some(ref m) = mb {
                if is_user_turn {
                    let alias_hint = chip
                        .display_title_snapshot
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(target_sess.title.as_str());
                    let handover = chip.handover_archive == Some(true);
                    let handover_mode = chip.handover_archive_mode.as_deref();
                    m.ensure_chat_reference_route_with_handover(
                        &sess.id,
                        target_sid,
                        alias_hint,
                        true,
                        handover,
                        handover_mode,
                    )
                    .map_err(|e| (e.status, e.body))?;
                } else {
                    // Non-user turns (jobs, wakes, shared chats) may only use already-granted routes.
                    let existing = m.find_active_route(&sess.id, target_sid).map_err(|e| (e.status, e.body))?;
                    if existing.is_none() {
                        return Err((
                            StatusCode::FORBIDDEN,
                            Value::String("Non-user turns cannot grant new cross-chat routes.".into()),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn build_provider_prompt(
        &self,
        sess: &Session,
        prompt: &str,
        file_ids: &[String],
        chat_references: &[ChatReference],
    ) -> String {
        let with_files = inject_attached_files_with_state_dir(
            &self.store,
            &self.state_dir,
            &sess.id,
            prompt,
            file_ids,
        );
        let routes_block = self.resolve_chat_reference_routes_block(sess, prompt, chat_references);
        if routes_block.is_empty() || with_files.contains(CHAT_REFERENCE_ROUTES_START) {
            with_files
        } else {
            format!("{with_files}{routes_block}")
        }
    }

    fn resolve_chat_reference_routes_block(
        &self,
        sess: &Session,
        prompt: &str,
        chat_references: &[ChatReference],
    ) -> String {
        let mut chips: Vec<&ChatReference> = chat_references
            .iter()
            .filter(|chip| {
                let is_cross_server = chip.target_kind.as_deref() == Some("cross_server");
                let is_local_route = chip.target_kind.is_none()
                    && matches!(
                        chip.action.as_deref(),
                        None | Some("route" | "instruction" | "request_reply")
                    );
                !chip.session_id.trim().is_empty() && (is_cross_server || is_local_route)
            })
            .collect();
        if chips.is_empty() {
            return String::new();
        }
        chips.sort_by_key(|c| c.source_text_start.unwrap_or(usize::MAX));
        let mb = self.mailbox.read().clone();
        let cs = self.cross_server_mail.read().clone();
        let utf16: Vec<u16> = prompt.encode_utf16().collect();
        let mut lines = Vec::with_capacity(chips.len());
        for chip in chips {
            let title = chip
                .display_title_snapshot
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| {
                    self.store
                        .get_session(&chip.session_id)
                        .ok()
                        .flatten()
                        .map(|s| s.title)
                })
                .unwrap_or_else(|| chip.session_id.clone());
            let marker = format!("@{title}");
            let start_u16 = chip.source_text_start.unwrap_or(0).min(utf16.len());
            let prefix = String::from_utf16_lossy(&utf16[..start_u16]);
            let occurrence = prefix.matches(&marker).count() + 1;
            let label = serde_json::to_string(&marker).unwrap_or_else(|_| format!("\"{marker}\""));
            let found = if chip.target_kind.is_none() {
                // load-bearing: only look up already-admitted routes here; durable grants happen
                // strictly at user-turn admission so queued edits/jobs/wakes never mint routes.
                let route_info = mb.as_ref().and_then(|m| {
                    m.find_active_route(&sess.id, &chip.session_id).ok().flatten()
                });
                match route_info {
                    Some(ref r) => {
                        let rid = r["route_id"].as_str().unwrap_or("");
                        let alias = r["alias"].as_str().unwrap_or(&title);
                        let is_new_agent_ha = chip.handover_archive == Some(true)
                            && chip.handover_archive_mode.as_deref() == Some("new_agent");
                        let ha = if is_new_agent_ha {
                            " handover_and_archive_mode=new_agent (this chat will be archived by the new agent once handover is verified)"
                        } else if r["handover_and_archive"].as_bool() == Some(true) {
                            " handover_and_archive=true"
                        } else {
                            ""
                        };
                        format!("route_id={rid} alias={alias}{ha}")
                    }
                    None => "no route (unavailable to this chat)".to_string(),
                }
            } else if chip.target_kind.as_deref() == Some("cross_server") {
                let cs_route = cs.as_ref().and_then(|c| {
                    chip.target_route_id
                        .as_deref()
                        .and_then(|rid| c.find_route_by_id(&sess.id, rid))
                        .or_else(|| {
                            c.find_route_by_peer(
                                &sess.id,
                                chip.target_server_identity.as_deref(),
                                &chip.session_id,
                            )
                        })
                });
                match cs_route {
                    Some(r) if r.peer_archived => "no route (target chat is archived)".to_string(),
                    Some(r) => {
                        let srv = if r.peer_server_name.trim().is_empty() { "hub" } else { r.peer_server_name.trim() };
                        format!("route_id={} alias={} server={srv}", r.route_id, r.alias)
                    }
                    None => "no route (unavailable to this chat)".to_string(),
                }
            } else {
                "no route (unavailable to this chat)".to_string()
            };
            lines.push(format!("{label} #{occurrence}: {found}"));
        }
        format!(
            "{CHAT_REFERENCE_ROUTES_START}{}{CHAT_REFERENCE_ROUTES_END}",
            lines.join("\n")
        )
    }

    fn start_locked(
        &self,
        sess: &Session,
        req: TurnRequest,
        queued_id: Option<String>,
        steer_interrupted_run_id: Option<String>,
    ) -> Result<TurnReceipt, (StatusCode, Value)> {
        let run_id = format!("run_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let req_id = req.client_request_id.clone();
        let mut ev_extra = BTreeMap::new();
        if let Some(ref dp) = req.display_prompt { ev_extra.insert("display_prompt".into(), Value::String(dp.clone())); }
        if let Some(ref jid) = req.job_id { ev_extra.insert("job_id".into(), Value::String(jid.clone())); }
        if let Some(ref sid) = req.shared_chat_id { ev_extra.insert("shared_chat_id".into(), Value::String(sid.clone())); }
        if let Some(ref djid) = req.digest_job_id { ev_extra.insert("digest_job_id".into(), Value::String(djid.clone())); }
        if let Some(ref sk) = req.skill_selection { ev_extra.insert("skill_selection".into(), sk.clone()); }
        if let Some(ref irid) = steer_interrupted_run_id {
            ev_extra.insert("steer_interrupted_run_id".into(), Value::String(irid.clone()));
        }
        let resolved_skill = match (req.skill_selection.as_ref(), self.provider_shared.read().clone()) {
            (Some(sk), Some(shared)) => match shared.resolve_skill_selection(&self.store, sess, sk) {
                Ok(rec) => Some(rec),
                Err(msg) => {
                    if matches!(sess.backend, Backend::Codex | Backend::OpenCode) {
                        return Err((StatusCode::CONFLICT, Value::String(msg)));
                    }
                    None
                }
            },
            _ => None,
        };
        let provider_prompt = self.build_provider_prompt(sess, &req.prompt, &req.file_ids, &req.chat_references);
        // Snapshot readers must see the dequeue at the same boundary as its durable start event.
        let mut queues = queued_id.as_ref().map(|_| self.queues.lock());
        let is_ordinary_user_turn = req.purpose.is_none()
            && sess.extra.get("_group_chat_internal").and_then(Value::as_bool) != Some(true)
            && !crate::session_titles::is_scheduled_job_run(sess);
        let raw_user_prompt = req.prompt.clone();
        let ev = self.store.append_event(&sess.id, Event {
            event_type: "turn_started".into(), run_id: Some(run_id.clone()), queued_id,
            backend: req.backend.or(Some(sess.backend)), prompt: Some(req.prompt.clone()), purpose: req.purpose,
            file_ids: req.file_ids, chat_references: req.chat_references, team_references: req.team_references,
            extra: ev_extra, ..Default::default()
        }, 4096).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Value::String(e.to_string())))?;

        if let (Some(list), Some(id)) = (queues.as_mut().and_then(|q| q.get_mut(&sess.id)), ev.queued_id.as_ref()) {
            if let Some(pos) = list.iter().position(|t| &t.id == id) {
                list.remove(pos);
                renumber_positions(list);
                self.persist_queue(&sess.id, list);
            }
        }
        drop(queues);
        if is_ordinary_user_turn {
            let _ = self.store.adopt_prompt_title(&sess.id, &raw_user_prompt);
        }
        let updated_sess = self.store.get_session(&sess.id).ok().flatten().unwrap_or_else(|| sess.clone());
        if let Some(ref custom) = self.custom_launcher {
            (custom)(self.store.clone(), updated_sess.clone(), run_id, provider_prompt);
        } else {
            crate::providers::spawn_provider_turn_with_skill(
                self.store.clone(),
                updated_sess.clone(),
                run_id,
                provider_prompt,
                resolved_skill,
            );
        }

        let mut body = serde_json::json!({ "session": updated_sess, "event": ev, "queued": false });
        if let Some(cid) = req_id { body.as_object_mut().unwrap().insert("client_request_id".into(), Value::String(cid)); }
        Ok(TurnReceipt { status_code: StatusCode::OK.as_u16(), body })
    }

    pub async fn drain_next_queued_turn(&self, session_id: &str) -> Result<Option<TurnReceipt>, (StatusCode, Value)> {
        let lock = self.admission_lock(session_id)?;
        let _guard = lock.lock().await;
        if self.stop_fences.lock().contains(session_id) { return Ok(None); }
        if self.in_flight_run_now.lock().contains_key(session_id) { return Ok(None); }
        let Some(sess) = self.store.get_session(session_id).ok().flatten() else { return Ok(None); };
        if sess.running || self.store.is_session_running(session_id) || sess.archived { return Ok(None); }
        let next_item = {
            let q = self.queues.lock();
            // load-bearing: skip paused-after-stop items parked ahead of active queued rows so
            // Stop -> Send new turn -> Queue follow-up (or legacy mixed queues) never deadlocks.
            let Some(item) = q
                .get(session_id)
                .and_then(|list| list.iter().find(|t| !t.paused.unwrap_or(false)))
            else {
                return Ok(None);
            };
            item.clone()
        };
        let id = next_item.id.clone();
        Ok(Some(self.start_locked(&sess, queued_turn_to_request(next_item), Some(id), None)?))
    }

    pub async fn recover_queued_turns_on_startup(&self) -> usize {
        let mut started = 0usize;
        let state_dir = self.state_dir.clone();
        let disk_queues = tokio::task::spawn_blocking(move || load_all_queues_from_disk(&state_dir))
            .await
            .unwrap_or_default();
        for (sid, items) in &disk_queues {
            self.store.set_session_queued_count(sid, items.len());
        }
        for sid in disk_queues.into_keys() {
            match self.drain_next_queued_turn(&sid).await {
                Ok(Some(_)) => started += 1,
                Ok(None) => {}
                Err((status, detail)) => tracing::warn!(%sid, %status, %detail, "Queue recovery left the turn pending"),
            }
        }
        started
    }

    pub async fn delete_queued_turn(&self, session_id: &str, queued_id: &str) -> Result<Vec<QueuedTurn>, (StatusCode, Value)> {
        let lock = self.admission_lock(session_id)?;
        let _guard = lock.lock().await;
        if self.store.get_session(session_id).ok().flatten().is_none() {
            return Err((StatusCode::NOT_FOUND, Value::String("session not found".into())));
        }
        let remaining = {
            let mut q = self.queues.lock();
            let list = q.get_mut(session_id).ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("queued turn not found".into())))?;
            let idx = list.iter().position(|t| t.id == queued_id).ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("queued turn not found".into())))?;
            if matches!(list[idx].purpose.as_deref(), Some("cross_chat_handoff_delivery" | "secure_peer_handoff_delivery")) {
                return Err((StatusCode::CONFLICT, Value::String("cross-chat delivery can only be cancelled from its source handoff".into())));
            }
            list.remove(idx);
            renumber_positions(list);
            self.persist_queue(session_id, list);
            list.clone()
        };
        let _ = self.store.append_event(session_id, Event { event_type: "turn_unqueued".into(), queued_id: Some(queued_id.to_string()), ..Default::default() }, 4096);
        Ok(remaining)
    }

    pub async fn patch_queued_turn(&self, session_id: &str, queued_id: &str, req: UpdateQueuedTurnBody) -> Result<(QueuedTurn, Vec<QueuedTurn>), (StatusCode, Value)> {
        let lock = self.admission_lock(session_id)?;
        let _guard = lock.lock().await;
        if self.store.get_session(session_id).ok().flatten().is_none() {
            return Err((StatusCode::NOT_FOUND, Value::String("session not found".into())));
        }
        let (updated, snapshot, envelope_update) = {
            let mut q = self.queues.lock();
            let list = q.get_mut(session_id).ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("queued turn not found".into())))?;
            let item = list.iter_mut().find(|t| t.id == queued_id).ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("queued turn not found".into())))?;
            if item.promoted == Some(true) {
                return Err((StatusCode::CONFLICT, Value::String("queued turn has already been promoted".into())));
            }
            if req.expected_message_revision.is_some_and(|exp| item.message_revision.unwrap_or(0) != exp) {
                return Err((StatusCode::CONFLICT, serde_json::json!({ "code": "queued_message_revision_conflict", "message": "Queued turn was modified by another request." })));
            }
            let is_delivery = matches!(
                item.purpose.as_deref(),
                Some("cross_chat_handoff_delivery" | "cross_chat_delivery" | "secure_peer_handoff_delivery")
            );
            if is_delivery && (req.chat_references.is_some() || req.team_references.is_some() || req.file_ids.is_some()) {
                return Err((StatusCode::CONFLICT, Value::String("cross-chat delivery references cannot be edited".into())));
            }
            if let Some(ref p) = req.prompt {
                if p.trim().is_empty() {
                    return Err((StatusCode::UNPROCESSABLE_ENTITY, Value::String("queued prompt must not be empty".into())));
                }
            }
            if let Some(ref mb_txt) = req.message_body {
                if mb_txt.trim().is_empty() {
                    return Err((StatusCode::UNPROCESSABLE_ENTITY, Value::String("message_body must not be empty".into())));
                }
            }
            let mut edited = false;
            if let Some(p) = req.prompt {
                item.prompt = p.clone();
                if item.display_prompt.is_some() || is_delivery {
                    item.display_prompt = Some(p.clone());
                }
                if is_delivery && req.message_body.is_none() {
                    item.message_body = Some(p);
                }
                edited = true;
            }
            if let Some(mb_txt) = req.message_body {
                item.message_body = Some(mb_txt.clone());
                if is_delivery {
                    item.display_prompt = Some(mb_txt.clone());
                    item.prompt = mb_txt;
                }
                edited = true;
            }
            if let Some(m) = req.model { item.model = m; }
            if let Some(e) = req.effort { item.effort = e; }
            if let Some(paused) = req.paused { item.paused = Some(paused); if !paused { item.pause_reason = None; } }
            if let Some(pr) = req.pause_reason { item.pause_reason = pr; }
            if let Some(fids) = req.file_ids { item.file_ids = fids; }
            if let Some(sk) = req.skill_selection { item.skill_selection = Some(sk); }
            if let Some(cr) = req.chat_references { item.chat_references = cr; }
            if let Some(tr) = req.team_references { item.team_references = tr; }
            if edited {
                item.message_edited_by_user = Some(true);
                item.message_revision = Some(item.message_revision.unwrap_or(0) + 1);
            }
            let env_update = if edited {
                item.cross_chat_envelope_id.clone().map(|eid| {
                    (
                        eid,
                        item.message_body.clone().unwrap_or_else(|| item.prompt.clone()),
                        item.message_revision.unwrap_or(1),
                    )
                })
            } else {
                None
            };
            let updated = item.clone();
            let snapshot = list.clone();
            self.persist_queue(session_id, list);
            (updated, snapshot, env_update)
        };
        if let (Some((eid, target_body, rev)), Some(mb)) = (envelope_update, self.mailbox.read().clone()) {
            mb.update_envelope_target_body(&eid, &target_body, rev);
        }
        let mut extra = BTreeMap::new();
        extra.insert("queued_turn".into(), serde_json::to_value(&updated).unwrap_or(Value::Null));
        let _ = self.store.append_event(
            session_id,
            Event {
                event_type: "turn_queue_updated".into(),
                queued_id: Some(queued_id.to_string()),
                prompt: Some(updated.prompt.clone()),
                extra,
                ..Default::default()
            },
            4096,
        );
        Ok((updated, snapshot))
    }

    pub async fn move_queued_turn(&self, session_id: &str, queued_id: &str, req: MoveQueuedTurnBody) -> Result<Vec<QueuedTurn>, (StatusCode, Value)> {
        let lock = self.admission_lock(session_id)?;
        let _guard = lock.lock().await;
        if self.store.get_session(session_id).ok().flatten().is_none() {
            return Err((StatusCode::NOT_FOUND, Value::String("session not found".into())));
        }
        let snapshot = {
            let mut q = self.queues.lock();
            let list = q.get_mut(session_id).ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("queued turn not found".into())))?;
            let cur = list.iter().position(|t| t.id == queued_id).ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("queued turn not found".into())))?;
            let target_idx = if let Some(pos) = req.position {
                pos.min(list.len().saturating_sub(1))
            } else {
                match req.direction.as_deref().map(str::trim) {
                    Some("up") => cur.saturating_sub(1),
                    Some("down") => (cur + 1).min(list.len().saturating_sub(1)),
                    Some("top") => 0,
                    Some("bottom") => list.len().saturating_sub(1),
                    _ => return Err((StatusCode::UNPROCESSABLE_ENTITY, Value::String("provide valid position or direction (up/down/top/bottom)".into()))),
                }
            };
            if let Some(ref adj) = req.expected_adjacent_queued_id {
                if list.get(target_idx).map(|t| t.id.as_str()) != Some(adj.as_str()) {
                    return Err((StatusCode::CONFLICT, Value::String("adjacent queued item changed; refresh and retry".into())));
                }
            }
            reorder_queued_turns(list, queued_id, target_idx);
            renumber_positions(list);
            self.persist_queue(session_id, list);
            list.clone()
        };
        let mut extra = BTreeMap::new();
        extra.insert("queued_ids".into(), serde_json::json!(snapshot.iter().map(|t| t.id.as_str()).collect::<Vec<_>>()));
        extra.insert(
            "positions".into(),
            serde_json::json!(snapshot.iter().map(|t| serde_json::json!({
                "queued_id": t.id,
                "position": t.position,
            })).collect::<Vec<_>>()),
        );
        let _ = self.store.append_event(
            session_id,
            Event {
                event_type: "turn_queue_reordered".into(),
                queued_id: Some(queued_id.to_string()),
                extra,
                ..Default::default()
            },
            4096,
        );
        Ok(snapshot)
    }

    fn cached_run_now(&self, session_id: &str, queued_id: &str) -> Option<TurnReceipt> {
        let now = Instant::now();
        let mut cache = self.recent_run_now.lock();
        cache.retain(|_, (ts, _)| now.saturating_duration_since(*ts) < Duration::from_secs(RUN_NOW_CACHE_TTL_SECS));
        cache.get(&(session_id.to_string(), queued_id.to_string())).map(|(_, r)| r.clone())
    }

    fn record_run_now(&self, session_id: &str, queued_id: &str, receipt: &TurnReceipt) {
        let now = Instant::now();
        let mut cache = self.recent_run_now.lock();
        cache.retain(|_, (ts, _)| now.saturating_duration_since(*ts) < Duration::from_secs(RUN_NOW_CACHE_TTL_SECS));
        if cache.len() >= 512 { cache.clear(); }
        cache.insert((session_id.to_string(), queued_id.to_string()), (now, receipt.clone()));
    }

    pub fn has_active_queue(&self, session_id: &str) -> bool {
        self.queues
            .lock()
            .get(session_id)
            .map(|list| list.iter().any(|t| !t.paused.unwrap_or(false)))
            .unwrap_or(false)
    }

    /// Admit a provider goal command (such as `/goal <objective>` or `/goal clear`) and,
    /// when a turn is already running or queued, immediately Force Send it as the next turn.
    /// If Force Send fails, defers, or the caller disconnects before the command starts, withdraw
    /// it from the queue so a failed/cancelled request never executes unasked later.
    pub async fn force_send_command(
        &self,
        session_id: &str,
        prompt: String,
    ) -> Result<TurnReceipt, (StatusCode, Value)> {
        struct QueuedCommandCleanupGuard<'a> {
            coord: &'a QueueCoordinator,
            session_id: String,
            queued_id: Option<String>,
        }
        impl Drop for QueuedCommandCleanupGuard<'_> {
            fn drop(&mut self) {
                let Some(queued_id) = self.queued_id.take() else {
                    return;
                };
                // load-bearing: remove a still-queued goal command synchronously on error or
                // future drop (HTTP disconnect/timeout) so it never lingers in the queue or runs
                // unasked later.
                let removed = {
                    let mut q = self.coord.queues.lock();
                    if let Some(list) = q.get_mut(&self.session_id) {
                        if let Some(idx) = list.iter().position(|t| t.id == queued_id) {
                            list.remove(idx);
                            renumber_positions(list);
                            self.coord.persist_queue(&self.session_id, list);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if removed {
                    let _ = self.coord.store.append_event(
                        &self.session_id,
                        Event {
                            event_type: "turn_unqueued".into(),
                            queued_id: Some(queued_id),
                            ..Default::default()
                        },
                        4096,
                    );
                }
            }
        }

        // load-bearing: pass `kick_idle_drain = false` so an idle chat with existing unpaused
        // queued items promotes this goal command directly instead of kicking the head item first.
        let receipt = self
            .admit_turn_inner(
                session_id,
                TurnRequest {
                    prompt,
                    ..Default::default()
                },
                false,
            )
            .await?;
        if receipt.status_code != StatusCode::ACCEPTED.as_u16() {
            return Ok(receipt);
        }
        let Some(queued_id) = receipt
            .body
            .get("queued_id")
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
        else {
            return Ok(receipt);
        };
        let mut cleanup_guard = QueuedCommandCleanupGuard {
            coord: self,
            session_id: session_id.to_string(),
            queued_id: Some(queued_id.clone()),
        };
        match self.run_queued_turn_now(session_id, &queued_id).await {
            Ok(promoted) => {
                if promoted.body.get("deferred").and_then(|v| v.as_bool()) == Some(true) {
                    drop(cleanup_guard);
                    let msg = promoted
                        .body
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("The current turn did not stop in time.");
                    return Err((StatusCode::CONFLICT, Value::String(msg.to_string())));
                }
                cleanup_guard.queued_id = None;
                Ok(promoted)
            }
            Err((StatusCode::NOT_FOUND, _)) => {
                // Active turn may have finished and auto-drained this queued command first.
                cleanup_guard.queued_id = None;
                Ok(receipt)
            }
            Err(err) => {
                drop(cleanup_guard);
                Err(err)
            }
        }
    }

    pub async fn run_queued_turn_now(&self, session_id: &str, queued_id: &str) -> Result<TurnReceipt, (StatusCode, Value)> {
        self.run_queued_turn_now_inner(session_id, queued_id, false).await
    }

    async fn run_queued_turn_now_inner(&self, session_id: &str, queued_id: &str, steer_only: bool) -> Result<TurnReceipt, (StatusCode, Value)> {
        struct InFlightGuard<'a> {
            coord: &'a QueueCoordinator,
            session_id: &'a str,
            notify: Arc<Notify>,
        }
        impl Drop for InFlightGuard<'_> {
            fn drop(&mut self) {
                self.coord.in_flight_run_now.lock().remove(self.session_id);
                self.notify.notify_waiters();
            }
        }
        impl InFlightGuard<'_> {
            async fn release_and_drain(self) {
                // The parent may have finished during the RPC. Its normal drain skips
                // sessions with an in-flight handoff, so release the reservation first.
                let (coord, sid) = (self.coord, self.session_id);
                drop(self);
                if !coord.store.is_session_running(sid) && coord.has_active_queue(sid) {
                    let _ = coord.drain_next_queued_turn(sid).await;
                }
            }
        }

        // Auto-steer and client Run now can race. Observe and reserve under one
        // admission lock, and subscribe before the other request can notify us.
        let lock = self.admission_lock(session_id)?;
        let (sess, item, in_flight) = loop {
            let guard = lock.lock().await;
            if let Some(cached) = self.cached_run_now(session_id, queued_id) {
                return Ok(cached);
            }
            let wait_notify = {
                let in_flight = self.in_flight_run_now.lock();
                match in_flight.get(session_id) {
                    Some((other_qid, notify)) if other_qid == queued_id => Some(Arc::clone(notify).notified_owned()),
                    Some(_) => {
                        if steer_only {
                            return Ok(TurnReceipt {
                                status_code: StatusCode::OK.as_u16(),
                                body: serde_json::json!({ "ok": false, "deferred": true, "queued_id": queued_id }),
                            });
                        }
                        return Err((StatusCode::CONFLICT, serde_json::json!({
                            "code": "run_now_in_flight",
                            "message": "Another Force Send is already being applied. Wait for it to finish.",
                            "retryable": true,
                            "queued_id": queued_id,
                        })));
                    }
                    None => None,
                }
            };
            if let Some(notify) = wait_notify {
                drop(guard);
                notify.await;
                continue;
            }
            if self.stop_fences.lock().contains(session_id) {
                return Ok(TurnReceipt {
                    status_code: StatusCode::OK.as_u16(),
                    body: serde_json::json!({
                        "ok": false,
                        "deferred": true,
                        "retryable": true,
                        "interrupted": false,
                        "queued_id": queued_id,
                        "message": "Stop is still finishing. This message remains queued; try Run now again shortly.",
                    }),
                });
            }
            let sess = self.store.get_session(session_id).ok().flatten()
                .ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("session not found".into())))?;
            self.validate_session_admissible(&sess)?;
            let item = {
                let q = self.queues.lock();
                let list = q.get(session_id).ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("queued turn not found".into())))?;
                list.iter().find(|t| t.id == queued_id).cloned()
                    .ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("queued turn not found".into())))?
            };
            if matches!(
                item.purpose.as_deref(),
                Some("scheduled_job" | "cross_chat_handoff_delivery" | "cross_chat_delivery" | "secure_peer_handoff_delivery")
            ) && item.conversation_mode.as_deref() != Some("async_route_v1")
            {
                return Err((
                    StatusCode::CONFLICT,
                    Value::String("This queued system or synchronous cross-chat delivery cannot be promoted with Run now.".into()),
                ));
            }
            let notify = Arc::new(Notify::new());
            self.in_flight_run_now.lock().insert(session_id.to_string(), (queued_id.to_string(), Arc::clone(&notify)));
            break (sess, item, InFlightGuard { coord: self, session_id, notify });
        };

        let is_running = sess.running || self.store.is_session_running(session_id);
        if is_running {
            let hook_opt = self.steer_hook.lock().clone();
            let codex_turn = if sess.backend == Backend::Codex && item.purpose.is_none()
                && item.skill_selection.is_none() && !item.prompt.trim_start().starts_with('/') {
                crate::codex_app_server::active_codex_manager_for(&self.store, &sess).and_then(|manager| {
                    let thread = sess.provider_session_id.as_deref()?;
                    let (owner, run, turn) = manager.active_bound_turn(&self.store, thread)?;
                    if owner != session_id { return None; }
                    // Only a plain follow-up can share the running user's provider authority.
                    if !run.starts_with("codexgoal_") && (
                        self.store.run_purpose(session_id, &run).is_some()
                        || item.backend.is_some_and(|b| b != Backend::Codex)
                        || (item.model.is_some() && item.model != sess.model)
                        || (item.effort.is_some() && item.effort != sess.effort)
                        || !item.chat_references.is_empty() || !item.team_references.is_empty()
                        || item.shared_chat_id.is_some() || item.job_id.is_some() || item.digest_job_id.is_some()
                        || item.cross_chat_envelope_id.is_some() || item.secure_peer_envelope_id.is_some()
                    ) { return None; }
                    Some((manager, thread, run, turn))
                })
            } else { None };
            if hook_opt.is_some() || codex_turn.is_some() {
                // Persist removal before the RPC: a lost acknowledgement must never replay
                // the input. Restore the row only on a definite pre-delivery rejection.
                let (position, remaining) = {
                    let _guard = lock.lock().await;
                    let mut q = self.queues.lock();
                    let list = q.get_mut(session_id).ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("queued turn not found".into())))?;
                    let idx = list.iter().position(|t| t.id == queued_id)
                        .ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("queued turn not found".into())))?;
                    if list[idx] != item || self.stop_fences.lock().contains(session_id) {
                        return Err((StatusCode::CONFLICT, Value::String("The queued message changed before delivery.".into())));
                    }
                    list.remove(idx);
                    renumber_positions(list);
                    self.persist_queue(session_id, list);
                    (idx, list.len())
                };
                let mut hook_item = item.clone();
                if hook_item.display_prompt.is_none() && (!hook_item.file_ids.is_empty() || !hook_item.chat_references.is_empty()) {
                    hook_item.display_prompt = Some(item.prompt.clone());
                }
                hook_item.prompt = self.build_provider_prompt(&sess, &item.prompt, &item.file_ids, &item.chat_references);
                let steer = if let Some(hook) = hook_opt {
                    hook(session_id, &hook_item)
                } else {
                    let (manager, thread, run, turn) = codex_turn.unwrap();
                    let input = crate::provider_shared::codex_skill_turn_input(&hook_item.prompt, None);
                    match manager.steer_turn_with_watermark(thread, &turn, input).await {
                        Ok(_) => Ok(serde_json::json!({"run_id":run, "provider_turn_id":turn, "native_goal_steer":run.starts_with("codexgoal_")})),
                        Err(e) if e.downcast_ref::<crate::codex_app_server::CodexRpcError>()
                            .is_some_and(|rpc| rpc.safe_to_retry || matches!(rpc.code, -32600 | -32601 | -32602)) => {
                            {
                                let _guard = lock.lock().await;
                                let mut restored = item;
                                // An explicit Stop could have paused the rest of the queue during the RPC.
                                if self.stop_fences.lock().contains(session_id) || self.store.get_session(session_id)
                                    .ok().flatten().is_none_or(|s| s.extra.get("_stop_recovery_through_seq") != sess.extra.get("_stop_recovery_through_seq"))
                                {
                                    restored.paused = Some(true);
                                    restored.pause_reason = Some("stopped".into());
                                }
                                let mut q = self.queues.lock();
                                let list = q.entry(session_id.to_owned()).or_default();
                                list.insert(position.min(list.len()), restored);
                                renumber_positions(list);
                                self.persist_queue(session_id, list);
                            }
                            in_flight.release_and_drain().await;
                            return Ok(TurnReceipt {
                                status_code: StatusCode::OK.as_u16(),
                                body: serde_json::json!({"ok":false, "interrupted":false, "deferred":true, "queued_id":queued_id,
                                    "message":"Codex could not take the follow-up in this turn. The message remains queued."}),
                            });
                        }
                        Err(e) => Err(ForceSendError::DeliveryUncertain(e.to_string())),
                    }
                };
                let outcome = match steer {
                    Ok(steer_res) => {
                        let run_id = steer_res
                            .get("run_id")
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string)
                            .unwrap_or_else(|| format!("run_{}", &Uuid::new_v4().simple().to_string()[..12]));
                        let mut extra = BTreeMap::new();
                        if steer_res["native_goal_steer"] == true {
                            extra.insert("native_goal_steer".into(), Value::Bool(true));
                        }
                        if let Some(turn_id) = steer_res.get("provider_turn_id") {
                            extra.insert("provider_turn_id".into(), turn_id.clone());
                        }
                        extra.insert("native_steer".into(), Value::Bool(true));
                        extra.insert("provider_user_authored".into(), Value::Bool(true));
                        let ev = self.store.append_event(session_id, Event {
                            event_type: "turn_steered".into(),
                            run_id: Some(run_id.clone()),
                            queued_id: Some(queued_id.to_string()),
                            backend: item.backend.or(Some(sess.backend)),
                            prompt: Some(item.display_prompt.clone().unwrap_or_else(|| item.prompt.clone())),
                            file_ids: item.file_ids.clone(),
                            chat_references: item.chat_references.clone(),
                            team_references: item.team_references.clone(),
                            extra,
                            ..Default::default()
                        }, 4096).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Value::String(e.to_string())))?;
                        let receipt = TurnReceipt {
                            status_code: StatusCode::OK.as_u16(),
                            body: serde_json::json!({
                                "ok": true, "steered": true, "native_steer": true,
                                "interrupted": false, "queued_id": queued_id,
                                "run_id": run_id, "remaining": remaining,
                                "event": ev, "steer": steer_res,
                            }),
                        };
                        self.record_run_now(session_id, queued_id, &receipt);
                        Ok(receipt)
                    }
                    Err(ForceSendError::DeliveryUncertain(msg)) => {
                        Err((StatusCode::CONFLICT, serde_json::json!({
                            "code": "force_send_delivery_uncertain",
                            "message": format!("Force Send delivery could not be confirmed: {}", msg),
                            "action": "Do not retry automatically. Refresh the chat and verify whether the message appeared.",
                            "retryable": false, "delivery_uncertain": true, "queued_id": queued_id,
                        })))
                    }
                    Err(ForceSendError::NotRetryable(msg)) => {
                        Err((StatusCode::CONFLICT, serde_json::json!({
                            "code": "force_send_not_retryable", "message": msg,
                            "retryable": false, "delivery_uncertain": false, "queued_id": queued_id,
                        })))
                    }
                };
                in_flight.release_and_drain().await;
                return outcome;
            }

            // Native Antigravity mid-turn ACP steering: send prompt into the live ACP session
            // without killing the subprocess; never steer into a non-user (wake/job/delivery) run.
            let eligible_gemini_steer = sess.backend == Backend::Gemini
                && self.store.active_run_id(session_id).and_then(|rid| self.store.run_purpose(session_id, &rid)).is_none()
                && crate::gemini_acp::is_gemini_session_steerable(session_id)
                && item.purpose.is_none()
                && !item.prompt.trim_start().starts_with('/');
            let declined = if eligible_gemini_steer {
                let provider_prompt = self.build_provider_prompt(&sess, &item.prompt, &item.file_ids, &item.chat_references);
                let steer_input = crate::gemini_acp::GeminiSteerInput {
                    queued_id: Some(queued_id.to_string()),
                    prompt: provider_prompt,
                    display_prompt: Some(item.display_prompt.clone().unwrap_or_else(|| item.prompt.clone())),
                    file_ids: item.file_ids.clone(),
                    chat_references: item.chat_references.clone(),
                    team_references: item.team_references.clone(),
                };
                match crate::gemini_acp::steer_gemini_turn(session_id, steer_input).await {
                    Ok(res) => {
                        let remaining = {
                            let mut q = self.queues.lock();
                            if let Some(list) = q.get_mut(session_id) {
                                if let Some(idx) = list.iter().position(|t| t.id == queued_id) {
                                    list.remove(idx);
                                    renumber_positions(list);
                                    self.persist_queue(session_id, list);
                                }
                                list.len()
                            } else {
                                0
                            }
                        };
                        let receipt = TurnReceipt {
                            status_code: StatusCode::OK.as_u16(),
                            body: serde_json::json!({
                                "ok": true,
                                "steered": true,
                                "native_steer": true,
                                "interrupted": false,
                                "queued_id": queued_id,
                                "run_id": res.run_id,
                                "remaining": remaining,
                                "event": res.event,
                            }),
                        };
                        self.record_run_now(session_id, queued_id, &receipt);
                        in_flight.release_and_drain().await;
                        return Ok(receipt);
                    }
                    Err(reason) => {
                        tracing::info!(%session_id, %queued_id, %reason, "Native Antigravity steer declined before acceptance");
                        Some(reason)
                    }
                }
            } else { None };

            // A rejected native handoff isn't consent to kill the parent. If there is no
            // handoff, the store checks for subagents atomically with cancellation.
            let stop = if steer_only || declined.is_some() {
                None
            } else {
                Some(self.store.stop_active_run_and_wait(session_id, self.stop_timeout, false).await)
            };
            let Some(stop_outcome) = stop.filter(|result| !result.subagents_preserved) else {
                in_flight.release_and_drain().await;
                // Normal messages keep their place. A goal-control caller withdraws its command.
                let message = declined.as_deref().unwrap_or(if steer_only {
                    "The message remains queued."
                } else {
                    "Send now left the current turn running to avoid interrupting subagents."
                });
                return Ok(TurnReceipt {
                    status_code: StatusCode::OK.as_u16(),
                    body: serde_json::json!({
                        "ok": false, "deferred": true, "interrupted": false, "queued_id": queued_id, "message": message,
                    }),
                });
            };

            if stop_outcome.timed_out {
                return Ok(TurnReceipt {
                    status_code: StatusCode::OK.as_u16(),
                    body: serde_json::json!({
                        "ok": false,
                        "deferred": true,
                        "retryable": true,
                        "interrupted": false,
                        "queued_id": queued_id,
                        "message": "The current turn did not stop in time. This message remains queued.",
                    }),
                });
            }
            let _guard = lock.lock().await;
            if self.stop_fences.lock().contains(session_id) {
                return Ok(TurnReceipt {
                    status_code: StatusCode::OK.as_u16(),
                    body: serde_json::json!({
                        "ok": false,
                        "deferred": true,
                        "retryable": false,
                        "interrupted": false,
                        "queued_id": queued_id,
                        "message": "Session was stopped; queued message remains paused.",
                    }),
                });
            }
            let mut promoted_item = {
                let q = self.queues.lock();
                let list = q.get(session_id).ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("queued turn not found".into())))?;
                list.iter().find(|t| t.id == queued_id).cloned()
                    .ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("queued turn not found".into())))?
            };
            promoted_item.promoted = Some(true);
            promoted_item.paused = Some(false);
            let mut run_now_extra = BTreeMap::new();
            if let Some(ref irid) = stop_outcome.interrupted_run_id {
                run_now_extra.insert("interrupted_run_id".into(), Value::String(irid.clone()));
            }
            let _ = self.store.append_event(session_id, Event {
                event_type: "turn_queue_run_now".into(),
                queued_id: Some(queued_id.to_string()),
                prompt: Some(promoted_item.display_prompt.clone().unwrap_or_else(|| promoted_item.prompt.clone())),
                extra: run_now_extra,
                ..Default::default()
            }, 4096);
            let fresh_sess = self.store.get_session(session_id).ok().flatten().unwrap_or(sess);
            let mut receipt = self.start_locked(
                &fresh_sess,
                queued_turn_to_request(promoted_item),
                Some(queued_id.to_owned()),
                stop_outcome.interrupted_run_id,
            )?;
            if let Some(obj) = receipt.body.as_object_mut() {
                obj.insert("ok".into(), Value::Bool(true));
                obj.insert("interrupted".into(), Value::Bool(stop_outcome.stopped));
                obj.insert("native_steer".into(), Value::Bool(false));
                obj.insert("queued_id".into(), Value::String(queued_id.to_string()));
            }
            self.record_run_now(session_id, queued_id, &receipt);
            return Ok(receipt);
        }

        if steer_only {
            in_flight.release_and_drain().await;
            return Ok(TurnReceipt {
                status_code: StatusCode::OK.as_u16(),
                body: serde_json::json!({ "ok": false, "deferred": true, "queued_id": queued_id }),
            });
        }

        let _guard = lock.lock().await;
        if self.stop_fences.lock().contains(session_id) {
            return Ok(TurnReceipt {
                status_code: StatusCode::OK.as_u16(),
                body: serde_json::json!({
                    "ok": false,
                    "deferred": true,
                    "retryable": true,
                    "interrupted": false,
                    "queued_id": queued_id,
                    "message": "Stop is still finishing. This message remains queued; try Run now again shortly.",
                }),
            });
        }
        let mut promoted_item = {
            let q = self.queues.lock();
            let list = q.get(session_id).ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("queued turn not found".into())))?;
            list.iter().find(|t| t.id == queued_id).cloned()
                .ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("queued turn not found".into())))?
        };
        promoted_item.promoted = Some(true);
        promoted_item.paused = Some(false);
        let fresh_sess = self.store.get_session(session_id).ok().flatten().unwrap_or(sess);
        let mut receipt = self.start_locked(&fresh_sess, queued_turn_to_request(promoted_item), Some(queued_id.to_owned()), None)?;
        if let Some(obj) = receipt.body.as_object_mut() {
            obj.insert("ok".into(), Value::Bool(true));
            obj.insert("interrupted".into(), Value::Bool(false));
            obj.insert("native_steer".into(), Value::Bool(false));
            obj.insert("queued_id".into(), Value::String(queued_id.to_string()));
        }
        self.record_run_now(session_id, queued_id, &receipt);
        Ok(receipt)
    }

    pub async fn skip_cross_chat_delivery(&self, session_id: &str, queued_id: &str, req: SkipCrossChatBody) -> Result<Vec<QueuedTurn>, (StatusCode, Value)> {
        let has_env = req.cross_chat_envelope_id.as_deref().is_some_and(|s| !s.trim().is_empty());
        let has_exch = req.cross_chat_exchange_id.as_deref().is_some_and(|s| !s.trim().is_empty());
        let has_leg = req.cross_chat_exchange_leg_id.as_deref().is_some_and(|s| !s.trim().is_empty());
        if has_env == (has_exch || has_leg) || has_exch != has_leg {
            return Err((StatusCode::UNPROCESSABLE_ENTITY, Value::String("provide exactly cross_chat_envelope_id or both cross_chat_exchange_id and cross_chat_exchange_leg_id".into())));
        }
        let lock = self.admission_lock(session_id)?;
        let _guard = lock.lock().await;
        if self.store.get_session(session_id).ok().flatten().is_none() {
            return Err((StatusCode::NOT_FOUND, Value::String("session not found".into())));
        }
        let (remaining, skipped_env, skipped_exch) = {
            let mut q = self.queues.lock();
            let list = q.get_mut(session_id).ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("queued turn not found".into())))?;
            let idx = list.iter().position(|t| t.id == queued_id).ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("queued turn not found".into())))?;
            let item = &list[idx];
            if item.promoted == Some(true) {
                return Err((StatusCode::CONFLICT, Value::String("queued cross-chat delivery has already been promoted".into())));
            }
            if !matches!(
                item.purpose.as_deref(),
                Some("cross_chat_handoff_delivery" | "cross_chat_delivery" | "secure_peer_handoff_delivery")
            ) {
                return Err((StatusCode::CONFLICT, Value::String("queued item is not a cross-chat delivery".into())));
            }
            let matched = if has_env {
                item.cross_chat_envelope_id.as_deref() == req.cross_chat_envelope_id.as_deref()
            } else {
                item.cross_chat_exchange_id.as_deref() == req.cross_chat_exchange_id.as_deref()
                    && item.extra.get("cross_chat_exchange_leg_id").and_then(|v| v.as_str()) == req.cross_chat_exchange_leg_id.as_deref()
            };
            if !matched { return Err((StatusCode::CONFLICT, Value::String("queued item cross-chat identity does not match".into()))); }
            let env_id = item.cross_chat_envelope_id.clone();
            let exch_id = item.cross_chat_exchange_id.clone();
            list.remove(idx);
            renumber_positions(list);
            self.persist_queue(session_id, list);
            (list.clone(), env_id, exch_id)
        };
        if let Some(mb) = self.mailbox.read().clone() {
            if let Some(eid) = skipped_env.as_deref() {
                let _ = mb.cancel_handoff_envelope(eid);
            }
            if let Some(xid) = skipped_exch.as_deref() {
                let _ = mb.cancel_exchange_internal(xid);
            }
        }
        let _ = self.store.append_event(
            session_id,
            Event {
                event_type: "turn_unqueued".into(),
                queued_id: Some(queued_id.to_string()),
                ..Default::default()
            },
            4096,
        );
        Ok(remaining)
    }

    pub async fn send_now(&self, session_id: &str) -> Result<Value, (StatusCode, Value)> {
        let sess = self.store.get_session(session_id).ok().flatten()
            .ok_or_else(|| (StatusCode::NOT_FOUND, Value::String("session not found".into())))?;
        if !sess.running || sess.backend != Backend::Claude {
            return Err((StatusCode::CONFLICT, Value::String("No Claude turn is running in this chat".into())));
        }
        let ev = self.store.append_event(session_id, Event {
            event_type: "turn_steered".into(), backend: Some(Backend::Claude),
            message: Some("Send now requested".into()), ..Default::default()
        }, 4096).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Value::String(e.to_string())))?;
        Ok(serde_json::json!({ "ok": true, "run_id": ev.run_id.unwrap_or_default(), "send_now": { "delivered": true, "event_id": ev.id } }))
    }

    /// Hardened per-session stop fence: serializes Stop, pauses queued turns & goals,
    /// records the manual stop fence, and stops the active run with bounded detachment timeout.
    pub async fn stop_session_fenced(&self, session_id: &str) -> Result<Value, (StatusCode, Value)> {
        if self.store.get_session(session_id).ok().flatten().is_none() {
            return Err((StatusCode::NOT_FOUND, Value::String("session not found".into())));
        }
        let s_lock = self.stop_lock(session_id);
        let _stop_guard = s_lock.lock().await;

        struct StopFenceGuard<'a> {
            coord: &'a QueueCoordinator,
            session_id: String,
        }
        impl Drop for StopFenceGuard<'_> {
            fn drop(&mut self) {
                // load-bearing: release `stop_fences` even if the HTTP client disconnects while
                // awaiting `stop_active_run_and_wait`, otherwise the session stays permanently
                // fenced and defers every subsequent turn and `/goal clear` until restart.
                self.coord.stop_fences.lock().remove(&self.session_id);
            }
        }

        let (_stop_fence_guard, paused_ids) = {
            // A completion and Stop must agree which side of the fence owns the head row.
            let admission = self.admission_lock(session_id)?;
            let _guard = admission.lock().await;
            self.stop_fences.lock().insert(session_id.to_string());
            let fence_guard = StopFenceGuard {
                coord: self,
                session_id: session_id.to_string(),
            };
            self.recent_run_now.lock().retain(|(sid, _), _| sid != session_id);
            let mut q = self.queues.lock();
            let mut paused = Vec::new();
            if let Some(list) = q.get_mut(session_id) {
                for item in list.iter_mut() {
                    if !item.paused.unwrap_or(false) {
                        item.paused = Some(true);
                        item.pause_reason = Some("stopped".into());
                        paused.push(item.id.clone());
                    }
                }
                self.persist_queue(session_id, list);
            }
            (fence_guard, paused)
        };
        let paused_queued = paused_ids.len();
        if !paused_ids.is_empty() {
            let mut extra = BTreeMap::new();
            extra.insert("queued_ids".into(), serde_json::json!(paused_ids));
            extra.insert("paused".into(), Value::Bool(true));
            extra.insert("pause_reason".into(), Value::String("stopped".into()));
            let _ = self.store.append_event(session_id, Event {
                event_type: "turn_queue_paused".into(),
                queued_id: (paused_ids.len() == 1).then(|| paused_ids[0].clone()),
                extra,
                ..Default::default()
            }, 4096);
        }

        self.store.set_scheduled_job_stop_hold(session_id);
        if let Some(mb) = self.mailbox.read().clone() {
            mb.suppress_wakes_for_stop(session_id);
        }
        let mut goal_paused = false;
        if let Ok(Some(sess)) = self.store.get_session(session_id) {
            if sess.backend != Backend::Gemini {
                if let Some(mut goal) = sess.goal {
                    if goal.status != "paused" {
                        goal.status = "paused".into();
                        let _ = self.store.patch_session(session_id, &serde_json::json!({ "goal": goal }));
                        goal_paused = true;
                    }
                }
            }
        }

        let outcome = self.store.stop_active_run_and_wait(session_id, self.stop_timeout, true).await;
        drop(_stop_fence_guard);
        if outcome.timed_out {
            let mut extra = BTreeMap::new();
            extra.insert("stop_timeout".into(), Value::Bool(true));
            let _ = self.store.append_event(session_id, Event {
                event_type: "error".into(), message: Some("Stop did not finish within timeout".into()), extra, ..Default::default()
            }, 4096);
            Ok(serde_json::json!({
                "ok": false, "stopped": false, "pending": true, "timed_out": true,
                "message": "Stop is taking longer than expected; new turns remain queued while cleanup finishes."
            }))
        } else {
            // load-bearing: real provider runners (`runner_owns_event == true`) emit their own
            // authoritative `turn_stopped` carrying `run_id`; only emit a fallback marker for
            // bare mock runs without a spawned runner.
            if outcome.stopped && !outcome.runner_owns_event {
                let _ = self.store.append_event(session_id, Event {
                    event_type: "turn_stopped".into(),
                    run_id: outcome.interrupted_run_id,
                    message: Some("Stopped by user".into()),
                    ..Default::default()
                }, 4096);
            }
            // load-bearing: mirror Python `stop_turn` contract — when the session is already idle
            // (`!outcome.timed_out`), the requested terminal state is satisfied so `stopped: true`
            // lets clients clear stale local running markers; `was_running` preserves whether an
            // active run was actually interrupted.
            Ok(serde_json::json!({
                "ok": true,
                "stopped": true,
                "pending": false,
                "was_running": outcome.stopped,
                "paused_queued": paused_queued,
                "goal_paused": goal_paused,
            }))
        }
    }
}

pub async fn stop_session_fenced(store: &Arc<ServerStore>, session_id: &str) -> Result<Value, (StatusCode, Value)> {
    let owner = store.queue_owner.read().upgrade();
    if let Some(owner) = owner { return owner.stop_session_fenced(session_id).await; }
    QueueCoordinator::from_store(store.clone()).stop_session_fenced(session_id).await
}

pub fn inject_attached_files_into_prompt(
    store: &ServerStore,
    session_id: &str,
    prompt: &str,
    file_ids: &[String],
) -> String {
    let state_dir = default_state_dir(store);
    inject_attached_files_with_state_dir(store, &state_dir, session_id, prompt, file_ids)
}

fn inject_attached_files_with_state_dir(
    store: &ServerStore,
    state_dir: &std::path::Path,
    session_id: &str,
    prompt: &str,
    file_ids: &[String],
) -> String {
    if file_ids.is_empty() || prompt.contains("[Attached files]") {
        return prompt.to_string();
    }
    let mut by_id: HashMap<String, agentsdock_proto::AgentFile> = HashMap::new();
    for f in store.list_files(session_id).unwrap_or_default() {
        if !f.id.is_empty() && (f.session_id.is_empty() || f.session_id == session_id) {
            by_id.insert(f.id.clone(), f);
        }
    }
    let files_dir = state_dir.join("files").join(sanitize_segment(session_id));
    let mut seen: HashSet<String> = HashSet::new();
    let mut lines: Vec<String> = Vec::new();
    for raw_id in file_ids {
        let fid = raw_id.trim();
        if fid.is_empty() || !seen.insert(fid.to_string()) {
            continue;
        }
        let rec = by_id.get(fid).cloned().or_else(|| {
            let meta_path = files_dir.join(sanitize_segment(fid)).join("meta.json");
            std::fs::read_to_string(meta_path)
                .ok()
                .and_then(|s| serde_json::from_str::<agentsdock_proto::AgentFile>(&s).ok())
                .filter(|f| f.session_id.is_empty() || f.session_id == session_id)
        });
        let Some(rec) = rec else {
            continue;
        };
        let path = rec
            .path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| rec.source_path.as_deref().map(str::trim).filter(|s| !s.is_empty()));
        let Some(path) = path else {
            continue;
        };
        let filename = if rec.name.trim().is_empty() { "file" } else { rec.name.trim() };
        let content_type = if rec.mime_type.trim().is_empty() {
            "application/octet-stream"
        } else {
            rec.mime_type.trim()
        };
        lines.push(format!("- {path} ({filename}, {content_type})"));
    }
    if lines.is_empty() {
        return prompt.to_string();
    }
    format!(
        "{prompt}\n\n[Attached files]\n{}\nUse these local paths directly when needed.",
        lines.join("\n")
    )
}

fn queued_turn_to_request(item: QueuedTurn) -> TurnRequest {
    TurnRequest {
        prompt: item.prompt, backend: item.backend, model: item.model, effort: item.effort,
        file_ids: item.file_ids, skill_selection: item.skill_selection, display_prompt: item.display_prompt,
        purpose: item.purpose, client_request_id: item.client_request_id, client_capabilities: Vec::new(),
        chat_references: item.chat_references, team_references: item.team_references,
        shared_chat_id: item.shared_chat_id, job_id: item.job_id, digest_job_id: item.digest_job_id,
        mode: Some(item.mode), extra: item.extra,
    }
}

fn renumber_positions(list: &mut [QueuedTurn]) {
    for (idx, item) in list.iter_mut().enumerate() { item.position = (idx + 1) as i64; }
}

fn load_all_queues_from_disk(state_dir: &std::path::Path) -> HashMap<String, Vec<QueuedTurn>> {
    let mut map = HashMap::new();
    let Ok(entries) = std::fs::read_dir(state_dir.join("queues")) else { return map; };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("json") { continue; }
        if let Ok(Ok(items)) = std::fs::read_to_string(&p).map(|t| serde_json::from_str::<Vec<QueuedTurn>>(&t)) {
            if let Some(sid) = items.first().map(|t| t.session_id.clone()).filter(|s| !s.is_empty()) { map.insert(sid, items); }
        }
    }
    map
}

#[derive(Debug, Deserialize, Default)]
pub struct UpdateQueuedTurnBody {
    #[serde(default)] pub prompt: Option<String>, #[serde(default)] pub message_body: Option<String>,
    #[serde(default)] pub model: Option<Option<String>>, #[serde(default)] pub effort: Option<Option<String>>,
    #[serde(default)] pub paused: Option<bool>, #[serde(default)] pub pause_reason: Option<Option<String>>,
    #[serde(default)] pub expected_message_revision: Option<u64>, #[serde(default)] pub file_ids: Option<Vec<String>>,
    #[serde(default)] pub skill_selection: Option<Value>, #[serde(default)] pub chat_references: Option<Vec<ChatReference>>,
    #[serde(default)] pub team_references: Option<Vec<TeamReference>>,
}

#[derive(Debug, Deserialize, Default)]
pub struct MoveQueuedTurnBody {
    #[serde(default)] pub position: Option<usize>, #[serde(default)] pub direction: Option<String>,
    #[serde(default)] pub expected_adjacent_queued_id: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct SkipCrossChatBody {
    #[serde(default)] pub cross_chat_envelope_id: Option<String>,
    #[serde(default)] pub cross_chat_exchange_id: Option<String>,
    #[serde(default)] pub cross_chat_exchange_leg_id: Option<String>,
}

pub fn router(store: Arc<ServerStore>) -> Router {
    let sd = default_state_dir(&store);
    router_with_state(Arc::new(QueueCoordinator::new(store, sd)))
}

pub fn router_with_state(coord: Arc<QueueCoordinator>) -> Router {
    *coord.store.queue_owner.write() = Arc::downgrade(&coord);
    Router::new()
        .route("/api/sessions/:session_id/turns", post(post_turn_route))
        .route("/api/sessions/:session_id/queue", get(list_queue_route))
        .route("/api/sessions/:session_id/queue/:queued_id", delete(delete_queue_route).patch(patch_queue_route))
        .route("/api/sessions/:session_id/queue/:queued_id/move", post(move_queue_route))
        .route("/api/sessions/:session_id/queue/:queued_id/run-now", post(run_now_queue_route))
        .route("/api/sessions/:session_id/queue/:queued_id/skip-cross-chat-delivery", post(skip_cross_chat_route))
        .route("/api/sessions/:session_id/send-now", post(send_now_route))
        .route("/api/sessions/:session_id/stop", post(stop_session_route))
        .with_state(coord)
}

async fn post_turn_route(State(c): State<Arc<QueueCoordinator>>, Path(sid): Path<String>, headers: HeaderMap, payload: Result<Json<TurnRequest>, axum::extract::rejection::JsonRejection>) -> Response {
    if let Err(r) = check_auth(&c.store, &headers) { return r; }
    let Json(req) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    match c.admit_turn(&sid, req).await {
        Ok(rcpt) => (StatusCode::from_u16(rcpt.status_code).unwrap_or(StatusCode::OK), Json(rcpt.body)).into_response(),
        Err((s, d)) => json_error(s, d),
    }
}
async fn list_queue_route(State(c): State<Arc<QueueCoordinator>>, Path(sid): Path<String>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&c.store, &headers) { return r; }
    if c.store.get_session(&sid).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "session not found"); }
    match c.queue_snapshot(&sid) {
        Ok(items) => Json(serde_json::json!({ "queued_turns": items })).into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}
async fn delete_queue_route(State(c): State<Arc<QueueCoordinator>>, Path((sid, qid)): Path<(String, String)>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&c.store, &headers) { return r; }
    match c.delete_queued_turn(&sid, &qid).await {
        Ok(rem) => Json(serde_json::json!({ "ok": true, "removed": true, "queued_id": qid, "queued_turns": rem })).into_response(),
        Err((s, d)) => json_error(s, d),
    }
}
async fn patch_queue_route(State(c): State<Arc<QueueCoordinator>>, Path((sid, qid)): Path<(String, String)>, headers: HeaderMap, payload: Result<Json<UpdateQueuedTurnBody>, axum::extract::rejection::JsonRejection>) -> Response {
    if let Err(r) = check_auth(&c.store, &headers) { return r; }
    let Json(req) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    match c.patch_queued_turn(&sid, &qid, req).await {
        Ok((item, list)) => Json(serde_json::json!({ "ok": true, "queued_turn": item, "queued_turns": list })).into_response(),
        Err((s, d)) => json_error(s, d),
    }
}
async fn move_queue_route(State(c): State<Arc<QueueCoordinator>>, Path((sid, qid)): Path<(String, String)>, headers: HeaderMap, payload: Result<Json<MoveQueuedTurnBody>, axum::extract::rejection::JsonRejection>) -> Response {
    if let Err(r) = check_auth(&c.store, &headers) { return r; }
    let Json(req) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    match c.move_queued_turn(&sid, &qid, req).await {
        Ok(list) => Json(serde_json::json!({ "ok": true, "queued_turns": list })).into_response(),
        Err((s, d)) => json_error(s, d),
    }
}
async fn run_now_queue_route(State(c): State<Arc<QueueCoordinator>>, Path((sid, qid)): Path<(String, String)>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&c.store, &headers) { return r; }
    match c.run_queued_turn_now(&sid, &qid).await {
        Ok(rcpt) => (StatusCode::from_u16(rcpt.status_code).unwrap_or(StatusCode::OK), Json(rcpt.body)).into_response(),
        Err((s, d)) => json_error(s, d),
    }
}
async fn skip_cross_chat_route(State(c): State<Arc<QueueCoordinator>>, Path((sid, qid)): Path<(String, String)>, headers: HeaderMap, payload: Result<Json<SkipCrossChatBody>, axum::extract::rejection::JsonRejection>) -> Response {
    if let Err(r) = check_auth(&c.store, &headers) { return r; }
    let Json(req) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    match c.skip_cross_chat_delivery(&sid, &qid, req).await {
        Ok(list) => Json(serde_json::json!({ "ok": true, "skipped": true, "queued_id": qid, "queued_turns": list })).into_response(),
        Err((s, d)) => json_error(s, d),
    }
}
async fn send_now_route(State(c): State<Arc<QueueCoordinator>>, Path(sid): Path<String>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&c.store, &headers) { return r; }
    match c.send_now(&sid).await { Ok(v) => Json(v).into_response(), Err((s, d)) => json_error(s, d) }
}
async fn stop_session_route(State(c): State<Arc<QueueCoordinator>>, Path(sid): Path<String>, headers: HeaderMap) -> Response {
    if let Err(r) = check_auth(&c.store, &headers) { return r; }
    match c.stop_session_fenced(&sid).await { Ok(v) => Json(v).into_response(), Err((s, d)) => json_error(s, d) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queue_admission_idempotency_crud_steer_stop_fence_and_startup_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(dir.path().join("q.sqlite3").to_str().unwrap(), "test".into(), String::new()).unwrap());
        let sess = store.create_session(None, "Queue Chat".into(), Backend::Claude, None, None, None, None).unwrap();
        let noop: TurnLauncher = Arc::new(|st, s, rid, _| {
            let (tx, _rx) = tokio::sync::oneshot::channel();
            st.register_active_run(&s.id, &rid, tx);
        });
        let coord = Arc::new(QueueCoordinator::new(store.clone(), dir.path().to_path_buf()).with_launcher(noop.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router_with_state(coord.clone());
        tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let (base, client) = (format!("http://{}", addr), reqwest::Client::new());

        let r1 = client.post(format!("{}/api/sessions/{}/turns", base, sess.id)).json(&serde_json::json!({"prompt": "first", "client_request_id": "req-1"})).send().await.unwrap();
        assert_eq!(r1.status(), reqwest::StatusCode::OK);
        let b1: Value = r1.json().await.unwrap();
        assert_eq!(b1["queued"], false);
        let dup: Value = client.post(format!("{}/api/sessions/{}/turns", base, sess.id)).json(&serde_json::json!({"prompt": "first", "client_request_id": "req-1"})).send().await.unwrap().json().await.unwrap();
        assert_eq!(dup["event"]["id"], b1["event"]["id"]);

        let r2 = client.post(format!("{}/api/sessions/{}/turns", base, sess.id)).json(&serde_json::json!({"prompt": "second"})).send().await.unwrap();
        assert_eq!(r2.status(), reqwest::StatusCode::ACCEPTED);
        let b2: Value = r2.json().await.unwrap();
        let q1 = b2["queued_id"].as_str().unwrap().to_string();
        assert_eq!(b2["queued"], true);
        let b3: Value = client.post(format!("{}/api/sessions/{}/turns", base, sess.id)).json(&serde_json::json!({"prompt": "third"})).send().await.unwrap().json().await.unwrap();
        let q2 = b3["queued_id"].as_str().unwrap().to_string();
        assert_eq!(store.health_json().unwrap()["queued"][&sess.id], 2);

        let patched: Value = client.patch(format!("{}/api/sessions/{}/queue/{}", base, sess.id, q1)).json(&serde_json::json!({"prompt": "second-edited", "model": "opus"})).send().await.unwrap().json().await.unwrap();
        assert_eq!(patched["queued_turn"]["prompt"], "second-edited");
        assert_eq!(patched["queued_turn"]["message_edited_by_user"], true);

        let moved: Value = client.post(format!("{}/api/sessions/{}/queue/{}/move", base, sess.id, q2)).json(&serde_json::json!({"direction": "up"})).send().await.unwrap().json().await.unwrap();
        assert_eq!(moved["queued_turns"][0]["queued_id"], q2);

        coord.set_steer_hook(Some(Arc::new(|_, _| Err(ForceSendError::DeliveryUncertain("timeout".into())))));
        let unc = client.post(format!("{}/api/sessions/{}/queue/{}/run-now", base, sess.id, q2)).send().await.unwrap();
        assert_eq!(unc.status(), reqwest::StatusCode::CONFLICT);
        let ub: Value = unc.json().await.unwrap();
        assert_eq!(ub["detail"]["code"], "force_send_delivery_uncertain");
        assert_eq!(ub["detail"]["delivery_uncertain"], true);

        let sn: Value = client.post(format!("{}/api/sessions/{}/send-now", base, sess.id)).send().await.unwrap().json().await.unwrap();
        assert_eq!(sn["ok"], true);
        assert_eq!(store.health_json().unwrap()["queued"][&sess.id], 1);

        let stop_res: Value = client.post(format!("{}/api/sessions/{}/stop", base, sess.id)).send().await.unwrap().json().await.unwrap();
        assert_eq!(stop_res["ok"], true);
        assert_eq!(stop_res["stopped"], true);
        assert_eq!(stop_res["paused_queued"], 1);

        let _ = client.patch(format!("{}/api/sessions/{}/queue/{}", base, sess.id, q1)).json(&serde_json::json!({"paused": false})).send().await.unwrap();
        let recovered = QueueCoordinator::new(store.clone(), dir.path().to_path_buf()).with_launcher(noop);
        assert_eq!(recovered.recover_queued_turns_on_startup().await, 1);
        assert!(store.health_json().unwrap()["queued"].get(&sess.id).is_none());

        assert_eq!(client.delete(format!("{}/api/sessions/{}/queue/q_missing", base, sess.id)).send().await.unwrap().status(), reqwest::StatusCode::NOT_FOUND);
    }
}
