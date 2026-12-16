use agentsdock_proto::{Backend, BlobRef, Event, Session};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Compacts oversized tool/command output to a skeleton-first representation so low-bandwidth
/// clients only pay for head+tail preview until the user expands the full blob on demand.
pub fn compact_event_for_bandwidth(ev: &mut Event, threshold_bytes: usize) -> Option<(String, Vec<u8>)> {
    if threshold_bytes == 0 {
        return None;
    }
    let Some(ref raw_output) = ev.output else {
        return None;
    };
    if raw_output.len() <= threshold_bytes {
        return None;
    }
    let bytes = raw_output.as_bytes().to_vec();
    let sha256 = hex::encode(Sha256::digest(&bytes));
    let preview_half = (threshold_bytes / 2).clamp(256, 2048);
    let head = safe_utf8_prefix(raw_output, preview_half);
    let tail = safe_utf8_suffix(raw_output, preview_half);
    ev.output_blob = Some(BlobRef {
        sha256: sha256.clone(),
        byte_size: bytes.len() as u64,
        head_preview: head.to_string(),
        tail_preview: tail.to_string(),
        mime_type: Some("text/plain".into()),
    });
    ev.output = None;
    Some((sha256, bytes))
}

fn format_tool_input_preview(tool_name: &str, input: Option<&serde_json::Value>) -> String {
    let Some(v) = input else {
        return String::new();
    };
    let leaf = tool_name
        .rsplit(|c| c == ':' || c == '.' || c == '/')
        .next()
        .unwrap_or(tool_name)
        .to_lowercase();
    if let Some(obj) = v.as_object() {
        if matches!(leaf.as_str(), "run_command" | "bash" | "shell" | "exec") {
            if let Some(cmd) = obj
                .get("CommandLine")
                .or_else(|| obj.get("command"))
                .or_else(|| obj.get("cmd"))
                .and_then(|x| x.as_str())
            {
                return format!("$ {}", safe_utf8_prefix(cmd.trim(), 200));
            }
        }
        if matches!(leaf.as_str(), "read_file" | "read" | "edit_file" | "edit" | "write_file" | "write") {
            if let Some(path) = obj
                .get("file_path")
                .or_else(|| obj.get("Path"))
                .or_else(|| obj.get("path"))
                .and_then(|x| x.as_str())
            {
                return safe_utf8_prefix(path, 200).to_string();
            }
        }
    }
    let s = v.to_string();
    if s.len() > 240 {
        format!("{}...", safe_utf8_prefix(&s, 240))
    } else {
        s
    }
}

fn safe_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn safe_utf8_suffix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// Returns true if this event represents internal/cron/mailbox/provider control metadata
/// that must NEVER be rendered as a user-authored chat bubble.
pub fn is_internal_hidden_event(ev: &Event) -> bool {
    if ev.metadata_only
        || ev.mailbox_wake_id.is_some()
        || ev.server_internal
        || ev
            .extra
            .get("server_internal")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        || ev.event_type == "_event_sequence_checkpoint"
        || ev.event_type == "interaction_query"
        || ev.event_type == "task_notification"
    {
        return true;
    }
    // A clipped history page can start with an old Cursor reconnect sequence, not a new run.
    if ev.backend == Some(Backend::Cursor)
        && matches!(ev.event_type.as_str(), "connection" | "retry")
        && ev.is_error != Some(true)
        && !ev.extra.contains_key("error")
        && [&ev.message, &ev.text, &ev.prompt, &ev.result_text, &ev.output]
            .into_iter()
            .all(|field| field.as_ref().is_none_or(String::is_empty))
    {
        return true;
    }
    let purpose = ev
        .purpose
        .as_deref()
        .or_else(|| ev.extra.get("purpose").and_then(|v| v.as_str()));
    if matches!(
        purpose,
        Some("cross_chat_handoff_delivery" | "chat_mailbox_wake" | "handoff_digest_delivery")
    ) {
        return true;
    }
    if ev.provider_generated && matches!(ev.event_type.as_str(), "user_message" | "turn_started") {
        return true;
    }
    if matches!(
        ev.provider_runtime_context.as_deref(),
        Some("subagent_notification" | "provider_notice" | "turn_aborted")
    ) {
        return true;
    }
    false
}

const SERVER_INTERNAL_EXTRA_KEYS: &[&str] = &[
    "provider_cross_chat_route_snapshot",
    "secure_peer_route_snapshots",
    "restart_resume_client_capabilities",
    "_history_sync_checkpoint",
    "emergency_request_id",
    "emergency_request_digest",
];

fn json_value_is_truthy(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        serde_json::Value::Object(m) => !m.is_empty(),
    }
}

/// Shared egress sanitizer stripping server-internal recovery/auth fields, normalizing
/// `restart_resume_binding` -> `local_resume_enrolled: true`, and filling compatibility
/// `job.prompt = ""` when omitted.
pub fn client_safe_event(ev: &Event) -> Event {
    let mut out = ev.clone();
    for key in SERVER_INTERNAL_EXTRA_KEYS {
        out.extra.remove(*key);
    }
    if let Some(binding) = out.extra.remove("restart_resume_binding") {
        if json_value_is_truthy(&binding) {
            out.local_resume_enrolled = Some(true);
        }
    }
    if let Some(job_obj) = out.extra.get_mut("job").and_then(|v| v.as_object_mut()) {
        if !matches!(job_obj.get("prompt"), Some(serde_json::Value::String(_))) {
            job_obj.insert("prompt".into(), serde_json::Value::String(String::new()));
        }
    }
    out
}

/// Fast-path egress sanitizer for JSON payloads already persisted by `LocalStore`.
/// Avoids parsing & re-serializing `serde_json::Value` on the ~98% of ordinary events
/// that contain no internal, checkpoint, job, file, or artifact fields.
pub fn client_safe_persisted_event_json(raw: &str, session_id: &str) -> Option<String> {
    let needs_slow_path = raw.contains("server_internal")
        || raw.contains("_event_sequence_checkpoint")
        || raw.contains("\"file\"")
        || raw.contains("\"artifact\"")
        || raw.contains("\"job\"")
        || raw.contains("restart_resume_binding")
        || SERVER_INTERNAL_EXTRA_KEYS.iter().any(|k| raw.contains(k));
    if !needs_slow_path && raw.starts_with('{') && raw.ends_with('}') {
        return Some(raw.to_string());
    }
    client_safe_event_json(raw, session_id)
}

/// Shared JSON egress sanitizer for persisted event payloads (REST, WS, QUIC, exports).
/// Returns `None` if the event is server-internal, a sequence checkpoint, invalid JSON,
/// or references a nested `file`/`artifact` owned by a different session.
pub fn client_safe_event_json(raw: &str, session_id: &str) -> Option<String> {
    let mut val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object_mut()?;

    let is_server_internal = match obj.get("server_internal") {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        _ => false,
    };
    if is_server_internal {
        return None;
    }
    if obj.get("type").and_then(|v| v.as_str()) == Some("_event_sequence_checkpoint") {
        return None;
    }

    let owner = if !session_id.trim().is_empty() {
        session_id.trim()
    } else {
        obj.get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
    };
    if !owner.is_empty() {
        for key in ["file", "artifact"] {
            if let Some(record) = obj.get(key).and_then(|v| v.as_object()) {
                if let Some(rec_sid) = record
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if rec_sid != owner {
                        return None;
                    }
                }
            }
        }
    }

    for key in SERVER_INTERNAL_EXTRA_KEYS {
        obj.remove(*key);
    }
    if let Some(binding) = obj.remove("restart_resume_binding") {
        if json_value_is_truthy(&binding) {
            obj.insert("local_resume_enrolled".into(), serde_json::Value::Bool(true));
        }
    }
    if let Some(job_obj) = obj.get_mut("job").and_then(|v| v.as_object_mut()) {
        if !matches!(job_obj.get("prompt"), Some(serde_json::Value::String(_))) {
            job_obj.insert("prompt".into(), serde_json::Value::String(String::new()));
        }
    }

    serde_json::to_string(&val).ok()
}

