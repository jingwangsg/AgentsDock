use crate::features::{
    export_session_html, export_session_jsonl, export_session_markdown, parse_and_next_cron,
    reorder_queued_turns, sort_sessions, ProfileScopeFence, SignedPeerInvite, WorkspaceGitEngine,
};
use crate::markdown::{CachedMarkdownBlock, IncrementalMarkdownCache};
use crate::storage::{CacheMergeError, LocalStore, OutboxItem, SearchHit};
use crate::sync::{
    encode_path_segment, is_valid_sha256_hex, resolve_socket_addrs, DualTransportClient,
    HttpStatusError,
};
use crate::terminal::VirtualTerminal;
use crate::timeline::{
    compact_event_for_bandwidth, mark_session_read, project_semantic_timeline,
    NotificationDedupLedger, SemanticTimeline,
};
use agentsdock_proto::{
    codec::ControlCommand, AgentFile, Backend, BandwidthMode, CanvasSummary, ChatReference,
    ConnectionState, EmergencyAlert, Event, GoalState, GroupChat, Health, Job, NetworkMetrics,
    PinnedItem, QueuedTurn, RuntimeCatalogSnapshot, SecurePeer, ServerProfile, Session,
    SideChatThread, Surface, TeamMailMessage, TerminalScreenSnapshot, TransportKind,
    WorkspaceGitSnapshot,
};
use anyhow::{anyhow, Result};
use chrono::Utc;
use ed25519_dalek::{Signer, SigningKey};
use parking_lot::Mutex;
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;
use x25519_dalek::{PublicKey as X25519Public, StaticSecret as X25519Secret};

const MAX_BLOB_EXPAND_BYTES: usize = 16 * 1024 * 1024;
const MAX_WORKSPACE_READ_BYTES: usize = 512 * 1024;
const PEER_IDENTITY_PREF_KEY: &str = "secure_peer_identity_v1";

/// Durable Ed25519 + X25519 client peer identity persisted in SQLite `preferences`
/// across engine restarts (producing invites verified by `SecurePeerIdentity::verify_invite`).
struct DurablePeerIdentity {
    signing_key: SigningKey,
    x25519_secret: X25519Secret,
}

#[derive(Serialize, Deserialize)]
struct PersistedPeerKeys {
    ed25519_seed_hex: String,
    x25519_secret_hex: String,
}

impl DurablePeerIdentity {
    fn load_or_generate(store: &LocalStore) -> Result<Self> {
        if let Some(raw) = store.get_pref("app", PEER_IDENTITY_PREF_KEY)? {
            if let Ok(saved) = serde_json::from_str::<PersistedPeerKeys>(&raw) {
                if let (Ok(ed_vec), Ok(x_vec)) = (
                    hex::decode(&saved.ed25519_seed_hex),
                    hex::decode(&saved.x25519_secret_hex),
                ) {
                    if let (Ok(ed_bytes), Ok(x_bytes)) =
                        (<[u8; 32]>::try_from(ed_vec), <[u8; 32]>::try_from(x_vec))
                    {
                        return Ok(Self {
                            signing_key: SigningKey::from_bytes(&ed_bytes),
                            x25519_secret: X25519Secret::from(x_bytes),
                        });
                    }
                }
            }
        }
        let mut csprng = OsRng;
        let signing_key = SigningKey::generate(&mut csprng);
        let x25519_secret = X25519Secret::random_from_rng(csprng);
        let persisted = PersistedPeerKeys {
            ed25519_seed_hex: hex::encode(signing_key.to_bytes()),
            x25519_secret_hex: hex::encode(x25519_secret.to_bytes()),
        };
        store.set_pref(
            "app",
            PEER_IDENTITY_PREF_KEY,
            &serde_json::to_string(&persisted)?,
        )?;
        Ok(Self {
            signing_key,
            x25519_secret,
        })
    }

    fn peer_id(&self) -> String {
        let digest = Sha256::digest(self.signing_key.verifying_key().as_bytes());
        format!("peer_{}", hex::encode(&digest[..12]))
    }

    fn ed25519_pub_hex(&self) -> String {
        hex::encode(self.signing_key.verifying_key().as_bytes())
    }

    fn x25519_pub_hex(&self) -> String {
        hex::encode(X25519Public::from(&self.x25519_secret).as_bytes())
    }

    fn create_signed_invite(&self, endpoint: &str) -> SignedPeerInvite {
        let nonce_hex = hex::encode(Uuid::new_v4().as_bytes());
        let ed_pub = self.ed25519_pub_hex();
        let x_pub = self.x25519_pub_hex();
        let peer_id = self.peer_id();
        let canonical = format!(
            "v1|{}|{}|{}|{}|{}",
            peer_id, endpoint, ed_pub, x_pub, nonce_hex
        );
        let sig = self.signing_key.sign(canonical.as_bytes());
        SignedPeerInvite {
            version: 1,
            peer_id,
            endpoint: endpoint.to_string(),
            ed25519_pub_hex: ed_pub,
            x25519_pub_hex: x_pub,
            nonce_hex,
            signature_hex: hex::encode(sig.to_bytes()),
        }
    }
}

