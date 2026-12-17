use crate::auth_middleware::constant_time_eq_str;
use crate::config::{agentsdock_setting, load_or_create_server_identity, RELEASE_VERSION};
use crate::pty::PtySession;
use agentsdock_core::storage::{EventPageFilter, LocalStore};
use agentsdock_core::timeline::{
    client_safe_event, client_safe_persisted_event_json, compact_event_for_bandwidth,
    is_internal_hidden_event,
};
use agentsdock_proto::{
    Backend, Event, GroupChat, Health, Job, PinnedItem, QueuedTurn, Session, Surface,
};
use anyhow::{anyhow, Result};
use chrono::Utc;
use flate2::write::GzEncoder;
use flate2::Compression;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, oneshot, watch};
use uuid::Uuid;

const PROFILE_LOCAL: &str = "server";
const MAX_EVENT_RESPONSE_LIMIT: usize = 1000;
const MAX_SESSION_BACKUPS: usize = 10;

/// Returns true only when `"output_blob"` is followed by a JSON object `{...}`, ignoring legacy
/// `"output_blob":null` keys so the raw-JSON page reader skips unnecessary `Event` deserialization.
fn has_non_null_output_blob(raw_json: &str) -> bool {
    let mut rest = raw_json;
    while let Some(idx) = rest.find("\"output_blob\"") {
        rest = &rest[idx + "\"output_blob\"".len()..];
        let trimmed = rest.trim_start();
        if let Some(after_colon) = trimmed.strip_prefix(':') {
            if after_colon.trim_start().starts_with('{') {
                return true;
            }
        }
    }
    false
}
pub const RESTART_RESUME_PURPOSE: &str = "restart_resume";
pub const RESTART_RESUME_CONTINUATION_PROMPT: &str = "AgentsServer recovered this original conversation after an unexpected restart. Continue from the existing native session state and reconcile any in-flight tool or job results without repeating completed work.";

#[derive(Debug, Clone)]
pub struct RestartResumeCandidate {
    pub session_id: String,
    pub original_run_id: String,
    pub stop_marker_seq: i64,
    pub native_session_id: String,
    pub cwd: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AbandonedForkThread {
    pub session_id: String,
    pub backend: String,
    pub provider_session_id: String,
    pub created_at: String,
}

pub fn is_agent_visible_event(ev: &Event) -> bool {
    if is_internal_hidden_event(ev) {
        return false;
    }
    match ev.event_type.as_str() {
        "assistant_text" | "assistant_message" => ev
            .text
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty()),
        "result" => ev
            .result_text
            .as_deref()
            .or(ev.text.as_deref())
            .is_some_and(|t| !t.trim().is_empty()),
        "turn_finished"
        | "turn_stopped"
        | "error"
        | "emergency_alert_raised"
        | "artifact_created"
        | "job_ran"
        | "job_finished"
        | "job_error"
        | "handoff_digest_received" => true,
        t if t.ends_with("_interaction_requested")
            || t.starts_with("cross_chat_")
            || t.starts_with("chat_conversation_message_") => true,
        _ => false,
    }
}

pub fn should_bump_session_updated_at(ev: &Event) -> bool {
    if is_internal_hidden_event(ev) {
        return false;
    }
    if ev.event_type == "assistant_text" && ev.delta == Some(true) {
        return false;
    }
    if is_agent_visible_event(ev) {
        return true;
    }
    matches!(
        ev.event_type.as_str(),
        "turn_started"
            | "turn_interrupted"
            | "turn_queued"
            | "user_message"
            | "file_uploaded"
            | "job_started"
            | "job_deferred"
            | "history_rewound"
    )
}

pub fn is_summary_push_event(event_type: &str) -> bool {
    matches!(
        event_type,
        "turn_started" | "turn_finished" | "turn_stopped" | "job_ran" | "job_finished" | "job_error"
    )
}

pub fn is_hidden_from_session_list(sess: &Session) -> bool {
    sess.extra
        .get("_fork_initializing")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || sess
            .extra
            .get("_group_chat_internal")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
}

pub fn event_files_belong_to_session(ev: &Event, session_id: &str) -> bool {
    let owner = if !session_id.trim().is_empty() {
        session_id.trim()
    } else {
        ev.session_id.trim()
    };
    if owner.is_empty() {
        return true;
    }
    for key in ["file", "artifact"] {
        if let Some(rec_sid) = ev
            .extra
            .get(key)
            .and_then(|v| v.get("session_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if rec_sid != owner {
                return false;
            }
        }
    }
    true
}

