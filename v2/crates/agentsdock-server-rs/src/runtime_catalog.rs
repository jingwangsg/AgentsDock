//! Dynamic `/api/runtime/catalog` discovery probing installed provider CLIs off-thread
//! with bounded timeouts, durable `NativeModelStore` JSON cache, and live status tracking (`A-08`).

use axum::{extract::Query, http::{header, HeaderValue, StatusCode}, response::{IntoResponse, Response}};
use chrono::Utc;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
// OpenCode can take over 10s to start. Both prerequisite probes run concurrently
// and must finish within the clients' 30s request deadline.
const OPENCODE_CATALOG_TIMEOUT: Duration = Duration::from_secs(25);
const CATALOG_CACHE_TTL: Duration = Duration::from_secs(300);
const CATALOG_DEGRADED_CACHE_TTL: Duration = Duration::from_secs(5);
const CATALOG_TRANSIENT_RECHECK_TTL: Duration = Duration::from_secs(60);
const NATIVE_STORE_MAX_BYTES: usize = 4 * 1024 * 1024;
const NATIVE_STORE_MAX_ENTRIES: usize = 16;
const HUB_MODEL_PREFIX: &str = "gcp/google/";
const CURSOR_FREE_LOCKED_REASON: &str =
    "Requires a paid Cursor plan - this account is on the free plan, which can only use Auto";
const EFFORT_ORDER: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max", "ultracode"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelOption {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_reason: Option<String>,
}

impl ModelOption {
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self { value: value.into(), label: label.into(), description: None, locked: None, locked_reason: None }
    }
}

/// Durable bounded LRU JSON cache (`<state_dir>/native-models.json`).
pub struct NativeModelStore {
    path: Mutex<Option<PathBuf>>,
    cache: Mutex<HashMap<String, Vec<ModelOption>>>,
}

impl NativeModelStore {
    pub fn new() -> Self {
        Self { path: Mutex::new(None), cache: Mutex::new(HashMap::new()) }
    }
    pub fn configure(&self, state_dir: &Path) {
        *self.path.lock() = Some(state_dir.join("native-models.json"));
    }
    pub fn remember(&self, key: &str, rows: Vec<ModelOption>) {
        if key.is_empty() || key.len() > 128 {
            return;
        }
        let clean: Vec<ModelOption> = rows.into_iter().filter(is_valid_model_option).take(512).collect();
        {
            let mut mem = self.cache.lock();
            if mem.len() >= NATIVE_STORE_MAX_ENTRIES && !mem.contains_key(key) {
                if let Some(evict) = mem.keys().next().cloned() {
                    mem.remove(&evict);
                }
            }
            mem.insert(key.to_string(), clean.clone());
        }
        if let Some(path) = self.path.lock().clone() {
            let mut disk = read_native_store_file(&path);
            disk.insert(key.to_string(), clean);
            while disk.len() > NATIVE_STORE_MAX_ENTRIES {
                if let Some(evict) = disk.keys().next().cloned() {
                    disk.remove(&evict);
                }
            }
            let _ = write_native_store_file(&path, &disk);
        }
    }
    pub fn cached(&self, key: &str) -> Option<Vec<ModelOption>> {
        if let Some(rows) = self.cache.lock().get(key).cloned() {
            return Some(rows);
        }
        let path = self.path.lock().clone()?;
        let rows = read_native_store_file(&path).get(key).cloned()?;
        self.cache.lock().insert(key.to_string(), rows.clone());
        Some(rows)
    }
    pub fn clear(&self) {
        self.cache.lock().clear();
        if let Some(path) = self.path.lock().clone() {
            let _ = fs::remove_file(path);
        }
    }
}

fn is_valid_model_option(opt: &ModelOption) -> bool {
    !opt.value.is_empty() && opt.value.len() <= 256 && !opt.label.is_empty() && opt.label.len() <= 160
        && !opt.value.chars().any(|c| c.is_control()) && !opt.label.chars().any(|c| c.is_control())
}

fn read_native_store_file(path: &Path) -> BTreeMap<String, Vec<ModelOption>> {
    if fs::metadata(path).map_or(true, |m| m.len() as usize > NATIVE_STORE_MAX_BYTES) {
        return BTreeMap::new();
    }
    let Ok(raw) = fs::read(path) else { return BTreeMap::new() };
    let Ok(parsed) = serde_json::from_slice::<BTreeMap<String, Vec<ModelOption>>>(&raw) else { return BTreeMap::new() };
    parsed.into_iter().filter_map(|(k, rows)| {
        let valid: Vec<_> = rows.into_iter().filter(is_valid_model_option).collect();
        (!k.is_empty() && !valid.is_empty()).then_some((k, valid))
    }).collect()
}

fn write_native_store_file(path: &Path, map: &BTreeMap<String, Vec<ModelOption>>) -> std::io::Result<()> {
    if let Some(parent) = path.parent() { fs::create_dir_all(parent)?; }
    let tmp = path.with_extension("json.tmp");
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    { use std::os::unix::fs::OpenOptionsExt; opts.mode(0o600); }
    let mut f = opts.open(&tmp)?;
    f.write_all(&serde_json::to_vec(map).unwrap_or_else(|_| b"{}".to_vec()))?;
    f.sync_all()?;
    fs::rename(&tmp, path)
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeErrorState {
    pub status_override: Option<String>,
    pub last_error: Option<String>,
    pub last_error_at: Option<String>,
}

static NATIVE_STORE: LazyLock<NativeModelStore> = LazyLock::new(NativeModelStore::new);
static CATALOG_CACHE: LazyLock<RwLock<Option<(Instant, Value, axum::body::Bytes)>>> = LazyLock::new(|| RwLock::new(None));
// load-bearing: preserved separately from CATALOG_CACHE so unrelated backend completions
// (`record_runtime_success`/`record_runtime_failure`) do not erase Gemini's last known ready
// catalog before a transient Inference Hub 5xx/429/network blip (matching Python da1a25ef).
static LAST_READY_GEMINI_CATALOG: LazyLock<RwLock<Option<Value>>> = LazyLock::new(|| RwLock::new(None));
static CATALOG_HUB_SOCKET_SIG: LazyLock<RwLock<Option<(u64, i128)>>> = LazyLock::new(|| RwLock::new(None));
static CATALOG_REFRESH_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));
static CATALOG_BG_REFRESHING: AtomicBool = AtomicBool::new(false);
static RUNTIME_STATUS: LazyLock<RwLock<HashMap<String, RuntimeErrorState>>> = LazyLock::new(|| RwLock::new(HashMap::new()));

pub fn configure_native_model_store(state_dir: &Path) { NATIVE_STORE.configure(state_dir); }
pub fn native_model_store() -> &'static NativeModelStore { &NATIVE_STORE }
pub fn invalidate_catalog_cache() {
    *CATALOG_CACHE.write() = None;
    *LAST_READY_GEMINI_CATALOG.write() = None;
}

pub fn record_runtime_success(backend: &str) {
    let key = backend.trim().to_ascii_lowercase();
    RUNTIME_STATUS.write().insert(key.clone(), RuntimeErrorState {
        status_override: Some("ready".into()), last_error: None, last_error_at: None,
    });
    let already_ready = CATALOG_CACHE.read().as_ref().is_some_and(|(_, payload, _)| {
        payload
            .get("backends")
            .and_then(|b| b.get(&key))
            .and_then(|entry| entry.get("diagnostic"))
            .is_some_and(|diag| {
                diag.get("status").and_then(|v| v.as_str()) == Some("ready")
                    && diag.get("last_error").is_none_or(|v| v.is_null())
            })
    });
    if !already_ready {
        *CATALOG_CACHE.write() = None;
    }
}

pub fn record_runtime_failure(backend: &str, error: &str, spawn_failure: bool, auth_failure: Option<bool>) {
    let trimmed = error.trim();
    let lower = trimmed.to_ascii_lowercase();
    let is_auth = auth_failure.unwrap_or_else(|| {
        ["unauthorized", "not logged in", "oauth session expired", "invalid api key", "authentication"]
            .iter().any(|m| lower.contains(m))
    });
    let status = if is_auth {
        Some("unauthenticated".into())
    } else if spawn_failure && ["no such file", "enoent", "not found"].iter().any(|m| lower.contains(m)) {
        Some("missing".into())
    } else {
        None
    };
    let msg = if trimmed.is_empty() {
        "The latest provider run failed. Open the chat error for details, then retry or refresh runtime status.".into()
    } else {
        trimmed.chars().take(700).collect()
    };
    let key = backend.trim().to_ascii_lowercase();
    if key == "gemini" && status.is_some() {
        *LAST_READY_GEMINI_CATALOG.write() = None;
    }
    RUNTIME_STATUS.write().insert(key, RuntimeErrorState {
        status_override: status, last_error: Some(msg), last_error_at: Some(Utc::now().to_rfc3339()),
    });
    *CATALOG_CACHE.write() = None;
}

pub fn runtime_error_state(backend: &str) -> RuntimeErrorState {
    RUNTIME_STATUS.read().get(&backend.to_ascii_lowercase()).cloned().unwrap_or_default()
}

fn home_dir() -> Option<PathBuf> { std::env::var_os("HOME").map(PathBuf::from) }

