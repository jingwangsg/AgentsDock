use agentsdock_proto::{Backend, BlobRef, Event, Session};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};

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
    if ev.metadata_only || ev.mailbox_wake_id.is_some() {
        return true;
    }
    if ev.provider_generated && ev.event_type == "user_message" {
        return true;
    }
    if matches!(
        ev.provider_runtime_context.as_deref(),
        Some("subagent_notification" | "provider_notice")
    ) {
        return true;
    }
    false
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

    // Track active streaming assistant delta accumulator per run so multiple token deltas
    // coalesce into a single assistant row without losing chronological order.
    let mut open_assistant_idx: Option<(Option<String>, usize)> = None;

    for ev in events {
        latest_seq = latest_seq.max(ev.seq);

        if is_internal_hidden_event(ev) {
            continue;
        }

        let effective_backend = ev.backend.unwrap_or(session_backend);
        if let Some(ref rid) = ev.run_id {
            let entry = runs_map.entry(rid.clone()).or_insert_with(|| SemanticRun {
                run_id: rid.clone(),
                start_seq: ev.seq,
                end_seq: ev.seq,
                backend: Some(effective_backend),
                active: true,
                interrupted: false,
                tool_count: 0,
                reasoning_count: 0,
            });
            entry.end_seq = entry.end_seq.max(ev.seq);
        }

        // Subagent attribution tracking (preserves interrupted subagents across reload).
        if let Some(ref sub_id) = ev.subagent_id {
            let sub = subagent_map
                .entry(sub_id.clone())
                .or_insert_with(|| SubagentProjection {
                    subagent_id: sub_id.clone(),
                    status: "running".into(),
                    step_count: 0,
                    last_seq: ev.seq,
                    latest_text: String::new(),
                });
            sub.step_count += 1;
            sub.last_seq = ev.seq;
            if let Some(t) = ev.text.as_deref().or(ev.message.as_deref()) {
                if !t.is_empty() {
                    sub.latest_text = t.chars().take(240).collect();
                }
            }
            if ev.event_type == "subagent_finished" {
                sub.status = "completed".into();
            } else if ev.event_type == "subagent_interrupted" {
                sub.status = "interrupted".into();
            }
            continue;
        }

        match ev.event_type.as_str() {
            "turn_started" | "user_message" => {
                open_assistant_idx = None;
                if ev.event_type == "turn_started" {
                    if let Some(ref rid) = ev.run_id {
                        active_run_id = Some(rid.clone());
                    }
                }
                if let Some(ref prompt) = ev.prompt {
                    if !prompt.is_empty() {
                        rows.push(TimelineRow::UserMessage {
                            seq: ev.seq,
                            ts: ev.ts.clone(),
                            text: prompt.clone(),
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

            "assistant_delta" => {
                let delta = ev.text.as_deref().unwrap_or("");
                if delta.is_empty() {
                    continue;
                }
                if let Some((ref cur_run, idx)) = open_assistant_idx {
                    if *cur_run == ev.run_id {
                        if let Some(TimelineRow::AssistantMessage { text, seq, .. }) =
                            rows.get_mut(idx)
                        {
                            text.push_str(delta);
                            *seq = ev.seq;
                            continue;
                        }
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
                open_assistant_idx = Some((ev.run_id.clone(), idx));
            }

            "assistant_message" | "result" => {
                let final_text = ev
                    .text
                    .as_deref()
                    .or(ev.result_text.as_deref())
                    .unwrap_or("");
                if final_text.is_empty() {
                    continue;
                }
                if let Some((ref cur_run, idx)) = open_assistant_idx {
                    if *cur_run == ev.run_id {
                        if let Some(TimelineRow::AssistantMessage {
                            text,
                            partial,
                            seq,
                            ..
                        }) = rows.get_mut(idx)
                        {
                            *text = final_text.to_string();
                            *partial = ev.partial;
                            *seq = ev.seq;
                            open_assistant_idx = None;
                            continue;
                        }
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
            // - Codex uses `reasoning_after_seq` to anchor commentary/summary at first streamed section.
            // - Claude/Cursor/Gemini preserve chronological thinking trace & retain partial traces on interrupt.
            "reasoning" | "thinking" | "reasoning_summary" | "reasoning_summary_stream" => {
                open_assistant_idx = None;
                let body = ev
                    .text
                    .as_deref()
                    .or(ev.message.as_deref())
                    .unwrap_or("")
                    .to_string();
                if body.trim().is_empty() {
                    continue;
                }
                if let Some(ref rid) = ev.run_id {
                    if let Some(run) = runs_map.get_mut(rid) {
                        run.reasoning_count += 1;
                    }
                }
                let placement_seq = if effective_backend == Backend::Codex {
                    ev.reasoning_after_seq.unwrap_or(ev.seq)
                } else {
                    ev.seq
                };
                let summary_line = body
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("Thinking")
                    .chars()
                    .take(96)
                    .collect();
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
            }

            "tool_use" | "tool_call" => {
                open_assistant_idx = None;
                if let Some(ref rid) = ev.run_id {
                    if let Some(run) = runs_map.get_mut(rid) {
                        run.tool_count += 1;
                    }
                }
                let input_preview = format_tool_input_preview(
                    ev.tool_name.as_deref().unwrap_or("tool"),
                    ev.tool_input.as_ref(),
                );
                rows.push(TimelineRow::ToolActivity {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    run_id: ev.run_id.clone(),
                    tool_name: ev.tool_name.clone().unwrap_or_else(|| "tool".into()),
                    input_preview,
                    output_preview: None,
                    output_blob: ev.output_blob.clone(),
                    status: "running".into(),
                });
            }

            "tool_result" => {
                open_assistant_idx = None;
                let preview = ev.output.clone().or_else(|| {
                    ev.output_blob
                        .as_ref()
                        .map(|b| format!("{}\n... [{} bytes, click to expand] ...\n{}", b.head_preview, b.byte_size, b.tail_preview))
                });
                // Attach result to most recent matching running ToolActivity if present
                let mut attached = false;
                for row in rows.iter_mut().rev() {
                    if let TimelineRow::ToolActivity {
                        status,
                        output_preview,
                        output_blob,
                        ..
                    } = row
                    {
                        if status == "running" {
                            *status = "completed".into();
                            *output_preview = preview.clone();
                            *output_blob = ev.output_blob.clone();
                            attached = true;
                            break;
                        }
                    }
                }
                if !attached {
                    let tool_name = ev.tool_name.clone().unwrap_or_else(|| "tool".into());
                    let input_preview = format_tool_input_preview(&tool_name, ev.tool_input.as_ref());
                    rows.push(TimelineRow::ToolActivity {
                        seq: ev.seq,
                        ts: ev.ts.clone(),
                        run_id: ev.run_id.clone(),
                        tool_name,
                        input_preview,
                        output_preview: preview,
                        output_blob: ev.output_blob.clone(),
                        status: "completed".into(),
                    });
                }
            }

            "cross_chat_handoff" | "cross_chat_mail" | "cross_chat_exchange" | "cross_chat_outgoing" | "cross_chat_incoming" => {
                open_assistant_idx = None;
                let incoming = ev.event_type == "cross_chat_incoming"
                    || ev.target_session_id.as_deref() == Some(ev.session_id.as_str());
                rows.push(TimelineRow::CrossChatCard {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    direction: if incoming { "incoming" } else { "outgoing" }.into(),
                    peer_session_id: if incoming {
                        ev.source_session_id.clone().unwrap_or_default()
                    } else {
                        ev.target_session_id.clone().unwrap_or_default()
                    },
                    peer_title: if incoming {
                        ev.source_title.clone().unwrap_or_else(|| "Peer chat".into())
                    } else {
                        ev.target_title.clone().unwrap_or_else(|| "Peer chat".into())
                    },
                    status: ev
                        .handoff_status
                        .clone()
                        .unwrap_or_else(|| "delivered".into()),
                    preview: ev
                        .text
                        .clone()
                        .or_else(|| ev.message.clone())
                        .unwrap_or_default(),
                    handoff_id: ev.handoff_id.clone(),
                });
            }

            "turn_finished" | "turn_stopped" | "turn_interrupted" => {
                open_assistant_idx = None;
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
                if stopped {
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

            "emergency_alert" => {
                rows.push(TimelineRow::SystemNotice {
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    level: "emergency".into(),
                    message: ev
                        .message
                        .clone()
                        .unwrap_or_else(|| "Emergency alert raised".into()),
                });
            }

            "history_rewound" => {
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

            "error" => {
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

    // Reorder Codex reasoning traces to their authoritative `placement_seq` if specified
    // while keeping relative ledger stability.
    rows.sort_by_key(|r| match r {
        TimelineRow::ReasoningTrace { placement_seq, seq, .. } => (*placement_seq, *seq),
        TimelineRow::UserMessage { seq, .. }
        | TimelineRow::AssistantMessage { seq, .. }
        | TimelineRow::ToolActivity { seq, .. }
        | TimelineRow::CrossChatCard { seq, .. }
        | TimelineRow::SystemNotice { seq, .. } => (*seq, *seq),
        TimelineRow::SubagentSummaryRow { first_seq, last_seq, .. } => (*first_seq, *last_seq),
    });

    let subagents: Vec<SubagentProjection> = subagent_map.into_values().collect();
    for sub in &subagents {
        rows.push(TimelineRow::SubagentSummaryRow {
            subagent_id: sub.subagent_id.clone(),
            first_seq: sub.last_seq,
            last_seq: sub.last_seq,
            status: sub.status.clone(),
            step_count: sub.step_count,
            latest_text: sub.latest_text.clone(),
        });
    }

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
}
