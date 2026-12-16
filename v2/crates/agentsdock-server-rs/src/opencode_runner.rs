use crate::process_guard::build_scrubbed_env;
use crate::store::ServerStore;
use agentsdock_proto::{Backend, Event};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;
use uuid::Uuid;

mod canvas;
pub(crate) use canvas::run_canvas_comment;

pub const OPENCODE_PERMISSION_MODES: &[&str] = &["default", "full_access", "plan"];
pub const OPENCODE_MUTATING_TOOLS: &[&str] = &["bash", "write", "edit", "patch"];
pub const OPENCODE_DELEGATION_TOOL: &str = "task";
pub const OPENCODE_UNAVAILABLE_TOOL_NAME: &str = "invalid";
const OPENCODE_RESUME_FAILURE_MARKERS: &[&str] = &["session not found", "no such session"];

/// Generate a 256-bit cryptographically random one-turn primary agent config key (`agentsdock-turn-<64 hex>`).
pub fn new_opencode_enforced_agent_name() -> String {
    let mut bytes = [0u8; 32];
    let filled_os = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .is_ok();
    if !filled_os {
        let mut h = Sha256::new();
        for _ in 0..3 { h.update(Uuid::new_v4().as_bytes()); }
        bytes.copy_from_slice(&h.finalize());
    }
    format!("agentsdock-turn-{}", hex::encode(bytes))
}

pub fn is_valid_enforced_agent_name(name: &str) -> bool {
    name.strip_prefix("agentsdock-turn-")
        .map(|rest| rest.len() == 64 && rest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .unwrap_or(false)
}

fn valid_opencode_session_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 256 && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b':' | b'-'))
}

fn valid_opencode_call_id(s: &str) -> bool {
    !s.is_empty() && s == s.trim() && s.len() <= 240 && !s.bytes().any(|b| b < 32 || b == 127)
}

pub fn opencode_permission_config(mode: &str) -> Option<BTreeMap<String, String>> {
    match mode {
        "full_access" => Some(OPENCODE_MUTATING_TOOLS.iter().map(|&t| (t.to_string(), "allow".to_string())).collect()),
        "plan" => {
            let mut m: BTreeMap<String, String> = OPENCODE_MUTATING_TOOLS.iter().map(|&t| (t.to_string(), "deny".to_string())).collect();
            m.insert(OPENCODE_DELEGATION_TOOL.into(), "deny".into());
            Some(m)
        }
        _ => None,
    }
}

/// Build `OPENCODE_CONFIG_CONTENT` enforcing `plan`/`full_access`/selected-skill rules under a 256-bit random primary agent.
pub fn build_opencode_env_overrides(
    mode: &str,
    existing_config: Option<&str>,
    instruction_paths: &[String],
    deny_skill_tool: bool,
    enforced_agent_name: Option<&str>,
) -> Result<BTreeMap<String, String>> {
    let mut enforced_perms = opencode_permission_config(mode).unwrap_or_default();
    if deny_skill_tool {
        enforced_perms.insert("skill".into(), "deny".into());
        enforced_perms.insert(OPENCODE_DELEGATION_TOOL.into(), "deny".into());
    }
    if !enforced_perms.is_empty() {
        let name = enforced_agent_name.unwrap_or("");
        if !is_valid_enforced_agent_name(name) {
            bail!("OpenCode enforced turns require a valid 256-bit one-turn agent name");
        }
    } else if enforced_agent_name.is_some() {
        bail!("OpenCode default turns cannot select an enforced agent");
    }

    let mut norm_instructions = Vec::new();
    for raw in instruction_paths {
        let clean = raw.trim();
        if clean.is_empty() || clean.contains('\0') || !Path::new(clean).is_absolute() {
            bail!("OpenCode instruction paths must be absolute files");
        }
        if !norm_instructions.iter().any(|x| x == clean) { norm_instructions.push(clean.to_string()); }
    }
    if enforced_perms.is_empty() && norm_instructions.is_empty() {
        return Ok(BTreeMap::new());
    }

    let mut config: serde_json::Map<String, Value> = match existing_config {
        Some(raw) => match serde_json::from_str::<Value>(raw)? {
            Value::Object(map) => map,
            _ => bail!("existing OpenCode inline config must be a JSON object"),
        },
        None => serde_json::Map::new(),
    };

    if !enforced_perms.is_empty() {
        let name = enforced_agent_name.unwrap();
        let mut agents = match config.get("agent") {
            None => serde_json::Map::new(),
            Some(Value::Object(m)) => m.clone(),
            _ => bail!("existing OpenCode inline agents must be a JSON object"),
        };
        agents.insert(name.into(), json!({
            "description": "AgentsDock one-turn permission boundary",
            "mode": "primary",
            "permission": enforced_perms,
        }));
        config.insert("agent".into(), Value::Object(agents));
    }
    if !norm_instructions.is_empty() {
        let mut merged: Vec<String> = match config.get("instructions") {
            None => Vec::new(),
            Some(Value::Array(arr)) => arr.iter().map(|v| v.as_str().map(ToString::to_string).ok_or_else(|| anyhow::anyhow!("instructions must be strings"))).collect::<Result<_>>()?,
            _ => bail!("existing OpenCode inline instructions must be a string array"),
        };
        for p in norm_instructions { if !merged.contains(&p) { merged.push(p); } }
        config.insert("instructions".into(), json!(merged));
    }
    let mut out = BTreeMap::new();
    out.insert("OPENCODE_CONFIG_CONTENT".into(), serde_json::to_string(&Value::Object(config))?);
    Ok(out)
}