fn find_in_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// Resolve provider CLI executable. Strictly omits `GEMINI_BIN` fallback (uses only `AGY_BIN` / `agy`).
pub fn resolve_catalog_binary(backend: &str) -> Option<String> {
    let (env_key, extra_dirs, names): (&str, &[&str], &[&str]) = match backend {
        "claude" => ("CLAUDE_BIN", &[".local/bin"], &["claude"]),
        "codex" => ("CODEX_BIN", &[".local/bin", ".codex/packages/standalone/current/bin"], &["codex"]),
        "cursor" => ("CURSOR_BIN", &[".local/bin"], &["cursor-agent", "agent"]),
        "gemini" => ("AGY_BIN", &[".local/bin"], &["agy"]),
        "opencode" => ("OPENCODE_BIN", &[".opencode/bin", ".local/bin"], &["opencode"]),
        _ => return None,
    };
    if let Ok(explicit) = std::env::var(env_key) {
        let t = explicit.trim();
        if !t.is_empty() {
            if Path::new(t).is_file() { return Some(t.to_string()); }
            if let Some(found) = find_in_path(t) { return Some(found.to_string_lossy().into_owned()); }
        }
    }
    if let Some(home) = home_dir() {
        for dir in extra_dirs {
            for name in names {
                let c = home.join(dir).join(name);
                if c.is_file() { return Some(c.to_string_lossy().into_owned()); }
            }
        }
    }
    names.iter().find_map(|n| find_in_path(n)).map(|p| p.to_string_lossy().into_owned())
}

fn run_bounded_probe(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    capture_probe(cmd, None, timeout)
}

fn run_bounded_probe_with_env(
    program: &str,
    args: &[&str],
    env_map: &BTreeMap<String, String>,
    timeout: Duration,
) -> Option<String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    cmd.env_clear();
    cmd.envs(env_map);
    capture_probe(cmd, None, timeout)
}

async fn read_probe_pipe(pipe: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    const LIMIT: u64 = 8 * 1024 * 1024;
    let mut bytes = Vec::new();
    pipe.take(LIMIT + 1).read_to_end(&mut bytes).await?;
    if bytes.len() as u64 > LIMIT {
        return Err(std::io::Error::other("CLI catalog output exceeded the limit"));
    }
    Ok(bytes)
}

pub(crate) fn capture_probe(mut cmd: Command, input: Option<&[u8]>, timeout: Duration) -> Option<String> {
    cmd.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    for (k, _) in std::env::vars() {
        if k.starts_with("ZENITH") || k.starts_with("CLAUDECODE")
            || matches!(k.as_str(), "AGENTSDOCK_TOKEN" | "AGENTSDOCK_AGENT_TOKEN" | "AGENTSDOCK_PUBLISH_TOKEN"
                | "AGENTSDOCK_PROVIDER_AUTHORITY_FILE" | "AGENTSDOCK_GEMINI_INFERENCE_KEY")
        {
            cmd.env_remove(&k);
        }
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_io().enable_time().build().ok()?;
    rt.block_on(async {
        let mut child = cmd.spawn().ok()?;
        let stdout = child.stdout.take()?;
        let stderr = child.stderr.take()?;
        let capture = async {
            if let (Some(mut stdin), Some(bytes)) = (child.stdin.take(), input) {
                stdin.write_all(bytes).await?;
            }
            // A real Codex catalog exceeds the pipe buffer. Drain both streams while waiting for exit.
            tokio::try_join!(child.wait(), read_probe_pipe(stdout), read_probe_pipe(stderr))
        };
        match tokio::time::timeout(timeout, capture).await {
            Ok(Ok((status, stdout, stderr))) if status.success() => {
                let text = String::from_utf8_lossy(&stdout);
                Some(if text.trim().is_empty() { String::from_utf8_lossy(&stderr).into_owned() } else { text.into_owned() })
            }
            Ok(Ok(_)) => None,
            _ => { let _ = child.kill().await; None }
        }
    })
}

fn load_claude_hub_account(install: &Path) -> Option<Value> {
    let path = install.join("claude-hub-account.json");
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() || meta.len() > 16384 {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.mode() & 0o077) != 0 || meta.uid() != unsafe { nix::libc::getuid() } {
            return None;
        }
    }
    let val: Value = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
    val.is_object().then_some(val)
}

fn probe_claude_picker_with_hub(program: &str, hub_install: Option<&Path>) -> Option<Vec<ModelOption>> {
    let cwd = tempfile::tempdir().ok()?;
    let mut cmd = Command::new(program);
    cmd.current_dir(cwd.path()).args(["-p", "--input-format", "stream-json", "--output-format",
        "stream-json", "--verbose", "--no-session-persistence", "--strict-mcp-config"]);
    let _scratch_home = if let Some(install) = hub_install {
        // Hub-authenticated remotes run with the hub's CLAUDE_CODE_OAUTH_TOKEN; isolate HOME from any
        // unrelated user's ~/.claude.json on shared hosts and seed the hub's non-secret account profile.
        let home = tempfile::tempdir().ok()?;
        if let Some(account) = load_claude_hub_account(install) {
            let cfg_path = home.path().join(".claude.json");
            let bytes = serde_json::to_vec(&json!({ "oauthAccount": account })).ok()?;
            let mut opts = OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            if let Ok(mut f) = opts.open(&cfg_path) {
                let _ = f.write_all(&bytes);
            }
        }
        cmd.env("HOME", home.path());
        cmd.env_remove("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC");
        Some(home)
    } else {
        None
    };
    let initialize = b"{\"type\":\"control_request\",\"request_id\":\"catalog\",\"request\":{\"subtype\":\"initialize\"}}\n";
    let output = capture_probe(cmd, Some(initialize), Duration::from_secs(15))?;
    parse_claude_picker(&output)
}

fn probe_claude_picker(program: &str) -> Option<Vec<ModelOption>> {
    let hub = crate::hub_provider_auth::hub_provider_install();
    probe_claude_picker_with_hub(program, hub.as_deref())
}

fn format_claude_resolved_label(resolved: &str, value: &str, display: &str) -> String {
    // Match `server/claude_model_catalog.py::_model_label`: format `claude-<family>-<ver>(-YYYYMMDD)?([ctx])?`.
    let rest = match resolved.strip_prefix("claude-") {
        Some(r) => r,
        None => return display.to_owned(),
    };
    let (core, ctx) = if let Some(idx) = rest.find('[') {
        if rest.ends_with(']') { (&rest[..idx], Some(&rest[idx + 1..rest.len() - 1])) } else { (rest, None) }
    } else {
        (rest, None)
    };
    let mut parts = core.split('-');
    let Some(family) = parts.next().filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric())) else {
        return display.to_owned();
    };
    let rem: Vec<&str> = parts.collect();
    let version_parts: &[&str] = match rem.last() {
        Some(last) if last.len() == 8 && last.bytes().all(|b| b.is_ascii_digit()) => &rem[..rem.len() - 1],
        _ => &rem[..],
    };
    if version_parts.is_empty() || !version_parts.iter().all(|p| !p.is_empty() && p.len() <= 2 && p.bytes().all(|b| b.is_ascii_digit())) {
        return display.to_owned();
    }
    let mut fam_chars = family.chars();
    let fam_title = fam_chars.next().map_or_else(String::new, |c| c.to_uppercase().collect::<String>() + fam_chars.as_str());
    let mut label = format!("{} {}", fam_title, version_parts.join("."));
    let suffix_ctx = ctx.or_else(|| value.ends_with("[1m]").then_some("1m"));
    if let Some(c) = suffix_ctx {
        label.push_str(&format!(" ({} context)", c.to_ascii_uppercase()));
    }
    if value == "default" && label != display {
        format!("Default — {label}")
    } else {
        label
    }
}

fn parse_claude_picker(output: &str) -> Option<Vec<ModelOption>> {
    let response = output.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).find(|v|
        v["type"] == "control_response" && v["response"]["request_id"] == "catalog" && v["response"]["subtype"] == "success")?;
    let rows = response.pointer("/response/response/models")?.as_array()?;
    let mut seen = HashSet::new();
    let mut models = Vec::new();
    for row in rows {
        let Some(value) = row["value"].as_str().filter(|s| is_valid_slug(s)) else { continue };
        if row["disabled"] == true || !seen.insert(value) { continue; }
        let display = row["displayName"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(value);
        let label = match row["resolvedModel"].as_str().map(str::trim).filter(|s| !s.is_empty() && s.len() <= 256) {
            Some(resolved) => format_claude_resolved_label(resolved, value, display),
            None => display.to_owned(),
        };
        let description = row["description"].as_str().filter(|s| !s.trim().is_empty()).map(|s| s.chars().take(200).collect());
        models.push(ModelOption { value: value.to_owned(), label, description, locked: None, locked_reason: None });
    }
    (!models.is_empty()).then_some(models)
}

