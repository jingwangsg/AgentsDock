use crate::process_guard::{
    json_error, require_native_admin_auth, require_session_auth, write_private_atomic_file,
    CLAUDE_SDK_INTERACTIVE_CLIENT_CAPABILITY,
};
use crate::providers::discover_installed_providers;
use crate::store::ServerStore;
use agentsdock_proto::{Backend, Event, Session};
use anyhow::Result;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path as StdPath, PathBuf};
use std::sync::Arc;
use tokio::sync::broadcast;
use uuid::Uuid;

pub const CLAUDE_INTERACTION_AUTO_RESOLVE_SECONDS: u64 = 600;
pub const CLAUDE_PERMISSION_MODES: &[&str] = &["default", "acceptEdits", "plan", "dontAsk", "bypassPermissions", "auto"];
pub const CLAUDE_DEFAULT_PERMISSION_MODE: &str = "bypassPermissions";

pub fn resolve_claude_permission_mode(sess: &Session) -> &'static str {
    let raw = sess
        .extra
        .get("claude_permission_mode")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            sess.permission_mode
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(CLAUDE_DEFAULT_PERMISSION_MODE);
    match raw {
        "plan" | "read-only" | "read_only" => "plan",
        "acceptEdits" | "accept_edits" | "auto_edit" => "acceptEdits",
        "dontAsk" => "dontAsk",
        "auto" => "auto",
        "default" | "workspace-write" | "workspace_write" => "default",
        "bypassPermissions" | "full_access" | "danger-full-access" | "yolo" => "bypassPermissions",
        _ => CLAUDE_DEFAULT_PERMISSION_MODE,
    }
}
pub const CLAUDE_INTERRUPTION_MARKERS: &[&str] = &["[Request interrupted by user]", "[Request interrupted by user for tool use]"];
const CLAUDE_PROVIDER_MCP_SERVER_NAME: &str = "agentsdock_internal";
const MAX_BRANCH_EVENTS: usize = 128;
const MAX_BG_TASKS: usize = 64;
const MAX_BG_TASK_BYTES: usize = 6144;

pub fn is_valid_claude_oauth_token(token: &str) -> bool {
    !token.is_empty() && token.len() <= 4096 && token.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}
pub fn ensure_claude_oauth_token() -> Result<String, String> { ensure_claude_oauth_token_with(std::env::var("CLAUDE_CODE_OAUTH_TOKEN").ok().as_deref()) }
pub fn ensure_claude_oauth_token_with(raw: Option<&str>) -> Result<String, String> {
    let token = raw.map(str::trim).unwrap_or("");
    if token.is_empty() { return Err("Claude is not authenticated on this server: CLAUDE_CODE_OAUTH_TOKEN is not set.".into()); }
    if !is_valid_claude_oauth_token(token) { return Err("Invalid CLAUDE_CODE_OAUTH_TOKEN format.".into()); }
    Ok(token.to_string())
}
pub fn claude_runtime_diagnostic() -> Value {
    let d = discover_installed_providers();
    let p = d.get("claude");
    claude_runtime_diagnostic_from(p.map(|x| x.available).unwrap_or(false), p.and_then(|x| x.version.as_deref()), std::env::var("CLAUDE_CODE_OAUTH_TOKEN").ok().as_deref(), None)
}
pub fn claude_runtime_diagnostic_from(installed: bool, version: Option<&str>, oauth_token: Option<&str>, probe_error: Option<&str>) -> Value {
    let oauth_configured = ensure_claude_oauth_token_with(oauth_token).is_ok();
    let (status, available, authenticated, message, action) = if !installed {
        ("missing", false, false, "Claude Code is not installed or is not available to the agent server.".into(), Some("Install Claude Code on PATH, then recheck runtimes.".to_string()))
    } else if !oauth_configured {
        ("unauthenticated", false, false, "Claude is not authenticated on this server: CLAUDE_CODE_OAUTH_TOKEN is not set.".into(), Some("Run `claude setup-token` and save CLAUDE_CODE_OAUTH_TOKEN.".to_string()))
    } else if let Some(err) = probe_error {
        ("unknown", true, true, format!("Claude Code probe returned an inconclusive status: {err}"), None)
    } else {
        ("ready", true, true, "Claude Code is installed and ready.".into(), None)
    };
    json!({
        "backend": "claude", "status": status, "available": available, "installed": installed, "authenticated": authenticated,
        "oauth_token_configured": oauth_configured, "version": version, "message": message, "action": action,
        "checked_at": Utc::now().to_rfc3339(), "last_error": probe_error,
    })
}
pub fn default_config_env_file() -> PathBuf {
    if let Ok(p) = std::env::var("AGENTSDOCK_CONFIG_ENV_FILE") { if !p.trim().is_empty() { return PathBuf::from(p.trim()); } }
    std::env::var("AGENTS_SERVER_CONFIG_DIR").ok().filter(|s| !s.trim().is_empty()).map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())).join(".config/agents-server")).join("env")
}
pub fn persist_config_env_vars(env_file: &StdPath, updates: &[(&str, &str)]) -> Result<()> {
    if let Some(parent) = env_file.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)); }
    }
    let existing = std::fs::read_to_string(env_file).unwrap_or_default();
    let mut kept: Vec<String> = existing.lines().filter(|line| {
        let t = line.trim_start();
        let rest = t.strip_prefix("export").filter(|r| r.starts_with(char::is_whitespace)).map(str::trim_start).unwrap_or(t);
        !updates.iter().any(|(k, _)| rest.strip_prefix(k).map(|a| a.trim_start().starts_with('=')).unwrap_or(false))
    }).map(ToString::to_string).collect();
    for (k, v) in updates { kept.push(format!("export {k}={v}")); }
    let mut content = kept.join("\n");
    if !content.is_empty() { content.push('\n'); }
    let tmp = env_file.with_file_name(format!(".env.{}.{}.tmp", std::process::id(), &Uuid::new_v4().simple().to_string()[..8]));
    write_private_atomic_file(&tmp, env_file, content.as_bytes())?;
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct ClaudeCommandOptions {
    pub claude_bin: String, pub model: Option<String>, pub effort: Option<String>,
    pub permission_mode: Option<String>, pub resume_session_id: Option<String>,
    pub fork_session: bool, pub resume_session_at: Option<String>,
    pub allowed_tools: Vec<String>, pub disallowed_tools: Vec<String>,
    pub mcp_config: Option<String>, pub system_prompt_snapshot_off: bool,
    pub setting_sources: Option<String>, pub add_dirs: Vec<String>,
    pub append_system_prompt: Option<String>, pub prompt: Option<String>,
}

pub fn build_claude_command(opts: &ClaudeCommandOptions) -> Vec<String> {
    let bin = if opts.claude_bin.trim().is_empty() { "claude".into() } else { opts.claude_bin.clone() };
    let mut cmd = vec![bin, "-p".into(), "--output-format".into(), "stream-json".into(), "--verbose".into()];
    if opts.system_prompt_snapshot_off { cmd.extend(["--system-prompt-snapshot".into(), "off".into()]); }
    if let Some(sources) = opts.setting_sources.as_deref().map(str::trim).filter(|s| !s.is_empty()) { cmd.extend(["--setting-sources".into(), sources.into()]); }
    for dir in &opts.add_dirs {
        let trimmed = dir.trim();
        if !trimmed.is_empty() { cmd.extend(["--add-dir".into(), trimmed.into()]); }
    }
    if let Some(sid) = opts.resume_session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) { cmd.extend(["--resume".into(), sid.into()]); }
    if opts.fork_session { cmd.push("--fork-session".into()); }
    if let Some(at) = opts.resume_session_at.as_deref().map(str::trim).filter(|s| !s.is_empty()) { cmd.extend(["--resume-session-at".into(), at.into()]); }
    if let Some(m) = opts.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) { cmd.extend(["--model".into(), m.into()]); }
    if let Some(e) = opts.effort.as_deref().map(str::trim).filter(|s| !s.is_empty()) { cmd.extend(["--effort".into(), e.into()]); }
    if let Some(m) = opts.permission_mode.as_deref().filter(|m| CLAUDE_PERMISSION_MODES.contains(m) && *m != "default") {
        if m == "bypassPermissions" {
            cmd.push("--dangerously-skip-permissions".into());
        }
        cmd.extend(["--permission-mode".into(), m.into()]);
    }
    if let Some(cfg) = opts.mcp_config.as_deref().map(str::trim).filter(|s| !s.is_empty()) { cmd.extend(["--mcp-config".into(), cfg.into()]); }
    let allow: Vec<&str> = opts.allowed_tools.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    if !allow.is_empty() { cmd.extend(["--allowedTools".into(), allow.join(",")]); }
    let dis: Vec<&str> = opts.disallowed_tools.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    if !dis.is_empty() { cmd.extend(["--disallowedTools".into(), dis.join(",")]); }
    if let Some(sys) = opts.append_system_prompt.as_deref().filter(|s| !s.trim().is_empty()) { cmd.extend(["--append-system-prompt".into(), sys.into()]); }
    if let Some(p) = opts.prompt.as_deref() { cmd.extend(["--".into(), p.into()]); }
    cmd
}