fn event_item_id(ev: &Event) -> Option<&str> {
    ev.item_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ev.extra
                .get("item_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
}

fn event_is_delta(ev: &Event) -> bool {
    ev.delta
        .or_else(|| ev.extra.get("delta").and_then(|v| v.as_bool()))
        .unwrap_or(false)
}

pub(crate) fn event_merged_through_seq(ev: &Event) -> Option<i64> {
    ev.extra
        .get("merged_through_seq")
        .and_then(|v| v.as_i64())
        .filter(|&seq| seq > 0)
}

pub(crate) fn event_end_seq(ev: &Event) -> i64 {
    event_merged_through_seq(ev).map_or(ev.seq, |through| through.max(ev.seq))
}

/// Longest byte length `k` where `prev` ends with `next[..k]`, computed in O(|next|) via KMP.
fn suffix_prefix_overlap(prev: &str, next: &str) -> usize {
    let p = next.as_bytes();
    let t = prev.as_bytes();
    if p.is_empty() || t.is_empty() {
        return 0;
    }
    let mut pi = vec![0usize; p.len()];
    let mut j = 0usize;
    for i in 1..p.len() {
        while j > 0 && p[i] != p[j] {
            j = pi[j - 1];
        }
        if p[i] == p[j] {
            j += 1;
            pi[i] = j;
        }
    }
    let start = t.len().saturating_sub(p.len());
    let mut matched = 0usize;
    for (offset, &byte) in t[start..].iter().enumerate() {
        while matched > 0 && byte != p[matched] {
            matched = pi[matched - 1];
        }
        if byte == p[matched] {
            matched += 1;
        }
        if matched == p.len() && start + offset + 1 < t.len() {
            matched = pi[matched - 1];
        }
    }
    while matched > 0 && !next.is_char_boundary(matched) {
        matched = pi[matched - 1];
    }
    matched
}

/// Merge a streamed `assistant_text` delta chunk into an existing item while honoring
/// `merged_through_seq`: skips fully covered chunks, appends disjoint ones, and heals
/// partially overlapping coalesced spans from legacy caches or interrupted pagination.
pub(crate) fn merge_delta_text(
    prev_text: &mut String,
    prev_start_seq: i64,
    prev_merged_through: &mut Option<i64>,
    ev_seq: i64,
    ev_merged_through: Option<i64>,
    chunk: &str,
) {
    let ev_end = ev_merged_through.map_or(ev_seq, |through| through.max(ev_seq));
    let Some(prev_through) = *prev_merged_through else {
        prev_text.push_str(chunk);
        if ev_merged_through.is_some() {
            *prev_merged_through = Some(ev_end);
        }
        return;
    };
    let prev_end = prev_through.max(prev_start_seq);
    if ev_seq > prev_end {
        prev_text.push_str(chunk);
        *prev_merged_through = Some(prev_end.max(ev_end));
    } else if ev_end > prev_end {
        if ev_seq == prev_start_seq {
            prev_text.clear();
            prev_text.push_str(chunk);
        } else {
            let overlap = suffix_prefix_overlap(prev_text, chunk);
            prev_text.push_str(&chunk[overlap..]);
        }
        *prev_merged_through = Some(ev_end);
    }
}

fn event_tool_id(ev: &Event) -> Option<&str> {
    let tool_obj = ev.tool.as_ref().or_else(|| ev.extra.get("tool"));
    ev.tool_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ev.extra
                .get("tool_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            tool_obj
                .and_then(|t| t.get("id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
}

fn event_tool_name(ev: &Event) -> String {
    let tool_obj = ev.tool.as_ref().or_else(|| ev.extra.get("tool"));
    tool_obj
        .and_then(|t| t.get("name"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            tool_obj
                .and_then(|t| t.get("title"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| ev.tool_name.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or("tool")
        .to_string()
}

fn event_tool_input(ev: &Event) -> Option<&serde_json::Value> {
    let tool_obj = ev.tool.as_ref().or_else(|| ev.extra.get("tool"));
    tool_obj
        .and_then(|t| t.get("input"))
        .filter(|v| !v.is_null())
        .or(ev.tool_input.as_ref())
}

fn reasoning_summary_line(body: &str) -> String {
    let raw = body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let without_heading = {
        let trimmed_hashes = raw.trim_start_matches('#');
        if trimmed_hashes.len() < raw.len()
            && (trimmed_hashes.is_empty() || trimmed_hashes.starts_with(char::is_whitespace))
        {
            trimmed_hashes.trim_start()
        } else {
            raw
        }
    };
    let cleaned = without_heading.replace("**", "").replace('`', "");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "Thinking".to_string()
    } else {
        trimmed.chars().take(96).collect()
    }
}

fn is_gemini_invoke_subagent_async_launch(
    backend: Backend,
    tool_name: &str,
    is_err: bool,
    ev: &Event,
) -> bool {
    if backend != Backend::Gemini || is_err {
        return false;
    }
    let leaf = tool_name
        .rsplit(|c| c == ':' || c == '.' || c == '/')
        .next()
        .unwrap_or(tool_name);
    if !leaf.eq_ignore_ascii_case("invoke_subagent") {
        return false;
    }
    if ev.extra.get("stopped").and_then(|v| v.as_bool()) == Some(true) || ev.output_blob.is_some()
    {
        return false;
    }
    let raw = ev.output.as_deref().unwrap_or("").trim();
    if raw == "Antigravity CLI stopped before reporting the tool result." {
        return false;
    }
    if raw.is_empty() {
        return true;
    }
    let lower = raw.to_ascii_lowercase();
    lower.starts_with("created the following subagent")
        || raw.contains("\"conversationId\"")
        || (lower.contains("conversationid") && raw.contains(':'))
        || lower.contains("the subagent will send you a message when it has completed")
}

fn is_cross_chat_event_type(event_type: &str) -> bool {
    matches!(
        event_type,
        "cross_chat_handoff"
            | "cross_chat_mail"
            | "cross_chat_exchange"
            | "cross_chat_outgoing"
            | "cross_chat_incoming"
    ) || event_type.starts_with("cross_chat_handoff_")
        || event_type.starts_with("cross_chat_exchange_")
        || event_type.starts_with("chat_conversation_message_")
        || event_type.starts_with("handoff_digest_")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TimelineRow {
    UserMessage {
        seq: i64,
        ts: String,
        text: String,
        file_ids: Vec<String>,
        chat_refs: Vec<String>,
        team_refs: Vec<String>,
        editable: bool,
    },
    AssistantMessage {
        seq: i64,
        ts: String,
        run_id: Option<String>,
        text: String,
        partial: bool,
        backend: Option<Backend>,
    },
    ReasoningTrace {
        seq: i64,
        placement_seq: i64,
        ts: String,
        run_id: Option<String>,
        backend: Option<Backend>,
        summary: String,
        body: String,
        partial: bool,
        collapsed_by_default: bool,
    },
    ToolActivity {
        seq: i64,
        ts: String,
        run_id: Option<String>,
        tool_name: String,
        input_preview: String,
        output_preview: Option<String>,
        output_blob: Option<BlobRef>,
        status: String, // running | completed | error
    },
    CrossChatCard {
        seq: i64,
        ts: String,
        direction: String, // incoming | outgoing
        peer_session_id: String,
        peer_title: String,
        status: String,
        preview: String,
        handoff_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation_mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery_mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inbox_state: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to_message_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_server_identity: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_server_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_server_identity: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_server_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachments: Option<serde_json::Value>,
    },
    SubagentSummaryRow {
        subagent_id: String,
        first_seq: i64,
        last_seq: i64,
        status: String,
        step_count: usize,
        latest_text: String,
    },
    SystemNotice {
        seq: i64,
        ts: String,
        level: String, // info | warning | error | emergency | rewind
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SemanticRun {
    pub run_id: String,
    pub start_seq: i64,
    pub end_seq: i64,
    pub backend: Option<Backend>,
    pub active: bool,
    pub interrupted: bool,
    pub tool_count: usize,
    pub reasoning_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SubagentProjection {
    pub subagent_id: String,
    pub status: String,
    pub step_count: usize,
    #[serde(default)]
    pub first_seq: i64,
    pub last_seq: i64,
    pub latest_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct SemanticTimeline {
    pub rows: Vec<TimelineRow>,
    pub runs: Vec<SemanticRun>,
    pub subagents: Vec<SubagentProjection>,
    pub latest_seq: i64,
    pub active_run_id: Option<String>,
}

/// Projects raw ledger events into the exact provider-faithful semantic timeline used by
/// BOTH macOS and Android UIs (matching Claude, Codex, Cursor, Gemini, OpenCode native semantics).
pub fn project_semantic_timeline(events: &[Event], session_backend: Backend) -> SemanticTimeline {
    let mut rows: Vec<TimelineRow> = Vec::with_capacity(events.len());
    let mut runs_map: BTreeMap<String, SemanticRun> = BTreeMap::new();
    let mut subagent_map: BTreeMap<String, SubagentProjection> = BTreeMap::new();
    let mut active_run_id: Option<String> = None;
    let mut latest_seq = 0i64;

    // Track active streaming assistant delta accumulator per (run_id, item_id) so multiple token
    // deltas coalesce into a single assistant row anchored to the first chunk's seq.
    let mut open_assistant_idx: Option<(Option<String>, Option<String>, usize)> = None;
    // Keep (run_id, item_id) -> row index for streamed assistant items even across interleaved events.
    let mut assistant_rows_by_key: HashMap<(Option<String>, String), usize> = HashMap::new();
    // Track (start_seq, merged_through_seq) per coalesced assistant row to dedupe and heal overlaps.
    let mut assistant_seq_bounds: HashMap<usize, (i64, Option<i64>)> = HashMap::new();
    // Track active streaming reasoning delta accumulator per (run_id, item_id).
    let mut open_reasoning_idx: Option<(Option<String>, Option<String>, usize)> = None;
    // Deduplicate reasoning_delta / reasoning_summary / reasoning_done sharing (run_id, item_id).
    let mut reasoning_rows_by_key: HashMap<(Option<String>, String), usize> = HashMap::new();
    // Track open running tool rows keyed by tool_id for exact parallel tool pairing.
    let mut open_tools_by_id: HashMap<String, usize> = HashMap::new();
    // Track Gemini invoke_subagent tool rows kept in "running" after async launch receipts.
    let mut async_running_tool_indices: HashSet<usize> = HashSet::new();
    // Coalesce cross-chat / mailbox lifecycle events sharing an envelope/handoff/message/exchange ID.
    let mut cross_chat_rows_by_key: HashMap<String, usize> = HashMap::new();
    // Defer removal of deleted incoming mailbox cards until loop end so existing row indices stay valid.
    let mut suppressed_row_indices: HashSet<usize> = HashSet::new();

    // Collect closed `[from_seq, through_seq]` ranges from any `history_rewound` tombstones so
    // stale or unpruned rows inside a rewound range are never projected alongside replacement turns.
    let rewound_ranges: Vec<(i64, i64, i64)> = events
        .iter()
        .filter_map(|ev| {
            if ev.event_type != "history_rewound" {
                return None;
            }
            let from = ev.extra.get("from_seq").and_then(|v| v.as_i64())?;
            let through = ev.extra.get("through_seq").and_then(|v| v.as_i64())?;
            (from > 0 && through >= from).then_some((from, through, ev.seq))
        })
        .collect();

    for ev in events {
        let ev_end_seq = event_end_seq(ev);
        if ev.event_type != "reasoning_summary_stream" {
            latest_seq = latest_seq.max(ev_end_seq);
        }

        if !rewound_ranges.is_empty()
            && rewound_ranges
                .iter()
                .any(|&(f, t, tseq)| ev.seq >= f && ev.seq <= t && ev.seq != tseq)
        {
            continue;
        }

        if is_internal_hidden_event(ev) {
            // Wake / DM / digest delivery `turn_started` events hide the synthetic UserMessage
            // bubble, but MUST still register the run so `active_run_id` stays accurate while running.
            if ev.event_type == "turn_started" {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                let effective_backend = ev.backend.unwrap_or(session_backend);
                if let Some(ref rid) = ev.run_id {
                    let entry = runs_map.entry(rid.clone()).or_insert_with(|| SemanticRun {
                        run_id: rid.clone(),
                        start_seq: ev.seq,
                        end_seq: ev_end_seq,
                        backend: Some(effective_backend),
                        active: true,
                        interrupted: false,
                        tool_count: 0,
                        reasoning_count: 0,
                    });
                    entry.end_seq = entry.end_seq.max(ev_end_seq);
                    active_run_id = Some(rid.clone());
                }
            } else if ev.event_type == "turn_finished" || ev.event_type == "turn_stopped" {
                if let Some(ref rid) = ev.run_id {
                    if let Some(run) = runs_map.get_mut(rid) {
                        run.active = false;
                        run.end_seq = run.end_seq.max(ev_end_seq);
                        run.interrupted = ev.event_type == "turn_stopped"
                            || ev
                                .extra
                                .get("stopped")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                    }
                    if active_run_id.as_deref() == Some(rid.as_str()) {
                        active_run_id = None;
                    }
                }
            }
            continue;
        }

        let effective_backend = ev.backend.unwrap_or(session_backend);
        if let Some(ref rid) = ev.run_id {
            let entry = runs_map.entry(rid.clone()).or_insert_with(|| SemanticRun {
                run_id: rid.clone(),
                start_seq: ev.seq,
                end_seq: ev_end_seq,
                backend: Some(effective_backend),
                active: true,
                interrupted: false,
                tool_count: 0,
                reasoning_count: 0,
            });
            entry.end_seq = entry.end_seq.max(ev_end_seq);
        }

        // Subagent attribution tracking (`subagent_state` + legacy `ev.subagent_id`).
        let subagent_id = ev
            .subagent_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                ev.extra
                    .get("subagent_id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                if ev.event_type == "subagent_state" {
                    ev.extra
                        .get("subagent_tool_id")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                } else {
                    None
                }
            });
        if let Some(sub_id) = subagent_id {
            let sub = subagent_map
                .entry(sub_id.to_string())
                .or_insert_with(|| SubagentProjection {
                    subagent_id: sub_id.to_string(),
                    status: "running".into(),
                    step_count: 0,
                    first_seq: ev.seq,
                    last_seq: ev.seq,
                    latest_text: String::new(),
                });
            sub.step_count += 1;
            sub.first_seq = sub.first_seq.min(ev.seq);
            sub.last_seq = sub.last_seq.max(ev.seq);
            if let Some(t) = ev
                .extra
                .get("subagent_summary")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    ev.extra
                        .get("subagent_activity")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| ev.text.as_deref().filter(|s| !s.is_empty()))
                .or_else(|| ev.message.as_deref().filter(|s| !s.is_empty()))
            {
                sub.latest_text = t.chars().take(240).collect();
            }
            if let Some(raw_status) = ev
                .extra
                .get("subagent_status")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                sub.status = match raw_status.to_ascii_lowercase().as_str() {
                    "completed" | "done" | "finished" | "succeeded" => "completed".into(),
                    "interrupted" | "stopped" | "cancelled" | "canceled" | "killed" => "interrupted".into(),
                    "failed" | "error" => "failed".into(),
                    "running" | "starting" | "pending" | "in_progress" => "running".into(),
                    other => other.to_string(),
                };
            } else if ev.event_type == "subagent_finished" {
                sub.status = "completed".into();
            } else if ev.event_type == "subagent_interrupted" {
                sub.status = "interrupted".into();
            } else if ev.event_type == "subagent_failed" {
                sub.status = "failed".into();
            }
            if ev.event_type == "subagent_state" {
                if let Some(tool_id) = ev
                    .extra
                    .get("subagent_tool_id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    if let Some(&idx) = open_tools_by_id.get(tool_id) {
                        if let Some(TimelineRow::ToolActivity {
                            status,
                            output_preview,
                            ..
                        }) = rows.get_mut(idx)
                        {
                            if sub.status == "running" {
                                *status = "running".into();
                                async_running_tool_indices.insert(idx);
                            } else {
                                *status = match sub.status.as_str() {
                                    "completed" => "completed".into(),
                                    "interrupted" => "stopped".into(),
                                    _ => "error".into(),
                                };
                                if output_preview.as_deref().unwrap_or("").trim().is_empty()
                                    && !sub.latest_text.is_empty()
                                {
                                    *output_preview = Some(sub.latest_text.clone());
                                }
                                async_running_tool_indices.remove(&idx);
                            }
                        }
                    }
                }
            }
            continue;
        }

        let ev_type = ev.event_type.as_str();
        if is_cross_chat_event_type(ev_type) {
            open_assistant_idx = None;
            open_reasoning_idx = None;
            let extra_trimmed = |key: &str| -> Option<String> {
                ev.extra
                    .get(key)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            };
            let extra_text = |key: &str| -> Option<String> {
                ev.extra
                    .get(key)
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(ToString::to_string)
            };
            let inbox_state_rank = |state: &str| -> u8 {
                match state {
                    "unread" => 1,
                    "read" => 2,
                    "cancelled" => 3,
                    "deleted" => 4,
                    _ => 0,
                }
            };
            let incoming = if ev_type == "cross_chat_incoming"
                || ev_type.ends_with("_received")
                || ev_type.ends_with("_incoming")
                || ev.extra.get("direction").and_then(|v| v.as_str()) == Some("incoming")
            {
                true
            } else if ev_type == "cross_chat_outgoing"
                || ev_type.ends_with("_sent")
                || ev_type.ends_with("_outgoing")
                || ev_type == "chat_conversation_message_registered"
                || ev.extra.get("direction").and_then(|v| v.as_str()) == Some("outgoing")
            {
                false
            } else {
                !ev.session_id.is_empty()
                    && ev.target_session_id.as_deref() == Some(ev.session_id.as_str())
                    && ev.source_session_id.as_deref() != Some(ev.session_id.as_str())
            };
            let peer_session_id = if incoming {
                ev.source_session_id
                    .clone()
                    .or_else(|| extra_trimmed("counterpart_session_id"))
                    .unwrap_or_default()
            } else {
                ev.target_session_id
                    .clone()
                    .or_else(|| extra_trimmed("counterpart_session_id"))
                    .unwrap_or_default()
            };
            let peer_title = if incoming {
                ev.source_title
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| extra_trimmed("counterpart_title"))
                    .unwrap_or_else(|| "Peer chat".into())
            } else {
                ev.target_title
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| extra_trimmed("counterpart_title"))
                    .unwrap_or_else(|| "Peer chat".into())
            };
            let delivery_mode = ev
                .delivery_mode
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| extra_trimmed("delivery_mode"));
            let is_mailbox = delivery_mode.as_deref() == Some("mailbox")
                || ev_type.starts_with("chat_conversation_message_");
            let ev_inbox_state = extra_trimmed("inbox_state")
                .filter(|s| inbox_state_rank(s) > 0)
                .or_else(|| {
                    if is_mailbox && ev_type.ends_with("_deleted") {
                        Some("deleted".into())
                    } else if is_mailbox && ev_type.ends_with("_read") {
                        Some("read".into())
                    } else {
                        None
                    }
                });
            let suffix_status = if ev_type.ends_with("_deleted") {
                Some("deleted")
            } else if ev_type.ends_with("_cancelled") || ev_type.ends_with("_canceled") {
                Some("cancelled")
            } else if ev_type.ends_with("_failed") || ev_type.ends_with("_error") {
                Some("failed")
            } else if ev_type.ends_with("_read") {
                Some("read")
            } else if ev_type.ends_with("_delivered") {
                Some("delivered")
            } else if ev_type.ends_with("_started") {
                Some("started")
            } else if ev_type.ends_with("_queued") {
                Some("queued")
            } else {
                None
            };
            let status = ev_inbox_state
                .clone()
                .or_else(|| suffix_status.map(ToString::to_string))
                .or_else(|| ev.handoff_status.clone().filter(|s| !s.is_empty()))
                .or_else(|| extra_trimmed("status"))
                .unwrap_or_else(|| "delivered".into());
            let message_id = extra_trimmed("message_id");
            let handoff_id = extra_trimmed("cross_chat_envelope_id")
                .or_else(|| {
                    ev.handoff_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                })
                .or_else(|| message_id.clone())
                .or_else(|| extra_trimmed("exchange_id"))
                .or_else(|| extra_trimmed("cross_chat_exchange_id"));
            let explicit_preview = extra_text("handoff_preview")
                .or_else(|| extra_text("message_body"))
                .or_else(|| ev.text.clone().filter(|s| !s.trim().is_empty()))
                .or_else(|| extra_text("summary"))
                .or_else(|| extra_text("body"))
                .or_else(|| extra_text("digest"));
            let preview = explicit_preview
                .clone()
                .or_else(|| ev.message.clone().filter(|s| !s.trim().is_empty()))
                .unwrap_or_default();
            let conversation_id = extra_trimmed("conversation_id");
            let conversation_mode = extra_trimmed("conversation_mode");
            let reply_to_message_id = extra_trimmed("reply_to_message_id")
                .or_else(|| extra_trimmed("in_reply_to_message_id"));
            let source_server_identity = extra_trimmed("source_server_identity");
            let source_server_name = extra_trimmed("source_server_name");
            let target_server_identity = extra_trimmed("target_server_identity");
            let target_server_name = extra_trimmed("target_server_name");
            let attachments = ev.extra.get("attachments").and_then(|v| match v {
                serde_json::Value::Null => None,
                serde_json::Value::Array(arr) if arr.is_empty() => None,
                other => Some(other.clone()),
            });
            let is_deleted_event =
                ev_type.ends_with("_deleted") || ev_inbox_state.as_deref() == Some("deleted");

            if let Some(ref key) = handoff_id {
                if let Some(&existing_idx) = cross_chat_rows_by_key.get(key) {
                    if let TimelineRow::CrossChatCard {
                        direction: ex_dir,
                        peer_session_id: ex_peer_sid,
                        peer_title: ex_peer_title,
                        status: ex_status,
                        preview: ex_preview,
                        message_id: ex_msg_id,
                        conversation_id: ex_conv_id,
                        conversation_mode: ex_conv_mode,
                        delivery_mode: ex_delivery_mode,
                        inbox_state: ex_inbox_state,
                        reply_to_message_id: ex_reply_to,
                        source_server_identity: ex_src_srv_id,
                        source_server_name: ex_src_srv_name,
                        target_server_identity: ex_tgt_srv_id,
                        target_server_name: ex_tgt_srv_name,
                        attachments: ex_attachments,
                        ..
                    } = &mut rows[existing_idx]
                    {
                        if !peer_session_id.is_empty() {
                            *ex_peer_sid = peer_session_id;
                        }
                        if !peer_title.is_empty()
                            && (peer_title != "Peer chat" || ex_peer_title == "Peer chat")
                        {
                            *ex_peer_title = peer_title;
                        }
                        if explicit_preview.is_some()
                            || (ex_preview.is_empty() && !preview.is_empty())
                        {
                            *ex_preview = preview;
                        }
                        if let Some(next_is) = ev_inbox_state {
                            let cur_rank = ex_inbox_state
                                .as_deref()
                                .map(inbox_state_rank)
                                .unwrap_or(0);
                            if inbox_state_rank(&next_is) >= cur_rank {
                                *ex_inbox_state = Some(next_is);
                            }
                        }
                        let cur_is_rank = ex_inbox_state
                            .as_deref()
                            .map(inbox_state_rank)
                            .unwrap_or(0);
                        if cur_is_rank > 0 && inbox_state_rank(&status) < cur_is_rank {
                            if let Some(ref pinned) = ex_inbox_state {
                                *ex_status = pinned.clone();
                            }
                        } else {
                            *ex_status = ex_inbox_state.clone().unwrap_or(status);
                        }
                        if message_id.is_some() {
                            *ex_msg_id = message_id;
                        }
                        if conversation_id.is_some() {
                            *ex_conv_id = conversation_id;
                        }
                        if conversation_mode.is_some() {
                            *ex_conv_mode = conversation_mode;
                        }
                        if delivery_mode.is_some() {
                            *ex_delivery_mode = delivery_mode;
                        }
                        if reply_to_message_id.is_some() {
                            *ex_reply_to = reply_to_message_id;
                        }
                        if source_server_identity.is_some() {
                            *ex_src_srv_id = source_server_identity;
                        }
                        if source_server_name.is_some() {
                            *ex_src_srv_name = source_server_name;
                        }
                        if target_server_identity.is_some() {
                            *ex_tgt_srv_id = target_server_identity;
                        }
                        if target_server_name.is_some() {
                            *ex_tgt_srv_name = target_server_name;
                        }
                        if attachments.is_some() {
                            *ex_attachments = attachments;
                        }
                        if ex_dir == "incoming"
                            && (is_mailbox || ex_delivery_mode.as_deref() == Some("mailbox"))
                            && (is_deleted_event || ex_inbox_state.as_deref() == Some("deleted"))
                        {
                            suppressed_row_indices.insert(existing_idx);
                        }
                    }
                    continue;
                }
            }

            if incoming && is_mailbox && is_deleted_event {
                continue;
            }
            let row_idx = rows.len();
            if let Some(ref key) = handoff_id {
                cross_chat_rows_by_key.insert(key.clone(), row_idx);
            }
            rows.push(TimelineRow::CrossChatCard {
                seq: ev.seq,
                ts: ev.ts.clone(),
                direction: if incoming { "incoming" } else { "outgoing" }.into(),
                peer_session_id,
                peer_title,
                status,
                preview,
                handoff_id,
                message_id,
                conversation_id,
                conversation_mode,
                delivery_mode,
                inbox_state: ev_inbox_state,
                reply_to_message_id,
                source_server_identity,
                source_server_name,
                target_server_identity,
                target_server_name,
                attachments,
            });
            continue;
        }

        match ev_type {
            "turn_started" | "user_message" => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                if ev.event_type == "turn_started" {
                    if let Some(ref rid) = ev.run_id {
                        active_run_id = Some(rid.clone());
                    }
                }
                let text = ev
                    .extra
                    .get("display_prompt")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .or(ev.prompt.as_deref());
                if let Some(prompt) = text {
                    if !prompt.is_empty() {
                        rows.push(TimelineRow::UserMessage {
                            seq: ev.seq,
                            ts: ev.ts.clone(),
                            text: prompt.to_string(),
                            file_ids: ev.file_ids.clone(),
                            chat_refs: ev
                                .chat_references
                                .iter()
                                .map(|c| {
                                    c.display_title_snapshot
                                        .clone()
                                        .unwrap_or_else(|| c.session_id.clone())
                                })
                                .collect(),
                            team_refs: ev
                                .team_references
                                .iter()
                                .map(|t| {
                                    t.display_name_snapshot
                                        .clone()
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or_else(|| t.target_id.clone())
                                })
                                .collect(),
                            editable: true,
                        });
                    }
                }
            }

            "turn_steered" => {
                let is_native_user_steer = ev
                    .extra
                    .get("native_steer")
                    .and_then(|v| v.as_bool())
                    == Some(true)
                    && ev
                        .extra
                        .get("provider_user_authored")
                        .and_then(|v| v.as_bool())
                        == Some(true)
                    && ev
                        .run_id
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|s| !s.is_empty());
                if is_native_user_steer {
                    open_assistant_idx = None;
                    open_reasoning_idx = None;
                    let text = ev
                        .extra
                        .get("display_prompt")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .or(ev.prompt.as_deref());
                    if let Some(prompt) = text {
                        if !prompt.is_empty() || !ev.file_ids.is_empty() {
                            rows.push(TimelineRow::UserMessage {
                                seq: ev.seq,
                                ts: ev.ts.clone(),
                                text: prompt.to_string(),
                                file_ids: ev.file_ids.clone(),
                                chat_refs: ev
                                    .chat_references
                                    .iter()
                                    .map(|c| {
                                        c.display_title_snapshot
                                            .clone()
                                            .unwrap_or_else(|| c.session_id.clone())
                                    })
                                    .collect(),
                                team_refs: ev
                                    .team_references
                                    .iter()
                                    .map(|t| {
                                        t.display_name_snapshot
                                            .clone()
                                            .filter(|s| !s.is_empty())
                                            .unwrap_or_else(|| t.target_id.clone())
                                    })
                                    .collect(),
                                editable: false,
                            });
                        }
                    }
                }
            }

            "assistant_delta" => {
                open_reasoning_idx = None;
                let delta = ev.text.as_deref().unwrap_or("");
                if delta.is_empty() {
                    continue;
                }
                let item_id = event_item_id(ev);
                let existing_idx = open_assistant_idx
                    .as_ref()
                    .and_then(|(cur_run, cur_item, idx)| {
                        (*cur_run == ev.run_id && cur_item.as_deref() == item_id).then_some(*idx)
                    })
                    .or_else(|| {
                        item_id.and_then(|iid| {
                            assistant_rows_by_key
                                .get(&(ev.run_id.clone(), iid.to_string()))
                                .copied()
                        })
                    });
                if let Some(idx) = existing_idx {
                    if let Some(TimelineRow::AssistantMessage { text, .. }) = rows.get_mut(idx) {
                        text.push_str(delta);
                        // load-bearing: keep seq anchored to first chunk so Markdown cache and UI row IDs stay stable.
                        open_assistant_idx =
                            Some((ev.run_id.clone(), item_id.map(str::to_string), idx));
                        continue;
                    }
                }
                let idx = rows.len();
                rows.push(TimelineRow::AssistantMessage {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    run_id: ev.run_id.clone(),
                    text: delta.to_string(),
                    partial: true,
                    backend: Some(effective_backend),
                });
                if let Some(iid) = item_id {
                    assistant_rows_by_key.insert((ev.run_id.clone(), iid.to_string()), idx);
                }
                open_assistant_idx = Some((ev.run_id.clone(), item_id.map(str::to_string), idx));
            }

            "assistant_text" | "assistant_message" | "result" => {
                open_reasoning_idx = None;
                let item_id = event_item_id(ev);
                if ev_type == "assistant_text" && event_is_delta(ev) {
                    let chunk = ev.text.as_deref().unwrap_or("");
                    if chunk.is_empty() {
                        continue;
                    }
                    let existing_idx = open_assistant_idx
                        .as_ref()
                        .and_then(|(cur_run, cur_item, idx)| {
                            (*cur_run == ev.run_id && cur_item.as_deref() == item_id)
                                .then_some(*idx)
                        })
                        .or_else(|| {
                            item_id.and_then(|iid| {
                                assistant_rows_by_key
                                    .get(&(ev.run_id.clone(), iid.to_string()))
                                    .copied()
                            })
                        });
                    if let Some(idx) = existing_idx {
                        if let Some(TimelineRow::AssistantMessage { text, partial, .. }) =
                            rows.get_mut(idx)
                        {
                            let bounds = assistant_seq_bounds
                                .entry(idx)
                                .or_insert((ev.seq, None));
                            merge_delta_text(
                                text,
                                bounds.0,
                                &mut bounds.1,
                                ev.seq,
                                event_merged_through_seq(ev),
                                chunk,
                            );
                            *partial = ev.partial;
                            open_assistant_idx =
                                Some((ev.run_id.clone(), item_id.map(str::to_string), idx));
                            continue;
                        }
                    }
                    let idx = rows.len();
                    rows.push(TimelineRow::AssistantMessage {
                        seq: ev.seq,
                        ts: ev.ts.clone(),
                        run_id: ev.run_id.clone(),
                        text: chunk.to_string(),
                        partial: ev.partial,
                        backend: Some(effective_backend),
                    });
                    assistant_seq_bounds.insert(idx, (ev.seq, event_merged_through_seq(ev)));
                    if let Some(iid) = item_id {
                        assistant_rows_by_key.insert((ev.run_id.clone(), iid.to_string()), idx);
                    }
                    open_assistant_idx =
                        Some((ev.run_id.clone(), item_id.map(str::to_string), idx));
                    continue;
                }

                let final_text = ev
                    .text
                    .as_deref()
                    .or(ev.result_text.as_deref())
                    .unwrap_or("");
                if final_text.is_empty() {
                    continue;
                }
                let existing_idx = open_assistant_idx
                    .as_ref()
                    .and_then(|(cur_run, cur_item, idx)| {
                        (*cur_run == ev.run_id
                            && (cur_item.is_none()
                                || item_id.is_none()
                                || cur_item.as_deref() == item_id))
                            .then_some((*idx, cur_item.clone()))
                    })
                    .or_else(|| {
                        item_id.and_then(|iid| {
                            assistant_rows_by_key
                                .get(&(ev.run_id.clone(), iid.to_string()))
                                .copied()
                                .map(|idx| (idx, Some(iid.to_string())))
                        })
                    });
                if let Some((idx, matched_item)) = existing_idx {
                    if let Some(TimelineRow::AssistantMessage { text, partial, .. }) =
                        rows.get_mut(idx)
                    {
                        *text = final_text.to_string();
                        *partial = ev.partial;
                        // load-bearing: preserve first-chunk seq anchor on finalization.
                        if let Some(iid) = item_id.or(matched_item.as_deref()) {
                            assistant_rows_by_key.remove(&(ev.run_id.clone(), iid.to_string()));
                        }
                        open_assistant_idx = None;
                        continue;
                    }
                }
                rows.push(TimelineRow::AssistantMessage {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    run_id: ev.run_id.clone(),
                    text: final_text.to_string(),
                    partial: ev.partial,
                    backend: Some(effective_backend),
                });
                open_assistant_idx = None;
            }

            // Provider-faithful thinking/reasoning placement:
            // - Codex and Gemini use `reasoning_after_seq` to anchor commentary/summary at first streamed section.
            // - Claude/Cursor preserve chronological thinking trace & retain partial traces on interrupt.
            "reasoning_delta" => {
                open_assistant_idx = None;
                let delta = ev.text.as_deref().or(ev.message.as_deref()).unwrap_or("");
                if delta.is_empty() {
                    continue;
                }
                let item_id = event_item_id(ev);
                let after_seq = ev.reasoning_after_seq.or_else(|| {
                    ev.extra
                        .get("reasoning_after_seq")
                        .and_then(|v| v.as_i64())
                });
                let existing_idx = open_reasoning_idx
                    .as_ref()
                    .and_then(|(cur_run, cur_item, idx)| {
                        (*cur_run == ev.run_id && cur_item.as_deref() == item_id).then_some(*idx)
                    })
                    .or_else(|| {
                        item_id.and_then(|iid| {
                            reasoning_rows_by_key
                                .get(&(ev.run_id.clone(), iid.to_string()))
                                .copied()
                        })
                    });
                if let Some(idx) = existing_idx {
                    if let Some(TimelineRow::ReasoningTrace {
                        body,
                        summary,
                        placement_seq,
                        partial,
                        ..
                    }) = rows.get_mut(idx)
                    {
                        body.push_str(delta);
                        *summary = reasoning_summary_line(body);
                        if matches!(effective_backend, Backend::Codex | Backend::Gemini) {
                            if let Some(after) = after_seq {
                                *placement_seq = after;
                            }
                        }
                        *partial = true;
                        open_reasoning_idx =
                            Some((ev.run_id.clone(), item_id.map(str::to_string), idx));
                        continue;
                    }
                }
                if let Some(ref rid) = ev.run_id {
                    if let Some(run) = runs_map.get_mut(rid) {
                        run.reasoning_count += 1;
                    }
                }
                let placement_seq = if matches!(effective_backend, Backend::Codex | Backend::Gemini)
                {
                    after_seq.unwrap_or(ev.seq)
                } else {
                    ev.seq
                };
                let body = delta.to_string();
                let summary = reasoning_summary_line(&body);
                let idx = rows.len();
                rows.push(TimelineRow::ReasoningTrace {
                    seq: ev.seq,
                    placement_seq,
                    ts: ev.ts.clone(),
                    run_id: ev.run_id.clone(),
                    backend: Some(effective_backend),
                    summary,
                    body,
                    partial: true,
                    collapsed_by_default: true,
                });
                if let Some(iid) = item_id {
                    reasoning_rows_by_key.insert((ev.run_id.clone(), iid.to_string()), idx);
                }
                open_reasoning_idx = Some((ev.run_id.clone(), item_id.map(str::to_string), idx));
            }

            "reasoning_done" => {
                open_assistant_idx = None;
                let item_id = event_item_id(ev);
                let after_seq = ev.reasoning_after_seq.or_else(|| {
                    ev.extra
                        .get("reasoning_after_seq")
                        .and_then(|v| v.as_i64())
                });
                let final_body = ev
                    .text
                    .as_deref()
                    .or(ev.message.as_deref())
                    .unwrap_or("");
                let existing_idx = open_reasoning_idx
                    .as_ref()
                    .and_then(|(cur_run, cur_item, idx)| {
                        (*cur_run == ev.run_id
                            && (cur_item.is_none()
                                || item_id.is_none()
                                || cur_item.as_deref() == item_id))
                            .then_some(*idx)
                    })
                    .or_else(|| {
                        item_id.and_then(|iid| {
                            reasoning_rows_by_key
                                .get(&(ev.run_id.clone(), iid.to_string()))
                                .copied()
                        })
                    });
                if let Some(idx) = existing_idx {
                    if let Some(TimelineRow::ReasoningTrace {
                        body,
                        summary,
                        placement_seq,
                        partial,
                        ..
                    }) = rows.get_mut(idx)
                    {
                        if !final_body.trim().is_empty() {
                            *body = final_body.to_string();
                            *summary = reasoning_summary_line(body);
                        }
                        if matches!(effective_backend, Backend::Codex | Backend::Gemini) {
                            if let Some(after) = after_seq {
                                *placement_seq = after;
                            }
                        }
                        *partial = ev.partial;
                        open_reasoning_idx = None;
                        continue;
                    }
                }
                open_reasoning_idx = None;
                if final_body.trim().is_empty() {
                    continue;
                }
                if let Some(ref rid) = ev.run_id {
                    if let Some(run) = runs_map.get_mut(rid) {
                        run.reasoning_count += 1;
                    }
                }
                let placement_seq = if matches!(effective_backend, Backend::Codex | Backend::Gemini)
                {
                    after_seq.unwrap_or(ev.seq)
                } else {
                    ev.seq
                };
                let body = final_body.to_string();
                let summary = reasoning_summary_line(&body);
                let idx = rows.len();
                rows.push(TimelineRow::ReasoningTrace {
                    seq: ev.seq,
                    placement_seq,
                    ts: ev.ts.clone(),
                    run_id: ev.run_id.clone(),
                    backend: Some(effective_backend),
                    summary,
                    body,
                    partial: ev.partial,
                    collapsed_by_default: true,
                });
                if let Some(iid) = item_id {
                    reasoning_rows_by_key.insert((ev.run_id.clone(), iid.to_string()), idx);
                }
            }

            "reasoning_summary_stream" if ev.extra.get("items").and_then(|v| v.as_array()).is_some() => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                let items = ev.extra.get("items").and_then(|v| v.as_array()).unwrap();
                let mut synth_seq = latest_seq;
                for item in items {
                    let text = item.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    if text.trim().is_empty() {
                        continue;
                    }
                    let rid = item
                        .get("run_id")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    // Durable terminal or durable reasoning_summary always wins over a stale live snapshot.
                    if let Some(ref r) = rid {
                        if runs_map.get(r).is_some_and(|run| !run.active) {
                            continue;
                        }
                    }
                    let iid = item
                        .get("item_id")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    if let Some(ref key_iid) = iid {
                        if reasoning_rows_by_key.contains_key(&(rid.clone(), key_iid.clone())) {
                            continue;
                        }
                    }
                    let item_backend = item
                        .get("backend")
                        .and_then(|v| v.as_str())
                        .and_then(|b| serde_json::from_value::<Backend>(serde_json::Value::String(b.to_string())).ok())
                        .unwrap_or(effective_backend);
                    let after_seq = item
                        .get("after_seq")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(latest_seq)
                        .max(0);
                    let ts = item
                        .get("ts")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&ev.ts)
                        .to_string();
                    synth_seq += 1;
                    let body = text.to_string();
                    let summary_line = reasoning_summary_line(&body);
                    if let Some(ref r) = rid {
                        if let Some(run) = runs_map.get_mut(r) {
                            run.reasoning_count += 1;
                        }
                    }
                    let placement_seq = if matches!(item_backend, Backend::Codex | Backend::Gemini) {
                        after_seq
                    } else {
                        synth_seq
                    };
                    let idx = rows.len();
                    rows.push(TimelineRow::ReasoningTrace {
                        seq: synth_seq,
                        placement_seq,
                        ts,
                        run_id: rid.clone(),
                        backend: Some(item_backend),
                        summary: summary_line,
                        body,
                        partial: true,
                        collapsed_by_default: true,
                    });
                    if let Some(key_iid) = iid {
                        reasoning_rows_by_key.insert((rid, key_iid), idx);
                    }
                }
            }

            "reasoning" | "thinking" | "reasoning_summary" | "reasoning_summary_stream" => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                let item_id = event_item_id(ev);
                let body = ev
                    .text
                    .as_deref()
                    .or(ev.message.as_deref())
                    .unwrap_or("")
                    .to_string();
                if body.trim().is_empty() {
                    continue;
                }
                let after_seq = ev.reasoning_after_seq.or_else(|| {
                    ev.extra
                        .get("reasoning_after_seq")
                        .and_then(|v| v.as_i64())
                });
                let summary_line = reasoning_summary_line(&body);
                if let Some(iid) = item_id {
                    if let Some(&existing_idx) =
                        reasoning_rows_by_key.get(&(ev.run_id.clone(), iid.to_string()))
                    {
                        if let Some(TimelineRow::ReasoningTrace {
                            body: existing_body,
                            summary: existing_summary,
                            placement_seq: existing_placement_seq,
                            partial: existing_partial,
                            ..
                        }) = rows.get_mut(existing_idx)
                        {
                            *existing_body = body;
                            *existing_summary = summary_line;
                            if matches!(effective_backend, Backend::Codex | Backend::Gemini) {
                                if let Some(after) = after_seq {
                                    *existing_placement_seq = after;
                                }
                            }
                            *existing_partial = ev.partial;
                            continue;
                        }
                    }
                }
                if let Some(ref rid) = ev.run_id {
                    if let Some(run) = runs_map.get_mut(rid) {
                        run.reasoning_count += 1;
                    }
                }
                let placement_seq = if matches!(effective_backend, Backend::Codex | Backend::Gemini)
                {
                    after_seq.unwrap_or(ev.seq)
                } else {
                    ev.seq
                };
                let idx = rows.len();
                rows.push(TimelineRow::ReasoningTrace {
                    seq: ev.seq,
                    placement_seq,
                    ts: ev.ts.clone(),
                    run_id: ev.run_id.clone(),
                    backend: Some(effective_backend),
                    summary: summary_line,
                    body,
                    partial: ev.partial,
                    // Native parity: reasoning starts collapsed into disclosure rail
                    collapsed_by_default: true,
                });
                if let Some(iid) = item_id {
                    reasoning_rows_by_key.insert((ev.run_id.clone(), iid.to_string()), idx);
                }
            }

            "tool_started" | "tool_use" | "tool_call" => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                if let Some(ref rid) = ev.run_id {
                    if let Some(run) = runs_map.get_mut(rid) {
                        run.tool_count += 1;
                    }
                }
                let tool_name = event_tool_name(ev);
                let input_preview = format_tool_input_preview(&tool_name, event_tool_input(ev));
                let idx = rows.len();
                rows.push(TimelineRow::ToolActivity {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    run_id: ev.run_id.clone(),
                    tool_name,
                    input_preview,
                    output_preview: None,
                    output_blob: ev.output_blob.clone(),
                    status: "running".into(),
                });
                if let Some(tid) = event_tool_id(ev) {
                    open_tools_by_id.insert(tid.to_string(), idx);
                }
            }

            "tool_finished" | "tool_result" | "tool_failed" | "tool_rejected" => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                let exit_code = ev.exit_code.or_else(|| {
                    ev.extra
                        .get("exit_code")
                        .and_then(|v| v.as_i64())
                        .map(|n| n as i32)
                });
                let is_err = matches!(ev_type, "tool_failed" | "tool_rejected")
                    || ev.is_error == Some(true)
                    || exit_code.unwrap_or(0) != 0
                    || ev
                        .extra
                        .get("is_error")
                        .and_then(|v| v.as_bool())
                        == Some(true);
                let final_status = if is_err { "error" } else { "completed" };
                let preview = ev
                    .output
                    .clone()
                    .or_else(|| {
                        ev.output_blob.as_ref().map(|b| {
                            format!(
                                "{}\n... [{} bytes, click to expand] ...\n{}",
                                b.head_preview, b.byte_size, b.tail_preview
                            )
                        })
                    })
                    .or_else(|| {
                        if is_err {
                            ev.message.clone().or_else(|| ev.text.clone())
                        } else {
                            None
                        }
                    });
                let mut attached = false;
                if let Some(tid) = event_tool_id(ev) {
                    if let Some(&idx) = open_tools_by_id.get(tid) {
                        if let Some(TimelineRow::ToolActivity {
                            tool_name,
                            status,
                            output_preview,
                            output_blob,
                            ..
                        }) = rows.get_mut(idx)
                        {
                            let keep_running = is_gemini_invoke_subagent_async_launch(
                                effective_backend,
                                tool_name,
                                is_err,
                                ev,
                            );
                            if keep_running {
                                *status = "running".into();
                                async_running_tool_indices.insert(idx);
                            } else {
                                *status = final_status.into();
                                open_tools_by_id.remove(tid);
                                async_running_tool_indices.remove(&idx);
                            }
                            *output_preview = preview.clone();
                            *output_blob = ev.output_blob.clone();
                            attached = true;
                        }
                    }
                } else {
                    for (idx, row) in rows.iter_mut().enumerate().rev() {
                        if let TimelineRow::ToolActivity {
                            tool_name,
                            status,
                            output_preview,
                            output_blob,
                            ..
                        } = row
                        {
                            if status == "running" && !async_running_tool_indices.contains(&idx) {
                                let keep_running = is_gemini_invoke_subagent_async_launch(
                                    effective_backend,
                                    tool_name,
                                    is_err,
                                    ev,
                                );
                                if keep_running {
                                    *status = "running".into();
                                    async_running_tool_indices.insert(idx);
                                } else {
                                    *status = final_status.into();
                                    open_tools_by_id.retain(|_, v| *v != idx);
                                }
                                *output_preview = preview.clone();
                                *output_blob = ev.output_blob.clone();
                                attached = true;
                                break;
                            }
                        }
                    }
                }
                if !attached {
                    let tool_name = event_tool_name(ev);
                    let input_preview =
                        format_tool_input_preview(&tool_name, event_tool_input(ev));
                    let row_status = if is_gemini_invoke_subagent_async_launch(
                        effective_backend,
                        &tool_name,
                        is_err,
                        ev,
                    ) {
                        "running"
                    } else {
                        final_status
                    };
                    let idx = rows.len();
                    rows.push(TimelineRow::ToolActivity {
                        seq: ev.seq,
                        ts: ev.ts.clone(),
                        run_id: ev.run_id.clone(),
                        tool_name,
                        input_preview,
                        output_preview: preview,
                        output_blob: ev.output_blob.clone(),
                        status: row_status.into(),
                    });
                    if row_status == "running" {
                        async_running_tool_indices.insert(idx);
                        if let Some(tid) = event_tool_id(ev) {
                            open_tools_by_id.insert(tid.to_string(), idx);
                        }
                    }
                }
            }

            "turn_finished" | "turn_stopped" | "turn_interrupted" => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                let stopped = ev.event_type != "turn_finished"
                    || ev
                        .extra
                        .get("stopped")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                if let Some(ref rid) = ev.run_id {
                    if let Some(run) = runs_map.get_mut(rid) {
                        run.active = false;
                        run.interrupted = stopped;
                    }
                    if active_run_id.as_deref() == Some(rid.as_str()) {
                        active_run_id = None;
                    }
                } else {
                    active_run_id = None;
                }
                let terminal_tool_status = if stopped { "stopped" } else { "completed" };
                let mut closed_async_indices = Vec::new();
                for &idx in &async_running_tool_indices {
                    if let Some(TimelineRow::ToolActivity {
                        run_id: tool_run_id,
                        status,
                        ..
                    }) = rows.get_mut(idx)
                    {
                        let same_run = match (&ev.run_id, tool_run_id.as_ref()) {
                            (Some(ev_rid), Some(t_rid)) => ev_rid == t_rid,
                            (None, _) => true,
                            _ => false,
                        };
                        if same_run && status == "running" {
                            *status = terminal_tool_status.into();
                            closed_async_indices.push(idx);
                        }
                    }
                }
                for idx in closed_async_indices {
                    async_running_tool_indices.remove(&idx);
                    open_tools_by_id.retain(|_, v| *v != idx);
                }
                let native_steer_transition = ev
                    .extra
                    .get("native_steer")
                    .and_then(|v| v.as_bool())
                    == Some(true);
                if stopped && !native_steer_transition {
                    rows.push(TimelineRow::SystemNotice {
                        seq: ev.seq,
                        ts: ev.ts.clone(),
                        level: "warning".into(),
                        message: ev
                            .message
                            .clone()
                            .unwrap_or_else(|| "Turn interrupted".into()),
                    });
                }
            }

            "emergency_alert_raised" | "emergency_alert" => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                let msg = ev
                    .message
                    .clone()
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        ev.extra
                            .get("emergency_alert")
                            .and_then(|a| a.get("message"))
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                    })
                    .unwrap_or_else(|| "Emergency alert raised".into());
                rows.push(TimelineRow::SystemNotice {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    level: "emergency".into(),
                    message: msg,
                });
            }

            "emergency_alert_acknowledged" => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                rows.push(TimelineRow::SystemNotice {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    level: "info".into(),
                    message: ev
                        .message
                        .clone()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "Emergency alert acknowledged".into()),
                });
            }

            t if t.ends_with("_interaction_requested") => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                let default_msg = if t.starts_with("codex_") {
                    "Codex interaction requested"
                } else if t.starts_with("claude_") {
                    "Claude interaction requested"
                } else if t.starts_with("gemini_") {
                    "Antigravity interaction requested"
                } else if t.starts_with("cursor_") {
                    "Cursor interaction requested"
                } else {
                    "Provider interaction requested"
                };
                let msg = ev
                    .message
                    .clone()
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        ev.extra
                            .get("interaction")
                            .and_then(|i| {
                                i.get("message")
                                    .or_else(|| i.get("title"))
                                    .or_else(|| i.get("method"))
                            })
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                    })
                    .unwrap_or_else(|| default_msg.into());
                rows.push(TimelineRow::SystemNotice {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    level: "warning".into(),
                    message: msg,
                });
            }

            t if t.ends_with("_interaction_resolved") => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                let default_msg = if t.starts_with("codex_") {
                    "Codex interaction resolved"
                } else if t.starts_with("claude_") {
                    "Claude interaction resolved"
                } else if t.starts_with("gemini_") {
                    "Antigravity interaction resolved"
                } else if t.starts_with("cursor_") {
                    "Cursor interaction resolved"
                } else {
                    "Provider interaction resolved"
                };
                rows.push(TimelineRow::SystemNotice {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    level: "info".into(),
                    message: ev
                        .message
                        .clone()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| default_msg.into()),
                });
            }

            "artifact_created" | "file_uploaded" => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                let fallback = if ev_type == "artifact_created" {
                    "Artifact created"
                } else {
                    "File uploaded"
                };
                let msg = ev
                    .message
                    .clone()
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        let rec = ev
                            .extra
                            .get("artifact")
                            .or_else(|| ev.extra.get("file"));
                        rec.and_then(|r| {
                            r.get("title")
                                .or_else(|| r.get("filename"))
                                .or_else(|| r.get("name"))
                        })
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(|name| format!("{}: {}", fallback, name))
                    })
                    .unwrap_or_else(|| fallback.into());
                rows.push(TimelineRow::SystemNotice {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    level: "info".into(),
                    message: msg,
                });
            }

            "job_started" | "job_ran" | "job_finished" | "job_deferred" | "job_created" => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                let fallback = match ev_type {
                    "job_started" => "Scheduled job started",
                    "job_finished" => "Scheduled job finished",
                    "job_deferred" => "Scheduled job deferred",
                    "job_created" => "Scheduled job created",
                    _ => "Scheduled job ran",
                };
                let level = if ev_type == "job_finished"
                    && (ev.is_error == Some(true)
                        || ev.extra.get("status").and_then(|v| v.as_str()) == Some("failed"))
                {
                    "error"
                } else {
                    "info"
                };
                let msg = ev
                    .result_text
                    .clone()
                    .filter(|s| ev_type == "job_finished" && !s.trim().is_empty())
                    .or_else(|| ev.message.clone().filter(|s| !s.is_empty()))
                    .or_else(|| {
                        ev.extra
                            .get("job_title")
                            .and_then(|v| v.as_str())
                            .or_else(|| {
                                ev.extra
                                    .get("job")
                                    .and_then(|j| j.get("title"))
                                    .and_then(|v| v.as_str())
                            })
                            .filter(|s| !s.is_empty())
                            .map(|title| format!("{}: {}", fallback, title))
                    })
                    .unwrap_or_else(|| fallback.into());
                rows.push(TimelineRow::SystemNotice {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    level: level.into(),
                    message: msg,
                });
            }

            "job_error" => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                rows.push(TimelineRow::SystemNotice {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    level: "error".into(),
                    message: ev
                        .message
                        .clone()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "Scheduled job error".into()),
                });
            }

            "history_rewound" => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                rows.push(TimelineRow::SystemNotice {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    level: "rewind".into(),
                    message: ev
                        .message
                        .clone()
                        .unwrap_or_else(|| "Conversation rewound".into()),
                });
            }

            "agent_handoff_route_created"
            | "agent_handoff_route_updated"
            | "agent_handoff_route_deleted" => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                let target = ev
                    .target_title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        ev.extra
                            .get("alias")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    });
                let fallback = match (ev_type, target) {
                    ("agent_handoff_route_created", Some(t)) => {
                        format!("Cross-chat route created for {t}")
                    }
                    ("agent_handoff_route_updated", Some(t)) => {
                        format!("Cross-chat route updated for {t}")
                    }
                    ("agent_handoff_route_deleted", Some(t)) => {
                        format!("Cross-chat route removed for {t}")
                    }
                    ("agent_handoff_route_created", None) => "Cross-chat route created".into(),
                    ("agent_handoff_route_updated", None) => "Cross-chat route updated".into(),
                    _ => "Cross-chat route removed".into(),
                };
                let message = ev
                    .message
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(fallback);
                rows.push(TimelineRow::SystemNotice {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    level: "info".into(),
                    message,
                });
            }

            "agent_handoff_chat_archived" => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                let target = ev
                    .target_title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let handover = ev
                    .extra
                    .get("handover_and_archive")
                    .and_then(|v| v.as_bool())
                    == Some(true);
                let fallback = match (handover, target) {
                    (true, Some(t)) => format!("Handed over and archived {t}"),
                    (true, None) => "Handed over and archived peer chat".into(),
                    (false, Some(t)) => format!("Linked chat archived: {t}"),
                    (false, None) => "Linked chat archived".into(),
                };
                let message = ev
                    .message
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(fallback);
                rows.push(TimelineRow::SystemNotice {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    level: "info".into(),
                    message,
                });
            }

            "error" => {
                open_assistant_idx = None;
                open_reasoning_idx = None;
                rows.push(TimelineRow::SystemNotice {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    level: "error".into(),
                    message: ev
                        .message
                        .clone()
                        .unwrap_or_else(|| "Agent error".into()),
                });
            }

            _ => {}
        }
    }

    if !suppressed_row_indices.is_empty() {
        let mut idx = 0usize;
        rows.retain(|_| {
            let keep = !suppressed_row_indices.contains(&idx);
            idx += 1;
            keep
        });
    }

    let subagents: Vec<SubagentProjection> = subagent_map.into_values().collect();
    for sub in &subagents {
        rows.push(TimelineRow::SubagentSummaryRow {
            subagent_id: sub.subagent_id.clone(),
            first_seq: sub.first_seq,
            last_seq: sub.last_seq,
            status: sub.status.clone(),
            step_count: sub.step_count,
            latest_text: sub.latest_text.clone(),
        });
    }

    // Reorder Codex & Gemini reasoning traces to their authoritative `placement_seq` if specified,
    // and place subagent summary rows chronologically while keeping relative ledger stability.
    rows.sort_by_key(|r| match r {
        TimelineRow::ReasoningTrace { placement_seq, seq, .. } => (*placement_seq, *seq),
        TimelineRow::UserMessage { seq, .. }
        | TimelineRow::AssistantMessage { seq, .. }
        | TimelineRow::ToolActivity { seq, .. }
        | TimelineRow::CrossChatCard { seq, .. }
        | TimelineRow::SystemNotice { seq, .. } => (*seq, *seq),
        TimelineRow::SubagentSummaryRow { first_seq, last_seq, .. } => (*first_seq, *last_seq),
    });

    SemanticTimeline {
        rows,
        runs: runs_map.into_values().collect(),
        subagents,
        latest_seq,
        active_run_id,
    }
}