#[derive(Debug, Clone)]
struct PendingOptimisticEvent {
    client_request_id: String,
    event: Event,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutboxFailureKind {
    Terminal,
    Retryable,
}

fn classify_outbox_status(status: Option<u16>) -> OutboxFailureKind {
    match status {
        // Terminal 4xx client rejections (explicitly excluding 401 auth, 408 timeout, 429 rate-limit)
        Some(400 | 403 | 404 | 405 | 409 | 410 | 413 | 415 | 422) => OutboxFailureKind::Terminal,
        _ => OutboxFailureKind::Retryable,
    }
}

fn cache_namespace_for_profile(profile: &ServerProfile) -> String {
    if let Some(ref sid) = profile.server_identity {
        let trimmed = sid.trim();
        if !trimmed.is_empty() {
            return format!("srv:{}", trimmed);
        }
    }
    profile.id.clone()
}

fn normalize_session_live_state(sess: &mut Session, health: Option<&Health>) {
    let mut in_health_active = false;
    if let Some(h) = health {
        in_health_active = h.active.iter().any(|id| id == &sess.id)
            || h.active_sessions.iter().any(|id| id == &sess.id)
            || h.active_runs.iter().any(|r| {
                r.get("session_id")
                    .and_then(|v| v.as_str())
                    .map(|id| id == sess.id)
                    .unwrap_or(false)
            });
    }
    let extra_active = sess
        .extra
        .get("active")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let codex_active = matches!(
        sess.codex_thread_status.as_deref(),
        Some("active") | Some("running")
    );
    sess.running = sess.running || in_health_active || extra_active || codex_active;
    sess.needs_user_action = sess.needs_user_action
        || sess.codex_needs_user_action
        || sess.claude_needs_user_action
        || sess.codex_pending_interaction_count > 0
        || sess.claude_pending_interaction_count > 0;
}

fn is_hub_proxied_url(server_url: &str) -> bool {
    reqwest::Url::parse(server_url)
        .map(|u| u.path().contains("/api/remote/"))
        .unwrap_or_else(|_| server_url.contains("/api/remote/"))
}

fn extract_quic_cert_fp_from_health(health: &Health) -> Option<String> {
    health
        .capabilities
        .get("adk2_quic_v1")
        .and_then(|cap| cap.get("cert_fingerprint_sha256"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn quic_advertised_available(health: &Health) -> bool {
    if let Some(cap) = health.capabilities.get("adk2_quic_v1") {
        if let Some(avail) = cap.get("available").and_then(|v| v.as_bool()) {
            return avail;
        }
    }
    health.quic_port.map(|p| p > 0).unwrap_or(false)
}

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
        #[serde(default)]
        chat_references: Vec<ChatReference>,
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
    SelectTerminalSurface {
        #[serde(default)]
        surface_id: Option<String>,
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
    DeletePref {
        #[serde(default)]
        scope: Option<String>,
        key: String,
    },
    DeletePrefPrefix {
        #[serde(default)]
        scope: Option<String>,
        prefix: String,
    },
    LoadOlderEvents {
        session_id: String,
        before_seq: i64,
        #[serde(default)]
        limit: Option<usize>,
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

fn serialize_snapshot_sessions<S>(
    sessions: &[Session],
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::SerializeSeq;
    let mut seq = serializer.serialize_seq(Some(sessions.len()))?;
    for sess in sessions {
        let mut val = serde_json::to_value(sess).map_err(serde::ser::Error::custom)?;
        if let Some(obj) = val.as_object_mut() {
            // load-bearing: agentsdock-proto::Session skips false `needs_user_action` for wire
            // compactness, while Swift's `SessionModel` decodes `needs_user_action: Bool` strictly.
            obj.entry("needs_user_action")
                .or_insert(serde_json::Value::Bool(sess.needs_user_action));
        }
        seq.serialize_element(&val)?;
    }
    seq.end()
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
    #[serde(serialize_with = "serialize_snapshot_sessions")]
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

/// Computes a lowercase hex SHA-256 digest (used for cache keying without storing raw secrets).
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

const B64_STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
const MAX_WS_FRAME_BYTES: usize = 4 * 1024 * 1024;
const TERMINAL_WS_PROTOCOL: &str = "agentsdock-terminal-v1";

fn encode_b64_with_alphabet(input: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(((input.len() + 2) / 3) * 4);
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i] as u32;
        let b1 = if i + 1 < input.len() { input[i + 1] as u32 } else { 0 };
        let b2 = if i + 2 < input.len() { input[i + 2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(alphabet[((n >> 18) & 0x3f) as usize] as char);
        out.push(alphabet[((n >> 12) & 0x3f) as usize] as char);
        if i + 1 < input.len() {
            out.push(alphabet[((n >> 6) & 0x3f) as usize] as char);
        } else if pad {
            out.push('=');
        }
        if i + 2 < input.len() {
            out.push(alphabet[(n & 0x3f) as usize] as char);
        } else if pad {
            out.push('=');
        }
        i += 3;
    }
    out
}

fn encode_b64_standard(input: &[u8]) -> String {
    encode_b64_with_alphabet(input, B64_STD, true)
}

fn encode_b64url_nopad(input: &[u8]) -> String {
    encode_b64_with_alphabet(input, B64_URL, false)
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_valid_side_chat_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSecurePeerEndpoint {
    host: String,
    port: u16,
    expected_ca_fingerprint: Option<String>,
    display_name: Option<String>,
}

fn parse_secure_peer_endpoint(raw: &str) -> Result<ParsedSecurePeerEndpoint> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("secure peer endpoint is empty");
    }
    // Support deep link: agentsdock://secure-peer/join?host=...&port=...&fingerprint=...
    if let Some((_, query)) = trimmed.split_once('?') {
        if trimmed.to_ascii_lowercase().starts_with("agentsdock://") {
            let mut host = String::new();
            let mut port: u16 = 7851;
            let mut fp: Option<String> = None;
            let mut display_name: Option<String> = None;
            for pair in query.split('&') {
                let Some((k, v)) = pair.split_once('=') else {
                    continue;
                };
                let val = percent_decode(v).trim().to_string();
                if val.is_empty() {
                    continue;
                }
                match k.trim().to_ascii_lowercase().as_str() {
                    "host" => host = val,
                    "port" => {
                        port = val
                            .parse::<u16>()
                            .map_err(|_| anyhow!("invalid secure peer port: {}", val))?;
                    }
                    "fingerprint" | "expected_ca_fingerprint" | "ca_fingerprint" => {
                        fp = Some(val);
                    }
                    "display_name" | "name" => {
                        display_name = Some(val);
                    }
                    _ => {}
                }
            }
            if host.is_empty() {
                anyhow::bail!("secure peer pairing link missing host");
            }
            if port < 1024 {
                anyhow::bail!("secure peer port must be between 1024 and 65535");
            }
            return Ok(ParsedSecurePeerEndpoint {
                host,
                port,
                expected_ca_fingerprint: fp,
                display_name,
            });
        }
    }

    // Strip optional transport scheme (quic://, https://, http://, ws://, wss://).
    let authority = if let Some(idx) = trimmed.find("://") {
        let rest = &trimmed[idx + 3..];
        rest.split('/').next().unwrap_or("")
    } else {
        trimmed.split('/').next().unwrap_or("")
    }
    .trim();

    if authority.is_empty() {
        anyhow::bail!("secure peer endpoint missing host");
    }

    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let Some((h, tail)) = rest.split_once(']') else {
            anyhow::bail!("invalid bracketed secure peer endpoint");
        };
        let p = if let Some(p_str) = tail.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .map_err(|_| anyhow!("invalid secure peer port: {}", p_str))?
        } else if tail.is_empty() {
            7851
        } else {
            anyhow::bail!("invalid secure peer endpoint suffix");
        };
        (h.trim().to_string(), p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str
            .parse::<u16>()
            .map_err(|_| anyhow!("invalid secure peer port: {}", p_str))?;
        (h.trim().to_string(), p)
    } else {
        (authority.to_string(), 7851)
    };

    if host.is_empty() {
        anyhow::bail!("secure peer endpoint missing host");
    }
    if port < 1024 {
        anyhow::bail!("secure peer port must be between 1024 and 65535");
    }
    Ok(ParsedSecurePeerEndpoint {
        host,
        port,
        expected_ca_fingerprint: None,
        display_name: None,
    })
}

fn parse_single_team_recipient(raw: &str) -> serde_json::Value {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("@@all")
        || trimmed.eq_ignore_ascii_case("all")
        || trimmed.eq_ignore_ascii_case("@@bulletin")
        || trimmed.eq_ignore_ascii_case("bulletin")
    {
        return serde_json::json!({ "kind": "all" });
    }
    if trimmed.eq_ignore_ascii_case("@@all_servers")
        || trimmed.eq_ignore_ascii_case("all_servers")
    {
        return serde_json::json!({ "kind": "all_servers" });
    }
    if let Some(id) = trimmed.strip_prefix("human:").map(str::trim).filter(|s| !s.is_empty()) {
        return serde_json::json!({ "kind": "human", "id": id });
    }
    if let Some(id) = trimmed.strip_prefix("server:").map(str::trim).filter(|s| !s.is_empty()) {
        return serde_json::json!({ "kind": "server", "id": id });
    }
    let clean = trimmed.trim_start_matches("@@").trim();
    if clean.is_empty() {
        serde_json::json!({ "kind": "all" })
    } else {
        serde_json::json!({ "kind": "server", "id": clean })
    }
}

fn parse_team_mail_recipients(body: &serde_json::Value) -> Vec<serde_json::Value> {
    if let Some(arr) = body.get("recipients").and_then(|v| v.as_array()) {
        let mut out = Vec::new();
        for entry in arr {
            if let Some(s) = entry.as_str() {
                out.push(parse_single_team_recipient(s));
            } else if let Some(obj) = entry.as_object() {
                if let Some(kind) = obj.get("kind").and_then(|v| v.as_str()).map(str::trim) {
                    match kind {
                        "all" | "all_servers" => out.push(serde_json::json!({ "kind": kind })),
                        "server" | "human" => {
                            if let Some(id) = obj
                                .get("id")
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                out.push(serde_json::json!({ "kind": kind, "id": id }));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    let single = body
        .get("recipient")
        .and_then(|v| v.as_str())
        .unwrap_or("@@all");
    vec![parse_single_team_recipient(single)]
}

enum SurfaceWsOutbound {
    Input(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    Pong(Vec<u8>),
}

struct SurfaceTerminalWsHandle {
    server_url: String,
    token_hash: String,
    tx: tokio::sync::mpsc::UnboundedSender<SurfaceWsOutbound>,
    alive: Arc<AtomicBool>,
    tasks: [tokio::task::JoinHandle<()>; 2],
}

impl SurfaceTerminalWsHandle {
    fn abort(&self) {
        self.alive.store(false, Ordering::Release);
        self.tasks[0].abort();
        self.tasks[1].abort();
    }
}

enum WsIncoming {
    Binary(Vec<u8>),
    Text,
    Ping(Vec<u8>),
    Close,
}

struct WsReader {
    reader: tokio::net::tcp::OwnedReadHalf,
    buf: Vec<u8>,
    pos: usize,
}

impl WsReader {
    fn new(reader: tokio::net::tcp::OwnedReadHalf, leftover: Vec<u8>) -> Self {
        Self {
            reader,
            buf: leftover,
            pos: 0,
        }
    }

    async fn read_exact_bytes(&mut self, len: usize) -> Result<Vec<u8>> {
        let mut out = vec![0u8; len];
        let mut filled = 0usize;
        if self.pos < self.buf.len() {
            let take = (self.buf.len() - self.pos).min(len);
            out[..take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            filled += take;
            if self.pos >= self.buf.len() {
                self.buf.clear();
                self.pos = 0;
            }
        }
        while filled < len {
            let n = self.reader.read(&mut out[filled..]).await?;
            if n == 0 {
                anyhow::bail!("terminal websocket eof");
            }
            filled += n;
        }
        Ok(out)
    }

    async fn read_frame(&mut self) -> Result<(bool, u8, Vec<u8>)> {
        let hdr = self.read_exact_bytes(2).await?;
        let fin = (hdr[0] & 0x80) != 0;
        let opcode = hdr[0] & 0x0f;
        let masked = (hdr[1] & 0x80) != 0;
        let len7 = (hdr[1] & 0x7f) as u64;
        let payload_len = match len7 {
            0..=125 => len7 as usize,
            126 => {
                let b = self.read_exact_bytes(2).await?;
                u16::from_be_bytes([b[0], b[1]]) as usize
            }
            127 => {
                let b = self.read_exact_bytes(8).await?;
                let v = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
                usize::try_from(v).map_err(|_| anyhow!("ws frame too large"))?
            }
            _ => unreachable!(),
        };
        if payload_len > MAX_WS_FRAME_BYTES {
            anyhow::bail!("terminal websocket frame exceeds limit: {}", payload_len);
        }
        let mask_key = if masked {
            let m = self.read_exact_bytes(4).await?;
            Some([m[0], m[1], m[2], m[3]])
        } else {
            None
        };
        let mut payload = if payload_len > 0 {
            self.read_exact_bytes(payload_len).await?
        } else {
            Vec::new()
        };
        if let Some(mask) = mask_key {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i & 3];
            }
        }
        Ok((fin, opcode, payload))
    }

    async fn read_message(&mut self) -> Result<Option<WsIncoming>> {
        let mut frag_opcode: Option<u8> = None;
        let mut frag_buf: Vec<u8> = Vec::new();
        loop {
            let (fin, opcode, payload) = self.read_frame().await?;
            match opcode {
                0x8 => return Ok(Some(WsIncoming::Close)),
                0x9 => return Ok(Some(WsIncoming::Ping(payload))),
                0xA => continue, // pong
                0x1 | 0x2 => {
                    if fin {
                        return Ok(Some(if opcode == 0x1 {
                            WsIncoming::Text
                        } else {
                            WsIncoming::Binary(payload)
                        }));
                    }
                    frag_opcode = Some(opcode);
                    frag_buf = payload;
                }
                0x0 => {
                    if frag_buf.len().saturating_add(payload.len()) > MAX_WS_FRAME_BYTES {
                        anyhow::bail!("fragmented websocket message exceeds limit");
                    }
                    frag_buf.extend_from_slice(&payload);
                    if fin {
                        let op = frag_opcode.take().unwrap_or(0x2);
                        let data = std::mem::take(&mut frag_buf);
                        return Ok(Some(if op == 0x1 {
                            WsIncoming::Text
                        } else {
                            WsIncoming::Binary(data)
                        }));
                    }
                }
                _ => continue,
            }
        }
    }
}

async fn ws_write_frame(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    opcode: u8,
    payload: &[u8],
) -> Result<()> {
    let mut header = Vec::with_capacity(14);
    header.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len < 126 {
        header.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        header.push(0x80 | 126);
        header.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        header.push(0x80 | 127);
        header.extend_from_slice(&(len as u64).to_be_bytes());
    }
    let mut mask = [0u8; 4];
    OsRng.fill_bytes(&mut mask);
    header.extend_from_slice(&mask);
    let mut masked = Vec::with_capacity(len);
    for (i, &b) in payload.iter().enumerate() {
        masked.push(b ^ mask[i & 3]);
    }
    writer.write_all(&header).await?;
    if !masked.is_empty() {
        writer.write_all(&masked).await?;
    }
    writer.flush().await?;
    Ok(())
}

fn parse_ws_authority(server_url: &str) -> Result<(String, u16, String, String)> {
    let trimmed = server_url.trim().trim_end_matches('/');
    let (default_port, rest) = if let Some(r) = trimmed.strip_prefix("http://") {
        (80u16, r)
    } else if let Some(r) = trimmed.strip_prefix("ws://") {
        (80u16, r)
    } else if trimmed.starts_with("https://") || trimmed.starts_with("wss://") {
        anyhow::bail!("standalone terminal websocket requires ws:// or http:// server_url");
    } else {
        anyhow::bail!("unsupported server_url scheme for terminal websocket");
    };
    let (authority, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/').to_string()),
        None => (rest, String::new()),
    };
    if authority.is_empty() {
        anyhow::bail!("missing host in server_url");
    }
    let (connect_host, port) = if let Some(r) = authority.strip_prefix('[') {
        let Some((h, tail)) = r.split_once(']') else {
            anyhow::bail!("invalid IPv6 host in server_url");
        };
        let p = if let Some(p_str) = tail.strip_prefix(':') {
            p_str.parse::<u16>()?
        } else {
            default_port
        };
        (h.to_string(), p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        (h.to_string(), p_str.parse::<u16>()?)
    } else {
        (authority.to_string(), default_port)
    };
    let host_header = authority.to_string();
    Ok((connect_host, port, host_header, base_path))
}

async fn ws_connect_once(
    connect_host: &str,
    port: u16,
    host_header: &str,
    request_target: &str,
    access_token: &str,
) -> Result<(u16, Option<(tokio::net::TcpStream, Vec<u8>)>)> {
    let mut stream = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect((connect_host, port)),
    )
    .await
    .map_err(|_| anyhow!("terminal websocket connect timeout"))??;
    let _ = stream.set_nodelay(true);

    let mut key_raw = [0u8; 16];
    OsRng.fill_bytes(&mut key_raw);
    let ws_key = encode_b64_standard(&key_raw);
    let mut protocols = String::from(TERMINAL_WS_PROTOCOL);
    if !access_token.is_empty() {
        protocols.push_str(", agentsdock-token.");
        protocols.push_str(&encode_b64url_nopad(access_token.as_bytes()));
    }
    let req = format!(
        "GET {request_target} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {ws_key}\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Protocol: {protocols}\r\n\
         \r\n"
    );
    tokio::time::timeout(Duration::from_secs(5), stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| anyhow!("terminal websocket handshake write timeout"))??;

    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut tmp))
            .await
            .map_err(|_| anyhow!("terminal websocket handshake read timeout"))??;
        if n == 0 {
            anyhow::bail!("terminal websocket closed during handshake");
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 16 * 1024 {
            anyhow::bail!("terminal websocket handshake header too large");
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]);
    let status_code = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if status_code != 101 {
        return Ok((status_code, None));
    }
    let leftover = buf[header_end..].to_vec();
    Ok((101, Some((stream, leftover))))
}

/// Unified local-first client engine shared identically by macOS (Swift C-ABI) and Android (Kotlin JNI).
pub struct AgentsDockEngine {
    rt: tokio::runtime::Runtime,
    store: Arc<LocalStore>,
    transport: Arc<DualTransportClient>,
    http_client: reqwest::Client,
    is_ephemeral_db: bool,
    revision: Arc<AtomicU64>,
    state: Mutex<EngineInnerState>,
    notifications: Mutex<VecDeque<serde_json::Value>>,
    /// Scoped by `(profile_id, cache_key)` so profile switches & rewinds never leak stale ASTs.
    md_caches: Mutex<HashMap<(String, String), IncrementalMarkdownCache>>,
    /// Scoped by `(profile_id, session_id)` so terminals never collide across profiles.
    terminals: Arc<Mutex<HashMap<(String, String), VirtualTerminal>>>,
    /// Active standalone terminal surface WebSocket streams keyed by `(profile_id, surface_id)`.
    surface_ws_terminals: Mutex<HashMap<(String, String), SurfaceTerminalWsHandle>>,
    /// Pending optimistic events held strictly in memory (never written as synthetic positive-seq rows
    /// into `LocalStore.events`, preventing `max_local_event_seq()` poisoning).
    pending_optimistic: Mutex<HashMap<(String, String), Vec<PendingOptimisticEvent>>>,
    /// Active ephemeral `reasoning_summary_stream` snapshots held strictly in memory per `(ns, session_id)`.
    live_reasoning_streams: Mutex<HashMap<(String, String), Event>>,
    /// Per-outbox-item retry backoff deadlines for transient errors.
    outbox_backoff: Mutex<HashMap<String, Instant>>,
    peer_identity: Mutex<DurablePeerIdentity>,
}

impl Drop for AgentsDockEngine {
    fn drop(&mut self) {
        for (_, h) in self.surface_ws_terminals.lock().drain() {
            h.abort();
        }
    }
}

struct EngineInnerState {
    theme: String,
    scope: ProfileScopeFence,
    active_session_id: Option<String>,
    secondary_session_id: Option<String>,
    active_terminal_id: Option<String>,
    connection_state: ConnectionState,
    health: Option<Health>,
    runtime_catalog: Option<RuntimeCatalogSnapshot>,
    server_instance_id: Option<String>,
    folder_order: Vec<String>,
    dedup: NotificationDedupLedger,
    last_error: Option<String>,
    quic_failures: u32,
    quic_backoff_until: Option<Instant>,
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
        let http_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(30))
            .build()?;
        let is_ephemeral_db = db_path == ":memory:";

        let mut profiles = store.list_profiles()?;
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
            profiles.push(default_profile);
        }
        let first_prof = profiles.first().cloned();
        let active_profile = first_prof
            .as_ref()
            .map(|p| p.id.clone())
            .unwrap_or_default();
        let active_ns = first_prof
            .as_ref()
            .map(cache_namespace_for_profile)
            .unwrap_or_default();

        let theme = store
            .get_pref("app", "theme")?
            .unwrap_or_else(|| "dark".into());
        let folder_order: Vec<String> = if active_ns.is_empty() {
            Vec::new()
        } else {
            store
                .get_pref(&active_ns, "folder_order")?
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default()
        };
        let cached_catalog: Option<RuntimeCatalogSnapshot> = if active_ns.is_empty() {
            None
        } else {
            store
                .get_pref(&active_ns, "runtime_catalog")?
                .and_then(|s| serde_json::from_str(&s).ok())
        };
        let saved_instance_id = if active_profile.is_empty() {
            None
        } else {
            store.get_pref(&active_profile, "server_instance_id")?
        };
        let peer_identity = DurablePeerIdentity::load_or_generate(&store)?;

        Ok(Self {
            rt,
            store,
            transport,
            http_client,
            is_ephemeral_db,
            revision: Arc::new(AtomicU64::new(1)),
            state: Mutex::new(EngineInnerState {
                theme,
                scope: ProfileScopeFence {
                    profile_id: active_profile,
                    profile_generation: 1,
                    switch_epoch: 1,
                },
                active_session_id: None,
                secondary_session_id: None,
                active_terminal_id: None,
                connection_state: ConnectionState::Cached,
                health: None,
                runtime_catalog: cached_catalog,
                server_instance_id: saved_instance_id,
                folder_order,
                dedup: NotificationDedupLedger::default(),
                last_error: None,
                quic_failures: 0,
                quic_backoff_until: None,
            }),
            notifications: Mutex::new(VecDeque::new()),
            md_caches: Mutex::new(HashMap::new()),
            terminals: Arc::new(Mutex::new(HashMap::new())),
            surface_ws_terminals: Mutex::new(HashMap::new()),
            pending_optimistic: Mutex::new(HashMap::new()),
            live_reasoning_streams: Mutex::new(HashMap::new()),
            outbox_backoff: Mutex::new(HashMap::new()),
            peer_identity: Mutex::new(peer_identity),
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

    pub fn suspend_transport(&self) -> usize {
        self.transport.close_all_quic()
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

    fn active_profile_and_ns(&self) -> Result<(String, String, Option<ServerProfile>)> {
        let pid = self.active_profile_id();
        if pid.is_empty() {
            return Ok((String::new(), String::new(), None));
        }
        let profile = self
            .store
            .list_profiles()?
            .into_iter()
            .find(|p| p.id == pid);
        let ns = profile
            .as_ref()
            .map(cache_namespace_for_profile)
            .unwrap_or_else(|| pid.clone());
        Ok((pid, ns, profile))
    }

    fn active_cache_namespace(&self) -> Result<String> {
        let (_pid, ns, _prof) = self.active_profile_and_ns()?;
        if ns.is_empty() {
            anyhow::bail!("no active profile selected");
        }
        Ok(ns)
    }

    fn enqueue_action(
        &self,
        ns: &str,
        session_id: &str,
        action: &str,
        payload: serde_json::Value,
    ) -> Result<String> {
        let req_id = format!("req_{}", Uuid::new_v4().simple());
        self.enqueue_action_with_id(req_id.clone(), ns, session_id, action, payload)?;
        Ok(req_id)
    }

    fn enqueue_action_with_id(
        &self,
        client_request_id: String,
        ns: &str,
        session_id: &str,
        action: &str,
        payload: serde_json::Value,
    ) -> Result<()> {
        self.store.enqueue_outbox(&OutboxItem {
            client_request_id,
            profile_id: ns.to_string(),
            session_id: session_id.to_string(),
            action: action.to_string(),
            payload_json: payload.to_string(),
            created_at: Utc::now().to_rfc3339(),
            attempts: 0,
            last_error: None,
        })
    }

    fn prune_session_caches(&self, pid: &str, ns: &str, session_id: &str) {
        let prefix = format!("{}:", session_id);
        self.md_caches
            .lock()
            .retain(|(p, k), _| !(p == pid && k.starts_with(&prefix)));
        self.terminals
            .lock()
            .remove(&(pid.to_string(), session_id.to_string()));
        self.pending_optimistic
            .lock()
            .remove(&(ns.to_string(), session_id.to_string()));
        self.live_reasoning_streams
            .lock()
            .remove(&(ns.to_string(), session_id.to_string()));
    }

    fn prune_profile_caches(&self, pid: &str, ns: &str) {
        self.md_caches.lock().retain(|(p, _), _| p != pid);
        self.terminals.lock().retain(|(p, _), _| p != pid);
        self.surface_ws_terminals.lock().retain(|(p, _), h| {
            if p == pid {
                h.abort();
                false
            } else {
                true
            }
        });
        self.pending_optimistic.lock().retain(|(n, _), _| n != ns);
        self.live_reasoning_streams.lock().retain(|(n, _), _| n != ns);
        self.transport.clear_profile_etags(pid);
    }

    fn is_browser_surface_target(&self, ns: &str, target_id: &str) -> bool {
        if target_id.starts_with("browser_") {
            return true;
        }
        if ns.is_empty() {
            return false;
        }
        self.store
            .list_surfaces(ns)
            .map(|surfs| surfs.iter().any(|s| s.id == target_id && s.kind == "browser"))
            .unwrap_or(false)
    }

    fn is_standalone_terminal_target(&self, ns: &str, target_id: &str) -> bool {
        if target_id.starts_with("term_") {
            return true;
        }
        if ns.is_empty() {
            return false;
        }
        self.store
            .list_surfaces(ns)
            .map(|surfs| surfs.iter().any(|s| s.id == target_id && s.kind == "terminal"))
            .unwrap_or(false)
    }

    fn close_surface_terminal_ws(&self, pid: &str, surface_id: &str) {
        if let Some(h) = self
            .surface_ws_terminals
            .lock()
            .remove(&(pid.to_string(), surface_id.to_string()))
        {
            h.abort();
        }
    }

    fn ensure_surface_terminal_ws(
        &self,
        pid: &str,
        profile: &ServerProfile,
        surface_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<tokio::sync::mpsc::UnboundedSender<SurfaceWsOutbound>> {
        let key = (pid.to_string(), surface_id.to_string());
        let tok_hash = sha256_hex(profile.access_token.as_bytes());
        {
            let map = self.surface_ws_terminals.lock();
            if let Some(h) = map.get(&key) {
                if h.alive.load(Ordering::Acquire)
                    && h.server_url == profile.server_url
                    && h.token_hash == tok_hash
                    && !h.tx.is_closed()
                {
                    return Ok(h.tx.clone());
                }
            }
        }
        let (connect_host, port, host_header, base_path) = parse_ws_authority(&profile.server_url)?;
        let sid_enc = encode_path_segment(surface_id);
        let cols_clamped = cols.clamp(20, 400);
        let rows_clamped = rows.clamp(6, 160);
        let surface_target = format!(
            "{base_path}/api/surfaces/{sid_enc}/terminal/ws?columns={cols_clamped}&rows={rows_clamped}"
        );
        let fallback_target = format!(
            "{base_path}/api/sessions/{sid_enc}/terminal/ws?columns={cols_clamped}&rows={rows_clamped}"
        );

        let (stream, leftover) = self.rt.block_on(async {
            let (status, maybe) = ws_connect_once(
                &connect_host,
                port,
                &host_header,
                &surface_target,
                &profile.access_token,
            )
            .await?;
            if let Some(conn) = maybe {
                return Ok(conn);
            }
            if status == 404 {
                let (fb_status, fb_maybe) = ws_connect_once(
                    &connect_host,
                    port,
                    &host_header,
                    &fallback_target,
                    &profile.access_token,
                )
                .await?;
                if let Some(conn) = fb_maybe {
                    return Ok(conn);
                }
                anyhow::bail!(
                    "standalone terminal websocket rejected: HTTP {} (fallback HTTP {})",
                    status,
                    fb_status
                );
            }
            anyhow::bail!("standalone terminal websocket rejected: HTTP {}", status);
        })?;

        let (read_half, mut write_half) = stream.into_split();
        let mut ws_reader = WsReader::new(read_half, leftover);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SurfaceWsOutbound>();
        let alive = Arc::new(AtomicBool::new(true));

        let alive_r = Arc::clone(&alive);
        let tx_pong = tx.clone();
        let terminals_r = Arc::clone(&self.terminals);
        let revision_r = Arc::clone(&self.revision);
        let pid_r = pid.to_string();
        let sid_r = surface_id.to_string();
        let reader_task = self.rt.spawn(async move {
            while let Ok(Some(msg)) = ws_reader.read_message().await {
                match msg {
                    WsIncoming::Binary(bytes) => {
                        if !bytes.is_empty() {
                            let mut terms = terminals_r.lock();
                            let vt = terms
                                .entry((pid_r.clone(), sid_r.clone()))
                                .or_insert_with(|| {
                                    VirtualTerminal::new(sid_r.clone(), cols_clamped, rows_clamped)
                                });
                            vt.process_bytes(&bytes);
                            drop(terms);
                            revision_r.fetch_add(1, Ordering::AcqRel);
                        }
                    }
                    WsIncoming::Text => {}
                    WsIncoming::Ping(payload) => {
                        let _ = tx_pong.send(SurfaceWsOutbound::Pong(payload));
                    }
                    WsIncoming::Close => break,
                }
            }
            alive_r.store(false, Ordering::Release);
        });

        let alive_w = Arc::clone(&alive);
        let writer_task = self.rt.spawn(async move {
            while let Some(cmd) = rx.recv().await {
                let res = match cmd {
                    SurfaceWsOutbound::Input(bytes) => {
                        ws_write_frame(&mut write_half, 0x2, &bytes).await
                    }
                    SurfaceWsOutbound::Resize { cols, rows } => {
                        let body = serde_json::json!({
                            "type": "resize",
                            "columns": cols.clamp(20, 400),
                            "rows": rows.clamp(6, 160),
                        })
                        .to_string();
                        ws_write_frame(&mut write_half, 0x1, body.as_bytes()).await
                    }
                    SurfaceWsOutbound::Pong(payload) => {
                        ws_write_frame(&mut write_half, 0xA, &payload).await
                    }
                };
                if res.is_err() {
                    break;
                }
            }
            alive_w.store(false, Ordering::Release);
        });

        let handle = SurfaceTerminalWsHandle {
            server_url: profile.server_url.clone(),
            token_hash: tok_hash,
            tx: tx.clone(),
            alive,
            tasks: [reader_task, writer_task],
        };
        if let Some(old) = self.surface_ws_terminals.lock().insert(key, handle) {
            old.abort();
        }
        Ok(tx)
    }

    fn clear_namespace_if_unshared(&self, ns: &str, exclude_profile_id: &str) -> Result<()> {
        if ns.is_empty() {
            return Ok(());
        }
        let shared = self
            .store
            .list_profiles()?
            .into_iter()
            .any(|p| p.id != exclude_profile_id && cache_namespace_for_profile(&p) == ns);
        if !shared {
            self.store.delete_profile(ns)?;
        }
        Ok(())
    }

    fn add_pending_optimistic(
        &self,
        ns: &str,
        session_id: &str,
        client_request_id: String,
        event: Event,
    ) {
        let mut map = self.pending_optimistic.lock();
        map.entry((ns.to_string(), session_id.to_string()))
            .or_default()
            .push(PendingOptimisticEvent {
                client_request_id,
                event,
            });
    }

    fn remove_pending_optimistic_by_req(&self, ns: &str, client_request_id: &str) {
        let mut map = self.pending_optimistic.lock();
        for ((entry_ns, _), list) in map.iter_mut() {
            if entry_ns == ns {
                list.retain(|item| item.client_request_id != client_request_id);
            }
        }
        map.retain(|_, list| !list.is_empty());
    }

    fn update_live_reasoning_stream(&self, ns: &str, session_id: &str, snap: Option<Event>) {
        let key = (ns.to_string(), session_id.to_string());
        let has_items = snap
            .as_ref()
            .and_then(|ev| ev.extra.get("items").and_then(|v| v.as_array()))
            .is_some_and(|arr| !arr.is_empty());
        let mut streams = self.live_reasoning_streams.lock();
        if let Some(ev) = snap.filter(|_| has_items) {
            streams.insert(key, ev);
        } else {
            streams.remove(&key);
        }
    }

    fn merge_optimistic_events(
        &self,
        ns: &str,
        session_id: &str,
        mut events: Vec<Event>,
        session_running: bool,
    ) -> Vec<Event> {
        let pending = self
            .pending_optimistic
            .lock()
            .get(&(ns.to_string(), session_id.to_string()))
            .cloned();
        if let Some(items) = pending {
            let mut next_seq = events.iter().map(|e| e.seq).max().unwrap_or(0);
            for item in items {
                next_seq += 1;
                let mut ev = item.event;
                ev.seq = next_seq;
                events.push(ev);
            }
        }
        if session_running {
            if let Some(snap) = self
                .live_reasoning_streams
                .lock()
                .get(&(ns.to_string(), session_id.to_string()))
                .cloned()
            {
                events.push(snap);
            }
        }
        events
    }

    fn dispatch_inner(&self, cmd: EngineCommand) -> Result<serde_json::Value> {
        match cmd {
            EngineCommand::UpsertProfile { profile } => {
                let existing = self
                    .store
                    .list_profiles()?
                    .into_iter()
                    .find(|p| p.id == profile.id);
                let is_active = self.active_profile_id() == profile.id;
                let endpoint_or_identity_changed = existing
                    .as_ref()
                    .map(|old| {
                        old.server_url != profile.server_url
                            || old.quic_addr != profile.quic_addr
                            || old.server_identity != profile.server_identity
                    })
                    .unwrap_or(false);

                if is_active && endpoint_or_identity_changed {
                    let old_ns = existing
                        .as_ref()
                        .map(cache_namespace_for_profile)
                        .unwrap_or_else(|| profile.id.clone());
                    let new_ns = cache_namespace_for_profile(&profile);
                    self.prune_profile_caches(&profile.id, &old_ns);
                    self.clear_namespace_if_unshared(&old_ns, &profile.id)?;
                    self.store.upsert_profile(&profile)?;
                    self.store.set_profile_lsn(&profile.id, 0)?;
                    let _ = self.store.delete_pref(&profile.id, "server_instance_id");
                    let folder_order: Vec<String> = self
                        .store
                        .get_pref(&new_ns, "folder_order")?
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or_default();
                    let cached_catalog: Option<RuntimeCatalogSnapshot> = self
                        .store
                        .get_pref(&new_ns, "runtime_catalog")?
                        .and_then(|s| serde_json::from_str(&s).ok());
                    let mut st = self.state.lock();
                    st.scope.profile_generation += 1;
                    st.scope.switch_epoch += 1;
                    st.active_session_id = None;
                    st.secondary_session_id = None;
                    st.active_terminal_id = None;
                    st.health = None;
                    st.runtime_catalog = cached_catalog;
                    st.server_instance_id = None;
                    st.folder_order = folder_order;
                    st.last_error = None;
                    st.connection_state = ConnectionState::Cached;
                    st.quic_failures = 0;
                    st.quic_backoff_until = None;
                } else {
                    self.store.upsert_profile(&profile)?;
                    // If no profile was active (e.g. after deleting last profile), select the new one.
                    if self.active_profile_id().is_empty() {
                        let new_ns = cache_namespace_for_profile(&profile);
                        let folder_order: Vec<String> = self
                            .store
                            .get_pref(&new_ns, "folder_order")?
                            .and_then(|s| serde_json::from_str(&s).ok())
                            .unwrap_or_default();
                        let mut st = self.state.lock();
                        st.scope.profile_id = profile.id.clone();
                        st.scope.profile_generation += 1;
                        st.scope.switch_epoch += 1;
                        st.folder_order = folder_order;
                        st.connection_state = ConnectionState::Cached;
                    }
                }
                self.bump();
                let mut redacted = profile;
                redacted.access_token = String::new();
                Ok(serde_json::to_value(redacted)?)
            }
            EngineCommand::DeleteProfile { profile_id } => {
                let deleted_prof = self
                    .store
                    .list_profiles()?
                    .into_iter()
                    .find(|p| p.id == profile_id);
                let old_ns = deleted_prof
                    .as_ref()
                    .map(cache_namespace_for_profile)
                    .unwrap_or_else(|| profile_id.clone());

                self.prune_profile_caches(&profile_id, &old_ns);
                self.store.delete_profile(&profile_id)?;
                if old_ns != profile_id {
                    self.clear_namespace_if_unshared(&old_ns, &profile_id)?;
                }

                let remaining = self.store.list_profiles()?;
                let next_prof = remaining.first().cloned();
                let (next_pid, next_folder_order, next_sess, next_catalog, next_instance_id) =
                    if let Some(ref p) = next_prof {
                        let nns = cache_namespace_for_profile(p);
                        let fo: Vec<String> = self
                            .store
                            .get_pref(&nns, "folder_order")?
                            .and_then(|s| serde_json::from_str(&s).ok())
                            .unwrap_or_default();
                        let fs = self
                            .store
                            .list_sessions(&nns)?
                            .into_iter()
                            .find(|s| !s.archived)
                            .map(|s| s.id);
                        let cat: Option<RuntimeCatalogSnapshot> = self
                            .store
                            .get_pref(&nns, "runtime_catalog")?
                            .and_then(|s| serde_json::from_str(&s).ok());
                        let inst = self.store.get_pref(&p.id, "server_instance_id")?;
                        (p.id.clone(), fo, fs, cat, inst)
                    } else {
                        (String::new(), Vec::new(), None, None, None)
                    };

                {
                    let mut st = self.state.lock();
                    if st.scope.profile_id == profile_id {
                        st.scope.profile_id = next_pid;
                        st.scope.profile_generation += 1;
                        st.scope.switch_epoch += 1;
                        st.active_session_id = next_sess;
                        st.secondary_session_id = None;
                        st.active_terminal_id = None;
                        st.health = None;
                        st.runtime_catalog = next_catalog;
                        st.server_instance_id = next_instance_id;
                        st.folder_order = next_folder_order;
                        st.last_error = None;
                        st.connection_state = ConnectionState::Cached;
                        st.quic_failures = 0;
                        st.quic_backoff_until = None;
                    }
                }
                self.bump();
                Ok(serde_json::json!({ "deleted": profile_id }))
            }
            EngineCommand::SelectProfile { profile_id } => {
                let target = self
                    .store
                    .list_profiles()?
                    .into_iter()
                    .find(|p| p.id == profile_id)
                    .ok_or_else(|| anyhow!("profile not found: {}", profile_id))?;
                let ns = cache_namespace_for_profile(&target);
                let folder_order: Vec<String> = self
                    .store
                    .get_pref(&ns, "folder_order")?
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let cached_catalog: Option<RuntimeCatalogSnapshot> = self
                    .store
                    .get_pref(&ns, "runtime_catalog")?
                    .and_then(|s| serde_json::from_str(&s).ok());
                let saved_instance_id = self.store.get_pref(&profile_id, "server_instance_id")?;
                let first_sess = self
                    .store
                    .list_sessions(&ns)?
                    .into_iter()
                    .find(|s| !s.archived)
                    .map(|s| s.id);
                {
                    let mut st = self.state.lock();
                    st.scope.profile_id = profile_id.clone();
                    st.scope.profile_generation += 1;
                    st.scope.switch_epoch += 1;
                    st.active_session_id = first_sess;
                    st.secondary_session_id = None;
                    st.active_terminal_id = None;
                    st.folder_order = folder_order;
                    st.health = None;
                    st.runtime_catalog = cached_catalog;
                    st.server_instance_id = saved_instance_id;
                    st.last_error = None;
                    st.connection_state = ConnectionState::Cached;
                    st.quic_failures = 0;
                    st.quic_backoff_until = None;
                }
                self.bump();
                Ok(serde_json::json!({ "profile_id": profile_id }))
            }
            EngineCommand::SelectSession {
                session_id,
                secondary_pane,
            } => {
                let ns = self.active_cache_namespace()?;
                if let Some(ref sid) = session_id {
                    if let Some(mut sess) = self.store.get_session(&ns, sid)? {
                        mark_session_read(&mut sess);
                        self.store.upsert_session(&ns, &sess)?;
                    }
                }
                let (fence, is_online) = {
                    let mut st = self.state.lock();
                    if secondary_pane {
                        st.secondary_session_id = session_id.clone();
                    } else {
                        st.active_session_id = session_id.clone();
                        st.active_terminal_id = None;
                    }
                    (st.scope.clone(), st.connection_state == ConnectionState::Online)
                };
                if is_online {
                    if let (Some(ref sid), Ok((_, _, Some(profile)))) =
                        (&session_id, self.active_profile_and_ns())
                    {
                        let after = self.store.max_local_event_seq(&ns, sid).unwrap_or(0);
                        let need_fetch = self
                            .store
                            .get_session(&ns, sid)
                            .ok()
                            .flatten()
                            .map(|s| s.latest_event_seq > after || after == 0 || s.running)
                            .unwrap_or(true);
                        if need_fetch {
                            if let Ok((mut evs, reasoning_snap)) = self.rt.block_on(
                                self.transport.fetch_session_events_with_reasoning_legacy(
                                    &profile, sid, after, 200,
                                ),
                            ) {
                                if fence.matches(&self.state.lock().scope) {
                                    self.update_live_reasoning_stream(&ns, sid, reasoning_snap);
                                    if !evs.is_empty() {
                                        let threshold = self
                                            .transport
                                            .bw
                                            .lock()
                                            .skeleton_threshold_bytes()
                                            as usize;
                                        for ev in &mut evs {
                                            if let Some((_sha, blob)) =
                                                compact_event_for_bandwidth(ev, threshold)
                                            {
                                                let _ =
                                                    self.store.put_blob(&blob, Some("text/plain"));
                                            }
                                        }
                                        let _ = self.store.upsert_events(&ns, &evs);
                                    }
                                }
                            }
                        }
                    }
                }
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
                let ns = self.active_cache_namespace()?;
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
                self.store.upsert_session(&ns, &sess)?;
                self.enqueue_action(&ns, &id, "create_session", serde_json::to_value(&sess)?)?;
                {
                    let mut st = self.state.lock();
                    st.active_session_id = Some(id);
                    st.active_terminal_id = None;
                }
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
                let ns = self.active_cache_namespace()?;
                let mut sess = self
                    .store
                    .get_session(&ns, &session_id)?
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
                    sess.cwd = if c.trim().is_empty() {
                        None
                    } else {
                        Some(c.clone())
                    };
                    patch_map.insert("cwd".into(), serde_json::json!(c));
                }
                if let Some(sp) = system_prompt {
                    sess.system_prompt = if sp.is_empty() {
                        None
                    } else {
                        Some(sp.clone())
                    };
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
                sess.updated_at = Some(now);
                self.store.upsert_session(&ns, &sess)?;
                if !patch_map.is_empty() {
                    self.enqueue_action(
                        &ns,
                        &session_id,
                        "patch_session",
                        serde_json::Value::Object(patch_map),
                    )?;
                }
                self.bump();
                Ok(serde_json::to_value(sess)?)
            }
            EngineCommand::DeleteSession { session_id } => {
                let (pid, ns, _) = self.active_profile_and_ns()?;
                if ns.is_empty() {
                    anyhow::bail!("no active profile selected");
                }
                self.store.delete_session(&ns, &session_id)?;
                self.prune_session_caches(&pid, &ns, &session_id);
                self.enqueue_action(&ns, &session_id, "delete_session", serde_json::json!({}))?;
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
                chat_references,
            } => {
                let ns = self.active_cache_namespace()?;
                let mut sess = self
                    .store
                    .get_session(&ns, &session_id)?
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
                    let mut turns = self.store.list_queued_turns(&ns, &session_id)?;
                    let qt = QueuedTurn {
                        id: format!("q_{}", &Uuid::new_v4().simple().to_string()[..12]),
                        session_id: session_id.clone(),
                        prompt: prompt.clone(),
                        file_ids: Vec::new(),
                        chat_references: chat_references.clone(),
                        team_references: Vec::new(),
                        position: turns.len() as i64,
                        mode: effective_mode.clone(),
                        created_at: now.clone(),
                        client_request_id: Some(req_id.clone()),
                        ..Default::default()
                    };
                    turns.push(qt);
                    self.store.replace_queued_turns(&ns, &session_id, &turns)?;
                } else {
                    // load-bearing: Keep optimistic `turn_started` strictly in memory (NEVER write
                    // synthetic positive-seq rows into `LocalStore.events`), so `max_local_event_seq()`
                    // is never poisoned and server-assigned `seq`s are never skipped on sync.
                    let run_id = format!("run_{}", &Uuid::new_v4().simple().to_string()[..12]);
                    let ev = Event {
                        seq: 0,
                        id: format!("opt_{}", Uuid::new_v4().simple()),
                        session_id: session_id.clone(),
                        event_type: "turn_started".into(),
                        ts: now.clone(),
                        run_id: Some(run_id),
                        backend: Some(sess.backend),
                        prompt: Some(prompt.clone()),
                        chat_references: chat_references.clone(),
                        ..Default::default()
                    };
                    self.add_pending_optimistic(&ns, &session_id, req_id.clone(), ev);
                    sess.backend_locked = true;
                    sess.running = true;
                    sess.updated_at = Some(now);
                    self.store.upsert_session(&ns, &sess)?;
                }

                // Clear draft and enqueue idempotent outbox item
                self.store
                    .set_pref(&ns, &format!("draft:{}", session_id), "")?;
                let mut payload = serde_json::json!({
                    "prompt": prompt,
                    "mode": effective_mode,
                    "client_request_id": req_id
                });
                if !chat_references.is_empty() {
                    payload["chat_references"] = serde_json::to_value(&chat_references)?;
                }
                self.enqueue_action_with_id(
                    req_id.clone(),
                    &ns,
                    &session_id,
                    "send_turn",
                    payload,
                )?;
                self.bump();
                Ok(serde_json::json!({ "client_request_id": req_id, "mode": effective_mode }))
            }
            EngineCommand::ReorderQueue {
                session_id,
                queued_id,
                new_index,
            } => {
                let ns = self.active_cache_namespace()?;
                let mut turns = self.store.list_queued_turns(&ns, &session_id)?;
                if !reorder_queued_turns(&mut turns, &queued_id, new_index) {
                    anyhow::bail!("queued item not found: {}", queued_id);
                }
                self.store.replace_queued_turns(&ns, &session_id, &turns)?;
                self.enqueue_action(
                    &ns,
                    &session_id,
                    "reorder_queue",
                    serde_json::json!({
                        "queued_id": queued_id,
                        "new_index": new_index,
                        "position": new_index
                    }),
                )?;
                self.bump();
                Ok(serde_json::to_value(turns)?)
            }
            EngineCommand::DeleteQueuedTurn {
                session_id,
                queued_id,
            } => {
                let ns = self.active_cache_namespace()?;
                let mut turns = self.store.list_queued_turns(&ns, &session_id)?;
                turns.retain(|t| t.id != queued_id);
                for (i, t) in turns.iter_mut().enumerate() {
                    t.position = i as i64;
                }
                self.store.replace_queued_turns(&ns, &session_id, &turns)?;
                self.enqueue_action(
                    &ns,
                    &session_id,
                    "delete_queued_turn",
                    serde_json::json!({ "queued_id": queued_id }),
                )?;
                self.bump();
                Ok(serde_json::to_value(turns)?)
            }
            EngineCommand::EditQueuedTurn {
                session_id,
                queued_id,
                prompt,
            } => {
                let ns = self.active_cache_namespace()?;
                let mut turns = self.store.list_queued_turns(&ns, &session_id)?;
                if let Some(t) = turns.iter_mut().find(|t| t.id == queued_id) {
                    t.prompt = prompt.clone();
                } else {
                    anyhow::bail!("queued item not found: {}", queued_id);
                }
                self.store.replace_queued_turns(&ns, &session_id, &turns)?;
                self.enqueue_action(
                    &ns,
                    &session_id,
                    "edit_queued_turn",
                    serde_json::json!({ "queued_id": queued_id, "prompt": prompt }),
                )?;
                self.bump();
                Ok(serde_json::to_value(turns)?)
            }
            EngineCommand::SteerQueuedTurn {
                session_id,
                queued_id,
            } => {
                let ns = self.active_cache_namespace()?;
                let mut turns = self.store.list_queued_turns(&ns, &session_id)?;
                let Some(pos) = turns.iter().position(|t| t.id == queued_id) else {
                    anyhow::bail!("queued item not found: {}", queued_id);
                };
                let chosen = turns.remove(pos);
                for (i, t) in turns.iter_mut().enumerate() {
                    t.position = i as i64;
                }
                self.store.replace_queued_turns(&ns, &session_id, &turns)?;
                let req_id = chosen
                    .client_request_id
                    .clone()
                    .unwrap_or_else(|| format!("req_{}", Uuid::new_v4().simple()));
                if let Some(mut sess) = self.store.get_session(&ns, &session_id)? {
                    let ev = Event {
                        seq: 0,
                        id: format!("opt_{}", Uuid::new_v4().simple()),
                        session_id: session_id.clone(),
                        event_type: "turn_started".into(),
                        ts: Utc::now().to_rfc3339(),
                        backend: Some(sess.backend),
                        prompt: Some(chosen.prompt.clone()),
                        ..Default::default()
                    };
                    self.add_pending_optimistic(&ns, &session_id, req_id.clone(), ev);
                    sess.running = true;
                    sess.updated_at = Some(Utc::now().to_rfc3339());
                    self.store.upsert_session(&ns, &sess)?;
                }
                self.enqueue_action_with_id(
                    req_id.clone(),
                    &ns,
                    &session_id,
                    "steer_queued_turn",
                    serde_json::json!({
                        "queued_id": queued_id,
                        "prompt": chosen.prompt,
                        "client_request_id": req_id
                    }),
                )?;
                self.bump();
                Ok(serde_json::json!({
                    "steered": queued_id,
                    "client_request_id": req_id
                }))
            }
            EngineCommand::StopSession { session_id } => {
                let ns = self.active_cache_namespace()?;
                let req_id = format!("req_{}", Uuid::new_v4().simple());
                if let Some(mut sess) = self.store.get_session(&ns, &session_id)? {
                    sess.running = false;
                    // Never poison `LocalStore.events` with synthetic positive-seq `turn_stopped`!
                    self.add_pending_optimistic(
                        &ns,
                        &session_id,
                        req_id.clone(),
                        Event {
                            seq: 0,
                            id: format!("opt_{}", Uuid::new_v4().simple()),
                            session_id: session_id.clone(),
                            event_type: "turn_stopped".into(),
                            ts: Utc::now().to_rfc3339(),
                            message: Some("Stopped by user".into()),
                            ..Default::default()
                        },
                    );
                    self.store.upsert_session(&ns, &sess)?;
                }
                self.enqueue_action_with_id(
                    req_id,
                    &ns,
                    &session_id,
                    "stop_session",
                    serde_json::json!({}),
                )?;
                self.bump();
                Ok(serde_json::json!({ "stopped": session_id }))
            }
            EngineCommand::RewindSession {
                session_id,
                through_seq,
            } => {
                let (pid, ns, _) = self.active_profile_and_ns()?;
                if ns.is_empty() {
                    anyhow::bail!("no active profile selected");
                }
                let deleted = self.store.apply_rewind(&ns, &session_id, through_seq)?;
                // Prune stale markdown AST caches & optimistic events for rewound session
                let prefix = format!("{}:", session_id);
                self.md_caches
                    .lock()
                    .retain(|(p, k), _| !(p == &pid && k.starts_with(&prefix)));
                self.pending_optimistic
                    .lock()
                    .remove(&(ns.clone(), session_id.clone()));
                self.enqueue_action(
                    &ns,
                    &session_id,
                    "rewind_session",
                    serde_json::json!({
                        "through_seq": through_seq,
                        "confirmed": true
                    }),
                )?;
                self.bump();
                Ok(serde_json::json!({ "deleted_events": deleted, "through_seq": through_seq }))
            }
            EngineCommand::ForkSession {
                source_session_id,
                through_seq,
                title,
            } => {
                let ns = self.active_cache_namespace()?;
                let src = self
                    .store
                    .get_session(&ns, &source_session_id)?
                    .ok_or_else(|| anyhow!("source session not found"))?;
                let mut forked = src.clone();
                forked.id = format!("sess_{}", &Uuid::new_v4().simple().to_string()[..16]);
                forked.parent_id = Some(source_session_id.clone());
                forked.title = title
                    .clone()
                    .unwrap_or_else(|| format!("{} (Fork)", src.title));
                forked.running = false;
                forked.created_at = Some(Utc::now().to_rfc3339());
                forked.updated_at = forked.created_at.clone();

                // Load full ascending history up to `through_seq` (no 2000-event tail truncation).
                let mut events =
                    self.store
                        .load_events_range_asc(&ns, &source_session_id, through_seq)?;
                for ev in &mut events {
                    ev.session_id = forked.id.clone();
                }
                forked.latest_event_seq = events.last().map(|e| e.seq).unwrap_or(0);
                self.store.upsert_session(&ns, &forked)?;
                self.store.upsert_events(&ns, &events)?;
                self.enqueue_action(
                    &ns,
                    &source_session_id,
                    "fork_session",
                    serde_json::json!({
                        "local_fork_id": forked.id,
                        "through_seq": through_seq,
                        "title": forked.title
                    }),
                )?;
                {
                    let mut st = self.state.lock();
                    st.active_session_id = Some(forked.id.clone());
                    st.active_terminal_id = None;
                }
                self.bump();
                Ok(serde_json::to_value(forked)?)
            }
            EngineCommand::MarkRead { session_id } => {
                let ns = self.active_cache_namespace()?;
                let mut last_read = 0i64;
                if let Some(mut sess) = self.store.get_session(&ns, &session_id)? {
                    mark_session_read(&mut sess);
                    last_read = sess.last_read_agent_event_seq;
                    self.store.upsert_session(&ns, &sess)?;
                }
                self.enqueue_action(
                    &ns,
                    &session_id,
                    "mark_read",
                    serde_json::json!({ "last_read_agent_event_seq": last_read }),
                )?;
                self.bump();
                Ok(serde_json::json!({ "read": session_id }))
            }
            EngineCommand::RaiseEmergency {
                session_id,
                message,
            } => {
                let ns = self.active_cache_namespace()?;
                let mut sess = self
                    .store
                    .get_session(&ns, &session_id)?
                    .ok_or_else(|| anyhow!("session not found"))?;
                // Canonical `/^emergency_[0-9a-f]{32}$/` alert ID format
                let alert = EmergencyAlert {
                    id: format!("emergency_{}", Uuid::new_v4().simple()),
                    status: "active".into(),
                    severity: "critical".into(),
                    message: message.clone(),
                    raised_at: Utc::now().to_rfc3339(),
                    source_run_id: None,
                    acknowledged_at: None,
                };
                sess.emergency_alert = Some(alert.clone());
                sess.unacknowledged_emergency_count =
                    sess.unacknowledged_emergency_count.saturating_add(1);
                self.store.upsert_session(&ns, &sess)?;
                self.enqueue_action(
                    &ns,
                    &session_id,
                    "raise_emergency",
                    serde_json::json!({
                        "alert_id": alert.id,
                        "message": message,
                        "severity": "critical"
                    }),
                )?;
                self.notifications.lock().push_back(serde_json::json!({
                    "kind": "emergency",
                    "session_id": session_id,
                    "alert_id": alert.id,
                    "message": message
                }));
                self.bump();
                Ok(serde_json::to_value(alert)?)
            }
            EngineCommand::AcknowledgeEmergency { session_id } => {
                let ns = self.active_cache_namespace()?;
                let mut expected_alert_id: Option<String> = None;
                if let Some(mut sess) = self.store.get_session(&ns, &session_id)? {
                    if let Some(ref mut em) = sess.emergency_alert {
                        expected_alert_id = Some(em.id.clone());
                        em.status = "acknowledged".into();
                        em.acknowledged_at = Some(Utc::now().to_rfc3339());
                    }
                    sess.unacknowledged_emergency_count = 0;
                    self.store.upsert_session(&ns, &sess)?;
                }
                self.enqueue_action(
                    &ns,
                    &session_id,
                    "acknowledge_emergency",
                    serde_json::json!({ "expected_alert_id": expected_alert_id }),
                )?;
                self.bump();
                Ok(serde_json::json!({ "acknowledged": session_id }))
            }
            EngineCommand::SetGoal {
                session_id,
                objective,
                token_budget,
                time_budget_seconds,
            } => {
                let ns = self.active_cache_namespace()?;
                let mut sess = self
                    .store
                    .get_session(&ns, &session_id)?
                    .ok_or_else(|| anyhow!("session not found"))?;
                if sess.backend == Backend::OpenCode {
                    anyhow::bail!("goals are not supported for backend 'opencode'");
                }
                let clean_obj = objective.trim().to_string();
                if clean_obj.is_empty() {
                    anyhow::bail!("goal objective must not be blank");
                }
                if matches!(
                    sess.backend,
                    Backend::Claude | Backend::Gemini | Backend::Cursor
                ) && clean_obj.eq_ignore_ascii_case("clear")
                {
                    anyhow::bail!("enter a non-'clear' goal objective");
                }
                let goal = GoalState {
                    backend: sess.backend,
                    objective: clean_obj.clone(),
                    status: "active".into(),
                    token_budget,
                    tokens_used: 0,
                    time_budget_seconds,
                    time_used_seconds: 0,
                    iterations: 0,
                    updated_at: Some(Utc::now().to_rfc3339()),
                };
                sess.goal = Some(goal.clone());
                self.store.upsert_session(&ns, &sess)?;
                self.enqueue_action(
                    &ns,
                    &session_id,
                    "set_goal",
                    serde_json::json!({
                        "backend": sess.backend.as_str(),
                        "objective": clean_obj,
                        "token_budget": token_budget,
                        "time_budget_seconds": time_budget_seconds
                    }),
                )?;
                self.bump();
                Ok(serde_json::to_value(goal)?)
            }
            EngineCommand::ClearGoal { session_id } => {
                let ns = self.active_cache_namespace()?;
                let mut backend_str = "codex".to_string();
                if let Some(mut sess) = self.store.get_session(&ns, &session_id)? {
                    if sess.backend == Backend::OpenCode {
                        anyhow::bail!("goals are not supported for backend 'opencode'");
                    }
                    backend_str = sess.backend.as_str().to_string();
                    if let Some(ref mut g) = sess.goal {
                        g.status = "cleared".into();
                        g.updated_at = Some(Utc::now().to_rfc3339());
                    }
                    self.store.upsert_session(&ns, &sess)?;
                }
                self.enqueue_action(
                    &ns,
                    &session_id,
                    "clear_goal",
                    serde_json::json!({ "backend": backend_str }),
                )?;
                self.bump();
                Ok(serde_json::json!({ "cleared": session_id }))
            }
            EngineCommand::AddPin {
                session_id,
                event_seq,
                label,
            } => {
                let ns = self.active_cache_namespace()?;
                let resolved_event_id = self
                    .store
                    .load_events_by_seqs(&ns, &session_id, &[event_seq])?
                    .into_iter()
                    .find(|e| e.seq == event_seq && !e.id.trim().is_empty())
                    .map(|e| e.id.trim().to_string())
                    .ok_or_else(|| {
                        anyhow!(
                            "cannot pin event seq {}: no synced event_id found in local store",
                            event_seq
                        )
                    })?;
                let collapsed_title: String =
                    label.split_whitespace().collect::<Vec<_>>().join(" ");
                let title = if collapsed_title.is_empty() {
                    "Pinned message".to_string()
                } else {
                    collapsed_title
                };
                let now_ms = Utc::now().timestamp_millis().max(0);
                let pin_id = format!("message:{}", resolved_event_id);
                let pin = PinnedItem {
                    id: pin_id.clone(),
                    session_id: session_id.clone(),
                    kind: Some("message".into()),
                    event_id: Some(resolved_event_id.clone()),
                    event_seq,
                    title: Some(title.clone()),
                    label: String::new(),
                    created_at: now_ms.to_string(),
                    ..Default::default()
                };
                self.store.upsert_pin(&ns, &pin)?;
                self.enqueue_action(
                    &ns,
                    &session_id,
                    "add_pin",
                    serde_json::json!({
                        "id": pin_id,
                        "sessionId": session_id,
                        "kind": "message",
                        "eventId": resolved_event_id,
                        "title": title,
                        "createdAt": now_ms,
                    }),
                )?;
                self.bump();
                Ok(serde_json::to_value(pin)?)
            }
            EngineCommand::RemovePin { session_id, pin_id } => {
                let ns = self.active_cache_namespace()?;
                self.store.delete_pin(&ns, &session_id, &pin_id)?;
                self.enqueue_action(
                    &ns,
                    &session_id,
                    "remove_pin",
                    serde_json::json!({ "pin_id": pin_id }),
                )?;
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
                let ns = self.active_cache_namespace()?;
                let now = Utc::now().to_rfc3339();
                let job = Job {
                    id: format!("job_{}", &Uuid::new_v4().simple().to_string()[..10]),
                    session_id: session_id.clone(),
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
                self.store.upsert_job(&ns, &job)?;
                self.enqueue_action(&ns, &session_id, "create_job", serde_json::to_value(&job)?)?;
                self.bump();
                Ok(serde_json::to_value(job)?)
            }
            EngineCommand::DeleteJob { job_id } => {
                let ns = self.active_cache_namespace()?;
                self.store.delete_job(&ns, &job_id)?;
                self.enqueue_action(
                    &ns,
                    "",
                    "delete_job",
                    serde_json::json!({ "job_id": job_id }),
                )?;
                self.bump();
                Ok(serde_json::json!({ "deleted": job_id }))
            }
            EngineCommand::ToggleJob { job_id, enabled } => {
                let ns = self.active_cache_namespace()?;
                let jobs = self.store.list_jobs(&ns)?;
                let mut job = jobs
                    .into_iter()
                    .find(|j| j.id == job_id)
                    .ok_or_else(|| anyhow!("job not found: {}", job_id))?;
                job.enabled = enabled;
                job.updated_at = Some(Utc::now().to_rfc3339());
                self.store.upsert_job(&ns, &job)?;
                self.enqueue_action(
                    &ns,
                    &job.session_id,
                    "toggle_job",
                    serde_json::json!({ "job_id": job_id, "enabled": enabled }),
                )?;
                self.bump();
                Ok(serde_json::to_value(job)?)
            }
            EngineCommand::CreateFolder { name } => {
                let clean = name.trim().to_string();
                if clean.is_empty() {
                    anyhow::bail!("folder name cannot be empty");
                }
                let ns = self.active_cache_namespace()?;
                let mut order = self.state.lock().folder_order.clone();
                if !order.iter().any(|f| f == &clean) {
                    order.push(clean.clone());
                    self.store
                        .set_pref(&ns, "folder_order", &serde_json::to_string(&order)?)?;
                    self.state.lock().folder_order = order.clone();
                    self.enqueue_action(
                        &ns,
                        "",
                        "create_folder",
                        serde_json::json!({ "name": clean, "order": order }),
                    )?;
                    self.bump();
                }
                Ok(serde_json::json!({ "folder": clean, "folder_order": order }))
            }
            EngineCommand::RenameFolder { old_name, new_name } => {
                let clean_new = new_name.trim().to_string();
                if clean_new.is_empty() {
                    anyhow::bail!("new folder name cannot be empty");
                }
                let ns = self.active_cache_namespace()?;
                let sessions = self.store.list_sessions(&ns)?;
                let mut renamed_sessions: Vec<(String, String)> = Vec::new();
                for mut s in sessions {
                    if let Some(ref f) = s.folder {
                        if f == &old_name {
                            s.folder = Some(clean_new.clone());
                            self.store.upsert_session(&ns, &s)?;
                            renamed_sessions.push((s.id.clone(), clean_new.clone()));
                        } else if let Some(rest) = f.strip_prefix(&format!("{}/", old_name)) {
                            let updated = format!("{}/{}", clean_new, rest);
                            s.folder = Some(updated.clone());
                            self.store.upsert_session(&ns, &s)?;
                            renamed_sessions.push((s.id.clone(), updated));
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
                    .set_pref(&ns, "folder_order", &serde_json::to_string(&order)?)?;
                self.state.lock().folder_order = order.clone();
                self.enqueue_action(
                    &ns,
                    "",
                    "rename_folder",
                    serde_json::json!({
                        "old_name": old_name,
                        "new_name": clean_new,
                        "order": order,
                        "renamed_sessions": renamed_sessions
                    }),
                )?;
                self.bump();
                Ok(serde_json::json!({ "renamed_sessions": renamed_sessions.len() }))
            }
            EngineCommand::HandoverSession {
                source_session_id,
                target_session_id,
                archive_source,
            } => {
                let ns = self.active_cache_namespace()?;
                let mut src = self
                    .store
                    .get_session(&ns, &source_session_id)?
                    .ok_or_else(|| anyhow!("source session not found"))?;
                let tgt = self
                    .store
                    .get_session(&ns, &target_session_id)?
                    .ok_or_else(|| anyhow!("target session not found"))?;
                let now = Utc::now().to_rfc3339();
                let handoff_id = format!("ho_{}", &Uuid::new_v4().simple().to_string()[..10]);
                let req_id = format!("req_{}", Uuid::new_v4().simple());

                // Hold optimistic handover events strictly in memory (never poison `LocalStore.events`).
                let out_ev = Event {
                    seq: 0,
                    id: format!("opt_{}", Uuid::new_v4().simple()),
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
                self.add_pending_optimistic(&ns, &src.id, req_id.clone(), out_ev);
                self.store.upsert_session(&ns, &src)?;

                let in_ev = Event {
                    seq: 0,
                    id: format!("opt_{}", Uuid::new_v4().simple()),
                    session_id: tgt.id.clone(),
                    event_type: "cross_chat_incoming".into(),
                    ts: now,
                    source_session_id: Some(src.id.clone()),
                    source_title: Some(src.title.clone()),
                    handoff_id: Some(handoff_id.clone()),
                    handoff_status: Some("received".into()),
                    text: Some(format!("Received handover from @{}", src.title)),
                    ..Default::default()
                };
                self.add_pending_optimistic(&ns, &tgt.id, req_id.clone(), in_ev);

                self.enqueue_action_with_id(
                    req_id,
                    &ns,
                    &source_session_id,
                    "handover_session",
                    serde_json::json!({
                        "source_session_id": source_session_id,
                        "target_session_id": target_session_id,
                        "archive_source": archive_source,
                        "handoff_id": handoff_id
                    }),
                )?;
                self.bump();
                Ok(serde_json::json!({ "handoff_id": handoff_id }))
            }
            EngineCommand::UpsertFile { file } => {
                let ns = self.active_cache_namespace()?;
                self.store.upsert_file(&ns, &file)?;
                self.enqueue_action(
                    &ns,
                    &file.session_id,
                    "upsert_file",
                    serde_json::to_value(&file)?,
                )?;
                self.bump();
                Ok(serde_json::to_value(file)?)
            }
            EngineCommand::DeleteFile {
                session_id,
                file_id,
            } => {
                let ns = self.active_cache_namespace()?;
                self.store.delete_file(&ns, &session_id, &file_id)?;
                self.enqueue_action(
                    &ns,
                    &session_id,
                    "delete_file",
                    serde_json::json!({ "file_id": file_id }),
                )?;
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
                let ns = self.active_cache_namespace()?;
                let now = Utc::now().to_rfc3339();
                let prefix = if kind == "terminal" { "term_" } else { "browser_" };
                let surface = Surface {
                    id: format!("{}{}", prefix, &Uuid::new_v4().simple().to_string()[..10]),
                    kind,
                    name,
                    folder,
                    cwd,
                    url,
                    page_title: None,
                    created_at: now.clone(),
                    updated_at: now,
                };
                self.store.upsert_surface(&ns, &surface)?;
                self.enqueue_action(&ns, "", "create_surface", serde_json::to_value(&surface)?)?;
                self.bump();
                Ok(serde_json::to_value(surface)?)
            }
            EngineCommand::DeleteSurface { surface_id } => {
                let (pid, ns, _) = self.active_profile_and_ns()?;
                if ns.is_empty() {
                    anyhow::bail!("no active profile selected");
                }
                self.close_surface_terminal_ws(&pid, &surface_id);
                self.terminals.lock().remove(&(pid, surface_id.clone()));
                {
                    let mut st = self.state.lock();
                    if st.active_terminal_id.as_deref() == Some(surface_id.as_str()) {
                        st.active_terminal_id = None;
                    }
                }
                self.store.delete_surface(&ns, &surface_id)?;
                self.enqueue_action(
                    &ns,
                    "",
                    "delete_surface",
                    serde_json::json!({ "surface_id": surface_id }),
                )?;
                self.bump();
                Ok(serde_json::json!({ "deleted": surface_id }))
            }
            EngineCommand::CreateGroupChat { title, session_ids } => {
                let (_pid, ns, prof) = self.active_profile_and_ns()?;
                if ns.is_empty() {
                    anyhow::bail!("no active profile selected");
                }
                let server_identity = prof
                    .as_ref()
                    .and_then(|p| p.server_identity.clone())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| ns.strip_prefix("srv:").unwrap_or(&ns).to_string());
                let now = Utc::now().to_rfc3339();
                let mut members = Vec::new();
                for sid in &session_ids {
                    let s_title = self
                        .store
                        .get_session(&ns, sid)?
                        .map(|s| s.title)
                        .unwrap_or_else(|| sid.clone());
                    members.push(agentsdock_proto::GroupChatMember {
                        server_id: server_identity.clone(),
                        session_id: sid.clone(),
                        title: s_title,
                    });
                }
                let wire_members: Vec<serde_json::Value> = members
                    .iter()
                    .map(|m| {
                        serde_json::json!({
                            "server_id": m.server_id,
                            "server_identity": m.server_id,
                            "session_id": m.session_id,
                            "title": m.title
                        })
                    })
                    .collect();
                let gc = GroupChat {
                    id: format!("grp_{}", &Uuid::new_v4().simple().to_string()[..10]),
                    title: title.clone(),
                    members,
                    created_at: now.clone(),
                    updated_at: now,
                    latest_seq: 0,
                };
                self.store.upsert_group_chat(&ns, &gc)?;
                self.enqueue_action(
                    &ns,
                    "",
                    "create_group_chat",
                    serde_json::json!({
                        "id": gc.id,
                        "title": title,
                        "session_ids": session_ids,
                        "members": wire_members
                    }),
                )?;
                self.bump();
                Ok(serde_json::to_value(gc)?)
            }
            EngineCommand::CreateSideChat {
                parent_session_id,
                question,
                anchor_event_seq,
                canvas_id,
            } => {
                let ns = self.active_cache_namespace()?;
                if question.trim().is_empty() {
                    anyhow::bail!("side chat question must not be blank");
                }
                let thread = SideChatThread {
                    id: format!("side_{}", &Uuid::new_v4().simple().to_string()[..10]),
                    parent_session_id: parent_session_id.clone(),
                    anchor_event_seq,
                    canvas_id: canvas_id.clone(),
                    question: question.clone(),
                    answer: None,
                    status: "running".into(),
                    created_at: Utc::now().to_rfc3339(),
                };
                self.store.upsert_side_chat(&ns, &thread)?;
                self.enqueue_action(
                    &ns,
                    &parent_session_id,
                    "create_side_chat",
                    serde_json::json!({
                        "request_id": Uuid::new_v4().to_string(),
                        "question": question,
                        "side_chat_id": thread.id,
                    }),
                )?;
                self.bump();
                Ok(serde_json::to_value(thread)?)
            }
            EngineCommand::SetFolderOrder { order } => {
                let ns = self.active_cache_namespace()?;
                self.store
                    .set_pref(&ns, "folder_order", &serde_json::to_string(&order)?)?;
                self.state.lock().folder_order = order.clone();
                self.enqueue_action(
                    &ns,
                    "",
                    "set_folder_order",
                    serde_json::json!({ "order": order }),
                )?;
                self.bump();
                Ok(serde_json::to_value(order)?)
            }
            EngineCommand::SearchHistory {
                query,
                session_id,
                limit,
            } => {
                let ns = self.active_cache_namespace()?;
                let cap = limit.unwrap_or(50);
                let mut hits: Vec<SearchHit> =
                    self.store
                        .search_fts(&ns, &query, session_id.as_deref(), cap)?;
                // Also match against in-memory pending optimistic events (which are not written
                // to `LocalStore.events` to prevent `max_local_event_seq()` poisoning).
                let terms: Vec<String> = query
                    .split_whitespace()
                    .map(|t| t.trim().to_lowercase())
                    .filter(|t| !t.is_empty())
                    .collect();
                if !terms.is_empty() && hits.len() < cap {
                    let pending = self.pending_optimistic.lock();
                    for ((entry_ns, sid), list) in pending.iter() {
                        if entry_ns != &ns {
                            continue;
                        }
                        if let Some(ref filter_sid) = session_id {
                            if filter_sid != sid {
                                continue;
                            }
                        }
                        for item in list {
                            let body = item
                                .event
                                .prompt
                                .as_deref()
                                .or(item.event.text.as_deref())
                                .or(item.event.message.as_deref())
                                .unwrap_or("");
                            let lower = body.to_lowercase();
                            if terms.iter().all(|t| lower.contains(t)) {
                                let title = self
                                    .store
                                    .get_session(&ns, sid)
                                    .ok()
                                    .flatten()
                                    .map(|s| s.title)
                                    .unwrap_or_default();
                                let role = if item.event.event_type == "turn_started" {
                                    "user"
                                } else {
                                    "assistant"
                                };
                                hits.push(SearchHit {
                                    session_id: sid.clone(),
                                    session_title: title,
                                    event_seq: item.event.seq,
                                    seq: item.event.seq,
                                    event_id: item.event.id.clone(),
                                    ts: item.event.ts.clone(),
                                    role: role.into(),
                                    event_type: item.event.event_type.clone(),
                                    snippet: body.chars().take(160).collect(),
                                    match_count: terms.len(),
                                });
                                if hits.len() >= cap {
                                    break;
                                }
                            }
                        }
                        if hits.len() >= cap {
                            break;
                        }
                    }
                }
                Ok(serde_json::to_value(hits)?)
            }
            EngineCommand::ExpandBlob { sha256 } => {
                let sha_norm = sha256.trim().to_ascii_lowercase();
                if !is_valid_sha256_hex(&sha_norm) {
                    anyhow::bail!("invalid sha256 digest: {}", sha256);
                }
                if let Some(raw) = self.store.get_blob(&sha_norm)? {
                    if raw.len() > MAX_BLOB_EXPAND_BYTES {
                        anyhow::bail!(
                            "local blob {} exceeds maximum expand limit ({} bytes)",
                            sha_norm,
                            MAX_BLOB_EXPAND_BYTES
                        );
                    }
                    let actual = hex::encode(Sha256::digest(&raw));
                    if actual != sha_norm {
                        anyhow::bail!(
                            "local blob sha256 integrity mismatch: expected {}, got {}",
                            sha_norm,
                            actual
                        );
                    }
                    let text = String::from_utf8_lossy(&raw).to_string();
                    return Ok(serde_json::json!({
                        "sha256": sha_norm,
                        "text": text,
                        "bytes": raw.len()
                    }));
                }

                let (_pid, _ns, maybe_prof) = self.active_profile_and_ns()?;
                let profile = maybe_prof.ok_or_else(|| anyhow!("active profile not found"))?;
                let mut fetched: Option<(Vec<u8>, Option<String>)> = None;

                // Try ADK2 QUIC first only when preferred_transport == Adk2Quic and quic_addr is set
                if profile.preferred_transport == TransportKind::Adk2Quic {
                    if let Some(ref raw_q) = profile.quic_addr {
                        let quic_res: Result<Vec<u8>> = self.rt.block_on(async {
                            let addrs = resolve_socket_addrs(raw_q).await?;
                            let addr = self
                                .transport
                                .connect_quic_any(&addrs, profile.cert_fingerprint_sha256.clone())
                                .await?;
                            let reply = self
                                .transport
                                .send_quic_control(
                                    &profile,
                                    addr,
                                    ControlCommand {
                                        client_request_id: format!(
                                            "blob_{}",
                                            Uuid::new_v4().simple()
                                        ),
                                        action: "fetch_blob".into(),
                                        session_id: String::new(),
                                        body_json: serde_json::json!({ "sha256": sha_norm })
                                            .to_string()
                                            .into_bytes(),
                                        auth_token: profile.access_token.clone(),
                                    },
                                )
                                .await?;
                            if !reply.ok {
                                anyhow::bail!("QUIC fetch_blob failed: {}", reply.error);
                            }
                            Ok(reply.body_json)
                        });
                        if let Ok(bytes) = quic_res {
                            fetched = Some((bytes, Some("text/plain".into())));
                        }
                    }
                }

                // HTTP fallback via `/api/blobs/:sha256`
                if fetched.is_none() && !profile.server_url.trim().is_empty() {
                    if let Ok(pair) = self.rt.block_on(self.transport.fetch_blob_http(
                        &profile,
                        &sha_norm,
                        MAX_BLOB_EXPAND_BYTES,
                    )) {
                        fetched = Some(pair);
                    }
                }

                if let Some((bytes, mime)) = fetched {
                    if bytes.len() > MAX_BLOB_EXPAND_BYTES {
                        anyhow::bail!(
                            "remote blob {} exceeds maximum expand limit ({} bytes)",
                            sha_norm,
                            MAX_BLOB_EXPAND_BYTES
                        );
                    }
                    let actual = hex::encode(Sha256::digest(&bytes));
                    if actual != sha_norm {
                        anyhow::bail!(
                            "blob sha256 integrity mismatch: expected {}, got {}",
                            sha_norm,
                            actual
                        );
                    }
                    self.store
                        .put_blob(&bytes, mime.as_deref().or(Some("text/plain")))?;
                    let text = String::from_utf8_lossy(&bytes).to_string();
                    return Ok(serde_json::json!({
                        "sha256": sha_norm,
                        "text": text,
                        "bytes": bytes.len()
                    }));
                }

                anyhow::bail!("blob not found locally or remotely: {}", sha_norm)
            }
            EngineCommand::ExportSession { session_id, format } => {
                let ns = self.active_cache_namespace()?;
                let sess = self
                    .store
                    .get_session(&ns, &session_id)?
                    .ok_or_else(|| anyhow!("session not found"))?;
                // Load full ascending session history (no 5000-event tail truncation).
                let persisted = self.store.load_events_range_asc(&ns, &session_id, None)?;
                let events = self.merge_optimistic_events(&ns, &session_id, persisted, false);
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
                let (pid, ns, maybe_profile) = self.active_profile_and_ns()?;
                if self.is_browser_surface_target(&ns, &session_id) {
                    anyhow::bail!("cannot send terminal input to browser surface '{}'", session_id);
                }
                let is_standalone = self.is_standalone_terminal_target(&ns, &session_id);
                let is_online = self.state.lock().connection_state == ConnectionState::Online;
                let mut remote_bytes: Option<String> = None;
                let mut sent_via_ws = false;
                if is_online {
                    if let Some(profile) = maybe_profile {
                        if is_standalone {
                            let (cols, rows) = {
                                let mut terms = self.terminals.lock();
                                let vt = terms
                                    .entry((pid.clone(), session_id.clone()))
                                    .or_insert_with(|| {
                                        VirtualTerminal::new(session_id.clone(), 120, 36)
                                    });
                                let snap = vt.take_diff(false);
                                (snap.cols, snap.rows)
                            };
                            if let Ok(tx) = self.ensure_surface_terminal_ws(
                                &pid,
                                &profile,
                                &session_id,
                                cols,
                                rows,
                            ) {
                                if tx
                                    .send(SurfaceWsOutbound::Input(data_utf8.as_bytes().to_vec()))
                                    .is_ok()
                                {
                                    sent_via_ws = true;
                                }
                            }
                        } else {
                            let path = format!(
                                "/api/sessions/{}/terminal/input",
                                encode_path_segment(&session_id)
                            );
                            let input_body =
                                serde_json::json!({ "text": data_utf8, "enter": false });
                            let resp = match self
                                .rt
                                .block_on(self.transport.post_json(&profile, &path, &input_body))
                            {
                                Ok(v) => Ok(v),
                                Err(err)
                                    if matches!(
                                        err.downcast_ref::<HttpStatusError>().map(|e| e.status),
                                        Some(404 | 409)
                                    ) =>
                                {
                                    let open_path = format!(
                                        "/api/sessions/{}/terminal/open",
                                        encode_path_segment(&session_id)
                                    );
                                    let _ = self.rt.block_on(self.transport.post_json(
                                        &profile,
                                        &open_path,
                                        &serde_json::json!({}),
                                    ));
                                    self.rt.block_on(self.transport.post_json(
                                        &profile,
                                        &path,
                                        &input_body,
                                    ))
                                }
                                Err(err) => Err(err),
                            };
                            if let Ok(resp) = resp {
                                if let Some(txt) = resp.get("text").and_then(|v| v.as_str()) {
                                    remote_bytes = Some(txt.to_string());
                                }
                            }
                        }
                    }
                }
                self.state.lock().active_terminal_id = Some(session_id.clone());
                let mut terms = self.terminals.lock();
                let vt = terms
                    .entry((pid, session_id.clone()))
                    .or_insert_with(|| VirtualTerminal::new(session_id.clone(), 120, 36));
                if let Some(ref txt) = remote_bytes {
                    vt.process_bytes(txt.as_bytes());
                } else if !sent_via_ws {
                    vt.process_bytes(data_utf8.as_bytes());
                }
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
                let (pid, ns, maybe_profile) = self.active_profile_and_ns()?;
                if self.is_browser_surface_target(&ns, &session_id) {
                    anyhow::bail!("cannot resize browser surface '{}' as terminal", session_id);
                }
                let is_standalone = self.is_standalone_terminal_target(&ns, &session_id);
                let is_online = self.state.lock().connection_state == ConnectionState::Online;
                if is_online {
                    if let Some(profile) = maybe_profile {
                        if is_standalone {
                            if let Ok(tx) = self.ensure_surface_terminal_ws(
                                &pid,
                                &profile,
                                &session_id,
                                cols,
                                rows,
                            ) {
                                let _ = tx.send(SurfaceWsOutbound::Resize { cols, rows });
                            }
                        } else {
                            let path = format!(
                                "/api/sessions/{}/terminal/resize",
                                encode_path_segment(&session_id)
                            );
                            let resize_body = serde_json::json!({ "columns": cols, "rows": rows });
                            if let Err(err) = self.rt.block_on(self.transport.post_json(
                                &profile,
                                &path,
                                &resize_body,
                            )) {
                                if matches!(
                                    err.downcast_ref::<HttpStatusError>().map(|e| e.status),
                                    Some(404 | 409)
                                ) {
                                    let open_path = format!(
                                        "/api/sessions/{}/terminal/open",
                                        encode_path_segment(&session_id)
                                    );
                                    let _ = self.rt.block_on(self.transport.post_json(
                                        &profile,
                                        &open_path,
                                        &serde_json::json!({}),
                                    ));
                                    let _ = self.rt.block_on(self.transport.post_json(
                                        &profile,
                                        &path,
                                        &resize_body,
                                    ));
                                }
                            }
                        }
                    }
                }
                self.state.lock().active_terminal_id = Some(session_id.clone());
                let mut terms = self.terminals.lock();
                let vt = terms
                    .entry((pid, session_id.clone()))
                    .or_insert_with(|| VirtualTerminal::new(session_id.clone(), cols, rows));
                vt.resize(cols, rows);
                let diff = vt.take_diff(true);
                drop(terms);
                self.bump();
                Ok(serde_json::to_value(diff)?)
            }
            EngineCommand::TerminalLocalEcho { session_id, ch } => {
                let (pid, ns, _) = self.active_profile_and_ns()?;
                if self.is_browser_surface_target(&ns, &session_id) {
                    anyhow::bail!("cannot echo terminal input to browser surface '{}'", session_id);
                }
                self.state.lock().active_terminal_id = Some(session_id.clone());
                let mut terms = self.terminals.lock();
                let vt = terms
                    .entry((pid, session_id.clone()))
                    .or_insert_with(|| VirtualTerminal::new(session_id.clone(), 120, 36));
                for c in ch.chars() {
                    vt.record_local_echo_prediction(c);
                }
                let pred = vt.predicted_echo().to_string();
                drop(terms);
                Ok(serde_json::json!({ "predicted_echo": pred }))
            }
            EngineCommand::SelectTerminalSurface { surface_id } => {
                let (pid, ns, maybe_profile) = self.active_profile_and_ns()?;
                let next_id = surface_id
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                if let Some(ref tid) = next_id {
                    if self.is_browser_surface_target(&ns, tid) {
                        anyhow::bail!("cannot select browser surface '{}' as terminal", tid);
                    }
                }
                self.state.lock().active_terminal_id = next_id.clone();
                let diff = if let Some(ref tid) = next_id {
                    let (cols, rows, d) = {
                        let mut terms = self.terminals.lock();
                        let vt = terms
                            .entry((pid.clone(), tid.clone()))
                            .or_insert_with(|| VirtualTerminal::new(tid.clone(), 120, 36));
                        let snap = vt.take_diff(true);
                        (snap.cols, snap.rows, snap)
                    };
                    let is_online = self.state.lock().connection_state == ConnectionState::Online;
                    if is_online && self.is_standalone_terminal_target(&ns, tid) {
                        if let Some(profile) = maybe_profile {
                            let _ = self.ensure_surface_terminal_ws(&pid, &profile, tid, cols, rows);
                        }
                    }
                    Some(d)
                } else {
                    None
                };
                self.bump();
                Ok(serde_json::json!({
                    "active_terminal_id": next_id,
                    "terminal": diff,
                }))
            }
            EngineCommand::GitSnapshot { repo_path } => {
                if let Some((profile, sid)) = self.remote_session_context_if_needed(&repo_path)? {
                    let remote = self
                        .rt
                        .block_on(self.transport.fetch_workspace_git_status(&profile, &sid))?;
                    return Ok(remote);
                }
                let snap: WorkspaceGitSnapshot =
                    WorkspaceGitEngine::snapshot(Path::new(&repo_path))?;
                Ok(serde_json::to_value(snap)?)
            }
            EngineCommand::GitDiff {
                repo_path,
                path,
                staged,
            } => {
                if let Some((profile, sid)) = self.remote_session_context_if_needed(&repo_path)? {
                    let remote = self.rt.block_on(
                        self.transport
                            .fetch_workspace_git_diff(&profile, &sid, &path, staged),
                    )?;
                    return Ok(remote);
                }
                let diff = WorkspaceGitEngine::diff(Path::new(&repo_path), &path, staged)?;
                Ok(serde_json::json!({ "path": path, "staged": staged, "diff": diff }))
            }
            EngineCommand::GitStage { repo_path, path } => {
                if let Some((profile, sid)) = self.remote_session_context_if_needed(&repo_path)? {
                    let remote = self.rt.block_on(self.transport.post_workspace_git_action(
                        &profile,
                        &sid,
                        &serde_json::json!({ "action": "stage", "path": path }),
                    ))?;
                    return Ok(remote);
                }
                let snap = WorkspaceGitEngine::stage(Path::new(&repo_path), &path)?;
                Ok(serde_json::to_value(snap)?)
            }
            EngineCommand::GitUnstage { repo_path, path } => {
                if let Some((profile, sid)) = self.remote_session_context_if_needed(&repo_path)? {
                    let remote = self.rt.block_on(self.transport.post_workspace_git_action(
                        &profile,
                        &sid,
                        &serde_json::json!({ "action": "unstage", "path": path }),
                    ))?;
                    return Ok(remote);
                }
                let snap = WorkspaceGitEngine::unstage(Path::new(&repo_path), &path)?;
                Ok(serde_json::to_value(snap)?)
            }
            EngineCommand::GitCommit {
                repo_path,
                message,
                expected_fingerprint,
            } => {
                if let Some((profile, sid)) = self.remote_session_context_if_needed(&repo_path)? {
                    let remote = self.rt.block_on(self.transport.post_workspace_git_action(
                        &profile,
                        &sid,
                        &serde_json::json!({
                            "action": "commit",
                            "message": message,
                            "expected_revision": expected_fingerprint
                        }),
                    ))?;
                    return Ok(remote);
                }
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
                if let Some((profile, sid)) = self.remote_session_context_if_needed(&root_path)? {
                    let remote = self.rt.block_on(self.transport.fetch_workspace_entries(
                        &profile,
                        &sid,
                        None,
                        query.as_deref(),
                        limit,
                    ))?;
                    return Ok(remote);
                }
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
                if let Some((profile, sid)) = self.remote_session_context_if_needed(&root_path)? {
                    let remote = self
                        .rt
                        .block_on(self.transport.fetch_workspace_file(&profile, &sid, &rel_path))?;
                    return Ok(remote);
                }
                let rel = validate_relative_workspace_path(&rel_path)?;
                let canon_root = std::fs::canonicalize(&root_path)?;
                let target = canon_root.join(rel);
                ensure_no_symlinks_under(&canon_root, rel)?;
                let canon_target = std::fs::canonicalize(&target)?;
                if !canon_target.starts_with(&canon_root) {
                    anyhow::bail!("path escapes workspace root");
                }
                let file = open_file_no_follow_read(&canon_target)?;
                let meta = file.metadata()?;
                if !meta.is_file() {
                    anyhow::bail!("target is not a regular file");
                }
                let total_bytes = meta.len();
                // Bound I/O BEFORE reading into memory (never read unbounded files with fs::read).
                let mut buf = Vec::with_capacity((total_bytes as usize).min(MAX_WORKSPACE_READ_BYTES + 1));
                file.take((MAX_WORKSPACE_READ_BYTES + 1) as u64)
                    .read_to_end(&mut buf)?;
                let truncated = buf.len() > MAX_WORKSPACE_READ_BYTES || total_bytes > MAX_WORKSPACE_READ_BYTES as u64;
                if buf.len() > MAX_WORKSPACE_READ_BYTES {
                    buf.truncate(MAX_WORKSPACE_READ_BYTES);
                }
                let content = String::from_utf8_lossy(&buf).to_string();
                Ok(serde_json::json!({
                    "rel_path": rel_path,
                    "bytes": total_bytes,
                    "truncated": truncated,
                    "content": content
                }))
            }
            EngineCommand::WriteWorkspaceFile {
                root_path,
                rel_path,
                content,
            } => {
                if let Some((profile, sid)) = self.remote_session_context_if_needed(&root_path)? {
                    let remote = self.rt.block_on(self.transport.write_workspace_file_remote(
                        &profile,
                        &sid,
                        &rel_path,
                        &content,
                    ))?;
                    return Ok(remote);
                }
                let rel = validate_relative_workspace_path(&rel_path)?;
                let canon_root = std::fs::canonicalize(&root_path)?;
                ensure_no_symlinks_under(&canon_root, rel)?;
                let target = canon_root.join(rel);
                let parent = target
                    .parent()
                    .ok_or_else(|| anyhow!("invalid target path"))?;
                let canon_parent = std::fs::canonicalize(parent)?;
                if !canon_parent.starts_with(&canon_root) {
                    anyhow::bail!("path escapes workspace root");
                }
                if let Ok(meta) = std::fs::symlink_metadata(&target) {
                    if meta.file_type().is_symlink() {
                        anyhow::bail!("refusing to write through symlink: {}", rel_path);
                    }
                    if !meta.file_type().is_file() {
                        anyhow::bail!("target is not a regular file: {}", rel_path);
                    }
                }
                write_file_no_follow(&target, content.as_bytes())?;
                Ok(serde_json::json!({ "saved": true, "bytes": content.len() }))
            }
            EngineCommand::ListResumableSessions => {
                let is_online = self.state.lock().connection_state == ConnectionState::Online;
                if is_online {
                    if let Ok((_, _, Some(profile))) = self.active_profile_and_ns() {
                        if let Ok(remote) =
                            self.rt.block_on(self.transport.fetch_local_sessions(&profile))
                        {
                            return Ok(serde_json::to_value(remote)?);
                        }
                    }
                }
                let found = discover_local_resumable_sessions();
                Ok(serde_json::to_value(found)?)
            }
            EngineCommand::SeedVisualShowcase => {
                let allowed = cfg!(test)
                    || self.is_ephemeral_db
                    || std::env::var("AGENTSDOCK_ALLOW_DEMO_SEED").ok().as_deref() == Some("1");
                if !allowed {
                    anyhow::bail!(
                        "SeedVisualShowcase is disabled on persistent databases unless AGENTSDOCK_ALLOW_DEMO_SEED=1"
                    );
                }
                self.seed_visual_showcase()?;
                self.bump();
                Ok(serde_json::json!({ "seeded": true }))
            }
            EngineCommand::SecurePeerGenerateInvite { endpoint } => {
                let invite = self.peer_identity.lock().create_signed_invite(&endpoint);
                let ns = self.active_cache_namespace()?;
                self.store.upsert_secure_peer(
                    &ns,
                    &SecurePeer {
                        peer_id: invite.peer_id.clone(),
                        name: "Local Peer".into(),
                        public_key_hex: invite.ed25519_pub_hex.clone(),
                        status: "approved".into(),
                        endpoint: Some(endpoint.clone()),
                        created_at: Utc::now().to_rfc3339(),
                    },
                )?;
                self.enqueue_action(
                    &ns,
                    "",
                    "secure_peer_generate_invite",
                    serde_json::json!({
                        "endpoint": endpoint,
                        "invite": invite
                    }),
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
                let ns = self.active_cache_namespace()?;
                let clean_team_id = team_id.trim().to_string();
                if clean_team_id.is_empty() {
                    anyhow::bail!("team_id is required to send team mail");
                }
                if body.trim().is_empty() {
                    anyhow::bail!("team mail body must not be blank");
                }
                let mail = TeamMailMessage {
                    id: format!("mail_{}", &Uuid::new_v4().simple().to_string()[..12]),
                    team_id: clean_team_id,
                    thread_id: format!("thr_{}", &Uuid::new_v4().simple().to_string()[..10]),
                    sender: "local".into(),
                    recipient,
                    subject,
                    body,
                    created_at: Utc::now().to_rfc3339(),
                    read: true,
                    dismissed: false,
                };
                self.store.upsert_team_mail(&ns, &mail)?;
                self.enqueue_action(&ns, "", "send_team_mail", serde_json::to_value(&mail)?)?;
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
                let ns = self.active_cache_namespace()?;
                self.store
                    .set_pref(&ns, &format!("draft:{}", session_id), &text)?;
                Ok(serde_json::json!({ "saved": true }))
            }
            EngineCommand::SyncNow => self.sync_active_profile(),
            EngineCommand::ImportLegacyStateDir { state_dir } => {
                let ns = self.active_cache_namespace()?;
                let (s, e) = self
                    .store
                    .import_legacy_state_dir(&ns, Path::new(&state_dir))?;
                self.bump();
                Ok(serde_json::json!({ "sessions_imported": s, "events_imported": e }))
            }
            EngineCommand::RenderMarkdown {
                cache_key,
                markdown,
            } => {
                let pid = self.active_profile_id();
                let mut caches = self.md_caches.lock();
                let cache = caches.entry((pid, cache_key)).or_default();
                let blocks = cache.update(&markdown);
                Ok(serde_json::to_value(blocks)?)
            }
            EngineCommand::SetPref { key, value } => {
                let ns = self.active_cache_namespace()?;
                self.store.set_pref(&ns, &key, &value)?;
                Ok(serde_json::json!({ "saved": true, "key": key }))
            }
            EngineCommand::GetPref { key } => {
                let ns = self.active_cache_namespace()?;
                let value = self.store.get_pref(&ns, &key)?;
                Ok(serde_json::json!({ "key": key, "value": value }))
            }
            EngineCommand::DeletePref { scope, key } => {
                let target_scope = match scope.filter(|s| !s.is_empty()) {
                    Some(s) => s,
                    None => self.active_cache_namespace()?,
                };
                self.store.delete_pref(&target_scope, &key)?;
                Ok(serde_json::json!({ "deleted": true, "scope": target_scope, "key": key }))
            }
            EngineCommand::DeletePrefPrefix { scope, prefix } => {
                let target_scope = match scope.filter(|s| !s.is_empty()) {
                    Some(s) => s,
                    None => self.active_cache_namespace()?,
                };
                let deleted_count = self.store.delete_pref_prefix(&target_scope, &prefix)?;
                Ok(serde_json::json!({
                    "deleted_count": deleted_count,
                    "scope": target_scope,
                    "prefix": prefix
                }))
            }
            EngineCommand::LoadOlderEvents {
                session_id,
                before_seq,
                limit,
            } => {
                let (_pid, ns, maybe_profile) = self.active_profile_and_ns()?;
                if ns.is_empty() {
                    anyhow::bail!("no active profile selected");
                }
                let page_limit = limit.unwrap_or(100).clamp(1, 500);
                let mut events = self.store.load_events_page(
                    &ns,
                    &session_id,
                    Some(before_seq),
                    page_limit,
                )?;
                let is_online = self.state.lock().connection_state == ConnectionState::Online;
                if events.len() < page_limit && is_online {
                    if let Some(profile) = maybe_profile {
                        if let Ok(mut remote_evs) = self.rt.block_on(
                            self.transport.fetch_session_events_before_legacy(
                                &profile,
                                &session_id,
                                before_seq,
                                page_limit,
                            ),
                        ) {
                            let threshold =
                                self.transport.bw.lock().skeleton_threshold_bytes() as usize;
                            for ev in &mut remote_evs {
                                if let Some((_sha, blob)) =
                                    compact_event_for_bandwidth(ev, threshold)
                                {
                                    let _ = self.store.put_blob(&blob, Some("text/plain"));
                                }
                            }
                            if !remote_evs.is_empty() {
                                let _ = self.store.upsert_events(&ns, &remote_evs);
                                events = self.store.load_events_page(
                                    &ns,
                                    &session_id,
                                    Some(before_seq),
                                    page_limit,
                                )?;
                            }
                        }
                    }
                }
                let next_before = events.first().map(|e| e.seq);
                let has_more = next_before.map(|s| s > 1).unwrap_or(false);
                Ok(serde_json::json!({
                    "session_id": session_id,
                    "events": events,
                    "next_before": next_before,
                    "has_more": has_more
                }))
            }
        }
    }

    fn remote_session_context_if_needed(
        &self,
        local_path: &str,
    ) -> Result<Option<(ServerProfile, String)>> {
        let (is_online, active_sid) = {
            let st = self.state.lock();
            (
                st.connection_state == ConnectionState::Online,
                st.active_session_id.clone(),
            )
        };
        if !is_online {
            return Ok(None);
        }
        let Some(sid) = active_sid else {
            return Ok(None);
        };
        let (_, _, Some(profile)) = self.active_profile_and_ns()? else {
            return Ok(None);
        };
        // Route to connected remote server when path is omitted or does not exist locally.
        if local_path.trim().is_empty() || !Path::new(local_path).exists() {
            return Ok(Some((profile, sid)));
        }
        Ok(None)
    }

    fn verify_or_pin_server_identity(
        &self,
        profile: &mut ServerProfile,
        ns: &mut String,
        remote_identity: Option<&str>,
    ) -> Result<()> {
        let Some(remote) = remote_identity.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        if let Some(pinned) = profile
            .server_identity
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if pinned != remote {
                // load-bearing: fail closed on server_identity mismatch — never flush outbox
                // or mix cache rows across distinct server identities.
                self.notifications.lock().push_back(serde_json::json!({
                    "kind": "server_identity_mismatch",
                    "profile_id": profile.id,
                    "expected": pinned,
                    "actual": remote
                }));
                anyhow::bail!(
                    "server_identity mismatch: pinned '{}', server reported '{}' (refusing outbox flush and cache writes)",
                    pinned,
                    remote
                );
            }
            return Ok(());
        }

        let target_ns = format!("srv:{}", remote);
        if *ns != target_ns {
            match self.store.merge_namespace(ns, &target_ns) {
                Ok(_) => {
                    let old_ns = ns.clone();
                    let mut pending = self.pending_optimistic.lock();
                    let moved: Vec<((String, String), Vec<PendingOptimisticEvent>)> = pending
                        .iter()
                        .filter(|((entry_ns, _), _)| entry_ns == &old_ns)
                        .map(|((_n, sid), items)| ((target_ns.clone(), sid.clone()), items.clone()))
                        .collect();
                    pending.retain(|(entry_ns, _), _| entry_ns != &old_ns);
                    for (key, items) in moved {
                        pending.entry(key).or_default().extend(items);
                    }
                    *ns = target_ns;
                }
                Err(CacheMergeError::SessionCollision(cols)) => {
                    anyhow::bail!(
                        "server_identity cache merge collision on sessions {:?} while pinning '{}'",
                        cols,
                        remote
                    );
                }
                Err(CacheMergeError::Storage(e)) => return Err(e),
            }
        }
        profile.server_identity = Some(remote.to_string());
        self.store.upsert_profile(profile)?;
        Ok(())
    }

    fn should_notify_persisted(&self, ns: &str, key: &str, watermark: i64) -> bool {
        if watermark <= 0 {
            return false;
        }
        let pref_key = format!("notify_wm:{}", key);
        let stored_wm = self
            .store
            .get_pref(ns, &pref_key)
            .ok()
            .flatten()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        if watermark <= stored_wm {
            return false;
        }
        if !self.state.lock().dedup.should_notify(ns, key, watermark) {
            return false;
        }
        let _ = self.store.set_pref(ns, &pref_key, &watermark.to_string());
        true
    }

    fn emit_session_summary_notifications(
        &self,
        ns: &str,
        active_sid: Option<&str>,
        prev_sessions: &HashMap<String, Session>,
        sess: &Session,
        is_cold_catchup: bool,
    ) {
        if is_cold_catchup {
            // Seed persisted watermarks on cold catch-up without spamming historical notifications.
            let wm = sess.latest_agent_event_seq.max(sess.latest_event_seq);
            if wm > 0 {
                let _ = self
                    .store
                    .set_pref(ns, &format!("notify_wm:turn:{}", sess.id), &wm.to_string());
                let _ = self
                    .state
                    .lock()
                    .dedup
                    .should_notify(ns, &format!("turn:{}", sess.id), wm);
            }
            return;
        }

        // 1. Background (non-open) turn-end notification from live session-summary delta
        let is_background = active_sid != Some(sess.id.as_str());
        if is_background {
            if let Some(prev) = prev_sessions.get(&sess.id) {
                let transitioned_idle = prev.running && !sess.running;
                let agent_seq_advanced = sess.latest_agent_event_seq > prev.latest_agent_event_seq
                    && !sess.running
                    && matches!(
                        sess.latest_agent_event_type.as_deref(),
                        None | Some("turn_finished" | "result" | "assistant_text")
                    );
                if transitioned_idle || agent_seq_advanced {
                    let wm = sess
                        .latest_agent_event_seq
                        .max(sess.latest_event_seq)
                        .max(1);
                    if self.should_notify_persisted(ns, &format!("turn:{}", sess.id), wm) {
                        self.notifications.lock().push_back(serde_json::json!({
                            "kind": "turn_finished",
                            "session_id": sess.id,
                            "title": sess.title,
                            "seq": wm
                        }));
                    }
                }
            }
        }

        // 2. Active emergency alert notification (background or open, deduplicated by alert_id)
        if let Some(ref alert) = sess.emergency_alert {
            if alert.status == "active" && !alert.id.is_empty() {
                let em_key = format!("notify_em:{}", sess.id);
                let prev_alert_id = self.store.get_pref(ns, &em_key).ok().flatten();
                if prev_alert_id.as_deref() != Some(alert.id.as_str()) {
                    let _ = self.store.set_pref(ns, &em_key, &alert.id);
                    self.notifications.lock().push_back(serde_json::json!({
                        "kind": "emergency",
                        "session_id": sess.id,
                        "title": sess.title,
                        "alert_id": alert.id,
                        "message": alert.message
                    }));
                }
            }
        }
    }

    fn reconcile_server_session_id(
        &self,
        pid: &str,
        ns: &str,
        local_sid: &str,
        reply_val: &serde_json::Value,
    ) -> Result<()> {
        let server_sid = reply_val
            .get("session")
            .and_then(|s| s.get("id"))
            .and_then(|v| v.as_str())
            .or_else(|| reply_val.get("id").and_then(|v| v.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(server_sid) = server_sid else {
            return Ok(());
        };
        if server_sid == local_sid {
            return Ok(());
        }
        if let Some(mut sess) = self.store.get_session(ns, local_sid)? {
            sess.id = server_sid.to_string();
            self.store.upsert_session(ns, &sess)?;
        }
        let mut events = self.store.load_events_range_asc(ns, local_sid, None)?;
        if !events.is_empty() {
            for ev in &mut events {
                ev.session_id = server_sid.to_string();
            }
            self.store.upsert_events(ns, &events)?;
        }
        let mut q = self.store.list_queued_turns(ns, local_sid)?;
        if !q.is_empty() {
            for item in &mut q {
                item.session_id = server_sid.to_string();
            }
            self.store.replace_queued_turns(ns, server_sid, &q)?;
        }
        // Re-target remaining queued outbox items referencing `local_sid`
        let remaining = self.store.list_outbox(ns)?;
        for mut item in remaining {
            if item.session_id == local_sid {
                self.store.ack_outbox(&item.client_request_id)?;
                item.session_id = server_sid.to_string();
                self.store.enqueue_outbox(&item)?;
            }
        }
        if let Some(moved) = self
            .pending_optimistic
            .lock()
            .remove(&(ns.to_string(), local_sid.to_string()))
        {
            let mut list = moved;
            for p in &mut list {
                p.event.session_id = server_sid.to_string();
            }
            self.pending_optimistic
                .lock()
                .entry((ns.to_string(), server_sid.to_string()))
                .or_default()
                .extend(list);
        }
        let _ = self.store.delete_session(ns, local_sid);
        self.prune_session_caches(pid, ns, local_sid);
        let mut st = self.state.lock();
        if st.active_session_id.as_deref() == Some(local_sid) {
            st.active_session_id = Some(server_sid.to_string());
        }
        if st.secondary_session_id.as_deref() == Some(local_sid) {
            st.secondary_session_id = Some(server_sid.to_string());
        }
        Ok(())
    }

    async fn dispatch_outbox_item_http(
        &self,
        ns: &str,
        profile: &ServerProfile,
        health: Option<&Health>,
        item: &OutboxItem,
        effective_sid: &str,
    ) -> Result<serde_json::Value> {
        let mut body: serde_json::Value =
            serde_json::from_str(&item.payload_json).unwrap_or(serde_json::json!({}));
        if let Some(obj) = body.as_object_mut() {
            obj.entry("client_request_id".to_string())
                .or_insert_with(|| serde_json::Value::String(item.client_request_id.clone()));
        }
        let sid_enc = encode_path_segment(effective_sid);
        match item.action.as_str() {
            "create_session" => self.transport.post_json(profile, "/api/sessions", &body).await,
            "send_turn" => {
                self.transport
                    .post_json(profile, &format!("/api/sessions/{}/turns", sid_enc), &body)
                    .await
            }
            "patch_session" => {
                self.transport
                    .request_json_method(
                        profile,
                        reqwest::Method::PATCH,
                        &format!("/api/sessions/{}", sid_enc),
                        Some(&body),
                    )
                    .await
            }
            "delete_session" => {
                self.transport
                    .request_json_method(
                        profile,
                        reqwest::Method::DELETE,
                        &format!("/api/sessions/{}", sid_enc),
                        None,
                    )
                    .await
            }
            "stop_session" => {
                self.transport
                    .post_json(profile, &format!("/api/sessions/{}/stop", sid_enc), &body)
                    .await
            }
            "reorder_queue" => {
                let qid = body.get("queued_id").and_then(|v| v.as_str()).unwrap_or("");
                self.transport
                    .post_json(
                        profile,
                        &format!(
                            "/api/sessions/{}/queue/{}/move",
                            sid_enc,
                            encode_path_segment(qid)
                        ),
                        &body,
                    )
                    .await
            }
            "delete_queued_turn" => {
                let qid = body.get("queued_id").and_then(|v| v.as_str()).unwrap_or("");
                self.transport
                    .request_json_method(
                        profile,
                        reqwest::Method::DELETE,
                        &format!(
                            "/api/sessions/{}/queue/{}",
                            sid_enc,
                            encode_path_segment(qid)
                        ),
                        None,
                    )
                    .await
            }
            "edit_queued_turn" => {
                let qid = body.get("queued_id").and_then(|v| v.as_str()).unwrap_or("");
                self.transport
                    .request_json_method(
                        profile,
                        reqwest::Method::PATCH,
                        &format!(
                            "/api/sessions/{}/queue/{}",
                            sid_enc,
                            encode_path_segment(qid)
                        ),
                        Some(&body),
                    )
                    .await
            }
            "steer_queued_turn" => {
                let qid = body.get("queued_id").and_then(|v| v.as_str()).unwrap_or("");
                self.transport
                    .post_json(
                        profile,
                        &format!(
                            "/api/sessions/{}/queue/{}/run-now",
                            sid_enc,
                            encode_path_segment(qid)
                        ),
                        &body,
                    )
                    .await
            }
            "rewind_session" => {
                self.transport
                    .post_json(profile, &format!("/api/sessions/{}/rewind", sid_enc), &body)
                    .await
            }
            "fork_session" => {
                self.transport
                    .post_json(profile, &format!("/api/sessions/{}/fork", sid_enc), &body)
                    .await
            }
            "mark_read" => {
                self.transport
                    .post_json(profile, &format!("/api/sessions/{}/read", sid_enc), &body)
                    .await
            }
            "raise_emergency" => {
                self.transport
                    .post_json(
                        profile,
                        &format!("/api/agent/sessions/{}/emergency-alerts", sid_enc),
                        &body,
                    )
                    .await
            }
            "acknowledge_emergency" => {
                self.transport
                    .post_json(
                        profile,
                        &format!("/api/sessions/{}/emergency/acknowledge", sid_enc),
                        &body,
                    )
                    .await
            }
            "set_goal" => {
                let backend = body
                    .get("backend")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("codex");
                let objective = body
                    .get("objective")
                    .or_else(|| body.get("condition"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if objective.is_empty() {
                    return Err(HttpStatusError {
                        status: 400,
                        method: "PUT".into(),
                        path: format!(
                            "/api/sessions/{}/{}/goal",
                            sid_enc,
                            encode_path_segment(backend)
                        ),
                        body: "goal objective must not be blank".into(),
                    }
                    .into());
                }
                let payload = match backend {
                    "claude" => serde_json::json!({ "condition": objective }),
                    "codex" => {
                        let status = body
                            .get("status")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("active");
                        let mut m = serde_json::Map::new();
                        m.insert("objective".into(), serde_json::json!(objective));
                        m.insert("status".into(), serde_json::json!(status));
                        if let Some(tb) = body
                            .get("token_budget")
                            .and_then(|v| v.as_u64())
                            .filter(|&n| n >= 1)
                        {
                            m.insert("token_budget".into(), serde_json::json!(tb));
                        }
                        if let Some(secs) = body
                            .get("time_budget_seconds")
                            .and_then(|v| v.as_u64())
                            .filter(|&n| n >= 1)
                        {
                            m.insert("time_budget_seconds".into(), serde_json::json!(secs));
                        }
                        serde_json::Value::Object(m)
                    }
                    "gemini" => serde_json::json!({ "objective": objective }),
                    "cursor" => serde_json::json!({
                        "action": "start",
                        "objective": objective,
                    }),
                    other => {
                        return Err(HttpStatusError {
                            status: 400,
                            method: "PUT".into(),
                            path: format!(
                                "/api/sessions/{}/{}/goal",
                                sid_enc,
                                encode_path_segment(other)
                            ),
                            body: format!("goals are not supported for backend '{}'", other),
                        }
                        .into());
                    }
                };
                self.transport
                    .request_json_method(
                        profile,
                        reqwest::Method::PUT,
                        &format!(
                            "/api/sessions/{}/{}/goal",
                            sid_enc,
                            encode_path_segment(backend)
                        ),
                        Some(&payload),
                    )
                    .await
            }
            "clear_goal" => {
                let backend = body
                    .get("backend")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("codex");
                if !matches!(backend, "claude" | "codex" | "gemini" | "cursor") {
                    return Err(HttpStatusError {
                        status: 400,
                        method: "DELETE".into(),
                        path: format!(
                            "/api/sessions/{}/{}/goal",
                            sid_enc,
                            encode_path_segment(backend)
                        ),
                        body: format!("goals are not supported for backend '{}'", backend),
                    }
                    .into());
                }
                self.transport
                    .request_json_method(
                        profile,
                        reqwest::Method::DELETE,
                        &format!(
                            "/api/sessions/{}/{}/goal",
                            sid_enc,
                            encode_path_segment(backend)
                        ),
                        None,
                    )
                    .await
            }
            "add_pin" => {
                let raw_id = body
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let kind = body
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| s == "message" || s == "file")
                    .unwrap_or_else(|| {
                        if raw_id.is_some_and(|id| id.starts_with("file:")) {
                            "file".to_string()
                        } else {
                            "message".to_string()
                        }
                    });
                let created_at_ms = body
                    .get("createdAt")
                    .or_else(|| body.get("created_at"))
                    .and_then(|v| {
                        v.as_i64().or_else(|| {
                            v.as_str().and_then(|s| {
                                let t = s.trim();
                                t.parse::<i64>().ok().or_else(|| {
                                    chrono::DateTime::parse_from_rfc3339(t)
                                        .ok()
                                        .map(|dt| dt.timestamp_millis())
                                })
                            })
                        })
                    })
                    .filter(|&ms| ms >= 0)
                    .unwrap_or_else(|| Utc::now().timestamp_millis().max(0));

                let raw_title = body
                    .get("title")
                    .or_else(|| body.get("label"))
                    .or_else(|| body.get("filename"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let collapsed_title: String =
                    raw_title.split_whitespace().collect::<Vec<_>>().join(" ");
                let title = if collapsed_title.is_empty() {
                    if kind == "file" {
                        "Pinned file".to_string()
                    } else {
                        "Pinned message".to_string()
                    }
                } else {
                    collapsed_title
                };

                let mut m = serde_json::Map::new();
                let pin_id = if kind == "file" {
                    let file_id = body
                        .get("fileId")
                        .or_else(|| body.get("file_id"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .or_else(|| raw_id.and_then(|id| id.strip_prefix("file:")))
                        .map(ToString::to_string)
                        .ok_or_else(|| HttpStatusError {
                            status: 400,
                            method: "PUT".into(),
                            path: format!("/api/sessions/{}/pins", sid_enc),
                            body: "file pin requires fileId".into(),
                        })?;
                    let pid = format!("file:{}", file_id);
                    m.insert("id".into(), serde_json::json!(pid));
                    m.insert("sessionId".into(), serde_json::json!(effective_sid));
                    m.insert("kind".into(), serde_json::json!("file"));
                    m.insert("fileId".into(), serde_json::json!(file_id));
                    m.insert("fileSessionId".into(), serde_json::json!(effective_sid));
                    m.insert("title".into(), serde_json::json!(title));
                    m.insert("createdAt".into(), serde_json::json!(created_at_ms));
                    for opt_key in ["filename", "content_type", "path", "source_path"] {
                        if let Some(val) = body
                            .get(opt_key)
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            m.insert(opt_key.into(), serde_json::json!(val));
                        }
                    }
                    pid
                } else {
                    let direct_event_id = body
                        .get("eventId")
                        .or_else(|| body.get("event_id"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .or_else(|| raw_id.and_then(|id| id.strip_prefix("message:")))
                        .map(ToString::to_string);
                    let event_seq = body.get("event_seq").and_then(|v| v.as_i64()).unwrap_or(0);
                    let looks_synthetic = direct_event_id.as_deref().is_some_and(|id| {
                        event_seq > 0 && id == format!("seq_{}", event_seq)
                    });
                    let event_id = if !looks_synthetic {
                        direct_event_id
                    } else {
                        None
                    }
                    .or_else(|| {
                        if event_seq > 0 && !ns.is_empty() {
                            self.store
                                .load_events_by_seqs(ns, effective_sid, &[event_seq])
                                .ok()
                                .and_then(|evts| {
                                    evts.into_iter()
                                        .find(|e| e.seq == event_seq && !e.id.trim().is_empty())
                                        .map(|e| e.id.trim().to_string())
                                })
                        } else {
                            None
                        }
                    })
                    .ok_or_else(|| HttpStatusError {
                        status: 400,
                        method: "PUT".into(),
                        path: format!("/api/sessions/{}/pins", sid_enc),
                        body: "message pin requires a real eventId".into(),
                    })?;
                    let pid = format!("message:{}", event_id);
                    m.insert("id".into(), serde_json::json!(pid));
                    m.insert("sessionId".into(), serde_json::json!(effective_sid));
                    m.insert("kind".into(), serde_json::json!("message"));
                    m.insert("eventId".into(), serde_json::json!(event_id));
                    m.insert("title".into(), serde_json::json!(title));
                    m.insert("createdAt".into(), serde_json::json!(created_at_ms));
                    for opt_key in ["subtitle", "body"] {
                        if let Some(val) = body
                            .get(opt_key)
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.trim().is_empty())
                        {
                            m.insert(opt_key.into(), serde_json::json!(val));
                        }
                    }
                    pid
                };
                let payload = serde_json::Value::Object(m);
                self.transport
                    .request_json_method(
                        profile,
                        reqwest::Method::PUT,
                        &format!(
                            "/api/sessions/{}/pins/{}",
                            sid_enc,
                            encode_path_segment(&pin_id)
                        ),
                        Some(&payload),
                    )
                    .await
            }
            "remove_pin" => {
                let pin_id = body.get("pin_id").and_then(|v| v.as_str()).unwrap_or("");
                self.transport
                    .request_json_method(
                        profile,
                        reqwest::Method::DELETE,
                        &format!(
                            "/api/sessions/{}/pins/{}",
                            sid_enc,
                            encode_path_segment(pin_id)
                        ),
                        None,
                    )
                    .await
            }
            "create_job" => {
                let path = if effective_sid.is_empty() {
                    "/api/jobs".to_string()
                } else {
                    format!("/api/sessions/{}/jobs", sid_enc)
                };
                self.transport.post_json(profile, &path, &body).await
            }
            "delete_job" => {
                let job_id = body.get("job_id").and_then(|v| v.as_str()).unwrap_or("");
                self.transport
                    .request_json_method(
                        profile,
                        reqwest::Method::DELETE,
                        &format!("/api/jobs/{}", encode_path_segment(job_id)),
                        None,
                    )
                    .await
            }
            "toggle_job" => {
                let job_id = body.get("job_id").and_then(|v| v.as_str()).unwrap_or("");
                self.transport
                    .request_json_method(
                        profile,
                        reqwest::Method::PATCH,
                        &format!("/api/jobs/{}", encode_path_segment(job_id)),
                        Some(&body),
                    )
                    .await
            }
            "create_folder" | "set_folder_order" => {
                self.transport
                    .request_json_method(
                        profile,
                        reqwest::Method::PUT,
                        "/api/folders/order",
                        Some(&serde_json::json!({ "order": body.get("order").cloned().unwrap_or(serde_json::json!([])) })),
                    )
                    .await
            }
            "rename_folder" => {
                if let Some(arr) = body.get("renamed_sessions").and_then(|v| v.as_array()) {
                    for pair in arr {
                        if let (Some(rsid), Some(folder)) = (
                            pair.get(0).and_then(|v| v.as_str()),
                            pair.get(1).and_then(|v| v.as_str()),
                        ) {
                            let _ = self
                                .transport
                                .request_json_method(
                                    profile,
                                    reqwest::Method::PATCH,
                                    &format!("/api/sessions/{}", encode_path_segment(rsid)),
                                    Some(&serde_json::json!({ "folder": folder })),
                                )
                                .await;
                        }
                    }
                }
                self.transport
                    .request_json_method(
                        profile,
                        reqwest::Method::PUT,
                        "/api/folders/order",
                        Some(&serde_json::json!({ "order": body.get("order").cloned().unwrap_or(serde_json::json!([])) })),
                    )
                    .await
            }
            "handover_session" => {
                let source_sid = if !effective_sid.trim().is_empty() {
                    effective_sid.trim()
                } else {
                    body.get("source_session_id")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .unwrap_or("")
                };
                let target_sid = body
                    .get("target_session_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if source_sid.is_empty() || target_sid.is_empty() || source_sid == target_sid {
                    return Err(HttpStatusError {
                        status: 400,
                        method: "POST".into(),
                        path: format!("/api/sessions/{}/digest/send", encode_path_segment(source_sid)),
                        body: "handover requires distinct source_session_id and target_session_id".into(),
                    }
                    .into());
                }
                let detail = body
                    .get("detail")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("normal");
                let user_prompt = body
                    .get("user_prompt")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| serde_json::Value::String(s.to_string()))
                    .unwrap_or(serde_json::Value::Null);
                let payload = serde_json::json!({
                    "target_session_id": target_sid,
                    "detail": detail,
                    "user_prompt": user_prompt,
                });
                let src_enc = encode_path_segment(source_sid);
                let resp = self
                    .transport
                    .post_json(
                        profile,
                        &format!("/api/sessions/{}/digest/send", src_enc),
                        &payload,
                    )
                    .await?;
                if body.get("archive_source").and_then(|v| v.as_bool()) == Some(true) {
                    let _ = self
                        .transport
                        .request_json_method(
                            profile,
                            reqwest::Method::PATCH,
                            &format!("/api/sessions/{}", src_enc),
                            Some(&serde_json::json!({ "archived": true })),
                        )
                        .await;
                }
                Ok(resp)
            }
            "upsert_file" => {
                self.transport
                    .post_json(profile, &format!("/api/sessions/{}/files", sid_enc), &body)
                    .await
            }
            "delete_file" => {
                let fid = body.get("file_id").and_then(|v| v.as_str()).unwrap_or("");
                self.transport
                    .request_json_method(
                        profile,
                        reqwest::Method::DELETE,
                        &format!(
                            "/api/sessions/{}/files/{}",
                            sid_enc,
                            encode_path_segment(fid)
                        ),
                        None,
                    )
                    .await
            }
            "create_surface" => {
                self.transport
                    .post_json(profile, "/api/surfaces", &body)
                    .await
            }
            "delete_surface" => {
                let sfid = body
                    .get("surface_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                self.transport
                    .request_json_method(
                        profile,
                        reqwest::Method::DELETE,
                        &format!("/api/surfaces/{}", encode_path_segment(sfid)),
                        None,
                    )
                    .await
            }
            "create_group_chat" => {
                let mut payload = body.clone();
                if let Some(members) = payload.get_mut("members").and_then(|v| v.as_array_mut()) {
                    for m in members.iter_mut() {
                        if let Some(obj) = m.as_object_mut() {
                            if !obj.contains_key("server_identity") {
                                if let Some(sid_val) = obj.get("server_id").cloned() {
                                    obj.insert("server_identity".into(), sid_val);
                                }
                            }
                        }
                    }
                }
                self.transport
                    .post_json(profile, "/api/group-chats", &payload)
                    .await
            }
            "create_side_chat" => {
                let request_id = body
                    .get("request_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| is_valid_side_chat_id(s))
                    .map(ToString::to_string)
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                let side_chat_id = body
                    .get("side_chat_id")
                    .or_else(|| body.get("id"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| is_valid_side_chat_id(s))
                    .map(ToString::to_string)
                    .unwrap_or_else(|| {
                        format!("side_{}", &Uuid::new_v4().simple().to_string()[..10])
                    });
                let question = body
                    .get("question")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let file_ids: Option<Vec<String>> = body
                    .get("file_ids")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::trim))
                            .filter(|s| is_valid_side_chat_id(s))
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                    })
                    .filter(|v| !v.is_empty());
                if question.trim().is_empty() && file_ids.is_none() {
                    return Err(HttpStatusError {
                        status: 400,
                        method: "POST".into(),
                        path: format!("/api/sessions/{}/side-chat", sid_enc),
                        body: "side chat question must not be blank".into(),
                    }
                    .into());
                }
                let mut m = serde_json::Map::new();
                m.insert("request_id".into(), serde_json::json!(request_id));
                m.insert("question".into(), serde_json::json!(question));
                m.insert("side_chat_id".into(), serde_json::json!(side_chat_id));
                if let Some(after_req) = body
                    .get("after_request_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| is_valid_side_chat_id(s))
                {
                    m.insert("after_request_id".into(), serde_json::json!(after_req));
                }
                if let Some(fids) = file_ids {
                    m.insert("file_ids".into(), serde_json::json!(fids));
                }
                let payload = serde_json::Value::Object(m);
                self.transport
                    .post_json(
                        profile,
                        &format!("/api/sessions/{}/side-chat", sid_enc),
                        &payload,
                    )
                    .await
            }
            "secure_peer_generate_invite" => {
                let raw_endpoint = body
                    .get("endpoint")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let parsed = parse_secure_peer_endpoint(raw_endpoint).map_err(|e| {
                    HttpStatusError {
                        status: 400,
                        method: "POST".into(),
                        path: "/api/admin/secure-peers/v1/pairings".into(),
                        body: e.to_string(),
                    }
                })?;
                let (state_health_id, state_health_inst, state_saved_inst) = {
                    let st = self.state.lock();
                    (
                        st.health.as_ref().and_then(|h| h.server_identity.clone()),
                        st.health
                            .as_ref()
                            .and_then(|h| h.server_instance_id.clone()),
                        st.server_instance_id.clone(),
                    )
                };
                let expected_server_identity = body
                    .get("expected_server_identity")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .or_else(|| {
                        health
                            .and_then(|h| h.server_identity.as_deref())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                    })
                    .or_else(|| {
                        state_health_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                    })
                    .or_else(|| {
                        profile
                            .server_identity
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                    });
                let expected_server_instance_id = body
                    .get("expected_server_instance_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .or_else(|| {
                        health
                            .and_then(|h| h.server_instance_id.as_deref())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                    })
                    .or_else(|| {
                        state_health_inst
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                    })
                    .or_else(|| {
                        state_saved_inst
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                    });
                let request_id = body
                    .get("request_id")
                    .and_then(|v| v.as_str())
                    .and_then(|s| Uuid::parse_str(s.trim()).ok())
                    .filter(|u| u.get_version_num() == 4)
                    .map(|u| u.to_string())
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                let display_name: String = parsed
                    .display_name
                    .as_deref()
                    .or_else(|| body.get("display_name").and_then(|v| v.as_str()))
                    .or(Some(profile.name.as_str()))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Local Peer")
                    .chars()
                    .take(160)
                    .collect();
                let expected_ca_fingerprint = parsed
                    .expected_ca_fingerprint
                    .or_else(|| {
                        body.get("expected_ca_fingerprint")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                    });

                let mut m = serde_json::Map::new();
                m.insert("request_id".into(), serde_json::json!(request_id));
                if let Some(id) = expected_server_identity {
                    m.insert("expected_server_identity".into(), serde_json::json!(id));
                }
                if let Some(inst) = expected_server_instance_id {
                    m.insert("expected_server_instance_id".into(), serde_json::json!(inst));
                }
                m.insert("host".into(), serde_json::json!(parsed.host));
                m.insert("port".into(), serde_json::json!(parsed.port));
                m.insert("display_name".into(), serde_json::json!(display_name));
                // Matches Python SECURE_PEER_SCOPES=("teamspace.read","teamspace.write") & Rust PairReq.
                m.insert(
                    "requested_scopes".into(),
                    serde_json::json!(["teamspace.read", "teamspace.write"]),
                );
                if let Some(fp) = expected_ca_fingerprint {
                    m.insert("expected_ca_fingerprint".into(), serde_json::json!(fp));
                }
                let payload = serde_json::Value::Object(m);
                self.transport
                    .post_json(profile, "/api/admin/secure-peers/v1/pairings", &payload)
                    .await
            }
            "send_team_mail" => {
                let Some(tid) = body
                    .get("team_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Err(HttpStatusError {
                        status: 400,
                        method: "POST".into(),
                        path: "/api/team-hub/v1/teams/{team_id}/network/messages".into(),
                        body: "team_id is required to send team mail".into(),
                    }
                    .into());
                };
                let msg_body = body
                    .get("body")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if msg_body.trim().is_empty() {
                    return Err(HttpStatusError {
                        status: 400,
                        method: "POST".into(),
                        path: format!(
                            "/api/team-hub/v1/teams/{}/network/messages",
                            encode_path_segment(tid)
                        ),
                        body: "team mail body must not be blank".into(),
                    }
                    .into());
                }
                let recipients = parse_team_mail_recipients(&body);
                let title = body
                    .get("title")
                    .or_else(|| body.get("subject"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                    .filter(|s| !s.is_empty());
                let idempotency_key = if item.client_request_id.len() >= 8 {
                    item.client_request_id.clone()
                } else {
                    format!("req_{}", Uuid::new_v4().simple())
                };
                let mut m = serde_json::Map::new();
                m.insert("kind".into(), serde_json::json!("message"));
                if let Some(t) = title {
                    m.insert("title".into(), serde_json::json!(t));
                }
                m.insert("body".into(), serde_json::json!(msg_body));
                m.insert("body_format".into(), serde_json::json!("markdown"));
                m.insert("recipients".into(), serde_json::Value::Array(recipients));
                m.insert("attachment_ids".into(), serde_json::json!([]));
                m.insert("idempotency_key".into(), serde_json::json!(idempotency_key));
                let payload = serde_json::Value::Object(m);

                let team_hub_jwt = body
                    .get("team_hub_token")
                    .or_else(|| body.get("bearer_token"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .or_else(|| {
                        if ns.is_empty() {
                            return None;
                        }
                        for key in ["team_hub_access_token", "team_hub_token", "team_hub_jwt"] {
                            if let Ok(Some(v)) = self.store.get_pref(ns, key) {
                                let t = v.trim();
                                if !t.is_empty() {
                                    return Some(t.to_string());
                                }
                            }
                        }
                        None
                    });

                let tid_enc = encode_path_segment(tid);
                if let Some(jwt) = team_hub_jwt {
                    let path = format!("/api/team-hub/v1/teams/{}/network/messages", tid_enc);
                    let url = format!("{}{}", profile.server_url.trim_end_matches('/'), path);
                    let resp = self
                        .http_client
                        .post(&url)
                        .bearer_auth(&jwt)
                        .json(&payload)
                        .send()
                        .await?;
                    if !resp.status().is_success() {
                        let status = resp.status().as_u16();
                        let txt = resp.text().await.unwrap_or_default();
                        return Err(HttpStatusError {
                            status,
                            method: "POST".into(),
                            path,
                            body: txt,
                        }
                        .into());
                    }
                    Ok(resp.json().await.unwrap_or(serde_json::json!({ "ok": true })))
                } else {
                    let path = format!("/api/team-hub-server/v1/teams/{}/network/messages", tid_enc);
                    self.transport.post_json(profile, &path, &payload).await
                }
            }
            unknown => Err(HttpStatusError {
                status: 400,
                method: "OUTBOX".into(),
                path: unknown.to_string(),
                body: format!("unsupported outbox action: {}", unknown),
            }
            .into()),
        }
    }

    fn record_outbox_error_outcome(
        &self,
        ns: &str,
        item: &OutboxItem,
        status: Option<u16>,
        err_msg: &str,
        dead_lettered: &mut usize,
        last_outbox_error: &mut Option<String>,
    ) -> Result<()> {
        *last_outbox_error = Some(err_msg.to_string());
        match classify_outbox_status(status) {
            OutboxFailureKind::Terminal => {
                // Dead-letter terminal 4xx rejections so they never loop forever or poison the queue.
                let dl = serde_json::json!({
                    "client_request_id": item.client_request_id,
                    "action": item.action,
                    "session_id": item.session_id,
                    "status": status,
                    "error": err_msg,
                    "dead_lettered_at": Utc::now().to_rfc3339()
                });
                let _ = self.store.set_pref(
                    ns,
                    &format!("dead_letter:{}", item.client_request_id),
                    &dl.to_string(),
                );
                self.store.ack_outbox(&item.client_request_id)?;
                self.outbox_backoff.lock().remove(&item.client_request_id);
                self.remove_pending_optimistic_by_req(ns, &item.client_request_id);
                self.notifications.lock().push_back(serde_json::json!({
                    "kind": "outbox_dead_letter",
                    "client_request_id": item.client_request_id,
                    "action": item.action,
                    "session_id": item.session_id,
                    "status": status,
                    "error": err_msg
                }));
                *dead_lettered += 1;
            }
            OutboxFailureKind::Retryable => {
                self.store
                    .record_outbox_failure(&item.client_request_id, err_msg)?;
                let shift = (item.attempts.max(0) as u32).min(6);
                let delay = Duration::from_secs((2u64 << shift).min(120));
                self.outbox_backoff
                    .lock()
                    .insert(item.client_request_id.clone(), Instant::now() + delay);
            }
        }
        Ok(())
    }

    fn complete_outbox_success(
        &self,
        pid: &str,
        ns: &str,
        item: &OutboxItem,
        effective_sid: &str,
        response_val: Option<&serde_json::Value>,
        id_remap: &mut HashMap<String, String>,
    ) -> Result<()> {
        self.store.ack_outbox(&item.client_request_id)?;
        self.outbox_backoff.lock().remove(&item.client_request_id);
        self.remove_pending_optimistic_by_req(ns, &item.client_request_id);
        if item.action == "create_session" || item.action == "fork_session" {
            if let Some(val) = response_val {
                let local_id = if item.action == "fork_session" {
                    serde_json::from_str::<serde_json::Value>(&item.payload_json)
                        .ok()
                        .and_then(|v| {
                            v.get("local_fork_id")
                                .and_then(|s| s.as_str())
                                .map(String::from)
                        })
                        .unwrap_or_else(|| effective_sid.to_string())
                } else {
                    effective_sid.to_string()
                };
                if let Some(new_id) = val
                    .get("session")
                    .and_then(|s| s.get("id"))
                    .and_then(|v| v.as_str())
                    .or_else(|| val.get("id").and_then(|v| v.as_str()))
                {
                    if !new_id.is_empty() && new_id != local_id {
                        id_remap.insert(local_id.clone(), new_id.to_string());
                    }
                }
                let _ = self.reconcile_server_session_id(pid, ns, &local_id, val);
            }
        }
        Ok(())
    }

    async fn flush_outbox_http(
        &self,
        pid: &str,
        ns: &str,
        profile: &ServerProfile,
        health: Option<&Health>,
    ) -> Result<(usize, usize, Option<String>)> {
        let outbox = self.store.list_outbox(ns)?;
        let mut flushed = 0usize;
        let mut dead_lettered = 0usize;
        let mut last_outbox_error: Option<String> = None;
        let mut id_remap: HashMap<String, String> = HashMap::new();
        let now = Instant::now();

        for item in outbox {
            if let Some(&deadline) = self.outbox_backoff.lock().get(&item.client_request_id) {
                if now < deadline {
                    continue;
                }
            }
            let effective_sid = id_remap
                .get(&item.session_id)
                .cloned()
                .unwrap_or_else(|| item.session_id.clone());
            match self
                .dispatch_outbox_item_http(ns, profile, health, &item, &effective_sid)
                .await
            {
                Ok(val) => {
                    self.complete_outbox_success(
                        pid,
                        ns,
                        &item,
                        &effective_sid,
                        Some(&val),
                        &mut id_remap,
                    )?;
                    flushed += 1;
                }
                Err(err) => {
                    let status = err.downcast_ref::<HttpStatusError>().map(|e| e.status);
                    let msg = err.to_string();
                    self.record_outbox_error_outcome(
                        ns,
                        &item,
                        status,
                        &msg,
                        &mut dead_lettered,
                        &mut last_outbox_error,
                    )?;
                }
            }
        }
        Ok((flushed, dead_lettered, last_outbox_error))
    }

    async fn flush_outbox_quic(
        &self,
        pid: &str,
        ns: &str,
        profile: &ServerProfile,
        health: Option<&Health>,
        addr: SocketAddr,
    ) -> Result<(usize, usize, Option<String>)> {
        let outbox = self.store.list_outbox(ns)?;
        let mut flushed = 0usize;
        let mut dead_lettered = 0usize;
        let mut last_outbox_error: Option<String> = None;
        let mut id_remap: HashMap<String, String> = HashMap::new();
        let now = Instant::now();

        for item in outbox {
            if let Some(&deadline) = self.outbox_backoff.lock().get(&item.client_request_id) {
                if now < deadline {
                    continue;
                }
            }
            let effective_sid = id_remap
                .get(&item.session_id)
                .cloned()
                .unwrap_or_else(|| item.session_id.clone());
            let reply = self
                .transport
                .send_quic_control(
                    profile,
                    addr,
                    ControlCommand {
                        client_request_id: item.client_request_id.clone(),
                        action: item.action.clone(),
                        session_id: effective_sid.clone(),
                        body_json: item.payload_json.as_bytes().to_vec(),
                        auth_token: profile.access_token.clone(),
                    },
                )
                .await;
            match reply {
                Ok(r) if r.ok => {
                    let parsed_val = if !r.body_json.is_empty() {
                        serde_json::from_slice::<serde_json::Value>(&r.body_json).ok()
                    } else {
                        None
                    };
                    self.complete_outbox_success(
                        pid,
                        ns,
                        &item,
                        &effective_sid,
                        parsed_val.as_ref(),
                        &mut id_remap,
                    )?;
                    flushed += 1;
                }
                Ok(r) => {
                    // Older/partial QUIC control servers reject HTTP-only actions (such as
                    // handover_session and queue edit/reorder/steer) with 400 "unknown control action".
                    // Fall back to HTTP dispatch instead of dead-lettering them, while keeping
                    // genuine 400 validation errors terminal.
                    let unknown_action = r.status_code == 400
                        && r.error
                            .to_ascii_lowercase()
                            .contains("unknown control action");
                    if unknown_action && !profile.server_url.trim().is_empty() {
                        match self
                            .dispatch_outbox_item_http(ns, profile, health, &item, &effective_sid)
                            .await
                        {
                            Ok(val) => {
                                self.complete_outbox_success(
                                    pid,
                                    ns,
                                    &item,
                                    &effective_sid,
                                    Some(&val),
                                    &mut id_remap,
                                )?;
                                flushed += 1;
                            }
                            Err(err) => {
                                let status = err.downcast_ref::<HttpStatusError>().map(|e| e.status);
                                let msg = err.to_string();
                                self.record_outbox_error_outcome(
                                    ns,
                                    &item,
                                    status,
                                    &msg,
                                    &mut dead_lettered,
                                    &mut last_outbox_error,
                                )?;
                            }
                        }
                    } else {
                        let status = if r.status_code > 0 {
                            Some(r.status_code as u16)
                        } else {
                            None
                        };
                        let err_msg = if r.error.is_empty() {
                            format!("QUIC control error (status {})", r.status_code)
                        } else {
                            r.error
                        };
                        self.record_outbox_error_outcome(
                            ns,
                            &item,
                            status,
                            &err_msg,
                            &mut dead_lettered,
                            &mut last_outbox_error,
                        )?;
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    self.record_outbox_error_outcome(
                        ns,
                        &item,
                        None,
                        &msg,
                        &mut dead_lettered,
                        &mut last_outbox_error,
                    )?;
                }
            }
        }
        Ok((flushed, dead_lettered, last_outbox_error))
    }

    async fn sync_auxiliary_state_http(
        &self,
        ns: &str,
        profile: &ServerProfile,
        fence: &ProfileScopeFence,
        active_sid: Option<&str>,
    ) {
        if profile.server_url.trim().is_empty() {
            return;
        }
        if let Ok(cat) = self.transport.fetch_runtime_catalog(profile).await {
            if fence.matches(&self.state.lock().scope) {
                if let Ok(raw) = serde_json::to_string(&cat) {
                    let _ = self.store.set_pref(ns, "runtime_catalog", &raw);
                }
                self.state.lock().runtime_catalog = Some(cat);
            }
        }
        if let Ok(Some(order)) = self.transport.fetch_folder_order_legacy(profile).await {
            if fence.matches(&self.state.lock().scope) {
                if let Ok(raw) = serde_json::to_string(&order) {
                    let _ = self.store.set_pref(ns, "folder_order", &raw);
                }
                self.state.lock().folder_order = order;
            }
        }
        if let Ok(jobs) = self.transport.fetch_jobs_legacy(profile).await {
            if fence.matches(&self.state.lock().scope) {
                for j in &jobs {
                    let _ = self.store.upsert_job(ns, j);
                }
            }
        }
        if let Ok(surfaces) = self.transport.fetch_surfaces_legacy(profile).await {
            if fence.matches(&self.state.lock().scope) {
                for s in &surfaces {
                    let _ = self.store.upsert_surface(ns, s);
                }
            }
        }
        if let Ok(groups) = self.transport.fetch_group_chats_legacy(profile).await {
            if fence.matches(&self.state.lock().scope) {
                for g in &groups {
                    let _ = self.store.upsert_group_chat(ns, g);
                }
            }
        }
        if let Some(sid) = active_sid {
            if let Ok(q) = self.transport.fetch_session_queue_legacy(profile, sid).await {
                if fence.matches(&self.state.lock().scope) {
                    let _ = self.store.replace_queued_turns(ns, sid, &q);
                }
            }
            if let Ok(pins) = self.transport.fetch_session_pins_legacy(profile, sid).await {
                if fence.matches(&self.state.lock().scope) {
                    for p in &pins {
                        let _ = self.store.upsert_pin(ns, p);
                    }
                }
            }
            if let Ok(files) = self.transport.fetch_session_files_legacy(profile, sid).await {
                if fence.matches(&self.state.lock().scope) {
                    for f in &files {
                        let _ = self.store.upsert_file(ns, f);
                    }
                }
            }
            if let Ok(canvases) = self.transport.fetch_session_canvases_legacy(profile, sid).await {
                if fence.matches(&self.state.lock().scope) {
                    for c in &canvases {
                        let _ = self.store.upsert_canvas(ns, c);
                    }
                }
            }
            if let Ok(sides) = self
                .transport
                .fetch_session_side_chats_legacy(profile, sid)
                .await
            {
                if fence.matches(&self.state.lock().scope) {
                    for sc in &sides {
                        let _ = self.store.upsert_side_chat(ns, sc);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn sync_quic_path(
        &self,
        fence: &ProfileScopeFence,
        pid: &str,
        profile: &mut ServerProfile,
        ns: &mut String,
        addr: SocketAddr,
        mut health: Option<Health>,
        active_sid: Option<String>,
        secondary_sid: Option<String>,
        mut saved_instance_id: Option<String>,
    ) -> Result<serde_json::Value> {
        let mut flushed = 0usize;
        let mut dead_lettered = 0usize;
        let mut last_outbox_error: Option<String> = None;
        let health_verified_upfront = health.is_some();

        if health_verified_upfront {
            let (f, dl, err) = self
                .flush_outbox_quic(pid, ns, profile, health.as_ref(), addr)
                .await?;
            flushed += f;
            dead_lettered += dl;
            if err.is_some() {
                last_outbox_error = err;
            }
            if !fence.matches(&self.state.lock().scope) {
                return Ok(serde_json::json!({ "dropped_stale_scope": true }));
            }
        }

        let mut prev_sessions: HashMap<String, Session> = self
            .store
            .list_sessions(ns)?
            .into_iter()
            .map(|s| (s.id.clone(), s))
            .collect();
        let mut cur_lsn = self.store.get_profile_lsn(pid)?;
        let is_cold_catchup = cur_lsn == 0 && prev_sessions.is_empty();

        // Reload active/secondary in case create_session reconciliation remapped an ID.
        let (eff_active_sid, eff_secondary_sid) = {
            let st = self.state.lock();
            (
                st.active_session_id.clone().or(active_sid),
                st.secondary_session_id.clone().or(secondary_sid),
            )
        };
        let mut cursor_map: HashMap<String, i64> = HashMap::new();
        if let Some(ref sid) = eff_active_sid {
            cursor_map.insert(sid.clone(), self.store.max_local_event_seq(ns, sid).unwrap_or(0));
        }
        if let Some(ref sid2) = eff_secondary_sid {
            cursor_map
                .entry(sid2.clone())
                .or_insert_with(|| self.store.max_local_event_seq(ns, sid2).unwrap_or(0));
        }

        let mut sessions_synced = 0usize;
        let mut events_synced = 0usize;
        let mut pages_fetched = 0usize;
        let mut rewound = false;
        let mut seen_reasoning_sids: HashSet<String> = HashSet::new();
        let threshold = self.transport.bw.lock().skeleton_threshold_bytes() as usize;

        for _ in 0..200 {
            let cursors: Vec<(String, i64)> =
                cursor_map.iter().map(|(k, v)| (k.clone(), *v)).collect();
            let delta = self
                .transport
                .sync_quic_delta(profile, addr, cur_lsn, cursors)
                .await?;

            if !fence.matches(&self.state.lock().scope) {
                return Ok(serde_json::json!({ "dropped_stale_scope": true }));
            }

            if let Some(delta_h) = delta
                .health_json
                .as_deref()
                .and_then(|b| serde_json::from_slice::<Health>(b).ok())
            {
                self.verify_or_pin_server_identity(
                    profile,
                    ns,
                    delta_h.server_identity.as_deref(),
                )?;
                if let Some(ref remote_inst) = delta_h.server_instance_id {
                    let trimmed = remote_inst.trim();
                    if !trimmed.is_empty() {
                        let changed = saved_instance_id
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .map(|old| old != trimmed)
                            .unwrap_or(false);
                        let _ = self.store.set_pref(pid, "server_instance_id", trimmed);
                        self.state.lock().server_instance_id = Some(trimmed.to_string());
                        saved_instance_id = Some(trimmed.to_string());
                        if changed && !rewound {
                            cur_lsn = 0;
                            self.store.set_profile_lsn(pid, 0)?;
                            for v in cursor_map.values_mut() {
                                *v = 0;
                            }
                            rewound = true;
                            health = Some(delta_h);
                            continue;
                        }
                    }
                }
                health = Some(delta_h);
            }

            // Detect LSN regression / server rewind and restart cleanly from LSN 0.
            if cur_lsn > 0 && delta.server_global_lsn < cur_lsn && !rewound {
                cur_lsn = 0;
                self.store.set_profile_lsn(pid, 0)?;
                for v in cursor_map.values_mut() {
                    *v = 0;
                }
                rewound = true;
                continue;
            }

            pages_fetched += 1;
            for raw_s in &delta.session_upserts_json {
                if let Ok(mut sess) = serde_json::from_slice::<Session>(raw_s) {
                    normalize_session_live_state(&mut sess, health.as_ref());
                    self.emit_session_summary_notifications(
                        ns,
                        eff_active_sid.as_deref(),
                        &prev_sessions,
                        &sess,
                        is_cold_catchup,
                    );
                    self.store.upsert_session(ns, &sess)?;
                    prev_sessions.insert(sess.id.clone(), sess);
                    sessions_synced += 1;
                }
            }
            for del_sid in &delta.session_deletes {
                let _ = self.store.delete_session(ns, del_sid);
                self.prune_session_caches(pid, ns, del_sid);
                prev_sessions.remove(del_sid);
                let mut st = self.state.lock();
                if st.active_session_id.as_deref() == Some(del_sid.as_str()) {
                    st.active_session_id = None;
                }
                if st.secondary_session_id.as_deref() == Some(del_sid.as_str()) {
                    st.secondary_session_id = None;
                }
            }

            let mut parsed_events = Vec::new();
            for raw_e in &delta.events_json {
                if let Ok(mut ev) = serde_json::from_slice::<Event>(raw_e) {
                    if ev.event_type == "reasoning_summary_stream" {
                        let sid = ev.session_id.clone();
                        seen_reasoning_sids.insert(sid.clone());
                        self.update_live_reasoning_stream(ns, &sid, Some(ev));
                        continue;
                    }
                    if !is_cold_catchup
                        && ev.event_type == "turn_finished"
                        && self.should_notify_persisted(
                            ns,
                            &format!("turn:{}", ev.session_id),
                            ev.seq,
                        )
                    {
                        self.notifications.lock().push_back(serde_json::json!({
                            "kind": "turn_finished",
                            "session_id": ev.session_id,
                            "seq": ev.seq
                        }));
                    }
                    if let Some((_sha, blob)) = compact_event_for_bandwidth(&mut ev, threshold) {
                        let _ = self.store.put_blob(&blob, Some("text/plain"));
                    }
                    let entry = cursor_map.entry(ev.session_id.clone()).or_insert(0);
                    if ev.seq > *entry {
                        *entry = ev.seq;
                    }
                    parsed_events.push(ev);
                }
            }
            events_synced += self.store.upsert_events(ns, &parsed_events)?;
            for ev in &parsed_events {
                if ev.event_type == "history_rewound" {
                    let prefix = format!("{}:", ev.session_id);
                    self.md_caches
                        .lock()
                        .retain(|(p, k), _| !(p == pid && k.starts_with(&prefix)));
                }
            }

            let prev_page_lsn = cur_lsn;
            cur_lsn = delta.server_global_lsn;
            let no_progress = delta.session_upserts_json.is_empty()
                && delta.session_deletes.is_empty()
                && delta.events_json.is_empty()
                && cur_lsn == prev_page_lsn;
            if !delta.has_more || no_progress {
                for sid in cursor_map.keys() {
                    if !seen_reasoning_sids.contains(sid) {
                        self.update_live_reasoning_stream(ns, sid, None);
                    }
                }
                break;
            }
        }

        // Commit final global LSN only after draining all `has_more` pages.
        self.store.set_profile_lsn(pid, cur_lsn)?;

        if !health_verified_upfront && fence.matches(&self.state.lock().scope) {
            let (f, dl, err) = self
                .flush_outbox_quic(pid, ns, profile, health.as_ref(), addr)
                .await?;
            flushed += f;
            dead_lettered += dl;
            if err.is_some() {
                last_outbox_error = err;
            }
            if !fence.matches(&self.state.lock().scope) {
                return Ok(serde_json::json!({ "dropped_stale_scope": true }));
            }
        }

        // Auto-select first non-archived session on initial sync and fetch its full history.
        let mut chosen_sid = self.state.lock().active_session_id.clone();
        if chosen_sid.is_none() {
            let all_sessions = self.store.list_sessions(ns)?;
            if let Some(first) = all_sessions.into_iter().find(|s| !s.archived) {
                chosen_sid = Some(first.id.clone());
                self.state.lock().active_session_id = chosen_sid.clone();
                if first.latest_event_seq > 0
                    && self.store.max_local_event_seq(ns, &first.id).unwrap_or(0) == 0
                {
                    let mut after = 0i64;
                    for _ in 0..50 {
                        let Ok(ev_delta) = self
                            .transport
                            .sync_quic_delta(profile, addr, cur_lsn, vec![(first.id.clone(), after)])
                            .await
                        else {
                            break;
                        };
                        if !fence.matches(&self.state.lock().scope) {
                            return Ok(serde_json::json!({ "dropped_stale_scope": true }));
                        }
                        let mut extra = Vec::new();
                        let mut max_seq = after;
                        for raw_e in &ev_delta.events_json {
                            if let Ok(mut ev) = serde_json::from_slice::<Event>(raw_e) {
                                if ev.event_type == "reasoning_summary_stream" {
                                    self.update_live_reasoning_stream(ns, &first.id, Some(ev));
                                    continue;
                                }
                                if ev.seq > max_seq {
                                    max_seq = ev.seq;
                                }
                                if let Some((_sha, blob)) =
                                    compact_event_for_bandwidth(&mut ev, threshold)
                                {
                                    let _ = self.store.put_blob(&blob, Some("text/plain"));
                                }
                                extra.push(ev);
                            }
                        }
                        events_synced += self.store.upsert_events(ns, &extra)?;
                        if !ev_delta.has_more || max_seq <= after {
                            break;
                        }
                        after = max_seq;
                    }
                }
            }
        }

        self.sync_auxiliary_state_http(ns, profile, fence, chosen_sid.as_deref())
            .await;

        if !fence.matches(&self.state.lock().scope) {
            return Ok(serde_json::json!({ "dropped_stale_scope": true }));
        }
        {
            let mut st = self.state.lock();
            st.connection_state = ConnectionState::Online;
            st.health = health;
            st.last_error = last_outbox_error;
            st.quic_failures = 0;
            st.quic_backoff_until = None;
        }
        Ok(serde_json::json!({
            "transport": "adk2_quic",
            "server_global_lsn": cur_lsn,
            "pages_fetched": pages_fetched,
            "sessions_synced": sessions_synced,
            "events_synced": events_synced,
            "outbox_flushed": flushed,
            "outbox_dead_lettered": dead_lettered
        }))
    }

    async fn sync_legacy_http_path(
        &self,
        fence: &ProfileScopeFence,
        pid: &str,
        profile: &ServerProfile,
        ns: &str,
        health: Option<Health>,
        active_sid: Option<String>,
        secondary_sid: Option<String>,
    ) -> Result<serde_json::Value> {
        let (flushed, dead_lettered, last_outbox_error) =
            self.flush_outbox_http(pid, ns, profile, health.as_ref()).await?;
        if !fence.matches(&self.state.lock().scope) {
            return Ok(serde_json::json!({ "dropped_stale_scope": true }));
        }

        let prev_sessions: HashMap<String, Session> = self
            .store
            .list_sessions(ns)?
            .into_iter()
            .map(|s| (s.id.clone(), s))
            .collect();
        let is_cold_catchup = prev_sessions.is_empty();

        let mut sessions = self.transport.fetch_sessions_legacy(profile).await?;
        if !fence.matches(&self.state.lock().scope) {
            return Ok(serde_json::json!({ "dropped_stale_scope": true }));
        }

        // Prune server-deleted sessions while keeping any locally created offline sessions still pending in outbox.
        let server_ids: HashSet<String> = sessions.iter().map(|s| s.id.clone()).collect();
        let pending_creates: HashSet<String> = self
            .store
            .list_outbox(ns)?
            .into_iter()
            .filter(|item| item.action == "create_session" || item.action == "fork_session")
            .map(|item| item.session_id)
            .collect();
        for old_sid in prev_sessions.keys() {
            if !server_ids.contains(old_sid) && !pending_creates.contains(old_sid) {
                let _ = self.store.delete_session(ns, old_sid);
                self.prune_session_caches(pid, ns, old_sid);
                let mut st = self.state.lock();
                if st.active_session_id.as_deref() == Some(old_sid.as_str()) {
                    st.active_session_id = None;
                }
                if st.secondary_session_id.as_deref() == Some(old_sid.as_str()) {
                    st.secondary_session_id = None;
                }
            }
        }

        let eff_active_sid = self.state.lock().active_session_id.clone().or(active_sid);
        let eff_secondary_sid = self
            .state
            .lock()
            .secondary_session_id
            .clone()
            .or(secondary_sid);
        for sess in &mut sessions {
            normalize_session_live_state(sess, health.as_ref());
            self.emit_session_summary_notifications(
                ns,
                eff_active_sid.as_deref(),
                &prev_sessions,
                sess,
                is_cold_catchup,
            );
            self.store.upsert_session(ns, sess)?;
        }

        let target_sid = if let Some(sid) = eff_active_sid {
            Some(sid)
        } else {
            let first = sessions.iter().find(|s| !s.archived).map(|s| s.id.clone());
            self.state.lock().active_session_id = first.clone();
            first
        };

        let threshold = self.transport.bw.lock().skeleton_threshold_bytes() as usize;
        let mut sync_targets: Vec<String> = Vec::new();
        if let Some(ref sid) = target_sid {
            sync_targets.push(sid.clone());
        }
        if let Some(ref sid2) = eff_secondary_sid {
            if !sync_targets.iter().any(|s| s == sid2) {
                sync_targets.push(sid2.clone());
            }
        }

        let mut events_synced = 0usize;
        for sid in &sync_targets {
            let after = self.store.max_local_event_seq(ns, sid).unwrap_or(0);
            let (mut evs, reasoning_snap) = self
                .transport
                .fetch_session_events_with_reasoning_legacy(profile, sid, after, 200)
                .await?;
            if !fence.matches(&self.state.lock().scope) {
                return Ok(serde_json::json!({ "dropped_stale_scope": true }));
            }
            self.update_live_reasoning_stream(ns, sid, reasoning_snap);
            for ev in &mut evs {
                if let Some((_sha, blob)) = compact_event_for_bandwidth(ev, threshold) {
                    let _ = self.store.put_blob(&blob, Some("text/plain"));
                }
            }
            events_synced += self.store.upsert_events(ns, &evs)?;
            if evs.iter().any(|ev| ev.event_type == "history_rewound") {
                let prefix = format!("{}:", sid);
                self.md_caches
                    .lock()
                    .retain(|(p, k), _| !(p == pid && k.starts_with(&prefix)));
            }
        }

        self.sync_auxiliary_state_http(ns, profile, fence, target_sid.as_deref())
            .await;

        if !fence.matches(&self.state.lock().scope) {
            return Ok(serde_json::json!({ "dropped_stale_scope": true }));
        }
        {
            let mut st = self.state.lock();
            st.connection_state = ConnectionState::Online;
            st.health = health;
            st.last_error = last_outbox_error;
            self.transport.metrics.lock().transport = TransportKind::LegacyHttpWs;
        }
        Ok(serde_json::json!({
            "transport": "legacy_http_ws",
            "sessions_synced": sessions.len(),
            "events_synced": events_synced,
            "outbox_flushed": flushed,
            "outbox_dead_lettered": dead_lettered
        }))
    }

    fn sync_active_profile(&self) -> Result<serde_json::Value> {
        let (fence, active_sid, secondary_sid, saved_instance_id, quic_backoff_until) = {
            let mut st = self.state.lock();
            st.connection_state = ConnectionState::Connecting;
            (
                st.scope.clone(),
                st.active_session_id.clone(),
                st.secondary_session_id.clone(),
                st.server_instance_id.clone(),
                st.quic_backoff_until,
            )
        };
        let pid = fence.profile_id.clone();
        let mut profile = self
            .store
            .list_profiles()?
            .into_iter()
            .find(|p| p.id == pid)
            .ok_or_else(|| anyhow!("active profile not found: {}", pid))?;
        let mut ns = cache_namespace_for_profile(&profile);

        let result: Result<serde_json::Value> = self.rt.block_on(async {
            let quic_allowed = profile.preferred_transport == TransportKind::Adk2Quic
                && !is_hub_proxied_url(&profile.server_url);
            let quic_in_backoff = quic_backoff_until
                .map(|until| Instant::now() < until)
                .unwrap_or(false);

            // 1. Fetch HTTP `/api/health` when `server_url` is configured; verify/pin `server_identity`,
            //    extract TLS cert fingerprint, and check `server_instance_id` restart resets.
            let mut health: Option<Health> = None;
            let mut health_err: Option<anyhow::Error> = None;
            if !profile.server_url.trim().is_empty() {
                match self.transport.fetch_health(&profile).await {
                    Ok(h) => {
                        if !fence.matches(&self.state.lock().scope) {
                            return Ok(serde_json::json!({ "dropped_stale_scope": true }));
                        }
                        self.verify_or_pin_server_identity(
                            &mut profile,
                            &mut ns,
                            h.server_identity.as_deref(),
                        )?;
                        if profile.cert_fingerprint_sha256.is_none() {
                            if let Some(fp) = extract_quic_cert_fp_from_health(&h) {
                                profile.cert_fingerprint_sha256 = Some(fp);
                                let _ = self.store.upsert_profile(&profile);
                            }
                        }
                        if let Some(ref remote_inst) = h.server_instance_id {
                            let trimmed = remote_inst.trim();
                            if !trimmed.is_empty() {
                                let changed = saved_instance_id
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                    .map(|old| old != trimmed)
                                    .unwrap_or(false);
                                if changed {
                                    self.store.set_profile_lsn(&pid, 0)?;
                                }
                                let _ = self.store.set_pref(&pid, "server_instance_id", trimmed);
                                self.state.lock().server_instance_id = Some(trimmed.to_string());
                            }
                        }
                        health = Some(h);
                    }
                    Err(e) => {
                        // Do not swallow HTTP 401 unauthorized or fall through when QUIC isn't configured.
                        let is_auth_err = e
                            .downcast_ref::<HttpStatusError>()
                            .map(|he| he.status == 401 || he.status == 403)
                            .unwrap_or(false);
                        if is_auth_err || !quic_allowed || profile.quic_addr.is_none() {
                            return Err(e);
                        }
                        health_err = Some(e);
                    }
                }
            }

            // 2. Attempt ADK2 QUIC when allowed, not in backoff, and either configured or advertised by health.
            if quic_allowed && !quic_in_backoff {
                let raw_quic_target: Option<String> = if let Some(ref q) = profile.quic_addr {
                    let trimmed = q.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    }
                } else if let Some(ref h) = health {
                    if quic_advertised_available(h) {
                        h.quic_port.and_then(|qp| {
                            if qp == 0 {
                                return None;
                            }
                            reqwest::Url::parse(&profile.server_url).ok().and_then(|u| {
                                u.host_str().map(|host| {
                                    if host.contains(':') && !host.starts_with('[') {
                                        format!("[{}]:{}", host, qp)
                                    } else {
                                        format!("{}:{}", host, qp)
                                    }
                                })
                            })
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some(target) = raw_quic_target {
                    let connect_res = async {
                        let addrs = resolve_socket_addrs(&target).await?;
                        self.transport
                            .connect_quic_any(&addrs, profile.cert_fingerprint_sha256.clone())
                            .await
                    }
                    .await;
                    match connect_res {
                        Ok(addr) => {
                            match self
                                .sync_quic_path(
                                    &fence,
                                    &pid,
                                    &mut profile,
                                    &mut ns,
                                    addr,
                                    health.clone(),
                                    active_sid.clone(),
                                    secondary_sid.clone(),
                                    saved_instance_id.clone(),
                                )
                                .await
                            {
                                Ok(val) => return Ok(val),
                                Err(err) => {
                                    let msg = err.to_string();
                                    let hard_fail = msg.contains("server_identity mismatch")
                                        || msg.contains("cache merge collision")
                                        || msg.contains("Unauthorized (401)");
                                    if hard_fail || health.is_none() {
                                        return Err(err);
                                    }
                                    // Unreachable/failed QUIC with healthy HTTP -> backoff circuit-breaker + Legacy HTTP fallback.
                                    let mut st = self.state.lock();
                                    if fence.matches(&st.scope) {
                                        st.quic_failures = st.quic_failures.saturating_add(1);
                                        let delay = Duration::from_secs(
                                            (5u64 << st.quic_failures.min(5)).min(300),
                                        );
                                        st.quic_backoff_until = Some(Instant::now() + delay);
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            if health.is_none() {
                                return Err(health_err.unwrap_or(err));
                            }
                            let mut st = self.state.lock();
                            if fence.matches(&st.scope) {
                                st.quic_failures = st.quic_failures.saturating_add(1);
                                let delay =
                                    Duration::from_secs((5u64 << st.quic_failures.min(5)).min(300));
                                st.quic_backoff_until = Some(Instant::now() + delay);
                            }
                        }
                    }
                }
            }

            // 3. Legacy AgentsServer HTTP/1.1 + ETag 304 compatibility path
            self.sync_legacy_http_path(
                &fence,
                &pid,
                &profile,
                &ns,
                health,
                active_sid,
                secondary_sid,
            )
            .await
        });

        match result {
            Ok(val) => {
                self.bump();
                Ok(val)
            }
            Err(err) => {
                // Re-check ProfileScopeFence before mutating error/offline state so a stale profile
                // sync failure never overwrites a newly selected profile's state.
                let mut st = self.state.lock();
                if fence.matches(&st.scope) {
                    st.connection_state = ConnectionState::Offline;
                    st.last_error = Some(err.to_string());
                }
                drop(st);
                self.bump();
                Err(err)
            }
        }
    }

    pub fn snapshot(&self) -> Result<EngineSnapshot> {
        let (
            theme,
            pid,
            active_sid,
            secondary_sid,
            active_term_id,
            conn_state,
            health,
            runtime_catalog,
            folder_order,
            last_error,
        ) = {
            let st = self.state.lock();
            (
                st.theme.clone(),
                st.scope.profile_id.clone(),
                st.active_session_id.clone(),
                st.secondary_session_id.clone(),
                st.active_terminal_id.clone(),
                st.connection_state,
                st.health.clone(),
                st.runtime_catalog.clone(),
                st.folder_order.clone(),
                st.last_error.clone(),
            )
        };

        let mut profiles = self.store.list_profiles()?;
        let ns = if pid.is_empty() {
            String::new()
        } else {
            profiles
                .iter()
                .find(|p| p.id == pid)
                .map(cache_namespace_for_profile)
                .unwrap_or_else(|| pid.clone())
        };
        // load-bearing: never leak plaintext access_token over C-ABI/JNI/N-API snapshots.
        for p in &mut profiles {
            p.access_token.clear();
        }

        let mut sessions = if ns.is_empty() {
            Vec::new()
        } else {
            self.store.list_sessions(&ns)?
        };
        for s in &mut sessions {
            normalize_session_live_state(s, health.as_ref());
        }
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

        if !ns.is_empty() {
            if let Some(ref sid) = active_sid {
                let active_sess = sessions.iter().find(|s| &s.id == sid);
                let backend = active_sess.map(|s| s.backend).unwrap_or(Backend::Claude);
                let running = active_sess.is_some_and(|s| s.running);
                let persisted = self.store.load_events_page(&ns, sid, None, 200)?;
                let events = self.merge_optimistic_events(&ns, sid, persisted, running);
                timeline = project_semantic_timeline(&events, backend);

                let mut caches = self.md_caches.lock();
                for row in &timeline.rows {
                    if let crate::timeline::TimelineRow::AssistantMessage { seq, text, .. } = row {
                        let cache = caches
                            .entry((pid.clone(), format!("{}:{}", sid, seq)))
                            .or_default();
                        rendered_markdown_by_seq.insert(*seq, cache.update(text));
                    }
                }
                for row in &timeline.rows {
                    if let crate::timeline::TimelineRow::ReasoningTrace { seq, body, .. } = row {
                        if !rendered_markdown_by_seq.contains_key(seq) {
                            let cache = caches
                                .entry((pid.clone(), format!("{}:reasoning:{}", sid, seq)))
                                .or_default();
                            rendered_markdown_by_seq.insert(*seq, cache.update(body));
                        }
                    }
                }
                drop(caches);

                queued_turns = self.store.list_queued_turns(&ns, sid)?;
                pins = self.store.list_pins(&ns, sid)?;
                files = self.store.list_files(&ns, sid)?;
                canvases = self.store.list_canvases(&ns, sid)?;
                side_chats = self.store.list_side_chats(&ns, sid)?;
                draft = self
                    .store
                    .get_pref(&ns, &format!("draft:{}", sid))?
                    .unwrap_or_default();
            }

            if let Some(tid) = active_term_id.as_ref().or(active_sid.as_ref()) {
                let mut terms = self.terminals.lock();
                if let Some(vt) = terms.get_mut(&(pid.clone(), tid.clone())) {
                    terminal = Some(vt.take_diff(true));
                }
            }

            if let Some(ref sid2) = secondary_sid {
                let sec_sess = sessions.iter().find(|s| &s.id == sid2);
                let backend2 = sec_sess.map(|s| s.backend).unwrap_or(Backend::Claude);
                let running2 = sec_sess.is_some_and(|s| s.running);
                let persisted2 = self.store.load_events_page(&ns, sid2, None, 200)?;
                let events2 = self.merge_optimistic_events(&ns, sid2, persisted2, running2);
                secondary_timeline = project_semantic_timeline(&events2, backend2);
                let mut caches = self.md_caches.lock();
                for row in &secondary_timeline.rows {
                    if let crate::timeline::TimelineRow::AssistantMessage { seq, text, .. } = row {
                        let cache = caches
                            .entry((pid.clone(), format!("{}:{}", sid2, seq)))
                            .or_default();
                        secondary_rendered_markdown_by_seq.insert(*seq, cache.update(text));
                    }
                }
                for row in &secondary_timeline.rows {
                    if let crate::timeline::TimelineRow::ReasoningTrace { seq, body, .. } = row {
                        if !secondary_rendered_markdown_by_seq.contains_key(seq) {
                            let cache = caches
                                .entry((pid.clone(), format!("{}:reasoning:{}", sid2, seq)))
                                .or_default();
                            secondary_rendered_markdown_by_seq.insert(*seq, cache.update(body));
                        }
                    }
                }
            }
        }

        let (jobs, surfaces, group_chats, team_mail, secure_peers, outbox_count) = if ns.is_empty()
        {
            (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), 0)
        } else {
            (
                self.store.list_jobs(&ns)?,
                self.store.list_surfaces(&ns)?,
                self.store.list_group_chats(&ns)?,
                self.store.list_team_mail(&ns)?,
                self.store.list_secure_peers(&ns)?,
                self.store.list_outbox(&ns)?.len(),
            )
        };
        let metrics = self.transport.metrics.lock().clone();
        let bandwidth_mode = self.transport.bw.lock().mode;

        Ok(EngineSnapshot {
            revision: self.revision(),
            theme,
            bandwidth_mode,
            connection_state: conn_state,
            active_profile_id: if pid.is_empty() { None } else { Some(pid) },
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
            runtime_catalog: runtime_catalog
                .unwrap_or(RuntimeCatalogSnapshot { backends: Vec::new() }),
            last_error,
        })
    }

    /// Populates an isolated visual-showcase dataset ONLY when explicitly invoked by the
    /// screenshot QA harness (`--showcase` / `--screenshot-dir`), never during normal user launch.
    fn seed_visual_showcase(&self) -> Result<()> {
        let (pid, ns, _) = self.active_profile_and_ns()?;
        if ns.is_empty() {
            anyhow::bail!("no active profile selected");
        }
        let now = Utc::now().to_rfc3339();
        let folder_order = vec![
            "General".to_string(),
            "Workspace".to_string(),
            "AgentsDock".to_string(),
            "AgentsDock/Rust v2".to_string(),
        ];
        self.store
            .set_pref(&ns, "folder_order", &serde_json::to_string(&folder_order)?)?;
        self.state.lock().folder_order = folder_order;

        let demo_sessions = vec![
            Session {
                id: "019f7cf2-e41a".into(),
                title: "Benchmark Overview".into(),
                folder: Some("General".into()),
                cwd: Some("/workspace/demo-project".into()),
                backend: Backend::Codex,
                model: Some("gpt-5".into()),
                effort: Some("high".into()),
                permission_mode: Some("full_access".into()),
                system_prompt: Some("Keep diffs surgical and verify tests.".into()),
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
                cwd: Some("/workspace/agentsdock".into()),
                backend: Backend::Cursor,
                model: Some("default".into()),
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
                cwd: Some("/workspace/agentsdock/server".into()),
                backend: Backend::Codex,
                model: Some("gpt-5".into()),
                effort: Some("high".into()),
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
                cwd: Some("/workspace/agentsdock/v2".into()),
                backend: Backend::Gemini,
                model: Some("gemini-2.5-pro".into()),
                effort: Some("high".into()),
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
                id: "sess_demo_claude".into(),
                title: "Docs Refactor".into(),
                folder: Some("Workspace".into()),
                cwd: Some("/workspace/docs".into()),
                backend: Backend::Claude,
                model: Some("claude-opus-4-6".into()),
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
                cwd: Some("/workspace/archive".into()),
                backend: Backend::Claude,
                model: Some("claude-sonnet-4-6".into()),
                archived: true,
                latest_event_seq: 1,
                latest_event_at: Some(now.clone()),
                created_at: Some(now.clone()),
                updated_at: Some(now.clone()),
                ..Default::default()
            },
        ];

        for s in &demo_sessions {
            self.store.upsert_session(&ns, s)?;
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
                event_type: "assistant_text".into(),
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
                event_type: "subagent_state".into(),
                ts: now.clone(),
                run_id: Some("run_01".into()),
                subagent_id: Some("Repo Scout".into()),
                extra: std::collections::BTreeMap::from([(
                    "subagent_status".into(),
                    serde_json::json!("completed"),
                )]),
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
        self.store.upsert_events(&ns, &events)?;

        // Secondary chat events for Split Pane verification
        let sec_events = vec![
            Event {
                seq: 1,
                id: "evt_s1".into(),
                session_id: "sess_server_v2".into(),
                event_type: "turn_started".into(),
                ts: now.clone(),
                backend: Some(Backend::Codex),
                prompt: Some("Inspect Hub 7850 QUIC & HTTP metrics.".into()),
                ..Default::default()
            },
            Event {
                seq: 2,
                id: "evt_s2".into(),
                session_id: "sess_server_v2".into(),
                event_type: "assistant_text".into(),
                ts: now.clone(),
                backend: Some(Backend::Codex),
                text: Some("Hub `7850` is **Online** (`11.2 MiB` RSS, QUIC UDP `7852`, 1,000-agent aggregator ready).".into()),
                ..Default::default()
            },
        ];
        self.store.upsert_events(&ns, &sec_events)?;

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
            self.store.upsert_file(&ns, f)?;
        }

        // Queued turn, pin, job, side chat, team mail, terminal output
        self.store.replace_queued_turns(
            &ns,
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
            &ns,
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
            &ns,
            &Job {
                id: "job_demo_1".into(),
                session_id: "019f7cf2-e41a".into(),
                title: "Hourly 1000-Agent Fleet Health Check".into(),
                prompt: "Verify QUIC RTT and RSS across all connected nodes".into(),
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
            &ns,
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
            &ns,
            &TeamMailMessage {
                id: "mail_demo_1".into(),
                team_id: "default".into(),
                thread_id: "thr_demo_1".into(),
                sender: "worker-node-01".into(),
                recipient: "@@bulletin".into(),
                subject: "Rust Hub v2 Benchmark Passed".into(),
                body: "1,000 live agents synced in 23.4ms over ADK2 QUIC (42.0 KiB total wire).".into(),
                created_at: now.clone(),
                read: false,
                dismissed: false,
            },
        )?;
        self.store.upsert_surface(
            &ns,
            &Surface {
                id: "surf_term_1".into(),
                kind: "terminal".into(),
                name: Some("dev-host shell".into()),
                folder: "AgentsDock".into(),
                cwd: Some("/workspace/agentsdock/v2".into()),
                url: None,
                page_title: None,
                created_at: now.clone(),
                updated_at: now,
            },
        )?;

        {
            let mut terms = self.terminals.lock();
            let vt = terms
                .entry((pid, "019f7cf2-e41a".into()))
                .or_insert_with(|| VirtualTerminal::new("019f7cf2-e41a", 110, 32));
            vt.process_bytes(
                b"\x1b[32muser@dev-host\x1b[0m \x1b[34m~/AgentsDock/v2\x1b[0m % cargo test --workspace --release\r\nrunning 19 tests\r\ntest result: \x1b[32mok\x1b[0m. 19 passed; 0 failed; finished in 0.42s\r\n\x1b[32muser@dev-host\x1b[0m \x1b[34m~/AgentsDock/v2\x1b[0m % ",
            );
        }

        {
            let mut st = self.state.lock();
            st.active_session_id = Some("019f7cf2-e41a".into());
            st.secondary_session_id = Some("sess_server_v2".into());
            st.active_terminal_id = None;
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

fn validate_relative_workspace_path(rel_path: &str) -> Result<&Path> {
    if rel_path.is_empty() || rel_path.contains('\0') {
        anyhow::bail!("invalid workspace relative path");
    }
    let path = Path::new(rel_path);
    if path.is_absolute() {
        anyhow::bail!("workspace path must be relative: {}", rel_path);
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                anyhow::bail!("path traversal rejected: {}", rel_path);
            }
        }
    }
    if !has_normal {
        anyhow::bail!("workspace path must reference a file: {}", rel_path);
    }
    Ok(path)
}

fn ensure_no_symlinks_under(canon_root: &Path, rel: &Path) -> Result<()> {
    let mut cur = canon_root.to_path_buf();
    for comp in rel.components() {
        if let Component::Normal(seg) = comp {
            cur.push(seg);
            match std::fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        anyhow::bail!("refusing to traverse symlink component: {}", cur.display());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

fn open_file_no_follow_read(path: &Path) -> Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    Ok(opts.open(path)?)
}

fn write_file_no_follow(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        anyhow::bail!("target is not a regular file");
    }
    file.write_all(data)?;
    file.flush()?;
    Ok(())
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
            // load-bearing: use symlink_metadata so symlink loops never recurse or escape workspace root.
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                if let Ok(rel) = path.strip_prefix(root) {
                    let rel_str = rel.to_string_lossy().to_string();
                    if q.is_empty() || rel_str.to_lowercase().contains(&q) {
                        out.push(serde_json::json!({
                            "rel_path": rel_str,
                            "name": name,
                            "bytes": meta.len()
                        }));
                        if out.len() >= limit {
                            break;
                        }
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
            chat_references: Vec::new(),
        });
        assert!(sent.ok);

        // Queue second turn + reorder
        assert!(engine
            .dispatch(EngineCommand::SendTurn {
                session_id: sid.clone(),
                prompt: "Queue item A".into(),
                mode: "queue".into(),
                client_request_id: None,
                chat_references: Vec::new(),
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::SendTurn {
                session_id: sid.clone(),
                prompt: "Queue item B".into(),
                mode: "queue".into(),
                client_request_id: None,
                chat_references: Vec::new(),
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
        // Seed a real synced event at seq=1 so AddPin resolves a real event_id from SQLite.
        let ns_default = engine.active_cache_namespace().unwrap();
        engine
            .store
            .upsert_events(
                &ns_default,
                &[Event {
                    seq: 1,
                    id: "evt_local_1".into(),
                    session_id: sid.clone(),
                    event_type: "assistant_text".into(),
                    text: Some("Pinned checkpoint event".into()),
                    ..Default::default()
                }],
            )
            .unwrap();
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

    async fn spawn_mock_http_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str, &str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let h = handler.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 32 * 1024];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let mut lines = req.lines();
                    let first = lines.next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");
                    let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let (status, resp_body) = h(method, path, body);
                    let reason = match status {
                        200 => "OK",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        404 => "Not Found",
                        409 => "Conflict",
                        422 => "Unprocessable Entity",
                        503 => "Service Unavailable",
                        _ => "Status",
                    };
                    let resp = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        status,
                        reason,
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://{}", addr), task)
    }

    #[test]
    fn outbox_dead_letters_terminal_4xx_and_retries_transient_errors() {
        let engine = AgentsDockEngine::new(":memory:").unwrap();
        let (base_url, srv_task) = engine.rt.block_on(spawn_mock_http_server(|method, path, _body| {
            if method == "GET" && path == "/api/health" {
                return (
                    200,
                    serde_json::json!({"ok": true, "server_identity": "srv-outbox-1"}).to_string(),
                );
            }
            if method == "GET" && path == "/api/sessions" {
                return (200, serde_json::json!({"sessions": []}).to_string());
            }
            if method == "POST" && path.contains("/sess_dl/turns") {
                return (422, r#"{"detail":"invalid turn"}"#.into());
            }
            if method == "POST" && path.contains("/sess_retry/turns") {
                return (503, r#"{"detail":"temporarily overloaded"}"#.into());
            }
            (404, r#"{"detail":"not found"}"#.into())
        }));

        let prof = ServerProfile {
            id: "default".into(),
            name: "Mock".into(),
            server_url: base_url,
            quic_addr: None,
            cert_fingerprint_sha256: None,
            access_token: "tok_abc".into(),
            server_identity: Some("srv-outbox-1".into()),
            ssh_host: None,
            hidden: false,
            preferred_transport: TransportKind::LegacyHttpWs,
            bandwidth_mode: BandwidthMode::Auto,
        };
        assert!(engine.dispatch(EngineCommand::UpsertProfile { profile: prof }).ok);

        let ns = "srv:srv-outbox-1";
        engine
            .enqueue_action_with_id(
                "req_422".into(),
                ns,
                "sess_dl",
                "send_turn",
                serde_json::json!({"prompt": "bad"}),
            )
            .unwrap();
        engine
            .enqueue_action_with_id(
                "req_503".into(),
                ns,
                "sess_retry",
                "send_turn",
                serde_json::json!({"prompt": "retry me"}),
            )
            .unwrap();
        engine
            .enqueue_action_with_id(
                "req_unknown".into(),
                ns,
                "sess_x",
                "unknown_bogus_action",
                serde_json::json!({}),
            )
            .unwrap();

        let sync = engine.dispatch(EngineCommand::SyncNow);
        assert!(sync.ok, "sync failed: {:?}", sync.error);
        assert_eq!(sync.data["outbox_dead_lettered"], 2);
        assert_eq!(sync.data["outbox_flushed"], 0);

        // 422 and unknown action evicted & recorded as dead letters; 503 stays queued for retry!
        let remaining = engine.store().list_outbox(ns).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].client_request_id, "req_503");
        assert_eq!(remaining[0].attempts, 1);
        assert!(engine.store().get_pref(ns, "dead_letter:req_422").unwrap().is_some());
        assert!(engine.store().get_pref(ns, "dead_letter:req_unknown").unwrap().is_some());

        // Failure MUST be surfaced in snapshot.last_error (not silently cleared!)
        let snap = engine.snapshot().unwrap();
        assert!(snap.last_error.is_some());

        let notes = engine.poll_notifications();
        let dl_count = notes
            .iter()
            .filter(|n| n["kind"] == "outbox_dead_letter")
            .count();
        assert_eq!(dl_count, 2);

        srv_task.abort();
    }

    #[test]
    fn server_identity_pinning_migrates_namespace_and_mismatch_fails_closed() {
        let engine = AgentsDockEngine::new(":memory:").unwrap();
        let reported_identity = Arc::new(Mutex::new("srv-alpha".to_string()));
        let post_hits = Arc::new(AtomicU64::new(0));

        let id_ref = reported_identity.clone();
        let hits_ref = post_hits.clone();
        let (base_url, srv_task) = engine.rt.block_on(spawn_mock_http_server(move |method, path, _body| {
            let cur_id = id_ref.lock().clone();
            if method == "GET" && path == "/api/health" {
                return (
                    200,
                    serde_json::json!({"ok": true, "server_identity": cur_id}).to_string(),
                );
            }
            if method == "GET" && path == "/api/sessions" {
                return (
                    200,
                    serde_json::json!({
                        "sessions": [{
                            "id": format!("srv_sess_{}", cur_id),
                            "title": format!("From {}", cur_id),
                            "backend": "claude"
                        }]
                    })
                    .to_string(),
                );
            }
            if method == "POST" {
                hits_ref.fetch_add(1, Ordering::AcqRel);
                return (200, serde_json::json!({"ok": true}).to_string());
            }
            (200, serde_json::json!({"events": []}).to_string())
        }));

        let prof = ServerProfile {
            id: "default".into(),
            name: "Alpha".into(),
            server_url: base_url,
            quic_addr: None,
            cert_fingerprint_sha256: None,
            access_token: "secret_tok".into(),
            server_identity: None,
            ssh_host: None,
            hidden: false,
            preferred_transport: TransportKind::LegacyHttpWs,
            bandwidth_mode: BandwidthMode::Auto,
        };
        assert!(engine.dispatch(EngineCommand::UpsertProfile { profile: prof }).ok);

        // Create offline session before first connect
        let created = engine.dispatch(EngineCommand::CreateSession {
            title: "Offline Draft".into(),
            backend: Backend::Claude,
            folder: None,
            cwd: None,
            model: None,
            effort: None,
        });
        assert!(created.ok);

        // First connect pins server_identity = "srv-alpha", migrates namespace, flushes outbox!
        let sync1 = engine.dispatch(EngineCommand::SyncNow);
        assert!(sync1.ok, "first sync failed: {:?}", sync1.error);
        assert_eq!(post_hits.load(Ordering::Acquire), 1);
        let pinned_prof = engine
            .store()
            .list_profiles()
            .unwrap()
            .into_iter()
            .find(|p| p.id == "default")
            .unwrap();
        assert_eq!(pinned_prof.server_identity.as_deref(), Some("srv-alpha"));

        // Enqueue another action, then switch server to report a DIFFERENT server_identity!
        engine
            .enqueue_action(
                "srv:srv-alpha",
                "srv_sess_srv-alpha",
                "send_turn",
                serde_json::json!({"prompt": "do not leak to beta"}),
            )
            .unwrap();
        *reported_identity.lock() = "srv-beta".into();
        let sync2 = engine.dispatch(EngineCommand::SyncNow);
        assert!(!sync2.ok);
        assert!(sync2
            .error
            .as_deref()
            .unwrap_or("")
            .contains("server_identity mismatch"));
        // Outbox MUST NOT have been flushed to srv-beta, and srv-beta's session MUST NOT be cached!
        assert_eq!(post_hits.load(Ordering::Acquire), 1);
        assert_eq!(engine.store().list_outbox("srv:srv-alpha").unwrap().len(), 1);
        assert!(engine
            .store()
            .get_session("srv:srv-alpha", "srv_sess_srv-beta")
            .unwrap()
            .is_none());
        let notes = engine.poll_notifications();
        assert!(notes.iter().any(|n| n["kind"] == "server_identity_mismatch"));

        srv_task.abort();
    }

    #[test]
    fn quic_has_more_pagination_tombstones_and_lsn_regression_rewind() {
        use agentsdock_proto::{
            codec::{wire_envelope, SyncDeltaBatch, WireEnvelope},
            quic::{AdkQuicStreamReader, AdkQuicStreamWriter, QuicServer, QuicServerConfig},
            FrameFlags, Priority,
        };

        let engine = AgentsDockEngine::new(":memory:").unwrap();
        let phase = Arc::new(AtomicU64::new(1));
        let phase_srv = phase.clone();

        let (quic_addr, cert_fp, srv_task) = engine.rt.block_on(async move {
            let srv = QuicServer::bind(QuicServerConfig {
                bind_addr: "127.0.0.1:0".parse().unwrap(),
                server_name: "agentsdock.local".into(),
            })
            .unwrap();
            let addr = srv.local_addr().unwrap();
            let fp = srv.cert_fingerprint_sha256().to_string();
            let task = tokio::spawn(async move {
                while let Some(inc) = srv.accept().await {
                    let Ok(conn) = inc.await else { continue };
                    let phase_conn = phase_srv.clone();
                    tokio::spawn(async move {
                        while let Ok((send, recv)) = conn.accept_bi().await {
                            let p = phase_conn.load(Ordering::Acquire);
                            tokio::spawn(async move {
                                let mut reader = AdkQuicStreamReader::new(recv).unwrap();
                                let mut writer =
                                    AdkQuicStreamWriter::new(send, Priority::P2Metadata, 1, true)
                                        .unwrap();
                                let Ok(Some((_frame, raw))) = reader.read_frame().await else {
                                    return;
                                };
                                let Ok(env) = WireEnvelope::from_bytes(&raw) else {
                                    return;
                                };
                                let Some(wire_envelope::Body::SyncReq(req)) = env.body else {
                                    return;
                                };
                                let after_s1 = req
                                    .open_sessions
                                    .iter()
                                    .find(|c| c.session_id == "s1")
                                    .map(|c| c.after_seq)
                                    .unwrap_or(0);
                                let health_bytes = serde_json::to_vec(&serde_json::json!({
                                    "ok": true,
                                    "server_identity": "srv-quic-1",
                                    "server_instance_id": format!("inst-{}", p)
                                }))
                                .unwrap();
                                let batch = if p == 1 {
                                    if req.client_global_lsn < 50 {
                                        let s1 = Session {
                                            id: "s1".into(),
                                            title: "Paginated Chat".into(),
                                            backend: Backend::Claude,
                                            latest_event_seq: 250,
                                            ..Default::default()
                                        };
                                        let s_del = Session {
                                            id: "s_del".into(),
                                            title: "To Delete".into(),
                                            backend: Backend::Claude,
                                            ..Default::default()
                                        };
                                        let evs: Vec<Vec<u8>> = (1..=200)
                                            .map(|seq| {
                                                serde_json::to_vec(&Event {
                                                    seq,
                                                    id: format!("ev_{}", seq),
                                                    session_id: "s1".into(),
                                                    event_type: "assistant_text".into(),
                                                    ts: "2026-01-01T00:00:00Z".into(),
                                                    text: Some(format!("msg {}", seq)),
                                                    ..Default::default()
                                                })
                                                .unwrap()
                                            })
                                            .collect();
                                        SyncDeltaBatch {
                                            server_global_lsn: 50,
                                            session_upserts_json: vec![
                                                serde_json::to_vec(&s1).unwrap(),
                                                serde_json::to_vec(&s_del).unwrap(),
                                            ],
                                            session_deletes: vec![],
                                            events_json: evs,
                                            health_json: Some(health_bytes),
                                            has_more: true,
                                        }
                                    } else {
                                        let evs: Vec<Vec<u8>> = ((after_s1 + 1)..=250)
                                            .map(|seq| {
                                                serde_json::to_vec(&Event {
                                                    seq,
                                                    id: format!("ev_{}", seq),
                                                    session_id: "s1".into(),
                                                    event_type: "assistant_text".into(),
                                                    ts: "2026-01-01T00:00:00Z".into(),
                                                    text: Some(format!("msg {}", seq)),
                                                    ..Default::default()
                                                })
                                                .unwrap()
                                            })
                                            .collect();
                                        SyncDeltaBatch {
                                            server_global_lsn: 100,
                                            session_upserts_json: vec![],
                                            session_deletes: vec!["s_del".into()],
                                            events_json: evs,
                                            health_json: Some(health_bytes),
                                            has_more: false,
                                        }
                                    }
                                } else {
                                    // Phase 2: server restarted with regressed LSN 5 < 100!
                                    let s_fresh = Session {
                                        id: "s_fresh".into(),
                                        title: "Post Restart".into(),
                                        backend: Backend::Codex,
                                        ..Default::default()
                                    };
                                    SyncDeltaBatch {
                                        server_global_lsn: 5,
                                        session_upserts_json: if req.client_global_lsn == 0 {
                                            vec![serde_json::to_vec(&s_fresh).unwrap()]
                                        } else {
                                            vec![]
                                        },
                                        session_deletes: vec![],
                                        events_json: vec![],
                                        health_json: Some(health_bytes),
                                        has_more: false,
                                    }
                                };
                                let reply = WireEnvelope {
                                    body: Some(wire_envelope::Body::SyncDelta(batch)),
                                };
                                let _ = writer.write_payload(&reply.to_bytes(), FrameFlags::FINAL).await;
                                let _ = writer.finish().await;
                            });
                        }
                    });
                }
            });
            (addr, fp, task)
        });

        let prof = ServerProfile {
            id: "default".into(),
            name: "QUIC".into(),
            server_url: String::new(),
            quic_addr: Some(quic_addr.to_string()),
            cert_fingerprint_sha256: Some(cert_fp),
            access_token: "quic_tok".into(),
            server_identity: Some("srv-quic-1".into()),
            ssh_host: None,
            hidden: false,
            preferred_transport: TransportKind::Adk2Quic,
            bandwidth_mode: BandwidthMode::Auto,
        };
        assert!(engine.dispatch(EngineCommand::UpsertProfile { profile: prof }).ok);
        assert!(engine
            .dispatch(EngineCommand::SelectSession {
                session_id: Some("s1".into()),
                secondary_pane: false,
            })
            .ok);

        let r1 = engine.dispatch(EngineCommand::SyncNow);
        assert!(r1.ok, "quic sync failed: {:?}", r1.error);
        assert_eq!(r1.data["transport"], "adk2_quic");
        assert_eq!(r1.data["pages_fetched"], 2);
        assert_eq!(r1.data["server_global_lsn"], 100);
        assert_eq!(engine.store().get_profile_lsn("default").unwrap(), 100);
        // All 250 events must be downloaded (never truncated at 200!), and s_del tombstoned!
        assert_eq!(engine.store().max_local_event_seq("srv:srv-quic-1", "s1").unwrap(), 250);
        assert!(engine.store().get_session("srv:srv-quic-1", "s_del").unwrap().is_none());

        // Phase 2: server restarts with lower LSN 5 -> engine rewinds to LSN 0 and resyncs!
        phase.store(2, Ordering::Release);
        let r2 = engine.dispatch(EngineCommand::SyncNow);
        assert!(r2.ok, "quic rewind sync failed: {:?}", r2.error);
        assert_eq!(r2.data["server_global_lsn"], 5);
        assert_eq!(engine.store().get_profile_lsn("default").unwrap(), 5);
        assert!(engine
            .store()
            .get_session("srv:srv-quic-1", "s_fresh")
            .unwrap()
            .is_some());

        srv_task.abort();
    }

    #[test]
    fn optimistic_seq_redaction_profile_isolation_and_workspace_symlink_guard() {
        let engine = AgentsDockEngine::new(":memory:").unwrap();
        let prof = ServerProfile {
            id: "default".into(),
            name: "Local".into(),
            server_url: "http://127.0.0.1:7850".into(),
            quic_addr: None,
            cert_fingerprint_sha256: None,
            access_token: "super_secret_token_999".into(),
            server_identity: None,
            ssh_host: None,
            hidden: false,
            preferred_transport: TransportKind::LegacyHttpWs,
            bandwidth_mode: BandwidthMode::Auto,
        };
        assert!(engine.dispatch(EngineCommand::UpsertProfile { profile: prof }).ok);

        // Snapshot MUST redact access_token across FFI/JNI/N-API!
        let snap = engine.snapshot().unwrap();
        assert_eq!(snap.profiles[0].access_token, "");
        assert!(snap.runtime_catalog.backends.is_empty());

        // SendTurn offline must NOT poison max_local_event_seq() in SQLite!
        let c = engine.dispatch(EngineCommand::CreateSession {
            title: "Opt Check".into(),
            backend: Backend::Claude,
            folder: None,
            cwd: None,
            model: None,
            effort: None,
        });
        let sid = c.data["id"].as_str().unwrap().to_string();
        assert!(engine
            .dispatch(EngineCommand::SendTurn {
                session_id: sid.clone(),
                prompt: "Hello optimistic world".into(),
                mode: "start".into(),
                client_request_id: Some("req_opt_1".into()),
                chat_references: Vec::new(),
            })
            .ok);
        assert_eq!(engine.store().max_local_event_seq("default", &sid).unwrap(), 0);
        // Yet snapshot timeline still projects the optimistic user turn!
        let snap2 = engine.snapshot().unwrap();
        assert!(!snap2.timeline.rows.is_empty());

        // DeletePref & DeletePrefPrefix
        assert!(engine
            .dispatch(EngineCommand::SetPref {
                key: "cache:a".into(),
                value: "1".into(),
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::SetPref {
                key: "cache:b".into(),
                value: "2".into(),
            })
            .ok);
        let del = engine.dispatch(EngineCommand::DeletePrefPrefix {
            scope: None,
            prefix: "cache:".into(),
        });
        assert!(del.ok);
        assert_eq!(del.data["deleted_count"], 2);

        // SeedVisualShowcase must contain ZERO personal paths/hostnames/internal nodes
        assert!(engine.dispatch(EngineCommand::SeedVisualShowcase).ok);
        let demo_json = serde_json::to_string(&engine.snapshot().unwrap()).unwrap();
        assert!(!demo_json.contains("jingwang"));
        assert!(!demo_json.contains("mac-mini"));
        assert!(!demo_json.contains("gb300"));

        // Workspace symlink safety
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret_file = outside.path().join("outside.txt");
        std::fs::write(&secret_file, b"keep-safe").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret_file, tmp.path().join("evil_link.txt")).unwrap();
            let wr = engine.dispatch(EngineCommand::WriteWorkspaceFile {
                root_path: tmp.path().to_string_lossy().to_string(),
                rel_path: "evil_link.txt".into(),
                content: "pwned".into(),
            });
            assert!(!wr.ok);
            assert_eq!(std::fs::read_to_string(&secret_file).unwrap(), "keep-safe");
            let rd = engine.dispatch(EngineCommand::ReadWorkspaceFile {
                root_path: tmp.path().to_string_lossy().to_string(),
                rel_path: "evil_link.txt".into(),
            });
            assert!(!rd.ok);
        }

        // SelectProfile rejects unknown profile; DeleteProfile clears cleanly with no dangling default
        assert!(!engine
            .dispatch(EngineCommand::SelectProfile {
                profile_id: "nonexistent".into(),
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::DeleteProfile {
                profile_id: "default".into(),
            })
            .ok);
        let snap_empty = engine.snapshot().unwrap();
        assert!(snap_empty.active_profile_id.is_none());
        assert!(snap_empty.sessions.is_empty());
    }

    #[test]
    fn group_chat_deserializes_server_identity_members_and_optional_defaults() {
        let server_payload = serde_json::json!({
            "id": "grp_srv_1",
            "title": "Cluster Ops",
            "members": [
                {
                    "membership_id": "mem_1",
                    "server_identity": "srv_alpha",
                    "session_id": "sess_a",
                    "title": "Planner",
                    "backend": "codex"
                },
                {
                    "server_identity": "srv_beta",
                    "session_id": "sess_b"
                }
            ],
            "latest_seq": 9
        });
        let gc: GroupChat = serde_json::from_value(server_payload)
            .expect("GroupChat must deserialize server_identity members and missing optional fields");
        assert_eq!(gc.id, "grp_srv_1");
        assert_eq!(gc.title, "Cluster Ops");
        assert_eq!(gc.latest_seq, 9);
        assert_eq!(gc.members.len(), 2);
        assert_eq!(gc.members[0].server_id, "srv_alpha");
        assert_eq!(gc.members[0].session_id, "sess_a");
        assert_eq!(gc.members[0].title, "Planner");
        assert_eq!(gc.members[1].server_id, "srv_beta");
        assert_eq!(gc.members[1].session_id, "sess_b");
        assert_eq!(gc.members[1].title, "");

        // Token hashing for equal-length tokens must never collide.
        let h1 = sha256_hex(b"tok_aaaa");
        let h2 = sha256_hex(b"tok_bbbb");
        assert_eq!(h1.len(), 64);
        assert_eq!(h2.len(), 64);
        assert_ne!(h1, h2);
    }

    #[test]
    fn terminal_wire_keys_reopen_on_409_and_outbox_routes_match_server() {
        use std::sync::atomic::AtomicUsize;

        let engine = AgentsDockEngine::new(":memory:").unwrap();
        let recorded: Arc<Mutex<Vec<(String, String, serde_json::Value)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let term_input_attempts = Arc::new(AtomicUsize::new(0));
        let rec_clone = recorded.clone();
        let attempts_clone = term_input_attempts.clone();

        let (base_url, srv_task) = engine.rt.block_on(spawn_mock_http_server(move |method, path, body| {
            let parsed_body = serde_json::from_str::<serde_json::Value>(body)
                .unwrap_or(serde_json::Value::Null);
            rec_clone
                .lock()
                .push((method.to_string(), path.to_string(), parsed_body));

            if method == "GET" && path == "/api/health" {
                return (
                    200,
                    serde_json::json!({
                        "ok": true,
                        "server_identity": "srv-wire-1",
                        "server_instance_id": "inst-wire-12345678"
                    })
                    .to_string(),
                );
            }
            if method == "GET" && path == "/api/sessions" {
                return (
                    200,
                    serde_json::json!({"sessions": [{
                        "id": "s1",
                        "title": "Main",
                        "backend": "codex",
                        "folder": "General"
                    }, {
                        "id": "s2",
                        "title": "Peer",
                        "backend": "claude",
                        "folder": "General"
                    }]})
                    .to_string(),
                );
            }
            if method == "GET" && path == "/api/group-chats" {
                return (
                    200,
                    serde_json::json!({"groups": [{
                        "id": "grp_live_1",
                        "title": "Live Group",
                        "members": [{"server_identity": "srv-wire-1", "session_id": "s1", "title": "Main"}],
                        "created_at": "2026-12-06T00:00:00Z",
                        "updated_at": "2026-12-06T00:00:00Z",
                        "latest_seq": 3
                    }]})
                    .to_string(),
                );
            }
            if method == "POST" && path == "/api/sessions/s1/terminal/input" {
                let n = attempts_clone.fetch_add(1, Ordering::AcqRel);
                if n == 0 {
                    return (409, r#"{"detail":"terminal closed"}"#.into());
                }
                return (200, serde_json::json!({"text": "ok\r\n"}).to_string());
            }
            if method == "POST" && path == "/api/sessions/s1/terminal/open" {
                return (200, serde_json::json!({"exists": true}).to_string());
            }
            if method == "POST" && path == "/api/sessions/s1/terminal/resize" {
                return (200, serde_json::json!({"exists": true}).to_string());
            }
            if method == "GET" {
                return (200, serde_json::json!({}).to_string());
            }
            (200, serde_json::json!({"ok": true}).to_string())
        }));

        let prof = ServerProfile {
            id: "default".into(),
            name: "Wire Mock".into(),
            server_url: base_url,
            quic_addr: None,
            cert_fingerprint_sha256: None,
            access_token: "tok_wire".into(),
            server_identity: Some("srv-wire-1".into()),
            ssh_host: None,
            hidden: false,
            preferred_transport: TransportKind::LegacyHttpWs,
            bandwidth_mode: BandwidthMode::Auto,
        };
        assert!(engine.dispatch(EngineCommand::UpsertProfile { profile: prof }).ok);

        // First SyncNow brings engine Online and syncs sessions + group chats with server_identity.
        let sync1 = engine.dispatch(EngineCommand::SyncNow);
        assert!(sync1.ok, "initial sync failed: {:?}", sync1.error);
        let snap1 = engine.snapshot().unwrap();
        assert_eq!(snap1.group_chats.len(), 1);
        assert_eq!(snap1.group_chats[0].members[0].server_id, "srv-wire-1");

        // TerminalFeed: sends {"text": ..., "enter": false}, opens on 409, retries once.
        let feed = engine.dispatch(EngineCommand::TerminalFeed {
            session_id: "s1".into(),
            data_utf8: "pwd\n".into(),
        });
        assert!(feed.ok, "terminal feed failed: {:?}", feed.error);
        assert_eq!(term_input_attempts.load(Ordering::Acquire), 2);

        // TerminalResize: sends {"columns": 100, "rows": 40} (NOT "cols").
        let rsz = engine.dispatch(EngineCommand::TerminalResize {
            session_id: "s1".into(),
            cols: 100,
            rows: 40,
        });
        assert!(rsz.ok, "terminal resize failed: {:?}", rsz.error);

        // Standalone terminal surface works even when active_session_id is None.
        assert!(engine
            .dispatch(EngineCommand::SelectSession {
                session_id: None,
                secondary_pane: false,
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::TerminalFeed {
                session_id: "surf_term_1".into(),
                data_utf8: "echo hi".into(),
            })
            .ok);
        let snap_surf = engine.snapshot().unwrap();
        assert!(snap_surf.active_session_id.is_none());
        assert_eq!(
            snap_surf.terminal.as_ref().map(|t| t.session_id.as_str()),
            Some("surf_term_1")
        );

        // Seed a real synced event at seq=42 so AddPin resolves real event_id (never fabricates seq_42).
        engine
            .store
            .upsert_events(
                "srv:srv-wire-1",
                &[Event {
                    seq: 42,
                    id: "evt_real_42".into(),
                    session_id: "s1".into(),
                    event_type: "assistant_text".into(),
                    text: Some("Key conclusion".into()),
                    ..Default::default()
                }],
            )
            .unwrap();

        // Enqueue all outbox actions + group chat creation and flush via SyncNow.
        assert!(engine
            .dispatch(EngineCommand::SetGoal {
                session_id: "s1".into(),
                objective: "Ship v2".into(),
                token_budget: None,
                time_budget_seconds: None,
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::AddPin {
                session_id: "s1".into(),
                event_seq: 42,
                label: "Important".into(),
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::HandoverSession {
                source_session_id: "s1".into(),
                target_session_id: "s2".into(),
                archive_source: false,
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::CreateSideChat {
                parent_session_id: "s1".into(),
                question: "Why?".into(),
                anchor_event_seq: Some(1),
                canvas_id: None,
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::SecurePeerGenerateInvite {
                endpoint: "10.0.0.2:8445".into(),
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::SendTeamMail {
                team_id: "team_alpha".into(),
                recipient: "@@bulletin".into(),
                subject: "Status".into(),
                body: "Green".into(),
            })
            .ok);
        // Empty team_id must fail cleanly at dispatch time (never fall back to /api/team-hub/v1/messages).
        assert!(!engine
            .dispatch(EngineCommand::SendTeamMail {
                team_id: String::new(),
                recipient: "@@ops".into(),
                subject: "Fallback".into(),
                body: "No team".into(),
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::CreateGroupChat {
                title: "Sync Team".into(),
                session_ids: vec!["s1".into()],
            })
            .ok);

        let sync2 = engine.dispatch(EngineCommand::SyncNow);
        assert!(sync2.ok, "outbox flush sync failed: {:?}", sync2.error);

        let reqs = recorded.lock().clone();

        // Verify terminal input & reopen-on-409 & resize payloads.
        let term_inputs: Vec<_> = reqs
            .iter()
            .filter(|(m, p, _)| m == "POST" && p == "/api/sessions/s1/terminal/input")
            .collect();
        assert_eq!(term_inputs.len(), 2);
        assert_eq!(term_inputs[0].2["text"], "pwd\n");
        assert_eq!(term_inputs[0].2["enter"], false);
        assert!(term_inputs[0].2.get("data").is_none());
        assert!(reqs
            .iter()
            .any(|(m, p, _)| m == "POST" && p == "/api/sessions/s1/terminal/open"));

        let term_resize = reqs
            .iter()
            .find(|(m, p, _)| m == "POST" && p == "/api/sessions/s1/terminal/resize")
            .expect("missing terminal resize request");
        assert_eq!(term_resize.2["columns"], 100);
        assert_eq!(term_resize.2["rows"], 40);
        assert!(term_resize.2.get("cols").is_none());

        // Verify outbox HTTP methods, paths, and strict server schemas.
        let goal_req = reqs
            .iter()
            .find(|(m, p, _)| m == "PUT" && p == "/api/sessions/s1/codex/goal")
            .expect("missing codex set_goal request");
        assert_eq!(goal_req.2["objective"], "Ship v2");
        assert_eq!(goal_req.2["status"], "active");
        assert!(goal_req.2.get("backend").is_none());
        assert!(goal_req.2.get("client_request_id").is_none());

        let pin_req = reqs
            .iter()
            .find(|(m, p, _)| m == "PUT" && p == "/api/sessions/s1/pins/message%3Aevt_real_42")
            .expect("missing add_pin request with real event_id");
        assert_eq!(pin_req.2["id"], "message:evt_real_42");
        assert_eq!(pin_req.2["sessionId"], "s1");
        assert_eq!(pin_req.2["kind"], "message");
        assert_eq!(pin_req.2["eventId"], "evt_real_42");
        assert_eq!(pin_req.2["title"], "Important");
        assert!(pin_req.2["createdAt"].is_i64());
        assert!(pin_req.2.get("label").is_none());
        assert!(pin_req.2.get("event_seq").is_none());
        assert!(pin_req.2.get("client_request_id").is_none());

        let handover_req = reqs
            .iter()
            .find(|(m, p, _)| m == "POST" && p == "/api/sessions/s1/digest/send")
            .expect("missing handover digest/send request");
        assert_eq!(handover_req.2["target_session_id"], "s2");
        assert_eq!(handover_req.2["detail"], "normal");
        assert!(handover_req.2["user_prompt"].is_null());
        assert!(!reqs
            .iter()
            .any(|(_, p, _)| p == "/api/cross-chat/handoffs"));

        let side_chat_req = reqs
            .iter()
            .find(|(m, p, _)| m == "POST" && p == "/api/sessions/s1/side-chat")
            .expect("missing create_side_chat request");
        assert!(Uuid::parse_str(
            side_chat_req.2["request_id"].as_str().unwrap_or("")
        )
        .is_ok());
        assert_eq!(side_chat_req.2["question"], "Why?");
        assert!(side_chat_req.2["side_chat_id"]
            .as_str()
            .is_some_and(|s| s.starts_with("side_")));
        assert!(side_chat_req.2.get("id").is_none());
        assert!(side_chat_req.2.get("anchor_event_seq").is_none());
        assert!(side_chat_req.2.get("canvas_id").is_none());
        assert!(side_chat_req.2.get("client_request_id").is_none());

        let pair_req = reqs
            .iter()
            .find(|(m, p, _)| m == "POST" && p == "/api/admin/secure-peers/v1/pairings")
            .expect("missing secure peer pairing request");
        assert!(Uuid::parse_str(pair_req.2["request_id"].as_str().unwrap_or("")).is_ok());
        assert_eq!(pair_req.2["expected_server_identity"], "srv-wire-1");
        assert_eq!(pair_req.2["expected_server_instance_id"], "inst-wire-12345678");
        assert_eq!(pair_req.2["host"], "10.0.0.2");
        assert_eq!(pair_req.2["port"], 8445);
        assert_eq!(pair_req.2["display_name"], "Wire Mock");
        assert_eq!(
            pair_req.2["requested_scopes"],
            serde_json::json!(["teamspace.read", "teamspace.write"])
        );
        assert!(pair_req.2.get("endpoint").is_none());
        assert!(pair_req.2.get("invite").is_none());
        assert!(pair_req.2.get("client_request_id").is_none());

        let team_mail_req = reqs
            .iter()
            .find(|(m, p, _)| {
                m == "POST" && p == "/api/team-hub-server/v1/teams/team_alpha/network/messages"
            })
            .expect("missing server-scoped team mail request");
        assert_eq!(
            team_mail_req.2["recipients"],
            serde_json::json!([{"kind": "all"}])
        );
        assert_eq!(team_mail_req.2["title"], "Status");
        assert_eq!(team_mail_req.2["body"], "Green");
        assert!(team_mail_req.2.get("recipient").is_none());
        assert!(!reqs
            .iter()
            .any(|(_, p, _)| p == "/api/team-hub/v1/messages"));

        let group_create = reqs
            .iter()
            .find(|(m, p, _)| m == "POST" && p == "/api/group-chats")
            .expect("missing create_group_chat request");
        let first_member = &group_create.2["members"][0];
        assert_eq!(first_member["server_identity"], "srv-wire-1");
        assert_eq!(first_member["server_id"], "srv-wire-1");

        srv_task.abort();
    }

    #[test]
    fn fix_wave2_outbox_payloads_auth_headers_and_error_guards() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let engine = AgentsDockEngine::new(":memory:").unwrap();
        let recorded: Arc<Mutex<Vec<(String, String, HashMap<String, String>, serde_json::Value)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let rec_c = recorded.clone();

        let (base_url, srv_task) = engine.rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let rec = rec_c.clone();
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 64 * 1024];
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
                        let mut lines = head.lines();
                        let first = lines.next().unwrap_or("");
                        let mut parts = first.split_whitespace();
                        let method = parts.next().unwrap_or("GET").to_string();
                        let path = parts.next().unwrap_or("/").to_string();
                        let mut headers = HashMap::new();
                        for line in lines {
                            if let Some((k, v)) = line.split_once(':') {
                                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                            }
                        }
                        let parsed = serde_json::from_str::<serde_json::Value>(body)
                            .unwrap_or(serde_json::Value::Null);
                        rec.lock().push((method.clone(), path.clone(), headers, parsed));

                        let resp_body = if method == "GET" && path == "/api/health" {
                            serde_json::json!({
                                "ok": true,
                                "server_identity": "srv-wave2-identity",
                                "server_instance_id": "inst-wave2-abcdef01"
                            })
                            .to_string()
                        } else if method == "GET" && path == "/api/sessions" {
                            serde_json::json!({"sessions": [
                                {"id": "s_claude", "title": "Claude", "backend": "claude", "folder": "General"},
                                {"id": "s_codex", "title": "Codex", "backend": "codex", "folder": "General"},
                                {"id": "s_gemini", "title": "Gemini", "backend": "gemini", "folder": "General"},
                                {"id": "s_cursor", "title": "Cursor", "backend": "cursor", "folder": "General"},
                                {"id": "s_opencode", "title": "OpenCode", "backend": "opencode", "folder": "General"}
                            ]})
                            .to_string()
                        } else {
                            serde_json::json!({"ok": true}).to_string()
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp_body.len(),
                            resp_body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
            (format!("http://{}", addr), task)
        });

        let prof = ServerProfile {
            id: "default".into(),
            name: "Wave2 Hub".into(),
            server_url: base_url,
            quic_addr: None,
            cert_fingerprint_sha256: None,
            access_token: "tok_wave2".into(),
            server_identity: Some("srv-wave2-identity".into()),
            ssh_host: None,
            hidden: false,
            preferred_transport: TransportKind::LegacyHttpWs,
            bandwidth_mode: BandwidthMode::Auto,
        };
        assert!(engine.dispatch(EngineCommand::UpsertProfile { profile: prof }).ok);
        assert!(engine.dispatch(EngineCommand::SyncNow).ok);

        let ns = "srv:srv-wave2-identity";

        // 1) AddPin resolves event_id from SQLite even beyond the 200-event tail window,
        //    and fails cleanly when no real event_id exists.
        let mut many_events = Vec::new();
        for seq in 1..=220i64 {
            many_events.push(Event {
                seq,
                id: format!("evt_deep_{}", seq),
                session_id: "s_claude".into(),
                event_type: "assistant_text".into(),
                text: Some(format!("msg {}", seq)),
                ..Default::default()
            });
        }
        engine.store.upsert_events(ns, &many_events).unwrap();
        assert!(engine
            .dispatch(EngineCommand::AddPin {
                session_id: "s_claude".into(),
                event_seq: 1,
                label: "  Ancient   Pin  ".into(),
            })
            .ok);
        let missing_pin = engine.dispatch(EngineCommand::AddPin {
            session_id: "s_claude".into(),
            event_seq: 999,
            label: "Missing".into(),
        });
        assert!(!missing_pin.ok, "AddPin must fail cleanly when event_id is missing");

        // Legacy outbox row with fabricated seq_999 must dead-letter cleanly (never sent to server).
        engine
            .enqueue_action(
                ns,
                "s_claude",
                "add_pin",
                serde_json::json!({
                    "id": "message:seq_999",
                    "kind": "message",
                    "eventId": "seq_999",
                    "event_seq": 999,
                    "label": "Stale"
                }),
            )
            .unwrap();

        // 2) Handover with archive_source=true hits digest/send + PATCH archived=true.
        assert!(engine
            .dispatch(EngineCommand::HandoverSession {
                source_session_id: "s_claude".into(),
                target_session_id: "s_codex".into(),
                archive_source: true,
            })
            .ok);

        // 3) Secure peer deep-link with host, port, fingerprint, display_name.
        let fp = format!("sha256:{}", "a".repeat(64));
        let join_uri = format!(
            "agentsdock://secure-peer/join?host=100.64.0.1&port=7851&fingerprint=sha256%3A{}&display_name=Studio%20Peer",
            "a".repeat(64)
        );
        assert!(engine
            .dispatch(EngineCommand::SecurePeerGenerateInvite { endpoint: join_uri })
            .ok);

        // 4) Team mail with Team Hub JWT -> Authorization: Bearer + plural recipients (direct mail!).
        assert!(engine
            .dispatch(EngineCommand::SetPref {
                key: "team_hub_access_token".into(),
                value: "jwt.header.sig".into(),
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::SendTeamMail {
                team_id: "team_net".into(),
                recipient: "@@ops-node".into(),
                subject: "Alert".into(),
                body: "Check GPU 3".into(),
            })
            .ok);
        // Legacy outbox row with empty team_id dead-letters cleanly without hitting /api/team-hub/v1/messages.
        engine
            .enqueue_action(
                ns,
                "",
                "send_team_mail",
                serde_json::json!({
                    "team_id": "",
                    "recipient": "@@ops",
                    "subject": "Bad",
                    "body": "Missing team"
                }),
            )
            .unwrap();

        // 5) Side chat with anchor_event_seq & canvas_id strips forbidden keys on the wire.
        assert!(engine
            .dispatch(EngineCommand::CreateSideChat {
                parent_session_id: "s_claude".into(),
                question: "Explain this trace".into(),
                anchor_event_seq: Some(5),
                canvas_id: Some("canvas_1".into()),
            })
            .ok);

        // 6) Goals across claude, codex, gemini, cursor, and unsupported opencode.
        assert!(engine
            .dispatch(EngineCommand::SetGoal {
                session_id: "s_claude".into(),
                objective: "Finish audit".into(),
                token_budget: None,
                time_budget_seconds: None,
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::SetGoal {
                session_id: "s_codex".into(),
                objective: "Ship rust".into(),
                token_budget: Some(10_000),
                time_budget_seconds: Some(600),
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::SetGoal {
                session_id: "s_gemini".into(),
                objective: "Build graph".into(),
                token_budget: None,
                time_budget_seconds: None,
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::SetGoal {
                session_id: "s_cursor".into(),
                objective: "Refactor".into(),
                token_budget: None,
                time_budget_seconds: None,
            })
            .ok);
        let opencode_goal = engine.dispatch(EngineCommand::SetGoal {
            session_id: "s_opencode".into(),
            objective: "Should fail".into(),
            token_budget: None,
            time_budget_seconds: None,
        });
        assert!(!opencode_goal.ok, "SetGoal on opencode must fail cleanly");
        // Legacy outbox row for opencode must dead-letter without hitting /opencode/goal.
        engine
            .enqueue_action(
                ns,
                "s_opencode",
                "set_goal",
                serde_json::json!({
                    "backend": "opencode",
                    "objective": "Legacy opencode goal"
                }),
            )
            .unwrap();

        let sync = engine.dispatch(EngineCommand::SyncNow);
        assert!(sync.ok, "sync failed: {:?}", sync.error);
        // All 3 invalid legacy outbox items were dead-lettered (zero stuck items remaining!).
        assert_eq!(engine.store.list_outbox(ns).unwrap().len(), 0);

        let reqs = recorded.lock().clone();

        // Verify Bug #1: deep seq=1 pin resolved real event_id & exact TimelinePinRequest fields.
        let (_, _, _, pin_body) = reqs
            .iter()
            .find(|(m, p, _, _)| m == "PUT" && p == "/api/sessions/s_claude/pins/message%3Aevt_deep_1")
            .expect("missing deep add_pin request");
        assert_eq!(pin_body["id"], "message:evt_deep_1");
        assert_eq!(pin_body["sessionId"], "s_claude");
        assert_eq!(pin_body["kind"], "message");
        assert_eq!(pin_body["eventId"], "evt_deep_1");
        assert_eq!(pin_body["title"], "Ancient Pin");
        assert!(pin_body["createdAt"].is_i64());
        assert_eq!(pin_body.as_object().unwrap().len(), 6);
        assert!(!reqs.iter().any(|(_, p, _, _)| p.contains("seq_999")));

        // Verify Bug #2: handover digest/send + archive PATCH.
        assert!(reqs.iter().any(|(m, p, _, b)| {
            m == "POST"
                && p == "/api/sessions/s_claude/digest/send"
                && b["target_session_id"] == "s_codex"
                && b["detail"] == "normal"
                && b["user_prompt"].is_null()
        }));
        assert!(reqs.iter().any(|(m, p, _, b)| {
            m == "PATCH" && p == "/api/sessions/s_claude" && b["archived"] == true
        }));
        assert!(!reqs.iter().any(|(_, p, _, _)| p == "/api/cross-chat/handoffs"));

        // Verify Bug #3: deep-link parsed into exact SecurePeerPairingRequest.
        let (_, _, _, pair_body) = reqs
            .iter()
            .find(|(m, p, _, _)| m == "POST" && p == "/api/admin/secure-peers/v1/pairings")
            .expect("missing secure peer pairing request");
        assert_eq!(pair_body["host"], "100.64.0.1");
        assert_eq!(pair_body["port"], 7851);
        assert_eq!(pair_body["expected_ca_fingerprint"], fp);
        assert_eq!(pair_body["display_name"], "Studio Peer");
        assert_eq!(pair_body["expected_server_identity"], "srv-wave2-identity");
        assert_eq!(pair_body["expected_server_instance_id"], "inst-wave2-abcdef01");
        assert_eq!(
            pair_body["requested_scopes"],
            serde_json::json!(["teamspace.read", "teamspace.write"])
        );
        assert_eq!(pair_body.as_object().unwrap().len(), 8);

        // Verify Bug #4: Bearer JWT + plural recipients for direct mail, zero /v1/messages 404s.
        let (_, _, mail_hdrs, mail_body) = reqs
            .iter()
            .find(|(m, p, _, _)| m == "POST" && p == "/api/team-hub/v1/teams/team_net/network/messages")
            .expect("missing JWT-authenticated team mail request");
        assert_eq!(
            mail_hdrs.get("authorization").map(String::as_str),
            Some("Bearer jwt.header.sig")
        );
        assert!(mail_hdrs.get("x-agentsdock-token").is_none());
        assert_eq!(
            mail_body["recipients"],
            serde_json::json!([{"kind": "server", "id": "ops-node"}])
        );
        assert_eq!(mail_body["kind"], "message");
        assert_eq!(mail_body["title"], "Alert");
        assert_eq!(mail_body["body"], "Check GPU 3");
        assert!(mail_body.get("recipient").is_none());
        assert!(!reqs.iter().any(|(_, p, _, _)| p == "/api/team-hub/v1/messages"));

        // Verify Bug #5: side chat sends ONLY request_id, question, side_chat_id.
        let (_, _, _, sc_body) = reqs
            .iter()
            .find(|(m, p, _, _)| m == "POST" && p == "/api/sessions/s_claude/side-chat")
            .expect("missing side-chat request");
        assert_eq!(sc_body.as_object().unwrap().len(), 3);
        assert!(sc_body["request_id"].is_string());
        assert_eq!(sc_body["question"], "Explain this trace");
        assert!(sc_body["side_chat_id"].is_string());

        // Verify Bug #6: per-backend goal payloads & zero opencode HTTP calls.
        let (_, _, _, claude_goal) = reqs
            .iter()
            .find(|(m, p, _, _)| m == "PUT" && p == "/api/sessions/s_claude/claude/goal")
            .expect("missing claude goal");
        assert_eq!(claude_goal, &serde_json::json!({"condition": "Finish audit"}));

        let (_, _, _, codex_goal) = reqs
            .iter()
            .find(|(m, p, _, _)| m == "PUT" && p == "/api/sessions/s_codex/codex/goal")
            .expect("missing codex goal");
        assert_eq!(
            codex_goal,
            &serde_json::json!({
                "objective": "Ship rust",
                "status": "active",
                "token_budget": 10_000,
                "time_budget_seconds": 600
            })
        );

        let (_, _, _, gemini_goal) = reqs
            .iter()
            .find(|(m, p, _, _)| m == "PUT" && p == "/api/sessions/s_gemini/gemini/goal")
            .expect("missing gemini goal");
        assert_eq!(gemini_goal, &serde_json::json!({"objective": "Build graph"}));

        let (_, _, _, cursor_goal) = reqs
            .iter()
            .find(|(m, p, _, _)| m == "PUT" && p == "/api/sessions/s_cursor/cursor/goal")
            .expect("missing cursor goal");
        assert_eq!(
            cursor_goal,
            &serde_json::json!({"action": "start", "objective": "Refactor"})
        );

        assert!(!reqs.iter().any(|(_, p, _, _)| p.contains("/opencode/goal")));

        srv_task.abort();
    }

    #[test]
    fn standalone_terminal_surface_uses_websocket_and_select_terminal_surface_switches_immediately() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn write_server_ws_frame(
            stream: &mut tokio::net::tcp::OwnedWriteHalf,
            opcode: u8,
            payload: &[u8],
        ) {
            let mut hdr = vec![0x80 | (opcode & 0x0f)];
            if payload.len() < 126 {
                hdr.push(payload.len() as u8);
            } else {
                hdr.push(126);
                hdr.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            }
            let _ = stream.write_all(&hdr).await;
            let _ = stream.write_all(payload).await;
            let _ = stream.flush().await;
        }

        let engine = AgentsDockEngine::new(":memory:").unwrap();
        let http_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ws_handshakes: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let ws_received: Arc<Mutex<Vec<(String, u8, Vec<u8>)>>> = Arc::new(Mutex::new(Vec::new()));

        let http_p_c = http_paths.clone();
        let ws_hs_c = ws_handshakes.clone();
        let ws_rx_c = ws_received.clone();

        let (base_url, srv_task) = engine.rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let http_p = http_p_c.clone();
                    let ws_hs = ws_hs_c.clone();
                    let ws_rx = ws_rx_c.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        let header_end = loop {
                            let n = stream.read(&mut tmp).await.unwrap_or(0);
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                        };
                        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                        let mut lines = head.lines();
                        let first = lines.next().unwrap_or("");
                        let mut parts = first.split_whitespace();
                        let method = parts.next().unwrap_or("GET").to_string();
                        let path = parts.next().unwrap_or("/").to_string();
                        let mut headers = HashMap::new();
                        for l in lines {
                            if let Some((k, v)) = l.split_once(':') {
                                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                            }
                        }
                        if headers
                            .get("upgrade")
                            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
                        {
                            let proto = headers
                                .get("sec-websocket-protocol")
                                .cloned()
                                .unwrap_or_default();
                            ws_hs.lock().push((path.clone(), proto));
                            let resp = "HTTP/1.1 101 Switching Protocols\r\n\
                                        Upgrade: websocket\r\n\
                                        Connection: Upgrade\r\n\
                                        Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\
                                        Sec-WebSocket-Protocol: agentsdock-terminal-v1\r\n\r\n";
                            if stream.write_all(resp.as_bytes()).await.is_err() {
                                return;
                            }
                            let leftover = buf[header_end..].to_vec();
                            let (rh, mut wh) = stream.into_split();
                            let mut reader = WsReader::new(rh, leftover);
                            let banner = if path.contains("term_alpha") {
                                b"alpha-ready\r\n".as_slice()
                            } else {
                                b"beta-ready\r\n".as_slice()
                            };
                            write_server_ws_frame(
                                &mut wh,
                                0x1,
                                br#"{"type":"ready","columns":120,"rows":36}"#,
                            )
                            .await;
                            write_server_ws_frame(&mut wh, 0x2, banner).await;

                            while let Ok((_fin, op, payload)) = reader.read_frame().await {
                                if op == 0x8 {
                                    break;
                                }
                                ws_rx.lock().push((path.clone(), op, payload.clone()));
                                if op == 0x2 {
                                    // Echo PTY output back to client
                                    let mut echoed = b"out:".to_vec();
                                    echoed.extend_from_slice(&payload);
                                    write_server_ws_frame(&mut wh, 0x2, &echoed).await;
                                }
                            }
                            return;
                        }

                        http_p.lock().push(format!("{} {}", method, path));
                        let resp_body = if method == "GET" && path == "/api/health" {
                            serde_json::json!({"ok": true, "server_identity": "srv-ws-1"}).to_string()
                        } else if method == "GET" && path == "/api/sessions" {
                            serde_json::json!({"sessions": [{
                                "id": "s1", "title": "Main", "backend": "claude", "folder": "General"
                            }]})
                            .to_string()
                        } else if method == "GET" && path == "/api/surfaces" {
                            serde_json::json!({"surfaces": [
                                {"id": "term_alpha", "kind": "terminal", "name": "Alpha Shell", "folder": "General", "created_at": "2026-12-06T00:00:00Z", "updated_at": "2026-12-06T00:00:00Z"},
                                {"id": "term_beta", "kind": "terminal", "name": "Beta Shell", "folder": "General", "created_at": "2026-12-06T00:00:00Z", "updated_at": "2026-12-06T00:00:00Z"},
                                {"id": "browser_docs", "kind": "browser", "name": "Docs", "folder": "General", "url": "https://example.com", "created_at": "2026-12-06T00:00:00Z", "updated_at": "2026-12-06T00:00:00Z"}
                            ]})
                            .to_string()
                        } else if method == "POST" && path == "/api/sessions/s1/terminal/input" {
                            serde_json::json!({"text": "sess-ok\r\n"}).to_string()
                        } else {
                            serde_json::json!({"ok": true}).to_string()
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp_body.len(),
                            resp_body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
            (format!("http://{}", addr), task)
        });

        let prof = ServerProfile {
            id: "default".into(),
            name: "WS Mock".into(),
            server_url: base_url,
            quic_addr: None,
            cert_fingerprint_sha256: None,
            access_token: "tok_ws_secret".into(),
            server_identity: Some("srv-ws-1".into()),
            ssh_host: None,
            hidden: false,
            preferred_transport: TransportKind::LegacyHttpWs,
            bandwidth_mode: BandwidthMode::Auto,
        };
        assert!(engine.dispatch(EngineCommand::UpsertProfile { profile: prof }).ok);
        assert!(engine.dispatch(EngineCommand::SyncNow).ok);

        // Session terminal still uses HTTP /api/sessions/s1/terminal/input.
        assert!(engine
            .dispatch(EngineCommand::TerminalFeed {
                session_id: "s1".into(),
                data_utf8: "pwd\n".into(),
            })
            .ok);

        // Browser surface MUST be rejected for terminal operations.
        assert!(!engine
            .dispatch(EngineCommand::SelectTerminalSurface {
                surface_id: Some("browser_docs".into()),
            })
            .ok);
        assert!(!engine
            .dispatch(EngineCommand::TerminalFeed {
                session_id: "browser_docs".into(),
                data_utf8: "ls\n".into(),
            })
            .ok);
        assert!(!engine
            .dispatch(EngineCommand::TerminalResize {
                session_id: "browser_docs".into(),
                cols: 80,
                rows: 24,
            })
            .ok);

        // SelectTerminalSurface immediately switches snapshot().terminal to term_alpha & connects WS.
        let sel_a = engine.dispatch(EngineCommand::SelectTerminalSurface {
            surface_id: Some("term_alpha".into()),
        });
        assert!(sel_a.ok, "select term_alpha failed: {:?}", sel_a.error);
        assert_eq!(
            engine.snapshot().unwrap().terminal.as_ref().map(|t| t.session_id.as_str()),
            Some("term_alpha")
        );

        // Feed input & resize on standalone terminal surface -> goes over WS (NEVER HTTP /api/sessions/term_alpha/terminal/*).
        assert!(engine
            .dispatch(EngineCommand::TerminalFeed {
                session_id: "term_alpha".into(),
                data_utf8: "uname\n".into(),
            })
            .ok);
        assert!(engine
            .dispatch(EngineCommand::TerminalResize {
                session_id: "term_alpha".into(),
                cols: 96,
                rows: 28,
            })
            .ok);

        // Wait briefly for mock WS server to process frames and echo PTY output.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_echo = false;
        while Instant::now() < deadline {
            if let Some(term) = engine.snapshot().unwrap().terminal {
                if term.changed_rows.iter().any(|r| r.text.contains("out:uname")) {
                    saw_echo = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_echo, "expected standalone terminal WS echo in VirtualTerminal snapshot");

        // Switch immediately to term_beta via SelectTerminalSurface -> snapshot().terminal updates right away.
        let sel_b = engine.dispatch(EngineCommand::SelectTerminalSurface {
            surface_id: Some("term_beta".into()),
        });
        assert!(sel_b.ok);
        assert_eq!(
            engine.snapshot().unwrap().terminal.as_ref().map(|t| t.session_id.as_str()),
            Some("term_beta")
        );

        // Verify WS handshake path & subprotocol header with base64url-encoded token.
        let expected_tok_proto = format!("agentsdock-token.{}", encode_b64url_nopad(b"tok_ws_secret"));
        let hs = ws_handshakes.lock().clone();
        assert!(hs.iter().any(|(p, proto)| {
            p.starts_with("/api/surfaces/term_alpha/terminal/ws?columns=")
                && proto.contains("agentsdock-terminal-v1")
                && proto.contains(&expected_tok_proto)
        }));
        assert!(hs.iter().any(|(p, _)| p.starts_with("/api/surfaces/term_beta/terminal/ws?columns=")));

        // Verify WS server received binary input AND JSON resize frame.
        let rx_frames = ws_received.lock().clone();
        assert!(rx_frames
            .iter()
            .any(|(p, op, data)| p.contains("term_alpha") && *op == 0x2 && data == b"uname\n"));
        assert!(rx_frames.iter().any(|(p, op, data)| {
            p.contains("term_alpha")
                && *op == 0x1
                && serde_json::from_slice::<serde_json::Value>(data)
                    .ok()
                    .is_some_and(|v| v["type"] == "resize" && v["columns"] == 96 && v["rows"] == 28)
        }));

        // Verify ZERO HTTP calls went to /api/sessions/term_*/terminal/* or /api/sessions/browser_*/terminal/*.
        let paths = http_paths.lock().clone();
        assert!(paths.iter().any(|p| p == "POST /api/sessions/s1/terminal/input"));
        assert!(!paths.iter().any(|p| p.contains("/sessions/term_")));
        assert!(!paths.iter().any(|p| p.contains("/sessions/browser_")));

        srv_task.abort();
    }

    #[test]
    fn snapshot_populates_rendered_markdown_for_reasoning_trace_rows() {
        let engine = AgentsDockEngine::new(":memory:").unwrap();

        let s1 = engine.dispatch(EngineCommand::CreateSession {
            title: "Primary Session".into(),
            backend: Backend::Codex,
            folder: Some("General".into()),
            cwd: Some("/workspace/repo".into()),
            model: None,
            effort: None,
        });
        assert!(s1.ok);
        let sid1 = s1.data["id"].as_str().unwrap().to_string();

        let s2 = engine.dispatch(EngineCommand::CreateSession {
            title: "Secondary Session".into(),
            backend: Backend::Gemini,
            folder: Some("General".into()),
            cwd: Some("/workspace/repo".into()),
            model: None,
            effort: None,
        });
        assert!(s2.ok);
        let sid2 = s2.data["id"].as_str().unwrap().to_string();

        let ns = engine.active_cache_namespace().unwrap();
        engine
            .store
            .upsert_events(
                &ns,
                &[
                    Event {
                        seq: 1,
                        id: "e_p1".into(),
                        session_id: sid1.clone(),
                        event_type: "reasoning_summary".into(),
                        run_id: Some("r1".into()),
                        backend: Some(Backend::Codex),
                        text: Some("**Inspecting Timeline**\n\nCheck `timeline.rs`.".into()),
                        ..Default::default()
                    },
                    Event {
                        seq: 2,
                        id: "e_s1".into(),
                        session_id: sid2.clone(),
                        event_type: "reasoning_summary".into(),
                        run_id: Some("r2".into()),
                        backend: Some(Backend::Gemini),
                        text: Some("**Secondary Plan**\n\nCheck `engine.rs`.".into()),
                        ..Default::default()
                    },
                ],
            )
            .unwrap();

        {
            let mut st = engine.state.lock();
            st.active_session_id = Some(sid1);
            st.secondary_session_id = Some(sid2);
        }

        let snap = engine.snapshot().unwrap();
        let primary_blocks = snap
            .rendered_markdown_by_seq
            .get(&1)
            .expect("primary reasoning_trace seq=1 must be pre-parsed into rendered_markdown_by_seq");
        assert_eq!(primary_blocks.len(), 2);
        assert!(matches!(
            &primary_blocks[0].block,
            crate::markdown::RenderBlock::Paragraph { inlines }
                if matches!(inlines.as_slice(), [crate::markdown::RenderInline::Bold { text }] if text == "Inspecting Timeline")
        ));
        assert!(matches!(
            &primary_blocks[1].block,
            crate::markdown::RenderBlock::Paragraph { inlines }
                if inlines.iter().any(|i| matches!(i, crate::markdown::RenderInline::Code { code } if code == "timeline.rs"))
        ));

        let secondary_blocks = snap
            .secondary_rendered_markdown_by_seq
            .get(&2)
            .expect("secondary reasoning_trace seq=2 must be pre-parsed into secondary_rendered_markdown_by_seq");
        assert_eq!(secondary_blocks.len(), 2);
        assert!(matches!(
            &secondary_blocks[0].block,
            crate::markdown::RenderBlock::Paragraph { inlines }
                if matches!(inlines.as_slice(), [crate::markdown::RenderInline::Bold { text }] if text == "Secondary Plan")
        ));

        // Verify FFI snapshot JSON always includes `needs_user_action` even when false (required by Swift SessionModel).
        let snap_json = serde_json::to_value(&snap).unwrap();
        assert_eq!(
            snap_json["sessions"][0]["needs_user_action"],
            serde_json::Value::Bool(false)
        );
    }

    #[test]
    fn send_turn_propagates_chat_references_to_optimistic_queue_and_outbox() {
        let engine = AgentsDockEngine::new(":memory:").unwrap();
        let created = engine.dispatch(EngineCommand::CreateSession {
            title: "Main Chat".into(),
            backend: Backend::Claude,
            folder: None,
            cwd: None,
            model: None,
            effort: None,
        });
        let sid = created.data["id"].as_str().unwrap().to_string();

        // JSON command without `chat_references` stays backward-compatible.
        let legacy_cmd: EngineCommand = serde_json::from_value(serde_json::json!({
            "type": "send_turn",
            "session_id": sid,
            "prompt": "Plain turn",
            "mode": "start"
        }))
        .unwrap();
        assert!(engine.dispatch(legacy_cmd).ok);

        // JSON command with `chat_references` propagates to queued turn and outbox payload.
        let dm_cmd: EngineCommand = serde_json::from_value(serde_json::json!({
            "type": "send_turn",
            "session_id": sid,
            "prompt": "Ask @Worker to check logs",
            "mode": "queue",
            "client_request_id": "req_dm_queue",
            "chat_references": [{
                "session_id": "s_worker",
                "display_title_snapshot": "Worker",
                "action": "instruction",
                "grant_intent": true
            }]
        }))
        .unwrap();
        assert!(engine.dispatch(dm_cmd).ok);

        let snap = engine.snapshot().unwrap();
        assert_eq!(snap.queued_turns.len(), 1);
        assert_eq!(snap.queued_turns[0].chat_references.len(), 1);
        assert_eq!(snap.queued_turns[0].chat_references[0].session_id, "s_worker");
        assert_eq!(
            snap.queued_turns[0].chat_references[0].action.as_deref(),
            Some("instruction")
        );

        let outbox = engine.store().list_outbox("default").unwrap();
        let queued_item = outbox
            .iter()
            .find(|i| i.client_request_id == "req_dm_queue")
            .unwrap();
        let payload: serde_json::Value = serde_json::from_str(&queued_item.payload_json).unwrap();
        assert_eq!(payload["chat_references"][0]["session_id"], "s_worker");
        assert_eq!(payload["chat_references"][0]["action"], "instruction");

        // Start mode also attaches chat_references to the optimistic timeline UserMessage.
        let s2 = engine.dispatch(EngineCommand::CreateSession {
            title: "Second".into(),
            backend: Backend::Codex,
            folder: None,
            cwd: None,
            model: None,
            effort: None,
        });
        let sid2 = s2.data["id"].as_str().unwrap().to_string();
        let start_res = engine.dispatch(EngineCommand::SendTurn {
            session_id: sid2.clone(),
            prompt: "Coordinate with @Worker".into(),
            mode: "start".into(),
            client_request_id: Some("req_dm_start".into()),
            chat_references: vec![ChatReference {
                session_id: "s_worker".into(),
                display_title_snapshot: Some("Worker".into()),
                action: Some("direct_message".into()),
                ..Default::default()
            }],
        });
        assert!(start_res.ok);
        let snap2 = engine.snapshot().unwrap();
        assert!(snap2.timeline.rows.iter().any(|r| matches!(
            r,
            crate::timeline::TimelineRow::UserMessage { chat_refs, .. }
                if chat_refs == &vec!["Worker".to_string()]
        )));
    }

    #[test]
    fn flush_outbox_quic_falls_back_to_http_on_unknown_control_action_only() {
        use agentsdock_proto::codec::{wire_envelope, ControlReply, WireEnvelope};
        use agentsdock_proto::{FrameFlags, Priority};
        use agentsdock_proto::quic::{
            AdkQuicStreamReader, AdkQuicStreamWriter, QuicServer, QuicServerConfig,
        };

        let engine = AgentsDockEngine::new(":memory:").unwrap();
        let http_hits = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
        let hits_ref = http_hits.clone();

        let (base_url, http_task) = engine.rt.block_on(spawn_mock_http_server(
            move |method, path, body| {
                hits_ref
                    .lock()
                    .push((method.to_string(), path.to_string(), body.to_string()));
                (200, r#"{"ok":true}"#.into())
            },
        ));

        let (quic_addr, quic_fp, quic_task) = engine.rt.block_on(async {
            let srv = QuicServer::bind(QuicServerConfig {
                bind_addr: "127.0.0.1:0".parse().unwrap(),
                server_name: "agentsdock.local".into(),
            })
            .unwrap();
            let addr = srv.local_addr().unwrap();
            let fp = srv.cert_fingerprint_sha256().to_string();
            let task = tokio::spawn(async move {
                while let Some(inc) = srv.accept().await {
                    let Ok(conn) = inc.await else { continue };
                    tokio::spawn(async move {
                        while let Ok((send, recv)) = conn.accept_bi().await {
                            let Ok(mut reader) = AdkQuicStreamReader::new(recv) else {
                                break;
                            };
                            let Ok(Some((_frame, raw))) = reader.read_frame().await else {
                                break;
                            };
                            let Ok(env) = WireEnvelope::from_bytes(&raw) else {
                                break;
                            };
                            if let Some(wire_envelope::Body::ControlCmd(cmd)) = env.body {
                                let reply = match cmd.action.as_str() {
                                    "delete_queued_turn" => ControlReply {
                                        client_request_id: cmd.client_request_id,
                                        ok: false,
                                        status_code: 400,
                                        body_json: Vec::new(),
                                        error: "queued_id is required".into(),
                                    },
                                    other => ControlReply {
                                        client_request_id: cmd.client_request_id,
                                        ok: false,
                                        status_code: 400,
                                        body_json: Vec::new(),
                                        error: format!("unknown control action: {other}"),
                                    },
                                };
                                let resp = WireEnvelope {
                                    body: Some(wire_envelope::Body::ControlReply(reply)),
                                };
                                if let Ok(mut writer) =
                                    AdkQuicStreamWriter::new(send, Priority::P0Control, 2, true)
                                {
                                    let _ = writer
                                        .write_payload(&resp.to_bytes(), FrameFlags::FINAL)
                                        .await;
                                    let _ = writer.finish().await;
                                }
                            }
                        }
                    });
                }
            });
            (addr, fp, task)
        });

        let prof = ServerProfile {
            id: "quic_prof".into(),
            name: "QUIC".into(),
            server_url: base_url,
            quic_addr: Some(quic_addr.to_string()),
            cert_fingerprint_sha256: Some(quic_fp),
            access_token: "tok".into(),
            server_identity: Some("srv-quic-fb".into()),
            ssh_host: None,
            hidden: false,
            preferred_transport: TransportKind::Adk2Quic,
            bandwidth_mode: BandwidthMode::Auto,
        };
        let ns = "srv:srv-quic-fb";
        engine
            .enqueue_action_with_id(
                "req_handover".into(),
                ns,
                "s_src",
                "handover_session",
                serde_json::json!({
                    "source_session_id": "s_src",
                    "target_session_id": "s_tgt",
                    "detail": "brief"
                }),
            )
            .unwrap();
        engine
            .enqueue_action_with_id(
                "req_edit_q".into(),
                ns,
                "s_src",
                "edit_queued_turn",
                serde_json::json!({ "queued_id": "q1", "prompt": "edited" }),
            )
            .unwrap();
        engine
            .enqueue_action_with_id(
                "req_reorder_q".into(),
                ns,
                "s_src",
                "reorder_queue",
                serde_json::json!({ "queued_id": "q1", "position": 0 }),
            )
            .unwrap();
        engine
            .enqueue_action_with_id(
                "req_steer_q".into(),
                ns,
                "s_src",
                "steer_queued_turn",
                serde_json::json!({ "queued_id": "q1", "prompt": "run now" }),
            )
            .unwrap();
        // Genuine 400 validation failure must remain terminal and NOT fall back to HTTP.
        engine
            .enqueue_action_with_id(
                "req_bad_400".into(),
                ns,
                "s_src",
                "delete_queued_turn",
                serde_json::json!({}),
            )
            .unwrap();

        let (flushed, dead_lettered, _err) = engine
            .rt
            .block_on(engine.flush_outbox_quic("quic_prof", ns, &prof, None, quic_addr))
            .unwrap();
        assert_eq!(flushed, 4, "all 4 HTTP-only actions must flush via HTTP fallback");
        assert_eq!(dead_lettered, 1, "genuine 400 validation error must stay terminal");
        assert!(engine.store().list_outbox(ns).unwrap().is_empty());
        assert!(engine
            .store()
            .get_pref(ns, "dead_letter:req_bad_400")
            .unwrap()
            .is_some());
        assert!(engine
            .store()
            .get_pref(ns, "dead_letter:req_handover")
            .unwrap()
            .is_none());

        let hits = http_hits.lock().clone();
        assert!(hits
            .iter()
            .any(|(m, p, _)| m == "POST" && p == "/api/sessions/s_src/digest/send"));
        assert!(hits
            .iter()
            .any(|(m, p, _)| m == "PATCH" && p == "/api/sessions/s_src/queue/q1"));
        assert!(hits
            .iter()
            .any(|(m, p, _)| m == "POST" && p == "/api/sessions/s_src/queue/q1/move"));
        assert!(hits
            .iter()
            .any(|(m, p, _)| m == "POST" && p == "/api/sessions/s_src/queue/q1/run-now"));
        assert!(!hits.iter().any(|(m, _, _)| m == "DELETE"));

        quic_task.abort();
        http_task.abort();
    }
}