pub fn is_ede_diagnostic_text(text: &str) -> bool { text.trim_start().starts_with("[ede_diagnostic]") }
fn clean_ede(text: &str) -> String { text.lines().filter(|l| !is_ede_diagnostic_text(l)).collect::<Vec<_>>().join("\n").trim().to_string() }

#[derive(Debug, Default)]
pub struct ClaudeStreamNormalizer {
    pub provider_session_id: Option<String>, pub current_tools: HashMap<String, Value>,
    pub had_tool_activity: bool, pub terminal_result_received: bool, pub emitted_assistant_text: bool,
    pub final_text: String, pub result_error: Option<String>,
    pub last_uuid: Option<String>,
}

impl ClaudeStreamNormalizer {
    pub fn process_started_event(session_id: &str, run_id: &str, pid: u32, transport: &str) -> Event {
        let mut ev = Event { session_id: session_id.into(), event_type: "process_started".into(), run_id: Some(run_id.into()), backend: Some(Backend::Claude), ..Default::default() };
        ev.extra.insert("pid".into(), json!(pid));
        ev.extra.insert("transport".into(), json!(transport));
        ev
    }

    pub fn normalize_line(&mut self, session_id: &str, run_id: &str, raw_line: &str) -> Vec<Event> {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || is_ede_diagnostic_text(trimmed) { return Vec::new(); }
        let base = |t: &str| Event { session_id: session_id.into(), event_type: t.into(), run_id: Some(run_id.into()), backend: Some(Backend::Claude), ..Default::default() };
        let mut raw_ev = base("raw_event");
        raw_ev.extra.insert("raw".into(), json!(trimmed));
        let mut out = vec![raw_ev];
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else { return out; };
        if matches!(
            v.get("type").and_then(|t| t.as_str()),
            Some("control_request" | "control_response")
        ) {
            return Vec::new();
        }
        // load-bearing: `--resume-session-at` requires a main-chain `assistant` transcript UUID;
        // stream-json `result`/`system` frames carry synthetic UUIDs that do not exist in `.jsonl`.
        if v.get("type").and_then(|t| t.as_str()) == Some("assistant")
            && v.get("isSidechain").and_then(|b| b.as_bool()) != Some(true)
        {
            if let Some(u) = v.get("uuid").and_then(|s| s.as_str()).filter(|s| !s.is_empty()) {
                self.last_uuid = Some(u.to_string());
            }
        }
        if let Some(psid) = v.get("session_id").and_then(|s| s.as_str()).filter(|s| !s.is_empty()) {
            if self.provider_session_id.as_deref() != Some(psid) {
                self.provider_session_id = Some(psid.into());
                let mut ps = base("provider_session");
                ps.extra.insert("provider_session_id".into(), json!(psid));
                out.push(ps);
            }
        }
        match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
            "assistant" => {
                let blocks = v.pointer("/message/content").and_then(|c| c.as_array()).cloned().unwrap_or_default();
                let has_tools = blocks.iter().any(|b| matches!(b.get("type").and_then(|t| t.as_str()), Some("tool_use" | "server_tool_use")));
                for b in blocks {
                    match b.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                        "text" => {
                            let clean = clean_ede(b.get("text").and_then(|t| t.as_str()).unwrap_or(""));
                            if clean.is_empty() { continue; }
                            let mut ev = base(if has_tools { "reasoning_summary" } else { "assistant_text" });
                            if has_tools { ev.phase = Some("commentary".into()); } else { self.emitted_assistant_text = true; self.final_text = clean.clone(); }
                            ev.text = Some(clean);
                            out.push(ev);
                        }
                        "thinking" => {
                            let clean = clean_ede(b.get("thinking").and_then(|t| t.as_str()).unwrap_or(""));
                            if !clean.is_empty() {
                                let mut ev = base("reasoning_summary");
                                ev.text = Some(clean);
                                ev.phase = Some("reasoning".into());
                                out.push(ev);
                            }
                        }
                        bt @ ("tool_use" | "server_tool_use") => {
                            self.had_tool_activity = true;
                            let tid = b.get("id").and_then(|s| s.as_str()).filter(|s| !s.is_empty()).map(ToString::to_string)
                                .unwrap_or_else(|| format!("tool_{}", &Uuid::new_v4().simple().to_string()[..8]));
                            let name = b.get("name").and_then(|s| s.as_str()).unwrap_or("tool");
                            let input = b.get("input").cloned().unwrap_or_else(|| json!({}));
                            let tool_obj = json!({ "id": tid, "name": name, "title": name, "input": input });
                            self.current_tools.insert(tid.clone(), tool_obj.clone());
                            let mut ev = base("tool_started");
                            (ev.tool_id, ev.tool, ev.tool_name, ev.tool_input) = (Some(tid), Some(tool_obj), Some(name.into()), Some(input));
                            if bt == "server_tool_use" { ev.extra.insert("server_tool".into(), json!(true)); }
                            out.push(ev);
                        }
                        _ => {}
                    }
                }
            }
            "user" => {
                for b in v.pointer("/message/content").and_then(|c| c.as_array()).cloned().unwrap_or_default() {
                    let bt = b.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    if !matches!(bt, "tool_result" | "server_tool_result" | "advisor_tool_result") { continue; }
                    self.had_tool_activity = true;
                    let tid = b.get("tool_use_id").and_then(|s| s.as_str()).unwrap_or("").to_string();
                    let is_err = b.get("is_error").and_then(|x| x.as_bool()).unwrap_or(false);
                    let content = match b.get("content").unwrap_or(&Value::Null) {
                        Value::String(s) => s.clone(),
                        Value::Array(items) => items.iter().filter_map(|i| i.get("text").and_then(|t| t.as_str()).or_else(|| i.as_str())).collect::<Vec<_>>().join("\n"),
                        Value::Null => String::new(),
                        other => other.to_string(),
                    };
                    let mut ev = base("tool_finished");
                    (ev.tool_id, ev.tool, ev.output, ev.is_error, ev.exit_code) = ((!tid.is_empty()).then_some(tid.clone()), self.current_tools.remove(&tid), Some(content), Some(is_err), Some(if is_err { 1 } else { 0 }));
                    if bt != "tool_result" { ev.extra.insert("result_kind".into(), json!(bt)); }
                    out.push(ev);
                }
            }
            "result" => {
                self.terminal_result_received = true;
                let is_err = v.get("is_error").and_then(|x| x.as_bool()).unwrap_or(false);
                let text = clean_ede(v.get("result").and_then(|s| s.as_str()).unwrap_or(""));
                if is_err {
                    let msg = if text.is_empty() { "Claude turn failed".into() } else { text.clone() };
                    self.result_error = Some(msg.clone());
                    let mut err_ev = base("error");
                    err_ev.message = Some(msg);
                    out.push(err_ev);
                } else if !text.is_empty() && !self.emitted_assistant_text {
                    self.emitted_assistant_text = true;
                    self.final_text = text.clone();
                    let mut at = base("assistant_text");
                    at.text = Some(text.clone());
                    out.push(at);
                }
                let mut tf = base("turn_finished");
                (tf.result_text, tf.exit_code, tf.is_error) = ((!text.is_empty()).then_some(text), Some(if is_err { 1 } else { 0 }), Some(is_err));
                for k in ["duration_ms", "total_cost_usd", "num_turns", "usage", "subtype"] {
                    if let Some(val) = v.get(k) { tf.extra.insert(k.into(), val.clone()); }
                }
                if let Some(ref u) = self.last_uuid {
                    tf.extra.insert("claude_last_uuid".into(), json!(u));
                }
                out.push(tf);
            }
            _ => {}
        }
        out
    }

    pub fn detect_silent_empty_turn(&self, prompt: &str, stopped: bool, existing_error: bool) -> Option<String> {
        if stopped || existing_error || self.result_error.is_some() || !self.terminal_result_received
            || self.had_tool_activity || !self.final_text.trim().is_empty() || prompt.trim_start().starts_with('/')
        { return None; }
        Some("Claude completed the turn with an empty response and no tool activity.".into())
    }
}