pub fn resume_interrupted_turns_from_env() -> bool {
    std::env::var("AGENTSDOCK_RESUME_INTERRUPTED_TURNS")
        .ok()
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

#[derive(Debug, Clone)]
pub struct ScheduledRunMeta {
    pub job_id: String,
    pub job_title: String,
    pub job_scheduled_run_at: Option<f64>,
    pub manual_run: bool,
}

#[derive(Debug, Clone)]
struct ReasoningStreamEntry {
    run_id: String,
    item_id: String,
    backend: String,
    phase: String,
    text: String,
    after_seq: i64,
    ts: String,
}

fn is_ephemeral_runner_event(ev: &Event) -> bool {
    matches!(ev.event_type.as_str(), "reasoning_delta" | "reasoning_done")
        || ev.extra.get("ephemeral").and_then(|v| v.as_bool()) == Some(true)
}

fn reasoning_stream_key(ev: &Event) -> (String, String) {
    let run_id = ev
        .run_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("run")
        .to_string();
    let item_id = ev
        .item_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("reasoning")
        .to_string();
    (run_id, item_id)
}

struct ActiveRunEntry {
    run_id: String,
    backend: Backend,
    cancel_tx: Option<oneshot::Sender<()>>,
    /// Present for real spawned provider tasks; becomes `true` once the runner task finishes
    /// (after emitting its terminal event and cleaning up).
    done_rx: Option<watch::Receiver<bool>>,
    /// Set when an explicit stop/interrupt has been signaled so `finish_active_run` cleans up
    /// without auto-draining the queue ahead of the caller's own stop/promotion flow.
    stopping: bool,
    // A successful tool result can be just a background launch receipt. Only the end of
    // this provider run is a reliable boundary across all transports.
    has_subagent_work: bool,
    handover_archive: Option<crate::mailbox_cross_chat::HandoverArchive>,
}

/// RAII completion handle owned by a spawned provider turn task.
/// Dropping it guarantees `active_runs` cleanup and signals any `stop_active_run_and_wait` waiter.
pub struct ActiveRunCompletion {
    store: Arc<ServerStore>,
    session_id: String,
    run_id: String,
    done_tx: watch::Sender<bool>,
}

impl Drop for ActiveRunCompletion {
    fn drop(&mut self) {
        self.store.finish_active_run(&self.session_id, &self.run_id);
        let _ = self.done_tx.send(true);
    }
}

/// RAII lock ensuring at most one rewind runs per session at a time.
pub struct SessionRewindGuard {
    store: Arc<ServerStore>,
    session_id: String,
}

impl Drop for SessionRewindGuard {
    fn drop(&mut self) {
        self.store.rewinding_sessions.lock().remove(&self.session_id);
    }
}

#[derive(Debug, Clone, Default)]
pub struct StopActiveRunOutcome {
    pub stopped: bool,
    pub runner_owns_event: bool,
    pub timed_out: bool,
    pub subagents_preserved: bool,
    pub interrupted_run_id: Option<String>,
}

#[derive(Debug, Clone)]
pub enum SessionChangeEvent {
    Summary(Session),
    Reordered(u64),
    Deleted(String),
}

pub(crate) enum SessionOrder<'a> {
    Legacy(&'a BTreeMap<String, i64>),
    Move {
        id: &'a str,
        target_id: Option<&'a str>,
        after: bool,
        direction: Option<&'a str>,
        folder: Option<&'a str>,
    },
}

pub struct ServerStore {
    #[cfg(unix)]
    pub(crate) ssh_worker: Option<crate::remote_servers_api::SshWorker>,
    local: LocalStore,
    db_path: Option<PathBuf>,
    state_dir: PathBuf,
    server_identity: String,
    server_instance_id: String,
    server_name: RwLock<String>,
    auth_token: String,
    team_hub_mgr: RwLock<Option<Weak<crate::team_hub_api::TeamHubManager>>>,
    resume_interrupted_turns: bool,
    pending_restart_resumes: Mutex<Vec<RestartResumeCandidate>>,
    quic_port: AtomicU16,
    http_port: AtomicU16,
    quic_cert_fingerprint: RwLock<Option<String>>,
    emergency_alert_counts: Mutex<HashMap<String, usize>>,
    global_lsn: AtomicU64,
    surfaces_revision: AtomicU64,
    folder_order_revision: AtomicU64,
    group_chats_revision: AtomicU64,
    idempotent_requests: Mutex<HashSet<String>>,
    /// Serializes session read-modify-write mutations (`append_event`, `patch_session`,
    /// `rewind_session`, `delete_session`, `mark_read`/`unread`, `fork_session`).
    append_lock: Mutex<()>,
    /// Fence preventing concurrent writers from resurrecting a session being deleted.
    deleting_sessions: Mutex<HashSet<String>>,
    /// Sessions currently executing a rewind; prevents concurrent duplicate provider copies.
    rewinding_sessions: Mutex<HashSet<String>>,
    /// Bounded tombstone ring of `(lsn, session_id)` for ADK2 QUIC `session_deletes` propagation.
    deleted_sessions: Mutex<Vec<(u64, String)>>,
    /// Live subprocess cancellation channels keyed by session_id.
    active_runs: Mutex<HashMap<String, ActiveRunEntry>>,
    /// Per-run scheduled-job metadata (parity with Python `RUN_METADATA`), inherited onto
    /// run-scoped provider events so desktop/mobile job cards fold completed runs accurately.
    scheduled_run_meta: Mutex<HashMap<(String, String), ScheduledRunMeta>>,
    /// Sessions explicitly stopped by the user; automatic scheduled jobs wait until user acts.
    scheduled_job_stop_holds: Mutex<HashSet<String>>,
    pub(crate) queue_owner: RwLock<Weak<crate::queue_ops::QueueCoordinator>>,
    pub(crate) jobs_owner: RwLock<Weak<crate::jobs_daemon::JobsStore>>,
    /// In-memory per-session queued-turn counts mirrored from QueueCoordinator mutations so
    /// `/api/health` never scans `state_dir/queues` on disk (prevents Lustre/NFS metadata stalls
    /// from freezing the HTTP server).
    queued_counts: RwLock<BTreeMap<String, usize>>,
    /// In-memory count of persisted scheduled jobs so `/api/health` never queries SQLite.
    jobs_count: AtomicUsize,
    /// Resolved startup default working directory so `/api/health` never stats cwd/HOME on disk.
    default_cwd: PathBuf,
    /// Active port tunnel counters enforcing global (64) & per-session (16) caps.
    active_tunnels_total: AtomicUsize,
    active_tunnels_per_session: Mutex<HashMap<String, usize>>,
    /// Persistent multi-attach PTY sessions keyed by session_id or standalone `term_<id>`.
    ptys: Mutex<HashMap<String, Arc<PtySession>>>,
    /// LSN-keyed zero-copy `Arc` read cache of full & summary sessions plus pre-serialized
    /// HTTP summary `Bytes` + ETag + per-session JSON bytes so `/api/sessions?summary=true`
    /// and ADK2 QUIC sync serve 325..1,000 sessions with zero per-request cloning or JSON work.
    sessions_cache: RwLock<Option<Arc<SessionsCacheEntry>>>,
    /// Short-TTL, revision-keyed pre-serialized `/api/health` JSON cache shared across HTTP & QUIC.
    health_cache: RwLock<Option<HealthCacheEntry>>,
    /// Per-session bounded broadcast channel: slow consumers lag & catch up from SQLite
    /// instead of blocking other viewers or disabling transport backpressure!
    event_hub: Mutex<HashMap<String, broadcast::Sender<Event>>>,
    /// Shared live pending-interaction registry for Claude, Antigravity (Gemini), Cursor, and OpenCode.
    pub provider_interactions: Arc<crate::codex_app_server::PendingInteractionRegistry>,
    /// Unified zero-copy `Arc<SafeWireEvent>` broadcast bus + `tokio::sync::watch` revision hub.
    event_bus: Arc<crate::event_bus::EventBus>,
    /// In-memory ephemeral reasoning stream accumulator keyed by `session_id -> (run_id, item_id)`.
    reasoning_streams: Mutex<HashMap<String, BTreeMap<(String, String), ReasoningStreamEntry>>>,
    reasoning_stream_revision: AtomicU64,
    summary_tx: broadcast::Sender<Session>,
    deleted_tx: broadcast::Sender<String>,
    session_change_tx: broadcast::Sender<SessionChangeEvent>,
}

#[derive(Debug, Clone)]
pub enum ProviderRewindUpdate {
    Keep,
    Clear,
    Replace(String),
    ClaudeFork {
        fork_from: String,
        resume_session_at: String,
    },
}

#[derive(Debug, Clone)]
pub struct RewindOutcome {
    pub from_seq: i64,
    pub through_seq: i64,
    pub removed_events: usize,
    pub provider_rewind: Option<String>,
    pub history_revision: i64,
    pub session: Session,
}

impl ServerStore {
    pub fn open(db_path: &str, server_name: String, auth_token: String) -> Result<Self> {
        Self::open_with_options(
            db_path,
            server_name,
            auth_token,
            resume_interrupted_turns_from_env(),
            true,
        )
    }

    /// Opens an isolated store without attaching an external `AGENTSDOCK_SSH_WORKER_DIR`
    /// manager socket from the ambient host environment (for deterministic in-process tests).
    pub fn open_isolated(db_path: &str, server_name: String, auth_token: String) -> Result<Self> {
        Self::open_with_options(
            db_path,
            server_name,
            auth_token,
            false,
            false,
        )
    }

    pub fn open_with_resume_interrupted(
        db_path: &str,
        server_name: String,
        auth_token: String,
        resume_interrupted_turns: bool,
    ) -> Result<Self> {
        Self::open_with_options(
            db_path,
            server_name,
            auth_token,
            resume_interrupted_turns,
            true,
        )
    }

    fn open_with_options(
        db_path: &str,
        server_name: String,
        auth_token: String,
        resume_interrupted_turns: bool,
        load_ssh_worker_from_env: bool,
    ) -> Result<Self> {
        let local = LocalStore::open(db_path)?;
        let (db_path_opt, state_dir) = if db_path == ":memory:" {
            (
                None,
                std::env::temp_dir()
                    .join("agentsdock-mem-state")
                    .join(Uuid::new_v4().simple().to_string()),
            )
        } else {
            let p = PathBuf::from(db_path);
            let dir = p
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            (Some(p), dir)
        };
        let db_identity = local.get_pref("server", "identity")?;
        let server_identity = if db_path_opt.is_some() {
            let id = load_or_create_server_identity(&state_dir, db_identity.as_deref())?;
            if db_identity.as_deref() != Some(id.as_str()) {
                let _ = local.set_pref("server", "identity", &id);
            }
            id
        } else {
            db_identity.unwrap_or_else(|| {
                let id = format!("srv_{}", &Uuid::new_v4().simple().to_string()[..16]);
                let _ = local.set_pref("server", "identity", &id);
                id
            })
        };
        let mut stored_lsn = local
            .get_pref("server", "global_lsn")?
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(1);
        let (summary_tx, _) = broadcast::channel(256);
        let (deleted_tx, _) = broadcast::channel(256);
        let (session_change_tx, _) = broadcast::channel(512);

        // Recover any stale `running: true` left behind by a previous process crash/restart,
        // emitting a durable `turn_stopped` marker (`recovered_after_restart: true`) atomically via
        // `append_event_tx` and enrolling eligible native sessions when
        // `AGENTSDOCK_RESUME_INTERRUPTED_TURNS=1`.
        let mut pending_restart_resumes = Vec::new();
        if let Ok(existing) = local.list_sessions(PROFILE_LOCAL) {
            for s in existing {
                if !s.running {
                    continue;
                }
                let recent = local
                    .load_events_page(PROFILE_LOCAL, &s.id, None, 64)
                    .unwrap_or_default();
                let open_start = recent
                    .iter()
                    .rev()
                    .find(|e| e.event_type == "turn_started");
                let stop_fence = s
                    .extra
                    .get("_stop_recovery_through_seq")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let native_id = crate::providers::existing_resume_id(&s);
                let valid_cwd = s
                    .cwd
                    .as_deref()
                    .map(str::trim)
                    .filter(|c| !c.is_empty() && Path::new(c).is_dir())
                    .map(ToString::to_string);

                let eligible = if resume_interrupted_turns
                    && !s.archived
                    && !s.needs_user_action
                    && s.goal.as_ref().map(|g| g.status.as_str()) != Some("paused")
                    && !crate::session_titles::is_scheduled_job_run(&s)
                    && !is_hidden_from_session_list(&s)
                {
                    if let (Some(start), Some(nid), Some(cwd_str)) =
                        (open_start, native_id.as_ref(), valid_cwd.as_ref())
                    {
                        let orig_run_id = start.run_id.as_deref().unwrap_or("");
                        let has_disallowed_grant = start.extra.contains_key("job_id")
                            || start.extra.contains_key("shared_chat_id")
                            || start.extra.contains_key("cross_chat_envelope_id")
                            || !start.chat_references.is_empty()
                            || !start.team_references.is_empty();
                        let progressed_if_repeat = if start.purpose.as_deref() == Some(RESTART_RESUME_PURPOSE) {
                            start.resumed_from_run_id.is_some()
                                && recent.iter().any(|e| {
                                    e.seq > start.seq
                                        && e.run_id.as_deref() == Some(orig_run_id)
                                        && matches!(
                                            e.event_type.as_str(),
                                            "tool_finished" | "tool_result" | "assistant_message" | "assistant_text"
                                        )
                                })
                        } else {
                            true
                        };
                        let has_final_answer = recent.iter().any(|e| {
                            e.seq > start.seq
                                && e.run_id.as_deref() == Some(orig_run_id)
                                && e.phase.as_deref() == Some("final_answer")
                        });
                        if !orig_run_id.is_empty()
                            && stop_fence < start.seq
                            && !has_disallowed_grant
                            && progressed_if_repeat
                            && !has_final_answer
                        {
                            Some((orig_run_id.to_string(), nid.clone(), cwd_str.clone()))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };

                stored_lsn += 1;
                let stop_ts = Utc::now().to_rfc3339();
                let mut stop_event = Event {
                    seq: 0,
                    id: format!("evt_{}", Uuid::new_v4().simple()),
                    session_id: s.id.clone(),
                    event_type: "turn_stopped".into(),
                    ts: stop_ts.clone(),
                    run_id: open_start.and_then(|e| e.run_id.clone()),
                    backend: Some(s.backend),
                    message: Some("Interrupted by server restart".into()),
                    recovered_after_restart: Some(true),
                    local_resume_enrolled: eligible.as_ref().map(|_| true),
                    ..Default::default()
                };
                if let Some((_, ref nid, ref cwd_str)) = eligible {
                    stop_event.extra.insert(
                        "restart_resume_binding".into(),
                        serde_json::json!({
                            "server": server_identity,
                            "native_id": nid,
                            "cwd": cwd_str,
                        }),
                    );
                }
                if let Ok((written_ev, _updated_sess)) = local.append_event_tx(
                    PROFILE_LOCAL,
                    &s.id,
                    stop_event,
                    stored_lsn,
                    |sess, ev| {
                        sess.running = false;
                        sess.latest_agent_event_seq = ev.seq;
                        sess.latest_agent_event_at = Some(ev.ts.clone());
                        sess.latest_agent_event_type = Some(ev.event_type.clone());
                    },
                ) {
                    if let Some((orig_run_id, nid, cwd_str)) = eligible {
                        pending_restart_resumes.push(RestartResumeCandidate {
                            session_id: s.id.clone(),
                            original_run_id: orig_run_id,
                            stop_marker_seq: written_ev.seq,
                            native_session_id: nid,
                            cwd: cwd_str,
                        });
                    }
                }
            }
        }

        let initial_queued_counts = load_queued_counts_from_disk(&state_dir);
        let initial_jobs_count = local.list_jobs(PROFILE_LOCAL).map(|j| j.len()).unwrap_or(0);
        let default_cwd = agentsdock_setting("AGENT_CWD")
            .map(|v| PathBuf::from(v.trim()))
            .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
            .or_else(|| std::env::current_dir().ok().filter(|p| p.is_dir()))
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_dir()))
            .unwrap_or_else(|| PathBuf::from("/"));

        Ok(Self {
            #[cfg(unix)]
            ssh_worker: if load_ssh_worker_from_env {
                crate::remote_servers_api::SshWorker::from_env()
            } else {
                None
            },
            local,
            db_path: db_path_opt,
            state_dir,
            server_identity,
            server_instance_id: format!("boot_{}", &Uuid::new_v4().simple().to_string()[..12]),
            server_name: RwLock::new(server_name),
            auth_token,
            team_hub_mgr: RwLock::new(None),
            resume_interrupted_turns,
            pending_restart_resumes: Mutex::new(pending_restart_resumes),
            quic_port: AtomicU16::new(0),
            http_port: AtomicU16::new(0),
            quic_cert_fingerprint: RwLock::new(None),
            emergency_alert_counts: Mutex::new(HashMap::new()),
            global_lsn: AtomicU64::new(stored_lsn),
            surfaces_revision: AtomicU64::new(0),
            folder_order_revision: AtomicU64::new(0),
            group_chats_revision: AtomicU64::new(0),
            idempotent_requests: Mutex::new(HashSet::new()),
            append_lock: Mutex::new(()),
            deleting_sessions: Mutex::new(HashSet::new()),
            rewinding_sessions: Mutex::new(HashSet::new()),
            deleted_sessions: Mutex::new(Vec::new()),
            active_runs: Mutex::new(HashMap::new()),
            scheduled_run_meta: Mutex::new(HashMap::new()),
            scheduled_job_stop_holds: Mutex::new(HashSet::new()),
            queue_owner: RwLock::new(Weak::new()),
            jobs_owner: RwLock::new(Weak::new()),
            queued_counts: RwLock::new(initial_queued_counts),
            jobs_count: AtomicUsize::new(initial_jobs_count),
            default_cwd,
            active_tunnels_total: AtomicUsize::new(0),
            active_tunnels_per_session: Mutex::new(HashMap::new()),
            ptys: Mutex::new(HashMap::new()),
            sessions_cache: RwLock::new(None),
            health_cache: RwLock::new(None),
            event_hub: Mutex::new(HashMap::new()),
            provider_interactions: Arc::new(crate::codex_app_server::PendingInteractionRegistry::default()),
            event_bus: Arc::new(crate::event_bus::EventBus::new()),
            reasoning_streams: Mutex::new(HashMap::new()),
            reasoning_stream_revision: AtomicU64::new(0),
            summary_tx,
            deleted_tx,
            session_change_tx,
        })
    }

    pub fn set_quic_port(&self, port: u16) {
        self.quic_port.store(port, Ordering::Release);
    }

    pub fn set_http_port(&self, port: u16) {
        self.http_port.store(port, Ordering::Release);
    }

    pub fn http_port(&self) -> u16 {
        self.http_port.load(Ordering::Acquire)
    }

    pub fn http_origin(&self) -> String {
        let port = self.http_port.load(Ordering::Acquire);
        if port > 0 {
            format!("http://127.0.0.1:{port}")
        } else {
            "http://127.0.0.1:8787".into()
        }
    }

    pub fn set_unacknowledged_emergency_counts(
        &self,
        active: &HashMap<String, Vec<crate::emergency_api::EmergencyAlertRecord>>,
    ) {
        let mut counts = self.emergency_alert_counts.lock();
        counts.clear();
        for (sid, alerts) in active {
            if !alerts.is_empty() {
                counts.insert(sid.clone(), alerts.len());
            }
        }
        drop(counts);
        self.event_bus.state().bump_emergency();
        self.event_bus.state().bump_health();
    }

    pub fn total_unacknowledged_emergency_count(&self) -> usize {
        self.emergency_alert_counts.lock().values().sum()
    }

    pub fn set_quic_cert_fingerprint(&self, fp: String) {
        *self.quic_cert_fingerprint.write() = Some(fp);
    }

    pub fn has_auth_token(&self) -> bool {
        !self.auth_token.is_empty()
    }

    pub(crate) fn auth_token(&self) -> &str {
        &self.auth_token
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    pub fn default_cwd(&self) -> PathBuf {
        self.default_cwd.clone()
    }

    pub fn active_runs_count(&self) -> usize {
        self.active_runs.lock().len()
    }

    pub fn is_session_running(&self, session_id: &str) -> bool {
        self.active_runs.lock().contains_key(session_id)
    }

    pub fn active_run_id(&self, session_id: &str) -> Option<String> {
        self.active_runs.lock().get(session_id).map(|e| e.run_id.clone())
    }

    pub fn surfaces_revision(&self) -> u64 {
        self.surfaces_revision.load(Ordering::Acquire)
    }

    pub fn set_surfaces_revision(&self, rev: u64) {
        self.surfaces_revision.store(rev, Ordering::Release);
        self.event_bus.state().bump_surfaces();
        self.event_bus.state().bump_health();
    }

    pub fn folder_order_revision(&self) -> u64 {
        self.folder_order_revision.load(Ordering::Acquire)
    }

    pub fn set_folder_order_revision(&self, rev: u64) {
        self.folder_order_revision.store(rev, Ordering::Release);
        self.event_bus.state().bump_folder_order();
        self.event_bus.state().bump_health();
    }

    pub fn group_chats_revision(&self) -> u64 {
        self.group_chats_revision.load(Ordering::Acquire)
    }

    pub fn set_group_chats_revision(&self, rev: u64) {
        self.group_chats_revision.store(rev, Ordering::Release);
    }

    pub fn acquire_port_tunnel_slot(&self, session_id: &str) -> Result<(), &'static str> {
        let mut per_sess = self.active_tunnels_per_session.lock();
        let total = self.active_tunnels_total.load(Ordering::Acquire);
        if total >= 256 {
            return Err("global port tunnel limit (256) reached");
        }
        let count = per_sess.entry(session_id.to_string()).or_insert(0);
        if *count >= 64 {
            return Err("per-session port tunnel limit (64) reached");
        }
        *count += 1;
        self.active_tunnels_total.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    pub fn release_port_tunnel_slot(&self, session_id: &str) {
        let mut per_sess = self.active_tunnels_per_session.lock();
        if let Some(c) = per_sess.get_mut(session_id) {
            if *c > 1 {
                *c -= 1;
            } else {
                per_sess.remove(session_id);
            }
        }
        let _ = self
            .active_tunnels_total
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| Some(v.saturating_sub(1)));
    }

    pub fn deleted_sessions_since_lsn(&self, after_lsn: u64) -> Vec<String> {
        if after_lsn == 0 {
            return Vec::new();
        }
        let mut merged = BTreeSet::new();
        if let Ok(persisted) = self.local.list_deleted_sessions_since(PROFILE_LOCAL, after_lsn) {
            for id in persisted {
                merged.insert(id);
            }
        }
        for (lsn, id) in self.deleted_sessions.lock().iter() {
            if *lsn > after_lsn {
                merged.insert(id.clone());
            }
        }
        merged.into_iter().collect()
    }

    pub fn load_events_by_types(&self, event_types: &[&str]) -> Result<Vec<Event>> {
        self.local.load_events_by_types(PROFILE_LOCAL, event_types)
    }

    pub fn load_session_events_by_types(
        &self,
        session_id: &str,
        event_types: &[&str],
    ) -> Result<Vec<Event>> {
        self.local
            .load_session_events_by_types(PROFILE_LOCAL, session_id, event_types)
    }

    pub fn server_identity(&self) -> &str {
        &self.server_identity
    }

    pub fn server_name(&self) -> String {
        self.server_name.read().clone()
    }

    pub fn set_server_name(&self, name: impl Into<String>) {
        let trimmed = name.into();
        if !trimmed.trim().is_empty() {
            *self.server_name.write() = trimmed;
            self.invalidate_health_cache();
        }
    }

    pub fn set_team_hub_manager(&self, mgr: Weak<crate::team_hub_api::TeamHubManager>) {
        *self.team_hub_mgr.write() = Some(mgr);
        self.invalidate_health_cache();
    }

    pub fn invalidate_health_cache(&self) {
        *self.health_cache.write() = None;
    }

    pub fn server_instance_id(&self) -> &str {
        &self.server_instance_id
    }

    pub fn authorize_token(&self, token: Option<&str>) -> bool {
        if self.auth_token.is_empty() {
            return true;
        }
        token
            .map(|t| constant_time_eq_str(t, &self.auth_token))
            .unwrap_or(false)
    }

    pub fn global_lsn(&self) -> u64 {
        self.global_lsn.load(Ordering::Acquire)
    }

    fn allocate_lsn(&self) -> u64 {
        self.global_lsn.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn invalidate_cache_and_persist_lsn(&self, lsn: u64) {
        *self.sessions_cache.write() = None;
        *self.health_cache.write() = None;
        let _ = self
            .local
            .set_pref("server", "global_lsn", &lsn.to_string());
    }

    fn bump_lsn(&self) -> u64 {
        // Order and delete transactions reserve their next LSN until SQLite commits.
        let _guard = self.append_lock.lock();
        let next = self.allocate_lsn();
        self.invalidate_cache_and_persist_lsn(next);
        next
    }

    pub fn session_count(&self) -> Result<usize> {
        Ok(self.local.list_sessions(PROFILE_LOCAL)?.len())
    }

    pub fn import_legacy_state_dir(&self, state_dir: &Path) -> Result<(usize, usize)> {
        let _guard = self.append_lock.lock();
        let res = self.local.import_legacy_state_dir(PROFILE_LOCAL, state_dir)?;
        *self.queued_counts.write() = load_queued_counts_from_disk(&self.state_dir);
        self.refresh_jobs_count();
        self.invalidate_cache_and_persist_lsn(self.allocate_lsn());
        Ok(res)
    }

    pub fn set_session_queued_count(&self, session_id: &str, count: usize) {
        let changed = {
            let mut guard = self.queued_counts.write();
            if count == 0 {
                guard.remove(session_id).is_some()
            } else {
                guard.insert(session_id.to_string(), count) != Some(count)
            }
        };
        if changed {
            self.invalidate_health_cache();
        }
    }

    pub fn set_jobs_count(&self, count: usize) {
        if self.jobs_count.swap(count, Ordering::AcqRel) != count {
            self.invalidate_health_cache();
        }
    }

    pub fn refresh_jobs_count(&self) {
        let count = self.local.list_jobs(PROFILE_LOCAL).map(|j| j.len()).unwrap_or(0);
        self.set_jobs_count(count);
    }

    fn queued_counts_snapshot(&self) -> BTreeMap<String, usize> {
        // load-bearing: read only in-memory counts; scanning state_dir/queues on /api/health
        // blocks on shared filesystems (e.g. Lustre MDT failover) and stalls clients.
        self.queued_counts.read().clone()
    }

    pub fn health(&self) -> Result<Health> {
        let (active_sessions, active_runs): (Vec<String>, Vec<serde_json::Value>) = {
            let guard = self.active_runs.lock();
            let mut sids = Vec::with_capacity(guard.len());
            let mut runs = Vec::with_capacity(guard.len());
            for (sid, entry) in guard.iter() {
                sids.push(sid.clone());
                runs.push(serde_json::json!({
                    "session_id": sid,
                    "run_id": entry.run_id,
                    "backend": entry.backend.as_str(),
                }));
            }
            sids.sort();
            (sids, runs)
        };
        let active_count = active_sessions.len();
        let queued = self.queued_counts_snapshot();
        let qport = self.quic_port.load(Ordering::Acquire);
        let qfp = self.quic_cert_fingerprint.read().clone();
        let tunnel_status = crate::port_tunnel::port_tunnel_status(self);

        let mut caps = BTreeMap::new();
        caps.insert(
            "adk2_quic_v1".into(),
            serde_json::json!({
                "available": qport > 0,
                "version": 1,
                "port": qport,
                "quic_port": qport,
                "cert_fingerprint_sha256": qfp,
            }),
        );
        caps.insert(
            "connect_proof_v1".into(),
            serde_json::json!({
                "available": self.has_auth_token(),
                "version": 1,
                "path": crate::host_monitor::CONNECT_PROOF_PATH,
            }),
        );
        caps.insert("stateful_zstd_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert("skeleton_events_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert("vt100_screen_diff_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert("session_prefetch_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert(
            "session_summary_events_v1".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "protocol": "agentsdock-session-summaries-v1",
                "stream_path": "/api/session-summaries/events"
            }),
        );
        caps.insert(
            "websocket_auth_v1".into(),
            serde_json::json!({
                "available": true,
                "required": false,
                "version": 1,
                "event_protocol": "agentsdock-events-v1",
                "terminal_protocol": "agentsdock-terminal-v1"
            }),
        );
        caps.insert("surfaces_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert(
            "folder_order_v1".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "path": "/api/folders/order",
                "stream_protocol": "agentsdock-session-summaries-v2"
            }),
        );
        caps.insert(
            "timeline_pins_v1".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "max_items_per_session": crate::pins_api::MAX_TIMELINE_PINS_PER_SESSION
            }),
        );
        caps.insert(
            "pinned_items".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "max_items_per_session": crate::pins_api::MAX_TIMELINE_PINS_PER_SESSION
            }),
        );
        caps.insert("scheduled_jobs_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert(
            "scheduled_jobs".into(),
            serde_json::json!({
                "available": true,
                "required": false,
                "message": "Scheduled jobs run in their chat or, when standalone, each in a new chat.",
                "action": null,
                "version": 6,
                "context_modes": ["chat", "standalone"],
                "default_context_mode": "chat",
                "features": {
                    "rrule": true,
                    "one_shot": true,
                    "manual_run": true,
                    "chat_references": true,
                    "team_references": true,
                    "direct_message_mentions": false,
                    "route_mentions": true,
                    "route_hint_mentions": true,
                    "next_run_reset": true,
                    "interval_next_run_reanchors": true,
                    "standalone_runs_open_new_chat": true,
                    "archive_successful_runs": true
                }
            }),
        );
        caps.insert(
            "provider_jobs_access_control_v1".into(),
            serde_json::json!({
                "available": self.has_auth_token(),
                "required": false,
                "message": if self.has_auth_token() {
                    "Per-chat provider scheduled-jobs access control is available."
                } else {
                    "Provider scheduled-jobs access control requires an authenticated AgentsServer configuration."
                },
                "action": if self.has_auth_token() {
                    serde_json::Value::Null
                } else {
                    serde_json::Value::String("Configure an AgentsServer client token.".into())
                },
                "version": 1,
                "modes": ["full", "read_only", "blocked"],
                "default": "full"
            }),
        );
        caps.insert(
            "session_rewind_v1".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "supported_backends": ["claude", "codex", "cursor", "gemini", "opencode"],
                "checkpoint_restore": true,
                "steer_backends": ["claude"]
            }),
        );
        caps.insert("workspace_v6".into(), serde_json::json!({ "available": true, "version": 6 }));
        caps.insert(
            "workspace_files".into(),
            serde_json::json!({
                "available": true,
                "version": 6,
                "max_text_file_bytes": 16 * 1024 * 1024,
                "absolute_file_transfers": true
            }),
        );
        caps.insert("working_directory_completion".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert("workspace_git_v1".into(), serde_json::json!({ "available": true, "version": 1, "engine": "gix" }));
        caps.insert("terminal_tmux_v1".into(), serde_json::json!({ "available": true, "version": 1, "engine": "native_mux" }));
        caps.insert("tmux".into(), serde_json::json!({ "available": true, "native_mux": true }));
        caps.insert(
            "rust_native_v2".into(),
            serde_json::json!({
                "available": true,
                "version": 2,
                "event_bus": "arc_safe_wire_watch",
                "meta_db": "unified_wal_pool",
                "git_engine": "gix",
                "canvas_compiler": "oxc",
                "helper_transport": "uds_0600",
                "terminal_mux": "native_inproc",
                "federation_transport": "quic_mux"
            }),
        );
        caps.insert(
            "port_forwarding_v1".into(),
            serde_json::json!({
                "available": true,
                "required": false,
                "version": 1,
                "message": "Authenticated session-lifecycle-scoped loopback proxying is available.",
                "action": null,
                "path_template": "/api/sessions/{session_id}/ports/{port}/tunnel/ws",
                "websocket_path_template": "/api/sessions/{session_id}/ports/{port}/tunnel/ws",
                "websocket_protocol": crate::port_tunnel::PORT_TUNNEL_PROTOCOL,
                "transport": "binary_websocket",
                "destination_host": "127.0.0.1",
                "minimum_port": 1024,
                "ssh_port": 22,
                "maximum_port": 65535,
                "max_active_connections": 256,
                "max_active_connections_per_session": 64,
                "max_client_frame_bytes": 1048576,
                "port_tunnel_status": tunnel_status,
            }),
        );
        caps.insert("browser_tunnel_hosts_v1".into(), serde_json::json!({ "available": true }));
        caps.insert("atomic_checkpoint_rewind_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert("adk2_quic_push_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert(
            "local_interrupted_turn_resume_v1".into(),
            serde_json::Value::Bool(self.resume_interrupted_turns),
        );
        caps.insert("provider_commands_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert(
            "local_provider_commands_v1".into(),
            serde_json::json!({
                "available": true,
                "required": false,
                "version": 1,
                "endpoint": "/api/sessions/{session_id}/provider-commands",
                "supported_backends": ["codex", "claude", "opencode"],
                "message": "Session-scoped provider commands are available.",
                "action": null
            }),
        );
        caps.insert("runtime_cli_updates_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert("codex_interactive_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert(
            "codex_controls".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "interactive_client_capability": crate::process_guard::CODEX_INTERACTIVE_CLIENT_CAPABILITY,
                "permission_modes": ["default", "workspace-write", "read-only", "danger-full-access"],
                "features": { "goals": true, "background_terminals": true, "review": true, "compact": true, "rollback": true }
            }),
        );
        caps.insert(
            "codex_provider_v1".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "per_chat": true,
                "per_chat_models": true,
                "model_discovery": true,
                "model_compatibility": true
            }),
        );
        caps.insert("claude_sdk_interactive_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert(
            "claude_controls".into(),
            serde_json::json!({
                "available": true,
                "version": 3,
                "interactive_client_capability": crate::process_guard::CLAUDE_SDK_INTERACTIVE_CLIENT_CAPABILITY,
                "permission_modes": crate::claude_runner::CLAUDE_PERMISSION_MODES,
                "features": {
                    "native_steer": false,
                    "force_send": true,
                    "interrupt": true,
                    "approvals": true,
                    "questions": true,
                    "permission_mode_control": true,
                    "permission_modes": true,
                    "context_usage_refresh": true,
                    "mcp_management": true,
                    "goals": true,
                    "compact": true
                }
            }),
        );
        caps.insert("claude_send_now_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert("session_interactions_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert(
            "cursor_controls".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "permission_modes": crate::cursor_runner::CURSOR_PERMISSION_MODES,
                "features": { "goals": true, "questions": true }
            }),
        );
        caps.insert(
            "cursor_backend".into(),
            serde_json::json!({
                "available": true,
                "version": 2,
                "permission_modes": crate::cursor_runner::CURSOR_PERMISSION_MODES
            }),
        );
        caps.insert(
            "gemini_backend".into(),
            serde_json::json!({ "available": true, "version": 1, "native_resume": true, "goals": true, "questions": true }),
        );
        caps.insert(
            "opencode_backend".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "permission_modes": crate::opencode_runner::OPENCODE_PERMISSION_MODES
            }),
        );
        caps.insert(
            "local_session_import_v1".into(),
            serde_json::json!({
                "available": true,
                "required": false,
                "message": "Bounded local session import is available.",
                "action": null,
                "version": 1,
                "max_batch_items": 50,
                "max_list_items": 200,
                "backend_filter": true
            }),
        );
        caps.insert(
            "local_session_import_cursor_v1".into(),
            serde_json::json!({
                "available": true,
                "required": false,
                "message": "Cursor local session import is available.",
                "action": null,
                "version": 1,
                "history_mode": "initial_text_snapshot"
            }),
        );
        caps.insert(
            "local_session_import_gemini_v1".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "history_mode": "initial_text_snapshot"
            }),
        );
        caps.insert("background_activity_v1".into(), serde_json::json!({ "available": true, "claude_tasks": true }));
        caps.insert(
            "subagent_limit_v1".into(),
            serde_json::json!({ "available": true, "version": 1, "backends": ["codex", "claude"] }),
        );

        // Wave 2 Domain E/F/G capabilities
        static CANVAS_CAP_CACHE: OnceLock<serde_json::Value> = OnceLock::new();
        let canvas_cap = CANVAS_CAP_CACHE
            .get_or_init(|| {
                let rd = crate::canvas_api::discover_runtime_dir();
                let cap = crate::canvas_api::capability(rd.as_deref());
                serde_json::to_value(cap).unwrap_or_else(|_| serde_json::json!({
                    "available": false,
                    "version": 1,
                    "runtime_version": null,
                    "comments": true,
                    "source_edit": true
                }))
            })
            .clone();
        caps.insert("canvas_v1".into(), canvas_cap);
        caps.insert("side_questions".into(), crate::side_chat::capability());
        caps.insert(
            "public_chat_shares_v1".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "snapshot_pages": true,
                "bearer_links": true,
                "unlock_cookie": true
            }),
        );
        caps.insert(
            "interactive_chat_shares_v1".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "sse_events": true,
                "uploads": true,
                "controls": true
            }),
        );
        let live_unack_emergencies = self.total_unacknowledged_emergency_count();
        caps.insert(
            "agent_emergency_alerts_v1".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "max_message_chars": crate::emergency_api::EMERGENCY_MESSAGE_MAX_CHARS,
                "max_requests_per_run": crate::emergency_api::EMERGENCY_REQUESTS_PER_RUN,
                "max_active_alerts": crate::emergency_api::EMERGENCY_ACTIVE_ALERT_LIMIT,
                "stream_path": "/api/emergency-alerts/events",
                "stream_protocol": crate::emergency_api::EMERGENCY_WEBSOCKET_PROTOCOL,
                "unacknowledged_emergency_count": live_unack_emergencies
            }),
        );
        caps.insert(
            "group_chats_v1".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "dispatch_protocol": 1,
                "cross_server": self.has_auth_token(),
                "stream_protocol": "agentsdock-session-summaries-v3",
                "max_relay_rounds_default": crate::group_chats_api::DEFAULT_MAX_RELAY_ROUNDS,
                "max_relay_rounds_limit": crate::group_chats_api::MAX_MAX_RELAY_ROUNDS
            }),
        );
        let cross_chat_cap = serde_json::json!({
            "available": true,
            "required": false,
            "message": "Secure same-server cross-chat conversations, instructions, and final-result handoffs are available.",
            "action": serde_json::Value::Null,
            "version": 13,
            "mailbox": true,
            "live_exchanges": true,
            "handover_template": true,
            "digest": true,
            "actions": ["route", "request_reply", "instruction"],
            "default_action": "route",
            "artifact_grants": false,
            "supported_target_backends": ["codex", "claude", "cursor", "gemini"],
            "features": {
                "direct_message_mentions": false,
                "route_mentions": true,
                "route_hint_mentions": true,
                "durable_route_grants": true,
                "async_route_v1": true,
                "chat_mailbox_v1": true,
                "async_queued_message_controls": true,
                "agent_cross_chat_routes": true,
                "agent_ambient_local_handoffs": false,
                "configured_route_async_request_reply": true,
                "configured_route_live_request_reply": true,
                "configured_route_request_reply_default": "live",
                "live_same_server_request_reply": true,
                "live_wait_timeout_async_fallback": false,
                "live_wait_restart_async_fallback": true,
                "exact_queued_delivery_skip": true,
                "exact_queued_delivery_reorder": true,
                "secure_peer_fifo_barriers": false,
                "secure_peer_agent_relay": false,
                "cross_server_delivery": "team_network_inbox_only",
                "cross_server_chat_references": true,
                "handover_template": true,
                "handover_archive_routes": true,
                "new_agent_handover_and_archive": true
            },
            "agent_routes": {
                "policy": "default_deny",
                "same_server_only": true,
                "client_capability": "agent_cross_chat_routes_v2",
                "durable": true,
                "directional": true,
                "revoke_requires_revision": true,
                "max_routes_per_chat": serde_json::Value::Null,
                "actions": ["instruction", "request_reply"],
                "default_actions": ["instruction", "request_reply"],
                "transcript_access": false,
                "async_route_v1": {
                    "available": true,
                    "client_capability": "chat_conversation_async_route_v1",
                    "mode": "async_route_v1",
                    "delivery": "mailbox",
                    "automatic_final_response": false
                },
                "chat_mailbox_v1": {
                    "available": true,
                    "delivery": "mailbox",
                    "automatic_execution": true,
                    "wake_policy": "idle_only"
                }
            }
        });
        caps.insert("cross_chat_handoff_v1".into(), cross_chat_cap.clone());
        caps.insert("cross_chat_handoffs_v1".into(), cross_chat_cap);
        caps.insert(
            "cross_server_mail_v1".into(),
            serde_json::json!({
                "available": self.has_auth_token(),
                "version": 1,
                "attachments": true
            }),
        );
        let active_team_hub = self.team_hub_mgr.read().as_ref().and_then(Weak::upgrade);
        let hints_enabled = self.has_auth_token();
        let hint_hub_id = crate::team_hub_db::compute_hub_id(&self.server_identity);
        let hint_team_id = active_team_hub
            .as_ref()
            .and_then(|mgr| mgr.active_team_id())
            .unwrap_or_else(|| "default".to_string());
        let hint_mailbox = if hints_enabled {
            serde_json::json!({
                "hub_id": hint_hub_id,
                "team_id": hint_team_id,
                "recipient_server_id": self.server_identity,
            })
        } else {
            serde_json::Value::Null
        };
        // Exact keys required by Electron parseTeamMailHintsCapability & parseTeamActivityHintsCapability.
        caps.insert(
            "team_mail_hints_v1".into(),
            serde_json::json!({
                "enabled": hints_enabled,
                "version": 1,
                "websocket_path": "/api/team-mail-hints/events",
                "websocket_protocol": crate::team_mail_hints::MAIL_HINTS_PROTOCOL_V1,
                "mailbox_coverage": true,
                "mailbox": hint_mailbox
            }),
        );
        caps.insert(
            "team_mail_hints_v2".into(),
            serde_json::json!({
                "enabled": hints_enabled,
                "version": 2,
                "websocket_path": "/api/team-mail-hints/events",
                "websocket_protocol": crate::team_mail_hints::MAIL_HINTS_PROTOCOL_V2,
                "mailbox_coverage": true,
                "bulletin_coverage": true,
                "mailbox": hint_mailbox
            }),
        );
        caps.insert(
            "agent_team_mail_v1".into(),
            serde_json::json!({
                "available": self.has_auth_token(),
                "version": 1,
                "explicit_command": "/mail",
                "max_sends_per_run": crate::team_mail_hints::TEAM_MAIL_SEND_LIMIT,
                "max_body_bytes": crate::team_mail_hints::TEAM_MAIL_BODY_MAX_BYTES
            }),
        );
        let mut agent_team_cap = serde_json::json!({
            "available": self.has_auth_token(),
            "version": 2,
            "helper": "team",
            "mention_sigil": "@@",
            "read_always": true,
            "send_requires_mention": true,
            "max_sends_per_run": crate::team_mail_hints::TEAM_SEND_LIMIT,
            "max_attachments_per_send": crate::team_mail_hints::TEAM_ATTACHMENT_LIMIT,
            "max_body_bytes": crate::team_mail_hints::TEAM_BODY_MAX_BYTES
        });
        caps.insert("agent_team_v2".into(), agent_team_cap.clone());
        // The desktop validates the v1 fields before accepting the entire health response.
        agent_team_cap["version"] = serde_json::json!(1);
        agent_team_cap["recipient_kinds"] = serde_json::json!(["server", "human", "all"]);
        agent_team_cap["reference_kinds"] = serde_json::json!(["recipient", "skill"]);
        caps.insert("agent_team_messages_v1".into(), agent_team_cap);
        let mut remotes = serde_json::json!({
            "available": self.has_auth_token(),
            "required": false,
            "version": 1,
            "admin_path": crate::remote_servers_api::ADMIN_PATH,
            "proxy_prefix": crate::remote_servers_api::PROXY_PREFIX,
            "ssh_available": true,
            "update_all_hub_first": true,
            "ids": [],
            "hidden": [],
            "names": [],
            "delegated_hub": null
        });
        #[cfg(unix)]
        if let Some(worker) = &self.ssh_worker {
            let records = worker.records();
            remotes["ids"] = serde_json::json!(records.iter().map(|r| &r.id).collect::<Vec<_>>());
            remotes["hidden"] = serde_json::json!(records.iter().filter(|r| r.hidden).map(|r| &r.id).collect::<Vec<_>>());
            remotes["names"] = serde_json::json!(records.iter().map(|r| &r.name).collect::<Vec<_>>());
        }
        caps.insert("remote_servers_v1".into(), remotes);
        let (team_hub_cap, team_hub_host_control_cap) = if let Some(ref mgr) = active_team_hub {
            (
                mgr.team_hub_capability_v1(),
                mgr.team_hub_host_control_capability_v1(),
            )
        } else {
            (
                serde_json::json!({
                    "available": false,
                    "designated_host": false,
                    "version": 1,
                    "base_path": null,
                    "hub_id": null,
                    "host_server_identity": null,
                    "transport": null,
                    "hub_url": null,
                    "routes": [],
                    "message": if self.has_auth_token() { "Team Hub host is not enabled on this server." } else { "Team Hub requires authenticated AgentsServer mode." },
                    "action": null
                }),
                serde_json::json!({
                    "available": self.has_auth_token(),
                    "version": 1,
                    "enabled": false,
                    "can_enable": self.has_auth_token(),
                    "can_disable": false,
                    "server_bootstrap": self.has_auth_token(),
                    "rename_existing_host": self.has_auth_token(),
                    "required": false,
                    "status_path": "/api/admin/team-hub/host",
                    "enable_path": "/api/admin/team-hub/host/enable",
                    "disable_path": "/api/admin/team-hub/host/disable",
                    "message": if self.has_auth_token() { "Team Hub host control is available." } else { "Team Hub host control requires authenticated AgentsServer mode." },
                    "action": null
                }),
            )
        };
        caps.insert("team_hub_v1".into(), team_hub_cap);
        caps.insert("team_hub_host_control_v1".into(), team_hub_host_control_cap);
        let secure_peers_cap = serde_json::json!({
            "available": self.has_auth_token(),
            "version": 1,
            "control_path": format!("{}/status", crate::secure_peer_api::SECURE_PEERS_PREFIX),
            "proxy_prefix": "/api/team-hub-secure"
        });
        caps.insert("secure_peers_v1".into(), secure_peers_cap.clone());
        caps.insert("secure_peer_v1".into(), secure_peers_cap);
        caps.insert(
            "server_restart".into(),
            serde_json::json!({
                "available": self.has_auth_token(),
                "required": false,
                "version": 2,
                "message": "Managed server restart is available.",
                "action": null,
                "path": "/api/admin/restart",
                "force_restart": true,
                "force_confirmation_required": true,
                "blocker_snapshot": null
            }),
        );
        caps.insert(
            "server_updates".into(),
            serde_json::json!({
                "available": true,
                "version": 11,
                "tracks": ["stable", "beta"],
                "path": "/api/admin/update"
            }),
        );
        caps.insert(
            "execution_split_v1".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "status_path": "/api/admin/execution/status",
                "maintenance_path": "/api/admin/execution/maintenance"
            }),
        );

        let jobs_count = self.jobs_count.load(Ordering::Acquire);
        let default_cwd = self.default_cwd.to_string_lossy().to_string();

        Ok(Health {
            ok: true,
            server_identity: Some(self.server_identity.clone()),
            server_name: Some(self.server_name()),
            server_instance_id: Some(self.server_instance_id.clone()),
            server_version: Some(RELEASE_VERSION.into()),
            api_contract_version: 28,
            global_lsn: self.global_lsn(),
            quic_port: if qport > 0 { Some(qport) } else { None },
            active: active_sessions.clone(),
            active_count,
            active_runs,
            active_sessions,
            queued,
            surfaces_revision: self.surfaces_revision(),
            folder_order_revision: self.folder_order_revision(),
            group_chats_revision: self.group_chats_revision(),
            state_dir: Some(self.state_dir.to_string_lossy().to_string()),
            default_backend: Some(
                agentsdock_setting("DEFAULT_BACKEND")
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "claude".into()),
            ),
            default_cwd: Some(default_cwd),
            auth_required: !self.auth_token.is_empty(),
            managed_updates: false,
            websocket_runtime: true,
            websocket_runtime_version: Some(1),
            jobs: Some(serde_json::json!({ "count": jobs_count })),
            job_guard: Some(serde_json::json!({
                "min_available_mem_mb": crate::jobs_daemon::DEFAULT_JOB_MIN_AVAILABLE_MEM_MB,
                "max_active_runs": crate::jobs_daemon::DEFAULT_JOB_MAX_ACTIVE_RUNS,
            })),
            host_health_log: Some(serde_json::json!({
                "path": self.state_dir.join("host_health.jsonl").to_string_lossy(),
                "max_bytes": crate::host_monitor::configured_host_health_max_bytes(),
            })),
            capabilities: caps,
            runtimes: crate::providers::runtime_diagnostics_snapshot(),
            ..Default::default()
        })
    }

    pub fn health_json(&self) -> Result<serde_json::Value> {
        let h = self.health()?;
        let mut val = serde_json::to_value(&h)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("version".into(), serde_json::json!(RELEASE_VERSION));
            obj.insert(
                "port_tunnel_status".into(),
                crate::port_tunnel::port_tunnel_status(self),
            );
            obj.insert(
                "unacknowledged_emergency_count".into(),
                serde_json::json!(self.total_unacknowledged_emergency_count()),
            );
        }
        Ok(val)
    }

    fn health_cache_key(&self) -> HealthCacheKey {
        HealthCacheKey {
            lsn: self.global_lsn(),
            active_count: self.active_runs.lock().len(),
            tunnels_total: self.active_tunnels_total.load(Ordering::Acquire),
            surfaces_rev: self.surfaces_revision(),
            folder_rev: self.folder_order_revision(),
            group_rev: self.group_chats_revision(),
            unack_emergencies: self.total_unacknowledged_emergency_count(),
            quic_port: self.quic_port.load(Ordering::Acquire),
        }
    }

    /// Fast lock-only lookup for hot `/api/health` responses; callers can fall back to
    /// `spawn_blocking(|| store.health_json_bytes())` on a cache miss so slow disk/runtime probes
    /// never block Tokio async worker threads.
    pub fn health_json_bytes_if_cached(&self) -> Option<axum::body::Bytes> {
        let key = self.health_cache_key();
        let guard = self.health_cache.read();
        let entry = guard.as_ref()?;
        (entry.key == key && entry.cached_at.elapsed() < Duration::from_millis(250))
            .then(|| entry.json_bytes.clone())
    }

    /// Cached pre-serialized `/api/health` JSON bytes shared by HTTP `/api/health` and ADK2 QUIC
    /// `SyncDeltaBatch`, invalidated immediately on any revision/LSN/active-run/emergency change
    /// and bounded to a 250ms TTL so queue/jobs counts stay fresh with zero per-request overhead.
    pub fn health_json_bytes(&self) -> Result<axum::body::Bytes> {
        if let Some(cached) = self.health_json_bytes_if_cached() {
            return Ok(cached);
        }
        let key = self.health_cache_key();
        let val = self.health_json()?;
        let bytes = axum::body::Bytes::from(serde_json::to_vec(&val)?);
        *self.health_cache.write() = Some(HealthCacheEntry {
            key,
            cached_at: Instant::now(),
            json_bytes: bytes.clone(),
        });
        Ok(bytes)
    }

    pub fn create_session(
        &self,
        id: Option<String>,
        title: String,
        backend: Backend,
        folder: Option<String>,
        cwd: Option<String>,
        model: Option<String>,
        effort: Option<String>,
    ) -> Result<Session> {
        self.create_session_with_provider(id, title, backend, folder, cwd, model, effort, None)
    }

    pub(crate) fn create_session_with_provider(
        &self, id: Option<String>, title: String, backend: Backend, folder: Option<String>,
        cwd: Option<String>, model: Option<String>, effort: Option<String>, provider: Option<&serde_json::Value>,
    ) -> Result<Session> {
        let _guard = self.append_lock.lock();
        let sid = id.unwrap_or_else(|| format!("sess_{}", &Uuid::new_v4().simple().to_string()[..16]));
        if self.deleting_sessions.lock().contains(&sid) {
            return Err(anyhow!("session is being deleted: {}", sid));
        }
        self.local.check_new_session_id(PROFILE_LOCAL, &sid)?;
        let lsn = self.allocate_lsn();
        let now = Utc::now().to_rfc3339();
        let is_placeholder = crate::session_titles::is_placeholder_creation_title(&title);
        let resolved_title = if title.trim().is_empty() {
            "New chat".to_string()
        } else {
            title
        };
        let mut extra = BTreeMap::new();
        extra.insert("auto_title_enabled".into(), serde_json::Value::Bool(true));
        extra.insert(
            "codex_approval_policy".into(),
            serde_json::Value::String(crate::codex_app_server::CODEX_DEFAULT_APPROVAL_POLICY.into()),
        );
        extra.insert(
            "codex_sandbox_mode".into(),
            serde_json::Value::String(crate::codex_app_server::CODEX_DEFAULT_SANDBOX_MODE.into()),
        );
        extra.insert(
            "claude_permission_mode".into(),
            serde_json::Value::String(crate::claude_runner::CLAUDE_DEFAULT_PERMISSION_MODE.into()),
        );
        extra.insert(
            "cursor_permission_mode".into(),
            serde_json::Value::String(crate::cursor_runner::CURSOR_DEFAULT_PERMISSION_MODE.into()),
        );
        extra.insert("gemini_permission_mode".into(), serde_json::Value::String("full_access".into()));
        extra.insert("opencode_permission_mode".into(), serde_json::Value::String("full_access".into()));
        if is_placeholder {
            extra.insert("_title_source".into(), serde_json::Value::String("placeholder".into()));
            extra.insert(
                "_title_auto_value".into(),
                serde_json::Value::String(resolved_title.clone()),
            );
        } else {
            extra.insert("_title_source".into(), serde_json::Value::String("manual".into()));
        }
        let mut sess = Session {
            id: sid,
            title: resolved_title,
            folder: Some(
                folder
                    .map(|f| f.trim().to_string())
                    .filter(|f| !f.is_empty())
                    .unwrap_or_else(|| "General".into()),
            ),
            cwd,
            backend,
            model,
            effort,
            created_at: Some(now.clone()),
            updated_at: Some(now),
            global_lsn: lsn,
            extra,
            ..Default::default()
        };
        // A custom chat must never be visible to a concurrent dispatcher as an ordinary account.
        if let Some(choice) = provider {
            crate::codex_provider::bind_session(&self.state_dir, &mut sess, choice)?;
        }
        self.local.upsert_session(PROFILE_LOCAL, &sess)?;
        self.invalidate_cache_and_persist_lsn(lsn);
        self.broadcast_summary(sess.clone());
        drop(_guard);
        let _ = crate::canvas_api::provision_session_canvas_dir(&self.state_dir, &sess.id);
        Ok(sess)
    }

    fn ensure_sessions_cache(&self) -> Result<Arc<SessionsCacheEntry>> {
        let cache = self.sessions_cache.read();
        let cur_lsn = self.global_lsn();
        if let Some(entry) = cache.as_ref() {
            if entry.lsn == cur_lsn {
                return Ok(Arc::clone(entry));
            }
        }
        // The runner can still own its admission slot after the terminal event committed.
        // HTTP and QUIC must both cache the persisted flag paired with that event.
        let mut full: Vec<Session> = self
            .local
            .list_sessions(PROFILE_LOCAL)?
            .into_iter()
            .filter(|s| !is_hidden_from_session_list(s))
            .collect();
        drop(cache);
        full.sort_by(|a, b| {
            a.archived
                .cmp(&b.archived)
                .then_with(|| (!a.pinned).cmp(&(!b.pinned)))
                .then_with(|| {
                    a.folder
                        .as_deref()
                        .unwrap_or("General")
                        .to_lowercase()
                        .cmp(&b.folder.as_deref().unwrap_or("General").to_lowercase())
                })
                .then_with(|| a.sort_order.cmp(&b.sort_order))
                .then_with(|| a.created_at.as_deref().unwrap_or("").cmp(b.created_at.as_deref().unwrap_or("")))
                .then_with(|| a.id.cmp(&b.id))
        });
        let summary: Vec<Session> = full.iter().map(public_session_summary).collect();
        let summary_vec = serde_json::to_vec(&serde_json::json!({ "sessions": &summary }))?;
        let summary_http_etag = format!(
            "W/\"{}\"",
            hex::encode(&Sha256::digest(&summary_vec)[..16])
        );
        let summary_http_gzip = {
            let mut enc = GzEncoder::new(Vec::with_capacity(summary_vec.len() / 5), Compression::fast());
            let _ = enc.write_all(&summary_vec);
            axum::body::Bytes::from(enc.finish().unwrap_or_default())
        };
        let summary_http_json = axum::body::Bytes::from(summary_vec);
        let summary_per_item_json: Vec<(u64, Vec<u8>)> = summary
            .iter()
            .filter_map(|s| serde_json::to_vec(s).ok().map(|b| (s.global_lsn, b)))
            .collect();
        let entry = Arc::new(SessionsCacheEntry {
            lsn: cur_lsn,
            full,
            summary,
            summary_http_json,
            summary_http_gzip,
            summary_http_etag,
            summary_per_item_json,
        });
        *self.sessions_cache.write() = Some(Arc::clone(&entry));
        Ok(entry)
    }

    pub(crate) fn apply_session_order(&self, change: SessionOrder<'_>) -> Result<Option<Vec<Session>>> {
        let _guard = self.append_lock.lock();
        // session_orders.json is a one-time migration source. After a successful import or
        // drag the DB owns the ranks, including later explicit sort_order patches.
        if matches!(change, SessionOrder::Legacy(_))
            && self.local.get_pref(PROFILE_LOCAL, "applied_session_order")?.is_some()
        {
            return Ok(None);
        }
        let mut sessions = self.local.list_sessions(PROFILE_LOCAL)?;
        let mut moved = None;
        if let SessionOrder::Move { id, target_id, after, direction, folder } = change {
            sessions.retain(|s| !is_hidden_from_session_list(s));
            sessions.sort_by(|a, b| a.sort_order.cmp(&b.sort_order)
                .then_with(|| a.created_at.cmp(&b.created_at)).then_with(|| a.id.cmp(&b.id)));
            let Some(idx) = sessions.iter().position(|s| s.id == id) else { return Ok(None) };
            let mut item = sessions.remove(idx);
            let dest = if let Some(target) = target_id {
                let pos = sessions.iter().position(|s| s.id == target).unwrap_or(sessions.len());
                (pos + usize::from(after)).min(sessions.len())
            } else {
                match direction {
                    Some("up") => idx.saturating_sub(1),
                    Some("down") => (idx + 1).min(sessions.len()),
                    _ => idx,
                }
            };
            if let Some(folder) = folder.map(str::trim).filter(|f| !f.is_empty() && Some(*f) != item.folder.as_deref()) {
                item.folder = Some(folder.to_owned());
                item.updated_at = Some(Utc::now().to_rfc3339());
                moved = Some(dest);
            }
            sessions.insert(dest, item);
        }
        let next = self.global_lsn() + 1;
        let mut changed = Vec::new();
        for (i, session) in sessions.iter_mut().enumerate() {
            let order = match change {
                SessionOrder::Legacy(orders) => *orders.get(&session.id).unwrap_or(&session.sort_order),
                SessionOrder::Move { .. } => (i as i64 + 1) * 10,
            };
            if session.sort_order != order || moved == Some(i) {
                session.sort_order = order;
                session.global_lsn = next;
                changed.push(session.clone());
            }
        }
        let orders: BTreeMap<_, _> = sessions.iter().map(|s| (&s.id, s.sort_order)).collect();
        let signature = hex::encode(Sha256::digest(serde_json::to_vec(&orders)?));
        if changed.is_empty() {
            self.local.set_pref(PROFILE_LOCAL, "applied_session_order", &signature)?;
        } else {
            let mut cache = self.sessions_cache.write();
            self.local.commit_session_order(PROFILE_LOCAL, &changed, next, &signature)?;
            self.global_lsn.store(next, Ordering::Release);
            *cache = None;
            drop(cache);
            self.invalidate_health_cache();
            // Batch list subscribers once per drag, retaining individual rows for legacy listeners.
            if self.summary_tx.receiver_count() != 0 {
                for session in &changed {
                    let _ = self.summary_tx.send(session.clone());
                }
            }
            let _ = self.session_change_tx.send(SessionChangeEvent::Reordered(next));
            self.event_bus.state().bump_summary();
        }
        Ok(Some(sessions))
    }

    pub fn list_sessions(&self) -> Result<Vec<Session>> {
        Ok(self.ensure_sessions_cache()?.full.clone())
    }

    pub fn list_sessions_summary(&self) -> Result<Vec<Session>> {
        Ok(self.ensure_sessions_cache()?.summary.clone())
    }

    pub fn list_sessions_summary_http_cached(&self) -> Result<(axum::body::Bytes, String)> {
        let e = self.ensure_sessions_cache()?;
        Ok((e.summary_http_json.clone(), e.summary_http_etag.clone()))
    }

    pub fn list_sessions_summary_http_if_cached(
        &self,
    ) -> Option<(axum::body::Bytes, axum::body::Bytes, String)> {
        let cur_lsn = self.global_lsn();
        // A busy cache must fall through to the blocking worker, not stall the HTTP runtime.
        let guard = self.sessions_cache.try_read()?;
        let entry = guard.as_ref()?;
        (entry.lsn == cur_lsn).then(|| {
            (
                entry.summary_http_json.clone(),
                entry.summary_http_gzip.clone(),
                entry.summary_http_etag.clone(),
            )
        })
    }

    pub fn list_sessions_summary_http_cached_with_gzip(
        &self,
    ) -> Result<(axum::body::Bytes, axum::body::Bytes, String)> {
        let e = self.ensure_sessions_cache()?;
        Ok((
            e.summary_http_json.clone(),
            e.summary_http_gzip.clone(),
            e.summary_http_etag.clone(),
        ))
    }

    pub fn list_sessions_summary_json_since_lsn(&self, after_lsn: u64) -> Result<Vec<Vec<u8>>> {
        let e = self.ensure_sessions_cache()?;
        Ok(e.summary_per_item_json
            .iter()
            .filter(|(lsn, _)| after_lsn == 0 || *lsn > after_lsn)
            .map(|(_, bytes)| bytes.clone())
            .collect())
    }

    pub fn list_sessions_since_lsn(&self, after_lsn: u64) -> Result<Vec<Session>> {
        Ok(self
            .ensure_sessions_cache()?
            .summary
            .iter()
            .filter(|s| after_lsn == 0 || s.global_lsn > after_lsn)
            .cloned()
            .collect())
    }

    pub fn load_events_page_raw_json(
        &self,
        session_id: &str,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<String>> {
        self.load_events_page_raw_json_with_options(session_id, before, limit, false)
    }

    pub fn load_events_page_raw_json_with_options(
        &self,
        session_id: &str,
        before: Option<i64>,
        limit: usize,
        skeleton_client: bool,
    ) -> Result<Vec<String>> {
        self.load_events_page_raw_json_filtered(
            session_id,
            before,
            limit,
            skeleton_client,
            EventPageFilter::All,
        )
    }

    pub fn load_events_page_raw_json_filtered(
        &self,
        session_id: &str,
        before: Option<i64>,
        limit: usize,
        skeleton_client: bool,
        filter: EventPageFilter,
    ) -> Result<Vec<String>> {
        let clamped = limit.clamp(1, MAX_EVENT_RESPONSE_LIMIT);
        let raw_rows = self.local.load_events_page_raw_json_filtered(
            PROFILE_LOCAL,
            session_id,
            before,
            clamped,
            filter,
        )?;
        let mut out = Vec::with_capacity(raw_rows.len());
        for raw in raw_rows {
            let Some(mut safe) = client_safe_persisted_event_json(&raw, session_id) else {
                continue;
            };
            // load-bearing: legacy persisted rows contain `"output_blob":null`; only parse+rehydrate
            // when the field is an actual JSON object so the raw-JSON zero-parse path stays hot.
            if !skeleton_client && has_non_null_output_blob(&safe) {
                if let Ok(mut ev) = serde_json::from_str::<Event>(&safe) {
                    if self.rehydrate_event_output(&mut ev) {
                        if let Ok(re_ser) = serde_json::to_string(&ev) {
                            safe = re_ser;
                        }
                    }
                }
            }
            out.push(safe);
        }
        Ok(out)
    }

    pub(crate) fn timeline_session(&self, session_id: &str) -> Result<Option<Session>> {
        // A terminal event and its session row commit together. The provider can still be
        // cleaning up, so the active-run overlay used for admission would report a stale busy flag.
        let legacy_max = self.max_event_seq(session_id)?;
        let mut session = self.local.get_session(PROFILE_LOCAL, session_id)?;
        if let Some(s) = &mut session {
            // Imported histories can have rows beyond the legacy metadata cursor.
            s.latest_event_seq = s.latest_event_seq.max(legacy_max);
        }
        Ok(session)
    }

    pub fn get_session(&self, session_id: &str) -> Result<Option<Session>> {
        let mut sess = self.local.get_session(PROFILE_LOCAL, session_id)?;
        if let Some(ref mut s) = sess {
            if self.active_runs.lock().contains_key(&s.id) {
                s.running = true;
            }
        }
        Ok(sess)
    }

    pub(crate) fn refresh_codex_catalog(&self, revision: &str, catalog: &serde_json::Value) -> Result<()> {
        let _guard = self.append_lock.lock();
        // The current endpoint may have changed. Only chats bound to this revision share its picker.
        for mut session in self.local.list_sessions(PROFILE_LOCAL)? {
            if session.codex_provider.as_deref() != Some("custom")
                || session.extra.get("codex_provider_revision").and_then(|id| id.as_str()) != Some(revision)
                || session.codex_provider_catalog.as_ref().is_none_or(|old| old == catalog || old["base_url"] != catalog["base_url"])
                || self.deleting_sessions.lock().contains(&session.id)
            {
                continue;
            }
            // Notify connected clients without moving the chat in recency order.
            session.codex_provider_catalog = Some(catalog.clone());
            session.global_lsn = self.allocate_lsn();
            self.local.upsert_session(PROFILE_LOCAL, &session)?;
            self.invalidate_cache_and_persist_lsn(session.global_lsn);
            self.broadcast_summary(session);
        }
        Ok(())
    }

    pub fn patch_session(&self, session_id: &str, patch: &serde_json::Value) -> Result<Session> {
        let _guard = self.append_lock.lock();
        if self.deleting_sessions.lock().contains(session_id) {
            return Err(anyhow!("session not found: {}", session_id));
        }
        let mut sess = self
            .local
            .get_session(PROFILE_LOCAL, session_id)?
            .ok_or_else(|| anyhow!("session not found: {}", session_id))?;
        let prev_archived = sess.archived;
        let prev_handover = sess.handover_and_archive;
        let previous_backend = sess.backend;
        let custom = sess.codex_provider.as_deref() == Some("custom");
        let started = sess.running || sess.backend_locked || sess.effective_provider_session_id().is_some();
        let mut cancel_auto_title = false;
        if let Some(t) = patch.get("title").and_then(|v| v.as_str()) {
            sess.title = t.to_string();
            sess.extra
                .insert("_title_source".into(), serde_json::Value::String("manual".into()));
            sess.extra.remove("_title_auto_value");
            sess.extra.remove("_title_seed");
            cancel_auto_title = true;
        }
        if let Some(f) = patch.get("folder").and_then(|v| v.as_str()) {
            sess.folder = Some(if f.trim().is_empty() { "General".into() } else { f.trim().to_string() });
        }
        if let Some(c) = patch.get("cwd").and_then(|v| v.as_str()) {
            sess.cwd = if c.trim().is_empty() { None } else { Some(c.to_string()) };
        }
        if let Some(p) = patch.get("pinned").and_then(|v| v.as_bool()) {
            sess.pinned = p;
            sess.pinned_at = if p { Some(Utc::now().to_rfc3339()) } else { None };
        }
        if let Some(a) = patch.get("archived").and_then(|v| v.as_bool()) {
            sess.archived = a;
            sess.archived_at = if a { Some(Utc::now().to_rfc3339()) } else { None };
            if a {
                sess.handover_and_archive = false;
                cancel_auto_title = true;
            }
        }
        if let Some(so) = patch.get("sort_order").and_then(|v| v.as_i64()) {
            sess.sort_order = so;
        }
        if let Some(m) = patch.get("model") {
            sess.model = m.as_str().map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string);
            cancel_auto_title = true;
        }
        if let Some(e) = patch.get("effort") {
            sess.effort = e.as_str().map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string);
        }
        if let Some(pm) = patch.get("permission_mode") {
            sess.permission_mode = pm.as_str().map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string);
        }
        let backend_sid_key = sess.backend.session_id_extra_key();
        if let Some(psid) = patch.get("provider_session_id") {
            let clean = psid
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            sess.provider_session_id = clean.clone();
            match clean {
                Some(ref id) => {
                    if patch.get(backend_sid_key).is_none() {
                        sess.extra
                            .insert(backend_sid_key.into(), serde_json::json!(id));
                    }
                    if patch.get("session_id").is_none() {
                        sess.extra
                            .insert("session_id".into(), serde_json::json!(id));
                    }
                }
                None => {
                    if patch.get(backend_sid_key).is_none() {
                        sess.extra.remove(backend_sid_key);
                    }
                    if patch.get("session_id").is_none() {
                        sess.extra.remove("session_id");
                    }
                }
            }
        }
        if let Some(sl) = patch.get("subagent_limit") {
            sess.subagent_limit = if sl.is_null() { None } else { sl.as_u64().map(|n| n as u32) };
        }
        for key in [
            "claude_permission_mode", "cursor_permission_mode", "gemini_permission_mode",
            "opencode_permission_mode", "codex_sandbox_mode", "codex_approval_policy",
            "codex_permission_profile",
            "claude_session_id", "codex_thread_id", "cursor_session_id",
            "gemini_session_id", "opencode_session_id", "provider_jobs_access",
            "codex_instruction_hash", "cursor_instruction_hash", "gemini_instruction_hash",
            "auto_title_enabled", "gemini_goal_cancel_pending", "codex_approvals_reviewer",
            "_fork_initializing", "_group_chat_internal", "_reconfiguring", "_server_maintenance",
        ] {
            if let Some(val) = patch.get(key) {
                if key == "auto_title_enabled" && val.as_bool() == Some(false) {
                    cancel_auto_title = true;
                }
                if val.is_null() {
                    sess.extra.remove(key);
                    if key == backend_sid_key && patch.get("provider_session_id").is_none() {
                        sess.provider_session_id = None;
                        if patch.get("session_id").is_none() {
                            sess.extra.remove("session_id");
                        }
                    }
                } else {
                    sess.extra.insert(key.into(), val.clone());
                    if key == backend_sid_key && patch.get("provider_session_id").is_none() {
                        if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            sess.provider_session_id = Some(s.to_string());
                            if patch.get("session_id").is_none() {
                                sess.extra.insert("session_id".into(), serde_json::json!(s));
                            }
                        }
                    }
                    if matches!(
                        key,
                        "claude_permission_mode" | "cursor_permission_mode" | "gemini_permission_mode"
                            | "opencode_permission_mode" | "codex_sandbox_mode"
                    ) {
                        if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            sess.permission_mode = Some(s.to_string());
                        }
                    }
                }
            }
        }
        if let Some(gg) = patch.get("gemini_goal") {
            // Typed Session field; never duplicate into `extra` or serde JSON fails on readback.
            sess.extra.remove("gemini_goal");
            sess.gemini_goal = if gg.is_null() { None } else { Some(gg.clone()) };
        }
        if let Some(cg) = patch.get("codex_goal") {
            sess.extra.remove("codex_goal");
            sess.codex_goal = if cg.is_null() { None } else { Some(cg.clone()) };
        }
        if let Some(budget) = patch.get("codex_goal_time_budget_seconds") {
            sess.codex_goal_time_budget_seconds = budget.as_u64();
        }
        if let Some(exhausted) = patch.get("codex_goal_time_budget_exhausted").and_then(|v| v.as_bool()) {
            sess.codex_goal_time_budget_exhausted = exhausted;
        }
        if let Some(sjr) = patch.get("scheduled_job_run") {
            sess.scheduled_job_run = if sjr.is_null() { None } else { Some(sjr.clone()) };
            sess.extra.remove("scheduled_job_run");
            if !sjr.is_null() && sjr.as_bool() != Some(false) {
                cancel_auto_title = true;
            }
        }
        if let Some(sp) = patch.get("system_prompt") {
            sess.system_prompt = sp.as_str().filter(|s| !s.is_empty()).map(ToString::to_string);
            sess.extra.remove("system_prompt");
        }
        if let Some(b_val) = patch.get("backend") {
            if !sess.backend_locked {
                if let Ok(b) = serde_json::from_value::<Backend>(b_val.clone()) {
                    sess.backend = b;
                    cancel_auto_title = true;
                }
            }
        }
        // A legacy permission_mode change must override the per-provider default seeded at creation.
        // An explicit native selection in the same request still takes precedence.
        let key = crate::providers::permission_mode_key(sess.backend);
        if let Some(mode) = patch.get("permission_mode").and_then(|v| v.as_str()).map(str::trim)
            .filter(|mode| !mode.is_empty() && patch.get(key).is_none())
        {
            sess.extra.insert(key.into(), serde_json::json!(mode));
        }
        let choice = patch.get("codex_provider").or_else(|| {
            (custom && previous_backend != sess.backend).then_some(&serde_json::Value::Null)
        });
        if let Some(choice) = choice {
            if custom != (choice == "custom") {
                if started { return Err(anyhow!("The Codex endpoint cannot change after a conversation has started.")); }
                if patch.get("model").is_none() { sess.model = None; }
                if patch.get("effort").is_none() { sess.effort = None; }
            }
            crate::codex_provider::bind_session(&self.state_dir, &mut sess, choice)?;
        } else if custom && (patch.get("model").is_some() || patch.get("effort").is_some()) {
            if patch.get("effort").is_none() { sess.effort = None; }
            crate::codex_provider::bind_session(&self.state_dir, &mut sess, &serde_json::json!("custom"))?;
        }
        if let Some(u) = patch.get("manual_unread").and_then(|v| v.as_bool()) {
            sess.manual_unread = u;
        }
        if let Some(h) = patch.get("handover_and_archive").and_then(|v| v.as_bool()) {
            sess.handover_and_archive = h;
        }
        if let Some(lr) = patch.get("last_read_agent_event_seq").and_then(|v| v.as_i64()) {
            if patch.get("manual_unread").and_then(|v| v.as_bool()) == Some(true) {
                sess.last_read_agent_event_seq = lr.max(0);
            } else {
                sess.last_read_agent_event_seq = sess.last_read_agent_event_seq.max(lr.max(0));
            }
        }
        if let Some(lra) = patch.get("last_read_agent_event_at") {
            sess.last_read_agent_event_at = lra.as_str().map(ToString::to_string);
        }
        if let Some(g_val) = patch.get("goal") {
            if g_val.is_null() {
                sess.goal = None;
            } else if let Ok(goal) = serde_json::from_value(g_val.clone()) {
                sess.goal = Some(goal);
            }
        }
        let read_only_patch = patch.as_object().is_some_and(|m| {
            !m.is_empty()
                && m.keys().all(|k| {
                    matches!(
                        k.as_str(),
                        "manual_unread" | "last_read_agent_event_seq" | "last_read_agent_event_at"
                    )
                })
        });
        let lsn = self.allocate_lsn();
        sess.global_lsn = lsn;
        if !read_only_patch {
            sess.updated_at = Some(Utc::now().to_rfc3339());
        }
        self.local.upsert_session(PROFILE_LOCAL, &sess)?;
        self.invalidate_cache_and_persist_lsn(lsn);
        self.broadcast_summary(sess.clone());
        if cancel_auto_title {
            crate::session_titles::cancel_generated_title(session_id);
        }
        let archived_changed = sess.archived != prev_archived;
        let handover_cleared = (prev_handover && !sess.handover_and_archive)
            || patch.get("handover_and_archive").and_then(|v| v.as_bool()) == Some(false)
            || (sess.archived && !prev_archived);
        if archived_changed || handover_cleared {
            if let Some(queue) = self.queue_owner.read().upgrade() {
                if handover_cleared {
                    if let Some(mb) = queue.mailbox() {
                        mb.clear_handover_for_target(session_id);
                    }
                }
                if archived_changed {
                    if let Some(cs) = queue.cross_server_mail() {
                        cs.on_session_archive_changed(session_id, sess.archived);
                    }
                }
            }
        }
        Ok(sess)
    }

    pub fn set_codex_pending_interactions(&self, session_id: &str, count: usize) -> Result<()> {
        self.set_pending_interactions(session_id, Backend::Codex, count)
    }

    pub fn set_pending_interactions(&self, session_id: &str, backend: Backend, count: usize) -> Result<()> {
        let _guard = self.append_lock.lock();
        if self.deleting_sessions.lock().contains(session_id) {
            return Ok(());
        }
        let Some(mut sess) = self.local.get_session(PROFILE_LOCAL, session_id)? else {
            return Ok(());
        };
        let needs_action = count > 0;
        let next_codex_count = if backend == Backend::Codex { count } else { sess.codex_pending_interaction_count };
        let next_codex_needs = if backend == Backend::Codex { needs_action } else { sess.codex_needs_user_action };
        let next_claude_count = if backend == Backend::Claude { count } else { sess.claude_pending_interaction_count };
        let next_claude_needs = if backend == Backend::Claude { needs_action } else { sess.claude_needs_user_action };
        let next_total_count = match backend {
            Backend::Codex => next_codex_count + next_claude_count,
            Backend::Claude => next_codex_count + next_claude_count,
            _ => count + next_codex_count + next_claude_count,
        };
        let combined_needs = next_total_count > 0 || next_codex_needs || next_claude_needs;
        if sess.codex_pending_interaction_count == next_codex_count
            && sess.codex_needs_user_action == next_codex_needs
            && sess.claude_pending_interaction_count == next_claude_count
            && sess.claude_needs_user_action == next_claude_needs
            && sess.pending_interaction_count == next_total_count
            && sess.needs_user_action == combined_needs
        {
            return Ok(());
        }
        sess.codex_pending_interaction_count = next_codex_count;
        sess.codex_needs_user_action = next_codex_needs;
        sess.claude_pending_interaction_count = next_claude_count;
        sess.claude_needs_user_action = next_claude_needs;
        sess.pending_interaction_count = next_total_count;
        sess.needs_user_action = combined_needs;
        let lsn = self.allocate_lsn();
        sess.global_lsn = lsn;
        self.local.upsert_session(PROFILE_LOCAL, &sess)?;
        self.invalidate_cache_and_persist_lsn(lsn);
        self.broadcast_summary(sess);
        Ok(())
    }

    pub fn emit_provider_interaction_requested(
        &self,
        session_id: &str,
        backend: Backend,
        public: &crate::codex_app_server::PublicCodexInteraction,
    ) {
        let count = self.provider_interactions.pending_count_for_session(session_id);
        let _ = self.set_pending_interactions(session_id, backend, count);
        let mut ev = Event {
            event_type: format!("{}_interaction_requested", backend.as_str()),
            backend: Some(backend),
            run_id: public.turn_id.clone(),
            ..Default::default()
        };
        if let Ok(val) = serde_json::to_value(public) {
            ev.extra.insert("interaction".into(), val);
        }
        ev.extra.insert("interaction_id".into(), serde_json::json!(public.interaction_id));
        let _ = self.emit_runner_event(session_id, ev, 4096);
    }

    pub fn emit_provider_interaction_resolved(
        &self,
        session_id: &str,
        backend: Backend,
        interaction_id: &str,
        turn_id: Option<String>,
        resolution: &str,
    ) {
        let count = self.provider_interactions.pending_count_for_session(session_id);
        let _ = self.set_pending_interactions(session_id, backend, count);
        let mut ev = Event {
            event_type: format!("{}_interaction_resolved", backend.as_str()),
            backend: Some(backend),
            run_id: turn_id,
            ..Default::default()
        };
        ev.extra.insert("interaction_id".into(), serde_json::json!(interaction_id));
        ev.extra.insert("resolution".into(), serde_json::json!(resolution));
        let _ = self.emit_runner_event(session_id, ev, 4096);
    }

    pub fn decline_pending_interactions_for_session(&self, session_id: &str, backend: Backend) {
        let ids = self.provider_interactions.decline_for_session(session_id);
        if ids.is_empty() {
            let _ = self.set_pending_interactions(session_id, backend, 0);
            return;
        }
        for iid in ids {
            self.emit_provider_interaction_resolved(session_id, backend, &iid, None, "dismissed");
        }
    }

    /// Compare and persist an automatic title (`prompt`, `provider`, or `generated`) under the
    /// same lock as manual renames. Never overwrites manual or agent-chosen titles.
    pub fn adopt_auto_title(
        &self,
        session_id: &str,
        title: &str,
        source: &str,
        backend: Option<Backend>,
        provider_id: Option<&str>,
        expected_title: Option<&str>,
        prompt_seed: Option<&str>,
    ) -> Result<bool> {
        if !matches!(source, "prompt" | "provider" | "generated") || title.trim().is_empty() {
            return Ok(false);
        }
        if source == "prompt" && title.eq_ignore_ascii_case("new chat") {
            return Ok(false);
        }
        let _guard = self.append_lock.lock();
        if self.deleting_sessions.lock().contains(session_id) {
            return Ok(false);
        }
        let Some(mut sess) = self.local.get_session(PROFILE_LOCAL, session_id)? else {
            return Ok(false);
        };
        if !crate::session_titles::session_accepts_auto_title(&sess) {
            return Ok(false);
        }
        if source == "prompt"
            && sess.extra.get("_title_source").and_then(|v| v.as_str()) != Some("placeholder")
        {
            return Ok(false);
        }
        if matches!(source, "provider" | "generated") {
            let Some(pid) = provider_id.filter(|s| !s.is_empty()) else {
                return Ok(false);
            };
            if backend.is_some_and(|b| b != sess.backend) {
                return Ok(false);
            }
            if crate::providers::existing_resume_id(&sess).as_deref() != Some(pid) {
                return Ok(false);
            }
        }
        if let Some(exp) = expected_title {
            if sess.title != exp {
                return Ok(false);
            }
        }
        if source == "generated" && !crate::session_titles::generated_title_eligible(&sess, true) {
            return Ok(false);
        }
        if sess.title == title
            && sess.extra.get("_title_source").and_then(|v| v.as_str()) == Some(source)
        {
            return Ok(false);
        }
        sess.title = title.to_string();
        sess.extra
            .insert("_title_source".into(), serde_json::Value::String(source.into()));
        sess.extra.insert(
            "_title_auto_value".into(),
            serde_json::Value::String(title.into()),
        );
        if source == "prompt" {
            if let Some(seed) = prompt_seed.filter(|s| !s.trim().is_empty()) {
                let bounded: String = seed
                    .chars()
                    .take(crate::session_titles::TITLE_SEED_MAX_CHARS)
                    .collect();
                sess.extra
                    .insert("_title_seed".into(), serde_json::Value::String(bounded));
            }
        } else {
            sess.extra.remove("_title_seed");
        }
        let lsn = self.allocate_lsn();
        sess.global_lsn = lsn;
        sess.updated_at = Some(Utc::now().to_rfc3339());
        self.local.upsert_session(PROFILE_LOCAL, &sess)?;
        self.invalidate_cache_and_persist_lsn(lsn);
        self.broadcast_summary(sess);
        Ok(true)
    }

    /// Convenience wrapper for adopting the first non-empty line of an ordinary user prompt.
    pub fn adopt_prompt_title(&self, session_id: &str, prompt: &str) -> Result<bool> {
        let Some(title) = crate::session_titles::first_prompt_title(prompt) else {
            return Ok(false);
        };
        self.adopt_auto_title(session_id, &title, "prompt", None, None, None, Some(prompt))
    }

    /// Durably mark `_title_generation_attempted = true` before running an optional background
    /// title request so at most one attempt runs per chat across restarts.
    pub fn claim_title_generation_attempt(
        &self,
        session_id: &str,
        expected_title: &str,
        backend: Backend,
        provider_id: &str,
    ) -> Result<bool> {
        let _guard = self.append_lock.lock();
        if self.deleting_sessions.lock().contains(session_id) {
            return Ok(false);
        }
        let Some(mut sess) = self.local.get_session(PROFILE_LOCAL, session_id)? else {
            return Ok(false);
        };
        if !crate::session_titles::generated_title_eligible(&sess, false)
            || sess.title != expected_title
            || sess.backend != backend
            || crate::providers::existing_resume_id(&sess).as_deref() != Some(provider_id)
        {
            return Ok(false);
        }
        sess.extra
            .insert("_title_generation_attempted".into(), serde_json::Value::Bool(true));
        self.local.upsert_session(PROFILE_LOCAL, &sess)?;
        Ok(true)
    }

    /// Store an agent-chosen title (`_title_source = "agent"`). Automatic titles never overwrite
    /// it, while a user's manual rename still does. Refuses scheduled job run chats (409).
    pub fn adopt_agent_title(
        &self,
        session_id: &str,
        raw_title: &str,
    ) -> std::result::Result<(String, bool), crate::auth_middleware::ApiError> {
        let Some(clean) = crate::session_titles::clean_agent_title(raw_title) else {
            return Err(crate::auth_middleware::ApiError::detail(
                axum::http::StatusCode::BAD_REQUEST,
                "the title is empty",
            ));
        };
        let _guard = self.append_lock.lock();
        if self.deleting_sessions.lock().contains(session_id) {
            return Err(crate::auth_middleware::ApiError::detail(
                axum::http::StatusCode::NOT_FOUND,
                "session not found",
            ));
        }
        let Some(mut sess) = self
            .local
            .get_session(PROFILE_LOCAL, session_id)
            .map_err(|e| {
                crate::auth_middleware::ApiError::detail(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    e.to_string(),
                )
            })?
        else {
            return Err(crate::auth_middleware::ApiError::detail(
                axum::http::StatusCode::NOT_FOUND,
                "session not found",
            ));
        };
        if crate::session_titles::is_scheduled_job_run(&sess) {
            return Err(crate::auth_middleware::ApiError::detail(
                axum::http::StatusCode::CONFLICT,
                "a scheduled job's run chat keeps the job's title",
            ));
        }
        if sess.title == clean
            && sess.extra.get("_title_source").and_then(|v| v.as_str()) == Some("agent")
        {
            return Ok((clean, false));
        }
        sess.title = clean.clone();
        sess.extra
            .insert("_title_source".into(), serde_json::Value::String("agent".into()));
        sess.extra.remove("_title_auto_value");
        sess.extra.remove("_title_seed");
        let lsn = self.allocate_lsn();
        sess.global_lsn = lsn;
        sess.updated_at = Some(Utc::now().to_rfc3339());
        self.local.upsert_session(PROFILE_LOCAL, &sess).map_err(|e| {
            crate::auth_middleware::ApiError::detail(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                e.to_string(),
            )
        })?;
        self.invalidate_cache_and_persist_lsn(lsn);
        self.broadcast_summary(sess);
        crate::session_titles::cancel_generated_title(session_id);
        Ok((clean, true))
    }

    pub fn mark_session_read(
        &self,
        session_id: &str,
        requested_seq: Option<i64>,
    ) -> Result<Session> {
        let _guard = self.append_lock.lock();
        if self.deleting_sessions.lock().contains(session_id) {
            return Err(anyhow!("session not found: {}", session_id));
        }
        let mut sess = self
            .local
            .get_session(PROFILE_LOCAL, session_id)?
            .ok_or_else(|| anyhow!("session not found: {}", session_id))?;
        if sess.extra.get("_fork_initializing").and_then(|v| v.as_bool()) == Some(true) {
            return Err(anyhow!("session is still initializing"));
        }
        let target = requested_seq.unwrap_or(sess.latest_agent_event_seq).max(0);
        if target > sess.latest_agent_event_seq {
            sess.latest_agent_event_seq = target;
        }
        sess.last_read_agent_event_seq = sess.last_read_agent_event_seq.max(target);
        sess.last_read_agent_event_at = Some(Utc::now().to_rfc3339());
        sess.manual_unread = false;
        let lsn = self.allocate_lsn();
        sess.global_lsn = lsn;
        self.local.upsert_session(PROFILE_LOCAL, &sess)?;
        self.invalidate_cache_and_persist_lsn(lsn);
        self.broadcast_summary(sess.clone());
        Ok(sess)
    }

    pub fn mark_session_unread(&self, session_id: &str) -> Result<Session> {
        let _guard = self.append_lock.lock();
        if self.deleting_sessions.lock().contains(session_id) {
            return Err(anyhow!("session not found: {}", session_id));
        }
        let mut sess = self
            .local
            .get_session(PROFILE_LOCAL, session_id)?
            .ok_or_else(|| anyhow!("session not found: {}", session_id))?;
        if sess.extra.get("_fork_initializing").and_then(|v| v.as_bool()) == Some(true) {
            return Err(anyhow!("session is still initializing"));
        }
        sess.last_read_agent_event_seq = (sess.latest_agent_event_seq - 1).max(0);
        sess.last_read_agent_event_at = Some(Utc::now().to_rfc3339());
        sess.manual_unread = true;
        let lsn = self.allocate_lsn();
        sess.global_lsn = lsn;
        self.local.upsert_session(PROFILE_LOCAL, &sess)?;
        self.invalidate_cache_and_persist_lsn(lsn);
        self.broadcast_summary(sess.clone());
        Ok(sess)
    }

    pub fn delete_session_checked(&self, session_id: &str) -> Result<bool> {
        let _guard = self.append_lock.lock();
        self.deleting_sessions.lock().insert(session_id.to_string());
        let res = (|| -> Result<bool> {
            // Check existence first so retrying DELETE on an already-deleted session never wipes
            // its persisted tombstone from `deleted_sessions`.
            if self.local.get_session(PROFILE_LOCAL, session_id)?.is_none() {
                return Ok(false);
            }
            if let Some(entry) = self.active_runs.lock().remove(session_id) {
                if let Some(tx) = entry.cancel_tx {
                    let _ = tx.send(());
                }
            }
            crate::session_titles::cancel_generated_title(session_id);
            self.close_pty(session_id);
            let lsn = self.global_lsn() + 1;
            let removed = self.local.delete_session_with_tombstone(PROFILE_LOCAL, session_id, lsn)?;
            self.event_hub.lock().remove(session_id);
            self.reasoning_streams.lock().remove(session_id);
            self.emergency_alert_counts.lock().remove(session_id);
            if !removed {
                return Ok(false);
            }
            self.global_lsn.store(lsn, Ordering::Release);
            *self.sessions_cache.write() = None;
            self.invalidate_health_cache();
            let mut tombstones = self.deleted_sessions.lock();
            tombstones.push((lsn, session_id.to_string()));
            if tombstones.len() > 2048 {
                let excess = tombstones.len() - 2048;
                tombstones.drain(..excess);
            }
            Ok(true)
        })();
        self.deleting_sessions.lock().remove(session_id);
        if matches!(res, Ok(true)) {
            self.broadcast_deletion(session_id.to_string());
            if let Some(queue) = self.queue_owner.read().upgrade() {
                if let Some(mb) = queue.mailbox() {
                    mb.on_session_deleted(session_id);
                }
                if let Some(cs) = queue.cross_server_mail() {
                    cs.on_session_deleted(session_id);
                }
            }
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let sid = session_id.to_string();
                handle.spawn(async move {
                    let _ = crate::port_tunnel::retire_session_tunnels(&sid).await;
                });
            }
        }
        res
    }

    pub fn delete_session(&self, session_id: &str) -> Result<()> {
        let _ = self.delete_session_checked(session_id)?;
        Ok(())
    }

    pub fn broadcast_ephemeral_event(&self, session_id: &str, mut ev: Event) {
        ev.seq = 0;
        if ev.session_id.is_empty() {
            ev.session_id = session_id.to_string();
        }
        if ev.ts.is_empty() {
            ev.ts = Utc::now().to_rfc3339();
        }
        let tx = self.session_channel(session_id);
        let _ = tx.send(ev.clone());
        if self.event_bus.receiver_count() > 0 {
            self.event_bus.publish_event(session_id, &ev);
        }
    }

    fn build_reasoning_stream_snapshot(&self, session_id: &str) -> Event {
        let rev = self.reasoning_stream_revision.fetch_add(1, Ordering::AcqRel) + 1;
        let mut entries: Vec<ReasoningStreamEntry> = {
            let streams = self.reasoning_streams.lock();
            streams
                .get(session_id)
                .map(|m| m.values().cloned().collect())
                .unwrap_or_default()
        };
        entries.sort_by_key(|e| e.phase == "reasoning");
        let mut remaining = 1_000_000usize;
        let mut items: Vec<serde_json::Value> = Vec::new();
        for entry in entries {
            if entry.text.trim().is_empty() {
                continue;
            }
            let (text, truncated) = if entry.text.len() > remaining {
                let mut end = remaining;
                while end > 0 && !entry.text.is_char_boundary(end) {
                    end -= 1;
                }
                (&entry.text[..end], true)
            } else {
                (entry.text.as_str(), false)
            };
            remaining = remaining.saturating_sub(text.len());
            let mut item = serde_json::json!({
                "run_id": entry.run_id,
                "item_id": entry.item_id,
                "backend": entry.backend,
                "phase": entry.phase,
                "text": text,
                "after_seq": entry.after_seq.max(0),
                "ts": entry.ts,
            });
            if truncated {
                item.as_object_mut()
                    .unwrap()
                    .insert("text_truncated".into(), serde_json::json!(true));
            }
            items.push(item);
            if remaining == 0 || items.len() == 256 {
                break;
            }
        }
        let mut extra = BTreeMap::new();
        extra.insert(
            "instance_id".into(),
            serde_json::json!(self.server_instance_id),
        );
        extra.insert("revision".into(), serde_json::json!(rev));
        extra.insert("items".into(), serde_json::Value::Array(items));
        Event {
            seq: 0,
            session_id: session_id.to_string(),
            event_type: "reasoning_summary_stream".into(),
            ts: Utc::now().to_rfc3339(),
            extra,
            ..Default::default()
        }
    }

    pub fn reasoning_stream_snapshot_if_active(&self, session_id: &str) -> Option<Event> {
        let has_active = self
            .reasoning_streams
            .lock()
            .get(session_id)
            .is_some_and(|m| m.values().any(|e| !e.text.trim().is_empty()));
        has_active.then(|| self.build_reasoning_stream_snapshot(session_id))
    }

    fn clear_reasoning_stream_item(
        &self,
        session_id: &str,
        run_id: &str,
        item_id: Option<&str>,
    ) -> bool {
        let mut streams = self.reasoning_streams.lock();
        let Some(sess_map) = streams.get_mut(session_id) else {
            return false;
        };
        let removed = if let Some(iid) = item_id {
            sess_map
                .remove(&(run_id.to_string(), iid.to_string()))
                .is_some()
        } else {
            let before = sess_map.len();
            sess_map.retain(|(rid, _), _| rid != run_id);
            sess_map.len() != before
        };
        if sess_map.is_empty() {
            streams.remove(session_id);
        }
        removed
    }

    /// Routes provider runner events: keeps `reasoning_delta`, `reasoning_done`, and any
    /// `ephemeral: true` event (e.g. `provider_runtime_changed`) strictly ephemeral over WS
    /// without persisting to SQLite, clears in-memory reasoning streams on final summary/done/turn
    /// completion, and persists durable events via `append_event_persisted`.
    pub fn set_scheduled_job_stop_hold(&self, session_id: &str) {
        self.scheduled_job_stop_holds.lock().insert(session_id.to_string());
    }

    pub fn clear_scheduled_job_stop_hold(&self, session_id: &str) {
        self.scheduled_job_stop_holds.lock().remove(session_id);
    }

    pub fn is_scheduled_job_stop_held(&self, session_id: &str) -> bool {
        self.scheduled_job_stop_holds.lock().contains(session_id)
    }

    pub fn set_jobs_owner(&self, jobs: Weak<crate::jobs_daemon::JobsStore>) {
        *self.jobs_owner.write() = jobs;
    }

    pub fn jobs_owner(&self) -> Option<Arc<crate::jobs_daemon::JobsStore>> {
        self.jobs_owner.read().upgrade()
    }

    pub fn register_scheduled_run_meta(&self, session_id: &str, run_id: &str, meta: ScheduledRunMeta) {
        self.scheduled_run_meta
            .lock()
            .insert((session_id.to_string(), run_id.to_string()), meta);
    }

    pub fn run_purpose(&self, session_id: &str, run_id: &str) -> Option<String> {
        if self
            .scheduled_run_meta
            .lock()
            .contains_key(&(session_id.to_string(), run_id.to_string()))
        {
            return Some("scheduled_job".to_string());
        }
        self.load_session_events_by_types(session_id, &["turn_started"])
            .ok()
            .and_then(|evs| {
                evs.into_iter()
                    .rev()
                    .find(|e| e.run_id.as_deref() == Some(run_id))
                    .and_then(|e| {
                        e.purpose
                            .or_else(|| {
                                e.extra
                                    .get("purpose")
                                    .and_then(|v| v.as_str())
                                    .map(ToString::to_string)
                            })
                    })
                    .filter(|p| !p.trim().is_empty())
            })
    }

    pub fn run_chat_references(
        &self,
        session_id: &str,
        run_id: &str,
    ) -> Vec<agentsdock_proto::ChatReference> {
        self.load_session_events_by_types(session_id, &["turn_started"])
            .ok()
            .and_then(|evs| {
                evs.into_iter()
                    .rev()
                    .find(|e| e.run_id.as_deref() == Some(run_id))
                    .map(|e| e.chat_references)
            })
            .unwrap_or_default()
    }

    pub fn run_exchange_context(&self, session_id: &str, run_id: &str) -> (Option<String>, Option<String>) {
        self.load_session_events_by_types(session_id, &["turn_started"])
            .ok()
            .and_then(|evs| {
                evs.into_iter()
                    .rev()
                    .find(|e| e.run_id.as_deref() == Some(run_id))
                    .map(|e| {
                        let ex_id = e
                            .extra
                            .get("cross_chat_exchange_id")
                            .or_else(|| e.extra.get("exchange_id"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string);
                        let route_id = e
                            .extra
                            .get("response_route_id")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string);
                        (ex_id, route_id)
                    })
            })
            .unwrap_or((None, None))
    }

    pub fn is_run_active(&self, session_id: &str, run_id: &str) -> bool {
        self.active_runs
            .lock()
            .get(session_id)
            .is_some_and(|e| e.run_id == run_id)
    }

    pub(crate) fn run_accepts_provider_actions(&self, session_id: &str, run_id: &str) -> bool {
        self.active_runs.lock().get(session_id).is_some_and(|e| e.run_id == run_id && !e.stopping)
    }

    pub(crate) fn note_subagent_work(&self, session_id: &str, run_id: &str) {
        if let Some(entry) = self.active_runs.lock().get_mut(session_id).filter(|e| e.run_id == run_id) {
            entry.has_subagent_work = true;
        }
    }

    pub fn emit_runner_event(
        &self,
        session_id: &str,
        ev: Event,
        skeleton_threshold: usize,
    ) -> Result<Option<Event>> {
        if matches!(ev.event_type.as_str(), "tool_started" | "tool_finished" | "subagent_state") {
            let name = ev.tool_name.as_deref().or_else(|| ev.tool.as_ref()?["name"].as_str()).unwrap_or("");
            let leaf = name.rsplit([':', '.', '/']).next().unwrap_or(name);
            if ev.event_type == "subagent_state"
                || matches!(leaf.to_ascii_lowercase().as_str(), "agent" | "task" | "spawn_agent" | "spawnagent" | "invoke_subagent" | "invoke_agent")
            {
                if let Some(run_id) = ev.run_id.as_deref() {
                    self.note_subagent_work(session_id, run_id);
                }
            }
        }
        if ev.event_type == "reasoning_delta" {
            if self.deleting_sessions.lock().contains(session_id) {
                return Ok(None);
            }
            let (run_id, item_id) = reasoning_stream_key(&ev);
            let delta = ev.text.as_deref().unwrap_or("");
            let backend_str = ev.backend.unwrap_or(Backend::Codex).as_str();
            let phase_str = if ev.phase.as_deref() == Some("reasoning") {
                "reasoning"
            } else {
                "summary"
            };
            let after_seq = ev
                .reasoning_after_seq
                .unwrap_or_else(|| self.max_event_seq(session_id).unwrap_or(0))
                .max(0);
            let ts = if ev.ts.is_empty() {
                Utc::now().to_rfc3339()
            } else {
                ev.ts.clone()
            };
            {
                let mut streams = self.reasoning_streams.lock();
                let entry = streams
                    .entry(session_id.to_string())
                    .or_default()
                    .entry((run_id.clone(), item_id.clone()))
                    .or_insert_with(|| ReasoningStreamEntry {
                        run_id,
                        item_id,
                        backend: backend_str.to_string(),
                        phase: phase_str.to_string(),
                        text: String::new(),
                        after_seq,
                        ts,
                    });
                entry.text.push_str(delta);
            }
            let snap = self.build_reasoning_stream_snapshot(session_id);
            self.broadcast_ephemeral_event(session_id, snap);
            return Ok(None);
        }
        if ev.event_type == "reasoning_done" {
            let (run_id, item_id) = reasoning_stream_key(&ev);
            let _ = self.clear_reasoning_stream_item(session_id, &run_id, Some(&item_id));
            if !self.deleting_sessions.lock().contains(session_id) {
                let snap = self.build_reasoning_stream_snapshot(session_id);
                self.broadcast_ephemeral_event(session_id, snap);
            }
            return Ok(None);
        }
        if ev.extra.get("ephemeral").and_then(|v| v.as_bool()) == Some(true) {
            if !self.deleting_sessions.lock().contains(session_id) {
                self.broadcast_ephemeral_event(session_id, ev);
            }
            return Ok(None);
        }
        if matches!(
            ev.event_type.as_str(),
            "reasoning_summary" | "reasoning_text"
        ) {
            let (run_id, item_id) = reasoning_stream_key(&ev);
            let written = self.append_event_persisted(session_id, ev, skeleton_threshold)?;
            if self.clear_reasoning_stream_item(session_id, &run_id, Some(&item_id)) {
                let snap = self.build_reasoning_stream_snapshot(session_id);
                self.broadcast_ephemeral_event(session_id, snap);
            }
            return Ok(Some(written));
        }
        let written = self.append_event_persisted(session_id, ev, skeleton_threshold)?;
        if matches!(
            written.event_type.as_str(),
            "turn_finished" | "turn_stopped" | "turn_interrupted"
        ) {
            if let Some(rid) = written
                .run_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if self.clear_reasoning_stream_item(session_id, rid, None) {
                    let snap = self.build_reasoning_stream_snapshot(session_id);
                    self.broadcast_ephemeral_event(session_id, snap);
                }
            }
        }
        Ok(Some(written))
    }

    #[cfg(test)]
    pub(crate) fn append_event_raw_for_test(
        &self,
        session_id: &str,
        ev: Event,
        skeleton_threshold: usize,
    ) -> Result<Event> {
        self.append_event_persisted(session_id, ev, skeleton_threshold)
    }

    /// Appends an event atomically via `LocalStore::append_event_tx`, stores any large tool output
    /// in the content-addressed Zstd blob store, updates session cursors and `global_lsn` in one
    /// SQLite transaction, and broadcasts to subscribed clients (filtering `summary_tx` to
    /// `turn_started`/`turn_finished`/`turn_stopped` so token deltas never flood the summary WS).
    /// Ephemeral runner events (`reasoning_delta`, `reasoning_done`, or `ephemeral: true`) are
    /// routed through `emit_runner_event` and never persisted to SQLite.
    pub fn append_event(
        &self,
        session_id: &str,
        ev: Event,
        skeleton_threshold: usize,
    ) -> Result<Event> {
        if is_ephemeral_runner_event(&ev) {
            let mut returned = ev.clone();
            returned.seq = 0;
            if returned.session_id.is_empty() {
                returned.session_id = session_id.to_string();
            }
            let _ = self.emit_runner_event(session_id, ev, skeleton_threshold)?;
            return Ok(returned);
        }
        self.emit_runner_event(session_id, ev, skeleton_threshold)?
            .ok_or_else(|| anyhow!("durable event unexpectedly skipped persistence"))
    }

    fn append_event_persisted(
        &self,
        session_id: &str,
        mut ev: Event,
        skeleton_threshold: usize,
    ) -> Result<Event> {
        let _guard = self.append_lock.lock();
        if self.deleting_sessions.lock().contains(session_id) {
            return Err(anyhow!("session is being deleted: {}", session_id));
        }
        let prev_updated_at = self
            .local
            .get_session(PROFILE_LOCAL, session_id)?
            .ok_or_else(|| anyhow!("session not found: {}", session_id))?
            .updated_at;
        // Inherit scheduled-job run metadata onto run-scoped provider events (parity with
        // Python `RUN_METADATA`) so completed runs fold cleanly into the job card even if
        // individual provider runners don't thread `job_id`/`purpose` manually.
        if let Some(run_id) = ev.run_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let key = (session_id.to_string(), run_id.to_string());
            if ev.event_type == "turn_started"
                && (ev.purpose.as_deref() == Some("scheduled_job")
                    || ev.extra.get("job_id").and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty()))
            {
                if let Some(job_id) = ev
                    .extra
                    .get("job_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let job_title = ev
                        .extra
                        .get("job_title")
                        .and_then(|v| v.as_str())
                        .unwrap_or(job_id)
                        .to_string();
                    let job_scheduled_run_at = ev
                        .extra
                        .get("job_scheduled_run_at")
                        .and_then(|v| v.as_f64());
                    let manual_run = ev
                        .extra
                        .get("manual_run")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    self.scheduled_run_meta.lock().insert(
                        key,
                        ScheduledRunMeta {
                            job_id: job_id.to_string(),
                            job_title,
                            job_scheduled_run_at,
                            manual_run,
                        },
                    );
                }
            } else {
                let et = ev.event_type.as_str();
                let excluded = matches!(
                    et,
                    "turn_steered"
                        | "emergency_alert_raised"
                        | "emergency_alert_acknowledged"
                        | "team_message_sent"
                        | "provider_session_reset"
                ) || et.starts_with("cross_chat_")
                    || et.starts_with("chat_conversation_")
                    || et.starts_with("handoff_digest_")
                    || et.starts_with("job_");
                if !excluded {
                    let is_terminal = matches!(et, "turn_finished" | "turn_stopped" | "turn_interrupted");
                    let meta = {
                        let mut guard = self.scheduled_run_meta.lock();
                        if is_terminal {
                            guard.remove(&key)
                        } else {
                            guard.get(&key).cloned()
                        }
                    };
                    if let Some(meta) = meta {
                        if ev.purpose.is_none() {
                            ev.purpose = Some("scheduled_job".into());
                        }
                        ev.extra
                            .entry("job_id".into())
                            .or_insert_with(|| serde_json::Value::String(meta.job_id));
                        if !meta.job_title.is_empty() {
                            ev.extra
                                .entry("job_title".into())
                                .or_insert_with(|| serde_json::Value::String(meta.job_title));
                        }
                        if let Some(ts) = meta.job_scheduled_run_at {
                            ev.extra
                                .entry("job_scheduled_run_at".into())
                                .or_insert_with(|| serde_json::json!(ts));
                        }
                    }
                }
            }
        }
        if let Some((_sha, raw_bytes)) = compact_event_for_bandwidth(&mut ev, skeleton_threshold) {
            self.local.put_blob(&raw_bytes, Some("text/plain"))?;
        }
        let next_lsn = self.allocate_lsn();
        let bump_updated_at = should_bump_session_updated_at(&ev);
        let agent_visible = is_agent_visible_event(&ev);
        let push_summary = is_summary_push_event(&ev.event_type);

        let (written_ev, sess) = self.local.append_event_tx(
            PROFILE_LOCAL,
            session_id,
            ev,
            next_lsn,
            |sess, written| {
                if !bump_updated_at {
                    sess.updated_at = prev_updated_at.clone();
                }
                if agent_visible {
                    sess.latest_agent_event_seq = written.seq;
                    sess.latest_agent_event_at = Some(written.ts.clone());
                    sess.latest_agent_event_type = Some(written.event_type.clone());
                }
                if written.event_type == "turn_started" {
                    sess.running = true;
                    sess.backend_locked = true;
                } else if matches!(
                    written.event_type.as_str(),
                    "turn_finished" | "turn_stopped" | "turn_interrupted"
                ) {
                    // load-bearing: a late terminal event from a superseded run must never
                    // clear `sess.running` while a newer run is registered active.
                    let superseded_by_newer = self.active_runs.lock().get(session_id).is_some_and(|entry| {
                        written.run_id.as_deref().is_some_and(|rid| rid != entry.run_id)
                    });
                    if !superseded_by_newer {
                        sess.running = false;
                    }
                }
            },
        )?;
        *self.sessions_cache.write() = None;

        let tx = self.session_channel(session_id);
        let _ = tx.send(written_ev.clone());
        if self.event_bus.receiver_count() > 0 {
            self.event_bus.publish_event(session_id, &written_ev);
        }
        if push_summary {
            self.broadcast_summary(sess);
            self.event_bus.state().bump_summary();
            self.event_bus.state().bump_health();
        }
        let refresh_emergency = matches!(
            written_ev.event_type.as_str(),
            "emergency_alert_raised" | "emergency_alert_acknowledged"
        );
        drop(_guard);
        if refresh_emergency {
            let count = crate::emergency_api::unacknowledged_emergency_count(self, session_id);
            let mut counts = self.emergency_alert_counts.lock();
            if count > 0 {
                counts.insert(session_id.to_string(), count);
            } else {
                counts.remove(session_id);
            }
            drop(counts);
            self.event_bus.state().bump_emergency();
            self.event_bus.state().bump_health();
        }
        Ok(written_ev)
    }

    pub fn register_active_run(&self, session_id: &str, run_id: &str, cancel_tx: oneshot::Sender<()>) {
        let backend = self
            .local
            .get_session(PROFILE_LOCAL, session_id)
            .ok()
            .flatten()
            .map(|s| s.backend)
            .unwrap_or(Backend::Claude);
        if let Some(old) = self.active_runs.lock().insert(
            session_id.to_string(),
            ActiveRunEntry {
                run_id: run_id.to_string(),
                backend,
                cancel_tx: Some(cancel_tx),
                done_rx: None,
                stopping: false,
                has_subagent_work: false,
                handover_archive: None,
            },
        ) {
            if let Some(tx) = old.cancel_tx {
                let _ = tx.send(());
            }
        }
        let _ = self.set_session_running(session_id, true);
    }

    /// Register a real provider turn with a completion handle awaited by `stop_active_run_and_wait`.
    pub fn register_active_run_with_completion(
        self: &Arc<Self>,
        session_id: &str,
        run_id: &str,
        cancel_tx: oneshot::Sender<()>,
    ) -> ActiveRunCompletion {
        let backend = self
            .local
            .get_session(PROFILE_LOCAL, session_id)
            .ok()
            .flatten()
            .map(|s| s.backend)
            .unwrap_or(Backend::Claude);
        let (done_tx, done_rx) = watch::channel(false);
        if let Some(old) = self.active_runs.lock().insert(
            session_id.to_string(),
            ActiveRunEntry {
                run_id: run_id.to_string(),
                backend,
                cancel_tx: Some(cancel_tx),
                done_rx: Some(done_rx),
                stopping: false,
                has_subagent_work: false,
                handover_archive: None,
            },
        ) {
            if let Some(tx) = old.cancel_tx {
                let _ = tx.send(());
            }
        }
        let _ = self.set_session_running(session_id, true);
        ActiveRunCompletion {
            store: Arc::clone(self),
            session_id: session_id.to_string(),
            run_id: run_id.to_string(),
            done_tx,
        }
    }

    pub(crate) fn defer_handover_archive(
        &self,
        session_id: &str,
        request: &crate::mailbox_cross_chat::HandoverArchive,
    ) -> bool {
        // Registration and removal share one lock, so completion cannot miss an accepted request.
        let mut runs = self.active_runs.lock();
        let Some(run) = runs.get_mut(session_id).filter(|run| !run.stopping) else { return false };
        run.handover_archive = Some(request.clone());
        true
    }

    pub fn finish_active_run(&self, session_id: &str, run_id: &str) {
        let mut runs = self.active_runs.lock();
        let removed = if runs
            .get(session_id)
            .map(|entry| entry.run_id == run_id)
            .unwrap_or(false)
        {
            runs.remove(session_id)
        } else {
            None
        };
        drop(runs);
        self.scheduled_run_meta
            .lock()
            .remove(&(session_id.to_string(), run_id.to_string()));
        if let Some(entry) = removed {
            let _ = self.set_session_running(session_id, false);
            if let Some(queue) = self.queue_owner.read().upgrade() {
                if let Some(mb) = queue.mailbox() {
                    mb.complete_wake(session_id, run_id);
                }
                if !entry.stopping {
                    let session_id = session_id.to_owned();
                    let archive = entry.handover_archive.map(|request| (request, run_id.to_owned()));
                    tokio::spawn(async move {
                        if let Some((request, run_id)) = archive {
                            if let Some(mb) = queue.mailbox() {
                                if let Err(err) = mb.archive_handover(&session_id, request, Some(&run_id)).await {
                                    tracing::info!(%session_id, status = %err.status, "Deferred handover archive skipped");
                                }
                            }
                        }
                        match queue.drain_next_queued_turn(&session_id).await {
                            Ok(None) => {
                                if let Some(mb) = queue.mailbox() {
                                    mb.wake_notify.notify_one();
                                }
                            }
                            Ok(Some(_)) => {}
                            Err((status, detail)) => {
                                tracing::warn!(%session_id, %status, %detail, "Could not start the next queued turn");
                            }
                        }
                    });
                }
            }
            if let Some(jobs) = self.jobs_owner.read().upgrade() {
                jobs.notify_wakeup();
            }
        }
    }

    pub fn stop_active_run(&self, session_id: &str) -> bool {
        let (stopped, has_completion, removed_run_id) = {
            let mut runs = self.active_runs.lock();
            if let Some(entry) = runs.get_mut(session_id) {
                if entry.done_rx.is_some() {
                    entry.stopping = true;
                    if let Some(tx) = entry.cancel_tx.take() {
                        let _ = tx.send(());
                    }
                    (true, true, None)
                } else {
                    let rid = runs.remove(session_id).map(|removed| {
                        if let Some(tx) = removed.cancel_tx {
                            let _ = tx.send(());
                        }
                        removed.run_id
                    });
                    (true, false, rid)
                }
            } else {
                (false, false, None)
            }
        };
        let _ = self.record_manual_stop_fence(session_id);
        if !has_completion {
            let _ = self.set_session_running(session_id, false);
            if let Some(rid) = removed_run_id {
                if let Some(queue) = self.queue_owner.read().upgrade() {
                    if let Some(mb) = queue.mailbox() {
                        mb.complete_wake(session_id, &rid);
                    }
                }
            }
        }
        stopped
    }

    /// Signal the active run to cancel and, when backed by a real spawned provider task,
    /// wait up to `timeout` for the task to emit its terminal event and exit cleanly.
    pub async fn stop_active_run_and_wait(
        &self,
        session_id: &str,
        timeout: Duration,
        record_manual_fence: bool,
    ) -> StopActiveRunOutcome {
        let stop_target = {
            let mut runs = self.active_runs.lock();
            if let Some(entry) = runs.get_mut(session_id) {
                // Check under the same lock as cancel_tx.take(): an interjection must not
                // cancel workers that started while native steering was being attempted.
                if !record_manual_fence && entry.has_subagent_work {
                    return StopActiveRunOutcome {
                        subagents_preserved: true,
                        ..Default::default()
                    };
                }
                let run_id = entry.run_id.clone();
                let cancel_tx = entry.cancel_tx.take();
                if let Some(done_rx) = entry.done_rx.clone() {
                    // load-bearing: keep real runner entries in `active_runs` until the runner
                    // exits (`finish_active_run` / `ActiveRunCompletion::drop`). Removing early
                    // lets a follow-up stop or Run Now after a timeout/disconnect see no active
                    // run and spawn a second colliding turn concurrently.
                    entry.stopping = true;
                    Some((run_id, cancel_tx, Some(done_rx)))
                } else {
                    runs.remove(session_id);
                    Some((run_id, cancel_tx, None))
                }
            } else {
                None
            }
        };
        if record_manual_fence {
            let _ = self.record_manual_stop_fence(session_id);
        }
        let Some((run_id, cancel_tx, done_rx)) = stop_target else {
            if !self.active_runs.lock().contains_key(session_id) {
                let _ = self.set_session_running(session_id, false);
            }
            return StopActiveRunOutcome::default();
        };
        let interrupted_run_id = Some(run_id);
        if let Some(tx) = cancel_tx {
            let _ = tx.send(());
        }
        match done_rx {
            Some(mut done_rx) => {
                let completed = tokio::time::timeout(timeout, async {
                    if *done_rx.borrow() {
                        return;
                    }
                    let _ = done_rx.wait_for(|&done| done).await;
                })
                .await
                .is_ok();
                if completed && !self.active_runs.lock().contains_key(session_id) {
                    let _ = self.set_session_running(session_id, false);
                }
                StopActiveRunOutcome {
                    stopped: completed,
                    runner_owns_event: true,
                    timed_out: !completed,
                    interrupted_run_id,
                    ..Default::default()
                }
            }
            None => {
                if !self.active_runs.lock().contains_key(session_id) {
                    let _ = self.set_session_running(session_id, false);
                }
                if let Some(rid) = interrupted_run_id.as_deref() {
                    if let Some(queue) = self.queue_owner.read().upgrade() {
                        if let Some(mb) = queue.mailbox() {
                            mb.complete_wake(session_id, rid);
                        }
                    }
                }
                StopActiveRunOutcome {
                    stopped: true,
                    interrupted_run_id,
                    ..Default::default()
                }
            }
        }
    }

    /// Record the explicit user Stop fence so a later restart never auto-resumes a manually stopped turn.
    pub fn record_manual_stop_fence(&self, session_id: &str) -> Result<()> {
        let _guard = self.append_lock.lock();
        if let Some(mut sess) = self.local.get_session(PROFILE_LOCAL, session_id)? {
            let prev = sess
                .extra
                .get("_stop_recovery_through_seq")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if sess.latest_event_seq > prev {
                sess.extra.insert(
                    "_stop_recovery_through_seq".into(),
                    serde_json::json!(sess.latest_event_seq),
                );
                self.local.upsert_session(PROFILE_LOCAL, &sess)?;
            }
        }
        Ok(())
    }

    /// Resume eligible interrupted interactive turns on idle startup in their original native sessions
    /// (`AGENTSDOCK_RESUME_INTERRUPTED_TURNS=1`, matching 5ae6c870).
    pub fn resume_interrupted_turns(self: &Arc<Self>) -> usize {
        self.resume_interrupted_turns_with(crate::providers::spawn_provider_turn)
    }

    fn resume_interrupted_turns_with<F>(self: &Arc<Self>, mut spawn_fn: F) -> usize
    where
        F: FnMut(Arc<Self>, Session, String, String),
    {
        if !self.resume_interrupted_turns {
            return 0;
        }
        let candidates: Vec<RestartResumeCandidate> = {
            let mut guard = self.pending_restart_resumes.lock();
            std::mem::take(&mut *guard)
        };
        let mut resumed = 0usize;
        for cand in candidates {
            let Ok(Some(sess)) = self.get_session(&cand.session_id) else {
                continue;
            };
            if sess.running || sess.archived || sess.needs_user_action {
                continue;
            }
            if sess.latest_event_seq != cand.stop_marker_seq {
                // Newer user turn, rewind, or event superseded the restart marker.
                continue;
            }
            if !self.list_queued(&cand.session_id).unwrap_or_default().is_empty() {
                continue;
            }
            if crate::providers::existing_resume_id(&sess).as_deref()
                != Some(cand.native_session_id.as_str())
            {
                continue;
            }
            if sess.cwd.as_deref() != Some(cand.cwd.as_str()) || !Path::new(&cand.cwd).is_dir() {
                continue;
            }
            let stop_fence = sess
                .extra
                .get("_stop_recovery_through_seq")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if stop_fence >= cand.stop_marker_seq {
                continue;
            }
            let run_id = format!("run_{}", &Uuid::new_v4().simple().to_string()[..12]);
            let appended = self.append_event(
                &cand.session_id,
                Event {
                    event_type: "turn_started".into(),
                    run_id: Some(run_id.clone()),
                    backend: Some(sess.backend),
                    prompt: Some(String::new()),
                    purpose: Some(RESTART_RESUME_PURPOSE.into()),
                    provider_generated: true,
                    resumed_from_run_id: Some(cand.original_run_id.clone()),
                    resumed_from_seq: Some(cand.stop_marker_seq),
                    ..Default::default()
                },
                4096,
            );
            if appended.is_ok() {
                spawn_fn(
                    self.clone(),
                    sess,
                    run_id,
                    RESTART_RESUME_CONTINUATION_PROMPT.to_string(),
                );
                resumed += 1;
            }
        }
        resumed
    }

    fn set_session_running(&self, session_id: &str, running: bool) -> Result<()> {
        let _guard = self.append_lock.lock();
        if self.deleting_sessions.lock().contains(session_id) {
            return Ok(());
        }
        if let Some(mut sess) = self.local.get_session(PROFILE_LOCAL, session_id)? {
            if sess.running != running {
                let lsn = self.allocate_lsn();
                sess.running = running;
                sess.global_lsn = lsn;
                sess.updated_at = Some(Utc::now().to_rfc3339());
                self.local.upsert_session(PROFILE_LOCAL, &sess)?;
                self.invalidate_cache_and_persist_lsn(lsn);
                self.broadcast_summary(sess);
            }
        }
        Ok(())
    }

    pub fn record_provider_session_id(
        &self,
        session_id: &str,
        backend: Backend,
        provider_id: &str,
    ) -> Result<()> {
        if provider_id.trim().is_empty() {
            return Ok(());
        }
        let _guard = self.append_lock.lock();
        if self.deleting_sessions.lock().contains(session_id) {
            return Ok(());
        }
        if let Some(mut sess) = self.local.get_session(PROFILE_LOCAL, session_id)? {
            let extra_key = match backend {
                Backend::Claude => "claude_session_id",
                Backend::Codex => "codex_thread_id",
                Backend::Cursor => "cursor_session_id",
                Backend::Gemini => "gemini_session_id",
                Backend::OpenCode => "opencode_session_id",
            };
            let lsn = self.allocate_lsn();
            if backend == Backend::Claude {
                if sess.fork_from.as_ref().and_then(|v| v.as_str()) != Some(provider_id) {
                    sess.fork_from = None;
                    sess.extra.remove("fork_resume_session_at");
                }
            }
            sess.provider_session_id = Some(provider_id.to_string());
            sess.extra
                .insert(extra_key.into(), serde_json::json!(provider_id));
            sess.extra
                .insert("session_id".into(), serde_json::json!(provider_id));
            sess.global_lsn = lsn;
            self.local.upsert_session(PROFILE_LOCAL, &sess)?;
            self.invalidate_cache_and_persist_lsn(lsn);
            self.broadcast_summary(sess);
        }
        Ok(())
    }

    pub fn list_remote_servers(&self) -> Vec<serde_json::Value> {
        self.local
            .get_pref("server", "remote_servers")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<Vec<serde_json::Value>>(&s).ok())
            .unwrap_or_default()
    }

    pub fn upsert_remote_server(&self, mut server: serde_json::Value) -> Result<Vec<serde_json::Value>> {
        let mut servers = self.list_remote_servers();
        let id = server
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("rem_{}", &Uuid::new_v4().simple().to_string()[..10]));
        if let Some(obj) = server.as_object_mut() {
            obj.insert("id".into(), serde_json::json!(id));
        }
        servers.retain(|item| item.get("id").and_then(|v| v.as_str()) != Some(id.as_str()));
        servers.push(server);
        self.local
            .set_pref("server", "remote_servers", &serde_json::to_string(&servers)?)?;
        Ok(servers)
    }

    pub fn delete_remote_server(&self, remote_id: &str) -> Result<Vec<serde_json::Value>> {
        let mut servers = self.list_remote_servers();
        servers.retain(|item| item.get("id").and_then(|v| v.as_str()) != Some(remote_id));
        self.local
            .set_pref("server", "remote_servers", &serde_json::to_string(&servers)?)?;
        Ok(servers)
    }

    /// Idempotent turn admission spawning the real provider CLI subprocess asynchronously.
    pub fn admit_turn(
        self: &Arc<Self>,
        session_id: &str,
        prompt: String,
        client_request_id: Option<&str>,
    ) -> Result<(String, bool)> {
        if let Some(req_id) = client_request_id {
            if !req_id.is_empty() {
                let mut seen = self.idempotent_requests.lock();
                if !seen.insert(format!("{}:{}", session_id, req_id)) {
                    return Ok((req_id.to_string(), true)); // Already admitted -> idempotent no-op!
                }
            }
        }
        let run_id = format!("run_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let sess = self
            .local
            .get_session(PROFILE_LOCAL, session_id)?
            .ok_or_else(|| anyhow!("session not found: {}", session_id))?;

        self.append_event(
            session_id,
            Event {
                event_type: "turn_started".into(),
                run_id: Some(run_id.clone()),
                backend: Some(sess.backend),
                prompt: Some(prompt.clone()),
                ..Default::default()
            },
            4096,
        )?;
        let _ = self.adopt_prompt_title(session_id, &prompt);
        let refreshed = self.get_session(session_id)?.unwrap_or(sess);

        crate::providers::spawn_provider_turn(self.clone(), refreshed, run_id.clone(), prompt);

        Ok((run_id, false))
    }

    /// Rehydrates `ev.output` from the content-addressed blob store for non-`skeleton_events_v1`
    /// clients when `ev.output` was compacted into `ev.output_blob`.
    pub fn rehydrate_event_output(&self, ev: &mut Event) -> bool {
        if ev.output.is_some() {
            return false;
        }
        let Some(ref blob) = ev.output_blob else {
            return false;
        };
        if let Ok(Some(bytes)) = self.local.get_blob(&blob.sha256) {
            ev.output = Some(String::from_utf8_lossy(&bytes).into_owned());
            return true;
        }
        false
    }

    pub fn load_events_page(
        &self,
        session_id: &str,
        after: i64,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<Event>> {
        self.load_events_page_with_options(session_id, after, before, limit, false)
    }

    pub fn load_events_page_with_options(
        &self,
        session_id: &str,
        after: i64,
        before: Option<i64>,
        limit: usize,
        skeleton_client: bool,
    ) -> Result<Vec<Event>> {
        self.load_events_page_filtered(
            session_id,
            after,
            before,
            limit,
            after <= 0,
            skeleton_client,
            EventPageFilter::All,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn load_events_page_filtered(
        &self,
        session_id: &str,
        after: i64,
        before: Option<i64>,
        limit: usize,
        tail: bool,
        skeleton_client: bool,
        filter: EventPageFilter,
    ) -> Result<Vec<Event>> {
        let clamped = limit.clamp(1, MAX_EVENT_RESPONSE_LIMIT);
        let raw = self.local.load_events_window_filtered(
            PROFILE_LOCAL,
            session_id,
            after,
            before,
            clamped,
            tail,
            filter,
        )?;
        let mut out = Vec::with_capacity(raw.len());
        for ev in raw {
            if ev.server_internal
                || ev.event_type == "_event_sequence_checkpoint"
                || !event_files_belong_to_session(&ev, session_id)
            {
                continue;
            }
            let mut safe = client_safe_event(&ev);
            if !skeleton_client {
                self.rehydrate_event_output(&mut safe);
            }
            out.push(safe);
        }
        Ok(out)
    }

    pub fn load_events_range_asc(
        &self,
        session_id: &str,
        through_seq: Option<i64>,
        skeleton_client: bool,
    ) -> Result<Vec<Event>> {
        let raw = self
            .local
            .load_events_range_asc(PROFILE_LOCAL, session_id, through_seq)?;
        let mut out = Vec::with_capacity(raw.len());
        for ev in raw {
            if ev.server_internal
                || ev.event_type == "_event_sequence_checkpoint"
                || !event_files_belong_to_session(&ev, session_id)
            {
                continue;
            }
            let mut safe = client_safe_event(&ev);
            if !skeleton_client {
                self.rehydrate_event_output(&mut safe);
            }
            out.push(safe);
        }
        Ok(out)
    }

    pub fn count_events_window(
        &self,
        session_id: &str,
        after: i64,
        before: Option<i64>,
    ) -> Result<usize> {
        self.count_events_window_filtered(session_id, after, before, EventPageFilter::All)
    }

    pub fn count_events_window_filtered(
        &self,
        session_id: &str,
        after: i64,
        before: Option<i64>,
        filter: EventPageFilter,
    ) -> Result<usize> {
        self.local
            .count_events_window_filtered(PROFILE_LOCAL, session_id, after, before, filter)
    }

    pub fn max_event_seq(&self, session_id: &str) -> Result<i64> {
        self.local.max_local_event_seq(PROFILE_LOCAL, session_id)
    }

    pub fn load_all_events_asc(&self, session_id: &str) -> Result<Vec<Event>> {
        self.local
            .load_events_range_asc(PROFILE_LOCAL, session_id, None)
    }

    pub fn try_begin_session_rewind(
        self: &Arc<Self>,
        session_id: &str,
    ) -> Option<SessionRewindGuard> {
        let mut set = self.rewinding_sessions.lock();
        if set.insert(session_id.to_string()) {
            Some(SessionRewindGuard {
                store: Arc::clone(self),
                session_id: session_id.to_string(),
            })
        } else {
            None
        }
    }

    pub fn is_session_rewinding(&self, session_id: &str) -> bool {
        self.rewinding_sessions.lock().contains(session_id)
    }

    pub fn rewind_session(&self, session_id: &str, through_seq: i64) -> Result<usize> {
        let outcome = self.rewind_session_detailed(
            session_id,
            through_seq.saturating_add(1),
            None,
            None,
            ProviderRewindUpdate::Keep,
            false,
        )?;
        Ok(outcome.removed_events)
    }

    pub fn rewind_session_detailed(
        &self,
        session_id: &str,
        from_seq: i64,
        to_run_id: Option<&str>,
        provider_rewind: Option<&str>,
        provider_update: ProviderRewindUpdate,
        emit_tombstone: bool,
    ) -> Result<RewindOutcome> {
        let keep_through_seq = from_seq.saturating_sub(1).max(0);
        let _guard = self.append_lock.lock();
        if self.deleting_sessions.lock().contains(session_id) {
            return Err(anyhow!("session not found: {}", session_id));
        }
        let Some(existing_sess) = self.local.get_session(PROFILE_LOCAL, session_id)? else {
            return Err(anyhow!("session not found: {}", session_id));
        };
        let old_max_seq = existing_sess
            .latest_event_seq
            .max(self.local.max_local_event_seq(PROFILE_LOCAL, session_id)?);
        let through_seq = old_max_seq.max(from_seq);

        let canvas_snap_dir = self
            .state_dir
            .join("sessions")
            .join(crate::surfaces_folders::sanitize_segment(session_id))
            .join("code_diffs/canvases");
        let code_diff_dir = crate::workspace_git_api::code_diffs_dir(self, session_id);
        let run_split = if canvas_snap_dir.is_dir() || code_diff_dir.is_dir() {
            self.local
                .load_event_run_ids_split(PROFILE_LOCAL, session_id, keep_through_seq)
                .ok()
        } else {
            None
        };

        let deleted = self
            .local
            .apply_rewind(PROFILE_LOCAL, session_id, keep_through_seq)?;

        let apply_provider_update = |sess: &mut Session| {
            let extra_key = match sess.backend {
                Backend::Claude => "claude_session_id",
                Backend::Codex => "codex_thread_id",
                Backend::Cursor => "cursor_session_id",
                Backend::Gemini => "gemini_session_id",
                Backend::OpenCode => "opencode_session_id",
            };
            match &provider_update {
                ProviderRewindUpdate::Keep => {}
                ProviderRewindUpdate::Clear => {
                    sess.provider_session_id = None;
                    sess.fork_from = None;
                    sess.extra.remove("fork_resume_session_at");
                    sess.extra.remove("gemini_session_cwd");
                    sess.extra.remove("cursor_session_cwd");
                    sess.extra.remove("codex_instruction_hash");
                    sess.extra.remove("gemini_instruction_hash");
                    sess.extra.remove("cursor_instruction_hash");
                    sess.extra.insert(extra_key.into(), serde_json::Value::Null);
                    sess.extra.insert("session_id".into(), serde_json::Value::Null);
                }
                ProviderRewindUpdate::Replace(new_id) => {
                    sess.provider_session_id = Some(new_id.clone());
                    sess.fork_from = None;
                    sess.extra.remove("fork_resume_session_at");
                    sess.extra.insert(extra_key.into(), serde_json::json!(new_id));
                    sess.extra.insert("session_id".into(), serde_json::json!(new_id));
                }
                ProviderRewindUpdate::ClaudeFork {
                    fork_from,
                    resume_session_at,
                } => {
                    sess.fork_from = Some(serde_json::json!(fork_from));
                    sess.extra.insert(
                        "fork_resume_session_at".into(),
                        serde_json::json!(resume_session_at),
                    );
                }
            }
            if keep_through_seq == 0 {
                sess.backend_locked = false;
            }
        };

        let updated_sess = if emit_tombstone {
            let post_rewind = self
                .local
                .get_session(PROFILE_LOCAL, session_id)?
                .unwrap_or_else(|| existing_sess.clone());
            let mut tombstone = Event {
                session_id: session_id.to_string(),
                event_type: "history_rewound".into(),
                backend: Some(post_rewind.backend),
                history_revision: Some(post_rewind.history_revision),
                ..Default::default()
            };
            tombstone.extra.insert("from_seq".into(), serde_json::json!(from_seq));
            tombstone.extra.insert("through_seq".into(), serde_json::json!(through_seq));
            tombstone.extra.insert("removed_events".into(), serde_json::json!(deleted));
            if let Some(rid) = to_run_id.filter(|s| !s.is_empty()) {
                tombstone.extra.insert("to_run_id".into(), serde_json::json!(rid));
            }
            if let Some(pr) = provider_rewind {
                tombstone.extra.insert("provider_rewind".into(), serde_json::json!(pr));
            }
            let next_lsn = self.allocate_lsn();
            let (written_ev, sess) = self.local.append_event_tx(
                PROFILE_LOCAL,
                session_id,
                tombstone,
                next_lsn,
                |sess, _written| {
                    apply_provider_update(sess);
                    sess.running = false;
                },
            )?;
            self.invalidate_cache_and_persist_lsn(next_lsn);
            let tx = self.session_channel(session_id);
            let _ = tx.send(written_ev.clone());
            if self.event_bus.receiver_count() > 0 {
                self.event_bus.publish_event(session_id, &written_ev);
            }
            self.broadcast_summary(sess.clone());
            self.event_bus.state().bump_summary();
            self.event_bus.state().bump_health();
            sess
        } else {
            let lsn = self.allocate_lsn();
            let mut sess = self
                .local
                .get_session(PROFILE_LOCAL, session_id)?
                .unwrap_or(existing_sess);
            apply_provider_update(&mut sess);
            sess.global_lsn = lsn;
            sess.updated_at = Some(Utc::now().to_rfc3339());
            self.local.upsert_session(PROFILE_LOCAL, &sess)?;
            self.invalidate_cache_and_persist_lsn(lsn);
            self.broadcast_summary(sess.clone());
            sess
        };

        let had_emergencies = self.emergency_alert_counts.lock().contains_key(session_id);
        drop(_guard);
        if let Some((kept_runs, removed_runs)) = run_split {
            if canvas_snap_dir.is_dir() {
                let _ = crate::canvas_api::restore_session_canvases(
                    &self.state_dir,
                    session_id,
                    &kept_runs,
                    &removed_runs,
                );
            }
            if code_diff_dir.is_dir() {
                for rid in &removed_runs {
                    let safe_rid: String = rid
                        .chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                                c
                            } else {
                                '_'
                            }
                        })
                        .collect();
                    let _ = std::fs::remove_file(code_diff_dir.join(format!("{safe_rid}.patch")));
                    let _ = std::fs::remove_file(code_diff_dir.join(format!("{safe_rid}.json")));
                    let _ = std::fs::remove_file(code_diff_dir.join("checkpoints").join(&safe_rid));
                }
            }
        }
        if had_emergencies {
            let count = crate::emergency_api::unacknowledged_emergency_count(self, session_id);
            let mut counts = self.emergency_alert_counts.lock();
            if count > 0 {
                counts.insert(session_id.to_string(), count);
            } else {
                counts.remove(session_id);
            }
        }
        let history_revision = updated_sess.history_revision;
        Ok(RewindOutcome {
            from_seq,
            through_seq,
            removed_events: deleted,
            provider_rewind: provider_rewind.map(ToString::to_string),
            history_revision,
            session: updated_sess,
        })
    }

    pub fn fork_session(
        &self,
        source_id: &str,
        through_seq: Option<i64>,
        title: Option<String>,
    ) -> Result<Session> {
        let _guard = self.append_lock.lock();
        if self.deleting_sessions.lock().contains(source_id) {
            return Err(anyhow!("session not found"));
        }
        let src = self
            .local
            .get_session(PROFILE_LOCAL, source_id)?
            .ok_or_else(|| anyhow!("session not found"))?;
        let mut events = self
            .local
            .load_events_range_asc(PROFILE_LOCAL, source_id, through_seq)?;
        let lsn = self.allocate_lsn();
        let now = Utc::now().to_rfc3339();
        let new_id = format!("sess_{}", &Uuid::new_v4().simple().to_string()[..16]);

        let mut forked_extra = src.extra.clone();
        for strip_key in [
            "claude_session_id",
            "codex_thread_id",
            "cursor_session_id",
            "gemini_session_id",
            "opencode_session_id",
            "session_id",
            "_stop_recovery_through_seq",
            "_fork_initializing",
            "_group_chat_internal",
            "_title_source",
            "_title_auto_value",
            "_title_seed",
            "_title_generation_attempted",
            "scheduled_job_run",
        ] {
            forked_extra.remove(strip_key);
        }
        forked_extra.insert("_title_source".into(), serde_json::Value::String("manual".into()));

        let mut max_seq = 0i64;
        let mut latest_event_at = None;
        let mut latest_event_type = None;
        let mut latest_agent_seq = 0i64;
        let mut latest_agent_at = None;
        let mut latest_agent_type = None;
        for ev in &mut events {
            ev.session_id = new_id.clone();
            if ev.seq >= max_seq {
                max_seq = ev.seq;
                latest_event_at = Some(ev.ts.clone());
                latest_event_type = Some(ev.event_type.clone());
            }
            if is_agent_visible_event(ev) && ev.seq >= latest_agent_seq {
                latest_agent_seq = ev.seq;
                latest_agent_at = Some(ev.ts.clone());
                latest_agent_type = Some(ev.event_type.clone());
            }
        }

        let forked = Session {
            id: new_id,
            title: title.unwrap_or_else(|| format!("{} (Fork)", src.title)),
            folder: Some(src.folder.unwrap_or_else(|| "General".into())),
            cwd: src.cwd,
            backend: src.backend,
            model: src.model,
            effort: src.effort,
            permission_mode: src.permission_mode,
            system_prompt: src.system_prompt,
            backend_locked: !events.is_empty(),
            parent_id: Some(source_id.to_string()),
            fork_from: Some(serde_json::json!({
                "session_id": source_id,
                "through_seq": through_seq.or((max_seq > 0).then_some(max_seq)),
            })),
            sort_order: src.sort_order,
            subagent_limit: src.subagent_limit,
            codex_provider: src.codex_provider,
            codex_provider_catalog: src.codex_provider_catalog,
            created_at: Some(now.clone()),
            updated_at: Some(now),
            latest_event_seq: max_seq,
            latest_event_at,
            latest_event_type,
            latest_agent_event_seq: latest_agent_seq,
            latest_agent_event_at: latest_agent_at,
            latest_agent_event_type: latest_agent_type,
            last_read_agent_event_seq: latest_agent_seq,
            global_lsn: lsn,
            extra: forked_extra,
            ..Default::default()
        };
        self.local.upsert_session(PROFILE_LOCAL, &forked)?;
        if !events.is_empty() {
            self.local.upsert_events(PROFILE_LOCAL, &events)?;
        }
        self.invalidate_cache_and_persist_lsn(lsn);
        self.broadcast_summary(forked.clone());
        Ok(forked)
    }

    pub fn put_blob(&self, data: &[u8], mime: Option<&str>) -> Result<String> {
        self.local.put_blob(data, mime)
    }

    pub fn get_blob(&self, sha256: &str) -> Result<Option<Vec<u8>>> {
        self.local.get_blob(sha256)
    }

    pub fn get_blob_with_mime(&self, sha256: &str) -> Result<Option<(Vec<u8>, Option<String>)>> {
        self.local.get_blob_with_mime(sha256)
    }

    pub fn head_blob(&self, sha256: &str) -> Result<Option<(u64, Option<String>)>> {
        self.local.head_blob(sha256)
    }

    /// Snapshot all sessions into `<state_dir>/sessions-backups/` with 10-snapshot rotation.
    pub fn rotate_sessions_backup(&self) -> Result<PathBuf> {
        let backup_dir = self.state_dir.join("sessions-backups");
        std::fs::create_dir_all(&backup_dir)?;
        let sessions = self.local.list_sessions(PROFILE_LOCAL)?;
        let ts = Utc::now().format("%Y%m%dT%H%M%S%.3fZ");
        let target = backup_dir.join(format!("sessions-{ts}-{}.json", &Uuid::new_v4().simple().to_string()[..6]));
        let body = serde_json::to_vec_pretty(&serde_json::json!({
            "server_identity": self.server_identity,
            "created_at": Utc::now().to_rfc3339(),
            "sessions": sessions,
        }))?;
        let tmp = backup_dir.join(format!(".backup-{}.tmp", Uuid::new_v4().simple()));
        crate::process_guard::write_private_atomic_file(&tmp, &target, &body)?;
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&backup_dir)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("sessions-") && n.ends_with(".json"))
            })
            .collect();
        entries.sort();
        if entries.len() > MAX_SESSION_BACKUPS {
            let excess = entries.len() - MAX_SESSION_BACKUPS;
            for old in entries.into_iter().take(excess) {
                let _ = std::fs::remove_file(old);
            }
        }
        Ok(target)
    }

    fn abandoned_fork_threads_path(&self) -> PathBuf {
        self.state_dir.join("admin").join("abandoned-fork-threads.json")
    }

    pub fn list_abandoned_fork_threads(&self) -> Vec<AbandonedForkThread> {
        std::fs::read_to_string(self.abandoned_fork_threads_path())
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<AbandonedForkThread>>(&raw).ok())
            .unwrap_or_default()
    }

    pub fn record_abandoned_fork_thread(
        &self,
        session_id: &str,
        backend: Backend,
        provider_session_id: &str,
    ) -> Result<()> {
        let path = self.abandoned_fork_threads_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut items = self.list_abandoned_fork_threads();
        items.retain(|i| !(i.session_id == session_id && i.provider_session_id == provider_session_id));
        items.push(AbandonedForkThread {
            session_id: session_id.to_string(),
            backend: backend.as_str().to_string(),
            provider_session_id: provider_session_id.to_string(),
            created_at: Utc::now().to_rfc3339(),
        });
        let body = serde_json::to_vec_pretty(&items)?;
        let tmp = path.with_file_name(format!(".abandoned-fork-{}.tmp", Uuid::new_v4().simple()));
        crate::process_guard::write_private_atomic_file(&tmp, &path, &body)?;
        Ok(())
    }

    pub fn clear_abandoned_fork_thread(&self, session_id: &str, provider_session_id: &str) -> Result<()> {
        let path = self.abandoned_fork_threads_path();
        let mut items = self.list_abandoned_fork_threads();
        let before = items.len();
        items.retain(|i| !(i.session_id == session_id && i.provider_session_id == provider_session_id));
        if items.len() != before {
            let body = serde_json::to_vec_pretty(&items)?;
            let tmp = path.with_file_name(format!(".abandoned-fork-{}.tmp", Uuid::new_v4().simple()));
            crate::process_guard::write_private_atomic_file(&tmp, &path, &body)?;
        }
        Ok(())
    }

    pub fn search_fts(&self, query: &str, session_id: Option<&str>, limit: usize) -> Result<Vec<agentsdock_core::SearchHit>> {
        self.local.search_fts(PROFILE_LOCAL, query, session_id, limit)
    }

    pub fn search_event_seqs(
        &self,
        query: &str,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, i64)>> {
        self.local.search_event_seqs(PROFILE_LOCAL, query, session_id, limit)
    }

    pub fn load_events_by_seqs(&self, session_id: &str, seqs: &[i64]) -> Result<Vec<Event>> {
        self.local.load_events_by_seqs(PROFILE_LOCAL, session_id, seqs)
    }

    pub fn list_jobs(&self) -> Result<Vec<Job>> {
        self.local.list_jobs(PROFILE_LOCAL)
    }

    pub fn upsert_job(&self, job: &Job) -> Result<()> {
        self.local.upsert_job(PROFILE_LOCAL, job)?;
        self.refresh_jobs_count();
        self.bump_lsn();
        Ok(())
    }

    pub fn delete_job(&self, job_id: &str) -> Result<()> {
        self.local.delete_job(PROFILE_LOCAL, job_id)?;
        self.refresh_jobs_count();
        self.bump_lsn();
        Ok(())
    }

    pub fn list_surfaces(&self) -> Result<Vec<Surface>> {
        self.local.list_surfaces(PROFILE_LOCAL)
    }

    pub fn get_folder_order(&self) -> Result<Vec<String>> {
        Ok(self
            .local
            .get_pref(PROFILE_LOCAL, "folder_order")?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default())
    }

    pub fn set_folder_order(&self, order: &[String]) -> Result<()> {
        self.local
            .set_pref(PROFILE_LOCAL, "folder_order", &serde_json::to_string(order)?)?;
        self.bump_lsn();
        Ok(())
    }

    pub fn list_files(&self, session_id: &str) -> Result<Vec<agentsdock_proto::AgentFile>> {
        self.local.list_files(PROFILE_LOCAL, session_id)
    }

    pub fn upsert_file(&self, file: &agentsdock_proto::AgentFile) -> Result<()> {
        self.local.upsert_file(PROFILE_LOCAL, file)?;
        self.bump_lsn();
        Ok(())
    }

    pub fn get_file_by_id(&self, file_id: &str) -> Result<Option<agentsdock_proto::AgentFile>> {
        self.local.get_file_by_id(PROFILE_LOCAL, file_id)
    }

    pub fn upsert_pin(&self, pin: &PinnedItem) -> Result<()> {
        self.local.upsert_pin(PROFILE_LOCAL, pin)?;
        self.bump_lsn();
        Ok(())
    }

    pub fn delete_pin(&self, session_id: &str, pin_id: &str) -> Result<()> {
        self.local.delete_pin(PROFILE_LOCAL, session_id, pin_id)?;
        self.bump_lsn();
        Ok(())
    }

    pub fn upsert_surface(&self, s: &Surface) -> Result<()> {
        self.local.upsert_surface(PROFILE_LOCAL, s)?;
        self.bump_lsn();
        Ok(())
    }

    pub fn delete_surface(&self, surface_id: &str) -> Result<()> {
        self.close_pty(surface_id);
        self.local.delete_surface(PROFILE_LOCAL, surface_id)?;
        self.bump_lsn();
        Ok(())
    }

    pub fn get_or_spawn_pty(
        &self,
        terminal_id: &str,
        cols: u16,
        rows: u16,
        cwd: Option<&str>,
    ) -> Result<Arc<PtySession>> {
        let mut map = self.ptys.lock();
        if let Some(existing) = map.get(terminal_id) {
            if existing.is_alive() {
                return Ok(existing.clone());
            }
        }
        let spawned = PtySession::spawn(terminal_id, cols, rows, cwd)?;
        map.insert(terminal_id.to_string(), spawned.clone());
        Ok(spawned)
    }

    pub fn get_pty(&self, terminal_id: &str) -> Option<Arc<PtySession>> {
        self.ptys.lock().get(terminal_id).cloned()
    }

    pub fn close_pty(&self, terminal_id: &str) {
        if let Some(pty) = self.ptys.lock().remove(terminal_id) {
            pty.kill();
        }
    }

    pub fn list_group_chats(&self) -> Result<Vec<GroupChat>> {
        self.local.list_group_chats(PROFILE_LOCAL)
    }

    pub fn list_pins(&self, session_id: &str) -> Result<Vec<PinnedItem>> {
        self.local.list_pins(PROFILE_LOCAL, session_id)
    }

    pub fn list_queued(&self, session_id: &str) -> Result<Vec<QueuedTurn>> {
        if let Some(queue) = self.queue_owner.read().upgrade() {
            return queue.queue_snapshot(session_id);
        }
        self.list_imported_queue(session_id)
    }

    pub(crate) fn list_imported_queue(&self, session_id: &str) -> Result<Vec<QueuedTurn>> {
        self.local.list_queued_turns(PROFILE_LOCAL, session_id)
    }

    pub fn subscribe_session(&self, session_id: &str) -> broadcast::Receiver<Event> {
        self.session_channel(session_id).subscribe()
    }

    pub fn event_bus(&self) -> &crate::event_bus::EventBus {
        &self.event_bus
    }

    pub fn subscribe_wire_events(&self) -> broadcast::Receiver<Arc<crate::event_bus::SafeWireEvent>> {
        self.event_bus.subscribe()
    }

    fn broadcast_summary(&self, sess: Session) {
        let _ = self.session_change_tx.send(SessionChangeEvent::Summary(sess.clone()));
        let _ = self.summary_tx.send(sess);
    }

    fn broadcast_deletion(&self, session_id: String) {
        let _ = self.session_change_tx.send(SessionChangeEvent::Deleted(session_id.clone()));
        let _ = self.deleted_tx.send(session_id);
    }

    pub fn subscribe_summaries(&self) -> broadcast::Receiver<Session> {
        self.summary_tx.subscribe()
    }

    pub fn subscribe_deletions(&self) -> broadcast::Receiver<String> {
        self.deleted_tx.subscribe()
    }

    pub fn subscribe_session_changes(&self) -> broadcast::Receiver<SessionChangeEvent> {
        self.session_change_tx.subscribe()
    }

    pub fn is_session_deleted_tombstone(&self, session_id: &str) -> bool {
        self.deleted_sessions.lock().iter().any(|(_, id)| id == session_id)
    }

    fn session_channel(&self, session_id: &str) -> broadcast::Sender<Event> {
        let mut map = self.event_hub.lock();
        map.entry(session_id.to_string())
            .or_insert_with(|| broadcast::channel(512).0)
            .clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HealthCacheKey {
    lsn: u64,
    active_count: usize,
    tunnels_total: usize,
    surfaces_rev: u64,
    folder_rev: u64,
    group_rev: u64,
    unack_emergencies: usize,
    quic_port: u16,
}

fn load_queued_counts_from_disk(state_dir: &Path) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    let queues_dir = state_dir.join("queues");
    if let Ok(entries) = std::fs::read_dir(&queues_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&p) {
                if let Ok(items) = serde_json::from_str::<Vec<QueuedTurn>>(&text) {
                    if let Some(sid) = items.first().map(|t| t.session_id.clone()).filter(|s| !s.is_empty()) {
                        counts.insert(sid, items.len());
                    }
                }
            }
        }
    }
    counts
}

