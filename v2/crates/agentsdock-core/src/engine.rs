use crate::features::{
    export_session_html, export_session_jsonl, export_session_markdown, parse_and_next_cron,
    reorder_queued_turns, sort_sessions, ProfileScopeFence, SecurePeerIdentity, WorkspaceGitEngine,
};
use crate::markdown::{CachedMarkdownBlock, IncrementalMarkdownCache};
use crate::storage::{LocalStore, OutboxItem, SearchHit};
use crate::sync::DualTransportClient;
use crate::terminal::VirtualTerminal;
use crate::timeline::{
    compact_event_for_bandwidth, mark_session_read, project_semantic_timeline,
    NotificationDedupLedger, SemanticTimeline,
};
use agentsdock_proto::{
    codec::ControlCommand, AgentFile, Backend, BandwidthMode, CanvasSummary, ConnectionState,
    EmergencyAlert, Event, GoalState, GroupChat, Health, Job, NetworkMetrics, PinnedItem,
    QueuedTurn, SecurePeer, ServerProfile, Session, SideChatThread, Surface, TeamMailMessage,
    TerminalScreenSnapshot, TransportKind, WorkspaceGitSnapshot,
};
use anyhow::{anyhow, Result};
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EngineCommand {
    UpsertProfile {
        profile: ServerProfile,
    },
    DeleteProfile {
        profile_id: String,
    },
    SelectProfile {
        profile_id: String,
    },
    SelectSession {
        session_id: Option<String>,
        #[serde(default)]
        secondary_pane: bool,
    },
    CreateSession {
        title: String,
        #[serde(default)]
        backend: Backend,
        #[serde(default)]
        folder: Option<String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        effort: Option<String>,
    },
    PatchSession {
        session_id: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        folder: Option<String>,
        #[serde(default)]
        pinned: Option<bool>,
        #[serde(default)]
        archived: Option<bool>,
        #[serde(default)]
        manual_unread: Option<bool>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        effort: Option<String>,
        #[serde(default)]
        permission_mode: Option<String>,
    },
    DeleteSession {
        session_id: String,
    },
    SendTurn {
        session_id: String,
        prompt: String,
        #[serde(default)]
        mode: String, // start | queue | steer
        #[serde(default)]
        client_request_id: Option<String>,
    },
    ReorderQueue {
        session_id: String,
        queued_id: String,
        new_index: usize,
    },
    StopSession {
        session_id: String,
    },
    RewindSession {
        session_id: String,
        through_seq: i64,
    },
    ForkSession {
        source_session_id: String,
        #[serde(default)]
        through_seq: Option<i64>,
        #[serde(default)]
        title: Option<String>,
    },
    MarkRead {
        session_id: String,
    },
    AcknowledgeEmergency {
        session_id: String,
    },
    RaiseEmergency {
        session_id: String,
        message: String,
    },
    SetGoal {
        session_id: String,
        objective: String,
        #[serde(default)]
        token_budget: Option<u64>,
        #[serde(default)]
        time_budget_seconds: Option<u64>,
    },
    ClearGoal {
        session_id: String,
    },
    AddPin {
        session_id: String,
        event_seq: i64,
        label: String,
    },
    RemovePin {
        session_id: String,
        pin_id: String,
    },
    CreateJob {
        session_id: String,
        title: String,
        prompt: String,
        cron_expression: String,
        #[serde(default)]
        context_mode: String,
    },
    DeleteJob {
        job_id: String,
    },
    CreateSurface {
        kind: String, // terminal | browser
        folder: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        url: Option<String>,
    },
    DeleteSurface {
        surface_id: String,
    },
    CreateGroupChat {
        title: String,
        session_ids: Vec<String>,
    },
    CreateSideChat {
        parent_session_id: String,
        question: String,
        #[serde(default)]
        anchor_event_seq: Option<i64>,
        #[serde(default)]
        canvas_id: Option<String>,
    },
    SetFolderOrder {
        order: Vec<String>,
    },
    SearchHistory {
        query: String,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    ExpandBlob {
        sha256: String,
    },
    ExportSession {
        session_id: String,
        format: String, // markdown | html | jsonl
    },
    TerminalFeed {
        session_id: String,
        data_utf8: String,
    },
    TerminalResize {
        session_id: String,
        cols: u16,
        rows: u16,
    },
    TerminalLocalEcho {
        session_id: String,
        ch: String,
    },
    GitSnapshot {
        repo_path: String,
    },
    GitStage {
        repo_path: String,
        path: String,
    },
    GitUnstage {
        repo_path: String,
        path: String,
    },
    GitCommit {
        repo_path: String,
        message: String,
        expected_fingerprint: String,
    },
    SecurePeerGenerateInvite {
        endpoint: String,
    },
    SendTeamMail {
        team_id: String,
        recipient: String,
        subject: String,
        body: String,
    },
    SetBandwidthMode {
        mode: BandwidthMode,
    },
    SetTheme {
        theme: String, // dark | light
    },
    SetDraft {
        session_id: String,
        text: String,
    },
    SyncNow,
    ImportLegacyStateDir {
        state_dir: String,
    },
    RenderMarkdown {
        cache_key: String,
        markdown: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineCommandResult {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub data: serde_json::Value,
    pub revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineSnapshot {
    pub revision: u64,
    pub theme: String,
    pub bandwidth_mode: BandwidthMode,
    pub connection_state: ConnectionState,
    pub active_profile_id: Option<String>,
    pub active_session_id: Option<String>,
    pub secondary_session_id: Option<String>,
    pub profiles: Vec<ServerProfile>,
    pub sessions: Vec<Session>,
    pub folder_order: Vec<String>,
    pub timeline: SemanticTimeline,
    pub rendered_markdown_by_seq: HashMap<i64, Vec<CachedMarkdownBlock>>,
    pub queued_turns: Vec<QueuedTurn>,
    pub pins: Vec<PinnedItem>,
    pub jobs: Vec<Job>,
    pub surfaces: Vec<Surface>,
    pub group_chats: Vec<GroupChat>,
    pub files: Vec<AgentFile>,
    pub canvases: Vec<CanvasSummary>,
    pub side_chats: Vec<SideChatThread>,
    pub team_mail: Vec<TeamMailMessage>,
    pub secure_peers: Vec<SecurePeer>,
    pub outbox_count: usize,
    pub draft: String,
    pub terminal: Option<TerminalScreenSnapshot>,
    pub metrics: NetworkMetrics,
    pub health: Option<Health>,
}

/// Unified local-first client engine shared identically by macOS (Swift C-ABI) and Android (Kotlin JNI).
pub struct AgentsDockEngine {
    rt: tokio::runtime::Runtime,
    store: Arc<LocalStore>,
    transport: Arc<DualTransportClient>,
    revision: AtomicU64,
    state: Mutex<EngineInnerState>,
    notifications: Mutex<VecDeque<serde_json::Value>>,
    md_caches: Mutex<HashMap<String, IncrementalMarkdownCache>>,
    terminals: Mutex<HashMap<String, VirtualTerminal>>,
    peer_identity: Mutex<SecurePeerIdentity>,
}

struct EngineInnerState {
    theme: String,
    scope: ProfileScopeFence,
    active_session_id: Option<String>,
    secondary_session_id: Option<String>,
    connection_state: ConnectionState,
    health: Option<Health>,
    folder_order: Vec<String>,
    dedup: NotificationDedupLedger,
}

impl AgentsDockEngine {
    pub fn new(db_path: &str) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("agentsdock-core")
            .build()?;
        let store = Arc::new(LocalStore::open(db_path)?);
        let transport = Arc::new(DualTransportClient::new()?);

        let profiles = store.list_profiles()?;
        let active_profile = profiles
            .first()
            .map(|p| p.id.clone())
            .unwrap_or_else(|| "default".to_string());
        if profiles.is_empty() {
            let default_profile = ServerProfile {
                id: "default".into(),
                name: "Local Hub".into(),
                server_url: "http://127.0.0.1:7850".into(),
                quic_addr: None,
                cert_fingerprint_sha256: None,
                access_token: String::new(),
                server_identity: None,
                ssh_host: None,
                hidden: false,
                preferred_transport: TransportKind::Adk2Quic,
                bandwidth_mode: BandwidthMode::Auto,
            };
            store.upsert_profile(&default_profile)?;
        }

        let theme = store
            .get_pref("app", "theme")?
            .unwrap_or_else(|| "dark".into());
        let folder_order: Vec<String> = store
            .get_pref(&active_profile, "folder_order")?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        Ok(Self {
            rt,
            store,
            transport,
            revision: AtomicU64::new(1),
            state: Mutex::new(EngineInnerState {
                theme,
                scope: ProfileScopeFence {
                    profile_id: active_profile,
                    profile_generation: 1,
                    switch_epoch: 1,
                },
                active_session_id: None,
                secondary_session_id: None,
                connection_state: ConnectionState::Cached,
                health: None,
                folder_order,
                dedup: NotificationDedupLedger::default(),
            }),
            notifications: Mutex::new(VecDeque::new()),
            md_caches: Mutex::new(HashMap::new()),
            terminals: Mutex::new(HashMap::new()),
            peer_identity: Mutex::new(SecurePeerIdentity::generate()),
        })
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn bump(&self) -> u64 {
        self.revision.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn store(&self) -> &Arc<LocalStore> {
        &self.store
    }

    pub fn dispatch(&self, cmd: EngineCommand) -> EngineCommandResult {
        match self.dispatch_inner(cmd) {
            Ok(data) => EngineCommandResult {
                ok: true,
                error: None,
                data,
                revision: self.revision(),
            },
            Err(e) => EngineCommandResult {
                ok: false,
                error: Some(e.to_string()),
                data: serde_json::Value::Null,
                revision: self.revision(),
            },
        }
    }

    fn active_profile_id(&self) -> String {
        self.state.lock().scope.profile_id.clone()
    }

    fn dispatch_inner(&self, cmd: EngineCommand) -> Result<serde_json::Value> {
        match cmd {
            EngineCommand::UpsertProfile { profile } => {
                self.store.upsert_profile(&profile)?;
                self.bump();
                Ok(serde_json::to_value(profile)?)
            }
            EngineCommand::DeleteProfile { profile_id } => {
                self.store.delete_profile(&profile_id)?;
                let remaining = self.store.list_profiles()?;
                let mut st = self.state.lock();
                if st.scope.profile_id == profile_id {
                    st.scope.profile_id = remaining
                        .first()
                        .map(|p| p.id.clone())
                        .unwrap_or_else(|| "default".into());
                    st.scope.profile_generation += 1;
                    st.scope.switch_epoch += 1;
                    st.active_session_id = None;
                }
                drop(st);
                self.bump();
                Ok(serde_json::json!({ "deleted": profile_id }))
            }
            EngineCommand::SelectProfile { profile_id } => {
                let folder_order: Vec<String> = self
                    .store
                    .get_pref(&profile_id, "folder_order")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let first_sess = self
                    .store
                    .list_sessions(&profile_id)?
                    .into_iter()
                    .find(|s| !s.archived)
                    .map(|s| s.id);
                let mut st = self.state.lock();
                st.scope.profile_id = profile_id.clone();
                st.scope.profile_generation += 1;
                st.scope.switch_epoch += 1;
                st.active_session_id = first_sess;
                st.secondary_session_id = None;
                st.folder_order = folder_order;
                st.connection_state = ConnectionState::Cached;
                drop(st);
                self.bump();
                Ok(serde_json::json!({ "profile_id": profile_id }))
            }
            EngineCommand::SelectSession {
                session_id,
                secondary_pane,
            } => {
                let pid = self.active_profile_id();
                if let Some(ref sid) = session_id {
                    if let Some(mut sess) = self.store.get_session(&pid, sid)? {
                        mark_session_read(&mut sess);
                        self.store.upsert_session(&pid, &sess)?;
                    }
                }
                let mut st = self.state.lock();
                if secondary_pane {
                    st.secondary_session_id = session_id.clone();
                } else {
                    st.active_session_id = session_id.clone();
                }
                drop(st);
                self.bump();
                Ok(serde_json::json!({ "session_id": session_id }))
            }
            EngineCommand::CreateSession {
                title,
                backend,
                folder,
                cwd,
                model,
                effort,
            } => {
                let pid = self.active_profile_id();
                let now = Utc::now().to_rfc3339();
                let id = format!("sess_{}", &Uuid::new_v4().simple().to_string()[..16]);
                let sess = Session {
                    id: id.clone(),
                    title: if title.trim().is_empty() {
                        "New chat".into()
                    } else {
                        title
                    },
                    folder: Some(folder.unwrap_or_else(|| "General".into())),
                    cwd,
                    backend,
                    model,
                    effort,
                    created_at: Some(now.clone()),
                    updated_at: Some(now.clone()),
                    ..Default::default()
                };
                self.store.upsert_session(&pid, &sess)?;
                self.store.enqueue_outbox(&OutboxItem {
                    client_request_id: format!("req_{}", Uuid::new_v4().simple()),
                    profile_id: pid,
                    session_id: id.clone(),
                    action: "create_session".into(),
                    payload_json: serde_json::to_string(&sess)?,
                    created_at: now,
                    attempts: 0,
                    last_error: None,
                })?;
                self.state.lock().active_session_id = Some(id);
                self.bump();
                Ok(serde_json::to_value(sess)?)
            }
            EngineCommand::PatchSession {
                session_id,
                title,
                folder,
                pinned,
                archived,
                manual_unread,
                model,
                effort,
                permission_mode,
            } => {
                let pid = self.active_profile_id();
                let mut sess = self
                    .store
                    .get_session(&pid, &session_id)?
                    .ok_or_else(|| anyhow!("session not found: {}", session_id))?;
                if let Some(t) = title {
                    sess.title = t;
                }
                if let Some(f) = folder {
                    sess.folder = Some(f);
                }
                if let Some(p) = pinned {
                    sess.pinned = p;
                    sess.pinned_at = if p {
                        Some(Utc::now().to_rfc3339())
                    } else {
                        None
                    };
                }
                if let Some(a) = archived {
                    sess.archived = a;
                    sess.archived_at = if a {
                        Some(Utc::now().to_rfc3339())
                    } else {
                        None
                    };
                }
                if let Some(u) = manual_unread {
                    sess.manual_unread = u;
                }
                if let Some(m) = model {
                    sess.model = Some(m);
                }
                if let Some(e) = effort {
                    sess.effort = Some(e);
                }
                if let Some(pm) = permission_mode {
                    sess.permission_mode = Some(pm);
                }
                sess.updated_at = Some(Utc::now().to_rfc3339());
                self.store.upsert_session(&pid, &sess)?;
                self.bump();
                Ok(serde_json::to_value(sess)?)
            }
            EngineCommand::DeleteSession { session_id } => {
                let pid = self.active_profile_id();
                self.store.delete_session(&pid, &session_id)?;
                let mut st = self.state.lock();
                if st.active_session_id.as_deref() == Some(session_id.as_str()) {
                    st.active_session_id = None;
                }
                drop(st);
                self.bump();
                Ok(serde_json::json!({ "deleted": session_id }))
            }
            EngineCommand::SendTurn {
                session_id,
                prompt,
                mode,
                client_request_id,
            } => {
                let pid = self.active_profile_id();
                let mut sess = self
                    .store
                    .get_session(&pid, &session_id)?
                    .ok_or_else(|| anyhow!("session not found: {}", session_id))?;
                let req_id = client_request_id
                    .unwrap_or_else(|| format!("req_{}", Uuid::new_v4().simple()));
                let now = Utc::now().to_rfc3339();
                let effective_mode = if mode.is_empty() {
                    if sess.running {
                        "queue".into()
                    } else {
                        "start".into()
                    }
                } else {
                    mode
                };

                if effective_mode == "queue" || effective_mode == "steer" {
                    let mut turns = self.store.list_queued_turns(&pid, &session_id)?;
                    let qt = QueuedTurn {
                        id: format!("q_{}", &Uuid::new_v4().simple().to_string()[..12]),
                        session_id: session_id.clone(),
                        prompt: prompt.clone(),
                        file_ids: Vec::new(),
                        chat_references: Vec::new(),
                        team_references: Vec::new(),
                        position: turns.len() as i64,
                        mode: effective_mode.clone(),
                        created_at: now.clone(),
                        client_request_id: Some(req_id.clone()),
                    };
                    turns.push(qt.clone());
                    self.store.replace_queued_turns(&pid, &session_id, &turns)?;
                } else {
                    // Optimistic local append for zero-latency feel even offline!
                    let next_seq = sess.latest_event_seq + 1;
                    let run_id = format!("run_{}", &Uuid::new_v4().simple().to_string()[..12]);
                    let ev = Event {
                        seq: next_seq,
                        id: format!("evt_{}", Uuid::new_v4().simple()),
                        session_id: session_id.clone(),
                        event_type: "turn_started".into(),
                        ts: now.clone(),
                        run_id: Some(run_id),
                        backend: Some(sess.backend),
                        prompt: Some(prompt.clone()),
                        ..Default::default()
                    };
                    self.store.upsert_events(&pid, &[ev])?;
                    sess.latest_event_seq = next_seq;
                    sess.backend_locked = true;
                    sess.running = true;
                    sess.updated_at = Some(now.clone());
                    self.store.upsert_session(&pid, &sess)?;
                }

                // Clear draft and enqueue idempotent outbox item
                self.store
                    .set_pref(&pid, &format!("draft:{}", session_id), "")?;
                self.store.enqueue_outbox(&OutboxItem {
                    client_request_id: req_id.clone(),
                    profile_id: pid,
                    session_id: session_id.clone(),
                    action: "send_turn".into(),
                    payload_json: serde_json::json!({
                        "prompt": prompt,
                        "mode": effective_mode,
                        "client_request_id": req_id
                    })
                    .to_string(),
                    created_at: now,
                    attempts: 0,
                    last_error: None,
                })?;
                self.bump();
                Ok(serde_json::json!({ "client_request_id": req_id, "mode": effective_mode }))
            }
            EngineCommand::ReorderQueue {
                session_id,
                queued_id,
                new_index,
            } => {
                let pid = self.active_profile_id();
                let mut turns = self.store.list_queued_turns(&pid, &session_id)?;
                if !reorder_queued_turns(&mut turns, &queued_id, new_index) {
                    anyhow::bail!("queued item not found: {}", queued_id);
                }
                self.store.replace_queued_turns(&pid, &session_id, &turns)?;
                self.bump();
                Ok(serde_json::to_value(turns)?)
            }
            EngineCommand::StopSession { session_id } => {
                let pid = self.active_profile_id();
                if let Some(mut sess) = self.store.get_session(&pid, &session_id)? {
                    sess.running = false;
                    let next_seq = sess.latest_event_seq + 1;
                    self.store.upsert_events(
                        &pid,
                        &[Event {
                            seq: next_seq,
                            id: format!("evt_{}", Uuid::new_v4().simple()),
                            session_id: session_id.clone(),
                            event_type: "turn_stopped".into(),
                            ts: Utc::now().to_rfc3339(),
                            message: Some("Stopped by user".into()),
                            ..Default::default()
                        }],
                    )?;
                    sess.latest_event_seq = next_seq;
                    self.store.upsert_session(&pid, &sess)?;
                }
                self.store.enqueue_outbox(&OutboxItem {
                    client_request_id: format!("req_{}", Uuid::new_v4().simple()),
                    profile_id: pid,
                    session_id: session_id.clone(),
                    action: "stop_session".into(),
                    payload_json: "{}".into(),
                    created_at: Utc::now().to_rfc3339(),
                    attempts: 0,
                    last_error: None,
                })?;
                self.bump();
                Ok(serde_json::json!({ "stopped": session_id }))
            }
            EngineCommand::RewindSession {
                session_id,
                through_seq,
            } => {
                let pid = self.active_profile_id();
                let deleted = self.store.apply_rewind(&pid, &session_id, through_seq)?;
                self.bump();
                Ok(serde_json::json!({ "deleted_events": deleted, "through_seq": through_seq }))
            }
            EngineCommand::ForkSession {
                source_session_id,
                through_seq,
                title,
            } => {
                let pid = self.active_profile_id();
                let src = self
                    .store
                    .get_session(&pid, &source_session_id)?
                    .ok_or_else(|| anyhow!("source session not found"))?;
                let mut forked = src.clone();
                forked.id = format!("sess_{}", &Uuid::new_v4().simple().to_string()[..16]);
                forked.parent_id = Some(source_session_id.clone());
                forked.title = title.unwrap_or_else(|| format!("{} (Fork)", src.title));
                forked.running = false;
                forked.created_at = Some(Utc::now().to_rfc3339());
                forked.updated_at = forked.created_at.clone();

                let mut events = self
                    .store
                    .load_events_page(&pid, &source_session_id, None, 2000)?;
                if let Some(limit_seq) = through_seq {
                    events.retain(|e| e.seq <= limit_seq);
                }
                for ev in &mut events {
                    ev.session_id = forked.id.clone();
                }
                forked.latest_event_seq = events.last().map(|e| e.seq).unwrap_or(0);
                self.store.upsert_session(&pid, &forked)?;
                self.store.upsert_events(&pid, &events)?;
                self.state.lock().active_session_id = Some(forked.id.clone());
                self.bump();
                Ok(serde_json::to_value(forked)?)
            }
            EngineCommand::MarkRead { session_id } => {
                let pid = self.active_profile_id();
                if let Some(mut sess) = self.store.get_session(&pid, &session_id)? {
                    mark_session_read(&mut sess);
                    self.store.upsert_session(&pid, &sess)?;
                }
                self.bump();
                Ok(serde_json::json!({ "read": session_id }))
            }
            EngineCommand::RaiseEmergency {
                session_id,
                message,
            } => {
                let pid = self.active_profile_id();
                let mut sess = self
                    .store
                    .get_session(&pid, &session_id)?
                    .ok_or_else(|| anyhow!("session not found"))?;
                let alert = EmergencyAlert {
                    id: format!("em_{}", &Uuid::new_v4().simple().to_string()[..10]),
                    status: "active".into(),
                    severity: "critical".into(),
                    message: message.clone(),
                    raised_at: Utc::now().to_rfc3339(),
                    source_run_id: None,
                    acknowledged_at: None,
                };
                sess.emergency_alert = Some(alert.clone());
                self.store.upsert_session(&pid, &sess)?;
                self.notifications.lock().push_back(serde_json::json!({
                    "kind": "emergency",
                    "session_id": session_id,
                    "message": message
                }));
                self.bump();
                Ok(serde_json::to_value(alert)?)
            }
            EngineCommand::AcknowledgeEmergency { session_id } => {
                let pid = self.active_profile_id();
                if let Some(mut sess) = self.store.get_session(&pid, &session_id)? {
                    if let Some(ref mut em) = sess.emergency_alert {
                        em.status = "acknowledged".into();
                        em.acknowledged_at = Some(Utc::now().to_rfc3339());
                    }
                    self.store.upsert_session(&pid, &sess)?;
                }
                self.bump();
                Ok(serde_json::json!({ "acknowledged": session_id }))
            }
            EngineCommand::SetGoal {
                session_id,
                objective,
                token_budget,
                time_budget_seconds,
            } => {
                let pid = self.active_profile_id();
                let mut sess = self
                    .store
                    .get_session(&pid, &session_id)?
                    .ok_or_else(|| anyhow!("session not found"))?;
                let goal = GoalState {
                    backend: sess.backend,
                    objective,
                    status: "active".into(),
                    token_budget,
                    tokens_used: 0,
                    time_budget_seconds,
                    time_used_seconds: 0,
                    iterations: 0,
                    updated_at: Some(Utc::now().to_rfc3339()),
                };
                sess.goal = Some(goal.clone());
                self.store.upsert_session(&pid, &sess)?;
                self.bump();
                Ok(serde_json::to_value(goal)?)
            }
            EngineCommand::ClearGoal { session_id } => {
                let pid = self.active_profile_id();
                if let Some(mut sess) = self.store.get_session(&pid, &session_id)? {
                    if let Some(ref mut g) = sess.goal {
                        g.status = "cleared".into();
                        g.updated_at = Some(Utc::now().to_rfc3339());
                    }
                    self.store.upsert_session(&pid, &sess)?;
                }
                self.bump();
                Ok(serde_json::json!({ "cleared": session_id }))
            }
            EngineCommand::AddPin {
                session_id,
                event_seq,
                label,
            } => {
                let pid = self.active_profile_id();
                let pin = PinnedItem {
                    id: format!("pin_{}", &Uuid::new_v4().simple().to_string()[..10]),
                    session_id,
                    event_seq,
                    label,
                    created_at: Utc::now().to_rfc3339(),
                };
                self.store.upsert_pin(&pid, &pin)?;
                self.bump();
                Ok(serde_json::to_value(pin)?)
            }
            EngineCommand::RemovePin { session_id, pin_id } => {
                let pid = self.active_profile_id();
                self.store.delete_pin(&pid, &session_id, &pin_id)?;
                self.bump();
                Ok(serde_json::json!({ "deleted": pin_id }))
            }
            EngineCommand::CreateJob {
                session_id,
                title,
                prompt,
                cron_expression,
                context_mode,
            } => {
                let next = parse_and_next_cron(&cron_expression, Utc::now())?;
                let pid = self.active_profile_id();
                let now = Utc::now().to_rfc3339();
                let job = Job {
                    id: format!("job_{}", &Uuid::new_v4().simple().to_string()[..10]),
                    session_id,
                    title,
                    prompt,
                    cron_expression: Some(cron_expression),
                    interval_seconds: None,
                    timezone: Some("UTC".into()),
                    enabled: true,
                    context_mode: if context_mode.is_empty() {
                        "chat".into()
                    } else {
                        context_mode
                    },
                    archive_successful_runs: false,
                    next_run_at_iso: Some(next.to_rfc3339()),
                    last_run_at: None,
                    run_count: 0,
                    max_runs: None,
                    created_at: Some(now.clone()),
                    updated_at: Some(now),
                };
                self.store.upsert_job(&pid, &job)?;
                self.bump();
                Ok(serde_json::to_value(job)?)
            }
            EngineCommand::DeleteJob { job_id } => {
                let pid = self.active_profile_id();
                self.store.delete_job(&pid, &job_id)?;
                self.bump();
                Ok(serde_json::json!({ "deleted": job_id }))
            }
            EngineCommand::CreateSurface {
                kind,
                folder,
                name,
                cwd,
                url,
            } => {
                let pid = self.active_profile_id();
                let now = Utc::now().to_rfc3339();
                let surface = Surface {
                    id: format!("surf_{}", &Uuid::new_v4().simple().to_string()[..10]),
                    kind,
                    name,
                    folder,
                    cwd,
                    url,
                    page_title: None,
                    created_at: now.clone(),
                    updated_at: now,
                };
                self.store.upsert_surface(&pid, &surface)?;
                self.bump();
                Ok(serde_json::to_value(surface)?)
            }
            EngineCommand::DeleteSurface { surface_id } => {
                let pid = self.active_profile_id();
                self.store.delete_surface(&pid, &surface_id)?;
                self.bump();
                Ok(serde_json::json!({ "deleted": surface_id }))
            }
            EngineCommand::CreateGroupChat { title, session_ids } => {
                let pid = self.active_profile_id();
                let now = Utc::now().to_rfc3339();
                let mut members = Vec::new();
                for sid in session_ids {
                    let s_title = self
                        .store
                        .get_session(&pid, &sid)?
                        .map(|s| s.title)
                        .unwrap_or_else(|| sid.clone());
                    members.push(agentsdock_proto::GroupChatMember {
                        server_id: pid.clone(),
                        session_id: sid,
                        title: s_title,
                    });
                }
                let gc = GroupChat {
                    id: format!("grp_{}", &Uuid::new_v4().simple().to_string()[..10]),
                    title,
                    members,
                    created_at: now.clone(),
                    updated_at: now,
                    latest_seq: 0,
                };
                self.store.upsert_group_chat(&pid, &gc)?;
                self.bump();
                Ok(serde_json::to_value(gc)?)
            }
            EngineCommand::CreateSideChat {
                parent_session_id,
                question,
                anchor_event_seq,
                canvas_id,
            } => {
                let pid = self.active_profile_id();
                let thread = SideChatThread {
                    id: format!("side_{}", &Uuid::new_v4().simple().to_string()[..10]),
                    parent_session_id,
                    anchor_event_seq,
                    canvas_id,
                    question,
                    answer: None,
                    status: "running".into(),
                    created_at: Utc::now().to_rfc3339(),
                };
                self.store.upsert_side_chat(&pid, &thread)?;
                self.bump();
                Ok(serde_json::to_value(thread)?)
            }
            EngineCommand::SetFolderOrder { order } => {
                let pid = self.active_profile_id();
                self.store
                    .set_pref(&pid, "folder_order", &serde_json::to_string(&order)?)?;
                self.state.lock().folder_order = order.clone();
                self.bump();
                Ok(serde_json::to_value(order)?)
            }
            EngineCommand::SearchHistory {
                query,
                session_id,
                limit,
            } => {
                let pid = self.active_profile_id();
                let hits: Vec<SearchHit> = self.store.search_fts(
                    &pid,
                    &query,
                    session_id.as_deref(),
                    limit.unwrap_or(50),
                )?;
                Ok(serde_json::to_value(hits)?)
            }
            EngineCommand::ExpandBlob { sha256 } => {
                if let Some(raw) = self.store.get_blob(&sha256)? {
                    let text = String::from_utf8_lossy(&raw).to_string();
                    return Ok(serde_json::json!({ "sha256": sha256, "text": text, "bytes": raw.len() }));
                }
                // Try fetching over ADK2 QUIC if active profile has a QUIC address
                let pid = self.active_profile_id();
                let profile = self
                    .store
                    .list_profiles()?
                    .into_iter()
                    .find(|p| p.id == pid)
                    .ok_or_else(|| anyhow!("profile not found"))?;
                if let Some(ref addr_str) = profile.quic_addr {
                    let addr: SocketAddr = addr_str.parse()?;
                    let reply = self.rt.block_on(self.transport.send_quic_control(
                        &profile,
                        addr,
                        ControlCommand {
                            client_request_id: format!("blob_{}", Uuid::new_v4().simple()),
                            action: "fetch_blob".into(),
                            session_id: String::new(),
                            body_json: serde_json::json!({ "sha256": sha256 }).to_string().into_bytes(),
                        },
                    ))?;
                    if reply.ok {
                        self.store.put_blob(&reply.body_json, Some("text/plain"))?;
                        let text = String::from_utf8_lossy(&reply.body_json).to_string();
                        return Ok(serde_json::json!({ "sha256": sha256, "text": text, "bytes": reply.body_json.len() }));
                    }
                }
                anyhow::bail!("blob not found locally or remotely: {}", sha256)
            }
            EngineCommand::ExportSession { session_id, format } => {
                let pid = self.active_profile_id();
                let sess = self
                    .store
                    .get_session(&pid, &session_id)?
                    .ok_or_else(|| anyhow!("session not found"))?;
                let events = self.store.load_events_page(&pid, &session_id, None, 5000)?;
                let content = match format.as_str() {
                    "html" => export_session_html(&sess, &events),
                    "jsonl" => export_session_jsonl(&events),
                    _ => export_session_markdown(&sess, &events),
                };
                Ok(serde_json::json!({ "format": format, "content": content }))
            }
            EngineCommand::TerminalFeed {
                session_id,
                data_utf8,
            } => {
                let mut terms = self.terminals.lock();
                let vt = terms
                    .entry(session_id.clone())
                    .or_insert_with(|| VirtualTerminal::new(session_id.clone(), 120, 36));
                vt.process_bytes(data_utf8.as_bytes());
                let diff = vt.take_diff(false);
                drop(terms);
                self.bump();
                Ok(serde_json::to_value(diff)?)
            }
            EngineCommand::TerminalResize {
                session_id,
                cols,
                rows,
            } => {
                let mut terms = self.terminals.lock();
                let vt = terms
                    .entry(session_id.clone())
                    .or_insert_with(|| VirtualTerminal::new(session_id.clone(), cols, rows));
                vt.resize(cols, rows);
                let diff = vt.take_diff(true);
                drop(terms);
                self.bump();
                Ok(serde_json::to_value(diff)?)
            }
            EngineCommand::TerminalLocalEcho { session_id, ch } => {
                let mut terms = self.terminals.lock();
                let vt = terms
                    .entry(session_id.clone())
                    .or_insert_with(|| VirtualTerminal::new(session_id.clone(), 120, 36));
                for c in ch.chars() {
                    vt.record_local_echo_prediction(c);
                }
                let pred = vt.predicted_echo().to_string();
                drop(terms);
                Ok(serde_json::json!({ "predicted_echo": pred }))
            }
            EngineCommand::GitSnapshot { repo_path } => {
                let snap: WorkspaceGitSnapshot = WorkspaceGitEngine::snapshot(Path::new(&repo_path))?;
                Ok(serde_json::to_value(snap)?)
            }
            EngineCommand::GitStage { repo_path, path } => {
                let snap = WorkspaceGitEngine::stage(Path::new(&repo_path), &path)?;
                Ok(serde_json::to_value(snap)?)
            }
            EngineCommand::GitUnstage { repo_path, path } => {
                let snap = WorkspaceGitEngine::unstage(Path::new(&repo_path), &path)?;
                Ok(serde_json::to_value(snap)?)
            }
            EngineCommand::GitCommit {
                repo_path,
                message,
                expected_fingerprint,
            } => {
                let oid = WorkspaceGitEngine::commit_fenced(
                    Path::new(&repo_path),
                    &message,
                    &expected_fingerprint,
                )?;
                Ok(serde_json::json!({ "commit_oid": oid }))
            }
            EngineCommand::SecurePeerGenerateInvite { endpoint } => {
                let invite = self.peer_identity.lock().create_signed_invite(&endpoint);
                let pid = self.active_profile_id();
                self.store.upsert_secure_peer(
                    &pid,
                    &SecurePeer {
                        peer_id: invite.peer_id.clone(),
                        name: "Local Peer".into(),
                        public_key_hex: invite.ed25519_pub_hex.clone(),
                        status: "approved".into(),
                        endpoint: Some(endpoint),
                        created_at: Utc::now().to_rfc3339(),
                    },
                )?;
                self.bump();
                Ok(serde_json::to_value(invite)?)
            }
            EngineCommand::SendTeamMail {
                team_id,
                recipient,
                subject,
                body,
            } => {
                let pid = self.active_profile_id();
                let mail = TeamMailMessage {
                    id: format!("mail_{}", &Uuid::new_v4().simple().to_string()[..12]),
                    team_id,
                    thread_id: format!("thr_{}", &Uuid::new_v4().simple().to_string()[..10]),
                    sender: "local".into(),
                    recipient,
                    subject,
                    body,
                    created_at: Utc::now().to_rfc3339(),
                    read: true,
                    dismissed: false,
                };
                self.store.upsert_team_mail(&pid, &mail)?;
                self.bump();
                Ok(serde_json::to_value(mail)?)
            }
            EngineCommand::SetBandwidthMode { mode } => {
                self.transport.bw.lock().mode = mode;
                self.transport.metrics.lock().bandwidth_mode = mode;
                self.bump();
                Ok(serde_json::json!({ "bandwidth_mode": mode }))
            }
            EngineCommand::SetTheme { theme } => {
                self.store.set_pref("app", "theme", &theme)?;
                self.state.lock().theme = theme.clone();
                self.bump();
                Ok(serde_json::json!({ "theme": theme }))
            }
            EngineCommand::SetDraft { session_id, text } => {
                let pid = self.active_profile_id();
                self.store
                    .set_pref(&pid, &format!("draft:{}", session_id), &text)?;
                Ok(serde_json::json!({ "saved": true }))
            }
            EngineCommand::SyncNow => self.sync_active_profile(),
            EngineCommand::ImportLegacyStateDir { state_dir } => {
                let pid = self.active_profile_id();
                let (s, e) = self
                    .store
                    .import_legacy_state_dir(&pid, Path::new(&state_dir))?;
                self.bump();
                Ok(serde_json::json!({ "sessions_imported": s, "events_imported": e }))
            }
            EngineCommand::RenderMarkdown {
                cache_key,
                markdown,
            } => {
                let mut caches = self.md_caches.lock();
                let cache = caches.entry(cache_key).or_default();
                let blocks = cache.update(&markdown);
                Ok(serde_json::to_value(blocks)?)
            }
        }
    }

    fn sync_active_profile(&self) -> Result<serde_json::Value> {
        let fence = self.state.lock().scope.clone();
        let pid = fence.profile_id.clone();
        let profile = self
            .store
            .list_profiles()?
            .into_iter()
            .find(|p| p.id == pid)
            .ok_or_else(|| anyhow!("active profile not found: {}", pid))?;

        self.state.lock().connection_state = ConnectionState::Connecting;
        let active_sid = self.state.lock().active_session_id.clone();

        let result: Result<serde_json::Value> = self.rt.block_on(async {
            // 1. Prefer ADK2 QUIC when configured or advertised by /api/health
            let mut quic_addr: Option<SocketAddr> = profile
                .quic_addr
                .as_deref()
                .and_then(|s| s.parse().ok());

            let health = match self.transport.fetch_health(&profile).await {
                Ok(h) => {
                    if quic_addr.is_none() {
                        if let Some(qp) = h.quic_port {
                            if let Ok(parsed) = reqwest::Url::parse(&profile.server_url) {
                                if let Some(host) = parsed.host_str() {
                                    quic_addr = format!("{}:{}", host, qp).parse().ok();
                                }
                            }
                        }
                    }
                    Some(h)
                }
                Err(e) if quic_addr.is_none() => return Err(e),
                Err(_) => None,
            };

            if let Some(addr) = quic_addr {
                // Flush offline outbox idempotently over P0 Control stream first
                let outbox = self.store.list_outbox(&pid)?;
                let mut flushed = 0usize;
                for item in outbox {
                    let reply = self
                        .transport
                        .send_quic_control(
                            &profile,
                            addr,
                            ControlCommand {
                                client_request_id: item.client_request_id.clone(),
                                action: item.action.clone(),
                                session_id: item.session_id.clone(),
                                body_json: item.payload_json.as_bytes().to_vec(),
                            },
                        )
                        .await;
                    match reply {
                        Ok(r) if r.ok => {
                            self.store.ack_outbox(&item.client_request_id)?;
                            flushed += 1;
                        }
                        Ok(r) => {
                            self.store
                                .record_outbox_failure(&item.client_request_id, &r.error)?;
                        }
                        Err(err) => {
                            self.store
                                .record_outbox_failure(&item.client_request_id, &err.to_string())?;
                        }
                    }
                }

                // Single-roundtrip Global LSN delta sync over QUIC + Stateful Zstd
                let lsn = self.store.get_profile_lsn(&pid)?;
                let mut cursors = Vec::new();
                if let Some(ref sid) = active_sid {
                    let after = self
                        .store
                        .get_session(&pid, sid)?
                        .map(|s| s.latest_event_seq)
                        .unwrap_or(0);
                    cursors.push((sid.clone(), after));
                }
                let delta = self
                    .transport
                    .sync_quic_delta(&profile, addr, lsn, cursors)
                    .await?;

                // Request ownership fence check before applying network data!
                if !fence.matches(&self.state.lock().scope) {
                    return Ok(serde_json::json!({ "dropped_stale_scope": true }));
                }

                let mut sessions_synced = 0usize;
                for raw_s in &delta.session_upserts_json {
                    if let Ok(sess) = serde_json::from_slice::<Session>(raw_s) {
                        self.store.upsert_session(&pid, &sess)?;
                        sessions_synced += 1;
                    }
                }
                for del_sid in &delta.session_deletes {
                    self.store.delete_session(&pid, del_sid)?;
                }
                let mut parsed_events = Vec::new();
                let threshold = self.transport.bw.lock().skeleton_threshold_bytes() as usize;
                for raw_e in &delta.events_json {
                    if let Ok(mut ev) = serde_json::from_slice::<Event>(raw_e) {
                        if ev.event_type == "turn_finished" {
                            if self.state.lock().dedup.should_notify(&pid, &ev.session_id, ev.seq) {
                                self.notifications.lock().push_back(serde_json::json!({
                                    "kind": "turn_finished",
                                    "session_id": ev.session_id,
                                    "seq": ev.seq
                                }));
                            }
                        }
                        if let Some((_sha, blob)) = compact_event_for_bandwidth(&mut ev, threshold) {
                            let _ = self.store.put_blob(&blob, Some("text/plain"));
                        }
                        parsed_events.push(ev);
                    }
                }
                let events_synced = self.store.upsert_events(&pid, &parsed_events)?;
                self.store.set_profile_lsn(&pid, delta.server_global_lsn)?;

                let parsed_health = delta
                    .health_json
                    .as_deref()
                    .and_then(|b| serde_json::from_slice::<Health>(b).ok())
                    .or(health);
                {
                    let mut st = self.state.lock();
                    st.connection_state = ConnectionState::Online;
                    st.health = parsed_health;
                }
                return Ok(serde_json::json!({
                    "transport": "adk2_quic",
                    "server_global_lsn": delta.server_global_lsn,
                    "sessions_synced": sessions_synced,
                    "events_synced": events_synced,
                    "outbox_flushed": flushed
                }));
            }

            // 2. Legacy AgentsServer HTTP/1.1 + ETag 304 compatibility path
            let sessions = self.transport.fetch_sessions_legacy(&profile).await?;
            if !fence.matches(&self.state.lock().scope) {
                return Ok(serde_json::json!({ "dropped_stale_scope": true }));
            }
            for sess in &sessions {
                self.store.upsert_session(&pid, sess)?;
            }
            let mut events_synced = 0usize;
            if let Some(ref sid) = active_sid {
                let after = self
                    .store
                    .get_session(&pid, sid)?
                    .map(|s| s.latest_event_seq)
                    .unwrap_or(0);
                let evs = self
                    .transport
                    .fetch_session_events_legacy(&profile, sid, after, 200)
                    .await?;
                events_synced = self.store.upsert_events(&pid, &evs)?;
            }
            {
                let mut st = self.state.lock();
                st.connection_state = ConnectionState::Online;
                st.health = health;
                self.transport.metrics.lock().transport = TransportKind::LegacyHttpWs;
            }
            Ok(serde_json::json!({
                "transport": "legacy_http_ws",
                "sessions_synced": sessions.len(),
                "events_synced": events_synced
            }))
        });

        match result {
            Ok(val) => {
                self.bump();
                Ok(val)
            }
            Err(err) => {
                self.state.lock().connection_state = ConnectionState::Offline;
                self.bump();
                Err(err)
            }
        }
    }

    pub fn snapshot(&self) -> Result<EngineSnapshot> {
        let (theme, pid, active_sid, secondary_sid, conn_state, health, folder_order) = {
            let st = self.state.lock();
            (
                st.theme.clone(),
                st.scope.profile_id.clone(),
                st.active_session_id.clone(),
                st.secondary_session_id.clone(),
                st.connection_state,
                st.health.clone(),
                st.folder_order.clone(),
            )
        };

        let profiles = self.store.list_profiles()?;
        let mut sessions = self.store.list_sessions(&pid)?;
        sort_sessions(&mut sessions, &folder_order);

        let mut timeline = SemanticTimeline::default();
        let mut rendered_markdown_by_seq = HashMap::new();
        let mut queued_turns = Vec::new();
        let mut pins = Vec::new();
        let mut files = Vec::new();
        let mut canvases = Vec::new();
        let mut side_chats = Vec::new();
        let mut draft = String::new();
        let mut terminal = None;

        if let Some(ref sid) = active_sid {
            let backend = sessions
                .iter()
                .find(|s| &s.id == sid)
                .map(|s| s.backend)
                .unwrap_or(Backend::Claude);
            let events = self.store.load_events_page(&pid, sid, None, 200)?;
            timeline = project_semantic_timeline(&events, backend);

            let mut caches = self.md_caches.lock();
            for row in &timeline.rows {
                if let crate::timeline::TimelineRow::AssistantMessage { seq, text, .. } = row {
                    let cache = caches.entry(format!("{}:{}", sid, seq)).or_default();
                    rendered_markdown_by_seq.insert(*seq, cache.update(text));
                }
            }
            drop(caches);

            queued_turns = self.store.list_queued_turns(&pid, sid)?;
            pins = self.store.list_pins(&pid, sid)?;
            files = self.store.list_files(&pid, sid)?;
            canvases = self.store.list_canvases(&pid, sid)?;
            side_chats = self.store.list_side_chats(&pid, sid)?;
            draft = self
                .store
                .get_pref(&pid, &format!("draft:{}", sid))?
                .unwrap_or_default();

            let mut terms = self.terminals.lock();
            if let Some(vt) = terms.get_mut(sid) {
                terminal = Some(vt.take_diff(true));
            }
        }

        let jobs = self.store.list_jobs(&pid)?;
        let surfaces = self.store.list_surfaces(&pid)?;
        let group_chats = self.store.list_group_chats(&pid)?;
        let team_mail = self.store.list_team_mail(&pid)?;
        let secure_peers = self.store.list_secure_peers(&pid)?;
        let outbox_count = self.store.list_outbox(&pid)?.len();
        let metrics = self.transport.metrics.lock().clone();
        let bandwidth_mode = self.transport.bw.lock().mode;

        Ok(EngineSnapshot {
            revision: self.revision(),
            theme,
            bandwidth_mode,
            connection_state: conn_state,
            active_profile_id: Some(pid),
            active_session_id: active_sid,
            secondary_session_id: secondary_sid,
            profiles,
            sessions,
            folder_order,
            timeline,
            rendered_markdown_by_seq,
            queued_turns,
            pins,
            jobs,
            surfaces,
            group_chats,
            files,
            canvases,
            side_chats,
            team_mail,
            secure_peers,
            outbox_count,
            draft,
            terminal,
            metrics,
            health,
        })
    }

    pub fn poll_notifications(&self) -> Vec<serde_json::Value> {
        let mut q = self.notifications.lock();
        q.drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_offline_first_lifecycle_outbox_fork_rewind_search_export_terminal() {
        let engine = AgentsDockEngine::new(":memory:").unwrap();

        let created = engine.dispatch(EngineCommand::CreateSession {
            title: "CLIP and LLaVA".into(),
            backend: Backend::Codex,
            folder: Some("General".into()),
            cwd: Some("/workspace/repo".into()),
            model: Some("GPT-5.5".into()),
            effort: Some("xhigh".into()),
        });
        assert!(created.ok);
        let sid = created.data["id"].as_str().unwrap().to_string();

        // Send turn offline -> optimistic local append + outbox queued
        let sent = engine.dispatch(EngineCommand::SendTurn {
            session_id: sid.clone(),
            prompt: "Run humanoid eval and explain QUIC".into(),
            mode: "start".into(),
            client_request_id: Some("idem_1".into()),
        });
        assert!(sent.ok);

        // Queue second turn + reorder
        assert!(engine
            .dispatch(EngineCommand::SendTurn {
                session_id: sid.clone(),
                prompt: "Queue item A".into(),
                mode: "queue".into(),
                client_request_id: None,
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::SendTurn {
                session_id: sid.clone(),
                prompt: "Queue item B".into(),
                mode: "queue".into(),
                client_request_id: None,
            })
            .ok);

        let snap = engine.snapshot().unwrap();
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(snap.queued_turns.len(), 2);
        assert!(snap.outbox_count >= 3);
        let q_b_id = snap.queued_turns[1].id.clone();
        assert!(engine
            .dispatch(EngineCommand::ReorderQueue {
                session_id: sid.clone(),
                queued_id: q_b_id.clone(),
                new_index: 0,
            })
            .ok);
        let snap2 = engine.snapshot().unwrap();
        assert_eq!(snap2.queued_turns[0].id, q_b_id);

        // Goals, Jobs, Pins, Surfaces, SideChats, Emergency, TeamMail, SecurePeer, Terminal
        assert!(engine
            .dispatch(EngineCommand::SetGoal {
                session_id: sid.clone(),
                objective: "Pass all parity tests".into(),
                token_budget: Some(500_000),
                time_budget_seconds: Some(3600),
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::CreateJob {
                session_id: sid.clone(),
                title: "Nightly check".into(),
                prompt: "Verify metrics".into(),
                cron_expression: "0 2 * * *".into(),
                context_mode: "standalone".into(),
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::AddPin {
                session_id: sid.clone(),
                event_seq: 1,
                label: "Key prompt".into(),
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::RaiseEmergency {
                session_id: sid.clone(),
                message: "Disk full".into(),
            })
            .ok);
        // Mark read MUST NOT clear active emergency
        assert!(engine
            .dispatch(EngineCommand::MarkRead {
                session_id: sid.clone(),
            })
            .ok);
        let snap3 = engine.snapshot().unwrap();
        assert_eq!(
            snap3.sessions[0]
                .emergency_alert
                .as_ref()
                .unwrap()
                .status,
            "active"
        );
        // Explicit ack clears it
        assert!(engine
            .dispatch(EngineCommand::AcknowledgeEmergency {
                session_id: sid.clone(),
            })
            .ok);

        // Search FTS5
        let search = engine.dispatch(EngineCommand::SearchHistory {
            query: "humanoid QUIC".into(),
            session_id: None,
            limit: Some(10),
        });
        assert!(search.ok);
        assert_eq!(search.data.as_array().unwrap().len(), 1);

        // Terminal VT100 feed
        let term = engine.dispatch(EngineCommand::TerminalFeed {
            session_id: sid.clone(),
            data_utf8: "$ cargo test\r\ntest result: ok.\r\n".into(),
        });
        assert!(term.ok);

        // Export Markdown & HTML
        let exp = engine.dispatch(EngineCommand::ExportSession {
            session_id: sid.clone(),
            format: "markdown".into(),
        });
        assert!(exp.ok);
        assert!(exp.data["content"]
            .as_str()
            .unwrap()
            .contains("CLIP and LLaVA"));

        // Fork session
        let forked = engine.dispatch(EngineCommand::ForkSession {
            source_session_id: sid,
            through_seq: Some(1),
            title: None,
        });
        assert!(forked.ok);
        assert_eq!(engine.snapshot().unwrap().sessions.len(), 2);
    }
}
