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

    pub fn session_id_extra_key(&self) -> &'static str {
        match self {
            Backend::Claude => "claude_session_id",
            Backend::Codex => "codex_thread_id",
            Backend::Cursor => "cursor_session_id",
            Backend::OpenCode => "opencode_session_id",
            Backend::Gemini => "gemini_session_id",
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

fn de_lossy_usize<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match val {
        Some(serde_json::Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_i64().filter(|&v| v >= 0).map(|v| v as u64))
            .or_else(|| n.as_f64().filter(|&v| v >= 0.0).map(|v| v as u64))
            .unwrap_or(0) as usize,
        Some(serde_json::Value::String(s)) => s.parse::<usize>().unwrap_or(0),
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

fn de_lossy_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match val {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => s,
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    })
}

fn ser_timestamp_or_string<S>(value: &str, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let trimmed = value.trim();
    if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(ms) = trimmed.parse::<i64>() {
            return serializer.serialize_i64(ms);
        }
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return serializer.serialize_i64(dt.timestamp_millis().max(0));
    }
    serializer.serialize_str(value)
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_bool", skip_serializing_if = "is_false")]
    pub backend_locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_from: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "de_lossy_bool", skip_serializing_if = "is_false")]
    pub memory_forked: bool,
    #[serde(default, deserialize_with = "de_lossy_bool", skip_serializing_if = "is_false")]
    pub memory_seed_used: bool,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_at: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<String>,
    // load-bearing: mutable boolean/counter flags that transition back from true/>0 to false/0
    // MUST always serialize explicitly so clients merging Session summaries never retain stale
    // badges (`needs_user_action: true`, `pending_interaction_count: 1`, `handover_and_archive: true`).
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_agent_event_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_agent_event_type: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_i64")]
    pub last_read_agent_event_seq: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_read_agent_event_at: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub manual_unread: bool,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub running: bool,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub needs_user_action: bool,
    #[serde(default, deserialize_with = "de_lossy_usize")]
    pub pending_interaction_count: usize,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub codex_needs_user_action: bool,
    #[serde(default, deserialize_with = "de_lossy_usize")]
    pub codex_pending_interaction_count: usize,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub claude_needs_user_action: bool,
    #[serde(default, deserialize_with = "de_lossy_usize")]
    pub claude_pending_interaction_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency_alert: Option<EmergencyAlert>,
    #[serde(default, deserialize_with = "de_lossy_usize", skip_serializing_if = "is_zero_usize")]
    pub unacknowledged_emergency_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<GoalState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_goal: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_goal_time_budget_seconds: Option<u64>,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub codex_goal_time_budget_exhausted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gemini_goal: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_job_run: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_limit_control: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_transport: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub claude_stop_fence_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_provider_catalog: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_thread_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_used_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_session_id: Option<String>,
    #[serde(default)]
    pub global_lsn: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Session {
    /// Returns the provider's native session/thread ID regardless of whether it was persisted on
    /// `provider_session_id`, on the backend-specific legacy key (`claude_session_id`,
    /// `codex_thread_id`, `cursor_session_id`, `gemini_session_id`, `opencode_session_id`), or on
    /// generic legacy `session_id`.
    pub fn effective_provider_session_id(&self) -> Option<&str> {
        fn non_empty(v: Option<&str>) -> Option<&str> {
            v.map(str::trim).filter(|s| !s.is_empty())
        }
        non_empty(self.provider_session_id.as_deref())
            .or_else(|| non_empty(self.extra.get(self.backend.session_id_extra_key()).and_then(|v| v.as_str())))
            .or_else(|| non_empty(self.extra.get("session_id").and_then(|v| v.as_str())))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ChatReference {
    #[serde(default)]
    pub session_id: String,
    #[serde(default, alias = "title", skip_serializing_if = "Option::is_none")]
    pub display_title_snapshot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_text_start: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_text_end: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>, // route | request_reply | instruction | final_result | direct_message
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_intent: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handover_archive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handover_archive_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_kind: Option<String>, // secure_peer | cross_server
    #[serde(default, alias = "server_id", skip_serializing_if = "Option::is_none")]
    pub target_server_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_connection_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_route_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_route_revision: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct TeamReference {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>, // recipient | skill
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient_kind: Option<String>, // server | human | all | all_servers
    #[serde(default)]
    pub team_id: String,
    #[serde(default, alias = "target")]
    pub target_id: String, // @@bulletin | @@NAME | all | all_servers | skill slug
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name_snapshot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_text_start: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_text_end: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_intent: Option<bool>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<Backend>,
    #[serde(default, deserialize_with = "de_lossy_opt_string", skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_opt_string", skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_opt_string", skip_serializing_if = "Option::is_none")]
    pub result_text: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_opt_string", skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<bool>,
    #[serde(default, deserialize_with = "de_lossy_bool", skip_serializing_if = "std::ops::Not::not")]
    pub server_internal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_input: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "de_lossy_opt_string", skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_blob: Option<BlobRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_after_seq: Option<i64>,
    #[serde(default, deserialize_with = "de_lossy_bool", skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
    #[serde(default, deserialize_with = "de_lossy_bool", skip_serializing_if = "std::ops::Not::not")]
    pub imported: bool,
    #[serde(default, deserialize_with = "de_lossy_bool", skip_serializing_if = "std::ops::Not::not")]
    pub metadata_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mailbox_wake_id: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_bool", skip_serializing_if = "std::ops::Not::not")]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_runtime_context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chat_references: Vec<ChatReference>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub team_references: Vec<TeamReference>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_revision: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct QueuedTurn {
    #[serde(default, rename = "queued_id", alias = "id")]
    pub id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub file_ids: Vec<String>,
    #[serde(default)]
    pub chat_references: Vec<ChatReference>,
    #[serde(default)]
    pub team_references: Vec<TeamReference>,
    #[serde(default, deserialize_with = "de_lossy_i64")]
    pub position: i64,
    #[serde(default)]
    pub mode: String, // queue | steer
    #[serde(default)]
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<Backend>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promoted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_selection: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_scheduled_run_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest_job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_chat_envelope_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_chat_exchange_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secure_peer_envelope_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_edited_by_user: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_chat_id: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Job {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub cron_expression: Option<String>,
    #[serde(default)]
    pub interval_seconds: Option<u64>,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub enabled: bool,
    #[serde(default)]
    pub context_mode: String, // chat | standalone
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub archive_successful_runs: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<f64>,
    #[serde(default)]
    pub next_run_at_iso: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_run_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_run_at_iso: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_run_at: Option<String>,
    #[serde(default)]
    pub last_run_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_started_at: Option<String>,
    #[serde(default, rename = "loop", skip_serializing_if = "Option::is_none")]
    pub loop_enabled: Option<bool>,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub manual_run_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rrule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<Backend>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chat_references: Vec<ChatReference>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub team_references: Vec<TeamReference>,
    #[serde(default)]
    pub run_count: u64,
    #[serde(default)]
    pub max_runs: Option<u64>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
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
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub members: Vec<GroupChatMember>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub latest_seq: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GroupChatMember {
    #[serde(alias = "server_identity", default)]
    pub server_id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct PinnedItem {
    #[serde(default)]
    pub id: String,
    #[serde(default, rename = "sessionId", alias = "session_id")]
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>, // "message" | "file"
    #[serde(
        default,
        rename = "eventId",
        alias = "event_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub event_id: Option<String>,
    #[serde(default, deserialize_with = "de_lossy_i64", skip_serializing_if = "is_zero_i64")]
    pub event_seq: i64,
    #[serde(
        default,
        rename = "fileId",
        alias = "file_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub file_id: Option<String>,
    #[serde(
        default,
        rename = "fileSessionId",
        alias = "file_session_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub file_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(
        default,
        rename = "createdAt",
        alias = "created_at",
        serialize_with = "ser_timestamp_or_string",
        deserialize_with = "de_lossy_string"
    )]
    pub created_at: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct AgentFile {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default, rename = "filename", alias = "name")]
    pub name: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default, rename = "content_type", alias = "mime_type")]
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_blob_sha256: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_seq: Option<i64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct CanvasSummary {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compiled_blob_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_blob_sha256: Option<String>,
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
    #[serde(default, deserialize_with = "de_lossy_usize")]
    pub active_count: usize,
    #[serde(default)]
    pub active_runs: Vec<serde_json::Value>,
    #[serde(default)]
    pub active_sessions: Vec<String>,
    #[serde(default)]
    pub queued: BTreeMap<String, usize>,
    #[serde(default)]
    pub surfaces_revision: u64,
    #[serde(default)]
    pub folder_order_revision: u64,
    #[serde(default)]
    pub group_chats_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_backend: Option<String>,
    #[serde(default)]
    pub default_cwd: Option<String>,
    #[serde(default)]
    pub auth_required: bool,
    #[serde(default, deserialize_with = "de_lossy_bool")]
    pub managed_updates: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_update: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_service: Option<serde_json::Value>,
    #[serde(default)]
    pub websocket_runtime: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket_runtime_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_service_cgroup: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "de_lossy_usize")]
    pub claude_stop_fence_count: usize,
    #[serde(default, deserialize_with = "de_lossy_usize")]
    pub update_blocking_queued_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_guard: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_health_log: Option<serde_json::Value>,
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
                    default_model: String::new(),
                    default_effort: "high".into(),
                    models: vec![
                        RuntimeOptionItem {
                            value: String::new(),
                            label: "CLI default".into(),
                            description: Some("Use the Claude CLI configured default model".into()),
                        },
                        RuntimeOptionItem {
                            value: "claude-opus-5".into(),
                            label: "Opus 5".into(),
                            description: Some("Deepest reasoning and architecture".into()),
                        },
                        RuntimeOptionItem {
                            value: "claude-sonnet-5".into(),
                            label: "Sonnet 5".into(),
                            description: Some("Fast everyday coding and review".into()),
                        },
                        RuntimeOptionItem {
                            value: "claude-haiku-4-5-20251001".into(),
                            label: "Haiku 4.5".into(),
                            description: Some("Ultra-low latency edits".into()),
                        },
                        RuntimeOptionItem {
                            value: "claude-opus-4-8".into(),
                            label: "Opus 4.8".into(),
                            description: Some("Previous flagship Opus model".into()),
                        },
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
                    default_model: "gpt-5.5".into(),
                    default_effort: "xhigh".into(),
                    models: vec![
                        RuntimeOptionItem {
                            value: "gpt-5.6-sol".into(),
                            label: "GPT-5.6-Sol".into(),
                            description: Some("High-throughput repository agent".into()),
                        },
                        RuntimeOptionItem {
                            value: "gpt-5.6-terra".into(),
                            label: "GPT-5.6-Terra".into(),
                            description: Some("Balanced agentic coding model".into()),
                        },
                        RuntimeOptionItem {
                            value: "gpt-5.6-luna".into(),
                            label: "GPT-5.6-Luna".into(),
                            description: Some("Fast agentic coding model".into()),
                        },
                        RuntimeOptionItem {
                            value: "gpt-5.5".into(),
                            label: "GPT-5.5".into(),
                            description: Some("Default Codex model".into()),
                        },
                        RuntimeOptionItem {
                            value: "gpt-5.4".into(),
                            label: "GPT-5.4".into(),
                            description: Some("Previous generation Codex model".into()),
                        },
                        RuntimeOptionItem {
                            value: "gpt-5.4-mini".into(),
                            label: "GPT-5.4-Mini".into(),
                            description: Some("Fast structured reasoning".into()),
                        },
                    ],
                    efforts: vec![
                        RuntimeOptionItem { value: "low".into(), label: "low".into(), description: None },
                        RuntimeOptionItem { value: "medium".into(), label: "medium".into(), description: None },
                        RuntimeOptionItem { value: "high".into(), label: "high".into(), description: None },
                        RuntimeOptionItem { value: "xhigh".into(), label: "xhigh".into(), description: None },
                        RuntimeOptionItem { value: "max".into(), label: "max".into(), description: None },
                        RuntimeOptionItem { value: "ultra".into(), label: "ultra".into(), description: None },
                    ],
                    permission_modes: std_permissions.clone(),
                },
                RuntimeBackendCatalog {
                    backend: "cursor".into(),
                    label: "Cursor".into(),
                    available: true,
                    default_model: "gemini-4-neon-xhigh".into(),
                    default_effort: "high".into(),
                    models: vec![
                        RuntimeOptionItem {
                            value: String::new(),
                            label: "CLI default".into(),
                            description: Some("Use Cursor CLI default model selection".into()),
                        },
                        RuntimeOptionItem {
                            value: "gemini-4-neon-xhigh".into(),
                            label: "Gemini 4 Neon XHigh".into(),
                            description: Some("Default Cursor flagship model".into()),
                        },
                        RuntimeOptionItem {
                            value: "claude-sonnet-5".into(),
                            label: "Sonnet 5".into(),
                            description: None,
                        },
                        RuntimeOptionItem {
                            value: "gpt-5.5".into(),
                            label: "GPT-5.5".into(),
                            description: None,
                        },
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
                        RuntimeOptionItem {
                            value: "gemini-4-neon".into(),
                            label: "Gemini 4 Neon".into(),
                            description: Some("Default Antigravity flagship model".into()),
                        },
                        RuntimeOptionItem {
                            value: "gemini-4-argon".into(),
                            label: "Gemini 4 Argon".into(),
                            description: Some("Fallback Antigravity model".into()),
                        },
                        RuntimeOptionItem {
                            value: "gemini-2.5-pro".into(),
                            label: "Gemini 2.5 Pro".into(),
                            description: Some("1M context multimodal reasoning".into()),
                        },
                        RuntimeOptionItem {
                            value: "gemini-2.5-flash".into(),
                            label: "Gemini 2.5 Flash".into(),
                            description: Some("Fast high-volume execution".into()),
                        },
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
                    default_model: String::new(),
                    default_effort: "medium".into(),
                    models: vec![
                        RuntimeOptionItem {
                            value: String::new(),
                            label: "Server default".into(),
                            description: None,
                        },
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_dto_canonical_names_and_legacy_aliases_roundtrip() {
        // ChatReference accepts legacy `title` / `server_id` and emits canonical Python wire names.
        let legacy_chat: ChatReference = serde_json::from_str(
            r#"{"session_id":"s2","title":"Peer Chat","server_id":"srv_abc","action":"route"}"#,
        )
        .unwrap();
        assert_eq!(legacy_chat.display_title_snapshot.as_deref(), Some("Peer Chat"));
        assert_eq!(legacy_chat.target_server_identity.as_deref(), Some("srv_abc"));
        let chat_json = serde_json::to_value(&legacy_chat).unwrap();
        assert_eq!(chat_json["display_title_snapshot"], "Peer Chat");
        assert_eq!(chat_json["target_server_identity"], "srv_abc");
        assert!(chat_json.get("title").is_none());

        // TeamReference accepts legacy `target` and emits canonical `target_id`.
        let legacy_team: TeamReference = serde_json::from_str(
            r#"{"team_id":"team_1","target":"@@bulletin","kind":"recipient"}"#,
        )
        .unwrap();
        assert_eq!(legacy_team.target_id, "@@bulletin");
        let team_json = serde_json::to_value(&legacy_team).unwrap();
        assert_eq!(team_json["target_id"], "@@bulletin");
        assert!(team_json.get("target").is_none());

        // QueuedTurn serializes `queued_id` and accepts legacy `id`.
        let qt: QueuedTurn = serde_json::from_str(
            r#"{"id":"q_1","session_id":"s1","prompt":"hi","position":1,"mode":"queue","created_at":"2026-01-01T00:00:00Z","paused":true}"#,
        )
        .unwrap();
        assert_eq!(qt.id, "q_1");
        assert_eq!(qt.paused, Some(true));
        let qt_json = serde_json::to_value(&qt).unwrap();
        assert_eq!(qt_json["queued_id"], "q_1");
        assert!(qt_json.get("id").is_none());

        // AgentFile serializes `filename` / `content_type` and accepts legacy `name` / `mime_type`.
        let file: AgentFile = serde_json::from_str(
            r#"{"id":"f1","session_id":"s1","name":"a.png","size":42,"mime_type":"image/png","created_at":"t"}"#,
        )
        .unwrap();
        assert_eq!(file.name, "a.png");
        assert_eq!(file.mime_type, "image/png");
        let file_json = serde_json::to_value(&file).unwrap();
        assert_eq!(file_json["filename"], "a.png");
        assert_eq!(file_json["content_type"], "image/png");

        // PinnedItem supports both Electron/Python numeric createdAt + camelCase AND legacy snake_case.
        let pin: PinnedItem = serde_json::from_str(
            r#"{"id":"message:e1","sessionId":"s1","kind":"message","eventId":"e1","title":"Hello","createdAt":1733300000000}"#,
        )
        .unwrap();
        assert_eq!(pin.session_id, "s1");
        assert_eq!(pin.event_id.as_deref(), Some("e1"));
        let pin_json = serde_json::to_value(&pin).unwrap();
        assert_eq!(pin_json["sessionId"], "s1");
        assert_eq!(pin_json["createdAt"], 1733300000000i64);
        assert!(pin_json.get("event_seq").is_none());
        assert!(pin_json.get("label").is_none());

        // RFC3339 created_at on PinnedItem must ALSO serialize as integer epoch ms (never string).
        let rfc_pin = PinnedItem {
            id: "message:e2".into(),
            session_id: "s1".into(),
            kind: Some("message".into()),
            event_id: Some("e2".into()),
            title: Some("Checkpoint".into()),
            created_at: "2026-12-06T00:00:00Z".into(),
            ..Default::default()
        };
        let rfc_json = serde_json::to_value(&rfc_pin).unwrap();
        assert_eq!(rfc_json["createdAt"].as_i64(), Some(1796515200000i64));
        assert!(rfc_json["createdAt"].is_i64());
        assert!(rfc_json.get("label").is_none());
        assert!(rfc_json.get("event_seq").is_none());

        // Session omits inactive emergency_alert and accepts null pending counts.
        let sess: Session = serde_json::from_str(
            r#"{"id":"s1","codex_pending_interaction_count":null,"claude_pending_interaction_count":2}"#,
        )
        .unwrap();
        assert_eq!(sess.codex_pending_interaction_count, 0);
        assert_eq!(sess.claude_pending_interaction_count, 2);
        let sess_json = serde_json::to_value(&sess).unwrap();
        assert!(sess_json.get("emergency_alert").is_none());
        // Cleared pending-interaction and handover flags must serialize explicit false/0 tombstones
        // so clients merging Session summaries never retain stale waiting badges.
        let cleared_json = serde_json::to_value(&Session { id: "s_clear".into(), ..Default::default() }).unwrap();
        assert_eq!(cleared_json.get("needs_user_action"), Some(&serde_json::json!(false)));
        assert_eq!(cleared_json.get("pending_interaction_count"), Some(&serde_json::json!(0)));
        assert_eq!(cleared_json.get("codex_needs_user_action"), Some(&serde_json::json!(false)));
        assert_eq!(cleared_json.get("codex_pending_interaction_count"), Some(&serde_json::json!(0)));
        assert_eq!(cleared_json.get("claude_needs_user_action"), Some(&serde_json::json!(false)));
        assert_eq!(cleared_json.get("claude_pending_interaction_count"), Some(&serde_json::json!(0)));
        assert_eq!(cleared_json.get("handover_and_archive"), Some(&serde_json::json!(false)));
        assert_eq!(cleared_json.get("codex_goal_time_budget_exhausted"), Some(&serde_json::json!(false)));
        assert_eq!(cleared_json.get("claude_stop_fence_pending"), Some(&serde_json::json!(false)));

        // Session::effective_provider_session_id resolves provider_session_id, backend-specific legacy keys, and session_id.
        for (backend, key, expected) in [
            ("claude", "claude_session_id", "4c841ea8-d82d-4fc3-bff0-4f6f3168602d"),
            ("codex", "codex_thread_id", "019a3f2c-7b1e-7c43-9a51-0d6e8f2b4c11"),
            ("cursor", "cursor_session_id", "c0ffee12-3456-4789-abcd-ef0123456789"),
            ("gemini", "gemini_session_id", "0b1c2d3e-4f50-4617-8293-a4b5c6d7e8f9"),
            ("opencode", "opencode_session_id", "ses_5f1e2d3c4b5a69788796a5b4c3"),
        ] {
            let legacy: Session = serde_json::from_value(serde_json::json!({
                "id": "sess_legacy",
                "backend": backend,
                key: format!("  {expected}  "),
            }))
            .unwrap();
            assert_eq!(legacy.effective_provider_session_id(), Some(expected));
        }
        let generic: Session = serde_json::from_value(serde_json::json!({
            "id": "sess_generic",
            "backend": "claude",
            "session_id": "4c841ea8-d82d-4fc3-bff0-4f6f3168602d",
        }))
        .unwrap();
        assert_eq!(generic.effective_provider_session_id(), Some("4c841ea8-d82d-4fc3-bff0-4f6f3168602d"));
        let preferred: Session = serde_json::from_value(serde_json::json!({
            "id": "sess_pref",
            "backend": "claude",
            "provider_session_id": "new-id",
            "claude_session_id": "old-id",
        }))
        .unwrap();
        assert_eq!(preferred.effective_provider_session_id(), Some("new-id"));
        let empty: Session = serde_json::from_value(serde_json::json!({
            "id": "sess_empty",
            "backend": "claude",
            "provider_session_id": "   ",
        }))
        .unwrap();
        assert_eq!(empty.effective_provider_session_id(), None);

        // RuntimeCatalogSnapshot defaults contain no invalid display slugs.
        let catalog = RuntimeCatalogSnapshot::default();
        for backend in &catalog.backends {
            assert!(!matches!(
                backend.default_model.as_str(),
                "Opus 4.8" | "GPT-5.5" | "Auto" | "Server default"
            ));
            for m in &backend.models {
                assert!(!matches!(
                    m.value.as_str(),
                    "Opus 4.8" | "Sonnet 4.6" | "Haiku 4.5" | "GPT-5.5" | "Auto" | "Server default" | "Claude 4.6 Sonnet"
                ));
            }
        }
    }
}
