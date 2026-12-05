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
    QueuedTurn, RuntimeCatalogSnapshot, SecurePeer, ServerProfile, Session, SideChatThread,
    Surface, TeamMailMessage, TerminalScreenSnapshot, TransportKind, WorkspaceGitSnapshot,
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
        cwd: Option<String>,
        #[serde(default)]
        system_prompt: Option<String>,
        #[serde(default)]
        backend: Option<Backend>,
        #[serde(default)]
        pinned: Option<bool>,
        #[serde(default)]
        archived: Option<bool>,
        #[serde(default)]
        manual_unread: Option<bool>,
        #[serde(default)]
        handover_and_archive: Option<bool>,
        #[serde(default)]
        sort_order: Option<i64>,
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
    DeleteQueuedTurn {
        session_id: String,
        queued_id: String,
    },
    EditQueuedTurn {
        session_id: String,
        queued_id: String,
        prompt: String,
    },
    SteerQueuedTurn {
        session_id: String,
        queued_id: String,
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
    ToggleJob {
        job_id: String,
        enabled: bool,
    },
    CreateFolder {
        name: String,
    },
    RenameFolder {
        old_name: String,
        new_name: String,
    },
    HandoverSession {
        source_session_id: String,
        target_session_id: String,
        #[serde(default)]
        archive_source: bool,
    },
    UpsertFile {
        file: AgentFile,
    },
    DeleteFile {
        session_id: String,
        file_id: String,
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
    GitDiff {
        repo_path: String,
        path: String,
        #[serde(default)]
        staged: bool,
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
    ListWorkspaceFiles {
        root_path: String,
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    ReadWorkspaceFile {
        root_path: String,
        rel_path: String,
    },
    WriteWorkspaceFile {
        root_path: String,
        rel_path: String,
        content: String,
    },
    ListResumableSessions,
    SeedVisualShowcase,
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
    SetPref {
        key: String,
        value: String,
    },
    GetPref {
        key: String,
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
    pub secondary_timeline: SemanticTimeline,
    pub secondary_rendered_markdown_by_seq: HashMap<i64, Vec<CachedMarkdownBlock>>,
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
    pub runtime_catalog: RuntimeCatalogSnapshot,
    #[serde(default)]
    pub last_error: Option<String>,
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
    last_error: Option<String>,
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
                last_error: None,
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
                cwd,
                system_prompt,
                backend,
                pinned,
                archived,
                manual_unread,
                handover_and_archive,
                sort_order,
                model,
                effort,
                permission_mode,
            } => {
                let pid = self.active_profile_id();
                let mut sess = self
                    .store
                    .get_session(&pid, &session_id)?
                    .ok_or_else(|| anyhow!("session not found: {}", session_id))?;
                let mut patch_map = serde_json::Map::new();
                if let Some(t) = title {
                    sess.title = t.clone();
                    patch_map.insert("title".into(), serde_json::json!(t));
                }
                if let Some(f) = folder {
                    sess.folder = Some(f.clone());
                    patch_map.insert("folder".into(), serde_json::json!(f));
                }
                if let Some(c) = cwd {
                    sess.cwd = if c.trim().is_empty() { None } else { Some(c.clone()) };
                    patch_map.insert("cwd".into(), serde_json::json!(c));
                }
                if let Some(sp) = system_prompt {
                    sess.system_prompt = if sp.is_empty() { None } else { Some(sp.clone()) };
                    patch_map.insert("system_prompt".into(), serde_json::json!(sp));
                }
                if let Some(b) = backend {
                    if !sess.backend_locked {
                        sess.backend = b;
                        patch_map.insert("backend".into(), serde_json::json!(b));
                    }
                }
                if let Some(p) = pinned {
                    sess.pinned = p;
                    sess.pinned_at = if p {
                        Some(Utc::now().to_rfc3339())
                    } else {
                        None
                    };
                    patch_map.insert("pinned".into(), serde_json::json!(p));
                }
                if let Some(a) = archived {
                    sess.archived = a;
                    sess.archived_at = if a {
                        Some(Utc::now().to_rfc3339())
                    } else {
                        None
                    };
                    patch_map.insert("archived".into(), serde_json::json!(a));
                }
                if let Some(u) = manual_unread {
                    sess.manual_unread = u;
                    patch_map.insert("manual_unread".into(), serde_json::json!(u));
                }
                if let Some(h) = handover_and_archive {
                    sess.handover_and_archive = h;
                    patch_map.insert("handover_and_archive".into(), serde_json::json!(h));
                }
                if let Some(so) = sort_order {
                    sess.sort_order = so;
                    patch_map.insert("sort_order".into(), serde_json::json!(so));
                }
                if let Some(m) = model {
                    sess.model = Some(m.clone());
                    patch_map.insert("model".into(), serde_json::json!(m));
                }
                if let Some(e) = effort {
                    sess.effort = Some(e.clone());
                    patch_map.insert("effort".into(), serde_json::json!(e));
                }
                if let Some(pm) = permission_mode {
                    sess.permission_mode = Some(pm.clone());
                    patch_map.insert("permission_mode".into(), serde_json::json!(pm));
                }
                let now = Utc::now().to_rfc3339();
                sess.updated_at = Some(now.clone());
                self.store.upsert_session(&pid, &sess)?;
                if !patch_map.is_empty() {
                    self.store.enqueue_outbox(&OutboxItem {
                        client_request_id: format!("req_{}", Uuid::new_v4().simple()),
                        profile_id: pid,
                        session_id: session_id.clone(),
                        action: "patch_session".into(),
                        payload_json: serde_json::Value::Object(patch_map).to_string(),
                        created_at: now,
                        attempts: 0,
                        last_error: None,
                    })?;
                }
                self.bump();
                Ok(serde_json::to_value(sess)?)
            }
            EngineCommand::DeleteSession { session_id } => {
                let pid = self.active_profile_id();
                self.store.delete_session(&pid, &session_id)?;
                self.store.enqueue_outbox(&OutboxItem {
                    client_request_id: format!("req_{}", Uuid::new_v4().simple()),
                    profile_id: pid,
                    session_id: session_id.clone(),
                    action: "delete_session".into(),
                    payload_json: "{}".into(),
                    created_at: Utc::now().to_rfc3339(),
                    attempts: 0,
                    last_error: None,
                })?;
                let mut st = self.state.lock();
                if st.active_session_id.as_deref() == Some(session_id.as_str()) {
                    st.active_session_id = None;
                }
                if st.secondary_session_id.as_deref() == Some(session_id.as_str()) {
                    st.secondary_session_id = None;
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
                        ..Default::default()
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
            EngineCommand::DeleteQueuedTurn {
                session_id,
                queued_id,
            } => {
                let pid = self.active_profile_id();
                let mut turns = self.store.list_queued_turns(&pid, &session_id)?;
                turns.retain(|t| t.id != queued_id);
                for (i, t) in turns.iter_mut().enumerate() {
                    t.position = i as i64;
                }
                self.store.replace_queued_turns(&pid, &session_id, &turns)?;
                self.bump();
                Ok(serde_json::to_value(turns)?)
            }
            EngineCommand::EditQueuedTurn {
                session_id,
                queued_id,
                prompt,
            } => {
                let pid = self.active_profile_id();
                let mut turns = self.store.list_queued_turns(&pid, &session_id)?;
                if let Some(t) = turns.iter_mut().find(|t| t.id == queued_id) {
                    t.prompt = prompt;
                } else {
                    anyhow::bail!("queued item not found: {}", queued_id);
                }
                self.store.replace_queued_turns(&pid, &session_id, &turns)?;
                self.bump();
                Ok(serde_json::to_value(turns)?)
            }
            EngineCommand::SteerQueuedTurn {
                session_id,
                queued_id,
            } => {
                let pid = self.active_profile_id();
                let mut turns = self.store.list_queued_turns(&pid, &session_id)?;
                let Some(pos) = turns.iter().position(|t| t.id == queued_id) else {
                    anyhow::bail!("queued item not found: {}", queued_id);
                };
                let chosen = turns.remove(pos);
                for (i, t) in turns.iter_mut().enumerate() {
                    t.position = i as i64;
                }
                self.store.replace_queued_turns(&pid, &session_id, &turns)?;
                // Promote immediately as an active turn
                self.dispatch_inner(EngineCommand::SendTurn {
                    session_id,
                    prompt: chosen.prompt,
                    mode: "start".into(),
                    client_request_id: chosen.client_request_id,
                })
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
                    ..Default::default()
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
                    ..Default::default()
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
            EngineCommand::ToggleJob { job_id, enabled } => {
                let pid = self.active_profile_id();
                let jobs = self.store.list_jobs(&pid)?;
                let mut job = jobs
                    .into_iter()
                    .find(|j| j.id == job_id)
                    .ok_or_else(|| anyhow!("job not found: {}", job_id))?;
                job.enabled = enabled;
                job.updated_at = Some(Utc::now().to_rfc3339());
                self.store.upsert_job(&pid, &job)?;
                self.bump();
                Ok(serde_json::to_value(job)?)
            }
            EngineCommand::CreateFolder { name } => {
                let clean = name.trim().to_string();
                if clean.is_empty() {
                    anyhow::bail!("folder name cannot be empty");
                }
                let pid = self.active_profile_id();
                let mut order = self.state.lock().folder_order.clone();
                if !order.iter().any(|f| f == &clean) {
                    order.push(clean.clone());
                    self.store
                        .set_pref(&pid, "folder_order", &serde_json::to_string(&order)?)?;
                    self.state.lock().folder_order = order.clone();
                    self.bump();
                }
                Ok(serde_json::json!({ "folder": clean, "folder_order": order }))
            }
            EngineCommand::RenameFolder { old_name, new_name } => {
                let clean_new = new_name.trim().to_string();
                if clean_new.is_empty() {
                    anyhow::bail!("new folder name cannot be empty");
                }
                let pid = self.active_profile_id();
                let sessions = self.store.list_sessions(&pid)?;
                let mut renamed_count = 0usize;
                for mut s in sessions {
                    if let Some(ref f) = s.folder {
                        if f == &old_name {
                            s.folder = Some(clean_new.clone());
                            self.store.upsert_session(&pid, &s)?;
                            renamed_count += 1;
                        } else if let Some(rest) = f.strip_prefix(&format!("{}/", old_name)) {
                            s.folder = Some(format!("{}/{}", clean_new, rest));
                            self.store.upsert_session(&pid, &s)?;
                            renamed_count += 1;
                        }
                    }
                }
                let mut order = self.state.lock().folder_order.clone();
                for entry in &mut order {
                    if entry == &old_name {
                        *entry = clean_new.clone();
                    } else if let Some(rest) = entry.strip_prefix(&format!("{}/", old_name)) {
                        *entry = format!("{}/{}", clean_new, rest);
                    }
                }
                self.store
                    .set_pref(&pid, "folder_order", &serde_json::to_string(&order)?)?;
                self.state.lock().folder_order = order;
                self.bump();
                Ok(serde_json::json!({ "renamed_sessions": renamed_count }))
            }
            EngineCommand::HandoverSession {
                source_session_id,
                target_session_id,
                archive_source,
            } => {
                let pid = self.active_profile_id();
                let mut src = self
                    .store
                    .get_session(&pid, &source_session_id)?
                    .ok_or_else(|| anyhow!("source session not found"))?;
                let mut tgt = self
                    .store
                    .get_session(&pid, &target_session_id)?
                    .ok_or_else(|| anyhow!("target session not found"))?;
                let now = Utc::now().to_rfc3339();
                let handoff_id = format!("ho_{}", &Uuid::new_v4().simple().to_string()[..10]);
                src.latest_event_seq += 1;
                let out_ev = Event {
                    seq: src.latest_event_seq,
                    id: format!("evt_{}", Uuid::new_v4().simple()),
                    session_id: src.id.clone(),
                    event_type: "cross_chat_outgoing".into(),
                    ts: now.clone(),
                    target_session_id: Some(tgt.id.clone()),
                    target_title: Some(tgt.title.clone()),
                    handoff_id: Some(handoff_id.clone()),
                    handoff_status: Some("delivered".into()),
                    text: Some(format!("Handed over context to @{}", tgt.title)),
                    ..Default::default()
                };
                if archive_source {
                    src.handover_and_archive = true;
                }
                src.updated_at = Some(now.clone());
                self.store.upsert_events(&pid, &[out_ev])?;
                self.store.upsert_session(&pid, &src)?;

                tgt.latest_event_seq += 1;
                let in_ev = Event {
                    seq: tgt.latest_event_seq,
                    id: format!("evt_{}", Uuid::new_v4().simple()),
                    session_id: tgt.id.clone(),
                    event_type: "cross_chat_incoming".into(),
                    ts: now.clone(),
                    source_session_id: Some(src.id.clone()),
                    source_title: Some(src.title.clone()),
                    handoff_id: Some(handoff_id.clone()),
                    handoff_status: Some("received".into()),
                    text: Some(format!("Received handover from @{}", src.title)),
                    ..Default::default()
                };
                tgt.latest_agent_event_seq = tgt.latest_event_seq;
                tgt.updated_at = Some(now);
                self.store.upsert_events(&pid, &[in_ev])?;
                self.store.upsert_session(&pid, &tgt)?;
                self.bump();
                Ok(serde_json::json!({ "handoff_id": handoff_id }))
            }
            EngineCommand::UpsertFile { file } => {
                let pid = self.active_profile_id();
                self.store.upsert_file(&pid, &file)?;
                self.bump();
                Ok(serde_json::to_value(file)?)
            }
            EngineCommand::DeleteFile {
                session_id,
                file_id,
            } => {
                let pid = self.active_profile_id();
                self.store.delete_file(&pid, &session_id, &file_id)?;
                self.bump();
                Ok(serde_json::json!({ "deleted": file_id }))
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
                            auth_token: profile.access_token.clone(),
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
            EngineCommand::GitDiff {
                repo_path,
                path,
                staged,
            } => {
                let diff = WorkspaceGitEngine::diff(Path::new(&repo_path), &path, staged)?;
                Ok(serde_json::json!({ "path": path, "staged": staged, "diff": diff }))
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
            EngineCommand::ListWorkspaceFiles {
                root_path,
                query,
                limit,
            } => {
                let files = list_workspace_files_bounded(
                    Path::new(&root_path),
                    query.as_deref().unwrap_or(""),
                    limit.unwrap_or(200),
                )?;
                Ok(serde_json::to_value(files)?)
            }
            EngineCommand::ReadWorkspaceFile {
                root_path,
                rel_path,
            } => {
                let target = Path::new(&root_path).join(&rel_path);
                let canon_root = std::fs::canonicalize(&root_path)?;
                let canon_target = std::fs::canonicalize(&target)?;
                if !canon_target.starts_with(&canon_root) {
                    anyhow::bail!("path escapes workspace root");
                }
                let raw = std::fs::read(&canon_target)?;
                let truncated = raw.len() > 512 * 1024;
                let slice = if truncated { &raw[..512 * 1024] } else { &raw[..] };
                let content = String::from_utf8_lossy(slice).to_string();
                Ok(serde_json::json!({
                    "rel_path": rel_path,
                    "bytes": raw.len(),
                    "truncated": truncated,
                    "content": content
                }))
            }
            EngineCommand::WriteWorkspaceFile {
                root_path,
                rel_path,
                content,
            } => {
                let target = Path::new(&root_path).join(&rel_path);
                let canon_root = std::fs::canonicalize(&root_path)?;
                let parent = target
                    .parent()
                    .ok_or_else(|| anyhow!("invalid target path"))?;
                let canon_parent = std::fs::canonicalize(parent)?;
                if !canon_parent.starts_with(&canon_root) {
                    anyhow::bail!("path escapes workspace root");
                }
                std::fs::write(&target, content.as_bytes())?;
                Ok(serde_json::json!({ "saved": true, "bytes": content.len() }))
            }
            EngineCommand::ListResumableSessions => {
                let found = discover_local_resumable_sessions();
                Ok(serde_json::to_value(found)?)
            }
            EngineCommand::SeedVisualShowcase => {
                self.seed_visual_showcase()?;
                self.bump();
                Ok(serde_json::json!({ "seeded": true }))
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
            EngineCommand::SetPref { key, value } => {
                let pid = self.active_profile_id();
                self.store.set_pref(&pid, &key, &value)?;
                Ok(serde_json::json!({ "saved": true, "key": key }))
            }
            EngineCommand::GetPref { key } => {
                let pid = self.active_profile_id();
                let value = self.store.get_pref(&pid, &key)?;
                Ok(serde_json::json!({ "key": key, "value": value }))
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
        let secondary_sid = self.state.lock().secondary_session_id.clone();

        let result: Result<serde_json::Value> = self.rt.block_on(async {
            // 1. Resolve configured QUIC address (supporting IP:port AND hostname:port like localhost:7852)
            let mut quic_addr: Option<SocketAddr> = None;
            if let Some(ref raw_q) = profile.quic_addr {
                if let Ok(sa) = raw_q.parse::<SocketAddr>() {
                    quic_addr = Some(sa);
                } else if let Ok(mut addrs) = tokio::net::lookup_host(raw_q).await {
                    quic_addr = addrs.next();
                }
            }

            let health = match self.transport.fetch_health(&profile).await {
                Ok(h) => {
                    if quic_addr.is_none() {
                        if let Some(qp) = h.quic_port {
                            if let Ok(parsed) = reqwest::Url::parse(&profile.server_url) {
                                if let Some(host) = parsed.host_str() {
                                    let host_port = format!("{}:{}", host, qp);
                                    if let Ok(sa) = host_port.parse::<SocketAddr>() {
                                        quic_addr = Some(sa);
                                    } else if let Ok(mut addrs) = tokio::net::lookup_host(&host_port).await {
                                        quic_addr = addrs.next();
                                    }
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
                                auth_token: profile.access_token.clone(),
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
                // Always use `max_local_event_seq` (NOT `session.latest_event_seq`) so pre-existing
                // server chats reliably download their timeline history!
                let lsn = self.store.get_profile_lsn(&pid)?;
                let mut cursors = Vec::new();
                if let Some(ref sid) = active_sid {
                    let after = self.store.max_local_event_seq(&pid, sid).unwrap_or(0);
                    cursors.push((sid.clone(), after));
                }
                if let Some(ref sid2) = secondary_sid {
                    if Some(sid2) != active_sid.as_ref() {
                        let after = self.store.max_local_event_seq(&pid, sid2).unwrap_or(0);
                        cursors.push((sid2.clone(), after));
                    }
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
                let mut events_synced = self.store.upsert_events(&pid, &parsed_events)?;
                self.store.set_profile_lsn(&pid, delta.server_global_lsn)?;

                // Auto-select first non-archived session on initial sync and fetch its history!
                let mut chosen_sid = active_sid.clone();
                if chosen_sid.is_none() {
                    let all_sessions = self.store.list_sessions(&pid)?;
                    if let Some(first) = all_sessions.into_iter().find(|s| !s.archived) {
                        chosen_sid = Some(first.id.clone());
                        self.state.lock().active_session_id = chosen_sid.clone();
                        if first.latest_event_seq > 0
                            && self.store.max_local_event_seq(&pid, &first.id).unwrap_or(0) == 0
                        {
                            if let Ok(ev_delta) = self
                                .transport
                                .sync_quic_delta(&profile, addr, delta.server_global_lsn, vec![(first.id.clone(), 0)])
                                .await
                            {
                                let mut extra = Vec::new();
                                for raw_e in &ev_delta.events_json {
                                    if let Ok(mut ev) = serde_json::from_slice::<Event>(raw_e) {
                                        if let Some((_sha, blob)) = compact_event_for_bandwidth(&mut ev, threshold) {
                                            let _ = self.store.put_blob(&blob, Some("text/plain"));
                                        }
                                        extra.push(ev);
                                    }
                                }
                                events_synced += self.store.upsert_events(&pid, &extra)?;
                            }
                        }
                    }
                }

                let parsed_health = delta
                    .health_json
                    .as_deref()
                    .and_then(|b| serde_json::from_slice::<Health>(b).ok())
                    .or(health);
                {
                    let mut st = self.state.lock();
                    st.connection_state = ConnectionState::Online;
                    st.health = parsed_health;
                    st.last_error = None;
                }
                return Ok(serde_json::json!({
                    "transport": "adk2_quic",
                    "server_global_lsn": delta.server_global_lsn,
                    "sessions_synced": sessions_synced,
                    "events_synced": events_synced,
                    "outbox_flushed": flushed
                }));
            }

            // 2. Legacy AgentsServer HTTP/1.1 + ETag 304 compatibility path (flushing outbox too!)
            let outbox = self.store.list_outbox(&pid)?;
            let mut flushed = 0usize;
            for item in outbox {
                let body: serde_json::Value =
                    serde_json::from_str(&item.payload_json).unwrap_or(serde_json::json!({}));
                let res = match item.action.as_str() {
                    "create_session" => self.transport.post_json(&profile, "/api/sessions", &body).await,
                    "send_turn" => {
                        self.transport
                            .post_json(&profile, &format!("/api/sessions/{}/turns", item.session_id), &body)
                            .await
                    }
                    "patch_session" => {
                        self.transport
                            .request_json_method(
                                &profile,
                                reqwest::Method::PATCH,
                                &format!("/api/sessions/{}", item.session_id),
                                Some(&body),
                            )
                            .await
                    }
                    "delete_session" => {
                        self.transport
                            .request_json_method(
                                &profile,
                                reqwest::Method::DELETE,
                                &format!("/api/sessions/{}", item.session_id),
                                None,
                            )
                            .await
                    }
                    "stop_session" => {
                        self.transport
                            .post_json(&profile, &format!("/api/sessions/{}/stop", item.session_id), &body)
                            .await
                    }
                    _ => Ok(serde_json::json!({ "ok": true })),
                };
                match res {
                    Ok(_) => {
                        self.store.ack_outbox(&item.client_request_id)?;
                        flushed += 1;
                    }
                    Err(err) => {
                        self.store
                            .record_outbox_failure(&item.client_request_id, &err.to_string())?;
                    }
                }
            }

            let sessions = self.transport.fetch_sessions_legacy(&profile).await?;
            if !fence.matches(&self.state.lock().scope) {
                return Ok(serde_json::json!({ "dropped_stale_scope": true }));
            }
            for sess in &sessions {
                self.store.upsert_session(&pid, sess)?;
            }
            let target_sid = if let Some(sid) = active_sid {
                Some(sid)
            } else {
                let first = sessions.iter().find(|s| !s.archived).map(|s| s.id.clone());
                self.state.lock().active_session_id = first.clone();
                first
            };
            let mut events_synced = 0usize;
            if let Some(ref sid) = target_sid {
                let after = self.store.max_local_event_seq(&pid, sid).unwrap_or(0);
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
                st.last_error = None;
                self.transport.metrics.lock().transport = TransportKind::LegacyHttpWs;
            }
            Ok(serde_json::json!({
                "transport": "legacy_http_ws",
                "sessions_synced": sessions.len(),
                "events_synced": events_synced,
                "outbox_flushed": flushed
            }))
        });

        match result {
            Ok(val) => {
                self.bump();
                Ok(val)
            }
            Err(err) => {
                {
                    let mut st = self.state.lock();
                    st.connection_state = ConnectionState::Offline;
                    st.last_error = Some(err.to_string());
                }
                self.bump();
                Err(err)
            }
        }
    }

    pub fn snapshot(&self) -> Result<EngineSnapshot> {
        let (theme, pid, active_sid, secondary_sid, conn_state, health, folder_order, last_error) = {
            let st = self.state.lock();
            (
                st.theme.clone(),
                st.scope.profile_id.clone(),
                st.active_session_id.clone(),
                st.secondary_session_id.clone(),
                st.connection_state,
                st.health.clone(),
                st.folder_order.clone(),
                st.last_error.clone(),
            )
        };

        let profiles = self.store.list_profiles()?;
        let mut sessions = self.store.list_sessions(&pid)?;
        sort_sessions(&mut sessions, &folder_order);

        let mut timeline = SemanticTimeline::default();
        let mut rendered_markdown_by_seq = HashMap::new();
        let mut secondary_timeline = SemanticTimeline::default();
        let mut secondary_rendered_markdown_by_seq = HashMap::new();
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

        if let Some(ref sid2) = secondary_sid {
            let backend2 = sessions
                .iter()
                .find(|s| &s.id == sid2)
                .map(|s| s.backend)
                .unwrap_or(Backend::Claude);
            let events2 = self.store.load_events_page(&pid, sid2, None, 200)?;
            secondary_timeline = project_semantic_timeline(&events2, backend2);
            let mut caches = self.md_caches.lock();
            for row in &secondary_timeline.rows {
                if let crate::timeline::TimelineRow::AssistantMessage { seq, text, .. } = row {
                    let cache = caches.entry(format!("{}:{}", sid2, seq)).or_default();
                    secondary_rendered_markdown_by_seq.insert(*seq, cache.update(text));
                }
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
            secondary_timeline,
            secondary_rendered_markdown_by_seq,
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
            runtime_catalog: RuntimeCatalogSnapshot::default(),
            last_error,
        })
    }

    /// Populates an isolated visual-showcase dataset ONLY when explicitly invoked by the
    /// screenshot QA harness (`--showcase` / `--screenshot-dir`), never during normal user launch.
    fn seed_visual_showcase(&self) -> Result<()> {
        let pid = self.active_profile_id();
        let now = Utc::now().to_rfc3339();
        let folder_order = vec![
            "General".to_string(),
            "Me".to_string(),
            "AgentsDock".to_string(),
            "AgentsDock/Rust v2".to_string(),
        ];
        self.store
            .set_pref(&pid, "folder_order", &serde_json::to_string(&folder_order)?)?;
        self.state.lock().folder_order = folder_order;

        let demo_sessions = vec![
            Session {
                id: "019f7cf2-e41a".into(),
                title: "CLIP and LLaVA".into(),
                folder: Some("General".into()),
                cwd: Some("/Users/jingwang/WORKSPACE/PodcastEditor".into()),
                backend: Backend::Codex,
                model: Some("GPT-5.5".into()),
                effort: Some("xhigh".into()),
                permission_mode: Some("full_access".into()),
                system_prompt: Some("Verify humanoid eval rollouts and keep diffs surgical.".into()),
                backend_locked: true,
                running: true,
                latest_event_seq: 9,
                latest_event_at: Some(now.clone()),
                latest_agent_event_seq: 9,
                last_read_agent_event_seq: 9,
                context_used_tokens: Some(42_800),
                context_window_tokens: Some(200_000),
                provider_session_id: Some("019f7cf2-e41a-77b0".into()),
                created_at: Some(now.clone()),
                updated_at: Some(now.clone()),
                ..Default::default()
            },
            Session {
                id: "sess_testing_chat".into(),
                title: "Testing chat".into(),
                folder: Some("AgentsDock".into()),
                cwd: Some("/Users/jingwang/WORKSPACE/agentdock/AgentsDock".into()),
                backend: Backend::Cursor,
                model: Some("Auto".into()),
                effort: Some("high".into()),
                latest_event_seq: 2,
                latest_event_at: Some(now.clone()),
                latest_agent_event_seq: 2,
                last_read_agent_event_seq: 0,
                manual_unread: true,
                created_at: Some(now.clone()),
                updated_at: Some(now.clone()),
                ..Default::default()
            },
            Session {
                id: "sess_server_v2".into(),
                title: "Server".into(),
                folder: Some("AgentsDock".into()),
                cwd: Some("/Users/jingwang/WORKSPACE/agentdock/AgentsDock/server".into()),
                backend: Backend::Codex,
                model: Some("gpt-6-astra".into()),
                effort: Some("ultra".into()),
                running: true,
                latest_event_seq: 4,
                latest_event_at: Some(now.clone()),
                latest_agent_event_seq: 4,
                last_read_agent_event_seq: 1,
                created_at: Some(now.clone()),
                updated_at: Some(now.clone()),
                ..Default::default()
            },
            Session {
                id: "sess_rust_quic".into(),
                title: "QUIC MuxTunnel & Zstd".into(),
                folder: Some("AgentsDock/Rust v2".into()),
                cwd: Some("/Users/jingwang/WORKSPACE/agentdock/AgentsDock-rust-native-v2/v2".into()),
                backend: Backend::Gemini,
                model: Some("gemini-4-neon".into()),
                effort: Some("xhigh".into()),
                pinned: true,
                needs_user_action: true,
                latest_event_seq: 3,
                latest_event_at: Some(now.clone()),
                latest_agent_event_seq: 3,
                last_read_agent_event_seq: 3,
                created_at: Some(now.clone()),
                updated_at: Some(now.clone()),
                ..Default::default()
            },
            Session {
                id: "sess_podcast_claude".into(),
                title: "Podcast Scrape".into(),
                folder: Some("Me".into()),
                cwd: Some("/Users/jingwang/WORKSPACE/podcast-builder".into()),
                backend: Backend::Claude,
                model: Some("Opus 4.8".into()),
                effort: Some("high".into()),
                latest_event_seq: 2,
                latest_event_at: Some(now.clone()),
                latest_agent_event_seq: 2,
                last_read_agent_event_seq: 2,
                created_at: Some(now.clone()),
                updated_at: Some(now.clone()),
                ..Default::default()
            },
            Session {
                id: "sess_archived_old".into(),
                title: "Legacy Migration Notes".into(),
                folder: Some("General".into()),
                cwd: Some("/Users/jingwang/WORKSPACE/archive".into()),
                backend: Backend::Claude,
                model: Some("Sonnet 4.6".into()),
                archived: true,
                latest_event_seq: 1,
                latest_event_at: Some(now.clone()),
                created_at: Some(now.clone()),
                updated_at: Some(now.clone()),
                ..Default::default()
            },
        ];

        for s in &demo_sessions {
            self.store.upsert_session(&pid, s)?;
        }

        let big_log = (0..180)
            .map(|i| format!("[step {:03}] eval reward={:.3} contact_ok=true latency_ms=0.14", i, 0.82 + (i as f64) * 0.0008))
            .collect::<Vec<_>>()
            .join("\n");
        let sha = self.store.put_blob(big_log.as_bytes(), Some("text/plain"))?;

        let events = vec![
            Event {
                seq: 1,
                id: "evt_1".into(),
                session_id: "019f7cf2-e41a".into(),
                event_type: "turn_started".into(),
                ts: now.clone(),
                run_id: Some("run_01".into()),
                backend: Some(Backend::Codex),
                prompt: Some("Run humanoid loco-manipulation eval in `agentsdock_training_mockup/`, benchmark ADK2 QUIC vs Legacy HTTP, and attach rollout artifacts.".into()),
                ..Default::default()
            },
            Event {
                seq: 2,
                id: "evt_2".into(),
                session_id: "019f7cf2-e41a".into(),
                event_type: "reasoning_summary".into(),
                ts: now.clone(),
                run_id: Some("run_01".into()),
                backend: Some(Backend::Codex),
                text: Some("Inspecting rollout checkpoint metrics and verifying **Stateful Zstd** compression ratio across 1,000 live agents on `agentsdock-server-rs`.".into()),
                ..Default::default()
            },
            Event {
                seq: 3,
                id: "evt_3".into(),
                session_id: "019f7cf2-e41a".into(),
                event_type: "tool_result".into(),
                ts: now.clone(),
                run_id: Some("run_01".into()),
                backend: Some(Backend::Codex),
                tool_name: Some("run_command".into()),
                tool_input: Some(serde_json::json!({ "command": "cargo test --workspace --release && ./target/release/agentsdock-bench" })),
                output_blob: Some(agentsdock_proto::BlobRef {
                    sha256: sha,
                    byte_size: big_log.len() as u64,
                    head_preview: "[step 000] eval reward=0.820 contact_ok=true latency_ms=0.14\n[step 001] eval reward=0.821 contact_ok=true latency_ms=0.14".into(),
                    tail_preview: "[step 178] eval reward=0.962 contact_ok=true latency_ms=0.14\n[step 179] eval reward=0.963 contact_ok=true latency_ms=0.14".into(),
                    mime_type: Some("text/plain".into()),
                }),
                ..Default::default()
            },
            Event {
                seq: 4,
                id: "evt_4".into(),
                session_id: "019f7cf2-e41a".into(),
                event_type: "assistant_message".into(),
                ts: now.clone(),
                run_id: Some("run_01".into()),
                backend: Some(Backend::Codex),
                text: Some(
                    "## Evaluation & Low-Bandwidth Summary\n\nCompleted rollout verification in `agentsdock_training_mockup/` and cross-checked with @TestingChat and @@bulletin.\n\n| Metric | Legacy v1 | Rust Native v2 | Gain |\n|---|---:|---:|---:|\n| Server RSS (200 chats) | 401.9 MiB | 11.3 MiB | **35.6x** |\n| 500 Stream Deltas | 116.3 KB | 11.5 KB | **10.1x** |\n| P0 Ctrl+C @ 27 KiB/s | 806.0 ms | 0.13 ms | **6,028x** |\n| 1,000 Agents Full Sync | — | 23.4 ms | **42 KB** |\n\n```rust\nlet delta = transport.sync_quic_delta(&profile, addr, lsn, cursors).await?;\nassert!(delta.server_global_lsn >= lsn);\n```\n\n> Stateful Zstd + skeleton-first tool compaction keeps interactive latency below $1\\text{ ms}$ even when the SSH relay is saturated.\n\n- Attached rollout video, GIF, PNG, and HTML summary below.\n- Verified zero regressions across all 19 workspace release tests.".into()
                ),
                ..Default::default()
            },
            Event {
                seq: 5,
                id: "evt_5".into(),
                session_id: "019f7cf2-e41a".into(),
                event_type: "cross_chat_outgoing".into(),
                ts: now.clone(),
                run_id: Some("run_01".into()),
                target_session_id: Some("sess_testing_chat".into()),
                target_title: Some("Testing chat".into()),
                handoff_status: Some("delivered".into()),
                text: Some("Forwarded rollout metrics to @Testing chat for verification.".into()),
                ..Default::default()
            },
            Event {
                seq: 6,
                id: "evt_6".into(),
                session_id: "019f7cf2-e41a".into(),
                event_type: "subagent_finished".into(),
                ts: now.clone(),
                run_id: Some("run_01".into()),
                subagent_id: Some("Repo Scout".into()),
                text: Some("Verified 19/19 Rust tests and 100% SQLite WAL + FTS5 parity.".into()),
                ..Default::default()
            },
            Event {
                seq: 7,
                id: "evt_7".into(),
                session_id: "019f7cf2-e41a".into(),
                event_type: "turn_started".into(),
                ts: now.clone(),
                run_id: Some("run_02".into()),
                backend: Some(Backend::Codex),
                prompt: Some("@Testing chat tell the other chat that we want to verify pixel-level Zed UI parity across Dark and Light themes.".into()),
                chat_references: vec![agentsdock_proto::ChatReference {
                    session_id: "sess_testing_chat".into(),
                    target_server_identity: None,
                    display_title_snapshot: Some("Testing chat".into()),
                    action: Some("send".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
        ];
        self.store.upsert_events(&pid, &events)?;

        // Secondary chat events for Split Pane verification
        let sec_events = vec![
            Event {
                seq: 1,
                id: "evt_s1".into(),
                session_id: "sess_server_v2".into(),
                event_type: "turn_started".into(),
                ts: now.clone(),
                backend: Some(Backend::Codex),
                prompt: Some("Inspect Hub 7851 QUIC & HTTP metrics.".into()),
                ..Default::default()
            },
            Event {
                seq: 2,
                id: "evt_s2".into(),
                session_id: "sess_server_v2".into(),
                event_type: "assistant_message".into(),
                ts: now.clone(),
                backend: Some(Backend::Codex),
                text: Some("Hub `7851` is **Online** (`11.2 MiB` RSS, QUIC UDP `7852`, 1,000-agent aggregator ready).".into()),
                ..Default::default()
            },
        ];
        self.store.upsert_events(&pid, &sec_events)?;

        // Attached Files & Media matching overview screenshot
        let demo_files = vec![
            AgentFile {
                id: "file_mp4".into(),
                session_id: "019f7cf2-e41a".into(),
                name: "agentsdock_training_job_mockup.mp4".into(),
                size: 219_545,
                mime_type: "video/mp4".into(),
                sha256: None,
                thumbnail_blob_sha256: None,
                created_at: now.clone(),
                ..Default::default()
            },
            AgentFile {
                id: "file_gif".into(),
                session_id: "019f7cf2-e41a".into(),
                name: "agentsdock_training_job_mockup.gif".into(),
                size: 996_864,
                mime_type: "image/gif".into(),
                sha256: None,
                thumbnail_blob_sha256: None,
                created_at: now.clone(),
                ..Default::default()
            },
            AgentFile {
                id: "file_png".into(),
                session_id: "019f7cf2-e41a".into(),
                name: "agentsdock_training_job_mockup.png".into(),
                size: 184_320,
                mime_type: "image/png".into(),
                sha256: None,
                thumbnail_blob_sha256: None,
                created_at: now.clone(),
                ..Default::default()
            },
            AgentFile {
                id: "file_html".into(),
                session_id: "019f7cf2-e41a".into(),
                name: "mockup.html".into(),
                size: 19_660,
                mime_type: "text/html".into(),
                sha256: None,
                thumbnail_blob_sha256: None,
                created_at: now.clone(),
                ..Default::default()
            },
        ];
        for f in &demo_files {
            self.store.upsert_file(&pid, f)?;
        }

        // Queued turn, pin, job, side chat, team mail, terminal output
        self.store.replace_queued_turns(
            &pid,
            "019f7cf2-e41a",
            &[QueuedTurn {
                id: "q_demo_1".into(),
                session_id: "019f7cf2-e41a".into(),
                prompt: "Export final markdown benchmark report after eval finishes".into(),
                file_ids: Vec::new(),
                chat_references: Vec::new(),
                team_references: Vec::new(),
                position: 0,
                mode: "queue".into(),
                created_at: now.clone(),
                client_request_id: None,
                ..Default::default()
            }],
        )?;
        self.store.upsert_pin(
            &pid,
            &PinnedItem {
                id: "pin_demo_1".into(),
                session_id: "019f7cf2-e41a".into(),
                event_seq: 4,
                label: "Evaluation & Low-Bandwidth Summary".into(),
                created_at: now.clone(),
                ..Default::default()
            },
        )?;
        self.store.upsert_job(
            &pid,
            &Job {
                id: "job_demo_1".into(),
                session_id: "019f7cf2-e41a".into(),
                title: "Hourly 1000-Agent Fleet Health Check".into(),
                prompt: "Verify QUIC RTT and RSS across all connected GPU nodes".into(),
                cron_expression: Some("0 * * * *".into()),
                interval_seconds: None,
                timezone: Some("UTC".into()),
                enabled: true,
                context_mode: "chat".into(),
                archive_successful_runs: false,
                next_run_at_iso: Some(now.clone()),
                last_run_at: None,
                run_count: 14,
                max_runs: None,
                created_at: Some(now.clone()),
                updated_at: Some(now.clone()),
                ..Default::default()
            },
        )?;
        self.store.upsert_side_chat(
            &pid,
            &SideChatThread {
                id: "side_demo_1".into(),
                parent_session_id: "019f7cf2-e41a".into(),
                anchor_event_seq: Some(4),
                canvas_id: None,
                question: "Why does Stateful Zstd beat per-frame gzip by 8.5x?".into(),
                answer: Some("Because streaming Zstd preserves its sliding window + custom ADK2 protocol dictionary across token deltas instead of resetting header/dictionary state per frame.".into()),
                status: "completed".into(),
                created_at: now.clone(),
            },
        )?;
        self.store.upsert_team_mail(
            &pid,
            &TeamMailMessage {
                id: "mail_demo_1".into(),
                team_id: "default".into(),
                thread_id: "thr_demo_1".into(),
                sender: "gb300-node-04".into(),
                recipient: "@@bulletin".into(),
                subject: "Rust Hub v2 7851 Benchmark Passed".into(),
                body: "1,000 live agents synced in 23.4ms over ADK2 QUIC (42.0 KiB total wire).".into(),
                created_at: now.clone(),
                read: false,
                dismissed: false,
            },
        )?;
        self.store.upsert_surface(
            &pid,
            &Surface {
                id: "surf_term_1".into(),
                kind: "terminal".into(),
                name: Some("mac-mini shell".into()),
                folder: "AgentsDock".into(),
                cwd: Some("/Users/jingwang/WORKSPACE/agentdock/AgentsDock-rust-native-v2/v2".into()),
                url: None,
                page_title: None,
                created_at: now.clone(),
                updated_at: now,
            },
        )?;

        {
            let mut terms = self.terminals.lock();
            let vt = terms
                .entry("019f7cf2-e41a".into())
                .or_insert_with(|| VirtualTerminal::new("019f7cf2-e41a", 110, 32));
            vt.process_bytes(
                b"\x1b[32mjingwang@mac-mini\x1b[0m \x1b[34m~/AgentsDock/v2\x1b[0m % cargo test --workspace --release\r\nrunning 19 tests\r\ntest result: \x1b[32mok\x1b[0m. 19 passed; 0 failed; finished in 0.42s\r\n\x1b[32mjingwang@mac-mini\x1b[0m \x1b[34m~/AgentsDock/v2\x1b[0m % ",
            );
        }

        {
            let mut st = self.state.lock();
            st.active_session_id = Some("019f7cf2-e41a".into());
            st.secondary_session_id = Some("sess_server_v2".into());
            st.connection_state = ConnectionState::Online;
            st.last_error = None;
        }
        {
            let mut m = self.transport.metrics.lock();
            m.transport = TransportKind::Adk2Quic;
            m.rtt_ms = 2;
            m.bytes_raw_in = 148_240;
            m.bytes_wire_in = 14_610;
        }
        Ok(())
    }

    pub fn poll_notifications(&self) -> Vec<serde_json::Value> {
        let mut q = self.notifications.lock();
        q.drain(..).collect()
    }
}

fn list_workspace_files_bounded(root: &Path, query: &str, limit: usize) -> Result<Vec<serde_json::Value>> {
    let q = query.trim().to_lowercase();
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        if out.len() >= limit || visited > 5000 {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name == "target" || name == "node_modules" || name == "build" || name == ".git" {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(rel) = path.strip_prefix(root) {
                let rel_str = rel.to_string_lossy().to_string();
                if q.is_empty() || rel_str.to_lowercase().contains(&q) {
                    let bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    out.push(serde_json::json!({
                        "rel_path": rel_str,
                        "name": name,
                        "bytes": bytes
                    }));
                    if out.len() >= limit {
                        break;
                    }
                }
            }
        }
    }
    out.sort_by(|a, b| {
        a["rel_path"]
            .as_str()
            .unwrap_or("")
            .cmp(b["rel_path"].as_str().unwrap_or(""))
    });
    Ok(out)
}

fn discover_local_resumable_sessions() -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let home = std::env::var("HOME").unwrap_or_default();
    if home.is_empty() {
        return out;
    }
    let home_path = Path::new(&home);
    let roots = [
        ("claude", home_path.join(".claude").join("projects")),
        ("codex", home_path.join(".codex").join("sessions")),
        ("gemini", home_path.join(".gemini").join("antigravity-cli")),
    ];
    for (backend, dir) in roots {
        if !dir.exists() {
            continue;
        }
        let mut stack = vec![dir];
        while let Some(cur) = stack.pop() {
            if out.len() >= 40 {
                break;
            }
            let Ok(entries) = std::fs::read_dir(&cur) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                    let name = path
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| "session".into());
                    let bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    out.push(serde_json::json!({
                        "backend": backend,
                        "title": name,
                        "path": path.to_string_lossy().to_string(),
                        "bytes": bytes
                    }));
                    if out.len() >= 40 {
                        break;
                    }
                }
            }
        }
    }
    out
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
