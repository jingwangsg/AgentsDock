use crate::process_guard::{build_scrubbed_env, json_error, require_session_auth};
use crate::store::ServerStore;
use agentsdock_proto::{Backend, Event, Session};
use anyhow::{anyhow, bail, Result};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::RwLock;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path as StdPath, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

pub const CURSOR_PERMISSION_MODES: &[&str] = &["default", "full_access", "plan"];
pub const CURSOR_DEFAULT_PERMISSION_MODE: &str = "full_access";
pub const CURSOR_PLUGIN_GIT_SSH_COMMAND: &str = "ssh -o ConnectTimeout=8 -o ConnectionAttempts=1";
pub const CURSOR_PLUGIN_GIT_HTTP_LOW_SPEED_LIMIT: u32 = 1000;
pub const CURSOR_PLUGIN_GIT_HTTP_LOW_SPEED_TIME_SECONDS: u32 = 20;
pub const CURSOR_DEFAULT_STARTUP_TIMEOUT_SECONDS: u64 = 120;
pub const CURSOR_DEFAULT_IDLE_WARN_SECONDS: u64 = 300;
pub const CURSOR_DEFAULT_IDLE_TIMEOUT_SECONDS: u64 = 900;

pub fn cursor_approval_request_text(value: &str) -> bool {
    // Unknown stream events may contain arbitrary file contents or command output.
    let kind;
    let value = if value.trim_start().starts_with(['{', '[']) {
        let Ok(event) = serde_json::from_str::<Value>(value) else { return false };
        kind = format!("{} {}", event["type"].as_str().unwrap_or_default(), event["subtype"].as_str().unwrap_or_default());
        &kind
    } else {
        value
    };
    let mut compact = String::with_capacity(value.len());
    let mut prev_space = true;
    for ch in value.chars() {
        if ch.is_ascii_alphabetic() {
            compact.push(ch.to_ascii_lowercase());
            prev_space = false;
        } else if !prev_space {
            compact.push(' ');
            prev_space = true;
        }
    }
    [
        "request approval",
        "approval request",
        "approval required",
        "waiting for approval",
        "permission request",
        "requires confirmation",
        "approve this command",
    ]
    .iter()
    .any(|m| compact.contains(m))
}

pub fn cursor_retriable_stream_error(value: &str) -> Option<&'static str> {
    // Structured errors are handled by the normalizer. Opaque IDs often contain "429".
    if value.trim_start().starts_with(['{', '[']) { return None; }
    let lower = value.to_ascii_lowercase();
    if lower.contains("http/2 stream closed") || lower.contains("error code cancel") || lower.contains("retriableerror") {
        return Some("HTTP/2 stream cancellation");
    }
    if lower.contains("resource_exhausted") || lower.contains("rate limit")
        || lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| word == "429") {
        return Some("provider capacity limit");
    }
    if lower.contains("econnreset") || lower.contains("etimedout") || lower.contains("goaway") {
        return Some("transient connection reset");
    }
    None
}

const SUCCESS_OUTCOMES: &[&str] = &["success", "complete", "registered", "startSuccess", "saveSuccess", "discardSuccess"];
const STATUS_OUTCOMES: &[&str] = &["approved", "async", "stillRunning"];
const FAILURE_OUTCOMES: &[&str] = &[
    "failure", "error", "timeout", "spawnError", "permissionDenied", "readPermissionDenied",
    "writePermissionDenied", "fileNotFound", "invalidFile", "notFile", "fileBusy", "noSpace",
    "sandboxUnsupported", "notFound", "serverNotFound", "toolNotFound",
];

const CURSOR_SHELL_STAND_IN_BODY: &str = r#"restore='[[ -z ${__agentsdock_home-} ]] || HOME=$__agentsdock_home
__agentsdock_path=${__agentsdock_path-}:
while [[ -n $__agentsdock_path ]]; do
  __agentsdock_entry=${__agentsdock_path%%:*}
  __agentsdock_path=${__agentsdock_path#*:}
  [[ -z $__agentsdock_entry || :${PATH-}: == *":${__agentsdock_entry}:"* ]] || PATH=${PATH:+${PATH}:}$__agentsdock_entry
done
builtin export HOME PATH
builtin unset __agentsdock_home __agentsdock_path __agentsdock_entry'
state=option
for argument do
  shift
  case $state:$argument in
  option:[-+][oO]) state=name ;; option:--) state=done ;; option:--*) ;;
  option:-*c*) state=command ;; option:[-+]*) ;; name:*) state=option ;;
  command:[-+]*) state=done ;;
  command:*) state=done; __agentsdock_home=$HOME __agentsdock_path=$PATH; export __agentsdock_home __agentsdock_path; argument="$restore
$argument" ;;
  *) state=done ;;
  esac
  set -- "$@" "$argument"
done
case ${__AGENTSDOCK_CURSOR_GIT_SSH_ACTION-} in unset) unset GIT_SSH_COMMAND ;; restore) GIT_SSH_COMMAND=${__AGENTSDOCK_CURSOR_ORIG_GIT_SSH_COMMAND-}; export GIT_SSH_COMMAND ;; esac
case ${__AGENTSDOCK_CURSOR_GIT_CONFIG_ACTION-} in unset) unset GIT_CONFIG_PARAMETERS ;; restore) GIT_CONFIG_PARAMETERS=${__AGENTSDOCK_CURSOR_ORIG_GIT_CONFIG_PARAMETERS-}; export GIT_CONFIG_PARAMETERS ;; esac
unset __AGENTSDOCK_CURSOR_GIT_SSH_ACTION __AGENTSDOCK_CURSOR_ORIG_GIT_SSH_COMMAND __AGENTSDOCK_CURSOR_GIT_CONFIG_ACTION __AGENTSDOCK_CURSOR_ORIG_GIT_CONFIG_PARAMETERS
exec "$real" "$@"
"#;

#[derive(Debug, Clone, Default)]
pub struct CursorCommandOptions {
    pub cursor_bin: String, pub resume_session_id: Option<String>, pub model: Option<String>,
    pub permission_mode: Option<String>, pub single_turn: bool, pub add_dirs: Vec<String>,
}

pub fn cursor_permission_flags(mode: &str) -> Vec<String> {
    match mode {
        "plan" => vec!["--trust".into(), "--mode".into(), "plan".into()],
        "full_access" => vec![
            "--trust".into(),
            "--force".into(),
            "--approve-mcps".into(),
            "--sandbox".into(),
            "disabled".into(),
        ],
        _ => vec!["--trust".into()],
    }
}

/// Hardened Cursor argv builder: prompt is ALWAYS piped over stdin (never in argv), `--trust` in `plan` mode.
pub fn build_cursor_command(opts: &CursorCommandOptions) -> Vec<String> {
    let bin = if opts.cursor_bin.trim().is_empty() { "cursor-agent".into() } else { opts.cursor_bin.clone() };
    let mut cmd = vec![bin, "-p".into(), "--output-format".into(), "stream-json".into()];
    if let Some(sid) = opts.resume_session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) { cmd.extend(["--resume".into(), sid.into()]); }
    if let Some(m) = opts.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) { cmd.extend(["--model".into(), m.into()]); }
    if opts.single_turn { cmd.push("--single-turn".into()); }
    for dir in &opts.add_dirs {
        let trimmed = dir.trim();
        if !trimmed.is_empty() { cmd.extend(["--add-dir".into(), trimmed.into()]); }
    }
    cmd.extend(cursor_permission_flags(opts.permission_mode.as_deref().unwrap_or(CURSOR_DEFAULT_PERMISSION_MODE)));
    cmd
}

/// Bound Cursor startup git plugin stalls with SSH connect & HTTP low-speed timeouts.
pub fn cursor_plugin_git_environment(env: &BTreeMap<String, String>, restore_in_shell: bool) -> BTreeMap<String, String> {
    let mut updates = BTreeMap::new();
    if env.get("GIT_SSH_COMMAND").map(|s| s.trim().is_empty()).unwrap_or(true) {
        updates.insert("GIT_SSH_COMMAND".into(), CURSOR_PLUGIN_GIT_SSH_COMMAND.into());
        if restore_in_shell {
            if let Some(orig) = env.get("GIT_SSH_COMMAND") {
                updates.insert("__AGENTSDOCK_CURSOR_GIT_SSH_ACTION".into(), "restore".into());
                updates.insert("__AGENTSDOCK_CURSOR_ORIG_GIT_SSH_COMMAND".into(), orig.clone());
            } else { updates.insert("__AGENTSDOCK_CURSOR_GIT_SSH_ACTION".into(), "unset".into()); }
        }
    }
    let existing = env.get("GIT_CONFIG_PARAMETERS").map(|s| s.trim()).unwrap_or("");
    let lower = existing.to_ascii_lowercase();
    let mut added = Vec::new();
    if !lower.contains("http.lowspeedlimit") { added.push(format!("'http.lowSpeedLimit={CURSOR_PLUGIN_GIT_HTTP_LOW_SPEED_LIMIT}'")); }
    if !lower.contains("http.lowspeedtime") { added.push(format!("'http.lowSpeedTime={CURSOR_PLUGIN_GIT_HTTP_LOW_SPEED_TIME_SECONDS}'")); }
    if !added.is_empty() {
        let joined = if existing.is_empty() { added.join(" ") } else { format!("{existing} {}", added.join(" ")) };
        updates.insert("GIT_CONFIG_PARAMETERS".into(), joined);
        if restore_in_shell {
            if let Some(orig) = env.get("GIT_CONFIG_PARAMETERS") {
                updates.insert("__AGENTSDOCK_CURSOR_GIT_CONFIG_ACTION".into(), "restore".into());
                updates.insert("__AGENTSDOCK_CURSOR_ORIG_GIT_CONFIG_PARAMETERS".into(), orig.clone());
            } else { updates.insert("__AGENTSDOCK_CURSOR_GIT_CONFIG_ACTION".into(), "unset".into()); }
        }
    }
    updates
}