struct HealthCacheEntry {
    key: HealthCacheKey,
    cached_at: Instant,
    json_bytes: axum::body::Bytes,
}

struct SessionsCacheEntry {
    lsn: u64,
    full: Vec<Session>,
    summary: Vec<Session>,
    summary_http_json: axum::body::Bytes,
    summary_http_gzip: axum::body::Bytes,
    summary_http_etag: String,
    summary_per_item_json: Vec<(u64, Vec<u8>)>,
}

/// Strip detail-only fields, heavy internal checkpoints, subagent logs, and token-usage snapshots
/// when serving `/api/sessions?summary=true` and ADK2 QUIC summary deltas, matching Python
/// `public_session(..., summary=True)` while keeping `emergency_alert` sparse (omitted when null).
pub fn public_session_summary(s: &Session) -> Session {
    let mut out = s.clone();
    out.system_prompt = None;
    out.provider_session_id = None;
    out.permission_mode = None;
    out.extra.retain(|k, v| {
        if k == "emergency_alert" && v.is_null() {
            return false;
        }
        !k.starts_with('_')
            && !k.ends_with("_snapshot")
            && !k.ends_with("_audit")
            && !k.starts_with("provider_team_mail")
            && !k.starts_with("provider_cross_chat")
            && !k.starts_with("cross_chat_")
            && !matches!(
                k.as_str(),
                "agent_handoff_routes"
                    | "codex_token_usage"
                    | "codex_thread_lineage"
                    | "codex_instruction_hash"
                    | "codex_thread_status"
                    | "claude_background_reconciliation"
                    | "codex_subagents"
                    | "memory_seed"
                    | "claude_session_id"
                    | "codex_thread_id"
                    | "cursor_session_id"
                    | "gemini_session_id"
                    | "opencode_session_id"
                    | "session_id"
                    | "claude_permission_mode"
                    | "cursor_permission_mode"
                    | "gemini_permission_mode"
                    | "opencode_permission_mode"
                    | "codex_approval_policy"
                    | "codex_sandbox_mode"
                    | "codex_permission_profile"
                    | "provider_jobs_access"
                    | "auto_title_enabled"
            )
    });
    out
}