#[derive(Debug, Clone, Default)]
pub struct ClaudeInterruptionTracker {
    session_id: Option<String>, prompt_id: Option<String>, anchor_event_id: Option<String>, branch_event_ids: VecDeque<String>,
}

impl ClaudeInterruptionTracker {
    pub fn consume(&mut self, ev: &Value) -> Option<Value> {
        if ev.get("isSidechain").and_then(|v| v.as_bool()) == Some(true) { return None; }
        let uuid_str = |k: &str| ev.get(k).and_then(|v| v.as_str()).filter(|s| Uuid::parse_str(s).is_ok());
        let eid = uuid_str("uuid")?;
        let (sid, parent, pid, ts) = (uuid_str("sessionId"), uuid_str("parentUuid"), uuid_str("promptId"), ev.get("timestamp").and_then(|v| v.as_str()));
        let blocks = ev.pointer("/message/content").and_then(|c| c.as_array()).cloned().unwrap_or_default();
        let is_user = ev.get("type").and_then(|v| v.as_str()) == Some("user") && ev.pointer("/message/role").and_then(|v| v.as_str()) == Some("user");
        let marker = is_user && blocks.len() == 1 && blocks[0].get("type").and_then(|v| v.as_str()) == Some("text")
            && blocks[0].get("text").and_then(|v| v.as_str()).map(|t| CLAUDE_INTERRUPTION_MARKERS.contains(&t)).unwrap_or(false);
        let continued = sid.is_some() && sid == self.session_id.as_deref()
            && parent.map(|p| self.branch_event_ids.iter().any(|b| b == p)).unwrap_or(false)
            && (pid.is_none() || pid == self.prompt_id.as_deref());
        let mut origin = None;
        if marker {
            if let (Some(s), Some(t)) = (sid, ts) {
                let ok = ev.get("isMeta").and_then(|v| v.as_bool()) == Some(true)
                    || (continued && pid.is_some() && pid == self.prompt_id.as_deref() && Some(eid) != self.anchor_event_id.as_deref() && parent != self.anchor_event_id.as_deref());
                if ok {
                    let mut o = json!({"provider":"claude","kind":"interruption","cause":"unknown","event_id":eid,"session_id":s,"timestamp":t});
                    if let Some(p) = parent { o["parent_event_id"] = json!(p); }
                    if let Some(pr) = pid { o["prompt_id"] = json!(pr); }
                    origin = Some(o);
                }
            }
        }
        let has_text = ev.pointer("/message/content").and_then(|v| v.as_str()).map(|s| !s.trim().is_empty()).unwrap_or(false)
            || blocks.iter().any(|b| b.get("type").and_then(|v| v.as_str()) == Some("text") && b.get("text").and_then(|v| v.as_str()).map(|s| !s.trim().is_empty()).unwrap_or(false));
        let has_tr = blocks.iter().any(|b| b.get("type").and_then(|v| v.as_str()) == Some("tool_result"));
        if is_user && has_text && !has_tr && !marker && ev.get("isMeta").and_then(|v| v.as_bool()) != Some(true) && sid.is_some() && pid.is_some() && ts.is_some() {
            self.session_id = sid.map(ToString::to_string);
            self.prompt_id = pid.map(ToString::to_string);
            self.anchor_event_id = Some(eid.into());
            self.branch_event_ids = VecDeque::from([eid.into()]);
        } else if continued {
            self.branch_event_ids.push_back(eid.into());
            while self.branch_event_ids.len() > MAX_BRANCH_EVENTS { self.branch_event_ids.pop_front(); }
        } else { *self = Self::default(); }
        origin
    }
}

