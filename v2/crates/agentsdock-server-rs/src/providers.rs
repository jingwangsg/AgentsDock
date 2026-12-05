//! Real external provider CLI subprocess runners for all 5 AgentsDock backends:
//! Claude (`claude`), Codex (`codex`), Cursor (`cursor-agent`/`agent`),
//! Antigravity / Gemini (`agy`/`gemini`), and OpenCode (`opencode`).

use crate::store::ServerStore;
use agentsdock_proto::{Backend, Event, Session};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::oneshot;

#[derive(Debug, Clone)]
pub struct ProviderCommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub stdin_prompt: Option<String>,
    pub cwd: PathBuf,
    pub env_overrides: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedProviderLine {
    pub provider_session_id: Option<String>,
    pub events: Vec<Event>,
    pub final_result_text: Option<String>,
    pub is_terminal_result: bool,
    pub is_error: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ProviderBinaryInfo {
    pub backend: &'static str,
    pub available: bool,
    pub executable: Option<String>,
    pub version: Option<String>,
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn resolve_candidate_bins(env_key: &str, names: &[&str]) -> Option<String> {
    if let Ok(explicit) = std::env::var(env_key) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(trimmed.to_string());
            }
            if let Some(found) = find_in_path(trimmed) {
                return Some(found.to_string_lossy().to_string());
            }
        }
    }
    if let Some(home) = home_dir() {
        for name in names {
            for rel in [".local/bin", ".codex/packages/standalone/current/bin"] {
                let candidate = home.join(rel).join(name);
                if candidate.is_file() {
                    return Some(candidate.to_string_lossy().to_string());
                }
            }
        }
    }
    for name in names {
        if let Some(found) = find_in_path(name) {
            return Some(found.to_string_lossy().to_string());
        }
    }
    None
}

pub fn resolve_provider_binary(backend: Backend) -> Option<String> {
    match backend {
        Backend::Claude => resolve_candidate_bins("CLAUDE_BIN", &["claude"]),
        Backend::Codex => resolve_candidate_bins("CODEX_BIN", &["codex"]),
        Backend::Cursor => resolve_candidate_bins("CURSOR_BIN", &["cursor-agent", "agent"]),
        Backend::Gemini => resolve_candidate_bins("AGY_BIN", &["agy"])
            .or_else(|| resolve_candidate_bins("GEMINI_BIN", &["gemini"])),
        Backend::OpenCode => resolve_candidate_bins("OPENCODE_BIN", &["opencode"]),
    }
}

fn probe_version(executable: &str) -> Option<String> {
    let out = std::process::Command::new(executable)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    let combined = if !out.stdout.is_empty() {
        String::from_utf8_lossy(&out.stdout).to_string()
    } else {
        String::from_utf8_lossy(&out.stderr).to_string()
    };
    combined
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(120).collect())
}

pub fn discover_installed_providers() -> &'static BTreeMap<&'static str, ProviderBinaryInfo> {
    static CACHE: OnceLock<BTreeMap<&'static str, ProviderBinaryInfo>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut map = BTreeMap::new();
        for (key, backend) in [
            ("claude", Backend::Claude),
            ("codex", Backend::Codex),
            ("cursor", Backend::Cursor),
            ("gemini", Backend::Gemini),
            ("opencode", Backend::OpenCode),
        ] {
            let exe = resolve_provider_binary(backend);
            let version = exe.as_deref().and_then(probe_version);
            map.insert(
                key,
                ProviderBinaryInfo {
                    backend: key,
                    available: exe.is_some(),
                    executable: exe,
                    version,
                },
            );
        }
        map
    })
}