pub fn build_opencode_subprocess_env<I: IntoIterator<Item = (String, String)>>(
    base: I,
    mode: &str,
    instruction_paths: &[String],
    deny_skill_tool: bool,
    enforced_agent_name: Option<&str>,
) -> Result<BTreeMap<String, String>> {
    let mut env = build_scrubbed_env(base);
    let existing = env.get("OPENCODE_CONFIG_CONTENT").cloned();
    let overrides = build_opencode_env_overrides(mode, existing.as_deref(), instruction_paths, deny_skill_tool, enforced_agent_name)?;
    env.extend(overrides);
    Ok(env)
}

#[derive(Debug, Clone, Default)]
pub struct OpenCodeCommandOptions {
    pub opencode_bin: String,
    pub workdir: Option<String>,
    pub resume_session_id: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub attachment_paths: Vec<String>,
    pub enforced_agent_name: Option<String>,
    pub force_fork: bool,
}

/// Hardened OpenCode argv builder: `--dir`, `--variant`, `--file`, `-s <id> --fork`, stdin prompt (never argv).
pub fn build_opencode_command(opts: &OpenCodeCommandOptions) -> Result<Vec<String>> {
    let bin = if opts.opencode_bin.trim().is_empty() { "opencode".into() } else { opts.opencode_bin.clone() };
    let mut cmd = vec![bin, "run".into(), "--format".into(), "json".into()];
    if let Some(dir) = opts.workdir.as_deref().map(str::trim).filter(|s| !s.is_empty()) { cmd.extend(["--dir".into(), dir.into()]); }
    if let Some(sid) = opts.resume_session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if !valid_opencode_session_id(sid) { bail!("invalid OpenCode resume session id"); }
        cmd.extend(["-s".into(), sid.into()]);
        if opts.enforced_agent_name.is_some() || opts.force_fork { cmd.push("--fork".into()); }
    }
    if let Some(m) = opts.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) { cmd.extend(["-m".into(), m.into()]); }
    if let Some(v) = opts.effort.as_deref().map(str::trim).filter(|s| !s.is_empty()) { cmd.extend(["--variant".into(), v.into()]); }
    if let Some(agent) = opts.enforced_agent_name.as_deref() {
        if !is_valid_enforced_agent_name(agent) { bail!("invalid OpenCode one-turn agent name"); }
        cmd.extend(["--agent".into(), agent.into()]);
    }
    for raw in &opts.attachment_paths {
        let clean = raw.trim();
        if clean.is_empty() || clean.contains('\0') || !Path::new(clean).is_absolute() {
            bail!("OpenCode attachment paths must be absolute files");
        }
        cmd.extend(["--file".into(), clean.into()]);
    }
    Ok(cmd)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCodeParseError(pub String);
impl std::fmt::Display for OpenCodeParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "{}", self.0) }
}
impl std::error::Error for OpenCodeParseError {}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct OpenCodeUsage {
    #[serde(default)] pub input_tokens: u64,
    #[serde(default)] pub output_tokens: u64,
    #[serde(default)] pub reasoning_tokens: u64,
    #[serde(default)] pub total_tokens: u64,
    #[serde(default)] pub cache_read_tokens: u64,
    #[serde(default)] pub cache_write_tokens: u64,
    #[serde(default)] pub cost: f64,
}

