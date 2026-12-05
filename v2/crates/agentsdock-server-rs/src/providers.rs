//! Real external provider CLI subprocess runners for all 5 AgentsDock backends:
//! Claude (`claude`), Codex (`codex`), Cursor (`cursor-agent`/`agent`),
//! Antigravity / Gemini (`agy`/`gemini`), and OpenCode (`opencode`).

use crate::store::ServerStore;
use agentsdock_proto::{Backend, Event, Session};
use parking_lot::RwLock;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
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

pub(super) fn resolve_candidate_bins(env_key: &str, names: &[&str]) -> Option<String> {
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
        .env_remove("AGENTSDOCK_TOKEN")
        .env_remove("AGENTSDOCK_AGENT_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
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

type ProviderMap = BTreeMap<&'static str, ProviderBinaryInfo>;

static INSTALLED: LazyLock<RwLock<Arc<ProviderMap>>> = LazyLock::new(|| {
    let mut map = BTreeMap::new();
    for backend in [
        Backend::Claude, Backend::Codex, Backend::Cursor, Backend::Gemini, Backend::OpenCode,
    ] {
        map.insert(backend.as_str(), probe_provider(backend));
    }
    RwLock::new(Arc::new(map))
});

fn probe_provider(backend: Backend) -> ProviderBinaryInfo {
    let executable = resolve_provider_binary(backend);
    let version = executable.as_deref().and_then(probe_version);
    ProviderBinaryInfo {
        backend: backend.as_str(),
        available: executable.is_some(),
        executable,
        version,
    }
}

pub fn discover_installed_providers() -> Arc<ProviderMap> {
    Arc::clone(&INSTALLED.read())
}

pub(crate) fn refresh_provider(backend: Backend) {
    let provider = probe_provider(backend);
    Arc::make_mut(&mut INSTALLED.write()).insert(backend.as_str(), provider);
}

pub fn runtime_diagnostic_for(backend: &str, checked_at: &str) -> serde_json::Value {
    let discovered = discover_installed_providers();
    let probe = discovered.get(backend);
    let available_bin = probe.map(|p| p.available).unwrap_or(false);
    let authenticated = if backend == "gemini" {
        available_bin && crate::gemini_acp::is_hub_credential_configured()
    } else {
        available_bin
    };
    let available = if backend == "gemini" {
        authenticated
    } else {
        available_bin
    };
    let status = if !available_bin {
        "missing"
    } else if !authenticated {
        "unauthenticated"
    } else {
        "ready"
    };
    let version = probe.and_then(|p| p.version.clone());
    let label = match backend {
        "claude" => "Claude Code",
        "codex" => "Codex",
        "cursor" => "Cursor",
        "gemini" => "Antigravity CLI",
        _ => "OpenCode",
    };
    let mut diagnostic = serde_json::json!({
        "backend": backend,
        "status": status,
        "available": available,
        "installed": available_bin,
        "authenticated": authenticated,
        "version": version,
        "message": if available {
            format!("{label} is installed and ready.")
        } else if available_bin && backend == "gemini" {
            "Antigravity CLI is installed, but NVIDIA Inference Hub credential (gemini-inference-key) is not configured.".to_string()
        } else {
            format!("{label} is not installed or is not available to the agent server.")
        },
        "action": if available {
            serde_json::Value::Null
        } else if available_bin && backend == "gemini" {
            serde_json::Value::String("Configure ~/.config/agents-server/gemini-inference-key or AGENTSDOCK_GEMINI_INFERENCE_KEY, then recheck runtimes.".into())
        } else {
            serde_json::Value::String(format!("Install {label} on PATH, then recheck runtimes."))
        },
        "checked_at": checked_at,
        "last_error": serde_json::Value::Null,
        "last_error_at": serde_json::Value::Null,
    });
    if backend == "claude" {
        if let Some(obj) = diagnostic.as_object_mut() {
            obj.insert("oauth_token_configured".into(), serde_json::Value::Bool(available));
        }
    }
    diagnostic
}

pub fn runtime_diagnostics_snapshot() -> BTreeMap<String, serde_json::Value> {
    let checked_at = chrono::Utc::now().to_rfc3339();
    let mut out = BTreeMap::new();
    for key in ["claude", "codex", "cursor", "gemini", "opencode"] {
        out.insert(key.to_string(), runtime_diagnostic_for(key, &checked_at));
    }
    out
}

pub const GEMINI_PROVIDER_RETRY_WAITS_SECONDS: [u64; 6] = [15, 30, 60, 120, 180, 300];
pub const GEMINI_PROVIDER_RETRY_PROMPT: &str = "go on";

pub(crate) fn gemini_turn_timeout_seconds() -> u64 {
    std::env::var("GEMINI_TURN_TIMEOUT_SECONDS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

pub(crate) fn gemini_retry_waits() -> Vec<std::time::Duration> {
    if let Ok(raw) = std::env::var("AGENTSDOCK_GEMINI_RETRY_WAITS_MS") {
        let parsed: Vec<std::time::Duration> = raw
            .split(',')
            .filter_map(|part| part.trim().parse::<u64>().ok())
            .map(std::time::Duration::from_millis)
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    GEMINI_PROVIDER_RETRY_WAITS_SECONDS
        .iter()
        .copied()
        .map(std::time::Duration::from_secs)
        .collect()
}

/// Match `agy` terminal cascade warning lines (`⚠ agent executor error: ...` or known user-facing
/// transient transport/capacity banners from `c1caba81`) while leaving ordinary `⚠` prose untouched.
pub fn strip_gemini_warning_banner_line(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix('⚠')?;
    let rest = rest.strip_prefix('\u{fe0f}').unwrap_or(rest).trim();
    if rest.is_empty() {
        return None;
    }
    let lower = rest.to_ascii_lowercase();
    if let Some(prefix_len) = lower
        .strip_prefix("agent executor error:")
        .map(|_| "agent executor error:".len())
    {
        let detail = rest[prefix_len..].trim();
        return (!detail.is_empty()).then_some(detail);
    }
    let trimmed_end = lower.trim_end_matches('.');
    let is_known_banner = trimmed_end == "there was a network issue connecting to the server, please try again"
        || trimmed_end == "there was a network issue connecting to the server please try again"
        || trimmed_end == "our servers are experiencing high traffic right now, please try again"
        || trimmed_end == "our servers are experiencing high traffic right now, please try again in a minute"
        || trimmed_end == "our servers are experiencing high traffic right now please try again"
        || trimmed_end == "our servers are experiencing high traffic right now please try again in a minute"
        || (trimmed_end.starts_with("limit of concurrent requests reached")
            && trimmed_end.ends_with("try again later"))
        || (trimmed_end.starts_with("temporary network error")
            && trimmed_end.ends_with("please try again"))
        || ((trimmed_end.starts_with("model ") || trimmed_end.starts_with("service "))
            && (trimmed_end.contains("unavailable") || trimmed_end.contains("overloaded"))
            && trimmed_end.len() <= 140)
        || (lower.starts_with("error ")
            && ["429", "500", "502", "503", "504"].iter().any(|code| {
                lower
                    .strip_prefix("error ")
                    .map(|tail| tail.trim_start().starts_with(code))
                    .unwrap_or(false)
            }))
        || (lower.starts_with("generating and executing:")
            && rest["generating and executing:".len()..].trim().len() > 0);
    is_known_banner.then_some(rest)
}

/// Classify whether a Gemini/Antigravity error or terminal warning banner is transient & retryable,
/// mirroring `gemini_transient_error_label` in `server/agent_server.py`.
pub fn gemini_transient_error_label(text: &str, require_banner_line: bool) -> Option<&'static str> {
    let detail = if require_banner_line {
        let last = text.lines().map(str::trim).rev().find(|l| !l.is_empty())?;
        strip_gemini_warning_banner_line(last)?
    } else {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        trimmed
    };
    let lower = detail.to_ascii_lowercase();
    const PERMANENT_NEEDLES: &[&str] = &[
        "error 400",
        "error 401",
        "error 403",
        "error 404",
        "error 422",
        "budget_exceeded",
        "authentication required",
        "invalid_argument",
        "permission_denied",
        "unauthenticated",
        "expected pending tool step",
        "expected tool step",
        "not found in map",
        "request would have ended on a model turn",
        "exceeds the output limit",
        "invalid conversation id",
        "invalid antigravity",
        "rejected the gemini request",
        "requires a valid hub credential",
        "cannot access the requested inference hub model",
    ];
    if PERMANENT_NEEDLES.iter().any(|p| lower.contains(p))
        || (lower.contains("budget") && lower.contains("exhausted"))
    {
        return None;
    }
    const TRANSIENT_NEEDLES: &[&str] = &[
        "error 429",
        "error 500",
        "error 502",
        "error 503",
        "error 504",
        "502 bad gateway",
        "503 service unavailable",
        "504 gateway timeout",
        "429 too many requests",
        "500 internal server error",
        "nvidia inference hub is unavailable",
        "rate limit",
        "overloaded",
        "service unavailable",
        "bad gateway",
        "gateway timeout",
        "internal server error",
        "temporarily unavailable",
        "unavailable",
        "deadline_exceeded",
        "deadline exceeded",
        "resource_exhausted",
        "resource exhausted",
        "timed out",
        "timeout",
        "unexpected eof",
        "connection reset",
        "connection closed",
        "broken pipe",
        "socket hang up",
        "stream closed",
        "econnreset",
        "etimedout",
        "econnrefused",
        "epipe",
        "network error",
        "network issue",
        "temporary network error",
        "high traffic",
        "limit of concurrent requests reached",
        "tls handshake",
        "closed its connection",
    ];
    if !TRANSIENT_NEEDLES.iter().any(|t| lower.contains(t)) {
        return None;
    }
    if lower.contains("429") || lower.contains("rate limit") || lower.contains("resource_exhausted") {
        return Some("NVIDIA Inference Hub rate limiting (HTTP 429)");
    }
    if lower.contains("limit of concurrent requests reached") {
        return Some("provider concurrent-request rate limiting");
    }
    if lower.contains("high traffic") {
        return Some("high provider server traffic");
    }
    if lower.contains("network issue") || lower.contains("temporary network error") {
        return Some("a network issue connecting to the provider server");
    }
    if lower.contains("502")
        || lower.contains("bad gateway")
        || lower.contains("nvidia inference hub is unavailable")
    {
        return Some("NVIDIA Inference Hub unavailability (HTTP 502)");
    }
    if lower.contains("503") || lower.contains("service unavailable") || lower.contains("overloaded") {
        return Some("NVIDIA Inference Hub overload (HTTP 503)");
    }
    if lower.contains("504") || lower.contains("gateway timeout") || lower.contains("deadline") {
        return Some("NVIDIA Inference Hub timeout (HTTP 504)");
    }
    if lower.contains("500") || lower.contains("internal server error") {
        return Some("NVIDIA Inference Hub internal error (HTTP 500)");
    }
    Some("a transient provider connection error")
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

pub(crate) fn resolve_permission_mode(sess: &Session) -> &'static str {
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
    spawn_provider_turn_inner(store, sess, run_id, prompt, None, None);
}

fn spawn_provider_turn_inner(
    store: Arc<ServerStore>,
    sess: Session,
    run_id: String,
    prompt: String,
    program_override: Option<String>,
    retry_waits_override: Option<Vec<std::time::Duration>>,
) {
    let session_id = sess.id.clone();
    let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
    store.register_active_run(&session_id, &run_id, cancel_tx);

    tokio::spawn(async move {
        let backend = sess.backend;
        if program_override.is_none() && use_mock_provider() {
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

        if backend == Backend::Gemini && program_override.is_none() {
            crate::gemini_acp::run_gemini_acp_turn(
                store,
                sess,
                run_id,
                prompt,
                cancel_rx,
                None,
            )
            .await;
            return;
        }

        let retry_waits = if let Some(custom) = retry_waits_override {
            custom
        } else if backend == Backend::Gemini {
            gemini_retry_waits()
        } else {
            Vec::new()
        };
        let timeout_secs = if backend == Backend::Gemini {
            gemini_turn_timeout_seconds()
        } else {
            0
        };
        let deadline = (timeout_secs > 0)
            .then(|| tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs));

        let mut current_sess = sess;
        let mut current_prompt = prompt;
        let mut consecutive_retries: usize = 0;
        let mut emitted_assistant = false;
        let mut last_result_text: Option<String> = None;
        let mut had_error = false;
        let mut stopped = false;
        let mut final_stderr = String::new();
        let mut final_exit_ok = false;

        loop {
            let spec = match build_provider_command(&current_sess, &current_prompt, program_override.as_deref()) {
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
                    had_error = true;
                    break;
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
                    had_error = true;
                    break;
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

            let mut attempt_tool_finished = false;
            let mut attempt_text_acc = String::new();
            let mut attempt_error_text: Option<String> = None;
            let mut attempt_had_error = false;
            let mut timed_out = false;

            if let Some(so) = stdout {
                let mut lines = BufReader::new(so).lines();
                loop {
                    let remaining = deadline
                        .map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
                    if matches!(remaining, Some(r) if r.is_zero()) {
                        timed_out = true;
                        let _ = child.kill().await;
                        break;
                    }
                    tokio::select! {
                        biased;
                        _ = &mut cancel_rx => {
                            stopped = true;
                            let _ = child.kill().await;
                            break;
                        }
                        _ = async {
                            match remaining {
                                Some(dur) => tokio::time::sleep(dur).await,
                                None => std::future::pending::<()>().await,
                            }
                        } => {
                            timed_out = true;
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
                                            attempt_had_error = true;
                                            had_error = true;
                                        }
                                        let saw_terminal_result = parsed.is_terminal_result;
                                        if let Some(rt) = parsed.final_result_text {
                                            if backend == Backend::Gemini {
                                                if !attempt_text_acc.is_empty() {
                                                    attempt_text_acc.push('\n');
                                                }
                                                attempt_text_acc.push_str(&rt);
                                            }
                                            last_result_text = Some(rt);
                                        }
                                        for ev in parsed.events {
                                            if ev.event_type == "assistant_message" || ev.event_type == "assistant_text" {
                                                if let Some(ref t) = ev.text {
                                                    if !attempt_text_acc.is_empty()
                                                        && !attempt_text_acc.ends_with('\n')
                                                        && t.trim_start().starts_with('⚠')
                                                    {
                                                        attempt_text_acc.push('\n');
                                                    }
                                                    attempt_text_acc.push_str(t);
                                                }
                                                if backend != Backend::Gemini
                                                    || ev.text.as_deref().and_then(|t| gemini_transient_error_label(t, true)).is_none()
                                                {
                                                    emitted_assistant = true;
                                                }
                                            } else if ev.event_type == "tool_finished" || ev.event_type == "tool_result" {
                                                attempt_tool_finished = true;
                                            } else if ev.event_type == "error" {
                                                if let Some(ref msg) = ev.message {
                                                    attempt_error_text = Some(msg.clone());
                                                }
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
            let exit_ok = exit_status.map(|s| s.success()).unwrap_or(false);
            final_exit_ok = exit_ok;
            final_stderr = stderr_text.clone();

            if stopped {
                break;
            }
            if timed_out {
                let _ = store.append_event(
                    &session_id,
                    Event {
                        event_type: "error".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(backend),
                        message: Some(format!("Antigravity turn exceeded GEMINI_TURN_TIMEOUT_SECONDS ({timeout_secs}s).")),
                        ..Default::default()
                    },
                    4096,
                );
                had_error = true;
                break;
            }

            if backend == Backend::Gemini {
                let retry_reason = gemini_transient_error_label(&attempt_text_acc, true)
                    .or_else(|| {
                        attempt_error_text
                            .as_deref()
                            .and_then(|msg| gemini_transient_error_label(msg, false))
                    })
                    .or_else(|| {
                        if !exit_ok || attempt_had_error {
                            gemini_transient_error_label(&stderr_text, false)
                        } else {
                            None
                        }
                    });
                if let Some(label) = retry_reason {
                    let attempt_clean = attempt_text_acc
                        .lines()
                        .filter(|line| strip_gemini_warning_banner_line(line).is_none())
                        .collect::<Vec<_>>()
                        .join("\n");
                    if attempt_tool_finished || !attempt_clean.trim().is_empty() {
                        consecutive_retries = 0;
                    }
                    if consecutive_retries < retry_waits.len() {
                        let wait = retry_waits[consecutive_retries];
                        consecutive_retries += 1;
                        let _ = store.append_event(
                            &session_id,
                            Event {
                                event_type: "reasoning_summary".into(),
                                run_id: Some(run_id.clone()),
                                backend: Some(backend),
                                text: Some(format!(
                                    "Antigravity hit {label}; retrying automatically (attempt {consecutive_retries}/{}) in {:.1}s.",
                                    retry_waits.len(),
                                    wait.as_secs_f64()
                                )),
                                ..Default::default()
                            },
                            4096,
                        );
                        tokio::select! {
                            biased;
                            _ = &mut cancel_rx => {
                                stopped = true;
                                break;
                            }
                            _ = tokio::time::sleep(wait) => {}
                        }
                        if let Ok(Some(refreshed)) = store.get_session(&session_id) {
                            current_sess = refreshed;
                        }
                        if existing_resume_id(&current_sess).is_some() {
                            current_prompt = GEMINI_PROVIDER_RETRY_PROMPT.to_string();
                        }
                        had_error = false;
                        last_result_text = None;
                        continue;
                    }
                }
            }
            break;
        }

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
            if (!final_exit_ok || !emitted_assistant) && !had_error && !final_stderr.trim().is_empty() {
                let _ = store.append_event(
                    &session_id,
                    Event {
                        event_type: "error".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(backend),
                        message: Some(final_stderr.trim().to_string()),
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

    #[test]
    fn gemini_transient_warning_banners_match_c1caba81_and_ignore_prose_or_permanent_errors() {
        assert_eq!(
            gemini_transient_error_label(
                "Partial reply\n⚠ There was a network issue connecting to the server, please try again.",
                true
            ),
            Some("a network issue connecting to the provider server")
        );
        assert_eq!(
            gemini_transient_error_label(
                "⚠ Our servers are experiencing high traffic right now, please try again in a minute.",
                true
            ),
            Some("high provider server traffic")
        );
        assert_eq!(
            gemini_transient_error_label(
                "⚠ Limit of concurrent requests reached (3), try again later.",
                true
            ),
            Some("provider concurrent-request rate limiting")
        );
        assert_eq!(
            gemini_transient_error_label("⚠ agent executor error: HTTP 502 Bad Gateway", true),
            Some("NVIDIA Inference Hub unavailability (HTTP 502)")
        );
        // Ordinary prose starting with warning sign must NEVER retry
        assert_eq!(
            gemini_transient_error_label("⚠ Do not run rm -rf on the production server.", true),
            None
        );
        // Permanent 401/403/budget errors must NEVER retry
        assert_eq!(
            gemini_transient_error_label("⚠ agent executor error: Error 403 Permission_Denied", true),
            None
        );
        assert_eq!(
            gemini_transient_error_label("Error 401 authentication required", false),
            None
        );
    }

    #[tokio::test]
    async fn gemini_auto_recovers_after_transient_warning_banner_and_resumes_session() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("gemini_retry.sqlite3");
        let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), "".into()).unwrap());
        let sess = store
            .create_session(
                Some("s_gem_retry".into()),
                "Gemini Retry".into(),
                Backend::Gemini,
                None,
                Some(dir.path().to_string_lossy().to_string()),
                None,
                None,
            )
            .unwrap();

        let state_file = dir.path().join("attempts.log");
        let fake_agy = dir.path().join("fake_agy");
        let script = format!(
            "#!/bin/sh\nCOUNT_FILE='{}'\necho \"$*\" >> \"$COUNT_FILE\"\nN=$(wc -l < \"$COUNT_FILE\" | tr -d ' ')\nif [ \"$N\" = \"1\" ]; then\n  printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"gm-live-77\",\"status\":\"OK\",\"response\":\"⚠ Our servers are experiencing high traffic right now, please try again in a minute.\"}}}}'\nelse\n  printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"gm-live-77\",\"status\":\"OK\",\"response\":\"Recovered cleanly after retry!\"}}}}'\nfi\n",
            state_file.display()
        );
        std::fs::write(&fake_agy, script).unwrap();
        std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

        let run_id = "run_gem_1".to_string();
        store
            .append_event(
                &sess.id,
                Event {
                    event_type: "turn_started".into(),
                    run_id: Some(run_id.clone()),
                    backend: Some(Backend::Gemini),
                    prompt: Some("original user prompt".into()),
                    ..Default::default()
                },
                4096,
            )
            .unwrap();

        spawn_provider_turn_inner(
            store.clone(),
            sess.clone(),
            run_id.clone(),
            "original user prompt".into(),
            Some(fake_agy.to_string_lossy().to_string()),
            Some(vec![std::time::Duration::from_millis(15)]),
        );

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let events = store.load_events_page(&sess.id, 0, None, 50).unwrap();
            if events.iter().any(|e| e.event_type == "turn_finished") {
                assert!(
                    events.iter().any(|e| e.event_type == "assistant_message"
                        && e.text.as_deref() == Some("Recovered cleanly after retry!")),
                    "expected recovered assistant message, got: {:?}",
                    events
                );
                assert!(
                    events.iter().any(|e| e.event_type == "reasoning_summary"
                        && e.text.as_deref().unwrap_or("").contains("retrying automatically")),
                    "expected automatic retry progress event"
                );
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for gemini auto-recovery");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let invocations = std::fs::read_to_string(&state_file).unwrap();
        let lines: Vec<&str> = invocations.lines().collect();
        assert_eq!(lines.len(), 2, "expected exactly 2 CLI invocations, got: {:?}", lines);
        assert!(lines[0].contains("original user prompt"));
        assert!(lines[1].contains("--resume gm-live-77"), "second attempt must resume captured session: {}", lines[1]);
        assert!(lines[1].contains("go on"), "second attempt must use 'go on' continuation: {}", lines[1]);
    }
}