pub fn parse_claude_help_models_and_efforts(help_text: &str) -> (Vec<ModelOption>, Vec<ModelOption>) {
    let (mut models, mut seen_m) = (Vec::new(), HashSet::new());
    if let Some(idx) = help_text.find("--model") {
        let block = &help_text[idx..help_text.len().min(idx + 500)];
        let end = block[7..].find("\n  --").map_or(block.len(), |i| i + 7);
        for tok in extract_quoted_tokens(&block[..end]) {
            if is_valid_slug(&tok) && seen_m.insert(tok.clone()) {
                models.push(ModelOption::new(tok.clone(), title_model_label(&tok)));
            }
        }
    }
    for (alias, label) in [("sonnet", "Sonnet"), ("opus", "Opus"), ("haiku", "Haiku")] {
        if seen_m.insert(alias.into()) {
            models.push(ModelOption::new(alias, label));
        }
    }
    let (mut efforts, mut seen_e) = (Vec::new(), HashSet::new());
    if let Some(idx) = help_text.find("--effort") {
        let slice = &help_text[idx..help_text.len().min(idx + 240)];
        if let (Some(open), Some(close)) = (slice.find('('), slice.find(')')) {
            if close > open {
                for raw in slice[open + 1..close].split(|c: char| matches!(c, ',' | '/' | ' ')) {
                    let clean = raw.trim();
                    if !clean.is_empty() && clean.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') && seen_e.insert(clean.to_string()) {
                        efforts.push(ModelOption::new(clean, title_effort_label(clean)));
                    }
                }
            }
        }
    }
    if efforts.is_empty() {
        efforts = ["low", "medium", "high", "xhigh", "max"].iter().map(|e| ModelOption::new(*e, title_effort_label(e))).collect();
    }
    (models, efforts)
}

fn extract_quoted_tokens(region: &str) -> Vec<String> {
    let (mut out, chars) = (Vec::new(), region.chars().collect::<Vec<_>>());
    let mut i = 0;
    while i < chars.len() {
        if matches!(chars[i], '\'' | '"' | '`') {
            let q = chars[i];
            let mut j = i + 1;
            let mut tok = String::new();
            while j < chars.len() && chars[j] != q { tok.push(chars[j]); j += 1; }
            if j < chars.len() && !tok.is_empty() { out.push(tok); i = j + 1; continue; }
        }
        i += 1;
    }
    out
}

fn is_valid_slug(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-' | '[' | ']'))
}

pub fn parse_codex_debug_models(raw_json: &str) -> (Vec<ModelOption>, BTreeMap<String, Vec<ModelOption>>) {
    let Ok(val) = serde_json::from_str::<Value>(raw_json) else { return (Vec::new(), BTreeMap::new()) };
    let Some(arr) = val.get("models").and_then(|v| v.as_array()) else { return (Vec::new(), BTreeMap::new()) };
    let (mut models, mut model_efforts, mut seen) = (Vec::new(), BTreeMap::new(), HashSet::new());
    for item in arr {
        if item.get("visibility").and_then(|v| v.as_str()).unwrap_or("list") != "list"
            || !item.get("supported_in_api").and_then(|v| v.as_bool()).unwrap_or(true)
        {
            continue;
        }
        let slug = item.get("slug").or_else(|| item.get("id")).and_then(|v| v.as_str()).map(str::trim).unwrap_or("");
        if slug.is_empty() || !seen.insert(slug.to_string()) { continue; }
        let label = item.get("display_name").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty())
            .map(ToString::to_string).unwrap_or_else(|| title_model_label(slug));
        let desc = item.get("description").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty())
            .map(|s| s.chars().take(200).collect());
        if let Some(levels) = item.get("supported_reasoning_levels").and_then(|v| v.as_array()) {
            let effs: Vec<ModelOption> = levels.iter()
                .filter_map(|lvl| lvl.get("effort").and_then(|e| e.as_str()).map(str::trim))
                .filter(|s| !s.is_empty())
                .map(|e| ModelOption::new(e, title_effort_label(e)))
                .collect();
            if !effs.is_empty() { model_efforts.insert(slug.to_string(), effs); }
        }
        models.push(ModelOption { value: slug.to_string(), label, description: desc, locked: None, locked_reason: None });
    }
    (models, model_efforts)
}

pub fn parse_codex_config_toml_defaults(text: &str) -> (Option<String>, Option<String>) {
    let (mut model, mut effort) = (None, None);
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        if line.starts_with('[') { break; }
        let Some((k, v)) = line.split_once('=') else { continue };
        let val = v.split('#').next().unwrap_or("").trim().trim_matches('"').trim_matches('\'').trim();
        if val.is_empty() { continue; }
        match k.trim() {
            "model" => model = Some(val.to_string()),
            "model_reasoning_effort" => effort = Some(val.to_string()),
            _ => {}
        }
    }
    (model, effort)
}

pub fn parse_cursor_models_list(output: &str, is_free_tier: bool) -> (Vec<ModelOption>, Option<String>) {
    let (mut models, mut default_id) = (Vec::new(), None);
    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("Available models") || line.starts_with("Tip:") { continue; }
        let Some((id_raw, label_raw)) = line.split_once(" - ") else { continue };
        let id = id_raw.trim();
        let astra_6_3 = id == "gpt-6.3-astra" || id.starts_with("gpt-6.3-astra-");
        if id.is_empty() || id.starts_with("claude-") || id.starts_with("cursor-grok-") || (id.starts_with("gpt-") && !astra_6_3) {
            continue;
        }
        let mut label = label_raw.trim().to_string();
        if let Some(open) = label.rfind('(') {
            if label.ends_with(')') && label[open..].to_ascii_lowercase().contains("default") {
                if default_id.is_none() { default_id = Some(id.to_string()); }
                label = label[..open].trim().to_string();
            }
        }
        let locked = is_free_tier && id != "auto";
        models.push(ModelOption {
            value: id.to_string(),
            label: if label.is_empty() { id.to_string() } else { label },
            description: None,
            locked: locked.then_some(true),
            locked_reason: locked.then(|| CURSOR_FREE_LOCKED_REASON.to_string()),
        });
    }
    (models, default_id)
}

pub fn parse_cursor_is_free_tier(about_output: &str) -> bool {
    about_output.lines().any(|line| {
        line.trim().to_ascii_lowercase().strip_prefix("subscription tier").is_some_and(|rest| {
            let tier = rest.trim_start_matches(|c: char| c == ':' || c.is_whitespace()).trim();
            matches!(tier, "free" | "free plan" | "hobby")
        })
    })
}

fn agy_model_line(line: &str) -> Option<(&str, &str, String, &str)> {
    let (slug, name) = line.split_once('\t')?;
    let (display, label) = name.trim().strip_suffix(')')?.rsplit_once(" (")?;
    let level = label.to_ascii_lowercase();
    let family = slug.trim().strip_suffix(&format!("-{level}"))?;
    Some((family, display.trim(), level, label))
}

fn probe_agy_models(program: &str) -> Option<String> {
    let home = tempfile::tempdir().ok()?;
    let config = home.path().join(".gemini/antigravity-cli");
    fs::create_dir_all(&config).ok()?;
    // agy models selects its account catalog from settings even when GEMINI_API_KEY is present.
    fs::write(config.join("settings.json"), br#"{"modelProvider":"gemini"}"#).ok()?;
    let mut cmd = Command::new(program);
    cmd.arg("models").current_dir(home.path()).env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path()).env("GEMINI_API_KEY", "catalog");
    capture_probe(cmd, None, PROBE_TIMEOUT)
}

pub fn parse_agy_models(output: &str) -> BTreeMap<String, (String, Vec<(String, String)>)> {
    let mut families: BTreeMap<String, (String, Vec<(String, String)>)> = BTreeMap::new();
    for (family, display, level, level_label) in output.lines().filter_map(agy_model_line) {
        let entry = families.entry(family.to_string()).or_insert_with(|| (display.to_string(), Vec::new()));
        if !entry.1.iter().any(|(l, _)| l == &level) {
            entry.1.push((level, level_label.to_string()));
        }
    }
    families
}

pub fn intersect_agy_with_hub_models(
    agy: BTreeMap<String, (String, Vec<(String, String)>)>,
    hub_ids: &[String],
) -> BTreeMap<String, (String, Vec<(String, String)>)> {
    let normalized: HashSet<String> = hub_ids.iter().map(|id| {
        let stripped = id.strip_prefix(HUB_MODEL_PREFIX).unwrap_or(id);
        stripped.strip_suffix("-preview").unwrap_or(stripped).to_string()
    }).collect();
    agy.into_iter().filter(|(fam, _)| normalized.contains(fam) || normalized.contains(&format!("{fam}-preview"))).collect()
}

pub fn parse_opencode_models_list(output: &str) -> Vec<ModelOption> {
    let (mut out, mut seen) = (Vec::new(), HashSet::new());
    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() || !line.contains('/') || line.contains(' ') || !seen.insert(line.to_string()) { continue; }
        let name = line.split_once('/').map_or(line, |(_, n)| n);
        let label = name.replace('-', " ").trim().to_string();
        out.push(ModelOption::new(line, if label.is_empty() { line.to_string() } else { label }));
    }
    out
}

fn title_model_label(slug: &str) -> String {
    slug.split('-').map(|p| {
        let mut c = p.chars();
        c.next().map_or_else(String::new, |f| f.to_uppercase().collect::<String>() + c.as_str())
    }).collect::<Vec<_>>().join(" ")
}

fn title_effort_label(effort: &str) -> String {
    if effort.eq_ignore_ascii_case("xhigh") { "Extra High".into() } else { title_model_label(effort) }
}

fn effort_rank(level: &str) -> usize {
    EFFORT_ORDER.iter().position(|&e| e == level).unwrap_or(EFFORT_ORDER.len())
}

#[derive(Debug, Clone)]
enum HubModelsProbe {
    Ok(Vec<String>),
    TransientError {
        message: String,
        from_hub_relay: bool,
    },
    DefinitiveError {
        status: u16,
        message: String,
        from_hub_relay: bool,
    },
    Unconfigured,
}