pub fn normalize_opencode_usage(tokens: Option<&Value>, cost: Option<&Value>) -> OpenCodeUsage {
    let mut u = OpenCodeUsage::default();
    let get_u64 = |m: &serde_json::Map<String, Value>, k: &str| m.get(k).and_then(|v| v.as_u64()).filter(|&n| n <= i32::MAX as u64).unwrap_or(0);
    if let Some(t) = tokens.and_then(|v| v.as_object()) {
        u.input_tokens = get_u64(t, "input");
        u.output_tokens = get_u64(t, "output");
        u.reasoning_tokens = get_u64(t, "reasoning");
        u.total_tokens = get_u64(t, "total");
        if let Some(c) = t.get("cache").and_then(|v| v.as_object()) {
            u.cache_read_tokens = get_u64(c, "read");
            u.cache_write_tokens = get_u64(c, "write");
        }
    }
    if let Some(c) = cost.and_then(|v| v.as_f64()).filter(|c| c.is_finite() && *c >= 0.0 && *c < 1_000_000.0) {
        u.cost = c;
    }
    u
}

pub fn merge_opencode_usage(total: &OpenCodeUsage, step: &OpenCodeUsage) -> OpenCodeUsage {
    OpenCodeUsage {
        input_tokens: total.input_tokens.saturating_add(step.input_tokens),
        output_tokens: total.output_tokens.saturating_add(step.output_tokens),
        reasoning_tokens: total.reasoning_tokens.saturating_add(step.reasoning_tokens),
        total_tokens: total.total_tokens.saturating_add(step.total_tokens),
        cache_read_tokens: total.cache_read_tokens.saturating_add(step.cache_read_tokens),
        cache_write_tokens: total.cache_write_tokens.saturating_add(step.cache_write_tokens),
        cost: total.cost + step.cost,
    }
}

pub fn extract_opencode_error_message(error: &Value) -> String {
    if let Some(s) = error.as_str() { return s.to_string(); }
    let Some(obj) = error.as_object() else { return String::new(); };
    let msg = obj.get("data").and_then(|d| d.get("message")).and_then(|m| m.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| obj.get("message").and_then(|m| m.as_str()).filter(|s| !s.is_empty()))
        .unwrap_or("");
    let name = obj.get("name").and_then(|n| n.as_str()).unwrap_or("");
    match (!name.is_empty(), !msg.is_empty()) {
        (true, true) => format!("{name}: {msg}"),
        (false, true) => msg.into(),
        (true, false) => name.into(),
        (false, false) => String::new(),
    }
}

#[derive(Debug, Clone)]
pub struct OpenCodeParsedLine {
    pub provider_session_id: Option<String>,
    pub event: Option<Event>,
    pub step_finish_reason: Option<String>,
    pub step_usage: Option<OpenCodeUsage>,
}

/// Strict OpenCode `--format json` event normalizer.
pub fn normalize_opencode_stream_event(session_id: &str, run_id: &str, raw_line: &str) -> Result<Option<OpenCodeParsedLine>, OpenCodeParseError> {
    // Canvas must validate the fork ID even on step_start, which isn't a main-chat event.
    Ok(normalize_opencode_stream_record(session_id, run_id, raw_line)?
        .filter(|record| record.event.is_some() || record.step_finish_reason.is_some()))
}

