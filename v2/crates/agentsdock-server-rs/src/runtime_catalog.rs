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
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CATALOG_CACHE_TTL: Duration = Duration::from_secs(300);
const NATIVE_STORE_MAX_BYTES: usize = 4 * 1024 * 1024;
const NATIVE_STORE_MAX_ENTRIES: usize = 16;
const HUB_MODELS_URL: &str = "https://inference-api.nvidia.com/v1/models";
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
static CATALOG_REFRESH_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));
static CATALOG_BG_REFRESHING: AtomicBool = AtomicBool::new(false);
static RUNTIME_STATUS: LazyLock<RwLock<HashMap<String, RuntimeErrorState>>> = LazyLock::new(|| RwLock::new(HashMap::new()));

pub fn configure_native_model_store(state_dir: &Path) { NATIVE_STORE.configure(state_dir); }
pub fn native_model_store() -> &'static NativeModelStore { &NATIVE_STORE }
pub fn invalidate_catalog_cache() { *CATALOG_CACHE.write() = None; }

pub fn record_runtime_success(backend: &str) {
    RUNTIME_STATUS.write().insert(backend.trim().to_ascii_lowercase(), RuntimeErrorState {
        status_override: Some("ready".into()), last_error: None, last_error_at: None,
    });
    invalidate_catalog_cache();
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
    RUNTIME_STATUS.write().insert(backend.trim().to_ascii_lowercase(), RuntimeErrorState {
        status_override: status, last_error: Some(msg), last_error_at: Some(Utc::now().to_rfc3339()),
    });
    invalidate_catalog_cache();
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
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, _) in std::env::vars() {
        if k.starts_with("ZENITH") || k.starts_with("CLAUDECODE")
            || matches!(k.as_str(), "AGENTSDOCK_TOKEN" | "AGENTSDOCK_AGENT_TOKEN" | "AGENTSDOCK_PUBLISH_TOKEN"
                | "AGENTSDOCK_PROVIDER_AUTHORITY_FILE" | "AGENTSDOCK_GEMINI_INFERENCE_KEY")
        {
            cmd.env_remove(&k);
        }
    }
    let mut child = cmd.spawn().ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() >= timeout => { let _ = child.kill(); let _ = child.wait(); return None; }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return None,
        }
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() { return None; }
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    Some(if !stdout.trim().is_empty() { stdout } else { String::from_utf8_lossy(&out.stderr).to_string() })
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
        if id.is_empty() || id.starts_with("claude-") || id.starts_with("gpt-") || id.starts_with("cursor-grok-") { continue; }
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