fn shell_quote(s: &str) -> String { format!("'{}'", s.replace('\'', "'\"'\"'")) }

/// Write a `0700` SHELL stand-in script under `<state_dir>/cursor-shell/<zsh|bash>` preserving HOME/PATH.
pub fn ensure_cursor_shell_stand_in(env: &BTreeMap<String, String>, state_dir: &StdPath) -> Option<PathBuf> {
    let raw_shell = env.get("SHELL").map(String::as_str).unwrap_or("");
    let kind = if raw_shell.contains("zsh") { "zsh" } else { "bash" };
    let real = if !raw_shell.is_empty() && StdPath::new(raw_shell).is_file() { raw_shell.to_string() }
        else if StdPath::new(&format!("/bin/{kind}")).is_file() { format!("/bin/{kind}") }
        else { "/bin/sh".to_string() };
    let stand_in = state_dir.join("cursor-shell").join(kind);
    if StdPath::new(&real) == stand_in { return None; }
    let shell_line = env.get("SHELL").map(|s| format!("SHELL={}\n", shell_quote(s))).unwrap_or_else(|| "unset SHELL\n".into());
    let script = format!("#!/bin/sh\nreal={}\n{shell_line}{CURSOR_SHELL_STAND_IN_BODY}", shell_quote(&real));
    if let Some(parent) = stand_in.parent() { let _ = std::fs::create_dir_all(parent); }
    let tmp = stand_in.with_file_name(format!("{kind}.{}", &Uuid::new_v4().simple().to_string()[..8]));
    if std::fs::write(&tmp, script.as_bytes()).is_err() { return None; }
    #[cfg(unix)]
    { use std::os::unix::fs::PermissionsExt; let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o700)); }
    if std::fs::rename(&tmp, &stand_in).is_err() { let _ = std::fs::remove_file(&tmp); return None; }
    Some(stand_in)
}

pub fn build_cursor_subprocess_env<I: IntoIterator<Item = (String, String)>>(base: I, state_dir: &StdPath) -> BTreeMap<String, String> {
    let mut env = build_scrubbed_env(base);
    let stand_in = ensure_cursor_shell_stand_in(&env, state_dir);
    let git_env = cursor_plugin_git_environment(&env, stand_in.is_some());
    env.extend(git_env);
    if let Some(sh) = stand_in { env.insert("SHELL".into(), sh.to_string_lossy().into_owned()); }
    env
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorParseError(pub String);
impl std::fmt::Display for CursorParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "{}", self.0) }
}
impl std::error::Error for CursorParseError {}

pub(crate) fn valid_cursor_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 256 && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b':' | b'-'))
}

fn canonical_session_id(v: Option<&Value>) -> Result<Option<String>, CursorParseError> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let c = s.trim();
            if valid_cursor_id(c) { Ok(Some(c.into())) } else { Err(CursorParseError("invalid Cursor session_id".into())) }
        }
        _ => Err(CursorParseError("Cursor session_id must be a string".into())),
    }
}

fn canonical_call_id(v: Option<&Value>) -> Result<String, CursorParseError> {
    let Some(Value::String(s)) = v else { return Err(CursorParseError("tool_call call_id must be a string".into())); };
    if s.is_empty() || s != s.trim() || s.len() > 240 {
        return Err(CursorParseError("invalid Cursor tool call_id".into()));
    }
    // Astra joins the call ID and function item ID with LF. Keep both for correlation.
    if let Some((call, item)) = s.strip_prefix("call_").and_then(|id| id.split_once("\nfc_")) {
        if [call, item].iter().all(|part| !part.is_empty() &&
            part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))) {
            return Ok(format!("call_{call}:fc_{item}"));
        }
    }
    if s.bytes().any(|b| b.is_ascii_control()) {
        return Err(CursorParseError("invalid Cursor tool call_id".into()));
    }
    // Escape a literal separator too, including an already escaped one.
    if s.starts_with("call_") && s.contains(":fc_") {
        return Ok(s.replacen(":fc_", "::fc_", 1));
    }
    Ok(s.clone())
}

fn extract_tool_outcome(result: &Value) -> Result<(String, &serde_json::Map<String, Value>), CursorParseError> {
    let Some(obj) = result.as_object() else { return Err(CursorParseError("completed tool_call result must be an object".into())); };
    let mut found: Option<&'static str> = None;
    for &k in SUCCESS_OUTCOMES.iter().chain(STATUS_OUTCOMES).chain(["needsConfirmation", "rejected"].iter()).chain(FAILURE_OUTCOMES) {
        if obj.contains_key(k) {
            if found.is_some() { return Err(CursorParseError("completed tool_call result has multiple outcomes".into())); }
            found = Some(k);
        }
    }
    if let Some(key) = found {
        let payload = obj.get(key).and_then(|v| v.as_object()).ok_or_else(|| CursorParseError(format!("{key} outcome must be an object")))?;
        return Ok((key.to_string(), payload));
    }
    // Forward-compatibility: tolerate a newer Cursor CLI's single-key object outcome rather than
    // silently dropping the completed tool call.
    if obj.len() == 1 {
        if let Some((k, v)) = obj.iter().next() {
            if let Some(payload) = v.as_object() {
                return Ok((k.clone(), payload));
            }
        }
    }
    Err(CursorParseError("completed tool_call result has no supported outcome".into()))
}

#[derive(Debug, Default)]
pub struct CursorStreamNormalizer {
    pub provider_session_id: Option<String>,
    pub provider_started: bool,
    pub terminal_result_received: bool,
    pub result_error: Option<String>,
    pub final_text: String,
    pub thinking_buf: String,
    pub thinking_block: usize,
    pub thinking_item_id: Option<String>,
    pub active_tools: HashMap<String, Value>,
    pub background_tasks: HashSet<String>,
    pub usage: Value,
    pub last_exit_code: Option<i32>,
}

impl CursorStreamNormalizer {
    pub fn has_open_work(&self) -> bool {
        !self.active_tools.is_empty() || !self.background_tasks.is_empty()
    }

    pub fn flush_thinking(&mut self, session_id: &str, run_id: &str, out: &mut Vec<Event>) {
        let text = self.thinking_buf.trim().to_string();
        self.thinking_buf.clear();
        let item_id = self.thinking_item_id.take();
        if !text.is_empty() {
            out.push(Event {
                session_id: session_id.into(), event_type: "reasoning_summary".into(),
                run_id: Some(run_id.into()), backend: Some(Backend::Cursor),
                text: Some(text), item_id, phase: Some("reasoning".into()), ..Default::default()
            });
        } else if let Some(tid) = item_id {
            out.push(Event {
                session_id: session_id.into(), event_type: "reasoning_done".into(),
                run_id: Some(run_id.into()), backend: Some(Backend::Cursor),
                item_id: Some(tid), ..Default::default()
            });
        }
    }