/// Ensures reconnect replays and background polls never emit duplicate turn-end notifications
/// for the same `(profile_id, session_id, seq)`.
#[derive(Debug, Default)]
pub struct NotificationDedupLedger {
    decided: HashSet<(String, String, i64)>,
}

impl NotificationDedupLedger {
    pub fn should_notify(&mut self, profile_id: &str, session_id: &str, seq: i64) -> bool {
        if seq <= 0 {
            return false;
        }
        self.decided
            .insert((profile_id.to_string(), session_id.to_string(), seq))
    }
}

/// Reading a chat updates `last_read_agent_event_seq` and clears `manual_unread`,
/// while strictly preserving any active `emergency_alert` (must be explicitly acknowledged).
pub fn mark_session_read(sess: &mut Session) {
    sess.last_read_agent_event_seq = sess.last_read_agent_event_seq.max(sess.latest_agent_event_seq);
    sess.manual_unread = false;
    // Intentionally never modifies `sess.emergency_alert`.
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentsdock_proto::EmergencyAlert;

    #[test]
    fn filters_internal_wakes_preserves_codex_reasoning_order_and_compacts_large_outputs() {
        let mut big_tool = Event {
            seq: 4,
            id: "e4".into(),
            session_id: "s1".into(),
            event_type: "tool_result".into(),
            ts: "2026-12-04T00:00:04Z".into(),
            run_id: Some("r1".into()),
            tool_name: Some("Bash".into()),
            output: Some("LOG LINE\n".repeat(4000)),
            ..Default::default()
        };
        let blob = compact_event_for_bandwidth(&mut big_tool, 4096);
        assert!(blob.is_some());
        assert!(big_tool.output.is_none());
        assert!(big_tool.output_blob.as_ref().unwrap().byte_size > 30_000);

        let events = vec![
            Event {
                seq: 1,
                id: "e1".into(),
                session_id: "s1".into(),
                event_type: "user_message".into(),
                ts: "t1".into(),
                prompt: Some("Internal quiet mailbox wake".into()),
                mailbox_wake_id: Some("wake_1".into()),
                ..Default::default()
            },
            Event {
                seq: 2,
                id: "e2".into(),
                session_id: "s1".into(),
                event_type: "turn_started".into(),
                ts: "t2".into(),
                run_id: Some("r1".into()),
                prompt: Some("Explain QUIC".into()),
                ..Default::default()
            },
            Event {
                seq: 3,
                id: "e3".into(),
                session_id: "s1".into(),
                event_type: "tool_use".into(),
                ts: "t3".into(),
                run_id: Some("r1".into()),
                tool_name: Some("Bash".into()),
                ..Default::default()
            },
            big_tool,
            Event {
                seq: 5,
                id: "e5".into(),
                session_id: "s1".into(),
                event_type: "reasoning_summary".into(),
                ts: "t5".into(),
                run_id: Some("r1".into()),
                reasoning_after_seq: Some(2),
                text: Some("Checked stream priority".into()),
                ..Default::default()
            },
            Event {
                seq: 6,
                id: "e6".into(),
                session_id: "s1".into(),
                event_type: "assistant_delta".into(),
                ts: "t6".into(),
                run_id: Some("r1".into()),
                text: Some("QUIC eliminates ".into()),
                ..Default::default()
            },
            Event {
                seq: 7,
                id: "e7".into(),
                session_id: "s1".into(),
                event_type: "assistant_delta".into(),
                ts: "t7".into(),
                run_id: Some("r1".into()),
                text: Some("HoL blocking.".into()),
                ..Default::default()
            },
        ];

        let tl = project_semantic_timeline(&events, Backend::Codex);
        // Mailbox wake was filtered out; user message is seq 2; Codex reasoning anchored at placement_seq=2 right after user!
        assert!(matches!(tl.rows[0], TimelineRow::UserMessage { seq: 2, .. }));
        assert!(matches!(tl.rows[1], TimelineRow::ReasoningTrace { placement_seq: 2, .. }));
        assert!(matches!(
            tl.rows[2],
            TimelineRow::ToolActivity { ref output_blob, .. } if output_blob.is_some()
        ));
        assert!(matches!(
            tl.rows[3],
            TimelineRow::AssistantMessage { ref text, .. } if text == "QUIC eliminates HoL blocking."
        ));

        // Reading never clears active emergency alert
        let mut sess = Session {
            id: "s1".into(),
            latest_agent_event_seq: 7,
            last_read_agent_event_seq: 1,
            manual_unread: true,
            emergency_alert: Some(EmergencyAlert {
                id: "em1".into(),
                status: "active".into(),
                severity: "critical".into(),
                message: "GPU thermal limit".into(),
                raised_at: "t7".into(),
                source_run_id: None,
                acknowledged_at: None,
            }),
            ..Default::default()
        };
        mark_session_read(&mut sess);
        assert_eq!(sess.last_read_agent_event_seq, 7);
        assert!(!sess.manual_unread);
        assert_eq!(sess.emergency_alert.as_ref().unwrap().status, "active");

        // Notification dedup
        let mut dedup = NotificationDedupLedger::default();
        assert!(dedup.should_notify("p1", "s1", 7));
        assert!(!dedup.should_notify("p1", "s1", 7));
    }

    #[test]
    fn cursor_transport_markers_advance_the_cursor_without_creating_a_run() {
        let markers = [(17, "connection"), (18, "retry")].map(|(seq, kind)| Event {
            seq,
            event_type: kind.into(),
            backend: Some(Backend::Cursor),
            run_id: Some("clipped".into()),
            ..Default::default()
        });
        let timeline = project_semantic_timeline(&markers, Backend::Cursor);
        assert_eq!(timeline.latest_seq, 18);
        assert!(timeline.runs.is_empty());
        assert!(timeline.rows.is_empty());
        let diagnostic = Event { message: Some("Connection failed".into()), ..markers[0].clone() };
        assert!(!is_internal_hidden_event(&diagnostic));
    }

    #[test]
    fn hides_all_internal_events() {
        let cases = vec![
            Event {
                event_type: "interaction_query".into(),
                ..Default::default()
            },
            Event {
                event_type: "task_notification".into(),
                backend: Some(Backend::Cursor),
                ..Default::default()
            },
            Event {
                event_type: "user_message".into(),
                metadata_only: true,
                ..Default::default()
            },
            Event {
                event_type: "user_message".into(),
                mailbox_wake_id: Some("wake_9".into()),
                ..Default::default()
            },
            Event {
                event_type: "turn_started".into(),
                server_internal: true,
                ..Default::default()
            },
            Event {
                event_type: "_event_sequence_checkpoint".into(),
                ..Default::default()
            },
            Event {
                event_type: "turn_started".into(),
                purpose: Some("cross_chat_handoff_delivery".into()),
                ..Default::default()
            },
            Event {
                event_type: "user_message".into(),
                provider_generated: true,
                ..Default::default()
            },
            Event {
                event_type: "turn_started".into(),
                provider_generated: true,
                ..Default::default()
            },
            Event {
                event_type: "user_message".into(),
                provider_runtime_context: Some("subagent_notification".into()),
                ..Default::default()
            },
            Event {
                event_type: "user_message".into(),
                provider_runtime_context: Some("provider_notice".into()),
                ..Default::default()
            },
            Event {
                event_type: "user_message".into(),
                provider_runtime_context: Some("turn_aborted".into()),
                ..Default::default()
            },
        ];
        for ev in &cases {
            assert!(
                is_internal_hidden_event(ev),
                "expected event to be hidden: {:?}",
                ev
            );
        }

        let visible_user = Event {
            event_type: "user_message".into(),
            prompt: Some("Hello".into()),
            ..Default::default()
        };
        assert!(!is_internal_hidden_event(&visible_user));

        let visible_assistant = Event {
            event_type: "assistant_text".into(),
            provider_generated: true,
            text: Some("Hi".into()),
            ..Default::default()
        };
        assert!(!is_internal_hidden_event(&visible_assistant));
    }

    #[test]
    fn coalesces_streamed_assistant_text_and_keeps_first_chunk_seq_anchor() {
        let mut extra_chunk1 = Event {
            seq: 20,
            event_type: "assistant_text".into(),
            run_id: Some("r2".into()),
            text: Some("Via ".into()),
            ..Default::default()
        };
        extra_chunk1
            .extra
            .insert("delta".into(), serde_json::json!(true));
        extra_chunk1
            .extra
            .insert("item_id".into(), serde_json::json!("g-extra"));

        let mut extra_chunk2 = Event {
            seq: 21,
            event_type: "assistant_text".into(),
            run_id: Some("r2".into()),
            text: Some("extra".into()),
            ..Default::default()
        };
        extra_chunk2
            .extra
            .insert("delta".into(), serde_json::json!(true));
        extra_chunk2
            .extra
            .insert("item_id".into(), serde_json::json!("g-extra"));

        let events = vec![
            // assistant_delta + final assistant_message must keep seq anchored at 10
            Event {
                seq: 10,
                event_type: "assistant_delta".into(),
                run_id: Some("r1".into()),
                text: Some("Hello ".into()),
                ..Default::default()
            },
            Event {
                seq: 11,
                event_type: "assistant_delta".into(),
                run_id: Some("r1".into()),
                text: Some("world".into()),
                ..Default::default()
            },
            Event {
                seq: 12,
                event_type: "assistant_message".into(),
                run_id: Some("r1".into()),
                text: Some("Hello world!".into()),
                partial: false,
                ..Default::default()
            },
            // Antigravity/Gemini streamed assistant_text chunks with typed delta + item_id
            Event {
                seq: 13,
                event_type: "assistant_text".into(),
                run_id: Some("r2".into()),
                item_id: Some("gemini-text-1".into()),
                delta: Some(true),
                text: Some("Part 1 ".into()),
                ..Default::default()
            },
            Event {
                seq: 14,
                event_type: "assistant_text".into(),
                run_id: Some("r2".into()),
                item_id: Some("gemini-text-1".into()),
                delta: Some(true),
                text: Some("done.".into()),
                ..Default::default()
            },
            // Distinct item_id starts a new AssistantMessage row
            Event {
                seq: 15,
                event_type: "assistant_text".into(),
                run_id: Some("r2".into()),
                item_id: Some("gemini-text-2".into()),
                delta: Some(true),
                text: Some("Second item".into()),
                ..Default::default()
            },
            // Non-delta assistant_text rows do not overwrite each other
            Event {
                seq: 16,
                event_type: "assistant_text".into(),
                run_id: Some("r3".into()),
                text: Some("Standalone 1".into()),
                ..Default::default()
            },
            Event {
                seq: 17,
                event_type: "assistant_text".into(),
                run_id: Some("r3".into()),
                text: Some("Standalone 2".into()),
                ..Default::default()
            },
            extra_chunk1,
            extra_chunk2,
        ];

        let tl = project_semantic_timeline(&events, Backend::Gemini);
        assert_eq!(tl.rows.len(), 6);
        assert!(matches!(
            &tl.rows[0],
            TimelineRow::AssistantMessage { seq: 10, text, partial: false, .. } if text == "Hello world!"
        ));
        assert!(matches!(
            &tl.rows[1],
            TimelineRow::AssistantMessage { seq: 13, text, .. } if text == "Part 1 done."
        ));
        assert!(matches!(
            &tl.rows[2],
            TimelineRow::AssistantMessage { seq: 15, text, .. } if text == "Second item"
        ));
        assert!(matches!(
            &tl.rows[3],
            TimelineRow::AssistantMessage { seq: 16, text, .. } if text == "Standalone 1"
        ));
        assert!(matches!(
            &tl.rows[4],
            TimelineRow::AssistantMessage { seq: 17, text, .. } if text == "Standalone 2"
        ));
        assert!(matches!(
            &tl.rows[5],
            TimelineRow::AssistantMessage { seq: 20, text, .. } if text == "Via extra"
        ));
    }

    #[test]
    fn pairs_parallel_tools_by_tool_id_and_marks_errors() {
        let mut extra_err_finish = Event {
            seq: 16,
            event_type: "tool_finished".into(),
            run_id: Some("r1".into()),
            tool_id: Some("t4".into()),
            output: Some("soft error".into()),
            ..Default::default()
        };
        extra_err_finish
            .extra
            .insert("is_error".into(), serde_json::json!(true));

        let events = vec![
            Event {
                seq: 10,
                event_type: "tool_started".into(),
                run_id: Some("r1".into()),
                tool: Some(serde_json::json!({
                    "id": "t1",
                    "name": "run_command",
                    "input": { "command": "echo first" }
                })),
                ..Default::default()
            },
            Event {
                seq: 11,
                event_type: "tool_started".into(),
                run_id: Some("r1".into()),
                tool_id: Some("t2".into()),
                tool: Some(serde_json::json!({
                    "title": "read_file",
                    "input": { "path": "/tmp/a.rs" }
                })),
                ..Default::default()
            },
            Event {
                seq: 12,
                event_type: "tool_started".into(),
                run_id: Some("r1".into()),
                tool_id: Some("t3".into()),
                tool_name: Some("write_file".into()),
                ..Default::default()
            },
            Event {
                seq: 13,
                event_type: "tool_started".into(),
                run_id: Some("r1".into()),
                tool_id: Some("t4".into()),
                tool_name: Some("Bash".into()),
                ..Default::default()
            },
            // t1 finishes BEFORE t2 (out of LIFO order)
            Event {
                seq: 14,
                event_type: "tool_finished".into(),
                run_id: Some("r1".into()),
                tool: Some(serde_json::json!({ "id": "t1" })),
                output: Some("first ok".into()),
                exit_code: Some(0),
                ..Default::default()
            },
            // t2 fails with non-zero exit_code
            Event {
                seq: 15,
                event_type: "tool_finished".into(),
                run_id: Some("r1".into()),
                tool_id: Some("t2".into()),
                output: Some("permission denied".into()),
                exit_code: Some(1),
                ..Default::default()
            },
            // t4 has extra.is_error == true
            extra_err_finish,
            // t3 rejected
            Event {
                seq: 17,
                event_type: "tool_rejected".into(),
                run_id: Some("r1".into()),
                tool_id: Some("t3".into()),
                message: Some("User rejected".into()),
                ..Default::default()
            },
            // Standalone tool_failed with unknown tool_id
            Event {
                seq: 18,
                event_type: "tool_failed".into(),
                run_id: Some("r1".into()),
                tool_id: Some("t_orphan".into()),
                tool_name: Some("exec".into()),
                message: Some("timed out".into()),
                ..Default::default()
            },
            // Legacy fallback without tool_id
            Event {
                seq: 19,
                event_type: "tool_call".into(),
                run_id: Some("r1".into()),
                tool_name: Some("grep".into()),
                ..Default::default()
            },
            Event {
                seq: 20,
                event_type: "tool_result".into(),
                run_id: Some("r1".into()),
                is_error: Some(true),
                output: Some("regex syntax error".into()),
                ..Default::default()
            },
        ];

        let tl = project_semantic_timeline(&events, Backend::Claude);
        assert_eq!(tl.rows.len(), 6);
        assert!(matches!(
            &tl.rows[0],
            TimelineRow::ToolActivity { seq: 10, tool_name, input_preview, output_preview: Some(out), status, .. }
                if tool_name == "run_command" && input_preview == "$ echo first" && out == "first ok" && status == "completed"
        ));
        assert!(matches!(
            &tl.rows[1],
            TimelineRow::ToolActivity { seq: 11, tool_name, input_preview, output_preview: Some(out), status, .. }
                if tool_name == "read_file" && input_preview == "/tmp/a.rs" && out == "permission denied" && status == "error"
        ));
        assert!(matches!(
            &tl.rows[2],
            TimelineRow::ToolActivity { seq: 12, tool_name, output_preview: Some(out), status, .. }
                if tool_name == "write_file" && out == "User rejected" && status == "error"
        ));
        assert!(matches!(
            &tl.rows[3],
            TimelineRow::ToolActivity { seq: 13, tool_name, output_preview: Some(out), status, .. }
                if tool_name == "Bash" && out == "soft error" && status == "error"
        ));
        assert!(matches!(
            &tl.rows[4],
            TimelineRow::ToolActivity { seq: 18, tool_name, output_preview: Some(out), status, .. }
                if tool_name == "exec" && out == "timed out" && status == "error"
        ));
        assert!(matches!(
            &tl.rows[5],
            TimelineRow::ToolActivity { seq: 19, tool_name, output_preview: Some(out), status, .. }
                if tool_name == "grep" && out == "regex syntax error" && status == "error"
        ));
    }

    #[test]
    fn honors_gemini_and_codex_reasoning_placement_and_coalesces_reasoning_deltas() {
        let events = vec![
            Event {
                seq: 1,
                event_type: "turn_started".into(),
                run_id: Some("r1".into()),
                prompt: Some("Analyze".into()),
                ..Default::default()
            },
            Event {
                seq: 2,
                event_type: "tool_started".into(),
                run_id: Some("r1".into()),
                tool_id: Some("c1".into()),
                tool_name: Some("read_file".into()),
                ..Default::default()
            },
            Event {
                seq: 3,
                event_type: "tool_finished".into(),
                run_id: Some("r1".into()),
                tool_id: Some("c1".into()),
                output: Some("ok".into()),
                ..Default::default()
            },
            Event {
                seq: 4,
                event_type: "reasoning_delta".into(),
                run_id: Some("r1".into()),
                item_id: Some("th-1".into()),
                reasoning_after_seq: Some(1),
                text: Some("Inspecting ".into()),
                ..Default::default()
            },
            Event {
                seq: 5,
                event_type: "reasoning_delta".into(),
                run_id: Some("r1".into()),
                item_id: Some("th-1".into()),
                reasoning_after_seq: Some(1),
                text: Some("the protocol".into()),
                ..Default::default()
            },
            Event {
                seq: 6,
                event_type: "reasoning_done".into(),
                run_id: Some("r1".into()),
                item_id: Some("th-1".into()),
                partial: false,
                ..Default::default()
            },
        ];

        let tl = project_semantic_timeline(&events, Backend::Gemini);
        assert_eq!(tl.rows.len(), 3);
        assert!(matches!(tl.rows[0], TimelineRow::UserMessage { seq: 1, .. }));
        assert!(matches!(
            &tl.rows[1],
            TimelineRow::ReasoningTrace {
                seq: 4,
                placement_seq: 1,
                body,
                summary,
                partial: false,
                ..
            } if body == "Inspecting the protocol" && summary == "Inspecting the protocol"
        ));
        assert!(matches!(tl.rows[2], TimelineRow::ToolActivity { seq: 2, .. }));
        assert_eq!(tl.runs[0].reasoning_count, 1);
    }

    #[test]
    fn projects_python_lifecycle_events_and_sorts_subagents_chronologically() {
        let mut sub_start = Event {
            seq: 2,
            event_type: "subagent_state".into(),
            run_id: Some("r1".into()),
            ..Default::default()
        };
        sub_start
            .extra
            .insert("subagent_id".into(), serde_json::json!("sub_alpha"));
        sub_start
            .extra
            .insert("subagent_status".into(), serde_json::json!("running"));
        sub_start.extra.insert(
            "subagent_activity".into(),
            serde_json::json!("Scanning crates"),
        );

        let mut sub_done = Event {
            seq: 4,
            event_type: "subagent_state".into(),
            run_id: Some("r1".into()),
            ..Default::default()
        };
        sub_done
            .extra
            .insert("subagent_id".into(), serde_json::json!("sub_alpha"));
        sub_done
            .extra
            .insert("subagent_status".into(), serde_json::json!("completed"));
        sub_done.extra.insert(
            "subagent_summary".into(),
            serde_json::json!("Found 3 gaps"),
        );

        let mut handoff_ev = Event {
            seq: 6,
            session_id: "s1".into(),
            event_type: "cross_chat_handoff_sent".into(),
            target_session_id: Some("s2".into()),
            target_title: Some("Worker Chat".into()),
            ..Default::default()
        };
        handoff_ev
            .extra
            .insert("status".into(), serde_json::json!("queued"));
        handoff_ev.extra.insert(
            "cross_chat_envelope_id".into(),
            serde_json::json!("env_123"),
        );
        handoff_ev
            .extra
            .insert("message_body".into(), serde_json::json!("Please check logs"));

        let mut digest_ev = Event {
            seq: 7,
            session_id: "s1".into(),
            event_type: "handoff_digest_received".into(),
            source_session_id: Some("s2".into()),
            source_title: Some("Worker Chat".into()),
            ..Default::default()
        };
        digest_ev
            .extra
            .insert("cross_chat_exchange_id".into(), serde_json::json!("ex_9"));
        digest_ev
            .extra
            .insert("summary".into(), serde_json::json!("Digest summary"));

        let events = vec![
            Event {
                seq: 1,
                event_type: "turn_started".into(),
                run_id: Some("r1".into()),
                prompt: Some("Start work".into()),
                ..Default::default()
            },
            sub_start,
            sub_done,
            Event {
                seq: 5,
                event_type: "assistant_text".into(),
                run_id: Some("r1".into()),
                text: Some("All done".into()),
                ..Default::default()
            },
            handoff_ev,
            digest_ev,
            Event {
                seq: 8,
                event_type: "emergency_alert_raised".into(),
                message: Some("Disk full".into()),
                ..Default::default()
            },
            Event {
                seq: 9,
                event_type: "emergency_alert_acknowledged".into(),
                ..Default::default()
            },
            Event {
                seq: 10,
                event_type: "codex_interaction_requested".into(),
                message: Some("Approve shell".into()),
                ..Default::default()
            },
            Event {
                seq: 11,
                event_type: "codex_interaction_resolved".into(),
                ..Default::default()
            },
            Event {
                seq: 12,
                event_type: "claude_interaction_requested".into(),
                ..Default::default()
            },
            Event {
                seq: 13,
                event_type: "claude_interaction_resolved".into(),
                ..Default::default()
            },
            Event {
                seq: 14,
                event_type: "artifact_created".into(),
                ..Default::default()
            },
            Event {
                seq: 15,
                event_type: "file_uploaded".into(),
                ..Default::default()
            },
            Event {
                seq: 16,
                event_type: "job_started".into(),
                ..Default::default()
            },
            Event {
                seq: 17,
                event_type: "job_ran".into(),
                ..Default::default()
            },
            Event {
                seq: 18,
                event_type: "job_error".into(),
                message: Some("Cron boom".into()),
                ..Default::default()
            },
        ];

        let tl = project_semantic_timeline(&events, Backend::Codex);
        // Subagent started at seq 2 must sort BEFORE seq 5 AssistantMessage!
        assert!(matches!(tl.rows[0], TimelineRow::UserMessage { seq: 1, .. }));
        assert!(matches!(
            &tl.rows[1],
            TimelineRow::SubagentSummaryRow {
                subagent_id,
                first_seq: 2,
                last_seq: 4,
                status,
                step_count: 2,
                latest_text,
            } if subagent_id == "sub_alpha" && status == "completed" && latest_text == "Found 3 gaps"
        ));
        assert!(matches!(tl.rows[2], TimelineRow::AssistantMessage { seq: 5, .. }));
        assert!(matches!(
            &tl.rows[3],
            TimelineRow::CrossChatCard {
                seq: 6,
                direction,
                status,
                preview,
                handoff_id: Some(hid),
                ..
            } if direction == "outgoing" && status == "queued" && preview == "Please check logs" && hid == "env_123"
        ));
        assert!(matches!(
            &tl.rows[4],
            TimelineRow::CrossChatCard {
                seq: 7,
                direction,
                preview,
                handoff_id: Some(hid),
                ..
            } if direction == "incoming" && preview == "Digest summary" && hid == "ex_9"
        ));

        let expected_notices: &[(i64, &str)] = &[
            (8, "emergency"),
            (9, "info"),
            (10, "warning"),
            (11, "info"),
            (12, "warning"),
            (13, "info"),
            (14, "info"),
            (15, "info"),
            (16, "info"),
            (17, "info"),
            (18, "error"),
        ];
        for (offset, (exp_seq, exp_level)) in expected_notices.iter().enumerate() {
            assert!(
                matches!(
                    &tl.rows[5 + offset],
                    TimelineRow::SystemNotice { seq, level, .. } if seq == exp_seq && level == exp_level
                ),
                "unexpected row at {}: {:?}",
                5 + offset,
                tl.rows[5 + offset]
            );
        }
    }

    #[test]
    fn client_safe_event_sanitizes_internal_fields_and_filters_foreign_files() {
        let mut ev = Event {
            seq: 1,
            session_id: "s1".into(),
            event_type: "emergency_alert_raised".into(),
            ..Default::default()
        };
        ev.extra.insert(
            "provider_cross_chat_route_snapshot".into(),
            serde_json::json!([]),
        );
        ev.extra.insert(
            "secure_peer_route_snapshots".into(),
            serde_json::json!([]),
        );
        ev.extra.insert(
            "restart_resume_client_capabilities".into(),
            serde_json::json!(["codex_interactive_v1"]),
        );
        ev.extra.insert(
            "_history_sync_checkpoint".into(),
            serde_json::json!(42),
        );
        ev.extra.insert(
            "emergency_request_id".into(),
            serde_json::json!("req_1"),
        );
        ev.extra.insert(
            "emergency_request_digest".into(),
            serde_json::json!("abc123"),
        );
        ev.extra.insert(
            "restart_resume_binding".into(),
            serde_json::json!({"server": "srv1", "native_id": "t1"}),
        );
        ev.extra
            .insert("job".into(), serde_json::json!({"id": "j1", "title": "Nightly"}));

        let safe = client_safe_event(&ev);
        for key in SERVER_INTERNAL_EXTRA_KEYS {
            assert!(!safe.extra.contains_key(*key), "key {} should be stripped", key);
        }
        assert!(!safe.extra.contains_key("restart_resume_binding"));
        assert_eq!(safe.local_resume_enrolled, Some(true));
        assert_eq!(safe.extra["job"]["prompt"], serde_json::json!(""));

        // JSON sanitizer filters server_internal & _event_sequence_checkpoint & foreign file/artifact
        assert!(client_safe_event_json(r#"{"type":"turn_started","server_internal":true}"#, "s1").is_none());
        assert!(client_safe_event_json(r#"{"type":"_event_sequence_checkpoint","seq":9}"#, "s1").is_none());
        assert!(client_safe_event_json(
            r#"{"type":"file_uploaded","session_id":"s1","file":{"id":"f1","session_id":"s_other"}}"#,
            "s1"
        ).is_none());
        assert!(client_safe_event_json(
            r#"{"type":"artifact_created","session_id":"s1","artifact":{"id":"a1","session_id":"s_other"}}"#,
            "s1"
        ).is_none());

        // Matching file.session_id passes and receives full field sanitization + job.prompt fill
        let raw_ok = r#"{
            "type": "job_ran",
            "session_id": "s1",
            "file": {"id": "f1", "session_id": "s1"},
            "provider_cross_chat_route_snapshot": [{"id": "r1"}],
            "secure_peer_route_snapshots": [],
            "restart_resume_client_capabilities": ["x"],
            "_history_sync_checkpoint": 1,
            "emergency_request_id": "er1",
            "emergency_request_digest": "ed1",
            "restart_resume_binding": {"native_id": "n1"},
            "job": {"id": "j1"}
        }"#;
        let out_str = client_safe_event_json(raw_ok, "s1").expect("valid event should pass");
        let parsed: serde_json::Value = serde_json::from_str(&out_str).unwrap();
        for key in SERVER_INTERNAL_EXTRA_KEYS {
            assert!(parsed.get(*key).is_none(), "json key {} should be stripped", key);
        }
        assert!(parsed.get("restart_resume_binding").is_none());
        assert_eq!(parsed["local_resume_enrolled"], serde_json::json!(true));
        assert_eq!(parsed["job"]["prompt"], serde_json::json!(""));
    }

    #[test]
    fn project_semantic_timeline_omits_rows_inside_history_rewound_range() {
        let mut tomb = Event {
            seq: 4,
            id: "e4".into(),
            session_id: "s1".into(),
            event_type: "history_rewound".into(),
            ..Default::default()
        };
        tomb.extra.insert("from_seq".into(), serde_json::json!(2));
        tomb.extra.insert("through_seq".into(), serde_json::json!(3));
        let events = vec![
            Event {
                seq: 1,
                id: "e1".into(),
                session_id: "s1".into(),
                event_type: "turn_started".into(),
                run_id: Some("r1".into()),
                prompt: Some("first".into()),
                ..Default::default()
            },
            Event {
                seq: 2,
                id: "e2".into(),
                session_id: "s1".into(),
                event_type: "turn_started".into(),
                run_id: Some("r2".into()),
                prompt: Some("reverted".into()),
                ..Default::default()
            },
            Event {
                seq: 3,
                id: "e3".into(),
                session_id: "s1".into(),
                event_type: "assistant_text".into(),
                run_id: Some("r2".into()),
                text: Some("reverted reply".into()),
                ..Default::default()
            },
            tomb,
            Event {
                seq: 5,
                id: "e5".into(),
                session_id: "s1".into(),
                event_type: "turn_started".into(),
                run_id: Some("r3".into()),
                prompt: Some("replacement".into()),
                ..Default::default()
            },
        ];
        let projected = project_semantic_timeline(&events, Backend::Claude);
        let user_texts: Vec<&str> = projected
            .rows
            .iter()
            .filter_map(|r| match r {
                TimelineRow::UserMessage { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(user_texts, vec!["first", "replacement"]);
    }

    #[test]
    fn strips_markdown_from_reasoning_summary_and_deduplicates_delta_vs_summary() {
        let events = vec![
            Event {
                seq: 1,
                event_type: "turn_started".into(),
                run_id: Some("r1".into()),
                prompt: Some("Update components".into()),
                ..Default::default()
            },
            Event {
                seq: 2,
                event_type: "reasoning_delta".into(),
                run_id: Some("r1".into()),
                item_id: Some("th-42".into()),
                reasoning_after_seq: Some(1),
                text: Some("**Integrating Component Updates**\n\nChecking ".into()),
                ..Default::default()
            },
            Event {
                seq: 3,
                event_type: "reasoning_delta".into(),
                run_id: Some("r1".into()),
                item_id: Some("th-42".into()),
                reasoning_after_seq: Some(1),
                text: Some("`timeline.rs`.".into()),
                ..Default::default()
            },
            Event {
                seq: 4,
                event_type: "reasoning_summary".into(),
                run_id: Some("r1".into()),
                item_id: Some("th-42".into()),
                reasoning_after_seq: Some(1),
                text: Some("**Integrating Component Updates**\n\nChecking `timeline.rs`.".into()),
                partial: false,
                ..Default::default()
            },
            Event {
                seq: 5,
                event_type: "reasoning_done".into(),
                run_id: Some("r1".into()),
                item_id: Some("th-42".into()),
                reasoning_after_seq: Some(1),
                partial: false,
                ..Default::default()
            },
            Event {
                seq: 6,
                event_type: "reasoning_summary".into(),
                run_id: Some("r1".into()),
                item_id: Some("th-43".into()),
                text: Some("## Checking `engine.rs` **snapshot**\nDetails".into()),
                ..Default::default()
            },
        ];

        let tl = project_semantic_timeline(&events, Backend::Gemini);
        let reasoning_rows: Vec<_> = tl
            .rows
            .iter()
            .filter_map(|r| match r {
                TimelineRow::ReasoningTrace {
                    seq,
                    summary,
                    body,
                    partial,
                    ..
                } => Some((*seq, summary.as_str(), body.as_str(), *partial)),
                _ => None,
            })
            .collect();
        assert_eq!(
            reasoning_rows,
            vec![
                (
                    2,
                    "Integrating Component Updates",
                    "**Integrating Component Updates**\n\nChecking `timeline.rs`.",
                    false,
                ),
                (
                    6,
                    "Checking engine.rs snapshot",
                    "## Checking `engine.rs` **snapshot**\nDetails",
                    false,
                ),
            ]
        );
        assert_eq!(tl.runs[0].reasoning_count, 2);
    }

    #[test]
    fn keeps_gemini_invoke_subagent_running_on_async_launch_receipt() {
        let events = vec![
            Event {
                seq: 1,
                event_type: "tool_started".into(),
                run_id: Some("r1".into()),
                tool_id: Some("call_empty".into()),
                tool_name: Some("invoke_subagent".into()),
                ..Default::default()
            },
            Event {
                seq: 2,
                event_type: "tool_finished".into(),
                run_id: Some("r1".into()),
                tool_id: Some("call_empty".into()),
                output: Some("".into()),
                ..Default::default()
            },
            Event {
                seq: 3,
                event_type: "tool_started".into(),
                run_id: Some("r1".into()),
                tool_id: Some("call_created".into()),
                tool_name: Some("invoke_subagent".into()),
                ..Default::default()
            },
            Event {
                seq: 4,
                event_type: "tool_finished".into(),
                run_id: Some("r1".into()),
                tool_id: Some("call_created".into()),
                output: Some("Created the following subagent: worker-1".into()),
                ..Default::default()
            },
            Event {
                seq: 5,
                event_type: "tool_started".into(),
                run_id: Some("r1".into()),
                tool_id: Some("call_conv".into()),
                tool_name: Some("invoke_subagent".into()),
                ..Default::default()
            },
            Event {
                seq: 6,
                event_type: "tool_finished".into(),
                run_id: Some("r1".into()),
                tool_id: Some("call_conv".into()),
                output: Some(r#"{"conversationId":"conv-abc-123"}"#.into()),
                ..Default::default()
            },
            // Error on invoke_subagent must still mark error
            Event {
                seq: 7,
                event_type: "tool_started".into(),
                run_id: Some("r1".into()),
                tool_id: Some("call_err".into()),
                tool_name: Some("invoke_subagent".into()),
                ..Default::default()
            },
            Event {
                seq: 8,
                event_type: "tool_finished".into(),
                run_id: Some("r1".into()),
                tool_id: Some("call_err".into()),
                is_error: Some(true),
                output: Some("".into()),
                ..Default::default()
            },
            // Ordinary tool with empty output still completes
            Event {
                seq: 9,
                event_type: "tool_started".into(),
                run_id: Some("r1".into()),
                tool_id: Some("call_read".into()),
                tool_name: Some("read_file".into()),
                ..Default::default()
            },
            Event {
                seq: 10,
                event_type: "tool_finished".into(),
                run_id: Some("r1".into()),
                tool_id: Some("call_read".into()),
                output: Some("".into()),
                ..Default::default()
            },
        ];

        let tl = project_semantic_timeline(&events, Backend::Gemini);
        let statuses: Vec<(i64, &str, &str)> = tl
            .rows
            .iter()
            .filter_map(|r| match r {
                TimelineRow::ToolActivity {
                    seq,
                    tool_name,
                    status,
                    ..
                } => Some((*seq, tool_name.as_str(), status.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            statuses,
            vec![
                (1, "invoke_subagent", "running"),
                (3, "invoke_subagent", "running"),
                (5, "invoke_subagent", "running"),
                (7, "invoke_subagent", "error"),
                (9, "read_file", "completed"),
            ]
        );
    }

    #[test]
    fn closes_gemini_invoke_subagent_rows_on_subagent_state_and_turn_end() {
        let mut sub_done = Event {
            seq: 5,
            event_type: "subagent_state".into(),
            run_id: Some("r1".into()),
            backend: Some(Backend::Gemini),
            subagent_id: Some("conv-1".into()),
            ..Default::default()
        };
        sub_done.extra.insert("subagent_tool_id".into(), serde_json::json!("call_1"));
        sub_done.extra.insert("subagent_status".into(), serde_json::json!("completed"));
        sub_done.extra.insert("subagent_summary".into(), serde_json::json!("Audit complete"));

        let events = vec![
            Event {
                seq: 1,
                event_type: "tool_started".into(),
                run_id: Some("r1".into()),
                tool_id: Some("call_1".into()),
                tool_name: Some("invoke_subagent".into()),
                ..Default::default()
            },
            Event {
                seq: 2,
                event_type: "tool_finished".into(),
                run_id: Some("r1".into()),
                tool_id: Some("call_1".into()),
                output: Some("".into()),
                ..Default::default()
            },
            Event {
                seq: 3,
                event_type: "tool_started".into(),
                run_id: Some("r1".into()),
                tool_id: Some("call_2".into()),
                tool_name: Some("invoke_subagent".into()),
                ..Default::default()
            },
            Event {
                seq: 4,
                event_type: "tool_finished".into(),
                run_id: Some("r1".into()),
                tool_id: Some("call_2".into()),
                output: Some("".into()),
                ..Default::default()
            },
            sub_done,
        ];

        // Mid-turn: call_1 is completed with summary, call_2 remains running.
        let mid = project_semantic_timeline(&events, Backend::Gemini);
        let mid_tools: Vec<(i64, &str, Option<&str>)> = mid
            .rows
            .iter()
            .filter_map(|r| match r {
                TimelineRow::ToolActivity { seq, status, output_preview, .. } => {
                    Some((*seq, status.as_str(), output_preview.as_deref()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            mid_tools,
            vec![
                (1, "completed", Some("Audit complete")),
                (3, "running", Some("")),
            ]
        );

        // After turn_finished: remaining open async invoke_subagent row call_2 closes cleanly.
        let mut with_finish = events;
        with_finish.push(Event {
            seq: 6,
            event_type: "turn_finished".into(),
            run_id: Some("r1".into()),
            backend: Some(Backend::Gemini),
            ..Default::default()
        });
        let ended = project_semantic_timeline(&with_finish, Backend::Gemini);
        let end_statuses: Vec<(i64, &str)> = ended
            .rows
            .iter()
            .filter_map(|r| match r {
                TimelineRow::ToolActivity { seq, status, .. } => Some((*seq, status.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(end_statuses, vec![(1, "completed"), (3, "completed")]);

        // Revival in the same turn flips call_1 back to running, and an orphan tool_finished
        // (from a paginated tail without tool_started) is also closed by subagent_state/turn_end.
        let mut sub_revived = Event {
            seq: 6,
            event_type: "subagent_state".into(),
            run_id: Some("r1".into()),
            backend: Some(Backend::Gemini),
            subagent_id: Some("conv-1".into()),
            ..Default::default()
        };
        sub_revived.extra.insert("subagent_tool_id".into(), serde_json::json!("call_1"));
        sub_revived.extra.insert("subagent_status".into(), serde_json::json!("running"));
        let orphan_tail = vec![
            Event {
                seq: 10,
                event_type: "tool_finished".into(),
                run_id: Some("r2".into()),
                tool_id: Some("call_orphan".into()),
                tool_name: Some("invoke_subagent".into()),
                output: Some("".into()),
                ..Default::default()
            },
            Event {
                seq: 11,
                event_type: "turn_finished".into(),
                run_id: Some("r2".into()),
                backend: Some(Backend::Gemini),
                ..Default::default()
            },
        ];
        let mut revived_events = with_finish[..5].to_vec();
        revived_events.push(sub_revived);
        let revived = project_semantic_timeline(&revived_events, Backend::Gemini);
        assert!(matches!(
            &revived.rows[0],
            TimelineRow::ToolActivity { status, .. } if status == "running"
        ));
        let orphan_ended = project_semantic_timeline(&orphan_tail, Backend::Gemini);
        assert!(matches!(
            &orphan_ended.rows[0],
            TimelineRow::ToolActivity { status, .. } if status == "completed"
        ));
    }

    #[test]
    fn coalesces_codex_delta_assistant_text_and_preserves_whitespace_chunks() {
        let events = vec![
            Event {
                seq: 1,
                event_type: "turn_started".into(),
                run_id: Some("r1".into()),
                backend: Some(Backend::Codex),
                prompt: Some("Summarize status".into()),
                ..Default::default()
            },
            Event {
                seq: 2,
                event_type: "assistant_text".into(),
                run_id: Some("r1".into()),
                backend: Some(Backend::Codex),
                item_id: Some("msg_codex_1".into()),
                delta: Some(true),
                text: Some("All".into()),
                ..Default::default()
            },
            // Whitespace-only token chunk must be preserved verbatim between words
            Event {
                seq: 3,
                event_type: "assistant_text".into(),
                run_id: Some("r1".into()),
                backend: Some(Backend::Codex),
                item_id: Some("msg_codex_1".into()),
                delta: Some(true),
                text: Some(" ".into()),
                ..Default::default()
            },
            Event {
                seq: 4,
                event_type: "assistant_text".into(),
                run_id: Some("r1".into()),
                backend: Some(Backend::Codex),
                item_id: Some("msg_codex_1".into()),
                delta: Some(true),
                text: Some("checks".into()),
                ..Default::default()
            },
            // Interleaved runtime & reasoning_done events must not split the same item_id
            Event {
                seq: 5,
                event_type: "provider_runtime_changed".into(),
                run_id: Some("r1".into()),
                backend: Some(Backend::Codex),
                ..Default::default()
            },
            Event {
                seq: 6,
                event_type: "reasoning_done".into(),
                run_id: Some("r1".into()),
                backend: Some(Backend::Codex),
                item_id: Some("rs_1".into()),
                ..Default::default()
            },
            Event {
                seq: 7,
                event_type: "assistant_text".into(),
                run_id: Some("r1".into()),
                backend: Some(Backend::Codex),
                item_id: Some("msg_codex_1".into()),
                delta: Some(true),
                text: Some("\n\n".into()),
                ..Default::default()
            },
            Event {
                seq: 8,
                event_type: "assistant_text".into(),
                run_id: Some("r1".into()),
                backend: Some(Backend::Codex),
                item_id: Some("msg_codex_1".into()),
                delta: Some(true),
                text: Some("passed.".into()),
                ..Default::default()
            },
            // Distinct item_id starts a separate AssistantMessage row
            Event {
                seq: 9,
                event_type: "assistant_text".into(),
                run_id: Some("r1".into()),
                backend: Some(Backend::Codex),
                item_id: Some("msg_codex_2".into()),
                delta: Some(true),
                text: Some("Next".into()),
                ..Default::default()
            },
            Event {
                seq: 10,
                event_type: "assistant_text".into(),
                run_id: Some("r1".into()),
                backend: Some(Backend::Codex),
                item_id: Some("msg_codex_2".into()),
                delta: Some(true),
                text: Some(" step".into()),
                ..Default::default()
            },
        ];

        let tl = project_semantic_timeline(&events, Backend::Codex);
        let assistant_rows: Vec<(i64, &str, Option<Backend>)> = tl
            .rows
            .iter()
            .filter_map(|r| match r {
                TimelineRow::AssistantMessage {
                    seq,
                    text,
                    backend,
                    ..
                } => Some((*seq, text.as_str(), *backend)),
                _ => None,
            })
            .collect();
        assert_eq!(
            assistant_rows,
            vec![
                (2, "All checks\n\npassed.", Some(Backend::Codex)),
                (9, "Next step", Some(Backend::Codex)),
            ]
        );

        // Also verify another non-Gemini backend (Claude) coalesces delta assistant_text chunks
        let claude_events = vec![
            Event {
                seq: 1,
                event_type: "assistant_text".into(),
                run_id: Some("rc1".into()),
                backend: Some(Backend::Claude),
                item_id: Some("claude_msg_1".into()),
                delta: Some(true),
                text: Some("Hello".into()),
                ..Default::default()
            },
            Event {
                seq: 2,
                event_type: "assistant_text".into(),
                run_id: Some("rc1".into()),
                backend: Some(Backend::Claude),
                item_id: Some("claude_msg_1".into()),
                delta: Some(true),
                text: Some(" ".into()),
                ..Default::default()
            },
            Event {
                seq: 3,
                event_type: "assistant_text".into(),
                run_id: Some("rc1".into()),
                backend: Some(Backend::Claude),
                item_id: Some("claude_msg_1".into()),
                delta: Some(true),
                text: Some("Claude".into()),
                ..Default::default()
            },
        ];
        let claude_tl = project_semantic_timeline(&claude_events, Backend::Claude);
        assert_eq!(claude_tl.rows.len(), 1);
        assert!(matches!(
            &claude_tl.rows[0],
            TimelineRow::AssistantMessage {
                seq: 1,
                text,
                backend: Some(Backend::Claude),
                ..
            } if text == "Hello Claude"
        ));
    }

    #[test]
    fn native_user_authored_turn_steered_projects_as_user_message() {
        let mut steer_extra = BTreeMap::new();
        steer_extra.insert("native_steer".into(), serde_json::json!(true));
        steer_extra.insert("provider_user_authored".into(), serde_json::json!(true));

        let mut internal_extra = BTreeMap::new();
        internal_extra.insert("native_steer".into(), serde_json::json!(true));

        let events = vec![
            Event {
                seq: 1,
                event_type: "turn_started".into(),
                run_id: Some("run_1".into()),
                backend: Some(Backend::Gemini),
                prompt: Some("First question".into()),
                ..Default::default()
            },
            Event {
                seq: 2,
                event_type: "assistant_text".into(),
                run_id: Some("run_1".into()),
                backend: Some(Backend::Gemini),
                text: Some("Starting...".into()),
                ..Default::default()
            },
            Event {
                seq: 3,
                event_type: "turn_steered".into(),
                run_id: Some("run_1".into()),
                backend: Some(Backend::Gemini),
                prompt: Some("Internal nudge".into()),
                extra: internal_extra,
                ..Default::default()
            },
            Event {
                seq: 4,
                event_type: "turn_steered".into(),
                run_id: Some("run_1".into()),
                backend: Some(Backend::Gemini),
                prompt: Some("Steered follow-up".into()),
                extra: steer_extra,
                ..Default::default()
            },
            Event {
                seq: 5,
                event_type: "assistant_text".into(),
                run_id: Some("run_1".into()),
                backend: Some(Backend::Gemini),
                text: Some("Steered answer".into()),
                ..Default::default()
            },
        ];
        let tl = project_semantic_timeline(&events, Backend::Gemini);
        let user_msgs: Vec<(i64, &str, bool)> = tl
            .rows
            .iter()
            .filter_map(|r| match r {
                TimelineRow::UserMessage { seq, text, editable, .. } => Some((*seq, text.as_str(), *editable)),
                _ => None,
            })
            .collect();
        assert_eq!(
            user_msgs,
            vec![(1, "First question", true), (4, "Steered follow-up", false)]
        );
    }

    #[test]
    fn projects_ephemeral_reasoning_summary_stream_items_without_advancing_latest_seq() {
        let mut snap_extra = BTreeMap::new();
        snap_extra.insert("revision".into(), serde_json::json!(4));
        snap_extra.insert(
            "items".into(),
            serde_json::json!([{
                "run_id": "run_live",
                "item_id": "gemini-thought-1",
                "backend": "gemini",
                "phase": "summary",
                "text": "**Writing jobs_daemon.rs**\n\nDrafting RRULE.",
                "after_seq": 2,
                "ts": "2026-12-08T09:10:00Z"
            }]),
        );
        let stream_ev = Event {
            seq: 0,
            session_id: "s1".into(),
            event_type: "reasoning_summary_stream".into(),
            ts: "2026-12-08T09:10:00Z".into(),
            extra: snap_extra,
            ..Default::default()
        };
        let live_events = vec![
            Event {
                seq: 1,
                session_id: "s1".into(),
                event_type: "turn_started".into(),
                run_id: Some("run_live".into()),
                backend: Some(Backend::Gemini),
                prompt: Some("go on".into()),
                ..Default::default()
            },
            Event {
                seq: 2,
                session_id: "s1".into(),
                event_type: "process_started".into(),
                run_id: Some("run_live".into()),
                backend: Some(Backend::Gemini),
                ..Default::default()
            },
            stream_ev.clone(),
        ];
        let tl = project_semantic_timeline(&live_events, Backend::Gemini);
        assert_eq!(tl.latest_seq, 2, "ephemeral stream must never advance latest_seq");
        let traces: Vec<(&str, &str, i64, bool)> = tl
            .rows
            .iter()
            .filter_map(|r| match r {
                TimelineRow::ReasoningTrace { summary, body, placement_seq, partial, .. } => {
                    Some((summary.as_str(), body.as_str(), *placement_seq, *partial))
                }
                _ => None,
            })
            .collect();
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].0, "Writing jobs_daemon.rs");
        assert!(traces[0].1.contains("Drafting RRULE."));
        assert_eq!(traces[0].2, 2);
        assert!(traces[0].3);

        // Durable reasoning_summary for same (run_id, item_id) wins and avoids duplicate rows.
        let mut settled = live_events[..2].to_vec();
        settled.push(Event {
            seq: 3,
            session_id: "s1".into(),
            event_type: "reasoning_summary".into(),
            run_id: Some("run_live".into()),
            item_id: Some("gemini-thought-1".into()),
            backend: Some(Backend::Gemini),
            text: Some("**Writing jobs_daemon.rs**\n\nFinal persisted.".into()),
            reasoning_after_seq: Some(2),
            ..Default::default()
        });
        settled.push(stream_ev);
        let tl_settled = project_semantic_timeline(&settled, Backend::Gemini);
        let count = tl_settled
            .rows
            .iter()
            .filter(|r| matches!(r, TimelineRow::ReasoningTrace { .. }))
            .count();
        assert_eq!(count, 1, "durable summary must suppress stale ephemeral stream duplicate");
    }

    #[test]
    fn heals_overlapping_coalesced_delta_spans_and_advances_latest_seq() {
        let mut e1_extra = BTreeMap::new();
        e1_extra.insert("merged_through_seq".into(), serde_json::json!(1189));
        let mut e2_extra = BTreeMap::new();
        e2_extra.insert("merged_through_seq".into(), serde_json::json!(1217));

        let prefix = "不是逻辑报错：\n- `41819116`（完成）\n- `4fe7";
        let overlapping = "逻辑报错：\n- `41819116`（完成）\n- `4fe7921b-697b`（完成）\n完整收尾。";
        let events = vec![
            Event {
                seq: 1150,
                event_type: "turn_started".into(),
                run_id: Some("r1".into()),
                backend: Some(Backend::Gemini),
                prompt: Some("Check".into()),
                ..Default::default()
            },
            Event {
                seq: 1151,
                event_type: "assistant_text".into(),
                run_id: Some("r1".into()),
                item_id: Some("gemini-text-36".into()),
                delta: Some(true),
                backend: Some(Backend::Gemini),
                text: Some(prefix.into()),
                extra: e1_extra,
                ..Default::default()
            },
            // Covered raw chunk must be skipped without duplication
            Event {
                seq: 1160,
                event_type: "assistant_text".into(),
                run_id: Some("r1".into()),
                item_id: Some("gemini-text-36".into()),
                delta: Some(true),
                backend: Some(Backend::Gemini),
                text: Some("STALE".into()),
                ..Default::default()
            },
            // Partially overlapping coalesced catchup starting inside [1151..1189] and ending at 1217
            Event {
                seq: 1152,
                event_type: "assistant_text".into(),
                run_id: Some("r1".into()),
                item_id: Some("gemini-text-36".into()),
                delta: Some(true),
                backend: Some(Backend::Gemini),
                text: Some(overlapping.into()),
                extra: e2_extra,
                ..Default::default()
            },
            // Subsequent live delta strictly after 1217
            Event {
                seq: 1218,
                event_type: "assistant_text".into(),
                run_id: Some("r1".into()),
                item_id: Some("gemini-text-36".into()),
                delta: Some(true),
                backend: Some(Backend::Gemini),
                text: Some(" 后续。".into()),
                ..Default::default()
            },
        ];

        let tl = project_semantic_timeline(&events, Backend::Gemini);
        assert_eq!(tl.latest_seq, 1218);
        let texts: Vec<&str> = tl
            .rows
            .iter()
            .filter_map(|r| match r {
                TimelineRow::AssistantMessage { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            vec!["不是逻辑报错：\n- `41819116`（完成）\n- `4fe7921b-697b`（完成）\n完整收尾。 后续。"]
        );

        let exported = crate::features::merge_streamed_text(&events);
        let exported_text: String = exported
            .iter()
            .filter(|e| e.event_type == "assistant_text")
            .filter_map(|e| e.text.as_deref())
            .collect();
        assert_eq!(
            exported_text,
            "不是逻辑报错：\n- `41819116`（完成）\n- `4fe7921b-697b`（完成）\n完整收尾。 后续。"
        );
    }

    #[test]
    fn hidden_wake_and_digest_turns_suppress_user_row_but_track_active_run_id() {
        let wake_start = Event {
            seq: 1,
            session_id: "s1".into(),
            event_type: "turn_started".into(),
            run_id: Some("run_wake_1".into()),
            purpose: Some("chat_mailbox_wake".into()),
            prompt: Some("Internal wake prompt".into()),
            ..Default::default()
        };
        let digest_start = Event {
            seq: 2,
            session_id: "s1".into(),
            event_type: "turn_started".into(),
            run_id: Some("run_digest_1".into()),
            purpose: Some("handoff_digest_delivery".into()),
            prompt: Some("# AgentsDock Context Digest".into()),
            ..Default::default()
        };
        assert!(is_internal_hidden_event(&wake_start));
        assert!(is_internal_hidden_event(&digest_start));

        // Active wake run: UserMessage suppressed, active_run_id and runs_map still recorded.
        let tl_active = project_semantic_timeline(std::slice::from_ref(&wake_start), Backend::Codex);
        assert!(tl_active.rows.is_empty());
        assert_eq!(tl_active.active_run_id.as_deref(), Some("run_wake_1"));
        assert_eq!(tl_active.runs.len(), 1);
        assert!(tl_active.runs[0].active);

        // Once assistant replies and turn finishes, active_run_id clears cleanly.
        let tl_done = project_semantic_timeline(
            &[
                wake_start,
                Event {
                    seq: 2,
                    session_id: "s1".into(),
                    event_type: "assistant_text".into(),
                    run_id: Some("run_wake_1".into()),
                    text: Some("Handled the mailbox DM.".into()),
                    ..Default::default()
                },
                Event {
                    seq: 3,
                    session_id: "s1".into(),
                    event_type: "turn_finished".into(),
                    run_id: Some("run_wake_1".into()),
                    ..Default::default()
                },
            ],
            Backend::Codex,
        );
        assert_eq!(tl_done.active_run_id, None);
        assert_eq!(tl_done.rows.len(), 1);
        assert!(matches!(
            &tl_done.rows[0],
            TimelineRow::AssistantMessage { text, .. } if text == "Handled the mailbox DM."
        ));
    }

    #[test]
    fn coalesces_dm_lifecycle_cards_preserves_metadata_suppresses_deleted_and_projects_route_audits() {
        let mut received = Event {
            seq: 10,
            session_id: "s_tgt".into(),
            event_type: "chat_conversation_message_received".into(),
            ts: "2026-12-09T01:00:00Z".into(),
            message: Some("Agent mail stored in the chat inbox.".into()),
            source_session_id: Some("cross_server:srv-a:s_src".into()),
            target_session_id: Some("s_tgt".into()),
            source_title: Some("Alpha (GPU-1)".into()),
            target_title: Some("Beta".into()),
            handoff_status: Some("stored".into()),
            delivery_mode: Some("mailbox".into()),
            ..Default::default()
        };
        received
            .extra
            .insert("cross_chat_envelope_id".into(), serde_json::json!("mail_1"));
        received
            .extra
            .insert("message_id".into(), serde_json::json!("mail_1"));
        received
            .extra
            .insert("conversation_id".into(), serde_json::json!("pair_1"));
        received
            .extra
            .insert("conversation_mode".into(), serde_json::json!("async_route_v1"));
        received
            .extra
            .insert("inbox_state".into(), serde_json::json!("unread"));
        received
            .extra
            .insert("handoff_preview".into(), serde_json::json!("Check GPU 0"));
        received
            .extra
            .insert("message_body".into(), serde_json::json!("Check GPU 0 logs"));
        received
            .extra
            .insert("reply_to_message_id".into(), serde_json::json!("mail_0"));
        received
            .extra
            .insert("source_server_identity".into(), serde_json::json!("srv-a"));
        received
            .extra
            .insert("source_server_name".into(), serde_json::json!("GPU-1"));
        received.extra.insert(
            "attachments".into(),
            serde_json::json!([{ "id": "f1", "filename": "trace.log" }]),
        );

        let mut read_ev = Event {
            seq: 11,
            session_id: "s_tgt".into(),
            event_type: "chat_conversation_message_read".into(),
            ts: "2026-12-09T01:00:05Z".into(),
            message: Some("Agent mail read.".into()),
            delivery_mode: Some("mailbox".into()),
            ..Default::default()
        };
        read_ev
            .extra
            .insert("message_id".into(), serde_json::json!("mail_1"));
        read_ev
            .extra
            .insert("inbox_state".into(), serde_json::json!("read"));

        // Second incoming message that gets deleted -> must be completely suppressed.
        let mut del_recv = Event {
            seq: 12,
            session_id: "s_tgt".into(),
            event_type: "chat_conversation_message_received".into(),
            source_session_id: Some("s_src".into()),
            target_session_id: Some("s_tgt".into()),
            source_title: Some("Alpha".into()),
            delivery_mode: Some("mailbox".into()),
            ..Default::default()
        };
        del_recv
            .extra
            .insert("message_id".into(), serde_json::json!("mail_del"));
        del_recv
            .extra
            .insert("handoff_preview".into(), serde_json::json!("Delete me"));
        let mut del_ev = Event {
            seq: 13,
            session_id: "s_tgt".into(),
            event_type: "chat_conversation_message_deleted".into(),
            delivery_mode: Some("mailbox".into()),
            ..Default::default()
        };
        del_ev
            .extra
            .insert("message_id".into(), serde_json::json!("mail_del"));
        del_ev
            .extra
            .insert("inbox_state".into(), serde_json::json!("deleted"));

        // Exchange event falling back to `exchange_id` + suffix status `_failed`.
        let mut ex_ev = Event {
            seq: 14,
            session_id: "s_tgt".into(),
            event_type: "cross_chat_exchange_failed".into(),
            target_session_id: Some("s_peer".into()),
            target_title: Some("Peer".into()),
            ..Default::default()
        };
        ex_ev
            .extra
            .insert("exchange_id".into(), serde_json::json!("ex_77"));
        ex_ev
            .extra
            .insert("message_body".into(), serde_json::json!("Timed out waiting"));

        // Route audit & handover archive notices.
        let route_created = Event {
            seq: 15,
            session_id: "s_tgt".into(),
            event_type: "agent_handoff_route_created".into(),
            target_title: Some("Worker".into()),
            message: Some("Granted cross-chat route to Worker".into()),
            ..Default::default()
        };
        let route_updated = Event {
            seq: 16,
            session_id: "s_tgt".into(),
            event_type: "agent_handoff_route_updated".into(),
            target_title: Some("Worker".into()),
            ..Default::default()
        };
        let route_deleted = Event {
            seq: 17,
            session_id: "s_tgt".into(),
            event_type: "agent_handoff_route_deleted".into(),
            target_title: Some("Worker".into()),
            ..Default::default()
        };
        let mut archived = Event {
            seq: 18,
            session_id: "s_tgt".into(),
            event_type: "agent_handoff_chat_archived".into(),
            target_title: Some("Worker".into()),
            ..Default::default()
        };
        archived
            .extra
            .insert("handover_and_archive".into(), serde_json::json!(true));

        let tl = project_semantic_timeline(
            &[
                received,
                read_ev,
                del_recv,
                del_ev,
                ex_ev,
                route_created,
                route_updated,
                route_deleted,
                archived,
            ],
            Backend::Claude,
        );

        // Expect: 1 coalesced mail_1 card (mail_del suppressed) + 1 exchange card + 4 SystemNotice rows = 6 rows.
        assert_eq!(tl.rows.len(), 6, "rows: {:?}", tl.rows);
        assert!(matches!(
            &tl.rows[0],
            TimelineRow::CrossChatCard {
                seq: 10,
                direction,
                peer_title,
                status,
                preview,
                handoff_id: Some(hid),
                message_id: Some(mid),
                conversation_id: Some(cid),
                conversation_mode: Some(cmode),
                delivery_mode: Some(dmode),
                inbox_state: Some(istate),
                reply_to_message_id: Some(reply),
                source_server_identity: Some(srv_id),
                source_server_name: Some(srv_name),
                attachments: Some(atts),
                ..
            } if direction == "incoming"
                && peer_title == "Alpha (GPU-1)"
                && status == "read"
                && preview == "Check GPU 0"
                && hid == "mail_1"
                && mid == "mail_1"
                && cid == "pair_1"
                && cmode == "async_route_v1"
                && dmode == "mailbox"
                && istate == "read"
                && reply == "mail_0"
                && srv_id == "srv-a"
                && srv_name == "GPU-1"
                && atts.as_array().map(|a| a.len()) == Some(1)
        ));
        assert!(matches!(
            &tl.rows[1],
            TimelineRow::CrossChatCard {
                seq: 14,
                status,
                preview,
                handoff_id: Some(hid),
                ..
            } if status == "failed" && preview == "Timed out waiting" && hid == "ex_77"
        ));
        for (i, needle) in [
            (2, "Granted cross-chat route to Worker"),
            (3, "Cross-chat route updated for Worker"),
            (4, "Cross-chat route removed for Worker"),
            (5, "Handed over and archived Worker"),
        ] {
            assert!(
                matches!(&tl.rows[i], TimelineRow::SystemNotice { level, message, .. } if level == "info" && message == needle),
                "unexpected notice at {i}: {:?}",
                tl.rows[i]
            );
        }
    }
}