async fn fetch_nvidia_hub_model_ids() -> HubModelsProbe {
    if let Some(install) = crate::hub_provider_auth::hub_provider_install() {
        let route = match tokio::task::spawn_blocking(move || {
            crate::hub_provider_auth::resolve_hub_gemini_route(&install, true)
        })
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(crate::hub_provider_auth::HubAuthError::Login(e))) => {
                return HubModelsProbe::DefinitiveError {
                    status: 401,
                    message: e,
                    from_hub_relay: true,
                };
            }
            Ok(Err(crate::hub_provider_auth::HubAuthError::Transport(e))) => {
                return HubModelsProbe::TransientError {
                    message: e,
                    from_hub_relay: true,
                };
            }
            Err(_) => {
                return HubModelsProbe::DefinitiveError {
                    status: 503,
                    message: crate::hub_provider_auth::FAILURE.into(),
                    from_hub_relay: true,
                };
            }
        };
        return match crate::gemini_acp::fetch_hub_model_ids_with_route(&route).await {
            Ok(ids) => HubModelsProbe::Ok(ids),
            Err(e) if e.transient => HubModelsProbe::TransientError {
                message: e.message,
                from_hub_relay: true,
            },
            Err(e) => HubModelsProbe::DefinitiveError {
                status: e.status,
                message: e.message,
                from_hub_relay: true,
            },
        };
    }
    let Ok(key) = crate::gemini_acp::load_hub_credential_from(None) else {
        return HubModelsProbe::Unconfigured;
    };
    let route = crate::gemini_acp::GatewayRouteUpdate {
        direct_key: key,
        relay: None,
    };
    match crate::gemini_acp::fetch_hub_model_ids_with_route(&route).await {
        Ok(ids) => HubModelsProbe::Ok(ids),
        Err(e) if e.transient => HubModelsProbe::TransientError {
            message: e.message,
            from_hub_relay: false,
        },
        Err(e) => HubModelsProbe::DefinitiveError {
            status: e.status,
            message: e.message,
            from_hub_relay: false,
        },
    }
}

fn is_ready_gemini_entry(entry: &Value) -> bool {
    entry.get("available").and_then(|v| v.as_bool()) == Some(true)
        && entry
            .get("diagnostic")
            .and_then(|d| d.get("status"))
            .and_then(|s| s.as_str())
            == Some("ready")
        && entry
            .get("models")
            .and_then(|m| m.as_array())
            .is_some_and(|arr| !arr.is_empty())
}

/// Resolve the Gemini catalog entry from a Hub model-list probe, preserving a prior ready entry
/// across transient Inference Hub errors (`5xx`, `429`, connect/timeout) or unanswered `agy models`
/// probes while still failing closed on definitive refusals (`401`, `403`, budget, Hub auth errors,
/// or a missing `agy` binary). Returns `(entry, preserved_ready)`.
fn finalize_gemini_catalog_entry(
    installed: bool,
    version: Option<String>,
    agy_out: Option<&str>,
    probe: &HubModelsProbe,
    checked_at: &str,
    hub_managed: bool,
    prev_ready: Option<&Value>,
) -> (Value, bool) {
    let err_override = runtime_error_state("gemini").status_override;
    let can_preserve_ready = installed
        && prev_ready.is_some_and(is_ready_gemini_entry)
        && !matches!(err_override.as_deref(), Some("unauthenticated" | "missing"));
    let empty_entry = |diag: Value| {
        json!({
            "available": diag["available"], "models": [], "efforts": [], "model_efforts": {},
            "model_source": "NVIDIA Inference Hub", "effort_source": "agy models",
            "default_model": Value::Null, "default_effort": Value::Null,
            "permission_modes": ["default", "accept_edits", "plan", "full_access"],
            "default_permission_mode": "full_access", "diagnostic": diag,
        })
    };
    let error_entry = |status: &str, authenticated: Value, message: &str, with_hub_action: bool| {
        let mut diag = build_diagnostic("gemini", true, false, version.clone(), checked_at);
        diag["status"] = json!(status);
        diag["available"] = json!(false);
        diag["authenticated"] = authenticated;
        diag["message"] = json!(message);
        if with_hub_action {
            diag["action"] = json!(crate::hub_provider_auth::HUB_PROVIDER_AUTH_ACTION);
        }
        (empty_entry(diag), false)
    };

    if !installed {
        return (empty_entry(build_diagnostic("gemini", false, false, version, checked_at)), false);
    }

    match probe {
        HubModelsProbe::TransientError { message, from_hub_relay } => {
            if can_preserve_ready {
                if let Some(prev) = prev_ready {
                    return (prev.clone(), true);
                }
            }
            error_entry("error", Value::Null, message, *from_hub_relay)
        }
        HubModelsProbe::DefinitiveError { status, message, from_hub_relay } => {
            let unauth = *status == 401 && !*from_hub_relay;
            error_entry(
                if unauth { "unauthenticated" } else { "error" },
                if unauth { json!(false) } else { Value::Null },
                message,
                *from_hub_relay,
            )
        }
        HubModelsProbe::Unconfigured => {
            let mut diag = build_diagnostic("gemini", true, false, version, checked_at);
            diag["message"] = json!("Antigravity CLI is installed, but NVIDIA Inference Hub credential (gemini-inference-key) is not configured.");
            diag["action"] = json!("Configure ~/.config/agents-server/gemini-inference-key or AGENTSDOCK_GEMINI_INFERENCE_KEY, then recheck runtimes.");
            (empty_entry(diag), false)
        }
        HubModelsProbe::Ok(hub_models) => {
            let Some(output) = agy_out else {
                if can_preserve_ready {
                    if let Some(prev) = prev_ready {
                        return (prev.clone(), true);
                    }
                }
                return error_entry("error", Value::Null, "The Antigravity CLI is incompatible or could not be checked.", false);
            };
            let mut families = intersect_agy_with_hub_models(parse_agy_models(output), hub_models);
            let (mut models, mut model_efforts) = (Vec::new(), Map::new());
            // Preserve native picker order; each family appears once per supported thinking level.
            for (family, _, _, _) in output.lines().filter_map(agy_model_line) {
                let Some((display, mut levels)) = families.remove(family) else { continue };
                levels.sort_by_key(|(lvl, _)| effort_rank(lvl));
                let effs: Vec<ModelOption> = levels.into_iter().map(|(v, l)| ModelOption::new(v, l)).collect();
                model_efforts.insert(family.to_owned(), json!(effs));
                models.push(ModelOption::new(family, display));
            }
            if models.is_empty() {
                return error_entry(
                    "error",
                    Value::Null,
                    "This credential cannot access the requested Inference Hub model.",
                    hub_managed,
                );
            }
            let default_model = [crate::gemini_acp::DEFAULT_GEMINI_MODEL, "gemini-4-argon"].into_iter()
                .find(|family| model_efforts.contains_key(*family))
                .or_else(|| models.first().map(|m| m.value.as_str()));
            let default_effort = default_model.and_then(|model| model_efforts[model].as_array())
                .filter(|levels| levels.iter().any(|e| e["value"] == crate::gemini_acp::DEFAULT_GEMINI_EFFORT))
                .map(|_| crate::gemini_acp::DEFAULT_GEMINI_EFFORT);
            let mut diag = build_diagnostic("gemini", true, true, version, checked_at);
            if hub_managed && diag["status"] == "ready" {
                diag["message"] = json!("Signed in through the hub.");
            }
            (
                json!({
                    "available": diag["available"], "models": models, "efforts": [], "model_efforts": model_efforts,
                    "model_source": "NVIDIA Inference Hub", "effort_source": "agy models",
                    "default_model": default_model, "default_effort": default_effort,
                    "permission_modes": ["default", "accept_edits", "plan", "full_access"],
                    "default_permission_mode": "full_access", "diagnostic": diag,
                }),
                false,
            )
        }
    }
}

fn hub_socket_changed_since_cache() -> bool {
    let Some(install) = crate::hub_provider_auth::hub_provider_install() else {
        return false;
    };
    let current = crate::hub_provider_auth::socket_signature(&install);
    let cached = *CATALOG_HUB_SOCKET_SIG.read();
    current.is_some() && current != cached
}

fn build_diagnostic(backend: &str, installed: bool, authenticated: bool, version: Option<String>, checked_at: &str) -> Value {
    let err_state = runtime_error_state(backend);
    let status = err_state.status_override.unwrap_or_else(|| {
        if !installed { "missing".into() } else if !authenticated { "unauthenticated".into() } else { "ready".into() }
    });
    json!({
        "backend": backend, "status": status, "available": status == "ready",
        "installed": installed, "authenticated": authenticated && status != "unauthenticated",
        "version": version, "checked_at": checked_at,
        "last_error": err_state.last_error, "last_error_at": err_state.last_error_at,
    })
}

fn probe_version(bin: Option<&str>) -> Option<String> {
    bin.and_then(|p| {
        run_bounded_probe(p, &["--version"], PROBE_TIMEOUT)
            .and_then(|s| s.lines().map(str::trim).find(|l| !l.is_empty()).map(|l| l.chars().take(120).collect()))
    })
}

