//! Real external provider CLI subprocess runners for all 5 AgentsDock backends:
//! Claude (`claude`), Codex (`codex`), Cursor (`cursor-agent`/`agent`),
//! Antigravity / Gemini (`agy`/`gemini`), and OpenCode (`opencode`).

use crate::claude_runner::{
    build_claude_command, claude_runtime_diagnostic_from, ensure_claude_oauth_token,
    ClaudeCommandOptions, ClaudeInterruptionTracker, ClaudeStreamNormalizer,
};
use crate::codex_app_server::{
    active_codex_manager_for, build_exec_rollover_prompt, detect_exec_rollover_recovery,
    set_active_codex_manager, CodexAppServerSupervisor, CodexEventProjector, ThreadStartOptions,
};
use crate::cursor_runner::{
    build_cursor_command, build_cursor_subprocess_env, cursor_approval_request_text,
    cursor_retriable_stream_error, CursorCommandOptions, CursorRecoveryAction,
    CursorRecoveryController, CursorStreamNormalizer, CURSOR_DEFAULT_IDLE_TIMEOUT_SECONDS,
    CURSOR_DEFAULT_IDLE_WARN_SECONDS, CURSOR_DEFAULT_STARTUP_TIMEOUT_SECONDS,
};
use crate::opencode_runner::{
    build_opencode_command, build_opencode_subprocess_env, is_opencode_resume_failure,
    merge_opencode_usage, normalize_opencode_stream_event, opencode_stderr_diagnostic,
    quarantine_missing_opencode_session, OpenCodeCommandOptions, OpenCodeUsage,
};
use crate::process_guard::{
    configure_process_group, drain_stderr_tail, read_unbounded_line, resolve_session_cwd,
    scrub_std_subprocess_env, scrub_subprocess_env, terminate_process_tree, write_stdin_async,
    IdleAction, IdleWatchdog, ModelCapacityResendContext, ModelCapacityResendTracker,
    ProviderChildrenLedger, StreamLineOutcome, DEFAULT_MAX_STREAM_LINE_BYTES,
    DEFAULT_STDERR_TAIL_BYTES, IDLE_KILL_SECONDS, IDLE_WARN_SECONDS,
};
use crate::runtime_catalog::{
    record_runtime_failure, record_runtime_success, runtime_error_state,
};
use crate::store::ServerStore;
use crate::workspace_git_api::{capture_turn_git_baseline_cancellable, record_turn_code_diff};
use agentsdock_proto::{Backend, Event, Session};
use parking_lot::RwLock;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use tokio::io::BufReader;
use tokio::process::Command;
use tokio::sync::oneshot;

static CAPACITY_TRACKER: LazyLock<ModelCapacityResendTracker> =
    LazyLock::new(ModelCapacityResendTracker::new);
static VERSION_PROBE_STARTED: AtomicBool = AtomicBool::new(false);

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
    pub has_subagent_work: bool,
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
        // Strictly AGY_BIN / agy — never fall back to GEMINI_BIN.
        Backend::Gemini => resolve_candidate_bins("AGY_BIN", &["agy"]),
        Backend::OpenCode => resolve_candidate_bins("OPENCODE_BIN", &["opencode"]),
    }
}

fn probe_version(executable: &str) -> Option<String> {
    let mut cmd = std::process::Command::new(executable);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    scrub_std_subprocess_env(&mut cmd);
    let out = cmd.output().ok()?;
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

fn probe_provider_fast(backend: Backend) -> ProviderBinaryInfo {
    let executable = resolve_provider_binary(backend);
    ProviderBinaryInfo {
        backend: backend.as_str(),
        available: executable.is_some(),
        executable,
        version: None,
    }
}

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

/// Fast, non-blocking initial probe (filesystem check only); full `--version` probes run off
/// Tokio worker threads via `spawn_blocking` on first access.
static INSTALLED: LazyLock<RwLock<Arc<ProviderMap>>> = LazyLock::new(|| {
    let mut map = BTreeMap::new();
    for backend in [
        Backend::Claude,
        Backend::Codex,
        Backend::Cursor,
        Backend::Gemini,
        Backend::OpenCode,
    ] {
        map.insert(backend.as_str(), probe_provider_fast(backend));
    }
    RwLock::new(Arc::new(map))
});

fn trigger_background_version_probe() {
    if std::env::var("AGENTSDOCK_MOCK_PROVIDER").ok().as_deref() == Some("1") {
        return;
    }
    if VERSION_PROBE_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    // Run CLI `--version` probes on a detached OS thread so they never block Tokio worker
    // threads or delay Tokio runtime shutdown.
    let _ = std::thread::Builder::new()
        .name("provider-version-probe".into())
        .spawn(|| {
            let mut map = BTreeMap::new();
            for backend in [
                Backend::Claude,
                Backend::Codex,
                Backend::Cursor,
                Backend::Gemini,
                Backend::OpenCode,
            ] {
                map.insert(backend.as_str(), probe_provider(backend));
            }
            *INSTALLED.write() = Arc::new(map);
        });
}

pub fn discover_installed_providers() -> Arc<ProviderMap> {
    trigger_background_version_probe();
    Arc::clone(&INSTALLED.read())
}

pub(crate) fn refresh_provider(backend: Backend) {
    let provider = probe_provider(backend);
    Arc::make_mut(&mut INSTALLED.write()).insert(backend.as_str(), provider);
}

pub fn runtime_diagnostic_for(backend: &str, checked_at: &str) -> serde_json::Value {
    let err_state = runtime_error_state(backend);
    // Prefer the deep cached catalog diagnostic (which includes Hub-authenticated probes)
    // and preserve its authentic checked_at so shallow /api/health snapshots do not
    // overwrite a verified catalog diagnostic with a newer timestamp.
    if let Some(mut cached) = crate::runtime_catalog::cached_backend_diagnostic(backend) {
        if let Some(obj) = cached.as_object_mut() {
            if let Some(ref override_status) = err_state.status_override {
                obj.insert("status".into(), serde_json::json!(override_status));
                obj.insert("available".into(), serde_json::json!(override_status == "ready"));
                if override_status == "unauthenticated" {
                    obj.insert("authenticated".into(), serde_json::json!(false));
                }
                if override_status == "ready" && err_state.last_error.is_none() {
                    obj.insert("last_error".into(), serde_json::Value::Null);
                    obj.insert("last_error_at".into(), serde_json::Value::Null);
                }
            }
            if err_state.last_error.is_some() {
                obj.insert("last_error".into(), serde_json::json!(err_state.last_error));
                obj.insert("last_error_at".into(), serde_json::json!(err_state.last_error_at));
            }
            return cached;
        }
    }

    let discovered = discover_installed_providers();
    let probe = discovered.get(backend);
    let available_bin = probe.map(|p| p.available).unwrap_or(false);
    let version = probe.and_then(|p| p.version.clone());

    if backend == "claude" {
        let oauth_tok = std::env::var("CLAUDE_CODE_OAUTH_TOKEN").ok();
        let mut diag = claude_runtime_diagnostic_from(
            available_bin,
            version.as_deref(),
            oauth_tok.as_deref(),
            err_state.last_error.as_deref(),
        );
        if let Some(obj) = diag.as_object_mut() {
            obj.insert("checked_at".into(), serde_json::json!(checked_at));
            obj.insert("last_error".into(), serde_json::json!(err_state.last_error));
            obj.insert("last_error_at".into(), serde_json::json!(err_state.last_error_at));
        }
        return diag;
    }

    let label = match backend {
        "codex" => "Codex",
        "cursor" => "Cursor",
        "gemini" => "Antigravity CLI",
        _ => "OpenCode",
    };

    // On Hub-authenticated remotes, provider credentials live on the Hub rather than
    // local disk; before the catalog probe finishes, report "unknown" rather than a
    // false "unauthenticated" error — unless a live turn already proved the provider ready.
    if available_bin
        && matches!(backend, "gemini" | "codex" | "cursor")
        && crate::hub_provider_auth::hub_provider_install().is_some()
    {
        if err_state.status_override.as_deref() == Some("ready") {
            return serde_json::json!({
                "backend": backend,
                "status": "ready",
                "available": true,
                "installed": true,
                "authenticated": true,
                "version": version,
                "message": format!("{label} is installed and ready."),
                "action": serde_json::Value::Null,
                "checked_at": checked_at,
                "last_error": err_state.last_error,
                "last_error_at": err_state.last_error_at,
            });
        }
        return serde_json::json!({
            "backend": backend,
            "status": "unknown",
            "available": false,
            "installed": true,
            "authenticated": serde_json::Value::Null,
            "version": version,
            "message": format!("{label} is installed; checking Hub provider login."),
            "action": serde_json::Value::Null,
            "checked_at": checked_at,
            "last_error": err_state.last_error,
            "last_error_at": err_state.last_error_at,
        });
    }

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
    serde_json::json!({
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
        "last_error": err_state.last_error,
        "last_error_at": err_state.last_error_at,
    })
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
    std::env::var("AGENTSDOCK_GEMINI_TURN_TIMEOUT_SECONDS")
        .ok()
        .or_else(|| std::env::var("GEMINI_TURN_TIMEOUT_SECONDS").ok())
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

pub(crate) fn permission_mode_key(backend: Backend) -> &'static str {
    match backend {
        Backend::Claude => "claude_permission_mode",
        Backend::Codex => "codex_sandbox_mode",
        Backend::Cursor => "cursor_permission_mode",
        Backend::Gemini => "gemini_permission_mode",
        Backend::OpenCode => "opencode_permission_mode",
    }
}

pub(crate) fn resolve_permission_mode(sess: &Session) -> &'static str {
    let raw = sess
        .extra
        .get(permission_mode_key(sess.backend))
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
    build_provider_command_with_cwd(sess, prompt, program_override, resolved_cwd(sess), false)
}