    pub fn normalize_line(&mut self, session_id: &str, run_id: &str, raw_line: &str) -> Result<Vec<Event>, CursorParseError> {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() { return Ok(Vec::new()); }
        let v: Value = serde_json::from_str(trimmed).map_err(|_| CursorParseError("Cursor stream line is not valid JSON".into()))?;
        let Some(obj) = v.as_object() else { return Err(CursorParseError("Cursor stream line must be a JSON object".into())); };
        let etype = obj.get("type").and_then(|x| x.as_str()).ok_or_else(|| CursorParseError("missing Cursor event type".into()))?;
        let psid = canonical_session_id(obj.get("session_id"))?;
        let base = |t: &str| Event { session_id: session_id.into(), event_type: t.into(), run_id: Some(run_id.into()), backend: Some(Backend::Cursor), ..Default::default() };
        let mut out = Vec::new();
        match etype {
            "system" => match obj.get("subtype").and_then(|x| x.as_str()).unwrap_or("") {
                "init" => {
                    let sid = psid.ok_or_else(|| CursorParseError("system init missing session_id".into()))?;
                    self.provider_session_id = Some(sid.clone());
                    self.provider_started = true;
                    let mut ev = base("provider_session");
                    ev.extra.insert("provider_session_id".into(), json!(sid));
                    if let Some(m) = obj.get("model") { ev.extra.insert("model".into(), m.clone()); }
                    out.push(ev);
                }
                "task_notification" => {
                    // Cursor wakes the runner with a task ID, not a transcript message.
                    psid.ok_or_else(|| CursorParseError("task_notification missing session_id".into()))?;
                    if let Some(tid) = obj.get("task_id") {
                        if let Some(s) = tid.as_str() {
                            self.background_tasks.remove(s);
                        } else if let Some(n) = tid.as_i64() {
                            self.background_tasks.remove(&n.to_string());
                        }
                    }
                }
                "background_shell_timeout" => {
                    let _ = psid.ok_or_else(|| CursorParseError("background_shell_timeout missing session_id".into()))?;
                    let mut ev = base("background_shell_timeout");
                    if let Some(c) = obj.get("aborted_count") {
                        if c.as_u64().unwrap_or(0) > 0 {
                            self.background_tasks.clear();
                        }
                        ev.extra.insert("aborted_count".into(), c.clone());
                    }
                    if let Some(ms) = obj.get("timeout_ms") { ev.extra.insert("timeout_ms".into(), ms.clone()); }
                    out.push(ev);
                }
                _ => return Err(CursorParseError("unrecognized system subtype".into())),
            },
            "user" => {}
            // Valid transport packets count as activity for the watchdog, not as chat messages.
            "retry" => {
                obj.get("subtype").and_then(|x| x.as_str()).filter(|s| matches!(*s, "starting" | "resuming"))
                    .ok_or_else(|| CursorParseError("unrecognized retry subtype".into()))?;
                psid.ok_or_else(|| CursorParseError("retry missing session_id".into()))?;
            }
            "connection" => {
                obj.get("subtype").and_then(|x| x.as_str()).filter(|s| matches!(*s, "reconnecting" | "reconnected"))
                    .ok_or_else(|| CursorParseError("unrecognized connection subtype".into()))?;
                psid.ok_or_else(|| CursorParseError("connection missing session_id".into()))?;
            }
            "interaction_query" => {
                // Cursor handles these exchanges internally. Only cursor_interaction_requested
                // and cursor_interaction_resolved describe actual user interactions.
                obj.get("subtype").and_then(|x| x.as_str()).filter(|s| matches!(*s, "request" | "response"))
                    .ok_or_else(|| CursorParseError("unrecognized interaction_query subtype".into()))?;
                psid.ok_or_else(|| CursorParseError("interaction_query missing session_id".into()))?;
            }
            "thinking" => match obj.get("subtype").and_then(|x| x.as_str()).unwrap_or("") {
                "delta" => {
                    if let Some(t) = obj.get("text").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
                        self.thinking_buf.push_str(t);
                        if self.thinking_item_id.is_none() {
                            self.thinking_block += 1;
                            self.thinking_item_id = Some(format!("cursor-thought-{}", self.thinking_block));
                        }
                        let mut ev = base("reasoning_delta");
                        ev.text = Some(t.to_string());
                        ev.item_id = self.thinking_item_id.clone();
                        ev.phase = Some("reasoning".into());
                        out.push(ev);
                    }
                }
                "completed" => self.flush_thinking(session_id, run_id, &mut out),
                _ => return Err(CursorParseError("unrecognized thinking subtype".into())),
            },
            "assistant" => {
                self.flush_thinking(session_id, run_id, &mut out);
                let blocks = obj.get("message").and_then(|m| m.get("content")).and_then(|c| c.as_array())
                    .ok_or_else(|| CursorParseError("assistant message.content must be a list".into()))?;
                let text: String = blocks.iter().filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                    .filter_map(|b| b.get("text").and_then(|t| t.as_str())).collect();
                if !text.is_empty() {
                    let mut ev = base("assistant_text");
                    ev.text = Some(text);
                    out.push(ev);
                }
            }
            "tool_call" => {
                self.flush_thinking(session_id, run_id, &mut out);
                let sub = obj.get("subtype").and_then(|x| x.as_str()).unwrap_or("");
                let tc = obj.get("tool_call").and_then(|x| x.as_object()).ok_or_else(|| CursorParseError("missing tool_call payload".into()))?;
                let (name, body) = tc.iter().find_map(|(k, val)| k.strip_suffix("ToolCall").and_then(|n| val.as_object().map(|b| (n, b))))
                    .ok_or_else(|| CursorParseError("tool_call has no *ToolCall key".into()))?;
                let cid = canonical_call_id(obj.get("call_id"))
                    .or_else(|e| body.get("args").and_then(|a| a.get("toolCallId")).map(|v| canonical_call_id(Some(v))).unwrap_or(Err(e)))?;
                let args = body.get("args").cloned().unwrap_or_else(|| json!({}));
                let tool_obj = json!({ "id": cid, "name": name, "title": name, "input": args });
                match sub {
                    "started" => {
                        self.active_tools.insert(cid.clone(), tool_obj.clone());
                        let mut ev = base("tool_started");
                        (ev.tool_id, ev.tool, ev.tool_name, ev.tool_input) = (Some(cid), Some(tool_obj), Some(name.into()), Some(args));
                        out.push(ev);
                    }
                    "completed" => {
                        let (outcome, payload) = extract_tool_outcome(body.get("result").unwrap_or(&Value::Null))?;
                        let outcome_str = outcome.as_str();
                        let stored_tool = self.active_tools.remove(&cid).unwrap_or(tool_obj);
                        let code = payload.get("exitCode").or_else(|| payload.get("exit_code")).and_then(|x| x.as_i64()).map(|n| n as i32);
                        let mut ev = base("tool_finished");
                        (ev.tool_id, ev.tool, ev.tool_name) = (Some(cid), Some(stored_tool), Some(name.into()));
                        ev.extra.insert("outcome".into(), json!(outcome_str));
                        if outcome_str == "rejected" {
                            ev.is_error = Some(true);
                            ev.exit_code = Some(1);
                            ev.extra.insert("rejected".into(), json!(true));
                            ev.output = payload.get("reason").and_then(|r| r.as_str()).map(ToString::to_string);
                        } else if outcome_str == "needsConfirmation" {
                            ev.is_error = Some(true);
                            ev.exit_code = Some(1);
                            ev.extra.insert("needs_confirmation".into(), json!(true));
                            ev.output = Some("Cursor requires confirmation before this action can continue.".into());
                        } else if FAILURE_OUTCOMES.contains(&outcome_str) {
                            ev.is_error = Some(true);
                            ev.exit_code = Some(code.unwrap_or(1));
                            ev.output = Some(Value::Object(payload.clone()).to_string());
                        } else if STATUS_OUTCOMES.contains(&outcome_str) {
                            ev.is_error = Some(false);
                            ev.extra.insert("tool_status".into(), json!(outcome_str));
                            ev.output = Some(Value::Object(payload.clone()).to_string());
                        } else {
                            ev.is_error = Some(false);
                            ev.exit_code = Some(code.unwrap_or(0));
                            ev.output = Some(Value::Object(payload.clone()).to_string());
                            if let Some(bg) = payload.get("backgroundReason").and_then(|r| r.as_str()).filter(|r| !r.is_empty() && !r.ends_with("_UNSPECIFIED")) {
                                let _ = bg;
                                if let Some(id) = payload.get("shellId").or_else(|| payload.get("agentId")) {
                                    if let Some(s) = id.as_str() {
                                        self.background_tasks.insert(s.to_string());
                                    } else if let Some(n) = id.as_i64() {
                                        self.background_tasks.insert(n.to_string());
                                    }
                                    ev.extra.insert("background_task_started".into(), id.clone());
                                }
                            }
                            if let Some(tid) = payload.get("complete").and_then(|c| c.get("taskId")) {
                                if let Some(s) = tid.as_str() {
                                    self.background_tasks.remove(s);
                                } else if let Some(n) = tid.as_i64() {
                                    self.background_tasks.remove(&n.to_string());
                                }
                                ev.extra.insert("background_task_ended".into(), tid.clone());
                            }
                        }
                        out.push(ev);
                    }
                    _ => return Err(CursorParseError("unrecognized tool_call subtype".into())),
                }
            }
            "error" => {
                self.flush_thinking(session_id, run_id, &mut out);
                let msg = obj
                    .get("message")
                    .or_else(|| obj.get("error").and_then(|e| e.get("message").or(Some(e))))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Cursor reported an error")
                    .to_string();
                self.result_error = Some(msg.clone());
                let mut ev = base("error");
                ev.message = Some(msg);
                out.push(ev);
            }
            "result" => {
                self.flush_thinking(session_id, run_id, &mut out);
                let _ = psid.ok_or_else(|| CursorParseError("result missing session_id".into()))?;
                let sub = obj.get("subtype").and_then(|x| x.as_str()).filter(|s| matches!(*s, "success" | "error"))
                    .ok_or_else(|| CursorParseError("unrecognized result subtype".into()))?;
                let is_err = obj.get("is_error").and_then(|x| x.as_bool()).ok_or_else(|| CursorParseError("result is_error must be bool".into()))?;
                if (sub == "success") == is_err { return Err(CursorParseError("result subtype and is_error disagree".into())); }
                let text = obj.get("result").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let exit_code = obj.get("exitCode").and_then(|x| x.as_i64()).map(|n| n as i32).unwrap_or(if is_err { 1 } else { 0 });
                self.last_exit_code = Some(exit_code);
                self.terminal_result_received = true;
                if !text.is_empty() {
                    self.final_text = text.clone();
                }
                if is_err {
                    let err_msg = if !text.is_empty() { text.clone() } else { "Cursor turn failed".into() };
                    self.result_error = Some(err_msg.clone());
                    let mut err_ev = base("error");
                    err_ev.message = Some(err_msg);
                    out.push(err_ev);
                }
                let mut usage = serde_json::Map::new();
                if let Some(u) = obj.get("usage").and_then(|x| x.as_object()) {
                    for (src, dst) in [("inputTokens", "input_tokens"), ("outputTokens", "output_tokens"), ("cacheReadTokens", "cache_read_tokens"), ("cacheWriteTokens", "cache_write_tokens")] {
                        if let Some(n) = u.get(src).and_then(|x| x.as_u64()) { usage.insert(dst.into(), json!(n)); }
                    }
                }
                self.usage = Value::Object(usage.clone());
                let mut ev = base("turn_finished");
                (ev.is_error, ev.exit_code, ev.result_text) = (Some(is_err), Some(exit_code), (!text.is_empty()).then_some(text));
                ev.extra.insert("usage".into(), Value::Object(usage));
                if let Some(d) = obj.get("duration_ms") { ev.extra.insert("duration_ms".into(), d.clone()); }
                out.push(ev);
            }
            _ => return Err(CursorParseError(format!("unrecognized Cursor stream event type: {etype}"))),
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorRecoveryAction {
    Complete,
    ContinuePass { pass: usize, prompt: String, single_turn: bool },
    EscalateCutoff { reason: String },
    Fail { reason: String },
}

#[derive(Debug, Clone)]
pub struct CursorRecoveryController {
    pub pass: usize, pub max_passes: usize, pub cutoff_escalated: bool,
    pub startup_timeout_secs: u64, pub idle_timeout_secs: u64,
}

impl Default for CursorRecoveryController {
    fn default() -> Self { Self { pass: 0, max_passes: 4, cutoff_escalated: false, startup_timeout_secs: CURSOR_DEFAULT_STARTUP_TIMEOUT_SECONDS, idle_timeout_secs: CURSOR_DEFAULT_IDLE_TIMEOUT_SECONDS } }
}

impl CursorRecoveryController {
    pub fn on_pass_outcome(&mut self, clean_result: bool, stream_ceiling_hit: bool, timed_out: bool, reason: &str) -> CursorRecoveryAction {
        if clean_result && !stream_ceiling_hit { return CursorRecoveryAction::Complete; }
        self.pass += 1;
        if self.pass <= self.max_passes && (stream_ceiling_hit || timed_out) {
            let prompt = if stream_ceiling_hit { "Continue from where output reached the stream ceiling without repeating prior work." }
                else { "Continue the interrupted task from the latest saved state." };
            return CursorRecoveryAction::ContinuePass { pass: self.pass, prompt: prompt.into(), single_turn: self.pass == self.max_passes };
        }
        if !self.cutoff_escalated && (stream_ceiling_hit || timed_out) {
            self.cutoff_escalated = true;
            return CursorRecoveryAction::EscalateCutoff { reason: reason.into() };
        }
        CursorRecoveryAction::Fail { reason: reason.into() }
    }
}

/// Pure RFC 1321 MD5 hex digest for Cursor's workspace bucket hashing (`~/.cursor/chats/<md5(cwd)>/`).
pub fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7,12,17,22,7,12,17,22,7,12,17,22,7,12,17,22, 5,9,14,20,5,9,14,20,5,9,14,20,5,9,14,20,
        4,11,16,23,4,11,16,23,4,11,16,23,4,11,16,23, 6,10,15,21,6,10,15,21,6,10,15,21,6,10,15,21,
    ];
    const K: [u32; 64] = [
        0xd76aa478,0xe8c7b756,0x242070db,0xc1bdceee,0xf57c0faf,0x4787c62a,0xa8304613,0xfd469501,
        0x698098d8,0x8b44f7af,0xffff5bb1,0x895cd7be,0x6b901122,0xfd987193,0xa679438e,0x49b40821,
        0xf61e2562,0xc040b340,0x265e5a51,0xe9b6c7aa,0xd62f105d,0x02441453,0xd8a1e681,0xe7d3fbc8,
        0x21e1cde6,0xc33707d6,0xf4d50d87,0x455a14ed,0xa9e3e905,0xfcefa3f8,0x676f02d9,0x8d2a4c8a,
        0xfffa3942,0x8771f681,0x6d9d6122,0xfde5380c,0xa4beea44,0x4bdecfa9,0xf6bb4b60,0xbebfbc70,
        0x289b7ec6,0xeaa127fa,0xd4ef3085,0x04881d05,0xd9d4d039,0xe6db99e5,0x1fa27cf8,0xc4ac5665,
        0xf4292244,0x432aff97,0xab9423a7,0xfc93a039,0x655b59c3,0x8f0ccc92,0xffeff47d,0x85845dd1,
        0x6fa87e4f,0xfe2ce6e0,0xa3014314,0x4e0811a1,0xf7537e82,0xbd3af235,0x2ad7d2bb,0xeb86d391,
    ];
    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 { msg.push(0); }
    msg.extend_from_slice(&bit_len.to_le_bytes());
    let (mut a0, mut b0, mut c0, mut d0) = (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, w) in chunk.chunks_exact(4).enumerate() { m[i] = u32::from_le_bytes([w[0], w[1], w[2], w[3]]); }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a); b0 = b0.wrapping_add(b); c0 = c0.wrapping_add(c); d0 = d0.wrapping_add(d);
    }
    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    hex::encode(digest)
}