fn recent_codex_models(home: &Path) -> Option<String> {
    // Codex writes the same models and per-model reasoning levels here. Don't
    // resurrect an old list after an account change or follow a non-file.
    let path = home.join("models_cache.json");
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > NATIVE_STORE_MAX_BYTES as u64
        || meta.modified().ok()?.elapsed().ok()? > CATALOG_CACHE_TTL {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn discover_backend_blocking(backend: &str, checked_at: &str, bin_ref: Option<&str>) -> Value {
    let installed = bin_ref.is_some();
    let hub_install = crate::hub_provider_auth::hub_provider_install();
    // Public catalog intentionally omits `executable` path.
    match backend {
        "claude" => {
            let oauth_ok = crate::claude_runner::ensure_claude_oauth_token().is_ok();
            let (version, help_raw, picker) = std::thread::scope(|s| {
                let h_ver = s.spawn(|| probe_version(bin_ref));
                let h_help = s.spawn(|| bin_ref.and_then(|p| run_bounded_probe(p, &["--help"], PROBE_TIMEOUT)));
                let picker = s.spawn(|| if oauth_ok { bin_ref.and_then(probe_claude_picker) } else { None });
                (h_ver.join().ok().flatten(), h_help.join().ok().flatten(), picker.join().ok().flatten())
            });
            let (mut models, efforts) = help_raw
                .map(|h| parse_claude_help_models_and_efforts(&h))
                .unwrap_or_else(|| parse_claude_help_models_and_efforts(""));
            let mut source = if installed { "claude --help" } else { "Claude runtime unavailable" };
            if let Some(native) = picker {
                NATIVE_STORE.remember("claude", native.clone());
                models = native;
                source = "Claude CLI initialize";
            } else if let Some(cached) = NATIVE_STORE.cached("claude").filter(|n| !n.is_empty()) {
                models = cached;
                source = "Cached Claude picker";
            }
            let default_model = std::env::var("CLAUDE_MODEL").or_else(|_| std::env::var("ANTHROPIC_MODEL")).ok()
                .filter(|s| !s.trim().is_empty()).unwrap_or_else(|| if models.iter().any(|m| m.value == "default") { "default".into() } else { "sonnet".into() });
            let mut diag = build_diagnostic("claude", installed, installed && oauth_ok, version, checked_at);
            if installed && !oauth_ok {
                diag["message"] = json!("Claude is not authenticated on this server: CLAUDE_CODE_OAUTH_TOKEN is not set.");
            }
            json!({
                "available": diag["available"], "models": models, "efforts": efforts,
                "model_source": source,
                "effort_source": if installed { "claude --help" } else { "none" },
                "default_model": default_model, "default_effort": std::env::var("CLAUDE_EFFORT").ok().filter(|s| !s.trim().is_empty()),
                "permission_modes": crate::claude_runner::CLAUDE_PERMISSION_MODES,
                "default_permission_mode": crate::claude_runner::CLAUDE_DEFAULT_PERMISSION_MODE,
                "diagnostic": diag,
            })
        }
        "codex" => {
            let codex_home = std::env::var("CODEX_HOME").map(PathBuf::from)
                .unwrap_or_else(|_| home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".codex"));
            let (cfg_model, cfg_effort) = fs::read_to_string(codex_home.join("config.toml"))
                .map(|t| parse_codex_config_toml_defaults(&t)).unwrap_or((None, None));
            let (version, debug_raw, hub_grant) = std::thread::scope(|s| {
                let h_ver = s.spawn(|| probe_version(bin_ref));
                // Codex can spend five seconds refreshing before it returns its local catalog.
                let h_mod = s.spawn(|| bin_ref.and_then(|p| run_bounded_probe(p, &["debug", "models"], Duration::from_secs(12))));
                let h_auth = s.spawn(|| {
                    if installed {
                        hub_install.as_deref().map(|inst| crate::hub_provider_auth::request_codex_grant(inst, "", false))
                    } else {
                        None
                    }
                });
                (h_ver.join().ok().flatten(), h_mod.join().ok().flatten(), h_auth.join().ok().flatten())
            });
            let cached_raw = if installed && debug_raw.is_none() && !matches!(hub_grant, Some(Err(_))) {
                recent_codex_models(&codex_home)
            } else { None };
            let source = if !installed { "Codex runtime unavailable" }
                else if cached_raw.is_some() { "Codex model cache" }
                else { "codex debug models" };
            let (mut models, model_efforts) = debug_raw.or(cached_raw)
                .map(|raw| parse_codex_debug_models(&raw)).unwrap_or_default();
            if models.is_empty() { if let Some(native) = NATIVE_STORE.cached("codex") { models = native; } }
            let mut diag = match hub_grant {
                Some(Ok(_)) => {
                    let mut d = build_diagnostic("codex", installed, true, version, checked_at);
                    d["message"] = json!("Signed in through the hub.");
                    d
                }
                Some(Err(err)) => {
                    let mut d = build_diagnostic("codex", installed, false, version, checked_at);
                    d["status"] = json!("error");
                    d["available"] = json!(false);
                    d["authenticated"] = Value::Null;
                    d["message"] = json!(err.to_string());
                    d["action"] = json!(crate::hub_provider_auth::HUB_PROVIDER_AUTH_ACTION);
                    d
                }
                None => build_diagnostic("codex", installed, installed, version, checked_at),
            };
            if diag["status"] == "ready" && hub_install.is_some() {
                diag["message"] = json!("Signed in through the hub.");
            }
            json!({
                "available": diag["available"], "models": models, "efforts": [], "model_efforts": model_efforts,
                "model_source": source, "effort_source": if installed { source } else { "none" },
                "default_model": cfg_model.or_else(|| models.first().map(|m| m.value.clone())),
                "default_effort": cfg_effort, "diagnostic": diag,
            })
        }
        "cursor" => {
            if let Some(ref install) = hub_install {
                let version = probe_version(bin_ref);
                if !installed {
                    let diag = build_diagnostic("cursor", false, false, version, checked_at);
                    return json!({
                        "available": diag["available"], "models": [], "efforts": [],
                        "model_source": "Cursor runtime unavailable",
                        "effort_source": "none", "default_model": Value::Null, "default_effort": Value::Null,
                        "permission_modes": ["default", "full_access", "plan"], "default_permission_mode": "full_access",
                        "diagnostic": diag,
                    });
                }
                let mut cursor_env = crate::process_guard::build_scrubbed_env(std::env::vars());
                match crate::hub_provider_auth::apply_cursor_hub_env(install, &mut cursor_env) {
                    Err(err) => {
                        let mut diag = build_diagnostic("cursor", true, false, version, checked_at);
                        diag["status"] = json!("error");
                        diag["available"] = json!(false);
                        diag["authenticated"] = Value::Null;
                        diag["message"] = json!(err.to_string());
                        diag["action"] = json!(crate::hub_provider_auth::HUB_PROVIDER_AUTH_ACTION);
                        json!({
                            "available": false, "models": [], "efforts": [],
                            "model_source": "cursor-agent --list-models",
                            "effort_source": "none", "default_model": Value::Null, "default_effort": Value::Null,
                            "permission_modes": ["default", "full_access", "plan"], "default_permission_mode": "full_access",
                            "diagnostic": diag,
                        })
                    }
                    Ok(()) => {
                        let env_ref = &cursor_env;
                        let (about, list_raw) = std::thread::scope(|s| {
                            let h_about = s.spawn(|| bin_ref.and_then(|p| run_bounded_probe_with_env(p, &["about"], env_ref, Duration::from_secs(8))));
                            let h_list = s.spawn(|| bin_ref.and_then(|p| run_bounded_probe_with_env(p, &["--list-models"], env_ref, Duration::from_secs(12))));
                            (h_about.join().ok().flatten(), h_list.join().ok().flatten())
                        });
                        let is_free = about.as_deref().is_some_and(parse_cursor_is_free_tier);
                        let list_ok = list_raw.is_some();
                        let (models, default_model) = list_raw
                            .map(|o| parse_cursor_models_list(&o, is_free)).unwrap_or_default();
                        let mut diag = build_diagnostic("cursor", true, list_ok, version, checked_at);
                        if list_ok {
                            diag["message"] = json!("Signed in through the hub.");
                        } else {
                            diag["status"] = json!("error");
                            diag["available"] = json!(false);
                            diag["authenticated"] = Value::Null;
                        }
                        json!({
                            "available": diag["available"], "models": models, "efforts": [],
                            "model_source": "cursor-agent --list-models",
                            "effort_source": "none", "default_model": default_model, "default_effort": Value::Null,
                            "permission_modes": ["default", "full_access", "plan"], "default_permission_mode": "full_access",
                            "diagnostic": diag,
                        })
                    }
                }
            } else {
                let (version, about, status_raw, list_raw) = std::thread::scope(|s| {
                    let h_ver = s.spawn(|| probe_version(bin_ref));
                    let h_about = s.spawn(|| bin_ref.and_then(|p| run_bounded_probe(p, &["about"], PROBE_TIMEOUT)));
                    let h_stat = s.spawn(|| bin_ref.and_then(|p| run_bounded_probe(p, &["status"], PROBE_TIMEOUT)));
                    let h_list = s.spawn(|| bin_ref.and_then(|p| run_bounded_probe(p, &["--list-models"], Duration::from_secs(10))));
                    (
                        h_ver.join().ok().flatten(),
                        h_about.join().ok().flatten(),
                        h_stat.join().ok().flatten(),
                        h_list.join().ok().flatten(),
                    )
                });
                let status_ok = status_raw
                    .map_or(installed, |s| !s.to_ascii_lowercase().contains("not logged in"));
                let is_free = about.as_deref().is_some_and(parse_cursor_is_free_tier);
                let (models, default_model) = list_raw
                    .map(|o| parse_cursor_models_list(&o, is_free)).unwrap_or_default();
                let diag = build_diagnostic("cursor", installed, installed && status_ok, version, checked_at);
                json!({
                    "available": diag["available"], "models": models, "efforts": [],
                    "model_source": if installed { "cursor-agent --list-models" } else { "Cursor runtime unavailable" },
                    "effort_source": "none", "default_model": default_model, "default_effort": Value::Null,
                    "permission_modes": ["default", "full_access", "plan"], "default_permission_mode": "full_access",
                    "diagnostic": diag,
                })
            }
        }
        _ => {
            let (version, help_raw, models_raw) = std::thread::scope(|s| {
                let h_ver = s.spawn(|| probe_version(bin_ref));
                let h_help = s.spawn(|| {
                    bin_ref.and_then(|p| run_bounded_probe(p, &["run", "--help"], OPENCODE_CATALOG_TIMEOUT))
                });
                let h_mod = s.spawn(|| {
                    bin_ref.and_then(|p| run_bounded_probe(p, &["models"], OPENCODE_CATALOG_TIMEOUT))
                });
                (
                    h_ver.join().ok().flatten(),
                    h_help.join().ok().flatten(),
                    h_mod.join().ok().flatten(),
                )
            });
            let help_ok = help_raw.is_some();
            let models = if help_ok {
                models_raw.map(|o| parse_opencode_models_list(&o)).unwrap_or_default()
            } else { Vec::new() };
            let diag = build_diagnostic("opencode", installed, installed && help_ok, version, checked_at);
            json!({
                "available": diag["available"], "models": models, "efforts": [],
                "model_source": if installed { "opencode models" } else { "OpenCode runtime unavailable" },
                "effort_source": "none", "default_model": models.first().map(|m| m.value.clone()).unwrap_or_default(),
                "default_effort": Value::Null, "permission_modes": ["default", "full_access", "plan"],
                "default_permission_mode": "full_access", "diagnostic": diag,
            })
        }
    }
}

async fn compute_and_store_catalog() -> (Value, axum::body::Bytes) {
    let checked_at = Utc::now().to_rfc3339();
    let hub_install = crate::hub_provider_auth::hub_provider_install();
    let hub_sig = hub_install
        .as_deref()
        .and_then(crate::hub_provider_auth::socket_signature);
    let prev_ready_gemini = LAST_READY_GEMINI_CATALOG.read().clone();
    let checked_non_gemini = checked_at.clone();
    // Run blocking CLI probes on a detached OS thread (not Tokio's spawn_blocking pool) so
    // graceful SIGTERM shutdown never stalls waiting on external CLI subprocess timeouts.
    let (tx_non, rx_non) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let res = std::thread::scope(|s| {
            let names = ["claude", "codex", "cursor", "opencode"];
            let handles: Vec<_> = names
                .iter()
                .map(|&name| {
                    let ts = checked_non_gemini.as_str();
                    s.spawn(move || {
                        let bin = resolve_catalog_binary(name);
                        (name, discover_backend_blocking(name, ts, bin.as_deref()))
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|h| h.join().ok())
                .collect::<Vec<_>>()
        });
        let _ = tx_non.send(res);
    });
    let (hub_probe, non_gemini_res) = tokio::join!(fetch_nvidia_hub_model_ids(), rx_non);
    let checked_gemini = checked_at.clone();
    let hub_managed = hub_install.is_some();
    let (tx_gem, rx_gem) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let bin = resolve_catalog_binary("gemini");
        let installed = bin.is_some();
        let bin_ref = bin.as_deref();
        let (version, agy_out) = if installed {
            std::thread::scope(|s| {
                let h_ver = s.spawn(|| probe_version(bin_ref));
                let h_mod = s.spawn(|| bin_ref.and_then(probe_agy_models));
                (h_ver.join().ok().flatten(), h_mod.join().ok().flatten())
            })
        } else {
            (None, None)
        };
        let _ = tx_gem.send(finalize_gemini_catalog_entry(
            installed,
            version,
            agy_out.as_deref(),
            &hub_probe,
            &checked_gemini,
            hub_managed,
            prev_ready_gemini.as_ref(),
        ));
    });
    let (gemini_val, preserved_gemini_ready) = rx_gem
        .await
        .unwrap_or_else(|_| (json!({ "available": false, "models": [], "efforts": [] }), false));

    if !preserved_gemini_ready {
        let mut last_ready = LAST_READY_GEMINI_CATALOG.write();
        if is_ready_gemini_entry(&gemini_val) {
            *last_ready = Some(gemini_val.clone());
        } else {
            *last_ready = None;
        }
    }

    let mut backends = Map::new();
    if let Ok(results) = non_gemini_res {
        for (name, val) in results {
            backends.insert(name.into(), val);
        }
    }
    backends.insert("gemini".into(), gemini_val);
    let payload = json!({ "generated_at": checked_at, "backends": backends });
    let bytes = axum::body::Bytes::from(serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec()));
    let cache_at = if preserved_gemini_ready {
        Instant::now()
            .checked_sub(CATALOG_CACHE_TTL.saturating_sub(CATALOG_TRANSIENT_RECHECK_TTL))
            .unwrap_or_else(Instant::now)
    } else {
        Instant::now()
    };
    *CATALOG_HUB_SOCKET_SIG.write() = hub_sig;
    *CATALOG_CACHE.write() = Some((cache_at, payload.clone(), bytes.clone()));
    (payload, bytes)
}