fn normalize_opencode_stream_record(session_id: &str, run_id: &str, raw_line: &str) -> Result<Option<OpenCodeParsedLine>, OpenCodeParseError> {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() { return Ok(None); }
    let v: Value = serde_json::from_str(trimmed).map_err(|_| OpenCodeParseError("OpenCode stream line is not valid JSON".into()))?;
    let Some(obj) = v.as_object() else { return Err(OpenCodeParseError("OpenCode stream line must be a JSON object".into())); };
    let etype = obj.get("type").and_then(|t| t.as_str()).ok_or_else(|| OpenCodeParseError("missing OpenCode event type".into()))?;
    let parse_sid = |val: Option<&Value>| -> Result<Option<String>, OpenCodeParseError> {
        match val {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if valid_opencode_session_id(s.trim()) => Ok(Some(s.trim().into())),
            _ => Err(OpenCodeParseError("invalid OpenCode sessionID".into())),
        }
    };
    let top_sid = parse_sid(obj.get("sessionID"))?;
    let base = |t: &str| Event { session_id: session_id.into(), event_type: t.into(), run_id: Some(run_id.into()), backend: Some(Backend::OpenCode), ..Default::default() };

    if etype == "error" {
        let mut ev = base("error");
        ev.message = Some(extract_opencode_error_message(obj.get("error").unwrap_or(&Value::Null)));
        return Ok(Some(OpenCodeParsedLine { provider_session_id: top_sid, event: Some(ev), step_finish_reason: None, step_usage: None }));
    }
    let part = obj.get("part").and_then(|p| p.as_object()).ok_or_else(|| OpenCodeParseError("OpenCode event missing part payload".into()))?;
    let part_sid = parse_sid(part.get("sessionID"))?;
    if let (Some(a), Some(b)) = (&top_sid, &part_sid) {
        if a != b { return Err(OpenCodeParseError("OpenCode event and part carry different sessionIDs".into())); }
    }
    let psid = top_sid.or(part_sid);
    let expected_part = match etype {
        "step_start" => Some("step-start"), "text" => Some("text"), "reasoning" => Some("reasoning"),
        "tool_use" => Some("tool"), "step_finish" => Some("step-finish"), _ => None,
    };
    if let (Some(exp), Some(actual)) = (expected_part, part.get("type").and_then(|x| x.as_str())) {
        if actual != exp { return Err(OpenCodeParseError("OpenCode event type disagrees with part.type".into())); }
    }
    match etype {
        "step_start" => Ok(Some(OpenCodeParsedLine { provider_session_id: psid, event: None, step_finish_reason: None, step_usage: None })),
        "text" => {
            let text = part.get("text").and_then(|x| x.as_str()).ok_or_else(|| OpenCodeParseError("OpenCode text must be a string".into()))?;
            let mut ev = base("assistant_text");
            ev.text = Some(text.into());
            Ok(Some(OpenCodeParsedLine { provider_session_id: psid, event: Some(ev), step_finish_reason: None, step_usage: None }))
        }
        "reasoning" => {
            let text = part.get("text").and_then(|x| x.as_str()).ok_or_else(|| OpenCodeParseError("OpenCode reasoning must be a string".into()))?;
            let mut ev = base("reasoning_summary");
            ev.text = Some(text.into());
            ev.phase = Some("summary".into());
            Ok(Some(OpenCodeParsedLine { provider_session_id: psid, event: Some(ev), step_finish_reason: None, step_usage: None }))
        }
        "tool_use" => {
            let tool_name = part.get("tool").and_then(|x| x.as_str()).filter(|s| !s.is_empty()).unwrap_or("tool");
            let call_id = part.get("callID").and_then(|x| x.as_str()).filter(|s| valid_opencode_call_id(s))
                .ok_or_else(|| OpenCodeParseError("invalid OpenCode tool callID".into()))?;
            let state = part.get("state").and_then(|x| x.as_object()).ok_or_else(|| OpenCodeParseError("tool_use missing state".into()))?;
            let status = state.get("status").and_then(|x| x.as_str()).unwrap_or("");
            let input = state.get("input").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
            let tool_obj = json!({ "id": call_id, "name": tool_name, "title": tool_name, "input": input });
            let (ev_type, output, is_err, exit_code) = if tool_name == OPENCODE_UNAVAILABLE_TOOL_NAME {
                ("tool_rejected", state.get("output").and_then(|x| x.as_str()).map(ToString::to_string), Some(true), Some(1))
            } else {
                match status {
                    "pending" | "running" => ("tool_started", None, None, None),
                    "completed" => ("tool_finished", state.get("output").map(|v| v.as_str().map(ToString::to_string).unwrap_or_else(|| v.to_string())), Some(false), Some(0)),
                    "invalid" | "denied" => ("tool_rejected", state.get("error").and_then(|x| x.as_str()).map(ToString::to_string), Some(true), Some(1)),
                    "error" => ("tool_failed", state.get("error").and_then(|x| x.as_str()).map(ToString::to_string), Some(true), Some(1)),
                    _ => return Err(OpenCodeParseError(format!("unrecognized OpenCode tool status: {status}"))),
                }
            };
            let mut ev = base(ev_type);
            (ev.tool_id, ev.tool, ev.tool_name, ev.tool_input, ev.output, ev.is_error, ev.exit_code) =
                (Some(call_id.into()), Some(tool_obj), Some(tool_name.into()), Some(input), output, is_err, exit_code);
            Ok(Some(OpenCodeParsedLine { provider_session_id: psid, event: Some(ev), step_finish_reason: None, step_usage: None }))
        }
        "step_finish" => {
            let reason = part.get("reason").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty())
                .ok_or_else(|| OpenCodeParseError("step_finish reason must be nonempty".into()))?;
            let usage = normalize_opencode_usage(part.get("tokens"), part.get("cost"));
            Ok(Some(OpenCodeParsedLine { provider_session_id: psid, event: None, step_finish_reason: Some(reason.into()), step_usage: Some(usage) }))
        }
        _ => Err(OpenCodeParseError(format!("unrecognized OpenCode stream event type: {etype}"))),
    }
}