pub fn existing_resume_id(sess: &Session) -> Option<String> {
    let extra_key = match sess.backend {
        Backend::Claude => "claude_session_id",
        Backend::Codex => "codex_thread_id",
        Backend::Cursor => "cursor_session_id",
        Backend::Gemini => "gemini_session_id",
        Backend::OpenCode => "opencode_session_id",
    };
    if let Some(s) = sess
        .extra
        .get(extra_key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(s.to_string());
    }
    sess.provider_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn resolved_cwd(sess: &Session) -> PathBuf {
    if let Some(ref c) = sess.cwd {
        let p = PathBuf::from(c);
        if p.is_dir() {
            return p;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp"))
}

fn resolve_permission_mode(sess: &Session) -> &'static str {
    let provider_key = match sess.backend {
        Backend::Claude => "claude_permission_mode",
        Backend::Codex => "codex_sandbox_mode",
        Backend::Cursor => "cursor_permission_mode",
        Backend::Gemini => "gemini_permission_mode",
        Backend::OpenCode => "opencode_permission_mode",
    };
    let raw = sess
        .extra
        .get(provider_key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            sess.permission_mode
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("full_access");
    match raw {
        "plan" | "read-only" | "read_only" => "plan",
        "accept_edits" | "acceptEdits" | "auto_edit" => "accept_edits",
        "default" | "workspace-write" | "workspace_write" => "default",
        "full_access" | "danger-full-access" | "bypassPermissions" | "yolo" => "full_access",
        _ => "default",
    }
}

/// Build the exact CLI invocation for each of the 5 supported AgentsDock providers.
pub fn build_provider_command(
    sess: &Session,
    prompt: &str,
    program_override: Option<&str>,
) -> anyhow::Result<ProviderCommandSpec> {
    let program = match program_override {
        Some(p) if !p.is_empty() => p.to_string(),
        _ => resolve_provider_binary(sess.backend).ok_or_else(|| {
            anyhow::anyhow!(
                "Provider CLI for {:?} is not installed or not on PATH",
                sess.backend
            )
        })?,
    };
    let cwd = resolved_cwd(sess);
    let resume_id = existing_resume_id(sess);
    let mut args = Vec::new();
    let mut stdin_prompt = None;
    let mut env_overrides = Vec::new();

    let perm_mode = resolve_permission_mode(sess);

    match sess.backend {
        Backend::Claude => {
            args.extend([
                "-p".into(),
                "--output-format".into(),
                "stream-json".into(),
                "--verbose".into(),
            ]);
            match perm_mode {
                "plan" => args.extend(["--permission-mode".into(), "plan".into()]),
                "accept_edits" => args.extend(["--permission-mode".into(), "acceptEdits".into()]),
                "default" => args.extend(["--permission-mode".into(), "default".into()]),
                _ => args.push("--dangerously-skip-permissions".into()),
            }
            if let Some(ref sys) = sess.system_prompt {
                if !sys.trim().is_empty() {
                    args.extend(["--append-system-prompt".into(), sys.clone()]);
                }
            }
            if let Some(ref m) = sess.model {
                if !m.trim().is_empty() {
                    args.extend(["--model".into(), m.clone()]);
                }
            }
            if let Some(ref e) = sess.effort {
                if !e.trim().is_empty() {
                    args.extend(["--effort".into(), e.clone()]);
                }
            }
            if let Some(ref rid) = resume_id {
                args.extend(["--resume".into(), rid.clone()]);
            }
            stdin_prompt = Some(prompt.to_string());
            env_overrides.push(("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(), "1".into()));
        }
        Backend::Codex => {
            args.push("exec".into());
            if resume_id.is_some() {
                args.push("resume".into());
            }
            if let Some(ref m) = sess.model {
                if !m.trim().is_empty() {
                    args.extend(["--model".into(), m.clone()]);
                }
            }
            if let Some(ref e) = sess.effort {
                if !e.trim().is_empty() {
                    args.extend(["-c".into(), format!("model_reasoning_effort={}", e)]);
                }
            }
            if let Some(ref rid) = resume_id {
                args.push(rid.clone());
            }
            args.extend([
                "--json".into(),
                "-c".into(),
                "model_reasoning_summary=detailed".into(),
            ]);
            if resume_id.is_none() {
                args.push("--skip-git-repo-check".into());
            }
            match perm_mode {
                "plan" => args.extend(["-s".into(), "read-only".into()]),
                "default" | "accept_edits" => args.extend(["-s".into(), "workspace-write".into()]),
                _ => args.push("--dangerously-bypass-approvals-and-sandbox".into()),
            }
            args.push(prompt.to_string());
        }
        Backend::Cursor => {
            args.extend([
                "-p".into(),
                "--output-format".into(),
                "stream-json".into(),
            ]);
            match perm_mode {
                "plan" => args.extend(["--mode".into(), "plan".into()]),
                "default" | "accept_edits" => args.push("--trust".into()),
                _ => args.extend(["--trust".into(), "--force".into()]),
            }
            if let Some(ref m) = sess.model {
                if !m.trim().is_empty() {
                    args.extend(["--model".into(), m.clone()]);
                }
            }
            if let Some(ref rid) = resume_id {
                args.extend(["--resume".into(), rid.clone()]);
            }
            args.push(prompt.to_string());
        }
        Backend::Gemini => {
            let is_agy = Path::new(&program)
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.contains("agy"))
                .unwrap_or(true);
            args.extend(["-p".into(), prompt.to_string(), "--output-format".into(), "stream-json".into()]);
            if is_agy {
                match perm_mode {
                    "plan" => args.extend(["--permission-mode".into(), "plan".into()]),
                    "accept_edits" => args.extend(["--permission-mode".into(), "acceptEdits".into()]),
                    "default" => {}
                    _ => args.push("--dangerously-skip-permissions".into()),
                }
                if let Some(ref m) = sess.model {
                    if !m.trim().is_empty() {
                        args.extend(["--model".into(), m.clone()]);
                    }
                }
                if let Some(ref e) = sess.effort {
                    if !e.trim().is_empty() {
                        args.extend(["--effort".into(), e.clone()]);
                    }
                }
                if let Some(ref rid) = resume_id {
                    args.extend(["--resume".into(), rid.clone()]);
                }
            } else {
                if perm_mode == "full_access" {
                    args.push("--yolo".into());
                }
                if let Some(ref m) = sess.model {
                    if !m.trim().is_empty() {
                        args.extend(["--model".into(), m.clone()]);
                    }
                }
            }
        }
        Backend::OpenCode => {
            args.extend(["run".into(), "--format".into(), "json".into()]);
            if perm_mode == "plan" {
                args.extend(["--agent".into(), "plan".into()]);
            }
            if let Some(ref m) = sess.model {
                if !m.trim().is_empty() {
                    args.extend(["--model".into(), m.clone()]);
                }
            }
            if let Some(ref rid) = resume_id {
                args.extend(["--session".into(), rid.clone()]);
            }
            args.push(prompt.to_string());
        }
    }

    Ok(ProviderCommandSpec {
        program,
        args,
        stdin_prompt,
        cwd,
        env_overrides,
    })
}

/// Parse one NDJSON output line emitted by any of the 5 provider CLIs into AgentsDock timeline events.
pub fn parse_provider_ndjson_line(
    backend: Backend,
    run_id: &str,
    line: &str,
) -> Option<ParsedProviderLine> {
    let trimmed = line.trim();
    if trimmed.is_empty() || !trimmed.starts_with('{') {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let mut out = ParsedProviderLine {
        provider_session_id: None,
        events: Vec::new(),
        final_result_text: None,
        is_terminal_result: false,
        is_error: false,
    };

    let mk_event = |event_type: &str| Event {
        event_type: event_type.into(),
        run_id: Some(run_id.to_string()),
        backend: Some(backend),
        ..Default::default()
    };

    match backend {
        Backend::Claude => {
            if let Some(sid) = val.get("session_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                out.provider_session_id = Some(sid.to_string());
            }
            let typ = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match typ {
                "assistant" => {
                    if let Some(blocks) = val
                        .pointer("/message/content")
                        .and_then(|v| v.as_array())
                    {
                        for blk in blocks {
                            match blk.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                                "thinking" => {
                                    if let Some(t) = blk.get("thinking").and_then(|v| v.as_str()) {
                                        if !t.is_empty() {
                                            let mut ev = mk_event("reasoning_summary");
                                            ev.text = Some(t.to_string());
                                            out.events.push(ev);
                                        }
                                    }
                                }
                                "text" => {
                                    if let Some(t) = blk.get("text").and_then(|v| v.as_str()) {
                                        if !t.is_empty() {
                                            let mut ev = mk_event("assistant_message");
                                            ev.text = Some(t.to_string());
                                            out.events.push(ev);
                                            out.final_result_text = Some(t.to_string());
                                        }
                                    }
                                }
                                "tool_use" => {
                                    let mut ev = mk_event("tool_use");
                                    ev.tool_name = blk
                                        .get("name")
                                        .and_then(|v| v.as_str())
                                        .map(ToString::to_string);
                                    ev.tool_input = blk.get("input").cloned();
                                    out.events.push(ev);
                                }
                                _ => {}
                            }
                        }
                    }
                }
                "user" => {
                    if let Some(blocks) = val
                        .pointer("/message/content")
                        .and_then(|v| v.as_array())
                    {
                        for blk in blocks {
                            if blk.get("type").and_then(|v| v.as_str()) == Some("tool_result") {
                                let mut ev = mk_event("tool_result");
                                ev.output = blk.get("content").map(|c| {
                                    c.as_str()
                                        .map(ToString::to_string)
                                        .unwrap_or_else(|| c.to_string())
                                });
                                out.events.push(ev);
                            }
                        }
                    }
                }
                "result" => {
                    out.is_terminal_result = true;
                    out.is_error = val.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false);
                    if let Some(res) = val.get("result").and_then(|v| v.as_str()) {
                        if !res.is_empty() {
                            out.final_result_text = Some(res.to_string());
                            if out.is_error {
                                let mut ev = mk_event("error");
                                ev.message = Some(res.to_string());
                                out.events.push(ev);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Backend::Codex => {
            let typ = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match typ {
                "thread.started" => {
                    if let Some(tid) = val.get("thread_id").and_then(|v| v.as_str()) {
                        out.provider_session_id = Some(tid.to_string());
                    }
                }
                "item.completed" | "item.started" => {
                    if let Some(item) = val.get("item") {
                        let itype = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                        match itype {
                            "reasoning" if typ == "item.completed" => {
                                if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                                    if !t.is_empty() {
                                        let mut ev = mk_event("reasoning_summary");
                                        ev.text = Some(t.to_string());
                                        out.events.push(ev);
                                    }
                                }
                            }
                            "agent_message" if typ == "item.completed" => {
                                if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                                    if !t.is_empty() {
                                        let mut ev = mk_event("assistant_message");
                                        ev.text = Some(t.to_string());
                                        out.events.push(ev);
                                        out.final_result_text = Some(t.to_string());
                                    }
                                }
                            }
                            "command_execution" => {
                                if typ == "item.started" {
                                    let mut ev = mk_event("tool_use");
                                    ev.tool_name = Some("shell".into());
                                    ev.tool_input = item.get("command").cloned();
                                    out.events.push(ev);
                                } else {
                                    let mut ev = mk_event("tool_result");
                                    ev.tool_name = Some("shell".into());
                                    ev.output = item
                                        .get("aggregated_output")
                                        .and_then(|v| v.as_str())
                                        .map(ToString::to_string);
                                    out.events.push(ev);
                                }
                            }
                            "mcp_tool_call" | "file_change" if typ == "item.completed" => {
                                let mut ev = mk_event("tool_result");
                                ev.tool_name = item
                                    .get("tool")
                                    .or_else(|| item.get("type"))
                                    .and_then(|v| v.as_str())
                                    .map(ToString::to_string);
                                ev.output = Some(item.to_string());
                                out.events.push(ev);
                            }
                            _ => {}
                        }
                    }
                }
                "turn.completed" => {
                    out.is_terminal_result = true;
                }
                "error" | "turn.failed" => {
                    out.is_error = true;
                    if typ == "turn.failed" {
                        out.is_terminal_result = true;
                    }
                    let msg = val
                        .get("message")
                        .or_else(|| val.pointer("/error/message"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("Codex turn failed");
                    let mut ev = mk_event("error");
                    ev.message = Some(msg.to_string());
                    out.events.push(ev);
                }
                _ => {}
            }
        }
        Backend::Cursor => {
            if let Some(sid) = val.get("session_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                out.provider_session_id = Some(sid.to_string());
            }
            let typ = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match typ {
                "thinking" => {
                    if let Some(t) = val.get("text").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                        let mut ev = mk_event("reasoning_summary");
                        ev.text = Some(t.to_string());
                        out.events.push(ev);
                    }
                }
                "assistant" => {
                    if let Some(blocks) = val.pointer("/message/content").and_then(|v| v.as_array()) {
                        for blk in blocks {
                            if let Some(t) = blk.get("text").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                                let mut ev = mk_event("assistant_message");
                                ev.text = Some(t.to_string());
                                out.events.push(ev);
                                out.final_result_text = Some(t.to_string());
                            }
                        }
                    }
                }
                "tool_call" => {
                    let sub = val.get("subtype").and_then(|v| v.as_str()).unwrap_or("");
                    let mut ev = mk_event(if sub == "completed" { "tool_result" } else { "tool_use" });
                    ev.tool_name = val
                        .get("tool_call")
                        .and_then(|v| v.as_object())
                        .and_then(|m| m.keys().next())
                        .cloned();
                    ev.output = Some(val.to_string());
                    out.events.push(ev);
                }
                "result" => {
                    out.is_terminal_result = true;
                    out.is_error = val.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false);
                    if let Some(res) = val.get("result").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                        out.final_result_text = Some(res.to_string());
                        if out.is_error {
                            let mut ev = mk_event("error");
                            ev.message = Some(res.to_string());
                            out.events.push(ev);
                        }
                    }
                }
                _ => {}
            }
        }
        Backend::Gemini => {
            if let Some(cid) = val
                .pointer("/result/conversation_id")
                .or_else(|| val.get("conversation_id"))
                .or_else(|| val.get("session_id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                out.provider_session_id = Some(cid.to_string());
            }
            let ev_name = val
                .get("event")
                .or_else(|| val.get("type"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            match ev_name {
                "thought" | "thinking" | "reasoning" => {
                    let txt = val
                        .get("text")
                        .or_else(|| val.get("content"))
                        .or_else(|| val.pointer("/thought/text"))
                        .and_then(|v| v.as_str());
                    if let Some(t) = txt.filter(|s| !s.is_empty()) {
                        let mut ev = mk_event("reasoning_summary");
                        ev.text = Some(t.to_string());
                        out.events.push(ev);
                    }
                }
                "message" | "assistant" | "text" | "content" => {
                    let role = val.get("role").and_then(|v| v.as_str()).unwrap_or("assistant");
                    if role != "user" {
                        let txt = val
                            .get("text")
                            .or_else(|| val.get("content"))
                            .and_then(|v| v.as_str());
                        if let Some(t) = txt.filter(|s| !s.is_empty()) {
                            let mut ev = mk_event("assistant_message");
                            ev.text = Some(t.to_string());
                            out.events.push(ev);
                            out.final_result_text = Some(t.to_string());
                        }
                    }
                }
                "tool_call" | "tool_use" => {
                    let mut ev = mk_event("tool_use");
                    ev.tool_name = val
                        .get("tool_name")
                        .or_else(|| val.get("name"))
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string);
                    ev.tool_input = val.get("parameters").or_else(|| val.get("input")).cloned();
                    out.events.push(ev);
                }
                "tool_result" => {
                    let mut ev = mk_event("tool_result");
                    ev.tool_name = val
                        .get("tool_name")
                        .or_else(|| val.get("name"))
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string);
                    ev.output = val.get("output").map(|o| {
                        o.as_str()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| o.to_string())
                    });
                    out.events.push(ev);
                }
                "result" => {
                    out.is_terminal_result = true;
                    let status = val
                        .pointer("/result/status")
                        .or_else(|| val.get("status"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let err_msg = val
                        .pointer("/result/error")
                        .or_else(|| val.get("error"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty());
                    if status.eq_ignore_ascii_case("ERROR") || err_msg.is_some() {
                        out.is_error = true;
                        let mut ev = mk_event("error");
                        ev.message = Some(err_msg.unwrap_or("Antigravity turn failed").to_string());
                        out.events.push(ev);
                    } else if let Some(resp) = val
                        .pointer("/result/response")
                        .or_else(|| val.get("response"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        out.final_result_text = Some(resp.to_string());
                    }
                }
                _ => {}
            }
        }
        Backend::OpenCode => {
            if let Some(sid) = val
                .get("sessionID")
                .or_else(|| val.get("session_id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                out.provider_session_id = Some(sid.to_string());
            }
            let typ = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match typ {
                "reasoning" => {
                    let txt = val
                        .pointer("/part/text")
                        .or_else(|| val.get("text"))
                        .and_then(|v| v.as_str());
                    if let Some(t) = txt.filter(|s| !s.is_empty()) {
                        let mut ev = mk_event("reasoning_summary");
                        ev.text = Some(t.to_string());
                        out.events.push(ev);
                    }
                }
                "text" | "message" => {
                    let txt = val
                        .pointer("/part/text")
                        .or_else(|| val.get("text"))
                        .and_then(|v| v.as_str());
                    if let Some(t) = txt.filter(|s| !s.is_empty()) {
                        let mut ev = mk_event("assistant_message");
                        ev.text = Some(t.to_string());
                        out.events.push(ev);
                        out.final_result_text = Some(t.to_string());
                    }
                }
                "tool_use" => {
                    let mut ev = mk_event("tool_use");
                    ev.tool_name = val
                        .pointer("/part/tool")
                        .or_else(|| val.get("tool"))
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string);
                    ev.tool_input = val.pointer("/part/state/input").cloned();
                    out.events.push(ev);
                }
                "error" => {
                    out.is_error = true;
                    let msg = val
                        .pointer("/error/message")
                        .or_else(|| val.get("message"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("OpenCode error");
                    let mut ev = mk_event("error");
                    ev.message = Some(msg.to_string());
                    out.events.push(ev);
                }
                _ => {}
            }
        }
    }

    Some(out)
}

pub fn use_mock_provider() -> bool {
    std::env::var("AGENTSDOCK_MOCK_PROVIDER")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// Spawn one live provider CLI turn in the background, streaming NDJSON events into
/// `ServerStore` (SQLite WAL + WebSocket/QUIC broadcast) with real `stop` cancellation.
pub fn spawn_provider_turn(
    store: Arc<ServerStore>,
    sess: Session,
    run_id: String,
    prompt: String,
) {
    let session_id = sess.id.clone();
    let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
    store.register_active_run(&session_id, &run_id, cancel_tx);

    tokio::spawn(async move {
        let backend = sess.backend;
        if use_mock_provider() {
            let _ = store.append_event(
                &session_id,
                Event {
                    event_type: "reasoning_summary".into(),
                    run_id: Some(run_id.clone()),
                    backend: Some(backend),
                    text: Some(format!("Processed prompt ({} chars) in mock provider mode.", prompt.len())),
                    ..Default::default()
                },
                4096,
            );
            let _ = store.append_event(
                &session_id,
                Event {
                    event_type: "assistant_message".into(),
                    run_id: Some(run_id.clone()),
                    backend: Some(backend),
                    text: Some(format!("**[AgentsServer Rust v2]** Received: `{}`", prompt)),
                    ..Default::default()
                },
                4096,
            );
            let _ = store.append_event(
                &session_id,
                Event {
                    event_type: "turn_finished".into(),
                    run_id: Some(run_id.clone()),
                    backend: Some(backend),
                    result_text: Some(format!("**[AgentsServer Rust v2]** Received: `{}`", prompt)),
                    ..Default::default()
                },
                4096,
            );
            store.finish_active_run(&session_id, &run_id);
            return;
        }

        let spec = match build_provider_command(&sess, &prompt, None) {
            Ok(s) => s,
            Err(e) => {
                let _ = store.append_event(
                    &session_id,
                    Event {
                        event_type: "error".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(backend),
                        message: Some(e.to_string()),
                        ..Default::default()
                    },
                    4096,
                );
                let _ = store.append_event(
                    &session_id,
                    Event {
                        event_type: "turn_finished".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(backend),
                        ..Default::default()
                    },
                    4096,
                );
                store.finish_active_run(&session_id, &run_id);
                return;
            }
        };

        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .current_dir(&spec.cwd)
            .stdin(if spec.stdin_prompt.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (k, v) in &spec.env_overrides {
            cmd.env(k, v);
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = store.append_event(
                    &session_id,
                    Event {
                        event_type: "error".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(backend),
                        message: Some(format!("Failed to spawn {}: {}", spec.program, e)),
                        ..Default::default()
                    },
                    4096,
                );
                let _ = store.append_event(
                    &session_id,
                    Event {
                        event_type: "turn_finished".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(backend),
                        ..Default::default()
                    },
                    4096,
                );
                store.finish_active_run(&session_id, &run_id);
                return;
            }
        };

        if let Some(prompt_body) = spec.stdin_prompt {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(prompt_body.as_bytes()).await;
                let _ = stdin.write_all(b"\n").await;
                let _ = stdin.shutdown().await;
            }
        }

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let stderr_task = tokio::spawn(async move {
            let mut acc = String::new();
            if let Some(se) = stderr {
                let mut rdr = BufReader::new(se).lines();
                while let Ok(Some(line)) = rdr.next_line().await {
                    if acc.len() < 4096 {
                        if !acc.is_empty() {
                            acc.push('\n');
                        }
                        acc.push_str(&line);
                    }
                }
            }
            acc
        });

        let mut emitted_assistant = false;
        let mut last_result_text: Option<String> = None;
        let mut had_error = false;
        let mut stopped = false;

        if let Some(so) = stdout {
            let mut lines = BufReader::new(so).lines();
            loop {
                tokio::select! {
                    biased;
                    _ = &mut cancel_rx => {
                        stopped = true;
                        let _ = child.kill().await;
                        break;
                    }
                    next = lines.next_line() => {
                        match next {
                            Ok(Some(line)) => {
                                if let Some(parsed) = parse_provider_ndjson_line(backend, &run_id, &line) {
                                    if let Some(pid) = parsed.provider_session_id {
                                        let _ = store.record_provider_session_id(&session_id, backend, &pid);
                                    }
                                    if parsed.is_error {
                                        had_error = true;
                                    }
                                    let saw_terminal_result = parsed.is_terminal_result;
                                    if let Some(rt) = parsed.final_result_text {
                                        last_result_text = Some(rt);
                                    }
                                    for ev in parsed.events {
                                        if ev.event_type == "assistant_message" || ev.event_type == "assistant_text" {
                                            emitted_assistant = true;
                                        }
                                        let _ = store.append_event(&session_id, ev, 4096);
                                    }
                                    // Break only on genuine terminal result frames (never on intermediate assistant text before tool calls).
                                    if saw_terminal_result {
                                        break;
                                    }
                                }
                            }
                            Ok(None) | Err(_) => break,
                        }
                    }
                }
            }
        }

        let exit_status = match tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await {
            Ok(Ok(status)) => Some(status),
            _ => {
                let _ = child.kill().await;
                child.wait().await.ok()
            }
        };
        let stderr_text = match tokio::time::timeout(std::time::Duration::from_secs(1), stderr_task).await {
            Ok(Ok(s)) => s,
            _ => String::new(),
        };

        if stopped {
            let _ = store.append_event(
                &session_id,
                Event {
                    event_type: "turn_stopped".into(),
                    run_id: Some(run_id.clone()),
                    backend: Some(backend),
                    message: Some("Stopped by user".into()),
                    ..Default::default()
                },
                4096,
            );
        } else {
            if !emitted_assistant {
                if let Some(ref rt) = last_result_text {
                    if !rt.is_empty() && !had_error {
                        let _ = store.append_event(
                            &session_id,
                            Event {
                                event_type: "assistant_message".into(),
                                run_id: Some(run_id.clone()),
                                backend: Some(backend),
                                text: Some(rt.clone()),
                                ..Default::default()
                            },
                            4096,
                        );
                        emitted_assistant = true;
                    }
                }
            }
            let exit_ok = exit_status.map(|s| s.success()).unwrap_or(false);
            if (!exit_ok || !emitted_assistant) && !had_error && !stderr_text.trim().is_empty() {
                let _ = store.append_event(
                    &session_id,
                    Event {
                        event_type: "error".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(backend),
                        message: Some(stderr_text.trim().to_string()),
                        ..Default::default()
                    },
                    4096,
                );
            }
            let _ = store.append_event(
                &session_id,
                Event {
                    event_type: "turn_finished".into(),
                    run_id: Some(run_id.clone()),
                    backend: Some(backend),
                    result_text: last_result_text,
                    ..Default::default()
                },
                4096,
            );
        }
        store.finish_active_run(&session_id, &run_id);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_commands_for_all_five_providers_with_resume() {
        for (backend, extra_key, expected_flag) in [
            (Backend::Claude, "claude_session_id", "--resume"),
            (Backend::Codex, "codex_thread_id", "resume"),
            (Backend::Cursor, "cursor_session_id", "--resume"),
            (Backend::Gemini, "gemini_session_id", "--resume"),
            (Backend::OpenCode, "opencode_session_id", "--session"),
        ] {
            let mut extra = BTreeMap::new();
            extra.insert(extra_key.into(), serde_json::json!("prov-123"));
            let sess = Session {
                id: "s1".into(),
                title: "Test".into(),
                backend,
                model: Some("test-model".into()),
                effort: Some("high".into()),
                extra,
                ..Default::default()
            };
            let bin = if backend == Backend::Gemini { "/usr/local/bin/agy" } else { "/usr/local/bin/cli" };
            let spec = build_provider_command(&sess, "hello world", Some(bin)).unwrap();
            assert!(
                spec.args.iter().any(|a| a == expected_flag),
                "{:?} missing flag {} in {:?}",
                backend,
                expected_flag,
                spec.args
            );
            assert!(
                spec.args.iter().any(|a| a == "prov-123"),
                "{:?} missing resume id in {:?}",
                backend,
                spec.args
            );
        }
    }

    #[test]
    fn parses_streaming_ndjson_for_all_five_providers() {
        // 1. Claude
        let claude = parse_provider_ndjson_line(
            Backend::Claude,
            "r1",
            r#"{"type":"assistant","session_id":"cl-1","message":{"content":[{"type":"thinking","thinking":"plan"},{"type":"text","text":"done"}]}}"#,
        )
        .unwrap();
        assert_eq!(claude.provider_session_id.as_deref(), Some("cl-1"));
        assert_eq!(claude.events.len(), 2);
        assert_eq!(claude.events[0].event_type, "reasoning_summary");
        assert_eq!(claude.events[1].event_type, "assistant_message");

        // 2. Codex
        let codex_t = parse_provider_ndjson_line(
            Backend::Codex,
            "r2",
            r#"{"type":"thread.started","thread_id":"cx-9"}"#,
        )
        .unwrap();
        assert_eq!(codex_t.provider_session_id.as_deref(), Some("cx-9"));
        let codex_m = parse_provider_ndjson_line(
            Backend::Codex,
            "r2",
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"codex ok"}}"#,
        )
        .unwrap();
        assert_eq!(codex_m.events[0].text.as_deref(), Some("codex ok"));

        // 3. Cursor
        let cursor = parse_provider_ndjson_line(
            Backend::Cursor,
            "r3",
            r#"{"type":"assistant","session_id":"cu-7","message":{"content":[{"type":"text","text":"cursor ok"}]}}"#,
        )
        .unwrap();
        assert_eq!(cursor.provider_session_id.as_deref(), Some("cu-7"));
        assert_eq!(cursor.events[0].text.as_deref(), Some("cursor ok"));

        // 4. Antigravity / Gemini
        let agy = parse_provider_ndjson_line(
            Backend::Gemini,
            "r4",
            r#"{"event":"result","result":{"conversation_id":"gm-4","status":"OK","response":"agy ok"}}"#,
        )
        .unwrap();
        assert_eq!(agy.provider_session_id.as_deref(), Some("gm-4"));
        assert_eq!(agy.final_result_text.as_deref(), Some("agy ok"));

        // 5. OpenCode
        let oc = parse_provider_ndjson_line(
            Backend::OpenCode,
            "r5",
            r#"{"type":"text","sessionID":"oc-5","part":{"text":"opencode ok"}}"#,
        )
        .unwrap();
        assert_eq!(oc.provider_session_id.as_deref(), Some("oc-5"));
        assert_eq!(oc.events[0].text.as_deref(), Some("opencode ok"));

        // Intermediate assistant text must NEVER terminate multi-step tool turns
        assert!(!claude.is_terminal_result);
        assert!(!codex_m.is_terminal_result);
        assert!(!cursor.is_terminal_result);
        assert!(!oc.is_terminal_result);
        // Terminal result frames MUST signal completion
        assert!(agy.is_terminal_result);
        let claude_res = parse_provider_ndjson_line(
            Backend::Claude,
            "r1",
            r#"{"type":"result","is_error":false,"result":"done"}"#,
        )
        .unwrap();
        assert!(claude_res.is_terminal_result);
        let codex_done = parse_provider_ndjson_line(
            Backend::Codex,
            "r2",
            r#"{"type":"turn.completed"}"#,
        )
        .unwrap();
        assert!(codex_done.is_terminal_result);
    }

    #[test]
    fn respects_provider_specific_permission_modes() {
        let mut s = Session {
            backend: Backend::Claude,
            ..Default::default()
        };
        s.extra
            .insert("claude_permission_mode".into(), serde_json::json!("plan"));
        let c_plan = build_provider_command(&s, "hi", Some("/bin/true")).unwrap();
        assert!(c_plan.args.windows(2).any(|w| w == ["--permission-mode", "plan"]));
        assert!(!c_plan.args.iter().any(|a| a == "--dangerously-skip-permissions"));

        s.extra
            .insert("claude_permission_mode".into(), serde_json::json!("acceptEdits"));
        let c_edit = build_provider_command(&s, "hi", Some("/bin/true")).unwrap();
        assert!(c_edit.args.windows(2).any(|w| w == ["--permission-mode", "acceptEdits"]));
        assert!(!c_edit.args.iter().any(|a| a == "--dangerously-skip-permissions"));

        let mut cx = Session {
            backend: Backend::Codex,
            ..Default::default()
        };
        cx.extra
            .insert("codex_sandbox_mode".into(), serde_json::json!("read-only"));
        let cx_ro = build_provider_command(&cx, "hi", Some("/bin/true")).unwrap();
        assert!(cx_ro.args.windows(2).any(|w| w == ["-s", "read-only"]));
        assert!(!cx_ro.args.iter().any(|a| a == "--dangerously-bypass-approvals-and-sandbox"));
    }
}
