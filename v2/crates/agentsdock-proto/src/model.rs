use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    #[default]
    Claude,
    Codex,
    Cursor,
    OpenCode,
    Gemini,
}

impl Backend {
    pub fn as_str(&self) -> &'static str {
        match self {
            Backend::Claude => "claude",
            Backend::Codex => "codex",
            Backend::Cursor => "cursor",
            Backend::OpenCode => "opencode",
            Backend::Gemini => "gemini",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum BandwidthMode {
    #[default]
    Auto,
    Full,
    Constrained, // < 256 KiB/s
    Extreme,     // < 40 KiB/s (e.g. 27 KiB/s slow SSH relay)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionState {
    #[default]
    Cached,
    Connecting,
    Online,
    Degraded,
    Retrying,
    Offline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TransportKind {
    #[default]
    Adk2Quic,
    Adk2MuxTunnel,
    LegacyHttpWs,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EmergencyAlert {
    pub id: String,
    pub status: String, // "active" | "acknowledged"
    pub severity: String,
    pub message: String,
    pub raised_at: String,
    #[serde(default)]
    pub source_run_id: Option<String>,
    #[serde(default)]
    pub acknowledged_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GoalState {
    pub backend: Backend,
    pub objective: String,
    pub status: String, // active | paused | blocked | achieved | complete | cleared | failed
    #[serde(default)]
    pub token_budget: Option<u64>,
    #[serde(default)]
    pub tokens_used: u64,
    #[serde(default)]
    pub time_budget_seconds: Option<u64>,
    #[serde(default)]
    pub time_used_seconds: u64,
    #[serde(default)]
    pub iterations: u32,
    #[serde(default)]
    pub updated_at: Option<String>,
}

fn de_lossy_i64<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match val {
        Some(serde_json::Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(serde_json::Value::String(s)) => s.parse::<i64>().unwrap_or(0),
        _ => 0,
    })
}

fn de_lossy_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match val {
        Some(serde_json::Value::Bool(b)) => b,
        Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        _ => false,
    })
}

fn de_lossy_opt_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match val {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s),
        Some(other) => Some(other.to_string()),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Session {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub backend: Backend,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub backend_locked: bool,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub pinned: bool,
    #[serde(default)]
    pub pinned_at: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub archived: bool,
    #[serde(default)]
    pub archived_at: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub handover_and_archive: bool,
    #[serde(default, deserialize_with = "de_lossy_i64")]
    pub sort_order: i64,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_i64")]
    pub latest_event_seq: i64,
    #[serde(default)]
    pub latest_event_at: Option<String>,
    #[serde(default)]
    pub latest_event_type: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_i64")]
    pub history_revision: i64,
    #[serde(default, deserialize_with = "de_lossy_i64")]
    pub latest_agent_event_seq: i64,
    #[serde(default, deserialize_with = "de_lossy_i64")]
    pub last_read_agent_event_seq: i64,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub manual_unread: bool,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub running: bool,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub needs_user_action: bool,
    #[serde(default)]
    pub emergency_alert: Option<EmergencyAlert>,
    #[serde(default)]
    pub goal: Option<GoalState>,
    #[serde(default)]
    pub context_used_tokens: Option<u64>,
    #[serde(default)]
    pub context_window_tokens: Option<u64>,
    #[serde(default)]
    pub provider_session_id: Option<String>,
    #[serde(default)]
    pub global_lsn: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ChatReference {
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub server_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub action: Option<String>, // send | ask | read
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct TeamReference {
    #[serde(default)]
    pub team_id: String,
    #[serde(default)]
    pub target: String, // @@bulletin | @@NAME | skill slug
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Skeleton-first large payload descriptor: keeps wire traffic tiny on low-bandwidth links.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BlobRef {
    pub sha256: String,
    pub byte_size: u64,
    #[serde(default)]
    pub head_preview: String,
    #[serde(default)]
    pub tail_preview: String,
    #[serde(default)]
    pub mime_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Event {
    #[serde(default, deserialize_with = "de_lossy_i64")]
    pub seq: i64,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default, rename = "type")]
    pub event_type: String,
    #[serde(default)]
    pub ts: String,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub queued_id: Option<String>,
    #[serde(default)]
    pub backend: Option<Backend>,
    #[serde(default, deserialize_with = "de_lossy_opt_string")]
    pub prompt: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_opt_string")]
    pub text: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_opt_string")]
    pub result_text: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_opt_string")]
    pub message: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_input: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "de_lossy_opt_string")]
    pub output: Option<String>,
    #[serde(default)]
    pub output_blob: Option<BlobRef>,
    #[serde(default)]
    pub phase: Option<String>,
    #[serde(default)]
    pub reasoning_after_seq: Option<i64>,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub partial: bool,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub imported: bool,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub metadata_only: bool,
    #[serde(default)]
    pub mailbox_wake_id: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub provider_generated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered_after_restart: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_resume_enrolled: Option<bool>,
    #[serde(default)]
    pub provider_runtime_context: Option<String>,
    #[serde(default)]
    pub source_session_id: Option<String>,
    #[serde(default)]
    pub target_session_id: Option<String>,
    #[serde(default)]
    pub source_title: Option<String>,
    #[serde(default)]
    pub target_title: Option<String>,
    #[serde(default)]
    pub handoff_id: Option<String>,
    #[serde(default)]
    pub handoff_status: Option<String>,
    #[serde(default)]
    pub delivery_mode: Option<String>,
    #[serde(default)]
    pub chat_references: Vec<ChatReference>,
    #[serde(default)]
    pub team_references: Vec<TeamReference>,
    #[serde(default)]
    pub file_ids: Vec<String>,
    #[serde(default)]
    pub history_revision: Option<i64>,
    #[serde(default)]
    pub subagent_id: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QueuedTurn {
    pub id: String,
    pub session_id: String,
    pub prompt: String,
    #[serde(default)]
    pub file_ids: Vec<String>,
    #[serde(default)]
    pub chat_references: Vec<ChatReference>,
    #[serde(default)]
    pub team_references: Vec<TeamReference>,
    #[serde(default)]
    pub position: i64,
    #[serde(default)]
    pub mode: String, // queue | steer
    pub created_at: String,
    #[serde(default)]
    pub client_request_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Job {
    pub id: String,
    pub session_id: String,
    pub title: String,
    pub prompt: String,
    #[serde(default)]
    pub cron_expression: Option<String>,
    #[serde(default)]
    pub interval_seconds: Option<u64>,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub context_mode: String, // chat | standalone
    #[serde(default)]
    pub archive_successful_runs: bool,
    #[serde(default)]
    pub next_run_at_iso: Option<String>,
    #[serde(default)]
    pub last_run_at: Option<String>,
    #[serde(default)]
    pub run_count: u64,
    #[serde(default)]
    pub max_runs: Option<u64>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Surface {
    pub id: String,
    pub kind: String, // terminal | browser
    #[serde(default)]
    pub name: Option<String>,
    pub folder: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub page_title: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GroupChat {
    pub id: String,
    pub title: String,
    pub members: Vec<GroupChatMember>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub latest_seq: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GroupChatMember {
    pub server_id: String,
    pub session_id: String,
    pub title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PinnedItem {
    pub id: String,
    pub session_id: String,
    pub event_seq: i64,
    pub label: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentFile {
    pub id: String,
    pub session_id: String,
    pub name: String,
    pub size: u64,
    pub mime_type: String,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub thumbnail_blob_sha256: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CanvasSummary {
    pub id: String,
    pub session_id: String,
    pub name: String,
    pub title: String,
    pub revision: u64,
    pub compiled_blob_sha256: Option<String>,
    pub source_blob_sha256: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SideChatThread {
    pub id: String,
    pub parent_session_id: String,
    #[serde(default)]
    pub anchor_event_seq: Option<i64>,
    #[serde(default)]
    pub canvas_id: Option<String>,
    pub question: String,
    #[serde(default)]
    pub answer: Option<String>,
    pub status: String, // running | completed | cancelled | error
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkspaceGitFile {
    pub path: String,
    pub status: String, // modified | added | deleted | untracked | conflicted
    pub staged: bool,
    #[serde(default)]
    pub additions: usize,
    #[serde(default)]
    pub deletions: usize,
    #[serde(default)]
    pub diff_preview: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkspaceGitSnapshot {
    pub branch: String,
    pub head_oid: String,
    pub status_fingerprint: String,
    pub files: Vec<WorkspaceGitFile>,
    pub has_conflicts: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamMailMessage {
    pub id: String,
    pub team_id: String,
    pub thread_id: String,
    pub sender: String,
    pub recipient: String,
    pub subject: String,
    pub body: String,
    pub created_at: String,
    pub read: bool,
    #[serde(default)]
    pub dismissed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SecurePeer {
    pub peer_id: String,
    pub name: String,
    pub public_key_hex: String,
    pub status: String, // pending | approved | revoked
    pub endpoint: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RemoteServerEntry {
    pub id: String,
    pub name: String,
    pub ssh_host: String,
    pub transport: String, // quic | mux_pipe | ssh | loopback
    pub connected: bool,
    #[serde(default)]
    pub rtt_ms: Option<u32>,
    #[serde(default)]
    pub estimated_bps: Option<u64>,
    #[serde(default)]
    pub server_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Health {
    pub ok: bool,
    #[serde(default)]
    pub server_identity: Option<String>,
    #[serde(default)]
    pub server_name: Option<String>,
    #[serde(default)]
    pub server_instance_id: Option<String>,
    #[serde(default)]
    pub server_version: Option<String>,
    #[serde(default)]
    pub api_contract_version: u32,
    #[serde(default)]
    pub global_lsn: u64,
    #[serde(default)]
    pub quic_port: Option<u16>,
    #[serde(default)]
    pub active: Vec<String>,
    #[serde(default)]
    pub queued: BTreeMap<String, usize>,
    #[serde(default)]
    pub surfaces_revision: u64,
    #[serde(default)]
    pub folder_order_revision: u64,
    #[serde(default)]
    pub group_chats_revision: u64,
    #[serde(default)]
    pub default_cwd: Option<String>,
    #[serde(default)]
    pub auth_required: bool,
    #[serde(default)]
    pub websocket_runtime: bool,
    #[serde(default)]
    pub capabilities: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub runtimes: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServerProfile {
    pub id: String,
    pub name: String,
    pub server_url: String,
    #[serde(default)]
    pub quic_addr: Option<String>,
    #[serde(default)]
    pub cert_fingerprint_sha256: Option<String>,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub server_identity: Option<String>,
    #[serde(default)]
    pub ssh_host: Option<String>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub preferred_transport: TransportKind,
    #[serde(default)]
    pub bandwidth_mode: BandwidthMode,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TerminalRowDiff {
    pub row: u16,
    pub text: String,
    /// Compact RLE color/attribute runs encoded as hex/tag string to keep frames small.
    #[serde(default)]
    pub attrs: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TerminalScreenSnapshot {
    pub session_id: String,
    pub cols: u16,
    pub rows: u16,
    pub cursor_row: u16,
    pub cursor_col: u16,
    pub cursor_visible: bool,
    pub generation: u64,
    pub full_refresh: bool,
    pub changed_rows: Vec<TerminalRowDiff>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NetworkMetrics {
    pub transport: TransportKind,
    pub bandwidth_mode: BandwidthMode,
    pub rtt_ms: u32,
    pub estimated_bps: u64,
    pub bytes_raw_in: u64,
    pub bytes_wire_in: u64,
    pub bytes_raw_out: u64,
    pub bytes_wire_out: u64,
    pub frames_coalesced: u64,
    pub reconnect_count: u64,
}

impl Default for NetworkMetrics {
    fn default() -> Self {
        Self {
            transport: TransportKind::Adk2Quic,
            bandwidth_mode: BandwidthMode::Auto,
            rtt_ms: 0,
            estimated_bps: 0,
            bytes_raw_in: 0,
            bytes_wire_in: 0,
            bytes_raw_out: 0,
            bytes_wire_out: 0,
            frames_coalesced: 0,
            reconnect_count: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuntimeOptionItem {
    pub value: String,
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuntimeBackendCatalog {
    pub backend: String,
    pub label: String,
    pub available: bool,
    pub default_model: String,
    pub default_effort: String,
    pub models: Vec<RuntimeOptionItem>,
    pub efforts: Vec<RuntimeOptionItem>,
    pub permission_modes: Vec<RuntimeOptionItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuntimeCatalogSnapshot {
    pub backends: Vec<RuntimeBackendCatalog>,
}

impl Default for RuntimeCatalogSnapshot {
    fn default() -> Self {
        let std_permissions = vec![
            RuntimeOptionItem {
                value: "default".into(),
                label: "Default · Ask on writes".into(),
                description: Some("Prompt before shell commands and edits".into()),
            },
            RuntimeOptionItem {
                value: "auto_edit".into(),
                label: "Auto-edit".into(),
                description: Some("Approve file edits automatically, ask on shell".into()),
            },
            RuntimeOptionItem {
                value: "full_access".into(),
                label: "Full access · No prompts".into(),
                description: Some("Run tools and commands without approval prompts".into()),
            },
            RuntimeOptionItem {
                value: "plan".into(),
                label: "Plan mode".into(),
                description: Some("Read-only analysis and planning without mutations".into()),
            },
        ];
        Self {
            backends: vec![
                RuntimeBackendCatalog {
                    backend: "claude".into(),
                    label: "Claude".into(),
                    available: true,
                    default_model: "Opus 4.8".into(),
                    default_effort: "high".into(),
                    models: vec![
                        RuntimeOptionItem { value: "Opus 4.8".into(), label: "Opus 4.8".into(), description: Some("Deepest reasoning and architecture".into()) },
                        RuntimeOptionItem { value: "Sonnet 4.6".into(), label: "Sonnet 4.6".into(), description: Some("Fast everyday coding and review".into()) },
                        RuntimeOptionItem { value: "Haiku 4.5".into(), label: "Haiku 4.5".into(), description: Some("Ultra-low latency edits".into()) },
                    ],
                    efforts: vec![
                        RuntimeOptionItem { value: "low".into(), label: "Low".into(), description: None },
                        RuntimeOptionItem { value: "medium".into(), label: "Medium".into(), description: None },
                        RuntimeOptionItem { value: "high".into(), label: "High".into(), description: None },
                        RuntimeOptionItem { value: "max".into(), label: "Max".into(), description: None },
                    ],
                    permission_modes: std_permissions.clone(),
                },
                RuntimeBackendCatalog {
                    backend: "codex".into(),
                    label: "Codex".into(),
                    available: true,
                    default_model: "GPT-5.5".into(),
                    default_effort: "xhigh".into(),
                    models: vec![
                        RuntimeOptionItem { value: "GPT-5.5".into(), label: "GPT-5.5".into(), description: Some("Flagship agentic coding model".into()) },
                        RuntimeOptionItem { value: "GPT-5.6-Sol".into(), label: "GPT-5.6-Sol".into(), description: Some("High-throughput repository agent".into()) },
                        RuntimeOptionItem { value: "gpt-6-astra".into(), label: "gpt-6-astra".into(), description: Some("Long-horizon autonomous reasoning".into()) },
                        RuntimeOptionItem { value: "o4-mini".into(), label: "o4-mini".into(), description: Some("Fast structured reasoning".into()) },
                    ],
                    efforts: vec![
                        RuntimeOptionItem { value: "low".into(), label: "low".into(), description: None },
                        RuntimeOptionItem { value: "medium".into(), label: "medium".into(), description: None },
                        RuntimeOptionItem { value: "high".into(), label: "high".into(), description: None },
                        RuntimeOptionItem { value: "xhigh".into(), label: "xhigh".into(), description: None },
                        RuntimeOptionItem { value: "ultra".into(), label: "ultra".into(), description: None },
                    ],
                    permission_modes: std_permissions.clone(),
                },
                RuntimeBackendCatalog {
                    backend: "cursor".into(),
                    label: "Cursor".into(),
                    available: true,
                    default_model: "Auto".into(),
                    default_effort: "high".into(),
                    models: vec![
                        RuntimeOptionItem { value: "Auto".into(), label: "Auto".into(), description: Some("Server-selected best available model".into()) },
                        RuntimeOptionItem { value: "Claude 4.6 Sonnet".into(), label: "Claude 4.6 Sonnet".into(), description: None },
                        RuntimeOptionItem { value: "GPT-5.5".into(), label: "GPT-5.5".into(), description: None },
                    ],
                    efforts: vec![
                        RuntimeOptionItem { value: "medium".into(), label: "medium".into(), description: None },
                        RuntimeOptionItem { value: "high".into(), label: "high".into(), description: None },
                    ],
                    permission_modes: std_permissions.clone(),
                },
                RuntimeBackendCatalog {
                    backend: "gemini".into(),
                    label: "Antigravity".into(),
                    available: true,
                    default_model: "gemini-4-neon".into(),
                    default_effort: "xhigh".into(),
                    models: vec![
                        RuntimeOptionItem { value: "gemini-4-neon".into(), label: "Gemini 4 Neon".into(), description: Some("Default Antigravity flagship model".into()) },
                        RuntimeOptionItem { value: "gemini-4-argon".into(), label: "Gemini 4 Argon".into(), description: Some("Fallback Antigravity model".into()) },
                        RuntimeOptionItem { value: "gemini-2.5-pro".into(), label: "Gemini 2.5 Pro".into(), description: Some("1M context multimodal reasoning".into()) },
                        RuntimeOptionItem { value: "gemini-2.5-flash".into(), label: "Gemini 2.5 Flash".into(), description: Some("Fast high-volume execution".into()) },
                    ],
                    efforts: vec![
                        RuntimeOptionItem { value: "low".into(), label: "Low".into(), description: None },
                        RuntimeOptionItem { value: "medium".into(), label: "Medium".into(), description: None },
                        RuntimeOptionItem { value: "high".into(), label: "High".into(), description: None },
                        RuntimeOptionItem { value: "xhigh".into(), label: "XHigh".into(), description: None },
                    ],
                    permission_modes: std_permissions.clone(),
                },
                RuntimeBackendCatalog {
                    backend: "opencode".into(),
                    label: "OpenCode".into(),
                    available: true,
                    default_model: "Server default".into(),
                    default_effort: "medium".into(),
                    models: vec![
                        RuntimeOptionItem { value: "Server default".into(), label: "Server default".into(), description: None },
                    ],
                    efforts: vec![
                        RuntimeOptionItem { value: "medium".into(), label: "medium".into(), description: None },
                        RuntimeOptionItem { value: "high".into(), label: "high".into(), description: None },
                    ],
                    permission_modes: std_permissions,
                },
            ],
        }
    }
}