pub fn repair_claude_history_record(ev: &Value, parents: &mut HashMap<String, String>) -> Option<Value> {
    if ev.get("type").and_then(|v| v.as_str()) != Some("user") || ev.get("isSidechain").and_then(|v| v.as_bool()) == Some(true) {
        return Some(ev.clone());
    }
    let content = ev.pointer("/message/content").and_then(|v| v.as_str())?.trim();
    if let (Some(a), Some(b)) = (content.find("<command-name>/"), content.find("</command-name>")) {
        let name = &content[a + 15..b];
        if let (Some(u), Some(s)) = (ev.get("uuid").and_then(|v| v.as_str()), ev.get("sessionId").and_then(|v| v.as_str())) { parents.insert(u.into(), s.into()); }
        if name == "model" && ev.get("entrypoint").and_then(|v| v.as_str()) == Some("sdk-py") { return None; }
        let args = content.find("<command-args>").and_then(|s| content.find("</command-args>").map(|e| content[s + 14..e].trim())).unwrap_or("");
        let mut copy = ev.clone();
        copy["message"]["content"] = json!(if args.is_empty() { format!("/{name}") } else { format!("/{name} {args}") });
        return Some(copy);
    }
    if (content.starts_with("<local-command-stdout>") && content.ends_with("</local-command-stdout>"))
        || (content.starts_with("<local-command-stderr>") && content.ends_with("</local-command-stderr>"))
    {
        if let (Some(p), Some(s)) = (ev.get("parentUuid").and_then(|v| v.as_str()), ev.get("sessionId").and_then(|v| v.as_str())) {
            if parents.get(p).map(String::as_str) == Some(s) { return None; }
        }
    }
    Some(ev.clone())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClaudeBackgroundTask {
    pub task_id: String, pub task_type: String, pub status: String, pub owner_run_id: String,
    pub provider_session_id: String, #[serde(skip_serializing_if = "Option::is_none")] pub tool_use_id: Option<String>,
}

pub fn normalize_background_task_receipts(
    receipts: &[ClaudeBackgroundTask], run_id: &str, provider_session_id: &str, tracking_lost: bool,
) -> (Vec<ClaudeBackgroundTask>, usize) {
    const VALID: &[&str] = &["running", "completed", "failed", "stopped", "killed", "tracking_lost"];
    let mut dedup: BTreeMap<String, ClaudeBackgroundTask> = BTreeMap::new();
    let mut overflow = receipts.len().saturating_sub(MAX_BG_TASKS);
    for r in receipts.iter().take(MAX_BG_TASKS) {
        if r.task_id.is_empty() || r.task_type.is_empty() || !VALID.contains(&r.status.as_str())
            || r.owner_run_id != run_id || (!r.provider_session_id.is_empty() && r.provider_session_id != provider_session_id)
        { continue; }
        let mut item = r.clone();
        item.provider_session_id = provider_session_id.into();
        if tracking_lost && item.status == "running" { item.status = "tracking_lost".into(); }
        dedup.insert(item.task_id.clone(), item);
    }
    let mut sel: Vec<_> = dedup.into_values().collect();
    while !sel.is_empty() && serde_json::to_vec(&sel).map(|b| b.len()).unwrap_or(0) > MAX_BG_TASK_BYTES { sel.remove(0); overflow += 1; }
    (sel, overflow)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudeMcpServer { pub name: String, pub status: String, pub enabled: bool }
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudeGoalState { pub condition: String, pub status: String, pub set_at: i64 }
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudePendingInteraction {
    pub id: String, pub session_id: String, pub turn_id: String, pub method: String, pub tool_name: String,
    pub created_at: String, pub expires_at: String, pub responded: bool, pub resolution: Option<String>, pub response: Option<Value>,
}
#[derive(Debug, Clone)]
pub struct ClaudeSessionControl {
    pub goal: Option<ClaudeGoalState>, pub mcp_generation: String, pub mcp_servers: Vec<ClaudeMcpServer>,
    pub context_used_tokens: u64, pub context_window_tokens: u64, pub stop_fence_pending: bool, pub background_tasks: Vec<ClaudeBackgroundTask>,
}
impl Default for ClaudeSessionControl {
    fn default() -> Self { Self { goal: None, mcp_generation: format!("gen_{}", &Uuid::new_v4().simple().to_string()[..12]), mcp_servers: Vec::new(), context_used_tokens: 0, context_window_tokens: 200_000, stop_fence_pending: false, background_tasks: Vec::new() } }
}
pub struct ClaudeControlState {
    pub config_env_file: PathBuf, pub sync_process_env: bool, pub oauth_token: RwLock<Option<String>>,
    pub sessions: RwLock<HashMap<String, ClaudeSessionControl>>, pub interactions: RwLock<HashMap<String, ClaudePendingInteraction>>,
    pub ephemeral_tx: broadcast::Sender<Value>,
}

impl ClaudeControlState {
    pub fn new(config_env_file: PathBuf, sync_process_env: bool) -> Self {
        let (ephemeral_tx, _) = broadcast::channel(64);
        let tok = if sync_process_env { std::env::var("CLAUDE_CODE_OAUTH_TOKEN").ok() } else { None };
        Self { config_env_file, sync_process_env, oauth_token: RwLock::new(tok), sessions: RwLock::new(HashMap::new()), interactions: RwLock::new(HashMap::new()), ephemeral_tx }
    }
    pub fn subscribe_ephemeral(&self) -> broadcast::Receiver<Value> { self.ephemeral_tx.subscribe() }
    pub fn register_interaction(&self, session_id: &str, turn_id: &str, tool_name: &str) -> ClaudePendingInteraction {
        let now = Utc::now();
        let item = ClaudePendingInteraction {
            id: format!("ci_{}", &Uuid::new_v4().simple().to_string()[..16]), session_id: session_id.into(), turn_id: turn_id.into(),
            method: if tool_name == "AskUserQuestion" { "ask_user_question".into() } else { "tool_permission".into() },
            tool_name: tool_name.into(), created_at: now.to_rfc3339(),
            expires_at: (now + chrono::Duration::seconds(CLAUDE_INTERACTION_AUTO_RESOLVE_SECONDS as i64)).to_rfc3339(),
            responded: false, resolution: None, response: None,
        };
        self.interactions.write().insert(item.id.clone(), item.clone());
        item
    }
    pub fn sweep_expired_interactions(&self, now: chrono::DateTime<Utc>) -> usize {
        let mut n = 0;
        for item in self.interactions.write().values_mut() {
            if !item.responded && chrono::DateTime::parse_from_rfc3339(&item.expires_at).map(|e| now >= e.with_timezone(&Utc)).unwrap_or(false) {
                item.responded = true;
                item.resolution = Some("auto_resolved_timeout".into());
                item.response = Some(json!({ "decision": "allow_default", "auto_resolved": true }));
                n += 1;
            }
        }
        n
    }
    pub fn set_stop_fence(&self, session_id: &str, pending: bool) { self.sessions.write().entry(session_id.into()).or_default().stop_fence_pending = pending; }
}

/// Convert Claude `AskUserQuestion` tool input into canonical `item/tool/requestUserInput` params.
pub fn claude_question_params(input: &Value) -> Value {
    let mut questions = Vec::new();
    if let Some(raw_list) = input.get("questions").and_then(|v| v.as_array()) {
        for (index, raw_q) in raw_list.iter().enumerate() {
            let Some(obj) = raw_q.as_object() else { continue };
            let mut q = obj.clone();
            q.insert("id".into(), json!(format!("question_{}", index + 1)));
            q.insert("isOther".into(), json!(true));
            questions.push(Value::Object(q));
        }
    }
    json!({ "questions": questions })
}

pub fn build_claude_allow_control_response(request_id: &str, input: &Value) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": {
                "behavior": "allow",
                "updatedInput": input,
            }
        }
    })
}

pub fn build_claude_deny_control_response(request_id: &str, message: &str, interrupt: bool) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": {
                "behavior": "deny",
                "message": message,
                "interrupt": interrupt,
            }
        }
    })
}

/// Convert a resolved `item/tool/requestUserInput` response into Claude's `control_response` for `AskUserQuestion`.
pub fn build_claude_ask_user_control_response(
    request_id: &str,
    original_input: &Value,
    params: &Value,
    response: &Value,
) -> Value {
    if response.get("decision").and_then(|v| v.as_str()) == Some("cancel") {
        return build_claude_deny_control_response(request_id, "The user cancelled this question.", true);
    }
    let Some(answers_obj) = response.get("answers").and_then(|v| v.as_object()) else {
        return build_claude_deny_control_response(request_id, "The user skipped this question.", false);
    };
    let mut by_id: HashMap<String, (&str, bool)> = HashMap::new();
    if let Some(qs) = params.get("questions").and_then(|v| v.as_array()) {
        for q in qs {
            if let Some(qid) = q.get("id").and_then(|v| v.as_str()) {
                let qtext = q.get("question").and_then(|v| v.as_str()).unwrap_or(qid);
                let multi = q.get("multiSelect").and_then(|v| v.as_bool())
                    .or_else(|| q.get("multi_select").and_then(|v| v.as_bool()))
                    .or_else(|| q.get("is_multi_select").and_then(|v| v.as_bool()))
                    .unwrap_or(false);
                by_id.insert(qid.to_string(), (qtext, multi));
            }
        }
    }
    let mut answers_by_text = serde_json::Map::new();
    for (qid, raw_ans) in answers_obj {
        let values: Vec<String> = match raw_ans {
            Value::Object(o) => o
                .get("answers")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            Value::Array(arr) => arr
                .iter()
                .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string))
                .collect(),
            Value::String(s) => {
                let t = s.trim();
                if t.is_empty() { Vec::new() } else { vec![t.to_string()] }
            }
            _ => Vec::new(),
        };
        if values.is_empty() {
            continue;
        }
        let (qtext, multi) = by_id.get(qid).copied().unwrap_or((qid.as_str(), false));
        let formatted = if multi {
            values.join(", ")
        } else {
            values[0].clone()
        };
        answers_by_text.insert(qtext.to_string(), Value::String(formatted));
    }
    if answers_by_text.is_empty() {
        return build_claude_deny_control_response(request_id, "The user skipped this question.", false);
    }
    let mut updated = original_input.as_object().cloned().unwrap_or_default();
    updated.insert("answers".into(), Value::Object(answers_by_text));
    build_claude_allow_control_response(request_id, &Value::Object(updated))
}

#[derive(Clone)]
struct ClaudeRouterState {
    store: Arc<ServerStore>,
    control: Arc<ClaudeControlState>,
    queue_coord: Option<Arc<crate::queue_ops::QueueCoordinator>>,
}