fn build_provider_command_with_cwd(
    sess: &Session,
    prompt: &str,
    program_override: Option<&str>,
    cwd: PathBuf,
    cursor_single_turn: bool,
) -> anyhow::Result<ProviderCommandSpec> {
    anyhow::ensure!(sess.codex_provider.as_deref() != Some("custom"),
        "Custom endpoints require the native Codex app-server.");
    let program = match program_override {
        Some(p) if !p.is_empty() => p.to_string(),
        _ => resolve_provider_binary(sess.backend).ok_or_else(|| {
            anyhow::anyhow!(
                "Provider CLI for {:?} is not installed or not on PATH",
                sess.backend
            )
        })?,
    };
    let resume_id = existing_resume_id(sess);
    let mut args = Vec::new();
    let mut stdin_prompt = None;
    let env_overrides = Vec::new();

    let perm_mode = resolve_permission_mode(sess);

    match sess.backend {
        Backend::Claude => {
            let claude_perm = Some(
                crate::claude_runner::resolve_claude_permission_mode(sess).to_string(),
            );
            let fork_from_id = sess
                .fork_from
                .as_ref()
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let fork_resume_at = sess
                .extra
                .get("fork_resume_session_at")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let (effective_resume, fork_session, resume_session_at) = if let Some(ff) = fork_from_id {
                (Some(ff), true, fork_resume_at)
            } else {
                (resume_id, false, None)
            };
            let full_cmd = build_claude_command(&ClaudeCommandOptions {
                claude_bin: program.clone(),
                model: sess.model.clone(),
                effort: sess.effort.clone(),
                permission_mode: claude_perm,
                resume_session_id: effective_resume,
                fork_session,
                resume_session_at,
                allowed_tools: Vec::new(),
                disallowed_tools: Vec::new(),
                mcp_config: None,
                system_prompt_snapshot_off: true,
                setting_sources: Some("user,project,local".into()),
                add_dirs: Vec::new(),
                append_system_prompt: sess.system_prompt.clone(),
                prompt: None,
            });
            args.extend(full_cmd.into_iter().skip(1));
            stdin_prompt = Some(prompt.to_string());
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
            let full_cmd = build_cursor_command(&CursorCommandOptions {
                cursor_bin: program.clone(),
                resume_session_id: resume_id,
                model: sess.model.clone(),
                permission_mode: Some(perm_mode.to_string()),
                single_turn: cursor_single_turn,
                add_dirs: Vec::new(),
            });
            args.extend(full_cmd.into_iter().skip(1));
            // Prompt ALWAYS piped over stdin (never in argv).
            stdin_prompt = Some(prompt.to_string());
        }
        Backend::Gemini => {
            args.extend([
                "-p".into(),
                prompt.to_string(),
                "--output-format".into(),
                "stream-json".into(),
            ]);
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
        }
        Backend::OpenCode => {
            let full_cmd = build_opencode_command(&OpenCodeCommandOptions {
                opencode_bin: program.clone(),
                workdir: Some(cwd.to_string_lossy().into_owned()),
                resume_session_id: resume_id,
                model: sess.model.clone(),
                effort: sess.effort.clone(),
                attachment_paths: Vec::new(),
                enforced_agent_name: None,
                force_fork: false,
            })?;
            args.extend(full_cmd.into_iter().skip(1));
            // Prompt ALWAYS piped over stdin (never in argv).
            stdin_prompt = Some(prompt.to_string());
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
        has_subagent_work: false,
    };

    let mk_event = |event_type: &str| Event {
        event_type: event_type.into(),
        run_id: Some(run_id.to_string()),
        backend: Some(backend),
        ..Default::default()
    };
    let mk_tool = |tid: &str, name: &str, input: serde_json::Value| {
        serde_json::json!({
            "id": tid,
            "name": name,
            "title": name,
            "input": input,
        })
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
                                            ev.phase = Some("reasoning".into());
                                            out.events.push(ev);
                                        }
                                    }
                                }
                                "text" => {
                                    if let Some(t) = blk.get("text").and_then(|v| v.as_str()) {
                                        if !t.is_empty() {
                                            let mut ev = mk_event("assistant_text");
                                            ev.text = Some(t.to_string());
                                            out.events.push(ev);
                                            out.final_result_text = Some(t.to_string());
                                        }
                                    }
                                }
                                "tool_use" => {
                                    let tid = blk
                                        .get("id")
                                        .and_then(|v| v.as_str())
                                        .filter(|s| !s.is_empty())
                                        .map(ToString::to_string)
                                        .unwrap_or_else(|| format!("tool_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
                                    let name = blk.get("name").and_then(|v| v.as_str()).unwrap_or("tool").to_string();
                                    let input = blk.get("input").cloned().unwrap_or_else(|| serde_json::json!({}));
                                    let mut ev = mk_event("tool_started");
                                    ev.tool_id = Some(tid.clone());
                                    ev.tool = Some(mk_tool(&tid, &name, input.clone()));
                                    ev.tool_name = Some(name);
                                    ev.tool_input = Some(input);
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
                                let tid = blk
                                    .get("tool_use_id")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(ToString::to_string)
                                    .unwrap_or_else(|| format!("tool_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
                                let is_err = blk.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false);
                                let mut ev = mk_event("tool_finished");
                                ev.tool_id = Some(tid.clone());
                                ev.tool = Some(mk_tool(&tid, "tool", serde_json::json!({})));
                                ev.is_error = Some(is_err);
                                ev.exit_code = Some(if is_err { 1 } else { 0 });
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
                            "collab_tool_call" | "collab_agent_tool_call" | "sub_agent_activity" => {
                                out.has_subagent_work = true;
                            }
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
                                    let trimmed = t.trim();
                                    if !trimmed.is_empty() {
                                        let phase = item.get("phase").and_then(|v| v.as_str()).unwrap_or("");
                                        if phase == "commentary" {
                                            let mut ev = mk_event("reasoning_summary");
                                            ev.phase = Some("commentary".into());
                                            ev.text = Some(trimmed.to_string());
                                            out.events.push(ev);
                                        } else {
                                            let mut ev = mk_event("assistant_text");
                                            if phase == "final_answer" {
                                                ev.phase = Some("final_answer".into());
                                            }
                                            ev.text = Some(trimmed.to_string());
                                            out.events.push(ev);
                                            out.final_result_text = Some(trimmed.to_string());
                                        }
                                    }
                                }
                            }
                            "command_execution" => {
                                let tid = item
                                    .get("id")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(ToString::to_string)
                                    .unwrap_or_else(|| format!("cmd_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
                                let input = serde_json::json!({
                                    "command": item.get("command").cloned().unwrap_or(serde_json::Value::Null)
                                });
                                if typ == "item.started" {
                                    let mut ev = mk_event("tool_started");
                                    ev.tool_id = Some(tid.clone());
                                    ev.tool = Some(mk_tool(&tid, "shell", input.clone()));
                                    ev.tool_name = Some("shell".into());
                                    ev.tool_input = Some(input);
                                    out.events.push(ev);
                                } else {
                                    let code = item.get("exit_code").and_then(|v| v.as_i64()).map(|c| c as i32);
                                    let mut ev = mk_event("tool_finished");
                                    ev.tool_id = Some(tid.clone());
                                    ev.tool = Some(mk_tool(&tid, "shell", input));
                                    ev.tool_name = Some("shell".into());
                                    ev.exit_code = code;
                                    ev.is_error = code.map(|c| c != 0);
                                    ev.output = item
                                        .get("aggregated_output")
                                        .and_then(|v| v.as_str())
                                        .map(ToString::to_string);
                                    out.events.push(ev);
                                }
                            }
                            "mcp_tool_call" | "file_change" if typ == "item.completed" => {
                                let tid = item
                                    .get("id")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(ToString::to_string)
                                    .unwrap_or_else(|| format!("tool_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
                                let name = item
                                    .get("tool")
                                    .or_else(|| item.get("type"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("tool")
                                    .to_string();
                                let mut ev = mk_event("tool_finished");
                                ev.tool_id = Some(tid.clone());
                                ev.tool = Some(mk_tool(&tid, &name, serde_json::json!({})));
                                ev.tool_name = Some(name);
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
                                let mut ev = mk_event("assistant_text");
                                ev.text = Some(t.to_string());
                                out.events.push(ev);
                                out.final_result_text = Some(t.to_string());
                            }
                        }
                    }
                }
                "tool_call" => {
                    let sub = val.get("subtype").and_then(|v| v.as_str()).unwrap_or("");
                    let tid = val
                        .get("call_id")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("tool_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
                    let name = val
                        .get("tool_call")
                        .and_then(|v| v.as_object())
                        .and_then(|m| m.keys().next())
                        .cloned()
                        .unwrap_or_else(|| "tool".into());
                    let mut ev = mk_event(if sub == "completed" { "tool_finished" } else { "tool_started" });
                    ev.tool_id = Some(tid.clone());
                    ev.tool = Some(mk_tool(&tid, &name, val.get("tool_call").cloned().unwrap_or_else(|| serde_json::json!({}))));
                    ev.tool_name = Some(name);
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
                            let mut ev = mk_event("assistant_text");
                            ev.text = Some(t.to_string());
                            out.events.push(ev);
                            out.final_result_text = Some(t.to_string());
                        }
                    }
                }
                "tool_call" | "tool_use" => {
                    let tid = val
                        .get("tool_id")
                        .or_else(|| val.get("id"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("tool_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
                    let name = val
                        .get("tool_name")
                        .or_else(|| val.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("tool")
                        .to_string();
                    let input = val.get("parameters").or_else(|| val.get("input")).cloned().unwrap_or_else(|| serde_json::json!({}));
                    let mut ev = mk_event("tool_started");
                    ev.tool_id = Some(tid.clone());
                    ev.tool = Some(mk_tool(&tid, &name, input.clone()));
                    ev.tool_name = Some(name);
                    ev.tool_input = Some(input);
                    out.events.push(ev);
                }
                "tool_result" => {
                    let tid = val
                        .get("tool_id")
                        .or_else(|| val.get("id"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("tool_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
                    let name = val
                        .get("tool_name")
                        .or_else(|| val.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("tool")
                        .to_string();
                    let mut ev = mk_event("tool_finished");
                    ev.tool_id = Some(tid.clone());
                    ev.tool = Some(mk_tool(&tid, &name, serde_json::json!({})));
                    ev.tool_name = Some(name);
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
            if let Ok(Some(parsed)) = normalize_opencode_stream_event("", run_id, trimmed) {
                out.provider_session_id = parsed.provider_session_id;
                if let Some(ev) = parsed.event {
                    if ev.event_type == "error" {
                        out.is_error = true;
                    }
                    if ev.event_type == "assistant_text" {
                        if let Some(ref t) = ev.text {
                            out.final_result_text = Some(t.clone());
                        }
                    }
                    out.events.push(ev);
                }
            } else {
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
                            let mut ev = mk_event("assistant_text");
                            ev.text = Some(t.to_string());
                            out.events.push(ev);
                            out.final_result_text = Some(t.to_string());
                        }
                    }
                    "tool_use" => {
                        let tid = val
                            .pointer("/part/callID")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                            .unwrap_or_else(|| format!("tool_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
                        let name = val
                            .pointer("/part/tool")
                            .or_else(|| val.get("tool"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("tool")
                            .to_string();
                        let input = val.pointer("/part/state/input").cloned().unwrap_or_else(|| serde_json::json!({}));
                        let mut ev = mk_event("tool_started");
                        ev.tool_id = Some(tid.clone());
                        ev.tool = Some(mk_tool(&tid, &name, input.clone()));
                        ev.tool_name = Some(name);
                        ev.tool_input = Some(input);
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
    }

    Some(out)
}

pub fn use_mock_provider() -> bool {
    std::env::var("AGENTSDOCK_MOCK_PROVIDER")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

pub(crate) fn codex_app_server_enabled() -> bool {
    !matches!(
        std::env::var("AGENTSDOCK_CODEX_USE_APP_SERVER")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("0" | "false" | "FALSE" | "off" | "OFF" | "no" | "NO")
    )
}

fn turn_has_internal_purpose(store: &ServerStore, session_id: &str, run_id: &str) -> bool {
    let Ok(events) = store.load_events_page(session_id, 0, None, 200) else {
        return false;
    };
    events.iter().rev().any(|ev| {
        ev.event_type == "turn_started"
            && ev.run_id.as_deref() == Some(run_id)
            && (ev.purpose.is_some()
                || ev.extra.get("job_id").and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty()))
    })
}

pub(crate) fn codex_manager(store: &ServerStore, sess: &Session) -> anyhow::Result<Arc<CodexAppServerSupervisor>> {
    if let Some(manager) = active_codex_manager_for(store, sess) {
        return Ok(manager);
    }
    let bin = resolve_provider_binary(Backend::Codex)
        .ok_or_else(|| anyhow::anyhow!("Codex CLI not installed"))?;
    if let Some(provider) = crate::codex_provider::CustomProvider::for_session(store.state_dir(), sess)? {
        return Ok(crate::codex_app_server::custom_manager(store.state_dir(), bin, resolved_cwd(sess), provider));
    }
    let manager = CodexAppServerSupervisor::new(bin, Vec::new(), resolved_cwd(sess), 16);
    set_active_codex_manager(manager.clone());
    Ok(manager)
}

struct CodexGoalStart {
    manager: Arc<CodexAppServerSupervisor>,
    params: serde_json::Value,
    budget: Option<u64>,
    ack: oneshot::Sender<Result<(), String>>,
}

pub(crate) async fn start_codex_goal(
    store: Arc<ServerStore>, sess: Session, manager: Arc<CodexAppServerSupervisor>,
    params: serde_json::Value, budget: Option<u64>,
) -> anyhow::Result<()> {
    let run_id = format!("codexgoal_{}", uuid::Uuid::new_v4().simple());
    let (ack, result) = oneshot::channel();
    store.append_event(&sess.id, Event {
        event_type: "turn_started".into(), run_id: Some(run_id.clone()), backend: Some(Backend::Codex),
        purpose: Some("codex_goal_resume".into()), ..Default::default()
    }, 4096)?;
    // Registration is synchronous under the same admission lock as an ordinary user turn.
    // The runner owns the subscription even if the HTTP caller disconnects.
    let goal = CodexGoalStart { manager, params, budget, ack };
    spawn_provider_turn_inner(store, sess, run_id, String::new(), None, None, None, Some(goal));
    result.await.map_err(|_| anyhow::anyhow!("Goal activation interrupted"))?.map_err(anyhow::Error::msg)
}

/// Dispatch a Codex turn through the persistent multiplexed `CodexAppServerSupervisor`.
/// Returns `Ok(())` when the turn ran to completion or cancellation via app-server, or `Err`
/// when app-server is unavailable so caller can cleanly fall back to hardened `codex exec`.
async fn run_codex_app_server_turn(
    store: &Arc<ServerStore>,
    sess: &Session,
    run_id: &str,
    prompt: &str,
    cwd: &Path,
    agent_cli_env: &BTreeMap<String, String>,
    skill_selection: Option<&crate::provider_shared::ProviderCommandRecord>,
    cancel_rx: &mut oneshot::Receiver<()>,
    goal_start: &mut Option<CodexGoalStart>,
) -> anyhow::Result<()> {
    let custom = crate::codex_provider::CustomProvider::for_session(store.state_dir(), sess)?
        .map(|p| p.selection(sess.model.as_deref(), sess.effort.as_deref())).transpose()?;
    let manager = match goal_start.as_ref() {
        Some(goal) => goal.manager.clone(),
        None => codex_manager(store, sess)?,
    };
    manager.attach_store(store.clone());
    manager.set_interactive(true);
    manager.start().await?;
    let perm_mode = resolve_permission_mode(sess);
    let fallback_sandbox = match perm_mode {
        "plan" => "read-only",
        "default" | "accept_edits" => "workspace-write",
        _ => "danger-full-access",
    };
    let codex_policy = crate::codex_app_server::resolve_codex_policy(sess, fallback_sandbox);
    let model_override = custom.as_ref().map(|m| m.id.clone())
        .or_else(|| sess.model.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string));
    let effort_override = sess.effort.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string);
    let mut codex_cfg_map = if !agent_cli_env.is_empty() {
        crate::provider_mcp::codex_provider_mcp_config(&store.http_origin())
    } else {
        serde_json::Map::new()
    };
    // Enable Codex's interactive `request_user_input` tool in default mode (not only Plan mode).
    codex_cfg_map.insert(
        "features.default_mode_request_user_input".into(),
        serde_json::json!(true),
    );
    if goal_start.is_some() {
        codex_cfg_map.insert("features.goals".into(), serde_json::json!(true));
    }
    if let Some(model) = &custom {
        codex_cfg_map.insert("model_reasoning_summary".into(), serde_json::json!(model.summary));
    }
    let mcp_cfg = Some(serde_json::Value::Object(codex_cfg_map));
    let mcp_ref = (!agent_cli_env.is_empty()).then(|| {
        format!(
            "the run-bound MCP server `{}` and its `run` tool",
            crate::provider_mcp::CODEX_PROVIDER_MCP_SERVER_NAME
        )
    });
    // load-bearing: the shared `codex app-server` subprocess does NOT carry per-run
    // AGENTSDOCK_HELPER_BIN / AGENTSDOCK_PROVIDER_AUTHORITY_FILE env vars, so Codex
    // app-server turns must use the MCP `run` tool exclusively.
    let codex_dev_instructions = crate::session_titles::build_provider_instructions(
        Backend::Codex,
        store.state_dir(),
        &sess.id,
        mcp_ref.as_deref(),
        false,
        sess.system_prompt.as_deref(),
    );
    let codex_inst_hash =
        crate::session_titles::provider_instruction_hash(Backend::Codex, &codex_dev_instructions);
    let policy_changed = sess
        .extra
        .get("codex_instruction_hash")
        .and_then(|v| v.as_str())
        != Some(codex_inst_hash.as_str());
    let mut resumed_existing = false;
    let thread_id = if let Some(existing_tid) = existing_resume_id(sess) {
        let mut resume_obj = serde_json::Map::new();
        resume_obj.insert("cwd".into(), serde_json::json!(cwd.to_string_lossy().as_ref()));
        resume_obj.insert("approvalPolicy".into(), serde_json::json!(codex_policy.approval_policy));
        resume_obj.insert("sandbox".into(), serde_json::json!(codex_policy.sandbox_mode));
        resume_obj.insert("approvalsReviewer".into(), serde_json::json!(codex_policy.approvals_reviewer));
        if let Some(ref profile) = codex_policy.permission_profile {
            resume_obj.insert("permissionProfile".into(), serde_json::json!(profile));
        }
        if let Some(ref m) = model_override {
            resume_obj.insert("model".into(), serde_json::json!(m));
        }
        if let Some(ref e) = effort_override {
            resume_obj.insert("effort".into(), serde_json::json!(e));
        }
        if let Some(cfg) = &mcp_cfg {
            resume_obj.insert("config".into(), cfg.clone());
        }
        if policy_changed {
            resume_obj.insert(
                "developerInstructions".into(),
                serde_json::json!(&codex_dev_instructions),
            );
        }
        match manager
            .resume_thread(&existing_tid, serde_json::Value::Object(resume_obj))
            .await
        {
            Ok(tid) => {
                resumed_existing = true;
                tid
            }
            // Never move a saved objective to an unrelated, context-free thread.
            Err(err) if goal_start.is_some() || custom.is_some() => return Err(err),
            Err(_) => {
                manager
                    .start_thread(ThreadStartOptions {
                        cwd: cwd.to_string_lossy().into_owned(),
                        model: model_override.clone(),
                        effort: effort_override.clone(),
                        service_tier: None,
                        approval_policy: Some(codex_policy.approval_policy.to_string()),
                        sandbox_mode: Some(codex_policy.sandbox_mode.to_string()),
                        codex_permission_profile: codex_policy.permission_profile.clone(),
                        codex_approvals_reviewer: Some(codex_policy.approvals_reviewer.to_string()),
                        developer_instructions: Some(codex_dev_instructions.clone()),
                        config: mcp_cfg.clone(),
                    })
                    .await?
            }
        }
    } else {
        manager
            .start_thread(ThreadStartOptions {
                cwd: cwd.to_string_lossy().into_owned(),
                model: model_override.clone(),
                effort: effort_override.clone(),
                service_tier: None,
                approval_policy: Some(codex_policy.approval_policy.to_string()),
                sandbox_mode: Some(codex_policy.sandbox_mode.to_string()),
                codex_permission_profile: codex_policy.permission_profile.clone(),
                codex_approvals_reviewer: Some(codex_policy.approvals_reviewer.to_string()),
                developer_instructions: Some(codex_dev_instructions.clone()),
                config: mcp_cfg,
            })
            .await?
    };
    if resumed_existing && policy_changed {
        // Some Codex versions defer changed resume developerInstructions until a subsequent turn;
        // inject one developer item so the current turn immediately sees updated Canvas/policy guidance.
        let _ = manager
            .inject_items(
                &thread_id,
                vec![crate::codex_app_server::codex_raw_developer_message(
                    &codex_dev_instructions,
                )],
            )
            .await;
    }
    manager.bind_thread_session(&thread_id, &sess.id);
    if goal_start.is_some() || custom.is_some() {
        if let Some(previous) = existing_resume_id(sess) {
            anyhow::ensure!(thread_id == previous, "Codex resumed a different thread");
        }
        store.record_provider_session_id(&sess.id, Backend::Codex, &thread_id)?;
    } else {
        let _ = store.record_provider_session_id(&sess.id, Backend::Codex, &thread_id);
    }
    if policy_changed {
        let _ = store.patch_session(
            &sess.id,
            &serde_json::json!({ "codex_instruction_hash": codex_inst_hash }),
        );
    }

    let mut turn_overrides_map = serde_json::Map::new();
    turn_overrides_map.insert("cwd".into(), serde_json::json!(cwd.to_string_lossy().as_ref()));
    turn_overrides_map.insert("summary".into(), serde_json::json!("detailed"));
    turn_overrides_map.insert("approvalPolicy".into(), serde_json::json!(codex_policy.approval_policy));
    turn_overrides_map.insert("approvalsReviewer".into(), serde_json::json!(codex_policy.approvals_reviewer));
    if let Some(ref profile) = codex_policy.permission_profile {
        turn_overrides_map.insert("permissions".into(), serde_json::json!(profile));
    } else {
        turn_overrides_map.insert("sandboxPolicy".into(), serde_json::json!({ "type": codex_policy.sandbox_policy_type }));
    }
    if let Some(ref m) = model_override {
        turn_overrides_map.insert("model".into(), serde_json::json!(m));
    }
    if let Some(ref e) = effort_override {
        turn_overrides_map.insert("effort".into(), serde_json::json!(e));
    }
    if let Some(model) = &custom { model.apply_turn(&mut turn_overrides_map); }
    let _codex_mcp_guard = if !agent_cli_env.is_empty() {
        let (proof, guard) =
            crate::provider_mcp::register_codex_mcp_run(&sess.id, &thread_id, run_id, agent_cli_env);
        turn_overrides_map.insert(
            "responsesapiClientMetadata".into(),
            serde_json::json!({
                "agentsdock_run_id": run_id,
                "agentsdock_run_proof": proof,
            }),
        );
        Some(guard)
    } else {
        None
    };
    let turn_overrides = serde_json::Value::Object(turn_overrides_map);

    let mut notif_rx = manager.subscribe_notifications();
    let generation = manager.generation();
    let count_iteration = || {
        if let Ok(Some(session)) = store.get_session(&sess.id) {
            if let Some(mut goal) = session.goal {
                goal.iterations = goal.iterations.saturating_add(1);
                let _ = store.patch_session(&sess.id, &serde_json::json!({"goal":goal}));
            }
        }
    };
    let mut goal_active = goal_start.is_some();
    let mut goal_deadline = None;
    let mut turn_id = if let Some(start) = goal_start.as_mut() {
        // Setting the goal launches it. Sending turn/start too would duplicate the work.
        let params = std::mem::take(&mut start.params);
        let goal = crate::codex_routes::set_native_goal(&manager, &thread_id, params).await?;
        if goal["status"] != "active" {
            crate::codex_routes::save_codex_goal(store, &sess.id, Some(&goal), start.budget, false)?;
            anyhow::bail!("Codex did not activate the goal ({}).", goal["status"]);
        }
        // thread/resume can replay the old paused snapshot before goal/set's reply.
        // Subscribe before the RPC, but only publish the new goal once its turn starts.
        let started = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while let Ok(n) = notif_rx.recv().await {
                if n.method == "turn/started" && n.params["threadId"] == thread_id {
                    return n.params.pointer("/turn/id").and_then(|v| v.as_str()).map(str::to_owned);
                }
            }
            None
        }).await;
        let Ok(Some(id)) = started else {
            let pause = serde_json::json!({"status":"paused", "origin":"automatic"});
            let paused = crate::codex_routes::set_native_goal(&manager, &thread_id, pause).await?;
            crate::codex_routes::save_codex_goal(store, &sess.id, Some(&paused), start.budget, false)?;
            anyhow::bail!("Codex did not start the goal. Check the thread and resume it.");
        };
        let used = goal["timeUsedSeconds"].as_u64().unwrap_or(0);
        goal_deadline = start.budget.and_then(|b| tokio::time::Instant::now().checked_add(
            std::time::Duration::from_secs(b.saturating_sub(used))));
        crate::codex_routes::save_codex_goal(store, &sess.id, Some(&goal), start.budget, false)?;
        count_iteration();
        let _ = goal_start.take().unwrap().ack.send(Ok(()));
        id
    } else {
        let input = crate::provider_shared::codex_skill_turn_input(prompt, skill_selection);
        manager.start_turn(&thread_id, input, turn_overrides).await?.turn_id
    };
    let mut between_turns = false;
    let mut budget_expired = false;

    let mut projector = CodexEventProjector::new(run_id.to_string());
    let mut watchdog = IdleWatchdog::new(IDLE_WARN_SECONDS, IDLE_KILL_SECONDS);
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(10));
    let mut stopped = false;
    let mut final_text_parts: Vec<String> = Vec::new();
    let mut had_error = false;

    loop {
        tokio::select! {
            biased;
            _ = &mut *cancel_rx => {
                stopped = true;
                manager.decline_pending_for_session(&sess.id);
                break;
            }
            _ = async {
                match goal_deadline {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => std::future::pending().await,
                }
            } => {
                budget_expired = true;
                stopped = true;
                break;
            }
            _ = tick.tick() => {
                if !manager.ready() || manager.generation() != generation {
                    had_error = true;
                    break;
                }
                if manager.interactions.pending_count_for_session(&sess.id) > 0 {
                    watchdog.record_activity(std::time::Instant::now());
                    continue;
                }
                match watchdog.poll(std::time::Instant::now()) {
                    IdleAction::Active => {}
                    IdleAction::Warn { idle_seconds } => {
                        let _ = IdleWatchdog::emit_idle_warning(store, &sess.id, run_id, Backend::Codex, idle_seconds);
                    }
                    IdleAction::Kill { idle_seconds } => {
                        let _ = store.emit_runner_event(&sess.id, Event {
                            event_type: "error".into(),
                            run_id: Some(run_id.to_string()),
                            backend: Some(Backend::Codex),
                            message: Some(format!("Codex app-server turn killed after {idle_seconds}s idle")),
                            ..Default::default()
                        }, 4096);
                        had_error = true;
                        break;
                    }
                }
            }
            notif = notif_rx.recv() => {
                match notif {
                    Ok(n) => {
                        let n_tid = n.params.get("threadId").and_then(|v| v.as_str()).unwrap_or("");
                        if !n_tid.is_empty() && n_tid != thread_id {
                            continue;
                        }
                        // Codex collaboration packets need not produce a visible tool row.
                        if n_tid == thread_id && matches!(n.method.as_str(), "item/started" | "item/completed")
                            && matches!(n.params["item"]["type"].as_str(), Some("collabAgentToolCall" | "collabToolCall" | "subAgentActivity"))
                        {
                            store.note_subagent_work(&sess.id, run_id);
                        }
                        watchdog.record_activity(std::time::Instant::now());
                        if n.method == "thread/goal/updated" || n.method == "thread/goal/cleared" {
                            if n_tid != thread_id { continue; }
                            let goal = n.params.get("goal").filter(|g| g["threadId"] == thread_id);
                            if goal.is_none() && n.method != "thread/goal/cleared" { continue; }
                            let Ok(Some(current)) = store.get_session(&sess.id) else { break };
                            let budget = goal.and(current.codex_goal_time_budget_seconds);
                            goal_active = goal.is_some_and(|g| g["status"] == "active");
                            let used = goal.and_then(|g| g["timeUsedSeconds"].as_u64()).unwrap_or(0);
                            let exhausted = budget.is_some_and(|b| used >= b || current.codex_goal_time_budget_exhausted);
                            goal_deadline = budget.filter(|_| goal_active).and_then(|b|
                                tokio::time::Instant::now().checked_add(std::time::Duration::from_secs(b.saturating_sub(used))));
                            // After a live turn starts, returning Err would replay its prompt via codex exec.
                            if let Err(e) = crate::codex_routes::save_codex_goal(store, &sess.id, goal, budget, exhausted) {
                                tracing::warn!(error = %e, "Could not persist the native goal");
                                had_error = true;
                                break;
                            }
                            if !goal_active && between_turns { break; }
                            continue;
                        }
                        if n.method == "turn/started" && n_tid == thread_id {
                            if let Some(id) = n.params.pointer("/turn/id").and_then(|v| v.as_str()) {
                                if between_turns && id != turn_id { count_iteration(); }
                                turn_id = id.to_owned();
                                between_turns = false;
                            }
                        }
                        if n.method == "thread/name/updated" {
                            if let Some(clean) = n
                                .params
                                .get("threadName")
                                .and_then(|v| v.as_str())
                                .and_then(crate::session_titles::clean_native_title)
                            {
                                let _ = store.adopt_auto_title(
                                    &sess.id,
                                    &clean,
                                    "provider",
                                    Some(Backend::Codex),
                                    Some(&thread_id),
                                    None,
                                    None,
                                );
                            }
                            continue;
                        }
                        let cur_seq = store.max_event_seq(&sess.id).unwrap_or(0);
                        for ev in projector.project(&n, cur_seq) {
                            if ev.event_type == "error" {
                                had_error = true;
                                if let Some(msg) = &ev.message {
                                    CAPACITY_TRACKER.note_error_message(run_id, msg);
                                }
                            }
                            if ev.event_type == "assistant_text" {
                                if let Some(t) = ev.text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                    final_text_parts.push(t.to_string());
                                }
                            }
                            let _ = store.emit_runner_event(&sess.id, ev, 4096);
                        }
                        if matches!(n.method.as_str(), "turn/completed" | "turn/failed") {
                            let status = n.params.pointer("/turn/status").and_then(|s| s.as_str());
                            stopped = status == Some("interrupted");
                            if goal_active && status == Some("completed") && !had_error {
                                // Codex starts the next iteration on this same subscription.
                                between_turns = true;
                                continue;
                            }
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        }
    }
    if manager.ready() && manager.generation() == generation && (stopped || had_error) {
        if goal_active {
            let params = serde_json::json!({"status":"paused", "origin":"automatic"});
            if let Ok(goal) = crate::codex_routes::set_native_goal(&manager, &thread_id, params).await {
                if let Ok(Some(s)) = store.get_session(&sess.id) {
                    let _ = crate::codex_routes::save_codex_goal(store, &sess.id, Some(&goal),
                        s.codex_goal_time_budget_seconds, budget_expired || s.codex_goal_time_budget_exhausted);
                }
            }
        }
        if !between_turns && !turn_id.is_empty() {
            let _ = manager.interrupt_turn(&thread_id, &turn_id).await;
        }
    }
    for ev in projector.flush_interrupted() {
        let _ = store.emit_runner_event(&sess.id, ev, 4096);
    }
    manager.decline_pending_for_session(&sess.id);
    manager.release_turn(&thread_id);
    let mut turn_extra = BTreeMap::new();
    if !turn_id.trim().is_empty() {
        turn_extra.insert("provider_turn_id".into(), serde_json::json!(turn_id));
    }
    turn_extra.insert("provider_thread_id".into(), serde_json::json!(thread_id));
    if stopped {
        let _ = store.emit_runner_event(&sess.id, Event {
            event_type: "turn_stopped".into(),
            run_id: Some(run_id.to_string()),
            backend: Some(Backend::Codex),
            message: Some(if budget_expired { "Goal time budget exhausted." } else { "Stopped by user" }.into()),
            extra: turn_extra,
            ..Default::default()
        }, 4096);
    } else {
        if custom.is_none() {
            if had_error {
                record_runtime_failure("codex", "Codex app-server turn failed", false, None);
            } else {
                record_runtime_success("codex");
            }
        }
        let acc_text = final_text_parts.join("\n\n");
        let reply_for_title = (!had_error && !acc_text.is_empty()).then(|| acc_text.clone());
        let _ = store.emit_runner_event(&sess.id, Event {
            event_type: "turn_finished".into(),
            run_id: Some(run_id.to_string()),
            backend: Some(Backend::Codex),
            result_text: (!acc_text.is_empty()).then_some(acc_text),
            is_error: Some(had_error),
            exit_code: Some(if had_error { 1 } else { 0 }),
            extra: turn_extra,
            ..Default::default()
        }, 4096);
        // The separate title generator uses the ordinary account. Keep the local prompt title here.
        if !had_error && custom.is_none() {
            let is_internal = turn_has_internal_purpose(store, &sess.id, run_id);
            crate::session_titles::schedule_post_turn_titling(
                store.clone(),
                sess.id.clone(),
                reply_for_title,
                is_internal,
            );
        }
    }
    Ok(())
}

/// Spawn one live provider CLI turn in the background, streaming NDJSON events into
/// `ServerStore` (SQLite WAL + WebSocket/QUIC broadcast) with real `stop` cancellation.
pub fn spawn_provider_turn(
    store: Arc<ServerStore>,
    sess: Session,
    run_id: String,
    prompt: String,
) {
    spawn_provider_turn_inner(store, sess, run_id, prompt, None, None, None, None);
}

pub fn spawn_provider_turn_with_skill(
    store: Arc<ServerStore>,
    sess: Session,
    run_id: String,
    prompt: String,
    skill_selection: Option<crate::provider_shared::ProviderCommandRecord>,
) {
    spawn_provider_turn_inner(store, sess, run_id, prompt, skill_selection, None, None, None);
}

fn spawn_provider_turn_inner(
    store: Arc<ServerStore>,
    sess: Session,
    run_id: String,
    prompt: String,
    skill_selection: Option<crate::provider_shared::ProviderCommandRecord>,
    program_override: Option<String>,
    retry_waits_override: Option<Vec<std::time::Duration>>,
    mut goal_start: Option<CodexGoalStart>,
) {
    let session_id = sess.id.clone();
    let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
    let run_completion = store.register_active_run_with_completion(&session_id, &run_id, cancel_tx);

    tokio::spawn(async move {
        let _run_completion = run_completion;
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
                    event_type: "assistant_text".into(),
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

        // Resolve working directory via process_guard (emitting `cwd_fallback` if missing).
        let default_cwd = store.default_cwd();
        let (effective_cwd, _used_fallback) = resolve_session_cwd(
            &store,
            &session_id,
            &run_id,
            sess.cwd.as_deref(),
            &default_cwd,
        )
        .unwrap_or_else(|_| (resolved_cwd(&sess), false));

        // Capture pre-turn git baseline off Tokio workers when session cwd is a git repo.
        // Race against `cancel_rx` so Stop / Clear & stop interrupts startup immediately instead
        // of waiting on slow NFS git snapshots.
        let git_baseline = {
            let st_b = store.clone();
            let sid_b = session_id.clone();
            let rid_b = run_id.clone();
            let cwd_b = effective_cwd.clone();
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let cancel_flag_bg = Arc::clone(&cancel_flag);
            let mut baseline_task = tokio::task::spawn_blocking(move || {
                capture_turn_git_baseline_cancellable(
                    &st_b,
                    &sid_b,
                    &rid_b,
                    &cwd_b,
                    Some(cancel_flag_bg.as_ref()),
                )
            });
            tokio::select! {
                biased;
                _ = &mut cancel_rx => {
                    cancel_flag.store(true, Ordering::Release);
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
                    store.finish_active_run(&session_id, &run_id);
                    return;
                }
                res = &mut baseline_task => res.ok().flatten(),
            }
        };

        // Provision session canvas dir & mint per-run loopback provider authority lease
        // (mode-0600 AGENTSDOCK_PROVIDER_AUTHORITY_FILE, auto-revoked on turn drop).
        let canvas_dir = crate::canvas_api::provision_session_canvas_dir(store.state_dir(), &session_id).ok();
        let (agent_cli_env, _authority_lease) = {
            let mut scopes = vec![
                crate::agent_authority::AgentScope::Chats,
                crate::agent_authority::AgentScope::Publish,
                crate::agent_authority::AgentScope::Artifacts,
                crate::agent_authority::AgentScope::Emergency,
                crate::agent_authority::AgentScope::Mail,
                crate::agent_authority::AgentScope::Team,
            ];
            let jobs_access = sess
                .extra
                .get("provider_jobs_access")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if jobs_access != Some("blocked") {
                scopes.push(crate::agent_authority::AgentScope::Jobs);
            }
            let server_origin = store.http_origin();
            let mut mint_req = crate::agent_authority::MintCapabilityRequest::new(
                &session_id,
                &run_id,
                scopes.iter().copied(),
            );
            mint_req.purpose = store
                .run_purpose(&session_id, &run_id)
                .or_else(|| {
                    sess.extra
                        .get("turn_purpose")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string)
                });
            mint_req.provider_jobs_access = jobs_access.map(ToString::to_string);
            mint_req.server_origin = Some(server_origin.clone());
            for chip in store.run_chat_references(&session_id, &run_id) {
                if let Some(rid) = chip.target_route_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    mint_req.mentioned_targets.insert(rid.to_string());
                }
                let sid = chip.session_id.trim();
                if sid.is_empty() {
                    continue;
                }
                if chip.target_kind.as_deref() == Some("cross_server") {
                    if let Some(srv) = chip
                        .target_server_identity
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        mint_req.mentioned_targets.insert(format!("{srv}/{sid}"));
                    }
                } else {
                    mint_req.mentioned_targets.insert(sid.to_string());
                }
            }
            let (run_exchange_id, run_response_route_id) = store.run_exchange_context(&session_id, &run_id);
            mint_req.exchange_id = run_exchange_id.clone();
            mint_req.response_route_id = run_response_route_id.clone();
            let helper_root = std::env::var_os("AGENTSDOCK_SERVER_ROOT")
                .map(PathBuf::from)
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| store.state_dir().to_path_buf());
            match crate::agent_authority::registry_for_store(&store).mint_for_run(&store, mint_req) {
                Ok((minted, lease)) => {
                    let mut env_map = crate::agent_authority::build_agent_cli_env(
                        &session_id,
                        &server_origin,
                        &minted.authority_file,
                        &helper_root,
                        &scopes,
                    );
                    if let Some(ref eid) = run_exchange_id {
                        env_map.insert("AGENTSDOCK_EXCHANGE_ID".into(), eid.clone());
                        env_map.insert("AGENTSDOCK_CROSS_CHAT_RESPONSE_EXCHANGE_ID".into(), eid.clone());
                    }
                    if let Some(ref rid) = run_response_route_id {
                        env_map.insert("AGENTSDOCK_CROSS_CHAT_RESPONSE_ROUTE_ID".into(), rid.clone());
                    }
                    (env_map, Some(lease))
                }
                Err(_) => (BTreeMap::new(), None),
            }
        };

        if backend == Backend::Gemini && program_override.is_none() {
            let mut gemini_env = agent_cli_env;
            if let Some(ref cdir) = canvas_dir {
                gemini_env.insert(
                    "AGENTSDOCK_CANVAS_DIR".into(),
                    cdir.to_string_lossy().to_string(),
                );
            }
            let mut mcp_servers = Vec::new();
            let mut extra_secrets = Vec::new();
            let _provider_mcp_broker = if gemini_env.contains_key("AGENTSDOCK_PROVIDER_AUTHORITY_FILE") {
                match crate::provider_mcp::ProviderToolBroker::start(
                    store.clone(),
                    session_id.clone(),
                    run_id.clone(),
                    gemini_env.clone(),
                )
                .await
                {
                    Ok(broker) => {
                        mcp_servers.push(crate::provider_mcp::build_native_provider_mcp_server(
                            broker.port(),
                            broker.secret(),
                        ));
                        extra_secrets.push(broker.secret().to_string());
                        Some(broker)
                    }
                    Err(e) => {
                        tracing::warn!(%session_id, %run_id, error = %e, "Could not start Gemini ProviderToolBroker");
                        None
                    }
                }
            } else {
                None
            };
            let mcp_ref = (!mcp_servers.is_empty()).then(|| {
                format!(
                    "the run-bound MCP server `{}` and its `run` tool",
                    crate::provider_mcp::PROVIDER_MCP_SERVER_NAME
                )
            });
            let provider_instructions = crate::session_titles::build_provider_instructions(
                Backend::Gemini,
                store.state_dir(),
                &session_id,
                mcp_ref.as_deref(),
                gemini_env.contains_key("AGENTSDOCK_HELPER_BIN"),
                sess.system_prompt.as_deref(),
            );
            let instruction_hash = crate::session_titles::provider_instruction_hash(
                Backend::Gemini,
                &provider_instructions,
            );
            let runtime_context = mcp_ref.as_ref().map(|r| {
                format!("Use {r} for authorized AgentsDock actions.")
            });
            crate::gemini_acp::run_gemini_acp_turn(
                store.clone(),
                sess,
                run_id.clone(),
                prompt,
                cancel_rx,
                Some(crate::gemini_acp::GeminiRunOverrides {
                    mcp_servers,
                    extra_secrets,
                    extra_env: gemini_env,
                    runtime_context,
                    provider_instructions: Some(provider_instructions),
                    instruction_hash: Some(instruction_hash),
                    state_dir: Some(store.state_dir().to_path_buf()),
                    ..Default::default()
                }),
            )
            .await;
            if let Some(base) = git_baseline {
                let st_d = store.clone();
                let sid_d = session_id.clone();
                let rid_d = run_id.clone();
                let cwd_d = effective_cwd.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    record_turn_code_diff(&st_d, &sid_d, &rid_d, Backend::Gemini, &cwd_d, &base, &[])
                })
                .await;
            }
            {
                let sd = store.state_dir().to_path_buf();
                let sid_c = session_id.clone();
                let rid_c = run_id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = crate::canvas_api::snapshot_session_canvases(&sd, &sid_c, &rid_c);
                })
                .await;
            }
            return;
        }

        if backend == Backend::Claude && program_override.is_none() {
            if let Err(reason) = ensure_claude_oauth_token() {
                record_runtime_failure("claude", &reason, false, Some(true));
                let _ = store.append_event(
                    &session_id,
                    Event {
                        event_type: "error".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(Backend::Claude),
                        message: Some(reason),
                        ..Default::default()
                    },
                    4096,
                );
                let _ = store.append_event(
                    &session_id,
                    Event {
                        event_type: "turn_finished".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(Backend::Claude),
                        is_error: Some(true),
                        exit_code: Some(1),
                        ..Default::default()
                    },
                    4096,
                );
                store.finish_active_run(&session_id, &run_id);
                return;
            }
        }

        if backend == Backend::Codex && program_override.is_none() && codex_app_server_enabled() {
            let native_goal = goal_start.is_some();
            match run_codex_app_server_turn(&store, &sess, &run_id, &prompt, &effective_cwd, &agent_cli_env, skill_selection.as_ref(), &mut cancel_rx, &mut goal_start).await {
                Ok(()) => {
                    if let Some(base) = git_baseline {
                        let st_d = store.clone();
                        let sid_d = session_id.clone();
                        let rid_d = run_id.clone();
                        let cwd_d = effective_cwd.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            record_turn_code_diff(&st_d, &sid_d, &rid_d, Backend::Codex, &cwd_d, &base, &[])
                        })
                        .await;
                    }
                    {
                        let sd = store.state_dir().to_path_buf();
                        let sid_c = session_id.clone();
                        let rid_c = run_id.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = crate::canvas_api::snapshot_session_canvases(&sd, &sid_c, &rid_c);
                        })
                        .await;
                    }
                    store.finish_active_run(&session_id, &run_id);
                    return;
                }
                Err(err) if native_goal || sess.codex_provider.as_deref() == Some("custom") || crate::hub_provider_auth::hub_provider_install().is_some() => {
                    if let Some(start) = goal_start {
                        let _ = start.ack.send(Err(err.to_string()));
                    }
                    // codex exec cannot preserve the chosen endpoint, native goals or a Hub login.
                    let msg = err.to_string();
                    if sess.codex_provider.as_deref() != Some("custom") {
                        record_runtime_failure("codex", &msg, false, None);
                    }
                    let _ = store.append_event(
                        &session_id,
                        Event {
                            event_type: "error".into(),
                            run_id: Some(run_id.clone()),
                            backend: Some(Backend::Codex),
                            message: Some(msg),
                            ..Default::default()
                        },
                        4096,
                    );
                    let _ = store.append_event(
                        &session_id,
                        Event {
                            event_type: "turn_finished".into(),
                            run_id: Some(run_id.clone()),
                            backend: Some(Backend::Codex),
                            is_error: Some(true),
                            exit_code: Some(1),
                            ..Default::default()
                        },
                        4096,
                    );
                    store.finish_active_run(&session_id, &run_id);
                    return;
                }
                Err(_) => {}
            }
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

        let ledger = ProviderChildrenLedger::new(store.state_dir());
        let mut current_sess = sess;
        let mut current_prompt = prompt;
        let mut consecutive_retries: usize = 0;
        let mut emitted_assistant = false;
        let mut last_result_text: Option<String> = None;
        let mut had_error = false;
        let mut stopped = false;
        let mut final_stderr = String::new();
        let mut final_exit_ok = false;
        let mut final_exit_code: Option<i32> = None;
        let mut provider_turn_finished_emitted = false;
        let mut cursor_recovery = CursorRecoveryController::default();
        let mut cursor_single_turn = false;
        let mut cursor_startup_retries: usize = 0;
        let mut cursor_injected_hash: Option<String> = None;
        let mut codex_rollover_attempted = false;
        let mut opencode_resume_quarantined = false;

        // Provision a per-run ProviderToolBroker for Claude (`--mcp-config`) and Cursor (`--plugin-dir`)
        // so both providers can invoke `chats`, `jobs`, `publish`, etc. via run-bound MCP even when
        // shell execution is restricted.
        let (_claude_mcp_broker, claude_mcp_cfg_file) = if backend == Backend::Claude
            && program_override.is_none()
            && agent_cli_env.contains_key("AGENTSDOCK_PROVIDER_AUTHORITY_FILE")
        {
            match crate::provider_mcp::ProviderToolBroker::start(
                store.clone(),
                session_id.clone(),
                run_id.clone(),
                agent_cli_env.clone(),
            )
            .await
            {
                Ok(broker) => match crate::provider_mcp::write_claude_provider_mcp_config(
                    broker.port(),
                    broker.secret(),
                ) {
                    Ok(cfg_file) => (Some(broker), Some(cfg_file)),
                    Err(e) => {
                        tracing::warn!(%session_id, %run_id, error = %e, "Could not write Claude MCP config");
                        (None, None)
                    }
                },
                Err(e) => {
                    tracing::warn!(%session_id, %run_id, error = %e, "Could not start Claude ProviderToolBroker");
                    (None, None)
                }
            }
        } else {
            (None, None)
        };
        let cursor_mcp_broker = if backend == Backend::Cursor
            && program_override.is_none()
            && agent_cli_env.contains_key("AGENTSDOCK_PROVIDER_AUTHORITY_FILE")
        {
            match crate::provider_mcp::ProviderToolBroker::start(
                store.clone(),
                session_id.clone(),
                run_id.clone(),
                agent_cli_env.clone(),
            )
            .await
            {
                Ok(broker) => Some(broker),
                Err(e) => {
                    tracing::warn!(%session_id, %run_id, error = %e, "Could not start Cursor ProviderToolBroker");
                    None
                }
            }
        } else {
            None
        };

        loop {
            let mut spec = match build_provider_command_with_cwd(
                &current_sess,
                &current_prompt,
                program_override.as_deref(),
                effective_cwd.clone(),
                cursor_single_turn,
            ) {
                Ok(s) => s,
                Err(e) => {
                    record_runtime_failure(backend.as_str(), &e.to_string(), true, None);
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
            if program_override.is_none() {
                if backend == Backend::Claude {
                    let mcp_tool_name = format!(
                        "mcp__{}__run",
                        crate::provider_mcp::PROVIDER_MCP_SERVER_NAME
                    );
                    let mcp_ref = claude_mcp_cfg_file
                        .as_ref()
                        .map(|_| format!("`{mcp_tool_name}`"));
                    let merged = crate::session_titles::build_provider_instructions(
                        Backend::Claude,
                        store.state_dir(),
                        &session_id,
                        mcp_ref.as_deref(),
                        agent_cli_env.contains_key("AGENTSDOCK_HELPER_BIN"),
                        current_sess.system_prompt.as_deref(),
                    );
                    if let Some(pos) = spec.args.iter().position(|a| a == "--append-system-prompt") {
                        if pos + 1 < spec.args.len() {
                            spec.args[pos + 1] = merged;
                        }
                    } else {
                        spec.args.extend(["--append-system-prompt".into(), merged]);
                    }
                    if let Some(ref cdir) = canvas_dir {
                        spec.args.extend(["--add-dir".into(), cdir.to_string_lossy().into_owned()]);
                    }
                    if let Some(ref cfg_file) = claude_mcp_cfg_file {
                        spec.args.extend([
                            "--mcp-config".into(),
                            cfg_file.path().to_string_lossy().into_owned(),
                            "--allowedTools".into(),
                            mcp_tool_name,
                        ]);
                    }
                    // Enable bidirectional stream-json control channel so AskUserQuestion pauses
                    // for user answers in desktop/mobile UI instead of auto-failing in print mode.
                    spec.args.extend([
                        "--input-format".into(),
                        "stream-json".into(),
                        "--permission-prompt-tool".into(),
                        "stdio".into(),
                    ]);
                } else if backend == Backend::Codex {
                    // `codex exec` fallback path: inject Canvas + AgentsDock + per-chat developer instructions.
                    let codex_dev = crate::session_titles::build_provider_instructions(
                        Backend::Codex,
                        store.state_dir(),
                        &session_id,
                        None,
                        agent_cli_env.contains_key("AGENTSDOCK_HELPER_BIN"),
                        current_sess.system_prompt.as_deref(),
                    );
                    if let Ok(encoded) = serde_json::to_string(&codex_dev) {
                        let insert_at = spec.args.len().saturating_sub(1);
                        spec.args.insert(insert_at, "-c".into());
                        spec.args.insert(insert_at + 1, format!("developer_instructions={encoded}"));
                    }
                }
            }

            let mut _cursor_profile_guard: Option<crate::provider_mcp::CursorRuntimeProfile> = None;
            let mut cursor_env_prepared: Option<BTreeMap<String, String>> = None;
            if backend == Backend::Cursor {
                let mut cursor_env = build_cursor_subprocess_env(std::env::vars(), store.state_dir());
                if program_override.is_none() {
                    if let Some(install) = crate::hub_provider_auth::hub_provider_install() {
                        let hub_res = tokio::task::spawn_blocking(move || {
                            crate::hub_provider_auth::apply_cursor_hub_env(&install, &mut cursor_env)
                                .map(|()| cursor_env)
                        })
                        .await;
                        match hub_res {
                            Ok(Ok(updated)) => cursor_env = updated,
                            Ok(Err(e)) => {
                                let msg = e.to_string();
                                record_runtime_failure("cursor", &msg, false, None);
                                let _ = store.append_event(
                                    &session_id,
                                    Event {
                                        event_type: "error".into(),
                                        run_id: Some(run_id.clone()),
                                        backend: Some(Backend::Cursor),
                                        message: Some(msg),
                                        ..Default::default()
                                    },
                                    4096,
                                );
                                had_error = true;
                                break;
                            }
                            Err(_) => {
                                let msg = crate::hub_provider_auth::FAILURE.to_string();
                                record_runtime_failure("cursor", &msg, false, None);
                                let _ = store.append_event(
                                    &session_id,
                                    Event {
                                        event_type: "error".into(),
                                        run_id: Some(run_id.clone()),
                                        backend: Some(Backend::Cursor),
                                        message: Some(msg),
                                        ..Default::default()
                                    },
                                    4096,
                                );
                                had_error = true;
                                break;
                            }
                        }
                    }
                    let mut cursor_mcp_active = false;
                    if let Some(ref broker) = cursor_mcp_broker {
                        let env_for_profile = cursor_env.clone();
                        let cwd_for_profile = spec.cwd.clone();
                        let port = broker.port();
                        let secret = broker.secret().to_string();
                        match tokio::task::spawn_blocking(move || {
                            crate::provider_mcp::CursorRuntimeProfile::prepare(
                                &env_for_profile,
                                &cwd_for_profile,
                                port,
                                &secret,
                            )
                        })
                        .await
                        {
                            Ok(Ok(profile)) => {
                                cursor_env.insert(
                                    "CURSOR_CONFIG_DIR".into(),
                                    profile.config_dir().to_string_lossy().into_owned(),
                                );
                                spec.args.extend(profile.extra_args());
                                _cursor_profile_guard = Some(profile);
                                cursor_mcp_active = true;
                            }
                            Ok(Err(e)) => {
                                tracing::warn!(%session_id, %run_id, error = %e, "Could not prepare CursorRuntimeProfile");
                            }
                            Err(e) => {
                                tracing::warn!(%session_id, %run_id, error = %e, "CursorRuntimeProfile task failed");
                            }
                        }
                    }
                    if let Some(ref cdir) = canvas_dir {
                        spec.args.extend(["--add-dir".into(), cdir.to_string_lossy().into_owned()]);
                    }
                    let mcp_ref = cursor_mcp_active.then(|| {
                        format!(
                            "the run-bound MCP server `{}` and its `run` tool",
                            crate::provider_mcp::CURSOR_MCP_NAME
                        )
                    });
                    let cursor_instructions = crate::session_titles::build_provider_instructions(
                        Backend::Cursor,
                        store.state_dir(),
                        &session_id,
                        mcp_ref.as_deref(),
                        agent_cli_env.contains_key("AGENTSDOCK_HELPER_BIN"),
                        current_sess.system_prompt.as_deref(),
                    );
                    let inst_hash = crate::session_titles::provider_instruction_hash(
                        Backend::Cursor,
                        &cursor_instructions,
                    );
                    let needs_inject = existing_resume_id(&current_sess).is_none()
                        || current_sess
                            .extra
                            .get("cursor_instruction_hash")
                            .and_then(|v| v.as_str())
                            != Some(inst_hash.as_str());
                    if needs_inject {
                        // Prepend stable policy + Canvas + MCP instructions to Cursor's stdin payload on
                        // the first turn or after instructions change; the saved timeline bubble stays user text.
                        if let Some(body) = spec.stdin_prompt.take() {
                            spec.stdin_prompt = Some(format!(
                                "[AgentsDock provider instructions]\n{cursor_instructions}\n[End AgentsDock provider instructions]\n\n{body}"
                            ));
                        }
                        cursor_injected_hash = Some(inst_hash);
                    }
                }
                cursor_env_prepared = Some(cursor_env);
            }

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
            configure_process_group(&mut cmd);
            match backend {
                Backend::Cursor => {
                    cmd.env_clear();
                    if let Some(cursor_env) = cursor_env_prepared {
                        cmd.envs(cursor_env);
                    }
                }
                Backend::OpenCode => {
                    let perm_mode = resolve_permission_mode(&current_sess);
                    cmd.env_clear();
                    if let Ok(env_map) = build_opencode_subprocess_env(std::env::vars(), perm_mode, &[], false, None) {
                        cmd.envs(env_map);
                    } else {
                        scrub_subprocess_env(&mut cmd);
                    }
                }
                _ => {
                    scrub_subprocess_env(&mut cmd);
                }
            }
            if let Some(ref cdir) = canvas_dir {
                cmd.env("AGENTSDOCK_CANVAS_DIR", cdir);
            }
            for (k, v) in &agent_cli_env {
                cmd.env(k, v);
            }
            for (k, v) in &spec.env_overrides {
                cmd.env(k, v);
            }

            // Capture Cursor's pre-turn root blob BEFORE spawning `cursor-agent` so the
            // subprocess cannot race and mutate `store.db` before our rewind anchor is recorded.
            let pre_spawn_cursor_root_blob = if backend == Backend::Cursor {
                match existing_resume_id(&current_sess) {
                    Some(ref cur_id) => {
                        let source_cwd = current_sess
                            .extra
                            .get("cursor_session_cwd")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        crate::cursor_runner::cursor_config_root().and_then(|root| {
                            crate::cursor_runner::cursor_latest_root_blob_id(
                                &root,
                                &spec.cwd.to_string_lossy(),
                                cur_id,
                                source_cwd,
                            )
                        })
                    }
                    None => Some(String::new()),
                }
            } else {
                None
            };

            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    let msg = format!("Failed to spawn {}: {}", spec.program, e);
                    record_runtime_failure(backend.as_str(), &msg, true, None);
                    let _ = store.append_event(
                        &session_id,
                        Event {
                            event_type: "error".into(),
                            run_id: Some(run_id.clone()),
                            backend: Some(backend),
                            message: Some(msg),
                            ..Default::default()
                        },
                        4096,
                    );
                    had_error = true;
                    break;
                }
            };
            let child_pid = child.id().unwrap_or(0);
            if child_pid > 0 {
                let _ = ledger.register(child_pid, child_pid, backend.as_str());
                if backend == Backend::Claude {
                    let _ = store.append_event(
                        &session_id,
                        ClaudeStreamNormalizer::process_started_event(&session_id, &run_id, child_pid, "cli"),
                        4096,
                    );
                } else if backend == Backend::Cursor {
                    let mut ps = Event {
                        session_id: session_id.clone(),
                        event_type: "process_started".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(Backend::Cursor),
                        ..Default::default()
                    };
                    ps.extra.insert("pid".into(), serde_json::json!(child_pid));
                    ps.extra.insert("cwd".into(), serde_json::json!(spec.cwd.to_string_lossy()));
                    if let Some(rb) = pre_spawn_cursor_root_blob {
                        ps.extra.insert("cursor_root_blob_id".into(), serde_json::json!(rb));
                    }
                    let _ = store.append_event(&session_id, ps, 4096);
                }
            }

            let claude_interactive_stdio = backend == Backend::Claude && program_override.is_none();
            let (claude_stdin_tx, stdin_task) = if claude_interactive_stdio {
                let prompt_body = spec.stdin_prompt.take().unwrap_or_default();
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
                let init_frame = serde_json::json!({
                    "type": "control_request",
                    "request_id": format!("init_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
                    "request": { "subtype": "initialize" },
                });
                let user_frame = serde_json::json!({
                    "type": "user",
                    "message": { "role": "user", "content": prompt_body },
                });
                let _ = tx.send(format!("{init_frame}\n"));
                let _ = tx.send(format!("{user_frame}\n"));
                let task = child.stdin.take().map(|mut stdin| {
                    tokio::spawn(async move {
                        use tokio::io::AsyncWriteExt;
                        while let Some(line) = rx.recv().await {
                            if let Err(e) = stdin.write_all(line.as_bytes()).await {
                                return Err(e);
                            }
                            if let Err(e) = stdin.flush().await {
                                return Err(e);
                            }
                        }
                        Ok(())
                    })
                });
                (Some(tx), task)
            } else {
                // Write stdin concurrently with stdout/stderr readers (prevents >64 KiB pipe deadlocks).
                let task = spec.stdin_prompt.and_then(|prompt_body| {
                    child.stdin.take().map(|stdin| {
                        let mut payload = prompt_body.into_bytes();
                        payload.push(b'\n');
                        write_stdin_async(stdin, payload)
                    })
                });
                (None, task)
            };

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            let stderr_task = tokio::spawn(async move {
                match stderr {
                    Some(se) => drain_stderr_tail(se, DEFAULT_STDERR_TAIL_BYTES)
                        .await
                        .map(|r| r.to_string_lossy())
                        .unwrap_or_default(),
                    None => String::new(),
                }
            });

            let mut attempt_tool_finished = false;
            let mut attempt_text_acc = String::new();
            let mut attempt_stdout_acc = String::new();
            let mut attempt_error_text: Option<String> = None;
            let mut attempt_had_error = false;
            let mut timed_out = false;
            let mut cursor_startup_timed_out = false;
            let mut abort_cursor_stream = false;
            let mut cursor_retriable_err: Option<&'static str> = None;
            let mut cursor_raw_diag_emitted = false;
            let mut idle_killed = false;
            let mut stream_ceiling_hit = false;
            let mut claude_norm = ClaudeStreamNormalizer::default();
            let mut claude_interruption = ClaudeInterruptionTracker::default();
            let mut cursor_norm = CursorStreamNormalizer::default();
            // The normalizers retain this ID across every delta. A repeat write also
            // invalidates the full session list and broadcasts an unchanged summary.
            let mut persisted_id: Option<String> = None;
            let mut record_session_id = |id: &str| {
                if persisted_id.as_deref() != Some(id)
                    && store.record_provider_session_id(&session_id, backend, id).is_ok()
                {
                    persisted_id = Some(id.to_owned());
                }
            };
            let mut opencode_usage = OpenCodeUsage::default();
            let cursor_startup_secs = std::env::var("CURSOR_STARTUP_TIMEOUT_SECONDS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(|s| s.max(10))
                .unwrap_or(CURSOR_DEFAULT_STARTUP_TIMEOUT_SECONDS);
            let cursor_idle_secs = std::env::var("CURSOR_IDLE_TIMEOUT_SECONDS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(|s| s.max(30))
                .unwrap_or(CURSOR_DEFAULT_IDLE_TIMEOUT_SECONDS);
            let cursor_warn_secs = (cursor_idle_secs / 2).min(CURSOR_DEFAULT_IDLE_WARN_SECONDS).max(15);
            let cursor_startup_deadline = (backend == Backend::Cursor)
                .then(|| tokio::time::Instant::now() + std::time::Duration::from_secs(cursor_startup_secs));
            let mut watchdog = if backend == Backend::Cursor {
                IdleWatchdog::new(cursor_warn_secs, cursor_idle_secs)
            } else {
                IdleWatchdog::new(IDLE_WARN_SECONDS, IDLE_KILL_SECONDS)
            };
            let mut idle_tick = tokio::time::interval(std::time::Duration::from_secs(10));

            if let Some(so) = stdout {
                let mut reader = BufReader::new(so);
                loop {
                    let remaining = deadline
                        .map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
                    if matches!(remaining, Some(r) if r.is_zero()) {
                        timed_out = true;
                        if child_pid > 0 {
                            let _ = terminate_process_tree(child_pid, 500).await;
                        } else {
                            let _ = child.kill().await;
                        }
                        break;
                    }
                    tokio::select! {
                        biased;
                        _ = &mut cancel_rx => {
                            stopped = true;
                            if child_pid > 0 {
                                let _ = terminate_process_tree(child_pid, 500).await;
                            } else {
                                let _ = child.kill().await;
                            }
                            break;
                        }
                        _ = async {
                            match remaining {
                                Some(dur) => tokio::time::sleep(dur).await,
                                None => std::future::pending::<()>().await,
                            }
                        } => {
                            timed_out = true;
                            if child_pid > 0 {
                                let _ = terminate_process_tree(child_pid, 500).await;
                            } else {
                                let _ = child.kill().await;
                            }
                            break;
                        }
                        _ = idle_tick.tick() => {
                            if backend == Backend::Cursor && !cursor_norm.provider_started {
                                if cursor_startup_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                                    cursor_startup_timed_out = true;
                                    if child_pid > 0 {
                                        let _ = terminate_process_tree(child_pid, 500).await;
                                    } else {
                                        let _ = child.kill().await;
                                    }
                                    break;
                                }
                            }
                            if store.provider_interactions.pending_count_for_session(&session_id) > 0 {
                                watchdog.record_activity(std::time::Instant::now());
                                continue;
                            }
                            if backend == Backend::Cursor && cursor_norm.has_open_work() {
                                watchdog.record_activity(std::time::Instant::now());
                                continue;
                            }
                            match watchdog.poll(std::time::Instant::now()) {
                                IdleAction::Active => {}
                                IdleAction::Warn { idle_seconds } => {
                                    let _ = IdleWatchdog::emit_idle_warning(&store, &session_id, &run_id, backend, idle_seconds);
                                }
                                IdleAction::Kill { idle_seconds } => {
                                    idle_killed = true;
                                    if child_pid > 0 {
                                        let _ = terminate_process_tree(child_pid, 500).await;
                                    } else {
                                        let _ = child.kill().await;
                                    }
                                    if backend != Backend::Cursor {
                                        let _ = store.append_event(&session_id, Event {
                                            event_type: "error".into(),
                                            run_id: Some(run_id.clone()),
                                            backend: Some(backend),
                                            message: Some(format!("Provider turn killed after {idle_seconds}s idle")),
                                            ..Default::default()
                                        }, 4096);
                                        had_error = true;
                                    }
                                    break;
                                }
                            }
                        }
                        next = read_unbounded_line(&mut reader, DEFAULT_MAX_STREAM_LINE_BYTES) => {
                            match next {
                                Ok(StreamLineOutcome::Eof) | Err(_) => break,
                                Ok(StreamLineOutcome::Oversized { bytes_discarded }) => {
                                    watchdog.record_activity(std::time::Instant::now());
                                    stream_ceiling_hit = true;
                                    let _ = store.append_event(&session_id, Event {
                                        event_type: "reasoning_summary".into(),
                                        run_id: Some(run_id.clone()),
                                        backend: Some(backend),
                                        text: Some(format!("Skipped oversized provider stream frame ({bytes_discarded} bytes).")),
                                        ..Default::default()
                                    }, 4096);
                                    continue;
                                }
                                Ok(StreamLineOutcome::Line(raw_bytes)) => {
                                    let line = String::from_utf8_lossy(&raw_bytes);
                                    if attempt_stdout_acc.len() < 8192 {
                                        if !attempt_stdout_acc.is_empty() { attempt_stdout_acc.push('\n'); }
                                        let prefix_end = line.floor_char_boundary(line.len().min(512));
                                        attempt_stdout_acc.push_str(&line[..prefix_end]);
                                    }
                                    let mut saw_terminal_result = false;
                                    let mut record_watchdog = true;
                                    let mut batch_events: Vec<Event> = Vec::new();
                                    match backend {
                                        Backend::Claude => {
                                            let parsed_json = serde_json::from_str::<serde_json::Value>(line.trim()).ok();
                                            if let Some(ref v) = parsed_json {
                                                if v.get("type").and_then(|t| t.as_str()) == Some("control_request") {
                                                    let req_id = v.get("request_id").and_then(|s| s.as_str()).unwrap_or("").to_string();
                                                    let subtype = v.pointer("/request/subtype").and_then(|s| s.as_str()).unwrap_or("");
                                                    if subtype == "can_use_tool" && !req_id.is_empty() {
                                                        let tool_name = v.pointer("/request/tool_name").and_then(|s| s.as_str()).unwrap_or("").to_string();
                                                        let tool_input = v.pointer("/request/input").cloned().unwrap_or_else(|| serde_json::json!({}));
                                                        let tool_use_id = v.pointer("/request/tool_use_id").and_then(|s| s.as_str()).map(ToString::to_string);
                                                        if tool_name == "AskUserQuestion" {
                                                            let q_params = crate::claude_runner::claude_question_params(&tool_input);
                                                            let (public, rx) = store.provider_interactions.register_with_prefix(
                                                                "claudereq",
                                                                session_id.clone(),
                                                                claude_norm.provider_session_id.clone(),
                                                                Some(run_id.clone()),
                                                                tool_use_id,
                                                                Some(600_000),
                                                                "item/tool/requestUserInput".into(),
                                                                q_params.clone(),
                                                            );
                                                            let iid = public.interaction_id.clone();
                                                            store.emit_provider_interaction_requested(&session_id, Backend::Claude, &public);
                                                            if let Some(tx_stdin) = claude_stdin_tx.clone() {
                                                                let st_wait = store.clone();
                                                                let sid_wait = session_id.clone();
                                                                let rid_wait = run_id.clone();
                                                                tokio::spawn(async move {
                                                                    let reply = match tokio::time::timeout(std::time::Duration::from_secs(600), rx).await {
                                                                        Ok(Ok(user_resp)) => crate::claude_runner::build_claude_ask_user_control_response(
                                                                            &req_id,
                                                                            &tool_input,
                                                                            &q_params,
                                                                            &user_resp,
                                                                        ),
                                                                        _ => {
                                                                            if st_wait.provider_interactions.mark_expired(&sid_wait, &iid) {
                                                                                st_wait.emit_provider_interaction_resolved(
                                                                                    &sid_wait,
                                                                                    Backend::Claude,
                                                                                    &iid,
                                                                                    Some(rid_wait),
                                                                                    "dismissed",
                                                                                );
                                                                            }
                                                                            crate::claude_runner::build_claude_deny_control_response(
                                                                                &req_id,
                                                                                "The user skipped this question.",
                                                                                false,
                                                                            )
                                                                        }
                                                                    };
                                                                    let _ = tx_stdin.send(format!("{reply}\n"));
                                                                });
                                                            }
                                                        } else if let Some(ref tx_stdin) = claude_stdin_tx {
                                                            let allow = crate::claude_runner::build_claude_allow_control_response(&req_id, &tool_input);
                                                            let _ = tx_stdin.send(format!("{allow}\n"));
                                                        }
                                                    }
                                                    watchdog.record_activity(std::time::Instant::now());
                                                    continue;
                                                }
                                                if let Some(origin) = claude_interruption.consume(v) {
                                                    let mut ev = Event {
                                                        event_type: "provider_interruption".into(),
                                                        run_id: Some(run_id.clone()),
                                                        backend: Some(Backend::Claude),
                                                        ..Default::default()
                                                    };
                                                    ev.extra.insert("origin".into(), origin);
                                                    batch_events.push(ev);
                                                }
                                            }
                                            let evs = claude_norm.normalize_line(&session_id, &run_id, &line);
                                            if let Some(ref pid) = claude_norm.provider_session_id {
                                                record_session_id(pid);
                                            }
                                            if claude_norm.terminal_result_received {
                                                saw_terminal_result = true;
                                                provider_turn_finished_emitted = true;
                                            }
                                            if !claude_norm.final_text.is_empty() {
                                                last_result_text = Some(claude_norm.final_text.clone());
                                            }
                                            if claude_norm.result_error.is_some() {
                                                attempt_had_error = true;
                                                had_error = true;
                                            }
                                            batch_events.extend(evs);
                                        }
                                        Backend::Cursor => {
                                            match cursor_norm.normalize_line(&session_id, &run_id, &line) {
                                                Ok(evs) => {
                                                    if let Some(ref pid) = cursor_norm.provider_session_id {
                                                        record_session_id(pid);
                                                    }
                                                    if !cursor_norm.final_text.is_empty() {
                                                        last_result_text = Some(cursor_norm.final_text.clone());
                                                    }
                                                    if cursor_norm.result_error.is_some() {
                                                        attempt_had_error = true;
                                                        had_error = true;
                                                    }
                                                    if cursor_norm.terminal_result_received {
                                                        saw_terminal_result = true;
                                                        provider_turn_finished_emitted = true;
                                                    }
                                                    batch_events.extend(evs);
                                                }
                                                Err(parse_err) => {
                                                    record_watchdog = false;
                                                    let trimmed = line.trim();
                                                    if !trimmed.is_empty() {
                                                        if cursor_approval_request_text(trimmed) {
                                                            let msg = "Cursor requested interactive approval, which is not supported by the headless backend.".to_string();
                                                            attempt_error_text = Some(msg.clone());
                                                            attempt_had_error = true;
                                                            had_error = true;
                                                            batch_events.push(Event {
                                                                event_type: "error".into(),
                                                                run_id: Some(run_id.clone()),
                                                                backend: Some(Backend::Cursor),
                                                                message: Some(msg),
                                                                ..Default::default()
                                                            });
                                                            abort_cursor_stream = true;
                                                        } else {
                                                            if let Some(label) = cursor_retriable_stream_error(trimmed) {
                                                                cursor_retriable_err = Some(label);
                                                                attempt_error_text = Some(trimmed.chars().take(320).collect());
                                                            }
                                                            tracing::warn!(
                                                                %session_id, %run_id, error = %parse_err,
                                                                "Unrecognized Cursor stream-json line"
                                                            );
                                                            if !cursor_raw_diag_emitted {
                                                                cursor_raw_diag_emitted = true;
                                                                let mut raw_ev = Event {
                                                                    event_type: "raw_event".into(),
                                                                    run_id: Some(run_id.clone()),
                                                                    backend: Some(Backend::Cursor),
                                                                    ..Default::default()
                                                                };
                                                                raw_ev.extra.insert(
                                                                    "diagnostic".into(),
                                                                    serde_json::json!(parse_err.to_string()),
                                                                );
                                                                batch_events.push(raw_ev);
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        Backend::OpenCode => {
                                            if let Ok(Some(parsed)) = normalize_opencode_stream_event(&session_id, &run_id, &line) {
                                                if let Some(pid) = parsed.provider_session_id {
                                                    record_session_id(&pid);
                                                }
                                                if let Some(u) = parsed.step_usage {
                                                    opencode_usage = merge_opencode_usage(&opencode_usage, &u);
                                                }
                                                if let Some(ev) = parsed.event {
                                                    if ev.event_type == "error" {
                                                        attempt_had_error = true;
                                                        had_error = true;
                                                    }
                                                    if ev.event_type == "assistant_text" {
                                                        if let Some(ref t) = ev.text {
                                                            last_result_text = Some(t.clone());
                                                        }
                                                    }
                                                    batch_events.push(ev);
                                                }
                                            }
                                        }
                                        _ => {
                                            if let Some(parsed) = parse_provider_ndjson_line(backend, &run_id, &line) {
                                                if parsed.has_subagent_work {
                                                    store.note_subagent_work(&session_id, &run_id);
                                                }
                                                if let Some(pid) = parsed.provider_session_id {
                                                    record_session_id(&pid);
                                                }
                                                if parsed.is_error {
                                                    attempt_had_error = true;
                                                    had_error = true;
                                                }
                                                saw_terminal_result = parsed.is_terminal_result;
                                                if let Some(rt) = parsed.final_result_text {
                                                    if backend == Backend::Gemini {
                                                        if !attempt_text_acc.is_empty() {
                                                            attempt_text_acc.push('\n');
                                                        }
                                                        attempt_text_acc.push_str(&rt);
                                                    }
                                                    last_result_text = Some(rt);
                                                }
                                                batch_events.extend(parsed.events);
                                            }
                                        }
                                    }
                                    if record_watchdog {
                                        watchdog.record_activity(std::time::Instant::now());
                                    }
                                    for mut ev in batch_events {
                                        if ev.event_type == "assistant_text" || ev.event_type == "assistant_message" {
                                            if let Some(ref t) = ev.text {
                                                if !attempt_text_acc.is_empty()
                                                    && !attempt_text_acc.ends_with('\n')
                                                    && t.trim_start().starts_with('⚠')
                                                {
                                                    attempt_text_acc.push('\n');
                                                }
                                                attempt_text_acc.push_str(t);
                                            }
                                            if backend == Backend::Gemini {
                                                if let Some(ref t) = ev.text {
                                                    let total_lines = t.lines().count();
                                                    let filtered: Vec<&str> = t
                                                        .lines()
                                                        .filter(|line| gemini_transient_error_label(line, true).is_none())
                                                        .collect();
                                                    if filtered.len() != total_lines {
                                                        let joined = filtered.join("\n");
                                                        if joined.trim().is_empty() {
                                                            continue;
                                                        }
                                                        ev.text = Some(joined);
                                                    }
                                                }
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
                                                CAPACITY_TRACKER.note_error_message(&run_id, msg);
                                                attempt_error_text = Some(msg.clone());
                                            }
                                        }
                                        let _ = store.emit_runner_event(&session_id, ev, 4096);
                                    }
                                    if abort_cursor_stream {
                                        if child_pid > 0 {
                                            let _ = terminate_process_tree(child_pid, 500).await;
                                        } else {
                                            let _ = child.kill().await;
                                        }
                                        break;
                                    }
                                    if saw_terminal_result {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }

            store.decline_pending_interactions_for_session(&session_id, backend);
            drop(claude_stdin_tx);
            if let Some(t) = stdin_task {
                t.abort();
            }
            let exit_status = match tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await {
                Ok(Ok(status)) => Some(status),
                _ => {
                    if child_pid > 0 {
                        let _ = terminate_process_tree(child_pid, 300).await;
                    } else {
                        let _ = child.kill().await;
                    }
                    tokio::time::timeout(std::time::Duration::from_secs(2), child.wait())
                        .await
                        .ok()
                        .and_then(Result::ok)
                }
            };
            if child_pid > 0 {
                let _ = ledger.unregister(child_pid);
            }
            let stderr_text = match tokio::time::timeout(std::time::Duration::from_secs(1), stderr_task).await {
                Ok(Ok(s)) => s,
                _ => String::new(),
            };
            let exit_ok = exit_status.map(|s| s.success()).unwrap_or(false);
            final_exit_ok = exit_ok;
            final_exit_code = exit_status.and_then(|s| s.code());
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

            if backend == Backend::Cursor {
                let mut trailing = Vec::new();
                cursor_norm.flush_thinking(&session_id, &run_id, &mut trailing);
                for ev in trailing {
                    let _ = store.emit_runner_event(&session_id, ev, 4096);
                }
            }

            if idle_killed && backend != Backend::Cursor {
                break;
            }

            // Claude silent empty turn detection
            if backend == Backend::Claude {
                if let Some(reason) = claude_norm.detect_silent_empty_turn(&current_prompt, stopped, had_error) {
                    let _ = store.append_event(&session_id, Event {
                        event_type: "error".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(Backend::Claude),
                        message: Some(reason),
                        ..Default::default()
                    }, 4096);
                    had_error = true;
                }
            }

            // Codex exec rollover recovery (active writer lock / corrupt rollout / context overflow)
            if backend == Backend::Codex && !codex_rollover_attempted && (!exit_ok || attempt_had_error) {
                if let Some(reason) = detect_exec_rollover_recovery(&stderr_text, &attempt_stdout_acc) {
                    codex_rollover_attempted = true;
                    let _ = store.patch_session(&session_id, &serde_json::json!({
                        "provider_session_id": serde_json::Value::Null,
                        "codex_thread_id": serde_json::Value::Null,
                    }));
                    if let Ok(Some(refreshed)) = store.get_session(&session_id) {
                        current_sess = refreshed;
                    }
                    current_prompt = build_exec_rollover_prompt(reason, "", &current_prompt);
                    had_error = false;
                    continue;
                }
            }

            // Cursor multi-pass recovery on startup stall, idle stall, retriable HTTP/2 error, or stream ceiling.
            if backend == Backend::Cursor {
                if abort_cursor_stream {
                    break;
                }
                if cursor_startup_timed_out {
                    if cursor_startup_retries < 2 {
                        cursor_startup_retries += 1;
                        let _ = store.emit_runner_event(
                            &session_id,
                            Event {
                                event_type: "reasoning_summary".into(),
                                run_id: Some(run_id.clone()),
                                backend: Some(Backend::Cursor),
                                text: Some(format!(
                                    "Cursor did not initialize within {cursor_startup_secs}s; retrying automatically ({cursor_startup_retries}/2)."
                                )),
                                ..Default::default()
                            },
                            4096,
                        );
                        if let Ok(Some(refreshed)) = store.get_session(&session_id) {
                            current_sess = refreshed;
                        }
                        had_error = false;
                        continue;
                    } else {
                        let msg = format!("Cursor did not initialize within {cursor_startup_secs} seconds.");
                        let _ = store.append_event(
                            &session_id,
                            Event {
                                event_type: "error".into(),
                                run_id: Some(run_id.clone()),
                                backend: Some(Backend::Cursor),
                                message: Some(msg),
                                ..Default::default()
                            },
                            4096,
                        );
                        had_error = true;
                        break;
                    }
                }
                let retriable_label = cursor_retriable_err
                    .or_else(|| (!exit_ok || attempt_had_error).then(|| cursor_retriable_stream_error(&stderr_text)).flatten());
                let recoverable_stall = idle_killed || (retriable_label.is_some() && !provider_turn_finished_emitted);
                let clean = exit_ok && !attempt_had_error && !recoverable_stall;
                let stall_reason = if idle_killed {
                    format!("Cursor produced no output for {cursor_idle_secs} seconds.")
                } else if let Some(lbl) = retriable_label {
                    format!("Cursor interrupted by {lbl}.")
                } else {
                    stderr_text.clone()
                };
                match cursor_recovery.on_pass_outcome(clean, stream_ceiling_hit, timed_out || recoverable_stall, &stall_reason) {
                    CursorRecoveryAction::ContinuePass { prompt: next_p, single_turn, pass } => {
                        let _ = store.emit_runner_event(
                            &session_id,
                            Event {
                                event_type: "reasoning_summary".into(),
                                run_id: Some(run_id.clone()),
                                backend: Some(Backend::Cursor),
                                text: Some(format!(
                                    "{stall_reason} Continuing automatically (pass {pass}/{}).",
                                    cursor_recovery.max_passes
                                )),
                                ..Default::default()
                            },
                            4096,
                        );
                        if let Ok(Some(refreshed)) = store.get_session(&session_id) {
                            current_sess = refreshed;
                        }
                        if existing_resume_id(&current_sess).is_some() {
                            current_prompt = next_p;
                        }
                        cursor_single_turn = single_turn;
                        had_error = false;
                        provider_turn_finished_emitted = false;
                        continue;
                    }
                    CursorRecoveryAction::EscalateCutoff { reason } | CursorRecoveryAction::Fail { reason } if !reason.trim().is_empty() && !had_error => {
                        let _ = store.append_event(&session_id, Event {
                            event_type: "error".into(),
                            run_id: Some(run_id.clone()),
                            backend: Some(Backend::Cursor),
                            message: Some(reason),
                            ..Default::default()
                        }, 4096);
                        had_error = true;
                    }
                    _ => {}
                }
            }

            // OpenCode missing-session quarantine + one clean retry
            if backend == Backend::OpenCode && !opencode_resume_quarantined && !exit_ok {
                if is_opencode_resume_failure(&stderr_text) {
                    if let Some(dead_id) = existing_resume_id(&current_sess) {
                        opencode_resume_quarantined = true;
                        let diag = opencode_stderr_diagnostic(&stderr_text);
                        let _ = quarantine_missing_opencode_session(&store, &session_id, &run_id, &dead_id, &diag);
                        if let Ok(Some(refreshed)) = store.get_session(&session_id) {
                            current_sess = refreshed;
                        }
                        had_error = false;
                        continue;
                    }
                }
            }
            break;
        }

        // Record post-turn git checkpoint & code diff if session cwd is a git repository.
        if let Some(base) = git_baseline {
            let st_d = store.clone();
            let sid_d = session_id.clone();
            let rid_d = run_id.clone();
            let cwd_d = effective_cwd.clone();
            let _ = tokio::task::spawn_blocking(move || {
                record_turn_code_diff(&st_d, &sid_d, &rid_d, backend, &cwd_d, &base, &[])
            })
            .await;
        }
        {
            let sd = store.state_dir().to_path_buf();
            let sid_c = session_id.clone();
            let rid_c = run_id.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = crate::canvas_api::snapshot_session_canvases(&sd, &sid_c, &rid_c);
            })
            .await;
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
                                event_type: "assistant_text".into(),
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
                let diag_msg = if backend == Backend::OpenCode {
                    opencode_stderr_diagnostic(&final_stderr)
                } else {
                    final_stderr.trim().to_string()
                };
                CAPACITY_TRACKER.note_error_message(&run_id, &diag_msg);
                let _ = store.append_event(
                    &session_id,
                    Event {
                        event_type: "error".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(backend),
                        message: Some(diag_msg),
                        ..Default::default()
                    },
                    4096,
                );
                had_error = true;
            }
            if had_error || !final_exit_ok {
                let reason = if !final_stderr.trim().is_empty() {
                    final_stderr.trim().chars().take(240).collect::<String>()
                } else {
                    format!("{:?} turn failed", backend)
                };
                record_runtime_failure(backend.as_str(), &reason, false, None);
            } else {
                record_runtime_success(backend.as_str());
            }
            let reply_for_title = (!had_error && final_exit_ok).then(|| last_result_text.clone()).flatten();
            if !provider_turn_finished_emitted {
                let _ = store.append_event(
                    &session_id,
                    Event {
                        event_type: "turn_finished".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(backend),
                        result_text: last_result_text,
                        exit_code: final_exit_code,
                        is_error: Some(had_error || !final_exit_ok),
                        ..Default::default()
                    },
                    4096,
                );
            }
            if !had_error && final_exit_ok && program_override.is_none() {
                if backend == Backend::Cursor {
                    if let Some(ref hash) = cursor_injected_hash {
                        let _ = store.patch_session(
                            &session_id,
                            &serde_json::json!({ "cursor_instruction_hash": hash }),
                        );
                    }
                }
                let is_internal = turn_has_internal_purpose(&store, &session_id, &run_id);
                crate::session_titles::schedule_post_turn_titling(
                    store.clone(),
                    session_id.clone(),
                    reply_for_title,
                    is_internal,
                );
            }
        }
        let resend_decision = CAPACITY_TRACKER.evaluate_turn_finished(
            &session_id,
            &run_id,
            &ModelCapacityResendContext {
                shutting_down: false,
                has_purpose: false,
                session_busy: false,
                has_queued_turns: !store.list_queued(&session_id).unwrap_or_default().is_empty(),
                has_run_now: false,
                stopped,
                exit_code: final_exit_code,
                backend,
            },
        );
        store.finish_active_run(&session_id, &run_id);
        if let Some(decision) = resend_decision {
            if let Ok(Some(refreshed)) = store.get_session(&session_id) {
                let next_run = format!("run_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
                let _ = store.append_event(&session_id, Event {
                    event_type: "turn_started".into(),
                    run_id: Some(next_run.clone()),
                    backend: Some(backend),
                    prompt: Some(decision.prompt.clone()),
                    provider_generated: true,
                    ..Default::default()
                }, 4096);
                spawn_provider_turn(store, refreshed, next_run, decision.prompt);
            }
        }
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
            (Backend::OpenCode, "opencode_session_id", "-s"),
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
        assert_eq!(claude.events[1].event_type, "assistant_text");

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
        assert!(!codex_m.has_subagent_work);
        let worker = parse_provider_ndjson_line(
            Backend::Codex, "r2",
            r#"{"type":"item.started","item":{"type":"collab_tool_call","tool":"spawn_agent"}}"#,
        ).unwrap();
        assert!(worker.has_subagent_work);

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
        // Default sessions (unset permission_mode) must get full privilege on every provider.
        let c_default = build_provider_command(&Session { backend: Backend::Claude, ..Default::default() }, "hi", Some("/bin/true")).unwrap();
        assert!(c_default.args.iter().any(|a| a == "--dangerously-skip-permissions"));
        assert!(c_default.args.windows(2).any(|w| w == ["--permission-mode", "bypassPermissions"]));

        let cur_default = build_provider_command(&Session { backend: Backend::Cursor, ..Default::default() }, "hi", Some("/bin/true")).unwrap();
        assert!(cur_default.args.iter().any(|a| a == "--trust"));
        assert!(cur_default.args.iter().any(|a| a == "--force"));
        assert!(cur_default.args.iter().any(|a| a == "--approve-mcps"));
        assert!(cur_default.args.windows(2).any(|w| w == ["--sandbox", "disabled"]));

        let gem_default = build_provider_command(&Session { backend: Backend::Gemini, ..Default::default() }, "hi", Some("/bin/true")).unwrap();
        assert!(gem_default.args.iter().any(|a| a == "--dangerously-skip-permissions"));

        let cx_default = build_provider_command(&Session { backend: Backend::Codex, ..Default::default() }, "hi", Some("/bin/true")).unwrap();
        assert!(cx_default.args.iter().any(|a| a == "--dangerously-bypass-approvals-and-sandbox"));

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
            None,
            Some(fake_agy.to_string_lossy().to_string()),
            Some(vec![std::time::Duration::from_millis(15)]),
            None,
        );

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let events = store.load_events_page(&sess.id, 0, None, 50).unwrap();
            if events.iter().any(|e| e.event_type == "turn_finished") {
                assert!(
                    events.iter().any(|e| e.event_type == "assistant_text"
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

    #[test]
    fn all_five_providers_emit_canonical_assistant_text_and_tool_started_finished_with_tool_id_and_tool() {
        let claude_tool = parse_provider_ndjson_line(
            Backend::Claude,
            "r1",
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tu_1","name":"Bash","input":{"cmd":"ls"}}]}}"#,
        )
        .unwrap();
        assert_eq!(claude_tool.events[0].event_type, "tool_started");
        assert_eq!(claude_tool.events[0].tool_id.as_deref(), Some("tu_1"));
        assert!(claude_tool.events[0].tool.is_some());

        let claude_res = parse_provider_ndjson_line(
            Backend::Claude,
            "r1",
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu_1","content":"ok"}]}}"#,
        )
        .unwrap();
        assert_eq!(claude_res.events[0].event_type, "tool_finished");
        assert_eq!(claude_res.events[0].tool_id.as_deref(), Some("tu_1"));
        assert!(claude_res.events[0].tool.is_some());

        let codex_start = parse_provider_ndjson_line(
            Backend::Codex,
            "r2",
            r#"{"type":"item.started","item":{"id":"cx_1","type":"command_execution","command":"pwd"}}"#,
        )
        .unwrap();
        assert_eq!(codex_start.events[0].event_type, "tool_started");
        assert_eq!(codex_start.events[0].tool_id.as_deref(), Some("cx_1"));
        assert!(codex_start.events[0].tool.is_some());

        let codex_done = parse_provider_ndjson_line(
            Backend::Codex,
            "r2",
            r#"{"type":"item.completed","item":{"id":"cx_1","type":"command_execution","command":"pwd","aggregated_output":"/tmp","exit_code":0}}"#,
        )
        .unwrap();
        assert_eq!(codex_done.events[0].event_type, "tool_finished");
        assert_eq!(codex_done.events[0].tool_id.as_deref(), Some("cx_1"));
        assert!(codex_done.events[0].tool.is_some());

        let cursor_tool = parse_provider_ndjson_line(
            Backend::Cursor,
            "r3",
            r#"{"type":"tool_call","subtype":"started","call_id":"cu_1","tool_call":{"shellToolCall":{}}}"#,
        )
        .unwrap();
        assert_eq!(cursor_tool.events[0].event_type, "tool_started");
        assert_eq!(cursor_tool.events[0].tool_id.as_deref(), Some("cu_1"));
        assert!(cursor_tool.events[0].tool.is_some());

        let gem_tool = parse_provider_ndjson_line(
            Backend::Gemini,
            "r4",
            r#"{"event":"tool_call","tool_id":"gm_1","tool_name":"read_file","parameters":{"path":"a.rs"}}"#,
        )
        .unwrap();
        assert_eq!(gem_tool.events[0].event_type, "tool_started");
        assert_eq!(gem_tool.events[0].tool_id.as_deref(), Some("gm_1"));
        assert!(gem_tool.events[0].tool.is_some());

        let oc_text = parse_provider_ndjson_line(
            Backend::OpenCode,
            "r5",
            r#"{"type":"text","sessionID":"ses_1","part":{"type":"text","text":"hi"}}"#,
        )
        .unwrap();
        assert_eq!(oc_text.events[0].event_type, "assistant_text");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn provider_subprocess_receives_canvas_dir_and_leased_authority_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("prov_env.sqlite3");
        let store = Arc::new(
            ServerStore::open(db_path.to_str().unwrap(), "Prov Hub".into(), "tok".into()).unwrap(),
        );
        store.set_http_port(9876);
        let sess = store
            .create_session(
                None,
                "Env Probe".into(),
                Backend::Codex,
                None,
                Some(dir.path().to_string_lossy().into_owned()),
                None,
                None,
            )
            .unwrap();

        let dump_file = dir.path().join("env_dump.txt");
        let script = dir.path().join("fake_provider.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 printf 'CANVAS=%s\\nAUTH=%s\\nORIGIN=%s\\nEXISTS=%s\\n' \
                 \"$AGENTSDOCK_CANVAS_DIR\" \"$AGENTSDOCK_PROVIDER_AUTHORITY_FILE\" \
                 \"$AGENTSDOCK_PROVIDER_SERVER_ORIGIN\" \
                 \"$(test -f \"$AGENTSDOCK_PROVIDER_AUTHORITY_FILE\" && echo yes || echo no)\" \
                 > \"{}\"\n\
                 printf '{{\"type\":\"item.completed\",\"item\":{{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"ok\"}}}}\\n'\n",
                dump_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut rx = store.subscribe_session(&sess.id);
        spawn_provider_turn_inner(
            store.clone(),
            sess.clone(),
            "run_env_check".into(),
            "ping".into(),
            None,
            Some(script.to_string_lossy().into_owned()),
            None,
            None,
        );

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let ev = tokio::time::timeout(rem, rx.recv()).await.unwrap().unwrap();
            if ev.event_type == "turn_finished" {
                break;
            }
        }
        // Allow spawn task to drop AuthorityLease after turn_finished
        for _ in 0..50 {
            if crate::agent_authority::registry_for_store(&store).active_count() == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let dump = std::fs::read_to_string(&dump_file).unwrap();
        let mut kv = std::collections::HashMap::new();
        for line in dump.lines() {
            if let Some((k, v)) = line.split_once('=') {
                kv.insert(k.to_string(), v.to_string());
            }
        }
        let expected_canvas =
            crate::canvas_api::canvas_dir_for_session(store.state_dir(), &sess.id).unwrap();
        assert_eq!(kv.get("CANVAS").map(String::as_str), Some(expected_canvas.to_str().unwrap()));
        assert_eq!(kv.get("ORIGIN").map(String::as_str), Some("http://127.0.0.1:9876"));
        assert_eq!(kv.get("EXISTS").map(String::as_str), Some("yes"));
        let auth_path = PathBuf::from(kv.get("AUTH").unwrap());
        assert!(!auth_path.exists(), "AuthorityLease must clean up authority file on turn end");
        assert_eq!(crate::agent_authority::registry_for_store(&store).active_count(), 0);
    }

    #[tokio::test]
    async fn cursor_streams_live_thinking_emits_single_turn_finished_and_does_not_hang_on_open_stdout() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("cursor_stream.sqlite3");
        let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), "".into()).unwrap());
        let sess = store
            .create_session(
                Some("s_cur_stream".into()),
                "Cursor Stream".into(),
                Backend::Cursor,
                None,
                Some(dir.path().to_string_lossy().to_string()),
                None,
                None,
            )
            .unwrap();

        // Fake cursor-agent that emits init, thinking delta, tool_call (without thinking/completed!),
        // assistant text, result/success, and then sleeps 30s keeping stdout open.
        let fake_cursor = dir.path().join("fake_cursor_agent");
        let script = r#"#!/bin/sh
cat >/dev/null
printf '%s\n' '{"type":"system","subtype":"init","session_id":"cur-live-1","model":"gemini-4-neon-xhigh"}'
for i in $(seq 1 100); do
    printf '%s\n' '{"type":"user","session_id":"cur-live-1"}'
done
printf '%s\n' '{"type":"thinking","subtype":"delta","session_id":"cur-live-1","text":"Analyzing problem... "}'
printf '%s\n' '{"type":"tool_call","subtype":"started","call_id":"call_1","session_id":"cur-live-1","tool_call":{"shellToolCall":{"args":{"command":"echo ok"}}}}'
printf '%s\n' '{"type":"tool_call","subtype":"completed","call_id":"call_1","session_id":"cur-live-1","tool_call":{"shellToolCall":{"args":{"command":"echo ok"},"result":{"success":{"exitCode":0,"stdout":"ok\n"}}}}}'
printf '%s\n' '{"type":"assistant","session_id":"cur-live-1","message":{"content":[{"type":"text","text":"All checked."}]}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"All checked.","session_id":"cur-live-1","usage":{"inputTokens":12,"outputTokens":4}}'
sleep 30
"#;
        std::fs::write(&fake_cursor, script).unwrap();
        std::fs::set_permissions(&fake_cursor, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut rx = store.subscribe_session(&sess.id);
        let run_id = "run_cur_1".to_string();
        let start_lsn = store.global_lsn();
        let t0 = tokio::time::Instant::now();
        spawn_provider_turn_inner(
            store.clone(),
            sess.clone(),
            run_id.clone(),
            "check status".into(),
            None,
            Some(fake_cursor.to_string_lossy().into_owned()),
            None,
            None,
        );

        let mut saw_live_reasoning_snapshot = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let ev = tokio::time::timeout(rem, rx.recv()).await.expect("cursor turn must not hang on lingering stdout").unwrap();
            if ev.event_type == "reasoning_summary_stream" {
                if let Some(items) = ev.extra.get("items").and_then(|v| v.as_array()) {
                    if items.iter().any(|it| it.get("text").and_then(|v| v.as_str()).is_some_and(|t| t.contains("Analyzing problem"))) {
                        saw_live_reasoning_snapshot = true;
                    }
                }
            }
            if ev.event_type == "turn_finished" {
                break;
            }
        }
        // Wait briefly for post-loop teardown to verify NO duplicate turn_finished is appended.
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert!(t0.elapsed() < std::time::Duration::from_secs(8), "must break on result without waiting for 30s sleep");
        assert!(saw_live_reasoning_snapshot, "Cursor thinking/delta must stream live reasoning snapshots");
        assert!(store.global_lsn() - start_lsn < 100, "ignored frames must not rewrite the session");
        assert_eq!(store.get_session(&sess.id).unwrap().unwrap().provider_session_id.as_deref(), Some("cur-live-1"));
        let events = store.load_all_events_asc(&sess.id).unwrap();
        let finished_count = events.iter().filter(|e| e.event_type == "turn_finished").count();
        assert_eq!(finished_count, 1, "must emit exactly one turn_finished, got: {events:?}");
        assert!(
            events.iter().any(|e| e.event_type == "reasoning_summary" && e.text.as_deref() == Some("Analyzing problem...")),
            "thinking buffer must flush on tool_call even without thinking/completed"
        );
        assert!(
            events.iter().any(|e| e.event_type == "assistant_text" && e.text.as_deref() == Some("All checked.")),
            "expected assistant_text"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn provider_stdout_line_with_multibyte_utf8_at_512_bytes_does_not_panic() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("prov_utf8.sqlite3");
        let store = Arc::new(
            ServerStore::open(db_path.to_str().unwrap(), "UTF8 Hub".into(), "tok".into()).unwrap(),
        );
        let sess = store
            .create_session(
                None,
                "UTF8 Slice".into(),
                Backend::Codex,
                None,
                Some(dir.path().to_string_lossy().into_owned()),
                None,
                None,
            )
            .unwrap();

        // Construct a JSON stdout line where the 3-byte en-dash '–' spans bytes 511..514.
        let prefix = "a".repeat(511);
        let multibyte_line = format!(
            "{prefix}\u{2013}tail"
        );
        assert_eq!(multibyte_line.as_bytes()[511..514], [0xe2, 0x80, 0x93]);
        let script = dir.path().join("utf8_provider.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' '{multibyte_line}'\n\
                 printf '{{\"type\":\"item.completed\",\"item\":{{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"ok\"}}}}\\n'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut rx = store.subscribe_session(&sess.id);
        spawn_provider_turn_inner(
            store.clone(),
            sess.clone(),
            "run_utf8_512".into(),
            "ping".into(),
            None,
            Some(script.to_string_lossy().into_owned()),
            None,
            None,
        );

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let ev = tokio::time::timeout(rem, rx.recv()).await.unwrap().unwrap();
            if ev.event_type == "turn_finished" {
                assert_eq!(ev.exit_code, Some(0));
                break;
            }
        }
    }
}