pub fn cursor_workspace_bucket(cwd: &str) -> String { md5_hex(cwd.as_bytes()) }
pub fn cursor_session_dir(config_root: &StdPath, cwd: &str, provider_id: &str) -> PathBuf {
    config_root.join("chats").join(cursor_workspace_bucket(cwd)).join(provider_id)
}

pub fn cursor_config_root() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("CURSOR_CONFIG_DIR") {
        let t = explicit.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t));
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let t = xdg.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t).join("cursor"));
        }
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cursor"))
}

pub fn cursor_data_root() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("CURSOR_DATA_DIR") {
        let t = explicit.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t));
        }
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cursor"))
}

/// Cursor workspace project slug matching `server/cursor_history.py::project_slug`.
pub fn cursor_project_slug(cwd: &str) -> String {
    let mut slug = String::with_capacity(cwd.len());
    let mut prev_dash = true;
    for ch in cwd.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

pub fn cursor_transcript_dir(data_root: &StdPath, cwd: &str, provider_id: &str) -> PathBuf {
    data_root
        .join("projects")
        .join(cursor_project_slug(cwd))
        .join("agent-transcripts")
        .join(provider_id)
}

pub fn cursor_latest_root_blob_id(
    config_root: &StdPath,
    cwd: &str,
    provider_id: &str,
    source_cwd: Option<&str>,
) -> Option<String> {
    if !valid_cursor_id(provider_id) {
        return None;
    }
    // load-bearing: resolve via canonicalized cwd + source_cwd + cross-bucket fallback so
    // symlinked workspaces or changed cwds still record the pre-turn root blob id.
    let db_path = find_cursor_source_dir(config_root, provider_id, cwd, source_cwd)?.join("store.db");
    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_secs(3));
    let hex_meta: String = conn.query_row("SELECT value FROM meta WHERE key = '0'", [], |r| r.get(0)).ok()?;
    let metadata: Value = serde_json::from_slice(&hex::decode(hex_meta.trim()).ok()?).ok()?;
    metadata
        .get("latestRootBlobId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn cursor_root_entries_prefix_len(data: &[u8]) -> usize {
    let mut offset = 0;
    while offset + 34 <= data.len() && data[offset] == 0x0a && data[offset + 1] == 0x20 {
        offset += 34;
    }
    offset
}

fn extract_cursor_user_query(text: &str) -> Option<&str> {
    let mut rest = text;
    if let Some(after_open) = rest.strip_prefix("<timestamp>") {
        let close = after_open.find("</timestamp>")?;
        let ts = &after_open[..close];
        if ts.is_empty()
            || ts.len() > 128
            || ts.contains('<')
            || ts.contains('>')
            || ts.contains('\r')
            || ts.contains('\n')
        {
            return None;
        }
        rest = after_open[close + "</timestamp>".len()..].trim_start();
    }
    let after_open = rest.strip_prefix("<user_query>\n")?;
    let trimmed = after_open.trim_end();
    trimmed.strip_suffix("\n</user_query>")
}

/// Read-only scan of a Cursor `store.db` returning each user prompt (oldest first) paired with
/// the root blob id from immediately before that prompt (`Some("")` for the opening prompt,
/// `None` if zero or multiple candidate roots exist). Mirrors `server/cursor_history.py::prompt_roots`.
pub fn cursor_prompt_roots(
    config_root: &StdPath,
    cwd: &str,
    provider_id: &str,
    source_cwd: Option<&str>,
) -> Result<Vec<(String, Option<String>)>> {
    if !valid_cursor_id(provider_id) {
        bail!("Invalid Cursor session identifier");
    }
    let src_dir = find_cursor_source_dir(config_root, provider_id, cwd, source_cwd)
        .ok_or_else(|| anyhow!("Source Cursor store.db not found"))?;
    let db_path = src_dir.join("store.db");
    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let hex_meta: String = conn.query_row("SELECT value FROM meta WHERE key = '0'", [], |r| r.get(0))?;
    let metadata: Value = serde_json::from_slice(&hex::decode(hex_meta.trim())?)?;
    let latest_id = metadata
        .get("latestRootBlobId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Missing latestRootBlobId in Cursor store metadata"))?;
    let latest: Vec<u8> = conn.query_row("SELECT data FROM blobs WHERE id = ?1", [latest_id], |r| r.get(0))?;

    let mut before: HashMap<usize, Vec<String>> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT id, data FROM blobs WHERE substr(data, 1, 2) = X'0a20'")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
        for row in rows {
            let (blob_id, data) = row?;
            let size = cursor_root_entries_prefix_len(&data);
            if size <= latest.len() && data[..size] == latest[..size] {
                before.entry(size).or_default().push(blob_id);
            }
        }
    }

    let latest_len = cursor_root_entries_prefix_len(&latest);
    let mut prompts: Vec<(String, Option<String>)> = Vec::new();
    let mut msg_stmt = conn.prepare("SELECT data FROM blobs WHERE id = ?1")?;
    for offset in (0..latest_len).step_by(34) {
        let msg_blob_id = hex::encode(&latest[offset + 2..offset + 34]);
        let msg_bytes: Vec<u8> = msg_stmt.query_row([&msg_blob_id], |r| r.get(0))?;
        let message: Value = serde_json::from_slice(&msg_bytes)?;
        if message.get("role").and_then(|v| v.as_str()) != Some("user") {
            continue;
        }
        let Some(blocks) = message.get("content").and_then(|v| v.as_array()) else {
            continue;
        };
        let mut combined = String::new();
        for block in blocks {
            if block.get("type").and_then(|v| v.as_str()) == Some("text") {
                if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                    combined.push_str(t);
                }
            }
        }
        if let Some(query) = extract_cursor_user_query(&combined) {
            let root_before = if offset == 2 * 34 && prompts.is_empty() {
                Some(String::new())
            } else if let Some(roots) = before.get(&offset) {
                if roots.len() == 1 {
                    Some(roots[0].clone())
                } else {
                    None
                }
            } else {
                None
            };
            prompts.push((query.to_string(), root_before));
        }
    }
    Ok(prompts)
}