pub fn project_session_summary(s: &Session) -> Session {
    public_session_summary(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_exposes_runtimes_and_interrupted_turn_resume_capability() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("health.sqlite3");
        let store_off =
            ServerStore::open_with_resume_interrupted(db.to_str().unwrap(), "test".into(), "".into(), false)
                .unwrap();
        let h_off = store_off.health().unwrap();
        assert_eq!(h_off.capabilities["agent_team_v2"]["version"], 2);
        let v1 = &h_off.capabilities["agent_team_messages_v1"];
        assert_eq!(v1["version"], 1);
        assert_eq!(v1["recipient_kinds"], serde_json::json!(["server", "human", "all"]));
        assert_eq!(v1["reference_kinds"], serde_json::json!(["recipient", "skill"]));
        assert_eq!(
            h_off.capabilities.get("local_interrupted_turn_resume_v1"),
            Some(&serde_json::Value::Bool(false))
        );
        for backend in ["claude", "codex", "cursor", "gemini", "opencode"] {
            assert!(h_off.runtimes.contains_key(backend), "missing runtime diagnostic for {backend}");
        }

        let store_on =
            ServerStore::open_with_resume_interrupted(db.to_str().unwrap(), "test".into(), "".into(), true)
                .unwrap();
        let h_on = store_on.health().unwrap();
        assert_eq!(
            h_on.capabilities.get("local_interrupted_turn_resume_v1"),
            Some(&serde_json::Value::Bool(true))
        );
    }

    #[tokio::test]
    async fn interrupted_turn_recovery_resumes_only_eligible_native_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("restart_resume.sqlite3");
        let cwd = dir.path().to_string_lossy().to_string();

        {
            let store = ServerStore::open_with_resume_interrupted(
                db.to_str().unwrap(),
                "test".into(),
                "".into(),
                true,
            )
            .unwrap();

            // 1. Eligible session: running=true, native id + valid cwd, no stop fence
            let s_ok = store
                .create_session(Some("s_ok".into()), "OK".into(), Backend::Cursor, None, Some(cwd.clone()), None, None)
                .unwrap();
            store.record_provider_session_id(&s_ok.id, Backend::Cursor, "cur-native-1").unwrap();
            store
                .append_event(
                    &s_ok.id,
                    Event {
                        event_type: "turn_started".into(),
                        run_id: Some("run_orig".into()),
                        backend: Some(Backend::Cursor),
                        prompt: Some("secret user prompt".into()),
                        ..Default::default()
                    },
                    4096,
                )
                .unwrap();

            // 2. Manually stopped session: has stop fence >= start.seq
            let s_stopped = store
                .create_session(Some("s_stopped".into()), "Stopped".into(), Backend::Cursor, None, Some(cwd.clone()), None, None)
                .unwrap();
            store.record_provider_session_id(&s_stopped.id, Backend::Cursor, "cur-native-2").unwrap();
            store
                .append_event(
                    &s_stopped.id,
                    Event {
                        event_type: "turn_started".into(),
                        run_id: Some("run_man".into()),
                        backend: Some(Backend::Cursor),
                        prompt: Some("manual stop".into()),
                        ..Default::default()
                    },
                    4096,
                )
                .unwrap();
            store.record_manual_stop_fence(&s_stopped.id).unwrap();

            // 3. Archived session: ineligible
            let s_arch = store
                .create_session(Some("s_arch".into()), "Archived".into(), Backend::Cursor, None, Some(cwd.clone()), None, None)
                .unwrap();
            store.record_provider_session_id(&s_arch.id, Backend::Cursor, "cur-native-3").unwrap();
            store
                .append_event(
                    &s_arch.id,
                    Event {
                        event_type: "turn_started".into(),
                        run_id: Some("run_arch".into()),
                        backend: Some(Backend::Cursor),
                        prompt: Some("archived prompt".into()),
                        ..Default::default()
                    },
                    4096,
                )
                .unwrap();
            store.patch_session(&s_arch.id, &serde_json::json!({ "archived": true })).unwrap();

            // 4. Repeat restart_resume without progress: ineligible (prevents crash loops)
            let s_loop = store
                .create_session(Some("s_loop".into()), "Loop".into(), Backend::Cursor, None, Some(cwd.clone()), None, None)
                .unwrap();
            store.record_provider_session_id(&s_loop.id, Backend::Cursor, "cur-native-4").unwrap();
            store
                .append_event(
                    &s_loop.id,
                    Event {
                        event_type: "turn_started".into(),
                        run_id: Some("run_repeat".into()),
                        backend: Some(Backend::Cursor),
                        prompt: Some(String::new()),
                        purpose: Some(RESTART_RESUME_PURPOSE.into()),
                        provider_generated: true,
                        resumed_from_run_id: Some("run_older".into()),
                        resumed_from_seq: Some(1),
                        ..Default::default()
                    },
                    4096,
                )
                .unwrap();
        }

        // Reopen with recovery enabled (simulating server restart)
        let restarted = Arc::new(
            ServerStore::open_with_resume_interrupted(db.to_str().unwrap(), "test".into(), "".into(), true)
                .unwrap(),
        );
        // Verify crash stop markers were recorded
        let ok_events_before = restarted.load_events_page("s_ok", 0, None, 20).unwrap();
        let stop_marker = ok_events_before.last().unwrap();
        assert_eq!(stop_marker.event_type, "turn_stopped");
        assert_eq!(stop_marker.recovered_after_restart, Some(true));
        assert_eq!(stop_marker.local_resume_enrolled, Some(true));
        let stop_seq = stop_marker.seq;

        // Only s_ok should resume; s_stopped, s_arch, and s_loop must NOT resume
        let mut spawned: Vec<(String, String, String)> = Vec::new();
        let resumed_count = restarted.resume_interrupted_turns_with(|_store, sess, run_id, prompt| {
            spawned.push((sess.id, run_id, prompt));
        });
        assert_eq!(resumed_count, 1);
        assert_eq!(spawned.len(), 1);
        assert_eq!(spawned[0].0, "s_ok");
        assert_eq!(spawned[0].2, RESTART_RESUME_CONTINUATION_PROMPT);
        assert_ne!(spawned[0].2, "secret user prompt");

        let ok_events_after = restarted.load_events_page("s_ok", 0, None, 20).unwrap();
        let resumed_start = ok_events_after
            .iter()
            .find(|e| e.event_type == "turn_started" && e.purpose.as_deref() == Some(RESTART_RESUME_PURPOSE))
            .expect("expected restart_resume turn_started event");
        assert!(resumed_start.provider_generated);
        assert_eq!(resumed_start.prompt.as_deref(), Some(""));
        assert_eq!(resumed_start.resumed_from_run_id.as_deref(), Some("run_orig"));
        assert_eq!(resumed_start.resumed_from_seq, Some(stop_seq));

        for sid in ["s_stopped", "s_arch", "s_loop"] {
            let evs = restarted.load_events_page(sid, 0, None, 20).unwrap();
            assert!(
                !evs.iter().any(|e| e.event_type == "turn_started" && e.seq > 1),
                "{sid} should not have been auto-resumed: {:?}",
                evs
            );
        }

        // Calling resume_interrupted_turns() a second time must be a no-op
        assert_eq!(restarted.resume_interrupted_turns(), 0);
    }

    #[test]
    fn store_atomicity_tombstones_read_state_rewind_pagination_health_and_hygiene() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store_wire.sqlite3");

        let store = ServerStore::open(db.to_str().unwrap(), "Wire Test".into(), "tok123".into()).unwrap();
        let id1 = store.server_identity().to_string();
        assert!(dir.path().join("server-identity").exists());

        // Honest health contract: quic unavailable when port==0, Wave 1 + Wave 2 caps live
        let hj = store.health_json().unwrap();
        assert_eq!(hj["version"], RELEASE_VERSION);
        assert_eq!(hj["server_version"], RELEASE_VERSION);
        assert_eq!(hj["capabilities"]["adk2_quic_v1"]["available"], false);
        assert!(hj["capabilities"].get("canvas_v1").is_some());
        assert!(hj["capabilities"].get("side_questions").is_some());
        assert_eq!(hj["capabilities"]["server_updates"]["version"], 11);
        assert_eq!(hj["unacknowledged_emergency_count"], 0);
        assert!(hj.get("port_tunnel_status").is_some());
        store.set_quic_port(7851);
        assert_eq!(store.health_json().unwrap()["capabilities"]["adk2_quic_v1"]["available"], true);

        // Create visible + hidden sessions
        let s1 = store.create_session(Some("s1".into()), "Chat 1".into(), Backend::Claude, Some("Work".into()), None, None, None).unwrap();
        let s_hidden = store.create_session(Some("s_hidden".into()), "Hidden".into(), Backend::Claude, None, None, None, None).unwrap();
        store.patch_session(&s_hidden.id, &serde_json::json!({ "_fork_initializing": true })).unwrap();
        let listed = store.list_sessions().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "s1");

        // Summary broadcast filter & updated_at discipline
        let mut sum_rx = store.subscribe_summaries();
        let before_upd = store.get_session("s1").unwrap().unwrap().updated_at;
        let mut delta_ev = Event {
            event_type: "assistant_text".into(),
            text: Some("chunk".into()),
            delta: Some(true),
            ..Default::default()
        };
        delta_ev.extra.insert("provider_cross_chat_route_snapshot".into(), serde_json::json!({"secret": 1}));
        store.append_event("s1", delta_ev, 0).unwrap();
        assert!(sum_rx.try_recv().is_err(), "delta event must not flood summary_tx");
        assert_eq!(store.get_session("s1").unwrap().unwrap().updated_at, before_upd);

        // Agent-visible event tracking + blob compaction + non-skeleton rehydration
        let big_out = "x".repeat(5000);
        store.append_event("s1", Event {
            event_type: "tool_finished".into(),
            output: Some(big_out.clone()),
            ..Default::default()
        }, 512).unwrap();
        store.append_event("s1", Event {
            event_type: "turn_finished".into(),
            result_text: Some("done".into()),
            ..Default::default()
        }, 512).unwrap();
        assert!(sum_rx.try_recv().is_ok(), "turn_finished must broadcast to summary_tx");
        let after_turn = store.get_session("s1").unwrap().unwrap();
        assert_eq!(after_turn.latest_agent_event_seq, 3);
        assert_eq!(after_turn.latest_agent_event_type.as_deref(), Some("turn_finished"));
        assert!(after_turn.latest_agent_event_at.is_some());

        // Window pagination (after + before) + egress sanitization + blob rehydration
        let win = store.load_events_page("s1", 1, Some(3), 100).unwrap();
        assert_eq!(win.len(), 1);
        assert_eq!(win[0].seq, 2);
        assert_eq!(win[0].output.as_deref(), Some(big_out.as_str()));
        let all_safe = store.load_events_page("s1", 0, None, 100).unwrap();
        assert!(!all_safe[0].extra.contains_key("provider_cross_chat_route_snapshot"));
        let skel = store.load_events_page_with_options("s1", 1, Some(3), 100, true).unwrap();
        assert!(skel[0].output.is_none());
        assert!(skel[0].output_blob.is_some());

        // Read / Unread parity (no updated_at bump, bypass .max on unread)
        let upd_before_read = store.get_session("s1").unwrap().unwrap().updated_at;
        let read_s = store.mark_session_read("s1", None).unwrap();
        assert_eq!(read_s.last_read_agent_event_seq, 3);
        assert!(read_s.last_read_agent_event_at.is_some());
        assert!(!read_s.manual_unread);
        assert_eq!(read_s.updated_at, upd_before_read);
        let unread_s = store.mark_session_unread("s1").unwrap();
        assert_eq!(unread_s.last_read_agent_event_seq, 2);
        assert!(unread_s.manual_unread);
        assert_eq!(unread_s.updated_at, upd_before_read);

        // Rewind updates global_lsn, emits checkpoint preventing seq reuse, broadcasts summary
        let lsn_before_rw = store.global_lsn();
        let rw_del = store.rewind_session("s1", 1).unwrap();
        assert_eq!(rw_del, 2);
        assert!(store.global_lsn() > lsn_before_rw);
        let next_after_rw = store.append_event("s1", Event {
            event_type: "assistant_text".into(),
            text: Some("after rewind".into()),
            ..Default::default()
        }, 0).unwrap();
        assert_eq!(next_after_rw.seq, 4, "rewound seqs 2..=3 must never be reused");

        // Fork cap-free ascending + summary projection strips detail fields
        let forked = store.fork_session("s1", None, Some("Forked".into())).unwrap();
        assert_eq!(forked.parent_id.as_deref(), Some("s1"));
        let sum = public_session_summary(&forked);
        assert!(sum.provider_session_id.is_none());
        assert!(!serde_json::to_value(&sum).unwrap().as_object().unwrap().contains_key("emergency_alert"));

        // Backup rotation (10 snapshots) & abandoned fork ledger
        for _ in 0..12 {
            store.rotate_sessions_backup().unwrap();
        }
        let bcount = std::fs::read_dir(dir.path().join("sessions-backups")).unwrap().count();
        assert_eq!(bcount, MAX_SESSION_BACKUPS);
        store.record_abandoned_fork_thread("s1", Backend::Codex, "th_dead").unwrap();
        assert_eq!(store.list_abandoned_fork_threads().len(), 1);
        store.clear_abandoned_fork_thread("s1", "th_dead").unwrap();
        assert!(store.list_abandoned_fork_threads().is_empty());

        // Tombstone persistence across restart
        let pre_del_lsn = store.global_lsn();
        assert!(store.delete_session_checked(&s1.id).unwrap());
        assert!(!store.delete_session_checked(&s1.id).unwrap());
        drop(store);

        let reopened = ServerStore::open(db.to_str().unwrap(), "Wire Test".into(), "tok123".into()).unwrap();
        assert_eq!(reopened.server_identity(), id1);
        assert!(reopened.deleted_sessions_since_lsn(pre_del_lsn).contains(&"s1".to_string()));
    }

    #[test]
    fn health_uses_in_memory_queued_and_job_counts_without_rescanning_queues_dir() {
        let dir = tempfile::tempdir().unwrap();
        let queues_dir = dir.path().join("queues");
        std::fs::create_dir_all(&queues_dir).unwrap();
        std::fs::write(
            queues_dir.join("sess_boot.json"),
            serde_json::json!([
                { "id": "q1", "session_id": "sess_boot", "prompt": "one", "position": 1 },
                { "id": "q2", "session_id": "sess_boot", "prompt": "two", "position": 2 }
            ])
            .to_string(),
        )
        .unwrap();

        let db = dir.path().join("health_mem.sqlite3");
        let store = ServerStore::open(db.to_str().unwrap(), "Mem Health".into(), "tok".into()).unwrap();

        // Startup loads existing disk queues once into memory.
        let h0 = store.health_json().unwrap();
        assert_eq!(h0["queued"]["sess_boot"], 2);
        assert_eq!(h0["jobs"]["count"], 0);

        // Mutating queues/ directly on disk without notifying ServerStore must NOT be rescanned
        // by /api/health (proving health_json does zero disk I/O on state_dir/queues).
        std::fs::remove_file(queues_dir.join("sess_boot.json")).unwrap();
        std::fs::write(
            queues_dir.join("sess_untracked.json"),
            serde_json::json!([{ "id": "q9", "session_id": "sess_untracked", "prompt": "x", "position": 1 }])
                .to_string(),
        )
        .unwrap();
        store.invalidate_health_cache();
        let h1 = store.health_json().unwrap();
        assert_eq!(h1["queued"]["sess_boot"], 2);
        assert!(h1["queued"].get("sess_untracked").is_none());

        // Warm cache -> in-memory queue/job updates immediately invalidate cache and reflect new counts.
        let _ = store.health_json_bytes().unwrap();
        assert!(store.health_json_bytes_if_cached().is_some());
        store.set_session_queued_count("sess_boot", 0);
        assert!(store.health_json_bytes_if_cached().is_none());
        store.set_session_queued_count("sess_live", 3);
        let h2 = store.health_json().unwrap();
        assert!(h2["queued"].get("sess_boot").is_none());
        assert_eq!(h2["queued"]["sess_live"], 3);

        let job = Job {
            id: "job_health_1".into(),
            session_id: "sess_live".into(),
            title: "Health Job".into(),
            prompt: "ping".into(),
            ..Default::default()
        };
        store.upsert_job(&job).unwrap();
        assert_eq!(store.health_json().unwrap()["jobs"]["count"], 1);
        store.delete_job(&job.id).unwrap();
        assert_eq!(store.health_json().unwrap()["jobs"]["count"], 0);
    }

    #[test]
    fn patch_session_keeps_provider_session_id_and_backend_extra_key_synced() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sync_psid.sqlite3");
        let store = ServerStore::open(db.to_str().unwrap(), "Sync".into(), "tok".into()).unwrap();
        let s = store
            .create_session(None, "Worker".into(), Backend::Claude, None, None, None, None)
            .unwrap();

        let updated = store
            .patch_session(&s.id, &serde_json::json!({ "provider_session_id": "4c841ea8-d82d-4fc3-bff0-4f6f3168602d" }))
            .unwrap();
        assert_eq!(updated.provider_session_id.as_deref(), Some("4c841ea8-d82d-4fc3-bff0-4f6f3168602d"));
        assert_eq!(updated.extra.get("claude_session_id").and_then(|v| v.as_str()), Some("4c841ea8-d82d-4fc3-bff0-4f6f3168602d"));
        assert_eq!(updated.extra.get("session_id").and_then(|v| v.as_str()), Some("4c841ea8-d82d-4fc3-bff0-4f6f3168602d"));

        let replaced = store
            .patch_session(&s.id, &serde_json::json!({ "claude_session_id": "7f3e9c1a-4b2d-4e8a-9c1f-2a3b4c5d6e7f" }))
            .unwrap();
        assert_eq!(replaced.provider_session_id.as_deref(), Some("7f3e9c1a-4b2d-4e8a-9c1f-2a3b4c5d6e7f"));
        assert_eq!(replaced.extra.get("session_id").and_then(|v| v.as_str()), Some("7f3e9c1a-4b2d-4e8a-9c1f-2a3b4c5d6e7f"));

        let cleared = store
            .patch_session(&s.id, &serde_json::json!({ "provider_session_id": serde_json::Value::Null }))
            .unwrap();
        assert_eq!(cleared.provider_session_id, None);
        assert!(cleared.extra.get("claude_session_id").is_none());
        assert!(cleared.extra.get("session_id").is_none());
        assert_eq!(cleared.effective_provider_session_id(), None);
    }
}