pub fn strip_opencode_ansi(text: &str) -> String {
    let (mut out, mut chars) = (String::with_capacity(text.len()), text.chars().peekable());
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for ch in chars.by_ref() { if ch.is_ascii_alphabetic() { break; } }
        } else { out.push(c); }
    }
    out
}

pub fn opencode_stderr_diagnostic(stderr: &str) -> String {
    let clean = strip_opencode_ansi(stderr);
    let lines: Vec<&str> = clean.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.is_empty() { return String::new(); }
    let start = lines.len().saturating_sub(3);
    let joined = lines[start..].join(" / ");
    joined.chars().take(500).collect()
}

pub fn is_opencode_resume_failure(stderr: &str) -> bool {
    let lower = strip_opencode_ansi(stderr).to_ascii_lowercase();
    OPENCODE_RESUME_FAILURE_MARKERS.iter().any(|m| lower.contains(m))
}

/// Quarantine a missing OpenCode session id and emit durable `provider_session_reset`.
pub fn quarantine_missing_opencode_session(
    store: &ServerStore, session_id: &str, run_id: &str, dead_provider_id: &str, reason: &str,
) -> Result<Event> {
    let _ = store.patch_session(session_id, &json!({ "provider_session_id": Value::Null, "opencode_session_id": Value::Null }));
    let mut ev = Event {
        event_type: "provider_session_reset".into(), run_id: Some(run_id.into()),
        backend: Some(Backend::OpenCode), message: Some(reason.into()), ..Default::default()
    };
    ev.extra.insert("previous_provider_session_id".into(), json!(dead_provider_id));
    ev.extra.insert("reason".into(), json!(reason));
    store.append_event(session_id, ev, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforced_agent_config_command_and_secret_scrubbing() {
        let agent = new_opencode_enforced_agent_name();
        assert!(is_valid_enforced_agent_name(&agent));
        let env = build_opencode_subprocess_env(
            vec![("AGENTSDOCK_TOKEN".into(), "secret".into()), ("HOME".into(), "/Users/u".into())],
            "plan", &["/tmp/instr.md".into()], true, Some(&agent),
        ).unwrap();
        assert!(!env.contains_key("AGENTSDOCK_TOKEN"));
        let cfg: Value = serde_json::from_str(&env["OPENCODE_CONFIG_CONTENT"]).unwrap();
        assert_eq!(cfg["agent"][&agent]["mode"], "primary");
        assert_eq!(cfg["agent"][&agent]["permission"]["bash"], "deny");
        assert_eq!(cfg["agent"][&agent]["permission"]["task"], "deny");
        assert_eq!(cfg["agent"][&agent]["permission"]["skill"], "deny");
        assert_eq!(cfg["instructions"][0], "/tmp/instr.md");

        let cmd = build_opencode_command(&OpenCodeCommandOptions {
            opencode_bin: "opencode".into(), workdir: Some("/repo".into()), resume_session_id: Some("ses_123".into()),
            model: Some("anthropic/claude".into()), effort: Some("high".into()),
            attachment_paths: vec!["/tmp/a.png".into()], enforced_agent_name: Some(agent.clone()), force_fork: false,
        }).unwrap();
        assert!(cmd.windows(2).any(|w| w == ["--dir", "/repo"]));
        assert!(cmd.windows(2).any(|w| w == ["--variant", "high"]));
        assert!(cmd.windows(2).any(|w| w == ["--file", "/tmp/a.png"]));
        assert!(cmd.windows(2).any(|w| w == ["-s", "ses_123"]) && cmd.contains(&"--fork".to_string()));
        assert!(cmd.windows(2).any(|w| w == ["--agent", agent.as_str()]));
    }

    #[test]
    fn strict_event_parser_usage_merge_and_missing_session_quarantine() {
        let t = normalize_opencode_stream_event("s1", "r1", r#"{"type":"text","sessionID":"oc1","part":{"type":"text","text":"Hello"}}"#).unwrap().unwrap();
        assert_eq!(t.event.unwrap().event_type, "assistant_text");

        let rs = normalize_opencode_stream_event("s1", "r1", r#"{"type":"reasoning","sessionID":"oc1","part":{"type":"reasoning","text":"Thinking"}}"#).unwrap().unwrap().event.unwrap();
        assert_eq!((rs.event_type.as_str(), rs.phase.as_deref()), ("reasoning_summary", Some("summary")));

        let ts = normalize_opencode_stream_event("s1", "r1", r#"{"type":"tool_use","sessionID":"oc1","part":{"type":"tool","tool":"bash","callID":"c1","state":{"status":"running","input":{"cmd":"ls"}}}}"#).unwrap().unwrap().event.unwrap();
        assert_eq!((ts.event_type.as_str(), ts.tool_id.as_deref()), ("tool_started", Some("c1")));

        let tf = normalize_opencode_stream_event("s1", "r1", r#"{"type":"tool_use","sessionID":"oc1","part":{"type":"tool","tool":"bash","callID":"c1","state":{"status":"completed","input":{},"output":"ok"}}}"#).unwrap().unwrap().event.unwrap();
        assert_eq!((tf.event_type.as_str(), tf.exit_code), ("tool_finished", Some(0)));

        let tr = normalize_opencode_stream_event("s1", "r1", r#"{"type":"tool_use","sessionID":"oc1","part":{"type":"tool","tool":"invalid","callID":"c2","state":{"status":"completed","output":"withheld"}}}"#).unwrap().unwrap().event.unwrap();
        assert_eq!((tr.event_type.as_str(), tr.is_error), ("tool_rejected", Some(true)));

        let tfail = normalize_opencode_stream_event("s1", "r1", r#"{"type":"tool_use","sessionID":"oc1","part":{"type":"tool","tool":"bash","callID":"c3","state":{"status":"error","error":"boom"}}}"#).unwrap().unwrap().event.unwrap();
        assert_eq!((tfail.event_type.as_str(), tfail.is_error), ("tool_failed", Some(true)));

        let err = normalize_opencode_stream_event("s1", "r1", r#"{"type":"error","sessionID":"oc1","error":{"name":"RateLimit","data":{"message":"too fast"}}}"#).unwrap().unwrap().event.unwrap();
        assert_eq!(err.message.as_deref(), Some("RateLimit: too fast"));

        let sf1 = normalize_opencode_stream_event("s1", "r1", r#"{"type":"step_finish","sessionID":"oc1","part":{"type":"step-finish","reason":"tool-calls","tokens":{"input":10,"output":5,"cache":{"read":2}},"cost":0.01}}"#).unwrap().unwrap();
        let sf2 = normalize_opencode_stream_event("s1", "r1", r#"{"type":"step_finish","sessionID":"oc1","part":{"type":"step-finish","reason":"stop","tokens":{"input":20,"output":15},"cost":0.02}}"#).unwrap().unwrap();
        let merged = merge_opencode_usage(&sf1.step_usage.unwrap(), &sf2.step_usage.unwrap());
        assert_eq!((merged.input_tokens, merged.output_tokens, merged.cache_read_tokens), (30, 20, 2));
        assert!(normalize_opencode_stream_event("s1", "r1", r#"{"type":"unknown","part":{}}"#).is_err());

        assert!(is_opencode_resume_failure("\x1b[31mError: Session not found: oc_dead\x1b[0m"));
        assert!(!opencode_stderr_diagnostic("\x1b[31mboom\x1b[0m").contains('\x1b'));

        let dir = tempfile::tempdir().unwrap();
        let store = ServerStore::open(dir.path().join("s.sqlite3").to_str().unwrap(), "hub".into(), "tok".into()).unwrap();
        let sess = store.create_session(None, "OC".into(), Backend::OpenCode, None, None, None, None).unwrap();
        let ev = quarantine_missing_opencode_session(&store, &sess.id, "r1", "oc_dead", "session not found").unwrap();
        assert_eq!((ev.event_type.as_str(), ev.extra["previous_provider_session_id"].as_str()), ("provider_session_reset", Some("oc_dead")));
    }
}