/// Migrate a Cursor session directory across MD5 workspace buckets and update sidecar `meta.json`.
pub fn migrate_cursor_workspace_bucket(config_root: &StdPath, old_cwd: &str, new_cwd: &str, provider_id: &str) -> Result<PathBuf> {
    if !valid_cursor_id(provider_id) { bail!("Invalid Cursor session identifier"); }
    let src = cursor_session_dir(config_root, old_cwd, provider_id);
    let dst = cursor_session_dir(config_root, new_cwd, provider_id);
    if !src.is_dir() { bail!("Source Cursor session directory not found"); }
    if src == dst { return Ok(dst); }
    if let Some(parent) = dst.parent() { std::fs::create_dir_all(parent)?; }
    std::fs::rename(&src, &dst)?;
    let meta_path = dst.join("meta.json");
    let mut meta: Value = std::fs::read_to_string(&meta_path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({}));
    if let Some(obj) = meta.as_object_mut() { obj.insert("cwd".into(), json!(new_cwd)); }
    std::fs::write(&meta_path, serde_json::to_vec(&meta)?)?;
    Ok(dst)
}

fn find_cursor_source_dir(
    config_root: &StdPath,
    provider_id: &str,
    target_cwd: &str,
    source_cwd: Option<&str>,
) -> Option<PathBuf> {
    let mut tried_buckets = HashSet::new();
    let mut cwds = Vec::new();
    for raw in source_cwd.into_iter().chain(std::iter::once(target_cwd)) {
        if raw.trim().is_empty() {
            continue;
        }
        cwds.push(raw.to_string());
        if let Ok(canon) = std::fs::canonicalize(raw) {
            let s = canon.to_string_lossy().to_string();
            if s != raw {
                cwds.push(s);
            }
        }
    }
    for cwd in cwds {
        let bucket = cursor_workspace_bucket(&cwd);
        if !tried_buckets.insert(bucket) {
            continue;
        }
        let dir = cursor_session_dir(config_root, &cwd, provider_id);
        if dir.join("store.db").is_file() {
            return Some(dir);
        }
    }
    // Cross-bucket fallback matching `server/cursor_history.py::session_directory`.
    let chats_dir = config_root.join("chats");
    if let Ok(entries) = std::fs::read_dir(&chats_dir) {
        let mut buckets: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
            .map(|e| e.path())
            .collect();
        buckets.sort();
        for bucket_path in buckets {
            let candidate = bucket_path.join(provider_id);
            if candidate.join("store.db").is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn sqlite_sidecar_non_empty(db: &StdPath, suffix: &str) -> bool {
    let path = PathBuf::from(format!("{}{}", db.display(), suffix));
    std::fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false)
}

/// Native Cursor rewind/fork via read-only SQLite snapshot + atomic CoW or online backup of
/// `store.db` + `meta['0']` (`agentId` & `latestRootBlobId`).
pub fn copy_cursor_session(
    config_root: &StdPath, provider_id: &str, copy_id: &str, target_cwd: &str, source_cwd: Option<&str>, root_blob_id: Option<&str>,
) -> Result<PathBuf> {
    if !valid_cursor_id(provider_id) || !valid_cursor_id(copy_id) { bail!("Invalid Cursor session identifier"); }
    let src_dir = find_cursor_source_dir(config_root, provider_id, target_cwd, source_cwd)
        .ok_or_else(|| anyhow!("Source Cursor store.db not found"))?;
    let src_db = src_dir.join("store.db");
    let effective_target_cwd = std::fs::canonicalize(target_cwd)
        .ok()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| target_cwd.to_string());
    let dst_dir = cursor_session_dir(config_root, &effective_target_cwd, copy_id);
    if dst_dir.exists() { bail!("Target Cursor copy directory already exists"); }
    if let Some(parent) = dst_dir.parent() { std::fs::create_dir_all(parent)?; }
    std::fs::create_dir(&dst_dir)?;
    let res: Result<()> = (|| {
        let dst_db = dst_dir.join("store.db");
        // load-bearing: never open the live main chat's store.db read-write or run VACUUM INTO
        // (which rebuilds B-trees and spills multi-GB temp files). Hold a read-only SQLite
        // snapshot first so an atomic kernel CoW clone (APFS clonefile / Linux FICLONE) is
        // race-free when no WAL/journal is active; otherwise stream pages with SQLite online
        // backup (`pages = -1`), matching `server/cursor_history.py::copy_session`.
        let src_conn = Connection::open_with_flags(
            &src_db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        src_conn.busy_timeout(Duration::from_secs(5))?;
        let mut fast_copied = false;
        if src_conn.execute_batch("BEGIN DEFERRED;").is_ok() {
            let locked = src_conn
                .query_row("SELECT 1 FROM sqlite_master LIMIT 1", [], |_| Ok(()))
                .is_ok();
            if locked
                && !sqlite_sidecar_non_empty(&src_db, "-wal")
                && !sqlite_sidecar_non_empty(&src_db, "-journal")
            {
                // load-bearing: while holding a read-only SQLite snapshot transaction with empty
                // -wal/-journal, no writer or WAL checkpoint can mutate src_db's pages. Prefer
                // kernel CoW (APFS clonefile / Linux FICLONE), then large-buffer std::fs::copy
                // (uses copy_file_range on Linux/NFS, ~11x faster than 4 KiB SQLite page backup).
                if crate::cow_clone::cow_clone_file_only(&src_db, &dst_db).is_ok()
                    || std::fs::copy(&src_db, &dst_db).is_ok()
                {
                    fast_copied = true;
                } else {
                    let _ = std::fs::remove_file(&dst_db);
                }
            }
            let _ = src_conn.execute_batch("ROLLBACK;");
        }
        let dst_conn = if fast_copied {
            drop(src_conn);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dst_db, std::fs::Permissions::from_mode(0o600));
            }
            let conn = Connection::open(&dst_db)?;
            conn.busy_timeout(Duration::from_secs(5))?;
            conn
        } else {
            let mut dst_conn = Connection::open(&dst_db)?;
            dst_conn.busy_timeout(Duration::from_secs(5))?;
            // load-bearing: dst_db is a brand-new private file inside a 0700 directory removed on
            // any error. Disabling rollback-journal and per-step fsync during online backup avoids
            // 4 KiB sync amplification on NFS/Lustre (~5.3x faster on multi-GB Cursor stores);
            // dst_db is explicitly closed and fsynced before publishing meta.json.
            let _ = dst_conn.execute_batch(
                "PRAGMA locking_mode = EXCLUSIVE; PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF; PRAGMA cache_size = -65536;",
            );
            {
                let backup = rusqlite::backup::Backup::new(&src_conn, &mut dst_conn)?;
                let stall_limit = Duration::from_secs(5);
                let mut stalled_since: Option<std::time::Instant> = None;
                loop {
                    match backup.step(-1) {
                        Ok(rusqlite::backup::StepResult::Done) => break,
                        Ok(_) => {
                            stalled_since = None;
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        Err(rusqlite::Error::SqliteFailure(err, _))
                            if matches!(
                                err.code,
                                rusqlite::ErrorCode::DatabaseBusy
                                    | rusqlite::ErrorCode::DatabaseLocked
                            ) =>
                        {
                            let started = stalled_since.get_or_insert_with(std::time::Instant::now);
                            if started.elapsed() >= stall_limit {
                                bail!("Timed out copying Cursor SQLite store");
                            }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
            }
            drop(src_conn);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dst_db, std::fs::Permissions::from_mode(0o600));
            }
            dst_conn
        };
        let hex_meta: String = dst_conn.query_row("SELECT value FROM meta WHERE key = '0'", [], |r| r.get(0))?;
        let mut metadata: Value = serde_json::from_slice(&hex::decode(hex_meta.trim())?)?;
        metadata["agentId"] = json!(copy_id);
        if let Some(rb) = root_blob_id {
            let exists: bool = dst_conn.query_row("SELECT EXISTS(SELECT 1 FROM blobs WHERE id = ?1)", [rb], |r| r.get(0))?;
            if !exists { return Err(anyhow!("Cursor conversation root blob not found")); }
            metadata["latestRootBlobId"] = json!(rb);
        }
        let encoded = hex::encode(serde_json::to_vec(&metadata)?);
        dst_conn.execute("UPDATE meta SET value = ?1 WHERE key = '0'", [encoded])?;
        dst_conn.close().map_err(|(_, err)| err)?;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&dst_db)?
            .sync_all()?;
        let mut sidecar: Value = std::fs::read_to_string(src_dir.join("meta.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({}));
        sidecar["cwd"] = json!(effective_target_cwd);
        std::fs::write(dst_dir.join("meta.json"), serde_json::to_vec(&sidecar)?)?;
        Ok(())
    })();
    if let Err(err) = res {
        let _ = std::fs::remove_dir_all(&dst_dir);
        return Err(err);
    }
    Ok(dst_dir)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CursorGoalState { pub goal_id: String, pub objective: String, pub status: String, pub updated_at: String }

#[derive(Default)]
pub struct CursorControlState { pub goals: RwLock<HashMap<String, CursorGoalState>> }

#[derive(Clone)]
struct CursorRouterState {
    store: Arc<ServerStore>,
    control: Arc<CursorControlState>,
    queue_coord: Option<Arc<crate::queue_ops::QueueCoordinator>>,
}

pub fn router(store: Arc<ServerStore>) -> Router { router_with_state(store, Arc::new(CursorControlState::default())) }
pub fn router_with_state(store: Arc<ServerStore>, control: Arc<CursorControlState>) -> Router {
    router_inner(CursorRouterState { store, control, queue_coord: None })
}
pub fn router_with_queue(
    store: Arc<ServerStore>,
    queue_coord: Arc<crate::queue_ops::QueueCoordinator>,
) -> Router {
    router_inner(CursorRouterState {
        store,
        control: Arc::new(CursorControlState::default()),
        queue_coord: Some(queue_coord),
    })
}
fn router_inner(state: CursorRouterState) -> Router {
    Router::new()
        .route("/api/sessions/:id/cursor/runtime", get(get_cursor_runtime))
        .route("/api/sessions/:id/cursor/goal", get(get_cursor_goal).put(put_cursor_goal).delete(delete_cursor_goal))
        .with_state(state)
}

fn require_cursor_session(store: &ServerStore, headers: &HeaderMap, id: &str) -> Result<Session, Response> {
    require_session_auth(store, headers)?;
    let sess = store.get_session(id).map_err(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| json_error(StatusCode::NOT_FOUND, "session not found"))?;
    if sess.backend != Backend::Cursor { return Err(json_error(StatusCode::BAD_REQUEST, "Goals here require a Cursor chat")); }
    Ok(sess)
}

fn cursor_runtime_snapshot_value(st: &CursorRouterState, id: &str) -> Result<Value, Response> {
    let sess = st.store.get_session(id).map_err(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| json_error(StatusCode::NOT_FOUND, "session not found"))?;
    let is_cursor = sess.backend == Backend::Cursor;
    let pending = if is_cursor { st.store.provider_interactions.list_for_session(id) } else { Vec::new() };
    let mut active_flags: Vec<&str> = Vec::new();
    if pending.iter().any(|p| p.method == "item/tool/requestUserInput") {
        active_flags.push("waitingOnUserInput");
    }
    if pending.iter().any(|p| p.method != "item/tool/requestUserInput") {
        active_flags.push("waitingOnApproval");
    }
    let status = if !active_flags.is_empty() || sess.running { json!({ "type": "active", "activeFlags": active_flags }) }
        else if sess.provider_session_id.is_some() { json!({ "type": "idle" }) } else { json!({ "type": "notLoaded" }) };
    Ok(json!({
        "available": is_cursor, "persisted_session": sess.provider_session_id.is_some(),
        "goal": if is_cursor { st.control.goals.read().get(id).cloned() } else { None },
        "goal_starting": false, "goal_clearing": false, "status": status,
        "pending_interactions": pending,
        "policy": { "permission_mode": crate::providers::resolve_permission_mode(&sess) },
        "permission_modes": CURSOR_PERMISSION_MODES,
        "features": { "goals": is_cursor, "questions": is_cursor },
    }))
}

async fn get_cursor_runtime(State(st): State<CursorRouterState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(r) = require_session_auth(&st.store, &headers) { return r; }
    match cursor_runtime_snapshot_value(&st, &id) { Ok(v) => (StatusCode::OK, Json(v)).into_response(), Err(r) => r }
}

async fn get_cursor_goal(State(st): State<CursorRouterState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(r) = require_cursor_session(&st.store, &headers, &id) { return r; }
    (StatusCode::OK, Json(json!({ "goal": st.control.goals.read().get(&id).cloned() }))).into_response()
}

#[derive(Deserialize)]
struct CursorGoalReq { #[serde(default = "default_start")] action: String, objective: Option<String> }
fn default_start() -> String { "start".into() }

async fn put_cursor_goal(State(st): State<CursorRouterState>, headers: HeaderMap, Path(id): Path<String>, Json(req): Json<CursorGoalReq>) -> Response {
    if let Err(r) = require_cursor_session(&st.store, &headers, &id) { return r; }
    let command_prompt: Option<String> = match req.action.as_str() {
        "start" => {
            let obj = req.objective.as_deref().map(str::trim).unwrap_or("");
            if obj.is_empty() || obj.eq_ignore_ascii_case("clear") { return json_error(StatusCode::BAD_REQUEST, "Enter a goal objective for Cursor"); }
            st.control.goals.write().insert(id.clone(), CursorGoalState {
                goal_id: format!("cg_{}", &Uuid::new_v4().simple().to_string()[..12]),
                objective: obj.into(), status: "active".into(), updated_at: Utc::now().to_rfc3339(),
            });
            Some(format!("/goal {obj}"))
        }
        "continue" => {
            let goals = st.control.goals.read();
            if !goals.get(&id).map(|g| g.status == "active").unwrap_or(false) { return json_error(StatusCode::CONFLICT, "No active Cursor goal to continue"); }
            Some("Continue working toward the active goal.".into())
        }
        "resume" => {
            let mut goals = st.control.goals.write();
            let Some(g) = goals.get_mut(&id).filter(|g| g.status == "paused") else { return json_error(StatusCode::CONFLICT, "No paused Cursor goal to resume"); };
            g.status = "active".into();
            g.updated_at = Utc::now().to_rfc3339();
            Some("Resume the paused goal and continue working toward it.".into())
        }
        _ => return json_error(StatusCode::BAD_REQUEST, "Unsupported Cursor goal action"),
    };
    if let (Some(coord), Some(prompt)) = (&st.queue_coord, command_prompt) {
        if let Err((status, detail)) = coord.force_send_command(&id, prompt).await {
            return (status, Json(json!({ "detail": detail }))).into_response();
        }
    }
    match cursor_runtime_snapshot_value(&st, &id) { Ok(v) => (StatusCode::OK, Json(v)).into_response(), Err(r) => r }
}

async fn delete_cursor_goal(State(st): State<CursorRouterState>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let sess = match require_cursor_session(&st.store, &headers, &id) { Ok(s) => s, Err(r) => return r };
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
    if let Some(g) = st.control.goals.write().get_mut(&id) { g.status = "complete".into(); g.updated_at = Utc::now().to_rfc3339(); }
    match cursor_runtime_snapshot_value(&st, &id) { Ok(v) => (StatusCode::OK, Json(v)).into_response(), Err(r) => r }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_headless_interactions_do_not_create_transcript_events() {
        let mut stream = CursorStreamNormalizer::default();
        for phase in ["request", "response"] {
            let line = json!({
                "type": "interaction_query", "subtype": phase, "session_id": "s",
                "query_type": "permission", "query": {"prompt": "internal"}, "response": {"answer": "internal"}
            });
            assert!(stream.normalize_line("s", "r", &line.to_string()).unwrap().is_empty());
        }
        for invalid in [
            r#"{"type":"interaction_query","subtype":"request"}"#,
            r#"{"type":"interaction_query","subtype":"unknown","session_id":"s"}"#,
        ] {
            assert!(stream.normalize_line("s", "r", invalid).is_err());
        }
        let reply = r#"{"type":"assistant","session_id":"s","message":{"content":[{"type":"text","text":"Interaction Query"}]}}"#;
        assert_eq!(stream.normalize_line("s", "r", reply).unwrap()[0].text.as_deref(), Some("Interaction Query"));
    }

    #[test]
    fn cursor_transport_markers_do_not_create_chat_events() {
        let mut stream = CursorStreamNormalizer::default();
        for (kind, phase) in [
            ("connection", "reconnecting"), ("retry", "starting"),
            ("retry", "resuming"), ("connection", "reconnected"),
        ] {
            let mut packet = json!({"type": kind, "subtype": phase, "attempt": 1});
            assert!(stream.normalize_line("s", "r", &packet.to_string()).is_err());
            packet["session_id"] = json!("s");
            assert!(stream.normalize_line("s", "r", &packet.to_string()).unwrap().is_empty());
            packet["subtype"] = json!("unknown");
            assert!(stream.normalize_line("s", "r", &packet.to_string()).is_err());
        }
        let failure = r#"{"type":"error","message":"Connection failed","session_id":"s"}"#;
        let events = stream.normalize_line("s", "r", failure).unwrap();
        assert_eq!(events[0].event_type, "error");
        assert_eq!(events[0].message.as_deref(), Some("Connection failed"));
    }

    #[test]
    fn cursor_task_notifications_close_only_the_matching_work_without_chat_rows() {
        let mut stream = CursorStreamNormalizer::default();
        for id in [json!(7), json!("agent-2")] {
            let call = json!({
                "type":"tool_call", "subtype":"completed", "session_id":"s", "call_id":format!("call-{id}"),
                "tool_call":{"shellToolCall":{"result":{"success":{"backgroundReason":"USER_REQUESTED","shellId":id}}}}
            });
            let events = stream.normalize_line("s", "r", &call.to_string()).unwrap();
            assert_eq!(events[0].event_type, "tool_finished");
        }
        assert!(stream.normalize_line("s", "r", r#"{"type":"system","subtype":"task_notification","task_id":7}"#).is_err());
        assert_eq!(stream.background_tasks.len(), 2);
        for (id, still_open) in [(json!(7), true), (json!(7), true), (json!("agent-2"), false)] {
            let notice = json!({"type":"system","subtype":"task_notification","session_id":"s","task_id":id});
            assert!(stream.normalize_line("s", "r", &notice.to_string()).unwrap().is_empty());
            assert_eq!(stream.has_open_work(), still_open);
        }
    }

    #[test]
    fn astra_tool_events_keep_one_id_and_do_not_request_approval() {
        let mut stream = CursorStreamNormalizer::default();
        let mut line = json!({
            "type":"tool_call", "subtype":"started", "call_id":"call_A1\nfc_B2",
            "session_id":"abc-4293-def", "tool_call":{"readToolCall":{"args":{"path":"note.txt"}}}
        });
        let start = stream.normalize_line("s", "r", &line.to_string()).unwrap();
        let mut other = line.clone();
        other["call_id"] = json!("call_A1:fc_B2");
        other["tool_call"]["readToolCall"]["args"]["path"] = json!("second.txt");
        let literal = stream.normalize_line("s", "r", &other.to_string()).unwrap();
        assert_ne!(start[0].tool_id, literal[0].tool_id);
        line["subtype"] = json!("completed");
        line["tool_call"]["readToolCall"]["result"] = json!({"success":{"content":"approval required"}});
        let end = stream.normalize_line("s", "r", &line.to_string()).unwrap();
        assert_eq!(start[0].tool_id.as_deref(), Some("call_A1:fc_B2"));
        assert_eq!(end[0].tool_id, start[0].tool_id);
        assert_eq!(end[0].is_error, Some(false));
        assert_eq!(end[0].tool.as_ref().unwrap()["input"]["path"], "note.txt");
        assert!(stream.has_open_work());
        line["call_id"] = other["call_id"].clone();
        let end = stream.normalize_line("s", "r", &line.to_string()).unwrap();
        assert_eq!(end[0].tool.as_ref().unwrap()["input"]["path"], "second.txt");
        assert!(!stream.has_open_work());
        for invalid in ["call_\nfc_a", "call_a\nfc_", "call_a\nfc_x\ny", "id\nother", "a\tb"] {
            assert!(canonical_call_id(Some(&json!(invalid))).is_err());
        }
    }

    #[test]
    fn cursor_parse_failures_do_not_turn_tool_payloads_into_control_messages() {
        let unknown = r#"{"type":"future","session_id":"abc-4293-def","payload":"approval required, rate limit"}"#;
        assert!(!cursor_approval_request_text(unknown));
        assert_eq!(cursor_retriable_stream_error(unknown), None);
        assert_eq!(cursor_retriable_stream_error("session abc-4293-def"), None);
        assert!(cursor_approval_request_text(r#"{"type":"permission_request"}"#));
        assert!(cursor_approval_request_text("Approve this command?"));
        assert!(cursor_retriable_stream_error("HTTP 429 Too Many Requests").is_some());
    }

    #[test]
    fn command_env_ndjson_parser_and_recovery_work() {
        let cmd = build_cursor_command(&CursorCommandOptions { cursor_bin: "cursor-agent".into(), resume_session_id: Some("cs1".into()), model: Some("claude-4".into()), permission_mode: Some("plan".into()), single_turn: true, ..Default::default() });
        assert!(cmd.contains(&"--trust".to_string()) && cmd.contains(&"--single-turn".to_string()) && cmd.windows(2).any(|w| w == ["--mode", "plan"]));
        assert!(!cmd.contains(&"--force".to_string()) && !cmd.contains(&"--approve-mcps".to_string()));
        let full_cmd = build_cursor_command(&CursorCommandOptions { cursor_bin: "cursor-agent".into(), ..Default::default() });
        assert!(full_cmd.contains(&"--trust".to_string()) && full_cmd.contains(&"--force".to_string()) && full_cmd.contains(&"--approve-mcps".to_string()) && full_cmd.windows(2).any(|w| w == ["--sandbox", "disabled"]));
        let dir = tempfile::tempdir().unwrap();
        let env = build_cursor_subprocess_env(vec![("HOME".into(), "/Users/u".into()), ("AGENTSDOCK_TOKEN".into(), "secret".into()), ("SHELL".into(), "/bin/sh".into())], dir.path());
        assert!(!env.contains_key("AGENTSDOCK_TOKEN") && env["GIT_SSH_COMMAND"].contains("ConnectTimeout=8") && env["GIT_CONFIG_PARAMETERS"].contains("http.lowSpeedTime=20") && env["SHELL"].contains("cursor-shell"));

        let mut n = CursorStreamNormalizer::default();
        assert_eq!(n.normalize_line("s1", "r1", r#"{"type":"system","subtype":"init","session_id":"c1"}"#).unwrap()[0].event_type, "provider_session");
        assert_eq!(n.normalize_line("s1", "r1", r#"{"type":"thinking","subtype":"delta","session_id":"c1","text":"hmm "}"#).unwrap()[0].event_type, "reasoning_delta");
        assert_eq!(n.normalize_line("s1", "r1", r#"{"type":"thinking","subtype":"completed","session_id":"c1"}"#).unwrap()[0].text.as_deref(), Some("hmm"));
        assert_eq!(n.normalize_line("s1", "r1", r#"{"type":"assistant","session_id":"c1","message":{"content":[{"type":"text","text":"Hi"}]}}"#).unwrap()[0].event_type, "assistant_text");
        let ts = n.normalize_line("s1", "r1", r#"{"type":"tool_call","subtype":"started","call_id":"k1","tool_call":{"shellToolCall":{"args":{"command":"ls"}}}}"#).unwrap();
        assert_eq!((ts[0].event_type.as_str(), ts[0].tool_id.as_deref()), ("tool_started", Some("k1")));
        let rej = n.normalize_line("s1", "r1", r#"{"type":"tool_call","subtype":"completed","call_id":"k1","tool_call":{"shellToolCall":{"result":{"rejected":{"reason":"denied"}}}}}"#).unwrap();
        assert_eq!((rej[0].is_error, rej[0].extra["rejected"].as_bool()), (Some(true), Some(true)));
        let nc = n.normalize_line("s1", "r1", r#"{"type":"tool_call","subtype":"completed","call_id":"k2","tool_call":{"prToolCall":{"result":{"needsConfirmation":{}}}}}"#).unwrap();
        assert_eq!(nc[0].extra["needs_confirmation"], json!(true));
        let fin = n.normalize_line("s1", "r1", r#"{"type":"result","subtype":"success","is_error":false,"session_id":"c1","result":"ok","usage":{"inputTokens":10,"outputTokens":5}}"#).unwrap();
        assert_eq!((fin[0].event_type.as_str(), fin[0].extra["usage"]["input_tokens"].as_u64()), ("turn_finished", Some(10)));
        assert!(n.normalize_line("s1", "r1", r#"{"type":"result","subtype":"success","is_error":true,"session_id":"c1"}"#).is_err());

        let mut rc = CursorRecoveryController { max_passes: 1, ..Default::default() };
        assert!(matches!(rc.on_pass_outcome(false, true, false, "ceil"), CursorRecoveryAction::ContinuePass { pass: 1, single_turn: true, .. }));
        assert!(matches!(rc.on_pass_outcome(false, true, false, "ceil"), CursorRecoveryAction::EscalateCutoff { .. }));
    }

    #[tokio::test]
    async fn md5_history_copy_migration_and_cursor_routes() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("cursor");
        let src_dir = cursor_session_dir(&cfg, "/repo/a", "cur_1");
        std::fs::create_dir_all(&src_dir).unwrap();
        let conn = Connection::open(src_dir.join("store.db")).unwrap();
        conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT); CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);").unwrap();
        let meta_hex = hex::encode(serde_json::to_vec(&json!({"agentId":"cur_1","latestRootBlobId":"blob_2"})).unwrap());
        conn.execute("INSERT INTO meta (key, value) VALUES ('0', ?1)", [meta_hex]).unwrap();
        conn.execute("INSERT INTO blobs (id, data) VALUES ('blob_1', X'01'), ('blob_2', X'02')", []).unwrap();
        std::fs::write(src_dir.join("meta.json"), r#"{"cwd":"/repo/a"}"#).unwrap();

        let copied = copy_cursor_session(&cfg, "cur_1", "cur_fork", "/repo/b", Some("/repo/a"), Some("blob_1")).unwrap();
        let c2 = Connection::open(copied.join("store.db")).unwrap();
        let integrity: String = c2.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
        assert_eq!(integrity, "ok");
        let raw: String = c2.query_row("SELECT value FROM meta WHERE key = '0'", [], |r| r.get(0)).unwrap();
        let parsed: Value = serde_json::from_slice(&hex::decode(raw).unwrap()).unwrap();
        assert_eq!((parsed["agentId"].as_str(), parsed["latestRootBlobId"].as_str()), (Some("cur_fork"), Some("blob_1")));
        let migrated = migrate_cursor_workspace_bucket(&cfg, "/repo/b", "/repo/c", "cur_fork").unwrap();
        assert!(migrated.join("store.db").is_file());

        let store = Arc::new(ServerStore::open(dir.path().join("s.sqlite3").to_str().unwrap(), "hub".into(), "tok".into()).unwrap());
        let sess = store.create_session(None, "Cur".into(), Backend::Cursor, None, None, None, None).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(listener, router(store)).await; });
        let cli = reqwest::Client::new();
        let put_r = cli.put(format!("http://{addr}/api/sessions/{}/cursor/goal", sess.id)).header("X-AgentsDock-Token", "tok").json(&json!({"action":"start","objective":"Fix bugs"})).send().await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(put_r["goal"]["status"], "active");
        let rt = cli.get(format!("http://{addr}/api/sessions/{}/cursor/runtime", sess.id)).header("X-AgentsDock-Token", "tok").send().await.unwrap().json::<Value>().await.unwrap();
        assert_eq!((rt["available"].as_bool(), rt["features"]["goals"].as_bool()), (Some(true), Some(true)));
        let del = cli.delete(format!("http://{addr}/api/sessions/{}/cursor/goal", sess.id)).header("X-AgentsDock-Token", "tok").send().await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(del["goal"]["status"], "complete");
    }

    #[test]
    fn copy_cursor_session_preserves_wal_under_active_writer_and_slug_matches_python() {
        assert_eq!(
            cursor_project_slug("/mnt/oci-lustre/jingwang/PROJECTS/N2/herorun_launch_dev"),
            "mnt-oci-lustre-jingwang-PROJECTS-N2-herorun-launch-dev"
        );
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("cursor");
        let work = dir.path().join("repo");
        std::fs::create_dir_all(&work).unwrap();
        let work_canon = std::fs::canonicalize(&work).unwrap().to_string_lossy().to_string();
        let src_dir = cursor_session_dir(&cfg, &work_canon, "cur_wal");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src_db = src_dir.join("store.db");
        let writer = Connection::open(&src_db).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
                 CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);",
            )
            .unwrap();
        let meta_hex = hex::encode(
            serde_json::to_vec(&json!({"agentId":"cur_wal","latestRootBlobId":"blob_wal"})).unwrap(),
        );
        writer
            .execute("INSERT INTO meta (key, value) VALUES ('0', ?1)", [&meta_hex])
            .unwrap();
        writer
            .execute("INSERT INTO blobs (id, data) VALUES ('blob_wal', X'DEADBEEF')", [])
            .unwrap();
        std::fs::write(src_dir.join("meta.json"), json!({"cwd": &work_canon}).to_string()).unwrap();

        // Hold an active write transaction with a non-empty WAL to simulate a live main turn.
        writer.execute_batch("BEGIN IMMEDIATE; INSERT INTO blobs (id, data) VALUES ('uncommitted', X'AA');").unwrap();
        assert!(sqlite_sidecar_non_empty(&src_db, "-wal"));

        // Cross-bucket fallback should still find cur_wal even when source_cwd points elsewhere.
        let copied = copy_cursor_session(
            &cfg,
            "cur_wal",
            "cur_wal_copy",
            &work_canon,
            Some("/nonexistent/stale/cwd"),
            None,
        )
        .unwrap();
        let copy_conn = Connection::open_with_flags(
            copied.join("store.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let integrity: String = copy_conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        let raw: String = copy_conn
            .query_row("SELECT value FROM meta WHERE key = '0'", [], |r| r.get(0))
            .unwrap();
        let parsed: Value = serde_json::from_slice(&hex::decode(raw).unwrap()).unwrap();
        assert_eq!(parsed["agentId"].as_str(), Some("cur_wal_copy"));
        assert_eq!(parsed["latestRootBlobId"].as_str(), Some("blob_wal"));
        let committed_blob: Vec<u8> = copy_conn
            .query_row("SELECT data FROM blobs WHERE id = 'blob_wal'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(committed_blob, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        let has_uncommitted: bool = copy_conn
            .query_row("SELECT EXISTS(SELECT 1 FROM blobs WHERE id = 'uncommitted')", [], |r| r.get(0))
            .unwrap();
        assert!(!has_uncommitted);

        // Live main writer must remain completely undisturbed and able to commit.
        writer.execute_batch("COMMIT;").unwrap();
        let orig_meta: String = writer
            .query_row("SELECT value FROM meta WHERE key = '0'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(orig_meta, meta_hex);
    }

    #[test]
    fn cursor_latest_root_blob_resolves_symlink_and_prompt_roots_maps_turns() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("cursor-cfg");
        let real_work = dir.path().join("real-work");
        std::fs::create_dir_all(&real_work).unwrap();
        let real_cwd = std::fs::canonicalize(&real_work).unwrap().to_string_lossy().to_string();
        #[cfg(unix)]
        let link_cwd = {
            let link = dir.path().join("link-work");
            std::os::unix::fs::symlink(&real_work, &link).unwrap();
            link.to_string_lossy().to_string()
        };
        #[cfg(not(unix))]
        let link_cwd = real_cwd.clone();

        let cid = "22222222-3333-4444-8555-666666666666";
        let src_dir = cursor_session_dir(&cfg, &real_cwd, cid);
        std::fs::create_dir_all(&src_dir).unwrap();
        let conn = Connection::open(src_dir.join("store.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);",
        )
        .unwrap();

        let mk_id = |b: u8| -> ([u8; 32], String) {
            let arr = [b; 32];
            (arr, hex::encode(arr))
        };
        let (sys_b, sys_h) = mk_id(0x01);
        let (ctx_b, ctx_h) = mk_id(0x02);
        let (u1_b, u1_h) = mk_id(0x03);
        let (a1_b, a1_h) = mk_id(0x04);
        let (u2_b, u2_h) = mk_id(0x05);
        let (a2_b, a2_h) = mk_id(0x06);

        let pack_root = |entries: &[[u8; 32]]| -> Vec<u8> {
            let mut out = Vec::with_capacity(entries.len() * 34);
            for e in entries {
                out.push(0x0a);
                out.push(0x20);
                out.extend_from_slice(e);
            }
            out
        };
        let root_after_t1 = pack_root(&[sys_b, ctx_b, u1_b, a1_b]);
        let root_after_t2 = pack_root(&[sys_b, ctx_b, u1_b, a1_b, u2_b, a2_b]);
        let root1_id = "aa".repeat(32);
        let root2_id = "bb".repeat(32);

        let meta_hex = hex::encode(
            serde_json::to_vec(&json!({"agentId": cid, "latestRootBlobId": &root2_id})).unwrap(),
        );
        conn.execute("INSERT INTO meta (key, value) VALUES ('0', ?1)", [&meta_hex]).unwrap();
        for (id, payload) in [
            (sys_h, json!({"role": "system", "content": "sys"}).to_string().into_bytes()),
            (ctx_h, json!({"role": "user", "content": [{"type": "text", "text": "workspace"}]}).to_string().into_bytes()),
            (u1_h, json!({"role": "user", "content": [{"type": "text", "text": "<timestamp>2026-12-09</timestamp>\n<user_query>\n[Current user prompt]\nfirst prompt\n</user_query>"}]}).to_string().into_bytes()),
            (a1_h, json!({"role": "assistant", "content": [{"type": "text", "text": "done 1"}]}).to_string().into_bytes()),
            (u2_h, json!({"role": "user", "content": [{"type": "text", "text": "<user_query>\n[Current user prompt]\nsecond prompt\n</user_query>\n"}]}).to_string().into_bytes()),
            (a2_h, json!({"role": "assistant", "content": [{"type": "text", "text": "done 2"}]}).to_string().into_bytes()),
            (root1_id.clone(), root_after_t1),
            (root2_id.clone(), root_after_t2),
        ] {
            conn.execute("INSERT INTO blobs (id, data) VALUES (?1, ?2)", rusqlite::params![id, payload]).unwrap();
        }
        drop(conn);

        // Symlinked cwd must still find store.db and return latestRootBlobId.
        assert_eq!(
            cursor_latest_root_blob_id(&cfg, &link_cwd, cid, None).as_deref(),
            Some(root2_id.as_str())
        );
        // Cross-bucket fallback with stale cwd must also resolve.
        assert_eq!(
            cursor_latest_root_blob_id(&cfg, "/nonexistent/moved/cwd", cid, None).as_deref(),
            Some(root2_id.as_str())
        );

        let prompts = cursor_prompt_roots(&cfg, &link_cwd, cid, None).unwrap();
        assert_eq!(
            prompts,
            vec![
                ("[Current user prompt]\nfirst prompt".to_string(), Some(String::new())),
                ("[Current user prompt]\nsecond prompt".to_string(), Some(root1_id)),
            ]
        );
    }
}