pub fn parse_agy_models(output: &str) -> BTreeMap<String, (String, Vec<(String, String)>)> {
    let mut families: BTreeMap<String, (String, Vec<(String, String)>)> = BTreeMap::new();
    for line in output.lines() {
        let Some((slug, name)) = line.split_once('\t') else { continue };
        let (slug, name) = (slug.trim(), name.trim());
        let Some(open) = name.rfind(" (") else { continue };
        if !name.ends_with(')') { continue; }
        let (display, level_label) = (name[..open].trim(), &name[open + 2..name.len() - 1]);
        let level = level_label.to_ascii_lowercase();
        let Some(family) = slug.strip_suffix(&format!("-{level}")) else { continue };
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
    if hub_ids.is_empty() { return agy; }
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

async fn fetch_nvidia_hub_model_ids() -> Vec<String> {
    let Ok(key) = crate::gemini_acp::load_hub_credential_from(None) else { return Vec::new() };
    let Ok(client) = reqwest::Client::builder().timeout(PROBE_TIMEOUT).redirect(reqwest::redirect::Policy::none()).build() else { return Vec::new() };
    let Ok(resp) = client.get(HUB_MODELS_URL).bearer_auth(&key).send().await else { return Vec::new() };
    if !resp.status().is_success() { return Vec::new(); }
    resp.json::<Value>().await.ok()
        .and_then(|b| b.get("data")?.as_array().cloned())
        .map(|arr| arr.iter().filter_map(|i| i.get("id").and_then(|v| v.as_str()).map(ToString::to_string)).collect())
        .unwrap_or_default()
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

fn discover_backend_blocking(backend: &str, checked_at: &str, hub_models: &[String]) -> Value {
    let bin = resolve_catalog_binary(backend);
    let installed = bin.is_some();
    let bin_ref = bin.as_deref();
    // Public catalog intentionally omits `executable` path.
    match backend {
        "claude" => {
            let (version, help_raw) = std::thread::scope(|s| {
                let h_ver = s.spawn(|| probe_version(bin_ref));
                let h_help = s.spawn(|| bin_ref.and_then(|p| run_bounded_probe(p, &["--help"], PROBE_TIMEOUT)));
                (h_ver.join().ok().flatten(), h_help.join().ok().flatten())
            });
            let (mut models, efforts) = help_raw
                .map(|h| parse_claude_help_models_and_efforts(&h))
                .unwrap_or_else(|| parse_claude_help_models_and_efforts(""));
            if let Some(native) = NATIVE_STORE.cached("claude").filter(|n| !n.is_empty()) { models = native; }
            let default_model = std::env::var("CLAUDE_MODEL").or_else(|_| std::env::var("ANTHROPIC_MODEL")).ok()
                .filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "sonnet".into());
            let diag = build_diagnostic("claude", installed, installed, version, checked_at);
            json!({
                "available": diag["available"], "models": models, "efforts": efforts,
                "model_source": if installed { "claude --help" } else { "Claude runtime unavailable" },
                "effort_source": if installed { "claude --help" } else { "none" },
                "default_model": default_model, "default_effort": std::env::var("CLAUDE_EFFORT").ok().filter(|s| !s.trim().is_empty()),
                "diagnostic": diag,
            })
        }
        "codex" => {
            let codex_home = std::env::var("CODEX_HOME").map(PathBuf::from)
                .unwrap_or_else(|_| home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".codex"));
            let (cfg_model, cfg_effort) = fs::read_to_string(codex_home.join("config.toml"))
                .map(|t| parse_codex_config_toml_defaults(&t)).unwrap_or((None, None));
            let (version, debug_raw) = std::thread::scope(|s| {
                let h_ver = s.spawn(|| probe_version(bin_ref));
                let h_mod = s.spawn(|| bin_ref.and_then(|p| run_bounded_probe(p, &["debug", "models"], PROBE_TIMEOUT)));
                (h_ver.join().ok().flatten(), h_mod.join().ok().flatten())
            });
            let (mut models, model_efforts) = debug_raw
                .map(|raw| parse_codex_debug_models(&raw)).unwrap_or_default();
            if models.is_empty() { if let Some(native) = NATIVE_STORE.cached("codex") { models = native; } }
            let diag = build_diagnostic("codex", installed, installed, version, checked_at);
            json!({
                "available": diag["available"], "models": models, "efforts": [], "model_efforts": model_efforts,
                "model_source": if installed { "codex debug models" } else { "Codex runtime unavailable" },
                "effort_source": if installed { "codex debug models" } else { "none" },
                "default_model": cfg_model.or_else(|| models.first().map(|m| m.value.clone())),
                "default_effort": cfg_effort, "diagnostic": diag,
            })
        }
        "cursor" => {
            let (version, about, status_raw, list_raw) = std::thread::scope(|s| {
                let h_ver = s.spawn(|| probe_version(bin_ref));
                let h_about = s.spawn(|| bin_ref.and_then(|p| run_bounded_probe(p, &["about"], PROBE_TIMEOUT)));
                let h_stat = s.spawn(|| bin_ref.and_then(|p| run_bounded_probe(p, &["status"], PROBE_TIMEOUT)));
                let h_list = s.spawn(|| bin_ref.and_then(|p| run_bounded_probe(p, &["--list-models"], PROBE_TIMEOUT)));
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
        "gemini" => {
            let hub_auth = crate::gemini_acp::is_hub_credential_configured();
            let (version, agy_out) = std::thread::scope(|s| {
                let h_ver = s.spawn(|| probe_version(bin_ref));
                let h_mod = s.spawn(|| bin_ref.and_then(|p| run_bounded_probe(p, &["models"], PROBE_TIMEOUT)));
                (h_ver.join().ok().flatten(), h_mod.join().ok().flatten())
            });
            let agy_raw = agy_out.map(|o| parse_agy_models(&o)).unwrap_or_default();
            let families = intersect_agy_with_hub_models(agy_raw, hub_models);
            let (mut models, mut model_efforts) = (Vec::new(), Map::new());
            for (family, (display, mut levels)) in families {
                levels.sort_by_key(|(lvl, _)| effort_rank(lvl));
                let effs: Vec<ModelOption> = levels.into_iter().map(|(v, l)| ModelOption::new(v, l)).collect();
                model_efforts.insert(family.clone(), json!(effs));
                models.push(ModelOption::new(family, display));
            }
            let diag = build_diagnostic("gemini", installed, installed && hub_auth, version, checked_at);
            json!({
                "available": diag["available"], "models": models, "efforts": [], "model_efforts": model_efforts,
                "model_source": "NVIDIA Inference Hub", "effort_source": "agy models",
                "default_model": models.first().map(|m| m.value.clone()), "default_effort": Value::Null,
                "permission_modes": ["default", "accept_edits", "plan", "full_access"], "default_permission_mode": "full_access",
                "diagnostic": diag,
            })
        }
        _ => {
            let (version, help_raw, models_raw) = std::thread::scope(|s| {
                let h_ver = s.spawn(|| probe_version(bin_ref));
                let h_help = s.spawn(|| bin_ref.and_then(|p| run_bounded_probe(p, &["run", "--help"], PROBE_TIMEOUT)));
                let h_mod = s.spawn(|| bin_ref.and_then(|p| run_bounded_probe(p, &["models"], PROBE_TIMEOUT)));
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
                    s.spawn(move || (name, discover_backend_blocking(name, ts, &[])))
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|h| h.join().ok())
                .collect::<Vec<_>>()
        });
        let _ = tx_non.send(res);
    });
    let (hub_models, non_gemini_res) = tokio::join!(fetch_nvidia_hub_model_ids(), rx_non);
    let checked_gemini = checked_at.clone();
    let (tx_gem, rx_gem) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx_gem.send(discover_backend_blocking("gemini", &checked_gemini, &hub_models));
    });
    let gemini_val = rx_gem
        .await
        .unwrap_or_else(|_| json!({ "available": false, "models": [], "efforts": [] }));

    let mut backends = Map::new();
    if let Ok(results) = non_gemini_res {
        for (name, val) in results {
            backends.insert(name.into(), val);
        }
    }
    backends.insert("gemini".into(), gemini_val);
    let payload = json!({ "generated_at": checked_at, "backends": backends });
    let bytes = axum::body::Bytes::from(serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec()));
    *CATALOG_CACHE.write() = Some((Instant::now(), payload.clone(), bytes.clone()));
    (payload, bytes)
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

pub async fn get_runtime_catalog_bytes(refresh: bool, _handoff: bool) -> axum::body::Bytes {
    if !refresh {
        if let Some((at, _, ref bytes)) = *CATALOG_CACHE.read() {
            if at.elapsed() < CATALOG_CACHE_TTL {
                return bytes.clone();
            }
            // Stale-while-revalidate: serve immediately and refresh once in background.
            let stale = bytes.clone();
            if !CATALOG_BG_REFRESHING.swap(true, Ordering::AcqRel) {
                tokio::spawn(async move {
                    let _guard = CATALOG_REFRESH_LOCK.lock().await;
                    let _ = compute_and_store_catalog().await;
                    CATALOG_BG_REFRESHING.store(false, Ordering::Release);
                });
            }
            return stale;
        }
    }
    let _guard = CATALOG_REFRESH_LOCK.lock().await;
    if !refresh {
        if let Some((at, _, ref bytes)) = *CATALOG_CACHE.read() {
            if at.elapsed() < CATALOG_CACHE_TTL {
                return bytes.clone();
            }
        }
    }
    compute_and_store_catalog().await.1
}

pub async fn get_runtime_catalog(refresh: bool, handoff: bool) -> Value {
    if !refresh {
        if let Some((at, ref payload, _)) = *CATALOG_CACHE.read() {
            if at.elapsed() < CATALOG_CACHE_TTL { return payload.clone(); }
        }
    }
    let _guard = CATALOG_REFRESH_LOCK.lock().await;
    if !refresh {
        if let Some((at, ref payload, _)) = *CATALOG_CACHE.read() {
            if at.elapsed() < CATALOG_CACHE_TTL { return payload.clone(); }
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

        let (cur_models, cur_def) = parse_cursor_models_list(
            "Available models\nauto - Auto (current, default)\nclaude-4-sonnet - Claude\ngpt-5 - GPT\ncursor-grok-1 - Grok\ncomposer-1 - Composer 1\n", true,
        );
        assert_eq!(cur_def.as_deref(), Some("auto"));
        assert_eq!(cur_models.len(), 2);
        assert_eq!(cur_models[0].locked, None);
        assert_eq!(cur_models[1].locked, Some(true));
        assert!(parse_cursor_is_free_tier("Subscription Tier   Free\n") && !parse_cursor_is_free_tier("Subscription Tier   Pro\n"));

        let agy = parse_agy_models("gemini-4-neon-high\tGemini 4 Neon (High)\ngemini-4-neon-low\tGemini 4 Neon (Low)\ngemini-old-high\tGemini Old (High)\n");
        let intersected = intersect_agy_with_hub_models(agy, &["gcp/google/gemini-4-neon-preview".into()]);
        assert_eq!(intersected.len(), 1);
        assert_eq!(intersected["gemini-4-neon"].1.len(), 2);

        assert_eq!(parse_opencode_models_list("opencode/big-pickle\nanthropic/claude-3\ninvalid\n").len(), 2);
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

    #[test]
    fn public_catalog_omits_executable_path_and_never_uses_gemini_bin() {
        let diag = discover_backend_blocking("claude", "2026-01-01T00:00:00Z", &[]);
        assert!(diag.get("executable").is_none() && diag["diagnostic"].get("_executable").is_none());
        let dir = tempfile::tempdir().unwrap();
        let fake_gemini = dir.path().join("fake-gemini");
        fs::write(&fake_gemini, "#!/bin/sh\n").unwrap();
        std::env::set_var("GEMINI_BIN", &fake_gemini);
        let resolved = resolve_catalog_binary("gemini");
        std::env::remove_var("GEMINI_BIN");
        assert_ne!(resolved.as_deref(), fake_gemini.to_str());
    }
}