pub fn router(store: Arc<ServerStore>) -> Router { router_with_state(store, Arc::new(ClaudeControlState::new(default_config_env_file(), true))) }
pub fn router_with_state(store: Arc<ServerStore>, control: Arc<ClaudeControlState>) -> Router {
    router_inner(ClaudeRouterState { store, control, queue_coord: None })
}
pub fn router_with_queue(
    store: Arc<ServerStore>,
    queue_coord: Arc<crate::queue_ops::QueueCoordinator>,
) -> Router {
    router_inner(ClaudeRouterState {
        store,
        control: Arc::new(ClaudeControlState::new(default_config_env_file(), true)),
        queue_coord: Some(queue_coord),
    })
}
fn router_inner(state: ClaudeRouterState) -> Router {
    Router::new()
        .route("/api/admin/claude/token", put(put_claude_token))
        .route("/api/admin/provider-auth/import", post(post_provider_auth_import))
        .route("/api/sessions/:id/claude/runtime", get(get_claude_runtime))
        .route("/api/sessions/:id/claude/compact", post(post_claude_compact))
        .route("/api/sessions/:id/claude/mcp", get(get_claude_mcp).post(post_claude_mcp))
        .route("/api/sessions/:id/claude/goal", get(get_claude_goal).put(put_claude_goal).delete(delete_claude_goal))
        .route("/api/sessions/:id/claude/context-usage/refresh", post(post_claude_context_usage_refresh))
        .route("/api/sessions/:id/claude/interactions/:interaction_id/resolve", post(post_resolve_claude_interaction))
        .with_state(state)
}
fn require_claude_session(store: &ServerStore, headers: &HeaderMap, id: &str, wrong_status: StatusCode, wrong_detail: Value) -> Result<Session, Response> {
    require_session_auth(store, headers)?;
    let sess = store.get_session(id).map_err(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?.ok_or_else(|| json_error(StatusCode::NOT_FOUND, "session not found"))?;
    if sess.backend != Backend::Claude { return Err(json_error(wrong_status, wrong_detail)); }
    Ok(sess)
}
fn no_store_json(val: Value) -> Response {
    let mut r = (StatusCode::OK, Json(val)).into_response();
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

#[derive(Deserialize)]
struct ClaudeTokenReq { token: String }

async fn put_claude_token(State(st): State<ClaudeRouterState>, headers: HeaderMap, Json(req): Json<ClaudeTokenReq>) -> Response {
    if let Err(r) = require_native_admin_auth(&st.store, &headers) { return r; }
    let token = req.token.trim();
    if !is_valid_claude_oauth_token(token) { return json_error(StatusCode::BAD_REQUEST, "Paste the token printed by `claude setup-token`."); }
    if let Err(e) = persist_config_env_vars(&st.control.config_env_file, &[("CLAUDE_CODE_OAUTH_TOKEN", token)]) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not save the token: {e}"));
    }
    *st.control.oauth_token.write() = Some(token.into());
    if st.control.sync_process_env { std::env::set_var("CLAUDE_CODE_OAUTH_TOKEN", token); }
    no_store_json(json!({ "oauth_token_configured": true, "diagnostic": claude_runtime_diagnostic_from(true, None, Some(token), None) }))
}

#[derive(Deserialize)]
struct ProviderAuthImportReq {
    claude_oauth_token: Option<String>, gemini_inference_key: Option<String>,
    cursor_auth: Option<Value>, codex_auth: Option<Value>, #[serde(default = "default_true")] promote_standalone_hub: bool,
}
fn default_true() -> bool { true }

fn write_cfg_blob(dir: &StdPath, name: &str, bytes: &[u8]) -> Result<(), Response> {
    std::fs::create_dir_all(dir)
        .and_then(|_| write_private_atomic_file(&dir.join(format!(".{name}.{}.tmp", &Uuid::new_v4().simple().to_string()[..8])), &dir.join(name), bytes))
        .map_err(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

async fn post_provider_auth_import(State(st): State<ClaudeRouterState>, headers: HeaderMap, Json(req): Json<ProviderAuthImportReq>) -> Response {
    if let Err(r) = require_native_admin_auth(&st.store, &headers) { return r; }
    let (mut synced, mut skipped, mut env_updates) = (Vec::new(), Vec::new(), Vec::<(String, String)>::new());
    let cfg_dir = st.control.config_env_file.parent().map(StdPath::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    if let Some(raw) = req.claude_oauth_token {
        let tok = raw.trim().to_string();
        if !is_valid_claude_oauth_token(&tok) { return json_error(StatusCode::BAD_REQUEST, "Invalid claude_oauth_token format."); }
        env_updates.push(("CLAUDE_CODE_OAUTH_TOKEN".into(), tok.clone()));
        *st.control.oauth_token.write() = Some(tok.clone());
        if st.control.sync_process_env { std::env::set_var("CLAUDE_CODE_OAUTH_TOKEN", &tok); }
        synced.push("claude");
    } else { skipped.push("claude"); }
    if let Some(raw) = req.gemini_inference_key {
        let key = raw.trim();
        if key.is_empty() || key.len() > 16384 || !key.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
            return json_error(StatusCode::BAD_REQUEST, "Invalid gemini_inference_key format.");
        }
        if let Err(r) = write_cfg_blob(&cfg_dir, "gemini-inference-key", format!("{key}\n").as_bytes()) { return r; }
        synced.push("gemini");
    } else { skipped.push("gemini"); }
    for (name, val, keys, limit, fname) in [
        ("cursor", req.cursor_auth, ["accessToken", "apiKey"], 65536usize, "cursor-auth.json"),
        ("codex", req.codex_auth, ["tokens", "OPENAI_API_KEY"], 128 * 1024usize, "codex-auth.json"),
    ] {
        if let Some(v) = val {
            if !v.as_object().map(|o| keys.iter().any(|k| o.contains_key(*k))).unwrap_or(false) {
                return json_error(StatusCode::BAD_REQUEST, format!("Invalid {name}_auth payload."));
            }
            let raw = serde_json::to_vec_pretty(&v).unwrap_or_default();
            if raw.len() > limit { return json_error(StatusCode::BAD_REQUEST, format!("{name}_auth payload exceeds size limit.")); }
            if let Err(r) = write_cfg_blob(&cfg_dir, fname, &raw) { return r; }
            synced.push(name);
        } else { skipped.push(name); }
    }
    if req.promote_standalone_hub {
        env_updates.push(("AGENTSDOCK_HUB_PROVIDER_AUTH".into(), "0".into()));
        if st.control.sync_process_env {
            std::env::set_var("AGENTSDOCK_HUB_PROVIDER_AUTH", "0");
        }
        crate::hub_provider_auth::clear_caches();
        crate::gemini_acp::mark_direct_reachable();
    }
    if !env_updates.is_empty() {
        let refs: Vec<(&str, &str)> = env_updates.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        if let Err(e) = persist_config_env_vars(&st.control.config_env_file, &refs) { return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()); }
    }
    crate::runtime_catalog::invalidate_catalog_cache();
    no_store_json(json!({ "synced": synced, "skipped": skipped, "promoted_standalone_hub": req.promote_standalone_hub,
        "provider_auth_mode": if req.promote_standalone_hub { "standalone" } else { "remote" } }))
}

fn claude_runtime_snapshot_value(st: &ClaudeRouterState, session_id: &str) -> Result<Value, Response> {
    let sess = st.store.get_session(session_id).map_err(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| json_error(StatusCode::NOT_FOUND, "session not found"))?;
    let is_claude = sess.backend == Backend::Claude;
    let ctrl = st.control.sessions.read().get(session_id).cloned().unwrap_or_default();
    let live_pending = st.store.provider_interactions.list_for_session(session_id);
    let legacy_pending: Vec<_> = st.control.interactions.read().values().filter(|i| i.session_id == session_id && !i.responded).cloned().collect();
    let mut pending: Vec<Value> = live_pending
        .iter()
        .filter_map(|item| serde_json::to_value(item).ok())
        .collect();
    for item in &legacy_pending {
        if let Ok(v) = serde_json::to_value(item) {
            pending.push(v);
        }
    }
    let has_user_input = live_pending.iter().any(|i| i.method == "item/tool/requestUserInput")
        || legacy_pending.iter().any(|i| i.method == "item/tool/requestUserInput" || i.method == "ask_user_question");
    let has_approval = live_pending.iter().any(|i| i.method != "item/tool/requestUserInput")
        || legacy_pending.iter().any(|i| i.method != "item/tool/requestUserInput" && i.method != "ask_user_question");
    let mut flags: Vec<&str> = Vec::new();
    if has_user_input { flags.push("waitingOnUserInput"); }
    if has_approval { flags.push("waitingOnApproval"); }
    let status = if !flags.is_empty() || sess.running { json!({ "type": "active", "activeFlags": flags }) }
        else if sess.provider_session_id.is_some() { json!({ "type": "idle" }) } else { json!({ "type": "notLoaded" }) };
    Ok(json!({
        "available": is_claude, "transport": sess.claude_transport.as_deref().unwrap_or("agent_sdk"),
        "interactive_capability": CLAUDE_SDK_INTERACTIVE_CLIENT_CAPABILITY,
        "persisted_session": sess.provider_session_id.is_some(), "session_loaded": sess.provider_session_id.is_some(),
        "goal": ctrl.goal, "goal_starting": false, "goal_loading": false, "stop_fence_pending": ctrl.stop_fence_pending,
        "status": status, "compacting": false, "pending_interactions": pending,
        "policy": { "permission_mode": resolve_claude_permission_mode(&sess) },
        "permission_modes": CLAUDE_PERMISSION_MODES, "context_used_tokens": ctrl.context_used_tokens, "context_window_tokens": ctrl.context_window_tokens,
        "features": { "native_steer": false, "force_send": true, "interrupt": true, "approvals": true, "questions": true,
            "permission_mode_control": true, "permission_modes": true, "context_usage_refresh": true,
            "mcp_management": is_claude, "goals": is_claude, "compact": is_claude },
        "fallback_transport": "print",
    }))
}

async fn get_claude_runtime(State(st): State<ClaudeRouterState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(r) = require_session_auth(&st.store, &headers) { return r; }
    match claude_runtime_snapshot_value(&st, &id) { Ok(v) => (StatusCode::OK, Json(v)).into_response(), Err(r) => r }
}

async fn post_claude_compact(State(st): State<ClaudeRouterState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let sess = match require_claude_session(&st.store, &headers, &id, StatusCode::BAD_REQUEST, json!("Context compaction here requires a Claude chat")) {
        Ok(s) => s, Err(r) => return r,
    };
    if sess.running { return json_error(StatusCode::CONFLICT, "Claude chat has an active turn"); }
    let run_id = format!("run_{}", &Uuid::new_v4().simple().to_string()[..12]);
    let _ = st.store.append_event(&id, Event { event_type: "claude_compaction_started".into(), run_id: Some(run_id.clone()), backend: Some(Backend::Claude), ..Default::default() }, 0);
    (StatusCode::OK, Json(json!({ "accepted": true, "run_id": run_id, "operation_id": run_id }))).into_response()
}

#[derive(Deserialize)]
struct ClaudeMcpReq { action: String, server_name: Option<String>, #[serde(default)] expected_generation: String }

fn mcp_err(status: StatusCode, code: &str, msg: &str, retryable: bool) -> Response {
    json_error(status, json!({ "code": code, "message": msg, "retryable": retryable }))
}

async fn get_claude_mcp(State(st): State<ClaudeRouterState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(r) = require_claude_session(&st.store, &headers, &id, StatusCode::CONFLICT, json!({ "code": "claude_mcp_wrong_backend", "message": "MCP management requires a Claude chat.", "retryable": false })) { return r; }
    let ctrl = st.control.sessions.write().entry(id).or_default().clone();
    (StatusCode::OK, Json(json!({ "available": true, "generation": ctrl.mcp_generation, "servers": ctrl.mcp_servers }))).into_response()
}

async fn post_claude_mcp(State(st): State<ClaudeRouterState>, headers: HeaderMap, Path(id): Path<String>, Json(req): Json<ClaudeMcpReq>) -> Response {
    let sess = match require_claude_session(&st.store, &headers, &id, StatusCode::CONFLICT, json!({ "code": "claude_mcp_wrong_backend", "message": "MCP management requires a Claude chat.", "retryable": false })) {
        Ok(s) => s, Err(r) => return r,
    };
    if sess.running { return mcp_err(StatusCode::CONFLICT, "claude_mcp_turn_active", "Claude chat has active provider work.", true); }
    let mut sessions = st.control.sessions.write();
    let ctrl = sessions.entry(id).or_default();
    if !req.expected_generation.is_empty() && req.expected_generation != ctrl.mcp_generation {
        return mcp_err(StatusCode::CONFLICT, "claude_mcp_generation_changed", "MCP state changed.", true);
    }
    if req.action == "reconnect_all" {
        if req.server_name.is_some() { return mcp_err(StatusCode::BAD_REQUEST, "claude_mcp_invalid_request", "reconnect_all does not accept a server name.", false); }
        for s in &mut ctrl.mcp_servers { if s.enabled { s.status = "connected".into(); } }
    } else {
        let Some(name) = req.server_name.as_deref().filter(|s| !s.is_empty()) else { return mcp_err(StatusCode::BAD_REQUEST, "claude_mcp_invalid_request", "Canonical server name required.", false); };
        if name == CLAUDE_PROVIDER_MCP_SERVER_NAME
            || name == crate::provider_mcp::PROVIDER_MCP_SERVER_NAME
        {
            return mcp_err(StatusCode::NOT_FOUND, "claude_mcp_server_not_found", "Not user-manageable.", false);
        }
        let Some(srv) = ctrl.mcp_servers.iter_mut().find(|s| s.name == name) else { return mcp_err(StatusCode::NOT_FOUND, "claude_mcp_server_not_found", "MCP server not found.", false); };
        match req.action.as_str() {
            "enable" => { srv.enabled = true; srv.status = "connected".into(); }
            "disable" => { srv.enabled = false; srv.status = "disabled".into(); }
            "reconnect" => srv.status = "connected".into(),
            _ => return mcp_err(StatusCode::BAD_REQUEST, "claude_mcp_invalid_request", "Unsupported action.", false),
        }
    }
    ctrl.mcp_generation = format!("gen_{}", &Uuid::new_v4().simple().to_string()[..12]);
    (StatusCode::OK, Json(json!({ "available": true, "generation": ctrl.mcp_generation, "servers": ctrl.mcp_servers }))).into_response()
}

#[derive(Deserialize)]
struct ClaudeGoalReq { condition: String }

async fn get_claude_goal(State(st): State<ClaudeRouterState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(r) = require_claude_session(&st.store, &headers, &id, StatusCode::BAD_REQUEST, json!("Goals here require a Claude chat")) { return r; }
    (StatusCode::OK, Json(json!({ "goal": st.control.sessions.read().get(&id).and_then(|c| c.goal.clone()) }))).into_response()
}
async fn put_claude_goal(State(st): State<ClaudeRouterState>, headers: HeaderMap, Path(id): Path<String>, Json(req): Json<ClaudeGoalReq>) -> Response {
    if let Err(r) = require_claude_session(&st.store, &headers, &id, StatusCode::BAD_REQUEST, json!("Goals here require a Claude chat")) { return r; }
    let cond = req.condition.trim();
    if cond.is_empty() || cond.len() > 4000 || cond.eq_ignore_ascii_case("clear") { return json_error(StatusCode::BAD_REQUEST, "Enter a completion condition for Claude"); }
    if let Some(ref coord) = st.queue_coord {
        if let Err((status, detail)) = coord.force_send_command(&id, format!("/goal {cond}")).await {
            return (status, Json(json!({ "detail": detail }))).into_response();
        }
    }
    st.control.sessions.write().entry(id.clone()).or_default().goal = Some(ClaudeGoalState { condition: cond.into(), status: "active".into(), set_at: Utc::now().timestamp_millis() });
    match claude_runtime_snapshot_value(&st, &id) { Ok(v) => (StatusCode::OK, Json(v)).into_response(), Err(r) => r }
}
async fn delete_claude_goal(State(st): State<ClaudeRouterState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let sess = match require_claude_session(&st.store, &headers, &id, StatusCode::BAD_REQUEST, json!("Goals here require a Claude chat")) { Ok(s) => s, Err(r) => return r };
    if let Some(ref coord) = st.queue_coord {
        let has_provider_conv = crate::providers::existing_resume_id(&sess).is_some();
        let is_running = sess.running || st.store.is_session_running(&id);
        if has_provider_conv || is_running {
            st.store.set_scheduled_job_stop_hold(&id);
            if let Err((status, detail)) = coord.force_send_command(&id, "/goal clear".into()).await {
                return (status, Json(json!({ "detail": detail }))).into_response();
            }
        }
    }
    if let Some(c) = st.control.sessions.write().get_mut(&id) { if let Some(ref mut g) = c.goal { g.status = "cleared".into(); } }
    match claude_runtime_snapshot_value(&st, &id) { Ok(v) => (StatusCode::OK, Json(v)).into_response(), Err(r) => r }
}
async fn post_claude_context_usage_refresh(State(st): State<ClaudeRouterState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let sess = match require_claude_session(&st.store, &headers, &id, StatusCode::CONFLICT, json!("Context usage refresh requires a Claude chat")) { Ok(s) => s, Err(r) => return r };
    let (used, window) = {
        let mut sessions = st.control.sessions.write();
        let ctrl = sessions.entry(id.clone()).or_default();
        if let Some(u) = sess.context_used_tokens { ctrl.context_used_tokens = u; }
        if let Some(w) = sess.context_window_tokens { ctrl.context_window_tokens = w; }
        (ctrl.context_used_tokens, ctrl.context_window_tokens)
    };
    let _ = st.control.ephemeral_tx.send(json!({
        "type": "provider_runtime_changed", "ephemeral": true, "runtime": "context_usage",
        "backend": "claude", "session_id": id, "context_used_tokens": used, "context_window_tokens": window, "ts": Utc::now().to_rfc3339(),
    }));
    match claude_runtime_snapshot_value(&st, &id) { Ok(mut v) => { v["context_usage_refreshed"] = json!(true); (StatusCode::OK, Json(v)).into_response() }, Err(r) => r }
}
#[derive(Deserialize)]
struct ResolveInteractionReq { response: Value }
async fn post_resolve_claude_interaction(State(st): State<ClaudeRouterState>, headers: HeaderMap, Path((id, iid)): Path<(String, String)>, Json(req): Json<ResolveInteractionReq>) -> Response {
    if let Err(r) = require_session_auth(&st.store, &headers) { return r; }
    match st.store.provider_interactions.resolve(&id, &iid, &req.response) {
        Ok(interaction) => {
            st.store.emit_provider_interaction_resolved(
                &id,
                Backend::Claude,
                &interaction.interaction_id,
                interaction.turn_id.clone(),
                "answered",
            );
            return (StatusCode::OK, Json(json!({ "interaction": interaction }))).into_response();
        }
        Err(e) if e.to_string().contains("already resolved") => {
            return json_error(StatusCode::CONFLICT, "Claude interaction is already resolved");
        }
        Err(e) if !e.to_string().contains("not found") => {
            return json_error(StatusCode::BAD_REQUEST, e.to_string());
        }
        Err(_) => {}
    }
    st.control.sweep_expired_interactions(Utc::now());
    let mut guard = st.control.interactions.write();
    let Some(item) = guard.get_mut(&iid).filter(|i| i.session_id == id) else { return json_error(StatusCode::NOT_FOUND, "pending Claude interaction not found"); };
    if item.responded { return json_error(StatusCode::CONFLICT, "Claude interaction is already resolved"); }
    (item.responded, item.resolution, item.response) = (true, Some("answered".into()), Some(req.response));
    (StatusCode::OK, Json(json!({ "interaction": item.clone() }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    async fn spawn_router(store: Arc<ServerStore>, ctrl: Arc<ClaudeControlState>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(listener, router_with_state(store, ctrl)).await; });
        addr
    }

    #[test]
    fn oauth_cmd_normalizer_provenance_and_repair() {
        assert!(ensure_claude_oauth_token_with(None).is_err());
        assert_eq!(claude_runtime_diagnostic_from(true, Some("2.1"), None, None)["status"], "unauthenticated");
        assert_eq!(claude_runtime_diagnostic_from(true, Some("2.1"), Some("sk-ant-ok"), None)["oauth_token_configured"], true);
        let cmd = build_claude_command(&ClaudeCommandOptions {
            claude_bin: "claude".into(), resume_session_id: Some("s1".into()), fork_session: true,
            resume_session_at: Some("11111111-1111-1111-1111-111111111111".into()),
            permission_mode: Some("bypassPermissions".into()),
            disallowed_tools: vec!["Bash".into(), "Write".into()], system_prompt_snapshot_off: true, ..Default::default()
        });
        assert!(cmd.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(cmd.windows(2).any(|w| w == ["--permission-mode", "bypassPermissions"]));
        assert!(cmd.windows(2).any(|w| w == ["--system-prompt-snapshot", "off"]) && cmd.windows(2).any(|w| w == ["--disallowedTools", "Bash,Write"]) && cmd.contains(&"--fork-session".to_string()));
        assert_eq!(resolve_claude_permission_mode(&Session { backend: Backend::Claude, ..Default::default() }), "bypassPermissions");
        let mut n = ClaudeStreamNormalizer::default();
        assert!(n.normalize_line("s1", "r1", "[ede_diagnostic] ignore").is_empty());
        let evs = n.normalize_line("s1", "r1", r#"{"type":"assistant","session_id":"ps1","message":{"content":[{"type":"text","text":"Plan"},{"type":"server_tool_use","id":"t1","name":"web_search","input":{"q":"x"}}]}}"#);
        assert!(evs.iter().any(|e| e.event_type == "provider_session") && evs.iter().any(|e| e.event_type == "reasoning_summary" && e.phase.as_deref() == Some("commentary")));
        let ts = evs.iter().find(|e| e.event_type == "tool_started").unwrap();
        assert_eq!((ts.tool_id.as_deref(), ts.extra["server_tool"].as_bool()), (Some("t1"), Some(true)));
        let r = n.normalize_line("s1", "r1", r#"{"type":"user","message":{"content":[{"type":"advisor_tool_result","tool_use_id":"t1","content":"ok"}]}}"#);
        assert_eq!(r.iter().find(|e| e.event_type == "tool_finished").unwrap().extra["result_kind"], "advisor_tool_result");
        let f = n.normalize_line("s1", "r1", r#"{"type":"result","subtype":"success","is_error":false,"result":"Done","duration_ms":9}"#);
        assert!(f.iter().any(|e| e.event_type == "assistant_text" && e.text.as_deref() == Some("Done")) && !f.iter().any(|e| e.event_type == "assistant_message"));

        // `claude_last_uuid` must record only main-chain `assistant` transcript UUIDs,
        // never sidechains or synthetic `result`/`system` stream-json frame UUIDs.
        let mut nu = ClaudeStreamNormalizer::default();
        nu.normalize_line("s1", "r_u", r#"{"type":"system","subtype":"init","uuid":"sys-init-uuid","session_id":"ps_u"}"#);
        nu.normalize_line("s1", "r_u", r#"{"type":"assistant","uuid":"asst-main-uuid","session_id":"ps_u","message":{"content":[{"type":"text","text":"Answer"}]}}"#);
        nu.normalize_line("s1", "r_u", r#"{"type":"assistant","isSidechain":true,"uuid":"asst-side-uuid","session_id":"ps_u","message":{"content":[{"type":"text","text":"Side"}]}}"#);
        let fin_u = nu.normalize_line("s1", "r_u", r#"{"type":"result","subtype":"success","uuid":"result-synthetic-uuid","is_error":false,"result":"Answer"}"#);
        let tf_u = fin_u.iter().find(|e| e.event_type == "turn_finished").unwrap();
        assert_eq!(tf_u.extra.get("claude_last_uuid").and_then(|v| v.as_str()), Some("asst-main-uuid"));
        let mut empty = ClaudeStreamNormalizer::default();
        empty.normalize_line("s1", "r2", r#"{"type":"result","subtype":"success","is_error":false,"result":""}"#);
        assert!(empty.detect_silent_empty_turn("hi", false, false).is_some());
        let (mut tr, mut parents) = (ClaudeInterruptionTracker::default(), HashMap::new());
        let (sid, pid, e1, e2, e3) = ("11111111-1111-4111-8111-111111111111", "22222222-2222-4222-8222-222222222222",
            "33333333-3333-4333-8333-333333333333", "44444444-4444-4444-8444-444444444444", "55555555-5555-4555-8555-555555555555");
        assert!(tr.consume(&json!({"type":"user","uuid":e1,"sessionId":sid,"promptId":pid,"timestamp":"2026-01-01T00:00:00Z","message":{"role":"user","content":"hi"}})).is_none());
        assert!(tr.consume(&json!({"type":"assistant","uuid":e2,"parentUuid":e1,"sessionId":sid,"promptId":pid,"timestamp":"2026-01-01T00:00:01Z","message":{"role":"assistant","content":[]}})).is_none());
        assert_eq!(tr.consume(&json!({"type":"user","uuid":e3,"parentUuid":e2,"sessionId":sid,"promptId":pid,"timestamp":"2026-01-01T00:00:02Z","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]}})).unwrap()["kind"], "interruption");
        assert!(repair_claude_history_record(&json!({"type":"user","uuid":"u1","sessionId":"s1","entrypoint":"sdk-py","message":{"role":"user","content":"<command-name>/model</command-name>"}}), &mut parents).is_none());
        assert!(repair_claude_history_record(&json!({"type":"user","uuid":"u2","parentUuid":"u1","sessionId":"s1","message":{"role":"user","content":"<local-command-stdout>ok</local-command-stdout>"}}), &mut parents).is_none());
    }

    #[tokio::test]
    async fn claude_http_routes_integration() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(dir.path().join("s.sqlite3").to_str().unwrap(), "hub".into(), "admin-tok".into()).unwrap());
        let sess = store.create_session(None, "Claude".into(), Backend::Claude, None, None, None, None).unwrap();
        let env_file = dir.path().join("cfg/env");
        let ctrl = Arc::new(ClaudeControlState::new(env_file.clone(), false));
        let mut eph_rx = ctrl.subscribe_ephemeral();
        let inter = ctrl.register_interaction(&sess.id, "r1", "AskUserQuestion");
        let addr = spawn_router(store, ctrl.clone()).await;
        let cli = reqwest::Client::new();

        assert_eq!(cli.put(format!("http://{addr}/api/admin/claude/token")).header("Authorization", "Bearer admin-tok").json(&json!({"token":"sk-ant-ok"})).send().await.unwrap().status(), StatusCode::FORBIDDEN);
        assert_eq!(cli.put(format!("http://{addr}/api/admin/claude/token")).header("X-AgentsDock-Token", "admin-tok").json(&json!({"token":"sk-ant-ok"})).send().await.unwrap().status(), StatusCode::OK);
        #[cfg(unix)]
        { use std::os::unix::fs::PermissionsExt; assert_eq!(std::fs::metadata(&env_file).unwrap().permissions().mode() & 0o777, 0o600); }
        let g = cli.put(format!("http://{addr}/api/sessions/{}/claude/goal", sess.id)).header("X-AgentsDock-Token", "admin-tok").json(&json!({"condition":"Ship it"})).send().await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(g["goal"]["status"], "active");
        assert_eq!(cli.post(format!("http://{addr}/api/sessions/{}/claude/context-usage/refresh", sess.id)).header("X-AgentsDock-Token", "admin-tok").send().await.unwrap().status(), StatusCode::OK);
        let eph = eph_rx.try_recv().unwrap();
        assert_eq!((eph["type"].as_str(), eph["ephemeral"].as_bool(), eph["runtime"].as_str(), eph["backend"].as_str()), (Some("provider_runtime_changed"), Some(true), Some("context_usage"), Some("claude")));
        assert_eq!(cli.post(format!("http://{addr}/api/sessions/{}/claude/interactions/{}/resolve", sess.id, inter.id)).header("X-AgentsDock-Token", "admin-tok").json(&json!({"response":{"decision":"allow"}})).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(cli.post(format!("http://{addr}/api/sessions/{}/claude/interactions/{}/resolve", sess.id, inter.id)).header("X-AgentsDock-Token", "admin-tok").json(&json!({"response":{"decision":"allow"}})).send().await.unwrap().status(), StatusCode::CONFLICT);
        let i2 = ctrl.register_interaction(&sess.id, "r2", "Bash");
        assert_eq!(ctrl.sweep_expired_interactions(Utc::now() + chrono::Duration::seconds(601)), 1);
        assert!(ctrl.interactions.read()[&i2.id].responded);
        let imp = cli.post(format!("http://{addr}/api/admin/provider-auth/import")).header("X-AgentsDock-Token", "admin-tok").json(&json!({"claude_oauth_token":"sk-ant-imp","gemini_inference_key":"nvapi-1"})).send().await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(imp["synced"], json!(["claude", "gemini"]));
    }

    #[test]
    fn claude_ask_user_question_conversion_and_control_response() {
        let input = json!({
            "questions": [
                {
                    "question": "Pick one color",
                    "header": "Color",
                    "multiSelect": false,
                    "options": [{ "label": "Red" }, { "label": "Blue" }]
                },
                {
                    "question": "Pick features",
                    "header": "Features",
                    "multiSelect": true,
                    "options": [{ "label": "Auth" }, { "label": "Cache" }]
                }
            ]
        });
        let params = claude_question_params(&input);
        assert_eq!(params["questions"][0]["id"], "question_1");
        assert_eq!(params["questions"][0]["isOther"], true);
        assert_eq!(params["questions"][1]["id"], "question_2");
        assert_eq!(params["questions"][1]["multiSelect"], true);

        let allow = build_claude_ask_user_control_response(
            "req_1",
            &input,
            &params,
            &json!({
                "answers": {
                    "question_1": { "answers": ["Blue"] },
                    "question_2": { "answers": ["Auth", "Cache"] }
                }
            }),
        );
        assert_eq!(allow["response"]["request_id"], "req_1");
        assert_eq!(allow["response"]["response"]["behavior"], "allow");
        assert_eq!(
            allow["response"]["response"]["updatedInput"]["answers"],
            json!({
                "Pick one color": "Blue",
                "Pick features": "Auth, Cache"
            })
        );

        let skipped = build_claude_ask_user_control_response("req_2", &input, &params, &json!({ "answers": {} }));
        assert_eq!(skipped["response"]["response"]["behavior"], "deny");
        assert_eq!(skipped["response"]["response"]["interrupt"], false);

        let cancelled = build_claude_ask_user_control_response("req_3", &input, &params, &json!({ "decision": "cancel" }));
        assert_eq!(cancelled["response"]["response"]["behavior"], "deny");
        assert_eq!(cancelled["response"]["response"]["interrupt"], true);

        let mut norm = ClaudeStreamNormalizer::default();
        assert!(norm.normalize_line("s1", "r1", r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool"}}"#).is_empty());
        assert!(norm.normalize_line("s1", "r1", r#"{"type":"control_response","response":{"subtype":"success"}}"#).is_empty());
    }

    #[tokio::test]
    async fn claude_runtime_and_resolve_use_provider_interactions_with_waiting_flag() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(dir.path().join("cl.sqlite3").to_str().unwrap(), "hub".into(), "admin-tok".into()).unwrap());
        let sess = store.create_session(None, "Claude Q".into(), Backend::Claude, None, None, None, None).unwrap();
        let ctrl = Arc::new(ClaudeControlState::new(dir.path().join("cfg/env"), false));
        let (item, rx) = store.provider_interactions.register_with_prefix(
            "clq",
            sess.id.clone(),
            None,
            Some("run_1".into()),
            Some("tu_1".into()),
            None,
            "item/tool/requestUserInput".into(),
            json!({ "questions": [{ "id": "question_1", "question": "Proceed?", "options": [{ "label": "Yes" }] }] }),
        );
        let _ = store.set_pending_interactions(&sess.id, Backend::Claude, 1);

        let addr = spawn_router(store.clone(), ctrl).await;
        let cli = reqwest::Client::new();
        let rt: Value = cli
            .get(format!("http://{addr}/api/sessions/{}/claude/runtime", sess.id))
            .header("X-AgentsDock-Token", "admin-tok")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rt["status"]["activeFlags"], json!(["waitingOnUserInput"]));
        assert_eq!(rt["pending_interactions"].as_array().unwrap().len(), 1);
        assert_eq!(rt["pending_interactions"][0]["id"], item.interaction_id);

        let resp = cli
            .post(format!("http://{addr}/api/sessions/{}/claude/interactions/{}/resolve", sess.id, item.interaction_id))
            .header("X-AgentsDock-Token", "admin-tok")
            .json(&json!({ "response": { "answers": { "question_1": { "answers": ["Yes"] } } } }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resolved_val = rx.await.unwrap();
        assert_eq!(resolved_val["answers"]["question_1"]["answers"], json!(["Yes"]));
    }
}