fn trigger_background_refresh() {
    if std::env::var("AGENTSDOCK_MOCK_PROVIDER").ok().as_deref() == Some("1") {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    if CATALOG_BG_REFRESHING.swap(true, Ordering::AcqRel) {
        return;
    }
    handle.spawn(async move {
        let _guard = CATALOG_REFRESH_LOCK.lock().await;
        let _ = compute_and_store_catalog().await;
        CATALOG_BG_REFRESHING.store(false, Ordering::Release);
    });
}

/// Non-blocking startup prewarm so the first `/api/runtime/catalog` request hits a warm cache.
pub fn spawn_background_prewarm() {
    if std::env::var("AGENTSDOCK_MOCK_PROVIDER").ok().as_deref() == Some("1") {
        return;
    }
    if CATALOG_CACHE.read().is_some() {
        return;
    }
    if CATALOG_BG_REFRESHING.swap(true, Ordering::AcqRel) {
        return;
    }
    tokio::spawn(async move {
        let _guard = CATALOG_REFRESH_LOCK.lock().await;
        if CATALOG_CACHE.read().is_none() {
            let _ = compute_and_store_catalog().await;
        }
        CATALOG_BG_REFRESHING.store(false, Ordering::Release);
    });
}

pub fn cached_backend_diagnostic(backend: &str) -> Option<Value> {
    let socket_changed = hub_socket_changed_since_cache();
    if socket_changed {
        // load-bearing: keep serving the warm diagnostic while the background refresh probes
        // the rotated Hub auth socket so `/api/health` never flashes a false "Not checked"
        // banner on live remote chats during SSH relay reconnects.
        trigger_background_refresh();
    }
    let guard = CATALOG_CACHE.read();
    if let Some((at, payload, _)) = guard.as_ref() {
        if !socket_changed && catalog_is_degraded(payload) && at.elapsed() >= CATALOG_DEGRADED_CACHE_TTL {
            trigger_background_refresh();
        }
        return payload.get("backends")?.get(backend)?.get("diagnostic").cloned();
    }
    drop(guard);
    #[cfg(not(test))]
    if !socket_changed {
        trigger_background_refresh();
    }
    if backend == "gemini" {
        return LAST_READY_GEMINI_CATALOG
            .read()
            .as_ref()
            .and_then(|entry| entry.get("diagnostic").cloned());
    }
    None
}

fn catalog_is_degraded(payload: &Value) -> bool {
    payload
        .get("backends")
        .and_then(|v| v.as_object())
        .is_some_and(|backends| {
            backends.iter().any(|(name, entry)| {
                if name == "opencode" && entry["available"] == true
                    && entry["models"].as_array().is_none_or(Vec::is_empty) {
                    return true;
                }
                let Some(diag) = entry.get("diagnostic").and_then(|d| d.as_object()) else {
                    return false;
                };
                let installed = diag.get("installed").and_then(|v| v.as_bool()).unwrap_or(false);
                let status = diag.get("status").and_then(|v| v.as_str()).unwrap_or("unknown");
                installed && status != "ready"
            })
        })
}

fn catalog_cache_ttl(payload: &Value) -> Duration {
    if catalog_is_degraded(payload) { CATALOG_DEGRADED_CACHE_TTL } else { CATALOG_CACHE_TTL }
}

pub async fn get_runtime_catalog_bytes(refresh: bool, _handoff: bool) -> axum::body::Bytes {
    let effective_refresh = refresh || hub_socket_changed_since_cache();
    if !effective_refresh {
        if let Some((at, ref payload, ref bytes)) = *CATALOG_CACHE.read() {
            let degraded = catalog_is_degraded(payload);
            if at.elapsed() < if degraded { CATALOG_DEGRADED_CACHE_TTL } else { CATALOG_CACHE_TTL } {
                return bytes.clone();
            }
            // A failed probe for one provider must not block the other pickers
            // on every read after the five-second degraded TTL.
            if !degraded || payload["backends"].as_object().is_some_and(|entries| {
                entries.values().any(|entry| entry["available"] == true
                    && entry["models"].as_array().is_some_and(|models| !models.is_empty()))
            }) {
                trigger_background_refresh();
                return bytes.clone();
            }
        }
    }
    let _guard = CATALOG_REFRESH_LOCK.lock().await;
    if !effective_refresh {
        if let Some((at, ref payload, ref bytes)) = *CATALOG_CACHE.read() {
            if at.elapsed() < catalog_cache_ttl(payload) {
                return bytes.clone();
            }
        }
    }
    compute_and_store_catalog().await.1
}

pub async fn get_runtime_catalog(refresh: bool, handoff: bool) -> Value {
    let effective_refresh = refresh || hub_socket_changed_since_cache();
    if !effective_refresh {
        if let Some((at, ref payload, _)) = *CATALOG_CACHE.read() {
            if at.elapsed() < catalog_cache_ttl(payload) { return payload.clone(); }
        }
    }
    let _guard = CATALOG_REFRESH_LOCK.lock().await;
    if !effective_refresh {
        if let Some((at, ref payload, _)) = *CATALOG_CACHE.read() {
            if at.elapsed() < catalog_cache_ttl(payload) { return payload.clone(); }
        }
    }
    let _ = handoff;
    compute_and_store_catalog().await.0
}

#[derive(Debug, Deserialize, Default)]
pub struct RuntimeCatalogQuery {
    #[serde(default)]
    pub refresh: bool,
    #[serde(default)]
    pub handoff: bool,
}

pub async fn runtime_catalog_handler(Query(q): Query<RuntimeCatalogQuery>) -> Response {
    let bytes = get_runtime_catalog_bytes(q.refresh, q.handoff).await;
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
        bytes,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_native_cache_retains_reasoning_and_filters_hidden_models() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("models_cache.json");
        fs::write(&path, r#"{"models":[{"slug":"visible","supported_reasoning_levels":[{"effort":"high"}]},{"slug":"hidden","visibility":"hide"}]}"#).unwrap();
        let (models, levels) = parse_codex_debug_models(&recent_codex_models(home.path()).unwrap());
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].value, "visible");
        assert_eq!(levels["visible"][0].value, "high");
        let file = fs::File::open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() - CATALOG_CACHE_TTL - Duration::from_secs(1)).unwrap();
        assert!(recent_codex_models(home.path()).is_none());
    }

    #[test]
    fn claude_picker_keeps_native_selection_values_labels_and_order() {
        let response = json!({"type":"control_response","response":{"subtype":"success","request_id":"catalog",
            "response":{"models":[{"value":"default","displayName":"Default (recommended)"},
                {"value":"opus","displayName":"Opus 5.5","resolvedModel":"claude-opus-5-5"},
                {"value":"fable","displayName":"Fable","resolvedModel":"claude-fable-5-2"},
                {"value":"claude-haiku-4-5-20251001","displayName":"Haiku","resolvedModel":"claude-haiku-4-5-20251001"},
                {"value":"blocked","disabled":true},{"value":"opus","displayName":"Duplicate"}]}}});
        let options = parse_claude_picker(&response.to_string()).unwrap();
        assert_eq!(options.iter().map(|v| (v.value.as_str(), v.label.as_str())).collect::<Vec<_>>(),
            vec![("default","Default (recommended)"),("opus","Opus 5.5"),("fable","Fable 5.2"),("claude-haiku-4-5-20251001","Haiku 4.5")]);
        let default_resolved = json!({"type":"control_response","response":{"subtype":"success","request_id":"catalog",
            "response":{"models":[{"value":"default","displayName":"Default (recommended)","resolvedModel":"claude-sonnet-5-5"}]}}});
        assert_eq!(parse_claude_picker(&default_resolved.to_string()).unwrap()[0].label, "Default — Sonnet 5.5");
    }

    #[cfg(unix)]
    #[test]
    fn claude_hub_probe_isolates_home_and_seeds_hub_oauth_account() {
        use std::os::unix::fs::PermissionsExt;
        let install = tempfile::tempdir().unwrap();
        let acct = install.path().join("claude-hub-account.json");
        fs::write(&acct, br#"{"accountUuid":"acct-hub-1","organizationUuid":"org-1"}"#).unwrap();
        fs::set_permissions(&acct, fs::Permissions::from_mode(0o600)).unwrap();
        let cli = install.path().join("fake-claude");
        fs::write(&cli, r#"#!/bin/sh
set -eu
read _line
grep -q '"accountUuid":"acct-hub-1"' "$HOME/.claude.json"
printf '{"type":"control_response","response":{"subtype":"success","request_id":"catalog","response":{"models":[{"value":"fable","displayName":"Fable","resolvedModel":"claude-fable-5-2"}]}}}\n'
"#).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let models = probe_claude_picker_with_hub(cli.to_str().unwrap(), Some(install.path())).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].value, "fable");
        assert_eq!(models[0].label, "Fable 5.2");
    }

    #[cfg(unix)]
    #[test]
    fn reads_large_catalog_output_before_waiting_for_exit() {
        let output = run_bounded_probe("/bin/sh", &["-c",
            "dd if=/dev/zero bs=1024 count=800 2>/dev/null; printf complete"
        ], Duration::from_secs(2)).expect("probe must drain stdout while the CLI is running");
        assert!(output.ends_with("complete"));
    }

    #[test]
    fn parsers_reject_invalid_hardcoded_slugs_and_apply_provider_rules() {
        let (c_models, c_efforts) = parse_claude_help_models_and_efforts(
            "  --model <model>  Alias like 'sonnet' or 'opus' or full name 'claude-sonnet-4-6'\n  --effort <level> (low, medium, high, max)\n",
        );
        assert!(c_models.iter().any(|m| m.value == "claude-sonnet-4-6") && !c_models.iter().any(|m| m.value == "Opus 4.8"));
        assert_eq!(c_efforts.len(), 4);

        let (x_models, x_efforts) = parse_codex_debug_models(
            r#"{"models":[{"slug":"gpt-5.3-codex","display_name":"GPT-5.3 Codex","visibility":"list","supported_in_api":true,"supported_reasoning_levels":[{"effort":"low"},{"effort":"xhigh"}]},{"slug":"hidden","visibility":"hidden"}]}"#,
        );
        assert_eq!(x_models.len(), 1);
        assert_eq!(x_efforts["gpt-5.3-codex"].len(), 2);

        let cursor_output = "\
Available models
auto - Auto (current, default)
claude-4-sonnet - Claude
gpt-5 - GPT
gpt-6.2-astra-high - GPT-6.2 Astra High
gpt-6.3-astra - GPT-6.3 Astra
gpt-6.3-astra-max-fast - GPT-6.3 Astra Max Fast
gpt-6.3-astral - Other GPT model
cursor-grok-1 - Grok
composer-1 - Composer 1";
        let (cur_models, cur_def) = parse_cursor_models_list(cursor_output, true);
        assert_eq!(cur_def.as_deref(), Some("auto"));
        assert_eq!(cur_models.iter().map(|m| m.value.as_str()).collect::<Vec<_>>(),
                   ["auto", "gpt-6.3-astra", "gpt-6.3-astra-max-fast", "composer-1"]);
        assert_eq!(cur_models[0].locked, None);
        assert!(cur_models[1..].iter().all(|m| m.locked == Some(true)));
        assert!(parse_cursor_is_free_tier("Subscription Tier   Free\n") && !parse_cursor_is_free_tier("Subscription Tier   Pro\n"));

        let agy = parse_agy_models("gemini-4-neon-high\tGemini 4 Neon (High)\ngemini-4-neon-low\tGemini 4 Neon (Low)\ngemini-old-high\tGemini Old (High)\n");
        let intersected = intersect_agy_with_hub_models(agy, &["gcp/google/gemini-4-neon-preview".into()]);
        assert_eq!(intersected.len(), 1);
        assert_eq!(intersected["gemini-4-neon"].1.len(), 2);

        assert_eq!(parse_opencode_models_list("opencode/big-pickle\nanthropic/claude-3\ninvalid\n").len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn agy_catalog_uses_a_disposable_gemini_provider_home() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("agy");
        fs::write(&cli, r#"#!/bin/sh
set -eu
test "$1" = models
test "$HOME" = "$PWD" || test "$(cd "$HOME" && pwd -P)" = "$(pwd -P)"
test "$GEMINI_API_KEY" = catalog
test "$(cat "$HOME/.gemini/antigravity-cli/settings.json")" = '{"modelProvider":"gemini"}'
printf 'gemini-4-neon-high\tGemini 4 Neon (High)\n'
"#).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let output = probe_agy_models(cli.to_str().unwrap()).unwrap();
        let models = parse_agy_models(&output);
        assert!(models.contains_key("gemini-4-neon"));
        assert!(intersect_agy_with_hub_models(models, &[]).is_empty());
    }

    #[test]
    fn native_model_store_persists_and_runtime_status_tracks_errors() {
        let dir = tempfile::tempdir().unwrap();
        let store = NativeModelStore::new();
        store.configure(dir.path());
        store.remember("claude", vec![ModelOption::new("sonnet", "Sonnet")]);
        assert!(dir.path().join("native-models.json").exists());
        let reloaded = NativeModelStore::new();
        reloaded.configure(dir.path());
        assert_eq!(reloaded.cached("claude").unwrap()[0].value, "sonnet");

        record_runtime_failure("codex", "unauthorized: token expired", false, None);
        let st = runtime_error_state("codex");
        assert_eq!(st.status_override.as_deref(), Some("unauthenticated"));
        assert!(st.last_error.is_some() && st.last_error_at.is_some());

        record_runtime_success("codex");
        assert_eq!(runtime_error_state("codex").status_override.as_deref(), Some("ready"));
        assert!(runtime_error_state("codex").last_error.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn slow_opencode_help_and_models_complete_within_the_catalog_budget() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("opencode");
        fs::write(&cli, r#"#!/bin/sh
case "$*" in
    --version) echo 1.18.29 ;;
    'run --help') sleep 6; echo 'opencode run' >&2 ;;
    models) sleep 6; printf 'qa/review\nqa/write\n' ;;
    *) exit 1 ;;
esac
"#).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let entry = discover_backend_blocking("opencode", "2026-01-01T00:00:00Z", cli.to_str());
        assert_eq!(entry["available"], true);
        assert_eq!(entry["default_model"], "qa/review");
        assert_eq!(entry["models"][1]["value"], "qa/write");
    }

    #[test]
    fn unavailable_opencode_model_list_does_not_use_the_healthy_cache_ttl() {
        let empty = json!({"backends":{"opencode":{
            "available":true, "models":[], "diagnostic":{"installed":true,"status":"ready"}
        }}});
        assert_eq!(catalog_cache_ttl(&empty), CATALOG_DEGRADED_CACHE_TTL);
    }

    #[test]
    fn public_catalog_omits_executable_path_and_never_uses_gemini_bin() {
        let bin = resolve_catalog_binary("claude");
        let diag = discover_backend_blocking("claude", "2026-01-01T00:00:00Z", bin.as_deref());
        assert!(diag.get("executable").is_none() && diag["diagnostic"].get("_executable").is_none());
        let dir = tempfile::tempdir().unwrap();
        let fake_gemini = dir.path().join("fake-gemini");
        fs::write(&fake_gemini, "#!/bin/sh\n").unwrap();
        std::env::set_var("GEMINI_BIN", &fake_gemini);
        let resolved = resolve_catalog_binary("gemini");
        std::env::remove_var("GEMINI_BIN");
        assert_ne!(resolved.as_deref(), fake_gemini.to_str());
    }

    #[test]
    fn degraded_catalog_uses_short_ttl_and_cached_diagnostic_serves_health() {
        let healthy = json!({
            "generated_at": "2026-12-07T00:00:00Z",
            "backends": {
                "gemini": {
                    "available": true,
                    "diagnostic": {
                        "backend": "gemini",
                        "status": "ready",
                        "available": true,
                        "installed": true,
                        "authenticated": true,
                        "message": "Signed in through the hub.",
                        "checked_at": "2026-12-07T00:00:00Z"
                    }
                }
            }
        });
        assert!(!catalog_is_degraded(&healthy));
        assert_eq!(catalog_cache_ttl(&healthy), CATALOG_CACHE_TTL);

        let degraded = json!({
            "generated_at": "2026-12-07T00:00:00Z",
            "backends": {
                "cursor": {
                    "available": false,
                    "diagnostic": {
                        "backend": "cursor",
                        "status": "error",
                        "available": false,
                        "installed": true,
                        "authenticated": null,
                        "message": "Probe timed out."
                    }
                }
            }
        });
        assert!(catalog_is_degraded(&degraded));
        assert_eq!(catalog_cache_ttl(&degraded), CATALOG_DEGRADED_CACHE_TTL);

        // Verify /api/health diagnostic prefers the cached catalog diagnostic and preserves its checked_at.
        let bytes = axum::body::Bytes::from(serde_json::to_vec(&healthy).unwrap());
        *CATALOG_HUB_SOCKET_SIG.write() = None;
        *CATALOG_CACHE.write() = Some((Instant::now(), healthy.clone(), bytes));
        let health_diag = crate::providers::runtime_diagnostic_for("gemini", "2026-12-07T00:05:00Z");
        assert_eq!(health_diag["status"], "ready");
        assert_eq!(health_diag["message"], "Signed in through the hub.");
        assert_eq!(health_diag["checked_at"], "2026-12-07T00:00:00Z");
        invalidate_catalog_cache();
    }

    #[test]
    fn transient_inference_hub_error_preserves_ready_gemini_catalog_while_refusal_replaces_it() {
        invalidate_catalog_cache();
        let agy_out = "gemini-4-neon-xhigh\tGemini 4 Neon (XHigh)\ngemini-4-neon-high\tGemini 4 Neon (High)\n";
        let ok_probe = HubModelsProbe::Ok(vec!["gcp/google/gemini-4-neon-preview".into()]);
        let (ready_entry, preserved) = finalize_gemini_catalog_entry(
            true,
            Some("1.5.19".into()),
            Some(agy_out),
            &ok_probe,
            "2026-12-09T10:00:00Z",
            true,
            None,
        );
        assert!(!preserved);
        assert!(is_ready_gemini_entry(&ready_entry));
        assert_eq!(ready_entry["diagnostic"]["status"], "ready");
        assert_eq!(ready_entry["diagnostic"]["checked_at"], "2026-12-09T10:00:00Z");

        // Transient 5xx/429/unreachable keeps the previously ready entry and its original checked_at.
        let transient_probe = HubModelsProbe::TransientError {
            message: "NVIDIA Inference Hub is unavailable.".into(),
            from_hub_relay: true,
        };
        let (kept, was_preserved) = finalize_gemini_catalog_entry(
            true,
            Some("1.5.19".into()),
            Some(agy_out),
            &transient_probe,
            "2026-12-09T10:05:00Z",
            true,
            Some(&ready_entry),
        );
        assert!(was_preserved);
        assert_eq!(kept, ready_entry);

        // Cold start without a prior ready entry still surfaces the error truthfully.
        let (cold_err, cold_preserved) = finalize_gemini_catalog_entry(
            true,
            Some("1.5.19".into()),
            Some(agy_out),
            &transient_probe,
            "2026-12-09T10:05:00Z",
            true,
            None,
        );
        assert!(!cold_preserved);
        assert_eq!(cold_err["available"], false);
        assert_eq!(cold_err["diagnostic"]["status"], "error");
        assert_eq!(cold_err["diagnostic"]["message"], "NVIDIA Inference Hub is unavailable.");

        // Definitive refusal (403) or Hub auth loss replaces the prior ready entry.
        let refused_probe = HubModelsProbe::DefinitiveError {
            status: 403,
            message: "This credential cannot access the requested Inference Hub model.".into(),
            from_hub_relay: true,
        };
        let (refused, refused_preserved) = finalize_gemini_catalog_entry(
            true,
            Some("1.5.19".into()),
            Some(agy_out),
            &refused_probe,
            "2026-12-09T10:06:00Z",
            true,
            Some(&ready_entry),
        );
        assert!(!refused_preserved);
        assert_eq!(refused["available"], false);
        assert_eq!(refused["diagnostic"]["status"], "error");

        // Unrelated backend completion (e.g. Cursor) must not erase LAST_READY_GEMINI_CATALOG.
        *LAST_READY_GEMINI_CATALOG.write() = Some(ready_entry.clone());
        *CATALOG_HUB_SOCKET_SIG.write() = None;
        record_runtime_success("cursor");
        assert!(LAST_READY_GEMINI_CATALOG.read().is_some());
        let diag = cached_backend_diagnostic("gemini").expect("ready gemini diagnostic survives cursor completion");
        assert_eq!(diag["status"], "ready");
        assert_eq!(diag["checked_at"], "2026-12-09T10:00:00Z");

        invalidate_catalog_cache();
        assert!(LAST_READY_GEMINI_CATALOG.read().is_none());
    }

    #[test]
    fn cached_diagnostic_survives_hub_socket_rotation_and_warm_ready_success() {
        invalidate_catalog_cache();
        let healthy = json!({
            "generated_at": "2026-12-10T10:00:00Z",
            "backends": {
                "gemini": {
                    "available": true,
                    "diagnostic": {
                        "backend": "gemini",
                        "status": "ready",
                        "available": true,
                        "installed": true,
                        "authenticated": true,
                        "message": "Signed in through the hub.",
                        "checked_at": "2026-12-10T10:00:00Z"
                    }
                }
            }
        });
        let bytes = axum::body::Bytes::from(serde_json::to_vec(&healthy).unwrap());
        // Simulate a stale cached socket signature (different from any live Hub auth socket).
        *CATALOG_HUB_SOCKET_SIG.write() = Some((999_999_999, 123_456_789));
        *CATALOG_CACHE.write() = Some((Instant::now(), healthy.clone(), bytes));
        let diag = cached_backend_diagnostic("gemini")
            .expect("warm ready diagnostic must remain served during socket rotation refresh");
        assert_eq!(diag["status"], "ready");

        // Completing a healthy Gemini turn must not wipe an already-ready catalog cache.
        record_runtime_success("gemini");
        assert!(CATALOG_CACHE.read().is_some(), "warm ready catalog should stay populated after clean turn");
        let diag_after = cached_backend_diagnostic("gemini").expect("ready diagnostic still cached");
        assert_eq!(diag_after["status"], "ready");

        invalidate_catalog_cache();
        *CATALOG_HUB_SOCKET_SIG.write() = None;
    }
}
